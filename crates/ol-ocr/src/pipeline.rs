//! OCR 识别管线：条码前置并行、两级模板匹配、块精识别、落库与事件发布。
//!
//! 核心逻辑：单次识别先取生效引擎快照；OneOCR/Paddle 均预解码共享原图，与条码任务并行
//! 执行 OCR 结构化识别（条码任务经进程级互斥量串行，join 带 30 秒超时，超时降级为空
//! 条码）；OCR 失败先等待条码任务结束再发布失败事件；成功后消费一次性「先扫码、后识别」
//! 的待用码，以标签块为基本单位做两级漏斗模板打分（粗筛 + 精排、双轨字段提取、供应商
//! 排序与物料反查），最终落库识别日志并发布 [`OcrDoneEvent`]。手工扫码入口复用同一匹配
//! 逻辑，仅命中且提取到非空字段值时才落库与推送。
//! 设计意图：所有外部依赖（模板、物料、日志、配置、引擎、条码、事件、时间源）经 trait
//! 或函数注入，管线本身不依赖具体引擎与传输层；异步入口以信号量限制并发并用
//! `spawn_blocking` 隔离秒级 native 识别，绝不阻塞 tokio 工作线程；除模板池读取
//! （`find_enabled`）异常以 [`RecognizeRun::Internal`] 上浮外，其余阶段失败（含物料
//! 反查异常，按空结果告警继续）都折算为失败结果、尽力落 FAILED 日志并发布事件，
//! 不向调用方抛出。

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::NaiveDateTime;
use image::{DynamicImage, Rgba, RgbaImage};
use ol_core::error::AppError;
use ol_core::javacompat::datetime::JavaTz;
use ol_core::javacompat::str::java_is_blank;
use ol_core::model::label::{OcrLabelSup, OcrLabelSupMtrl, OcrLabelTpl};
use ol_core::model::ocr::{
    Barcode, BarcodeBbox, LogStatus, MatchedData, OcrLog, OcrResult, SupSnapshot,
    deserialize_matched_data, serialize_matched_data, serialize_qrcodes,
};
use ol_core::model::{ModelTier, OcrEngineType};
use ol_core::ocr_no::generate_at;
use ol_core::perf;
use ol_core::qrtext::sanitize_qr_content;
use ol_core::rule::block::{LabelBlock, OcrTextBlock, cluster, matrix_only, qr_items_of};
use ol_core::rule::template::{
    has_usable_anchor, pick_best_template, rank_sups, resolve_mtrl_matches,
};
use ol_core::service::ocr_label_sup_mtrl::OcrLabelSupMtrlService;
use ol_core::service::ocr_label_tpl::OcrLabelTplService;
use ol_core::service::ocr_log::OcrLogService;
use ol_core::service::system_config::SystemConfigService;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tracing::warn;

use crate::engine::{
    BarcodeScannerBackend, EngineSelection, OneOcrPool, PaddlePool, effective_engine, oneocr,
};
use crate::events::{OcrDoneEvent, OcrEventSink};
use crate::refine::refine_blocks;

/// 并发识别许可数：与 OCR 引擎池容量一致，避免超出引擎容量的调用提前解码大图。
pub const RECOGNIZE_CONCURRENCY: usize = 3;

/// 条码任务 join 默认上限：native 调用挂死时放弃本次条码结果，避免毒化后续识别。
pub const DEFAULT_BARCODE_JOIN_TIMEOUT: Duration = Duration::from_secs(30);

/// 识别管线默认操作人（对应源项目未登录的后台识别）。
pub const SYSTEM_ACTOR: &str = "system";

/// 手工扫码/扫码枪内容注入码轨时使用的条码类型名。
pub const SCANNED_QRCODE_TYPE: &str = "QR_CODE";

/// 识别信号量等待被中断时的失败原因。
pub const INTERRUPTED_ERROR: &str = "识别等待被中断";

/// 识别记录落库失败时的失败原因。
pub const PERSIST_FAILED_ERROR: &str = "识别记录保存失败";

/// 识别阻塞任务异常结束（panic/取消）时的失败原因。
pub const TASK_FAILED_ERROR: &str = "识别执行异常";

/// 预热用 OCR 白图边长（像素）。
const WARMUP_OCR_SIZE: u32 = 64;

/// 条码后台任务的进程级串行锁：对齐源项目单线程条码执行器，避免与 OCR 抢占 CPU。
static BARCODE_EXECUTION_LOCK: Mutex<()> = Mutex::new(());

/// 启用模板池读取端口。
pub trait TemplateCatalog: Send + Sync {
    /// 返回启用的模板池（含规则与关联供应商）；空池返回空列表。
    fn find_enabled(&self) -> Result<Arc<Vec<OcrLabelTpl>>, AppError>;
}

/// 供应商物料反查端口。
pub trait MtrlLookup: Send + Sync {
    /// 在指定供应商编码集合内按供应商物料编码反查本系统物料映射。
    ///
    /// 形参 `sup_codes`：启用的供应商编码集合；
    /// 形参 `sup_mtrl_code`：标签上提取的供应商物料编码。
    fn lookup(
        &self,
        sup_codes: &BTreeSet<String>,
        sup_mtrl_code: &str,
    ) -> Result<Vec<OcrLabelSupMtrl>, AppError>;
}

/// 识别日志读写端口。
pub trait OcrLogStore: Send + Sync {
    /// 新增识别日志并返回自增主键。
    ///
    /// 形参 `log`：待保存的识别日志；
    /// 形参 `actor`：当前操作人，写入创建/更新审计列。
    fn insert(&self, log: &OcrLog, actor: &str) -> Result<i64, AppError>;

    /// 按识别号查询识别日志；不存在时返回 `None`。
    ///
    /// 形参 `ocr_no`：识别号。
    fn find_by_ocr_no(&self, ocr_no: &str) -> Result<Option<OcrLog>, AppError>;

    /// 查询最新一条识别日志；无记录时返回 `None`。
    fn find_latest(&self) -> Result<Option<OcrLog>, AppError>;
}

/// OCR 相关系统配置读取端口。
pub trait OcrConfigPort: Send + Sync {
    /// 返回配置的识别引擎类型。
    fn engine_type(&self) -> OcrEngineType;

    /// 返回当前引擎下生效的模型档位。
    fn model_tier(&self) -> ModelTier;

    /// 返回指定引擎下生效的模型档位（不支持时回退该引擎默认档位）。
    ///
    /// 形参 `engine`：用于校验档位支持集的引擎。
    fn model_tier_for(&self, engine: OcrEngineType) -> ModelTier;

    /// 解析二维码内容净化的最终生效策略：模板覆盖非空时优先，否则取系统配置。
    ///
    /// 形参 `template_override`：模板级覆盖值，`None` 表示跟随系统配置。
    fn resolve_qr_sanitize(&self, template_override: Option<bool>) -> bool;

    /// 判断指定 OneOCR 档位的原生组件是否可用。
    ///
    /// 形参 `tier`：OneOCR 模型档位。
    fn one_ocr_available(&self, tier: ModelTier) -> bool;
}

/// 识别引擎路由端口：裁决生效引擎并按引擎分派文件/内存图像识别与预热。
pub trait OcrEngineRouter: Send + Sync {
    /// 裁决本次识别实际使用的引擎与档位。
    ///
    /// 配置的引擎在本机不可用时返回错误，调用方据此阻断识别且不执行后续条码/OCR 流程。
    ///
    /// 形参 `config`：配置读取端口（引擎类型、档位与 OneOCR 可用性）。
    fn effective(&self, config: &dyn OcrConfigPort) -> Result<EngineSelection, AppError>;

    /// 识别图片文件中的文本行。
    ///
    /// 形参 `selection`：生效引擎与档位；
    /// 形参 `path`：待识别图片路径。
    fn recognize_file(
        &self,
        selection: EngineSelection,
        path: &Path,
    ) -> Result<Vec<OcrTextBlock>, AppError>;

    /// 识别已解码图像中的文本行。
    ///
    /// 形参 `selection`：生效引擎与档位；
    /// 形参 `image`：已解码图像。
    fn recognize_image(
        &self,
        selection: EngineSelection,
        image: &DynamicImage,
    ) -> Result<Vec<OcrTextBlock>, AppError>;

    /// 预热指定引擎的引擎池。
    ///
    /// 形参 `selection`：生效引擎与档位。
    fn warm_up(&self, selection: EngineSelection) -> Result<(), AppError>;
}

/// 生产引擎路由器：PaddleOCR 与 OneOCR 双池按生效引擎分派。
pub struct DefaultEngineRouter {
    /// PaddleOCR 引擎池。
    paddle: Arc<PaddlePool>,
    /// OneOCR 引擎池。
    oneocr: Arc<OneOcrPool>,
}

impl DefaultEngineRouter {
    /// 构造双引擎路由器。
    ///
    /// 形参 `paddle`：PaddleOCR 引擎池；
    /// 形参 `oneocr`：OneOCR 引擎池。
    pub fn new(paddle: Arc<PaddlePool>, oneocr: Arc<OneOcrPool>) -> Self {
        Self { paddle, oneocr }
    }
}

impl OcrEngineRouter for DefaultEngineRouter {
    /// 取配置引擎与其生效档位；配置的 OneOCR 不可用时返回错误阻断识别（不回退）。
    ///
    /// 形参 `config`：配置读取端口。
    fn effective(&self, config: &dyn OcrConfigPort) -> Result<EngineSelection, AppError> {
        let configured = config.engine_type();
        let tier = config.model_tier_for(configured);
        effective_engine(configured, tier, config.one_ocr_available(tier))
    }

    /// 按生效引擎分派文件识别。
    ///
    /// 形参 `selection`：生效引擎与档位；
    /// 形参 `path`：待识别图片路径。
    fn recognize_file(
        &self,
        selection: EngineSelection,
        path: &Path,
    ) -> Result<Vec<OcrTextBlock>, AppError> {
        match selection.engine {
            OcrEngineType::OneOcr => {
                OneOcrPool::recognize_file(self.oneocr.as_ref(), path, selection.tier)
            }
            OcrEngineType::RustPaddleOcr => {
                PaddlePool::recognize_file(self.paddle.as_ref(), path, selection.tier)
            }
        }
    }

    /// 按生效引擎分派内存图像识别。
    ///
    /// 形参 `selection`：生效引擎与档位；
    /// 形参 `image`：已解码图像。
    fn recognize_image(
        &self,
        selection: EngineSelection,
        image: &DynamicImage,
    ) -> Result<Vec<OcrTextBlock>, AppError> {
        match selection.engine {
            OcrEngineType::OneOcr => {
                OneOcrPool::recognize_image(self.oneocr.as_ref(), image, selection.tier)
            }
            OcrEngineType::RustPaddleOcr => {
                PaddlePool::recognize_image(self.paddle.as_ref(), image, selection.tier)
            }
        }
    }

    /// 按生效引擎预热对应引擎池。
    ///
    /// 形参 `selection`：生效引擎与档位。
    fn warm_up(&self, selection: EngineSelection) -> Result<(), AppError> {
        match selection.engine {
            OcrEngineType::OneOcr => OneOcrPool::warm_up(self.oneocr.as_ref(), selection.tier),
            OcrEngineType::RustPaddleOcr => {
                PaddlePool::warm_up(self.paddle.as_ref(), selection.tier)
            }
        }
    }
}

/// `SystemConfigService` 的配置端口适配器：补充 OneOCR 原生文件探测所需的数据目录。
pub struct SystemConfigPort {
    /// 系统配置服务。
    service: Arc<SystemConfigService>,
    /// 应用数据目录（OneOCR 原生文件位于其 `oneocr` 子目录）。
    data_dir: PathBuf,
}

impl SystemConfigPort {
    /// 构造配置端口适配器。
    ///
    /// 形参 `service`：系统配置服务；
    /// 形参 `data_dir`：应用数据目录。
    pub fn new(service: Arc<SystemConfigService>, data_dir: impl Into<PathBuf>) -> Self {
        Self {
            service,
            data_dir: data_dir.into(),
        }
    }
}

impl OcrConfigPort for SystemConfigPort {
    /// 读取配置的识别引擎类型。
    fn engine_type(&self) -> OcrEngineType {
        self.service.get_ocr_engine_type()
    }

    /// 读取当前引擎下生效的模型档位。
    fn model_tier(&self) -> ModelTier {
        self.service.get_ocr_model_tier()
    }

    /// 读取指定引擎下生效的模型档位。
    ///
    /// 形参 `engine`：用于校验档位支持集的引擎。
    fn model_tier_for(&self, engine: OcrEngineType) -> ModelTier {
        self.service.get_ocr_model_tier_for(engine)
    }

    /// 解析二维码内容净化策略。
    ///
    /// 形参 `template_override`：模板级覆盖值。
    fn resolve_qr_sanitize(&self, template_override: Option<bool>) -> bool {
        self.service.resolve_qr_content_sanitize(template_override)
    }

    /// 探测 OneOCR 原生组件是否可用。
    ///
    /// 原文件既可能随应用分发在 `{data_dir}/oneocr/{变体}`，也可能仅存在于 Appx 安装目录；
    /// 因此复用带 Appx 回退的目录发现，而不是只查数据目录。
    ///
    /// 形参 `tier`：OneOCR 模型档位。
    fn one_ocr_available(&self, tier: ModelTier) -> bool {
        oneocr::is_available(&self.data_dir, tier)
    }
}

impl TemplateCatalog for OcrLabelTplService {
    /// 委托标签模板服务的启用模板池缓存。
    fn find_enabled(&self) -> Result<Arc<Vec<OcrLabelTpl>>, AppError> {
        OcrLabelTplService::find_enabled(self)
    }
}

impl MtrlLookup for OcrLabelSupMtrlService {
    /// 委托供应商物料服务按编码集合反查。
    ///
    /// 形参 `sup_codes`：启用的供应商编码集合；
    /// 形参 `sup_mtrl_code`：供应商物料编码。
    fn lookup(
        &self,
        sup_codes: &BTreeSet<String>,
        sup_mtrl_code: &str,
    ) -> Result<Vec<OcrLabelSupMtrl>, AppError> {
        self.find_mtrl_by_sup_codes_and_sup_mtrl_code(sup_codes, sup_mtrl_code)
    }
}

impl OcrLogStore for OcrLogService {
    /// 委托识别日志服务新增日志。
    ///
    /// 形参 `log`：待保存的识别日志；
    /// 形参 `actor`：当前操作人。
    fn insert(&self, log: &OcrLog, actor: &str) -> Result<i64, AppError> {
        OcrLogService::insert(self, log, actor)
    }

    /// 委托识别日志服务按识别号查询。
    ///
    /// 形参 `ocr_no`：识别号。
    fn find_by_ocr_no(&self, ocr_no: &str) -> Result<Option<OcrLog>, AppError> {
        OcrLogService::find_by_ocr_no(self, ocr_no)
    }

    /// 委托识别日志服务查询最新日志。
    fn find_latest(&self) -> Result<Option<OcrLog>, AppError> {
        OcrLogService::find_latest(self)
    }
}

/// 识别管线依赖集合；全部外部能力经端口注入。
pub struct OcrDependencies {
    /// 启用模板池。
    pub templates: Arc<dyn TemplateCatalog>,
    /// 供应商物料反查。
    pub mtrl: Arc<dyn MtrlLookup>,
    /// 识别日志读写。
    pub logs: Arc<dyn OcrLogStore>,
    /// OCR 系统配置。
    pub config: Arc<dyn OcrConfigPort>,
    /// 识别引擎路由。
    pub engine: Arc<dyn OcrEngineRouter>,
    /// 条码扫描器。
    pub barcode: Arc<dyn BarcodeScannerBackend>,
    /// 识别完成事件推送。
    pub events: Arc<dyn OcrEventSink>,
    /// 识别号生成使用的时间源。
    pub clock: Arc<dyn Fn() -> NaiveDateTime + Send + Sync>,
    /// 日期指令换算使用的时区偏移提供者：每次模板匹配调用一次，读取识别时刻的系统偏移。
    pub tz: Arc<dyn Fn() -> JavaTz + Send + Sync>,
    /// 识别日志审计人提供者：落库时调用一次，读取当前登录会话用户。
    ///
    /// 源项目由进程级 `UserSession` 取当前登录用户；应用装配注入读取会话状态的闭包，
    /// 未登录或状态不可读时由提供者回退为系统操作人。
    pub actor: Arc<dyn Fn() -> String + Send + Sync>,
    /// 条码任务 join 上限（生产 30 秒；测试可缩短）。
    pub barcode_join_timeout: Duration,
}

/// 识别管线：同步核心与异步门面，可在多线程环境共享。
pub struct OcrPipeline {
    /// 注入的依赖集合。
    deps: OcrDependencies,
    /// 并发识别信号量（容量 [`RECOGNIZE_CONCURRENCY`]）。
    semaphore: Arc<Semaphore>,
    /// 待用扫码内容（一次性）；登记非空白内容，下一次图片识别消费后清空。
    pending_scanned_qrcode: Mutex<Option<String>>,
    /// 后台预热是否已启动：进程内只预热一次。
    warm_up_started: AtomicBool,
}

/// 条码后台任务产物：同一次解码得到的原图与条码明细。
struct BarcodeScan {
    /// 条码明细；扫描异常或超时时为空列表。
    barcodes: Vec<Barcode>,
    /// 已解码原图，供标签块精识别复用；解码失败时为 `None`。以 `Arc` 共享，避免整图深拷贝。
    image: Option<Arc<DynamicImage>>,
}

impl BarcodeScan {
    /// 异常/超时兜底结果：无共享图、无条码。
    fn empty() -> Self {
        Self {
            barcodes: Vec::new(),
            image: None,
        }
    }
}

/// 一次识别执行的产物：正常完成，或模板池读取的内部异常。
///
/// `Internal` 表示模板匹配入口的模板池读取（`find_enabled`）异常（源项目会让其逃逸到
/// 全局异常处理并返回 500）；物料反查异常在管线内告警并按空结果继续，不上浮。管线已先
/// 按失败语义发布事件与 FAILED 日志，同时保留原始错误供传输层映射。
pub enum RecognizeRun {
    /// 正常完成；识别本身失败（引擎故障、落库失败）也归入此类，REST 仍返回 200。
    Completed(OcrResult),
    /// 模板匹配阶段内部异常：失败事件已发布，原始错误交由传输层处理。
    Internal {
        /// 已发布的失败识别结果，供 UI/日志与普通失败保持一致。
        result: OcrResult,
        /// 原始内部错误，传输层据此返回 500。
        error: AppError,
    },
}

impl RecognizeRun {
    /// 取出识别结果；内部异常返回已发布的失败结果。
    ///
    /// 供只关心结果的 UI、文件夹监控等调用方使用，不感知内部异常类型。
    pub fn into_result(self) -> OcrResult {
        match self {
            Self::Completed(result) => result,
            Self::Internal { result, .. } => result,
        }
    }
}

/// 工作台二维码识别条目：按净化策略映射后的码内容与图片像素包围盒。
#[derive(Debug, Clone, PartialEq)]
pub struct WorkbenchQr {
    /// 码内容（净化策略开启时已剥离控制/零宽/方向/软连字符）。
    pub content: String,
    /// 码在图片中的像素包围盒；识别器未给出时为 `None`。
    pub bbox: Option<BarcodeBbox>,
}

/// 工作台结构化识别结果：文字行与二维码两轨各自独立成败。
///
/// 只执行引擎识别与矩阵码扫描，不匹配模板、不写识别日志、不发布事件、不落库，
/// 供「从图生成」工作台按轨展示错误并分别重试或应用结果。
#[derive(Debug, Clone)]
pub struct WorkbenchRecognition {
    /// 文字轨：结构化文本行（Java 空白行已过滤）。
    pub blocks: Result<Vec<OcrTextBlock>, AppError>,
    /// 码轨：矩阵码内容列表（已按净化策略映射）。
    pub qr: Result<Vec<WorkbenchQr>, AppError>,
}

impl OcrPipeline {
    /// 构造识别管线。
    ///
    /// 形参 `deps`：全部外部依赖。
    pub fn new(deps: OcrDependencies) -> Arc<Self> {
        Arc::new(Self {
            deps,
            semaphore: Arc::new(Semaphore::new(RECOGNIZE_CONCURRENCY)),
            pending_scanned_qrcode: Mutex::new(None),
            warm_up_started: AtomicBool::new(false),
        })
    }

    /// 以指定图片路径执行一次异步识别，仅返回识别结果。
    ///
    /// 供 UI、文件夹监控等只关心结果的调用方使用；内部异常已发布失败事件，此处按
    /// [`RecognizeRun::into_result`] 折算，与普通失败结果不可区分。
    ///
    /// 形参 `image_path`：待识别图片路径；`None` 表示无路径（引擎将按空路径处理）。
    pub async fn recognize(self: &Arc<Self>, image_path: Option<String>) -> OcrResult {
        self.recognize_run(image_path).await.into_result()
    }

    /// 以指定图片路径执行一次异步识别，区分正常完成与内部异常。
    ///
    /// 信号量关闭/取消时发布 [`INTERRUPTED_ERROR`] 失败结果并归为正常完成；阻塞识别经
    /// `spawn_blocking` 执行，不占用 tokio 工作线程；模板池读取异常先发布失败事件，再以
    /// [`RecognizeRun::Internal`] 上浮，供传输层映射 500。
    ///
    /// 形参 `image_path`：待识别图片路径；`None` 表示无路径（引擎将按空路径处理）。
    pub async fn recognize_run(self: &Arc<Self>, image_path: Option<String>) -> RecognizeRun {
        let ocr_no = self.new_ocr_no();
        let permit = match Arc::clone(&self.semaphore).acquire_owned().await {
            Ok(permit) => permit,
            Err(_) => {
                return RecognizeRun::Completed(self.publish_failure(
                    image_path,
                    String::new(),
                    INTERRUPTED_ERROR,
                    ocr_no,
                ));
            }
        };
        let pipeline = Arc::clone(self);
        let ocr_no_for_join = ocr_no.clone();
        let path_for_join = image_path.clone();
        match tokio::task::spawn_blocking(move || {
            pipeline.run_with_permit(image_path, ocr_no, permit)
        })
        .await
        {
            Ok(run) => run,
            Err(error) => {
                // JoinError 仅覆盖任务 panic/取消，属于罕见路径；识别号与原路径已提前克隆。
                warn!("OCR 识别任务异常结束: {error}");
                RecognizeRun::Completed(self.publish_failure(
                    path_for_join,
                    String::new(),
                    TASK_FAILED_ERROR,
                    ocr_no_for_join,
                ))
            }
        }
    }

    /// 同步执行一次识别（测试/文件夹监控等非异步调用方使用）。
    ///
    /// 内部异常同样折算为失败结果，不向调用方抛出。
    ///
    /// 形参 `image_path`：待识别图片路径；`None` 表示无路径。
    pub fn recognize_blocking(&self, image_path: Option<String>) -> OcrResult {
        let ocr_no = self.new_ocr_no();
        self.recognize_blocking_with_ocr_no(image_path, ocr_no)
            .into_result()
    }

    /// 工作台结构化识别：仅引擎文字行 + 矩阵码扫描，两轨独立返回成败。
    ///
    /// 与完整识别管线隔离：不读取模板、不写识别日志、不发布事件、不消费待用扫码内容；
    /// 文字引擎按当前配置裁决生效引擎与档位。二维码内容按 `sanitize` 策略映射
    /// （true=剥离控制/零宽/方向/软连字符；false=原样透传），与识别运行时的消费点
    /// 净化语义一致。码轨扫描异常在真实扫描器内已降级为空列表，此处仅转述错误。
    ///
    /// 形参 `path`：待识别图片路径；
    /// 形参 `sanitize`：码内容净化策略。
    pub fn recognize_for_workbench(&self, path: &Path, sanitize: bool) -> WorkbenchRecognition {
        let _perf = perf::scope("workbench.recognize");
        let selection = match self.deps.engine.effective(self.deps.config.as_ref()) {
            Ok(selection) => selection,
            Err(error) => {
                // 配置引擎不可用：文字轨直接失败；码轨不依赖 OCR 引擎，仍按原文件扫描。
                let qr = {
                    let _perf = perf::scope("workbench.qr");
                    self.scan_workbench_qr(path, None, sanitize)
                };
                return WorkbenchRecognition {
                    blocks: Err(error),
                    qr,
                };
            }
        };
        // 参考图只解码一次，供文字引擎与码轨扫描共用；解码失败时各入口按原路径自行读盘，
        // 保留原有错误文案。
        let shared_image = image::open(path).ok().map(Arc::new);
        let blocks = {
            let _perf = perf::scope("workbench.ocr");
            match shared_image.as_deref() {
                Some(image) => self.deps.engine.recognize_image(selection, image),
                None => self.deps.engine.recognize_file(selection, path),
            }
            .map(filter_non_blank)
        };
        let qr = {
            let _perf = perf::scope("workbench.qr");
            self.scan_workbench_qr(path, shared_image.as_deref(), sanitize)
        };
        WorkbenchRecognition { blocks, qr }
    }

    /// 扫描工作台二维码：复用调用方已解码的原图，缺失时回退文件入口。
    ///
    /// 形参 `path`：图片路径；
    /// 形参 `image`：已解码的共享原图，可为 `None`；
    /// 形参 `sanitize`：码内容净化策略。
    fn scan_workbench_qr(
        &self,
        path: &Path,
        image: Option<&DynamicImage>,
        sanitize: bool,
    ) -> Result<Vec<WorkbenchQr>, AppError> {
        let barcodes = {
            let _perf = perf::scope("workbench.qr.decode");
            match image {
                Some(image) => {
                    let _perf_scan = perf::scope("workbench.qr.scan");
                    self.deps.barcode.scan_matrix_image(image, Some(path))
                }
                None => self.deps.barcode.scan_matrix(path),
            }
        }?;
        Ok(barcodes
            .into_iter()
            .filter(|barcode| barcode.matrix)
            .map(|barcode| WorkbenchQr {
                content: if sanitize {
                    sanitize_qr_content(Some(&barcode.content))
                } else {
                    barcode.content
                },
                bbox: barcode.bbox,
            })
            .collect())
    }

    /// 以手工扫码内容执行异步模板匹配（不受识别信号量限制）。
    ///
    /// 形参 `qrcode_content`：扫码枪/手工录入的二维码内容（原始控制字符形态）；
    /// 形参 `ocr_text`：当前识别结果的 OCR 原文，`None` 视为空串；
    /// 形参 `image_path`：当前识别图片路径，可为 `None`。
    pub async fn recognize_qrcode(
        self: &Arc<Self>,
        qrcode_content: String,
        ocr_text: Option<String>,
        image_path: Option<String>,
    ) -> OcrResult {
        let pipeline = Arc::clone(self);
        let path_for_join = image_path.clone();
        let text_for_join = ocr_text.clone().unwrap_or_default();
        match tokio::task::spawn_blocking(move || {
            pipeline.recognize_qrcode_blocking(qrcode_content, ocr_text, image_path)
        })
        .await
        {
            Ok(result) => result,
            Err(error) => {
                warn!("扫码匹配任务异常结束: {error}");
                let ocr_no = self.new_ocr_no();
                self.publish_failure(path_for_join, text_for_join, TASK_FAILED_ERROR, ocr_no)
            }
        }
    }

    /// 以手工扫码内容同步执行模板匹配。
    ///
    /// 仅当命中模板且至少一个目标字段提取到非空值时落库并发布事件；未达条件仅返回结果，
    /// 不产生日志、不推送。
    ///
    /// 形参 `qrcode_content`：扫码枪/手工录入的二维码内容；
    /// 形参 `ocr_text`：当前识别结果的 OCR 原文，`None` 视为空串；
    /// 形参 `image_path`：当前识别图片路径，可为 `None`。
    pub fn recognize_qrcode_blocking(
        &self,
        qrcode_content: String,
        ocr_text: Option<String>,
        image_path: Option<String>,
    ) -> OcrResult {
        let ocr_no = self.new_ocr_no();
        // 识别开始即登记会话归属，完成事件按开始时刻的会话代际入队。
        self.deps.events.begin_recognition(&ocr_no);
        let ocr_text = ocr_text.unwrap_or_default();
        let barcodes = vec![Barcode {
            r#type: SCANNED_QRCODE_TYPE.to_owned(),
            content: qrcode_content,
            matrix: true,
            bbox: None,
        }];
        let result = match self.match_templates(
            &ocr_no,
            image_path.clone(),
            &ocr_text,
            &[],
            &barcodes,
            None,
            None,
        ) {
            Ok(result) => result,
            Err(error) => {
                return self.publish_failure(image_path, ocr_text, error.to_string(), ocr_no);
            }
        };
        // 未命中或命中但字段全空：不落库、不推送，由界面保持原状。
        if !result.has_matched_field_values() {
            // 本次识别不会发布事件，撤销会话归属登记。
            self.deps.events.end_recognition(&ocr_no);
            return result;
        }
        match self.persist_record(&result) {
            Ok(log) => {
                self.deps.events.publish(OcrDoneEvent {
                    log: Some(log),
                    result: result.clone(),
                });
                result
            }
            Err(error) => {
                warn!("扫码匹配记录落库失败: {error}");
                self.publish_failure(image_path, ocr_text, PERSIST_FAILED_ERROR, ocr_no)
            }
        }
    }

    /// 登记扫码枪录入的二维码内容，供下一次图片识别一次性使用。
    ///
    /// `None` 与 Java 空白内容直接忽略，避免污染待用状态。
    ///
    /// 形参 `content`：原始控制字符形态的二维码内容。
    pub fn register_pending_scanned_qrcode(&self, content: Option<&str>) {
        let Some(content) = content.filter(|value| !java_is_blank(value)) else {
            return;
        };
        let mut pending = self
            .pending_scanned_qrcode
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *pending = Some(content.to_owned());
    }

    /// 启动后台预热（仅首次调用生效，不阻塞调用线程）。
    ///
    /// 预热包含引擎池单实例加载与 64×64 白图识别，把引擎冷启动成本从首张业务图片转移
    /// 到启动空闲期；条码扫描无全局冷启动状态且预热会占用 CPU，不再预热；失败仅告警。
    pub fn warm_up_async(self: &Arc<Self>) {
        if self
            .warm_up_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let pipeline = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("ocr-warmup".to_owned())
            .spawn(move || pipeline.warm_up());
        if let Err(error) = spawned {
            warn!("启动 OCR 预热线程失败（不影响正常识别）: {error}");
        }
    }

    /// 返回当前生效的引擎与档位快照；配置的引擎在本机不可用时返回错误。
    pub fn effective_engine(&self) -> Result<EngineSelection, AppError> {
        self.deps.engine.effective(self.deps.config.as_ref())
    }

    /// 从最新识别日志恢复历史结果，供识别中心切回时恢复显示。
    ///
    /// 恢复图像路径、OCR 原文、字段提取、物料匹配、选定二维码与供应商快照；模板、得分、
    /// 候选供应商与失败原因仅存在于识别时的内存状态，恢复后置空。反序列化损坏时回退空结构。
    pub fn get_latest_result(&self) -> Result<Option<OcrResult>, AppError> {
        let Some(log) = self.deps.logs.find_latest()? else {
            return Ok(None);
        };
        let MatchedData {
            sup,
            fields,
            mtrl_matches,
            selected_qrcode,
        } = deserialize_matched_data(log.matched_data.as_deref());
        let selected_sup = sup.map(|snapshot| OcrLabelSup {
            id: 0,
            code: snapshot.code,
            name: snapshot.name,
            enabled: true,
            remark: None,
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        });
        Ok(Some(OcrResult {
            ocr_no: log.ocr_no.clone().unwrap_or_default(),
            image_path: log.image_path.clone(),
            ocr_text: log.ocr_result.clone(),
            qrcode_result: log.qrcode_result.clone(),
            template: None,
            score: 0.0,
            candidate_sups: Vec::new(),
            selected_sup,
            field_extractions: fields,
            hit_rules: Vec::new(),
            mtrl_matches,
            selected_qrcode,
            error_message: None,
        }))
    }

    /// 生成一次识别号：时间取注入时钟，后缀取随机十六进制。
    fn new_ocr_no(&self) -> String {
        generate_at((self.deps.clock)(), || rand::random_range(0..1_i32 << 16))
    }

    /// 在持有并发许可期间执行同步识别，许可随任务结束释放。
    ///
    /// 形参 `image_path`：待识别图片路径；
    /// 形参 `ocr_no`：本次识别号；
    /// 形参 `permit`：并发许可（仅用于延后释放）。
    fn run_with_permit(
        &self,
        image_path: Option<String>,
        ocr_no: String,
        permit: OwnedSemaphorePermit,
    ) -> RecognizeRun {
        let run = self.recognize_blocking_with_ocr_no(image_path, ocr_no);
        drop(permit);
        run
    }

    /// 同步识别核心：条码前置并行、OCR 主识别、模板匹配、落库与事件发布。
    ///
    /// 引擎故障、落库失败折算为已发布的失败结果并归为 [`RecognizeRun::Completed`]；
    /// 模板池读取异常先发布失败事件，再以 [`RecognizeRun::Internal`] 携带原始错误上浮；
    /// 物料反查异常在 `resolve_mtrl_matches` 内告警并按空结果继续。
    ///
    /// 形参 `image_path`：待识别图片路径；
    /// 形参 `ocr_no`：本次识别号（贯穿成功/失败/落库全路径）。
    fn recognize_blocking_with_ocr_no(
        &self,
        image_path: Option<String>,
        ocr_no: String,
    ) -> RecognizeRun {
        let _perf = perf::scope("ocr.recognize");
        // 解析引擎前登记会话归属：即使后续失败发布，也按识别开始时的会话代际入队。
        // 本函数所有退出路径要么发布失败事件要么发布成功事件，无需撤销登记。
        self.deps.events.begin_recognition(&ocr_no);
        // 引擎快照本方法内只解析一次，OCR 与块精识别共用，避免配置中途变化导致前后不一致。
        // 配置的引擎不可用时直接发布失败事件阻断识别：不进入解码、条码、OCR、匹配与成功落库。
        let effective = match self.effective_engine() {
            Ok(selection) => selection,
            Err(error) => {
                warn!(
                    "OCR 识别失败(image={}): {error}",
                    image_path.as_deref().unwrap_or("")
                );
                return RecognizeRun::Completed(self.publish_failure(
                    image_path,
                    String::new(),
                    error.to_string(),
                    ocr_no,
                ));
            }
        };
        let path = image_path.as_deref().map(Path::new);
        // 两种引擎都先解码一次，供条码与主识别共用；解码失败时退回各引擎的文件入口，
        // 保留其原有的读图错误文案。共享图以 `Arc` 传递，避免条码线程与主识别各持一份
        // 整图深拷贝。
        let shared_image: Option<Arc<DynamicImage>> = {
            let _perf = perf::scope("ocr.decode_shared");
            path.and_then(|path| image::open(path).ok()).map(Arc::new)
        };
        let barcode_rx = self.start_barcode_task(image_path.as_deref(), shared_image.clone());
        let blocks = match self.recognize_image_blocks(path, effective, shared_image.as_deref()) {
            Ok(blocks) => blocks,
            Err(error) => {
                // OCR 失败：先等待条码任务结束（丢弃结果），再发布失败事件。
                warn!("OCR 识别失败: {error}");
                let _perf = perf::scope("ocr.wait_barcode_on_failure");
                let _ = barcode_rx.recv_timeout(self.deps.barcode_join_timeout);
                return RecognizeRun::Completed(self.publish_failure(
                    image_path,
                    String::new(),
                    error.to_string(),
                    ocr_no,
                ));
            }
        };
        let mut lines: Vec<&str> = Vec::with_capacity(blocks.len());
        for block in &blocks {
            if !java_is_blank(&block.text) {
                lines.push(&block.text);
            }
        }
        let ocr_text = lines.join("\n");
        let barcode_scan = {
            let _perf = perf::scope("ocr.wait_barcode");
            match barcode_rx.recv_timeout(self.deps.barcode_join_timeout) {
                Ok(scan) => scan,
                // 超时/中断：放弃本次条码结果，管线降级为无条码继续；后台线程完成扫描后自然退出。
                Err(_) => BarcodeScan::empty(),
            }
        };
        let barcodes = self.consume_pending_scanned_qrcode(barcode_scan.barcodes);
        let result = match self.match_templates(
            &ocr_no,
            image_path.clone(),
            &ocr_text,
            &blocks,
            &barcodes,
            barcode_scan.image.as_deref(),
            Some(effective),
        ) {
            Ok(result) => result,
            Err(error) => {
                // 模板池读取异常：Java 侧会逃逸到全局异常处理，故先按原语义发布失败事件
                // 与 FAILED 日志，再把原始错误交给传输层映射 500（物料反查异常在
                // resolve_mtrl_matches 内告警并按空结果继续，不上浮）。
                warn!("模板匹配失败: {error}");
                let result = self.publish_failure(image_path, ocr_text, error.to_string(), ocr_no);
                return RecognizeRun::Internal { result, error };
            }
        };
        let persisted = {
            let _perf = perf::scope("ocr.persist");
            self.persist_record(&result)
        };
        match persisted {
            Ok(log) => {
                let _perf = perf::scope("ocr.publish");
                self.deps.events.publish(OcrDoneEvent {
                    log: Some(log),
                    result: result.clone(),
                });
                RecognizeRun::Completed(result)
            }
            Err(error) => {
                warn!("识别记录落库失败: {error}");
                RecognizeRun::Completed(self.publish_failure(
                    image_path,
                    ocr_text,
                    PERSIST_FAILED_ERROR,
                    ocr_no,
                ))
            }
        }
    }

    /// 提交条码识别任务并返回结果接收端。
    ///
    /// 条码线程持有进程级互斥量串行执行（对齐源项目单线程执行器），结果经通道回传；
    /// 线程只调用扫描器，不触碰数据库与事件端口。每次识别派生独立 worker 线程，调用方
    /// 超时后任务在后台自然结束；共享原图以 `Arc` 传递，避免整图深拷贝。
    ///
    /// 形参 `image_path`：图片路径；
    /// 形参 `shared_image`：调用方已解码的共享原图，可为 `None`。
    fn start_barcode_task(
        &self,
        image_path: Option<&str>,
        shared_image: Option<Arc<DynamicImage>>,
    ) -> Receiver<BarcodeScan> {
        let (sender, receiver) = channel();
        let scanner = Arc::clone(&self.deps.barcode);
        let path = image_path.map(str::to_owned);
        let spawned = std::thread::Builder::new()
            .name("ocr-barcode-worker".to_owned())
            .spawn(move || {
                let scan = run_barcode_scan(scanner.as_ref(), path.as_deref(), shared_image);
                let _ = sender.send(scan);
            });
        if let Err(error) = spawned {
            warn!("启动条码识别线程失败，本次按无条码继续: {error}");
        }
        receiver
    }

    /// 消费一次性待用扫码内容，决定本次识别的码轨输入。
    ///
    /// 图片未检出矩阵码时以待用内容合成无位置二维码；已检出矩阵码时一律采用图片检出码并
    /// 丢弃待用内容；无论是否采用，消费后立即清空。
    ///
    /// 形参 `detected`：图片识别检出的条码明细。
    fn consume_pending_scanned_qrcode(&self, detected: Vec<Barcode>) -> Vec<Barcode> {
        let pending = {
            let mut guard = self
                .pending_scanned_qrcode
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.take()
        };
        let Some(pending) = pending.filter(|value| !java_is_blank(value)) else {
            return detected;
        };
        if detected.iter().any(|barcode| barcode.matrix) {
            return detected;
        }
        vec![Barcode {
            r#type: SCANNED_QRCODE_TYPE.to_owned(),
            content: pending,
            matrix: true,
            bbox: None,
        }]
    }

    /// 识别图片的结构化文本行：两种引擎都优先消费共享图，缺失时走文件入口；
    /// 返回前再过滤一次 Java 空白行，保证全文口径与源项目一致。
    ///
    /// 形参 `path`：图片路径，可为 `None`；
    /// 形参 `selection`：生效引擎与档位；
    /// 形参 `shared_image`：调用方已解码的共享原图，可为 `None`。
    fn recognize_image_blocks(
        &self,
        path: Option<&Path>,
        selection: EngineSelection,
        shared_image: Option<&DynamicImage>,
    ) -> Result<Vec<OcrTextBlock>, AppError> {
        let _perf = perf::scope("ocr.recognize_blocks");
        if let Some(image) = shared_image {
            let _perf_engine = perf::scope("ocr.engine_recognize");
            let blocks = self.deps.engine.recognize_image(selection, image)?;
            return Ok(filter_non_blank(blocks));
        }
        let path = path.unwrap_or(Path::new(""));
        let _perf_engine = perf::scope("ocr.engine_recognize_file");
        let blocks = self.deps.engine.recognize_file(selection, path)?;
        Ok(filter_non_blank(blocks))
    }

    /// 以 OCR 全文、结构化行框与条码明细执行模板匹配并构建识别结果（纯匹配）。
    ///
    /// 形参 `ocr_no`：本次识别号；
    /// 形参 `image_path`：识别图片路径；
    /// 形参 `ocr_text`：OCR 全文（空串表示仅码轨）；
    /// 形参 `blocks`：结构化文本行列表（聚类为标签块供逐块打分）；
    /// 形参 `barcodes`：条码识别明细列表；
    /// 形参 `source_image`：已解码原图，供块精识别复用；
    /// 形参 `selection`：生效引擎与档位快照；`None` 表示本次匹配不做块精识别
    /// （手工扫码无图像块，无需触发 OneOCR 可用性探测）。
    #[allow(clippy::too_many_arguments)]
    fn match_templates(
        &self,
        ocr_no: &str,
        image_path: Option<String>,
        ocr_text: &str,
        blocks: &[OcrTextBlock],
        barcodes: &[Barcode],
        source_image: Option<&DynamicImage>,
        selection: Option<EngineSelection>,
    ) -> Result<OcrResult, AppError> {
        let _perf = perf::scope("ocr.match_templates");
        let templates = {
            let _perf = perf::scope("ocr.match.templates_find_enabled");
            self.deps.templates.find_enabled()?
        };
        // 二维码轨道只收矩阵码：一维码不参与选定/提取与 qrcode_result。
        let matrix_barcodes = matrix_only(barcodes);
        let qrcode_result = serialize_qrcodes(&qr_items_of(&matrix_barcodes));
        let mut template: Option<OcrLabelTpl> = None;
        let mut score = 0.0;
        let mut hit_rules = Vec::new();
        let mut fields = Vec::new();
        let mut candidates = Vec::new();
        let mut selected_sup = None;
        let mut selected_qrcode = None;
        if !templates.is_empty() {
            // 仅普通图片识别（带生效引擎快照）且存在文本块时才做块精识别。
            let refined = match selection {
                Some(selection) if !blocks.is_empty() => {
                    let _perf = perf::scope("ocr.match.refine_blocks");
                    self.refined_block_texts(
                        image_path.as_deref(),
                        blocks,
                        &templates,
                        source_image,
                        selection,
                    )
                }
                _ => HashMap::new(),
            };
            let mut refine = |block: &LabelBlock| refined.get(block).cloned();
            // 时区偏移每次匹配读取一次：跨夏令时或运行期修改系统时区后，下一次识别即生效。
            let tz = (self.deps.tz)();
            let best = pick_best_template(
                image_path.as_deref(),
                Some(ocr_text),
                blocks,
                &matrix_barcodes,
                &templates,
                &mut refine,
                |template_override| self.deps.config.resolve_qr_sanitize(template_override),
                tz,
            );
            if let Some(choice) = best {
                let best_score = choice.score;
                let matched_template = best_score.template;
                template = Some(matched_template.clone());
                score = best_score.score;
                hit_rules = best_score.hits;
                fields = best_score.extractions;
                selected_qrcode = best_score.selected_qrcode;
                candidates = rank_sups(&matched_template.sups, ocr_text);
                if candidates.is_empty() {
                    warn!(
                        "模板 \"{}\" 命中但未关联任何供应商,需运维补全配置",
                        matched_template.code
                    );
                } else {
                    selected_sup = candidates.first().cloned();
                }
            }
        }
        let mtrl_matches = match template.as_ref() {
            Some(template) => {
                let mut lookup = |sup_codes: &BTreeSet<String>, sup_mtrl_code: &str| {
                    self.deps.mtrl.lookup(sup_codes, sup_mtrl_code)
                };
                resolve_mtrl_matches(template, &fields, &mut lookup)
            }
            None => Vec::new(),
        };
        Ok(OcrResult {
            ocr_no: ocr_no.to_owned(),
            image_path,
            ocr_text: Some(ocr_text.to_owned()),
            qrcode_result,
            template,
            score,
            candidate_sups: candidates,
            selected_sup,
            field_extractions: fields,
            hit_rules,
            mtrl_matches,
            selected_qrcode,
            error_message: None,
        })
    }

    /// 为命中锚点的标签块并行精识别，返回「块 → 精识别文本」映射。
    ///
    /// 触发条件与源项目一致：有图片路径、块宽高为正、块文本命中任一模板的可用字面量锚点；
    /// 精识别失败或空白的结果不写入映射，调用方回退首遍块文本。
    ///
    /// 形参 `image_path`：识别图片路径，可为 `None`；
    /// 形参 `blocks`：结构化文本行列表；
    /// 形参 `templates`：启用模板池（提供锚点判定）；
    /// 形参 `source_image`：已解码原图，可为 `None`；
    /// 形参 `selection`：生效引擎与档位快照。
    fn refined_block_texts(
        &self,
        image_path: Option<&str>,
        blocks: &[OcrTextBlock],
        templates: &[OcrLabelTpl],
        source_image: Option<&DynamicImage>,
        selection: EngineSelection,
    ) -> HashMap<LabelBlock, String> {
        let Some(image_path) = image_path else {
            return HashMap::new();
        };
        let refinable: Vec<LabelBlock> = cluster(blocks)
            .into_iter()
            .filter(|block| {
                block.width > 0 && block.height > 0 && has_usable_anchor(block, templates)
            })
            .collect();
        if refinable.is_empty() {
            return HashMap::new();
        }
        let refined = refine_blocks(
            image_path,
            &refinable,
            selection,
            self.deps.engine.as_ref(),
            source_image,
        );
        refinable
            .into_iter()
            .zip(refined)
            .filter_map(|(block, text)| text.map(|text| (block, text)))
            .collect()
    }

    /// 持久化识别日志并回填自增主键与审计人。
    ///
    /// 形参 `result`：识别结果（失败结果同样落 FAILED 日志）。
    fn persist_record(&self, result: &OcrResult) -> Result<OcrLog, AppError> {
        let snapshot = result.selected_sup.as_ref().map(|sup| SupSnapshot {
            code: sup.code.clone(),
            name: sup.name.clone(),
        });
        let mut log = OcrLog {
            id: 0,
            ocr_no: Some(result.ocr_no.clone()),
            image_path: result.image_path.clone(),
            ocr_result: result.ocr_text.clone(),
            qrcode_result: result.qrcode_result.clone(),
            matched_data: Some(serialize_matched_data(
                snapshot.as_ref(),
                &result.field_extractions,
                &result.mtrl_matches,
                result.selected_qrcode.as_deref(),
            )),
            status: if result.is_matched() {
                LogStatus::Success
            } else {
                LogStatus::Failed
            },
            printed_at: None,
            remark: None,
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        };
        // 审计人在落库时取一次：登录/登出后的识别立即反映到审计列，无需重建管线。
        let actor = (self.deps.actor)();
        log.id = self.deps.logs.insert(&log, &actor)?;
        Ok(log)
    }

    /// 供外部入口（如文件夹监控）发布一次识别失败结果。
    ///
    /// 管线自身的异步入口已把全部异常折算为失败结果；监控等外部适配器在调用线程中捕获
    /// 到管线实现异常时，需要复用同一落库与事件语义，故暴露本包装。
    ///
    /// 形参 `image_path`：图片路径，可为 `None`；
    /// 形参 `ocr_text`：OCR 原文（异常时通常为空串）；
    /// 形参 `error_message`：用户可读失败原因。
    ///
    /// 识别号内部生成；落库失败时仍发布事件（`log=None`），不向调用方抛出。
    pub fn publish_failure_external(
        &self,
        image_path: Option<&str>,
        ocr_text: &str,
        error_message: &str,
    ) -> OcrResult {
        let ocr_no = self.new_ocr_no();
        self.publish_failure(
            image_path.map(str::to_owned),
            ocr_text.to_owned(),
            error_message,
            ocr_no,
        )
    }

    /// 发布识别失败事件：构造失败结果，尽力落库 FAILED 记录，再发布事件。
    ///
    /// 落库也失败时仅发布事件（`log=None`），绝不向调用方抛出。
    ///
    /// 形参 `image_path`：实时图路径；
    /// 形参 `ocr_text`：OCR 全文（引擎故障时为空串）；
    /// 形参 `error_message`：用户可读失败原因；
    /// 形参 `ocr_no`：本次识别号。
    fn publish_failure(
        &self,
        image_path: Option<String>,
        ocr_text: String,
        error_message: impl Into<String>,
        ocr_no: String,
    ) -> OcrResult {
        let result = OcrResult::failed(ocr_no, image_path, Some(ocr_text), error_message);
        match self.persist_record(&result) {
            Ok(log) => {
                self.deps.events.publish(OcrDoneEvent {
                    log: Some(log),
                    result: result.clone(),
                });
            }
            Err(error) => {
                warn!("失败记录落库也失败,仅发布事件: {error}");
                self.deps.events.publish(OcrDoneEvent {
                    log: None,
                    result: result.clone(),
                });
            }
        }
        result
    }

    /// 执行同步预热：创建引擎池唯一实例并用 64×64 白图识别一次，失败仅告警。
    fn warm_up(&self) {
        let _perf = perf::scope("ocr.warmup");
        let selection = match self.effective_engine() {
            Ok(selection) => selection,
            Err(error) => {
                // 配置引擎不可用不阻断启动：预热尽力而为，仅记录日志。
                warn!("OCR 预热跳过: {error}");
                return;
            }
        };
        {
            let _perf_engine = perf::scope("ocr.warmup.engine");
            if let Err(error) = self.deps.engine.warm_up(selection) {
                warn!("OCR 引擎池预热失败（不影响正常识别）: {error}");
            }
        }
        let white = DynamicImage::ImageRgba8(RgbaImage::from_pixel(
            WARMUP_OCR_SIZE,
            WARMUP_OCR_SIZE,
            Rgba([255, 255, 255, 255]),
        ));
        {
            let _perf_white = perf::scope("ocr.warmup.white");
            if let Err(error) = self.deps.engine.recognize_image(selection, &white) {
                warn!("OCR 引擎预热识别失败（不影响正常识别）: {error}");
            }
        }
    }
}

/// 过滤 Java 空白文本行。
///
/// 形参 `blocks`：引擎返回的文本行列表。
fn filter_non_blank(blocks: Vec<OcrTextBlock>) -> Vec<OcrTextBlock> {
    blocks
        .into_iter()
        .filter(|block| !java_is_blank(&block.text))
        .collect()
}

/// 条码后台任务主体：串行执行，优先复用共享原图，解码失败回退文件入口。
///
/// 形参 `scanner`：条码扫描后端；
/// 形参 `image_path`：图片路径，可为 `None`；
/// 形参 `shared_image`：调用方已解码的共享原图，可为 `None`。
fn run_barcode_scan(
    scanner: &dyn BarcodeScannerBackend,
    image_path: Option<&str>,
    shared_image: Option<Arc<DynamicImage>>,
) -> BarcodeScan {
    let _perf = perf::scope("barcode.run");
    // 进程级互斥：即使多个识别并发，条码任务也按加锁顺序串行执行。
    let _guard = {
        let _perf_lock = perf::scope("barcode.lock_wait");
        BARCODE_EXECUTION_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    };
    let path = image_path.map(Path::new);
    let image = shared_image.or_else(|| {
        let _perf = perf::scope("barcode.decode_file");
        path.and_then(|path| image::open(path).ok()).map(Arc::new)
    });
    match image {
        Some(image) => {
            let barcodes = {
                let _perf_scan = perf::scope("barcode.scan_image");
                match scanner.scan_matrix_image(image.as_ref(), path) {
                    Ok(barcodes) => barcodes,
                    Err(error) => {
                        warn!("二维条码扫描失败,按无条码继续: {error}");
                        Vec::new()
                    }
                }
            };
            BarcodeScan {
                barcodes,
                image: Some(image),
            }
        }
        None => {
            let barcodes = match path {
                Some(path) => match scanner.scan_matrix(path) {
                    Ok(barcodes) => barcodes,
                    Err(error) => {
                        warn!("二维条码扫描失败,按无条码继续: {error}");
                        Vec::new()
                    }
                },
                None => Vec::new(),
            };
            BarcodeScan {
                barcodes,
                image: None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeSet, VecDeque};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, RwLock};
    use std::time::{Duration, Instant};

    use chrono::NaiveDateTime;
    use image::{DynamicImage, Rgba, RgbaImage};
    use ol_core::error::AppError;
    use ol_core::javacompat::datetime::JavaTz;
    use ol_core::model::label::{
        OcrLabelSup, OcrLabelSupMtrl, OcrLabelTpl, OcrLabelTplRule, OcrLabelTplSup,
    };
    use ol_core::model::ocr::{Barcode, BarcodeBbox, LogStatus, OcrLog, deserialize_qrcodes};
    use ol_core::model::{ModelTier, OcrEngineType};
    use ol_core::rule::block::OcrTextBlock;

    use super::{
        DefaultEngineRouter, INTERRUPTED_ERROR, MtrlLookup, OcrConfigPort, OcrDependencies,
        OcrEngineRouter, OcrLogStore, OcrPipeline, PERSIST_FAILED_ERROR, RecognizeRun,
        SYSTEM_ACTOR, TASK_FAILED_ERROR, TemplateCatalog,
    };
    use crate::engine::{BarcodeScannerBackend, EngineSelection, OneOcrPool, PaddlePool};
    use crate::events::{OcrDoneEvent, OcrEventSink};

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

    /// 测试模板池：读取失败，模拟模板池数据库异常。
    struct FailingCatalog;

    impl TemplateCatalog for FailingCatalog {
        /// 恒定返回内部错误。
        fn find_enabled(&self) -> Result<Arc<Vec<OcrLabelTpl>>, AppError> {
            Err(AppError::internal("模板库读取失败"))
        }
    }

    /// 测试物料反查：固定结果并记录调用参数。
    struct FakeMtrl {
        /// 反查返回的物料映射。
        result: Vec<OcrLabelSupMtrl>,
        /// 已记录的反查调用（供应商编码集合, 供应商物料编码）。
        calls: Mutex<Vec<(BTreeSet<String>, String)>>,
    }

    impl FakeMtrl {
        /// 构造固定结果的物料反查桩。
        ///
        /// 形参 `result`：每次反查返回的映射列表。
        fn new(result: Vec<OcrLabelSupMtrl>) -> Self {
            Self {
                result,
                calls: Mutex::new(Vec::new()),
            }
        }

        /// 返回已记录调用的副本。
        fn calls(&self) -> Vec<(BTreeSet<String>, String)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl MtrlLookup for FakeMtrl {
        /// 记录调用并返回固定结果。
        ///
        /// 形参 `sup_codes`：供应商编码集合；
        /// 形参 `sup_mtrl_code`：供应商物料编码。
        fn lookup(
            &self,
            sup_codes: &BTreeSet<String>,
            sup_mtrl_code: &str,
        ) -> Result<Vec<OcrLabelSupMtrl>, AppError> {
            self.calls
                .lock()
                .unwrap()
                .push((sup_codes.clone(), sup_mtrl_code.to_owned()));
            Ok(self.result.clone())
        }
    }

    /// 测试日志存储：内存列表，可注入落库失败。
    struct FakeLogStore {
        /// 已保存的日志（按插入顺序）。
        logs: Mutex<Vec<OcrLog>>,
        /// 是否让插入失败。
        fail_insert: AtomicBool,
        /// 下一次自增主键计数。
        next_id: AtomicI64,
    }

    impl FakeLogStore {
        /// 构造正常写入的日志桩。
        fn new() -> Self {
            Self {
                logs: Mutex::new(Vec::new()),
                fail_insert: AtomicBool::new(false),
                next_id: AtomicI64::new(0),
            }
        }

        /// 设置是否让插入失败。
        ///
        /// 形参 `fail`：`true` 表示所有插入返回错误。
        fn with_fail(mut self, fail: bool) -> Self {
            self.fail_insert = AtomicBool::new(fail);
            self
        }

        /// 返回已保存日志的副本。
        fn logs(&self) -> Vec<OcrLog> {
            self.logs.lock().unwrap().clone()
        }
    }

    impl OcrLogStore for FakeLogStore {
        /// 模拟仓储插入：回填主键与审计人，或按开关返回错误。
        ///
        /// 形参 `log`：待保存日志；
        /// 形参 `actor`：操作人。
        fn insert(&self, log: &OcrLog, actor: &str) -> Result<i64, AppError> {
            if self.fail_insert.load(Ordering::SeqCst) {
                return Err(AppError::internal("落库失败"));
            }
            let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
            let mut stored = log.clone();
            stored.id = id;
            stored.created_by = actor.to_owned();
            stored.updated_by = actor.to_owned();
            self.logs.lock().unwrap().push(stored);
            Ok(id)
        }

        /// 按识别号查找已保存日志。
        ///
        /// 形参 `ocr_no`：识别号。
        fn find_by_ocr_no(&self, ocr_no: &str) -> Result<Option<OcrLog>, AppError> {
            Ok(self
                .logs()
                .into_iter()
                .find(|log| log.ocr_no.as_deref() == Some(ocr_no)))
        }

        /// 返回最新一条已保存日志。
        fn find_latest(&self) -> Result<Option<OcrLog>, AppError> {
            Ok(self.logs().into_iter().next_back())
        }
    }

    /// 测试配置端口：固定引擎、档位与策略。
    struct FakeConfig {
        /// 配置的引擎类型。
        engine: OcrEngineType,
        /// 配置的模型档位。
        tier: ModelTier,
        /// 二维码内容净化开关。
        sanitize: bool,
        /// OneOCR 原生组件是否可用。
        one_ocr_available: bool,
    }

    impl FakeConfig {
        /// 构造默认 PaddleOCR 配置。
        fn paddle() -> Self {
            Self {
                engine: OcrEngineType::RustPaddleOcr,
                tier: ModelTier::V6Small,
                sanitize: false,
                one_ocr_available: false,
            }
        }
    }

    impl OcrConfigPort for FakeConfig {
        /// 返回固定引擎类型。
        fn engine_type(&self) -> OcrEngineType {
            self.engine
        }

        /// 返回固定档位。
        fn model_tier(&self) -> ModelTier {
            self.tier
        }

        /// 返回固定档位（不区分引擎）。
        ///
        /// 形参 `_engine`：用于校验档位支持集的引擎。
        fn model_tier_for(&self, _engine: OcrEngineType) -> ModelTier {
            self.tier
        }

        /// 返回固定净化策略。
        ///
        /// 形参 `_template_override`：模板级覆盖值。
        fn resolve_qr_sanitize(&self, _template_override: Option<bool>) -> bool {
            self.sanitize
        }

        /// 返回固定 OneOCR 可用性。
        ///
        /// 形参 `_tier`：OneOCR 模型档位。
        fn one_ocr_available(&self, _tier: ModelTier) -> bool {
            self.one_ocr_available
        }
    }

    /// 测试引擎结果：固定文本行或错误消息。
    #[derive(Clone)]
    enum RouterOutcome {
        /// 返回给定文本行。
        Blocks(Vec<OcrTextBlock>),
        /// 返回错误。
        Error(String),
    }

    impl RouterOutcome {
        /// 折算为识别结果或错误。
        fn resolve(&self) -> Result<Vec<OcrTextBlock>, AppError> {
            match self {
                Self::Blocks(blocks) => Ok(blocks.clone()),
                Self::Error(message) => Err(AppError::internal(message.clone())),
            }
        }
    }

    /// 测试引擎路由器：记录调用并按固定结果返回。
    struct FakeRouter {
        /// 生效引擎。
        engine: OcrEngineType,
        /// 生效档位。
        tier: ModelTier,
        /// 文件识别结果。
        file_outcome: RouterOutcome,
        /// 内存图像识别结果。
        image_outcome: RouterOutcome,
        /// 已记录的文件识别路径。
        file_calls: Mutex<Vec<PathBuf>>,
        /// 已记录的内存图像尺寸。
        image_calls: Mutex<Vec<(u32, u32)>>,
        /// 预热调用次数。
        warm_ups: AtomicUsize,
        /// 生效引擎裁决调用次数。
        effective_calls: AtomicUsize,
        /// 生效引擎裁决失败消息（`Some` 模拟配置引擎不可用）。
        effective_error: Option<String>,
        /// 文件识别是否 panic（验证 JoinError 路径）。
        panic_on_file: bool,
    }

    impl FakeRouter {
        /// 构造文件识别固定结果的桩。
        ///
        /// 形参 `file_outcome`：文件识别结果。
        fn new(file_outcome: RouterOutcome) -> Self {
            Self {
                engine: OcrEngineType::RustPaddleOcr,
                tier: ModelTier::V6Small,
                file_outcome,
                image_outcome: RouterOutcome::Error("测试未配置内存图像识别".to_owned()),
                file_calls: Mutex::new(Vec::new()),
                image_calls: Mutex::new(Vec::new()),
                warm_ups: AtomicUsize::new(0),
                effective_calls: AtomicUsize::new(0),
                effective_error: None,
                panic_on_file: false,
            }
        }

        /// 设置生效引擎裁决失败（模拟配置的 OCR 引擎不可用）。
        ///
        /// 形参 `message`：返回给调用方的错误消息。
        fn with_effective_error(mut self, message: &str) -> Self {
            self.effective_error = Some(message.to_owned());
            self
        }

        /// 设置内存图像识别结果。
        ///
        /// 形参 `outcome`：内存图像识别结果。
        fn with_image_outcome(mut self, outcome: RouterOutcome) -> Self {
            self.image_outcome = outcome;
            self
        }

        /// 设置生效引擎与档位。
        ///
        /// 形参 `engine`：生效引擎类型；
        /// 形参 `tier`：生效模型档位。
        fn with_selection(mut self, engine: OcrEngineType, tier: ModelTier) -> Self {
            self.engine = engine;
            self.tier = tier;
            self
        }

        /// 设置文件识别 panic（模拟引擎崩溃）。
        fn with_panic_on_file(mut self) -> Self {
            self.panic_on_file = true;
            self
        }

        /// 返回已记录的文件识别路径。
        fn file_calls(&self) -> Vec<PathBuf> {
            self.file_calls.lock().unwrap().clone()
        }

        /// 返回已记录的内存图像尺寸。
        fn image_calls(&self) -> Vec<(u32, u32)> {
            self.image_calls.lock().unwrap().clone()
        }

        /// 返回生效引擎裁决调用次数。
        fn effective_calls(&self) -> usize {
            self.effective_calls.load(Ordering::SeqCst)
        }
    }

    impl OcrEngineRouter for FakeRouter {
        /// 返回固定生效引擎与档位（或注入的不可用错误），并记录裁决次数。
        ///
        /// 形参 `_config`：配置端口（桩不使用）。
        fn effective(&self, _config: &dyn OcrConfigPort) -> Result<EngineSelection, AppError> {
            self.effective_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(message) = &self.effective_error {
                return Err(AppError::internal(message.clone()));
            }
            Ok(EngineSelection {
                engine: self.engine,
                tier: self.tier,
            })
        }

        /// 记录路径并按固定结果返回（或 panic）。
        ///
        /// 形参 `_selection`：生效引擎与档位；
        /// 形参 `path`：待识别图片路径。
        fn recognize_file(
            &self,
            _selection: EngineSelection,
            path: &Path,
        ) -> Result<Vec<OcrTextBlock>, AppError> {
            self.file_calls.lock().unwrap().push(path.to_path_buf());
            if self.panic_on_file {
                panic!("测试引擎崩溃");
            }
            self.file_outcome.resolve()
        }

        /// 记录图像尺寸并按固定结果返回。
        ///
        /// 形参 `_selection`：生效引擎与档位；
        /// 形参 `image`：已解码图像。
        fn recognize_image(
            &self,
            _selection: EngineSelection,
            image: &image::DynamicImage,
        ) -> Result<Vec<OcrTextBlock>, AppError> {
            self.image_calls
                .lock()
                .unwrap()
                .push((image.width(), image.height()));
            self.image_outcome.resolve()
        }

        /// 记录预热调用。
        ///
        /// 形参 `_selection`：生效引擎与档位。
        fn warm_up(&self, _selection: EngineSelection) -> Result<(), AppError> {
            self.warm_ups.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    /// 测试条码扫描器：按队列返回结果，可注入延迟、错误与执行顺序记录。
    struct FakeBarcode {
        /// 待返回的条码批次队列；耗尽后返回空列表。
        results: Mutex<VecDeque<Vec<Barcode>>>,
        /// 是否返回错误。
        error: bool,
        /// 每次扫描的模拟耗时。
        delay: Duration,
        /// 与事件端口共享的执行顺序记录。
        order: Option<Arc<Mutex<Vec<&'static str>>>>,
        /// 扫描调用次数。
        calls: AtomicUsize,
        /// 已记录的内存图像尺寸。
        image_calls: Mutex<Vec<(u32, u32)>>,
    }

    impl FakeBarcode {
        /// 构造按批次返回结果的桩。
        ///
        /// 形参 `results`：按调用顺序返回的条码批次。
        fn new(results: Vec<Vec<Barcode>>) -> Self {
            Self {
                results: Mutex::new(results.into()),
                error: false,
                delay: Duration::ZERO,
                order: None,
                calls: AtomicUsize::new(0),
                image_calls: Mutex::new(Vec::new()),
            }
        }

        /// 设置扫描模拟耗时。
        ///
        /// 形参 `delay`：每次扫描耗时。
        fn with_delay(mut self, delay: Duration) -> Self {
            self.delay = delay;
            self
        }

        /// 设置返回错误。
        fn with_error(mut self) -> Self {
            self.error = true;
            self
        }

        /// 设置执行顺序记录。
        ///
        /// 形参 `order`：与事件端口共享的顺序向量。
        fn with_order(mut self, order: Arc<Mutex<Vec<&'static str>>>) -> Self {
            self.order = Some(order);
            self
        }

        /// 返回已记录的内存图像尺寸。
        fn image_calls(&self) -> Vec<(u32, u32)> {
            self.image_calls.lock().unwrap().clone()
        }

        /// 执行一次扫描：计数、延迟、记录顺序、返回错误或下一批结果。
        fn finish(&self) -> Result<Vec<Barcode>, AppError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if !self.delay.is_zero() {
                std::thread::sleep(self.delay);
            }
            if let Some(order) = &self.order {
                order.lock().unwrap().push("barcode");
            }
            if self.error {
                return Err(AppError::internal("条码扫描失败"));
            }
            let next = self.results.lock().unwrap().pop_front();
            Ok(next.unwrap_or_default())
        }
    }

    impl BarcodeScannerBackend for FakeBarcode {
        /// 文件扫描入口。
        ///
        /// 形参 `_path`：待扫描图片路径。
        fn scan_matrix(&self, _path: &Path) -> Result<Vec<Barcode>, AppError> {
            self.finish()
        }

        /// 内存图像扫描入口。
        ///
        /// 形参 `image`：已解码图像；
        /// 形参 `_path`：图片路径。
        fn scan_matrix_image(
            &self,
            image: &image::DynamicImage,
            _path: Option<&Path>,
        ) -> Result<Vec<Barcode>, AppError> {
            self.image_calls
                .lock()
                .unwrap()
                .push((image.width(), image.height()));
            self.finish()
        }

        /// 通用扫描入口（测试复用矩阵入口行为）。
        ///
        /// 形参 `_path`：待扫描图片路径。
        fn scan_all(&self, _path: &Path) -> Result<Vec<Barcode>, AppError> {
            self.finish()
        }
    }

    /// 测试事件端口：记录事件，可共享执行顺序记录。
    struct RecordingSink {
        /// 已发布事件。
        events: Mutex<Vec<OcrDoneEvent>>,
        /// 与条码桩共享的执行顺序记录。
        order: Option<Arc<Mutex<Vec<&'static str>>>>,
    }

    impl RecordingSink {
        /// 构造只记录事件的端口。
        fn new() -> Self {
            Self {
                events: Mutex::new(Vec::new()),
                order: None,
            }
        }

        /// 设置执行顺序记录。
        ///
        /// 形参 `order`：与条码桩共享的顺序向量。
        fn with_order(mut self, order: Arc<Mutex<Vec<&'static str>>>) -> Self {
            self.order = Some(order);
            self
        }

        /// 返回已发布事件的副本。
        fn events(&self) -> Vec<OcrDoneEvent> {
            self.events.lock().unwrap().clone()
        }
    }

    impl OcrEventSink for RecordingSink {
        /// 记录顺序与事件。
        ///
        /// 形参 `event`：识别完成事件。
        fn publish(&self, event: OcrDoneEvent) {
            if let Some(order) = &self.order {
                order.lock().unwrap().push("event");
            }
            self.events.lock().unwrap().push(event);
        }
    }

    /// 测试装配：管线与可检查的桩句柄。
    struct Harness {
        /// 被测管线。
        pipeline: Arc<OcrPipeline>,
        /// 物料反查桩。
        mtrl: Arc<FakeMtrl>,
        /// 日志存储桩。
        logs: Arc<FakeLogStore>,
        /// 事件端口桩。
        sink: Arc<RecordingSink>,
    }

    /// 以默认 PaddleOCR 配置、正常日志与事件装配管线。
    ///
    /// 形参 `templates`：启用模板池；
    /// 形参 `router`：引擎路由桩；
    /// 形参 `barcode`：条码扫描桩。
    fn harness(
        templates: Vec<OcrLabelTpl>,
        router: Arc<FakeRouter>,
        barcode: Arc<FakeBarcode>,
    ) -> Harness {
        harness_with(
            FakeConfig::paddle(),
            templates,
            router,
            barcode,
            Arc::new(FakeLogStore::new()),
            Arc::new(RecordingSink::new()),
            Duration::from_secs(5),
        )
    }

    /// 以显式依赖装配管线，审计人固定为 `tester`。
    ///
    /// 形参 `config`：配置端口桩；
    /// 形参 `templates`：启用模板池；
    /// 形参 `router`：引擎路由桩；
    /// 形参 `barcode`：条码扫描桩；
    /// 形参 `logs`：日志存储桩；
    /// 形参 `sink`：事件端口桩；
    /// 形参 `timeout`：条码 join 上限。
    fn harness_with(
        config: FakeConfig,
        templates: Vec<OcrLabelTpl>,
        router: Arc<FakeRouter>,
        barcode: Arc<FakeBarcode>,
        logs: Arc<FakeLogStore>,
        sink: Arc<RecordingSink>,
        timeout: Duration,
    ) -> Harness {
        harness_with_providers(
            config,
            templates,
            router,
            barcode,
            logs,
            sink,
            timeout,
            Arc::new(|| "tester".to_owned()),
            fixed_tz(),
        )
    }

    /// 以显式依赖与动态提供者（审计人、时区）装配管线。
    ///
    /// 形参 `config`：配置端口桩；
    /// 形参 `templates`：启用模板池；
    /// 形参 `router`：引擎路由桩；
    /// 形参 `barcode`：条码扫描桩；
    /// 形参 `logs`：日志存储桩；
    /// 形参 `sink`：事件端口桩；
    /// 形参 `timeout`：条码 join 上限；
    /// 形参 `actor`：识别日志审计人提供者，落库时调用；
    /// 形参 `tz`：时区偏移提供者，每次模板匹配调用。
    #[allow(clippy::too_many_arguments)]
    fn harness_with_providers(
        config: FakeConfig,
        templates: Vec<OcrLabelTpl>,
        router: Arc<FakeRouter>,
        barcode: Arc<FakeBarcode>,
        logs: Arc<FakeLogStore>,
        sink: Arc<RecordingSink>,
        timeout: Duration,
        actor: Arc<dyn Fn() -> String + Send + Sync>,
        tz: Arc<dyn Fn() -> JavaTz + Send + Sync>,
    ) -> Harness {
        let catalog = Arc::new(FakeCatalog { templates });
        let mtrl = Arc::new(FakeMtrl::new(vec![sample_mtrl()]));
        let pipeline = OcrPipeline::new(OcrDependencies {
            templates: catalog,
            mtrl: mtrl.clone(),
            logs: logs.clone(),
            config: Arc::new(config),
            engine: router.clone(),
            barcode: barcode.clone(),
            events: sink.clone(),
            clock: fixed_clock(),
            tz,
            actor,
            barcode_join_timeout: timeout,
        });
        Harness {
            pipeline,
            mtrl,
            logs,
            sink,
        }
    }

    /// 构造固定时刻的识别号时间源。
    fn fixed_clock() -> Arc<dyn Fn() -> NaiveDateTime + Send + Sync> {
        Arc::new(|| {
            NaiveDateTime::parse_from_str("2026-12-21 10:30:00", "%Y-%m-%d %H:%M:%S").unwrap()
        })
    }

    /// 构造固定东八区的时区偏移提供者。
    fn fixed_tz() -> Arc<dyn Fn() -> JavaTz + Send + Sync> {
        Arc::new(|| JavaTz {
            offset_seconds: 8 * 3600,
        })
    }

    /// 创建本测试独占的临时目录（`%TEMP%/ol-ocr-pipeline-<pid>-<seq>`）。
    ///
    /// 形参 `label`：用途标识，拼入目录名便于识别残留。
    fn temp_dir(label: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ol-ocr-pipeline-{label}-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 删除临时目录；Windows 上文件句柄可能延迟释放，因此短间隔重试。
    ///
    /// 形参 `dir`：待删除目录。
    fn cleanup(dir: &Path) {
        for _ in 0..50 {
            if fs::remove_dir_all(dir).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        fs::remove_dir_all(dir).unwrap();
    }

    /// 构造供应商实体。
    ///
    /// 形参 `code`：供应商编码；
    /// 形参 `name`：供应商名称；
    /// 形参 `enabled`：是否启用。
    fn sup(code: &str, name: &str, enabled: bool) -> OcrLabelSup {
        OcrLabelSup {
            id: 0,
            code: code.to_owned(),
            name: name.to_owned(),
            enabled,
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
    /// 形参 `identifier`：供应商标识字段；
    /// 形参 `feature_rule`：供应商特征规则。
    fn tpl_sup(
        id: i64,
        sup: OcrLabelSup,
        priority: Option<i32>,
        identifier: Option<&str>,
        feature_rule: Option<&str>,
    ) -> OcrLabelTplSup {
        OcrLabelTplSup {
            id,
            template_id: 1,
            sup_id: id,
            priority,
            identifier: identifier.map(str::to_owned),
            feature_rule: feature_rule.map(str::to_owned),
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

    /// 构造模板骨架。
    ///
    /// 形参 `code`：模板编码。
    fn base_template(code: &str) -> OcrLabelTpl {
        OcrLabelTpl {
            id: 1,
            code: code.to_owned(),
            name: "模板一".to_owned(),
            image_path: None,
            priority: 10,
            enabled: true,
            ocr_match_rule: None,
            qrcode_match_rule: None,
            qrcode_content_sanitize: None,
            remark: None,
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
            rules: Vec::new(),
            sups: Vec::new(),
        }
    }

    /// 构造双轨样例模板：文字轨批号、码轨物料编码与双轨批次号，关联三个供应商。
    fn sample_template() -> OcrLabelTpl {
        let mut template = base_template("TPL-1");
        template.ocr_match_rule = Some("批号[:：]\\s*(\\w+)".to_owned());
        template.qrcode_match_rule = Some("MTRL-(\\w+)".to_owned());
        template.rules = vec![
            rule("batch_no", Some("$1"), None),
            rule("sup_mtrl_code", None, Some("$1")),
            rule("lot_no", Some("$1"), Some("LOT-(\\w+)=>$1")),
        ];
        template.sups = vec![
            tpl_sup(1, sup("S1", "甲", true), Some(5), Some("ACME"), None),
            tpl_sup(2, sup("S2", "乙", true), Some(1), None, None),
            tpl_sup(3, sup("S3", "丙", false), Some(0), None, None),
        ];
        template
    }

    /// 构造仅码轨模板。
    ///
    /// 形参 `match_rule`：二维码主匹配规则；
    /// 形参 `qrcode_expression`：二维码提取表达式。
    fn qrcode_only_template(match_rule: &str, qrcode_expression: Option<&str>) -> OcrLabelTpl {
        let mut template = base_template("TPL-QR");
        template.qrcode_match_rule = Some(match_rule.to_owned());
        if let Some(expression) = qrcode_expression {
            template.rules = vec![rule("batch_no", None, Some(expression))];
        }
        template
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

    #[test]
    fn should_run_pipeline_and_publish_success_event_with_matched_data() {
        let router = Arc::new(FakeRouter::new(RouterOutcome::Blocks(vec![
            line("批号: B77", 0, 0, 120, 20),
            line("ACME", 0, 24, 120, 20),
        ])));
        let barcode = Arc::new(FakeBarcode::new(vec![vec![qr("MTRL-123|LOT-9")]]));
        let harness = harness(vec![sample_template()], router, barcode);

        let result = harness
            .pipeline
            .recognize_blocking(Some("C:/fake/label.png".to_owned()));

        assert_eq!(result.ocr_no.len(), 23);
        assert!(result.ocr_no.starts_with("OCR-20261221103000-"));
        assert!(result.is_matched());
        assert_eq!(
            result
                .template
                .as_ref()
                .map(|template| template.code.as_str()),
            Some("TPL-1")
        );
        assert_eq!(result.score, 4.0);
        assert_eq!(result.ocr_text.as_deref(), Some("批号: B77\nACME"));
        assert_eq!(
            result
                .candidate_sups
                .iter()
                .map(|sup| sup.code.as_str())
                .collect::<Vec<_>>(),
            vec!["S1", "S2"]
        );
        assert_eq!(
            result.selected_sup.as_ref().map(|sup| sup.code.as_str()),
            Some("S1")
        );
        assert_eq!(result.field_extractions.len(), 3);
        assert_eq!(result.field_extractions[0].target_field, "batch_no");
        assert_eq!(
            result.field_extractions[0].ocr_value.as_deref(),
            Some("B77")
        );
        assert_eq!(result.field_extractions[0].qrcode_value, "");
        assert_eq!(result.field_extractions[1].target_field, "sup_mtrl_code");
        assert_eq!(result.field_extractions[1].qrcode_value, "123");
        assert_eq!(
            result.field_extractions[2].ocr_value.as_deref(),
            Some("B77")
        );
        assert_eq!(result.field_extractions[2].qrcode_value, "9");
        assert_eq!(
            result.mtrl_matches,
            vec![ol_core::model::ocr::MtrlMatch {
                sup_code: "S1".to_owned(),
                sup_mtrl_code: "123".to_owned(),
                mtrl_code: "MAT-1".to_owned(),
            }]
        );
        assert_eq!(result.selected_qrcode.as_deref(), Some("MTRL-123|LOT-9"));
        let qrcodes = deserialize_qrcodes(result.qrcode_result.as_deref());
        assert_eq!(qrcodes.len(), 1);
        assert_eq!(qrcodes[0].r#type, "QR_CODE");
        assert_eq!(qrcodes[0].content, "MTRL-123|LOT-9");

        // 物料反查参数：启用供应商 S1/S2（S3 被过滤），候选为码轨值。
        let mtrl_calls = harness.mtrl.calls();
        assert_eq!(mtrl_calls.len(), 1);
        assert_eq!(
            mtrl_calls[0].0,
            BTreeSet::from(["S1".to_owned(), "S2".to_owned()])
        );
        assert_eq!(mtrl_calls[0].1, "123");

        // 日志：成功状态、审计人、matchedData 结构。
        let logs = harness.logs.logs();
        assert_eq!(logs.len(), 1);
        let log = &logs[0];
        assert_eq!(log.status, LogStatus::Success);
        assert_eq!(log.ocr_no.as_deref(), Some(result.ocr_no.as_str()));
        assert_eq!(log.ocr_result.as_deref(), Some("批号: B77\nACME"));
        assert_eq!(log.qrcode_result, result.qrcode_result);
        assert_eq!(log.created_by, "tester");
        let matched: serde_json::Value =
            serde_json::from_str(log.matched_data.as_deref().unwrap()).unwrap();
        assert_eq!(matched["sup"]["code"], "S1");
        assert_eq!(matched["sup"]["name"], "甲");
        assert_eq!(matched["fields"].as_array().unwrap().len(), 3);
        assert_eq!(matched["mtrlMatches"][0]["mtrlCode"], "MAT-1");
        assert_eq!(matched["selectedQrcode"], "MTRL-123|LOT-9");

        // 事件恰好一次，携带已落库日志与完整结果。
        let events = harness.sink.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].result, result);
        let event_log = events[0].log.as_ref().unwrap();
        assert_eq!(event_log.id, log.id);
        assert_eq!(event_log.status, LogStatus::Success);

        // 历史恢复：模板/得分/候选不恢复，其余字段从 matchedData 还原。
        let latest = harness.pipeline.get_latest_result().unwrap().unwrap();
        assert_eq!(latest.ocr_no, result.ocr_no);
        assert_eq!(latest.image_path.as_deref(), Some("C:/fake/label.png"));
        assert_eq!(latest.ocr_text.as_deref(), Some("批号: B77\nACME"));
        assert!(latest.template.is_none());
        assert_eq!(latest.score, 0.0);
        assert!(latest.candidate_sups.is_empty());
        assert_eq!(
            latest.selected_sup.as_ref().map(|sup| sup.code.as_str()),
            Some("S1")
        );
        assert!(latest.selected_sup.as_ref().unwrap().enabled);
        assert_eq!(latest.field_extractions, result.field_extractions);
        assert_eq!(latest.mtrl_matches, result.mtrl_matches);
        assert_eq!(latest.selected_qrcode, result.selected_qrcode);
        assert!(latest.error_message.is_none());
    }

    #[test]
    fn should_publish_failure_after_joining_barcode_when_engine_fails() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let router = Arc::new(FakeRouter::new(RouterOutcome::Error("引擎故障".to_owned())));
        let barcode = Arc::new(
            FakeBarcode::new(vec![vec![qr("MTRL-1")]])
                .with_delay(Duration::from_millis(100))
                .with_order(order.clone()),
        );
        let sink = Arc::new(RecordingSink::new().with_order(order.clone()));
        let harness = harness_with(
            FakeConfig::paddle(),
            vec![sample_template()],
            router,
            barcode,
            Arc::new(FakeLogStore::new()),
            sink,
            Duration::from_secs(5),
        );

        let started = Instant::now();
        let result = harness
            .pipeline
            .recognize_blocking(Some("C:/fake/label.png".to_owned()));

        // 失败路径必须先等待条码任务结束再发布事件。
        assert!(started.elapsed() >= Duration::from_millis(80));
        assert_eq!(*order.lock().unwrap(), vec!["barcode", "event"]);
        assert!(result.is_failed());
        assert_eq!(result.error_message.as_deref(), Some("引擎故障"));
        assert_eq!(result.ocr_text.as_deref(), Some(""));
        let logs = harness.logs.logs();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].status, LogStatus::Failed);
        assert_eq!(
            logs[0].matched_data.as_deref(),
            Some(r#"{"sup":null,"fields":[],"mtrlMatches":[],"selectedQrcode":null}"#)
        );
        let events = harness.sink.events();
        assert_eq!(events.len(), 1);
        assert!(events[0].log.is_some());
        assert_eq!(events[0].result.error_message.as_deref(), Some("引擎故障"));
    }

    #[test]
    fn should_publish_failure_then_return_internal_when_template_matching_fails() {
        let sink = Arc::new(RecordingSink::new());
        let logs = Arc::new(FakeLogStore::new());
        let pipeline = OcrPipeline::new(OcrDependencies {
            templates: Arc::new(FailingCatalog),
            mtrl: Arc::new(FakeMtrl::new(Vec::new())),
            logs: logs.clone(),
            config: Arc::new(FakeConfig::paddle()),
            engine: Arc::new(FakeRouter::new(RouterOutcome::Blocks(Vec::new()))),
            barcode: Arc::new(FakeBarcode::new(Vec::new())),
            events: sink.clone(),
            clock: fixed_clock(),
            tz: fixed_tz(),
            actor: Arc::new(|| "tester".to_owned()),
            barcode_join_timeout: Duration::from_secs(5),
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let run = runtime.block_on(pipeline.recognize_run(Some("C:/fake/label.png".to_owned())));

        // 模板库异常：先发布失败事件，再把异常交由传输层判定（不再吞成普通失败）。
        match run {
            RecognizeRun::Internal { result, error } => {
                assert!(result.is_failed());
                assert_eq!(result.error_message.as_deref(), Some("模板库读取失败"));
                assert_eq!(result.image_path.as_deref(), Some("C:/fake/label.png"));
                assert_eq!(error, AppError::internal("模板库读取失败"));
            }
            RecognizeRun::Completed(_) => panic!("模板库异常应返回 Internal 而非 Completed"),
        }
        let events = sink.events();
        assert_eq!(events.len(), 1);
        assert!(events[0].result.is_failed());
        let stored = logs.logs();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].status, LogStatus::Failed);

        // UI/监控入口沿用包装方法：同样得到失败结果，不感知内部异常类型。
        let result = runtime.block_on(pipeline.recognize(None));
        assert!(result.is_failed());
        assert_eq!(result.error_message.as_deref(), Some("模板库读取失败"));
        assert_eq!(sink.events().len(), 2);
    }

    #[test]
    fn should_publish_event_without_log_when_persist_fails() {
        let router = Arc::new(FakeRouter::new(RouterOutcome::Blocks(vec![line(
            "批号: B77",
            0,
            0,
            120,
            20,
        )])));
        let logs = Arc::new(FakeLogStore::new().with_fail(true));
        let harness = harness_with(
            FakeConfig::paddle(),
            vec![sample_template()],
            router,
            Arc::new(FakeBarcode::new(Vec::new())),
            logs.clone(),
            Arc::new(RecordingSink::new()),
            Duration::from_secs(5),
        );

        let result = harness.pipeline.recognize_blocking(None);

        assert!(result.is_failed());
        assert_eq!(result.error_message.as_deref(), Some(PERSIST_FAILED_ERROR));
        assert!(logs.logs().is_empty());
        let events = harness.sink.events();
        assert_eq!(events.len(), 1);
        assert!(events[0].log.is_none());
        assert_eq!(
            events[0].result.error_message.as_deref(),
            Some(PERSIST_FAILED_ERROR)
        );
    }

    #[test]
    fn should_inject_pending_scanned_qrcode_when_no_matrix_detected() {
        let harness = harness(
            vec![qrcode_only_template("PEND-(\\w+)", Some("$1"))],
            Arc::new(FakeRouter::new(RouterOutcome::Blocks(Vec::new()))),
            Arc::new(FakeBarcode::new(vec![Vec::new()])),
        );
        harness
            .pipeline
            .register_pending_scanned_qrcode(Some("PEND-7"));

        let first = harness.pipeline.recognize_blocking(None);
        assert!(first.is_matched());
        assert_eq!(first.selected_qrcode.as_deref(), Some("PEND-7"));
        assert_eq!(first.field_extractions[0].qrcode_value, "7");
        assert_eq!(harness.logs.logs().len(), 1);
        assert_eq!(harness.logs.logs()[0].status, LogStatus::Success);

        // 一次性语义：第二次识别不再使用待用码，未命中仍落 FAILED 日志。
        let second = harness.pipeline.recognize_blocking(None);
        assert!(!second.is_matched());
        assert!(second.selected_qrcode.is_none());
        let logs = harness.logs.logs();
        assert_eq!(logs.len(), 2);
        assert_eq!(logs[1].status, LogStatus::Failed);
    }

    #[test]
    fn should_prefer_detected_matrix_and_discard_pending() {
        let harness = harness(
            vec![qrcode_only_template("(PEND|DET)-(\\w+)", Some("$2"))],
            Arc::new(FakeRouter::new(RouterOutcome::Blocks(Vec::new()))),
            Arc::new(FakeBarcode::new(vec![vec![qr("DET-2")], Vec::new()])),
        );
        harness
            .pipeline
            .register_pending_scanned_qrcode(Some("PEND-7"));

        let first = harness
            .pipeline
            .recognize_blocking(Some("C:/fake/label.png".to_owned()));
        assert!(first.is_matched());
        assert_eq!(first.selected_qrcode.as_deref(), Some("DET-2"));
        assert_eq!(first.field_extractions[0].qrcode_value, "2");

        // 图片已检出矩阵码时待用内容被丢弃：第二次无码即未命中。
        let second = harness
            .pipeline
            .recognize_blocking(Some("C:/fake/label.png".to_owned()));
        assert!(!second.is_matched());
        assert!(second.selected_qrcode.is_none());
    }

    #[test]
    fn should_ignore_blank_pending_scanned_qrcode() {
        let harness = harness(
            vec![qrcode_only_template("PEND-(\\w+)", Some("$1"))],
            Arc::new(FakeRouter::new(RouterOutcome::Blocks(Vec::new()))),
            Arc::new(FakeBarcode::new(vec![Vec::new(), Vec::new()])),
        );
        harness.pipeline.register_pending_scanned_qrcode(None);
        harness
            .pipeline
            .register_pending_scanned_qrcode(Some(" \t\n"));

        let result = harness.pipeline.recognize_blocking(None);
        assert!(!result.is_matched());
        assert!(result.selected_qrcode.is_none());
    }

    #[test]
    fn should_time_out_barcode_join_and_continue_recognition() {
        let router = Arc::new(FakeRouter::new(RouterOutcome::Blocks(vec![line(
            "批号: B77",
            0,
            0,
            120,
            20,
        )])));
        let barcode = Arc::new(FakeBarcode::new(Vec::new()).with_delay(Duration::from_millis(300)));
        let harness = harness_with(
            FakeConfig::paddle(),
            vec![sample_template()],
            router,
            barcode.clone(),
            Arc::new(FakeLogStore::new()),
            Arc::new(RecordingSink::new()),
            Duration::from_millis(30),
        );

        let started = Instant::now();
        let result = harness
            .pipeline
            .recognize_blocking(Some("C:/fake/label.png".to_owned()));
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_millis(250),
            "条码超时未生效: {elapsed:?}"
        );
        assert!(result.is_matched());
        assert!(result.qrcode_result.is_none());
        assert_eq!(harness.sink.events().len(), 1);
        // 超时后条码线程仍在后台执行：等待其真正调用扫描器并自然结束。
        let deadline = Instant::now() + Duration::from_secs(2);
        while barcode.calls.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(barcode.calls.load(Ordering::SeqCst) >= 1);
        std::thread::sleep(Duration::from_millis(350));
    }

    #[test]
    fn should_treat_barcode_error_as_empty_list() {
        let router = Arc::new(FakeRouter::new(RouterOutcome::Blocks(vec![line(
            "批号: B77",
            0,
            0,
            120,
            20,
        )])));
        let barcode = Arc::new(FakeBarcode::new(Vec::new()).with_error());
        let harness = harness(vec![sample_template()], router, barcode);

        let result = harness
            .pipeline
            .recognize_blocking(Some("C:/fake/label.png".to_owned()));

        assert!(result.is_matched());
        assert!(result.qrcode_result.is_none());
        assert_eq!(result.error_message, None);
        assert_eq!(harness.sink.events().len(), 1);
    }

    #[test]
    fn should_persist_qrcode_entry_only_when_field_values_exist() {
        let router = Arc::new(FakeRouter::new(RouterOutcome::Blocks(Vec::new())));
        let barcode = Arc::new(FakeBarcode::new(Vec::new()));

        let with_rules = harness(
            vec![qrcode_only_template("PEND-(\\w+)", Some("$1"))],
            router.clone(),
            barcode.clone(),
        );
        let matched =
            with_rules
                .pipeline
                .recognize_qrcode_blocking("PEND-7".to_owned(), None, None);
        assert!(matched.has_matched_field_values());
        assert_eq!(with_rules.logs.logs().len(), 1);
        assert_eq!(with_rules.logs.logs()[0].status, LogStatus::Success);
        assert_eq!(with_rules.sink.events().len(), 1);

        let without_rules = harness(
            vec![qrcode_only_template("PEND-(\\w+)", None)],
            Arc::clone(&router),
            barcode,
        );
        let unmatched = without_rules.pipeline.recognize_qrcode_blocking(
            "PEND-7".to_owned(),
            None,
            Some("C:/fake/label.png".to_owned()),
        );
        assert!(unmatched.is_matched());
        assert!(!unmatched.has_matched_field_values());
        assert!(without_rules.logs.logs().is_empty());
        assert!(without_rules.sink.events().is_empty());
        // 手工扫码不做块精识别：不应触发引擎生效裁决（OneOCR 可用性探测）。
        assert_eq!(router.effective_calls(), 0, "手工扫码不应裁决生效引擎");
    }

    #[test]
    fn should_publish_interrupted_failure_when_semaphore_closed() {
        let harness = harness(
            vec![sample_template()],
            Arc::new(FakeRouter::new(RouterOutcome::Blocks(Vec::new()))),
            Arc::new(FakeBarcode::new(Vec::new())),
        );
        harness.pipeline.semaphore.close();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let result = runtime.block_on(harness.pipeline.recognize(None));

        assert!(result.is_failed());
        assert_eq!(result.error_message.as_deref(), Some(INTERRUPTED_ERROR));
        assert_eq!(harness.logs.logs().len(), 1);
        assert_eq!(harness.logs.logs()[0].status, LogStatus::Failed);
        assert_eq!(harness.sink.events().len(), 1);
    }

    #[test]
    fn should_publish_failure_when_blocking_task_panics() {
        let router =
            Arc::new(FakeRouter::new(RouterOutcome::Blocks(Vec::new())).with_panic_on_file());
        let harness = harness(
            vec![sample_template()],
            router,
            Arc::new(FakeBarcode::new(Vec::new())),
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let result = runtime.block_on(harness.pipeline.recognize(None));

        assert!(result.is_failed());
        assert_eq!(result.error_message.as_deref(), Some(TASK_FAILED_ERROR));
        assert_eq!(harness.logs.logs().len(), 1);
        assert_eq!(harness.logs.logs()[0].status, LogStatus::Failed);
        assert_eq!(harness.sink.events().len(), 1);
    }

    #[test]
    fn should_warm_up_only_once_without_barcode_scan() {
        let router = Arc::new(FakeRouter::new(RouterOutcome::Blocks(Vec::new())));
        let barcode = Arc::new(FakeBarcode::new(Vec::new()));
        let harness = harness(vec![sample_template()], router.clone(), barcode.clone());

        harness.pipeline.warm_up_async();
        harness.pipeline.warm_up_async();

        let deadline = Instant::now() + Duration::from_secs(3);
        while (router.warm_ups.load(Ordering::SeqCst) == 0 || router.image_calls().is_empty())
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        // 再留出观察窗口，确认没有第二次预热。
        std::thread::sleep(Duration::from_millis(50));

        assert_eq!(router.warm_ups.load(Ordering::SeqCst), 1);
        assert_eq!(router.image_calls(), vec![(64, 64)]);
        // 条码扫描无全局冷启动状态，预热不再触发条码扫描，避免与首张识别抢 CPU。
        assert_eq!(barcode.calls.load(Ordering::SeqCst), 0);
        assert!(barcode.image_calls().is_empty());
    }

    #[test]
    fn should_reject_unavailable_one_ocr_in_router_effective_without_fallback() {
        let router = DefaultEngineRouter::new(
            Arc::new(PaddlePool::new(PathBuf::from("C:/tmp/ol-paddle-test"))),
            Arc::new(OneOcrPool::new(PathBuf::from("C:/tmp/ol-oneocr-test"))),
        );
        let unavailable = FakeConfig {
            engine: OcrEngineType::OneOcr,
            tier: ModelTier::Photos,
            sanitize: false,
            one_ocr_available: false,
        };
        let error = router
            .effective(&unavailable)
            .expect_err("OneOCR 不可用应阻断，不回退 PaddleOCR");
        assert_eq!(
            error.to_string(),
            "OCR 引擎 OneOCR（Photos）不可用，请在系统配置中切换引擎"
        );
        let available = FakeConfig {
            engine: OcrEngineType::OneOcr,
            tier: ModelTier::Photos,
            sanitize: false,
            one_ocr_available: true,
        };
        assert_eq!(
            router.effective(&available).expect("OneOCR 可用"),
            EngineSelection {
                engine: OcrEngineType::OneOcr,
                tier: ModelTier::Photos,
            }
        );
        // PaddleOCR 随应用分发，配置 Paddle 时直接保留其档位。
        assert_eq!(
            router
                .effective(&FakeConfig::paddle())
                .expect("Paddle 可用"),
            EngineSelection {
                engine: OcrEngineType::RustPaddleOcr,
                tier: ModelTier::V6Small,
            }
        );
    }

    #[test]
    fn should_publish_failure_without_barcode_or_decode_when_configured_engine_unavailable() {
        let dir = temp_dir("engine-unavailable");
        let path = dir.join("label.png");
        DynamicImage::ImageRgba8(RgbaImage::from_pixel(40, 30, Rgba([255, 255, 255, 255])))
            .save(&path)
            .unwrap();
        let order = Arc::new(Mutex::new(Vec::new()));
        let barcode = Arc::new(
            FakeBarcode::new(vec![vec![qr("MTRL-1")]])
                .with_order(order.clone())
                .with_delay(Duration::from_millis(100)),
        );
        let sink = Arc::new(RecordingSink::new().with_order(order.clone()));
        let router = Arc::new(
            FakeRouter::new(RouterOutcome::Blocks(vec![line(
                "不应被识别",
                0,
                0,
                80,
                20,
            )]))
            .with_effective_error("OCR 引擎 OneOCR（SnippingTool）不可用，请在系统配置中切换引擎"),
        );
        let harness = harness_with(
            FakeConfig::paddle(),
            vec![sample_template()],
            router.clone(),
            barcode.clone(),
            Arc::new(FakeLogStore::new()),
            sink,
            Duration::from_secs(5),
        );

        let started = Instant::now();
        let result = harness
            .pipeline
            .recognize_blocking(Some(path.to_string_lossy().into_owned()));

        // 配置引擎不可用：直接失败阻断，不进入解码/条码/OCR/匹配/成功落库流程。
        assert!(started.elapsed() < Duration::from_millis(80));
        assert_eq!(
            *order.lock().unwrap(),
            vec!["event"],
            "不可用时应直接发布失败事件，不启动条码扫描"
        );
        assert_eq!(barcode.calls.load(Ordering::SeqCst), 0);
        assert!(barcode.image_calls().is_empty());
        assert!(router.file_calls().is_empty());
        assert!(router.image_calls().is_empty());
        assert!(result.is_failed());
        assert_eq!(
            result.error_message.as_deref(),
            Some("OCR 引擎 OneOCR（SnippingTool）不可用，请在系统配置中切换引擎")
        );
        assert_eq!(result.ocr_text.as_deref(), Some(""));
        let logs = harness.logs.logs();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].status, LogStatus::Failed);
        assert_eq!(logs[0].ocr_result.as_deref(), Some(""));
        assert_eq!(
            logs[0].matched_data.as_deref(),
            Some(r#"{"sup":null,"fields":[],"mtrlMatches":[],"selectedQrcode":null}"#)
        );
        let events = harness.sink.events();
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].result.error_message.as_deref(),
            Some("OCR 引擎 OneOCR（SnippingTool）不可用，请在系统配置中切换引擎")
        );
        cleanup(&dir);
    }

    #[test]
    fn should_publish_failure_from_external_entry() {
        let harness = harness(
            Vec::new(),
            Arc::new(FakeRouter::new(RouterOutcome::Blocks(Vec::new()))),
            Arc::new(FakeBarcode::new(Vec::new())),
        );

        let result = harness.pipeline.publish_failure_external(
            Some("C:/fake/external.png"),
            "",
            "监控兜底失败",
        );

        assert!(result.is_failed());
        assert_eq!(result.image_path.as_deref(), Some("C:/fake/external.png"));
        assert_eq!(result.error_message.as_deref(), Some("监控兜底失败"));
        // 与管线内失败路径一致：落 FAILED 日志并发布事件。
        let logs = harness.logs.logs();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].status, LogStatus::Failed);
        let events = harness.sink.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].result, result);
    }

    #[test]
    fn should_record_file_path_in_router_recognize() {
        let router = Arc::new(FakeRouter::new(RouterOutcome::Blocks(Vec::new())));
        let harness = harness(
            Vec::new(),
            router.clone(),
            Arc::new(FakeBarcode::new(Vec::new())),
        );
        let _ = harness
            .pipeline
            .recognize_blocking(Some("C:/fake/path-check.png".to_owned()));
        assert_eq!(
            router.file_calls(),
            vec![PathBuf::from("C:/fake/path-check.png")]
        );
        // 普通图片识别需先裁决生效引擎。
        assert!(router.effective_calls() >= 1);
    }

    #[test]
    fn should_use_shared_image_for_one_ocr_recognition() {
        let dir = temp_dir("oneocr");
        let path = dir.join("white.png");
        DynamicImage::ImageRgba8(RgbaImage::from_pixel(100, 100, Rgba([255, 255, 255, 255])))
            .save(&path)
            .unwrap();
        let router = Arc::new(
            FakeRouter::new(RouterOutcome::Error("文件入口不应被调用".to_owned()))
                .with_selection(OcrEngineType::OneOcr, ModelTier::SnippingTool)
                .with_image_outcome(RouterOutcome::Blocks(vec![line(
                    "批号: B77",
                    0,
                    0,
                    120,
                    20,
                )])),
        );
        let config = FakeConfig {
            engine: OcrEngineType::OneOcr,
            tier: ModelTier::SnippingTool,
            sanitize: false,
            one_ocr_available: true,
        };
        let harness = harness_with(
            config,
            vec![sample_template()],
            router.clone(),
            Arc::new(FakeBarcode::new(Vec::new())),
            Arc::new(FakeLogStore::new()),
            Arc::new(RecordingSink::new()),
            Duration::from_secs(5),
        );

        let result = harness
            .pipeline
            .recognize_blocking(Some(path.to_string_lossy().into_owned()));

        assert!(result.is_matched());
        // OneOCR 共享原图路径：文件入口未被调用，首次图像识别即整图。
        assert!(router.file_calls().is_empty());
        assert_eq!(router.image_calls()[0], (100, 100));
        assert_eq!(harness.sink.events().len(), 1);
        cleanup(&dir);
    }

    #[test]
    fn should_use_shared_image_for_paddle_recognition() {
        let dir = temp_dir("paddle-shared");
        let path = dir.join("white.png");
        DynamicImage::ImageRgba8(RgbaImage::from_pixel(100, 100, Rgba([255, 255, 255, 255])))
            .save(&path)
            .unwrap();
        let router = Arc::new(
            FakeRouter::new(RouterOutcome::Error("文件入口不应被调用".to_owned()))
                .with_image_outcome(RouterOutcome::Blocks(vec![line(
                    "批号: B88",
                    0,
                    0,
                    120,
                    20,
                )])),
        );
        let harness = harness_with(
            FakeConfig::paddle(),
            vec![sample_template()],
            router.clone(),
            Arc::new(FakeBarcode::new(Vec::new())),
            Arc::new(FakeLogStore::new()),
            Arc::new(RecordingSink::new()),
            Duration::from_secs(5),
        );

        let result = harness
            .pipeline
            .recognize_blocking(Some(path.to_string_lossy().into_owned()));

        assert!(result.is_matched());
        // 与 OneOCR 一致：两种引擎都复用管线解码的共享原图，文件入口不再二次读盘。
        assert!(router.file_calls().is_empty());
        assert_eq!(router.image_calls()[0], (100, 100));
        assert_eq!(harness.sink.events().len(), 1);
        cleanup(&dir);
    }

    #[test]
    fn should_use_dynamic_actor_for_ocr_log() {
        let actor = Arc::new(RwLock::new("alice".to_owned()));
        let provider: Arc<dyn Fn() -> String + Send + Sync> = {
            let state = Arc::clone(&actor);
            Arc::new(move || {
                state
                    .read()
                    .map(|value| value.clone())
                    .unwrap_or_else(|_| SYSTEM_ACTOR.to_owned())
            })
        };
        let harness = harness_with_providers(
            FakeConfig::paddle(),
            vec![sample_template()],
            Arc::new(FakeRouter::new(RouterOutcome::Blocks(vec![line(
                "批号: B77",
                0,
                0,
                120,
                20,
            )]))),
            Arc::new(FakeBarcode::new(Vec::new())),
            Arc::new(FakeLogStore::new()),
            Arc::new(RecordingSink::new()),
            Duration::from_secs(5),
            provider,
            fixed_tz(),
        );

        // 第一次识别落库时读取共享状态中的当前审计人。
        harness.pipeline.recognize_blocking(None);
        let logs = harness.logs.logs();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].created_by, "alice");
        assert_eq!(logs[0].updated_by, "alice");

        // 会话切换后再次识别：审计人必须是落库时刻的当前值，而非装配时的快照。
        *actor.write().unwrap() = "bob".to_owned();
        harness.pipeline.recognize_blocking(None);
        let logs = harness.logs.logs();
        assert_eq!(logs.len(), 2);
        assert_eq!(logs[1].created_by, "bob");
        assert_eq!(logs[1].updated_by, "bob");
    }

    #[test]
    fn should_use_current_timezone_provider() {
        // 共享偏移状态：模拟两次识别之间系统时区（跨 DST）发生变化。
        let offset = Arc::new(RwLock::new(8 * 3600));
        let tz: Arc<dyn Fn() -> JavaTz + Send + Sync> = {
            let state = Arc::clone(&offset);
            Arc::new(move || JavaTz {
                offset_seconds: *state.read().unwrap(),
            })
        };
        // 日期指令模板：提取 10 位 epoch 秒后按识别时的时区偏移换算为本地时间。
        let mut template = base_template("TPL-DATE");
        template.ocr_match_rule = Some(r"批号[:：]\s*(\d+)".to_owned());
        template.rules = vec![rule("batch_no", Some("$1"), None)];
        template.rules[0].escape_expression = Some("@date:epoch=>yyyy-MM-dd HH:mm".to_owned());
        let harness = harness_with_providers(
            FakeConfig::paddle(),
            vec![template],
            Arc::new(FakeRouter::new(RouterOutcome::Blocks(vec![line(
                "批号: 1700000000",
                0,
                0,
                120,
                20,
            )]))),
            Arc::new(FakeBarcode::new(Vec::new())),
            Arc::new(FakeLogStore::new()),
            Arc::new(RecordingSink::new()),
            Duration::from_secs(5),
            Arc::new(|| "tester".to_owned()),
            tz,
        );

        // 东八区：1700000000（2023-11-14 22:13:20 UTC）换算为 2023-11-15 06:13。
        let first = harness.pipeline.recognize_blocking(None);
        assert_eq!(
            first
                .template
                .as_ref()
                .map(|template| template.code.as_str()),
            Some("TPL-DATE")
        );
        assert_eq!(
            first.field_extractions[0].ocr_value.as_deref(),
            Some("2023-11-15 06:13")
        );

        // 识别之间切换偏移：第二次必须读取提供者当前值，而非装配时快照。
        *offset.write().unwrap() = -5 * 3600;
        let second = harness.pipeline.recognize_blocking(None);
        assert_eq!(
            second.field_extractions[0].ocr_value.as_deref(),
            Some("2023-11-14 17:13")
        );
    }

    #[test]
    fn should_recognize_workbench_blocks_and_sanitize_qr_without_logging() {
        let bbox = BarcodeBbox {
            left: 10,
            top: 20,
            width: 30,
            height: 40,
        };
        let barcode = |content: &str, matrix: bool| Barcode {
            r#type: "QR_CODE".to_owned(),
            content: content.to_owned(),
            matrix,
            bbox: Some(bbox.clone()),
        };
        let logs = Arc::new(FakeLogStore::new());
        let sink = Arc::new(RecordingSink::new());
        let pipeline = OcrPipeline::new(OcrDependencies {
            templates: Arc::new(FakeCatalog {
                templates: Vec::new(),
            }),
            mtrl: Arc::new(FakeMtrl::new(Vec::new())),
            logs: logs.clone(),
            config: Arc::new(FakeConfig::paddle()),
            engine: Arc::new(FakeRouter::new(RouterOutcome::Blocks(vec![
                line("PN: A1", 0, 0, 80, 20),
                line("   ", 0, 30, 10, 10),
                line("LOT: B2", 0, 50, 80, 20),
            ]))),
            barcode: Arc::new(FakeBarcode::new(vec![
                vec![barcode("AB\u{1c}CD", true), barcode("1D", false)],
                vec![barcode("AB\u{1c}CD", true)],
            ])),
            events: sink.clone(),
            clock: fixed_clock(),
            tz: fixed_tz(),
            actor: Arc::new(|| "tester".to_owned()),
            barcode_join_timeout: Duration::from_secs(5),
        });
        let path = Path::new("C:/fake/workbench.png");

        // RAW：码内容原样透传，仅保留矩阵码；Java 空白文字行被过滤。
        let raw = pipeline.recognize_for_workbench(path, false);
        let blocks = raw.blocks.as_ref().expect("文字轨应成功");
        assert_eq!(
            blocks
                .iter()
                .map(|block| block.text.as_str())
                .collect::<Vec<_>>(),
            vec!["PN: A1", "LOT: B2"]
        );
        let qr = raw.qr.as_ref().expect("码轨应成功");
        assert_eq!(qr.len(), 1);
        assert_eq!(qr[0].content, "AB\u{1c}CD");
        assert_eq!(qr[0].bbox.as_ref(), Some(&bbox));

        // SANITIZE：控制字符被剥离；工作台识别不写日志、不发事件。
        let sanitized = pipeline.recognize_for_workbench(path, true);
        assert_eq!(
            sanitized.qr.as_ref().expect("码轨应成功")[0].content,
            "ABCD"
        );
        assert!(logs.logs().is_empty(), "工作台识别不得写识别日志");
        assert!(sink.events().is_empty(), "工作台识别不得发布识别事件");
    }

    #[test]
    fn should_scan_decoded_original_image_for_workbench_recognition() {
        let dir = temp_dir("workbench-png");
        let path = dir.join("tiny.png");
        let mut image = RgbaImage::from_pixel(2, 2, Rgba([0, 0, 0, 255]));
        image.put_pixel(1, 1, Rgba([255, 255, 255, 255]));
        image.save(&path).expect("写入临时 PNG");

        let logs = Arc::new(FakeLogStore::new());
        let sink = Arc::new(RecordingSink::new());
        let barcode = Arc::new(FakeBarcode::new(vec![vec![Barcode {
            r#type: "QR_CODE".to_owned(),
            content: "AB".to_owned(),
            matrix: true,
            bbox: None,
        }]]));
        let pipeline = OcrPipeline::new(OcrDependencies {
            templates: Arc::new(FakeCatalog {
                templates: Vec::new(),
            }),
            mtrl: Arc::new(FakeMtrl::new(Vec::new())),
            logs,
            config: Arc::new(FakeConfig::paddle()),
            engine: Arc::new(
                FakeRouter::new(RouterOutcome::Blocks(vec![line("PN: A1", 0, 0, 80, 20)]))
                    .with_image_outcome(RouterOutcome::Blocks(vec![line("PN: A1", 0, 0, 80, 20)])),
            ),
            barcode: barcode.clone(),
            events: sink,
            clock: fixed_clock(),
            tz: fixed_tz(),
            actor: Arc::new(|| "tester".to_owned()),
            barcode_join_timeout: Duration::from_secs(5),
        });

        let recognition = pipeline.recognize_for_workbench(&path, false);
        assert!(recognition.blocks.is_ok());
        assert_eq!(
            recognition.qr.expect("码轨应成功")[0].content,
            "AB",
            "原图解码成功后走内存图像扫描入口"
        );
        assert_eq!(barcode.image_calls(), vec![(2, 2)]);
        assert_eq!(barcode.calls.load(Ordering::SeqCst), 1);
        let _ = fs::remove_dir_all(&dir);
    }
}
