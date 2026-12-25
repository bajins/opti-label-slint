//! 数据库结构迁移：版本表、版本 1 建表与目标字段种子。
//!
//! 核心逻辑：以 `schema_migrations.version` 为唯一版本源，逐版本在事务内执行 DDL，
//! 成功后记录版本与应用时间。当前仅版本 1：按数据契约创建 11 张业务表（统一
//! BaseEntity 审计列、唯一约束、外键级联）；每次启动都会在事务内按编码补齐
//! 缺失的 6 条目标字段种子，不覆盖已有字段的名称与启用状态。

use rusqlite::{Connection, Transaction, params};

use super::{DbError, classify_sqlite, now_timestamp};

/// 当前支持的最高迁移版本。
const LATEST_VERSION: i64 = 1;

/// 迁移版本表 DDL，先于业务版本创建以支持幂等检查。
const CREATE_MIGRATIONS_TABLE: &str = "
CREATE TABLE IF NOT EXISTS schema_migrations (
    version INTEGER PRIMARY KEY,
    applied_at TEXT NOT NULL
);";

/// 版本 1：11 张业务表，统一含 BaseEntity 六列（id/remark/created_by/created_at/
/// updated_by/updated_at），布尔列以 INTEGER 存储（1=启用），时间戳以 TEXT 存储。
const MIGRATION_V1: &str = "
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

/// 执行所有未应用的迁移，并按编码补齐缺失的内置目标字段种子。
///
/// 形参 `conn`：已解锁 SQLCipher 的连接；迁移在单个事务内完成，失败自动回滚。
/// 即使迁移已是最新版本，也会在独立事务内幂等补齐种子字段。
pub fn run_migrations(conn: &mut Connection) -> Result<(), DbError> {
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
    if applied >= LATEST_VERSION {
        // 迁移已是最新：仍按编码补齐被删除的内置字段，保持每次启动的修复语义。
        let tx = conn.transaction().map_err(classify_sqlite)?;
        seed_fields(&tx, &now)?;
        tx.commit().map_err(classify_sqlite)?;
        return Ok(());
    }

    let tx = conn.transaction().map_err(classify_sqlite)?;
    tx.execute_batch(MIGRATION_V1).map_err(classify_sqlite)?;
    seed_fields(&tx, &now)?;
    tx.execute(
        "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, ?2)",
        params![LATEST_VERSION, now],
    )
    .map_err(classify_sqlite)?;
    tx.commit().map_err(classify_sqlite)?;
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
