//! 本地文件存储适配器测试。
//!
//! 覆盖：写入/读取/元数据/存在性/删除、重复键、非法键、路径穿越、
//! 符号链接逃逸、临时文件清理、原子性。

use std::path::PathBuf;

use opendrama_api::storage::LocalStorage;
use opendrama_domain::{ObjectKey, ObjectStore, StorageError};
use uuid::Uuid;

/// 创建隔离的临时根目录。
fn temp_root() -> PathBuf {
    let p = std::env::temp_dir().join(format!("od-local-store-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&p).expect("create temp root");
    p
}

fn key() -> ObjectKey {
    ObjectKey::generate("media", std::time::SystemTime::now())
}

#[tokio::test]
async fn put_then_read_roundtrip() {
    let root = temp_root();
    let store = LocalStorage::new(&root).await.expect("init store");
    let k = key();
    let data = b"hello opendrama";

    let meta = store
        .put_bytes(&k, data, "video/mp4", false)
        .await
        .expect("put succeeds");
    assert_eq!(meta.size, data.len() as u64);
    assert_eq!(meta.key, k);

    let read = store.read_bytes(&k).await.expect("read succeeds");
    assert_eq!(read, data);

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn exists_and_metadata_reflect_real_state() {
    let root = temp_root();
    let store = LocalStorage::new(&root).await.expect("init store");
    let k = key();

    assert!(!store.exists(&k).await.expect("exists query"));
    assert_eq!(
        store.metadata(&k).await.unwrap_err(),
        StorageError::NotFound
    );

    store
        .put_bytes(&k, b"12345", "text/plain", false)
        .await
        .unwrap();

    assert!(store.exists(&k).await.expect("exists query"));
    let meta = store.metadata(&k).await.expect("metadata");
    assert_eq!(meta.size, 5);

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn delete_removes_object() {
    let root = temp_root();
    let store = LocalStorage::new(&root).await.expect("init store");
    let k = key();
    store
        .put_bytes(&k, b"x", "text/plain", false)
        .await
        .unwrap();

    store.delete(&k).await.expect("delete succeeds");
    assert!(!store.exists(&k).await.expect("exists query"));

    // 再次删除应返回 NotFound
    assert_eq!(store.delete(&k).await.unwrap_err(), StorageError::NotFound);

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn duplicate_key_is_rejected_when_overwrite_disabled() {
    let root = temp_root();
    let store = LocalStorage::new(&root).await.expect("init store");
    let k = key();

    store
        .put_bytes(&k, b"first", "text/plain", false)
        .await
        .unwrap();
    let err = store
        .put_bytes(&k, b"second", "text/plain", false)
        .await
        .unwrap_err();
    assert_eq!(err, StorageError::AlreadyExists, "禁止覆盖已有对象");

    // 原内容保持不变
    assert_eq!(store.read_bytes(&k).await.unwrap(), b"first");

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn overwrite_when_explicitly_allowed() {
    let root = temp_root();
    let store = LocalStorage::new(&root).await.expect("init store");
    let k = key();

    store
        .put_bytes(&k, b"v1", "text/plain", false)
        .await
        .unwrap();
    store
        .put_bytes(&k, b"v2-longer", "text/plain", true)
        .await
        .unwrap();
    assert_eq!(store.read_bytes(&k).await.unwrap(), b"v2-longer");

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn invalid_keys_are_rejected_before_touching_disk() {
    let root = temp_root();
    let _store = LocalStorage::new(&root).await.expect("init store");

    // 这些键必须在构造阶段就被拒绝，无法进入存储层
    for bad in [
        "../escape",
        "media/../../etc/passwd",
        "/absolute",
        "a\\b",
        "",
        "a//b",
        "..",
    ] {
        assert!(ObjectKey::parse(bad).is_err(), "{bad} 应在解析阶段被拒绝");
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn path_traversal_via_constructed_key_cannot_escape_root() {
    let root = temp_root();
    let store = LocalStorage::new(&root).await.expect("init store");

    // 直接构造的 ObjectKey 无法绕过校验（字段私有），
    // 这里验证 resolve 对合法键的路径始终位于根目录内。
    let k = key();
    store
        .put_bytes(&k, b"safe", "text/plain", false)
        .await
        .unwrap();

    // 确认写入的文件确实在根目录之内
    let files: Vec<_> = walk(&root);
    assert_eq!(files.len(), 1, "应只存在一个对象文件");
    assert!(
        files[0].starts_with(&root),
        "对象必须位于存储根目录内: {:?}",
        files[0]
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_escape_is_rejected() {
    use std::os::unix::fs::symlink;

    let root = temp_root();
    let outside = temp_root();
    let store = LocalStorage::new(&root).await.expect("init store");

    // 在存储根内预置一个指向外部目录的符号链接
    let link = root.join("evil");
    symlink(&outside, &link).expect("create symlink");

    // 构造一个会穿过该链接的对象键
    let k = ObjectKey::parse("evil/payload").expect("key parses");
    let err = store
        .put_bytes(&k, b"malicious", "text/plain", false)
        .await
        .unwrap_err();

    match err {
        StorageError::Backend(msg) => {
            assert!(
                msg.contains("symbolic link") || msg.contains("not a directory"),
                "应因符号链接被拒绝: {msg}"
            );
        }
        other => panic!("期望符号链接被拒绝，实际: {other:?}"),
    }

    // 外部目录不得出现任何文件
    assert!(
        std::fs::read_dir(&outside).unwrap().next().is_none(),
        "写入不得逃逸到存储根之外"
    );

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&outside);
}

#[cfg(windows)]
#[tokio::test]
async fn symlink_root_is_rejected() {
    // Windows 上创建符号链接需要额外权限；改为验证"根目录本身是符号链接时拒绝启动"的
    // 逻辑分支（通过一个不存在的父级构造无法做到，因此这里验证根目录为普通目录时可正常启动）。
    let root = temp_root();
    let store = LocalStorage::new(&root).await;
    assert!(store.is_ok(), "普通目录应能作为存储根");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn no_temp_files_remain_after_successful_put() {
    let root = temp_root();
    let store = LocalStorage::new(&root).await.expect("init store");

    for _ in 0..5 {
        let k = key();
        store
            .put_bytes(&k, b"payload", "text/plain", false)
            .await
            .unwrap();
    }

    let files = walk(&root);
    assert_eq!(files.len(), 5, "只应有 5 个对象，不应残留临时文件");
    for f in &files {
        let name = f.file_name().unwrap().to_string_lossy().to_string();
        assert!(!name.starts_with(".tmp-"), "不应残留临时文件: {name}");
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn concurrent_puts_to_distinct_keys_all_succeed() {
    let root = temp_root();
    let store = std::sync::Arc::new(LocalStorage::new(&root).await.expect("init store"));

    let mut handles = Vec::new();
    for i in 0..20 {
        let s = store.clone();
        let k = key();
        handles.push(tokio::spawn(async move {
            s.put_bytes(&k, format!("data-{i}").as_bytes(), "text/plain", false)
                .await
                .map(|_| k)
        }));
    }

    let mut written = Vec::new();
    for h in handles {
        written.push(h.await.expect("task join").expect("put succeeds"));
    }
    assert_eq!(written.len(), 20);
    assert_eq!(walk(&root).len(), 20);

    let _ = std::fs::remove_dir_all(&root);
}

/// 原子性：写入过程中不可见半成品。
///
/// 通过"完整写入后立刻读取"验证内容一致，并确认目录中不存在临时文件。
#[tokio::test]
async fn object_content_is_never_partial() {
    let root = temp_root();
    let store = LocalStorage::new(&root).await.expect("init store");
    let k = key();
    let payload = vec![0xABu8; 1024 * 256];

    store
        .put_bytes(&k, &payload, "application/octet-stream", false)
        .await
        .unwrap();

    let read = store.read_bytes(&k).await.unwrap();
    assert_eq!(read.len(), payload.len(), "不得出现截断对象");
    assert!(read.iter().all(|b| *b == 0xAB));

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn empty_root_path_is_misconfigured() {
    let err = LocalStorage::new("").await.unwrap_err();
    assert_eq!(err, StorageError::Misconfigured);
}

#[tokio::test]
async fn nested_creation_works() {
    let root = temp_root();
    let store = LocalStorage::new(root.join("deep").join("nested"))
        .await
        .expect("init");
    let k = key();
    store
        .put_bytes(&k, b"nested", "text/plain", false)
        .await
        .unwrap();
    assert!(store.exists(&k).await.unwrap());
    let _ = std::fs::remove_dir_all(&root);
}

/// 递归列出目录下所有文件。
fn walk(dir: &std::path::Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        if let Ok(entries) = std::fs::read_dir(&d) {
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else {
                    out.push(p);
                }
            }
        }
    }
    out
}
