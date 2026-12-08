//! 媒体上传与查询接口。

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Multipart, Path, State};
use axum::http::header::CONTENT_TYPE;
use axum::http::HeaderMap;
use axum::Json;
use opendrama_domain::{normalize_filename, ObjectKey, StorageBackend, UploadStatus};
use serde::Serialize;
use uuid::Uuid;

use crate::db::media::{self, NewMediaAsset};
use crate::error::{AppError, AppResult};
use crate::extract::auth::{owns_asset, RequireAuth};
use crate::state::AppState;
use crate::storage::sha256_hex;

use axum::routing::{get, post};
use axum::Router;

/// 单文件上传大小上限：256 MiB。
pub const MAX_UPLOAD_BYTES: usize = 256 * 1024 * 1024;

/// 上传后自动创建的 HLS 转码任务的最大尝试次数。
///
/// 与 Worker 的默认 `max_attempts` 保持一致；失败达上限后任务进入 `failed`，
/// 不会无限重试。
pub const DEFAULT_MAX_ATTEMPTS: i32 = 3;

/// multipart 请求体上限（略大于文件上限，容纳表单开销）。
pub const MAX_REQUEST_BYTES: usize = MAX_UPLOAD_BYTES + 1024 * 1024;

/// 允许的 MIME 类型白名单及各自允许的"魔数"判定。
const ALLOWED_CONTENT_TYPES: &[&str] = &[
    "video/mp4",
    "video/webm",
    "video/quicktime",
    "video/x-matroska",
    "image/jpeg",
    "image/png",
    "image/webp",
    "application/octet-stream",
];

/// 上传响应。
#[derive(Debug, Serialize)]
pub struct UploadResponse {
    pub item: MediaAssetView,
}

/// 资产详情响应。
#[derive(Debug, Serialize)]
pub struct AssetResponse {
    pub item: MediaAssetView,
}

/// 对外暴露的资产视图。
///
/// **不包含**任何宿主机路径或存储凭据；`object_key` 是逻辑键，不暗示物理位置。
#[derive(Debug, Serialize)]
pub struct MediaAssetView {
    pub id: Uuid,
    pub object_key: String,
    pub original_filename: String,
    pub content_type: String,
    pub file_size: i64,
    pub checksum: String,
    pub storage_backend: &'static str,
    pub upload_status: &'static str,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

impl From<opendrama_domain::MediaAsset> for MediaAssetView {
    fn from(a: opendrama_domain::MediaAsset) -> Self {
        Self {
            id: a.id,
            object_key: a.object_key,
            original_filename: a.original_filename,
            content_type: a.content_type,
            file_size: a.file_size,
            checksum: a.checksum,
            storage_backend: a.storage_backend.as_str(),
            upload_status: a.upload_status.as_str(),
            created_at: a.created_at,
            updated_at: a.updated_at,
        }
    }
}

/// 上传路由集合。
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v1/uploads", post(upload))
        .route("/api/v1/uploads/{id}", get(get_asset))
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
}

/// `POST /api/v1/uploads`
///
/// multipart/form-data，必须包含名为 `file` 的文件部分。
///
/// 一致性策略（补偿式，不引入队列或分布式事务）：
/// 1. 先写存储 → 成功后写数据库；
/// 2. 数据库写入失败 → **立即删除刚写入的对象**（补偿），并向调用方返回 500；
/// 3. 创建记录时状态为 `completed`（对象与记录都已就绪才可见）；
/// 4. 若进程在步骤 2 之前崩溃，对象成为孤儿；记录不会出现（因为记录在写存储之后才创建），
///    因此**不会把未完成对象显示为成功**。
pub async fn upload(
    State(state): State<AppState>,
    RequireAuth(principal): RequireAuth,
    headers: HeaderMap,
    multipart: Multipart,
) -> AppResult<Json<UploadResponse>> {
    let (filename, declared_ct, bytes) = read_file_part(multipart).await?;

    if bytes.is_empty() {
        return Err(AppError::BadRequest("uploaded file is empty".into()));
    }
    if bytes.len() > MAX_UPLOAD_BYTES {
        return Err(AppError::PayloadTooLarge(format!(
            "file exceeds the {} byte limit",
            MAX_UPLOAD_BYTES
        )));
    }

    let normalized = normalize_filename(&filename)?;

    // 不信任客户端声明的 Content-Type：结合魔数与文件名推导。
    let actual_ct = sniff_content_type(&bytes, &normalized, declared_ct.as_deref());

    if !ALLOWED_CONTENT_TYPES.contains(&actual_ct.as_str()) {
        return Err(AppError::BadRequest(format!(
            "content type '{actual_ct}' is not allowed"
        )));
    }

    // 可执行文件拒绝：即使扩展名伪装，也按内容判定。
    if is_executable(&bytes) {
        return Err(AppError::BadRequest(
            "executable content is not allowed".into(),
        ));
    }

    let checksum = sha256_hex(&bytes);
    let size = bytes.len() as i64;

    // 对象键完全由服务端生成；前缀不影响安全，仅用于分桶。
    let key = ObjectKey::generate("media", std::time::SystemTime::now());
    let id = Uuid::new_v4();

    let store = state.store();
    let backend = store.backend();

    // 上传接口只在本阶段支持"写入新对象"，因此始终不覆盖。
    let write_result = write_object(&state, &key, &bytes, &actual_ct).await;
    if let Err(err) = write_result {
        tracing::warn!(error = %err, "storage write failed");
        return Err(AppError::Storage(err));
    }

    let new_asset = NewMediaAsset {
        id,
        object_key: key.as_str(),
        original_filename: &normalized,
        content_type: &actual_ct,
        file_size: size,
        checksum: &checksum,
        storage_backend: backend,
        upload_status: UploadStatus::Completed,
        // T-06：新上传必须记录归属主体
        owner_principal_id: Some(principal.id.as_uuid()),
    };

    match media::insert(state.pool(), &new_asset).await {
        Ok(asset) => {
            tracing::info!(
                asset_id = %asset.id,
                size = asset.file_size,
                backend = %backend,
                request_id = headers
                    .get("x-request-id")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("-"),
                "media uploaded"
            );

            // 上传成功后自动创建 HLS 转码任务，让 Worker 能接手处理。
            //
            // 这是「上传 → 转码 → READY」闭环的入口。任务创建失败**不回滚上传**：
            // 资产已经落库且对象已写入，只是暂时没有处理任务，调用方仍可通过
            // `/api/v1/media/{id}/processing` 观察状态。此处只记录错误。
            match opendrama_media::create_hls_task(state.pool(), asset.id, DEFAULT_MAX_ATTEMPTS)
                .await
            {
                Ok((task, created)) => {
                    tracing::info!(
                        asset_id = %asset.id,
                        task_id = %task.id,
                        created,
                        "hls task scheduled"
                    );
                }
                Err(err) => {
                    tracing::error!(
                        asset_id = %asset.id,
                        error = %err,
                        "failed to schedule hls task; asset uploaded but not queued"
                    );
                }
            }

            Ok(Json(UploadResponse {
                item: MediaAssetView::from(asset),
            }))
        }
        Err(db_err) => {
            // 补偿：数据库失败时删除已写入的对象，避免孤儿文件。
            if let Err(del_err) = store.delete(&key).await {
                // 补偿失败：记录为待清理，不掩盖原始错误。
                tracing::error!(
                    error = %del_err,
                    object_key = %key,
                    "compensation delete failed; object may be orphaned"
                );
            }
            tracing::error!(error = %db_err, "database insert failed after storage write");
            Err(db_err)
        }
    }
}

/// `GET /api/v1/uploads/{id}`
///
/// **需要认证**：只能查询自己拥有的上传记录（T-06）。
pub async fn get_asset(
    State(state): State<AppState>,
    RequireAuth(principal): RequireAuth,
    Path(id): Path<String>,
) -> AppResult<Json<AssetResponse>> {
    let id = Uuid::parse_str(&id).map_err(|_| {
        AppError::BadRequest(format!("invalid asset id: '{id}' is not a valid UUID"))
    })?;

    let asset = media::find_by_id(state.pool(), id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("media asset {id} not found")))?;

    // 归属校验：不得访问他人上传记录
    let owner = crate::db::principal::asset_owner(state.pool(), id).await?;
    if !owns_asset(principal.id, owner) {
        return Err(AppError::Forbidden(
            "you do not own this upload record".into(),
        ));
    }

    Ok(Json(AssetResponse {
        item: MediaAssetView::from(asset),
    }))
}

/// 从 multipart 中读取 `file` 部分。
async fn read_file_part(mut multipart: Multipart) -> AppResult<(String, Option<String>, Bytes)> {
    while let Some(field) = multipart.next_field().await.map_err(|e| {
        AppError::BadRequest(format!(
            "malformed multipart body: {}",
            kind_of(e.to_string())
        ))
    })? {
        let name = field.name().unwrap_or("").to_string();
        if name != "file" {
            continue;
        }

        let filename = field.file_name().unwrap_or("").to_string();
        if filename.trim().is_empty() {
            return Err(AppError::BadRequest(
                "file part is missing a filename".into(),
            ));
        }
        let declared_ct = field.content_type().map(|s| s.to_string());

        let bytes = field.bytes().await.map_err(|e| {
            AppError::BadRequest(format!(
                "failed to read file part: {}",
                kind_of(e.to_string())
            ))
        })?;

        return Ok((filename, declared_ct, bytes));
    }

    Err(AppError::BadRequest(
        "multipart body must contain a 'file' part".into(),
    ))
}

/// 把底层错误信息压缩为简短分类，避免泄漏内部细节。
fn kind_of(msg: String) -> &'static str {
    let lower = msg.to_ascii_lowercase();
    if lower.contains("length limit") || lower.contains("too large") {
        "payload too large"
    } else if lower.contains("boundary") {
        "invalid boundary"
    } else {
        "invalid body"
    }
}

/// 依据文件魔数判定真实内容类型。
///
/// 客户端声明的 `Content-Type` **仅作参考**：当魔数无法识别时退回到声明值，
/// 但最终仍需通过白名单校验。
pub fn sniff_content_type(bytes: &[u8], filename: &str, declared: Option<&str>) -> String {
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        return "video/mp4".to_string();
    }
    if bytes.len() >= 4 && bytes[0..4] == [0x1A, 0x45, 0xDF, 0xA3] {
        return "video/x-matroska".to_string();
    }
    if bytes.len() >= 4 && &bytes[0..4] == b"\x89PNG" {
        return "image/png".to_string();
    }
    if bytes.len() >= 3 && bytes[0..3] == [0xFF, 0xD8, 0xFF] {
        return "image/jpeg".to_string();
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return "image/webp".to_string();
    }

    // 回退到客户端声明值或按扩展名推断，最终由白名单把关。
    if let Some(d) = declared {
        let base = d
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !base.is_empty() {
            return base;
        }
    }
    extension_content_type(filename)
}

fn extension_content_type(filename: &str) -> String {
    let ext = filename
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mkv" => "video/x-matroska",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        _ => "application/octet-stream",
    }
    .to_string()
}

/// 粗略识别可执行文件（Windows PE / ELF / Mach-O / 脚本 shebang）。
fn is_executable(bytes: &[u8]) -> bool {
    if bytes.len() >= 2 && &bytes[0..2] == b"MZ" {
        return true;
    }
    if bytes.len() >= 4 {
        if bytes[0..4] == [0x7F, b'E', b'L', b'F'] {
            return true;
        }
        let magic = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        // Mach-O 常见魔数
        if matches!(
            magic,
            0xFEED_FACE | 0xFEED_FACF | 0xCEFA_EDFE | 0xCFFA_EDFE | 0xCAFE_BABE
        ) {
            return true;
        }
    }
    // 脚本文件（shebang）同样不可作为媒体资产执行。
    bytes.len() >= 2 && &bytes[0..2] == b"#!"
}

/// 调用存储后端写入对象（按后端分发到具体实现）。
async fn write_object(
    state: &AppState,
    key: &ObjectKey,
    bytes: &[u8],
    content_type: &str,
) -> Result<(), opendrama_domain::StorageError> {
    match state.store_writer() {
        crate::storage::StoreWriter::Local(l) => {
            l.put_bytes(key, bytes, content_type, false).await?;
        }
        crate::storage::StoreWriter::S3(s) => {
            s.put_bytes(key, bytes, content_type).await?;
        }
    }
    Ok(())
}

/// 便于测试：暴露最大上传字节数。
pub fn max_upload_bytes() -> usize {
    MAX_UPLOAD_BYTES
}

/// 便于测试：暴露受支持的类型。
pub fn allowed_content_types() -> &'static [&'static str] {
    ALLOWED_CONTENT_TYPES
}

/// 便于测试：暴露可执行文件判定。
pub fn looks_executable(bytes: &[u8]) -> bool {
    is_executable(bytes)
}

/// 便于测试：便于断言存储后端。
pub fn backend_name(b: StorageBackend) -> &'static str {
    b.as_str()
}

/// 便于测试：读取 Content-Type 常量，确保未被意外修改。
pub const CONTENT_TYPE_HEADER: &axum::http::HeaderName = &CONTENT_TYPE;
