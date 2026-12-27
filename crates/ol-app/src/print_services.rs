//! 打印服务装配：配置转运行期设置、字体注册表、Winspool 后端、WebView2 HTML 渲染器、
//! 队列、调度器与 HTTP 状态。
//!
//! 核心逻辑：把源 Spring 容器中的打印单例按依赖顺序手工装配——打印设置与字体注册表由
//! `PrintConfig` 派生；[`PrintQueueService`] 与 [`PrintRuntime`] 共享同一份字体注册表、
//! WebView2 HTML 渲染端口与 pdfium 目录（避免队列渲染与运行期各自持有不同实例）；调度器
//! 注册 OPTI_LABEL、BarTender、CodeSoft 与四类指令 Provider，COM 类 Provider 经 Windows
//! STA 后端驱动外部自动化程序；[`PrintApiState`] 以窄端口适配调度器、任务表与识别日志
//! 回写，供 REST/WebSocket 复用；[`RealPrintPort`] 把识别中心页面组装的打印数据翻译为
//! [`PrintRequest`] 并同步调用调度器。
//!
//! 设计意图：外部端口收敛在 [`PrintPorts`]，生产使用 Winspool/WebView2 实现，测试注入
//! 内存假实现，装配过程不触碰真实打印机；字体目录扫描失败只告警，服务仍可启动。路径
//! 语义：字体目录的相对路径优先按「`data/` 前缀 + 数据目录存在」解析到数据目录，其余
//! 相对路径按当前工作目录（源 `user.dir`）解析；pdfium 目录取 `data_dir/pdfium` 或
//! `user_dir/data/pdfium`。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use ol_core::config::PrintConfig;
use ol_core::db::DbPool;
use ol_core::error::{AppError, BusinessCode};
use ol_core::model::{PrinterTpl, PrtToolType};
use ol_core::print::data::PrintData;
use ol_core::print::dispatch::RawPrinterBackend;
use ol_core::service::ocr_log::OcrLogService;
use ol_print::engine::{
    BartenderPrintProvider, BitmapPrinterBackend, CodeSoftPrintProvider, ContentValue,
    DocPrinterBackend, HtmlRenderer, InstructionPrintProvider, OptiLabelPrintProvider,
    PrintCallbackExecutor, PrintDispatcher, PrintError, PrintProvider, PrintQueueService,
    PrintRequest, PrintRuntime, PrintSettings, PrintTaskManager, PrintTaskResult, PrinterCatalog,
    PrinterNameCache, RenderBackends,
};
use ol_print::fonts::{FontConfig, FontRegistry};
use ol_server::{PrintApiState, PrintExecutor, PrintTaskPort, PrintedMarker};
use serde_json::Value;
use tokio::sync::broadcast::Receiver;
use tracing::info;

use crate::com::WindowsComBackend;
use crate::context::AppContext;
use crate::pages::ocr_match::PrintPort;
use crate::webview2::WebView2HtmlRenderer;
use crate::winspool::{
    WinBitmapPrinterBackend, WinDocPrinterBackend, WinPrinterLister, WinRawPrinterBackend,
};

/// 停机等待打印队列在途任务的上限（对齐源统一停机 5 秒预算）。
pub const PRINT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// 系统字体目录：本地字体与备选字体缺失时按目录顺序查找内置中文字体。
const SYSTEM_FONT_DIRS: &[&str] = &[r"C:\Windows\Fonts"];

/// 打印服务外部端口集合：生产使用 Winspool 实现，测试注入内存假实现。
///
/// 各字段与 [`ol_print::engine`] 的端口 trait 一一对应；`marker` 负责 REST/WebSocket
/// 同步打印成功后的识别日志回写，与桌面端页面回写共用同一服务实现。
pub struct PrintPorts {
    /// 原始指令发送后端（ZPL/TSPL/EPL/ESC-POS）。
    pub raw: Arc<dyn RawPrinterBackend>,
    /// 文档投递式打印后端（OPTI_LABEL 策略使用）。
    pub doc: Arc<dyn DocPrinterBackend>,
    /// 位图打印后端（OPTI_LABEL 自绘式策略使用）。
    pub bitmap: Arc<dyn BitmapPrinterBackend>,
    /// HTML 渲染端口（HTML→PDF 与 HTML 截图；生产为 WebView2，测试注入假实现）。
    pub html: Arc<dyn HtmlRenderer>,
    /// 系统打印机枚举端口（名称缓存与队列精确匹配共用）。
    pub catalog: Arc<dyn PrinterCatalog>,
    /// 识别日志打印时间回写端口。
    pub marker: Arc<dyn PrintedMarker>,
}

impl PrintPorts {
    /// 构造生产端口集合：Winspool 后端、打印机枚举、WebView2 HTML 渲染与识别日志回写服务。
    ///
    /// 形参 `pool`：已迁移的 SQLCipher 连接池，供识别日志回写使用。
    pub fn winspool(pool: &DbPool) -> Self {
        Self {
            raw: Arc::new(WinRawPrinterBackend),
            doc: Arc::new(WinDocPrinterBackend),
            bitmap: Arc::new(WinBitmapPrinterBackend),
            html: Arc::new(WebView2HtmlRenderer::new()),
            catalog: Arc::new(WinPrinterLister),
            marker: Arc::new(LogPrintedMarker {
                logs: Arc::new(OcrLogService::new(pool.clone())),
            }),
        }
    }
}

/// 打印服务集合：按依赖顺序装配的运行期单例。
pub struct PrintServices {
    /// 打印调度器（按工具类型路由 Provider）。
    pub dispatcher: Arc<PrintDispatcher>,
    /// 打印任务表（状态查询与 WebSocket 广播）；设计器打印弹窗提交任务并查询终态。
    pub tasks: Arc<PrintTaskManager>,
    /// 打印队列服务（per-printer FIFO）。
    pub queue: Arc<PrintQueueService>,
    /// 打印结果回调执行器；打印模板设计器打印使用无回调提交。
    #[allow(
        dead_code,
        reason = "打印模板设计器打印使用无回调提交，回调执行器留给 HTTP 链路"
    )]
    pub callback: Arc<PrintCallbackExecutor>,
    /// 字体注册表（自绘渲染与队列共用）；设计器打印预览读取。
    pub fonts: Arc<FontRegistry>,
    /// 运行期打印设置；队列内部按该设置输出 PDF 与模板批次。
    #[allow(dead_code, reason = "打印设置由队列运行时读取，外部暂不直接访问")]
    pub settings: Arc<PrintSettings>,
    /// HTTP 打印状态（REST/WebSocket 共用）。
    pub api_state: Arc<PrintApiState>,
    /// 一次打印所需的运行期端口与资源集合（识别中心真实打印使用）。
    pub runtime: PrintRuntime,
}

impl PrintServices {
    /// 以生产 Winspool 端口装配打印服务。
    ///
    /// 形参 `context`：应用运行期上下文，提供数据目录；
    /// 形参 `pool`：已迁移的 SQLCipher 连接池；
    /// 形参 `config`：打印模块配置。
    ///
    /// 返回错误仅来自内部配置（如 Provider 类型冲突）；字体发现失败只告警。
    pub fn build(
        context: &AppContext,
        pool: &DbPool,
        config: &PrintConfig,
    ) -> Result<Arc<Self>, AppError> {
        Self::build_with_ports(context, config, PrintPorts::winspool(pool))
    }

    /// 以注入端口装配打印服务，供测试在无真实打印机与数据库时构造。
    ///
    /// 形参 `context`：应用运行期上下文，提供数据目录；
    /// 形参 `config`：打印模块配置；
    /// 形参 `ports`：外部端口集合（后端、枚举与识别日志回写）。
    pub fn build_with_ports(
        context: &AppContext,
        config: &PrintConfig,
        ports: PrintPorts,
    ) -> Result<Arc<Self>, AppError> {
        let user_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let settings = Arc::new(build_print_settings(config, &context.data_dir, &user_dir));
        let font_config = build_font_config(config, &context.data_dir, &user_dir);
        // 记录实际解析路径，便于现场排查随包字体未生效的问题。
        info!(
            configured = %config.fonts_dir_path,
            resolved = %font_config.fonts_dir.display(),
            "打印字体目录已解析"
        );
        let fonts = Arc::new(FontRegistry::discover(&font_config));
        let tasks = Arc::new(PrintTaskManager::new());
        let callback = Arc::new(PrintCallbackExecutor::new());
        // 队列与运行期共享同一 HTML 渲染端口实例（生产 WebView2，测试注入假实现）。
        let html: Arc<dyn HtmlRenderer> = Arc::clone(&ports.html);
        let pdfium_dir = settings.pdfium_dir.clone();
        let backends = RenderBackends::new(
            Arc::clone(&ports.raw),
            Arc::clone(&ports.doc),
            Arc::clone(&ports.bitmap),
            Arc::clone(&html),
            Arc::clone(&fonts),
            pdfium_dir.clone(),
        );
        let queue = Arc::new(PrintQueueService::new(
            backends,
            Arc::clone(&tasks),
            Arc::clone(&callback),
            Arc::clone(&settings),
            Arc::clone(&fonts),
            pdfium_dir.clone(),
            Arc::clone(&ports.catalog),
        ));
        let names = Arc::new(PrinterNameCache::new(Arc::clone(&ports.catalog)));
        let runtime = PrintRuntime {
            names,
            raw: Arc::clone(&ports.raw),
            doc: Arc::clone(&ports.doc),
            bitmap: Arc::clone(&ports.bitmap),
            queue: Arc::clone(&queue),
            settings: Arc::clone(&settings),
            fonts: Arc::clone(&fonts),
            tasks: Arc::clone(&tasks),
            callback: Arc::clone(&callback),
            html,
            pdfium_dir,
            com: Arc::new(WindowsComBackend::new()),
        };
        let dispatcher = Arc::new(build_dispatcher()?);
        let api_state = Arc::new(PrintApiState::new(
            Arc::new(DispatcherExecutor {
                dispatcher: Arc::clone(&dispatcher),
                runtime: runtime.clone(),
            }),
            Arc::new(TaskTablePort {
                tasks: Arc::clone(&tasks),
            }),
            ports.marker,
            Arc::new(|| Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()),
        ));
        Ok(Arc::new(Self {
            dispatcher,
            tasks,
            queue,
            callback,
            fonts,
            settings,
            api_state,
            runtime,
        }))
    }

    /// 停止打印队列并等待在途任务（最多 [`PRINT_SHUTDOWN_TIMEOUT`]），随后释放
    /// Provider 持有的进程级外部资源（如 BarTender 自动化单例）；可重复调用。
    pub fn shutdown(&self) {
        self.queue.shutdown(PRINT_SHUTDOWN_TIMEOUT);
        self.dispatcher.shutdown();
    }
}

/// 构造调度器并注册七类 Provider：OPTI_LABEL、BarTender、CodeSoft 与
/// ZPL/TSPL/EPL/ESC-POS。
///
/// BarTender/CodeSoft 经 `PrintRuntime.com`（Windows STA 后端）驱动外部自动化程序。
fn build_dispatcher() -> Result<PrintDispatcher, AppError> {
    let providers: Vec<Arc<dyn PrintProvider>> = vec![
        Arc::new(OptiLabelPrintProvider::new()),
        Arc::new(BartenderPrintProvider::new()),
        Arc::new(CodeSoftPrintProvider::new()),
        Arc::new(InstructionPrintProvider::zpl()),
        Arc::new(InstructionPrintProvider::tspl()),
        Arc::new(InstructionPrintProvider::epl()),
        Arc::new(InstructionPrintProvider::esc_pos()),
    ];
    PrintDispatcher::new(providers).map_err(AppError::internal)
}

/// 由打印配置与目录推导运行期设置。
///
/// 形参 `config`：打印模块配置；
/// 形参 `data_dir`：应用数据目录；
/// 形参 `user_dir`：当前工作目录（源 `user.dir`），PDF 输出根目录。
fn build_print_settings(config: &PrintConfig, data_dir: &Path, user_dir: &Path) -> PrintSettings {
    PrintSettings {
        print_dpi: config.print_dpi,
        default_render_mode: config.default_render_mode.clone(),
        default_content_to_pdf: config.default_content_to_pdf,
        default_template_format: config.default_template_format.clone(),
        default_text_to_outlines: config.default_text_to_outlines,
        default_embed_subset: config.default_embed_subset,
        user_dir: user_dir.to_path_buf(),
        // 原样保存配置值；实际解析在字体装配处完成（与源 new File(fontsDirPath) 分离）。
        fonts_dir_path: config.fonts_dir_path.clone(),
        pdfium_dir: resolve_pdfium_dir(data_dir, user_dir),
        multicolumn_print: config.multicolumn_print,
        datas_path: config.datas_path.clone(),
        // 源 `datasFileName` 可空；配置层以空串表示未配置。
        datas_file_name: (!config.datas_file_name.is_empty())
            .then(|| config.datas_file_name.clone()),
    }
}

/// 构造字体注册表配置。
///
/// 形参 `config`：打印模块配置；
/// 形参 `data_dir`：应用数据目录；
/// 形参 `user_dir`：当前工作目录。
fn build_font_config(config: &PrintConfig, data_dir: &Path, user_dir: &Path) -> FontConfig {
    FontConfig {
        fonts_dir: resolve_fonts_dir(&config.fonts_dir_path, data_dir, user_dir),
        fonts_default: config.fonts_default.clone(),
        fonts_optional: config.fonts_optional.clone(),
        use_ttf: config.fonts_use_ttf,
        system_font_dirs: SYSTEM_FONT_DIRS.iter().map(PathBuf::from).collect(),
    }
}

/// 解析字体目录：绝对路径原样使用；`data/` 前缀的相对路径优先相对数据目录，其余相对
/// 当前工作目录。
///
/// 形参 `configured`：配置中的字体目录文本；
/// 形参 `data_dir`：应用数据目录；
/// 形参 `user_dir`：当前工作目录。
fn resolve_fonts_dir(configured: &str, data_dir: &Path, user_dir: &Path) -> PathBuf {
    let configured_path = Path::new(configured);
    if configured_path.is_absolute() {
        return configured_path.to_path_buf();
    }
    // 源以 `user.dir` 解析相对路径；应用默认值 `data/fonts` 本质是数据目录下的 fonts，
    // 当数据目录存在时优先相对数据目录，保证工作目录与数据目录分离（测试/打包）时仍能
    // 命中随包字体；其他相对路径保持 user.dir 语义。
    let normalized = configured.replace('\\', "/");
    if let Some(rest) = normalized.strip_prefix("data/")
        && data_dir.is_dir()
    {
        return data_dir.join(rest);
    }
    user_dir.join(configured_path)
}

/// 解析 pdfium 目录：优先数据目录下的 `pdfium`，其次工作目录下的 `data/pdfium`。
///
/// 形参 `data_dir`：应用数据目录；
/// 形参 `user_dir`：当前工作目录。
fn resolve_pdfium_dir(data_dir: &Path, user_dir: &Path) -> Option<PathBuf> {
    let candidates = [
        data_dir.join("pdfium"),
        user_dir.join("data").join("pdfium"),
    ];
    candidates.into_iter().find(|candidate| candidate.is_dir())
}

/// 构造识别中心真实打印请求（对齐源 `PrinterTplService.print` 的字段映射）。
///
/// 形参 `template`：打印模板实体（引擎类型与模板内容）；
/// 形参 `printer`：目标打印机名称；
/// 形参 `print_data`：单行打印数据（键为模板变量名）；
/// 形参 `ocr_no`：关联识别号，可为 `None`。
///
/// OPTI_LABEL 的模板内容是 PrintPanel JSON，写入 `json_data`；其他引擎的内容是模板文件
/// 路径，写入 `temp_path`。数据行统一以字符串值承载。
pub fn build_print_request(
    template: &PrinterTpl,
    printer: &str,
    print_data: Vec<BTreeMap<String, String>>,
    ocr_no: Option<&str>,
) -> PrintRequest {
    let print_datas: Vec<PrintData> = print_data
        .into_iter()
        .map(|row| {
            row.into_iter()
                .map(|(key, value)| (key, Value::String(value)))
                .collect()
        })
        .collect();
    let mut request = PrintRequest {
        prt_tool_type: template.engine_type.map(PrtToolType::code),
        print_service_name: Some(printer.to_owned()),
        print_datas: Some(print_datas),
        ocr_no: ocr_no.map(str::to_owned),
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

/// 把打印引擎错误映射为桌面端应用错误：业务错误保留用户文案，系统错误转为内部错误。
///
/// 形参 `error`：打印引擎错误。
///
/// 业务错误码（2461 等）只在 REST/WebSocket 传输层使用；桌面端 toast 只展示消息，故统一
/// 收敛为 `BusinessError`，消息保持原样（与源 `e.getMessage()` 展示一致）。
pub fn map_print_error(error: PrintError) -> AppError {
    match error {
        PrintError::Business { message, .. } => {
            AppError::Business(BusinessCode::BusinessError, message)
        }
        PrintError::System(message) => AppError::Internal(message),
    }
}

/// 识别中心真实打印端口：组装 [`PrintRequest`] 并同步执行调度。
pub struct RealPrintPort {
    /// 打印调度器。
    dispatcher: Arc<PrintDispatcher>,
    /// 运行期端口与资源集合。
    runtime: PrintRuntime,
}

impl RealPrintPort {
    /// 创建真实打印端口。
    ///
    /// 形参 `dispatcher`：打印调度器；
    /// 形参 `runtime`：一次打印所需的运行期端口与资源集合。
    pub fn new(dispatcher: Arc<PrintDispatcher>, runtime: PrintRuntime) -> Self {
        Self {
            dispatcher,
            runtime,
        }
    }
}

impl PrintPort for RealPrintPort {
    /// 执行一次同步打印并返回结果文案（`打印成功` 或任务 ID）。
    ///
    /// 形参 `template`：打印模板实体；
    /// 形参 `printer`：目标打印机名称；
    /// 形参 `print_data`：单行打印数据；
    /// 形参 `ocr_no`：关联识别号。
    fn print(
        &self,
        template: &PrinterTpl,
        printer: &str,
        print_data: Vec<BTreeMap<String, String>>,
        ocr_no: Option<&str>,
    ) -> Result<String, AppError> {
        let mut request = build_print_request(template, printer, print_data, ocr_no);
        self.dispatcher
            .print(&mut request, &self.runtime)
            .map_err(map_print_error)
    }
}

/// 打印执行端口适配器：委托调度器与运行期资源集合。
struct DispatcherExecutor {
    /// 打印调度器。
    dispatcher: Arc<PrintDispatcher>,
    /// 运行期端口与资源集合。
    runtime: PrintRuntime,
}

impl PrintExecutor for DispatcherExecutor {
    /// 执行一次打印调度。
    ///
    /// 形参 `request`：已解析的打印请求。
    fn execute(&self, mut request: PrintRequest) -> Result<String, PrintError> {
        self.dispatcher.print(&mut request, &self.runtime)
    }

    /// 查询系统打印机名称列表（经名称缓存的 60 秒快照）。
    fn printer_names(&self) -> Vec<String> {
        self.dispatcher.get_print_names(&self.runtime)
    }
}

/// 打印任务状态端口适配器：委托任务表查询与状态广播。
struct TaskTablePort {
    /// 打印任务表。
    tasks: Arc<PrintTaskManager>,
}

impl PrintTaskPort for TaskTablePort {
    /// 查询任务状态快照。
    ///
    /// 形参 `task_id`：任务 ID。
    fn query(&self, task_id: &str) -> Option<PrintTaskResult> {
        self.tasks.query(task_id)
    }

    /// 订阅任务状态变更。
    fn subscribe(&self) -> Receiver<PrintTaskResult> {
        self.tasks.subscribe()
    }
}

/// 识别日志打印时间回写适配器：委托 [`OcrLogService::mark_printed`]。
struct LogPrintedMarker {
    /// 识别日志服务。
    logs: Arc<OcrLogService>,
}

impl PrintedMarker for LogPrintedMarker {
    /// 回写打印时间；服务内部已吞掉落库失败并告警，这里不向上传递错误。
    ///
    /// 形参 `ocr_no`：打印请求携带的非空识别号。
    fn mark_printed(&self, ocr_no: &str) {
        let _ = self.logs.mark_printed(ocr_no);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use ol_core::config;
    use ol_core::error::{AppError, BusinessCode};
    use ol_core::model::{PrinterTpl, PrtToolType};
    use ol_core::print::context::PdfPrintContext;
    use ol_core::print::dispatch::RawPrinterBackend;
    use ol_print::engine::{
        BitmapPrinterBackend, ContentSource, ContentValue, DocPrinterBackend, HtmlRenderer,
        PrintError, PrintJob, PrintPage, PrintPayload, PrintRequest, PrintTaskStatus,
        PrinterCatalog, RenderContentOwned, RenderMode, SyncReply,
    };
    use ol_server::PrintedMarker;
    use serde_json::Value;

    use super::{
        PrintPorts, PrintServices, build_font_config, build_print_request, build_print_settings,
        map_print_error, resolve_fonts_dir, resolve_pdfium_dir,
    };
    use crate::context::build_context;

    /// 测试临时目录序号，保证并行用例互不干扰。
    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// 创建本测试独占的临时目录。
    fn temp_dir(label: &str) -> PathBuf {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ol-app-print-services-{}-{sequence}-{label}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 删除测试临时目录；文件句柄可能延迟释放，短间隔重试。
    fn remove_temp_dir(dir: &Path) {
        for _ in 0..100 {
            if fs::remove_dir_all(dir).is_ok() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        fs::remove_dir_all(dir).unwrap();
    }

    /// 记录调用数据的假 RAW 后端。
    struct FakeRaw;

    impl RawPrinterBackend for FakeRaw {
        /// 记录发送不做事，总是成功。
        ///
        /// 形参 `_printer_name`：打印机名（忽略）；
        /// 形参 `_data`：指令字节（忽略）。
        fn send_raw(&self, _printer_name: &str, _data: &[u8]) -> Result<(), AppError> {
            Ok(())
        }
    }

    /// 假文档投递后端。
    struct FakeDoc;

    impl DocPrinterBackend for FakeDoc {
        /// 记录发送不做事，总是成功。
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

    /// 假位图后端。
    struct FakeBitmap;

    /// 记录调用的假 HTML 渲染器：PDF 返回固定字节，光栅化返回白底页面。
    #[derive(Default)]
    struct FakeHtml {
        /// PDF 渲染调用次数。
        pdf_calls: AtomicUsize,
    }

    impl HtmlRenderer for FakeHtml {
        /// 记录调用并返回固定 PDF 字节。
        ///
        /// 形参 `_html`：HTML 字节（忽略）。
        fn render_pdf(&self, _html: &[u8]) -> Result<Vec<u8>, PrintError> {
            self.pdf_calls.fetch_add(1, Ordering::Relaxed);
            Ok(b"%FAKE-HTML-PDF".to_vec())
        }

        /// 返回白底页面。
        ///
        /// 形参 `_html`：HTML 字节（忽略）；
        /// 形参 `width`：目标像素宽度；
        /// 形参 `height`：目标像素高度。
        fn rasterize_html(
            &self,
            _html: &[u8],
            width: u32,
            height: u32,
        ) -> Result<PrintPage, PrintError> {
            PrintPage::white(width, height)
        }
    }

    /// 记录投递数据的假文档后端。
    #[derive(Default)]
    struct RecordingDoc {
        /// 已投递的（数据类型, 文档字节）。
        hits: Mutex<Vec<(String, Vec<u8>)>>,
    }

    impl DocPrinterBackend for RecordingDoc {
        /// 记录投递内容并返回成功。
        ///
        /// 形参 `_printer`：打印机名（忽略）；
        /// 形参 `datatype`：数据类型；
        /// 形参 `bytes`：文档字节。
        fn send_document(
            &self,
            _printer: &str,
            datatype: &str,
            bytes: &[u8],
        ) -> Result<(), PrintError> {
            self.hits
                .lock()
                .unwrap()
                .push((datatype.to_owned(), bytes.to_vec()));
            Ok(())
        }
    }

    impl BitmapPrinterBackend for FakeBitmap {
        /// 空操作。
        ///
        /// 形参 `_printer`：打印机名（忽略）；
        /// 形参 `_pages`：位图页（忽略）；
        /// 形参 `_copies`：份数（忽略）。
        fn print_pages(
            &self,
            _printer: &str,
            _pages: &[PrintPage],
            _copies: u32,
        ) -> Result<(), PrintError> {
            Ok(())
        }

        /// 固定返回无 DPI 信息。
        ///
        /// 形参 `_printer`：打印机名（忽略）。
        fn printer_dpi(&self, _printer: &str) -> Option<u32> {
            None
        }
    }

    /// 固定名称列表的假打印机目录。
    struct FakeCatalog {
        /// 系统打印机名称。
        names: Vec<String>,
    }

    impl PrinterCatalog for FakeCatalog {
        /// 返回固定名称列表。
        fn list_printer_names(&self) -> Vec<String> {
            self.names.clone()
        }
    }

    /// 记录回写识别号的假回写端口。
    #[derive(Default)]
    struct RecordingMarker {
        /// 已回写的识别号。
        hits: Mutex<Vec<String>>,
    }

    impl PrintedMarker for RecordingMarker {
        /// 记录识别号。
        ///
        /// 形参 `ocr_no`：识别号。
        fn mark_printed(&self, ocr_no: &str) {
            self.hits.lock().unwrap().push(ocr_no.to_owned());
        }
    }

    /// 构造注入假端口的端口集合；返回集合与回写记录句柄。
    fn fake_ports() -> (PrintPorts, Arc<RecordingMarker>) {
        let marker = Arc::new(RecordingMarker::default());
        let ports = PrintPorts {
            raw: Arc::new(FakeRaw),
            doc: Arc::new(FakeDoc),
            bitmap: Arc::new(FakeBitmap),
            html: Arc::new(FakeHtml::default()),
            catalog: Arc::new(FakeCatalog {
                names: vec!["Printer-A".to_owned()],
            }),
            marker: marker.clone(),
        };
        (ports, marker)
    }

    /// 构造打印模板实体。
    ///
    /// 形参 `engine`：引擎类型；
    /// 形参 `content`：模板内容。
    fn printer_tpl(engine: Option<PrtToolType>, content: Option<&str>) -> PrinterTpl {
        PrinterTpl {
            id: 1,
            name: "模板A".to_owned(),
            engine_type: engine,
            paper_width: Some(60),
            paper_height: Some(40),
            template_content: content.map(str::to_owned),
            remark: None,
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        }
    }

    #[test]
    fn should_map_print_config_to_settings_and_font_config() {
        let dir = temp_dir("settings");
        let mut print_config = config::defaults().print;
        print_config.print_dpi = 600;
        print_config.default_render_mode = "bitmap".to_owned();
        print_config.default_content_to_pdf = false;
        print_config.default_template_format = "yaml".to_owned();
        print_config.default_text_to_outlines = true;
        print_config.default_embed_subset = true;
        print_config.fonts_use_ttf = false;
        print_config.fonts_default = "SimHei".to_owned();
        print_config.fonts_optional = "a.ttf, b.ttf".to_owned();
        print_config.fonts_dir_path = "data/fonts".to_owned();
        print_config.multicolumn_print = true;
        print_config.datas_path = "datas-out".to_owned();
        print_config.datas_file_name = "data.xls".to_owned();

        let settings = build_print_settings(&print_config, &dir, &dir);
        assert_eq!(settings.print_dpi, 600);
        assert_eq!(settings.default_render_mode, "bitmap");
        assert!(!settings.default_content_to_pdf);
        assert_eq!(settings.default_template_format, "yaml");
        assert!(settings.default_text_to_outlines);
        assert!(settings.default_embed_subset);
        assert_eq!(settings.user_dir, dir);
        assert_eq!(settings.fonts_dir_path, "data/fonts");
        assert_eq!(settings.pdfium_dir, None);
        assert!(settings.multicolumn_print);
        assert_eq!(settings.datas_path, "datas-out");
        assert_eq!(settings.datas_file_name.as_deref(), Some("data.xls"));

        // 配置层以空串表示未配置文件名的多列数据源；运行期映射为 None（源 null 语义）。
        print_config.datas_file_name = String::new();
        let empty_name = build_print_settings(&print_config, &dir, &dir);
        assert_eq!(empty_name.datas_file_name, None);

        // data/ 前缀相对路径在数据目录存在时解析到数据目录。
        let font_config = build_font_config(&print_config, &dir, Path::new("C:/cwd"));
        assert_eq!(font_config.fonts_dir, dir.join("fonts"));
        assert_eq!(font_config.fonts_default, "SimHei");
        assert_eq!(font_config.fonts_optional, "a.ttf, b.ttf");
        assert!(!font_config.use_ttf);
        assert_eq!(
            font_config.system_font_dirs,
            vec![PathBuf::from(r"C:\Windows\Fonts")]
        );

        remove_temp_dir(&dir);
    }

    #[test]
    fn should_resolve_fonts_and_pdfium_directories() {
        let dir = temp_dir("paths");
        let cwd = dir.join("cwd");
        fs::create_dir_all(&cwd).unwrap();
        let absolute = dir.join("fonts-abs");

        // 绝对路径原样使用；其他相对路径按当前工作目录解析。
        assert_eq!(
            resolve_fonts_dir(&absolute.display().to_string(), &dir, &cwd),
            absolute
        );
        assert_eq!(resolve_fonts_dir("fonts", &dir, &cwd), cwd.join("fonts"));
        // data/ 前缀且数据目录存在 → 数据目录；数据目录缺失时回退工作目录。
        assert_eq!(
            resolve_fonts_dir("data/fonts", &dir, &cwd),
            dir.join("fonts")
        );
        assert_eq!(
            resolve_fonts_dir("data\\fonts", &dir, &cwd),
            dir.join("fonts")
        );
        let missing = dir.join("missing-data");
        assert_eq!(
            resolve_fonts_dir("data/fonts", &missing, &cwd),
            cwd.join("data").join("fonts")
        );

        // pdfium：数据目录优先，其次工作目录下的 data/pdfium，均缺失返回 None。
        assert_eq!(resolve_pdfium_dir(&dir, &cwd), None);
        let cwd_pdfium = cwd.join("data").join("pdfium");
        fs::create_dir_all(&cwd_pdfium).unwrap();
        assert_eq!(resolve_pdfium_dir(&dir, &cwd), Some(cwd_pdfium));
        let data_pdfium = dir.join("pdfium");
        fs::create_dir_all(&data_pdfium).unwrap();
        assert_eq!(resolve_pdfium_dir(&dir, &cwd), Some(data_pdfium));

        remove_temp_dir(&dir);
    }

    #[test]
    fn should_build_print_services_with_config() {
        let dir = temp_dir("assembly");
        let mut print_config = config::defaults().print;
        print_config.print_dpi = 400;
        print_config.fonts_dir_path = dir.join("fonts").display().to_string();
        print_config.fonts_default = String::new();
        let context = build_context(config::defaults(), dir.clone(), "test-fp".to_owned()).unwrap();
        let (ports, marker) = fake_ports();

        let services = PrintServices::build_with_ports(&context, &print_config, ports).unwrap();
        assert_eq!(services.settings.print_dpi, 400);

        // 七类 Provider 已注册：1..=7 均不返回 2461（空请求在各自参数校验处失败）。
        for code in [1, 2, 3, 4, 5, 6, 7] {
            let mut request = PrintRequest {
                prt_tool_type: Some(code),
                ..PrintRequest::default()
            };
            let error = services
                .dispatcher
                .print(&mut request, &services.runtime)
                .expect_err("空请求在注册类型上应失败但不应是 2461");
            assert_ne!(error.code(), 2461, "类型 {code} 应已注册提供者: {error}");
        }

        // HTTP 适配器：打印机列表取目录快照，任务表初始为空，时间戳为毫秒 ISO-8601。
        assert_eq!(
            services.api_state.executor.printer_names(),
            vec!["Printer-A".to_owned()]
        );
        assert_eq!(services.api_state.tasks.query("missing"), None);
        let now = (services.api_state.now)();
        assert_eq!(now.len(), 24, "时间戳应为毫秒精度 ISO-8601: {now}");
        assert!(now.ends_with('Z'), "时间戳应以 Z 结尾: {now}");
        assert_eq!(&now[10..11], "T", "日期与时间应以 T 分隔: {now}");
        // 回写端口委托：调用即记录识别号。
        services.api_state.marker.mark_printed("OCR-9");
        assert_eq!(marker.hits.lock().unwrap().as_slice(), ["OCR-9"]);

        // 停机可重复调用，且队列拒绝新任务。
        services.shutdown();
        services.shutdown();

        drop(services);
        drop(context);
        remove_temp_dir(&dir);
    }

    #[test]
    fn should_route_html_printing_through_injected_renderer() {
        let dir = temp_dir("html-route");
        let mut print_config = config::defaults().print;
        print_config.fonts_dir_path = dir.join("fonts").display().to_string();
        print_config.fonts_default = String::new();
        let context = build_context(config::defaults(), dir.clone(), "test-fp".to_owned()).unwrap();
        let doc = Arc::new(RecordingDoc::default());
        let html = Arc::new(FakeHtml::default());
        let ports = PrintPorts {
            raw: Arc::new(FakeRaw),
            doc: Arc::clone(&doc) as Arc<dyn DocPrinterBackend>,
            bitmap: Arc::new(FakeBitmap),
            html: Arc::clone(&html) as Arc<dyn HtmlRenderer>,
            catalog: Arc::new(FakeCatalog {
                names: vec!["Printer-A".to_owned()],
            }),
            marker: Arc::new(RecordingMarker::default()),
        };
        let services = PrintServices::build_with_ports(&context, &print_config, ports).unwrap();

        // 运行期端口与装配共享同一注入实例。
        assert_eq!(
            services
                .runtime
                .html
                .render_pdf(b"<p>x</p>")
                .expect("假 HTML 渲染应成功"),
            b"%FAKE-HTML-PDF"
        );
        assert_eq!(html.pdf_calls.load(Ordering::Relaxed), 1);

        // HTML + contentToPdf=true：队列先经注入的 HTML 端口转 PDF，再经文档后端投递；
        // 不再出现 P3c 占位文案「HTML 渲染尚未接入」。
        let job = PrintJob {
            task_id: services.tasks.submit(),
            printer: "Printer-A".to_owned(),
            payload: PrintPayload::Render(RenderContentOwned::Bytes(
                "<p>你好</p>".as_bytes().to_vec(),
            )),
            source: ContentSource::Html,
            render_mode: RenderMode::Raw,
            content_to_pdf: true,
            template_format: None,
            ctx: PdfPrintContext::create_default(),
            pdf_path: dir.join("html-route.pdf"),
            callback_url: None,
            reply: Some(SyncReply::new()),
        };
        let handle = services
            .queue
            .enqueue(job)
            .expect("HTML 打印任务入队应成功");
        let result = handle
            .wait_result(Duration::from_secs(5))
            .expect("HTML 打印应完成");
        assert_eq!(
            result.status,
            PrintTaskStatus::Success,
            "{}",
            result.result_msg.unwrap_or_default()
        );
        assert_eq!(
            html.pdf_calls.load(Ordering::Relaxed),
            2,
            "队列应使用注入的 HTML 端口"
        );
        {
            let hits = doc.hits.lock().unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].0, "RAW");
            assert_eq!(hits[0].1, b"%FAKE-HTML-PDF");
        }

        services.shutdown();
        drop(services);
        drop(context);
        remove_temp_dir(&dir);
    }

    #[test]
    fn should_build_real_print_request_for_optilabel_and_other_engines() {
        let mut row = BTreeMap::new();
        row.insert("lotno".to_owned(), "LOT-1".to_owned());
        row.insert("qty".to_owned(), "10".to_owned());

        // OPTI_LABEL：模板内容写入 jsonData，不设置 tempPath。
        let optilabel = printer_tpl(Some(PrtToolType::OptiLabel), Some("{\"label\":1}"));
        let request = build_print_request(&optilabel, "Zebra", vec![row.clone()], Some("OCR-1"));
        assert_eq!(request.prt_tool_type, Some(1));
        assert_eq!(request.print_service_name.as_deref(), Some("Zebra"));
        assert_eq!(request.ocr_no.as_deref(), Some("OCR-1"));
        assert_eq!(
            request.json_data,
            Some(ContentValue::Text("{\"label\":1}".to_owned()))
        );
        assert_eq!(request.temp_path, None);
        let rows = request.print_datas.as_ref().expect("应写入打印数据");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get("lotno").and_then(Value::as_str), Some("LOT-1"));
        assert_eq!(rows[0].get("qty").and_then(Value::as_str), Some("10"));

        // 指令引擎：模板内容写入 tempPath，不设置 jsonData。
        let zpl = printer_tpl(Some(PrtToolType::Zpl), Some("C:/templates/a.zpl"));
        let request = build_print_request(&zpl, "Zebra", vec![row], None);
        assert_eq!(request.prt_tool_type, Some(4));
        assert_eq!(request.temp_path.as_deref(), Some("C:/templates/a.zpl"));
        assert_eq!(request.json_data, None);
        assert_eq!(request.ocr_no, None);

        // 引擎缺失（库中枚举名非法）：prtToolType 留空，由调度器返回 4001。
        let broken = printer_tpl(None, Some("C:/templates/a.zpl"));
        let request = build_print_request(&broken, "Zebra", Vec::new(), None);
        assert_eq!(request.prt_tool_type, None);
        assert_eq!(request.temp_path.as_deref(), Some("C:/templates/a.zpl"));
        assert_eq!(request.print_datas, Some(Vec::new()));
    }

    #[test]
    fn should_map_print_error_to_app_error() {
        // 业务错误保留消息，统一收敛为 BusinessError（桌面端不展示打印错误码）。
        assert_eq!(
            map_print_error(PrintError::business(
                2461,
                "打印工具类型[2]未找到对应的打印提供者"
            )),
            AppError::Business(
                BusinessCode::BusinessError,
                "打印工具类型[2]未找到对应的打印提供者".to_owned()
            )
        );
        assert_eq!(
            map_print_error(PrintError::system("打印机服务不存在: X")),
            AppError::Internal("打印机服务不存在: X".to_owned())
        );
    }
}
