//! 规则合成/回显 Java Golden 对齐测试。
//!
//! 核心逻辑：按 `id` 合并 `tests/fixtures/rulegen/cases.json` 与 `golden.json`，逐用例
//! 重放行轨/码轨合成、回显反解、回测/提取与工作台主规则合成，断言与源 Java 实现产出
//! 逐字一致（夹具由 `scripts/gen-p5-goldens.ps1` 以源 `target/classes` 生成，不在仓库
//! 手写期望值）。
//! 设计意图：Golden 覆盖字面转义、档位、嵌套、部分重叠、忽略折叠、控制字符、emoji/
//! 中文 UTF-16 偏移、手改锁与主规则回测，任何差异即端口语义漂移。

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use ol_ocr::rulegen::{
    ComposedRegex, FoldedRange, MarkedRange, RangeMark, ValueTier, WorkbenchModel,
    compose_named_ranges, compose_template_ranges, count_qr_hits, extract_groups,
    revert_ignored_ranges,
};
use serde_json::Value;

/// 读取夹具 JSON 数组文件。
///
/// 形参 `name`：`tests/fixtures/rulegen` 下的文件名。
fn load_fixture(name: &str) -> Vec<Value> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("rulegen")
        .join(name);
    let text = fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("读取夹具失败 {}: {err}", path.display()));
    let value: Value = serde_json::from_str(&text)
        .unwrap_or_else(|err| panic!("解析夹具失败 {}: {err}", path.display()));
    value
        .as_array()
        .unwrap_or_else(|| panic!("夹具必须是数组: {}", path.display()))
        .clone()
}

/// 按 `id` 建立夹具索引（重复 `id` 视为夹具损坏）。
///
/// 形参 `items`：夹具对象数组。
fn index_by_id(items: Vec<Value>) -> BTreeMap<String, Value> {
    let mut map = BTreeMap::new();
    for item in items {
        let id = item["id"]
            .as_str()
            .unwrap_or_else(|| panic!("夹具项缺少 id: {item}"))
            .to_owned();
        assert!(map.insert(id.clone(), item).is_none(), "夹具 id 重复: {id}");
    }
    map
}

/// 读取 JSON 无符号整数。
///
/// 形参 `value`：JSON 值。
fn as_usize(value: &Value) -> usize {
    value
        .as_u64()
        .unwrap_or_else(|| panic!("期望无符号整数: {value}")) as usize
}

/// 读取 JSON 可空字符串。
///
/// 形参 `value`：JSON 值。
fn as_optional_str(value: &Value) -> Option<&str> {
    value.as_str()
}

/// 读取档位名（`UNRESTRICTED`/`NUMERIC`/`ALPHANUMERIC`）。
///
/// 形参 `value`：JSON 值。
fn as_tier(value: &Value) -> ValueTier {
    match value.as_str() {
        Some("UNRESTRICTED") => ValueTier::Unrestricted,
        Some("NUMERIC") => ValueTier::Numeric,
        Some("ALPHANUMERIC") => ValueTier::Alphanumeric,
        other => panic!("未知档位: {other:?}"),
    }
}

/// 解析行轨标记段：`[start,end,name,tier]`。
///
/// 形参 `value`：JSON 数组。
fn parse_marks(value: &Value) -> Vec<RangeMark> {
    value
        .as_array()
        .unwrap_or_else(|| panic!("marks 必须是数组: {value}"))
        .iter()
        .map(|mark| {
            let array = mark.as_array().unwrap_or_else(|| panic!("mark 必须是数组"));
            RangeMark::new(
                as_usize(&array[0]),
                as_usize(&array[1]),
                array[2].as_str().unwrap_or_else(|| panic!("mark 缺少组名")),
                as_tier(&array[3]),
            )
        })
        .collect()
}

/// 解析忽略区间：`[start,end]`。
///
/// 形参 `value`：JSON 数组。
fn parse_folds(value: &Value) -> Vec<FoldedRange> {
    value
        .as_array()
        .unwrap_or_else(|| panic!("folds 必须是数组: {value}"))
        .iter()
        .map(|fold| {
            let array = fold.as_array().unwrap_or_else(|| panic!("fold 必须是数组"));
            FoldedRange::new(as_usize(&array[0]), as_usize(&array[1]))
        })
        .collect()
}

/// 解析码轨标记区间：`[start,end,text,name,tier]`（name/tier 可 null）。
///
/// 形参 `value`：JSON 数组。
fn parse_qr_ranges(value: &Value) -> Vec<MarkedRange> {
    value
        .as_array()
        .unwrap_or_else(|| panic!("ranges 必须是数组: {value}"))
        .iter()
        .map(|range| {
            let array = range
                .as_array()
                .unwrap_or_else(|| panic!("range 必须是数组"));
            let mut parsed = MarkedRange::new(
                as_usize(&array[0]),
                as_usize(&array[1]),
                array[2]
                    .as_str()
                    .unwrap_or_else(|| panic!("range 缺少文本")),
            )
            .unwrap_or_else(|err| panic!("非法夹具区间: {err}"));
            if let Some(name) = as_optional_str(&array[3]) {
                parsed = parsed.with_group_name(name);
            }
            if array[4].is_string() {
                parsed = parsed.with_tier(as_tier(&array[4]));
            }
            parsed
        })
        .collect()
}

/// 解析字符串数组。
///
/// 形参 `value`：JSON 数组。
fn parse_strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .unwrap_or_else(|| panic!("字符串数组期望: {value}"))
        .iter()
        .map(|item| {
            item.as_str()
                .unwrap_or_else(|| panic!("字符串数组元素非法: {item}"))
                .to_owned()
        })
        .collect()
}

/// 解析模型输入中的行段/行忽略区间三元组 `[line,start,end]`。
///
/// 形参 `value`：JSON 数组。
fn parse_triples(value: &Value) -> Vec<(usize, usize, usize)> {
    value
        .as_array()
        .unwrap_or_else(|| panic!("三元组数组期望: {value}"))
        .iter()
        .map(|item| {
            let array = item.as_array().unwrap_or_else(|| panic!("三元组非法"));
            (
                as_usize(&array[0]),
                as_usize(&array[1]),
                as_usize(&array[2]),
            )
        })
        .collect()
}

/// 解析模型输入中的码段/码忽略区间二元组 `[start,end]`。
///
/// 形参 `value`：JSON 数组。
fn parse_pairs(value: &Value) -> Vec<(usize, usize)> {
    value
        .as_array()
        .unwrap_or_else(|| panic!("二元组数组期望: {value}"))
        .iter()
        .map(|item| {
            let array = item.as_array().unwrap_or_else(|| panic!("二元组非法"));
            (as_usize(&array[0]), as_usize(&array[1]))
        })
        .collect()
}

/// 断言行规则/主规则列表与模型输出一致。
///
/// 形参 `id`：用例标识（失败信息）；
/// 形参 `expected`：期望 JSON 数组（`line`/`regex`/`group_count`）；
/// 形参 `line_count`：模型行数；
/// 形参 `composer`：行索引到合成结果的取值闭包。
fn assert_line_rules(
    id: &str,
    expected: &Value,
    line_count: usize,
    composer: impl Fn(usize) -> Option<ComposedRegex>,
) {
    let entries = expected
        .as_array()
        .unwrap_or_else(|| panic!("{id}: 行规则期望必须是数组"));
    assert_eq!(entries.len(), line_count, "{id}: 行规则条目数");
    for entry in entries {
        let line = as_usize(&entry["line"]);
        let composed = composer(line).unwrap_or_else(|| panic!("{id}: 行 {line} 合成结果缺失"));
        assert_eq!(
            composed.regex(),
            entry["regex"]
                .as_str()
                .unwrap_or_else(|| panic!("{id}: regex 缺失")),
            "{id}: 行 {line} 正则"
        );
        assert_eq!(
            composed.group_count(),
            as_usize(&entry["group_count"]),
            "{id}: 行 {line} 组数"
        );
    }
}

/// 重放并校验工作台模型用例。
///
/// 形参 `id`：用例标识；
/// 形参 `case`：输入 JSON；
/// 形参 `expected`：期望 JSON。
fn check_model_case(id: &str, case: &Value, expected: &Value) {
    let lines = parse_strings(&case["lines"]);
    let mut model = WorkbenchModel::new();
    model.load_lines(&lines, &lines.join("\n"));
    for (line, start, end) in parse_triples(&case["line_segments"]) {
        assert!(
            model.add_segment_range(line, start, end),
            "{id}: 行段 [{line},{start},{end}) 注册失败"
        );
    }
    for (line, start, end) in parse_triples(&case["line_ignored"]) {
        assert!(
            model.register_ignored_range(line, start, end),
            "{id}: 行忽略区间 [{line},{start},{end}) 注册失败"
        );
    }
    let qr_contents = parse_strings(&case["qr_contents"]);
    model.load_qr_contents(&qr_contents);
    for (start, end) in parse_pairs(&case["qr_segments"]) {
        assert!(
            model.add_qr_segment(start, end),
            "{id}: 码段 [{start},{end}) 注册失败"
        );
    }
    for (start, end) in parse_pairs(&case["qr_ignored"]) {
        assert!(
            model.register_qr_ignored_range(start, end),
            "{id}: 码忽略区间 [{start},{end}) 注册失败"
        );
    }
    for pair in case["line_manual_rules"]
        .as_array()
        .unwrap_or_else(|| panic!("{id}: 行手改锁期望数组"))
    {
        let array = pair
            .as_array()
            .unwrap_or_else(|| panic!("{id}: 行手改锁非法"));
        let line = as_usize(&array[0]);
        let rule = array[1]
            .as_str()
            .unwrap_or_else(|| panic!("{id}: 行手改锁规则缺失"));
        assert!(
            model.manual_edit_line_rule(line, Some(rule)),
            "{id}: 行手改锁设置失败"
        );
    }
    model.set_ocr_anchor_mode(case["anchor_mode"].as_bool().unwrap_or(false));
    model.manual_edit_ocr_rule(as_optional_str(&case["ocr_manual_rule"]));
    model.manual_edit_qr_rule(as_optional_str(&case["qr_manual_rule"]));

    assert_line_rules(id, &expected["line_rules"], model.line_count(), |line| {
        model.compose_line(line)
    });
    assert_line_rules(
        id,
        &expected["auto_line_rules"],
        model.line_count(),
        |line| model.auto_line_rule(line),
    );
    assert_eq!(
        model.compose_ocr_master_rule(),
        expected["ocr_master_rule"]
            .as_str()
            .unwrap_or_else(|| panic!("{id}: ocr_master_rule 缺失")),
        "{id}: 文字轨主规则"
    );
    assert_eq!(
        model.auto_ocr_master_rule(),
        expected["auto_ocr_master_rule"]
            .as_str()
            .unwrap_or_else(|| panic!("{id}: auto_ocr_master_rule 缺失")),
        "{id}: 自动文字轨主规则"
    );
    assert_eq!(
        model.compose_qr_master_rule(),
        expected["qr_master_rule"]
            .as_str()
            .unwrap_or_else(|| panic!("{id}: qr_master_rule 缺失")),
        "{id}: 主表码规则"
    );
    assert_eq!(
        model.auto_qr_master_rule(),
        expected["auto_qr_master_rule"]
            .as_str()
            .unwrap_or_else(|| panic!("{id}: auto_qr_master_rule 缺失")),
        "{id}: 自动主表码规则"
    );
    assert_eq!(
        model.qr_master_rule_hit_count(),
        expected["qr_hit_count"]
            .as_i64()
            .unwrap_or_else(|| panic!("{id}: qr_hit_count 缺失")) as i32,
        "{id}: 主表码规则回测命中数"
    );
}

/// 逐用例对照 Java Golden。
#[test]
fn should_match_java_rulegen_goldens() {
    let cases = index_by_id(load_fixture("cases.json"));
    let goldens = index_by_id(load_fixture("golden.json"));
    assert_eq!(
        cases.len(),
        goldens.len(),
        "cases 与 golden 用例数量必须一致"
    );
    assert!(cases.len() >= 100, "夹具规模异常: {}", cases.len());

    for (id, case) in &cases {
        let expected = goldens
            .get(id)
            .unwrap_or_else(|| panic!("缺少 golden: {id}"));
        match case["kind"]
            .as_str()
            .unwrap_or_else(|| panic!("{id}: kind 缺失"))
        {
            "regex" => {
                let composed = compose_named_ranges(
                    case["line"]
                        .as_str()
                        .unwrap_or_else(|| panic!("{id}: line 缺失")),
                    &parse_marks(&case["marks"]),
                    &parse_folds(&case["folds"]),
                );
                assert_eq!(
                    composed.regex(),
                    expected["regex"]
                        .as_str()
                        .unwrap_or_else(|| panic!("{id}: regex 缺失")),
                    "{id}: 行轨合成正则"
                );
                assert_eq!(
                    composed.group_count(),
                    as_usize(&expected["group_count"]),
                    "{id}: 行轨捕获组数"
                );
            }
            "qr" => {
                let composed = compose_template_ranges(
                    case["content"]
                        .as_str()
                        .unwrap_or_else(|| panic!("{id}: content 缺失")),
                    &parse_qr_ranges(&case["ranges"]),
                    &parse_folds(&case["folds"]),
                );
                assert_eq!(
                    composed.regex(),
                    expected["regex"]
                        .as_str()
                        .unwrap_or_else(|| panic!("{id}: regex 缺失")),
                    "{id}: 码轨合成正则"
                );
                let fragments = expected["fragments"]
                    .as_array()
                    .unwrap_or_else(|| panic!("{id}: fragments 缺失"));
                assert_eq!(composed.fragments().len(), fragments.len(), "{id}: 片段数");
                for (fragment, expected_fragment) in
                    composed.fragments().iter().zip(fragments.iter())
                {
                    let array = expected_fragment
                        .as_array()
                        .unwrap_or_else(|| panic!("{id}: 片段必须是数组"));
                    assert_eq!(
                        fragment.text(),
                        array[0]
                            .as_str()
                            .unwrap_or_else(|| panic!("{id}: 片段文本缺失")),
                        "{id}: 片段文本"
                    );
                    assert_eq!(fragment.group_no(), as_usize(&array[1]), "{id}: 片段组号");
                    assert_eq!(fragment.start(), as_usize(&array[2]), "{id}: 片段起点");
                    assert_eq!(fragment.end(), as_usize(&array[3]), "{id}: 片段终点");
                }
            }
            "revert" => {
                let ranges = revert_ignored_ranges(
                    case["regex"]
                        .as_str()
                        .unwrap_or_else(|| panic!("{id}: regex 缺失")),
                    case["text"]
                        .as_str()
                        .unwrap_or_else(|| panic!("{id}: text 缺失")),
                );
                assert_eq!(
                    ranges,
                    parse_folds(&expected["ranges"]),
                    "{id}: 忽略区间反解"
                );
            }
            "count" => {
                let contents = parse_strings(&case["contents"]);
                let hits = count_qr_hits(
                    case["regex"]
                        .as_str()
                        .unwrap_or_else(|| panic!("{id}: regex 缺失")),
                    &contents,
                );
                assert_eq!(
                    hits,
                    expected["hits"]
                        .as_i64()
                        .unwrap_or_else(|| panic!("{id}: hits 缺失")) as i32,
                    "{id}: 全码回测命中数"
                );
            }
            "extract" => {
                let groups = extract_groups(
                    case["regex"]
                        .as_str()
                        .unwrap_or_else(|| panic!("{id}: regex 缺失")),
                    case["content"]
                        .as_str()
                        .unwrap_or_else(|| panic!("{id}: content 缺失")),
                );
                assert_eq!(
                    groups,
                    parse_strings(&expected["groups"]),
                    "{id}: 捕获组提取"
                );
            }
            "model" => check_model_case(id, case, expected),
            other => panic!("{id}: 未知用例类别 {other}"),
        }
    }
}
