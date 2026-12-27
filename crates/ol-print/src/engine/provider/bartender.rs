//! BarTender 打印 Provider：经 COM 自动化驱动 `BarTender.Application` 打印标签。
//!
//! 核心逻辑对齐源 `BartenderPrintProviderImpl` 与 `BartenderUtils`：
//! - 模板来源：`tempPath` 指向已存在文件时复用，否则把 `labelTempData` 写入
//!   `%TEMP%/bartender-template-*.btw`（进程退出不删除，对齐源 `deleteOnExit` 语义的
//!   「进程存续期间保留」可观察行为）；
//! - COM 序列：持久单例 `BarTender.Application` → `Formats` → `Open(path,false,"")` →
//!   `PrintSetup` 属性 → `Printer=物理打印机名`；每次打印结束 `Close(0)` 并保留单例，
//!   `shutdown`/析构时 `Quit(false)`；
//! - 无数据直接 `PrintOut(false,false)`；单行模式逐行逐键 `SetNamedSubStringValue`
//!   （单键失败仅告警跳过）后每行 `PrintOut`；多列模式把数据写入 Excel 数据源文件后
//!   触发一次 `PrintOut`；
//! - `PrintOut` 按源 `RetryUtil.retryOnly` 重试 3 次（200/400ms 指数退避）；
//! - 整体 30 秒期限（源 `Future.get(30s)`）：每次 COM 调用使用剩余期限，超时返回
//!   `BarTender 打印超时` 并丢弃失效单例（下次打印重建，见 COM 端口超时语义）；
//! - 错误矩阵逐字对齐源：连接失败 / 打印失败（打印机连接）/ 打印失败 / 超时 /
//!   模板临时文件写入的系统异常 `打印服务异常:`。

use std::env;
use std::fs;
use std::path::{MAIN_SEPARATOR, Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ol_core::javacompat::floatdec::java_double_to_string;
use ol_core::javacompat::str::java_is_blank;
use ol_core::model::PrtToolType;
use ol_core::print::data::PrintData;
use ol_core::print::data::java_value_to_string;
use serde_json::Value;
use tracing::{error, info, warn};

use crate::engine::com::ComBackend;
use crate::engine::com::ComDeadline;
use crate::engine::com::ComError;
use crate::engine::com::ComObject;
use crate::engine::com::ComRetryPolicy;
use crate::engine::com::ComValue;
use crate::engine::com::excel;
use crate::engine::com::excel::CellValue;
use crate::engine::com::excel::ExcelFormat;
use crate::engine::com::retry_invoke;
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

/// BarTender 自动化 ProgID。
pub const BARTENDER_PROG_ID: &str = "BarTender.Application";

/// BarTender 打印整体超时（对齐源 `PRINT_TIMEOUT_MS = 30_000`）。
pub const BARTENDER_PRINT_TIMEOUT: Duration = Duration::from_secs(30);

/// 清理 COM 对象（`Close`/`Quit`）的有限等待时长；不占用打印期限。
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);

/// 临时模板文件前缀（对齐源 `Files.createTempFile("bartender-template-", ".btw")`）。
const TEMP_TEMPLATE_PREFIX: &str = "bartender-template-";

/// 数据源路径缺失文案（源 `validBarTenderDatasFile`，错误码 5000）。
const DATAS_PATH_MISSING: &str =
    "客户端配置文件数据源路径datasPath属性不存在,无法使用bartender多列打印,请检查配置文件信息";

/// 数据源文件名缺失文案（源 `validBarTenderDatasFile`，错误码 5000）。
const DATAS_FILE_NAME_MISSING: &str = "客户端配置文件数据源文件名datasFileName属性不存在,无法使用bartender多列打印,请检查配置文件信息";

/// 数据源写入失败文案（源 `multiPrintByWorkbook`，错误码 5000）。
const DATAS_WRITE_FAILED: &str = "写入 bartender 多列打印数据源文件失败";

/// 模板临时文件写入失败文案（源 `PrintSystemException("打印服务异常:", e)` 的可见消息）。
const TEMPLATE_WRITE_FAILED: &str = "打印服务异常:";

/// BarTender 单例会话：应用对象、格式集合与创建它们的后端。
///
/// 后端句柄随会话保存，`shutdown`/析构在无打印请求时也能调用 `Quit(false)`。
#[derive(Clone)]
struct BartenderSession {
    /// `BarTender.Application` 应用对象。
    app: ComObject,
    /// 应用 `Formats` 集合对象。
    formats: ComObject,
    /// 创建上述对象的 COM 后端。
    backend: Arc<dyn ComBackend>,
}

/// Provider 失败分类：按源异常类型矩阵映射为对用户可见的错误。
enum BartenderError {
    /// 业务错误（5000 + 源文案）。
    Business(String),
    /// 创建自动化对象失败（对应源 Jacob 链接/实例化失败）。
    Connect(ComError),
    /// 已建立对象后的 COM 调用错误（对应源 ComFailException）。
    Com(ComError),
    /// 非 COM 异常路径（如对象转换失败），对应源 `catch (Exception)` 的兜底文案。
    Unexpected,
}

impl From<ComError> for BartenderError {
    /// 把 COM 错误纳入 Provider 失败分类。
    ///
    /// 形参 `error`：COM 后端错误。
    fn from(error: ComError) -> Self {
        Self::Com(error)
    }
}

/// BarTender 打印 Provider。
pub struct BartenderPrintProvider {
    /// 持久单例会话槽（源 `btApp`/`btFormats` 静态字段）；`None` 表示尚未创建或已失效。
    session: Mutex<Option<BartenderSession>>,
    /// 临时模板目录（生产为系统临时目录，测试注入独占目录）。
    temp_dir: PathBuf,
    /// COM 瞬时故障重试策略（PrintOut 3 次、200/400ms）。
    retry: ComRetryPolicy,
}

impl BartenderPrintProvider {
    /// 创建 Provider：系统临时目录 + 源默认重试策略。
    pub fn new() -> Self {
        Self::with_options(env::temp_dir(), ComRetryPolicy::source())
    }

    /// 以注入的临时目录与重试策略创建 Provider（测试用，避免真实退避等待）。
    ///
    /// 形参 `temp_dir`：临时模板目录；
    /// 形参 `retry`：COM 重试策略。
    pub fn with_options(temp_dir: PathBuf, retry: ComRetryPolicy) -> Self {
        Self {
            session: Mutex::new(None),
            temp_dir,
            retry,
        }
    }

    /// 解析模板文件路径并回写 `temp_path`（对齐源 `resolveTemplatePath`）。
    ///
    /// `tempPath` 非空白且路径存在时直接复用（不读取文件）；否则校验 `labelTempData`
    /// 非空并把字节写入临时 `.btw` 文件（临时文件不删除）。
    ///
    /// 形参 `request`：打印请求，可能回写 `temp_path`。
    fn resolve_template_path(&self, request: &mut PrintRequest) -> Result<(), PrintError> {
        let reuse_existing = request
            .temp_path
            .as_deref()
            .is_some_and(|path| !java_is_blank(path) && Path::new(path).exists());
        if reuse_existing {
            return Ok(());
        }
        check_label_temp_data(request)?;
        let bytes = request.label_temp_data.as_deref().unwrap_or(&[]);
        match create_provider_temp_file(&self.temp_dir, TEMP_TEMPLATE_PREFIX, "btw", bytes) {
            Ok(path) => {
                request.temp_path = Some(path.display().to_string());
                Ok(())
            }
            Err(cause) => {
                error!(%cause, "Bartender 写入模板临时文件失败");
                Err(PrintError::system(TEMPLATE_WRITE_FAILED))
            }
        }
    }

    /// 执行完整 COM 打印流程（持有持久单例锁，串行化同类打印）。
    ///
    /// 形参 `template_path`：模板文件路径；
    /// 形参 `printer`：物理打印机名；
    /// 形参 `request`：打印请求（读取打印数据）；
    /// 形参 `env`：运行期端口与设置。
    fn print_with_com(
        &self,
        template_path: &Path,
        printer: &str,
        request: &PrintRequest,
        env: &PrintRuntime,
    ) -> Result<(), BartenderError> {
        let mut session_slot = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        let deadline = ComDeadline::new(BARTENDER_PRINT_TIMEOUT);
        let result = self.run_flow(
            template_path,
            printer,
            request,
            env,
            &deadline,
            &mut session_slot,
        );
        if matches!(
            &result,
            Err(BartenderError::Com(
                ComError::Timeout | ComError::ConnectionFailed(_)
            ))
        ) {
            // 整体期限耗尽或 STA 断开：旧句柄已失效，丢弃单例供下次打印重建。
            *session_slot = None;
        }
        result
    }

    /// 30 秒期限内的 COM 流程：取单例、打开模板、设置打印机、按模式打印并关闭模板。
    ///
    /// 形参 `template_path`：模板文件路径；
    /// 形参 `printer`：物理打印机名；
    /// 形参 `request`：打印请求；
    /// 形参 `env`：运行期端口与设置；
    /// 形参 `deadline`：整体期限；
    /// 形参 `session_slot`：持久单例槽。
    fn run_flow(
        &self,
        template_path: &Path,
        printer: &str,
        request: &PrintRequest,
        env: &PrintRuntime,
        deadline: &ComDeadline,
        session_slot: &mut Option<BartenderSession>,
    ) -> Result<(), BartenderError> {
        let backend = &env.com;
        let session = self.ensure_session(backend, deadline, session_slot)?;
        let format = backend
            .call(
                &session.formats,
                "Open",
                vec![
                    ComValue::String(template_path.display().to_string()),
                    ComValue::Bool(false),
                    ComValue::String(String::new()),
                ],
                remaining(deadline)?,
            )
            .map_err(BartenderError::Com)?
            .into_object()
            .map_err(|_| BartenderError::Unexpected)?;
        let outcome =
            self.print_open_format(backend.as_ref(), &format, printer, request, env, deadline);
        // finally：关闭当前标签格式；关闭失败只告警，不覆盖主流程错误（源 finally 抛出会
        // 覆盖原异常，此处按主错误优先，差异登记 parity）。
        let close_timeout = deadline.remaining().unwrap_or(CLEANUP_TIMEOUT);
        if let Err(cause) = backend.call(&format, "Close", vec![ComValue::Int(0)], close_timeout) {
            warn!(%cause, "关闭 BarTender 标签格式失败");
        }
        backend.release_object(&format);
        outcome
    }

    /// 取得持久单例；缺失时创建应用与 `Formats` 集合并登记。
    ///
    /// 形参 `backend`：COM 后端；
    /// 形参 `deadline`：整体期限；
    /// 形参 `session_slot`：持久单例槽。
    fn ensure_session(
        &self,
        backend: &Arc<dyn ComBackend>,
        deadline: &ComDeadline,
        session_slot: &mut Option<BartenderSession>,
    ) -> Result<BartenderSession, BartenderError> {
        if let Some(session) = session_slot.as_ref() {
            return Ok(session.clone());
        }
        let app = backend
            .create_object(BARTENDER_PROG_ID, remaining(deadline)?)
            .map_err(BartenderError::Connect)?;
        // 应用对象创建成功后，任何初始化失败都必须退出并释放，避免重试反复积累实例。
        let formats = match Self::formats_of(backend.as_ref(), &app, deadline) {
            Ok(formats) => formats,
            Err(failure) => {
                let cleanup_timeout = deadline.remaining().unwrap_or(CLEANUP_TIMEOUT);
                if let Err(cause) =
                    backend.call(&app, "Quit", vec![ComValue::Bool(false)], cleanup_timeout)
                {
                    warn!(%cause, "退出初始化失败的 BarTender 应用失败");
                }
                backend.release_object(&app);
                return Err(failure);
            }
        };
        let session = BartenderSession {
            app,
            formats,
            backend: Arc::clone(backend),
        };
        *session_slot = Some(session.clone());
        Ok(session)
    }

    /// 读取应用对象的 `Formats` 集合；失败时由调用方负责释放应用对象。
    ///
    /// 形参 `backend`：COM 后端；
    /// 形参 `app`：已创建的 BarTender 应用对象；
    /// 形参 `deadline`：整体期限。
    fn formats_of(
        backend: &dyn ComBackend,
        app: &ComObject,
        deadline: &ComDeadline,
    ) -> Result<ComObject, BartenderError> {
        let timeout = remaining(deadline)?;
        backend
            .get(app, "Formats", timeout)
            .map_err(BartenderError::Com)?
            .into_object()
            .map_err(|_| BartenderError::Unexpected)
    }

    /// 对已打开的标签格式执行打印：设置打印机，按数据/多列开关分流。
    ///
    /// 形参 `backend`：COM 后端；
    /// 形参 `format`：已打开的标签格式对象；
    /// 形参 `printer`：物理打印机名；
    /// 形参 `request`：打印请求；
    /// 形参 `env`：运行期端口与设置；
    /// 形参 `deadline`：整体期限。
    fn print_open_format(
        &self,
        backend: &dyn ComBackend,
        format: &ComObject,
        printer: &str,
        request: &PrintRequest,
        env: &PrintRuntime,
        deadline: &ComDeadline,
    ) -> Result<(), BartenderError> {
        let print_setup = backend
            .get(format, "PrintSetup", remaining(deadline)?)?
            .into_object()
            .map_err(|_| BartenderError::Unexpected)?;
        let printer_result = backend.put(
            &print_setup,
            "Printer",
            ComValue::String(printer.to_owned()),
            remaining(deadline)?,
        );
        backend.release_object(&print_setup);
        printer_result.map_err(BartenderError::Com)?;

        let rows = request.print_datas.as_deref().unwrap_or(&[]);
        if rows.is_empty() {
            return self.print_out(backend, format, deadline);
        }
        if env.settings.multicolumn_print {
            warn!("检测到客户端配置文件的bartender.openMultiPrint为true,bartender将采用多列打印");
            self.write_multicolumn_datasource(rows, env)?;
            return self.print_out(backend, format, deadline);
        }
        for row in rows {
            for (key, value) in row {
                let Some(value) = single_value(value) else {
                    warn!(key = %key, "跳过变量赋值失败：不支持的值类型");
                    continue;
                };
                match backend.call(
                    format,
                    "SetNamedSubStringValue",
                    vec![ComValue::String(key.clone()), value],
                    remaining(deadline)?,
                ) {
                    Ok(_) => {}
                    Err(ComError::Timeout) => return Err(BartenderError::Com(ComError::Timeout)),
                    Err(cause) => warn!(key = %key, %cause, "跳过变量赋值失败"),
                }
            }
            self.print_out(backend, format, deadline)?;
        }
        Ok(())
    }

    /// 触发一次 `PrintOut(false,false)`（按源重试策略重试瞬时故障）。
    ///
    /// 形参 `backend`：COM 后端；
    /// 形参 `format`：标签格式对象；
    /// 形参 `deadline`：整体期限。
    fn print_out(
        &self,
        backend: &dyn ComBackend,
        format: &ComObject,
        deadline: &ComDeadline,
    ) -> Result<(), BartenderError> {
        retry_invoke(self.retry, || {
            backend.call(
                format,
                "PrintOut",
                vec![ComValue::Bool(false), ComValue::Bool(false)],
                remaining(deadline)?,
            )
        })
        .map(|_| ())
        .map_err(BartenderError::Com)
    }

    /// 把打印数据写入多列数据源文件（对齐源 `validBarTenderDatasFile` +
    /// `multiPrintByWorkbook`）。
    ///
    /// 表头取首行键序；数据行按表头取值，`null` 写空白，其余按 Java `toString` 文本
    /// （日期值在数据层已规范为 `yyyy-MM-dd HH:mm:ss` 字符串）。
    ///
    /// 形参 `rows`：打印数据行；
    /// 形参 `env`：运行期设置（数据源目录/文件名与多列开关）。
    fn write_multicolumn_datasource(
        &self,
        rows: &[PrintData],
        env: &PrintRuntime,
    ) -> Result<(), BartenderError> {
        if env.settings.datas_path.is_empty() {
            return Err(BartenderError::Business(DATAS_PATH_MISSING.to_owned()));
        }
        let Some(file_name) = env
            .settings
            .datas_file_name
            .as_deref()
            .filter(|name| !name.is_empty())
        else {
            return Err(BartenderError::Business(DATAS_FILE_NAME_MISSING.to_owned()));
        };
        let directory = Path::new(&env.settings.datas_path);
        if !directory.exists()
            && let Err(cause) = fs::create_dir_all(directory)
        {
            warn!(path = %directory.display(), %cause, "创建数据源目录失败");
        }
        // 对齐源 `new File(datasPath + File.separator + fileName)` 的字符串拼接语义：
        // 绝对 fileName 不会替换数据源目录（`Path::join` 会），避免写到目录之外。
        let path = PathBuf::from(format!(
            "{}{MAIN_SEPARATOR}{file_name}",
            env.settings.datas_path
        ));
        let headers: Vec<String> = rows
            .first()
            .map(|row| row.keys().cloned().collect())
            .unwrap_or_default();
        let cells: Vec<Vec<CellValue>> = rows
            .iter()
            .map(|row| headers.iter().map(|key| cell_value(row.get(key))).collect())
            .collect();
        let format = ExcelFormat::for_file_name(file_name);
        if let Err(cause) = excel::write_multicolumn(&path, format, &headers, &cells) {
            error!(path = %path.display(), %cause, "写入 bartender 多列打印数据源文件失败");
            return Err(BartenderError::Business(DATAS_WRITE_FAILED.to_owned()));
        }
        Ok(())
    }

    /// 停机：`Quit(false)` 退出持久单例并释放对象。
    ///
    /// 形参 `timeout`：等待 `Quit` 的最长时间。
    fn quit(&self, timeout: Duration) {
        let mut session_slot = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(session) = session_slot.take() else {
            return;
        };
        if let Err(cause) =
            session
                .backend
                .call(&session.app, "Quit", vec![ComValue::Bool(false)], timeout)
        {
            warn!(%cause, "退出 BarTender 应用失败");
        }
        session.backend.release_object(&session.formats);
        session.backend.release_object(&session.app);
    }
}

impl Default for BartenderPrintProvider {
    /// 与 [`BartenderPrintProvider::new`] 等价。
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for BartenderPrintProvider {
    /// 析构兜底：尽力退出 BarTender；应用正常停机应先调用 [`PrintProvider::shutdown`]。
    fn drop(&mut self) {
        self.quit(CLEANUP_TIMEOUT);
    }
}

impl PrintProvider for BartenderPrintProvider {
    /// 返回 Bartender 工具类型。
    fn tool_type(&self) -> PrtToolType {
        PrtToolType::Bartender
    }

    /// 执行 BarTender 打印。
    ///
    /// 形参 `request`：打印请求，回写模板路径与物理打印机名；
    /// 形参 `env`：运行期端口与资源集合。
    fn print(&self, request: &mut PrintRequest, env: &PrintRuntime) -> Result<String, PrintError> {
        check_route_params(request)?;
        check_print_datas(request)?;
        self.resolve_template_path(request)?;
        let printer = require_print_name(request, &env.names)?;
        let template_path = request
            .temp_path
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_default();
        info!("Bartender 打印开始");
        match self.print_with_com(&template_path, &printer, request, env) {
            Ok(()) => {
                info!("Bartender 打印结束");
                Ok("打印成功".to_owned())
            }
            Err(failure) => {
                let error = map_failure(failure);
                error!(error = %error, "Bartender 打印失败");
                Err(error)
            }
        }
    }

    /// 停机钩子：退出 BarTender 持久单例。
    fn shutdown(&self) {
        self.quit(CLEANUP_TIMEOUT);
    }
}

/// 把 Provider 失败分类映射为源用户可见错误。
///
/// 形参 `failure`：内部失败分类。
fn map_failure(failure: BartenderError) -> PrintError {
    match failure {
        // 创建自动化对象失败：Jacob DLL 缺失/类未找到对应未注册；套间/服务启动失败
        // 同样归为连接失败（源 UnsatisfiedLinkError/NoClassDefFoundError 分支）。
        BartenderError::Connect(ComError::NotRegistered(_) | ComError::ConnectionFailed(_)) => {
            PrintError::system("连接 Bartender 失败，请检查 Jacob 与 Bartender 安装")
        }
        BartenderError::Connect(ComError::Timeout) => PrintError::system("BarTender 打印超时"),
        BartenderError::Connect(ComError::Invoke(_)) => {
            PrintError::system("BarTender 打印失败，请检查打印机连接")
        }
        // 已建立对象后的调用失败：源 ComFailException 分支（含 COM 套间断开）。
        BartenderError::Com(
            ComError::Invoke(_) | ComError::ConnectionFailed(_) | ComError::NotRegistered(_),
        ) => PrintError::system("BarTender 打印失败，请检查打印机连接"),
        BartenderError::Com(ComError::Timeout) => PrintError::system("BarTender 打印超时"),
        // 源 `catch (Exception)` 兜底（非 ComFail 的其它异常）。
        BartenderError::Unexpected => PrintError::system("BarTender 打印失败"),
        BartenderError::Business(message) => PrintError::business(CODE_UNKNOWN, message),
    }
}

/// 返回当前 COM 调用的剩余期限；整体期限耗尽时返回 [`ComError::Timeout`]。
///
/// 形参 `deadline`：整体打印期限。
fn remaining(deadline: &ComDeadline) -> Result<Duration, ComError> {
    deadline.remaining().ok_or(ComError::Timeout)
}

/// 把数据行值转换为 `SetNamedSubStringValue` 可接受的值（对齐源 `convertPrintValue`）。
///
/// 整数按 `Int` 传递；浮点转为 Java `Double.toString` 文本；字符串/布尔原样；`null`
/// 以 VT_NULL 传递；数组/对象无法被自动化容器接受，返回 `None` 由调用方告警跳过。
///
/// 形参 `value`：数据行中的 JSON 值。
fn single_value(value: &Value) -> Option<ComValue> {
    match value {
        Value::Null => Some(ComValue::Null),
        Value::Bool(flag) => Some(ComValue::Bool(*flag)),
        Value::Number(number) => number_to_value(number),
        Value::String(text) => Some(ComValue::String(text.clone())),
        Value::Array(_) | Value::Object(_) => None,
    }
}

/// 把 JSON 数字转换为 COM 值：i64 范围内为整数，其余按 Java 数字文本传递。
///
/// 形参 `number`：JSON 数字。
fn number_to_value(number: &serde_json::Number) -> Option<ComValue> {
    if let Some(value) = number.as_i64() {
        return Some(ComValue::Int(value));
    }
    if let Some(value) = number.as_u64() {
        return Some(match i64::try_from(value) {
            Ok(value) => ComValue::Int(value),
            Err(_) => ComValue::String(value.to_string()),
        });
    }
    number
        .as_f64()
        .map(|value| ComValue::String(java_double_to_string(value)))
}

/// 把数据行值转换为多列数据源单元格（源 `multiPrintByWorkbook` 的 `toString` 规则）。
///
/// 形参 `value`：按表头键取出的值；缺失/`null` 写空白单元格。
fn cell_value(value: Option<&Value>) -> CellValue {
    match value {
        None | Some(Value::Null) => CellValue::Blank,
        Some(value) => CellValue::Text(java_value_to_string(value)),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::single_value;
    use super::{BartenderPrintProvider, cell_value, remaining};
    use crate::engine::com::ComDeadline;
    use crate::engine::com::ComError;
    use crate::engine::com::ComRetryPolicy;
    use crate::engine::com::ComValue;
    use crate::engine::com::excel::CellValue;
    use crate::engine::error::PrintError;
    use crate::engine::provider::PrintProvider;
    use crate::engine::request::PrintRequest;
    use crate::fonts::test_support::TempDir;
    use ol_core::model::PrtToolType;
    use std::fs;
    use std::path::PathBuf;
    use std::time::Duration;

    /// 构造零退避、独占临时目录的 Provider。
    ///
    /// 形参 `dir`：临时目录。
    fn provider(dir: &TempDir) -> BartenderPrintProvider {
        BartenderPrintProvider::with_options(
            dir.path().to_path_buf(),
            ComRetryPolicy {
                attempts: 3,
                initial_backoff: Duration::ZERO,
            },
        )
    }

    #[test]
    fn should_expose_bartender_tool_type() {
        assert_eq!(
            BartenderPrintProvider::new().tool_type(),
            PrtToolType::Bartender
        );
    }

    #[test]
    fn should_convert_scalar_values_like_source() {
        assert_eq!(single_value(&json!(null)), Some(ComValue::Null));
        assert_eq!(single_value(&json!(true)), Some(ComValue::Bool(true)));
        assert_eq!(single_value(&json!(25)), Some(ComValue::Int(25)));
        assert_eq!(
            single_value(&json!(1.0)),
            Some(ComValue::String("1.0".to_owned()))
        );
        assert_eq!(
            single_value(&json!(1.5)),
            Some(ComValue::String("1.5".to_owned()))
        );
        assert_eq!(
            single_value(&json!("文本")),
            Some(ComValue::String("文本".to_owned()))
        );
        assert_eq!(single_value(&json!([1, 2])), None);
        assert_eq!(single_value(&json!({"a": 1})), None);
    }

    #[test]
    fn should_convert_cells_by_java_to_string() {
        assert_eq!(cell_value(None), CellValue::Blank);
        assert_eq!(cell_value(Some(&json!(null))), CellValue::Blank);
        assert_eq!(
            cell_value(Some(&json!("张三"))),
            CellValue::Text("张三".to_owned())
        );
        assert_eq!(
            cell_value(Some(&json!(25))),
            CellValue::Text("25".to_owned())
        );
        assert_eq!(
            cell_value(Some(&json!(1.5))),
            CellValue::Text("1.5".to_owned())
        );
        assert_eq!(
            cell_value(Some(&json!(true))),
            CellValue::Text("true".to_owned())
        );
    }

    #[test]
    fn should_reuse_existing_template_and_write_btw_otherwise() {
        let dir = TempDir::new("bartender-template");
        let provider = provider(&dir);
        let existing = dir.path().join("reuse.btw");
        fs::write(&existing, b"BTW").expect("写入既有模板应成功");
        let mut reuse = PrintRequest {
            temp_path: Some(existing.display().to_string()),
            label_temp_data: Some(b"OTHER".to_vec()),
            ..PrintRequest::default()
        };
        provider
            .resolve_template_path(&mut reuse)
            .expect("既有模板应复用");
        assert_eq!(reuse.temp_path.as_deref(), Some(existing.to_str().unwrap()));
        assert_eq!(fs::read(&existing).expect("读取既有模板应成功"), b"BTW");

        let mut missing = PrintRequest {
            label_temp_data: Some(b"BTW-FROM-BYTES".to_vec()),
            ..PrintRequest::default()
        };
        provider
            .resolve_template_path(&mut missing)
            .expect("缺失模板应写临时文件");
        let written = PathBuf::from(missing.temp_path.clone().expect("应回写模板路径"));
        assert!(written.starts_with(dir.path()));
        assert!(
            written
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("bartender-template-"))
        );
        assert_eq!(
            fs::read(&written).expect("读取临时模板应成功"),
            b"BTW-FROM-BYTES"
        );
        // `.btw` 临时文件不删除（对齐源 deleteOnExit 的进程存续期语义）。
        assert!(written.exists());

        // 空白路径按未传处理；缺字节时返回 4001。
        let mut blank = PrintRequest {
            temp_path: Some("   ".to_owned()),
            label_temp_data: Some(b"X".to_vec()),
            ..PrintRequest::default()
        };
        provider
            .resolve_template_path(&mut blank)
            .expect("空白路径应回退字节");
        assert_ne!(blank.temp_path.as_deref(), Some("   "));
        let mut absent = PrintRequest::default();
        assert_eq!(
            provider
                .resolve_template_path(&mut absent)
                .expect_err("缺模板应失败"),
            PrintError::business(4001, "参数 labelTempData 不能为空")
        );
    }

    #[test]
    fn should_report_timeout_when_deadline_expires() {
        assert_eq!(
            remaining(&ComDeadline::new(Duration::ZERO)),
            Err(ComError::Timeout)
        );
        let deadline = ComDeadline::new(Duration::from_secs(30));
        assert!(remaining(&deadline).is_ok());
    }
}
