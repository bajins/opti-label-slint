//! 打印模板仓储：下拉选项、完整读取、分页与增删改。
//!
//! 核心逻辑：单表 `printer_tpl` 的读写；分页忽略筛选条件，排序按白名单映射列名，
//! 非法键回退 `updated_at DESC, id DESC`；读取时 `engine_type` 无法识别映射为
//! `None`，不让整页查询失败；写入审计人取当前线程审计人（未设置时为 `system`）。

use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};

use super::{DbError, classify_sqlite, in_placeholders, now_timestamp, order_by_clause};
use crate::audit;
use crate::model::{PrinterTpl, PrinterTplOption, PrtToolType};
use crate::paging::{PageQuery, PageResult, effective_page_size};

/// 打印模板表查询列清单。
const TEMPLATE_COLUMNS: &str = "id, name, engine_type, paper_width, paper_height, \
                                template_content, remark, created_by, created_at, \
                                updated_by, updated_at";

/// 打印模板分页排序白名单：排序键到列表达式。
const TEMPLATE_SORT_COLUMNS: &[(&str, &str)] = &[
    ("name", "name"),
    ("engine_type", "engine_type"),
    ("paper_width", "paper_width"),
    ("paper_height", "paper_height"),
    ("remark", "remark"),
    ("created_by", "created_by"),
    ("created_at", "created_at"),
    ("updated_by", "updated_by"),
    ("updated_at", "updated_at"),
];

/// 新建打印模板的写入数据；审计列由仓储按当前线程审计人写入。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewPrinterTpl {
    /// 模板名称。
    pub name: String,
    /// 打印引擎类型。
    pub engine_type: PrtToolType,
    /// 纸张宽度（mm）。
    pub paper_width: Option<i32>,
    /// 纸张高度（mm）。
    pub paper_height: Option<i32>,
    /// 模板内容：OPTI_LABEL 为 PrintPanel JSON，其他引擎为模板文件路径。
    pub template_content: Option<String>,
    /// 备注。
    pub remark: Option<String>,
}

/// 打印模板表仓储，借用已解锁的数据库连接。
pub struct PrinterTplRepo<'a>(pub &'a Connection);

impl PrinterTplRepo<'_> {
    /// 列出全部打印模板选项，按主键升序。
    pub fn list_options(&self) -> Result<Vec<PrinterTplOption>, DbError> {
        let mut stmt = self
            .0
            .prepare("SELECT id, name FROM printer_tpl ORDER BY id ASC")
            .map_err(classify_sqlite)?;
        let rows = stmt.query_map([], read_option).map_err(classify_sqlite)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(classify_sqlite)
    }

    /// 查询全部打印模板，按主键升序。
    pub fn list_all(&self) -> Result<Vec<PrinterTpl>, DbError> {
        let sql = format!("SELECT {TEMPLATE_COLUMNS} FROM printer_tpl ORDER BY id ASC");
        let mut stmt = self.0.prepare(&sql).map_err(classify_sqlite)?;
        let rows = stmt.query_map([], read_template).map_err(classify_sqlite)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(classify_sqlite)
    }

    /// 按主键查询打印模板；不存在时返回 `None`。
    ///
    /// 形参 `id`：打印模板主键。
    pub fn find_by_id(&self, id: i64) -> Result<Option<PrinterTpl>, DbError> {
        let sql = format!("SELECT {TEMPLATE_COLUMNS} FROM printer_tpl WHERE id = ?1");
        self.0
            .query_row(&sql, [id], read_template)
            .optional()
            .map_err(classify_sqlite)
    }

    /// 按引擎类型查询打印模板，按主键升序。
    ///
    /// 形参 `engine_type`：目标打印引擎类型。
    pub fn find_by_engine_type(
        &self,
        engine_type: PrtToolType,
    ) -> Result<Vec<PrinterTpl>, DbError> {
        let sql = format!(
            "SELECT {TEMPLATE_COLUMNS} FROM printer_tpl WHERE engine_type = ?1 ORDER BY id ASC"
        );
        let mut stmt = self.0.prepare(&sql).map_err(classify_sqlite)?;
        let rows = stmt
            .query_map([engine_type.as_str()], read_template)
            .map_err(classify_sqlite)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(classify_sqlite)
    }

    /// 分页查询打印模板；忽略 `filters`，按白名单排序，非法键回退 `updated_at DESC, id DESC`。
    ///
    /// 形参 `query`：分页、排序与筛选参数。
    pub fn page(&self, query: &PageQuery) -> Result<PageResult<PrinterTpl>, DbError> {
        let page_size = effective_page_size(query.page_size);
        let offset = i64::from(query.page_index) * i64::from(page_size);
        let total: i64 = self
            .0
            .query_row("SELECT COUNT(*) FROM printer_tpl", [], |row| row.get(0))
            .map_err(classify_sqlite)?;
        let order = order_by_clause(
            query.sort.as_ref(),
            TEMPLATE_SORT_COLUMNS,
            "updated_at",
            "id",
        );
        let sql = format!(
            "SELECT {TEMPLATE_COLUMNS} FROM printer_tpl \
             ORDER BY {order} LIMIT ?1 OFFSET ?2"
        );
        let mut stmt = self.0.prepare(&sql).map_err(classify_sqlite)?;
        let rows = stmt
            .query_map(params![i64::from(page_size), offset], read_template)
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

    /// 新增打印模板并返回自增主键；审计人取当前线程审计人。
    ///
    /// 形参 `tpl`：待写入的新建打印模板数据。
    pub fn insert(&self, tpl: &NewPrinterTpl) -> Result<i64, DbError> {
        let now = now_timestamp();
        // 审计人取当前线程上下文：界面线程为登录用户，后台任务由调用方通过 with_actor 传入。
        let actor = audit::current_actor();
        self.0
            .execute(
                "INSERT INTO printer_tpl \
                 (name, engine_type, paper_width, paper_height, template_content, remark, \
                  created_by, created_at, updated_by, updated_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?7, ?8)",
                params![
                    tpl.name,
                    tpl.engine_type.as_str(),
                    tpl.paper_width,
                    tpl.paper_height,
                    tpl.template_content,
                    tpl.remark,
                    actor,
                    now
                ],
            )
            .map_err(classify_sqlite)?;
        Ok(self.0.last_insert_rowid())
    }

    /// 更新打印模板业务列与更新审计列；创建审计列保持不变，返回受影响行数。
    ///
    /// 引擎类型为 `None` 时拒绝更新（库列为 NOT NULL，避免写入非法值）。
    ///
    /// 形参 `tpl`：含主键的待更新打印模板实体。
    pub fn update(&self, tpl: &PrinterTpl) -> Result<usize, DbError> {
        let Some(engine_type) = tpl.engine_type else {
            return Err(DbError::Sqlite("打印模板缺少引擎类型".to_owned()));
        };
        let now = now_timestamp();
        let actor = audit::current_actor();
        self.0
            .execute(
                "UPDATE printer_tpl SET name = ?1, engine_type = ?2, paper_width = ?3, \
                 paper_height = ?4, template_content = ?5, remark = ?6, updated_by = ?7, \
                 updated_at = ?8 WHERE id = ?9",
                params![
                    tpl.name,
                    engine_type.as_str(),
                    tpl.paper_width,
                    tpl.paper_height,
                    tpl.template_content,
                    tpl.remark,
                    actor,
                    now,
                    tpl.id
                ],
            )
            .map_err(classify_sqlite)
    }

    /// 按主键批量删除打印模板；空集合返回 0，返回实际删除行数。
    ///
    /// 形参 `ids`：待删除的打印模板主键列表。
    pub fn delete_by_ids(&self, ids: &[i64]) -> Result<usize, DbError> {
        if ids.is_empty() {
            return Ok(0);
        }
        let placeholders = in_placeholders(ids.len());
        let sql = format!("DELETE FROM printer_tpl WHERE id IN ({placeholders})");
        self.0
            .execute(&sql, params_from_iter(ids.iter()))
            .map_err(classify_sqlite)
    }
}

/// 将查询行映射为打印模板下拉选项。
///
/// 形参 `row`：rusqlite 查询结果行。
fn read_option(row: &Row<'_>) -> rusqlite::Result<PrinterTplOption> {
    Ok(PrinterTplOption {
        id: row.get(0)?,
        name: row.get(1)?,
    })
}

/// 将查询行映射为打印模板实体；无法识别的引擎名映射为 `None`。
///
/// 形参 `row`：rusqlite 查询结果行。
fn read_template(row: &Row<'_>) -> rusqlite::Result<PrinterTpl> {
    let engine_type: Option<String> = row.get(2)?;
    Ok(PrinterTpl {
        id: row.get(0)?,
        name: row.get(1)?,
        engine_type: engine_type.as_deref().and_then(PrtToolType::from_name),
        paper_width: row.get(3)?,
        paper_height: row.get(4)?,
        template_content: row.get(5)?,
        remark: row.get(6)?,
        created_by: row.get(7)?,
        created_at: row.get(8)?,
        updated_by: row.get(9)?,
        updated_at: row.get(10)?,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use rusqlite::{Connection, params};

    use crate::audit;
    use crate::db::test_support::{cleanup, setup_connection};
    use crate::model::{PrinterTplOption, PrtToolType};
    use crate::paging::{PageQuery, SortSpec};

    use super::{NewPrinterTpl, PrinterTplRepo};

    /// 构造默认的新建打印模板写入数据。
    ///
    /// 形参 `name`：模板名称；
    /// 形参 `engine_type`：打印引擎类型。
    fn new_template(name: &str, engine_type: PrtToolType) -> NewPrinterTpl {
        NewPrinterTpl {
            name: name.to_owned(),
            engine_type,
            paper_width: Some(100),
            paper_height: Some(150),
            template_content: Some("C:\\templates\\a.btw".to_owned()),
            remark: Some("备注".to_owned()),
        }
    }

    /// 直接插入一条打印模板测试数据并返回主键。
    ///
    /// 形参 `conn`：测试连接；
    /// 形参 `name`：模板名称；
    /// 形参 `engine_type`：引擎类型存储文本；
    /// 形参 `updated_at`：更新时间文本。
    fn insert_template(conn: &Connection, name: &str, engine_type: &str, updated_at: &str) -> i64 {
        conn.execute(
            "INSERT INTO printer_tpl \
             (name, engine_type, paper_width, paper_height, template_content, remark, \
              created_by, created_at, updated_by, updated_at) \
             VALUES (?1, ?2, 100, 150, 'c', 'r', 'alice', ?3, 'alice', ?3)",
            params![name, engine_type, updated_at],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    #[test]
    fn should_list_printer_template_options() {
        let (dir, conn) = setup_connection();
        let repo = PrinterTplRepo(&conn);
        assert!(repo.list_options().unwrap().is_empty());

        conn.execute(
            "INSERT INTO printer_tpl \
             (name, engine_type, created_by, created_at, updated_by, updated_at) \
             VALUES (?1, 'ZPL', 'alice', ?2, 'alice', ?2)",
            params!["Zebra", "2026-01-01 00:00:00"],
        )
        .unwrap();
        let first_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO printer_tpl \
             (name, engine_type, created_by, created_at, updated_by, updated_at) \
             VALUES (?1, 'ZPL', 'alice', ?2, 'alice', ?2)",
            params!["Alpha", "2026-01-01 00:00:00"],
        )
        .unwrap();
        let second_id = conn.last_insert_rowid();

        let options = repo.list_options().unwrap();
        assert_eq!(
            options,
            vec![
                PrinterTplOption {
                    id: first_id,
                    name: "Zebra".to_owned(),
                },
                PrinterTplOption {
                    id: second_id,
                    name: "Alpha".to_owned(),
                },
            ]
        );

        drop(conn);
        cleanup(&dir);
    }

    #[test]
    fn should_crud_printer_templates_with_audit() {
        let (dir, conn) = setup_connection();
        let repo = PrinterTplRepo(&conn);
        assert!(repo.list_all().unwrap().is_empty());
        assert!(repo.find_by_id(1).unwrap().is_none());

        let new = new_template("Zebra", PrtToolType::Zpl);
        let id = audit::with_actor("alice", || repo.insert(&new)).unwrap();
        assert!(id > 0);
        let inserted = repo.find_by_id(id).unwrap().unwrap();
        assert_eq!(inserted.id, id);
        assert_eq!(inserted.name, "Zebra");
        assert_eq!(inserted.engine_type, Some(PrtToolType::Zpl));
        assert_eq!(inserted.paper_width, Some(100));
        assert_eq!(inserted.paper_height, Some(150));
        assert_eq!(
            inserted.template_content.as_deref(),
            Some("C:\\templates\\a.btw")
        );
        assert_eq!(inserted.remark.as_deref(), Some("备注"));
        assert_eq!(inserted.created_by, "alice");
        assert_eq!(inserted.updated_by, "alice");
        assert_eq!(inserted.created_at, inserted.updated_at);
        assert!(!inserted.created_at.is_empty());
        let created_at = inserted.created_at.clone();

        // 固定旧更新时间，便于验证更新会刷新 updated_at 且保留 created_at。
        conn.execute(
            "UPDATE printer_tpl SET updated_at = '2000-01-01 00:00:00' WHERE id = ?1",
            [id],
        )
        .unwrap();

        let mut updated = inserted.clone();
        updated.name = "Zebra 2".to_owned();
        updated.engine_type = Some(PrtToolType::Tspl);
        updated.paper_width = None;
        updated.paper_height = Some(80);
        updated.template_content = None;
        updated.remark = None;
        let affected = audit::with_actor("bob", || repo.update(&updated)).unwrap();
        assert_eq!(affected, 1);
        let reloaded = repo.find_by_id(id).unwrap().unwrap();
        assert_eq!(reloaded.name, "Zebra 2");
        assert_eq!(reloaded.engine_type, Some(PrtToolType::Tspl));
        assert_eq!(reloaded.paper_width, None);
        assert_eq!(reloaded.paper_height, Some(80));
        assert_eq!(reloaded.template_content, None);
        assert_eq!(reloaded.remark, None);
        assert_eq!(reloaded.created_by, "alice");
        assert_eq!(reloaded.created_at, created_at);
        assert_eq!(reloaded.updated_by, "bob");
        assert_ne!(reloaded.updated_at, "2000-01-01 00:00:00");

        // 库中未知引擎名映射为 None，不影响读取与列表查询。
        let legacy_id = insert_template(&conn, "Legacy", "UNKNOWN_ENGINE", "2026-01-01 00:00:00");
        let legacy = repo.find_by_id(legacy_id).unwrap().unwrap();
        assert_eq!(legacy.engine_type, None);
        assert_eq!(repo.list_all().unwrap().len(), 2);

        // 缺少引擎类型的实体拒绝写回，避免覆盖为非法值。
        let mut invalid = reloaded;
        invalid.engine_type = None;
        assert!(repo.update(&invalid).is_err());
        assert_eq!(
            repo.find_by_id(id).unwrap().unwrap().engine_type,
            Some(PrtToolType::Tspl)
        );

        assert_eq!(repo.delete_by_ids(&[]).unwrap(), 0);
        assert_eq!(repo.delete_by_ids(&[id]).unwrap(), 1);
        assert!(repo.find_by_id(id).unwrap().is_none());
        assert_eq!(repo.delete_by_ids(&[id, legacy_id]).unwrap(), 1);
        assert!(repo.list_all().unwrap().is_empty());

        drop(conn);
        cleanup(&dir);
    }

    #[test]
    fn should_page_templates_default_updated_desc_and_sort() {
        let (dir, conn) = setup_connection();
        let repo = PrinterTplRepo(&conn);
        insert_template(&conn, "Alpha", "ZPL", "2026-01-02 00:00:00");
        insert_template(&conn, "Beta", "TSPL", "2026-01-03 00:00:00");
        insert_template(&conn, "Gamma", "ZPL", "2026-01-03 00:00:00");
        insert_template(&conn, "Delta", "EPL", "2026-01-01 00:00:00");

        // 默认 updated_at DESC，同值按 id DESC。
        let default_page = repo.page(&PageQuery::default()).unwrap();
        let names: Vec<&str> = default_page
            .content
            .iter()
            .map(|tpl| tpl.name.as_str())
            .collect();
        assert_eq!(names, ["Gamma", "Beta", "Alpha", "Delta"]);
        assert_eq!(default_page.total_elements, 4);
        assert_eq!(default_page.total_pages, 1);
        assert_eq!(default_page.page_index, 0);
        assert_eq!(default_page.page_size, 20);

        // 分页取第二页。
        let second_page = repo
            .page(&PageQuery::new(1, 2, None, BTreeMap::new()))
            .unwrap();
        let second_names: Vec<&str> = second_page
            .content
            .iter()
            .map(|tpl| tpl.name.as_str())
            .collect();
        assert_eq!(second_names, ["Alpha", "Delta"]);
        assert_eq!(second_page.total_elements, 4);
        assert_eq!(second_page.total_pages, 2);
        assert_eq!(second_page.page_index, 1);
        assert_eq!(second_page.page_size, 2);

        // 白名单按名称升序/降序，且忽略筛选条件。
        let asc = repo
            .page(&PageQuery::new(
                0,
                20,
                Some(SortSpec {
                    key: "name".to_owned(),
                    ascending: true,
                }),
                BTreeMap::from([("keyword".to_owned(), "not-exist".to_owned())]),
            ))
            .unwrap();
        let asc_names: Vec<&str> = asc.content.iter().map(|tpl| tpl.name.as_str()).collect();
        assert_eq!(asc_names, ["Alpha", "Beta", "Delta", "Gamma"]);
        assert_eq!(asc.total_elements, 4);

        let desc = repo
            .page(&PageQuery::new(
                0,
                20,
                Some(SortSpec {
                    key: "name".to_owned(),
                    ascending: false,
                }),
                BTreeMap::new(),
            ))
            .unwrap();
        let desc_names: Vec<&str> = desc.content.iter().map(|tpl| tpl.name.as_str()).collect();
        assert_eq!(desc_names, ["Gamma", "Delta", "Beta", "Alpha"]);

        // 按引擎类型升序，同值按 id DESC。
        let by_engine = repo
            .page(&PageQuery::new(
                0,
                20,
                Some(SortSpec {
                    key: "engine_type".to_owned(),
                    ascending: true,
                }),
                BTreeMap::new(),
            ))
            .unwrap();
        let engine_names: Vec<&str> = by_engine
            .content
            .iter()
            .map(|tpl| tpl.name.as_str())
            .collect();
        assert_eq!(engine_names, ["Delta", "Beta", "Gamma", "Alpha"]);

        // 非法排序键回退默认排序。
        let fallback = repo
            .page(&PageQuery::new(
                0,
                20,
                Some(SortSpec {
                    key: "missing".to_owned(),
                    ascending: true,
                }),
                BTreeMap::new(),
            ))
            .unwrap();
        let fallback_names: Vec<&str> = fallback
            .content
            .iter()
            .map(|tpl| tpl.name.as_str())
            .collect();
        assert_eq!(fallback_names, ["Gamma", "Beta", "Alpha", "Delta"]);

        drop(conn);
        cleanup(&dir);
    }

    #[test]
    fn should_find_by_engine_type_and_list_options() {
        let (dir, conn) = setup_connection();
        let repo = PrinterTplRepo(&conn);
        let first_id = insert_template(&conn, "Zebra", "ZPL", "2026-01-01 00:00:00");
        let second_id = insert_template(&conn, "TSC", "TSPL", "2026-01-01 00:00:00");
        let third_id = insert_template(&conn, "Zebra 2", "ZPL", "2026-01-01 00:00:00");
        let legacy_id = insert_template(&conn, "Legacy", "OLD", "2026-01-01 00:00:00");

        let zpl = repo.find_by_engine_type(PrtToolType::Zpl).unwrap();
        let zpl_ids: Vec<i64> = zpl.iter().map(|tpl| tpl.id).collect();
        let zpl_names: Vec<&str> = zpl.iter().map(|tpl| tpl.name.as_str()).collect();
        assert_eq!(zpl_ids, [first_id, third_id]);
        assert_eq!(zpl_names, ["Zebra", "Zebra 2"]);
        assert!(
            zpl.iter()
                .all(|tpl| tpl.engine_type == Some(PrtToolType::Zpl))
        );

        let tspl = repo.find_by_engine_type(PrtToolType::Tspl).unwrap();
        assert_eq!(tspl.len(), 1);
        assert_eq!(tspl[0].id, second_id);
        assert!(
            repo.find_by_engine_type(PrtToolType::Epl)
                .unwrap()
                .is_empty()
        );

        // 下拉选项保持既有行为：按主键升序，未知引擎行仍可见。
        assert_eq!(
            repo.list_options().unwrap(),
            vec![
                PrinterTplOption {
                    id: first_id,
                    name: "Zebra".to_owned(),
                },
                PrinterTplOption {
                    id: second_id,
                    name: "TSC".to_owned(),
                },
                PrinterTplOption {
                    id: third_id,
                    name: "Zebra 2".to_owned(),
                },
                PrinterTplOption {
                    id: legacy_id,
                    name: "Legacy".to_owned(),
                },
            ]
        );

        drop(conn);
        cleanup(&dir);
    }
}
