//! 文本排版的 Rust 自建 Golden 快照。
//!
//! 固定 Arial（主字体）与宋体（可选字体）的若干排版用例，快照记录每行的文本、起点、
//! 行宽与 glyph 数量，作为人工审查后的行为基线（不要求与 PDFBox 字节或像素一致）。
//! 字体缺失或 SHA256 与基线不一致时打印 SKIP 并跳过，不伪造通过；快照不写入磁盘。
//!
//! 坐标与宽度的快照值四舍五入到 4 位小数，避免 f32 二进制尾数造成无意义差异。

use std::fs;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicUsize, Ordering};

use ol_print::fonts::{FontConfig, FontRegistry};
use ol_print::text::{TextAlign, TextLayout, TextStyle, TextVAlign, layout_text};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// Arial 源字体路径（本机 Windows 字体，不打包）。
const ARIAL_SOURCE: &str = r"C:\Windows\Fonts\arial.ttf";
/// Arial 基线 SHA256（与 Java 字号度量 Golden 记录一致）。
const ARIAL_SHA256: &str = "edfbd22a3d088fc2f5d7c79b8c9c732df6dc878a60f0a80be0f92a3c7a634404";
/// 宋体源字体路径（TTC，按 face 0 加载）。
const SIMSUN_SOURCE: &str = r"C:\Windows\Fonts\simsun.ttc";
/// 宋体基线 SHA256（与 Java 字号度量 Golden 记录一致）。
const SIMSUN_SHA256: &str = "1526ac24375f51f6eb73bc2d3f8072dbe4a80a3a65217677c9d9a84f67dab2ab";

/// 测试独占临时目录，析构时尽力清理。
struct TempDir {
    /// 目录绝对路径。
    path: PathBuf,
}

impl TempDir {
    /// 创建带进程号与自增序号的临时目录。
    fn new() -> Self {
        static SEQUENCE: AtomicUsize = AtomicUsize::new(0);
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ol-text-golden-{}-{sequence}", process::id()));
        fs::create_dir_all(&path).expect("创建临时字体目录");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// 计算字节的 SHA256 小写十六进制。
///
/// 形参 `bytes`：待计算字节。
fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// 读取并校验字体字节；缺失或 SHA256 不一致时打印跳过原因并返回 `None`。
///
/// 形参 `source`：字体路径；`expected_sha`：基线 SHA256。
fn font_bytes(source: &str, expected_sha: &str) -> Option<Vec<u8>> {
    let path = Path::new(source);
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => {
            eprintln!(
                "SKIP text_layout_golden: 字体缺失或不可读: {}: {error}",
                path.display()
            );
            return None;
        }
    };
    let actual = sha256_hex(&bytes);
    if actual != expected_sha {
        eprintln!(
            "SKIP text_layout_golden: 字体 SHA256 不一致: {}（基线 {expected_sha}，本机 {actual}）",
            path.display()
        );
        return None;
    }
    Some(bytes)
}

/// 构造默认排版参数。
///
/// 形参 `font_size`：字号；`box_w`：盒宽；`box_h`：盒高。
fn style(font_size: f32, box_w: f32, box_h: f32) -> TextStyle {
    TextStyle {
        font_size,
        box_w,
        box_h,
        page_w: box_w,
        page_h: box_h,
        align: TextAlign::Left,
        valign: TextVAlign::Top,
        rotate: 0,
        letter_spacing: 0.0,
        underline: false,
        bold: false,
        italic: false,
    }
}

/// 四舍五入到 4 位小数（快照比较口径）。
///
/// 形参 `value`：原始浮点值。
fn round4(value: f32) -> f64 {
    (f64::from(value) * 10_000.0).round() / 10_000.0
}

/// 把排版结果转为快照值。
///
/// 形参 `name`：用例名；`text`：原始文本；`style`：排版参数；
/// `expected` 字段为排版输出（行文本/起点/行宽/glyph 数）。
fn case_value(name: &str, text: &str, style: &TextStyle, layout: &TextLayout) -> Value {
    let lines: Vec<Value> = layout
        .lines
        .iter()
        .map(|line| {
            json!({
                "text": line.text,
                "x": round4(line.x),
                "y": round4(line.y),
                "width": round4(line.width),
                "glyphCount": line.glyphs.len(),
            })
        })
        .collect();
    json!({
        "name": name,
        "text": text,
        "style": {
            "fontSize": round4(style.font_size),
            "boxW": round4(style.box_w),
            "boxH": round4(style.box_h),
            "pageW": round4(style.page_w),
            "pageH": round4(style.page_h),
            "align": format!("{:?}", style.align).to_lowercase(),
            "valign": format!("{:?}", style.valign).to_lowercase(),
            "rotate": style.rotate,
            "letterSpacing": round4(style.letter_spacing),
        },
        "layout": {
            "totalHeight": round4(layout.total_height),
            "fontSize": round4(layout.font_size),
            "lines": lines,
        },
    })
}

#[test]
fn should_match_text_layout_golden() {
    let Some(arial) = font_bytes(ARIAL_SOURCE, ARIAL_SHA256) else {
        return;
    };
    let Some(simsun) = font_bytes(SIMSUN_SOURCE, SIMSUN_SHA256) else {
        return;
    };
    let dir = TempDir::new();
    fs::write(dir.path.join("arial.ttf"), &arial).expect("写入 Arial");
    fs::write(dir.path.join("simsun.ttf"), &simsun).expect("写入宋体");
    let registry = FontRegistry::discover(&FontConfig {
        fonts_dir: dir.path.clone(),
        fonts_default: String::new(),
        fonts_optional: String::from("simsun.ttf"),
        use_ttf: true,
        system_font_dirs: Vec::new(),
    });
    let primary = registry.resolve("Arial").expect("Arial 应可解析");

    let fonts = json!([
        {"name": "arial.ttf", "source": ARIAL_SOURCE, "sha256": ARIAL_SHA256},
        {"name": "simsun.ttf", "source": SIMSUN_SOURCE, "sha256": SIMSUN_SHA256},
    ]);

    let mut cases = Vec::new();
    // 1. 整段模式按 hmtx 断行，左/顶对齐。
    let wrap_style = style(10.0, 20.0, 200.0);
    let layout = layout_text("aaaaa", &wrap_style, &registry, Some(primary));
    cases.push(case_value("wrap_left_top", "aaaaa", &wrap_style, &layout));

    // 2. 两行文本居中/底部对齐（空行占位由文本预处理产生）。
    let mut align_style = style(10.0, 200.0, 100.0);
    align_style.align = TextAlign::Center;
    align_style.valign = TextVAlign::Bottom;
    let layout = layout_text("a\\u000Ab", &align_style, &registry, Some(primary));
    cases.push(case_value(
        "align_center_bottom",
        "a\\u000Ab",
        &align_style,
        &layout,
    ));

    // 3. 旋转 90：宽高互换后按原盒高 30 断行。
    let mut rotate_style = style(10.0, 200.0, 30.0);
    rotate_style.rotate = 90;
    let layout = layout_text("abcdefghij", &rotate_style, &registry, Some(primary));
    cases.push(case_value(
        "rotate_90_wrap",
        "abcdefghij",
        &rotate_style,
        &layout,
    ));

    // 4. 首段为空：空段占行但首行不绘制，第二行 y 按行索引 1 计算。
    let mut empty_style = style(10.0, 200.0, 100.0);
    empty_style.align = TextAlign::Center;
    empty_style.valign = TextVAlign::Center;
    let layout = layout_text("\\u000Aab", &empty_style, &registry, Some(primary));
    cases.push(case_value(
        "empty_segment_center",
        "\\u000Aab",
        &empty_style,
        &layout,
    ));

    // 5. 整段模式字间距不参与断行，但参与 glyph 间距。
    let mut spacing_style = style(10.0, 14.0, 200.0);
    spacing_style.letter_spacing = 3.0;
    let layout = layout_text("aaaaa", &spacing_style, &registry, Some(primary));
    cases.push(case_value(
        "letter_spacing_primary",
        "aaaaa",
        &spacing_style,
        &layout,
    ));

    // 6. 主字体缺中文时按可选宋体逐字符回退。
    let fallback_style = style(10.0, 200.0, 30.0);
    let layout = layout_text("A中B中中C", &fallback_style, &registry, Some(primary));
    cases.push(case_value(
        "fallback_optional_simsun",
        "A中B中中C",
        &fallback_style,
        &layout,
    ));

    let actual = json!({"fonts": fonts, "cases": cases});
    let fixture_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("text")
        .join("layout_golden.json");
    let expected_bytes = fs::read(&fixture_path).unwrap_or_else(|error| {
        panic!(
            "读取文本排版 Golden 失败: {}: {error}\n实际快照:\n{}",
            fixture_path.display(),
            serde_json::to_string_pretty(&actual).expect("序列化快照")
        )
    });
    let expected: Value =
        serde_json::from_slice(&expected_bytes).expect("解析文本排版 Golden JSON");
    assert_eq!(
        actual,
        expected,
        "文本排版 Golden 不一致\n实际快照:\n{}",
        serde_json::to_string_pretty(&actual).expect("序列化快照")
    );
}
