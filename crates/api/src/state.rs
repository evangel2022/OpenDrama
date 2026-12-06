//! 应用共享状态。

use std::sync::Arc;

use sqlx::PgPool;

/// 应用共享状态。
///
/// 使用 `Arc` 以便在多个请求间廉价克隆。
#[derive(Debug, Clone)]
pub struct AppState {
    pool: Arc<PgPool>,
    build_info: Arc<BuildInfo>,
}

/// 构建标识，用于健康检查中的版本信息。
#[derive(Debug, Clone)]
pub struct BuildInfo {
    /// 服务版本（来自 Cargo 包版本）。
    pub version: &'static str,
    /// 服务名称。
    pub name: &'static str,
}

impl BuildInfo {
    /// 编译期构建信息。
    pub fn current() -> Self {
        Self {
            version: env!("CARGO_PKG_VERSION"),
            name: env!("CARGO_PKG_NAME"),
        }
    }
}

impl AppState {
    /// 创建状态。
    pub fn new(pool: PgPool, build_info: BuildInfo) -> Self {
        Self {
            pool: Arc::new(pool),
            build_info: Arc::new(build_info),
        }
    }

    /// 数据库连接池。
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// 构建信息。
    pub fn build_info(&self) -> &BuildInfo {
        &self.build_info
    }
}
