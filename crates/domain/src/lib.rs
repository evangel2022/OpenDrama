//! OpenDrama Engine 领域层。
//!
//! 本 crate 只包含领域类型与纯业务规则，**不依赖** HTTP 框架与数据库驱动，
//! 以便领域逻辑可以被 API、Worker 和测试独立复用。

pub mod content;
pub mod media;
pub mod pagination;
pub mod storage;
pub mod task;

pub use content::{Category, Drama, DramaDetail, DramaStatus, Episode, EpisodeMediaStatus, Tag};
pub use media::{normalize_filename, FileNameError, MediaAsset, UploadStatus, MAX_FILENAME_CHARS};
pub use pagination::{Page, PageQuery, PaginationError};
pub use storage::{
    ObjectKey, ObjectKeyError, ObjectMetadata, ObjectStore, StorageBackend, StorageError,
};
pub use task::{
    ArtifactKind, ArtifactOrigin, MediaArtifact, MediaProcessingStatus, MediaTask, MediaTaskStatus,
    TaskFailure, TaskTransitionError,
};
