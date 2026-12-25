//! 条码码文字 Java Golden 对拍。
//!
//! 读取 `tests/fixtures/render/golden/barcode_text` 下的 Java 实测量（源
//! `BarcodeTextLayout.completeCodeText`/`layout` 生成），逐条断言校验位补全文本、
//! 分段文本、区域比例（f32 精确位）与对齐方式与 Java 完全一致。
//!
//! Golden 共 35 条：EAN_8/EAN_13/UPC_A/UPC_E 的 N-1/N/N+1/不足/空、padding 1..4、
//! 未知/空格式与非 EAN 码制。Java 的 null 入参在 Rust 侧不可表达，夹具中的 null
//! 按空串等价比对（Java null 文本返回 null、null 布局返回空列表，空串行为相同）。
//! 本测试不联网、不写文件；增减用例须同步重新生成 Java 夹具并更新数量断言。

use std::fs;
use std::path::{Path, PathBuf};

use ol_print::barcode::{SegmentAlign, complete_code_text, layout_text};
use serde_json::Value;

/// `barcode_text` Golden 目录。
fn golden_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("render")
        .join("golden")
        .join("barcode_text")
}

/// 列出目录下全部 `.json` 夹具并按文件名排序。
///
/// 形参 `dir`：Golden 目录。
fn list_goldens(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .expect("barcode_text Golden 目录应可读取")
        .map(|entry| entry.expect("目录项应可读取").path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .collect();
    files.sort();
    files
}

/// 解析夹具中的对齐枚举字符串。
///
/// 形参 `value`：JSON 字段 `align`。
fn parse_align(value: &Value) -> SegmentAlign {
    match value.as_str().expect("分段缺少字符串字段 align") {
        "LEFT" => SegmentAlign::Left,
        "CENTER" => SegmentAlign::Center,
        "RIGHT" => SegmentAlign::Right,
        other => panic!("未知对齐方式: {other}"),
    }
}

/// 把 JSON 数字按 f32 解析并取位模式，保证与 Java `float` 逐位相等。
///
/// 形参 `value`：JSON 比例数字（Java `Float.toString` 的最短十进制表示）。
fn ratio_bits(value: &Value) -> u32 {
    (value.as_f64().expect("分段比例应为数字") as f32).to_bits()
}

#[test]
fn should_match_all_java_barcode_text_goldens() {
    let files = list_goldens(&golden_dir());
    assert_eq!(
        files.len(),
        35,
        "barcode_text Golden 数量应为 35（与 Java 生成器输出一致）"
    );
    let mut failures = Vec::new();
    for path in &files {
        let name = path.file_name().map_or_else(
            || path.display().to_string(),
            |name| name.to_string_lossy().into(),
        );
        let bytes = fs::read(path).expect("barcode_text Golden 应可读取");
        let golden: Value =
            serde_json::from_slice(&bytes).expect("barcode_text Golden 应为合法 JSON");
        // Java null 入参在 Rust 侧按空串等价处理。
        let format = golden["format"].as_str().unwrap_or("");
        let code_text = golden["codeText"].as_str().unwrap_or("");
        let padding_type = golden["paddingType"]
            .as_i64()
            .expect("Golden 缺少整数字段 paddingType") as i32;
        let expected_text = golden["text"].as_str().unwrap_or("");

        let actual_text = complete_code_text(code_text, format);
        if actual_text != expected_text {
            failures.push(format!(
                "{name}: 补全文本不一致 expected={expected_text:?} actual={actual_text:?}"
            ));
        }

        let actual_segments = layout_text(code_text, format, padding_type);
        let expected_segments = golden["segments"]
            .as_array()
            .expect("Golden 缺少数组字段 segments");
        if actual_segments.len() != expected_segments.len() {
            failures.push(format!(
                "{name}: 分段数量不一致 expected={} actual={}",
                expected_segments.len(),
                actual_segments.len()
            ));
            continue;
        }
        for (index, (actual, expected)) in actual_segments
            .iter()
            .zip(expected_segments.iter())
            .enumerate()
        {
            let expected_align = parse_align(&expected["align"]);
            let expected_segment_text = expected["text"].as_str().expect("分段缺少文本");
            if actual.text != expected_segment_text
                || actual.align != expected_align
                || actual.area_start_ratio.to_bits() != ratio_bits(&expected["areaStartRatio"])
                || actual.area_width_ratio.to_bits() != ratio_bits(&expected["areaWidthRatio"])
            {
                failures.push(format!(
                    "{name}: 分段 {index} 不一致 expected=({expected_segment_text:?}, {}, {:e}, {:e}) actual=({:?}, {:?}, {:e}, {:e})",
                    expected_align_name(&expected_align),
                    ratio_bits(&expected["areaStartRatio"]) as f32,
                    ratio_bits(&expected["areaWidthRatio"]) as f32,
                    actual.text,
                    actual.align,
                    actual.area_start_ratio,
                    actual.area_width_ratio
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "barcode_text Golden 不一致（{} 处）：\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// 对齐枚举的稳定名称，仅用于失败信息。
///
/// 形参 `align`：对齐方式。
fn expected_align_name(align: &SegmentAlign) -> &'static str {
    match align {
        SegmentAlign::Left => "LEFT",
        SegmentAlign::Center => "CENTER",
        SegmentAlign::Right => "RIGHT",
    }
}
