//! 弹窗栈与通用消息弹窗规格：维护 LIFO 弹窗层级、确认回调挂起状态，
//! 并提供与 Java 源实现一致的按钮文案、回落规则与错误行截断。
//!
//! 设计意图：弹窗类型与层级编号是 Rust 与 Slint `DialogState.kind` 的唯一契约，
//! 业务页只需构造 [`MessageSpec`] 并经 `shell::open_message` 打开，不直接操作界面状态。

use std::rc::Rc;

use ol_core::javacompat::str::java_trim;

use crate::pages::StartupController;

/// 消息弹窗语义类型，对应 Slint `MessageData.variant` 的 0..=3。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageVariant {
    /// 错误提示（单「关闭」按钮）。
    Error,
    /// 警告提示（单「关闭」按钮）。
    Warning,
    /// 普通确认（「确认」「取消」）。
    Confirm,
    /// 危险确认（红色非默认按钮在左、「取消」在右）。
    DangerConfirm,
}

impl MessageVariant {
    /// 返回传给 Slint `MessageData.variant` 的类型下标：错误 0、警告 1、确认 2、危险确认 3。
    pub fn index(self) -> i32 {
        match self {
            MessageVariant::Error => 0,
            MessageVariant::Warning => 1,
            MessageVariant::Confirm => 2,
            MessageVariant::DangerConfirm => 3,
        }
    }
}

/// 消息弹窗规格：由业务层构造，交给 `shell::open_message` 转为界面数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageSpec {
    /// 弹窗语义类型。
    pub variant: MessageVariant,
    /// 弹窗标题。
    pub title: String,
    /// 正文消息。
    pub message: String,
    /// 可折叠详情（通常为异常堆栈）；为空串时视为无详情。
    pub detail: Option<String>,
    /// 危险确认的自定义确认按钮文案；空白时回落「确认」。
    pub confirm_text: Option<String>,
    /// 危险确认的警示横幅文案；空白时回落「此操作不可恢复」。
    pub banner: Option<String>,
}

impl MessageSpec {
    /// 构造错误弹窗规格。
    ///
    /// 形参 `title`：弹窗标题；
    /// 形参 `message`：错误摘要。
    pub fn error(title: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            variant: MessageVariant::Error,
            title: title.into(),
            message: message.into(),
            detail: None,
            confirm_text: None,
            banner: None,
        }
    }

    /// 构造警告弹窗规格。
    ///
    /// 形参 `title`：弹窗标题；
    /// 形参 `message`：警告摘要。
    pub fn warning(title: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            variant: MessageVariant::Warning,
            title: title.into(),
            message: message.into(),
            detail: None,
            confirm_text: None,
            banner: None,
        }
    }

    /// 构造普通确认弹窗规格。
    ///
    /// 形参 `title`：弹窗标题；
    /// 形参 `message`：确认提示。
    pub fn confirm(title: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            variant: MessageVariant::Confirm,
            title: title.into(),
            message: message.into(),
            detail: None,
            confirm_text: None,
            banner: None,
        }
    }

    /// 构造危险确认弹窗规格。
    ///
    /// 形参 `title`：弹窗标题；
    /// 形参 `message`：确认提示；
    /// 形参 `confirm_text`：危险操作按钮文案，空白时回落「确认」；
    /// 形参 `banner`：警示横幅文案，空白时回落「此操作不可恢复」。
    pub fn danger_confirm(
        title: impl Into<String>,
        message: impl Into<String>,
        confirm_text: impl Into<String>,
        banner: impl Into<String>,
    ) -> Self {
        Self {
            variant: MessageVariant::DangerConfirm,
            title: title.into(),
            message: message.into(),
            detail: None,
            confirm_text: Some(confirm_text.into()),
            banner: Some(banner.into()),
        }
    }

    /// 附加可折叠详情文本（错误/警告的异常堆栈等）。
    ///
    /// 形参 `detail`：详情文本。
    #[cfg_attr(not(test), expect(dead_code, reason = "P1 公开契约，供后续阶段使用"))]
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    /// 主按钮文案：错误/警告为「关闭」，普通确认为「确认」，
    /// 危险确认为非空的自定义文案（`java_trim` 后非空）否则「确认」。
    pub fn confirm_button_text(&self) -> String {
        match self.variant {
            MessageVariant::Error | MessageVariant::Warning => "关闭".to_owned(),
            MessageVariant::Confirm => "确认".to_owned(),
            MessageVariant::DangerConfirm => self
                .confirm_text
                .as_deref()
                .filter(|text| !java_trim(text).is_empty())
                .unwrap_or("确认")
                .to_owned(),
        }
    }

    /// 取消按钮文案：错误/警告无取消按钮返回 `None`，其余为「取消」。
    pub fn cancel_button_text(&self) -> Option<&'static str> {
        match self.variant {
            MessageVariant::Error | MessageVariant::Warning => None,
            MessageVariant::Confirm | MessageVariant::DangerConfirm => Some("取消"),
        }
    }

    /// 是否显示取消按钮。
    pub fn cancel_visible(&self) -> bool {
        self.cancel_button_text().is_some()
    }

    /// 警示横幅文案：仅危险确认返回非空横幅（`java_trim` 后非空）否则「此操作不可恢复」。
    pub fn banner_text(&self) -> Option<String> {
        if !self.is_danger() {
            return None;
        }
        Some(
            self.banner
                .as_deref()
                .filter(|text| !java_trim(text).is_empty())
                .unwrap_or("此操作不可恢复")
                .to_owned(),
        )
    }

    /// 是否为危险确认类型。
    pub fn is_danger(&self) -> bool {
        matches!(self.variant, MessageVariant::DangerConfirm)
    }

    /// 是否显示详情折叠按钮：仅当详情非空（`java_trim` 后非空）。
    pub fn detail_toggle_visible(&self) -> bool {
        self.detail
            .as_deref()
            .is_some_and(|detail| !java_trim(detail).is_empty())
    }
}

/// 限制多行错误明细的展示行数。
///
/// 按 `\n` 分行并丢弃尾部空行后计数：有效行数不超过 `max_lines` 时原样返回 `message`；
/// 超过时返回前 `max_lines` 行以 `\n` 拼接，并追加 `\n...共 {有效行数} 条错误`。
///
/// 形参 `message`：换行分隔的多行错误明细；
/// 形参 `max_lines`：最多展示的有效行数。
pub fn limit_error_lines(message: &str, max_lines: usize) -> String {
    let mut lines: Vec<&str> = message.split('\n').collect();
    // 与 Java `String.split("\n")` 一致：尾部空行不计入有效错误条数。
    while lines.last() == Some(&"") {
        lines.pop();
    }
    if lines.len() <= max_lines {
        return message.to_owned();
    }
    let shown = lines[..max_lines].join("\n");
    format!("{shown}\n...共 {} 条错误", lines.len())
}

/// 弹窗层级：对应 `DialogState.kind` 的 1..=10，0 表示无弹窗。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogLayer {
    /// 通用消息弹窗。
    Message,
    /// 供应商表单弹窗。
    SupForm,
    /// 供应商物料表单弹窗。
    SupMtrlForm,
    /// 目标字段表单弹窗。
    FieldForm,
    /// 用户表单弹窗。
    UserForm,
    /// 标签模板关联供应商弹窗。
    TplSupRel,
    /// 标签模板查看规则弹窗。
    TplRuleView,
    /// 图片预览弹窗。
    ImagePreview,
    /// 关于弹窗。
    About,
    /// 从图生成占位弹窗。
    RuleGenPlaceholder,
}

impl DialogLayer {
    /// 返回传给 Slint `DialogState.kind` 的层级编号（1..=10）。
    pub fn kind(self) -> i32 {
        match self {
            DialogLayer::Message => 1,
            DialogLayer::SupForm => 2,
            DialogLayer::SupMtrlForm => 3,
            DialogLayer::FieldForm => 4,
            DialogLayer::UserForm => 5,
            DialogLayer::TplSupRel => 6,
            DialogLayer::TplRuleView => 7,
            DialogLayer::ImagePreview => 8,
            DialogLayer::About => 9,
            DialogLayer::RuleGenPlaceholder => 10,
        }
    }
}

/// 弹窗栈：后进先出维护当前打开的弹窗层级，供嵌套弹窗与关闭顶层使用。
#[derive(Debug, Default)]
pub struct DialogStack {
    /// 按打开顺序保存的层级列表，末尾为顶层。
    layers: Vec<DialogLayer>,
}

impl DialogStack {
    /// 创建空弹窗栈。
    pub fn new() -> Self {
        Self { layers: Vec::new() }
    }

    /// 压入一层弹窗。
    ///
    /// 形参 `layer`：待打开弹窗层级。
    pub fn push(&mut self, layer: DialogLayer) {
        self.layers.push(layer);
    }

    /// 弹出栈顶弹窗；栈为空时返回 `None`。
    pub fn pop(&mut self) -> Option<DialogLayer> {
        self.layers.pop()
    }

    /// 返回栈顶弹窗层级；栈为空时返回 `None`。
    pub fn top(&self) -> Option<DialogLayer> {
        self.layers.last().copied()
    }

    /// 判断指定层级是否在栈中。
    ///
    /// 形参 `layer`：待检查的弹窗层级。
    pub fn contains(&self, layer: DialogLayer) -> bool {
        self.layers.contains(&layer)
    }

    /// 判断弹窗栈是否为空。
    #[cfg_attr(not(test), expect(dead_code, reason = "P1 公开契约，供后续阶段使用"))]
    pub fn is_empty(&self) -> bool {
        self.layers.is_empty()
    }

    /// 清空弹窗栈。
    pub fn clear(&mut self) {
        self.layers.clear();
    }
}

/// 消息弹窗确认后执行的回调类型。
pub type DialogConfirmCallback = Box<dyn FnOnce(&Rc<StartupController>)>;

/// 弹窗界面状态：弹窗栈与消息弹窗挂起的确认回调。
pub struct DialogUiState {
    /// 当前弹窗栈。
    pub stack: DialogStack,
    /// 消息弹窗确认后待执行的回调；取消或关闭顶层弹窗时清空。
    pub pending_confirm: Option<DialogConfirmCallback>,
}

impl Default for DialogUiState {
    fn default() -> Self {
        Self::new()
    }
}

impl DialogUiState {
    /// 创建空的弹窗界面状态。
    pub fn new() -> Self {
        Self {
            stack: DialogStack::new(),
            pending_confirm: None,
        }
    }

    /// 清空弹窗栈并丢弃挂起的确认回调（会话结束或授权到期时调用）。
    pub fn reset(&mut self) {
        self.stack.clear();
        self.pending_confirm = None;
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DialogLayer, DialogStack, DialogUiState, MessageSpec, MessageVariant, limit_error_lines,
    };

    #[test]
    fn should_build_message_specs_with_exact_buttons_and_banner() {
        let error = MessageSpec::error("操作失败", "摘要");
        assert_eq!(error.variant, MessageVariant::Error);
        assert_eq!(error.variant.index(), 0);
        assert_eq!(error.confirm_button_text(), "关闭");
        assert_eq!(error.cancel_button_text(), None);
        assert!(!error.cancel_visible());
        assert_eq!(error.banner_text(), None);
        assert!(!error.is_danger());

        let warning = MessageSpec::warning("注意", "摘要");
        assert_eq!(warning.variant.index(), 1);
        assert_eq!(warning.confirm_button_text(), "关闭");
        assert_eq!(warning.cancel_button_text(), None);
        assert!(!warning.cancel_visible());
        assert_eq!(warning.banner_text(), None);
        assert!(!warning.is_danger());

        let confirm = MessageSpec::confirm("确认操作", "确定吗?");
        assert_eq!(confirm.variant.index(), 2);
        assert_eq!(confirm.confirm_button_text(), "确认");
        assert_eq!(confirm.cancel_button_text(), Some("取消"));
        assert!(confirm.cancel_visible());
        assert_eq!(confirm.banner_text(), None);
        assert!(!confirm.is_danger());

        let danger = MessageSpec::danger_confirm("删除确认", "确定删除?", "删除", "此操作不可恢复");
        assert_eq!(danger.variant.index(), 3);
        assert_eq!(danger.confirm_button_text(), "删除");
        assert_eq!(danger.cancel_button_text(), Some("取消"));
        assert!(danger.cancel_visible());
        assert_eq!(danger.banner_text(), Some("此操作不可恢复".to_owned()));
        assert!(danger.is_danger());

        for (confirm_text, banner) in [("", ""), ("   ", " \t ")] {
            let fallback =
                MessageSpec::danger_confirm("删除确认", "确定删除?", confirm_text, banner);
            assert_eq!(fallback.confirm_button_text(), "确认");
            assert_eq!(fallback.banner_text(), Some("此操作不可恢复".to_owned()));
        }
    }

    #[test]
    fn should_attach_detail_and_toggle_visibility() {
        let spec = MessageSpec::error("操作失败", "摘要").with_detail("堆栈");
        assert!(spec.detail_toggle_visible());
        assert_eq!(spec.detail.as_deref(), Some("堆栈"));

        assert!(!MessageSpec::error("操作失败", "摘要").detail_toggle_visible());
        assert!(
            !MessageSpec::error("操作失败", "摘要")
                .with_detail("")
                .detail_toggle_visible()
        );
    }

    #[test]
    fn should_limit_error_lines_with_summary_and_drop_trailing_empty() {
        let lines: Vec<String> = (1..=20).map(|index| format!("错误 {index}")).collect();
        let twenty = lines.join("\n");
        assert_eq!(limit_error_lines(&twenty, 20), twenty);

        let all_lines: Vec<String> = (1..=25).map(|index| format!("错误 {index}")).collect();
        let twenty_five = all_lines.join("\n");
        let expected = format!("{}\n...共 25 条错误", lines.join("\n"));
        assert_eq!(limit_error_lines(&twenty_five, 20), expected);

        // 尾部空行不计入有效行数，未超过上限时原样返回（保留尾部空行）。
        assert_eq!(limit_error_lines("a\nb\n\n", 20), "a\nb\n\n");

        let trailing = format!("{twenty_five}\n\n\n");
        assert_eq!(limit_error_lines(&trailing, 20), expected);
    }

    #[test]
    fn should_push_and_pop_dialog_layers_in_order() {
        let mut stack = DialogStack::new();
        assert!(stack.is_empty());
        assert_eq!(stack.top(), None);
        assert_eq!(stack.pop(), None);

        stack.push(DialogLayer::Message);
        stack.push(DialogLayer::SupForm);
        assert_eq!(stack.top(), Some(DialogLayer::SupForm));
        assert_eq!(stack.top().map(DialogLayer::kind), Some(2));
        assert!(stack.contains(DialogLayer::Message));
        assert!(!stack.contains(DialogLayer::About));

        assert_eq!(stack.pop(), Some(DialogLayer::SupForm));
        assert_eq!(stack.top(), Some(DialogLayer::Message));
        assert!(!stack.contains(DialogLayer::SupForm));
        assert_eq!(stack.pop(), Some(DialogLayer::Message));
        assert_eq!(stack.pop(), None);
        assert!(stack.is_empty());

        stack.push(DialogLayer::About);
        stack.clear();
        assert!(stack.is_empty());

        let kinds = [
            (DialogLayer::Message, 1),
            (DialogLayer::SupForm, 2),
            (DialogLayer::SupMtrlForm, 3),
            (DialogLayer::FieldForm, 4),
            (DialogLayer::UserForm, 5),
            (DialogLayer::TplSupRel, 6),
            (DialogLayer::TplRuleView, 7),
            (DialogLayer::ImagePreview, 8),
            (DialogLayer::About, 9),
            (DialogLayer::RuleGenPlaceholder, 10),
        ];
        for (layer, kind) in kinds {
            assert_eq!(layer.kind(), kind);
        }

        let state = DialogUiState::new();
        assert!(state.stack.is_empty());
        assert!(state.pending_confirm.is_none());
    }

    #[test]
    fn should_reset_dialog_ui_state_clearing_stack_and_pending_confirm() {
        use std::cell::Cell;
        use std::rc::Rc;

        let mut state = DialogUiState::new();
        state.stack.push(DialogLayer::About);
        state.stack.push(DialogLayer::Message);
        let executed = Rc::new(Cell::new(false));
        let flag = Rc::clone(&executed);
        state.pending_confirm = Some(Box::new(move |_| flag.set(true)));

        state.reset();

        assert!(state.stack.is_empty());
        assert!(state.pending_confirm.is_none());
        assert!(!executed.get(), "挂起的确认回调应被丢弃而不是执行");
    }
}
