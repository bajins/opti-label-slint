//! pdfium/resvg 光源 Golden 与语义测试。
//!
//! SVG 像素 Golden 为 Rust 自建基线（`usvg`/`resvg`/`tiny-skia`，同一依赖版本与同一字体
//! 逐像素 SHA256 比对 0 容差）；Golden 记录依赖版本与本机 `arial.ttf` SHA256，版本不符
//! 直接失败，字体缺失或 SHA 不符时文字用例跳过并打印原因（设置 `UPDATE_SOURCE_GOLDEN=1`
//! 由同一用例重建基线）。PDF 用例使用 Task 11 `render_pdf` 生成的字节回读：本机存在
//! `pdfium.dll`（仓库 `data/pdfium` 或环境变量 `OL_PDFIUM_DIR` 指定目录）时断言页数/像素
//! 尺寸/颜色；缺失时打印 SKIP 原因并跳过，不伪造通过。绑定失败路径在独立测试二进制
//! `source_pdf_binding.rs` 中验证（保证进程内尚未绑定动态库）。

use std::env;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicUsize, Ordering};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
use ol_core::error::AppError;
use ol_print::fonts::{FontConfig, FontRegistry};
use ol_print::pdf::render_pdf;
use ol_print::render::{CoordinateMode, DrawItem, PagePlan, RectPt, RenderPlan};
use ol_print::source::{rasterize_pdf, rasterize_svg};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

/// SVG Golden 用例画布尺寸（与样例 SVG 内在尺寸一致）。
const SVG_WIDTH: u32 = 120;
/// SVG Golden 用例画布高度。
const SVG_HEIGHT: u32 = 60;
/// 不含文字的 SVG 样例：红底矩形。
const SVG_RECT: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="120" height="60" viewBox="0 0 120 60"><rect x="8" y="8" width="40" height="20" fill="#e02020"/></svg>"##;
/// 矩形+文字的 SVG 样例（字体经系统字体库解析，Golden 以 Arial SHA256 闸门）。
const SVG_RECT_TEXT: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="120" height="60" viewBox="0 0 120 60"><rect x="8" y="8" width="40" height="20" fill="#e02020"/><text x="8" y="46" font-family="Arial" font-size="16" fill="#101010">Hi</text></svg>"##;

/// 测试临时目录序号，保证并行测试互不干扰。
static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

/// 测试独占临时目录，析构时尽力清理。
struct TempDir {
    /// 目录绝对路径。
    path: PathBuf,
}

impl TempDir {
    /// 创建带进程号与自增序号的临时目录。
    ///
    /// 形参 `label`：目录名后缀。
    fn new(label: &str) -> Self {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!("ol-print-source-{}-{seq}-{label}", process::id()));
        fs::create_dir_all(&path).expect("创建临时目录");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Golden 基线文件路径。
fn fixture_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/source/golden.json")
}

/// 读取 Golden 基线；文件不存在返回空对象（更新模式首次生成）。
fn read_fixture() -> Value {
    match fs::read_to_string(fixture_path()) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_else(|_| Value::Object(Map::new())),
        Err(_) => Value::Object(Map::new()),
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

/// Arial SHA256 闸门：字体缺失返回 `None`；非更新模式下与 Golden 记录不符也返回 `None`。
///
/// 形参 `fixture`：Golden 基线（提供已知字体 SHA）；
/// 形参 `update`：更新模式忽略 SHA 闸门（否则无法换字体重建基线）。
fn arial_gate(fixture: &Value, update: bool) -> Option<String> {
    let sha = file_sha256(&arial_path())?;
    if !update
        && let Some(expected) = fixture["fonts"]["arial.ttf"].as_str()
        && !expected.is_empty()
        && expected != sha
    {
        eprintln!("SKIP SVG 文本像素用例：Arial SHA256 不符（记录 {expected}，实际 {sha}）");
        return None;
    }
    Some(sha)
}

/// 像素哈希：宽/高（小端 u32）与 RGBA 原始字节的 SHA256。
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

/// Cargo.lock 中一个包块：名称、版本与依赖条目。
struct LockPackage {
    /// 包名。
    name: String,
    /// 包版本。
    version: String,
    /// `dependencies` 数组条目（形如 `image` 或 `resvg 0.51.0`）。
    dependencies: Vec<String>,
}

/// 解析 Cargo.lock 的包块列表（测试专用；依赖多版本并存时按版本定位）。
///
/// 形参 `lock`：Cargo.lock 文本。
fn parse_lock(lock: &str) -> Vec<LockPackage> {
    let mut packages = Vec::new();
    let mut current: Option<LockPackage> = None;
    let mut in_dependencies = false;
    for line in lock.lines() {
        let trimmed = line.trim();
        if trimmed == "[[package]]" {
            if let Some(package) = current.take() {
                packages.push(package);
            }
            current = Some(LockPackage {
                name: String::new(),
                version: String::new(),
                dependencies: Vec::new(),
            });
            in_dependencies = false;
            continue;
        }
        let Some(package) = current.as_mut() else {
            continue;
        };
        if in_dependencies {
            if trimmed == "]" {
                in_dependencies = false;
                continue;
            }
            package
                .dependencies
                .push(trimmed.trim_matches(|ch| ch == '"' || ch == ',').to_owned());
            continue;
        }
        if trimmed == "dependencies = [" {
            in_dependencies = true;
            continue;
        }
        if let Some(value) = trimmed.strip_prefix("name = \"") {
            package.name = value.trim_end_matches('"').to_owned();
        } else if let Some(value) = trimmed.strip_prefix("version = \"") {
            package.version = value.trim_end_matches('"').to_owned();
        }
    }
    if let Some(package) = current.take() {
        packages.push(package);
    }
    packages
}

/// 取指定包（可限定版本）对某个依赖的解析版本。
///
/// 依赖条目带版本（多版本并存）时直接采用；否则要求 lock 中该依赖唯一。
/// 形参 `packages`：Cargo.lock 包块；`package`：宿主包名；
/// `package_version`：宿主包版本（`None` 取第一个同名包）；`dependency`：依赖包名。
fn dependency_version(
    packages: &[LockPackage],
    package: &str,
    package_version: Option<&str>,
    dependency: &str,
) -> Option<String> {
    let host = packages.iter().find(|candidate| {
        candidate.name == package
            && package_version.is_none_or(|version| candidate.version == version)
    })?;
    let entry = host.dependencies.iter().find(|entry| {
        entry.as_str() == dependency || entry.starts_with(&format!("{dependency} "))
    })?;
    if let Some(version) = entry.strip_prefix(&format!("{dependency} ")) {
        return Some(version.to_owned());
    }
    let mut versions = packages
        .iter()
        .filter(|candidate| candidate.name == dependency)
        .map(|candidate| candidate.version.clone());
    let first = versions.next()?;
    if versions.next().is_none() {
        Some(first)
    } else {
        None
    }
}

/// ol-print 直接依赖版本。
///
/// 形参 `packages`：Cargo.lock 包块；`dependency`：依赖包名。
fn direct_dependency(packages: &[LockPackage], dependency: &str) -> Option<String> {
    dependency_version(packages, "ol-print", None, dependency)
}

/// 记录并校验 SVG 光源依赖版本（Golden 与版本绑定；升级依赖必须重生成基线）。
fn environment() -> Value {
    let packages = parse_lock(include_str!("../../../Cargo.lock"));
    let resvg = direct_dependency(&packages, "resvg").expect("Cargo.lock 缺少 resvg");
    let usvg = dependency_version(&packages, "resvg", Some(&resvg), "usvg")
        .expect("Cargo.lock 缺少 resvg 的 usvg 依赖");
    json!({
        "resvg": resvg,
        "usvg": usvg,
        "skrifa": dependency_version(&packages, "usvg", Some(&usvg), "skrifa"),
        "harfrust": dependency_version(&packages, "usvg", Some(&usvg), "harfrust"),
        "fontdb": dependency_version(&packages, "usvg", Some(&usvg), "fontdb"),
        "tiny-skia": direct_dependency(&packages, "tiny-skia"),
        "image": direct_dependency(&packages, "image"),
    })
}

/// 渲染 SVG 并返回像素哈希。
///
/// 形参 `svg`：SVG 文本；`width`/`height`：目标像素尺寸。
fn render_svg_hash(svg: &str, width: u32, height: u32) -> String {
    let image = rasterize_svg(svg.as_bytes(), width, height).expect("SVG 渲染应成功");
    pixel_hash(&image)
}

/// 像素 Golden：不含文字样例恒比较；文字样例以 Arial 闸门控制。
#[test]
fn should_match_source_svg_goldens() {
    let mut fixture = read_fixture();
    let update = env::var("UPDATE_SOURCE_GOLDEN").as_deref() == Ok("1");
    let font_sha = arial_gate(&fixture, update);
    let mut cases: Vec<(&str, &str)> = vec![("svg_rect", SVG_RECT)];
    if font_sha.is_some() {
        cases.push(("svg_rect_text", SVG_RECT_TEXT));
    } else {
        eprintln!("SKIP SVG 文本像素用例：缺少 Arial 或字体 SHA 与 Golden 不符");
    }

    if update {
        let mut hashes = Map::new();
        for (name, svg) in &cases {
            hashes.insert(
                (*name).to_owned(),
                Value::String(render_svg_hash(svg, SVG_WIDTH, SVG_HEIGHT)),
            );
        }
        fixture["environment"] = environment();
        fixture["fonts"] = json!({ "arial.ttf": font_sha });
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
        "SVG 光源依赖版本已变化：请运行 UPDATE_SOURCE_GOLDEN=1 重生成像素基线"
    );
    let stored = fixture["cases"]
        .as_object()
        .expect("Golden 缺少 cases 对象");
    for (name, svg) in cases {
        let expected = stored
            .get(name)
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("Golden 缺少用例 {name}：运行 UPDATE_SOURCE_GOLDEN=1 生成"));
        assert_eq!(
            render_svg_hash(svg, SVG_WIDTH, SVG_HEIGHT),
            expected,
            "用例 {name} 像素哈希与基线不一致"
        );
    }
}

/// SVG 画布语义：白底、矩形颜色、缩放尺寸、确定性，以及字体可用时的文字深色像素。
#[test]
fn should_render_svg_shapes_and_text_semantics() {
    let image = rasterize_svg(SVG_RECT.as_bytes(), SVG_WIDTH, SVG_HEIGHT).expect("矩形渲染");
    assert_eq!(image.dimensions(), (SVG_WIDTH, SVG_HEIGHT));
    assert_eq!(image.get_pixel(0, 0).0, [255, 255, 255, 255], "画布白底");
    let pixel = image.get_pixel(20, 15).0;
    assert!(
        pixel[0] > 200 && pixel[1] < 80 && pixel[2] < 80,
        "矩形内部应为红色：{pixel:?}"
    );

    // 目标尺寸与内在尺寸不同：拉伸到请求的像素尺寸。
    let scaled = rasterize_svg(SVG_RECT.as_bytes(), 240, 120).expect("缩放渲染");
    assert_eq!(scaled.dimensions(), (240, 120));
    assert_eq!(scaled.get_pixel(0, 0).0, [255, 255, 255, 255]);
    let scaled_pixel = scaled.get_pixel(40, 30).0;
    assert!(
        scaled_pixel[0] > 200 && scaled_pixel[1] < 80,
        "缩放后矩形内部仍应为红色：{scaled_pixel:?}"
    );

    // 非等比拉伸：120×60 → 240×60 只拉伸 X，矩形 Y 范围仍为 8..28pt。
    let stretched = rasterize_svg(SVG_RECT.as_bytes(), 240, 60).expect("非等比拉伸");
    assert_eq!(stretched.dimensions(), (240, 60));
    let stretched_pixel = stretched.get_pixel(40, 18).0;
    assert!(
        stretched_pixel[0] > 200 && stretched_pixel[1] < 80,
        "X 拉伸后矩形内部应为红色：{stretched_pixel:?}"
    );
    assert_eq!(
        stretched.get_pixel(40, 40).0,
        [255, 255, 255, 255],
        "Y 方向不应拉伸"
    );

    // 确定性：同一输入两次渲染逐字节一致。
    let again = rasterize_svg(SVG_RECT.as_bytes(), SVG_WIDTH, SVG_HEIGHT).expect("重复渲染");
    assert_eq!(again.as_raw(), image.as_raw());

    if arial_path().is_file() {
        let with_text =
            rasterize_svg(SVG_RECT_TEXT.as_bytes(), SVG_WIDTH, SVG_HEIGHT).expect("文字渲染");
        let has_dark = (8..40)
            .flat_map(|x| (28..50).map(move |y| (x, y)))
            .any(|(x, y)| with_text.get_pixel(x, y).0[0] < 128);
        assert!(has_dark, "Arial 可用时文字区域应有深色像素");
    } else {
        eprintln!("SKIP SVG 文字语义断言：缺少 Arial");
    }
}

/// 1×1 红色 PNG 字节（data URI 与本地文件 href 用例共用）。
fn red_png() -> Vec<u8> {
    let image = RgbaImage::from_pixel(1, 1, Rgba([220, 20, 20, 255]));
    let mut bytes = Vec::new();
    DynamicImage::ImageRgba8(image)
        .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
        .expect("编码 PNG");
    bytes
}

/// `<image>` 的 data URI 可正常渲染（唯一允许的图片 href 形式）。
#[test]
fn should_resolve_data_uri_image() {
    let uri = format!(
        "data:image/png;base64,{}",
        BASE64_STANDARD.encode(red_png())
    );
    let svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="60" height="40"><image xlink:href="{uri}" x="10" y="10" width="40" height="20"/></svg>"##
    );
    let image = rasterize_svg(svg.as_bytes(), 60, 40).expect("data URI 渲染");
    assert_eq!(image.get_pixel(5, 5).0, [255, 255, 255, 255], "画布白底");
    let pixel = image.get_pixel(30, 20).0;
    assert!(
        pixel[0] > 180 && pixel[1] < 80,
        "data URI 图片应渲染为红色：{pixel:?}"
    );
}

/// 本地文件 href 被阻止：不读取 SVG 给出的任意路径（纯函数与安全边界）。
#[test]
fn should_block_local_file_image_href() {
    let dir = TempDir::new("href");
    let png = dir.path.join("blocked.png");
    fs::write(&png, red_png()).expect("写入本地 PNG");
    // 先确认该文件本身可解码；若允许读取，图片区域会被染成红色。
    let decoded = image::load_from_memory(&fs::read(&png).expect("读取 PNG")).expect("解码 PNG");
    assert_eq!(decoded.to_rgba8().get_pixel(0, 0).0, [220, 20, 20, 255]);

    let href = png.to_string_lossy();
    let svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="60" height="40"><image xlink:href="{href}" x="10" y="10" width="40" height="20"/></svg>"##
    );
    let image = rasterize_svg(svg.as_bytes(), 60, 40).expect("本地 href 渲染");
    let pixel = image.get_pixel(30, 20).0;
    assert_eq!(
        pixel,
        [255, 255, 255, 255],
        "本地文件 href 必须被阻止：{pixel:?}"
    );
    assert!(
        image.pixels().all(|pixel| pixel.0 == [255, 255, 255, 255]),
        "阻止 href 后画布应保持全白"
    );
}

/// 无效 SVG（坏 XML/非 UTF-8）返回 `SVG 解析失败: {msg}` 内部错误，不 panic。
#[test]
fn should_reject_invalid_svg() {
    let error = rasterize_svg(b"<svg><rect", 10, 10).expect_err("坏 XML 必须报错");
    let message = error.to_string();
    assert!(message.starts_with("SVG 解析失败: "), "错误文案：{message}");
    assert!(message.len() > "SVG 解析失败: ".len(), "应携带底层信息");
    assert!(matches!(error, AppError::Internal(_)));

    let error = rasterize_svg(&[0xff, 0xfe], 10, 10).expect_err("非 UTF-8 必须报错");
    assert!(error.to_string().starts_with("SVG 解析失败: "));
}

/// 零尺寸或超过 10000×10000 上限返回 `SVG 渲染失败`。
#[test]
fn should_reject_oversized_svg() {
    for (width, height) in [(0, 10), (10, 0), (10_001, 10), (10, 10_001)] {
        let error =
            rasterize_svg(SVG_RECT.as_bytes(), width, height).expect_err("尺寸超限必须报错");
        assert_eq!(error.to_string(), "SVG 渲染失败", "尺寸 {width}×{height}");
        assert!(matches!(error, AppError::Internal(_)));
    }
}

/// 构造空字体注册表（PDF 用例只画形状，字体仅需目录存在）。
///
/// 形参 `label`：临时目录名后缀。
fn empty_registry(label: &str) -> (TempDir, FontRegistry) {
    let dir = TempDir::new(label);
    let registry = FontRegistry::discover(&FontConfig {
        fonts_dir: dir.path.clone(),
        fonts_default: String::new(),
        fonts_optional: String::new(),
        use_ttf: true,
        system_font_dirs: Vec::new(),
    });
    (dir, registry)
}

/// 构造指定页数与页旋转的 PDF 计划：每页 200×100pt，黑色矩形 (10,10,40,20)。
///
/// 形参 `page_count`：页数；`rotation`：每页 `/Rotate` 角度。
fn pdf_plan(page_count: usize, rotation: i32) -> RenderPlan {
    RenderPlan {
        mode: CoordinateMode::LegacyPdf,
        page_width_pt: 200.0,
        page_height_pt: 100.0,
        pages: (0..page_count)
            .map(|_| PagePlan {
                items: vec![DrawItem::Rect {
                    rect: RectPt {
                        x: 10.0,
                        y: 10.0,
                        w: 40.0,
                        h: 20.0,
                    },
                    fill: Some([0, 0, 0, 255]),
                    stroke: None,
                    radius: 0.0,
                }],
                rotation,
            })
            .collect(),
    }
}

/// 定位 pdfium 动态库目录：优先环境变量 `OL_PDFIUM_DIR`，其次仓库 `data/pdfium`。
///
/// 仅 Windows（项目目标平台），动态库文件名为 `pdfium.dll`。
fn pdfium_dir() -> Option<PathBuf> {
    if let Ok(dir) = env::var("OL_PDFIUM_DIR") {
        let path = PathBuf::from(dir);
        if path.join("pdfium.dll").is_file() {
            return Some(path);
        }
        eprintln!("SKIP: OL_PDFIUM_DIR={} 下缺少 pdfium.dll", path.display());
        return None;
    }
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/pdfium");
    path.join("pdfium.dll").is_file().then_some(path)
}

/// 用 Task 11 生成的 PDF 回读：页数、96/144 DPI 像素尺寸、页旋转与矩形/白底颜色。
/// pdfium 动态库缺失时打印原因并跳过，不伪造通过。
#[test]
fn should_rasterize_task11_pdf_with_pdfium() {
    let Some(dir) = pdfium_dir() else {
        eprintln!(
            "SKIP should_rasterize_task11_pdf_with_pdfium: 缺少 pdfium.dll（data/pdfium 或 OL_PDFIUM_DIR）"
        );
        return;
    };
    let (_fonts_dir, fonts) = empty_registry("pdf");
    let bytes = render_pdf(&pdf_plan(2, 0), &fonts).expect("Task 11 应生成 PDF");

    let pages = rasterize_pdf(&bytes, 96.0, Some(&dir)).expect("pdfium 渲染 PDF");
    assert_eq!(pages.len(), 2, "回读页数应与生成的页数一致");
    for page in &pages {
        assert_eq!(
            page.dimensions(),
            (267, 133),
            "200×100pt 在 96 DPI 的像素尺寸"
        );
        let white = page.get_pixel(5, 5).0;
        assert_eq!(white, [255, 255, 255, 255], "页底应为白色");
        let black = page.get_pixel(30, 25).0;
        assert!(
            black[0] < 32 && black[1] < 32 && black[2] < 32,
            "矩形内部应为黑色：{black:?}"
        );
    }

    let pages = rasterize_pdf(&bytes, 144.0, Some(&dir)).expect("144 DPI 渲染");
    assert_eq!(pages[0].dimensions(), (400, 200), "144 DPI 像素尺寸");

    // pdfium 的页面宽高已计入 `/Rotate`：90° 页面按 100×200pt 渲染，宽高互换。
    let rotated = render_pdf(&pdf_plan(1, 90), &fonts).expect("生成 90° 旋转 PDF");
    let pages = rasterize_pdf(&rotated, 96.0, Some(&dir)).expect("渲染 90° 页面");
    assert_eq!(pages[0].dimensions(), (133, 267), "90° /Rotate 后宽高互换");

    // 非 PDF 字节在已绑定动态库后返回带前缀的解析错误。
    let error = rasterize_pdf(b"not a pdf", 96.0, Some(&dir)).expect_err("坏 PDF 必须报错");
    assert!(
        error.to_string().starts_with("PDF 渲染失败: "),
        "错误文案：{error}"
    );
}

/// 页数超过 100 时返回 `PDF 渲染失败: 页数 {n} 超过上限 100`（先于逐页渲染）。
/// pdfium 动态库缺失时打印原因并跳过。
#[test]
fn should_reject_pdf_over_page_limit() {
    let Some(dir) = pdfium_dir() else {
        eprintln!(
            "SKIP should_reject_pdf_over_page_limit: 缺少 pdfium.dll（data/pdfium 或 OL_PDFIUM_DIR）"
        );
        return;
    };
    let (_fonts_dir, fonts) = empty_registry("pages");
    let bytes = render_pdf(&pdf_plan(101, 0), &fonts).expect("生成 101 页 PDF");
    let error = rasterize_pdf(&bytes, 72.0, Some(&dir)).expect_err("101 页必须报错");
    assert_eq!(
        error,
        AppError::internal("PDF 渲染失败: 页数 101 超过上限 100")
    );
}
