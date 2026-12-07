//! 任务数据访问：查询与创建。

use chrono::{DateTime, Utc};
use opendrama_domain::{MediaTask, MediaTaskStatus};
use sqlx::PgPool;
use uuid::Uuid;

/// 任务查询行。
#[derive(sqlx::FromRow)]
pub struct TaskRow {
    pub id: Uuid,
    pub media_asset_id: Uuid,
    pub status: String,
    pub attempt_count: i32,
    pub max_attempts: i32,
    pub worker_id: Option<String>,
    pub lease_expires_at: Option<DateTime<Utc>>,
    pub last_error_code: Option<String>,
    pub last_error_message: Option<String>,
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
}

impl TaskRow {
    /// 转为领域类型。
    pub fn into_domain(self) -> Result<MediaTask, String> {
        let status = MediaTaskStatus::parse(&self.status)
            .ok_or_else(|| format!("unknown task status: {}", self.status))?;
        Ok(MediaTask {
            id: self.id,
            media_asset_id: self.media_asset_id,
            status,
            attempt_count: self.attempt_count,
            max_attempts: self.max_attempts,
            worker_id: self.worker_id,
            lease_expires_at: self.lease_expires_at,
            last_error_code: self.last_error_code,
            last_error_message: self.last_error_message,
            created_at: self.created_at,
            started_at: self.started_at,
            completed_at: self.completed_at,
            updated_at: self.updated_at,
        })
    }
}

/// 任务列清单（与 [`TaskRow`] 一一对应）。
pub const TASK_COLUMNS: &str = r#"
    id, media_asset_id,
    status,
    attempt_count, max_attempts, worker_id, lease_expires_at,
    last_error_code, last_error_message,
    created_at, started_at, completed_at, updated_at
"#;

/// 已领取任务，附带源媒体信息。
#[derive(Debug, Clone)]
pub struct ClaimedTask {
    /// 任务。
    pub task: MediaTask,
    /// 源媒体对象键。
    pub source_object_key: String,
    /// 源媒体 MIME。
    pub source_content_type: String,
    /// 源媒体字节数。
    pub source_file_size: i64,
}

/// 创建 HLS 任务（幂等：已有活动任务则返回既有任务）。
pub async fn create_hls_task(
    pool: &PgPool,
    media_asset_id: Uuid,
    max_attempts: i32,
) -> Result<(MediaTask, bool), sqlx::Error> {
    let existing = sqlx::query_as::<_, TaskRow>(&format!(
        r#"SELECT {TASK_COLUMNS} FROM media_task
           WHERE media_asset_id = $1 AND task_type = 'hls'
             AND status IN ('pending','processing','retry_wait')
           LIMIT 1"#
    ))
    .bind(media_asset_id)
    .fetch_optional(pool)
    .await?;

    if let Some(row) = existing {
        return Ok((
            row.into_domain()
                .map_err(|e| sqlx::Error::Decode(e.into()))?,
            false,
        ));
    }

    let inserted = sqlx::query_as::<_, TaskRow>(&format!(
        r#"INSERT INTO media_task (media_asset_id, task_type, status, max_attempts)
           VALUES ($1, 'hls', 'pending', $2)
           ON CONFLICT DO NOTHING
           RETURNING {TASK_COLUMNS}"#
    ))
    .bind(media_asset_id)
    .bind(max_attempts)
    .fetch_optional(pool)
    .await?;

    match inserted {
        Some(row) => Ok((
            row.into_domain()
                .map_err(|e| sqlx::Error::Decode(e.into()))?,
            true,
        )),
        None => {
            let row = sqlx::query_as::<_, TaskRow>(&format!(
                r#"SELECT {TASK_COLUMNS} FROM media_task
                   WHERE media_asset_id = $1 AND task_type = 'hls'
                     AND status IN ('pending','processing','retry_wait')
                   LIMIT 1"#
            ))
            .bind(media_asset_id)
            .fetch_one(pool)
            .await?;
            Ok((
                row.into_domain()
                    .map_err(|e| sqlx::Error::Decode(e.into()))?,
                false,
            ))
        }
    }
}

/// 按 ID 查询任务。
pub async fn find_task(pool: &PgPool, task_id: Uuid) -> Result<Option<MediaTask>, sqlx::Error> {
    let row = sqlx::query_as::<_, TaskRow>(&format!(
        "SELECT {TASK_COLUMNS} FROM media_task WHERE id = $1"
    ))
    .bind(task_id)
    .fetch_optional(pool)
    .await?;
    row.map(|r| r.into_domain().map_err(|e| sqlx::Error::Decode(e.into())))
        .transpose()
}

/// 查询某资产的最新任务。
pub async fn latest_task_for_asset(
    pool: &PgPool,
    media_asset_id: Uuid,
) -> Result<Option<MediaTask>, sqlx::Error> {
    let row = sqlx::query_as::<_, TaskRow>(&format!(
        r#"SELECT {TASK_COLUMNS} FROM media_task
           WHERE media_asset_id = $1
           ORDER BY created_at DESC, id DESC
           LIMIT 1"#
    ))
    .bind(media_asset_id)
    .fetch_optional(pool)
    .await?;
    row.map(|r| r.into_domain().map_err(|e| sqlx::Error::Decode(e.into())))
        .transpose()
}

/// 统计指定状态任务数。
pub async fn count_by_status(pool: &PgPool, status: MediaTaskStatus) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT COUNT(*) FROM media_task WHERE status = $1")
        .bind(status.as_str())
        .fetch_one(pool)
        .await
}

/// 统计某资产的任务总数。
pub async fn count_for_asset(pool: &PgPool, media_asset_id: Uuid) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT COUNT(*) FROM media_task WHERE media_asset_id = $1")
        .bind(media_asset_id)
        .fetch_one(pool)
        .await
}
