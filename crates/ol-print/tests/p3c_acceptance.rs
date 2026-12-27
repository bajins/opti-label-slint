//! P3c 打印引擎端到端验收。
//!
//! 以内存假后端组装 `PrintDispatcher`（OPTI_LABEL + ZPL Provider）与 `PrintQueueService`，
//! 验证打印模板页与识别中心的实际请求形状可走通完整打印链：
//! - OPTI_LABEL：含文本/条码/表格的 `PrintPanel` JSON 经同步队列执行，`printByTemplate`
//!   在 `user_dir/pdf/yyyy-MM-dd/` 写出批次 PDF，假位图后端收到页数与份数；PDF 由
//!   printpdf/lopdf 回读校验页数与页面尺寸；
//! - 失败路径：模板解析失败与位图打印失败均以业务错误透传（PDF 先写盘再打印）；
//! - ZPL：打印模板页的 `tempPath` 文件走占位符帧，显式 `template_format=json` 走指令
//!   生成帧，发送失败按 `打印服务异常:{cause}` 单层前缀透传。
//!
//! 全部外部依赖（打印机目录、位图/文档/原始指令/HTML 后端）使用假实现，不触达真实
//! 打印机；REST/WS 契约与应用装配分别由 `ol-server` 与 `ol-app` 测试覆盖，本文件不重复。

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use chrono::Local;
use ol_core::error::AppError;
use ol_core::model::{PrinterTpl, PrtToolType};
use ol_core::print::data::PrintData;
use ol_core::print::dispatch::RawPrinterBackend;
use ol_print::engine::{
    BitmapPrinterBackend, ContentValue, DocPrinterBackend, HtmlRenderer, InstructionPrintProvider,
    NoopComBackend, OptiLabelPrintProvider, PrintCallbackExecutor, PrintDispatcher, PrintError,
    PrintPage, PrintProvider, PrintQueueService, PrintRequest, PrintRuntime, PrintSettings,
    PrintTaskManager, PrinterCatalog, PrinterNameCache, RenderBackends, UnavailableHtmlRenderer,
};
use ol_print::fonts::{FontConfig, FontRegistry};
use ol_print::pdf::summarize;
use serde_json::{Value, json};

/// 毫米转点系数（与打印布局一致，用于页面尺寸断言）。
const POINTS_PER_MM: f32 = 2.834_645_7;

/// 测试临时目录序号，保证并行用例互不干扰。
static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

/// 测试独占临时目录（`%TEMP%/ol-p3c-acceptance-<pid>-<seq>-<label>`），析构时重试清理。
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
            "ol-p3c-acceptance-{}-{sequence}-{label}",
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
    /// 重试删除临时目录（Windows 句柄延迟释放）。
    fn drop(&mut self) {
        for _ in 0..20 {
            if fs::remove_dir_all(&self.path).is_ok() || !self.path.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

/// 固定名称列表的假打印机目录。
struct StaticCatalog {
    /// 系统打印机名称。
    names: Vec<String>,
}

impl StaticCatalog {
    /// 创建名称固定的目录。
    ///
    /// 形参 `names`：系统打印机名称。
    fn new(names: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            names: names.iter().map(|name| (*name).to_owned()).collect(),
        })
    }
}

impl PrinterCatalog for StaticCatalog {
    /// 返回构造时的名称列表。
    fn list_printer_names(&self) -> Vec<String> {
        self.names.clone()
    }
}

/// 一次位图打印记录。
#[derive(Debug, Clone)]
struct BitmapRecord {
    /// 目标打印机名。
    printer: String,
    /// 打印份数。
    copies: u32,
    /// 每页像素尺寸。
    pages: Vec<(u32, u32)>,
}

/// 记录位图打印调用并可按需失败的假后端。
struct RecordingBitmap {
    /// 已记录的调用。
    records: Mutex<Vec<BitmapRecord>>,
    /// `printer_dpi` 返回值。
    dpi: Option<u32>,
    /// 注入的打印失败错误；`None` 表示恒成功。
    failure: Option<PrintError>,
}

impl RecordingBitmap {
    /// 创建记录后端。
    ///
    /// 形参 `dpi`：`printer_dpi` 返回值；
    /// 形参 `failure`：`print_pages` 返回的错误，`None` 表示恒成功。
    fn new(dpi: Option<u32>, failure: Option<PrintError>) -> Self {
        Self {
            records: Mutex::new(Vec::new()),
            dpi,
            failure,
        }
    }

    /// 取出全部打印记录。
    fn records(&self) -> Vec<BitmapRecord> {
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl BitmapPrinterBackend for RecordingBitmap {
    /// 记录打印参数后按配置返回成功或失败。
    fn print_pages(
        &self,
        printer: &str,
        pages: &[PrintPage],
        copies: u32,
    ) -> Result<(), PrintError> {
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(BitmapRecord {
                printer: printer.to_owned(),
                copies,
                pages: pages
                    .iter()
                    .map(|page| (page.width_px, page.height_px))
                    .collect(),
            });
        match &self.failure {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        }
    }

    /// 返回构造时指定的打印机 DPI。
    fn printer_dpi(&self, _printer: &str) -> Option<u32> {
        self.dpi
    }
}

/// 记录原始指令帧并可按需失败的假后端。
struct RecordingRaw {
    /// 已发送的（打印机名，字节）序列。
    sent: Mutex<Vec<(String, Vec<u8>)>>,
    /// 非空时每次发送返回该内部错误消息（先记录后失败）。
    failure: Option<String>,
}

impl RecordingRaw {
    /// 创建记录后端。
    ///
    /// 形参 `failure`：发送失败消息，`None` 表示恒成功。
    fn new(failure: Option<String>) -> Arc<Self> {
        Arc::new(Self {
            sent: Mutex::new(Vec::new()),
            failure,
        })
    }

    /// 取出已记录发送序列。
    fn sent(&self) -> Vec<(String, Vec<u8>)> {
        self.sent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl RawPrinterBackend for RecordingRaw {
    /// 记录发送参数；配置了失败消息时返回内部错误。
    fn send_raw(&self, printer_name: &str, data: &[u8]) -> Result<(), AppError> {
        self.sent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((printer_name.to_owned(), data.to_vec()));
        match &self.failure {
            Some(message) => Err(AppError::internal(message.clone())),
            None => Ok(()),
        }
    }
}

/// 不投递文档的占位文档后端。
struct NoopDoc;

impl DocPrinterBackend for NoopDoc {
    /// 恒返回成功。
    fn send_document(
        &self,
        _printer: &str,
        _datatype: &str,
        _bytes: &[u8],
    ) -> Result<(), PrintError> {
        Ok(())
    }
}

/// 测试运行环境：运行期资源集合与可观测假后端。
struct TestEnv {
    /// 传给 Provider/Dispatcher 的运行期资源集合。
    runtime: PrintRuntime,
    /// 位图打印记录后端。
    bitmap: Arc<RecordingBitmap>,
    /// 原始指令发送记录后端。
    raw: Arc<RecordingRaw>,
}

/// 构造测试运行环境。
///
/// 形参 `settings`：打印设置（含临时输出目录与 DPI）；
/// 形参 `printers`：打印机目录（名称缓存与队列精确匹配共用）；
/// 形参 `bitmap_failure`：位图后端注入的打印失败错误，`None` 表示恒成功；
/// 形参 `raw_failure`：原始指令发送失败消息，`None` 表示恒成功。
fn build_env(
    settings: PrintSettings,
    printers: &[&str],
    bitmap_failure: Option<PrintError>,
    raw_failure: Option<String>,
) -> TestEnv {
    let catalog = StaticCatalog::new(printers);
    let names = Arc::new(PrinterNameCache::new(catalog.clone()));
    let fonts = Arc::new(FontRegistry::discover(&FontConfig {
        fonts_dir: env::temp_dir()
            .join(format!("ol-p3c-acceptance-fonts-{}-missing", process::id())),
        fonts_default: String::new(),
        fonts_optional: String::new(),
        use_ttf: true,
        system_font_dirs: Vec::new(),
    }));
    let doc: Arc<dyn DocPrinterBackend> = Arc::new(NoopDoc);
    let bitmap = Arc::new(RecordingBitmap::new(Some(72), bitmap_failure));
    let raw = RecordingRaw::new(raw_failure);
    let html: Arc<dyn HtmlRenderer> = Arc::new(UnavailableHtmlRenderer);
    let backends = RenderBackends::new(
        raw.clone(),
        Arc::clone(&doc),
        bitmap.clone(),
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
    let runtime = PrintRuntime {
        names,
        raw: raw.clone(),
        doc,
        bitmap: bitmap.clone(),
        queue,
        settings,
        fonts,
        tasks,
        callback,
        html,
        pdfium_dir: None,
        com: Arc::new(NoopComBackend),
    };
    TestEnv {
        runtime,
        bitmap,
        raw,
    }
}

/// 构造以临时目录为输出根、72 DPI 的打印设置。
///
/// 形参 `user_dir`：PDF 输出根目录。
fn settings(user_dir: &Path) -> PrintSettings {
    PrintSettings {
        print_dpi: 72,
        user_dir: user_dir.to_path_buf(),
        ..PrintSettings::default()
    }
}

/// 构造 OPTI_LABEL 与 ZPL 两个提供者的调度器。
fn dispatcher() -> PrintDispatcher {
    PrintDispatcher::new(vec![
        Arc::new(OptiLabelPrintProvider::new()) as Arc<dyn PrintProvider>,
        Arc::new(InstructionPrintProvider::zpl()) as Arc<dyn PrintProvider>,
    ])
    .expect("构造调度器应成功")
}

/// 构造打印模板实体（打印模板页的测试打印入口形状）。
///
/// 形参 `engine`：打印引擎类型；
/// 形参 `content`：OPTI_LABEL 的 PrintPanel JSON 或其他引擎的模板文件路径。
fn printer_tpl(engine: PrtToolType, content: &str) -> PrinterTpl {
    PrinterTpl {
        id: 1,
        name: "验收模板".to_owned(),
        engine_type: Some(engine),
        paper_width: Some(60),
        paper_height: Some(40),
        template_content: Some(content.to_owned()),
        remark: None,
        created_by: "system".to_owned(),
        created_at: "2026-12-26 00:00:00".to_owned(),
        updated_by: "system".to_owned(),
        updated_at: "2026-12-26 00:00:00".to_owned(),
    }
}

/// 按打印模板构造测试打印请求（与打印模板页的测试打印入口一致）。
///
/// OPTI_LABEL 的模板内容写入 `json_data`，其他引擎的文件路径写入 `temp_path`；
/// 同步模式经队列执行并等待结果。
///
/// 形参 `template`：打印模板（引擎类型与模板内容）；
/// 形参 `printer`：目标打印机名称；
/// 形参 `datas`：打印数据行。
fn request_from_printer_tpl(
    template: &PrinterTpl,
    printer: &str,
    datas: Vec<PrintData>,
) -> PrintRequest {
    let mut request = PrintRequest {
        prt_tool_type: template.engine_type.map(PrtToolType::code),
        print_service_name: Some(printer.to_owned()),
        print_datas: Some(datas),
        print_mode: Some("sync".to_owned()),
        ..PrintRequest::default()
    };
    match template.engine_type {
        Some(PrtToolType::OptiLabel) => {
            request.json_data = Some(ContentValue::Text(
                template.template_content.clone().unwrap_or_default(),
            ));
        }
        _ => {
            request.temp_path = template.template_content.clone();
        }
    }
    request
}

/// 构造含文本/条码/表格的 PrintPanel JSON（60×40mm 纸、单列双行、2 份）。
///
/// 表格含一个 `inTable` 文本组件，按 `$T{col1}` 绑定 `printTableDatas` 的行数据；
/// 条码为 CODE_128，验证位图绘制项进入 PDF。
fn label_panel_json() -> String {
    serde_json::to_string(&json!({
        "charSet": "UTF-8",
        "paperWidth": 30.0,
        "paperHeight": 40.0,
        "paperScale": 1,
        "printAttribute": {
            "printCopyNum": 2,
            "printPaperWidth": 60.0,
            "printPaperHeight": 40.0,
            "printPaperColNum": 1,
            "printPaperRowNum": 2,
            "printOrientation": "p"
        },
        "modelList": [
            {
                "classify": "text",
                "title": "标题",
                "left": 2,
                "top": 2,
                "width": 26,
                "height": 6,
                "codeText": "<div>Hello</div>",
                "fontFamily": "SansSerif",
                "fontSize": 8.0,
                "fontColor": "#000000",
                "fontAlign": "left"
            },
            {
                "classify": "barcode",
                "title": "条码",
                "left": 2,
                "top": 10,
                "width": 26,
                "height": 10,
                "codeText": "123456",
                "codeFormat": "CODE_128",
                "codeWidth": 26,
                "codeHeight": 10,
                "codeTextSize": 0
            },
            {
                "classify": "table",
                "title": "明细",
                "left": 2,
                "top": 22,
                "width": 26,
                "height": 16,
                "preValue": "5",
                "border": true,
                "borderWidth": 1,
                "borderColor": "#000000",
                "borderLineSolid": true
            },
            {
                "classify": "text",
                "inTable": true,
                "left": 2,
                "top": 27,
                "width": 26,
                "height": 5,
                "codeText": "$T{col1}",
                "fontFamily": "SansSerif",
                "fontSize": 6.0,
                "fontColor": "#000000",
                "fontAlign": "left"
            }
        ],
        "modelParameterList": []
    }))
    .expect("面板模板 JSON 应可序列化")
}

/// 构造 ZPL 指令生成用的最小面板 JSON（变量文本 `$P{code}`）。
fn instruction_panel_json() -> Vec<u8> {
    serde_json::to_vec(&json!({
        "charSet": "UTF-8",
        "paperWidth": 60.0,
        "paperHeight": 40.0,
        "modelList": [{
            "classify": "varText",
            "left": 5,
            "top": 5,
            "width": 40,
            "height": 20,
            "codeText": "$P{code}",
            "fontFamily": "SansSerif",
            "fontSize": 8.0,
            "fontColor": "#000000",
            "fontAlign": "left"
        }],
        "modelParameterList": []
    }))
    .expect("面板模板 JSON 应可序列化")
}

/// 构造指定条数的打印数据（含两条表格明细）。
///
/// 形参 `count`：数据行数。
fn print_rows(count: usize) -> Vec<PrintData> {
    (0..count)
        .map(|index| {
            let mut row = PrintData::new();
            row.insert("code".to_owned(), Value::from(format!("A{index}")));
            row.insert(
                "printTableDatas".to_owned(),
                json!([
                    {"col1": format!("v{index}-1")},
                    {"col1": format!("v{index}-2")}
                ]),
            );
            row
        })
        .collect()
}

/// 构造单字段打印数据行。
///
/// 形参 `key`：字段名；
/// 形参 `value`：字段值。
fn print_row(key: &str, value: &str) -> PrintData {
    let mut row = PrintData::new();
    row.insert(key.to_owned(), Value::from(value));
    row
}

/// 返回 `user_dir/pdf/yyyy-MM-dd` 下按文件名排序的 PDF 路径。
///
/// 形参 `user_dir`：PDF 输出根目录。
fn batch_pdfs(user_dir: &Path) -> Vec<PathBuf> {
    let date_dir = user_dir
        .join("pdf")
        .join(Local::now().date_naive().format("%Y-%m-%d").to_string());
    let mut files: Vec<PathBuf> = fs::read_dir(&date_dir)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "pdf"))
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    files
}

/// 断言批次 PDF 可被 printpdf/lopdf 回读，并返回页面尺寸（pt）。
///
/// 形参 `path`：PDF 文件路径；
/// 形参 `expected_pages`：期望页数。
fn assert_parsable_pdf(path: &Path, expected_pages: usize) -> (f32, f32) {
    let bytes = fs::read(path).expect("应可读取批次 PDF");
    assert!(
        bytes.starts_with(b"%PDF-"),
        "应为 PDF 文件: {}",
        path.display()
    );
    let summary = summarize(&bytes).expect("批次 PDF 应可被 printpdf/lopdf 解析");
    assert_eq!(summary.pages, expected_pages, "PDF 页数");
    assert!(summary.ops.iter().all(|ops| *ops > 0), "页面应有绘制操作");
    assert!(summary.images >= 1, "条码应作为图片 XObject 写入 PDF");
    summary.page_sizes[0]
}

/// OPTI_LABEL 端到端：面板 JSON → 调度器 → 队列 → 批次 PDF 与假位图后端。
#[test]
fn should_print_optilabel_template_end_to_end_with_parsable_pdf() {
    let dir = TempDir::new("optilabel-e2e");
    let env = build_env(settings(dir.path()), &["Fake", "PrinterA"], None, None);
    let dispatcher = dispatcher();
    let template = printer_tpl(PrtToolType::OptiLabel, &label_panel_json());
    let mut request = request_from_printer_tpl(&template, "Fake", print_rows(2));

    assert_eq!(
        dispatcher.print(&mut request, &env.runtime),
        Ok("打印成功".to_owned())
    );
    assert_eq!(request.print_service_name.as_deref(), Some("Fake"));

    // 2 条数据按 1 列×2 行合并为一批：一页含两个标签槽，2 份。
    let records = env.bitmap.records();
    assert_eq!(records.len(), 1, "2 条数据应合成一批");
    assert_eq!(records[0].printer, "Fake");
    assert_eq!(records[0].copies, 2, "份数取模板 printCopyNum");
    assert_eq!(records[0].pages, vec![(170, 113)], "60×40mm@72dpi 单页");

    let pdfs = batch_pdfs(dir.path());
    assert_eq!(pdfs.len(), 1, "单批次应生成一个 PDF: {pdfs:?}");
    let name = pdfs[0]
        .file_name()
        .and_then(|name| name.to_str())
        .expect("文件名应为 UTF-8");
    assert!(name.ends_with("_0.pdf"), "批次文件应带 _0 后缀: {name}");
    assert!(!name.starts_with("AR"), "模板来源不应带 AR 前缀: {name}");
    let (width, height) = assert_parsable_pdf(&pdfs[0], 1);
    assert!(
        (width - 60.0 * POINTS_PER_MM).abs() < 0.1,
        "页面宽度应为 60mm: {width}"
    );
    assert!(
        (height - 40.0 * POINTS_PER_MM).abs() < 0.1,
        "页面高度应为 40mm: {height}"
    );
}

/// OPTI_LABEL 失败路径：模板解析失败与位图打印失败均以业务错误透传。
#[test]
fn should_report_optilabel_template_parse_and_print_failures() {
    // 模板解析失败（contentToPdf=false 走队列内解码）：消息含任务 ID。
    let dir = TempDir::new("optilabel-parse-fail");
    let env = build_env(settings(dir.path()), &["Fake"], None, None);
    let dispatcher = dispatcher();
    let mut parse_request = PrintRequest {
        prt_tool_type: Some(PrtToolType::OptiLabel.code()),
        print_service_name: Some("Fake".to_owned()),
        json_data: Some(ContentValue::Text("not json".to_owned())),
        print_datas: Some(print_rows(2)),
        content_to_pdf: Some(false),
        template_format: Some("json".to_owned()),
        print_mode: Some("sync".to_owned()),
        ..PrintRequest::default()
    };
    let error = dispatcher
        .print(&mut parse_request, &env.runtime)
        .expect_err("模板解析失败应返回错误");
    let PrintError::Business { code, message } = error else {
        panic!("应为业务错误: {error:?}");
    };
    assert_eq!(code, 5000);
    assert!(
        message.starts_with("打印失败: 模板解析失败, format=json, taskId="),
        "失败消息: {message}"
    );
    assert!(env.bitmap.records().is_empty(), "解析失败不应打印");
    assert!(
        batch_pdfs(dir.path()).is_empty(),
        "解码失败不应生成批次 PDF"
    );

    // 位图后端打印失败：PDF 先写盘再打印，失败按批内数据数计入。
    let dir = TempDir::new("optilabel-print-fail");
    let env = build_env(
        settings(dir.path()),
        &["Fake"],
        Some(PrintError::system("模拟打印失败")),
        None,
    );
    let template = printer_tpl(PrtToolType::OptiLabel, &label_panel_json());
    let mut print_request = request_from_printer_tpl(&template, "Fake", print_rows(2));
    let error = dispatcher
        .print(&mut print_request, &env.runtime)
        .expect_err("打印失败应返回错误");
    let PrintError::Business { code, message } = error else {
        panic!("应为业务错误: {error:?}");
    };
    assert_eq!(code, 5000);
    assert_eq!(message, "2条数据打印失败");
    assert_eq!(env.bitmap.records().len(), 1, "应尝试打印一批");
    let pdfs = batch_pdfs(dir.path());
    assert_eq!(pdfs.len(), 1, "打印失败前 PDF 已写盘: {pdfs:?}");
    assert_parsable_pdf(&pdfs[0], 1);
}

/// ZPL：打印模板页 `tempPath` 占位符帧与显式 `template_format=json` 生成帧。
#[test]
fn should_print_zpl_from_printer_tpl_and_generated_instructions() {
    let dir = TempDir::new("zpl");
    let env = build_env(settings(dir.path()), &["Fake", "PrinterA"], None, None);
    let dispatcher = dispatcher();

    // 打印模板页路径：非 OPTI_LABEL 引擎以 tempPath 传模板文件，占位符逐行替换。
    let template_path = dir.path().join("template.zpl");
    fs::write(&template_path, "ZPL_#name#").expect("写入 ZPL 模板文件应成功");
    let template = printer_tpl(PrtToolType::Zpl, &template_path.display().to_string());
    let mut request =
        request_from_printer_tpl(&template, "PrinterA", vec![print_row("name", "Tom")]);
    assert_eq!(
        dispatcher.print(&mut request, &env.runtime),
        Ok("打印成功".to_owned())
    );
    let sent = env.raw.sent();
    assert_eq!(sent.len(), 1, "占位符模板应发送一帧");
    assert_eq!(sent[0].0, "PrinterA", "逻辑名应解析为系统打印机名");
    assert_eq!(String::from_utf8_lossy(&sent[0].1), "ZPL_Tom");
    assert_eq!(request.print_service_name.as_deref(), Some("PrinterA"));

    // 生成路径：显式 templateFormat=json 解码面板并生成 ZPL 指令。
    let mut generated = PrintRequest {
        prt_tool_type: Some(PrtToolType::Zpl.code()),
        print_service_name: Some("PrinterA".to_owned()),
        label_temp_data: Some(instruction_panel_json()),
        print_datas: Some(vec![print_row("code", "ABC-123")]),
        template_format: Some("json".to_owned()),
        ..PrintRequest::default()
    };
    assert_eq!(
        dispatcher.print(&mut generated, &env.runtime),
        Ok("打印成功".to_owned())
    );
    let sent = env.raw.sent();
    assert_eq!(sent.len(), 2, "生成路径应追加一帧");
    let instructions = String::from_utf8_lossy(&sent[1].1);
    assert!(
        instructions.contains("^XA"),
        "应为 ZPL 指令: {instructions}"
    );
    assert!(
        instructions.contains("ABC-123"),
        "生成指令应绑定打印数据: {instructions}"
    );
}

/// ZPL 发送失败：系统错误按 `打印服务异常:{cause}` 单层前缀透传。
#[test]
fn should_passthrough_zpl_send_failure_with_single_prefix() {
    let dir = TempDir::new("zpl-fail");
    let env = build_env(
        settings(dir.path()),
        &["PrinterA"],
        None,
        Some("端口被占用".to_owned()),
    );
    let dispatcher = dispatcher();
    let mut request = PrintRequest {
        prt_tool_type: Some(PrtToolType::Zpl.code()),
        print_service_name: Some("PrinterA".to_owned()),
        label_temp_data: Some(b"#name#".to_vec()),
        print_datas: Some(vec![print_row("name", "Tom")]),
        ..PrintRequest::default()
    };
    let error = dispatcher
        .print(&mut request, &env.runtime)
        .expect_err("发送失败应返回错误");
    assert_eq!(
        error,
        PrintError::System("打印服务异常:端口被占用".to_owned())
    );
    assert_eq!(
        error.message().matches("打印服务异常:").count(),
        1,
        "外层前缀不得重复包装"
    );
    assert_eq!(env.raw.sent().len(), 1, "失败前应已尝试发送一帧");
}
