//! 身份与令牌数据访问层（T-06）。

use chrono::{DateTime, Utc};
use opendrama_domain::{Principal, PrincipalId};
use sqlx::PgPool;
use uuid::Uuid;

use crate::error::{AppError, AppResult};

#[derive(sqlx::FromRow)]
struct PrincipalRow {
    id: Uuid,
    name: String,
    disabled: bool,
    created_at: DateTime<Utc>,
}

fn to_domain(r: PrincipalRow) -> Principal {
    Principal {
        id: PrincipalId(r.id),
        name: r.name,
        disabled: r.disabled,
        created_at: r.created_at,
    }
}

/// 创建主体。
pub async fn create_principal(pool: &PgPool, name: &str) -> AppResult<Principal> {
    let row = sqlx::query_as::<_, PrincipalRow>(
        "INSERT INTO principal (name) VALUES ($1) RETURNING id, name, disabled, created_at",
    )
    .bind(name)
    .fetch_one(pool)
    .await?;
    Ok(to_domain(row))
}

/// 签发 API 令牌（返回明文一次，之后只存哈希）。
pub async fn issue_token(
    pool: &PgPool,
    principal_id: PrincipalId,
    token_hash: &str,
    expires_at: Option<DateTime<Utc>>,
) -> AppResult<()> {
    sqlx::query!(
        "INSERT INTO api_token (principal_id, token_hash, expires_at) VALUES ($1, $2, $3)",
        principal_id.as_uuid(),
        token_hash,
        expires_at,
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// 按令牌哈希解析主体。
///
/// 返回 `None` 表示令牌不存在、已撤销或已过期——**对外不区分**，避免信息泄漏。
pub async fn principal_for_token_hash(pool: &PgPool, hash: &str) -> AppResult<Option<Principal>> {
    let row = sqlx::query_as::<_, PrincipalRow>(
        r#"SELECT p.id, p.name, p.disabled, p.created_at
           FROM api_token t
           JOIN principal p ON p.id = t.principal_id
           WHERE t.token_hash = $1
             AND t.revoked = false
             AND (t.expires_at IS NULL OR t.expires_at > now())"#,
    )
    .bind(hash)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(to_domain))
}

/// 撤销某主体的全部令牌。
pub async fn revoke_tokens(pool: &PgPool, principal_id: PrincipalId) -> AppResult<u64> {
    let r = sqlx::query!(
        "UPDATE api_token SET revoked = true WHERE principal_id = $1 AND revoked = false",
        principal_id.as_uuid(),
    )
    .execute(pool)
    .await?;
    Ok(r.rows_affected())
}

/// 查询媒体资产归属。
pub async fn asset_owner(pool: &PgPool, asset_id: Uuid) -> AppResult<Option<Uuid>> {
    let v: Option<Option<Uuid>> =
        sqlx::query_scalar("SELECT owner_principal_id FROM media_asset WHERE id = $1")
            .bind(asset_id)
            .fetch_optional(pool)
            .await
            .map_err(AppError::Database)?;
    Ok(v.flatten())
}
