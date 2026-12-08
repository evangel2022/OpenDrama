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

    // ---- 处理器选择（T-04b）----
    //
    // 优先级：
    // 1. 若系统存在 `ffmpeg` 且其构建为 **LGPL**，使用真实 FfmpegProcessor；
    // 2. 若 ffmpeg 存在但为 **GPL/nonfree**，**拒绝启动**（BLOCKED_LICENSE）；
    // 3. 若不存在 ffmpeg，仅在显式允许时使用 MockProcessor（仅供管道测试）。
    //
    // 注意：`Worker<P, W>` 是泛型的（要求 `P: Sized`），因此这里用枚举
    // 而不是 `Arc<dyn MediaProcessor>`，两条分支各自以具体类型运行。
    enum Chosen {
        Real(opendrama_media::FfmpegProcessor),
        Mock(MockProcessor),
    }

    // 从环境变量读取 FFmpeg 配置（路径、编码器、分片时长）。
    // 非法配置直接拒绝启动，不做静默降级。
    let ffmpeg_cfg =
        match opendrama_media::FfmpegConfig::from_env().and_then(|c| c.validate().map(|_| c)) {
            Ok(c) => c,
            Err(msg) => {
                tracing::error!(error = %msg, "invalid FFmpeg configuration");
                std::process::exit(1);
            }
        };
    tracing::info!(
        ffmpeg = %ffmpeg_cfg.ffmpeg_path.display(),
        ffprobe = %ffmpeg_cfg.ffprobe_path.display(),
        video_codec = %ffmpeg_cfg.video_codec,
        hls_time = ffmpeg_cfg.hls_time,
        "FFmpeg configuration loaded"
    );

    let chosen = match ffmpeg_buildconf(&ffmpeg_cfg.ffmpeg_path).await {
        Some(buildconf) => {
            let proc = opendrama_media::FfmpegProcessor::new(ffmpeg_cfg, &buildconf);
            let license = proc.license().clone();
            if license.is_usable() {
                tracing::info!(
                    license = %license.describe(),
                    "using real FFmpeg processor"
                );
                Chosen::Real(proc)
            } else {
                // 许可证边界不明确 → 明确阻断，绝不冒充成功
                tracing::error!(
                    license = %license.describe(),
                    "BLOCKED_LICENSE: FFmpeg build is not LGPL-safe; refusing to start. \
                     Real transcoding will not be performed and no artifacts will be \
                     produced. Provide an LGPL-built FFmpeg (without --enable-gpl / \
                     --enable-nonfree / libx264) to enable real processing."
                );
                std::process::exit(3);
            }
        }
        None => {
            if !cfg.allow_mock_processor {
                tracing::error!(
                    "no media processor available: ffmpeg not found on PATH. \
                     Set WORKER_ALLOW_MOCK_PROCESSOR=1 only for pipeline testing."
                );
                std::process::exit(2);
            }
            tracing::warn!(
                "MOCK PROCESSOR ENABLED — artifacts will be marked origin=mock and will \
                 NEVER make media READY. This mode is for pipeline testing only."
            );
            Chosen::Mock(MockProcessor::succeeding())
        }
    };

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

    let stats = match chosen {
        Chosen::Real(p) => {
            let worker = Worker::new(pool, cfg, Arc::new(p), writer, cancel);
            worker.run(None).await
        }
        Chosen::Mock(p) => {
            let worker = Worker::new(pool, cfg, Arc::new(p), writer, cancel);
            worker.run(None).await
        }
    };

    tracing::info!(?stats, "worker exited");
    Ok(())
}

/// 运行 `ffmpeg -buildconf` 并返回输出；找不到二进制时返回 `None`。
async fn ffmpeg_buildconf(path: &std::path::Path) -> Option<String> {
    let output = tokio::process::Command::new(path)
        .args(["-hide_banner", "-buildconf"])
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .ok()?;

    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    Some(text)
}
