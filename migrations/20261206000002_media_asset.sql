-- OpenDrama Engine: 媒体资产业务表
--
-- 对应 T-03「媒体资产数据模型」。
--
-- 设计说明：
-- 1. object_key 唯一：同一物理对象只能被一条资产记录引用，避免重复归属；
-- 2. 不保存任何存储凭据；
-- 3. 不保存宿主机绝对路径——object_key 是相对的逻辑键；
-- 4. checksum 保存 SHA-256 十六进制（64 字符），用 CHECK 约束保证格式；
-- 5. upload_status 使用与 domain 层一致的枚举值；
-- 6. 采用 IF NOT EXISTS 保证迁移可重复执行，且不破坏已有数据。

CREATE TABLE IF NOT EXISTS media_asset (
    id                UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    object_key        TEXT        NOT NULL CHECK (length(trim(object_key)) > 0),
    original_filename TEXT        NOT NULL CHECK (length(trim(original_filename)) > 0),
    content_type      TEXT        NOT NULL CHECK (length(trim(content_type)) > 0),
    file_size         BIGINT      NOT NULL CHECK (file_size > 0),
    checksum          TEXT        NOT NULL CHECK (checksum ~ '^[0-9a-f]{64}$'),
    storage_backend   TEXT        NOT NULL CHECK (storage_backend IN ('local', 's3')),
    upload_status     TEXT        NOT NULL DEFAULT 'pending'
                                  CHECK (upload_status IN ('completed', 'pending', 'failed')),
    created_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at        TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- 同一对象键只能有一条记录
CREATE UNIQUE INDEX IF NOT EXISTS media_asset_object_key_key ON media_asset (object_key);

-- 按状态查询（用于待清理对象的补偿扫描）
CREATE INDEX IF NOT EXISTS media_asset_status_created_idx
    ON media_asset (upload_status, created_at);

-- 按内容摘要查询（用于后续去重/完整性校验）
CREATE INDEX IF NOT EXISTS media_asset_checksum_idx ON media_asset (checksum);

-- 创建时间排序（资产列表）
CREATE INDEX IF NOT EXISTS media_asset_created_at_idx
    ON media_asset (created_at DESC, id DESC);
