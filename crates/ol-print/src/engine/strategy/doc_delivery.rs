//! 文档投递式渲染策略。
//!
//! 核心逻辑：对齐源 `DocDeliveryStrategy`——原始文档字节按渲染模式映射为 Winspool
//! datatype 后直接投递：`RAW`、`PDF`、`POSTSCRIPT`、`PCL`、`TEXT`（纯文本）、`HTML`
//! （HTML 文本），以及 IMAGE 模式按图片魔数细分的 `PNG`/`JPEG`/`GIF`（未知回退 `RAW`）。
//! IMAGE 模式的 TIFF（LE/BE 双魔数）先转码为 PNG 再以 `PNG` datatype 投递。
//!
//! 差异：源经 `javax.print` 的 `DocFlavor` 投递（POSTSCRIPT 使用 `INPUT_STREAM`），Rust
//! 统一经 Winspool `StartDocPrinterW` 的 `pDatatype` 发送字节；TIFF 转码由 image crate
//! 完成（源为 ImageIO）。差异登记 parity。

use std::io::Cursor;

use image::ImageFormat;
use image::load_from_memory_with_format;

use crate::engine::error::PrintError;
use crate::engine::request::RenderMode;
use crate::engine::strategy::{RenderBackends, RenderContent, RenderRequest, RenderStrategy};

/// 内容不是字节时源抛出的系统异常文案。
const BYTES_REQUIRED_MESSAGE: &str = "文档投递式需要字节内容";

/// PNG 魔数前 4 字节：89 50 4E 47。
const PNG_MAGIC: [u8; 4] = [0x89, 0x50, 0x4E, 0x47];
/// JPEG 魔数前 2 字节：FF D8。
const JPEG_MAGIC: [u8; 2] = [0xFF, 0xD8];
/// GIF 魔数前 3 字节：47 49 46（"GIF"）。
const GIF_MAGIC: [u8; 3] = [0x47, 0x49, 0x46];
/// TIFF Little-Endian 魔数：49 49 2A 00（II*\0）。
const TIFF_LE_MAGIC: [u8; 4] = [0x49, 0x49, 0x2A, 0x00];
/// TIFF Big-Endian 魔数：4D 4D 00 2A（MM\0*）。
const TIFF_BE_MAGIC: [u8; 4] = [0x4D, 0x4D, 0x00, 0x2A];

/// 文档投递式渲染策略（无状态）。
pub struct DocDeliveryStrategy;

impl RenderStrategy for DocDeliveryStrategy {
    /// 按模式选择 datatype 并投递字节；IMAGE+TIFF 先转码为 PNG。
    ///
    /// 形参 `request`：渲染请求，内容必须为字节；
    /// 形参 `printer`：目标打印机名；
    /// 形参 `backends`：渲染后端集合（文档投递后端）。
    fn render(
        &self,
        request: &RenderRequest<'_>,
        printer: &str,
        backends: &RenderBackends,
    ) -> Result<(), PrintError> {
        let bytes = match request.content {
            RenderContent::Bytes(bytes) => bytes,
            RenderContent::Panel(_) => {
                return Err(PrintError::system(BYTES_REQUIRED_MESSAGE));
            }
        };
        // IMAGE 模式且 TIFF：javax.print 无原生 TIFF DocFlavor，转码为 PNG 后投递。
        if request.mode == RenderMode::Image && is_tiff(bytes) {
            let png = transcode_tiff_to_png(bytes)?;
            return backends.doc.send_document(printer, "PNG", &png);
        }
        let datatype = datatype_for(request.mode, bytes);
        backends.doc.send_document(printer, datatype, bytes)
    }
}

/// 按渲染模式与图片魔数选择 datatype。
///
/// 形参 `mode`：渲染模式；
/// 形参 `bytes`：内容字节（IMAGE 模式用于魔数判定）。
fn datatype_for(mode: RenderMode, bytes: &[u8]) -> &'static str {
    match mode {
        RenderMode::Raw => "RAW",
        RenderMode::Pdf => "PDF",
        RenderMode::Postscript => "POSTSCRIPT",
        RenderMode::Pcl => "PCL",
        RenderMode::TextPlain => "TEXT",
        RenderMode::TextHtml => "HTML",
        RenderMode::Image => {
            if bytes.starts_with(&PNG_MAGIC) {
                "PNG"
            } else if bytes.starts_with(&JPEG_MAGIC) {
                "JPEG"
            } else if bytes.starts_with(&GIF_MAGIC) {
                "GIF"
            } else {
                // 无法识别的图片格式回退 AUTOSENSE（Winspool RAW）。
                "RAW"
            }
        }
        // 自绘式模式不应进入文档投递策略；按源 resolveFlavor 默认分支回退 RAW。
        RenderMode::Vector | RenderMode::Bitmap | RenderMode::VectorDraw => "RAW",
    }
}

/// 判断字节是否为 TIFF 图片（LE/BE 双魔数）。
///
/// 形参 `bytes`：待检测字节。
fn is_tiff(bytes: &[u8]) -> bool {
    bytes.starts_with(&TIFF_LE_MAGIC) || bytes.starts_with(&TIFF_BE_MAGIC)
}

/// 把 TIFF 字节转码为 PNG 字节。
///
/// 形参 `bytes`：TIFF 图片字节。
fn transcode_tiff_to_png(bytes: &[u8]) -> Result<Vec<u8>, PrintError> {
    let image = load_from_memory_with_format(bytes, ImageFormat::Tiff).map_err(|error| {
        PrintError::system(format!("TIFF 转码失败：无法解码图片字节（{error}）"))
    })?;
    let mut png = Vec::new();
    image
        .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
        .map_err(|error| {
            PrintError::system(format!("TIFF 转码失败：无可用 PNG 写入器（{error}）"))
        })?;
    Ok(png)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::Arc;

    use image::{GenericImageView, ImageFormat, Rgb, RgbImage, load_from_memory};
    use ol_core::print::context::PdfPrintContext;
    use ol_core::print::model::PrintPanel;

    use super::{DocDeliveryStrategy, TIFF_BE_MAGIC, TIFF_LE_MAGIC, datatype_for, is_tiff};
    use crate::engine::error::PrintError;
    use crate::engine::request::{ContentSource, RenderMode};
    use crate::engine::strategy::test_support::{
        FakeBitmap, FakeDoc, FakeHtml, backends, empty_fonts,
    };
    use crate::engine::strategy::{RenderContent, RenderRequest, RenderStrategy};

    /// 构造测试用渲染请求。
    ///
    /// 形参 `mode`：渲染模式；
    /// 形参 `content`：请求内容；
    /// 形参 `ctx`：打印上下文。
    fn request<'a>(
        mode: RenderMode,
        content: RenderContent<'a>,
        ctx: &'a PdfPrintContext,
    ) -> RenderRequest<'a> {
        RenderRequest {
            source: ContentSource::Pdf,
            mode,
            content_to_pdf: false,
            content,
            ctx,
        }
    }

    /// 编码 2×1 纯红 TIFF（Little-Endian）。
    fn red_tiff() -> Vec<u8> {
        let image = RgbImage::from_pixel(2, 1, Rgb([220, 30, 40]));
        let mut cursor = Cursor::new(Vec::new());
        image
            .write_to(&mut cursor, ImageFormat::Tiff)
            .expect("测试 TIFF 应编码成功");
        cursor.into_inner()
    }

    #[test]
    fn should_map_datatypes_by_mode_and_image_magic() {
        let cases = [
            (RenderMode::Raw, b"abc".as_slice(), "RAW"),
            (RenderMode::Pdf, b"%PDF".as_slice(), "PDF"),
            (RenderMode::Postscript, b"%!PS".as_slice(), "POSTSCRIPT"),
            (RenderMode::Pcl, b"\x1bE".as_slice(), "PCL"),
            (RenderMode::TextPlain, b"text".as_slice(), "TEXT"),
            (RenderMode::TextHtml, b"<p>".as_slice(), "HTML"),
            (
                RenderMode::Image,
                [0x89, 0x50, 0x4E, 0x47, 0x0D].as_slice(),
                "PNG",
            ),
            (RenderMode::Image, [0xFF, 0xD8, 0xFF].as_slice(), "JPEG"),
            (RenderMode::Image, b"GIF89a".as_slice(), "GIF"),
            (RenderMode::Image, b"unknown".as_slice(), "RAW"),
            // 自绘式模式不应到达该策略，按 AUTOSENSE 回退 RAW。
            (RenderMode::Vector, b"x".as_slice(), "RAW"),
        ];
        for (mode, bytes, expected) in cases {
            assert_eq!(datatype_for(mode, bytes), expected, "模式 {mode:?}");
        }

        assert!(is_tiff(&TIFF_LE_MAGIC));
        assert!(is_tiff(&TIFF_BE_MAGIC));
        assert!(!is_tiff(&[0x49, 0x49, 0x2A]));
        assert!(!is_tiff(b"II"));
    }

    #[test]
    fn should_transcode_tiff_to_png_and_send_png_datatype() {
        let tiff = red_tiff();
        assert_eq!(&tiff[..4], &TIFF_LE_MAGIC, "image crate 应写 LE TIFF");
        let ctx = PdfPrintContext::create_default();
        let doc = Arc::new(FakeDoc::new());
        let set = backends(
            Arc::new(FakeBitmap::new(None)),
            doc.clone(),
            Arc::new(FakeHtml::new()),
            empty_fonts("doc-tiff"),
            None,
        );
        DocDeliveryStrategy
            .render(
                &request(RenderMode::Image, RenderContent::Bytes(&tiff), &ctx),
                "Printer-Doc",
                &set,
            )
            .expect("TIFF 投递应成功");
        let records = doc.records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].printer, "Printer-Doc");
        assert_eq!(records[0].datatype, "PNG");
        assert!(
            records[0].bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47]),
            "转码结果应为 PNG 字节"
        );
        let decoded = load_from_memory(&records[0].bytes).expect("PNG 转码结果应可解码");
        assert_eq!(decoded.dimensions(), (2, 1));
        let pixel = decoded.to_rgba8().get_pixel(0, 0).0;
        assert_eq!([pixel[0], pixel[1], pixel[2]], [220, 30, 40]);

        // 非法 TIFF（魔数正确但数据损坏）返回含「TIFF 转码失败」的系统错误。
        let broken_tiff = [TIFF_LE_MAGIC.as_slice(), b"garbage"].concat();
        let error = DocDeliveryStrategy
            .render(
                &request(RenderMode::Image, RenderContent::Bytes(&broken_tiff), &ctx),
                "Printer-Doc",
                &set,
            )
            .expect_err("损坏 TIFF 应报错");
        assert!(matches!(error, PrintError::System(_)));
        assert!(
            error.message().starts_with("TIFF 转码失败："),
            "错误文案应使用源全角冒号前缀: {}",
            error.message()
        );
    }

    #[test]
    fn should_send_document_bytes_without_transcoding_for_non_tiff() {
        let ctx = PdfPrintContext::create_default();
        let doc = Arc::new(FakeDoc::new());
        let set = backends(
            Arc::new(FakeBitmap::new(None)),
            doc.clone(),
            Arc::new(FakeHtml::new()),
            empty_fonts("doc-raw"),
            None,
        );
        DocDeliveryStrategy
            .render(
                &request(RenderMode::Raw, RenderContent::Bytes(b"^XA^XZ"), &ctx),
                "Printer-Doc",
                &set,
            )
            .expect("RAW 投递应成功");
        assert_eq!(doc.records()[0].datatype, "RAW");
        assert_eq!(doc.records()[0].bytes, b"^XA^XZ");
    }

    #[test]
    fn should_reject_panel_content_and_propagate_backend_error() {
        let ctx = PdfPrintContext::create_default();
        let panel = PrintPanel::default();
        let set = backends(
            Arc::new(FakeBitmap::new(None)),
            Arc::new(FakeDoc::new()),
            Arc::new(FakeHtml::new()),
            empty_fonts("doc-errors"),
            None,
        );
        let error = DocDeliveryStrategy
            .render(
                &request(RenderMode::Raw, RenderContent::Panel(&panel), &ctx),
                "P",
                &set,
            )
            .expect_err("Panel 内容应被拒绝");
        assert_eq!(
            error,
            PrintError::System("文档投递式需要字节内容".to_owned())
        );

        let injected = PrintError::System("写入打印机失败: 1722（打印机: P）".to_owned());
        let failing = backends(
            Arc::new(FakeBitmap::new(None)),
            Arc::new(FakeDoc::failing(injected.clone())),
            Arc::new(FakeHtml::new()),
            empty_fonts("doc-backend-error"),
            None,
        );
        let error = DocDeliveryStrategy
            .render(
                &request(RenderMode::Raw, RenderContent::Bytes(b"x"), &ctx),
                "P",
                &failing,
            )
            .expect_err("后端错误应上抛");
        assert_eq!(error, injected);
    }
}
