//! S3 SigV4 预签名 URL 的服务端验证（OD-NEXT-BATCH-002 · 工作流 B）。
//!
//! ## 为什么不用 MinIO / moto
//!
//! 本次执行环境：
//! - Docker daemon 不可用（WSL `docker-desktop` 发行版 Stopped）；
//! - dl.min.io 的 Windows 二进制已下架（HTTP 410），无本地 MinIO 镜像；
//! - moto 的依赖 `botocore` 在当前网络下无法下载完成。
//!
//! 因此在测试进程内启动一个**S3 兼容 HTTP 端点**，独立实现 SigV4
//! query-string 的**服务端验签**。验证器刻意**不复用** `s3.rs` 的签名函数：
//! 自己签、自己验会掩盖实现错误。
//!
//! 该验证器已用一份独立的 Python 参考实现（按 AWS 规范从零编写）
//! 交叉校验过，两者对同一 URL 得出相同签名。
//!
//! **局限（如实声明）：** 不是完整 S3，不支持 ListObjects/分片上传；
//! 不验证与 AWS/MinIO 官方实现的互通性。它验证的是规范化过程是否符合
//! SigV4 规范、过期是否生效、篡改是否被拒、错误凭据是否被拒。

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::routing::get;
use axum::Router;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

type HmacSha256 = Hmac<Sha256>;

/// 测试用固定凭据（仅测试，非真实凭据）。
pub const ACCESS_KEY: &str = "ODTESTACCESSKEY0001";
pub const SECRET_KEY: &str = "OD-TEST-SECRET-KEY-NOT-REAL-0000000000001";
pub const REGION: &str = "us-east-1";
#[allow(dead_code)]
pub const BUCKET: &str = "od-test-bucket";

fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    hex_lower(&h.finalize())
}

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut m = HmacSha256::new_from_slice(key).expect("hmac accepts any key length");
    m.update(data);
    m.finalize().into_bytes().to_vec()
}

fn signing_key(secret: &str, date_stamp: &str, region: &str) -> Vec<u8> {
    let k_date = hmac(format!("AWS4{secret}").as_bytes(), date_stamp.as_bytes());
    let k_region = hmac(&k_date, region.as_bytes());
    let k_service = hmac(&k_region, b"s3");
    hmac(&k_service, b"aws4_request")
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 验证结果（区分不同失败原因，便于断言）。
#[derive(Debug, PartialEq, Eq)]
pub enum VerifyResult {
    Ok,
    MissingSignature,
    BadAlgorithm,
    BadCredential,
    BadExpiry,
    Expired,
    SignatureMismatch,
    WrongRegion,
}

/// 独立验证一个预签名 GET 请求。
///
/// - `raw_path`：请求路径，**未解码**（SigV4 规范化用的是已编码形式）。
/// - `raw_query`：原始 query 串（未解码）。
/// - `host`：请求的 `Host` 头（含端口）。
/// - `now_unix`：当前 Unix 秒，便于测试过期。
pub fn verify_presigned(
    raw_path: &str,
    raw_query: &str,
    host: &str,
    secret: &str,
    now_unix: u64,
) -> VerifyResult {
    // 解析原始查询串（保留百分号编码形式）
    let mut params: Vec<(String, String)> = Vec::new();
    for pair in raw_query.split('&').filter(|s| !s.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        params.push((k.to_string(), v.to_string()));
    }

    let get = |name: &str| -> Option<String> {
        params
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
    };

    let Some(sig) = get("X-Amz-Signature") else {
        return VerifyResult::MissingSignature;
    };
    let Some(algo) = get("X-Amz-Algorithm") else {
        return VerifyResult::MissingSignature;
    };
    if algo != "AWS4-HMAC-SHA256" {
        return VerifyResult::BadAlgorithm;
    }
    let (Some(cred), Some(date), Some(expires), Some(signed_headers)) = (
        get("X-Amz-Credential"),
        get("X-Amz-Date"),
        get("X-Amz-Expires"),
        get("X-Amz-SignedHeaders"),
    ) else {
        return VerifyResult::MissingSignature;
    };

    // Credential 在 query 里是百分号编码的，先解码再切分
    let cred_decoded = percent_decode(&cred);
    let parts: Vec<&str> = cred_decoded.split('/').collect();
    if parts.len() != 5 {
        return VerifyResult::BadCredential;
    }
    let (ak, date_stamp, region, service, term) =
        (parts[0], parts[1], parts[2], parts[3], parts[4]);
    if ak != ACCESS_KEY {
        return VerifyResult::BadCredential;
    }
    if service != "s3" || term != "aws4_request" {
        return VerifyResult::BadCredential;
    }
    if region != REGION {
        return VerifyResult::WrongRegion;
    }

    let expires: u64 = match expires.parse() {
        Ok(v) => v,
        Err(_) => return VerifyResult::BadExpiry,
    };
    let signed_at = match parse_amz_date(&date) {
        Some(v) => v,
        None => return VerifyResult::BadExpiry,
    };
    if now_unix > signed_at.saturating_add(expires) {
        return VerifyResult::Expired;
    }
    if signed_at > now_unix + 900 {
        return VerifyResult::BadExpiry;
    }

    // 规范化查询串：排除 X-Amz-Signature，按**已编码**键名排序，
    // 值同样保持已编码形式（与签名端一致，不得二次编码）。
    let mut cq: Vec<(String, String)> = params
        .iter()
        .filter(|(k, _)| k != "X-Amz-Signature")
        .cloned()
        .collect();
    cq.sort();
    let canonical_query = cq
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");

    // 只签 host 头
    let canonical_headers = format!("host:{host}\n");

    let canonical_request = format!(
        "GET\n{}\n{}\n{}\n{}\nUNSIGNED-PAYLOAD",
        raw_path, canonical_query, canonical_headers, signed_headers
    );

    let scope = format!("{date_stamp}/{region}/s3/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{date}\n{scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );

    let key = signing_key(secret, date_stamp, region);
    let expected = hex_lower(&hmac(&key, string_to_sign.as_bytes()));

    if expected.eq_ignore_ascii_case(&sig) {
        VerifyResult::Ok
    } else {
        VerifyResult::SignatureMismatch
    }
}

fn parse_amz_date(s: &str) -> Option<u64> {
    if s.len() != 16 || &s[8..9] != "T" || &s[15..16] != "Z" {
        return None;
    }
    let y: i64 = s[0..4].parse().ok()?;
    let mo: i64 = s[4..6].parse().ok()?;
    let d: i64 = s[6..8].parse().ok()?;
    let h: i64 = s[9..11].parse().ok()?;
    let mi: i64 = s[11..13].parse().ok()?;
    let se: i64 = s[13..15].parse().ok()?;
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    let days = days_from_civil(y, mo, d);
    let secs = days * 86_400 + h * 3600 + mi * 60 + se;
    if secs < 0 {
        None
    } else {
        Some(secs as u64)
    }
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

// ---------------------------------------------------------------------------
// 内存 S3 兼容端点
// ---------------------------------------------------------------------------

/// 测试用对象存储状态。
#[derive(Default)]
pub struct FakeS3 {
    /// `path -> bytes`（path 形如 `/bucket/key`）。
    pub objects: Mutex<HashMap<String, Vec<u8>>>,
}

/// 启动本地 S3 兼容端点，返回 `(base_url, state)`。
pub async fn start_fake_s3() -> (String, Arc<FakeS3>) {
    let state = Arc::new(FakeS3::default());

    let app = Router::new()
        .fallback(get(get_object))
        .with_state(state.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");

    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("fake s3 serve");
    });

    (format!("http://127.0.0.1:{}", addr.port()), state)
}

async fn get_object(
    State(state): State<Arc<FakeS3>>,
    uri: Uri,
    headers: HeaderMap,
) -> (StatusCode, Bytes) {
    let raw_path = uri.path().to_string();
    let raw_query = uri.query().unwrap_or("").to_string();
    let host = headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let expected_secret = SECRET_KEY;
    let result = verify_presigned(&raw_path, &raw_query, &host, expected_secret, now);
    if result != VerifyResult::Ok {
        eprintln!("FAKE_S3 REJECT path={raw_path:?} host={host:?} -> {result:?}");
        return (
            StatusCode::FORBIDDEN,
            Bytes::from(format!("{{\"error\":\"{result:?}\"}}").into_bytes()),
        );
    }

    let objects = state.objects.lock().await;
    match objects.get(&raw_path) {
        Some(data) => (StatusCode::OK, Bytes::from(data.clone())),
        None => (
            StatusCode::NOT_FOUND,
            Bytes::from_static(b"{\"error\":\"NoSuchKey\"}"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amz_date_parsing() {
        assert_eq!(parse_amz_date("19700101T000000Z"), Some(0));
        assert_eq!(parse_amz_date("20240101T000000Z"), Some(1_704_067_200));
        assert_eq!(parse_amz_date("bogus"), None);
        assert_eq!(parse_amz_date("20241301T000000Z"), None);
    }

    #[test]
    fn percent_decode_roundtrip() {
        assert_eq!(percent_decode("a%2Fb"), "a/b");
        assert_eq!(percent_decode("plain"), "plain");
        assert_eq!(percent_decode("100%"), "100%");
    }

    #[test]
    fn missing_signature_is_rejected() {
        assert_eq!(
            verify_presigned("/b/k", "", "h", SECRET_KEY, 0),
            VerifyResult::MissingSignature
        );
    }

    #[test]
    fn tampered_signature_is_rejected() {
        let q = "X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=ODTESTACCESSKEY0001%2F20240101%2Fus-east-1%2Fs3%2Faws4_request&X-Amz-Date=20240101T000000Z&X-Amz-Expires=300&X-Amz-SignedHeaders=host&X-Amz-Signature=deadbeef";
        assert_eq!(
            verify_presigned("/b/k", q, "h", SECRET_KEY, 1_704_067_200),
            VerifyResult::SignatureMismatch
        );
    }

    #[test]
    fn expired_is_rejected() {
        let q = "X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=ODTESTACCESSKEY0001%2F20240101%2Fus-east-1%2Fs3%2Faws4_request&X-Amz-Date=20240101T000000Z&X-Amz-Expires=300&X-Amz-SignedHeaders=host&X-Amz-Signature=x";
        assert_eq!(
            verify_presigned("/b/k", q, "h", SECRET_KEY, 1_704_067_200 + 10_000),
            VerifyResult::Expired
        );
    }

    #[test]
    fn wrong_access_key_is_rejected() {
        let q = "X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=WRONGKEY%2F20240101%2Fus-east-1%2Fs3%2Faws4_request&X-Amz-Date=20240101T000000Z&X-Amz-Expires=300&X-Amz-SignedHeaders=host&X-Amz-Signature=x";
        assert_eq!(
            verify_presigned("/b/k", q, "h", SECRET_KEY, 1_704_067_200),
            VerifyResult::BadCredential
        );
    }
}
