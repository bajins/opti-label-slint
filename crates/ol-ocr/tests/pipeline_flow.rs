//! 识别管线跨模块流程测试：fake 引擎/条码 + 真实 SQLCipher 临时库。
//!
//! 覆盖完整链路：依赖装配 → 模板匹配与双轨提取 → 物料反查 → 识别日志真实落库 →
//! 事件发布 → 最新结果恢复；并验证引擎失败时 FAILED 日志落库与系统配置端口适配。

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::NaiveDateTime;
use ol_core::db::{open_pool, run_migrations, validate_db_open};
use ol_core::error::AppError;
use ol_core::javacompat::datetime::JavaTz;
use ol_core::model::label::{
    OcrLabelSup, OcrLabelSupMtrl, OcrLabelTpl, OcrLabelTplRule, OcrLabelTplSup,
};
use ol_core::model::ocr::{Barcode, LogStatus, OcrLog, deserialize_qrcodes};
use ol_core::model::{ModelTier, OcrEngineType};
use ol_core::rule::block::OcrTextBlock;
use ol_core::service::ocr_log::OcrLogService;
use ol_core::service::system_config::SystemConfigService;
use ol_ocr::engine::{BarcodeScannerBackend, EngineSelection};
use ol_ocr::events::{OcrDoneEvent, OcrEventSink};
use ol_ocr::pipeline::{
    MtrlLookup, OcrConfigPort, OcrDependencies, OcrEngineRouter, OcrLogStore, OcrPipeline,
    SystemConfigPort, TemplateCatalog,
};

/// 创建本测试独占的临时目录（`%TEMP%/ol-ocr-flow-<label>-<pid>-<seq>`）。
///
/// 形参 `label`：用途标识，拼入目录名便于识别残留。
fn temp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "ol-ocr-flow-{label}-{}-{sequence}",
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
fn setup_database(label: &str) -> (PathBuf, ol_core::db::DbPool) {
    let dir = temp_dir(label);
    let path = dir.join("flow.db");
    validate_db_open(&path, "flow-key").unwrap();
    let pool = open_pool(&path, "flow-key").unwrap();
    {
        let mut conn = pool.get().unwrap();
        run_migrations(&mut conn).unwrap();
    }
    (dir, pool)
}

/// 测试模板池：固定返回构造时的模板列表。
struct FakeCatalog {
    /// 待返回的启用模板。
    templates: Vec<OcrLabelTpl>,
}

impl TemplateCatalog for FakeCatalog {
    /// 返回固定模板池。
    fn find_enabled(&self) -> Result<Arc<Vec<OcrLabelTpl>>, AppError> {
        Ok(Arc::new(self.templates.clone()))
    }
}

/// 测试物料反查：固定结果并记录调用。
struct FakeMtrl {
    /// 反查返回的物料映射。
    result: Vec<OcrLabelSupMtrl>,
    /// 已记录的反查调用次数。
    calls: Mutex<usize>,
}

impl MtrlLookup for FakeMtrl {
    /// 记录调用并返回固定结果。
    ///
    /// 形参 `_sup_codes`：供应商编码集合；
    /// 形参 `_sup_mtrl_code`：供应商物料编码。
    fn lookup(
        &self,
        _sup_codes: &BTreeSet<String>,
        _sup_mtrl_code: &str,
    ) -> Result<Vec<OcrLabelSupMtrl>, AppError> {
        *self.calls.lock().unwrap() += 1;
        Ok(self.result.clone())
    }
}

/// 测试配置端口：固定 PaddleOCR 配置。
struct FakeConfig;

impl OcrConfigPort for FakeConfig {
    /// 返回 PaddleOCR。
    fn engine_type(&self) -> OcrEngineType {
        OcrEngineType::RustPaddleOcr
    }

    /// 返回 V6_SMALL。
    fn model_tier(&self) -> ModelTier {
        ModelTier::V6Small
    }

    /// 返回 V6_SMALL。
    ///
    /// 形参 `_engine`：用于校验档位支持集的引擎。
    fn model_tier_for(&self, _engine: OcrEngineType) -> ModelTier {
        ModelTier::V6Small
    }

    /// 关闭二维码内容净化。
    ///
    /// 形参 `_template_override`：模板级覆盖值。
    fn resolve_qr_sanitize(&self, _template_override: Option<bool>) -> bool {
        false
    }

    /// OneOCR 不可用。
    ///
    /// 形参 `_tier`：OneOCR 模型档位。
    fn one_ocr_available(&self, _tier: ModelTier) -> bool {
        false
    }
}

/// 测试引擎路由器：文件识别返回固定文本行或错误。
struct FakeRouter {
    /// 文件识别结果。
    outcome: Result<Vec<OcrTextBlock>, String>,
}

impl OcrEngineRouter for FakeRouter {
    /// 返回固定 PaddleOCR 生效档位。
    ///
    /// 形参 `_config`：配置端口（桩不使用）。
    fn effective(&self, _config: &dyn OcrConfigPort) -> Result<EngineSelection, AppError> {
        Ok(EngineSelection {
            engine: OcrEngineType::RustPaddleOcr,
            tier: ModelTier::V6Small,
        })
    }

    /// 返回固定文件识别结果。
    ///
    /// 形参 `_selection`：生效引擎与档位；
    /// 形参 `_path`：待识别图片路径。
    fn recognize_file(
        &self,
        _selection: EngineSelection,
        _path: &Path,
    ) -> Result<Vec<OcrTextBlock>, AppError> {
        match &self.outcome {
            Ok(blocks) => Ok(blocks.clone()),
            Err(message) => Err(AppError::internal(message.clone())),
        }
    }

    /// 内存图像识别未配置，返回错误。
    ///
    /// 形参 `_selection`：生效引擎与档位；
    /// 形参 `_image`：已解码图像。
    fn recognize_image(
        &self,
        _selection: EngineSelection,
        _image: &image::DynamicImage,
    ) -> Result<Vec<OcrTextBlock>, AppError> {
        Err(AppError::internal("流程测试未配置内存图像识别"))
    }

    /// 预热直接成功。
    ///
    /// 形参 `_selection`：生效引擎与档位。
    fn warm_up(&self, _selection: EngineSelection) -> Result<(), AppError> {
        Ok(())
    }
}

/// 测试条码扫描器：固定返回一组条码。
struct FakeBarcode {
    /// 扫描返回的条码明细。
    barcodes: Vec<Barcode>,
}

impl BarcodeScannerBackend for FakeBarcode {
    /// 文件扫描返回固定条码。
    ///
    /// 形参 `_path`：待扫描图片路径。
    fn scan_matrix(&self, _path: &Path) -> Result<Vec<Barcode>, AppError> {
        Ok(self.barcodes.clone())
    }

    /// 内存图像扫描返回固定条码。
    ///
    /// 形参 `_image`：已解码图像；
    /// 形参 `_path`：图片路径。
    fn scan_matrix_image(
        &self,
        _image: &image::DynamicImage,
        _path: Option<&Path>,
    ) -> Result<Vec<Barcode>, AppError> {
        Ok(self.barcodes.clone())
    }

    /// 通用扫描返回固定条码。
    ///
    /// 形参 `_path`：待扫描图片路径。
    fn scan_all(&self, _path: &Path) -> Result<Vec<Barcode>, AppError> {
        Ok(self.barcodes.clone())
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

/// 构造供应商实体。
///
/// 形参 `code`：供应商编码；
/// 形参 `name`：供应商名称。
fn sup(code: &str, name: &str) -> OcrLabelSup {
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

/// 构造模板-供应商关联。
///
/// 形参 `id`：关联主键；
/// 形参 `sup`：关联供应商；
/// 形参 `priority`：匹配优先级；
/// 形参 `identifier`：供应商标识字段。
fn tpl_sup(id: i64, sup: OcrLabelSup, priority: i32, identifier: &str) -> OcrLabelTplSup {
    OcrLabelTplSup {
        id,
        template_id: 1,
        sup_id: id,
        priority: Some(priority),
        identifier: Some(identifier.to_owned()),
        feature_rule: None,
        sup: Some(sup),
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
        id: 1,
        template_id: 1,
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

/// 构造流程测试模板（文字轨批号 + 码轨物料编码）。
fn sample_template() -> OcrLabelTpl {
    OcrLabelTpl {
        id: 1,
        code: "TPL-FLOW".to_owned(),
        name: "流程模板".to_owned(),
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
        sups: vec![tpl_sup(1, sup("S1", "甲"), 5, "ACME")],
    }
}

/// 构造物料反查结果。
fn sample_mtrl() -> OcrLabelSupMtrl {
    OcrLabelSupMtrl {
        id: 1,
        sup_id: 1,
        sup_code: "S1".to_owned(),
        sup_name: "甲".to_owned(),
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

/// 装配管线：真实日志服务 + fake 匹配/引擎/条码/事件。
///
/// 形参 `logs`：真实识别日志服务；
/// 形参 `router`：引擎路由桩；
/// 形参 `barcode`：条码扫描桩；
/// 形参 `sink`：事件端口桩。
fn build_pipeline(
    logs: Arc<OcrLogService>,
    router: FakeRouter,
    barcode: FakeBarcode,
    sink: Arc<RecordingSink>,
) -> Arc<OcrPipeline> {
    OcrPipeline::new(OcrDependencies {
        templates: Arc::new(FakeCatalog {
            templates: vec![sample_template()],
        }),
        mtrl: Arc::new(FakeMtrl {
            result: vec![sample_mtrl()],
            calls: Mutex::new(0),
        }),
        logs: logs as Arc<dyn OcrLogStore>,
        config: Arc::new(FakeConfig),
        engine: Arc::new(router),
        barcode: Arc::new(barcode),
        events: sink,
        clock: fixed_clock(),
        tz: Arc::new(|| JavaTz { offset_seconds: 0 }),
        actor: Arc::new(|| "tester".to_owned()),
        barcode_join_timeout: Duration::from_secs(5),
    })
}

#[tokio::test]
async fn should_recognize_persist_success_log_and_restore_latest_with_real_db() {
    let (dir, pool) = setup_database("success");
    let logs = Arc::new(OcrLogService::new(pool));
    let sink = Arc::new(RecordingSink::default());
    let pipeline = build_pipeline(
        Arc::clone(&logs),
        FakeRouter {
            outcome: Ok(vec![
                line("批号: B77", 0, 0, 120, 20),
                line("ACME", 0, 24, 120, 20),
            ]),
        },
        FakeBarcode {
            barcodes: vec![qr("MTRL-123")],
        },
        Arc::clone(&sink),
    );

    let result = pipeline
        .recognize(Some("C:/fake/flow-label.png".to_owned()))
        .await;

    assert!(result.is_matched());
    assert_eq!(
        result.selected_sup.as_ref().map(|item| item.code.as_str()),
        Some("S1")
    );
    assert_eq!(result.field_extractions[1].qrcode_value, "123");
    let qrcodes = deserialize_qrcodes(result.qrcode_result.as_deref());
    assert_eq!(qrcodes.len(), 1);
    assert_eq!(qrcodes[0].content, "MTRL-123");

    // 真实库落库校验。
    let stored = logs.find_latest().unwrap().unwrap();
    assert_eq!(stored.status, LogStatus::Success);
    assert_eq!(stored.ocr_no.as_deref(), Some(result.ocr_no.as_str()));
    assert_eq!(stored.image_path.as_deref(), Some("C:/fake/flow-label.png"));
    assert_eq!(stored.ocr_result.as_deref(), Some("批号: B77\nACME"));
    assert_eq!(stored.created_by, "tester");
    let matched: serde_json::Value =
        serde_json::from_str(stored.matched_data.as_deref().unwrap()).unwrap();
    assert_eq!(matched["sup"]["code"], "S1");
    assert_eq!(matched["mtrlMatches"][0]["mtrlCode"], "MAT-1");

    // 事件与历史恢复。
    assert_eq!(sink.events().len(), 1);
    let latest = pipeline.get_latest_result().unwrap().unwrap();
    assert_eq!(latest.ocr_no, result.ocr_no);
    assert_eq!(latest.ocr_text.as_deref(), Some("批号: B77\nACME"));
    assert_eq!(
        latest.selected_sup.as_ref().map(|item| item.code.as_str()),
        Some("S1")
    );
    assert_eq!(latest.field_extractions, result.field_extractions);
    assert!(latest.template.is_none());

    // 先释放连接池与管线句柄，避免 Windows 文件句柄阻碍临时目录清理。
    drop(pipeline);
    drop(logs);
    cleanup(&dir);
}

#[test]
fn should_persist_failed_log_with_real_db_when_engine_fails() {
    let (dir, pool) = setup_database("failure");
    let logs = Arc::new(OcrLogService::new(pool));
    let sink = Arc::new(RecordingSink::default());
    let pipeline = build_pipeline(
        Arc::clone(&logs),
        FakeRouter {
            outcome: Err("引擎故障".to_owned()),
        },
        FakeBarcode {
            barcodes: vec![qr("MTRL-123")],
        },
        Arc::clone(&sink),
    );

    let result = pipeline.recognize_blocking(Some("C:/fake/flow-fail.png".to_owned()));

    assert!(result.is_failed());
    assert_eq!(result.error_message.as_deref(), Some("引擎故障"));
    let stored = logs.find_latest().unwrap().unwrap();
    assert_eq!(stored.status, LogStatus::Failed);
    assert_eq!(
        stored.matched_data.as_deref(),
        Some(r#"{"sup":null,"fields":[],"mtrlMatches":[],"selectedQrcode":null}"#)
    );
    assert_eq!(sink.events().len(), 1);
    assert_eq!(
        sink.events()[0].log.as_ref().map(|log| log.status),
        Some(LogStatus::Failed)
    );

    drop(pipeline);
    drop(logs);
    cleanup(&dir);
}

#[test]
fn should_adapt_system_config_service_to_pipeline_port() {
    let (dir, pool) = setup_database("config");
    let config = Arc::new(SystemConfigService::new(pool));
    config
        .set_ocr_engine_type(OcrEngineType::RustPaddleOcr)
        .unwrap();
    config.set_ocr_model_tier(ModelTier::V6Tiny).unwrap();
    let port = SystemConfigPort::new(Arc::clone(&config), dir.clone());

    assert_eq!(port.engine_type(), OcrEngineType::RustPaddleOcr);
    assert_eq!(port.model_tier(), ModelTier::V6Tiny);
    assert_eq!(
        port.model_tier_for(OcrEngineType::RustPaddleOcr),
        ModelTier::V6Tiny
    );
    // 数据目录无 OneOCR 原生文件：OneOCR 档位不可用。
    assert!(!port.one_ocr_available(ModelTier::SnippingTool));
    assert!(!port.resolve_qr_sanitize(None));
    assert!(port.resolve_qr_sanitize(Some(true)));

    // 真实日志接口也可经 trait 对象调用（编译期适配验证）。
    let store: Arc<dyn OcrLogStore> = Arc::new(OcrLogService::new(
        open_pool(&dir.join("flow.db"), "flow-key").unwrap(),
    ));
    assert!(store.find_latest().unwrap().is_none());
    let log = OcrLog {
        id: 0,
        ocr_no: Some("OCR-FLOW-CONFIG".to_owned()),
        image_path: None,
        ocr_result: Some(String::new()),
        qrcode_result: None,
        matched_data: None,
        status: LogStatus::Failed,
        printed_at: None,
        remark: None,
        created_by: String::new(),
        created_at: String::new(),
        updated_by: String::new(),
        updated_at: String::new(),
    };
    let id = store.insert(&log, "tester").unwrap();
    assert!(id > 0);
    assert_eq!(
        store.find_by_ocr_no("OCR-FLOW-CONFIG").unwrap().unwrap().id,
        id
    );

    drop(store);
    drop(port);
    drop(config);
    cleanup(&dir);
}
