//! 认证辅助类型（T-06）。

/// 认证相关状态占位（实际判定在 `crate::extract::auth`）。
///
/// 保留在 routes 模块下是为了让路由与提取器共享同一组帮助函数。
#[derive(Debug, Clone, Copy)]
pub struct AuthState;

/// `Authorization` 头解析错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AuthHeaderError {
    /// 缺少 `Authorization` 头。
    #[error("missing authorization header")]
    Missing,
    /// scheme 不是 `Bearer`。
    #[error("unsupported authorization scheme")]
    BadScheme,
    /// 令牌为空。
    #[error("empty bearer token")]
    EmptyToken,
}

/// `Authorization` 头解析。
pub struct AuthHeader;

impl AuthHeader {
    /// 解析 `Bearer <token>`。
    ///
    /// 严格要求 scheme 为 `Bearer`（大小写不敏感），且令牌非空。
    pub fn parse(header: Option<&str>) -> Result<String, AuthHeaderError> {
        let h = header.ok_or(AuthHeaderError::Missing)?;
        let (scheme, token) = h.split_once(' ').ok_or(AuthHeaderError::BadScheme)?;
        if !scheme.eq_ignore_ascii_case("bearer") {
            return Err(AuthHeaderError::BadScheme);
        }
        let token = token.trim();
        if token.is_empty() {
            return Err(AuthHeaderError::EmptyToken);
        }
        Ok(token.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_bearer() {
        assert_eq!(
            AuthHeader::parse(Some("Bearer abc123")),
            Ok("abc123".to_string())
        );
        assert_eq!(
            AuthHeader::parse(Some("bearer abc123")),
            Ok("abc123".to_string())
        );
    }

    #[test]
    fn rejects_malformed() {
        assert_eq!(AuthHeader::parse(None), Err(AuthHeaderError::Missing));
        assert_eq!(
            AuthHeader::parse(Some("abc123")),
            Err(AuthHeaderError::BadScheme)
        );
        assert_eq!(
            AuthHeader::parse(Some("Basic abc")),
            Err(AuthHeaderError::BadScheme)
        );
        assert_eq!(
            AuthHeader::parse(Some("Bearer ")),
            Err(AuthHeaderError::EmptyToken)
        );
        assert_eq!(
            AuthHeader::parse(Some("Bearer")),
            Err(AuthHeaderError::BadScheme)
        );
    }
}
