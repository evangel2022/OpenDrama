//! 播放授权路由（T-05）。
//!
//! ## 授权闭环
//!
//! 1. 客户端用**已认证身份**请求 `POST /api/v1/media/{id}/playback-grant`；
//! 2. 服务端校验归属，签发**短期、绑定该资产**的播放令牌；
//! 3. 客户端携带令牌请求 `GET /api/v1/playback/{token}/master.m3u8` 等资源；
//! 4. 服务端校验签名 + 库内记录 + 过期 + 资产匹配 + 路径范围；
//! 5. 返回 **重定向/直链** 到对象存储的预签名地址，**API 不代理视频字节**。

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use opendrama_domain::{auth::token as token_shape, hash_token};
use opendrama_domain::{
    is_path_in_scope, ArtifactKind, ArtifactOrigin, GrantError, PlaybackGrant, PrincipalId,
    StorageError, PLAYBACK_TOKEN_MAX_TTL_SECONDS, PLAYBACK_TOKEN_MIN_TTL_SECONDS,
    PLAYBACK_TOKEN_TTL_SECONDS,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::db::{artifact, playback};
use crate::error::{AppError, AppResult};
use crate::extract::auth::{owns_asset, RequireAuth};
use crate::state::AppState;

/// 令牌前缀，便于识别与排查。
const TOKEN_PREFIX: &str = "odp_";

/// 签发请求。
#[derive(Debug, Deserialize)]
pub struct IssueRequest {
    /// 期望有效期（秒）。省略使用默认值。
    pub ttl_seconds: Option<i64>,
}

/// 签发响应。
#[derive(Debug, Serialize)]
pub struct IssueResponse {
    /// 播放令牌。
    pub token: String,
    /// 过期时间。
    pub expires_at: chrono::DateTime<Utc>,
    /// 有效秒数。
    pub ttl_seconds: i64,
    /// 播放入口路径（相对）。
    pub master_playlist_path: String,
}

/// 播放路由。
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v1/media/{id}/playback-grant", post(issue_grant))
        // 媒体交付：GET 取内容，HEAD 仅取响应头（播放器探测时会用）。
        .route(
            "/api/v1/playback/{token}/{*path}",
            get(serve_hls).head(serve_hls),
        )
}

/// 生成随机令牌字符串。
fn generate_token() -> String {
    let mut raw = String::with_capacity(48);
    raw.push_str(TOKEN_PREFIX);
    // 两组 UUID v4 = 256 bit 随机性
    raw.push_str(&Uuid::new_v4().simple().to_string());
    raw.push_str(&Uuid::new_v4().simple().to_string());
    raw
}

/// 解析媒体 ID。
fn parse_uuid(raw: &str, field: &str) -> AppResult<Uuid> {
    Uuid::parse_str(raw)
        .map_err(|_| AppError::BadRequest(format!("invalid {field}: '{raw}' is not a valid UUID")))
}

/// `POST /api/v1/media/{id}/playback-grant`
///
/// **需要认证**，且调用者必须拥有该资产。
pub async fn issue_grant(
    State(state): State<AppState>,
    RequireAuth(principal): RequireAuth,
    Path(id): Path<String>,
    body: Option<Json<IssueRequest>>,
) -> AppResult<Json<IssueResponse>> {
    let asset_id = parse_uuid(&id, "media asset id")?;

    // 1. 资产必须存在
    crate::db::media::find_by_id(state.pool(), asset_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("media asset {asset_id} not found")))?;

    // 2. 归属校验——不得仅凭 ID 获取播放权限
    let owner = crate::db::principal::asset_owner(state.pool(), asset_id).await?;
    if !owns_asset(principal.id, owner) {
        return Err(AppError::Forbidden(
            "you do not own this media asset".into(),
        ));
    }

    // 3. 只有真实可播放产物才签发（Mock 产物不可播放）
    let publishable = artifact::has_publishable_artifacts(state.pool(), asset_id).await?;
    if !publishable {
        return Err(AppError::NotFound(
            "no playable media is available for this asset".into(),
        ));
    }

    // 4. TTL 校验
    let ttl = body
        .and_then(|b| b.0.ttl_seconds)
        .unwrap_or(PLAYBACK_TOKEN_TTL_SECONDS);
    if !(PLAYBACK_TOKEN_MIN_TTL_SECONDS..=PLAYBACK_TOKEN_MAX_TTL_SECONDS).contains(&ttl) {
        return Err(AppError::BadRequest(format!(
            "ttl_seconds must be between {PLAYBACK_TOKEN_MIN_TTL_SECONDS} and {PLAYBACK_TOKEN_MAX_TTL_SECONDS}"
        )));
    }

    // 5. 生成令牌并入库（只存哈希）
    let token = generate_token();
    debug_assert!(token_shape::looks_valid(&token));
    let hash = hash_token(&token);
    let expires_at = Utc::now() + chrono::Duration::seconds(ttl);

    playback::insert(state.pool(), asset_id, &hash, expires_at).await?;

    tracing::info!(
        asset_id = %asset_id,
        principal = %principal.id,
        ttl,
        "playback grant issued"
    );

    Ok(Json(IssueResponse {
        token,
        expires_at,
        ttl_seconds: ttl,
        master_playlist_path: "master.m3u8".to_string(),
    }))
}

/// 校验令牌并返回授权记录。
async fn validate_token(
    state: &AppState,
    token: &str,
    requested_asset: Option<Uuid>,
    path: &str,
) -> Result<PlaybackGrant, GrantError> {
    if !token_shape::looks_valid(token) {
        return Err(GrantError::Malformed);
    }

    let hash = hash_token(token);
    let grant = playback::find_by_token_hash(state.pool(), &hash)
        .await
        .map_err(|_| GrantError::NotFound)?
        .ok_or(GrantError::NotFound)?;

    if grant.revoked {
        return Err(GrantError::Revoked);
    }
    if !grant.is_valid_at(Utc::now()) {
        return Err(GrantError::Expired);
    }
    // 跨资产复用检测
    if let Some(requested) = requested_asset {
        if requested != grant.media_asset_id {
            return Err(GrantError::AssetMismatch);
        }
    }
    // 路径必须在授权资产范围内
    if !is_path_in_scope(grant.media_asset_id, path) {
        return Err(GrantError::PathOutOfScope);
    }

    Ok(grant)
}

/// `GET|HEAD /api/v1/playback/{token}/{*path}`
///
/// 两种交付模式，取决于存储后端：
///
/// - **S3 后端**：返回 **302** 重定向到对象存储预签名直链，API 不传输字节；
/// - **本地后端**：校验通过后由本接口**受控返回字节**（本地没有可直连的存储服务）。
///
/// 两条路径都先执行完整的授权校验（令牌 / 归属 / 过期 / 撤销 / 路径范围），
/// 并且只允许访问**已登记为该资产产物**的对象键。
pub async fn serve_hls(
    State(state): State<AppState>,
    method: axum::http::Method,
    headers: axum::http::HeaderMap,
    Path((token, path)): Path<(String, String)>,
) -> Result<Response, AppError> {
    // 从路径第一段推断资产（<asset_id>/<file>）
    let (first, _rest) = path.split_once('/').unwrap_or((path.as_str(), ""));
    let requested_asset = Uuid::parse_str(first).ok();

    let grant = validate_token(&state, &token, requested_asset, &path)
        .await
        .map_err(|e| {
            let status = if e.is_unauthenticated() {
                StatusCode::UNAUTHORIZED
            } else {
                StatusCode::FORBIDDEN
            };
            AppError::PlaybackDenied(status, e.to_string())
        })?;

    let asset_id = grant.media_asset_id;

    // 相对路径（已由 is_path_in_scope 保证以 <asset_id>/ 开头）
    let rel = match path.strip_prefix(&format!("{asset_id}/")) {
        Some(r) => r,
        None => {
            return Err(AppError::PlaybackDenied(
                StatusCode::FORBIDDEN,
                "path outside granted scope".into(),
            ))
        }
    };

    // 拒绝明显非法的相对路径成分（纵深防御，ObjectKey 还会再校验一次）。
    if rel.is_empty() || rel.contains("..") || rel.contains('\\') || rel.starts_with('/') {
        return Err(AppError::PlaybackDenied(
            StatusCode::FORBIDDEN,
            "path outside granted scope".into(),
        ));
    }

    // 构造对象键：hls/<asset_id>/<file>
    let object_key = format!("hls/{asset_id}/{rel}");

    // 只允许访问**已登记**的产物；这同时阻止了客户端自行指定任意 ObjectKey。
    let arts = artifact::list_by_asset(state.pool(), asset_id).await?;
    let Some(registered) = arts.iter().find(|a| a.object_key == object_key) else {
        return Err(AppError::NotFound("media object not found".into()));
    };
    // Mock 产物不可播放。
    if registered.origin != ArtifactOrigin::Real {
        return Err(AppError::NotFound("media object not playable".into()));
    }

    // ---- 交付：S3 走预签名直链；本地走受控字节返回 ----
    if let Some(location) = state.storage().signed_download_url(&object_key, &token) {
        tracing::info!(asset_id = %asset_id, object_key = %object_key, "playback redirect issued");
        return Ok((
            StatusCode::FOUND,
            [(axum::http::header::LOCATION, location)],
        )
            .into_response());
    }

    // 本地后端：读取字节（受控、脱敏）
    let payload = match state.storage().read_local_object(&object_key).await {
        Some(Ok(v)) => v,
        Some(Err(StorageError::NotFound)) => {
            return Err(AppError::NotFound("media object not found".into()))
        }
        Some(Err(e)) => {
            tracing::error!(error = %e, object_key = %object_key, "local media read failed");
            return Err(AppError::Internal("media read failed".into()));
        }
        None => {
            return Err(AppError::Internal(
                "storage backend cannot deliver media".into(),
            ))
        }
    };
    let (bytes, stored_ct) = payload;

    // 依据产物种类确定 Content-Type，而不是盲目信任存储记录。
    let content_type = match registered.kind {
        ArtifactKind::HlsMasterPlaylist | ArtifactKind::HlsMediaPlaylist => {
            "application/vnd.apple.mpegurl"
        }
        ArtifactKind::HlsSegment => "video/mp2t",
        _ => stored_ct.as_str(),
    };

    // Playlist 需要把分片 URI 重写为「受授权的交付端点」。
    let body: Vec<u8> = if content_type == "application/vnd.apple.mpegurl" {
        rewrite_playlist(&bytes, &token, asset_id, rel)
    } else {
        bytes
    };

    let total = body.len();

    // HEAD：与 GET 相同的头，无响应体。
    if method == axum::http::Method::HEAD {
        return Ok(build_media_response(
            StatusCode::OK,
            content_type,
            total,
            None,
            Vec::new(),
            false,
        ));
    }

    // Range 支持（单一区间）：播放器拖动进度条或分段拉取时需要。
    if let Some(range_header) = headers
        .get(axum::http::header::RANGE)
        .and_then(|v| v.to_str().ok())
    {
        if let Some((start, end)) = parse_single_range(range_header, total) {
            let slice = body[start..=end].to_vec();
            let len = slice.len();
            return Ok(build_media_response(
                StatusCode::PARTIAL_CONTENT,
                content_type,
                len,
                Some(format!("bytes {start}-{end}/{total}")),
                slice,
                true,
            ));
        }
        // 不支持的 Range（多区间/非法）→ 416
        return Ok(build_media_response(
            StatusCode::RANGE_NOT_SATISFIABLE,
            content_type,
            total,
            Some(format!("bytes */{total}")),
            Vec::new(),
            true,
        ));
    }

    tracing::info!(asset_id = %asset_id, object_key = %object_key, bytes = total, "local media delivered");

    Ok(build_media_response(
        StatusCode::OK,
        content_type,
        total,
        None,
        body,
        true,
    ))
}

/// 构造媒体响应（含缓存控制与安全头）。
fn build_media_response(
    status: StatusCode,
    content_type: &str,
    content_length: usize,
    content_range: Option<String>,
    body: Vec<u8>,
    cacheable: bool,
) -> Response {
    use axum::http::header::{ACCEPT_RANGES, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE};

    let mut resp = Response::new(axum::body::Body::from(body));
    *resp.status_mut() = status;
    let h = resp.headers_mut();
    h.insert(
        CONTENT_TYPE,
        content_type.parse().expect("valid header value"),
    );
    h.insert(
        CONTENT_LENGTH,
        content_length.to_string().parse().expect("valid"),
    );
    h.insert(ACCEPT_RANGES, "bytes".parse().expect("valid"));

    // HLS 内容本身较短命（令牌会过期），但仍允许播放器短时缓存以支持拖动。
    // 不允许被任何中间代理长期缓存：内容与授权绑定。
    if cacheable {
        h.insert(CACHE_CONTROL, "private, max-age=60".parse().expect("valid"));
    } else {
        h.insert(CACHE_CONTROL, "no-store".parse().expect("valid"));
    }

    // 防御性头：本地媒体不应被当作可执行内容或可嗅探类型。
    h.insert("x-content-type-options", "nosniff".parse().expect("valid"));

    if let Some(cr) = content_range {
        h.insert("content-range", cr.parse().expect("valid header value"));
    }
    resp
}

/// 解析单区间 `bytes=start-end` / `bytes=start-` / `bytes=-suffix`。
///
/// 只支持单区间；多区间或非法格式返回 `None`（调用方回 416）。
fn parse_single_range(header: &str, total: usize) -> Option<(usize, usize)> {
    let spec = header.strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None; // 多区间不支持
    }
    let (s, e) = spec.split_once('-')?;
    let (start, end) = if s.is_empty() {
        // 后缀区间：bytes=-N 表示最后 N 字节
        let n: usize = e.trim().parse().ok()?;
        if n == 0 || total == 0 {
            return None;
        }
        (total.saturating_sub(n), total - 1)
    } else {
        let start: usize = s.trim().parse().ok()?;
        if start >= total {
            return None;
        }
        let end = if e.trim().is_empty() {
            total - 1
        } else {
            e.trim().parse::<usize>().ok()?.min(total - 1)
        };
        (start, end)
    };
    if start > end {
        return None;
    }
    Some((start, end))
}

/// 把 Playlist 中的相对 URI 重写为受授权的交付端点。
///
/// - `#EXT-X-STREAM-INF` 之后的 variant URI → `<prefix>/<token>/<asset>/index.m3u8`
/// - Media playlist 中的分片 URI → `<prefix>/<token>/<asset>/<segment>`
/// - 绝对 URL、协议相对 URL、以及含 `..` 的条目**原样保留但不重写**
///   （它们不会被我们的交付端点服务，从而自然失效）。
fn rewrite_playlist(body: &[u8], token: &str, asset_id: Uuid, own_name: &str) -> Vec<u8> {
    let text = String::from_utf8_lossy(body);
    let base = format!("{PLAYBACK_PREFIX}/{token}/{asset_id}");

    // 若自身是 master playlist，variant 可能不在同一层；这里统一按同目录解析。
    let _ = own_name;

    let mut out = String::with_capacity(text.len() + 256);
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            out.push_str(line);
            out.push('\n');
            continue;
        }
        // 只重写安全的相对文件名；其它形态原样保留（不会被交付端点服务）。
        let safe = !trimmed.contains("..")
            && !trimmed.contains('\\')
            && !trimmed.starts_with('/')
            && !trimmed.contains("://");
        if safe {
            out.push_str(&format!("{base}/{trimmed}"));
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out.into_bytes()
}

/// 便于测试：导出路由前缀。
pub const PLAYBACK_PREFIX: &str = "/api/v1/playback";

/// 便于测试：构造一个绑定的主体 ID（仅用于单元测试）。
#[allow(dead_code)]
fn _test_principal() -> PrincipalId {
    PrincipalId::new()
}
