//! 字体度量 Java Golden 对拍。
//!
//! 读取 `tests/fixtures/render/golden/font_metrics` 的每条 Java 实测结果，按 Golden 记录的
//! 字体文件 SHA256 校验本机字体版本：字体缺失或 SHA256 不一致时跳过并打印原因（不伪造通过）；
//! SHA256 一致但加载失败属于实现缺陷，测试直接失败。
//!
//! 断言口径（与生成 Golden 的 PDFBox `getStringWidth` 对齐）：
//! - `measure(text, size)` 与 `stringWidth * size / 1000` 在 `f32` 下逐位相等；
//! - 逐字符宽度等于 `Math.round(advance * 1000f / unitsPerEm)`；
//! - 字符 glyph id 与 Golden 的 `code` 一致。
//!
//! 本测试不联网、不写文件。

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use ol_print::fonts::{FontFace, FontId};
use serde_json::{Value, from_slice};
use sha2::{Digest, Sha256};

/// 字体 Golden 目录。
fn golden_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("render")
        .join("golden")
        .join("font_metrics")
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

/// 单个字体的可用状态：已加载或跳过原因。
enum FaceState {
    /// SHA256 与 Golden 一致且加载成功。
    Loaded(Box<FontFace>),
    /// 字体缺失或 SHA256 不一致，记录跳过原因。
    Skipped(String),
}

/// 按 Golden 记录的 SHA256 加载字体。
///
/// 形参 `path`：字体文件路径；`expected_sha`：Golden 记录的 SHA256。
///
/// 字体缺失或 SHA 不一致返回 [`FaceState::Skipped`]；SHA 一致但解析失败直接 panic
/// （属于实现缺陷而非环境缺失）。
fn load_font(path: &Path, expected_sha: &str) -> FaceState {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => {
            return FaceState::Skipped(format!("字体缺失或不可读: {}: {error}", path.display()));
        }
    };
    let actual_sha = sha256_hex(&bytes);
    if actual_sha != expected_sha {
        return FaceState::Skipped(format!(
            "字体 SHA256 不一致: {}（Golden {expected_sha}，本机 {actual_sha}）",
            path.display()
        ));
    }
    match FontFace::load(FontId(0), path, 0) {
        Ok(face) => FaceState::Loaded(Box::new(face)),
        Err(error) => panic!(
            "字体 SHA256 与 Golden 一致但加载失败: {}: {error}",
            path.display()
        ),
    }
}

#[test]
fn should_match_java_font_metrics_golden() {
    let dir = golden_dir();
    let mut files: Vec<PathBuf> = fs::read_dir(&dir)
        .expect("字体 Golden 目录应存在")
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            (path.extension().and_then(|ext| ext.to_str()) == Some("json")).then_some(path)
        })
        .collect();
    files.sort();
    assert!(!files.is_empty(), "字体 Golden 目录不应为空");

    let mut cache: HashMap<String, FaceState> = HashMap::new();
    let mut checked = 0usize;
    let mut skipped = 0usize;

    for file in files {
        let file_name = file
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned();
        let golden: Value =
            from_slice(&fs::read(&file).expect("读取 Golden")).expect("解析 Golden JSON");
        let font_path = golden["fontPath"]
            .as_str()
            .expect("Golden 应包含 fontPath")
            .to_owned();
        let expected_sha = golden["fontSha256"]
            .as_str()
            .expect("Golden 应包含 fontSha256")
            .to_owned();

        let state = cache
            .entry(font_path.clone())
            .or_insert_with(|| load_font(Path::new(&font_path), &expected_sha));
        let face = match state {
            FaceState::Loaded(face) => face,
            FaceState::Skipped(reason) => {
                skipped += 1;
                eprintln!("SKIP {file_name}: {reason}");
                continue;
            }
        };
        if golden["status"].as_str() != Some("ok") {
            skipped += 1;
            eprintln!(
                "SKIP {file_name}: Golden status={:?} reason={:?}",
                golden["status"], golden["reason"]
            );
            continue;
        }
        if let Some(size_bytes) = golden["sizeBytes"].as_u64() {
            assert_eq!(
                face.data().len() as u64,
                size_bytes,
                "{file_name}: 字体字节数与 Golden 不一致"
            );
        }

        let text = golden["text"].as_str().expect("Golden 应包含 text");
        let string_width = golden["stringWidth"]
            .as_f64()
            .expect("Golden 应包含 stringWidth") as f32;
        // Java 调用口径：getStringWidth(text) * fontSize / 1000。
        for font_size in [10.0f32, 12.5f32] {
            assert_eq!(
                face.measure(text, font_size),
                string_width * font_size / 1000.0,
                "{file_name}: measure({text:?}, {font_size}) 与 Java getStringWidth 不一致"
            );
        }

        let char_widths = golden["charWidths"]
            .as_array()
            .expect("Golden 应包含 charWidths");
        let scale = 1000.0f32 / f32::from(face.units_per_em);
        for char_width in char_widths {
            let char_text = char_width["text"].as_str().expect("charWidths 应包含 text");
            let code = char_width["code"].as_u64().expect("charWidths 应包含 code") as u16;
            let width = char_width["width"]
                .as_f64()
                .expect("charWidths 应包含 width") as f32;
            let ch = char_text
                .chars()
                .next()
                .expect("charWidths.text 应为单个字符");
            assert_eq!(
                face.glyph(ch),
                Some(code),
                "{file_name}: 字符 {ch:?} 的 glyph id 与 Golden 不一致"
            );
            assert_eq!(
                face.measure(char_text, 1000.0),
                width,
                "{file_name}: 字符 {ch:?} 的 1/1000 em 宽度与 Golden 不一致"
            );
            let advance = face.advance(ch).expect("Golden 字符应有 hmtx 步进") as f32;
            assert_eq!(
                (advance * scale).round(),
                width,
                "{file_name}: 字符 {ch:?} 的 hmtx 步进取整与 Golden 不一致"
            );
        }
        checked += 1;
    }

    eprintln!("font_metrics Golden: 已校验 {checked} 个用例，跳过 {skipped} 个（原因见上）");
}
