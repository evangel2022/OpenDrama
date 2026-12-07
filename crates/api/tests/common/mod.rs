//! 集成测试公共基建。
//!
//! - 每个用例使用独立 schema 隔离数据库；
//! - 每个用例使用独立临时目录隔离本地存储；
//! - 测试结束清理 schema 与临时目录。

#![allow(dead_code)]

use std::path::PathBuf;

use opendrama_api::storage::LocalStorage;
use opendrama_api::{router, AppState, BuildInfo, StorageHandle};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{Executor, PgPool};
use uuid::Uuid;

/// 隔离的测试数据库句柄。
pub struct TestDb {
    /// 指向临时 schema 的连接池。
    pub pool: PgPool,
    /// 临时 schema 名称。
    pub schema: String,
    /// 用于创建/删除 schema 的基础连接参数。
    base_opts: PgConnectOptions,
}

impl TestDb {
    /// 创建独立 schema 并执行全部迁移。
    ///
    /// 若未配置 `DATABASE_URL`，返回 `None`；调用方据此跳过测试。
    /// CI 与本地开发环境都会配置该变量，因此不会静默跳过。
    pub async fn setup() -> Option<Self> {
        let url = match std::env::var("DATABASE_URL") {
            Ok(url) if !url.trim().is_empty() => url,
            _ => {
                eprintln!("DATABASE_URL not set: skipping database integration test");
                return None;
            }
        };

        let base_opts: PgConnectOptions = url
            .parse()
            .expect("DATABASE_URL must be a valid PostgreSQL connection string");

        let schema = format!("test_{}", Uuid::new_v4().simple());

        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(base_opts.clone())
            .await
            .expect("cannot connect to test database");

        admin
            .execute(format!("CREATE SCHEMA \"{schema}\"").as_str())
            .await
            .expect("cannot create isolated test schema");
        admin.close().await;

        let pool = PgPoolOptions::new()
            .max_connections(5)
            .connect_with(
                base_opts
                    .clone()
                    .options([("search_path", schema.as_str())]),
            )
            .await
            .expect("cannot connect to isolated schema");

        sqlx::migrate!("../../migrations")
            .run(&pool)
            .await
            .expect("migrations must apply to isolated schema");

        Some(Self {
            pool,
            schema,
            base_opts,
        })
    }

    /// 删除临时 schema 并关闭连接池。
    pub async fn cleanup(self) {
        self.pool.close().await;
        if let Ok(admin) = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(self.base_opts)
            .await
        {
            let _ = admin
                .execute(format!("DROP SCHEMA IF EXISTS \"{}\" CASCADE", self.schema).as_str())
                .await;
            admin.close().await;
        }
    }
}

/// 临时存储目录，`Drop` 时删除。
pub struct TestStorage {
    pub root: PathBuf,
}

impl TestStorage {
    /// 创建一个全新的临时根目录。
    pub fn new() -> Self {
        let root = std::env::temp_dir().join(format!("od-test-store-{}", Uuid::new_v4().simple()));
        Self { root }
    }

    /// 构造指向该目录的本地存储句柄。
    pub async fn handle(&self) -> StorageHandle {
        let local = LocalStorage::new(&self.root)
            .await
            .expect("cannot create local storage root");
        StorageHandle::local(local)
    }
}

impl Default for TestStorage {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for TestStorage {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// 用给定连接池与存储构建应用状态（供测试使用）。
pub fn test_state(pool: &PgPool, storage: StorageHandle) -> AppState {
    AppState::new(pool.clone(), BuildInfo::current(), storage)
}

/// 用默认本地存储构建应用路由（内容类测试使用）。
pub async fn app_with_local_storage(pool: &PgPool, storage: &TestStorage) -> axum::Router {
    router(test_state(pool, storage.handle().await))
}
