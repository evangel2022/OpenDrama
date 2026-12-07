//! 媒体资产领域模型。
//!
//! 与 [`crate::storage`] 配合：对象键由存储层生成，文件名由本模块规范化，
//! 二者严格分离，原始文件名**永不**参与物理路径构造。

use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::storage::{ObjectKey, StorageBackend};

/// 原始文件名允许的最大字符数（按 Unicode 标量计）。
pub const MAX_FILENAME_CHARS: usize = 255;

/// 上传状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UploadStatus {
    /// 已写入存储且已建立记录，对象可用。
    Completed,
    /// 记录已创建，但对象尚未确认写入完成（等待补偿或重试）。
    Pending,
    /// 处理失败。
    Failed,
}

impl UploadStatus {
    /// 数据库存储值。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Pending => "pending",
            Self::Failed => "failed",
        }
    }

    /// 从数据库值解析。
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "completed" => Some(Self::Completed),
            "pending" => Some(Self::Pending),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }

    /// 全部合法取值。
    pub fn all() -> &'static [Self] {
        &[Self::Completed, Self::Pending, Self::Failed]
    }
}

/// 媒体资产。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaAsset {
    /// 资产 ID。
    pub id: Uuid,
    /// 服务端生成的对象键。
    pub object_key: String,
    /// 规范化后的原始文件名（仅用于展示，不参与路径）。
    pub original_filename: String,
    /// 服务端判定的 MIME 类型。
    pub content_type: String,
    /// 实际字节数。
    pub file_size: i64,
    /// SHA-256 十六进制摘要（小写）。
    pub checksum: String,
    /// 存储后端。
    pub storage_backend: StorageBackend,
    /// 上传状态。
    pub upload_status: UploadStatus,
    /// 创建时间。
    pub created_at: DateTime<Utc>,
    /// 更新时间。
    pub updated_at: DateTime<Utc>,
}

/// 文件名规范化错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FileNameError {
    /// 文件名为空或仅含空白。
    #[error("filename must not be empty")]
    Empty,
    /// 文件名过长。
    #[error("filename must not exceed {MAX_FILENAME_CHARS} characters")]
    TooLong,
    /// 文件名清洗后不包含任何安全的可见字符。
    #[error("filename contains no usable characters")]
    NoUsableCharacters,
}

impl fmt::Display for MediaAsset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "MediaAsset({}, {})", self.id, self.content_type)
    }
}

impl MediaAsset {
    /// 获取对象键的领域类型（校验失败说明数据库被污染）。
    pub fn object_key_parsed(&self) -> Result<ObjectKey, crate::storage::ObjectKeyError> {
        ObjectKey::parse(&self.object_key)
    }
}

/// 将客户端提供的文件名规范化为可安全展示的名称。
///
/// 规则：
/// 1. 只取最后一段路径（同时处理 `/` 与 `\`，兼容各类客户端）；
/// 2. 去除控制字符；
/// 3. 替换 Windows/URL 下的危险字符为 `_`；
/// 4. 去除首尾空白与结尾的点（Windows 不允许）；
/// 5. 拒绝空结果与纯点号名称（`.`、`..`）；
/// 6. 截断到 [`MAX_FILENAME_CHARS`]。
///
/// 返回值**只用于展示与记录**，绝不作为物理路径的一部分。
pub fn normalize_filename(raw: &str) -> Result<String, FileNameError> {
    if raw.trim().is_empty() {
        return Err(FileNameError::Empty);
    }

    // 1. 剥离目录成分（两种分隔符都处理）。
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("").trim();

    if base.is_empty() {
        return Err(FileNameError::Empty);
    }

    // 2-3. 过滤控制字符，替换危险字符。
    let mut cleaned = String::with_capacity(base.len());
    for ch in base.chars() {
        if ch.is_control() {
            continue;
        }
        let safe = match ch {
            '<' | '>' | ':' | '"' | '|' | '?' | '*' | '\0' => '_',
            _ => ch,
        };
        cleaned.push(safe);
    }

    // 4. 去除首尾空白与结尾的点/空格。
    let trimmed = cleaned.trim().trim_end_matches(['.', ' ']).trim();

    // 5. 拒绝纯点号或无可用字符。
    if trimmed.is_empty() || trimmed.chars().all(|c| c == '.') {
        return Err(FileNameError::NoUsableCharacters);
    }

    // 6. 截断。
    let result: String = trimmed.chars().take(MAX_FILENAME_CHARS).collect();
    if result.is_empty() {
        return Err(FileNameError::NoUsableCharacters);
    }
    if raw.trim().chars().count() > MAX_FILENAME_CHARS {
        return Err(FileNameError::TooLong);
    }

    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_status_roundtrips() {
        for s in UploadStatus::all() {
            assert_eq!(UploadStatus::parse(s.as_str()), Some(*s));
        }
        assert_eq!(UploadStatus::parse("bogus"), None);
    }

    #[test]
    fn normalize_keeps_normal_names() {
        assert_eq!(normalize_filename("video.mp4").unwrap(), "video.mp4");
        assert_eq!(
            normalize_filename("我的短剧 第1集.mp4").unwrap(),
            "我的短剧 第1集.mp4"
        );
    }

    #[test]
    fn normalize_strips_path_components() {
        assert_eq!(normalize_filename("../../etc/passwd").unwrap(), "passwd");
        assert_eq!(
            normalize_filename("C:\\Windows\\System32\\evil.exe").unwrap(),
            "evil.exe"
        );
        assert_eq!(
            normalize_filename("/abs/path/file.mp4").unwrap(),
            "file.mp4"
        );
    }

    #[test]
    fn normalize_replaces_dangerous_characters() {
        let n = normalize_filename("a<b>c:d\"e|f?g*h.mp4").unwrap();
        assert_eq!(n, "a_b_c_d_e_f_g_h.mp4");
        assert!(!n.contains('<') && !n.contains('>') && !n.contains(':'));
    }

    #[test]
    fn normalize_strips_control_characters() {
        let n = normalize_filename("ab\u{0000}c\u{001f}d.mp4").unwrap();
        assert_eq!(n, "abcd.mp4");
    }

    #[test]
    fn normalize_rejects_empty_and_dot_names() {
        assert_eq!(normalize_filename(""), Err(FileNameError::Empty));
        assert_eq!(normalize_filename("   "), Err(FileNameError::Empty));
        assert_eq!(normalize_filename("/"), Err(FileNameError::Empty));
        assert_eq!(
            normalize_filename(".."),
            Err(FileNameError::NoUsableCharacters)
        );
        assert_eq!(
            normalize_filename("."),
            Err(FileNameError::NoUsableCharacters)
        );
    }

    #[test]
    fn normalize_strips_trailing_dots_and_spaces() {
        assert_eq!(normalize_filename("file.mp4.").unwrap(), "file.mp4");
        assert_eq!(normalize_filename("file.mp4   ").unwrap(), "file.mp4");
    }

    #[test]
    fn normalize_rejects_oversized() {
        let long = "a".repeat(MAX_FILENAME_CHARS + 1);
        assert_eq!(normalize_filename(&long), Err(FileNameError::TooLong));
    }

    #[test]
    fn normalize_never_produces_path_separators() {
        for raw in [
            "../../etc/passwd",
            "a/b/c",
            "a\\b\\c",
            "C:\\x\\y",
            "  ../..  ",
        ] {
            if let Ok(n) = normalize_filename(raw) {
                assert!(!n.contains('/'), "{raw} -> {n} 不应含斜杠");
                assert!(!n.contains('\\'), "{raw} -> {n} 不应含反斜杠");
                assert!(!n.contains(".."), "{raw} -> {n} 不应含 ..");
            }
        }
    }
}
