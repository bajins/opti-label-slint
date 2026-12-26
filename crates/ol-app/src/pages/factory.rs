//! 业务页面控制器工厂：按页面标识创建对应控制器实例。
//!
//! [`PageId`] 的每个变体都在 [`controller_factory`] 中登记构造器；穷举匹配保证新增页面时
//! 必须补齐分支。构造器以命名包装函数统一为 [`ControllerFactory`] 签名，单元测试可用
//! 函数指针相等性确认「页面标识 → 页面模块」映射没有被写反（例如 PrinterTpl 与
//! PrinterQuery 互换）。

use std::rc::Rc;

use crate::nav::PageId;
use crate::page_host::PageController;
use crate::pages::{
    StartupController, database_query, field, label_tpl, ocr_log, ocr_match, printer_query,
    printer_tpl, sup, sup_mtrl, system_config, user,
};

/// 页面控制器构造器：接收启动流控制器，返回页面控制器。
type ControllerFactory = fn(&Rc<StartupController>) -> Rc<dyn PageController>;

/// 按页面标识取得控制器构造器（单一映射源）。
///
/// 形参 `page`：待进入的页面。
fn controller_factory(page: PageId) -> ControllerFactory {
    match page {
        PageId::OcrMatch => create_ocr_match,
        PageId::OcrLog => create_ocr_log,
        PageId::OcrLabelSup => create_sup,
        PageId::OcrLabelSupMtrl => create_sup_mtrl,
        PageId::OcrLabelField => create_field,
        PageId::OcrLabelTpl => create_label_tpl,
        PageId::PrinterTpl => create_printer_tpl,
        PageId::PrinterQuery => create_printer_query,
        PageId::UserManage => create_user,
        PageId::DatabaseQuery => create_database_query,
        PageId::SystemConfig => create_system_config,
    }
}

/// 按页面标识创建页面控制器。
///
/// 形参 `controller`：启动流控制器，提供上下文与窗口弱引用；
/// 形参 `page`：待进入的页面。
pub fn create(controller: &Rc<StartupController>, page: PageId) -> Rc<dyn PageController> {
    controller_factory(page)(controller)
}

/// 识别中心控制器构造器。
///
/// 形参 `controller`：启动流控制器。
fn create_ocr_match(controller: &Rc<StartupController>) -> Rc<dyn PageController> {
    ocr_match::create(controller)
}

/// 识别日志控制器构造器。
///
/// 形参 `controller`：启动流控制器。
fn create_ocr_log(controller: &Rc<StartupController>) -> Rc<dyn PageController> {
    ocr_log::create(controller)
}

/// 供应商管理控制器构造器。
///
/// 形参 `controller`：启动流控制器。
fn create_sup(controller: &Rc<StartupController>) -> Rc<dyn PageController> {
    sup::create(controller)
}

/// 供应商物料控制器构造器。
///
/// 形参 `controller`：启动流控制器。
fn create_sup_mtrl(controller: &Rc<StartupController>) -> Rc<dyn PageController> {
    sup_mtrl::create(controller)
}

/// 目标字段控制器构造器。
///
/// 形参 `controller`：启动流控制器。
fn create_field(controller: &Rc<StartupController>) -> Rc<dyn PageController> {
    field::create(controller)
}

/// 标签模板控制器构造器。
///
/// 形参 `controller`：启动流控制器。
fn create_label_tpl(controller: &Rc<StartupController>) -> Rc<dyn PageController> {
    label_tpl::create(controller)
}

/// 打印模板控制器构造器。
///
/// 形参 `controller`：启动流控制器。
fn create_printer_tpl(controller: &Rc<StartupController>) -> Rc<dyn PageController> {
    printer_tpl::create(controller)
}

/// 打印机查询控制器构造器。
///
/// 形参 `controller`：启动流控制器。
fn create_printer_query(controller: &Rc<StartupController>) -> Rc<dyn PageController> {
    printer_query::create(controller)
}

/// 用户管理控制器构造器。
///
/// 形参 `controller`：启动流控制器。
fn create_user(controller: &Rc<StartupController>) -> Rc<dyn PageController> {
    user::create(controller)
}

/// 数据库查询控制器构造器。
///
/// 形参 `controller`：启动流控制器。
fn create_database_query(controller: &Rc<StartupController>) -> Rc<dyn PageController> {
    database_query::create(controller)
}

/// 系统配置控制器构造器。
///
/// 形参 `controller`：启动流控制器。
fn create_system_config(controller: &Rc<StartupController>) -> Rc<dyn PageController> {
    system_config::create(controller)
}

#[cfg(test)]
mod tests {
    use std::ptr::fn_addr_eq;

    use super::{
        ControllerFactory, controller_factory, create_database_query, create_field,
        create_label_tpl, create_ocr_log, create_ocr_match, create_printer_query,
        create_printer_tpl, create_sup, create_sup_mtrl, create_system_config, create_user,
    };
    use crate::nav::PageId;

    /// 断言页面标识映射到指定构造器（函数指针相等，捕获映射写反）。
    ///
    /// 形参 `page`：页面标识；
    /// 形参 `expected`：期望的构造器。
    fn assert_mapped(page: PageId, expected: ControllerFactory) {
        let actual = controller_factory(page);
        assert!(
            fn_addr_eq(actual, expected),
            "页面 {page:?} 的控制器映射不正确"
        );
    }

    #[test]
    fn should_map_each_page_to_its_own_controller_factory() {
        assert_mapped(PageId::OcrMatch, create_ocr_match);
        assert_mapped(PageId::OcrLog, create_ocr_log);
        assert_mapped(PageId::OcrLabelSup, create_sup);
        assert_mapped(PageId::OcrLabelSupMtrl, create_sup_mtrl);
        assert_mapped(PageId::OcrLabelField, create_field);
        assert_mapped(PageId::OcrLabelTpl, create_label_tpl);
        // P3c 新增页面：两个打印页面的构造器不得互换。
        assert_mapped(PageId::PrinterTpl, create_printer_tpl);
        assert_mapped(PageId::PrinterQuery, create_printer_query);
        assert!(
            !fn_addr_eq(
                controller_factory(PageId::PrinterTpl),
                create_printer_query as ControllerFactory
            ),
            "打印模板页不得映射到打印机查询控制器"
        );
        assert_mapped(PageId::UserManage, create_user);
        assert_mapped(PageId::DatabaseQuery, create_database_query);
        assert_mapped(PageId::SystemConfig, create_system_config);
    }
}
