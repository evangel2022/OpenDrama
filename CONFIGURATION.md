# CONFIGURATION.md — OpenDrama Engine 配置参考

Community 0.1.0 的全部配置通过**环境变量**提供。示例见 `.env.example`。

---

## 1. 数据库

| 变量 | 必需 | 默认 | 说明 |
|---|---|---|---|
| `DATABASE_URL` | ✅ | — | PostgreSQL 连接串，例 `postgres://user:pass@host:5432/db` |

**API 与 Worker 都需要此变量。** 缺失时进程以明确错误退出。

---

## 2. API 服务

| 变量 | 必需 | 默认 | 说明 |
|---|---|---|---|
| `PORT` | — | `8080` | 监听端口 |
| `RUST_LOG` | — | `info` | 日志过滤，例 `info,tower_http=debug` |

**监听地址**固定为 `0.0.0.0:<PORT>`。

---

## 3. 媒体存储

| 变量 | 必需 | 默认 | 说明 |
|---|---|---|---|
| `MEDIA_STORAGE_BACKEND` | — | 自动 | `local` 或 `s3`。留空时：S3 配置齐全则用 s3，否则 local |
| `MEDIA_STORAGE_ROOT` | — | `./data/media` | 本地存储根目录（仅 local 后端） |

### S3 兼容对象存储（可选）

| 变量 | 说明 |
|---|---|
| `S3_ENDPOINT` | 端点，例 `http://minio:9000` |
| `S3_BUCKET` | 桶名 |
| `S3_REGION` | 区域，例 `us-east-1` |
| `S3_ACCESS_KEY` | 访问密钥 ID |
| `S3_SECRET_KEY` | 访问密钥 Secret |
| `S3_FORCE_PATH_STYLE` | `true` 时使用 path-style（MinIO 等需要） |

> ⚠️ **S3 后端未与真实 AWS/MinIO 端点做过互通验证。**
> 内部 SigV4 实现有独立验签测试，但生产使用前请自行验证。
>
> **本地存储后端的播放交付方式**：本地文件存储没有可直连的存储服务，
> 因此 `signed_download_url()` 返回 `None`，播放接口改为**受控返回字节**
> ——先完成令牌/归属/过期/撤销/路径校验，且只允许访问已登记的 `origin='real'` 产物。
> 该路径**不会**降级为公开 URL，也不会暴露本地文件路径。
>
> S3 后端仍走 302 预签名直链，API 不传输媒体字节。
>
> **本地交付的内存上限（固定值，不可配置）**：本地读取会把整个对象读入内存。
> 单个对象超过 MAX_LOCAL_READ_BYTES（**32 MiB**，定义于 crates/api/src/storage/mod.rs）
> 时，读取会被**拒绝且不发生分配**，交付层返回 HTTP 500。
> 该限制仅作用于本地后端；S3 后端走预签名直链，不受影响。
> 32 MiB 足以覆盖 WORKER_HLS_TIME 上限（30 秒）下的常规分片；
> 若需交付更大的单对象，请改用 S3 兼容存储，而不是提高此常量。

---

## 4. Worker

### 4.1 基本

| 变量 | 必需 | 默认 | 说明 |
|---|---|---|---|
| `WORKER_ID` | — | `worker-<uuid>` | Worker 标识，写入任务表用于 fencing |
| `WORKER_RUST_LOG` | — | `info` | Worker 日志过滤 |
| `WORKER_POLL_INTERVAL_MS` | — | `2000` | 轮询间隔 |
| `WORKER_MAX_CONCURRENCY` | — | `2` | 最大并发任务数 |
| `WORKER_WORK_ROOT` | — | 系统临时目录 | 任务隔离工作目录根 |
| `WORKER_ARTIFACT_ROOT` | — | `/app/data` | HLS 产物写入根 |

### 4.2 租约与超时

| 变量 | 必需 | 默认 | 说明 |
|---|---|---|---|
| `WORKER_LEASE_SECONDS` | — | `300` | 任务租约时长 |
| `WORKER_TASK_TIMEOUT_SECONDS` | — | `240` | 单任务处理超时 |

> ⚠️ **约束**：`WORKER_TASK_TIMEOUT_SECONDS` **必须 ≤ `WORKER_LEASE_SECONDS`**，
> 否则配置校验失败，Worker 拒绝启动。

### 4.3 FFmpeg 运行时

| 变量 | 必需 | 默认 | 说明 |
|---|---|---|---|
| `WORKER_FFMPEG_PATH` | 推荐 | `ffmpeg` | ffmpeg 可执行文件路径 |
| `WORKER_FFPROBE_PATH` | 推荐 | `ffprobe` | ffprobe 可执行文件路径 |
| `WORKER_VIDEO_CODEC` | — | `mpeg4` | 视频编码器，**白名单**见下 |
| `WORKER_AUDIO_CODEC` | — | `aac` | 音频编码器 |
| `WORKER_HLS_TIME` | — | `6` | 分片时长（秒），范围 1..=30 |
| `WORKER_ALLOW_MOCK_PROCESSOR` | — | `false` | **仅测试**。`true` 时用 Mock，产物 `origin=mock`，**永不 READY** |

**视频编码器白名单：**

| 值 | 说明 |
|---|---|
| `h264_nvenc` | NVIDIA GPU 硬件编码（推荐，需 GPU + 驱动） |
| `h264_vaapi` | Intel/AMD VAAPI 硬件编码（需 `/dev/dri`） |
| `mpeg4` | 软件编码（LGPL 安全，但**不是**浏览器通用 HLS 编码） |

> ❌ **`libx264` 被显式拒绝**：它属 GPL，会破坏项目的 LGPL 分发条件。
> 在配置里写 `libx264` 会导致 Worker 启动失败。

**路径校验规则**：路径含 shell 元字符（`;` `|` `&` `$` 反引号 换行等）时拒绝启动。

### 4.4 资源限制（仅 Docker Compose 使用）

| 变量 | 默认 | 说明 |
|---|---|---|
| `WORKER_CPU_LIMIT` | `2` | 容器 CPU 限制 |
| `WORKER_MEMORY_LIMIT` | `1g` | 容器内存限制 |

---

## 5. 上传限制

以下为**代码常量**，不可通过环境变量调整：

| 项 | 值 |
|---|---|
| 单文件最大 | 256 MiB（`MAX_UPLOAD_BYTES`） |
| 请求体最大 | 257 MiB |
| 允许的 MIME | `video/mp4`, `video/quicktime`, `video/x-matroska`, `video/webm`, `application/octet-stream`（详见源码） |

---

## 6. 安全相关

### 6.1 API 令牌

- 通过 `Authorization: Bearer <token>` 传递
- 令牌**只以 SHA-256 哈希存库**，明文永不落库
- 最小长度 32 字符

### 6.2 播放令牌

- 前缀 `odp_`
- 有效期范围：60 秒 ~ 14400 秒（默认 3600）
- 绑定单个媒体资产，**不可跨资产复用**
- 存库时同样只保存哈希

### 6.3 认证未配置时的行为

当服务端未启用认证时，**受保护操作返回 503 而非放行**（默认拒绝原则）。

---

## 7. 最小配置示例

### 7.1 本地开发（无 GPU）

```bash
DATABASE_URL=postgres://opendrama:pass@127.0.0.1:5432/opendrama
PORT=8080
MEDIA_STORAGE_BACKEND=local
MEDIA_STORAGE_ROOT=./data/media
WORKER_ID=dev-worker
WORKER_ARTIFACT_ROOT=./data/artifacts
WORKER_WORK_ROOT=./data/work
WORKER_FFMPEG_PATH=/opt/ffmpeg-lgpl/bin/ffmpeg
WORKER_FFPROBE_PATH=/opt/ffmpeg-lgpl/bin/ffprobe
WORKER_VIDEO_CODEC=mpeg4
```

### 7.2 生产（GPU + S3）

```bash
DATABASE_URL=postgres://opendrama:STRONG_PASS@db.internal:5432/opendrama
PORT=8080
MEDIA_STORAGE_BACKEND=s3
S3_ENDPOINT=https://s3.example.com
S3_BUCKET=opendrama-media
S3_REGION=us-east-1
S3_ACCESS_KEY=...
S3_SECRET_KEY=...
S3_FORCE_PATH_STYLE=false
WORKER_ID=worker-prod-1
WORKER_LEASE_SECONDS=300
WORKER_TASK_TIMEOUT_SECONDS=240
WORKER_MAX_CONCURRENCY=4
WORKER_FFMPEG_PATH=/opt/ffmpeg-lgpl/bin/ffmpeg
WORKER_FFPROBE_PATH=/opt/ffmpeg-lgpl/bin/ffprobe
WORKER_VIDEO_CODEC=h264_nvenc
WORKER_HLS_TIME=6
```

---

## 8. 配置错误处理

| 情况 | 行为 |
|---|---|
| 缺 `DATABASE_URL` | API/Worker 退出码 **1**，日志说明缺失项 |
| FFmpeg 路径含 shell 元字符 | Worker 退出码 **1** |
| `WORKER_VIDEO_CODEC=libx264` | Worker 退出码 **1** |
| `WORKER_HLS_TIME` 越界 | Worker 退出码 **1** |
| 找不到 ffmpeg 且未允许 Mock | Worker 退出码 **2** |
| FFmpeg 为 GPL/nonfree 构建 | Worker 退出码 **3** |
| `task_timeout > lease` | Worker 退出码 **1** |

**所有配置错误都是启动期失败，不会静默降级。**
