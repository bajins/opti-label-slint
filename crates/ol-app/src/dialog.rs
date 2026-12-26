//! 弹窗栈与通用消息弹窗规格：维护 LIFO 弹窗层级、确认回调挂起状态，
//! 并提供与 Java 源实现一致的按钮文案、回落规则与错误行截断。
//!
//! 设计意图：弹窗类型与层级编号是 Rust 与 Slint `DialogState.kind` 的唯一契约，
//! 业务页只需构造 [`MessageSpec`] 并经 `shell::open_message` 打开，不直接操作界面状态。

use std::collections::VecDeque;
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

/// 弹窗层级：对应 `DialogState.kind` 的 1..=14，0 表示无弹窗。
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
    /// 识别日志详情弹窗。
    OcrLogDetail,
    /// 打印模板新建弹窗。
    PrinterTplCreate,
    /// 打印模板文件弹窗（查看/编辑/复制）。
    PrinterTplFile,
    /// 打印模板测试打印弹窗。
    PrinterTplPrint,
}

impl DialogLayer {
    /// 返回传给 Slint `DialogState.kind` 的层级编号（1..=14）。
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
            DialogLayer::OcrLogDetail => 11,
            DialogLayer::PrinterTplCreate => 12,
            DialogLayer::PrinterTplFile => 13,
            DialogLayer::PrinterTplPrint => 14,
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

/// 排队等待当前消息弹窗关闭后再展示的消息及其确认回调。
pub struct QueuedMessage {
    /// 消息弹窗规格。
    pub spec: MessageSpec,
    /// 该消息确认后执行的回调；随消息关闭或重置而丢弃。
    pub on_confirm: Option<DialogConfirmCallback>,
}

/// 弹出顶层弹窗的结果，供界面层决定后续展示哪一层。
#[derive(Debug)]
pub enum CloseTopOutcome {
    /// 弹窗栈原本为空。
    Empty,
    /// 弹出的不是消息层；顶层消息层（若有）及其挂起回调保持不变。
    NonMessage,
    /// 弹出的消息层已关闭且没有排队消息。
    MessageClosed,
    /// 弹出的消息层已关闭，需要立即展示这条排队消息（消息层已重新压栈并挂起回调）。
    NextMessage(MessageSpec),
}

/// 弹窗界面状态：弹窗栈、消息弹窗挂起的确认回调与排队消息。
pub struct DialogUiState {
    /// 当前弹窗栈。
    pub stack: DialogStack,
    /// 当前消息弹窗确认后待执行的回调；取消或关闭该消息层时清空。
    pub pending_confirm: Option<DialogConfirmCallback>,
    /// 已有消息层打开时新请求的消息队列（按请求顺序展示，保留各自确认回调）。
    pub queued_messages: VecDeque<QueuedMessage>,
    /// 消息弹窗代际：每次展示新消息（首次展示或队列推进到下一条）时递增，
    /// 供界面层在复用同一 MessageDialog 实例时识别消息切换并重置默认焦点。
    pub message_generation: i32,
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
            queued_messages: VecDeque::new(),
            message_generation: 0,
        }
    }

    /// 递增消息弹窗代际。
    ///
    /// 代际仅用于识别「展示的消息发生变化」，因此在会话清理时保持单调不归零，
    /// 避免与复用组件上残留的旧代际碰撞。
    fn bump_message_generation(&mut self) {
        self.message_generation = self.message_generation.wrapping_add(1);
    }

    /// 清空弹窗栈、丢弃挂起的确认回调与排队消息（会话结束或授权到期时调用）。
    pub fn reset(&mut self) {
        self.stack.clear();
        self.pending_confirm = None;
        self.queued_messages.clear();
    }

    /// 当弹窗栈中已有消息层时把新消息入队并返回 `true`；否则挂起确认回调并返回 `false`。
    ///
    /// 形参 `spec`：待展示或排队的消息弹窗规格；
    /// 形参 `on_confirm`：确认后执行的回调，随消息一起保存，直到该消息被确认或关闭。
    ///
    /// 返回 `false` 时调用方负责写入当前消息界面数据并压入消息层，保证同一时刻最多存在
    /// 一个消息层且不会覆盖正在等待用户确认的回调。
    pub fn stage_or_queue_message(
        &mut self,
        spec: MessageSpec,
        on_confirm: Option<DialogConfirmCallback>,
    ) -> bool {
        if self.stack.contains(DialogLayer::Message) {
            self.queued_messages
                .push_back(QueuedMessage { spec, on_confirm });
            true
        } else {
            self.pending_confirm = on_confirm;
            // 首次展示消息同样推进代际，保证任何展示路径都有新的代际值。
            self.bump_message_generation();
            false
        }
    }

    /// 弹出栈顶层级；仅当弹出的是消息层时清理其挂起回调并推进排队消息。
    ///
    /// 返回 [`CloseTopOutcome::NextMessage`] 时排队消息已重新压入消息层并挂起其确认回调，
    /// 调用方需把该规格写入界面数据；其余情况顶层消息层（若有）的回调保持不变。
    pub fn close_top(&mut self) -> CloseTopOutcome {
        let Some(popped) = self.stack.pop() else {
            return CloseTopOutcome::Empty;
        };
        if popped != DialogLayer::Message {
            return CloseTopOutcome::NonMessage;
        }
        // 只清理被弹出消息层的回调；其他层级（或队列）中的确认意图不受影响。
        self.pending_confirm = None;
        match self.queued_messages.pop_front() {
            Some(next) => {
                self.pending_confirm = next.on_confirm;
                self.stack.push(DialogLayer::Message);
                // 复用已挂载的 MessageDialog 展示下一条消息：推进代际以触发界面侧重置焦点。
                self.bump_message_generation();
                CloseTopOutcome::NextMessage(next.spec)
            }
            None => CloseTopOutcome::MessageClosed,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use super::{
        CloseTopOutcome, DialogLayer, DialogStack, DialogUiState, MessageSpec, MessageVariant,
        QueuedMessage, limit_error_lines,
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
            (DialogLayer::OcrLogDetail, 11),
            (DialogLayer::PrinterTplCreate, 12),
            (DialogLayer::PrinterTplFile, 13),
            (DialogLayer::PrinterTplPrint, 14),
        ];
        for (layer, kind) in kinds {
            assert_eq!(layer.kind(), kind);
        }

        let state = DialogUiState::new();
        assert!(state.stack.is_empty());
        assert!(state.pending_confirm.is_none());
        assert!(state.queued_messages.is_empty());
    }

    #[test]
    fn should_reset_dialog_ui_state_clearing_stack_and_pending_confirm() {
        let mut state = DialogUiState::new();
        state.stack.push(DialogLayer::About);
        state.stack.push(DialogLayer::Message);
        let executed = Rc::new(Cell::new(false));
        let flag = Rc::clone(&executed);
        state.pending_confirm = Some(Box::new(move |_| flag.set(true)));
        let queued_executed = Rc::new(Cell::new(false));
        let queued_flag = Rc::clone(&queued_executed);
        state.queued_messages.push_back(QueuedMessage {
            spec: MessageSpec::error("排队", "消息"),
            on_confirm: Some(Box::new(move |_| queued_flag.set(true))),
        });

        state.reset();

        assert!(state.stack.is_empty());
        assert!(state.pending_confirm.is_none());
        assert!(state.queued_messages.is_empty());
        assert!(!executed.get(), "挂起的确认回调应被丢弃而不是执行");
        assert!(
            !queued_executed.get(),
            "排队消息的确认回调应被丢弃而不是执行"
        );
    }

    #[test]
    fn should_queue_repeated_messages_and_surface_next_after_close_preserving_confirm() {
        let mut state = DialogUiState::new();
        let first_intent = Rc::new(Cell::new(false));
        let first_flag = Rc::clone(&first_intent);
        let second_intent = Rc::new(Cell::new(false));
        let second_flag = Rc::clone(&second_intent);

        // 第一条确认消息立即展示：挂起回调、不进入队列。
        let first = MessageSpec::danger_confirm("删除确认", "确定删除?", "删除", "此操作不可恢复");
        assert!(
            !state.stage_or_queue_message(
                first.clone(),
                Some(Box::new(move |_| first_flag.set(true)))
            )
        );
        state.stack.push(DialogLayer::Message);
        assert!(state.stack.contains(DialogLayer::Message));
        assert!(state.pending_confirm.is_some());
        assert!(state.queued_messages.is_empty());
        assert_eq!(Rc::strong_count(&first_intent), 2, "确认回调应由挂起槽持有");

        // 第二条消息到达：进入队列，不覆盖当前消息与确认回调。
        let second = MessageSpec::error("导入失败", "第2行: 错误");
        assert!(state.stage_or_queue_message(
            second.clone(),
            Some(Box::new(move |_| second_flag.set(true)))
        ));
        assert_eq!(state.stack.top(), Some(DialogLayer::Message));
        assert_eq!(state.queued_messages.len(), 1);
        assert_eq!(Rc::strong_count(&first_intent), 2, "当前确认回调不得被覆盖");
        assert_eq!(
            Rc::strong_count(&second_intent),
            2,
            "排队消息的确认回调应随队列保留"
        );

        // 关闭当前消息层：只清当前回调并立即展示排队消息，其确认回调保持完整。
        let outcome = state.close_top();
        match outcome {
            CloseTopOutcome::NextMessage(spec) => assert_eq!(spec, second),
            other => panic!("应展示排队消息，实际为 {other:?}"),
        }
        assert_eq!(state.stack.top(), Some(DialogLayer::Message));
        assert!(state.queued_messages.is_empty());
        assert_eq!(
            Rc::strong_count(&first_intent),
            1,
            "已关闭消息的回调应被丢弃"
        );
        assert_eq!(
            Rc::strong_count(&second_intent),
            2,
            "下一条消息的回调应转入挂起槽"
        );
        assert!(state.pending_confirm.is_some());

        // 关闭第二条：队列为空，栈清空，回调被丢弃且从未执行。
        assert!(matches!(state.close_top(), CloseTopOutcome::MessageClosed));
        assert!(state.stack.top().is_none());
        assert!(state.pending_confirm.is_none());
        assert_eq!(Rc::strong_count(&second_intent), 1);
        assert!(!first_intent.get());
        assert!(!second_intent.get());
    }

    #[test]
    fn should_advance_message_generation_on_display_and_queue_progress() {
        let mut state = DialogUiState::new();
        assert_eq!(state.message_generation, 0);

        // 首次展示消息：代际递增；排队消息不改变当前展示，代际保持不变。
        assert!(!state.stage_or_queue_message(
            MessageSpec::danger_confirm("删除", "确定?", "删除", ""),
            None
        ));
        assert_eq!(state.message_generation, 1);
        state.stack.push(DialogLayer::Message);
        assert!(state.stage_or_queue_message(MessageSpec::error("失败", "摘要"), None));
        assert_eq!(state.message_generation, 1);

        // 关闭当前消息推进到下一条：代际递增，界面侧据此重置默认焦点。
        assert!(matches!(state.close_top(), CloseTopOutcome::NextMessage(_)));
        assert_eq!(state.message_generation, 2);

        // 队列为空时关闭消息不推进代际；重置清理弹窗但代际保持单调不归零。
        assert!(matches!(state.close_top(), CloseTopOutcome::MessageClosed));
        assert_eq!(state.message_generation, 2);
        state.reset();
        assert_eq!(state.message_generation, 2);

        // 会话重置后的首次展示继续递增，避免与复用组件残留代际相同。
        assert!(!state.stage_or_queue_message(MessageSpec::confirm("确认", "继续?"), None));
        assert_eq!(state.message_generation, 3);
    }

    #[test]
    fn should_keep_message_confirm_when_closing_non_message_layer_above_it() {
        let mut state = DialogUiState::new();
        let intent = Rc::new(Cell::new(false));
        let flag = Rc::clone(&intent);
        assert!(!state.stage_or_queue_message(
            MessageSpec::confirm("确认", "确定吗?"),
            Some(Box::new(move |_| flag.set(true)))
        ));
        state.stack.push(DialogLayer::Message);
        state.stack.push(DialogLayer::SupForm);

        // 关闭压在消息层上方的表单层：不触碰消息层的挂起回调。
        assert!(matches!(state.close_top(), CloseTopOutcome::NonMessage));
        assert_eq!(state.stack.top(), Some(DialogLayer::Message));
        assert_eq!(
            Rc::strong_count(&intent),
            2,
            "非消息层关闭不得清空消息确认回调"
        );
        assert!(state.pending_confirm.is_some());

        // 消息层存在期间再打开消息：不会叠加第二个消息层，只入队等待。
        assert!(state.stage_or_queue_message(MessageSpec::warning("注意", "排队"), None));
        assert_eq!(state.stack.top(), Some(DialogLayer::Message));
        assert_eq!(state.queued_messages.len(), 1);
        assert_eq!(Rc::strong_count(&intent), 2);
        assert!(state.pending_confirm.is_some());
    }

    #[test]
    fn should_report_empty_when_closing_empty_dialog_stack() {
        let mut state = DialogUiState::new();
        assert!(matches!(state.close_top(), CloseTopOutcome::Empty));
        assert!(state.stack.top().is_none());
    }
}
