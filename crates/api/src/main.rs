//! OpenDrama Engine API 二进制入口。

use std::net::SocketAddr;
use std::time::Duration;

use opendrama_api::{db, router, AppState, BuildInfo};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::PgPool;
use tracing_subscriber::EnvFilter;

/// 读取 `PORT`，默认 8080。
fn port_from_env() -> u16 {
    std::env::var("PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8080)
}

/// 读取并校验必需的 `DATABASE_URL`。
fn database_url_from_env() -> Result<String, String> {
    match std::env::var("DATABASE_URL") {
        Ok(url) if !url.trim().is_empty() => Ok(url),
        _ => Err("DATABASE_URL environment variable is required and must not be empty".to_string()),
    }
}

/// 建立连接池。容器启动时 PostgreSQL 可能尚未就绪，因此带少量重试。
async fn connect_with_retry(database_url: &str, attempts: u32) -> Result<PgPool, sqlx::Error> {
    let mut last_err = None;
    for attempt in 1..=attempts {
        match PgPoolOptions::new()
            .max_connections(10)
            .min_connections(1)
            .acquire_timeout(Duration::from_secs(5))
            .idle_timeout(Duration::from_secs(300))
            .connect(database_url)
            .await
        {
            Ok(pool) => return Ok(pool),
            Err(err) => {
                tracing::warn!(attempt, error = %err, "database connection failed, retrying");
                last_err = Some(err);
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }
    Err(last_err.expect("attempts >= 1"))
}

/// 获取一个不打印数据库凭据的连接选项，仅用于日志中的主机信息。
fn safe_db_target(database_url: &str) -> String {
    match database_url.parse::<PgConnectOptions>() {
        Ok(opts) => format!(
            "{}:{}/{}",
            opts.get_host(),
            opts.get_port(),
            options_db(&opts)
        ),
        Err(_) => "<unparsed>".to_string(),
    }
}

fn options_db(opts: &PgConnectOptions) -> String {
    opts.get_database().unwrap_or("<none>").to_string()
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,tower_http=info")),
        )
        .init();

    let database_url = match database_url_from_env() {
        Ok(url) => url,
        Err(msg) => {
            tracing::error!("{msg}");
            std::process::exit(1);
        }
    };

    tracing::info!(target = %safe_db_target(&database_url), "connecting to database");

    let pool = connect_with_retry(&database_url, 30).await?;

    db::run_migrations(&pool).await?;
    tracing::info!("database migrations applied");

    // 媒体存储：根据环境变量选择本地或 S3 兼容后端。
    let storage_config = opendrama_api::StorageConfig::from_env();
    let storage = match storage_config.build().await {
        Ok(handle) => handle,
        Err(err) => {
            // 存储配置错误必须在启动阶段暴露，而不是等到第一次上传才失败。
            tracing::error!(error = %err, "media storage initialization failed");
            return Err(format!("media storage initialization failed: {err}").into());
        }
    };
    tracing::info!(
        backend = %storage.backend(),
        "media storage initialized"
    );

    // 认证开关：**默认启用**（安全默认）。
    //
    // 受保护路由（上传、上传查询、播放授权）要求 `Authorization: Bearer <token>`。
    // 若认证未启用，这些路由会统一返回 503 `auth_not_configured` 而不是放行——
    // 但在 Community 0.1.0 中它们本就应当可用，因此默认开启。
    //
    // 只有在明确设置了 `AUTH_ENABLED=false`（例如本地调试）时才关闭；
    // 关闭后受保护操作一律被拒绝，绝不会变成匿名可访问。
    let auth_enabled = match std::env::var("AUTH_ENABLED") {
        Ok(v) => match v.trim().to_ascii_lowercase().as_str() {
            "false" | "0" | "no" | "off" => {
                tracing::warn!(
                    "AUTH_ENABLED=false: protected endpoints will reject all requests (503)"
                );
                false
            }
            _ => true,
        },
        Err(_) => true,
    };
    tracing::info!(auth_enabled, "authentication configuration loaded");

    let state = AppState::new(pool, BuildInfo::current(), storage).with_auth_enabled(auth_enabled);
    let app = router(state);

    let port = port_from_env();
    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(%addr, version = BuildInfo::current().version, "OpenDrama API listening");

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    Ok(())
}

/// 等待 Ctrl-C 或 SIGTERM（容器停止信号）。
async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            tracing::error!(error = %err, "failed to install Ctrl+C handler");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(err) => tracing::error!(error = %err, "failed to install SIGTERM handler"),
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }

    tracing::info!("shutdown signal received");
}
