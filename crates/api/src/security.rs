//! 安全响应头与日志脱敏（OD-COMMUNITY-002）。
//!
//! 解决两个独立的凭证泄漏面：
//!
//! 1. **浏览器 Referer 泄漏**：播放令牌嵌在交付 URI 的路径中
//!    （`/api/v1/playback/odp_xxx/<asset>/seg_00000.ts`）。当页面从该地址
//!    加载资源、或用户从播放页跳转到第三方站点时，浏览器可能把完整 URL
//!    放进 `Referer` 头，把令牌带出站点。
//! 2. **应用日志泄漏**：`tower_http::trace::TraceLayer` 的默认 span 记录
//!    完整 `uri`。若把日志级别调到 `tower_http=debug`，令牌会进入日志；
//!    错误日志同样可能记录路径。
//!
//! 本模块提供：
//!
//! - [`security_headers`]：对**所有**响应（含错误、404、302）统一追加
//!   `Referrer-Policy: no-referrer` 等安全头；
//! - [`redact_uri`]：把播放令牌替换为固定占位符，保留其余路径的诊断价值。
//!
//! 设计原则：**不依赖调用方自觉**。中间件挂在最外层，
//! 保证没有任何路由能绕过。

use axum::http::{HeaderValue, Request, Response};
use axum::middleware::Next;

/// 播放交付端点前缀（与 `routes::playback::PLAYBACK_PREFIX` 保持一致）。
pub const PLAYBACK_PREFIX: &str = "/api/v1/playback";

/// 脱敏后令牌的占位符。
///
/// 固定字面量，不含原始令牌任何片段，因此不可能通过占位符反推凭证。
pub const REDACTED: &str = "<redacted>";

/// 把 URI 中的播放令牌替换为 [`REDACTED`]。
///
/// 输入可以是完整 URI（含 query）或仅路径。行为：
///
/// - `/api/v1/playback/odp_abc/<asset>/seg_0.ts`
///   → `/api/v1/playback/<redacted>/<asset>/seg_0.ts`
/// - `/api/v1/playback/odp_abc/<asset>/master.m3u8?x=1`
///   → `/api/v1/playback/<redacted>/<asset>/master.m3u8?x=1`
/// - 非播放路径原样返回（例如 `/api/v1/uploads`）。
///
/// 只有**紧跟** [`PLAYBACK_PREFIX`] 的那一段被替换，
/// 因此资产 ID 与文件名仍保留，日志依然能看出"谁在拉哪个分片"。
pub fn redact_uri(uri: &str) -> String {
    // 拆出 query/fragment，避免影响尾段处理。
    let (path, suffix) = match uri
        .find('?')
        .or_else(|| uri.find('#'))
        .map(|i| uri.split_at(i))
    {
        Some((p, s)) => (p, s),
        None => (uri, ""),
    };

    let Some(rest) = path.strip_prefix(PLAYBACK_PREFIX) else {
        return uri.to_string();
    };
    // 必须以 '/' 分隔才是真正的子路径
    let Some(rest) = rest.strip_prefix('/') else {
        return uri.to_string();
    };
    // 取出令牌段（第一段）
    let Some((_token, tail)) = rest.split_once('/') else {
        // 只有令牌没有后续路径：整体脱敏
        return format!("{PLAYBACK_PREFIX}/{REDACTED}{suffix}");
    };

    format!("{PLAYBACK_PREFIX}/{REDACTED}/{tail}{suffix}")
}

/// 全局安全响应头中间件。
///
/// 对**每一个**响应追加：
///
/// | 头 | 值 | 作用 |
/// |---|---|---|
/// | `Referrer-Policy` | `no-referrer` | 阻止令牌经由 Referer 外泄 |
/// | `X-Content-Type-Options` | `nosniff` | 已由交付层设置，这里兜底覆盖所有响应 |
///
/// 采用 `append` 语义之外的显式 `insert`，避免重复头；
/// 但不会移除任何**其他**已有安全头（如交付层设置的 `Cache-Control`、
/// `Accept-Ranges`、`Content-Range`）。
pub async fn security_headers(
    req: Request<axum::body::Body>,
    next: Next,
) -> Response<axum::body::Body> {
    let mut res = next.run(req).await;

    let headers = res.headers_mut();

    // 关键：所有响应都带 no-referrer，包括错误响应与 3xx 重定向。
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    // 兜底 nosniff（交付层也会设置，重复 insert 是幂等的）。
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );

    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_token_in_segment_path() {
        let got = redact_uri("/api/v1/playback/odp_deadbeef/aaa-bbb/seg_00000.ts");
        assert_eq!(got, "/api/v1/playback/<redacted>/aaa-bbb/seg_00000.ts");
    }

    #[test]
    fn redacts_token_in_playlist_path() {
        let got = redact_uri("/api/v1/playback/odp_deadbeef/asset-1/master.m3u8");
        assert_eq!(got, "/api/v1/playback/<redacted>/asset-1/master.m3u8");
    }

    #[test]
    fn keeps_query_string() {
        let got = redact_uri("/api/v1/playback/odp_tok/a/index.m3u8?x=1");
        assert_eq!(got, "/api/v1/playback/<redacted>/a/index.m3u8?x=1");
    }

    #[test]
    fn leaves_non_playback_paths_untouched() {
        for p in [
            "/healthz",
            "/api/v1/uploads",
            "/api/v1/media/abc/playback-grant",
            "/api/v1/categories",
        ] {
            assert_eq!(redact_uri(p), p, "{p} 不应被脱敏");
        }
    }

    #[test]
    fn does_not_mistake_lookalike_prefix() {
        // `/api/v1/playbackX/...` 不是播放端点
        let p = "/api/v1/playbackX/odp_abc/x";
        assert_eq!(redact_uri(p), p);
    }

    #[test]
    fn token_only_path_is_redacted() {
        let got = redact_uri("/api/v1/playback/odp_tok");
        assert_eq!(got, "/api/v1/playback/<redacted>");
    }

    #[test]
    fn redaction_is_idempotent() {
        let once = redact_uri("/api/v1/playback/odp_tok/a/seg.ts");
        let twice = redact_uri(&once);
        assert_eq!(once, twice);
    }

    #[test]
    fn redacted_output_contains_no_token_fragment() {
        let token = "odp_0123456789abcdef0123456789abcdef";
        let got = redact_uri(&format!("/api/v1/playback/{token}/asset/seg_0.ts"));
        assert!(!got.contains(token));
        assert!(!got.contains("0123456789abcdef"));
    }
}
