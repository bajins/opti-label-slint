//! PDF 后端结构 Golden 与语义测试。
//!
//! 结构 Golden 为 Rust 自建基线：同一渲染计划与字体文件生成的 PDF 回读为
//! [`PdfSummary`]（页数/页面尺寸/旋转/操作数/图像数/字体名/文本 run 数），与
//! `fixtures/pdf/golden.json` 逐值比较；Golden 绑定 printpdf/lopdf 版本与本机 Arial
//! SHA256，版本不符直接失败、字体不符时文本用例跳过并打印原因，不伪造通过。
//! 设置环境变量 `UPDATE_PDF_GOLDEN=1` 时由同一用例重写基线。
//!
//! 语义用例移植源 `CreatePdfUtilTest` 的 Golden Master 语义：空模板单页、图形组件、
//! 页旋转 90/180/270、表格多行分页、表头固定/隐藏、确定性；并覆盖字体嵌入、缺字体
//! Courier 回退、图片/条码 XObject、空计划与非法页面尺寸不 panic。

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicUsize, Ordering};

use image::{Rgba, RgbaImage};
use ol_core::print::context::PdfPrintContext;
use ol_core::print::data::PrintData;
use ol_core::print::model::{PrintAttribute, PrintModel, PrintPanel};
use ol_print::fonts::{FontConfig, FontId, FontRegistry};
use ol_print::pdf::{PdfSummary, render_pdf, summarize};
use ol_print::render::{
    BorderType, CoordinateMode, DrawItem, PagePlan, PathCommand, RectPt, RenderInput, RenderPlan,
    StrokeStyle, build_plan_legacy,
};
use ol_print::text::{
    GlyphRun, TextAlign, TextLayout, TextLine, TextRunStyle, TextStyle, TextVAlign, layout_text,
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

/// Golden 用例页宽（pt）。
const PAGE_W: f32 = 200.0;
/// Golden 用例页高（pt）。
const PAGE_H: f32 = 200.0;
/// 黑色。
const BLACK: [u8; 4] = [0, 0, 0, 255];
/// 红色。
const RED: [u8; 4] = [220, 30, 30, 255];
/// 蓝色。
const BLUE: [u8; 4] = [30, 30, 220, 255];

/// 测试临时目录序号，保证并行测试互不干扰。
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
        let path = env::temp_dir().join(format!("ol-print-pdf-{}-{seq}-{label}", process::id()));
        fs::create_dir_all(&path).expect("创建临时字体目录");
        Self { path }
    }
}

impl Drop for TempFonts {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Golden 基线文件路径。
fn fixture_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pdf/golden.json")
}

/// 读取 Golden 基线；文件不存在返回空对象（更新模式首次生成）。
fn read_fixture() -> Value {
    match fs::read_to_string(fixture_path()) {
        Ok(text) => {
            serde_json::from_str(&text).unwrap_or_else(|_| Value::Object(serde_json::Map::new()))
        }
        Err(_) => Value::Object(serde_json::Map::new()),
    }
}

/// 计算文件 SHA256（小写十六进制）。
///
/// 形参 `path`：文件路径；读取失败返回 `None`。
fn file_sha256(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    let digest = Sha256::digest(&bytes);
    Some(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// 本机 Arial 字体路径。
fn arial_path() -> PathBuf {
    Path::new(r"C:\Windows\Fonts").join("arial.ttf")
}

/// 解析 Cargo.lock 中 ol-print 的直接依赖版本（版本 Golden 闸门）。
///
/// 形参 `lock`：Cargo.lock 文本；`dependency`：依赖包名。
fn dependency_version(lock: &str, dependency: &str) -> Option<String> {
    let mut in_ol_print = false;
    let mut in_dependencies = false;
    for line in lock.lines() {
        let trimmed = line.trim();
        if trimmed == "[[package]]" {
            in_ol_print = false;
            in_dependencies = false;
            continue;
        }
        if !in_ol_print {
            in_ol_print = trimmed == "name = \"ol-print\"";
            continue;
        }
        if !in_dependencies {
            in_dependencies = trimmed == "dependencies = [";
            continue;
        }
        if trimmed == "]" {
            break;
        }
        let entry = trimmed.trim_matches(|ch| ch == '"' || ch == ',');
        if let Some(version) = entry.strip_prefix(&format!("{dependency} ")) {
            return Some(version.to_owned());
        }
        if entry == dependency {
            return lock_unique_version(lock, dependency);
        }
    }
    None
}

/// 取 Cargo.lock 中某包的唯一版本；多版本时返回第一个。
///
/// 形参 `lock`：Cargo.lock 文本；`name`：包名。
fn lock_unique_version(lock: &str, name: &str) -> Option<String> {
    let mut lines = lock.lines();
    while let Some(line) = lines.next() {
        if line.trim() != format!("name = \"{name}\"") {
            continue;
        }
        for candidate in lines.by_ref() {
            let candidate = candidate.trim();
            if candidate == "[[package]]" {
                break;
            }
            if let Some(version) = candidate.strip_prefix("version = \"") {
                return Some(version.trim_end_matches('"').to_owned());
            }
        }
    }
    None
}

/// 记录并校验 PDF 依赖版本（Golden 与版本绑定；升级依赖必须重生成基线）。
fn environment() -> Value {
    let lock = include_str!("../../../Cargo.lock");
    json!({
        "printpdf": dependency_version(lock, "printpdf"),
        "lopdf": dependency_version(lock, "lopdf"),
    })
}

/// 构造只含 Arial 的临时字体注册表；字体缺失或与 Golden 记录的 SHA 不符时返回 `None`。
///
/// 形参 `fixture`：Golden 基线（提供字体 SHA 闸门）；
/// 形参 `allow_font_mismatch`：更新基线时忽略 SHA 闸门。
fn arial_registry(
    fixture: &Value,
    allow_font_mismatch: bool,
) -> Option<(TempFonts, FontRegistry, FontId)> {
    let source = arial_path();
    let sha = file_sha256(&source)?;
    if !allow_font_mismatch
        && let Some(expected) = fixture["fonts"]["arial.ttf"].as_str()
        && !expected.is_empty()
        && expected != sha
    {
        eprintln!("SKIP PDF 文本用例：Arial SHA256 不符（记录 {expected}，实际 {sha}）");
        return None;
    }
    let dir = TempFonts::new("arial");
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

/// 构造空字体注册表（字体缺失回退 Courier）。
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

/// 构造黄金用例页尺寸的单页计划。
///
/// 形参 `items`：绘制项；`rotation`：页旋转角。
fn make_plan(items: Vec<DrawItem>, rotation: i32) -> RenderPlan {
    RenderPlan {
        mode: CoordinateMode::LegacyPdf,
        page_width_pt: PAGE_W,
        page_height_pt: PAGE_H,
        pages: vec![PagePlan { items, rotation }],
    }
}

/// 构造实线描边。
///
/// 形参 `width`：线宽（pt）。
fn solid(width: f32) -> StrokeStyle {
    StrokeStyle {
        width,
        color: BLACK,
        dash: None,
    }
}

/// 构造矩形绘制项。
///
/// 形参 `rect`：矩形；`fill`：填充色；`stroke`：描边；`radius`：圆角半径。
fn rect(rect: RectPt, fill: Option<[u8; 4]>, stroke: Option<StrokeStyle>, radius: f32) -> DrawItem {
    DrawItem::Rect {
        rect,
        fill,
        stroke,
        radius,
    }
}

/// 文本排版参数。
///
/// 形参 `rotate`：组件旋转角。
fn text_style(rotate: i32) -> TextStyle {
    TextStyle {
        font_size: 12.0,
        box_w: 180.0,
        box_h: 80.0,
        page_w: PAGE_W,
        page_h: PAGE_H,
        align: TextAlign::Left,
        valign: TextVAlign::Top,
        rotate,
        letter_spacing: 0.0,
        underline: false,
        bold: false,
        italic: false,
    }
}

/// 构造不需要字体文件的合成文本布局（glyph id 1..n），用于 Courier 回退用例。
///
/// 形参 `text`：行文本。
fn synthetic_layout(text: &str) -> TextLayout {
    let glyphs: Vec<GlyphRun> = text
        .chars()
        .enumerate()
        .map(|(index, _)| GlyphRun {
            // 注册表必然不含的字体标识：无论注册表是否加载字体都走 Courier 回退。
            face: FontId(999),
            glyph_id: u16::try_from(index + 1).unwrap_or(1),
            x: 20.0 + index as f32 * 6.0,
            y: 32.0,
            font_size: 12.0,
        })
        .collect();
    TextLayout {
        lines: vec![TextLine {
            text: text.to_owned(),
            x: 20.0,
            y: 20.0,
            width: 6.0 * text.chars().count() as f32,
            glyphs,
        }],
        total_height: 12.0,
        font_size: 12.0,
        fonts: Vec::new(),
        style: TextRunStyle {
            bold: false,
            italic: false,
            underline: false,
            rotate: 0,
            origin_x: 0.0,
            origin_y: 0.0,
            box_w: PAGE_W,
            box_h: PAGE_H,
            char_space: None,
        },
    }
}

/// 图形组件用例：矩形/圆角/直线/虚线/路径/表格边框。
fn shapes_case() -> RenderPlan {
    let ellipse = vec![
        PathCommand::MoveTo(40.0, 100.0),
        PathCommand::CubicTo(40.0, 90.0, 50.0, 85.0, 60.0, 85.0),
        PathCommand::CubicTo(70.0, 85.0, 80.0, 90.0, 80.0, 100.0),
        PathCommand::CubicTo(80.0, 110.0, 70.0, 115.0, 60.0, 115.0),
        PathCommand::CubicTo(50.0, 115.0, 40.0, 110.0, 40.0, 100.0),
    ];
    let wave = vec![
        PathCommand::MoveTo(10.0, 140.0),
        PathCommand::CubicTo(20.0, 130.0, 30.0, 150.0, 40.0, 140.0),
        PathCommand::CubicTo(50.0, 130.0, 60.0, 150.0, 70.0, 140.0),
    ];
    let arrow = vec![
        PathCommand::MoveTo(120.0, 120.0),
        PathCommand::LineTo(140.0, 130.0),
        PathCommand::LineTo(120.0, 140.0),
        PathCommand::LineTo(120.0, 120.0),
    ];
    make_plan(
        vec![
            rect(
                RectPt {
                    x: 10.0,
                    y: 10.0,
                    w: 50.0,
                    h: 20.0,
                },
                Some(RED),
                Some(solid(1.0)),
                0.0,
            ),
            rect(
                RectPt {
                    x: 70.0,
                    y: 10.0,
                    w: 30.0,
                    h: 20.0,
                },
                None,
                Some(solid(2.0)),
                0.0,
            ),
            rect(
                RectPt {
                    x: 110.0,
                    y: 10.0,
                    w: 30.0,
                    h: 20.0,
                },
                Some(BLUE),
                None,
                0.0,
            ),
            rect(
                RectPt {
                    x: 150.0,
                    y: 10.0,
                    w: 30.0,
                    h: 20.0,
                },
                Some(BLUE),
                Some(solid(1.0)),
                4.0,
            ),
            DrawItem::Line {
                from: (10.0, 40.0),
                to: (190.0, 40.0),
                stroke: solid(1.0),
            },
            DrawItem::Line {
                from: (10.0, 46.0),
                to: (190.0, 46.0),
                stroke: StrokeStyle {
                    width: 1.0,
                    color: BLACK,
                    dash: Some(vec![4.0, 2.0]),
                },
            },
            DrawItem::Path {
                commands: ellipse,
                fill: Some(BLUE),
                stroke: Some(solid(1.0)),
            },
            DrawItem::Path {
                commands: wave,
                fill: None,
                stroke: Some(solid(1.0)),
            },
            DrawItem::Path {
                commands: arrow,
                fill: Some(BLACK),
                stroke: Some(StrokeStyle {
                    width: 0.1,
                    color: BLACK,
                    dash: None,
                }),
            },
            DrawItem::TableBorder {
                rect: RectPt {
                    x: 10.0,
                    y: 160.0,
                    w: 40.0,
                    h: 10.0,
                },
                border_type: BorderType::FourLine,
                stroke: solid(1.0),
            },
            DrawItem::TableBorder {
                rect: RectPt {
                    x: 60.0,
                    y: 160.0,
                    w: 40.0,
                    h: 10.0,
                },
                border_type: BorderType::ThreeLine,
                stroke: solid(1.0),
            },
            DrawItem::TableBorder {
                rect: RectPt {
                    x: 110.0,
                    y: 160.0,
                    w: 40.0,
                    h: 10.0,
                },
                border_type: BorderType::NoBottom,
                stroke: solid(1.0),
            },
            DrawItem::TableBorder {
                rect: RectPt {
                    x: 160.0,
                    y: 160.0,
                    w: 30.0,
                    h: 10.0,
                },
                border_type: BorderType::OnlyLeftRight,
                stroke: StrokeStyle {
                    width: 1.0,
                    color: BLACK,
                    dash: Some(vec![2.0, 2.0]),
                },
            },
        ],
        0,
    )
}

/// 位图用例：半透明 RGBA 图片。
fn image_case() -> RenderPlan {
    let image = RgbaImage::from_fn(4, 4, |x, y| {
        Rgba([
            (x * 60) as u8,
            (y * 60) as u8,
            128,
            if (x + y) % 2 == 0 { 255 } else { 128 },
        ])
    });
    make_plan(
        vec![DrawItem::Image {
            rect: RectPt {
                x: 20.0,
                y: 20.0,
                w: 80.0,
                h: 60.0,
            },
            image,
        }],
        0,
    )
}

/// 多页旋转用例：0/90/180/270 与任意整数。
fn rotation_case() -> RenderPlan {
    let page = |rotation: i32| PagePlan {
        items: vec![DrawItem::Line {
            from: (10.0, 10.0),
            to: (190.0, 190.0),
            stroke: solid(1.0),
        }],
        rotation,
    };
    RenderPlan {
        mode: CoordinateMode::LegacyPdf,
        page_width_pt: PAGE_W,
        page_height_pt: PAGE_H,
        pages: vec![page(0), page(90), page(180), page(270), page(45)],
    }
}

/// 嵌入 TTF 文本用例：普通多行 + 字间距、粗斜体下划线 + 90 度旋转。
///
/// 形参 `registry`：字体注册表；`primary`：主字体标识。
fn text_embedded_case(registry: &FontRegistry, primary: FontId) -> RenderPlan {
    let mut spaced = text_style(0);
    spaced.letter_spacing = 3.0;
    let plain = layout_text("Hello\\u000AWorld", &spaced, registry, Some(primary));
    let mut styled = text_style(90);
    styled.bold = true;
    styled.italic = true;
    styled.underline = true;
    let fancy = layout_text("BoldItalic", &styled, registry, Some(primary));
    make_plan(
        vec![
            DrawItem::Text {
                layout: plain,
                color: BLACK,
            },
            DrawItem::Text {
                layout: fancy,
                color: BLACK,
            },
        ],
        0,
    )
}

/// 条码位图 + 合成码文字用例（Courier 回退路径）。
fn barcode_text_case(registry: &FontRegistry, primary: FontId) -> RenderPlan {
    let image = RgbaImage::from_fn(16, 8, |x, _| {
        if x % 2 == 0 {
            Rgba(BLACK)
        } else {
            Rgba([255, 255, 255, 255])
        }
    });
    let mut style = text_style(0);
    style.font_size = 10.0;
    style.box_w = 80.0;
    style.box_h = 16.0;
    let layout = layout_text("12356", &style, registry, Some(primary));
    make_plan(
        vec![DrawItem::Barcode {
            rect: RectPt {
                x: 20.0,
                y: 20.0,
                w: 80.0,
                h: 40.0,
            },
            image,
            text: vec![layout],
        }],
        0,
    )
}

/// 把摘要转为结构 JSON 值（页面尺寸按 4 位小数归一，其余逐值精确）。
///
/// 形参 `summary`：PDF 结构摘要。
fn summary_json(summary: &PdfSummary) -> Value {
    let round4 = |value: f32| (f64::from(value) * 10_000.0).round() / 10_000.0;
    json!({
        "pages": summary.pages,
        "pageSizes": summary
            .page_sizes
            .iter()
            .map(|(width, height)| json!([round4(*width), round4(*height)]))
            .collect::<Vec<Value>>(),
        "rotation": summary.rotation,
        "ops": summary.ops,
        "images": summary.images,
        "fonts": summary.fonts,
        "textRuns": summary.text_runs,
    })
}

/// 构造结构 Golden 用例表（名称, 计划）；字体用例仅在提供注册表时加入。
///
/// 形参 `registry`：字体注册表；`primary`：主字体标识。
fn golden_cases(
    registry: &FontRegistry,
    primary: Option<FontId>,
) -> Vec<(&'static str, RenderPlan)> {
    let mut cases = vec![
        ("empty_page", make_plan(Vec::new(), 0)),
        ("shapes", shapes_case()),
        ("image", image_case()),
        ("rotation", rotation_case()),
        ("components_shapes", components_case(registry)),
        (
            "courier_fallback",
            make_plan(
                vec![DrawItem::Text {
                    layout: synthetic_layout("Hi"),
                    color: BLACK,
                }],
                0,
            ),
        ),
    ];
    if let Some(primary) = primary {
        cases.push(("text_embedded", text_embedded_case(registry, primary)));
        cases.push(("barcode_text", barcode_text_case(registry, primary)));
    }
    cases
}

/// 构造最小 LegacyPdf 模板：标签 100×150mm、A4 纸、边距 10mm、单行单列、缩放 1。
fn minimal_panel() -> PrintPanel {
    PrintPanel {
        paper_width: 100.0,
        paper_height: 150.0,
        paper_scale: 1,
        table_head_fix: 0,
        first_page_table_head_hidden: 0,
        table_not_print_height: Some(0),
        model_list: Some(Vec::new()),
        model_parameter_list: Some(Vec::new()),
        print_attribute: Some(PrintAttribute {
            print_paper_width: Some(210.0),
            print_paper_height: Some(297.0),
            print_left_margin: Some(10),
            print_top_margin: Some(10),
            print_paper_col_num: Some(1),
            print_paper_row_num: Some(1),
            print_paper_col_margin: Some(0),
            print_paper_row_margin: Some(0),
            print_orientation: Some("0".to_owned()),
            ..PrintAttribute::default()
        }),
        ..PrintPanel::default()
    }
}

/// 构造默认表格组件（10,10,180,200，表头高 30mm）。
fn table_model() -> PrintModel {
    PrintModel {
        classify: Some("table".to_owned()),
        left: 10,
        top: 10,
        width: 180,
        height: 200,
        pre_value: Some("30".to_owned()),
        border: true,
        border_width: 1,
        border_color: Some("#000000".to_owned()),
        border_line_solid: true,
        ..PrintModel::default()
    }
}

/// 构造图形组件模型（边框实线、1mm 线宽）。
///
/// 形参 `classify`：组件类型；`left`/`top`：左上角（mm）；`width`/`height`：尺寸（mm）；
/// `code_format`：线条/箭头方向。
fn shape_model(
    classify: &str,
    left: i32,
    top: i32,
    width: i32,
    height: i32,
    code_format: Option<&str>,
) -> PrintModel {
    PrintModel {
        classify: Some(classify.to_owned()),
        left,
        top,
        width,
        height,
        border: true,
        border_width: 1,
        border_color: Some("#000000".to_owned()),
        border_line_solid: true,
        code_format: code_format.map(str::to_owned),
        ..PrintModel::default()
    }
}

/// 端到端组件用例：box/line/circle/ellipse/arrow/breakeLine/circleRectangle 经
/// LegacyPdf 分页与绘制项装配后写成 PDF（对应源 `CreatePdfUtilTest` 的图形快照语义）。
///
/// 形参 `registry`：字体注册表（图形用例不含文本，字体不影响结果）。
fn components_case(registry: &FontRegistry) -> RenderPlan {
    let mut panel = minimal_panel();
    panel.model_list = Some(vec![
        shape_model("box", 5, 5, 30, 15, None),
        shape_model("line", 5, 25, 30, 0, Some("l")),
        shape_model("circle", 45, 5, 20, 20, None),
        shape_model("ellipse", 70, 5, 30, 15, None),
        shape_model("arrow", 5, 45, 30, 10, Some("l-right")),
        shape_model("breakeLine", 45, 45, 30, 10, None),
        shape_model("circleRectangle", 80, 45, 20, 15, None),
    ]);
    legacy_plan(&panel, &[PrintData::new()], registry)
}

/// 构造含 `rows` 行表格数据的数据行。
///
/// 形参 `rows`：表格行数。
fn table_data(rows: usize) -> PrintData {
    let mut data = PrintData::new();
    let rows: Vec<Value> = (0..rows)
        .map(|index| json!({ "col1": format!("v{index}") }))
        .collect();
    data.insert("printTableDatas".to_owned(), Value::Array(rows));
    data
}

/// 用 LegacyPdf 分页器构造渲染计划。
///
/// 形参 `panel`：模板面板；`datas`：打印数据；`fonts`：字体注册表。
fn legacy_plan(panel: &PrintPanel, datas: &[PrintData], fonts: &FontRegistry) -> RenderPlan {
    let ctx = PdfPrintContext::create_default();
    let input = RenderInput {
        panel,
        datas,
        ctx: &ctx,
        page_width_mm: 0.0,
        page_height_mm: 0.0,
    };
    build_plan_legacy(&input, fonts).expect("Legacy plan 应成功")
}

/// 写入 Golden 基线（更新模式）。
///
/// 形参 `cases`：用例名到结构 JSON 的映射；`font_sha`：Arial SHA256（缺失为 `None`）。
fn write_fixture(cases: &Map<String, Value>, font_sha: Option<&str>) {
    let mut fonts = Map::new();
    if let Some(sha) = font_sha {
        fonts.insert(String::from("arial.ttf"), Value::String(sha.to_owned()));
    }
    let fixture = json!({
        "environment": environment(),
        "fonts": fonts,
        "cases": cases,
    });
    let path = fixture_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("创建 PDF Golden 目录");
    }
    let text = serde_json::to_string_pretty(&fixture).expect("序列化 PDF Golden");
    fs::write(&path, format!("{text}\n")).expect("写入 PDF Golden");
    eprintln!("已更新 {}", path.display());
}

/// 空计划与空页不 panic；非法页面尺寸返回错误。
#[test]
fn should_not_panic_on_empty_plan() {
    let (_dir, fonts) = empty_registry("empty-plan");
    let empty_page = make_plan(Vec::new(), 0);
    let bytes = render_pdf(&empty_page, &fonts).expect("空页应生成 PDF");
    let summary = summarize(&bytes).expect("空页 PDF 应可回读");
    assert_eq!(summary.pages, 1);
    assert_eq!(summary.text_runs, 0);
    assert_eq!(summary.images, 0);

    let no_pages = RenderPlan {
        mode: CoordinateMode::LegacyPdf,
        page_width_pt: PAGE_W,
        page_height_pt: PAGE_H,
        pages: Vec::new(),
    };
    let bytes = render_pdf(&no_pages, &fonts).expect("零页计划应生成 PDF");
    let summary = summarize(&bytes).expect("零页 PDF 应可回读");
    assert_eq!(summary.pages, 0);
    assert!(summary.page_sizes.is_empty());
    assert!(summary.rotation.is_empty());

    let mut invalid = make_plan(Vec::new(), 0);
    invalid.page_width_pt = f32::NAN;
    assert!(render_pdf(&invalid, &fonts).is_err());
    invalid.page_width_pt = 0.0;
    assert!(render_pdf(&invalid, &fonts).is_err());
    let mut invalid = make_plan(Vec::new(), 0);
    invalid.page_height_pt = f32::INFINITY;
    assert!(render_pdf(&invalid, &fonts).is_err());
}

/// 空模板 + 空数据按源语义生成单页 PDF。
#[test]
fn should_generate_single_page_for_empty_template() {
    let (_dir, fonts) = empty_registry("empty-template");
    let panel = minimal_panel();
    let plan = legacy_plan(&panel, &[], &fonts);
    assert_eq!(plan.pages.len(), 1);
    let bytes = render_pdf(&plan, &fonts).expect("空模板应生成 PDF");
    let summary = summarize(&bytes).expect("空模板 PDF 应可回读");
    assert_eq!(summary.pages, 1);
    assert_eq!(summary.rotation, vec![0]);
    let (width, height) = summary.page_sizes[0];
    assert!((width - 595.2756).abs() < 0.01, "页宽 {width}");
    assert!((height - 841.8898).abs() < 0.01, "页高 {height}");
}

/// 嵌入 TTF 并绘制 glyph run；字体名稳定可回读。
#[test]
fn should_embed_ttf_and_draw_glyph_runs() {
    let fixture = read_fixture();
    let Some((_dir, registry, primary)) = arial_registry(&fixture, false) else {
        eprintln!("SKIP should_embed_ttf_and_draw_glyph_runs: 缺少可用 Arial");
        return;
    };
    let plan = text_embedded_case(&registry, primary);
    let bytes = render_pdf(&plan, &registry).expect("文本 PDF 应生成");
    let summary = summarize(&bytes).expect("文本 PDF 应可回读");
    assert_eq!(summary.pages, 1);
    assert_eq!(summary.fonts, vec![String::from("Arial-0")]);
    assert_eq!(summary.text_runs, 3, "两行普通文本 + 一行粗斜体旋转文本");
    assert_eq!(summary.images, 0);
}

/// 字体字节缺失时回退内置 Courier 并告警（不中断渲染）。
#[test]
fn should_fallback_to_courier_when_font_missing() {
    let (_dir, fonts) = empty_registry("courier");
    let plan = make_plan(
        vec![DrawItem::Text {
            layout: synthetic_layout("Hi"),
            color: BLACK,
        }],
        0,
    );
    let bytes = render_pdf(&plan, &fonts).expect("缺字体应生成 PDF");
    let summary = summarize(&bytes).expect("缺字体 PDF 应可回读");
    assert_eq!(summary.fonts, vec![String::from("Courier")]);
    assert_eq!(summary.text_runs, 1);
    assert_eq!(summary.images, 0);
}

/// 图片与条码以图像 XObject 落盘（条码码文字单独文本 run）。
#[test]
fn should_render_images_and_barcodes_as_xobjects() {
    let (_dir, fonts) = empty_registry("xobjects");
    let image = RgbaImage::from_pixel(3, 2, Rgba([10, 20, 30, 255]));
    let barcode = RgbaImage::from_pixel(8, 4, Rgba(BLACK));
    let plan = make_plan(
        vec![
            DrawItem::Image {
                rect: RectPt {
                    x: 10.0,
                    y: 10.0,
                    w: 60.0,
                    h: 40.0,
                },
                image,
            },
            DrawItem::Barcode {
                rect: RectPt {
                    x: 10.0,
                    y: 80.0,
                    w: 80.0,
                    h: 40.0,
                },
                image: barcode,
                text: vec![synthetic_layout("123")],
            },
        ],
        0,
    );
    let bytes = render_pdf(&plan, &fonts).expect("图像 PDF 应生成");
    let summary = summarize(&bytes).expect("图像 PDF 应可回读");
    assert_eq!(summary.images, 2);
    assert_eq!(summary.text_runs, 1);
    assert_eq!(summary.fonts, vec![String::from("Courier")]);
}

/// 多页共享同一份文档级 XObject 字典时，图像数按文档去重而不是逐页累计。
#[test]
fn should_count_images_across_pages_once() {
    let (_dir, fonts) = empty_registry("xobjects-pages");
    let page = |x: f32| PagePlan {
        items: vec![DrawItem::Image {
            rect: RectPt {
                x,
                y: 10.0,
                w: 20.0,
                h: 20.0,
            },
            image: RgbaImage::from_pixel(2, 2, Rgba(BLACK)),
        }],
        rotation: 0,
    };
    let plan = RenderPlan {
        mode: CoordinateMode::LegacyPdf,
        page_width_pt: PAGE_W,
        page_height_pt: PAGE_H,
        pages: vec![page(10.0), page(40.0)],
    };
    let bytes = render_pdf(&plan, &fonts).expect("多页图像 PDF 应生成");
    let summary = summarize(&bytes).expect("多页图像 PDF 应可回读");
    assert_eq!(summary.pages, 2);
    assert_eq!(
        summary.images, 2,
        "两页各一张图应计 2 张而不是逐页累计 4 张"
    );
}

/// 90 度条码：码文字按源的旋转基线公式随条码方向绘制（不再是未旋转坐标）。
#[test]
fn should_rotate_barcode_text_like_source() {
    let fixture = read_fixture();
    let Some((_dir, registry, _primary)) = arial_registry(&fixture, false) else {
        eprintln!("SKIP should_rotate_barcode_text_like_source: 缺少可用 Arial");
        return;
    };
    let mut panel = minimal_panel();
    panel.model_list = Some(vec![PrintModel {
        classify: Some("barcode".to_owned()),
        left: 10,
        top: 20,
        width: 20,
        height: 20,
        code_text: Some("ABC123".to_owned()),
        code_format: Some("CODE_128".to_owned()),
        code_width: 200,
        code_height: 100,
        code_text_size: 10,
        rotate: 90,
        ..PrintModel::default()
    }]);
    let plan = legacy_plan(&panel, &[PrintData::new()], &registry);
    let barcode = plan.pages[0]
        .items
        .iter()
        .find_map(|item| match item {
            DrawItem::Barcode { text, .. } => Some(text),
            _ => None,
        })
        .expect("应生成条码绘制项");
    assert_eq!(barcode[0].style.rotate, 90, "码文字应随条码旋转");
    assert!(!barcode[0].lines[0].glyphs.is_empty());
    let summary = summarize(&render_pdf(&plan, &registry).expect("旋转条码 PDF")).expect("回读");
    assert_eq!(summary.text_runs, 1);
    assert_eq!(summary.images, 1);
}

/// 页面 /Rotate 与 plan 的 rotation 逐页一致（含非 90 整数倍）。
#[test]
fn should_write_page_rotation() {
    let (_dir, fonts) = empty_registry("rotation");
    let plan = rotation_case();
    let bytes = render_pdf(&plan, &fonts).expect("旋转 PDF 应生成");
    let summary = summarize(&bytes).expect("旋转 PDF 应可回读");
    assert_eq!(summary.pages, 5);
    assert_eq!(summary.rotation, vec![0, 90, 180, 270, 45]);
    for (width, height) in &summary.page_sizes {
        assert!((*width - PAGE_W).abs() < 0.01, "页宽 {width}");
        assert!((*height - PAGE_H).abs() < 0.01, "页高 {height}");
    }
}

/// 数据分页与表格多行分页：PDF 页数等于 plan 页数（含表头固定/首页隐藏）。
#[test]
fn should_paginate_like_source() {
    let (_dir, fonts) = empty_registry("pagination");

    let mut multi = minimal_panel();
    multi.print_attribute = Some(PrintAttribute {
        print_paper_col_num: Some(2),
        print_paper_row_num: Some(2),
        ..multi.print_attribute.clone().unwrap_or_default()
    });
    let datas = vec![PrintData::new(); 5];
    let plan = legacy_plan(&multi, &datas, &fonts);
    assert_eq!(plan.pages.len(), 2, "2×2 布局 5 条数据应分 2 页");
    let summary = summarize(&render_pdf(&plan, &fonts).expect("分页 PDF")).expect("回读");
    assert_eq!(summary.pages, 2);

    for (label, head_fix, hidden) in [
        ("default", 0, 0),
        ("head_fix", 1, 0),
        ("first_hidden", 0, 1),
    ] {
        let mut panel = minimal_panel();
        panel.table_head_fix = head_fix;
        panel.first_page_table_head_hidden = hidden;
        panel.model_list = Some(vec![table_model()]);
        let plan = legacy_plan(&panel, &[table_data(12)], &fonts);
        assert!(plan.pages.len() > 1, "{label} 12 行表格应跨页");
        let summary = summarize(&render_pdf(&plan, &fonts).expect("表格 PDF")).expect("回读");
        assert_eq!(summary.pages, plan.pages.len(), "{label} 页数应等于 plan");
    }
}

/// 同一计划两次渲染的结构摘要一致（元数据/资源 ID 不进摘要）。
#[test]
fn should_be_deterministic() {
    let (_dir, fonts) = empty_registry("deterministic");
    let plan = shapes_case();
    let first = summarize(&render_pdf(&plan, &fonts).expect("首次渲染")).expect("回读");
    let second = summarize(&render_pdf(&plan, &fonts).expect("二次渲染")).expect("回读");
    assert_eq!(first, second);
    assert_eq!(summary_json(&first), summary_json(&second));
}

/// 结构 Golden：页数/尺寸/旋转/操作数/图像/字体/文本 run 数逐值比较。
#[test]
fn should_match_pdf_structure_goldens() {
    let update = env::var("UPDATE_PDF_GOLDEN").as_deref() == Ok("1");
    let fixture = read_fixture();
    let expected_environment = environment();
    if !update && !fixture["environment"].is_null() {
        assert_eq!(
            fixture["environment"], expected_environment,
            "PDF 依赖版本与 Golden 不一致，请设置 UPDATE_PDF_GOLDEN=1 重生成"
        );
    }
    let Some((_dir, registry, primary)) = arial_registry(&fixture, update) else {
        eprintln!("SKIP 文本结构 Golden：缺少可用 Arial");
        let (_dir, fonts) = empty_registry("golden-no-font");
        // 无字体环境仍校验非文本用例，避免整体跳过。
        let cases = golden_cases(&fonts, None);
        if update {
            return;
        }
        for (name, plan) in cases {
            let summary = summarize(&render_pdf(&plan, &fonts).expect("渲染")).expect("回读");
            let actual = summary_json(&summary);
            let expected = &fixture["cases"][name];
            assert!(!expected.is_null(), "Golden 缺少用例 {name}");
            assert_eq!(&actual, expected, "用例 {name} 结构不一致");
        }
        return;
    };
    let cases = golden_cases(&registry, Some(primary));
    let mut actual_cases = Map::new();
    for (name, plan) in &cases {
        let bytes = render_pdf(plan, &registry).expect("渲染 Golden 用例");
        let summary = summarize(&bytes).expect("回读 Golden 用例");
        actual_cases.insert((*name).to_owned(), summary_json(&summary));
    }
    if update {
        write_fixture(&actual_cases, file_sha256(&arial_path()).as_deref());
        return;
    }
    assert_eq!(
        fixture["environment"], expected_environment,
        "PDF 依赖版本与 Golden 不一致，请设置 UPDATE_PDF_GOLDEN=1 重生成"
    );
    for (name, actual) in &actual_cases {
        let expected = &fixture["cases"][name];
        assert!(!expected.is_null(), "Golden 缺少用例 {name}");
        assert_eq!(actual, expected, "用例 {name} 结构不一致");
    }
}
