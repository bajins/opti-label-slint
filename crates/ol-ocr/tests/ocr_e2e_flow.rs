//! 识别端到端集成测试：真实临时 SQLCipher 库 + 全部真实业务服务 + 假引擎/条码。
//!
//! 覆盖 REST/监控之外的完整服务装配链路：系统配置、标签模板（含规则与供应商关联）、
//! 供应商物料反查、识别日志落库、识别号取图与归档移动全部走真实实现；仅 OCR 引擎与
//! 条码扫描以固定 fixture 替身注入。验证成功/失败/手工扫码/待用扫码/归档五条主路径，
//! 确保各模块接口在真实数据库语义下协同正确。
//! 设计意图：每个用例独占 `%TEMP%/ol-ocr-e2e-<label>-<pid>-<seq>` 目录与独立连接池，
//! 用例间零共享状态；Windows 句柄延迟释放统一以有限重试清理。

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::NaiveDateTime;
use image::{DynamicImage, Rgb, RgbImage};
use ol_core::db::{DbPool, open_pool, run_migrations, validate_db_open};
use ol_core::error::AppError;
use ol_core::javacompat::datetime::JavaTz;
use ol_core::model::label::{
    OcrLabelSup, OcrLabelSupMtrl, OcrLabelTpl, OcrLabelTplRule, OcrLabelTplSup,
};
use ol_core::model::ocr::{Barcode, LogStatus, deserialize_qrcodes};
use ol_core::model::{ModelTier, OcrEngineType};
use ol_core::paging::PageQuery;
use ol_core::rule::block::OcrTextBlock;
use ol_core::service::ocr_image::OcrImageService;
use ol_core::service::ocr_label_sup::OcrLabelSupService;
use ol_core::service::ocr_label_sup_mtrl::OcrLabelSupMtrlService;
use ol_core::service::ocr_label_tpl::OcrLabelTplService;
use ol_core::service::ocr_log::OcrLogService;
use ol_core::service::system_config::SystemConfigService;
use ol_ocr::engine::{BarcodeScannerBackend, EngineSelection};
use ol_ocr::events::{OcrDoneEvent, OcrEventSink};
use ol_ocr::pipeline::{
    MtrlLookup, OcrConfigPort, OcrDependencies, OcrEngineRouter, OcrLogStore, OcrPipeline,
    SystemConfigPort, TemplateCatalog,
};

/// 创建本测试独占的临时目录（`%TEMP%/ol-ocr-e2e-<label>-<pid>-<seq>`）。
///
/// 形参 `label`：用途标识，拼入目录名便于识别残留。
fn temp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "ol-ocr-e2e-{label}-{}-{sequence}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// 删除临时目录；Windows 上连接池后台线程可能短暂持有数据库文件句柄，因此短间隔重试。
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
    let path = dir.join("e2e.db");
    validate_db_open(&path, "e2e-key").unwrap();
    let pool = open_pool(&path, "e2e-key").unwrap();
    {
        let mut conn = pool.get().unwrap();
        run_migrations(&mut conn).unwrap();
    }
    (dir, pool)
}

/// 写入一张可解码的临时 PNG，返回路径。
///
/// 形参 `dir`：图片所在目录；
/// 形参 `name`：文件名；
/// 形参 `width`：宽；
/// 形参 `height`：高。
fn write_png(dir: &Path, name: &str, width: u32, height: u32) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    DynamicImage::ImageRgb8(RgbImage::from_pixel(width, height, Rgb([255, 255, 255])))
        .save(&path)
        .unwrap();
    path
}

/// 测试引擎路由器：固定生效引擎，文件/内存识别结果可运行时切换为失败。
struct FakeRouter {
    /// 失败原因；`None` 表示识别成功且无文本行。
    failure: Mutex<Option<String>>,
    /// 文件识别成功时返回的文本行。
    blocks: Vec<OcrTextBlock>,
}

impl FakeRouter {
    /// 构造默认成功的替身路由器。
    ///
    /// 形参 `blocks`：文件识别成功时返回的文本行。
    fn new(blocks: Vec<OcrTextBlock>) -> Self {
        Self {
            failure: Mutex::new(None),
            blocks,
        }
    }

    /// 切换为失败状态。
    ///
    /// 形参 `message`：失败原因。
    fn fail_with(&self, message: &str) {
        *self.failure.lock().unwrap() = Some(message.to_owned());
    }
}

impl OcrEngineRouter for FakeRouter {
    /// 返回固定 PaddleOCR V6_SMALL 生效档位。
    ///
    /// 形参 `_config`：配置端口（桩不使用）。
    fn effective(&self, _config: &dyn OcrConfigPort) -> Result<EngineSelection, AppError> {
        Ok(EngineSelection {
            engine: OcrEngineType::RustPaddleOcr,
            tier: ModelTier::V6Small,
        })
    }

    /// 返回固定文本行或注入的失败。
    ///
    /// 形参 `_selection`：生效引擎与档位；
    /// 形参 `_path`：待识别图片路径。
    fn recognize_file(
        &self,
        _selection: EngineSelection,
        _path: &Path,
    ) -> Result<Vec<OcrTextBlock>, AppError> {
        match self.failure.lock().unwrap().as_deref() {
            Some(message) => Err(AppError::internal(message.to_owned())),
            None => Ok(self.blocks.clone()),
        }
    }

    /// 内存图像识别返回固定文本行或注入的失败（管线对两种引擎都优先走共享原图入口）。
    ///
    /// 形参 `_selection`：生效引擎与档位；
    /// 形参 `_image`：已解码图像。
    fn recognize_image(
        &self,
        _selection: EngineSelection,
        _image: &DynamicImage,
    ) -> Result<Vec<OcrTextBlock>, AppError> {
        match self.failure.lock().unwrap().as_deref() {
            Some(message) => Err(AppError::internal(message.to_owned())),
            None => Ok(self.blocks.clone()),
        }
    }

    /// 预热直接成功。
    ///
    /// 形参 `_selection`：生效引擎与档位。
    fn warm_up(&self, _selection: EngineSelection) -> Result<(), AppError> {
        Ok(())
    }
}

/// 测试条码扫描器：固定返回内部条码列表。
struct FakeBarcode {
    /// 每次扫描返回的条码。
    barcodes: Mutex<Vec<Barcode>>,
}

impl FakeBarcode {
    /// 构造返回固定条码的扫描器。
    ///
    /// 形参 `barcodes`：返回的条码列表。
    fn new(barcodes: Vec<Barcode>) -> Self {
        Self {
            barcodes: Mutex::new(barcodes),
        }
    }

    /// 返回当前条码列表副本。
    fn current(&self) -> Vec<Barcode> {
        self.barcodes.lock().unwrap().clone()
    }
}

impl BarcodeScannerBackend for FakeBarcode {
    /// 文件扫描返回固定条码。
    ///
    /// 形参 `_path`：待扫描图片路径。
    fn scan_matrix(&self, _path: &Path) -> Result<Vec<Barcode>, AppError> {
        Ok(self.current())
    }

    /// 内存图像扫描返回固定条码。
    ///
    /// 形参 `_image`：已解码图像；
    /// 形参 `_path`：图片路径。
    fn scan_matrix_image(
        &self,
        _image: &DynamicImage,
        _path: Option<&Path>,
    ) -> Result<Vec<Barcode>, AppError> {
        Ok(self.current())
    }

    /// 通用扫描返回固定条码。
    ///
    /// 形参 `_path`：待扫描图片路径。
    fn scan_all(&self, _path: &Path) -> Result<Vec<Barcode>, AppError> {
        Ok(self.current())
    }
}

/// 测试事件端口：记录已发布事件。
#[derive(Default)]
struct RecordingSink {
    /// 已发布事件。
    events: Mutex<Vec<OcrDoneEvent>>,
}

impl RecordingSink {
    /// 返回已发布事件的副本。
    fn events(&self) -> Vec<OcrDoneEvent> {
        self.events.lock().unwrap().clone()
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

/// 真实业务服务集合：管线直接消费真实模板/物料/日志/配置/图片服务。
struct Services {
    /// 系统配置服务。
    config: Arc<SystemConfigService>,
    /// 标签模板服务。
    templates: Arc<OcrLabelTplService>,
    /// 供应商服务。
    sups: Arc<OcrLabelSupService>,
    /// 供应商物料服务。
    mtrls: Arc<OcrLabelSupMtrlService>,
    /// 识别日志服务。
    logs: Arc<OcrLogService>,
    /// 图片归档与读取服务。
    images: Arc<OcrImageService>,
}

/// 以临时数据库装配真实业务服务，并写入样例数据。
///
/// 样例数据：启用供应商 `S1`；模板 `TPL-E2E`（文字轨批号、码轨供应商物料编码）；
/// 物料映射 `123 -> MAT-1`。目标字段字典服务（`OcrLabelFieldService`）仅由 UI 层消费，
/// 识别管线不依赖，故本端到端测试不装配；字段回填/编辑语义由 ol-app 页面单测覆盖。
///
/// 形参 `pool`：已迁移连接池。
fn setup_services(pool: DbPool) -> Services {
    let config = Arc::new(SystemConfigService::new(pool.clone()));
    config
        .set_ocr_engine_type(OcrEngineType::RustPaddleOcr)
        .unwrap();
    config.set_ocr_model_tier(ModelTier::V6Small).unwrap();
    let sups = Arc::new(OcrLabelSupService::new(pool.clone()));
    let sup = sups.save(&new_sup("S1", "甲"), "e2e").expect("保存供应商");
    let templates = Arc::new(OcrLabelTplService::new(pool.clone(), Arc::clone(&config)));
    templates
        .save(&sample_template(&sup), "e2e")
        .expect("保存模板");
    let mtrls = Arc::new(OcrLabelSupMtrlService::new(pool.clone()));
    mtrls
        .save(&sample_mtrl(sup.id), "e2e")
        .expect("保存供应商物料");
    let logs = Arc::new(OcrLogService::new(pool.clone()));
    let images = Arc::new(OcrImageService::new(pool, Arc::clone(&config)));
    Services {
        config,
        templates,
        sups,
        mtrls,
        logs,
        images,
    }
}

/// 构造供应商实体。
///
/// 形参 `code`：供应商编码；
/// 形参 `name`：供应商名称。
fn new_sup(code: &str, name: &str) -> OcrLabelSup {
    OcrLabelSup {
        id: 0,
        code: code.to_owned(),
        name: name.to_owned(),
        enabled: true,
        remark: None,
        created_by: String::new(),
        created_at: String::new(),
        updated_by: String::new(),
        updated_at: String::new(),
    }
}

/// 构造模板提取规则。
///
/// 形参 `target_field`：目标字段编码；
/// 形参 `ocr_expression`：文字轨提取表达式；
/// 形参 `qrcode_expression`：二维码轨提取表达式。
fn rule(
    target_field: &str,
    ocr_expression: Option<&str>,
    qrcode_expression: Option<&str>,
) -> OcrLabelTplRule {
    OcrLabelTplRule {
        id: 0,
        template_id: 0,
        target_field: target_field.to_owned(),
        ocr_expression: ocr_expression.map(str::to_owned),
        escape_expression: None,
        qrcode_expression: qrcode_expression.map(str::to_owned),
        enabled: true,
        remark: None,
        created_by: String::new(),
        created_at: String::new(),
        updated_by: String::new(),
        updated_at: String::new(),
    }
}

/// 构造端到端样例模板：文字轨批号、码轨供应商物料编码，关联启用供应商。
///
/// 形参 `sup`：已落库的启用供应商。
fn sample_template(sup: &OcrLabelSup) -> OcrLabelTpl {
    OcrLabelTpl {
        id: 0,
        code: "TPL-E2E".to_owned(),
        name: "端到端模板".to_owned(),
        image_path: None,
        priority: 10,
        enabled: true,
        ocr_match_rule: Some("批号[:：]\\s*(\\w+)".to_owned()),
        qrcode_match_rule: Some("MTRL-(\\w+)".to_owned()),
        qrcode_content_sanitize: None,
        remark: None,
        created_by: String::new(),
        created_at: String::new(),
        updated_by: String::new(),
        updated_at: String::new(),
        rules: vec![
            rule("batch_no", Some("$1"), None),
            rule("sup_mtrl_code", None, Some("$1")),
        ],
        sups: vec![OcrLabelTplSup {
            id: 0,
            template_id: 0,
            sup_id: sup.id,
            priority: Some(5),
            identifier: Some("ACME".to_owned()),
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

/// 构造供应商物料映射 `123 -> MAT-1`。
///
/// 形参 `sup_id`：供应商主键。
fn sample_mtrl(sup_id: i64) -> OcrLabelSupMtrl {
    OcrLabelSupMtrl {
        id: 0,
        sup_id,
        sup_code: String::new(),
        sup_name: String::new(),
        sup_mtrl_code: "123".to_owned(),
        mtrl_code: "MAT-1".to_owned(),
        remark: None,
        created_by: String::new(),
        created_at: String::new(),
        updated_by: String::new(),
        updated_at: String::new(),
    }
}

/// 构造 OCR 文本行。
///
/// 形参 `text`：行文本；
/// 形参 `x`：左上角 x；
/// 形参 `y`：左上角 y；
/// 形参 `width`：宽；
/// 形参 `height`：高。
fn line(text: &str, x: i32, y: i32, width: i32, height: i32) -> OcrTextBlock {
    OcrTextBlock {
        text: text.to_owned(),
        x,
        y,
        width,
        height,
        confidence: 0.9,
    }
}

/// 构造矩阵二维码条码。
///
/// 形参 `content`：码内容。
fn qr(content: &str) -> Barcode {
    Barcode {
        r#type: "QR_CODE".to_owned(),
        content: content.to_owned(),
        matrix: true,
        bbox: None,
    }
}

/// 构造固定时刻的识别号时间源。
fn fixed_clock() -> Arc<dyn Fn() -> NaiveDateTime + Send + Sync> {
    Arc::new(|| NaiveDateTime::parse_from_str("2026-12-21 10:30:00", "%Y-%m-%d %H:%M:%S").unwrap())
}

/// 装配管线：真实服务 + 假引擎/条码 + 记录事件端口。
///
/// 形参 `services`：真实业务服务；
/// 形参 `data_dir`：应用数据目录（供 OneOCR 可用性探测，本测试固定 Paddle 不会触发）；
/// 形参 `router`：引擎路由桩；
/// 形参 `barcode`：条码扫描桩；
/// 形参 `sink`：事件端口桩。
fn build_pipeline(
    services: &Services,
    data_dir: &Path,
    router: Arc<FakeRouter>,
    barcode: Arc<FakeBarcode>,
    sink: Arc<RecordingSink>,
) -> Arc<OcrPipeline> {
    let templates: Arc<dyn TemplateCatalog> = services.templates.clone();
    let mtrl: Arc<dyn MtrlLookup> = services.mtrls.clone();
    let logs: Arc<dyn OcrLogStore> = services.logs.clone();
    OcrPipeline::new(OcrDependencies {
        templates,
        mtrl,
        logs,
        config: Arc::new(SystemConfigPort::new(
            Arc::clone(&services.config),
            data_dir.to_path_buf(),
        )),
        engine: router,
        barcode,
        events: sink,
        clock: fixed_clock(),
        tz: Arc::new(|| JavaTz {
            offset_seconds: 8 * 3600,
        }),
        actor: Arc::new(|| "e2e".to_owned()),
        barcode_join_timeout: Duration::from_secs(5),
    })
}

#[test]
fn should_recognize_archive_persist_and_restore_with_real_services() {
    let (dir, pool) = setup_database("success");
    let services = setup_services(pool);
    let sink = Arc::new(RecordingSink::default());
    let barcode = Arc::new(FakeBarcode::new(vec![qr("MTRL-123")]));
    let pipeline = build_pipeline(
        &services,
        &dir,
        Arc::new(FakeRouter::new(vec![
            line("批号: B77", 0, 0, 120, 20),
            line("ACME", 0, 24, 120, 20),
        ])),
        Arc::clone(&barcode),
        Arc::clone(&sink),
    );

    // 开启归档并设置监控目录：源文件先移动，再以归档路径识别（REST/监控同链路）。
    let watch_dir = dir.join("watch");
    services
        .config
        .set_watch_directory(watch_dir.to_str().unwrap())
        .unwrap();
    services.config.set_archive_enabled(true).unwrap();
    let source = write_png(&watch_dir, "label.png", 80, 40);
    let source_bytes = fs::read(&source).unwrap();
    let archived = services
        .images
        .archive_if_enabled(Some(source.to_str().unwrap()))
        .expect("归档应返回路径");
    assert!(!source.exists(), "归档后源文件应被移走");
    assert_eq!(
        PathBuf::from(&archived),
        watch_dir.join("ocred_images").join("label.png")
    );

    let result = pipeline.recognize_blocking(Some(archived.clone()));

    assert!(result.is_matched());
    assert_eq!(
        result.selected_sup.as_ref().map(|sup| sup.code.as_str()),
        Some("S1")
    );
    assert_eq!(
        result.field_extractions[0].ocr_value.as_deref(),
        Some("B77")
    );
    assert_eq!(result.field_extractions[1].qrcode_value, "123");
    assert_eq!(result.mtrl_matches.len(), 1);
    assert_eq!(result.mtrl_matches[0].sup_code, "S1");
    assert_eq!(result.mtrl_matches[0].mtrl_code, "MAT-1");
    let qrcodes = deserialize_qrcodes(result.qrcode_result.as_deref());
    assert_eq!(qrcodes.len(), 1);
    assert_eq!(qrcodes[0].content, "MTRL-123");

    // 真实库落库：状态、归档路径、审计人与 matchedData 快照。
    let stored = services.logs.find_latest().unwrap().unwrap();
    assert_eq!(stored.status, LogStatus::Success);
    assert_eq!(stored.ocr_no.as_deref(), Some(result.ocr_no.as_str()));
    assert_eq!(stored.image_path.as_deref(), Some(archived.as_str()));
    assert_eq!(stored.created_by, "e2e");
    let matched: serde_json::Value =
        serde_json::from_str(stored.matched_data.as_deref().unwrap()).unwrap();
    assert_eq!(matched["sup"]["code"], "S1");
    assert_eq!(matched["mtrlMatches"][0]["mtrlCode"], "MAT-1");
    assert_eq!(matched["selectedQrcode"], "MTRL-123");

    // 事件与最新结果恢复。
    let events = sink.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].result, result);
    let latest = pipeline.get_latest_result().unwrap().unwrap();
    assert_eq!(latest.ocr_no, result.ocr_no);
    assert_eq!(latest.image_path.as_deref(), Some(archived.as_str()));
    assert_eq!(latest.field_extractions, result.field_extractions);
    assert!(latest.template.is_none());

    // 识别号取图：归档目录中的文件字节可读，媒体类型按扩展名推断。
    let loaded = services
        .images
        .load_by_ocr_no(Some(&result.ocr_no))
        .unwrap();
    assert_eq!(loaded.media_type, "image/png");
    assert_eq!(loaded.bytes, source_bytes);
    // 供应商查询服务与模板服务同样返回落库数据（装配一致性）。
    assert_eq!(services.sups.find_all().unwrap().len(), 1);
    assert_eq!(services.templates.find_enabled().unwrap().len(), 1);

    drop(pipeline);
    drop(services);
    cleanup(&dir);
}

#[test]
fn should_match_manual_qrcode_and_persist_through_real_services() {
    let (dir, pool) = setup_database("manual-qr");
    let services = setup_services(pool);
    let sink = Arc::new(RecordingSink::default());
    let pipeline = build_pipeline(
        &services,
        &dir,
        Arc::new(FakeRouter::new(vec![line("批号: B77", 0, 0, 120, 20)])),
        Arc::new(FakeBarcode::new(Vec::new())),
        Arc::clone(&sink),
    );

    let result = pipeline.recognize_qrcode_blocking(
        "MTRL-456".to_owned(),
        Some("批号: B77".to_owned()),
        Some("C:/fake/manual.png".to_owned()),
    );

    assert!(result.is_matched());
    assert!(result.has_matched_field_values());
    assert_eq!(result.selected_qrcode.as_deref(), Some("MTRL-456"));
    assert_eq!(result.field_extractions[1].qrcode_value, "456");
    // 456 未维护物料映射：真实反查返回空列表，不影响成功落库。
    assert!(result.mtrl_matches.is_empty());

    let stored = services
        .logs
        .find_by_ocr_no(&result.ocr_no)
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, LogStatus::Success);
    assert_eq!(stored.image_path.as_deref(), Some("C:/fake/manual.png"));
    assert_eq!(sink.events().len(), 1);
    assert_eq!(sink.events()[0].result, result);

    drop(pipeline);
    drop(services);
    cleanup(&dir);
}

#[test]
fn should_consume_pending_scan_once_with_real_services() {
    let (dir, pool) = setup_database("pending");
    let services = setup_services(pool);
    let sink = Arc::new(RecordingSink::default());
    let barcode = Arc::new(FakeBarcode::new(Vec::new()));
    let pipeline = build_pipeline(
        &services,
        &dir,
        Arc::new(FakeRouter::new(vec![line("批号: B77", 0, 0, 120, 20)])),
        Arc::clone(&barcode),
        Arc::clone(&sink),
    );

    pipeline.register_pending_scanned_qrcode(Some("MTRL-789"));
    let first = pipeline.recognize_blocking(Some("C:/fake/pending.png".to_owned()));
    assert_eq!(first.selected_qrcode.as_deref(), Some("MTRL-789"));
    assert_eq!(first.field_extractions[1].qrcode_value, "789");
    assert_eq!(first.mtrl_matches.len(), 0, "789 无物料映射");
    assert_eq!(
        services.logs.find_latest().unwrap().unwrap().status,
        LogStatus::Success
    );

    // 一次性语义：第二次识别不再注入待用码；OCR 主规则仍命中，但码轨字段为空。
    let second = pipeline.recognize_blocking(Some("C:/fake/pending.png".to_owned()));
    assert!(second.selected_qrcode.is_none());
    assert_eq!(second.field_extractions[1].qrcode_value, "");
    assert_eq!(sink.events().len(), 2);
    assert_eq!(
        services
            .logs
            .page(PageQuery::default())
            .unwrap()
            .total_elements,
        2
    );

    drop(pipeline);
    drop(services);
    cleanup(&dir);
}

#[test]
fn should_persist_failed_log_with_real_services_when_engine_fails() {
    let (dir, pool) = setup_database("failure");
    let services = setup_services(pool);
    let sink = Arc::new(RecordingSink::default());
    let router = Arc::new(FakeRouter::new(Vec::new()));
    router.fail_with("引擎故障");
    let pipeline = build_pipeline(
        &services,
        &dir,
        router,
        Arc::new(FakeBarcode::new(vec![qr("MTRL-123")])),
        Arc::clone(&sink),
    );

    let result = pipeline.recognize_blocking(Some("C:/fake/fail.png".to_owned()));

    assert!(result.is_failed());
    assert_eq!(result.error_message.as_deref(), Some("引擎故障"));
    let stored = services
        .logs
        .find_by_ocr_no(&result.ocr_no)
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, LogStatus::Failed);
    assert_eq!(
        stored.matched_data.as_deref(),
        Some(r#"{"sup":null,"fields":[],"mtrlMatches":[],"selectedQrcode":null}"#)
    );
    let events = sink.events();
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].log.as_ref().map(|log| log.status),
        Some(LogStatus::Failed)
    );
    let latest = pipeline.get_latest_result().unwrap().unwrap();
    assert_eq!(latest.ocr_no, result.ocr_no);
    assert!(latest.error_message.is_none());

    drop(pipeline);
    drop(services);
    cleanup(&dir);
}

#[test]
fn should_expose_effective_engine_from_real_system_config() {
    let (dir, pool) = setup_database("config");
    let services = setup_services(pool);

    // 真实配置端口读取落库的引擎与档位。
    let port = SystemConfigPort::new(Arc::clone(&services.config), dir.clone());
    assert_eq!(port.engine_type(), OcrEngineType::RustPaddleOcr);
    assert_eq!(port.model_tier(), ModelTier::V6Small);
    assert_eq!(
        port.model_tier_for(OcrEngineType::RustPaddleOcr),
        ModelTier::V6Small
    );
    assert!(!port.one_ocr_available(ModelTier::V6Tiny));

    // 模板服务作为 TemplateCatalog、物料服务作为 MtrlLookup 的 trait 适配可用。
    let catalog: Arc<dyn TemplateCatalog> = services.templates.clone();
    let templates = catalog.find_enabled().unwrap();
    assert_eq!(templates.len(), 1);
    assert_eq!(templates[0].code, "TPL-E2E");
    let lookup: Arc<dyn MtrlLookup> = services.mtrls.clone();
    let found = lookup
        .lookup(&BTreeSet::from(["S1".to_owned()]), "123")
        .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].mtrl_code, "MAT-1");

    // 先释放全部持有连接池/配置句柄的引用，避免 Windows 文件句柄阻碍临时目录清理。
    drop(found);
    drop(templates);
    drop(lookup);
    drop(catalog);
    drop(port);
    drop(services);
    cleanup(&dir);
}
