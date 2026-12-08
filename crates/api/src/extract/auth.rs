//! 认证提取器（T-06）。
//!
//! **默认拒绝原则：** 受保护路由必须通过 [`RequireAuth`] 提取器；
//! 缺少凭据、凭据无效、主体禁用、或服务端未启用认证（缺少配置），
//! **一律拒绝**，绝不静默放行。

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::StatusCode;
use opendrama_domain::{Principal, PrincipalId};

use crate::routes::auth::{AuthHeader, AuthState};
use crate::state::AppState;

/// 已认证主体提取器。
///
/// 用法：`async fn upload(RequireAuth(principal): RequireAuth, ...)`。
pub struct RequireAuth(pub Principal);

impl FromRequestParts<AppState> for RequireAuth {
    type Rejection = (StatusCode, axum::Json<serde_json::Value>);

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let rejected = |status: StatusCode, code: &'static str, msg: &'static str| {
            (
                status,
                axum::Json(serde_json::json!({
                    "error": { "code": code, "message": msg }
                })),
            )
        };

        // 1. 服务端未启用认证 → 默认拒绝（不静默开放）
        if !state.auth_enabled() {
            return Err(rejected(
                StatusCode::SERVICE_UNAVAILABLE,
                "auth_not_configured",
                "authentication is not configured; protected operations are disabled",
            ));
        }

        // 2. 解析 Authorization: Bearer <token>
        let header = parts
            .headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok());

        let token = match AuthHeader::parse(header) {
            Ok(t) => t,
            Err(_) => {
                return Err(rejected(
                    StatusCode::UNAUTHORIZED,
                    "unauthorized",
                    "authentication required",
                ))
            }
        };

        // 3. 校验令牌形态
        if !opendrama_domain::auth::token::looks_valid(&token) {
            return Err(rejected(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "authentication required",
            ));
        }

        // 4. 查库比对哈希（只存哈希，不存明文）
        let hash = opendrama_domain::auth::hash_token(&token);
        let principal = crate::db::principal::principal_for_token_hash(state.pool(), &hash)
            .await
            .map_err(|e| {
                tracing::error!(error = %e, "auth lookup failed");
                rejected(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal_error",
                    "internal error",
                )
            })?;

        let Some(principal) = principal else {
            return Err(rejected(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "authentication required",
            ));
        };

        // 5. 主体必须可用
        if !principal.is_active() {
            return Err(rejected(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "authentication required",
            ));
        }

        Ok(RequireAuth(principal))
    }
}

/// 判定主体是否有权访问某资产。
///
/// 规则：
/// - 资产有归属 → 必须完全匹配；
/// - 资产无归属（T-03 历史数据）→ 视为**无主**，任何认证主体都**不得**访问。
pub fn owns_asset(principal: PrincipalId, owner: Option<uuid::Uuid>) -> bool {
    match owner {
        Some(o) => o == principal.as_uuid(),
        None => false,
    }
}

/// 供测试与内部使用：抛出统一的未授权错误。
pub fn unauthorized() -> (StatusCode, axum::Json<serde_json::Value>) {
    (
        StatusCode::UNAUTHORIZED,
        axum::Json(serde_json::json!({
            "error": { "code": "unauthorized", "message": "authentication required" }
        })),
    )
}

/// 让 `AuthState` 可被引用（避免未使用告警）。
#[allow(dead_code)]
fn _assert_types(_a: AuthState) {}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn owner_must_match_exactly() {
        let p = PrincipalId(Uuid::new_v4());
        let other = Uuid::new_v4();
        assert!(owns_asset(p, Some(p.as_uuid())));
        assert!(!owns_asset(p, Some(other)));
    }

    #[test]
    fn unowned_asset_is_not_accessible() {
        let p = PrincipalId::new();
        assert!(!owns_asset(p, None), "无归属的资产不得被任意主体访问");
    }
}
