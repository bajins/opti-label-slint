//! P5 扩展能力端到端验收：COM 类 Provider、打印队列/任务表与设备发现编排。
//!
//! 覆盖跨模块链路（不重复各模块单测）：
//! - BarTender 多列打印经 `PrintDispatcher` → 假 COM 后端 → `.xlsx`/`.xls` 数据源，
//!   用 calamine 读回表头、数据行、Java `toString` 文本与日期字符串；`datasPath`/
//!   `datasFileName` 缺失经调度器返回 5000 业务文案且不触发 `PrintOut`；
//! - CodeSoft 完整 COM 序列（Open/ActiveDocument/Printer.SwitchTo/变量/PrintLabel/
//!   FormFeed/CloseAll）与 `Open` 空值错误路径；调度器写入的 `requestTimeZone` 作为
//!   变量参与赋值；
//! - `PrintQueueService` + `PrintTaskManager` 在同一运行期完成后台文档任务并置
//!   `SUCCESS`/`打印成功`；
//! - `PeerRegistry` + `DiscoveryServiceImpl` 以假 Provider 完成启动、三协议类型、
//!   自身信息、ONLINE/UPDATE/OFFLINE 事件顺序、心跳扇出、过期清理与幂等停机；
//!   总开关关闭时装配器不被调用（无监听/任务副作用）。
//!
//! 全部外部依赖（COM、打印机、渲染后端）为内存假实现；真实 COM/网络 gated 冒烟由
//! `ol-app`/`ol-print` 模块测试覆盖，本文件不触达真实打印机或局域网。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use calamine::{Data, Reader as _, open_workbook_auto};
use ol_core::error::AppError;
use ol_core::print::context::PdfPrintContext;
use ol_core::print::data::PrintData;
use ol_core::print::dispatch::RawPrinterBackend;
use ol_print::discovery::{
    DiscoveryCallback, DiscoveryEventType, DiscoveryProperties, DiscoveryProvider,
    DiscoveryService, DiscoveryServiceImpl, GossipProperties, MdnsProperties, NowMsFn, PeerInfo,
    ProviderBuilder, UdpProperties,
};
use ol_print::engine::{
    BartenderPrintProvider, BitmapPrinterBackend, CodeSoftPrintProvider, ComBackend, ComCall,
    ComError, ComObject, ComRetryPolicy, ComValue, ContentSource, DocPrinterBackend, HtmlRenderer,
    NoopComBackend, PrintCallbackExecutor, PrintDispatcher, PrintError, PrintJob, PrintPage,
    PrintPayload, PrintProvider, PrintQueueService, PrintRequest, PrintRuntime, PrintSettings,
    PrintTaskManager, PrintTaskStatus, PrinterCatalog, PrinterNameCache, RenderBackends,
    RenderContentOwned, RenderMode, UnavailableHtmlRenderer,
};
use ol_print::fonts::{FontConfig, FontRegistry};
use serde_json::{Map, Value, json};

/// BarTender ProgID（与 Provider 对齐）。
const BARTENDER_PROG_ID: &str = "BarTender.Application";

/// CodeSoft ProgID（与 Provider 对齐）。
const CODESOFT_PROG_ID: &str = "Lppx2.Application";

/// 打印机名称（假目录与请求共用）。
const PRINTER: &str = "Printer-A";

/// 测试临时目录序号，保证并行用例互不干扰。
static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

/// 测试独占临时目录（`%TEMP%/ol-p5-acceptance-<pid>-<seq>-<label>`），析构时重试清理。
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
            "ol-p5-acceptance-{}-{sequence}-{label}",
            process::id()
        ));
        fs::create_dir_all(&path).expect("创建测试临时目录应成功");
        Self { path }
    }

    /// 返回目录路径。
    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    /// 重试删除临时目录（Windows 句柄延迟释放）。
    fn drop(&mut self) {
        for _ in 0..20 {
            if fs::remove_dir_all(&self.path).is_ok() || !self.path.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// 注入的成员失败规则：成员名 + 剩余次数 + 错误。
struct FailureRule {
    /// 成员名（Get/Put/Invoke 共用）。
    member: String,
    /// 剩余触发次数。
    remaining: usize,
    /// 返回的错误。
    error: ComError,
}

/// 假 COM 后端：默认按成员名返回对象/空 Variant，可注入失败/空值并记录调用。
#[derive(Default)]
struct FakeCom {
    /// 调用记录。
    calls: Mutex<Vec<ComCall>>,
    /// 对象 ID 分配器。
    next_id: AtomicU64,
    /// 失败规则（按登记顺序取用一次）。
    failures: Mutex<Vec<FailureRule>>,
    /// 返回 `VT_NULL` 的成员与剩余次数。
    nulls: Mutex<Vec<(String, usize)>>,
}

impl FakeCom {
    /// 创建空的假后端。
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// 记录一次 COM 调用。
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

    /// 注入成员失败。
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

    /// 注入成员返回 `VT_NULL`（源 `retryOnNull` 的失败信号）。
    ///
    /// 形参 `member`：成员名；
    /// 形参 `times`：返回空值的次数。
    fn null(&self, member: &str, times: usize) {
        self.nulls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((member.to_owned(), times));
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
        for (name, remaining) in rules.iter_mut() {
            if name == member && *remaining > 0 {
                *remaining -= 1;
                return true;
            }
        }
        false
    }

    /// 分配对象句柄。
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

    /// 创建 BarTender/CodeSoft 应用对象；其它 ProgID 视为未注册。
    ///
    /// 形参 `prog_id`：ProgID；
    /// 形参 `_timeout`：调用超时（未使用）。
    fn create_object(&self, prog_id: &str, _timeout: Duration) -> Result<ComObject, ComError> {
        self.record(ComCall::Create {
            prog_id: prog_id.to_owned(),
        });
        match prog_id {
            BARTENDER_PROG_ID | CODESOFT_PROG_ID => Ok(self.object(prog_id)),
            other => Err(ComError::NotRegistered(other.to_owned())),
        }
    }

    /// 返回对象属性：可注入失败/空值，否则返回对象句柄。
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
        match self.take_failure(name) {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// 记录方法调用：`Open`/`Item` 返回对象，其余返回空 Variant；可注入失败/空值。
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

/// 固定名称列表的假打印机目录。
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

/// 记录文档投递的假后端。
#[derive(Default)]
struct RecordingDoc {
    /// 已记录（打印机、datatype、字节）。
    records: Mutex<Vec<(String, String, Vec<u8>)>>,
}

impl RecordingDoc {
    /// 返回记录快照。
    fn records(&self) -> Vec<(String, String, Vec<u8>)> {
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl DocPrinterBackend for RecordingDoc {
    /// 记录一次文档投递。
    ///
    /// 形参 `printer`：打印机名；
    /// 形参 `datatype`：数据类型；
    /// 形参 `bytes`：文档字节。
    fn send_document(&self, printer: &str, datatype: &str, bytes: &[u8]) -> Result<(), PrintError> {
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((printer.to_owned(), datatype.to_owned(), bytes.to_vec()));
        Ok(())
    }
}

/// 无操作位图后端。
struct NoopBitmap;

impl BitmapPrinterBackend for NoopBitmap {
    /// 空操作。
    ///
    /// 形参 `_printer`：打印机名；
    /// 形参 `_pages`：页面；
    /// 形参 `_copies`：份数。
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
    /// 形参 `_printer`：打印机名。
    fn printer_dpi(&self, _printer: &str) -> Option<u32> {
        None
    }
}

/// 无操作 RAW 后端。
struct NoopRaw;

impl RawPrinterBackend for NoopRaw {
    /// 空操作。
    ///
    /// 形参 `_printer_name`：打印机名；
    /// 形参 `_data`：指令字节。
    fn send_raw(&self, _printer_name: &str, _data: &[u8]) -> Result<(), AppError> {
        Ok(())
    }
}

/// 共享打印运行期：真实队列/任务表 + 假 COM 与记录文档后端。
struct PrintEnv {
    /// 一次打印所需的运行期端口与资源。
    runtime: PrintRuntime,
    /// 文档投递记录。
    doc: Arc<RecordingDoc>,
}

/// 组装共享打印运行期（队列、任务表、假 COM、假文档后端）。
///
/// 形参 `com`：COM 后端；
/// 形参 `settings`：打印设置（输出根目录/多列数据源等）。
fn print_env(com: Arc<dyn ComBackend>, settings: PrintSettings) -> PrintEnv {
    let catalog: Arc<dyn PrinterCatalog> = Arc::new(StaticCatalog {
        names: vec![PRINTER.to_owned()],
    });
    let names = Arc::new(PrinterNameCache::new(Arc::clone(&catalog)));
    let fonts = Arc::new(FontRegistry::discover(&FontConfig {
        fonts_dir: std::env::temp_dir()
            .join(format!("ol-p5-acceptance-fonts-{}-missing", process::id())),
        fonts_default: String::new(),
        fonts_optional: String::new(),
        use_ttf: true,
        system_font_dirs: Vec::new(),
    }));
    let raw: Arc<dyn RawPrinterBackend> = Arc::new(NoopRaw);
    let doc = Arc::new(RecordingDoc::default());
    let doc_backend: Arc<dyn DocPrinterBackend> = Arc::clone(&doc) as Arc<dyn DocPrinterBackend>;
    let bitmap: Arc<dyn BitmapPrinterBackend> = Arc::new(NoopBitmap);
    let html: Arc<dyn HtmlRenderer> = Arc::new(UnavailableHtmlRenderer);
    let backends = RenderBackends::new(
        Arc::clone(&raw),
        Arc::clone(&doc_backend),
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
        Arc::clone(&catalog),
    ));
    PrintEnv {
        runtime: PrintRuntime {
            names,
            raw,
            doc: doc_backend,
            bitmap,
            queue,
            settings,
            fonts,
            tasks,
            callback,
            html,
            pdfium_dir: None,
            com,
        },
        doc,
    }
}

/// 构造打印设置：72 DPI，输出到测试根目录，可选多列数据源。
///
/// 形参 `dir`：输出根目录；
/// 形参 `datas_path`：多列数据源目录（空串表示未配置）；
/// 形参 `datas_file_name`：多列数据源文件名。
fn settings(dir: &Path, datas_path: &str, datas_file_name: Option<&str>) -> PrintSettings {
    PrintSettings {
        print_dpi: 72,
        user_dir: dir.to_path_buf(),
        multicolumn_print: !datas_path.is_empty() || datas_file_name.is_some(),
        datas_path: datas_path.to_owned(),
        datas_file_name: datas_file_name.map(str::to_owned),
        ..PrintSettings::default()
    }
}

/// 构造保持键序的打印数据行。
///
/// 形参 `pairs`：按键序给出的键值对。
fn row(pairs: &[(&str, Value)]) -> PrintData {
    let mut map = Map::new();
    for (key, value) in pairs {
        map.insert((*key).to_owned(), value.clone());
    }
    map
}

/// 构造 COM 类打印请求。
///
/// 形参 `tool_code`：工具类型编码（2 BarTender / 3 CodeSoft）；
/// 形参 `template`：模板文件路径；
/// 形参 `rows`：打印数据行。
fn com_request(tool_code: i32, template: &Path, rows: Vec<PrintData>) -> PrintRequest {
    PrintRequest {
        prt_tool_type: Some(tool_code),
        print_service_name: Some(PRINTER.to_owned()),
        temp_path: Some(template.display().to_string()),
        print_datas: Some(rows),
        ..PrintRequest::default()
    }
}

/// 把调用记录渲染为「操作 成员 (参数)」序列（忽略 Release 与对象标签）。
///
/// 形参 `calls`：COM 调用记录。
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

/// 统计指定成员的方法调用次数。
///
/// 形参 `calls`：调用记录；
/// 形参 `name`：方法名。
fn invoke_count(calls: &[ComCall], name: &str) -> usize {
    calls
        .iter()
        .filter(|call| matches!(call, ComCall::Invoke { name: invoked, .. } if invoked == name))
        .count()
}

/// 收集对象释放的诊断标签。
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

/// 读取首表单元格（保留 `Data` 类型），返回（表名，行）。
///
/// 形参 `path`：工作簿路径。
fn read_first_sheet(path: &Path) -> (String, Vec<Vec<Data>>) {
    let mut workbook = open_workbook_auto(path).expect("数据源文件应可被 calamine 读回");
    let name = workbook.sheet_names().first().cloned().expect("应有首表");
    let range = workbook.worksheet_range(&name).expect("首表应可读取");
    let rows = range.rows().map(|row| row.to_vec()).collect();
    (name, rows)
}

/// 把单元格渲染为断言文本（空白为空串）。
///
/// 形参 `cell`：calamine 单元格。
fn cell_text(cell: &Data) -> String {
    match cell {
        Data::String(text) => text.clone(),
        Data::Int(value) => value.to_string(),
        Data::Float(value) => value.to_string(),
        Data::Bool(flag) => flag.to_string(),
        Data::Empty
        | Data::DateTime(_)
        | Data::DateTimeIso(_)
        | Data::DurationIso(_)
        | Data::Error(_) => String::new(),
    }
}

/// BarTender 多列打印：调度器 → 假 COM → xlsx/xls 数据源 → calamine 读回。
#[test]
fn should_print_bartender_multicolumn_datasource_end_to_end_for_xlsx_and_xls() {
    let dir = TempDir::new("bartender-multicolumn");
    let template = dir.path().join("template.btw");
    fs::write(&template, b"BTW").expect("写入模板应成功");

    for file_name in ["发货.xlsx", "发货.xls"] {
        let datas_dir = dir
            .path()
            .join(format!("datas-{}", file_name.replace('.', "-")));
        let com = FakeCom::new();
        let env = print_env(
            Arc::clone(&com) as Arc<dyn ComBackend>,
            settings(
                dir.path(),
                &datas_dir.display().to_string(),
                Some(file_name),
            ),
        );
        let dispatcher = PrintDispatcher::new(vec![Arc::new(BartenderPrintProvider::with_options(
            dir.path().to_path_buf(),
            instant_retry(),
        )) as Arc<dyn PrintProvider>])
        .expect("注册 BarTender Provider 应成功");

        let mut request = com_request(
            2,
            &template,
            vec![
                row(&[
                    ("name", json!("张三")),
                    ("qty", json!(2)),
                    ("price", json!(1.5)),
                    ("active", json!(true)),
                    ("createTime", json!("2026-12-27 10:11:12")),
                    ("note", Value::Null),
                ]),
                row(&[
                    ("name", json!("李四")),
                    ("qty", json!(3)),
                    ("price", json!(2.0)),
                    ("active", json!(false)),
                    ("createTime", json!("2026-12-28 09:08:07")),
                    ("note", json!("加急")),
                ]),
            ],
        );
        assert_eq!(
            dispatcher.print(&mut request, &env.runtime),
            Ok("打印成功".to_owned()),
            "{file_name}"
        );
        let time_zone = request
            .request_time_zone
            .clone()
            .expect("调度器应写入行级时区");
        assert!(time_zone.starts_with("UTC"), "{file_name}: {time_zone}");

        // 多列模式只触发一次 PrintOut，不逐键 SetNamedSubStringValue。
        let calls = com.calls();
        let sequence = member_sequence(&calls);
        assert_eq!(
            sequence,
            vec![
                format!("create {BARTENDER_PROG_ID}"),
                "get Formats".to_owned(),
                format!("invoke Open ({},false,)", template.display()),
                "get PrintSetup".to_owned(),
                format!("put Printer {PRINTER}"),
                "invoke PrintOut (false,false)".to_owned(),
                "invoke Close (0)".to_owned(),
            ],
            "{file_name}"
        );
        assert_eq!(
            invoke_count(&calls, "SetNamedSubStringValue"),
            0,
            "{file_name}"
        );

        // 读回表头/数据行：所有单元格为 Java toString 文本，null 为空白，日期保持规范串。
        let datasource = datas_dir.join(file_name);
        let (sheet, rows) = read_first_sheet(&datasource);
        assert_eq!(sheet, "Sheet1", "{file_name}");
        let expected_headers = [
            "name",
            "qty",
            "price",
            "active",
            "createTime",
            "note",
            "requestTimeZone",
        ];
        let header: Vec<String> = rows[0].iter().map(cell_text).collect();
        assert_eq!(header, expected_headers, "{file_name} 表头");
        let first: Vec<String> = rows[1].iter().map(cell_text).collect();
        assert_eq!(
            first,
            vec![
                "张三".to_owned(),
                "2".to_owned(),
                "1.5".to_owned(),
                "true".to_owned(),
                "2026-12-27 10:11:12".to_owned(),
                String::new(),
                time_zone.clone(),
            ],
            "{file_name} 首行"
        );
        let second: Vec<String> = rows[2].iter().map(cell_text).collect();
        assert_eq!(
            second,
            vec![
                "李四".to_owned(),
                "3".to_owned(),
                "2.0".to_owned(),
                "false".to_owned(),
                "2026-12-28 09:08:07".to_owned(),
                "加急".to_owned(),
                time_zone,
            ],
            "{file_name} 次行"
        );
        // 所有单元格均为文本（对齐源 setCellValue(String)）。
        assert!(
            rows.iter()
                .flatten()
                .all(|cell| matches!(cell, Data::String(_) | Data::Empty)),
            "{file_name} 应为文本单元格: {rows:?}"
        );

        dispatcher.shutdown();
        env.runtime.queue.shutdown(Duration::from_secs(2));
    }
}

/// BarTender 多列配置缺失：经调度器返回 5000 源文案，未触发 PrintOut，finally 关闭格式。
#[test]
fn should_report_bartender_multicolumn_configuration_errors_through_dispatcher() {
    let dir = TempDir::new("bartender-multicolumn-config");
    let template = dir.path().join("template.btw");
    fs::write(&template, b"BTW").expect("写入模板应成功");
    let cases = [
        (
            settings(dir.path(), "", Some("data.xlsx")),
            "客户端配置文件数据源路径datasPath属性不存在,无法使用bartender多列打印,请检查配置文件信息",
        ),
        (
            settings(
                dir.path(),
                &dir.path().join("datas").display().to_string(),
                None,
            ),
            "客户端配置文件数据源文件名datasFileName属性不存在,无法使用bartender多列打印,请检查配置文件信息",
        ),
    ];
    for (print_settings, expected) in cases {
        let com = FakeCom::new();
        let env = print_env(Arc::clone(&com) as Arc<dyn ComBackend>, print_settings);
        let dispatcher = PrintDispatcher::new(vec![Arc::new(BartenderPrintProvider::with_options(
            dir.path().to_path_buf(),
            instant_retry(),
        )) as Arc<dyn PrintProvider>])
        .expect("注册 BarTender Provider 应成功");
        let mut request = com_request(2, &template, vec![row(&[("name", json!("张三"))])]);
        assert_eq!(
            dispatcher.print(&mut request, &env.runtime),
            Err(PrintError::business(5000, expected))
        );
        let calls = com.calls();
        assert_eq!(invoke_count(&calls, "PrintOut"), 0, "{expected}");
        assert_eq!(invoke_count(&calls, "Close"), 1, "{expected}");
        dispatcher.shutdown();
        env.runtime.queue.shutdown(Duration::from_secs(2));
    }
}

/// CodeSoft：调度器 → 假 COM 完整序列（含行级时区变量）与对象释放/CloseAll。
#[test]
fn should_print_codesoft_full_com_sequence_through_dispatcher() {
    let dir = TempDir::new("codesoft-seq");
    let template = dir.path().join("template.lbl");
    fs::write(&template, b"LBL").expect("写入模板应成功");
    let com = FakeCom::new();
    let env = print_env(
        Arc::clone(&com) as Arc<dyn ComBackend>,
        settings(dir.path(), "", None),
    );
    let dispatcher = PrintDispatcher::new(vec![Arc::new(CodeSoftPrintProvider::with_options(
        dir.path().to_path_buf(),
        instant_retry(),
    )) as Arc<dyn PrintProvider>])
    .expect("注册 CodeSoft Provider 应成功");
    let mut request = com_request(
        3,
        &template,
        vec![row(&[("name", json!("张三")), ("qty", json!(2))])],
    );
    assert_eq!(
        dispatcher.print(&mut request, &env.runtime),
        Ok("打印成功".to_owned())
    );
    let time_zone = request
        .request_time_zone
        .clone()
        .expect("调度器应写入行级时区");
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
        format!("invoke SwitchTo ({PRINTER})"),
        "invoke Variables ()".to_owned(),
        "invoke FreeVariables ()".to_owned(),
        "invoke FormVariables ()".to_owned(),
        "invoke Item (name)".to_owned(),
        "invoke value (张三)".to_owned(),
        "invoke Item (name)".to_owned(),
        "invoke value (张三)".to_owned(),
        "invoke Item (qty)".to_owned(),
        "invoke value (2)".to_owned(),
        "invoke Item (qty)".to_owned(),
        "invoke value (2)".to_owned(),
        "invoke Item (requestTimeZone)".to_owned(),
        format!("invoke value ({time_zone})"),
        "invoke Item (requestTimeZone)".to_owned(),
        format!("invoke value ({time_zone})"),
        "invoke PrintLabel (1,1,0,1,0,)".to_owned(),
        "invoke FormFeed ()".to_owned(),
        "invoke CloseAll (1)".to_owned(),
    ];
    let calls = com.calls();
    assert_eq!(member_sequence(&calls), expected);
    // 文档与变量集合均显式释放，且 CloseAll 在 finally 恰好一次。
    let released = released_labels(&calls);
    for suffix in [".Open", ".Variables", ".FreeVariables", ".FormVariables"] {
        assert!(
            released.iter().any(|label| label.ends_with(suffix)),
            "{suffix} 应释放: {released:?}"
        );
    }
    assert_eq!(invoke_count(&calls, "CloseAll"), 1);

    // 错误路径：Open 连续返回 VT_NULL → retryOnNull 3 次后 5000 文案，finally CloseAll。
    let com = FakeCom::new();
    com.null("Open", 3);
    let env = print_env(
        Arc::clone(&com) as Arc<dyn ComBackend>,
        settings(dir.path(), "", None),
    );
    let dispatcher = PrintDispatcher::new(vec![Arc::new(CodeSoftPrintProvider::with_options(
        dir.path().to_path_buf(),
        instant_retry(),
    )) as Arc<dyn PrintProvider>])
    .expect("注册 CodeSoft Provider 应成功");
    let mut request = com_request(3, &template, vec![row(&[("name", json!("张三"))])]);
    assert_eq!(
        dispatcher.print(&mut request, &env.runtime),
        Err(PrintError::business(
            5000,
            format!("打印工具类型[CodeSoft]执行失败: CodeSoft, 错误: Open file fail: {absolute}")
        ))
    );
    let calls = com.calls();
    assert_eq!(invoke_count(&calls, "Open"), 3, "retryOnNull 应尝试 3 次");
    assert_eq!(invoke_count(&calls, "PrintLabel"), 0, "打开失败不应打印");
    assert_eq!(invoke_count(&calls, "CloseAll"), 1);

    // 超时路径：PrintLabel 返回 Timeout → 系统错误「CodeSoft 打印超时」，不重试。
    let com = FakeCom::new();
    com.fail("PrintLabel", 1, ComError::Timeout);
    let env = print_env(
        Arc::clone(&com) as Arc<dyn ComBackend>,
        settings(dir.path(), "", None),
    );
    let dispatcher = PrintDispatcher::new(vec![Arc::new(CodeSoftPrintProvider::with_options(
        dir.path().to_path_buf(),
        instant_retry(),
    )) as Arc<dyn PrintProvider>])
    .expect("注册 CodeSoft Provider 应成功");
    let mut request = com_request(3, &template, vec![row(&[("name", json!("张三"))])]);
    assert_eq!(
        dispatcher.print(&mut request, &env.runtime),
        Err(PrintError::system("CodeSoft 打印超时"))
    );
    let calls = com.calls();
    assert_eq!(invoke_count(&calls, "PrintLabel"), 1, "超时不应重试");
    assert_eq!(invoke_count(&calls, "FormFeed"), 0);
    assert_eq!(invoke_count(&calls, "CloseAll"), 1);

    dispatcher.shutdown();
    env.runtime.queue.shutdown(Duration::from_secs(2));
}

/// 打印队列 + 任务表：同一运行期的文档任务完成后为 SUCCESS /「打印成功」。
#[test]
fn should_complete_queued_document_task_as_success_with_shared_runtime() {
    let dir = TempDir::new("queue-task");
    let com: Arc<dyn ComBackend> = Arc::new(NoopComBackend);
    let env = print_env(com, settings(dir.path(), "", None));
    let task_id = env.runtime.tasks.submit();
    let job = PrintJob {
        task_id: task_id.clone(),
        printer: PRINTER.to_owned(),
        payload: PrintPayload::Render(RenderContentOwned::Bytes(b"hello-p5".to_vec())),
        source: ContentSource::Text,
        render_mode: RenderMode::TextPlain,
        content_to_pdf: false,
        template_format: None,
        ctx: PdfPrintContext::create_default(),
        pdf_path: dir.path().join("queued.pdf"),
        callback_url: None,
        reply: None,
    };
    let handle = env.runtime.queue.enqueue(job).expect("入队应成功");
    let result = handle
        .wait_result(Duration::from_secs(5))
        .expect("任务应在 5 秒内完成");
    assert_eq!(result.status, PrintTaskStatus::Success);
    assert_eq!(result.result_msg.as_deref(), Some("打印成功"));
    let queried = env
        .runtime
        .tasks
        .query(&task_id)
        .expect("任务表应保留任务结果");
    assert_eq!(queried.status, PrintTaskStatus::Success);
    assert_eq!(queried.result_msg.as_deref(), Some("打印成功"));
    let records = env.doc.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].0, PRINTER);
    assert_eq!(records[0].1, "TEXT");
    assert_eq!(records[0].2, b"hello-p5");

    env.runtime.queue.shutdown(Duration::from_secs(2));
}

/// 零退避重试（测试不产生真实等待）。
fn instant_retry() -> ComRetryPolicy {
    ComRetryPolicy {
        attempts: 3,
        initial_backoff: Duration::ZERO,
    }
}

/// 假发现 Provider：记录心跳/关闭次数。
struct FakeDiscoveryProvider {
    /// 类型标识。
    kind: &'static str,
    /// 共享计数器。
    counters: Arc<DiscoveryCounters>,
}

/// 假 Provider 与装配器的共享计数。
#[derive(Default)]
struct DiscoveryCounters {
    /// 心跳触发次数。
    heartbeats: AtomicUsize,
    /// 关闭次数。
    shutdowns: AtomicUsize,
}

impl DiscoveryProvider for FakeDiscoveryProvider {
    /// 返回注入的类型标识。
    fn provider_type(&self) -> &'static str {
        self.kind
    }

    /// 记录一次心跳。
    fn trigger_heartbeat<'a>(
        &'a self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        self.counters.heartbeats.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {})
    }

    /// 记录一次关闭。
    fn shutdown(
        self: Box<Self>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'static>> {
        self.counters.shutdowns.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {})
    }
}

/// 假装配器捕获：装配次数、自身信息与回调。
#[derive(Default)]
struct BuilderCapture {
    /// 装配调用次数。
    calls: AtomicUsize,
    /// 收到的自身信息。
    self_info: Mutex<Option<PeerInfo>>,
    /// 收到的回调。
    callback: Mutex<Option<Arc<dyn DiscoveryCallback>>>,
    /// 共享计数器。
    counters: Arc<DiscoveryCounters>,
}

impl BuilderCapture {
    /// 返回装配调用次数。
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    /// 返回捕获的自身信息。
    fn self_info(&self) -> Option<PeerInfo> {
        self.self_info
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// 返回捕获的回调。
    fn callback(&self) -> Arc<dyn DiscoveryCallback> {
        self.callback
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .expect("装配器应已捕获回调")
    }
}

/// 构造假装配器：按已启用子开关返回 UDP → mDNS → Gossip 顺序的假 Provider。
///
/// 形参 `capture`：启动参数与计数捕获。
fn fake_builder(capture: Arc<BuilderCapture>) -> ProviderBuilder {
    Arc::new(move |properties, self_info, callback, _now_ms| {
        let capture = Arc::clone(&capture);
        Box::pin(async move {
            capture.calls.fetch_add(1, Ordering::SeqCst);
            *capture
                .self_info
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(self_info);
            *capture
                .callback
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(callback);
            let mut providers: Vec<Box<dyn DiscoveryProvider>> = Vec::new();
            for (enabled, kind) in [
                (properties.udp.enabled, "udp-multicast"),
                (properties.mdns.enabled, "mdns"),
                (properties.gossip.enabled, "gossip"),
            ] {
                if enabled {
                    providers.push(Box::new(FakeDiscoveryProvider {
                        kind,
                        counters: Arc::clone(&capture.counters),
                    }));
                }
            }
            Ok(providers)
        })
    })
}

/// 构造发现属性：总开关与子开关按参数，其余取源默认值。
///
/// 形参 `enabled`：发现总开关；
/// 形参 `children`：是否启用 udp/mdns/gossip 三类子 Provider。
fn discovery_properties(enabled: bool, children: bool) -> DiscoveryProperties {
    DiscoveryProperties {
        enabled,
        client_id: "self-1".to_owned(),
        client_name: "验收节点".to_owned(),
        port: 8080,
        peer_timeout: Duration::from_millis(1_000),
        evict_interval: Duration::from_millis(50),
        udp: UdpProperties {
            enabled: children,
            multicast_group: "239.255.255.250".to_owned(),
            multicast_port: 54321,
            heartbeat_interval: Duration::from_secs(5),
            ttl: 1,
            network_interface: None,
        },
        mdns: MdnsProperties {
            enabled: children,
            service_type: "_print-discovery._tcp.local.".to_owned(),
            renew_interval: Duration::from_secs(10),
        },
        gossip: GossipProperties {
            enabled: children,
            tcp_port: 54322,
            udp_port: 54323,
            seed_nodes: Vec::new(),
            protocol_period: Duration::from_secs(1),
            indirect_probes: 3,
            suspect_timeout: Duration::from_secs(5),
        },
    }
}

/// 构造发现服务：假时钟、假本机 IP、假 Provider 装配器。
///
/// 形参 `properties`：发现属性；
/// 形参 `start_ms`：假时钟初值（epoch 毫秒）。
fn discovery_service(
    properties: DiscoveryProperties,
    start_ms: i64,
) -> (
    Arc<DiscoveryServiceImpl>,
    Arc<AtomicI64>,
    Arc<BuilderCapture>,
) {
    let value = Arc::new(AtomicI64::new(start_ms));
    let handle = Arc::clone(&value);
    let clock: NowMsFn = Arc::new(move || handle.load(Ordering::SeqCst));
    let mut service = DiscoveryServiceImpl::with_parts(
        properties,
        Arc::new(|| vec!["P1".to_owned(), "P2".to_owned()]),
        clock,
        Arc::new(|| "192.168.1.50".to_owned()),
    );
    let capture = Arc::new(BuilderCapture::default());
    service.set_provider_builder(fake_builder(Arc::clone(&capture)));
    (Arc::new(service), value, capture)
}

/// 构造对端信息。
///
/// 形参 `client_id`：对端标识；
/// 形参 `name`：对端名称。
fn peer(client_id: &str, name: &str) -> PeerInfo {
    PeerInfo::new(
        client_id,
        name,
        "192.168.1.20",
        9000,
        vec!["Remote-P1".to_owned()],
        0,
        BTreeMap::new(),
    )
}

/// 发现编排端到端：启动/自身信息/事件顺序/心跳/过期/幂等停机。
#[tokio::test]
async fn should_orchestrate_discovery_start_events_expiry_and_shutdown_end_to_end() {
    let (service, clock, capture) = discovery_service(discovery_properties(true, true), 1_000);
    let mut events = service.subscribe();
    service.start().await;

    assert!(service.is_running());
    assert_eq!(
        service.active_provider_types(),
        vec![
            "udp-multicast".to_owned(),
            "mdns".to_owned(),
            "gossip".to_owned()
        ]
    );
    let self_info = service.get_self_info().expect("启动后应有自身信息");
    assert_eq!(self_info.client_id, "self-1");
    assert_eq!(self_info.client_name, "验收节点");
    assert_eq!(self_info.ip, "192.168.1.50");
    assert_eq!(self_info.port, 8080);
    assert_eq!(self_info.printers, vec!["P1".to_owned(), "P2".to_owned()]);
    assert_eq!(self_info.last_seen, 1_000);
    assert_eq!(capture.calls(), 1);
    assert_eq!(
        capture.self_info().expect("装配器应收到自身信息").port,
        8080
    );

    // ONLINE：首次注册；UPDATE：同 clientId 换名；事件按发生顺序。
    let callback = capture.callback();
    callback.peer_discovered(peer("peer-1", "旧名称"));
    let online = events.try_recv().expect("应收到 ONLINE 事件");
    assert_eq!(online.kind, DiscoveryEventType::Online);
    assert_eq!(online.peer_info.client_id, "peer-1");
    callback.peer_discovered(peer("peer-1", "新名称"));
    let updated = events.try_recv().expect("应收到 UPDATE 事件");
    assert_eq!(updated.kind, DiscoveryEventType::Update);
    assert_eq!(updated.peer_info.client_name, "新名称");
    assert_eq!(service.get_peers().len(), 1);
    assert_eq!(service.status().peer_count, 1);
    assert!(service.status().enabled);

    // 心跳扇出到全部 Provider。
    service.trigger_heartbeat().await;
    assert_eq!(capture.counters.heartbeats.load(Ordering::SeqCst), 3);

    // 过期清理：假时钟越过 peerTimeout 后定时任务发布 OFFLINE 并清空注册表。
    clock.store(3_000, Ordering::SeqCst);
    let offline = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match events.try_recv() {
                Ok(event) => break event,
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    })
    .await
    .expect("过期清理应在超时前发布 OFFLINE");
    assert_eq!(offline.kind, DiscoveryEventType::Offline);
    assert_eq!(offline.peer_info.client_id, "peer-1");
    assert!(service.get_peers().is_empty());
    assert_eq!(service.status().peer_count, 0);

    // 幂等停机：Provider 各关闭一次，状态清空；再次停机无额外关闭。
    service.shutdown().await;
    assert!(!service.is_running());
    assert_eq!(capture.counters.shutdowns.load(Ordering::SeqCst), 3);
    assert!(service.active_provider_types().is_empty());
    assert!(service.get_peers().is_empty());
    service.shutdown().await;
    assert_eq!(capture.counters.shutdowns.load(Ordering::SeqCst), 3);
}

/// 发现总开关关闭：不调用装配器、无 Provider/自身信息/事件/心跳副作用。
#[tokio::test]
async fn should_skip_all_discovery_side_effects_when_disabled() {
    let (service, _clock, capture) = discovery_service(discovery_properties(false, true), 1_000);
    let mut events = service.subscribe();
    service.start().await;
    assert!(!service.is_running());
    assert_eq!(capture.calls(), 0, "未启用时不得装配 Provider");
    assert!(service.get_self_info().is_none());
    assert!(service.get_peers().is_empty());
    let status = service.status();
    assert!(!status.enabled);
    assert_eq!(status.peer_count, 0);
    assert!(status.active_providers.is_empty());
    service.trigger_heartbeat().await;
    assert_eq!(capture.counters.heartbeats.load(Ordering::SeqCst), 0);
    assert!(events.try_recv().is_err(), "未启动不应发布事件");
    service.shutdown().await;
    assert_eq!(capture.counters.shutdowns.load(Ordering::SeqCst), 0);
    assert_eq!(capture.calls(), 0);
}
