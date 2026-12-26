//! 渲染策略矩阵与策略路由验收测试。
//!
//! 覆盖 `(ContentSource, RenderMode, content_to_pdf)` 全部 120 组合的支持性判定、
//! 不支持组合的 2462 业务错误文案、自绘式「支持但未注册」组合的系统错误，以及经
//! 假后端验证策略路由、页面尺寸、份数与文档 datatype 的传递。

use std::env;
use std::path::PathBuf;
use std::process;
use std::sync::Arc;
use std::sync::Mutex;

use ol_core::error::AppError;
use ol_core::print::context::PdfPrintContext;
use ol_core::print::dispatch::RawPrinterBackend;
use ol_core::print::model::PrintPanel;
use ol_print::engine::{
    BitmapPrinterBackend, ContentSource, DocPrinterBackend, HtmlRenderer, PrintError, PrintPage,
    RenderBackends, RenderContent, RenderMode, RenderRequest, resolve_strategy,
};
use ol_print::fonts::{FontConfig, FontRegistry};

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

/// 不记录任何调用的原始指令后端占位。
struct NoopRaw;

impl RawPrinterBackend for NoopRaw {
    fn send_raw(&self, _printer_name: &str, _data: &[u8]) -> Result<(), AppError> {
        Ok(())
    }
}

/// 一次位图打印调用摘要。
#[derive(Debug, Clone)]
struct BitmapCall {
    /// 目标打印机名。
    printer: String,
    /// 逐页像素尺寸。
    pages: Vec<(u32, u32)>,
    /// 打印份数。
    copies: u32,
}

/// 记录位图打印调用的假后端。
struct RecordingBitmap {
    /// 已记录的调用序列。
    calls: Mutex<Vec<BitmapCall>>,
    /// 查询打印机 DPI 时返回的值。
    dpi: Option<u32>,
}

impl RecordingBitmap {
    /// 创建指定 DPI 返回值的假后端。
    ///
    /// 形参 `dpi`：`printer_dpi` 的返回值。
    fn new(dpi: Option<u32>) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            dpi,
        }
    }

    /// 取出已记录的调用序列。
    fn calls(&self) -> Vec<BitmapCall> {
        self.calls.lock().expect("测试锁不应毒化").clone()
    }
}

impl BitmapPrinterBackend for RecordingBitmap {
    fn print_pages(
        &self,
        printer: &str,
        pages: &[PrintPage],
        copies: u32,
    ) -> Result<(), PrintError> {
        self.calls.lock().expect("测试锁不应毒化").push(BitmapCall {
            printer: printer.to_owned(),
            pages: pages
                .iter()
                .map(|page| (page.width_px, page.height_px))
                .collect(),
            copies,
        });
        Ok(())
    }

    fn printer_dpi(&self, _printer: &str) -> Option<u32> {
        self.dpi
    }
}

/// 一次文档投递调用。
#[derive(Debug, Clone)]
struct DocCall {
    /// 目标打印机名。
    printer: String,
    /// 投递 datatype。
    datatype: String,
    /// 投递字节。
    bytes: Vec<u8>,
}

/// 记录文档投递调用的假后端。
struct RecordingDoc {
    /// 已记录的调用序列。
    calls: Mutex<Vec<DocCall>>,
}

impl RecordingDoc {
    /// 创建空记录后端。
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
        }
    }

    /// 取出已记录的调用序列。
    fn calls(&self) -> Vec<DocCall> {
        self.calls.lock().expect("测试锁不应毒化").clone()
    }
}

impl DocPrinterBackend for RecordingDoc {
    fn send_document(&self, printer: &str, datatype: &str, bytes: &[u8]) -> Result<(), PrintError> {
        self.calls.lock().expect("测试锁不应毒化").push(DocCall {
            printer: printer.to_owned(),
            datatype: datatype.to_owned(),
            bytes: bytes.to_vec(),
        });
        Ok(())
    }
}

/// 记录 HTML 光栅化调用的假渲染器。
struct RecordingHtml {
    /// 已记录的（HTML 字节，宽，高）序列。
    calls: Mutex<Vec<(Vec<u8>, u32, u32)>>,
}

impl RecordingHtml {
    /// 创建空记录渲染器。
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
        }
    }

    /// 取出已记录的调用序列。
    fn calls(&self) -> Vec<(Vec<u8>, u32, u32)> {
        self.calls.lock().expect("测试锁不应毒化").clone()
    }
}

impl HtmlRenderer for RecordingHtml {
    fn render_pdf(&self, _html: &[u8]) -> Result<Vec<u8>, PrintError> {
        Ok(b"%PDF-1.4".to_vec())
    }

    fn rasterize_html(
        &self,
        html: &[u8],
        width: u32,
        height: u32,
    ) -> Result<PrintPage, PrintError> {
        self.calls
            .lock()
            .expect("测试锁不应毒化")
            .push((html.to_vec(), width, height));
        PrintPage::white(width, height)
    }
}

/// 组装含假后端的渲染后端集合。
///
/// 形参 `bitmap`：位图打印假后端；
/// 形参 `doc`：文档投递假后端；
/// 形参 `html`：HTML 假渲染器；
/// 形参 `pdfium_dir`：pdfium 目录。
fn backends(
    bitmap: Arc<RecordingBitmap>,
    doc: Arc<RecordingDoc>,
    html: Arc<RecordingHtml>,
    pdfium_dir: Option<PathBuf>,
) -> RenderBackends {
    RenderBackends::new(
        Arc::new(NoopRaw),
        doc,
        bitmap,
        html,
        Arc::new(FontRegistry::discover(&FontConfig::default())),
        pdfium_dir,
    )
}

/// 按支持矩阵规则判断组合是否受支持。
///
/// 形参 `source`：内容来源；
/// 形参 `mode`：渲染模式；
/// 形参 `content_to_pdf`：是否先转 PDF。
fn expected_supported(source: ContentSource, mode: RenderMode, content_to_pdf: bool) -> bool {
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

/// 判断自绘式组合是否已注册策略。
///
/// 形参 `source`：内容来源；
/// 形参 `content_to_pdf`：是否先转 PDF。
fn expected_self_drawn_registered(source: ContentSource, content_to_pdf: bool) -> bool {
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
fn should_match_render_strategy_matrix_for_all_combinations() {
    for source in SOURCES {
        for mode in MODES {
            for content_to_pdf in [false, true] {
                let result = resolve_strategy(source, mode, content_to_pdf);
                if !expected_supported(source, mode, content_to_pdf) {
                    let error = result.err().expect("不支持组合应返回错误");
                    assert_eq!(
                        error,
                        PrintError::Business {
                            code: 2462,
                            message: format!(
                                "内容{}不支持渲染模式{}",
                                source.as_str(),
                                mode.as_str()
                            ),
                        },
                        "不支持组合 {source:?}/{mode:?}/{content_to_pdf} 的错误文案"
                    );
                } else if mode.is_self_drawn()
                    && !expected_self_drawn_registered(source, content_to_pdf)
                {
                    let error = result.err().expect("支持但未注册组合应返回系统错误");
                    assert!(matches!(error, PrintError::System(_)));
                    assert_eq!(
                        error.message(),
                        format!("渲染策略待实现: source={source}, mode={mode}")
                    );
                } else {
                    assert!(
                        result.is_ok(),
                        "支持组合 {source:?}/{mode:?}/{content_to_pdf} 应解析成功"
                    );
                }
            }
        }
    }
}

#[test]
fn should_report_unsupported_render_with_2462_business_error() {
    let cases = [
        (
            ContentSource::Pdf,
            RenderMode::Image,
            false,
            "内容PDF不支持渲染模式IMAGE",
        ),
        (
            ContentSource::Html,
            RenderMode::TextPlain,
            false,
            "内容HTML不支持渲染模式TEXT_PLAIN",
        ),
        (
            ContentSource::Template,
            RenderMode::TextPlain,
            true,
            "内容TEMPLATE不支持渲染模式TEXT_PLAIN",
        ),
        (
            ContentSource::Svg,
            RenderMode::Pdf,
            false,
            "内容SVG不支持渲染模式PDF",
        ),
        (
            ContentSource::Text,
            RenderMode::TextHtml,
            false,
            "内容TEXT不支持渲染模式TEXT_HTML",
        ),
        (
            ContentSource::Image,
            RenderMode::Pdf,
            true,
            "内容IMAGE不支持渲染模式PDF",
        ),
    ];
    for (source, mode, content_to_pdf, expected) in cases {
        let error = resolve_strategy(source, mode, content_to_pdf)
            .err()
            .expect("组合应不支持");
        assert_eq!(
            error,
            PrintError::Business {
                code: 2462,
                message: expected.to_owned(),
            }
        );
        assert_eq!(error.code(), 2462);
        assert_eq!(error.message(), expected);
    }
}

#[test]
fn should_route_strategies_to_backends_with_pages_copies_and_datatypes() {
    let bitmap = Arc::new(RecordingBitmap::new(Some(150)));
    let doc = Arc::new(RecordingDoc::new());
    let html = Arc::new(RecordingHtml::new());
    let backends = backends(bitmap.clone(), doc.clone(), html.clone(), None);
    let mut ctx = PdfPrintContext::create_default();
    ctx.copies = 2;

    // TEXT 自绘式：ctx.dpi=0 回退 72 → A4 595×842 像素，份数 2。
    let strategy =
        resolve_strategy(ContentSource::Text, RenderMode::Vector, false).expect("TEXT 自绘策略");
    strategy
        .render(
            &RenderRequest {
                source: ContentSource::Text,
                mode: RenderMode::Vector,
                content_to_pdf: false,
                content: RenderContent::Bytes(b"hello"),
                ctx: &ctx,
            },
            "Printer-A",
            &backends,
        )
        .expect("文本渲染应成功");

    // TEMPLATE(false) 自绘式：ctx.dpi=0 用打印机 DPI 150 → 1240×1754 像素。
    let panel = PrintPanel::default();
    let strategy =
        resolve_strategy(ContentSource::Template, RenderMode::Bitmap, false).expect("模板自绘策略");
    strategy
        .render(
            &RenderRequest {
                source: ContentSource::Template,
                mode: RenderMode::Bitmap,
                content_to_pdf: false,
                content: RenderContent::Panel(&panel),
                ctx: &ctx,
            },
            "Printer-B",
            &backends,
        )
        .expect("模板自绘渲染应成功");

    // HTML(false) 自绘式：经 HtmlRenderer::rasterize_html，页面 595×842。
    let strategy = resolve_strategy(ContentSource::Html, RenderMode::VectorDraw, false)
        .expect("HTML 自绘策略");
    strategy
        .render(
            &RenderRequest {
                source: ContentSource::Html,
                mode: RenderMode::VectorDraw,
                content_to_pdf: false,
                content: RenderContent::Bytes(b"<p>x</p>"),
                ctx: &ctx,
            },
            "Printer-C",
            &backends,
        )
        .expect("HTML 自绘渲染应成功");

    // 文档投递：PDF→RAW、HTML(false)→HTML、IMAGE(PNG)→PNG。
    let strategy =
        resolve_strategy(ContentSource::Pdf, RenderMode::Raw, false).expect("PDF RAW 策略");
    strategy
        .render(
            &RenderRequest {
                source: ContentSource::Pdf,
                mode: RenderMode::Raw,
                content_to_pdf: false,
                content: RenderContent::Bytes(b"%PDF-1.4"),
                ctx: &ctx,
            },
            "Printer-D",
            &backends,
        )
        .expect("PDF RAW 投递应成功");
    let strategy =
        resolve_strategy(ContentSource::Html, RenderMode::TextHtml, false).expect("HTML 投递策略");
    strategy
        .render(
            &RenderRequest {
                source: ContentSource::Html,
                mode: RenderMode::TextHtml,
                content_to_pdf: false,
                content: RenderContent::Bytes(b"<p>x</p>"),
                ctx: &ctx,
            },
            "Printer-D",
            &backends,
        )
        .expect("HTML 投递应成功");
    let strategy =
        resolve_strategy(ContentSource::Image, RenderMode::Image, false).expect("图片投递策略");
    strategy
        .render(
            &RenderRequest {
                source: ContentSource::Image,
                mode: RenderMode::Image,
                content_to_pdf: false,
                content: RenderContent::Bytes(&[0x89, 0x50, 0x4E, 0x47, 0x0D]),
                ctx: &ctx,
            },
            "Printer-D",
            &backends,
        )
        .expect("图片投递应成功");

    let bitmap_calls = bitmap.calls();
    assert_eq!(bitmap_calls.len(), 3);
    assert_eq!(bitmap_calls[0].printer, "Printer-A");
    assert_eq!(bitmap_calls[0].pages, vec![(595, 842)]);
    assert_eq!(bitmap_calls[0].copies, 2);
    assert_eq!(bitmap_calls[1].printer, "Printer-B");
    assert_eq!(bitmap_calls[1].pages, vec![(1240, 1754)]);
    assert_eq!(bitmap_calls[1].copies, 2);
    assert_eq!(bitmap_calls[2].printer, "Printer-C");
    assert_eq!(bitmap_calls[2].pages, vec![(595, 842)]);
    assert_eq!(bitmap_calls[2].copies, 2);

    let html_calls = html.calls();
    assert_eq!(
        html_calls,
        vec![(b"<p>x</p>".to_vec(), 595, 842)],
        "HTML 渲染器应收到原始字节与 A4 像素尺寸"
    );

    let doc_calls = doc.calls();
    assert_eq!(doc_calls.len(), 3);
    assert_eq!(doc_calls[0].printer, "Printer-D");
    assert_eq!(doc_calls[0].datatype, "RAW");
    assert_eq!(doc_calls[0].bytes, b"%PDF-1.4");
    assert_eq!(doc_calls[1].datatype, "HTML");
    assert_eq!(doc_calls[1].bytes, b"<p>x</p>");
    assert_eq!(doc_calls[2].datatype, "PNG");
    assert_eq!(doc_calls[2].bytes, vec![0x89, 0x50, 0x4E, 0x47, 0x0D]);
}

#[test]
fn should_clamp_zero_copies_to_one() {
    let bitmap = Arc::new(RecordingBitmap::new(None));
    let doc = Arc::new(RecordingDoc::new());
    let html = Arc::new(RecordingHtml::new());
    let backends = backends(bitmap.clone(), doc, html, None);
    let mut ctx = PdfPrintContext::create_default();
    ctx.copies = 0;

    let strategy =
        resolve_strategy(ContentSource::Text, RenderMode::Vector, false).expect("TEXT 策略");
    strategy
        .render(
            &RenderRequest {
                source: ContentSource::Text,
                mode: RenderMode::Vector,
                content_to_pdf: false,
                content: RenderContent::Bytes(b"hello"),
                ctx: &ctx,
            },
            "Printer",
            &backends,
        )
        .expect("渲染应成功");
    assert_eq!(bitmap.calls()[0].copies, 1, "copies=0 应兜底为 1");
}

#[test]
fn should_return_system_error_containing_missing_pdfium_message() {
    let bitmap = Arc::new(RecordingBitmap::new(None));
    let doc = Arc::new(RecordingDoc::new());
    let html = Arc::new(RecordingHtml::new());
    // 不存在的 pdfium 目录：确保错误来自动态库查找而非 PDF 解析。
    let missing_dir = env::temp_dir().join(format!(
        "ol-print-strategy-missing-pdfium-{}-not-created",
        process::id()
    ));
    let backends = backends(bitmap, doc, html, Some(missing_dir));
    let ctx = PdfPrintContext::create_default();
    let strategy =
        resolve_strategy(ContentSource::Pdf, RenderMode::Vector, false).expect("PDF 自绘策略");
    let error = strategy
        .render(
            &RenderRequest {
                source: ContentSource::Pdf,
                mode: RenderMode::Vector,
                content_to_pdf: false,
                content: RenderContent::Bytes(b"%PDF-1.4"),
                ctx: &ctx,
            },
            "Printer",
            &backends,
        )
        .expect_err("缺少 pdfium 应返回系统错误");
    assert!(matches!(error, PrintError::System(_)));
    assert!(
        error.message().contains("pdfium 动态库未找到"),
        "错误文案应包含 pdfium 缺失提示: {}",
        error.message()
    );
}
