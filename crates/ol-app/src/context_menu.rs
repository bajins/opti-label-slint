//! 右键菜单状态机：管理菜单开关、选中项、键盘移动与激活。
//!
//! 状态与 Slint 的 `PopupMenu` 组件一一对应：键盘上下移动跳过禁用项并在首尾
//! 循环，激活仅对可用项生效并关闭菜单。

#![allow(dead_code)] // 生产路径由任务 11/19 接入，接入后必须移除本临时 allow。

/// 右键菜单项：文案与是否可用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuItem {
    /// 菜单项文案。
    pub label: String,
    /// 是否可选中/激活；禁用项在键盘导航中被跳过。
    pub enabled: bool,
}

/// 右键菜单状态。
#[derive(Debug, Clone, PartialEq)]
pub struct ContextMenuState {
    /// 菜单是否打开。
    pub open: bool,
    /// 菜单项列表。
    pub items: Vec<MenuItem>,
    /// 当前选中项下标。
    pub selected: Option<usize>,
    /// 菜单打开的横坐标（逻辑像素）。
    pub x: f32,
    /// 菜单打开的纵坐标（逻辑像素）。
    pub y: f32,
}

impl ContextMenuState {
    /// 返回关闭状态的菜单。
    pub fn closed() -> Self {
        Self {
            open: false,
            items: Vec::new(),
            selected: None,
            x: 0.0,
            y: 0.0,
        }
    }

    /// 打开菜单并默认选中首个可用项。
    ///
    /// 形参 `items`：菜单项列表；
    /// 形参 `x`：打开位置横坐标；
    /// 形参 `y`：打开位置纵坐标。
    pub fn open(items: Vec<MenuItem>, x: f32, y: f32) -> Self {
        let selected = items.iter().position(|item| item.enabled);
        Self {
            open: true,
            items,
            selected,
            x,
            y,
        }
    }

    /// 按方向移动选中项，跳过禁用项并在首尾循环。
    ///
    /// 形参 `delta`：移动步数，正数向下、负数向上。
    pub fn move_selection(&mut self, delta: i32) {
        let count = self.items.len();
        if count == 0 || delta == 0 {
            return;
        }
        let count = count as i64;
        let step: i64 = if delta > 0 { 1 } else { -1 };
        // 无选中项时，向下从首项之前开始，向上从末项之后开始。
        let mut cursor = match self.selected {
            Some(index) if (index as i64) < count => index as i64,
            _ => {
                if step > 0 {
                    -1
                } else {
                    count
                }
            }
        };
        for _ in 0..delta.unsigned_abs() {
            let mut found = false;
            for _ in 0..count {
                cursor = (cursor + step).rem_euclid(count);
                if self.items[cursor as usize].enabled {
                    self.selected = Some(cursor as usize);
                    found = true;
                    break;
                }
            }
            if !found {
                return;
            }
        }
    }

    /// 激活当前选中项：仅可用项返回下标并关闭菜单。
    pub fn activate(&mut self) -> Option<usize> {
        let index = self.selected?;
        let enabled = self.items.get(index).is_some_and(|item| item.enabled);
        if !enabled {
            return None;
        }
        self.close();
        Some(index)
    }

    /// 关闭菜单并复位选中状态。
    pub fn close(&mut self) {
        *self = Self::closed();
    }
}

#[cfg(test)]
mod tests {
    use super::{ContextMenuState, MenuItem};

    fn item(label: &str, enabled: bool) -> MenuItem {
        MenuItem {
            label: label.to_owned(),
            enabled,
        }
    }

    #[test]
    fn should_navigate_context_menu_with_keyboard_and_activate() {
        let items = vec![
            item("编辑", false),
            item("复制", true),
            item("复制表名", true),
            item("复制单元格", false),
        ];
        let mut state = ContextMenuState::open(items, 120.0, 80.0);
        assert!(state.open);
        assert_eq!(state.selected, Some(1));
        assert_eq!(state.x, 120.0);
        assert_eq!(state.y, 80.0);

        // 向下跳过禁用项。
        state.move_selection(1);
        assert_eq!(state.selected, Some(2));

        // 末尾继续向下循环到首个可用项。
        state.move_selection(1);
        assert_eq!(state.selected, Some(1));

        // 向上循环到末尾可用项。
        state.move_selection(-1);
        assert_eq!(state.selected, Some(2));

        // 激活可用项返回下标并关闭。
        assert_eq!(state.activate(), Some(2));
        assert!(!state.open);
        assert_eq!(state.selected, None);
    }

    #[test]
    fn should_skip_disabled_and_return_none_when_activating_disabled() {
        let items = vec![item("仅禁用", false), item("可用", true)];
        let mut state = ContextMenuState::open(items, 0.0, 0.0);
        assert_eq!(state.selected, Some(1));
        state.move_selection(1);
        assert_eq!(state.selected, Some(1));

        // 无可用项时选中为空且激活无动作。
        let mut disabled_only = ContextMenuState::open(vec![item("禁用", false)], 1.0, 2.0);
        assert_eq!(disabled_only.selected, None);
        assert_eq!(disabled_only.activate(), None);
        assert!(disabled_only.open);
    }

    #[test]
    fn should_close_context_menu() {
        let items = vec![item("复制", true)];
        let mut state = ContextMenuState::open(items, 10.0, 20.0);
        assert!(state.open);
        assert_eq!(state.selected, Some(0));

        state.close();
        assert!(!state.open);
        assert_eq!(state.selected, None);
        assert_eq!(state, ContextMenuState::closed());
    }
}
