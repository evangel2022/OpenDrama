-- OpenDrama Engine: 内容领域基础表
--
-- 设计要点：
-- 1. 使用 UUID 主键，便于后续分布式写入与 Worker 生成 ID。
-- 2. 所有外键显式命名策略，删除行为明确。
-- 3. 为真实查询路径建立索引（分页、分类筛选、标签筛选、分集排序）。

CREATE TABLE category (
    id          UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    name        TEXT        NOT NULL CHECK (length(trim(name)) > 0),
    slug        TEXT        NOT NULL CHECK (length(trim(slug)) > 0),
    sort_order  INTEGER     NOT NULL DEFAULT 0,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX category_slug_key ON category (slug);
-- 分类列表按 sort_order、再按 id 稳定排序
CREATE INDEX category_sort_idx ON category (sort_order, id);


CREATE TABLE drama (
    id          UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    title       TEXT        NOT NULL CHECK (length(trim(title)) > 0),
    description TEXT        NOT NULL DEFAULT '',
    cover_url   TEXT,
    category_id UUID REFERENCES category (id) ON DELETE SET NULL,
    status      TEXT        NOT NULL DEFAULT 'draft'
                            CHECK (status IN ('draft', 'published', 'archived')),
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- 短剧默认列表：按 created_at DESC, id DESC 稳定分页
CREATE INDEX drama_created_at_idx ON drama (created_at DESC, id DESC);
-- 分类筛选 + 稳定分页：等值列在前，排序列在后
CREATE INDEX drama_category_created_idx ON drama (category_id, created_at DESC, id DESC);
-- 状态筛选
CREATE INDEX drama_status_created_idx ON drama (status, created_at DESC, id DESC);


CREATE TABLE tag (
    id   UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    name TEXT NOT NULL CHECK (length(trim(name)) > 0),
    slug TEXT NOT NULL CHECK (length(trim(slug)) > 0)
);

CREATE UNIQUE INDEX tag_slug_key ON tag (slug);


CREATE TABLE drama_tag (
    drama_id UUID NOT NULL REFERENCES drama (id) ON DELETE CASCADE,
    tag_id   UUID NOT NULL REFERENCES tag (id)   ON DELETE CASCADE,
    PRIMARY KEY (drama_id, tag_id)
);

-- 反向查询：按标签筛选短剧
CREATE INDEX drama_tag_tag_id_idx ON drama_tag (tag_id, drama_id);


CREATE TABLE episode (
    id             UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    drama_id       UUID        NOT NULL REFERENCES drama (id) ON DELETE CASCADE,
    episode_number INTEGER     NOT NULL CHECK (episode_number > 0),
    title          TEXT        NOT NULL DEFAULT '',
    duration       INTEGER     NOT NULL DEFAULT 0 CHECK (duration >= 0),
    media_status   TEXT        NOT NULL DEFAULT 'pending'
                               CHECK (media_status IN ('pending', 'processing', 'ready', 'failed')),
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- 同一短剧下分集编号唯一（任务书要求）
CREATE UNIQUE INDEX episode_drama_number_key ON episode (drama_id, episode_number);
-- 分集列表按编号升序稳定返回
CREATE INDEX episode_drama_number_idx ON episode (drama_id, episode_number);
