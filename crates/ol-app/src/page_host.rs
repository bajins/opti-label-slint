//! 页面宿主：页面控制器抽象、按页面标识的实例缓存与按下转型访问当前页面。
//!
//! 可缓存页面在首次创建后常驻，重复进入不重置状态；其余页面在离开时销毁实例，
//! 再次进入重新创建并加载。页面控制器只经由 [`PageController::as_any`] 下转型
//! 访问具体类型，避免在调用方引入泛型传播。

use std::any::Any;
use std::collections::HashMap;

use crate::nav::PageId;

/// 判断页面是否属于常驻缓存页（识别中心、标签模板、打印模板）。
///
/// 形参 `page`：待判断的页面标识。
pub fn is_cacheable(page: PageId) -> bool {
    matches!(
        page,
        PageId::OcrMatch | PageId::OcrLabelTpl | PageId::PrinterTpl
    )
}

/// 业务页面控制器：承载页面状态与后台任务发起逻辑。
pub trait PageController: Any {
    /// 页面被切换到前台时调用；缓存页的重复激活由实现保证幂等。
    fn activate(&self);

    /// 以 `&dyn Any` 暴露自身，供调用方按具体控制器类型下转型。
    fn as_any(&self) -> &dyn Any;
}

/// 按页面标识缓存控制器实例的容器。
pub struct PageCache<T> {
    /// 页面标识到控制器实例的映射。
    entries: HashMap<PageId, T>,
}

impl<T> Default for PageCache<T> {
    /// 创建空页面缓存。
    fn default() -> Self {
        Self::new()
    }
}

impl<T> PageCache<T> {
    /// 创建空页面缓存。
    pub fn new() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }

    /// 返回指定页面的缓存实例；缺失时调用 `create` 创建并写入缓存。
    ///
    /// 形参 `page`：页面标识；
    /// 形参 `create`：仅当缓存缺失时调用的创建闭包。
    pub fn get_or_insert_with(&mut self, page: PageId, create: impl FnOnce() -> T) -> &T {
        self.entries.entry(page).or_insert_with(create)
    }

    /// 移除并返回指定页面的缓存实例。
    ///
    /// 形参 `page`：页面标识。
    pub fn remove(&mut self, page: PageId) -> Option<T> {
        self.entries.remove(&page)
    }

    /// 借用指定页面的缓存实例。
    ///
    /// 形参 `page`：页面标识。
    pub fn get(&self, page: PageId) -> Option<&T> {
        self.entries.get(&page)
    }

    /// 清空全部页面缓存。
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// 写入指定页面的缓存实例并返回被替换的旧值；仅测试使用。
    ///
    /// 形参 `page`：页面标识；
    /// 形参 `value`：待写入的实例。
    #[cfg(test)]
    pub fn insert(&mut self, page: PageId, value: T) -> Option<T> {
        self.entries.insert(page, value)
    }

    /// 返回缓存中的页面实例数量；仅测试使用。
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 判断缓存是否为空；仅测试使用。
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use std::any::Any;
    use std::cell::Cell;
    use std::rc::Rc;

    use ol_core::model::Role;

    use super::{PageCache, PageController, is_cacheable};
    use crate::nav::PageId;
    use crate::shell::{ShellState, with_page};

    /// 记录激活次数的测试控制器 A。
    struct DummyA {
        /// 已激活次数。
        activates: Cell<u32>,
    }

    impl PageController for DummyA {
        /// 记录一次激活。
        fn activate(&self) {
            self.activates.set(self.activates.get() + 1);
        }

        /// 暴露自身用于下转型。
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    /// 记录激活次数的测试控制器 B。
    struct DummyB {
        /// 已激活次数。
        activates: Cell<u32>,
    }

    impl PageController for DummyB {
        /// 记录一次激活。
        fn activate(&self) {
            self.activates.set(self.activates.get() + 1);
        }

        /// 暴露自身用于下转型。
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[test]
    fn should_cache_cacheable_pages_and_rebuild_others() {
        let cacheable: Vec<PageId> = [
            PageId::OcrMatch,
            PageId::OcrLabelTpl,
            PageId::OcrLabelSup,
            PageId::OcrLabelSupMtrl,
            PageId::OcrLabelField,
            PageId::OcrLog,
            PageId::PrinterTpl,
            PageId::PrinterQuery,
            PageId::UserManage,
            PageId::DatabaseQuery,
            PageId::SystemConfig,
        ]
        .into_iter()
        .filter(|page| is_cacheable(*page))
        .collect();
        assert_eq!(
            cacheable,
            vec![PageId::OcrMatch, PageId::OcrLabelTpl, PageId::PrinterTpl]
        );

        let mut cache: PageCache<u32> = PageCache::new();
        let calls = Cell::new(0);
        let make = |value: u32| {
            calls.set(calls.get() + 1);
            value
        };

        // 缓存页第二次获取不调用创建闭包。
        assert_eq!(
            *cache.get_or_insert_with(PageId::OcrLabelTpl, || make(1)),
            1
        );
        assert_eq!(
            *cache.get_or_insert_with(PageId::OcrLabelTpl, || make(2)),
            1
        );
        assert_eq!(calls.get(), 1);
        assert_eq!(cache.get(PageId::OcrLabelTpl), Some(&1));

        // 非缓存页离开时移除，再次进入重新创建。
        assert_eq!(
            *cache.get_or_insert_with(PageId::OcrLabelSup, || make(10)),
            10
        );
        assert_eq!(calls.get(), 2);
        assert_eq!(cache.remove(PageId::OcrLabelSup), Some(10));
        assert_eq!(cache.get(PageId::OcrLabelSup), None);
        assert_eq!(
            *cache.get_or_insert_with(PageId::OcrLabelSup, || make(11)),
            11
        );
        assert_eq!(calls.get(), 3);
        assert!(cache.remove(PageId::OcrLabelSup).is_some());
        assert!(cache.get(PageId::OcrLabelSup).is_none());
        assert_eq!(cache.remove(PageId::OcrLabelTpl), Some(1));

        // 写入、替换与清空。
        assert_eq!(cache.insert(PageId::OcrMatch, 7), None);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.insert(PageId::OcrMatch, 8), Some(7));
        assert_eq!(cache.len(), 1);
        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn should_downcast_current_page_controller() {
        let a = Rc::new(DummyA {
            activates: Cell::new(0),
        });
        let b = Rc::new(DummyB {
            activates: Cell::new(0),
        });
        let mut state = ShellState::for_role(Role::Operator);
        state
            .cache
            .insert(PageId::OcrMatch, Rc::clone(&a) as Rc<dyn PageController>);
        state
            .cache
            .insert(PageId::OcrLabelTpl, Rc::clone(&b) as Rc<dyn PageController>);
        assert!(state.set_current_page(PageId::OcrMatch));

        // 当前页为 A：按 A 下转型成功并触发激活，按 B 下转型失败。
        let activated = with_page(&state, |page: &DummyA| {
            page.activate();
            page.activates.get()
        });
        assert_eq!(activated, Some(1));
        assert!(with_page(&state, |_page: &DummyB| ()).is_none());
        assert_eq!(a.activates.get(), 1);
        assert_eq!(b.activates.get(), 0);

        // 切换到 B：按 A 下转型失败，按 B 下转型成功。
        assert!(state.set_current_page(PageId::OcrLabelTpl));
        assert!(with_page(&state, |_page: &DummyA| ()).is_none());
        let activated = with_page(&state, |page: &DummyB| {
            page.activate();
            page.activates.get()
        });
        assert_eq!(activated, Some(1));
        assert_eq!(a.activates.get(), 1);
        assert_eq!(b.activates.get(), 1);
    }
}
