//! 媒体产物数据访问层（API 侧只读查询）。
//!
//! 产物登记（写入）由 Worker 侧 [`opendrama_media::claim::commit_task_with_artifacts`]
//! 在同一事务中完成；API 只做查询，保证职责清晰。

use chrono::{DateTime, Utc};
use opendrama_domain::{ArtifactKind, ArtifactOrigin, MediaArtifact};
use sqlx::PgPool;
use uuid::Uuid;

use crate::error::{AppError, AppResult};

/// 产物查询行。
#[derive(sqlx::FromRow)]
struct ArtifactRow {
    id: Uuid,
    media_asset_id: Uuid,
    task_id: Uuid,
    kind: String,
    object_key: String,
    byte_size: i64,
    content_type: String,
    origin: String,
    created_at: DateTime<Utc>,
}

fn to_domain(row: ArtifactRow) -> AppResult<MediaArtifact> {
    let kind = ArtifactKind::parse(&row.kind).ok_or_else(|| {
        AppError::Internal(format!("unknown artifact kind in database: {}", row.kind))
    })?;
    let origin = ArtifactOrigin::parse(&row.origin).ok_or_else(|| {
        AppError::Internal(format!(
            "unknown artifact origin in database: {}",
            row.origin
        ))
    })?;
    Ok(MediaArtifact {
        id: row.id,
        media_asset_id: row.media_asset_id,
        task_id: row.task_id,
        kind,
        object_key: row.object_key,
        byte_size: row.byte_size,
        content_type: row.content_type,
        origin,
        created_at: row.created_at,
    })
}

const ARTIFACT_COLUMNS: &str = r#"
    id, media_asset_id, task_id,
    kind, object_key, byte_size, content_type, origin, created_at
"#;

/// 查询某资产的全部产物。
pub async fn list_by_asset(pool: &PgPool, media_asset_id: Uuid) -> AppResult<Vec<MediaArtifact>> {
    let rows = sqlx::query_as::<_, ArtifactRow>(&format!(
        r#"SELECT {ARTIFACT_COLUMNS} FROM media_artifact
           WHERE media_asset_id = $1
           ORDER BY created_at ASC, id ASC"#
    ))
    .bind(media_asset_id)
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(to_domain).collect()
}

/// 查询某任务的全部产物。
pub async fn list_by_task(pool: &PgPool, task_id: Uuid) -> AppResult<Vec<MediaArtifact>> {
    let rows = sqlx::query_as::<_, ArtifactRow>(&format!(
        r#"SELECT {ARTIFACT_COLUMNS} FROM media_artifact
           WHERE task_id = $1
           ORDER BY created_at ASC, id ASC"#
    ))
    .bind(task_id)
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(to_domain).collect()
}

/// 资产是否具备**可发布的真实 HLS 产物**。
///
/// **§12 READY 硬性规则的唯一判定依据：** 必须存在 `origin='real'` 的 HLS 产物。
/// Mock 产物永不满足。
pub async fn has_publishable_artifacts(pool: &PgPool, media_asset_id: Uuid) -> AppResult<bool> {
    let exists: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (
               SELECT 1 FROM media_artifact
               WHERE media_asset_id = $1
                 AND origin = 'real'
                 AND kind IN ('hls_master_playlist','hls_media_playlist','hls_segment')
           )"#,
    )
    .bind(media_asset_id)
    .fetch_one(pool)
    .await?;
    Ok(exists)
}

/// 查询真实主播放列表对象键。
pub async fn master_playlist_key(pool: &PgPool, media_asset_id: Uuid) -> AppResult<Option<String>> {
    let key: Option<String> = sqlx::query_scalar(
        r#"SELECT object_key FROM media_artifact
           WHERE media_asset_id = $1
             AND origin = 'real'
             AND kind = 'hls_master_playlist'
           ORDER BY created_at DESC
           LIMIT 1"#,
    )
    .bind(media_asset_id)
    .fetch_optional(pool)
    .await?;
    Ok(key)
}

/// 统计指定来源产物数。
pub async fn count_by_origin(pool: &PgPool, origin: ArtifactOrigin) -> AppResult<i64> {
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_artifact WHERE origin = $1")
        .bind(origin.as_str())
        .fetch_one(pool)
        .await?;
    Ok(n)
}
