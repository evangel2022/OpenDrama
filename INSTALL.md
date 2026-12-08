# INSTALL.md — OpenDrama Engine Community 0.1.0 安装指南

本文档描述如何在一台干净的 Linux 主机上部署 OpenDrama Engine Community 0.1.0。

**验证环境**：Ubuntu 20.04.6 LTS (x86_64)，Rust 1.100.1，PostgreSQL 12.22，FFmpeg 8.1。

---

## 1. 系统要求

| 组件 | 最低版本 | 说明 |
|---|---|---|
| Linux | 内核 4.x+ | 推荐 x86_64 |
| Rust | 1.85+ | `rust-toolchain.toml` 已固定版本 |
| PostgreSQL | 13+（推荐）/ 12（需 pgcrypto） | 见 §3.1 |
| FFmpeg | 7.x / 8.x（**LGPL 构建**） | 见 `docs/FFMPEG_RUNTIME.md` |
| 磁盘 | ≥ 5 GB | 依赖编译 + 媒体存储 |
| 内存 | ≥ 2 GB | API + Worker |

**GPU（可选）**：NVIDIA 显卡 + 驱动 ≥ 对应 NVENC 版本时可用 `h264_nvenc` 硬件编码；
无 GPU 时回退到软件编码（见 `CONFIGURATION.md`）。

---

## 2. 安装 Rust 工具链

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
source "$HOME/.cargo/env"
rustc --version   # 需 >= 1.85
```

> 网络较慢时，`rustup-init` 支持断点续传：中断后重新运行同一命令即可从缓存恢复。

---

## 3. 准备 PostgreSQL

### 3.1 安装

```bash
# Debian / Ubuntu
sudo apt-get update
sudo apt-get install -y postgresql postgresql-contrib

# 启动
sudo pg_ctlcluster <version> main start    # 例：pg_ctlcluster 12 main start
pg_isready
```

> **PostgreSQL 12 注意**：`gen_random_uuid()` 由 `pgcrypto` 提供，需手动启用：
> ```bash
> sudo -u postgres psql -d <dbname> -c "CREATE EXTENSION IF NOT EXISTS pgcrypto"
> ```
> PostgreSQL 13+ 已内置该函数，无需此步。

### 3.2 创建角色与数据库

```bash
sudo -u postgres psql -c "CREATE ROLE opendrama LOGIN PASSWORD 'YOUR_STRONG_PASSWORD'"
sudo -u postgres createdb -O opendrama opendrama
```

### 3.3 迁移

**推荐做法：无需手动操作。** 迁移已通过 `sqlx::migrate!` 内嵌进 API 二进制，
API 启动时会自动应用所有待执行迁移，并记录到 `_sqlx_migrations` 表。

启动日志中会看到：

```
INFO opendrama_api: database migrations applied
```

> ⚠️ **不要手工用 `psql` 应用迁移文件。**
> 手工执行不会写入 `_sqlx_migrations`，导致 API 下次启动时仍尝试重放全部迁移，
> 并在 `relation "category" already exists` 处失败。
>
> 若确实需要手工迁移（例如受限环境无法启动 API），必须先建表并登记版本来保持
> 与 `sqlx` 的记录一致；实践中建议直接使用 API 自动迁移。

**迁移清单（按顺序，供审阅）：**

| 文件 | 内容 |
|---|---|
| `20261206000001_content.sql` | 内容域：分类、短剧、剧集、标签 |
| `20261206000002_media_asset.sql` | 媒体资产表 |
| `20261206000003_media_task.sql` | 处理任务与产物表 |
| `20261206000004_playback_grant.sql` | 播放授权表 |
| `20261206000005_principal_auth.sql` | 主体、API 令牌、资产归属 |

**迁移幂等性：** 除 `20261206000001_content.sql` 外均使用 `IF NOT EXISTS`。
但由 `sqlx` 管理时每个迁移只会执行一次，因此不影响自动迁移路径。

### 3.4 PostgreSQL 12 的额外步骤

PostgreSQL 13+ 内置 `gen_random_uuid()`；**PostgreSQL 12 需要 `pgcrypto`**：

```bash
sudo -u postgres psql -d opendrama -c "CREATE EXTENSION IF NOT EXISTS pgcrypto"
```

请在启动 API **之前**执行。否则自动迁移会在第一条 `gen_random_uuid()` 处失败。

---

## 4. 构建

```bash
git clone https://github.com/evangel2022/OpenDrama.git
cd OpenDrama

# sqlx 编译期宏需要一个可访问的数据库 schema
export DATABASE_URL="postgres://opendrama:PASSWORD@127.0.0.1:5432/opendrama"
# （首次需先按 §3 建库并应用迁移）

cargo build --release -p opendrama-api -p opendrama-media
```

产物：

```
target/release/opendrama-api       # HTTP API
target/release/opendrama-worker    # 媒体处理 Worker
```

---

## 5. 准备 FFmpeg

**必须使用 LGPL 构建（`--disable-gpl --disable-nonfree`）**，否则 Worker 会拒绝启动。

完整构建步骤见 `docs/FFMPEG_RUNTIME.md` §3。简要：

```bash
./configure --disable-gpl --disable-nonfree --disable-version3 \
            --disable-doc --disable-ffplay --enable-nvenc \
            --prefix=/opt/ffmpeg-lgpl
make -j"$(nproc)" && sudo make install
```

自检（三条都必须满足）：

```bash
/opt/ffmpeg-lgpl/bin/ffmpeg -hide_banner -buildconf | grep -E 'enable-gpl|enable-nonfree'  # 应无输出
/opt/ffmpeg-lgpl/bin/ffmpeg -version          # 应显示版本
/opt/ffmpeg-lgpl/bin/ffmpeg -encoders | grep h264_nvenc   # 有 GPU 时
```

---

## 6. 配置

复制示例并修改：

```bash
cp .env.example .env
$EDITOR .env
```

**最小必需配置：**

```bash
DATABASE_URL=postgres://opendrama:PASSWORD@127.0.0.1:5432/opendrama
PORT=8080
RUST_LOG=info

MEDIA_STORAGE_BACKEND=local
MEDIA_STORAGE_ROOT=/var/lib/opendrama/media

WORKER_ID=worker-1
WORKER_ARTIFACT_ROOT=/var/lib/opendrama/artifacts
WORKER_WORK_ROOT=/var/lib/opendrama/work
WORKER_FFMPEG_PATH=/opt/ffmpeg-lgpl/bin/ffmpeg
WORKER_FFPROBE_PATH=/opt/ffmpeg-lgpl/bin/ffprobe
WORKER_VIDEO_CODEC=h264_nvenc     # 无 GPU 时用 mpeg4
```

全部配置项见 `CONFIGURATION.md`。

---

## 7. 启动服务

### 7.1 API

```bash
set -a; source .env; set +a
./target/release/opendrama-api
```

验证：

```bash
curl -s http://127.0.0.1:8080/healthz | jq
```

期望输出：

```json
{
  "status": "ok",
  "api": { "status": "ok" },
  "database": { "status": "ok", "latency_ms": 1.2 },
  "build": { "name": "opendrama-api", "version": "0.1.0" }
}
```

**启动失败诊断：**

| 错误信息 | 原因 | 处理 |
|---|---|---|
| `DATABASE_URL environment variable is required` | 未设置环境变量 | 检查 `.env` 是否 source |
| `database connection failed, retrying` | PG 未启动或凭据错误 | `pg_isready`；核对密码 |
| `database migrations applied` 后报错 | 迁移冲突 | 检查 §3.3 的迁移状态 |
| 绑定地址失败 | 端口占用 | 改 `PORT` |

### 7.2 Worker

```bash
set -a; source .env; set +a
./target/release/opendrama-worker
```

**启动退出码含义：**

| 退出码 | 含义 | 处理 |
|---|---|---|
| `1` | 配置无效（缺 `DATABASE_URL`、非法 FFmpeg 配置） | 查看日志中的具体原因 |
| `2` | 未找到可用的媒体处理器 | 设置 `WORKER_FFMPEG_PATH` 或（仅测试）`WORKER_ALLOW_MOCK_PROCESSOR=1` |
| `3` | **FFmpeg 许可证不合规**（含 `--enable-gpl`/`--enable-nonfree`） | 重新构建 LGPL FFmpeg |

正常启动日志：

```
INFO FFmpeg configuration loaded ffmpeg=/opt/ffmpeg-lgpl/bin/ffmpeg video_codec=h264_nvenc
INFO using real FFmpeg processor license=LGPL (no --enable-gpl / --enable-nonfree)
INFO worker started worker_id=worker-1
```

---

## 8. 验证部署

```bash
# 1. 健康检查
curl -sf http://127.0.0.1:8080/healthz

# 2. 创建主体与令牌（开发用；生产需自行实现用户注册流程）
#    见 docs/API.md §1
```

完整业务闭环验证见 `docs/RELEASE-CHECKLIST.md`。

---

## 9. 作为系统服务运行（systemd 示例）

`/etc/systemd/system/opendrama-api.service`：

```ini
[Unit]
Description=OpenDrama API
After=network.target postgresql.service

[Service]
Type=simple
User=opendrama
EnvironmentFile=/etc/opendrama/env
ExecStart=/opt/opendrama/opendrama-api
Restart=on-failure
RestartSec=5

[Install]
WantedBy=multi-user.target
```

`/etc/systemd/system/opendrama-worker.service`：

```ini
[Unit]
Description=OpenDrama Media Worker
After=network.target postgresql.service

[Service]
Type=simple
User=opendrama
EnvironmentFile=/etc/opendrama/env
ExecStart=/opt/opendrama/opendrama-worker
Restart=on-failure
RestartSec=5

[Install]
WantedBy=multi-user.target
```

启用：

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now opendrama-api opendrama-worker
sudo journalctl -u opendrama-api -f
```

---

## 10. 数据持久化

| 数据 | 位置 | 备份建议 |
|---|---|---|
| PostgreSQL 数据 | `/var/lib/postgresql/` | `pg_dump` |
| 媒体对象 | `MEDIA_STORAGE_ROOT` | 文件备份 |
| 产物 | `WORKER_ARTIFACT_ROOT` | 文件备份 |

> **重要**：API 与 Worker 必须指向**同一个存储后端**，否则播放时找不到产物。

---

## 11. Docker 部署（可选）

仓库提供 `Dockerfile`、`Dockerfile.worker` 和 `docker-compose.yml`。

```bash
cp .env.example .env     # 修改密码
docker compose up -d --build
docker compose --profile worker up -d
```

> ⚠️ **本版本未在真实 Docker 环境中验证**（构建环境无 Docker daemon）。
> 原生 Linux 部署是已验证路径；Docker 路径请以实际运行结果为准。
