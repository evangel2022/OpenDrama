//! 媒体处理状态查询接口。
//!
//! 本阶段只提供**只读**查询，不暴露任何 Worker 管理操作。
//! 响应中不含宿主机路径、存储凭据或内部连接串。

use axum::extract::{Path, State};
use axum::routing::get;
use axum::Json;
use axum::Router;
use chrono::{DateTime, Utc};
use opendrama_domain::MediaProcessingStatus;
use serde::Serialize;
use uuid::Uuid;

use crate::db::{artifact, media};
use crate::error::{AppError, AppResult};
use crate::state::AppState;
use opendrama_media::latest_task_for_asset;

/// 处理状态响应。
#[derive(Debug, Serialize)]
pub struct ProcessingResponse {
    /// 媒体资产 ID。
    pub media_asset_id: Uuid,
    /// 上传状态（T-03）。
    pub upload_status: &'static str,
    /// 处理状态（聚合）。
    pub processing_status: &'static str,
    /// 处理是否已就绪（仅真实产物完整登记时为 true）。
    pub ready: bool,
    /// 尝试次数。
    pub attempt_count: Option<i32>,
    /// 最大尝试次数。
    pub max_attempts: Option<i32>,
    /// 最近一次失败的安全摘要。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<LastError>,
    /// 任务状态（原始值，便于诊断）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_status: Option<String>,
    /// 产物数量。
    pub artifact_count: i64,
    /// 可发布产物数量（mock 不计入）。
    pub publishable_artifact_count: i64,
    /// 主播放列表逻辑对象键（仅真实产物存在时返回）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hls_master_playlist_key: Option<String>,
    /// 创建时间。
    pub created_at: DateTime<Utc>,
    /// 更新时间。
    pub updated_at: DateTime<Utc>,
}

/// 安全的错误摘要。
#[derive(Debug, Serialize)]
pub struct LastError {
    /// 机器可读错误码。
    pub code: String,
    /// 人类可读摘要。
    pub message: String,
}

/// 媒体视图响应。
#[derive(Debug, Serialize)]
pub struct MediaResponse {
    pub item: MediaView,
}

/// 媒体资产 + 处理状态。
#[derive(Debug, Serialize)]
pub struct MediaView {
    pub id: Uuid,
    pub object_key: String,
    pub original_filename: String,
    pub content_type: String,
    pub file_size: i64,
    pub checksum: String,
    pub storage_backend: &'static str,
    pub upload_status: &'static str,
    pub processing_status: &'static str,
    pub ready: bool,
    pub attempt_count: Option<i32>,
    pub max_attempts: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<LastError>,
    pub artifact_count: i64,
    pub publishable_artifact_count: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hls_master_playlist_key: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// 媒体处理相关路由。
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v1/media/{id}", get(get_media))
        .route("/api/v1/media/{id}/processing", get(get_processing))
}

/// 解析路径中的 UUID。
fn parse_id(raw: &str, field: &str) -> AppResult<Uuid> {
    Uuid::parse_str(raw)
        .map_err(|_| AppError::BadRequest(format!("invalid {field}: '{raw}' is not a valid UUID")))
}

/// 汇总某个资产的聚合状态。
struct Aggregate {
    task: Option<opendrama_domain::MediaTask>,
    artifacts: Vec<opendrama_domain::MediaArtifact>,
    publishable_count: i64,
    master_key: Option<String>,
}

async fn load_aggregate(state: &AppState, asset_id: Uuid) -> AppResult<Aggregate> {
    let task = latest_task_for_asset(state.pool(), asset_id)
        .await
        .map_err(AppError::Database)?;
    let artifacts = artifact::list_by_asset(state.pool(), asset_id).await?;
    let publishable_count = artifacts.iter().filter(|a| a.is_publishable_hls()).count() as i64;
    let master_key = artifact::master_playlist_key(state.pool(), asset_id).await?;
    Ok(Aggregate {
        task,
        artifacts,
        publishable_count,
        master_key,
    })
}

/// 由聚合结果推导对外处理状态（§12 硬性规则在此集中体现）。
fn derive_status(agg: &Aggregate) -> MediaProcessingStatus {
    MediaProcessingStatus::from_task(agg.task.as_ref(), agg.publishable_count > 0)
}

fn last_error_of(task: Option<&opendrama_domain::MediaTask>) -> Option<LastError> {
    task.and_then(|t| match (&t.last_error_code, &t.last_error_message) {
        (Some(code), Some(msg)) => Some(LastError {
            code: code.clone(),
            message: msg.clone(),
        }),
        (Some(code), None) => Some(LastError {
            code: code.clone(),
            message: String::new(),
        }),
        _ => None,
    })
}

/// `GET /api/v1/media/{id}`
pub async fn get_media(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<MediaResponse>> {
    let id = parse_id(&id, "media id")?;

    let asset = media::find_by_id(state.pool(), id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("media asset {id} not found")))?;

    let agg = load_aggregate(&state, id).await?;
    let status = derive_status(&agg);
    let ready = status == MediaProcessingStatus::Ready;

    Ok(Json(MediaResponse {
        item: MediaView {
            id: asset.id,
            object_key: asset.object_key,
            original_filename: asset.original_filename,
            content_type: asset.content_type,
            file_size: asset.file_size,
            checksum: asset.checksum,
            storage_backend: asset.storage_backend.as_str(),
            upload_status: asset.upload_status.as_str(),
            processing_status: status.as_str(),
            ready,
            attempt_count: agg.task.as_ref().map(|t| t.attempt_count),
            max_attempts: agg.task.as_ref().map(|t| t.max_attempts),
            last_error: last_error_of(agg.task.as_ref()),
            artifact_count: agg.artifacts.len() as i64,
            publishable_artifact_count: agg.publishable_count,
            hls_master_playlist_key: agg.master_key.clone(),
            created_at: asset.created_at,
            updated_at: asset.updated_at,
        },
    }))
}

/// `GET /api/v1/media/{id}/processing`
pub async fn get_processing(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<ProcessingResponse>> {
    let id = parse_id(&id, "media id")?;

    let asset = media::find_by_id(state.pool(), id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("media asset {id} not found")))?;

    let agg = load_aggregate(&state, id).await?;
    let status = derive_status(&agg);
    let ready = status == MediaProcessingStatus::Ready;

    Ok(Json(ProcessingResponse {
        media_asset_id: asset.id,
        upload_status: asset.upload_status.as_str(),
        processing_status: status.as_str(),
        ready,
        attempt_count: agg.task.as_ref().map(|t| t.attempt_count),
        max_attempts: agg.task.as_ref().map(|t| t.max_attempts),
        last_error: last_error_of(agg.task.as_ref()),
        task_status: agg.task.as_ref().map(|t| t.status.as_str().to_string()),
        artifact_count: agg.artifacts.len() as i64,
        publishable_artifact_count: agg.publishable_count,
        hls_master_playlist_key: agg.master_key.clone(),
        created_at: asset.created_at,
        updated_at: asset.updated_at,
    }))
}
