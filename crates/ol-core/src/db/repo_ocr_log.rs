//! 识别日志仓储：查询、分页筛选、插入、批量删除与打印时间回写。
//!
//! 核心逻辑：单表 `ocr_log` 读写；分页支持状态与识别号匹配方式组合筛选，
//! 识别号匹配统一把绑定值转为 Locale.ROOT 小写并借助 SQLite `LOWER()` 列表达式
//! 实现忽略大小写（SQLite 仅折叠 ASCII 大小写，非 ASCII 列与 Java 存在已知差异）；
//! 排序按白名单映射列名，非法键回退 `updated_at DESC, id DESC`。

use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};

use super::{DbError, classify_sqlite, in_placeholders, now_timestamp, order_by_clause};
use crate::javacompat::str::{java_trim, to_lower_root};
use crate::model::ocr::{LogStatus, OcrLog, OcrNoMatchMode};
use crate::paging::{PageQuery, PageResult, effective_page_size};

/// 识别日志表查询列清单。
const OCR_LOG_COLUMNS: &str = "id, ocr_no, image_path, ocr_result, qrcode_result, matched_data, \
                               status, printed_at, remark, created_by, created_at, updated_by, \
                               updated_at";

/// 识别日志分页排序白名单：排序键到列表达式。
const OCR_LOG_SORT_COLUMNS: &[(&str, &str)] = &[
    ("ocr_no", "ocr_no"),
    ("image_path", "image_path"),
    ("status", "status"),
    ("ocr_result", "ocr_result"),
    ("qrcode_result", "qrcode_result"),
    ("matched_data", "matched_data"),
    ("printed_at", "printed_at"),
    ("remark", "remark"),
    ("created_by", "created_by"),
    ("created_at", "created_at"),
    ("updated_by", "updated_by"),
    ("updated_at", "updated_at"),
];

/// 识别日志表仓储，借用已解锁的数据库连接。
pub struct OcrLogRepo<'a>(pub &'a Connection);

impl OcrLogRepo<'_> {
    /// 按主键查询识别日志；不存在时返回 `None`。
    ///
    /// 形参 `id`：识别日志主键。
    pub fn find_by_id(&self, id: i64) -> Result<Option<OcrLog>, DbError> {
        let sql = format!("SELECT {OCR_LOG_COLUMNS} FROM ocr_log WHERE id = ?1");
        self.0
            .query_row(&sql, [id], read_log)
            .optional()
            .map_err(classify_sqlite)
    }

    /// 按识别号查询识别日志。
    ///
    /// 识别号在识别管线入口生成，源接口按业务唯一追溯标识使用；历史库若存在重复记录，
    /// 取 id 最大（最新）一条，与「按主键倒序取首条」的最新语义一致。
    ///
    /// 形参 `ocr_no`：识别号（精确匹配）。
    pub fn find_by_ocr_no(&self, ocr_no: &str) -> Result<Option<OcrLog>, DbError> {
        let sql = format!(
            "SELECT {OCR_LOG_COLUMNS} FROM ocr_log WHERE ocr_no = ?1 ORDER BY id DESC LIMIT 1"
        );
        self.0
            .query_row(&sql, [ocr_no], read_log)
            .optional()
            .map_err(classify_sqlite)
    }

    /// 查询最新一条识别日志（按主键倒序取首条）；无记录时返回 `None`。
    pub fn find_first_by_order_by_id_desc(&self) -> Result<Option<OcrLog>, DbError> {
        let sql = format!("SELECT {OCR_LOG_COLUMNS} FROM ocr_log ORDER BY id DESC LIMIT 1");
        self.0
            .query_row(&sql, [], read_log)
            .optional()
            .map_err(classify_sqlite)
    }

    /// 判断指定图像路径是否已有识别记录。
    ///
    /// 形参 `image_path`：图像完整路径（精确匹配）。
    pub fn exists_by_image_path(&self, image_path: &str) -> Result<bool, DbError> {
        self.0
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM ocr_log WHERE image_path = ?1)",
                [image_path],
                |row| row.get(0),
            )
            .map_err(classify_sqlite)
    }

    /// 按状态查询识别日志，按主键升序。
    ///
    /// 形参 `status`：日志状态。
    pub fn find_by_status(&self, status: LogStatus) -> Result<Vec<OcrLog>, DbError> {
        let sql =
            format!("SELECT {OCR_LOG_COLUMNS} FROM ocr_log WHERE status = ?1 ORDER BY id ASC");
        let mut stmt = self.0.prepare(&sql).map_err(classify_sqlite)?;
        let rows = stmt
            .query_map([status.as_str()], read_log)
            .map_err(classify_sqlite)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(classify_sqlite)
    }

    /// 新增识别日志并返回自增主键；创建/更新时间取当前时间，审计人使用 `actor`。
    ///
    /// 形参 `log`：待保存的识别日志实体；
    /// 形参 `actor`：当前操作人。
    pub fn insert(&self, log: &OcrLog, actor: &str) -> Result<i64, DbError> {
        let now = now_timestamp();
        self.0
            .execute(
                "INSERT INTO ocr_log \
                 (ocr_no, image_path, ocr_result, qrcode_result, matched_data, status, printed_at, \
                  remark, created_by, created_at, updated_by, updated_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?9, ?10)",
                params![
                    log.ocr_no,
                    log.image_path,
                    log.ocr_result,
                    log.qrcode_result,
                    log.matched_data,
                    log.status.as_str(),
                    log.printed_at,
                    log.remark,
                    actor,
                    now
                ],
            )
            .map_err(classify_sqlite)?;
        Ok(self.0.last_insert_rowid())
    }

    /// 按主键批量删除识别日志；空集合返回 0。
    ///
    /// 形参 `ids`：待删除的识别日志主键列表。
    pub fn delete_by_ids(&self, ids: &[i64]) -> Result<usize, DbError> {
        if ids.is_empty() {
            return Ok(0);
        }
        let placeholders = in_placeholders(ids.len());
        let sql = format!("DELETE FROM ocr_log WHERE id IN ({placeholders})");
        self.0
            .execute(&sql, params_from_iter(ids.iter()))
            .map_err(classify_sqlite)
    }

    /// 按识别号原子回写打印成功时间，仅更新尚未记录打印时间的记录。
    ///
    /// 条件更新天然幂等：重复打印/并发调用不会覆盖首次打印时间。
    ///
    /// 形参 `ocr_no`：识别号；
    /// 形参 `printed_at`：打印成功时间文本。
    pub fn mark_printed_by_ocr_no(&self, ocr_no: &str, printed_at: &str) -> Result<usize, DbError> {
        self.0
            .execute(
                "UPDATE ocr_log SET printed_at = ?1 WHERE ocr_no = ?2 AND printed_at IS NULL",
                params![printed_at, ocr_no],
            )
            .map_err(classify_sqlite)
    }

    /// 分页查询识别日志，支持状态与识别号匹配方式组合筛选。
    ///
    /// 筛选键兼容 camelCase 与 snake_case；无任何有效条件时走无 WHERE 的普通分页。
    ///
    /// 形参 `query`：分页、排序与筛选参数。
    pub fn page(&self, query: &PageQuery) -> Result<PageResult<OcrLog>, DbError> {
        let page_size = effective_page_size(query.page_size);
        let offset = i64::from(query.page_index) * i64::from(page_size);
        let order = order_by_clause(
            query.sort.as_ref(),
            OCR_LOG_SORT_COLUMNS,
            "updated_at",
            "id",
        );

        let mut conditions: Vec<String> = Vec::new();
        let mut values: Vec<Value> = Vec::new();
        let mode = ocr_no_mode(query);
        // ALL（及未知模式回退的 ALL）不按识别号过滤，与源「全部」语义一致。
        if mode != OcrNoMatchMode::All
            && let Some(raw_ocr_no) = raw_ocr_no(query)
        {
            let (predicate, predicate_values) = ocr_no_predicate(mode, raw_ocr_no);
            conditions.push(predicate);
            values.extend(predicate_values);
        }
        if let Some(status) = status_filter(query) {
            conditions.push("status = ?".to_owned());
            values.push(Value::Text(status.as_str().to_owned()));
        }
        let where_clause = if conditions.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", conditions.join(" AND "))
        };

        let total: i64 = self
            .0
            .query_row(
                &format!("SELECT COUNT(*) FROM ocr_log{where_clause}"),
                params_from_iter(values.iter()),
                |row| row.get(0),
            )
            .map_err(classify_sqlite)?;

        values.push(Value::Integer(i64::from(page_size)));
        values.push(Value::Integer(offset));
        let sql = format!(
            "SELECT {OCR_LOG_COLUMNS} FROM ocr_log{where_clause} ORDER BY {order} LIMIT ? OFFSET ?"
        );
        let mut stmt = self.0.prepare(&sql).map_err(classify_sqlite)?;
        let rows = stmt
            .query_map(params_from_iter(values.iter()), read_log)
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
}

/// 读取识别号匹配方式：兼容 `ocrNoMode` 与 `ocr_no_mode` 两个筛选键，未知值回退 `All`。
///
/// 形参 `query`：分页查询参数。
fn ocr_no_mode(query: &PageQuery) -> OcrNoMatchMode {
    OcrNoMatchMode::from_key(
        query
            .filters
            .get("ocrNoMode")
            .or_else(|| query.filters.get("ocr_no_mode"))
            .map(String::as_str),
    )
}

/// 读取识别号原始筛选值：兼容 `ocrNo` 与 `ocr_no`，按 Java `trim` 裁剪且空白视为缺失。
///
/// 形参 `query`：分页查询参数。
fn raw_ocr_no(query: &PageQuery) -> Option<&str> {
    query
        .filter_string("ocrNo")
        .or_else(|| query.filter_string("ocr_no"))
}

/// 读取状态筛选：仅接受枚举名称（忽略 ASCII 大小写与首尾空白），缺失或未知值不过滤。
///
/// 形参 `query`：分页查询参数。
fn status_filter(query: &PageQuery) -> Option<LogStatus> {
    let raw = query.filters.get("status")?;
    let trimmed = java_trim(raw);
    match trimmed.to_ascii_uppercase().as_str() {
        "SUCCESS" | "FAILED" => Some(LogStatus::from_key(Some(trimmed))),
        _ => None,
    }
}

/// 构造识别号匹配谓词与绑定值。
///
/// MULTIPLE 按中英文逗号分割、`java_trim`、剔除空项并转 Locale.ROOT 小写；空列表生成恒假谓词。
/// 单值模式绑定值统一转 Locale.ROOT 小写，列侧使用 SQLite `LOWER()`（仅折叠 ASCII 大小写，
/// 非 ASCII 大小写与 Java Locale.ROOT 存在已知差异）。
///
/// 形参 `mode`：识别号匹配方式；
/// 形参 `raw`：已裁剪且非空的识别号原始输入。
fn ocr_no_predicate(mode: OcrNoMatchMode, raw: &str) -> (String, Vec<Value>) {
    match mode {
        OcrNoMatchMode::Multiple => {
            let keywords: Vec<String> = raw
                .split([',', '，'])
                .map(java_trim)
                .filter(|keyword| !keyword.is_empty())
                .map(to_lower_root)
                .collect();
            if keywords.is_empty() {
                return ("1=0".to_owned(), Vec::new());
            }
            let placeholders = in_placeholders(keywords.len());
            (
                format!("LOWER(ocr_no) IN ({placeholders})"),
                keywords.into_iter().map(Value::Text).collect(),
            )
        }
        OcrNoMatchMode::Contains => (
            "LOWER(ocr_no) LIKE '%' || ? || '%'".to_owned(),
            vec![Value::Text(to_lower_root(raw))],
        ),
        OcrNoMatchMode::StartsWith => (
            "LOWER(ocr_no) LIKE ? || '%'".to_owned(),
            vec![Value::Text(to_lower_root(raw))],
        ),
        // EXACT 与防御性兜底的未知取值按等值匹配。
        _ => (
            "LOWER(ocr_no) = ?".to_owned(),
            vec![Value::Text(to_lower_root(raw))],
        ),
    }
}

/// 将查询行映射为识别日志实体。
///
/// 形参 `row`：rusqlite 查询结果行。
fn read_log(row: &Row<'_>) -> rusqlite::Result<OcrLog> {
    let status: String = row.get(6)?;
    Ok(OcrLog {
        id: row.get(0)?,
        ocr_no: row.get(1)?,
        image_path: row.get(2)?,
        ocr_result: row.get(3)?,
        qrcode_result: row.get(4)?,
        matched_data: row.get(5)?,
        status: LogStatus::from_key(Some(&status)),
        printed_at: row.get(7)?,
        remark: row.get(8)?,
        created_by: row.get(9)?,
        created_at: row.get(10)?,
        updated_by: row.get(11)?,
        updated_at: row.get(12)?,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::OcrLogRepo;
    use crate::db::test_support::{cleanup, setup_connection};
    use crate::model::ocr::{LogStatus, OcrLog};
    use crate::paging::{PageQuery, SortSpec};

    /// 构造未持久化的识别日志；审计列由仓储写入。
    ///
    /// 形参 `ocr_no`：识别号；
    /// 形参 `image_path`：图像路径；
    /// 形参 `status`：日志状态；
    /// 形参 `remark`：备注。
    fn new_log(
        ocr_no: Option<&str>,
        image_path: Option<&str>,
        status: LogStatus,
        remark: Option<&str>,
    ) -> OcrLog {
        OcrLog {
            id: 0,
            ocr_no: ocr_no.map(str::to_owned),
            image_path: image_path.map(str::to_owned),
            ocr_result: Some("OCR TEXT".to_owned()),
            qrcode_result: None,
            matched_data: None,
            status,
            printed_at: None,
            remark: remark.map(str::to_owned),
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        }
    }

    /// 按筛选键值构造分页查询。
    ///
    /// 形参 `filters`：筛选键值对列表。
    fn query(filters: &[(&str, &str)]) -> PageQuery {
        PageQuery::default().with_filters(
            filters
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
        )
    }

    /// 插入一条识别号与图像路径明确的测试日志并返回主键。
    ///
    /// 形参 `repo`：识别日志仓储；
    /// 形参 `ocr_no`：识别号；
    /// 形参 `image_path`：图像路径；
    /// 形参 `status`：日志状态。
    fn insert_default(
        repo: &OcrLogRepo<'_>,
        ocr_no: &str,
        image_path: &str,
        status: LogStatus,
    ) -> i64 {
        repo.insert(
            &new_log(Some(ocr_no), Some(image_path), status, None),
            "alice",
        )
        .unwrap()
    }

    #[test]
    fn should_page_ocr_logs_with_status_and_ocr_no_modes() {
        let (dir, conn) = setup_connection();
        let repo = OcrLogRepo(&conn);
        let first = insert_default(&repo, "OCR-ABC-001", "/img/a.png", LogStatus::Success);
        let second = insert_default(&repo, "ocr-abc-002", "/img/b.png", LogStatus::Failed);
        let third = insert_default(&repo, "XYZ-003", "/img/c.png", LogStatus::Success);
        let fourth = insert_default(&repo, "OCR-ABC-004", "/img/d.png", LogStatus::Failed);
        let fifth = repo
            .insert(
                &new_log(None, Some("/img/e.png"), LogStatus::Success, Some("备注")),
                "bob",
            )
            .unwrap();

        // 无筛选：默认 updated_at DESC、id DESC。
        let page = repo.page(&PageQuery::default()).unwrap();
        assert_eq!(
            page.content.iter().map(|log| log.id).collect::<Vec<_>>(),
            [fifth, fourth, third, second, first]
        );
        assert_eq!(page.total_elements, 5);
        assert_eq!(page.total_pages, 1);
        let stored = page.content[0].clone();
        assert_eq!(stored.image_path.as_deref(), Some("/img/e.png"));
        assert_eq!(stored.remark.as_deref(), Some("备注"));
        assert_eq!(stored.created_by, "bob");
        assert_eq!(stored.updated_by, "bob");
        assert_eq!(stored.created_at, stored.updated_at);
        assert!(!stored.created_at.is_empty());
        assert_eq!(stored.status, LogStatus::Success);
        assert_eq!(stored.ocr_result.as_deref(), Some("OCR TEXT"));

        // ALL 模式：识别号输入被忽略。
        let all = repo
            .page(&query(&[("ocrNo", "OCR-ABC-001"), ("ocrNoMode", "ALL")]))
            .unwrap();
        assert_eq!(all.total_elements, 5);

        // EXACT：忽略大小写与首尾空白。
        let exact = repo
            .page(&query(&[
                ("ocrNo", " ocr-abc-001 "),
                ("ocrNoMode", "EXACT"),
            ]))
            .unwrap();
        assert_eq!(exact.total_elements, 1);
        assert_eq!(exact.content[0].id, first);

        // CONTAINS。
        let contains = repo
            .page(&query(&[("ocrNo", "ABC"), ("ocrNoMode", "CONTAINS")]))
            .unwrap();
        assert_eq!(contains.total_elements, 3);

        // STARTS_WITH。
        let starts = repo
            .page(&query(&[
                ("ocrNo", "ocr-abc"),
                ("ocrNoMode", "STARTS_WITH"),
            ]))
            .unwrap();
        assert_eq!(starts.total_elements, 3);

        // MULTIPLE：中英文逗号、空白项与小写输入。
        let multiple = repo
            .page(&query(&[
                ("ocrNo", " OCR-ABC-001，xyz-003 , ,ocr-abc-004 "),
                ("ocrNoMode", "MULTIPLE"),
            ]))
            .unwrap();
        assert_eq!(multiple.total_elements, 3);
        let ids: Vec<i64> = multiple.content.iter().map(|log| log.id).collect();
        assert!(ids.contains(&first) && ids.contains(&third) && ids.contains(&fourth));

        // MULTIPLE 只有空白项：恒假。
        let empty_multiple = repo
            .page(&query(&[("ocrNo", " ,， "), ("ocrNoMode", "MULTIPLE")]))
            .unwrap();
        assert_eq!(empty_multiple.total_elements, 0);
        assert!(empty_multiple.content.is_empty());

        // 状态筛选与识别号组合（AND）。
        let failed = repo.page(&query(&[("status", " FAILED ")])).unwrap();
        assert_eq!(failed.total_elements, 2);
        let combined = repo
            .page(&query(&[
                ("status", "failed"),
                ("ocrNo", "abc"),
                ("ocrNoMode", "CONTAINS"),
            ]))
            .unwrap();
        assert_eq!(combined.total_elements, 2);
        let combined_success = repo
            .page(&query(&[
                ("status", "SUCCESS"),
                ("ocrNo", "abc"),
                ("ocrNoMode", "CONTAINS"),
            ]))
            .unwrap();
        assert_eq!(combined_success.total_elements, 1);
        assert_eq!(combined_success.content[0].id, first);

        // 未知状态与未知匹配方式均不参与过滤。
        let unknown_status = repo.page(&query(&[("status", "bogus")])).unwrap();
        assert_eq!(unknown_status.total_elements, 5);
        let unknown_mode = repo
            .page(&query(&[("ocrNo", "ocr-abc-001"), ("ocrNoMode", "bogus")]))
            .unwrap();
        assert_eq!(unknown_mode.total_elements, 5);

        // 兼容下划线筛选键。
        let compat = repo
            .page(&query(&[("ocr_no", "xyz"), ("ocr_no_mode", "CONTAINS")]))
            .unwrap();
        assert_eq!(compat.total_elements, 1);
        assert_eq!(compat.content[0].id, third);

        // 分页与页大小归一。
        let second_page = repo
            .page(&PageQuery::new(1, 2, None, BTreeMap::new()))
            .unwrap();
        assert_eq!(second_page.page_index, 1);
        assert_eq!(second_page.page_size, 2);
        assert_eq!(second_page.total_pages, 3);
        assert_eq!(
            second_page
                .content
                .iter()
                .map(|log| log.id)
                .collect::<Vec<_>>(),
            [third, second]
        );
        let zero_size = repo
            .page(&PageQuery::new(0, 0, None, BTreeMap::new()))
            .unwrap();
        assert_eq!(zero_size.page_size, 20);
        assert_eq!(zero_size.content.len(), 5);

        // 排序白名单：ocr_no 升序（SQLite NULL 最前）。
        let sorted = repo
            .page(&PageQuery::new(
                0,
                20,
                Some(SortSpec {
                    key: "ocr_no".to_owned(),
                    ascending: true,
                }),
                BTreeMap::new(),
            ))
            .unwrap();
        assert_eq!(sorted.content[0].id, fifth);
        assert_eq!(sorted.content[1].id, first);

        // 非法排序键回退默认次序。
        let fallback = repo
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
        assert_eq!(fallback.content[0].id, fifth);
        assert_eq!(fallback.content[4].id, first);

        // 路径存在性与按状态查询。
        assert!(repo.exists_by_image_path("/img/a.png").unwrap());
        assert!(!repo.exists_by_image_path("/img/missing.png").unwrap());
        let failed_logs = repo.find_by_status(LogStatus::Failed).unwrap();
        assert_eq!(
            failed_logs.iter().map(|log| log.id).collect::<Vec<_>>(),
            [second, fourth]
        );
        assert!(repo.find_by_status(LogStatus::Success).unwrap().len() == 3);

        // 按主键与最新记录查询。
        assert_eq!(repo.find_by_id(fifth).unwrap().unwrap().id, fifth);
        assert!(repo.find_by_id(i64::MAX).unwrap().is_none());
        assert_eq!(
            repo.find_first_by_order_by_id_desc().unwrap().unwrap().id,
            fifth
        );

        // 批量删除；空集合无操作。
        assert_eq!(repo.delete_by_ids(&[]).unwrap(), 0);
        assert_eq!(repo.delete_by_ids(&[first, second]).unwrap(), 2);
        assert!(repo.find_by_id(first).unwrap().is_none());
        assert!(repo.find_by_id(second).unwrap().is_none());
        assert_eq!(repo.page(&PageQuery::default()).unwrap().total_elements, 3);

        drop(conn);
        cleanup(&dir);
    }

    #[test]
    fn should_find_by_ocr_no_and_mark_printed_idempotently() {
        let (dir, conn) = setup_connection();
        let repo = OcrLogRepo(&conn);
        let first = repo
            .insert(
                &new_log(
                    Some("OCR-1"),
                    Some("/img/a.png"),
                    LogStatus::Success,
                    Some("首次"),
                ),
                "alice",
            )
            .unwrap();
        let second = repo
            .insert(
                &new_log(Some("OCR-1"), Some("/img/b.png"), LogStatus::Failed, None),
                "bob",
            )
            .unwrap();

        // 重复识别号：取 id 最大（最新）一条。
        let found = repo.find_by_ocr_no("OCR-1").unwrap().unwrap();
        assert_eq!(found.id, second);
        assert_eq!(found.status, LogStatus::Failed);
        assert_eq!(found.created_by, "bob");
        assert!(repo.find_by_ocr_no("OCR-X").unwrap().is_none());

        // 条件回写：首次更新两条未打印记录，再次更新为 0 行且不覆盖首次时间。
        assert_eq!(
            repo.mark_printed_by_ocr_no("OCR-1", "2026-01-02 00:00:00")
                .unwrap(),
            2
        );
        assert_eq!(
            repo.find_by_id(first)
                .unwrap()
                .unwrap()
                .printed_at
                .as_deref(),
            Some("2026-01-02 00:00:00")
        );
        assert_eq!(
            repo.find_by_id(second)
                .unwrap()
                .unwrap()
                .printed_at
                .as_deref(),
            Some("2026-01-02 00:00:00")
        );
        assert_eq!(
            repo.mark_printed_by_ocr_no("OCR-1", "2026-01-03 00:00:00")
                .unwrap(),
            0
        );
        assert_eq!(
            repo.find_by_ocr_no("OCR-1")
                .unwrap()
                .unwrap()
                .printed_at
                .as_deref(),
            Some("2026-01-02 00:00:00")
        );
        assert_eq!(
            repo.mark_printed_by_ocr_no("OCR-X", "2026-01-02 00:00:00")
                .unwrap(),
            0
        );

        drop(conn);
        cleanup(&dir);
    }
}
