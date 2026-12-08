# OpenDrama Engine

轻量、高性能、可自托管的基础短剧引擎。

> **Community 0.1.0** — 可部署、可上传、可转码、可授权、可播放的最小可用版本。

## 定位

OpenDrama Engine 提供可复用的短剧播放、内容管理、基础推荐**与媒体处理**核心能力。
它不是任何商业短剧平台的复制品。

设计原则：

1. **Performance First** — 所有性能目标必须通过实测验证。
2. **Lightweight** — 尽量减少运行时依赖、内存占用与部署复杂度。
3. **Release Early** — 优先交付可运行、可验证的最小版本。
4. **Modular** — 保持模块化，但不为未来假设提前引入复杂架构。
5. **Measurable** — 性能结论只来自实测数据。
6. **Open Source** — 清晰的许可证与第三方资产授权边界。

## 功能矩阵（0.1.0）

| 能力 | 状态 | 说明 |
|---|---|---|
| 内容管理 API | ✅ | 分类、短剧、剧集、标签的只读查询（分页、筛选、排序） |
| 健康检查 | ✅ | `/healthz` 含数据库连通性与延迟 |
| **上传认证** | ✅ | Bearer 令牌；令牌仅存 SHA-256 哈希；归属隔离 |
| **媒体上传** | ✅ | multipart，MIME 嗅探、可执行文件拒绝、SHA-256 校验、失败补偿 |
| **对象存储抽象** | ✅ | 本地文件 + S3 兼容（SigV4）后端 |
| **真实媒体转码** | ✅ | FFmpeg → HLS（playlist + 分片），支持 `h264_nvenc` 硬件编码 |
| **任务调度** | ✅ | 原子领取、租约、fencing、重试、崩溃恢复 |
| **播放授权** | ✅ | 短期令牌、绑定资产、过期/撤销、路径范围校验 |

### 尚未实现（后续版本）

- 用户注册/登录 API（当前主体与令牌需直接写入数据库，见 `docs/API.md`）
- ABR 多码率转码
- 推荐系统、管理后台
- 前端播放器

## 架构

```
                    ┌──────────────┐
  客户端 ──上传──►  │  OpenDrama   │  (Axum HTTP API)
                    │     API      │
                    └──────┬───────┘
                           │ 写源媒体
                           ▼
                    ┌──────────────┐
                    │ ObjectStore  │◄──────┐
                    │ local | s3   │       │
                    └──────┬───────┘       │
                           │ 读源媒体      │ 写 HLS 产物
                           ▼               │
                    ┌──────────────┐       │
                    │   Worker     │───────┘
                    │  + FFmpeg    │
                    └──────────────┘
                           │ 登记产物
                           ▼
                    ┌──────────────┐
                    │ PostgreSQL   │  任务 / 资产 / 产物 / 授权
                    └──────────────┘
```

**三个 crate：**

| Crate | 职责 |
|---|---|
| `opendrama-domain` | 领域类型与纯业务规则（无 IO 依赖） |
| `opendrama-media` | 任务调度、FFmpeg 处理器、产物写入 |
| `opendrama-api` | HTTP API、上传、播放授权、存储抽象 |

## 快速开始

### 前置条件

- Linux（已验证 Ubuntu 20.04）
- Rust 1.85+
- PostgreSQL 13+（12 需 `pgcrypto`）
- **LGPL 构建的 FFmpeg 7/8**（见 `docs/FFMPEG_RUNTIME.md`）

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

完整部署步骤见 **[INSTALL.md](INSTALL.md)**，配置项见 **[CONFIGURATION.md](CONFIGURATION.md)**。

## 文档

| 文档 | 内容 |
|---|---|
| [INSTALL.md](INSTALL.md) | Linux 部署指南（含 systemd 示例） |
| [CONFIGURATION.md](CONFIGURATION.md) | 全部环境变量、默认值与校验规则 |
| [docs/FFMPEG_RUNTIME.md](docs/FFMPEG_RUNTIME.md) | FFmpeg 构建、LGPL 合规清单、H.264 专利待办 |
| [docs/API.md](docs/API.md) | API 使用说明与错误码 |
| [docs/RELEASE-CHECKLIST.md](docs/RELEASE-CHECKLIST.md) | 发布前检查清单 |
| [NOTICE](NOTICE) | 第三方组件与许可证声明 |

## 媒体处理说明

- **编码器**：默认 `mpeg4`（LGPL 安全）；有 NVIDIA GPU 时建议 `h264_nvenc`。
- **`libx264` 被禁止**：它属 GPL，会破坏项目的 LGPL 分发条件，Worker 会拒绝启动。
- **HLS 产物**：`hls/<asset_id>/{master.m3u8,index.m3u8,seg_*.ts}`
- **READY 判定**：仅当存在 `origin='real'` 的完整 HLS 产物时才视为可播放；
  Mock 产物（`origin='mock'`）永远不会进入 READY。

## 已知限制（0.1.0）

| 限制 | 说明 |
|---|---|
| **本地后端由 API 受控交付** | 本地文件存储没有可直连的存储服务，因此授权通过后由 API 返回媒体字节（不走 302 公开直链）。S3 后端仍使用预签名直链，API 不传输字节。 |
| **本地交付单对象上限 32 MiB** | 本地读取会把整个对象读入内存，超过 MAX_LOCAL_READ_BYTES（32 MiB）的对象会被安全拒绝（HTTP 500），不做无界分配。本地模式适合开发、演示与小规模部署；大规模媒体分发请使用 S3 兼容存储 + CDN。 |
| **浏览器端 HLS 播放未验证** | 无前端播放器；交付行为仅在 HTTP 层验证（NOT_TESTED） |
| **并发与大文件性能未验证** | 无压力测试数据（NOT_TESTED）；仓库内 ench/ 仅含脚本 |
| **S3 后端未做真实端点验证** | SigV4 实现有独立验签测试，但未与真实 AWS/MinIO 互通验证 |
| **H.264 专利许可未解决** | 商业分发前需法务评估，见 NOTICE §2 |
| **LGPL 动态链接未完成** | 当前验证构建为静态链接，正式分发需改动态链接 |
| **Docker 部署未验证** | 构建环境无 Docker daemon；原生 Linux 部署已验证 |
| 无用户注册 API | 主体与令牌需直接写库 |

## 许可证

代码采用 **Apache-2.0**，见 [LICENSE](LICENSE)。

第三方组件与 FFmpeg LGPL / H.264 专利注意事项见 [NOTICE](NOTICE)。

> ⚠️ **LGPL 构建成功 ≠ H.264 专利许可已解决。** 这是两个独立问题。
