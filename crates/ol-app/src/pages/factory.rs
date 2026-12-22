//! 业务页面控制器工厂：按页面标识创建对应控制器实例。
//!
//! P1 配置域页面由任务 13–20 逐页登记分支；本任务所有页面尚无控制器，
//! 返回 `None` 时由主界面壳按占位内容展示。

use std::rc::Rc;

use crate::nav::PageId;
use crate::page_host::PageController;
use crate::pages::StartupController;

/// 按页面标识创建页面控制器。
///
/// 形参 `controller`：启动流控制器，提供上下文与窗口弱引用；
/// 形参 `page`：待进入的页面。
///
/// 返回 `None` 表示该页面尚无控制器（显示「页面施工中」占位）。
pub fn create(controller: &Rc<StartupController>, page: PageId) -> Option<Rc<dyn PageController>> {
    let _ = (controller, page);
    None
}
