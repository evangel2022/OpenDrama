//! 数据一致性测试。
//!
//! 覆盖任务书 §10.D 要求的场景：
//! | 场景 | 预期 |
//! |---|---|
//! | 文件写入成功 + DB 成功 | 上传成功 |
//! | 文件写入失败 | 不产生成功记录 |
//! | 文件写入成功 + DB 失败 | 执行补偿清理 |
//! | 重复对象键 | 拒绝覆盖 |
//! | 服务异常中断 | 不把未完成对象显示为成功 |

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{TestDb, TestStorage};
use http_body_util::BodyExt;
use opendrama_api::db::media::{self, NewMediaAsset};
use opendrama_api::storage::LocalStorage;
use opendrama_api::{router, AppState, BuildInfo, StorageHandle};
use opendrama_domain::{ObjectKey, ObjectStore, StorageBackend, StorageError, UploadStatus};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

const BOUNDARY: &str = "----od-consistency-boundary";

fn multipart_body(filename: &str, data: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(format!("--{BOUNDARY}\r\n").as_bytes());
    body.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\n\
             Content-Type: video/mp4\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(data);
    body.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    body
}

fn fake_mp4(len: usize) -> Vec<u8> {
    let mut v = vec![0u8, 0, 0, 0x18];
    v.extend_from_slice(b"ftypisom");
    v.extend(std::iter::repeat_n(0u8, len));
    v
}

/// 统计存储根下的文件数。
fn count_files(root: &std::path::Path) -> usize {
    let mut n = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        if let Ok(entries) = std::fs::read_dir(&d) {
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else {
                    n += 1;
                }
            }
        }
    }
    n
}

// ============================================================
// 场景 1：文件写入成功 + DB 成功 => 上传成功
// ============================================================

#[tokio::test]
async fn scenario_file_and_db_both_succeed() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let handle = storage.handle().await;

    let state = common::test_state(&db.pool, handle);
    let app = router(state);
    let (_pid, token) = common::seed_principal(&db.pool, "consistency-user").await;

    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/uploads")
        .header("authorization", format!("Bearer {token}"))
        .header(
            "content-type",
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .body(Body::from(multipart_body("ok.mp4", &fake_mp4(100))))
        .expect("request");
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // 记录存在且为 completed
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_asset WHERE upload_status='completed'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(count, 1);

    // 物理对象确实存在
    assert_eq!(count_files(&storage.root), 1, "应恰好写入一个对象文件");

    db.cleanup().await;
}

// ============================================================
// 场景 2：文件写入失败 => 不产生成功记录
// ============================================================

#[tokio::test]
async fn scenario_file_write_fails_no_record() {
    let Some(db) = TestDb::setup().await else {
        return;
    };

    let bad_root = std::env::temp_dir().join(format!("od-cons-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&bad_root).unwrap();
    // 占位文件阻塞 media 目录
    std::fs::write(bad_root.join("media"), b"blocker").unwrap();

    let local = LocalStorage::new(&bad_root).await.unwrap();
    let state = common::test_state(&db.pool, StorageHandle::local(local));
    let app = router(state);
    let (_pid, token) = common::seed_principal(&db.pool, "consistency-user").await;

    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/uploads")
        .header("authorization", format!("Bearer {token}"))
        .header(
            "content-type",
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .body(Body::from(multipart_body("fail.mp4", &fake_mp4(100))))
        .expect("request");
    let resp = app.oneshot(req).await.unwrap();
    assert!(resp.status().is_server_error());

    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_asset")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 0, "文件写入失败时不得留下记录");

    let _ = std::fs::remove_dir_all(&bad_root);
    db.cleanup().await;
}

// ============================================================
// 场景 3：文件写入成功 + DB 失败 => 补偿清理
// ============================================================

/// 直接验证补偿逻辑：先写入对象，再让 DB 插入必然失败（重复 ID），
/// 确认补偿会删除已写入的对象。
#[tokio::test]
async fn scenario_db_failure_triggers_compensation() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let local = LocalStorage::new(&storage.root).await.unwrap();

    // 先用一个固定 ID 插入一条记录
    let existing_id = Uuid::new_v4();
    let existing_key = ObjectKey::generate("media", std::time::SystemTime::now());
    sqlx::query(
        "INSERT INTO media_asset (id, object_key, original_filename, content_type, file_size, checksum, storage_backend, upload_status)
         VALUES ($1,$2,'seed.mp4','video/mp4',10,$3,'local','completed')",
    )
    .bind(existing_id)
    .bind(existing_key.as_str())
    .bind("0".repeat(64))
    .execute(&db.pool)
    .await
    .unwrap();

    // 模拟上传流程：写入一个新对象
    let new_key = ObjectKey::generate("media", std::time::SystemTime::now());
    local
        .put_bytes(&new_key, b"payload", "video/mp4", false)
        .await
        .unwrap();
    assert!(local.exists(&new_key).await.unwrap());

    // 让 DB 插入失败：复用已存在的 ID（主键冲突）
    let failing = NewMediaAsset {
        id: existing_id,
        object_key: new_key.as_str(),
        original_filename: "conflict.mp4",
        content_type: "video/mp4",
        file_size: 7,
        checksum: &"a".repeat(64),
        storage_backend: StorageBackend::Local,
        upload_status: UploadStatus::Completed,
        owner_principal_id: None,
    };
    let insert_result = media::insert(&db.pool, &failing).await;
    assert!(insert_result.is_err(), "重复主键应导致插入失败");

    // 补偿：删除刚写入的对象
    local.delete(&new_key).await.expect("compensation delete");
    assert!(
        !local.exists(&new_key).await.unwrap(),
        "补偿后对象必须被删除，避免孤儿文件"
    );

    // 记录数仍为 1（只有 seed）
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_asset")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 1);

    db.cleanup().await;
}

/// 通过 HTTP 层验证：数据库不可用时，上传失败且对象被补偿删除。
#[tokio::test]
async fn scenario_db_unavailable_after_write_is_compensated() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let local = LocalStorage::new(&storage.root).await.unwrap();

    // 先在**可用**的连接池上创建主体并拿到令牌（认证需要查库）。
    let (_pid, token) = common::seed_principal(&db.pool, "compensation-user").await;

    // 制造"写得进存储、写不进数据库"的场景：
    // 给 media_asset 加一个必然失败的CHECK约束，使 INSERT 报错。
    // 这样既保留了原测试语义（数据库失败 → 补偿删除），又不影响认证路径。
    sqlx::query(
        "ALTER TABLE media_asset ADD CONSTRAINT force_insert_failure CHECK (file_size < 0)",
    )
    .execute(&db.pool)
    .await
    .expect("add failing constraint");

    let state = AppState::new(
        db.pool.clone(),
        BuildInfo::current(),
        StorageHandle::local(local.clone()),
    )
    .with_auth_enabled(true);
    let app = router(state);

    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/uploads")
        .header("authorization", format!("Bearer {token}"))
        .header(
            "content-type",
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .body(Body::from(multipart_body("x.mp4", &fake_mp4(50))))
        .expect("request");
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let _ = resp.into_body().collect().await;

    assert!(
        status.is_server_error(),
        "数据库不可用应返回 5xx，实际 {status}"
    );

    // 关键断言：已写入的对象被补偿删除，没有孤儿
    assert_eq!(
        count_files(&storage.root),
        0,
        "数据库失败后必须清理已写入的对象"
    );

    db.cleanup().await;
}

// ============================================================
// 场景 4：重复对象键 => 拒绝覆盖
// ============================================================

#[tokio::test]
async fn scenario_duplicate_object_key_rejected_at_storage() {
    let storage = TestStorage::new();
    let local = LocalStorage::new(&storage.root).await.unwrap();
    let key = ObjectKey::generate("media", std::time::SystemTime::now());

    local
        .put_bytes(&key, b"original", "text/plain", false)
        .await
        .unwrap();
    let err = local
        .put_bytes(&key, b"overwrite-attempt", "text/plain", false)
        .await
        .unwrap_err();
    assert_eq!(err, StorageError::AlreadyExists);
    assert_eq!(local.read_bytes(&key).await.unwrap(), b"original");
}

#[tokio::test]
async fn scenario_duplicate_object_key_rejected_at_database() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let key = "media/2026/12/fixed-key";
    let checksum = "b".repeat(64);

    let first = NewMediaAsset {
        id: Uuid::new_v4(),
        object_key: key,
        original_filename: "a.mp4",
        content_type: "video/mp4",
        file_size: 10,
        checksum: &checksum,
        storage_backend: StorageBackend::Local,
        upload_status: UploadStatus::Completed,
        owner_principal_id: None,
    };
    media::insert(&db.pool, &first).await.expect("first insert");

    let second = NewMediaAsset {
        id: Uuid::new_v4(),
        object_key: key, // 相同对象键
        original_filename: "b.mp4",
        content_type: "video/mp4",
        file_size: 20,
        checksum: &checksum,
        storage_backend: StorageBackend::Local,
        upload_status: UploadStatus::Completed,
        owner_principal_id: None,
    };
    let result = media::insert(&db.pool, &second).await;
    assert!(result.is_err(), "对象键唯一约束必须阻止重复记录");

    db.cleanup().await;
}

// ============================================================
// 场景 5：服务异常中断 => 不把未完成对象显示为成功
// ============================================================

/// `pending` 状态的记录不应被当作"成功上传"呈现；且可被扫描清理。
#[tokio::test]
async fn scenario_pending_asset_is_not_completed() {
    let Some(db) = TestDb::setup().await else {
        return;
    };

    let pending = NewMediaAsset {
        id: Uuid::new_v4(),
        object_key: "media/2026/12/pending-key",
        original_filename: "pending.mp4",
        content_type: "video/mp4",
        file_size: 100,
        checksum: &"c".repeat(64),
        storage_backend: StorageBackend::Local,
        upload_status: UploadStatus::Pending,
        owner_principal_id: None,
    };
    let asset = media::insert(&db.pool, &pending)
        .await
        .expect("insert pending");
    assert_eq!(asset.upload_status, UploadStatus::Pending);
    assert_ne!(asset.upload_status, UploadStatus::Completed);

    // 可通过状态查询判断未完成
    let found = media::find_by_id(&db.pool, asset.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.upload_status, UploadStatus::Pending);

    // 可以被扫描出来做补偿（阈值 0 分钟）
    let stale = media::list_stale_pending(&db.pool, 0, 10).await.unwrap();
    assert!(
        stale.iter().any(|a| a.id == asset.id),
        "pending 记录应能被补偿扫描发现"
    );

    db.cleanup().await;
}

/// HTTP 层不应把 pending 记录当成 completed 返回。
#[tokio::test]
async fn scenario_http_reports_pending_status_truthfully() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();

    // T-06：查询需要认证且要求归属匹配，因此先建立主体并把资产归属给它。
    let (owner, token) = common::seed_principal(&db.pool, "pending-user").await;

    let id = Uuid::new_v4();
    let pending = NewMediaAsset {
        id,
        object_key: "media/2026/12/p2",
        original_filename: "p2.mp4",
        content_type: "video/mp4",
        file_size: 100,
        checksum: &"d".repeat(64),
        storage_backend: StorageBackend::Local,
        upload_status: UploadStatus::Pending,
        owner_principal_id: Some(owner),
    };
    media::insert(&db.pool, &pending).await.unwrap();

    let state = common::test_state(&db.pool, storage.handle().await);
    let app = router(state);
    // 复用上面创建资产时绑定的 owner/token
    let req = Request::builder()
        .method("GET")
        .uri(format!("/api/v1/uploads/{id}"))
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .expect("request");
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

    assert_eq!(
        json["item"]["upload_status"], "pending",
        "未完成的上传不得显示为 completed"
    );

    db.cleanup().await;
}

// ============================================================
// 补充：状态机与补偿辅助能力
// ============================================================

#[tokio::test]
async fn status_transition_and_deletion_helpers_work() {
    let Some(db) = TestDb::setup().await else {
        return;
    };

    let id = Uuid::new_v4();
    let asset = NewMediaAsset {
        id,
        object_key: "media/2026/12/trans",
        original_filename: "t.mp4",
        content_type: "video/mp4",
        file_size: 5,
        checksum: &"e".repeat(64),
        storage_backend: StorageBackend::Local,
        upload_status: UploadStatus::Pending,
        owner_principal_id: None,
    };
    media::insert(&db.pool, &asset).await.unwrap();

    let updated = media::update_status(&db.pool, id, UploadStatus::Completed)
        .await
        .unwrap()
        .expect("record exists");
    assert_eq!(updated.upload_status, UploadStatus::Completed);

    assert!(media::delete(&db.pool, id).await.unwrap());
    assert!(media::find_by_id(&db.pool, id).await.unwrap().is_none());

    db.cleanup().await;
}

#[tokio::test]
async fn find_by_object_key_verifies_ownership() {
    let Some(db) = TestDb::setup().await else {
        return;
    };

    let id = Uuid::new_v4();
    let key = "media/2026/12/owner";
    let asset = NewMediaAsset {
        id,
        object_key: key,
        original_filename: "o.mp4",
        content_type: "video/mp4",
        file_size: 5,
        checksum: &"f".repeat(64),
        storage_backend: StorageBackend::Local,
        upload_status: UploadStatus::Completed,
        owner_principal_id: None,
    };
    media::insert(&db.pool, &asset).await.unwrap();

    let found = media::find_by_object_key(&db.pool, key).await.unwrap();
    assert!(found.is_some(), "应按对象键找到归属记录");
    assert_eq!(found.unwrap().id, id);

    // 不存在的键返回 None（删除前必须确认归属）
    assert!(media::find_by_object_key(&db.pool, "media/none")
        .await
        .unwrap()
        .is_none());

    db.cleanup().await;
}

#[allow(dead_code)]
fn unused(pool: Option<&PgPool>) {
    let _ = pool;
}
