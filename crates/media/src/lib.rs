//! OpenDrama Engine 媒体处理基础设施。
//!
//! 本 crate 提供 **T-04a 媒体处理基础**：
//! - 媒体任务与产物的数据访问（原子领取、租约、fencing）
//! - Processor 抽象与 MockProcessor
//! - Worker 主循环
//! - 产物写入器抽象
//!
//! **本阶段不包含真实 FFmpeg 转码**（T-04 仍 BLOCKED）。
//! MockProcessor 产出的产物恒为 `origin=mock`，永远不会触发 READY 状态。

pub mod artifact_repo;
pub mod claim;
pub mod config;
pub mod ffmpeg;
pub mod mock;
pub mod processor;
pub mod task_repo;
pub mod worker;

pub use artifact_repo::{ArtifactRecord, ArtifactWriter, LocalArtifactWriter};
pub use claim::{
    claim_task, close_task, commit_task_with_artifacts, fail_task, reclaim_expired_leases,
    PendingArtifact,
};
pub use config::WorkerConfig;
pub use ffmpeg::{
    classify_buildconf, parse_probe_json, validate_hls, BuildLicense, FfmpegConfig,
    FfmpegProcessor, HlsValidation, MediaProbe,
};
pub use mock::{MockBehavior, MockProcessor, MOCK_MARKER};
pub use processor::{
    scratch_dir, MediaProcessor, ProcessContext, ProcessingOutcome, ProcessorError,
    ProducedArtifact, SourceMedia,
};
pub use task_repo::{
    count_by_status, count_for_asset, create_hls_task, find_task, latest_task_for_asset,
    ClaimedTask,
};
pub use worker::{artifact_key, execute_one, is_hls_kind, TaskOutcome, Worker, WorkerStats};
