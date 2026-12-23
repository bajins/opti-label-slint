//! 真实引擎门控集成测试：PaddleOCR / OneOCR 原生模型与源项目标签图片。
//!
//! 覆盖三层：① `PaddlePool` 直接识别源图片；② `OneOcrPool` 直接识别源图片；
//! ③ 真实引擎 + 临时 SQLCipher 库 + 真实模板/供应商/物料服务 + 真实管线端到端匹配，
//! 验证「原生识别 → 规则提取 → 落库 → 事件」闭环。全部用例 `#[ignore]`，默认 CI 跳过。
//! 资源门控：`OL_PADDLE_MODEL_DIR`（默认源项目模型目录）、`OL_ONEOCR_DIR`（默认源项目
//! data 目录）、`OL_OCR_TEST_IMAGE`（默认源项目 `1.jpg`）；显式配置但资源缺失直接失败，
//! 未显式配置且默认资源不存在时打印跳过原因并返回，避免阻断普通测试。
//! 源项目目录只读：模型与图片仅被读取，不写入任何源项目路径。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::NaiveDateTime;
use ol_core::db::{DbPool, open_pool, run_migrations, validate_db_open};
use ol_core::javacompat::datetime::JavaTz;
use ol_core::model::label::{
    OcrLabelSup, OcrLabelSupMtrl, OcrLabelTpl, OcrLabelTplRule, OcrLabelTplSup,
};
use ol_core::model::ocr::LogStatus;
use ol_core::model::{ModelTier, OcrEngineType, SYSTEM_ACTOR};
use ol_core::service::ocr_image::OcrImageService;
use ol_core::service::ocr_label_sup::OcrLabelSupService;
use ol_core::service::ocr_label_sup_mtrl::OcrLabelSupMtrlService;
use ol_core::service::ocr_label_tpl::OcrLabelTplService;
use ol_core::service::ocr_log::OcrLogService;
use ol_core::service::system_config::SystemConfigService;
use ol_ocr::barcode::RxingScanner;
use ol_ocr::engine::{OneOcrPool, PaddlePool, oneocr};
use ol_ocr::events::{OcrDoneEvent, OcrEventSink};
use ol_ocr::pipeline::{
    DEFAULT_BARCODE_JOIN_TIMEOUT, DefaultEngineRouter, MtrlLookup, OcrDependencies,
    OcrEngineRouter, OcrLogStore, OcrPipeline, SystemConfigPort, TemplateCatalog,
};

/// 源项目模型目录（只读）。
const SOURCE_PADDLE_MODEL_DIR: &str = "E:/projects/opti-label/data/paddleocr/models";
/// 源项目 OneOCR 数据目录（其下 `oneocr/SnippingTool`、`oneocr/Photos` 为三件套，只读）。
const SOURCE_ONEOCR_DATA_DIR: &str = "E:/projects/opti-label/data";
/// 源项目默认测试图片（只读）。
const SOURCE_TEST_IMAGE: &str = "E:/projects/opti-label/src/test/resources/images/1.jpg";

/// 返回 PaddleOCR 数据根目录（模型位于其下 `paddleocr/models`）。
///
/// 优先级：`OL_PADDLE_MODEL_DIR` → 源项目模型目录。显式配置的目录必须存在，
/// 否则直接 panic；默认目录不存在时返回 `None` 由调用方跳过。
fn paddle_data_dir() -> Option<PathBuf> {
    let (model_dir, explicit) = match std::env::var_os("OL_PADDLE_MODEL_DIR") {
        Some(value) => (PathBuf::from(value), true),
        None => (PathBuf::from(SOURCE_PADDLE_MODEL_DIR), false),
    };
    if !model_dir.is_dir() {
        assert!(
            !explicit,
            "OL_PADDLE_MODEL_DIR 指向的模型目录不存在: {}",
            model_dir.display()
        );
        eprintln!("跳过：PaddleOCR 模型目录不存在: {}", model_dir.display());
        return None;
    }
    model_dir
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
}

/// 返回 OneOCR 数据根目录（原生文件位于其下 `oneocr`）。
///
/// 优先级：`OL_ONEOCR_DIR` → 源项目 data 目录。显式配置时必须能找到指定档位的三件套，
/// 否则直接 panic；默认目录找不到时返回 `None` 由调用方跳过。
fn oneocr_data_dir(tier: ModelTier) -> Option<PathBuf> {
    let (data_dir, explicit) = match std::env::var_os("OL_ONEOCR_DIR") {
        Some(value) => (PathBuf::from(value), true),
        None => (PathBuf::from(SOURCE_ONEOCR_DATA_DIR), false),
    };
    let found = oneocr::find_native_dir(&data_dir, tier);
    if found.is_none() {
        assert!(
            !explicit,
            "OL_ONEOCR_DIR 下未找到 OneOCR 三件套（档位 {}）: {}",
            tier.as_key(),
            data_dir.display()
        );
        eprintln!(
            "跳过：未找到 OneOCR 原生文件（档位 {}）: {}",
            tier.as_key(),
            data_dir.display()
        );
        return None;
    }
    Some(data_dir)
}

/// 返回测试图片路径。
///
/// 优先级：`OL_OCR_TEST_IMAGE` → `OL_PADDLE_IMAGE`/`OL_ONEOCR_IMAGE` → 源项目 `1.jpg`。
/// 显式配置但文件不存在直接 panic；默认图片不存在时返回 `None` 由调用方跳过。
fn test_image() -> Option<PathBuf> {
    let explicit = std::env::var_os("OL_OCR_TEST_IMAGE")
        .or_else(|| std::env::var_os("OL_PADDLE_IMAGE"))
        .or_else(|| std::env::var_os("OL_ONEOCR_IMAGE"));
    let (image, explicit) = match explicit {
        Some(value) => (PathBuf::from(value), true),
        None => (PathBuf::from(SOURCE_TEST_IMAGE), false),
    };
    if !image.is_file() {
        assert!(!explicit, "显式指定的测试图片不存在: {}", image.display());
        eprintln!("跳过：测试图片不存在: {}", image.display());
        return None;
    }
    Some(image)
}

/// 创建本测试独占的临时目录（`%TEMP%/ol-ocr-real-<label>-<pid>-<seq>`）。
///
/// 形参 `label`：用途标识，拼入目录名便于识别残留。
fn temp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "ol-ocr-real-{label}-{}-{sequence}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// 删除临时目录；Windows 句柄延迟释放时短间隔重试。
///
/// 形参 `dir`：待删除目录。
fn cleanup(dir: &Path) {
    for _ in 0..100 {
        if fs::remove_dir_all(dir).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    fs::remove_dir_all(dir).unwrap();
}

/// 创建已迁移的临时 SQLCipher 数据库并返回目录与连接池。
///
/// 形参 `label`：用途标识，拼入目录名。
fn setup_database(label: &str) -> (PathBuf, DbPool) {
    let dir = temp_dir(label);
    let path = dir.join("real.db");
    validate_db_open(&path, "real-key").unwrap();
    let pool = open_pool(&path, "real-key").unwrap();
    {
        let mut conn = pool.get().unwrap();
        run_migrations(&mut conn).unwrap();
    }
    (dir, pool)
}

/// 测试事件端口：记录已发布事件。
#[derive(Default)]
struct RecordingSink {
    /// 已发布事件。
    events: Mutex<Vec<OcrDoneEvent>>,
}

impl RecordingSink {
    /// 返回已发布事件数量。
    fn len(&self) -> usize {
        self.events.lock().unwrap().len()
    }
}

impl OcrEventSink for RecordingSink {
    /// 记录事件。
    ///
    /// 形参 `event`：识别完成事件。
    fn publish(&self, event: OcrDoneEvent) {
        self.events.lock().unwrap().push(event);
    }
}

#[test]
#[ignore = "需要真实 PaddleOCR 模型与源项目测试图片"]
fn should_recognize_source_image_with_real_paddle_pool() {
    let Some(data_dir) = paddle_data_dir() else {
        return;
    };
    let Some(image) = test_image() else {
        return;
    };
    let pool = PaddlePool::new(data_dir.clone());
    pool.warm_up(ModelTier::V6Small)
        .unwrap_or_else(|error| panic!("PaddleOCR 模型加载失败: {error}"));
    let blocks = pool
        .recognize_file(&image, ModelTier::V6Small)
        .expect("真实模型识别源图片");
    assert!(!blocks.is_empty(), "真实模型应识别出文本行");
    assert!(blocks.iter().any(|block| !block.text.trim().is_empty()));
    eprintln!(
        "PaddleOCR 识别行数: {}（数据根目录: {}）",
        blocks.len(),
        data_dir.display()
    );
    pool.invalidate();
}

#[test]
#[ignore = "需要本机 OneOCR 原生文件与源项目测试图片"]
fn should_recognize_source_image_with_real_oneocr_pool() {
    let Some(data_dir) = oneocr_data_dir(ModelTier::SnippingTool) else {
        return;
    };
    let Some(image) = test_image() else {
        return;
    };
    let pool = OneOcrPool::new(data_dir.clone());
    pool.warm_up(ModelTier::SnippingTool)
        .unwrap_or_else(|error| panic!("OneOCR 引擎加载失败: {error}"));
    let blocks = pool
        .recognize_file(&image, ModelTier::SnippingTool)
        .expect("真实 OneOCR 识别源图片");
    assert!(!blocks.is_empty(), "真实 OneOCR 应识别出文本行");
    assert!(blocks.iter().any(|block| !block.text.trim().is_empty()));
    eprintln!(
        "OneOCR 识别行数: {}（数据目录: {}）",
        blocks.len(),
        data_dir.display()
    );
    pool.invalidate();
}

/// 构造任意全文匹配模板并关联启用供应商：`(?s:.*)` 写入 OCR 主规则，
/// `sup_mtrl_code` 的文字轨表达式 `$0` 取整段 OCR 原文，保证任意非空识别结果命中。
///
/// 形参 `sup`：已落库的启用供应商。
fn sample_template(sup: &OcrLabelSup) -> OcrLabelTpl {
    OcrLabelTpl {
        id: 0,
        code: "TPL-REAL".to_owned(),
        name: "真实引擎模板".to_owned(),
        image_path: None,
        priority: 10,
        enabled: true,
        ocr_match_rule: Some("(?s:.*)".to_owned()),
        qrcode_match_rule: None,
        qrcode_content_sanitize: None,
        remark: None,
        created_by: String::new(),
        created_at: String::new(),
        updated_by: String::new(),
        updated_at: String::new(),
        rules: vec![OcrLabelTplRule {
            id: 0,
            template_id: 0,
            target_field: "sup_mtrl_code".to_owned(),
            ocr_expression: Some("$0".to_owned()),
            escape_expression: None,
            qrcode_expression: None,
            enabled: true,
            remark: None,
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        }],
        sups: vec![OcrLabelTplSup {
            id: 0,
            template_id: 0,
            sup_id: sup.id,
            priority: Some(1),
            identifier: None,
            feature_rule: None,
            sup: Some(sup.clone()),
            remark: None,
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        }],
    }
}

/// 真实业务服务集合：管线直接消费真实模板/物料/日志/配置/图片服务。
struct RealServices {
    /// 系统配置服务。
    config: Arc<SystemConfigService>,
    /// 标签模板服务。
    templates: Arc<OcrLabelTplService>,
    /// 供应商物料服务。
    mtrls: Arc<OcrLabelSupMtrlService>,
    /// 识别日志服务。
    logs: Arc<OcrLogService>,
    /// 图片归档与读取服务。
    images: Arc<OcrImageService>,
}

/// 在临时库装配真实模板/供应商/物料/日志/图片服务，并写入样例数据。
///
/// 形参 `pool`：已迁移连接池；
/// 形参 `engine`：待写入系统配置的 OCR 引擎；
/// 形参 `tier`：待写入系统配置的模型档位。
fn setup_services(pool: DbPool, engine: OcrEngineType, tier: ModelTier) -> RealServices {
    let config = Arc::new(SystemConfigService::new(pool.clone()));
    config.set_ocr_engine_type(engine).unwrap();
    config.set_ocr_model_tier(tier).unwrap();
    let sup = OcrLabelSupService::new(pool.clone())
        .save(
            &OcrLabelSup {
                id: 0,
                code: "S1".to_owned(),
                name: "甲".to_owned(),
                enabled: true,
                remark: None,
                created_by: String::new(),
                created_at: String::new(),
                updated_by: String::new(),
                updated_at: String::new(),
            },
            SYSTEM_ACTOR,
        )
        .expect("保存供应商");
    let templates = Arc::new(OcrLabelTplService::new(pool.clone(), Arc::clone(&config)));
    templates
        .save(&sample_template(&sup), SYSTEM_ACTOR)
        .expect("保存模板");
    let mtrls = Arc::new(OcrLabelSupMtrlService::new(pool.clone()));
    mtrls
        .save(
            &OcrLabelSupMtrl {
                id: 0,
                sup_id: sup.id,
                sup_code: String::new(),
                sup_name: String::new(),
                sup_mtrl_code: "MAT-REAL".to_owned(),
                mtrl_code: "MAT-CODE".to_owned(),
                remark: None,
                created_by: String::new(),
                created_at: String::new(),
                updated_by: String::new(),
                updated_at: String::new(),
            },
            SYSTEM_ACTOR,
        )
        .expect("保存供应商物料");
    let logs = Arc::new(OcrLogService::new(pool.clone()));
    let images = Arc::new(OcrImageService::new(pool, Arc::clone(&config)));
    RealServices {
        config,
        templates,
        mtrls,
        logs,
        images,
    }
}

/// 以真实引擎跑完整管线并断言匹配、落库与事件。
///
/// 形参 `engine`：PaddleOCR 或 OneOCR；
/// 形参 `tier`：对应引擎档位；
/// 形参 `data_dir`：引擎数据根目录（含模型/原生文件）；
/// 形参 `image`：源项目标签图片。
fn run_real_pipeline(engine: OcrEngineType, tier: ModelTier, data_dir: &Path, image: &Path) {
    let (dir, pool) = setup_database("pipeline");
    let services = setup_services(pool, engine, tier);
    let sink = Arc::new(RecordingSink::default());
    let paddle = Arc::new(PaddlePool::new(data_dir.to_path_buf()));
    let oneocr_pool = Arc::new(OneOcrPool::new(data_dir.to_path_buf()));
    let router: Arc<dyn OcrEngineRouter> = Arc::new(DefaultEngineRouter::new(paddle, oneocr_pool));
    let templates: Arc<dyn TemplateCatalog> = services.templates.clone();
    let mtrl: Arc<dyn MtrlLookup> = services.mtrls.clone();
    let logs_store: Arc<dyn OcrLogStore> = services.logs.clone();
    let pipeline = OcrPipeline::new(OcrDependencies {
        templates,
        mtrl,
        logs: logs_store,
        config: Arc::new(SystemConfigPort::new(
            Arc::clone(&services.config),
            data_dir.to_path_buf(),
        )),
        engine: router,
        barcode: Arc::new(RxingScanner::new()),
        events: sink.clone() as Arc<dyn OcrEventSink>,
        clock: Arc::new(|| {
            NaiveDateTime::parse_from_str("2026-12-21 10:30:00", "%Y-%m-%d %H:%M:%S").unwrap()
        }),
        tz: JavaTz {
            offset_seconds: 8 * 3600,
        },
        actor: SYSTEM_ACTOR.to_owned(),
        barcode_join_timeout: DEFAULT_BARCODE_JOIN_TIMEOUT,
    });

    let result = pipeline.recognize_blocking(Some(image.to_string_lossy().into_owned()));
    assert!(
        result.is_matched(),
        "真实引擎管线应命中模板: {:?}",
        result.error_message
    );
    assert!(
        result
            .ocr_text
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty()),
        "真实引擎应输出非空 OCR 文本"
    );
    assert_eq!(
        result.selected_sup.as_ref().map(|sup| sup.code.as_str()),
        Some("S1")
    );
    let stored = services
        .logs
        .find_by_ocr_no(&result.ocr_no)
        .expect("查询识别日志")
        .expect("识别日志应落库");
    assert_eq!(stored.status, LogStatus::Success);
    assert_eq!(stored.ocr_result, result.ocr_text);
    assert_eq!(sink.len(), 1, "识别完成应发布一次事件");
    // 真实图片服务按识别号回读源图字节（归档关闭时直接读原路径）。
    let loaded = services
        .images
        .load_by_ocr_no(Some(&result.ocr_no))
        .expect("识别号应能回读图片");
    assert!(!loaded.bytes.is_empty());
    assert!(loaded.media_type.starts_with("image/"));

    drop(pipeline);
    drop(services);
    cleanup(&dir);
}

#[test]
#[ignore = "需要真实 PaddleOCR 模型与源项目测试图片"]
fn should_run_full_pipeline_with_real_paddle_engine() {
    let Some(data_dir) = paddle_data_dir() else {
        return;
    };
    let Some(image) = test_image() else {
        return;
    };
    run_real_pipeline(
        OcrEngineType::RustPaddleOcr,
        ModelTier::V6Small,
        &data_dir,
        &image,
    );
}

#[test]
#[ignore = "需要本机 OneOCR 原生文件与源项目测试图片"]
fn should_run_full_pipeline_with_real_oneocr_engine() {
    let Some(data_dir) = oneocr_data_dir(ModelTier::SnippingTool) else {
        return;
    };
    let Some(image) = test_image() else {
        return;
    };
    run_real_pipeline(
        OcrEngineType::OneOcr,
        ModelTier::SnippingTool,
        &data_dir,
        &image,
    );
}
