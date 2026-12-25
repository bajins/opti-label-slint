//! 许可证激活页：机器指纹展示与复制、授权文件导入、进入试用。
//!
//! 页面状态（指纹、状态文案、试用可用性）在进入页面时一次性计算并写入 Slint 属性；
//! 导入授权文件成功或进入试用后，交由启动控制器重新判定数据库是否就绪并路由。

use std::rc::Rc;
use std::time::Duration;

use slint::{ComponentHandle, Timer};

use super::{PAGE_LICENSE, StartupController, refresh_startup_countdown};

/// 绑定许可证激活页的全部界面回调。
///
/// 形参 `controller`：启动流控制器，提供上下文与窗口弱引用。
pub fn bind(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };

    {
        let controller = Rc::clone(controller);
        window.on_copy_fingerprint(move || copy_fingerprint(&controller));
    }

    {
        let controller = Rc::clone(controller);
        window.on_import_license(move || import_license(&controller));
    }

    {
        let controller = Rc::clone(controller);
        window.on_enter_trial(move || {
            // 按钮在不可试用时禁用；这里再次确认，防止程序化触发。
            if controller.context.license.is_trial_active() {
                controller.continue_after_license(true);
            }
        });
    }
}

/// 进入许可证激活页并刷新指纹、状态文案与试用按钮状态。
///
/// 形参 `controller`：启动流控制器。
pub fn show(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let license = &controller.context.license;

    // 状态文案先按调用 is_trial_active 之前的状态计算：源实现在读取回拨标记与授权到期
    // 时间之后才调用 is_trial_active，保证状态文案不被本次调用刚置位的回拨标记影响。
    let rollback_before_trial = license.is_clock_rollback_detected();
    let expiry = license.get_license_expiry();
    let status_text = if rollback_before_trial {
        "检测到系统时间异常，试用不可用，请激活许可证"
    } else if expiry.is_some() {
        "授权已到期，请导入新的授权文件以继续使用"
    } else {
        "试用期已过期，请激活许可证"
    };

    // is_trial_active 可能记录首次安装时间并置位粘性回拨标记；试用按钮与状态可见性
    // 使用调用后的状态，确保首次发现回拨时立即显示提示。
    let trial_active = license.is_trial_active();
    let rollback_after_trial = license.is_clock_rollback_detected();

    window.set_license_fingerprint(controller.context.fingerprint.clone().into());
    window.set_license_copied(false);
    window.set_license_status_text(status_text.into());
    window.set_license_status_visible(rollback_after_trial || !trial_active || expiry.is_some());
    window.set_license_trial_enabled(trial_active);
    window.set_license_error_text("".into());
    window.set_page(PAGE_LICENSE);
    // 状态文案已按调用 is_trial_active 之前的状态写入，此时再刷新倒计时，
    // 确保回拨标记不会反过来改变页面文案分支。
    refresh_startup_countdown(controller);
}

/// 复制机器指纹到系统剪贴板，并在 1.5 秒内显示「已复制」。
///
/// 形参 `controller`：启动流控制器。
fn copy_fingerprint(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let copied = arboard::Clipboard::new()
        .and_then(|mut clipboard| clipboard.set_text(controller.context.fingerprint.clone()))
        .is_ok();
    if !copied {
        return;
    }
    window.set_license_copied(true);
    let weak = window.as_weak();
    Timer::single_shot(Duration::from_millis(1500), move || {
        if let Some(window) = weak.upgrade() {
            window.set_license_copied(false);
        }
    });
}

/// 打开授权文件选择器，读取并激活授权；成功后按数据库状态继续启动。
///
/// 形参 `controller`：启动流控制器。
fn import_license(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let mut dialog = rfd::FileDialog::new().add_filter("授权文件", &["lic"]);
    if let Ok(directory) = std::env::current_dir() {
        dialog = dialog.set_directory(directory);
    }
    let Some(path) = dialog.pick_file() else {
        return;
    };

    match std::fs::read_to_string(&path) {
        Ok(content) => {
            if controller.context.license.activate_license(&content) {
                window.set_license_error_text("".into());
                controller.continue_after_license(false);
            } else {
                window.set_license_error_text("授权文件无效或已过期".into());
            }
        }
        Err(error) => {
            window.set_license_error_text(format!("读取授权文件失败: {error}").into());
        }
    }
}
