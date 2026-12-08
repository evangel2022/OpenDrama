//! 播放授权领域模型（T-05）。
//!
//! 设计要点：
//! 1. 授权**绑定到具体媒体资产**，不可跨资产复用；
//! 2. 授权有明确有效期，过期即失效；
//! 3. 授权在数据库中只存**哈希**，不存原始令牌；
//! 4. 令牌本身携带 `asset_id` 与过期时间，服务端校验签名与库内记录一致。

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// 播放授权令牌的有效期（秒）。
///
/// 短期有效是防止链接被长期外泄的核心手段。
pub const PLAYBACK_TOKEN_TTL_SECONDS: i64 = 3600;

/// 授权令牌允许的最短有效期（防止申请极短有效期造成竞态）。
pub const PLAYBACK_TOKEN_MIN_TTL_SECONDS: i64 = 60;

/// 授权令牌允许的最长有效期。
pub const PLAYBACK_TOKEN_MAX_TTL_SECONDS: i64 = 4 * 3600;

/// 播放授权记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaybackGrant {
    /// 授权 ID。
    pub id: Uuid,
    /// 绑定的媒体资产。
    pub media_asset_id: Uuid,
    /// 令牌哈希（十六进制）。**不存原始令牌。**
    pub token_hash: String,
    /// 过期时间。
    pub expires_at: DateTime<Utc>,
    /// 是否已被撤销。
    pub revoked: bool,
    /// 创建时间。
    pub created_at: DateTime<Utc>,
}

impl PlaybackGrant {
    /// 在给定时刻是否仍然有效。
    pub fn is_valid_at(&self, now: DateTime<Utc>) -> bool {
        !self.revoked && self.expires_at > now
    }
}

/// 播放授权校验失败原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum GrantError {
    /// 令牌格式错误。
    #[error("malformed playback token")]
    Malformed,
    /// 签名不匹配。
    #[error("invalid playback token signature")]
    BadSignature,
    /// 令牌已过期。
    #[error("playback token has expired")]
    Expired,
    /// 令牌对应的授权记录不存在。
    #[error("playback grant not found")]
    NotFound,
    /// 授权已被撤销。
    #[error("playback grant has been revoked")]
    Revoked,
    /// 令牌与请求的资源不匹配（跨媒体复用）。
    #[error("playback token does not match the requested media asset")]
    AssetMismatch,
    /// 请求的路径不在授权范围内。
    #[error("requested path is outside the granted media scope")]
    PathOutOfScope,
}

impl GrantError {
    /// 对应的 HTTP 状态码语义（401 = 未认证，403 = 已认证但无权限）。
    pub fn is_unauthenticated(&self) -> bool {
        matches!(self, Self::Malformed | Self::BadSignature | Self::NotFound)
    }
}

/// 校验媒体相对路径是否在授权范围内。
///
/// **关键安全规则：** 请求的 HLS 资源必须位于 `<asset_id>/` 前缀下，
/// 防止用 A 资产的令牌读取 B 资产的分片。
pub fn is_path_in_scope(asset_id: Uuid, relative_path: &str) -> bool {
    if relative_path.is_empty() {
        return false;
    }
    // 拒绝任何路径穿越
    if relative_path.contains("..")
        || relative_path.starts_with('/')
        || relative_path.contains('\\')
    {
        return false;
    }
    relative_path
        .strip_prefix(&asset_id.to_string())
        .map(|rest| rest.starts_with('/'))
        .unwrap_or(false)
}

/// 从 HLS 产物对象键中提取相对于 `<prefix>/<asset_id>/` 的路径。
pub fn relative_hls_path(prefix: &str, asset_id: Uuid, object_key: &str) -> Option<String> {
    let base = format!("{prefix}/{asset_id}/");
    object_key.strip_prefix(&base).map(|s| s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asset() -> Uuid {
        Uuid::parse_str("11111111-2222-3333-4444-555555555555").unwrap()
    }

    #[test]
    fn grant_validity_respects_time_and_revocation() {
        let now = Utc::now();
        let mut g = PlaybackGrant {
            id: Uuid::new_v4(),
            media_asset_id: asset(),
            token_hash: "a".repeat(64),
            expires_at: now + chrono::Duration::minutes(10),
            revoked: false,
            created_at: now,
        };
        assert!(g.is_valid_at(now));
        assert!(!g.is_valid_at(now + chrono::Duration::minutes(11)));
        g.revoked = true;
        assert!(!g.is_valid_at(now));
    }

    #[test]
    fn path_scope_accepts_own_asset() {
        let a = asset();
        assert!(is_path_in_scope(a, &format!("{a}/master.m3u8")));
        assert!(is_path_in_scope(a, &format!("{a}/index.m3u8")));
        assert!(is_path_in_scope(a, &format!("{a}/seg_00000.ts")));
    }

    #[test]
    fn path_scope_rejects_other_asset() {
        let a = asset();
        let other = Uuid::parse_str("99999999-8888-7777-6666-555555555555").unwrap();
        assert!(
            !is_path_in_scope(a, &format!("{other}/master.m3u8")),
            "跨资产路径必须被拒绝"
        );
    }

    #[test]
    fn path_scope_rejects_prefix_confusion() {
        let a = asset();
        // 以 asset_id 开头但其实是另一个目录
        assert!(!is_path_in_scope(a, &format!("{a}-evil/master.m3u8")));
        // 没有分隔符
        assert!(!is_path_in_scope(a, &format!("{a}master.m3u8")));
    }

    #[test]
    fn path_scope_rejects_traversal_and_absolute() {
        let a = asset();
        assert!(!is_path_in_scope(a, "../etc/passwd"));
        assert!(!is_path_in_scope(a, "/etc/passwd"));
        assert!(!is_path_in_scope(a, "a\\b"));
        assert!(!is_path_in_scope(a, ""));
        assert!(!is_path_in_scope(a, &format!("{a}/../other/x")));
    }

    #[test]
    fn relative_path_extraction() {
        let a = asset();
        let key = format!("hls/{a}/master.m3u8");
        assert_eq!(
            relative_hls_path("hls", a, &key),
            Some("master.m3u8".to_string())
        );
        // 前缀不匹配
        assert_eq!(relative_hls_path("hls", a, "media/2026/12/x"), None);
        // 资产不匹配
        let other = Uuid::new_v4();
        assert_eq!(relative_hls_path("hls", other, &key), None);
    }

    #[test]
    fn error_classification() {
        assert!(GrantError::Malformed.is_unauthenticated());
        assert!(GrantError::BadSignature.is_unauthenticated());
        assert!(!GrantError::Expired.is_unauthenticated());
        assert!(!GrantError::AssetMismatch.is_unauthenticated());
    }

    #[test]
    fn ttl_constants_are_sane() {
        // 用运行时变量避免被 clippy 判定为常量断言
        let min = PLAYBACK_TOKEN_MIN_TTL_SECONDS;
        let def = PLAYBACK_TOKEN_TTL_SECONDS;
        let max = PLAYBACK_TOKEN_MAX_TTL_SECONDS;
        assert!(min < def);
        assert!(def < max);
        assert!(min > 0);
    }
}
