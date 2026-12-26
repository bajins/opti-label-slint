//! 业务页面控制器工厂：按页面标识创建对应控制器实例。
//!
//! [`PageId`] 的每个变体都在 [`create`] 中登记控制器；穷举匹配保证新增页面时必须补齐
//! 分支，因此不再保留运行期「页面是否受支持」判断。

use std::rc::Rc;

use crate::nav::PageId;
use crate::page_host::PageController;
use crate::pages::{
    StartupController, database_query, field, label_tpl, ocr_log, ocr_match, printer_query,
    printer_tpl, sup, sup_mtrl, system_config, user,
};

/// 按页面标识创建页面控制器。
///
/// 形参 `controller`：启动流控制器，提供上下文与窗口弱引用；
/// 形参 `page`：待进入的页面。
pub fn create(controller: &Rc<StartupController>, page: PageId) -> Rc<dyn PageController> {
    match page {
        PageId::OcrMatch => ocr_match::create(controller),
        PageId::OcrLog => ocr_log::create(controller),
        PageId::OcrLabelSup => sup::create(controller),
        PageId::OcrLabelSupMtrl => sup_mtrl::create(controller),
        PageId::OcrLabelField => field::create(controller),
        PageId::OcrLabelTpl => label_tpl::create(controller),
        PageId::PrinterTpl => printer_tpl::create(controller),
        PageId::PrinterQuery => printer_query::create(controller),
        PageId::UserManage => user::create(controller),
        PageId::DatabaseQuery => database_query::create(controller),
        PageId::SystemConfig => system_config::create(controller),
    }
}
