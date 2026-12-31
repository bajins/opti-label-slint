//! PaddleOCR 引擎池：模型路径解析、单实例惰性引擎借用池与档位切换。
//!
//! 核心逻辑：paddle 原生句柄按线程独占使用，采用单实例惰性池串行借用（首次借用或预热时
//! 才加载模型）；池与档位捆绑为单一受锁引用，档位变化或显式失效时先构建新池再原子替换，
//! 旧池立即销毁空闲实例、借出实例在归还时销毁，不在切换线程上等待在途识别；借用命中已下线
//! 旧池时重取当前池重试一次。
//! 设计意图：模型文件在构造池前逐一校验并报出具体缺失路径，把原生层的模糊失败前移为可定位
//! 的业务诊断；引擎构造经内部工厂注入，单测可用替身覆盖池生命周期而无需真实模型。

use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use image::DynamicImage;
use ocr_rs::{
    Backend, DetOptions, OcrEngine, OcrEngineConfig, OcrResult_, OriOptions, PrecisionMode,
    RecOptions,
};
use ol_core::error::AppError;
use ol_core::javacompat::str::java_is_blank;
use ol_core::model::ModelTier;
use ol_core::rule::block::OcrTextBlock;

use super::OcrEngineBackend;

/// 引擎池容量：单实例惰性创建，首次借用或预热时才加载模型。
const POOL_SIZE: usize = 1;
/// 等待空闲引擎的轮询间隔：仅用于尽快感知池下线，正常路径不产生等待。
const ACQUIRE_POLL: Duration = Duration::from_millis(100);
/// 方向分类模型文件名（所有档位共用）。
const ORI_MODEL_FILE: &str = "PP-LCNet_x1_0_doc_ori.mnn";

/// 单档位 PaddleOCR 三件套与方向分类模型路径。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelPaths {
    /// 文本检测模型路径。
    pub det: PathBuf,
    /// 文本识别模型路径。
    pub rec: PathBuf,
    /// 识别字典文件路径。
    pub keys: PathBuf,
    /// 方向分类模型路径。
    pub ori: PathBuf,
}

/// 解析并校验指定档位的模型文件路径，缺失文件时返回含具体路径的内部错误。
///
/// 形参 `data_dir`：数据根目录，模型位于其下 `paddleocr/models`；
/// 形参 `tier`：PaddleOCR 模型档位，OneOCR 档位视为非法。
pub fn model_paths(data_dir: &Path, tier: ModelTier) -> Result<ModelPaths, AppError> {
    let Some((det_file, rec_file, keys_file)) = tier_files(tier) else {
        return Err(AppError::internal(format!(
            "PaddleOCR 不支持的模型档位: {}",
            tier.as_key()
        )));
    };
    let base = data_dir.join("paddleocr").join("models");
    let paths = ModelPaths {
        det: base.join(det_file),
        rec: base.join(rec_file),
        keys: base.join(keys_file),
        ori: base.join(ORI_MODEL_FILE),
    };
    for path in [&paths.det, &paths.rec, &paths.keys, &paths.ori] {
        if !path.is_file() {
            return Err(AppError::internal(format!(
                "PaddleOCR 模型文件缺失: {}",
                path.display()
            )));
        }
    }
    Ok(paths)
}

/// 返回档位对应的 det/rec/keys 文件名；OneOCR 档位返回 `None`。
///
/// 形参 `tier`：模型档位。
fn tier_files(tier: ModelTier) -> Option<(&'static str, &'static str, &'static str)> {
    match tier {
        ModelTier::V6Tiny => Some((
            "PP-OCRv6_tiny_det.mnn",
            "PP-OCRv6_tiny_rec.mnn",
            "ppocr_keys_v6_tiny.txt",
        )),
        ModelTier::V6Small => Some((
            "PP-OCRv6_small_det.mnn",
            "PP-OCRv6_small_rec.mnn",
            "ppocr_keys_v6_small.txt",
        )),
        ModelTier::V6Medium => Some((
            "PP-OCRv6_medium_det.mnn",
            "PP-OCRv6_medium_rec.mnn",
            "ppocr_keys_v6_medium.txt",
        )),
        ModelTier::SnippingTool | ModelTier::Photos => None,
    }
}

/// 判断档位是否属于 PaddleOCR 支持集（不检查模型文件是否存在）。
///
/// 形参 `tier`：模型档位。
fn is_paddle_tier(tier: ModelTier) -> bool {
    tier_files(tier).is_some()
}

/// 池内引擎句柄：屏蔽 ocr-rs 结果类型，便于单测注入替身。
trait EngineHandle: Send + Sync {
    /// 识别图像中的文本行。
    ///
    /// 形参 `image`：已解码图像。
    fn recognize(&self, image: &DynamicImage) -> Result<Vec<OcrTextBlock>, AppError>;
}

impl EngineHandle for OcrEngine {
    /// 调用 ocr-rs 识别并按 Java 空白语义过滤空行。
    ///
    /// 形参 `image`：已解码图像。
    fn recognize(&self, image: &DynamicImage) -> Result<Vec<OcrTextBlock>, AppError> {
        OcrEngine::recognize(self, image)
            .map(to_text_blocks)
            .map_err(|error| AppError::internal(format!("PaddleOCR 识别失败: {error}")))
    }
}

/// 引擎构造工厂：档位与已校验的模型路径 → 可借用引擎。
type EngineFactory =
    dyn Fn(ModelTier, &ModelPaths) -> Result<Arc<dyn EngineHandle>, AppError> + Send + Sync;

/// 按生产配置构造 ocr-rs 引擎：CPU、4 线程、常规精度与源项目一致的检测/识别阈值。
///
/// 形参 `_tier`：模型档位（模型路径已编码档位，仅供测试工厂区分）；
/// 形参 `paths`：已校验的模型路径。
fn create_engine(_tier: ModelTier, paths: &ModelPaths) -> Result<Arc<dyn EngineHandle>, AppError> {
    let config = OcrEngineConfig {
        backend: Backend::CPU,
        thread_count: 4,
        precision_mode: PrecisionMode::Normal,
        det_options: DetOptions {
            max_side_len: 960,
            box_threshold: 0.5,
            score_threshold: 0.3,
            ..Default::default()
        },
        rec_options: RecOptions {
            min_score: 0.3,
            ..Default::default()
        },
        ori_options: OriOptions {
            min_score: 0.5,
            ..OriOptions::doc()
        },
        min_result_confidence: 0.5,
        enable_parallel: true,
        ..Default::default()
    };
    let engine = OcrEngine::new_with_ori(
        &paths.det,
        &paths.rec,
        &paths.keys,
        &paths.ori,
        Some(config),
    )
    .map_err(|error| AppError::internal(format!("PaddleOCR 引擎创建失败: {error}")))?;
    Ok(Arc::new(engine))
}

/// 把 ocr-rs 结果映射为共享文本行类型，过滤 Java 空白文本。
///
/// 形参 `results`：ocr-rs 原始识别结果。
fn to_text_blocks(results: Vec<OcrResult_>) -> Vec<OcrTextBlock> {
    results
        .into_iter()
        .filter(|result| !java_is_blank(&result.text))
        .map(|result| {
            let rect = result.bbox.rect;
            OcrTextBlock {
                text: result.text,
                x: rect.left(),
                y: rect.top(),
                width: rect.width() as i32,
                height: rect.height() as i32,
                confidence: result.confidence,
            }
        })
        .collect()
}

/// 池借用失败原因。
#[derive(Debug)]
enum AcquireError {
    /// 池已随档位切换或显式失效下线。
    Retired,
    /// 引擎构建失败（模型加载失败等）。
    Build(AppError),
}

/// 惰性单实例引擎池，支持整池下线。
struct EnginePool {
    /// 该池对应的模型档位。
    tier: ModelTier,
    /// 已校验的模型路径。
    paths: ModelPaths,
    /// 引擎构造工厂。
    factory: Arc<EngineFactory>,
    /// 空闲引擎、构建中标记与下线标志。
    state: Mutex<PoolState>,
    /// 空闲引擎归还/池下线时唤醒等待者。
    available: Condvar,
}

/// 引擎池可变状态。
struct PoolState {
    /// 空闲引擎槽位；容量为 1，`None` 表示尚未创建或正被借出。
    engine: Option<Arc<dyn EngineHandle>>,
    /// 是否已成功创建过引擎：为 true 且 `engine` 为空表示引擎正被借出，必须等待归还，
    /// 不能再次构造；为 false 才允许在锁外构造首个引擎。
    created: bool,
    /// 是否已有线程在锁外构造引擎，避免并发重复加载模型。
    creating: bool,
    /// 是否已下线：true 后拒绝新借用，归还的实例立即销毁。
    retired: bool,
}

impl EnginePool {
    /// 创建空的惰性引擎池；此时不加载模型。
    ///
    /// 形参 `tier`：模型档位；
    /// 形参 `paths`：已校验的模型路径；
    /// 形参 `factory`：引擎构造工厂。
    fn new(tier: ModelTier, paths: ModelPaths, factory: Arc<EngineFactory>) -> Arc<Self> {
        Arc::new(Self {
            tier,
            paths,
            factory,
            state: Mutex::new(PoolState {
                engine: None,
                created: false,
                creating: false,
                retired: false,
            }),
            available: Condvar::new(),
        })
    }

    /// 借用一个引擎；容量为 1，池内引擎被占用时等待归还，必要时在锁外构造引擎。
    fn acquire(self: &Arc<Self>) -> Result<EngineLease, AcquireError> {
        let mut state = lock_unpoisoned(&self.state);
        loop {
            if state.retired {
                return Err(AcquireError::Retired);
            }
            if let Some(engine) = state.engine.take() {
                return Ok(EngineLease {
                    pool: Arc::clone(self),
                    engine,
                });
            }
            if !state.created && !state.creating {
                state.creating = true;
                drop(state);
                let built = (self.factory)(self.tier, &self.paths);
                let mut state = lock_unpoisoned(&self.state);
                state.creating = false;
                match built {
                    Ok(engine) => {
                        if state.retired {
                            drop(state);
                            return Err(AcquireError::Retired);
                        }
                        // 首个引擎已创建：此后 `engine == None` 只表示正被借出，并发借用
                        // 必须等待归还，不能重复加载模型。
                        state.created = true;
                        return Ok(EngineLease {
                            pool: Arc::clone(self),
                            engine,
                        });
                    }
                    Err(error) => {
                        self.available.notify_all();
                        return Err(AcquireError::Build(error));
                    }
                }
            }
            // 限时等待而非永久阻塞：池下线时即使错过唤醒也能在下一轮感知。
            let (next, _) = self
                .available
                .wait_timeout(state, ACQUIRE_POLL)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = next;
        }
    }

    /// 归还引擎；池已下线时由本方法释放该实例。
    ///
    /// 形参 `engine`：归还的引擎句柄。
    fn release(&self, engine: Arc<dyn EngineHandle>) {
        let mut state = lock_unpoisoned(&self.state);
        if state.retired {
            drop(state);
            return;
        }
        state.engine = Some(engine);
        drop(state);
        self.available.notify_one();
    }

    /// 下线整池：空闲实例立即销毁，借出实例在归还时销毁。
    fn retire(&self) {
        let engine = {
            let mut state = lock_unpoisoned(&self.state);
            state.retired = true;
            state.engine.take()
        };
        self.available.notify_all();
        // 引擎析构可能耗时，放到锁外执行，避免阻塞等待者感知下线。
        drop(engine);
    }
}

/// 引擎借用租约：Drop 时归还引擎；池已下线时引擎在此释放。
struct EngineLease {
    /// 所属引擎池。
    pool: Arc<EnginePool>,
    /// 本次借用的引擎句柄。
    engine: Arc<dyn EngineHandle>,
}

impl Deref for EngineLease {
    type Target = dyn EngineHandle;

    /// 返回引擎句柄引用。
    fn deref(&self) -> &Self::Target {
        self.engine.as_ref()
    }
}

impl Drop for EngineLease {
    /// 归还借用的引擎。
    fn drop(&mut self) {
        self.pool.release(Arc::clone(&self.engine));
    }
}

/// 加锁并在中毒时取回内部值：识别线程 panic 不应让整个引擎池永久不可用。
///
/// 形参 `mutex`：待加锁互斥量。
fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// PaddleOCR 引擎池：单 volatile 池 + 档位，档位切换或失效时整池下线重建。
pub struct PaddlePool {
    /// 数据根目录（模型位于其下 `paddleocr/models`）。
    data_dir: PathBuf,
    /// 引擎构造工厂。
    factory: Arc<EngineFactory>,
    /// 当前引擎池：`None` 表示尚未构建或已失效。
    current: Mutex<Option<Arc<EnginePool>>>,
}

impl PaddlePool {
    /// 构造引擎池管理器，首次识别或预热时才加载模型。
    ///
    /// 形参 `data_dir`：数据根目录。
    pub fn new(data_dir: PathBuf) -> Self {
        Self::with_factory(data_dir, Arc::new(create_engine))
    }

    /// 以指定工厂构造引擎池管理器（单测注入替身）。
    ///
    /// 形参 `data_dir`：数据根目录；
    /// 形参 `factory`：引擎构造工厂。
    fn with_factory(data_dir: PathBuf, factory: Arc<EngineFactory>) -> Self {
        Self {
            data_dir,
            factory,
            current: Mutex::new(None),
        }
    }

    /// 返回固定引擎池大小。
    pub fn pool_size() -> usize {
        POOL_SIZE
    }

    /// 获取（必要时构建）指定档位的当前池；档位变化时旧池整池下线。
    ///
    /// 形参 `tier`：模型档位。
    fn pool_for(&self, tier: ModelTier) -> Result<Arc<EnginePool>, AppError> {
        let paths = model_paths(&self.data_dir, tier)?;
        let mut current = lock_unpoisoned(&self.current);
        if let Some(pool) = current.as_ref().filter(|pool| pool.tier == tier) {
            return Ok(Arc::clone(pool));
        }
        let created = EnginePool::new(tier, paths, Arc::clone(&self.factory));
        let retired = current.replace(Arc::clone(&created));
        drop(current);
        if let Some(old) = retired {
            old.retire();
        }
        Ok(created)
    }

    /// 借用一个引擎；命中刚下线的旧池时重取当前池重试一次。
    ///
    /// 形参 `tier`：模型档位。
    fn acquire(&self, tier: ModelTier) -> Result<EngineLease, AppError> {
        match self.pool_for(tier)?.acquire() {
            Ok(lease) => Ok(lease),
            Err(AcquireError::Retired) => {
                // 并发失效/切档：重取当前池重试一次，不把一次性切换暴露为识别失败。
                self.pool_for(tier)?.acquire().map_err(|error| match error {
                    AcquireError::Retired => {
                        AppError::internal("PaddleOCR 引擎池反复下线,本次识别失败")
                    }
                    AcquireError::Build(error) => error,
                })
            }
            Err(AcquireError::Build(error)) => Err(error),
        }
    }

    /// 预热指定档位的引擎池：创建唯一引擎实例（白图识别由管线统一执行）。
    ///
    /// 形参 `tier`：模型档位。
    pub fn warm_up(&self, tier: ModelTier) -> Result<(), AppError> {
        self.acquire(tier).map(|_| ())
    }

    /// 读盘解码后识别，`image::open` 支持中文路径。
    ///
    /// 形参 `path`：待识别图片路径；
    /// 形参 `tier`：模型档位。
    pub fn recognize_file(
        &self,
        path: &Path,
        tier: ModelTier,
    ) -> Result<Vec<OcrTextBlock>, AppError> {
        let image = image::open(path).map_err(|error| {
            AppError::internal(format!("读取图片失败: {} ({error})", path.display()))
        })?;
        self.recognize_image(&image, tier)
    }

    /// 用当前档位池中的空闲引擎识别图像。
    ///
    /// 形参 `image`：已解码图像；
    /// 形参 `tier`：模型档位。
    pub fn recognize_image(
        &self,
        image: &DynamicImage,
        tier: ModelTier,
    ) -> Result<Vec<OcrTextBlock>, AppError> {
        self.acquire(tier)?.recognize(image)
    }

    /// 销毁当前池：空闲实例立即释放，借出实例在归还时释放。
    pub fn invalidate(&self) {
        let retired = {
            let mut current = lock_unpoisoned(&self.current);
            current.take()
        };
        if let Some(pool) = retired {
            pool.retire();
        }
    }
}

impl OcrEngineBackend for PaddlePool {
    /// 委托到固有文件识别入口。
    ///
    /// 形参 `path`：待识别图片路径；
    /// 形参 `tier`：模型档位。
    fn recognize_file(&self, path: &Path, tier: ModelTier) -> Result<Vec<OcrTextBlock>, AppError> {
        PaddlePool::recognize_file(self, path, tier)
    }

    /// 委托到固有能力图像识别入口。
    ///
    /// 形参 `image`：已解码图像；
    /// 形参 `tier`：模型档位。
    fn recognize_image(
        &self,
        image: &DynamicImage,
        tier: ModelTier,
    ) -> Result<Vec<OcrTextBlock>, AppError> {
        PaddlePool::recognize_image(self, image, tier)
    }

    /// 判断档位是否属于 PaddleOCR 支持集。
    ///
    /// 形参 `tier`：模型档位。
    fn is_available(&self, tier: ModelTier) -> bool {
        is_paddle_tier(tier)
    }

    /// 委托到固有能力失效入口。
    fn invalidate(&self) {
        PaddlePool::invalidate(self);
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{
        AcquireError, EngineFactory, EngineHandle, EnginePool, ModelPaths, PaddlePool, model_paths,
        to_text_blocks,
    };
    use crate::engine::OcrEngineBackend;
    use image::DynamicImage;
    use imageproc::rect::Rect;
    use ocr_rs::{OcrResult_, TextBox};
    use ol_core::error::AppError;
    use ol_core::model::ModelTier;
    use ol_core::rule::block::OcrTextBlock;

    /// 测试引擎：可返回固定文本行并统计构造次数。
    struct FakeEngine {
        blocks: Vec<OcrTextBlock>,
    }

    impl EngineHandle for FakeEngine {
        /// 返回预设文本行。
        fn recognize(&self, _image: &DynamicImage) -> Result<Vec<OcrTextBlock>, AppError> {
            Ok(self.blocks.clone())
        }
    }

    /// 创建独占临时目录。
    fn temp_dir(tag: &str) -> std::path::PathBuf {
        static SEQUENCE: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ol-ocr-{tag}-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        dir
    }

    /// 写入指定档位的三件套与方向模型空文件。
    fn write_models(data_dir: &std::path::Path, tier: ModelTier) {
        let names = match tier {
            ModelTier::V6Tiny => (
                "PP-OCRv6_tiny_det.mnn",
                "PP-OCRv6_tiny_rec.mnn",
                "ppocr_keys_v6_tiny.txt",
            ),
            ModelTier::V6Small => (
                "PP-OCRv6_small_det.mnn",
                "PP-OCRv6_small_rec.mnn",
                "ppocr_keys_v6_small.txt",
            ),
            _ => (
                "PP-OCRv6_medium_det.mnn",
                "PP-OCRv6_medium_rec.mnn",
                "ppocr_keys_v6_medium.txt",
            ),
        };
        let base = data_dir.join("paddleocr").join("models");
        std::fs::create_dir_all(&base).expect("创建模型目录");
        for name in [names.0, names.1, names.2, "PP-LCNet_x1_0_doc_ori.mnn"] {
            std::fs::write(base.join(name), []).expect("写模型文件");
        }
    }

    /// 构造一个不读取真实模型的替身工厂，并返回构造次数计数。
    fn fake_factory() -> (Arc<EngineFactory>, Arc<AtomicUsize>) {
        let created = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&created);
        let factory: Arc<EngineFactory> = Arc::new(move |_tier, _paths| {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(Arc::new(FakeEngine { blocks: Vec::new() }))
        });
        (factory, created)
    }

    #[test]
    fn should_parse_paddle_model_paths_and_report_missing() {
        let data_dir = temp_dir("models");
        let error = model_paths(&data_dir, ModelTier::V6Small).expect_err("缺失模型应报错");
        assert_eq!(
            error,
            AppError::internal(format!(
                "PaddleOCR 模型文件缺失: {}",
                data_dir
                    .join("paddleocr")
                    .join("models")
                    .join("PP-OCRv6_small_det.mnn")
                    .display()
            ))
        );

        write_models(&data_dir, ModelTier::V6Small);
        let paths = model_paths(&data_dir, ModelTier::V6Small).expect("模型齐全");
        assert_eq!(
            paths.det.file_name().and_then(|name| name.to_str()),
            Some("PP-OCRv6_small_det.mnn")
        );
        assert_eq!(
            paths.rec.file_name().and_then(|name| name.to_str()),
            Some("PP-OCRv6_small_rec.mnn")
        );
        assert_eq!(
            paths.keys.file_name().and_then(|name| name.to_str()),
            Some("ppocr_keys_v6_small.txt")
        );
        assert_eq!(
            paths.ori.file_name().and_then(|name| name.to_str()),
            Some("PP-LCNet_x1_0_doc_ori.mnn")
        );
        assert_eq!(
            paths.det.parent(),
            Some(data_dir.join("paddleocr").join("models").as_path())
        );

        let tiny = model_paths(&data_dir, ModelTier::V6Tiny).expect_err("tiny 未写入");
        assert!(tiny.to_string().contains("PP-OCRv6_tiny_det.mnn"), "{tiny}");
        write_models(&data_dir, ModelTier::V6Tiny);
        let tiny = model_paths(&data_dir, ModelTier::V6Tiny).expect("tiny 模型齐全");
        assert!(tiny.det.ends_with("PP-OCRv6_tiny_det.mnn"));
        assert!(tiny.rec.ends_with("PP-OCRv6_tiny_rec.mnn"));
        assert!(tiny.keys.ends_with("ppocr_keys_v6_tiny.txt"));

        let unsupported = model_paths(&data_dir, ModelTier::SnippingTool).expect_err("OneOCR 档位");
        assert!(
            unsupported.to_string().contains("SNIPPINGTOOL"),
            "{unsupported}"
        );
        assert_eq!(PaddlePool::pool_size(), 1);

        let pool = PaddlePool::new(data_dir.clone());
        assert!(pool.is_available(ModelTier::V6Tiny));
        assert!(pool.is_available(ModelTier::V6Medium));
        assert!(!pool.is_available(ModelTier::SnippingTool));
        assert!(!pool.is_available(ModelTier::Photos));

        std::fs::remove_dir_all(&data_dir).expect("清理临时目录");
    }

    #[test]
    fn should_reuse_pool_and_rebuild_after_invalidate_and_tier_change() {
        let data_dir = temp_dir("pool");
        write_models(&data_dir, ModelTier::V6Tiny);
        write_models(&data_dir, ModelTier::V6Small);
        let (factory, created) = fake_factory();
        let pool = PaddlePool::with_factory(data_dir.clone(), factory);

        pool.warm_up(ModelTier::V6Tiny).expect("构建 tiny 池");
        // 惰性容量 1：预热只创建唯一引擎实例。
        assert_eq!(created.load(Ordering::SeqCst), 1);
        // 同档位复用，不重建。
        pool.warm_up(ModelTier::V6Tiny).expect("复用 tiny 池");
        assert_eq!(created.load(Ordering::SeqCst), 1);

        pool.invalidate();
        pool.warm_up(ModelTier::V6Tiny).expect("失效后重建 tiny 池");
        assert_eq!(created.load(Ordering::SeqCst), 2);

        pool.warm_up(ModelTier::V6Small).expect("切档构建 small 池");
        assert_eq!(created.load(Ordering::SeqCst), 3);
        pool.warm_up(ModelTier::V6Small).expect("复用 small 池");
        assert_eq!(created.load(Ordering::SeqCst), 3);

        // 缺失模型在构建池之前报错，不触碰当前池。
        std::fs::remove_file(
            data_dir
                .join("paddleocr")
                .join("models")
                .join("PP-OCRv6_small_det.mnn"),
        )
        .expect("删除 small det");
        assert!(pool.warm_up(ModelTier::V6Small).is_err());

        std::fs::remove_dir_all(&data_dir).expect("清理临时目录");
    }

    #[test]
    fn should_wait_for_leased_lazy_engine_instead_of_building_another() {
        let (factory, created) = fake_factory();
        let paths = ModelPaths {
            det: PathBuf::from("det.mnn"),
            rec: PathBuf::from("rec.mnn"),
            keys: PathBuf::from("keys.txt"),
            ori: PathBuf::from("ori.mnn"),
        };
        let pool = EnginePool::new(ModelTier::V6Small, paths, factory);
        let first = pool.acquire().expect("首次借用应创建引擎");
        assert_eq!(created.load(Ordering::SeqCst), 1);

        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let waiting_pool = Arc::clone(&pool);
        let waiter = std::thread::spawn(move || {
            started_tx.send(()).expect("发送开始信号");
            drop(waiting_pool.acquire().expect("等待归还后借用"));
        });
        started_rx
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("等待线程应及时启动");
        // 引擎被借出期间并发借用必须排队：旧实现会立即构造第二个引擎。
        std::thread::sleep(std::time::Duration::from_millis(150));
        assert_eq!(
            created.load(Ordering::SeqCst),
            1,
            "引擎借出期间不得重复加载模型"
        );

        drop(first);
        waiter.join().expect("等待线程结束");
        assert_eq!(created.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn should_recognize_through_leased_fake_engine() {
        let data_dir = temp_dir("recognize");
        write_models(&data_dir, ModelTier::V6Tiny);
        let blocks = vec![OcrTextBlock {
            text: "ABC".to_owned(),
            x: 1,
            y: 2,
            width: 3,
            height: 4,
            confidence: 0.9,
        }];
        let expected = blocks.clone();
        let factory: Arc<EngineFactory> = Arc::new(move |_tier, _paths| {
            Ok(Arc::new(FakeEngine {
                blocks: expected.clone(),
            }))
        });
        let pool = PaddlePool::with_factory(data_dir.clone(), factory);
        let image = DynamicImage::new_luma8(10, 10);
        // 连续借用多次：若租约未归还，这里会在第二次借用时阻塞等待。
        for _ in 0..6 {
            let recognized = pool
                .recognize_image(&image, ModelTier::V6Tiny)
                .expect("替身识别");
            assert_eq!(recognized, blocks);
        }
        std::fs::remove_dir_all(&data_dir).expect("清理临时目录");
    }

    #[test]
    fn should_return_leases_and_reject_retired_pool() {
        let factory: Arc<EngineFactory> =
            Arc::new(|_tier, _paths| Ok(Arc::new(FakeEngine { blocks: Vec::new() })));
        let paths = ModelPaths {
            det: std::path::PathBuf::new(),
            rec: std::path::PathBuf::new(),
            keys: std::path::PathBuf::new(),
            ori: std::path::PathBuf::new(),
        };
        let pool = EnginePool::new(ModelTier::V6Tiny, paths, factory);
        let first = pool.acquire().expect("借用");
        drop(first);
        let reused = pool.acquire().expect("归还后可再借");
        drop(reused);

        let leased = pool.acquire().expect("借用");
        pool.retire();
        assert!(matches!(pool.acquire(), Err(AcquireError::Retired)));
        // 借出实例归还时因池已下线而释放。
        drop(leased);
        assert!(matches!(pool.acquire(), Err(AcquireError::Retired)));
    }

    #[test]
    fn should_map_results_and_filter_java_blank_lines() {
        let results = vec![
            OcrResult_ {
                text: "第一行".to_owned(),
                confidence: 0.87,
                bbox: TextBox::new(Rect::at(10, 20).of_size(30, 40), 0.9),
            },
            OcrResult_ {
                text: " \u{3000}\t".to_owned(),
                confidence: 0.5,
                bbox: TextBox::new(Rect::at(0, 0).of_size(1, 1), 0.5),
            },
            OcrResult_ {
                text: "\u{00A0}".to_owned(),
                confidence: 0.6,
                bbox: TextBox::new(Rect::at(2, 3).of_size(4, 5), 0.6),
            },
        ];
        let blocks = to_text_blocks(results);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].text, "第一行");
        assert_eq!(
            (blocks[0].x, blocks[0].y, blocks[0].width, blocks[0].height),
            (10, 20, 30, 40)
        );
        assert_eq!(blocks[0].confidence, 0.87);
        // NBSP 不属于 Java 空白，原样保留。
        assert_eq!(blocks[1].text, "\u{00A0}");
        assert_eq!(
            (blocks[1].x, blocks[1].y, blocks[1].width, blocks[1].height),
            (2, 3, 4, 5)
        );
    }

    #[test]
    #[ignore = "需要真实 PaddleOCR 模型与源项目测试图片"]
    fn should_recognize_with_real_paddle_models() {
        let model_dir = std::env::var_os("OL_PADDLE_MODEL_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                std::path::PathBuf::from("E:/projects/opti-label/data/paddleocr/models")
            });
        let Some(data_dir) = model_dir.parent().and_then(std::path::Path::parent) else {
            return;
        };
        let pool = PaddlePool::new(data_dir.to_path_buf());
        if pool.warm_up(ModelTier::V6Small).is_err() {
            eprintln!("跳过：真实模型不可用: {}", model_dir.display());
            return;
        }
        let image_path = std::env::var_os("OL_PADDLE_IMAGE")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                std::path::PathBuf::from("E:/projects/opti-label/src/test/resources/images/1.jpg")
            });
        if !image_path.is_file() {
            eprintln!("跳过：测试图片不存在: {}", image_path.display());
            return;
        }
        let blocks = pool
            .recognize_file(&image_path, ModelTier::V6Small)
            .expect("真实模型识别");
        assert!(!blocks.is_empty(), "真实模型应识别出文本行");
        assert!(blocks.iter().any(|block| !block.text.trim().is_empty()));
        pool.invalidate();
    }
}
