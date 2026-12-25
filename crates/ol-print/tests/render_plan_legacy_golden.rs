//! LegacyPdf 分页布局 plan JSON 快照。
//!
//! 以源 `CreatePdfUtil` 的分页公式为准（多联 row/col 与行/列间距配对、组件坐标只 `/s`
//! 不乘毫米系数、表格溢出复用下一槽位、footer 分页、首页表头隐藏、旋转、空模板），
//! 将 [`LegacyLayout`] 序列化为与坐标 4 位小数的 JSON 快照逐值比较；同时断言同一输入
//! 两次布局完全一致。快照为 Rust 自建回归基线（非 Java Golden 组）：页数/页尺寸/旋转
//! 与源 `CreatePdfUtilTest` 的 PDF 结构快照（A4 595.28×841.89、5 行表格 3 页、
//! 旋转 90/180/270）口径一致，坐标由源 `CreatePdfUtil` 公式逐项推导并与
//! `render::legacy` 单测交叉校验；不写入 `fixtures/render` 与 `MANIFEST.sha256`
//! （既有 137 个 Java Golden 不变）。源 `CreatePdfUtil` 无反射可读的分页计划，
//! 若需 Java 逐坐标对拍须改造生成器（见任务报告）。

use ol_core::print::context::PdfPrintContext;
use ol_core::print::data::PrintData;
use ol_core::print::model::{PrintAttribute, PrintModel, PrintPanel};
use ol_core::print::plan::BorderType;
use ol_print::fonts::{FontConfig, FontRegistry};
use ol_print::render::{
    CoordinateMode, LegacyComponentLayout, LegacyComponentRole, LegacyEvent, LegacyLayout,
    LegacyTableRectKind, LegacyTableRectLayout, RenderInput, build_legacy_layout,
    build_plan_legacy,
};
use serde_json::{Value, json};

/// 四舍五入到 4 位小数（快照比较口径）。
///
/// 形参 `value`：原始单精度值。
fn round4(value: f32) -> f64 {
    (f64::from(value) * 10_000.0).round() / 10_000.0
}

/// 把组件事件转为快照值。
///
/// 形参 `component`：组件布局事件。
fn component_json(component: &LegacyComponentLayout) -> Value {
    let role = match component.role {
        LegacyComponentRole::Sys => "sys",
        LegacyComponentRole::Normal => "normal",
        LegacyComponentRole::TableHeader => "tableHeader",
        LegacyComponentRole::TableCell => "tableCell",
    };
    json!({
        "kind": "component",
        "modelIndex": component.model_index,
        "x": round4(component.x),
        "y": round4(component.y),
        "w": round4(component.w),
        "h": round4(component.h),
        "role": role,
        "tableRow": component.table_row,
        "dataIndex": component.data_index,
        "totalPage": component.total_page,
        "currentPage": component.current_page,
        "tableSort": component.table_sort,
    })
}

/// 把表格矩形事件转为快照值。
///
/// 形参 `rect`：表格矩形布局事件。
fn table_rect_json(rect: &LegacyTableRectLayout) -> Value {
    match rect.kind {
        LegacyTableRectKind::Header => json!({
            "kind": "tableRect",
            "tableModelIndex": rect.table_model_index,
            "x": round4(rect.x),
            "y": round4(rect.y),
            "w": round4(rect.w),
            "h": round4(rect.h),
            "rect": "header",
        }),
        LegacyTableRectKind::Row {
            row_index,
            border_type,
        } => {
            let border = match border_type {
                BorderType::FourLine => "fourLine",
                BorderType::ThreeLine => "threeLine",
                BorderType::NoBottom => "noBottom",
                BorderType::OnlyLeftRight => "onlyLeftRight",
            };
            json!({
                "kind": "tableRect",
                "tableModelIndex": rect.table_model_index,
                "x": round4(rect.x),
                "y": round4(rect.y),
                "w": round4(rect.w),
                "h": round4(rect.h),
                "rect": "row",
                "rowIndex": row_index,
                "border": border,
            })
        }
    }
}

/// 把单个事件转为快照值。
///
/// 形参 `event`：布局事件。
fn event_json(event: &LegacyEvent) -> Value {
    match event {
        LegacyEvent::Component(component) => component_json(component),
        LegacyEvent::TableRect(rect) => table_rect_json(rect),
    }
}

/// 把布局结果转为 4 位小数的 JSON 快照值。
///
/// 形参 `layout`：LegacyPdf 布局。
fn layout_json(layout: &LegacyLayout) -> Value {
    json!({
        "pageWidthPt": round4(layout.page_width_pt),
        "pageHeightPt": round4(layout.page_height_pt),
        "rotation": layout.rotation,
        "pages": layout
            .pages
            .iter()
            .map(|page| {
                json!({
                    "fixedOverlays": page
                        .fixed_overlays
                        .iter()
                        .map(component_json)
                        .collect::<Vec<_>>(),
                    "slots": page
                        .slots
                        .iter()
                        .map(|slot| {
                            json!({
                                "dataIndex": slot.data_index,
                                "currentPage": slot.current_page,
                                "totalPage": slot.total_page,
                                "printLeftPt": round4(slot.print_left_pt),
                                "printTopPt": round4(slot.print_top_pt),
                                "events": slot.events.iter().map(event_json).collect::<Vec<_>>(),
                            })
                        })
                        .collect::<Vec<_>>(),
                })
            })
            .collect::<Vec<_>>(),
    })
}

/// 断言布局 JSON 与期望快照一致，并在不一致时输出缩进后的实际值与期望值。
///
/// 形参 `actual`：实际布局 JSON；
/// 形参 `expected`：期望 JSON 文本。
fn assert_snapshot(actual: &Value, expected: &str) {
    let expected: Value = serde_json::from_str(expected).expect("期望快照应为合法 JSON");
    if *actual != expected {
        panic!(
            "LegacyPdf plan JSON 不一致\nactual:\n{}\nexpected:\n{}",
            serde_json::to_string_pretty(actual).unwrap_or_default(),
            serde_json::to_string_pretty(&expected).unwrap_or_default()
        );
    }
}

/// 构造与源测试等价的最小面板：标签 100×150mm、A4 纸、边距 10mm、单行单列、缩放 1。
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

/// 构造 footer 组件（box 分类，10×10mm）。
///
/// 形参 `left`/`top`：组件位置（mm）。
fn footer_model(left: i32, top: i32) -> PrintModel {
    PrintModel {
        classify: Some("box".to_owned()),
        left,
        top,
        width: 10,
        height: 10,
        border: true,
        border_width: 1,
        border_color: Some("#000000".to_owned()),
        border_line_solid: true,
        ..PrintModel::default()
    }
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

/// 计算布局快照。
///
/// 形参 `panel`：模板面板；
/// 形参 `datas`：打印数据列表。
fn layout_json_for(panel: &PrintPanel, datas: &[PrintData]) -> Value {
    let ctx = PdfPrintContext::create_default();
    let input = RenderInput {
        panel,
        datas,
        ctx: &ctx,
        page_width_mm: 0.0,
        page_height_mm: 0.0,
    };
    let layout = build_legacy_layout(&input);
    let repeated = build_legacy_layout(&input);
    assert_eq!(layout, repeated, "同一输入两次布局结果应一致");
    layout_json(&layout)
}

/// 多联 2×2、非零边距与间距：row 控 X 配行间距、col 控 Y 配列间距；组件坐标只除以缩放比例。
#[test]
fn should_snapshot_multi_up_layout_with_margins() {
    let mut panel = minimal_panel();
    panel.paper_width = 40.0;
    panel.paper_height = 30.0;
    panel.model_list = Some(vec![PrintModel {
        classify: Some("box".to_owned()),
        left: 1,
        top: 2,
        width: 3,
        height: 4,
        ..PrintModel::default()
    }]);
    panel.print_attribute = Some(PrintAttribute {
        print_paper_width: Some(84.0),
        print_paper_height: Some(62.0),
        print_left_margin: Some(5),
        print_top_margin: Some(7),
        print_paper_col_num: Some(2),
        print_paper_row_num: Some(2),
        print_paper_col_margin: Some(4),
        print_paper_row_margin: Some(3),
        print_orientation: Some("0".to_owned()),
        ..PrintAttribute::default()
    });
    let datas = vec![PrintData::new(); 4];
    let actual = layout_json_for(&panel, &datas);
    assert_snapshot(
        &actual,
        r#"{
            "pageWidthPt": 238.1102,
            "pageHeightPt": 175.748,
            "rotation": 0,
            "pages": [
                {
                    "fixedOverlays": [],
                    "slots": [
                        {
                            "dataIndex": 0,
                            "currentPage": 1,
                            "totalPage": 1,
                            "printLeftPt": 14.1732,
                            "printTopPt": 19.8425,
                            "events": [
                                {"kind": "component", "modelIndex": 0, "x": 15.1732, "y": 21.8425, "w": 3.0, "h": 4.0, "role": "normal", "tableRow": null, "dataIndex": 0, "totalPage": 1, "currentPage": 1, "tableSort": 1}
                            ]
                        },
                        {
                            "dataIndex": 1,
                            "currentPage": 1,
                            "totalPage": 1,
                            "printLeftPt": 136.063,
                            "printTopPt": 19.8425,
                            "events": [
                                {"kind": "component", "modelIndex": 0, "x": 137.063, "y": 21.8425, "w": 3.0, "h": 4.0, "role": "normal", "tableRow": null, "dataIndex": 1, "totalPage": 1, "currentPage": 1, "tableSort": 1}
                            ]
                        },
                        {
                            "dataIndex": 2,
                            "currentPage": 1,
                            "totalPage": 1,
                            "printLeftPt": 14.1732,
                            "printTopPt": 116.2205,
                            "events": [
                                {"kind": "component", "modelIndex": 0, "x": 15.1732, "y": 118.2205, "w": 3.0, "h": 4.0, "role": "normal", "tableRow": null, "dataIndex": 2, "totalPage": 1, "currentPage": 1, "tableSort": 1}
                            ]
                        },
                        {
                            "dataIndex": 3,
                            "currentPage": 1,
                            "totalPage": 1,
                            "printLeftPt": 136.063,
                            "printTopPt": 116.2205,
                            "events": [
                                {"kind": "component", "modelIndex": 0, "x": 137.063, "y": 118.2205, "w": 3.0, "h": 4.0, "role": "normal", "tableRow": null, "dataIndex": 3, "totalPage": 1, "currentPage": 1, "tableSort": 1}
                            ]
                        }
                    ]
                }
            ]
        }"#,
    );
}

/// 表格行溢出复用同一物理页的下一槽位：第二槽位左偏移 50mm，行矩形随之平移。
#[test]
fn should_snapshot_table_overflow_reusing_next_slot() {
    let mut panel = minimal_panel();
    panel.paper_width = 50.0;
    panel.paper_height = 30.0;
    panel.print_attribute = Some(PrintAttribute {
        print_paper_width: Some(105.0),
        print_paper_height: Some(30.0),
        print_left_margin: Some(0),
        print_top_margin: Some(0),
        print_paper_col_num: Some(1),
        print_paper_row_num: Some(2),
        print_paper_col_margin: Some(0),
        print_paper_row_margin: Some(0),
        print_orientation: Some("0".to_owned()),
        ..PrintAttribute::default()
    });
    panel.model_list = Some(vec![PrintModel {
        classify: Some("table".to_owned()),
        left: 5,
        top: 10,
        width: 40,
        height: 30,
        pre_value: Some("5".to_owned()),
        ..PrintModel::default()
    }]);
    let actual = layout_json_for(&panel, &[table_data(3)]);
    assert_snapshot(
        &actual,
        r#"{
            "pageWidthPt": 297.6378,
            "pageHeightPt": 85.0394,
            "rotation": 0,
            "pages": [
                {
                    "fixedOverlays": [],
                    "slots": [
                        {
                            "dataIndex": 0,
                            "currentPage": 1,
                            "totalPage": 1,
                            "printLeftPt": 0.0,
                            "printTopPt": 0.0,
                            "events": [
                                {"kind": "tableRect", "tableModelIndex": 0, "x": 5.0, "y": 10.0, "w": 40.0, "h": 5.0, "rect": "header"},
                                {"kind": "tableRect", "tableModelIndex": 0, "x": 5.0, "y": 15.0, "w": 40.0, "h": 25.0, "rect": "row", "rowIndex": 0, "border": "fourLine"},
                                {"kind": "tableRect", "tableModelIndex": 0, "x": 5.0, "y": 40.0, "w": 40.0, "h": 25.0, "rect": "row", "rowIndex": 1, "border": "threeLine"}
                            ]
                        },
                        {
                            "dataIndex": 0,
                            "currentPage": 2,
                            "totalPage": 1,
                            "printLeftPt": 141.7323,
                            "printTopPt": 0.0,
                            "events": [
                                {"kind": "tableRect", "tableModelIndex": 0, "x": 146.7323, "y": 0.0, "w": 40.0, "h": 25.0, "rect": "row", "rowIndex": 2, "border": "fourLine"}
                            ]
                        }
                    ]
                }
            ]
        }"#,
    );
}

/// 首页表头隐藏：首页无表头矩形与表头组件，续页重绘表头并把表头组件定位到行上方。
#[test]
fn should_snapshot_first_page_table_header_hidden() {
    let mut panel = minimal_panel();
    panel.first_page_table_head_hidden = 1;
    panel.model_list = Some(vec![
        table_model(),
        PrintModel {
            classify: Some("varText".to_owned()),
            left: 12,
            top: 12,
            width: 20,
            height: 8,
            z_index: 5,
            code_text: Some("$P{col1}".to_owned()),
            ..PrintModel::default()
        },
    ]);
    let actual = layout_json_for(&panel, &[table_data(5)]);
    assert_snapshot(
        &actual,
        r#"{
            "pageWidthPt": 595.2756,
            "pageHeightPt": 841.8898,
            "rotation": 0,
            "pages": [
                {
                    "fixedOverlays": [],
                    "slots": [
                        {
                            "dataIndex": 0,
                            "currentPage": 1,
                            "totalPage": 1,
                            "printLeftPt": 28.3465,
                            "printTopPt": 28.3465,
                            "events": [
                                {"kind": "tableRect", "tableModelIndex": 0, "x": 38.3465, "y": 38.3465, "w": 180.0, "h": 170.0, "rect": "row", "rowIndex": 0, "border": "noBottom"},
                                {"kind": "tableRect", "tableModelIndex": 0, "x": 38.3465, "y": 208.3465, "w": 180.0, "h": 170.0, "rect": "row", "rowIndex": 1, "border": "threeLine"}
                            ]
                        }
                    ]
                },
                {
                    "fixedOverlays": [],
                    "slots": [
                        {
                            "dataIndex": 0,
                            "currentPage": 2,
                            "totalPage": 1,
                            "printLeftPt": 28.3465,
                            "printTopPt": 28.3465,
                            "events": [
                                {"kind": "tableRect", "tableModelIndex": 0, "x": 38.3465, "y": 28.3465, "w": 180.0, "h": 30.0, "rect": "header"},
                                {"kind": "component", "modelIndex": 1, "x": 40.3465, "y": 30.3465, "w": 20.0, "h": 8.0, "role": "tableHeader", "tableRow": 2, "dataIndex": 0, "totalPage": 1, "currentPage": 2, "tableSort": 3},
                                {"kind": "tableRect", "tableModelIndex": 0, "x": 38.3465, "y": 58.3465, "w": 180.0, "h": 170.0, "rect": "row", "rowIndex": 2, "border": "noBottom"},
                                {"kind": "tableRect", "tableModelIndex": 0, "x": 38.3465, "y": 228.3465, "w": 180.0, "h": 170.0, "rect": "row", "rowIndex": 3, "border": "threeLine"}
                            ]
                        }
                    ]
                },
                {
                    "fixedOverlays": [],
                    "slots": [
                        {
                            "dataIndex": 0,
                            "currentPage": 3,
                            "totalPage": 1,
                            "printLeftPt": 28.3465,
                            "printTopPt": 28.3465,
                            "events": [
                                {"kind": "tableRect", "tableModelIndex": 0, "x": 38.3465, "y": 28.3465, "w": 180.0, "h": 30.0, "rect": "header"},
                                {"kind": "component", "modelIndex": 1, "x": 40.3465, "y": 30.3465, "w": 20.0, "h": 8.0, "role": "tableHeader", "tableRow": 4, "dataIndex": 0, "totalPage": 1, "currentPage": 3, "tableSort": 5},
                                {"kind": "tableRect", "tableModelIndex": 0, "x": 38.3465, "y": 58.3465, "w": 180.0, "h": 170.0, "rect": "row", "rowIndex": 4, "border": "noBottom"}
                            ]
                        }
                    ]
                }
            ]
        }"#,
    );
}

/// footer 分页：表格 X 范围内的普通 footer 超出标签面板后另起一页，并按槽位顶部定位。
#[test]
fn should_snapshot_footer_pagination() {
    let mut panel = minimal_panel();
    panel.model_list = Some(vec![table_model(), footer_model(20, 400)]);
    let actual = layout_json_for(&panel, &[table_data(1)]);
    assert_snapshot(
        &actual,
        r#"{
            "pageWidthPt": 595.2756,
            "pageHeightPt": 841.8898,
            "rotation": 0,
            "pages": [
                {
                    "fixedOverlays": [],
                    "slots": [
                        {
                            "dataIndex": 0,
                            "currentPage": 1,
                            "totalPage": 1,
                            "printLeftPt": 28.3465,
                            "printTopPt": 28.3465,
                            "events": [
                                {"kind": "tableRect", "tableModelIndex": 0, "x": 38.3465, "y": 38.3465, "w": 180.0, "h": 30.0, "rect": "header"},
                                {"kind": "tableRect", "tableModelIndex": 0, "x": 38.3465, "y": 68.3465, "w": 180.0, "h": 170.0, "rect": "row", "rowIndex": 0, "border": "fourLine"}
                            ]
                        }
                    ]
                },
                {
                    "fixedOverlays": [],
                    "slots": [
                        {
                            "dataIndex": 0,
                            "currentPage": 2,
                            "totalPage": 1,
                            "printLeftPt": 28.3465,
                            "printTopPt": 28.3465,
                            "events": [
                                {"kind": "component", "modelIndex": 1, "x": 48.3465, "y": 28.3465, "w": 10.0, "h": 10.0, "role": "normal", "tableRow": null, "dataIndex": 0, "totalPage": 1, "currentPage": 2, "tableSort": 2}
                            ]
                        }
                    ]
                }
            ]
        }"#,
    );
}

/// 旋转方向：`"90"` 解析成功写入全部页面；非法文本回退 0。
#[test]
fn should_snapshot_rotation_and_empty_template() {
    let mut panel = minimal_panel();
    if let Some(attribute) = panel.print_attribute.as_mut() {
        attribute.print_orientation = Some("90".to_owned());
    }
    let actual = layout_json_for(&panel, &[]);
    assert_snapshot(
        &actual,
        r#"{
            "pageWidthPt": 595.2756,
            "pageHeightPt": 841.8898,
            "rotation": 90,
            "pages": [
                {
                    "fixedOverlays": [],
                    "slots": [
                        {
                            "dataIndex": 0,
                            "currentPage": 1,
                            "totalPage": 1,
                            "printLeftPt": 28.3465,
                            "printTopPt": 28.3465,
                            "events": []
                        }
                    ]
                }
            ]
        }"#,
    );

    if let Some(attribute) = panel.print_attribute.as_mut() {
        attribute.print_orientation = Some("portrait".to_owned());
    }
    let actual = layout_json_for(&panel, &[]);
    assert_snapshot(
        &actual,
        r#"{
            "pageWidthPt": 595.2756,
            "pageHeightPt": 841.8898,
            "rotation": 0,
            "pages": [
                {
                    "fixedOverlays": [],
                    "slots": [
                        {
                            "dataIndex": 0,
                            "currentPage": 1,
                            "totalPage": 1,
                            "printLeftPt": 28.3465,
                            "printTopPt": 28.3465,
                            "events": []
                        }
                    ]
                }
            ]
        }"#,
    );
}

/// 空模板 + 空数据：1 页、1 个空槽位、A4 尺寸（对照源 PDF 结构快照 595.28×841.89）。
#[test]
fn should_snapshot_empty_template() {
    let panel = minimal_panel();
    let actual = layout_json_for(&panel, &[]);
    assert_snapshot(
        &actual,
        r#"{
            "pageWidthPt": 595.2756,
            "pageHeightPt": 841.8898,
            "rotation": 0,
            "pages": [
                {
                    "fixedOverlays": [],
                    "slots": [
                        {
                            "dataIndex": 0,
                            "currentPage": 1,
                            "totalPage": 1,
                            "printLeftPt": 28.3465,
                            "printTopPt": 28.3465,
                            "events": []
                        }
                    ]
                }
            ]
        }"#,
    );
}

/// 渲染计划页面骨架：页数与旋转角与布局一致，绘制项由后续阶段填充。
#[test]
fn should_build_plan_pages_for_layout() {
    let panel = minimal_panel();
    let ctx = PdfPrintContext::create_default();
    let input = RenderInput {
        panel: &panel,
        datas: &[],
        ctx: &ctx,
        page_width_mm: 0.0,
        page_height_mm: 0.0,
    };
    let fonts = FontRegistry::discover(&FontConfig {
        fonts_dir: std::env::temp_dir().join("ol-print-legacy-golden-no-fonts"),
        fonts_default: String::new(),
        fonts_optional: String::new(),
        use_ttf: true,
        system_font_dirs: Vec::new(),
    });
    let plan = build_plan_legacy(&input, &fonts).expect("Legacy plan 应成功");
    assert_eq!(plan.pages.len(), 1);
    assert_eq!(plan.pages[0].rotation, 0);
    assert!(plan.pages[0].items.is_empty());
    assert_eq!(plan.mode, CoordinateMode::LegacyPdf);
}
