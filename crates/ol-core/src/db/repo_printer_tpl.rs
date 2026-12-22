//! 打印模板仓储：打印模板下拉选项查询。
//!
//! 核心逻辑：只读 `printer_tpl` 的主键与名称，按主键升序返回选项列表。

use rusqlite::{Connection, Row};

use super::{DbError, classify_sqlite};
use crate::model::PrinterTplOption;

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

#[cfg(test)]
mod tests {
    use rusqlite::params;

    use crate::db::test_support::{cleanup, setup_connection};
    use crate::model::PrinterTplOption;

    use super::PrinterTplRepo;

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
}
