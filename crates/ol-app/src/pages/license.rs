//! 许可证激活页：机器指纹展示与复制、授权文件导入、进入试用。
//!
//! 页面状态（指纹、状态文案、试用可用性）在进入页面时计算并写入 Slint 属性，页面可见
//! 期间每秒以同一计算刷新状态与试用按钮；导入授权文件成功或进入试用后，交由启动控制器
//! 重新判定数据库是否就绪并路由。

use std::rc::Rc;
use std::time::Duration;

use ol_core::license_service::LicenseValidator;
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

/// 许可证页状态快照：由授权校验器实时计算，供进入页面与每秒刷新共用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LicensePageState {
    /// 状态提示文案；仅在 `status_visible` 为真时展示。
    pub status_text: &'static str,
    /// 是否展示状态提示。
    pub status_visible: bool,
    /// 「进入试用」是否可用。
    pub trial_enabled: bool,
}

/// 计算许可证页状态文案、可见性与试用按钮可用性。
///
/// 形参 `license`：授权校验器。
///
/// 状态文案先按调用 `is_trial_active` 之前的状态计算，与源实现顺序一致：首次发现时间
/// 回拨时先显示「试用期已过期」，下一次刷新再切换为回拨提示；`is_trial_active` 可能
/// 记录首次安装时间并置位粘性回拨标记，按钮与可见性使用调用后的状态。
pub(crate) fn license_page_state(license: &LicenseValidator) -> LicensePageState {
    let rollback_before_trial = license.is_clock_rollback_detected();
    let expiry = license.get_license_expiry();
    let status_text = if rollback_before_trial {
        "检测到系统时间异常，试用不可用，请激活许可证"
    } else if expiry.is_some() {
        "授权已到期，请导入新的授权文件以继续使用"
    } else {
        "试用期已过期，请激活许可证"
    };
    let trial_enabled = license.is_trial_active();
    let rollback_after_trial = license.is_clock_rollback_detected();
    LicensePageState {
        status_text,
        status_visible: rollback_after_trial || !trial_enabled || expiry.is_some(),
        trial_enabled,
    }
}

/// 刷新许可证页状态文案、可见性与试用按钮：页面可见期间每秒调用。
///
/// 形参 `controller`：启动流控制器。
pub(crate) fn refresh_state(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let state = license_page_state(&controller.context.license);
    window.set_license_status_text(state.status_text.into());
    window.set_license_status_visible(state.status_visible);
    window.set_license_trial_enabled(state.trial_enabled);
}

/// 进入许可证激活页并刷新指纹、状态文案与试用按钮状态。
///
/// 形参 `controller`：启动流控制器。
pub fn show(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };

    window.set_license_fingerprint(controller.context.fingerprint.clone().into());
    window.set_license_copied(false);
    window.set_license_error_text("".into());
    window.set_page(PAGE_LICENSE);
    // 页面状态与标题栏倒计时统一走每秒刷新路径（F2）；状态文案在 is_trial_active
    // 调用前计算，与源实现顺序一致。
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

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};

    use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, TimeZone, Utc};
    use ol_core::crypto::b64_encode;
    use ol_core::dbpass::DbPassStore;
    use ol_core::license::generate_license;
    use ol_core::license_service::{Clock, LicenseValidator, TrialStore};
    use rand::SeedableRng;
    use rand::rngs::StdRng;
    use rsa::PrivateKey;
    use rsa::pkcs8::{EncodePrivateKey, EncodePublicKey};

    use super::license_page_state;

    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// 创建本测试独占的临时目录。
    fn temp_dir() -> PathBuf {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("ol-app-license-{}-{sequence}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 构造本地日期时间。
    fn dt(year: i32, month: u32, day: u32, hour: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(year, month, day)
            .and_then(|date| date.and_hms_opt(hour, 0, 0))
            .expect("测试日期字面量应合法")
    }

    /// 固定时钟：本地与 UTC 使用同一时刻。
    struct FakeClock {
        /// 当前时间。
        now: NaiveDateTime,
    }

    impl Clock for FakeClock {
        /// 返回固定本地时间。
        fn now_local(&self) -> NaiveDateTime {
            self.now
        }

        /// 返回把固定时间视为 UTC 的时刻。
        fn now_utc(&self) -> DateTime<Utc> {
            Utc.from_utc_datetime(&self.now)
        }
    }

    /// 内存版试用记录存储。
    #[derive(Default)]
    struct MemoryTrialStore {
        /// 键值集合。
        values: Mutex<HashMap<String, String>>,
    }

    impl TrialStore for MemoryTrialStore {
        /// 读取指定键。
        fn get(&self, key: &str) -> Option<String> {
            self.values.lock().unwrap().get(key).cloned()
        }

        /// 写入指定键。
        fn set(&self, key: &str, value: &str) {
            self.values
                .lock()
                .unwrap()
                .insert(key.to_owned(), value.to_owned());
        }
    }

    /// 生成一次 RSA-2048 测试密钥对，返回 PKCS#8 私钥 DER 与公钥 Base64。
    fn test_keypair() -> &'static (Vec<u8>, String) {
        static KEYPAIR: OnceLock<(Vec<u8>, String)> = OnceLock::new();
        KEYPAIR.get_or_init(|| {
            let mut rng = StdRng::seed_from_u64(17);
            let private = PrivateKey::new(&mut rng, 2048).unwrap();
            let private_der = private.to_pkcs8_der().unwrap().as_bytes().to_vec();
            let public_b64 = b64_encode(
                private
                    .to_public_key()
                    .to_public_key_der()
                    .unwrap()
                    .as_bytes(),
            );
            (private_der, public_b64)
        })
    }

    /// 测试机器指纹（六键齐全的 Base64 JSON）。
    fn test_fingerprint() -> String {
        b64_encode(
            concat!(
                r#"{"cpu":"cpu-1","baseboard":"baseboard-1","system":"system-1","#,
                r#""bios":"bios-1","mac":"mac-1","disk":"disk-1"}"#
            )
            .as_bytes(),
        )
    }

    /// 创建注入测试公钥与指纹的校验器。
    ///
    /// 形参 `dir`：授权文件与 `.dbpass` 所在目录；
    /// 形参 `now`：假时钟时间；
    /// 形参 `store`：试用记录存储。
    fn validator(dir: &Path, now: NaiveDateTime, store: Arc<MemoryTrialStore>) -> LicenseValidator {
        LicenseValidator::new_with_pubkey(
            dir.join("license.lic"),
            DbPassStore::new(dir.join(".dbpass")),
            store,
            Arc::new(FakeClock { now }),
            test_keypair().1.clone(),
        )
        .with_fingerprint(test_fingerprint())
    }

    /// 构造首装时间为 `age_days` 天前的校验器。
    ///
    /// 形参 `dir`：测试目录；
    /// 形参 `now`：当前时间；
    /// 形参 `age_days`：首装距今天数。
    fn trial_validator(dir: &Path, now: NaiveDateTime, age_days: i64) -> LicenseValidator {
        let store = Arc::new(MemoryTrialStore::default());
        store.set(
            "first_install_date",
            &(now - Duration::days(age_days))
                .format("%Y-%m-%dT%H:%M:%S")
                .to_string(),
        );
        validator(dir, now, store)
    }

    /// 写入一张剩余 `days` 天的授权（可为负数表示已过期）。
    ///
    /// 形参 `dir`：授权文件目录；
    /// 形参 `now`：当前时间；
    /// 形参 `days`：剩余天数。
    fn write_license(dir: &Path, now: NaiveDateTime, days: i64) {
        let now_utc = Utc.from_utc_datetime(&now);
        let expires = (now_utc + Duration::days(days)).timestamp();
        let content = generate_license(
            &test_fingerprint(),
            1,
            expires,
            now_utc.timestamp() - 86_400,
            None,
            &test_keypair().0,
        )
        .unwrap();
        fs::write(dir.join("license.lic"), content).unwrap();
    }

    #[test]
    fn should_report_active_trial_without_status() {
        let dir = temp_dir();
        let now = dt(2026, 12, 21, 10);
        let license = trial_validator(&dir, now, 1);

        let state = license_page_state(&license);
        assert!(state.trial_enabled, "试用中按钮应可用");
        assert!(!state.status_visible, "试用中不展示状态提示");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn should_report_expired_trial_and_disable_trial_button() {
        let dir = temp_dir();
        let now = dt(2026, 12, 21, 10);
        let license = trial_validator(&dir, now, 31);

        let state = license_page_state(&license);
        assert!(!state.trial_enabled, "试用已过期时按钮必须禁用");
        assert!(state.status_visible);
        assert_eq!(state.status_text, "试用期已过期，请激活许可证");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn should_report_expired_license_status() {
        let dir = temp_dir();
        let now = dt(2026, 12, 21, 10);
        // 授权文件存在但已过期：状态文案区分「授权已到期」与「试用期已过期」。
        write_license(&dir, now, -1);
        let license = trial_validator(&dir, now, 31);

        let state = license_page_state(&license);
        assert!(state.status_visible);
        assert_eq!(
            state.status_text,
            "授权已到期，请导入新的授权文件以继续使用"
        );
        assert!(!state.trial_enabled);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn should_switch_to_rollback_status_after_detecting_clock_rollback() {
        let dir = temp_dir();
        let now = dt(2026, 12, 21, 10);
        let store = Arc::new(MemoryTrialStore::default());
        store.set(
            "first_install_date",
            &(now - Duration::days(1))
                .format("%Y-%m-%dT%H:%M:%S")
                .to_string(),
        );
        // 上次启动时间晚于当前时间：is_trial_active 将置位粘性回拨标记。
        store.set(
            "last_boot_time",
            &(now + Duration::hours(1))
                .format("%Y-%m-%dT%H:%M:%S")
                .to_string(),
        );
        let license = validator(&dir, now, store);

        // 首次计算按调用前状态输出通用过期文案，调用后回拨标记生效。
        let first = license_page_state(&license);
        assert_eq!(first.status_text, "试用期已过期，请激活许可证");
        assert!(first.status_visible);
        assert!(!first.trial_enabled);
        // 下一次每秒刷新切换为回拨提示。
        let second = license_page_state(&license);
        assert_eq!(
            second.status_text,
            "检测到系统时间异常，试用不可用，请激活许可证"
        );

        fs::remove_dir_all(&dir).unwrap();
    }
}
