//! 设计器状态栏文本与缩放控件纯函数。
//!
//! 核心逻辑：对齐源 `DesignerStatusBar`——缩放百分比按 `Math.round(zoom×100)%`；光标坐标
//! 以纸张左上为原点显示 `x.x, y.y`（纸张外或离开工作区显示 `--, --`）；选中信息零选中为
//! 「未选中」，否则 `N 个组件 · 焦点：显示名`（纸张计 1 个组件、显示名优先标题）；缩放按钮
//! `×1.2/÷1.2/重置 100%` 并钳制 20%–500%。静态文案与数值口径统一导出，供 Slint 状态栏复用。
//!
//! 设计意图：状态栏只渲染本模块产出的纯文本/缩放值，不重复实现毫米换算、显示名回退与
//! Java `String.format("%.1f")` 的 HALF_UP 舍入；坐标由画布事件经
//! [`paper_mm_at`](super::canvas::paper_mm_at) 换算后传入。

use ol_core::javacompat::floatdec::{java_round, round_half_up};
use ol_core::javacompat::str::java_is_blank;
use ol_core::print::model::PrintModel;

use super::context::{DesignerSelection, SelectionFocus};
use super::geometry::{ZOOM_MAX, ZOOM_MIN};
use super::model::DesignerDoc;

/// 状态栏「缩放」前缀文案。
pub const ZOOM_LABEL: &str = "缩放";

/// 状态栏「坐标」前缀文案。
pub const POSITION_LABEL: &str = "坐标";

/// 状态栏坐标单位文案。
pub const MM_UNIT: &str = "mm";

/// 状态栏信息分隔符文案。
pub const SEPARATOR: &str = "·";

/// 状态栏缩小按钮悬浮提示。
pub const ZOOM_OUT_TOOLTIP: &str = "缩小";

/// 状态栏放大按钮悬浮提示。
pub const ZOOM_IN_TOOLTIP: &str = "放大";

/// 状态栏重置按钮文案。
pub const ZOOM_RESET_TEXT: &str = "重置";

/// 状态栏重置按钮悬浮提示。
pub const ZOOM_RESET_TOOLTIP: &str = "重置为 100%";

/// 状态栏重置按钮目标缩放（100%）。
pub const ZOOM_RESET_VALUE: f32 = 1.0;

/// 状态栏坐标占位文本（鼠标不在纸张上或离开工作区）。
pub const NO_POSITION: &str = "--, --";

/// 状态栏零选中文本。
pub const NO_SELECTION: &str = "未选中";

/// 状态栏缩放按钮单步倍率（与画布 Ctrl+滚轮 1.1/0.9 不同）。
pub const ZOOM_BUTTON_STEP: f32 = 1.2;

/// 缩放百分比文本（如 "150%"）。
///
/// 形参 `zoom`：画布缩放倍数。
pub fn zoom_percent_text(zoom: f32) -> String {
    format!("{}%", java_round(zoom * 100.0))
}

/// 光标坐标文本（纸内毫米，一位小数）；纸张外返回占位文本。
///
/// 与源状态栏一致：左/上边界含、右/下边界含（仅严格越界显示占位），坐标按 Java
/// `String.format("%.1f")` 的 HALF_UP 语义保留一位小数。
///
/// 形参 `x_mm`：光标在纸张内的 x（毫米）；
/// 形参 `y_mm`：光标在纸张内的 y（毫米）；
/// 形参 `paper_w`：纸张宽度（毫米）；
/// 形参 `paper_h`：纸张高度（毫米）。
pub fn position_text(x_mm: f32, y_mm: f32, paper_w: f32, paper_h: f32) -> String {
    if x_mm < 0.0 || y_mm < 0.0 || x_mm > paper_w || y_mm > paper_h {
        return NO_POSITION.to_owned();
    }
    format!("{}, {}", format_one_decimal(x_mm), format_one_decimal(y_mm))
}

/// 选中信息文本：零选中「未选中」，否则「N 个组件 · 焦点：显示名」。
///
/// 形参 `doc`：设计器文档（焦点组件/纸张来源）；
/// 形参 `selection`：当前选中集。
pub fn selection_text(doc: &DesignerDoc, selection: &DesignerSelection) -> String {
    if selection.is_empty() {
        return NO_SELECTION.to_owned();
    }
    let focus = match selection.focus() {
        Some(SelectionFocus::Paper) => Some(&doc.paper),
        Some(SelectionFocus::Model(index)) => doc.models.get(index),
        None => None,
    };
    let name = focus.map(display_name).unwrap_or_else(|| "组件".to_owned());
    format!("{} 个组件 · 焦点：{}", selection.count(), name)
}

/// 组件显示名：标题非空白优先，否则纸张显示「纸张」、其他显示分类，均缺失显示「组件」。
///
/// 形参 `model`：组件模型。
pub fn display_name(model: &PrintModel) -> String {
    if let Some(title) = model.title.as_deref()
        && !java_is_blank(title)
    {
        return title.to_owned();
    }
    match model.classify.as_deref() {
        Some("paper") => "纸张".to_owned(),
        Some(classify) => classify.to_owned(),
        None => "组件".to_owned(),
    }
}

/// 状态栏放大按钮：缩放 ×1.2 并钳制。
///
/// 形参 `zoom`：当前缩放倍数。
pub fn zoom_in(zoom: f32) -> f32 {
    clamp_zoom(zoom * ZOOM_BUTTON_STEP)
}

/// 状态栏缩小按钮：缩放 ÷1.2 并钳制。
///
/// 形参 `zoom`：当前缩放倍数。
pub fn zoom_out(zoom: f32) -> f32 {
    clamp_zoom(zoom / ZOOM_BUTTON_STEP)
}

/// 把缩放倍数钳制到 20%～500%；非有限值回退 100%（防御上下文异常状态）。
///
/// 形参 `zoom`：目标缩放倍数。
pub fn clamp_zoom(zoom: f32) -> f32 {
    if zoom.is_finite() {
        zoom.clamp(ZOOM_MIN, ZOOM_MAX)
    } else {
        1.0
    }
}

/// 一位小数文本：按 Java `String.format("%.1f")` 的 HALF_UP 语义舍入。
///
/// 形参 `value`：毫米值。
fn format_one_decimal(value: f32) -> String {
    format!("{:.1}", round_half_up(value, 1))
}

#[cfg(test)]
mod tests {
    use ol_core::print::model::{PrintModel, PrintPanel};

    use super::{
        MM_UNIT, NO_POSITION, NO_SELECTION, POSITION_LABEL, SEPARATOR, ZOOM_BUTTON_STEP,
        ZOOM_IN_TOOLTIP, ZOOM_LABEL, ZOOM_OUT_TOOLTIP, ZOOM_RESET_TEXT, ZOOM_RESET_TOOLTIP,
        ZOOM_RESET_VALUE, display_name, position_text, selection_text, zoom_in, zoom_out,
        zoom_percent_text,
    };
    use crate::designer::context::DesignerContext;
    use crate::designer::geometry::{ZOOM_MAX, ZOOM_MIN};
    use crate::designer::model::DesignerDoc;

    /// 构造指定标题与分类的组件。
    ///
    /// 形参 `title`：标题；
    /// 形参 `classify`：分类。
    fn model(title: Option<&str>, classify: Option<&str>) -> PrintModel {
        PrintModel {
            title: title.map(str::to_owned),
            classify: classify.map(str::to_owned),
            width: 10,
            height: 10,
            ..PrintModel::default()
        }
    }

    /// 构造设计器文档。
    ///
    /// 形参 `models`：纸张之外的组件。
    fn doc_with(models: Vec<PrintModel>) -> DesignerDoc {
        let mut panel = PrintPanel {
            paper_width: 60.0,
            paper_height: 50.0,
            ..PrintPanel::default()
        };
        panel.model_list = Some(models.clone());
        DesignerDoc {
            panel,
            paper: PrintModel {
                classify: Some("paper".to_owned()),
                width: 60,
                height: 50,
                ..PrintModel::default()
            },
            models,
        }
    }

    #[test]
    fn should_expose_source_placeholder_texts_and_zoom_step() {
        assert_eq!(NO_POSITION, "--, --");
        assert_eq!(NO_SELECTION, "未选中");
        assert_eq!(ZOOM_BUTTON_STEP, 1.2);
        assert_eq!(ZOOM_MIN, 0.2);
        assert_eq!(ZOOM_MAX, 5.0);
    }

    #[test]
    fn should_expose_status_bar_labels_and_zoom_button_texts() {
        // 文案逐字对齐源 DesignerStatusBar（Task 7 直接引用，避免重复抄写）。
        assert_eq!(ZOOM_LABEL, "缩放");
        assert_eq!(POSITION_LABEL, "坐标");
        assert_eq!(MM_UNIT, "mm");
        assert_eq!(SEPARATOR, "·");
        assert_eq!(ZOOM_OUT_TOOLTIP, "缩小");
        assert_eq!(ZOOM_IN_TOOLTIP, "放大");
        assert_eq!(ZOOM_RESET_TEXT, "重置");
        assert_eq!(ZOOM_RESET_TOOLTIP, "重置为 100%");
        assert_eq!(ZOOM_RESET_VALUE, 1.0);
    }

    #[test]
    fn should_render_zoom_percentage() {
        assert_eq!(zoom_percent_text(1.0), "100%");
        assert_eq!(zoom_percent_text(1.5), "150%");
        assert_eq!(zoom_percent_text(0.5), "50%");
        assert_eq!(zoom_percent_text(0.2), "20%");
        assert_eq!(zoom_percent_text(5.0), "500%");
        assert_eq!(zoom_percent_text(1.234), "123%");
        assert_eq!(zoom_percent_text(1.235), "124%", "Math.round 半进");
    }

    #[test]
    fn should_render_position_inside_paper_with_one_decimal() {
        assert_eq!(position_text(30.0, 25.0, 60.0, 50.0), "30.0, 25.0");
        assert_eq!(position_text(0.0, 0.0, 60.0, 50.0), "0.0, 0.0");
        // 源判定 x/y 等于纸张宽高时仍显示坐标（仅严格越界才占位）。
        assert_eq!(position_text(60.0, 50.0, 60.0, 50.0), "60.0, 50.0");
        assert_eq!(position_text(2.25, 10.04, 60.0, 50.0), "2.3, 10.0");
        assert_eq!(position_text(59.96, 49.99, 60.0, 50.0), "60.0, 50.0");
    }

    #[test]
    fn should_show_placeholder_outside_paper() {
        assert_eq!(
            position_text(60.01, 25.0, 60.0, 50.0),
            NO_POSITION,
            "纸张右外"
        );
        assert_eq!(
            position_text(30.0, 50.01, 60.0, 50.0),
            NO_POSITION,
            "纸张下外"
        );
        assert_eq!(position_text(-0.01, 25.0, 60.0, 50.0), NO_POSITION);
        assert_eq!(position_text(30.0, -1.0, 60.0, 50.0), NO_POSITION);
    }

    #[test]
    fn should_describe_empty_and_model_selection() {
        let doc = doc_with(vec![
            model(Some("文本A"), Some("text")),
            model(Some("条码B"), Some("barcode")),
        ]);
        let mut ctx = DesignerContext::new(doc);

        assert_eq!(selection_text(ctx.doc(), ctx.selection()), NO_SELECTION);
        ctx.select_model_only(0);
        assert_eq!(
            selection_text(ctx.doc(), ctx.selection()),
            "1 个组件 · 焦点：文本A"
        );
        ctx.set_model_selection([0, 1]);
        assert_eq!(
            selection_text(ctx.doc(), ctx.selection()),
            "2 个组件 · 焦点：条码B"
        );
        ctx.clear_selection();
        assert_eq!(selection_text(ctx.doc(), ctx.selection()), NO_SELECTION);
    }

    #[test]
    fn should_describe_paper_selection_as_paper_component() {
        let mut ctx = DesignerContext::new(doc_with(vec![model(Some("A"), Some("text"))]));
        ctx.select_paper();
        assert_eq!(
            selection_text(ctx.doc(), ctx.selection()),
            "1 个组件 · 焦点：纸张",
            "源选中信息把纸张计为 1 个组件并以「纸张」为显示名"
        );

        // 纸张带标题时优先使用标题（源 displayName 先取 title）。
        let mut doc = doc_with(vec![]);
        doc.paper.title = Some("我的纸".to_owned());
        let mut ctx = DesignerContext::new(doc);
        ctx.select_paper();
        assert_eq!(
            selection_text(ctx.doc(), ctx.selection()),
            "1 个组件 · 焦点：我的纸"
        );
    }

    #[test]
    fn should_fall_back_display_name_like_source() {
        assert_eq!(display_name(&model(Some("标题"), Some("text"))), "标题");
        assert_eq!(
            display_name(&model(Some("  "), Some("text"))),
            "text",
            "空白标题回退分类"
        );
        assert_eq!(display_name(&model(None, Some("paper"))), "纸张");
        assert_eq!(display_name(&model(None, Some("barcode"))), "barcode");
        assert_eq!(display_name(&model(None, None)), "组件");
        assert_eq!(display_name(&model(Some(""), Some("box"))), "box");
    }

    #[test]
    fn should_step_zoom_buttons_with_source_factor_and_clamp() {
        assert_eq!(zoom_in(1.0), 1.2);
        assert_eq!(zoom_out(1.2), 1.0);
        assert_eq!(zoom_in(5.0), 5.0, "放大钳制到 500%");
        assert_eq!(zoom_out(0.2), 0.2, "缩小钳制到 20%");
        assert_eq!(zoom_in(4.9), 5.0, "4.9 × 1.2 后钳制");
        assert_eq!(zoom_out(0.21), 0.2, "0.21 ÷ 1.2 后钳制");
        assert_eq!(zoom_in(f32::NAN), 1.0, "非有限缩放回退 100%");
        assert_eq!(zoom_out(f32::INFINITY), 1.0);
    }
}
