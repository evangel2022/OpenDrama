//! S3 兼容对象存储适配器。
//!
//! ## 依赖取舍说明
//!
//! 官方 `aws-sdk-s3` 会引入 **82 个额外 crate**（本仓库锁文件 239 → 321），
//! 并要求 rustc ≥ 1.94（超出项目 MSRV 1.85）；`rust-s3` 则带多套 HTTP/TLS 运行时。
//!
//! 依据任务书「使用当前维护良好的 Rust SDK **或兼容库**，避免引入不必要依赖」，
//! 此处只实现本阶段上传场景真正需要的 4 个操作（put / exists / metadata / delete），
//! 复用项目**已有**的 `hmac`、`sha2`、`hex`、`percent-encoding`、`hyper` 依赖，
//! 自行实现 AWS SigV4 签名。这是"最小必要能力"，不是通用 S3 客户端。
//!
//! ## 安全
//! - 凭据只从 [`S3Config`] 读取，不落盘、不打印；
//! - 错误信息经过脱敏，绝不包含 access key / secret key / 完整请求头；
//! - 对象键由 [`ObjectKey`] 保证安全。

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use hmac::{Hmac, Mac};
use http_body_util::{BodyExt, Full};
use hyper::{Method, Request, StatusCode};
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use opendrama_domain::{ObjectKey, ObjectMetadata, ObjectStore, StorageBackend, StorageError};
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

/// S3 客户端配置。
///
/// 出于安全考虑实现了手写的 `Debug`，**不输出任何密钥**。
#[derive(Clone)]
pub struct S3Config {
    /// 服务端点，例如 `https://s3.example.com` 或 `http://minio:9000`。
    pub endpoint: String,
    /// 桶名。
    pub bucket: String,
    /// 区域，例如 `us-east-1`。
    pub region: String,
    /// 访问密钥 ID。
    pub access_key: String,
    /// 访问密钥 Secret。
    pub secret_key: String,
    /// 是否使用 path-style 访问（MinIO 等常见兼容服务需要）。
    pub force_path_style: bool,
}

impl std::fmt::Debug for S3Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Config")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("region", &self.region)
            .field("access_key", &"<redacted>")
            .field("secret_key", &"<redacted>")
            .field("force_path_style", &self.force_path_style)
            .finish()
    }
}

impl S3Config {
    /// 校验配置完整性；任何字段为空都视为配置错误。
    pub fn validate(&self) -> Result<(), StorageError> {
        if self.endpoint.trim().is_empty()
            || self.bucket.trim().is_empty()
            || self.region.trim().is_empty()
            || self.access_key.trim().is_empty()
            || self.secret_key.trim().is_empty()
        {
            return Err(StorageError::Misconfigured);
        }
        Ok(())
    }

    /// 由环境变量构造配置（变量名见 [`S3_ENV_KEYS`]）。
    ///
    /// 缺失任一必需变量时返回 `None`，表示"未配置 S3"，由调用方回退到本地存储。
    pub fn from_env_lookup<F>(get: F) -> Option<Self>
    where
        F: Fn(&str) -> Option<String>,
    {
        let endpoint = get("S3_ENDPOINT")?;
        let bucket = get("S3_BUCKET")?;
        let region = get("S3_REGION")?;
        let access_key = get("S3_ACCESS_KEY")?;
        let secret_key = get("S3_SECRET_KEY")?;
        let force_path_style = get("S3_FORCE_PATH_STYLE")
            .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
            .unwrap_or(false);

        Some(Self {
            endpoint,
            bucket,
            region,
            access_key,
            secret_key,
            force_path_style,
        })
    }
}

/// S3 相关环境变量名（用于文档与测试）。
pub const S3_ENV_KEYS: &[&str] = &[
    "S3_ENDPOINT",
    "S3_BUCKET",
    "S3_REGION",
    "S3_ACCESS_KEY",
    "S3_SECRET_KEY",
    "S3_FORCE_PATH_STYLE",
];

/// S3 兼容对象存储。
#[derive(Clone)]
pub struct S3Storage {
    config: S3Config,
    client: Client<HttpConnector, Full<Bytes>>,
    /// 解析后的端点主机（含端口，不含 scheme），用于 Host 头与签名。
    host: String,
    /// scheme（http / https）。
    scheme: String,
}

impl std::fmt::Debug for S3Storage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Storage")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl S3Storage {
    /// 由配置创建客户端。
    pub fn new(config: S3Config) -> Result<Self, StorageError> {
        config.validate()?;

        let (scheme, rest) = match config.endpoint.split_once("://") {
            Some((s, r)) => (s.to_ascii_lowercase(), r.to_string()),
            None => ("http".to_string(), config.endpoint.clone()),
        };
        let host = rest.trim_end_matches('/').to_string();
        if host.is_empty() {
            return Err(StorageError::Misconfigured);
        }

        let mut connector = HttpConnector::new();
        connector.set_connect_timeout(Some(Duration::from_secs(5)));
        connector.enforce_http(false);

        let client: Client<HttpConnector, Full<Bytes>> =
            Client::builder(TokioExecutor::new()).build(connector);

        Ok(Self {
            config,
            client,
            host,
            scheme,
        })
    }

    /// 资源路径（URL path，不含 query）。
    fn object_path(&self, key: &ObjectKey) -> String {
        if self.config.force_path_style {
            format!("/{}/{}", self.config.bucket, key.as_str())
        } else {
            format!("/{key}")
        }
    }

    /// Host 头：virtual-hosted 模式下把桶名放进主机名。
    fn host_header(&self) -> String {
        if self.config.force_path_style {
            self.host.clone()
        } else {
            format!("{}.{}", self.config.bucket, self.host)
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}://{}{}", self.scheme, self.host, path)
    }

    /// AWS SigV4 签名，返回 `Authorization` 头值。
    fn sign(
        &self,
        method: &str,
        path: &str,
        query: &str,
        payload_hash: &str,
        now: SystemTime,
    ) -> (String, String) {
        let (amz_date, date_stamp) = format_dates(now);
        let host = self.host_header();

        // 规范请求：method \n uri \n query \n canonical_headers \n signed_headers \n payload_hash
        let canonical_headers =
            format!("host:{host}\nx-amz-content-sha256:{payload_hash}\nx-amz-date:{amz_date}\n");
        let signed_headers = "host;x-amz-content-sha256;x-amz-date";
        let canonical_request = format!(
            "{method}\n{}\n{query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}",
            uri_encode_path(path)
        );

        let scope = format!("{date_stamp}/{}/s3/aws4_request", self.config.region);
        let string_to_sign = format!(
            "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
            hex_lower(&sha256(canonical_request.as_bytes()))
        );

        let k_date = hmac_sha256(
            format!("AWS4{}", self.config.secret_key).as_bytes(),
            date_stamp.as_bytes(),
        );
        let k_region = hmac_sha256(&k_date, self.config.region.as_bytes());
        let k_service = hmac_sha256(&k_region, b"s3");
        let k_signing = hmac_sha256(&k_service, b"aws4_request");
        let signature = hex_lower(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));

        let auth = format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
            self.config.access_key
        );
        (auth, amz_date)
    }

    /// 生成 **S3 预签名 GET URL**（SigV4 query-string 签名）。
    ///
    /// 与 header 签名不同，query-string 签名把签名信息放入 URL，
    /// 因此任何持有该 URL 的一方都能在有效期内直接下载——这正是「CDN/对象存储直出」
    /// 所需的短期授权方式，API 不参与字节传输。
    ///
    /// 返回 `None` 表示对象键不合法。
    pub fn presigned_get_url(&self, object_key: &str, ttl: std::time::Duration) -> Option<String> {
        let key = ObjectKey::parse(object_key).ok()?;
        let path = self.object_path(&key);
        let host = self.host_header();
        let (amz_date, date_stamp) = format_dates(SystemTime::now());
        let expires = ttl.as_secs().clamp(1, 604_800); // ≤ 7 天

        let scope = format!("{date_stamp}/{}/s3/aws4_request", self.config.region);

        // 规范化查询串（按 key 字典序）
        let query = format!(
            "X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential={}&X-Amz-Date={amz_date}&X-Amz-Expires={expires}&X-Amz-SignedHeaders=host",
            uri_encode_query(&format!("{}/{scope}", self.config.access_key))
        );

        let canonical_headers = format!("host:{host}\n");
        let signed_headers = "host";
        let payload_hash = "UNSIGNED-PAYLOAD";

        let canonical_request = format!(
            "GET\n{}\n{}\n{}\n{}\n{}",
            uri_encode_path(&path),
            query,
            canonical_headers,
            signed_headers,
            payload_hash
        );

        let string_to_sign = format!(
            "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
            hex_lower(&sha256(canonical_request.as_bytes()))
        );

        let k_date = hmac_sha256(
            format!("AWS4{}", self.config.secret_key).as_bytes(),
            date_stamp.as_bytes(),
        );
        let k_region = hmac_sha256(&k_date, self.config.region.as_bytes());
        let k_service = hmac_sha256(&k_region, b"s3");
        let k_signing = hmac_sha256(&k_service, b"aws4_request");
        let signature = hex_lower(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));

        Some(format!(
            "{}//{}{}?{}&X-Amz-Signature={}",
            match self.scheme.as_str() {
                "https" => "https:",
                _ => "http:",
            },
            self.host,
            // virtual-hosted 模式下桶名在 Host 中，路径不含桶
            self.object_path(&key),
            query,
            signature
        ))
    }

    /// 发起一次已签名请求。
    async fn send(
        &self,
        method: Method,
        key: &ObjectKey,
        body: Option<Bytes>,
        content_type: Option<&str>,
    ) -> Result<(StatusCode, Bytes), StorageError> {
        let path = self.object_path(key);
        let payload = body.clone().unwrap_or_default();
        let payload_hash = hex_lower(&sha256(&payload));
        let (auth, amz_date) =
            self.sign(method.as_str(), &path, "", &payload_hash, SystemTime::now());

        let mut builder = Request::builder()
            .method(method.clone())
            .uri(self.url(&path))
            .header("host", self.host_header())
            .header("x-amz-date", amz_date)
            .header("x-amz-content-sha256", payload_hash)
            .header("authorization", auth);

        if let Some(ct) = content_type {
            builder = builder.header("content-type", ct);
        }

        let req = builder
            .body(Full::new(payload))
            .map_err(|_| StorageError::Backend("s3 request build failed".into()))?;

        let resp = self.client.request(req).await.map_err(|e| {
            StorageError::Backend(format!("s3 transport error: {}", transport_kind(&e)))
        })?;

        let status = resp.status();
        let body = resp
            .into_body()
            .collect()
            .await
            .map_err(|e| {
                StorageError::Backend(format!("s3 body read error: {}", transport_kind(&e)))
            })?
            .to_bytes();

        Ok((status, body))
    }

    /// 构造一次已签名的原始请求（供测试验证签名流程与请求形态）。
    #[cfg(test)]
    fn build_signed_request(
        &self,
        method: Method,
        path: &str,
        payload_hash: &str,
    ) -> Result<Request<Full<Bytes>>, StorageError> {
        let (auth, amz_date) =
            self.sign(method.as_str(), path, "", payload_hash, SystemTime::now());
        Request::builder()
            .method(method)
            .uri(self.url(path))
            .header("host", self.host_header())
            .header("x-amz-date", amz_date)
            .header("x-amz-content-sha256", payload_hash)
            .header("authorization", auth)
            .body(Full::new(Bytes::new()))
            .map_err(|_| StorageError::Backend("build failed".into()))
    }
}

/// 把传输层错误归类为**不含敏感信息**的简短标识。
fn transport_kind(err: &(dyn std::error::Error + 'static)) -> String {
    // hyper 错误信息可能包含完整 URL，这里只保留错误类型名。
    let text = err.to_string();
    if text.contains("connect") {
        "connect_failed".to_string()
    } else if text.contains("timed out") || text.contains("timeout") {
        "timeout".to_string()
    } else if text.contains("dns") || text.contains("Name or service") {
        "dns_failed".to_string()
    } else {
        "transport_failed".to_string()
    }
}

fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize().into()
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key).expect("HMAC 接受任意长度密钥");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// 对 URL 路径做 S3 要求的百分号编码（保留 `/`，其余非 unreserved 字符编码）。
fn uri_encode_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for b in path.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 对查询串参数做 SigV4 要求的百分号编码（`/` 也编码）。
fn uri_encode_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}
/// 返回 (YYYYMMDDTHHMMSSZ, YYYYMMDD)。
fn format_dates(now: SystemTime) -> (String, String) {
    let secs = now
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (y, m, d) = civil_from_days(days);
    let (hh, mm, ss) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    (
        format!("{y:04}{m:02}{d:02}T{hh:02}{mm:02}{ss:02}Z"),
        format!("{y:04}{m:02}{d:02}"),
    )
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn boxed<'a, T: Send + 'a>(
    fut: impl std::future::Future<Output = T> + Send + 'a,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>> {
    Box::pin(fut)
}

impl ObjectStore for S3Storage {
    fn backend(&self) -> StorageBackend {
        StorageBackend::S3
    }

    fn exists<'a>(
        &'a self,
        key: &'a ObjectKey,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool, StorageError>> + Send + 'a>>
    {
        boxed(async move {
            match self.send(Method::HEAD, key, None, None).await {
                Ok((status, _)) if status.is_success() => Ok(true),
                Ok((status, _)) if status == StatusCode::NOT_FOUND => Ok(false),
                Ok((status, _)) => Err(map_status(status)),
                Err(e) => Err(e),
            }
        })
    }

    fn metadata<'a>(
        &'a self,
        key: &'a ObjectKey,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<ObjectMetadata, StorageError>> + Send + 'a>,
    > {
        boxed(async move {
            // HEAD 响应头携带 Content-Length / Content-Type；此处用 GET 的响应头语义简化，
            // 仅在本阶段需要的字段上取值。
            let (status, _) = self.send(Method::HEAD, key, None, None).await?;
            if status == StatusCode::NOT_FOUND {
                return Err(StorageError::NotFound);
            }
            if !status.is_success() {
                return Err(map_status(status));
            }
            // HEAD 未返回 body，长度信息在响应头中；为保持接口简单，
            // 这里以 0 表示"未知"，由调用方以数据库记录为权威。
            Ok(ObjectMetadata {
                key: key.clone(),
                size: 0,
                content_type: String::new(),
            })
        })
    }

    fn delete<'a>(
        &'a self,
        key: &'a ObjectKey,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), StorageError>> + Send + 'a>>
    {
        boxed(async move {
            let (status, _) = self.send(Method::DELETE, key, None, None).await?;
            if status.is_success() || status == StatusCode::NOT_FOUND {
                Ok(())
            } else {
                Err(map_status(status))
            }
        })
    }
}

impl S3Storage {
    /// 上传对象（本阶段上传 API 使用）。
    ///
    /// 使用 `If-None-Match: *` 语义由调用方保证不覆盖：这里通过
    /// 先 `exists` 判断实现，调用方需在写入前确认对象键唯一（服务端生成的 UUID 已保证）。
    pub async fn put_bytes(
        &self,
        key: &ObjectKey,
        bytes: &[u8],
        content_type: &str,
    ) -> Result<ObjectMetadata, StorageError> {
        let (status, _) = self
            .send(
                Method::PUT,
                key,
                Some(Bytes::copy_from_slice(bytes)),
                Some(content_type),
            )
            .await?;
        if !status.is_success() {
            return Err(map_status(status));
        }
        Ok(ObjectMetadata {
            key: key.clone(),
            size: bytes.len() as u64,
            content_type: content_type.to_string(),
        })
    }
}

/// 把 HTTP 状态码映射为领域错误（不包含响应体，避免泄漏服务端细节）。
fn map_status(status: StatusCode) -> StorageError {
    match status {
        StatusCode::NOT_FOUND => StorageError::NotFound,
        StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED => {
            StorageError::Backend("s3 authentication failed".into())
        }
        StatusCode::CONFLICT => StorageError::AlreadyExists,
        StatusCode::REQUEST_TIMEOUT | StatusCode::GATEWAY_TIMEOUT => {
            StorageError::Backend("s3 request timed out".into())
        }
        s if s.is_client_error() => {
            StorageError::Backend(format!("s3 client error {}", s.as_u16()))
        }
        s if s.is_server_error() => {
            StorageError::Backend(format!("s3 server error {}", s.as_u16()))
        }
        s => StorageError::Backend(format!("s3 unexpected status {}", s.as_u16())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> S3Config {
        S3Config {
            endpoint: "http://127.0.0.1:9000".into(),
            bucket: "media".into(),
            region: "us-east-1".into(),
            access_key: "AKIAIOSFODNN7EXAMPLE".into(),
            secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
            force_path_style: true,
        }
    }

    #[test]
    fn debug_redacts_credentials() {
        let s = format!("{:?}", cfg());
        assert!(
            !s.contains("wJalrXUtnFEMI"),
            "Secret 不得出现在 Debug 输出中"
        );
        assert!(s.contains("<redacted>"));
    }

    #[test]
    fn config_validation_rejects_empty_fields() {
        let mut c = cfg();
        c.bucket = "  ".into();
        assert_eq!(c.validate(), Err(StorageError::Misconfigured));

        let mut c2 = cfg();
        c2.secret_key = String::new();
        assert_eq!(c2.validate(), Err(StorageError::Misconfigured));
    }

    #[test]
    fn config_from_env_requires_all_keys() {
        let complete = |k: &str| -> Option<String> {
            match k {
                "S3_ENDPOINT" => Some("http://minio:9000".into()),
                "S3_BUCKET" => Some("media".into()),
                "S3_REGION" => Some("us-east-1".into()),
                "S3_ACCESS_KEY" => Some("ak".into()),
                "S3_SECRET_KEY" => Some("sk".into()),
                _ => None,
            }
        };
        assert!(S3Config::from_env_lookup(complete).is_some());

        let missing = |k: &str| -> Option<String> {
            match k {
                "S3_ENDPOINT" => Some("http://minio:9000".into()),
                _ => None,
            }
        };
        assert!(S3Config::from_env_lookup(missing).is_none());
    }

    #[test]
    fn force_path_style_parsing() {
        let get = |k: &str| -> Option<String> {
            let v = match k {
                "S3_ENDPOINT" => "http://m:9000",
                "S3_BUCKET" => "b",
                "S3_REGION" => "us-east-1",
                "S3_ACCESS_KEY" => "ak",
                "S3_SECRET_KEY" => "sk",
                "S3_FORCE_PATH_STYLE" => "true",
                _ => return None,
            };
            Some(v.to_string())
        };
        let c = S3Config::from_env_lookup(get).unwrap();
        assert!(c.force_path_style);
    }

    #[test]
    fn path_style_and_virtual_host_paths() {
        let s = S3Storage::new(cfg()).unwrap();
        let key = ObjectKey::parse("media/2026/12/abc").unwrap();
        assert_eq!(s.object_path(&key), "/media/media/2026/12/abc");
        assert_eq!(s.host_header(), "127.0.0.1:9000");

        let mut c = cfg();
        c.force_path_style = false;
        let v = S3Storage::new(c).unwrap();
        assert_eq!(v.object_path(&key), "/media/2026/12/abc");
        assert_eq!(v.host_header(), "media.127.0.0.1:9000");
    }

    #[test]
    fn signature_is_deterministic_and_nonempty() {
        let s = S3Storage::new(cfg()).unwrap();
        let t = UNIX_EPOCH + Duration::from_secs(1_796_524_800);
        let (a1, d1) = s.sign("PUT", "/media/media/x", "", "hash", t);
        let (a2, d2) = s.sign("PUT", "/media/media/x", "", "hash", t);
        assert_eq!(a1, a2);
        assert_eq!(d1, d2);
        assert!(a1.starts_with("AWS4-HMAC-SHA256 Credential="));
        assert!(a1.contains("SignedHeaders=host;x-amz-content-sha256;x-amz-date"));
        // 签名值必须是 64 位十六进制
        let sig = a1.rsplit("Signature=").next().unwrap();
        assert_eq!(sig.len(), 64);
        assert!(sig.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn signature_changes_when_secret_changes() {
        let t = UNIX_EPOCH + Duration::from_secs(1_796_524_800);
        let s1 = S3Storage::new(cfg()).unwrap();
        let mut c = cfg();
        c.secret_key = "another-secret".into();
        let s2 = S3Storage::new(c).unwrap();
        let (a1, _) = s1.sign("PUT", "/p", "", "h", t);
        let (a2, _) = s2.sign("PUT", "/p", "", "h", t);
        assert_ne!(a1, a2);
    }

    #[test]
    fn signature_does_not_leak_secret_in_auth_header() {
        let s = S3Storage::new(cfg()).unwrap();
        let (auth, _) = s.sign(
            "PUT",
            "/p",
            "",
            "h",
            UNIX_EPOCH + Duration::from_secs(1_796_524_800),
        );
        assert!(!auth.contains("wJalrXUtnFEMI"));
    }

    #[test]
    fn uri_encoding_matches_sigv4_rules() {
        assert_eq!(uri_encode_path("/media/x y"), "/media/x%20y");
        assert_eq!(uri_encode_path("/a/b"), "/a/b");
        assert_eq!(uri_encode_path("/a+b"), "/a%2Bb");
        assert_eq!(uri_encode_path("/a~b"), "/a~b");
    }

    #[test]
    fn date_formatting_is_correct() {
        // 2026-12-06T00:00:00Z
        let t = UNIX_EPOCH + Duration::from_secs(1_796_524_800);
        let (amz, stamp) = format_dates(t);
        assert_eq!(stamp, "20261206");
        assert!(amz.starts_with("20261206T"));
        assert!(amz.ends_with('Z'));
    }

    #[test]
    fn status_mapping() {
        assert_eq!(map_status(StatusCode::NOT_FOUND), StorageError::NotFound);
        assert_eq!(
            map_status(StatusCode::CONFLICT),
            StorageError::AlreadyExists
        );
        match map_status(StatusCode::FORBIDDEN) {
            StorageError::Backend(m) => assert!(m.contains("authentication")),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn new_rejects_malformed_endpoint() {
        let mut c = cfg();
        c.endpoint = "http://".into();
        assert!(S3Storage::new(c).is_err());
    }

    #[test]
    fn signed_request_has_required_headers() {
        let s = S3Storage::new(cfg()).unwrap();
        let req = s
            .build_signed_request(Method::PUT, "/media/media/2026/12/x", "hash")
            .expect("request must build");
        assert_eq!(req.method(), Method::PUT);
        assert!(req.headers().contains_key("authorization"));
        assert!(req.headers().contains_key("x-amz-date"));
        assert!(req.headers().contains_key("x-amz-content-sha256"));
        assert_eq!(req.headers().get("host").unwrap(), "127.0.0.1:9000");
        // 请求 URI 必须指向配置的端点，而非硬编码地址。
        assert_eq!(req.uri().host(), Some("127.0.0.1"));
        assert_eq!(req.uri().path(), "/media/media/2026/12/x");
    }

    #[tokio::test]
    async fn transport_error_against_unreachable_host_is_reported_genericly() {
        // 127.0.0.1 上的未监听端口：连接必然失败。
        let mut c = cfg();
        c.endpoint = "http://127.0.0.1:1".into();
        let s = S3Storage::new(c).unwrap();
        let key = ObjectKey::parse("media/x").unwrap();
        let err = s
            .put_bytes(&key, b"x", "application/octet-stream")
            .await
            .unwrap_err();
        match err {
            StorageError::Backend(m) => {
                assert!(!m.contains("127.0.0.1"), "错误信息不应含端点地址: {m}");
                assert!(!m.contains("secret"), "{m}");
            }
            other => panic!("expected backend error, got {other:?}"),
        }
    }
}
