-- OpenDrama Engine — 规模化测试数据生成
--
-- 目标规模（可用 psql 变量覆盖）：
--   categories : 20
--   tags       : 50
--   dramas     : 1000
--   episodes   : 100000（平均每部 100 集）
--
-- 用法：
--   docker exec -i <postgres容器> psql -U opendrama -d opendrama \
--       -v dramas=1000 -v episodes=100000 -f /bench/seed_scale.sql
--
-- 本脚本可重复执行：使用固定 UUID 命名空间（md5 派生），
-- 重复执行会因主键冲突而跳过（ON CONFLICT DO NOTHING）。

\set ON_ERROR_STOP on

-- 清理与重建（仅用于测试库！）
TRUNCATE episode, drama_tag, drama, tag, category RESTART IDENTITY CASCADE;

INSERT INTO category (id, name, slug, sort_order)
SELECT
    md5('category-' || i)::uuid,
    '分类' || i,
    'category-' || i,
    i
FROM generate_series(1, 20) AS i;

INSERT INTO tag (id, name, slug)
SELECT
    md5('tag-' || i)::uuid,
    '标签' || i,
    'tag-' || i
FROM generate_series(1, 50) AS i;

INSERT INTO drama (id, title, description, cover_url, category_id, status, created_at, updated_at)
SELECT
    md5('drama-' || i)::uuid,
    '短剧' || i,
    '自动生成的测试短剧 ' || i,
    CASE WHEN i % 3 = 0 THEN 'https://example.com/cover/' || i || '.jpg' ELSE NULL END,
    md5('category-' || (1 + (i % 20)))::uuid,
    CASE
        WHEN i % 10 = 0 THEN 'draft'
        WHEN i % 17 = 0 THEN 'archived'
        ELSE 'published'
    END,
    now() - (i || ' minutes')::interval,
    now()
FROM generate_series(1, :dramas) AS i;

-- 每部短剧 3 个标签（TRUNCATE 之后表为空，无需 ON CONFLICT）
INSERT INTO drama_tag (drama_id, tag_id)
SELECT
    md5('drama-' || d)::uuid,
    md5('tag-' || (1 + ((d + t) % 50)))::uuid
FROM generate_series(1, :dramas) AS d
CROSS JOIN generate_series(1, 3) AS t;

-- 分集：把 episodes 总数尽量均匀分配到每部短剧
INSERT INTO episode (id, drama_id, episode_number, title, duration, media_status)
SELECT
    md5('episode-' || d || '-' || n)::uuid,
    md5('drama-' || d)::uuid,
    n,
    '第' || n || '集',
    90 + (n % 60),
    CASE WHEN (d + n) % 8 = 0 THEN 'pending' ELSE 'ready' END
FROM generate_series(1, :dramas) AS d
CROSS JOIN generate_series(1, (:episodes / :dramas)) AS n;

ANALYZE category;
ANALYZE tag;
ANALYZE drama;
ANALYZE drama_tag;
ANALYZE episode;

SELECT
    (SELECT count(*) FROM category)  AS categories,
    (SELECT count(*) FROM tag)       AS tags,
    (SELECT count(*) FROM drama)     AS dramas,
    (SELECT count(*) FROM drama_tag) AS drama_tags,
    (SELECT count(*) FROM episode)   AS episodes;
