//! 数据库连接、迁移与数据访问。

pub mod artifact;
pub mod content;
pub mod media;
pub mod playback;
pub mod principal;

use std::time::Duration;

use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;

/// 创建数据库连接池。
///
/// 池大小与超时保持保守，避免小规格部署时把 PostgreSQL 连接数打满。
pub async fn connect(database_url: &str) -> Result<PgPool, sqlx::Error> {
    PgPoolOptions::new()
        .max_connections(10)
        .min_connections(1)
        .acquire_timeout(Duration::from_secs(5))
        .idle_timeout(Duration::from_secs(300))
        .connect(database_url)
        .await
}

/// 执行迁移。
pub async fn run_migrations(pool: &PgPool) -> Result<(), sqlx::migrate::MigrateError> {
    sqlx::migrate!("../../migrations").run(pool).await
}

/// 检查数据库连通性。
///
/// 返回 `Ok(())` 表示数据库可查询；任何错误都视为不健康。
pub async fn ping(pool: &PgPool) -> Result<(), sqlx::Error> {
    let one: i32 = sqlx::query_scalar("SELECT 1").fetch_one(pool).await?;
    if one != 1 {
        // 理论上不会发生；若发生则说明连接状态异常。
        return Err(sqlx::Error::Protocol("unexpected ping result".into()));
    }
    Ok(())
}
