//! 健康检查。

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use serde::Serialize;

use crate::db;
use crate::state::AppState;

/// 健康检查响应体。
#[derive(Debug, Serialize)]
pub struct HealthResponse {
    /// 总体状态：`ok` 或 `degraded`。
    pub status: &'static str,
    /// API 进程自身状态。
    pub api: ComponentStatus,
    /// PostgreSQL 连通状态。
    pub database: ComponentStatus,
    /// 服务构建标识。
    pub build: BuildInfo,
}

/// 单个组件状态。
#[derive(Debug, Serialize)]
pub struct ComponentStatus {
    /// `ok` / `error`。
    pub status: &'static str,
    /// 查询耗时（毫秒），仅数据库组件提供。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<f64>,
    /// 错误说明（仅失败时出现）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// 构建标识。
#[derive(Debug, Serialize)]
pub struct BuildInfo {
    pub name: &'static str,
    pub version: &'static str,
}

impl ComponentStatus {
    fn ok() -> Self {
        Self {
            status: "ok",
            latency_ms: None,
            error: None,
        }
    }

    fn ok_with_latency(ms: f64) -> Self {
        Self {
            status: "ok",
            latency_ms: Some(ms),
            error: None,
        }
    }

    fn error(message: String) -> Self {
        Self {
            status: "error",
            latency_ms: None,
            error: Some(message),
        }
    }
}

/// `GET /healthz`
///
/// 只有 API **和** 数据库同时健康时才返回 200；数据库不可用时返回 503。
/// 仅进程存活不足以判定健康。
pub async fn healthz(State(state): State<AppState>) -> impl IntoResponse {
    let started = std::time::Instant::now();
    let db_result = db::ping(state.pool()).await;
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;

    let (database, status_code, overall) = match db_result {
        Ok(()) => (
            ComponentStatus::ok_with_latency(elapsed_ms),
            StatusCode::OK,
            "ok",
        ),
        Err(err) => {
            tracing::warn!(error = %err, "health check: database unavailable");
            (
                ComponentStatus::error(format!("unavailable: {err}")),
                StatusCode::SERVICE_UNAVAILABLE,
                "degraded",
            )
        }
    };

    let body = HealthResponse {
        status: overall,
        api: ComponentStatus::ok(),
        database,
        build: BuildInfo {
            name: state.build_info().name,
            version: state.build_info().version,
        },
    };

    (status_code, Json(body))
}
