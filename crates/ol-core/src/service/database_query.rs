//! 数据库查询服务：读取 SQLite 元数据（业务表清单与列信息）。
//!
//! 核心逻辑：表清单仅暴露非 `sqlite_%` 且非 `schema_migrations` 的用户表，按名称升序；
//! 列查询先用同一表清单校验表名（精确相等）以拒绝未知或注入式表名，再将表名中的
//! 双引号双写转义后执行 `PRAGMA table_info`，按 NOT NULL/主键规则映射为界面展示文本。

use r2d2::PooledConnection;
use r2d2_sqlite::SqliteConnectionManager;

use crate::db::{DbError, DbPool, classify_sqlite};
use crate::error::AppError;

/// 数据表元信息：表名与备注（当前恒为空串）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableInfo {
    /// 表名。
    pub name: String,
    /// 表备注；SQLite 无原生表注释，恒为空串。
    pub remark: String,
}

/// 列元信息：按界面展示口径映射的列名、类型、可空性、主键、默认值与备注。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnInfo {
    /// 列名。
    pub name: String,
    /// 列声明类型（PRAGMA 原样，不拼长度或改写）。
    pub data_type: String,
    /// 可空性展示文本：`NOT NULL` 或 `NULL`。
    pub nullable: String,
    /// 主键标记：`PK` 或空串。
    pub primary_key: String,
    /// 默认值表达式（PRAGMA 原样）；无默认值为空串。
    pub default_value: String,
    /// 列备注；SQLite 无原生列注释，恒为空串。
    pub remark: String,
}

/// 数据库查询服务，借连接池按需取得数据库连接。
pub struct DatabaseQueryService {
    /// SQLCipher 连接池。
    pool: DbPool,
}

impl DatabaseQueryService {
    /// 创建数据库查询服务。
    ///
    /// 形参 `pool`：已迁移的 SQLCipher 连接池。
    pub fn new(pool: DbPool) -> Self {
        Self { pool }
    }

    /// 查询用户表清单：排除 `sqlite_%` 与 `schema_migrations`，按名称升序。
    pub fn list_tables(&self) -> Result<Vec<TableInfo>, AppError> {
        let conn = self.connection()?;
        let mut statement = conn
            .prepare(
                "SELECT name FROM sqlite_master \
                 WHERE type = 'table' AND name NOT LIKE 'sqlite_%' \
                 AND name <> 'schema_migrations' ORDER BY name",
            )
            .map_err(classify_sqlite)?;
        let rows = statement
            .query_map([], |row| {
                Ok(TableInfo {
                    name: row.get(0)?,
                    // SQLite 不保存表注释，备注固定为空串。
                    remark: String::new(),
                })
            })
            .map_err(classify_sqlite)?;
        Ok(rows
            .collect::<Result<Vec<_>, _>>()
            .map_err(classify_sqlite)?)
    }

    /// 查询指定表的列元信息；表名不在用户表清单中时返回空列表。
    ///
    /// 形参 `table`：目标表名（精确匹配用户表清单）。
    pub fn list_columns(&self, table: &str) -> Result<Vec<ColumnInfo>, AppError> {
        // 仅允许查询用户表清单中的既有表，未知或注入式表名直接返回空且不触达 SQL。
        if !self.list_tables()?.iter().any(|info| info.name == table) {
            return Ok(Vec::new());
        }
        let conn = self.connection()?;
        // 表名无法作为绑定参数，采用双引号标识符并双写内部双引号转义。
        let sql = format!("PRAGMA table_info(\"{}\")", table.replace('"', "\"\""));
        let mut statement = conn.prepare(&sql).map_err(classify_sqlite)?;
        let rows = statement
            .query_map([], |row| {
                let data_type: String = row.get(2)?;
                let notnull: i64 = row.get(3)?;
                let default_value: Option<String> = row.get(4)?;
                let pk: i64 = row.get(5)?;
                Ok(ColumnInfo {
                    name: row.get(1)?,
                    data_type,
                    // 非空约束或主键列均展示为 NOT NULL。
                    nullable: if notnull != 0 || pk > 0 {
                        "NOT NULL".to_owned()
                    } else {
                        "NULL".to_owned()
                    },
                    primary_key: if pk > 0 {
                        "PK".to_owned()
                    } else {
                        String::new()
                    },
                    default_value: default_value.unwrap_or_default(),
                    // SQLite 不保存列注释，备注固定为空串。
                    remark: String::new(),
                })
            })
            .map_err(classify_sqlite)?;
        Ok(rows
            .collect::<Result<Vec<_>, _>>()
            .map_err(classify_sqlite)?)
    }

    /// 从连接池取得连接；池等待超时等故障收敛为内部错误。
    fn connection(&self) -> Result<PooledConnection<SqliteConnectionManager>, AppError> {
        self.pool
            .get()
            .map_err(|error| AppError::from(DbError::Pool(error.to_string())))
    }
}

#[cfg(test)]
mod tests {
    use super::{DatabaseQueryService, TableInfo};
    use crate::service::test_support::{cleanup, setup_database};

    /// 迁移内置的 11 张业务表（不含 `schema_migrations`）。
    const BUSINESS_TABLES: [&str; 11] = [
        "license_info",
        "ocr_label_field",
        "ocr_label_sup",
        "ocr_label_sup_mtrl",
        "ocr_label_tpl",
        "ocr_label_tpl_rule",
        "ocr_label_tpl_sup",
        "ocr_log",
        "printer_tpl",
        "system_config",
        "users",
    ];

    #[test]
    fn should_list_user_tables_filtering_sqlite_and_migrations() {
        let (dir, pool) = setup_database();
        {
            let conn = pool.get().unwrap();
            conn.execute_batch("CREATE TABLE custom_probe (id INTEGER PRIMARY KEY);")
                .unwrap();
        }
        let service = DatabaseQueryService::new(pool.clone());
        let tables = service.list_tables().unwrap();

        let mut expected_names: Vec<String> = BUSINESS_TABLES
            .iter()
            .map(|name| (*name).to_owned())
            .collect();
        expected_names.push("custom_probe".to_owned());
        expected_names.sort();
        let expected: Vec<TableInfo> = expected_names
            .into_iter()
            .map(|name| TableInfo {
                name,
                remark: String::new(),
            })
            .collect();
        assert_eq!(tables, expected);
        assert!(
            tables.iter().all(
                |table| !table.name.starts_with("sqlite_") && table.name != "schema_migrations"
            )
        );
        assert!(tables.iter().all(|table| table.remark.is_empty()));

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_map_columns_with_pragma_rules() {
        let (dir, pool) = setup_database();
        {
            let conn = pool.get().unwrap();
            conn.execute_batch(
                "CREATE TABLE custom_types (\
                     id INTEGER PRIMARY KEY, \
                     label VARCHAR(50), \
                     note TEXT DEFAULT 'x'\
                 );",
            )
            .unwrap();
        }
        let service = DatabaseQueryService::new(pool.clone());

        let columns = service.list_columns("users").unwrap();
        // 列顺序保持 PRAGMA 的 cid 顺序。
        assert_eq!(
            columns.first().map(|column| column.name.as_str()),
            Some("id")
        );

        let id = columns
            .iter()
            .find(|column| column.name == "id")
            .expect("users 表应包含 id 列");
        assert_eq!(id.data_type, "INTEGER");
        assert_eq!(id.nullable, "NOT NULL");
        assert_eq!(id.primary_key, "PK");
        assert_eq!(id.default_value, "");

        let role = columns
            .iter()
            .find(|column| column.name == "role")
            .expect("users 表应包含 role 列");
        assert_eq!(role.data_type, "TEXT");
        assert_eq!(role.nullable, "NOT NULL");
        assert_eq!(role.primary_key, "");
        assert_eq!(role.default_value, "'OPERATOR'");

        let remark = columns
            .iter()
            .find(|column| column.name == "remark")
            .expect("users 表应包含 remark 列");
        assert_eq!(remark.nullable, "NULL");
        assert_eq!(remark.primary_key, "");
        assert_eq!(remark.default_value, "");

        let login_time = columns
            .iter()
            .find(|column| column.name == "login_time")
            .expect("users 表应包含 login_time 列");
        assert_eq!(login_time.nullable, "NULL");

        assert!(columns.iter().all(|column| column.remark.is_empty()));

        // 自建 VARCHAR(50) 验证类型原样保留，不拼长度或改写。
        let custom = service.list_columns("custom_types").unwrap();
        let label = custom
            .iter()
            .find(|column| column.name == "label")
            .expect("custom_types 表应包含 label 列");
        assert_eq!(label.data_type, "VARCHAR(50)");
        assert_eq!(label.nullable, "NULL");
        assert_eq!(label.primary_key, "");
        assert_eq!(label.default_value, "");
        let note = custom
            .iter()
            .find(|column| column.name == "note")
            .expect("custom_types 表应包含 note 列");
        assert_eq!(note.default_value, "'x'");
        assert!(custom.iter().all(|column| column.remark.is_empty()));

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_return_empty_columns_for_unknown_or_unsafe_table_name() {
        let (dir, pool) = setup_database();
        let service = DatabaseQueryService::new(pool.clone());

        assert!(service.list_columns("no_such_table").unwrap().is_empty());
        assert!(
            service
                .list_columns("users\"; DROP TABLE users; --")
                .unwrap()
                .is_empty()
        );

        // 恶意表名不得改动数据库：users 表及其列仍可正常查询。
        let columns = service.list_columns("users").unwrap();
        assert!(columns.iter().any(|column| column.name == "username"));
        assert!(
            service
                .list_tables()
                .unwrap()
                .iter()
                .any(|table| table.name == "users")
        );

        // 表名含双引号时经双写转义后仍可正确查询列信息。
        {
            let conn = pool.get().unwrap();
            conn.execute_batch("CREATE TABLE \"quoted\"\"name\" (id INTEGER PRIMARY KEY);")
                .unwrap();
        }
        let quoted = service.list_columns("quoted\"name").unwrap();
        assert_eq!(quoted.len(), 1);
        assert_eq!(quoted[0].name, "id");

        drop(service);
        drop(pool);
        cleanup(&dir);
    }
}
