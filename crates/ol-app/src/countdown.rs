//! 标题栏倒计时：把试用期与授权剩余时间折算为文案与颜色级别。
//!
//! 试用期按本地时间精确到秒显示；授权仅在剩余不超过预警阈值时显示，临近危险阈值
//! 转红。所有判定只读取校验器缓存与授权文件，不修改任何状态，便于每秒刷新。

use chrono::{DateTime, NaiveDateTime, Utc};
use ol_core::license_service::{
    LicenseValidator, format_license_remaining, format_trial_remaining,
};

/// 倒计时颜色级别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CountdownLevel {
    /// 无倒计时。
    None,
    /// 预警（黄色）。
    Warning,
    /// 危险（红色）。
    Danger,
}

impl CountdownLevel {
    /// 返回 Slint 侧使用的级别编号。
    pub fn index(self) -> i32 {
        match self {
            CountdownLevel::None => 0,
            CountdownLevel::Warning => 1,
            CountdownLevel::Danger => 2,
        }
    }
}

/// 标题栏倒计时文案与颜色级别。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CountdownText {
    /// 展示文本。
    pub text: String,
    /// 颜色级别。
    pub level: CountdownLevel,
}

/// 计算标题栏倒计时。
///
/// 形参 `now_local`：当前本地时间；
/// 形参 `now_utc`：当前 UTC 时间；
/// 形参 `license`：授权校验器。
///
/// 试用有效时显示剩余时间（黄色）；授权有效且剩余不超过配置的预警天数（默认 30）时
/// 显示授权倒计时，剩余不超过危险天数（默认 7）转红；试用或授权已过期时显示过期文案；
/// 其余情况返回 `None`。
pub fn header_countdown(
    now_local: NaiveDateTime,
    now_utc: DateTime<Utc>,
    license: &LicenseValidator,
) -> Option<CountdownText> {
    // 试用中：按本地时间精确到秒刷新，始终黄色预警；到期后由下方过期分支转红。
    if !license.is_valid() && license.is_trial_active() {
        let expiry = license.get_trial_expiry()?;
        return Some(CountdownText {
            text: format_trial_remaining(now_local, expiry),
            level: CountdownLevel::Warning,
        });
    }

    // 正式授权：仅剩余不超过预警天数时显示，剩余不超过危险天数转红。
    if license.is_valid() {
        let expiry = license.get_license_expiry()?;
        let remaining_days = (expiry - now_utc).num_days().max(0);
        if remaining_days > license.expiry_warning_days() {
            return None;
        }
        let level = if remaining_days <= license.expiry_danger_days() {
            CountdownLevel::Danger
        } else {
            CountdownLevel::Warning
        };
        return Some(CountdownText {
            text: format_license_remaining(now_utc, expiry),
            level,
        });
    }

    // 试用已过期（试用期记录仍存在）：显示过期文案并保持红色；时间回拨无到期时间时不显示。
    license.get_trial_expiry().map(|expiry| CountdownText {
        text: format_trial_remaining(now_local, expiry),
        level: CountdownLevel::Danger,
    })
}

/// 判断当前会话是否应因授权或试用到期而失效。
///
/// 形参 `now_local`：当前本地时间；
/// 形参 `now_utc`：当前 UTC 时间；
/// 形参 `license`：授权校验器。
///
/// 有效授权按其到期时间判断；试用按其到期时间判断；授权文件已到期或试用已过期
/// 同样视为失效，供运行期守卫在倒计时归零时触发登出。
pub fn is_expired(
    now_local: NaiveDateTime,
    now_utc: DateTime<Utc>,
    license: &LicenseValidator,
) -> bool {
    if license.is_valid() {
        return license
            .get_license_expiry()
            .is_some_and(|expiry| now_utc > expiry);
    }
    if license.is_trial_active() {
        return license
            .get_trial_expiry()
            .is_some_and(|expiry| now_local >= expiry);
    }
    license
        .get_license_expiry()
        .is_some_and(|expiry| now_utc > expiry)
        || license
            .get_trial_expiry()
            .is_some_and(|expiry| now_local >= expiry)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};

    use chrono::{Duration, NaiveDate, NaiveDateTime, TimeZone, Utc};
    use ol_core::config::LicenseConfig;
    use ol_core::crypto::b64_encode;
    use ol_core::dbpass::DbPassStore;
    use ol_core::license::generate_license;
    use ol_core::license_service::{Clock, LicenseValidator, TrialStore};
    use rand::SeedableRng;
    use rand::rngs::StdRng;
    use rsa::PrivateKey;
    use rsa::pkcs8::{EncodePrivateKey, EncodePublicKey};

    use super::{CountdownLevel, header_countdown, is_expired};

    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// 创建本测试独占的临时目录。
    fn temp_dir() -> PathBuf {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ol-app-countdown-{}-{sequence}",
            std::process::id()
        ));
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
        now: Mutex<NaiveDateTime>,
    }

    impl FakeClock {
        /// 以 `now` 创建固定时钟。
        fn new(now: NaiveDateTime) -> Self {
            Self {
                now: Mutex::new(now),
            }
        }
    }

    impl Clock for FakeClock {
        fn now_local(&self) -> NaiveDateTime {
            *self.now.lock().unwrap()
        }

        fn now_utc(&self) -> chrono::DateTime<Utc> {
            Utc.from_utc_datetime(&self.now.lock().unwrap())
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

    /// 生成一次 RSA-2048 测试密钥对，返回 PKCS#8 私钥 DER 与公钥 Base64。
    fn test_keypair() -> &'static (Vec<u8>, String) {
        static KEYPAIR: OnceLock<(Vec<u8>, String)> = OnceLock::new();
        KEYPAIR.get_or_init(|| {
            let mut rng = StdRng::seed_from_u64(11);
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
    fn validator(
        dir: &Path,
        now: NaiveDateTime,
        store: Arc<MemoryTrialStore>,
    ) -> (LicenseValidator, Arc<FakeClock>) {
        let clock = Arc::new(FakeClock::new(now));
        let validator = LicenseValidator::new_with_pubkey(
            dir.join("license.lic"),
            DbPassStore::new(dir.join(".dbpass")),
            store,
            clock.clone(),
            test_keypair().1.clone(),
        )
        .with_fingerprint(test_fingerprint());
        (validator, clock)
    }

    /// 写入一张剩余 `days` 天的有效授权。
    ///
    /// 形参 `dir`：授权文件目录；
    /// 形参 `now`：当前时间（作为签发基准）；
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
    fn should_apply_configured_trial_days() {
        let dir = temp_dir();
        let now = dt(2026, 12, 21, 10);
        let store = Arc::new(MemoryTrialStore::default());
        store.set(
            "first_install_date",
            &(now - Duration::days(8))
                .format("%Y-%m-%dT%H:%M:%S")
                .to_string(),
        );
        let (validator, clock) = validator(&dir, now, store);
        // 默认 30 天试用仍有效。
        assert!(validator.is_trial_active());
        assert_eq!(
            header_countdown(clock.now_local(), clock.now_utc(), &validator).map(|text| text.level),
            Some(CountdownLevel::Warning)
        );

        let custom = validator.with_policy(LicenseConfig {
            trial_days: 7,
            expiry_warning_days: 30,
            expiry_danger_days: 7,
        });
        assert!(!custom.is_trial_active(), "8 天前首装应超出 7 天试用");
        assert_eq!(custom.get_trial_remaining_days(), 0);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn should_show_trial_remaining_from_first_day() {
        let dir = temp_dir();
        let now = dt(2026, 12, 21, 10);
        let store = Arc::new(MemoryTrialStore::default());
        // 首装时间为 1 天前，试用剩余约 29 天。
        store.set(
            "first_install_date",
            &(now - Duration::days(1))
                .format("%Y-%m-%dT%H:%M:%S")
                .to_string(),
        );
        let (validator, clock) = validator(&dir, now, store);

        let countdown = header_countdown(clock.now_local(), clock.now_utc(), &validator)
            .expect("试用中应显示倒计时");
        assert!(
            countdown.text.starts_with("试用剩余 "),
            "实际：{}",
            countdown.text
        );
        assert_eq!(countdown.level, CountdownLevel::Warning);
        assert!(!is_expired(clock.now_local(), clock.now_utc(), &validator));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn should_show_expired_trial_text() {
        let dir = temp_dir();
        let now = dt(2026, 12, 21, 10);
        let store = Arc::new(MemoryTrialStore::default());
        // 首装时间为 31 天前，试用已过期。
        store.set(
            "first_install_date",
            &(now - Duration::days(31))
                .format("%Y-%m-%dT%H:%M:%S")
                .to_string(),
        );
        let (validator, clock) = validator(&dir, now, store);

        let countdown = header_countdown(clock.now_local(), clock.now_utc(), &validator)
            .expect("过期试用仍显示过期文案");
        assert_eq!(countdown.text, "试用已过期");
        assert_eq!(countdown.level, CountdownLevel::Danger);
        assert!(is_expired(clock.now_local(), clock.now_utc(), &validator));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn should_mark_license_level_by_remaining_days() {
        let now = dt(2026, 12, 21, 10);

        for (days, expected_level, expect_some) in [
            (5, CountdownLevel::Danger, true),
            (20, CountdownLevel::Warning, true),
            (40, CountdownLevel::None, false),
        ] {
            let dir = temp_dir();
            write_license(&dir, now, days);
            let (validator, clock) = validator(&dir, now, Arc::new(MemoryTrialStore::default()));
            let countdown = header_countdown(clock.now_local(), clock.now_utc(), &validator);

            if expect_some {
                let countdown = countdown.expect("临近到期应显示倒计时");
                assert!(
                    countdown.text.starts_with("授权剩余 "),
                    "实际：{}",
                    countdown.text
                );
                assert_eq!(countdown.level, expected_level, "剩余 {days} 天");
                assert!(!is_expired(clock.now_local(), clock.now_utc(), &validator));
            } else {
                assert!(countdown.is_none(), "剩余 {days} 天不应显示倒计时");
            }

            fs::remove_dir_all(&dir).unwrap();
        }
    }
}
