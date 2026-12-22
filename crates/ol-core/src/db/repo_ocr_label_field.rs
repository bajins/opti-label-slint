//! 目标字段仓储：查询、分页与增删改。
//!
//! 核心逻辑：单表 `ocr_label_field` 的读取与写入；分页忽略筛选条件，
//! 排序按白名单映射列名，非法键回退 `updated_at DESC, id DESC`。

use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};

use super::{DbError, classify_sqlite, in_placeholders, now_timestamp, order_by_clause};
use crate::model::label::OcrLabelField;
use crate::paging::{PageQuery, PageResult, effective_page_size};

/// 目标字段表查询列清单。
const FIELD_COLUMNS: &str =
    "id, field_code, field_name, enabled, remark, created_by, created_at, updated_by, updated_at";

/// 目标字段分页排序白名单：排序键到列表达式。
const FIELD_SORT_COLUMNS: &[(&str, &str)] = &[
    ("field_code", "field_code"),
    ("field_name", "field_name"),
    ("enabled", "enabled"),
    ("remark", "remark"),
    ("created_by", "created_by"),
    ("created_at", "created_at"),
    ("updated_by", "updated_by"),
    ("updated_at", "updated_at"),
];

/// 目标字段表仓储，借用已解锁的数据库连接。
pub struct OcrLabelFieldRepo<'a>(pub &'a Connection);

impl OcrLabelFieldRepo<'_> {
    /// 按主键查询目标字段；不存在时返回 `None`。
    ///
    /// 形参 `id`：目标字段主键。
    pub fn find_by_id(&self, id: i64) -> Result<Option<OcrLabelField>, DbError> {
        let sql = format!("SELECT {FIELD_COLUMNS} FROM ocr_label_field WHERE id = ?1");
        self.0
            .query_row(&sql, [id], read_field)
            .optional()
            .map_err(classify_sqlite)
    }

    /// 按字段编码查询目标字段；不存在时返回 `None`。
    ///
    /// 形参 `field_code`：字段编码（精确匹配）。
    pub fn find_by_field_code(&self, field_code: &str) -> Result<Option<OcrLabelField>, DbError> {
        let sql = format!("SELECT {FIELD_COLUMNS} FROM ocr_label_field WHERE field_code = ?1");
        self.0
            .query_row(&sql, [field_code], read_field)
            .optional()
            .map_err(classify_sqlite)
    }

    /// 查询全部目标字段（含禁用），按字段编码升序。
    pub fn find_all_ordered_by_field_code(&self) -> Result<Vec<OcrLabelField>, DbError> {
        let sql = format!("SELECT {FIELD_COLUMNS} FROM ocr_label_field ORDER BY field_code ASC");
        let mut stmt = self.0.prepare(&sql).map_err(classify_sqlite)?;
        let rows = stmt.query_map([], read_field).map_err(classify_sqlite)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(classify_sqlite)
    }

    /// 查询启用的目标字段，按字段编码升序。
    pub fn find_enabled_ordered_by_field_code(&self) -> Result<Vec<OcrLabelField>, DbError> {
        let sql = format!(
            "SELECT {FIELD_COLUMNS} FROM ocr_label_field WHERE enabled = 1 \
             ORDER BY field_code ASC"
        );
        let mut stmt = self.0.prepare(&sql).map_err(classify_sqlite)?;
        let rows = stmt.query_map([], read_field).map_err(classify_sqlite)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(classify_sqlite)
    }

    /// 按主键集合批量查询目标字段；空集合返回空列表。
    ///
    /// 形参 `ids`：目标字段主键列表。
    pub fn find_by_ids(&self, ids: &[i64]) -> Result<Vec<OcrLabelField>, DbError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = in_placeholders(ids.len());
        let sql = format!(
            "SELECT {FIELD_COLUMNS} FROM ocr_label_field WHERE id IN ({placeholders}) \
             ORDER BY id ASC"
        );
        let mut stmt = self.0.prepare(&sql).map_err(classify_sqlite)?;
        let rows = stmt
            .query_map(params_from_iter(ids.iter()), read_field)
            .map_err(classify_sqlite)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(classify_sqlite)
    }

    /// 分页查询目标字段；忽略 `filters`，按白名单排序。
    ///
    /// 形参 `query`：分页、排序与筛选参数。
    pub fn page(&self, query: &PageQuery) -> Result<PageResult<OcrLabelField>, DbError> {
        let page_size = effective_page_size(query.page_size);
        let offset = i64::from(query.page_index) * i64::from(page_size);
        let total: i64 = self
            .0
            .query_row("SELECT COUNT(*) FROM ocr_label_field", [], |row| row.get(0))
            .map_err(classify_sqlite)?;
        let order = order_by_clause(query.sort.as_ref(), FIELD_SORT_COLUMNS, "updated_at", "id");
        let sql = format!(
            "SELECT {FIELD_COLUMNS} FROM ocr_label_field \
             ORDER BY {order} LIMIT ?1 OFFSET ?2"
        );
        let mut stmt = self.0.prepare(&sql).map_err(classify_sqlite)?;
        let rows = stmt
            .query_map(params![i64::from(page_size), offset], read_field)
            .map_err(classify_sqlite)?;
        let content = rows
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(classify_sqlite)?;
        Ok(PageResult::from_content(
            content,
            total,
            query.page_index,
            page_size,
        ))
    }

    /// 新增目标字段并返回自增主键；审计人使用 `actor`。
    ///
    /// 形参 `field`：待保存的目标字段实体；
    /// 形参 `actor`：当前操作人。
    pub fn insert(&self, field: &OcrLabelField, actor: &str) -> Result<i64, DbError> {
        let now = now_timestamp();
        self.0
            .execute(
                "INSERT INTO ocr_label_field \
                 (field_code, field_name, enabled, remark, created_by, created_at, \
                  updated_by, updated_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?5, ?6)",
                params![
                    field.field_code,
                    field.field_name,
                    field.enabled,
                    field.remark,
                    actor,
                    now
                ],
            )
            .map_err(classify_sqlite)?;
        Ok(self.0.last_insert_rowid())
    }

    /// 更新目标字段业务列与更新审计列；创建审计列保持不变。
    ///
    /// 形参 `field`：含主键的待更新目标字段实体；
    /// 形参 `actor`：当前操作人。
    pub fn update(&self, field: &OcrLabelField, actor: &str) -> Result<(), DbError> {
        let now = now_timestamp();
        self.0
            .execute(
                "UPDATE ocr_label_field SET field_code = ?1, field_name = ?2, enabled = ?3, \
                 remark = ?4, updated_by = ?5, updated_at = ?6 WHERE id = ?7",
                params![
                    field.field_code,
                    field.field_name,
                    field.enabled,
                    field.remark,
                    actor,
                    now,
                    field.id
                ],
            )
            .map_err(classify_sqlite)?;
        Ok(())
    }

    /// 按主键批量删除目标字段；空集合返回 0。
    ///
    /// 形参 `ids`：待删除的目标字段主键列表。
    pub fn delete_by_ids(&self, ids: &[i64]) -> Result<usize, DbError> {
        if ids.is_empty() {
            return Ok(0);
        }
        let placeholders = in_placeholders(ids.len());
        let sql = format!("DELETE FROM ocr_label_field WHERE id IN ({placeholders})");
        self.0
            .execute(&sql, params_from_iter(ids.iter()))
            .map_err(classify_sqlite)
    }
}

/// 将查询行映射为目标字段实体。
///
/// 形参 `row`：rusqlite 查询结果行。
fn read_field(row: &Row<'_>) -> rusqlite::Result<OcrLabelField> {
    Ok(OcrLabelField {
        id: row.get(0)?,
        field_code: row.get(1)?,
        field_name: row.get(2)?,
        enabled: row.get::<_, i64>(3)? != 0,
        remark: row.get(4)?,
        created_by: row.get(5)?,
        created_at: row.get(6)?,
        updated_by: row.get(7)?,
        updated_at: row.get(8)?,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::db::test_support::{cleanup, setup_connection};
    use crate::model::label::OcrLabelField;
    use crate::paging::{PageQuery, SortSpec};

    use super::OcrLabelFieldRepo;

    #[test]
    fn should_page_fields_ignoring_filters_and_order_by_field_code() {
        let (dir, conn) = setup_connection();
        let repo = OcrLabelFieldRepo(&conn);

        let new_field = OcrLabelField {
            id: 0,
            field_code: "aaa_disabled".to_owned(),
            field_name: "停用字段".to_owned(),
            enabled: false,
            remark: Some("备注".to_owned()),
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        };
        let new_id = repo.insert(&new_field, "alice").unwrap();

        let inserted = repo.find_by_id(new_id).unwrap().unwrap();
        assert_eq!(inserted.field_code, "aaa_disabled");
        assert!(!inserted.enabled);
        assert_eq!(inserted.remark.as_deref(), Some("备注"));
        assert_eq!(inserted.created_by, "alice");
        assert_eq!(inserted.updated_by, "alice");
        assert_eq!(
            repo.find_by_field_code("aaa_disabled").unwrap().unwrap().id,
            new_id
        );
        assert!(repo.find_by_field_code("missing").unwrap().is_none());
        assert!(repo.find_by_id(i64::MAX).unwrap().is_none());

        // 统一更新时间，验证默认排序回退 updated_at DESC, id DESC。
        conn.execute(
            "UPDATE ocr_label_field SET updated_at = '2026-01-01 00:00:00'",
            [],
        )
        .unwrap();
        let default_page = repo.page(&PageQuery::default()).unwrap();
        let default_ids: Vec<i64> = default_page.content.iter().map(|row| row.id).collect();
        assert_eq!(default_ids, [new_id, 6, 5, 4, 3, 2, 1]);
        assert_eq!(default_page.total_elements, 7);
        assert_eq!(default_page.total_pages, 1);

        let filtered_query = PageQuery::new(
            0,
            20,
            Some(SortSpec {
                key: "field_code".to_owned(),
                ascending: true,
            }),
            BTreeMap::from([("keyword".to_owned(), "not-exist".to_owned())]),
        );
        let page = repo.page(&filtered_query).unwrap();
        let codes: Vec<&str> = page
            .content
            .iter()
            .map(|field| field.field_code.as_str())
            .collect();
        assert_eq!(
            codes,
            [
                "aaa_disabled",
                "dc",
                "lotno",
                "mf_date",
                "qty",
                "sku_code",
                "sup_mtrl_code"
            ]
        );
        assert_eq!(page.total_elements, 7);
        assert!(!page.content[0].enabled);

        let all_codes: Vec<String> = repo
            .find_all_ordered_by_field_code()
            .unwrap()
            .into_iter()
            .map(|field| field.field_code)
            .collect();
        let expected_codes: Vec<String> = codes.iter().map(|code| (*code).to_owned()).collect();
        assert_eq!(all_codes, expected_codes);
        let enabled_codes: Vec<String> = repo
            .find_enabled_ordered_by_field_code()
            .unwrap()
            .into_iter()
            .map(|field| field.field_code)
            .collect();
        assert_eq!(
            enabled_codes,
            ["dc", "lotno", "mf_date", "qty", "sku_code", "sup_mtrl_code"]
        );

        assert!(repo.find_by_ids(&[]).unwrap().is_empty());
        let mut by_ids: Vec<String> = repo
            .find_by_ids(&[2, 1])
            .unwrap()
            .into_iter()
            .map(|field| field.field_code)
            .collect();
        by_ids.sort();
        assert_eq!(by_ids, ["lotno", "mf_date"]);

        let mut updated = inserted.clone();
        updated.field_name = "改名".to_owned();
        updated.enabled = true;
        updated.remark = None;
        repo.update(&updated, "bob").unwrap();
        let reloaded = repo.find_by_id(new_id).unwrap().unwrap();
        assert_eq!(reloaded.field_name, "改名");
        assert!(reloaded.enabled);
        assert!(reloaded.remark.is_none());
        assert_eq!(reloaded.created_by, "alice");
        assert_eq!(reloaded.updated_by, "bob");

        assert_eq!(repo.delete_by_ids(&[]).unwrap(), 0);
        assert_eq!(repo.delete_by_ids(&[new_id]).unwrap(), 1);
        assert!(repo.find_by_id(new_id).unwrap().is_none());

        drop(conn);
        cleanup(&dir);
    }
}
