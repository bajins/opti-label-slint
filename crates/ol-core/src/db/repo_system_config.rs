//! 系统配置仓储：按键读取与 upsert 写入。
//!
//! 核心逻辑：`system_config` 以 `config_key` 唯一约束承载键值配置；
//! 写入使用 `INSERT ... ON CONFLICT` 原子 upsert，新增与更新均以
//! `system` 作为审计人，并将审计时间刷新为当前本地时间。

use rusqlite::{Connection, OptionalExtension, params};

use super::{DbError, classify_sqlite, now_timestamp};

/// 系统配置表仓储，借用已解锁的数据库连接。
pub struct SystemConfigRepo<'a>(pub &'a Connection);

impl SystemConfigRepo<'_> {
    /// 按键读取配置值；键不存在或值为 NULL 时返回 `None`。
    ///
    /// 形参 `key`：配置键名。
    pub fn get(&self, key: &str) -> Result<Option<String>, DbError> {
        self.0
            .query_row(
                "SELECT config_value FROM system_config WHERE config_key = ?1",
                [key],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .map_err(classify_sqlite)
            .map(Option::flatten)
    }

    /// 写入配置键值：不存在时新增，已存在时更新值与审计时间。
    ///
    /// 形参 `key`：配置键名；
    /// 形参 `value`：配置值文本。
    pub fn set(&self, key: &str, value: &str) -> Result<(), DbError> {
        self.set_optional(key, Some(value))
    }

    /// 写入可空配置键值：不存在时新增，已存在时更新值与审计时间；`None` 写入 SQL NULL。
    ///
    /// 形参 `key`：配置键名；
    /// 形参 `value`：配置值文本，`None` 时将该行的 `config_value` 置为 NULL。
    pub fn set_optional(&self, key: &str, value: Option<&str>) -> Result<(), DbError> {
        let now = now_timestamp();
        self.0
            .execute(
                "INSERT INTO system_config \
                 (config_key, config_value, created_by, created_at, updated_by, updated_at) \
                 VALUES (?1, ?2, 'system', ?3, 'system', ?3) \
                 ON CONFLICT(config_key) DO UPDATE SET config_value = excluded.config_value, \
                 updated_by = 'system', updated_at = ?3",
                params![key, value, now],
            )
            .map_err(classify_sqlite)?;
        Ok(())
    }
}
