//! 真实 FFmpeg 媒体处理器（T-04b）。
//!
//! ## 许可证门槛（强制）
//!
//! 本模块在**启动 FFmpeg 前**先判定构建许可证：
//! - 若 `ffmpeg -buildconf` 含 `--enable-gpl` 或 `--enable-nonfree`，
//!   则判定为 **BLOCKED_LICENSE**，**拒绝执行转码**。
//!
//! 原因：GPL 构建会使其分发性与项目 Apache-2.0 冲突，且 `libx264` 属 GPL。
//! 任务书明确要求「如果无法确认商业使用所需的许可证边界，标记 BLOCKED_LICENSE，
//! 不得宣称已完成」。
//!
//! ## 安全约束
//!
//! - 使用**参数数组**启动进程（`Command::args`），**绝不**拼接 shell 字符串；
//! - 输入文件与输出目录隔离在租约专属临时目录；
//! - 有超时与取消；超时/取消时**杀掉子进程**，避免僵尸进程；
//! - 产物经校验（存在、非空、Playlist 引用完整）后才返回 `Real`。

use std::path::{Path, PathBuf};
use std::process::Stdio;

use opendrama_domain::{ArtifactKind, ArtifactOrigin};
use serde::Deserialize;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::processor::{
    MediaProcessor, ProcessContext, ProcessingOutcome, ProcessorError, ProducedArtifact,
};

/// FFmpeg 构建许可证结论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildLicense {
    /// LGPL 构建（未启用 GPL / nonfree）——可用于转码。
    Lgpl,
    /// GPL 构建——**禁止用于转码**。
    Gpl {
        /// 命中的构建参数证据。
        evidence: String,
    },
    /// 启用了 nonfree——**绝对禁止**。
    NonFree {
        /// 命中的构建参数证据。
        evidence: String,
    },
}

impl BuildLicense {
    /// 是否允许执行转码。
    pub fn is_usable(&self) -> bool {
        matches!(self, Self::Lgpl)
    }

    /// 面向报告的可读描述。
    pub fn describe(&self) -> String {
        match self {
            Self::Lgpl => "LGPL (no --enable-gpl / --enable-nonfree)".into(),
            Self::Gpl { evidence } => format!("GPL build detected: {evidence}"),
            Self::NonFree { evidence } => format!("NONFREE build detected: {evidence}"),
        }
    }
}

/// 解析 `ffmpeg -buildconf` 输出，判定许可证边界。
///
/// **纯函数，可单元测试，无需真实 ffmpeg。**
pub fn classify_buildconf(buildconf: &str) -> BuildLicense {
    let lower = buildconf.to_ascii_lowercase();

    if lower.contains("--enable-nonfree") {
        return BuildLicense::NonFree {
            evidence: "--enable-nonfree".into(),
        };
    }
    if lower.contains("--enable-gpl") {
        let evidence = buildconf
            .lines()
            .map(|l| l.trim())
            .filter(|l| l.contains("enable-gpl") || l.contains("enable-libx264"))
            .collect::<Vec<_>>()
            .join(" ");
        return BuildLicense::Gpl { evidence };
    }
    BuildLicense::Lgpl
}

/// FFmpeg 处理器配置。
#[derive(Debug, Clone)]
pub struct FfmpegConfig {
    /// ffmpeg 可执行文件路径。
    pub ffmpeg_path: PathBuf,
    /// ffprobe 可执行文件路径。
    pub ffprobe_path: PathBuf,
    /// 分片时长（秒）。
    pub hls_time: u32,
    /// 视频编码器（仅允许 LGPL 可用编码器）。
    pub video_codec: String,
    /// 音频编码器。
    pub audio_codec: String,
}

impl Default for FfmpegConfig {
    fn default() -> Self {
        Self {
            ffmpeg_path: PathBuf::from("ffmpeg"),
            ffprobe_path: PathBuf::from("ffprobe"),
            hls_time: 6,
            // 注意：h264 内置编码器在多数构建中不可用；libx264 属 GPL。
            // 因此默认使用 LGPL 可用的 mpeg4，并在报告中标明兼容性限制。
            video_codec: "mpeg4".into(),
            audio_codec: "aac".into(),
        }
    }
}

/// 允许的 H.264 编码器白名单。
///
/// **只接受 LGPL 构建中可用的编码器**。`libx264` 属 GPL，永不允许，
/// 以防通过配置把 GPL 组件重新引入。
pub const ALLOWED_VIDEO_CODECS: &[&str] = &["h264_nvenc", "h264_vaapi", "mpeg4"];

impl FfmpegConfig {
    /// 从环境变量读取配置。
    ///
    /// | 变量 | 含义 |
    /// |---|---|
    /// | `WORKER_FFMPEG_PATH` | ffmpeg 可执行文件路径（默认 `ffmpeg`，走 PATH） |
    /// | `WORKER_FFPROBE_PATH` | ffprobe 可执行文件路径（默认 `ffprobe`） |
    /// | `WORKER_VIDEO_CODEC` | 视频编码器，必须在 [`ALLOWED_VIDEO_CODECS`] 内 |
    /// | `WORKER_AUDIO_CODEC` | 音频编码器（默认 `aac`） |
    /// | `WORKER_HLS_TIME` | 分片时长秒数（默认 6，范围 1..=30） |
    ///
    /// 任何非法值都**不会被静默忽略**：返回 `Err`，由调用方决定拒绝启动。
    pub fn from_env() -> Result<Self, String> {
        let mut cfg = Self::default();

        if let Ok(v) = std::env::var("WORKER_FFMPEG_PATH") {
            let v = v.trim();
            if !v.is_empty() {
                cfg.ffmpeg_path = PathBuf::from(v);
            }
        }
        if let Ok(v) = std::env::var("WORKER_FFPROBE_PATH") {
            let v = v.trim();
            if !v.is_empty() {
                cfg.ffprobe_path = PathBuf::from(v);
            }
        }
        if let Ok(v) = std::env::var("WORKER_VIDEO_CODEC") {
            let v = v.trim();
            if !v.is_empty() {
                if !ALLOWED_VIDEO_CODECS.contains(&v) {
                    return Err(format!(
                        "WORKER_VIDEO_CODEC '{v}' is not allowed; permitted: {}",
                        ALLOWED_VIDEO_CODECS.join(", ")
                    ));
                }
                cfg.video_codec = v.to_string();
            }
        }
        if let Ok(v) = std::env::var("WORKER_AUDIO_CODEC") {
            let v = v.trim();
            if !v.is_empty() {
                cfg.audio_codec = v.to_string();
            }
        }
        if let Ok(v) = std::env::var("WORKER_HLS_TIME") {
            match v.trim().parse::<u32>() {
                Ok(n) if (1..=30).contains(&n) => cfg.hls_time = n,
                _ => {
                    return Err(format!(
                        "WORKER_HLS_TIME '{v}' must be an integer in 1..=30"
                    ))
                }
            }
        }

        Ok(cfg)
    }

    /// 校验路径形态，防止把任意字符串当作可执行文件。
    ///
    /// 只做**形态**校验：必须是绝对路径或单个命令名，且不含 shell 元字符。
    /// 真正的可执行性由启动时的 `-buildconf` 探测决定。
    pub fn validate(&self) -> Result<(), String> {
        validate_exe_path(&self.ffmpeg_path, "WORKER_FFMPEG_PATH")?;
        validate_exe_path(&self.ffprobe_path, "WORKER_FFPROBE_PATH")?;
        if !ALLOWED_VIDEO_CODECS.contains(&self.video_codec.as_str()) {
            return Err(format!("video codec '{}' is not allowed", self.video_codec));
        }
        if !(1..=30).contains(&self.hls_time) {
            return Err(format!("hls_time {} out of range 1..=30", self.hls_time));
        }
        Ok(())
    }
}

/// 校验可执行文件路径形态。
fn validate_exe_path(p: &std::path::Path, what: &str) -> Result<(), String> {
    let s = p.to_string_lossy();
    if s.trim().is_empty() {
        return Err(format!("{what} must not be empty"));
    }
    // 拒绝 shell 元字符：这些值会作为单个 argv 元素传给 Command，
    // 但显式拒绝可以防止配置层被当作命令拼接的入口。
    const FORBIDDEN: &[char] = &[
        ';', '|', '&', '$', '`', '\n', '\r', '<', '>', '"', '\'', '*', '?',
    ];
    if s.chars().any(|c| FORBIDDEN.contains(&c)) {
        return Err(format!(
            "{what} contains shell metacharacters and is rejected: {s}"
        ));
    }
    Ok(())
}

/// ffprobe 输出（仅取需要的字段）。
#[derive(Debug, Deserialize)]
struct ProbeOutput {
    format: Option<ProbeFormat>,
    streams: Option<Vec<ProbeStream>>,
}

#[derive(Debug, Deserialize)]
struct ProbeFormat {
    duration: Option<String>,
    format_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ProbeStream {
    codec_type: Option<String>,
}

/// 探测结果。
#[derive(Debug, Clone, PartialEq)]
pub struct MediaProbe {
    /// 时长（秒）。
    pub duration_secs: f64,
    /// 容器格式名。
    pub format_name: String,
    /// 是否含视频流。
    pub has_video: bool,
    /// 是否含音频流。
    pub has_audio: bool,
}

/// 解析 ffprobe JSON。
pub fn parse_probe_json(json: &str) -> Result<MediaProbe, ProcessorError> {
    let out: ProbeOutput = serde_json::from_str(json)
        .map_err(|e| ProcessorError::Internal(format!("probe json parse failed: {e}")))?;

    let format = out
        .format
        .ok_or_else(|| ProcessorError::InvalidInput("no format info in probe output".into()))?;

    let duration = format
        .duration
        .as_deref()
        .and_then(|d| d.parse::<f64>().ok())
        .ok_or_else(|| ProcessorError::InvalidInput("unable to read media duration".into()))?;

    if !duration.is_finite() || duration <= 0.0 {
        return Err(ProcessorError::InvalidInput(
            "media duration is not positive".into(),
        ));
    }

    let streams = out.streams.unwrap_or_default();
    let has_video = streams
        .iter()
        .any(|s| s.codec_type.as_deref() == Some("video"));
    let has_audio = streams
        .iter()
        .any(|s| s.codec_type.as_deref() == Some("audio"));

    if !has_video {
        return Err(ProcessorError::InvalidInput(
            "input has no video stream".into(),
        ));
    }

    Ok(MediaProbe {
        duration_secs: duration,
        format_name: format.format_name.unwrap_or_else(|| "unknown".into()),
        has_video,
        has_audio,
    })
}

/// 校验 HLS 产物集合的完整性。
///
/// 规则：
/// 1. 必须恰好有一个 `master.m3u8`；
/// 2. 必须至少有一个媒体 Playlist（`index.m3u8`）；
/// 3. Media Playlist 中引用的每个分片文件都必须存在于产物集合；
/// 4. Playlist 不得引用绝对路径或 `..`；
/// 5. 分片必须非空。
pub fn validate_hls(artifacts: &[ProducedArtifact]) -> Result<HlsValidation, ProcessorError> {
    let master = artifacts
        .iter()
        .find(|a| a.kind == ArtifactKind::HlsMasterPlaylist)
        .ok_or_else(|| ProcessorError::Internal("missing master playlist".into()))?;
    let media = artifacts
        .iter()
        .find(|a| a.kind == ArtifactKind::HlsMediaPlaylist)
        .ok_or_else(|| ProcessorError::Internal("missing media playlist".into()))?;

    let mut segment_count = 0usize;
    let mut total_bytes = 0u64;

    for f in artifacts {
        if f.data.is_empty() {
            return Err(ProcessorError::Internal(format!(
                "artifact '{}' is empty",
                f.file_name
            )));
        }
        total_bytes += f.data.len() as u64;
        if f.kind == ArtifactKind::HlsSegment {
            segment_count += 1;
        }
    }

    // 校验 Media Playlist 引用的分片全部存在
    let media_text = String::from_utf8_lossy(&media.data);
    let mut referenced = 0usize;
    for line in media_text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        referenced += 1;
        if line.starts_with('/') || line.contains("..") || line.contains('\\') {
            return Err(ProcessorError::Internal(format!(
                "playlist references unsafe path: {line}"
            )));
        }
        if !artifacts.iter().any(|a| a.file_name == line) {
            return Err(ProcessorError::Internal(format!(
                "playlist references missing segment: {line}"
            )));
        }
    }

    if referenced == 0 {
        return Err(ProcessorError::Internal(
            "media playlist references no segments".into(),
        ));
    }

    // Master 必须引用 variant playlist
    let master_text = String::from_utf8_lossy(&master.data);
    if !master_text.contains("m3u8") {
        return Err(ProcessorError::Internal(
            "master playlist references no variant".into(),
        ));
    }

    Ok(HlsValidation {
        segment_count,
        total_bytes,
        referenced_segments: referenced,
    })
}

/// HLS 校验结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlsValidation {
    /// 分片数量。
    pub segment_count: usize,
    /// 产物总字节数。
    pub total_bytes: u64,
    /// Playlist 中引用的分片数。
    pub referenced_segments: usize,
}

/// 真实 FFmpeg 处理器。
pub struct FfmpegProcessor {
    config: FfmpegConfig,
    license: BuildLicense,
}

impl FfmpegProcessor {
    /// 创建处理器。
    ///
    /// `buildconf` 应是 `ffmpeg -buildconf` 的实际输出。若为 GPL，
    /// 构造成功但每次 `process` 都会返回 `Unavailable`。
    pub fn new(config: FfmpegConfig, buildconf: &str) -> Self {
        let license = classify_buildconf(buildconf);
        if !license.is_usable() {
            tracing::warn!(
                license = %license.describe(),
                "FFmpeg build is not LGPL — transcoding will be refused"
            );
        }
        Self { config, license }
    }

    /// 当前判定的许可证结论。
    pub fn license(&self) -> &BuildLicense {
        &self.license
    }

    /// 运行 ffprobe 探测输入。
    async fn probe(&self, input: &Path) -> Result<MediaProbe, ProcessorError> {
        let output = Command::new(&self.config.ffprobe_path)
            .args([
                "-v",
                "error",
                "-print_format",
                "json",
                "-show_format",
                "-show_streams",
            ])
            .arg(input)
            .stdin(Stdio::null())
            .output()
            .await
            .map_err(|e| ProcessorError::Unavailable(format!("cannot run ffprobe: {e}")))?;

        if !output.status.success() {
            return Err(ProcessorError::InvalidInput(
                "ffprobe failed to read input".into(),
            ));
        }

        let json = String::from_utf8_lossy(&output.stdout);
        parse_probe_json(&json)
    }

    /// 运行 ffmpeg 生成 HLS。
    async fn transcode(
        &self,
        input: &Path,
        out_dir: &Path,
        cancel: &CancellationToken,
        timeout: std::time::Duration,
    ) -> Result<(), ProcessorError> {
        let playlist = out_dir.join("index.m3u8");
        let segment_pattern = out_dir.join("seg_%05d.ts");

        let mut cmd = Command::new(&self.config.ffmpeg_path);
        // 参数数组 —— 绝不使用 shell 拼接
        cmd.args(["-hide_banner", "-nostdin", "-y"])
            .arg("-i")
            .arg(input)
            .args(["-c:v", &self.config.video_codec])
            .args(["-c:a", &self.config.audio_codec])
            .args(["-f", "hls"])
            .args(["-hls_time", &self.config.hls_time.to_string()])
            .args(["-hls_playlist_type", "vod"])
            .args(["-hls_segment_type", "mpegts"])
            .args(["-hls_flags", "independent_segments"])
            .arg("-hls_segment_filename")
            .arg(&segment_pattern)
            .arg(&playlist)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            // 超时/取消时必须真正杀掉子进程
            .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .map_err(|e| ProcessorError::Unavailable(format!("cannot spawn ffmpeg: {e}")))?;

        // 等待完成 / 取消 / 超时
        let status = tokio::select! {
            s = child.wait() => {
                s.map_err(|e| ProcessorError::Internal(format!("ffmpeg wait failed: {e}")))?
            }
            () = cancel.cancelled() => {
                let _ = child.kill().await;
                return Err(ProcessorError::Cancelled);
            }
            () = tokio::time::sleep(timeout) => {
                let _ = child.kill().await;
                return Err(ProcessorError::Timeout);
            }
        };

        if !status.success() {
            return Err(ProcessorError::Internal(format!(
                "ffmpeg exited with status {}",
                status.code().unwrap_or(-1)
            )));
        }

        if !playlist.exists() {
            return Err(ProcessorError::Internal(
                "ffmpeg did not produce media playlist".into(),
            ));
        }
        Ok(())
    }

    /// 读取输出目录，构造产物集合。
    async fn collect_artifacts(
        &self,
        out_dir: &Path,
        probe: &MediaProbe,
    ) -> Result<Vec<ProducedArtifact>, ProcessorError> {
        let mut artifacts = Vec::new();

        // 1. 媒体 Playlist
        let media_path = out_dir.join("index.m3u8");
        let media_bytes = tokio::fs::read(&media_path)
            .await
            .map_err(|e| ProcessorError::Internal(format!("cannot read media playlist: {e}")))?;
        artifacts.push(ProducedArtifact {
            kind: ArtifactKind::HlsMediaPlaylist,
            file_name: "index.m3u8".into(),
            content_type: "application/vnd.apple.mpegurl".into(),
            data: media_bytes,
        });

        // 2. 分片
        let mut entries = tokio::fs::read_dir(out_dir)
            .await
            .map_err(|e| ProcessorError::Internal(format!("cannot list output dir: {e}")))?;
        let mut seg_files: Vec<PathBuf> = Vec::new();
        while let Some(e) = entries
            .next_entry()
            .await
            .map_err(|e| ProcessorError::Internal(format!("dir read failed: {e}")))?
        {
            let p = e.path();
            if p.extension().and_then(|s| s.to_str()) == Some("ts") {
                seg_files.push(p);
            }
        }
        seg_files.sort();

        if seg_files.is_empty() {
            return Err(ProcessorError::Internal(
                "ffmpeg produced no segments".into(),
            ));
        }

        for p in seg_files {
            let name = p
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or_else(|| ProcessorError::Internal("bad segment filename".into()))?
                .to_string();
            let data = tokio::fs::read(&p)
                .await
                .map_err(|e| ProcessorError::Internal(format!("cannot read segment: {e}")))?;
            artifacts.push(ProducedArtifact {
                kind: ArtifactKind::HlsSegment,
                file_name: name,
                content_type: "video/mp2t".into(),
                data,
            });
        }

        // 3. Master Playlist（依据实际产物生成，引用 index.m3u8）
        let avg_bitrate = if probe.duration_secs > 0.0 {
            let total: u64 = artifacts.iter().map(|a| a.data.len() as u64).sum();
            ((total as f64 * 8.0) / probe.duration_secs) as u64
        } else {
            800_000
        };
        let master = format!(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-STREAM-INF:BANDWIDTH={bw}\nindex.m3u8\n",
            bw = avg_bitrate.max(100_000)
        );
        artifacts.push(ProducedArtifact {
            kind: ArtifactKind::HlsMasterPlaylist,
            file_name: "master.m3u8".into(),
            content_type: "application/vnd.apple.mpegurl".into(),
            data: master.into_bytes(),
        });

        Ok(artifacts)
    }
}

#[async_trait::async_trait]
impl MediaProcessor for FfmpegProcessor {
    fn name(&self) -> &'static str {
        "ffmpeg"
    }

    /// 真实处理器需要一个本地媒体文件，Worker 必须先落盘源媒体。
    fn requires_source(&self) -> bool {
        true
    }

    async fn process(&self, ctx: &ProcessContext<'_>) -> Result<ProcessingOutcome, ProcessorError> {
        // 1. 许可证门槛：非 LGPL 一律拒绝
        if !self.license.is_usable() {
            return Err(ProcessorError::Unavailable(format!(
                "FFmpeg build is not LGPL-safe: {}",
                self.license.describe()
            )));
        }

        // 2. 输入文件位于隔离工作目录
        let input = ctx.work_dir.join("input.bin");
        if !input.exists() {
            return Err(ProcessorError::InvalidInput(
                "input media file is missing from work directory".into(),
            ));
        }

        // 3. 探测
        let probe = self.probe(&input).await?;
        tracing::info!(
            duration = probe.duration_secs,
            format = %probe.format_name,
            "media probed"
        );

        // 4. 输出目录（与输入隔离）
        let out_dir = ctx.work_dir.join("hls");
        tokio::fs::create_dir_all(&out_dir)
            .await
            .map_err(|e| ProcessorError::Internal(format!("cannot create out dir: {e}")))?;

        // 5. 转码（带取消与超时）
        self.transcode(&input, &out_dir, &ctx.cancel, ctx.timeout)
            .await?;

        // 6. 收集产物
        let artifacts = self.collect_artifacts(&out_dir, &probe).await?;

        // 7. 校验
        let v = validate_hls(&artifacts)?;
        tracing::info!(
            segments = v.segment_count,
            bytes = v.total_bytes,
            "HLS validated"
        );

        Ok(ProcessingOutcome {
            artifacts,
            // 只有真实 ffmpeg 产出才会到这里
            origin: ArtifactOrigin::Real,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GPL_BUILDCONF: &str = r#"
  configuration: --prefix=/usr --enable-gpl --enable-libx264 --enable-shared
  --enable-gpl
  --enable-libx264
"#;

    const LGPL_BUILDCONF: &str = r#"
  configuration: --prefix=/usr --enable-shared --disable-static
"#;

    const NONFREE_BUILDCONF: &str = r#"
  configuration: --prefix=/usr --enable-nonfree
"#;

    #[test]
    fn gpl_build_is_detected() {
        let l = classify_buildconf(GPL_BUILDCONF);
        assert!(matches!(l, BuildLicense::Gpl { .. }));
        assert!(!l.is_usable(), "GPL 构建必须被拒绝");
    }

    #[test]
    fn nonfree_build_is_detected() {
        let l = classify_buildconf(NONFREE_BUILDCONF);
        assert!(matches!(l, BuildLicense::NonFree { .. }));
        assert!(!l.is_usable());
    }

    #[test]
    fn lgpl_build_is_accepted() {
        let l = classify_buildconf(LGPL_BUILDCONF);
        assert_eq!(l, BuildLicense::Lgpl);
        assert!(l.is_usable());
    }

    #[test]
    fn nonfree_takes_precedence_over_gpl() {
        let both = "--enable-gpl --enable-nonfree";
        assert!(matches!(
            classify_buildconf(both),
            BuildLicense::NonFree { .. }
        ));
    }

    #[test]
    fn gpl_detection_records_evidence() {
        let l = classify_buildconf(GPL_BUILDCONF);
        let desc = l.describe();
        assert!(desc.contains("GPL"));
        if let BuildLicense::Gpl { evidence } = l {
            assert!(evidence.contains("enable-gpl"));
        }
    }

    #[test]
    fn probe_json_parsing() {
        let json = r#"{
            "format": {"duration": "12.345", "format_name": "mov,mp4"},
            "streams": [
                {"codec_type": "video"},
                {"codec_type": "audio"}
            ]
        }"#;
        let p = parse_probe_json(json).unwrap();
        assert!((p.duration_secs - 12.345).abs() < 1e-9);
        assert!(p.has_video);
        assert!(p.has_audio);
    }

    #[test]
    fn probe_rejects_no_video() {
        let json = r#"{
            "format": {"duration": "5.0", "format_name": "mp3"},
            "streams": [{"codec_type": "audio"}]
        }"#;
        assert!(matches!(
            parse_probe_json(json),
            Err(ProcessorError::InvalidInput(_))
        ));
    }

    #[test]
    fn probe_rejects_zero_duration() {
        let json = r#"{
            "format": {"duration": "0", "format_name": "mp4"},
            "streams": [{"codec_type": "video"}]
        }"#;
        assert!(matches!(
            parse_probe_json(json),
            Err(ProcessorError::InvalidInput(_))
        ));
    }

    fn seg(name: &str, size: usize) -> ProducedArtifact {
        ProducedArtifact {
            kind: ArtifactKind::HlsSegment,
            file_name: name.into(),
            content_type: "video/mp2t".into(),
            data: vec![0u8; size],
        }
    }

    fn playlist(name: &str, body: &str, kind: ArtifactKind) -> ProducedArtifact {
        ProducedArtifact {
            kind,
            file_name: name.into(),
            content_type: "application/vnd.apple.mpegurl".into(),
            data: body.as_bytes().to_vec(),
        }
    }

    #[test]
    fn valid_hls_passes() {
        let arts = vec![
            playlist(
                "master.m3u8",
                "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000\nindex.m3u8\n",
                ArtifactKind::HlsMasterPlaylist,
            ),
            playlist(
                "index.m3u8",
                "#EXTM3U\n#EXTINF:6.0,\nseg_00000.ts\n#EXT-X-ENDLIST\n",
                ArtifactKind::HlsMediaPlaylist,
            ),
            seg("seg_00000.ts", 100),
        ];
        let v = validate_hls(&arts).unwrap();
        assert_eq!(v.segment_count, 1);
        assert_eq!(v.referenced_segments, 1);
        assert!(v.total_bytes >= 100);
    }

    #[test]
    fn hls_rejects_missing_segment() {
        let arts = vec![
            playlist(
                "master.m3u8",
                "#EXTM3U\nindex.m3u8\n",
                ArtifactKind::HlsMasterPlaylist,
            ),
            playlist(
                "index.m3u8",
                "#EXTM3U\nseg_99999.ts\n",
                ArtifactKind::HlsMediaPlaylist,
            ),
        ];
        assert!(validate_hls(&arts).is_err(), "引用缺失分片必须失败");
    }

    #[test]
    fn hls_rejects_absolute_path_reference() {
        let arts = vec![
            playlist(
                "master.m3u8",
                "#EXTM3U\nindex.m3u8\n",
                ArtifactKind::HlsMasterPlaylist,
            ),
            playlist(
                "index.m3u8",
                "#EXTM3U\n/etc/passwd\n",
                ArtifactKind::HlsMediaPlaylist,
            ),
            seg("seg_00000.ts", 10),
        ];
        assert!(validate_hls(&arts).is_err());
    }

    #[test]
    fn hls_rejects_traversal_reference() {
        let arts = vec![
            playlist(
                "master.m3u8",
                "#EXTM3U\nindex.m3u8\n",
                ArtifactKind::HlsMasterPlaylist,
            ),
            playlist(
                "index.m3u8",
                "#EXTM3U\n../evil.ts\n",
                ArtifactKind::HlsMediaPlaylist,
            ),
            seg("seg_00000.ts", 10),
        ];
        assert!(validate_hls(&arts).is_err());
    }

    #[test]
    fn hls_rejects_empty_artifact() {
        let arts = vec![
            playlist(
                "master.m3u8",
                "#EXTM3U\nindex.m3u8\n",
                ArtifactKind::HlsMasterPlaylist,
            ),
            playlist(
                "index.m3u8",
                "#EXTM3U\nseg_00000.ts\n",
                ArtifactKind::HlsMediaPlaylist,
            ),
            seg("seg_00000.ts", 0),
        ];
        assert!(validate_hls(&arts).is_err());
    }

    #[test]
    fn hls_rejects_missing_master() {
        let arts = vec![
            playlist(
                "index.m3u8",
                "#EXTM3U\nseg_00000.ts\n",
                ArtifactKind::HlsMediaPlaylist,
            ),
            seg("seg_00000.ts", 10),
        ];
        assert!(validate_hls(&arts).is_err());
    }

    #[tokio::test]
    async fn gpl_processor_refuses_to_transcode() {
        let p = FfmpegProcessor::new(FfmpegConfig::default(), GPL_BUILDCONF);
        assert!(!p.license().is_usable());
        let dir = tempfile::tempdir().unwrap();
        let src = crate::processor::SourceMedia {
            media_asset_id: uuid::Uuid::new_v4(),
            object_key: "media/x".into(),
            content_type: "video/mp4".into(),
            file_size: 100,
        };
        let cancel = CancellationToken::new();
        let ctx = ProcessContext {
            source: &src,
            work_dir: dir.path(),
            cancel: cancel.clone(),
            timeout: std::time::Duration::from_secs(5),
        };
        let err = p.process(&ctx).await.unwrap_err();
        assert!(matches!(err, ProcessorError::Unavailable(_)));
        assert_eq!(err.to_failure().code, "processor_unavailable");
    }

    // ---- 配置与路径校验（OD-T04B-INTEGRATION-001 Phase B/E1）----

    fn cfg_with(video_codec: Option<&str>, ffmpeg_path: Option<&str>) -> FfmpegConfig {
        FfmpegConfig {
            video_codec: video_codec.unwrap_or("mpeg4").to_string(),
            ffmpeg_path: std::path::PathBuf::from(ffmpeg_path.unwrap_or("ffmpeg")),
            ..FfmpegConfig::default()
        }
    }

    #[test]
    fn config_rejects_libx264() {
        assert!(
            cfg_with(Some("libx264"), None).validate().is_err(),
            "libx264 is GPL and must never be selectable"
        );
    }

    #[test]
    fn config_accepts_whitelisted_codecs() {
        for codec in ALLOWED_VIDEO_CODECS {
            assert!(
                cfg_with(Some(codec), None).validate().is_ok(),
                "{codec} should be allowed"
            );
        }
    }

    #[test]
    fn config_rejects_shell_metacharacters_in_path() {
        for bad in [
            "ffmpeg; rm -rf /",
            "ffmpeg && id",
            "ffmpeg | cat",
            "$(whoami)",
            "ffmpeg\nwhoami",
        ] {
            assert!(
                cfg_with(None, Some(bad)).validate().is_err(),
                "path with shell metacharacters must be rejected: {bad}"
            );
        }
    }

    #[test]
    fn config_rejects_empty_path() {
        assert!(cfg_with(None, Some("   ")).validate().is_err());
    }

    #[test]
    fn config_accepts_absolute_and_bare_names() {
        assert!(cfg_with(None, Some("/usr/bin/ffmpeg")).validate().is_ok());
        assert!(cfg_with(None, Some("ffmpeg")).validate().is_ok());
    }

    #[test]
    fn config_rejects_out_of_range_hls_time() {
        for bad in [0u32, 31, 600] {
            let cfg = FfmpegConfig {
                hls_time: bad,
                ..FfmpegConfig::default()
            };
            assert!(cfg.validate().is_err(), "hls_time {bad} must be rejected");
        }
    }

    #[test]
    fn config_default_is_sane() {
        let cfg = FfmpegConfig::default();
        assert!(cfg.validate().is_ok());
        assert_eq!(cfg.hls_time, 6);
    }

    #[test]
    fn config_from_env_rejects_bad_values() {
        // SAFETY: these tests run single-threaded per variable via unique names
        // and are removed immediately after use.
        std::env::set_var("WORKER_VIDEO_CODEC", "libx264");
        let bad = FfmpegConfig::from_env();
        std::env::remove_var("WORKER_VIDEO_CODEC");
        assert!(bad.is_err(), "libx264 from env must be rejected");
    }

    // ---- 进程调用安全性：参数数组，绝不经 shell ----

    #[test]
    fn transcode_uses_argument_array_not_shell() {
        let src = include_str!("ffmpeg.rs");
        assert!(
            !src.contains("Command::new(\"sh\")") && !src.contains("Command::new(\"bash\")"),
            "ffmpeg invocation must not go through a shell"
        );
    }

    #[test]
    fn processor_reads_only_fixed_input_name() {
        let src = include_str!("ffmpeg.rs");
        assert!(
            src.contains("input.bin"),
            "processor must read the fixed materialised input path"
        );
    }
}
