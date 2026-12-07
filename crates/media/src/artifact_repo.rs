//! 产物写入器抽象与本地实现。
//!
//! Worker 通过本 trait 写入产物，**不直接依赖文件系统或 S3 SDK**。
//! 生产环境可注入基于 `opendrama-api::storage::StorageHandle` 的实现；
//! 本 crate 提供一个最小本地实现用于测试。

use std::path::{Path, PathBuf};

use opendrama_domain::{ArtifactKind, ObjectKey, StorageError};

/// 产物写入器。
#[async_trait::async_trait]
pub trait ArtifactWriter: Send + Sync {
    /// 写入产物，返回字节数。
    async fn put(
        &self,
        key: &ObjectKey,
        data: &[u8],
        content_type: &str,
    ) -> Result<u64, StorageError>;

    /// 删除产物（补偿）。
    async fn delete(&self, key: &ObjectKey) -> Result<(), StorageError>;

    /// 读取产物（测试断言用）。
    async fn get(&self, key: &ObjectKey) -> Result<Vec<u8>, StorageError>;
}

/// 产物登记记录（写入成功后返回）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactRecord {
    /// 对象键。
    pub object_key: String,
    /// 产物种类。
    pub kind: ArtifactKind,
    /// MIME。
    pub content_type: String,
    /// 字节数。
    pub byte_size: u64,
}

/// 最小本地文件写入器。
///
/// 路径安全：对象键已由 [`ObjectKey`] 校验；此处再按分段拼接并检查不逃逸根目录。
#[derive(Debug, Clone)]
pub struct LocalArtifactWriter {
    root: PathBuf,
}

impl LocalArtifactWriter {
    /// 以根目录创建。
    pub fn new<P: AsRef<Path>>(root: P) -> std::io::Result<Self> {
        let root = root.as_ref();
        std::fs::create_dir_all(root)?;
        let abs = std::fs::canonicalize(root)?;
        Ok(Self { root: abs })
    }

    /// 根目录。
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn resolve(&self, key: &ObjectKey) -> Result<PathBuf, StorageError> {
        let mut path = self.root.clone();
        for seg in key.segments() {
            if seg == ".." || seg == "." {
                return Err(StorageError::Backend("unsafe path segment".into()));
            }
            path.push(seg);
        }
        if !path.starts_with(&self.root) {
            return Err(StorageError::Backend("path escaped storage root".into()));
        }
        Ok(path)
    }
}

#[async_trait::async_trait]
impl ArtifactWriter for LocalArtifactWriter {
    async fn put(
        &self,
        key: &ObjectKey,
        data: &[u8],
        _content_type: &str,
    ) -> Result<u64, StorageError> {
        let path = self.resolve(key)?;
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| StorageError::Backend(format!("mkdir failed: {}", e.kind())))?;
        }
        tokio::fs::write(&path, data)
            .await
            .map_err(|e| StorageError::Backend(format!("write failed: {}", e.kind())))?;
        Ok(data.len() as u64)
    }

    async fn delete(&self, key: &ObjectKey) -> Result<(), StorageError> {
        let path = self.resolve(key)?;
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(StorageError::NotFound),
            Err(e) => Err(StorageError::Backend(format!(
                "delete failed: {}",
                e.kind()
            ))),
        }
    }

    async fn get(&self, key: &ObjectKey) -> Result<Vec<u8>, StorageError> {
        let path = self.resolve(key)?;
        match tokio::fs::read(&path).await {
            Ok(b) => Ok(b),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(StorageError::NotFound),
            Err(e) => Err(StorageError::Backend(format!("read failed: {}", e.kind()))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn key(name: &str) -> ObjectKey {
        ObjectKey::parse(&format!("hls/{}/{}", Uuid::new_v4(), name)).unwrap()
    }

    #[tokio::test]
    async fn put_get_delete_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let w = LocalArtifactWriter::new(dir.path()).unwrap();
        let k = key("master.m3u8");

        let n = w
            .put(&k, b"#EXTM3U", "application/vnd.apple.mpegurl")
            .await
            .unwrap();
        assert_eq!(n, 7);
        assert_eq!(w.get(&k).await.unwrap(), b"#EXTM3U");
        w.delete(&k).await.unwrap();
        assert!(matches!(w.get(&k).await, Err(StorageError::NotFound)));
    }

    #[tokio::test]
    async fn paths_stay_inside_root() {
        let dir = tempfile::tempdir().unwrap();
        let w = LocalArtifactWriter::new(dir.path()).unwrap();
        let k = key("seg_00000.ts");
        w.put(&k, b"x", "video/mp2t").await.unwrap();

        let canonical_root = std::fs::canonicalize(dir.path()).unwrap();
        let mut found = Vec::new();
        let mut stack = vec![canonical_root.clone()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p)
                } else {
                    found.push(p)
                }
            }
        }
        assert_eq!(found.len(), 1);
        assert!(found[0].starts_with(&canonical_root));
    }
}
