# OpenDrama Engine — API 镜像
#
# ---- 构建阶段 ----
# 固定版本，禁止 latest。
FROM rust:1.90-slim-bookworm AS builder

WORKDIR /build

# 编译所需系统依赖 + 用于在构建期校验 SQL 的临时 PostgreSQL。
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        pkg-config libssl-dev ca-certificates \
        postgresql-15 postgresql-client-15 \
    && rm -rf /var/lib/apt/lists/*

# 先复制清单，最大化依赖层缓存。
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates/domain/Cargo.toml crates/domain/Cargo.toml
COPY crates/api/Cargo.toml crates/api/Cargo.toml
COPY crates/domain/src crates/domain/src
COPY crates/api/src crates/api/src
COPY crates/api/tests crates/api/tests
COPY migrations migrations

# 预编译依赖（源码为空壳时可提前结束，忽略失败）。
RUN cargo build --release -p opendrama-api --tests || true

# sqlx::query! 在编译期需要真实 schema：
# 启动临时数据库 -> 应用迁移 -> 编译 -> 停止数据库。
RUN set -eu; \
    PGBIN="$(ls -d /usr/lib/postgresql/*/bin | head -n1)"; \
    mkdir -p /tmp/pgdata /tmp/pgsock; \
    chown -R postgres:postgres /tmp/pgdata /tmp/pgsock; \
    su postgres -c "$PGBIN/initdb -D /tmp/pgdata -U opendrama --auth=trust" >/dev/null; \
    su postgres -c "$PGBIN/pg_ctl -D /tmp/pgdata -o '-k /tmp/pgsock -c listen_addresses=127.0.0.1' -w start" >/dev/null; \
    "$PGBIN/createdb" -h 127.0.0.1 -U opendrama opendrama; \
    for f in migrations/*.sql; do \
        "$PGBIN/psql" -h 127.0.0.1 -U opendrama -d opendrama -v ON_ERROR_STOP=1 -q -f "$f"; \
    done; \
    export DATABASE_URL=postgres://opendrama@127.0.0.1:5432/opendrama; \
    cargo build --release -p opendrama-api; \
    su postgres -c "$PGBIN/pg_ctl -D /tmp/pgdata -m immediate stop" >/dev/null

# ---- 运行阶段 ----
FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --no-create-home --shell /usr/sbin/nologin opendrama

WORKDIR /app

COPY --from=builder /build/target/release/opendrama-api /usr/local/bin/opendrama-api
# 运行时迁移内嵌在二进制中（sqlx::migrate!），这里保留副本便于运维核对。
COPY --from=builder /build/migrations /app/migrations

USER 10001

EXPOSE 8080

ENV PORT=8080 \
    RUST_LOG=info

HEALTHCHECK --interval=5s --timeout=3s --start-period=10s --retries=5 \
    CMD curl -fsS http://127.0.0.1:8080/healthz || exit 1

ENTRYPOINT ["/usr/local/bin/opendrama-api"]
