//! OpenDrama Engine 领域层。
//!
//! 本 crate 只包含领域类型与纯业务规则，**不依赖** HTTP 框架与数据库驱动，
//! 以便领域逻辑可以被 API、Worker 和测试独立复用。

pub mod content;
pub mod pagination;

pub use content::{Category, Drama, DramaDetail, DramaStatus, Episode, EpisodeMediaStatus, Tag};
pub use pagination::{Page, PageQuery, PaginationError};
