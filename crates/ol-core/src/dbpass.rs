//! `.dbpass` 数据库连接配置的加密存储。
//!
//! 核心逻辑：配置以 camelCase 紧凑 JSON 序列化后加密落盘。新格式为
//! `v2:` + Base64(IV || 密文 || tag)，使用 AES-256-GCM；旧格式为
//! Base64(AES-128-ECB/PKCS#5) 密文，只读兼容，下次写入时透明升级为 `v2:`。
//! 读取对缺失文件、空内容、解码失败与 JSON 解析失败一律返回 `None`，不 panic。

use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use serde::{Deserialize, Serialize};

use crate::crypto::{
    aes_ecb_decrypt_pkcs5, aes_gcm_decrypt, aes_gcm_encrypt, b64_decode_java, b64_encode,
    derive_aes_key,
};
use crate::error::AppError;
use crate::javacompat::str::java_trim;

/// 数据库连接配置，序列化字段顺序与 Java 版 `.dbpass` 完全一致。
///
/// 四个数据库字段允许缺失：旧版 Java 可能只写入 `firstInstallDate`/`lastBootTime`
/// （时间戳配置），读取时按空串兼容，避免整份配置解析失败。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DbPassConfig {
    /// 数据库名（`dbName`）。
    #[serde(default)]
    pub db_name: String,
    /// 数据库用户名（`dbUser`）。
    #[serde(default)]
    pub db_user: String,
    /// 数据库密码（`dbPassword`）。
    #[serde(default)]
    pub db_password: String,
    /// SQLCipher 文件密码（`filePassword`）。
    #[serde(default)]
    pub file_password: String,
    /// 首次安装时间，Java `LocalDateTime.toString()` 格式（`firstInstallDate`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_install_date: Option<String>,
    /// 最近启动时间，Java `LocalDateTime.toString()` 格式（`lastBootTime`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_boot_time: Option<String>,
}

impl fmt::Debug for DbPassConfig {
    /// 输出调试表示，数据库密码与文件密码脱敏为 `<redacted>`，其余字段保持原值。
    ///
    /// 形参 `f`：目标格式化器；
    /// 返回值：写入格式化输出失败时返回格式化错误。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DbPassConfig")
            .field("db_name", &self.db_name)
            .field("db_user", &self.db_user)
            .field("db_password", &"<redacted>")
            .field("file_password", &"<redacted>")
            .field("first_install_date", &self.first_install_date)
            .field("last_boot_time", &self.last_boot_time)
            .finish()
    }
}

/// `.dbpass` 文件读写入口。
pub struct DbPassStore {
    /// 目标文件路径（通常为 `data/.dbpass`）。
    pub path: PathBuf,
}

impl DbPassStore {
    /// 创建指向 `path` 的存储实例。
    ///
    /// 形参 `path`：`.dbpass` 文件路径，接受任意可转换为 [`PathBuf`] 的值。
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// 读取并解密配置。
    ///
    /// 文件缺失、内容为空、解密失败或 JSON 解析失败时返回 `None`，不向上层暴露错误。
    pub fn read(&self) -> Option<DbPassConfig> {
        let stored = fs::read_to_string(&self.path).ok()?;
        let json = decode_stored(&stored)?;
        serde_json::from_str(&json).ok()
    }

    /// 序列化并加密写入配置，写入后文件以 `v2:` 开头。
    ///
    /// 自动创建父目录，并通过「同目录临时文件 + 重命名」避免目标文件出现半写状态。
    ///
    /// 形参 `cfg`：待持久化的配置。
    pub fn write(&self, cfg: &DbPassConfig) -> Result<(), AppError> {
        let json = serde_json::to_string(cfg)
            .map_err(|error| AppError::internal(format!("序列化数据库配置失败：{error}")))?;
        let stored = encode_v2(&json)?;

        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .map_err(|error| AppError::internal(format!("创建数据库配置目录失败：{error}")))?;
        }

        let temp_path = temp_sibling(&self.path);
        let write_result = fs::File::create(&temp_path).and_then(|mut file| {
            file.write_all(stored.as_bytes())
                .and_then(|()| file.sync_all())
        });
        if let Err(error) = write_result {
            let _ = fs::remove_file(&temp_path);
            return Err(AppError::internal(format!(
                "写入临时数据库配置失败：{error}"
            )));
        }

        // `std::fs::rename` 在 Windows 上使用 MoveFileEx，原子替换已存在的目标；
        // 先删除再重命名会在重命名失败时丢失原配置，因此直接重命名。
        if let Err(error) = fs::rename(&temp_path, &self.path) {
            let _ = fs::remove_file(&temp_path);
            return Err(AppError::internal(format!(
                "替换数据库配置文件失败：{error}"
            )));
        }
        Ok(())
    }
}

/// 将 JSON 文本加密为 `v2:` + Base64(IV || 密文 || tag)。
///
/// 形参 `json`：待加密的配置 JSON 文本。
pub fn encode_v2(json: &str) -> Result<String, AppError> {
    let key = derive_aes_key(32)?;
    let payload = aes_gcm_encrypt(&key, json.as_bytes())?;
    Ok(format!("v2:{}", b64_encode(&payload)))
}

/// 解密 `.dbpass` 文件内容，返回配置 JSON 文本。
///
/// 先去除首尾 `<= U+0020` 的字符；`v2:` 前缀按 AES-256-GCM 解密，否则按旧版
/// Base64 + AES-128-ECB/PKCS#5 解密。任何失败均返回 `None`。
///
/// 形参 `stored`：文件原始内容。
pub fn decode_stored(stored: &str) -> Option<String> {
    let stored = java_trim(stored);
    if stored.is_empty() {
        return None;
    }
    if let Some(encoded) = stored.strip_prefix("v2:") {
        let payload = b64_decode_java(encoded).ok()?;
        let key = derive_aes_key(32).ok()?;
        let plaintext = aes_gcm_decrypt(&key, &payload).ok()?;
        String::from_utf8(plaintext).ok()
    } else {
        let ciphertext = b64_decode_java(stored).ok()?;
        let key = derive_aes_key(16).ok()?;
        let plaintext = aes_ecb_decrypt_pkcs5(&key, &ciphertext)?;
        String::from_utf8(plaintext).ok()
    }
}

/// 生成与目标文件同目录的临时文件名，避免跨卷重命名。
///
/// 形参 `path`：最终目标文件路径。
fn temp_sibling(path: &Path) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut name = path
        .file_name()
        .map_or_else(OsString::new, |file_name| file_name.to_os_string());
    name.push(format!(".tmp.{}.{sequence}", std::process::id()));
    path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::{DbPassConfig, DbPassStore, encode_v2};
    use crate::crypto::{aes_ecb_encrypt_pkcs5, b64_encode, derive_aes_key};
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// 创建本测试独占的临时目录。
    ///
    /// 目录名包含进程号与自增序号，保证并行测试之间互不干扰。
    fn temp_dir() -> PathBuf {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("ol-core-dbpass-{}-{sequence}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 构造覆盖全部字段的样例配置，首装时间故意省略秒。
    fn sample_config() -> DbPassConfig {
        DbPassConfig {
            db_name: "optilabel".to_owned(),
            db_user: "sa".to_owned(),
            db_password: "db-pass".to_owned(),
            file_password: "file-pass".to_owned(),
            first_install_date: Some("2026-12-21T08:30".to_owned()),
            last_boot_time: Some("2026-12-21T09:05:12".to_owned()),
        }
    }

    #[test]
    fn should_roundtrip_v2_dbpass() {
        let dir = temp_dir();
        // 目标目录尚不存在，写入时应自动创建父目录。
        let path = dir.join("nested").join(".dbpass");
        let store = DbPassStore::new(path.clone());
        let config = sample_config();

        store.write(&config).unwrap();
        let stored = fs::read_to_string(&path).unwrap();
        assert!(stored.starts_with("v2:"));
        assert!(!stored.contains('\n'));
        assert_eq!(store.read(), Some(config));

        // 可选字段为 None 时应省略，读回仍相等。
        let minimal = DbPassConfig {
            first_install_date: None,
            last_boot_time: None,
            ..sample_config()
        };
        store.write(&minimal).unwrap();
        assert_eq!(store.read(), Some(minimal));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn should_overwrite_existing_dbpass() {
        let dir = temp_dir();
        let path = dir.join(".dbpass");
        let store = DbPassStore::new(path.clone());
        store.write(&sample_config()).unwrap();

        // 目标文件已存在时必须原子替换成功，并读回第二次写入的配置。
        let mut second = sample_config();
        second.db_name = "second".to_owned();
        second.file_password = "second-pass".to_owned();
        store.write(&second).unwrap();
        assert_eq!(store.read(), Some(second));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn should_read_time_only_payload_with_empty_db_fields() {
        let dir = temp_dir();
        let path = dir.join(".dbpass");
        // 旧版 Java 只写入时间戳配置：四个数据库字段缺失时按空串兼容。
        let json =
            r#"{"firstInstallDate":"2026-12-21T08:30","lastBootTime":"2026-12-21T09:05:12"}"#;
        fs::write(&path, encode_v2(json).unwrap()).unwrap();

        let config = DbPassStore::new(path).read().unwrap();
        assert_eq!(config.db_name, "");
        assert_eq!(config.db_user, "");
        assert_eq!(config.db_password, "");
        assert_eq!(config.file_password, "");
        assert_eq!(
            config.first_install_date.as_deref(),
            Some("2026-12-21T08:30")
        );
        assert_eq!(
            config.last_boot_time.as_deref(),
            Some("2026-12-21T09:05:12")
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn should_read_legacy_ecb_dbpass_and_upgrade_on_write() {
        let dir = temp_dir();
        let path = dir.join(".dbpass");
        let config = sample_config();
        let json = serde_json::to_string(&config).unwrap();
        let ciphertext = aes_ecb_encrypt_pkcs5(&derive_aes_key(16).unwrap(), json.as_bytes());
        fs::write(&path, b64_encode(&ciphertext)).unwrap();

        let store = DbPassStore::new(path.clone());
        assert_eq!(store.read(), Some(config.clone()));

        // 写入即透明升级：文件带 `v2:` 前缀，再次读取结果相同。
        store.write(&config).unwrap();
        let stored = fs::read_to_string(&path).unwrap();
        assert!(stored.starts_with("v2:"));
        assert_eq!(store.read(), Some(config));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn should_return_none_for_garbage_file() {
        let dir = temp_dir();
        let path = dir.join(".dbpass");
        let store = DbPassStore::new(path.clone());

        // 缺失文件。
        assert_eq!(store.read(), None);

        // 非法 Base64。
        fs::write(&path, "这不是有效的配置内容!!!").unwrap();
        assert_eq!(store.read(), None);

        // 空白内容。
        fs::write(&path, "   \n\t ").unwrap();
        assert_eq!(store.read(), None);

        // 空文件。
        fs::write(&path, "").unwrap();
        assert_eq!(store.read(), None);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn should_serialize_config_with_camel_case_and_declaration_order() {
        assert_eq!(
            serde_json::to_string(&sample_config()).unwrap(),
            concat!(
                "{\"dbName\":\"optilabel\",\"dbUser\":\"sa\",\"dbPassword\":\"db-pass\",",
                "\"filePassword\":\"file-pass\",\"firstInstallDate\":\"2026-12-21T08:30\",",
                "\"lastBootTime\":\"2026-12-21T09:05:12\"}"
            )
        );
        let minimal = DbPassConfig {
            first_install_date: None,
            last_boot_time: None,
            ..sample_config()
        };
        assert_eq!(
            serde_json::to_string(&minimal).unwrap(),
            concat!(
                "{\"dbName\":\"optilabel\",\"dbUser\":\"sa\",\"dbPassword\":\"db-pass\",",
                "\"filePassword\":\"file-pass\"}"
            )
        );
    }

    #[test]
    fn should_redact_secrets_in_debug_output() {
        let config = sample_config();
        let output = format!("{config:?}");

        assert!(
            output.contains("<redacted>"),
            "调试输出应包含脱敏标记：{output}"
        );
        assert!(
            !output.contains("db-pass"),
            "调试输出不得包含数据库密码：{output}"
        );
        assert!(
            !output.contains("file-pass"),
            "调试输出不得包含文件密码：{output}"
        );
        for visible in ["DbPassConfig", "optilabel", "sa", "2026-12-21T08:30"] {
            assert!(
                output.contains(visible),
                "非密码字段应正常输出 {visible}：{output}"
            );
        }
    }

    #[test]
    fn should_return_none_for_tampered_legacy_padding() {
        let dir = temp_dir();
        let path = dir.join(".dbpass");
        let config = sample_config();
        let json = serde_json::to_string(&config).unwrap();
        let key = derive_aes_key(16).unwrap();
        let mut ciphertext = aes_ecb_encrypt_pkcs5(&key, json.as_bytes());
        let last = ciphertext.len() - 1;
        // 翻转末字节使 PKCS#5 填充非法，读取必须静默失败。
        ciphertext[last] ^= 0xFF;
        fs::write(&path, b64_encode(&ciphertext)).unwrap();

        let store = DbPassStore::new(path);
        assert_eq!(store.read(), None);

        fs::remove_dir_all(&dir).unwrap();
    }
}
