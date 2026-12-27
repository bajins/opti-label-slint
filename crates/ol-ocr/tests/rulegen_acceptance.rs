//! P5 规则工作台纯逻辑端到端验收。
//!
//! 覆盖跨模块往返（不重复 121 例 Java Golden 重放与各模块单测）：
//! - OCR 块 → `WorkbenchModel` 行/码标记（段、忽略/折叠区间、档位、字段、替换规则）→
//!   合成文字轨/主表码主规则 → 由合成规则反解组区间与忽略通配重建全新模型 → 主规则与
//!   段配置逐项一致（往返固定点）；
//! - 二维码 `compose_template_ranges` + `count_qr_hits` + `extract_groups` 在嵌套、
//!   部分重叠（前瞻）、忽略折叠区间上的往返，`revert_ignored_ranges` 反解回原区间；
//! - `ConfirmCollector` → `ConfirmPlan`：新增/覆盖/冲突统计、确认弹窗空白单元格折叠、
//!   主规则清除意图、`apply_to` 字段级覆盖（保留备注/未生成字段）、引用失配警示。
//!
//! 全部为内存纯逻辑，不依赖 Slint/数据库；Java Golden 夹具（`tests/fixtures/rulegen`）
//! 与 `rulegen_golden.rs` 已逐条覆盖算法输出，本文件只验证跨 API 的组合语义。

use ol_core::javacompat::regex::JavaRegex;
use ol_core::rule::block::OcrTextBlock;
use ol_ocr::rulegen::{
    ConfirmCollector, ConfirmPlan, FieldSourceGroup, FoldedRange, MarkedRange, MasterRulePlan,
    RuleBase, SegSource, ValueTier, WorkbenchModel, compose_template_ranges, count_qr_hits,
    extract_groups, initial_master_rule, master_rule_plan_from_edit, revert_ignored_ranges,
};

/// 构造 OCR 块（保留行框几何，覆盖 `load_ocr_blocks` 路径）。
///
/// 形参 `text`：行文本；
/// 形参 `y`：行框顶部 y 坐标。
fn block(text: &str, y: i32) -> OcrTextBlock {
    OcrTextBlock {
        text: text.to_owned(),
        x: 10,
        y,
        width: 220,
        height: 20,
        confidence: 0.98,
    }
}

/// 三行 OCR 块 + 一行仅忽略通配的备注行。
fn ocr_blocks() -> Vec<OcrTextBlock> {
    vec![
        block("PN: ZXMP6A17GQTA", 10),
        block("LOT:20260826", 40),
        block("QTY:120", 70),
        block("REMARK:IGNORE-ME", 100),
    ]
}

/// 二维码内容（两个可标段 + 末尾字符折叠）。
const QR_CONTENT: &str = "*A123*B456*";

/// 构造带行/码标记的源模型：字段、档位、替换规则、忽略区间与二维码段齐备。
fn source_model() -> WorkbenchModel {
    let mut model = WorkbenchModel::new();
    model.load_ocr_blocks(&ocr_blocks());

    // 行 0：PN 值段（字母数字档位），段外 `PN: ` 由合成器字面转义。
    assert!(model.add_segment_range(0, 4, 16));
    let pn = model.segments_of(0).expect("行 0 存在")[0].clone();
    assert!(model.set_segment_field(&pn, Some("pn")));
    assert!(model.set_segment_tier(&pn, Some(ValueTier::Alphanumeric)));
    assert!(model.set_segment_escape(&pn, Some("PN-CLEAN")));

    // 行 1：前缀 `LOT:` 忽略通配 + 8 位数字段（数字档位）。
    assert!(model.register_ignored_range(1, 0, 4));
    assert!(model.add_segment_range(1, 4, 12));
    let lot = model.segments_of(1).expect("行 1 存在")[0].clone();
    assert!(model.set_segment_field(&lot, Some("lot")));
    assert!(model.set_segment_tier(&lot, Some(ValueTier::Numeric)));
    assert!(model.set_segment_escape(&lot, Some("LOT-CLEAN\nCOMMON")));

    // 行 2：数量段（数字档位）。
    assert!(model.add_segment_range(2, 4, 7));
    let qty = model.segments_of(2).expect("行 2 存在")[0].clone();
    assert!(model.set_segment_field(&qty, Some("qty")));
    assert!(model.set_segment_tier(&qty, Some(ValueTier::Numeric)));

    // 行 3：整行忽略（折叠为惰性通配）。
    assert!(model.register_ignored_range(3, 0, 16));

    // 码轨：末尾字符折叠 + 两个标段（字段覆盖文字轨与码轨并存的场景）。
    model.load_qr_contents(&[QR_CONTENT]);
    assert!(model.register_qr_ignored_range(10, 11));
    assert!(model.add_qr_segment(1, 5));
    assert!(model.add_qr_segment(6, 10));
    let sn = model.qr_segments()[0].clone();
    assert!(model.set_segment_field(&sn, Some("sn")));
    let pn_qr = model.qr_segments()[1].clone();
    assert!(model.set_segment_field(&pn_qr, Some("pn")));
    assert!(model.set_segment_escape(&pn_qr, Some("PN-CLEAN")));

    model
}

/// 由源模型合成规则反解重建全新模型（组区间 + 忽略通配 + 段配置）。
///
/// 形参 `source`：已完成标记的源模型（无手改锁）。
fn reproduce_model(source: &WorkbenchModel) -> WorkbenchModel {
    let mut fresh = WorkbenchModel::new();
    fresh.load_ocr_blocks(&ocr_blocks());
    let line_config = source.segment_config_snapshot(SegSource::Line);
    for line_index in 0..source.line_count() {
        let text = source.line_text(line_index).expect("行文本存在");
        let composed = source.compose_line(line_index).expect("行规则存在");
        let regex = JavaRegex::compile(composed.regex()).expect("合成行规则应可编译");
        let matched = regex.find(text).expect("合成行规则应命中源文本");
        for segment in source.segments_of(line_index).expect("行段存在") {
            let (start, end) = matched
                .group_named_span(segment.group_name())
                .unwrap_or_else(|| panic!("组 {} 应出现在行规则中", segment.group_name()));
            let config = line_config
                .get(segment.group_name())
                .expect("段配置快照应包含组名");
            let cloned = fresh
                .reproduce_segment(
                    SegSource::Line,
                    line_index,
                    start,
                    end,
                    Some(segment.group_name()),
                    config.field.as_deref(),
                    None,
                    config.escape.as_deref(),
                )
                .expect("回显段应成功");
            assert!(fresh.restore_segment_tier(&cloned, config.tier));
        }
        for range in revert_ignored_ranges(composed.regex(), text) {
            fresh.reproduce_ignored_range(SegSource::Line, line_index, range.start, range.end);
        }
    }

    // 码轨：按选中码重建段与忽略区间。
    let content = source.selected_qr_content();
    fresh.load_qr_contents(&[content]);
    let qr_rule = source.compose_qr_master_rule();
    let regex = JavaRegex::compile(&qr_rule).expect("主表码规则应可编译");
    let matched = regex.find(content).expect("主表码规则应命中源码内容");
    let qr_config = source.segment_config_snapshot(SegSource::Qr);
    for segment in source.qr_segments() {
        let (start, end) = matched
            .group_named_span(segment.group_name())
            .unwrap_or_else(|| panic!("组 {} 应出现在码规则中", segment.group_name()));
        let config = qr_config
            .get(segment.group_name())
            .expect("码段配置快照应包含组名");
        let cloned = fresh
            .reproduce_segment(
                SegSource::Qr,
                0,
                start,
                end,
                Some(segment.group_name()),
                config.field.as_deref(),
                None,
                config.escape.as_deref(),
            )
            .expect("回显码段应成功");
        assert!(fresh.restore_segment_tier(&cloned, config.tier));
    }
    for range in revert_ignored_ranges(&qr_rule, content) {
        fresh.reproduce_ignored_range(SegSource::Qr, 0, range.start, range.end);
    }
    fresh
}

/// 行段身份键：组名、字段、档位、替换规则、起止偏移。
type LineSegmentKey = (
    String,
    Option<String>,
    ValueTier,
    Option<String>,
    usize,
    usize,
);

/// 返回行段身份键（组名、字段、档位、替换规则、区间），用于往返比较。
fn line_segment_keys(model: &WorkbenchModel, line_index: usize) -> Vec<LineSegmentKey> {
    model
        .segments_of(line_index)
        .expect("行段存在")
        .iter()
        .map(|segment| {
            (
                segment.group_name().to_owned(),
                segment.field().map(str::to_owned),
                segment.tier(),
                segment.escape().map(str::to_owned),
                segment.start(),
                segment.end(),
            )
        })
        .collect()
}

/// 返回排序后的忽略区间。
fn ignored_keys(model: &WorkbenchModel, line_index: usize) -> Vec<(usize, usize)> {
    let mut ranges: Vec<(usize, usize)> = model
        .ignored_ranges_of(line_index)
        .expect("忽略区间存在")
        .iter()
        .map(|range| (range.start, range.end))
        .collect();
    ranges.sort_unstable();
    ranges
}

/// 端到端往返：OCR 块标记 → 双主规则合成 → 全新模型回显重建。
#[test]
fn should_round_trip_marks_and_master_rules_into_fresh_model() {
    let source = source_model();
    assert_eq!(source.line_count(), 4);
    assert_eq!(source.segment_count(), 5, "三行段 + 两个码段");
    assert!(source.has_ocr_rules());
    assert!(source.has_qr_rules());
    assert!(source.has_any_work());
    assert_eq!(ValueTier::infer("20260826"), ValueTier::Numeric);
    assert_eq!(ValueTier::infer("ZXMP6A17GQTA"), ValueTier::Alphanumeric);
    assert_eq!(ValueTier::infer("A-1"), ValueTier::Unrestricted);

    // 行框几何可供命中选择（等宽近似命中盒）。
    let hit = source
        .line_track()
        .hit_test(15.0, 15.0)
        .expect("应命中首行");
    assert_eq!(hit.line_index, 0);
    assert_eq!(hit.char_offset, 0);

    let ocr_rule = source.compose_ocr_master_rule();
    let qr_rule = source.compose_qr_master_rule();
    assert!(!ocr_rule.is_empty());
    assert!(!qr_rule.is_empty());
    assert_eq!(source.qr_master_rule_hit_count(), 1);
    assert!(JavaRegex::compile(&ocr_rule).is_ok(), "{ocr_rule}");
    assert!(JavaRegex::compile(&qr_rule).is_ok(), "{qr_rule}");

    let fresh = reproduce_model(&source);
    assert_eq!(fresh.compose_ocr_master_rule(), ocr_rule);
    assert_eq!(fresh.compose_qr_master_rule(), qr_rule);
    assert_eq!(fresh.qr_master_rule_hit_count(), 1);
    assert_eq!(fresh.segment_count(), source.segment_count());

    // 段配置（组名/字段/档位/替换规则/区间）与忽略区间逐行一致。
    for line_index in 0..source.line_count() {
        assert_eq!(
            line_segment_keys(&fresh, line_index),
            line_segment_keys(&source, line_index),
            "行 {line_index} 段配置"
        );
        assert_eq!(
            ignored_keys(&fresh, line_index),
            ignored_keys(&source, line_index),
            "行 {line_index} 忽略区间"
        );
    }
    assert_eq!(
        fresh.segment_config_snapshot(SegSource::Qr),
        source.segment_config_snapshot(SegSource::Qr)
    );
    let mut fresh_qr_ignored: Vec<(usize, usize)> = fresh
        .qr_ignored_ranges()
        .iter()
        .map(|range| (range.start, range.end))
        .collect();
    fresh_qr_ignored.sort_unstable();
    assert_eq!(fresh_qr_ignored, vec![(10, 11)]);

    // 回显模型的字段来源与源模型一致（提取引用/字段级替换规则）。
    let source_sources = source.field_sources(&ocr_rule, &qr_rule);
    let fresh_sources = fresh.field_sources(&ocr_rule, &qr_rule);
    let flatten = |groups: &[FieldSourceGroup]| {
        groups
            .iter()
            .map(|group| {
                (
                    group.field.clone(),
                    group
                        .sources
                        .iter()
                        .map(|source| source.label.clone())
                        .collect::<Vec<_>>(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(flatten(&fresh_sources), flatten(&source_sources));
}

/// 二维码纯函数往返：嵌套/部分重叠/忽略折叠 + 反解 + 组提取 + 歧义命中。
#[test]
fn should_round_trip_qr_compose_with_nested_overlap_and_folded_ranges() {
    let content = "AA*BB12*34*CD";
    let seg1 = MarkedRange::new(0, 7, "AA*BB12")
        .expect("合法区间")
        .with_group_name("seg1")
        .with_tier(ValueTier::Unrestricted);
    let seg2 = MarkedRange::new(3, 7, "BB12")
        .expect("合法区间")
        .with_group_name("seg2")
        .with_tier(ValueTier::Alphanumeric);
    let seg3 = MarkedRange::new(8, 10, "34")
        .expect("合法区间")
        .with_group_name("seg3")
        .with_tier(ValueTier::Numeric);
    let seg4 = MarkedRange::new(9, 13, "4*CD")
        .expect("合法区间")
        .with_group_name("seg4")
        .with_tier(ValueTier::Unrestricted);
    let folds = vec![FoldedRange::new(7, 8)];
    let marks = vec![seg1, seg2, seg3, seg4];

    let composition = compose_template_ranges(content, &marks, &folds);
    let regex = composition.regex();
    let compiled = JavaRegex::compile(regex).expect("合成码规则应可编译");
    assert!(compiled.is_match(content), "{regex}");
    assert_eq!(composition.fragments().len(), 4, "{regex}");

    // 全码回测：单码命中 1；两份相同码命中 2（歧义闸门信号）。
    assert_eq!(count_qr_hits(regex, &[content]), 1);
    assert_eq!(count_qr_hits(regex, &[content, content]), 2);
    assert_eq!(count_qr_hits("(unclosed", &[content]), -1);
    assert_eq!(count_qr_hits("ZZZ", &[content]), 0);

    // 提取组：命名组顺序 = 左括号出现序，值与段文本一致。
    let groups = extract_groups(regex, content);
    assert_eq!(groups.len(), 4, "{regex}");
    let mut expected_texts = vec!["AA*BB12", "BB12", "34", "4*CD"];
    expected_texts.sort_unstable();
    let mut actual_texts: Vec<&str> = groups.iter().map(String::as_str).collect();
    actual_texts.sort_unstable();
    assert_eq!(actual_texts, expected_texts);

    // 反解忽略通配区间：折叠段恢复为原区间；无通配/不命中返回空。
    assert_eq!(revert_ignored_ranges(regex, content), folds);
    assert!(revert_ignored_ranges("(?<x>.+)", content).is_empty());
    assert!(revert_ignored_ranges("(?:.*?)ZZZ", content).is_empty());

    // 由捕获组区间重建标记（保留组名/档位），重新合成逐字一致。
    let matched = compiled.find(content).expect("应命中");
    let mut reproduced = Vec::new();
    for (name, tier) in [
        ("seg1", ValueTier::Unrestricted),
        ("seg2", ValueTier::Alphanumeric),
        ("seg3", ValueTier::Numeric),
        ("seg4", ValueTier::Unrestricted),
    ] {
        let (start, end) = matched
            .group_named_span(name)
            .unwrap_or_else(|| panic!("组 {name} 应存在"));
        let text = &content[start..end];
        reproduced.push(
            MarkedRange::new(start, end, text)
                .expect("捕获区间合法")
                .with_group_name(name)
                .with_tier(tier),
        );
    }
    let recomposed =
        compose_template_ranges(content, &reproduced, &revert_ignored_ranges(regex, content));
    assert_eq!(recomposed.regex(), regex);
}

/// 确认收集端到端：统计/冲突/主规则回填/清除意图/字段覆盖/引用警示。
#[test]
fn should_build_confirm_plan_and_apply_field_level_overlay_end_to_end() {
    let mut model = WorkbenchModel::new();
    model.load_lines(&["PN: ZXMP6A17GQTA", "LOT:20260826"], "");
    assert!(model.add_segment_range(0, 4, 16));
    let pn = model.segments_of(0).expect("行 0 存在")[0].clone();
    assert!(model.set_segment_field(&pn, Some("pn")));
    assert!(model.set_segment_escape(&pn, Some("PN-CLEAN")));
    assert!(model.add_segment_range(1, 4, 12));
    let lot = model.segments_of(1).expect("行 1 存在")[0].clone();
    assert!(model.set_segment_field(&lot, Some("lot")));
    assert!(model.set_segment_escape(&lot, Some("LOT-CLEAN\nCOMMON")));
    model.load_qr_contents(&["*A123*B456"]);
    assert!(model.add_qr_segment(1, 5));
    let sn = model.qr_segments()[0].clone();
    assert!(model.set_segment_field(&sn, Some("sn")));
    assert!(model.add_qr_segment(6, 10));
    let pn_qr = model.qr_segments()[1].clone();
    assert!(model.set_segment_field(&pn_qr, Some("pn")));
    assert!(model.set_segment_escape(&pn_qr, Some("PN-CLEAN")));
    let sn_qr_ref = sn.extraction_ref().to_owned();
    let pn_qr_ref = pn_qr.extraction_ref().to_owned();

    let ocr_rule = model.compose_ocr_master_rule();
    let qr_rule = model.compose_qr_master_rule();
    assert!(!ocr_rule.is_empty());
    assert!(!qr_rule.is_empty());
    let mut collector = ConfirmCollector::new();
    collector.add_model_sources(&model, &ocr_rule, &qr_rule);
    collector.set_ocr_master_rule(Some(&ocr_rule));
    collector.set_qr_master_rule(Some(&qr_rule), model.qr_master_rule_hit_count());

    let existing = vec![
        RuleBase {
            target_field: Some("pn".to_owned()),
            ocr_expression: Some("OLD-PN".to_owned()),
            qrcode_expression: None,
            escape_expression: Some("OLD-ESC".to_owned()),
            remark: Some("pn-备注保留".to_owned()),
        },
        RuleBase {
            target_field: Some("lot".to_owned()),
            ocr_expression: Some(lot.extraction_ref().to_owned()),
            qrcode_expression: None,
            escape_expression: Some("LOT-CLEAN\nCOMMON".to_owned()),
            remark: Some("lot-备注保留".to_owned()),
        },
        RuleBase {
            target_field: Some("legacy".to_owned()),
            ocr_expression: Some("KEEP".to_owned()),
            qrcode_expression: None,
            escape_expression: None,
            remark: Some("未生成字段保留".to_owned()),
        },
    ];
    let plan = collector.build(&existing, "OLD-MASTER", &qr_rule);
    assert_eq!(plan.new_rules.len(), 3);
    assert_eq!(plan.conflicts.len(), 2, "存量同字段 pn/lot 均列出将覆盖");
    assert_eq!(
        plan.ocr_master_rule_plan,
        Some(MasterRulePlan {
            old_value: Some("OLD-MASTER".to_owned()),
            new_value: Some(ocr_rule.clone()),
        })
    );
    assert!(plan.qr_master_rule_plan.is_none(), "码主规则无差异不回填");
    assert!(plan.anomalies.is_empty());
    assert!(!plan.qr_ambiguous);

    // 统计：pn 实际覆盖、lot 未变化、sn 新增；冲突列表含未变化项。
    let stats = plan.statistics(&existing);
    assert_eq!(stats.planned_rules, 3);
    assert_eq!(stats.new_fields, 1);
    assert_eq!(stats.overwritten_fields, 1);
    assert_eq!(stats.unchanged_fields, 1);
    assert_eq!(stats.conflicts, 2);
    assert_eq!(stats.changed, 2);
    assert!(!stats.qr_ambiguous);

    // 字段级覆盖：覆盖 pn、新增 sn；lot 与 legacy 保留备注与既有值。
    let summary = plan.apply_to(&existing);
    assert_eq!(summary.changed_count(), 2);
    assert_eq!(
        summary.changed_fields,
        vec!["pn".to_owned(), "sn".to_owned()]
    );
    assert_eq!(summary.rules.len(), 4);
    let applied_pn = summary
        .rules
        .iter()
        .find(|rule| rule.target_field.as_deref() == Some("pn"))
        .expect("pn 规则存在");
    assert_eq!(applied_pn.ocr_expression.as_deref(), Some("$seg1"));
    assert_eq!(
        applied_pn.qrcode_expression.as_deref(),
        Some(pn_qr_ref.as_str())
    );
    assert_eq!(applied_pn.escape_expression.as_deref(), Some("PN-CLEAN"));
    assert_eq!(applied_pn.remark.as_deref(), Some("pn-备注保留"));
    assert!(!applied_pn.is_new);
    let applied_lot = summary
        .rules
        .iter()
        .find(|rule| rule.target_field.as_deref() == Some("lot"))
        .expect("lot 规则存在");
    assert!(!applied_lot.changed, "同值字段不应计入变化");
    assert_eq!(
        applied_lot.escape_expression.as_deref(),
        Some("LOT-CLEAN\nCOMMON")
    );
    let applied_legacy = summary
        .rules
        .iter()
        .find(|rule| rule.target_field.as_deref() == Some("legacy"))
        .expect("未生成字段应保留");
    assert_eq!(applied_legacy.ocr_expression.as_deref(), Some("KEEP"));
    assert_eq!(applied_legacy.remark.as_deref(), Some("未生成字段保留"));
    let applied_sn = summary
        .rules
        .iter()
        .find(|rule| rule.target_field.as_deref() == Some("sn"))
        .expect("新字段应新增");
    assert!(applied_sn.is_new && applied_sn.changed);
    assert_eq!(
        applied_sn.qrcode_expression.as_deref(),
        Some(sn_qr_ref.as_str())
    );
    assert_eq!(applied_sn.remark, None);

    // 确认弹窗空白单元格折叠为 None：保留存量而不误清，非空白 trim 后覆盖。
    let planned_pn = plan
        .new_rules
        .iter()
        .find(|rule| rule.target_field == "pn")
        .expect("计划含 pn")
        .clone();
    let edited = planned_pn.merge_editable(Some("   "), Some(" NEW-ESC "), None);
    assert_eq!(edited.ocr_expression, None);
    assert_eq!(edited.qrcode_expression, None);
    assert_eq!(edited.escape.as_deref(), Some("NEW-ESC"));
    assert_eq!(edited.source_label, planned_pn.source_label);
    let edited_plan = ConfirmPlan {
        new_rules: vec![edited, plan.new_rules[1].clone(), plan.new_rules[2].clone()],
        ..plan.clone()
    };
    let edited_summary = edited_plan.apply_to(&existing);
    let edited_pn = edited_summary
        .rules
        .iter()
        .find(|rule| rule.target_field.as_deref() == Some("pn"))
        .expect("pn 规则存在");
    assert_eq!(
        edited_pn.ocr_expression.as_deref(),
        Some("OLD-PN"),
        "空白单元格保留存量提取规则"
    );
    assert_eq!(edited_pn.qrcode_expression, None);
    assert_eq!(edited_pn.escape_expression.as_deref(), Some("NEW-ESC"));
    assert!(edited_pn.changed);
    assert_eq!(
        edited_plan.statistics(&existing).changed,
        edited_summary.changed_count()
    );

    // 主规则清除意图：清空输入 → 旧值 -> None；与存量相同 → 不回填。
    let clear =
        master_rule_plan_from_edit(Some(&ocr_rule), "OLD-MASTER", "").expect("清空应产生清除意图");
    assert_eq!(clear.old_value.as_deref(), Some("OLD-MASTER"));
    assert_eq!(clear.new_value, None);
    // 源 `initialMasterRule`：清除计划的新值为 null 时初始值回落存量（用户须清空输入才产生清除）。
    assert_eq!(
        initial_master_rule(Some(&clear), "OLD-MASTER"),
        "OLD-MASTER"
    );
    assert!(
        master_rule_plan_from_edit(None, "EXISTING", "EXISTING").is_none(),
        "与存量一致不应回填"
    );
    // 输入等于打开弹窗时的工作台值：原样透传（即使与存量相同也由应用侧同值覆盖）。
    let passthrough = master_rule_plan_from_edit(Some(&ocr_rule), &ocr_rule, &ocr_rule)
        .expect("工作台值一致应透传计划");
    assert_eq!(passthrough.old_value.as_deref(), Some(ocr_rule.as_str()));
    assert_eq!(passthrough.new_value.as_deref(), Some(ocr_rule.as_str()));
    assert_eq!(initial_master_rule(None, "EXISTING"), "EXISTING");

    // 引用失配警示：主规则缺少段组 / 行规则缺少段组。
    let missing_ocr = model.ocr_ref_mismatch(r"(?<seg1>.+)");
    assert_eq!(missing_ocr.len(), 1, "仅 seg2 可在主规则寻址");
    assert_eq!(missing_ocr[0].group_name(), "seg2");
    let missing_qr = model.qr_ref_mismatch(r"\*(?<seg1>[^\*]*)\*");
    assert_eq!(missing_qr.len(), 1, "仅 seg1 可在码规则寻址");
    assert_eq!(missing_qr[0].group_name(), "seg2");
    assert!(model.line_ref_mismatch(0, r"(?<seg1>.+)").is_empty());
    assert_eq!(model.line_ref_mismatch(1, r"(?<seg1>.+)").len(), 1);

    // 主规则非法与码歧义警示透传。
    let mut invalid = ConfirmCollector::new();
    invalid.set_ocr_master_rule(Some("(unclosed"));
    invalid.set_qr_master_rule(Some(&qr_rule), 2);
    let invalid_plan = invalid.build(&[], "", "");
    assert!(
        invalid_plan
            .anomalies
            .iter()
            .any(|anomaly| anomaly.starts_with("识别匹配规则正则非法:")),
        "{:?}",
        invalid_plan.anomalies
    );
    assert!(invalid_plan.qr_ambiguous);
}
