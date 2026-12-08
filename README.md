# OpenDrama Engine

**English** · [简体中文](README.zh-CN.md)

A lightweight, high-performance, self-hostable short-drama engine.

> **Community 0.1.0** — a minimal usable release: deployable, upload-capable,
> transcoding-capable, authorisable, playable.

---

## What it is

OpenDrama Engine provides reusable core capabilities for short-drama delivery:
content management, media processing and playback authorisation. It is not a
clone of any commercial short-drama platform.

Design principles:

1. **Performance first** — every performance claim must be backed by measurement.
2. **Lightweight** — keep runtime dependencies, memory footprint and deployment
   complexity as small as practical.
3. **Release early** — ship the smallest runnable, verifiable version first.
4. **Modular** — stay modular without pre-emptively adding complexity for
   hypothetical future needs.
5. **Measurable** — performance conclusions come only from real data.
6. **Open source** — clear licence boundaries for the project and third-party assets.

---

## Architecture

![Architecture](docs/assets/architecture.svg)

Three crates:

| Crate | Responsibility |
|---|---|
| `opendrama-domain` | Domain types and pure business rules — no IO, no async runtime |
| `opendrama-media` | Task scheduling, FFmpeg processor, artifact repository; builds the `opendrama-worker` binary |
| `opendrama-api` | HTTP API, uploads, playback authorisation, storage abstraction, security middleware |

The API and the Worker are **separate processes**. Both connect to the same
PostgreSQL database and the same `ObjectStore` backend.

---

## Features (0.1.0)

| Capability | Status | Notes |
|---|---|---|
| Content query API | ✅ | Read-only categories, dramas, episodes, tags (pagination, filtering, sorting) |
| Health check | ✅ | `/healthz` reports database connectivity and latency |
| **Upload authorisation** | ✅ | Bearer token; only a SHA-256 hash is stored; per-principal ownership isolation |
| **Media upload** | ✅ | multipart, MIME sniffing, executable rejection, SHA-256 checksum, compensation on failure |
| **ObjectStore abstraction** | ✅ | Local filesystem and S3-compatible (SigV4) backends |
| **Real media transcoding** | ✅ | FFmpeg → HLS (playlist + segments); supports `h264_nvenc` hardware encoding |
| **Task scheduling** | ✅ | Atomic claim, lease, fencing, retry, crash recovery |
| **Playback authorisation** | ✅ | Short-lived token, bound to one asset, expiry/revocation, path-scope validation |
| **Local HLS delivery** | ✅ | Playlist URI rewriting, per-segment authorisation, `HEAD` and `Range` support |
| **Token redaction & security headers** | ✅ | Global `Referrer-Policy: no-referrer`; request-log URIs are redacted |

### Not implemented yet

- User sign-up / login API — principals and API tokens must currently be written
  to the database directly (see [`docs/API.md`](docs/API.md))
- ABR / multi-bitrate transcoding
- Recommendation system, admin console
- Front-end player

---

## Media pipeline

![Media pipeline](docs/assets/media-pipeline.svg)

**HLS layout**

```
hls/<asset_id>/master.m3u8
hls/<asset_id>/index.m3u8
hls/<asset_id>/seg_00000.ts
```

**Encoders**

- Default is `mpeg4` (LGPL-safe).
- `h264_nvenc` is recommended when an NVIDIA GPU is available.
- `h264_vaapi` is supported for VAAPI-capable hardware.
- **`libx264` is explicitly rejected.** It is GPL-licensed and would impose GPL
  terms on the combined work; the Worker refuses to start with it configured.

**READY rule** — an asset becomes publishable only when real HLS artifacts exist
(`origin = 'real'`: master playlist, media playlist and at least one segment).
Mock artifacts (`origin = 'mock'`) are recorded for pipeline testing but can
never satisfy the READY predicate.

---

## Technology stack

![Technology stack](docs/assets/technology-stack.svg)

| Layer | Choice |
|---|---|
| Language | Rust (edition 2021, MSRV 1.85) |
| HTTP | Axum 0.8, Tokio, tower-http |
| Database | PostgreSQL 13+ via SQLx 0.8 (compile-time checked queries, embedded migrations) |
| Media | FFmpeg 7.x / 8.x, **LGPL build required** |
| Storage | Local filesystem or S3-compatible object storage (SigV4) |

---

## Quick start

### Prerequisites

- Linux (verified on Ubuntu 20.04)
- Rust 1.85+
- PostgreSQL 13+ (PostgreSQL 12 works but requires `pgcrypto`)
- **An LGPL-built FFmpeg 7 / 8** — see [`docs/FFMPEG_RUNTIME.md`](docs/FFMPEG_RUNTIME.md)

### Minimal startup

```bash
# 1. Database
sudo -u postgres psql -c "CREATE ROLE opendrama LOGIN PASSWORD 'changeme'"
sudo -u postgres createdb -O opendrama opendrama

# 2. Configuration
cp .env.example .env
$EDITOR .env    # at minimum set DATABASE_URL and WORKER_FFMPEG_PATH

# 3. Build
export DATABASE_URL="postgres://opendrama:changeme@127.0.0.1:5432/opendrama"
cargo build --release -p opendrama-api -p opendrama-media

# 4. Run (the API applies database migrations on startup)
set -a; source .env; set +a
./target/release/opendrama-api &
./target/release/opendrama-worker &
```

Verify:

```bash
curl -s http://127.0.0.1:8080/healthz
# {"status":"ok","api":{"status":"ok"},"database":{"status":"ok",...},"build":{"version":"0.1.0"}}
```

For the full deployment guide see **[INSTALL.md](INSTALL.md)**; for every
configuration variable see **[CONFIGURATION.md](CONFIGURATION.md)**.

---

## Documentation

| Document | Contents |
|---|---|
| [INSTALL.md](INSTALL.md) | Linux deployment guide, including systemd examples |
| [CONFIGURATION.md](CONFIGURATION.md) | All environment variables, defaults and validation rules |
| [docs/FFMPEG_RUNTIME.md](docs/FFMPEG_RUNTIME.md) | FFmpeg build, LGPL compliance checklist, H.264 patent TODO |
| [docs/API.md](docs/API.md) | API reference, authentication and error codes |
| [docs/RELEASE-CHECKLIST.md](docs/RELEASE-CHECKLIST.md) | Pre-release checklist |
| [NOTICE](NOTICE) | Third-party components and licence notices |

---

## Known limitations (0.1.0)

| Limitation | Description |
|---|---|
| **Local backend is served by the API** | Local filesystem storage has no directly reachable storage service, so once authorisation succeeds the API returns the media bytes itself (no 302 to a public URL). The S3 backend still uses presigned URLs and the API does not transfer bytes. |
| **32 MiB per-object limit on local delivery** | Local reads load the whole object into memory. Objects larger than `MAX_LOCAL_READ_BYTES` (32 MiB) are rejected safely (HTTP 500) with no unbounded allocation. Local mode suits development, demos and small deployments; use S3-compatible storage plus a CDN for large-scale delivery. |
| **Browser HLS playback not verified** | There is no front-end player; delivery is verified only at the HTTP layer (`NOT_TESTED`). |
| **Concurrency and large-file performance not verified** | No load-test data (`NOT_TESTED`); `bench/` contains scripts only. |
| **S3 backend not verified against a real endpoint** | The SigV4 implementation has independent signature tests but has not been validated against real AWS or MinIO. |
| **H.264 patent licensing unresolved** | Legal review is required before commercial distribution; see [NOTICE](NOTICE) §2. |
| **LGPL dynamic linking not done** | The verified build is statically linked; distributing binaries requires dynamic linking. |
| **Docker deployment not verified** | The build environment had no Docker daemon; native Linux deployment is verified. |
| **No user sign-up API** | Principals and tokens must be written to the database directly. |

---

## Licence

Source code is licensed under the **Apache License 2.0** — see [LICENSE](LICENSE).

Third-party components, FFmpeg LGPL obligations and H.264 patent considerations
are documented in [NOTICE](NOTICE).

> ⚠️ **A successful LGPL build does not mean H.264 patent licensing is resolved.**
> These are two independent problems. This release is an Apache-2.0 **source**
> release: it grants no binary distribution permission and makes no claim that
> H.264 patent licensing has been obtained.
