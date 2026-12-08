//! 上传 API 集成测试。
//!
//! 覆盖正常/异常上传、安全校验、数据一致性（补偿）、元数据查询。
//! 每个用例使用独立 schema + 独立临时存储目录。

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{TestDb, TestStorage};
use http_body_util::BodyExt;
use opendrama_api::{router, StorageHandle};
use serde_json::Value;
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

const BOUNDARY: &str = "----opendrama-test-boundary";

/// 每个测试使用**独立 schema**，因此主体也必须按测试创建（不能跨测试缓存）。
async fn test_principal(pool: &PgPool) -> (uuid::Uuid, String) {
    common::seed_principal(pool, "t03-test-user").await
}

/// 构造 multipart 表单体。
fn multipart_body(filename: &str, content_type: Option<&str>, data: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(format!("--{BOUNDARY}\r\n").as_bytes());
    let ct = content_type.unwrap_or("application/octet-stream");
    body.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\n\
             Content-Type: {ct}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(data);
    body.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    body
}

/// 发送 multipart 上传请求（自动创建并绑定一个测试主体）。
async fn upload_with(
    pool: &PgPool,
    storage: StorageHandle,
    filename: &str,
    content_type: Option<&str>,
    data: &[u8],
) -> (StatusCode, Value) {
    let (_token, status_json) = upload_with_auth(pool, storage, filename, content_type, data).await;
    status_json
}

/// 发送 multipart 上传请求，并返回**发起上传的主体令牌**。
async fn upload_with_auth(
    pool: &PgPool,
    storage: StorageHandle,
    filename: &str,
    content_type: Option<&str>,
    data: &[u8],
) -> (String, (StatusCode, Value)) {
    let state = common::test_state(pool, storage);
    let app = router(state);
    let (_pid, token) = test_principal(pool).await;
    let resp = send_upload_authed(app, filename, content_type, data, Some(&token)).await;
    (token, resp)
}

/// 发送 multipart 上传请求，可选携带 bearer 令牌。
async fn send_upload_authed(
    app: axum::Router,
    filename: &str,
    content_type: Option<&str>,
    data: &[u8],
    token: Option<&str>,
) -> (StatusCode, Value) {
    let body = multipart_body(filename, content_type, data);
    let mut builder = Request::builder()
        .method("POST")
        .uri("/api/v1/uploads")
        .header(
            "content-type",
            format!("multipart/form-data; boundary={BOUNDARY}"),
        );
    if let Some(t) = token {
        builder = builder.header("authorization", format!("Bearer {t}"));
    }
    let req = builder.body(Body::from(body)).expect("valid request");

    read_response(app, req).await
}

async fn read_response(app: axum::Router, req: Request<Body>) -> (StatusCode, Value) {
    let resp = app.oneshot(req).await.expect("router responds");
    let status = resp.status();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .expect("body collectable")
        .to_bytes();
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, json)
}

/// GET 请求辅助。
async fn get_json(pool: &PgPool, storage: StorageHandle, uri: &str) -> (StatusCode, Value) {
    let (_pid, token) = test_principal(pool).await;
    get_json_as(pool, storage, uri, &token).await
}

/// GET 请求辅助（指定令牌）。
async fn get_json_as(
    pool: &PgPool,
    storage: StorageHandle,
    uri: &str,
    token: &str,
) -> (StatusCode, Value) {
    let state = common::test_state(pool, storage);
    let app = router(state);
    let req = Request::builder()
        .method("GET")
        .uri(uri)
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .expect("valid request");
    read_response(app, req).await
}

/// 一个最小的合法 MP4 头部（含 ftyp 魔数），足以通过内容嗅探。
fn fake_mp4(payload_len: usize) -> Vec<u8> {
    let mut v = vec![0u8, 0, 0, 0x18]; // size
    v.extend_from_slice(b"ftypisom");
    v.extend(std::iter::repeat_n(0u8, payload_len));
    v
}

#[tokio::test]
async fn upload_succeeds_and_persists_metadata() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let data = fake_mp4(1024);

    let (status, json) = upload_with(
        &db.pool,
        storage.handle().await,
        "我的短剧 第1集.mp4",
        Some("video/mp4"),
        &data,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "上传应成功: {json}");
    let item = &json["item"];
    assert_eq!(item["original_filename"], "我的短剧 第1集.mp4");
    assert_eq!(item["content_type"], "video/mp4");
    assert_eq!(item["file_size"], data.len());
    assert_eq!(item["upload_status"], "completed");
    assert_eq!(item["storage_backend"], "local");
    // checksum 必须是 64 位小写十六进制
    let checksum = item["checksum"].as_str().unwrap();
    assert_eq!(checksum.len(), 64);
    assert!(checksum
        .chars()
        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    // object_key 由服务端生成，不应包含原始文件名
    let key = item["object_key"].as_str().unwrap();
    assert!(key.starts_with("media/"), "对象键应带服务端前缀: {key}");
    assert!(!key.contains("第1集"), "对象键不得包含原始文件名: {key}");

    // 数据库中确实存在记录
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_asset")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 1);

    db.cleanup().await;
}

#[tokio::test]
async fn checksum_matches_sha256_of_content() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let data = fake_mp4(64);

    let (_, json) = upload_with(
        &db.pool,
        storage.handle().await,
        "a.mp4",
        Some("video/mp4"),
        &data,
    )
    .await;

    let expected = opendrama_api::storage::sha256_hex(&data);
    assert_eq!(
        json["item"]["checksum"], expected,
        "checksum 必须等于内容 SHA-256"
    );

    db.cleanup().await;
}

#[tokio::test]
async fn empty_file_is_rejected() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();

    let (status, json) = upload_with(
        &db.pool,
        storage.handle().await,
        "empty.mp4",
        Some("video/mp4"),
        &[],
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json["error"]["code"], "bad_request");

    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_asset")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 0, "空文件不得产生记录");

    db.cleanup().await;
}

#[tokio::test]
async fn oversized_file_is_rejected() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();

    // 略超上限：使用伪造尺寸避免真的分配 256MiB+
    let over = vec![0u8; opendrama_api::routes::upload::max_upload_bytes() + 1];
    let (status, json) = upload_with(
        &db.pool,
        storage.handle().await,
        "big.mp4",
        Some("video/mp4"),
        &over,
    )
    .await;

    // 可能因 body 上限先被 axum 拦截（413），或由业务校验拒绝（400）。
    assert!(
        status == StatusCode::PAYLOAD_TOO_LARGE || status == StatusCode::BAD_REQUEST,
        "超限文件必须被拒绝，实际: {status} {json}"
    );

    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_asset")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);

    db.cleanup().await;
}

#[tokio::test]
async fn filename_with_path_is_normalized() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();

    let (status, json) = upload_with(
        &db.pool,
        storage.handle().await,
        "../../../etc/passwd.mp4",
        Some("video/mp4"),
        &fake_mp4(16),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    let name = json["item"]["original_filename"].as_str().unwrap();
    assert_eq!(name, "passwd.mp4", "目录成分必须被剥离");
    assert!(!name.contains(".."));
    assert!(!name.contains('/'));

    db.cleanup().await;
}

#[tokio::test]
async fn windows_path_filename_is_normalized() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();

    let (status, json) = upload_with(
        &db.pool,
        storage.handle().await,
        "C:\\Windows\\System32\\evil.mp4",
        Some("video/mp4"),
        &fake_mp4(16),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["item"]["original_filename"], "evil.mp4");

    db.cleanup().await;
}

#[tokio::test]
async fn empty_filename_is_rejected() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();

    let (status, json) = upload_with(
        &db.pool,
        storage.handle().await,
        "",
        Some("video/mp4"),
        &fake_mp4(16),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json["error"]["code"], "bad_request");

    db.cleanup().await;
}

#[tokio::test]
async fn fake_mime_type_is_not_trusted() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();

    // 声明为 video/mp4，但内容是 PNG 魔数：应被判为 image/png（仍属白名单）
    let png = [0x89u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3, 4];
    let (status, json) = upload_with(
        &db.pool,
        storage.handle().await,
        "fake.mp4",
        Some("video/mp4"),
        &png,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(
        json["item"]["content_type"], "image/png",
        "应以内容魔数为准，而不是客户端声明的类型"
    );

    db.cleanup().await;
}

#[tokio::test]
async fn disallowed_content_type_is_rejected() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();

    // 文本内容 + 文本类型：不在白名单
    let (status, json) = upload_with(
        &db.pool,
        storage.handle().await,
        "notes.txt",
        Some("text/plain"),
        b"just some text",
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json["error"]["code"], "bad_request");

    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_asset")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);

    db.cleanup().await;
}

#[tokio::test]
async fn executable_content_is_rejected() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();

    // Windows PE 头伪装成 mp4
    let mut pe = vec![b'M', b'Z'];
    pe.extend(vec![0u8; 64]);
    let (status, json) = upload_with(
        &db.pool,
        storage.handle().await,
        "harmless.mp4",
        Some("video/mp4"),
        &pe,
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json["error"]["code"], "bad_request");
    assert!(json["error"]["message"]
        .as_str()
        .unwrap()
        .contains("executable"));

    db.cleanup().await;
}

#[tokio::test]
async fn shebang_script_is_rejected() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();

    let (status, _) = upload_with(
        &db.pool,
        storage.handle().await,
        "script.mp4",
        Some("video/mp4"),
        b"#!/bin/sh\nrm -rf /\n",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    db.cleanup().await;
}

#[tokio::test]
async fn missing_file_part_is_rejected() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let state = common::test_state(&db.pool, storage.handle().await);
    let app = router(state);
    let (_pid, token) = test_principal(&db.pool).await;

    // 只有其他字段，没有 file
    let body = format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"title\"\r\n\r\nhello\r\n--{BOUNDARY}--\r\n"
    );
    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/uploads")
        .header(
            "content-type",
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(body))
        .expect("request");

    let (status, json) = read_response(app, req).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json["error"]["code"], "bad_request");

    db.cleanup().await;
}

#[tokio::test]
async fn duplicate_uploads_create_distinct_assets() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let data = fake_mp4(128);

    let (s1, j1) = upload_with(
        &db.pool,
        storage.handle().await,
        "same.mp4",
        Some("video/mp4"),
        &data,
    )
    .await;
    let (s2, j2) = upload_with(
        &db.pool,
        storage.handle().await,
        "same.mp4",
        Some("video/mp4"),
        &data,
    )
    .await;

    assert_eq!(s1, StatusCode::OK);
    assert_eq!(s2, StatusCode::OK);
    // 相同内容、相同文件名，但必须是两个不同的资产与对象键
    assert_ne!(j1["item"]["id"], j2["item"]["id"]);
    assert_ne!(j1["item"]["object_key"], j2["item"]["object_key"]);
    // 内容摘要相同
    assert_eq!(j1["item"]["checksum"], j2["item"]["checksum"]);

    db.cleanup().await;
}

#[tokio::test]
async fn get_asset_returns_metadata() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let data = fake_mp4(32);

    let (token, (_status_up, created)) = upload_with_auth(
        &db.pool,
        storage.handle().await,
        "drama.mp4",
        Some("video/mp4"),
        &data,
    )
    .await;
    let id = created["item"]["id"].as_str().unwrap().to_string();

    // 用**发起上传的同一主体**查询
    let (status, json) = get_json_as(
        &db.pool,
        storage.handle().await,
        &format!("/api/v1/uploads/{id}"),
        &token,
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["item"]["id"], id);
    assert_eq!(json["item"]["original_filename"], "drama.mp4");
    assert_eq!(json["item"]["file_size"], data.len());
    assert_eq!(json["item"]["upload_status"], "completed");

    db.cleanup().await;
}

#[tokio::test]
async fn get_missing_asset_returns_404() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let missing = Uuid::new_v4();

    let (status, json) = get_json(
        &db.pool,
        storage.handle().await,
        &format!("/api/v1/uploads/{missing}"),
    )
    .await;

    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(json["error"]["code"], "not_found");

    db.cleanup().await;
}

#[tokio::test]
async fn get_invalid_id_returns_400() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();

    let (status, json) = get_json(
        &db.pool,
        storage.handle().await,
        "/api/v1/uploads/not-a-uuid",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json["error"]["code"], "bad_request");

    db.cleanup().await;
}

#[tokio::test]
async fn response_does_not_leak_host_paths() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let root_str = storage.root.to_string_lossy().to_string();

    let (_, json) = upload_with(
        &db.pool,
        storage.handle().await,
        "x.mp4",
        Some("video/mp4"),
        &fake_mp4(8),
    )
    .await;

    let serialized = serde_json::to_string(&json).unwrap();
    assert!(
        !serialized.contains(&root_str),
        "响应不得包含宿主机绝对路径: {serialized}"
    );
    assert!(!serialized.contains("C:\\\\"));
    assert!(!serialized.contains("AppData"));

    db.cleanup().await;
}

#[tokio::test]
async fn storage_failure_produces_no_record() {
    let Some(db) = TestDb::setup().await else {
        return;
    };

    // 用一个具体的对象键指向一个"父级是文件"的路径，使写入必然失败。
    // 具体做法：在存储根下创建一个名为 `media` 的**普通文件**，
    // 而所有生成的键都以 `media/...` 开头，因此无法在其下建立目录。
    let bad_root = std::env::temp_dir().join(format!("od-bad-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&bad_root).unwrap();
    std::fs::write(bad_root.join("media"), b"i am a file, not a directory").unwrap();

    let local = opendrama_api::storage::LocalStorage::new(&bad_root)
        .await
        .expect("init");
    let storage = StorageHandle::local(local);

    let (status, json) = upload_with(
        &db.pool,
        storage,
        "fail.mp4",
        Some("video/mp4"),
        &fake_mp4(16),
    )
    .await;

    assert!(
        status.is_server_error(),
        "存储失败应返回 5xx，实际 {status} {json}"
    );
    assert_eq!(json["error"]["code"], "storage_error");

    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_asset")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 0, "文件写入失败不得产生成功记录");

    let _ = std::fs::remove_dir_all(&bad_root);
    db.cleanup().await;
}
