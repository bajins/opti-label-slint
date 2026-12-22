//! 外部能力端口：文件夹监控与打印机枚举的显式抽象。
//!
//! P1 仅交付配置域，真实的目录监控（P2）与打印机枚举（P3a）尚未接入；通过端口
//! 让系统配置页面向稳定接口编程，占位实现明确暴露未接入状态而不伪装已完成能力。

use std::path::Path;

use ol_core::error::AppError;

/// 文件夹监控端口：启动/停止对指定目录树的递归监控。
#[allow(dead_code)] // 监控启停查询由任务 20 的系统配置页消费，接入完成后移除本临时 allow。
pub trait FolderWatchPort: Send + Sync {
    /// 返回当前是否正在监控。
    fn is_watching(&self) -> bool;

    /// 启动对指定目录树的监控。
    ///
    /// 形参 `dir`：待监控的根目录。
    fn start(&self, dir: &Path) -> Result<(), AppError>;

    /// 停止当前监控；未在监控时为空操作。
    fn stop(&self);
}

/// 尚未接入文件夹监控模块时的占位端口：启动总是返回内部错误。
pub struct UnavailableFolderWatch;

impl FolderWatchPort for UnavailableFolderWatch {
    /// 占位端口永远不处于监控状态。
    fn is_watching(&self) -> bool {
        false
    }

    /// 占位端口拒绝启动并返回未接入错误。
    ///
    /// 形参 `_dir`：待监控的根目录（占位实现忽略）。
    fn start(&self, _dir: &Path) -> Result<(), AppError> {
        Err(AppError::internal("文件夹监控模块尚未接入"))
    }

    /// 停止操作无状态可清理。
    fn stop(&self) {}
}

/// 打印机枚举端口：列出系统可用打印机名称。
#[allow(dead_code)] // 枚举列表由任务 20 的系统配置页消费，接入完成后移除本临时 allow。
pub trait PrinterLister: Send + Sync {
    /// 返回系统可用打印机名称列表。
    fn list_printer_names(&self) -> Vec<String>;
}

/// 尚未接入打印机枚举时的占位端口：始终返回空列表。
pub struct EmptyPrinterLister;

impl PrinterLister for EmptyPrinterLister {
    /// 占位端口不返回任何打印机。
    fn list_printer_names(&self) -> Vec<String> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use ol_core::error::AppError;

    use super::{EmptyPrinterLister, FolderWatchPort, PrinterLister, UnavailableFolderWatch};

    #[test]
    fn should_report_unavailable_folder_watch() {
        let port = UnavailableFolderWatch;
        assert!(!port.is_watching());
        match port.start(Path::new("C:/watch")) {
            Err(AppError::Internal(message)) => {
                assert!(
                    message.contains("文件夹监控模块尚未接入"),
                    "实际：{message}"
                );
            }
            other => panic!("应返回未接入内部错误，实际：{other:?}"),
        }
        // 停止操作为空操作，不改变状态也不 panic。
        port.stop();
        assert!(!port.is_watching());
    }

    #[test]
    fn should_return_empty_printer_list() {
        let lister = EmptyPrinterLister;
        assert!(lister.list_printer_names().is_empty());
    }
}
