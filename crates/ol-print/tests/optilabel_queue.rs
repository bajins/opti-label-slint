//! OPTI_LABEL 打印队列与模板分批打印的端到端测试。
//!
//! 覆盖同打印机 FIFO 串行与跨打印机并行、任务状态事件、同步等待成功/失败/超时、
//! PDF 自绘重试边界、终态回调、模板分批 PDF 输出，以及队列关闭与入队背压行为。
//! 所有外部依赖（打印后端、打印机目录、回调服务）均以内存假实现或本地回环替代。

use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use chrono::Local;
use ol_core::error::AppError;
use ol_core::print::context::PdfPrintContext;
use ol_core::print::data::PrintData;
use ol_core::print::dispatch::RawPrinterBackend;
use ol_print::engine::{
    BitmapPrinterBackend, ContentSource, DocPrinterBackend, HtmlRenderer, PrintCallbackExecutor,
    PrintError, PrintJob, PrintPage, PrintPayload, PrintQueueHandle, PrintQueueService,
    PrintRequest, PrintSettings, PrintTaskManager, PrintTaskResult, PrintTaskStatus,
    PrinterCatalog, RenderBackends, RenderContentOwned, RenderMode, SyncReply, enqueue_optilabel,
};
use ol_print::fonts::{FontConfig, FontRegistry};
use serde_json::Value;
use tokio::sync::broadcast::error::TryRecvError;

/// 测试临时目录序号，保证并行用例互不干扰。
static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

/// 测试独占临时目录（`%TEMP%/ol-optilabel-<pid>-<seq>-<label>`），析构时重试清理。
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
        let path =
            env::temp_dir().join(format!("ol-optilabel-{}-{sequence}-{label}", process::id()));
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

/// 不发送原始指令的占位后端。
struct NoopRaw;

impl RawPrinterBackend for NoopRaw {
    /// 恒返回成功。
    fn send_raw(&self, _printer_name: &str, _data: &[u8]) -> Result<(), AppError> {
        Ok(())
    }
}

/// 固定名称列表的假打印机目录。
struct StaticCatalog {
    /// 打印机名称列表。
    names: Vec<String>,
}

impl PrinterCatalog for StaticCatalog {
    /// 返回名称列表副本。
    fn list_printer_names(&self) -> Vec<String> {
        self.names.clone()
    }
}

/// 一次位图打印记录。
#[derive(Debug, Clone)]
struct BitmapRecord {
    /// 目标打印机名。
    printer: String,
    /// 份数。
    copies: u32,
    /// 页面尺寸（像素宽高）。
    pages: Vec<(u32, u32)>,
}

/// 记录位图打印的假后端。
struct RecordingBitmap {
    /// 已记录的调用。
    records: Mutex<Vec<BitmapRecord>>,
    /// `printer_dpi` 返回值。
    dpi: Option<u32>,
    /// 可选失败错误。
    failure: Option<PrintError>,
}

impl RecordingBitmap {
    /// 创建记录后端。
    ///
    /// 形参 `dpi`：`printer_dpi` 返回值。
    fn new(dpi: Option<u32>) -> Self {
        Self {
            records: Mutex::new(Vec::new()),
            dpi,
            failure: None,
        }
    }

    /// 取出全部打印记录。
    fn records(&self) -> Vec<BitmapRecord> {
        self.records.lock().expect("测试锁不应毒化").clone()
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
            .expect("测试锁不应毒化")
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

    /// 返回构造时指定的 DPI。
    fn printer_dpi(&self, _printer: &str) -> Option<u32> {
        self.dpi
    }
}

/// 一次文档投递尝试记录。
#[derive(Debug, Clone)]
struct DocRecord {
    /// 目标打印机名。
    printer: String,
    /// 投递 datatype。
    datatype: String,
    /// 投递字节。
    bytes: Vec<u8>,
}

/// 记录每次文档投递尝试的假后端（含失败尝试）。
struct RecordingDoc {
    /// 全部尝试记录。
    attempts: Mutex<Vec<DocRecord>>,
    /// 可选失败错误。
    failure: Option<PrintError>,
}

impl RecordingDoc {
    /// 创建恒成功的文档后端。
    fn new() -> Self {
        Self {
            attempts: Mutex::new(Vec::new()),
            failure: None,
        }
    }

    /// 创建恒失败的文档后端。
    ///
    /// 形参 `error`：每次投递返回的错误。
    fn failing(error: PrintError) -> Self {
        Self {
            attempts: Mutex::new(Vec::new()),
            failure: Some(error),
        }
    }

    /// 取出全部投递尝试记录。
    fn attempts(&self) -> Vec<DocRecord> {
        self.attempts.lock().expect("测试锁不应毒化").clone()
    }
}

impl DocPrinterBackend for RecordingDoc {
    /// 记录投递参数；配置失败时返回错误。
    fn send_document(&self, printer: &str, datatype: &str, bytes: &[u8]) -> Result<(), PrintError> {
        self.attempts
            .lock()
            .expect("测试锁不应毒化")
            .push(DocRecord {
                printer: printer.to_owned(),
                datatype: datatype.to_owned(),
                bytes: bytes.to_vec(),
            });
        match &self.failure {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        }
    }
}

/// 阻塞式文档后端：记录并发与启动顺序，直到 `release` 才返回。
struct BlockingDoc {
    /// 阻塞状态。
    state: Mutex<BlockingState>,
    /// 状态变化通知。
    cv: Condvar,
}

/// 阻塞后端状态。
struct BlockingState {
    /// 启动记录（打印机名、投递字节）。
    started: Vec<(String, Vec<u8>)>,
    /// 每台打印机当前活跃数。
    active: HashMap<String, usize>,
    /// 每台打印机最大活跃数。
    max_active: HashMap<String, usize>,
    /// 全局当前活跃数。
    total_active: usize,
    /// 全局最大活跃数。
    max_total: usize,
    /// 是否放行。
    released: bool,
}

impl BlockingDoc {
    /// 创建未放行的阻塞后端。
    fn new() -> Self {
        Self {
            state: Mutex::new(BlockingState {
                started: Vec::new(),
                active: HashMap::new(),
                max_active: HashMap::new(),
                total_active: 0,
                max_total: 0,
                released: false,
            }),
            cv: Condvar::new(),
        }
    }

    /// 等待至少 `count` 个调用进入 `send_document`。
    ///
    /// 形参 `count`：期望进入次数。
    fn wait_started(&self, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut state = self.state.lock().expect("测试锁不应毒化");
        while state.started.len() < count {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "等待任务启动超时");
            let (next, _) = self
                .cv
                .wait_timeout(state, remaining)
                .expect("测试等待不应毒化");
            state = next;
        }
    }

    /// 放行全部阻塞调用。
    fn release(&self) {
        let mut state = self.state.lock().expect("测试锁不应毒化");
        state.released = true;
        self.cv.notify_all();
    }

    /// 返回已启动记录快照。
    fn started(&self) -> Vec<(String, Vec<u8>)> {
        self.state.lock().expect("测试锁不应毒化").started.clone()
    }

    /// 返回指定打印机的最大并发活跃数。
    ///
    /// 形参 `printer`：打印机名。
    fn max_active_for(&self, printer: &str) -> usize {
        self.state
            .lock()
            .expect("测试锁不应毒化")
            .max_active
            .get(printer)
            .copied()
            .unwrap_or(0)
    }

    /// 返回全局最大并发活跃数。
    fn max_total_active(&self) -> usize {
        self.state.lock().expect("测试锁不应毒化").max_total
    }
}

impl DocPrinterBackend for BlockingDoc {
    /// 记录进入并阻塞至放行后返回成功。
    fn send_document(
        &self,
        printer: &str,
        _datatype: &str,
        bytes: &[u8],
    ) -> Result<(), PrintError> {
        let mut state = self.state.lock().expect("测试锁不应毒化");
        state.started.push((printer.to_owned(), bytes.to_vec()));
        let active = state.active.entry(printer.to_owned()).or_insert(0);
        *active += 1;
        let current = *active;
        let max = state.max_active.entry(printer.to_owned()).or_insert(0);
        *max = (*max).max(current);
        state.total_active += 1;
        state.max_total = state.max_total.max(state.total_active);
        self.cv.notify_all();
        while !state.released {
            state = self.cv.wait(state).expect("测试等待不应毒化");
        }
        *state.active.get_mut(printer).expect("活跃计数应存在") -= 1;
        state.total_active -= 1;
        self.cv.notify_all();
        Ok(())
    }
}

/// 记录 HTML 渲染请求并返回固定 PDF 字节的假 HTML 渲染器。
struct RecordingHtml {
    /// `render_pdf` 返回的 PDF 字节。
    pdf: Vec<u8>,
    /// 已记录的 HTML 输入。
    rendered: Mutex<Vec<Vec<u8>>>,
}

impl RecordingHtml {
    /// 创建返回固定 PDF 字节的渲染器。
    ///
    /// 形参 `pdf`：`render_pdf` 的返回值。
    fn with_pdf(pdf: Vec<u8>) -> Self {
        Self {
            pdf,
            rendered: Mutex::new(Vec::new()),
        }
    }

    /// 取出渲染输入记录。
    fn rendered(&self) -> Vec<Vec<u8>> {
        self.rendered.lock().expect("测试锁不应毒化").clone()
    }
}

impl HtmlRenderer for RecordingHtml {
    /// 记录 HTML 输入并返回固定 PDF 字节。
    fn render_pdf(&self, html: &[u8]) -> Result<Vec<u8>, PrintError> {
        self.rendered
            .lock()
            .expect("测试锁不应毒化")
            .push(html.to_vec());
        Ok(self.pdf.clone())
    }

    /// 返回白底页面。
    fn rasterize_html(
        &self,
        _html: &[u8],
        width: u32,
        height: u32,
    ) -> Result<PrintPage, PrintError> {
        PrintPage::white(width, height)
    }
}

/// 组装队列服务与任务管理器等测试依赖。
///
/// 形参 `dir`：临时目录（同时作为 `user_dir`）；
/// 形参 `bitmap`：位图后端；
/// 形参 `doc`：文档后端；
/// 形参 `html`：HTML 渲染器；
/// 形参 `catalog_names`：打印机目录名称列表；
/// 形参 `pdfium_dir`：pdfium 目录。
fn build_service(
    dir: &TempDir,
    bitmap: Arc<dyn BitmapPrinterBackend>,
    doc: Arc<dyn DocPrinterBackend>,
    html: Arc<dyn HtmlRenderer>,
    catalog_names: Vec<String>,
    pdfium_dir: Option<PathBuf>,
) -> (
    Arc<PrintQueueService>,
    Arc<PrintTaskManager>,
    Arc<PrintSettings>,
    Arc<PrintCallbackExecutor>,
) {
    let fonts = Arc::new(FontRegistry::discover(&FontConfig {
        fonts_dir: dir.path().join("fonts"),
        fonts_default: String::new(),
        fonts_optional: String::new(),
        use_ttf: true,
        system_font_dirs: Vec::new(),
    }));
    let backends = RenderBackends::new(
        Arc::new(NoopRaw),
        doc,
        bitmap,
        html,
        Arc::clone(&fonts),
        pdfium_dir.clone(),
    );
    let tasks = Arc::new(PrintTaskManager::new());
    let callback = Arc::new(PrintCallbackExecutor::new());
    let settings = Arc::new(PrintSettings {
        user_dir: dir.path().to_path_buf(),
        ..PrintSettings::default()
    });
    let catalog = Arc::new(StaticCatalog {
        names: catalog_names,
    });
    let service = Arc::new(PrintQueueService::new(
        backends,
        Arc::clone(&tasks),
        Arc::clone(&callback),
        Arc::clone(&settings),
        fonts,
        pdfium_dir,
        catalog,
    ));
    (service, tasks, settings, callback)
}

/// 构造文档投递任务与同步等待句柄。
///
/// 形参 `tasks`：任务管理器；
/// 形参 `printer`：目标打印机名；
/// 形参 `bytes`：投递字节；
/// 形参 `callback_url`：可选回调地址。
fn doc_job(
    tasks: &PrintTaskManager,
    printer: &str,
    bytes: &[u8],
    callback_url: Option<&str>,
) -> (PrintJob, PrintQueueHandle) {
    let task_id = tasks.submit();
    let reply = SyncReply::new();
    let job = PrintJob {
        task_id: task_id.clone(),
        printer: printer.to_owned(),
        payload: PrintPayload::Render(RenderContentOwned::Bytes(bytes.to_vec())),
        source: ContentSource::Pdf,
        render_mode: RenderMode::Raw,
        content_to_pdf: false,
        template_format: None,
        ctx: PdfPrintContext::create_default(),
        pdf_path: PathBuf::from("unused.pdf"),
        callback_url: callback_url.map(str::to_owned),
        reply: Some(reply.clone()),
    };
    (job, PrintQueueHandle::new(task_id, reply))
}

/// 构造单行打印数据。
///
/// 形参 `value`：`name` 字段的值。
fn print_data(value: &str) -> PrintData {
    let mut row = PrintData::new();
    row.insert("name".to_owned(), Value::String(value.to_owned()));
    row
}

/// 构造分页参数为 `col×row` 的 JSON 模板。
///
/// 形参 `col`：每页列数；
/// 形参 `row`：每页行数；
/// 形参 `width`：纸张宽度（mm）；
/// 形参 `height`：纸张高度（mm）。
fn json_template(col: i32, row: i32, width: f32, height: f32) -> Vec<u8> {
    format!(
        r#"{{"paperWidth":{width},"paperHeight":{height},"paperScale":1,"printAttribute":{{"printCopyNum":1,"printPaperWidth":{width},"printPaperHeight":{height},"printPaperColNum":{col},"printPaperRowNum":{row},"printOrientation":"p"}}}}"#
    )
    .into_bytes()
}

/// 在字节切片中查找子序列首次出现位置。
///
/// 形参 `haystack`：被搜索字节；
/// 形参 `needle`：目标子序列。
fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// 启动只接收一次请求的本地回调服务。
///
/// 返回监听地址、解析后的回调结果接收端与服务线程句柄。
fn spawn_callback_listener() -> (SocketAddr, Receiver<PrintTaskResult>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("本地监听端口应可绑定");
    let addr = listener.local_addr().expect("应能获取监听地址");
    let (sender, receiver) = mpsc::channel::<PrintTaskResult>();
    let handle = thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut raw = Vec::new();
        let mut buffer = [0_u8; 1024];
        let header_end = loop {
            if let Some(position) = find_subslice(&raw, b"\r\n\r\n") {
                break position + 4;
            }
            match stream.read(&mut buffer) {
                Ok(0) | Err(_) => return,
                Ok(read) => raw.extend_from_slice(&buffer[..read]),
            }
        };
        let header_text = String::from_utf8_lossy(&raw[..header_end - 4]).into_owned();
        let content_length = header_text
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                if name.trim().eq_ignore_ascii_case("content-length") {
                    value.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        while raw.len() < header_end + content_length {
            match stream.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => raw.extend_from_slice(&buffer[..read]),
            }
        }
        let body_end = (header_end + content_length).min(raw.len());
        let body = String::from_utf8_lossy(&raw[header_end..body_end]).into_owned();
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
        let _ = stream.flush();
        if let Ok(result) = serde_json::from_str::<PrintTaskResult>(&body) {
            let _ = sender.send(result);
        }
    });
    (addr, receiver, handle)
}

#[test]
fn should_run_same_printer_fifo_and_different_printers_concurrently() {
    let dir = TempDir::new("fifo");
    let doc = Arc::new(BlockingDoc::new());
    let (service, tasks, _settings, _callback) = build_service(
        &dir,
        Arc::new(RecordingBitmap::new(Some(72))),
        Arc::clone(&doc) as Arc<dyn DocPrinterBackend>,
        Arc::new(RecordingHtml::with_pdf(Vec::new())),
        Vec::new(),
        None,
    );
    let (job_a1, handle_a1) = doc_job(&tasks, "A", b"a1", None);
    let (job_a2, handle_a2) = doc_job(&tasks, "A", b"a2", None);
    let (job_b1, handle_b1) = doc_job(&tasks, "B", b"b1", None);
    service.enqueue(job_a1).expect("A1 入队应成功");
    service.enqueue(job_a2).expect("A2 入队应成功");
    service.enqueue(job_b1).expect("B1 入队应成功");

    doc.wait_started(2);
    thread::sleep(Duration::from_millis(60));
    let started = doc.started();
    assert_eq!(
        started.len(),
        2,
        "同打印机的第二个任务必须等待: {started:?}"
    );
    assert!(
        !started
            .iter()
            .any(|(printer, bytes)| printer == "A" && bytes == b"a2"),
        "A 的第二任务不得与第一任务并行"
    );
    assert_eq!(doc.max_active_for("A"), 1, "同打印机必须串行");
    assert_eq!(doc.max_active_for("B"), 1);
    assert!(doc.max_total_active() >= 2, "不同打印机应并行执行");
    assert!(
        started
            .iter()
            .any(|(printer, bytes)| printer == "A" && bytes == b"a1")
    );
    assert!(
        started
            .iter()
            .any(|(printer, bytes)| printer == "B" && bytes == b"b1")
    );

    doc.release();
    for handle in [handle_a1, handle_a2, handle_b1] {
        let result = handle
            .wait_result(Duration::from_secs(5))
            .expect("任务应完成");
        assert_eq!(result.status, PrintTaskStatus::Success);
    }
    let all_started = doc.started();
    let a_order: Vec<Vec<u8>> = all_started
        .iter()
        .filter(|(printer, _)| printer == "A")
        .map(|(_, bytes)| bytes.clone())
        .collect();
    assert_eq!(
        a_order,
        vec![b"a1".to_vec(), b"a2".to_vec()],
        "同打印机应按入队 FIFO 执行"
    );
    assert_eq!(doc.max_active_for("A"), 1);
}

#[test]
fn should_update_task_status_and_emit_events() {
    let dir = TempDir::new("events");
    let (service, tasks, _settings, _callback) = build_service(
        &dir,
        Arc::new(RecordingBitmap::new(Some(72))),
        Arc::new(RecordingDoc::new()),
        Arc::new(RecordingHtml::with_pdf(Vec::new())),
        Vec::new(),
        None,
    );
    let (job, handle) = doc_job(&tasks, "P", b"%PDF-1.4", None);
    let task_id = job.task_id.clone();
    let mut events = tasks.subscribe();
    service.enqueue(job).expect("入队应成功");
    assert_eq!(
        handle
            .wait_result(Duration::from_secs(5))
            .expect("任务应完成")
            .status,
        PrintTaskStatus::Success
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut received = Vec::new();
    while !received
        .iter()
        .any(|event: &PrintTaskResult| event.status == PrintTaskStatus::Success)
    {
        match events.try_recv() {
            Ok(event) => received.push(event),
            Err(TryRecvError::Empty) => {
                assert!(Instant::now() < deadline, "应收到终态事件");
                thread::sleep(Duration::from_millis(5));
            }
            Err(TryRecvError::Lagged(_)) => continue,
            Err(TryRecvError::Closed) => panic!("事件通道不应关闭"),
        }
    }
    let running = received
        .iter()
        .find(|event| event.status == PrintTaskStatus::Running)
        .expect("应广播 RUNNING 事件");
    assert_eq!(running.task_id.as_deref(), Some(task_id.as_str()));
    assert_eq!(running.result_msg, None);
    let success = received
        .iter()
        .find(|event| event.status == PrintTaskStatus::Success)
        .expect("应广播 SUCCESS 事件");
    assert_eq!(success.task_id.as_deref(), Some(task_id.as_str()));
    assert_eq!(success.result_msg.as_deref(), Some("打印成功"));
    assert!(success.finish_time > 0, "终态应写入完成时间");

    let stored = tasks.query(&task_id).expect("任务应可查询");
    assert_eq!(stored.status, PrintTaskStatus::Success);
    assert_eq!(stored.result_msg.as_deref(), Some("打印成功"));
    assert_eq!(stored.finish_time, success.finish_time);
}

#[test]
fn should_wait_sync_result_and_timeout() {
    let dir = TempDir::new("sync");
    let doc = Arc::new(BlockingDoc::new());
    let (service, tasks, _settings, _callback) = build_service(
        &dir,
        Arc::new(RecordingBitmap::new(Some(72))),
        Arc::clone(&doc) as Arc<dyn DocPrinterBackend>,
        Arc::new(RecordingHtml::with_pdf(Vec::new())),
        Vec::new(),
        None,
    );
    let (job, handle) = doc_job(&tasks, "P", b"payload", None);
    service.enqueue(job).expect("入队应成功");
    doc.wait_started(1);
    let error = handle
        .wait_result(Duration::from_millis(50))
        .expect_err("未完成应超时");
    assert_eq!(error, PrintError::business(5000, "打印超时"));
    // 超时后任务继续执行并最终完成。
    doc.release();
    let result = handle
        .wait_result(Duration::from_secs(5))
        .expect("任务应继续完成");
    assert_eq!(result.status, PrintTaskStatus::Success);
    assert_eq!(result.result_msg.as_deref(), Some("打印成功"));
    drop(service);

    // 失败任务：同步等待返回 Fail 结果（由 Provider 判定并转业务错误）。
    let (fail_service, fail_tasks, _settings, _callback) = build_service(
        &dir,
        Arc::new(RecordingBitmap::new(Some(72))),
        Arc::new(RecordingDoc::failing(PrintError::system("模拟错误"))),
        Arc::new(RecordingHtml::with_pdf(Vec::new())),
        Vec::new(),
        None,
    );
    let (job, handle) = doc_job(&fail_tasks, "P", b"payload", None);
    fail_service.enqueue(job).expect("入队应成功");
    let result = handle
        .wait_result(Duration::from_secs(5))
        .expect("失败任务也应完成等待");
    assert_eq!(result.status, PrintTaskStatus::Fail);
    assert_eq!(result.result_msg.as_deref(), Some("打印失败: 模拟错误"));
}

#[test]
fn should_retry_pdf_self_drawn_only() {
    // 文档投递失败：不重试（仅一次尝试）。
    let dir = TempDir::new("retry-doc");
    let doc = Arc::new(RecordingDoc::failing(PrintError::system("doc boom")));
    let (service, tasks, _settings, _callback) = build_service(
        &dir,
        Arc::new(RecordingBitmap::new(Some(72))),
        Arc::clone(&doc) as Arc<dyn DocPrinterBackend>,
        Arc::new(RecordingHtml::with_pdf(Vec::new())),
        Vec::new(),
        None,
    );
    let (job, handle) = doc_job(&tasks, "P", b"%PDF-1.4", None);
    service.enqueue(job).expect("入队应成功");
    let result = handle
        .wait_result(Duration::from_secs(5))
        .expect("任务应完成");
    assert_eq!(result.status, PrintTaskStatus::Fail);
    assert_eq!(result.result_msg.as_deref(), Some("打印失败: doc boom"));
    let attempts = doc.attempts();
    assert_eq!(attempts.len(), 1, "文档投递失败不应重试");
    assert_eq!(attempts[0].printer, "P");
    drop(service);

    // 业务错误（不支持组合）：不重试且不触达后端。
    let dir = TempDir::new("retry-business");
    let doc = Arc::new(RecordingDoc::new());
    let (service, tasks, _settings, _callback) = build_service(
        &dir,
        Arc::new(RecordingBitmap::new(Some(72))),
        Arc::clone(&doc) as Arc<dyn DocPrinterBackend>,
        Arc::new(RecordingHtml::with_pdf(Vec::new())),
        Vec::new(),
        None,
    );
    let (mut job, handle) = doc_job(&tasks, "P", b"%PDF-1.4", None);
    job.render_mode = RenderMode::TextPlain;
    service.enqueue(job).expect("入队应成功");
    let result = handle
        .wait_result(Duration::from_secs(5))
        .expect("任务应完成");
    assert_eq!(result.status, PrintTaskStatus::Fail);
    assert_eq!(
        result.result_msg.as_deref(),
        Some("打印失败: 内容PDF不支持渲染模式TEXT_PLAIN")
    );
    assert!(doc.attempts().is_empty(), "业务错误不应触达后端");
    drop(service);

    // 自绘式 PDF：系统错误按默认 3 次尝试并指数退避（200ms + 400ms）。
    let dir = TempDir::new("retry-self-drawn");
    let bitmap = Arc::new(RecordingBitmap::new(Some(72)));
    let missing_pdfium = dir.path().join("missing-pdfium");
    let (service, tasks, _settings, _callback) = build_service(
        &dir,
        Arc::clone(&bitmap) as Arc<dyn BitmapPrinterBackend>,
        Arc::new(RecordingDoc::new()),
        Arc::new(RecordingHtml::with_pdf(Vec::new())),
        Vec::new(),
        Some(missing_pdfium),
    );
    let (mut job, handle) = doc_job(&tasks, "P", b"%PDF-1.4", None);
    job.source = ContentSource::Pdf;
    job.render_mode = RenderMode::Vector;
    let started = Instant::now();
    service.enqueue(job).expect("入队应成功");
    let result = handle
        .wait_result(Duration::from_secs(10))
        .expect("任务应完成");
    let elapsed = started.elapsed();
    assert_eq!(result.status, PrintTaskStatus::Fail);
    let message = result.result_msg.unwrap_or_default();
    assert!(
        message.contains("pdfium 动态库未找到"),
        "应返回 pdfium 缺失错误: {message}"
    );
    assert!(
        elapsed >= Duration::from_millis(500),
        "3 次尝试应包含 200ms+400ms 退避，实际 {elapsed:?}"
    );
    assert!(bitmap.records().is_empty(), "光栅化失败不应打印位图");
}

#[test]
fn should_call_callback_with_final_result() {
    let (addr, receiver, server_handle) = spawn_callback_listener();
    let dir = TempDir::new("callback");
    let (service, tasks, _settings, _callback) = build_service(
        &dir,
        Arc::new(RecordingBitmap::new(Some(72))),
        Arc::new(RecordingDoc::new()),
        Arc::new(RecordingHtml::with_pdf(Vec::new())),
        Vec::new(),
        None,
    );
    let callback_url = format!("http://{addr}/cb");
    let (job, handle) = doc_job(&tasks, "P", b"payload", Some(&callback_url));
    service.enqueue(job).expect("入队应成功");
    let result = handle
        .wait_result(Duration::from_secs(5))
        .expect("任务应完成");
    assert_eq!(result.status, PrintTaskStatus::Success);
    let callback_result = receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("应在超时前收到回调");
    assert_eq!(callback_result, result);
    assert_eq!(callback_result.status, PrintTaskStatus::Success);
    assert_eq!(callback_result.result_msg.as_deref(), Some("打印成功"));
    server_handle.join().expect("回调服务线程应正常结束");
}

#[test]
fn should_enqueue_optilabel_and_print_template() {
    let dir = TempDir::new("template");
    let bitmap = Arc::new(RecordingBitmap::new(Some(72)));
    let (service, tasks, settings, _callback) = build_service(
        &dir,
        Arc::clone(&bitmap) as Arc<dyn BitmapPrinterBackend>,
        Arc::new(RecordingDoc::new()),
        Arc::new(RecordingHtml::with_pdf(Vec::new())),
        vec!["Printer-Label".to_owned()],
        None,
    );
    let datas: Vec<PrintData> = (0..5)
        .map(|index| print_data(&format!("row-{index}")))
        .collect();
    let request = PrintRequest {
        print_service_name: Some("Printer-Label".to_owned()),
        temp_data_byte: Some(json_template(2, 2, 60.0, 40.0)),
        print_datas: Some(datas),
        ..PrintRequest::default()
    };
    let mut ctx = PdfPrintContext::create_default();
    ctx.dpi = 72.0;
    let task_id = tasks.submit();
    let handle = enqueue_optilabel(
        &service,
        &request,
        ContentSource::Template,
        RenderMode::Vector,
        true,
        Some("json".to_owned()),
        ctx,
        &task_id,
        None,
    )
    .expect("模板任务入队应成功");
    let result = handle
        .wait_result(Duration::from_secs(10))
        .expect("任务应完成");
    assert_eq!(result.status, PrintTaskStatus::Success);
    assert_eq!(result.result_msg.as_deref(), Some("打印成功"));
    assert_eq!(
        tasks.query(&task_id).map(|item| item.status),
        Some(PrintTaskStatus::Success)
    );

    let records = bitmap.records();
    assert_eq!(records.len(), 2, "5 条数据按 2×2 应分 2 批打印");
    for record in &records {
        assert_eq!(record.printer, "Printer-Label");
        assert_eq!(record.copies, 1);
        assert_eq!(record.pages, vec![(170, 113)]);
    }
    let date_dir = settings
        .user_dir
        .join("pdf")
        .join(Local::now().date_naive().format("%Y-%m-%d").to_string());
    assert!(date_dir.is_dir(), "应创建 user_dir/pdf/yyyy-MM-dd 目录");
    let mut names: Vec<String> = fs::read_dir(&date_dir)
        .expect("应可读取 PDF 目录")
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.ends_with(".pdf"))
        .collect();
    names.sort();
    assert_eq!(names.len(), 2, "应生成两个批次 PDF: {names:?}");
    assert!(names[0].ends_with("_0.pdf"), "批次名: {}", names[0]);
    assert!(names[1].ends_with("_1.pdf"), "批次名: {}", names[1]);
    assert!(names.iter().all(|name| !name.starts_with("AR")));
    for name in &names {
        let bytes = fs::read(date_dir.join(name)).expect("应可读取批次 PDF");
        assert!(bytes.starts_with(b"%PDF-"));
    }
}

#[test]
fn should_shutdown_stop_enqueue_and_drain_inflight() {
    let dir = TempDir::new("shutdown");
    let doc = Arc::new(BlockingDoc::new());
    let (service, tasks, _settings, _callback) = build_service(
        &dir,
        Arc::new(RecordingBitmap::new(Some(72))),
        Arc::clone(&doc) as Arc<dyn DocPrinterBackend>,
        Arc::new(RecordingHtml::with_pdf(Vec::new())),
        Vec::new(),
        None,
    );
    let (job, handle) = doc_job(&tasks, "P", b"first", None);
    service.enqueue(job).expect("入队应成功");
    doc.wait_started(1);

    let started = Instant::now();
    service.shutdown(Duration::from_millis(60));
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(50),
        "应等待在途任务至超时，实际 {elapsed:?}"
    );
    assert!(elapsed < Duration::from_secs(2), "关闭不应无限等待");

    let (rejected, _rejected_handle) = doc_job(&tasks, "P", b"second", None);
    assert_eq!(
        service.enqueue(rejected).expect_err("停止后应拒绝入队"),
        PrintError::system("打印队列已停止")
    );

    doc.release();
    let result = handle
        .wait_result(Duration::from_secs(5))
        .expect("在途任务应继续完成");
    assert_eq!(result.status, PrintTaskStatus::Success);

    let repeat_started = Instant::now();
    service.shutdown(Duration::from_secs(1));
    assert!(
        repeat_started.elapsed() < Duration::from_millis(500),
        "重复关闭且无在途任务应快速返回"
    );
}

#[test]
fn should_convert_html_to_pdf_before_doc_delivery() {
    let dir = TempDir::new("html-pdf");
    let html = Arc::new(RecordingHtml::with_pdf(b"%PDF-from-html".to_vec()));
    let doc = Arc::new(RecordingDoc::new());
    let (service, tasks, _settings, _callback) = build_service(
        &dir,
        Arc::new(RecordingBitmap::new(Some(72))),
        Arc::clone(&doc) as Arc<dyn DocPrinterBackend>,
        Arc::clone(&html) as Arc<dyn HtmlRenderer>,
        Vec::new(),
        None,
    );
    let (mut job, handle) = doc_job(&tasks, "P", b"<p>hello</p>", None);
    job.source = ContentSource::Html;
    job.content_to_pdf = true;
    job.render_mode = RenderMode::Raw;
    service.enqueue(job).expect("入队应成功");
    let result = handle
        .wait_result(Duration::from_secs(5))
        .expect("任务应完成");
    assert_eq!(result.status, PrintTaskStatus::Success);
    assert_eq!(html.rendered(), vec![b"<p>hello</p>".to_vec()]);
    let attempts = doc.attempts();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].datatype, "RAW");
    assert_eq!(attempts[0].bytes, b"%PDF-from-html");
}
