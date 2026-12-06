//! 内容领域模型：分类、短剧、标签、分集。
//!
//! 这些类型与数据库表一一对应，但**不包含任何 sqlx 依赖**，
//! 保持领域层可被纯单元测试覆盖。

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// 短剧上架状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DramaStatus {
    /// 草稿，未公开。
    Draft,
    /// 已上架。
    Published,
    /// 已下架。
    Archived,
}

impl DramaStatus {
    /// 数据库存储的字符串值。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Published => "published",
            Self::Archived => "archived",
        }
    }

    /// 从数据库字符串解析。
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "draft" => Some(Self::Draft),
            "published" => Some(Self::Published),
            "archived" => Some(Self::Archived),
            _ => None,
        }
    }

    /// 全部合法取值，用于校验。
    pub fn all() -> &'static [Self] {
        &[Self::Draft, Self::Published, Self::Archived]
    }
}

/// 分集媒体处理状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EpisodeMediaStatus {
    /// 媒体尚未就绪。
    Pending,
    /// 处理中（转码等）。
    Processing,
    /// 可播放。
    Ready,
    /// 处理失败。
    Failed,
}

impl EpisodeMediaStatus {
    /// 数据库存储的字符串值。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Processing => "processing",
            Self::Ready => "ready",
            Self::Failed => "failed",
        }
    }

    /// 从数据库字符串解析。
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(Self::Pending),
            "processing" => Some(Self::Processing),
            "ready" => Some(Self::Ready),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

/// 分类。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Category {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
    pub sort_order: i32,
    pub created_at: DateTime<Utc>,
}

/// 标签。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tag {
    pub id: Uuid,
    pub name: String,
    pub slug: String,
}

/// 短剧（列表视图）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Drama {
    pub id: Uuid,
    pub title: String,
    pub description: String,
    pub cover_url: Option<String>,
    pub category_id: Option<Uuid>,
    pub status: DramaStatus,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// 短剧详情（含分类与标签）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DramaDetail {
    #[serde(flatten)]
    pub drama: Drama,
    pub category: Option<Category>,
    pub tags: Vec<Tag>,
    pub episode_count: i64,
}

/// 分集。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Episode {
    pub id: Uuid,
    pub drama_id: Uuid,
    pub episode_number: i32,
    pub title: String,
    /// 时长（秒）。
    pub duration: i32,
    pub media_status: EpisodeMediaStatus,
    pub created_at: DateTime<Utc>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drama_status_roundtrips() {
        for status in DramaStatus::all() {
            assert_eq!(DramaStatus::parse(status.as_str()), Some(*status));
        }
    }

    #[test]
    fn drama_status_rejects_unknown() {
        assert_eq!(DramaStatus::parse("unknown"), None);
        assert_eq!(DramaStatus::parse(""), None);
    }

    #[test]
    fn episode_media_status_roundtrips() {
        let all = [
            EpisodeMediaStatus::Pending,
            EpisodeMediaStatus::Processing,
            EpisodeMediaStatus::Ready,
            EpisodeMediaStatus::Failed,
        ];
        for status in all {
            assert_eq!(EpisodeMediaStatus::parse(status.as_str()), Some(status));
        }
        assert_eq!(EpisodeMediaStatus::parse("bogus"), None);
    }
}
