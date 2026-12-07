//! 内容查询接口的集成测试。
//!
//! 每个测试使用独立 schema，验证真实 SQL 与真实 HTTP 层。

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::TestDb;
use http_body_util::BodyExt;
use opendrama_api::{router, AppState, BuildInfo};
use serde_json::Value;
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

/// 构造一次请求并解析 JSON 响应体。
async fn call(pool: &PgPool, method: &str, uri: &str) -> (StatusCode, Value) {
    // 内容接口不涉及存储，这里使用一个最小的临时本地存储即可。
    let storage_dir =
        std::env::temp_dir().join(format!("od-content-test-{}", Uuid::new_v4().simple()));
    let local = opendrama_api::storage::LocalStorage::new(&storage_dir)
        .await
        .expect("create temp storage");
    let state = AppState::new(
        pool.clone(),
        BuildInfo::current(),
        opendrama_api::StorageHandle::local(local),
    );
    let app = router(state);
    let result = send(app, method, uri).await;
    let _ = std::fs::remove_dir_all(&storage_dir);
    result
}

async fn send(app: axum::Router, method: &str, uri: &str) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .expect("valid request");

    let resp = app.oneshot(req).await.expect("router must respond");
    let status = resp.status();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .expect("body collectable")
        .to_bytes();

    // 空响应体（如 204）视为 null。
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, json)
}

/// 插入基础测试数据：2 个分类、3 部短剧、2 个标签、若干分集。
async fn seed(pool: &PgPool) -> SeedIds {
    let cat_action = Uuid::new_v4();
    let cat_romance = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO category (id, name, slug, sort_order) VALUES ($1,'动作','action',20), ($2,'言情','romance',10)",
    )
    .bind(cat_action)
    .bind(cat_romance)
    .execute(pool)
    .await
    .expect("insert categories");

    let tag_hot = Uuid::new_v4();
    let tag_new = Uuid::new_v4();
    sqlx::query("INSERT INTO tag (id, name, slug) VALUES ($1,'热门','hot'), ($2,'新剧','new')")
        .bind(tag_hot)
        .bind(tag_new)
        .execute(pool)
        .await
        .expect("insert tags");

    // 刻意设置不同的 created_at，确保排序可预测。
    let d1 = Uuid::new_v4();
    let d2 = Uuid::new_v4();
    let d3 = Uuid::new_v4();
    sqlx::query(
        r#"
        INSERT INTO drama (id, title, description, cover_url, category_id, status, created_at, updated_at) VALUES
            ($1, '动作之王', '动作剧情', NULL, $4, 'published', now() - interval '3 day', now()),
            ($2, '都市爱情', '言情剧情', 'https://example.com/c.jpg', $5, 'published', now() - interval '2 day', now()),
            ($3, '草稿剧',   '未发布',   NULL, $5, 'draft',     now() - interval '1 day', now())
        "#,
    )
    .bind(d1)
    .bind(d2)
    .bind(d3)
    .bind(cat_action)
    .bind(cat_romance)
    .execute(pool)
    .await
    .expect("insert dramas");

    sqlx::query("INSERT INTO drama_tag (drama_id, tag_id) VALUES ($1,$2), ($3,$2)")
        .bind(d1)
        .bind(tag_hot)
        .bind(d2)
        .execute(pool)
        .await
        .expect("insert drama_tag");

    for (idx, drama_id) in [d1, d2].into_iter().enumerate() {
        for ep in 1..=3 {
            sqlx::query(
                "INSERT INTO episode (drama_id, episode_number, title, duration, media_status) VALUES ($1,$2,$3,$4,'ready')",
            )
            .bind(drama_id)
            .bind(ep)
            .bind(format!("第{ep}集"))
            .bind(60 * ep + idx as i32)
            .execute(pool)
            .await
            .expect("insert episode");
        }
    }

    SeedIds {
        cat_action,
        cat_romance,
        tag_hot,
        d1,
        d2,
        d3,
    }
}

#[allow(dead_code)]
struct SeedIds {
    cat_action: Uuid,
    cat_romance: Uuid,
    tag_hot: Uuid,
    d1: Uuid,
    d2: Uuid,
    d3: Uuid,
}

/// 执行一个带隔离 schema 的测试体。
macro_rules! db_test {
    ($name:ident, |$pool:ident, $ids:ident| $body:block) => {
        #[tokio::test]
        async fn $name() {
            let Some(db) = TestDb::setup().await else {
                return;
            };
            let $pool: &PgPool = &db.pool;
            let $ids = seed($pool).await;
            let _ = &$ids;
            let result = async $body.await;
            db.cleanup().await;
            result
        }
    };
}

db_test!(list_categories_returns_sorted, |pool, _ids| {
    let (status, json) = call(pool, "GET", "/api/v1/categories").await;
    assert_eq!(status, StatusCode::OK);
    let items = json["items"].as_array().expect("items array");
    assert_eq!(items.len(), 2);
    // sort_order 升序：romance(10) 在前
    assert_eq!(items[0]["slug"], "romance");
    assert_eq!(items[1]["slug"], "action");
});

db_test!(list_tags_returns_all, |pool, _ids| {
    let (status, json) = call(pool, "GET", "/api/v1/tags").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["items"].as_array().unwrap().len(), 2);
});

db_test!(list_dramas_paginates, |pool, _ids| {
    let (status, json) = call(pool, "GET", "/api/v1/dramas?page=1&limit=2").await;
    assert_eq!(status, StatusCode::OK);
    let page = &json["page"];
    assert_eq!(page["items"].as_array().unwrap().len(), 2);
    assert_eq!(page["total"], 3);
    assert_eq!(page["total_pages"], 2);
    // created_at DESC：最新的"草稿剧"在前
    assert_eq!(page["items"][0]["title"], "草稿剧");
});

db_test!(list_dramas_stable_ordering_across_pages, |pool, _ids| {
    let (_, p1) = call(pool, "GET", "/api/v1/dramas?page=1&limit=2").await;
    let (_, p2) = call(pool, "GET", "/api/v1/dramas?page=2&limit=2").await;

    let mut seen: Vec<String> = Vec::new();
    for p in [&p1, &p2] {
        for item in p["page"]["items"].as_array().unwrap() {
            seen.push(item["id"].as_str().unwrap().to_string());
        }
    }
    assert_eq!(seen.len(), 3, "分页结果应覆盖全部记录且不重复");
    let mut unique = seen.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), 3, "分页之间不得出现重复记录");
});

db_test!(list_dramas_filters_by_category, |pool, ids| {
    let (status, json) = call(
        pool,
        "GET",
        &format!("/api/v1/dramas?category_id={}", ids.cat_romance),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let items = json["page"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert!(items
        .iter()
        .all(|i| i["category_id"] == ids.cat_romance.to_string()));
});

db_test!(list_dramas_filters_by_tag, |pool, _ids| {
    let (status, json) = call(pool, "GET", "/api/v1/dramas?tag=hot").await;
    assert_eq!(status, StatusCode::OK);
    let items = json["page"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "tag=hot 应匹配两部剧");
});

db_test!(list_dramas_filters_by_status, |pool, _ids| {
    let (_, json) = call(pool, "GET", "/api/v1/dramas?status=draft").await;
    let items = json["page"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["title"], "草稿剧");
});

db_test!(list_dramas_empty_result, |pool, _ids| {
    let (status, json) = call(pool, "GET", "/api/v1/dramas?tag=does-not-exist").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["page"]["total"], 0);
    assert!(json["page"]["items"].as_array().unwrap().is_empty());
});

db_test!(list_dramas_rejects_bad_pagination, |pool, _ids| {
    for uri in [
        "/api/v1/dramas?page=0",
        "/api/v1/dramas?limit=0",
        "/api/v1/dramas?limit=101",
        "/api/v1/dramas?page=-5",
    ] {
        let (status, json) = call(pool, "GET", uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri} 应返回 400");
        assert_eq!(json["error"]["code"], "bad_request");
    }
});

db_test!(list_dramas_rejects_bad_status, |pool, _ids| {
    let (status, json) = call(pool, "GET", "/api/v1/dramas?status=bogus").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json["error"]["code"], "bad_request");
});

db_test!(
    get_drama_detail_includes_tags_and_episode_count,
    |pool, ids| {
        let (status, json) = call(pool, "GET", &format!("/api/v1/dramas/{}", ids.d1)).await;
        assert_eq!(status, StatusCode::OK);
        let item = &json["item"];
        assert_eq!(item["title"], "动作之王");
        assert_eq!(item["status"], "published");
        assert_eq!(item["episode_count"], 3);
        assert_eq!(item["category"]["slug"], "action");
        assert_eq!(item["tags"].as_array().unwrap().len(), 1);
        assert_eq!(item["tags"][0]["slug"], "hot");
    }
);

db_test!(get_drama_not_found, |pool, _ids| {
    let missing = Uuid::new_v4();
    let (status, json) = call(pool, "GET", &format!("/api/v1/dramas/{missing}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(json["error"]["code"], "not_found");
});

db_test!(get_drama_invalid_uuid_is_bad_request, |pool, _ids| {
    let (status, json) = call(pool, "GET", "/api/v1/dramas/not-a-uuid").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json["error"]["code"], "bad_request");
});

db_test!(list_episodes_ordered_by_number, |pool, ids| {
    let (status, json) = call(pool, "GET", &format!("/api/v1/dramas/{}/episodes", ids.d1)).await;
    assert_eq!(status, StatusCode::OK);
    let items = json["items"].as_array().unwrap();
    assert_eq!(items.len(), 3);
    let numbers: Vec<i64> = items
        .iter()
        .map(|i| i["episode_number"].as_i64().unwrap())
        .collect();
    assert_eq!(numbers, vec![1, 2, 3]);
    assert_eq!(items[0]["media_status"], "ready");
});

db_test!(list_episodes_for_missing_drama_404, |pool, _ids| {
    let missing = Uuid::new_v4();
    let (status, json) = call(pool, "GET", &format!("/api/v1/dramas/{missing}/episodes")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(json["error"]["code"], "not_found");
});

db_test!(list_episodes_empty_for_new_drama, |pool, _ids| {
    let empty_id = Uuid::new_v4();
    sqlx::query("INSERT INTO drama (id, title, description) VALUES ($1,'空剧','无分集')")
        .bind(empty_id)
        .execute(pool)
        .await
        .expect("insert drama");

    let (status, json) = call(pool, "GET", &format!("/api/v1/dramas/{empty_id}/episodes")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(json["items"].as_array().unwrap().is_empty());
});

db_test!(episode_number_unique_per_drama, |pool, ids| {
    let dup =
        sqlx::query("INSERT INTO episode (drama_id, episode_number, title) VALUES ($1, 1, '重复')")
            .bind(ids.d1)
            .execute(pool)
            .await;

    assert!(dup.is_err(), "同一短剧下分集编号必须唯一");

    // 不同短剧可以使用相同编号。
    let other_drama = Uuid::new_v4();
    sqlx::query("INSERT INTO drama (id, title, description) VALUES ($1,'另一部剧','x')")
        .bind(other_drama)
        .execute(pool)
        .await
        .expect("insert other drama");

    let ok = sqlx::query(
        "INSERT INTO episode (drama_id, episode_number, title) VALUES ($1, 1, '第一集')",
    )
    .bind(other_drama)
    .execute(pool)
    .await;
    assert!(ok.is_ok(), "不同短剧可使用相同分集编号");
});

db_test!(episode_number_must_be_positive, |pool, ids| {
    let bad =
        sqlx::query("INSERT INTO episode (drama_id, episode_number, title) VALUES ($1, 0, '非法')")
            .bind(ids.d1)
            .execute(pool)
            .await;
    assert!(bad.is_err(), "分集编号必须大于 0");
});

db_test!(drama_status_check_constraint, |pool, _ids| {
    let bad = sqlx::query(
        "INSERT INTO drama (title, description, status) VALUES ('非法状态','x','invalid_status')",
    )
    .execute(pool)
    .await;
    assert!(bad.is_err(), "status 只允许 draft/published/archived");
});

db_test!(deleting_drama_cascades_episodes_and_tags, |pool, ids| {
    sqlx::query("DELETE FROM drama WHERE id = $1")
        .bind(ids.d1)
        .execute(pool)
        .await
        .expect("delete drama");

    let episodes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM episode WHERE drama_id = $1")
        .bind(ids.d1)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(episodes, 0, "分集应级联删除");

    let links: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM drama_tag WHERE drama_id = $1")
        .bind(ids.d1)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(links, 0, "标签关联应级联删除");
});

db_test!(healthz_reports_database_ok, |pool, _ids| {
    let (status, json) = call(pool, "GET", "/healthz").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["status"], "ok");
    assert_eq!(json["api"]["status"], "ok");
    assert_eq!(json["database"]["status"], "ok");
    assert!(json["database"]["latency_ms"].is_number());
    assert_eq!(json["build"]["version"], env!("CARGO_PKG_VERSION"));
});
