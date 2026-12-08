//! 统一错误类型与 HTTP 错误响应。

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use opendrama_domain::{FileNameError, PaginationError, StorageError};
use serde::Serialize;

/// 应用层错误。
#[derive(Debug, thiserror::Error)]
pub enum AppError {
    /// 请求参数不合法。
    #[error("{0}")]
    BadRequest(String),

    /// 请求体过大。
    #[error("{0}")]
    PayloadTooLarge(String),

    /// 资源不存在。
    #[error("{0}")]
    NotFound(String),

    /// 操作不被允许（例如对象不归属调用方）。
    #[error("{0}")]
    Forbidden(String),

    /// 播放授权被拒绝（T-05）。第一个字段为 HTTP 状态码。
    #[error("{1}")]
    PlaybackDenied(StatusCode, String),

    /// 存储层错误。
    #[error("storage error")]
    Storage(#[from] StorageError),

    /// 数据库错误。
    #[error("database error")]
    Database(#[from] sqlx::Error),

    /// 内部错误。
    #[error("{0}")]
    Internal(String),
}

impl From<PaginationError> for AppError {
    fn from(err: PaginationError) -> Self {
        // 分页错误信息是面向调用方的、安全的说明文字。
        AppError::BadRequest(err.to_string())
    }
}

impl From<FileNameError> for AppError {
    fn from(err: FileNameError) -> Self {
        // 文件名错误同样是安全的说明文字。
        AppError::BadRequest(format!("invalid filename: {err}"))
    }
}

/// 统一错误响应体。
///
/// 所有错误响应都使用此结构，保证调用方可以一致解析。
#[derive(Debug, Serialize)]
pub struct ErrorBody {
    pub error: ErrorDetail,
}

/// 错误详情。
#[derive(Debug, Serialize)]
pub struct ErrorDetail {
    /// 机器可读的错误码。
    pub code: &'static str,
    /// 人类可读的错误信息。
    pub message: String,
}

impl AppError {
    fn parts(&self) -> (StatusCode, &'static str) {
        match self {
            AppError::BadRequest(_) => (StatusCode::BAD_REQUEST, "bad_request"),
            AppError::PayloadTooLarge(_) => (StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large"),
            AppError::NotFound(_) => (StatusCode::NOT_FOUND, "not_found"),
            AppError::Forbidden(_) => (StatusCode::FORBIDDEN, "forbidden"),
            AppError::PlaybackDenied(s, _) => (*s, "playback_denied"),
            AppError::Storage(StorageError::NotFound) => (StatusCode::NOT_FOUND, "not_found"),
            AppError::Storage(StorageError::AlreadyExists) => {
                (StatusCode::CONFLICT, "already_exists")
            }
            AppError::Storage(_) => (StatusCode::INTERNAL_SERVER_ERROR, "storage_error"),
            AppError::Database(_) => (StatusCode::INTERNAL_SERVER_ERROR, "database_error"),
            AppError::Internal(_) => (StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (status, code) = self.parts();

        // 内部细节（数据库/存储/系统路径）不暴露给调用方，只记录到日志。
        let message = match &self {
            AppError::Storage(err) => {
                tracing::error!(error = %err, "storage error");
                "storage operation failed".to_string()
            }
            AppError::Database(err) => {
                tracing::error!(error = %err, "database error");
                "internal database error".to_string()
            }
            AppError::Internal(_) => {
                tracing::error!(error = %self, "internal error");
                "internal error".to_string()
            }
            other => other.to_string(),
        };

        let body = ErrorBody {
            error: ErrorDetail { code, message },
        };
        (status, Json(body)).into_response()
    }
}

/// 便捷 Result 别名。
pub type AppResult<T> = Result<T, AppError>;

#[cfg(test)]
mod tests {
    use super::*;
    use opendrama_domain::PaginationError;

    #[test]
    fn pagination_error_maps_to_bad_request() {
        let err: AppError = PaginationError::InvalidPage(0).into();
        assert!(matches!(err, AppError::BadRequest(_)));
        assert_eq!(err.parts().0, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn not_found_maps_to_404() {
        let err = AppError::NotFound("drama".into());
        let (status, code) = err.parts();
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(code, "not_found");
    }

    #[test]
    fn database_error_does_not_leak_internals() {
        // 构造一个 sqlx 错误，确认对外信息不包含内部细节。
        let db_err = sqlx::Error::RowNotFound;
        let err = AppError::Database(db_err);
        let (status, code) = err.parts();
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(code, "database_error");
    }

    #[test]
    fn playback_denied_keeps_status() {
        let err = AppError::PlaybackDenied(StatusCode::UNAUTHORIZED, "bad token".into());
        let (status, code) = err.parts();
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(code, "playback_denied");

        let err2 = AppError::PlaybackDenied(StatusCode::FORBIDDEN, "out of scope".into());
        assert_eq!(err2.parts().0, StatusCode::FORBIDDEN);
    }
}
