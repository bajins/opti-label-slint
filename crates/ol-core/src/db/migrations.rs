//! 数据库结构迁移：版本表、版本 1 建表、版本 2 文本长度触发器与目标字段种子。
//!
//! 核心逻辑：以 `schema_migrations.version` 为唯一版本源，逐版本在事务内执行 DDL，
//! 成功后记录版本与应用时间。版本 1 按数据契约创建 11 张业务表（统一
//! BaseEntity 审计列、唯一约束、外键级联）；版本 2 为各表受限文本列安装
//! INSERT/UPDATE 触发器，超长写入以 `TEXT_TOO_LONG:<表>.<列>` 中止；每次启动都会
//! 在事务内按编码补齐缺失的 6 条目标字段种子，不覆盖已有字段的名称与启用状态。

use rusqlite::{Connection, Transaction, params};

use super::{DbError, classify_sqlite, now_timestamp};

/// 当前支持的最高迁移版本。
const LATEST_VERSION: i64 = 2;

/// 迁移版本表 DDL，先于业务版本创建以支持幂等检查。
const CREATE_MIGRATIONS_TABLE: &str = "
CREATE TABLE IF NOT EXISTS schema_migrations (
    version INTEGER PRIMARY KEY,
    applied_at TEXT NOT NULL
);";

/// 版本 1：11 张业务表，统一含 BaseEntity 六列（id/remark/created_by/created_at/
/// updated_by/updated_at），布尔列以 INTEGER 存储（1=启用），时间戳以 TEXT 存储。
pub(crate) const MIGRATION_V1: &str = "
CREATE TABLE IF NOT EXISTS users (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    remark TEXT,
    created_by TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_by TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    username TEXT NOT NULL UNIQUE,
    password_hash TEXT NOT NULL,
    role TEXT NOT NULL DEFAULT 'OPERATOR',
    enabled INTEGER NOT NULL DEFAULT 1,
    login_time TEXT
);

CREATE TABLE IF NOT EXISTS ocr_label_tpl (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    remark TEXT,
    created_by TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_by TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    code TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL,
    image_path TEXT,
    priority INTEGER NOT NULL DEFAULT 0,
    enabled INTEGER NOT NULL DEFAULT 1,
    ocr_match_rule TEXT,
    qrcode_match_rule TEXT,
    qrcode_content_sanitize INTEGER
);

CREATE TABLE IF NOT EXISTS ocr_label_sup (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    remark TEXT,
    created_by TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_by TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    code TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1
);

CREATE TABLE IF NOT EXISTS ocr_label_tpl_rule (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    remark TEXT,
    created_by TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_by TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    template_id INTEGER NOT NULL,
    target_field TEXT NOT NULL,
    ocr_expression TEXT,
    escape_expression TEXT,
    qrcode_expression TEXT,
    enabled INTEGER NOT NULL DEFAULT 1,
    CONSTRAINT uk_ocr_label_tpl_rule_tpl_target UNIQUE (template_id, target_field),
    CONSTRAINT fk_ocr_label_tpl_rule_tpl FOREIGN KEY (template_id)
        REFERENCES ocr_label_tpl (id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS ocr_label_tpl_sup (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    remark TEXT,
    created_by TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_by TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    template_id INTEGER NOT NULL,
    sup_id INTEGER NOT NULL,
    priority INTEGER,
    identifier TEXT,
    feature_rule TEXT,
    CONSTRAINT uk_ocr_label_tpl_sup_tpl_sup UNIQUE (template_id, sup_id),
    CONSTRAINT fk_ocr_label_tpl_sup_tpl FOREIGN KEY (template_id)
        REFERENCES ocr_label_tpl (id) ON DELETE CASCADE,
    CONSTRAINT fk_ocr_label_tpl_sup_sup FOREIGN KEY (sup_id)
        REFERENCES ocr_label_sup (id)
);

CREATE TABLE IF NOT EXISTS ocr_label_sup_mtrl (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    remark TEXT,
    created_by TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_by TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    sup_id INTEGER NOT NULL,
    sup_mtrl_code TEXT NOT NULL,
    mtrl_code TEXT NOT NULL,
    CONSTRAINT uk_ocr_label_sup_mtrl_sup_code UNIQUE (sup_id, sup_mtrl_code),
    CONSTRAINT fk_ocr_label_sup_mtrl_sup FOREIGN KEY (sup_id)
        REFERENCES ocr_label_sup (id)
);

CREATE TABLE IF NOT EXISTS ocr_label_field (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    remark TEXT,
    created_by TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_by TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    field_code TEXT NOT NULL UNIQUE,
    field_name TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1
);

CREATE TABLE IF NOT EXISTS ocr_log (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    remark TEXT,
    created_by TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_by TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    ocr_no TEXT,
    image_path TEXT,
    ocr_result TEXT,
    qrcode_result TEXT,
    matched_data TEXT,
    status TEXT NOT NULL DEFAULT 'SUCCESS',
    printed_at TEXT
);

CREATE TABLE IF NOT EXISTS printer_tpl (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    remark TEXT,
    created_by TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_by TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    name TEXT NOT NULL,
    engine_type TEXT NOT NULL,
    paper_width INTEGER,
    paper_height INTEGER,
    template_content TEXT
);

CREATE TABLE IF NOT EXISTS system_config (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    remark TEXT,
    created_by TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_by TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    config_key TEXT NOT NULL UNIQUE,
    config_value TEXT
);

CREATE TABLE IF NOT EXISTS license_info (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    remark TEXT,
    created_by TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_by TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    machine_fingerprint TEXT NOT NULL UNIQUE,
    license_key TEXT,
    max_instances INTEGER,
    expires_at TEXT,
    status TEXT NOT NULL DEFAULT 'ACTIVE'
);";

/// 目标字段启动种子：字段编码与显示名称；已存在同编码时跳过。
const FIELD_SEEDS: [(&str, &str); 6] = [
    ("lotno", "批号"),
    ("mf_date", "生产日期"),
    ("qty", "数量"),
    ("sup_mtrl_code", "供应商物料编码"),
    ("dc", "日期码"),
    ("sku_code", "SKU编码"),
];

/// 各表文本列的长度上限，与数据契约中的 VARCHAR 定义一致。
///
/// 每项为 `(表名, 列名, 最大字符数)`；表名与列名均为编译期常量，
/// 仅用于拼接迁移触发器 DDL，不接收任何用户输入。
pub(crate) const TEXT_LIMITS: &[(&str, &str, usize)] = &[
    ("users", "username", 50),
    ("users", "remark", 500),
    ("users", "created_by", 50),
    ("users", "updated_by", 50),
    ("ocr_label_tpl", "code", 50),
    ("ocr_label_tpl", "name", 200),
    ("ocr_label_tpl", "image_path", 500),
    ("ocr_label_tpl", "remark", 500),
    ("ocr_label_tpl", "created_by", 50),
    ("ocr_label_tpl", "updated_by", 50),
    ("ocr_label_sup", "code", 50),
    ("ocr_label_sup", "name", 200),
    ("ocr_label_sup", "remark", 500),
    ("ocr_label_sup", "created_by", 50),
    ("ocr_label_sup", "updated_by", 50),
    ("ocr_label_tpl_rule", "target_field", 100),
    ("ocr_label_tpl_rule", "remark", 500),
    ("ocr_label_tpl_rule", "created_by", 50),
    ("ocr_label_tpl_rule", "updated_by", 50),
    ("ocr_label_tpl_sup", "identifier", 200),
    ("ocr_label_tpl_sup", "remark", 500),
    ("ocr_label_tpl_sup", "created_by", 50),
    ("ocr_label_tpl_sup", "updated_by", 50),
    ("ocr_label_sup_mtrl", "sup_mtrl_code", 100),
    ("ocr_label_sup_mtrl", "mtrl_code", 100),
    ("ocr_label_sup_mtrl", "remark", 500),
    ("ocr_label_sup_mtrl", "created_by", 50),
    ("ocr_label_sup_mtrl", "updated_by", 50),
    ("ocr_label_field", "field_code", 50),
    ("ocr_label_field", "field_name", 100),
    ("ocr_label_field", "remark", 500),
    ("ocr_label_field", "created_by", 50),
    ("ocr_label_field", "updated_by", 50),
    ("ocr_log", "ocr_no", 32),
    ("ocr_log", "image_path", 500),
    ("ocr_log", "status", 10),
    ("ocr_log", "remark", 500),
    ("ocr_log", "created_by", 50),
    ("ocr_log", "updated_by", 50),
    ("printer_tpl", "name", 100),
    ("printer_tpl", "engine_type", 20),
    ("printer_tpl", "remark", 500),
    ("printer_tpl", "created_by", 50),
    ("printer_tpl", "updated_by", 50),
    ("system_config", "config_key", 100),
    ("system_config", "remark", 500),
    ("system_config", "created_by", 50),
    ("system_config", "updated_by", 50),
    ("license_info", "machine_fingerprint", 1024),
    ("license_info", "status", 10),
    ("license_info", "remark", 500),
    ("license_info", "created_by", 50),
    ("license_info", "updated_by", 50),
];

/// 执行所有未应用的迁移，并按编码补齐缺失的内置目标字段种子。
///
/// 形参 `conn`：已解锁 SQLCipher 的连接；迁移在单个事务内完成，失败自动回滚。
/// 版本推进按已应用的最大版本分段执行，每个版本独立记录；种子字段每次启动
/// 都会幂等补齐，不覆盖已有字段的名称与启用状态。
pub fn run_migrations(conn: &mut Connection) -> Result<(), DbError> {
    let _perf = crate::perf::scope("db.migrate");
    conn.execute_batch(CREATE_MIGRATIONS_TABLE)
        .map_err(classify_sqlite)?;
    let applied: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
            [],
            |row| row.get(0),
        )
        .map_err(classify_sqlite)?;
    let now = now_timestamp();
    let tx = conn.transaction().map_err(classify_sqlite)?;
    if applied < LATEST_VERSION {
        if applied < 1 {
            tx.execute_batch(MIGRATION_V1).map_err(classify_sqlite)?;
            tx.execute(
                "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, ?2)",
                params![1_i64, &now],
            )
            .map_err(classify_sqlite)?;
        }
        if applied < 2 {
            enforce_text_limits(&tx)?;
            tx.execute(
                "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, ?2)",
                params![2_i64, &now],
            )
            .map_err(classify_sqlite)?;
        }
    }
    // 迁移已是最新或刚完成时都补齐被删除的内置字段，保持每次启动的修复语义。
    seed_fields(&tx, &now)?;
    tx.commit().map_err(classify_sqlite)?;
    Ok(())
}

/// 为每个受限文本列安装 INSERT/UPDATE 触发器，拦截超长写入。
///
/// 形参 `tx`：迁移事务；触发器使用 `IF NOT EXISTS` 保证幂等，仅在写入时校验
/// `NEW` 值，不扫描或回填校验既有数据行；表名、列名与上限均来自编译期常量，
/// 不拼接任何用户输入。
fn enforce_text_limits(tx: &Transaction<'_>) -> Result<(), DbError> {
    for (table, column, max_len) in TEXT_LIMITS {
        for (suffix, event) in [("insert", "INSERT"), ("update", "UPDATE")] {
            let ddl = format!(
                "CREATE TRIGGER IF NOT EXISTS trg_text_len_{table}_{column}_{suffix} \
                 BEFORE {event} ON {table} \
                 WHEN length(NEW.{column}) > {max_len} \
                 BEGIN SELECT RAISE(ABORT, 'TEXT_TOO_LONG:{table}.{column}'); END;"
            );
            tx.execute_batch(&ddl).map_err(classify_sqlite)?;
        }
    }
    Ok(())
}

/// 写入目标字段种子，逐行判断编码是否已存在，保证可重复执行不产生重复行。
///
/// 形参 `tx`：迁移或启动补齐事务；
/// 形参 `now`：审计时间文本，统一用作创建与更新时间。
fn seed_fields(tx: &Transaction<'_>, now: &str) -> Result<(), DbError> {
    for (field_code, field_name) in FIELD_SEEDS {
        tx.execute(
            "INSERT INTO ocr_label_field \
             (field_code, field_name, enabled, remark, created_by, created_at, updated_by, updated_at) \
             SELECT ?1, ?2, 1, NULL, 'system', ?3, 'system', ?3 \
             WHERE NOT EXISTS (SELECT 1 FROM ocr_label_field WHERE field_code = ?1)",
            params![field_code, field_name, now],
        )
        .map_err(classify_sqlite)?;
    }
    Ok(())
}
