//! 关闭流程的纯逻辑判定。
//!
//! 把「关闭来源 + 已配置的关闭行为」映射为界面应执行的动作，与 Slint 界面解耦，
//! 便于用单元测试固化关闭行为矩阵；界面层只负责按判定结果展示弹窗或执行退出。

use ol_core::model::CloseAction;

/// 触发关闭判定的来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseInput {
    /// 启动期页面（加载、许可证激活、数据库配置、登录、开发者验证、启动错误）；此时关闭窗口即退出程序。
    StartupPage,
    /// 主界面中用户主动关闭窗口。
    MainWindow,
    /// 隐藏到托盘的操作失败，需要回退到退出确认。
    HideFailed,
}

/// 关闭流程应执行的动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseDecision {
    /// 直接退出进程，无需确认。
    ExitDirect,
    /// 关闭行为尚未配置，弹出一次选择弹窗。
    AskOnce,
    /// 按已配置的行为隐藏到系统托盘。
    HideToTray,
    /// 弹出危险确认弹窗，确认后再退出。
    ConfirmExit,
    /// 用户取消关闭，保持窗口现状。
    Cancel,
}

/// 计算关闭流程应执行的动作。
///
/// - `input`：本次关闭的来源；
/// - `action`：已配置的关闭行为，`None` 表示尚未配置（首次关闭需要询问）。
///
/// 启动期页面始终直接退出；主界面按已配置行为执行，未配置时询问用户；
/// 隐藏到托盘失败时回退为退出确认。
pub fn decide_close(input: CloseInput, action: Option<CloseAction>) -> CloseDecision {
    match input {
        CloseInput::StartupPage => CloseDecision::ExitDirect,
        // 隐藏失败时不能再尝试隐藏，统一走退出确认，避免窗口无响应。
        CloseInput::HideFailed => CloseDecision::ConfirmExit,
        CloseInput::MainWindow => match action {
            None => CloseDecision::AskOnce,
            Some(CloseAction::HideToTray) => CloseDecision::HideToTray,
            Some(CloseAction::Exit) => CloseDecision::ConfirmExit,
        },
    }
}

/// 计算关闭流程应执行的动作，并把系统托盘可用性纳入判定。
///
/// - `input`：本次关闭的来源；
/// - `action`：已配置的关闭行为，`None` 表示尚未配置；
/// - `tray_available`：系统托盘是否安装成功。托盘不可用时「最小化到托盘」会把
///   窗口隐藏后无法恢复，必须按源项目「隐藏失败」语义回退为退出确认。
pub fn decide_close_with_tray(
    input: CloseInput,
    action: Option<CloseAction>,
    tray_available: bool,
) -> CloseDecision {
    let decision = decide_close(input, action);
    if decision == CloseDecision::HideToTray && !tray_available {
        CloseDecision::ConfirmExit
    } else {
        decision
    }
}

#[cfg(test)]
mod tests {
    use super::{CloseDecision, CloseInput, decide_close, decide_close_with_tray};
    use ol_core::model::CloseAction;

    #[test]
    fn should_exit_directly_on_startup_pages() {
        assert_eq!(
            decide_close(CloseInput::StartupPage, None),
            CloseDecision::ExitDirect
        );
        assert_eq!(
            decide_close(CloseInput::StartupPage, Some(CloseAction::HideToTray)),
            CloseDecision::ExitDirect
        );
        assert_eq!(
            decide_close(CloseInput::StartupPage, Some(CloseAction::Exit)),
            CloseDecision::ExitDirect
        );
    }

    #[test]
    fn should_ask_once_when_action_unset() {
        assert_eq!(
            decide_close(CloseInput::MainWindow, None),
            CloseDecision::AskOnce
        );
    }

    #[test]
    fn should_follow_configured_action() {
        assert_eq!(
            decide_close(CloseInput::MainWindow, Some(CloseAction::HideToTray)),
            CloseDecision::HideToTray
        );
        assert_eq!(
            decide_close(CloseInput::MainWindow, Some(CloseAction::Exit)),
            CloseDecision::ConfirmExit
        );
    }

    #[test]
    fn should_confirm_exit_when_hide_failed() {
        assert_eq!(
            decide_close(CloseInput::HideFailed, None),
            CloseDecision::ConfirmExit
        );
        assert_eq!(
            decide_close(CloseInput::HideFailed, Some(CloseAction::HideToTray)),
            CloseDecision::ConfirmExit
        );
        assert_eq!(
            decide_close(CloseInput::HideFailed, Some(CloseAction::Exit)),
            CloseDecision::ConfirmExit
        );
    }

    #[test]
    fn should_confirm_exit_when_hide_to_tray_without_tray() {
        assert_eq!(
            decide_close_with_tray(CloseInput::MainWindow, Some(CloseAction::HideToTray), false),
            CloseDecision::ConfirmExit
        );
        assert_eq!(
            decide_close_with_tray(CloseInput::MainWindow, Some(CloseAction::HideToTray), true),
            CloseDecision::HideToTray
        );
    }

    #[test]
    fn should_keep_other_decisions_independent_of_tray() {
        for tray_available in [false, true] {
            assert_eq!(
                decide_close_with_tray(CloseInput::StartupPage, None, tray_available),
                CloseDecision::ExitDirect
            );
            assert_eq!(
                decide_close_with_tray(CloseInput::MainWindow, None, tray_available),
                CloseDecision::AskOnce
            );
            assert_eq!(
                decide_close_with_tray(
                    CloseInput::MainWindow,
                    Some(CloseAction::Exit),
                    tray_available
                ),
                CloseDecision::ConfirmExit
            );
            assert_eq!(
                decide_close_with_tray(CloseInput::HideFailed, None, tray_available),
                CloseDecision::ConfirmExit
            );
        }
    }
}
