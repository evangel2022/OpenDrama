//! 原子领取、租约与 fencing 提交。
//!
//! **并发安全的唯一来源是 PostgreSQL 事务**，不依赖任何进程内锁。
//!
//! 关键机制：
//! 1. `FOR UPDATE SKIP LOCKED` —— 并发 Worker 互不阻塞、不会领取同一任务；
//! 2. 租约 `lease_expires_at` —— Worker 崩溃后任务可被回收；
//! 3. **Fencing** —— 提交/失败更新都要求 `worker_id = $me AND lease_expires_at > now()`，
//!    因此**旧 Worker 无法在租约失效后覆盖新 Worker 的结果**。

use opendrama_domain::{ArtifactKind, ArtifactOrigin, MediaTask, ObjectKey, TaskFailure};
use sqlx::PgPool;
use uuid::Uuid;

use crate::task_repo::{ClaimedTask, TaskRow, TASK_COLUMNS};

/// 原子领取一个可处理任务。
///
/// 领取与租约写入在同一事务内完成。
pub async fn claim_task(
    pool: &PgPool,
    worker_id: &str,
    lease_seconds: i64,
) -> Result<Option<ClaimedTask>, sqlx::Error> {
    let mut tx = pool.begin().await?;

    let claimed = sqlx::query_as::<_, TaskRow>(&format!(
        r#"UPDATE media_task
           SET status = 'processing',
               worker_id = $1,
               lease_expires_at = now() + make_interval(secs => $2),
               attempt_count = attempt_count + 1,
               started_at = COALESCE(started_at, now()),
               completed_at = NULL,
               updated_at = now()
           WHERE id = (
               SELECT id FROM media_task
               WHERE status IN ('pending', 'retry_wait')
                 AND attempt_count < max_attempts
               ORDER BY created_at, id
               FOR UPDATE SKIP LOCKED
               LIMIT 1
           )
           RETURNING {TASK_COLUMNS}"#
    ))
    .bind(worker_id)
    .bind(lease_seconds as f64)
    .fetch_optional(&mut *tx)
    .await?;

    let Some(row) = claimed else {
        tx.commit().await?;
        return Ok(None);
    };

    let task = row
        .into_domain()
        .map_err(|e| sqlx::Error::Decode(e.into()))?;

    let source = sqlx::query!(
        r#"SELECT object_key, content_type, file_size FROM media_asset WHERE id = $1"#,
        task.media_asset_id,
    )
    .fetch_optional(&mut *tx)
    .await?;

    let Some(source) = source else {
        // 源媒体消失：直接取消，避免任务卡死。
        sqlx::query!(
            r#"UPDATE media_task
               SET status = 'cancelled', worker_id = NULL, lease_expires_at = NULL,
                   completed_at = now(), last_error_code = 'source_missing',
                   last_error_message = 'source media asset no longer exists',
                   updated_at = now()
               WHERE id = $1"#,
            task.id,
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Ok(None);
    };

    tx.commit().await?;

    Ok(Some(ClaimedTask {
        task,
        source_object_key: source.object_key,
        source_content_type: source.content_type,
        source_file_size: source.file_size,
    }))
}

/// 以 fencing 方式完成任务（无产物场景，内部使用）。
pub async fn close_task(
    pool: &PgPool,
    task_id: Uuid,
    worker_id: &str,
) -> Result<bool, sqlx::Error> {
    let r = sqlx::query!(
        r#"UPDATE media_task
           SET status = 'completed', worker_id = NULL, lease_expires_at = NULL,
               completed_at = now(), updated_at = now(),
               last_error_code = NULL, last_error_message = NULL
           WHERE id = $1 AND status = 'processing' AND worker_id = $2
             AND lease_expires_at > now()"#,
        task_id,
        worker_id,
    )
    .execute(pool)
    .await?;
    Ok(r.rows_affected() == 1)
}

/// 以 fencing 方式记录失败，并按重试策略决定 `retry_wait` 或终态 `failed`。
pub async fn fail_task(
    pool: &PgPool,
    task_id: Uuid,
    worker_id: &str,
    failure: &TaskFailure,
) -> Result<bool, sqlx::Error> {
    let retryable = failure.is_retryable();
    let r = sqlx::query!(
        r#"UPDATE media_task
           SET status = CASE
                   WHEN $4::bool AND attempt_count < max_attempts THEN 'retry_wait'
                   ELSE 'failed'
               END,
               worker_id = NULL,
               lease_expires_at = NULL,
               completed_at = CASE
                   WHEN $4::bool AND attempt_count < max_attempts THEN NULL
                   ELSE COALESCE(completed_at, now())
               END,
               last_error_code = $3,
               last_error_message = $5,
               updated_at = now()
           WHERE id = $1 AND status = 'processing' AND worker_id = $2
             AND lease_expires_at > now()"#,
        task_id,
        worker_id,
        failure.code,
        retryable,
        failure.message,
    )
    .execute(pool)
    .await?;
    Ok(r.rows_affected() == 1)
}

/// 回收过期租约。
///
/// - 未达重试上限 → 回到 `pending`（可重新领取）
/// - 已达上限 → 终态 `failed`
pub async fn reclaim_expired_leases(pool: &PgPool) -> Result<u64, sqlx::Error> {
    let r = sqlx::query!(
        r#"UPDATE media_task
           SET status = CASE
                   WHEN attempt_count < max_attempts THEN 'pending'
                   ELSE 'failed'
               END,
               worker_id = NULL,
               lease_expires_at = NULL,
               completed_at = CASE
                   WHEN attempt_count < max_attempts THEN NULL
                   ELSE COALESCE(completed_at, now())
               END,
               last_error_code = 'lease_expired',
               last_error_message = 'worker lease expired before completion',
               updated_at = now()
           WHERE status = 'processing' AND lease_expires_at < now()"#
    )
    .execute(pool)
    .await?;
    Ok(r.rows_affected())
}

/// 待登记的产物（已写入 ObjectStore）。
#[derive(Debug, Clone)]
pub struct PendingArtifact {
    /// 对象键。
    pub object_key: ObjectKey,
    /// 产物种类。
    pub kind: ArtifactKind,
    /// MIME 类型。
    pub content_type: String,
    /// 字节数。
    pub byte_size: u64,
}

/// 在一个事务内登记全部产物并完成任务。
///
/// **返回 `Ok(false)` 表示租约已失效（fencing 拒绝），调用方必须清理已写产物。**
/// 任一产物登记失败则整体回滚，不会留下半套登记。
pub async fn commit_task_with_artifacts(
    pool: &PgPool,
    task_id: Uuid,
    media_asset_id: Uuid,
    worker_id: &str,
    artifacts: &[PendingArtifact],
    origin: ArtifactOrigin,
) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;

    // 1. 先校验租约（fencing）。使用 UPDATE ... RETURNING 保证原子。
    let fenced = sqlx::query!(
        r#"UPDATE media_task
           SET status = 'completed', worker_id = NULL, lease_expires_at = NULL,
               completed_at = now(), updated_at = now(),
               last_error_code = NULL, last_error_message = NULL
           WHERE id = $1 AND status = 'processing' AND worker_id = $2
             AND lease_expires_at > now()"#,
        task_id,
        worker_id,
    )
    .execute(&mut *tx)
    .await?;

    if fenced.rows_affected() != 1 {
        tx.rollback().await?;
        return Ok(false);
    }

    // 2. 登记产物（同一事务）。
    for a in artifacts {
        sqlx::query!(
            r#"INSERT INTO media_artifact
                   (media_asset_id, task_id, kind, object_key, byte_size, content_type, origin)
               VALUES ($1, $2, $3, $4, $5, $6, $7)"#,
            media_asset_id,
            task_id,
            a.kind.as_str(),
            a.object_key.as_str(),
            a.byte_size as i64,
            a.content_type,
            origin.as_str(),
        )
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;
    Ok(true)
}

/// 便于测试：直接读取任务（不经过 API crate）。
pub async fn get_task(pool: &PgPool, task_id: Uuid) -> Result<Option<MediaTask>, sqlx::Error> {
    crate::task_repo::find_task(pool, task_id).await
}
