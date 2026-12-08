-- OpenDrama Engine: 播放授权（T-05）
--
-- 设计要点：
-- 1. 授权绑定到具体媒体资产（media_asset_id 外键）；
-- 2. 只保存令牌的 SHA-256 哈希，**不保存原始令牌**；
-- 3. 过期时间显式存储，过期即失效；
-- 4. 幂等迁移（IF NOT EXISTS），不破坏既有数据。

CREATE TABLE IF NOT EXISTS playback_grant (
    id             UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    media_asset_id UUID        NOT NULL REFERENCES media_asset (id) ON DELETE CASCADE,
    -- 令牌哈希（SHA-256 hex）。唯一，避免同一令牌被重复登记。
    token_hash     TEXT        NOT NULL CHECK (token_hash ~ '^[0-9a-f]{64}$'),
    expires_at     TIMESTAMPTZ NOT NULL,
    revoked        BOOLEAN     NOT NULL DEFAULT false,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX IF NOT EXISTS playback_grant_token_hash_key
    ON playback_grant (token_hash);

-- 按资产查询有效授权（撤销）
CREATE INDEX IF NOT EXISTS playback_grant_asset_idx
    ON playback_grant (media_asset_id, created_at DESC);

-- 过期清理扫描
CREATE INDEX IF NOT EXISTS playback_grant_expiry_idx
    ON playback_grant (expires_at)
    WHERE revoked = false;
