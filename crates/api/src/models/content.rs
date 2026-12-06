//! 内容接口的响应包装类型。

use opendrama_domain::{Category, Drama, DramaDetail, Episode, Page, Tag};
use serde::Serialize;

/// 分类列表响应。
#[derive(Debug, Serialize)]
pub struct CategoryListResponse {
    pub items: Vec<Category>,
}

/// 标签列表响应。
#[derive(Debug, Serialize)]
pub struct TagListResponse {
    pub items: Vec<Tag>,
}

/// 短剧分页响应。
#[derive(Debug, Serialize)]
pub struct DramaListResponse {
    pub page: Page<Drama>,
}

/// 短剧详情响应。
#[derive(Debug, Serialize)]
pub struct DramaDetailResponse {
    pub item: DramaDetail,
}

/// 分集列表响应。
#[derive(Debug, Serialize)]
pub struct EpisodeListResponse {
    pub items: Vec<Episode>,
}
