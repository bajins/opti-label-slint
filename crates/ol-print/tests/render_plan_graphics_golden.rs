//! Graphics 分页计划 Java Golden 对拍。
//!
//! 读取 `tests/fixtures/render` 下的 `cases/graphics_plan` 与 `golden/graphics_plan`：
//! 用例的 `panel`/`datas` 与 Rust `PrintPanel`/`PrintData` 同构，Golden 由源
//! `PrintPanelGraphicsRenderer` 构造期分页计划经反射导出（页数、标签索引、mm 偏移、
//! 行区间、段页码、表头策略与行序号基值）。本测试逐值断言 Rust 分页结果与 Java 一致，
//! 坐标按 4 位小数比较以避免 f32 末位噪声；同时断言同一输入两次分页结果一致。
//!
//! 覆盖：多联行列与边距、表格溢出独占页、表头固定、首页表头隐藏、首段共页、
//! 空数据占位、空表格行占位、双表格标签溢出后槽位重置、缩放与不打印高度除法。

use std::fs;
use std::path::{Path, PathBuf};

use ol_core::print::context::PdfPrintContext;
use ol_core::print::data::PrintData;
use ol_core::print::model::PrintPanel;
use ol_print::render::{LabelPlan, RenderInput, paginate_graphics};
use serde_json::{Map, Value, json};

/// 本组用例数（夹具增删必须同步修改，确保覆盖变化经过审查）。
const GRAPHICS_PLAN_CASES: usize = 9;

/// 夹具根目录：`crates/ol-print/tests/fixtures/render`。
fn fixture_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("render")
}

/// 列出目录下全部 `.json` 文件并按文件名排序。
///
/// 形参 `dir`：目标目录。
fn list_json(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .expect("graphics_plan 目录应可读取")
        .map(|entry| entry.expect("目录项应可读取").path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .collect();
    files.sort();
    files
}

/// 四舍五入到 4 位小数（快照比较口径）。
///
/// 形参 `value`：原始单精度值。
fn round4(value: f32) -> f64 {
    (f64::from(value) * 10_000.0).round() / 10_000.0
}

/// 把标签分段转为快照值。
///
/// 形参 `label`：分页产出的标签分段。
fn label_json(label: &LabelPlan) -> Value {
    json!({
        "dataIndex": label.data_index,
        "printLeftMm": round4(label.print_left_mm),
        "printTopMm": round4(label.print_top_mm),
        "tableRowStart": label.table_row_start,
        "tableRowEnd": label.table_row_end,
        "segPage": label.seg_page,
        "drawHeader": label.draw_header,
        "tableSortBase": label.table_sort_base,
        "drawNonTable": label.draw_non_table,
    })
}

/// 递归把 JSON 中的浮点数四舍五入到 4 位小数；整数保持原样。
///
/// 形参 `value`：任意 JSON 值。
fn round_json(value: &Value) -> Value {
    match value {
        Value::Number(number) if number.is_f64() => {
            let rounded = (number.as_f64().unwrap_or_default() * 10_000.0).round() / 10_000.0;
            Value::from(rounded)
        }
        Value::Array(items) => Value::Array(items.iter().map(round_json).collect()),
        Value::Object(map) => {
            let mut rounded = Map::new();
            for (key, item) in map {
                rounded.insert(key.clone(), round_json(item));
            }
            Value::Object(rounded)
        }
        other => other.clone(),
    }
}

/// 把分页结果转为与 Java Golden 同构的快照值。
///
/// 形参 `pages`：分页产出的页列表。
fn pages_json(pages: &[Vec<LabelPlan>]) -> Value {
    json!({
        "totalPages": pages.len(),
        "pages": pages
            .iter()
            .map(|page| page.iter().map(label_json).collect::<Vec<_>>())
            .collect::<Vec<_>>(),
    })
}

#[test]
fn should_match_all_java_graphics_plan_goldens() {
    let root = fixture_root();
    let case_dir = root.join("cases").join("graphics_plan");
    let golden_dir = root.join("golden").join("graphics_plan");
    let cases = list_json(&case_dir);
    let goldens = list_json(&golden_dir);
    assert_eq!(
        cases.len(),
        GRAPHICS_PLAN_CASES,
        "graphics_plan 用例数应与固定覆盖一致"
    );
    assert_eq!(cases.len(), goldens.len(), "cases 与 golden 必须一一对应");
    let ctx = PdfPrintContext::create_default();
    for case_path in &cases {
        let name = case_path.file_name().map_or_else(
            || case_path.display().to_string(),
            |name| name.to_string_lossy().into(),
        );
        let case_bytes = fs::read(case_path).expect("graphics_plan 用例应可读取");
        let case: Value = serde_json::from_slice(&case_bytes).expect("用例应为合法 JSON");
        let panel_value = case.get("panel").expect("用例缺少 panel");
        let panel: PrintPanel =
            serde_json::from_value(panel_value.clone()).expect("panel 应可解析为 PrintPanel");
        let datas: Vec<PrintData> = case
            .get("datas")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(|item| item.as_object().cloned().expect("数据行应为对象"))
                    .collect()
            })
            .unwrap_or_default();
        let page_width_mm = case
            .get("pageWidth")
            .and_then(Value::as_f64)
            .expect("用例缺少 pageWidth") as f32;
        let page_height_mm = case
            .get("pageHeight")
            .and_then(Value::as_f64)
            .expect("用例缺少 pageHeight") as f32;
        let input = RenderInput {
            panel: &panel,
            datas: &datas,
            ctx: &ctx,
            page_width_mm,
            page_height_mm,
        };
        let pages = paginate_graphics(&input);
        let repeated = paginate_graphics(&input);
        assert_eq!(pages, repeated, "同一输入两次分页结果应一致: {name}");

        let golden_path = golden_dir.join(Path::new(&name));
        let golden_bytes = fs::read(&golden_path)
            .unwrap_or_else(|error| panic!("缺少 Golden {}: {error}", golden_path.display()));
        let golden: Value = serde_json::from_slice(&golden_bytes).expect("Golden 应为合法 JSON");
        let actual = round_json(&pages_json(&pages));
        let expected = round_json(&golden);
        assert_eq!(
            actual, expected,
            "Graphics 分页结果与 Java Golden 不一致: {name}"
        );
    }
}
