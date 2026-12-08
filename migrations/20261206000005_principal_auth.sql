-- OpenDrama Engine: 最小身份与上传归属（T-06）
--
-- 背景：项目此前没有任何用户/身份模型。本迁移引入最小可用设计：
--
-- 1. `principal`：认证主体（用户）。ID 为 UUID，不可枚举。
-- 2. `api_token`：令牌只保存 SHA-256 哈希，**永不保存明文**。
-- 3. `media_asset.owner_principal_id`：媒体归属，实现「用户不得访问他人上传」。
--
-- 设计与既有约定保持一致：UUID 主键、TEXT+CHECK 枚举、TIMESTAMPTZ、IF NOT EXISTS。

-- ---------------------------------------------------------------------------
-- 认证主体
-- ---------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS principal (
    id         UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    name       TEXT        NOT NULL CHECK (length(trim(name)) > 0),
    disabled   BOOLEAN     NOT NULL DEFAULT false,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS principal_created_idx ON principal (created_at DESC, id DESC);


-- ---------------------------------------------------------------------------
-- API 令牌（只存哈希）
-- ---------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS api_token (
    id           UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    principal_id UUID        NOT NULL REFERENCES principal (id) ON DELETE CASCADE,
    -- 令牌的 SHA-256 十六进制摘要；明文永不落库
    token_hash   TEXT        NOT NULL CHECK (token_hash ~ '^[0-9a-f]{64}$'),
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at   TIMESTAMPTZ,
    revoked      BOOLEAN     NOT NULL DEFAULT false
);

CREATE UNIQUE INDEX IF NOT EXISTS api_token_hash_key ON api_token (token_hash);

CREATE INDEX IF NOT EXISTS api_token_principal_idx
    ON api_token (principal_id, created_at DESC);


-- ---------------------------------------------------------------------------
-- 媒体归属
-- ---------------------------------------------------------------------------
-- 允许 NULL 以兼容 T-03 已存在的历史记录（它们没有归属主体）。
-- 新上传的资产**必须**写入 owner_principal_id（由应用层强制）。
ALTER TABLE media_asset
    ADD COLUMN IF NOT EXISTS owner_principal_id UUID
        REFERENCES principal (id) ON DELETE SET NULL;

-- 按归属查询上传记录（GET /uploads/{id} 的授权判定）
CREATE INDEX IF NOT EXISTS media_asset_owner_idx
    ON media_asset (owner_principal_id, created_at DESC)
    WHERE owner_principal_id IS NOT NULL;
