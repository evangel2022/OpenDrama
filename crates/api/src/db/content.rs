//! 内容数据访问层。
//!
//! 所有 SQL 集中在此模块，路由层只做参数解析与错误映射。

use chrono::{DateTime, Utc};
use opendrama_domain::{
    Category, Drama, DramaDetail, DramaStatus, Episode, EpisodeMediaStatus, PageQuery, Tag,
};
use sqlx::PgPool;
use uuid::Uuid;

use crate::error::{AppError, AppResult};

/// 短剧列表筛选条件。
#[derive(Debug, Clone, Default)]
pub struct DramaFilter {
    /// 按分类筛选。
    pub category_id: Option<Uuid>,
    /// 按标签 slug 筛选。
    pub tag_slug: Option<String>,
    /// 按状态筛选。
    pub status: Option<DramaStatus>,
}

/// 查询全部分类，按 sort_order 稳定排序。
pub async fn list_categories(pool: &PgPool) -> AppResult<Vec<Category>> {
    let rows = sqlx::query_as!(
        Category,
        r#"
        SELECT id, name, slug, sort_order, created_at
        FROM category
        ORDER BY sort_order ASC, id ASC
        "#,
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// 查询全部标签。
pub async fn list_tags(pool: &PgPool) -> AppResult<Vec<Tag>> {
    let rows = sqlx::query_as!(
        Tag,
        r#"
        SELECT id, name, slug
        FROM tag
        ORDER BY name ASC, id ASC
        "#,
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// 分页查询短剧，支持分类、标签与状态筛选。
///
/// 返回 `(rows, total)`。排序固定为 `created_at DESC, id DESC` 以保证稳定分页。
pub async fn list_dramas(
    pool: &PgPool,
    filter: &DramaFilter,
    page: PageQuery,
) -> AppResult<(Vec<Drama>, i64)> {
    // 标签筛选通过 EXISTS 子查询实现，避免 JOIN 造成的行重复，也便于命中
    // drama_tag(tag_id, drama_id) 索引。
    let rows = sqlx::query_as!(
        DramaSelectRow,
        r#"
        SELECT d.id,
               d.title,
               d.description,
               d.cover_url,
               d.category_id,
               d.status AS "status: String",
               d.created_at,
               d.updated_at
        FROM drama d
        WHERE ($1::uuid IS NULL OR d.category_id = $1)
          AND ($2::text IS NULL OR EXISTS (
                SELECT 1
                FROM drama_tag dt
                JOIN tag t ON t.id = dt.tag_id
                WHERE dt.drama_id = d.id AND t.slug = $2
              ))
          AND ($3::text IS NULL OR d.status = $3)
        ORDER BY d.created_at DESC, d.id DESC
        LIMIT $4 OFFSET $5
        "#,
        filter.category_id,
        filter.tag_slug.as_deref(),
        filter.status.map(|s| s.as_str()),
        page.limit,
        page.offset(),
    )
    .fetch_all(pool)
    .await?;

    let total: i64 = sqlx::query_scalar!(
        r#"
        SELECT COUNT(*) AS "count!"
        FROM drama d
        WHERE ($1::uuid IS NULL OR d.category_id = $1)
          AND ($2::text IS NULL OR EXISTS (
                SELECT 1
                FROM drama_tag dt
                JOIN tag t ON t.id = dt.tag_id
                WHERE dt.drama_id = d.id AND t.slug = $2
              ))
          AND ($3::text IS NULL OR d.status = $3)
        "#,
        filter.category_id,
        filter.tag_slug.as_deref(),
        filter.status.map(|s| s.as_str()),
    )
    .fetch_one(pool)
    .await?;

    let dramas = rows.into_iter().map(drama_from_row).collect();
    Ok((dramas, total))
}

/// 查询单个短剧详情（含分类、标签与分集数）。
pub async fn get_drama(pool: &PgPool, id: Uuid) -> AppResult<Option<DramaDetail>> {
    let row = sqlx::query!(
        r#"
        SELECT d.id,
               d.title,
               d.description,
               d.cover_url,
               d.category_id,
               d.status AS "status: String",
               d.created_at,
               d.updated_at,
               c.id          AS "cat_id?",
               c.name        AS "cat_name?",
               c.slug        AS "cat_slug?",
               c.sort_order  AS "cat_sort_order?",
               c.created_at  AS "cat_created_at?",
               (SELECT COUNT(*) FROM episode e WHERE e.drama_id = d.id) AS "episode_count!"
        FROM drama d
        LEFT JOIN category c ON c.id = d.category_id
        WHERE d.id = $1
        "#,
        id,
    )
    .fetch_optional(pool)
    .await?;

    let Some(row) = row else {
        return Ok(None);
    };

    let tags = sqlx::query_as!(
        Tag,
        r#"
        SELECT t.id, t.name, t.slug
        FROM tag t
        JOIN drama_tag dt ON dt.tag_id = t.id
        WHERE dt.drama_id = $1
        ORDER BY t.name ASC, t.id ASC
        "#,
        id,
    )
    .fetch_all(pool)
    .await?;

    let category = match (
        row.cat_id,
        row.cat_name,
        row.cat_slug,
        row.cat_sort_order,
        row.cat_created_at,
    ) {
        (Some(cid), Some(name), Some(slug), Some(sort_order), Some(created_at)) => Some(Category {
            id: cid,
            name,
            slug,
            sort_order,
            created_at,
        }),
        _ => None,
    };

    let status = DramaStatus::parse(&row.status).ok_or_else(|| {
        AppError::Internal(format!("unknown drama status in database: {}", row.status))
    })?;

    Ok(Some(DramaDetail {
        drama: Drama {
            id: row.id,
            title: row.title,
            description: row.description,
            cover_url: row.cover_url,
            category_id: row.category_id,
            status,
            created_at: row.created_at,
            updated_at: row.updated_at,
        },
        category,
        tags,
        episode_count: row.episode_count,
    }))
}

/// 查询某短剧的全部分集，按编号升序。
///
/// 返回 `None` 表示短剧不存在（用于区分"不存在"与"空分集列表"）。
pub async fn list_episodes(pool: &PgPool, drama_id: Uuid) -> AppResult<Option<Vec<Episode>>> {
    let exists: Option<Uuid> = sqlx::query_scalar("SELECT id FROM drama WHERE id = $1")
        .bind(drama_id)
        .fetch_optional(pool)
        .await?;

    if exists.is_none() {
        return Ok(None);
    }

    let rows = sqlx::query!(
        r#"
        SELECT id, drama_id, episode_number, title, duration,
               media_status AS "media_status: String",
               created_at
        FROM episode
        WHERE drama_id = $1
        ORDER BY episode_number ASC
        "#,
        drama_id,
    )
    .fetch_all(pool)
    .await?;

    let mut episodes = Vec::with_capacity(rows.len());
    for row in rows {
        let media_status = EpisodeMediaStatus::parse(&row.media_status).ok_or_else(|| {
            AppError::Internal(format!(
                "unknown episode media_status in database: {}",
                row.media_status
            ))
        })?;
        episodes.push(Episode {
            id: row.id,
            drama_id: row.drama_id,
            episode_number: row.episode_number,
            title: row.title,
            duration: row.duration,
            media_status,
            created_at: row.created_at,
        });
    }

    Ok(Some(episodes))
}

/// 内部行 -> 领域类型转换。
fn drama_from_row(row: DramaSelectRow) -> Drama {
    // status 已由数据库 CHECK 约束保证合法；若出现未知值回退为 draft，
    // 避免单个脏行导致整个列表请求失败。
    let status = DramaStatus::parse(&row.status).unwrap_or(DramaStatus::Draft);
    Drama {
        id: row.id,
        title: row.title,
        description: row.description,
        cover_url: row.cover_url,
        category_id: row.category_id,
        status,
        created_at: row.created_at,
        updated_at: row.updated_at,
    }
}

/// 短剧列表查询的行类型，字段与 SELECT 列一一对应。
struct DramaSelectRow {
    id: Uuid,
    title: String,
    description: String,
    cover_url: Option<String>,
    category_id: Option<Uuid>,
    status: String,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}
