//! 系统配置仓储：按键读取与 upsert 写入。
//!
//! 核心逻辑：`system_config` 以 `config_key` 唯一约束承载键值配置；
//! 写入使用 `INSERT ... ON CONFLICT` 原子 upsert，新增与更新均以
//! 当前审计人（未设置时为 `system`）作为审计人，并将审计时间刷新为当前本地时间。

use rusqlite::{Connection, OptionalExtension, params};

use super::{DbError, classify_sqlite, now_timestamp};
use crate::audit;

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
    /// 新增与更新的审计人均取当前线程审计人（未设置时为 `system`）。
    ///
    /// 形参 `key`：配置键名；
    /// 形参 `value`：配置值文本，`None` 时将该行的 `config_value` 置为 NULL。
    pub fn set_optional(&self, key: &str, value: Option<&str>) -> Result<(), DbError> {
        let now = now_timestamp();
        // 审计人取当前线程上下文：界面线程为登录用户，后台任务由调用方通过 with_actor 传入。
        let actor = audit::current_actor();
        self.0
            .execute(
                "INSERT INTO system_config \
                 (config_key, config_value, created_by, created_at, updated_by, updated_at) \
                 VALUES (?1, ?2, ?4, ?3, ?4, ?3) \
                 ON CONFLICT(config_key) DO UPDATE SET config_value = excluded.config_value, \
                 updated_by = ?4, updated_at = ?3",
                params![key, value, now, actor],
            )
            .map_err(classify_sqlite)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::audit;
    use crate::db::{DbPool, open_pool, run_migrations};
    use crate::service::system_config::SystemConfigService;

    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// 创建本测试独占的临时目录。
    fn temp_dir() -> PathBuf {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ol-core-repo-syscfg-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 删除测试临时目录；Windows 上连接池后台线程可能短暂持有数据库文件句柄，故短间隔重试。
    ///
    /// 形参 `dir`：待删除的临时目录。
    fn remove_temp_dir(dir: &Path) {
        for _ in 0..100 {
            if fs::remove_dir_all(dir).is_ok() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        fs::remove_dir_all(dir).unwrap();
    }

    /// 打开已迁移的测试数据库连接池。
    ///
    /// 形参 `dir`：测试独占临时目录。
    fn migrated_pool(dir: &Path) -> DbPool {
        let pool = open_pool(&dir.join("optilabel.db"), "file-pass").unwrap();
        {
            let mut conn = pool.get().unwrap();
            run_migrations(&mut conn).unwrap();
        }
        pool
    }

    /// 读取指定配置键的创建人与更新人审计字段。
    ///
    /// 形参 `pool`：测试数据库连接池；
    /// 形参 `key`：配置键名。
    fn audit_columns(pool: &DbPool, key: &str) -> (String, String) {
        let conn = pool.get().unwrap();
        conn.query_row(
            "SELECT created_by, updated_by FROM system_config WHERE config_key = ?1",
            [key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    }

    #[test]
    fn should_write_system_config_with_current_actor() {
        let dir = temp_dir();
        let pool = open_pool(&dir.join("optilabel.db"), "file-pass").unwrap();
        {
            let mut conn = pool.get().unwrap();
            run_migrations(&mut conn).unwrap();
        }
        let service = SystemConfigService::new(pool.clone());
        audit::with_actor("alice", || service.set("k", "v")).unwrap();

        let (created, updated) = audit_columns(&pool, "k");
        assert_eq!(created, "alice");
        assert_eq!(updated, "alice");
        drop(service);
        drop(pool);
        remove_temp_dir(&dir);
    }

    #[test]
    fn should_write_system_config_with_system_actor_when_unset() {
        // 防御单线程测试共享线程时残留的审计人：先清理再验证默认值。
        audit::clear_current_actor();
        let dir = temp_dir();
        let pool = migrated_pool(&dir);
        let service = SystemConfigService::new(pool.clone());
        service.set("k", "v").unwrap();

        let (created, updated) = audit_columns(&pool, "k");
        assert_eq!(created, "system");
        assert_eq!(updated, "system");
        audit::clear_current_actor();
        drop(service);
        drop(pool);
        remove_temp_dir(&dir);
    }

    #[test]
    fn should_keep_created_by_and_update_updated_by_with_current_actor() {
        let dir = temp_dir();
        let pool = migrated_pool(&dir);
        let service = SystemConfigService::new(pool.clone());
        audit::with_actor("alice", || service.set("k", "v1")).unwrap();
        audit::with_actor("bob", || service.set("k", "v2")).unwrap();

        let (created, updated) = audit_columns(&pool, "k");
        assert_eq!(created, "alice");
        assert_eq!(updated, "bob");
        assert_eq!(service.get("k").as_deref(), Some("v2"));
        drop(service);
        drop(pool);
        remove_temp_dir(&dir);
    }
}
