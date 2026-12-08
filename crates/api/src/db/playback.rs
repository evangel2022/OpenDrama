//! 播放授权数据访问层（T-05）。

use chrono::{DateTime, Utc};
use opendrama_domain::PlaybackGrant;
use sqlx::PgPool;
use uuid::Uuid;

use crate::error::{AppError, AppResult};

#[derive(sqlx::FromRow)]
struct GrantRow {
    id: Uuid,
    media_asset_id: Uuid,
    token_hash: String,
    expires_at: DateTime<Utc>,
    revoked: bool,
    created_at: DateTime<Utc>,
}

fn to_domain(r: GrantRow) -> PlaybackGrant {
    PlaybackGrant {
        id: r.id,
        media_asset_id: r.media_asset_id,
        token_hash: r.token_hash,
        expires_at: r.expires_at,
        revoked: r.revoked,
        created_at: r.created_at,
    }
}

const COLUMNS: &str = "id, media_asset_id, token_hash, expires_at, revoked, created_at";

/// 插入授权记录。
pub async fn insert(
    pool: &PgPool,
    asset_id: Uuid,
    token_hash: &str,
    expires_at: DateTime<Utc>,
) -> AppResult<PlaybackGrant> {
    let row = sqlx::query_as::<_, GrantRow>(&format!(
        r#"INSERT INTO playback_grant (media_asset_id, token_hash, expires_at)
           VALUES ($1, $2, $3)
           RETURNING {COLUMNS}"#
    ))
    .bind(asset_id)
    .bind(token_hash)
    .bind(expires_at)
    .fetch_one(pool)
    .await?;
    Ok(to_domain(row))
}

/// 按令牌哈希查询（含撤销/过期信息）。
pub async fn find_by_token_hash(pool: &PgPool, hash: &str) -> AppResult<Option<PlaybackGrant>> {
    let row = sqlx::query_as::<_, GrantRow>(&format!(
        "SELECT {COLUMNS} FROM playback_grant WHERE token_hash = $1"
    ))
    .bind(hash)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(to_domain))
}

/// 撤销某资产的全部未撤销授权。
pub async fn revoke_all_for_asset(pool: &PgPool, asset_id: Uuid) -> AppResult<u64> {
    let r = sqlx::query!(
        "UPDATE playback_grant SET revoked = true WHERE media_asset_id = $1 AND revoked = false",
        asset_id,
    )
    .execute(pool)
    .await?;
    Ok(r.rows_affected())
}

/// 统计有效授权数（测试用）。
pub async fn count_valid_for_asset(pool: &PgPool, asset_id: Uuid) -> AppResult<i64> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM playback_grant
         WHERE media_asset_id = $1 AND revoked = false AND expires_at > now()",
    )
    .bind(asset_id)
    .fetch_one(pool)
    .await
    .map_err(AppError::Database)?;
    Ok(n)
}
