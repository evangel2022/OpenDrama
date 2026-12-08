# Community 0.1.0 发布检查清单

发布前逐项确认。**未通过项不得发布。**

---

## A. 构建与质量门禁

- [ ] `cargo fmt --all --check` 通过
- [ ] `cargo clippy --workspace --all-targets -- -D warnings` 零警告
- [ ] `cargo test --workspace` 全绿（记录实际数量）
- [ ] `cargo build --release -p opendrama-api -p opendrama-media` 成功
- [ ] 两个二进制产物存在且可执行

## B. 数据库

- [ ] 干净数据库上 API 启动自动迁移成功
- [ ] `_sqlx_migrations` 记录 5 条且 `success=true`
- [ ] 表数量 = 11（10 业务表 + `_sqlx_migrations`）
- [ ] PostgreSQL 12 已启用 `pgcrypto`（13+ 无需）

## C. 部署闭环

- [ ] `GET /healthz` 返回 `status: ok` 且 `database.status: ok`
- [ ] API 启动日志含 `auth_enabled=true`
- [ ] Worker 启动日志含 `using real FFmpeg processor` 与 `license=LGPL`
- [ ] Worker 未因许可证（退出码 3）或缺少 FFmpeg（退出码 2）退出
- [ ] **API 与 Worker 的存储根一致**（`MEDIA_STORAGE_ROOT` == `WORKER_ARTIFACT_ROOT`）

## D. 业务闭环（真实媒体）

- [ ] 无令牌上传返回 **401**
- [ ] 带令牌上传返回 **200** 且对象落盘
- [ ] 上传后**自动创建**转码任务（日志含 `hls task scheduled`）
- [ ] Worker 日志含 `media probed` 与 `HLS validated`
- [ ] 任务状态变为 `completed`
- [ ] 产物 3 类齐全：`hls_master_playlist` / `hls_media_playlist` / `hls_segment`
- [ ] 所有产物 `origin='real'`
- [ ] `GET /api/v1/media/{id}/processing` 返回 `ready: true`

## E. 播放授权

- [ ] 无认证申请播放令牌 → **401**
- [ ] 他人资产申请令牌 → **403**
- [ ] 随机媒体 ID 申请令牌 → **404**
- [ ] 所有者申请令牌 → **200** 返回 `odp_` 令牌
- [ ] 伪造令牌 → **401** `malformed playback token`
- [ ] 过期令牌 → **403** `playback token has expired`
- [ ] 撤销令牌 → **403** `playback grant has been revoked`
- [ ] 跨资产复用令牌 → **403**
- [ ] 路径穿越（`../`）→ **403**

## F. 播放交付

**本地后端（默认部署）：**

- [ ] `GET /api/v1/playback/{token}/{asset}/master.m3u8` → **200**，`Content-Type: application/vnd.apple.mpegurl`
- [ ] playlist 中的 URI 已被重写为 `/api/v1/playback/{token}/{asset}/...`
- [ ] 依 playlist 的 URI 逐个请求分片 → **200**，`Content-Type: video/mp2t`
- [ ] 所有分片可被 `ffmpeg -v error -xerror` 完整解码（零错误）
- [ ] `HEAD` 返回 200 且带正确 `Content-Length`、无响应体
- [ ] `GET` + `Range: bytes=0-187` 返回 **206** 且 `Content-Range` 正确
- [ ] 响应中**不含**本地文件系统路径
- [ ] 授权失败场景（无令牌 / 过期 / 撤销 / 跨资产 / 路径穿越 / 未登记对象）均被拒绝

**S3 后端（可选）：**

- [ ] `GET .../master.m3u8` → **302** 重定向到对象存储预签名直链
- [ ] 重定向目标可直接下载且内容为合法 HLS playlist
- [ ] API 服务**不代理**媒体字节（响应体为空，仅 `Location` 头）

> 本地后端由 API 受控交付（不开公开 URL、不暴露路径）；
> 生产高并发场景建议使用 S3 后端 + CDN 直连，避免 API 成为带宽瓶颈。

## F2. 播放凭证与内存安全

**凭证泄露面：**

- [ ] 所有 API 响应带 `Referrer-Policy: no-referrer`（Playlist / Segment / 错误 / 404 / 302）
- [ ] 请求日志中的播放 URI 已脱敏为 `/api/v1/playback/<redacted>/...`
- [ ] 将日志级别临时调到 `trace` 后，日志中**搜索不到**完整播放令牌
- [ ] 脱敏后仍保留端点、资产 ID、文件名（可诊断）

**本地交付内存边界：**

- [ ] 单个本地对象超过 32 MiB 时被拒绝（HTTP 500），不发生无界分配
- [ ] 正常大小的 Playlist / Segment 交付不受影响
- [ ] 文档已说明本地模式适用开发/演示/小规模部署，大规模请用 S3 + CDN

## G. 持久化与服务重启

- [ ] 重启 API 后健康检查仍为 ok
- [ ] 重启 Worker 后任务状态与产物不受影响
- [ ] 重启后 `processing_status` 仍为 `ready`

## H. 开源合规

- [ ] `LICENSE` 为 Apache-2.0
- [ ] `NOTICE` 存在且含 FFmpeg LGPL 声明
- [ ] 依赖许可证审计完成，无 GPL/AGPL 传染
- [ ] 仓库中无 `.env`、无密钥、无个人路径
- [ ] `git check-ignore .env` 返回 0

## I. 文档完整性

- [ ] `README.md` 的功能状态与实际实现一致
- [ ] `INSTALL.md` 可复现部署
- [ ] `CONFIGURATION.md` 覆盖全部环境变量
- [ ] `docs/FFMPEG_RUNTIME.md` 含 LGPL 清单与 H.264 待办
- [ ] `docs/API.md` 与实际接口一致

## J. 已知未解决项（必须披露，不阻断开源发布）

- [ ] 报告明确说明 **H.264 专利许可未解决**
- [ ] 报告明确说明 **S3 未做真实端点验证**
- [ ] 报告明确说明 **LGPL 动态链接未完成**（当前为静态验证构建）
- [ ] 报告明确说明 **Docker 部署未验证**
- [ ] 报告明确说明 **无用户注册 API**

---

## 签发

| 角色 | 姓名 | 日期 | 结论 |
|---|---|---|---|
| 技术验收 | | | |
| 合规审查 | | | |
| 发布授权 | | | |

> 本清单为发布授权的前置条件。**完成 ≠ 授权发布**，公开仓库与创建 Release 需单独授权。
