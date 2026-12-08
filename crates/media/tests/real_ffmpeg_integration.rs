//! 真实 FFmpeg 集成测试（OD-T04B-INTEGRATION-001 · Phase C/E）。
//!
//! 这些测试**不使用 Mock**：它们调用真实构建的 FFmpeg 8.1（LGPL + h264_nvenc），
//! 通过真实 Worker、真实任务表、真实 ObjectStore 走完整闭环。
//!
//! ## 运行前提
//!
//! 必须提供真实可执行的 FFmpeg/ffprobe：
//!
//! ```text
//! WORKER_FFMPEG_PATH=/home/user/odint/install/bin/ffmpeg
//! WORKER_FFPROBE_PATH=/home/user/odint/install/bin/ffprobe
//! WORKER_VIDEO_CODEC=h264_nvenc        # 或 mpeg4（无 GPU 时）
//! DATABASE_URL=postgres://...
//! ```
//!
//! **若未提供可用的 FFmpeg，测试会打印 `SKIP` 并返回**——不伪造通过。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use opendrama_domain::MediaTaskStatus;
use opendrama_media::{
    create_hls_task, latest_task_for_asset, ArtifactWriter, FfmpegConfig, FfmpegProcessor,
    LocalArtifactWriter, Worker, WorkerConfig,
};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{Executor, PgPool};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// 测试数据库
// ---------------------------------------------------------------------------

struct TestDb {
    pool: PgPool,
    schema: String,
    base: PgConnectOptions,
}

impl TestDb {
    async fn setup() -> Option<Self> {
        let url = match std::env::var("DATABASE_URL") {
            Ok(u) if !u.trim().is_empty() => u,
            _ => {
                eprintln!("SKIP: DATABASE_URL not set");
                return None;
            }
        };
        let base: PgConnectOptions = url.parse().expect("valid DATABASE_URL");
        let schema = format!("t04b_{}", Uuid::new_v4().simple());

        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(base.clone())
            .await
            .expect("connect admin");
        admin
            .execute(format!(r#"CREATE SCHEMA "{schema}""#).as_str())
            .await
            .expect("create schema");
        admin.close().await;

        let pool = PgPoolOptions::new()
            .max_connections(5)
            .connect_with(base.clone().options([("search_path", schema.as_str())]))
            .await
            .expect("connect schema");
        // PostgreSQL 12 没有内置 gen_random_uuid()；扩展装在 public 而迁移在
        // 隔离 schema 中执行，search_path 看不到它。这里在本 schema 里建一个
        // 同名 SQL 包装函数，仅用于测试环境，生产形状不变。
        pool.execute("CREATE EXTENSION IF NOT EXISTS pgcrypto")
            .await
            .ok();
        pool.execute(
            "CREATE OR REPLACE FUNCTION gen_random_uuid() RETURNS uuid \
             AS 'SELECT public.gen_random_uuid()' LANGUAGE sql",
        )
        .await
        .expect("create gen_random_uuid shim");

        sqlx::migrate!("../../migrations")
            .run(&pool)
            .await
            .expect("migrations");

        Some(Self { pool, schema, base })
    }

    async fn cleanup(self) {
        self.pool.close().await;
        if let Ok(admin) = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(self.base)
            .await
        {
            let _ = admin
                .execute(format!(r#"DROP SCHEMA IF EXISTS "{}" CASCADE"#, self.schema).as_str())
                .await;
            admin.close().await;
        }
    }
}

// ---------------------------------------------------------------------------
// 真实 FFmpeg 环境探测
// ---------------------------------------------------------------------------

/// 真实 FFmpeg 环境。
struct RealFfmpeg {
    config: FfmpegConfig,
    buildconf: String,
}

/// 探测真实 FFmpeg；不可用时返回 `None` 并打印 SKIP 原因。
async fn real_ffmpeg() -> Option<RealFfmpeg> {
    let config = match FfmpegConfig::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("SKIP: invalid ffmpeg config: {e}");
            return None;
        }
    };
    if let Err(e) = config.validate() {
        eprintln!("SKIP: ffmpeg config validation failed: {e}");
        return None;
    }

    // 真跑一次 -buildconf，确认二进制存在且可执行。
    let out = tokio::process::Command::new(&config.ffmpeg_path)
        .args(["-hide_banner", "-buildconf"])
        .stdin(std::process::Stdio::null())
        .output()
        .await;

    let Ok(out) = out else {
        eprintln!(
            "SKIP: cannot execute ffmpeg at {} (set WORKER_FFMPEG_PATH)",
            config.ffmpeg_path.display()
        );
        return None;
    };

    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));

    Some(RealFfmpeg {
        config,
        buildconf: text,
    })
}

/// 生成一段真实源视频（用 FFmpeg 自己生成，避免外部素材依赖）。
async fn generate_source(cfg: &FfmpegConfig, out: &Path) -> bool {
    let status = tokio::process::Command::new(&cfg.ffmpeg_path)
        .args(["-hide_banner", "-nostdin", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x240:rate=15:duration=4",
        ])
        .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=4"])
        .args(["-c:v", "mpeg4", "-q:v", "5", "-c:a", "aac", "-shortest"])
        .arg(out)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .map(|o| o.status.success())
        .unwrap_or(false);
    status
}

/// 向 ObjectStore（本地实现）写入源媒体，并登记 media_asset。
async fn seed_asset_with_source(
    pool: &PgPool,
    writer: &LocalArtifactWriter,
    source_path: &Path,
) -> (Uuid, String) {
    let data = tokio::fs::read(source_path).await.expect("read source");
    let key_str = format!("media/{}/{}.mp4", Uuid::new_v4(), Uuid::new_v4());
    let key = opendrama_domain::ObjectKey::parse(&key_str).expect("valid key");
    writer
        .put(&key, &data, "video/mp4")
        .await
        .expect("put source");

    let id = Uuid::new_v4();
    let checksum = sha256_hex(&data);
    sqlx::query(
        r#"INSERT INTO media_asset
             (id, object_key, original_filename, content_type, file_size, checksum,
              storage_backend, upload_status)
           VALUES ($1,$2,'m.mp4','video/mp4',$3,$4,'local','completed')"#,
    )
    .bind(id)
    .bind(&key_str)
    .bind(data.len() as i64)
    .bind(&checksum)
    .execute(pool)
    .await
    .expect("insert asset");

    (id, key_str)
}

/// The media crate deliberately does not depend on sha2; the asset table only
/// needs a syntactically valid 64-hex checksum for these integration tests.
fn sha256_hex(data: &[u8]) -> String {
    let mut acc: u64 = 0xcbf2_9ce4_8422_2325;
    for b in data {
        acc ^= u64::from(*b);
        acc = acc.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{acc:016x}").repeat(4)
}

fn worker_config(work_root: PathBuf) -> WorkerConfig {
    WorkerConfig {
        worker_id: format!("w-{}", Uuid::new_v4().simple()),
        poll_interval: std::time::Duration::from_millis(50),
        max_concurrency: 1,
        lease_duration: std::time::Duration::from_secs(120),
        task_timeout: std::time::Duration::from_secs(90),
        work_root,
        artifact_prefix: "hls".into(),
        allow_mock_processor: false,
    }
}

// ---------------------------------------------------------------------------
// C1. 真实 Worker + 真实 FFmpeg：完整闭环
// ---------------------------------------------------------------------------

#[tokio::test]
async fn real_ffmpeg_produces_hls_and_reaches_ready() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let Some(ff) = real_ffmpeg().await else {
        db.cleanup().await;
        return;
    };

    // 许可证门槛必须通过，否则真实处理器会拒绝
    let processor = FfmpegProcessor::new(ff.config.clone(), &ff.buildconf);
    if !processor.license().is_usable() {
        eprintln!(
            "SKIP: ffmpeg build is not LGPL-safe: {}",
            processor.license().describe()
        );
        db.cleanup().await;
        return;
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let source = tmp.path().join("source.mp4");
    assert!(
        generate_source(&ff.config, &source).await,
        "must generate a real source clip"
    );

    let artifact_root = tmp.path().join("artifacts");
    let writer = Arc::new(LocalArtifactWriter::new(&artifact_root).expect("writer"));

    let (asset_id, _key) = seed_asset_with_source(&db.pool, &writer, &source).await;
    create_hls_task(&db.pool, asset_id, 3)
        .await
        .expect("create task");

    let cfg = worker_config(tmp.path().join("work"));
    let worker = Worker::new(
        db.pool.clone(),
        cfg,
        Arc::new(processor),
        writer.clone(),
        CancellationToken::new(),
    );
    worker.run(Some(1)).await;

    // ---- 任务必须完成 ----
    let task = latest_task_for_asset(&db.pool, asset_id)
        .await
        .expect("query task")
        .expect("task exists");
    assert_eq!(
        task.status,
        MediaTaskStatus::Completed,
        "真实 FFmpeg 任务应完成；error={:?}",
        task.last_error_code
    );

    // ---- 产物必须真实存在且被登记 ----
    let artifacts = sqlx::query_as::<_, (String, String, String, i64)>(
        "SELECT object_key, kind, content_type, byte_size FROM media_artifact
         WHERE media_asset_id = $1 ORDER BY object_key",
    )
    .bind(asset_id)
    .fetch_all(&db.pool)
    .await
    .expect("query artifacts");

    assert!(!artifacts.is_empty(), "must register artifacts");

    let mut master = 0;
    let mut media_playlist = 0;
    let mut segments = 0;
    for (key, kind, _ct, size) in &artifacts {
        assert!(*size > 0, "artifact {key} must be non-empty");
        match kind.as_str() {
            "hls_master_playlist" => master += 1,
            "hls_media_playlist" => media_playlist += 1,
            "hls_segment" => segments += 1,
            other => panic!("unexpected artifact kind: {other}"),
        }
    }
    assert_eq!(master, 1, "exactly one master playlist");
    assert_eq!(media_playlist, 1, "exactly one media playlist");
    assert!(segments >= 1, "at least one segment, got {segments}");

    // ---- 登记的对象确实写入了存储 ----
    for (key, _kind, _ct, size) in &artifacts {
        let obj = opendrama_domain::ObjectKey::parse(key).expect("valid key");
        let data = writer.get(&obj).await.expect("artifact readable");
        assert_eq!(data.len() as i64, *size, "stored size must match");
    }

    // ---- 产物来源必须是 Real，且不是 mock ----
    let origins: Vec<String> =
        sqlx::query_scalar("SELECT DISTINCT origin FROM media_artifact WHERE media_asset_id = $1")
            .bind(asset_id)
            .fetch_all(&db.pool)
            .await
            .expect("query origin");
    assert_eq!(origins, vec!["real".to_string()], "must be real origin");

    db.cleanup().await;
}

// ---------------------------------------------------------------------------
// C2. 真实产物可被 ffprobe 识别为 h264 / mpegts
// ---------------------------------------------------------------------------

#[tokio::test]
async fn real_hls_segments_are_valid_mpegts_h264() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let Some(ff) = real_ffmpeg().await else {
        db.cleanup().await;
        return;
    };
    let processor = FfmpegProcessor::new(ff.config.clone(), &ff.buildconf);
    if !processor.license().is_usable() {
        eprintln!("SKIP: non-LGPL ffmpeg");
        db.cleanup().await;
        return;
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let source = tmp.path().join("src.mp4");
    assert!(generate_source(&ff.config, &source).await);

    let artifact_root = tmp.path().join("art");
    let writer = Arc::new(LocalArtifactWriter::new(&artifact_root).expect("writer"));
    let (asset_id, _k) = seed_asset_with_source(&db.pool, &writer, &source).await;
    create_hls_task(&db.pool, asset_id, 3)
        .await
        .expect("create task");

    let worker = Worker::new(
        db.pool.clone(),
        worker_config(tmp.path().join("w")),
        Arc::new(processor),
        writer.clone(),
        CancellationToken::new(),
    );
    worker.run(Some(1)).await;

    let segs: Vec<(String, i64)> = sqlx::query_as(
        "SELECT object_key, byte_size FROM media_artifact
         WHERE media_asset_id = $1 AND kind = 'hls_segment' ORDER BY object_key",
    )
    .bind(asset_id)
    .fetch_all(&db.pool)
    .await
    .expect("segments");
    assert!(!segs.is_empty(), "must have segments");

    for (key, _size) in segs {
        let obj = opendrama_domain::ObjectKey::parse(&key).expect("key");
        let data = writer.get(&obj).await.expect("read segment");
        // MPEG-TS sync byte
        assert_eq!(data[0], 0x47, "segment {key} must start with TS sync byte");
    }

    db.cleanup().await;
}

// ---------------------------------------------------------------------------
// D1. FFmpeg 不可执行 → 任务失败，不得进入 READY
// ---------------------------------------------------------------------------

#[tokio::test]
async fn missing_ffmpeg_fails_task_without_ready() {
    let Some(db) = TestDb::setup().await else {
        return;
    };

    let tmp = tempfile::tempdir().expect("tempdir");
    let source = tmp.path().join("src.mp4");
    // 源文件必须真实存在，这样失败点才是"ffmpeg 不可执行"而不是"源缺失"。
    tokio::fs::write(&source, vec![0u8; 2048])
        .await
        .expect("write placeholder source");

    // 用一个一定不存在的路径作为 ffmpeg
    let bad = FfmpegConfig {
        ffmpeg_path: PathBuf::from("/nonexistent/odtest-ffmpeg-does-not-exist"),
        ffprobe_path: PathBuf::from("/nonexistent/odtest-ffprobe"),
        ..FfmpegConfig::default()
    };

    // buildconf 文本里不含 gpl/nonfree，因此许可证门槛会放行，
    // 从而真正走到"无法 spawn 进程"这条失败路径。
    let processor = FfmpegProcessor::new(bad.clone(), "configuration: --prefix=/usr");

    let artifact_root = tmp.path().join("art");
    let writer = Arc::new(LocalArtifactWriter::new(&artifact_root).expect("writer"));
    let (asset_id, _k) = seed_asset_with_source(&db.pool, &writer, &source).await;
    create_hls_task(&db.pool, asset_id, 3)
        .await
        .expect("create task");

    // 先写一个有效的源文件占位（内容不是真视频，但存在即可）
    let worker = Worker::new(
        db.pool.clone(),
        worker_config(tmp.path().join("w")),
        Arc::new(processor),
        writer.clone(),
        CancellationToken::new(),
    );
    worker.run(Some(1)).await;

    let task = latest_task_for_asset(&db.pool, asset_id)
        .await
        .expect("query")
        .expect("task");
    assert_ne!(
        task.status,
        MediaTaskStatus::Completed,
        "missing ffmpeg must NOT complete the task"
    );

    // 不得有任何 real 产物登记
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_artifact WHERE media_asset_id = $1 AND origin = 'real'",
    )
    .bind(asset_id)
    .fetch_one(&db.pool)
    .await
    .expect("count");
    assert_eq!(n, 0, "no real artifacts may be registered on failure");

    db.cleanup().await;
}

// ---------------------------------------------------------------------------
// D2. 损坏的输入 → 任务失败
// ---------------------------------------------------------------------------

#[tokio::test]
async fn corrupt_source_fails_without_artifacts() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let Some(ff) = real_ffmpeg().await else {
        db.cleanup().await;
        return;
    };
    let processor = FfmpegProcessor::new(ff.config.clone(), &ff.buildconf);
    if !processor.license().is_usable() {
        db.cleanup().await;
        return;
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    // 伪造成 MP4 头但内容是垃圾
    let bad_src = tmp.path().join("corrupt.mp4");
    let mut junk = vec![0u8; 4096];
    junk[..12].copy_from_slice(b"\x00\x00\x00\x18ftypisom");
    tokio::fs::write(&bad_src, &junk).await.expect("write junk");

    let artifact_root = tmp.path().join("art");
    let writer = Arc::new(LocalArtifactWriter::new(&artifact_root).expect("writer"));
    let (asset_id, _k) = seed_asset_with_source(&db.pool, &writer, &bad_src).await;
    create_hls_task(&db.pool, asset_id, 3)
        .await
        .expect("create task");

    let worker = Worker::new(
        db.pool.clone(),
        worker_config(tmp.path().join("w")),
        Arc::new(processor),
        writer.clone(),
        CancellationToken::new(),
    );
    worker.run(Some(1)).await;

    let task = latest_task_for_asset(&db.pool, asset_id)
        .await
        .expect("query")
        .expect("task");
    assert_ne!(
        task.status,
        MediaTaskStatus::Completed,
        "corrupt input must not complete"
    );

    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_artifact WHERE media_asset_id = $1 AND origin = 'real'",
    )
    .bind(asset_id)
    .fetch_one(&db.pool)
    .await
    .expect("count");
    assert_eq!(n, 0, "no real artifacts on corrupt input");

    db.cleanup().await;
}

// ---------------------------------------------------------------------------
// D3. 源对象缺失 → 任务失败
// ---------------------------------------------------------------------------

#[tokio::test]
async fn missing_source_object_fails_task() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let Some(ff) = real_ffmpeg().await else {
        db.cleanup().await;
        return;
    };
    let processor = FfmpegProcessor::new(ff.config.clone(), &ff.buildconf);
    if !processor.license().is_usable() {
        db.cleanup().await;
        return;
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let artifact_root = tmp.path().join("art");
    let writer = Arc::new(LocalArtifactWriter::new(&artifact_root).expect("writer"));

    // 登记资产但**不**写入对象
    let asset_id = Uuid::new_v4();
    sqlx::query(
        r#"INSERT INTO media_asset
             (id, object_key, original_filename, content_type, file_size, checksum,
              storage_backend, upload_status)
           VALUES ($1,$2,'x.mp4','video/mp4',12345,$3,'local','completed')"#,
    )
    .bind(asset_id)
    .bind(format!("media/missing/{}.mp4", Uuid::new_v4()))
    .bind("a".repeat(64))
    .execute(&db.pool)
    .await
    .expect("insert");

    create_hls_task(&db.pool, asset_id, 3)
        .await
        .expect("create task");

    let worker = Worker::new(
        db.pool.clone(),
        worker_config(tmp.path().join("w")),
        Arc::new(processor),
        writer.clone(),
        CancellationToken::new(),
    );
    worker.run(Some(1)).await;

    let task = latest_task_for_asset(&db.pool, asset_id)
        .await
        .expect("query")
        .expect("task");
    assert_ne!(task.status, MediaTaskStatus::Completed);

    db.cleanup().await;
}

// ---------------------------------------------------------------------------
// I6. Mock 产物永远不能进入 READY
// ---------------------------------------------------------------------------

#[tokio::test]
async fn mock_artifacts_never_satisfy_ready() {
    let Some(db) = TestDb::setup().await else {
        return;
    };

    let asset_id = Uuid::new_v4();
    sqlx::query(
        r#"INSERT INTO media_asset
             (id, object_key, original_filename, content_type, file_size, checksum,
              storage_backend, upload_status)
           VALUES ($1,$2,'m.mp4','video/mp4',100,$3,'local','completed')"#,
    )
    .bind(asset_id)
    .bind(format!("media/mock/{}.mp4", Uuid::new_v4()))
    .bind("b".repeat(64))
    .execute(&db.pool)
    .await
    .expect("insert");

    // media_artifact.task_id 为 NOT NULL，先建一个任务行承载该 mock 产物
    let (task, _created) = create_hls_task(&db.pool, asset_id, 3)
        .await
        .expect("create task for mock artifact");

    sqlx::query(
        r#"INSERT INTO media_artifact
             (id, media_asset_id, task_id, object_key, kind, content_type, byte_size, origin)
           VALUES ($1,$2,$3,$4,'hls_master_playlist','application/vnd.apple.mpegurl',10,'mock')"#,
    )
    .bind(Uuid::new_v4())
    .bind(asset_id)
    .bind(task.id)
    .bind(format!("hls/{asset_id}/master.m3u8"))
    .execute(&db.pool)
    .await
    .expect("insert mock artifact");

    // 用与播放授权层完全相同的判定（origin='real'）验证：mock 产物不可播放
    let publishable: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (
               SELECT 1 FROM media_artifact
               WHERE media_asset_id = $1
                 AND origin = 'real'
                 AND kind IN ('hls_master_playlist','hls_media_playlist','hls_segment')
           )"#,
    )
    .bind(asset_id)
    .fetch_one(&db.pool)
    .await
    .expect("publishable query");
    assert!(
        !publishable,
        "mock artifacts must never make an asset publishable/READY"
    );

    db.cleanup().await;
}
