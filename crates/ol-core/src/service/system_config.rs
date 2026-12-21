//! 系统配置服务：内存缓存 + 数据库持久化，并作为试用期记录的 TrialStore 适配器。
//!
//! 核心逻辑：构造时一次性载入 `system_config` 全表到内存（尽力而为，空表返回空
//! 缓存），读取走缓存；写入先 upsert 数据库、成功后同步缓存，保证应用内修改立即
//! 可见。窗口关闭行为采用三态语义：未配置或非法值返回 `None`，交由调用方询问。

use std::collections::HashMap;
use std::sync::RwLock;

use r2d2::{Pool, PooledConnection};
use r2d2_sqlite::SqliteConnectionManager;

use crate::db::DbError;
use crate::db::repo_system_config::SystemConfigRepo;
use crate::error::AppError;
use crate::license_service::TrialStore;
use crate::model::{CloseAction, close_action_from_key};

/// 窗口关闭行为配置键；未配置表示每次关闭都询问。
pub const CLOSE_ACTION_KEY: &str = "window.close.action";

/// 系统配置服务：连接池持久化 + 全量内存缓存。
pub struct SystemConfigService {
    /// SQLCipher 连接池。
    pool: Pool<SqliteConnectionManager>,
    /// 配置键值缓存。
    cache: RwLock<HashMap<String, String>>,
}

impl SystemConfigService {
    /// 创建服务并尽力载入全量配置；数据库为空或读取失败时缓存为空。
    ///
    /// 形参 `pool`：已迁移的 SQLCipher 连接池。
    pub fn new(pool: Pool<SqliteConnectionManager>) -> Self {
        let cache = load_cache(&pool);
        Self {
            pool,
            cache: RwLock::new(cache),
        }
    }

    /// 读取配置值；键不存在返回 `None`。
    ///
    /// 形参 `key`：配置键名。
    pub fn get(&self, key: &str) -> Option<String> {
        self.cache.read().ok()?.get(key).cloned()
    }

    /// 写入配置键值：先持久化，成功后同步缓存。
    ///
    /// 形参 `key`：配置键名；
    /// 形参 `value`：配置值文本。
    pub fn set(&self, key: &str, value: &str) -> Result<(), AppError> {
        let conn = self.connection()?;
        SystemConfigRepo(&conn).set(key, value)?;
        if let Ok(mut cache) = self.cache.write() {
            cache.insert(key.to_owned(), value.to_owned());
        }
        Ok(())
    }

    /// 读取窗口关闭行为；未配置或非法值返回 `None`（首次需询问）。
    pub fn get_close_action(&self) -> Option<CloseAction> {
        close_action_from_key(self.get(CLOSE_ACTION_KEY).as_deref())
    }

    /// 持久化窗口关闭行为。
    ///
    /// 形参 `action`：用户选择的关闭行为。
    pub fn set_close_action(&self, action: CloseAction) -> Result<(), AppError> {
        self.set(CLOSE_ACTION_KEY, action.as_str())
    }

    /// 从连接池取得连接；池等待超时等故障收敛为内部错误。
    fn connection(&self) -> Result<PooledConnection<SqliteConnectionManager>, AppError> {
        self.pool
            .get()
            .map_err(|error| AppError::from(DbError::Pool(error.to_string())))
    }
}

impl TrialStore for SystemConfigService {
    /// 读取试用期冗余记录值。
    ///
    /// 形参 `key`：`first_install_date` 或 `last_boot_time`。
    fn get(&self, key: &str) -> Option<String> {
        SystemConfigService::get(self, key)
    }

    /// 写入试用期冗余记录；作为尽力而为的冗余写入，失败不阻断主流程。
    ///
    /// 形参 `key`：`first_install_date` 或 `last_boot_time`；
    /// 形参 `value`：待写入的时间文本。
    fn set(&self, key: &str, value: &str) {
        let _ = SystemConfigService::set(self, key, value);
    }
}

/// 载入 `system_config` 全量键值；连接或查询失败时返回空缓存。
///
/// 形参 `pool`：已迁移的 SQLCipher 连接池。
fn load_cache(pool: &Pool<SqliteConnectionManager>) -> HashMap<String, String> {
    let Ok(conn) = pool.get() else {
        return HashMap::new();
    };
    let Ok(mut statement) = conn.prepare(
        "SELECT config_key, config_value FROM system_config WHERE config_value IS NOT NULL",
    ) else {
        return HashMap::new();
    };
    let Ok(rows) = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    }) else {
        return HashMap::new();
    };
    rows.collect::<Result<HashMap<_, _>, _>>()
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{CLOSE_ACTION_KEY, SystemConfigService};
    use crate::db::repo_system_config::SystemConfigRepo;
    use crate::license_service::TrialStore;
    use crate::model::CloseAction;
    use crate::service::test_support::{cleanup, setup_database};

    #[test]
    fn should_persist_close_action_and_cache() {
        let (dir, pool) = setup_database();
        let service = SystemConfigService::new(pool.clone());
        assert_eq!(service.get_close_action(), None);
        assert_eq!(service.get(CLOSE_ACTION_KEY), None);

        service.set_close_action(CloseAction::Exit).unwrap();
        assert_eq!(service.get_close_action(), Some(CloseAction::Exit));
        assert_eq!(service.get(CLOSE_ACTION_KEY).as_deref(), Some("EXIT"));

        // 数据库中的持久值使用枚举名称。
        {
            let conn = pool.get().unwrap();
            let stored = SystemConfigRepo(&conn).get(CLOSE_ACTION_KEY).unwrap();
            assert_eq!(stored.as_deref(), Some("EXIT"));
        }

        // 新实例从数据库加载缓存，语义与旧实例一致。
        let reloaded = SystemConfigService::new(pool.clone());
        assert_eq!(reloaded.get_close_action(), Some(CloseAction::Exit));

        // 持久值容错解析：小写与首尾空白仍能识别。
        {
            let conn = pool.get().unwrap();
            SystemConfigRepo(&conn)
                .set(CLOSE_ACTION_KEY, " Exit ")
                .unwrap();
        }
        let tolerant = SystemConfigService::new(pool.clone());
        assert_eq!(tolerant.get_close_action(), Some(CloseAction::Exit));

        drop(tolerant);
        drop(reloaded);
        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_roundtrip_trial_store() {
        let (dir, pool) = setup_database();
        let service = Arc::new(SystemConfigService::new(pool.clone()));
        let store: Arc<dyn TrialStore> = service.clone();

        store.set("first_install_date", "2026-12-21T10:00:00");
        assert_eq!(
            store.get("first_install_date").as_deref(),
            Some("2026-12-21T10:00:00")
        );

        // 写入已持久化：新建服务实例可从数据库加载。
        let reloaded = SystemConfigService::new(pool.clone());
        assert_eq!(
            TrialStore::get(&reloaded, "first_install_date").as_deref(),
            Some("2026-12-21T10:00:00")
        );

        drop(reloaded);
        drop(store);
        drop(service);
        drop(pool);
        cleanup(&dir);
    }
}
