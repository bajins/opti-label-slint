//! P3b 打印预览端到端验收。
//!
//! 验证 [`render_preview`] 的坐标模式分派、页面尺寸来源、首页选择、DPI 兜底与确定性：
//! - `content_to_pdf=true` 走 LegacyPdf 分页，页面取归一化后的打印属性纸尺寸；
//! - `content_to_pdf=false` 走 Graphics 分页，页面固定 A4 595×842pt；
//! - 只返回光栅化首页；空计划补白底单页（空计划分支由 `preview` 单测覆盖）；
//! - `dpi<=0`/非有限按 96（源 `PdfPreviewRenderer` 默认值）。
//!
//! 全量 Golden 由各分组测试（字体/文本/表达式/条码/分页/绘制项/光栅/PDF/光源）与
//! `render_golden_manifest` 承担；本文件只做端到端验收，不重复逐值快照。
//! 像素断言使用图形组件，不依赖字体；文本用例在本机 Arial 缺失时打印 SKIP 并跳过。

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicUsize, Ordering};

use image::RgbaImage;
use ol_core::print::context::PdfPrintContext;
use ol_core::print::data::PrintData;
use ol_core::print::model::{PrintAttribute, PrintModel, PrintPanel};
use ol_print::fonts::{FontConfig, FontId, FontRegistry};
use ol_print::preview::render_preview;
use ol_print::raster::render_plan;
use ol_print::render::{RenderInput, build_plan_graphics, build_plan_legacy};

/// 不透明白色。
const WHITE: [u8; 4] = [255, 255, 255, 255];
/// Graphics 预览页面宽度（pt，源 `A4_WIDTH_PT`）。
const A4_WIDTH_PT: f32 = 595.0;
/// Graphics 预览页面高度（pt，源 `A4_HEIGHT_PT`）。
const A4_HEIGHT_PT: f32 = 842.0;
/// 毫米转点系数（与 plan 模块一致）。
const POINTS_PER_MM: f32 = 2.834_645_7;

/// 测试临时目录自增序号，保证并行用例互不干扰。
static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

/// 测试独占临时字体目录，析构时尽力清理。
struct TempFonts {
    /// 目录绝对路径。
    path: PathBuf,
}

impl TempFonts {
    /// 创建带进程号与自增序号的临时目录。
    ///
    /// 形参 `label`：目录名后缀。
    fn new(label: &str) -> Self {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            env::temp_dir().join(format!("ol-print-preview-{}-{seq}-{label}", process::id()));
        fs::create_dir_all(&path).expect("创建临时字体目录");
        Self { path }
    }
}

impl Drop for TempFonts {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// 本机 Arial 字体路径。
fn arial_path() -> PathBuf {
    Path::new(r"C:\Windows\Fonts").join("arial.ttf")
}

/// 构造空字体注册表：图形用例不依赖字体，文本在注册表缺字时由后端降级。
///
/// 形参 `label`：临时目录名后缀。
fn empty_registry(label: &str) -> (TempFonts, FontRegistry) {
    let dir = TempFonts::new(label);
    let registry = FontRegistry::discover(&FontConfig {
        fonts_dir: dir.path.clone(),
        fonts_default: String::new(),
        fonts_optional: String::new(),
        use_ttf: true,
        system_font_dirs: Vec::new(),
    });
    (dir, registry)
}

/// 构造只含 Arial 的临时字体注册表；本机字体缺失时返回 `None` 供用例跳过。
///
/// 形参 `label`：临时目录名后缀。
fn arial_registry(label: &str) -> Option<(TempFonts, FontRegistry, FontId)> {
    let source = arial_path();
    fs::metadata(&source).ok()?;
    let dir = TempFonts::new(label);
    fs::copy(&source, dir.path.join("arial.ttf")).expect("复制 Arial");
    let registry = FontRegistry::discover(&FontConfig {
        fonts_dir: dir.path.clone(),
        fonts_default: String::new(),
        fonts_optional: String::new(),
        use_ttf: true,
        system_font_dirs: Vec::new(),
    });
    let primary = registry.resolve("Arial")?;
    Some((dir, registry, primary))
}

/// 构造打印属性：纸尺寸与面板解耦，便于验证 Legacy 预览取属性纸尺寸。
///
/// 形参 `paper_width`/`paper_height`：打印纸宽高（毫米）；
/// 形参 `left_margin`/`top_margin`：左边距/上边距（毫米）。
fn print_attribute(
    paper_width: f32,
    paper_height: f32,
    left_margin: i32,
    top_margin: i32,
) -> PrintAttribute {
    PrintAttribute {
        print_copy_num: Some(1),
        print_paper_width: Some(paper_width),
        print_paper_height: Some(paper_height),
        print_left_margin: Some(left_margin),
        print_right_margin: Some(0),
        print_top_margin: Some(top_margin),
        print_bottom_margin: Some(0),
        print_paper_col_num: Some(1),
        print_paper_row_num: Some(1),
        print_paper_col_margin: Some(0),
        print_paper_row_margin: Some(0),
        print_orientation: Some("0".to_owned()),
    }
}

/// 边框盒组件（图形断言用，不依赖字体）。
///
/// 形参 `left`/`top`/`width`/`height`：模板坐标（毫米）。
fn border_box(left: i32, top: i32, width: i32, height: i32) -> PrintModel {
    PrintModel {
        classify: Some("box".to_owned()),
        title: Some("边框".to_owned()),
        left,
        top,
        width,
        height,
        border: true,
        border_width: 1,
        border_line_solid: true,
        border_color: Some("#000000".to_owned()),
        ..PrintModel::default()
    }
}

/// 变量文本组件（`$P{code}`），字体 Arial 12pt 左对齐。
///
/// 形参 `left`/`top`/`width`/`height`：模板坐标（毫米）。
fn var_text(left: i32, top: i32, width: i32, height: i32) -> PrintModel {
    PrintModel {
        classify: Some("varText".to_owned()),
        title: Some("编码".to_owned()),
        left,
        top,
        width,
        height,
        code_text: Some("$P{code}".to_owned()),
        font_family: Some("Arial".to_owned()),
        font_size: 12.0,
        font_align: Some("left".to_owned()),
        ..PrintModel::default()
    }
}

/// 构造与源 `PdfPreviewRendererTest.fixedPanel` 等价的 60×40mm 面板。
///
/// 形参 `with_text`：是否包含变量文本组件（文本用例为 true）。
fn label_panel(with_text: bool) -> PrintPanel {
    let mut models = vec![border_box(1, 1, 58, 38)];
    if with_text {
        models.push(var_text(3, 3, 40, 6));
    }
    PrintPanel {
        paper_width: 60.0,
        paper_height: 40.0,
        paper_scale: 1,
        table_head_fix: 0,
        first_page_table_head_hidden: 0,
        table_not_print_height: Some(0),
        char_set: Some("UTF-8".to_owned()),
        model_list: Some(models),
        model_parameter_list: Some(Vec::new()),
        print_attribute: Some(print_attribute(60.0, 40.0, 0, 0)),
        ..PrintPanel::default()
    }
}

/// 构造 `code=A1` 的单行数据。
fn single_row() -> Vec<PrintData> {
    let mut row = PrintData::new();
    row.insert("code".to_owned(), serde_json::Value::from("A1"));
    vec![row]
}

/// 构造指定行数的 `code` 数据（每行一个标签）。
///
/// 形参 `count`：数据行数。
fn rows(count: usize) -> Vec<PrintData> {
    (0..count)
        .map(|index| {
            let mut row = PrintData::new();
            row.insert(
                "code".to_owned(),
                serde_json::Value::from(format!("A{index}")),
            );
            row
        })
        .collect()
}

/// 判断图像是否存在非白像素。
///
/// 形参 `image`：待检查图像。
fn has_ink(image: &RgbaImage) -> bool {
    image.pixels().any(|pixel| pixel.0 != WHITE)
}

/// 取像素颜色。
///
/// 形参 `image`：图像；`x`/`y`：像素坐标。
fn pixel(image: &RgbaImage, x: u32, y: u32) -> [u8; 4] {
    image.get_pixel(x, y).0
}

/// Legacy 预览：页面取打印属性纸尺寸、只返回首页、与 plan 首页逐像素一致且确定。
#[test]
fn should_render_legacy_preview_from_print_attribute_page() {
    let panel = label_panel(true);
    let datas = rows(3);
    let ctx = PdfPrintContext::create_default();
    let (_dir, fonts) = empty_registry("legacy");

    let preview =
        render_preview(&panel, &datas, &ctx, &fonts, true, 96.0).expect("Legacy 预览渲染应成功");
    // 60×40mm = 170.07874×113.385826pt；96dpi 缩放 4/3 后四舍五入 227×151。
    assert_eq!(preview.dimensions(), (227, 151), "Legacy 预览页面像素尺寸");
    let (width, height) = preview.dimensions();
    assert_eq!(
        pixel(&preview, width - 1, height - 1),
        WHITE,
        "页面右下角应为白底（边框仅覆盖标签区域）"
    );
    assert!(has_ink(&preview), "边框组件应在页面上绘制黑色像素");

    let repeated =
        render_preview(&panel, &datas, &ctx, &fonts, true, 96.0).expect("第二次 Legacy 预览应成功");
    assert_eq!(preview, repeated, "同一输入两次预览应逐像素一致");

    let input = RenderInput {
        panel: &panel,
        datas: &datas,
        ctx: &ctx,
        page_width_mm: 60.0,
        page_height_mm: 40.0,
    };
    let plan = build_plan_legacy(&input, &fonts).expect("Legacy plan 应成功");
    assert_eq!(plan.pages.len(), 3, "3 行数据应分 3 页");
    let pages = render_plan(&plan, 96.0).expect("Legacy plan 光栅应成功");
    assert_eq!(preview, pages[0], "预览必须只返回 plan 首页");
}

/// Legacy 预览页面尺寸由打印属性决定，而不是标签面板尺寸。
#[test]
fn should_use_print_attribute_page_size_for_legacy_preview() {
    let mut panel = label_panel(false);
    panel.print_attribute = Some(print_attribute(100.0, 60.0, 0, 0));
    let datas = single_row();
    let ctx = PdfPrintContext::create_default();
    let (_dir, fonts) = empty_registry("legacy-page");

    let preview =
        render_preview(&panel, &datas, &ctx, &fonts, true, 96.0).expect("Legacy 预览渲染应成功");
    // 100×60mm = 283.46457×170.07874pt；96dpi 后 378×227。
    assert_eq!(
        preview.dimensions(),
        (378, 227),
        "打印属性纸尺寸决定预览页面"
    );
}

/// Graphics 预览：页面固定 A4 595×842pt，72dpi 恰为 595×842 像素。
#[test]
fn should_render_graphics_preview_on_a4_page() {
    let mut panel = label_panel(false);
    panel.paper_width = 100.0;
    panel.paper_height = 150.0;
    panel.model_list = Some(vec![border_box(10, 10, 80, 40)]);
    let datas = rows(2);
    let ctx = PdfPrintContext::create_default();
    let (_dir, fonts) = empty_registry("graphics");

    let preview =
        render_preview(&panel, &datas, &ctx, &fonts, false, 72.0).expect("Graphics 预览渲染应成功");
    assert_eq!(
        preview.dimensions(),
        (595, 842),
        "A4 页面在 72dpi 下为 595×842"
    );
    assert_eq!(pixel(&preview, 0, 0), WHITE, "页面左上应为白底");
    assert!(has_ink(&preview), "标签边框应绘制在 A4 页面上");

    let preview96 = render_preview(&panel, &datas, &ctx, &fonts, false, 96.0)
        .expect("Graphics 96dpi 预览渲染应成功");
    assert_eq!(
        preview96.dimensions(),
        (793, 1123),
        "A4 页面在 96dpi 下取整"
    );

    let input = RenderInput {
        panel: &panel,
        datas: &datas,
        ctx: &ctx,
        page_width_mm: A4_WIDTH_PT / POINTS_PER_MM,
        page_height_mm: A4_HEIGHT_PT / POINTS_PER_MM,
    };
    let plan = build_plan_graphics(&input, &fonts).expect("Graphics plan 应成功");
    assert_eq!(plan.pages.len(), 2, "2 行数据应分 2 页");
    let pages = render_plan(&plan, 96.0).expect("Graphics plan 光栅应成功");
    assert_eq!(preview96, pages[0], "预览必须只返回 Graphics plan 首页");
    let repeated = render_preview(&panel, &datas, &ctx, &fonts, false, 96.0)
        .expect("第二次 Graphics 预览应成功");
    assert_eq!(preview96, repeated, "同一输入两次预览应逐像素一致");
}

/// DPI 兜底：0、负数与 NaN 均按 96 渲染；空数据按 1 个占位标签成页。
#[test]
fn should_fallback_to_96_dpi_when_dpi_not_positive() {
    let panel = label_panel(false);
    let datas = single_row();
    let ctx = PdfPrintContext::create_default();
    let (_dir, fonts) = empty_registry("dpi");

    let baseline =
        render_preview(&panel, &datas, &ctx, &fonts, true, 96.0).expect("96dpi 预览应成功");
    for dpi in [0.0_f32, -12.0, f32::NAN] {
        let image = render_preview(&panel, &datas, &ctx, &fonts, true, dpi)
            .unwrap_or_else(|error| panic!("dpi={dpi} 预览应成功: {error}"));
        assert_eq!(image, baseline, "dpi={dpi} 应按 96 处理");
    }

    let empty = render_preview(&panel, &[], &ctx, &fonts, false, 72.0).expect("空数据预览应成功");
    assert_eq!(empty.dimensions(), (595, 842), "空数据仍渲染占位标签页");
    assert_eq!(pixel(&empty, 0, 0), WHITE, "空数据页面为白底");
}

/// 文本预览：有 Arial 时标签文本应产生黑色字形像素；缺字体时打印 SKIP 不伪造通过。
#[test]
fn should_render_text_preview_when_font_available() {
    let Some((_dir, fonts, _primary)) = arial_registry("text") else {
        eprintln!("SKIP should_render_text_preview_when_font_available: 缺少 Arial");
        return;
    };
    let mut panel = label_panel(true);
    panel.model_list = Some(vec![var_text(3, 3, 40, 6)]);
    let datas = single_row();
    let ctx = PdfPrintContext::create_default();

    let with_text =
        render_preview(&panel, &datas, &ctx, &fonts, true, 96.0).expect("文本预览渲染应成功");
    panel.model_list = Some(Vec::new());
    let without_text =
        render_preview(&panel, &datas, &ctx, &fonts, true, 96.0).expect("无文本预览渲染应成功");
    assert_ne!(with_text, without_text, "文本组件应改变预览像素");
    assert!(has_ink(&with_text), "文本应产生非白像素");
}
