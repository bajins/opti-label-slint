//! 分页查询模型：分页请求、排序、筛选值读取与分页结果计算。
//!
//! 核心逻辑：`PageQuery` 承载 0 起始页码、页大小、单列排序与字符串筛选；
//! `PageResult` 依据总数与页大小计算总页数（至少 1 页），并在页大小为 0 时归一为
//! [`DEFAULT_PAGE_SIZE`]，与仓储分页 SQL 的默认页大小保持一致。

use std::collections::BTreeMap;

use crate::javacompat::str::{java_is_blank, java_trim};

/// 默认每页条数。
pub const DEFAULT_PAGE_SIZE: u32 = 20;
/// 可选每页条数。
pub const PAGE_SIZE_OPTIONS: [u32; 4] = [10, 20, 50, 100];

/// 单列排序描述。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SortSpec {
    /// 排序键（由各仓储白名单解释）。
    pub key: String,
    /// `true` 升序，`false` 降序。
    pub ascending: bool,
}

/// 通用分页查询参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageQuery {
    /// 从 0 开始的页索引。
    pub page_index: u32,
    /// 每页条数；0 由仓储与结果模型归一为默认值 20。
    pub page_size: u32,
    /// 排序规则；`None` 使用仓储默认排序。
    pub sort: Option<SortSpec>,
    /// 动态筛选键值。
    pub filters: BTreeMap<String, String>,
}

impl Default for PageQuery {
    /// 默认查询：第 0 页、每页 20 条、无排序、无筛选。
    fn default() -> Self {
        Self {
            page_index: 0,
            page_size: DEFAULT_PAGE_SIZE,
            sort: None,
            filters: BTreeMap::new(),
        }
    }
}

impl PageQuery {
    /// 构造分页查询。
    ///
    /// 形参 `page_index`：从 0 开始的页索引；
    /// 形参 `page_size`：每页条数；
    /// 形参 `sort`：排序规则；
    /// 形参 `filters`：筛选键值。
    pub fn new(
        page_index: u32,
        page_size: u32,
        sort: Option<SortSpec>,
        filters: BTreeMap<String, String>,
    ) -> Self {
        Self {
            page_index,
            page_size,
            sort,
            filters,
        }
    }

    /// 替换筛选条件，保留其余分页与排序字段。
    ///
    /// 形参 `filters`：新的筛选键值集合。
    pub fn with_filters(mut self, filters: BTreeMap<String, String>) -> Self {
        self.filters = filters;
        self
    }

    /// 读取筛选键的字符串值：经 Java 语义 trim 后非空白才返回。
    ///
    /// 形参 `key`：筛选键名。
    pub fn filter_string(&self, key: &str) -> Option<&str> {
        let trimmed = java_trim(self.filters.get(key)?);
        (!java_is_blank(trimmed)).then_some(trimmed)
    }
}

/// 将页大小归一为有效值：0 视为默认 20。
///
/// 形参 `page_size`：调用方请求的页大小。
pub(crate) fn effective_page_size(page_size: u32) -> u32 {
    if page_size == 0 {
        DEFAULT_PAGE_SIZE
    } else {
        page_size
    }
}

/// 通用分页结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageResult<T> {
    /// 当前页内容。
    pub content: Vec<T>,
    /// 满足条件的总记录数。
    pub total_elements: i64,
    /// 总页数，至少为 1。
    pub total_pages: u32,
    /// 当前页索引（0 起始）。
    pub page_index: u32,
    /// 每页条数（已按默认值归一）。
    pub page_size: u32,
}

impl<T> PageResult<T> {
    /// 构造空分页结果（总数为 0、总页数为 1）。
    ///
    /// 形参 `page_index`：当前页索引；
    /// 形参 `page_size`：每页条数，0 视为默认 20。
    pub fn empty(page_index: u32, page_size: u32) -> Self {
        Self {
            content: Vec::new(),
            total_elements: 0,
            total_pages: 1,
            page_index,
            page_size: effective_page_size(page_size),
        }
    }

    /// 按内容与总数计算分页结果。
    ///
    /// 形参 `content`：当前页内容；
    /// 形参 `total_elements`：满足条件的总记录数；
    /// 形参 `page_index`：当前页索引；
    /// 形参 `page_size`：每页条数，0 视为默认 20。
    pub fn from_content(
        content: Vec<T>,
        total_elements: i64,
        page_index: u32,
        page_size: u32,
    ) -> Self {
        let page_size = effective_page_size(page_size);
        let total_pages = if total_elements <= 0 {
            1
        } else {
            // 向上取整；saturating_add 避免极大总数下的整数溢出。
            let size = i64::from(page_size);
            let pages = total_elements.saturating_add(size - 1) / size;
            pages.clamp(1, i64::from(u32::MAX)) as u32
        };
        Self {
            content,
            total_elements,
            total_pages,
            page_index,
            page_size,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{DEFAULT_PAGE_SIZE, PAGE_SIZE_OPTIONS, PageQuery, PageResult, SortSpec};

    #[test]
    fn should_default_page_query_and_filter_string() {
        let query = PageQuery::default();
        assert_eq!(query.page_index, 0);
        assert_eq!(query.page_size, DEFAULT_PAGE_SIZE);
        assert_eq!(DEFAULT_PAGE_SIZE, 20);
        assert_eq!(PAGE_SIZE_OPTIONS, [10, 20, 50, 100]);
        assert!(query.sort.is_none());
        assert!(query.filters.is_empty());

        let query = PageQuery::new(
            2,
            50,
            Some(SortSpec {
                key: "code".to_owned(),
                ascending: true,
            }),
            BTreeMap::from([
                ("keyword".to_owned(), " kw ".to_owned()),
                ("blank".to_owned(), "   ".to_owned()),
                ("fullwidth".to_owned(), "\u{3000}".to_owned()),
            ]),
        );
        assert_eq!(query.filter_string("keyword"), Some("kw"));
        assert_eq!(query.filter_string("blank"), None);
        assert_eq!(query.filter_string("fullwidth"), None);
        assert_eq!(query.filter_string("missing"), None);

        let filters = BTreeMap::from([("keyword".to_owned(), "x".to_owned())]);
        let replaced = query.clone().with_filters(filters.clone());
        assert_eq!(replaced.filters, filters);
        assert_eq!(replaced.page_index, 2);
        assert_eq!(replaced.page_size, 50);
        assert_eq!(replaced.sort, query.sort);
    }

    #[test]
    fn should_compute_page_result_totals() {
        let empty: PageResult<i64> = PageResult::from_content(Vec::new(), 0, 0, 20);
        assert_eq!(empty.total_elements, 0);
        assert_eq!(empty.total_pages, 1);
        assert_eq!(empty.page_index, 0);
        assert_eq!(empty.page_size, 20);

        let result = PageResult::from_content(vec![1, 2], 41, 1, 20);
        assert_eq!(result.content, vec![1, 2]);
        assert_eq!(result.total_elements, 41);
        assert_eq!(result.total_pages, 3);
        assert_eq!(result.page_index, 1);
        assert_eq!(result.page_size, 20);

        let zero_size = PageResult::from_content(vec![1], 21, 0, 0);
        assert_eq!(zero_size.page_size, 20);
        assert_eq!(zero_size.total_pages, 2);

        let empty_page: PageResult<i64> = PageResult::empty(3, 50);
        assert!(empty_page.content.is_empty());
        assert_eq!(empty_page.total_elements, 0);
        assert_eq!(empty_page.total_pages, 1);
        assert_eq!(empty_page.page_index, 3);
        assert_eq!(empty_page.page_size, 50);
    }
}
