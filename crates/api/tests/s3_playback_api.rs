//! S3 预签名播放链路集成测试（OD-NEXT-BATCH-002 · 工作流 B3）。
//!
//! 覆盖任务书 B3 的 10 项要求。使用的是进程内自建的 S3 兼容端点
//! （见 `support/fake_s3.rs`），它**独立实现**了 SigV4 的服务端验证，
//! 不复用生产代码的签名函数，因此能发现实现偏差。
//!
//! **局限（如实声明）：** 这不是 AWS/MinIO 官方实现，不验证与真实云厂商的互通性。

mod common;
mod support;

use std::collections::HashMap;
use std::sync::Arc;

use opendrama_api::storage::{S3Config, S3Storage, StorageHandle};
use support::fake_s3::{start_fake_s3, FakeS3, SECRET_KEY};

const REGION: &str = "us-east-1";
const BUCKET: &str = "od-test-bucket";

fn s3_config(endpoint: &str, secret: &str) -> S3Config {
    S3Config {
        endpoint: endpoint.to_string(),
        bucket: BUCKET.to_string(),
        region: REGION.to_string(),
        access_key: "ODTESTACCESSKEY0001".to_string(),
        secret_key: secret.to_string(),
        force_path_style: true,
    }
}

async fn seed_object(state: &Arc<FakeS3>, key: &str, data: &[u8]) {
    let mut objs = state.objects.lock().await;
    objs.insert(format!("/{BUCKET}/{key}"), data.to_vec());
}

/// 从预签名 URL 中提取路径与查询参数。
fn split_url(url: &str) -> (String, HashMap<String, String>) {
    // http://host:port/path?query
    let after_scheme = url.split_once("//").expect("url has scheme").1;
    let (_, path_and_query) = after_scheme.split_once('/').expect("url has path");
    let (path_part, query_part) = match path_and_query.split_once('?') {
        Some((p, q)) => (p, q),
        None => (path_and_query, ""),
    };
    let path = format!("/{path_part}");
    let mut q = HashMap::new();
    for pair in query_part.split('&').filter(|s| !s.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        q.insert(k.to_string(), v.to_string());
    }
    (path, q)
}

// ---------------------------------------------------------------------------
// 7. 预签名 URL 能被独立实现的服务端验证通过
// ---------------------------------------------------------------------------

#[tokio::test]
async fn presigned_url_signature_is_accepted_by_independent_verifier() {
    let (endpoint, state) = start_fake_s3().await;
    seed_object(&state, "hls/abc/master.m3u8", b"#EXTM3U\n").await;

    let s3 = S3Storage::new(s3_config(&endpoint, SECRET_KEY)).expect("s3 storage");

    let url = s3
        .presigned_get_url("hls/abc/master.m3u8", std::time::Duration::from_secs(300))
        .expect("presign");

    // 真实发一次 HTTP GET 到伪造的 S3 端点
    let resp = reqwest_like_get(&url).await;
    assert_eq!(
        resp.0,
        200,
        "独立实现的服务端应接受该签名；返回 {} body={:?}",
        resp.0,
        String::from_utf8_lossy(&resp.1)
    );
    assert_eq!(resp.1, b"#EXTM3U\n", "对象内容应原样返回");
}

/// 最小 HTTP GET（避免额外依赖，用 tokio TcpStream 手写）。
async fn reqwest_like_get(url: &str) -> (u16, Vec<u8>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let rest = url.strip_prefix("http://").expect("http url");
    let (authority, path_and_query) = rest.split_once('/').expect("path");
    let request =
        format!("GET /{path_and_query} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n");

    let mut stream = tokio::net::TcpStream::connect(authority)
        .await
        .expect("connect fake s3");
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write request");
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.expect("read response");

    let text = String::from_utf8_lossy(&buf).to_string();
    let status: u16 = text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .expect("status line");

    let body = match text.find("\r\n\r\n") {
        Some(i) => buf[i + 4..].to_vec(),
        None => Vec::new(),
    };
    (status, body)
}

// ---------------------------------------------------------------------------
// 8. 错误凭据被拒绝
// ---------------------------------------------------------------------------

#[tokio::test]
async fn wrong_secret_is_rejected() {
    let (endpoint, state) = start_fake_s3().await;
    seed_object(&state, "hls/abc/index.m3u8", b"#EXTM3U\n").await;

    // 用错误 secret 签名的 URL
    let s3 = S3Storage::new(s3_config(
        &endpoint,
        "WRONG-SECRET-KEY-0000000000000000000001",
    ))
    .expect("s3 storage");
    let url = s3
        .presigned_get_url("hls/abc/index.m3u8", std::time::Duration::from_secs(300))
        .expect("presign");

    let (status, body) = reqwest_like_get(&url).await;
    assert_eq!(status, 403, "错误凭据必须被拒绝");
    assert!(
        String::from_utf8_lossy(&body).contains("SignatureMismatch"),
        "应报告签名不匹配"
    );
}

// ---------------------------------------------------------------------------
// 9. 对象不存在 → 404（而不是 403）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn missing_object_returns_404_not_403() {
    let (endpoint, _state) = start_fake_s3().await;
    // 不写入该对象

    let s3 = S3Storage::new(s3_config(&endpoint, SECRET_KEY)).expect("s3 storage");
    let url = s3
        .presigned_get_url("hls/abc/nope.ts", std::time::Duration::from_secs(300))
        .expect("presign");

    let (status, body) = reqwest_like_get(&url).await;
    assert_eq!(
        status,
        404,
        "签名有效但对象不存在应为 404；实际 {status} body={:?}",
        String::from_utf8_lossy(&body)
    );
}

// ---------------------------------------------------------------------------
// 10. 篡改 URL 被拒绝
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tampered_url_is_rejected() {
    let (endpoint, state) = start_fake_s3().await;
    seed_object(&state, "hls/abc/a.ts", b"AAAA").await;
    seed_object(&state, "hls/def/b.ts", b"BBBB").await;

    let s3 = S3Storage::new(s3_config(&endpoint, SECRET_KEY)).expect("s3 storage");
    let url = s3
        .presigned_get_url("hls/abc/a.ts", std::time::Duration::from_secs(300))
        .expect("presign");

    // 把路径改成另一个对象，签名不变 → 必须拒绝
    let tampered = url.replace("/hls/abc/a.ts", "/hls/def/b.ts");
    let (status, body) = reqwest_like_get(&tampered).await;
    assert_eq!(
        status,
        403,
        "篡改路径后签名必须失效；实际 {status} body={:?}",
        String::from_utf8_lossy(&body)
    );
}

// ---------------------------------------------------------------------------
// 11. 预签名有效期的边界
// ---------------------------------------------------------------------------

#[tokio::test]
async fn presign_respects_requested_expiry() {
    let (endpoint, _state) = start_fake_s3().await;
    let s3 = S3Storage::new(s3_config(&endpoint, SECRET_KEY)).expect("s3 storage");

    let url = s3
        .presigned_get_url("hls/x/y.ts", std::time::Duration::from_secs(120))
        .expect("presign");

    let (_, q) = split_url(&url);
    assert_eq!(
        q.get("X-Amz-Expires").map(|s| s.as_str()),
        Some("120"),
        "有效期应反映请求值"
    );
    assert_eq!(
        q.get("X-Amz-Algorithm").map(|s| s.as_str()),
        Some("AWS4-HMAC-SHA256")
    );
    assert_eq!(
        q.get("X-Amz-SignedHeaders").map(|s| s.as_str()),
        Some("host")
    );
}

#[tokio::test]
async fn presign_ttl_is_clamped_to_seven_days() {
    let (endpoint, _state) = start_fake_s3().await;
    let s3 = S3Storage::new(s3_config(&endpoint, SECRET_KEY)).expect("s3 storage");

    let url = s3
        .presigned_get_url("hls/x/y.ts", std::time::Duration::from_secs(999_999_999))
        .expect("presign");
    let (_, q) = split_url(&url);
    assert_eq!(
        q.get("X-Amz-Expires").map(|s| s.as_str()),
        Some("604800"),
        "SigV4 允许的最长有效期为 7 天"
    );
}

// ---------------------------------------------------------------------------
// 12. 存储句柄按后端分派（本地后端不得伪造直链）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn storage_handle_dispatch_local_vs_s3() {
    let (endpoint, _state) = start_fake_s3().await;

    // S3 后端 → 有直链
    let s3 = S3Storage::new(s3_config(&endpoint, SECRET_KEY)).expect("s3 storage");
    let handle_s3 = StorageHandle::s3(s3);
    let url = handle_s3.signed_download_url("hls/a/b.ts", "tok");
    assert!(url.is_some(), "S3 后端必须能签发直链");

    // 本地后端 → 无直链（不得降级为公开 URL）
    let tmp = common::TestStorage::new();
    let local = opendrama_api::storage::LocalStorage::new(&tmp.root)
        .await
        .expect("local storage");
    let handle_local = StorageHandle::local(local);
    assert!(
        handle_local
            .signed_download_url("hls/a/b.ts", "tok")
            .is_none(),
        "本地后端不得返回直链（否则等于公开对象）"
    );
}

// ---------------------------------------------------------------------------
// 13. 预签名 URL 不携带长期密钥
// ---------------------------------------------------------------------------

#[tokio::test]
async fn presigned_url_does_not_leak_secret_key() {
    let (endpoint, _state) = start_fake_s3().await;
    let s3 = S3Storage::new(s3_config(&endpoint, SECRET_KEY)).expect("s3 storage");
    let url = s3
        .presigned_get_url("hls/a/b.ts", std::time::Duration::from_secs(300))
        .expect("presign");

    assert!(
        !url.contains(SECRET_KEY),
        "预签名 URL 绝不能包含 secret key"
    );
    // 访问密钥 ID 可以出现（它是标识符，不是凭据）
    assert!(url.contains("ODTESTACCESSKEY0001"));
    // 但不得出现 Authorization 头形式的签名
    assert!(!url.contains("AWS4-HMAC-SHA256 Credential="));
}
