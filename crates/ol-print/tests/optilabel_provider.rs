//! OPTI_LABEL 打印 Provider 集成测试。
//!
//! 覆盖内容来源优先级与文件扩展名嗅探、按来源参数校验、模板准备（明文/Base64/
//! labelTempData 回退）、渲染路由参数默认值与 `templateFormat` 推断、三模式（同步成功/
//! 失败/异步/回调）以及错误分层（业务透传、系统错误单层包装）。打印机枚举、文档投递、
//! 位图打印与 HTML 渲染全部使用内存假实现；回调使用本地 TCP 服务，不触达真实打印机。

use std::env;
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use ol_core::crypto::b64_encode;
use ol_core::error::AppError;
use ol_core::model::PrtToolType;
use ol_core::print::data::PrintData;
use ol_core::print::dispatch::RawPrinterBackend;
use ol_print::engine::{
    BitmapPrinterBackend, ContentValue, DocPrinterBackend, HtmlRenderer, NoopComBackend,
    OptiLabelPrintProvider, PrintCallbackExecutor, PrintError, PrintPage, PrintProvider,
    PrintQueueService, PrintRequest, PrintRuntime, PrintSettings, PrintTaskManager,
    PrintTaskResult, PrintTaskStatus, PrinterCatalog, PrinterNameCache, RenderBackends,
};
use ol_print::fonts::{FontConfig, FontRegistry};
use serde_json::{Value, json};

/// 测试临时目录序号，保证并行用例互不干扰。
static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

/// 测试独占临时目录（`%TEMP%/ol-optilabel-provider-<pid>-<seq>-<label>`）。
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
            "ol-optilabel-provider-{}-{sequence}-{label}",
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

/// 固定名称列表的假打印机目录。
struct StaticCatalog {
    /// 系统打印机名称。
    names: Vec<String>,
}

impl StaticCatalog {
    /// 创建带名称列表的目录。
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

/// 一次文档投递记录。
#[derive(Debug, Clone)]
struct DocRecord {
    /// 目标打印机名。
    printer: String,
    /// 投递数据类型。
    datatype: String,
    /// 投递字节。
    bytes: Vec<u8>,
}

/// 记录文档投递并可注入失败的假后端。
struct RecordingDoc {
    /// 已记录的投递。
    records: Mutex<Vec<DocRecord>>,
    /// 注入的失败错误；`None` 表示恒成功。
    failure: Option<PrintError>,
}

impl RecordingDoc {
    /// 创建记录后端。
    ///
    /// 形参 `failure`：投递时返回的错误，`None` 表示恒成功。
    fn new(failure: Option<PrintError>) -> Self {
        Self {
            records: Mutex::new(Vec::new()),
            failure,
        }
    }

    /// 取出全部投递记录。
    fn records(&self) -> Vec<DocRecord> {
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl DocPrinterBackend for RecordingDoc {
    /// 记录投递参数；配置了失败错误时返回该错误。
    fn send_document(&self, printer: &str, datatype: &str, bytes: &[u8]) -> Result<(), PrintError> {
        if let Some(error) = &self.failure {
            return Err(error.clone());
        }
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(DocRecord {
                printer: printer.to_owned(),
                datatype: datatype.to_owned(),
                bytes: bytes.to_vec(),
            });
        Ok(())
    }
}

/// 一次位图打印记录。
#[derive(Debug, Clone)]
struct BitmapRecord {
    /// 页数。
    page_count: usize,
    /// 打印份数。
    copies: u32,
}

/// 记录位图打印调用的假后端。
struct RecordingBitmap {
    /// 已记录的调用。
    records: Mutex<Vec<BitmapRecord>>,
}

impl RecordingBitmap {
    /// 创建记录后端。
    fn new() -> Self {
        Self {
            records: Mutex::new(Vec::new()),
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
    /// 记录打印参数并返回成功。
    fn print_pages(
        &self,
        _printer: &str,
        pages: &[PrintPage],
        copies: u32,
    ) -> Result<(), PrintError> {
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(BitmapRecord {
                page_count: pages.len(),
                copies,
            });
        Ok(())
    }

    /// 返回固定 72 DPI。
    fn printer_dpi(&self, _printer: &str) -> Option<u32> {
        Some(72)
    }
}

/// 返回固定 PDF 字节的假 HTML 渲染器。
struct FakeHtml;

impl HtmlRenderer for FakeHtml {
    /// 返回最小 PDF 字节。
    fn render_pdf(&self, _html: &[u8]) -> Result<Vec<u8>, PrintError> {
        Ok(b"%PDF-1.4".to_vec())
    }

    /// 返回与请求尺寸一致的白底页面。
    fn rasterize_html(
        &self,
        _html: &[u8],
        width: u32,
        height: u32,
    ) -> Result<PrintPage, PrintError> {
        PrintPage::white(width, height)
    }
}

/// 不发送数据的占位原始指令后端。
struct NoopRaw;

impl RawPrinterBackend for NoopRaw {
    /// 直接返回成功。
    fn send_raw(&self, _printer_name: &str, _data: &[u8]) -> Result<(), AppError> {
        Ok(())
    }
}

/// 测试运行环境：运行期资源集合与可观测假后端。
struct TestEnv {
    /// 传给 Provider 的运行期资源集合。
    runtime: PrintRuntime,
    /// 文档投递记录后端。
    doc: Arc<RecordingDoc>,
    /// 位图打印记录后端。
    bitmap: Arc<RecordingBitmap>,
}

/// 构造测试运行环境。
///
/// 形参 `settings`：打印设置（含临时输出目录与 DPI）；
/// 形参 `names_printers`：名称缓存可见的打印机；
/// 形参 `queue_printers`：队列精确匹配可见的打印机；
/// 形参 `doc_failure`：文档后端注入的失败错误，`None` 表示恒成功。
fn build_env(
    settings: PrintSettings,
    names_printers: &[&str],
    queue_printers: &[&str],
    doc_failure: Option<PrintError>,
) -> TestEnv {
    let names = Arc::new(PrinterNameCache::new(StaticCatalog::new(names_printers)));
    let fonts = Arc::new(FontRegistry::discover(&FontConfig {
        fonts_dir: env::temp_dir().join(format!(
            "ol-optilabel-provider-fonts-{}-missing",
            process::id()
        )),
        fonts_default: String::new(),
        fonts_optional: String::new(),
        use_ttf: true,
        system_font_dirs: Vec::new(),
    }));
    let doc = Arc::new(RecordingDoc::new(doc_failure));
    let bitmap = Arc::new(RecordingBitmap::new());
    let html: Arc<dyn HtmlRenderer> = Arc::new(FakeHtml);
    let raw: Arc<dyn RawPrinterBackend> = Arc::new(NoopRaw);
    let backends = RenderBackends::new(
        Arc::clone(&raw),
        doc.clone(),
        bitmap.clone(),
        html.clone(),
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
        StaticCatalog::new(queue_printers),
    ));
    let runtime = PrintRuntime {
        names,
        raw,
        doc: doc.clone(),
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
        doc,
        bitmap,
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

/// 构造通过路由校验的 OPTI_LABEL 基础请求。
///
/// 形参 `printer`：逻辑打印机名。
fn base_request(printer: &str) -> PrintRequest {
    PrintRequest {
        prt_tool_type: Some(PrtToolType::OptiLabel.code()),
        print_service_name: Some(printer.to_owned()),
        ..PrintRequest::default()
    }
}

/// 构造单行打印数据。
///
/// 形参 `value`：`name` 字段值。
fn print_row(value: &str) -> PrintData {
    let mut row = PrintData::new();
    row.insert("name".to_owned(), Value::String(value.to_owned()));
    row
}

/// 构造分页参数为 `col×row`、份数 `copies`、纸寸 `width×height`（mm）的 JSON 模板。
///
/// 形参 `col`：每页列数；
/// 形参 `row`：每页行数；
/// 形参 `copies`：打印份数；
/// 形参 `width`：纸张宽度（mm）；
/// 形参 `height`：纸张高度（mm）。
fn json_template(col: i32, row: i32, copies: i32, width: f32, height: f32) -> Vec<u8> {
    format!(
        r#"{{"paperWidth":{width},"paperHeight":{height},"paperScale":1,"printAttribute":{{"printCopyNum":{copies},"printPaperWidth":{width},"printPaperHeight":{height},"printPaperColNum":{col},"printPaperRowNum":{row},"printOrientation":"p"}}}}"#
    )
    .into_bytes()
}

/// 断言字符串为 32 位小写十六进制任务 ID。
///
/// 形参 `task_id`：待检查的任务 ID。
fn assert_task_id(task_id: &str) {
    assert_eq!(task_id.len(), 32, "任务 ID 长度应为 32: {task_id}");
    assert!(
        task_id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
        "任务 ID 应为小写十六进制: {task_id}"
    );
}

/// 轮询任务直至终态（SUCCESS/FAIL）并返回结果快照。
///
/// 形参 `tasks`：任务管理器；
/// 形参 `task_id`：任务 ID。
fn wait_task_result(tasks: &PrintTaskManager, task_id: &str) -> PrintTaskResult {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(result) = tasks.query(task_id)
            && matches!(
                result.status,
                PrintTaskStatus::Success | PrintTaskStatus::Fail
            )
        {
            return result;
        }
        assert!(Instant::now() < deadline, "等待任务 {task_id} 完成超时");
        thread::sleep(Duration::from_millis(10));
    }
}

/// 本地假回调服务：接受连接、记录请求体并返回 200 空响应。
struct CallbackServer {
    /// 回调地址。
    url: String,
    /// 已收到的请求体。
    bodies: Receiver<String>,
    /// 停止信号。
    stop: mpsc::Sender<()>,
    /// accept 线程句柄。
    handle: Option<thread::JoinHandle<()>>,
}

impl CallbackServer {
    /// 启动本地回调服务并返回实例。
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("回调端口应可绑定");
        listener
            .set_nonblocking(true)
            .expect("回调端口应可设为非阻塞");
        let addr = listener.local_addr().expect("应能获取回调监听地址");
        let (bodies_tx, bodies) = mpsc::channel::<String>();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let handle = thread::spawn(move || {
            loop {
                if stop_rx.try_recv().is_ok() {
                    break;
                }
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        // Windows 上 accept 的套接字继承非阻塞标志，这里显式改回阻塞读。
                        stream
                            .set_nonblocking(false)
                            .expect("连接套接字应可设为阻塞");
                        if let Some(body) = read_http_body(&mut stream) {
                            let _ = bodies_tx.send(body);
                        }
                        write_http_ok(&mut stream);
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            url: format!("http://{addr}/callback"),
            bodies,
            stop: stop_tx,
            handle: Some(handle),
        }
    }

    /// 返回回调地址。
    fn url(&self) -> &str {
        &self.url
    }

    /// 在超时内等待下一条回调请求体。
    fn next_body(&self) -> String {
        self.bodies
            .recv_timeout(Duration::from_secs(15))
            .expect("应在超时前收到回调请求")
    }
}

impl Drop for CallbackServer {
    /// 发送停止信号并等待 accept 线程退出。
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// 从连接读取一个完整 HTTP/1.x 请求的正文（按 Content-Length）。
///
/// 形参 `stream`：已建立的连接。
fn read_http_body(stream: &mut TcpStream) -> Option<String> {
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let mut raw = Vec::new();
    let mut buffer = [0_u8; 1024];
    let header_end = loop {
        if let Some(position) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
        let read = stream.read(&mut buffer).ok()?;
        if read == 0 {
            return None;
        }
        raw.extend_from_slice(&buffer[..read]);
        if raw.len() > 64 * 1024 {
            return None;
        }
    };
    let header_text = String::from_utf8_lossy(&raw[..header_end]).into_owned();
    let content_length = header_text
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = raw[header_end..].to_vec();
    while body.len() < content_length {
        let read = stream.read(&mut buffer).ok()?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&buffer[..read]);
    }
    String::from_utf8(body).ok()
}

/// 写入 200 空响应。
///
/// 形参 `stream`：已建立的连接。
fn write_http_ok(stream: &mut TcpStream) {
    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
}

#[test]
fn should_print_pdf_raw_sync_and_record_task_events() {
    let dir = TempDir::new("pdf-sync");
    let env = build_env(
        settings(dir.path()),
        &["Printer-Label"],
        &["Printer-Label"],
        None,
    );
    let provider = OptiLabelPrintProvider::new();
    let mut events = env.runtime.tasks.subscribe();
    let mut request = PrintRequest {
        pdf_data: Some(b"%PDF-1.4".to_vec()),
        print_render_mode: Some("raw".to_owned()),
        ..base_request("Printer-Label")
    };

    assert_eq!(
        provider.print(&mut request, &env.runtime),
        Ok("打印成功".to_owned())
    );
    // 物理打印机名回写到请求。
    assert_eq!(request.print_service_name.as_deref(), Some("Printer-Label"));
    let records = env.doc.records();
    assert_eq!(records.len(), 1, "应投递一次文档");
    assert_eq!(records[0].printer, "Printer-Label");
    assert_eq!(records[0].datatype, "RAW");
    assert_eq!(records[0].bytes, b"%PDF-1.4");

    // 任务事件应以 SUCCESS 结束并携带成功消息。
    let mut finished = None;
    while let Ok(event) = events.try_recv() {
        if event.status == PrintTaskStatus::Success {
            finished = Some(event);
        }
    }
    let finished = finished.expect("应收到 SUCCESS 任务事件");
    assert_eq!(finished.result_msg.as_deref(), Some("打印成功"));
}

#[test]
fn should_return_business_error_when_sync_task_fails() {
    let dir = TempDir::new("pdf-fail");
    let env = build_env(
        settings(dir.path()),
        &["Printer-Label"],
        &["Printer-Label"],
        Some(PrintError::system("模拟失败")),
    );
    let provider = OptiLabelPrintProvider::new();
    let mut request = PrintRequest {
        pdf_data: Some(b"%PDF-1.4".to_vec()),
        print_render_mode: Some("raw".to_owned()),
        ..base_request("Printer-Label")
    };

    assert_eq!(
        provider.print(&mut request, &env.runtime),
        Err(PrintError::business(5000, "打印失败: 模拟失败"))
    );
}

#[test]
fn should_return_task_id_for_async_mode_without_waiting() {
    let dir = TempDir::new("pdf-async");
    let env = build_env(
        settings(dir.path()),
        &["Printer-Label"],
        &["Printer-Label"],
        None,
    );
    let provider = OptiLabelPrintProvider::new();
    let mut request = PrintRequest {
        pdf_data: Some(b"%PDF-1.4".to_vec()),
        print_render_mode: Some("raw".to_owned()),
        print_mode: Some("ASYNC".to_owned()),
        ..base_request("Printer-Label")
    };

    let task_id = provider
        .print(&mut request, &env.runtime)
        .expect("异步模式应返回任务 ID");
    assert_task_id(&task_id);
    let result = wait_task_result(&env.runtime.tasks, &task_id);
    assert_eq!(result.status, PrintTaskStatus::Success);
    assert_eq!(result.result_msg.as_deref(), Some("打印成功"));
    assert_eq!(env.doc.records().len(), 1);
}

#[test]
fn should_return_task_id_for_callback_mode_and_post_result() {
    let dir = TempDir::new("pdf-callback");
    let server = CallbackServer::start();
    let env = build_env(
        settings(dir.path()),
        &["Printer-Label"],
        &["Printer-Label"],
        None,
    );
    let provider = OptiLabelPrintProvider::new();
    let mut request = PrintRequest {
        pdf_data: Some(b"%PDF-1.4".to_vec()),
        print_render_mode: Some("raw".to_owned()),
        print_mode: Some("sync".to_owned()),
        callback_url: Some(server.url().to_owned()),
        ..base_request("Printer-Label")
    };

    let task_id = provider
        .print(&mut request, &env.runtime)
        .expect("回调模式应立即返回任务 ID");
    assert_task_id(&task_id);
    let body = server.next_body();
    let value: Value = serde_json::from_str(&body).expect("回调体应为 JSON");
    assert_eq!(value["taskId"], json!(task_id));
    assert_eq!(value["status"], json!("SUCCESS"));
    assert_eq!(value["resultMsg"], json!("打印成功"));
}

#[test]
fn should_prefer_callback_then_async_then_sync_modes() {
    let dir = TempDir::new("mode-priority");
    let env = build_env(
        settings(dir.path()),
        &["Printer-Label"],
        &["Printer-Label"],
        None,
    );
    let provider = OptiLabelPrintProvider::new();

    // 空 callbackUrl 不算回调：printMode=async 生效并返回任务 ID。
    let mut async_request = PrintRequest {
        pdf_data: Some(b"%PDF-1.4".to_vec()),
        print_render_mode: Some("raw".to_owned()),
        print_mode: Some("async".to_owned()),
        callback_url: Some(String::new()),
        ..base_request("Printer-Label")
    };
    let task_id = provider
        .print(&mut async_request, &env.runtime)
        .expect("空回调 + async 应返回任务 ID");
    assert_task_id(&task_id);
    wait_task_result(&env.runtime.tasks, &task_id);

    // 空白 printMode 按源 isPresent（非 trim）视为已传：不等于 async，走同步。
    let mut blank_mode_request = PrintRequest {
        pdf_data: Some(b"%PDF-1.4".to_vec()),
        print_render_mode: Some("raw".to_owned()),
        print_mode: Some(" ".to_owned()),
        callback_url: Some(String::new()),
        ..base_request("Printer-Label")
    };
    assert_eq!(
        provider.print(&mut blank_mode_request, &env.runtime),
        Ok("打印成功".to_owned())
    );

    // 默认模式为同步。
    let mut default_request = PrintRequest {
        pdf_data: Some(b"%PDF-1.4".to_vec()),
        print_render_mode: Some("raw".to_owned()),
        ..base_request("Printer-Label")
    };
    assert_eq!(
        provider.print(&mut default_request, &env.runtime),
        Ok("打印成功".to_owned())
    );
}

#[test]
fn should_wrap_system_errors_and_pass_business_errors() {
    let dir = TempDir::new("error-layers");
    // 名称缓存与队列目录不一致：requirePrintName 命中而队列精确匹配失败 → 系统错误包装。
    let env = build_env(settings(dir.path()), &["Printer-A"], &["Printer-B"], None);
    let provider = OptiLabelPrintProvider::new();
    let mut request = PrintRequest {
        pdf_data: Some(b"%PDF-1.4".to_vec()),
        print_render_mode: Some("raw".to_owned()),
        ..base_request("Printer-A")
    };
    assert_eq!(
        provider.print(&mut request, &env.runtime),
        Err(PrintError::system(
            "打印服务异常:打印机服务不存在: Printer-A"
        ))
    );

    // 逻辑名不在名称缓存 → 业务错误 5000，不包装。
    let mut unknown = PrintRequest {
        pdf_data: Some(b"%PDF-1.4".to_vec()),
        print_render_mode: Some("raw".to_owned()),
        ..base_request("Unknown")
    };
    assert_eq!(
        provider.print(&mut unknown, &env.runtime),
        Err(PrintError::business(5000, "打印服务[Unknown]未找到"))
    );

    // 文件读取失败与不支持类型属来源解析系统错误（外层，不包装）。
    let missing = dir.path().join("missing.pdf");
    let mut missing_request = PrintRequest {
        file_path: Some(missing.display().to_string()),
        ..base_request("Printer-A")
    };
    assert_eq!(
        provider.print(&mut missing_request, &env.runtime),
        Err(PrintError::system(format!(
            "读取文件失败: {}",
            missing.display()
        )))
    );
    let unsupported = dir.path().join("data.bin");
    fs::write(&unsupported, b"x").expect("写入未知类型文件应成功");
    let mut unsupported_request = PrintRequest {
        file_path: Some(unsupported.display().to_string()),
        ..base_request("Printer-A")
    };
    assert_eq!(
        provider.print(&mut unsupported_request, &env.runtime),
        Err(PrintError::system("不支持的文件类型: bin"))
    );

    // 空 HTML 文件 → 按来源校验业务错误 5000，不包装。
    let html = dir.path().join("empty.html");
    fs::write(&html, b"").expect("写入空 HTML 应成功");
    let mut html_request = PrintRequest {
        file_path: Some(html.display().to_string()),
        ..base_request("Printer-A")
    };
    assert_eq!(
        provider.print(&mut html_request, &env.runtime),
        Err(PrintError::business(5000, "参数 htmlData 不能为空"))
    );

    // TEMPLATE 缺少 printDatas → 业务错误 4001。
    let mut template_request = PrintRequest {
        label_temp_data: Some(b"<model/>".to_vec()),
        ..base_request("Printer-A")
    };
    assert_eq!(
        provider.print(&mut template_request, &env.runtime),
        Err(PrintError::business(4001, "参数 printDatas 不能为空"))
    );
}

#[test]
fn should_prepare_inline_templates_and_infer_json_format() {
    let dir = TempDir::new("template-inline");
    let env = build_env(
        settings(dir.path()),
        &["Printer-Label"],
        &["Printer-Label"],
        None,
    );
    let provider = OptiLabelPrintProvider::new();
    let template = json_template(1, 1, 1, 60.0, 40.0);

    // 明文 jsonData + printDatas：模板格式推断 json，同步成功。
    let mut plain = PrintRequest {
        json_data: Some(ContentValue::Text(
            String::from_utf8(template.clone()).expect("模板应为 UTF-8"),
        )),
        print_datas: Some(vec![print_row("A")]),
        ..base_request("Printer-Label")
    };
    assert_eq!(
        provider.print(&mut plain, &env.runtime),
        Ok("打印成功".to_owned())
    );
    let records = env.bitmap.records();
    assert_eq!(records.len(), 1, "明文模板应打印一批");
    assert_eq!(records[0].page_count, 1);
    assert_eq!(records[0].copies, 1);

    // Base64 jsonData：解码后同样成功。
    let mut encoded = PrintRequest {
        json_data: Some(ContentValue::Text(b64_encode(&template))),
        print_datas: Some(vec![print_row("B")]),
        ..base_request("Printer-Label")
    };
    assert_eq!(
        provider.print(&mut encoded, &env.runtime),
        Ok("打印成功".to_owned())
    );
    assert_eq!(env.bitmap.records().len(), 2, "Base64 模板应打印一批");

    // labelTempData 回退 + contentToPdf=false：XML 模板直接自绘。
    let mut label = PrintRequest {
        label_temp_data: Some(b"<model/>".to_vec()),
        print_datas: Some(vec![print_row("C")]),
        content_to_pdf: Some(false),
        ..base_request("Printer-Label")
    };
    assert_eq!(
        provider.print(&mut label, &env.runtime),
        Ok("打印成功".to_owned())
    );
    assert_eq!(
        env.bitmap.records().len(),
        3,
        "labelTempData 模板应打印一批"
    );
}

#[test]
fn should_infer_xml_format_for_file_path_json_template_like_source() {
    let dir = TempDir::new("template-file-json");
    let env = build_env(
        settings(dir.path()),
        &["Printer-Label"],
        &["Printer-Label"],
        None,
    );
    let provider = OptiLabelPrintProvider::new();
    let template_path = dir.path().join("template.json");
    fs::write(&template_path, json_template(1, 1, 1, 60.0, 40.0))
        .expect("写入 JSON 模板文件应成功");
    let mut request = PrintRequest {
        file_path: Some(template_path.display().to_string()),
        print_datas: Some(vec![print_row("A")]),
        content_to_pdf: Some(false),
        ..base_request("Printer-Label")
    };

    // 源在 filePath(json) 时只写 tempDataByte，templateFormat 推断仅看 jsonData 字段，
    // 因而按 XML 解码失败；错误经队列包装为任务失败消息。
    let error = provider
        .print(&mut request, &env.runtime)
        .expect_err("json 文件按 xml 解码应失败");
    let PrintError::Business { code, message } = error else {
        panic!("应为业务错误: {error:?}");
    };
    assert_eq!(code, 5000);
    assert!(
        message.starts_with("打印失败: 模板解析失败, format=xml, taskId="),
        "失败消息: {message}"
    );
}

#[test]
fn should_wrap_queue_shutdown_as_system_error() {
    let dir = TempDir::new("queue-shutdown");
    let env = build_env(
        settings(dir.path()),
        &["Printer-Label"],
        &["Printer-Label"],
        None,
    );
    env.runtime.queue.shutdown(Duration::from_millis(10));
    let provider = OptiLabelPrintProvider::new();
    let mut request = PrintRequest {
        pdf_data: Some(b"%PDF-1.4".to_vec()),
        print_render_mode: Some("raw".to_owned()),
        ..base_request("Printer-Label")
    };
    assert_eq!(
        provider.print(&mut request, &env.runtime),
        Err(PrintError::system("打印服务异常:打印队列已停止"))
    );
}
