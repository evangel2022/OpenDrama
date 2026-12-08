//! 本地安全媒体交付测试（OD-PLAYBACK-001 · Phase C）。
//!
//! 覆盖 12 项安全要求，全部针对**本地后端受控交付**路径。
//! 与 `playback_api.rs` 的区别：这里聚焦交付层的安全边界
//! （路径穿越、伪造 URI、未登记对象、Range/HEAD、内容隔离）。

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

const BOUNDARY: &str = "----od-playback-boundary";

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
    let mut b = Request::builder().method("POST").uri(uri);
    if let Some(t) = token {
        b = b.header("authorization", format!("Bearer {t}"));
    }
    let payload = match body {
        Some(v) => {
            b = b.header("content-type", "application/json");
            serde_json::to_vec(&v).unwrap()
        }
        None => Vec::new(),
    };
    read_response(app, b.body(Body::from(payload)).expect("request")).await
}

async fn upload_asset(db: &TestDb, storage: &TestStorage, token: &str) -> Uuid {
    let app = router(test_state(&db.pool, storage.handle().await));
    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/uploads")
        .header(
            "content-type",
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(multipart_mp4("m.mp4", &fake_mp4(128))))
        .expect("request");
    let (status, json) = read_response(app, req).await;
    assert_eq!(status, StatusCode::OK, "upload failed: {json:?}");
    Uuid::parse_str(json["item"]["id"].as_str().unwrap()).unwrap()
}

/// 写入真实的 HLS 对象并登记产物，使资产达到 READY。
async fn publish(db: &TestDb, storage: &TestStorage, asset: Uuid) {
    let handle = storage.handle().await;
    let mk = |n: &str| {
        opendrama_domain::ObjectKey::parse(&format!("hls/{asset}/{n}")).expect("valid key")
    };

    let master = b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000\nindex.m3u8\n".to_vec();
    let media = b"#EXTM3U\n#EXTINF:6.0,\nseg_00000.ts\n#EXT-X-ENDLIST\n".to_vec();
    let seg = vec![0x47u8; 188 * 4];

    for (n, ct, data) in [
        ("master.m3u8", "application/vnd.apple.mpegurl", &master),
        ("index.m3u8", "application/vnd.apple.mpegurl", &media),
        ("seg_00000.ts", "video/mp2t", &seg),
    ] {
        match handle.writer() {
            opendrama_api::storage::StoreWriter::Local(l) => {
                l.put_bytes(&mk(n), data, ct, false).await.expect("put");
            }
            opendrama_api::storage::StoreWriter::S3(s) => {
                s.put_bytes(&mk(n), data, ct).await.expect("put");
            }
        }
    }

    // 上传接口会自动创建一个 hls 任务；复用它并置为持租约状态，
    // 否则新插入的任务会违反 media_task_active_unique 约束，
    // 或导致 fencing 校验失败。
    let task_id: Uuid = match sqlx::query_scalar::<_, Uuid>(
        r#"SELECT id FROM media_task
           WHERE media_asset_id = $1 AND task_type = 'hls'
             AND status IN ('pending','processing','retry_wait')
           LIMIT 1"#,
    )
    .bind(asset)
    .fetch_optional(&db.pool)
    .await
    .expect("query task")
    {
        Some(id) => {
            sqlx::query(
                r#"UPDATE media_task
                      SET status = 'processing', attempt_count = 1,
                          worker_id = 'w-pb', lease_expires_at = now() + interval '5 minutes',
                          started_at = now(), updated_at = now()
                    WHERE id = $1"#,
            )
            .bind(id)
            .execute(&db.pool)
            .await
            .expect("activate task");
            id
        }
        None => {
            let id = Uuid::new_v4();
            sqlx::query(
                r#"INSERT INTO media_task
                     (id, media_asset_id, status, attempt_count, max_attempts,
                      worker_id, lease_expires_at, started_at, created_at, updated_at)
                   VALUES ($1,$2,'processing',1,3,'w-pb', now()+interval '5 minutes', now(), now(), now())"#,
            )
            .bind(id)
            .bind(asset)
            .execute(&db.pool)
            .await
            .expect("seed task");
            id
        }
    };

    let artifacts = vec![
        PendingArtifact {
            object_key: mk("master.m3u8"),
            kind: ArtifactKind::HlsMasterPlaylist,
            content_type: "application/vnd.apple.mpegurl".into(),
            byte_size: master.len() as u64,
        },
        PendingArtifact {
            object_key: mk("index.m3u8"),
            kind: ArtifactKind::HlsMediaPlaylist,
            content_type: "application/vnd.apple.mpegurl".into(),
            byte_size: media.len() as u64,
        },
        PendingArtifact {
            object_key: mk("seg_00000.ts"),
            kind: ArtifactKind::HlsSegment,
            content_type: "video/mp2t".into(),
            byte_size: seg.len() as u64,
        },
    ];

    let ok = commit_task_with_artifacts(
        &db.pool,
        task_id,
        asset,
        "w-pb",
        &artifacts,
        ArtifactOrigin::Real,
    )
    .await
    .expect("commit");
    assert!(ok, "fencing should pass");
}

async fn issue_grant(db: &TestDb, storage: &TestStorage, token: &str, asset: Uuid) -> String {
    let app = router(test_state(&db.pool, storage.handle().await));
    let (status, json) = post_json(
        app,
        Some(token),
        &format!("/api/v1/media/{asset}/playback-grant"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "grant failed: {json:?}");
    json["token"].as_str().unwrap().to_string()
}

async fn get_raw(
    db: &TestDb,
    storage: &TestStorage,
    uri: &str,
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let app = router(test_state(&db.pool, storage.handle().await));
    let req = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.expect("respond");
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    (status, headers, body)
}

// ---------------------------------------------------------------------------
// 1 & 2. 有效令牌读取 playlist 与全部分片
// ---------------------------------------------------------------------------

#[tokio::test]
async fn valid_token_serves_playlist_and_all_segments() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let (_pid, token) = seed_principal(&db.pool, "owner").await;
    let asset = upload_asset(&db, &storage, &token).await;
    publish(&db, &storage, asset).await;
    let pb = issue_grant(&db, &storage, &token, asset).await;

    // playlist（1）
    let (st, hd, body) = get_raw(
        &db,
        &storage,
        &format!("/api/v1/playback/{pb}/{asset}/master.m3u8"),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        hd.get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/vnd.apple.mpegurl")
    );
    let text = String::from_utf8_lossy(&body);
    assert!(text.starts_with("#EXTM3U"));
    // playlist 内的 URI 必须被重写为受授权端点
    assert!(
        text.contains(&format!("/api/v1/playback/{pb}/{asset}/")),
        "playlist 的 variant URI 应被重写为授权端点: {text}"
    );

    // 全部分片（2）
    for seg in ["seg_00000.ts"] {
        let (st, hd, body) = get_raw(
            &db,
            &storage,
            &format!("/api/v1/playback/{pb}/{asset}/{seg}"),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{seg} 应可读");
        assert_eq!(
            hd.get(axum::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("video/mp2t")
        );
        assert_eq!(body.len(), 188 * 4);
        assert_eq!(body[0], 0x47, "应为 MPEG-TS 同步字节");
    }

    db.cleanup().await;
}

// ---------------------------------------------------------------------------
// 3. 无令牌拒绝
// ---------------------------------------------------------------------------

#[tokio::test]
async fn missing_token_is_rejected() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let (_pid, token) = seed_principal(&db.pool, "owner").await;
    let asset = upload_asset(&db, &storage, &token).await;
    publish(&db, &storage, asset).await;

    let (st, _, _) = get_raw(
        &db,
        &storage,
        &format!("/api/v1/playback/odp_bogus/{asset}/master.m3u8"),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    db.cleanup().await;
}

// ---------------------------------------------------------------------------
// 4. 过期令牌拒绝
// ---------------------------------------------------------------------------

#[tokio::test]
async fn expired_token_is_rejected() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let (_pid, token) = seed_principal(&db.pool, "owner").await;
    let asset = upload_asset(&db, &storage, &token).await;
    publish(&db, &storage, asset).await;
    let pb = issue_grant(&db, &storage, &token, asset).await;

    sqlx::query("UPDATE playback_grant SET expires_at = now() - interval '1 hour' WHERE media_asset_id = $1")
        .bind(asset)
        .execute(&db.pool)
        .await
        .expect("expire");

    let (st, _, _) = get_raw(
        &db,
        &storage,
        &format!("/api/v1/playback/{pb}/{asset}/master.m3u8"),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    db.cleanup().await;
}

// ---------------------------------------------------------------------------
// 5. 撤销令牌拒绝
// ---------------------------------------------------------------------------

#[tokio::test]
async fn revoked_token_is_rejected() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let (_pid, token) = seed_principal(&db.pool, "owner").await;
    let asset = upload_asset(&db, &storage, &token).await;
    publish(&db, &storage, asset).await;
    let pb = issue_grant(&db, &storage, &token, asset).await;

    opendrama_api::db::playback::revoke_all_for_asset(&db.pool, asset)
        .await
        .expect("revoke");

    let (st, _, _) = get_raw(
        &db,
        &storage,
        &format!("/api/v1/playback/{pb}/{asset}/master.m3u8"),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    db.cleanup().await;
}

// ---------------------------------------------------------------------------
// 6. 跨资产访问拒绝
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cross_asset_access_is_rejected() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let (_pid, token) = seed_principal(&db.pool, "owner").await;
    let a = upload_asset(&db, &storage, &token).await;
    let b = upload_asset(&db, &storage, &token).await;
    publish(&db, &storage, a).await;
    publish(&db, &storage, b).await;

    let pb_a = issue_grant(&db, &storage, &token, a).await;

    // 用 A 的令牌访问 B 的资源
    let (st, _, _) = get_raw(
        &db,
        &storage,
        &format!("/api/v1/playback/{pb_a}/{b}/master.m3u8"),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "跨资产必须拒绝");

    db.cleanup().await;
}

// ---------------------------------------------------------------------------
// 7. 未 READY 资产拒绝
// ---------------------------------------------------------------------------

#[tokio::test]
async fn not_ready_asset_cannot_get_grant() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let (_pid, token) = seed_principal(&db.pool, "owner").await;
    // 只上传，不 publish → 无真实产物
    let asset = upload_asset(&db, &storage, &token).await;

    let app = router(test_state(&db.pool, storage.handle().await));
    let (st, json) = post_json(
        app,
        Some(&token),
        &format!("/api/v1/media/{asset}/playback-grant"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "未 READY 不得签发授权: {json:?}");

    db.cleanup().await;
}

// ---------------------------------------------------------------------------
// 8. 路径穿越拒绝
// ---------------------------------------------------------------------------

#[tokio::test]
async fn path_traversal_is_rejected() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let (_pid, token) = seed_principal(&db.pool, "owner").await;
    let asset = upload_asset(&db, &storage, &token).await;
    publish(&db, &storage, asset).await;
    let pb = issue_grant(&db, &storage, &token, asset).await;

    for bad in [
        format!("/api/v1/playback/{pb}/{asset}/../../etc/passwd"),
        format!("/api/v1/playback/{pb}/{asset}/..%2f..%2fetc%2fpasswd"),
        format!("/api/v1/playback/{pb}/{asset}/sub/../../x.ts"),
    ] {
        let (st, _, _) = get_raw(&db, &storage, &bad).await;
        assert!(
            st == StatusCode::FORBIDDEN || st == StatusCode::NOT_FOUND,
            "路径穿越必须被拒绝: {bad} -> {st}"
        );
    }

    db.cleanup().await;
}

// ---------------------------------------------------------------------------
// 9. 伪造分片 URI 拒绝
// ---------------------------------------------------------------------------

#[tokio::test]
async fn forged_segment_uri_is_rejected() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let (_pid, token) = seed_principal(&db.pool, "owner").await;
    let asset = upload_asset(&db, &storage, &token).await;
    publish(&db, &storage, asset).await;
    let pb = issue_grant(&db, &storage, &token, asset).await;

    // 未登记的“分片”文件名
    for fake in ["seg_99999.ts", "evil.ts", "master2.m3u8"] {
        let (st, _, _) = get_raw(
            &db,
            &storage,
            &format!("/api/v1/playback/{pb}/{asset}/{fake}"),
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND, "伪造 URI 必须 404: {fake}");
    }

    db.cleanup().await;
}

// ---------------------------------------------------------------------------
// 10. 其他资产的 ObjectKey 不可读取
// ---------------------------------------------------------------------------

#[tokio::test]
async fn other_asset_object_key_is_not_readable() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let (_pid, token) = seed_principal(&db.pool, "owner").await;
    let a = upload_asset(&db, &storage, &token).await;
    let b = upload_asset(&db, &storage, &token).await;
    publish(&db, &storage, a).await;
    publish(&db, &storage, b).await;
    let pb_a = issue_grant(&db, &storage, &token, a).await;

    // 让 A 的令牌指向 B 的对象键（通过路径构造）
    let (st, _, _) = get_raw(
        &db,
        &storage,
        &format!("/api/v1/playback/{pb_a}/{a}/..%2F{b}%2Fmaster.m3u8"),
    )
    .await;
    assert!(
        st == StatusCode::FORBIDDEN || st == StatusCode::NOT_FOUND,
        "不得读取其他资产的对象: {st}"
    );

    db.cleanup().await;
}

// ---------------------------------------------------------------------------
// 12. Range / HEAD 行为
// ---------------------------------------------------------------------------

#[tokio::test]
async fn head_and_range_behaviour() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let (_pid, token) = seed_principal(&db.pool, "owner").await;
    let asset = upload_asset(&db, &storage, &token).await;
    publish(&db, &storage, asset).await;
    let pb = issue_grant(&db, &storage, &token, asset).await;

    let uri = format!("/api/v1/playback/{pb}/{asset}/seg_00000.ts");
    let full_len = 188 * 4;

    // HEAD：200，有 Content-Length，无响应体
    let app = router(test_state(&db.pool, storage.handle().await));
    let req = Request::builder()
        .method("HEAD")
        .uri(&uri)
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.expect("respond");
    assert_eq!(resp.status(), StatusCode::OK, "HEAD 应返回 200");
    assert_eq!(
        resp.headers()
            .get(axum::http::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()),
        Some(full_len.to_string().as_str())
    );
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    assert!(body.is_empty(), "HEAD 不应返回响应体");

    // Range：返回 206 + Content-Range
    let app = router(test_state(&db.pool, storage.handle().await));
    let req = Request::builder()
        .method("GET")
        .uri(&uri)
        .header("range", "bytes=0-187")
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.expect("respond");
    assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        resp.headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok()),
        Some(format!("bytes 0-187/{full_len}").as_str())
    );
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(body.len(), 188, "Range 应只返回请求的字节数");

    // 非法 Range：416
    let app = router(test_state(&db.pool, storage.handle().await));
    let req = Request::builder()
        .method("GET")
        .uri(&uri)
        .header("range", "bytes=99999-")
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.expect("respond");
    assert_eq!(resp.status(), StatusCode::RANGE_NOT_SATISFIABLE);

    db.cleanup().await;
}
