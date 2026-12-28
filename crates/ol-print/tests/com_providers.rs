//! BarTender / CodeSoft Provider 端到端测试：假 COM 后端断言完整调用序列、重试、超时、
//! 错误文案与多列数据源写入。
//!
//! 真实 BarTender/CodeSoft 未安装时本文件全部用例仍可运行：`FakeCom` 按成员名返回对象/
//! 空值/注入错误，并记录 `ComCall` 供序列断言；多列数据源文件由 calamine 读回校验。

use std::fs;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use calamine::{Data, Reader as _, open_workbook_auto};
use ol_core::error::AppError;
use ol_core::print::dispatch::RawPrinterBackend;
use ol_print::engine::{
    BartenderPrintProvider, BitmapPrinterBackend, CodeSoftPrintProvider, ComBackend, ComCall,
    ComError, ComObject, ComRetryPolicy, ComValue, DocPrinterBackend, HtmlRenderer,
    PrintCallbackExecutor, PrintDispatcher, PrintError, PrintPage, PrintProvider,
    PrintQueueService, PrintRequest, PrintRuntime, PrintSettings, PrintTaskManager, PrinterCatalog,
    PrinterNameCache, RenderBackends, UnavailableHtmlRenderer,
};
use ol_print::fonts::{FontConfig, FontRegistry};
use serde_json::{Value, json};

/// BarTender ProgID（测试期望值）。
const BARTENDER_PROG_ID: &str = "BarTender.Application";

/// CodeSoft ProgID（测试期望值）。
const CODESOFT_PROG_ID: &str = "Lppx2.Application";

/// 测试临时目录序号，保证并行用例互不干扰。
static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

/// 测试独占临时目录，析构时尽力清理。
struct TempDir {
    /// 目录绝对路径。
    path: PathBuf,
}

impl TempDir {
    /// 创建临时目录。
    ///
    /// 形参 `label`：目录名后缀，便于定位失败用例。
    fn new(label: &str) -> Self {
        let sequence = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ol-com-providers-{}-{sequence}-{label}",
            process::id()
        ));
        fs::create_dir_all(&path).expect("创建测试临时目录");
        Self { path }
    }

    /// 返回临时目录路径。
    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// 注入的失败规则：成员名 + 剩余触发次数 + 错误。
struct FailureRule {
    /// 成员名（Get/Put/Invoke 共用）。
    member: String,
    /// 剩余触发次数。
    remaining: usize,
    /// 返回的错误。
    error: ComError,
}

/// 注入的返回值规则：成员名 + 剩余次数 + 固定返回值（用于构造非对象结果）。
struct ValueRule {
    /// 成员名。
    member: String,
    /// 剩余次数。
    remaining: usize,
    /// 固定返回值。
    value: ComValue,
}

/// 注入的空值规则：成员名 + 剩余返回 `VT_NULL` 的次数。
struct NullRule {
    /// 成员名。
    member: String,
    /// 剩余次数。
    remaining: usize,
}

/// 假 COM 后端：按成员名返回对象/空值，可注入错误并记录调用。
#[derive(Default)]
struct FakeCom {
    /// 调用记录。
    calls: Mutex<Vec<ComCall>>,
    /// 对象 ID 分配器。
    next_id: AtomicU64,
    /// 失败规则。
    failures: Mutex<Vec<FailureRule>>,
    /// 空值规则。
    nulls: Mutex<Vec<NullRule>>,
    /// 固定返回值规则。
    values: Mutex<Vec<ValueRule>>,
    /// 创建对象失败注入。
    create_failure: Mutex<Option<ComError>>,
}

impl FakeCom {
    /// 创建假后端。
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// 记录一次调用。
    ///
    /// 形参 `call`：调用记录。
    fn record(&self, call: ComCall) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call);
    }

    /// 返回调用记录快照。
    fn calls(&self) -> Vec<ComCall> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// 注入成员失败（Get/Put/Invoke 共用）。
    ///
    /// 形参 `member`：成员名；
    /// 形参 `times`：触发次数；
    /// 形参 `error`：返回的错误。
    fn fail(&self, member: &str, times: usize, error: ComError) {
        self.failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(FailureRule {
                member: member.to_owned(),
                remaining: times,
                error,
            });
    }

    /// 注入成员返回 `VT_NULL`。
    ///
    /// 形参 `member`：成员名；
    /// 形参 `times`：返回空值的次数。
    fn null(&self, member: &str, times: usize) {
        self.nulls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(NullRule {
                member: member.to_owned(),
                remaining: times,
            });
    }

    /// 注入成员固定返回值（优先于默认对象/空 Variant）。
    ///
    /// 形参 `member`：成员名；
    /// 形参 `times`：生效次数；
    /// 形参 `value`：固定返回值。
    fn return_value(&self, member: &str, times: usize, value: ComValue) {
        self.values
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(ValueRule {
                member: member.to_owned(),
                remaining: times,
                value,
            });
    }

    /// 取用一次固定返回值规则。
    ///
    /// 形参 `member`：成员名。
    fn take_value(&self, member: &str) -> Option<ComValue> {
        let mut rules = self.values.lock().unwrap_or_else(PoisonError::into_inner);
        for rule in rules.iter_mut() {
            if rule.member == member && rule.remaining > 0 {
                rule.remaining -= 1;
                return Some(rule.value.clone());
            }
        }
        None
    }

    /// 注入创建对象失败。
    ///
    /// 形参 `error`：返回的错误。
    fn fail_create(&self, error: ComError) {
        *self
            .create_failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(error);
    }

    /// 取用一次成员失败规则。
    ///
    /// 形参 `member`：成员名。
    fn take_failure(&self, member: &str) -> Option<ComError> {
        let mut rules = self.failures.lock().unwrap_or_else(PoisonError::into_inner);
        for rule in rules.iter_mut() {
            if rule.member == member && rule.remaining > 0 {
                rule.remaining -= 1;
                return Some(rule.error.clone());
            }
        }
        None
    }

    /// 取用一次成员空值规则。
    ///
    /// 形参 `member`：成员名。
    fn take_null(&self, member: &str) -> bool {
        let mut rules = self.nulls.lock().unwrap_or_else(PoisonError::into_inner);
        for rule in rules.iter_mut() {
            if rule.member == member && rule.remaining > 0 {
                rule.remaining -= 1;
                return true;
            }
        }
        false
    }

    /// 分配一个对象句柄。
    ///
    /// 形参 `label`：诊断标签。
    fn object(&self, label: impl Into<String>) -> ComObject {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        ComObject::new(id, label)
    }
}

impl ComBackend for FakeCom {
    /// 假后端恒可探测。
    ///
    /// 形参 `_prog_id`：ProgID（未使用）。
    fn is_available(&self, _prog_id: &str) -> bool {
        true
    }

    /// 记录并创建目标 ProgID 对象；可注入失败。
    ///
    /// 形参 `prog_id`：ProgID；
    /// 形参 `_timeout`：调用超时（未使用）。
    fn create_object(&self, prog_id: &str, _timeout: Duration) -> Result<ComObject, ComError> {
        self.record(ComCall::Create {
            prog_id: prog_id.to_owned(),
        });
        if let Some(error) = self
            .create_failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            return Err(error);
        }
        match prog_id {
            BARTENDER_PROG_ID | CODESOFT_PROG_ID => Ok(self.object(prog_id)),
            other => Err(ComError::NotRegistered(other.to_owned())),
        }
    }

    /// 记录并返回对象属性；可注入失败或空值。
    ///
    /// 形参 `object`：目标对象；
    /// 形参 `name`：属性名；
    /// 形参 `_timeout`：调用超时（未使用）。
    fn get(
        &self,
        object: &ComObject,
        name: &str,
        _timeout: Duration,
    ) -> Result<ComValue, ComError> {
        self.record(ComCall::Get {
            object: object.clone(),
            name: name.to_owned(),
        });
        if let Some(error) = self.take_failure(name) {
            return Err(error);
        }
        if self.take_null(name) {
            return Ok(ComValue::Null);
        }
        if let Some(value) = self.take_value(name) {
            return Ok(value);
        }
        Ok(ComValue::Object(self.object(format!(
            "{}.{}",
            object.label(),
            name
        ))))
    }

    /// 记录属性写入；可注入失败。
    ///
    /// 形参 `object`：目标对象；
    /// 形参 `name`：属性名；
    /// 形参 `value`：写入值；
    /// 形参 `_timeout`：调用超时（未使用）。
    fn put(
        &self,
        object: &ComObject,
        name: &str,
        value: ComValue,
        _timeout: Duration,
    ) -> Result<(), ComError> {
        self.record(ComCall::Put {
            object: object.clone(),
            name: name.to_owned(),
            value,
        });
        if let Some(error) = self.take_failure(name) {
            return Err(error);
        }
        Ok(())
    }

    /// 记录方法调用：`Open`/`Item` 返回对象，其余返回空 Variant；可注入失败或空值。
    ///
    /// 形参 `object`：目标对象；
    /// 形参 `name`：方法名；
    /// 形参 `args`：参数；
    /// 形参 `_timeout`：调用超时（未使用）。
    fn call(
        &self,
        object: &ComObject,
        name: &str,
        args: Vec<ComValue>,
        _timeout: Duration,
    ) -> Result<ComValue, ComError> {
        self.record(ComCall::Invoke {
            object: object.clone(),
            name: name.to_owned(),
            args,
        });
        if let Some(error) = self.take_failure(name) {
            return Err(error);
        }
        if self.take_null(name) {
            return Ok(ComValue::Null);
        }
        if let Some(value) = self.take_value(name) {
            return Ok(value);
        }
        match name {
            // CodeSoft 经 `invoke`（METHOD|PROPERTYGET）取集合/文档/打印机对象；
            // `Open`/`Item` 为方法调用，均返回子对象。
            "Open" | "Item" | "Documents" | "ActiveDocument" | "Printer" | "Variables"
            | "FreeVariables" | "FormVariables" => Ok(ComValue::Object(self.object(format!(
                "{}.{}",
                object.label(),
                name
            )))),
            _ => Ok(ComValue::Empty),
        }
    }

    /// 记录对象释放。
    ///
    /// 形参 `object`：待释放对象。
    fn release_object(&self, object: &ComObject) {
        self.record(ComCall::Release {
            object: object.clone(),
        });
    }
}

/// 零退避重试策略（测试不产生真实等待）。
fn instant_retry() -> ComRetryPolicy {
    ComRetryPolicy {
        attempts: 3,
        initial_backoff: Duration::ZERO,
    }
}

/// 无操作 RAW 后端。
struct NoopRaw;

impl RawPrinterBackend for NoopRaw {
    /// 空操作。
    ///
    /// 形参 `_printer_name`：打印机名（忽略）；
    /// 形参 `_data`：指令字节（忽略）。
    fn send_raw(&self, _printer_name: &str, _data: &[u8]) -> Result<(), AppError> {
        Ok(())
    }
}

/// 无操作文档后端。
struct NoopDoc;

impl DocPrinterBackend for NoopDoc {
    /// 空操作。
    ///
    /// 形参 `_printer`：打印机名（忽略）；
    /// 形参 `_datatype`：数据类型（忽略）；
    /// 形参 `_bytes`：文档字节（忽略）。
    fn send_document(
        &self,
        _printer: &str,
        _datatype: &str,
        _bytes: &[u8],
    ) -> Result<(), PrintError> {
        Ok(())
    }
}

/// 无操作位图后端。
struct NoopBitmap;

impl BitmapPrinterBackend for NoopBitmap {
    /// 空操作。
    ///
    /// 形参 `_printer`：打印机名（忽略）；
    /// 形参 `_pages`：页面（忽略）；
    /// 形参 `_copies`：份数（忽略）。
    fn print_pages(
        &self,
        _printer: &str,
        _pages: &[PrintPage],
        _copies: u32,
    ) -> Result<(), PrintError> {
        Ok(())
    }

    /// 固定返回无 DPI。
    ///
    /// 形参 `_printer`：打印机名（忽略）。
    fn printer_dpi(&self, _printer: &str) -> Option<u32> {
        None
    }
}

/// 固定打印机目录。
struct StaticCatalog {
    /// 系统打印机名称。
    names: Vec<String>,
}

impl PrinterCatalog for StaticCatalog {
    /// 返回固定名称列表。
    fn list_printer_names(&self) -> Vec<String> {
        self.names.clone()
    }
}

/// 以假 COM 后端与给定设置组装打印运行期。
///
/// 形参 `com`：COM 后端；
/// 形参 `settings`：打印设置。
fn runtime(com: Arc<dyn ComBackend>, settings: PrintSettings) -> PrintRuntime {
    let catalog: Arc<dyn PrinterCatalog> = Arc::new(StaticCatalog {
        names: vec!["Printer-A".to_owned()],
    });
    let names = Arc::new(PrinterNameCache::new(Arc::clone(&catalog)));
    let fonts = Arc::new(FontRegistry::discover(&FontConfig {
        fonts_dir: std::env::temp_dir()
            .join(format!("ol-com-providers-fonts-{}-missing", process::id())),
        fonts_default: String::new(),
        fonts_optional: String::new(),
        use_ttf: true,
        system_font_dirs: Vec::new(),
    }));
    let raw: Arc<dyn RawPrinterBackend> = Arc::new(NoopRaw);
    let doc: Arc<dyn DocPrinterBackend> = Arc::new(NoopDoc);
    let bitmap: Arc<dyn BitmapPrinterBackend> = Arc::new(NoopBitmap);
    let html: Arc<dyn HtmlRenderer> = Arc::new(UnavailableHtmlRenderer);
    let backends = RenderBackends::new(
        Arc::clone(&raw),
        Arc::clone(&doc),
        Arc::clone(&bitmap),
        Arc::clone(&html),
        Arc::clone(&fonts),
        None,
    );
    let tasks = Arc::new(PrintTaskManager::new());
    let callback = Arc::new(PrintCallbackExecutor::new());
    let settings = Arc::new(settings);
    let queue = Arc::new(PrintQueueService::new(
        backends,
        Arc::clone(&tasks),
        Arc::clone(&callback),
        Arc::clone(&settings),
        Arc::clone(&fonts),
        None,
        catalog,
    ));
    PrintRuntime {
        names,
        raw,
        doc,
        bitmap,
        queue,
        settings,
        fonts,
        tasks,
        callback,
        html,
        pdfium_dir: None,
        com,
    }
}

/// 构造保持键序的打印数据行。
///
/// 形参 `pairs`：按键序给出的键值对。
fn row(pairs: &[(&str, Value)]) -> serde_json::Map<String, Value> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect()
}

/// 构造通过路由/数据/模板校验的请求。
///
/// 形参 `tool_code`：工具类型编码；
/// 形参 `template`：模板路径；
/// 形参 `rows`：打印数据行。
fn request(
    tool_code: i32,
    template: Option<&Path>,
    rows: Vec<serde_json::Map<String, Value>>,
) -> PrintRequest {
    PrintRequest {
        prt_tool_type: Some(tool_code),
        print_service_name: Some("Printer-A".to_owned()),
        temp_path: template.map(|path| path.display().to_string()),
        print_datas: Some(rows),
        ..PrintRequest::default()
    }
}

/// 把 COM 值渲染为断言文本。
///
/// 形参 `value`：COM 值。
fn value_text(value: &ComValue) -> String {
    match value {
        ComValue::Empty => "empty".to_owned(),
        ComValue::Null => "null".to_owned(),
        ComValue::Bool(flag) => flag.to_string(),
        ComValue::Int(number) => number.to_string(),
        ComValue::Double(number) => number.to_string(),
        ComValue::String(text) => text.clone(),
        ComValue::Object(object) => format!("object:{}", object.label()),
        ComValue::ByRef(inner) => format!("byref:{}", value_text(inner)),
    }
}

/// 把调用记录渲染为「操作 成员 (参数)」序列（忽略 Release 与对象标签）。
///
/// 形参 `calls`：调用记录。
fn member_sequence(calls: &[ComCall]) -> Vec<String> {
    calls
        .iter()
        .filter_map(|call| match call {
            ComCall::Create { prog_id } => Some(format!("create {prog_id}")),
            ComCall::Get { name, .. } => Some(format!("get {name}")),
            ComCall::Put { name, value, .. } => Some(format!("put {name} {}", value_text(value))),
            ComCall::Invoke { name, args, .. } => {
                let rendered: Vec<String> = args.iter().map(value_text).collect();
                Some(format!("invoke {name} ({})", rendered.join(",")))
            }
            ComCall::Release { .. } => None,
        })
        .collect()
}

/// 统计指定方法调用次数。
///
/// 形参 `calls`：调用记录；
/// 形参 `name`：方法名。
fn invoke_count(calls: &[ComCall], name: &str) -> usize {
    calls
        .iter()
        .filter(|call| matches!(call, ComCall::Invoke { name: invoked, .. } if invoked == name))
        .count()
}

/// 收集释放对象的诊断标签。
///
/// 形参 `calls`：调用记录。
fn released_labels(calls: &[ComCall]) -> Vec<String> {
    calls
        .iter()
        .filter_map(|call| match call {
            ComCall::Release { object } => Some(object.label().to_owned()),
            _ => None,
        })
        .collect()
}

/// 统计创建对象次数。
///
/// 形参 `calls`：调用记录；
/// 形参 `prog_id`：ProgID。
fn create_count(calls: &[ComCall], prog_id: &str) -> usize {
    calls
        .iter()
        .filter(|call| matches!(call, ComCall::Create { prog_id: created } if created == prog_id))
        .count()
}

/// 读取 xls/xlsx 首表全部单元格文本（`null`/空值渲染为空串）。
///
/// 形参 `path`：工作簿路径。
fn read_first_sheet_texts(path: &Path) -> (String, Vec<Vec<String>>) {
    let mut workbook = open_workbook_auto(path).expect("数据源文件应可读回");
    let name = workbook.sheet_names().first().cloned().expect("应有首表");
    let range = workbook.worksheet_range(&name).expect("首表应可读取");
    let rows = range
        .rows()
        .map(|row| {
            row.iter()
                .map(|data| match data {
                    Data::String(text) => text.clone(),
                    Data::Int(value) => value.to_string(),
                    Data::Float(value) => value.to_string(),
                    Data::Bool(flag) => flag.to_string(),
                    Data::Empty
                    | Data::DateTime(_)
                    | Data::DateTimeIso(_)
                    | Data::DurationIso(_)
                    | Data::Error(_) => String::new(),
                })
                .collect()
        })
        .collect();
    (name, rows)
}

#[test]
fn should_print_bartender_rows_in_source_call_order_and_reuse_session() {
    let dir = TempDir::new("bartender-order");
    let template = dir.path().join("template.btw");
    fs::write(&template, b"BTW").expect("写入模板应成功");
    let com = FakeCom::new();
    let provider = BartenderPrintProvider::with_options(dir.path().to_path_buf(), instant_retry());
    let env = runtime(
        Arc::clone(&com) as Arc<dyn ComBackend>,
        PrintSettings::default(),
    );
    let mut print_request = request(
        2,
        Some(&template),
        vec![
            row(&[
                ("name", json!("Tom")),
                ("qty", json!(2)),
                ("price", json!(1.5)),
            ]),
            row(&[
                ("name", json!("Jerry")),
                ("qty", json!(3)),
                ("price", json!(2.0)),
            ]),
        ],
    );
    assert_eq!(
        provider.print(&mut print_request, &env),
        Ok("打印成功".to_owned())
    );

    let path = template.display().to_string();
    let expected = vec![
        format!("create {BARTENDER_PROG_ID}"),
        "get Formats".to_owned(),
        format!("invoke Open ({path},false,)"),
        "get PrintSetup".to_owned(),
        "put Printer Printer-A".to_owned(),
        "invoke SetNamedSubStringValue (name,Tom)".to_owned(),
        "invoke SetNamedSubStringValue (qty,2)".to_owned(),
        "invoke SetNamedSubStringValue (price,1.5)".to_owned(),
        "invoke PrintOut (false,false)".to_owned(),
        "invoke SetNamedSubStringValue (name,Jerry)".to_owned(),
        "invoke SetNamedSubStringValue (qty,3)".to_owned(),
        "invoke SetNamedSubStringValue (price,2.0)".to_owned(),
        "invoke PrintOut (false,false)".to_owned(),
        "invoke Close (0)".to_owned(),
    ];
    assert_eq!(member_sequence(&com.calls()), expected);

    // 第二次打印复用持久单例：不再创建应用/读取 Formats。
    let mut second = request(2, Some(&template), vec![row(&[("name", json!("Third"))])]);
    assert_eq!(provider.print(&mut second, &env), Ok("打印成功".to_owned()));
    let calls = com.calls();
    assert_eq!(create_count(&calls, BARTENDER_PROG_ID), 1);
    assert_eq!(invoke_count(&calls, "PrintOut"), 3);
    assert_eq!(invoke_count(&calls, "Open"), 2);
}

#[test]
fn should_retry_bartender_print_out_on_transient_failures() {
    let dir = TempDir::new("bartender-retry");
    let template = dir.path().join("template.btw");
    fs::write(&template, b"BTW").expect("写入模板应成功");
    let com = FakeCom::new();
    com.fail("PrintOut", 2, ComError::Invoke("打印机忙".to_owned()));
    let provider = BartenderPrintProvider::with_options(dir.path().to_path_buf(), instant_retry());
    let env = runtime(
        Arc::clone(&com) as Arc<dyn ComBackend>,
        PrintSettings::default(),
    );
    let mut print_request = request(2, Some(&template), vec![row(&[("name", json!("Tom"))])]);
    assert_eq!(
        provider.print(&mut print_request, &env),
        Ok("打印成功".to_owned())
    );
    let calls = com.calls();
    assert_eq!(invoke_count(&calls, "PrintOut"), 3, "应重试两次后成功");
    assert_eq!(invoke_count(&calls, "Close"), 1, "finally 应关闭格式");

    // 连续失败 3 次：重试耗尽，映射 ComFailException 文案，finally 仍关闭。
    let com = FakeCom::new();
    com.fail("PrintOut", 3, ComError::Invoke("打印机离线".to_owned()));
    let provider = BartenderPrintProvider::with_options(dir.path().to_path_buf(), instant_retry());
    let env = runtime(
        Arc::clone(&com) as Arc<dyn ComBackend>,
        PrintSettings::default(),
    );
    let error = provider
        .print(&mut print_request, &env)
        .expect_err("重试耗尽应失败");
    assert_eq!(
        error,
        PrintError::system("BarTender 打印失败，请检查打印机连接")
    );
    let calls = com.calls();
    assert_eq!(invoke_count(&calls, "PrintOut"), 3);
    assert_eq!(invoke_count(&calls, "Close"), 1);
}

#[test]
fn should_map_bartender_connection_and_timeout_errors() {
    let dir = TempDir::new("bartender-errors");
    let template = dir.path().join("template.btw");
    fs::write(&template, b"BTW").expect("写入模板应成功");
    let mut print_request = request(2, Some(&template), vec![row(&[("name", json!("Tom"))])]);

    let com = FakeCom::new();
    com.fail_create(ComError::NotRegistered(BARTENDER_PROG_ID.to_owned()));
    let provider = BartenderPrintProvider::with_options(dir.path().to_path_buf(), instant_retry());
    let env = runtime(
        Arc::clone(&com) as Arc<dyn ComBackend>,
        PrintSettings::default(),
    );
    assert_eq!(
        provider.print(&mut print_request, &env),
        Err(PrintError::system(
            "连接 Bartender 失败，请检查 Jacob 与 Bartender 安装"
        ))
    );

    // 已建立对象后的套间断开：归入 ComFailException 分支（打印机连接检查文案）。
    let com = FakeCom::new();
    com.fail(
        "Open",
        1,
        ComError::ConnectionFailed("STA 已停止".to_owned()),
    );
    let provider = BartenderPrintProvider::with_options(dir.path().to_path_buf(), instant_retry());
    let env = runtime(
        Arc::clone(&com) as Arc<dyn ComBackend>,
        PrintSettings::default(),
    );
    assert_eq!(
        provider.print(&mut print_request, &env),
        Err(PrintError::system("BarTender 打印失败，请检查打印机连接"))
    );

    let com = FakeCom::new();
    com.fail("PrintOut", 1, ComError::Timeout);
    let provider = BartenderPrintProvider::with_options(dir.path().to_path_buf(), instant_retry());
    let env = runtime(
        Arc::clone(&com) as Arc<dyn ComBackend>,
        PrintSettings::default(),
    );
    assert_eq!(
        provider.print(&mut print_request, &env),
        Err(PrintError::system("BarTender 打印超时"))
    );
    let calls = com.calls();
    assert_eq!(invoke_count(&calls, "PrintOut"), 1, "超时不应重试");
    assert_eq!(invoke_count(&calls, "Close"), 1, "finally 应关闭格式");

    // 超时后丢弃失效单例：下一次打印重新创建应用。
    let com = FakeCom::new();
    let provider = BartenderPrintProvider::with_options(dir.path().to_path_buf(), instant_retry());
    let env = runtime(
        Arc::clone(&com) as Arc<dyn ComBackend>,
        PrintSettings::default(),
    );
    provider
        .print(&mut print_request, &env)
        .expect("首次打印应成功");
    provider.shutdown();
    assert_eq!(
        create_count(&com.calls(), BARTENDER_PROG_ID),
        1,
        "停机后单例应释放"
    );
    provider
        .print(&mut print_request, &env)
        .expect("停机后应可再次打印");
    let calls = com.calls();
    assert_eq!(create_count(&calls, BARTENDER_PROG_ID), 2);
    assert_eq!(invoke_count(&calls, "Quit"), 1, "停机应退出一次");
    provider.shutdown();
    assert_eq!(
        invoke_count(&com.calls(), "Quit"),
        2,
        "新单例应在停机时退出"
    );
    provider.shutdown();
    assert_eq!(
        invoke_count(&com.calls(), "Quit"),
        2,
        "无单例时重复停机不应再次退出"
    );
}

#[test]
fn should_skip_failed_bartender_variable_and_continue_printing() {
    let dir = TempDir::new("bartender-skip");
    let template = dir.path().join("template.btw");
    fs::write(&template, b"BTW").expect("写入模板应成功");
    let com = FakeCom::new();
    com.fail(
        "SetNamedSubStringValue",
        1,
        ComError::Invoke("变量不存在".to_owned()),
    );
    let provider = BartenderPrintProvider::with_options(dir.path().to_path_buf(), instant_retry());
    let env = runtime(
        Arc::clone(&com) as Arc<dyn ComBackend>,
        PrintSettings::default(),
    );
    let mut print_request = request(
        2,
        Some(&template),
        vec![row(&[("name", json!("Tom")), ("qty", json!(2))])],
    );
    assert_eq!(
        provider.print(&mut print_request, &env),
        Ok("打印成功".to_owned())
    );
    let calls = com.calls();
    assert_eq!(
        invoke_count(&calls, "SetNamedSubStringValue"),
        2,
        "失败键跳过、后续键继续"
    );
    assert_eq!(invoke_count(&calls, "PrintOut"), 1);
}

#[test]
fn should_write_bartender_multicolumn_datasource_for_xls_and_xlsx() {
    let dir = TempDir::new("bartender-multicolumn");
    let template = dir.path().join("template.btw");
    fs::write(&template, b"BTW").expect("写入模板应成功");
    for file_name in ["data.xls", "data.xlsx"] {
        let datas_dir = dir
            .path()
            .join(format!("datas-{}", file_name.replace('.', "-")));
        let com = FakeCom::new();
        let provider =
            BartenderPrintProvider::with_options(dir.path().to_path_buf(), instant_retry());
        let env = runtime(
            Arc::clone(&com) as Arc<dyn ComBackend>,
            PrintSettings {
                multicolumn_print: true,
                datas_path: datas_dir.display().to_string(),
                datas_file_name: Some(file_name.to_owned()),
                ..PrintSettings::default()
            },
        );
        let mut print_request = request(
            2,
            Some(&template),
            vec![
                row(&[
                    ("name", json!("张三")),
                    ("qty", json!(2)),
                    ("price", json!(1.5)),
                ]),
                row(&[
                    ("name", json!("李四")),
                    ("qty", json!(3)),
                    ("price", json!(2.0)),
                ]),
            ],
        );
        assert_eq!(
            provider.print(&mut print_request, &env),
            Ok("打印成功".to_owned()),
            "{file_name}"
        );
        let calls = com.calls();
        assert_eq!(
            invoke_count(&calls, "SetNamedSubStringValue"),
            0,
            "{file_name} 多列模式不逐键赋值"
        );
        assert_eq!(invoke_count(&calls, "PrintOut"), 1, "{file_name}");

        let datasource = datas_dir.join(file_name);
        let (name, rows) = read_first_sheet_texts(&datasource);
        assert_eq!(name, "Sheet1", "{file_name}");
        assert_eq!(
            rows,
            vec![
                vec!["name".to_owned(), "qty".to_owned(), "price".to_owned()],
                vec!["张三".to_owned(), "2".to_owned(), "1.5".to_owned()],
                vec!["李四".to_owned(), "3".to_owned(), "2.0".to_owned()],
            ],
            "{file_name}"
        );
    }
}

#[test]
fn should_reject_bartender_multicolumn_without_datas_configuration() {
    let dir = TempDir::new("bartender-multicolumn-config");
    let template = dir.path().join("template.btw");
    fs::write(&template, b"BTW").expect("写入模板应成功");
    let mut print_request = request(2, Some(&template), vec![row(&[("name", json!("Tom"))])]);

    let com = FakeCom::new();
    let provider = BartenderPrintProvider::with_options(dir.path().to_path_buf(), instant_retry());
    let env = runtime(
        Arc::clone(&com) as Arc<dyn ComBackend>,
        PrintSettings {
            multicolumn_print: true,
            datas_path: String::new(),
            datas_file_name: Some("data.xlsx".to_owned()),
            ..PrintSettings::default()
        },
    );
    assert_eq!(
        provider.print(&mut print_request, &env),
        Err(PrintError::business(
            5000,
            "客户端配置文件数据源路径datasPath属性不存在,无法使用bartender多列打印,请检查配置文件信息"
        ))
    );
    assert_eq!(invoke_count(&com.calls(), "PrintOut"), 0);
    assert_eq!(invoke_count(&com.calls(), "Close"), 1);

    let com = FakeCom::new();
    let provider = BartenderPrintProvider::with_options(dir.path().to_path_buf(), instant_retry());
    let env = runtime(
        Arc::clone(&com) as Arc<dyn ComBackend>,
        PrintSettings {
            multicolumn_print: true,
            datas_path: dir.path().join("datas").display().to_string(),
            datas_file_name: None,
            ..PrintSettings::default()
        },
    );
    assert_eq!(
        provider.print(&mut print_request, &env),
        Err(PrintError::business(
            5000,
            "客户端配置文件数据源文件名datasFileName属性不存在,无法使用bartender多列打印,请检查配置文件信息"
        ))
    );
    assert_eq!(invoke_count(&com.calls(), "PrintOut"), 0);
}

#[test]
fn should_map_bartender_multicolumn_write_failure() {
    let dir = TempDir::new("bartender-write-fail");
    let template = dir.path().join("template.btw");
    fs::write(&template, b"BTW").expect("写入模板应成功");
    // 以普通文件占位数据源目录：join 后的写入路径必然失败。
    let blocker = dir.path().join("datas-blocker");
    fs::write(&blocker, b"not a directory").expect("写入占位文件应成功");
    let com = FakeCom::new();
    let provider = BartenderPrintProvider::with_options(dir.path().to_path_buf(), instant_retry());
    let env = runtime(
        Arc::clone(&com) as Arc<dyn ComBackend>,
        PrintSettings {
            multicolumn_print: true,
            datas_path: blocker.display().to_string(),
            datas_file_name: Some("data.xlsx".to_owned()),
            ..PrintSettings::default()
        },
    );
    let mut print_request = request(2, Some(&template), vec![row(&[("name", json!("Tom"))])]);
    assert_eq!(
        provider.print(&mut print_request, &env),
        Err(PrintError::business(
            5000,
            "写入 bartender 多列打印数据源文件失败"
        ))
    );
    let calls = com.calls();
    assert_eq!(invoke_count(&calls, "PrintOut"), 0);
    assert_eq!(invoke_count(&calls, "Close"), 1);
}

#[test]
fn should_not_escape_datas_path_with_absolute_datas_file_name() {
    let dir = TempDir::new("bartender-absolute-name");
    let template = dir.path().join("template.btw");
    fs::write(&template, b"BTW").expect("写入模板应成功");
    let datas_dir = dir.path().join("datas");
    let absolute_target = dir.path().join("escaped-data.xlsx");
    let com = FakeCom::new();
    let provider = BartenderPrintProvider::with_options(dir.path().to_path_buf(), instant_retry());
    let env = runtime(
        Arc::clone(&com) as Arc<dyn ComBackend>,
        PrintSettings {
            multicolumn_print: true,
            datas_path: datas_dir.display().to_string(),
            datas_file_name: Some(absolute_target.display().to_string()),
            ..PrintSettings::default()
        },
    );
    let mut print_request = request(2, Some(&template), vec![row(&[("name", json!("Tom"))])]);
    // 源按字符串拼接：绝对文件名变成数据源目录下的字面名称，写入失败而非写到目录之外。
    assert_eq!(
        provider.print(&mut print_request, &env),
        Err(PrintError::business(
            5000,
            "写入 bartender 多列打印数据源文件失败"
        ))
    );
    assert!(
        !absolute_target.exists(),
        "绝对文件名不得逃逸到数据源目录之外"
    );
    assert_eq!(invoke_count(&com.calls(), "PrintOut"), 0);
}

#[test]
fn should_map_bartender_non_object_result_to_generic_failure() {
    let dir = TempDir::new("bartender-unexpected");
    let template = dir.path().join("template.btw");
    fs::write(&template, b"BTW").expect("写入模板应成功");
    let com = FakeCom::new();
    com.return_value("Open", 1, ComValue::String("not a dispatch".to_owned()));
    let provider = BartenderPrintProvider::with_options(dir.path().to_path_buf(), instant_retry());
    let env = runtime(
        Arc::clone(&com) as Arc<dyn ComBackend>,
        PrintSettings::default(),
    );
    let mut print_request = request(2, Some(&template), vec![row(&[("name", json!("Tom"))])]);
    assert_eq!(
        provider.print(&mut print_request, &env),
        Err(PrintError::system("BarTender 打印失败"))
    );
    assert_eq!(invoke_count(&com.calls(), "PrintOut"), 0);
}

#[test]
fn should_release_bartender_app_when_formats_initialization_fails() {
    let dir = TempDir::new("bartender-formats-fail");
    let template = dir.path().join("template.btw");
    fs::write(&template, b"BTW").expect("写入模板应成功");
    for error in [
        ComError::Invoke("Formats 不可用".to_owned()),
        ComError::Timeout,
    ] {
        let com = FakeCom::new();
        com.fail("Formats", 1, error.clone());
        let provider =
            BartenderPrintProvider::with_options(dir.path().to_path_buf(), instant_retry());
        let env = runtime(
            Arc::clone(&com) as Arc<dyn ComBackend>,
            PrintSettings::default(),
        );
        let mut print_request = request(2, Some(&template), vec![row(&[("name", json!("Tom"))])]);
        let result = provider.print(&mut print_request, &env);
        assert!(result.is_err(), "{error:?} 应失败");
        let calls = com.calls();
        assert_eq!(
            release_count(&calls, BARTENDER_PROG_ID),
            1,
            "{error:?} 初始化失败应释放应用对象: {calls:?}"
        );
        assert_eq!(
            invoke_count(&calls, "Quit"),
            1,
            "{error:?} 初始化失败应退出应用"
        );
    }
}

/// 统计指定标签对象的释放次数。
///
/// 形参 `calls`：调用记录；
/// 形参 `label`：诊断标签。
fn release_count(calls: &[ComCall], label: &str) -> usize {
    calls
        .iter()
        .filter(|call| matches!(call, ComCall::Release { object } if object.label() == label))
        .count()
}

#[test]
fn should_write_and_keep_bartender_temp_template() {
    let dir = TempDir::new("bartender-temp");
    let com = FakeCom::new();
    let provider = BartenderPrintProvider::with_options(dir.path().to_path_buf(), instant_retry());
    let env = runtime(
        Arc::clone(&com) as Arc<dyn ComBackend>,
        PrintSettings::default(),
    );
    let mut print_request = PrintRequest {
        prt_tool_type: Some(2),
        print_service_name: Some("Printer-A".to_owned()),
        label_temp_data: Some(b"BTW-BYTES".to_vec()),
        print_datas: Some(vec![row(&[("name", json!("Tom"))])]),
        ..PrintRequest::default()
    };
    assert_eq!(
        provider.print(&mut print_request, &env),
        Ok("打印成功".to_owned())
    );
    let path = PathBuf::from(print_request.temp_path.clone().expect("应回写临时路径"));
    assert!(path.starts_with(dir.path()));
    assert_eq!(fs::read(&path).expect("读取临时模板应成功"), b"BTW-BYTES");
    assert!(path.exists(), ".btw 临时模板不删除");
}

#[test]
fn should_print_codesoft_rows_in_source_call_order() {
    let dir = TempDir::new("codesoft-order");
    let template = dir.path().join("template.lbl");
    fs::write(&template, b"LBL").expect("写入模板应成功");
    let com = FakeCom::new();
    let provider = CodeSoftPrintProvider::with_options(dir.path().to_path_buf(), instant_retry());
    let env = runtime(
        Arc::clone(&com) as Arc<dyn ComBackend>,
        PrintSettings::default(),
    );
    let mut print_request = request(
        3,
        Some(&template),
        vec![row(&[
            ("name", json!("Tom")),
            ("qty", json!(2)),
            ("price", json!(1.5)),
        ])],
    );
    assert_eq!(
        provider.print(&mut print_request, &env),
        Ok("打印成功".to_owned())
    );

    let absolute = std::path::absolute(&template)
        .unwrap_or_else(|_| template.clone())
        .display()
        .to_string();
    let expected = vec![
        format!("create {CODESOFT_PROG_ID}"),
        "invoke Documents ()".to_owned(),
        format!("invoke Open ({absolute})"),
        "invoke ActiveDocument ()".to_owned(),
        "invoke Printer ()".to_owned(),
        "invoke SwitchTo (Printer-A)".to_owned(),
        "invoke Variables ()".to_owned(),
        "invoke FreeVariables ()".to_owned(),
        "invoke FormVariables ()".to_owned(),
        "invoke Item (name)".to_owned(),
        "invoke value (Tom)".to_owned(),
        "invoke Item (name)".to_owned(),
        "invoke value (Tom)".to_owned(),
        "invoke Item (qty)".to_owned(),
        "invoke value (2)".to_owned(),
        "invoke Item (qty)".to_owned(),
        "invoke value (2)".to_owned(),
        "invoke Item (price)".to_owned(),
        "invoke value (1.5)".to_owned(),
        "invoke Item (price)".to_owned(),
        "invoke value (1.5)".to_owned(),
        "invoke PrintLabel (1,1,0,1,0,)".to_owned(),
        "invoke FormFeed ()".to_owned(),
        "invoke CloseAll (1)".to_owned(),
    ];
    assert_eq!(member_sequence(&com.calls()), expected);
    // Open 返回的文档对象、活动文档与变量集合都应显式释放（不复刻源依赖 GC 的丢弃）。
    let released = released_labels(&com.calls());
    assert!(
        released.iter().any(|label| label.ends_with(".Open")),
        "Open 返回的文档对象应释放: {released:?}"
    );
    assert!(
        released.iter().any(|label| label.ends_with(".Variables")),
        "Variables 应释放: {released:?}"
    );
    assert!(
        released
            .iter()
            .any(|label| label.ends_with(".FreeVariables")),
        "FreeVariables 应释放: {released:?}"
    );
    assert!(
        released
            .iter()
            .any(|label| label.ends_with(".FormVariables")),
        "FormVariables 应释放: {released:?}"
    );
}

#[test]
fn should_delete_codesoft_temp_template_and_keep_caller_file() {
    let dir = TempDir::new("codesoft-temp");
    let com = FakeCom::new();
    let provider = CodeSoftPrintProvider::with_options(dir.path().to_path_buf(), instant_retry());
    let env = runtime(
        Arc::clone(&com) as Arc<dyn ComBackend>,
        PrintSettings::default(),
    );
    let mut print_request = PrintRequest {
        prt_tool_type: Some(3),
        print_service_name: Some("Printer-A".to_owned()),
        label_temp_data: Some(b"LBL-BYTES".to_vec()),
        print_datas: Some(vec![row(&[("name", json!("Tom"))])]),
        ..PrintRequest::default()
    };
    assert_eq!(
        provider.print(&mut print_request, &env),
        Ok("打印成功".to_owned())
    );
    let path = PathBuf::from(print_request.temp_path.clone().expect("应回写临时路径"));
    assert!(path.starts_with(dir.path()));
    assert!(!path.exists(), ".lbl 临时模板应在打印结束后删除");

    // 调用方传入的模板文件不删除。
    let caller_file = dir.path().join("caller.lbl");
    fs::write(&caller_file, b"CALLER").expect("写入调用方模板应成功");
    let mut caller_request = request(3, Some(&caller_file), vec![row(&[("name", json!("Tom"))])]);
    assert_eq!(
        provider.print(&mut caller_request, &env),
        Ok("打印成功".to_owned())
    );
    assert!(caller_file.exists());
}

#[test]
fn should_map_codesoft_open_null_and_cleanup_on_failure() {
    let dir = TempDir::new("codesoft-open-null");
    let template = dir.path().join("template.lbl");
    fs::write(&template, b"LBL").expect("写入模板应成功");
    let com = FakeCom::new();
    com.null("Open", 3);
    let provider = CodeSoftPrintProvider::with_options(dir.path().to_path_buf(), instant_retry());
    let env = runtime(
        Arc::clone(&com) as Arc<dyn ComBackend>,
        PrintSettings::default(),
    );
    let mut print_request = request(3, Some(&template), vec![row(&[("name", json!("Tom"))])]);
    let absolute = std::path::absolute(&template)
        .unwrap_or_else(|_| template.clone())
        .display()
        .to_string();
    let error = provider
        .print(&mut print_request, &env)
        .expect_err("Open 返回空值应失败");
    assert_eq!(
        error,
        PrintError::business(
            5000,
            format!("打印工具类型[CodeSoft]执行失败: CodeSoft, 错误: Open file fail: {absolute}")
        )
    );
    let calls = com.calls();
    assert_eq!(invoke_count(&calls, "Open"), 3, "retryOnNull 应尝试 3 次");
    assert_eq!(
        invoke_count(&calls, "CloseAll"),
        1,
        "finally 应关闭全部文档"
    );

    // Provider 创建的临时模板在失败时同样删除。
    let mut temp_request = PrintRequest {
        prt_tool_type: Some(3),
        print_service_name: Some("Printer-A".to_owned()),
        label_temp_data: Some(b"LBL".to_vec()),
        print_datas: Some(vec![row(&[("name", json!("Tom"))])]),
        ..PrintRequest::default()
    };
    let com = FakeCom::new();
    com.null("Open", 3);
    let provider = CodeSoftPrintProvider::with_options(dir.path().to_path_buf(), instant_retry());
    let env = runtime(
        Arc::clone(&com) as Arc<dyn ComBackend>,
        PrintSettings::default(),
    );
    assert!(provider.print(&mut temp_request, &env).is_err());
    let path = PathBuf::from(temp_request.temp_path.clone().expect("应回写临时路径"));
    assert!(!path.exists(), "失败时也应清理临时模板");
}

#[test]
fn should_map_codesoft_active_document_and_ole_errors() {
    let dir = TempDir::new("codesoft-errors");
    let template = dir.path().join("template.lbl");
    fs::write(&template, b"LBL").expect("写入模板应成功");
    let mut print_request = request(3, Some(&template), vec![row(&[("name", json!("Tom"))])]);

    let com = FakeCom::new();
    com.null("ActiveDocument", 1);
    let provider = CodeSoftPrintProvider::with_options(dir.path().to_path_buf(), instant_retry());
    let env = runtime(
        Arc::clone(&com) as Arc<dyn ComBackend>,
        PrintSettings::default(),
    );
    let error = provider
        .print(&mut print_request, &env)
        .expect_err("活动文档为空应失败");
    assert_eq!(
        error.message(),
        "打印工具类型[CodeSoft]执行失败: CodeSoft, 错误: 获取打印模板控件属性失败，请用codesoft软件调试后，重新上传模板重试"
    );

    let com = FakeCom::new();
    com.fail("Variables", 1, ComError::Invoke("变量集合异常".to_owned()));
    let provider = CodeSoftPrintProvider::with_options(dir.path().to_path_buf(), instant_retry());
    let env = runtime(
        Arc::clone(&com) as Arc<dyn ComBackend>,
        PrintSettings::default(),
    );
    let error = provider
        .print(&mut print_request, &env)
        .expect_err("Variables 失败应包装");
    assert_eq!(
        error.message(),
        "打印工具类型[CodeSoft]执行失败: CodeSoft, 错误: COM 调用失败：变量集合异常"
    );
    assert_eq!(invoke_count(&com.calls(), "CloseAll"), 1);
}

#[test]
fn should_release_codesoft_objects_when_form_variables_fail() {
    let dir = TempDir::new("codesoft-form-variables-fail");
    let template = dir.path().join("template.lbl");
    fs::write(&template, b"LBL").expect("写入模板应成功");
    let com = FakeCom::new();
    com.fail(
        "FormVariables",
        1,
        ComError::Invoke("表单变量不可用".to_owned()),
    );
    let provider = CodeSoftPrintProvider::with_options(dir.path().to_path_buf(), instant_retry());
    let env = runtime(
        Arc::clone(&com) as Arc<dyn ComBackend>,
        PrintSettings::default(),
    );
    let mut print_request = request(3, Some(&template), vec![row(&[("name", json!("Tom"))])]);
    let error = provider
        .print(&mut print_request, &env)
        .expect_err("FormVariables 失败应终止");
    assert_eq!(
        error.message(),
        "打印工具类型[CodeSoft]执行失败: CodeSoft, 错误: COM 调用失败：表单变量不可用"
    );
    let calls = com.calls();
    let released = released_labels(&calls);
    assert!(
        released.iter().any(|label| label.ends_with(".Variables")),
        "Variables 应释放: {released:?}"
    );
    assert!(
        released
            .iter()
            .any(|label| label.ends_with(".FreeVariables")),
        "FreeVariables 应释放: {released:?}"
    );
    assert!(
        released.iter().any(|label| label.ends_with(".Open")),
        "Open 文档应释放: {released:?}"
    );
    assert_eq!(invoke_count(&calls, "CloseAll"), 1);
}

#[test]
fn should_retry_codesoft_print_label_and_report_row_index() {
    let dir = TempDir::new("codesoft-print-label");
    let template = dir.path().join("template.lbl");
    fs::write(&template, b"LBL").expect("写入模板应成功");
    let com = FakeCom::new();
    com.null("PrintLabel", 3);
    let provider = CodeSoftPrintProvider::with_options(dir.path().to_path_buf(), instant_retry());
    let env = runtime(
        Arc::clone(&com) as Arc<dyn ComBackend>,
        PrintSettings::default(),
    );
    let mut print_request = request(3, Some(&template), vec![row(&[("name", json!("Tom"))])]);
    let error = provider
        .print(&mut print_request, &env)
        .expect_err("PrintLabel 返回空值应失败");
    assert_eq!(
        error,
        PrintError::business(
            5000,
            "打印工具类型[CodeSoft]执行失败: CodeSoft, 错误: Print fail! 第0条数据"
        )
    );
    let calls = com.calls();
    assert_eq!(invoke_count(&calls, "PrintLabel"), 3);
    assert_eq!(invoke_count(&calls, "FormFeed"), 0);
    assert_eq!(invoke_count(&calls, "CloseAll"), 1);
}

#[test]
fn should_map_codesoft_timeout_and_continue_on_variable_failure() {
    let dir = TempDir::new("codesoft-timeout");
    let template = dir.path().join("template.lbl");
    fs::write(&template, b"LBL").expect("写入模板应成功");
    let com = FakeCom::new();
    com.fail("PrintLabel", 1, ComError::Timeout);
    let provider = CodeSoftPrintProvider::with_options(dir.path().to_path_buf(), instant_retry());
    let env = runtime(
        Arc::clone(&com) as Arc<dyn ComBackend>,
        PrintSettings::default(),
    );
    let mut print_request = request(3, Some(&template), vec![row(&[("name", json!("Tom"))])]);
    assert_eq!(
        provider.print(&mut print_request, &env),
        Err(PrintError::system("CodeSoft 打印超时"))
    );
    let calls = com.calls();
    assert_eq!(invoke_count(&calls, "PrintLabel"), 1, "超时不应重试");
    assert_eq!(invoke_count(&calls, "CloseAll"), 1);

    // 单键写入失败仅告警，继续打印。
    let com = FakeCom::new();
    com.fail("value", 1, ComError::Invoke("值写入失败".to_owned()));
    let provider = CodeSoftPrintProvider::with_options(dir.path().to_path_buf(), instant_retry());
    let env = runtime(
        Arc::clone(&com) as Arc<dyn ComBackend>,
        PrintSettings::default(),
    );
    assert_eq!(
        provider.print(&mut print_request, &env),
        Ok("打印成功".to_owned())
    );
    assert_eq!(invoke_count(&com.calls(), "PrintLabel"), 1);
}

#[test]
fn should_route_types_two_and_three_through_dispatcher() {
    let dir = TempDir::new("dispatcher-com");
    let btw = dir.path().join("template.btw");
    fs::write(&btw, b"BTW").expect("写入模板应成功");
    let lbl = dir.path().join("template.lbl");
    fs::write(&lbl, b"LBL").expect("写入模板应成功");
    let com = FakeCom::new();
    let env = runtime(
        Arc::clone(&com) as Arc<dyn ComBackend>,
        PrintSettings::default(),
    );
    let dispatcher = PrintDispatcher::new(vec![
        Arc::new(BartenderPrintProvider::with_options(
            dir.path().to_path_buf(),
            instant_retry(),
        )) as Arc<dyn PrintProvider>,
        Arc::new(CodeSoftPrintProvider::with_options(
            dir.path().to_path_buf(),
            instant_retry(),
        )) as Arc<dyn PrintProvider>,
    ])
    .expect("注册两类 COM Provider 应成功");

    let mut bartender = request(2, Some(&btw), vec![row(&[("name", json!("Tom"))])]);
    assert_eq!(
        dispatcher.print(&mut bartender, &env),
        Ok("打印成功".to_owned())
    );
    let mut codesoft = request(3, Some(&lbl), vec![row(&[("name", json!("Tom"))])]);
    assert_eq!(
        dispatcher.print(&mut codesoft, &env),
        Ok("打印成功".to_owned())
    );
    // 调度器为每行写入 requestTimeZone，两类 Provider 均按变量处理。
    let calls = com.calls();
    assert_eq!(create_count(&calls, BARTENDER_PROG_ID), 1);
    assert_eq!(create_count(&calls, CODESOFT_PROG_ID), 1);
    assert_eq!(
        calls
            .iter()
            .filter(|call| matches!(call, ComCall::Invoke { name, .. } if name == "SetNamedSubStringValue"))
            .count(),
        2,
        "name 与 requestTimeZone 各一次"
    );
}
