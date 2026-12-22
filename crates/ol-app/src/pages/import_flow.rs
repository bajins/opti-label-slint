//! Excel 导入任务编排：把「读文件 → 解析 → 批量导入」收敛为统一结果分类。
//!
//! 核心逻辑：文件读取与解析失败属于文件级错误，走 `FileError`；解析器收集的行级/表头
//! 错误与导入服务返回的业务校验错误属于可展示明细，走 `ParseErrors`；只有全部通过才
//! 调用导入并产出 `Summary`。设计意图：供应商与供应商物料页面共享同一套结果路由，
//! 页面只需按结果枚举决定弹窗类型，无需重复区分 IO、解析与业务异常。

use std::fs;
use std::path::Path;

use ol_core::error::AppError;

/// 导入后台任务的最终结果分类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportTaskResult<S> {
    /// 导入成功，携带服务返回的摘要。
    Summary(S),
    /// 解析明细或导入业务校验错误，内容为换行分隔的多行错误明细。
    ParseErrors(String),
    /// 文件读取/解析失败或导入内部错误，携带诊断文本（界面展示固定友好文案）。
    FileError(String),
}

/// 执行导入任务的全部步骤并按错误来源归类结果。
///
/// 形参 `path`：待导入的 Excel 文件路径；
/// 形参 `parse`：解析文件字节的闭包，返回数据行与错误明细；
/// 形参 `import`：批量写入数据行的闭包，返回导入摘要。
pub fn run_import_task<T, S>(
    path: &Path,
    parse: impl FnOnce(&[u8]) -> Result<(Vec<T>, Vec<String>), AppError>,
    import: impl FnOnce(&[T]) -> Result<S, AppError>,
) -> ImportTaskResult<S> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => {
            return ImportTaskResult::FileError(format!("读取导入文件失败：{error}"));
        }
    };
    let (rows, errors) = match parse(&bytes) {
        Ok(parsed) => parsed,
        // 解析器抛出的业务/内部错误都属于文件无法解析，界面展示统一的 IO 失败文案。
        Err(AppError::Business(_, message)) | Err(AppError::Internal(message)) => {
            return ImportTaskResult::FileError(message);
        }
    };
    // 表头/行级错误由解析器收集；存在任一错误时中止导入并保留多行明细。
    if !errors.is_empty() {
        return ImportTaskResult::ParseErrors(errors.join("\n"));
    }
    match import(&rows) {
        Ok(summary) => ImportTaskResult::Summary(summary),
        // 导入服务的业务校验错误（重复、空白等）作为明细展示并截断。
        Err(AppError::Business(_, message)) => ImportTaskResult::ParseErrors(message),
        Err(AppError::Internal(message)) => ImportTaskResult::FileError(message),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;
    use std::time::Duration;

    use ol_core::error::{AppError, BusinessCode};

    use super::{ImportTaskResult, run_import_task};

    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// 创建本测试独占的临时目录。
    fn temp_dir() -> PathBuf {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ol-app-import-flow-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 删除测试临时目录；Windows 句柄延迟释放时有限重试。
    fn remove_temp_dir(dir: &Path) {
        for _ in 0..100 {
            if fs::remove_dir_all(dir).is_ok() {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn should_route_import_result_variants() {
        let dir = temp_dir();
        let path = dir.join("import.xlsx");
        fs::write(&path, b"content").unwrap();

        // 成功路径：读取实际文件字节并调用 parse/import，返回 Summary。
        let import_calls = Cell::new(0_u32);
        let result = run_import_task::<u8, usize>(
            &path,
            |bytes| {
                assert_eq!(bytes, b"content");
                Ok((vec![b'a', b'b'], Vec::new()))
            },
            |rows| {
                import_calls.set(import_calls.get() + 1);
                Ok(rows.len())
            },
        );
        assert_eq!(result, ImportTaskResult::Summary(2));
        assert_eq!(import_calls.get(), 1);

        // 解析错误非空：直接返回换行拼接明细，不调用 import。
        let import_called = Cell::new(false);
        let result = run_import_task::<u8, usize>(
            &path,
            |_| Ok((vec![1], vec!["第2行: A".to_owned(), "第3行: B".to_owned()])),
            |_| {
                import_called.set(true);
                Ok(0)
            },
        );
        assert_eq!(
            result,
            ImportTaskResult::ParseErrors("第2行: A\n第3行: B".to_owned())
        );
        assert!(!import_called.get());

        // import 业务错误（多行）→ ParseErrors 保留完整明细。
        let result = run_import_task::<u8, usize>(
            &path,
            |_| Ok((vec![1], Vec::new())),
            |_| {
                Err(AppError::business(
                    BusinessCode::BusinessError,
                    "第2行: 重复\n第3行: 为空",
                ))
            },
        );
        assert_eq!(
            result,
            ImportTaskResult::ParseErrors("第2行: 重复\n第3行: 为空".to_owned())
        );

        // import 内部错误 → FileError。
        let result = run_import_task::<u8, usize>(
            &path,
            |_| Ok((vec![1], Vec::new())),
            |_| Err(AppError::internal("数据库连接失败")),
        );
        assert_eq!(
            result,
            ImportTaskResult::FileError("数据库连接失败".to_owned())
        );

        // parse 业务/内部错误 → FileError，且不调用 import。
        for parse_error in [
            AppError::business(
                BusinessCode::BadRequest,
                "读取或解析导入文件失败,请检查文件是否可读及格式是否正确",
            ),
            AppError::internal("底层解析故障"),
        ] {
            let expected = parse_error.to_string();
            let import_called = Cell::new(false);
            let result = run_import_task::<u8, usize>(
                &path,
                |_| Err(parse_error),
                |_| {
                    import_called.set(true);
                    Ok(0)
                },
            );
            assert_eq!(result, ImportTaskResult::FileError(expected));
            assert!(!import_called.get());
        }

        // 文件不存在：FileError 且不调用 parse/import。
        let parse_called = Cell::new(false);
        let import_called = Cell::new(false);
        let result = run_import_task::<u8, usize>(
            &dir.join("missing.xlsx"),
            |_| {
                parse_called.set(true);
                Ok((Vec::new(), Vec::new()))
            },
            |_| {
                import_called.set(true);
                Ok(0)
            },
        );
        assert!(matches!(result, ImportTaskResult::FileError(_)));
        assert!(!parse_called.get());
        assert!(!import_called.get());

        remove_temp_dir(&dir);
    }
}
