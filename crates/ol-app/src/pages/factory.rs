//! 业务页面控制器工厂：按页面标识创建对应控制器实例。
//!
//! 全部业务页面均已登记控制器分支；[`supports`] 保留用于无窗口环境验证页面注册。

use std::rc::Rc;

use crate::nav::PageId;
use crate::page_host::PageController;
use crate::pages::{
    StartupController, database_query, field, label_tpl, ocr_log, ocr_match, printer_query,
    printer_tpl, sup, sup_mtrl, system_config, user,
};

/// 判断页面是否已有控制器实现。
///
/// 形参 `page`：待判断的页面。
pub(crate) fn supports(page: PageId) -> bool {
    matches!(
        page,
        PageId::OcrMatch
            | PageId::OcrLog
            | PageId::OcrLabelSup
            | PageId::OcrLabelSupMtrl
            | PageId::OcrLabelField
            | PageId::OcrLabelTpl
            | PageId::PrinterTpl
            | PageId::PrinterQuery
            | PageId::UserManage
            | PageId::DatabaseQuery
            | PageId::SystemConfig
    )
}

/// 按页面标识创建页面控制器。
///
/// 形参 `controller`：启动流控制器，提供上下文与窗口弱引用；
/// 形参 `page`：待进入的页面。
///
/// 返回 `None` 表示该页面尚无控制器。
pub fn create(controller: &Rc<StartupController>, page: PageId) -> Option<Rc<dyn PageController>> {
    if !supports(page) {
        return None;
    }
    Some(match page {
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
    })
}

#[cfg(test)]
mod tests {
    use super::supports;
    use crate::nav::PageId;

    #[test]
    fn should_support_printer_pages_controllers() {
        assert!(supports(PageId::PrinterTpl));
        assert!(supports(PageId::PrinterQuery));
    }
}
