//! 媒体处理状态查询 API 的集成测试。
//!
//! 覆盖任务书 §11 第 16 项（API 状态查询）与 §12（READY 硬性规则）。

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{TestDb, TestStorage};
use http_body_util::BodyExt;
use opendrama_api::router;
use opendrama_domain::{ArtifactKind, ArtifactOrigin, ObjectKey, TaskFailure};
use opendrama_media::{
    claim_task, commit_task_with_artifacts, create_hls_task, fail_task, PendingArtifact,
};
use serde_json::Value;
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

async fn get_json(db: &TestDb, storage: &TestStorage, uri: &str) -> (StatusCode, Value) {
    get_json_as(db, storage, uri, None).await
}

/// GET 请求辅助（可携带令牌）。
async fn get_json_as(
    db: &TestDb,
    storage: &TestStorage,
    uri: &str,
    token: Option<&str>,
) -> (StatusCode, Value) {
    let state = common::test_state(&db.pool, storage.handle().await);
    let app = router(state);
    let mut builder = Request::builder().method("GET").uri(uri);
    if let Some(t) = token {
        builder = builder.header("authorization", format!("Bearer {t}"));
    }
    let req = builder.body(Body::empty()).expect("request");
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

/// 创建媒体资产，返回 `(asset_id, owner_token)`。
///
/// T-06 之后，查询接口需要认证且要求归属匹配，因此测试必须同时拿到令牌。
async fn seed_asset(pool: &PgPool) -> Uuid {
    seed_asset_owned(pool).await.0
}

async fn seed_asset_owned(pool: &PgPool) -> (Uuid, String) {
    let (owner, token) = common::seed_principal(pool, "media-api-test-user").await;
    let id = Uuid::new_v4();
    sqlx::query(
        r#"INSERT INTO media_asset
               (id, object_key, original_filename, content_type, file_size, checksum,
                storage_backend, upload_status, owner_principal_id)
           VALUES ($1, $2, 'a.mp4', 'video/mp4', 1000, $3, 'local', 'completed', $4)"#,
    )
    .bind(id)
    .bind(format!("media/2026/12/{}", Uuid::new_v4().simple()))
    .bind("a".repeat(64))
    .bind(owner)
    .execute(pool)
    .await
    .expect("seed");
    (id, token)
}

fn artifact(name: &str, kind: ArtifactKind) -> PendingArtifact {
    PendingArtifact {
        object_key: ObjectKey::parse(&format!("hls/{}/{}", Uuid::new_v4(), name)).unwrap(),
        kind,
        content_type: "application/vnd.apple.mpegurl".into(),
        byte_size: 100,
    }
}

#[tokio::test]
async fn media_without_task_is_not_scheduled() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let asset = seed_asset(&db.pool).await;

    let (status, json) = get_json(&db, &storage, &format!("/api/v1/media/{asset}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["item"]["processing_status"], "not_scheduled");
    assert_eq!(json["item"]["ready"], false);
    assert_eq!(json["item"]["artifact_count"], 0);

    db.cleanup().await;
}

#[tokio::test]
async fn media_with_pending_task_reports_queued() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let asset = seed_asset(&db.pool).await;
    create_hls_task(&db.pool, asset, 3).await.unwrap();

    let (status, json) =
        get_json(&db, &storage, &format!("/api/v1/media/{asset}/processing")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["processing_status"], "queued");
    assert_eq!(json["ready"], false);
    assert_eq!(json["attempt_count"], 0);

    db.cleanup().await;
}

#[tokio::test]
async fn media_processing_reports_processing() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let asset = seed_asset(&db.pool).await;
    create_hls_task(&db.pool, asset, 3).await.unwrap();
    claim_task(&db.pool, "w1", 300).await.unwrap().unwrap();

    let (_, json) = get_json(&db, &storage, &format!("/api/v1/media/{asset}/processing")).await;
    assert_eq!(json["processing_status"], "processing");
    assert_eq!(json["ready"], false);
    assert_eq!(json["attempt_count"], 1);

    db.cleanup().await;
}

#[tokio::test]
async fn failed_task_reports_failed_with_error() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let asset = seed_asset(&db.pool).await;
    let (task, _) = create_hls_task(&db.pool, asset, 3).await.unwrap();
    claim_task(&db.pool, "w1", 300).await.unwrap().unwrap();
    fail_task(
        &db.pool,
        task.id,
        "w1",
        &TaskFailure::new("processor_unavailable", "ffmpeg not available"),
    )
    .await
    .unwrap();

    let (status, json) = get_json(&db, &storage, &format!("/api/v1/media/{asset}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["item"]["processing_status"], "failed");
    assert_eq!(json["item"]["ready"], false);
    assert_eq!(json["item"]["last_error"]["code"], "processor_unavailable");

    db.cleanup().await;
}

/// **§12 核心测试：Mock 产物不得使资产进入 READY。**
#[tokio::test]
async fn mock_artifacts_never_produce_ready() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let asset = seed_asset(&db.pool).await;
    let (task, _) = create_hls_task(&db.pool, asset, 3).await.unwrap();
    claim_task(&db.pool, "w1", 300).await.unwrap().unwrap();

    // 任务完成，但产物来源是 mock
    commit_task_with_artifacts(
        &db.pool,
        task.id,
        asset,
        "w1",
        &[
            artifact("master.m3u8", ArtifactKind::HlsMasterPlaylist),
            artifact("seg_00000.ts", ArtifactKind::HlsSegment),
        ],
        ArtifactOrigin::Mock,
    )
    .await
    .unwrap();

    let (status, json) = get_json(&db, &storage, &format!("/api/v1/media/{asset}")).await;
    assert_eq!(status, StatusCode::OK, "body={json}");
    assert_eq!(json["item"]["upload_status"], "completed");
    assert_eq!(
        json["item"]["processing_status"], "processing",
        "任务 completed 但只有 mock 产物，绝不能是 ready"
    );
    assert_eq!(json["item"]["ready"], false);
    assert_eq!(json["item"]["artifact_count"], 2);
    assert_eq!(
        json["item"]["publishable_artifact_count"], 0,
        "mock 产物不计入可发布数量"
    );
    assert!(
        json["item"].get("hls_master_playlist_key").is_none(),
        "mock 产物不得提供播放列表键"
    );

    db.cleanup().await;
}

/// 真实来源产物才可使资产 READY。
#[tokio::test]
async fn real_artifacts_produce_ready() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let asset = seed_asset(&db.pool).await;
    let (task, _) = create_hls_task(&db.pool, asset, 3).await.unwrap();
    claim_task(&db.pool, "w1", 300).await.unwrap().unwrap();

    commit_task_with_artifacts(
        &db.pool,
        task.id,
        asset,
        "w1",
        &[
            artifact("master.m3u8", ArtifactKind::HlsMasterPlaylist),
            artifact("seg_00000.ts", ArtifactKind::HlsSegment),
        ],
        ArtifactOrigin::Real,
    )
    .await
    .unwrap();

    let (status, json) = get_json(&db, &storage, &format!("/api/v1/media/{asset}")).await;
    assert_eq!(status, StatusCode::OK, "body={json}");
    assert_eq!(json["item"]["processing_status"], "ready");
    assert_eq!(json["item"]["ready"], true);
    assert_eq!(json["item"]["publishable_artifact_count"], 2);
    assert!(json["item"]["hls_master_playlist_key"].is_string());

    db.cleanup().await;
}

#[tokio::test]
async fn media_not_found_returns_404() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let missing = Uuid::new_v4();

    let (status, json) = get_json(&db, &storage, &format!("/api/v1/media/{missing}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(json["error"]["code"], "not_found");

    let (status2, json2) = get_json(
        &db,
        &storage,
        &format!("/api/v1/media/{missing}/processing"),
    )
    .await;
    assert_eq!(status2, StatusCode::NOT_FOUND);
    assert_eq!(json2["error"]["code"], "not_found");

    db.cleanup().await;
}

#[tokio::test]
async fn invalid_uuid_returns_400() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();

    let (status, json) = get_json(&db, &storage, "/api/v1/media/not-a-uuid").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json["error"]["code"], "bad_request");

    db.cleanup().await;
}

/// 响应不得泄露宿主机路径或凭据。
#[tokio::test]
async fn response_does_not_leak_internal_details() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let asset = seed_asset(&db.pool).await;
    create_hls_task(&db.pool, asset, 3).await.unwrap();

    let (_, json) = get_json(&db, &storage, &format!("/api/v1/media/{asset}")).await;
    let s = serde_json::to_string(&json).unwrap();

    assert!(!s.contains("C:\\\\"), "不得含 Windows 绝对路径");
    assert!(!s.contains("AppData"));
    assert!(!s.contains("postgres://"), "不得含连接串");
    assert!(!s.contains("password"));
    assert!(!s.contains("secret"));
    assert!(!s.contains("worker_id"), "不得暴露内部 Worker 标识");

    db.cleanup().await;
}

#[tokio::test]
async fn processing_endpoint_includes_attempt_info() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let asset = seed_asset(&db.pool).await;
    let (task, _) = create_hls_task(&db.pool, asset, 5).await.unwrap();

    claim_task(&db.pool, "w1", 300).await.unwrap().unwrap();
    fail_task(
        &db.pool,
        task.id,
        "w1",
        &TaskFailure::new("artifact_write_failed", "io"),
    )
    .await
    .unwrap();

    let (_, json) = get_json(&db, &storage, &format!("/api/v1/media/{asset}/processing")).await;
    assert_eq!(json["processing_status"], "retry_wait");
    assert_eq!(json["attempt_count"], 1);
    assert_eq!(json["max_attempts"], 5);
    assert_eq!(json["task_status"], "retry_wait");
    assert_eq!(json["last_error"]["code"], "artifact_write_failed");

    db.cleanup().await;
}

#[tokio::test]
async fn upload_endpoint_still_works() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let (asset, token) = seed_asset_owned(&db.pool).await;

    // GET /api/v1/uploads/{id} 仍然可用（未回归）——需以归属主体身份查询
    let (status, json) = get_json_as(
        &db,
        &storage,
        &format!("/api/v1/uploads/{asset}"),
        Some(&token),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["item"]["id"], asset.to_string());

    // 且未认证访问必须被拒绝（T-06 强制）
    let (anon_status, _) = get_json(&db, &storage, &format!("/api/v1/uploads/{asset}")).await;
    assert_eq!(anon_status, StatusCode::UNAUTHORIZED);

    db.cleanup().await;
}
