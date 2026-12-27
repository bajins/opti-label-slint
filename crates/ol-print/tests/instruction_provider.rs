//! 指令类打印 Provider 与 `PrintDispatcher` 集成测试。
//!
//! 覆盖：调度器路由/错误码/时区归一化/重复类型、打印机名称缓存与 TTL、指令 Provider 的
//! 占位符与生成路径分流、`tempPath` 文件回退、`tempDataByte` 优先级、逻辑名→系统服务
//! 包含匹配、错误文案与发送前缀唯一性。所有外部依赖（打印机目录、原始指令发送、文档/
//! 位图/HTML 后端）均以内存假实现替代，不触达真实打印。

use ol_core::error::AppError;
use ol_core::model::PrtToolType;
use ol_core::print::data::PrintData;
use ol_core::print::dispatch::RawPrinterBackend;
use ol_print::engine::{
    BitmapPrinterBackend, DocPrinterBackend, HtmlRenderer, InstructionPrintProvider,
    NoopComBackend, PrintCallbackExecutor, PrintDispatcher, PrintError, PrintPage, PrintProvider,
    PrintQueueService, PrintRequest, PrintRuntime, PrintSettings, PrintTaskManager, PrinterCatalog,
    PrinterNameCache, RenderBackends, UnavailableHtmlRenderer,
};
use ol_print::fonts::{FontConfig, FontRegistry};
use serde_json::{Value, json};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

/// 测试临时目录序号，保证并行用例互不干扰。
static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

/// 测试独占临时目录（`%TEMP%/ol-instruction-provider-<pid>-<seq>-<label>`）。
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
        let path = env::temp_dir().join(format!(
            "ol-instruction-provider-{}-{sequence}-{label}",
            process::id()
        ));
        fs::create_dir_all(&path).expect("创建临时目录应成功");
        Self { path }
    }

    /// 返回目录路径。
    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        for _ in 0..20 {
            if fs::remove_dir_all(&self.path).is_ok() || !self.path.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

/// 记录原始指令发送调用并可按需失败的假后端。
struct RecordingRaw {
    /// 已发送的（打印机名，字节）序列。
    sent: Mutex<Vec<(String, Vec<u8>)>>,
    /// 非空时每次发送都返回该消息对应的内部错误（先记录后失败）。
    failure: Mutex<Option<String>>,
}

impl RecordingRaw {
    /// 创建恒成功的记录后端。
    fn ok() -> Arc<Self> {
        Arc::new(Self {
            sent: Mutex::new(Vec::new()),
            failure: Mutex::new(None),
        })
    }

    /// 取出已记录发送序列。
    fn sent(&self) -> Vec<(String, Vec<u8>)> {
        self.sent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// 设置发送失败消息。
    ///
    /// 形参 `message`：后端返回的内部错误消息。
    fn fail_with(&self, message: &str) {
        *self.failure.lock().unwrap_or_else(PoisonError::into_inner) = Some(message.to_owned());
    }
}

impl RawPrinterBackend for RecordingRaw {
    fn send_raw(&self, printer_name: &str, data: &[u8]) -> Result<(), AppError> {
        self.sent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((printer_name.to_owned(), data.to_vec()));
        let failure = self
            .failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match failure {
            Some(message) => Err(AppError::internal(message)),
            None => Ok(()),
        }
    }
}

/// 可变的假打印机目录：名称可在用例中切换。
struct MutableCatalog {
    /// 当前系统打印机名称。
    names: Mutex<Vec<String>>,
}

impl MutableCatalog {
    /// 创建带初始名称的目录。
    ///
    /// 形参 `names`：初始系统打印机名称。
    fn new(names: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            names: Mutex::new(names.iter().map(|name| (*name).to_owned()).collect()),
        })
    }

    /// 替换名称列表。
    ///
    /// 形参 `names`：新的系统打印机名称。
    fn set(&self, names: &[&str]) {
        *self.names.lock().unwrap_or_else(PoisonError::into_inner) =
            names.iter().map(|name| (*name).to_owned()).collect();
    }
}

impl PrinterCatalog for MutableCatalog {
    fn list_printer_names(&self) -> Vec<String> {
        self.names
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// 可控假时钟（epoch 毫秒）。
struct Clock {
    /// 当前时间。
    now_ms: AtomicI64,
}

impl Clock {
    /// 创建指定时刻的时钟。
    ///
    /// 形参 `now`：初始 epoch 毫秒。
    fn new(now: i64) -> Arc<Self> {
        Arc::new(Self {
            now_ms: AtomicI64::new(now),
        })
    }

    /// 设置当前时刻。
    ///
    /// 形参 `now`：目标 epoch 毫秒。
    fn set(&self, now: i64) {
        self.now_ms.store(now, Ordering::SeqCst);
    }

    /// 返回传给打印机名称缓存的时间提供器。
    fn now_fn(self: &Arc<Self>) -> Arc<dyn Fn() -> i64 + Send + Sync> {
        let clock = Arc::clone(self);
        Arc::new(move || clock.now_ms.load(Ordering::SeqCst))
    }
}

/// 不发送文档的占位文档后端。
struct NoopDoc;

impl DocPrinterBackend for NoopDoc {
    fn send_document(
        &self,
        _printer: &str,
        _datatype: &str,
        _bytes: &[u8],
    ) -> Result<(), PrintError> {
        Ok(())
    }
}

/// 不打印位图的占位位图后端。
struct NoopBitmap;

impl BitmapPrinterBackend for NoopBitmap {
    fn print_pages(
        &self,
        _printer: &str,
        _pages: &[PrintPage],
        _copies: u32,
    ) -> Result<(), PrintError> {
        Ok(())
    }

    fn printer_dpi(&self, _printer: &str) -> Option<u32> {
        None
    }
}

/// 测试运行环境：运行期资源集合与可观测假实现。
struct TestEnv {
    /// 传给 Provider/Dispatcher 的运行期资源集合。
    runtime: PrintRuntime,
    /// 原始指令发送记录后端。
    raw: Arc<RecordingRaw>,
}

/// 构造测试运行环境。
///
/// 形参 `catalog`：假打印机目录；
/// 形参 `clock`：假时钟；
/// 形参 `raw`：原始指令发送记录后端。
fn build_env(catalog: Arc<MutableCatalog>, clock: Arc<Clock>, raw: Arc<RecordingRaw>) -> TestEnv {
    let names = Arc::new(PrinterNameCache::with_clock(
        catalog.clone(),
        clock.now_fn(),
    ));
    let fonts = Arc::new(FontRegistry::discover(&FontConfig {
        fonts_dir: env::temp_dir().join(format!(
            "ol-instruction-provider-fonts-{}-missing",
            process::id()
        )),
        fonts_default: String::new(),
        fonts_optional: String::new(),
        use_ttf: true,
        system_font_dirs: Vec::new(),
    }));
    let tasks = Arc::new(PrintTaskManager::new());
    let callback = Arc::new(PrintCallbackExecutor::new());
    let settings = Arc::new(PrintSettings::default());
    let doc: Arc<dyn DocPrinterBackend> = Arc::new(NoopDoc);
    let bitmap: Arc<dyn BitmapPrinterBackend> = Arc::new(NoopBitmap);
    let html: Arc<dyn HtmlRenderer> = Arc::new(UnavailableHtmlRenderer);
    let raw_dyn: Arc<dyn RawPrinterBackend> = raw.clone();
    let backends = RenderBackends::new(
        raw_dyn.clone(),
        doc.clone(),
        bitmap.clone(),
        html.clone(),
        fonts.clone(),
        None,
    );
    let queue = Arc::new(PrintQueueService::new(
        backends,
        tasks.clone(),
        callback.clone(),
        settings.clone(),
        fonts.clone(),
        None,
        catalog.clone(),
    ));
    let runtime = PrintRuntime {
        names,
        raw: raw_dyn,
        doc,
        bitmap,
        queue,
        settings,
        fonts,
        tasks,
        callback,
        html,
        pdfium_dir: None,
        com: Arc::new(NoopComBackend),
    };
    TestEnv { runtime, raw }
}

/// 以固定打印机名称构造测试环境。
///
/// 形参 `printers`：系统打印机名称。
fn env_with_printers(printers: &[&str]) -> TestEnv {
    build_env(
        MutableCatalog::new(printers),
        Clock::new(0),
        RecordingRaw::ok(),
    )
}

/// 构造保持键序的打印数据行。
///
/// 形参 `pairs`：按键序给出的键值对。
fn row(pairs: &[(&str, Value)]) -> PrintData {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect()
}

/// 构造通过路由/数据校验的基础请求。
///
/// 形参 `tool_type`：工具类型；
/// 形参 `printer`：逻辑打印机名。
fn base_request(tool_type: PrtToolType, printer: &str) -> PrintRequest {
    PrintRequest {
        prt_tool_type: Some(tool_type.code()),
        print_service_name: Some(printer.to_owned()),
        label_temp_data: Some(b"#name#".to_vec()),
        print_datas: Some(vec![row(&[("name", json!("Tom"))])]),
        ..PrintRequest::default()
    }
}

/// 断言字符串为 `UTC` 或 `UTC±HH:MM` 形态。
///
/// 形参 `value`：待检查的时区字符串。
fn assert_utc_offset(value: &str) {
    if value == "UTC" {
        return;
    }
    let rest = value.strip_prefix("UTC").expect("应以 UTC 开头");
    let sign = rest.as_bytes().first().copied().expect("应有符号位");
    assert!(matches!(sign, b'+' | b'-'), "符号位应为 + 或 -: {value}");
    let (hours, minutes) = rest[1..].split_once(':').expect("应含冒号");
    assert_eq!(hours.len(), 2, "小时应为两位: {value}");
    assert_eq!(minutes.len(), 2, "分钟应为两位: {value}");
    let hours: u32 = hours.parse().expect("小时应为数字");
    let minutes: u32 = minutes.parse().expect("分钟应为数字");
    assert!(hours <= 23, "小时越界: {value}");
    assert!(minutes < 60, "分钟越界: {value}");
}

/// 记录调度器下发请求的假提供者。
struct RecordingProvider {
    /// 声明的工具类型。
    tool_type: PrtToolType,
    /// 收到的请求快照。
    calls: Mutex<Vec<PrintRequest>>,
    /// 返回结果消息。
    result: String,
}

impl RecordingProvider {
    /// 创建记录型提供者。
    ///
    /// 形参 `tool_type`：工具类型；
    /// 形参 `result`：`print` 返回的结果。
    fn new(tool_type: PrtToolType, result: &str) -> Arc<Self> {
        Arc::new(Self {
            tool_type,
            calls: Mutex::new(Vec::new()),
            result: result.to_owned(),
        })
    }

    /// 取出已记录的请求快照。
    fn calls(&self) -> Vec<PrintRequest> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl PrintProvider for RecordingProvider {
    fn tool_type(&self) -> PrtToolType {
        self.tool_type
    }

    fn print(&self, request: &mut PrintRequest, _env: &PrintRuntime) -> Result<String, PrintError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request.clone());
        Ok(self.result.clone())
    }
}

/// 声明指定类型但从不被路由的桩提供者。
struct StubProvider {
    /// 声明的工具类型。
    tool_type: PrtToolType,
}

impl PrintProvider for StubProvider {
    fn tool_type(&self) -> PrtToolType {
        self.tool_type
    }

    fn print(
        &self,
        _request: &mut PrintRequest,
        _env: &PrintRuntime,
    ) -> Result<String, PrintError> {
        Ok("stub".to_owned())
    }
}

/// 构造一个最小可解码面板的 JSON 模板字节（含一个静态文本组件）。
fn panel_template() -> Vec<u8> {
    serde_json::to_vec(&json!({
        "charSet": "UTF-8",
        "paperWidth": 100.0,
        "paperHeight": 100.0,
        "modelList": [{
            "classify": "text",
            "left": 10,
            "top": 10,
            "width": 80,
            "height": 20,
            "codeText": "12345hello",
            "fontFamily": "SansSerif",
            "fontSize": 6.0,
            "fontColor": "#000000",
            "fontAlign": "left"
        }],
        "modelParameterList": []
    }))
    .expect("面板模板 JSON 应可序列化")
}

#[test]
fn should_route_by_tool_type_and_normalize_time_zone_before_provider() {
    let env = env_with_printers(&["PrinterA"]);
    let provider = RecordingProvider::new(PrtToolType::Zpl, "provider-result");
    let dispatcher = PrintDispatcher::new(vec![provider.clone() as Arc<dyn PrintProvider>])
        .expect("构造调度器应成功");
    let mut request = PrintRequest {
        prt_tool_type: Some(PrtToolType::Zpl.code()),
        print_service_name: Some("PrinterA".to_owned()),
        print_datas: Some(vec![row(&[
            ("orderTime", json!("2026-01-02 03:04:05")),
            ("requestTimeZone", json!("OLD")),
        ])]),
        ..PrintRequest::default()
    };

    assert_eq!(
        dispatcher
            .print(&mut request, &env.runtime)
            .expect("路由应成功"),
        "provider-result"
    );
    let captured = provider.calls().remove(0);
    let rows = captured.print_datas.as_ref().expect("应捕获数据行");
    let time_zone = rows[0]
        .get("requestTimeZone")
        .and_then(Value::as_str)
        .expect("应写入 requestTimeZone");
    assert_utc_offset(time_zone);
    assert_eq!(
        rows[0].get("orderTime"),
        Some(&json!("2026-01-02 03:04:05"))
    );
    assert_eq!(captured.request_time_zone.as_deref(), Some(time_zone));
    assert_eq!(request.request_time_zone.as_deref(), Some(time_zone));
}

#[test]
fn should_reject_missing_and_unsupported_tool_types() {
    let env = env_with_printers(&[]);
    let dispatcher = PrintDispatcher::new(Vec::new()).expect("空调度器应可构造");

    let mut missing = PrintRequest::default();
    assert_eq!(
        dispatcher
            .print(&mut missing, &env.runtime)
            .expect_err("缺失工具类型应失败"),
        PrintError::business(4001, "参数 prtToolType 不能为空")
    );

    for code in [99, 4] {
        let mut request = PrintRequest {
            prt_tool_type: Some(code),
            ..PrintRequest::default()
        };
        assert_eq!(
            dispatcher
                .print(&mut request, &env.runtime)
                .expect_err("无提供者应失败"),
            PrintError::business(2461, format!("打印工具类型[{code}]未找到对应的打印提供者"))
        );
    }
}

#[test]
fn should_reject_duplicate_provider_types() {
    let first: Arc<dyn PrintProvider> = Arc::new(StubProvider {
        tool_type: PrtToolType::Zpl,
    });
    let second: Arc<dyn PrintProvider> = Arc::new(StubProvider {
        tool_type: PrtToolType::Zpl,
    });
    assert_eq!(
        PrintDispatcher::new(vec![first, second])
            .err()
            .expect("重复类型应失败"),
        "打印提供者类型冲突: type=ZPL"
    );
}

#[test]
fn should_return_printer_names_from_cache() {
    let env = env_with_printers(&["Zebra", "Brother"]);
    let dispatcher = PrintDispatcher::new(Vec::new()).expect("空调度器应可构造");
    assert_eq!(
        dispatcher.get_print_names(&env.runtime),
        vec!["Zebra".to_owned(), "Brother".to_owned()]
    );
}

#[test]
fn should_print_placeholder_frames_for_all_instruction_providers() {
    let providers = [
        (InstructionPrintProvider::zpl(), "ZPL"),
        (InstructionPrintProvider::tspl(), "TSPL"),
        (InstructionPrintProvider::epl(), "EPL"),
        (InstructionPrintProvider::esc_pos(), "ESC/POS"),
    ];
    for (provider, tool_name) in providers {
        let env = env_with_printers(&["PrinterA"]);
        let mut request = base_request(provider.tool_type(), "PrinterA");
        request.label_temp_data = Some(b"#name#|#missing#".to_vec());
        assert_eq!(
            provider
                .print(&mut request, &env.runtime)
                .unwrap_or_else(|error| panic!("{tool_name} 占位符打印应成功: {error}")),
            "打印成功"
        );
        let sent = env.raw.sent();
        assert_eq!(sent.len(), 1, "{tool_name} 应发送一帧");
        assert_eq!(sent[0].0, "PrinterA");
        assert_eq!(String::from_utf8_lossy(&sent[0].1), "Tom|#missing#");
        assert_eq!(request.print_service_name.as_deref(), Some("PrinterA"));
    }
}

#[test]
fn should_replace_placeholders_with_java_semantics_per_row() {
    let env = env_with_printers(&["PrinterA"]);
    let provider = InstructionPrintProvider::zpl();
    let mut request = base_request(PrtToolType::Zpl, "PrinterA");
    request.label_temp_data = Some(b"#name#|#none#|#num#|#float#|#flag#|#nested#".to_vec());
    request.print_datas = Some(vec![
        row(&[
            ("name", json!("A")),
            ("none", Value::Null),
            ("num", json!(18)),
            ("float", json!(1.0)),
            ("flag", json!(true)),
            ("nested", json!([1, "a"])),
        ]),
        row(&[("name", json!("B"))]),
    ]);

    provider
        .print(&mut request, &env.runtime)
        .expect("占位符打印应成功");
    let sent = env.raw.sent();
    assert_eq!(sent.len(), 2, "每条数据应发送一帧");
    assert_eq!(String::from_utf8_lossy(&sent[0].1), "A||18|1.0|true|[1, a]");
    assert_eq!(
        String::from_utf8_lossy(&sent[1].1),
        "B|#none#|#num#|#float#|#flag#|#nested#",
        "未出现的占位符保留"
    );
}

#[test]
fn should_print_generated_instructions_for_all_instruction_providers() {
    let cases = [
        (InstructionPrintProvider::zpl(), "ZPL", "^XA"),
        (InstructionPrintProvider::tspl(), "TSPL", "PRINT"),
        (InstructionPrintProvider::epl(), "EPL", "PRINT"),
        (InstructionPrintProvider::esc_pos(), "ESC/POS", "ESC @"),
    ];
    for (provider, tool_name, marker) in cases {
        let env = env_with_printers(&["PrinterA"]);
        let mut request = base_request(provider.tool_type(), "PrinterA");
        request.template_format = Some("json".to_owned());
        request.label_temp_data = Some(panel_template());
        assert_eq!(
            provider
                .print(&mut request, &env.runtime)
                .unwrap_or_else(|error| panic!("{tool_name} 生成路径应成功: {error}")),
            "打印成功"
        );
        let sent = env.raw.sent();
        assert_eq!(sent.len(), 1, "{tool_name} 生成路径应一次性发送");
        let text = String::from_utf8_lossy(&sent[0].1);
        assert!(
            text.contains(marker),
            "{tool_name} 输出应含 {marker}: {text}"
        );
        assert!(
            text.contains("hello"),
            "{tool_name} 输出应含模板文本: {text}"
        );
    }
}

#[test]
fn should_bind_print_datas_in_generation_path() {
    let env = env_with_printers(&["PrinterA"]);
    let provider = InstructionPrintProvider::zpl();
    let mut request = base_request(PrtToolType::Zpl, "PrinterA");
    request.template_format = Some("json".to_owned());
    request.label_temp_data = Some(
        serde_json::to_vec(&json!({
            "charSet": "UTF-8",
            "paperWidth": 100.0,
            "paperHeight": 100.0,
            "modelList": [{
                "classify": "varText",
                "left": 10,
                "top": 10,
                "width": 80,
                "height": 20,
                "codeText": "$P{code}",
                "fontFamily": "SansSerif",
                "fontSize": 6.0,
                "fontColor": "#000000",
                "fontAlign": "left"
            }],
            "modelParameterList": []
        }))
        .expect("面板模板 JSON 应可序列化"),
    );
    request.print_datas = Some(vec![row(&[("code", json!("ABC-123"))])]);

    provider
        .print(&mut request, &env.runtime)
        .expect("生成路径数据绑定应成功");
    let sent = env.raw.sent();
    assert_eq!(sent.len(), 1);
    let text = String::from_utf8_lossy(&sent[0].1);
    assert!(text.contains("ABC-123"), "生成指令应绑定打印数据: {text}");
}

#[test]
fn should_report_template_parse_error_for_bad_registered_template() {
    let env = env_with_printers(&["PrinterA"]);
    let provider = InstructionPrintProvider::zpl();
    for (format, template) in [
        ("xml", b"not xml".as_slice()),
        ("json", b"not json".as_slice()),
        ("yaml", b"[]".as_slice()),
    ] {
        let mut request = base_request(PrtToolType::Zpl, "PrinterA");
        request.template_format = Some(format.to_owned());
        request.label_temp_data = Some(template.to_vec());
        let error = provider
            .print(&mut request, &env.runtime)
            .expect_err("坏模板应失败");
        assert_eq!(error, PrintError::System("模板解析失败".to_owned()));
        assert!(env.raw.sent().is_empty(), "解码失败不应发送");
    }
}

#[test]
fn should_fail_generation_when_temp_path_is_used_without_temp_data_byte() {
    let dir = TempDir::new("generation-temp-path");
    let file = dir.path().join("tpl.json");
    fs::write(&file, panel_template()).expect("写入模板文件应成功");
    let env = env_with_printers(&["PrinterA"]);
    let provider = InstructionPrintProvider::zpl();
    let mut request = base_request(PrtToolType::Zpl, "PrinterA");
    request.label_temp_data = None;
    request.template_format = Some("json".to_owned());
    request.temp_path = Some(file.display().to_string());

    // 源 resolveTemplate 在 tempPath 存在时不写 tempDataByte，生成路径按空字节解码失败。
    let error = provider
        .print(&mut request, &env.runtime)
        .expect_err("生成路径应因空 tempDataByte 失败");
    assert_eq!(error, PrintError::System("模板解析失败".to_owned()));
    assert!(env.raw.sent().is_empty());
}

#[test]
fn should_decode_before_resolving_target_service_on_generation_path() {
    // 映射缓存 A（t=0），服务列表在 t=30s 刷新为不含 A 的列表；坏模板应在解析打印机前失败。
    let catalog = MutableCatalog::new(&["PrinterA"]);
    let clock = Clock::new(0);
    let env = build_env(catalog.clone(), clock.clone(), RecordingRaw::ok());
    env.runtime.names.get_print_name_map().expect("映射应缓存");
    clock.set(30_000);
    catalog.set(&["OtherPrinter"]);
    assert_eq!(
        env.runtime.names.lookup_print_services(),
        vec!["OtherPrinter".to_owned()]
    );

    let provider = InstructionPrintProvider::zpl();
    let mut request = base_request(PrtToolType::Zpl, "PrinterA");
    request.template_format = Some("json".to_owned());
    request.label_temp_data = Some(b"not json".to_vec());
    let error = provider
        .print(&mut request, &env.runtime)
        .expect_err("坏模板应失败");
    assert_eq!(error, PrintError::System("模板解析失败".to_owned()));
}

#[test]
fn should_read_template_from_temp_path_file_and_drop_line_breaks() {
    let dir = TempDir::new("placeholder-temp-path");
    let file = dir.path().join("tpl.txt");
    fs::write(&file, "FILE_#name#\r\nSECOND").expect("写入模板文件应成功");
    let env = env_with_printers(&["PrinterA"]);
    let provider = InstructionPrintProvider::zpl();
    let mut request = base_request(PrtToolType::Zpl, "PrinterA");
    request.label_temp_data = None;
    request.temp_path = Some(file.display().to_string());

    provider
        .print(&mut request, &env.runtime)
        .expect("文件模板应打印成功");
    let sent = env.raw.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(String::from_utf8_lossy(&sent[0].1), "FILE_TomSECOND");
}

#[test]
fn should_prefer_temp_data_byte_over_temp_path_file() {
    let dir = TempDir::new("temp-data-precedence");
    let file = dir.path().join("tpl.txt");
    fs::write(&file, "FILE_#name#").expect("写入模板文件应成功");
    let env = env_with_printers(&["PrinterA"]);
    let provider = InstructionPrintProvider::zpl();
    let mut request = base_request(PrtToolType::Zpl, "PrinterA");
    request.label_temp_data = None;
    request.temp_data_byte = Some(b"BYTE_#name#".to_vec());
    request.temp_path = Some(file.display().to_string());

    provider
        .print(&mut request, &env.runtime)
        .expect("tempDataByte 优先应成功");
    let sent = env.raw.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(String::from_utf8_lossy(&sent[0].1), "BYTE_Tom");
}

#[test]
fn should_send_nothing_for_empty_template_file() {
    let dir = TempDir::new("empty-template-file");
    let file = dir.path().join("tpl.txt");
    fs::write(&file, "").expect("写入空模板应成功");
    let env = env_with_printers(&["PrinterA"]);
    let provider = InstructionPrintProvider::zpl();
    let mut request = base_request(PrtToolType::Zpl, "PrinterA");
    request.label_temp_data = None;
    request.temp_path = Some(file.display().to_string());

    assert_eq!(
        provider
            .print(&mut request, &env.runtime)
            .expect("空模板应成功"),
        "打印成功"
    );
    assert!(env.raw.sent().is_empty(), "空模板不应发送");
}

#[test]
fn should_route_blank_or_unregistered_template_format_to_placeholder() {
    for format in [
        None,
        Some("".to_owned()),
        Some("   ".to_owned()),
        Some("XML".to_owned()),
        Some("rdlx".to_owned()),
    ] {
        let env = env_with_printers(&["PrinterA"]);
        let provider = InstructionPrintProvider::zpl();
        let mut request = base_request(PrtToolType::Zpl, "PrinterA");
        request.template_format = format.clone();
        provider
            .print(&mut request, &env.runtime)
            .unwrap_or_else(|error| panic!("format={format:?} 应走占位符路径: {error}"));
        let sent = env.raw.sent();
        assert_eq!(sent.len(), 1, "format={format:?} 应发送一帧");
        assert_eq!(String::from_utf8_lossy(&sent[0].1), "Tom");
    }
}

#[test]
fn should_validate_required_params_like_source() {
    let env = env_with_printers(&["PrinterA"]);
    let provider = InstructionPrintProvider::zpl();

    let mut missing_tool = base_request(PrtToolType::Zpl, "PrinterA");
    missing_tool.prt_tool_type = None;
    assert_eq!(
        provider
            .print(&mut missing_tool, &env.runtime)
            .expect_err("缺 prtToolType 应失败"),
        PrintError::business(4001, "参数 prtToolType 不能为空")
    );

    for print_service_name in [None, Some(String::new())] {
        let mut request = base_request(PrtToolType::Zpl, "PrinterA");
        request.print_service_name = print_service_name;
        assert_eq!(
            provider
                .print(&mut request, &env.runtime)
                .expect_err("缺 printServiceName 应失败"),
            PrintError::business(4001, "参数 printServiceName 不能为空")
        );
    }

    for print_datas in [None, Some(Vec::new())] {
        let mut request = base_request(PrtToolType::Zpl, "PrinterA");
        request.print_datas = print_datas;
        assert_eq!(
            provider
                .print(&mut request, &env.runtime)
                .expect_err("缺 printDatas 应失败"),
            PrintError::business(4001, "参数 printDatas 不能为空")
        );
    }

    for (label_temp_data, temp_path) in [
        (None, None),
        (Some(Vec::new()), None),
        (None, Some("no-such-template-file.txt".to_owned())),
    ] {
        let mut request = base_request(PrtToolType::Zpl, "PrinterA");
        request.label_temp_data = label_temp_data;
        request.temp_path = temp_path;
        assert_eq!(
            provider
                .print(&mut request, &env.runtime)
                .expect_err("缺 labelTempData 应失败"),
            PrintError::business(4001, "参数 labelTempData 不能为空")
        );
    }
}

#[test]
fn should_check_template_before_printer_resolution() {
    let env = env_with_printers(&[]);
    let provider = InstructionPrintProvider::zpl();
    let mut request = PrintRequest {
        prt_tool_type: Some(PrtToolType::Zpl.code()),
        print_service_name: Some("Missing".to_owned()),
        print_datas: Some(vec![row(&[])]),
        ..PrintRequest::default()
    };

    // 源顺序：resolveTemplate（含 labelTempData 校验）先于 requirePrintName。
    assert_eq!(
        provider
            .print(&mut request, &env.runtime)
            .expect_err("缺模板应优先失败"),
        PrintError::business(4001, "参数 labelTempData 不能为空")
    );
}

#[test]
fn should_require_printer_name_before_dispatching() {
    let env = env_with_printers(&["PrinterA"]);
    let provider = InstructionPrintProvider::zpl();
    let mut request = base_request(PrtToolType::Zpl, "Missing");
    request.template_format = Some("json".to_owned());
    request.label_temp_data = Some(b"not json".to_vec());

    // requirePrintName 在分流前执行：打印机未找到优先于模板解析失败。
    assert_eq!(
        provider
            .print(&mut request, &env.runtime)
            .expect_err("打印机缺失应失败"),
        PrintError::business(5000, "打印服务[Missing]未找到")
    );
    assert!(env.raw.sent().is_empty());

    let empty_env = env_with_printers(&[]);
    let mut request = base_request(PrtToolType::Zpl, "Missing");
    assert_eq!(
        provider
            .print(&mut request, &empty_env.runtime)
            .expect_err("无打印机应失败"),
        PrintError::business(5000, "打印服务[Missing]未找到")
    );
}

#[test]
fn should_resolve_target_service_by_case_insensitive_contains() {
    let catalog = MutableCatalog::new(&["PrinterA"]);
    let clock = Clock::new(0);
    let env = build_env(catalog.clone(), clock.clone(), RecordingRaw::ok());
    env.runtime.names.get_print_name_map().expect("映射应缓存");
    clock.set(30_000);
    catalog.set(&["MyPrinterA-01"]);
    assert_eq!(
        env.runtime.names.lookup_print_services(),
        vec!["MyPrinterA-01".to_owned()]
    );

    let provider = InstructionPrintProvider::zpl();
    let mut request = base_request(PrtToolType::Zpl, "PrinterA");
    provider
        .print(&mut request, &env.runtime)
        .expect("包含匹配应成功");
    let sent = env.raw.sent();
    assert_eq!(sent.len(), 1);
    // 发送目标为命中的系统服务名，而非映射值。
    assert_eq!(sent[0].0, "MyPrinterA-01");
    assert_eq!(request.print_service_name.as_deref(), Some("PrinterA"));
}

#[test]
fn should_report_tool_specific_printer_missing_business_error() {
    let catalog = MutableCatalog::new(&["PrinterA"]);
    let clock = Clock::new(0);
    let env = build_env(catalog.clone(), clock.clone(), RecordingRaw::ok());
    env.runtime.names.get_print_name_map().expect("映射应缓存");
    clock.set(30_000);
    catalog.set(&["OtherPrinter"]);
    assert_eq!(
        env.runtime.names.lookup_print_services(),
        vec!["OtherPrinter".to_owned()]
    );

    for (provider, expected) in [
        (InstructionPrintProvider::zpl(), "未找到ZPL打印机"),
        (InstructionPrintProvider::tspl(), "未找到TSPL打印机"),
        (InstructionPrintProvider::epl(), "未找到EPL打印机"),
        (InstructionPrintProvider::esc_pos(), "未找到ESC/POS打印机"),
    ] {
        let mut request = base_request(provider.tool_type(), "PrinterA");
        let error = provider
            .print(&mut request, &env.runtime)
            .expect_err("服务列表无匹配应失败");
        assert_eq!(error, PrintError::business(5000, expected));
        assert!(
            !error.message().contains("打印服务异常:"),
            "业务错误不得包装为发送异常"
        );
    }
    assert!(env.raw.sent().is_empty());
}

#[test]
fn should_wrap_send_failures_with_single_prefix() {
    let env = env_with_printers(&["PrinterA"]);
    env.raw.fail_with("端口被占用");
    let provider = InstructionPrintProvider::zpl();

    let mut placeholder = base_request(PrtToolType::Zpl, "PrinterA");
    let error = provider
        .print(&mut placeholder, &env.runtime)
        .expect_err("占位符发送失败应报错");
    assert_eq!(
        error,
        PrintError::System("打印服务异常:端口被占用".to_owned())
    );
    assert_eq!(error.message().matches("打印服务异常:").count(), 1);

    let mut generated = base_request(PrtToolType::Zpl, "PrinterA");
    generated.template_format = Some("json".to_owned());
    generated.label_temp_data = Some(panel_template());
    let error = provider
        .print(&mut generated, &env.runtime)
        .expect_err("生成路径发送失败应报错");
    assert_eq!(
        error,
        PrintError::System("打印服务异常:端口被占用".to_owned())
    );
    assert_eq!(error.message().matches("打印服务异常:").count(), 1);
}
