//! 供应商物料仓储：关联供应商的查询、分页、增删改。
//!
//! 核心逻辑：所有查询统一 `ocr_label_sup_mtrl m LEFT JOIN ocr_label_sup s`，
//! 选择、筛选、排序列全部限定别名；分页支持 `keyword` 并返回 JOIN 后的
//! 供应商编码/名称；排序按白名单映射限定列，非法键回退 `m.updated_at DESC, m.id DESC`。

use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};

use super::{DbError, classify_sqlite, in_placeholders, now_timestamp, order_by_clause};
use crate::model::label::OcrLabelSupMtrl;
use crate::paging::{PageQuery, PageResult, effective_page_size};

/// 供应商物料查询选择列（全部限定别名）。
const MTRL_SELECT: &str = "SELECT m.id, m.sup_id, s.code, s.name, m.sup_mtrl_code, \
                           m.mtrl_code, m.remark, m.created_by, m.created_at, \
                           m.updated_by, m.updated_at";

/// 供应商物料查询统一 FROM/JOIN 子句。
const MTRL_FROM: &str = "FROM ocr_label_sup_mtrl m LEFT JOIN ocr_label_sup s ON s.id = m.sup_id";

/// 供应商物料分页排序白名单：排序键到限定列表达式。
///
/// 同时接受仓储限定键（`s.code`/`m.remark` 等）、服务层关联键（`sup.code`/`sup.name`）
/// 与界面未限定键（`sup_mtrl_code`/`remark` 等），SQL 中始终落到限定别名列。
const MTRL_SORT_COLUMNS: &[(&str, &str)] = &[
    ("s.code", "s.code"),
    ("s.name", "s.name"),
    ("sup.code", "s.code"),
    ("sup.name", "s.name"),
    ("m.sup_mtrl_code", "m.sup_mtrl_code"),
    ("m.mtrl_code", "m.mtrl_code"),
    ("m.remark", "m.remark"),
    ("m.created_by", "m.created_by"),
    ("m.created_at", "m.created_at"),
    ("m.updated_by", "m.updated_by"),
    ("m.updated_at", "m.updated_at"),
    ("sup_mtrl_code", "m.sup_mtrl_code"),
    ("mtrl_code", "m.mtrl_code"),
    ("remark", "m.remark"),
    ("created_by", "m.created_by"),
    ("created_at", "m.created_at"),
    ("updated_by", "m.updated_by"),
    ("updated_at", "m.updated_at"),
];

/// 供应商物料表仓储，借用已解锁的数据库连接。
pub struct OcrLabelSupMtrlRepo<'a>(pub &'a Connection);

impl OcrLabelSupMtrlRepo<'_> {
    /// 按主键查询供应商物料，JOIN 填充 `sup_code/sup_name`；不存在时返回 `None`。
    ///
    /// 形参 `id`：供应商物料主键。
    pub fn find_by_id(&self, id: i64) -> Result<Option<OcrLabelSupMtrl>, DbError> {
        let sql = format!("{MTRL_SELECT} {MTRL_FROM} WHERE m.id = ?1");
        self.0
            .query_row(&sql, [id], read_mtrl)
            .optional()
            .map_err(classify_sqlite)
    }

    /// 按供应商主键与供应商物料编码查询，JOIN 填充 `sup_code/sup_name`。
    ///
    /// 形参 `sup_id`：供应商主键；
    /// 形参 `sup_mtrl_code`：供应商物料编码。
    pub fn find_by_sup_and_code(
        &self,
        sup_id: i64,
        sup_mtrl_code: &str,
    ) -> Result<Option<OcrLabelSupMtrl>, DbError> {
        let sql = format!("{MTRL_SELECT} {MTRL_FROM} WHERE m.sup_id = ?1 AND m.sup_mtrl_code = ?2");
        self.0
            .query_row(&sql, params![sup_id, sup_mtrl_code], read_mtrl)
            .optional()
            .map_err(classify_sqlite)
    }

    /// 按供应商编码集合与供应商物料编码批量查询，JOIN 填充 `sup_code/sup_name`。
    ///
    /// 形参 `sup_codes`：供应商编码集合，空集合返回空列表；
    /// 形参 `sup_mtrl_code`：供应商物料编码。
    pub fn find_by_sup_codes_and_sup_mtrl_code(
        &self,
        sup_codes: &BTreeSet<String>,
        sup_mtrl_code: &str,
    ) -> Result<Vec<OcrLabelSupMtrl>, DbError> {
        if sup_codes.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = in_placeholders(sup_codes.len());
        let sql = format!(
            "{MTRL_SELECT} {MTRL_FROM} WHERE s.code IN ({placeholders}) \
             AND m.sup_mtrl_code = ? ORDER BY m.id ASC"
        );
        let mut stmt = self.0.prepare(&sql).map_err(classify_sqlite)?;
        let params_iter = sup_codes
            .iter()
            .map(String::as_str)
            .chain(std::iter::once(sup_mtrl_code));
        let rows = stmt
            .query_map(params_from_iter(params_iter), read_mtrl)
            .map_err(classify_sqlite)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(classify_sqlite)
    }

    /// 分页查询供应商物料，支持 `keyword` 筛选与白名单排序。
    ///
    /// `keyword` 忽略大小写匹配供应商编码/名称及两级物料编码；
    /// 返回行均通过 JOIN 填充 `sup_code/sup_name`。
    ///
    /// 形参 `query`：分页、排序与筛选参数。
    pub fn page(&self, query: &PageQuery) -> Result<PageResult<OcrLabelSupMtrl>, DbError> {
        let page_size = effective_page_size(query.page_size);
        let offset = i64::from(query.page_index) * i64::from(page_size);
        let pattern = query
            .filter_string("keyword")
            .map(|keyword| format!("%{}%", keyword.to_ascii_lowercase()));
        let order = order_by_clause(
            query.sort.as_ref(),
            MTRL_SORT_COLUMNS,
            "m.updated_at",
            "m.id",
        );

        let (total, content) = if let Some(pattern) = pattern.as_deref() {
            let count_sql = format!(
                "SELECT COUNT(*) {MTRL_FROM} \
                 WHERE LOWER(s.code) LIKE ?1 OR LOWER(s.name) LIKE ?1 \
                 OR LOWER(m.sup_mtrl_code) LIKE ?1 OR LOWER(m.mtrl_code) LIKE ?1"
            );
            let total: i64 = self
                .0
                .query_row(&count_sql, [pattern], |row| row.get(0))
                .map_err(classify_sqlite)?;
            let sql = format!(
                "{MTRL_SELECT} {MTRL_FROM} \
                 WHERE LOWER(s.code) LIKE ?1 OR LOWER(s.name) LIKE ?1 \
                 OR LOWER(m.sup_mtrl_code) LIKE ?1 OR LOWER(m.mtrl_code) LIKE ?1 \
                 ORDER BY {order} LIMIT ?2 OFFSET ?3"
            );
            let mut stmt = self.0.prepare(&sql).map_err(classify_sqlite)?;
            let rows = stmt
                .query_map(params![pattern, i64::from(page_size), offset], read_mtrl)
                .map_err(classify_sqlite)?;
            let content = rows
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(classify_sqlite)?;
            (total, content)
        } else {
            let count_sql = format!("SELECT COUNT(*) {MTRL_FROM}");
            let total: i64 = self
                .0
                .query_row(&count_sql, [], |row| row.get(0))
                .map_err(classify_sqlite)?;
            let sql = format!("{MTRL_SELECT} {MTRL_FROM} ORDER BY {order} LIMIT ?1 OFFSET ?2");
            let mut stmt = self.0.prepare(&sql).map_err(classify_sqlite)?;
            let rows = stmt
                .query_map(params![i64::from(page_size), offset], read_mtrl)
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

    /// 新增供应商物料并返回自增主键；审计人使用 `actor`。
    ///
    /// 形参 `mtrl`：待保存的供应商物料实体（`sup_code/sup_name` 不写库）；
    /// 形参 `actor`：当前操作人。
    pub fn insert(&self, mtrl: &OcrLabelSupMtrl, actor: &str) -> Result<i64, DbError> {
        let now = now_timestamp();
        self.0
            .execute(
                "INSERT INTO ocr_label_sup_mtrl \
                 (sup_id, sup_mtrl_code, mtrl_code, remark, created_by, created_at, \
                  updated_by, updated_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?5, ?6)",
                params![
                    mtrl.sup_id,
                    mtrl.sup_mtrl_code,
                    mtrl.mtrl_code,
                    mtrl.remark,
                    actor,
                    now
                ],
            )
            .map_err(classify_sqlite)?;
        Ok(self.0.last_insert_rowid())
    }

    /// 更新供应商物料业务列与更新审计列；创建审计列保持不变。
    ///
    /// 形参 `mtrl`：含主键的待更新供应商物料实体；
    /// 形参 `actor`：当前操作人。
    pub fn update(&self, mtrl: &OcrLabelSupMtrl, actor: &str) -> Result<(), DbError> {
        let now = now_timestamp();
        self.0
            .execute(
                "UPDATE ocr_label_sup_mtrl SET sup_id = ?1, sup_mtrl_code = ?2, \
                 mtrl_code = ?3, remark = ?4, updated_by = ?5, updated_at = ?6 WHERE id = ?7",
                params![
                    mtrl.sup_id,
                    mtrl.sup_mtrl_code,
                    mtrl.mtrl_code,
                    mtrl.remark,
                    actor,
                    now,
                    mtrl.id
                ],
            )
            .map_err(classify_sqlite)?;
        Ok(())
    }

    /// 按主键批量删除供应商物料；空集合返回 0。
    ///
    /// 形参 `ids`：待删除的供应商物料主键列表。
    pub fn delete_by_ids(&self, ids: &[i64]) -> Result<usize, DbError> {
        if ids.is_empty() {
            return Ok(0);
        }
        let placeholders = in_placeholders(ids.len());
        let sql = format!("DELETE FROM ocr_label_sup_mtrl WHERE id IN ({placeholders})");
        self.0
            .execute(&sql, params_from_iter(ids.iter()))
            .map_err(classify_sqlite)
    }
}

/// 将查询行映射为供应商物料实体（含 JOIN 填充的供应商字段）。
///
/// 形参 `row`：rusqlite 查询结果行。
fn read_mtrl(row: &Row<'_>) -> rusqlite::Result<OcrLabelSupMtrl> {
    let sup_code: Option<String> = row.get(2)?;
    let sup_name: Option<String> = row.get(3)?;
    Ok(OcrLabelSupMtrl {
        id: row.get(0)?,
        sup_id: row.get(1)?,
        sup_code: sup_code.unwrap_or_default(),
        sup_name: sup_name.unwrap_or_default(),
        sup_mtrl_code: row.get(4)?,
        mtrl_code: row.get(5)?,
        remark: row.get(6)?,
        created_by: row.get(7)?,
        created_at: row.get(8)?,
        updated_by: row.get(9)?,
        updated_at: row.get(10)?,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use rusqlite::{Connection, params};

    use crate::db::test_support::{cleanup, setup_connection};
    use crate::model::label::OcrLabelSupMtrl;
    use crate::paging::{PageQuery, PageResult, SortSpec};

    use super::OcrLabelSupMtrlRepo;

    /// 测试固定审计时间。
    const NOW: &str = "2026-01-01 00:00:00";

    /// 直接插入一条供应商测试数据。
    ///
    /// 形参 `conn`：测试连接；
    /// 形参 `code`：供应商编码；
    /// 形参 `name`：供应商名称。
    fn insert_sup(conn: &Connection, code: &str, name: &str) -> i64 {
        conn.execute(
            "INSERT INTO ocr_label_sup \
             (code, name, enabled, remark, created_by, created_at, updated_by, updated_at) \
             VALUES (?1, ?2, 1, NULL, 'alice', ?3, 'alice', ?3)",
            params![code, name, NOW],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    /// 直接插入一条供应商物料测试数据，显式控制更新时间与创建人。
    ///
    /// 形参 `conn`：测试连接；
    /// 形参 `sup_id`：供应商主键；
    /// 形参 `sup_mtrl_code`：供应商物料编码；
    /// 形参 `mtrl_code`：标准物料编码；
    /// 形参 `remark`：备注；
    /// 形参 `created_by`：创建人；
    /// 形参 `updated_at`：更新时间。
    #[allow(clippy::too_many_arguments)]
    fn insert_mtrl(
        conn: &Connection,
        sup_id: i64,
        sup_mtrl_code: &str,
        mtrl_code: &str,
        remark: Option<&str>,
        created_by: &str,
        updated_at: &str,
    ) -> i64 {
        conn.execute(
            "INSERT INTO ocr_label_sup_mtrl \
             (sup_id, sup_mtrl_code, mtrl_code, remark, created_by, created_at, updated_by, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'alice', ?7)",
            params![sup_id, sup_mtrl_code, mtrl_code, remark, created_by, NOW, updated_at],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    /// 提取分页结果中的主键列表。
    ///
    /// 形参 `page`：供应商物料分页结果。
    fn ids(page: &PageResult<OcrLabelSupMtrl>) -> Vec<i64> {
        page.content.iter().map(|item| item.id).collect()
    }

    /// 构造指定排序键的分页查询。
    ///
    /// 形参 `key`：排序键；
    /// 形参 `ascending`：是否升序。
    fn sorted(key: &str, ascending: bool) -> PageQuery {
        PageQuery::new(
            0,
            100,
            Some(SortSpec {
                key: key.to_owned(),
                ascending,
            }),
            BTreeMap::new(),
        )
    }

    #[test]
    fn should_page_sup_materials_with_sup_join_keyword_and_sort() {
        let (dir, conn) = setup_connection();
        let repo = OcrLabelSupMtrlRepo(&conn);

        let sup_a = insert_sup(&conn, "SUP-A", "Alpha Co");
        let sup_b = insert_sup(&conn, "SUP-B", "Beta Co");
        let m1 = insert_mtrl(
            &conn,
            sup_a,
            "A-100",
            "M-1",
            Some("r-b"),
            "bob",
            "2026-01-01 10:00:00",
        );
        let m2 = insert_mtrl(
            &conn,
            sup_b,
            "B-200",
            "M-2",
            Some("r-a"),
            "alice",
            "2026-01-03 10:00:00",
        );
        let m3 = insert_mtrl(
            &conn,
            sup_a,
            "A-300",
            "M-3",
            None,
            "carol",
            "2026-01-02 10:00:00",
        );
        let m4 = insert_mtrl(
            &conn,
            sup_b,
            "B-400",
            "M-4",
            Some("r-c"),
            "alice",
            "2026-01-03 10:00:00",
        );

        // 默认排序：m.updated_at DESC, m.id DESC；返回行已 JOIN 填充供应商信息。
        let page = repo.page(&PageQuery::default()).unwrap();
        assert_eq!(ids(&page), [m4, m2, m3, m1]);
        assert_eq!(page.total_elements, 4);
        assert_eq!(page.total_pages, 1);
        assert_eq!(page.page_size, 20);
        for item in &page.content {
            let (expected_code, expected_name) = if item.sup_id == sup_a {
                ("SUP-A", "Alpha Co")
            } else {
                ("SUP-B", "Beta Co")
            };
            assert_eq!(item.sup_code, expected_code);
            assert_eq!(item.sup_name, expected_name);
        }
        let first = &page.content[0];
        assert_eq!(first.id, m4);
        assert_eq!(first.sup_code, "SUP-B");
        assert_eq!(first.sup_name, "Beta Co");
        assert_eq!(first.sup_mtrl_code, "B-400");
        assert_eq!(first.mtrl_code, "M-4");
        assert_eq!(first.remark.as_deref(), Some("r-c"));
        assert_eq!(first.created_by, "alice");
        assert_eq!(first.created_at, NOW);
        assert_eq!(first.updated_at, "2026-01-03 10:00:00");

        // 关键字过滤：供应商编码/名称/供应商物料编码/物料编码。
        for (keyword, expected) in [
            ("sup-b", vec![m4, m2]),
            ("alpha", vec![m3, m1]),
            ("a-300", vec![m3]),
            ("m-4", vec![m4]),
        ] {
            let query = PageQuery::default()
                .with_filters(BTreeMap::from([("keyword".to_owned(), keyword.to_owned())]));
            assert_eq!(
                ids(&repo.page(&query).unwrap()),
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
        assert_eq!(no_match.total_pages, 1);

        // 关联列排序 s.code / s.name，同值按 m.id DESC。
        assert_eq!(
            ids(&repo.page(&sorted("s.code", true)).unwrap()),
            [m3, m1, m4, m2]
        );
        assert_eq!(
            ids(&repo.page(&sorted("s.name", true)).unwrap()),
            [m3, m1, m4, m2]
        );
        // 兼容服务层/界面排序键别名，SQL 仍落到限定列。
        assert_eq!(
            ids(&repo.page(&sorted("sup.name", true)).unwrap()),
            [m3, m1, m4, m2]
        );
        assert_eq!(
            ids(&repo.page(&sorted("remark", true)).unwrap()),
            [m3, m2, m1, m4]
        );

        // 本表列排序：remark（NULL 最前）、created_by、updated_at。
        assert_eq!(
            ids(&repo.page(&sorted("m.remark", true)).unwrap()),
            [m3, m2, m1, m4]
        );
        assert_eq!(
            ids(&repo.page(&sorted("m.created_by", true)).unwrap()),
            [m4, m2, m1, m3]
        );
        assert_eq!(
            ids(&repo.page(&sorted("m.updated_at", true)).unwrap()),
            [m1, m3, m4, m2]
        );
        assert_eq!(
            ids(&repo.page(&sorted("m.updated_at", false)).unwrap()),
            [m4, m2, m3, m1]
        );
        assert_eq!(
            ids(&repo.page(&sorted("m.sup_mtrl_code", true)).unwrap()),
            [m1, m3, m2, m4]
        );
        assert_eq!(
            ids(&repo.page(&sorted("m.mtrl_code", true)).unwrap()),
            [m1, m2, m3, m4]
        );
        // 非法排序键回退默认排序。
        assert_eq!(
            ids(&repo.page(&sorted("bogus", true)).unwrap()),
            [m4, m2, m3, m1]
        );

        // 第二页。
        let second = repo
            .page(&PageQuery::new(1, 2, None, BTreeMap::new()))
            .unwrap();
        assert_eq!(ids(&second), [m3, m1]);
        assert_eq!(second.page_index, 1);
        assert_eq!(second.page_size, 2);
        assert_eq!(second.total_elements, 4);
        assert_eq!(second.total_pages, 2);

        drop(conn);
        cleanup(&dir);
    }

    #[test]
    fn should_find_by_id_find_by_sup_and_code_and_by_sup_codes() {
        let (dir, conn) = setup_connection();
        let repo = OcrLabelSupMtrlRepo(&conn);

        let sup_a = insert_sup(&conn, "SUP-A", "Alpha Co");
        let sup_b = insert_sup(&conn, "SUP-B", "Beta Co");

        let new_mtrl = OcrLabelSupMtrl {
            id: 0,
            sup_id: sup_a,
            sup_code: String::new(),
            sup_name: String::new(),
            sup_mtrl_code: "A-100".to_owned(),
            mtrl_code: "M-1".to_owned(),
            remark: Some("r1".to_owned()),
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        };
        let m1 = repo.insert(&new_mtrl, "alice").unwrap();
        let shared_b = OcrLabelSupMtrl {
            id: 0,
            sup_id: sup_b,
            sup_code: String::new(),
            sup_name: String::new(),
            sup_mtrl_code: "SAME-1".to_owned(),
            mtrl_code: "M-2".to_owned(),
            remark: None,
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        };
        let m2 = repo.insert(&shared_b, "alice").unwrap();
        let shared_a = OcrLabelSupMtrl {
            id: 0,
            sup_id: sup_a,
            sup_code: String::new(),
            sup_name: String::new(),
            sup_mtrl_code: "SAME-1".to_owned(),
            mtrl_code: "M-3".to_owned(),
            remark: None,
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        };
        let m3 = repo.insert(&shared_a, "bob").unwrap();

        let found = repo.find_by_id(m1).unwrap().unwrap();
        assert_eq!(found.sup_id, sup_a);
        assert_eq!(found.sup_code, "SUP-A");
        assert_eq!(found.sup_name, "Alpha Co");
        assert_eq!(found.sup_mtrl_code, "A-100");
        assert_eq!(found.mtrl_code, "M-1");
        assert_eq!(found.remark.as_deref(), Some("r1"));
        assert_eq!(found.created_by, "alice");
        assert_eq!(found.updated_by, "alice");
        assert!(repo.find_by_id(i64::MAX).unwrap().is_none());

        let by_pair = repo.find_by_sup_and_code(sup_a, "A-100").unwrap().unwrap();
        assert_eq!(by_pair.id, m1);
        assert_eq!(by_pair.sup_code, "SUP-A");
        assert_eq!(by_pair.sup_name, "Alpha Co");
        assert!(repo.find_by_sup_and_code(sup_b, "A-100").unwrap().is_none());

        assert!(
            repo.find_by_sup_codes_and_sup_mtrl_code(&BTreeSet::new(), "SAME-1")
                .unwrap()
                .is_empty()
        );
        let both = repo
            .find_by_sup_codes_and_sup_mtrl_code(
                &BTreeSet::from(["SUP-A".to_owned(), "SUP-B".to_owned()]),
                "SAME-1",
            )
            .unwrap();
        let both_ids: Vec<i64> = both.iter().map(|item| item.id).collect();
        assert_eq!(both_ids, [m2, m3]);
        assert_eq!(both[0].sup_code, "SUP-B");
        assert_eq!(both[0].sup_name, "Beta Co");
        assert_eq!(both[1].sup_code, "SUP-A");
        assert_eq!(both[1].sup_name, "Alpha Co");
        let only_b = repo
            .find_by_sup_codes_and_sup_mtrl_code(&BTreeSet::from(["SUP-B".to_owned()]), "SAME-1")
            .unwrap();
        assert_eq!(only_b.len(), 1);
        assert_eq!(only_b[0].id, m2);
        assert_eq!(only_b[0].sup_code, "SUP-B");

        // 更新保留创建审计列，刷新更新审计列。
        conn.execute(
            "UPDATE ocr_label_sup_mtrl SET updated_at = '2000-01-01 00:00:00', updated_by = 'old' WHERE id = ?1",
            [m1],
        )
        .unwrap();
        let mut changed = found.clone();
        changed.mtrl_code = "M-9".to_owned();
        changed.remark = None;
        repo.update(&changed, "carol").unwrap();
        let updated = repo.find_by_id(m1).unwrap().unwrap();
        assert_eq!(updated.mtrl_code, "M-9");
        assert!(updated.remark.is_none());
        assert_eq!(updated.created_by, "alice");
        assert_eq!(updated.created_at, found.created_at);
        assert_eq!(updated.updated_by, "carol");
        assert_ne!(updated.updated_at, "2000-01-01 00:00:00");
        assert_eq!(updated.sup_code, "SUP-A");
        assert_eq!(updated.sup_name, "Alpha Co");

        assert_eq!(repo.delete_by_ids(&[]).unwrap(), 0);
        assert_eq!(repo.delete_by_ids(&[m1]).unwrap(), 1);
        assert!(repo.find_by_id(m1).unwrap().is_none());
        assert_eq!(repo.delete_by_ids(&[m2, m3]).unwrap(), 2);

        drop(conn);
        cleanup(&dir);
    }
}
