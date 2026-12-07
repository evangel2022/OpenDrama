//! Worker 二进制入口。
//!
//! 独立进程，不与 API 请求生命周期绑定。
//!
//! **安全默认：** 默认**不允许** MockProcessor。只有显式设置
//! `WORKER_ALLOW_MOCK_PROCESSOR=1` 时才启用（仅供测试/诊断）。
//! 由于真实 FFmpeg 处理器尚未实现（T-04 BLOCKED），默认启动会直接报错退出，
//! 而不是用 Mock 冒充转码。

use std::sync::Arc;

use opendrama_media::{LocalArtifactWriter, MockProcessor, Worker, WorkerConfig};
use sqlx::postgres::PgPoolOptions;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

fn database_url() -> Result<String, String> {
    match std::env::var("DATABASE_URL") {
        Ok(u) if !u.trim().is_empty() => Ok(u),
        _ => Err("DATABASE_URL is required".into()),
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let url = match database_url() {
        Ok(u) => u,
        Err(msg) => {
            tracing::error!("{msg}");
            std::process::exit(1);
        }
    };

    let cfg = WorkerConfig::from_env();
    if let Err(msg) = cfg.validate() {
        tracing::error!(error = %msg, "invalid worker configuration");
        std::process::exit(1);
    }

    // 真实 FFmpeg 处理器尚未实现（T-04 BLOCKED）。
    // 未显式允许 Mock 时，明确拒绝启动，绝不冒充完成转码。
    if !cfg.allow_mock_processor {
        tracing::error!(
            "no real media processor is available: FFmpeg support is not implemented \
             (T-04 is BLOCKED pending an FFmpeg binary). \
             Set WORKER_ALLOW_MOCK_PROCESSOR=1 only for pipeline testing."
        );
        std::process::exit(2);
    }

    tracing::warn!(
        "MOCK PROCESSOR ENABLED — artifacts will be marked origin=mock and will NEVER \
         make media READY. This mode is for pipeline testing only."
    );

    let pool = PgPoolOptions::new()
        .max_connections(5)
        .acquire_timeout(std::time::Duration::from_secs(10))
        .connect(&url)
        .await?;

    let artifact_root =
        std::env::var("WORKER_ARTIFACT_ROOT").unwrap_or_else(|_| "/app/data".to_string());
    let writer = Arc::new(LocalArtifactWriter::new(&artifact_root)?);

    let cancel = CancellationToken::new();
    let cancel_signal = cancel.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        tracing::info!("shutdown signal received");
        cancel_signal.cancel();
    });

    let worker = Worker::new(
        pool,
        cfg,
        Arc::new(MockProcessor::succeeding()),
        writer,
        cancel,
    );

    let stats = worker.run(None).await;
    tracing::info!(?stats, "worker exited");
    Ok(())
}
