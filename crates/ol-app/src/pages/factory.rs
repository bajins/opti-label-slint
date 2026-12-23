//! 业务页面控制器工厂：按页面标识创建对应控制器实例。
//!
//! P1 配置域页面由任务 13–20 逐页登记分支；尚未接入控制器的页面返回 `None`，
//! 由主界面壳按占位内容展示。

use std::rc::Rc;

use crate::nav::PageId;
use crate::page_host::PageController;
use crate::pages::{
    StartupController, database_query, field, label_tpl, ocr_log, ocr_match, sup, sup_mtrl,
    system_config, user,
};

/// 按页面标识创建页面控制器。
///
/// 形参 `controller`：启动流控制器，提供上下文与窗口弱引用；
/// 形参 `page`：待进入的页面。
///
/// 返回 `None` 表示该页面尚无控制器（显示「页面施工中」占位）。
pub fn create(controller: &Rc<StartupController>, page: PageId) -> Option<Rc<dyn PageController>> {
    match page {
        PageId::OcrMatch => Some(ocr_match::create(controller)),
        PageId::OcrLog => Some(ocr_log::create(controller)),
        PageId::OcrLabelSup => Some(sup::create(controller)),
        PageId::OcrLabelSupMtrl => Some(sup_mtrl::create(controller)),
        PageId::OcrLabelField => Some(field::create(controller)),
        PageId::OcrLabelTpl => Some(label_tpl::create(controller)),
        PageId::UserManage => Some(user::create(controller)),
        PageId::DatabaseQuery => Some(database_query::create(controller)),
        PageId::SystemConfig => Some(system_config::create(controller)),
        _ => None,
    }
}
