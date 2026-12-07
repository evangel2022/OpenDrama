//! 测试用 MockProcessor。
//!
//! **严格约束（对应任务书 §7、§12）：**
//! - 产出的所有产物 `origin` 恒为 [`ArtifactOrigin::Mock`]；
//! - 因此**永远不会**使媒体资产变为 READY（数据库层的
//!   `has_publishable_artifacts` 只认 `origin='real'`）；
//! - 本类型只应在测试与显式诊断模式下使用。
//!
//! 本模块**不产生任何真实转码**，也不生成真实 HLS 内容：
//! 产物内容只是带标记的占位文本，用于验证登记与一致性流程。

use std::time::Duration;

use opendrama_domain::{ArtifactKind, ArtifactOrigin};
use tokio_util::sync::CancellationToken;

use crate::processor::{
    MediaProcessor, ProcessContext, ProcessingOutcome, ProcessorError, ProducedArtifact,
};

/// Mock 产物内容前缀，便于在存储中识别测试数据。
pub const MOCK_MARKER: &str = "# OPENDRA-MOCK-ARTIFACT — NOT REAL MEDIA\n";

/// Mock 行为模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MockBehavior {
    /// 成功返回 Mock 产物。
    Succeed,
    /// 返回可重试错误。
    FailRetryable,
    /// 返回不可重试错误（处理器不可用）。
    FailUnavailable,
    /// 返回输入无效错误。
    FailInvalidInput,
    /// 延迟 `delay` 后成功（用于测试超时/并发）。
    DelayThenSucceed,
    /// 延迟 `delay` 后失败。
    DelayThenFail,
    /// 无限等待直到被取消。
    WaitForCancellation,
}

/// 可配置的 Mock 处理器。
#[derive(Debug, Clone)]
pub struct MockProcessor {
    behavior: MockBehavior,
    delay: Duration,
    /// 生成的分片数量。
    segment_count: usize,
}

impl MockProcessor {
    /// 成功处理器（默认 3 个分片）。
    pub fn succeeding() -> Self {
        Self {
            behavior: MockBehavior::Succeed,
            delay: Duration::ZERO,
            segment_count: 3,
        }
    }

    /// 指定行为的处理器。
    pub fn with_behavior(behavior: MockBehavior) -> Self {
        Self {
            behavior,
            delay: Duration::ZERO,
            segment_count: 3,
        }
    }

    /// 带延迟的处理器。
    pub fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    /// 设置分片数量。
    pub fn with_segment_count(mut self, n: usize) -> Self {
        self.segment_count = n;
        self
    }

    /// 生成本次行为的产物集合。
    fn build_artifacts(&self, ctx: &ProcessContext<'_>) -> Vec<ProducedArtifact> {
        let mut out = Vec::new();

        let master = format!(
            "{MOCK_MARKER}#EXTM3U\n# asset: {}\n# NOTE: mock playlist for pipeline tests only\n\
             #EXT-X-STREAM-INF:BANDWIDTH=800000\nindex.m3u8\n",
            ctx.source.object_key
        );
        out.push(ProducedArtifact {
            kind: ArtifactKind::HlsMasterPlaylist,
            file_name: "master.m3u8".to_string(),
            content_type: "application/vnd.apple.mpegurl".to_string(),
            data: master.into_bytes(),
        });

        let mut media =
            format!("{MOCK_MARKER}#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:6\n");
        for i in 0..self.segment_count {
            media.push_str(&format!("#EXTINF:6.000,\nseg_{i:05}.ts\n"));
        }
        media.push_str("#EXT-X-ENDLIST\n");
        out.push(ProducedArtifact {
            kind: ArtifactKind::HlsMediaPlaylist,
            file_name: "index.m3u8".to_string(),
            content_type: "application/vnd.apple.mpegurl".to_string(),
            data: media.into_bytes(),
        });

        for i in 0..self.segment_count {
            out.push(ProducedArtifact {
                kind: ArtifactKind::HlsSegment,
                file_name: format!("seg_{i:05}.ts"),
                content_type: "video/mp2t".to_string(),
                data: format!("{MOCK_MARKER}segment {i}\n").into_bytes(),
            });
        }

        out
    }

    /// 等待指定时长，同时响应取消。
    async fn sleep_or_cancel(
        &self,
        delay: Duration,
        cancel: &CancellationToken,
    ) -> Result<(), ProcessorError> {
        if delay.is_zero() {
            if cancel.is_cancelled() {
                return Err(ProcessorError::Cancelled);
            }
            return Ok(());
        }
        tokio::select! {
            () = tokio::time::sleep(delay) => Ok(()),
            () = cancel.cancelled() => Err(ProcessorError::Cancelled),
        }
    }
}

#[async_trait::async_trait]
impl MediaProcessor for MockProcessor {
    fn name(&self) -> &'static str {
        "mock"
    }

    async fn process(&self, ctx: &ProcessContext<'_>) -> Result<ProcessingOutcome, ProcessorError> {
        match self.behavior {
            MockBehavior::FailRetryable => {
                return Err(ProcessorError::Internal("mock retryable failure".into()))
            }
            MockBehavior::FailUnavailable => {
                return Err(ProcessorError::Unavailable(
                    "mock processor unavailable".into(),
                ))
            }
            MockBehavior::FailInvalidInput => {
                return Err(ProcessorError::InvalidInput("mock invalid input".into()))
            }
            MockBehavior::WaitForCancellation => {
                ctx.cancel.cancelled().await;
                return Err(ProcessorError::Cancelled);
            }
            _ => {}
        }

        self.sleep_or_cancel(self.delay, &ctx.cancel).await?;

        if matches!(self.behavior, MockBehavior::DelayThenFail) {
            return Err(ProcessorError::Internal("mock delayed failure".into()));
        }

        // 在隔离工作目录内落盘（模拟真实处理器写文件的行为）。
        let artifacts = self.build_artifacts(ctx);
        for a in &artifacts {
            let path = ctx.work_dir.join(&a.file_name);
            tokio::fs::write(&path, &a.data)
                .await
                .map_err(|e| ProcessorError::Internal(format!("write failed: {e}")))?;
        }

        Ok(ProcessingOutcome {
            artifacts,
            // **关键：永远是 Mock，绝不可能是 Real。**
            origin: ArtifactOrigin::Mock,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::processor::SourceMedia;
    use std::path::Path;

    /// 测试夹具：持有 source 以保证生命周期。
    struct Fixture {
        source: SourceMedia,
    }

    fn fixture() -> Fixture {
        Fixture {
            source: SourceMedia {
                media_asset_id: uuid::Uuid::new_v4(),
                object_key: "media/2026/12/x".into(),
                content_type: "video/mp4".into(),
                file_size: 100,
            },
        }
    }

    fn make_ctx<'a>(
        f: &'a Fixture,
        dir: &'a Path,
        cancel: &'a CancellationToken,
    ) -> ProcessContext<'a> {
        ProcessContext {
            source: &f.source,
            work_dir: dir,
            cancel: cancel.clone(),
            timeout: Duration::from_secs(5),
        }
    }

    #[tokio::test]
    async fn mock_success_never_returns_real_origin() {
        let dir = tempfile::tempdir().unwrap();
        let f = fixture();
        let cancel = CancellationToken::new();
        let c = make_ctx(&f, dir.path(), &cancel);

        let out = MockProcessor::succeeding().process(&c).await.unwrap();

        assert_eq!(
            out.origin,
            ArtifactOrigin::Mock,
            "MockProcessor 绝不返回 Real"
        );
        assert!(!out.origin.is_publishable());
        assert!(!out.artifacts.is_empty());
    }

    #[tokio::test]
    async fn mock_produces_expected_artifacts() {
        let dir = tempfile::tempdir().unwrap();
        let f = fixture();
        let cancel = CancellationToken::new();
        let c = make_ctx(&f, dir.path(), &cancel);

        let out = MockProcessor::succeeding()
            .with_segment_count(2)
            .process(&c)
            .await
            .unwrap();

        let masters = out
            .artifacts
            .iter()
            .filter(|a| a.kind == ArtifactKind::HlsMasterPlaylist)
            .count();
        let playlists = out
            .artifacts
            .iter()
            .filter(|a| a.kind == ArtifactKind::HlsMediaPlaylist)
            .count();
        let segments = out
            .artifacts
            .iter()
            .filter(|a| a.kind == ArtifactKind::HlsSegment)
            .count();
        assert_eq!(masters, 1);
        assert_eq!(playlists, 1);
        assert_eq!(segments, 2);

        // 文件确实写入了工作目录
        assert!(dir.path().join("master.m3u8").exists());
        assert!(dir.path().join("index.m3u8").exists());
    }

    #[tokio::test]
    async fn mock_artifacts_carry_marker() {
        let dir = tempfile::tempdir().unwrap();
        let f = fixture();
        let cancel = CancellationToken::new();
        let c = make_ctx(&f, dir.path(), &cancel);
        let out = MockProcessor::succeeding().process(&c).await.unwrap();
        for a in &out.artifacts {
            let text = String::from_utf8_lossy(&a.data);
            assert!(
                text.starts_with(MOCK_MARKER),
                "每个 Mock 产物都应带标记: {}",
                a.file_name
            );
        }
    }

    #[tokio::test]
    async fn mock_retryable_failure() {
        let dir = tempfile::tempdir().unwrap();
        let f = fixture();
        let cancel = CancellationToken::new();
        let c = make_ctx(&f, dir.path(), &cancel);
        let err = MockProcessor::with_behavior(MockBehavior::FailRetryable)
            .process(&c)
            .await
            .unwrap_err();
        assert!(err.to_failure().is_retryable());
    }

    #[tokio::test]
    async fn mock_unavailable_failure_is_not_retryable() {
        let dir = tempfile::tempdir().unwrap();
        let f = fixture();
        let cancel = CancellationToken::new();
        let c = make_ctx(&f, dir.path(), &cancel);
        let err = MockProcessor::with_behavior(MockBehavior::FailUnavailable)
            .process(&c)
            .await
            .unwrap_err();
        assert!(err.is_unavailable());
        assert!(!err.to_failure().is_retryable());
    }

    #[tokio::test]
    async fn mock_invalid_input_failure() {
        let dir = tempfile::tempdir().unwrap();
        let f = fixture();
        let cancel = CancellationToken::new();
        let c = make_ctx(&f, dir.path(), &cancel);
        let err = MockProcessor::with_behavior(MockBehavior::FailInvalidInput)
            .process(&c)
            .await
            .unwrap_err();
        assert_eq!(err.to_failure().code, "invalid_input");
    }

    #[tokio::test]
    async fn mock_delay_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let f = fixture();
        let cancel = CancellationToken::new();
        let c = make_ctx(&f, dir.path(), &cancel);
        let sw = std::time::Instant::now();
        let out = MockProcessor::with_behavior(MockBehavior::DelayThenSucceed)
            .with_delay(Duration::from_millis(80))
            .process(&c)
            .await
            .unwrap();
        assert!(sw.elapsed() >= Duration::from_millis(70));
        assert_eq!(out.origin, ArtifactOrigin::Mock);
    }

    #[tokio::test]
    async fn mock_delay_then_fail() {
        let dir = tempfile::tempdir().unwrap();
        let f = fixture();
        let cancel = CancellationToken::new();
        let c = make_ctx(&f, dir.path(), &cancel);
        let err = MockProcessor::with_behavior(MockBehavior::DelayThenFail)
            .with_delay(Duration::from_millis(30))
            .process(&c)
            .await
            .unwrap_err();
        assert!(err.to_failure().is_retryable());
    }

    #[tokio::test]
    async fn mock_cancellation_while_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let f = fixture();
        let cancel = CancellationToken::new();
        let cancel2 = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel2.cancel();
        });
        let c = make_ctx(&f, dir.path(), &cancel);
        let err = MockProcessor::with_behavior(MockBehavior::WaitForCancellation)
            .process(&c)
            .await
            .unwrap_err();
        assert!(matches!(err, ProcessorError::Cancelled));
    }

    #[tokio::test]
    async fn mock_cancellation_during_delay() {
        let dir = tempfile::tempdir().unwrap();
        let f = fixture();
        let cancel = CancellationToken::new();
        let cancel2 = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            cancel2.cancel();
        });
        let c = make_ctx(&f, dir.path(), &cancel);
        let err = MockProcessor::with_behavior(MockBehavior::DelayThenSucceed)
            .with_delay(Duration::from_secs(10))
            .process(&c)
            .await
            .unwrap_err();
        assert!(matches!(err, ProcessorError::Cancelled));
    }
}
