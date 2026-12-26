//! 渲染策略矩阵与策略执行入口。
//!
//! 核心逻辑：对齐源 `RenderStrategyResolver` 的三元组路由规则——自绘式（`VECTOR`/`BITMAP`/
//! `VECTOR_DRAW`）所有来源视为支持，文档投递式按来源与 `contentToPdf` 限定模式集合；
//! 不支持组合返回 2462 业务错误，支持但未注册的组合返回系统错误。策略实现按内容来源拆分
//! 子模块，所有自绘式最终渲染为 [`PrintPage`] 列表交给 [`BitmapPrinterBackend`]，文档投递式
//! 经 [`DocPrinterBackend`] 按 datatype 发送原始字节。
//!
//! 设计意图：策略无状态且只依赖端口 trait，后端（GDI 位图 / Winspool 文档 / HTML 渲染器 /
//! 字体注册表 / pdfium 目录）经 [`RenderBackends`] 注入，测试可替换为内存假后端。

pub mod doc_delivery;
pub mod html;
pub mod image;
pub mod panel_graphics;
pub mod pdf;
pub mod svg;
pub mod text;

use std::path::PathBuf;
use std::sync::Arc;

use ol_core::error::AppError;
use ol_core::print::context::PdfPrintContext;
use ol_core::print::dispatch::RawPrinterBackend;
use ol_core::print::model::PrintPanel;

use crate::engine::backend::MAX_PAGE_PIXELS;
use crate::engine::backend::{BitmapPrinterBackend, DocPrinterBackend, HtmlRenderer, PrintPage};
use crate::engine::error::{CODE_UNSUPPORTED_RENDER, PrintError};
use crate::engine::request::{ContentSource, RenderMode};
use crate::fonts::FontRegistry;

pub use doc_delivery::DocDeliveryStrategy;
pub use html::HtmlGraphicsStrategy;
pub use image::ImageRenderStrategy;
pub use panel_graphics::PrintPanelGraphicsStrategy;
pub use pdf::PdfRenderStrategy;
pub use svg::SvgRenderStrategy;
pub use text::TextRenderStrategy;

/// A4 页面宽度（pt，源 Graphics 策略常量取整值 595）。
pub(crate) const A4_WIDTH_PT: f32 = 595.0;
/// A4 页面高度（pt，源 Graphics 策略常量取整值 842）。
pub(crate) const A4_HEIGHT_PT: f32 = 842.0;
/// 每英寸点数：pt 与像素换算基准。
pub(crate) const POINTS_PER_INCH: f32 = 72.0;
/// 自绘式 Graphics 策略在上下文与打印机均未给出 DPI 时的兜底值。
pub(crate) const DEFAULT_GRAPHICS_DPI: f32 = 300.0;
/// PDF 策略在上下文与打印机均未给出 DPI 时的兜底值（源 BITMAP 路径兜底 72）。
pub(crate) const DEFAULT_PDF_DPI: f32 = 72.0;

/// 渲染请求：封装一次渲染打印的全部输入。
#[derive(Debug, Clone, Copy)]
pub struct RenderRequest<'a> {
    /// 内容来源。
    pub source: ContentSource,
    /// 渲染模式。
    pub mode: RenderMode,
    /// 是否先将内容转为 PDF。
    pub content_to_pdf: bool,
    /// 具体内容：自绘式模板为 `Panel`，其余为原始字节。
    pub content: RenderContent<'a>,
    /// 打印渲染上下文（DPI/方向/份数等）。
    pub ctx: &'a PdfPrintContext,
}

/// 渲染内容：模板面板或原始字节。
#[derive(Debug, Clone, Copy)]
pub enum RenderContent<'a> {
    /// 原始字节内容（PDF/HTML/TEXT/IMAGE/SVG 或模板原字节）。
    Bytes(&'a [u8]),
    /// 已解码的打印模板面板。
    Panel(&'a PrintPanel),
}

/// 策略可用的全部后端与资源。
#[derive(Clone)]
pub struct RenderBackends {
    /// 原始指令发送后端（P3a 指令链复用）。
    pub raw: Arc<dyn RawPrinterBackend>,
    /// 文档投递式打印后端。
    pub doc: Arc<dyn DocPrinterBackend>,
    /// 位图打印后端（自绘式统一出口）。
    pub bitmap: Arc<dyn BitmapPrinterBackend>,
    /// HTML 渲染端口（P3c 占位，P5 注入 WebView2 实现）。
    pub html: Arc<dyn HtmlRenderer>,
    /// 字体注册表（模板自绘排版与纯文本策略使用）。
    pub fonts: Arc<FontRegistry>,
    /// pdfium 动态库目录；`None` 按平台默认库名从系统搜索路径加载。
    pub pdfium_dir: Option<PathBuf>,
}

impl RenderBackends {
    /// 组装渲染后端集合。
    ///
    /// 形参 `raw`：原始指令发送后端；
    /// 形参 `doc`：文档投递式打印后端；
    /// 形参 `bitmap`：位图打印后端；
    /// 形参 `html`：HTML 渲染端口；
    /// 形参 `fonts`：字体注册表；
    /// 形参 `pdfium_dir`：pdfium 动态库目录。
    pub fn new(
        raw: Arc<dyn RawPrinterBackend>,
        doc: Arc<dyn DocPrinterBackend>,
        bitmap: Arc<dyn BitmapPrinterBackend>,
        html: Arc<dyn HtmlRenderer>,
        fonts: Arc<FontRegistry>,
        pdfium_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            raw,
            doc,
            bitmap,
            html,
            fonts,
            pdfium_dir,
        }
    }
}

/// 渲染策略：统一不同内容来源与渲染模式的打印执行入口。
pub trait RenderStrategy: Send + Sync {
    /// 执行渲染与打印。
    ///
    /// 形参 `request`：渲染请求（来源、模式、内容与上下文）；
    /// 形参 `printer`：目标打印机名；
    /// 形参 `backends`：策略可用的后端与资源。
    fn render(
        &self,
        request: &RenderRequest<'_>,
        printer: &str,
        backends: &RenderBackends,
    ) -> Result<(), PrintError>;
}

/// 解析渲染策略：按 `(source, mode, content_to_pdf)` 静态匹配源策略注册矩阵。
///
/// 形参 `source`：内容来源；
/// 形参 `mode`：渲染模式；
/// 形参 `content_to_pdf`：是否先将内容转为 PDF。
///
/// 返回：匹配到的策略；不支持组合返回 2462 业务错误，支持但未注册的组合返回系统错误。
pub fn resolve_strategy(
    source: ContentSource,
    mode: RenderMode,
    content_to_pdf: bool,
) -> Result<Arc<dyn RenderStrategy>, PrintError> {
    if mode.is_self_drawn() {
        return resolve_self_drawn(source, mode, content_to_pdf);
    }
    if is_supported_doc_delivery(source, mode, content_to_pdf) {
        Ok(Arc::new(DocDeliveryStrategy))
    } else {
        Err(PrintError::business(
            CODE_UNSUPPORTED_RENDER,
            format!("内容{}不支持渲染模式{}", source.as_str(), mode.as_str()),
        ))
    }
}

/// 解析自绘式策略；支持但未注册的组合返回系统错误。
///
/// 形参 `source`：内容来源；
/// 形参 `mode`：自绘式渲染模式；
/// 形参 `content_to_pdf`：是否先将内容转为 PDF。
fn resolve_self_drawn(
    source: ContentSource,
    mode: RenderMode,
    content_to_pdf: bool,
) -> Result<Arc<dyn RenderStrategy>, PrintError> {
    match (source, content_to_pdf) {
        (ContentSource::Pdf, false)
        | (ContentSource::Template, true)
        | (ContentSource::Html, true) => Ok(Arc::new(PdfRenderStrategy)),
        (ContentSource::Template, false) => Ok(Arc::new(PrintPanelGraphicsStrategy)),
        (ContentSource::Html, false) => Ok(Arc::new(HtmlGraphicsStrategy)),
        (ContentSource::Text, false) => Ok(Arc::new(TextRenderStrategy)),
        (ContentSource::Image, false) => Ok(Arc::new(ImageRenderStrategy)),
        (ContentSource::Svg, false) => Ok(Arc::new(SvgRenderStrategy)),
        _ => Err(PrintError::system(format!(
            "渲染策略待实现: source={source}, mode={mode}"
        ))),
    }
}

/// 判断文档投递式组合是否在支持矩阵内。
///
/// 形参 `source`：内容来源；
/// 形参 `mode`：文档投递式渲染模式；
/// 形参 `content_to_pdf`：是否先将内容转为 PDF。
fn is_supported_doc_delivery(
    source: ContentSource,
    mode: RenderMode,
    content_to_pdf: bool,
) -> bool {
    match source {
        ContentSource::Pdf => matches!(
            mode,
            RenderMode::Raw | RenderMode::Pdf | RenderMode::Postscript | RenderMode::Pcl
        ),
        ContentSource::Template => {
            if content_to_pdf {
                matches!(
                    mode,
                    RenderMode::Raw | RenderMode::Pdf | RenderMode::Postscript | RenderMode::Pcl
                )
            } else {
                matches!(mode, RenderMode::Raw | RenderMode::Image)
            }
        }
        ContentSource::Html => {
            if content_to_pdf {
                matches!(
                    mode,
                    RenderMode::Raw | RenderMode::Pdf | RenderMode::Postscript | RenderMode::Pcl
                )
            } else {
                matches!(mode, RenderMode::Raw | RenderMode::TextHtml)
            }
        }
        ContentSource::Text => matches!(mode, RenderMode::Raw | RenderMode::TextPlain),
        ContentSource::Image => matches!(mode, RenderMode::Raw | RenderMode::Image),
        ContentSource::Svg => mode == RenderMode::Raw,
    }
}

/// 计算实际打印份数：对齐源 `Copies(Math.max(1, copies))`。
///
/// 形参 `ctx`：打印渲染上下文。
pub(crate) fn copies(ctx: &PdfPrintContext) -> u32 {
    ctx.copies.max(1) as u32
}

/// 返回有限且为正的 DPI；0、负数与非有限值返回 `None`。
///
/// 形参 `dpi`：待判定的 DPI。
pub(crate) fn positive_dpi(dpi: f32) -> Option<f32> {
    (dpi.is_finite() && dpi > 0.0).then_some(dpi)
}

/// 取上下文 DPI；无效或未指定时回退 `fallback`。
///
/// 形参 `ctx`：打印渲染上下文；
/// 形参 `fallback`：兜底 DPI。
pub(crate) fn ctx_dpi(ctx: &PdfPrintContext, fallback: f32) -> f32 {
    positive_dpi(ctx.dpi).unwrap_or(fallback)
}

/// 取打印机 DPI；查询失败或返回 0 时回退 `fallback`。
///
/// 形参 `backends`：渲染后端集合；
/// 形参 `printer`：目标打印机名；
/// 形参 `fallback`：兜底 DPI。
pub(crate) fn printer_dpi(backends: &RenderBackends, printer: &str, fallback: f32) -> f32 {
    backends
        .bitmap
        .printer_dpi(printer)
        .filter(|&dpi| dpi > 0)
        .map_or(fallback, |dpi| dpi as f32)
}

/// 计算 A4 页面像素尺寸：`round(595×dpi/72)` × `round(842×dpi/72)`，校验像素上限。
///
/// 形参 `dpi`：目标 DPI，必须有限且为正。
pub(crate) fn a4_pixels(dpi: f32) -> Result<(u32, u32), PrintError> {
    if !dpi.is_finite() || dpi <= 0.0 {
        return Err(PrintError::system(format!("打印 DPI 非法: {dpi}")));
    }
    let scale = f64::from(dpi) / f64::from(POINTS_PER_INCH);
    let width = (f64::from(A4_WIDTH_PT) * scale).round();
    let height = (f64::from(A4_HEIGHT_PT) * scale).round();
    let max = f64::from(u32::MAX);
    if !(1.0..=max).contains(&width) || !(1.0..=max).contains(&height) {
        return Err(PrintError::system(format!(
            "页面像素尺寸超出范围: {width}×{height}"
        )));
    }
    let pixels = width as u64 * height as u64;
    if pixels > MAX_PAGE_PIXELS {
        return Err(PrintError::system(format!(
            "页面像素数量过大: {width}×{height}（上限 {MAX_PAGE_PIXELS}）"
        )));
    }
    Ok((width as u32, height as u32))
}

/// 把内部错误转为打印系统错误，保留底层诊断文案。
///
/// 形参 `error`：底层错误。
pub(crate) fn map_app_error(error: AppError) -> PrintError {
    PrintError::System(error.to_string())
}

/// 要求请求内容为原始字节；模板面板输入返回系统错误。
///
/// 形参 `content`：请求内容；
/// 形参 `strategy`：策略名称（用于错误文案）。
pub(crate) fn require_bytes<'a>(
    content: RenderContent<'a>,
    strategy: &str,
) -> Result<&'a [u8], PrintError> {
    match content {
        RenderContent::Bytes(bytes) => Ok(bytes),
        RenderContent::Panel(_) => Err(PrintError::system(format!(
            "{strategy} 要求 content 为 byte[]，实际为 PrintPanel"
        ))),
    }
}

/// 要求请求内容为模板面板；原始字节输入返回系统错误。
///
/// 形参 `content`：请求内容；
/// 形参 `strategy`：策略名称（用于错误文案）。
pub(crate) fn require_panel<'a>(
    content: RenderContent<'a>,
    strategy: &str,
) -> Result<&'a PrintPanel, PrintError> {
    match content {
        RenderContent::Panel(panel) => Ok(panel),
        RenderContent::Bytes(_) => Err(PrintError::system(format!(
            "{strategy} 要求 content 为 PrintPanel，实际为 byte[]"
        ))),
    }
}

/// 要求渲染模式为自绘式；文档投递式返回系统错误。
///
/// 形参 `strategy`：策略名称（用于错误文案）；
/// 形参 `mode`：请求的渲染模式。
pub(crate) fn ensure_self_drawn(strategy: &str, mode: RenderMode) -> Result<(), PrintError> {
    if mode.is_self_drawn() {
        Ok(())
    } else {
        Err(PrintError::system(format!(
            "{strategy} 不支持渲染模式: {mode}"
        )))
    }
}

/// 把页面列表按上下文份数交给位图后端打印。
///
/// 形参 `backends`：渲染后端集合；
/// 形参 `printer`：目标打印机名；
/// 形参 `pages`：待打印位图页；
/// 形参 `ctx`：打印渲染上下文（提供份数）。
pub(crate) fn print_pages(
    backends: &RenderBackends,
    printer: &str,
    pages: &[PrintPage],
    ctx: &PdfPrintContext,
) -> Result<(), PrintError> {
    backends.bitmap.print_pages(printer, pages, copies(ctx))
}

/// 策略单元测试共享的假后端与字体构造工具。
#[cfg(test)]
pub(crate) mod test_support {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::Mutex;

    use ol_core::error::AppError;
    use ol_core::print::dispatch::RawPrinterBackend;

    use super::RenderBackends;
    use crate::engine::backend::{
        BitmapPrintJob, BitmapPrinterBackend, DocPrinterBackend, HtmlRenderer, PrintPage,
    };
    use crate::engine::error::PrintError;
    use crate::fonts::FontRegistry;
    use crate::fonts::test_support::{TempDir, config, copy_font, windows_font};

    /// 一次位图打印调用的记录。
    #[derive(Debug, Clone)]
    pub(crate) struct BitmapRecord {
        /// 目标打印机名。
        pub printer: String,
        /// 打印的页面列表。
        pub pages: Vec<PrintPage>,
        /// 打印份数。
        pub copies: u32,
    }

    /// 一次流式打印作业的记录。
    #[derive(Debug, Clone)]
    pub(crate) struct StreamRecord {
        /// 目标打印机名。
        pub printer: String,
        /// 作业内按调用顺序提交的页面（多份时为各份依次提交）。
        pub pages: Vec<PrintPage>,
        /// 是否调用了 `finish`。
        pub finished: bool,
    }

    /// 记录位图打印调用的假后端。
    pub(crate) struct FakeBitmap {
        /// 已记录的调用。
        pub records: Mutex<Vec<BitmapRecord>>,
        /// `printer_dpi` 的返回值。
        pub dpi: Option<u32>,
        /// 是否声明支持流式打印。
        pub streaming: bool,
        /// 流式作业记录（共享给作业对象写入）。
        pub stream_records: Arc<Mutex<Vec<StreamRecord>>>,
    }

    impl FakeBitmap {
        /// 创建指定 DPI 返回值的假后端（默认不支持流式打印）。
        ///
        /// 形参 `dpi`：`printer_dpi` 的返回值。
        pub(crate) fn new(dpi: Option<u32>) -> Self {
            Self {
                records: Mutex::new(Vec::new()),
                dpi,
                streaming: false,
                stream_records: Arc::new(Mutex::new(Vec::new())),
            }
        }

        /// 切换为支持流式打印的假后端。
        pub(crate) fn with_streaming(self) -> Self {
            Self {
                streaming: true,
                ..self
            }
        }

        /// 取出全部打印记录。
        pub(crate) fn records(&self) -> Vec<BitmapRecord> {
            self.records.lock().expect("测试锁不应毒化").clone()
        }

        /// 取出唯一一次打印记录的页面列表。
        pub(crate) fn pages(&self) -> Vec<PrintPage> {
            let records = self.records();
            assert_eq!(records.len(), 1, "应恰好有一次位图打印调用");
            records[0].pages.clone()
        }

        /// 取出全部流式作业记录。
        pub(crate) fn stream_records(&self) -> Vec<StreamRecord> {
            self.stream_records.lock().expect("测试锁不应毒化").clone()
        }
    }

    /// 记录页面与 finish 状态的假流式作业。
    struct FakePrintJob {
        /// 共享的作业记录。
        records: Arc<Mutex<Vec<StreamRecord>>>,
        /// 本作业在记录表中的下标。
        index: usize,
    }

    impl FakePrintJob {
        /// 取得本作业的记录并执行修改。
        ///
        /// 形参 `f`：对记录执行的修改。
        fn with_record<R>(&self, f: impl FnOnce(&mut StreamRecord) -> R) -> R {
            let mut records = self.records.lock().expect("测试锁不应毒化");
            let record = records.get_mut(self.index).expect("作业记录应存在");
            f(record)
        }
    }

    impl BitmapPrintJob for FakePrintJob {
        /// 记录一页。
        ///
        /// 形参 `page`：待打印位图页。
        fn print_page(&mut self, page: PrintPage) -> Result<(), PrintError> {
            self.with_record(|record| record.pages.push(page));
            Ok(())
        }

        /// 标记作业完成。
        fn finish(&mut self) -> Result<(), PrintError> {
            self.with_record(|record| record.finished = true);
            Ok(())
        }
    }

    impl BitmapPrinterBackend for FakeBitmap {
        /// 记录打印参数并返回成功。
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
                    pages: pages.to_vec(),
                    copies,
                });
            Ok(())
        }

        /// 返回构造时指定的流式支持能力。
        fn supports_streaming(&self) -> bool {
            self.streaming
        }

        /// 为支持流式的假后端创建记录作业；否则返回默认错误。
        fn begin_print_job(&self, printer: &str) -> Result<Box<dyn BitmapPrintJob>, PrintError> {
            if !self.streaming {
                return Err(PrintError::system(format!(
                    "位图后端不支持流式打印: {printer}"
                )));
            }
            let index = {
                let mut records = self.stream_records.lock().expect("测试锁不应毒化");
                records.push(StreamRecord {
                    printer: printer.to_owned(),
                    pages: Vec::new(),
                    finished: false,
                });
                records.len() - 1
            };
            Ok(Box::new(FakePrintJob {
                records: Arc::clone(&self.stream_records),
                index,
            }))
        }

        /// 返回构造时指定的 DPI。
        fn printer_dpi(&self, _printer: &str) -> Option<u32> {
            self.dpi
        }
    }

    /// 一次文档投递调用的记录。
    #[derive(Debug, Clone)]
    pub(crate) struct DocRecord {
        /// 目标打印机名。
        pub printer: String,
        /// 投递 datatype。
        pub datatype: String,
        /// 投递字节。
        pub bytes: Vec<u8>,
    }

    /// 记录文档投递调用的假后端。
    pub(crate) struct FakeDoc {
        /// 已记录的调用。
        pub records: Mutex<Vec<DocRecord>>,
        /// 注入的投递失败错误。
        pub failure: Option<PrintError>,
    }

    impl FakeDoc {
        /// 创建恒成功的记录后端。
        pub(crate) fn new() -> Self {
            Self {
                records: Mutex::new(Vec::new()),
                failure: None,
            }
        }

        /// 创建返回指定错误的记录后端。
        ///
        /// 形参 `error`：投递时返回的错误。
        pub(crate) fn failing(error: PrintError) -> Self {
            Self {
                records: Mutex::new(Vec::new()),
                failure: Some(error),
            }
        }

        /// 取出全部投递记录。
        pub(crate) fn records(&self) -> Vec<DocRecord> {
            self.records.lock().expect("测试锁不应毒化").clone()
        }
    }

    impl DocPrinterBackend for FakeDoc {
        /// 记录投递参数；配置了失败错误时返回该错误。
        fn send_document(
            &self,
            printer: &str,
            datatype: &str,
            bytes: &[u8],
        ) -> Result<(), PrintError> {
            if let Some(error) = &self.failure {
                return Err(error.clone());
            }
            self.records
                .lock()
                .expect("测试锁不应毒化")
                .push(DocRecord {
                    printer: printer.to_owned(),
                    datatype: datatype.to_owned(),
                    bytes: bytes.to_vec(),
                });
            Ok(())
        }
    }

    /// 记录 HTML 光栅化调用的假渲染器。
    pub(crate) struct FakeHtml {
        /// 已记录的（HTML 字节，宽，高）序列。
        pub records: Mutex<Vec<(Vec<u8>, u32, u32)>>,
        /// 注入的失败错误。
        pub failure: Option<PrintError>,
    }

    impl FakeHtml {
        /// 创建恒成功的假渲染器。
        pub(crate) fn new() -> Self {
            Self {
                records: Mutex::new(Vec::new()),
                failure: None,
            }
        }

        /// 创建返回指定错误的假渲染器。
        ///
        /// 形参 `error`：渲染时返回的错误。
        pub(crate) fn failing(error: PrintError) -> Self {
            Self {
                records: Mutex::new(Vec::new()),
                failure: Some(error),
            }
        }

        /// 取出全部光栅化记录。
        pub(crate) fn records(&self) -> Vec<(Vec<u8>, u32, u32)> {
            self.records.lock().expect("测试锁不应毒化").clone()
        }
    }

    impl HtmlRenderer for FakeHtml {
        /// 返回固定 PDF 字节或注入的错误。
        fn render_pdf(&self, _html: &[u8]) -> Result<Vec<u8>, PrintError> {
            match &self.failure {
                Some(error) => Err(error.clone()),
                None => Ok(b"%PDF-1.4".to_vec()),
            }
        }

        /// 记录调用并返回白底页面，或返回注入的错误。
        fn rasterize_html(
            &self,
            html: &[u8],
            width: u32,
            height: u32,
        ) -> Result<PrintPage, PrintError> {
            if let Some(error) = &self.failure {
                return Err(error.clone());
            }
            self.records
                .lock()
                .expect("测试锁不应毒化")
                .push((html.to_vec(), width, height));
            PrintPage::white(width, height)
        }
    }

    /// 不记录任何调用的原始指令后端占位。
    pub(crate) struct NoopRaw;

    impl RawPrinterBackend for NoopRaw {
        /// 恒返回成功。
        fn send_raw(&self, _printer_name: &str, _data: &[u8]) -> Result<(), AppError> {
            Ok(())
        }
    }

    /// 组装含假后端的渲染后端集合。
    ///
    /// 形参 `bitmap`：位图打印假后端；
    /// 形参 `doc`：文档投递假后端；
    /// 形参 `html`：HTML 假渲染器；
    /// 形参 `fonts`：字体注册表；
    /// 形参 `pdfium_dir`：pdfium 目录。
    pub(crate) fn backends(
        bitmap: Arc<FakeBitmap>,
        doc: Arc<FakeDoc>,
        html: Arc<FakeHtml>,
        fonts: FontRegistry,
        pdfium_dir: Option<PathBuf>,
    ) -> RenderBackends {
        RenderBackends::new(
            Arc::new(NoopRaw),
            doc,
            bitmap,
            html,
            Arc::new(fonts),
            pdfium_dir,
        )
    }

    /// 构造空字体注册表（无本地字体、无系统回退）。
    ///
    /// 形参 `label`：临时目录名后缀。
    pub(crate) fn empty_fonts(label: &str) -> FontRegistry {
        let dir = TempDir::new(label);
        FontRegistry::discover(&config(dir.path()))
    }

    /// 构造仅含 Arial 的字体注册表；本机缺少 arial.ttf 时返回 `None`。
    pub(crate) fn arial_fonts(label: &str) -> Option<FontRegistry> {
        let arial = windows_font("arial.ttf")?;
        let dir = TempDir::new(label);
        copy_font(&arial, &dir.path().join("arial.ttf"));
        Some(FontRegistry::discover(&config(dir.path())))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        A4_HEIGHT_PT, A4_WIDTH_PT, a4_pixels, copies, ctx_dpi, positive_dpi, resolve_strategy,
    };
    use crate::engine::error::PrintError;
    use crate::engine::request::{ContentSource, RenderMode};
    use ol_core::print::context::PdfPrintContext;

    /// 全部内容来源。
    const SOURCES: [ContentSource; 6] = [
        ContentSource::Template,
        ContentSource::Pdf,
        ContentSource::Html,
        ContentSource::Text,
        ContentSource::Image,
        ContentSource::Svg,
    ];
    /// 全部渲染模式。
    const MODES: [RenderMode; 10] = [
        RenderMode::Vector,
        RenderMode::Bitmap,
        RenderMode::VectorDraw,
        RenderMode::Raw,
        RenderMode::Pdf,
        RenderMode::Postscript,
        RenderMode::Pcl,
        RenderMode::TextPlain,
        RenderMode::TextHtml,
        RenderMode::Image,
    ];

    /// 期望支持性：自绘式全支持，文档投递式按矩阵。
    fn supported(source: ContentSource, mode: RenderMode, content_to_pdf: bool) -> bool {
        if mode.is_self_drawn() {
            return true;
        }
        match source {
            ContentSource::Pdf => matches!(
                mode,
                RenderMode::Raw | RenderMode::Pdf | RenderMode::Postscript | RenderMode::Pcl
            ),
            ContentSource::Template => {
                if content_to_pdf {
                    matches!(
                        mode,
                        RenderMode::Raw
                            | RenderMode::Pdf
                            | RenderMode::Postscript
                            | RenderMode::Pcl
                    )
                } else {
                    matches!(mode, RenderMode::Raw | RenderMode::Image)
                }
            }
            ContentSource::Html => {
                if content_to_pdf {
                    matches!(
                        mode,
                        RenderMode::Raw
                            | RenderMode::Pdf
                            | RenderMode::Postscript
                            | RenderMode::Pcl
                    )
                } else {
                    matches!(mode, RenderMode::Raw | RenderMode::TextHtml)
                }
            }
            ContentSource::Text => matches!(mode, RenderMode::Raw | RenderMode::TextPlain),
            ContentSource::Image => matches!(mode, RenderMode::Raw | RenderMode::Image),
            ContentSource::Svg => mode == RenderMode::Raw,
        }
    }

    /// 期望自绘式已注册组合。
    fn self_drawn_registered(source: ContentSource, content_to_pdf: bool) -> bool {
        matches!(
            (source, content_to_pdf),
            (ContentSource::Pdf, false)
                | (ContentSource::Template, true)
                | (ContentSource::Html, true)
                | (ContentSource::Template, false)
                | (ContentSource::Html, false)
                | (ContentSource::Text, false)
                | (ContentSource::Image, false)
                | (ContentSource::Svg, false)
        )
    }

    #[test]
    fn should_resolve_all_matrix_combinations_like_source_resolver() {
        for source in SOURCES {
            for mode in MODES {
                for content_to_pdf in [false, true] {
                    let result = resolve_strategy(source, mode, content_to_pdf);
                    if !supported(source, mode, content_to_pdf) {
                        assert_eq!(
                            result.err().expect("不支持组合应报错"),
                            PrintError::Business {
                                code: 2462,
                                message: format!(
                                    "内容{}不支持渲染模式{}",
                                    source.as_str(),
                                    mode.as_str()
                                ),
                            }
                        );
                    } else if mode.is_self_drawn() && !self_drawn_registered(source, content_to_pdf)
                    {
                        let error = result.err().expect("支持但未注册应报错");
                        assert!(matches!(error, PrintError::System(_)));
                        assert_eq!(
                            error.message(),
                            format!("渲染策略待实现: source={source}, mode={mode}")
                        );
                    } else {
                        assert!(result.is_ok(), "{source:?}/{mode:?}/{content_to_pdf}");
                    }
                }
            }
        }
    }

    #[test]
    fn should_compute_a4_pixels_and_clamp_copies() {
        assert_eq!(a4_pixels(72.0).expect("72 DPI"), (595, 842));
        assert_eq!(a4_pixels(96.0).expect("96 DPI"), (793, 1123));
        assert_eq!(a4_pixels(150.0).expect("150 DPI"), (1240, 1754));
        assert_eq!(a4_pixels(300.0).expect("300 DPI"), (2479, 3508));
        assert!(a4_pixels(0.0).is_err());
        assert!(a4_pixels(-1.0).is_err());
        assert!(a4_pixels(f32::NAN).is_err());
        assert!(a4_pixels(1_000_000.0).is_err());

        let mut ctx = PdfPrintContext::create_default();
        assert_eq!(copies(&ctx), 1);
        ctx.copies = 3;
        assert_eq!(copies(&ctx), 3);
        ctx.copies = 0;
        assert_eq!(copies(&ctx), 1);

        assert_eq!(positive_dpi(144.0), Some(144.0));
        assert_eq!(positive_dpi(0.0), None);
        assert_eq!(positive_dpi(f32::NAN), None);
        assert_eq!(ctx_dpi(&ctx, 72.0), 72.0);
        ctx.dpi = 203.0;
        assert_eq!(ctx_dpi(&ctx, 72.0), 203.0);
        // 常量与源 Graphics 策略一致。
        assert_eq!(A4_WIDTH_PT, 595.0);
        assert_eq!(A4_HEIGHT_PT, 842.0);
    }
}
