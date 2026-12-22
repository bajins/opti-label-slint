//! 关于弹窗的纯逻辑：授权状态、到期时间、首次启动时间与运行环境展示文案。
//!
//! 设计意图：所有文案拼装与时间格式转换集中于此，Slint 仅按行展示 [`AboutInfo`]；
//! 时间格式与 Java `yyyy-MM-dd HH:mm:ss` 一致，正式授权到期时间由 UTC 转为本地时区显示。

use chrono::{DateTime, FixedOffset, Local, NaiveDateTime, Utc};
use ol_core::config::Config;
use ol_core::license_service::LicenseValidator;

/// 关于弹窗展示数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AboutInfo {
    /// 应用名称。
    pub app_name: String,
    /// 应用版本（带 `v` 前缀）。
    pub version: String,
    /// 操作系统名称与架构。
    pub os: String,
    /// Rust 编译器版本（构建期注入）。
    pub rust_version: String,
    /// 授权状态文案。
    pub license_status: String,
    /// 到期时间文案；无到期记录时为破折号。
    pub expiry: String,
    /// 首次启动时间文案；无记录时为破折号。
    pub first_install: String,
}

/// 判定授权状态文案。
///
/// 判定顺序：检测到时间回拨 → 试用不可用；正式授权有效 → 正式授权；
/// 试用期内 → 试用；否则 → 未激活 / 已过期。
///
/// 形参 `rollback`：是否检测到系统时间回拨；
/// 形参 `valid`：正式授权是否有效；
/// 形参 `trial_active`：试用期是否可用。
pub fn license_status_text(rollback: bool, valid: bool, trial_active: bool) -> &'static str {
    if rollback {
        "检测到系统时间异常，试用不可用"
    } else if valid {
        "正式授权"
    } else if trial_active {
        "试用"
    } else {
        "未激活 / 已过期"
    }
}

/// 返回操作系统展示名称与架构，如 `Windows（x86_64）`。
pub fn os_display_name() -> String {
    let name = match std::env::consts::OS {
        "windows" => "Windows",
        "macos" => "macOS",
        "linux" => "Linux",
        other => other,
    };
    format!("{name}（{}）", std::env::consts::ARCH)
}

/// 把 UTC 时间按指定时区偏移（秒）转换为本地时间文本 `yyyy-MM-dd HH:mm:ss`。
///
/// 形参 `dt`：UTC 时间；
/// 形参 `offset_seconds`：与 UTC 的偏移秒数（如东八区为 8 * 3600）。
pub fn local_text_of_utc(dt: DateTime<Utc>, offset_seconds: i32) -> String {
    match FixedOffset::east_opt(offset_seconds) {
        Some(offset) => format_timestamp(dt.with_timezone(&offset).naive_local()),
        // 偏移超出时区范围（±24h）时退化为 UTC 文本，避免 panic。
        None => format_timestamp(dt.naive_utc()),
    }
}

/// 把本地日期时间格式化为 `yyyy-MM-dd HH:mm:ss`。
///
/// 形参 `dt`：待格式化的本地日期时间。
pub fn format_timestamp(dt: NaiveDateTime) -> String {
    dt.format("%Y-%m-%d %H:%M:%S").to_string()
}

/// 返回首次启动时间文案；无记录时显示破折号 `—`。
///
/// 形参 `value`：首次启动时间。
pub fn first_install_text(value: Option<NaiveDateTime>) -> String {
    value
        .map(format_timestamp)
        .unwrap_or_else(|| "—".to_owned())
}

/// 组装关于弹窗展示数据。
///
/// 形参 `config`：应用配置（读取应用名称与版本）；
/// 形参 `validator`：授权校验器（读取授权/试用状态、到期与首次启动时间）；
/// 形参 `rust_version`：Rust 编译器版本文本（由构建期注入）。
pub fn build_about_info(
    config: &Config,
    validator: &LicenseValidator,
    rust_version: &str,
) -> AboutInfo {
    // 先判定正式授权；仅未正式有效时再探测试用，避免正式授权触发试用记录/回拨判定副作用。
    let valid = validator.is_valid();
    let trial_active = if valid {
        false
    } else {
        validator.is_trial_active()
    };
    let rollback = validator.is_clock_rollback_detected();

    let expiry = if rollback {
        "—".to_owned()
    } else if valid {
        match validator.get_license_expiry() {
            Some(expiry) => {
                // 正式授权到期时间存为 UTC，按系统本地时区在该时刻的偏移换算展示。
                let offset_seconds = expiry.with_timezone(&Local).offset().local_minus_utc();
                local_text_of_utc(expiry, offset_seconds)
            }
            None => "—".to_owned(),
        }
    } else if trial_active {
        validator
            .get_trial_expiry()
            .map(format_timestamp)
            .unwrap_or_else(|| "—".to_owned())
    } else {
        "—".to_owned()
    };

    AboutInfo {
        app_name: config.app.name.clone(),
        version: format!("v{}", config.app.version),
        os: os_display_name(),
        rust_version: rust_version.to_owned(),
        license_status: license_status_text(rollback, valid, trial_active).to_owned(),
        expiry,
        first_install: first_install_text(validator.get_first_install_time()),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};

    use chrono::{DateTime, Duration, Local, NaiveDate, NaiveDateTime, Utc};
    use ol_core::config;
    use ol_core::crypto::b64_encode;
    use ol_core::dbpass::DbPassStore;
    use ol_core::license::generate_license;
    use ol_core::license_service::{Clock, LicenseValidator, TrialStore};
    use rand::SeedableRng;
    use rand::rngs::StdRng;
    use rsa::PrivateKey;
    use rsa::pkcs8::{EncodePrivateKey, EncodePublicKey};

    use super::{
        build_about_info, first_install_text, format_timestamp, license_status_text,
        local_text_of_utc, os_display_name,
    };

    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// 创建本测试独占的临时目录。
    fn temp_dir() -> PathBuf {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("ol-app-about-{}-{sequence}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 删除测试临时目录；失败时重试以等待句柄释放。
    fn remove_temp_dir(dir: &Path) {
        for _ in 0..100 {
            if fs::remove_dir_all(dir).is_ok() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        fs::remove_dir_all(dir).unwrap();
    }

    /// 固定时钟，本地时间与 UTC 使用同一时刻。
    struct FixedClock {
        /// 固定的当前时间。
        now: NaiveDateTime,
    }

    impl Clock for FixedClock {
        fn now_local(&self) -> NaiveDateTime {
            self.now
        }

        fn now_utc(&self) -> DateTime<Utc> {
            DateTime::from_naive_utc_and_offset(self.now, Utc)
        }
    }

    /// 内存版试用记录存储。
    #[derive(Default)]
    struct MemoryTrialStore {
        /// 键值集合。
        values: Mutex<HashMap<String, String>>,
    }

    impl TrialStore for MemoryTrialStore {
        fn get(&self, key: &str) -> Option<String> {
            self.values.lock().unwrap().get(key).cloned()
        }

        fn set(&self, key: &str, value: &str) {
            self.values
                .lock()
                .unwrap()
                .insert(key.to_owned(), value.to_owned());
        }
    }

    /// 构造本地日期时间。
    fn dt(year: i32, month: u32, day: u32, hour: u32, minute: u32, second: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(year, month, day)
            .and_then(|date| date.and_hms_opt(hour, minute, second))
            .expect("测试日期字面量应合法")
    }

    /// 生成一次 RSA-2048 测试密钥对，返回 PKCS#8 私钥 DER 与公钥 Base64。
    fn test_keypair() -> &'static (Vec<u8>, String) {
        static KEYPAIR: OnceLock<(Vec<u8>, String)> = OnceLock::new();
        KEYPAIR.get_or_init(|| {
            let mut rng = StdRng::seed_from_u64(7);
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

    #[test]
    fn should_format_license_status_texts() {
        assert_eq!(
            license_status_text(true, true, true),
            "检测到系统时间异常，试用不可用"
        );
        assert_eq!(license_status_text(false, true, true), "正式授权");
        assert_eq!(license_status_text(false, false, true), "试用");
        assert_eq!(license_status_text(false, false, false), "未激活 / 已过期");
    }

    #[test]
    fn should_format_os_display_name() {
        let os = os_display_name();
        assert!(os.ends_with('）'), "操作系统名称应以全角右括号结尾：{os}");
        assert!(
            os.contains(std::env::consts::ARCH),
            "操作系统名称应包含当前架构 {}：{os}",
            std::env::consts::ARCH
        );
        let prefix_ok = os.starts_with("Windows（")
            || os.starts_with("Linux（")
            || os.starts_with("macOS（")
            || (!cfg!(any(
                target_os = "windows",
                target_os = "linux",
                target_os = "macos"
            )) && os.contains('（'));
        assert!(prefix_ok, "未知的操作系统名称格式：{os}");

        #[cfg(target_os = "windows")]
        assert!(
            os.starts_with("Windows（"),
            "Windows 环境应显示 Windows：{os}"
        );
        #[cfg(target_os = "macos")]
        assert!(os.starts_with("macOS（"), "macOS 环境应显示 macOS：{os}");
        #[cfg(target_os = "linux")]
        assert!(os.starts_with("Linux（"), "Linux 环境应显示 Linux：{os}");
    }

    #[test]
    fn should_format_expiry_and_first_install() {
        let utc = NaiveDate::from_ymd_opt(2026, 12, 31)
            .and_then(|date| date.and_hms_opt(16, 0, 0))
            .map(|naive| DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc))
            .unwrap();
        assert_eq!(local_text_of_utc(utc, 8 * 3600), "2027-01-01 00:00:00");

        let ts = dt(2026, 12, 21, 9, 5, 7);
        assert_eq!(format_timestamp(ts), "2026-12-21 09:05:07");
        assert_eq!(first_install_text(None), "—");
        assert_eq!(first_install_text(Some(ts)), "2026-12-21 09:05:07");
    }

    #[test]
    fn should_build_about_info_with_rust_version() {
        let dir = temp_dir();
        let now = dt(2026, 12, 21, 10, 15, 0);
        let store = Arc::new(MemoryTrialStore::default());
        let validator = LicenseValidator::new_with_pubkey(
            dir.join("license.lic"),
            DbPassStore::new(dir.join(".dbpass")),
            store.clone(),
            Arc::new(FixedClock { now }),
            String::new(),
        )
        .with_fingerprint("test-fingerprint");

        let info = build_about_info(&config::defaults(), &validator, env!("OL_RUSTC_VERSION"));
        assert_eq!(info.app_name, "图码通");
        assert_eq!(info.version, "v1.0.0");
        assert!(!info.rust_version.is_empty());
        assert!(!info.rust_version.contains('\n'));
        assert!(!info.rust_version.contains('\r'));
        assert!(info.os.contains(std::env::consts::ARCH));
        assert_eq!(info.license_status, "试用");
        assert_eq!(info.expiry, format_timestamp(now + Duration::days(30)));
        assert_eq!(info.first_install, format_timestamp(now));
        assert_eq!(
            info.rust_version,
            env!("OL_RUSTC_VERSION"),
            "应原样采用传入的 Rust 版本"
        );

        // 时间回拨：状态优先提示异常，到期时间显示破折号。
        let rollback_dir = temp_dir();
        let rollback_store = Arc::new(MemoryTrialStore::default());
        rollback_store.set("last_boot_time", "2026-12-22T10:15:00");
        let rollback_validator = LicenseValidator::new_with_pubkey(
            rollback_dir.join("license.lic"),
            DbPassStore::new(rollback_dir.join(".dbpass")),
            rollback_store,
            Arc::new(FixedClock { now }),
            String::new(),
        )
        .with_fingerprint("test-fingerprint");
        let rollback_info =
            build_about_info(&config::defaults(), &rollback_validator, "rustc test");
        assert_eq!(
            rollback_info.license_status,
            "检测到系统时间异常，试用不可用"
        );
        assert_eq!(rollback_info.expiry, "—");
        assert_eq!(rollback_info.first_install, "—");
        assert_eq!(rollback_info.rust_version, "rustc test");

        remove_temp_dir(&dir);
        remove_temp_dir(&rollback_dir);
    }

    #[test]
    fn should_skip_trial_probe_for_valid_license_and_format_expiry_in_local_time() {
        let dir = temp_dir();
        let now = dt(2026, 12, 21, 10, 15, 0);
        let (private_der, public_b64) = test_keypair();
        let fingerprint = b64_encode(
            concat!(
                r#"{"cpu":"cpu-1","baseboard":"baseboard-1","system":"system-1","#,
                r#""bios":"bios-1","mac":"mac-1","disk":"disk-1"}"#
            )
            .as_bytes(),
        );
        // 2100-01-01T00:00:00Z，远晚于固定时钟。
        let expires_epoch = 4_102_444_800_i64;
        let license = generate_license(
            &fingerprint,
            1,
            expires_epoch,
            1_700_000_000,
            None,
            private_der.as_slice(),
        )
        .unwrap();
        let store = Arc::new(MemoryTrialStore::default());
        // 若误调用 is_trial_active，会因未来启动时间置位回拨标记并改变授权状态。
        store.set("last_boot_time", "2026-12-22T10:15:00");
        let validator = LicenseValidator::new_with_pubkey(
            dir.join("license.lic"),
            DbPassStore::new(dir.join(".dbpass")),
            store.clone(),
            Arc::new(FixedClock { now }),
            public_b64.clone(),
        )
        .with_fingerprint(fingerprint);
        assert!(validator.activate_license(&license));

        let info = build_about_info(&config::defaults(), &validator, "rustc formal");

        assert_eq!(info.app_name, "图码通");
        assert_eq!(info.version, "v1.0.0");
        assert_eq!(info.license_status, "正式授权");
        let expiry = DateTime::<Utc>::from_timestamp(expires_epoch, 0).unwrap();
        let expected_local = expiry
            .with_timezone(&Local)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        assert_eq!(
            info.expiry, expected_local,
            "正式授权到期时间应由 UTC 转为本地时间"
        );
        assert_eq!(info.first_install, "—", "正式授权不应写入首次启动时间");
        assert_eq!(info.rust_version, "rustc formal");
        assert_eq!(store.get("first_install_date"), None);
        assert_eq!(
            store.get("last_boot_time").as_deref(),
            Some("2026-12-22T10:15:00")
        );
        assert!(!validator.is_clock_rollback_detected());
        assert!(!dir.join(".dbpass").exists());

        remove_temp_dir(&dir);
    }
}
