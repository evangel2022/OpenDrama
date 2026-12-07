//! OpenDrama Engine HTTP API.

pub mod db;
pub mod error;
pub mod models;
pub mod routes;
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
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}
