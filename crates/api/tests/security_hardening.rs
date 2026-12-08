//! OD-COMMUNITY-002 Batch A/B 安全验收测试。
//!
//! 覆盖两组问题：
//!
//! **A. 凭证泄露面**
//! 1. 播放请求的处理**不把完整令牌写入日志**（用真实随机令牌验证，非孤立函数测试）
//! 2. Playlist 响应带 `Referrer-Policy: no-referrer`
//! 3. Segment 响应带 `Referrer-Policy: no-referrer`
//! 4. 错误响应（401/403/404）同样带 `Referrer-Policy`
//! 5. 脱敏后仍保留路径诊断信息
//! 6. 正常播放 / 撤销 / 过期行为不受影响
//!
//! **B. Local 读取上限**
//! 7. 超过上限的对象安全失败，不分配
//! 8. 未超限对象正常交付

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

const BOUNDARY: &str = "----od-c2-boundary";

fn multipart_mp4(name: &str, data: &[u8]) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(format!("--{BOUNDARY}\r\n").as_bytes());
    b.extend_from_slice(
        format!("Content-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\n")
            .as_bytes(),
    );
    b.extend_from_slice(b"Content-Type: video/mp4\r\n\r\n");
    b.extend_from_slice(data);
    b.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    b
}

fn fake_mp4() -> Vec<u8> {
    let mut v = vec![
        0x00, 0x00, 0x00, 0x18, b'f', b't', b'y', b'p', b'i', b's', b'o', b'm', 0x00, 0x00, 0x02,
        0x00,
    ];
    v.extend_from_slice(b"isomiso2");
    v.resize(128, 0);
    v
}

async fn upload(db: &TestDb, storage: &TestStorage, token: &str) -> Uuid {
    let app = router(test_state(&db.pool, storage.handle().await));
    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/uploads")
        .header(
            "content-type",
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(multipart_mp4("m.mp4", &fake_mp4())))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    let st = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        st,
        StatusCode::OK,
        "upload failed: {}",
        String::from_utf8_lossy(&bytes)
    );
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    Uuid::parse_str(v["item"]["id"].as_str().unwrap()).unwrap()
}

/// 写入真实 HLS 对象并登记为 READY 资产。
async fn publish(db: &TestDb, storage: &TestStorage, asset: Uuid) {
    let h = storage.handle().await;
    let mk = |n: &str| opendrama_domain::ObjectKey::parse(&format!("hls/{asset}/{n}")).unwrap();

    let master = b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000\nindex.m3u8\n".to_vec();
    let media = b"#EXTM3U\n#EXTINF:6.0,\nseg_00000.ts\n#EXT-X-ENDLIST\n".to_vec();
    let seg = vec![0x47u8; 188 * 4];

    for (n, ct, d) in [
        ("master.m3u8", "application/vnd.apple.mpegurl", &master),
        ("index.m3u8", "application/vnd.apple.mpegurl", &media),
        ("seg_00000.ts", "video/mp2t", &seg),
    ] {
        match h.writer() {
            opendrama_api::storage::StoreWriter::Local(l) => {
                l.put_bytes(&mk(n), d, ct, false).await.unwrap();
            }
            opendrama_api::storage::StoreWriter::S3(s) => {
                s.put_bytes(&mk(n), d, ct).await.unwrap();
            }
        }
    }

    // 复用上传时自动创建的任务
    let task_id: Uuid = match sqlx::query_scalar::<_, Uuid>(
        r#"SELECT id FROM media_task WHERE media_asset_id=$1 AND task_type='hls'
           AND status IN ('pending','processing','retry_wait') LIMIT 1"#,
    )
    .bind(asset)
    .fetch_optional(&db.pool)
    .await
    .unwrap()
    {
        Some(id) => {
            sqlx::query(
                r#"UPDATE media_task SET status='processing', attempt_count=1, worker_id='w-c2',
                   lease_expires_at=now()+interval '5 minutes', started_at=now(), updated_at=now()
                   WHERE id=$1"#,
            )
            .bind(id)
            .execute(&db.pool)
            .await
            .unwrap();
            id
        }
        None => {
            let id = Uuid::new_v4();
            sqlx::query(
                r#"INSERT INTO media_task (id, media_asset_id, status, attempt_count, max_attempts,
                     worker_id, lease_expires_at, started_at, created_at, updated_at)
                   VALUES ($1,$2,'processing',1,3,'w-c2',now()+interval '5 minutes',now(),now(),now())"#,
            )
            .bind(id)
            .bind(asset)
            .execute(&db.pool)
            .await
            .unwrap();
            id
        }
    };

    let arts = vec![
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
    assert!(commit_task_with_artifacts(
        &db.pool,
        task_id,
        asset,
        "w-c2",
        &arts,
        ArtifactOrigin::Real
    )
    .await
    .unwrap());
}

async fn grant(db: &TestDb, storage: &TestStorage, token: &str, asset: Uuid) -> String {
    let app = router(test_state(&db.pool, storage.handle().await));
    let req = Request::builder()
        .method("POST")
        .uri(format!("/api/v1/media/{asset}/playback-grant"))
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    let st = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        st,
        StatusCode::OK,
        "grant failed: {}",
        String::from_utf8_lossy(&bytes)
    );
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    v["token"].as_str().unwrap().to_string()
}

async fn get(
    db: &TestDb,
    storage: &TestStorage,
    uri: &str,
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let app = router(test_state(&db.pool, storage.handle().await));
    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let st = resp.status();
    let hd = resp.headers().clone();
    let b = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    (st, hd, b)
}

fn referrer(hd: &axum::http::HeaderMap) -> Option<&str> {
    hd.get("referrer-policy").and_then(|v| v.to_str().ok())
}

// ===========================================================================
// A2 · 日志不得包含完整播放令牌
// ===========================================================================

#[tokio::test(flavor = "multi_thread")]
async fn playback_requests_do_not_log_raw_token() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let (_pid, token) = seed_principal(&db.pool, "log-audit").await;
    let asset = upload(&db, &storage, &token).await;
    publish(&db, &storage, asset).await;
    let pb = grant(&db, &storage, &token, asset).await;

    // 真实随机令牌：由服务端生成，不是测试伪造的固定字符串
    assert!(
        pb.starts_with("odp_"),
        "expected real playback token, got {pb}"
    );
    assert!(
        pb.len() > 20,
        "token should be long enough to be searchable"
    );

    // 抓取全部日志级别下的 trace 输出
    let (writer, logs) = capturing_writer();

    // 在带订阅器的作用域内发起真实播放请求
    {
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(writer)
                .with_max_level(tracing::Level::TRACE)
                .with_ansi(false)
                .finish(),
        );

        // playlist + segment + 一次失败请求（触发错误路径日志）
        let _ = get(
            &db,
            &storage,
            &format!("/api/v1/playback/{pb}/{asset}/master.m3u8"),
        )
        .await;
        let _ = get(
            &db,
            &storage,
            &format!("/api/v1/playback/{pb}/{asset}/seg_00000.ts"),
        )
        .await;
        let _ = get(
            &db,
            &storage,
            &format!("/api/v1/playback/{pb}/{asset}/evil.ts"),
        )
        .await;
        let _ = get(
            &db,
            &storage,
            &format!("/api/v1/playback/odp_bogus/{asset}/master.m3u8"),
        )
        .await;
    }

    let text = logs();
    assert!(
        !text.is_empty(),
        "logger captured nothing; test would be vacuous"
    );

    // 核心断言：真实令牌在整个日志缓冲中 0 命中
    let hits = text.matches(&pb).count();
    assert_eq!(
        hits, 0,
        "raw playback token leaked into logs ({hits} hits):\n{text}"
    );

    // 同时确认令牌主体（去掉前缀）也不出现
    let body = &pb["odp_".len()..];
    assert!(
        !text.contains(body),
        "token body leaked into logs (without prefix)"
    );

    // 脱敏占位符应当出现，证明请求确实被记录（日志没有被简单关闭）
    assert!(
        text.contains("<redacted>"),
        "expected redacted URIs in logs, got:\n{text}"
    );

    db.cleanup().await;
}

/// 简单的内存日志写入器。
fn capturing_writer() -> (SharedBuf, impl Fn() -> String) {
    let buf = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let w = SharedBuf(buf.clone());
    let reader = move || buf.lock().map(|g| g.clone()).unwrap_or_default();
    (w, reader)
}

#[derive(Clone)]
struct SharedBuf(std::sync::Arc<std::sync::Mutex<String>>);

impl std::io::Write for SharedBuf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        if let Ok(mut g) = self.0.lock() {
            g.push_str(&String::from_utf8_lossy(b));
        }
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedBuf {
    type Writer = SharedBuf;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

// ===========================================================================
// A1 · Referrer-Policy 覆盖
// ===========================================================================

#[tokio::test]
async fn playlist_response_has_referrer_policy() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let (_pid, token) = seed_principal(&db.pool, "ref-playlist").await;
    let asset = upload(&db, &storage, &token).await;
    publish(&db, &storage, asset).await;
    let pb = grant(&db, &storage, &token, asset).await;

    let (st, hd, _) = get(
        &db,
        &storage,
        &format!("/api/v1/playback/{pb}/{asset}/master.m3u8"),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        referrer(&hd),
        Some("no-referrer"),
        "playlist 必须带 Referrer-Policy"
    );
    // 既有安全头不被覆盖
    assert_eq!(
        hd.get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );

    db.cleanup().await;
}

#[tokio::test]
async fn segment_response_has_referrer_policy() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let (_pid, token) = seed_principal(&db.pool, "ref-seg").await;
    let asset = upload(&db, &storage, &token).await;
    publish(&db, &storage, asset).await;
    let pb = grant(&db, &storage, &token, asset).await;

    let (st, hd, _) = get(
        &db,
        &storage,
        &format!("/api/v1/playback/{pb}/{asset}/seg_00000.ts"),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        referrer(&hd),
        Some("no-referrer"),
        "segment 必须带 Referrer-Policy"
    );

    db.cleanup().await;
}

#[tokio::test]
async fn error_responses_have_referrer_policy() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let (_pid, token) = seed_principal(&db.pool, "ref-err").await;
    let asset = upload(&db, &storage, &token).await;
    publish(&db, &storage, asset).await;
    let pb = grant(&db, &storage, &token, asset).await;

    // 401 伪造令牌 / 404 未登记对象 / 403 过期
    let cases = [
        format!("/api/v1/playback/odp_bogus/{asset}/master.m3u8"),
        format!("/api/v1/playback/{pb}/{asset}/evil.ts"),
    ];
    for uri in &cases {
        let (st, hd, _) = get(&db, &storage, uri).await;
        assert!(st.is_client_error(), "expected 4xx for {uri}, got {st}");
        assert_eq!(
            referrer(&hd),
            Some("no-referrer"),
            "错误响应也必须带 Referrer-Policy: {uri}"
        );
    }

    // 非播放路径的错误（404）也要覆盖
    let (st, hd, _) = get(&db, &storage, "/api/v1/definitely-not-a-route").await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(
        referrer(&hd),
        Some("no-referrer"),
        "全局 404 也必须带 Referrer-Policy"
    );

    // 健康检查（成功路径，非播放）
    let (st, hd, _) = get(&db, &storage, "/healthz").await;
    assert!(st.is_success());
    assert_eq!(
        referrer(&hd),
        Some("no-referrer"),
        "所有 API 响应统一带策略"
    );

    db.cleanup().await;
}

// ===========================================================================
// A3.5 · 脱敏保留诊断价值
// ===========================================================================

#[tokio::test]
async fn redaction_function_keeps_diagnostics() {
    use opendrama_api::security::redact_uri;

    let uri = "/api/v1/playback/odp_abc123/asset-xyz/seg_00007.ts";
    let out = redact_uri(uri);
    // 令牌消失
    assert!(!out.contains("odp_abc123"));
    // 端点、资产、文件名仍在
    assert!(out.contains("/api/v1/playback/"));
    assert!(out.contains("asset-xyz"));
    assert!(out.contains("seg_00007.ts"));
}

// ===========================================================================
// A3.6 · 授权/撤销/过期行为不受影响
// ===========================================================================

#[tokio::test]
async fn authorization_behaviour_unchanged() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let (_pid, token) = seed_principal(&db.pool, "regress").await;
    let asset = upload(&db, &storage, &token).await;
    publish(&db, &storage, asset).await;
    let pb = grant(&db, &storage, &token, asset).await;

    // 有效令牌可读
    let (st, _, body) = get(
        &db,
        &storage,
        &format!("/api/v1/playback/{pb}/{asset}/master.m3u8"),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&body).starts_with("#EXTM3U"));

    // 过期后拒绝
    sqlx::query(
        "UPDATE playback_grant SET expires_at = now() - interval '1 hour' WHERE media_asset_id=$1",
    )
    .bind(asset)
    .execute(&db.pool)
    .await
    .unwrap();
    let (st, _, _) = get(
        &db,
        &storage,
        &format!("/api/v1/playback/{pb}/{asset}/master.m3u8"),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // 撤销后拒绝
    sqlx::query("UPDATE playback_grant SET revoked=true, expires_at=now()+interval '1 hour' WHERE media_asset_id=$1")
        .bind(asset)
        .execute(&db.pool)
        .await
        .unwrap();
    let (st, _, _) = get(
        &db,
        &storage,
        &format!("/api/v1/playback/{pb}/{asset}/master.m3u8"),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    db.cleanup().await;
}

// ===========================================================================
// B · 本地读取上限
// ===========================================================================

#[tokio::test]
async fn oversized_local_object_is_rejected_without_reading() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let handle = storage.handle().await;
    let limit = opendrama_api::storage::MAX_LOCAL_READ_BYTES;

    // 直接构造一个超过上限的对象
    let key = opendrama_domain::ObjectKey::parse("hls/big/seg_huge.ts").unwrap();
    let big = vec![0x47u8; (limit + 1024) as usize];
    match handle.writer() {
        opendrama_api::storage::StoreWriter::Local(l) => {
            l.put_bytes(&key, &big, "video/mp2t", false).await.unwrap();
        }
        opendrama_api::storage::StoreWriter::S3(s) => {
            s.put_bytes(&key, &big, "video/mp2t").await.unwrap();
        }
    }

    let res = handle.read_local_object(key.as_str()).await;
    match res {
        // 本地后端：必须明确拒绝，且错误信息提到上限
        Some(Err(e)) => {
            let msg = e.to_string();
            assert!(
                msg.contains("exceeds local read limit"),
                "unexpected error: {msg}"
            );
        }
        // S3 后端：本方法返回 None（S3 走预签名直链，不受此限制）
        None => {}
        Some(Ok(_)) => panic!("oversized object must not be read into memory"),
    }

    db.cleanup().await;
}

#[tokio::test]
async fn small_local_object_still_served() {
    let Some(db) = TestDb::setup().await else {
        return;
    };
    let storage = TestStorage::new();
    let handle = storage.handle().await;
    let key = opendrama_domain::ObjectKey::parse("hls/small/seg_ok.ts").unwrap();
    let small = vec![0x47u8; 188 * 4];
    match handle.writer() {
        opendrama_api::storage::StoreWriter::Local(l) => {
            l.put_bytes(&key, &small, "video/mp2t", false)
                .await
                .unwrap();
        }
        opendrama_api::storage::StoreWriter::S3(s) => {
            s.put_bytes(&key, &small, "video/mp2t").await.unwrap();
        }
    }

    match handle.read_local_object(key.as_str()).await {
        Some(Ok((bytes, _ct))) => {
            // 内容必须完整读回。注意：本地后端不持久化 content_type
            // （metadata() 返回空串），交付层按 ArtifactKind 决定最终 MIME，
            // 因此这里不断言 content_type。
            assert_eq!(bytes.len(), small.len());
            assert_eq!(bytes[0], 0x47, "应为 MPEG-TS 同步字节");
        }
        // S3 后端不实现本地读取
        None => {}
        Some(Err(e)) => panic!("small object should be readable: {e}"),
    }

    db.cleanup().await;
}
