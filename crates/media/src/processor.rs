//! Processor 抽象。
//!
//! **本阶段只定义接口，不实现真实转码。**
//!
//! 设计约束（对应任务书 §7）：
//! - Processor 接收已领取任务与源媒体信息；
//! - 返回处理结果或结构化错误；
//! - 支持取消与超时；
//! - **不直接修改任务数据库状态**（状态变更由 Worker 依据结果完成）；
//! - 不绕过 ObjectStore 访问存储；
//! - **生成的产物必须显式标注来源（real / mock）**。

use std::path::{Path, PathBuf};
use std::time::Duration;

use opendrama_domain::{ArtifactKind, ArtifactOrigin, TaskFailure};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

/// Processor 可见的源媒体信息。
///
/// 只暴露**逻辑对象键**，不暴露宿主机路径。
#[derive(Debug, Clone)]
pub struct SourceMedia {
    /// 媒体资产 ID。
    pub media_asset_id: uuid::Uuid,
    /// 服务端生成的对象键。
    pub object_key: String,
    /// MIME 类型。
    pub content_type: String,
    /// 字节数。
    pub file_size: i64,
}

/// 处理产物描述（尚未落地到存储）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProducedArtifact {
    /// 产物种类。
    pub kind: ArtifactKind,
    /// 相对文件名（例如 `master.m3u8`、`seg_00000.ts`）。
    ///
    /// **必须是纯文件名**，不含任何目录分隔符；最终对象键由 Worker 服务端拼接。
    pub file_name: String,
    /// MIME 类型。
    pub content_type: String,
    /// 产物内容字节。
    pub data: Vec<u8>,
}

/// 处理结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessingOutcome {
    /// 产物列表。
    pub artifacts: Vec<ProducedArtifact>,
    /// 产物来源。
    ///
    /// **MockProcessor 必须返回 `Mock`；只有真实处理器返回 `Real`。**
    pub origin: ArtifactOrigin,
}

/// Processor 错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProcessorError {
    /// 处理器不可用（例如 FFmpeg 未安装）。
    #[error("processor unavailable: {0}")]
    Unavailable(String),
    /// 输入无效或损坏。
    #[error("invalid input: {0}")]
    InvalidInput(String),
    /// 处理超时。
    #[error("processing timed out")]
    Timeout,
    /// 被取消。
    #[error("processing cancelled")]
    Cancelled,
    /// 其它内部错误。
    #[error("processor error: {0}")]
    Internal(String),
}

impl ProcessorError {
    /// 转换为可持久化的失败信息（**已脱敏**）。
    pub fn to_failure(&self) -> TaskFailure {
        match self {
            Self::Unavailable(m) => TaskFailure::new("processor_unavailable", sanitize(m)),
            Self::InvalidInput(m) => TaskFailure::new("invalid_input", sanitize(m)),
            Self::Timeout => TaskFailure::new("processing_timeout", "processing timed out"),
            Self::Cancelled => TaskFailure::new("processing_cancelled", "processing was cancelled"),
            Self::Internal(m) => TaskFailure::new("processor_error", sanitize(m)),
        }
    }

    /// 是否为"处理器不可用"——此类错误不重试（重试无意义）。
    pub fn is_unavailable(&self) -> bool {
        matches!(self, Self::Unavailable(_))
    }
}

/// 脱敏：截断过长信息并去除疑似路径。
fn sanitize(msg: &str) -> String {
    let cleaned: String = msg
        .chars()
        .take(200)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    // 粗略去除绝对路径片段，避免泄漏宿主目录结构。
    let mut out = String::with_capacity(cleaned.len());
    for token in cleaned.split_whitespace() {
        if token.contains(":\\") || token.starts_with("\\\\") {
            out.push_str("[path]");
        } else {
            out.push_str(token);
        }
        out.push(' ');
    }
    out.trim().to_string()
}

/// 处理上下文。
pub struct ProcessContext<'a> {
    /// 源媒体。
    pub source: &'a SourceMedia,
    /// 本次处理专用的**隔离临时目录**（Worker 创建并保证在根目录内）。
    pub work_dir: &'a Path,
    /// 取消令牌。
    pub cancel: CancellationToken,
    /// 超时上限。
    pub timeout: Duration,
}

/// 媒体处理器接口。
///
/// 实现者必须：
/// - 只在 `ctx.work_dir` 内写临时文件；
/// - 不直接访问数据库；
/// - 通过 [`ProcessingOutcome::origin`] 如实标注产物来源。
#[async_trait::async_trait]
pub trait MediaProcessor: Send + Sync {
    /// 处理器名称（用于日志与诊断）。
    fn name(&self) -> &'static str;

    /// 是否需要 Worker 把源媒体落盘到 `work_dir/input.bin`。
    ///
    /// 真实处理器（FFmpeg 等）**必须**返回 `true`：它们需要一个本地文件路径，
    /// Worker 会据此从 ObjectStore 取回源对象；取不到就判定任务失败。
    ///
    /// 默认 `false`，Mock 等不读取真实媒体的实现无需源文件。
    fn requires_source(&self) -> bool {
        false
    }

    /// 执行处理。
    async fn process(&self, ctx: &ProcessContext<'_>) -> Result<ProcessingOutcome, ProcessorError>;
}

/// 便于 Worker 构造临时工作目录路径。
pub fn scratch_dir(base: &Path, task_id: uuid::Uuid) -> PathBuf {
    base.join(format!("task-{}", task_id.simple()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_maps_to_non_retryable_failure() {
        let f = ProcessorError::Unavailable("ffmpeg not found".into()).to_failure();
        assert_eq!(f.code, "processor_unavailable");
        assert!(!f.is_retryable(), "处理器不可用不应重试");
    }

    #[test]
    fn internal_error_is_retryable() {
        let f = ProcessorError::Internal("transient".into()).to_failure();
        assert!(f.is_retryable());
    }

    #[test]
    fn sanitize_strips_absolute_paths() {
        let f =
            ProcessorError::Internal("cannot open C:\\Users\\x\\secret.mp4".into()).to_failure();
        assert!(!f.message.contains("secret.mp4"));
        assert!(f.message.contains("[path]"));
    }

    #[test]
    fn sanitize_removes_control_chars() {
        let f = ProcessorError::Internal("bad\u{0007}input".into()).to_failure();
        assert!(!f.message.chars().any(|c| c.is_control()));
    }

    #[test]
    fn timeout_and_cancel_failures() {
        assert_eq!(
            ProcessorError::Timeout.to_failure().code,
            "processing_timeout"
        );
        assert_eq!(
            ProcessorError::Cancelled.to_failure().code,
            "processing_cancelled"
        );
    }
}
