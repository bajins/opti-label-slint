//! Windows 11 内置 OneOCR 引擎（oneocr.dll，SnippingTool/Photos 组件）的目录发现与引擎池。
//!
//! 核心逻辑：原生文件优先取随应用分发的 `{data_dir}/oneocr/{变体}`；缺失时查询 Appx 真实安装
//! 目录（`Get-AppxPackage *ScreenSketch*` / `*Microsoft.Windows.Photos*`，10 秒超时），最后枚举
//! `C:\Program Files\WindowsApps` 兜底；WindowsApps 来源先复制到可写目录再加载，规避系统目录
//! ACL 与文件占用。每个变体持有独立的单实例惰性引擎池，借用租约独占使用，失效时整池下线、
//! 借出实例归还时销毁。
//! 设计意图：目录发现可被可用性检查直接复用；引擎构造经内部工厂注入，单测以替身覆盖池生命周期，
//! 真实原生文件仅由忽略测试验证。

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::Read;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use image::{DynamicImage, RgbaImage};
use ol_core::error::AppError;
use ol_core::javacompat::str::java_is_blank;
use ol_core::model::ModelTier;
use ol_core::rule::block::OcrTextBlock;
use oneocr_rs::{ImageInput, OcrEngine, OcrOptions, OcrResult};
use tracing::{debug, warn};

use super::OcrEngineBackend;

/// 识别必需的三个原生文件，缺一不可。
const REQUIRED_FILES: [&str; 3] = ["oneocr.dll", "oneocr.onemodel", "onnxruntime.dll"];
/// 引擎池容量：单实例串行借用，首次借用或预热时才创建原生引擎。
///
/// 单张图片的主识别只借用 1 个引擎；块精识别的 3 路并行在实测中与串行耗时接近，
/// 容量 1 可在不损失用户感知速度的前提下省下两份引擎常驻内存并缩短登录后预热。
const POOL_SIZE: usize = 1;
/// 单次识别最大行数，与参考实现一致。
const MAX_RECOGNITION_LINE_COUNT: i32 = 1000;
/// Windows 应用包安装根目录（仅作 Get-AppxPackage 的兜底）。
const WINDOWS_APPS_DIR: &str = r"C:\Program Files\WindowsApps";
/// PowerShell 查询安装目录的超时。
const APPX_QUERY_TIMEOUT: Duration = Duration::from_secs(10);
/// 等待子进程退出的轮询间隔。
const APPX_QUERY_POLL: Duration = Duration::from_millis(50);
/// 等待空闲引擎的轮询间隔：仅用于尽快感知池下线，正常路径不产生等待。
const ACQUIRE_POLL: Duration = Duration::from_millis(100);

/// 判断指定档位的 OneOCR 原生组件是否可用（含 Appx 安装目录回退）。
///
/// 形参 `data_dir`：数据根目录；
/// 形参 `tier`：模型档位；非 OneOCR 档位返回 `false`。
pub fn is_available(data_dir: &Path, tier: ModelTier) -> bool {
    find_native_dir(data_dir, tier).is_some()
}

/// 搜索指定档位的 OneOCR 原生目录，命中三件套齐全的目录才算可用。
///
/// 搜索顺序：`{data_dir}/oneocr/{变体}` → Appx 安装目录 → `C:\Program Files\WindowsApps` 枚举。
/// WindowsApps 来源会先复制到 `{data_dir}/oneocr/{变体目录名}` 再返回，规避系统目录 ACL 与文件占用。
///
/// 形参 `data_dir`：数据根目录；
/// 形参 `tier`：模型档位；非 OneOCR 档位返回 `None`。
pub fn find_native_dir(data_dir: &Path, tier: ModelTier) -> Option<PathBuf> {
    let dir_name = tier.oneocr_dir_name()?;
    let packaged = absolute_normalized(&data_dir.join("oneocr").join(dir_name));
    if has_required_files(&packaged) {
        return Some(packaged);
    }

    // 分发的默认目录未命中才查询系统应用安装目录，避免无谓启动 PowerShell。
    let pattern = package_pattern(tier)?;
    for install_location in appx_install_locations(pattern) {
        if let Some(found) = first_valid_native_dir(&install_candidates(tier, &install_location)) {
            return accessible_native_dir(data_dir, dir_name, &found);
        }
    }

    first_valid_native_dir(&windows_apps_candidates(tier, pattern))
        .and_then(|found| accessible_native_dir(data_dir, dir_name, &found))
}

/// 返回档位对应的 Appx 包名通配符；非 OneOCR 档位返回 `None`。
///
/// 形参 `tier`：模型档位。
fn package_pattern(tier: ModelTier) -> Option<&'static str> {
    match tier {
        ModelTier::SnippingTool => Some("*ScreenSketch*"),
        ModelTier::Photos => Some("*Microsoft.Windows.Photos*"),
        _ => None,
    }
}

/// 返回 Appx 安装目录下的 OCR 文件候选子路径（按优先级）。
///
/// SnippingTool 的 oneocr 文件位于安装目录的 `SnippingTool` 子目录；
/// Photos 位于安装根目录（同时兼容 `Photos` 子目录的旧布局）。
///
/// 形参 `tier`：模型档位；
/// 形参 `install_location`：Appx 安装目录。
fn install_candidates(tier: ModelTier, install_location: &Path) -> Vec<PathBuf> {
    match tier {
        ModelTier::SnippingTool => vec![
            install_location.join("SnippingTool"),
            install_location.to_path_buf(),
        ],
        ModelTier::Photos => vec![
            install_location.to_path_buf(),
            install_location.join("Photos"),
        ],
        _ => Vec::new(),
    }
}

/// 判断目录内 OneOCR 三件套是否齐全。
///
/// 形参 `dir`：候选原生目录。
fn has_required_files(dir: &Path) -> bool {
    REQUIRED_FILES.iter().all(|name| dir.join(name).is_file())
}

/// 返回候选列表中第一个三件套齐全的目录（绝对化后返回）。
///
/// 形参 `candidates`：候选目录。
fn first_valid_native_dir(candidates: &[PathBuf]) -> Option<PathBuf> {
    candidates
        .iter()
        .find(|candidate| has_required_files(candidate))
        .map(|candidate| absolute_normalized(candidate))
}

/// 转为绝对路径（Windows 下等价于 `GetFullPathNameW` 的规范化）；失败时保留原路径。
///
/// 形参 `path`：待处理路径。
fn absolute_normalized(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// 把 WindowsApps 来源复制到可写目录；其他来源原样返回。
///
/// 目标文件与来源大小一致视为已复制并跳过；大小变化（组件升级）会覆盖。
/// 创建目录或复制失败时返回 `None` 并记录告警。
///
/// 形参 `data_dir`：数据根目录，复制目标为 `{data_dir}/oneocr/{runtime_name}`；
/// 形参 `runtime_name`：变体目录名（`SnippingTool`/`Photos`），使用变体名而非来源目录名，
/// 保证 Photos 的主 Appx 布局（安装根目录，目录名形如 `Microsoft.Windows.Photos_<版本>_x64__...`）
/// 也落到 `{data_dir}/oneocr/Photos`：下次启动命中分发目录快路径，升级只覆盖同一目录；
/// 形参 `source`：已命中的原生目录。
fn accessible_native_dir(data_dir: &Path, runtime_name: &str, source: &Path) -> Option<PathBuf> {
    let source_lower = source.to_string_lossy().to_ascii_lowercase();
    if !source_lower.contains("windowsapps") {
        return Some(source.to_path_buf());
    }
    let target_dir = absolute_normalized(&data_dir.join("oneocr").join(runtime_name));
    if let Err(error) = std::fs::create_dir_all(&target_dir) {
        warn!(directory = %target_dir.display(), %error, "创建 OneOCR 可写目录失败");
        return None;
    }
    for file_name in REQUIRED_FILES {
        let source_file = source.join(file_name);
        let target_file = target_dir.join(file_name);
        if same_file_size(&source_file, &target_file) {
            continue;
        }
        if let Err(error) = std::fs::copy(&source_file, &target_file) {
            warn!(
                source = %source_file.display(),
                target = %target_file.display(),
                %error,
                "复制 OneOCR 原生文件失败"
            );
            return None;
        }
        debug!(
            source = %source_file.display(),
            target = %target_file.display(),
            "已复制 OneOCR 原生文件"
        );
    }
    Some(target_dir)
}

/// 判断目标文件已存在且与来源大小一致。
///
/// 形参 `source`：来源文件；
/// 形参 `target`：目标文件。
fn same_file_size(source: &Path, target: &Path) -> bool {
    match (std::fs::metadata(source), std::fs::metadata(target)) {
        (Ok(source), Ok(target)) => target.is_file() && source.len() == target.len(),
        _ => false,
    }
}

/// 枚举 `C:\Program Files\WindowsApps` 中包名匹配的目录，按名称倒序生成候选。
///
/// 普通用户通常无列目录权限，读取失败时返回空列表（Appx 查询已覆盖可访问场景）；
/// 同包多版本时目录名倒序即新版本在前。
///
/// 形参 `tier`：模型档位；
/// 形参 `package_pattern`：包名通配符（如 `*ScreenSketch*`）。
fn windows_apps_candidates(tier: ModelTier, package_pattern: &str) -> Vec<PathBuf> {
    let fragment = package_pattern.trim_matches('*');
    let entries = match std::fs::read_dir(Path::new(WINDOWS_APPS_DIR)) {
        Ok(entries) => entries,
        Err(error) => {
            debug!(directory = WINDOWS_APPS_DIR, %error, "枚举 WindowsApps 目录失败");
            return Vec::new();
        }
    };
    let mut packages: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(OsStr::to_str)
                .is_some_and(|name| name.contains(fragment))
        })
        .collect();
    packages.sort_by(|left, right| right.file_name().cmp(&left.file_name()));
    packages
        .into_iter()
        .flat_map(|package| install_candidates(tier, &package))
        .collect()
}

/// 查询并缓存指定包名通配符的 Appx 安装目录，避免每次可用性检查都启动 PowerShell。
///
/// 查询结果无条件缓存到进程结束（包括空列表，与源实现 `computeIfAbsent` 一致）：
/// 组件缺失时不再每次识别都启动最长 10 秒的 PowerShell 探测，但组件安装完成后
/// 需要重启应用才能探测到。
///
/// 形参 `package_pattern`：Appx 包名通配符。
fn appx_install_locations(package_pattern: &str) -> Vec<PathBuf> {
    static CACHE: OnceLock<Mutex<HashMap<String, Vec<PathBuf>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    cached_appx_locations(cache, package_pattern, query_appx_install_locations)
}

/// 读取或填充 Appx 安装目录缓存，无条件缓存查询结果（包括空列表）。
///
/// 空结果缓存到进程结束（与源实现 `computeIfAbsent` 语义一致），组件安装后需重启才能探测到；
/// 缓存命中时不再执行 `query`。
///
/// 形参 `cache`：包名通配符到安装目录列表的缓存；
/// 形参 `package_pattern`：Appx 包名通配符；
/// 形参 `query`：缓存未命中时执行的安装目录查询。
fn cached_appx_locations(
    cache: &Mutex<HashMap<String, Vec<PathBuf>>>,
    package_pattern: &str,
    query: impl FnOnce(&str) -> Vec<PathBuf>,
) -> Vec<PathBuf> {
    let cached = lock_unpoisoned(cache).get(package_pattern).cloned();
    if let Some(locations) = cached {
        return locations;
    }
    let locations = query(package_pattern);
    lock_unpoisoned(cache).insert(package_pattern.to_owned(), locations.clone());
    locations
}

/// 通过 PowerShell 查询应用安装目录；失败或超时返回空列表。
///
/// 形参 `package_pattern`：Appx 包名通配符。
fn query_appx_install_locations(package_pattern: &str) -> Vec<PathBuf> {
    let command = format!("(Get-AppxPackage {package_pattern}).InstallLocation");
    let mut child = match Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &command])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            debug!(%package_pattern, %error, "查询 Windows 应用安装目录失败");
            return Vec::new();
        }
    };

    // stdout/stderr 各自读取，避免任一管道写满导致子进程阻塞。
    let stdout_reader = child
        .stdout
        .take()
        .map(|pipe| std::thread::spawn(move || read_pipe_lines(pipe)));
    let stderr_reader = child
        .stderr
        .take()
        .map(|pipe| std::thread::spawn(move || read_pipe_lines(pipe)));

    let deadline = Instant::now() + APPX_QUERY_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() >= deadline => {
                debug!(%package_pattern, "查询 Windows 应用安装目录超时");
                let _ = child.kill();
                let _ = child.wait();
                // 放弃读取线程：kill 后管道关闭，线程自然结束并由进程回收。
                return Vec::new();
            }
            Ok(None) => std::thread::sleep(APPX_QUERY_POLL),
            Err(error) => {
                debug!(%package_pattern, %error, "等待 Windows 应用安装目录查询失败");
                let _ = child.kill();
                let _ = child.wait();
                return Vec::new();
            }
        }
    }

    // stderr 合并后按「目录是否存在」过滤，PowerShell 报错文本不会被当作路径。
    let mut lines = join_reader(stdout_reader);
    lines.extend(join_reader(stderr_reader));
    lines
        .into_iter()
        .map(|line| line.trim().to_owned())
        .filter(|line| !line.is_empty())
        .filter(|line| Path::new(line).is_dir())
        .map(PathBuf::from)
        .collect()
}

/// 读取子进程输出管道并按行解码为字符串。
///
/// 按字节切分后逐行 `from_utf8_lossy`：Windows PowerShell 在中文控制台（GBK/OEM 代码页）
/// 下可能输出非法 UTF-8，逐行替换可避免 `lines()` 因解码错误整体丢弃；读取失败返回空列表。
///
/// 形参 `stream`：子进程的 stdout 或 stderr 管道。
fn read_pipe_lines(mut stream: impl Read) -> Vec<String> {
    let mut bytes = Vec::new();
    if stream.read_to_end(&mut bytes).is_err() {
        return Vec::new();
    }
    bytes
        .split(|byte| *byte == b'\n')
        .map(|line| {
            String::from_utf8_lossy(line)
                .trim_end_matches('\r')
                .to_owned()
        })
        .collect()
}

/// 等待读取线程结束并返回其收集的行；线程 panic 时返回空列表。
///
/// 形参 `reader`：管道读取线程句柄。
fn join_reader(reader: Option<std::thread::JoinHandle<Vec<String>>>) -> Vec<String> {
    reader
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default()
}

/// 转为 RGBA8 并把 alpha 统一置为不透明（源实现会丢弃完全透明像素）。
///
/// 形参 `image`：已解码图像。
fn opaque_rgba8(image: &DynamicImage) -> RgbaImage {
    let mut rgba = image.to_rgba8();
    if image.color().has_alpha() {
        for pixel in rgba.pixels_mut() {
            pixel[3] = 255;
        }
    }
    rgba
}

/// 单行映射输入：与 vendor 行类型解耦，便于纯函数单测。
#[derive(Debug, Clone, PartialEq)]
struct LineSample {
    /// 行文本。
    text: String,
    /// 四个角点坐标（左上、右上、右下、左下）。
    corners: [(f32, f32); 4],
    /// 词置信度；`None` 表示未请求词级明细。
    word_confidences: Option<Vec<f32>>,
}

/// 把 OneOCR 结果行映射为共享文本块。
///
/// 形参 `result`：oneocr-rs 识别结果。
fn blocks_from_result(result: &OcrResult) -> Vec<OcrTextBlock> {
    let samples: Vec<LineSample> = result
        .lines
        .iter()
        .map(|line| {
            let bbox = line.bounding_box;
            LineSample {
                text: line.text.clone(),
                corners: [
                    (bbox.top_left.x, bbox.top_left.y),
                    (bbox.top_right.x, bbox.top_right.y),
                    (bbox.bottom_right.x, bbox.bottom_right.y),
                    (bbox.bottom_left.x, bbox.bottom_left.y),
                ],
                word_confidences: line
                    .words
                    .as_ref()
                    .map(|words| words.iter().map(|word| word.confidence).collect()),
            }
        })
        .collect();
    blocks_from_samples(&samples)
}

/// 把行样本映射为共享文本块：过滤 Java 空白行，四边形压平后四舍五入，置信度取词均值。
///
/// 形参 `samples`：按引擎返回顺序排列的行样本。
fn blocks_from_samples(samples: &[LineSample]) -> Vec<OcrTextBlock> {
    samples
        .iter()
        .filter(|sample| !java_is_blank(&sample.text))
        .map(|sample| {
            let (x, y, width, height) = axis_aligned_rounded(&sample.corners);
            OcrTextBlock {
                text: sample.text.clone(),
                x,
                y,
                width,
                height,
                confidence: average_confidence(sample.word_confidences.as_deref()),
            }
        })
        .collect()
}

/// 四边形四角压平为轴对齐矩形，并按四舍五入取整。
///
/// 形参 `corners`：四个角点坐标。
fn axis_aligned_rounded(corners: &[(f32, f32); 4]) -> (i32, i32, i32, i32) {
    let xs = corners.map(|(x, _)| x);
    let ys = corners.map(|(_, y)| y);
    let min_x = xs.iter().copied().fold(f32::INFINITY, f32::min);
    let max_x = xs.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let min_y = ys.iter().copied().fold(f32::INFINITY, f32::min);
    let max_y = ys.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    (
        min_x.round() as i32,
        min_y.round() as i32,
        (max_x - min_x).round() as i32,
        (max_y - min_y).round() as i32,
    )
}

/// 词置信度均值；无词级明细或词列表为空时为 0。
///
/// 形参 `confidences`：词置信度列表。
fn average_confidence(confidences: Option<&[f32]>) -> f32 {
    match confidences.filter(|values| !values.is_empty()) {
        Some(values) => values.iter().sum::<f32>() / values.len() as f32,
        None => 0.0,
    }
}

/// 池内引擎句柄：屏蔽 oneocr-rs 结果类型，便于单测注入替身。
trait OneOcrHandle: Send + Sync {
    /// 识别图像中的文本行。
    ///
    /// 形参 `image`：已解码图像。
    fn recognize(&self, image: &DynamicImage) -> Result<Vec<OcrTextBlock>, AppError>;
}

/// 池内独占引擎：vendor 引擎的 `run(&self)` 与选项设置会改写原生 pipeline 状态，
/// 且未承诺 `Sync`；以互斥量包出串行访问，使句柄满足池要求的 `Send + Sync`。
///
/// 池借用租约已保证同一实例仅一个线程使用，互斥量只用于让编译器认可 `Sync`，
/// 正常路径不产生实际争用。
struct PooledEngine {
    /// 受互斥保护的原生引擎。
    engine: Mutex<OcrEngine>,
}

impl OneOcrHandle for PooledEngine {
    /// 以 RGBA 缓冲调用 OneOCR，并映射为共享文本块。
    ///
    /// 形参 `image`：已解码图像。
    fn recognize(&self, image: &DynamicImage) -> Result<Vec<OcrTextBlock>, AppError> {
        let engine = lock_unpoisoned(&self.engine);
        let result = engine
            .run(ImageInput::Buffer(opaque_rgba8(image)))
            .map_err(|error| AppError::internal(format!("OneOCR 识别失败: {error}")))?;
        Ok(blocks_from_result(&result))
    }
}

/// 引擎构造工厂：原生目录 → 可借用引擎。
type EngineFactory = dyn Fn(&Path) -> Result<Arc<dyn OneOcrHandle>, AppError> + Send + Sync;

/// 按生产配置构造 OneOCR 引擎：最大行数 1000、默认缩放分辨率、包含词级明细。
///
/// 形参 `native_dir`：已定位的 OneOCR 原生目录。
fn create_engine(native_dir: &Path) -> Result<Arc<dyn OneOcrHandle>, AppError> {
    let options = OcrOptions {
        max_recognition_line_count: MAX_RECOGNITION_LINE_COUNT,
        include_word_level_details: true,
        ..OcrOptions::default()
    };
    OcrEngine::new_at(native_dir, options)
        .map(|engine| {
            Arc::new(PooledEngine {
                engine: Mutex::new(engine),
            }) as Arc<dyn OneOcrHandle>
        })
        .map_err(|error| AppError::internal(format!("OneOCR 引擎创建失败: {error}")))
}

/// 池借用失败原因。
#[derive(Debug)]
enum AcquireError {
    /// 池已随失效或配置切换下线。
    Retired,
    /// 引擎构建失败（原生目录、模型或原生库加载失败）。
    Build(AppError),
}

/// 惰性 OneOCR 引擎池：容量 1，首次借用时才构造引擎，支持整池下线。
struct EnginePool {
    /// OneOCR 原生目录（仅工厂使用）。
    native_dir: PathBuf,
    /// 引擎构造工厂。
    factory: Arc<EngineFactory>,
    /// 空闲引擎、构建中标记与下线标志。
    state: Mutex<PoolState>,
    /// 空闲引擎归还/池下线时唤醒等待者。
    available: Condvar,
}

/// 引擎池可变状态。
struct PoolState {
    /// 空闲引擎槽位；容量为 1，`None` 表示引擎尚未创建或正被借出。
    engine: Option<Arc<dyn OneOcrHandle>>,
    /// 是否已成功创建过引擎：为 true 且 `engine` 为空表示引擎正被借出，必须等待归还，
    /// 不能再次构造；为 false 才允许在锁外构造首个引擎。
    created: bool,
    /// 是否已有线程在锁外构造引擎，避免并发重复加载模型。
    creating: bool,
    /// 是否已下线：true 后拒绝新借用，归还的实例立即销毁。
    retired: bool,
}

impl EnginePool {
    /// 创建空的惰性引擎池；此时不加载原生文件与模型。
    ///
    /// 形参 `native_dir`：OneOCR 原生目录（仅工厂使用）；
    /// 形参 `factory`：引擎构造工厂。
    fn new(native_dir: &Path, factory: Arc<EngineFactory>) -> Arc<Self> {
        Arc::new(Self {
            native_dir: native_dir.to_path_buf(),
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
                // 引擎构造可能耗时数百毫秒：在锁外执行，避免阻塞其他线程感知下线。
                let built = (self.factory)(&self.native_dir);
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
    fn release(&self, engine: Arc<dyn OneOcrHandle>) {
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
    engine: Arc<dyn OneOcrHandle>,
}

impl Deref for EngineLease {
    type Target = dyn OneOcrHandle;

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

/// OneOCR 引擎池：按变体惰性构建、失效整池下线，识别时借用实例独占使用。
pub struct OneOcrPool {
    /// 数据根目录（原生文件位于其下 `oneocr`）。
    data_dir: PathBuf,
    /// 引擎构造工厂。
    factory: Arc<EngineFactory>,
    /// 按变体目录名缓存的引擎池（`SnippingTool`/`Photos`，与档位一一对应）。
    pools: Mutex<HashMap<&'static str, Arc<EnginePool>>>,
}

impl OneOcrPool {
    /// 构造引擎池管理器，首次识别或预热时才加载原生文件与模型。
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
            pools: Mutex::new(HashMap::new()),
        }
    }

    /// 返回固定引擎池大小。
    pub fn pool_size() -> usize {
        POOL_SIZE
    }

    /// 返回档位对应的 OneOCR 原生目录名；非 OneOCR 档位返回 `None`。
    ///
    /// 形参 `tier`：模型档位。
    pub fn variant_dir_name(tier: ModelTier) -> Option<&'static str> {
        tier.oneocr_dir_name()
    }

    /// 获取（必要时构建）指定档位的引擎池。
    ///
    /// 目录发现可能启动 PowerShell 或复制原生文件，引擎构造需加载模型，二者都在池表锁外执行；
    /// 构建完成后再次检查池表，并发构建的落败方直接释放自己构建的池。
    ///
    /// 形参 `tier`：OneOCR 档位。
    fn pool_for(&self, tier: ModelTier) -> Result<Arc<EnginePool>, AppError> {
        let dir_name = tier.oneocr_dir_name().ok_or_else(|| {
            AppError::internal(format!("OneOCR 不支持的模型档位: {}", tier.as_key()))
        })?;
        let current = lock_unpoisoned(&self.pools).get(dir_name).map(Arc::clone);
        if let Some(pool) = current {
            return Ok(pool);
        }
        let native_dir = find_native_dir(&self.data_dir, tier).ok_or_else(|| {
            AppError::internal(format!(
                "未找到 {dir_name} 的 OneOCR 原生文件，需要 oneocr.dll、oneocr.onemodel、onnxruntime.dll"
            ))
        })?;
        let created = EnginePool::new(&native_dir, Arc::clone(&self.factory));
        let mut pools = lock_unpoisoned(&self.pools);
        if let Some(existing) = pools.get(dir_name) {
            let existing = Arc::clone(existing);
            drop(pools);
            return Ok(existing);
        }
        pools.insert(dir_name, Arc::clone(&created));
        drop(pools);
        Ok(created)
    }

    /// 借用一个引擎；命中刚下线的旧池时重取当前池重试一次。
    ///
    /// 形参 `tier`：OneOCR 档位。
    fn acquire(&self, tier: ModelTier) -> Result<EngineLease, AppError> {
        match self.pool_for(tier)?.acquire() {
            Ok(lease) => Ok(lease),
            Err(AcquireError::Retired) => {
                self.pool_for(tier)?.acquire().map_err(|error| match error {
                    AcquireError::Retired => {
                        AppError::internal("OneOCR 引擎池反复下线，本次识别失败")
                    }
                    AcquireError::Build(error) => error,
                })
            }
            Err(AcquireError::Build(error)) => Err(error),
        }
    }

    /// 预热指定档位的引擎池：创建唯一引擎实例（不额外执行识别，白图识别由管线统一执行）。
    ///
    /// 形参 `tier`：OneOCR 档位。
    pub fn warm_up(&self, tier: ModelTier) -> Result<(), AppError> {
        self.acquire(tier).map(|_| ())
    }

    /// 读盘解码后识别，`image::open` 支持中文路径。
    ///
    /// 形参 `path`：待识别图片路径；
    /// 形参 `tier`：OneOCR 档位。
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
    /// 形参 `tier`：OneOCR 档位。
    pub fn recognize_image(
        &self,
        image: &DynamicImage,
        tier: ModelTier,
    ) -> Result<Vec<OcrTextBlock>, AppError> {
        self.acquire(tier)?.recognize(image)
    }

    /// 判断指定档位的 OneOCR 原生组件是否可用（含 Appx 安装目录回退）。
    ///
    /// 形参 `tier`：OneOCR 档位。
    pub fn is_available(&self, tier: ModelTier) -> bool {
        find_native_dir(&self.data_dir, tier).is_some()
    }

    /// 销毁全部引擎池：空闲实例立即释放，借出实例在归还时释放。
    pub fn invalidate(&self) {
        let pools: Vec<Arc<EnginePool>> = {
            let mut current = lock_unpoisoned(&self.pools);
            std::mem::take(&mut *current).into_values().collect()
        };
        // 引擎析构可能耗时，放到池表锁外执行。
        for pool in pools {
            pool.retire();
        }
    }
}

impl OcrEngineBackend for OneOcrPool {
    /// 委托到固有文件识别入口。
    ///
    /// 形参 `path`：待识别图片路径；
    /// 形参 `tier`：模型档位。
    fn recognize_file(&self, path: &Path, tier: ModelTier) -> Result<Vec<OcrTextBlock>, AppError> {
        OneOcrPool::recognize_file(self, path, tier)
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
        OneOcrPool::recognize_image(self, image, tier)
    }

    /// 判断指定档位的 OneOCR 原生组件是否可用。
    ///
    /// 形参 `tier`：模型档位。
    fn is_available(&self, tier: ModelTier) -> bool {
        OneOcrPool::is_available(self, tier)
    }

    /// 委托到固有能力失效入口。
    fn invalidate(&self) {
        OneOcrPool::invalidate(self);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{
        AcquireError, EngineFactory, EnginePool, LineSample, MAX_RECOGNITION_LINE_COUNT,
        OneOcrHandle, OneOcrPool, absolute_normalized, accessible_native_dir, average_confidence,
        blocks_from_samples, cached_appx_locations, find_native_dir, first_valid_native_dir,
        has_required_files, install_candidates, opaque_rgba8, package_pattern,
    };
    use image::{DynamicImage, Rgb, RgbImage, Rgba, RgbaImage};
    use ol_core::error::AppError;
    use ol_core::model::ModelTier;
    use ol_core::rule::block::OcrTextBlock;
    use oneocr_rs::{ImageInput, OcrEngine, OcrOptions};
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    /// 测试引擎：返回固定文本行，析构时计数。
    struct FakeHandle {
        /// 识别返回的文本块。
        blocks: Vec<OcrTextBlock>,
        /// 析构计数。
        dropped: Arc<AtomicUsize>,
    }

    impl OneOcrHandle for FakeHandle {
        /// 返回预设文本块。
        ///
        /// 形参 `_image`：未使用的输入图像。
        fn recognize(&self, _image: &DynamicImage) -> Result<Vec<OcrTextBlock>, AppError> {
            Ok(self.blocks.clone())
        }
    }

    impl Drop for FakeHandle {
        fn drop(&mut self) {
            self.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// 创建独占临时目录。
    fn temp_dir(tag: &str) -> PathBuf {
        static SEQUENCE: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ol-oneocr-{tag}-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        dir
    }

    /// 写入 OneOCR 三件套空文件。
    fn write_native_files(dir: &Path) {
        std::fs::create_dir_all(dir).expect("创建原生目录");
        for name in super::REQUIRED_FILES {
            std::fs::write(dir.join(name), []).expect("写原生文件");
        }
    }

    /// 构造返回空文本块的替身工厂，并返回构造/析构计数器。
    fn fake_factory() -> (Arc<EngineFactory>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let created = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicUsize::new(0));
        let factory: Arc<EngineFactory> = {
            let created = Arc::clone(&created);
            let dropped = Arc::clone(&dropped);
            Arc::new(move |_native_dir: &Path| {
                created.fetch_add(1, Ordering::SeqCst);
                Ok(Arc::new(FakeHandle {
                    blocks: Vec::new(),
                    dropped: Arc::clone(&dropped),
                }) as Arc<dyn OneOcrHandle>)
            })
        };
        (factory, created, dropped)
    }

    #[test]
    fn should_map_oneocr_lines_to_blocks() {
        let samples = vec![
            LineSample {
                text: "第一行".to_owned(),
                corners: [(10.4, 20.6), (40.6, 20.4), (40.2, 60.6), (10.5, 60.4)],
                word_confidences: Some(vec![0.8, 0.9]),
            },
            LineSample {
                text: " \u{3000}\t".to_owned(),
                corners: [(0.0, 0.0); 4],
                word_confidences: None,
            },
            LineSample {
                text: "\u{00A0}".to_owned(),
                corners: [(1.5, 2.5), (5.0, 2.5), (5.0, 7.0), (1.5, 7.0)],
                word_confidences: Some(Vec::new()),
            },
        ];
        let blocks = blocks_from_samples(&samples);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].text, "第一行");
        // 四角压平取最小/最大外接矩形后四舍五入：x=10、y=20、宽 30.2→30、高 40.2→40。
        assert_eq!(
            (blocks[0].x, blocks[0].y, blocks[0].width, blocks[0].height),
            (10, 20, 30, 40)
        );
        assert!(
            (blocks[0].confidence - 0.85).abs() < 1e-6,
            "{}",
            blocks[0].confidence
        );
        // NBSP 不属于 Java 空白，原样保留；空词列表按 0 置信度处理。
        assert_eq!(blocks[1].text, "\u{00A0}");
        // 半值四舍五入：1.5→2、2.5→3、3.5→4、4.5→5。
        assert_eq!(
            (blocks[1].x, blocks[1].y, blocks[1].width, blocks[1].height),
            (2, 3, 4, 5)
        );
        assert_eq!(blocks[1].confidence, 0.0);
        assert_eq!(average_confidence(None), 0.0);
    }

    #[test]
    fn should_force_opaque_alpha_for_transparent_images() {
        let mut image = RgbaImage::from_pixel(2, 2, Rgba([10, 20, 30, 0]));
        image.put_pixel(0, 0, Rgba([1, 2, 3, 128]));
        let rgba = opaque_rgba8(&DynamicImage::ImageRgba8(image));
        assert!(rgba.pixels().all(|pixel| pixel[3] == 255));
        assert_eq!(rgba.get_pixel(0, 0).0[..3], [1, 2, 3]);

        let rgb = DynamicImage::ImageRgb8(RgbImage::from_pixel(1, 1, Rgb([5, 6, 7])));
        let rgba = opaque_rgba8(&rgb);
        assert_eq!(rgba.get_pixel(0, 0).0[..3], [5, 6, 7]);
        assert_eq!(rgba.get_pixel(0, 0).0[3], 255);
    }

    #[test]
    fn should_resolve_variant_directories_and_appx_candidates() {
        let data_dir = temp_dir("variants");
        assert_eq!(
            OneOcrPool::variant_dir_name(ModelTier::SnippingTool),
            Some("SnippingTool")
        );
        assert_eq!(
            OneOcrPool::variant_dir_name(ModelTier::Photos),
            Some("Photos")
        );
        for tier in [ModelTier::V6Tiny, ModelTier::V6Small, ModelTier::V6Medium] {
            assert_eq!(OneOcrPool::variant_dir_name(tier), None);
            assert!(find_native_dir(&data_dir, tier).is_none());
        }
        assert_eq!(
            package_pattern(ModelTier::SnippingTool),
            Some("*ScreenSketch*")
        );
        assert_eq!(
            package_pattern(ModelTier::Photos),
            Some("*Microsoft.Windows.Photos*")
        );
        assert_eq!(package_pattern(ModelTier::V6Small), None);

        let install = PathBuf::from(
            r"C:\Program Files\WindowsApps\Microsoft.ScreenSketch_11.0.0.0_x64__8wekyb3d8bbwe",
        );
        assert_eq!(
            install_candidates(ModelTier::SnippingTool, &install),
            vec![install.join("SnippingTool"), install.clone()]
        );
        assert_eq!(
            install_candidates(ModelTier::Photos, &install),
            vec![install.clone(), install.join("Photos")]
        );
        assert!(install_candidates(ModelTier::V6Small, &install).is_empty());

        assert!(first_valid_native_dir(&[data_dir.join("missing")]).is_none());
        let packaged = data_dir.join("oneocr").join("SnippingTool");
        assert!(!has_required_files(&packaged));
        write_native_files(&packaged);
        assert!(has_required_files(&packaged));
        assert_eq!(
            first_valid_native_dir(&[data_dir.join("missing"), packaged.clone()]),
            Some(packaged.clone())
        );
        // 分发目录三件套齐全时直接命中，不触发 Appx 查询。
        assert_eq!(
            find_native_dir(&data_dir, ModelTier::SnippingTool),
            Some(packaged)
        );

        std::fs::remove_dir_all(&data_dir).expect("清理临时目录");
    }

    #[test]
    fn should_cache_empty_appx_locations() {
        let cache = Mutex::new(HashMap::new());
        let mut calls = 0;
        let first = cached_appx_locations(&cache, "Pkg", |_| {
            calls += 1;
            Vec::new()
        });
        let second = cached_appx_locations(&cache, "Pkg", |_| {
            calls += 1;
            vec![PathBuf::from("ignored")]
        });
        assert!(first.is_empty());
        assert!(second.is_empty());
        assert_eq!(calls, 1, "空结果也必须缓存");
    }

    #[test]
    fn should_copy_windows_apps_source_and_skip_same_size() {
        let data_dir = temp_dir("copy");
        let source = data_dir
            .join("windowsapps")
            .join("Microsoft.ScreenSketch_pkg")
            .join("SnippingTool");
        std::fs::create_dir_all(&source).expect("创建来源目录");
        std::fs::write(source.join("oneocr.dll"), b"dll").expect("写 dll");
        std::fs::write(source.join("oneocr.onemodel"), b"model").expect("写 model");
        std::fs::write(source.join("onnxruntime.dll"), b"onnx").expect("写 onnx");

        let target = accessible_native_dir(&data_dir, "SnippingTool", &source).expect("复制成功");
        assert_eq!(target, data_dir.join("oneocr").join("SnippingTool"));
        assert_eq!(
            std::fs::read(target.join("oneocr.dll")).expect("读目标 dll"),
            b"dll"
        );

        // 同大小视为已复制：改写目标同大小内容后再次复制应保持目标不变。
        std::fs::write(target.join("oneocr.dll"), b"zzz").expect("改写目标 dll");
        accessible_native_dir(&data_dir, "SnippingTool", &source).expect("再次复制");
        assert_eq!(
            std::fs::read(target.join("oneocr.dll")).expect("读目标 dll"),
            b"zzz"
        );

        // 大小变化（组件升级）触发覆盖。
        std::fs::write(source.join("oneocr.dll"), b"longer dll").expect("写新 dll");
        accessible_native_dir(&data_dir, "SnippingTool", &source).expect("覆盖复制");
        assert_eq!(
            std::fs::read(target.join("oneocr.dll")).expect("读目标 dll"),
            b"longer dll"
        );

        // Photos 主 Appx 布局为安装根目录：复制目标必须使用变体目录名，
        // 使下次启动命中 `{data_dir}/oneocr/Photos` 快路径。
        let photos_root = data_dir
            .join("windowsapps")
            .join("Microsoft.Windows.Photos_2026.1.0.0_x64__8wekyb3d8bbwe");
        write_native_files(&photos_root);
        let photos_target =
            accessible_native_dir(&data_dir, "Photos", &photos_root).expect("Photos 复制成功");
        assert_eq!(photos_target, data_dir.join("oneocr").join("Photos"));
        assert!(photos_target.join("oneocr.dll").is_file());
        assert_eq!(
            find_native_dir(&data_dir, ModelTier::Photos),
            Some(photos_target.clone())
        );

        // 非 WindowsApps 来源原样返回。
        let plain = data_dir.join("plain");
        write_native_files(&plain);
        assert_eq!(
            accessible_native_dir(&data_dir, "SnippingTool", &plain),
            Some(plain)
        );

        std::fs::remove_dir_all(&data_dir).expect("清理临时目录");
    }

    #[test]
    fn should_pool_borrow_retire_and_recreate() {
        let data_dir = temp_dir("pool");
        write_native_files(&data_dir.join("oneocr").join("SnippingTool"));
        write_native_files(&data_dir.join("oneocr").join("Photos"));
        let (factory, created, dropped) = fake_factory();
        let pool = OneOcrPool::with_factory(data_dir.clone(), Arc::clone(&factory));

        pool.warm_up(ModelTier::SnippingTool)
            .expect("构建 SnippingTool 池");
        // 惰性容量 1：预热只创建唯一引擎实例。
        assert_eq!(created.load(Ordering::SeqCst), 1);
        // 同档位复用，不重建。
        pool.warm_up(ModelTier::SnippingTool)
            .expect("复用 SnippingTool 池");
        assert_eq!(created.load(Ordering::SeqCst), 1);

        // 连续借用多次：租约归还后同一引擎可再次借出。
        let image = DynamicImage::new_rgba8(4, 4);
        for _ in 0..6 {
            let blocks = pool
                .recognize_image(&image, ModelTier::SnippingTool)
                .expect("替身识别");
            assert!(blocks.is_empty());
        }
        assert_eq!(created.load(Ordering::SeqCst), 1);
        assert!(pool.is_available(ModelTier::SnippingTool));
        assert!(!pool.is_available(ModelTier::V6Small));

        pool.invalidate();
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        pool.warm_up(ModelTier::SnippingTool).expect("失效后重建");
        assert_eq!(created.load(Ordering::SeqCst), 2);

        // 不同变体各自建池，互不复用。
        pool.warm_up(ModelTier::Photos).expect("构建 Photos 池");
        assert_eq!(created.load(Ordering::SeqCst), 3);

        // 惰性建池：构造池时不加载引擎，首次借用才创建；借出中的实例在池下线后归还时销毁。
        let direct = EnginePool::new(
            &data_dir.join("oneocr").join("SnippingTool"),
            Arc::clone(&factory),
        );
        assert_eq!(created.load(Ordering::SeqCst), 3);
        let first = direct.acquire().expect("借用 1");
        assert_eq!(created.load(Ordering::SeqCst), 4);
        drop(first);
        let second = direct.acquire().expect("归还后可再借同一实例");
        assert_eq!(created.load(Ordering::SeqCst), 4);
        direct.retire();
        // 引擎已借出：归还时销毁。
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        assert!(matches!(direct.acquire(), Err(AcquireError::Retired)));
        drop(second);
        assert_eq!(dropped.load(Ordering::SeqCst), 2);

        pool.invalidate();
        assert_eq!(dropped.load(Ordering::SeqCst), 4);

        std::fs::remove_dir_all(&data_dir).expect("清理临时目录");
    }

    #[test]
    fn should_share_single_lazy_engine_between_concurrent_borrowers() {
        let factory = {
            let created = Arc::new(AtomicUsize::new(0));
            let counter = Arc::clone(&created);
            let factory: Arc<EngineFactory> = Arc::new(move |_native_dir: &Path| {
                // 模拟原生引擎加载耗时，让并发借用真正排队等待构建完成。
                std::thread::sleep(std::time::Duration::from_millis(30));
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(Arc::new(FakeHandle {
                    blocks: Vec::new(),
                    dropped: Arc::new(AtomicUsize::new(0)),
                }) as Arc<dyn OneOcrHandle>)
            });
            (factory, created)
        };
        let (factory, created) = factory;
        let pool = EnginePool::new(
            &temp_dir("concurrent").join("oneocr").join("SnippingTool"),
            factory,
        );
        std::thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| {
                    let lease = pool.acquire().expect("借用应成功");
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    drop(lease);
                });
            }
        });
        // 3 个并发借用者共享同一个惰性创建的引擎，不会重复加载模型。
        assert_eq!(created.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn should_wait_for_leased_lazy_engine_instead_of_building_another() {
        let (factory, created, _dropped) = fake_factory();
        let pool = EnginePool::new(
            &temp_dir("leased").join("oneocr").join("SnippingTool"),
            factory,
        );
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
    #[ignore = "需要本机 Windows 11 SnippingTool/Photos 的 OneOCR 原生文件"]
    fn should_load_oneocr_dll_and_model_from_absolute_variant_dir() {
        let explicit = std::env::var_os("OL_ONEOCR_DIR")
            .or_else(|| std::env::var_os("OL_ONEOCR_DATA_DIR"))
            .map(|value| absolute_normalized(Path::new(&value)));
        let data_dir = explicit
            .clone()
            .unwrap_or_else(|| PathBuf::from("E:/projects/opti-label/data"));
        let Some(native_dir) = find_native_dir(&data_dir, ModelTier::SnippingTool) else {
            // 显式指定数据目录却找不到原生文件时判失败，避免环境配置错误被静默跳过。
            assert!(
                explicit.is_none(),
                "OL_ONEOCR_DIR/OL_ONEOCR_DATA_DIR 下未找到 OneOCR 三件套: {}",
                data_dir.display()
            );
            eprintln!("跳过：未找到 OneOCR 原生文件: {}", data_dir.display());
            return;
        };
        if explicit.is_some() {
            // 显式目录必须自包含：Appx 来源应已复制到该目录下，而不是继续使用系统安装目录。
            assert!(
                native_dir.starts_with(&data_dir),
                "OneOCR 原生目录不在显式数据目录下: {} (data_dir: {})",
                native_dir.display(),
                data_dir.display()
            );
        }

        let options = OcrOptions {
            max_recognition_line_count: MAX_RECOGNITION_LINE_COUNT,
            include_word_level_details: true,
            ..OcrOptions::default()
        };
        let engine = OcrEngine::new_at(&native_dir, options.clone()).expect("加载 OneOCR 引擎");
        assert_eq!(
            engine
                .get_max_recognition_line_count()
                .expect("读取最大行数"),
            1000
        );
        let white =
            DynamicImage::ImageRgba8(RgbaImage::from_pixel(64, 64, Rgba([255, 255, 255, 255])));
        engine
            .run(ImageInput::Buffer(opaque_rgba8(&white)))
            .expect("白图跑通识别管线");

        // 双变体共存：SnippingTool 引擎仍持有时加载 Photos 目录下的同名 DLL。
        if let Some(photos_dir) = find_native_dir(&data_dir, ModelTier::Photos) {
            let photos = OcrEngine::new_at(&photos_dir, options).expect("加载 Photos 变体");
            photos
                .run(ImageInput::Buffer(opaque_rgba8(&white)))
                .expect("Photos 变体识别白图");
            eprintln!("OneOCR Photos 变体共存加载成功: {}", photos_dir.display());
        }

        let pool = OneOcrPool::new(data_dir.clone());
        pool.warm_up(ModelTier::SnippingTool)
            .expect("预热 OneOCR 引擎池");
        let image_path = std::env::var_os("OL_ONEOCR_IMAGE")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from("E:/projects/opti-label/src/test/resources/images/1.jpg")
            });
        if image_path.is_file() {
            let blocks = pool
                .recognize_file(&image_path, ModelTier::SnippingTool)
                .expect("真实引擎识别");
            assert!(!blocks.is_empty(), "真实引擎应识别出文本行");
            eprintln!("OneOCR 识别行数: {}", blocks.len());
        } else {
            eprintln!("跳过真实图片识别：图片不存在 {}", image_path.display());
        }
        pool.invalidate();
    }
}
