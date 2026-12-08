# API 使用说明 — OpenDrama Engine Community 0.1.0

Base URL: `http://<host>:<PORT>`（默认 `PORT=8080`）

所有响应为 JSON。错误响应统一结构：

```json
{ "error": { "code": "string", "message": "string" } }
```

---

## 0. 认证

受保护接口需要 HTTP 头：

```
Authorization: Bearer <token>
```

**Community 0.1.0 尚未提供用户注册/登录 API。** 首次部署后需直接写入数据库创建主体与令牌：

```sql
-- 1. 创建主体
INSERT INTO principal (name) VALUES ('my-user') RETURNING id;

-- 2. 为令牌计算 SHA-256（明文永不落库）
--    echo -n 'odk_你的随机令牌' | sha256sum
INSERT INTO api_token (principal_id, token_hash)
VALUES ('<上一步的 id>', '<64位sha256>');
```

令牌要求：长度 ≥ 32 字符，不含空白与控制字符。建议 `odk_` + 随机十六进制。

### 认证错误

| 场景 | HTTP | code |
|---|---|---|
| 无 `Authorization` 头 | 401 | `unauthorized` |
| scheme 非 `Bearer` | 401 | `unauthorized` |
| 令牌过短/含非法字符 | 401 | `unauthorized` |
| 令牌不存在 / 已撤销 / 已过期 | 401 | `unauthorized` |
| 主体已禁用 | 401 | `unauthorized` |
| 服务端未启用认证 | 503 | `auth_not_configured` |

> 所有「令牌无效」情形返回**完全相同**的响应，避免泄漏令牌是否存在。

---

## 1. 健康检查

### `GET /healthz`

无需认证。

```json
{
  "status": "ok",
  "api": { "status": "ok" },
  "database": { "status": "ok", "latency_ms": 0.79 },
  "build": { "name": "opendrama-api", "version": "0.1.0" }
}
```

数据库不可用时 `status` 为 `degraded`，`database.status` 为 `error` 并带 `error` 字段。

---

## 2. 内容查询（只读，无需认证）

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/api/v1/categories` | 分类列表 |
| GET | `/api/v1/dramas` | 短剧列表（分页/筛选/排序） |
| GET | `/api/v1/dramas/{id}` | 短剧详情 |
| GET | `/api/v1/dramas/{id}/episodes` | 剧集列表 |
| GET | `/api/v1/tags` | 标签列表 |

分页参数：`?page=1&page_size=20`

---

## 3. 媒体上传（需认证）

### `POST /api/v1/uploads`

`multipart/form-data`，字段名必须为 `file`。

```bash
curl -X POST http://127.0.0.1:8080/api/v1/uploads \
  -H "Authorization: Bearer $TOKEN" \
  -F "file=@movie.mp4;type=video/mp4"
```

**限制：**

| 项 | 值 |
|---|---|
| 单文件最大 | 256 MiB |
| 允许的 MIME | `video/mp4`, `video/quicktime`, `video/x-matroska`, `video/webm` 等 |
| 拒绝 | 空文件、可执行内容、非白名单类型 |

MIME 由**内容嗅探**决定，不信任客户端声明。

**成功响应（200）：**

```json
{
  "item": {
    "id": "37090c67-8f35-4bcb-9b01-99a5ea1a1652",
    "object_key": "media/2026/12/f50644766a2843cb898c5ab2176836ce",
    "original_filename": "source.mp4",
    "content_type": "video/mp4",
    "file_size": 903583,
    "checksum": "9e55a1194e5198b17f0a7cdaee3282b2a3b1455318876949ef47e70eee38ae6c",
    "storage_backend": "local",
    "upload_status": "completed",
    "created_at": "2026-12-08T00:45:27Z",
    "updated_at": "2026-12-08T00:45:27Z"
  }
}
```

### `GET /api/v1/uploads/{id}`

需认证，**只能查询自己拥有的资产**。他人资产返回 `403 forbidden`。

---

## 4. 媒体状态

| 方法 | 路径 | 认证 | 说明 |
|---|---|---|---|
| GET | `/api/v1/media/{id}` | 否 | 媒体资产状态 |
| GET | `/api/v1/media/{id}/processing` | 否 | 处理任务状态与产物汇总 |

处理状态取值：`pending` / `processing` / `ready` / `failed` / `cancelled`

> **READY 判定**：仅当存在 `origin='real'` 的 HLS 产物（master + media playlist + 至少一个分片）时才算就绪。Mock 产物永远不会满足。

---

## 5. 播放授权（需认证）

### 5.1 签发播放令牌

#### `POST /api/v1/media/{id}/playback-grant`

```bash
curl -X POST http://127.0.0.1:8080/api/v1/media/$ASSET/playback-grant \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"ttl_seconds": 3600}'
```

`ttl_seconds` 可选，范围 **60 ~ 14400**（默认 3600）。

**成功（200）：**

```json
{
  "token": "odp_beb2cd6c96764836ab837d73d5ddcdff4b426c69c0d84af79713a59d29ac42ed",
  "expires_at": "2026-12-08T01:45:36Z",
  "ttl_seconds": 3600,
  "master_playlist_path": "master.m3u8"
}
```

**失败情形：**

| 场景 | HTTP | code |
|---|---|---|
| 未认证 | 401 | `unauthorized` |
| 资产不存在（含猜测的随机 ID） | 404 | `not_found` |
| **资产不属于调用者** | 403 | `forbidden` |
| 无真实可播放产物 | 404 | `not_found` |
| `ttl_seconds` 越界 | 400 | `bad_request` |

> **安全要点**：仅凭媒体 ID **无法**取得播放权限——必须同时通过认证与归属校验。

### 5.2 获取播放资源

#### `GET /api/v1/playback/{token}/{asset_id}/{path}`

`path` 为 `master.m3u8`、`index.m3u8` 或 `seg_00000.ts`。

```bash
curl -L "http://127.0.0.1:8080/api/v1/playback/$PB/$ASSET/master.m3u8"
```

**成功（302）**：重定向到对象存储预签名直链（**API 不代理视频字节**）。

**失败情形：**

| 场景 | HTTP | message |
|---|---|---|
| 令牌格式错误 | 401 | `malformed playback token` |
| 令牌不存在 | 401 | `playback grant not found` |
| 令牌已过期 | 403 | `playback token has expired` |
| 授权已撤销 | 403 | `playback grant has been revoked` |
| **跨资产复用令牌** | 403 | `token does not match media asset` |
| 路径越界（`../` 等） | 403 | `path outside granted scope` |
| 对象未登记 | 404 | `media object not found` |
| Mock 产物 | 404 | `media object not playable` |

**成功响应取决于存储后端：**

| 后端 | 状态码 | 行为 |
|---|---|---|
| **S3** | **302** | `Location` 指向预签名直链，API 不传输字节 |
| **本地** | **200** | API 受控返回媒体字节（见下） |

### 本地后端的受控交付

本地文件存储没有可直连的存储服务，因此授权通过后由本接口直接返回内容：

- **Playlist**：返回 `Content-Type: application/vnd.apple.mpegurl`，
  其中的分片/variant URI 会被**重写**为指向本交付端点：
  ```
  #EXTM3U
  #EXT-X-STREAM-INF:BANDWIDTH=2621064
  /api/v1/playback/odp_xxx/<asset_id>/index.m3u8
  ```
  播放器据此继续请求，每个分片都会**再次执行完整的授权校验**。
- **分片**：返回 `Content-Type: video/mp2t`。
- 响应头包含 `Accept-Ranges: bytes`、`X-Content-Type-Options: nosniff`，
  以及全局统一的 `Referrer-Policy: no-referrer`（见下节），

  playlist 用 `Cache-Control: no-store`，分片用 `private, max-age=60`。
- **不会暴露本地文件路径**，也**不会**降级为公开 URL。

### HEAD 与 Range

| 请求 | 行为 |
|---|---|
| `HEAD` | 200，返回完整响应头（含 `Content-Length`），无响应体 |
| `GET` + `Range: bytes=0-187` | 206，`Content-Range: bytes 0-187/<total>` |
| `GET` + 非法/越界 Range | 416 |

### 全局安全响应头

**每一个** API 响应（包括 Playlist、Segment、错误响应、404、302 重定向）
都会带：

| 头 | 值 | 作用 |
|---|---|---|
| `Referrer-Policy` | `no-referrer` | 播放令牌嵌在交付 URI 路径中，此头阻止其经由 `Referer` 外泄 |
| `X-Content-Type-Options` | `nosniff` | 防止 MIME 嗅探 |

由 `crates/api/src/security.rs` 的全局中间件统一追加，**没有路由可以绕过**，
错误响应与重定向同样覆盖。

### 日志脱敏

请求日志（`tower_http::trace`）记录的是**脱敏后的 URI**：

```
/api/v1/playback/<redacted>/425e3bef-3173-4bce-8dba-11e5d264ad9c/seg_00000.ts
```

令牌段被替换为 `<redacted>`，但端点、资产 ID 与文件名保留，因此日志仍可用于诊断，
同时**不记录任何凭证**。脱敏由 `security::redact_uri` 统一实现，
对 INFO / DEBUG / TRACE 各级别均生效。

> 即使把日志级别调到 `tower_http=debug` 或 `trace`，也不会出现完整播放令牌。

> ⚠️ **安全边界不变**：无论哪种后端，都只允许访问
> **已登记为该资产产物**且 `origin='real'` 的对象，客户端无法指定任意 ObjectKey。

---

## 6. 错误码汇总

| code | HTTP | 含义 |
|---|---|---|
| `bad_request` | 400 | 请求参数不合法 |
| `unauthorized` | 401 | 未认证或凭据无效 |
| `forbidden` | 403 | 已认证但无权限 |
| `not_found` | 404 | 资源不存在 |
| `payload_too_large` | 413 | 上传超出大小限制 |
| `playback_denied` | 401/403 | 播放授权被拒绝 |
| `auth_not_configured` | 503 | 服务端未启用认证 |
| `storage_error` | 500 | 存储层错误 |
| `database_error` | 500 | 数据库错误 |
| `internal_error` | 500 | 内部错误 |

内部错误不会把数据库/存储细节暴露给调用方，只记录到服务端日志。

---

## 7. 完整流程示例

```bash
API=http://127.0.0.1:8080
TOKEN=<your-api-token>

# 1. 上传
ASSET=$(curl -s -X POST "$API/api/v1/uploads" \
  -H "Authorization: Bearer $TOKEN" \
  -F "file=@movie.mp4;type=video/mp4" | jq -r .item.id)

# 2. 等待 Worker 处理（任务由内容侧触发或直接插入 media_task）
curl -s "$API/api/v1/media/$ASSET/processing" | jq

# 3. 申请播放令牌
PB=$(curl -s -X POST "$API/api/v1/media/$ASSET/playback-grant" \
  -H "Authorization: Bearer $TOKEN" | jq -r .token)

# 4. 获取播放列表（需 S3 后端）
curl -L "$API/api/v1/playback/$PB/$ASSET/master.m3u8"
```

> **注意**：0.1.0 中「上传后自动创建转码任务」尚未串联到上传接口，
> 需由内容侧写入 `media_task` 触发（参见 `docs/RELEASE-CHECKLIST.md`）。
