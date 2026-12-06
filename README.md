# OpenDrama Engine

轻量、高性能、可自托管的短剧引擎。

## 定位

OpenDrama Engine 提供可复用的短剧播放、内容管理、基础推荐与媒体处理核心能力。
它不是任何商业短剧平台的复制品。

设计原则：

1. **Performance First** — 性能优先，所有性能目标必须通过实测验证。
2. **Lightweight** — 尽量减少运行时依赖、内存占用与部署复杂度。
3. **Release Early** — 优先交付可运行、可验证的最小版本。
4. **Modular** — 保持模块化，但不为未来假设提前引入复杂架构。
5. **Measurable** — 性能结论只来自实测数据。
6. **Open Source** — 清晰的许可证与第三方资产授权边界。

## 当前状态

`0.1.0` 开发中。当前已实现的是**内容服务基础**（Foundation）：

- Rust + Axum + Tokio 的 HTTP API
- PostgreSQL + SQLx 数据访问与版本化迁移
- 内容领域模型：分类、短剧、标签、分集
- 只读内容查询接口（分页、筛选、排序）
- 健康检查（含数据库连通性）
- Docker Compose 一键启动
- GitHub Actions 质量门禁

尚未实现（后续阶段）：视频上传、FFmpeg 转码与 HLS、播放授权、用户鉴权、推荐、管理后台。

## 快速开始

### 使用 Docker Compose

```bash
cp .env.example .env   # 填入你自己的数据库密码
docker compose up -d --build
curl http://127.0.0.1:8080/healthz
```

停止并保留数据：

```bash
docker compose down
```

### 本地开发

需要 Rust 1.85+ 与一个可用的 PostgreSQL。

```bash
cargo build --workspace
cargo test --workspace
```

数据库通过环境变量 `DATABASE_URL` 连接，参见 `.env.example`。

## 质量门禁

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

CI 在 `.github/workflows/ci.yml` 中执行相同的检查，并会启动真实的 PostgreSQL 服务来运行集成测试。

## 项目结构

```text
crates/
  api/        HTTP 入口、路由、数据库访问、迁移
  domain/     领域类型与业务规则（不依赖 HTTP 与数据库）
migrations/   SQLx 版本化数据库迁移
bench/        k6 性能测试脚本与数据生成工具
```

## 许可证

本项目采用 [Apache License 2.0](LICENSE) 授权。

Copyright 2026 evangel2022
