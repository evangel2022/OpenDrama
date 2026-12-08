# FFmpeg 运行时与 Worker 部署说明

本文件说明 OpenDrama Engine 真实媒体处理（T-04b）所需的 FFmpeg 运行时配置、
构建方式、部署步骤，以及已知的许可证与专利待办事项。

> 相关任务：`OD-T04B-REAL-FFMPEG-BUILD-001`（构建与编码验证）、
> `OD-T04B-INTEGRATION-001`（接入 Worker）。

---

## 1. 架构概览

```
                 ┌──────────────┐
   upload  ────► │  ObjectStore │  (media/<...>.mp4)
                 └──────┬───────┘
                        │  ①  Worker 领取任务（FOR UPDATE SKIP LOCKED）
                        │  ②  materialize_source(): 取源媒体 → <work_dir>/input.bin
                        ▼
                 ┌──────────────┐
                 │ FFmpeg 进程  │  ③  ffprobe 探测 → ④ h264 HLS 转码
                 └──────┬───────┘       （参数数组调用，绝不经过 shell）
                        │  ⑤  validate_hls(): playlist + 分片完整性校验
                        ▼
                 ┌──────────────┐
                 │  ObjectStore │  ⑥  hls/<asset_id>/{master.m3u8,index.m3u8,seg_*.ts}
                 └──────┬───────┘
                        │  ⑦  commit_task_with_artifacts()（fencing 校验）
                        ▼
                 media_task = completed   →  仅当 origin='real' 才会 READY
```

**关键约束（均有测试覆盖）**

| 约束 | 实现位置 |
|---|---|
| 进程用参数数组启动，无 shell 拼接 | `crates/media/src/ffmpeg.rs` |
| 只读固定的 `work_dir/input.bin` | `worker.rs::materialize_source` |
| 源对象键来自数据库，不来自调用方 | `claim.rs` → `SourceMedia.object_key` |
| 失败即补偿：已写产物被删除 | `worker.rs::compensate` |
| 过期 Worker 不得覆盖新结果 | `claim.rs` fencing（`worker_id` + `lease_expires_at`） |
| Mock 产物永不 READY | `origin='real'` 过滤 + `mock_origin_forbidden` |

---

## 2. FFmpeg 运行时配置

Worker 通过环境变量定位 FFmpeg：

| 变量 | 含义 | 默认值 |
|---|---|---|
| `WORKER_FFMPEG_PATH` | ffmpeg 可执行文件路径（绝对路径或 PATH 中的命令名） | `ffmpeg` |
| `WORKER_FFPROBE_PATH` | ffprobe 可执行文件路径 | `ffprobe` |
| `WORKER_VIDEO_CODEC` | 视频编码器，**白名单**：`h264_nvenc` / `h264_vaapi` / `mpeg4` | `mpeg4` |
| `WORKER_AUDIO_CODEC` | 音频编码器 | `aac` |
| `WORKER_HLS_TIME` | 分片时长（秒），范围 1..=30 | `6` |

**配置校验规则（启动即失败，不静默降级）**

- 路径含 shell 元字符（`;` `|` `&` `$` `` ` `` 换行 等）→ **拒绝启动**
- `WORKER_VIDEO_CODEC` 不在白名单内 → **拒绝启动**
  - ⚠️ **`libx264` 永远不可选**：它属 GPL，会破坏项目的 LGPL 分发条件
- `WORKER_HLS_TIME` 越界 → **拒绝启动**

**示例（NVIDIA GPU 环境）**

```bash
export WORKER_FFMPEG_PATH=/opt/ffmpeg-lgpl/bin/ffmpeg
export WORKER_FFPROBE_PATH=/opt/ffmpeg-lgpl/bin/ffprobe
export WORKER_VIDEO_CODEC=h264_nvenc
export WORKER_HLS_TIME=6
```

**示例（无 GPU 的降级环境）**

```bash
export WORKER_FFMPEG_PATH=/opt/ffmpeg-lgpl/bin/ffmpeg
export WORKER_FFPROBE_PATH=/opt/ffmpeg-lgpl/bin/ffprobe
export WORKER_VIDEO_CODEC=mpeg4   # LGPL 安全，但不是浏览器通用 HLS 编码
```

---

## 3. LGPL 安全构建（Linux / WSL）

**必须使用 `--disable-gpl --disable-nonfree`**，否则 Worker 会因许可证门槛拒绝启动
（`FfmpegProcessor::license()` 不可用 → 只允许 Mock）。

```bash
# 依赖（Ubuntu 20.04 实测）
sudo apt-get install -y build-essential pkg-config nasm
# 注意：Ubuntu 20.04 的 nasm 2.14 过旧，FFmpeg 8.1 需要 ≥2.15；
#       实测可用 Windows 宿主的 nasm 3.02 复制进 WSL 使用。

wget https://ffmpeg.org/releases/ffmpeg-8.1.tar.xz
tar -xf ffmpeg-8.1.tar.xz && cd ffmpeg-8.1

# NVENC 头文件（MIT），Tag 必须与 FFmpeg 大版本匹配：
#   FFmpeg 8.x → n13.0.19.0 ；FFmpeg 7.x → n12.2.72.0
git clone --depth 1 --branch n13.0.19.0 https://git.ffmpeg.org/nv-codec-headers.git
sudo make -C nv-codec-headers install

./configure \
  --prefix=/opt/ffmpeg-lgpl \
  --disable-gpl \
  --disable-nonfree \
  --disable-version3 \
  --disable-doc \
  --disable-ffplay \
  --enable-nvenc \
  --enable-ffmpeg \
  --enable-ffprobe

make -j"$(nproc)" && sudo make install
```

**构建后自检（三项都必须满足）**

```bash
ffmpeg -hide_banner -buildconf | grep -E 'enable-gpl|enable-nonfree'   # 应无输出
ffmpeg -hide_banner -version                                          # 确认 8.1
ffmpeg -hide_banner -encoders | grep h264_nvenc                       # 应存在
```

Worker 启动时同样会跑一次 `-buildconf`：若检测到 `--enable-gpl` 或
`--enable-nonfree`，会**打印 BLOCKED_LICENSE 并以退出码 3 终止**，不会静默使用。

---

## 4. Worker 部署

```bash
# 必需
export DATABASE_URL=postgres://user:pass@host:5432/opendrama
export WORKER_ID=worker-1

# 资源与租约（见 .env.example）
export WORKER_LEASE_SECONDS=300          # 必须 > WORKER_TASK_TIMEOUT_SECONDS
export WORKER_TASK_TIMEOUT_SECONDS=240
export WORKER_MAX_CONCURRENCY=2
export WORKER_ARTIFACT_ROOT=/app/data
export WORKER_WORK_ROOT=/tmp/opendrama-worker

# GPU 容器需挂载驱动运行时（NVIDIA Container Toolkit）
opendrama-worker
```

**租约约束**：`WORKER_TASK_TIMEOUT_SECONDS` 必须 ≤ `WORKER_LEASE_SECONDS`，
否则任务可能在完成前就失去租约（`WorkerConfig::validate` 会拒绝这种配置）。

**未配置 FFmpeg 时**：Worker 以退出码 2 终止并提示
`no media processor available`，除非显式设置
`WORKER_ALLOW_MOCK_PROCESSOR=1`（仅供管道测试，产物 `origin=mock`，**永不 READY**）。

---

## 5. HLS 产物与状态流转

**产物布局**

```
hls/<media_asset_id>/master.m3u8   kind=hls_master_playlist
hls/<media_asset_id>/index.m3u8    kind=hls_media_playlist
hls/<media_asset_id>/seg_00000.ts  kind=hls_segment
```

**状态机**

```
pending ──claim──► processing ──全部产物落库+fencing 通过──► completed
   ▲                    │
   │                    ├─ 可重试错误 ──► retry_wait ──► pending
   │                    └─ 不可重试/超限 ──► failed
   └──────────────────── cancelled（源媒体消失等）
```

**READY 的判定（唯一定义）**

```sql
SELECT EXISTS (
  SELECT 1 FROM media_artifact
  WHERE media_asset_id = $1
    AND origin = 'real'                       -- mock 永不满足
    AND kind IN ('hls_master_playlist','hls_media_playlist','hls_segment')
)
```

播放授权（T-05）只在上述判定为真时才签发令牌。

**产物校验（`validate_hls`）**

1. 必须有且仅有一个 master playlist、一个 media playlist
2. playlist 引用的每个分片都必须存在且非空
3. 拒绝绝对路径与 `..`（防路径穿越）
4. 分片必须非空

任一条件不满足 → 任务失败，已写对象被补偿删除。

---

## 6. LGPL 分发待办（正式发布前必须完成）

依据 [FFmpeg Legal Considerations](https://ffmpeg.org/legal.html)：

- [ ] **改为动态链接** FFmpeg 库（当前验证构建为 `--enable-static`）
- [ ] 分发 FFmpeg 源码，且与二进制精确对应
- [ ] 在源码根目录提供 `changes.diff`（若修改过）
- [ ] 在源码根目录提供说明编译方式的文本文件（`configure` 命令行）
- [ ] 将源码托管在与二进制相同的 web 服务器
- [ ] 网页下载页声明："This software uses code of FFmpeg licensed under the LGPLv2.1 and its source can be downloaded here"
- [ ] 程序 about box 中声明 "This software uses libraries from the FFmpeg project under the LGPLv2.1"
- [ ] EULA 中声明使用 LGPLv2.1 下的 FFmpeg
- [ ] EULA 中**明确不主张 FFmpeg 所有权**
- [ ] **移除** EULA 中的禁止逆向工程条款
- [ ] 不要混淆拼写 FFmpeg；不要给 FFmpeg 的 DLL 起混淆名（可加前后缀）
- [ ] 对所有编译进去的 LGPL 外部库重复上述检查

---

## 7. H.264 专利风险待办（**未解决**）

> **LGPL 构建成功 ≠ H.264 专利许可已解决。这是两个独立问题。**

- [ ] 向 **NVIDIA** 书面确认：NVENC 的 H.264 编码是否已覆盖 MPEG LA 专利许可范围
- [ ] 向 **MPEG LA / Via LA** 咨询 H.264 商业分发许可成本
- [ ] 评估改用 **AV1**（NVENC 亦支持 `av1_nvenc`）以规避 H.264 专利池
- [ ] 评估 **VP9**（无专利池，浏览器支持良好）
- [ ] 完成法务评审并记录结论

FFmpeg 官方 FAQ 明确警告：
> "once you start trying to make money from patented technologies, the owners of
> the patents will come after their licensing fees. Notably, MPEG LA is vigilant
> and diligent about collecting for MPEG-related technologies."

---

## 8. Windows 原生运行限制

| 限制 | 说明 |
|---|---|
| **无法在 Windows 宿主构建** | FFmpeg 的构建系统需要 GNU make；Windows 只有 nmake，无法解析 FFmpeg 的 GNU makefile |
| **无法在 Windows 宿主运行 Linux 二进制** | WSL 中构建的 FFmpeg 是 ELF 格式，Windows 不能直接执行 |
| **推荐方案** | 开发用 WSL2（Ubuntu）或 Linux 容器；生产用 Linux + NVIDIA Container Toolkit |

若必须产出 Windows 原生二进制，需要：
1. 安装 MSYS2 + mingw-w64 工具链（或 MinGW 版 GNU make），或
2. 使用 vcpkg / 交叉编译方案

本次未验证 Windows 原生构建路径（任务书禁止在宿主机安装构建工具）。

---

## 9. 已验证的真实环境组合

| 项 | 值 |
|---|---|
| 操作系统 | Ubuntu 20.04.6 LTS (WSL2, `networkingMode=mirrored`) |
| 编译器 | gcc 9.4.0 |
| make | GNU Make 4.2.1 |
| nasm | 3.02（从 Windows 宿主复制使用） |
| FFmpeg | 8.1，`--disable-gpl --disable-nonfree --enable-nvenc` |
| nv-codec-headers | n13.0.19.0（NVENCAPI 13.0） |
| GPU | NVIDIA GeForce RTX 5050，驱动 621.14 |
| 实测编码性能 | 1080p60 约 9.7× 实时，NVENC 编码器利用率 79–97% |
| PostgreSQL | 12.22（测试用） |

**注意**：PostgreSQL 12 没有内置 `gen_random_uuid()`，测试 schema 需要
`pgcrypto`（测试辅助代码已处理）。生产使用 PostgreSQL 13+ 无此问题。
