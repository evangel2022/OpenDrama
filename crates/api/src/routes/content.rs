//! 内容只读接口。

use axum::extract::{Path, Query, State};
use axum::Json;
use opendrama_domain::{DramaStatus, Page, PageQuery};
use serde::Deserialize;
use uuid::Uuid;

use crate::db::content::{self as store, DramaFilter};
use crate::error::{AppError, AppResult};
use crate::models::content::{
    CategoryListResponse, DramaListResponse, EpisodeListResponse, TagListResponse,
};
use crate::state::AppState;

/// 短剧列表查询参数。
#[derive(Debug, Deserialize)]
pub struct ListDramasParams {
    pub page: Option<i64>,
    pub limit: Option<i64>,
    /// 分类 ID。
    pub category_id: Option<Uuid>,
    /// 标签 slug。
    pub tag: Option<String>,
    /// 状态：draft / published / archived。
    pub status: Option<String>,
}

/// `GET /api/v1/categories`
pub async fn list_categories(
    State(state): State<AppState>,
) -> AppResult<Json<CategoryListResponse>> {
    let items = store::list_categories(state.pool()).await?;
    Ok(Json(CategoryListResponse { items }))
}

/// `GET /api/v1/tags`
pub async fn list_tags(State(state): State<AppState>) -> AppResult<Json<TagListResponse>> {
    let items = store::list_tags(state.pool()).await?;
    Ok(Json(TagListResponse { items }))
}

/// `GET /api/v1/dramas`
///
/// 支持分页、分类筛选、标签筛选与状态筛选。
pub async fn list_dramas(
    State(state): State<AppState>,
    Query(params): Query<ListDramasParams>,
) -> AppResult<Json<DramaListResponse>> {
    let page = PageQuery::new(params.page, params.limit)?;

    let status = match params.status.as_deref() {
        None => None,
        Some(raw) => Some(DramaStatus::parse(raw).ok_or_else(|| {
            let allowed: Vec<&str> = DramaStatus::all().iter().map(|s| s.as_str()).collect();
            AppError::BadRequest(format!(
                "invalid status '{raw}', expected one of: {}",
                allowed.join(", ")
            ))
        })?),
    };

    let filter = DramaFilter {
        category_id: params.category_id,
        tag_slug: params
            .tag
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty()),
        status,
    };

    let (items, total) = store::list_dramas(state.pool(), &filter, page).await?;
    Ok(Json(DramaListResponse {
        page: Page::new(items, page, total),
    }))
}

/// `GET /api/v1/dramas/{id}`
pub async fn get_drama(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<crate::models::content::DramaDetailResponse>> {
    let id = parse_uuid(&id, "drama id")?;
    let detail = store::get_drama(state.pool(), id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("drama {id} not found")))?;
    Ok(Json(crate::models::content::DramaDetailResponse {
        item: detail,
    }))
}

/// `GET /api/v1/dramas/{id}/episodes`
pub async fn list_episodes(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<EpisodeListResponse>> {
    let id = parse_uuid(&id, "drama id")?;
    let items = store::list_episodes(state.pool(), id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("drama {id} not found")))?;
    Ok(Json(EpisodeListResponse { items }))
}

/// 解析路径中的 UUID，失败返回 400 而非 404。
fn parse_uuid(raw: &str, field: &str) -> AppResult<Uuid> {
    Uuid::parse_str(raw)
        .map_err(|_| AppError::BadRequest(format!("invalid {field}: '{raw}' is not a valid UUID")))
}
