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
}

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
