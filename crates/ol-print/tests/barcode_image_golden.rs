//! 条码位图 Rust 自建基线（PNG）与 rxing 回读验证。
//!
//! 本文件固化 `barcode::render_barcode` 的位图输出与解码可达性：
//! - PNG 快照为 **Rust 自建基线**（非 Java/AWT 像素对齐）：同一输入、同一依赖版本
//!   两次渲染逐字节一致；字体不参与像素（文字带不绘制字形），PNG 用例记录 rxing/image
//!   版本与生成方式（见 `tests/fixtures/barcode_image/README.md`）。
//! - 矩阵码与一维码分别用 rxing 解码回原文，覆盖源 `BarcodeRenderToImageTest` 的
//!   「代表性码制可产出非空图像 / 未知格式回退 CODE_128 / 空内容抛错」语义。
//!
//! 重新生成基线：`OL_PRINT_UPDATE_BARCODE_GOLDEN=1 cargo test -p ol-print --test barcode_image_golden`。
//! 正常测试只读，缺失或不一致时失败，不伪造通过。

use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicUsize, Ordering};

use image::{ExtendedColorType, ImageEncoder, RgbaImage};
use ol_print::barcode::{BarcodeImage, render_barcode};
use ol_print::fonts::{FontConfig, FontRegistry};
use rxing::common::HybridBinarizer;
use rxing::{
    BarcodeFormat, BinaryBitmap, DecodeHints, Luma8LuminanceSource, MultiFormatReader, Reader,
};
use sha2::{Digest, Sha256};

/// 临时目录自增序号，保证并行测试互不干扰。
static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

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
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!(
            "ol-print-barcode-{}-{sequence}-{label}",
            process::id()
        ));
        fs::create_dir_all(&path).expect("创建条码测试临时目录");
        Self { path }
    }

    /// 返回临时目录路径。
    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// 构造空字体注册表（无字体时码文字宽为 0，位图与字体无关）。
fn empty_registry(label: &str) -> (TempDir, FontRegistry) {
    let dir = TempDir::new(label);
    let config = FontConfig {
        fonts_dir: dir.path().to_path_buf(),
        fonts_default: String::new(),
        fonts_optional: String::new(),
        use_ttf: true,
        system_font_dirs: Vec::new(),
    };
    (dir, FontRegistry::discover(&config))
}

/// 渲染用例参数。
struct RenderCase {
    /// PNG 文件名（不含扩展名）。
    name: &'static str,
    /// 模板码制名。
    format: &'static str,
    /// 编码内容。
    content: &'static str,
    /// 目标宽（像素）。
    width: f32,
    /// 目标高（像素）。
    height: f32,
    /// 码文字号（像素）。
    text_size: f32,
    /// 旋转角。
    rotate: i32,
}

/// PNG 基线用例集合。
const RENDER_CASES: [RenderCase; 15] = [
    RenderCase {
        name: "qr_code_hello",
        format: "QR_CODE",
        content: "HELLO",
        width: 120.0,
        height: 120.0,
        text_size: 0.0,
        rotate: 0,
    },
    RenderCase {
        name: "data_matrix_abc123",
        format: "DATA_MATRIX",
        content: "ABC123",
        width: 120.0,
        height: 120.0,
        text_size: 0.0,
        rotate: 0,
    },
    RenderCase {
        name: "aztec_hello",
        format: "AZTEC",
        content: "HELLO",
        width: 120.0,
        height: 120.0,
        text_size: 0.0,
        rotate: 0,
    },
    RenderCase {
        name: "pdf417_hello",
        format: "PDF_417",
        content: "HELLO",
        width: 240.0,
        height: 120.0,
        text_size: 0.0,
        rotate: 0,
    },
    RenderCase {
        name: "code128_abc123",
        format: "CODE_128",
        content: "ABC-123",
        width: 200.0,
        height: 60.0,
        text_size: 0.0,
        rotate: 0,
    },
    RenderCase {
        name: "ean13_6901234567892",
        format: "EAN_13",
        content: "6901234567892",
        width: 200.0,
        height: 60.0,
        text_size: 0.0,
        rotate: 0,
    },
    RenderCase {
        name: "code39_hello39",
        format: "CODE_39",
        content: "HELLO-39",
        width: 200.0,
        height: 60.0,
        text_size: 0.0,
        rotate: 0,
    },
    RenderCase {
        name: "postnet_12345",
        format: "POSTNET",
        content: "12345",
        width: 160.0,
        height: 40.0,
        text_size: 0.0,
        rotate: 0,
    },
    RenderCase {
        name: "msi_1234",
        format: "MSI/Plessey",
        content: "1234",
        width: 160.0,
        height: 40.0,
        text_size: 0.0,
        rotate: 0,
    },
    RenderCase {
        name: "royal_mail_hello",
        format: "Royal Mail Customer Barcode",
        content: "HELLO",
        width: 160.0,
        height: 40.0,
        text_size: 0.0,
        rotate: 0,
    },
    RenderCase {
        name: "code128_text_band",
        format: "CODE_128",
        content: "123456",
        width: 200.0,
        height: 80.0,
        text_size: 12.0,
        rotate: 0,
    },
    RenderCase {
        name: "code128_rot90",
        format: "CODE_128",
        content: "ABC-123",
        width: 200.0,
        height: 60.0,
        text_size: 0.0,
        rotate: 90,
    },
    RenderCase {
        name: "code39_extended_code39",
        format: "CODE_39 Extended",
        content: "CODE39",
        width: 206.0,
        height: 40.0,
        text_size: 0.0,
        rotate: 0,
    },
    RenderCase {
        name: "standard_2of5_123",
        format: "Standard 2 of 5",
        content: "123",
        width: 126.0,
        height: 40.0,
        text_size: 0.0,
        rotate: 0,
    },
    RenderCase {
        name: "postnet_12340_check10",
        format: "POSTNET",
        content: "12340",
        width: 160.0,
        height: 40.0,
        text_size: 0.0,
        rotate: 0,
    },
];

/// 渲染单个基线用例。
///
/// 形参 `case`：用例参数；`fonts`：字体注册表。
fn render_case(case: &RenderCase, fonts: &FontRegistry) -> BarcodeImage {
    render_barcode(
        case.format,
        case.content,
        case.width,
        case.height,
        case.text_size,
        case.rotate,
        1,
        fonts,
        None,
    )
    .unwrap_or_else(|error| panic!("{}: {error}", case.name))
    .unwrap_or_else(|| panic!("{}: 应有位图", case.name))
}

/// 以 PNG 编码位图。
///
/// 形参 `image`：RGBA 位图。
fn encode_png(image: &RgbaImage) -> Vec<u8> {
    let mut bytes = Vec::new();
    image::codecs::png::PngEncoder::new(&mut bytes)
        .write_image(
            image.as_raw(),
            image.width(),
            image.height(),
            ExtendedColorType::Rgba8,
        )
        .expect("PNG 编码失败");
    bytes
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

/// 基线目录：`tests/fixtures/barcode_image`。
fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("barcode_image")
}

/// 读取 PNG 基线清单（`<sha256>  <name>.png`）。
///
/// 形参 `path`：清单路径。
fn read_manifest(path: &Path) -> Vec<(String, String)> {
    let text = fs::read_to_string(path).expect("MANIFEST.sha256 应可读取");
    let mut entries = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let (hash, name) = line
            .split_once("  ")
            .unwrap_or_else(|| panic!("MANIFEST 行格式应为 '<sha256>  <name>': {line}"));
        entries.push((hash.to_owned(), name.to_owned()));
    }
    entries
}

#[test]
fn should_match_rust_png_baselines() {
    let (dir, fonts) = empty_registry("png-baseline");
    let fixture = fixture_dir();
    let update = env::var("OL_PRINT_UPDATE_BARCODE_GOLDEN").is_ok_and(|value| value == "1");
    if update {
        fs::create_dir_all(&fixture).expect("创建条码 PNG 基线目录");
        let mut lines = Vec::new();
        for case in &RENDER_CASES {
            let rendered = render_case(case, &fonts);
            let bytes = encode_png(&rendered.image);
            fs::write(fixture.join(format!("{}.png", case.name)), &bytes).expect("写入 PNG 基线");
            lines.push(format!("{}  {}.png", sha256_hex(&bytes), case.name));
        }
        // 清单按整行字符串（SHA256 在前）排序，与 README 记录的排序口径一致。
        lines.sort();
        fs::write(
            fixture.join("MANIFEST.sha256"),
            format!("{}\n", lines.join("\n")),
        )
        .expect("写入 PNG 基线清单");
        return;
    }
    let manifest = read_manifest(&fixture.join("MANIFEST.sha256"));
    let manifest_names: HashSet<&str> = manifest.iter().map(|(_, name)| name.as_str()).collect();
    assert_eq!(
        manifest_names.len(),
        RENDER_CASES.len(),
        "PNG 基线数量应与用例数一致"
    );
    for case in &RENDER_CASES {
        let rendered = render_case(case, &fonts);
        let bytes = encode_png(&rendered.image);
        let name = format!("{}.png", case.name);
        let expected = manifest
            .iter()
            .find(|(_, entry)| *entry == name)
            .map(|(hash, _)| hash.clone())
            .unwrap_or_else(|| panic!("MANIFEST 缺少 {name}"));
        assert_eq!(sha256_hex(&bytes), expected, "PNG 基线哈希不一致: {name}");
        let recorded =
            image::load_from_memory(&fs::read(fixture.join(&name)).expect("读取 PNG 基线"))
                .expect("PNG 基线应可解码")
                .to_rgba8();
        assert_eq!(
            recorded, rendered.image,
            "PNG 基线像素与当前渲染不一致: {name}"
        );
    }
    let _ = dir;
}

/// 给位图加白色静区（解码器需要静区；渲染按源净静区语义不额外补白）。
///
/// 形参 `image`：源位图；`margin`：四周白色像素。
fn with_quiet_zone(image: &RgbaImage, margin: u32) -> RgbaImage {
    let mut padded = RgbaImage::from_pixel(
        image.width() + margin * 2,
        image.height() + margin * 2,
        image::Rgba([255, 255, 255, 255]),
    );
    for y in 0..image.height() {
        for x in 0..image.width() {
            padded.put_pixel(x + margin, y + margin, *image.get_pixel(x, y));
        }
    }
    padded
}

/// 用 rxing 解码位图（限定单一格式并开启 TRY_HARDER）。
///
/// 形参 `image`：条码位图；`format`：唯一启用的 rxing 格式。
fn decode(image: &RgbaImage, format: BarcodeFormat) -> Option<String> {
    let padded = with_quiet_zone(image, 24);
    let gray = image::DynamicImage::ImageRgba8(padded).to_luma8();
    let (width, height) = (gray.width(), gray.height());
    let source = Luma8LuminanceSource::new(gray.into_raw(), width, height).ok()?;
    let mut bitmap = BinaryBitmap::new(HybridBinarizer::new(source));
    let hints = DecodeHints {
        PossibleFormats: Some(HashSet::from([format])),
        TryHarder: Some(true),
        ..DecodeHints::default()
    };
    MultiFormatReader::default()
        .decode_with_hints(&mut bitmap, &hints)
        .ok()
        .map(|result| result.getText().to_owned())
}

/// 渲染并解码。
///
/// 形参 `format`：模板码制名；`content`：内容；`width`/`height`：目标尺寸；
/// `decode_format`：rxing 解码格式；`fonts`：字体注册表。
fn render_and_decode(
    format: &str,
    content: &str,
    width: f32,
    height: f32,
    decode_format: BarcodeFormat,
    fonts: &FontRegistry,
) -> Option<String> {
    let rendered = render_barcode(format, content, width, height, 0.0, 0, 1, fonts, None)
        .unwrap_or_else(|error| panic!("{format}: {error}"))
        .unwrap_or_else(|| panic!("{format}: 应有位图"));
    decode(&rendered.image, decode_format)
}

#[test]
fn should_roundtrip_matrix_codes_with_rxing_decoder() {
    let (_dir, fonts) = empty_registry("roundtrip-matrix");
    let cases = [
        (
            "QR_CODE",
            "HELLO",
            200.0,
            200.0,
            BarcodeFormat::QR_CODE,
            "HELLO",
        ),
        (
            "QR_CODE",
            "标签测试",
            300.0,
            300.0,
            BarcodeFormat::QR_CODE,
            "标签测试",
        ),
        (
            "DATA_MATRIX",
            "ABC123",
            200.0,
            200.0,
            BarcodeFormat::DATA_MATRIX,
            "ABC123",
        ),
        (
            "AZTEC",
            "HELLO",
            200.0,
            200.0,
            BarcodeFormat::AZTEC,
            "HELLO",
        ),
        (
            "PDF_417",
            "HELLO",
            400.0,
            200.0,
            BarcodeFormat::PDF_417,
            "HELLO",
        ),
    ];
    assert!(cases.len() >= 5, "矩阵码回读至少 5 个用例");
    for (format, content, width, height, decode_format, expected) in cases {
        let decoded = render_and_decode(format, content, width, height, decode_format, &fonts)
            .unwrap_or_else(|| panic!("{format}/{content}: rxing 未能解码"));
        assert_eq!(decoded, expected, "{format}/{content}");
    }
}

#[test]
fn should_render_code39_extended_and_standard_2of5_modules() {
    // 渲染层模块级 Golden：目标宽 = 模块数时 1 像素对应 1 模块，直接比对 Java 实测位串。
    let (_dir, fonts) = empty_registry("wide-ratio-modules");
    let code39 = "1001011011010110110100101011010110100101010110010110110101100101011011001010101011001011010100101101101";
    let rendered = render_barcode(
        "CODE_39 Extended",
        "CODE39",
        code39.len() as f32,
        10.0,
        0.0,
        0,
        1,
        &fonts,
        None,
    )
    .expect("渲染")
    .expect("应有位图");
    assert_eq!(rendered.image.width() as usize, code39.len());
    let row: String = (0..rendered.image.width())
        .map(|x| {
            if *rendered.image.get_pixel(x, 5) == image::Rgba([0, 0, 0, 255]) {
                '1'
            } else {
                '0'
            }
        })
        .collect();
    assert_eq!(row, code39);

    let stf = "110110101101010101101011010101101101101010101011011010101101011";
    let rendered = render_barcode(
        "Standard 2 of 5",
        "123",
        stf.len() as f32,
        10.0,
        0.0,
        0,
        1,
        &fonts,
        None,
    )
    .expect("渲染")
    .expect("应有位图");
    assert_eq!(rendered.image.width() as usize, stf.len());
    let row: String = (0..rendered.image.width())
        .map(|x| {
            if *rendered.image.get_pixel(x, 5) == image::Rgba([0, 0, 0, 255]) {
                '1'
            } else {
                '0'
            }
        })
        .collect();
    assert_eq!(row, stf);
}

#[test]
fn should_roundtrip_linear_codes_with_rxing_decoder() {
    let (_dir, fonts) = empty_registry("roundtrip-linear");
    let cases = [
        (
            "CODE_128",
            "ABC-123",
            360.0,
            80.0,
            BarcodeFormat::CODE_128,
            "ABC-123",
        ),
        (
            "CODE_39",
            "HELLO-39",
            520.0,
            80.0,
            BarcodeFormat::CODE_39,
            "HELLO-39",
        ),
        (
            "CODE_93",
            "HELLO93",
            480.0,
            80.0,
            BarcodeFormat::CODE_93,
            "HELLO93",
        ),
        ("ITF", "123456", 320.0, 80.0, BarcodeFormat::ITF, "123456"),
        (
            "CODABAR",
            "A1234B",
            320.0,
            80.0,
            BarcodeFormat::CODABAR,
            "1234",
        ),
        (
            "EAN_13",
            "6901234567892",
            320.0,
            80.0,
            BarcodeFormat::EAN_13,
            "6901234567892",
        ),
        (
            "EAN_8",
            "12345670",
            260.0,
            80.0,
            BarcodeFormat::EAN_8,
            "12345670",
        ),
        (
            "UPC_A",
            "123456789012",
            320.0,
            80.0,
            BarcodeFormat::UPC_A,
            "123456789012",
        ),
        (
            "UPC_E",
            "12345670",
            220.0,
            80.0,
            BarcodeFormat::UPC_E,
            "12345670",
        ),
        (
            "CODE_128A",
            "ABC123",
            320.0,
            80.0,
            BarcodeFormat::CODE_128,
            "ABC123",
        ),
        (
            "CODE_128B",
            "Abc123",
            320.0,
            80.0,
            BarcodeFormat::CODE_128,
            "Abc123",
        ),
        (
            "CODE_128C",
            "123456",
            320.0,
            80.0,
            BarcodeFormat::CODE_128,
            "123456",
        ),
        (
            "CODE_39 Extended",
            "CODE39",
            520.0,
            80.0,
            BarcodeFormat::CODE_39,
            "CODE39",
        ),
    ];
    assert!(cases.len() >= 5, "一维码回读至少 5 个格式");
    for (format, content, width, height, decode_format, expected) in cases {
        let decoded = render_and_decode(format, content, width, height, decode_format, &fonts)
            .unwrap_or_else(|| panic!("{format}/{content}: rxing 未能解码"));
        assert_eq!(decoded, expected, "{format}/{content}");
    }
}

#[test]
fn should_roundtrip_bookland_as_ean13() {
    let (_dir, fonts) = empty_registry("roundtrip-bookland");
    // ISBN 0306406152 → EAN-13 9780306406157。
    let decoded = render_and_decode(
        "BOOKLAND",
        "0306406152",
        320.0,
        80.0,
        BarcodeFormat::EAN_13,
        &fonts,
    )
    .expect("BOOKLAND 应可解码");
    assert_eq!(decoded, "9780306406157");
}

#[test]
fn should_reject_empty_text_when_rendering() {
    // 移植源 BarcodeRenderToImageTest：空内容由底层编码器抛异常透传。
    let (_dir, fonts) = empty_registry("empty-text");
    for (format, width, height) in [
        ("CODE_128", 120.0, 60.0),
        ("QR_CODE", 120.0, 120.0),
        ("EAN_13", 200.0, 60.0),
        ("POSTNET", 160.0, 40.0),
    ] {
        let result = render_barcode(format, "", width, height, 0.0, 0, 1, &fonts, None);
        assert!(result.is_err(), "{format}");
    }
}

#[test]
fn should_render_non_empty_images_for_each_library_path() {
    // 移植源 BarcodeRenderToImageTest：ZXing/JBarcode/Barbecue/Barcode4J 代表码制均非空。
    let (_dir, fonts) = empty_registry("non-empty");
    for (format, content) in [
        ("CODE_128", "ABC-1234"),
        ("CODE_39", "ABC-1234"),
        ("EAN_13", "6920202888883"),
        ("CODE_128B", "ABC-1234"),
        ("QR_CODE", "ABC-1234"),
        ("MSI/Plessey", "1234"),
        ("Royal Mail Customer Barcode", "HELLO"),
    ] {
        let rendered = render_barcode(format, content, 120.0, 60.0, 0.0, 0, 1, &fonts, None)
            .unwrap_or_else(|error| panic!("{format}: {error}"))
            .unwrap_or_else(|| panic!("{format}: 应有位图"));
        assert!(
            rendered.image.width() > 0 && rendered.image.height() > 0,
            "{format}"
        );
        assert!(
            rendered
                .image
                .pixels()
                .any(|pixel| *pixel != image::Rgba([255, 255, 255, 255])),
            "{format}: 图像不应为全白"
        );
    }
}

#[test]
fn should_fallback_unknown_format_to_code128_bitmap() {
    // 移植源 BarcodeRenderToImageTest：未注册格式回退 CODE_128。
    let (_dir, fonts) = empty_registry("fallback");
    let unknown = render_barcode("NOT_A_FORMAT", "X1", 120.0, 60.0, 0.0, 0, 1, &fonts, None)
        .expect("渲染")
        .expect("应有位图");
    let code128 = render_barcode("CODE_128", "X1", 120.0, 60.0, 0.0, 0, 1, &fonts, None)
        .expect("渲染")
        .expect("应有位图");
    assert_eq!(unknown.image, code128.image);
}

#[test]
fn should_normalize_unknown_rotation() {
    let (_dir, fonts) = empty_registry("rotation");
    let base = render_barcode("CODE_128", "123456", 200.0, 60.0, 0.0, 0, 1, &fonts, None)
        .expect("渲染")
        .expect("应有位图");
    for rotate in [45, -90, 360, 91, i32::MIN] {
        let other = render_barcode(
            "CODE_128", "123456", 200.0, 60.0, 0.0, rotate, 1, &fonts, None,
        )
        .expect("渲染")
        .expect("应有位图");
        assert_eq!(other.image, base.image, "rotate={rotate}");
    }
    let rotated = render_barcode("CODE_128", "123456", 200.0, 60.0, 0.0, 90, 1, &fonts, None)
        .expect("渲染")
        .expect("应有位图");
    assert_eq!(
        (rotated.image.width(), rotated.image.height()),
        (base.image.height(), base.image.width())
    );
    assert_ne!(rotated.image, base.image);
}

#[test]
fn should_render_deterministically_twice() {
    let (_dir, fonts) = empty_registry("deterministic");
    for (format, content) in [
        ("QR_CODE", "HELLO"),
        ("CODE_128", "ABC-123"),
        ("POSTNET", "12345"),
        ("Royal Mail Customer Barcode", "HELLO"),
    ] {
        let first = render_barcode(format, content, 160.0, 60.0, 8.0, 0, 1, &fonts, None)
            .expect("渲染")
            .expect("应有位图");
        let second = render_barcode(format, content, 160.0, 60.0, 8.0, 0, 1, &fonts, None)
            .expect("渲染")
            .expect("应有位图");
        assert_eq!(
            encode_png(&first.image),
            encode_png(&second.image),
            "{format} 两次渲染应逐字节一致"
        );
    }
}
