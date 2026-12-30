//! 开发者验证页的纯逻辑：从分散密钥派生固定长度的开发者密码并验证输入。

use std::rc::Rc;

use ol_core::crypto::derive_key_hex;

use super::{PAGE_DEVELOPER, StartupController, login};
use crate::context;

/// 开发者密码长度（字符数）。
const DEVELOPER_PASSWORD_LEN: usize = 8;

/// 返回开发者密码：分散密钥 SHA-256 十六进制文本的前 8 个字符。
pub fn developer_password() -> String {
    // `derive_key_hex()` 固定输出 64 位十六进制文本，截取前 8 位不会越界。
    derive_key_hex()
        .chars()
        .take(DEVELOPER_PASSWORD_LEN)
        .collect()
}

/// 校验开发者密码输入。
///
/// 形参 `input`：用户在开发者验证页输入的密码。
pub fn verify_developer_password(input: &str) -> bool {
    input == developer_password()
}

/// 绑定开发者验证页的提交与返回回调。
///
/// 形参 `controller`：启动流控制器。
pub fn bind(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };

    {
        let controller = Rc::clone(controller);
        window.on_submit_developer(move || submit(&controller));
    }

    {
        let controller = Rc::clone(controller);
        window.on_back_to_login(move || login::show_preserving_inputs(&controller));
    }
}

/// 进入开发者验证页：清空密码、错误与已展示的连接信息。
///
/// 形参 `controller`：启动流控制器。
pub fn show(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    window.set_developer_password("".into());
    window.set_developer_error_text("".into());
    window.set_developer_verified(false);
    window.set_developer_db_name("".into());
    window.set_developer_db_user("".into());
    window.set_developer_db_password("".into());
    window.set_developer_file_password("".into());
    window.set_developer_db_path("".into());
    window.set_page(PAGE_DEVELOPER);
}

/// 验证开发者密码；通过后展示解密后的数据库连接信息。
///
/// 形参 `controller`：启动流控制器。
fn submit(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let input = window.get_developer_password().to_string();
    if input.is_empty() {
        window.set_developer_error_text("请输入密码".into());
        return;
    }
    if !verify_developer_password(&input) {
        window.set_developer_error_text("密码错误".into());
        window.set_developer_password("".into());
        return;
    }

    let missing = "未设置".to_owned();
    let config = context::db_pass_config(&controller.context);
    let (db_name, db_user, db_password, file_password) = match config {
        Some(config) => (
            config.db_name,
            config.db_user,
            config.db_password,
            config.file_password,
        ),
        None => (
            missing.clone(),
            missing.clone(),
            missing.clone(),
            missing.clone(),
        ),
    };
    let db_path = context::database_path(&controller.context)
        .map_or_else(|| missing.clone(), |path| path.display().to_string());

    window.set_developer_db_name(db_name.into());
    window.set_developer_db_user(db_user.into());
    window.set_developer_db_password(db_password.into());
    window.set_developer_file_password(file_password.into());
    window.set_developer_db_path(db_path.into());
    window.set_developer_error_text("".into());
    window.set_developer_verified(true);
}

#[cfg(test)]
mod tests {
    use super::{developer_password, verify_developer_password};

    #[test]
    fn should_derive_eight_character_password() {
        assert_eq!(developer_password().len(), 8);
    }

    #[test]
    fn should_verify_developer_password() {
        let password = developer_password();
        assert!(verify_developer_password(&password));
        assert!(!verify_developer_password(&format!("{password}x")));
        assert!(!verify_developer_password(""));
    }

    /// 开发者页必须只有一个整页焦点域：右上返回按钮与表单控件同处其中，
    /// Tab/Backtab 在两个状态的完整控件环内首尾回绕，不得自锁或逃逸到标题栏。
    #[test]
    fn should_keep_developer_page_in_single_focus_trap_cycle() {
        let source = include_str!("../../ui/pages/developer.slint").replace("\r\n", "\n");
        // 只有一个 FocusScope（整页），状态分支不再各自捕获按键。
        assert_eq!(source.matches("FocusScope {").count(), 1);
        assert!(!source.contains("if root.verified : FocusScope"));
        assert!(!source.contains("if !root.verified : FocusScope"));
        let scope = source.find("FocusScope {").expect("整页焦点域缺失");
        let back = source
            .find("back-button := IconButton")
            .expect("返回按钮缺失");
        assert!(back > scope, "返回按钮必须位于整页焦点域内");
        // 两种状态区块常驻组件树（visible 切换），整页焦点域才能统一引用其控件 id。
        assert!(source.contains("visible: root.verified;"));
        assert!(source.contains("visible: !root.verified;"));
        assert!(source.contains("property <bool> verified-state: root.verified;"));
        assert!(source.contains("changed verified-state => {"));
        // Esc 在焦点域顶层处理（含返回按钮聚焦时），先于 Tab 分支。
        let escape = source
            .find("if (event.text == Key.Escape) {")
            .expect("Esc 分支缺失");
        let tab = source
            .find("if (event.text == Key.Tab || event.text == Key.Backtab) {")
            .expect("Tab 分支缺失");
        assert!(escape > scope && escape < tab);
        assert!(source[escape..escape + 120].contains("root.back();"));
        // 验证态正向：密码 → 验证 → 返回箭头 → 密码。
        for needle in [
            "} else if (password-input.has-focus) {\n                    verify-button.take-focus();",
            "} else if (verify-button.has-focus) {\n                    back-button.take-focus();",
            "} else {\n                    password-input.take-focus();",
        ] {
            assert!(source.contains(needle), "验证态 Tab 环缺少：{needle}");
        }
        // 验证态反向：验证 → 密码；返回箭头 → 验证；密码 → 返回箭头（回绕）。
        for needle in [
            "if (verify-button.has-focus) {\n                        password-input.take-focus();",
            "} else if (back-button.has-focus) {\n                        verify-button.take-focus();",
            "} else {\n                        back-button.take-focus();",
        ] {
            assert!(source.contains(needle), "验证态 Shift+Tab 环缺少：{needle}");
        }
        // 已通过态：返回登录与返回箭头互为首尾。
        for needle in [
            "if (return-button.has-focus) {\n                            back-button.take-focus();",
            "} else if (back-button.has-focus) {\n                            return-button.take-focus();",
        ] {
            assert!(source.contains(needle), "已通过态焦点环缺少：{needle}");
        }
        // 旧实现的自锁分支必须不复存在。
        assert!(!source.contains("if backwards && password-input.has-focus"));
        assert!(!source.contains("if !backwards && back-button.has-focus"));
        assert!(!source.contains("if backwards && back-button.has-focus"));
    }
}
