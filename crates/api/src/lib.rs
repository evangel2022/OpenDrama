//! OpenDrama Engine HTTP API.

pub mod db;
pub mod error;
pub mod extract;
pub mod models;
pub mod routes;
pub mod security;
pub mod state;
pub mod storage;

use axum::routing::get;
use axum::Router;
use tower_http::trace::TraceLayer;

pub use state::{AppState, BuildInfo};
pub use storage::{StorageConfig, StorageHandle};

/// 构建完整的应用路由。
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(routes::health::healthz))
        .route("/api/v1/categories", get(routes::content::list_categories))
        .route("/api/v1/dramas", get(routes::content::list_dramas))
        .route("/api/v1/dramas/{id}", get(routes::content::get_drama))
        .route(
            "/api/v1/dramas/{id}/episodes",
            get(routes::content::list_episodes),
        )
        .route("/api/v1/tags", get(routes::content::list_tags))
        .merge(routes::upload::router())
        .merge(routes::media::router())
        // T-05：播放授权
        .merge(routes::playback::router())
        // 日志：使用脱敏 span，避免播放令牌进入日志（OD-COMMUNITY-002 A2）
        .layer(redacted_trace_layer())
        // 安全响应头：所有响应（含错误/404/302）统一带 Referrer-Policy
        .layer(axum::middleware::from_fn(security::security_headers))
        .with_state(state)
}

/// 构造**脱敏**的 `TraceLayer`。
///
/// `tower_http` 默认的 `DefaultMakeSpan` 会把完整 `uri` 写进 span；
/// 播放交付 URI 的路径里含令牌，一旦日志级别调到 `tower_http=debug` 就会泄漏。
///
/// 这里用自定义 `MakeSpan`：`uri` 字段写入 [`security::redact_uri`] 的结果，
/// 其余字段（method / version）保持默认，从而**保留诊断价值但不记录凭证**。
fn redacted_trace_layer() -> TraceLayer<
    tower_http::classify::SharedClassifier<tower_http::classify::ServerErrorsAsFailures>,
    impl Fn(&axum::http::Request<axum::body::Body>) -> tracing::Span + Clone,
> {
    TraceLayer::new_for_http().make_span_with(|req: &axum::http::Request<axum::body::Body>| {
        let redacted = security::redact_uri(&req.uri().to_string());
        tracing::info_span!(
            "request",
            method = %req.method(),
            uri = %redacted,
            version = ?req.version(),
        )
    })
}
