//! 媒体资产数据访问层。

use chrono::{DateTime, Utc};
use opendrama_domain::{MediaAsset, StorageBackend, UploadStatus};
use sqlx::PgPool;
use uuid::Uuid;

use crate::error::{AppError, AppResult};

/// 媒体资产查询行（与 SELECT 列一一对应）。
///
/// 枚举/字符串字段以 `String` 取回，再在转换时校验为领域类型，
/// 从而避免数据库出现未知值时静默降级。
#[derive(sqlx::FromRow)]
struct AssetRow {
    id: Uuid,
    object_key: String,
    original_filename: String,
    content_type: String,
    file_size: i64,
    checksum: String,
    storage_backend: String,
    upload_status: String,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

/// 新建媒体资产所需的字段。
pub struct NewMediaAsset<'a> {
    pub id: Uuid,
    pub object_key: &'a str,
    pub original_filename: &'a str,
    pub content_type: &'a str,
    pub file_size: i64,
    pub checksum: &'a str,
    pub storage_backend: StorageBackend,
    pub upload_status: UploadStatus,
    /// 归属主体（T-06）。新上传**必须**填写。
    pub owner_principal_id: Option<Uuid>,
}

/// 插入一条媒体资产记录。
pub async fn insert(pool: &PgPool, asset: &NewMediaAsset<'_>) -> AppResult<MediaAsset> {
    let row = sqlx::query_as!(
        AssetRow,
        r#"
        INSERT INTO media_asset
            (id, object_key, original_filename, content_type, file_size,
             checksum, storage_backend, upload_status, owner_principal_id)
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
        RETURNING id, object_key, original_filename, content_type, file_size,
                  checksum, storage_backend AS "storage_backend: String",
                  upload_status AS "upload_status: String",
                  created_at, updated_at
        "#,
        asset.id,
        asset.object_key,
        asset.original_filename,
        asset.content_type,
        asset.file_size,
        asset.checksum,
        asset.storage_backend.as_str(),
        asset.upload_status.as_str(),
        asset.owner_principal_id,
    )
    .fetch_one(pool)
    .await?;

    to_domain(row)
}

/// 按 ID 查询媒体资产。
pub async fn find_by_id(pool: &PgPool, id: Uuid) -> AppResult<Option<MediaAsset>> {
    let row = sqlx::query_as!(
        AssetRow,
        r#"
        SELECT id, object_key, original_filename, content_type, file_size,
               checksum, storage_backend AS "storage_backend: String",
               upload_status AS "upload_status: String",
               created_at, updated_at
        FROM media_asset
        WHERE id = $1
        "#,
        id,
    )
    .fetch_optional(pool)
    .await?;

    row.map(to_domain).transpose()
}

/// 按对象键查询（用于确认归属）。
pub async fn find_by_object_key(pool: &PgPool, key: &str) -> AppResult<Option<MediaAsset>> {
    let row = sqlx::query_as!(
        AssetRow,
        r#"
        SELECT id, object_key, original_filename, content_type, file_size,
               checksum, storage_backend AS "storage_backend: String",
               upload_status AS "upload_status: String",
               created_at, updated_at
        FROM media_asset
        WHERE object_key = $1
        "#,
        key,
    )
    .fetch_optional(pool)
    .await?;

    row.map(to_domain).transpose()
}

/// 更新上传状态。
pub async fn update_status(
    pool: &PgPool,
    id: Uuid,
    status: UploadStatus,
) -> AppResult<Option<MediaAsset>> {
    let row = sqlx::query_as!(
        AssetRow,
        r#"
        UPDATE media_asset
        SET upload_status = $2, updated_at = now()
        WHERE id = $1
        RETURNING id, object_key, original_filename, content_type, file_size,
                  checksum, storage_backend AS "storage_backend: String",
                  upload_status AS "upload_status: String",
                  created_at, updated_at
        "#,
        id,
        status.as_str(),
    )
    .fetch_optional(pool)
    .await?;

    row.map(to_domain).transpose()
}

/// 删除记录（补偿清理时使用）。
pub async fn delete(pool: &PgPool, id: Uuid) -> AppResult<bool> {
    let result = sqlx::query!("DELETE FROM media_asset WHERE id = $1", id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() > 0)
}

/// 列出待清理的资产（`pending` 且创建时间早于给定时长），供补偿扫描使用。
pub async fn list_stale_pending(
    pool: &PgPool,
    older_than_minutes: i64,
    limit: i64,
) -> AppResult<Vec<MediaAsset>> {
    let rows = sqlx::query_as!(
        AssetRow,
        r#"
        SELECT id, object_key, original_filename, content_type, file_size,
               checksum, storage_backend AS "storage_backend: String",
               upload_status AS "upload_status: String",
               created_at, updated_at
        FROM media_asset
        WHERE upload_status = 'pending'
          AND created_at < now() - make_interval(mins => $1::int)
        ORDER BY created_at ASC
        LIMIT $2
        "#,
        older_than_minutes as i32,
        limit,
    )
    .fetch_all(pool)
    .await?;

    rows.into_iter().map(to_domain).collect()
}

fn to_domain(row: AssetRow) -> AppResult<MediaAsset> {
    let storage_backend = StorageBackend::parse(&row.storage_backend).ok_or_else(|| {
        AppError::Internal(format!(
            "unknown storage_backend in database: {}",
            row.storage_backend
        ))
    })?;
    let upload_status = UploadStatus::parse(&row.upload_status).ok_or_else(|| {
        AppError::Internal(format!(
            "unknown upload_status in database: {}",
            row.upload_status
        ))
    })?;

    Ok(MediaAsset {
        id: row.id,
        object_key: row.object_key,
        original_filename: row.original_filename,
        content_type: row.content_type,
        file_size: row.file_size,
        checksum: row.checksum,
        storage_backend,
        upload_status,
        created_at: row.created_at,
        updated_at: row.updated_at,
    })
}
