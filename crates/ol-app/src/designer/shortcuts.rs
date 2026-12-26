//! 设计器键盘快捷键映射：把纯枚举按键事件解释为编辑动作。
//!
//! 核心逻辑：对齐源 `DesignerShortcuts`——平台快捷键修饰键 + Z/Y 撤销重做、+C/V 复制粘贴、
//! +D 原位复制，Delete 删除、Esc 取消选中、方向键微移（普通 1mm、Shift 加速 5mm）；
//! 焦点位于文本输入控件时全部让位，保留控件原生按键语义。源以 JavaFX `SCENE` 过滤器在
//! 设计器外壳上消费事件，本模块只做「事件 → 动作」的纯映射，不依赖 Slint 事件类型。
//!
//! 设计意图：快捷键表是设计器唯一的按键事实源，UI 层仅负责把 Slint 按键桥接为
//! [`KeyEvent`] 并按 [`ShortcutAction`] 调用上下文；平台差异收敛在
//! [`KeyEvent::shortcut`]（Windows/Linux 为 Ctrl，macOS 为 Command）。

use super::commands::{AlignAction, ZOrderAction};

/// 方向键普通步长（毫米）。
pub const STEP_MM: i32 = 1;
/// 方向键 Shift 加速步长（毫米）。
pub const SHIFT_STEP_MM: i32 = 5;

/// 快捷键涉及的物理按键。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutKey {
    /// 字母 Z（撤销）。
    Z,
    /// 字母 Y（重做）。
    Y,
    /// 字母 C（复制）。
    C,
    /// 字母 V（粘贴）。
    V,
    /// 字母 D（原位复制）。
    D,
    /// Delete 键（删除选中组件）。
    Delete,
    /// Escape 键（取消选中/取消手势由画布先行处理）。
    Escape,
    /// 左方向键。
    Left,
    /// 右方向键。
    Right,
    /// 上方向键。
    Up,
    /// 下方向键。
    Down,
}

/// 纯枚举按键事件（与 Slint/JavaFX 解耦）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEvent {
    /// 物理按键。
    pub code: ShortcutKey,
    /// 平台快捷键修饰键是否按下（Windows/Linux 为 Ctrl，macOS 为 Command）。
    pub shortcut: bool,
    /// Shift 是否按下（方向键加速）。
    pub shift: bool,
    /// Alt/Option 是否按下（按下时组合键不匹配，保留系统菜单语义）。
    pub alt: bool,
}

/// 快捷键动作：由 UI 映射到上下文命令。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutAction {
    /// 撤销一步。
    Undo,
    /// 重做一步。
    Redo,
    /// 复制选中组件到剪贴板。
    Copy,
    /// 粘贴剪贴板内容。
    Paste,
    /// 原位复制选中组件。
    Duplicate,
    /// 删除选中组件。
    Delete,
    /// 取消选中（画布手势取消由交互状态机优先处理）。
    Escape,
    /// 按毫米增量微移选中组件。
    Nudge(i32, i32),
    /// 批量对齐或统一尺寸（源快捷键表无绑定，供工具栏/菜单共享动作枚举）。
    Align(AlignAction),
    /// 调整绘制层级（源快捷键表无绑定，供工具栏/菜单共享动作枚举）。
    ZOrder(ZOrderAction),
}

/// 把按键事件映射为快捷键动作。
///
/// 平台快捷键组合（Z/Y/C/V/D）要求快捷键修饰键按下、Shift 与 Alt 均未按下（与源
/// `KeyCodeCombination` 的精确修饰键匹配一致）；Delete/Escape 按物理键匹配，忽略修饰键；
/// 方向键按 Shift 选择 1mm/5mm 步长，其余修饰键不影响（与源实现一致）。文本输入焦点时
/// 整体返回 `None`，让控件保留 Ctrl+Z、方向键等原生编辑语义。
///
/// 形参 `event`：纯枚举按键事件；
/// 形参 `focused_is_text_input`：当前焦点是否位于文本输入控件（含下拉框编辑区）。
pub fn map_shortcut(event: KeyEvent, focused_is_text_input: bool) -> Option<ShortcutAction> {
    if focused_is_text_input {
        return None;
    }
    if event.shortcut && !event.shift && !event.alt {
        match event.code {
            ShortcutKey::Z => return Some(ShortcutAction::Undo),
            ShortcutKey::Y => return Some(ShortcutAction::Redo),
            ShortcutKey::C => return Some(ShortcutAction::Copy),
            ShortcutKey::V => return Some(ShortcutAction::Paste),
            ShortcutKey::D => return Some(ShortcutAction::Duplicate),
            _ => {}
        }
    }
    let step = if event.shift { SHIFT_STEP_MM } else { STEP_MM };
    match event.code {
        ShortcutKey::Delete => Some(ShortcutAction::Delete),
        ShortcutKey::Escape => Some(ShortcutAction::Escape),
        ShortcutKey::Left => Some(ShortcutAction::Nudge(-step, 0)),
        ShortcutKey::Right => Some(ShortcutAction::Nudge(step, 0)),
        ShortcutKey::Up => Some(ShortcutAction::Nudge(0, -step)),
        ShortcutKey::Down => Some(ShortcutAction::Nudge(0, step)),
        ShortcutKey::Z | ShortcutKey::Y | ShortcutKey::C | ShortcutKey::V | ShortcutKey::D => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{KeyEvent, SHIFT_STEP_MM, STEP_MM, ShortcutAction, ShortcutKey, map_shortcut};

    /// 构造按键事件。
    ///
    /// 形参 `code`：物理按键；
    /// 形参 `shortcut`：平台快捷键修饰键；
    /// 形参 `shift`：Shift；
    /// 形参 `alt`：Alt。
    fn key(code: ShortcutKey, shortcut: bool, shift: bool, alt: bool) -> KeyEvent {
        KeyEvent {
            code,
            shortcut,
            shift,
            alt,
        }
    }

    #[test]
    fn should_expose_source_steps() {
        assert_eq!(STEP_MM, 1);
        assert_eq!(SHIFT_STEP_MM, 5);
    }

    #[test]
    fn should_map_platform_shortcut_combinations() {
        let cases = [
            (ShortcutKey::Z, ShortcutAction::Undo),
            (ShortcutKey::Y, ShortcutAction::Redo),
            (ShortcutKey::C, ShortcutAction::Copy),
            (ShortcutKey::V, ShortcutAction::Paste),
            (ShortcutKey::D, ShortcutAction::Duplicate),
        ];
        for (code, expected) in cases {
            assert_eq!(
                map_shortcut(key(code, true, false, false), false),
                Some(expected),
                "code={code:?}"
            );
        }
    }

    #[test]
    fn should_reject_shortcut_with_shift_or_alt() {
        // 源 KeyCodeCombination 精确匹配修饰键：Ctrl+Shift+Z、Ctrl+Alt+Z 都不是撤销。
        for (code, shift, alt) in [
            (ShortcutKey::Z, true, false),
            (ShortcutKey::Z, false, true),
            (ShortcutKey::Y, true, false),
            (ShortcutKey::C, true, false),
            (ShortcutKey::V, false, true),
            (ShortcutKey::D, true, true),
        ] {
            assert_eq!(map_shortcut(key(code, true, shift, alt), false), None);
        }
    }

    #[test]
    fn should_ignore_letters_without_shortcut_modifier() {
        for code in [
            ShortcutKey::Z,
            ShortcutKey::Y,
            ShortcutKey::C,
            ShortcutKey::V,
            ShortcutKey::D,
        ] {
            assert_eq!(map_shortcut(key(code, false, false, false), false), None);
        }
    }

    #[test]
    fn should_map_delete_and_escape_by_key_code_only() {
        // 源按物理键匹配，不检查修饰键：Ctrl+Delete 仍是删除。
        for shortcut in [false, true] {
            assert_eq!(
                map_shortcut(key(ShortcutKey::Delete, shortcut, false, false), false),
                Some(ShortcutAction::Delete)
            );
            assert_eq!(
                map_shortcut(key(ShortcutKey::Escape, shortcut, true, true), false),
                Some(ShortcutAction::Escape)
            );
        }
    }

    #[test]
    fn should_nudge_with_1mm_or_5mm_step() {
        let cases = [
            (ShortcutKey::Left, -1, 0, -5, 0),
            (ShortcutKey::Right, 1, 0, 5, 0),
            (ShortcutKey::Up, 0, -1, 0, -5),
            (ShortcutKey::Down, 0, 1, 0, 5),
        ];
        for (code, dx, dy, shift_dx, shift_dy) in cases {
            assert_eq!(
                map_shortcut(key(code, false, false, false), false),
                Some(ShortcutAction::Nudge(dx, dy)),
                "code={code:?} 普通步长"
            );
            assert_eq!(
                map_shortcut(key(code, false, true, false), false),
                Some(ShortcutAction::Nudge(shift_dx, shift_dy)),
                "code={code:?} Shift 加速"
            );
        }
    }

    #[test]
    fn should_nudge_arrows_even_with_extra_modifiers() {
        // 源 isArrow 分支不检查修饰键：Ctrl+左键仍是 1mm 微移。
        assert_eq!(
            map_shortcut(key(ShortcutKey::Left, true, false, false), false),
            Some(ShortcutAction::Nudge(-1, 0))
        );
        assert_eq!(
            map_shortcut(key(ShortcutKey::Down, false, true, true), false),
            Some(ShortcutAction::Nudge(0, 5))
        );
    }

    #[test]
    fn should_yield_when_text_input_focused() {
        for code in [
            ShortcutKey::Z,
            ShortcutKey::Y,
            ShortcutKey::C,
            ShortcutKey::V,
            ShortcutKey::D,
            ShortcutKey::Delete,
            ShortcutKey::Escape,
            ShortcutKey::Left,
            ShortcutKey::Right,
            ShortcutKey::Up,
            ShortcutKey::Down,
        ] {
            assert_eq!(
                map_shortcut(key(code, true, true, false), true),
                None,
                "文本输入焦点应整体让位：code={code:?}"
            );
        }
    }
}
