# OpenDrama Engine

[English](README.md) · **简体中文**

轻量、高性能、可自托管的基础短剧引擎。

> **Community 0.1.0** — 可部署、可上传、可转码、可授权、可播放的最小可用版本。

---

## 定位

OpenDrama Engine 提供可复用的短剧核心能力：内容管理、媒体处理与播放授权。
它不是任何商业短剧平台的复制品。

设计原则：

1. **Performance First** — 所有性能目标必须通过实测验证。
2. **Lightweight** — 尽量减少运行时依赖、内存占用与部署复杂度。
3. **Release Early** — 优先交付可运行、可验证的最小版本。
4. **Modular** — 保持模块化，但不为未来假设提前引入复杂架构。
5. **Measurable** — 性能结论只来自实测数据。
6. **Open Source** — 清晰的许可证与第三方资产授权边界。

---

## 架构

![架构图](docs/assets/architecture.svg)

三个 crate：

| Crate | 职责 |
|---|---|
| `opendrama-domain` | 领域类型与纯业务规则 — 无 IO，无异步运行时 |
| `opendrama-media` | 任务调度、FFmpeg 处理器、产物仓库；构建 `opendrama-worker` 二进制 |
| `opendrama-api` | HTTP API、上传、播放授权、存储抽象、安全中间件 |

API 与 Worker 是**两个独立进程**。二者连接同一个 PostgreSQL 数据库与同一个
`ObjectStore` 后端。

---

## 功能矩阵（0.1.0）

| 能力 | 状态 | 说明 |
|---|---|---|
| 内容管理 API | ✅ | 分类、短剧、剧集、标签的只读查询（分页、筛选、排序） |
| 健康检查 | ✅ | `/healthz` 含数据库连通性与延迟 |
| **上传认证** | ✅ | Bearer 令牌；令牌仅存 SHA-256 哈希；按主体隔离归属 |
| **媒体上传** | ✅ | multipart，MIME 嗅探、可执行文件拒绝、SHA-256 校验、失败补偿 |
| **对象存储抽象** | ✅ | 本地文件 + S3 兼容（SigV4）后端 |
| **真实媒体转码** | ✅ | FFmpeg → HLS（playlist + 分片），支持 `h264_nvenc` 硬件编码 |
| **任务调度** | ✅ | 原子领取、租约、fencing、重试、崩溃恢复 |
| **播放授权** | ✅ | 短期令牌、绑定单一资产、过期/撤销、路径范围校验 |
| **本地 HLS 交付** | ✅ | playlist URI 重写、每分片独立授权、支持 `HEAD` 与 `Range` |
| **令牌脱敏与安全响应头** | ✅ | 全局 `Referrer-Policy: no-referrer`；请求日志 URI 统一脱敏 |

### 尚未实现（后续版本）

- 用户注册/登录 API — 当前主体与 API 令牌需直接写入数据库
  （见 [`docs/API.md`](docs/API.md)）
- ABR 多码率转码
- 推荐系统、管理后台
- 前端播放器

---

## 媒体处理流程

![媒体流水线](docs/assets/media-pipeline.svg)

**HLS 产物布局**

```
hls/<asset_id>/master.m3u8
hls/<asset_id>/index.m3u8
hls/<asset_id>/seg_00000.ts
```

**编码器**

- 默认 `mpeg4`（LGPL 安全）。
- 有 NVIDIA GPU 时建议 `h264_nvenc`。
- 支持可用的 VAAPI 硬件，使用 `h264_vaapi`。
- **`libx264` 被显式拒绝** — 它属 GPL，会给组合作品施加 GPL 条款；
  配置为 `libx264` 时 Worker 会拒绝启动。

**READY 判定** — 仅当存在真实 HLS 产物时资产才可发布
（`origin = 'real'`：master playlist、media playlist 与至少一个分片）。
Mock 产物（`origin = 'mock'`）仅用于管道测试记录，**永远不会**满足 READY 判定。

---

## 技术栈

![技术栈](docs/assets/technology-stack.svg)

| 层次 | 选型 |
|---|---|
| 语言 | Rust（edition 2021，MSRV 1.85） |
| HTTP | Axum 0.8、Tokio、tower-http |
| 数据库 | PostgreSQL 13+，通过 SQLx 0.8（编译期校验查询、内嵌迁移） |
| 媒体 | FFmpeg 7.x / 8.x，**必须为 LGPL 构建** |
| 存储 | 本地文件系统或 S3 兼容对象存储（SigV4） |

---

## 快速开始

### 前置条件

- Linux（已验证 Ubuntu 20.04）
- Rust 1.85+
- PostgreSQL 13+（PostgreSQL 12 可用，但需 `pgcrypto`）
- **LGPL 构建的 FFmpeg 7 / 8** — 见 [`docs/FFMPEG_RUNTIME.md`](docs/FFMPEG_RUNTIME.md)

### 最小启动

```bash
# 1. 数据库
sudo -u postgres psql -c "CREATE ROLE opendrama LOGIN PASSWORD 'changeme'"
sudo -u postgres createdb -O opendrama opendrama

# 2. 配置
cp .env.example .env
$EDITOR .env    # 至少设置 DATABASE_URL 与 WORKER_FFMPEG_PATH

# 3. 构建
export DATABASE_URL="postgres://opendrama:changeme@127.0.0.1:5432/opendrama"
cargo build --release -p opendrama-api -p opendrama-media

# 4. 启动（API 会自动执行数据库迁移）
set -a; source .env; set +a
./target/release/opendrama-api &
./target/release/opendrama-worker &
```

验证：

```bash
curl -s http://127.0.0.1:8080/healthz
# {"status":"ok","api":{"status":"ok"},"database":{"status":"ok",...},"build":{"version":"0.1.0"}}
```

完整部署步骤见 **[INSTALL.md](INSTALL.md)**；全部配置变量见
**[CONFIGURATION.md](CONFIGURATION.md)**。

---

## 文档

| 文档 | 内容 |
|---|---|
| [INSTALL.md](INSTALL.md) | Linux 部署指南（含 systemd 示例） |
| [CONFIGURATION.md](CONFIGURATION.md) | 全部环境变量、默认值与校验规则 |
| [docs/FFMPEG_RUNTIME.md](docs/FFMPEG_RUNTIME.md) | FFmpeg 构建、LGPL 合规清单、H.264 专利待办 |
| [docs/API.md](docs/API.md) | API 使用说明、认证与错误码 |
| [docs/RELEASE-CHECKLIST.md](docs/RELEASE-CHECKLIST.md) | 发布前检查清单 |
| [NOTICE](NOTICE) | 第三方组件与许可证声明 |

---

## 已知限制（0.1.0）

| 限制 | 说明 |
|---|---|
| **本地后端由 API 受控交付** | 本地文件存储没有可直连的存储服务，因此授权通过后由 API 返回媒体字节（不走 302 公开直链）。S3 后端仍使用预签名直链，API 不传输字节。 |
| **本地交付单对象上限 32 MiB** | 本地读取会把整个对象读入内存。超过 `MAX_LOCAL_READ_BYTES`（32 MiB）的对象会被安全拒绝（HTTP 500），不做无界分配。本地模式适合开发、演示与小规模部署；大规模媒体分发请使用 S3 兼容存储 + CDN。 |
| **浏览器端 HLS 播放未验证** | 无前端播放器；交付行为仅在 HTTP 层验证（`NOT_TESTED`）。 |
| **并发与大文件性能未验证** | 无压力测试数据（`NOT_TESTED`）；`bench/` 仅含脚本。 |
| **S3 后端未做真实端点验证** | SigV4 实现有独立验签测试，但未与真实 AWS/MinIO 互通验证。 |
| **H.264 专利许可未解决** | 商业分发前需法务评估，见 [NOTICE](NOTICE) §2。 |
| **LGPL 动态链接未完成** | 当前验证构建为静态链接；分发二进制需改为动态链接。 |
| **Docker 部署未验证** | 构建环境无 Docker daemon；原生 Linux 部署已验证。 |
| **无用户注册 API** | 主体与令牌需直接写入数据库。 |

---

## 许可证

代码采用 **Apache License 2.0**，见 [LICENSE](LICENSE)。

第三方组件、FFmpeg LGPL 义务与 H.264 专利注意事项见 [NOTICE](NOTICE)。

> ⚠️ **LGPL 构建成功 ≠ H.264 专利许可已解决。** 这是两个独立问题。
> 本次发布为 Apache-2.0 **源码**发布：不授予二进制分发许可，
> 也不宣称已取得 H.264 专利许可。
