//! 供应商仓储：查询、分页、增删改与模板/物料关联计数。
//!
//! 核心逻辑：单表 `ocr_label_sup` 读写；分页支持 `keyword` 对编码/名称做
//! 忽略大小写的模糊匹配，子查询统计关联模板数；排序按白名单映射列名，
//! 非法键回退 `updated_at DESC, id DESC`。

use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};

use super::{DbError, classify_sqlite, in_placeholders, now_timestamp, order_by_clause};
use crate::model::label::{OcrLabelSup, OcrLabelSupListItem};
use crate::paging::{PageQuery, PageResult, effective_page_size};

/// 供应商表查询列清单。
const SUP_COLUMNS: &str =
    "id, code, name, enabled, remark, created_by, created_at, updated_by, updated_at";

/// 供应商分页排序白名单：排序键到列表达式。
const SUP_SORT_COLUMNS: &[(&str, &str)] = &[
    ("code", "code"),
    ("name", "name"),
    ("enabled", "enabled"),
    ("remark", "remark"),
    ("created_by", "created_by"),
    ("created_at", "created_at"),
    ("updated_by", "updated_by"),
    ("updated_at", "updated_at"),
];

/// 供应商表仓储，借用已解锁的数据库连接。
pub struct OcrLabelSupRepo<'a>(pub &'a Connection);

impl OcrLabelSupRepo<'_> {
    /// 按主键查询供应商；不存在时返回 `None`。
    ///
    /// 形参 `id`：供应商主键。
    pub fn find_by_id(&self, id: i64) -> Result<Option<OcrLabelSup>, DbError> {
        let sql = format!("SELECT {SUP_COLUMNS} FROM ocr_label_sup WHERE id = ?1");
        self.0
            .query_row(&sql, [id], read_sup)
            .optional()
            .map_err(classify_sqlite)
    }

    /// 按供应商编码查询；不存在时返回 `None`。
    ///
    /// 形参 `code`：供应商编码（精确匹配）。
    pub fn find_by_code(&self, code: &str) -> Result<Option<OcrLabelSup>, DbError> {
        let sql = format!("SELECT {SUP_COLUMNS} FROM ocr_label_sup WHERE code = ?1");
        self.0
            .query_row(&sql, [code], read_sup)
            .optional()
            .map_err(classify_sqlite)
    }

    /// 按编码集合批量查询供应商；空集合返回空列表。
    ///
    /// 形参 `codes`：供应商编码集合。
    pub fn find_by_code_in(&self, codes: &BTreeSet<String>) -> Result<Vec<OcrLabelSup>, DbError> {
        if codes.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = in_placeholders(codes.len());
        let sql = format!(
            "SELECT {SUP_COLUMNS} FROM ocr_label_sup WHERE code IN ({placeholders}) \
             ORDER BY code ASC, id ASC"
        );
        let mut stmt = self.0.prepare(&sql).map_err(classify_sqlite)?;
        let rows = stmt
            .query_map(params_from_iter(codes.iter()), read_sup)
            .map_err(classify_sqlite)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(classify_sqlite)
    }

    /// 查询全部供应商（含禁用），按编码升序。
    pub fn find_all(&self) -> Result<Vec<OcrLabelSup>, DbError> {
        let sql = format!("SELECT {SUP_COLUMNS} FROM ocr_label_sup ORDER BY code ASC, id ASC");
        let mut stmt = self.0.prepare(&sql).map_err(classify_sqlite)?;
        let rows = stmt.query_map([], read_sup).map_err(classify_sqlite)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(classify_sqlite)
    }

    /// 查询启用的供应商，按编码升序。
    pub fn find_enabled_ordered_by_code(&self) -> Result<Vec<OcrLabelSup>, DbError> {
        let sql =
            format!("SELECT {SUP_COLUMNS} FROM ocr_label_sup WHERE enabled = 1 ORDER BY code ASC");
        let mut stmt = self.0.prepare(&sql).map_err(classify_sqlite)?;
        let rows = stmt.query_map([], read_sup).map_err(classify_sqlite)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(classify_sqlite)
    }

    /// 分页查询供应商并统计关联模板数。
    ///
    /// 支持 `keyword` 筛选（忽略大小写匹配编码/名称）；排序键经白名单校验。
    ///
    /// 形参 `query`：分页、排序与筛选参数。
    pub fn page(&self, query: &PageQuery) -> Result<PageResult<OcrLabelSupListItem>, DbError> {
        let page_size = effective_page_size(query.page_size);
        let offset = i64::from(query.page_index) * i64::from(page_size);
        let pattern = query
            .filter_string("keyword")
            .map(|keyword| format!("%{}%", keyword.to_ascii_lowercase()));
        let order = order_by_clause(query.sort.as_ref(), SUP_SORT_COLUMNS, "updated_at", "id");

        let (total, content) = if let Some(pattern) = pattern.as_deref() {
            let total: i64 = self
                .0
                .query_row(
                    "SELECT COUNT(*) FROM ocr_label_sup \
                     WHERE LOWER(code) LIKE ?1 OR LOWER(name) LIKE ?1",
                    [pattern],
                    |row| row.get(0),
                )
                .map_err(classify_sqlite)?;
            let sql = format!(
                "SELECT id, code, name, enabled, remark, created_by, created_at, updated_by, \
                 updated_at, \
                 (SELECT COUNT(*) FROM ocr_label_tpl_sup link \
                  WHERE link.sup_id = ocr_label_sup.id) AS template_count \
                 FROM ocr_label_sup \
                 WHERE LOWER(code) LIKE ?1 OR LOWER(name) LIKE ?1 \
                 ORDER BY {order} LIMIT ?2 OFFSET ?3"
            );
            let mut stmt = self.0.prepare(&sql).map_err(classify_sqlite)?;
            let rows = stmt
                .query_map(
                    params![pattern, i64::from(page_size), offset],
                    read_sup_list_item,
                )
                .map_err(classify_sqlite)?;
            let content = rows
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(classify_sqlite)?;
            (total, content)
        } else {
            let total: i64 = self
                .0
                .query_row("SELECT COUNT(*) FROM ocr_label_sup", [], |row| row.get(0))
                .map_err(classify_sqlite)?;
            let sql = format!(
                "SELECT id, code, name, enabled, remark, created_by, created_at, updated_by, \
                 updated_at, \
                 (SELECT COUNT(*) FROM ocr_label_tpl_sup link \
                  WHERE link.sup_id = ocr_label_sup.id) AS template_count \
                 FROM ocr_label_sup \
                 ORDER BY {order} LIMIT ?1 OFFSET ?2"
            );
            let mut stmt = self.0.prepare(&sql).map_err(classify_sqlite)?;
            let rows = stmt
                .query_map(params![i64::from(page_size), offset], read_sup_list_item)
                .map_err(classify_sqlite)?;
            let content = rows
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(classify_sqlite)?;
            (total, content)
        };

        Ok(PageResult::from_content(
            content,
            total,
            query.page_index,
            page_size,
        ))
    }

    /// 新增供应商并返回自增主键；审计人使用 `actor`。
    ///
    /// 形参 `sup`：待保存的供应商实体；
    /// 形参 `actor`：当前操作人。
    pub fn insert(&self, sup: &OcrLabelSup, actor: &str) -> Result<i64, DbError> {
        let now = now_timestamp();
        self.0
            .execute(
                "INSERT INTO ocr_label_sup \
                 (code, name, enabled, remark, created_by, created_at, updated_by, updated_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?5, ?6)",
                params![sup.code, sup.name, sup.enabled, sup.remark, actor, now],
            )
            .map_err(classify_sqlite)?;
        Ok(self.0.last_insert_rowid())
    }

    /// 更新供应商业务列与更新审计列；创建审计列保持不变。
    ///
    /// 形参 `sup`：含主键的待更新供应商实体；
    /// 形参 `actor`：当前操作人。
    pub fn update(&self, sup: &OcrLabelSup, actor: &str) -> Result<(), DbError> {
        let now = now_timestamp();
        self.0
            .execute(
                "UPDATE ocr_label_sup SET code = ?1, name = ?2, enabled = ?3, remark = ?4, \
                 updated_by = ?5, updated_at = ?6 WHERE id = ?7",
                params![
                    sup.code,
                    sup.name,
                    sup.enabled,
                    sup.remark,
                    actor,
                    now,
                    sup.id
                ],
            )
            .map_err(classify_sqlite)?;
        Ok(())
    }

    /// 按主键批量删除供应商；空集合返回 0。
    ///
    /// 形参 `ids`：待删除的供应商主键列表。
    pub fn delete_by_ids(&self, ids: &[i64]) -> Result<usize, DbError> {
        if ids.is_empty() {
            return Ok(0);
        }
        let placeholders = in_placeholders(ids.len());
        let sql = format!("DELETE FROM ocr_label_sup WHERE id IN ({placeholders})");
        self.0
            .execute(&sql, params_from_iter(ids.iter()))
            .map_err(classify_sqlite)
    }

    /// 统计给定供应商被标签模板关联的条数；空集合返回 0。
    ///
    /// 形参 `sup_ids`：供应商标识集合。
    pub fn count_template_links(&self, sup_ids: &[i64]) -> Result<i64, DbError> {
        if sup_ids.is_empty() {
            return Ok(0);
        }
        let placeholders = in_placeholders(sup_ids.len());
        let sql =
            format!("SELECT COUNT(*) FROM ocr_label_tpl_sup WHERE sup_id IN ({placeholders})");
        self.0
            .query_row(&sql, params_from_iter(sup_ids.iter()), |row| row.get(0))
            .map_err(classify_sqlite)
    }

    /// 统计给定供应商被供应商物料引用的条数；空集合返回 0。
    ///
    /// 形参 `sup_ids`：供应商标识集合。
    pub fn count_material_links(&self, sup_ids: &[i64]) -> Result<i64, DbError> {
        if sup_ids.is_empty() {
            return Ok(0);
        }
        let placeholders = in_placeholders(sup_ids.len());
        let sql =
            format!("SELECT COUNT(*) FROM ocr_label_sup_mtrl WHERE sup_id IN ({placeholders})");
        self.0
            .query_row(&sql, params_from_iter(sup_ids.iter()), |row| row.get(0))
            .map_err(classify_sqlite)
    }
}

/// 将查询行（从 `start` 列开始）映射为供应商实体。
///
/// 形参 `row`：rusqlite 查询结果行；
/// 形参 `start`：供应商首列在结果行中的下标。
fn read_sup_from(row: &Row<'_>, start: usize) -> rusqlite::Result<OcrLabelSup> {
    Ok(OcrLabelSup {
        id: row.get(start)?,
        code: row.get(start + 1)?,
        name: row.get(start + 2)?,
        enabled: row.get::<_, i64>(start + 3)? != 0,
        remark: row.get(start + 4)?,
        created_by: row.get(start + 5)?,
        created_at: row.get(start + 6)?,
        updated_by: row.get(start + 7)?,
        updated_at: row.get(start + 8)?,
    })
}

/// 将查询行映射为供应商实体。
///
/// 形参 `row`：rusqlite 查询结果行。
fn read_sup(row: &Row<'_>) -> rusqlite::Result<OcrLabelSup> {
    read_sup_from(row, 0)
}

/// 将查询行映射为供应商分页列表项。
///
/// 形参 `row`：rusqlite 查询结果行；前 9 列为供应商字段，第 10 列为关联模板数。
fn read_sup_list_item(row: &Row<'_>) -> rusqlite::Result<OcrLabelSupListItem> {
    Ok(OcrLabelSupListItem {
        sup: read_sup_from(row, 0)?,
        template_count: row.get(9)?,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use rusqlite::{Connection, params};

    use crate::db::DbError;
    use crate::db::test_support::{cleanup, setup_connection};
    use crate::model::label::OcrLabelSup;
    use crate::paging::{PageQuery, PageResult, SortSpec};

    use super::{OcrLabelSupListItem, OcrLabelSupRepo};

    /// 测试固定审计时间。
    const NOW: &str = "2026-01-01 00:00:00";

    /// 直接插入一条供应商测试数据，显式控制更新时间与备注。
    ///
    /// 形参 `conn`：测试连接；
    /// 形参 `code`：供应商编码；
    /// 形参 `name`：供应商名称；
    /// 形参 `enabled`：是否启用；
    /// 形参 `remark`：备注；
    /// 形参 `updated_at`：更新时间。
    fn insert_sup(
        conn: &Connection,
        code: &str,
        name: &str,
        enabled: bool,
        remark: Option<&str>,
        updated_at: &str,
    ) -> i64 {
        conn.execute(
            "INSERT INTO ocr_label_sup \
             (code, name, enabled, remark, created_by, created_at, updated_by, updated_at) \
             VALUES (?1, ?2, ?3, ?4, 'alice', ?5, 'alice', ?6)",
            params![code, name, enabled, remark, NOW, updated_at],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    /// 插入一条标签模板并返回主键。
    ///
    /// 形参 `conn`：测试连接；
    /// 形参 `code`：模板编码。
    fn insert_template(conn: &Connection, code: &str) -> i64 {
        conn.execute(
            "INSERT INTO ocr_label_tpl \
             (code, name, priority, enabled, created_by, created_at, updated_by, updated_at) \
             VALUES (?1, ?1, 0, 1, 'alice', ?2, 'alice', ?2)",
            params![code, NOW],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    /// 写入一条模板-供应商关联。
    ///
    /// 形参 `conn`：测试连接；
    /// 形参 `template_id`：模板主键；
    /// 形参 `sup_id`：供应商主键。
    fn link_template(conn: &Connection, template_id: i64, sup_id: i64) {
        conn.execute(
            "INSERT INTO ocr_label_tpl_sup \
             (template_id, sup_id, created_by, created_at, updated_by, updated_at) \
             VALUES (?1, ?2, 'alice', ?3, 'alice', ?3)",
            params![template_id, sup_id, NOW],
        )
        .unwrap();
    }

    /// 写入一条供应商物料记录。
    ///
    /// 形参 `conn`：测试连接；
    /// 形参 `sup_id`：供应商主键；
    /// 形参 `sup_mtrl_code`：供应商物料编码。
    fn insert_material(conn: &Connection, sup_id: i64, sup_mtrl_code: &str) {
        conn.execute(
            "INSERT INTO ocr_label_sup_mtrl \
             (sup_id, sup_mtrl_code, mtrl_code, created_by, created_at, updated_by, updated_at) \
             VALUES (?1, ?2, 'M-1', 'alice', ?3, 'alice', ?3)",
            params![sup_id, sup_mtrl_code, NOW],
        )
        .unwrap();
    }

    /// 提取分页结果中的供应商编码列表。
    ///
    /// 形参 `page`：供应商分页结果。
    fn codes(page: &PageResult<OcrLabelSupListItem>) -> Vec<String> {
        page.content
            .iter()
            .map(|item| item.sup.code.clone())
            .collect()
    }

    /// 按主键查找分页结果中的某一项。
    ///
    /// 形参 `page`：供应商分页结果；
    /// 形参 `id`：供应商主键。
    fn find_item(page: &PageResult<OcrLabelSupListItem>, id: i64) -> Option<&OcrLabelSupListItem> {
        page.content.iter().find(|item| item.sup.id == id)
    }

    #[test]
    fn should_page_suppliers_with_keyword_default_order_and_template_count() {
        let (dir, conn) = setup_connection();
        let repo = OcrLabelSupRepo(&conn);

        let sup1 = insert_sup(
            &conn,
            "SUP-B",
            "Beta",
            true,
            Some("b"),
            "2026-01-01 10:00:00",
        );
        let sup2 = insert_sup(
            &conn,
            "sup-a",
            "Alpha",
            false,
            Some("a"),
            "2026-01-02 10:00:00",
        );
        let sup3 = insert_sup(
            &conn,
            "SUP-C",
            "alpha two",
            true,
            None,
            "2026-01-02 10:00:00",
        );
        let sup4 = insert_sup(
            &conn,
            "X-1",
            "Other",
            true,
            Some("c"),
            "2026-01-01 12:00:00",
        );

        let t1 = insert_template(&conn, "T-1");
        let t2 = insert_template(&conn, "T-2");
        let t3 = insert_template(&conn, "T-3");
        link_template(&conn, t1, sup1);
        link_template(&conn, t2, sup1);
        link_template(&conn, t3, sup2);

        // 默认排序：updated_at DESC，同时间按 id DESC。
        let page = repo.page(&PageQuery::default()).unwrap();
        assert_eq!(codes(&page), ["SUP-C", "sup-a", "X-1", "SUP-B"]);
        assert_eq!(page.total_elements, 4);
        assert_eq!(page.total_pages, 1);
        assert_eq!(page.page_size, 20);
        assert_eq!(find_item(&page, sup1).unwrap().template_count, 2);
        assert_eq!(find_item(&page, sup2).unwrap().template_count, 1);
        assert_eq!(find_item(&page, sup3).unwrap().template_count, 0);
        assert_eq!(find_item(&page, sup4).unwrap().template_count, 0);
        let first = &page.content[0].sup;
        assert_eq!(first.name, "alpha two");
        assert!(first.enabled);
        assert_eq!(first.created_by, "alice");
        assert_eq!(first.updated_at, "2026-01-02 10:00:00");

        // 关键字忽略大小写匹配编码/名称，且进入绑定前做 java_trim。
        for (keyword, expected) in [
            ("ALPHA", vec!["SUP-C", "sup-a"]),
            (" sup-b ", vec!["SUP-B"]),
            ("beta", vec!["SUP-B"]),
        ] {
            let query = PageQuery::default()
                .with_filters(BTreeMap::from([("keyword".to_owned(), keyword.to_owned())]));
            assert_eq!(
                codes(&repo.page(&query).unwrap()),
                expected,
                "关键字 {keyword}"
            );
        }
        let no_match = repo
            .page(
                &PageQuery::default()
                    .with_filters(BTreeMap::from([("keyword".to_owned(), "zzz".to_owned())])),
            )
            .unwrap();
        assert!(no_match.content.is_empty());
        assert_eq!(no_match.total_elements, 0);
        assert_eq!(no_match.total_pages, 1);

        // 排序：remark ASC（NULL 最前）、code ASC、非法键回退默认。
        let remark_page = repo
            .page(&PageQuery::new(
                0,
                20,
                Some(SortSpec {
                    key: "remark".to_owned(),
                    ascending: true,
                }),
                BTreeMap::new(),
            ))
            .unwrap();
        assert_eq!(codes(&remark_page), ["SUP-C", "sup-a", "SUP-B", "X-1"]);

        let code_page = repo
            .page(&PageQuery::new(
                0,
                20,
                Some(SortSpec {
                    key: "code".to_owned(),
                    ascending: true,
                }),
                BTreeMap::new(),
            ))
            .unwrap();
        assert_eq!(codes(&code_page), ["SUP-B", "SUP-C", "X-1", "sup-a"]);

        let fallback_page = repo
            .page(&PageQuery::new(
                0,
                20,
                Some(SortSpec {
                    key: "bogus".to_owned(),
                    ascending: true,
                }),
                BTreeMap::new(),
            ))
            .unwrap();
        assert_eq!(codes(&fallback_page), ["SUP-C", "sup-a", "X-1", "SUP-B"]);

        // 第二页与 page_size 归一。
        let second_page = repo
            .page(&PageQuery::new(1, 2, None, BTreeMap::new()))
            .unwrap();
        assert_eq!(codes(&second_page), ["X-1", "SUP-B"]);
        assert_eq!(second_page.page_index, 1);
        assert_eq!(second_page.page_size, 2);
        assert_eq!(second_page.total_elements, 4);
        assert_eq!(second_page.total_pages, 2);

        let zero_size = repo
            .page(&PageQuery::new(0, 0, None, BTreeMap::new()))
            .unwrap();
        assert_eq!(zero_size.page_size, 20);
        assert_eq!(zero_size.content.len(), 4);

        drop(conn);
        cleanup(&dir);
    }

    #[test]
    fn should_save_update_and_delete_supplier_with_actor_audit() {
        let (dir, conn) = setup_connection();
        let repo = OcrLabelSupRepo(&conn);

        let sup = OcrLabelSup {
            id: 0,
            code: "SUP-1".to_owned(),
            name: "供应商一".to_owned(),
            enabled: true,
            remark: Some("备注".to_owned()),
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        };
        let id = repo.insert(&sup, "alice").unwrap();
        assert!(id > 0);

        let stored = repo.find_by_id(id).unwrap().unwrap();
        assert_eq!(stored.code, "SUP-1");
        assert_eq!(stored.name, "供应商一");
        assert!(stored.enabled);
        assert_eq!(stored.remark.as_deref(), Some("备注"));
        assert_eq!(stored.created_by, "alice");
        assert_eq!(stored.updated_by, "alice");
        assert!(!stored.created_at.is_empty());
        assert_eq!(stored.created_at, stored.updated_at);
        assert_eq!(repo.find_by_code("SUP-1").unwrap().unwrap(), stored);
        assert!(repo.find_by_code("missing").unwrap().is_none());
        assert!(repo.find_by_id(i64::MAX).unwrap().is_none());

        let mut changed = stored.clone();
        changed.name = "供应商二".to_owned();
        changed.enabled = false;
        changed.remark = None;
        repo.update(&changed, "bob").unwrap();
        let updated = repo.find_by_id(id).unwrap().unwrap();
        assert_eq!(updated.name, "供应商二");
        assert!(!updated.enabled);
        assert!(updated.remark.is_none());
        assert_eq!(updated.created_by, "alice");
        assert_eq!(updated.created_at, stored.created_at);
        assert_eq!(updated.updated_by, "bob");
        assert!(!updated.updated_at.is_empty());

        // 重复编码返回唯一约束错误。
        let duplicate = OcrLabelSup {
            id: 0,
            code: "SUP-1".to_owned(),
            name: "重复".to_owned(),
            enabled: true,
            remark: None,
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        };
        match repo.insert(&duplicate, "alice").unwrap_err() {
            DbError::Sqlite(message) => {
                assert!(
                    message.to_ascii_lowercase().contains("unique"),
                    "期望唯一约束错误：{message}"
                );
            }
            other => panic!("期望 Sqlite 唯一约束错误，实际：{other:?}"),
        }

        let sup0 = insert_sup(
            &conn,
            "SUP-0",
            "供应商零",
            true,
            None,
            "2026-01-03 00:00:00",
        );
        let sup2 = insert_sup(
            &conn,
            "SUP-2",
            "供应商二",
            false,
            None,
            "2026-01-04 00:00:00",
        );

        assert!(repo.find_by_code_in(&BTreeSet::new()).unwrap().is_empty());
        let mut in_codes: Vec<String> = repo
            .find_by_code_in(&BTreeSet::from(["SUP-0".to_owned(), "SUP-1".to_owned()]))
            .unwrap()
            .into_iter()
            .map(|item| item.code)
            .collect();
        in_codes.sort();
        assert_eq!(in_codes, ["SUP-0", "SUP-1"]);
        assert!(in_codes.iter().all(|code| code != "SUP-2"));

        let all = repo.find_all().unwrap();
        assert!(all.iter().any(|item| item.id == sup2));
        assert!(all.iter().any(|item| item.id == sup0));
        let enabled: Vec<String> = repo
            .find_enabled_ordered_by_code()
            .unwrap()
            .into_iter()
            .map(|item| item.code)
            .collect();
        assert_eq!(enabled, ["SUP-0"]);

        assert_eq!(repo.delete_by_ids(&[]).unwrap(), 0);
        assert_eq!(repo.delete_by_ids(&[id]).unwrap(), 1);
        assert!(repo.find_by_id(id).unwrap().is_none());
        assert_eq!(repo.delete_by_ids(&[id]).unwrap(), 0);

        drop(conn);
        cleanup(&dir);
    }

    #[test]
    fn should_count_template_and_material_links() {
        let (dir, conn) = setup_connection();
        let repo = OcrLabelSupRepo(&conn);

        assert_eq!(repo.count_template_links(&[]).unwrap(), 0);
        assert_eq!(repo.count_material_links(&[]).unwrap(), 0);

        let sup1 = insert_sup(&conn, "SUP-1", "供应商一", true, None, NOW);
        let sup2 = insert_sup(&conn, "SUP-2", "供应商二", true, None, NOW);
        let t1 = insert_template(&conn, "T-1");
        let t2 = insert_template(&conn, "T-2");
        link_template(&conn, t1, sup1);
        link_template(&conn, t2, sup1);
        link_template(&conn, t1, sup2);
        insert_material(&conn, sup1, "A-1");
        insert_material(&conn, sup1, "A-2");
        insert_material(&conn, sup2, "B-1");

        assert_eq!(repo.count_template_links(&[sup1]).unwrap(), 2);
        assert_eq!(repo.count_template_links(&[sup2]).unwrap(), 1);
        assert_eq!(repo.count_template_links(&[sup1, sup2]).unwrap(), 3);
        assert_eq!(repo.count_template_links(&[i64::MAX]).unwrap(), 0);
        assert_eq!(repo.count_material_links(&[sup1]).unwrap(), 2);
        assert_eq!(repo.count_material_links(&[sup2]).unwrap(), 1);
        assert_eq!(repo.count_material_links(&[sup1, sup2]).unwrap(), 3);
        assert_eq!(repo.count_material_links(&[i64::MAX]).unwrap(), 0);

        drop(conn);
        cleanup(&dir);
    }
}
