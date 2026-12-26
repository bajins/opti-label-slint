//! PDF 光源：`pdfium-render` 动态绑定 + 逐页渲染为 RGBA。
//!
//! 按 DPI 把每页的 pt 尺寸换算为像素（`round(pt × dpi / 72)`，至少 1 像素），
//! 经 `PdfRenderConfig::set_target_width/set_target_height` 渲染；pdfium 默认白底清屏、
//! 自动应用页面 `/Rotate`。单文档页数上限 100（源打印场景的标签页数远低于此），
//! 单页像素上限 1 亿（约 400MB RGBA），超限返回错误而非分配。
//!
//! 两个入口共用同一渲染循环：[`rasterize_pdf`] 聚合返回全部页面（预览等小文档场景），
//! [`rasterize_pdf_visit`] 每渲染完一页立即交给调用方（打印路径按页打印，内存只驻留
//! 当前页，避免多页大文档全量驻留导致 OOM）。
//!
//! 错误文案：动态库缺失/绑定失败为 `pdfium 动态库未找到: {path}`；解析、页数超限、
//! 渲染失败为 `PDF 渲染失败: {msg}`；全部为 [`AppError::internal`]，不 panic。
//! `dpi` 非有限或非正时回退 96（与光栅后端及源预览默认值一致）。

use std::fmt::Display;
use std::path::Path;

use image::RgbaImage;
use ol_core::error::AppError;
use pdfium_render::prelude::PdfRenderConfig;
use tracing::debug;

use super::pdfium;

/// `dpi` 非法时的默认值（与光栅后端/源预览一致）。
const DEFAULT_DPI: f32 = 96.0;
/// 单文档最大页数：超出视为异常输入。
const MAX_PDF_PAGES: i32 = 100;
/// 单页最大像素数（100M 像素 ≈ 400MB RGBA）。
const MAX_PAGE_PIXELS: u64 = 100_000_000;

/// 把 PDF 字节逐页光栅化为 RGBA 图像（聚合返回全部页面）。
///
/// 页面尺寸按 `dpi` 从 pt 换算为像素；pdfium 负责白底清屏与页面 `/Rotate`。
/// pdfium 绑定为进程级一次性动作：首次成功绑定后所有调用复用同一动态库，后续传入的
/// 其它 `pdfium_dir` 被忽略（绑定失败不缓存，可用于补齐 DLL 后重试）。
///
/// 形参 `pdf`：PDF 文件字节；
/// 形参 `dpi`：目标 DPI，`<=0` 或非有限时按 96 处理；
/// 形参 `pdfium_dir`：pdfium 动态库目录；`None` 时按平台库名从系统搜索路径加载。
pub fn rasterize_pdf(
    pdf: &[u8],
    dpi: f32,
    pdfium_dir: Option<&Path>,
) -> Result<Vec<RgbaImage>, AppError> {
    let mut pages = Vec::new();
    rasterize_pdf_visit::<AppError, _>(pdf, dpi, pdfium_dir, |_index, image| {
        pages.push(image);
        Ok(())
    })?;
    Ok(pages)
}

/// 逐页光栅化 PDF 并在每页完成后立即回调（打印路径避免全量驻留页面）。
///
/// 页面尺寸/页数/单页像素限制与 [`rasterize_pdf`] 相同；回调按页序收到 0 基页号与
/// RGBA 图像，返回错误时立即中止并原样传播该错误。
///
/// 形参 `pdf`：PDF 文件字节；
/// 形参 `dpi`：目标 DPI，`<=0` 或非有限时按 96 处理；
/// 形参 `pdfium_dir`：pdfium 动态库目录；`None` 时按平台库名从系统搜索路径加载；
/// 形参 `visit`：每页回调（页号, 图像），可返回任意实现了 `From<AppError>` 的错误类型。
pub fn rasterize_pdf_visit<E, F>(
    pdf: &[u8],
    dpi: f32,
    pdfium_dir: Option<&Path>,
    mut visit: F,
) -> Result<(), E>
where
    E: From<AppError>,
    F: FnMut(u32, RgbaImage) -> Result<(), E>,
{
    let dpi = normalize_dpi(dpi);
    let pdfium = pdfium::bind(pdfium_dir)?;
    let document = pdfium
        .load_pdf_from_byte_slice(pdf, None)
        .map_err(|error| render_error(format!("文档解析失败：{error}")))?;
    let page_count = document.pages().len();
    ensure_page_count(page_count)?;
    for index in 0..page_count {
        let page = document
            .pages()
            .get(index)
            .map_err(|error| render_error(format!("读取第 {} 页失败：{error}", index + 1)))?;
        let (width_px, height_px) = page_pixels(page.width().value, page.height().value, dpi)?;
        let config = PdfRenderConfig::new()
            .set_target_width(width_px)
            .set_target_height(height_px);
        let bitmap = page
            .render_with_config(&config)
            .map_err(|error| render_error(format!("渲染第 {} 页失败：{error}", index + 1)))?;
        let (width, height) = (bitmap.width(), bitmap.height());
        if width <= 0 || height <= 0 {
            debug!("pdfium 返回非法位图尺寸：{width}×{height}");
            return Err(render_error(format!("第 {} 页像素尺寸非法", index + 1)).into());
        }
        let bytes = bitmap.as_rgba_bytes();
        let image = RgbaImage::from_raw(width as u32, height as u32, bytes).ok_or_else(|| {
            debug!("pdfium 位图缓冲与尺寸不一致：{width}×{height}");
            render_error(format!("第 {} 页像素缓冲尺寸不一致", index + 1))
        })?;
        visit(index as u32, image)?;
    }
    Ok(())
}

/// 归一化 DPI：非有限或非正回退 [`DEFAULT_DPI`]。
///
/// 形参 `dpi`：调用方请求的 DPI。
fn normalize_dpi(dpi: f32) -> f32 {
    if dpi.is_finite() && dpi > 0.0 {
        dpi
    } else {
        DEFAULT_DPI
    }
}

/// 校验页数：必须至少 1 页且不超过 [`MAX_PDF_PAGES`]。
///
/// 形参 `page_count`：pdfium 报告的页数。
fn ensure_page_count(page_count: i32) -> Result<(), AppError> {
    if page_count <= 0 {
        debug!("PDF 页数为 {page_count}");
        return Err(render_error("文档没有页面"));
    }
    if page_count > MAX_PDF_PAGES {
        return Err(render_error(format!(
            "页数 {page_count} 超过上限 {MAX_PDF_PAGES}"
        )));
    }
    Ok(())
}

/// 计算页面目标像素尺寸：`round(pt × dpi / 72)` 后至少 1 像素（极小页面钳到 1×1）；
/// 超出 `i32` 或像素数上限返回错误。
///
/// 形参 `width_pt`/`height_pt`：pdfium 报告的页面尺寸（pt）；
/// 形参 `dpi`：已归一化的目标 DPI。
fn page_pixels(width_pt: f32, height_pt: f32, dpi: f32) -> Result<(i32, i32), AppError> {
    if !width_pt.is_finite() || !height_pt.is_finite() || width_pt <= 0.0 || height_pt <= 0.0 {
        return Err(render_error(format!(
            "页面尺寸非法：{width_pt}×{height_pt} pt"
        )));
    }
    let width = (f64::from(width_pt) * f64::from(dpi) / 72.0)
        .round()
        .max(1.0);
    let height = (f64::from(height_pt) * f64::from(dpi) / 72.0)
        .round()
        .max(1.0);
    let max = f64::from(i32::MAX);
    if !(1.0..=max).contains(&width) || !(1.0..=max).contains(&height) {
        return Err(render_error(format!(
            "页面像素尺寸超出范围：{width}×{height}"
        )));
    }
    let pixels = width as u64 * height as u64;
    if pixels > MAX_PAGE_PIXELS {
        return Err(render_error(format!(
            "页面像素数量过大：{width}×{height}（上限 {MAX_PAGE_PIXELS}）"
        )));
    }
    Ok((width as i32, height as i32))
}

/// 构造统一的 PDF 渲染错误：`PDF 渲染失败: {reason}`。
///
/// 形参 `reason`：底层原因（pdfium 错误或内部说明）。
fn render_error(reason: impl Display) -> AppError {
    AppError::internal(format!("PDF 渲染失败: {reason}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// DPI 非有限或非正回退 96，有效值原样保留。
    #[test]
    fn should_normalize_dpi() {
        assert_eq!(normalize_dpi(96.0), 96.0);
        assert_eq!(normalize_dpi(203.0), 203.0);
        assert_eq!(normalize_dpi(0.0), DEFAULT_DPI);
        assert_eq!(normalize_dpi(-1.0), DEFAULT_DPI);
        assert_eq!(normalize_dpi(f32::NAN), DEFAULT_DPI);
        assert_eq!(normalize_dpi(f32::INFINITY), DEFAULT_DPI);
    }

    /// 页数：至少 1 页且上限 100；错误文案精确。
    #[test]
    fn should_limit_page_count() {
        ensure_page_count(1).expect("1 页合法");
        ensure_page_count(MAX_PDF_PAGES).expect("100 页合法");
        assert_eq!(
            ensure_page_count(0).expect_err("0 页应报错"),
            AppError::internal("PDF 渲染失败: 文档没有页面")
        );
        assert_eq!(
            ensure_page_count(MAX_PDF_PAGES + 1).expect_err("101 页应报错"),
            AppError::internal("PDF 渲染失败: 页数 101 超过上限 100")
        );
    }

    /// 页面像素按 round(pt × dpi / 72) 换算，非法尺寸与超限返回错误。
    #[test]
    fn should_compute_page_pixels() {
        assert_eq!(page_pixels(200.0, 100.0, 96.0).expect("96 DPI"), (267, 133));
        assert_eq!(page_pixels(200.0, 100.0, 72.0).expect("72 DPI"), (200, 100));
        assert_eq!(
            page_pixels(200.0, 100.0, 144.0).expect("144 DPI"),
            (400, 200)
        );
        // 极小页面四舍五入为 0 时钳到 1 像素，不报错。
        assert_eq!(
            page_pixels(0.1, 0.1, 72.0).expect("极小页面钳到 1 像素"),
            (1, 1)
        );
        assert!(page_pixels(0.0, 100.0, 96.0).is_err());
        assert!(page_pixels(f32::NAN, 100.0, 96.0).is_err());
        assert!(page_pixels(f32::MAX, 100.0, 96.0).is_err());
        // 100 万 pt 页在 100 万 DPI 下约 1.4 万亿像素，必须报错而非分配。
        assert!(page_pixels(1_000_000.0, 1_000_000.0, 1_000_000.0).is_err());
    }

    /// 渲染错误前缀为 `PDF 渲染失败: `。
    #[test]
    fn should_prefix_render_errors() {
        assert_eq!(
            render_error("底层错误").to_string(),
            "PDF 渲染失败: 底层错误"
        );
    }
}
