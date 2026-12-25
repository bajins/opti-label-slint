//! 光栅后端像素 Golden 与语义测试。
//!
//! 像素 Golden 为 Rust 自建基线（tiny-skia/cosmic-text 栅格化，同一依赖版本与同一字体文件
//! 逐像素 0 容差）；Golden 记录依赖版本与本机字体 SHA256，版本或字体不符时文本用例跳过并
//! 打印原因，不伪造通过。设置环境变量 `UPDATE_RASTER_GOLDEN=1` 时由同一用例重写基线。
//! 语义断言覆盖空页、DPI 缩放、尺寸溢出、确定性、needPrint 跳过与移除组件等价、
//! `preValue=null` 不抛异常、文本旋转朝向与缺字体回退。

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
use ol_print::raster::render_plan;
use ol_print::render::{
    BorderType, CoordinateMode, DrawItem, PagePlan, PathCommand, RectPt, RenderInput, RenderPlan,
    StrokeStyle, build_plan_graphics, build_plan_legacy,
};
use ol_print::text::{TextAlign, TextLayout, TextStyle, TextVAlign, layout_text};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// 像素 Golden 用例页宽（pt）。
const PAGE_W: f32 = 200.0;
/// 像素 Golden 用例页高（pt）。
const PAGE_H: f32 = 100.0;
/// 黑色。
const BLACK: [u8; 4] = [0, 0, 0, 255];
/// 不透明白。
const WHITE: [u8; 4] = [255, 255, 255, 255];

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
        let path = env::temp_dir().join(format!("ol-print-raster-{}-{seq}-{label}", process::id()));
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
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/raster/golden.json")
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

/// 构造只含 Arial 的临时字体注册表；字体缺失或与 Golden 记录的 SHA 不符时返回 `None`。
///
/// 形参 `fixture`：Golden 基线（提供字体 SHA 闸门）；
/// 形参 `allow_font_mismatch`：更新基线时忽略 SHA 闸门（否则无法换字体重建文本基线）。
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
        eprintln!("SKIP 文本像素用例：Arial SHA256 不符（记录 {expected}，实际 {sha}）");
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

/// 读取 Cargo.lock 中指定包块的 `dependencies` 条目（`名称` 或 `名称 版本`）。
///
/// 形参 `lock`：Cargo.lock 文本；`package`：包名。
fn package_dependencies(lock: &str, package: &str) -> Vec<String> {
    let mut entries = Vec::new();
    let mut in_package = false;
    let mut in_dependencies = false;
    for line in lock.lines() {
        let trimmed = line.trim();
        if trimmed == "[[package]]" {
            in_package = false;
            in_dependencies = false;
            continue;
        }
        if !in_package {
            if trimmed == format!("name = \"{package}\"") {
                in_package = true;
            }
            continue;
        }
        if !in_dependencies {
            if trimmed == "dependencies = [" {
                in_dependencies = true;
            }
            continue;
        }
        if trimmed == "]" {
            break;
        }
        entries.push(trimmed.trim_matches(|ch| ch == '"' || ch == ',').to_owned());
    }
    entries
}

/// 取 Cargo.lock 中某包的唯一版本；多版本时返回第一个。
///
/// 形参 `lock`：Cargo.lock 文本；`name`：包名。
fn unique_version(lock: &str, name: &str) -> Option<String> {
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

/// 从依赖条目解析版本：`名称 版本` 直接取值，否则回退该包在 lock 中的唯一版本。
///
/// 形参 `lock`：Cargo.lock 文本；`entry`：依赖条目；`dependency`：包名。
fn entry_version(lock: &str, entry: &str, dependency: &str) -> Option<String> {
    if let Some(version) = entry.strip_prefix(&format!("{dependency} ")) {
        return Some(version.to_owned());
    }
    unique_version(lock, dependency)
}

/// 解析 Cargo.lock 中某包的依赖版本。
///
/// 形参 `lock`：Cargo.lock 文本；`package`：宿主包名；`dependency`：依赖包名。
fn dependency_of(lock: &str, package: &str, dependency: &str) -> Option<String> {
    package_dependencies(lock, package)
        .iter()
        .find(|entry| entry.as_str() == dependency || entry.starts_with(&format!("{dependency} ")))
        .and_then(|entry| entry_version(lock, entry, dependency))
}

/// 解析 Cargo.lock 中 ol-print 的直接依赖版本。
///
/// 形参 `lock`：Cargo.lock 文本；`dependency`：依赖包名。
fn dependency_version(lock: &str, dependency: &str) -> Option<String> {
    dependency_of(lock, "ol-print", dependency)
}

/// 记录并校验栅格依赖版本（Golden 与版本绑定；升级依赖必须重生成基线）。
fn environment() -> Value {
    let lock = include_str!("../../../Cargo.lock");
    json!({
        "tiny-skia": dependency_version(lock, "tiny-skia"),
        "cosmic-text": dependency_version(lock, "cosmic-text"),
        "fontdb": dependency_version(lock, "fontdb"),
        "image": dependency_version(lock, "image"),
        // swash 为 cosmic-text 的传递依赖，取其实际解析版本。
        "swash": dependency_of(lock, "cosmic-text", "swash"),
    })
}

/// 像素哈希：页宽/页高（小端 u32）与 RGBA 原始字节的 SHA256。
///
/// 形参 `image`：页面图像。
fn pixel_hash(image: &RgbaImage) -> String {
    let mut hasher = Sha256::new();
    hasher.update(image.width().to_le_bytes());
    hasher.update(image.height().to_le_bytes());
    hasher.update(image.as_raw());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// 构造单页渲染计划。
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

/// 构造虚线描边。
///
/// 形参 `width`：线宽（pt）；`dash`：实/空交替长度（pt）。
fn dashed(width: f32, dash: Vec<f32>) -> StrokeStyle {
    StrokeStyle {
        width,
        color: BLACK,
        dash: Some(dash),
    }
}

/// 空页计划。
fn blank_plan() -> RenderPlan {
    make_plan(Vec::new(), 0)
}

/// 矩形填充/描边/圆角用例。
fn rect_case() -> RenderPlan {
    make_plan(
        vec![
            DrawItem::Rect {
                rect: RectPt {
                    x: 20.0,
                    y: 20.0,
                    w: 80.0,
                    h: 40.0,
                },
                fill: Some([220, 30, 30, 255]),
                stroke: None,
                radius: 0.0,
            },
            DrawItem::Rect {
                rect: RectPt {
                    x: 30.0,
                    y: 30.0,
                    w: 90.0,
                    h: 50.0,
                },
                fill: None,
                stroke: Some(solid(2.0)),
                radius: 0.0,
            },
            DrawItem::Rect {
                rect: RectPt {
                    x: 130.0,
                    y: 20.0,
                    w: 60.0,
                    h: 40.0,
                },
                fill: Some([20, 120, 220, 255]),
                stroke: Some(solid(1.0)),
                // 半径超过短边一半：按 min(w,h)/2 收敛。
                radius: 100.0,
            },
        ],
        0,
    )
}

/// 线（实线/虚线）用例。
fn line_case() -> RenderPlan {
    make_plan(
        vec![
            DrawItem::Line {
                from: (10.0, 20.0),
                to: (190.0, 20.0),
                stroke: solid(1.0),
            },
            DrawItem::Line {
                from: (10.0, 50.0),
                to: (190.0, 50.0),
                stroke: dashed(3.0, vec![8.0, 4.0]),
            },
            DrawItem::Line {
                from: (100.0, 10.0),
                to: (100.0, 90.0),
                stroke: dashed(2.0, vec![5.0, 5.0]),
            },
        ],
        0,
    )
}

/// 路径（三次贝塞尔，模拟椭圆/波浪）用例。
fn path_case() -> RenderPlan {
    make_plan(
        vec![DrawItem::Path {
            commands: vec![
                PathCommand::MoveTo(20.0, 50.0),
                PathCommand::CubicTo(40.0, 10.0, 60.0, 90.0, 80.0, 50.0),
                PathCommand::CubicTo(100.0, 10.0, 120.0, 90.0, 140.0, 50.0),
                PathCommand::LineTo(180.0, 50.0),
            ],
            fill: Some([40, 180, 90, 255]),
            stroke: Some(solid(1.5)),
        }],
        0,
    )
}

/// 椭圆/波浪线/箭头三角路径用例（ops 把这些图元都表达为 Path）。
fn ellipse_wave_arrow_case() -> RenderPlan {
    // 椭圆四段三次贝塞尔（控制点系数 4/3×(√2−1)，与源 PdfBoxUtil.ellipse 一致）。
    const BEZIER: f32 = 0.552_284_8;
    let (cx, cy, rx, ry) = (50.0, 50.0, 30.0, 20.0);
    let (ox, oy) = (BEZIER * rx, BEZIER * ry);
    let ellipse = vec![
        PathCommand::MoveTo(cx + rx, cy),
        PathCommand::CubicTo(cx + rx, cy + oy, cx + ox, cy + ry, cx, cy + ry),
        PathCommand::CubicTo(cx - ox, cy + ry, cx - rx, cy + oy, cx - rx, cy),
        PathCommand::CubicTo(cx - rx, cy - oy, cx - ox, cy - ry, cx, cy - ry),
        PathCommand::CubicTo(cx + ox, cy - ry, cx + rx, cy - oy, cx + rx, cy),
    ];
    let wave = vec![
        PathCommand::MoveTo(100.0, 50.0),
        PathCommand::CubicTo(110.0, 20.0, 130.0, 20.0, 140.0, 50.0),
        PathCommand::CubicTo(150.0, 80.0, 170.0, 80.0, 180.0, 50.0),
    ];
    let arrow = vec![
        PathCommand::MoveTo(120.0, 75.0),
        PathCommand::LineTo(180.0, 75.0),
        PathCommand::LineTo(170.0, 70.0),
        PathCommand::LineTo(180.0, 75.0),
        PathCommand::LineTo(170.0, 80.0),
        PathCommand::LineTo(120.0, 75.0),
    ];
    make_plan(
        vec![
            DrawItem::Path {
                commands: ellipse,
                fill: Some([50, 140, 230, 255]),
                stroke: Some(solid(1.0)),
            },
            DrawItem::Path {
                commands: wave,
                fill: None,
                stroke: Some(solid(2.0)),
            },
            DrawItem::Path {
                commands: arrow,
                fill: Some([240, 180, 20, 255]),
                stroke: Some(solid(1.0)),
            },
        ],
        0,
    )
}

/// 表格边框四种类型用例。
fn table_case() -> RenderPlan {
    let mut items = Vec::new();
    for (index, border_type) in [
        BorderType::FourLine,
        BorderType::ThreeLine,
        BorderType::NoBottom,
        BorderType::OnlyLeftRight,
    ]
    .into_iter()
    .enumerate()
    {
        items.push(DrawItem::TableBorder {
            rect: RectPt {
                x: 10.0 + index as f32 * 48.0,
                y: 20.0,
                w: 40.0,
                h: 60.0,
            },
            border_type,
            stroke: solid(2.0),
        });
    }
    make_plan(items, 0)
}

/// 半透明图片拉伸用例（验证 alpha 混合）。
fn image_case() -> RenderPlan {
    let image = RgbaImage::from_fn(4, 4, |x, y| {
        if (x + y) % 2 == 0 {
            Rgba([255, 0, 0, 255])
        } else {
            Rgba([0, 127, 255, 128])
        }
    });
    make_plan(
        vec![DrawItem::Image {
            rect: RectPt {
                x: 20.0,
                y: 20.0,
                w: 80.0,
                h: 50.0,
            },
            image,
        }],
        0,
    )
}

/// 基础文本样式。
///
/// 形参 `rotate`：旋转角。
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

/// 把排版结转到绝对坐标的绘制项（组件盒原点为 0，无需平移）。
///
/// 形参 `layout`：排版结果。
fn text_item(layout: TextLayout) -> DrawItem {
    DrawItem::Text {
        layout,
        color: BLACK,
    }
}

/// 明文文本用例。
fn text_plain_case(registry: &FontRegistry, primary: FontId) -> RenderPlan {
    let layout = layout_text("Hello 123", &text_style(0), registry, Some(primary));
    make_plan(vec![text_item(layout)], 0)
}

/// 粗体 + 斜体 + 下划文本用例。
fn text_styled_case(registry: &FontRegistry, primary: FontId) -> RenderPlan {
    let mut style = text_style(0);
    style.bold = true;
    style.italic = true;
    style.underline = true;
    let layout = layout_text("BoldItalic", &style, registry, Some(primary));
    make_plan(vec![text_item(layout)], 0)
}

/// 90/270 度旋转文本用例。
///
/// 形参 `rotate`：旋转角（90 或 270）。
fn text_rotated_case(registry: &FontRegistry, primary: FontId, rotate: i32) -> RenderPlan {
    let layout = layout_text("AAAA", &text_style(rotate), registry, Some(primary));
    make_plan(vec![text_item(layout)], 0)
}

/// 粗体 + 斜体 + 90/270 旋转文本用例（锁定 PDFBox 先旋转后剪切的矩阵顺序）。
///
/// 形参 `rotate`：旋转角（90 或 270）。
fn text_bold_italic_rotated_case(
    registry: &FontRegistry,
    primary: FontId,
    rotate: i32,
) -> RenderPlan {
    let mut style = text_style(rotate);
    style.bold = true;
    style.italic = true;
    let layout = layout_text("BoldItalic", &style, registry, Some(primary));
    make_plan(vec![text_item(layout)], 0)
}

/// 条码位图 + 码文字用例。
fn barcode_case(registry: &FontRegistry, primary: FontId) -> RenderPlan {
    let image = RgbaImage::from_fn(8, 8, |x, _| {
        if x % 2 == 0 {
            Rgba([0, 0, 0, 255])
        } else {
            Rgba(WHITE)
        }
    });
    let mut style = text_style(0);
    style.font_size = 10.0;
    style.box_w = 80.0;
    style.box_h = 20.0;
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

/// 页旋转用例。
fn page_rotation_case() -> RenderPlan {
    let mut plan = make_plan(
        vec![DrawItem::Rect {
            rect: RectPt {
                x: 10.0,
                y: 10.0,
                w: 100.0,
                h: 60.0,
            },
            fill: Some([10, 200, 120, 255]),
            stroke: Some(solid(2.0)),
            radius: 0.0,
        }],
        90,
    );
    plan.page_width_pt = 120.0;
    plan.page_height_pt = 80.0;
    plan
}

/// 渲染单个 Golden 用例并返回像素哈希。
///
/// 形参 `plan`：渲染计划；`dpi`：目标 DPI。
fn render_hash(plan: &RenderPlan, dpi: f32) -> String {
    let pages = render_plan(plan, dpi).expect("光栅渲染应成功");
    assert_eq!(pages.len(), 1, "Golden 用例应为单页");
    pixel_hash(&pages[0])
}

/// 像素 Golden：全部用例逐像素 SHA256 比对；`UPDATE_RASTER_GOLDEN=1` 时重写基线。
#[test]
fn should_match_raster_pixel_goldens() {
    let mut fixture = read_fixture();
    let update = env::var("UPDATE_RASTER_GOLDEN").as_deref() == Ok("1");
    let fonts = arial_registry(&fixture, update);
    let mut cases: Vec<(&str, RenderPlan)> = vec![
        ("blank_page", blank_plan()),
        ("rect_fill_stroke_radius", rect_case()),
        ("line_dash", line_case()),
        ("path_cubic", path_case()),
        ("ellipse_wave_arrow", ellipse_wave_arrow_case()),
        ("table_borders", table_case()),
        ("image_alpha", image_case()),
        ("page_rotation_90", page_rotation_case()),
    ];
    if let Some((_dir, registry, primary)) = &fonts {
        cases.push(("text_plain", text_plain_case(registry, *primary)));
        cases.push((
            "text_bold_italic_underline",
            text_styled_case(registry, *primary),
        ));
        cases.push(("text_rotate_90", text_rotated_case(registry, *primary, 90)));
        cases.push((
            "text_rotate_270",
            text_rotated_case(registry, *primary, 270),
        ));
        cases.push((
            "text_bold_italic_rotate_90",
            text_bold_italic_rotated_case(registry, *primary, 90),
        ));
        cases.push((
            "text_bold_italic_rotate_270",
            text_bold_italic_rotated_case(registry, *primary, 270),
        ));
        cases.push(("barcode_image_text", barcode_case(registry, *primary)));
    } else {
        eprintln!("SKIP 文本/条码像素用例：缺少 Arial 或字体 SHA 与 Golden 不符");
    }

    if update {
        let mut hashes = serde_json::Map::new();
        for (name, plan) in &cases {
            hashes.insert((*name).to_owned(), Value::String(render_hash(plan, 72.0)));
        }
        fixture["environment"] = environment();
        fixture["fonts"] = json!({
            "arial.ttf": file_sha256(&arial_path()),
        });
        fixture["cases"] = Value::Object(hashes);
        let text = serde_json::to_string_pretty(&fixture).expect("序列化 Golden");
        fs::create_dir_all(fixture_path().parent().expect("Golden 目录"))
            .expect("创建 Golden 目录");
        fs::write(fixture_path(), format!("{text}\n")).expect("写入 Golden");
        return;
    }

    assert_eq!(
        fixture["environment"],
        environment(),
        "栅格依赖版本已变化：请运行 UPDATE_RASTER_GOLDEN=1 重生成像素基线"
    );
    let stored = fixture["cases"]
        .as_object()
        .expect("Golden 缺少 cases 对象");
    for (name, plan) in cases {
        let expected = stored
            .get(name)
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("Golden 缺少用例 {name}：运行 UPDATE_RASTER_GOLDEN=1 生成"));
        assert_eq!(
            render_hash(&plan, 72.0),
            expected,
            "用例 {name} 像素哈希与基线不一致"
        );
    }
}

/// 空页：白底不透明，`dpi<=0` 按 96 缩放。
#[test]
fn should_render_blank_page_white() {
    let plan = blank_plan();
    let pages = render_plan(&plan, 72.0).expect("渲染空页");
    assert_eq!((pages[0].width(), pages[0].height()), (200, 100));
    assert!(pages[0].pixels().all(|pixel| pixel.0 == WHITE));

    // dpi<=0 回退 96：200×96/72=266.67→267，100×96/72=133.33→133。
    let pages = render_plan(&plan, 0.0).expect("默认 DPI 渲染");
    assert_eq!((pages[0].width(), pages[0].height()), (267, 133));
    assert!(pages[0].pixels().all(|pixel| pixel.0 == WHITE));
}

/// DPI 缩放：96/203 的页面像素尺寸按 `round(pt*dpi/72)`。
#[test]
fn should_scale_with_dpi() {
    let mut plan = blank_plan();
    plan.page_width_pt = 595.2;
    plan.page_height_pt = 841.8;
    let pages = render_plan(&plan, 96.0).expect("96 DPI 渲染");
    assert_eq!((pages[0].width(), pages[0].height()), (794, 1122));
    let pages = render_plan(&plan, 203.0).expect("203 DPI 渲染");
    assert_eq!((pages[0].width(), pages[0].height()), (1678, 2373));
}

/// 非法页面尺寸/超大 DPI 返回 AppError，不 panic。
#[test]
fn should_reject_invalid_page_sizes() {
    let mut plan = blank_plan();
    plan.page_width_pt = 0.0;
    assert!(render_plan(&plan, 72.0).is_err());
    plan.page_width_pt = f32::NAN;
    assert!(render_plan(&plan, 72.0).is_err());
    plan.page_width_pt = f32::MAX;
    assert!(render_plan(&plan, 72.0).is_err());
    // 10 万 pt 页在 100 万 DPI 下约 1.4 万亿像素，必须报错而非分配。
    plan.page_width_pt = 100_000.0;
    plan.page_height_pt = 100_000.0;
    assert!(render_plan(&plan, 1_000_000.0).is_err());
}

/// 同一计划两次渲染逐字节一致。
#[test]
fn should_be_deterministic() {
    let plan = {
        let mut plan = rect_case();
        let mut line = line_case();
        plan.pages[0].items.append(&mut line.pages[0].items);
        let mut image = image_case();
        plan.pages[0].items.append(&mut image.pages[0].items);
        plan
    };
    let first = render_plan(&plan, 96.0).expect("首次渲染");
    let second = render_plan(&plan, 96.0).expect("第二次渲染");
    assert_eq!(first, second);
}

/// 构造固定 100×100mm、单行单列、零边距、缩放 1 的打印属性。
fn attribute() -> PrintAttribute {
    PrintAttribute {
        print_paper_width: Some(100.0),
        print_paper_height: Some(100.0),
        print_left_margin: Some(0),
        print_top_margin: Some(0),
        print_paper_row_num: Some(1),
        print_paper_col_num: Some(1),
        print_paper_row_margin: Some(0),
        print_paper_col_margin: Some(0),
        print_orientation: Some("0".to_owned()),
        ..PrintAttribute::default()
    }
}

/// 构造 100×100mm 面板。
///
/// 形参 `models`：组件列表。
fn panel(models: Vec<PrintModel>) -> PrintPanel {
    PrintPanel {
        paper_width: 100.0,
        paper_height: 100.0,
        paper_scale: 1,
        model_list: Some(models),
        model_parameter_list: Some(Vec::new()),
        print_attribute: Some(attribute()),
        ..PrintPanel::default()
    }
}

/// 构造组件模型（坐标/尺寸单位 mm）。
///
/// 形参 `classify`：组件类型；`left`/`top`/`width`/`height`：模板几何。
fn model(classify: &str, left: i32, top: i32, width: i32, height: i32) -> PrintModel {
    PrintModel {
        classify: Some(classify.to_owned()),
        left,
        top,
        width,
        height,
        ..PrintModel::default()
    }
}

/// 空字体注册表（目录不存在，仅测试图形组件）。
fn empty_fonts() -> FontRegistry {
    FontRegistry::discover(&FontConfig {
        fonts_dir: env::temp_dir().join("ol-print-raster-no-fonts"),
        fonts_default: String::new(),
        fonts_optional: String::new(),
        use_ttf: true,
        system_font_dirs: Vec::new(),
    })
}

/// 构造渲染输入。
///
/// 形参 `panel`：模板；`datas`：数据行；`ctx`：打印上下文。
fn render_input<'a>(
    panel: &'a PrintPanel,
    datas: &'a [PrintData],
    ctx: &'a PdfPrintContext,
) -> RenderInput<'a> {
    RenderInput {
        panel,
        datas,
        ctx,
        page_width_mm: 100.0,
        page_height_mm: 100.0,
    }
}

/// `needPrint=N` 组件与移除该组件的像素结果一致。
#[test]
fn should_render_needprint_skip_like_removed_component() {
    let box_a = model("box", 10, 10, 50, 30);
    let mut box_b = model("box", 20, 50, 60, 40);
    box_b.border = true;
    box_b.border_width = 1;
    box_b.border_color = Some("#FF0000".to_owned());
    box_b.border_line_solid = true;
    box_b.need_print = Some("N".to_owned());

    let fonts = empty_fonts();
    let ctx = PdfPrintContext::create_default();
    let datas: Vec<PrintData> = Vec::new();
    let with_skipped = panel(vec![box_a.clone(), box_b]);
    let removed = panel(vec![box_a]);
    let plan_skipped = build_plan_graphics(&render_input(&with_skipped, &datas, &ctx), &fonts)
        .expect("含跳过组件");
    let plan_removed =
        build_plan_graphics(&render_input(&removed, &datas, &ctx), &fonts).expect("移除组件");
    let image_skipped = render_plan(&plan_skipped, 72.0).expect("渲染含跳过组件");
    let image_removed = render_plan(&plan_removed, 72.0).expect("渲染移除组件");
    assert_eq!(image_skipped, image_removed);
}

/// `preValue=null` 的图片组件不抛异常，两次渲染一致。
#[test]
fn should_not_throw_on_null_image_prevalue() {
    let image = model("image", 10, 10, 40, 40);
    let fonts = empty_fonts();
    let ctx = PdfPrintContext::create_default();
    let datas: Vec<PrintData> = Vec::new();
    let template = panel(vec![image]);
    let plan = build_plan_graphics(&render_input(&template, &datas, &ctx), &fonts)
        .expect("图片为空应静默跳过");
    let first = render_plan(&plan, 72.0).expect("首次渲染");
    let second = render_plan(&plan, 72.0).expect("第二次渲染");
    assert_eq!(first, second);
}

/// 收集非白像素的包围盒（宽、高）。
///
/// 形参 `image`：页面图像。
fn ink_extent(image: &RgbaImage) -> (u32, u32) {
    let mut min_x = u32::MAX;
    let mut min_y = u32::MAX;
    let mut max_x = 0;
    let mut max_y = 0;
    let mut found = false;
    for (x, y, pixel) in image.enumerate_pixels() {
        if pixel.0 != WHITE {
            found = true;
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
    }
    if !found {
        return (0, 0);
    }
    (max_x - min_x + 1, max_y - min_y + 1)
}

/// 90 度文本竖排（高大于宽），0 度横排（宽大于高）。
#[test]
fn should_orient_rotated_text_along_component_box() {
    let fixture = read_fixture();
    let Some((_dir, registry, primary)) = arial_registry(&fixture, false) else {
        eprintln!("SKIP should_orient_rotated_text_along_component_box: 缺少 Arial");
        return;
    };
    let horizontal = render_plan(&text_plain_case(&registry, primary), 72.0).expect("横排渲染");
    let (w, h) = ink_extent(&horizontal[0]);
    assert!(w > h, "0 度文本应横排：{w}x{h}");

    let rotated = render_plan(&text_rotated_case(&registry, primary, 90), 72.0).expect("90 度渲染");
    let (w, h) = ink_extent(&rotated[0]);
    assert!(h > w, "90 度文本应竖排：{w}x{h}");

    let rotated =
        render_plan(&text_rotated_case(&registry, primary, 270), 72.0).expect("270 度渲染");
    let (w, h) = ink_extent(&rotated[0]);
    assert!(h > w, "270 度文本应竖排：{w}x{h}");
}

/// 未知字体标识回退系统 Arial（ASCII）；Arial 缺失时跳过文本但返回白页，不 panic。
#[test]
fn should_fallback_to_system_arial_for_unknown_face() {
    let fixture = read_fixture();
    let Some((_dir, registry, primary)) = arial_registry(&fixture, false) else {
        eprintln!("SKIP should_fallback_to_system_arial_for_unknown_face: 缺少 Arial");
        return;
    };
    let mut layout = layout_text("Arial", &text_style(0), &registry, Some(primary));
    // 模拟字体注册表失效：字体字节为空，后端只能按字符回退系统 Arial。
    layout.fonts.clear();
    for line in &mut layout.lines {
        for glyph in &mut line.glyphs {
            glyph.face = FontId(u32::MAX);
        }
    }
    let plan = make_plan(vec![text_item(layout)], 0);
    let pages = render_plan(&plan, 72.0).expect("缺字体时不得 panic");
    assert_eq!((pages[0].width(), pages[0].height()), (200, 100));
    if arial_path().is_file() {
        let (w, h) = ink_extent(&pages[0]);
        assert!(w > 0 && h > 0, "系统 Arial 回退应绘制 ASCII 文本");
    }
}

/// 半透明图片按 source-over 与白底混合。
#[test]
fn should_blend_image_alpha_over_white() {
    let pages = render_plan(&image_case(), 72.0).expect("图片渲染");
    let page = &pages[0];
    // 4×4 棋盘拉伸到 80×50：取源 (0,0) 红不透明与 (1,0) 半透明蓝的对应区域验证。
    let red = page.get_pixel(25, 25).0;
    assert_eq!(red, [255, 0, 0, 255]);
    let blended = page.get_pixel(45, 25).0;
    assert_eq!(blended[3], 255);
    assert!(
        blended[0] > 100 && blended[1] > 180 && blended[2] > 250 && blended[0] < 255,
        "半透明蓝应混合为浅蓝：{blended:?}"
    );
}

/// 表格边框：FourLine 四边着色、OnlyLeftRight 仅左右着色。
#[test]
fn should_stroke_table_border_types() {
    let pages = render_plan(&table_case(), 72.0).expect("表格边框渲染");
    let page = &pages[0];
    let cyan = |x: u32, y: u32| page.get_pixel(x, y).0 != WHITE;
    // FourLine：矩形 (10,20)-(50,80)，线宽 2 → 上/下/左/右中心线均内缩 1px。
    assert!(cyan(30, 21), "FourLine 上边线");
    assert!(cyan(30, 79), "FourLine 下边线");
    assert!(cyan(11, 50), "FourLine 左边线");
    assert!(cyan(49, 50), "FourLine 右边线");
    // OnlyLeftRight：矩形 (154,20)-(194,80)，无上下线。
    assert!(cyan(155, 50), "OnlyLeftRight 左边线");
    assert!(cyan(193, 50), "OnlyLeftRight 右边线");
    assert!(!cyan(175, 21), "OnlyLeftRight 不应有上边线");
    assert!(!cyan(175, 79), "OnlyLeftRight 不应有下边线");
}

/// 端到端：ops 生成的文本绘制项携带字体字节，光栅后端无需注册表即可渲染。
#[test]
fn should_render_ops_text_with_embedded_fonts() {
    let fixture = read_fixture();
    let Some((_dir, registry, _primary)) = arial_registry(&fixture, false) else {
        eprintln!("SKIP should_render_ops_text_with_embedded_fonts: 缺少 Arial");
        return;
    };
    let mut text = model("text", 10, 10, 80, 20);
    // 源 `text` 在绘制阶段截断 5 个 UTF-16 码元前缀，测试文本需带占位前缀。
    text.code_text = Some("PAD12Hello".to_owned());
    text.font_family = Some("Arial".to_owned());
    text.font_size = 10.0;
    text.font_color = Some("#000000".to_owned());
    let template = panel(vec![text]);
    let ctx = PdfPrintContext::create_default();
    let datas: Vec<PrintData> = Vec::new();
    let input = render_input(&template, &datas, &ctx);

    let legacy = build_plan_legacy(&input, &registry).expect("Legacy plan");
    let graphics = build_plan_graphics(&input, &registry).expect("Graphics plan");
    for plan in [legacy, graphics] {
        // 排版结果必须携带字体字节，且绘制项为文本。
        assert!(plan.pages[0].items.iter().any(|item| match item {
            DrawItem::Text { layout, .. } => {
                !layout.fonts.is_empty()
                    && !layout.fonts[0].data.is_empty()
                    && layout.style.box_w > 0.0
            }
            _ => false,
        }));
        let pages = render_plan(&plan, 72.0).expect("端到端文本渲染");
        let (w, h) = ink_extent(&pages[0]);
        assert!(w > 0 && h > 0, "文本应产生可见像素");
    }
}

/// 极端 glyph 坐标：超出安全范围时确定性跳过，不触发坐标溢出 panic。
#[test]
fn should_skip_extreme_glyph_coordinates_without_panicking() {
    let fixture = read_fixture();
    let Some((_dir, registry, primary)) = arial_registry(&fixture, false) else {
        eprintln!("SKIP should_skip_extreme_glyph_coordinates_without_panicking: 缺少 Arial");
        return;
    };
    let mut layout = layout_text("A", &text_style(0), &registry, Some(primary));
    assert!(
        layout.lines.iter().any(|line| !line.glyphs.is_empty()),
        "极端坐标用例必须包含可绘制字形"
    );
    for line in &mut layout.lines {
        for glyph in &mut line.glyphs {
            glyph.x = 1.0e20;
            glyph.y = 1.0e20;
        }
    }
    let plan = make_plan(vec![text_item(layout)], 0);
    let first = render_plan(&plan, 72.0).expect("极端坐标不得报错");
    let second = render_plan(&plan, 72.0).expect("第二次渲染");
    assert_eq!(first, second);
    assert!(
        first[0].pixels().all(|pixel| pixel.0 == WHITE),
        "超出安全范围的字形应被跳过"
    );
}
