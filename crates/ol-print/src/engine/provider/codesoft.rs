//! CodeSoft 打印 Provider：经 COM 自动化驱动 `Lppx2.Application` 打印标签。
//!
//! 核心逻辑对齐源 `CodeSoftPrintProviderImpl` 与 `CodeSoftUtils`：
//! - 模板来源：`tempPath` 指向已存在文件时复用（不删除），否则把 `labelTempData` 写入
//!   `%TEMP%/codesoft-template-*.lbl`，打印结束后删除 Provider 创建的临时文件；
//! - COM 序列：`Lppx2.Application` → `Documents` → `Open(绝对路径)`（`retryOnNull`
//!   3×200/400ms，返回空值判失败）→ `ActiveDocument` → `Printer` → `SwitchTo(打印机)`；
//! - 无数据直接 `PrintDocument(1)`；有数据时取 `Variables` → `FreeVariables`/`FormVariables`，
//!   每行每键 `Item(key).value(文本)`（单键失败仅告警跳过），每行 `PrintLabel(1,1,0,1,0,"")`，
//!   全部后 `FormFeed()`；`finally` 释放对象并 `CloseAll(1)`；
//! - 整体 60 秒期限（源 `CountDownLatch.await(60s)`）超时返回 `CodeSoft 打印超时`；
//! - 源把 CodeSoft 工具层的全部异常包装为业务错误
//!   `打印工具类型[CodeSoft]执行失败: CodeSoft, 错误: {msg}`，本实现保留该单层包装；
//!   COM 诊断文本作为 `{msg}` 一部分（错误源差异见 COM 端口 parity）。

use std::env;
use std::fs;
use std::path::absolute;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ol_core::javacompat::str::java_is_blank;
use ol_core::model::PrtToolType;
use ol_core::print::data::java_value_to_string;
use serde_json::Value;
use tracing::{error, info, warn};

use crate::engine::com::ComBackend;
use crate::engine::com::ComDeadline;
use crate::engine::com::ComError;
use crate::engine::com::ComObject;
use crate::engine::com::ComRetryPolicy;
use crate::engine::com::ComValue;
use crate::engine::com::retry_on_null;
use crate::engine::error::CODE_UNKNOWN;
use crate::engine::error::PrintError;
use crate::engine::provider::PrintProvider;
use crate::engine::provider::PrintRuntime;
use crate::engine::provider::check_label_temp_data;
use crate::engine::provider::check_print_datas;
use crate::engine::provider::check_route_params;
use crate::engine::provider::create_provider_temp_file;
use crate::engine::provider::require_print_name;
use crate::engine::request::PrintRequest;

/// CodeSoft 自动化 ProgID。
pub const CODESOFT_PROG_ID: &str = "Lppx2.Application";

/// CodeSoft 打印整体超时（对齐源 `CODESOFT_OLE_TIMEOUT_MS = 60_000`）。
pub const CODESOFT_PRINT_TIMEOUT: Duration = Duration::from_secs(60);

/// 清理 COM 对象（`CloseAll`）的有限等待时长；不占用打印期限。
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);

/// 临时模板文件前缀（对齐源 `Files.createTempFile("codesoft-template-", ".lbl")`）。
const TEMP_TEMPLATE_PREFIX: &str = "codesoft-template-";

/// 模板临时文件写入失败文案（源 `PrintSystemException("打印服务异常:", e)` 的可见消息）。
const TEMPLATE_WRITE_FAILED: &str = "打印服务异常:";

/// 活动文档不可用文案（源 `CodeSoftUtils.initialize` 的固定消息）。
const ACTIVE_DOCUMENT_FAILED: &str =
    "获取打印模板控件属性失败，请用codesoft软件调试后，重新上传模板重试";

/// 一次 CodeSoft 文档打印的只读上下文：聚合多个只读形参，保持方法签名精简。
struct CodeSoftContext<'a> {
    /// COM 后端。
    backend: &'a dyn ComBackend,
    /// 根自动化对象（`ActiveDocument` 来源）。
    root: &'a ComObject,
    /// 文档集合对象（`Open`/`CloseAll`）。
    documents: &'a ComObject,
    /// 模板文件路径。
    file: &'a Path,
    /// 物理打印机名。
    printer: &'a str,
    /// 打印请求。
    request: &'a PrintRequest,
    /// 整体期限。
    deadline: &'a ComDeadline,
}

/// CodeSoft 工具层失败：整体超时与具体失败消息（由 Provider 按源口径包装）。
enum CodeSoftError {
    /// 整体期限耗尽（源 `CountDownLatch.await` 超时）。
    Timeout,
    /// 工具层具体失败消息（源 `e.getMessage()`）。
    Message(String),
}

impl From<ComError> for CodeSoftError {
    /// 把 COM 错误折算为工具层失败：期限耗尽单独分类，其余保留诊断文本。
    ///
    /// 形参 `error`：COM 后端错误。
    fn from(error: ComError) -> Self {
        match error {
            ComError::Timeout => Self::Timeout,
            other => Self::Message(other.to_string()),
        }
    }
}

/// CodeSoft 打印 Provider。
pub struct CodeSoftPrintProvider {
    /// 临时模板目录（生产为系统临时目录，测试注入独占目录）。
    temp_dir: PathBuf,
    /// COM 瞬时故障重试策略（`retryOnNull` 3 次、200/400ms）。
    retry: ComRetryPolicy,
}

impl CodeSoftPrintProvider {
    /// 创建 Provider：系统临时目录 + 源默认重试策略。
    pub fn new() -> Self {
        Self::with_options(env::temp_dir(), ComRetryPolicy::source())
    }

    /// 以注入的临时目录与重试策略创建 Provider（测试用，避免真实退避等待）。
    ///
    /// 形参 `temp_dir`：临时模板目录；
    /// 形参 `retry`：COM 重试策略。
    pub fn with_options(temp_dir: PathBuf, retry: ComRetryPolicy) -> Self {
        Self { temp_dir, retry }
    }

    /// 解析模板路径并返回（路径，是否 Provider 创建）。
    ///
    /// `tempPath` 非空白且路径存在时复用；否则校验 `labelTempData` 非空并写入临时
    /// `.lbl` 文件。Provider 创建的临时文件由调用方在打印结束后删除。
    ///
    /// 形参 `request`：打印请求，可能回写 `temp_path`。
    fn resolve_template_path(
        &self,
        request: &mut PrintRequest,
    ) -> Result<(PathBuf, bool), PrintError> {
        let reuse_existing = request
            .temp_path
            .as_deref()
            .is_some_and(|path| !java_is_blank(path) && Path::new(path).exists());
        if reuse_existing && let Some(path) = request.temp_path.as_deref() {
            return Ok((PathBuf::from(path), false));
        }
        check_label_temp_data(request)?;
        let bytes = request.label_temp_data.as_deref().unwrap_or(&[]);
        match create_provider_temp_file(&self.temp_dir, TEMP_TEMPLATE_PREFIX, "lbl", bytes) {
            Ok(path) => {
                request.temp_path = Some(path.display().to_string());
                Ok((path, true))
            }
            Err(cause) => {
                error!(%cause, "CodeSoft 写入模板临时文件失败");
                Err(PrintError::system(TEMPLATE_WRITE_FAILED))
            }
        }
    }

    /// 在整体期限内的 COM 流程：创建根自动化对象并在结束时释放。
    ///
    /// 形参 `file`：模板文件路径；
    /// 形参 `printer`：物理打印机名；
    /// 形参 `request`：打印请求；
    /// 形参 `env`：运行期端口与设置；
    /// 形参 `deadline`：整体期限。
    fn print_with_com(
        &self,
        file: &Path,
        printer: &str,
        request: &PrintRequest,
        env: &PrintRuntime,
        deadline: &ComDeadline,
    ) -> Result<(), CodeSoftError> {
        let backend = env.com.as_ref();
        let root = backend.create_object(CODESOFT_PROG_ID, remaining(deadline)?)?;
        let result = self.initialize(backend, &root, file, printer, request, deadline);
        backend.release_object(&root);
        result
    }

    /// 初始化文档并执行打印（对齐源 `CodeSoftUtils.initialize` 的 `finally CloseAll(1)`）。
    ///
    /// 形参 `backend`：COM 后端；
    /// 形参 `root`：根自动化对象；
    /// 形参 `file`：模板文件路径；
    /// 形参 `printer`：物理打印机名；
    /// 形参 `request`：打印请求；
    /// 形参 `deadline`：整体期限。
    fn initialize(
        &self,
        backend: &dyn ComBackend,
        root: &ComObject,
        file: &Path,
        printer: &str,
        request: &PrintRequest,
        deadline: &ComDeadline,
    ) -> Result<(), CodeSoftError> {
        let documents = backend
            .call(root, "Documents", Vec::new(), remaining(deadline)?)?
            .into_object()?;
        let mut owned = Vec::new();
        let mut active_document = None;
        let context = CodeSoftContext {
            backend,
            root,
            documents: &documents,
            file,
            printer,
            request,
            deadline,
        };
        let result = self.run_document(&context, &mut owned, &mut active_document);
        // finally（对齐源 `CodeSoftUtils.initialize`）：先逆序释放工具层对象，再关闭全部文档，
        // 最后释放活动文档与文档集合；清理失败只告警，不覆盖主流程错误。
        for object in owned.iter().rev() {
            backend.release_object(object);
        }
        let close_timeout = deadline.remaining().unwrap_or(CLEANUP_TIMEOUT);
        if let Err(cause) = backend.call(
            &documents,
            "CloseAll",
            vec![ComValue::Int(1)],
            close_timeout,
        ) {
            warn!(%cause, "关闭 CodeSoft 文档失败");
        }
        if let Some(active) = active_document {
            backend.release_object(&active);
        }
        backend.release_object(&documents);
        result
    }

    /// 打开模板、切换打印机并按数据打印（失败时保留具体消息）。
    ///
    /// 形参 `context`：只读打印上下文（后端、对象、模板、打印机、请求与期限）；
    /// 形参 `owned`：工具层创建、需在 `finally` 先释放的对象（源 closeQuietly 顺序）；
    /// 形参 `active_document`：活动文档输出槽，由 `finally` 在 CloseAll 之后释放。
    fn run_document(
        &self,
        context: &CodeSoftContext<'_>,
        owned: &mut Vec<ComObject>,
        active_document: &mut Option<ComObject>,
    ) -> Result<(), CodeSoftError> {
        let backend = context.backend;
        let root = context.root;
        let documents = context.documents;
        let file = context.file;
        let printer = context.printer;
        let request = context.request;
        let deadline = context.deadline;
        // 源先校验 File.canRead（缺失/目录等不可读场景在 Open 之前失败）。
        if !file.is_file() {
            return Err(CodeSoftError::Message(format!(
                "Read file fail: {}",
                file.display()
            )));
        }
        let absolute_path = absolute(file).unwrap_or_else(|_| file.to_path_buf());
        let open = retry_on_null(self.retry, || {
            backend.call(
                documents,
                "Open",
                vec![ComValue::String(absolute_path.display().to_string())],
                remaining(deadline)?,
            )
        })?;
        let Some(opened) = open else {
            return Err(CodeSoftError::Message(format!(
                "Open file fail: {}",
                absolute_path.display()
            )));
        };
        // 源丢弃 Open 返回的 Variant 依赖 GC；Rust 显式登记文档对象，finally 释放句柄。
        if let ComValue::Object(document) = opened {
            owned.push(document);
        }
        let active = backend
            .call(root, "ActiveDocument", Vec::new(), remaining(deadline)?)?
            .into_object()
            .map_err(|_| CodeSoftError::Message(ACTIVE_DOCUMENT_FAILED.to_owned()))?;
        *active_document = Some(active.clone());

        let printer_object = backend
            .call(&active, "Printer", Vec::new(), remaining(deadline)?)?
            .into_object()?;
        let switch_result = backend.call(
            &printer_object,
            "SwitchTo",
            vec![ComValue::String(printer.to_owned())],
            remaining(deadline)?,
        );
        owned.push(printer_object);
        switch_result?;

        let rows = request.print_datas.as_deref().unwrap_or(&[]);
        if rows.is_empty() {
            let printed = retry_on_null(self.retry, || {
                backend.call(
                    &active,
                    "PrintDocument",
                    vec![ComValue::Int(1)],
                    remaining(deadline)?,
                )
            })?;
            if printed.is_none() {
                return Err(CodeSoftError::Message("Print fail!".to_owned()));
            }
            return Ok(());
        }

        // 每个对象取得后立即登记释放，任一后续获取失败都不会泄漏已取得的对象。
        let variables = backend
            .call(&active, "Variables", Vec::new(), remaining(deadline)?)?
            .into_object()?;
        owned.push(variables.clone());
        let free_variables = backend
            .call(
                &variables,
                "FreeVariables",
                Vec::new(),
                remaining(deadline)?,
            )?
            .into_object()?;
        owned.push(free_variables.clone());
        let form_variables = backend
            .call(
                &variables,
                "FormVariables",
                Vec::new(),
                remaining(deadline)?,
            )?
            .into_object()?;
        owned.push(form_variables.clone());

        for (index, row) in rows.iter().enumerate() {
            for (key, value) in row {
                let text = row_value_text(value);
                self.set_variable(
                    backend,
                    &free_variables,
                    key,
                    &text,
                    deadline,
                    "设置自由变量值失败",
                )?;
                self.set_variable(
                    backend,
                    &form_variables,
                    key,
                    &text,
                    deadline,
                    "设置表单变量值失败",
                )?;
            }
            // PrintLabel 参数：[数量, 重复次数, 0, 1, 0, ""]（对齐源）。
            let quantity = vec![
                ComValue::Int(1),
                ComValue::Int(1),
                ComValue::Int(0),
                ComValue::Int(1),
                ComValue::Int(0),
                ComValue::String(String::new()),
            ];
            let printed = retry_on_null(self.retry, || {
                backend.call(
                    &active,
                    "PrintLabel",
                    quantity.clone(),
                    remaining(deadline)?,
                )
            })?;
            if printed.is_none() {
                return Err(CodeSoftError::Message(format!(
                    "Print fail! 第{index}条数据"
                )));
            }
        }
        let _ = retry_on_null(self.retry, || {
            backend.call(&active, "FormFeed", Vec::new(), remaining(deadline)?)
        })?;
        Ok(())
    }

    /// 设置单个自由/表单变量值（`Item(key).value(文本)`）。
    ///
    /// 单键失败（含 `Item` 取不到对象或 `value` 写入失败）仅告警跳过；整体期限耗尽
    /// 作为超时向上传播（源挂起由外层 60 秒等待兜底）。
    ///
    /// 形参 `backend`：COM 后端；
    /// 形参 `collection`：自由/表单变量集合对象；
    /// 形参 `key`：变量名；
    /// 形参 `text`：变量值文本；
    /// 形参 `deadline`：整体期限；
    /// 形参 `warning`：失败告警文案。
    fn set_variable(
        &self,
        backend: &dyn ComBackend,
        collection: &ComObject,
        key: &str,
        text: &str,
        deadline: &ComDeadline,
        warning: &str,
    ) -> Result<(), CodeSoftError> {
        let timeout = remaining(deadline)?;
        let item = match backend.call(
            collection,
            "Item",
            vec![ComValue::String(key.to_owned())],
            timeout,
        ) {
            Ok(value) => match value.into_object() {
                Ok(object) => object,
                Err(cause) => {
                    warn!(key = %key, %cause, "{warning}");
                    return Ok(());
                }
            },
            Err(ComError::Timeout) => return Err(CodeSoftError::Timeout),
            Err(cause) => {
                warn!(key = %key, %cause, "{warning}");
                return Ok(());
            }
        };
        let timeout = remaining(deadline)?;
        // 源 SWT `OleAutomation.invoke("value", ...)` 以 METHOD|PROPERTYGET 写入参数化属性；
        // 不使用 PROPERTYPUT，避免只接受方法调用的 CodeSoft 版本报 DISP_E_MEMBERNOTFOUND。
        let result = backend.call(
            &item,
            "value",
            vec![ComValue::String(text.to_owned())],
            timeout,
        );
        backend.release_object(&item);
        match result {
            Ok(_) => Ok(()),
            Err(ComError::Timeout) => Err(CodeSoftError::Timeout),
            Err(cause) => {
                warn!(key = %key, %cause, "{warning}");
                Ok(())
            }
        }
    }
}

impl Default for CodeSoftPrintProvider {
    /// 与 [`CodeSoftPrintProvider::new`] 等价。
    fn default() -> Self {
        Self::new()
    }
}

impl PrintProvider for CodeSoftPrintProvider {
    /// 返回 CodeSoft 工具类型。
    fn tool_type(&self) -> PrtToolType {
        PrtToolType::CodeSoft
    }

    /// 执行 CodeSoft 打印。
    ///
    /// 形参 `request`：打印请求，回写模板路径与物理打印机名；
    /// 形参 `env`：运行期端口与资源集合。
    fn print(&self, request: &mut PrintRequest, env: &PrintRuntime) -> Result<String, PrintError> {
        info!("CodeSoft 打印开始");
        check_route_params(request)?;
        check_print_datas(request)?;
        let (template_path, provider_created) = self.resolve_template_path(request)?;
        let result = (|| -> Result<String, PrintError> {
            let printer = require_print_name(request, &env.names)?;
            let deadline = ComDeadline::new(CODESOFT_PRINT_TIMEOUT);
            match self.print_with_com(&template_path, &printer, request, env, &deadline) {
                Ok(()) => Ok("打印成功".to_owned()),
                Err(CodeSoftError::Timeout) => Err(PrintError::system("CodeSoft 打印超时")),
                Err(CodeSoftError::Message(message)) => Err(PrintError::business(
                    CODE_UNKNOWN,
                    format!("打印工具类型[CodeSoft]执行失败: CodeSoft, 错误: {message}"),
                )),
            }
        })();
        // finally：仅删除 Provider 创建的临时模板文件；删除失败只告警。
        if provider_created && let Err(cause) = fs::remove_file(&template_path) {
            warn!(path = %template_path.display(), %cause, "清理 CodeSoft 模板临时文件失败");
        }
        result
    }
}

/// 返回当前 COM 调用的剩余期限；整体期限耗尽时返回 [`ComError::Timeout`]。
///
/// 形参 `deadline`：整体打印期限。
fn remaining(deadline: &ComDeadline) -> Result<Duration, ComError> {
    deadline.remaining().ok_or(ComError::Timeout)
}

/// 把数据行值转换为 CodeSoft 变量文本（对齐源 `DateUtils.format`/`String.valueOf` 分支）。
///
/// `null` 输出空串；其他值按 Java `toString` 文本（日期值在数据层已规范为
/// `yyyy-MM-dd HH:mm:ss` 字符串）。
///
/// 形参 `value`：数据行中的 JSON 值。
fn row_value_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        other => java_value_to_string(other),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::Duration;

    use ol_core::model::PrtToolType;
    use serde_json::json;

    use super::{CodeSoftPrintProvider, row_value_text};
    use crate::engine::com::ComRetryPolicy;
    use crate::engine::error::PrintError;
    use crate::engine::provider::PrintProvider;
    use crate::engine::request::PrintRequest;
    use crate::fonts::test_support::TempDir;

    /// 构造零退避、独占临时目录的 Provider。
    ///
    /// 形参 `dir`：临时目录。
    fn provider(dir: &TempDir) -> CodeSoftPrintProvider {
        CodeSoftPrintProvider::with_options(
            dir.path().to_path_buf(),
            ComRetryPolicy {
                attempts: 3,
                initial_backoff: Duration::ZERO,
            },
        )
    }

    #[test]
    fn should_expose_codesoft_tool_type() {
        assert_eq!(
            CodeSoftPrintProvider::new().tool_type(),
            PrtToolType::CodeSoft
        );
    }

    #[test]
    fn should_convert_row_values_like_java_to_string() {
        assert_eq!(row_value_text(&json!(null)), "");
        assert_eq!(row_value_text(&json!("Zh")), "Zh");
        assert_eq!(row_value_text(&json!(25)), "25");
        assert_eq!(row_value_text(&json!(1.5)), "1.5");
        assert_eq!(row_value_text(&json!(1.0)), "1.0");
        assert_eq!(row_value_text(&json!(true)), "true");
        assert_eq!(row_value_text(&json!([1, 2])), "[1, 2]");
    }

    #[test]
    fn should_reuse_existing_template_and_write_lbl_otherwise() {
        let dir = TempDir::new("codesoft-template");
        let provider = provider(&dir);
        let existing = dir.path().join("reuse.lbl");
        fs::write(&existing, b"LBL").expect("写入既有模板应成功");
        let mut reuse = PrintRequest {
            temp_path: Some(existing.display().to_string()),
            label_temp_data: Some(b"OTHER".to_vec()),
            ..PrintRequest::default()
        };
        let (path, created) = provider
            .resolve_template_path(&mut reuse)
            .expect("既有模板应复用");
        assert_eq!(path, existing);
        assert!(!created);
        assert_eq!(fs::read(&existing).expect("读取既有模板应成功"), b"LBL");

        let mut missing = PrintRequest {
            label_temp_data: Some(b"LBL-FROM-BYTES".to_vec()),
            ..PrintRequest::default()
        };
        let (written, created) = provider
            .resolve_template_path(&mut missing)
            .expect("缺失模板应写临时文件");
        assert!(created);
        assert!(written.starts_with(dir.path()));
        assert!(
            written
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("codesoft-template-"))
        );
        assert_eq!(
            fs::read(&written).expect("读取临时模板应成功"),
            b"LBL-FROM-BYTES"
        );
        assert_eq!(
            missing.temp_path.as_deref(),
            Some(written.display().to_string().as_str())
        );

        let mut absent = PrintRequest::default();
        assert_eq!(
            provider
                .resolve_template_path(&mut absent)
                .expect_err("缺模板应失败"),
            PrintError::business(4001, "参数 labelTempData 不能为空")
        );
    }
}
