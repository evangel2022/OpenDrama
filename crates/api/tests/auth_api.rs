//! 上传认证验收测试（T-06）。
//!
//! 覆盖任务书要求的全部认证规则：
//! - 缺少凭据被拒绝；
//! - 无效令牌被拒绝；
//! - 认证服务未配置时**默认拒绝**（不是静默放行）；
//! - 用户不得访问他人上传记录；
//! - 上传与状态查询使用一致的授权规则；
//! - 令牌明文不落库。

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{seed_principal, test_state, TestDb, TestStorage};
use http_body_util::BodyExt;
use opendrama_api::router;
use serde_json::Value;
use tower::ServiceExt;
use uuid::Uuid;

const BOUNDARY: &str = "----od-t06-boundary";

/// 构造最小的有效 mp4 multipart 请求体。
fn multipart_mp4(filename: &str, data: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(format!("--{BOUNDARY}\r\n").as_bytes());
    body.extend_from_slice(
        format!("Content-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\n")
            .as_bytes(),
    );
    body.extend_from_slice(b"Content-Type: video/mp4\r\n\r\n");
    body.extend_from_slice(data);
    body.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    body
}

/// 一个带合法 ftyp box 的最小 mp4 负载。
fn fake_mp4(len: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(len.max(16));
    v.extend_from_slice(&[0x00, 0x00, 0x00, 0x18]);
    v.extend_from_slice(b"ftypisom");
    v.extend_from_slice(&[0x00, 0x00, 0x02, 0x00]);
    v.extend_from_slice(b"isomiso2");
    while v.len() < len.max(16) {
        v.push(0);
    }
    v
}

async fn read_response(app: axum::Router, req: Request<Body>) -> (StatusCode, Value) {
    let resp = app.oneshot(req).await.expect("respond");
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, json)
}

/// 发送上传请求，`token = None` 表示不带凭据。
async fn upload(
    app: axum::Router,
    token: Option<&str>,
    filename: &str,
    data: &[u8],
) -> (StatusCode, Value) {
    let body = multipart_mp4(filename, data);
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
    let req = builder.body(Body::from(body)).expect("request");
    read_response(app, req).await
}

async fn get(app: axum::Router, token: Option<&str>, uri: &str) -> (StatusCode, Value) {
    let mut builder = Request::builder().method("GET").uri(uri);
    if let Some(t) = token {
        builder = builder.header("authorization", format!("Bearer {t}"));
    }
    let req = builder.body(Body::empty()).expect("request");
    read_response(app, req).await
}

// ---------------------------------------------------------------------------
// 1. 缺少凭据 → 拒绝
// ---------------------------------------------------------------------------

#[tokio::test]
async fn upload_without_credentials_is_rejected() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let app = router(test_state(&db.pool, storage.handle().await));

    let (status, json) = upload(app, None, "a.mp4", &fake_mp4(64)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(json["error"]["code"], "unauthorized");

    db.cleanup().await;
}

#[tokio::test]
async fn get_upload_without_credentials_is_rejected() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let app = router(test_state(&db.pool, storage.handle().await));

    let (status, _) = get(app, None, &format!("/api/v1/uploads/{}", Uuid::new_v4())).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    db.cleanup().await;
}

// ---------------------------------------------------------------------------
// 2. 无效令牌 → 拒绝
// ---------------------------------------------------------------------------

#[tokio::test]
async fn upload_with_invalid_token_is_rejected() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let app = router(test_state(&db.pool, storage.handle().await));

    // 形态合法但库中不存在
    let bogus = format!("odd_{}", "a".repeat(64));
    let (status, json) = upload(app, Some(&bogus), "a.mp4", &fake_mp4(64)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(json["error"]["code"], "unauthorized");
    // 不得泄漏"令牌存在/不存在"的差异
    assert!(!json.to_string().contains("not found"));

    db.cleanup().await;
}

#[tokio::test]
async fn malformed_authorization_header_is_rejected() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let state = test_state(&db.pool, storage.handle().await);
    let app = router(state);

    // 非 Bearer scheme
    let req = Request::builder()
        .method("GET")
        .uri("/api/v1/uploads/x")
        .header("authorization", "Basic dXNlcjpwYXNz")
        .body(Body::empty())
        .unwrap();
    let (status, _) = read_response(app, req).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    db.cleanup().await;
}

#[tokio::test]
async fn too_short_token_is_rejected() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let app = router(test_state(&db.pool, storage.handle().await));

    let (status, _) = upload(app, Some("short"), "a.mp4", &fake_mp4(64)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    db.cleanup().await;
}

// ---------------------------------------------------------------------------
// 3. 认证未配置 → 默认拒绝（不是静默开放）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unconfigured_auth_denies_by_default() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    // 显式构造"未启用认证"的状态
    let state = common::test_state_no_auth(&db.pool, storage.handle().await);
    assert!(!state.auth_enabled(), "前置条件：认证未启用");
    let app = router(state);

    let (status, json) = upload(app, None, "a.mp4", &fake_mp4(64)).await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "认证未配置时必须拒绝，而不是放行"
    );
    assert_eq!(json["error"]["code"], "auth_not_configured");

    db.cleanup().await;
}

// ---------------------------------------------------------------------------
// 4. 归属隔离
// ---------------------------------------------------------------------------

#[tokio::test]
async fn user_cannot_read_another_users_upload() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();

    let (_alice_id, alice_token) = seed_principal(&db.pool, "alice").await;
    let (_bob_id, bob_token) = seed_principal(&db.pool, "bob").await;

    // alice 上传
    let app = router(test_state(&db.pool, storage.handle().await));
    let (status, created) = upload(app, Some(&alice_token), "a.mp4", &fake_mp4(64)).await;
    assert_eq!(status, StatusCode::OK, "alice 应能上传: {created:?}");
    let asset_id = created["item"]["id"].as_str().unwrap().to_string();

    // alice 能读自己的
    let app = router(test_state(&db.pool, storage.handle().await));
    let (status, _) = get(
        app,
        Some(&alice_token),
        &format!("/api/v1/uploads/{asset_id}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // bob 不能读 alice 的
    let app = router(test_state(&db.pool, storage.handle().await));
    let (status, json) = get(
        app,
        Some(&bob_token),
        &format!("/api/v1/uploads/{asset_id}"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "用户不得访问他人上传记录: {json:?}"
    );

    db.cleanup().await;
}

#[tokio::test]
async fn upload_records_owner_principal() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let (alice_id, alice_token) = seed_principal(&db.pool, "alice").await;

    let app = router(test_state(&db.pool, storage.handle().await));
    let (status, created) = upload(app, Some(&alice_token), "a.mp4", &fake_mp4(64)).await;
    assert_eq!(status, StatusCode::OK, "{created:?}");
    let asset_id = Uuid::parse_str(created["item"]["id"].as_str().unwrap()).unwrap();

    let owner = opendrama_api::db::principal::asset_owner(&db.pool, asset_id)
        .await
        .expect("query owner");
    assert_eq!(owner, Some(alice_id), "上传记录必须写入归属主体");

    db.cleanup().await;
}

// ---------------------------------------------------------------------------
// 5. 上传与查询使用一致的授权规则
// ---------------------------------------------------------------------------

#[tokio::test]
async fn upload_and_query_share_the_same_auth_rule() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let (_pid, token) = seed_principal(&db.pool, "same-rule-user").await;

    let app = router(test_state(&db.pool, storage.handle().await));
    let (status, created) = upload(app, Some(&token), "a.mp4", &fake_mp4(64)).await;
    assert_eq!(status, StatusCode::OK);
    let asset_id = created["item"]["id"].as_str().unwrap().to_string();

    // 同令牌 → 两者都成功
    let app = router(test_state(&db.pool, storage.handle().await));
    let (s1, _) = get(app, Some(&token), &format!("/api/v1/uploads/{asset_id}")).await;
    assert_eq!(s1, StatusCode::OK);

    // 无令牌 → 两者都 401
    let app = router(test_state(&db.pool, storage.handle().await));
    let (s2, _) = upload(app, None, "b.mp4", &fake_mp4(64)).await;
    assert_eq!(s2, StatusCode::UNAUTHORIZED);

    let app = router(test_state(&db.pool, storage.handle().await));
    let (s3, _) = get(app, None, &format!("/api/v1/uploads/{asset_id}")).await;
    assert_eq!(s3, StatusCode::UNAUTHORIZED);

    db.cleanup().await;
}

// ---------------------------------------------------------------------------
// 6. 令牌明文不落库
// ---------------------------------------------------------------------------

#[tokio::test]
async fn plaintext_token_is_never_persisted() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let (_pid, token) = seed_principal(&db.pool, "leak-check").await;

    // 数据库中不应存在明文令牌
    let hits: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM api_token WHERE token_hash = $1 OR token_hash LIKE $2",
    )
    .bind(&token)
    .bind(format!("%{}%", &token[..token.len().min(20)]))
    .fetch_one(&db.pool)
    .await
    .expect("query");
    assert_eq!(hits, 0, "令牌明文不得出现在数据库中");

    // 但哈希应当存在
    let hash = opendrama_domain::hash_token(&token);
    let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM api_token WHERE token_hash = $1")
        .bind(&hash)
        .fetch_one(&db.pool)
        .await
        .expect("query");
    assert_eq!(stored, 1, "令牌哈希应当存在");

    db.cleanup().await;
}

#[tokio::test]
async fn revoked_token_stops_working() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let (pid, token) = seed_principal(&db.pool, "revokable").await;

    let app = router(test_state(&db.pool, storage.handle().await));
    let (before, _) = upload(app, Some(&token), "a.mp4", &fake_mp4(64)).await;
    assert_eq!(before, StatusCode::OK);

    opendrama_api::db::principal::revoke_tokens(&db.pool, opendrama_domain::PrincipalId(pid))
        .await
        .expect("revoke");

    let app = router(test_state(&db.pool, storage.handle().await));
    let (after, _) = upload(app, Some(&token), "b.mp4", &fake_mp4(64)).await;
    assert_eq!(after, StatusCode::UNAUTHORIZED, "撤销后令牌必须失效");

    db.cleanup().await;
}

#[tokio::test]
async fn disabled_principal_is_rejected() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let (pid, token) = seed_principal(&db.pool, "disabled-user").await;

    sqlx::query("UPDATE principal SET disabled = true WHERE id = $1")
        .bind(pid)
        .execute(&db.pool)
        .await
        .expect("disable");

    let app = router(test_state(&db.pool, storage.handle().await));
    let (status, _) = upload(app, Some(&token), "a.mp4", &fake_mp4(64)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "禁用的主体必须被拒绝");

    db.cleanup().await;
}
