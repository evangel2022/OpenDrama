# RELEASE-BASELINE.md — OpenDrama Community 0.1.0 发布基线

**任务：** OD-RELEASE-001
**盘点时间：** 2026-12-08 08:29 (Asia/Shanghai)
**基线 HEAD：** `e4698eeb3e353515e800c66dcfdd5a791f801139`

---

## 1. Git 与工作区基线

| 项 | 值 |
|---|---|
| HEAD | `e4698eeb3e353515e800c66dcfdd5a791f801139` |
| 分支 | `main` |
| 提交数 | 3 |
| 暂存区 | 0 |
| Tag | 0 |
| Remote | `https://github.com/evangel2022/OpenDrama.git` |
| 仓库可见性 | Private |
| **未提交变更** | **40 项**（逐文件 SHA-256 已记录至 `evidence/hashes-before.txt`） |

**40 项变更构成：**
- 32 项来自 T-03 / T-04a（历史上已提交前的变更已被 commit，这 32 项为 T-05/T-06 及其后修改）
- 8 项为 T-04b 集成与文档（`crates/media/tests/real_ffmpeg_integration.rs`、`docs/FFMPEG_RUNTIME.md` 等）

---

## 2. 功能实现状态盘点

| 阶段 | 实现 | 测试状态 | 备注 |
|---|---|---|---|
| **T-03** 上传与对象存储抽象 | ✅ 完整 | 41 项（storage_local 13 + upload_api 18 + upload_consistency 10） | LocalStorage 7 层路径防护；S3 SigV4 |
| **T-04a** 媒体任务基础设施 | ✅ 完整 | 20 项 task_integration + 11 项 media_api | 原子领取、lease、fencing、重试 |
| **T-04b** 真实 FFmpeg 处理 | ✅ 完整 | 6 项真实集成 + 47 项 media 单元 | NVENC 实测 100% 编码器利用率 |
| **T-05** 播放授权 | ✅ 完整 | 14 项 playback_api + 8 项 domain 单元 | 短期令牌、绑定资产、路径范围 |
| **T-06** 上传认证 | ✅ 完整 | 12 项 auth_api + 6 项 domain 单元 | 主体模型、令牌哈希、归属隔离 |

---

## 3. 部署资产盘点

| 资产 | 状态 | 说明 |
|---|---|---|
| `Dockerfile`（API） | ✅ 存在 | 多阶段构建；含临时 PG 编译期 schema |
| `Dockerfile.worker` | ✅ 存在 | Worker 镜像 |
| `docker-compose.yml` | ✅ 存在 | postgres + api + worker（profile） |
| `.env.example` | ⚠️ **过时** | 含"真实 FFmpeg 转码尚未实现（T-04 BLOCKED）"等过时表述；缺 `WORKER_FFMPEG_PATH` 等新变量 |
| `migrations/` | ✅ 5 个迁移 | content / media_asset / media_task / playback_grant / principal_auth |
| `rust-toolchain.toml` | ✅ | 固定工具链 |
| `clippy.toml` / `rustfmt.toml` | ✅ | 质量配置 |
| `.github/` | 存在 | CI 工作流 |

---

## 4. 文档盘点

| 文档 | 状态 | 问题 |
|---|---|---|
| `README.md` | ⚠️ **严重过时** | 称"尚未实现：视频上传、FFmpeg 转码与 HLS、播放授权、用户鉴权"——**这四项均已实现** |
| `LICENSE` | ✅ Apache-2.0 | 完整 |
| `NOTICE` | ❌ **缺失** | Apache-2.0 推荐提供 |
| `INSTALL.md` | ❌ **缺失** | |
| `CONFIGURATION.md` | ❌ **缺失** | |
| `docs/FFMPEG_RUNTIME.md` | ✅ 存在 | T-04b 交付；含 LGPL 待办与 H.264 专利待办 |

---

## 5. 环境可用性

| 项 | 状态 |
|---|---|
| Docker daemon | ❌ **不可用**（WSL `docker-desktop` Stopped，且禁止修改系统配置启动） |
| WSL Ubuntu 20.04 | ✅ Running |
| Rust（WSL） | ✅ rustc/cargo 1.100.1 |
| FFmpeg 8.1 NVENC（WSL） | ✅ `/home/user/odint/install/bin/`，LGPL，h264_nvenc |
| PostgreSQL（WSL） | ✅ 12.22，集群 down（可启动） |
| GPU | ✅ RTX 5050 |
| Windows 宿主构建工具 | ❌ 未安装（禁止安装） |

---

## 6. 发布阻断项列表

### 6.1 P0 — 真实发布阻断（必须修复）

| # | 阻断项 | 影响 | 计划 |
|---|---|---|---|
| **P0-1** | **README.md 严重过时** | 声称四项核心功能"尚未实现"，与事实相反。公开发布会误导使用者 | 重写当前状态、功能矩阵、快速启动 |
| **P0-2** | **`.env.example` 过时** | 缺 `WORKER_FFMPEG_PATH`/`WORKER_VIDEO_CODEC` 等必需变量；含"FFmpeg 未实现"过时说明 | 补齐全部配置项并订正说明 |
| **P0-3** | **缺 `NOTICE`** | Apache-2.0 分发合规不完整 | 新建 NOTICE，含 FFmpeg LGPL 声明 |
| **P0-4** | **缺 `INSTALL.md` / `CONFIGURATION.md`** | 无 Linux 部署与配置参考，无法复现部署 | 新建两份文档 |
| **P0-5** | **缺发布检查清单** | 无发布前验收依据 | 新建 `docs/RELEASE-CHECKLIST.md` |

### 6.2 P1 — 已知限制（不阻断，需明确记录）

| # | 项 | 说明 |
|---|---|---|
| P1-1 | **H.264 专利许可未解决** | 商业分发前的法务决策项，与软件许可证无关 |
| P1-2 | **真实 S3/MinIO 互通未验证** | SigV4 实现有独立验签测试，但无真实端点验证 |
| P1-3 | **LGPL 动态链接未完成** | 当前为静态链接验证构建；正式分发需改动态链接 + 12 项清单 |
| P1-4 | Docker 部署未验证 | daemon 不可用；本批以原生 Linux 部署为准 |
| P1-5 | 无 ABR 多码率 | 当前单档输出 |

### 6.3 非阻断（后续版本）

- 无用户管理 UI、无推荐系统、无管理后台（超出 Community 0.1.0 范围）
- HLS 无 CDN 集成示例

---

## 7. 本批次允许修改的文件范围

### 7.1 新建文件

| 路径 | 用途 |
|---|---|
| `NOTICE` | Apache-2.0 第三方声明（含 FFmpeg LGPL） |
| `INSTALL.md` | Linux 原生部署指南 |
| `CONFIGURATION.md` | 全部配置变量参考 |
| `docs/RELEASE-CHECKLIST.md` | Community 0.1.0 发布检查清单 |
| `docs/API.md` | API 使用说明 |
| `docs/THIRD-PARTY-LICENSES.md` | 依赖许可证清单 |

### 7.2 修改文件

| 路径 | 修改理由 |
|---|---|
| `README.md` | 订正过时状态声明；补充已实现功能与快速启动 |
| `.env.example` | 补齐 FFmpeg 运行时配置变量；订正过时说明 |

### 7.3 **不修改**

- 任何 `crates/**` 下的生产代码（除发现真实发布阻断缺陷）
- `Cargo.toml` / `Cargo.lock`
- `migrations/`
- `Dockerfile*` / `docker-compose.yml`（除非部署验证发现缺陷）
- `.gitignore`
- `docs/FFMPEG_RUNTIME.md`（已完整，仅在必要时补充）

---

## 8. 本轮验证计划

| 阶段 | 内容 |
|---|---|
| **B** | WSL 原生部署：PostgreSQL + API + Worker + 本地存储，健康检查 |
| **C** | 真实业务闭环：上传认证 → 转码 → HLS → READY → 播放授权 → 读取 |
| **D** | 存储策略验证（本地真实）、媒体编码策略（H.264 现状 + AV1 调研） |
| **E** | 开源合规（LICENSE/NOTICE/依赖/FGMP LGPL 清单） |
| **F** | 文档产出 |
| **G** | 全量回归 + 部署验收 + 持久化 |

---

## 9. 发布决策预判

| 决策 | 预判 | 依据 |
|---|---|---|
| **A. 技术发布条件** | 待 Phase B/C/G 验证后确定 | 需真实部署 + 业务闭环通过 |
| **B. 公开发布条件** | 待 Phase E 验证后确定 | 需许可证合规完整；H.264 专利**不阻断开源发布**（但须披露） |
| **C. 商业分发条件** | **预计 BLOCKED** | H.264 专利许可未解决 |

> 三者严格区分：开源代码发布 ≠ 商业分发。Apache-2.0 允许开源分发；
> 但若内置 H.264 编码能力，商业使用可能触发 MPEG LA 专利费。
