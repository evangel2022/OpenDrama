//! 存储实现与选择。
//!
//! 对外暴露统一的读能力 [`ObjectStore`]；写入按后端分发到具体实现
//! （本地与 S3 的写入参数不同，强行统一会引入无用抽象）。

pub mod local;
pub mod s3;

use std::sync::Arc;

use opendrama_domain::{ObjectStore, StorageBackend, StorageError};

pub use local::{sha256_hex, LocalStorage};
pub use s3::{S3Config, S3Storage};

/// 持有具体后端实现的共享句柄。
///
/// 同时提供：
/// - [`StorageHandle::store`]：统一读/删能力（`dyn ObjectStore`）；
/// - [`StorageHandle::writer`]：按后端分发的写入能力。
#[derive(Clone)]
pub struct StorageHandle {
    inner: Arc<Backend>,
}

#[derive(Debug)]
enum Backend {
    Local(Box<LocalStorage>),
    S3(Box<S3Storage>),
}

impl std::fmt::Debug for StorageHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorageHandle")
            .field("backend", &self.inner.backend())
            .finish()
    }
}

impl Backend {
    fn backend(&self) -> StorageBackend {
        match self {
            Self::Local(_) => StorageBackend::Local,
            Self::S3(_) => StorageBackend::S3,
        }
    }
}

/// 写入能力的分发视图。
pub enum StoreWriter<'a> {
    /// 本地文件存储。
    Local(&'a LocalStorage),
    /// S3 兼容存储。
    S3(&'a S3Storage),
}

impl StorageHandle {
    /// 以本地存储构造。
    pub fn local(local: LocalStorage) -> Self {
        Self {
            inner: Arc::new(Backend::Local(Box::new(local))),
        }
    }

    /// 以 S3 存储构造。
    pub fn s3(s3: S3Storage) -> Self {
        Self {
            inner: Arc::new(Backend::S3(Box::new(s3))),
        }
    }

    /// 后端标识。
    pub fn backend(&self) -> StorageBackend {
        self.inner.backend()
    }

    /// 统一的读/删能力视图。
    pub fn store(&self) -> &dyn ObjectStore {
        match self.inner.as_ref() {
            Backend::Local(l) => l.as_ref(),
            Backend::S3(s) => s.as_ref(),
        }
    }

    /// 写入能力分发。
    pub fn writer(&self) -> StoreWriter<'_> {
        match self.inner.as_ref() {
            Backend::Local(l) => StoreWriter::Local(l.as_ref()),
            Backend::S3(s) => StoreWriter::S3(s.as_ref()),
        }
    }

    /// 生成**短期直链**（T-05 播放授权）。
    ///
    /// - **S3 后端**：返回预签名 GET URL（带过期时间），由对象存储直接交付字节；
    /// - **本地后端**：对象存储不存在，返回 `None`，由调用方决定回退策略。
    ///
    /// 调用方（playback 路由）**不得**在本地后端下把对象直接读取后代理给客户端，
    /// 否则违反「API 不代理视频字节」的架构约束。
    pub fn signed_download_url(&self, object_key: &str, _token: &str) -> Option<String> {
        match self.inner.as_ref() {
            Backend::S3(s) => s.presigned_get_url(object_key, std::time::Duration::from_secs(300)),
            Backend::Local(_) => None,
        }
    }

    /// 直接读取对象字节（**仅本地后端**）。
    ///
    /// ## 为什么需要这个能力
    ///
    /// 本地文件后端没有「对象存储直链」这一概念，因此播放无法像 S3 那样通过
    /// 302 重定向交付。社区版开发者通常又没有对象存储服务，结果是本地部署
    /// **完全无法播放**。
    ///
    /// 本方法为 `playback` 路由提供受限的字节读取能力，使其可以在校验授权后
    /// 直接返回 HLS 内容。
    ///
    /// ## 安全约束（调用方必须满足）
    ///
    /// - 只能读取**已登记为该资产产物**的 `ObjectKey`（由 `media_artifact` 表决定），
    ///   **不得**接受客户端提供的任意 key 或路径；
    /// - `ObjectKey` 自身保证不含 `..`、绝对路径等穿越成分；
    /// - 读取失败时返回脱敏错误，**不暴露宿主机文件路径**。
    ///
    /// ## 为什么这不违反「API 不代理视频字节」
    ///
    /// 该约束的本意是：生产环境应让对象存储/CDN 直接交付大流量，避免 API 成为
    /// 带宽瓶颈。本地文件后端下不存在可直连的存储服务，因此本地开发/单机部署
    /// 场景明确采用「API 受控交付」作为替代路径；**S3 后端仍走 302 预签名直链**，
    /// 不会经由 API 传输字节。
    ///
    /// 对 S3 后端返回 `None`：调用方应继续使用 [`Self::signed_download_url`]。
    pub async fn read_local_object(
        &self,
        object_key: &str,
    ) -> Option<Result<(Vec<u8>, String), StorageError>> {
        use opendrama_domain::ObjectKey;

        let Backend::Local(l) = self.inner.as_ref() else {
            return None;
        };

        // 只接受合法的逻辑对象键；任何非法形态一律当作不存在。
        let Ok(key) = ObjectKey::parse(object_key) else {
            return Some(Err(StorageError::NotFound));
        };

        // 读取元数据以获得 Content-Type 与**大小**（本地后端写入时记录了二者）。
        //
        // 大小必须在 `fs::read()` 之前拿到：本地交付会把整个对象读入内存，
        // 若无上限，一个超大对象就会造成无界分配。这是 Batch B 的核心约束。
        let meta = match l.metadata(&key).await {
            Ok(meta) => meta,
            Err(StorageError::NotFound) => return Some(Err(StorageError::NotFound)),
            Err(e) => return Some(Err(e)),
        };

        if meta.size > MAX_LOCAL_READ_BYTES {
            // 超限**不读取**，直接返回明确错误：不分配任何缓冲区。
            return Some(Err(StorageError::Backend(format!(
                "object exceeds local read limit ({} > {} bytes)",
                meta.size, MAX_LOCAL_READ_BYTES
            ))));
        }

        match l.read_bytes(&key).await {
            Ok(bytes) => Some(Ok((bytes, meta.content_type))),
            Err(e) => Some(Err(e)),
        }
    }
}

/// 本地后端单次交付允许读入内存的**最大对象字节数**。
///
/// ## 为什么需要
///
/// 本地文件后端没有对象存储直链，播放交付由 API 直接把对象读进内存
/// （`fs::read()` → `Vec<u8>`）。若不加限制，单个超大对象或高并发会让进程
/// 内存无界增长。
///
/// ## 默认值
///
/// **32 MiB**。取值依据：
///
/// - HLS 分片长度由 `WORKER_HLS_TIME`（1–30 秒）决定；即使 30 秒 1080p
///   高码率分片通常也在数 MiB 量级，32 MiB 有充足余量；
/// - playlist 体积极小（KB 级），不受影响；
/// - 32 MiB 也让"数十个并发交付"的内存占用保持在可控范围
///   （100 并发 ≈ 3.2 GiB 上界，实际远低于此）。
///
/// ## 超限行为
///
/// 返回 [`StorageError::Backend`]，交付层映射为 HTTP **500**。
/// 超限对象**不会被读取**，因此不产生无界分配。
///
/// ## 影响与替代方案
///
/// - 该上限只作用于**本地后端**；S3 后端走 302 预签名直链，完全不受影响。
/// - 若需要交付更大的单对象，应改用 S3 兼容存储（推荐生产配置），
///   而不是提高此常量。
/// - 未来可通过流式读取（`ReaderStream` + 按 Range 读偏移）解除该限制，
///   但属于架构变更，不在 0.1.0 范围内。
pub const MAX_LOCAL_READ_BYTES: u64 = 32 * 1024 * 1024;

/// 共享句柄别名（保持 API 稳定）。
pub type SharedStore = StorageHandle;

/// 存储配置（来自环境变量）。
#[derive(Debug, Clone)]
pub struct StorageConfig {
    /// 本地存储根目录。
    pub local_root: String,
    /// 可选 S3 配置；存在时优先使用 S3。
    pub s3: Option<S3Config>,
}

impl StorageConfig {
    /// 从环境变量读取配置。
    ///
    /// - `MEDIA_STORAGE_ROOT`：本地存储根目录（默认 `./data/media`）
    /// - `S3_*`：S3 相关变量（齐全时启用 S3）
    /// - `MEDIA_STORAGE_BACKEND`：显式指定 `local` 或 `s3`
    pub fn from_env() -> Self {
        let local_root = std::env::var("MEDIA_STORAGE_ROOT")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "./data/media".to_string());

        let s3 = S3Config::from_env_lookup(|k| std::env::var(k).ok().filter(|v| !v.is_empty()));

        Self { local_root, s3 }
    }

    /// 依据配置构造存储句柄。
    pub async fn build(&self) -> Result<StorageHandle, StorageError> {
        let explicit = std::env::var("MEDIA_STORAGE_BACKEND").unwrap_or_default();
        let want_s3 = match explicit.trim() {
            "s3" => true,
            "local" => false,
            _ => self.s3.is_some(),
        };

        if want_s3 {
            let cfg = self.s3.clone().ok_or(StorageError::Misconfigured)?;
            return Ok(StorageHandle::s3(S3Storage::new(cfg)?));
        }

        let local = LocalStorage::new(&self.local_root).await?;
        Ok(StorageHandle::local(local))
    }
}
