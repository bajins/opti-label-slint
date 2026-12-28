//! 系统配置服务：内存缓存 + 数据库持久化，并作为试用期记录的 TrialStore 适配器。
//!
//! 核心逻辑：构造时一次性载入 `system_config` 全表到内存（尽力而为，空表返回空
//! 缓存），读取走缓存；写入先 upsert 数据库、成功后同步缓存，保证应用内修改立即
//! 可见。窗口关闭行为采用三态语义：未配置或非法值返回 `None`，交由调用方询问。
//! 其余类型化访问器在缓存文本之上按 Java 原版口径解析：布尔按 `Boolean.parseBoolean`
//! （仅忽略大小写 `"true"` 为 true），裁剪与空白判定使用 `java_trim`/`java_is_blank`，
//! OCR 档位按指定引擎的支持集校验并在不支持时回退其默认档位；OCR 引擎或生效档位
//! 发生变化时通过注入的失效钩子通知上游（如销毁引擎池）。

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, RwLock};

use r2d2::{Pool, PooledConnection};
use r2d2_sqlite::SqliteConnectionManager;

use crate::db::DbError;
use crate::db::repo_system_config::SystemConfigRepo;
use crate::error::AppError;
use crate::javacompat::str::{java_is_blank, java_trim};
use crate::license_service::TrialStore;
use crate::model::{CloseAction, ModelTier, OcrEngineType, close_action_from_key};

/// 窗口关闭行为配置键；未配置表示每次关闭都询问。
pub const CLOSE_ACTION_KEY: &str = "window.close.action";

/// 默认打印机主键配置键。
pub const DEFAULT_PRINTER_ID_KEY: &str = "default_printer_id";

/// 默认打印模板主键配置键。
pub const DEFAULT_TEMPLATE_ID_KEY: &str = "default_template_id";

/// 默认打印机名称配置键。
pub const DEFAULT_PRINTER_NAME_KEY: &str = "default.printer.name";

/// 文件夹监控目录配置键。
pub const WATCH_DIRECTORY_KEY: &str = "watch_directory";

/// 文件夹监控开关配置键。
pub const WATCH_ENABLED_KEY: &str = "watch.enabled";

/// 识别后归档开关配置键。
pub const WATCH_ARCHIVE_ENABLED_KEY: &str = "watch.archive.enabled";

/// 识别后归档目录配置键。
pub const WATCH_ARCHIVE_DIRECTORY_KEY: &str = "watch.archive.directory";

/// OCR 识别引擎类型配置键。
pub const OCR_ENGINE_TYPE_KEY: &str = "ocr.engine.type";

/// OCR 模型档位配置键。
pub const OCR_MODEL_TIER_KEY: &str = "ocr.model.tier";

/// 模糊匹配相似度阈值配置键。
pub const OCR_FUZZY_THRESHOLD_KEY: &str = "ocr.fuzzy.threshold";

/// 二维码码内容净化开关配置键。
pub const QR_CONTENT_SANITIZE_KEY: &str = "qrcode.content.sanitize";

/// 标签模板图片存储根目录配置键。
pub const LABEL_TEMPLATE_STORAGE_DIR_KEY: &str = "label.template.storage.dir";

/// 模糊阈值缺失或非法时的默认值。
const DEFAULT_FUZZY_THRESHOLD: f64 = 0.6;

/// 标签模板图片存储根目录缺失或空白时的默认值。
const DEFAULT_LABEL_TEMPLATE_STORAGE_DIR: &str = "./data/label-templates";

/// OneOCR 原生文件在数据目录下的相对子目录名。
const ONEOCR_NATIVE_DIR: &str = "oneocr";

/// OneOCR 可用性判定要求的原生文件三件套。
const ONEOCR_NATIVE_FILES: [&str; 3] = ["oneocr.dll", "oneocr.onemodel", "onnxruntime.dll"];

/// 系统配置服务：连接池持久化 + 全量内存缓存 + OCR 池失效钩子。
pub struct SystemConfigService {
    /// SQLCipher 连接池。
    pool: Pool<SqliteConnectionManager>,
    /// 配置键值缓存（仅承载非 NULL 值）。
    cache: RwLock<HashMap<String, String>>,
    /// OCR 引擎或生效档位变化后的失效钩子；`None` 表示无上游池需要失效。
    invalidator: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl SystemConfigService {
    /// 创建服务并尽力载入全量配置；数据库为空或读取失败时缓存为空。
    ///
    /// 形参 `pool`：已迁移的 SQLCipher 连接池。
    pub fn new(pool: Pool<SqliteConnectionManager>) -> Self {
        Self::new_with_invalidator(pool, None)
    }

    /// 创建服务并注入 OCR 池失效钩子。
    ///
    /// 形参 `pool`：已迁移的 SQLCipher 连接池；
    /// 形参 `invalidator`：OCR 引擎或生效档位变化时调用的钩子，`None` 表示不通知。
    pub fn new_with_invalidator(
        pool: Pool<SqliteConnectionManager>,
        invalidator: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        let cache = load_cache(&pool);
        Self {
            pool,
            cache: RwLock::new(cache),
            invalidator,
        }
    }

    /// 读取配置值；键不存在或数据库值为 NULL 返回 `None`。
    ///
    /// 形参 `key`：配置键名。
    pub fn get(&self, key: &str) -> Option<String> {
        self.cache.read().ok()?.get(key).cloned()
    }

    /// 写入配置键值：先持久化，成功后同步缓存。
    ///
    /// 形参 `key`：配置键名；
    /// 形参 `value`：配置值文本。
    pub fn set(&self, key: &str, value: &str) -> Result<(), AppError> {
        let conn = self.connection()?;
        SystemConfigRepo(&conn).set(key, value)?;
        if let Ok(mut cache) = self.cache.write() {
            cache.insert(key.to_owned(), value.to_owned());
        }
        Ok(())
    }

    /// 写入可空配置值：`Some` 委托 [`Self::set`]；`None` 向数据库写入 NULL 并移除缓存。
    ///
    /// 形参 `key`：配置键名；
    /// 形参 `value`：配置值文本，`None` 表示清除该键的值。
    pub fn set_optional(&self, key: &str, value: Option<&str>) -> Result<(), AppError> {
        let Some(value) = value else {
            let conn = self.connection()?;
            SystemConfigRepo(&conn).set_optional(key, None)?;
            // 仅在数据库写入成功后移除缓存，避免写入失败导致缓存与数据库不一致。
            if let Ok(mut cache) = self.cache.write() {
                cache.remove(key);
            }
            return Ok(());
        };
        self.set(key, value)
    }

    /// 读取默认打印机主键；缺失、空白或非整数文本返回 `None`。
    pub fn get_default_printer_id(&self) -> Option<i64> {
        parse_optional_id(self.get(DEFAULT_PRINTER_ID_KEY))
    }

    /// 持久化默认打印机主键；`None` 清除配置。
    ///
    /// 形参 `id`：打印机配置主键。
    pub fn set_default_printer_id(&self, id: Option<i64>) -> Result<(), AppError> {
        let text = id.map(|value| value.to_string());
        self.set_optional(DEFAULT_PRINTER_ID_KEY, text.as_deref())
    }

    /// 读取默认打印模板主键；缺失、空白或非整数文本返回 `None`。
    pub fn get_default_template_id(&self) -> Option<i64> {
        parse_optional_id(self.get(DEFAULT_TEMPLATE_ID_KEY))
    }

    /// 持久化默认打印模板主键；`None` 清除配置。
    ///
    /// 形参 `id`：打印模板主键。
    pub fn set_default_template_id(&self, id: Option<i64>) -> Result<(), AppError> {
        let text = id.map(|value| value.to_string());
        self.set_optional(DEFAULT_TEMPLATE_ID_KEY, text.as_deref())
    }

    /// 读取默认打印机名称；未配置返回 `None`。
    pub fn get_default_printer_name(&self) -> Option<String> {
        self.get(DEFAULT_PRINTER_NAME_KEY)
    }

    /// 持久化默认打印机名称；`None` 清除配置。
    ///
    /// 形参 `name`：系统打印机名称。
    pub fn set_default_printer_name(&self, name: Option<&str>) -> Result<(), AppError> {
        self.set_optional(DEFAULT_PRINTER_NAME_KEY, name)
    }

    /// 读取文件夹监控目录；未配置返回 `None`。
    pub fn get_watch_directory(&self) -> Option<String> {
        self.get(WATCH_DIRECTORY_KEY)
    }

    /// 持久化文件夹监控目录。
    ///
    /// 形参 `path`：监控目录路径文本。
    pub fn set_watch_directory(&self, path: &str) -> Result<(), AppError> {
        self.set(WATCH_DIRECTORY_KEY, path)
    }

    /// 文件夹监控开关是否处于开启状态；按 Java `Boolean.parseBoolean` 解析。
    pub fn is_watch_enabled(&self) -> bool {
        parse_java_bool(self.get(WATCH_ENABLED_KEY).as_deref())
    }

    /// 持久化文件夹监控开关。
    ///
    /// 形参 `enabled`：是否开启监控。
    pub fn set_watch_enabled(&self, enabled: bool) -> Result<(), AppError> {
        self.set(WATCH_ENABLED_KEY, bool_text(enabled))
    }

    /// 识别后归档开关是否处于开启状态；按 Java `Boolean.parseBoolean` 解析。
    pub fn is_archive_enabled(&self) -> bool {
        parse_java_bool(self.get(WATCH_ARCHIVE_ENABLED_KEY).as_deref())
    }

    /// 持久化识别后归档开关。
    ///
    /// 形参 `enabled`：是否启用归档。
    pub fn set_archive_enabled(&self, enabled: bool) -> Result<(), AppError> {
        self.set(WATCH_ARCHIVE_ENABLED_KEY, bool_text(enabled))
    }

    /// 读取识别后归档目录；未配置返回 `None`（由调用方回退监控目录下的默认子目录）。
    pub fn get_archive_directory(&self) -> Option<String> {
        self.get(WATCH_ARCHIVE_DIRECTORY_KEY)
    }

    /// 持久化识别后归档目录；`None` 清除配置。
    ///
    /// 形参 `path`：归档目录路径文本。
    pub fn set_archive_directory(&self, path: Option<&str>) -> Result<(), AppError> {
        self.set_optional(WATCH_ARCHIVE_DIRECTORY_KEY, path)
    }

    /// 读取 OCR 识别引擎类型；未配置或非法值回退默认 `OneOcr`。
    pub fn get_ocr_engine_type(&self) -> OcrEngineType {
        OcrEngineType::from_key(self.get(OCR_ENGINE_TYPE_KEY).as_deref())
    }

    /// 持久化 OCR 识别引擎类型；引擎类型变化时调用失效钩子重建引擎池。
    ///
    /// 形参 `engine`：目标识别引擎。
    pub fn set_ocr_engine_type(&self, engine: OcrEngineType) -> Result<(), AppError> {
        let previous = self.get_ocr_engine_type();
        self.set(OCR_ENGINE_TYPE_KEY, engine.as_key())?;
        if previous != engine {
            self.notify_ocr_pool_invalidated();
        }
        Ok(())
    }

    /// 读取当前引擎下生效的 OCR 模型档位。
    pub fn get_ocr_model_tier(&self) -> ModelTier {
        self.get_ocr_model_tier_for(self.get_ocr_engine_type())
    }

    /// 读取指定引擎下生效的 OCR 模型档位：存档档位不受该引擎支持时回退其默认档位。
    ///
    /// 形参 `engine`：用于校验档位支持集的引擎。
    pub fn get_ocr_model_tier_for(&self, engine: OcrEngineType) -> ModelTier {
        let tier = ModelTier::from_key(self.get(OCR_MODEL_TIER_KEY).as_deref());
        if engine.supported_tiers().contains(&tier) {
            tier
        } else {
            engine.default_tier()
        }
    }

    /// 持久化 OCR 模型档位；当前引擎生效档位变化时调用失效钩子重建引擎池。
    ///
    /// 形参 `tier`：模型档位。
    pub fn set_ocr_model_tier(&self, tier: ModelTier) -> Result<(), AppError> {
        let previous = self.get_ocr_model_tier();
        self.set(OCR_MODEL_TIER_KEY, tier.as_key())?;
        if previous != self.get_ocr_model_tier() {
            self.notify_ocr_pool_invalidated();
        }
        Ok(())
    }

    /// 判断指定 OCR 引擎与档位在当前数据目录下是否可用。
    ///
    /// PaddleOCR 随应用分发，仅校验档位属于其支持集；OneOCR 要求档位为组件来源档位
    /// 且 `{data_dir}/oneocr/{SnippingTool|Photos}/` 下原生文件三件套均为文件
    /// （不探测 Appx 安装目录）。
    ///
    /// 形参 `engine`：待检查的引擎；
    /// 形参 `tier`：待检查的模型档位；
    /// 形参 `data_dir`：应用数据目录，OneOCR 原生文件位于其 `oneocr` 子目录。
    pub fn is_ocr_engine_available(
        &self,
        engine: OcrEngineType,
        tier: ModelTier,
        data_dir: &Path,
    ) -> bool {
        match engine {
            OcrEngineType::RustPaddleOcr => engine.supported_tiers().contains(&tier),
            OcrEngineType::OneOcr => {
                let Some(dir_name) = tier.oneocr_dir_name() else {
                    return false;
                };
                let native_dir = data_dir.join(ONEOCR_NATIVE_DIR).join(dir_name);
                ONEOCR_NATIVE_FILES
                    .iter()
                    .all(|file| native_dir.join(file).is_file())
            }
        }
    }

    /// 读取二维码码内容净化系统级开关；缺失或非法值回退 `false`。
    pub fn get_qr_content_sanitize(&self) -> bool {
        parse_java_bool(self.get(QR_CONTENT_SANITIZE_KEY).as_deref())
    }

    /// 持久化二维码码内容净化系统级开关。
    ///
    /// 形参 `sanitize`：是否启用净化剥离。
    pub fn set_qr_content_sanitize(&self, sanitize: bool) -> Result<(), AppError> {
        self.set(QR_CONTENT_SANITIZE_KEY, bool_text(sanitize))
    }

    /// 解析二维码码内容净化的最终生效策略：模板级覆盖非空时优先，否则取系统配置。
    ///
    /// 形参 `template_override`：模板级覆盖值，`None` 表示模板未设置。
    pub fn resolve_qr_content_sanitize(&self, template_override: Option<bool>) -> bool {
        match template_override {
            Some(value) => value,
            None => self.get_qr_content_sanitize(),
        }
    }

    /// 读取模糊匹配相似度阈值；缺失、空白或非法值回退 `0.6`，结果钳制到 `[0.0, 1.0]`。
    pub fn get_fuzzy_threshold(&self) -> f64 {
        let Some(raw) = self.get(OCR_FUZZY_THRESHOLD_KEY) else {
            return DEFAULT_FUZZY_THRESHOLD;
        };
        let trimmed = java_trim(&raw);
        if java_is_blank(trimmed) {
            return DEFAULT_FUZZY_THRESHOLD;
        }
        match trimmed.parse::<f64>() {
            // NaN 无法参与区间钳制且不属于有效阈值，按非法值回退默认。
            Ok(value) if !value.is_nan() => value.clamp(0.0, 1.0),
            _ => DEFAULT_FUZZY_THRESHOLD,
        }
    }

    /// 读取标签模板图片存储根目录；缺失或 Java 语义空白时回退 `./data/label-templates`。
    pub fn get_label_template_storage_dir(&self) -> String {
        match self.get(LABEL_TEMPLATE_STORAGE_DIR_KEY) {
            Some(value) if !java_is_blank(&value) => value,
            _ => DEFAULT_LABEL_TEMPLATE_STORAGE_DIR.to_owned(),
        }
    }

    /// 读取窗口关闭行为；未配置或非法值返回 `None`（首次需询问）。
    pub fn get_close_action(&self) -> Option<CloseAction> {
        close_action_from_key(self.get(CLOSE_ACTION_KEY).as_deref())
    }

    /// 持久化窗口关闭行为。
    ///
    /// 形参 `action`：用户选择的关闭行为。
    pub fn set_close_action(&self, action: CloseAction) -> Result<(), AppError> {
        self.set(CLOSE_ACTION_KEY, action.as_str())
    }

    /// 清除窗口关闭行为（恢复为首次询问）。
    ///
    /// 对应源 `setCloseAction(null)`：数据库值写 NULL 并同步移除缓存。
    pub fn clear_close_action(&self) -> Result<(), AppError> {
        self.set_optional(CLOSE_ACTION_KEY, None)
    }

    /// 调用注入的失效钩子，通知上游销毁并惰性重建 OCR 引擎池。
    fn notify_ocr_pool_invalidated(&self) {
        if let Some(invalidator) = &self.invalidator {
            invalidator();
        }
    }

    /// 从连接池取得连接；池等待超时等故障收敛为内部错误。
    fn connection(&self) -> Result<PooledConnection<SqliteConnectionManager>, AppError> {
        self.pool
            .get()
            .map_err(|error| AppError::from(DbError::Pool(error.to_string())))
    }
}

/// 按 Java `Boolean.parseBoolean` 语义解析布尔文本：仅忽略大小写等于 `"true"` 时为 true，
/// 其余（含 `None`、空白与非法文本）均为 false。
///
/// 形参 `value`：配置原始文本。
fn parse_java_bool(value: Option<&str>) -> bool {
    value.is_some_and(|text| text.eq_ignore_ascii_case("true"))
}

/// 将布尔值转为 Java `String.valueOf(boolean)` 风格的小写字面量。
///
/// 形参 `value`：待转换的布尔值。
fn bool_text(value: bool) -> &'static str {
    if value { "true" } else { "false" }
}

/// 将配置文本解析为可空主键：先按 Java `trim` 语义裁剪再解析十进制整数；
/// 缺失、空白或非法文本返回 `None`。
///
/// 形参 `raw`：配置原始文本。
fn parse_optional_id(raw: Option<String>) -> Option<i64> {
    let text = raw?;
    java_trim(&text).parse().ok()
}

impl TrialStore for SystemConfigService {
    /// 读取试用期冗余记录值。
    ///
    /// 形参 `key`：`first_install_date` 或 `last_boot_time`。
    fn get(&self, key: &str) -> Option<String> {
        SystemConfigService::get(self, key)
    }

    /// 写入试用期冗余记录；作为尽力而为的冗余写入，失败不阻断主流程。
    ///
    /// 形参 `key`：`first_install_date` 或 `last_boot_time`；
    /// 形参 `value`：待写入的时间文本。
    fn set(&self, key: &str, value: &str) {
        let _ = SystemConfigService::set(self, key, value);
    }
}

/// 载入 `system_config` 全量键值；连接或查询失败时返回空缓存。
///
/// 形参 `pool`：已迁移的 SQLCipher 连接池。
fn load_cache(pool: &Pool<SqliteConnectionManager>) -> HashMap<String, String> {
    let Ok(conn) = pool.get() else {
        return HashMap::new();
    };
    let Ok(mut statement) = conn.prepare(
        "SELECT config_key, config_value FROM system_config WHERE config_value IS NOT NULL",
    ) else {
        return HashMap::new();
    };
    let Ok(rows) = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    }) else {
        return HashMap::new();
    };
    rows.collect::<Result<HashMap<_, _>, _>>()
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{
        CLOSE_ACTION_KEY, DEFAULT_PRINTER_ID_KEY, DEFAULT_PRINTER_NAME_KEY,
        DEFAULT_TEMPLATE_ID_KEY, LABEL_TEMPLATE_STORAGE_DIR_KEY, OCR_ENGINE_TYPE_KEY,
        OCR_FUZZY_THRESHOLD_KEY, OCR_MODEL_TIER_KEY, QR_CONTENT_SANITIZE_KEY, SystemConfigService,
        WATCH_ARCHIVE_DIRECTORY_KEY, WATCH_ARCHIVE_ENABLED_KEY, WATCH_DIRECTORY_KEY,
        WATCH_ENABLED_KEY,
    };
    use crate::db::repo_system_config::SystemConfigRepo;
    use crate::license_service::TrialStore;
    use crate::model::{CloseAction, ModelTier, OcrEngineType};
    use crate::service::test_support::{cleanup, setup_database};

    /// 创建本测试独占的临时目录（命名含进程号与自增序号，避免并行测试冲突）。
    ///
    /// 形参 `label`：目录用途标识，拼入目录名便于识别残留。
    fn create_temp_dir(label: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("ol-{label}-{}-{sequence}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn should_expose_java_compatible_config_keys() {
        assert_eq!(CLOSE_ACTION_KEY, "window.close.action");
        assert_eq!(DEFAULT_PRINTER_ID_KEY, "default_printer_id");
        assert_eq!(DEFAULT_TEMPLATE_ID_KEY, "default_template_id");
        assert_eq!(DEFAULT_PRINTER_NAME_KEY, "default.printer.name");
        assert_eq!(WATCH_DIRECTORY_KEY, "watch_directory");
        assert_eq!(WATCH_ENABLED_KEY, "watch.enabled");
        assert_eq!(WATCH_ARCHIVE_ENABLED_KEY, "watch.archive.enabled");
        assert_eq!(WATCH_ARCHIVE_DIRECTORY_KEY, "watch.archive.directory");
        assert_eq!(OCR_ENGINE_TYPE_KEY, "ocr.engine.type");
        assert_eq!(OCR_MODEL_TIER_KEY, "ocr.model.tier");
        assert_eq!(OCR_FUZZY_THRESHOLD_KEY, "ocr.fuzzy.threshold");
        assert_eq!(QR_CONTENT_SANITIZE_KEY, "qrcode.content.sanitize");
        assert_eq!(LABEL_TEMPLATE_STORAGE_DIR_KEY, "label.template.storage.dir");
    }

    #[test]
    fn should_expose_typed_config_defaults() {
        let (dir, pool) = setup_database();
        let service = SystemConfigService::new(pool.clone());

        assert!(!service.is_watch_enabled());
        assert!(!service.is_archive_enabled());
        assert_eq!(service.get_watch_directory(), None);
        assert_eq!(service.get_archive_directory(), None);
        assert_eq!(service.get_ocr_engine_type(), OcrEngineType::OneOcr);
        assert_eq!(service.get_ocr_model_tier(), ModelTier::SnippingTool);
        assert_eq!(
            service.get_ocr_model_tier_for(OcrEngineType::RustPaddleOcr),
            ModelTier::V6Small
        );
        assert!(!service.get_qr_content_sanitize());
        assert!((service.get_fuzzy_threshold() - 0.6).abs() < f64::EPSILON);
        assert_eq!(
            service.get_label_template_storage_dir(),
            "./data/label-templates"
        );
        assert_eq!(service.get_default_printer_id(), None);
        assert_eq!(service.get_default_template_id(), None);
        assert_eq!(service.get_default_printer_name(), None);
        assert_eq!(service.get_close_action(), None);

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_parse_and_clamp_config_values() {
        let (dir, pool) = setup_database();
        let service = SystemConfigService::new(pool.clone());

        service.set("ocr.fuzzy.threshold", " 0.8 ").unwrap();
        assert!((service.get_fuzzy_threshold() - 0.8).abs() < 1e-12);
        service.set("ocr.fuzzy.threshold", "1.5").unwrap();
        assert!((service.get_fuzzy_threshold() - 1.0).abs() < f64::EPSILON);
        service.set("ocr.fuzzy.threshold", "-0.2").unwrap();
        assert_eq!(service.get_fuzzy_threshold(), 0.0);
        service.set("ocr.fuzzy.threshold", "bad").unwrap();
        assert!((service.get_fuzzy_threshold() - 0.6).abs() < f64::EPSILON);
        service.set("ocr.fuzzy.threshold", " ").unwrap();
        assert!((service.get_fuzzy_threshold() - 0.6).abs() < f64::EPSILON);

        service.set("ocr.engine.type", "bad").unwrap();
        assert_eq!(service.get_ocr_engine_type(), OcrEngineType::OneOcr);

        service.set("watch.enabled", "TRUE").unwrap();
        assert!(service.is_watch_enabled());
        service.set("watch.enabled", "yes").unwrap();
        assert!(!service.is_watch_enabled());

        service.set("default_printer_id", "abc").unwrap();
        assert_eq!(service.get_default_printer_id(), None);
        service.set("default_template_id", " 12 ").unwrap();
        assert_eq!(service.get_default_template_id(), Some(12));

        service.set("label.template.storage.dir", "  ").unwrap();
        assert_eq!(
            service.get_label_template_storage_dir(),
            "./data/label-templates"
        );
        // U+3000 属 Java 空白，按 java_is_blank 回退默认目录；NBSP 不属 Java 空白，原样保留。
        service
            .set("label.template.storage.dir", "\u{3000}")
            .unwrap();
        assert_eq!(
            service.get_label_template_storage_dir(),
            "./data/label-templates"
        );
        service
            .set("label.template.storage.dir", "\u{00A0}")
            .unwrap();
        assert_eq!(service.get_label_template_storage_dir(), "\u{00A0}");

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_set_and_clear_optional_values_with_cache() {
        let (dir, pool) = setup_database();
        let service = SystemConfigService::new(pool.clone());

        service.set_optional("custom.optional", Some("v")).unwrap();
        assert_eq!(service.get("custom.optional").as_deref(), Some("v"));
        let persisted = SystemConfigService::new(pool.clone());
        assert_eq!(persisted.get("custom.optional").as_deref(), Some("v"));
        drop(persisted);

        service.set_optional("custom.optional", None).unwrap();
        assert_eq!(service.get("custom.optional"), None);
        let reloaded = SystemConfigService::new(pool.clone());
        assert_eq!(reloaded.get("custom.optional"), None);
        // 行仍存在且值为 SQL NULL（upsert 为 NULL 而非删除行）。
        {
            let conn = pool.get().unwrap();
            let row: (i64, Option<String>) = conn
                .query_row(
                    "SELECT COUNT(*), MAX(config_value) FROM system_config WHERE config_key = ?1",
                    ["custom.optional"],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(row, (1, None));
        }

        service.set_default_printer_name(Some("Printer A")).unwrap();
        assert_eq!(
            service.get_default_printer_name().as_deref(),
            Some("Printer A")
        );
        service.set_default_printer_name(None).unwrap();
        assert_eq!(service.get_default_printer_name(), None);

        service.set_default_printer_id(Some(5)).unwrap();
        assert_eq!(service.get_default_printer_id(), Some(5));
        service.set_default_printer_id(None).unwrap();
        assert_eq!(service.get_default_printer_id(), None);
        service.set_default_template_id(Some(9)).unwrap();
        assert_eq!(service.get_default_template_id(), Some(9));

        service.set_watch_directory(r"C:\watch").unwrap();
        assert_eq!(service.get_watch_directory().as_deref(), Some(r"C:\watch"));
        service.set_watch_enabled(true).unwrap();
        assert!(service.is_watch_enabled());
        assert_eq!(service.get("watch.enabled").as_deref(), Some("true"));
        service.set_archive_enabled(true).unwrap();
        assert!(service.is_archive_enabled());
        service.set_archive_directory(Some(r"C:\archive")).unwrap();
        assert_eq!(
            service.get_archive_directory().as_deref(),
            Some(r"C:\archive")
        );
        service.set_archive_directory(None).unwrap();
        assert_eq!(service.get_archive_directory(), None);

        service.set_qr_content_sanitize(true).unwrap();
        assert!(service.get_qr_content_sanitize());
        assert_eq!(
            service.get("qrcode.content.sanitize").as_deref(),
            Some("true")
        );

        drop(reloaded);
        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_check_ocr_engine_availability_by_tier_and_native_files() {
        let (dir, pool) = setup_database();
        let service = SystemConfigService::new(pool.clone());
        let data_dir = create_temp_dir("ocr-avail");

        assert!(service.is_ocr_engine_available(
            OcrEngineType::RustPaddleOcr,
            ModelTier::V6Tiny,
            &data_dir
        ));
        assert!(service.is_ocr_engine_available(
            OcrEngineType::RustPaddleOcr,
            ModelTier::V6Small,
            &data_dir
        ));
        assert!(service.is_ocr_engine_available(
            OcrEngineType::RustPaddleOcr,
            ModelTier::V6Medium,
            &data_dir
        ));
        assert!(!service.is_ocr_engine_available(
            OcrEngineType::RustPaddleOcr,
            ModelTier::SnippingTool,
            &data_dir
        ));
        assert!(!service.is_ocr_engine_available(
            OcrEngineType::RustPaddleOcr,
            ModelTier::Photos,
            &data_dir
        ));

        // 空数据目录下 OneOCR 各档位均不可用。
        assert!(!service.is_ocr_engine_available(
            OcrEngineType::OneOcr,
            ModelTier::SnippingTool,
            &data_dir
        ));
        assert!(!service.is_ocr_engine_available(
            OcrEngineType::OneOcr,
            ModelTier::Photos,
            &data_dir
        ));
        assert!(!service.is_ocr_engine_available(
            OcrEngineType::OneOcr,
            ModelTier::V6Small,
            &data_dir
        ));

        let native_dir = data_dir.join("oneocr").join("SnippingTool");
        fs::create_dir_all(&native_dir).unwrap();
        fs::write(native_dir.join("oneocr.dll"), b"").unwrap();
        fs::write(native_dir.join("oneocr.onemodel"), b"").unwrap();
        // 三件套缺一不可。
        assert!(!service.is_ocr_engine_available(
            OcrEngineType::OneOcr,
            ModelTier::SnippingTool,
            &data_dir
        ));
        fs::write(native_dir.join("onnxruntime.dll"), b"").unwrap();
        assert!(service.is_ocr_engine_available(
            OcrEngineType::OneOcr,
            ModelTier::SnippingTool,
            &data_dir
        ));
        assert!(!service.is_ocr_engine_available(
            OcrEngineType::OneOcr,
            ModelTier::Photos,
            &data_dir
        ));
        assert!(!service.is_ocr_engine_available(
            OcrEngineType::OneOcr,
            ModelTier::V6Small,
            &data_dir
        ));

        drop(service);
        drop(pool);
        cleanup(&dir);
        fs::remove_dir_all(&data_dir).unwrap();
    }

    #[test]
    fn should_invalidate_ocr_pool_only_on_effective_change() {
        let (dir, pool) = setup_database();
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let invalidator: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        let service = SystemConfigService::new_with_invalidator(pool.clone(), Some(invalidator));

        assert_eq!(service.get_ocr_engine_type(), OcrEngineType::OneOcr);
        assert_eq!(service.get_ocr_model_tier(), ModelTier::SnippingTool);

        service.set_ocr_engine_type(OcrEngineType::OneOcr).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // 引擎切换：当前生效档位由 SnippingTool 变为 V6Small，触发一次失效。
        service
            .set_ocr_engine_type(OcrEngineType::RustPaddleOcr)
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(service.get_ocr_model_tier(), ModelTier::V6Small);

        // Paddle 不支持 Photos，生效档位仍为 V6Small，不触发失效。
        service.set_ocr_model_tier(ModelTier::Photos).unwrap();
        assert_eq!(service.get_ocr_model_tier(), ModelTier::V6Small);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        service.set_ocr_model_tier(ModelTier::V6Tiny).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(service.get_ocr_model_tier(), ModelTier::V6Tiny);

        // 重复写入相同档位不触发失效。
        service.set_ocr_model_tier(ModelTier::V6Tiny).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // 切回 OneOcr：生效档位由 V6Tiny 变为 SnippingTool，触发失效。
        service.set_ocr_engine_type(OcrEngineType::OneOcr).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(service.get_ocr_model_tier(), ModelTier::SnippingTool);

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_resolve_tier_for_engine_with_fallback() {
        let (dir, pool) = setup_database();
        let service = SystemConfigService::new(pool.clone());

        service.set("ocr.model.tier", "PHOTOS").unwrap();
        assert_eq!(
            service.get_ocr_model_tier_for(OcrEngineType::RustPaddleOcr),
            ModelTier::V6Small
        );
        assert_eq!(
            service.get_ocr_model_tier_for(OcrEngineType::OneOcr),
            ModelTier::Photos
        );

        service.set("ocr.model.tier", "V6_TINY").unwrap();
        assert_eq!(
            service.get_ocr_model_tier_for(OcrEngineType::OneOcr),
            ModelTier::SnippingTool
        );

        service.set("ocr.model.tier", "bad").unwrap();
        assert_eq!(
            service.get_ocr_model_tier_for(OcrEngineType::RustPaddleOcr),
            ModelTier::V6Small
        );
        assert_eq!(
            service.get_ocr_model_tier_for(OcrEngineType::OneOcr),
            ModelTier::SnippingTool
        );

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_resolve_qr_sanitize_override() {
        let (dir, pool) = setup_database();
        let service = SystemConfigService::new(pool.clone());

        assert!(!service.resolve_qr_content_sanitize(None));
        assert!(service.resolve_qr_content_sanitize(Some(true)));

        service.set_qr_content_sanitize(true).unwrap();
        assert!(service.resolve_qr_content_sanitize(None));
        assert!(!service.resolve_qr_content_sanitize(Some(false)));

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_persist_close_action_and_cache() {
        let (dir, pool) = setup_database();
        let service = SystemConfigService::new(pool.clone());
        assert_eq!(service.get_close_action(), None);
        assert_eq!(service.get(CLOSE_ACTION_KEY), None);

        service.set_close_action(CloseAction::Exit).unwrap();
        assert_eq!(service.get_close_action(), Some(CloseAction::Exit));
        assert_eq!(service.get(CLOSE_ACTION_KEY).as_deref(), Some("EXIT"));

        // 数据库中的持久值使用枚举名称。
        {
            let conn = pool.get().unwrap();
            let stored = SystemConfigRepo(&conn).get(CLOSE_ACTION_KEY).unwrap();
            assert_eq!(stored.as_deref(), Some("EXIT"));
        }

        // 新实例从数据库加载缓存，语义与旧实例一致。
        let reloaded = SystemConfigService::new(pool.clone());
        assert_eq!(reloaded.get_close_action(), Some(CloseAction::Exit));

        // 清除关闭行为：数据库写 NULL、缓存同步移除，恢复首次询问。
        reloaded.clear_close_action().unwrap();
        assert_eq!(reloaded.get_close_action(), None);
        assert_eq!(reloaded.get(CLOSE_ACTION_KEY), None);
        {
            let conn = pool.get().unwrap();
            assert_eq!(SystemConfigRepo(&conn).get(CLOSE_ACTION_KEY).unwrap(), None);
        }

        // 持久值容错解析：小写与首尾空白仍能识别。
        {
            let conn = pool.get().unwrap();
            SystemConfigRepo(&conn)
                .set(CLOSE_ACTION_KEY, " Exit ")
                .unwrap();
        }
        let tolerant = SystemConfigService::new(pool.clone());
        assert_eq!(tolerant.get_close_action(), Some(CloseAction::Exit));

        drop(tolerant);
        drop(reloaded);
        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_roundtrip_trial_store() {
        let (dir, pool) = setup_database();
        let service = Arc::new(SystemConfigService::new(pool.clone()));
        let store: Arc<dyn TrialStore> = service.clone();

        store.set("first_install_date", "2026-12-21T10:00:00");
        assert_eq!(
            store.get("first_install_date").as_deref(),
            Some("2026-12-21T10:00:00")
        );

        // 写入已持久化：新建服务实例可从数据库加载。
        let reloaded = SystemConfigService::new(pool.clone());
        assert_eq!(
            TrialStore::get(&reloaded, "first_install_date").as_deref(),
            Some("2026-12-21T10:00:00")
        );

        drop(reloaded);
        drop(store);
        drop(service);
        drop(pool);
        cleanup(&dir);
    }
}
