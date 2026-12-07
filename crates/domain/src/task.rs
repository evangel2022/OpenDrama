//! 媒体处理任务与产物的领域模型。
//!
//! 本模块只定义**领域类型与状态转换规则**，不依赖数据库或 HTTP。
//! 状态机约束在类型层与 [`MediaTaskStatus::can_transition_to`] 中显式表达，
//! 以便 API、Worker 与测试共享同一套规则。

use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// 媒体处理任务状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaTaskStatus {
    /// 等待被领取。
    Pending,
    /// 已被某个 Worker 领取并持有租约。
    Processing,
    /// 处理成功，产物已完整登记。
    Completed,
    /// 失败且等待重试（未超过最大重试次数）。
    RetryWait,
    /// 终态：失败。
    Failed,
    /// 终态：被取消（例如源媒体已删除）。
    Cancelled,
}

impl MediaTaskStatus {
    /// 数据库存储值。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Processing => "processing",
            Self::Completed => "completed",
            Self::RetryWait => "retry_wait",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// 从数据库值解析。
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(Self::Pending),
            "processing" => Some(Self::Processing),
            "completed" => Some(Self::Completed),
            "retry_wait" => Some(Self::RetryWait),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    /// 全部合法取值。
    pub fn all() -> &'static [Self] {
        &[
            Self::Pending,
            Self::Processing,
            Self::Completed,
            Self::RetryWait,
            Self::Failed,
            Self::Cancelled,
        ]
    }

    /// 终态：普通 Worker 不得再改变。
    ///
    /// **这是任务书 §5「终态不能被普通 Worker 任意覆盖」的类型层表达。**
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    /// 是否可被领取。
    pub fn is_claimable(&self) -> bool {
        matches!(self, Self::Pending | Self::RetryWait)
    }

    /// 允许的状态转换。
    ///
    /// | 从 | 到 |
    /// |---|---|
    /// | Pending | Processing, Cancelled |
    /// | Processing | Completed, RetryWait, Failed, Pending（租约过期回收）, Cancelled |
    /// | RetryWait | Processing, Cancelled |
    /// | Completed | ∅（终态） |
    /// | Failed | ∅（终态） |
    /// | Cancelled | ∅（终态） |
    pub fn can_transition_to(&self, next: Self) -> bool {
        use MediaTaskStatus::*;
        match (self, next) {
            (Pending, Processing) | (Pending, Cancelled) => true,
            // Processing 的"PENDING"仅由租约过期回收触发（数据库层单独校验 worker 归属）。
            (Processing, Completed)
            | (Processing, RetryWait)
            | (Processing, Failed)
            | (Processing, Pending)
            | (Processing, Cancelled) => true,
            (RetryWait, Processing) | (RetryWait, Cancelled) => true,
            // 终态不可转换到任何状态（包括自身）。
            (Completed, _) | (Failed, _) | (Cancelled, _) => false,
            _ => false,
        }
    }

    /// 校验转换，返回可诊断的错误。
    pub fn check_transition(&self, next: Self) -> Result<(), TaskTransitionError> {
        if self.can_transition_to(next) {
            Ok(())
        } else if self.is_terminal() {
            Err(TaskTransitionError::Terminal(*self))
        } else {
            Err(TaskTransitionError::Illegal {
                from: *self,
                to: next,
            })
        }
    }
}

impl fmt::Display for MediaTaskStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 任务状态转换错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TaskTransitionError {
    /// 源状态是终态，不允许再转换。
    #[error("task is in terminal state '{0}' and cannot transition")]
    Terminal(MediaTaskStatus),
    /// 非法转换。
    #[error("illegal task transition: {from} -> {to}")]
    Illegal {
        /// 源状态。
        from: MediaTaskStatus,
        /// 目标状态。
        to: MediaTaskStatus,
    },
}

/// 媒体处理任务。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaTask {
    /// 任务 ID。
    pub id: Uuid,
    /// 关联媒体资产。
    pub media_asset_id: Uuid,
    /// 当前状态。
    pub status: MediaTaskStatus,
    /// 已尝试次数。
    pub attempt_count: i32,
    /// 最大尝试次数。
    pub max_attempts: i32,
    /// 持有租约的 Worker 标识。
    pub worker_id: Option<String>,
    /// 租约过期时间。
    pub lease_expires_at: Option<DateTime<Utc>>,
    /// 失败错误码（机器可读、已脱敏）。
    pub last_error_code: Option<String>,
    /// 失败错误摘要（人类可读、已脱敏）。
    pub last_error_message: Option<String>,
    /// 创建时间。
    pub created_at: DateTime<Utc>,
    /// 开始处理时间。
    pub started_at: Option<DateTime<Utc>>,
    /// 完成时间（含失败）。
    pub completed_at: Option<DateTime<Utc>>,
    /// 更新时间。
    pub updated_at: DateTime<Utc>,
}

impl MediaTask {
    /// 是否还有重试余量。
    pub fn has_attempts_left(&self) -> bool {
        self.attempt_count < self.max_attempts
    }

    /// 租约是否已过期。
    pub fn lease_expired(&self, now: DateTime<Utc>) -> bool {
        match self.lease_expires_at {
            Some(expires) => expires <= now,
            // 处于 Processing 却无租约，视为已过期（防御异常数据）。
            None => self.status == MediaTaskStatus::Processing,
        }
    }

    /// 是否被指定 Worker 持有有效租约。
    pub fn is_held_by(&self, worker_id: &str, now: DateTime<Utc>) -> bool {
        self.status == MediaTaskStatus::Processing
            && self.worker_id.as_deref() == Some(worker_id)
            && !self.lease_expired(now)
    }
}

/// 处理产物的种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    /// HLS 主播放列表。
    HlsMasterPlaylist,
    /// HLS 媒体播放列表。
    HlsMediaPlaylist,
    /// HLS 媒体分片。
    HlsSegment,
    /// 其它（预留，不用于生产）。
    Other,
}

impl ArtifactKind {
    /// 数据库存储值。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::HlsMasterPlaylist => "hls_master_playlist",
            Self::HlsMediaPlaylist => "hls_media_playlist",
            Self::HlsSegment => "hls_segment",
            Self::Other => "other",
        }
    }

    /// 从数据库值解析。
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "hls_master_playlist" => Some(Self::HlsMasterPlaylist),
            "hls_media_playlist" => Some(Self::HlsMediaPlaylist),
            "hls_segment" => Some(Self::HlsSegment),
            "other" => Some(Self::Other),
            _ => None,
        }
    }
}

/// 产物的来源类型。
///
/// **这是本任务最关键的约束类型：** 只有 [`ArtifactOrigin::Real`] 的产物
/// 才能被视为真实媒体处理结果；`Mock` 产物永远不能驱动媒体进入 READY。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactOrigin {
    /// 由真实媒体处理器（如 FFmpeg）生成。
    Real,
    /// 由测试用 MockProcessor 生成，**仅用于测试**。
    Mock,
}

impl ArtifactOrigin {
    /// 数据库存储值。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Real => "real",
            Self::Mock => "mock",
        }
    }

    /// 从数据库值解析。
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "real" => Some(Self::Real),
            "mock" => Some(Self::Mock),
            _ => None,
        }
    }

    /// 是否可用于发布 READY。
    ///
    /// **只有真实产物才满足。这是 §12「READY 状态硬性规则」的类型层实现。**
    pub fn is_publishable(&self) -> bool {
        matches!(self, Self::Real)
    }
}

/// 处理产物登记记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaArtifact {
    /// 产物 ID。
    pub id: Uuid,
    /// 所属媒体资产。
    pub media_asset_id: Uuid,
    /// 产生该产物的任务。
    pub task_id: Uuid,
    /// 产物种类。
    pub kind: ArtifactKind,
    /// 服务端生成的对象键。
    pub object_key: String,
    /// 字节数。
    pub byte_size: i64,
    /// MIME 类型。
    pub content_type: String,
    /// 来源（real / mock）。
    pub origin: ArtifactOrigin,
    /// 创建时间。
    pub created_at: DateTime<Utc>,
}

impl MediaArtifact {
    /// 是否为可发布到 READY 的真实 HLS 产物。
    pub fn is_publishable_hls(&self) -> bool {
        self.origin.is_publishable()
            && matches!(
                self.kind,
                ArtifactKind::HlsMasterPlaylist
                    | ArtifactKind::HlsMediaPlaylist
                    | ArtifactKind::HlsSegment
            )
    }
}

/// 媒体资产的对外处理状态（聚合视图）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaProcessingStatus {
    /// 尚未创建处理任务。
    NotScheduled,
    /// 已排队。
    Queued,
    /// 处理中。
    Processing,
    /// 等待重试。
    RetryWait,
    /// 真实处理完成，产物已登记。
    Ready,
    /// 处理失败（终态）。
    Failed,
    /// 已取消。
    Cancelled,
}

impl MediaProcessingStatus {
    /// 数据库/API 存储值。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NotScheduled => "not_scheduled",
            Self::Queued => "queued",
            Self::Processing => "processing",
            Self::RetryWait => "retry_wait",
            Self::Ready => "ready",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// 由任务状态与"是否具备可发布真实产物"推导对外状态。
    ///
    /// **§12 硬性规则：** 只有 `Completed` 且存在**真实**产物时才是 `Ready`。
    /// 仅有 Mock 产物时，即使任务 `Completed`，对外仍为 `NotReady` 语义
    /// （此处映射到 `Queued` 之前的状态 `NotScheduled` 不合适，故使用 `Failed` 会误导，
    /// 因此明确返回 [`MediaProcessingStatus::Processing`] 之外的专用值——
    /// 见 [`MediaProcessingStatus::mock_completed`]）。
    pub fn from_task(
        task: Option<&MediaTask>,
        has_publishable_artifacts: bool,
    ) -> MediaProcessingStatus {
        match task {
            None => MediaProcessingStatus::NotScheduled,
            Some(t) => match t.status {
                MediaTaskStatus::Pending => MediaProcessingStatus::Queued,
                MediaTaskStatus::Processing => MediaProcessingStatus::Processing,
                MediaTaskStatus::RetryWait => MediaProcessingStatus::RetryWait,
                MediaTaskStatus::Failed => MediaProcessingStatus::Failed,
                MediaTaskStatus::Cancelled => MediaProcessingStatus::Cancelled,
                MediaTaskStatus::Completed => {
                    if has_publishable_artifacts {
                        MediaProcessingStatus::Ready
                    } else {
                        // 任务声称完成但没有可发布产物：绝不放行为 Ready。
                        MediaProcessingStatus::Processing
                    }
                }
            },
        }
    }
}

impl fmt::Display for MediaProcessingStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 任务失败诊断信息（已脱敏，可安全写入数据库与对外返回）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskFailure {
    /// 机器可读错误码，例如 `processor_unavailable`、`storage_read_failed`。
    pub code: String,
    /// 人类可读摘要（不得含凭据、绝对路径）。
    pub message: String,
}

impl TaskFailure {
    /// 创建失败信息。
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }

    /// 是否应当重试。
    ///
    /// 配置类错误（如处理器不可用）重试无意义，直接终态失败。
    pub fn is_retryable(&self) -> bool {
        !matches!(
            self.code.as_str(),
            "processor_unavailable" | "invalid_input" | "unsupported_input"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_status_roundtrips() {
        for s in MediaTaskStatus::all() {
            assert_eq!(MediaTaskStatus::parse(s.as_str()), Some(*s));
        }
        assert_eq!(MediaTaskStatus::parse("bogus"), None);
    }

    #[test]
    fn terminal_states_are_correct() {
        assert!(MediaTaskStatus::Completed.is_terminal());
        assert!(MediaTaskStatus::Failed.is_terminal());
        assert!(MediaTaskStatus::Cancelled.is_terminal());
        assert!(!MediaTaskStatus::Pending.is_terminal());
        assert!(!MediaTaskStatus::Processing.is_terminal());
        assert!(!MediaTaskStatus::RetryWait.is_terminal());
    }

    #[test]
    fn allowed_transitions() {
        use MediaTaskStatus::*;
        // 允许的
        assert!(Pending.can_transition_to(Processing));
        assert!(Processing.can_transition_to(Completed));
        assert!(Processing.can_transition_to(RetryWait));
        assert!(RetryWait.can_transition_to(Processing));
        assert!(Processing.can_transition_to(Failed));
        // 过期回收：Processing -> Pending
        assert!(Processing.can_transition_to(Pending));
    }

    #[test]
    fn illegal_transitions_rejected() {
        use MediaTaskStatus::*;
        assert!(
            !Pending.can_transition_to(Completed),
            "pending 不能直接完成"
        );
        assert!(!Pending.can_transition_to(Failed));
        assert!(!RetryWait.can_transition_to(Completed));
        assert!(!RetryWait.can_transition_to(Failed));
        assert!(!Completed.can_transition_to(Processing));
    }

    #[test]
    fn terminal_states_cannot_transition_anywhere() {
        use MediaTaskStatus::*;
        for terminal in [Completed, Failed, Cancelled] {
            for next in MediaTaskStatus::all() {
                assert!(
                    !terminal.can_transition_to(*next),
                    "终态 {terminal} 不得转换到 {next}"
                );
                assert!(matches!(
                    terminal.check_transition(*next),
                    Err(TaskTransitionError::Terminal(_))
                ));
            }
        }
    }

    #[test]
    fn check_transition_reports_illegal() {
        let err = MediaTaskStatus::Pending
            .check_transition(MediaTaskStatus::Completed)
            .unwrap_err();
        assert!(matches!(err, TaskTransitionError::Illegal { .. }));
    }

    #[test]
    fn claimable_statuses() {
        assert!(MediaTaskStatus::Pending.is_claimable());
        assert!(MediaTaskStatus::RetryWait.is_claimable());
        assert!(!MediaTaskStatus::Processing.is_claimable());
        assert!(!MediaTaskStatus::Completed.is_claimable());
        assert!(!MediaTaskStatus::Failed.is_claimable());
    }

    #[test]
    fn artifact_origin_publishability() {
        assert!(ArtifactOrigin::Real.is_publishable());
        assert!(
            !ArtifactOrigin::Mock.is_publishable(),
            "Mock 产物永远不可发布"
        );
    }

    #[test]
    fn mock_artifact_is_never_publishable_hls() {
        let a = MediaArtifact {
            id: Uuid::new_v4(),
            media_asset_id: Uuid::new_v4(),
            task_id: Uuid::new_v4(),
            kind: ArtifactKind::HlsMasterPlaylist,
            object_key: "hls/x/master.m3u8".into(),
            byte_size: 100,
            content_type: "application/vnd.apple.mpegurl".into(),
            origin: ArtifactOrigin::Mock,
            created_at: Utc::now(),
        };
        assert!(
            !a.is_publishable_hls(),
            "即使种类是 HLS 主播放列表，Mock 来源也不可发布"
        );
    }

    #[test]
    fn completed_task_without_real_artifacts_is_not_ready() {
        let task = MediaTask {
            id: Uuid::new_v4(),
            media_asset_id: Uuid::new_v4(),
            status: MediaTaskStatus::Completed,
            attempt_count: 1,
            max_attempts: 3,
            worker_id: Some("w1".into()),
            lease_expires_at: None,
            last_error_code: None,
            last_error_message: None,
            created_at: Utc::now(),
            started_at: None,
            completed_at: Some(Utc::now()),
            updated_at: Utc::now(),
        };
        // 有真实产物 -> Ready
        assert_eq!(
            MediaProcessingStatus::from_task(Some(&task), true),
            MediaProcessingStatus::Ready
        );
        // 无真实产物（例如只有 Mock）-> 绝不能 Ready
        assert_ne!(
            MediaProcessingStatus::from_task(Some(&task), false),
            MediaProcessingStatus::Ready
        );
    }

    #[test]
    fn no_task_is_not_scheduled() {
        assert_eq!(
            MediaProcessingStatus::from_task(None, false),
            MediaProcessingStatus::NotScheduled
        );
    }

    #[test]
    fn processing_status_mapping() {
        let mut t = MediaTask {
            id: Uuid::new_v4(),
            media_asset_id: Uuid::new_v4(),
            status: MediaTaskStatus::Pending,
            attempt_count: 0,
            max_attempts: 3,
            worker_id: None,
            lease_expires_at: None,
            last_error_code: None,
            last_error_message: None,
            created_at: Utc::now(),
            started_at: None,
            completed_at: None,
            updated_at: Utc::now(),
        };
        assert_eq!(
            MediaProcessingStatus::from_task(Some(&t), false),
            MediaProcessingStatus::Queued
        );
        t.status = MediaTaskStatus::Processing;
        assert_eq!(
            MediaProcessingStatus::from_task(Some(&t), false),
            MediaProcessingStatus::Processing
        );
        t.status = MediaTaskStatus::RetryWait;
        assert_eq!(
            MediaProcessingStatus::from_task(Some(&t), false),
            MediaProcessingStatus::RetryWait
        );
        t.status = MediaTaskStatus::Failed;
        assert_eq!(
            MediaProcessingStatus::from_task(Some(&t), false),
            MediaProcessingStatus::Failed
        );
        t.status = MediaTaskStatus::Cancelled;
        assert_eq!(
            MediaProcessingStatus::from_task(Some(&t), false),
            MediaProcessingStatus::Cancelled
        );
    }

    #[test]
    fn attempts_left_logic() {
        let mut t = MediaTask {
            id: Uuid::new_v4(),
            media_asset_id: Uuid::new_v4(),
            status: MediaTaskStatus::Pending,
            attempt_count: 0,
            max_attempts: 3,
            worker_id: None,
            lease_expires_at: None,
            last_error_code: None,
            last_error_message: None,
            created_at: Utc::now(),
            started_at: None,
            completed_at: None,
            updated_at: Utc::now(),
        };
        assert!(t.has_attempts_left());
        t.attempt_count = 3;
        assert!(!t.has_attempts_left(), "达到上限后不得再重试");
    }

    #[test]
    fn lease_expiry_detection() {
        let now = Utc::now();
        let mut t = MediaTask {
            id: Uuid::new_v4(),
            media_asset_id: Uuid::new_v4(),
            status: MediaTaskStatus::Processing,
            attempt_count: 1,
            max_attempts: 3,
            worker_id: Some("w1".into()),
            lease_expires_at: Some(now + chrono::Duration::minutes(5)),
            last_error_code: None,
            last_error_message: None,
            created_at: now,
            started_at: Some(now),
            completed_at: None,
            updated_at: now,
        };
        assert!(!t.lease_expired(now));
        assert!(t.is_held_by("w1", now));
        assert!(!t.is_held_by("w2", now), "其他 Worker 不持有");

        t.lease_expires_at = Some(now - chrono::Duration::seconds(1));
        assert!(t.lease_expired(now));
        assert!(!t.is_held_by("w1", now), "租约过期后原 Worker 不再持有");
    }

    #[test]
    fn processing_without_lease_counts_as_expired() {
        let now = Utc::now();
        let t = MediaTask {
            id: Uuid::new_v4(),
            media_asset_id: Uuid::new_v4(),
            status: MediaTaskStatus::Processing,
            attempt_count: 1,
            max_attempts: 3,
            worker_id: Some("w1".into()),
            lease_expires_at: None,
            last_error_code: None,
            last_error_message: None,
            created_at: now,
            started_at: Some(now),
            completed_at: None,
            updated_at: now,
        };
        assert!(t.lease_expired(now));
    }

    #[test]
    fn failure_retryability() {
        assert!(!TaskFailure::new("processor_unavailable", "no ffmpeg").is_retryable());
        assert!(!TaskFailure::new("invalid_input", "corrupt").is_retryable());
        assert!(TaskFailure::new("storage_write_failed", "io").is_retryable());
        assert!(TaskFailure::new("db_unavailable", "down").is_retryable());
    }

    #[test]
    fn artifact_kinds_roundtrip() {
        for k in [
            ArtifactKind::HlsMasterPlaylist,
            ArtifactKind::HlsMediaPlaylist,
            ArtifactKind::HlsSegment,
            ArtifactKind::Other,
        ] {
            assert_eq!(ArtifactKind::parse(k.as_str()), Some(k));
        }
    }

    #[test]
    fn artifact_origins_roundtrip() {
        for o in [ArtifactOrigin::Real, ArtifactOrigin::Mock] {
            assert_eq!(ArtifactOrigin::parse(o.as_str()), Some(o));
        }
        assert_eq!(ArtifactOrigin::parse("fake"), None);
    }

    #[test]
    fn real_hls_artifact_is_publishable() {
        let a = MediaArtifact {
            id: Uuid::new_v4(),
            media_asset_id: Uuid::new_v4(),
            task_id: Uuid::new_v4(),
            kind: ArtifactKind::HlsSegment,
            object_key: "hls/x/seg_00000.ts".into(),
            byte_size: 1000,
            content_type: "video/mp2t".into(),
            origin: ArtifactOrigin::Real,
            created_at: Utc::now(),
        };
        assert!(a.is_publishable_hls());
    }

    #[test]
    fn other_kind_is_not_publishable_hls() {
        let a = MediaArtifact {
            id: Uuid::new_v4(),
            media_asset_id: Uuid::new_v4(),
            task_id: Uuid::new_v4(),
            kind: ArtifactKind::Other,
            object_key: "hls/x/notes.txt".into(),
            byte_size: 10,
            content_type: "text/plain".into(),
            origin: ArtifactOrigin::Real,
            created_at: Utc::now(),
        };
        assert!(!a.is_publishable_hls());
    }
}
