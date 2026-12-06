//! 分页类型与校验规则。

use serde::{Deserialize, Serialize};

/// 默认每页条数。
pub const DEFAULT_LIMIT: i64 = 20;
/// 每页条数上限。上限存在是为了避免单个请求拖垮数据库。
pub const MAX_LIMIT: i64 = 100;
/// 允许的最大页码，防止 OFFSET 过大造成昂贵扫描。
pub const MAX_PAGE: i64 = 10_000;

/// 分页查询参数（HTTP 层解析后转换为本类型）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageQuery {
    /// 页码，从 1 开始。
    pub page: i64,
    /// 每页条数。
    pub limit: i64,
}

impl Default for PageQuery {
    fn default() -> Self {
        Self {
            page: 1,
            limit: DEFAULT_LIMIT,
        }
    }
}

impl PageQuery {
    /// 创建并校验分页参数。
    pub fn new(page: Option<i64>, limit: Option<i64>) -> Result<Self, PaginationError> {
        let page = page.unwrap_or(1);
        let limit = limit.unwrap_or(DEFAULT_LIMIT);

        if page < 1 {
            return Err(PaginationError::InvalidPage(page));
        }
        if page > MAX_PAGE {
            return Err(PaginationError::PageTooLarge(page));
        }
        if limit < 1 {
            return Err(PaginationError::InvalidLimit(limit));
        }
        if limit > MAX_LIMIT {
            return Err(PaginationError::LimitTooLarge(limit));
        }

        Ok(Self { page, limit })
    }

    /// SQL OFFSET。
    ///
    /// 由于 `page <= MAX_PAGE` 且 `limit <= MAX_LIMIT`，乘积不会溢出 i64。
    pub fn offset(&self) -> i64 {
        (self.page - 1) * self.limit
    }
}

/// 分页参数校验错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PaginationError {
    #[error("page must be >= 1, got {0}")]
    InvalidPage(i64),
    #[error("page must be <= {MAX_PAGE}, got {0}")]
    PageTooLarge(i64),
    #[error("limit must be >= 1, got {0}")]
    InvalidLimit(i64),
    #[error("limit must be <= {MAX_LIMIT}, got {0}")]
    LimitTooLarge(i64),
}

/// 统一分页响应外壳。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub page: i64,
    pub limit: i64,
    pub total: i64,
    pub total_pages: i64,
}

impl<T> Page<T> {
    /// 由条目与总数构造分页结果。
    ///
    /// `total_pages` 在 `limit > 0` 时使用向上取整；调用方保证 `limit >= 1`。
    pub fn new(items: Vec<T>, query: PageQuery, total: i64) -> Self {
        let total_pages = if query.limit > 0 {
            (total + query.limit - 1) / query.limit
        } else {
            0
        };
        Self {
            items,
            page: query.page,
            limit: query.limit,
            total,
            total_pages,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_applied() {
        let q = PageQuery::new(None, None).expect("defaults must be valid");
        assert_eq!(q.page, 1);
        assert_eq!(q.limit, DEFAULT_LIMIT);
        assert_eq!(q.offset(), 0);
    }

    #[test]
    fn offset_is_computed_correctly() {
        let q = PageQuery::new(Some(3), Some(20)).unwrap();
        assert_eq!(q.offset(), 40);
    }

    #[test]
    fn rejects_invalid_values() {
        assert_eq!(
            PageQuery::new(Some(0), None),
            Err(PaginationError::InvalidPage(0))
        );
        assert_eq!(
            PageQuery::new(None, Some(0)),
            Err(PaginationError::InvalidLimit(0))
        );
        assert_eq!(
            PageQuery::new(None, Some(MAX_LIMIT + 1)),
            Err(PaginationError::LimitTooLarge(MAX_LIMIT + 1))
        );
        assert_eq!(
            PageQuery::new(Some(MAX_PAGE + 1), None),
            Err(PaginationError::PageTooLarge(MAX_PAGE + 1))
        );
    }

    #[test]
    fn total_pages_rounds_up() {
        let q = PageQuery::new(Some(1), Some(20)).unwrap();
        let page = Page::new(vec![1, 2], q, 41);
        assert_eq!(page.total_pages, 3);
    }

    #[test]
    fn empty_page_reports_zero_total_pages() {
        let q = PageQuery::new(None, None).unwrap();
        let page: Page<i32> = Page::new(Vec::new(), q, 0);
        assert_eq!(page.total_pages, 0);
        assert!(page.items.is_empty());
    }
}
