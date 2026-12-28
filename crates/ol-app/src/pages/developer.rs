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
}
