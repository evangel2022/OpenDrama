//! 播放授权验收测试（T-05）。
//!
//! 覆盖任务书要求的全部授权规则：
//! - 未授权访问被拒绝；
//! - 有效授权可以播放；
//! - 过期授权失效；
//! - 跨媒体授权复用被拒绝；
//! - Playlist 与分片授权保持一致；
//! - 不得仅凭猜测的媒体 ID 获得播放权限；
//! - 路径穿越与越权路径被拒绝。

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{seed_principal, test_state, TestDb, TestStorage};
use http_body_util::BodyExt;
use opendrama_api::router;
use opendrama_domain::{ArtifactKind, ArtifactOrigin};
use opendrama_media::{commit_task_with_artifacts, PendingArtifact};
use serde_json::Value;
use tower::ServiceExt;
use uuid::Uuid;

const BOUNDARY: &str = "----od-t05-boundary";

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

fn fake_mp4(len: usize) -> Vec<u8> {
    let mut v = Vec::new();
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

async fn post_json(
    app: axum::Router,
    token: Option<&str>,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method("POST").uri(uri);
    if let Some(t) = token {
        builder = builder.header("authorization", format!("Bearer {t}"));
    }
    let payload = match body {
        Some(v) => {
            builder = builder.header("content-type", "application/json");
            serde_json::to_vec(&v).unwrap()
        }
        None => Vec::new(),
    };
    let req = builder.body(Body::from(payload)).expect("request");
    read_response(app, req).await
}

async fn upload_asset(db: &TestDb, storage: &TestStorage, token: &str) -> Uuid {
    let app = router(test_state(&db.pool, storage.handle().await));
    let body = multipart_mp4("movie.mp4", &fake_mp4(128));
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
    assert_eq!(status, StatusCode::OK, "upload failed: {json:?}");
    Uuid::parse_str(json["item"]["id"].as_str().unwrap()).unwrap()
}

/// 为资产写入真实（非 Mock）HLS 产物，使其可播放。
async fn publish_real_hls(db: &TestDb, storage: &opendrama_api::StorageHandle, asset: Uuid) {
    // 上传接口现在会自动创建一个 hls 任务（media_task_active_unique 约束保证
    // 每个资产同时只有一个活动任务）。若已存在活动任务则复用它，否则新建。
    let existing: Option<Uuid> = sqlx::query_scalar(
        r#"SELECT id FROM media_task
           WHERE media_asset_id = $1 AND task_type = 'hls'
             AND status IN ('pending','processing','retry_wait')
           LIMIT 1"#,
    )
    .bind(asset)
    .fetch_optional(&db.pool)
    .await
    .expect("query existing task");

    let task_id = match existing {
        Some(id) => {
            // 置为持租约的 processing 状态，模拟 Worker 正在处理
            sqlx::query(
                r#"UPDATE media_task
                      SET status = 'processing', attempt_count = 1,
                          worker_id = 'w-t05', lease_expires_at = now() + interval '5 minutes',
                          started_at = now(), updated_at = now()
                    WHERE id = $1"#,
            )
            .bind(id)
            .execute(&db.pool)
            .await
            .expect("activate existing task");
            id
        }
        None => {
            let id = Uuid::new_v4();
            sqlx::query(
                r#"INSERT INTO media_task
                     (id, media_asset_id, status, attempt_count, max_attempts,
                      worker_id, lease_expires_at, started_at, created_at, updated_at)
                   VALUES ($1, $2, 'processing', 1, 3,
                      'w-t05', now() + interval '5 minutes', now(), now(), now())"#,
            )
            .bind(id)
            .bind(asset)
            .execute(&db.pool)
            .await
            .expect("seed task");
            id
        }
    };

    let worker = "w-t05";

    // 产物对象键：hls/<asset_id>/<file>
    let mk = |name: &str| {
        opendrama_domain::ObjectKey::parse(&format!("hls/{asset}/{name}"))
            .expect("valid object key")
    };

    let master_body = b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000\nindex.m3u8\n".to_vec();
    let media_body = b"#EXTM3U\n#EXTINF:6.0,\nseg_00000.ts\n#EXT-X-ENDLIST\n".to_vec();
    let seg_body = vec![0x47u8; 188 * 4];

    let artifacts = vec![
        PendingArtifact {
            object_key: mk("master.m3u8"),
            kind: ArtifactKind::HlsMasterPlaylist,
            content_type: "application/vnd.apple.mpegurl".into(),
            byte_size: master_body.len() as u64,
        },
        PendingArtifact {
            object_key: mk("index.m3u8"),
            kind: ArtifactKind::HlsMediaPlaylist,
            content_type: "application/vnd.apple.mpegurl".into(),
            byte_size: media_body.len() as u64,
        },
        PendingArtifact {
            object_key: mk("seg_00000.ts"),
            kind: ArtifactKind::HlsSegment,
            content_type: "video/mp2t".into(),
            byte_size: seg_body.len() as u64,
        },
    ];

    // 真实写入对象存储：本地交付路径会读取字节，因此 fixture 必须落盘。
    for (name, ct, data) in [
        ("master.m3u8", "application/vnd.apple.mpegurl", &master_body),
        ("index.m3u8", "application/vnd.apple.mpegurl", &media_body),
        ("seg_00000.ts", "video/mp2t", &seg_body),
    ] {
        let key = mk(name);
        match storage.writer() {
            opendrama_api::storage::StoreWriter::Local(l) => l
                .put_bytes(&key, data, ct, false)
                .await
                .expect("write artifact object"),
            opendrama_api::storage::StoreWriter::S3(s) => s
                .put_bytes(&key, data, ct)
                .await
                .expect("write artifact object"),
        };
    }

    let committed = commit_task_with_artifacts(
        &db.pool,
        task_id,
        asset,
        worker,
        &artifacts,
        ArtifactOrigin::Real,
    )
    .await
    .expect("commit real artifacts");
    assert!(committed, "fencing 应通过");
}

// ---------------------------------------------------------------------------
// 1. 未授权访问被拒绝
// ---------------------------------------------------------------------------

#[tokio::test]
async fn issuing_grant_without_auth_is_rejected() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let asset = Uuid::new_v4();
    let app = router(test_state(&db.pool, storage.handle().await));

    let (status, _) = post_json(
        app,
        None,
        &format!("/api/v1/media/{asset}/playback-grant"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    db.cleanup().await;
}

#[tokio::test]
async fn playback_with_bogus_token_is_rejected() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let asset = Uuid::new_v4();
    let app = router(test_state(&db.pool, storage.handle().await));

    let bogus = format!("odp_{}", "b".repeat(64));
    let req = Request::builder()
        .method("GET")
        .uri(format!("/api/v1/playback/{bogus}/{asset}/master.m3u8"))
        .body(Body::empty())
        .unwrap();
    let (status, _) = read_response(app, req).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    db.cleanup().await;
}

// ---------------------------------------------------------------------------
// 2. 不得仅凭猜测的媒体 ID 获得播放权限
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cannot_get_grant_for_asset_you_do_not_own() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let (_alice, alice_token) = seed_principal(&db.pool, "alice").await;
    let (_bob, bob_token) = seed_principal(&db.pool, "bob").await;

    let asset = upload_asset(&db, &storage, &alice_token).await;
    publish_real_hls(&db, &storage.handle().await, asset).await;

    // bob 猜测 alice 的 asset id
    let app = router(test_state(&db.pool, storage.handle().await));
    let (status, json) = post_json(
        app,
        Some(&bob_token),
        &format!("/api/v1/media/{asset}/playback-grant"),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "不得仅凭媒体 ID 获取播放权限: {json:?}"
    );

    db.cleanup().await;
}

#[tokio::test]
async fn cannot_get_grant_for_random_asset_id() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let (_pid, token) = seed_principal(&db.pool, "guesser").await;

    let random = Uuid::new_v4();
    let app = router(test_state(&db.pool, storage.handle().await));
    let (status, _) = post_json(
        app,
        Some(&token),
        &format!("/api/v1/media/{random}/playback-grant"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    db.cleanup().await;
}

// ---------------------------------------------------------------------------
// 3. 有效授权可以播放 + 直链
// ---------------------------------------------------------------------------

#[tokio::test]
async fn owner_gets_grant_for_published_asset() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let (_pid, token) = seed_principal(&db.pool, "owner").await;

    let asset = upload_asset(&db, &storage, &token).await;
    publish_real_hls(&db, &storage.handle().await, asset).await;

    let app = router(test_state(&db.pool, storage.handle().await));
    let (status, json) = post_json(
        app,
        Some(&token),
        &format!("/api/v1/media/{asset}/playback-grant"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "签发失败: {json:?}");
    let issued = json["token"].as_str().unwrap().to_string();
    assert!(issued.starts_with("odp_"));
    assert!(json["ttl_seconds"].as_i64().unwrap() > 0);
}

#[tokio::test]
async fn grant_requires_publishable_artifacts() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let (_pid, token) = seed_principal(&db.pool, "no-artifacts").await;

    // 已上传但**尚未处理**（无产物）
    let asset = upload_asset(&db, &storage, &token).await;

    let app = router(test_state(&db.pool, storage.handle().await));
    let (status, _) = post_json(
        app,
        Some(&token),
        &format!("/api/v1/media/{asset}/playback-grant"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "无可播放产物时不得签发授权");

    db.cleanup().await;
}

#[tokio::test]
async fn local_backend_delivers_media_without_public_url() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let (_pid, token) = seed_principal(&db.pool, "local-backend").await;

    let asset = upload_asset(&db, &storage, &token).await;
    publish_real_hls(&db, &storage.handle().await, asset).await;

    let app = router(test_state(&db.pool, storage.handle().await));
    let (_, json) = post_json(
        app,
        Some(&token),
        &format!("/api/v1/media/{asset}/playback-grant"),
        None,
    )
    .await;
    let pb_token = json["token"].as_str().unwrap().to_string();

    // 本地后端：授权通过后由交付端点**受控返回字节**，
    // 不得返回 302 到公开 URL，也不得暴露本地文件路径。
    let app = router(test_state(&db.pool, storage.handle().await));
    let req = Request::builder()
        .method("GET")
        .uri(format!("/api/v1/playback/{pb_token}/{asset}/index.m3u8"))
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.expect("respond");

    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "本地后端应受控交付媒体内容，而不是报错"
    );
    assert!(
        resp.headers().get(axum::http::header::LOCATION).is_none(),
        "不得返回 302 重定向到公开 URL"
    );
    assert_eq!(
        resp.headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/vnd.apple.mpegurl"),
        "playlist 必须使用 HLS MIME 类型"
    );

    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.starts_with("#EXTM3U"), "应返回真实 playlist 内容");
    // 不暴露本地文件系统路径
    assert!(
        !text.contains("/home/") && !text.contains("\\home\\"),
        "响应不得暴露本地文件路径"
    );

    db.cleanup().await;
}

// ---------------------------------------------------------------------------
// 4. 过期授权失效
// ---------------------------------------------------------------------------

#[tokio::test]
async fn expired_grant_is_rejected() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let (_pid, token) = seed_principal(&db.pool, "expiry-user").await;

    let asset = upload_asset(&db, &storage, &token).await;
    publish_real_hls(&db, &storage.handle().await, asset).await;

    // 签发后立刻把过期时间改到过去
    let app = router(test_state(&db.pool, storage.handle().await));
    let (status, json) = post_json(
        app,
        Some(&token),
        &format!("/api/v1/media/{asset}/playback-grant"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let pb_token = json["token"].as_str().unwrap().to_string();

    let hash = opendrama_domain::hash_token(&pb_token);
    sqlx::query(
        "UPDATE playback_grant SET expires_at = now() - interval '1 minute' WHERE token_hash = $1",
    )
    .bind(&hash)
    .execute(&db.pool)
    .await
    .expect("expire grant");

    let app = router(test_state(&db.pool, storage.handle().await));
    let req = Request::builder()
        .method("GET")
        .uri(format!("/api/v1/playback/{pb_token}/{asset}/index.m3u8"))
        .body(Body::empty())
        .unwrap();
    let (status, json) = read_response(app, req).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "过期授权必须失效: {json:?}");

    db.cleanup().await;
}

#[tokio::test]
async fn revoked_grant_is_rejected() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let (_pid, token) = seed_principal(&db.pool, "revoke-user").await;

    let asset = upload_asset(&db, &storage, &token).await;
    publish_real_hls(&db, &storage.handle().await, asset).await;

    let app = router(test_state(&db.pool, storage.handle().await));
    let (_, json) = post_json(
        app,
        Some(&token),
        &format!("/api/v1/media/{asset}/playback-grant"),
        None,
    )
    .await;
    let pb_token = json["token"].as_str().unwrap().to_string();

    opendrama_api::db::playback::revoke_all_for_asset(&db.pool, asset)
        .await
        .expect("revoke");

    let app = router(test_state(&db.pool, storage.handle().await));
    let req = Request::builder()
        .method("GET")
        .uri(format!("/api/v1/playback/{pb_token}/{asset}/index.m3u8"))
        .body(Body::empty())
        .unwrap();
    let (status, _) = read_response(app, req).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    db.cleanup().await;
}

// ---------------------------------------------------------------------------
// 5. 跨媒体授权复用被拒绝
// ---------------------------------------------------------------------------

#[tokio::test]
async fn token_cannot_be_reused_for_another_asset() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let (_pid, token) = seed_principal(&db.pool, "reuse-user").await;

    let asset_a = upload_asset(&db, &storage, &token).await;
    let asset_b = upload_asset(&db, &storage, &token).await;
    publish_real_hls(&db, &storage.handle().await, asset_a).await;
    publish_real_hls(&db, &storage.handle().await, asset_b).await;

    let app = router(test_state(&db.pool, storage.handle().await));
    let (_, json) = post_json(
        app,
        Some(&token),
        &format!("/api/v1/media/{asset_a}/playback-grant"),
        None,
    )
    .await;
    let pb_token_a = json["token"].as_str().unwrap().to_string();

    // 用 A 的令牌请求 B 的资源
    let app = router(test_state(&db.pool, storage.handle().await));
    let req = Request::builder()
        .method("GET")
        .uri(format!(
            "/api/v1/playback/{pb_token_a}/{asset_b}/index.m3u8"
        ))
        .body(Body::empty())
        .unwrap();
    let (status, json) = read_response(app, req).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "跨媒体授权复用必须被拒绝: {json:?}"
    );

    db.cleanup().await;
}

// ---------------------------------------------------------------------------
// 6. Playlist 与分片授权保持一致
// ---------------------------------------------------------------------------

#[tokio::test]
async fn playlist_and_segments_share_the_same_grant() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let (_pid, token) = seed_principal(&db.pool, "consistency-user").await;

    let asset = upload_asset(&db, &storage, &token).await;
    publish_real_hls(&db, &storage.handle().await, asset).await;

    let app = router(test_state(&db.pool, storage.handle().await));
    let (_, json) = post_json(
        app,
        Some(&token),
        &format!("/api/v1/media/{asset}/playback-grant"),
        None,
    )
    .await;
    let pb = json["token"].as_str().unwrap().to_string();

    // 同一令牌覆盖 master / variant / segment 三类资源，且都应真实交付内容
    for (path, expect_ct) in [
        ("master.m3u8", "application/vnd.apple.mpegurl"),
        ("index.m3u8", "application/vnd.apple.mpegurl"),
        ("seg_00000.ts", "video/mp2t"),
    ] {
        let app = router(test_state(&db.pool, storage.handle().await));
        let req = Request::builder()
            .method("GET")
            .uri(format!("/api/v1/playback/{pb}/{asset}/{path}"))
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.expect("respond");
        assert_eq!(resp.status(), StatusCode::OK, "{path} 应在授权通过后被交付");
        assert_eq!(
            resp.headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some(expect_ct),
            "{path} 的 Content-Type 不正确"
        );
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert!(!body.is_empty(), "{path} 不应返回空内容");
    }

    db.cleanup().await;
}

// ---------------------------------------------------------------------------
// 7. 路径越权被拒绝
// ---------------------------------------------------------------------------

#[tokio::test]
async fn path_traversal_is_rejected() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let (_pid, token) = seed_principal(&db.pool, "traversal-user").await;

    let asset = upload_asset(&db, &storage, &token).await;
    publish_real_hls(&db, &storage.handle().await, asset).await;

    let app = router(test_state(&db.pool, storage.handle().await));
    let (_, json) = post_json(
        app,
        Some(&token),
        &format!("/api/v1/media/{asset}/playback-grant"),
        None,
    )
    .await;
    let pb = json["token"].as_str().unwrap().to_string();

    let app = router(test_state(&db.pool, storage.handle().await));
    let req = Request::builder()
        .method("GET")
        .uri(format!("/api/v1/playback/{pb}/{asset}/../secret.txt"))
        .body(Body::empty())
        .unwrap();
    let (status, _) = read_response(app, req).await;
    assert!(
        status == StatusCode::FORBIDDEN || status == StatusCode::NOT_FOUND,
        "路径穿越必须被拒绝，实际: {status}"
    );

    db.cleanup().await;
}

#[tokio::test]
async fn request_for_unregistered_artifact_is_not_found() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let (_pid, token) = seed_principal(&db.pool, "unregistered-user").await;

    let asset = upload_asset(&db, &storage, &token).await;
    publish_real_hls(&db, &storage.handle().await, asset).await;

    let app = router(test_state(&db.pool, storage.handle().await));
    let (_, json) = post_json(
        app,
        Some(&token),
        &format!("/api/v1/media/{asset}/playback-grant"),
        None,
    )
    .await;
    let pb = json["token"].as_str().unwrap().to_string();

    // 授权有效但对象未登记
    let app = router(test_state(&db.pool, storage.handle().await));
    let req = Request::builder()
        .method("GET")
        .uri(format!("/api/v1/playback/{pb}/{asset}/nonexistent.ts"))
        .body(Body::empty())
        .unwrap();
    let (status, _) = read_response(app, req).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    db.cleanup().await;
}

// ---------------------------------------------------------------------------
// 8. TTL 边界
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ttl_out_of_range_is_rejected() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let (_pid, token) = seed_principal(&db.pool, "ttl-user").await;
    let asset = upload_asset(&db, &storage, &token).await;
    publish_real_hls(&db, &storage.handle().await, asset).await;

    for bad_ttl in [1i64, 999_999] {
        let app = router(test_state(&db.pool, storage.handle().await));
        let (status, _) = post_json(
            app,
            Some(&token),
            &format!("/api/v1/media/{asset}/playback-grant"),
            Some(serde_json::json!({ "ttl_seconds": bad_ttl })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "ttl={bad_ttl} 应被拒绝");
    }

    db.cleanup().await;
}
