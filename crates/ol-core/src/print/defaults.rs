//! 打印属性默认值归一化：对齐源 `print.common.printtpl.PrintAttributeDefaults`。
//!
//! 核心逻辑：旧模板缺 `printAttribute` 或其字段为 `null` 时，打印链直接拆箱会得到
//! 0/空值。本模块把缺失字段就地补为设计器默认值——份数 1、纸张宽高按「画布正数 →
//! 面板正数 → 60×50mm」回退、四边距与行列间距 0、行列数 1、方向纵向 `"p"`。
//! 已有非 `None` 值一律保留（包括显式 `0` 与旧方向 `"portrait"`），保证调用方写回
//! 面板后共享数据不被改写。

use crate::print::model::PrintAttribute;
use crate::print::model::PrintPanel;

/// 默认打印份数。
pub const DEFAULT_COPY_NUM: i32 = 1;

/// 默认纸张宽度（mm）。
pub const DEFAULT_PAPER_WIDTH: f32 = 60.0;

/// 默认纸张高度（mm）。
pub const DEFAULT_PAPER_HEIGHT: f32 = 50.0;

/// 默认边距与行列间距（mm）。
pub const DEFAULT_SPACING: i32 = 0;

/// 默认纸张列数与行数（多联排版）。
pub const DEFAULT_COUNT: i32 = 1;

/// 默认打印方向：纵向（打印链仅把 `"p"` 判为纵向）。
pub const DEFAULT_ORIENTATION: &str = "p";

/// 补全打印属性缺失字段，只补 `None` 字段，显式值（含 `0` 与旧方向 `"portrait"`）一律保留。
///
/// 纸张宽高按「画布正数 → 面板正数 → 60×50mm」回退，其余字段补 [`DEFAULT_COPY_NUM`]、
/// [`DEFAULT_SPACING`]、[`DEFAULT_COUNT`]、[`DEFAULT_ORIENTATION`]；语义对齐源
/// `PrintAttributeDefaults.normalize` 的带画布参重载。
///
/// 形参 `attr`：待补全的打印属性；`None` 时新建默认实例，`Some` 时以该值为基础补全。
/// 形参 `panel`：面板纸张尺寸来源，可为 `None`；仅在其宽高为正数时参与回退。
/// 形参 `canvas_paper_width`：画布纸张宽度（mm），`None` 或非正时跳过该级回退。
/// 形参 `canvas_paper_height`：画布纸张高度（mm），`None` 或非正时跳过该级回退。
///
/// 返回：缺失字段已补全的打印属性。
pub fn normalize(
    attr: Option<PrintAttribute>,
    panel: Option<&PrintPanel>,
    canvas_paper_width: Option<f32>,
    canvas_paper_height: Option<f32>,
) -> PrintAttribute {
    let mut result = attr.unwrap_or_default();
    if result.print_copy_num.is_none() {
        result.print_copy_num = Some(DEFAULT_COPY_NUM);
    }
    if result.print_paper_width.is_none() {
        result.print_paper_width = Some(first_positive(
            default_paper_width(panel),
            &[canvas_paper_width],
        ));
    }
    if result.print_paper_height.is_none() {
        result.print_paper_height = Some(first_positive(
            default_paper_height(panel),
            &[canvas_paper_height],
        ));
    }
    if result.print_left_margin.is_none() {
        result.print_left_margin = Some(DEFAULT_SPACING);
    }
    if result.print_right_margin.is_none() {
        result.print_right_margin = Some(DEFAULT_SPACING);
    }
    if result.print_top_margin.is_none() {
        result.print_top_margin = Some(DEFAULT_SPACING);
    }
    if result.print_bottom_margin.is_none() {
        result.print_bottom_margin = Some(DEFAULT_SPACING);
    }
    if result.print_paper_col_num.is_none() {
        result.print_paper_col_num = Some(DEFAULT_COUNT);
    }
    if result.print_paper_row_num.is_none() {
        result.print_paper_row_num = Some(DEFAULT_COUNT);
    }
    if result.print_paper_col_margin.is_none() {
        result.print_paper_col_margin = Some(DEFAULT_SPACING);
    }
    if result.print_paper_row_margin.is_none() {
        result.print_paper_row_margin = Some(DEFAULT_SPACING);
    }
    if result.print_orientation.is_none() {
        result.print_orientation = Some(DEFAULT_ORIENTATION.to_owned());
    }
    result
}

/// 取第一个正值，候选全为 `None` 或非正时返回兜底值。
///
/// 对齐源 `firstPositive`：`None` 与 `<= 0` 的候选（含 `NaN`，其比较恒为 false）均被跳过。
///
/// 形参 `fallback`：候选均无效时的兜底值（mm）。
/// 形参 `candidates`：按优先级排列的候选值，可含 `None` 或非正数。
///
/// 返回：首个正值，或兜底值。
fn first_positive(fallback: f32, candidates: &[Option<f32>]) -> f32 {
    for candidate in candidates.iter().flatten() {
        if *candidate > 0.0 {
            return *candidate;
        }
    }
    fallback
}

/// 取默认纸张宽度：面板宽度为正数时沿用，否则回退 [`DEFAULT_PAPER_WIDTH`]。
///
/// 形参 `panel`：标签模板面板，可为 `None`。
///
/// 返回：默认纸张宽度（mm）。
fn default_paper_width(panel: Option<&PrintPanel>) -> f32 {
    match panel {
        Some(panel) if panel.paper_width > 0.0 => panel.paper_width,
        _ => DEFAULT_PAPER_WIDTH,
    }
}

/// 取默认纸张高度：面板高度为正数时沿用，否则回退 [`DEFAULT_PAPER_HEIGHT`]。
///
/// 形参 `panel`：标签模板面板，可为 `None`。
///
/// 返回：默认纸张高度（mm）。
fn default_paper_height(panel: Option<&PrintPanel>) -> f32 {
    match panel {
        Some(panel) if panel.paper_height > 0.0 => panel.paper_height,
        _ => DEFAULT_PAPER_HEIGHT,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::print::model::{PrintAttribute, PrintPanel};

    fn panel(width: f32, height: f32) -> PrintPanel {
        PrintPanel {
            paper_width: width,
            paper_height: height,
            ..PrintPanel::default()
        }
    }

    #[test]
    fn should_fill_defaults_without_any_source() {
        let attr = normalize(None, None, None, None);
        assert_eq!(attr.print_copy_num, Some(1));
        assert_eq!(attr.print_paper_width, Some(60.0));
        assert_eq!(attr.print_paper_height, Some(50.0));
        assert_eq!(attr.print_left_margin, Some(0));
        assert_eq!(attr.print_right_margin, Some(0));
        assert_eq!(attr.print_top_margin, Some(0));
        assert_eq!(attr.print_bottom_margin, Some(0));
        assert_eq!(attr.print_paper_col_num, Some(1));
        assert_eq!(attr.print_paper_row_num, Some(1));
        assert_eq!(attr.print_paper_col_margin, Some(0));
        assert_eq!(attr.print_paper_row_margin, Some(0));
        assert_eq!(attr.print_orientation.as_deref(), Some("p"));
    }

    #[test]
    fn should_prefer_canvas_then_panel_then_fallback() {
        let panel_size = panel(100.0, 150.0);
        let from_panel = normalize(None, Some(&panel_size), None, None);
        assert_eq!(from_panel.print_paper_width, Some(100.0));
        assert_eq!(from_panel.print_paper_height, Some(150.0));

        let from_canvas = normalize(None, Some(&panel_size), Some(200.0), Some(300.0));
        assert_eq!(from_canvas.print_paper_width, Some(200.0));
        assert_eq!(from_canvas.print_paper_height, Some(300.0));

        let fallback = normalize(None, Some(&panel(0.0, -1.0)), Some(0.0), Some(-2.0));
        assert_eq!(fallback.print_paper_width, Some(60.0));
        assert_eq!(fallback.print_paper_height, Some(50.0));
    }

    #[test]
    fn should_preserve_explicit_values() {
        let attr = PrintAttribute {
            print_paper_width: Some(0.0),
            print_paper_height: Some(20.0),
            print_left_margin: Some(5),
            print_orientation: Some("portrait".to_owned()),
            ..PrintAttribute::default()
        };
        let normalized = normalize(
            Some(attr),
            Some(&panel(100.0, 150.0)),
            Some(200.0),
            Some(300.0),
        );
        assert_eq!(normalized.print_paper_width, Some(0.0));
        assert_eq!(normalized.print_paper_height, Some(20.0));
        assert_eq!(normalized.print_left_margin, Some(5));
        assert_eq!(normalized.print_right_margin, Some(0));
        assert_eq!(normalized.print_orientation.as_deref(), Some("portrait"));
    }
}
