//! 打印预览。
//!
//! 核心逻辑：按坐标模式构建渲染 plan 并只光栅化首页，供设计器预览——`content_to_pdf`
//! 为 true 时走 LegacyPdf 分页（页面取归一化后的打印属性纸尺寸），否则走 Graphics 分页
//! （页面固定 A4 595×842pt，与源 Graphics 渲染器的 A4 常量一致）。预览不生成 PDF、
//! 不落盘，也不经过 PDFBox 回读，与源 `PdfPreviewRenderer` 的差异登记 parity。
//!
//! DPI：`dpi <= 0` 或非有限值按 96（源预览默认值）；页面像素 = `round(pt × dpi/72)`。
//! 空计划补一张白底单页，保证预览始终有图像；多页计划只返回首页。

use image::RgbaImage;
use ol_core::error::AppError;
use ol_core::print::context::InstructionEnv;
use ol_core::print::context::PdfPrintContext;
use ol_core::print::data::PrintData;
use ol_core::print::defaults::{DEFAULT_PAPER_HEIGHT, DEFAULT_PAPER_WIDTH, normalize};
use ol_core::print::model::PrintPanel;

use crate::fonts::FontRegistry;
use crate::raster::{DEFAULT_PAGE_BACKGROUND, render_plan_with_background};
use crate::render::plan::{POINTS_PER_MM, PagePlan, RenderInput, RenderPlan};
use crate::render::{build_plan_graphics_with_env, build_plan_legacy_with_env};

/// 预览默认 DPI（源 `PdfPreviewRenderer.DEFAULT_DPI`）。
const DEFAULT_PREVIEW_DPI: f32 = 96.0;
/// Graphics 预览页面宽度（pt，源 `A4_WIDTH_PT` 取整值 595）。
const A4_WIDTH_PT: f32 = 595.0;
/// Graphics 预览页面高度（pt，源 `A4_HEIGHT_PT` 取整值 842）。
const A4_HEIGHT_PT: f32 = 842.0;
/// Graphics 预览页面宽度（毫米），由 A4 点宽换算，使 plan 页宽对齐 595pt。
const A4_WIDTH_MM: f32 = A4_WIDTH_PT / POINTS_PER_MM;
/// Graphics 预览页面高度（毫米），由 A4 点高换算，使 plan 页高对齐 842pt。
const A4_HEIGHT_MM: f32 = A4_HEIGHT_PT / POINTS_PER_MM;

/// 渲染打印预览首页。
///
/// 形参 `panel`：打印模板面板（组件、纸张与打印属性）；
/// 形参 `datas`：打印数据行（空列表按 1 个占位标签渲染）；
/// 形参 `ctx`：打印渲染上下文（DPI/方向/份数等，透传给分页与绘制项）；
/// 形参 `fonts`：字体注册表（文本排版与条码码文字度量）；
/// 形参 `content_to_pdf`：true 走 LegacyPdf 分页（PDF 预览口径），false 走 Graphics 分页；
/// 形参 `dpi`：预览 DPI，`<= 0` 或非有限值按 96。
///
/// 返回：首页 RGBA 图像（白底）；空计划返回一张白底单页。
pub fn render_preview(
    panel: &PrintPanel,
    datas: &[PrintData],
    ctx: &PdfPrintContext,
    fonts: &FontRegistry,
    content_to_pdf: bool,
    dpi: f32,
) -> Result<RgbaImage, AppError> {
    render_preview_with_background(
        panel,
        datas,
        ctx,
        fonts,
        content_to_pdf,
        dpi,
        DEFAULT_PAGE_BACKGROUND,
    )
}

/// 渲染打印预览首页并指定页面背景色 RGBA。
///
/// 形参 `panel`：打印模板面板（组件、纸张与打印属性）；
/// 形参 `datas`：打印数据行（空列表按 1 个占位标签渲染）；
/// 形参 `ctx`：打印渲染上下文（DPI/方向/份数等，透传给分页与绘制项）；
/// 形参 `fonts`：字体注册表（文本排版与条码码文字度量）；
/// 形参 `content_to_pdf`：true 走 LegacyPdf 分页（PDF 预览口径），false 走 Graphics 分页；
/// 形参 `dpi`：预览 DPI，`<= 0` 或非有限值按 96；
/// 形参 `background`：页面底色 RGBA（设计器画布按面板背景色传入，默认白色）。
pub fn render_preview_with_background(
    panel: &PrintPanel,
    datas: &[PrintData],
    ctx: &PdfPrintContext,
    fonts: &FontRegistry,
    content_to_pdf: bool,
    dpi: f32,
    background: [u8; 4],
) -> Result<RgbaImage, AppError> {
    render_preview_with_background_and_env(
        panel,
        datas,
        ctx,
        fonts,
        content_to_pdf,
        dpi,
        background,
        &InstructionEnv::default(),
    )
}

/// 渲染打印预览首页并指定指令环境（系统参数覆盖与日期内置变量）。
///
/// 形参 `panel`：打印模板面板（组件、纸张与打印属性）；
/// 形参 `datas`：打印数据行（空列表按 1 个占位标签渲染）；
/// 形参 `ctx`：打印渲染上下文（DPI/方向/份数等，透传给分页与绘制项）；
/// 形参 `fonts`：字体注册表（文本排版与条码码文字度量）；
/// 形参 `content_to_pdf`：true 走 LegacyPdf 分页（PDF 预览口径），false 走 Graphics 分页；
/// 形参 `dpi`：预览 DPI，`<= 0` 或非有限值按 96；
/// 形参 `env`：指令生成环境（设计器打印弹窗注入固定 `currentPage/totalPage` 等系统参数）。
///
/// 返回：首页 RGBA 图像（白底）；空计划返回一张白底单页。
pub fn render_preview_with_env(
    panel: &PrintPanel,
    datas: &[PrintData],
    ctx: &PdfPrintContext,
    fonts: &FontRegistry,
    content_to_pdf: bool,
    dpi: f32,
    env: &InstructionEnv,
) -> Result<RgbaImage, AppError> {
    render_preview_with_background_and_env(
        panel,
        datas,
        ctx,
        fonts,
        content_to_pdf,
        dpi,
        DEFAULT_PAGE_BACKGROUND,
        env,
    )
}

/// 渲染打印预览首页并同时指定页面背景色与指令环境。
///
/// 形参 `panel`：打印模板面板（组件、纸张与打印属性）；
/// 形参 `datas`：打印数据行（空列表按 1 个占位标签渲染）；
/// 形参 `ctx`：打印渲染上下文（DPI/方向/份数等，透传给分页与绘制项）；
/// 形参 `fonts`：字体注册表（文本排版与条码码文字度量）；
/// 形参 `content_to_pdf`：true 走 LegacyPdf 分页（PDF 预览口径），false 走 Graphics 分页；
/// 形参 `dpi`：预览 DPI，`<= 0` 或非有限值按 96；
/// 形参 `background`：页面底色 RGBA；
/// 形参 `env`：指令生成环境（系统参数覆盖与日期内置变量）。
#[allow(clippy::too_many_arguments)]
pub fn render_preview_with_background_and_env(
    panel: &PrintPanel,
    datas: &[PrintData],
    ctx: &PdfPrintContext,
    fonts: &FontRegistry,
    content_to_pdf: bool,
    dpi: f32,
    background: [u8; 4],
    env: &InstructionEnv,
) -> Result<RgbaImage, AppError> {
    let _perf = ol_core::perf::scope("print.preview");
    // LegacyPdf 的页面尺寸由打印属性决定；预先归一化只为给 RenderInput 一个与实际
    // 页面一致的值（分页器内部仍按同一规则计算）。
    let (page_width_mm, page_height_mm) = if content_to_pdf {
        let attribute = normalize(panel.print_attribute.clone(), Some(panel), None, None);
        (
            attribute.print_paper_width.unwrap_or(DEFAULT_PAPER_WIDTH),
            attribute.print_paper_height.unwrap_or(DEFAULT_PAPER_HEIGHT),
        )
    } else {
        (A4_WIDTH_MM, A4_HEIGHT_MM)
    };
    let input = RenderInput {
        panel,
        datas,
        ctx,
        page_width_mm,
        page_height_mm,
    };
    let mut plan = {
        let _perf_plan = ol_core::perf::scope("print.preview.build_plan");
        if content_to_pdf {
            build_plan_legacy_with_env(&input, fonts, env)?
        } else {
            build_plan_graphics_with_env(&input, fonts, env)?
        }
    };
    let _perf_raster = ol_core::perf::scope("print.preview.raster");
    first_page_image_with_background(&mut plan, dpi, background)
}

/// 光栅化 plan 首页；空计划补一张白底单页。
///
/// 先截断到首页再交给 [`render_plan_with_background`]：该后端会把传入计划的每一页都光栅化并同时持有
/// 全部页面图像，多页预览若直接渲染会按页数累积内存与耗时（后续页的图片复制、页缓冲
/// 与字形栅格化都不应发生在预览首页）。
///
/// 形参 `plan`：渲染计划（可能没有页面）；
/// 形参 `dpi`：预览 DPI，`<= 0` 或非有限值按 96。
#[cfg(test)]
fn first_page_image(plan: &mut RenderPlan, dpi: f32) -> Result<RgbaImage, AppError> {
    first_page_image_with_background(plan, dpi, DEFAULT_PAGE_BACKGROUND)
}

/// 光栅化 plan 首页并指定页面背景色；空计划补一张该底色单页。
///
/// 形参 `plan`：渲染计划（可能没有页面）；
/// 形参 `dpi`：预览 DPI，`<= 0` 或非有限值按 96；
/// 形参 `background`：页面底色 RGBA。
fn first_page_image_with_background(
    plan: &mut RenderPlan,
    dpi: f32,
    background: [u8; 4],
) -> Result<RgbaImage, AppError> {
    // 只保留首页；truncate 同时释放后续页的绘制项（图片/文本等）。
    plan.pages.truncate(1);
    if plan.pages.is_empty() {
        plan.pages.push(PagePlan {
            items: Vec::new(),
            rotation: 0,
        });
    }
    let dpi = if dpi.is_finite() && dpi > 0.0 {
        dpi
    } else {
        DEFAULT_PREVIEW_DPI
    };
    render_plan_with_background(plan, dpi, background)?
        .into_iter()
        .next()
        .ok_or_else(|| AppError::internal("预览渲染未产出页面".to_owned()))
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_PREVIEW_DPI, first_page_image, first_page_image_with_background};
    use crate::fonts::{FontConfig, FontRegistry};
    use crate::render::DrawItem;
    use crate::render::plan::{CoordinateMode, PagePlan, RectPt, RenderPlan};
    use image::{Rgba, RgbaImage};
    use ol_core::print::context::{InstructionEnv, PdfPrintContext};
    use ol_core::print::model::{PrintAttribute, PrintPanel};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// 空计划应补一张白底单页，尺寸按 plan 页尺寸与预览 DPI 换算。
    #[test]
    fn should_render_white_page_when_plan_is_empty() {
        let mut plan = RenderPlan {
            mode: CoordinateMode::Graphics,
            page_width_pt: 100.0,
            page_height_pt: 50.0,
            pages: Vec::new(),
        };
        let image = first_page_image(&mut plan, 72.0).expect("空计划应渲染白底单页");
        assert_eq!(image.dimensions(), (100, 50));
        assert!(image.pixels().all(|pixel| pixel.0 == [255, 255, 255, 255]));
        assert_eq!(plan.pages.len(), 1, "空计划应补一张占位页");
    }

    /// 指定背景色应铺满整页，默认白底行为保持不变。
    #[test]
    fn should_fill_custom_page_background() {
        let mut plan = RenderPlan {
            mode: CoordinateMode::LegacyPdf,
            page_width_pt: 100.0,
            page_height_pt: 50.0,
            pages: Vec::new(),
        };
        let image = first_page_image_with_background(&mut plan, 72.0, [10, 20, 30, 255])
            .expect("自定义底色应渲染");
        assert_eq!(image.dimensions(), (100, 50));
        assert!(
            image.pixels().all(|pixel| pixel.0 == [10, 20, 30, 255]),
            "整页应按指定 RGBA 填充"
        );
    }

    /// 多页计划只光栅化首页：后续页若被渲染，会复制其大图并额外分配页缓冲。
    #[test]
    fn should_rasterize_only_first_page() {
        // 2,048² RGBA 大图（16 MiB）：若第二页被渲染，render_plan 会为其做预乘复制并
        // 分配第二张页图；截断后第二页绘制项在光栅化前即被释放。
        let large = RgbaImage::from_pixel(2048, 2048, Rgba([255, 0, 0, 255]));
        let mut plan = RenderPlan {
            mode: CoordinateMode::Graphics,
            page_width_pt: 100.0,
            page_height_pt: 100.0,
            pages: vec![
                PagePlan {
                    items: vec![DrawItem::Rect {
                        rect: RectPt {
                            x: 10.0,
                            y: 10.0,
                            w: 10.0,
                            h: 10.0,
                        },
                        fill: Some([0, 0, 0, 255]),
                        stroke: None,
                        radius: 0.0,
                    }],
                    rotation: 0,
                },
                PagePlan {
                    items: vec![DrawItem::Image {
                        rect: RectPt {
                            x: 0.0,
                            y: 0.0,
                            w: 100.0,
                            h: 100.0,
                        },
                        image: large,
                    }],
                    rotation: 90,
                },
            ],
        };
        let image = first_page_image(&mut plan, 72.0).expect("首页应渲染成功");
        assert_eq!(image.dimensions(), (100, 100));
        assert_eq!(image.get_pixel(15, 15).0, [0, 0, 0, 255], "首页矩形应绘制");
        assert_eq!(
            image.get_pixel(90, 90).0,
            [255, 255, 255, 255],
            "第二页红色大图不得进入预览"
        );
        assert_eq!(plan.pages.len(), 1, "预览必须在光栅化前截断到首页");
    }

    /// DPI 非正或非有限时按源预览默认 96 处理。
    #[test]
    fn should_use_96_dpi_when_dpi_not_positive() {
        let mut plan = RenderPlan {
            mode: CoordinateMode::LegacyPdf,
            page_width_pt: 72.0,
            page_height_pt: 72.0,
            pages: Vec::new(),
        };
        let image = first_page_image(&mut plan, f32::NAN).expect("NaN DPI 应按 96 渲染");
        // 72pt × 96/72 = 96 像素。
        assert_eq!(image.dimensions(), (96, 96));
        assert_eq!(DEFAULT_PREVIEW_DPI, 96.0);
    }

    /// 预览 env 入口在空系统参数下与默认入口产出同尺寸图像。
    #[test]
    fn should_render_preview_with_env_like_default() {
        let panel = PrintPanel {
            paper_width: 60.0,
            paper_height: 50.0,
            paper_scale: 1,
            print_attribute: Some(PrintAttribute {
                print_paper_width: Some(60.0),
                print_paper_height: Some(50.0),
                print_paper_col_num: Some(1),
                print_paper_row_num: Some(1),
                ..PrintAttribute::default()
            }),
            model_list: Some(Vec::new()),
            ..PrintPanel::default()
        };
        let fonts = FontRegistry::discover(&FontConfig {
            fonts_dir: {
                static SEQUENCE: AtomicUsize = AtomicUsize::new(0);
                let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
                std::env::temp_dir().join(format!(
                    "ol-print-preview-env-{}-{sequence}-no-fonts",
                    std::process::id()
                ))
            },
            fonts_default: String::new(),
            fonts_optional: String::new(),
            use_ttf: true,
            system_font_dirs: Vec::new(),
        });
        let ctx = PdfPrintContext::create_default();
        let image = super::render_preview_with_env(
            &panel,
            &[],
            &ctx,
            &fonts,
            true,
            96.0,
            &InstructionEnv::default(),
        )
        .expect("预览应成功");
        // 60×50mm @ 96dpi：round(60×96/25.4)=227、round(50×96/25.4)=189。
        assert_eq!(image.dimensions(), (227, 189));
    }
}
