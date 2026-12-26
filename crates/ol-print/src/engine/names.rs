//! 打印机逻辑名缓存：60 秒 TTL 的打印机名称映射与系统服务列表。
//!
//! 核心逻辑：对齐源 `PrintServiceUtil.getPrintName` 与 `InstructionPrintUtil.lookupPrintServices`
//! 两处独立的静态缓存——两者都以 60 秒 TTL 缓存系统打印机查询结果（volatile 字段 + 同步块
//! 双重检查）。Rust 收敛为实例级 [`PrinterNameCache`]，内部保留「逻辑名映射」与「系统服务
//! 列表」两份独立快照，各自按注入时钟过期，保持源实现两套查询可能短暂不一致的语义。
//!
//! 设计意图：系统打印机枚举（Winspool）隔离在 [`PrinterCatalog`] 端口之后；时钟与失效入口
//! 可注入，测试无需真实等待 60 秒。所有刷新在互斥锁内单飞，等价于源同步块的双重检查。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::engine::backend::PrinterCatalog;

/// 打印机查询缓存有效期（毫秒，对齐源 60 秒 TTL）。
pub const PRINTER_NAME_CACHE_TTL_MS: i64 = 60_000;

/// 当前时间提供器类型（epoch 毫秒）；生产使用系统时钟，测试可注入假时钟。
type NowMsFn = Arc<dyn Fn() -> i64 + Send + Sync>;

/// 一次打印机枚举快照：名称列表与过期时刻。
struct Snapshot {
    /// 枚举得到的系统打印机名称列表（可能为空）。
    names: Vec<String>,
    /// 过期时刻（epoch 毫秒）；`now < expire_at` 时缓存有效。
    expire_at: i64,
}

/// 打印机名称缓存：逻辑名→物理名映射与系统服务列表各持一份 60 秒快照。
pub struct PrinterNameCache {
    /// 系统打印机枚举端口。
    catalog: Arc<dyn PrinterCatalog>,
    /// 当前时间提供器（epoch 毫秒）。
    now_ms: NowMsFn,
    /// 逻辑名映射快照（对齐源 `PrintServiceUtil` 的缓存）。
    name_map_cache: Mutex<Option<Snapshot>>,
    /// 系统服务列表快照（对齐源 `InstructionPrintUtil` 的缓存）。
    services_cache: Mutex<Option<Snapshot>>,
}

impl PrinterNameCache {
    /// 使用系统时钟创建缓存。
    ///
    /// 形参 `catalog`：系统打印机枚举端口。
    pub fn new(catalog: Arc<dyn PrinterCatalog>) -> Self {
        Self::with_clock(catalog, Arc::new(system_now_ms))
    }

    /// 使用自定义时钟创建缓存，测试可注入假时钟。
    ///
    /// 形参 `catalog`：系统打印机枚举端口；
    /// 形参 `now_ms`：返回当前 epoch 毫秒的函数。
    pub fn with_clock(catalog: Arc<dyn PrinterCatalog>, now_ms: NowMsFn) -> Self {
        Self {
            catalog,
            now_ms,
            name_map_cache: Mutex::new(None),
            services_cache: Mutex::new(None),
        }
    }

    /// 返回逻辑名→物理名映射（键值均为系统打印机名）。
    ///
    /// 无打印机时返回 `None`（对齐源 `PrintServiceUtil.getPrintName`）；否则按 60 秒快照
    /// 重建 name→name 映射。
    pub fn get_print_name_map(&self) -> Option<HashMap<String, String>> {
        let names = self.snapshot(&self.name_map_cache);
        if names.is_empty() {
            return None;
        }
        Some(names.into_iter().map(|name| (name.clone(), name)).collect())
    }

    /// 返回系统打印机名称列表（60 秒快照；无打印机时为空列表）。
    pub fn lookup_print_services(&self) -> Vec<String> {
        self.snapshot(&self.services_cache)
    }

    /// 清空两份缓存，下一次查询重新枚举（供测试与打印机变更通知使用）。
    pub fn invalidate(&self) {
        *self
            .name_map_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
        *self
            .services_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// 读取或刷新一份快照；刷新在互斥锁内完成，等价于源同步块的双重检查。
    ///
    /// 形参 `cache`：待读取的快照槽位。
    fn snapshot(&self, cache: &Mutex<Option<Snapshot>>) -> Vec<String> {
        let now = (self.now_ms)();
        let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(snapshot) = guard.as_ref()
            && now < snapshot.expire_at
        {
            return snapshot.names.clone();
        }
        let names = self.catalog.list_printer_names();
        *guard = Some(Snapshot {
            names: names.clone(),
            expire_at: now.saturating_add(PRINTER_NAME_CACHE_TTL_MS),
        });
        names
    }
}

/// 系统墙钟（epoch 毫秒）；早于纪元或超出 i64 时收敛到 0 或 i64::MAX。
fn system_now_ms() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_millis()).unwrap_or(i64::MAX),
        Err(_) => 0,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, PoisonError};

    use super::{PRINTER_NAME_CACHE_TTL_MS, PrinterNameCache};
    use crate::engine::backend::PrinterCatalog;

    /// 可变的假打印机目录：记录枚举次数，名称可在用例中切换。
    struct MutableCatalog {
        /// 当前名称列表。
        names: Mutex<Vec<String>>,
        /// `list_printer_names` 调用次数。
        calls: AtomicUsize,
    }

    impl MutableCatalog {
        /// 创建带初始名称列表的目录。
        ///
        /// 形参 `names`：初始系统打印机名称。
        fn new(names: &[&str]) -> Arc<Self> {
            Arc::new(Self {
                names: Mutex::new(names.iter().map(|name| (*name).to_owned()).collect()),
                calls: AtomicUsize::new(0),
            })
        }

        /// 替换名称列表。
        ///
        /// 形参 `names`：新的系统打印机名称。
        fn set(&self, names: &[&str]) {
            *self.names.lock().unwrap_or_else(PoisonError::into_inner) =
                names.iter().map(|name| (*name).to_owned()).collect();
        }

        /// 返回枚举调用次数。
        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl PrinterCatalog for MutableCatalog {
        fn list_printer_names(&self) -> Vec<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.names
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        }
    }

    /// 可控假时钟（epoch 毫秒）。
    struct Clock {
        /// 当前时间。
        now_ms: AtomicI64,
    }

    impl Clock {
        /// 创建指定时刻的时钟。
        ///
        /// 形参 `now`：初始 epoch 毫秒。
        fn new(now: i64) -> Arc<Self> {
            Arc::new(Self {
                now_ms: AtomicI64::new(now),
            })
        }

        /// 设置当前时刻。
        ///
        /// 形参 `now`：目标 epoch 毫秒。
        fn set(&self, now: i64) {
            self.now_ms.store(now, Ordering::SeqCst);
        }

        /// 返回传给缓存的时间提供器。
        fn now_fn(self: &Arc<Self>) -> Arc<dyn Fn() -> i64 + Send + Sync> {
            let clock = Arc::clone(self);
            Arc::new(move || clock.now_ms.load(Ordering::SeqCst))
        }
    }

    /// 构造 name→name 映射。
    ///
    /// 形参 `names`：打印机名称列表。
    fn identity_map(names: &[&str]) -> HashMap<String, String> {
        names
            .iter()
            .map(|name| ((*name).to_owned(), (*name).to_owned()))
            .collect()
    }

    #[test]
    fn should_expose_sixty_second_ttl() {
        assert_eq!(PRINTER_NAME_CACHE_TTL_MS, 60_000);
    }

    #[test]
    fn should_cache_name_map_until_ttl_expires() {
        let catalog = MutableCatalog::new(&["A", "B"]);
        let clock = Clock::new(1_000);
        let cache = PrinterNameCache::with_clock(catalog.clone(), clock.now_fn());

        assert_eq!(cache.get_print_name_map(), Some(identity_map(&["A", "B"])));
        assert_eq!(catalog.calls(), 1);

        catalog.set(&["C"]);
        clock.set(1_000 + 59_999);
        assert_eq!(
            cache.get_print_name_map(),
            Some(identity_map(&["A", "B"])),
            "未过期应返回缓存"
        );
        assert_eq!(catalog.calls(), 1, "未过期不应重新枚举");

        // 恰好在 expire_at 时源 `now < expireAt` 为 false，缓存过期并刷新。
        clock.set(1_000 + 60_000);
        assert_eq!(cache.get_print_name_map(), Some(identity_map(&["C"])));
        assert_eq!(catalog.calls(), 2);
    }

    #[test]
    fn should_cache_service_list_independently_from_name_map() {
        let catalog = MutableCatalog::new(&["A"]);
        let clock = Clock::new(0);
        let cache = PrinterNameCache::with_clock(catalog.clone(), clock.now_fn());

        // t=0 只缓存映射快照。
        assert_eq!(cache.get_print_name_map(), Some(identity_map(&["A"])));
        assert_eq!(catalog.calls(), 1);

        // 服务列表在 30 秒时首次枚举为 B；映射快照仍是 t=0 的 A（两份缓存独立）。
        catalog.set(&["B"]);
        clock.set(30_000);
        assert_eq!(cache.lookup_print_services(), vec!["B".to_owned()]);
        assert_eq!(
            cache.get_print_name_map(),
            Some(identity_map(&["A"])),
            "映射快照不应受服务列表枚举影响"
        );
        assert_eq!(catalog.calls(), 2);

        // 映射快照在 60 秒后过期并刷新为 B。
        clock.set(60_000);
        assert_eq!(cache.get_print_name_map(), Some(identity_map(&["B"])));
        assert_eq!(catalog.calls(), 3);
    }

    #[test]
    fn should_return_none_map_and_empty_services_without_printers() {
        let catalog = MutableCatalog::new(&[]);
        let clock = Clock::new(0);
        let cache = PrinterNameCache::with_clock(catalog.clone(), clock.now_fn());

        assert_eq!(cache.get_print_name_map(), None);
        assert!(cache.lookup_print_services().is_empty());
        assert_eq!(catalog.calls(), 2, "两份缓存各自枚举一次");

        // 空结果同样缓存 60 秒。
        clock.set(59_999);
        assert_eq!(cache.get_print_name_map(), None);
        assert!(cache.lookup_print_services().is_empty());
        assert_eq!(catalog.calls(), 2);
    }

    #[test]
    fn should_invalidate_both_caches() {
        let catalog = MutableCatalog::new(&["A"]);
        let clock = Clock::new(0);
        let cache = PrinterNameCache::with_clock(catalog.clone(), clock.now_fn());

        assert!(cache.get_print_name_map().is_some());
        assert_eq!(cache.lookup_print_services().len(), 1);
        assert_eq!(catalog.calls(), 2);

        catalog.set(&["Z"]);
        cache.invalidate();
        assert_eq!(cache.lookup_print_services(), vec!["Z".to_owned()]);
        assert_eq!(cache.get_print_name_map(), Some(identity_map(&["Z"])));
        assert_eq!(catalog.calls(), 4);
    }
}
