//! 应用共享状态。

use std::sync::Arc;

use sqlx::PgPool;

use crate::storage::{SharedStore, StoreWriter};

/// 应用共享状态。
///
/// 使用 `Arc` 以便在多个请求间廉价克隆。
#[derive(Clone)]
pub struct AppState {
    pool: Arc<PgPool>,
    build_info: Arc<BuildInfo>,
    store: SharedStore,
    /// 是否已配置认证。
    ///
    /// **默认拒绝原则：** 未配置认证时，受保护操作返回 503 而不是放行。
    auth_enabled: bool,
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

impl std::fmt::Debug for AppState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppState")
            .field("build_info", &self.build_info)
            .field("storage_backend", &self.store.backend())
            .field("auth_enabled", &self.auth_enabled)
            .finish_non_exhaustive()
    }
}

impl AppState {
    /// 创建状态。
    pub fn new(pool: PgPool, build_info: BuildInfo, store: SharedStore) -> Self {
        Self {
            pool: Arc::new(pool),
            build_info: Arc::new(build_info),
            store,
            auth_enabled: false,
        }
    }

    /// 设置认证是否启用。
    pub fn with_auth_enabled(mut self, enabled: bool) -> Self {
        self.auth_enabled = enabled;
        self
    }

    /// 认证是否启用。
    pub fn auth_enabled(&self) -> bool {
        self.auth_enabled
    }

    /// 数据库连接池。
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// 构建信息。
    pub fn build_info(&self) -> &BuildInfo {
        &self.build_info
    }

    /// 统一存储句柄。
    pub fn storage(&self) -> &SharedStore {
        &self.store
    }

    /// 统一的读/删能力视图。
    pub fn store(&self) -> &dyn opendrama_domain::ObjectStore {
        self.store.store()
    }

    /// 写入能力分发。
    ///
    /// `ObjectStore` trait 只暴露读/删能力；写入按后端分发到具体实现，
    /// 因为本地后端与 S3 后端的写入参数（如是否覆盖）不同。
    pub fn store_writer(&self) -> StoreWriter<'_> {
        self.store.writer()
    }
}
