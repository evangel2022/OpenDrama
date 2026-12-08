//! Worker 主循环与单任务执行。
//!
//! Worker 不直接修改任务状态；所有状态变更通过 [`crate::claim`] 中的
//! fencing 函数完成。

use std::sync::Arc;
use std::time::Duration;

use opendrama_domain::{ArtifactKind, ArtifactOrigin, ObjectKey, TaskFailure};
use sqlx::PgPool;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::artifact_repo::ArtifactWriter;
use crate::claim::{
    claim_task, commit_task_with_artifacts, fail_task, reclaim_expired_leases, PendingArtifact,
};
use crate::config::WorkerConfig;
use crate::processor::{MediaProcessor, ProcessContext, ProcessorError, SourceMedia};
use crate::task_repo::ClaimedTask;

/// 单任务结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskOutcome {
    /// 成功完成并提交。
    Completed,
    /// 失败已记录（retry_wait 或 failed）。
    Failed,
    /// 租约失效，结果被丢弃（fencing）。
    FencedOut,
}

/// Worker 运行统计。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WorkerStats {
    /// 完成数。
    pub completed: u64,
    /// 失败数。
    pub failed: u64,
    /// fencing 丢弃数。
    pub fenced_out: u64,
    /// 回收的过期租约数。
    pub reclaimed: u64,
    /// 领取次数。
    pub claimed: u64,
}

/// Worker。
pub struct Worker<P: MediaProcessor, W: ArtifactWriter> {
    pool: PgPool,
    config: WorkerConfig,
    processor: Arc<P>,
    writer: Arc<W>,
    cancel: CancellationToken,
}

impl<P: MediaProcessor + 'static, W: ArtifactWriter + 'static> Worker<P, W> {
    /// 创建。
    pub fn new(
        pool: PgPool,
        config: WorkerConfig,
        processor: Arc<P>,
        writer: Arc<W>,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            pool,
            config,
            processor,
            writer,
            cancel,
        }
    }

    /// 配置。
    pub fn config(&self) -> &WorkerConfig {
        &self.config
    }

    /// 取消令牌。
    pub fn cancel_token(&self) -> &CancellationToken {
        &self.cancel
    }

    /// 运行直到取消或达到 `max_loops`（`None` 表示无限）。
    ///
    /// 返回统计信息。
    pub async fn run(&self, max_loops: Option<u64>) -> WorkerStats {
        let mut stats = WorkerStats::default();

        if let Err(msg) = self.config.validate() {
            error!(error = %msg, "invalid worker config");
            return stats;
        }
        if let Err(e) = tokio::fs::create_dir_all(&self.config.work_root).await {
            error!(error = %e, "cannot create work root");
            return stats;
        }

        info!(
            worker_id = %self.config.worker_id,
            processor = self.processor.name(),
            concurrency = self.config.max_concurrency,
            "worker started"
        );

        let sem = Arc::new(Semaphore::new(self.config.max_concurrency));
        let lease_secs = self.config.lease_duration.as_secs() as i64;
        let mut loop_count: u64 = 0;
        let mut handles = Vec::new();

        loop {
            if self.cancel.is_cancelled() {
                break;
            }
            if let Some(max) = max_loops {
                if loop_count >= max {
                    break;
                }
            }
            loop_count += 1;

            if let Ok(n) = reclaim_expired_leases(&self.pool).await {
                if n > 0 {
                    stats.reclaimed += n;
                    warn!(reclaimed = n, "reclaimed expired leases");
                }
            }

            let claimed = match claim_task(&self.pool, &self.config.worker_id, lease_secs).await {
                Ok(c) => c,
                Err(e) => {
                    warn!(error = %e, "claim failed");
                    self.sleep().await;
                    continue;
                }
            };

            let Some(claimed) = claimed else {
                self.sleep().await;
                continue;
            };
            stats.claimed += 1;

            let permit = match sem.clone().acquire_owned().await {
                Ok(p) => p,
                Err(_) => break,
            };

            let pool = self.pool.clone();
            let cfg = self.config.clone();
            let proc_ = self.processor.clone();
            let writer = self.writer.clone();
            let cancel = self.cancel.clone();

            handles.push(tokio::spawn(async move {
                let outcome = execute_one(pool, cfg, proc_, writer, claimed, cancel).await;
                drop(permit);
                outcome
            }));

            // 回收已完成任务，避免无限增长。
            let mut still = Vec::new();
            for h in handles.drain(..) {
                if h.is_finished() {
                    if let Ok(o) = h.await {
                        match o {
                            TaskOutcome::Completed => stats.completed += 1,
                            TaskOutcome::Failed => stats.failed += 1,
                            TaskOutcome::FencedOut => stats.fenced_out += 1,
                        }
                    }
                } else {
                    still.push(h);
                }
            }
            handles = still;
        }

        // 优雅退出：等待在途任务完成（受 task_timeout 保护）。
        info!(in_flight = handles.len(), "worker draining in-flight tasks");
        for h in handles {
            if let Ok(o) = h.await {
                match o {
                    TaskOutcome::Completed => stats.completed += 1,
                    TaskOutcome::Failed => stats.failed += 1,
                    TaskOutcome::FencedOut => stats.fenced_out += 1,
                }
            }
        }

        info!(
            completed = stats.completed,
            failed = stats.failed,
            fenced_out = stats.fenced_out,
            "worker stopped"
        );
        stats
    }

    async fn sleep(&self) {
        tokio::select! {
            () = tokio::time::sleep(self.config.poll_interval) => {}
            () = self.cancel.cancelled() => {}
        }
    }
}

/// 由前缀 + 资产 + 文件名构造安全对象键（文件名必须是纯文件名）。
pub fn artifact_key(
    prefix: &str,
    asset_id: uuid::Uuid,
    file_name: &str,
) -> Result<ObjectKey, &'static str> {
    if file_name.is_empty() {
        return Err("artifact file name must not be empty");
    }
    if file_name.contains('/') || file_name.contains('\\') || file_name.contains("..") {
        return Err("artifact file name must be a plain name");
    }
    ObjectKey::parse(&format!("{prefix}/{asset_id}/{file_name}"))
        .map_err(|_| "artifact key is not a valid object key")
}

/// 执行单个已领取任务。
pub async fn execute_one<P, W>(
    pool: PgPool,
    cfg: WorkerConfig,
    processor: Arc<P>,
    writer: Arc<W>,
    claimed: ClaimedTask,
    cancel: CancellationToken,
) -> TaskOutcome
where
    P: MediaProcessor,
    W: ArtifactWriter,
{
    let task_id = claimed.task.id;
    let asset_id = claimed.task.media_asset_id;
    let worker_id = cfg.worker_id.clone();

    let work_dir = crate::processor::scratch_dir(&cfg.work_root, task_id);
    if tokio::fs::create_dir_all(&work_dir).await.is_err() {
        let f = TaskFailure::new("worker_io_error", "cannot create isolated work directory");
        let _ = fail_task(&pool, task_id, &worker_id, &f).await;
        let _ = tokio::fs::remove_dir_all(&work_dir).await;
        return TaskOutcome::Failed;
    }

    let src = SourceMedia {
        media_asset_id: asset_id,
        object_key: claimed.source_object_key.clone(),
        content_type: claimed.source_content_type.clone(),
        file_size: claimed.source_file_size,
    };

    // Materialise the source media into the isolated work directory.
    //
    // Only processors that actually read the media need this (real FFmpeg).
    // The media lives in the ObjectStore, so we pull it through the storage
    // abstraction (never a raw host path) and write exactly one file:
    // `<work_dir>/input.bin`. The key came from the database and was already
    // validated as an `ObjectKey`, so no client input reaches the filesystem.
    if processor.requires_source() {
        if let Err(reason) = materialize_source(&writer, &src, &work_dir).await {
            warn!(task_id = %task_id, reason, "cannot materialise source media");
            let f = TaskFailure::new("source_unavailable", reason);
            let _ = fail_task(&pool, task_id, &worker_id, &f).await;
            let _ = tokio::fs::remove_dir_all(&work_dir).await;
            return TaskOutcome::Failed;
        }
    }

    let ctx = ProcessContext {
        source: &src,
        work_dir: &work_dir,
        cancel: cancel.clone(),
        timeout: cfg.task_timeout,
    };

    let processed = tokio::time::timeout(cfg.task_timeout, processor.process(&ctx))
        .await
        .unwrap_or(Err(ProcessorError::Timeout));

    let outcome = match processed {
        Ok(o) => o,
        Err(err) => {
            warn!(task_id = %task_id, error = %err, "processing failed");
            let f = err.to_failure();
            let rec = fail_task(&pool, task_id, &worker_id, &f).await;
            let _ = tokio::fs::remove_dir_all(&work_dir).await;
            return match rec {
                Ok(true) => TaskOutcome::Failed,
                _ => TaskOutcome::FencedOut,
            };
        }
    };

    // 安全校验：mock 处理器不得产出 real 产物。
    if outcome.origin == ArtifactOrigin::Real && processor.name() == "mock" {
        error!(task_id = %task_id, "mock processor claimed real origin — rejecting");
        let f = TaskFailure::new(
            "mock_origin_forbidden",
            "mock must not produce real artifacts",
        );
        let _ = fail_task(&pool, task_id, &worker_id, &f).await;
        let _ = tokio::fs::remove_dir_all(&work_dir).await;
        return TaskOutcome::Failed;
    }

    let mut pending: Vec<PendingArtifact> = Vec::new();
    for a in &outcome.artifacts {
        let key = match artifact_key(&cfg.artifact_prefix, asset_id, &a.file_name) {
            Ok(k) => k,
            Err(msg) => {
                warn!(task_id = %task_id, reason = msg, "invalid artifact name");
                let f = TaskFailure::new("invalid_artifact_key", msg);
                let _ = fail_task(&pool, task_id, &worker_id, &f).await;
                compensate(&writer, &pending).await;
                let _ = tokio::fs::remove_dir_all(&work_dir).await;
                return TaskOutcome::Failed;
            }
        };

        match writer.put(&key, &a.data, &a.content_type).await {
            Ok(size) => pending.push(PendingArtifact {
                object_key: key,
                kind: a.kind,
                content_type: a.content_type.clone(),
                byte_size: size,
            }),
            Err(e) => {
                warn!(task_id = %task_id, error = %e, "artifact write failed");
                let f = TaskFailure::new(
                    "artifact_write_failed",
                    "failed to persist processing artifacts",
                );
                let _ = fail_task(&pool, task_id, &worker_id, &f).await;
                compensate(&writer, &pending).await;
                let _ = tokio::fs::remove_dir_all(&work_dir).await;
                return TaskOutcome::Failed;
            }
        }
    }

    let committed = commit_task_with_artifacts(
        &pool,
        task_id,
        asset_id,
        &worker_id,
        &pending,
        outcome.origin,
    )
    .await;

    let _ = tokio::fs::remove_dir_all(&work_dir).await;

    match committed {
        Ok(true) => {
            info!(
                task_id = %task_id,
                artifacts = pending.len(),
                origin = %outcome.origin.as_str(),
                "task completed"
            );
            TaskOutcome::Completed
        }
        Ok(false) => {
            warn!(task_id = %task_id, "lease lost before commit; discarding artifacts");
            compensate(&writer, &pending).await;
            TaskOutcome::FencedOut
        }
        Err(e) => {
            error!(task_id = %task_id, error = %e, "commit failed");
            let f = TaskFailure::new("commit_failed", "failed to register results");
            let _ = fail_task(&pool, task_id, &worker_id, &f).await;
            compensate(&writer, &pending).await;
            TaskOutcome::Failed
        }
    }
}

async fn compensate<W: ArtifactWriter + ?Sized>(writer: &Arc<W>, pending: &[PendingArtifact]) {
    for p in pending {
        if let Err(e) = writer.delete(&p.object_key).await {
            warn!(key = %p.object_key, error = %e, "compensation delete failed");
        }
    }
}

/// Copy the source media from the ObjectStore into `<work_dir>/input.bin`.
///
/// Rules:
/// - the object key comes from the database, not from the caller;
/// - only the fixed name `input.bin` is ever created;
/// - a size mismatch against the recorded `file_size` is treated as corruption;
/// - an empty object is rejected (FFmpeg cannot probe it).
async fn materialize_source<W: ArtifactWriter + ?Sized>(
    writer: &Arc<W>,
    src: &SourceMedia,
    work_dir: &std::path::Path,
) -> Result<(), String> {
    use opendrama_domain::ObjectKey;

    let key = ObjectKey::parse(&src.object_key)
        .map_err(|_| "source object key is not a valid ObjectKey".to_string())?;

    let data = writer
        .get(&key)
        .await
        .map_err(|e| format!("cannot read source media from object store: {e}"))?;

    if data.is_empty() {
        return Err("source media object is empty".to_string());
    }
    if src.file_size > 0 && data.len() as i64 != src.file_size {
        return Err(format!(
            "source media size mismatch: recorded {} bytes, fetched {} bytes",
            src.file_size,
            data.len()
        ));
    }

    let path = work_dir.join(SOURCE_FILE_NAME);
    tokio::fs::write(&path, &data)
        .await
        .map_err(|e| format!("cannot write source into work directory: {e}"))?;

    Ok(())
}

/// Name of the materialised source file inside the isolated work directory.
///
/// Processors read exactly this path; nothing else in the work directory is
/// treated as input.
pub const SOURCE_FILE_NAME: &str = "input.bin";

/// 默认轮询间隔常量。
pub const DEFAULT_POLL: Duration = Duration::from_secs(2);

/// 校验产物种类与文件名是否匹配（防止把任意文件当作 HLS）。
pub fn is_hls_kind(kind: ArtifactKind) -> bool {
    matches!(
        kind,
        ArtifactKind::HlsMasterPlaylist | ArtifactKind::HlsMediaPlaylist | ArtifactKind::HlsSegment
    )
}
