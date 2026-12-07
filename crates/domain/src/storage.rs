//! 存储抽象。
//!
//! 本模块只定义**能力契约**与**安全的对象键规则**，不依赖任何具体存储实现。
//! API 层与业务逻辑只能通过 [`ObjectStore`] 操作对象，不得直接触碰文件系统或 S3 SDK。
//!
//! 安全约束（全部在类型层面或构造函数中强制）：
//! 1. 对象键只能由服务端生成（[`ObjectKey::generate`]）；
//! 2. 外部传入的对象键必须通过 [`ObjectKey::parse`] 严格校验；
//! 3. 原始文件名与对象键完全分离。

use std::fmt;
use std::time::SystemTime;

use uuid::Uuid;

/// 对象键的长度上限，防止异常超长键。
const MAX_KEY_LEN: usize = 256;
/// 对象键分段的最大数量。
const MAX_KEY_SEGMENTS: usize = 4;

/// 对象键的构造或校验错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ObjectKeyError {
    /// 键为空。
    #[error("object key must not be empty")]
    Empty,
    /// 键过长。
    #[error("object key must not exceed {MAX_KEY_LEN} characters")]
    TooLong,
    /// 包含非法字符。
    #[error("object key contains an illegal character")]
    IllegalCharacter,
    /// 包含空分段（连续斜杠）。
    #[error("object key contains an empty segment")]
    EmptySegment,
    /// 分段数量过多。
    #[error("object key has too many segments")]
    TooManySegments,
    /// 使用相对路径成分（`.` 或 `..`）。
    #[error("object key must not contain '.' or '..' segments")]
    PathTraversal,
    /// 绝对路径形式。
    #[error("object key must be relative")]
    Absolute,
}

/// 存储中唯一对象的键。
///
/// 所有权在类型层面保证：字段私有，只能通过
/// [`ObjectKey::generate`]（服务端生成）或 [`ObjectKey::parse`]（严格校验）构造。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ObjectKey(String);

impl ObjectKey {
    /// 由服务端生成一个新的对象键。
    ///
    /// 规则：`<prefix>/<yyyy>/<mm>/<uuid>`，例如 `media/2026/12/5f2c...`。
    /// 前缀与日期仅用于分桶（避免单目录文件过多），随机部分保证不可猜测。
    pub fn generate(prefix: &str, now: SystemTime) -> Self {
        let (year, month) = year_month_utc(now);
        let id = Uuid::new_v4().simple().to_string();
        Self(format!(
            "{}/{}/{:02}/{}",
            sanitize_prefix(prefix),
            year,
            month,
            id
        ))
    }

    /// 严格校验并构造对象键（用于读取外部输入的场景，例如从数据库回读）。
    pub fn parse(raw: &str) -> Result<Self, ObjectKeyError> {
        validate(raw)?;
        Ok(Self(raw.to_string()))
    }

    /// 以 `/` 分隔的分段。
    pub fn segments(&self) -> impl Iterator<Item = &str> {
        self.0.split('/').filter(|s| !s.is_empty())
    }

    /// 完整键。
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// 推断对象记录的存储后端。
    pub fn backend_hint(&self) -> StorageBackend {
        StorageBackend::Local
    }
}

impl fmt::Display for ObjectKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for ObjectKey {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// 校验对象键格式。
pub fn validate(raw: &str) -> Result<(), ObjectKeyError> {
    if raw.is_empty() {
        return Err(ObjectKeyError::Empty);
    }
    if raw.len() > MAX_KEY_LEN {
        return Err(ObjectKeyError::TooLong);
    }
    if raw.starts_with('/') || raw.starts_with('\\') {
        return Err(ObjectKeyError::Absolute);
    }
    // 反斜杠一律拒绝：避免在 Windows 上被解释为分隔符而绕过校验。
    if raw.contains('\\') {
        return Err(ObjectKeyError::IllegalCharacter);
    }
    // 控制字符与 URL/文件名敏感字符一律拒绝。
    if raw
        .chars()
        .any(|c| c.is_control() || matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|'))
    {
        return Err(ObjectKeyError::IllegalCharacter);
    }

    let segments: Vec<&str> = raw.split('/').collect();
    if segments.len() > MAX_KEY_SEGMENTS {
        return Err(ObjectKeyError::TooManySegments);
    }
    for seg in &segments {
        if seg.is_empty() {
            return Err(ObjectKeyError::EmptySegment);
        }
        if *seg == "." || *seg == ".." {
            return Err(ObjectKeyError::PathTraversal);
        }
        if seg.contains('\0') {
            return Err(ObjectKeyError::IllegalCharacter);
        }
    }
    Ok(())
}

/// 前缀只允许安全字符；非法前缀会被清洗为 `media`。
fn sanitize_prefix(prefix: &str) -> String {
    let cleaned: String = prefix
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(32)
        .collect();
    if cleaned.is_empty() {
        "media".to_string()
    } else {
        cleaned
    }
}

/// 从 `SystemTime` 推导 UTC 年月。
fn year_month_utc(time: SystemTime) -> (i64, u32) {
    let secs = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // 基于 UNIX 秒数的简化日期换算，仅用于分桶，不追求历法完整性。
    let days = secs / 86_400;
    let (year, month, _day) = civil_from_days(days as i64);
    (year, month)
}

/// 由自 1970-01-01 起的天数换算 (year, month, day)。
///
/// 参考 Howard Hinnant 的 `civil_from_days` 算法。
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// 对象存储的后端标识。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StorageBackend {
    /// 本地文件系统。
    Local,
    /// S3 兼容对象存储。
    S3,
}

impl StorageBackend {
    /// 数据库与配置中使用的字符串标识。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::S3 => "s3",
        }
    }

    /// 从字符串解析。
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "local" => Some(Self::Local),
            "s3" => Some(Self::S3),
            _ => None,
        }
    }
}

impl fmt::Display for StorageBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 对象元数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectMetadata {
    /// 对象键。
    pub key: ObjectKey,
    /// 字节数。
    pub size: u64,
    /// MIME 类型（服务端判定后写入）。
    pub content_type: String,
}

/// 存储层错误。
///
/// **不包含**宿主机绝对路径，避免通过错误信息泄漏内部目录结构。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StorageError {
    /// 对象不存在。
    #[error("object not found")]
    NotFound,
    /// 对象已存在，且调用方要求不覆盖。
    #[error("object already exists")]
    AlreadyExists,
    /// 对象键不合法。
    #[error("invalid object key: {0}")]
    InvalidKey(#[from] ObjectKeyError),
    /// 写入的内容与声明的长度/摘要不一致。
    #[error("object content did not match the declared size or checksum")]
    ContentMismatch,
    /// 存储根目录配置不可用。
    #[error("storage is not configured correctly")]
    Misconfigured,
    /// 后端 I/O 失败（细节已脱敏）。
    #[error("storage backend error: {0}")]
    Backend(String),
}

/// 需要由具体后端实现的统一对象存储能力。
///
/// 只覆盖当前上传场景真正需要的能力，避免过度抽象。
pub trait ObjectStore: Send + Sync {
    /// 后端标识。
    fn backend(&self) -> StorageBackend;

    /// 判断对象是否存在。
    fn exists<'a>(
        &'a self,
        key: &'a ObjectKey,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool, StorageError>> + Send + 'a>>;

    /// 读取对象元数据。
    fn metadata<'a>(
        &'a self,
        key: &'a ObjectKey,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<ObjectMetadata, StorageError>> + Send + 'a>,
    >;

    /// 删除对象。
    fn delete<'a>(
        &'a self,
        key: &'a ObjectKey,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), StorageError>> + Send + 'a>>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn fixed_time() -> SystemTime {
        // 2026-12-06T00:00:00Z 附近
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_796_524_800)
    }

    #[test]
    fn generate_produces_prefixed_unique_keys() {
        let a = ObjectKey::generate("media", fixed_time());
        let b = ObjectKey::generate("media", fixed_time());
        assert!(a.as_str().starts_with("media/"));
        assert_ne!(a, b, "每次生成的对象键必须唯一");
        assert_eq!(a.segments().count(), 4);
    }

    #[test]
    fn generated_key_passes_validation() {
        let key = ObjectKey::generate("media", fixed_time());
        assert!(ObjectKey::parse(key.as_str()).is_ok());
    }

    #[test]
    fn generate_sanitizes_hostile_prefix() {
        let key = ObjectKey::generate("../../etc", fixed_time());
        assert!(ObjectKey::parse(key.as_str()).is_ok());
        assert!(!key.as_str().contains(".."));
    }

    #[test]
    fn generate_uses_default_prefix_when_empty() {
        let key = ObjectKey::generate("", fixed_time());
        assert!(key.as_str().starts_with("media/"));
    }

    #[test]
    fn rejects_path_traversal() {
        // 分段数在限制内，命中路径穿越规则
        assert_eq!(
            ObjectKey::parse("media/.."),
            Err(ObjectKeyError::PathTraversal)
        );
        assert_eq!(
            ObjectKey::parse("media/../secret"),
            Err(ObjectKeyError::PathTraversal)
        );
        // 分段数超限，优先报告 TooManySegments；无论命中哪条规则都必须被拒绝
        assert!(ObjectKey::parse("media/../../etc/passwd").is_err());
        assert!(ObjectKey::parse("../../../etc/shadow").is_err());
    }

    #[test]
    fn rejects_absolute_and_backslash_keys() {
        assert_eq!(
            ObjectKey::parse("/etc/passwd"),
            Err(ObjectKeyError::Absolute)
        );
        assert_eq!(
            ObjectKey::parse("media\\..\\etc"),
            Err(ObjectKeyError::IllegalCharacter)
        );
        assert_eq!(
            ObjectKey::parse("C:windows"),
            Err(ObjectKeyError::IllegalCharacter)
        );
    }

    #[test]
    fn rejects_empty_and_oversized() {
        assert_eq!(ObjectKey::parse(""), Err(ObjectKeyError::Empty));
        let long = "a".repeat(MAX_KEY_LEN + 1);
        assert_eq!(ObjectKey::parse(&long), Err(ObjectKeyError::TooLong));
    }

    #[test]
    fn rejects_empty_segments_and_dot_segments() {
        assert_eq!(ObjectKey::parse("a//b"), Err(ObjectKeyError::EmptySegment));
        assert_eq!(
            ObjectKey::parse("a/./b"),
            Err(ObjectKeyError::PathTraversal)
        );
        assert_eq!(ObjectKey::parse("./a"), Err(ObjectKeyError::PathTraversal));
        assert_eq!(ObjectKey::parse(".."), Err(ObjectKeyError::PathTraversal));
    }

    #[test]
    fn rejects_too_many_segments() {
        assert_eq!(
            ObjectKey::parse("a/b/c/d/e"),
            Err(ObjectKeyError::TooManySegments)
        );
    }

    #[test]
    fn accepts_normal_keys() {
        for k in ["media/2026/12/abc", "media/abc", "a"] {
            assert!(ObjectKey::parse(k).is_ok(), "{k} 应合法");
        }
    }

    #[test]
    fn storage_backend_roundtrips() {
        for b in [StorageBackend::Local, StorageBackend::S3] {
            assert_eq!(StorageBackend::parse(b.as_str()), Some(b));
        }
        assert_eq!(StorageBackend::parse("gcs"), None);
    }

    #[test]
    fn civil_date_math_is_correct() {
        // 1970-01-01
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        // 2026-12-06 => 从 1970-01-01 起 20_793 天
        assert_eq!(civil_from_days(20_793), (2026, 12, 6));
    }

    #[test]
    fn generated_key_contains_correct_year_month() {
        let key = ObjectKey::generate("media", fixed_time());
        let segs: Vec<&str> = key.segments().collect();
        assert_eq!(segs[1], "2026");
        assert_eq!(segs[2], "12");
    }
}
