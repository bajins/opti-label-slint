//! 打印指令表格分页计划：对齐源 `AbstractInstructionGenerator` 的组件分组与标签分段规则。
//!
//! 核心逻辑：
//! - [`group_components`] 按「首个 table → `inTable` 详情 → 表头矩形 → 其它」归类模板组件，
//!   保留源列表顺序并以索引指向 `panel.model_list`；
//! - [`build_segments`] 为每条数据生成一个或多个标签分段：无表格单段；有表格按行溢出切分，
//!   首行强制入段、表头绘制与隐藏、`tableNotPrintHeight` 触底边界均逐项对齐源
//!   `buildLabelSegments`；
//! - [`choose_border_type`] 给出分段内每行的边框类型（四线/三线/无底/仅左右）。
//!
//! 设计意图：分页只做纯计算，不渲染、不持有全局状态；几何运算统一经
//! `javacompat::floatdec` 的十进制加减除，保证与 Java `BigDecimalUtil` 同口径。
//! `printAttribute` 为 null 时源实现会抛 NPE，Rust 侧按 0 边距告警容错
//! （差异登记于 `docs/parity/README.md`）。

use serde_json::Value;
use tracing::warn;

use crate::javacompat::floatdec::DEFAULT_DIV_SCALE;
use crate::javacompat::floatdec::add;
use crate::javacompat::floatdec::div;
use crate::javacompat::floatdec::sub;
use crate::javacompat::str::java_is_blank;
use crate::javacompat::str::java_trim;
use crate::print::data::PrintData;
use crate::print::model::PrintModel;
use crate::print::model::PrintPanel;

/// 表格单元格边框类型，对齐源 `AbstractInstructionGenerator.BorderType`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BorderType {
    /// 四线矩形（上、下、左、右）。
    FourLine,
    /// 三线矩形（左、右、下，无上边）。
    ThreeLine,
    /// 无底线矩形（上、左、右）。
    NoBottom,
    /// 仅左右线矩形。
    OnlyLeftRight,
}

/// 标签分段描述：一个标签在某一组指令中的绘制单元。
///
/// 无表格标签整标签对应一个分段；含表格标签按行溢出切分为多个分段。指令路径
/// `printLeftMm/printTopMm` 恒为面板左边距/上边距（行列不共页），故不随分段存储。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabelSegment {
    /// 标签在 `datas` 中的索引。
    pub label_index: usize,
    /// 表格行区间起始（0 基含）。
    pub table_row_start: usize,
    /// 表格行区间结束（0 基不含）。
    pub table_row_end: usize,
    /// 段页码（1 基）。
    pub seg_page: i32,
    /// 是否绘制表格表头。
    pub draw_table_header: bool,
    /// 本段首行表格行序号基值（1 基）。
    pub table_sort_base: i32,
    /// 是否绘制非表格组件（仅首页段为 true）。
    pub draw_non_table_components: bool,
}

/// 模板组件分组结果：索引均指向 `panel.model_list`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentGroups {
    /// 首个 `table` 组件索引，无则为 `None`。
    pub table: Option<usize>,
    /// 表头区域组件索引（非 `inTable`、非 `table` 且落在表头矩形内）。
    pub header: Vec<usize>,
    /// 表格详情组件索引（`inTable == true`，优先于表头区域判定）。
    pub detail: Vec<usize>,
    /// 其它非表格组件索引（保留源列表顺序）。
    pub other: Vec<usize>,
}

/// 读取标签左边距（mm），对齐源 `leftMargin`。
///
/// 源实现直接调用 `panel.getPrintAttribute().getPrintLeftMargin()`，`printAttribute` 为
/// null 时抛 NPE；Rust 侧 `printAttribute` 为 `Some` 且字段 null 视为 0（同源），
/// `printAttribute` 为 `None` 时告警并返回 0（新增容错，不 panic、不抛错）。
///
/// 形参 `panel`：标签模板面板。
pub fn left_margin(panel: &PrintPanel) -> i32 {
    match &panel.print_attribute {
        Some(attribute) => attribute.print_left_margin.unwrap_or(0),
        None => {
            warn!("printAttribute 为空，左边距按 0 处理");
            0
        }
    }
}

/// 读取标签上边距（mm），对齐源 `topMargin`。
///
/// 容错口径同 [`left_margin`]：`printAttribute` 为 `None` 时告警并返回 0。
///
/// 形参 `panel`：标签模板面板。
pub fn top_margin(panel: &PrintPanel) -> i32 {
    match &panel.print_attribute {
        Some(attribute) => attribute.print_top_margin.unwrap_or(0),
        None => {
            warn!("printAttribute 为空，上边距按 0 处理");
            0
        }
    }
}

/// 按源 `findTableModel` / `collectTableDetailComponents` / `collectTableHeaderComponents` /
/// `collectOtherComponents` 的规则分组模板组件。
///
/// 规则：
/// - `table` 取 `model_list` 中首个 `classify == "table"` 的组件；
/// - `detail` 取全部 `in_table == true` 的组件（`inTable` 优先于表头区域）；
/// - `header` 取非 `table`、非 `in_table`，且满足
///   `top >= table.top && top < table.top + parseFloatSafely(table.preValue) &&
///   left >= table.left && left <= table.left + table.width` 的组件（`left` 上界闭区间）；
/// - `other` 取其余非 `table` 组件，保持 `model_list` 原顺序。
///
/// 形参 `panel`：标签模板面板。
pub fn group_components(panel: &PrintPanel) -> ComponentGroups {
    let Some(models) = panel.model_list.as_deref() else {
        return ComponentGroups {
            table: None,
            header: Vec::new(),
            detail: Vec::new(),
            other: Vec::new(),
        };
    };
    let table = models
        .iter()
        .position(|model| model.classify.as_deref() == Some("table"));
    let detail: Vec<usize> = models
        .iter()
        .enumerate()
        .filter(|(_, model)| model.in_table)
        .map(|(index, _)| index)
        .collect();
    let table_geometry = table.and_then(|index| models.get(index)).map(|model| {
        let header_height = parse_float_safely(model.pre_value.as_deref());
        let right = model.left.saturating_add(model.width);
        (model.top, header_height, model.left, right)
    });
    let mut header = Vec::new();
    let mut other = Vec::new();
    for (index, model) in models.iter().enumerate() {
        // table 索引由 classify 查找得出，classify 检查同时覆盖首个 table 与后续 table。
        if model.classify.as_deref() == Some("table") || model.in_table {
            continue;
        }
        let in_header_region = table_geometry.is_some_and(|(top, header_height, left, right)| {
            model.top >= top
                && (model.top as f32) < (top as f32 + header_height)
                && model.left >= left
                && model.left <= right
        });
        if in_header_region {
            header.push(index);
        } else {
            other.push(index);
        }
    }
    ComponentGroups {
        table,
        header,
        detail,
        other,
    }
}

/// 提取数据行的表格行列表（`printTableDatas`）。
///
/// 对齐源 `extractTableRows`：字段缺失、非数组或数据行缺失时返回空列表；数组元素按对象
/// 解析，非对象元素归一为空行（源实现按 `List<Map>` 强转，畸形元素会抛类型转换异常，
/// Rust 侧降级为空行以避免 panic）。
///
/// 形参 `data`：当前标签的原始数据行，可为 `None`。
pub fn table_rows(data: Option<&PrintData>) -> Vec<PrintData> {
    let Some(value) = data.and_then(|row| row.get("printTableDatas")) else {
        return Vec::new();
    };
    let Value::Array(items) = value else {
        return Vec::new();
    };
    items
        .iter()
        .map(|item| item.as_object().cloned().unwrap_or_default())
        .collect()
}

/// 为全部数据构建标签分段计划。
///
/// 对齐源 `generate` + `buildLabelSegments`：
/// - `datas` 为空时按 1 个占位标签（`label_index = 0`、无数据）构建；
/// - 无表格时每条数据一个单段（`seg_page = 1`、`draw_table_header = false`）；
/// - 有表格时按行溢出切分，`tableNotPrintHeight` 为 null 按 0，
///   `availableBottom = topMargin + paperHeight - tableNotPrintHeight / scale`，首行强制入段；
/// - 表格无数据行时仍占一个标签段，`draw_table_header = decide_draw_header(1, ..)`；
/// - 分段列表为空时兜底一段（`seg_page = 1`、`draw_non_table_components = true`）。
///
/// 形参 `panel`：标签模板面板；
/// 形参 `datas`：打印数据行列表，可为空。
pub fn build_segments(panel: &PrintPanel, datas: &[PrintData]) -> Vec<LabelSegment> {
    let groups = group_components(panel);
    let table_model = groups.table.and_then(|index| {
        panel
            .model_list
            .as_deref()
            .and_then(|models| models.get(index))
    });
    let data_count = if datas.is_empty() { 1 } else { datas.len() };
    let mut segments = Vec::new();
    for label_index in 0..data_count {
        let data_object = if datas.is_empty() {
            None
        } else {
            datas.get(label_index)
        };
        segments.extend(build_label_segments(
            panel,
            table_model,
            data_object,
            label_index,
        ));
    }
    if segments.is_empty() {
        segments.push(LabelSegment {
            label_index: 0,
            table_row_start: 0,
            table_row_end: 0,
            seg_page: 1,
            draw_table_header: false,
            table_sort_base: 0,
            draw_non_table_components: true,
        });
    }
    segments
}

/// 为单条数据构建分段列表，逐行移植源 `buildLabelSegments`。
///
/// 形参 `panel`：标签模板面板；
/// 形参 `table_model`：首个表格组件，可为 `None`；
/// 形参 `data_object`：当前标签原始数据，可为 `None`；
/// 形参 `label_index`：当前标签在 `datas` 中的索引。
fn build_label_segments(
    panel: &PrintPanel,
    table_model: Option<&PrintModel>,
    data_object: Option<&PrintData>,
    label_index: usize,
) -> Vec<LabelSegment> {
    let print_top_mm = top_margin(panel) as f32;
    let Some(table) = table_model else {
        return vec![LabelSegment {
            label_index,
            table_row_start: 0,
            table_row_end: 0,
            seg_page: 1,
            draw_table_header: false,
            table_sort_base: 0,
            draw_non_table_components: true,
        }];
    };
    let rows = table_rows(data_object);
    let total_rows = rows.len();
    let scale = panel.effective_scale();
    let header_h_mm = divide_by_scale(parse_float_safely(table.pre_value.as_deref()), scale);
    let detail_h_mm = sub(divide_by_scale(table.height as f32, scale), header_h_mm);
    let table_top_mm = add(print_top_mm, divide_by_scale(table.top as f32, scale));
    let panel_bottom_mm = add(print_top_mm, panel.paper_height);
    let table_not_print_h_mm = panel
        .table_not_print_height
        .map_or(0.0, |value| divide_by_scale(value as f32, scale));
    let available_bottom_mm = sub(panel_bottom_mm, table_not_print_h_mm);
    let mut segments = Vec::new();
    let mut r = 0usize;
    let mut table_sort = 1i32;
    let mut seg_page = 1i32;
    while r < total_rows {
        let draw_header = decide_draw_header(
            seg_page,
            panel.table_head_fix,
            panel.first_page_table_head_hidden,
        );
        let base_top_mm = if seg_page == 1 {
            table_top_mm
        } else {
            print_top_mm
        };
        let content_top_mm = if draw_header {
            add(base_top_mm, header_h_mm)
        } else {
            base_top_mm
        };
        let seg_start = r;
        // 首行强制放入，避免可用高度过小或 detail 高度为负时死循环。
        let mut row_top_mm = add(content_top_mm, detail_h_mm);
        r += 1;
        table_sort += 1;
        while r < total_rows {
            let next_row_bottom = add(row_top_mm, detail_h_mm);
            if next_row_bottom > available_bottom_mm {
                break;
            }
            row_top_mm = next_row_bottom;
            r += 1;
            table_sort += 1;
        }
        let seg_end = r;
        let seg_table_sort_base = table_sort - (seg_end - seg_start) as i32;
        segments.push(LabelSegment {
            label_index,
            table_row_start: seg_start,
            table_row_end: seg_end,
            seg_page,
            draw_table_header: draw_header,
            table_sort_base: seg_table_sort_base,
            draw_non_table_components: seg_page == 1,
        });
        seg_page += 1;
    }
    if total_rows == 0 {
        let draw_header =
            decide_draw_header(1, panel.table_head_fix, panel.first_page_table_head_hidden);
        segments.push(LabelSegment {
            label_index,
            table_row_start: 0,
            table_row_end: 0,
            seg_page: 1,
            draw_table_header: draw_header,
            table_sort_base: 0,
            draw_non_table_components: true,
        });
    }
    segments
}

/// 决定表格分段是否绘制表头。
///
/// 对齐源 `decideDrawHeader`：首页（`seg_page == 1`）仅当 `first_page_hidden != 1` 时绘制；
/// 后续页当 `table_head_fix == 1 || first_page_hidden == 1` 时绘制。
///
/// 形参 `seg_page`：段页码（1 基）；
/// 形参 `table_head_fix`：表头固定标识（1 为固定）；
/// 形参 `first_page_hidden`：首页表头隐藏标识（1 为隐藏）。
pub fn decide_draw_header(seg_page: i32, table_head_fix: i32, first_page_hidden: i32) -> bool {
    if seg_page == 1 {
        first_page_hidden != 1
    } else {
        table_head_fix == 1 || first_page_hidden == 1
    }
}

/// 选择表格数据行边框类型。
///
/// 对齐源 `chooseBorderType`：
/// - `table_head_fix == 1`：仅首页首行四线，其余三线；
/// - `first_page_hidden == 1`：段首行无底线，段末行三线，中间仅左右线；
/// - 默认：段首行四线，其余三线。
///
/// 形参 `panel`：标签模板面板；
/// 形参 `seg`：当前分段描述（提供 `seg_page`）；
/// 形参 `local_idx`：行在本段内的局部序号（0 基）；
/// 形参 `seg_len`：本段行数。
pub fn choose_border_type(
    panel: &PrintPanel,
    seg: &LabelSegment,
    local_idx: usize,
    seg_len: usize,
) -> BorderType {
    let is_seg_first = local_idx == 0;
    let is_seg_last = local_idx + 1 == seg_len;
    if panel.table_head_fix == 1 {
        if is_seg_first && seg.seg_page == 1 {
            BorderType::FourLine
        } else {
            BorderType::ThreeLine
        }
    } else if panel.first_page_table_head_hidden == 1 {
        if is_seg_first {
            BorderType::NoBottom
        } else if is_seg_last {
            BorderType::ThreeLine
        } else {
            BorderType::OnlyLeftRight
        }
    } else if is_seg_first {
        BorderType::FourLine
    } else {
        BorderType::ThreeLine
    }
}

/// 安全解析浮点字符串，对齐源 `parseFloatSafely`。
///
/// `None`、Java 空白（含全角空格）或非法文本返回 `0.0`，不 panic；否则按 Java
/// `Float.parseFloat` 口径去掉首尾 `<= U+0020` 的空白、接受 `f/F/d/D` 后缀后解析。
/// 十六进制浮点与 Unicode 数字不在支持范围（模板 `preValue` 为普通十进制表头高度）。
///
/// 形参 `value`：原始字符串值，可为 `None`。
pub fn parse_float_safely(value: Option<&str>) -> f32 {
    let Some(text) = value else {
        return 0.0;
    };
    if java_is_blank(text) {
        return 0.0;
    }
    let trimmed = java_trim(text);
    let without_suffix = trimmed
        .strip_suffix(['f', 'F', 'd', 'D'])
        .filter(|rest| !rest.is_empty())
        .unwrap_or(trimmed);
    without_suffix.parse::<f32>().unwrap_or(0.0)
}

/// 按有效缩放比例做 `BigDecimalUtil.div` 除法。
///
/// `effective_scale()` 保证除数非 0；万一出现除零（内部缺陷），告警并按 IEEE 语义回退，
/// 不 panic。供分页计划与指令编排共用。
///
/// 形参 `value`：被除数；
/// 形参 `scale`：有效缩放比例。
pub(crate) fn divide_by_scale(value: f32, scale: i32) -> f32 {
    match div(value, scale as f32, DEFAULT_DIV_SCALE) {
        Ok(result) => result,
        Err(error) => {
            warn!("缩放除法失败（除数 {scale}）：{error}");
            if scale == 0 {
                0.0
            } else {
                value / scale as f32
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::slice::from_ref;

    use serde_json::Value;

    use super::{
        BorderType, ComponentGroups, LabelSegment, build_segments, choose_border_type,
        decide_draw_header, group_components, left_margin, parse_float_safely, table_rows,
        top_margin,
    };
    use crate::print::data::PrintData;
    use crate::print::model::{PrintAttribute, PrintModel, PrintPanel};

    /// 构造带模型列表的面板。
    ///
    /// 形参 `models`：组件列表。
    fn panel_with_models(models: Vec<PrintModel>) -> PrintPanel {
        PrintPanel {
            model_list: Some(models),
            ..PrintPanel::default()
        }
    }

    /// 构造表格组件。
    ///
    /// 形参 `left`：左边距（mm）；
    /// 形参 `top`：上边距（mm）；
    /// 形参 `width`：宽度（mm）；
    /// 形参 `height`：高度（mm）；
    /// 形参 `header`：表头高度文本（`preValue`）。
    fn table_model(left: i32, top: i32, width: i32, height: i32, header: &str) -> PrintModel {
        PrintModel {
            classify: Some("table".to_owned()),
            left,
            top,
            width,
            height,
            pre_value: Some(header.to_owned()),
            ..PrintModel::default()
        }
    }

    /// 构造指定类型的组件。
    ///
    /// 形参 `classify`：组件类型；
    /// 形参 `left`：左边距（mm）；
    /// 形参 `top`：上边距（mm）。
    fn model(classify: &str, left: i32, top: i32) -> PrintModel {
        PrintModel {
            classify: Some(classify.to_owned()),
            left,
            top,
            ..PrintModel::default()
        }
    }

    /// 构造带指定行数的表格数据行。
    ///
    /// 形参 `count`：`printTableDatas` 行数。
    fn data_with_rows(count: usize) -> PrintData {
        let mut data = PrintData::new();
        let rows = (0..count)
            .map(|_| Value::Object(PrintData::new()))
            .collect();
        data.insert("printTableDatas".to_owned(), Value::Array(rows));
        data
    }

    /// 构造指定段页码的占位分段。
    ///
    /// 形参 `seg_page`：段页码（1 基）。
    fn segment(seg_page: i32) -> LabelSegment {
        LabelSegment {
            label_index: 0,
            table_row_start: 0,
            table_row_end: 3,
            seg_page,
            draw_table_header: true,
            table_sort_base: 1,
            draw_non_table_components: seg_page == 1,
        }
    }

    #[test]
    fn should_group_components_and_table_header_regions() {
        let mut in_table_in_header = model("varText", 10, 20);
        in_table_in_header.in_table = true;
        let mut detail = model("varText", 0, 0);
        detail.in_table = true;
        let models = vec![
            model("text", 5, 2),              // 0：表格前其它组件
            table_model(10, 20, 80, 40, "8"), // 1：首个 table
            table_model(0, 0, 10, 10, "1"),   // 2：第二个 table 不入任何分组
            detail,                           // 3：inTable 详情
            in_table_in_header,               // 4：inTable 优先于表头区域
            model("text", 10, 20),            // 5：top==table.top、left==table.left
            model("text", 90, 27),            // 6：left==table.right（闭区间）
            model("text", 10, 28),            // 7：top==table.top+headerH 不算表头
            model("text", 91, 20),            // 8：left 超出右边界
            model("text", 5, 50),             // 9：表格后其它组件
        ];
        let groups = group_components(&panel_with_models(models));
        assert_eq!(
            groups,
            ComponentGroups {
                table: Some(1),
                header: vec![5, 6],
                detail: vec![3, 4],
                other: vec![0, 7, 8, 9],
            }
        );

        // 无 table：详情按 inTable 收集，其它组件保留顺序。
        let groups = group_components(&panel_with_models(vec![model("text", 0, 0), {
            let mut detail = model("varText", 0, 0);
            detail.in_table = true;
            detail
        }]));
        assert_eq!(groups.table, None);
        assert_eq!(groups.detail, vec![1]);
        assert_eq!(groups.other, vec![0]);
        assert!(groups.header.is_empty());

        // 表头高度为 0：表头区域为空，详情按 inTable 收集，其它组件保留顺序。
        let groups = group_components(&panel_with_models(vec![
            model("text", 0, 0),
            {
                let mut detail = model("varText", 0, 0);
                detail.in_table = true;
                detail
            },
            model("table", 0, 0),
        ]));
        assert_eq!(groups.table, Some(2));
        assert_eq!(groups.detail, vec![1]);
        assert_eq!(groups.other, vec![0]);
        assert!(groups.header.is_empty());

        // 无 table 且无 modelList。
        let groups = group_components(&PrintPanel::default());
        assert_eq!(groups.table, None);
        assert!(groups.header.is_empty());
        assert!(groups.detail.is_empty());
        assert!(groups.other.is_empty());
    }

    #[test]
    fn should_paginate_table_rows_with_source_rules() {
        // 无表格：每条数据一个单段；空数据一个占位段。
        let panel = panel_with_models(vec![model("text", 0, 0)]);
        let segments = build_segments(&panel, &[PrintData::new(), PrintData::new()]);
        assert_eq!(segments.len(), 2);
        for (index, seg) in segments.iter().enumerate() {
            assert_eq!(seg.label_index, index);
            assert_eq!(seg.table_row_start, 0);
            assert_eq!(seg.table_row_end, 0);
            assert_eq!(seg.seg_page, 1);
            assert!(!seg.draw_table_header);
            assert_eq!(seg.table_sort_base, 0);
            assert!(seg.draw_non_table_components);
        }
        let placeholder = build_segments(&panel, &[]);
        assert_eq!(placeholder.len(), 1);
        assert_eq!(placeholder[0].label_index, 0);

        // 有表格：paperHeight=100，table top=10、height=30、header=8 → detail=22。
        // 第 1 段从 contentTop=18 起可放 3 行（40/62/84<=100，下一行 106>100），
        // 第 2 段从标签顶部起可放 4 行，第 3 段放剩余 3 行；tableSortBase 连续 1 基。
        let panel = PrintPanel {
            paper_height: 100.0,
            model_list: Some(vec![table_model(10, 10, 80, 30, "8")]),
            ..PrintPanel::default()
        };
        let segments = build_segments(&panel, &[data_with_rows(10)]);
        assert_eq!(segments.len(), 3);
        assert_eq!(
            segments[0],
            LabelSegment {
                label_index: 0,
                table_row_start: 0,
                table_row_end: 3,
                seg_page: 1,
                draw_table_header: true,
                table_sort_base: 1,
                draw_non_table_components: true,
            }
        );
        assert_eq!(
            segments[1],
            LabelSegment {
                label_index: 0,
                table_row_start: 3,
                table_row_end: 7,
                seg_page: 2,
                draw_table_header: false,
                table_sort_base: 4,
                draw_non_table_components: false,
            }
        );
        assert_eq!(
            segments[2],
            LabelSegment {
                label_index: 0,
                table_row_start: 7,
                table_row_end: 10,
                seg_page: 3,
                draw_table_header: false,
                table_sort_base: 8,
                draw_non_table_components: false,
            }
        );

        // tableNotPrintHeight 从可用底部扣除：20mm → availableBottom=80。
        let panel_not_print = PrintPanel {
            table_not_print_height: Some(20),
            ..panel.clone()
        };
        let segments = build_segments(&panel_not_print, &[data_with_rows(10)]);
        let bases: Vec<i32> = segments.iter().map(|seg| seg.table_sort_base).collect();
        assert_eq!(bases, vec![1, 3, 6, 9]);
        assert_eq!(
            (segments[0].table_row_start, segments[0].table_row_end),
            (0, 2)
        );
        assert_eq!(
            (segments[1].table_row_start, segments[1].table_row_end),
            (2, 5)
        );

        // 首行强制入段：可用高度小于首行底部时仍放入首行，不产生死循环。
        let panel_tiny = PrintPanel {
            paper_height: 1.0,
            ..panel.clone()
        };
        let segments = build_segments(&panel_tiny, &[data_with_rows(2)]);
        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0].table_row_start, 0);
        assert_eq!(segments[0].table_row_end, 1);
        assert_eq!(segments[1].table_row_start, 1);
        assert_eq!(segments[1].table_row_end, 2);

        // 表头固定：后续段继续绘制表头。
        let panel_head_fix = PrintPanel {
            table_head_fix: 1,
            ..panel.clone()
        };
        let segments = build_segments(&panel_head_fix, &[data_with_rows(10)]);
        assert!(segments.iter().all(|seg| seg.draw_table_header));

        // 首页表头隐藏：首页不画表头，后续段绘制表头。
        let panel_hidden = PrintPanel {
            first_page_table_head_hidden: 1,
            ..panel.clone()
        };
        let segments = build_segments(&panel_hidden, &[data_with_rows(10)]);
        assert!(!segments[0].draw_table_header);
        assert!(segments[1].draw_table_header);

        // 表格无行：仍占一段，draw_table_header 由 decide_draw_header(1, ..) 决定。
        let segments = build_segments(&panel, &[PrintData::new()]);
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].table_row_start, 0);
        assert_eq!(segments[0].table_row_end, 0);
        assert_eq!(segments[0].seg_page, 1);
        assert_eq!(segments[0].table_sort_base, 0);
        assert!(segments[0].draw_non_table_components);
        assert!(segments[0].draw_table_header);
        let segments = build_segments(&panel_hidden, &[PrintData::new()]);
        assert!(!segments[0].draw_table_header);

        // 多数据独立分页：各自 segPage 从 1 开始、tableSortBase 从 1 开始。
        let segments = build_segments(&panel, &[data_with_rows(4), data_with_rows(2)]);
        assert_eq!(segments.len(), 3);
        assert_eq!(
            (
                segments[0].label_index,
                segments[0].seg_page,
                segments[0].table_sort_base
            ),
            (0, 1, 1)
        );
        assert_eq!(
            (
                segments[1].label_index,
                segments[1].seg_page,
                segments[1].table_sort_base
            ),
            (0, 2, 4)
        );
        assert_eq!(
            (
                segments[2].label_index,
                segments[2].seg_page,
                segments[2].table_sort_base
            ),
            (1, 1, 1)
        );

        // 缩放几何：scale=2 时 header=5、detail=25、tableTop=10，首页可放 3 行。
        let panel_scaled = PrintPanel {
            paper_scale: 2,
            ..panel.clone()
        };
        let scaled_table = table_model(10, 20, 80, 60, "10");
        let panel_scaled = PrintPanel {
            model_list: Some(vec![scaled_table]),
            ..panel_scaled
        };
        let segments = build_segments(&panel_scaled, &[data_with_rows(5)]);
        assert_eq!(
            (segments[0].table_row_start, segments[0].table_row_end),
            (0, 3)
        );

        // decideDrawHeader 两种模式。
        assert!(decide_draw_header(1, 0, 0));
        assert!(!decide_draw_header(2, 0, 0));
        assert!(decide_draw_header(2, 1, 0));
        assert!(!decide_draw_header(1, 1, 1));
        assert!(decide_draw_header(2, 1, 1));
        assert!(decide_draw_header(2, 0, 1));

        // table_rows 非数组或缺失时为空。
        assert!(table_rows(None).is_empty());
        assert!(table_rows(Some(&PrintData::new())).is_empty());
        let mut malformed = PrintData::new();
        malformed.insert("printTableDatas".to_owned(), Value::String("x".to_owned()));
        assert!(table_rows(Some(&malformed)).is_empty());
        let mut mixed = PrintData::new();
        mixed.insert(
            "printTableDatas".to_owned(),
            Value::Array(vec![Value::Null, Value::Object(PrintData::new())]),
        );
        let rows = table_rows(Some(&mixed));
        assert_eq!(rows.len(), 2);
        assert!(rows[0].is_empty());
    }

    #[test]
    fn should_choose_border_types_for_all_modes() {
        // 默认模式：段首四线，其余三线（不分页时溢出页段首仍为四线）。
        let panel = PrintPanel::default();
        let first = segment(1);
        assert_eq!(
            choose_border_type(&panel, &first, 0, 3),
            BorderType::FourLine
        );
        assert_eq!(
            choose_border_type(&panel, &first, 1, 3),
            BorderType::ThreeLine
        );
        assert_eq!(
            choose_border_type(&panel, &first, 2, 3),
            BorderType::ThreeLine
        );
        assert_eq!(
            choose_border_type(&panel, &first, 0, 1),
            BorderType::FourLine
        );
        let overflow = segment(2);
        assert_eq!(
            choose_border_type(&panel, &overflow, 0, 3),
            BorderType::FourLine
        );
        assert_eq!(
            choose_border_type(&panel, &overflow, 1, 3),
            BorderType::ThreeLine
        );

        // tableHeadFix：仅首页首行四线，其余三线。
        let panel = PrintPanel {
            table_head_fix: 1,
            ..PrintPanel::default()
        };
        assert_eq!(
            choose_border_type(&panel, &first, 0, 3),
            BorderType::FourLine
        );
        assert_eq!(
            choose_border_type(&panel, &first, 1, 3),
            BorderType::ThreeLine
        );
        assert_eq!(
            choose_border_type(&panel, &first, 2, 3),
            BorderType::ThreeLine
        );
        assert_eq!(
            choose_border_type(&panel, &overflow, 0, 3),
            BorderType::ThreeLine
        );
        assert_eq!(
            choose_border_type(&panel, &overflow, 0, 1),
            BorderType::ThreeLine
        );

        // firstPageHidden：段首无底线（唯一行也是无底线），段末三线，中间仅左右线。
        let panel = PrintPanel {
            first_page_table_head_hidden: 1,
            ..PrintPanel::default()
        };
        assert_eq!(
            choose_border_type(&panel, &first, 0, 3),
            BorderType::NoBottom
        );
        assert_eq!(
            choose_border_type(&panel, &first, 1, 3),
            BorderType::OnlyLeftRight
        );
        assert_eq!(
            choose_border_type(&panel, &first, 2, 3),
            BorderType::ThreeLine
        );
        assert_eq!(
            choose_border_type(&panel, &first, 0, 1),
            BorderType::NoBottom
        );
        assert_eq!(
            choose_border_type(&panel, &first, 0, 2),
            BorderType::NoBottom
        );
        assert_eq!(
            choose_border_type(&panel, &first, 1, 2),
            BorderType::ThreeLine
        );
        assert_eq!(
            choose_border_type(&panel, &overflow, 0, 3),
            BorderType::NoBottom
        );
    }

    #[test]
    fn should_report_print_attribute_none_margin_as_zero_with_warning() {
        // printAttribute=None：边距按 0 处理且不 panic；Some 且字段 null 同样为 0。
        let table = table_model(10, 10, 80, 30, "8");
        let panel = PrintPanel {
            paper_height: 100.0,
            print_attribute: None,
            model_list: Some(vec![table]),
            ..PrintPanel::default()
        };
        assert_eq!(left_margin(&panel), 0);
        assert_eq!(top_margin(&panel), 0);

        let with_null_fields = PrintPanel {
            print_attribute: Some(PrintAttribute::default()),
            ..panel.clone()
        };
        assert_eq!(left_margin(&with_null_fields), 0);
        assert_eq!(top_margin(&with_null_fields), 0);
        let data = data_with_rows(4);
        assert_eq!(
            build_segments(&panel, from_ref(&data)),
            build_segments(&with_null_fields, from_ref(&data))
        );

        let with_margins = PrintPanel {
            print_attribute: Some(PrintAttribute {
                print_left_margin: Some(3),
                print_top_margin: Some(4),
                ..PrintAttribute::default()
            }),
            ..panel
        };
        assert_eq!(left_margin(&with_margins), 3);
        assert_eq!(top_margin(&with_margins), 4);
    }

    #[test]
    fn should_parse_float_safely() {
        assert_eq!(parse_float_safely(None), 0.0);
        assert_eq!(parse_float_safely(Some("")), 0.0);
        assert_eq!(parse_float_safely(Some(" \t\u{3000}")), 0.0);
        assert_eq!(parse_float_safely(Some("12.5")), 12.5);
        assert_eq!(parse_float_safely(Some(" 2.5 ")), 2.5);
        assert_eq!(parse_float_safely(Some("bad")), 0.0);
        assert_eq!(parse_float_safely(Some("-3")), -3.0);
        assert_eq!(parse_float_safely(Some("1.5f")), 1.5);
        assert_eq!(parse_float_safely(Some("2d")), 2.0);
        assert!(parse_float_safely(Some("NaN")).is_nan());
        assert!(parse_float_safely(Some("Infinity")).is_infinite());
    }
}
