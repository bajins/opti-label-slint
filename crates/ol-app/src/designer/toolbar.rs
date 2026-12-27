//! 设计器顶部工具栏：可用态、当前文本属性与文本组写回。
//!
//! 核心逻辑复刻源 `DesignerToolbar`：撤销/重做按撤销栈可用性；复制/删除按非纸张选中；
//! 粘贴只依赖剪贴板；对齐组按非纸张选中数 ≥2；层级组按存在非纸张选中；文本组（加粗/斜体/
//! 下划线/字体/字号/颜色/水平与垂直对齐）只在焦点组件为 `text`/`varText` 时启用，当前值取自
//! 焦点模型。所有文本组写入以一次 `run_edit` 提交（一次操作一个撤销项），且只写焦点组件，
//! 与属性面板的多选批量写入区分。
//!
//! 设计意图：Slint 工具栏只渲染本模块产出的可用态与当前值并回发动作；下拉候选（字体族、
//! 字号）由本模块按源词表生成并保证当前值可见（未知/越界当前值追加为候选项，源 ComboBox
//! 可直接显示词表外值）。

use ol_core::error::{AppError, BusinessCode};
use ol_core::print::model::PrintModel;

use super::commands::{AlignAction, ZOrderAction};
use super::context::DesignerContext;
use super::property::normalize_hex;

/// 工具栏字体下拉候选（源 `DesignerToolbar.FONT_FAMILIES`）。
pub const FONT_FAMILIES: [&str; 6] = [
    "SimSun",
    "SimHei",
    "KaiTi",
    "Microsoft YaHei",
    "Arial",
    "Consolas",
];
/// 字号下拉最小字号（pt，源 `MIN_FONT_SIZE`）。
pub const MIN_FONT_SIZE: i32 = 6;
/// 字号下拉最大字号（pt，源 `MAX_FONT_SIZE`）。
pub const MAX_FONT_SIZE: i32 = 48;
/// 字号下拉步长（pt，源 `FONT_SIZE_STEP`）。
pub const FONT_SIZE_STEP: i32 = 2;
/// 支持文本组的组件类型（源 `TEXT_CLASSIFIES`）。
pub const TEXT_CLASSIFIES: [&str; 2] = ["text", "varText"];

/// 工具栏可用态与文本组当前值。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolbarState {
    /// 撤销是否可用。
    pub undo_enabled: bool,
    /// 重做是否可用。
    pub redo_enabled: bool,
    /// 复制是否可用（存在非纸张选中）。
    pub copy_enabled: bool,
    /// 粘贴是否可用（剪贴板非空）。
    pub paste_enabled: bool,
    /// 删除是否可用（存在非纸张选中）。
    pub delete_enabled: bool,
    /// 对齐组是否可用（非纸张选中 ≥2）。
    pub align_enabled: bool,
    /// 层级组是否可用（存在非纸张选中）。
    pub layer_enabled: bool,
    /// 文本组是否可用（焦点为文本族）。
    pub text_enabled: bool,
    /// 焦点文本是否加粗。
    pub bold: bool,
    /// 焦点文本是否斜体。
    pub italic: bool,
    /// 焦点文本是否下划线。
    pub underline: bool,
    /// 焦点文本字体族（空串表示模型未设置）。
    pub font_family: String,
    /// 焦点文本字号（≤0 表示未设置）。
    pub font_size: i32,
    /// 焦点文本颜色（未设置/非法回退 `#000000`，对齐源 `parseColor` 回退黑色）。
    pub font_color: String,
    /// 水平对齐：0 左、1 中、2 右。
    pub font_align: i32,
    /// 垂直对齐：0 顶、1 中、2 底。
    pub font_v_align: i32,
}

/// 计算工具栏状态：可用态与焦点文本属性。
///
/// 形参 `ctx`：设计器上下文（选中集、撤销栈、剪贴板与文档的唯一事实源）。
pub fn toolbar_state(ctx: &DesignerContext) -> ToolbarState {
    let selection = ctx.selection();
    let target_count = selection.models().len();
    let focus = selection
        .focus_model()
        .and_then(|index| ctx.doc().models.get(index));
    let text = focus.is_some_and(is_text_model);
    let (bold, italic, underline, font_family, font_size, font_color, font_align, font_v_align) =
        match focus.filter(|_| text) {
            Some(model) => (
                model.font_bold,
                model.font_italic,
                model.font_underline,
                model.font_family.clone().unwrap_or_default(),
                if model.font_size > 0.0 {
                    // 源 `Math.round(font.getFontSize())`。
                    model.font_size.round() as i32
                } else {
                    0
                },
                model
                    .font_color
                    .as_deref()
                    .and_then(normalize_hex)
                    .unwrap_or_else(|| "#000000".to_owned()),
                align_code(model.font_align.as_deref(), "center", "right"),
                align_code(model.font_v_align.as_deref(), "center", "bottom"),
            ),
            None => (
                false,
                false,
                false,
                String::new(),
                0,
                "#000000".to_owned(),
                0,
                0,
            ),
        };
    ToolbarState {
        undo_enabled: ctx.can_undo(),
        redo_enabled: ctx.can_redo(),
        copy_enabled: target_count > 0,
        paste_enabled: ctx
            .clipboard()
            .is_some_and(|clipboard| !clipboard.is_empty()),
        delete_enabled: target_count > 0,
        align_enabled: target_count >= 2,
        layer_enabled: target_count > 0,
        text_enabled: text,
        bold,
        italic,
        underline,
        font_family,
        font_size,
        font_color,
        font_align,
        font_v_align,
    }
}

/// 判断组件是否为文本族（`text`/`varText`）。
///
/// 形参 `model`：组件模型。
pub fn is_text_model(model: &PrintModel) -> bool {
    model
        .classify
        .as_deref()
        .is_some_and(|classify| TEXT_CLASSIFIES.contains(&classify))
}

/// 对齐词汇 → 工具栏编码（0 首项、1 `center` 项、2 `right`/`bottom` 项）。
///
/// 形参 `value`：模型中的对齐词汇（可为 None）；
/// 形参 `center`：第二项词汇；
/// 形参 `tail`：第三项词汇。
fn align_code(value: Option<&str>, center: &str, tail: &str) -> i32 {
    match value {
        Some(current) if current == tail => 2,
        Some(current) if current == center => 1,
        _ => 0,
    }
}

/// 文本组切换按钮。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextToggle {
    /// 加粗。
    Bold,
    /// 斜体。
    Italic,
    /// 下划线。
    Underline,
}

impl TextToggle {
    /// 由界面编码还原切换按钮：0 加粗、1 斜体、2 下划线。
    ///
    /// 形参 `code`：界面编码。
    pub fn from_code(code: i32) -> Option<Self> {
        match code {
            0 => Some(Self::Bold),
            1 => Some(Self::Italic),
            2 => Some(Self::Underline),
            _ => None,
        }
    }
}

/// 文本水平对齐动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextAlign {
    /// 左对齐。
    Left,
    /// 居中。
    Center,
    /// 右对齐。
    Right,
}

/// 文本垂直对齐动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextVAlign {
    /// 顶端。
    Top,
    /// 垂直居中。
    Middle,
    /// 底端。
    Bottom,
}

/// 文本组写入动作。
#[derive(Debug, Clone, PartialEq)]
pub enum TextStyleChange {
    /// 切换加粗/斜体/下划线。
    Toggle(TextToggle, bool),
    /// 设置字体族（非空白）。
    FontFamily(String),
    /// 设置字号（pt）。
    FontSize(i32),
    /// 设置字体颜色（文本输入，归一化为 `#RRGGBB`）。
    Color(String),
    /// 设置水平对齐。
    Align(TextAlign),
    /// 设置垂直对齐。
    VAlign(TextVAlign),
}

/// 写入焦点文本组件的属性：一次编辑事务、只作用于焦点组件。
///
/// 焦点缺失或非文本族时不修改文档并返回 `false`（源文本组此时整体禁用，防御性短路）。
///
/// 形参 `ctx`：设计器上下文；
/// 形参 `change`：文本组动作。
pub fn apply_text_style(
    ctx: &mut DesignerContext,
    change: TextStyleChange,
) -> Result<bool, AppError> {
    ctx.run_edit(move |doc, selection| {
        let Some(index) = selection.focus() else {
            return Ok(());
        };
        let Some(model) = doc.models.get_mut(index) else {
            return Ok(());
        };
        if !is_text_model(model) {
            return Ok(());
        }
        match change {
            TextStyleChange::Toggle(TextToggle::Bold, value) => model.font_bold = value,
            TextStyleChange::Toggle(TextToggle::Italic, value) => model.font_italic = value,
            TextStyleChange::Toggle(TextToggle::Underline, value) => model.font_underline = value,
            TextStyleChange::FontFamily(value) => model.font_family = Some(value),
            TextStyleChange::FontSize(value) => model.font_size = value as f32,
            TextStyleChange::Color(value) => model.font_color = Some(value),
            TextStyleChange::Align(value) => {
                model.font_align = Some(
                    match value {
                        TextAlign::Left => "left",
                        TextAlign::Center => "center",
                        TextAlign::Right => "right",
                    }
                    .to_owned(),
                );
            }
            TextStyleChange::VAlign(value) => {
                model.font_v_align = Some(
                    match value {
                        TextVAlign::Top => "top",
                        TextVAlign::Middle => "center",
                        TextVAlign::Bottom => "bottom",
                    }
                    .to_owned(),
                );
            }
        }
        Ok(())
    })
}

/// 归一化工具栏颜色输入：空/非法返回业务错误，合法返回 `#RRGGBB`。
///
/// 形参 `text`：用户输入的 `#RGB`/`#RRGGBB` 文本。
pub fn normalize_color_input(text: &str) -> Result<String, AppError> {
    normalize_hex(text.trim()).ok_or_else(|| {
        AppError::business(
            BusinessCode::BusinessError,
            "字体颜色格式无效（示例：#2563EB）",
        )
    })
}

/// 字体族候选：源 6 项词表；当前值不在词表且非空白时追加为末项，保证 ComboBox 显示当前值。
///
/// 形参 `current`：焦点文本字体族（可为空串）。
pub fn font_family_items(current: &str) -> Vec<String> {
    let mut items: Vec<String> = FONT_FAMILIES
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    if !current.is_empty() && !items.iter().any(|item| item == current) {
        items.push(current.to_owned());
    }
    items
}

/// 字号候选：源 `6..=48` 步长 2；当前值越界/为奇数时追加为末项，保证 ComboBox 显示当前值。
///
/// 形参 `current`：焦点文本字号（≤0 表示未设置，仅返回词表）。
pub fn font_size_items(current: i32) -> Vec<i32> {
    let mut items: Vec<i32> = (MIN_FONT_SIZE..=MAX_FONT_SIZE)
        .step_by(FONT_SIZE_STEP as usize)
        .collect();
    if current > 0 && !items.contains(&current) {
        items.push(current);
    }
    items
}

/// 对齐编码 → 对齐动作（0 左、1 中、2 右、3 顶、4 垂中、5 底、6 等宽、7 等高）。
///
/// 形参 `code`：界面编码。
pub fn align_action(code: i32) -> Option<AlignAction> {
    match code {
        0 => Some(AlignAction::Left),
        1 => Some(AlignAction::HCenter),
        2 => Some(AlignAction::Right),
        3 => Some(AlignAction::Top),
        4 => Some(AlignAction::VMiddle),
        5 => Some(AlignAction::Bottom),
        6 => Some(AlignAction::EqualWidth),
        7 => Some(AlignAction::EqualHeight),
        _ => None,
    }
}

/// 层级编码 → 层级动作（0 置顶、1 上移、2 下移、3 置底）。
///
/// 形参 `code`：界面编码。
pub fn z_order_action(code: i32) -> Option<ZOrderAction> {
    match code {
        0 => Some(ZOrderAction::Top),
        1 => Some(ZOrderAction::Up),
        2 => Some(ZOrderAction::Down),
        3 => Some(ZOrderAction::Bottom),
        _ => None,
    }
}

/// 水平对齐编码 → 文本水平对齐（0 左、1 中、2 右）。
///
/// 形参 `code`：界面编码。
pub fn text_align(code: i32) -> Option<TextAlign> {
    match code {
        0 => Some(TextAlign::Left),
        1 => Some(TextAlign::Center),
        2 => Some(TextAlign::Right),
        _ => None,
    }
}

/// 垂直对齐编码 → 文本垂直对齐（0 顶、1 中、2 底）。
///
/// 形参 `code`：界面编码。
pub fn text_v_align(code: i32) -> Option<TextVAlign> {
    match code {
        0 => Some(TextVAlign::Top),
        1 => Some(TextVAlign::Middle),
        2 => Some(TextVAlign::Bottom),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use ol_core::print::model::{PrintModel, PrintPanel};

    use super::{
        FONT_FAMILIES, TextAlign, TextStyleChange, TextToggle, TextVAlign, align_action,
        apply_text_style, font_family_items, font_size_items, normalize_color_input, text_align,
        text_v_align, toolbar_state, z_order_action,
    };
    use crate::designer::commands::{AlignAction, ZOrderAction};
    use crate::designer::context::DesignerContext;
    use crate::designer::model::DesignerDoc;
    use crate::designer::property::PropertyValue;

    /// 构造组件。
    ///
    /// 形参 `classify`：组件分类；
    /// 形参 `left`：左边距（毫米）。
    fn model(classify: &str, left: i32) -> PrintModel {
        PrintModel {
            classify: Some(classify.to_owned()),
            title: Some(classify.to_owned()),
            left,
            top: 0,
            width: 10,
            height: 10,
            ..PrintModel::default()
        }
    }

    /// 构造上下文（60×50mm 纸张）。
    ///
    /// 形参 `models`：纸张之外的组件。
    fn ctx(models: Vec<PrintModel>) -> DesignerContext {
        let paper = PrintModel {
            classify: Some("paper".to_owned()),
            width: 60,
            height: 50,
            ..PrintModel::default()
        };
        let panel = PrintPanel {
            paper_width: 60.0,
            paper_height: 50.0,
            model_list: Some(models.clone()),
            ..PrintPanel::default()
        };
        DesignerContext::new(DesignerDoc {
            panel,
            paper,
            models,
        })
    }

    #[test]
    fn should_enable_groups_by_selection_and_text_focus() {
        let mut context = ctx(vec![model("text", 0), model("box", 20)]);
        let state = toolbar_state(&context);
        assert!(!state.undo_enabled && !state.redo_enabled);
        assert!(!state.copy_enabled && !state.delete_enabled);
        assert!(!state.paste_enabled, "空剪贴板禁用粘贴");
        assert!(!state.align_enabled && !state.layer_enabled);
        assert!(!state.text_enabled, "无选中时文本组禁用");

        // 选中文本（单选）后文本组启用，层级别启用、对齐禁用。
        context.select_model_only(0);
        let state = toolbar_state(&context);
        assert!(state.copy_enabled && state.delete_enabled && state.layer_enabled);
        assert!(!state.align_enabled);
        assert!(state.text_enabled);
        assert_eq!(state.font_color, "#000000", "未设置颜色回退黑色");

        // 多选（末位 box 为焦点）时对齐启用、文本组禁用。
        assert!(context.set_model_selection([0, 1]));
        let state = toolbar_state(&context);
        assert!(state.align_enabled);
        assert!(!state.text_enabled);

        // 焦点回到文本（末位 text）后文本组重新启用。
        assert!(context.set_model_selection([1, 0]));
        assert!(toolbar_state(&context).text_enabled);
    }

    #[test]
    fn should_reflect_text_values_and_undo_clipboard_state() {
        let mut context = ctx(vec![model("text", 0)]);
        context.select_model_only(0);
        assert!(
            context
                .apply_property("fontBold", PropertyValue::Bool(true))
                .expect("加粗应成功")
        );
        context
            .apply_property("fontSize", PropertyValue::Text("16".to_owned()))
            .expect("字号应成功");
        let state = toolbar_state(&context);
        assert!(state.undo_enabled);
        assert!(state.bold);
        assert_eq!(state.font_size, 16);
        assert_eq!(state.font_family, "", "模型未设置字体族");
        assert_eq!(state.font_align, 0);
        assert_eq!(state.font_v_align, 0);
        assert!(context.copy().expect("复制应成功"));
        let state = toolbar_state(&context);
        assert!(state.paste_enabled, "复制后粘贴可用");
    }

    #[test]
    fn should_apply_text_style_to_focus_only_in_one_transaction() {
        let mut context = ctx(vec![model("text", 0), model("text", 20)]);
        assert!(context.set_model_selection([0, 1]));
        let undo_before = context.state().history.undo_len();
        assert!(
            apply_text_style(
                &mut context,
                TextStyleChange::Toggle(TextToggle::Bold, true)
            )
            .expect("写回应成功")
        );
        assert!(context.doc().models[1].font_bold, "焦点组件被写入");
        assert!(!context.doc().models[0].font_bold, "非焦点组件不被批量写入");
        assert_eq!(context.state().history.undo_len(), undo_before + 1);

        assert!(
            apply_text_style(
                &mut context,
                TextStyleChange::FontSize(super::MIN_FONT_SIZE)
            )
            .expect("字号应成功")
        );
        assert_eq!(context.doc().models[1].font_size, 6.0);
        assert!(
            apply_text_style(&mut context, TextStyleChange::Align(TextAlign::Center))
                .expect("对齐应成功")
        );
        assert_eq!(
            context.doc().models[1].font_align.as_deref(),
            Some("center")
        );
        assert!(
            apply_text_style(&mut context, TextStyleChange::VAlign(TextVAlign::Bottom))
                .expect("垂直对齐应成功")
        );
        assert_eq!(
            context.doc().models[1].font_v_align.as_deref(),
            Some("bottom")
        );

        // 焦点非文本族：不修改文档。
        let mut boxed = ctx(vec![model("box", 0)]);
        boxed.select_model_only(0);
        assert!(
            !apply_text_style(
                &mut boxed,
                TextStyleChange::Toggle(TextToggle::Italic, true)
            )
            .expect("非文本应短路")
        );
    }

    #[test]
    fn should_build_font_candidates_with_current_value_visible() {
        assert_eq!(font_family_items(""), FONT_FAMILIES.to_vec());
        let items = font_family_items("Custom Font");
        assert_eq!(items.len(), FONT_FAMILIES.len() + 1);
        assert_eq!(items.last().map(String::as_str), Some("Custom Font"));
        assert!(font_family_items("Arial").len() == FONT_FAMILIES.len());

        let sizes = font_size_items(0);
        assert_eq!(sizes.first().copied(), Some(6));
        assert_eq!(sizes.last().copied(), Some(48));
        let odd = font_size_items(13);
        assert_eq!(odd.last().copied(), Some(13));
        assert_eq!(font_size_items(48).last().copied(), Some(48));
    }

    #[test]
    fn should_normalize_toolbar_color_and_map_action_codes() {
        assert_eq!(
            normalize_color_input(" #f00 ").expect("三位缩写应归一"),
            "#FF0000"
        );
        assert!(normalize_color_input("").is_err());
        assert!(normalize_color_input("red").is_err());
        assert_eq!(align_action(0), Some(AlignAction::Left));
        assert_eq!(align_action(4), Some(AlignAction::VMiddle));
        assert_eq!(align_action(7), Some(AlignAction::EqualHeight));
        assert_eq!(align_action(8), None);
        assert_eq!(z_order_action(0), Some(ZOrderAction::Top));
        assert_eq!(z_order_action(3), Some(ZOrderAction::Bottom));
        assert_eq!(z_order_action(4), None);
        assert_eq!(text_align(1), Some(TextAlign::Center));
        assert_eq!(text_align(3), None);
        assert_eq!(text_v_align(2), Some(TextVAlign::Bottom));
        assert_eq!(text_v_align(-1), None);
    }
}
