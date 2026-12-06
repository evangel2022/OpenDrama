-- OpenDrama Engine — 10 万集规模下的查询计划与执行时间
-- 用法：
--   docker exec -i opendrama-postgres-1 psql -U opendrama -d opendrama \
--       -v ON_ERROR_STOP=1 -f /path/to/explain_10k.sql

\pset pager off

\echo '===== [Q1] 短剧分页（默认排序 created_at DESC, id DESC）====='
EXPLAIN (ANALYZE, BUFFERS, TIMING)
SELECT id, title, description, cover_url, category_id, status, created_at, updated_at
FROM drama d
ORDER BY d.created_at DESC, d.id DESC
LIMIT 20 OFFSET 0;

\echo '===== [Q2] 分类筛选 + 分页 ====='
EXPLAIN (ANALYZE, BUFFERS, TIMING)
SELECT id, title, description, cover_url, category_id, status, created_at, updated_at
FROM drama d
WHERE d.category_id = (SELECT id FROM category ORDER BY sort_order LIMIT 1)
ORDER BY d.created_at DESC, d.id DESC
LIMIT 20 OFFSET 0;

\echo '===== [Q3] 标签筛选（EXISTS 子查询）====='
EXPLAIN (ANALYZE, BUFFERS, TIMING)
SELECT id, title, description, cover_url, category_id, status, created_at, updated_at
FROM drama d
WHERE EXISTS (
    SELECT 1 FROM drama_tag dt JOIN tag t ON t.id = dt.tag_id
    WHERE dt.drama_id = d.id AND t.slug = 'tag-7'
)
ORDER BY d.created_at DESC, d.id DESC
LIMIT 20 OFFSET 0;

\echo '===== [Q4] 分集列表（按 drama_id + episode_number）====='
EXPLAIN (ANALYZE, BUFFERS, TIMING)
SELECT id, drama_id, episode_number, title, duration, media_status, created_at
FROM episode
WHERE drama_id = (SELECT id FROM drama ORDER BY created_at DESC LIMIT 1)
ORDER BY episode_number ASC;

\echo '===== [Q5] 短剧详情 + 分集计数 ====='
EXPLAIN (ANALYZE, BUFFERS, TIMING)
SELECT d.id, d.title, d.description, d.cover_url, d.category_id, d.status,
       d.created_at, d.updated_at,
       c.id AS cat_id, c.name AS cat_name, c.slug AS cat_slug,
       (SELECT COUNT(*) FROM episode e WHERE e.drama_id = d.id) AS episode_count
FROM drama d
LEFT JOIN category c ON c.id = d.category_id
WHERE d.id = (SELECT id FROM drama ORDER BY created_at DESC LIMIT 1);

\echo '===== [Q6] 列表 COUNT(*)（分页总数）====='
EXPLAIN (ANALYZE, BUFFERS, TIMING)
SELECT COUNT(*) FROM drama d
WHERE d.category_id = (SELECT id FROM category ORDER BY sort_order LIMIT 1);

\echo '===== [Q7] 深分页（OFFSET 5000）====='
EXPLAIN (ANALYZE, BUFFERS, TIMING)
SELECT id, title FROM drama d
ORDER BY d.created_at DESC, d.id DESC
LIMIT 20 OFFSET 5000;

\echo '===== 索引清单 ====='
SELECT tablename, indexname, indexdef
FROM pg_indexes
WHERE schemaname = current_schema()
ORDER BY tablename, indexname;
