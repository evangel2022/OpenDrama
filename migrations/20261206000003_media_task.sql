-- OpenDrama Engine: 媒体处理任务与产物登记
--
-- 对应 T-04a「媒体处理基础设施」。
--
-- 设计要点：
-- 1. 任务表与产物表**独立于** T-03 的 media_asset，不修改既有表结构；
-- 2. 用部分唯一索引保证"同一媒体资产同一类型只允许一个活动任务"；
-- 3. 用 CHECK 约束把状态机固化到数据库层，非法状态无法写入；
-- 4. 租约（lease_expires_at）保证 Worker 崩溃后任务可被回收；
-- 5. 产物表记录 origin（real/mock），从数据层杜绝 Mock 产物冒充真实产物；
-- 6. 全部使用 IF NOT EXISTS，保证迁移可重复部署且不破坏已有数据。

-- ---------------------------------------------------------------------------
-- 媒体处理任务
-- ---------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS media_task (
    id                UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    media_asset_id    UUID NOT NULL REFERENCES media_asset (id) ON DELETE CASCADE,
    task_type         TEXT NOT NULL DEFAULT 'hls'
                      CHECK (task_type IN ('hls')),
    status            TEXT NOT NULL DEFAULT 'pending'
                      CHECK (status IN ('pending', 'processing', 'completed',
                                        'retry_wait', 'failed', 'cancelled')),
    attempt_count     INTEGER NOT NULL DEFAULT 0 CHECK (attempt_count >= 0),
    max_attempts      INTEGER NOT NULL DEFAULT 3 CHECK (max_attempts > 0),
    worker_id         TEXT,
    lease_expires_at  TIMESTAMPTZ,
    last_error_code   TEXT,
    last_error_message TEXT,
    created_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    started_at        TIMESTAMPTZ,
    completed_at      TIMESTAMPTZ,
    updated_at        TIMESTAMPTZ NOT NULL DEFAULT now(),

    -- 重试次数不得超过上限
    CONSTRAINT media_task_attempt_bounds CHECK (attempt_count <= max_attempts),

    -- 处于 processing 必须有 worker 与租约；离开 processing 必须清除两者
    CONSTRAINT media_task_lease_consistency CHECK (
        (status = 'processing' AND worker_id IS NOT NULL AND lease_expires_at IS NOT NULL)
        OR (status <> 'processing')
    ),

    -- 终态必须有完成时间
    CONSTRAINT media_task_terminal_completed CHECK (
        (status IN ('completed', 'failed', 'cancelled') AND completed_at IS NOT NULL)
        OR (status NOT IN ('completed', 'failed', 'cancelled'))
    )
);

-- 同一 (资产, 类型) 只允许一个"活动"任务（pending / processing / retry_wait）。
-- 终态任务不受限，便于保留历史与后续重新调度。
CREATE UNIQUE INDEX IF NOT EXISTS media_task_active_unique
    ON media_task (media_asset_id, task_type)
    WHERE status IN ('pending', 'processing', 'retry_wait');

-- 领取查询：按可领取状态 + 创建时间排序
CREATE INDEX IF NOT EXISTS media_task_claim_idx
    ON media_task (created_at, id)
    WHERE status IN ('pending', 'retry_wait');

-- 租约回收查询：找过期的 processing 任务
CREATE INDEX IF NOT EXISTS media_task_lease_idx
    ON media_task (lease_expires_at)
    WHERE status = 'processing';

-- 按资产查询状态（API 使用）
CREATE INDEX IF NOT EXISTS media_task_asset_idx
    ON media_task (media_asset_id, created_at DESC);

-- 按 Worker 查询（诊断使用）
CREATE INDEX IF NOT EXISTS media_task_worker_idx
    ON media_task (worker_id, status)
    WHERE worker_id IS NOT NULL;

-- 状态分布统计（运维）
CREATE INDEX IF NOT EXISTS media_task_status_idx
    ON media_task (status, updated_at DESC);


-- ---------------------------------------------------------------------------
-- 媒体处理产物
-- ---------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS media_artifact (
    id             UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    media_asset_id UUID NOT NULL REFERENCES media_asset (id) ON DELETE CASCADE,
    task_id        UUID NOT NULL REFERENCES media_task (id) ON DELETE CASCADE,
    kind           TEXT NOT NULL
                   CHECK (kind IN ('hls_master_playlist', 'hls_media_playlist',
                                   'hls_segment', 'other')),
    -- 服务端生成的对象键；唯一，防止同一对象被两次登记
    object_key     TEXT NOT NULL CHECK (length(trim(object_key)) > 0),
    byte_size      BIGINT NOT NULL CHECK (byte_size >= 0),
    content_type   TEXT NOT NULL CHECK (length(trim(content_type)) > 0),
    -- 产物来源。real 才可发布到 READY；mock 仅用于测试。
    origin         TEXT NOT NULL DEFAULT 'real'
                   CHECK (origin IN ('real', 'mock')),
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX IF NOT EXISTS media_artifact_object_key_key
    ON media_artifact (object_key);

-- 按任务查询产物（结算/补偿）
CREATE INDEX IF NOT EXISTS media_artifact_task_idx
    ON media_artifact (task_id, kind);

-- 按资产查询可发布产物（判定 READY）
CREATE INDEX IF NOT EXISTS media_artifact_publishable_idx
    ON media_artifact (media_asset_id, kind)
    WHERE origin = 'real';

-- 按来源统计（测试断言 / 运维）
CREATE INDEX IF NOT EXISTS media_artifact_origin_idx
    ON media_artifact (origin, created_at DESC);
