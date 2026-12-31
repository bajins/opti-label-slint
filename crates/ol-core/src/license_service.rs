//! 授权校验服务：有效期缓存、激活写入、试用期管理与时间回拨防护。
//!
//! 核心逻辑：`LicenseValidator` 封装 `data/license.lic` 的读取与校验，并将有效/无效
//! 结果与到期时间缓存，避免标题栏倒计时每秒重复解析授权文件；文件缺失或读取失败
//! 不写缓存，保证导入授权后能立即生效。试用期采用「`.dbpass` 加密文件 + 数据库」
//! 双份首次安装时间（取较早者）与上次启动时间（取较晚者）判定，一旦发现系统时间
//! 回拨即置粘性标记并拒绝试用。所有时间解析兼容 Java `LocalDateTime.toString()`
//! 的秒省略与 1–9 位小数形式；任何失败路径均返回 `false`/`None`，不 panic。

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, Local, NaiveDate, NaiveDateTime, NaiveTime, Timelike, Utc};
use serde_json::Value;

use crate::config::LicenseConfig;
use crate::crypto::{aes_gcm_decrypt, b64_decode_java, derive_aes_key};
use crate::dbpass::{DbPassConfig, DbPassStore};
use crate::fingerprint::collect_hardware_fingerprint;
use crate::license::{
    EMBEDDED_PUBLIC_KEY_B64, LicenseCheck, decode_license_json, jackson_as_long,
    validate_license_content,
};

/// 未激活状态下允许的试用天数。
pub const TRIAL_DAYS: i64 = 30;

/// 授权剩余天数小于等于该值时视为临近过期（标题栏显示倒计时）。
pub const EXPIRY_WARNING_DAYS: i64 = 30;

/// 授权剩余天数小于等于该值时倒计时升级为红色警示。
pub const EXPIRY_DANGER_DAYS: i64 = 7;

/// 可注入的时钟抽象，便于测试固定与推进时间。
pub trait Clock: Send + Sync {
    /// 返回当前本地日期时间（对应 Java `LocalDateTime.now()`）。
    fn now_local(&self) -> NaiveDateTime;
    /// 返回当前 UTC 时间（对应 Java `LocalDateTime.now(ZoneOffset.UTC)`）。
    fn now_utc(&self) -> DateTime<Utc>;
}

/// 读取操作系统当前时间的时钟实现。
pub struct SystemClock;

impl Clock for SystemClock {
    /// 返回本机时区的当前日期时间。
    fn now_local(&self) -> NaiveDateTime {
        Local::now().naive_local()
    }

    /// 返回当前 UTC 时间。
    fn now_utc(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

/// 试用期冗余记录存储（通常由数据库 `system_config` 表适配实现）。
///
/// 键固定为 `first_install_date` 与 `last_boot_time`，值为 Java
/// `LocalDateTime.toString()` 格式的本地时间字符串。
pub trait TrialStore: Send + Sync {
    /// 读取指定键的值；不存在时返回 `None`。
    ///
    /// 形参 `key`：配置键名。
    fn get(&self, key: &str) -> Option<String>;

    /// 写入指定键的值；实现应尽力而为，失败时静默忽略。
    ///
    /// 形参 `key`：配置键名。
    /// 形参 `value`：待写入的文本。
    fn set(&self, key: &str, value: &str);
}

/// 授权文件校验器。
///
/// 缓存字段使用互斥锁保护以支持多线程只读访问；回拨标记为进程内粘性状态，
/// 一旦检测到时间回拨在当前实例生命周期内不会被清除。
pub struct LicenseValidator {
    /// 授权文件路径（通常为 `data/license.lic`）。
    license_path: PathBuf,
    /// `.dbpass` 读写入口。
    dbpass: DbPassStore,
    /// 试用期冗余记录存储。
    store: Arc<dyn TrialStore>,
    /// 可注入时钟。
    clock: Arc<dyn Clock>,
    /// 验签公钥（X.509 DER 的标准 Base64）。
    pubkey: String,
    /// 当前机器指纹；`None` 表示按需调用硬件采集。
    current_fingerprint: Option<String>,
    /// 授权有效性缓存；`None` 表示尚未校验。
    cached_valid: Mutex<Option<bool>>,
    /// 授权到期时间缓存（UTC）。
    cached_expiry: Mutex<Option<DateTime<Utc>>>,
    /// 是否检测到系统时间回拨（粘性）。
    clock_rollback_detected: AtomicBool,
    /// 授权策略（试用天数与到期预警阈值）。
    policy: LicenseConfig,
}

impl LicenseValidator {
    /// 使用内嵌生产公钥创建授权校验器。
    ///
    /// 形参 `license_path`：授权文件路径。
    /// 形参 `dbpass`：`.dbpass` 读写入口。
    /// 形参 `store`：试用期冗余记录存储。
    /// 形参 `clock`：时钟抽象。
    pub fn new(
        license_path: PathBuf,
        dbpass: DbPassStore,
        store: Arc<dyn TrialStore>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self::new_with_pubkey(
            license_path,
            dbpass,
            store,
            clock,
            EMBEDDED_PUBLIC_KEY_B64.to_owned(),
        )
    }

    /// 使用指定公钥创建授权校验器（测试或自定义签发场景）。
    ///
    /// 形参 `license_path`：授权文件路径。
    /// 形参 `dbpass`：`.dbpass` 读写入口。
    /// 形参 `store`：试用期冗余记录存储。
    /// 形参 `clock`：时钟抽象。
    /// 形参 `pubkey_b64`：验签公钥（X.509 DER 的标准 Base64）。
    pub fn new_with_pubkey(
        license_path: PathBuf,
        dbpass: DbPassStore,
        store: Arc<dyn TrialStore>,
        clock: Arc<dyn Clock>,
        pubkey_b64: String,
    ) -> Self {
        Self {
            license_path,
            dbpass,
            store,
            clock,
            pubkey: pubkey_b64,
            current_fingerprint: None,
            cached_valid: Mutex::new(None),
            cached_expiry: Mutex::new(None),
            clock_rollback_detected: AtomicBool::new(false),
            policy: LicenseConfig::default(),
        }
    }

    /// 注入外部配置的授权策略（试用天数与到期预警阈值）。
    ///
    /// 形参 `policy`：`app.license.*` 合并后的策略；缺省保持源默认 30/30/7。
    pub fn with_policy(mut self, policy: LicenseConfig) -> Self {
        self.policy = policy;
        self
    }

    /// 返回当前试用天数（供启动页/诊断复用）。
    pub fn trial_days(&self) -> i64 {
        self.policy.trial_days
    }

    /// 返回临近到期倒计时阈值（天）。
    pub fn expiry_warning_days(&self) -> i64 {
        self.policy.expiry_warning_days
    }

    /// 返回危险色倒计时阈值（天）。
    pub fn expiry_danger_days(&self) -> i64 {
        self.policy.expiry_danger_days
    }

    /// 注入当前机器指纹，避免调用方或测试触发真实硬件采集。
    ///
    /// 形参 `fingerprint`：已生成的指纹串（Base64 或明文 JSON）。
    pub fn with_fingerprint(mut self, fingerprint: impl Into<String>) -> Self {
        self.current_fingerprint = Some(fingerprint.into());
        self
    }

    /// 检查授权是否有效（签名合法、未过期且机器指纹匹配）。
    ///
    /// 已缓存的有效性或无效性直接返回；授权文件缺失或读取失败返回 `false`
    /// 且不写缓存，保证导入授权后无需重启即可重新校验。
    pub fn is_valid(&self) -> bool {
        let _perf = crate::perf::scope("license.is_valid");
        if let Ok(cached) = self.cached_valid.lock()
            && let Some(valid) = *cached
        {
            return valid;
        }
        let Some(content) = self.read_license_file() else {
            return false;
        };
        let check = validate_license_content(
            &content,
            &self.current_fingerprint(),
            self.clock.now_utc(),
            &self.pubkey,
        );
        self.store_check(&check);
        check.valid
    }

    /// 清除授权有效性与到期时间缓存。
    pub fn invalidate_cache(&self) {
        if let Ok(mut cached) = self.cached_valid.lock() {
            *cached = None;
        }
        if let Ok(mut cached) = self.cached_expiry.lock() {
            *cached = None;
        }
    }

    /// 获取授权到期时间（UTC）。
    ///
    /// 只解密 `encryptedData` 并解析 `expiresAt`，不验签、不检查过期与指纹，
    /// 供激活页展示「授权已到期」状态；任何解析失败返回 `None`。
    pub fn get_license_expiry(&self) -> Option<DateTime<Utc>> {
        if let Ok(cached) = self.cached_expiry.lock()
            && let Some(expiry) = *cached
        {
            return Some(expiry);
        }
        let expiry = parse_license_expiry(&self.read_license_file()?)?;
        if let Ok(mut cached) = self.cached_expiry.lock() {
            *cached = Some(expiry);
        }
        Some(expiry)
    }

    /// 获取授权剩余天数（UTC，向零截断后取非负值）。
    pub fn get_license_remaining_days(&self) -> i64 {
        let Some(expiry) = self.get_license_expiry() else {
            return 0;
        };
        expiry
            .signed_duration_since(self.clock.now_utc())
            .num_days()
            .max(0)
    }

    /// 判断授权是否临近过期（有效且剩余天数不超过预警阈值）。
    pub fn is_license_expiring_soon(&self) -> bool {
        self.is_valid() && self.get_license_remaining_days() <= self.policy.expiry_warning_days
    }

    /// 校验并激活授权内容：校验通过后原样写入授权文件并更新缓存。
    ///
    /// 形参 `content`：授权文件完整内容（UTF-8，原样写入，不做裁剪）。
    pub fn activate_license(&self, content: &str) -> bool {
        let check = validate_license_content(
            content,
            &self.current_fingerprint(),
            self.clock.now_utc(),
            &self.pubkey,
        );
        if !check.valid {
            return false;
        }
        if let Some(parent) = self.license_path.parent()
            && !parent.as_os_str().is_empty()
            && fs::create_dir_all(parent).is_err()
        {
            return false;
        }
        if fs::write(&self.license_path, content.as_bytes()).is_err() {
            return false;
        }
        self.store_check(&check);
        true
    }

    /// 判断试用期是否仍可使用。
    pub fn is_trial_active(&self) -> bool {
        let now = self.clock.now_local();

        // 先比对上次启动时间，检测到回拨立即拒绝并置粘性标记。
        if self.is_clock_rollback(now) {
            self.clock_rollback_detected.store(true, Ordering::SeqCst);
            return false;
        }

        let Some(first_install) = self.earliest_first_install() else {
            // 完全首次启动：立即记录首装时间并允许试用。
            self.record_first_install(now);
            return true;
        };

        // 再次用两边较晚的上次启动时间校验，防单边记录被清除。
        if let Some(last_boot) = self.latest_last_boot()
            && now < last_boot
        {
            self.clock_rollback_detected.store(true, Ordering::SeqCst);
            return false;
        }

        first_install
            .checked_add_signed(Duration::days(self.policy.trial_days))
            .is_some_and(|expiry| now < expiry)
    }

    /// 获取试用剩余天数（回拨时 0，无首次安装记录时为完整试用天数）。
    pub fn get_trial_remaining_days(&self) -> i64 {
        if self.is_clock_rollback_detected() {
            return 0;
        }
        let Some(first_install) = self.earliest_first_install() else {
            return self.policy.trial_days;
        };
        let Some(expiry) = first_install.checked_add_signed(Duration::days(self.policy.trial_days))
        else {
            return 0;
        };
        expiry
            .signed_duration_since(self.clock.now_local())
            .num_days()
            .max(0)
    }

    /// 获取试用到期时间（本地时间）；无首次安装记录时按当前时间计算。
    pub fn get_trial_expiry(&self) -> Option<NaiveDateTime> {
        if self.is_clock_rollback_detected() {
            return None;
        }
        let first_install = self
            .earliest_first_install()
            .unwrap_or_else(|| self.clock.now_local());
        first_install.checked_add_signed(Duration::days(self.policy.trial_days))
    }

    /// 返回当前实例是否检测到过系统时间回拨（粘性标记）。
    pub fn is_clock_rollback_detected(&self) -> bool {
        self.clock_rollback_detected.load(Ordering::SeqCst)
    }

    /// 获取首次安装时间（取 `.dbpass` 与冗余存储中较早者）。
    ///
    /// 无任何记录时返回 `None`。
    pub fn get_first_install_time(&self) -> Option<NaiveDateTime> {
        self.earliest_first_install()
    }

    /// 把首次安装时间同步到冗余存储：两边都有时保留更早者。
    pub fn sync_first_install_to_db(&self) {
        let Some(file_install) = self
            .dbpass
            .read()
            .and_then(|config| config.first_install_date)
            .and_then(|text| parse_java_local_datetime(&text))
        else {
            return;
        };
        let stored_install = self
            .store
            .get("first_install_date")
            .and_then(|text| parse_java_local_datetime(&text));
        let earliest = stored_install.map_or(file_install, |stored| stored.min(file_install));
        self.store.set(
            "first_install_date",
            &java_local_datetime_to_string(earliest),
        );
    }

    /// 记录本次启动时间到 `.dbpass`（文件缺失时跳过）与冗余存储。
    pub fn record_boot_time(&self) {
        let text = java_local_datetime_to_string(self.clock.now_local());
        if let Some(existing) = self.dbpass.read() {
            let config = DbPassConfig {
                last_boot_time: Some(text.clone()),
                ..existing
            };
            let _ = self.dbpass.write(&config);
        }
        self.store.set("last_boot_time", &text);
    }

    /// 运行期到期守卫：授权到期时间存在且当前时间晚于到期时间时返回 `true`。
    pub fn is_runtime_expired(&self) -> bool {
        self.get_license_expiry()
            .is_some_and(|expiry| self.clock.now_utc() > expiry)
    }

    /// 读取授权文件原始内容；缺失或读取失败返回 `None`。
    fn read_license_file(&self) -> Option<String> {
        fs::read_to_string(&self.license_path).ok()
    }

    /// 返回当前机器指纹：已注入则直接复用，否则调用硬件采集。
    fn current_fingerprint(&self) -> String {
        match &self.current_fingerprint {
            Some(fingerprint) => fingerprint.clone(),
            None => collect_hardware_fingerprint(),
        }
    }

    /// 写入校验结果缓存；到期时间仅在有效校验给出时更新。
    ///
    /// 形参 `check`：授权校验结果。
    fn store_check(&self, check: &LicenseCheck) {
        if let Ok(mut cached) = self.cached_valid.lock() {
            *cached = Some(check.valid);
        }
        if let Some(expiry) = check.expiry
            && let Ok(mut cached) = self.cached_expiry.lock()
        {
            *cached = Some(expiry);
        }
    }

    /// 判断当前时间是否早于任一处记录的上次启动时间。
    ///
    /// 形参 `now`：当前本地时间。
    fn is_clock_rollback(&self, now: NaiveDateTime) -> bool {
        if let Some(file_boot) = self
            .dbpass
            .read()
            .and_then(|config| config.last_boot_time)
            .and_then(|text| parse_java_local_datetime(&text))
            && now < file_boot
        {
            return true;
        }
        self.store
            .get("last_boot_time")
            .and_then(|text| parse_java_local_datetime(&text))
            .is_some_and(|stored_boot| now < stored_boot)
    }

    /// 取 `.dbpass` 与冗余存储中较早的首次安装时间。
    fn earliest_first_install(&self) -> Option<NaiveDateTime> {
        let file_install = self
            .dbpass
            .read()
            .and_then(|config| config.first_install_date)
            .and_then(|text| parse_java_local_datetime(&text));
        let stored_install = self
            .store
            .get("first_install_date")
            .and_then(|text| parse_java_local_datetime(&text));
        match (file_install, stored_install) {
            (None, None) => None,
            (Some(file), None) => Some(file),
            (None, Some(stored)) => Some(stored),
            (Some(file), Some(stored)) => Some(file.min(stored)),
        }
    }

    /// 取 `.dbpass` 与冗余存储中较晚的上次启动时间。
    fn latest_last_boot(&self) -> Option<NaiveDateTime> {
        let file_boot = self
            .dbpass
            .read()
            .and_then(|config| config.last_boot_time)
            .and_then(|text| parse_java_local_datetime(&text));
        let stored_boot = self
            .store
            .get("last_boot_time")
            .and_then(|text| parse_java_local_datetime(&text));
        match (file_boot, stored_boot) {
            (None, None) => None,
            (Some(file), None) => Some(file),
            (None, Some(stored)) => Some(stored),
            (Some(file), Some(stored)) => Some(file.max(stored)),
        }
    }

    /// 记录首次安装时间：`.dbpass` 同时写入首装与启动时间，冗余存储写首装键。
    ///
    /// 文件缺失时以空数据库字段新建；写入失败静默忽略。
    ///
    /// 形参 `now`：首次安装时刻。
    fn record_first_install(&self, now: NaiveDateTime) {
        let text = java_local_datetime_to_string(now);
        let config = match self.dbpass.read() {
            Some(existing) => DbPassConfig {
                first_install_date: Some(text.clone()),
                last_boot_time: Some(text.clone()),
                ..existing
            },
            None => DbPassConfig {
                db_name: String::new(),
                db_user: String::new(),
                db_password: String::new(),
                file_password: String::new(),
                first_install_date: Some(text.clone()),
                last_boot_time: Some(text.clone()),
            },
        };
        let _ = self.dbpass.write(&config);
        self.store.set("first_install_date", &text);
    }
}

/// 解密授权并解析到期时间，不验签、不检查过期与指纹。
///
/// 形参 `content`：授权文件原始内容；解码、解密或解析失败返回 `None`。
fn parse_license_expiry(content: &str) -> Option<DateTime<Utc>> {
    let decoded = decode_license_json(content)?;
    let envelope: Value = serde_json::from_str(&decoded).ok()?;
    let encrypted_data = envelope.get("encryptedData")?.as_str()?;
    let ciphertext = b64_decode_java(encrypted_data).ok()?;
    let key = derive_aes_key(32).ok()?;
    let plaintext = aes_gcm_decrypt(&key, &ciphertext).ok()?;
    // 与 Java 一致：只读取 expiresAt，不要求其余业务字段齐全。
    let data: Value = serde_json::from_slice(&plaintext).ok()?;
    let seconds = jackson_as_long(data.get("expiresAt"))?;
    DateTime::from_timestamp(seconds, 0)
}

/// 格式化试用剩余时间，精确到秒。
///
/// 形参 `now`：当前本地时间。
/// 形参 `expiry`：试用到期时间。
pub fn format_trial_remaining(now: NaiveDateTime, expiry: NaiveDateTime) -> String {
    if now >= expiry {
        return "试用已过期".to_owned();
    }
    let total_seconds = expiry.signed_duration_since(now).num_seconds();
    let days = total_seconds / 86_400;
    let hours = (total_seconds % 86_400) / 3_600;
    let minutes = (total_seconds % 3_600) / 60;
    let seconds = total_seconds % 60;
    if days > 0 {
        format!("试用剩余 {days}天 {hours}时 {minutes}分 {seconds}秒")
    } else if hours > 0 {
        format!("试用剩余 {hours}时 {minutes}分 {seconds}秒")
    } else {
        format!("试用剩余 {minutes}分 {seconds}秒")
    }
}

/// 格式化授权剩余时间：剩余不少于一天时只显示天和时，否则显示到秒。
///
/// 形参 `now`：当前 UTC 时间。
/// 形参 `expiry`：授权到期时间（UTC）。
pub fn format_license_remaining(now: DateTime<Utc>, expiry: DateTime<Utc>) -> String {
    if now >= expiry {
        return "授权已过期".to_owned();
    }
    let total_seconds = expiry.signed_duration_since(now).num_seconds();
    let days = total_seconds / 86_400;
    let hours = (total_seconds % 86_400) / 3_600;
    let minutes = (total_seconds % 3_600) / 60;
    let seconds = total_seconds % 60;
    if days > 0 {
        // 长期授权只显示天与时，避免秒级跳动造成焦虑。
        format!("授权剩余 {days}天 {hours}时")
    } else if hours > 0 {
        format!("授权剩余 {hours}时 {minutes}分 {seconds}秒")
    } else {
        format!("授权剩余 {minutes}分 {seconds}秒")
    }
}

/// 按 Java `LocalDateTime.toString()` 的变体解析本地日期时间。
///
/// 支持秒省略（`YYYY-MM-DDTHH:MM`）、整数秒以及 1–9 位小数秒；
/// 日期、时间或小数格式非法时返回 `None`。
///
/// 形参 `text`：待解析文本。
fn parse_java_local_datetime(text: &str) -> Option<NaiveDateTime> {
    let (date_part, time_part) = text.split_once('T')?;
    let date = NaiveDate::parse_from_str(date_part, "%Y-%m-%d").ok()?;
    let time = match time_part.split_once('.') {
        Some((whole_seconds, fraction)) => {
            // 小数只允许 1–9 位 ASCII 数字，且必须跟在秒之后。
            if fraction.is_empty()
                || fraction.len() > 9
                || !fraction.bytes().all(|byte| byte.is_ascii_digit())
            {
                return None;
            }
            let time = NaiveTime::parse_from_str(whole_seconds, "%H:%M:%S").ok()?;
            let padded = format!("{fraction:0<9}");
            time.with_nanosecond(padded.parse().ok()?)?
        }
        None => NaiveTime::parse_from_str(time_part, "%H:%M:%S")
            .or_else(|_| NaiveTime::parse_from_str(time_part, "%H:%M"))
            .ok()?,
    };
    Some(NaiveDateTime::new(date, time))
}

/// 按 Java `LocalDateTime.toString()` 语义格式化本地日期时间。
///
/// 秒固定输出；小数部分按纳秒精度输出 0、3、6 或 9 位。
///
/// 形参 `value`：待格式化的本地日期时间。
pub fn java_local_datetime_to_string(value: NaiveDateTime) -> String {
    let base = value.format("%Y-%m-%dT%H:%M:%S").to_string();
    let nanos = value.nanosecond();
    if nanos == 0 {
        base
    } else if nanos.is_multiple_of(1_000_000) {
        format!("{base}.{:03}", nanos / 1_000_000)
    } else if nanos.is_multiple_of(1_000) {
        format!("{base}.{:06}", nanos / 1_000)
    } else {
        format!("{base}.{nanos:09}")
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};

    use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, Utc};
    use rand::SeedableRng;
    use rand::rngs::StdRng;
    use rsa::PrivateKey;
    use rsa::pkcs8::{EncodePrivateKey, EncodePublicKey};
    use serde_json::Value;

    use super::{
        Clock, LicenseValidator, TrialStore, format_license_remaining, format_trial_remaining,
        java_local_datetime_to_string, parse_java_local_datetime,
    };
    use crate::crypto::{b64_decode_java, b64_encode};
    use crate::dbpass::{DbPassConfig, DbPassStore};
    use crate::license::generate_license;

    /// 测试授权到期时间（2100-01-01T00:00:00Z）。
    const EXPIRES_EPOCH: i64 = 4_102_444_800;

    /// 测试签发时间（2023-11-14T22:13:20Z）。
    const ISSUED_EPOCH: i64 = 1_700_000_000;

    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// 创建本测试独占的临时目录。
    ///
    /// 目录名包含进程号与自增序号，保证并行测试之间互不干扰。
    fn temp_dir() -> PathBuf {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ol-license-service-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 构造本地日期时间。
    fn dt(
        year: i32,
        month: u32,
        day: u32,
        hour: u32,
        minute: u32,
        second: u32,
        nanos: u32,
    ) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(year, month, day)
            .and_then(|date| date.and_hms_nano_opt(hour, minute, second, nanos))
            .expect("测试日期字面量应合法")
    }

    /// 可推进的假时钟，`now_local`/`now_utc` 使用同一时刻。
    struct FakeClock {
        /// 当前时间。
        now: Mutex<NaiveDateTime>,
    }

    impl FakeClock {
        /// 以 `now` 创建假时钟。
        ///
        /// 形参 `now`：初始时间。
        fn new(now: NaiveDateTime) -> Self {
            Self {
                now: Mutex::new(now),
            }
        }

        /// 推进/回拨到指定时间。
        ///
        /// 形参 `now`：新的当前时间。
        fn set(&self, now: NaiveDateTime) {
            *self.now.lock().unwrap() = now;
        }
    }

    impl Clock for FakeClock {
        fn now_local(&self) -> NaiveDateTime {
            *self.now.lock().unwrap()
        }

        fn now_utc(&self) -> DateTime<Utc> {
            DateTime::from_naive_utc_and_offset(*self.now.lock().unwrap(), Utc)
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

    /// 生成目标机器指纹（六键齐全，值与 `test_fingerprint` 匹配）。
    fn test_fingerprint() -> String {
        b64_encode(
            concat!(
                r#"{"cpu":"cpu-1","baseboard":"baseboard-1","system":"system-1","#,
                r#""bios":"bios-1","mac":"mac-1","disk":"disk-1"}"#
            )
            .as_bytes(),
        )
    }

    /// 使用测试私钥生成一张有效授权。
    ///
    /// 形参 `fingerprint`：授权绑定的机器指纹。
    /// 形参 `expires_at_epoch_secs`：到期时间（epoch 秒）。
    fn generate_test_license(fingerprint: &str, expires_at_epoch_secs: i64) -> String {
        let (private_der, _) = test_keypair();
        generate_license(
            fingerprint,
            1,
            expires_at_epoch_secs,
            ISSUED_EPOCH,
            None,
            private_der,
        )
        .unwrap()
    }

    /// 创建注入了测试公钥与指定指纹的校验器。
    ///
    /// 形参 `dir`：授权文件与 `.dbpass` 所在临时目录。
    /// 形参 `store`：试用记录存储。
    /// 形参 `clock`：假时钟。
    /// 形参 `pubkey_b64`：测试公钥 Base64。
    /// 形参 `fingerprint`：当前机器指纹。
    fn make_validator(
        dir: &Path,
        store: Arc<MemoryTrialStore>,
        clock: Arc<FakeClock>,
        pubkey_b64: String,
        fingerprint: &str,
    ) -> LicenseValidator {
        LicenseValidator::new_with_pubkey(
            dir.join("license.lic"),
            DbPassStore::new(dir.join(".dbpass")),
            store,
            clock,
            pubkey_b64,
        )
        .with_fingerprint(fingerprint)
    }

    /// 写入一张覆盖全部字段的 `.dbpass` 配置。
    ///
    /// 形参 `dir`：目标临时目录。
    /// 形参 `config`：待写入配置。
    fn write_dbpass(dir: &Path, config: &DbPassConfig) {
        DbPassStore::new(dir.join(".dbpass")).write(config).unwrap();
    }

    /// 构造带数据库字段的 `.dbpass` 配置。
    ///
    /// 形参 `first_install_date`：首次安装时间（Java ISO 本地时间）。
    /// 形参 `last_boot_time`：上次启动时间（Java ISO 本地时间）。
    fn dbpass_config(
        first_install_date: Option<&str>,
        last_boot_time: Option<&str>,
    ) -> DbPassConfig {
        DbPassConfig {
            db_name: "optilabel".to_owned(),
            db_user: "sa".to_owned(),
            db_password: "db-pass".to_owned(),
            file_password: "file-pass".to_owned(),
            first_install_date: first_install_date.map(str::to_owned),
            last_boot_time: last_boot_time.map(str::to_owned),
        }
    }

    #[test]
    fn should_first_trial_run_record_first_install() {
        let dir = temp_dir();
        let store = Arc::new(MemoryTrialStore::default());
        let now = dt(2026, 12, 21, 10, 15, 0, 0);
        let clock = Arc::new(FakeClock::new(now));
        let validator = LicenseValidator::new(
            dir.join("license.lic"),
            DbPassStore::new(dir.join(".dbpass")),
            store.clone(),
            clock.clone(),
        );

        assert!(validator.is_trial_active());

        // 数据库冗余记录写入 now 的 Java ISO 文本。
        let stored = store.get("first_install_date").unwrap();
        assert_eq!(stored, "2026-12-21T10:15:00");
        assert_eq!(parse_java_local_datetime(&stored), Some(now));

        // 完全首次启动：`.dbpass` 以空数据库字段创建，并同时写入两个时间字段。
        let config = DbPassStore::new(dir.join(".dbpass")).read().unwrap();
        assert_eq!(config.db_name, "");
        assert_eq!(config.db_user, "");
        assert_eq!(config.db_password, "");
        assert_eq!(config.file_password, "");
        assert_eq!(config.first_install_date.as_deref(), Some(stored.as_str()));
        assert_eq!(
            parse_java_local_datetime(config.last_boot_time.as_deref().unwrap()),
            Some(now)
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn should_trial_expire_after_30_days() {
        let dir = temp_dir();
        let now = dt(2026, 12, 31, 10, 15, 0, 0);
        let store = Arc::new(MemoryTrialStore::default());
        let clock = Arc::new(FakeClock::new(now));
        let validator = LicenseValidator::new(
            dir.join("license.lic"),
            DbPassStore::new(dir.join(".dbpass")),
            store.clone(),
            clock,
        );

        // 恰好满 30 天：相等即过期。
        store.set("first_install_date", "2026-12-01T10:15:00");
        assert!(!validator.is_trial_active());
        assert_eq!(validator.get_trial_remaining_days(), 0);
        assert_eq!(
            validator.get_trial_expiry(),
            Some(dt(2026, 12, 31, 10, 15, 0, 0))
        );

        // 距满 30 天还差 1 小时：试用仍有效；剩余天数不足一天按 0 截断。
        store.set("first_install_date", "2026-12-01T11:15:00");
        assert!(validator.is_trial_active());
        assert_eq!(validator.get_trial_remaining_days(), 0);

        // 恰好剩余 1 天。
        store.set("first_install_date", "2026-12-02T10:15:00");
        assert!(validator.is_trial_active());
        assert_eq!(validator.get_trial_remaining_days(), 1);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn should_detect_clock_rollback_and_stick() {
        let dir = temp_dir();
        let now = dt(2026, 12, 21, 10, 0, 0, 0);
        write_dbpass(&dir, &dbpass_config(None, Some("2026-12-21T11:00:00")));
        let store = Arc::new(MemoryTrialStore::default());
        let clock = Arc::new(FakeClock::new(now));
        let validator = LicenseValidator::new(
            dir.join("license.lic"),
            DbPassStore::new(dir.join(".dbpass")),
            store.clone(),
            clock.clone(),
        );

        // 当前时间早于 `.dbpass.lastBootTime` → 拒绝试用并置粘性标记。
        assert!(!validator.is_trial_active());
        assert!(validator.is_clock_rollback_detected());
        assert_eq!(validator.get_trial_remaining_days(), 0);
        assert_eq!(validator.get_trial_expiry(), None);

        // 时钟恢复后标记保持；此时无首次安装记录，按首次启动重新记录并允许试用。
        clock.set(now + Duration::hours(2));
        assert!(validator.is_trial_active());
        assert!(validator.is_clock_rollback_detected());

        // 新实例不继承粘性标记，重新检测后未回拨。
        let fresh = LicenseValidator::new(
            dir.join("license.lic"),
            DbPassStore::new(dir.join(".dbpass")),
            store,
            clock,
        );
        assert!(!fresh.is_clock_rollback_detected());
        assert!(fresh.is_trial_active());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn should_parse_iso_time_without_seconds_and_with_fraction() {
        let now = dt(2026, 12, 10, 12, 0, 0, 0);

        // 秒省略形式。
        let dir = temp_dir();
        write_dbpass(&dir, &dbpass_config(Some("2026-12-01T10:15"), None));
        let clock = Arc::new(FakeClock::new(now));
        let validator = LicenseValidator::new(
            dir.join("license.lic"),
            DbPassStore::new(dir.join(".dbpass")),
            Arc::new(MemoryTrialStore::default()),
            clock,
        );
        assert_eq!(
            validator.get_trial_expiry(),
            Some(dt(2026, 12, 31, 10, 15, 0, 0))
        );
        assert_eq!(validator.get_trial_remaining_days(), 20);
        fs::remove_dir_all(&dir).unwrap();

        // 带 3 位小数形式：小数按秒的小数部分解释。
        let dir = temp_dir();
        write_dbpass(&dir, &dbpass_config(Some("2026-12-01T10:15:00.123"), None));
        let clock = Arc::new(FakeClock::new(now));
        let validator = LicenseValidator::new(
            dir.join("license.lic"),
            DbPassStore::new(dir.join(".dbpass")),
            Arc::new(MemoryTrialStore::default()),
            clock,
        );
        assert_eq!(
            validator.get_trial_expiry(),
            Some(dt(2026, 12, 31, 10, 15, 0, 123_000_000))
        );
        assert_eq!(validator.get_trial_remaining_days(), 20);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn should_activate_valid_license_and_cache() {
        let dir = temp_dir();
        let (_, public_b64) = test_keypair();
        let fingerprint = test_fingerprint();
        let license = generate_test_license(&fingerprint, EXPIRES_EPOCH);
        let clock = Arc::new(FakeClock::new(dt(2026, 12, 21, 10, 0, 0, 0)));
        let validator = make_validator(
            &dir,
            Arc::new(MemoryTrialStore::default()),
            clock,
            public_b64.clone(),
            &fingerprint,
        );

        assert!(validator.activate_license(&license));
        // 文件内容必须与传入内容逐字节一致（不 trim、不加换行）。
        assert_eq!(
            fs::read(dir.join("license.lic")).unwrap(),
            license.as_bytes()
        );
        assert!(validator.is_valid());
        assert_eq!(
            validator.get_license_expiry(),
            Some(DateTime::from_timestamp(EXPIRES_EPOCH, 0).unwrap())
        );

        // 失效缓存后重新读文件仍为有效。
        validator.invalidate_cache();
        assert!(validator.is_valid());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn should_reject_invalid_license_without_writing() {
        let dir = temp_dir();
        let (_, public_b64) = test_keypair();
        let fingerprint = test_fingerprint();
        let clock = Arc::new(FakeClock::new(dt(2026, 12, 21, 10, 0, 0, 0)));
        let validator = make_validator(
            &dir,
            Arc::new(MemoryTrialStore::default()),
            clock,
            public_b64.clone(),
            &fingerprint,
        );

        assert!(!validator.activate_license("garbage"));
        assert!(!dir.join("license.lic").exists());
        assert!(!validator.is_valid());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn should_get_expiry_without_verify() {
        let dir = temp_dir();
        let (_, public_b64) = test_keypair();
        let fingerprint = test_fingerprint();
        let license = generate_test_license(&fingerprint, EXPIRES_EPOCH);

        // 只篡改签名，密文保持有效。
        let envelope_json = String::from_utf8(b64_decode_java(&license).unwrap()).unwrap();
        let mut envelope: Value = serde_json::from_str(&envelope_json).unwrap();
        let mut signature = b64_decode_java(envelope["signature"].as_str().unwrap()).unwrap();
        signature[0] ^= 0x01;
        envelope["signature"] = Value::String(b64_encode(&signature));
        let tampered = b64_encode(serde_json::to_string(&envelope).unwrap().as_bytes());
        fs::write(dir.join("license.lic"), tampered).unwrap();

        let clock = Arc::new(FakeClock::new(dt(2026, 12, 21, 10, 0, 0, 0)));
        let validator = make_validator(
            &dir,
            Arc::new(MemoryTrialStore::default()),
            clock,
            public_b64.clone(),
            &fingerprint,
        );

        assert!(!validator.is_valid());
        assert_eq!(
            validator.get_license_expiry(),
            Some(DateTime::from_timestamp(EXPIRES_EPOCH, 0).unwrap())
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn should_format_remaining_texts() {
        let now = dt(2026, 1, 1, 0, 0, 0, 0);

        // 试用：天 > 0、时 > 0、仅分秒、已过期四种分支。
        assert_eq!(
            format_trial_remaining(
                now,
                now + Duration::days(30)
                    + Duration::hours(5)
                    + Duration::minutes(4)
                    + Duration::seconds(3)
            ),
            "试用剩余 30天 5时 4分 3秒"
        );
        assert_eq!(
            format_trial_remaining(
                now,
                now + Duration::hours(5) + Duration::minutes(4) + Duration::seconds(3)
            ),
            "试用剩余 5时 4分 3秒"
        );
        assert_eq!(
            format_trial_remaining(now, now + Duration::minutes(4) + Duration::seconds(3)),
            "试用剩余 4分 3秒"
        );
        assert_eq!(format_trial_remaining(now, now), "试用已过期");
        assert_eq!(
            format_trial_remaining(now, now - Duration::seconds(1)),
            "试用已过期"
        );

        // 授权：不少于一天只显示到时，否则显示到秒。
        let now_utc = DateTime::from_naive_utc_and_offset(now, Utc);
        assert_eq!(
            format_license_remaining(now_utc, now_utc + Duration::days(30) + Duration::hours(5)),
            "授权剩余 30天 5时"
        );
        assert_eq!(
            format_license_remaining(
                now_utc,
                now_utc + Duration::hours(5) + Duration::minutes(4) + Duration::seconds(3)
            ),
            "授权剩余 5时 4分 3秒"
        );
        assert_eq!(
            format_license_remaining(
                now_utc,
                now_utc + Duration::minutes(4) + Duration::seconds(3)
            ),
            "授权剩余 4分 3秒"
        );
        assert_eq!(format_license_remaining(now_utc, now_utc), "授权已过期");
    }

    #[test]
    fn should_sync_first_install_and_record_boot() {
        let dir = temp_dir();
        let now = dt(2026, 12, 21, 9, 0, 0, 0);
        let store = Arc::new(MemoryTrialStore::default());
        let clock = Arc::new(FakeClock::new(now));
        let validator = LicenseValidator::new(
            dir.join("license.lic"),
            DbPassStore::new(dir.join(".dbpass")),
            store.clone(),
            clock,
        );
        let dbpass = DbPassStore::new(dir.join(".dbpass"));

        // 文件更早：冗余存储更新为文件时间。
        write_dbpass(&dir, &dbpass_config(Some("2026-12-01T10:00:00"), None));
        store.set("first_install_date", "2026-12-05T10:00:00");
        validator.sync_first_install_to_db();
        assert_eq!(
            store.get("first_install_date").as_deref(),
            Some("2026-12-01T10:00:00")
        );

        // 存储更早：保持存储中的更早值。
        store.set("first_install_date", "2026-11-01T10:00:00");
        validator.sync_first_install_to_db();
        assert_eq!(
            store.get("first_install_date").as_deref(),
            Some("2026-11-01T10:00:00")
        );

        // 文件缺失、存储已有：不做改动，也不创建文件。
        fs::remove_file(&dbpass.path).unwrap();
        validator.sync_first_install_to_db();
        assert_eq!(
            store.get("first_install_date").as_deref(),
            Some("2026-11-01T10:00:00")
        );
        assert!(!dbpass.path.exists());

        // 文件缺失时记录启动时间只写存储，不创建 `.dbpass`。
        validator.record_boot_time();
        assert!(!dbpass.path.exists());
        assert_eq!(
            store.get("last_boot_time").as_deref(),
            Some("2026-12-21T09:00:00")
        );

        // 文件存在时同时更新 `.dbpass`，并保留其他字段。
        write_dbpass(
            &dir,
            &dbpass_config(Some("2026-12-01T10:00:00"), Some("2026-12-20T08:00:00")),
        );
        validator.record_boot_time();
        assert_eq!(
            store.get("last_boot_time").as_deref(),
            Some("2026-12-21T09:00:00")
        );
        let config = dbpass.read().unwrap();
        assert_eq!(
            config.last_boot_time.as_deref(),
            Some("2026-12-21T09:00:00")
        );
        assert_eq!(
            config.first_install_date.as_deref(),
            Some("2026-12-01T10:00:00")
        );
        assert_eq!(config.db_name, "optilabel");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn should_expose_first_install_time() {
        let dir = temp_dir();
        let now = dt(2026, 12, 21, 10, 15, 0, 0);
        let store = Arc::new(MemoryTrialStore::default());
        let clock = Arc::new(FakeClock::new(now));
        let validator = LicenseValidator::new(
            dir.join("license.lic"),
            DbPassStore::new(dir.join(".dbpass")),
            store.clone(),
            clock,
        );
        // 无记录时返回 None。
        assert_eq!(validator.get_first_install_time(), None);

        // 首次试用启动写入首装时间后可读取。
        assert!(validator.is_trial_active());
        assert_eq!(validator.get_first_install_time(), Some(now));

        // 冗余存储中存在更早时间时取较早者。
        store.set("first_install_date", "2026-12-01T10:15");
        assert_eq!(
            validator.get_first_install_time(),
            Some(dt(2026, 12, 1, 10, 15, 0, 0))
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn should_flag_runtime_expired_after_expiry_point() {
        let dir = temp_dir();
        let (_, public_b64) = test_keypair();
        let fingerprint = test_fingerprint();
        let license = generate_test_license(&fingerprint, EXPIRES_EPOCH);
        fs::write(dir.join("license.lic"), license).unwrap();

        let expiry = DateTime::from_timestamp(EXPIRES_EPOCH, 0).unwrap();
        let clock = Arc::new(FakeClock::new((expiry - Duration::seconds(1)).naive_utc()));
        let validator = make_validator(
            &dir,
            Arc::new(MemoryTrialStore::default()),
            clock.clone(),
            public_b64.clone(),
            &fingerprint,
        );

        assert!(!validator.is_runtime_expired());
        assert!(validator.is_valid());

        // 恰好到期时刻仍不算过期（严格晚于才过期）。
        clock.set(expiry.naive_utc());
        assert!(!validator.is_runtime_expired());

        clock.set((expiry + Duration::seconds(1)).naive_utc());
        assert!(validator.is_runtime_expired());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn should_not_cache_missing_license_file() {
        let dir = temp_dir();
        let (_, public_b64) = test_keypair();
        let fingerprint = test_fingerprint();
        let clock = Arc::new(FakeClock::new(dt(2026, 12, 21, 10, 0, 0, 0)));
        let validator = make_validator(
            &dir,
            Arc::new(MemoryTrialStore::default()),
            clock,
            public_b64.clone(),
            &fingerprint,
        );

        // 文件缺失：false 不缓存。
        assert!(!validator.is_valid());
        // 随后导入有效授权立即可见（无需 invalidateCache）。
        let license = generate_test_license(&fingerprint, EXPIRES_EPOCH);
        fs::write(dir.join("license.lic"), license).unwrap();
        assert!(validator.is_valid());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn should_cache_invalid_result_until_invalidated() {
        let dir = temp_dir();
        let (_, public_b64) = test_keypair();
        let fingerprint = test_fingerprint();
        fs::write(dir.join("license.lic"), "garbage").unwrap();
        let clock = Arc::new(FakeClock::new(dt(2026, 12, 21, 10, 0, 0, 0)));
        let validator = make_validator(
            &dir,
            Arc::new(MemoryTrialStore::default()),
            clock,
            public_b64.clone(),
            &fingerprint,
        );

        // 无效结果被缓存：替换为有效授权后仍返回 false。
        assert!(!validator.is_valid());
        let license = generate_test_license(&fingerprint, EXPIRES_EPOCH);
        fs::write(dir.join("license.lic"), license).unwrap();
        assert!(!validator.is_valid());

        // 清除缓存后重新读取为有效。
        validator.invalidate_cache();
        assert!(validator.is_valid());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn should_parse_java_local_datetime_variants() {
        assert_eq!(
            parse_java_local_datetime("2026-12-01T10:15"),
            Some(dt(2026, 12, 1, 10, 15, 0, 0))
        );
        assert_eq!(
            parse_java_local_datetime("2026-12-01T10:15:30"),
            Some(dt(2026, 12, 1, 10, 15, 30, 0))
        );
        assert_eq!(
            parse_java_local_datetime("2026-12-01T10:15:30.5"),
            Some(dt(2026, 12, 1, 10, 15, 30, 500_000_000))
        );
        assert_eq!(
            parse_java_local_datetime("2026-12-01T10:15:30.123"),
            Some(dt(2026, 12, 1, 10, 15, 30, 123_000_000))
        );
        assert_eq!(
            parse_java_local_datetime("2026-12-01T10:15:30.123456"),
            Some(dt(2026, 12, 1, 10, 15, 30, 123_456_000))
        );
        assert_eq!(
            parse_java_local_datetime("2026-12-01T10:15:30.123456789"),
            Some(dt(2026, 12, 1, 10, 15, 30, 123_456_789))
        );

        for invalid in [
            "",
            "2026-12-01",
            "2026-12-01T10",
            "2026-12-01T10:15:30.",
            "2026-12-01T10:15:30.1234567890",
            "2026-12-01T10:15:30.x",
            "not-a-time",
        ] {
            assert_eq!(
                parse_java_local_datetime(invalid),
                None,
                "{invalid:?} 应解析失败"
            );
        }
    }

    #[test]
    fn should_format_java_local_datetime_like_java() {
        assert_eq!(
            java_local_datetime_to_string(dt(2026, 12, 1, 10, 15, 0, 0)),
            "2026-12-01T10:15:00"
        );
        assert_eq!(
            java_local_datetime_to_string(dt(2026, 12, 1, 10, 15, 30, 500_000_000)),
            "2026-12-01T10:15:30.500"
        );
        assert_eq!(
            java_local_datetime_to_string(dt(2026, 12, 1, 10, 15, 30, 123_000_000)),
            "2026-12-01T10:15:30.123"
        );
        assert_eq!(
            java_local_datetime_to_string(dt(2026, 12, 1, 10, 15, 30, 123_456_000)),
            "2026-12-01T10:15:30.123456"
        );
        assert_eq!(
            java_local_datetime_to_string(dt(2026, 12, 1, 10, 15, 30, 123_456_789)),
            "2026-12-01T10:15:30.123456789"
        );
    }
}
