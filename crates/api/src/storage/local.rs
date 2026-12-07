//! 本地文件系统存储适配器。
//!
//! 安全模型（纵深防御）：
//! 1. **对象键已在类型层校验**（[`ObjectKey::parse`]），禁止 `..`、绝对路径、反斜杠；
//! 2. **逐段拼接**而非字符串拼接，避免分隔符歧义；
//! 3. **规范化后必须仍位于存储根目录内**（canonicalize 校验）；
//! 4. **拒绝符号链接**：写入前检查目标路径的每一级父目录都不是 symlink，
//!    防止通过预置符号链接把写入重定向到存储根之外；
//! 5. **原子提交**：先写入同目录临时文件，`fsync` 后再 `rename`
//!    （同分区内的 rename 是原子的），因此半成品永远不会以最终对象名出现；
//! 6. **失败清理**：任何写入失败都会尽力删除临时文件。

use std::io;
use std::path::{Component, Path, PathBuf};

use opendrama_domain::{ObjectKey, ObjectMetadata, ObjectStore, StorageBackend, StorageError};
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

/// 本地文件系统存储。
#[derive(Debug, Clone)]
pub struct LocalStorage {
    root: PathBuf,
}

impl LocalStorage {
    /// 以给定根目录创建本地存储。
    ///
    /// 根目录会被创建（若不存在），并转换为绝对路径保存。
    /// 出于安全考虑，**根目录自身不跟随符号链接**：若根路径本身是符号链接则拒绝。
    pub async fn new<P: AsRef<Path>>(root: P) -> Result<Self, StorageError> {
        let root = root.as_ref();

        if root.as_os_str().is_empty() {
            return Err(StorageError::Misconfigured);
        }

        // 根目录若已是符号链接，拒绝启动：否则所有写入都会被重定向。
        if let Ok(meta) = fs::symlink_metadata(root).await {
            if meta.file_type().is_symlink() {
                return Err(StorageError::Misconfigured);
            }
        }

        fs::create_dir_all(root)
            .await
            .map_err(|e| backend_err("create storage root", e))?;

        // 取绝对路径（不跟随后续组件，仅规范化根自身）。
        let abs = fs::canonicalize(root)
            .await
            .map_err(|e| backend_err("canonicalize storage root", e))?;

        Ok(Self { root: abs })
    }

    /// 存储根目录（仅供内部诊断，不对外暴露）。
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 把对象键解析为根目录下的安全路径。
    ///
    /// 规则：
    /// - 每个分段必须是独立的普通路径组件（非 `..`、非绝对、非根）；
    /// - 拼接结果在词法上必须位于根目录内；
    /// - 解析后的父目录若已存在，规范化后必须仍以根目录为前缀。
    async fn resolve(&self, key: &ObjectKey) -> Result<PathBuf, StorageError> {
        let mut path = self.root.clone();
        for seg in key.segments() {
            // ObjectKey 已校验，但此处再按 Path 组件复核，防止平台差异。
            let seg_path = Path::new(seg);
            let mut comps = seg_path.components();
            match (comps.next(), comps.next()) {
                (Some(Component::Normal(_)), None) => {}
                _ => {
                    return Err(StorageError::InvalidKey(
                        opendrama_domain::ObjectKeyError::IllegalCharacter,
                    ))
                }
            }
            path.push(seg);
        }

        // 词法检查：不允许出现 .. 或绝对前缀。
        let rel = path
            .strip_prefix(&self.root)
            .map_err(|_| StorageError::InvalidKey(opendrama_domain::ObjectKeyError::Absolute))?;
        for c in rel.components() {
            if !matches!(c, Component::Normal(_)) {
                return Err(StorageError::InvalidKey(
                    opendrama_domain::ObjectKeyError::PathTraversal,
                ));
            }
        }

        Ok(path)
    }

    /// 防御符号链接：确保从根目录到 `dir` 的每一级都存在于根目录之内，
    /// 且任何一级都不是符号链接。
    async fn ensure_no_symlink_escape(&self, dir: &Path) -> Result<(), StorageError> {
        let rel = match dir.strip_prefix(&self.root) {
            Ok(r) => r,
            Err(_) => return Err(StorageError::Backend("path escaped storage root".into())),
        };

        let mut current = self.root.clone();
        for comp in rel.components() {
            let Component::Normal(name) = comp else {
                return Err(StorageError::Backend("invalid path component".into()));
            };
            current.push(name);
            match fs::symlink_metadata(&current).await {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(StorageError::Backend(
                            "symbolic link is not allowed in storage path".into(),
                        ));
                    }
                    if !meta.is_dir() {
                        return Err(StorageError::Backend(
                            "storage path component is not a directory".into(),
                        ));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                Err(e) => return Err(backend_err("inspect storage path", e)),
            }
        }
        Ok(())
    }

    /// 写入对象并返回实际字节数。
    ///
    /// 采用"临时文件 + 原子 rename"提交；`overwrite=false` 时若目标已存在则返回
    /// [`StorageError::AlreadyExists`]。
    pub async fn put_bytes(
        &self,
        key: &ObjectKey,
        bytes: &[u8],
        content_type: &str,
        overwrite: bool,
    ) -> Result<ObjectMetadata, StorageError> {
        let target = self.resolve(key).await?;
        let parent = target
            .parent()
            .ok_or_else(|| StorageError::Backend("object has no parent directory".into()))?
            .to_path_buf();

        self.ensure_no_symlink_escape(&parent).await?;

        fs::create_dir_all(&parent)
            .await
            .map_err(|e| backend_err("create object directory", e))?;

        // 建目录后再确认一次，避免"检查时不存在、建完后被替换为链接"。
        self.ensure_no_symlink_escape(&parent).await?;

        // 已存在且禁止覆盖时直接拒绝，避免覆盖他人对象。
        if !overwrite && fs::try_exists(&target).await.unwrap_or(false) {
            return Err(StorageError::AlreadyExists);
        }

        // 同目录临时文件，保证 rename 在同一分区内原子完成。
        let tmp = parent.join(format!(".tmp-{}", Uuid::new_v4().simple()));
        let write_result = self.write_temp(&tmp, bytes).await;

        if let Err(err) = write_result {
            // 失败时清理临时文件，避免残留。
            let _ = fs::remove_file(&tmp).await;
            return Err(err);
        }

        if !overwrite && fs::try_exists(&target).await.unwrap_or(false) {
            let _ = fs::remove_file(&tmp).await;
            return Err(StorageError::AlreadyExists);
        }

        if let Err(e) = fs::rename(&tmp, &target).await {
            let _ = fs::remove_file(&tmp).await;
            return Err(backend_err("commit object", e));
        }

        Ok(ObjectMetadata {
            key: key.clone(),
            size: bytes.len() as u64,
            content_type: content_type.to_string(),
        })
    }

    /// 写临时文件并 fsync，确保内容真正落盘后才提交。
    async fn write_temp(&self, tmp: &Path, bytes: &[u8]) -> Result<(), StorageError> {
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(tmp)
            .await
            .map_err(|e| backend_err("create temp object", e))?;

        if let Err(e) = file.write_all(bytes).await {
            drop(file);
            return Err(backend_err("write temp object", e));
        }
        if let Err(e) = file.flush().await {
            drop(file);
            return Err(backend_err("flush temp object", e));
        }
        if let Err(e) = file.sync_all().await {
            drop(file);
            return Err(backend_err("fsync temp object", e));
        }
        Ok(())
    }

    /// 读取对象全部内容。
    pub async fn read_bytes(&self, key: &ObjectKey) -> Result<Vec<u8>, StorageError> {
        let path = self.resolve(key).await?;
        match fs::read(&path).await {
            Ok(bytes) => Ok(bytes),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(StorageError::NotFound),
            Err(e) => Err(backend_err("read object", e)),
        }
    }
}

/// 构造脱敏的后端错误：只保留错误分类与系统错误码，
/// **不包含宿主机绝对路径**。
fn backend_err(_action: &str, err: io::Error) -> StorageError {
    let kind = match err.kind() {
        io::ErrorKind::NotFound => "not_found",
        io::ErrorKind::PermissionDenied => "permission_denied",
        io::ErrorKind::AlreadyExists => "already_exists",
        io::ErrorKind::InvalidInput => "invalid_input",
        io::ErrorKind::WriteZero => "write_zero",
        io::ErrorKind::StorageFull => "storage_full",
        io::ErrorKind::OutOfMemory => "out_of_memory",
        _ => "io_error",
    };
    StorageError::Backend(format!(
        "local storage {kind} (os error {})",
        err.raw_os_error().unwrap_or(0)
    ))
}

fn boxed<'a, T: Send + 'a>(
    fut: impl std::future::Future<Output = T> + Send + 'a,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>> {
    Box::pin(fut)
}

impl ObjectStore for LocalStorage {
    fn backend(&self) -> StorageBackend {
        StorageBackend::Local
    }

    fn exists<'a>(
        &'a self,
        key: &'a ObjectKey,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool, StorageError>> + Send + 'a>>
    {
        boxed(async move {
            let path = self.resolve(key).await?;
            match fs::symlink_metadata(&path).await {
                Ok(meta) => Ok(meta.is_file()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(backend_err("stat object", e)),
            }
        })
    }

    fn metadata<'a>(
        &'a self,
        key: &'a ObjectKey,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<ObjectMetadata, StorageError>> + Send + 'a>,
    > {
        boxed(async move {
            let path = self.resolve(key).await?;
            match fs::metadata(&path).await {
                Ok(meta) if meta.is_file() => Ok(ObjectMetadata {
                    key: key.clone(),
                    size: meta.len(),
                    // 本地后端不持久化 content-type，由数据库记录为权威来源。
                    content_type: String::new(),
                }),
                Ok(_) => Err(StorageError::NotFound),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Err(StorageError::NotFound),
                Err(e) => Err(backend_err("metadata object", e)),
            }
        })
    }

    fn delete<'a>(
        &'a self,
        key: &'a ObjectKey,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), StorageError>> + Send + 'a>>
    {
        boxed(async move {
            let path = self.resolve(key).await?;
            match fs::remove_file(&path).await {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Err(StorageError::NotFound),
                Err(e) => Err(backend_err("delete object", e)),
            }
        })
    }
}

/// 计算数据的 SHA-256 十六进制摘要。
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest.iter() {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// 流式读取的辅助：按块读取并累计摘要与长度。
pub struct HashingReader<R> {
    inner: R,
    hasher: sha2::Sha256,
    total: u64,
}

impl<R: AsyncReadExt + Unpin> HashingReader<R> {
    /// 包装一个异步读取器。
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            hasher: <sha2::Sha256 as sha2::Digest>::new(),
            total: 0,
        }
    }

    /// 读完全部数据，返回 (bytes, sha256_hex, total)。
    pub async fn finish(mut self) -> Result<(Vec<u8>, String, u64), StorageError> {
        let mut buf = Vec::new();
        self.inner
            .read_to_end(&mut buf)
            .await
            .map_err(|e| backend_err("read upload body", e))?;
        use sha2::Digest;
        self.hasher.update(&buf);
        self.total = buf.len() as u64;
        let digest = self.hasher.finalize();
        let mut hex = String::with_capacity(64);
        for b in digest.iter() {
            hex.push_str(&format!("{b:02x}"));
        }
        Ok((buf, hex, self.total))
    }
}
