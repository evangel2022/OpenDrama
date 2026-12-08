//! 上传认证领域模型（T-06）。
//!
//! **最小兼容设计说明：**
//! 项目此前**没有**任何用户/身份模型。本模块引入最小的「主体」（principal）概念：
//! - 每个用户有一个不可猜测的 UUID `principal_id`；
//! - 通过 API 令牌认证（令牌只存哈希）；
//! - 媒体资产记录 `owner_principal_id`，实现归属隔离。
//!
//! 这是**最小可用**设计，不引入外部身份服务或完整用户管理平台。

use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// API 令牌的最小长度（字符）。
pub const MIN_API_TOKEN_LENGTH: usize = 32;

/// 主体（用户）身份 ID。
///
/// 用 `Uuid` 而非可猜测的整数 ID，避免枚举攻击。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PrincipalId(pub Uuid);

impl PrincipalId {
    /// 新建随机主体 ID。
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }

    /// 解析字符串。
    pub fn parse(s: &str) -> Option<Self> {
        Uuid::parse_str(s).ok().map(Self)
    }

    /// 取内部 UUID。
    pub fn as_uuid(&self) -> Uuid {
        self.0
    }
}

impl Default for PrincipalId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for PrincipalId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// 已认证的主体。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    /// 主体 ID。
    pub id: PrincipalId,
    /// 显示名称（仅用于排查，不用于授权判断）。
    pub name: String,
    /// 是否禁用。
    pub disabled: bool,
    /// 创建时间。
    pub created_at: DateTime<Utc>,
}

impl Principal {
    /// 是否可用于认证。
    pub fn is_active(&self) -> bool {
        !self.disabled
    }
}

/// 认证失败原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AuthError {
    /// 缺少凭据。
    #[error("missing credentials")]
    MissingCredentials,
    /// 凭据格式错误。
    #[error("malformed credentials")]
    Malformed,
    /// 令牌无效（不存在或哈希不匹配）。
    #[error("invalid credentials")]
    Invalid,
    /// 主体已禁用。
    #[error("principal is disabled")]
    Disabled,
}

impl AuthError {
    /// 对外的统一消息——**不区分**"不存在"与"哈希不符"，避免信息泄漏。
    pub fn public_message(&self) -> &'static str {
        "authentication required"
    }
}

/// 令牌校验工具。
pub mod token {
    /// 校验令牌形态是否合理（长度、字符集）。
    ///
    /// 只做形态校验；真正的有效性由数据库哈希比对决定。
    pub fn looks_valid(token: &str) -> bool {
        let len = token.chars().count();
        if !(super::MIN_API_TOKEN_LENGTH..=512).contains(&len) {
            return false;
        }
        // 拒绝控制字符与空白，避免头部注入
        token.chars().all(|c| !c.is_control() && !c.is_whitespace())
    }
}

/// 计算令牌的 SHA-256 十六进制摘要。
///
/// **生产环境建议使用带盐的慢哈希（如 Argon2）**；此处沿用项目已有的
/// `sha2` 依赖以保证最小依赖，令牌本身要求高熵（≥32 字符）。
pub fn hash_token(token: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(token.as_bytes());
    let d = h.finalize();
    let mut out = String::with_capacity(64);
    for b in d.iter() {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn principal_id_roundtrip() {
        let p = PrincipalId::new();
        assert_eq!(PrincipalId::parse(&p.to_string()), Some(p));
        assert_eq!(PrincipalId::parse("not-a-uuid"), None);
    }

    #[test]
    fn principal_ids_are_unique() {
        let a = PrincipalId::new();
        let b = PrincipalId::new();
        assert_ne!(a, b);
    }

    #[test]
    fn token_shape_validation() {
        assert!(!token::looks_valid("short"));
        assert!(!token::looks_valid(""));
        assert!(token::looks_valid(&"a".repeat(32)));
        assert!(token::looks_valid(&"a".repeat(64)));
        // 含空白/控制字符拒绝
        assert!(!token::looks_valid(&("a".repeat(31) + " ")));
        assert!(!token::looks_valid(&("a".repeat(31) + "\n")));
        // 过长拒绝
        assert!(!token::looks_valid(&"a".repeat(513)));
    }

    #[test]
    fn hash_is_stable_and_distinct() {
        let h1 = hash_token("abcdefghijklmnopqrstuvwxyz012345");
        let h2 = hash_token("abcdefghijklmnopqrstuvwxyz012345");
        let h3 = hash_token("abcdefghijklmnopqrstuvwxyz012346");
        assert_eq!(h1, h2, "相同令牌哈希必须稳定");
        assert_ne!(h1, h3, "不同令牌哈希必须不同");
        assert_eq!(h1.len(), 64);
        assert!(h1.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn principal_active_state() {
        let mut p = Principal {
            id: PrincipalId::new(),
            name: "test".into(),
            disabled: false,
            created_at: Utc::now(),
        };
        assert!(p.is_active());
        p.disabled = true;
        assert!(!p.is_active());
    }

    #[test]
    fn auth_errors_share_public_message() {
        // 不泄漏"令牌存在但主体禁用"这类细节
        assert_eq!(
            AuthError::Invalid.public_message(),
            AuthError::Disabled.public_message()
        );
    }
}
