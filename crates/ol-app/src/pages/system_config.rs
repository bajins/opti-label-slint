//! 系统配置页：文件夹监控、OCR 引擎、二维码识别、默认打印配置与窗口关闭行为五张卡片。
//!
//! 核心逻辑：纯函数负责归档默认目录推导与跟随规则、监控目录校验与启停结果映射、
//! OCR 引擎档位联动、预检警告文案、目录选择初始目录、关闭行为选项映射与卡片 1
//! 操作串行门；[`SystemConfigPage`] 持有卡片 1 的最近监控目录、监控状态与操作门，
//! 并负责把后台任务结果回填 Slint 全局 `SystemConfigState` 与通知/预检弹窗。
//!
//! 交互约定：卡片 1 无保存按钮，监控目录失焦/浏览、归档开关、归档目录失焦/浏览即
//! 自动保存，卡片 1 的保存与启停操作经 [`OperationGate`] 串行执行，忙碌期间的操作
//! 进入 [`WatchQueue`] 排队（配置保存合并为最新一次、启停逐条保留）；首次配置快照
//! 成功加载前禁用并拦截全部编辑与保存，失败可重试；卡片 2 切换引擎时按新引擎支持集
//! 联动模型档位，切到 OneOCR 引擎或 OneOCR 档位时先在后台检测原生文件可用性，可用才
//! 应用选择并在保存前再次校验；卡片 4 将不在系统列表中的已保存默认
//! 打印机名追加为候选，避免仅改模板保存时误清；卡片 5 的未配置提示仅为占位文本而非
//! 可选项，未选中时不写入也不提供清除路径。所有配置写入、启用数据预检、模板与打印机
//! 读取均在后台任务执行，异步结果用进程级递增令牌丢弃过期结果。

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ol_core::audit;
use ol_core::db::repo_printer_tpl::PrinterTplRepo;
use ol_core::db::{DbError, DbPool};
use ol_core::error::AppError;
use ol_core::javacompat::str::java_is_blank;
use ol_core::model::{CloseAction, ModelTier, OcrEngineType, PrinterTplOption};
use ol_core::service::ocr_label_sup::OcrLabelSupService;
use ol_core::service::ocr_label_tpl::OcrLabelTplService;
use ol_core::service::system_config::SystemConfigService;
use ol_ocr::engine::oneocr;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use tracing::warn;

use crate::app::{AppWindow, ComboItem as SlintComboItem, SystemConfigState};
use crate::context::ConfigServices;
use crate::dialog::MessageSpec;
use crate::page_host::PageController;
use crate::pages::StartupController;
use crate::ports::{FolderWatchPort, PrinterLister};
use crate::shell::{open_message, with_current_page};
use crate::toast::ToastKind;

/// 归档目录默认子目录名。
pub const ARCHIVE_SUBDIR: &str = "ocred_images";
/// 监控停止成功通知文案。
pub const WATCH_STOPPED_TOAST: &str = "监控已停止";
/// 监控启动成功通知文案。
pub const WATCH_STARTED_TOAST: &str = "监控已启动";
/// 监控启动失败通知前缀。
pub const WATCH_START_FAILED_PREFIX: &str = "监控启动失败: ";
/// 监听目录保存成功通知文案。
pub const WATCH_DIR_SAVED_TOAST: &str = "监听目录已保存";
/// 监控目录更新并重启成功通知文案。
pub const WATCH_RESTARTED_TOAST: &str = "监控目录已更新并重启";
/// 监控重启失败通知前缀。
pub const WATCH_RESTART_FAILED_PREFIX: &str = "监控重启失败: ";
/// 监控目录无效警告通知文案。
pub const WATCH_DIR_INVALID_WARNING: &str = "监控目录无效，未保存";
/// OCR 引擎与模型档位保存成功通知文案。
pub const ENGINE_SAVED_TOAST: &str = "OCR 引擎与模型档位已保存";
/// 二维码识别配置保存成功通知文案。
pub const QR_SAVED_TOAST: &str = "二维码识别配置已保存";
/// 默认打印配置保存成功通知文案。
pub const DEFAULT_PRINT_SAVED_TOAST: &str = "默认打印配置已保存";
/// 窗口关闭行为保存成功通知文案。
pub const CLOSE_ACTION_SAVED_TOAST: &str = "窗口关闭行为已保存";
/// 启动监控预检失败弹窗标题。
pub const PRE_WATCH_DIALOG_TITLE: &str = "无法启动监控";
/// 关闭行为未配置时的下拉占位文案。
pub const CLOSE_ACTION_PROMPT: &str = "未设置（每次点 × 询问）";
/// 二维码净化码内容下拉帮助文案。
pub const QR_SANITIZE_HELP: &str =
    "启用后剥离码内容中的控制字符与零宽字符（如 GS1 分隔符，界面显示为方框）；禁用则保留原始内容";
/// 窗口关闭行为下拉帮助文案。
pub const CLOSE_ACTION_HELP: &str =
    "点击标题栏 × 时应用的默认行为，改变后下次点 × 即按新默认执行。";
/// 监控目录选择对话框标题。
pub const WATCH_BROWSE_TITLE: &str = "选择监控文件夹";
/// 归档目录选择对话框标题。
pub const ARCHIVE_BROWSE_TITLE: &str = "选择归档目录";

/// 预检警告前缀：缺失项在空行后以项目符号逐条追加。
const PRECHECK_WARNING_PREFIX: &str =
    "识别所需的基础数据未维护完整,启动后所有图片均会识别失败。请先补全以下数据:\n\n";
/// 预检警告：缺少启用标签模板（尾部带换行，便于连接下一缺失项）。
const PRECHECK_MISSING_TEMPLATE: &str =
    "· 启用的标签模板为空,请先在「智标OCR > 标签模板」维护模板与规则\n";
/// 预检警告：缺少启用供应商（连接无尾随换行）。
const PRECHECK_MISSING_SUP: &str = "· 启用的供应商为空,请先在「智标OCR > 供应商」维护供应商";

/// 配置服务尚未就绪时的统一错误通知文案。
const CONFIG_SERVICES_NOT_READY: &str = "配置服务尚未就绪";

/// 进程级请求令牌序列：跨页面实例唯一，避免重建页面后新旧请求令牌碰撞。
static REQUEST_SEQ: AtomicU64 = AtomicU64::new(0);

/// 分配下一个非零请求令牌。
fn next_request_token() -> u64 {
    REQUEST_SEQ.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
}

/// 计算监控目录对应的默认归档目录：空白监控目录返回 `None`，否则为
/// `监控目录/ocred_images`。
///
/// 形参 `watch_dir`：监控目录路径文本。
pub fn archive_default(watch_dir: &str) -> Option<String> {
    if java_is_blank(watch_dir) {
        return None;
    }
    Some(
        Path::new(watch_dir)
            .join(ARCHIVE_SUBDIR)
            .display()
            .to_string(),
    )
}

/// 在新监控目录生效时同步归档目录输入值：新监控目录空白时保持当前归档不变；
/// 当前归档空白或等于旧默认值时跟随新默认值；用户手动修改过的值保持不变。
///
/// 形参 `new_watch_dir`：新的监控目录文本；
/// 形参 `old_watch_dir`：变更前的监控目录文本；
/// 形参 `current_archive`：当前归档目录输入框文本。
pub fn sync_archive_default(
    new_watch_dir: &str,
    old_watch_dir: &str,
    current_archive: &str,
) -> String {
    if java_is_blank(new_watch_dir) {
        return current_archive.to_owned();
    }
    let follows_default = java_is_blank(current_archive)
        || archive_default(old_watch_dir).as_deref() == Some(current_archive);
    if follows_default {
        archive_default(new_watch_dir).unwrap_or_else(|| current_archive.to_owned())
    } else {
        current_archive.to_owned()
    }
}

/// 判断卡片 1 保存完成时是否回写归档目录输入框。
///
/// 形参 `current_input`：当前界面归档目录输入值；
/// 形参 `snapshot`：发起保存任务时读取的归档目录快照；
///
/// 仅当输入值仍等于发起任务时的快照（用户未在途中修改）才回写同步后的归档目录，
/// 避免异步结果覆盖用户更新的输入。
fn should_write_back_archive(current_input: &str, snapshot: &str) -> bool {
    current_input == snapshot
}

/// 判断监控目录是否有效：非 Java 空白且为实际存在的目录。
///
/// 形参 `dir`：待校验的监控目录文本。
pub fn is_valid_watch_dir(dir: &str) -> bool {
    !java_is_blank(dir) && Path::new(dir).is_dir()
}

/// 校验启动监控前的目录错误：空白返回 `请先填写监控目录`，目录不存在返回
/// `监控目录不存在`，否则返回 `None`。
///
/// 形参 `dir`：待校验的监控目录文本。
pub fn watch_start_error(dir: &str) -> Option<&'static str> {
    if java_is_blank(dir) {
        return Some("请先填写监控目录");
    }
    if !Path::new(dir).is_dir() {
        return Some("监控目录不存在");
    }
    None
}

/// 启动监控的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchStartOutcome {
    /// 目录校验失败，携带可直接提示的错误文案。
    Invalid(&'static str),
    /// 预检未通过，未调用监控端口。
    PrecheckFailed,
    /// 监控端口启动成功。
    Started,
    /// 监控端口启动失败，携带错误消息。
    Failed(String),
}

/// 启动监控：先校验目录，再检查预检结果，最后调用监控端口并映射结果。
///
/// 形参 `port`：文件夹监控端口；
/// 形参 `dir`：监控目录文本；
/// 形参 `precheck_ok`：识别基础数据预检是否通过。
pub fn start_watch(port: &dyn FolderWatchPort, dir: &str, precheck_ok: bool) -> WatchStartOutcome {
    if let Some(error) = watch_start_error(dir) {
        return WatchStartOutcome::Invalid(error);
    }
    if !precheck_ok {
        return WatchStartOutcome::PrecheckFailed;
    }
    match port.start(Path::new(dir)) {
        Ok(()) => WatchStartOutcome::Started,
        Err(error) => WatchStartOutcome::Failed(error.to_string()),
    }
}

/// 监控目录变更（已通过保存前校验）的后续决策结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchDirOutcome {
    /// 监控目录未变化，仅保存归档目录。
    Unchanged,
    /// 新监控目录无效或空白。
    Invalid,
    /// 目录有效且变化，但当前未监控：保存后提示 `监听目录已保存`。
    Saved,
    /// 当前正在监控且预检通过：需要停止后按新目录重启。
    Restarted,
    /// 当前正在监控但预检未通过：需要停止监控且不提示。
    RestartPrecheckFailed,
    /// 重启监控失败，携带错误消息。
    RestartFailed(String),
}

/// 决策监控目录变更后的处理路径：未变化、无效、仅保存、监控中重启或重启预检失败。
///
/// 形参 `saved_watch_dir`：当前已保存的监控目录；
/// 形参 `new_dir`：输入的新监控目录文本；
/// 形参 `watching`：当前是否正在监控；
/// 形参 `precheck_ok`：识别基础数据预检是否通过。
pub fn apply_watch_directory_change(
    saved_watch_dir: Option<&str>,
    new_dir: &str,
    watching: bool,
    precheck_ok: bool,
) -> WatchDirOutcome {
    // 与源一致：已存值为空时任何新值都视为变化，仅在两侧均为同一非空文本时未变化。
    let unchanged = matches!(saved_watch_dir, Some(saved) if saved == new_dir);
    if unchanged {
        return WatchDirOutcome::Unchanged;
    }
    if !is_valid_watch_dir(new_dir) {
        return WatchDirOutcome::Invalid;
    }
    if !watching {
        return WatchDirOutcome::Saved;
    }
    if !precheck_ok {
        return WatchDirOutcome::RestartPrecheckFailed;
    }
    WatchDirOutcome::Restarted
}

/// 构造识别基础数据预检警告文本：模板与供应商均备齐返回 `None`，否则返回带缺失
/// 项项目符号的完整多行警告文案。
///
/// 形参 `has_templates`：是否存在启用的标签模板；
/// 形参 `has_sup`：是否存在启用的供应商。
pub fn ocr_precheck_warning(has_templates: bool, has_sup: bool) -> Option<String> {
    if has_templates && has_sup {
        return None;
    }
    let mut missing = String::new();
    if !has_templates {
        missing.push_str(PRECHECK_MISSING_TEMPLATE);
    }
    if !has_sup {
        missing.push_str(PRECHECK_MISSING_SUP);
    }
    Some(format!("{PRECHECK_WARNING_PREFIX}{missing}"))
}

/// 构造 OCR 引擎不可用错误提示文案。
///
/// 形参 `engine`：选择的识别引擎；
/// 形参 `tier`：选择的模型档位。
pub fn engine_unavailable_text(engine: OcrEngineType, tier: ModelTier) -> String {
    format!(
        "当前环境未找到 {}（{}）所需的 OCR 原生文件",
        engine.display_name(),
        tier.display_name()
    )
}

/// 按引擎支持集计算档位下拉项与生效档位：已存档位受支持则保留，否则回退引擎默认档位。
///
/// 形参 `engine`：当前选择的识别引擎；
/// 形参 `saved`：当前已存的模型档位。
pub fn tiers_for_engine(engine: OcrEngineType, saved: ModelTier) -> (Vec<ModelTier>, ModelTier) {
    let supported = engine.supported_tiers();
    let effective = if supported.contains(&saved) {
        saved
    } else {
        engine.default_tier()
    };
    (supported.to_vec(), effective)
}

/// 探测 OneOCR 支持档位中的可用项：仅保留判定为可用的档位，顺序同支持集声明顺序。
///
/// 形参 `is_available`：单档位可用性判定闭包。
fn probe_one_ocr_available(is_available: impl Fn(ModelTier) -> bool) -> Vec<ModelTier> {
    OcrEngineType::OneOcr
        .supported_tiers()
        .iter()
        .copied()
        .filter(|tier| is_available(*tier))
        .collect()
}

/// 探测数据目录下 OneOCR 各支持档位的原生文件可用性（含 Appx 安装目录回退）。
///
/// 形参 `data_dir`：应用数据目录。
fn probe_one_ocr_tiers(data_dir: &Path) -> Vec<ModelTier> {
    probe_one_ocr_available(|tier| oneocr::is_available(data_dir, tier))
}

/// 从 OneOCR 可用档位中选出切换后的目标档位：优先保留原档位，否则按支持集顺序取首个
/// 可用档位；无任何可用档位返回 `None`。
///
/// 形参 `available`：可用档位列表；
/// 形参 `preferred`：优先保留的原档位。
pub fn select_one_ocr_tier(available: &[ModelTier], preferred: ModelTier) -> Option<ModelTier> {
    if available.contains(&preferred) {
        return Some(preferred);
    }
    OcrEngineType::OneOcr
        .supported_tiers()
        .iter()
        .copied()
        .find(|tier| available.contains(tier))
}

/// 计算监控目录选择对话框初始目录：非空白且目录存在时返回，否则 `None`。
///
/// 形参 `current`：当前监控目录输入文本。
pub fn watch_dialog_initial_dir(current: &str) -> Option<PathBuf> {
    if java_is_blank(current) {
        return None;
    }
    let dir = PathBuf::from(current);
    dir.is_dir().then_some(dir)
}

/// 计算归档目录选择对话框初始目录：当前归档目录存在→它；否则其父目录存在→父目录；
/// 否则监控目录存在→监控目录；否则 `None`（空白输入视为无）。
///
/// 形参 `current_archive`：当前归档目录输入文本；
/// 形参 `watch_dir`：当前监控目录输入文本。
pub fn archive_dialog_initial_dir(current_archive: &str, watch_dir: &str) -> Option<PathBuf> {
    if !java_is_blank(current_archive) {
        let current = PathBuf::from(current_archive);
        if current.is_dir() {
            return Some(current);
        }
        if let Some(parent) = current.parent()
            && parent.is_dir()
        {
            return Some(parent.to_path_buf());
        }
    }
    watch_dialog_initial_dir(watch_dir)
}

/// 窗口关闭行为下拉下标：`None`（未配置）→ 0，最小化到托盘 → 1，退出程序 → 2。
///
/// 形参 `action`：关闭行为配置值。
pub fn close_action_index(action: Option<CloseAction>) -> i32 {
    match action {
        None => 0,
        Some(CloseAction::HideToTray) => 1,
        Some(CloseAction::Exit) => 2,
    }
}

/// 按窗口关闭行为下拉下标解析可保存的关闭行为：仅 1/2 有效，0 为未配置占位不可保存。
///
/// 形参 `index`：下拉下标（0=未配置占位，1=最小化到托盘，2=退出程序）。
pub fn close_action_from_index(index: i32) -> Option<CloseAction> {
    match index {
        1 => Some(CloseAction::HideToTray),
        2 => Some(CloseAction::Exit),
        _ => None,
    }
}

/// 二维码净化开关到下拉下标的映射：已启用（true）→ 0，已禁用（false）→ 1。
///
/// 形参 `sanitize`：净化码内容开关。
pub fn qr_sanitize_index(sanitize: bool) -> i32 {
    if sanitize { 0 } else { 1 }
}

/// 校验并解析二维码净化下拉下标：仅 0（已启用）与 1（已禁用）合法，其余返回 `None`。
///
/// 形参 `index`：下拉下标。
fn qr_sanitize_choice(index: i32) -> Option<bool> {
    match index {
        0 => Some(true),
        1 => Some(false),
        _ => None,
    }
}

/// 卡片 1 操作串行门：同一时刻仅允许一个监控配置保存或启停任务执行。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct OperationGate {
    /// 是否已有操作在执行。
    busy: bool,
}

impl OperationGate {
    /// 创建空闲操作门。
    pub fn new() -> Self {
        Self { busy: false }
    }

    /// 尝试占用操作门：空闲时置忙并返回 `true`，已忙时返回 `false`。
    pub fn try_begin(&mut self) -> bool {
        if self.is_busy() {
            return false;
        }
        self.busy = true;
        true
    }

    /// 释放操作门，恢复空闲。
    pub fn finish(&mut self) {
        self.busy = false;
    }

    /// 判断操作门是否处于占用状态。
    pub fn is_busy(&self) -> bool {
        self.busy
    }
}

/// 卡片 1 操作类型：配置保存、归档目录直接保存与监控启停。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchOp {
    /// 保存归档开关/归档目录/监控目录（执行时读取最新控件值）。
    Apply,
    /// 仅保存归档目录（失焦/浏览选择）。
    SaveArchive,
    /// 启动或停止监控。
    Toggle,
}

/// 卡片 1 忙碌期间的操作队列：连续配置保存合并为最近一次（执行时读取最新控件值），
/// 启停操作逐条保留以避免连续点击丢失次数。
#[derive(Debug, Default)]
struct WatchQueue {
    /// 待执行操作队列（队首先执行）。
    ops: VecDeque<WatchOp>,
}

impl WatchQueue {
    /// 创建空队列。
    fn new() -> Self {
        Self {
            ops: VecDeque::new(),
        }
    }

    /// 入队待执行操作。
    ///
    /// 形参 `op`：待排队操作。
    fn enqueue(&mut self, op: WatchOp) {
        match op {
            WatchOp::Apply => {
                // 队尾已排队的归档/监控保存被本次保存覆盖：执行时统一读取最新控件值。
                while matches!(self.ops.back(), Some(WatchOp::SaveArchive | WatchOp::Apply)) {
                    self.ops.pop_back();
                }
                self.ops.push_back(WatchOp::Apply);
            }
            WatchOp::SaveArchive => {
                // 队尾已有监控保存或归档保存时无需重复入队（其执行时同样读取最新值）。
                if !matches!(self.ops.back(), Some(WatchOp::Apply | WatchOp::SaveArchive)) {
                    self.ops.push_back(WatchOp::SaveArchive);
                }
            }
            WatchOp::Toggle => self.ops.push_back(WatchOp::Toggle),
        }
    }

    /// 弹出队首待执行操作。
    fn pop_next(&mut self) -> Option<WatchOp> {
        self.ops.pop_front()
    }
}

/// 判断是否应启动一次配置快照加载：未加载成功且当前没有在途加载时可启动（失败后可重试）。
///
/// 形参 `snapshot_loaded`：是否已成功加载并应用快照；
/// 形参 `load_in_flight`：是否已有在途快照加载。
fn can_start_snapshot_load(snapshot_loaded: bool, load_in_flight: bool) -> bool {
    !snapshot_loaded && !load_in_flight
}

/// 系统配置快照的加载状态：页面据此决定卡片可编辑性与页内错误条。
///
/// 加载失败不替换页面内容，失败文案经 [`SystemConfigLoadState::error_text`] 暴露给
/// 页面「加载失败 + 重试」区域；重试清除错误并回到加载中，成功后回到已加载。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SystemConfigLoadState {
    /// 尚未成功加载（初始或重试请求已发出）。
    Loading,
    /// 快照已成功加载并应用。
    Loaded,
    /// 最近一次加载失败，携带页内错误文案。
    Failed(String),
}

impl SystemConfigLoadState {
    /// 创建初始「加载中」状态。
    pub fn new() -> Self {
        Self::Loading
    }

    /// 是否已有可用快照；仅已加载状态允许编辑与保存。
    pub fn is_loaded(&self) -> bool {
        matches!(self, Self::Loaded)
    }

    /// 返回页内错误文案；加载中与已加载状态返回 `None`。
    pub fn error_text(&self) -> Option<&str> {
        match self {
            Self::Failed(error) => Some(error),
            Self::Loading | Self::Loaded => None,
        }
    }

    /// 记录加载失败并保存页内错误文案。
    ///
    /// 形参 `error`：可直接展示给用户的错误文案。
    pub fn mark_failed(&mut self, error: impl Into<String>) {
        *self = Self::Failed(error.into());
    }

    /// 标记快照加载成功。
    pub fn mark_loaded(&mut self) {
        *self = Self::Loaded;
    }

    /// 开始一次重试：清除错误文案并回到加载中。
    pub fn begin_retry(&mut self) {
        *self = Self::Loading;
    }
}

impl Default for SystemConfigLoadState {
    /// 默认从「加载中」开始。
    fn default() -> Self {
        Self::new()
    }
}

/// 系统配置页控制器：持有卡片 1 的最近监控目录、监控状态与串行操作门，
/// 以及各卡片后台加载的候选列表与进程级请求令牌。
pub struct SystemConfigPage {
    /// 启动流控制器弱引用，避免与控制器形成引用环。
    controller: Weak<StartupController>,
    /// 配置快照加载状态（加载中/已就绪/失败可重试）。
    load_state: RefCell<SystemConfigLoadState>,
    /// 是否已有在途配置快照加载任务（避免重复提交，并在失败后恢复可重试）。
    load_in_flight: Cell<bool>,
    /// 配置快照加载请求令牌。
    load_token: Cell<u64>,
    /// 卡片 1 保存/启停操作串行门。
    watch_gate: RefCell<OperationGate>,
    /// 卡片 1 忙碌期间待执行操作队列（保存合并、启停逐条保留）。
    watch_queue: RefCell<WatchQueue>,
    /// 卡片 1 当前后台任务请求令牌。
    watch_token: Cell<u64>,
    /// 最近一次监控配置保存任务发起时的归档目录输入快照，用于避免异步结果覆盖新输入。
    watch_apply_archive_snapshot: RefCell<String>,
    /// 上一次保存流程记录的监控目录，用于归档默认目录跟随判定。
    last_watch_dir: RefCell<String>,
    /// 当前监控目录输入框文本。
    watch_dir: RefCell<String>,
    /// 当前是否正在监控（与监控端口同步）。
    watching: Cell<bool>,
    /// 当前引擎下拉选中下标（对应 `OcrEngineType::ALL`）。
    engine_index: Cell<i32>,
    /// 当前引擎支持的档位列表（与档位下拉项一一对应）。
    tier_items: RefCell<Vec<ModelTier>>,
    /// 当前档位下拉选中下标。
    tier_index: Cell<i32>,
    /// 卡片 2 保存请求令牌。
    engine_token: Cell<u64>,
    /// 默认打印机候选名称列表。
    printers: RefCell<Vec<String>>,
    /// 默认打印模板候选选项列表。
    templates: RefCell<Vec<PrinterTplOption>>,
    /// 卡片 3 保存请求令牌。
    qr_token: Cell<u64>,
    /// 卡片 4 保存请求令牌。
    print_token: Cell<u64>,
    /// 卡片 5 保存请求令牌。
    close_token: Cell<u64>,
}

impl SystemConfigPage {
    /// 判断配置快照是否已成功加载；未就绪时禁止编辑与保存，避免误写或晚到快照覆盖。
    fn is_snapshot_ready(&self) -> bool {
        self.load_state.borrow().is_loaded()
    }

    /// 记录快照加载失败：更新页面状态并写入页内错误条。
    ///
    /// 形参 `window`：主窗口实例；
    /// 形参 `error`：可直接展示给用户的错误文案。
    fn fail_load(&self, window: &AppWindow, error: String) {
        self.load_state.borrow_mut().mark_failed(error);
        // 页内错误条直接读取状态中的失败文案，保证状态与界面一致。
        let message = self
            .load_state
            .borrow()
            .error_text()
            .unwrap_or_default()
            .to_owned();
        let global = window.global::<SystemConfigState>();
        global.set_config_ready(false);
        global.set_load_error(message.into());
    }

    /// 启动一次配置快照加载：清空旧错误、锁定编辑并在后台读取快照。
    ///
    /// 形参 `controller`：启动流控制器；
    /// 形参 `window`：主窗口实例。
    fn begin_load(&self, controller: &Rc<StartupController>, window: &AppWindow) {
        let global = window.global::<SystemConfigState>();
        // 每次加载期间锁住全部编辑与保存，避免晚到快照覆盖用户输入。
        global.set_config_ready(false);
        self.load_state.borrow_mut().begin_retry();
        global.set_load_error("".into());
        let Some(service) = controller.context.system_config.get().cloned() else {
            self.fail_load(window, CONFIG_SERVICES_NOT_READY.to_owned());
            return;
        };
        let pool = controller.context.db_pool.get().cloned();
        let lister = Arc::clone(&controller.context.printer_lister);
        let token = next_request_token();
        self.load_token.set(token);
        self.load_in_flight.set(true);
        controller.spawn_task(
            move || load_snapshot(&service, pool.as_ref(), lister.as_ref()),
            move |controller, result| deliver_snapshot(controller, token, result),
        );
    }

    /// 尝试占用卡片 1 操作门；空闲时返回 `true` 并置忙。
    fn try_begin_watch(&self) -> bool {
        self.watch_gate.borrow_mut().try_begin()
    }

    /// 释放卡片 1 操作门。
    fn finish_watch(&self) {
        self.watch_gate.borrow_mut().finish();
    }
}

impl PageController for SystemConfigPage {
    /// 激活页面：先同步监控状态，首次进入时在后台加载配置快照并回填；重复激活幂等。
    fn activate(&self) {
        let Some(controller) = self.controller.upgrade() else {
            return;
        };
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        refresh_watching(&controller, &window, self);
        if !can_start_snapshot_load(self.is_snapshot_ready(), self.load_in_flight.get()) {
            return;
        }
        self.begin_load(&controller, &window);
    }

    /// 以 `&dyn Any` 暴露自身，供当前页下转型访问。
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// 后台加载的系统配置快照。
struct SystemConfigSnapshot {
    /// 监控目录。
    watch_dir: String,
    /// 识别后归档开关。
    archive_enabled: bool,
    /// 归档目录（已按默认子目录回填）。
    archive_dir: String,
    /// 当前 OCR 识别引擎。
    engine: OcrEngineType,
    /// 当前引擎生效的模型档位。
    tier: ModelTier,
    /// 二维码净化开关。
    qr_sanitize: bool,
    /// 默认打印机名称。
    default_printer_name: Option<String>,
    /// 默认打印模板主键。
    default_template_id: Option<i64>,
    /// 窗口关闭行为。
    close_action: Option<CloseAction>,
    /// 系统可用打印机名称列表。
    printers: Vec<String>,
    /// 打印模板选项列表。
    templates: Vec<PrinterTplOption>,
}

/// 卡片 1 归档/监控保存任务的输入快照。
struct WatchApplyInput {
    /// 当前监控目录输入文本。
    watch_dir: String,
    /// 当前归档目录输入文本。
    archive_dir: String,
    /// 当前归档开关。
    archive_enabled: bool,
    /// 上一次保存流程记录的监控目录。
    last_watch_dir: String,
    /// 任务开始前是否正在监控。
    watching: bool,
}

/// 卡片 1 保存结果需要展示的通知类型。
enum WatchApplyNotice {
    /// 不提示。
    None,
    /// 监控目录无效警告。
    InvalidDir,
    /// 监听目录已保存。
    Saved,
    /// 监控目录更新并重启成功。
    Restarted,
    /// 监控重启失败，携带错误消息。
    RestartFailed(String),
    /// 监控中切换目录预检失败，携带弹窗警告文案（无额外 toast）。
    PrecheckWarning(String),
}

/// 卡片 1 保存任务输出：最终归档目录、最近监控目录与待展示通知。
struct WatchApplyOutput {
    /// 写入并回填的归档目录。
    archive_dir: String,
    /// 更新后的最近监控目录。
    last_watch_dir: String,
    /// 待展示通知。
    notice: WatchApplyNotice,
}

/// 卡片 2 保存结果。
enum EngineSaveOutcome {
    /// 保存成功。
    Saved,
    /// 引擎原生文件不可用，携带错误文案。
    Unavailable(String),
}

/// 卡片 1 启停任务的启动结果。
#[derive(Debug, PartialEq, Eq)]
enum WatchToggleOutcome {
    /// 预检缺失，需弹窗提示并中止。
    PrecheckWarning(String),
    /// 监控启动成功。
    Started,
    /// 监控端口启动失败。
    Failed(String),
    /// 目录校验失败。
    Invalid(String),
}

/// 创建系统配置页控制器。
///
/// 形参 `controller`：启动流控制器，提供上下文与窗口弱引用。
pub fn create(controller: &Rc<StartupController>) -> Rc<SystemConfigPage> {
    Rc::new(SystemConfigPage {
        controller: Rc::downgrade(controller),
        load_state: RefCell::new(SystemConfigLoadState::new()),
        load_in_flight: Cell::new(false),
        load_token: Cell::new(0),
        watch_gate: RefCell::new(OperationGate::new()),
        watch_queue: RefCell::new(WatchQueue::new()),
        watch_token: Cell::new(0),
        watch_apply_archive_snapshot: RefCell::new(String::new()),
        last_watch_dir: RefCell::new(String::new()),
        watch_dir: RefCell::new(String::new()),
        watching: Cell::new(false),
        engine_index: Cell::new(-1),
        tier_items: RefCell::new(Vec::new()),
        tier_index: Cell::new(-1),
        engine_token: Cell::new(0),
        printers: RefCell::new(Vec::new()),
        templates: RefCell::new(Vec::new()),
        qr_token: Cell::new(0),
        print_token: Cell::new(0),
        close_token: Cell::new(0),
    })
}

/// 绑定系统配置页全部 Slint 回调。
///
/// 形参 `controller`：启动流控制器。
pub fn bind(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let global = window.global::<SystemConfigState>();

    {
        let controller = Rc::clone(controller);
        global.on_watch_dir_changed(move |text| watch_dir_changed(&controller, text));
    }
    {
        let controller = Rc::clone(controller);
        global.on_watch_dir_blur(move || watch_dir_blur(&controller));
    }
    {
        let controller = Rc::clone(controller);
        global.on_watch_browse(move || watch_browse(&controller));
    }
    {
        let controller = Rc::clone(controller);
        global.on_archive_toggled(move |checked| archive_toggled(&controller, checked));
    }
    {
        let controller = Rc::clone(controller);
        global.on_archive_dir_blur(move || archive_dir_blur(&controller));
    }
    {
        let controller = Rc::clone(controller);
        global.on_archive_browse(move || archive_browse(&controller));
    }
    {
        let controller = Rc::clone(controller);
        global.on_watch_toggle(move || watch_toggle(&controller));
    }
    {
        let controller = Rc::clone(controller);
        global.on_engine_changed(move |index| engine_changed(&controller, index));
    }
    {
        let controller = Rc::clone(controller);
        global.on_tier_changed(move |index| tier_changed(&controller, index));
    }
    {
        let controller = Rc::clone(controller);
        global.on_engine_save(move || engine_save(&controller));
    }
    {
        let controller = Rc::clone(controller);
        global.on_qr_save(move || qr_save(&controller));
    }
    {
        let controller = Rc::clone(controller);
        global.on_default_print_save(move || default_print_save(&controller));
    }
    {
        let controller = Rc::clone(controller);
        global.on_close_action_save(move || close_action_save(&controller));
    }
    {
        let controller = Rc::clone(controller);
        global.on_retry_load(move || retry_snapshot_load(&controller));
    }
}

/// 重置系统配置页全局状态，供会话结束/切换时清理旧会话数据。
///
/// 形参 `window`：主窗口实例，用于同步 `SystemConfigState`。
pub fn reset_page_globals(window: &AppWindow) {
    let global = window.global::<SystemConfigState>();
    global.set_watch_dir("".into());
    global.set_archive_enabled(false);
    global.set_archive_dir("".into());
    global.set_watching(false);
    global.set_engine_items(empty_combo_items());
    global.set_engine_index(-1);
    global.set_tier_items(empty_combo_items());
    global.set_tier_index(-1);
    global.set_qr_sanitize_index(-1);
    global.set_printer_items(empty_combo_items());
    global.set_printer_index(-1);
    global.set_template_items(empty_combo_items());
    global.set_template_index(-1);
    global.set_close_action_index(0);
    global.set_close_action_combo_index(-1);
    global.set_close_action_prompt(CLOSE_ACTION_PROMPT.into());
    global.set_qr_sanitize_help(QR_SANITIZE_HELP.into());
    global.set_close_action_help(CLOSE_ACTION_HELP.into());
    global.set_load_error("".into());
    global.set_config_ready(false);
}

/// 处理页内「重试」：清除错误文案并复用首次加载流程重新读取配置快照。
///
/// 形参 `controller`：启动流控制器。
fn retry_snapshot_load(controller: &Rc<StartupController>) {
    let _ = with_current_page(controller, |page: &SystemConfigPage| {
        // 已有在途加载时忽略重复点击，避免重复提交。
        if page.load_in_flight.get() {
            return;
        }
        page.load_state.borrow_mut().begin_retry();
        if let Some(window) = controller.window.upgrade() {
            window
                .global::<SystemConfigState>()
                .set_load_error("".into());
        }
        page.activate();
    });
}

/// 取得系统配置服务；服务尚未就绪时提示错误并返回 `None`。
///
/// 形参 `controller`：启动流控制器。
fn system_config_service(controller: &Rc<StartupController>) -> Option<Arc<SystemConfigService>> {
    match controller.context.system_config.get().cloned() {
        Some(service) => Some(service),
        None => {
            controller.toast(ToastKind::Error, CONFIG_SERVICES_NOT_READY);
            None
        }
    }
}

/// 同时取得卡片 1 所需的系统配置服务与配置域服务；任一未就绪提示一次错误。
///
/// 形参 `controller`：启动流控制器。
fn card1_services(
    controller: &Rc<StartupController>,
) -> Option<(Arc<SystemConfigService>, Arc<ConfigServices>)> {
    let service = controller.context.system_config.get().cloned();
    let services = controller.context.config_services.get().cloned();
    match (service, services) {
        (Some(service), Some(services)) => Some((service, services)),
        _ => {
            controller.toast(ToastKind::Error, CONFIG_SERVICES_NOT_READY);
            None
        }
    }
}

/// 以错误通知提示服务错误；不可预期的内部故障额外记录告警日志。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `action`：失败动作描述（用于日志上下文）；
/// 形参 `error`：服务返回的错误。
fn notify_service_error(controller: &Rc<StartupController>, action: &str, error: &AppError) {
    if matches!(error, AppError::Internal(_)) {
        warn!("{action}失败：{error}");
    }
    controller.toast(ToastKind::Error, error.to_string());
}

/// 构造空的 Slint 下拉项模型。
fn empty_combo_items() -> ModelRc<SlintComboItem> {
    ModelRc::new(VecModel::from(Vec::<SlintComboItem>::new()))
}

/// 构造 OCR 识别引擎下拉项模型（顺序与 `OcrEngineType::ALL` 一致）。
fn engine_items_model() -> ModelRc<SlintComboItem> {
    let items = OcrEngineType::ALL
        .into_iter()
        .map(|engine| SlintComboItem {
            value: engine.as_key().into(),
            label: engine.display_name().into(),
        })
        .collect::<Vec<_>>();
    ModelRc::new(VecModel::from(items))
}

/// 构造模型档位下拉项模型。
///
/// 形参 `tiers`：当前引擎支持的档位列表。
fn tier_items_model(tiers: &[ModelTier]) -> ModelRc<SlintComboItem> {
    let items = tiers
        .iter()
        .map(|tier| SlintComboItem {
            value: tier.as_key().into(),
            label: tier.display_name().into(),
        })
        .collect::<Vec<_>>();
    ModelRc::new(VecModel::from(items))
}

/// 构造名称下拉项模型（值与展示文案均为名称）。
///
/// 形参 `names`：名称列表。
fn string_items_model(names: &[String]) -> ModelRc<SlintComboItem> {
    let items = names
        .iter()
        .map(|name| SlintComboItem {
            value: name.clone().into(),
            label: name.clone().into(),
        })
        .collect::<Vec<_>>();
    ModelRc::new(VecModel::from(items))
}

/// 构造打印模板下拉项模型（值为模板主键文本，展示为模板名称）。
///
/// 形参 `templates`：打印模板选项列表。
fn template_items_model(templates: &[PrinterTplOption]) -> ModelRc<SlintComboItem> {
    let items = templates
        .iter()
        .map(|template| SlintComboItem {
            value: template.id.to_string().into(),
            label: template.name.clone().into(),
        })
        .collect::<Vec<_>>();
    ModelRc::new(VecModel::from(items))
}

/// 返回引擎在下拉项中的下标；找不到时为 -1。
///
/// 形参 `engine`：识别引擎。
fn engine_display_index(engine: OcrEngineType) -> i32 {
    OcrEngineType::ALL
        .iter()
        .position(|candidate| *candidate == engine)
        .map_or(-1, index_to_i32)
}

/// 返回档位在支持列表中的下标；找不到时为 -1。
///
/// 形参 `tiers`：档位列表；
/// 形参 `tier`：目标档位。
fn tier_display_index(tiers: &[ModelTier], tier: ModelTier) -> i32 {
    tiers
        .iter()
        .position(|candidate| *candidate == tier)
        .map_or(-1, index_to_i32)
}

/// 把列表下标安全转换为 Slint 使用的 `i32`。
///
/// 形参 `index`：列表下标。
fn index_to_i32(index: usize) -> i32 {
    i32::try_from(index).unwrap_or(i32::MAX)
}

/// 通过连接池读取打印模板选项列表。
///
/// 形参 `pool`：数据库连接池；`None` 表示连接池尚未就绪。
fn load_printer_template_options(pool: Option<&DbPool>) -> Result<Vec<PrinterTplOption>, AppError> {
    let pool = pool.ok_or_else(|| AppError::internal("数据库连接池尚未就绪"))?;
    let conn = pool
        .get()
        .map_err(|error| AppError::from(DbError::Pool(error.to_string())))?;
    Ok(PrinterTplRepo(&conn).list_options()?)
}

/// 按名称查找打印模板主键：返回首个名称完全匹配的模板。
///
/// 形参 `templates`：打印模板选项列表；
/// 形参 `name`：选中的模板名称。
fn template_id_by_name(templates: &[PrinterTplOption], name: &str) -> Option<i64> {
    templates
        .iter()
        .find(|template| template.name == name)
        .map(|template| template.id)
}

/// 构造默认打印机候选列表：在系统打印机列表基础上前置追加已保存但不在列表中的
/// 非空名称，保证历史默认打印机可回显且仅改模板保存时不会被当作未选清除。
///
/// 形参 `printers`：系统打印机名称列表；
/// 形参 `saved_name`：已保存的默认打印机名称。
fn printer_candidates(printers: &[String], saved_name: Option<&str>) -> Vec<String> {
    let mut items = printers.to_vec();
    if let Some(name) = saved_name
        && !java_is_blank(name)
        && !items.iter().any(|candidate| candidate == name)
    {
        items.push(name.to_owned());
    }
    items
}

/// 解析打印机下拉选中下标：`-1` 表示未选（允许清除），越界/非法下标返回 `None`
/// 表示本次保存应被忽略。
///
/// 形参 `printers`：当前打印机候选列表；
/// 形参 `index`：下拉选中下标。
fn printer_selection_from_index(printers: &[String], index: i32) -> Option<Option<String>> {
    if index == -1 {
        return Some(None);
    }
    let index = usize::try_from(index).ok()?;
    printers.get(index).cloned().map(Some)
}

/// 解析打印模板下拉选中下标：`-1` 表示未选（保持原配置），越界/非法下标返回 `None`
/// 表示本次保存应被忽略。
///
/// 形参 `templates`：当前打印模板候选列表；
/// 形参 `index`：下拉选中下标。
fn template_selection_name(templates: &[PrinterTplOption], index: i32) -> Option<Option<String>> {
    if index == -1 {
        return Some(None);
    }
    let index = usize::try_from(index).ok()?;
    templates
        .get(index)
        .map(|template| Some(template.name.clone()))
}

/// 解析默认打印保存输入：快照未就绪或下标非法时返回 `None`（拦截本次写入）；
/// 合法时返回（打印机名称，模板名称）；`None` 值分别表示未选打印机与未选模板。
///
/// 形参 `snapshot_loaded`：配置快照是否已成功加载；
/// 形参 `printers`：当前打印机候选列表；
/// 形参 `printer_index`：打印机下拉选中下标；
/// 形参 `templates`：当前打印模板候选列表；
/// 形参 `template_index`：打印模板下拉选中下标。
fn resolve_default_print_selection(
    snapshot_loaded: bool,
    printers: &[String],
    printer_index: i32,
    templates: &[PrinterTplOption],
    template_index: i32,
) -> Option<(Option<String>, Option<String>)> {
    if !snapshot_loaded {
        return None;
    }
    let printer_name = printer_selection_from_index(printers, printer_index)?;
    let template_name = template_selection_name(templates, template_index)?;
    Some((printer_name, template_name))
}

/// 把监控状态从端口同步到页面与 Slint 全局状态。此函数同时刷新状态灯与启停按钮。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `window`：主窗口实例；
/// 形参 `page`：系统配置页控制器。
fn refresh_watching(controller: &StartupController, window: &AppWindow, page: &SystemConfigPage) {
    let watching = controller.context.watch_port.is_watching();
    page.watching.set(watching);
    window.global::<SystemConfigState>().set_watching(watching);
}

/// 在后台读取系统配置、打印机列表与打印模板选项。
///
/// 形参 `service`：系统配置服务；
/// 形参 `pool`：数据库连接池；
/// 形参 `lister`：打印机枚举端口。
fn load_snapshot(
    service: &SystemConfigService,
    pool: Option<&DbPool>,
    lister: &dyn PrinterLister,
) -> Result<SystemConfigSnapshot, AppError> {
    let watch_dir = service.get_watch_directory().unwrap_or_default();
    let archive_enabled = service.is_archive_enabled();
    let archive_dir = match service.get_archive_directory() {
        Some(saved) if !java_is_blank(&saved) => saved,
        _ => archive_default(&watch_dir).unwrap_or_default(),
    };
    let engine = service.get_ocr_engine_type();
    let tier = service.get_ocr_model_tier();
    let qr_sanitize = service.get_qr_content_sanitize();
    let default_printer_name = service.get_default_printer_name();
    let default_template_id = service.get_default_template_id();
    let close_action = service.get_close_action();
    let printers = lister.list_printer_names();
    let templates = load_printer_template_options(pool)?;
    Ok(SystemConfigSnapshot {
        watch_dir,
        archive_enabled,
        archive_dir,
        engine,
        tier,
        qr_sanitize,
        default_printer_name,
        default_template_id,
        close_action,
        printers,
        templates,
    })
}

/// 处理配置快照加载结果：令牌匹配时回填页面状态与 Slint 全局。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起加载时的请求令牌；
/// 形参 `result`：后台加载结果。
fn deliver_snapshot(
    controller: &Rc<StartupController>,
    token: u64,
    result: Result<SystemConfigSnapshot, AppError>,
) {
    let _ = with_current_page(controller, |page: &SystemConfigPage| {
        if page.load_token.get() != token {
            return;
        }
        page.load_in_flight.set(false);
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        match result {
            Ok(snapshot) => {
                page.load_state.borrow_mut().mark_loaded();
                apply_snapshot(controller, &window, page, snapshot);
            }
            Err(error) => {
                // 页内错误条 + 重试取代整页锁死；内部故障额外记录告警日志。
                if matches!(error, AppError::Internal(_)) {
                    warn!("加载系统配置失败：{error}");
                }
                page.fail_load(&window, error.to_string());
            }
        }
    });
}

/// 把配置快照回填到页面状态与 Slint 全局 `SystemConfigState`。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `window`：主窗口实例；
/// 形参 `page`：系统配置页控制器；
/// 形参 `snapshot`：后台读取到的配置快照。
fn apply_snapshot(
    controller: &StartupController,
    window: &AppWindow,
    page: &SystemConfigPage,
    snapshot: SystemConfigSnapshot,
) {
    let watching = controller.context.watch_port.is_watching();
    page.watching.set(watching);
    *page.watch_dir.borrow_mut() = snapshot.watch_dir.clone();
    *page.last_watch_dir.borrow_mut() = snapshot.watch_dir.clone();

    let (tiers, effective) = tiers_for_engine(snapshot.engine, snapshot.tier);
    let engine_index = engine_display_index(snapshot.engine);
    let tier_index = tier_display_index(&tiers, effective);
    *page.tier_items.borrow_mut() = tiers.clone();
    page.engine_index.set(engine_index);
    page.tier_index.set(tier_index);

    // 已保存但不在系统列表中的默认打印机名追加为候选，确保回显且保存时不被误清。
    let printer_candidates =
        printer_candidates(&snapshot.printers, snapshot.default_printer_name.as_deref());
    *page.printers.borrow_mut() = printer_candidates.clone();
    *page.templates.borrow_mut() = snapshot.templates.clone();
    let printer_index = snapshot
        .default_printer_name
        .as_deref()
        .and_then(|name| {
            printer_candidates
                .iter()
                .position(|candidate| candidate == name)
        })
        .map_or(-1, index_to_i32);
    let template_index = snapshot
        .default_template_id
        .and_then(|id| {
            snapshot
                .templates
                .iter()
                .position(|template| template.id == id)
        })
        .map_or(-1, index_to_i32);
    let close_index = close_action_index(snapshot.close_action);

    let global = window.global::<SystemConfigState>();
    global.set_watch_dir(snapshot.watch_dir.into());
    global.set_archive_enabled(snapshot.archive_enabled);
    global.set_archive_dir(snapshot.archive_dir.into());
    global.set_watching(watching);
    global.set_engine_items(engine_items_model());
    global.set_engine_index(engine_index);
    global.set_tier_items(tier_items_model(&tiers));
    global.set_tier_index(tier_index);
    global.set_qr_sanitize_index(qr_sanitize_index(snapshot.qr_sanitize));
    global.set_printer_items(string_items_model(&printer_candidates));
    global.set_printer_index(printer_index);
    global.set_template_items(template_items_model(&snapshot.templates));
    global.set_template_index(template_index);
    global.set_close_action_index(close_index);
    global.set_close_action_combo_index(close_index - 1);
    global.set_close_action_prompt(CLOSE_ACTION_PROMPT.into());
    global.set_load_error("".into());
    global.set_config_ready(true);
}

/// 处理监控目录文本变化：记录当前输入值，后续失焦/启停读取该值。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `text`：界面回传的监控目录文本。
fn watch_dir_changed(controller: &Rc<StartupController>, text: SharedString) {
    let _ = with_current_page(controller, |page: &SystemConfigPage| {
        // 快照未就绪时禁止编辑，避免晚到快照覆盖用户输入。
        if !page.is_snapshot_ready() {
            return;
        }
        *page.watch_dir.borrow_mut() = text.to_string();
    });
}

/// 处理监控目录输入框失焦：调度 `applyWatchConfig` 保存流程（忙时排队合并）。
///
/// 形参 `controller`：启动流控制器。
fn watch_dir_blur(controller: &Rc<StartupController>) {
    let _ = with_current_page(controller, |page: &SystemConfigPage| {
        if !page.is_snapshot_ready() {
            return;
        }
        schedule_watch_op(controller, page, WatchOp::Apply);
    });
}

/// 处理监控目录「浏览」：原生目录选择后写回输入框并调度同一保存流程。
///
/// 形参 `controller`：启动流控制器。
fn watch_browse(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let _ = with_current_page(controller, |page: &SystemConfigPage| {
        if !page.is_snapshot_ready() {
            return;
        }
        let current = page.watch_dir.borrow().clone();
        let mut dialog = rfd::FileDialog::new().set_title(WATCH_BROWSE_TITLE);
        if let Some(dir) = watch_dialog_initial_dir(&current) {
            dialog = dialog.set_directory(dir);
        }
        let Some(picked) = dialog.pick_folder() else {
            return;
        };
        let picked_text = picked.display().to_string();
        *page.watch_dir.borrow_mut() = picked_text.clone();
        window
            .global::<SystemConfigState>()
            .set_watch_dir(picked_text.into());
        schedule_watch_op(controller, page, WatchOp::Apply);
    });
}

/// 处理归档开关切换：更新控件状态并实时保存（忙时排队合并，最终持久化最新勾选值）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `checked`：界面回传的勾选状态。
fn archive_toggled(controller: &Rc<StartupController>, checked: bool) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let _ = with_current_page(controller, |page: &SystemConfigPage| {
        let global = window.global::<SystemConfigState>();
        if !page.is_snapshot_ready() {
            // 未就绪时拒绝操作并回滚视觉状态，保证 UI 与后端一致。
            global.set_archive_enabled(false);
            return;
        }
        global.set_archive_enabled(checked);
        schedule_watch_op(controller, page, WatchOp::Apply);
    });
}

/// 处理归档目录输入框失焦：调度归档目录直接保存（忙时排队）。
///
/// 形参 `controller`：启动流控制器。
fn archive_dir_blur(controller: &Rc<StartupController>) {
    let _ = with_current_page(controller, |page: &SystemConfigPage| {
        if !page.is_snapshot_ready() {
            return;
        }
        schedule_watch_op(controller, page, WatchOp::SaveArchive);
    });
}

/// 处理归档目录「浏览」：原生目录选择后写回输入框并调度立即保存。
///
/// 形参 `controller`：启动流控制器。
fn archive_browse(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let _ = with_current_page(controller, |page: &SystemConfigPage| {
        if !page.is_snapshot_ready() {
            return;
        }
        let global = window.global::<SystemConfigState>();
        let current_archive = global.get_archive_dir().to_string();
        let watch_dir = page.watch_dir.borrow().clone();
        let mut dialog = rfd::FileDialog::new().set_title(ARCHIVE_BROWSE_TITLE);
        if let Some(dir) = archive_dialog_initial_dir(&current_archive, &watch_dir) {
            dialog = dialog.set_directory(dir);
        }
        let Some(picked) = dialog.pick_folder() else {
            return;
        };
        global.set_archive_dir(picked.display().to_string().into());
        schedule_watch_op(controller, page, WatchOp::SaveArchive);
    });
}

/// 处理监控启停按钮：调度启动或停止操作（忙时排队，不丢弃点击）。
///
/// 形参 `controller`：启动流控制器。
fn watch_toggle(controller: &Rc<StartupController>) {
    let _ = with_current_page(controller, |page: &SystemConfigPage| {
        if !page.is_snapshot_ready() {
            return;
        }
        schedule_watch_op(controller, page, WatchOp::Toggle);
    });
}

/// 调度卡片 1 操作：操作门空闲时立即执行，忙碌时入队等待当前任务完成。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：系统配置页控制器；
/// 形参 `op`：待执行操作。
fn schedule_watch_op(controller: &Rc<StartupController>, page: &SystemConfigPage, op: WatchOp) {
    if page.try_begin_watch() {
        execute_watch_op(controller, page, op);
    } else {
        page.watch_queue.borrow_mut().enqueue(op);
    }
}

/// 完成当前卡片 1 操作：释放操作门并继续执行队列中的下一项待执行操作。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：系统配置页控制器。
fn complete_watch_op(controller: &Rc<StartupController>, page: &SystemConfigPage) {
    page.finish_watch();
    let next = page.watch_queue.borrow_mut().pop_next();
    if let Some(op) = next {
        if page.try_begin_watch() {
            execute_watch_op(controller, page, op);
        } else {
            // 理论上释放后门必空闲；保守回队以免丢失用户操作。
            page.watch_queue.borrow_mut().enqueue(op);
        }
    }
}

/// 按类型执行卡片 1 操作；调用方须已占用操作门，非异步路径须调用 `complete_watch_op`。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：系统配置页控制器；
/// 形参 `op`：待执行操作。
fn execute_watch_op(controller: &Rc<StartupController>, page: &SystemConfigPage, op: WatchOp) {
    match op {
        WatchOp::Apply => start_watch_apply(controller, page),
        WatchOp::SaveArchive => start_archive_save(controller, page),
        WatchOp::Toggle => execute_watch_toggle(controller, page),
    }
}

/// 执行监控启停操作：运行中后台停止并持久化关闭；未运行后台校验目录、预检后启动。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：系统配置页控制器（操作门已占用）。
fn execute_watch_toggle(controller: &Rc<StartupController>, page: &SystemConfigPage) {
    let port = Arc::clone(&controller.context.watch_port);
    let watching = port.is_watching();
    page.watching.set(watching);
    if watching {
        let Some(service) = system_config_service(controller) else {
            complete_watch_op(controller, page);
            return;
        };
        // 在界面线程捕获发起操作时的审计人，后台写库沿用当前登录用户身份。
        let actor = controller.audit_actor();
        let token = next_request_token();
        page.watch_token.set(token);
        controller.spawn_task(
            move || {
                audit::with_actor(&actor, || {
                    port.stop();
                    service.set_watch_enabled(false)
                })
            },
            move |controller, result| deliver_watch_stop(controller, token, result),
        );
        return;
    }
    let Some((service, services)) = card1_services(controller) else {
        complete_watch_op(controller, page);
        return;
    };
    let tpl = Arc::clone(&services.tpl);
    let sup = Arc::clone(&services.sup);
    let dir = page.watch_dir.borrow().clone();
    // 在界面线程捕获发起操作时的审计人，后台写库沿用当前登录用户身份。
    let actor = controller.audit_actor();
    let token = next_request_token();
    page.watch_token.set(token);
    controller.spawn_task(
        move || {
            audit::with_actor(&actor, || {
                start_watch_task(&service, &tpl, &sup, port.as_ref(), &dir)
            })
        },
        move |controller, result| deliver_watch_start(controller, token, result),
    );
}

/// 卡片 1 监控配置保存的后台任务：严格复刻源 `applyWatchConfig` 的写库与重启分支。
///
/// 形参 `service`：系统配置服务；
/// 形参 `tpl`：标签模板服务（启用模板预检）；
/// 形参 `sup`：供应商服务（启用供应商预检）；
/// 形参 `port`：文件夹监控端口；
/// 形参 `input`：本次保存的输入快照。
fn apply_watch_config(
    service: &SystemConfigService,
    tpl: &OcrLabelTplService,
    sup: &OcrLabelSupService,
    port: &dyn FolderWatchPort,
    input: WatchApplyInput,
) -> Result<WatchApplyOutput, AppError> {
    // 归档开关实时保存（无需重启）。
    service.set_archive_enabled(input.archive_enabled)?;
    let saved_dir = service.get_watch_directory();
    let dir_changed = match saved_dir.as_deref() {
        Some(saved) => saved != input.watch_dir,
        None => true,
    };
    if !dir_changed {
        // 监控目录未变：仅保存归档目录，不提示。
        service.set_archive_directory(Some(&input.archive_dir))?;
        return Ok(WatchApplyOutput {
            archive_dir: input.archive_dir,
            last_watch_dir: input.watch_dir,
            notice: WatchApplyNotice::None,
        });
    }
    if !is_valid_watch_dir(&input.watch_dir) {
        // 目录无效：警告且不保存监控目录，归档目录仍按当前输入保存。
        service.set_archive_directory(Some(&input.archive_dir))?;
        return Ok(WatchApplyOutput {
            archive_dir: input.archive_dir,
            last_watch_dir: input.watch_dir,
            notice: WatchApplyNotice::InvalidDir,
        });
    }
    // 目录有效且变化：归档输入为空白或仍为旧默认值时跟随新默认值，再保存归档与监控目录。
    let synced_archive =
        sync_archive_default(&input.watch_dir, &input.last_watch_dir, &input.archive_dir);
    service.set_archive_directory(Some(&synced_archive))?;
    service.set_watch_directory(&input.watch_dir)?;
    // 监控中切换目录：预检识别基础数据，缺失时仍保存目录/归档并停止监控，
    // 结果携带完整警告文案用于弹窗（无额外 toast）。
    let precheck_warning = if input.watching {
        let has_templates = !tpl.find_enabled()?.is_empty();
        let has_sup = !sup.find_enabled()?.is_empty();
        ocr_precheck_warning(has_templates, has_sup)
    } else {
        None
    };
    let decision = apply_watch_directory_change(
        saved_dir.as_deref(),
        &input.watch_dir,
        input.watching,
        precheck_warning.is_none(),
    );
    let outcome = match decision {
        WatchDirOutcome::Restarted => {
            port.stop();
            match port.start(Path::new(&input.watch_dir)) {
                Ok(()) => WatchDirOutcome::Restarted,
                Err(error) => WatchDirOutcome::RestartFailed(error.to_string()),
            }
        }
        WatchDirOutcome::RestartPrecheckFailed => {
            // 预检失败：已保存目录/归档，停止监控且不额外提示。
            port.stop();
            WatchDirOutcome::RestartPrecheckFailed
        }
        other => other,
    };
    let notice = match outcome {
        WatchDirOutcome::Saved => WatchApplyNotice::Saved,
        WatchDirOutcome::Restarted => WatchApplyNotice::Restarted,
        WatchDirOutcome::RestartFailed(message) => WatchApplyNotice::RestartFailed(message),
        WatchDirOutcome::RestartPrecheckFailed => {
            WatchApplyNotice::PrecheckWarning(precheck_warning.unwrap_or_default())
        }
        WatchDirOutcome::Invalid => WatchApplyNotice::InvalidDir,
        WatchDirOutcome::Unchanged => WatchApplyNotice::None,
    };
    Ok(WatchApplyOutput {
        archive_dir: synced_archive,
        last_watch_dir: input.watch_dir,
        notice,
    })
}

/// 执行卡片 1 监控配置保存任务：读取最新控件值并在后台按源逻辑写库/重启。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：系统配置页控制器（操作门已占用）。
fn start_watch_apply(controller: &Rc<StartupController>, page: &SystemConfigPage) {
    let Some(window) = controller.window.upgrade() else {
        complete_watch_op(controller, page);
        return;
    };
    let Some((service, services)) = card1_services(controller) else {
        complete_watch_op(controller, page);
        return;
    };
    let global = window.global::<SystemConfigState>();
    let watch_dir = page.watch_dir.borrow().clone();
    let archive_dir = global.get_archive_dir().to_string();
    *page.watch_apply_archive_snapshot.borrow_mut() = archive_dir.clone();
    let archive_enabled = global.get_archive_enabled();
    let tpl = Arc::clone(&services.tpl);
    let sup = Arc::clone(&services.sup);
    let port = Arc::clone(&controller.context.watch_port);
    let last_watch_dir = page.last_watch_dir.borrow().clone();
    let watching = page.watching.get();
    // 在界面线程捕获发起保存时的审计人，后台写库沿用当前登录用户身份。
    let actor = controller.audit_actor();
    let token = next_request_token();
    page.watch_token.set(token);
    controller.spawn_task(
        move || {
            audit::with_actor(&actor, || {
                apply_watch_config(
                    &service,
                    &tpl,
                    &sup,
                    port.as_ref(),
                    WatchApplyInput {
                        watch_dir,
                        archive_dir,
                        archive_enabled,
                        last_watch_dir,
                        watching,
                    },
                )
            })
        },
        move |controller, result| deliver_watch_apply(controller, token, result),
    );
}

/// 处理卡片 1 监控配置保存结果：令牌匹配时回填归档目录、提示或弹预检警告，并继续队列。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起保存时的请求令牌；
/// 形参 `result`：后台保存结果。
fn deliver_watch_apply(
    controller: &Rc<StartupController>,
    token: u64,
    result: Result<WatchApplyOutput, AppError>,
) {
    let _ = with_current_page(controller, |page: &SystemConfigPage| {
        if page.watch_token.get() != token {
            return;
        }
        let window = controller.window.upgrade();
        match result {
            Ok(output) => {
                *page.last_watch_dir.borrow_mut() = output.last_watch_dir;
                if let Some(window) = &window {
                    let global = window.global::<SystemConfigState>();
                    let current_archive = global.get_archive_dir().to_string();
                    let snapshot = page.watch_apply_archive_snapshot.borrow().clone();
                    // 仅在用户未修改归档输入时回写同步后的默认目录，保留更新的手工输入。
                    if should_write_back_archive(&current_archive, &snapshot) {
                        global.set_archive_dir(output.archive_dir.into());
                    }
                }
                match output.notice {
                    WatchApplyNotice::None => {}
                    WatchApplyNotice::InvalidDir => {
                        controller.toast(ToastKind::Warning, WATCH_DIR_INVALID_WARNING);
                    }
                    WatchApplyNotice::Saved => {
                        controller.toast(ToastKind::Success, WATCH_DIR_SAVED_TOAST);
                    }
                    WatchApplyNotice::Restarted => {
                        controller.toast(ToastKind::Success, WATCH_RESTARTED_TOAST);
                    }
                    WatchApplyNotice::RestartFailed(message) => {
                        controller.toast(
                            ToastKind::Error,
                            format!("{WATCH_RESTART_FAILED_PREFIX}{message}"),
                        );
                    }
                    WatchApplyNotice::PrecheckWarning(warning_text) => {
                        // 监控中切换目录预检失败：已保存目录/归档并停止监控，仅弹警告无 toast。
                        open_message(
                            controller,
                            MessageSpec::warning(PRE_WATCH_DIALOG_TITLE, warning_text.as_str()),
                            None,
                        );
                    }
                }
            }
            Err(error) => notify_service_error(controller, "保存监控配置", &error),
        }
        if let Some(window) = &window {
            refresh_watching(controller, window, page);
        }
        complete_watch_op(controller, page);
    });
}

/// 执行归档目录直接保存任务：读取最新归档目录文本并提交后台保存。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：系统配置页控制器（操作门已占用）。
fn start_archive_save(controller: &Rc<StartupController>, page: &SystemConfigPage) {
    let Some(window) = controller.window.upgrade() else {
        complete_watch_op(controller, page);
        return;
    };
    let archive_dir = window
        .global::<SystemConfigState>()
        .get_archive_dir()
        .to_string();
    let Some(service) = system_config_service(controller) else {
        complete_watch_op(controller, page);
        return;
    };
    // 在界面线程捕获发起保存时的审计人：工作线程没有界面线程的线程局部上下文。
    let actor = controller.audit_actor();
    let token = next_request_token();
    page.watch_token.set(token);
    controller.spawn_task(
        move || audit::with_actor(&actor, || service.set_archive_directory(Some(&archive_dir))),
        move |controller, result| deliver_archive_save(controller, token, result),
    );
}

/// 处理归档目录直接保存结果：刷新状态、成功不弹提示，并继续队列。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起保存时的请求令牌；
/// 形参 `result`：后台保存结果。
fn deliver_archive_save(
    controller: &Rc<StartupController>,
    token: u64,
    result: Result<(), AppError>,
) {
    let _ = with_current_page(controller, |page: &SystemConfigPage| {
        if page.watch_token.get() != token {
            return;
        }
        if let Err(error) = result {
            notify_service_error(controller, "保存归档目录", &error);
        }
        if let Some(window) = controller.window.upgrade() {
            refresh_watching(controller, &window, page);
        }
        complete_watch_op(controller, page);
    });
}

/// 卡片 1 启动监控的后台任务：后台校验目录、预检识别基础数据，通过后调用启动函数并持久化开关。
///
/// 形参 `service`：系统配置服务；
/// 形参 `tpl`：标签模板服务；
/// 形参 `sup`：供应商服务；
/// 形参 `port`：文件夹监控端口；
/// 形参 `dir`：监控目录文本。
fn start_watch_task(
    service: &SystemConfigService,
    tpl: &OcrLabelTplService,
    sup: &OcrLabelSupService,
    port: &dyn FolderWatchPort,
    dir: &str,
) -> Result<WatchToggleOutcome, AppError> {
    // 目录校验与文件系统探测放进后台任务，避免 UI 线程阻塞。
    if let Some(error) = watch_start_error(dir) {
        return Ok(WatchToggleOutcome::Invalid(error.to_owned()));
    }
    let has_templates = !tpl.find_enabled()?.is_empty();
    let has_sup = !sup.find_enabled()?.is_empty();
    if let Some(warning) = ocr_precheck_warning(has_templates, has_sup) {
        return Ok(WatchToggleOutcome::PrecheckWarning(warning));
    }
    match start_watch(port, dir, true) {
        WatchStartOutcome::Started => {
            service.set_watch_enabled(true)?;
            Ok(WatchToggleOutcome::Started)
        }
        WatchStartOutcome::Failed(message) => Ok(WatchToggleOutcome::Failed(message)),
        WatchStartOutcome::Invalid(message) => Ok(WatchToggleOutcome::Invalid(message.to_owned())),
        // 预检已在上方完成并传入 true，此分支不可达；保守按启动失败提示。
        WatchStartOutcome::PrecheckFailed => Ok(WatchToggleOutcome::Failed(
            "识别基础数据预检未通过".to_owned(),
        )),
    }
}

/// 处理停止监控任务结果：提示成功、刷新状态，并继续队列。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起任务时的请求令牌；
/// 形参 `result`：后台持久化结果。
fn deliver_watch_stop(
    controller: &Rc<StartupController>,
    token: u64,
    result: Result<(), AppError>,
) {
    let _ = with_current_page(controller, |page: &SystemConfigPage| {
        if page.watch_token.get() != token {
            return;
        }
        match result {
            Ok(()) => controller.toast(ToastKind::Success, WATCH_STOPPED_TOAST),
            Err(error) => notify_service_error(controller, "停止监控", &error),
        }
        if let Some(window) = controller.window.upgrade() {
            refresh_watching(controller, &window, page);
        }
        complete_watch_op(controller, page);
    });
}

/// 处理启动监控任务结果：按结果提示或弹预检警告、刷新状态，并继续队列。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起任务时的请求令牌；
/// 形参 `result`：后台启动结果。
fn deliver_watch_start(
    controller: &Rc<StartupController>,
    token: u64,
    result: Result<WatchToggleOutcome, AppError>,
) {
    let _ = with_current_page(controller, |page: &SystemConfigPage| {
        if page.watch_token.get() != token {
            return;
        }
        match result {
            Ok(WatchToggleOutcome::Started) => {
                controller.toast(ToastKind::Success, WATCH_STARTED_TOAST);
            }
            Ok(WatchToggleOutcome::Failed(message)) => {
                controller.toast(
                    ToastKind::Error,
                    format!("{WATCH_START_FAILED_PREFIX}{message}"),
                );
            }
            Ok(WatchToggleOutcome::Invalid(message)) => {
                controller.toast(ToastKind::Error, message);
            }
            Ok(WatchToggleOutcome::PrecheckWarning(warning_text)) => {
                open_message(
                    controller,
                    MessageSpec::warning(PRE_WATCH_DIALOG_TITLE, warning_text.as_str()),
                    None,
                );
            }
            Err(error) => notify_service_error(controller, "启动监控", &error),
        }
        if let Some(window) = controller.window.upgrade() {
            refresh_watching(controller, &window, page);
        }
        complete_watch_op(controller, page);
    });
}

/// 应用引擎切换结果：更新档位列表与引擎/档位选中下标（页面状态与 Slint 全局同步）。
///
/// 形参 `window`：主窗口实例；
/// 形参 `page`：系统配置页控制器；
/// 形参 `engine_index`：目标引擎在 `OcrEngineType::ALL` 中的下标；
/// 形参 `tiers`：目标引擎支持的档位列表；
/// 形参 `tier`：切换后选中的模型档位。
fn apply_engine_selection(
    window: &AppWindow,
    page: &SystemConfigPage,
    engine_index: i32,
    tiers: Vec<ModelTier>,
    tier: ModelTier,
) {
    let tier_index = tier_display_index(&tiers, tier);
    *page.tier_items.borrow_mut() = tiers.clone();
    page.engine_index.set(engine_index);
    page.tier_index.set(tier_index);
    let global = window.global::<SystemConfigState>();
    global.set_engine_index(engine_index);
    global.set_tier_items(tier_items_model(&tiers));
    global.set_tier_index(tier_index);
}

/// 处理 OCR 引擎切换：读取当前生效档位，按新引擎支持集刷新档位下拉项与选中项。
///
/// 切到 OneOCR 时先回退下拉显示，在后台检测原生文件可用性，任一档位可用才应用切换并
/// 选中可用档位；全部不可用时保持原引擎并提示。PaddleOCR 随应用分发，直接应用切换。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `index`：界面回传的引擎下拉下标（对应 `OcrEngineType::ALL`）。
fn engine_changed(controller: &Rc<StartupController>, index: i32) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let _ = with_current_page(controller, |page: &SystemConfigPage| {
        if !page.is_snapshot_ready() {
            return;
        }
        let Ok(index_usize) = usize::try_from(index) else {
            return;
        };
        let Some(engine) = OcrEngineType::ALL.get(index_usize).copied() else {
            return;
        };
        // 同一引擎重复选中不重置未保存的档位选择。
        if index == page.engine_index.get() {
            return;
        }
        let Some(service) = controller.context.system_config.get() else {
            controller.toast(ToastKind::Error, CONFIG_SERVICES_NOT_READY);
            window
                .global::<SystemConfigState>()
                .set_engine_index(page.engine_index.get());
            return;
        };
        let preferred = service.get_ocr_model_tier_for(engine);
        let (tiers, effective) = tiers_for_engine(engine, preferred);
        if engine == OcrEngineType::OneOcr {
            // 检测完成前先回退下拉显示，避免界面出现尚未验证可用的引擎选中态。
            window
                .global::<SystemConfigState>()
                .set_engine_index(page.engine_index.get());
            let token = next_request_token();
            page.engine_token.set(token);
            let data_dir = controller.context.data_dir.clone();
            controller.spawn_task(
                move || Ok::<_, AppError>(probe_one_ocr_tiers(&data_dir)),
                move |controller, result| {
                    deliver_engine_switch(controller, token, index, tiers, effective, result)
                },
            );
            return;
        }
        apply_engine_selection(&window, page, index, tiers, effective);
    });
}

/// 处理 OneOCR 切换可用性检测结果：可用则应用引擎切换并选中可用档位，否则保持原引擎并提示。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起检测时的请求令牌；
/// 形参 `engine_index`：目标 OneOCR 在 `OcrEngineType::ALL` 中的下标；
/// 形参 `tiers`：OneOCR 支持的档位列表；
/// 形参 `preferred`：优先保留的原档位；
/// 形参 `result`：后台探测得到的可用档位列表。
fn deliver_engine_switch(
    controller: &Rc<StartupController>,
    token: u64,
    engine_index: i32,
    tiers: Vec<ModelTier>,
    preferred: ModelTier,
    result: Result<Vec<ModelTier>, AppError>,
) {
    let _ = with_current_page(controller, |page: &SystemConfigPage| {
        if page.engine_token.get() != token {
            return;
        }
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        let available = match result {
            Ok(available) => available,
            Err(error) => {
                notify_service_error(controller, "检测 OCR 引擎可用性", &error);
                return;
            }
        };
        match select_one_ocr_tier(&available, preferred) {
            Some(tier) => apply_engine_selection(&window, page, engine_index, tiers, tier),
            None => {
                window
                    .global::<SystemConfigState>()
                    .set_engine_index(page.engine_index.get());
                controller.toast(
                    ToastKind::Error,
                    engine_unavailable_text(OcrEngineType::OneOcr, preferred),
                );
            }
        }
    });
}

/// 处理模型档位选择变化：PaddleOCR 档位直接记录当前选中下标；OneOCR 档位先回退下拉
/// 显示并在后台检测该变体原生文件可用性，可用才应用选中，否则保持原档位并提示不可用。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `index`：界面回传的档位下拉下标。
fn tier_changed(controller: &Rc<StartupController>, index: i32) {
    let _ = with_current_page(controller, |page: &SystemConfigPage| {
        if !page.is_snapshot_ready() {
            return;
        }
        let Ok(index_usize) = usize::try_from(index) else {
            return;
        };
        let Some(tier) = page.tier_items.borrow().get(index_usize).copied() else {
            return;
        };
        let engine_is_one_ocr = usize::try_from(page.engine_index.get())
            .ok()
            .and_then(|engine_index| OcrEngineType::ALL.get(engine_index).copied())
            == Some(OcrEngineType::OneOcr);
        if !engine_is_one_ocr {
            page.tier_index.set(index);
            return;
        }
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        // 检测完成前先回退下拉显示，避免界面出现尚未验证可用的档位选中态。
        window
            .global::<SystemConfigState>()
            .set_tier_index(page.tier_index.get());
        let token = next_request_token();
        page.engine_token.set(token);
        let data_dir = controller.context.data_dir.clone();
        controller.spawn_task(
            move || Ok::<_, AppError>(oneocr::is_available(&data_dir, tier)),
            move |controller, result| deliver_tier_check(controller, token, index, tier, result),
        );
    });
}

/// 处理 OneOCR 档位可用性检测结果：可用则应用选中，否则保持原档位并提示不可用。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起检测时的请求令牌；
/// 形参 `index`：目标档位下拉下标；
/// 形参 `tier`：目标档位；
/// 形参 `result`：后台探测结果。
fn deliver_tier_check(
    controller: &Rc<StartupController>,
    token: u64,
    index: i32,
    tier: ModelTier,
    result: Result<bool, AppError>,
) {
    let _ = with_current_page(controller, |page: &SystemConfigPage| {
        if page.engine_token.get() != token {
            return;
        }
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        let global = window.global::<SystemConfigState>();
        match result {
            Ok(true) => {
                page.tier_index.set(index);
                global.set_tier_index(index);
            }
            Ok(false) => {
                global.set_tier_index(page.tier_index.get());
                controller.toast(
                    ToastKind::Error,
                    engine_unavailable_text(OcrEngineType::OneOcr, tier),
                );
            }
            Err(error) => {
                global.set_tier_index(page.tier_index.get());
                notify_service_error(controller, "检测 OCR 模型档位可用性", &error);
            }
        }
    });
}

/// 处理 OCR 引擎与模型档位保存：后台校验可用性后写入配置并提示。
///
/// 形参 `controller`：启动流控制器。
fn engine_save(controller: &Rc<StartupController>) {
    let Some(service) = system_config_service(controller) else {
        return;
    };
    let token = next_request_token();
    let selection = with_current_page(controller, |page: &SystemConfigPage| {
        if !page.is_snapshot_ready() {
            return None;
        }
        let engine_index = usize::try_from(page.engine_index.get()).ok()?;
        let engine = *OcrEngineType::ALL.get(engine_index)?;
        let tier_index = usize::try_from(page.tier_index.get()).ok()?;
        let tier = *page.tier_items.borrow().get(tier_index)?;
        page.engine_token.set(token);
        Some((engine, tier))
    });
    let Some(Some((engine, tier))) = selection else {
        return;
    };
    let data_dir = controller.context.data_dir.clone();
    // 在界面线程捕获发起保存时的审计人，后台写库沿用当前登录用户身份。
    let actor = controller.audit_actor();
    controller.spawn_task(
        move || {
            audit::with_actor(&actor, || -> Result<EngineSaveOutcome, AppError> {
                // OneOCR 可能仅通过 Appx 安装：复用带 Appx 回退的目录发现；Paddle 只校验支持集。
                let available = match engine {
                    OcrEngineType::OneOcr => oneocr::is_available(&data_dir, tier),
                    OcrEngineType::RustPaddleOcr => {
                        service.is_ocr_engine_available(engine, tier, &data_dir)
                    }
                };
                if !available {
                    return Ok(EngineSaveOutcome::Unavailable(engine_unavailable_text(
                        engine, tier,
                    )));
                }
                service.set_ocr_engine_type(engine)?;
                service.set_ocr_model_tier(tier)?;
                Ok(EngineSaveOutcome::Saved)
            })
        },
        move |controller, result| deliver_engine_save(controller, token, result),
    );
}

/// 处理 OCR 引擎保存结果：令牌匹配时提示可用性错误或保存成功。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起保存时的请求令牌；
/// 形参 `result`：后台保存结果。
fn deliver_engine_save(
    controller: &Rc<StartupController>,
    token: u64,
    result: Result<EngineSaveOutcome, AppError>,
) {
    let _ = with_current_page(controller, |page: &SystemConfigPage| {
        if page.engine_token.get() != token {
            return;
        }
        match result {
            Ok(EngineSaveOutcome::Saved) => {
                controller.toast(ToastKind::Success, ENGINE_SAVED_TOAST);
            }
            Ok(EngineSaveOutcome::Unavailable(text)) => {
                controller.toast(ToastKind::Error, text);
            }
            Err(error) => notify_service_error(controller, "保存 OCR 引擎配置", &error),
        }
    });
}

/// 处理二维码净化配置保存：按当前下拉下标写入系统配置并提示。
///
/// 形参 `controller`：启动流控制器。
fn qr_save(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    // 仅接受合法 0/1 下标；未加载或非法下标不写入。
    let Some(sanitize) =
        qr_sanitize_choice(window.global::<SystemConfigState>().get_qr_sanitize_index())
    else {
        return;
    };
    let Some(service) = system_config_service(controller) else {
        return;
    };
    let token = next_request_token();
    let accepted = with_current_page(controller, |page: &SystemConfigPage| {
        if !page.is_snapshot_ready() {
            return false;
        }
        page.qr_token.set(token);
        true
    });
    if accepted != Some(true) {
        return;
    }
    // 在界面线程捕获发起保存时的审计人，后台写库沿用当前登录用户身份。
    let actor = controller.audit_actor();
    controller.spawn_task(
        move || audit::with_actor(&actor, || service.set_qr_content_sanitize(sanitize)),
        move |controller, result| deliver_qr_save(controller, token, result),
    );
}

/// 处理二维码净化配置保存结果：令牌匹配时提示成功或错误。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起保存时的请求令牌；
/// 形参 `result`：后台保存结果。
fn deliver_qr_save(controller: &Rc<StartupController>, token: u64, result: Result<(), AppError>) {
    let _ = with_current_page(controller, |page: &SystemConfigPage| {
        if page.qr_token.get() != token {
            return;
        }
        match result {
            Ok(()) => controller.toast(ToastKind::Success, QR_SAVED_TOAST),
            Err(error) => notify_service_error(controller, "保存二维码识别配置", &error),
        }
    });
}

/// 处理默认打印配置保存：后台写入默认打印机名称，并按选中的模板名称查找主键写入。
///
/// 形参 `controller`：启动流控制器。
fn default_print_save(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let global = window.global::<SystemConfigState>();
    let printer_index = global.get_printer_index();
    let template_index = global.get_template_index();
    let token = next_request_token();
    let selection = with_current_page(controller, |page: &SystemConfigPage| {
        let printers = page.printers.borrow();
        let templates = page.templates.borrow();
        let (printer_name, template_name) = resolve_default_print_selection(
            page.is_snapshot_ready(),
            &printers,
            printer_index,
            &templates,
            template_index,
        )?;
        page.print_token.set(token);
        Some((printer_name, template_name))
    });
    let Some(Some((printer_name, template_name))) = selection else {
        return;
    };
    let Some(service) = system_config_service(controller) else {
        return;
    };
    let pool = controller.context.db_pool.get().cloned();
    // 在界面线程捕获发起保存时的审计人，后台写库沿用当前登录用户身份。
    let actor = controller.audit_actor();
    controller.spawn_task(
        move || {
            audit::with_actor(&actor, || -> Result<(), AppError> {
                service.set_default_printer_name(printer_name.as_deref())?;
                // 源仅在选中模板并按名称命中时写入模板主键；未选模板保持原配置。
                if let Some(template_name) = template_name {
                    let options = load_printer_template_options(pool.as_ref())?;
                    if let Some(id) = template_id_by_name(&options, &template_name) {
                        service.set_default_template_id(Some(id))?;
                    }
                }
                Ok(())
            })
        },
        move |controller, result| deliver_default_print_save(controller, token, result),
    );
}

/// 处理默认打印配置保存结果：令牌匹配时提示成功或错误。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起保存时的请求令牌；
/// 形参 `result`：后台保存结果。
fn deliver_default_print_save(
    controller: &Rc<StartupController>,
    token: u64,
    result: Result<(), AppError>,
) {
    let _ = with_current_page(controller, |page: &SystemConfigPage| {
        if page.print_token.get() != token {
            return;
        }
        match result {
            Ok(()) => controller.toast(ToastKind::Success, DEFAULT_PRINT_SAVED_TOAST),
            Err(error) => notify_service_error(controller, "保存默认打印配置", &error),
        }
    });
}

/// 处理窗口关闭行为保存：选中 1/2 时写入；未配置占位（0）清除键并恢复首次询问。
///
/// 形参 `controller`：启动流控制器。
fn close_action_save(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let index = window
        .global::<SystemConfigState>()
        .get_close_action_index();
    let action = close_action_from_index(index);
    // 仅占位（0）表示清除；其它非法下标忽略。
    if index != 0 && action.is_none() {
        return;
    }
    let Some(service) = system_config_service(controller) else {
        return;
    };
    let token = next_request_token();
    let accepted = with_current_page(controller, |page: &SystemConfigPage| {
        if !page.is_snapshot_ready() {
            return false;
        }
        page.close_token.set(token);
        true
    });
    if accepted != Some(true) {
        return;
    }
    // 在界面线程捕获发起保存时的审计人，后台写库沿用当前登录用户身份。
    let actor = controller.audit_actor();
    controller.spawn_task(
        move || {
            audit::with_actor(&actor, || match action {
                Some(action) => service.set_close_action(action),
                None => service.clear_close_action(),
            })
        },
        move |controller, result| deliver_close_action_save(controller, token, result),
    );
}

/// 处理窗口关闭行为保存结果：成功后无论当前页是否仍在系统配置页都刷新内存关闭行为，
/// 仅最新请求且当前页匹配时提示成功/失败。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起保存时的请求令牌；
/// 形参 `result`：后台保存结果。
fn deliver_close_action_save(
    controller: &Rc<StartupController>,
    token: u64,
    result: Result<(), AppError>,
) {
    match result {
        Ok(()) => {
            // 持久化已生效：内存关闭行为必须同步，不依赖页面是否仍在当前页。
            controller.app_state.refresh_close_action();
            let _ = with_current_page(controller, |page: &SystemConfigPage| {
                if page.close_token.get() == token {
                    controller.toast(ToastKind::Success, CLOSE_ACTION_SAVED_TOAST);
                }
            });
        }
        Err(error) => {
            let shown = with_current_page(controller, |page: &SystemConfigPage| {
                if page.close_token.get() == token {
                    notify_service_error(controller, "保存窗口关闭行为", &error);
                    true
                } else {
                    false
                }
            });
            if shown != Some(true) && matches!(error, AppError::Internal(_)) {
                warn!("保存窗口关闭行为失败：{error}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::rc::Weak;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use ol_core::db::{DbPool, open_pool, run_migrations};
    use ol_core::error::AppError;
    use ol_core::model::{CloseAction, ModelTier, OcrEngineType, PrinterTplOption};
    use ol_core::service::ocr_label_sup::OcrLabelSupService;
    use ol_core::service::ocr_label_tpl::OcrLabelTplService;
    use ol_core::service::system_config::{
        SystemConfigService, WATCH_ARCHIVE_DIRECTORY_KEY, WATCH_ARCHIVE_ENABLED_KEY,
        WATCH_DIRECTORY_KEY,
    };

    use super::*;

    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// 创建本测试独占的临时目录。
    fn temp_dir(label: &str) -> PathBuf {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ol-app-config-{label}-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 删除测试临时目录；文件句柄可能短暂延迟释放，故有限重试。
    fn remove_temp_dir(dir: &Path) {
        for _ in 0..100 {
            if fs::remove_dir_all(dir).is_ok() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        fs::remove_dir_all(dir).unwrap();
    }

    /// 记录启动/停止调用与结果的测试监控端口。
    struct FakeWatchPort {
        /// 当前是否处于监控状态。
        watching: AtomicBool,
        /// 启动调用次数。
        start_calls: AtomicUsize,
        /// 停止调用次数。
        stop_calls: AtomicUsize,
        /// 启动失败消息；`None` 表示启动成功。
        fail_message: Option<&'static str>,
    }

    impl FakeWatchPort {
        /// 创建总是启动成功的端口。
        fn ok() -> Self {
            Self {
                watching: AtomicBool::new(false),
                start_calls: AtomicUsize::new(0),
                stop_calls: AtomicUsize::new(0),
                fail_message: None,
            }
        }

        /// 创建初始处于监控状态的端口。
        fn watching() -> Self {
            Self {
                watching: AtomicBool::new(true),
                start_calls: AtomicUsize::new(0),
                stop_calls: AtomicUsize::new(0),
                fail_message: None,
            }
        }

        /// 创建启动失败的端口。
        fn failing(message: &'static str) -> Self {
            Self {
                watching: AtomicBool::new(false),
                start_calls: AtomicUsize::new(0),
                stop_calls: AtomicUsize::new(0),
                fail_message: Some(message),
            }
        }
    }

    impl FolderWatchPort for FakeWatchPort {
        /// 返回当前监控状态。
        fn is_watching(&self) -> bool {
            self.watching.load(Ordering::SeqCst)
        }

        /// 记录启动调用并按预设结果返回。
        fn start(&self, _dir: &Path) -> Result<(), AppError> {
            self.start_calls.fetch_add(1, Ordering::SeqCst);
            match self.fail_message {
                Some(message) => Err(AppError::internal(message)),
                None => {
                    self.watching.store(true, Ordering::SeqCst);
                    Ok(())
                }
            }
        }

        /// 停止监控并复位状态。
        fn stop(&self) {
            self.stop_calls.fetch_add(1, Ordering::SeqCst);
            self.watching.store(false, Ordering::SeqCst);
        }
    }

    /// 配置域测试夹具：临时 SQLCipher 数据库与系统配置/模板/供应商服务。
    struct TestServices {
        /// 独占临时目录，测试结束清理。
        dir: PathBuf,
        /// 测试数据库连接池，供断言审计字段。
        pool: DbPool,
        /// 系统配置服务。
        service: Arc<SystemConfigService>,
        /// 标签模板服务。
        tpl: OcrLabelTplService,
        /// 供应商服务。
        sup: OcrLabelSupService,
    }

    /// 创建独占临时数据库并构造配置域服务集合。
    ///
    /// 形参 `label`：临时目录用途标识。
    fn setup_services(label: &str) -> TestServices {
        let dir = temp_dir(label);
        let pool = open_pool(&dir.join("config.db"), "file-pass").unwrap();
        {
            let mut conn = pool.get().unwrap();
            run_migrations(&mut conn).unwrap();
        }
        let service = Arc::new(SystemConfigService::new(pool.clone()));
        let tpl = OcrLabelTplService::new(pool.clone(), Arc::clone(&service));
        let sup = OcrLabelSupService::new(pool.clone());
        TestServices {
            dir,
            pool,
            service,
            tpl,
            sup,
        }
    }

    /// 读取指定配置键的创建人与更新人审计字段。
    ///
    /// 形参 `pool`：测试数据库连接池；
    /// 形参 `key`：配置键名。
    fn audit_columns(pool: &DbPool, key: &str) -> (String, String) {
        let conn = pool.get().unwrap();
        conn.query_row(
            "SELECT created_by, updated_by FROM system_config WHERE config_key = ?1",
            [key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    }

    /// 构造最小页面控制器实例，用于验证页面状态层守卫。
    fn test_page() -> SystemConfigPage {
        SystemConfigPage {
            controller: Weak::new(),
            load_state: RefCell::new(SystemConfigLoadState::new()),
            load_in_flight: Cell::new(false),
            load_token: Cell::new(0),
            watch_gate: RefCell::new(OperationGate::new()),
            watch_queue: RefCell::new(WatchQueue::new()),
            watch_token: Cell::new(0),
            watch_apply_archive_snapshot: RefCell::new(String::new()),
            last_watch_dir: RefCell::new(String::new()),
            watch_dir: RefCell::new(String::new()),
            watching: Cell::new(false),
            engine_index: Cell::new(-1),
            tier_items: RefCell::new(Vec::new()),
            tier_index: Cell::new(-1),
            engine_token: Cell::new(0),
            printers: RefCell::new(Vec::new()),
            templates: RefCell::new(Vec::new()),
            qr_token: Cell::new(0),
            print_token: Cell::new(0),
            close_token: Cell::new(0),
        }
    }

    #[test]
    fn should_compute_archive_default_and_follow_rule() {
        assert_eq!(archive_default(""), None);
        assert_eq!(archive_default("   \t"), None);
        assert_eq!(archive_default("\u{3000}"), None);
        assert_eq!(
            archive_default("C:\\watch").as_deref(),
            Some("C:\\watch\\ocred_images")
        );

        let old_default = archive_default("C:\\old").unwrap();
        // 当前归档空白时跟随新监控目录默认值。
        assert_eq!(
            sync_archive_default("D:\\new", "C:\\old", ""),
            "D:\\new\\ocred_images"
        );
        assert_eq!(
            sync_archive_default("D:\\new", "C:\\old", " \t"),
            "D:\\new\\ocred_images"
        );
        // 当前归档等于旧默认值时跟随新默认值。
        assert_eq!(
            sync_archive_default("D:\\new", "C:\\old", &old_default),
            "D:\\new\\ocred_images"
        );
        // 用户手动修改过的归档目录保持不变。
        assert_eq!(
            sync_archive_default("D:\\new", "C:\\old", "E:\\manual"),
            "E:\\manual"
        );
        // 新监控目录空白时保持当前归档不变。
        assert_eq!(
            sync_archive_default("  ", "C:\\old", &old_default),
            old_default
        );
        assert_eq!(
            sync_archive_default("", "C:\\old", "E:\\manual"),
            "E:\\manual"
        );
    }

    #[test]
    fn should_validate_watch_directory_and_decide_start_errors() {
        assert_eq!(watch_start_error(""), Some("请先填写监控目录"));
        assert_eq!(watch_start_error(" \t"), Some("请先填写监控目录"));
        assert_eq!(watch_start_error("\u{3000}"), Some("请先填写监控目录"));
        assert_eq!(
            watch_start_error("C:\\definitely-missing-ol-dir"),
            Some("监控目录不存在")
        );
        assert!(!is_valid_watch_dir(""));
        assert!(!is_valid_watch_dir("C:\\definitely-missing-ol-dir"));

        let dir = temp_dir("watch-valid");
        let dir_text = dir.display().to_string();
        assert!(is_valid_watch_dir(&dir_text));
        assert_eq!(watch_start_error(&dir_text), None);

        // 未变化 → Unchanged（即使监控中）。
        assert_eq!(
            apply_watch_directory_change(Some("C:\\watch"), "C:\\watch", true, true),
            WatchDirOutcome::Unchanged
        );
        // 无效/空白新目录 → Invalid。
        assert_eq!(
            apply_watch_directory_change(Some("C:\\old"), "", false, true),
            WatchDirOutcome::Invalid
        );
        assert_eq!(
            apply_watch_directory_change(Some("C:\\old"), "C:\\missing-dir", false, true),
            WatchDirOutcome::Invalid
        );
        // 未监控有效目录 → Saved。
        assert_eq!(
            apply_watch_directory_change(Some("C:\\old"), &dir_text, false, true),
            WatchDirOutcome::Saved
        );
        // 监控中预检失败 → RestartPrecheckFailed。
        assert_eq!(
            apply_watch_directory_change(Some("C:\\old"), &dir_text, true, false),
            WatchDirOutcome::RestartPrecheckFailed
        );
        // 监控中预检通过 → Restarted。
        assert_eq!(
            apply_watch_directory_change(Some("C:\\old"), &dir_text, true, true),
            WatchDirOutcome::Restarted
        );

        remove_temp_dir(&dir);
    }

    #[test]
    fn should_build_ocr_precheck_warning_text_and_start_watch() {
        assert_eq!(ocr_precheck_warning(true, true), None);
        let prefix =
            "识别所需的基础数据未维护完整,启动后所有图片均会识别失败。请先补全以下数据:\n\n";
        let template_line = "· 启用的标签模板为空,请先在「智标OCR > 标签模板」维护模板与规则\n";
        let sup_line = "· 启用的供应商为空,请先在「智标OCR > 供应商」维护供应商";
        assert_eq!(
            ocr_precheck_warning(false, true),
            Some(format!("{prefix}{template_line}"))
        );
        assert_eq!(
            ocr_precheck_warning(true, false),
            Some(format!("{prefix}{sup_line}"))
        );
        assert_eq!(
            ocr_precheck_warning(false, false),
            Some(format!("{prefix}{template_line}{sup_line}"))
        );

        let dir = temp_dir("start-watch");
        let dir_text = dir.display().to_string();

        let port = FakeWatchPort::ok();
        assert_eq!(
            start_watch(&port, "", true),
            WatchStartOutcome::Invalid("请先填写监控目录")
        );
        assert_eq!(port.start_calls.load(Ordering::SeqCst), 0);

        assert_eq!(
            start_watch(&port, "C:\\missing-dir", true),
            WatchStartOutcome::Invalid("监控目录不存在")
        );
        assert_eq!(port.start_calls.load(Ordering::SeqCst), 0);

        // 预检失败：不调用监控端口。
        assert_eq!(
            start_watch(&port, &dir_text, false),
            WatchStartOutcome::PrecheckFailed
        );
        assert_eq!(port.start_calls.load(Ordering::SeqCst), 0);
        assert!(!port.is_watching());

        // 预检通过：调用端口启动成功。
        assert_eq!(
            start_watch(&port, &dir_text, true),
            WatchStartOutcome::Started
        );
        assert_eq!(port.start_calls.load(Ordering::SeqCst), 1);
        assert!(port.is_watching());

        // 端口启动失败：携带端口错误消息。
        let failing = FakeWatchPort::failing("端口拒绝启动");
        assert_eq!(
            start_watch(&failing, &dir_text, true),
            WatchStartOutcome::Failed("端口拒绝启动".to_owned())
        );
        assert_eq!(failing.start_calls.load(Ordering::SeqCst), 1);

        remove_temp_dir(&dir);
    }

    #[test]
    fn should_sync_tiers_and_build_engine_unavailable_text() {
        assert_eq!(
            tiers_for_engine(OcrEngineType::RustPaddleOcr, ModelTier::Photos),
            (
                vec![ModelTier::V6Tiny, ModelTier::V6Small, ModelTier::V6Medium],
                ModelTier::V6Small
            )
        );
        assert_eq!(
            tiers_for_engine(OcrEngineType::OneOcr, ModelTier::V6Tiny),
            (
                vec![ModelTier::SnippingTool, ModelTier::Photos],
                ModelTier::SnippingTool
            )
        );
        assert_eq!(
            tiers_for_engine(OcrEngineType::OneOcr, ModelTier::Photos),
            (
                vec![ModelTier::SnippingTool, ModelTier::Photos],
                ModelTier::Photos
            )
        );
        assert_eq!(
            tiers_for_engine(OcrEngineType::RustPaddleOcr, ModelTier::V6Medium),
            (
                vec![ModelTier::V6Tiny, ModelTier::V6Small, ModelTier::V6Medium],
                ModelTier::V6Medium
            )
        );
        assert_eq!(
            engine_unavailable_text(OcrEngineType::OneOcr, ModelTier::SnippingTool),
            "当前环境未找到 OneOCR（SnippingTool）所需的 OCR 原生文件"
        );
        assert_eq!(
            engine_unavailable_text(OcrEngineType::RustPaddleOcr, ModelTier::V6Small),
            "当前环境未找到 PaddleOCR（V6_SMALL（平衡））所需的 OCR 原生文件"
        );
    }

    #[test]
    fn should_select_one_ocr_tier_from_available_variants() {
        // 原档位可用时保持原档位。
        assert_eq!(
            select_one_ocr_tier(&[ModelTier::SnippingTool], ModelTier::SnippingTool),
            Some(ModelTier::SnippingTool)
        );
        assert_eq!(
            select_one_ocr_tier(&[ModelTier::Photos], ModelTier::Photos),
            Some(ModelTier::Photos)
        );
        // 原档位不可用但另一变体可用时自动改选可用档位。
        assert_eq!(
            select_one_ocr_tier(&[ModelTier::Photos], ModelTier::SnippingTool),
            Some(ModelTier::Photos)
        );
        assert_eq!(
            select_one_ocr_tier(&[ModelTier::SnippingTool], ModelTier::Photos),
            Some(ModelTier::SnippingTool)
        );
        // 非 OneOCR 档位不算可用；全部不可用时返回 None（拒绝切换）。
        assert_eq!(
            select_one_ocr_tier(&[ModelTier::V6Small], ModelTier::SnippingTool),
            None
        );
        assert_eq!(select_one_ocr_tier(&[], ModelTier::SnippingTool), None);
    }

    #[test]
    fn should_probe_one_ocr_available_tiers_in_supported_order() {
        assert_eq!(
            probe_one_ocr_available(|_| true),
            vec![ModelTier::SnippingTool, ModelTier::Photos]
        );
        assert_eq!(
            probe_one_ocr_available(|tier| tier == ModelTier::SnippingTool),
            vec![ModelTier::SnippingTool]
        );
        assert_eq!(
            probe_one_ocr_available(|tier| tier == ModelTier::Photos),
            vec![ModelTier::Photos]
        );
        // 只有 Paddle 档位命中的判定不算 OneOCR 可用。
        assert!(probe_one_ocr_available(|tier| tier == ModelTier::V6Small).is_empty());
        assert!(probe_one_ocr_available(|_| false).is_empty());
    }

    #[test]
    fn should_probe_one_ocr_tiers_from_packaged_native_files() {
        // 两个变体的三件套都随应用分发在数据目录时，探测不触发 Appx 查询。
        let dir = temp_dir("oneocr-probe");
        for variant in ["SnippingTool", "Photos"] {
            let native = dir.join("oneocr").join(variant);
            fs::create_dir_all(&native).unwrap();
            for file in ["oneocr.dll", "oneocr.onemodel", "onnxruntime.dll"] {
                fs::write(native.join(file), b"").unwrap();
            }
        }
        assert_eq!(
            probe_one_ocr_tiers(&dir),
            vec![ModelTier::SnippingTool, ModelTier::Photos]
        );
        remove_temp_dir(&dir);
    }

    #[test]
    fn should_compute_dialog_initial_dirs() {
        let root = temp_dir("dialog-dirs");
        let archive = root.join("archive");
        let watch = root.join("watch");
        let parent = root.join("parent");
        let parent_child = parent.join("child");
        fs::create_dir_all(&archive).unwrap();
        fs::create_dir_all(&watch).unwrap();
        fs::create_dir_all(&parent).unwrap();

        let archive_text = archive.display().to_string();
        let watch_text = watch.display().to_string();
        let missing_text = root.join("missing").display().to_string();
        let missing_child_text = root.join("missing").join("child").display().to_string();

        assert_eq!(watch_dialog_initial_dir(""), None);
        assert_eq!(watch_dialog_initial_dir("   "), None);
        assert_eq!(watch_dialog_initial_dir(&missing_text), None);
        assert_eq!(watch_dialog_initial_dir(&watch_text), Some(watch.clone()));

        // 当前归档目录存在 → 它本身，优先于监控目录。
        assert_eq!(
            archive_dialog_initial_dir(&archive_text, &watch_text),
            Some(archive.clone())
        );
        // 归档目录不存在但父目录存在 → 父目录，优先于监控目录。
        assert_eq!(
            archive_dialog_initial_dir(&parent_child.display().to_string(), &watch_text),
            Some(parent.clone())
        );
        // 归档输入为空白 → 回退监控目录。
        assert_eq!(
            archive_dialog_initial_dir("", &watch_text),
            Some(watch.clone())
        );
        assert_eq!(
            archive_dialog_initial_dir("   ", &watch_text),
            Some(watch.clone())
        );
        // 空白输入视为无；父目录与监控目录都不存在时返回 None。
        assert_eq!(archive_dialog_initial_dir("", ""), None);
        assert_eq!(archive_dialog_initial_dir("  ", "  "), None);
        assert_eq!(
            archive_dialog_initial_dir(&missing_child_text, &missing_text),
            None
        );

        remove_temp_dir(&root);
    }

    #[test]
    fn should_expose_system_config_toast_texts() {
        assert_eq!(WATCH_STOPPED_TOAST, "监控已停止");
        assert_eq!(WATCH_STARTED_TOAST, "监控已启动");
        assert_eq!(WATCH_START_FAILED_PREFIX, "监控启动失败: ");
        assert_eq!(WATCH_DIR_SAVED_TOAST, "监听目录已保存");
        assert_eq!(WATCH_RESTARTED_TOAST, "监控目录已更新并重启");
        assert_eq!(WATCH_RESTART_FAILED_PREFIX, "监控重启失败: ");
        assert_eq!(WATCH_DIR_INVALID_WARNING, "监控目录无效，未保存");
        assert_eq!(ENGINE_SAVED_TOAST, "OCR 引擎与模型档位已保存");
        assert_eq!(QR_SAVED_TOAST, "二维码识别配置已保存");
        assert_eq!(DEFAULT_PRINT_SAVED_TOAST, "默认打印配置已保存");
        assert_eq!(CLOSE_ACTION_SAVED_TOAST, "窗口关闭行为已保存");
        assert_eq!(PRE_WATCH_DIALOG_TITLE, "无法启动监控");
        assert_eq!(
            format!("{WATCH_START_FAILED_PREFIX}文件夹监控模块尚未接入"),
            "监控启动失败: 文件夹监控模块尚未接入"
        );
        assert_eq!(
            format!("{WATCH_RESTART_FAILED_PREFIX}目录不可访问"),
            "监控重启失败: 目录不可访问"
        );
        assert_eq!(CLOSE_ACTION_PROMPT, "未设置（每次点 × 询问）");
        assert_eq!(
            QR_SANITIZE_HELP,
            "启用后剥离码内容中的控制字符与零宽字符（如 GS1 分隔符，界面显示为方框）；禁用则保留原始内容"
        );
        assert_eq!(
            CLOSE_ACTION_HELP,
            "点击标题栏 × 时应用的默认行为，改变后下次点 × 即按新默认执行。"
        );
        assert_eq!(WATCH_BROWSE_TITLE, "选择监控文件夹");
        assert_eq!(ARCHIVE_BROWSE_TITLE, "选择归档目录");

        // 关闭行为选项映射：未配置（下标 0）不可保存、无提示；1/2 对应具体关闭行为。
        assert_eq!(close_action_from_index(0), None);
        assert_eq!(
            close_action_from_index(1).map(|action| action.as_str()),
            Some("HIDE_TO_TRAY")
        );
        assert_eq!(
            close_action_from_index(2).map(|action| action.as_str()),
            Some("EXIT")
        );
        assert_eq!(close_action_from_index(-1), None);
        assert_eq!(close_action_from_index(3), None);

        assert_eq!(qr_sanitize_index(true), 0);
        assert_eq!(qr_sanitize_index(false), 1);
    }

    #[test]
    fn should_describe_close_action_mapping() {
        assert_eq!(close_action_index(None), 0);
        assert_eq!(close_action_index(Some(CloseAction::HideToTray)), 1);
        assert_eq!(close_action_index(Some(CloseAction::Exit)), 2);
        assert_eq!(close_action_from_index(1), Some(CloseAction::HideToTray));
        assert_eq!(close_action_from_index(2), Some(CloseAction::Exit));
        assert_eq!(close_action_from_index(0), None);
    }

    #[test]
    fn should_reject_watch_operations_while_busy() {
        let mut gate = OperationGate::new();
        assert!(!gate.is_busy());

        // 首次操作占用操作门。
        assert!(gate.try_begin());
        assert!(gate.is_busy());
        // 保存/启停任务进行中再次触发：忽略新操作。
        assert!(!gate.try_begin());
        assert!(!gate.try_begin());

        // 后台任务回调 finish() 后恢复可执行。
        gate.finish();
        assert!(!gate.is_busy());
        assert!(gate.try_begin());
        assert!(gate.is_busy());
        gate.finish();
        assert!(!gate.is_busy());
    }

    #[test]
    fn should_queue_watch_operations_when_gate_busy() {
        let mut gate = OperationGate::new();
        let mut queue = WatchQueue::new();

        // 模拟输入框失焦保存占用操作门。
        assert!(gate.try_begin());
        // 忙时归档开关/重复保存合并为一次 Apply，启停点击逐条保留不丢失。
        queue.enqueue(WatchOp::Apply);
        queue.enqueue(WatchOp::Apply);
        queue.enqueue(WatchOp::Toggle);
        queue.enqueue(WatchOp::Toggle);
        queue.enqueue(WatchOp::SaveArchive);
        // 队尾 SaveArchive 后的 Apply 覆盖归档保存（Apply 执行时读取最新值）。
        queue.enqueue(WatchOp::Apply);
        assert_eq!(queue.pop_next(), Some(WatchOp::Apply));
        assert_eq!(queue.pop_next(), Some(WatchOp::Toggle));
        assert_eq!(queue.pop_next(), Some(WatchOp::Toggle));
        assert_eq!(queue.pop_next(), Some(WatchOp::Apply));
        assert_eq!(queue.pop_next(), None);

        // 队尾已有 Apply 时覆盖归档目录保存，不重复入队。
        queue.enqueue(WatchOp::Apply);
        queue.enqueue(WatchOp::SaveArchive);
        queue.enqueue(WatchOp::SaveArchive);
        assert_eq!(queue.pop_next(), Some(WatchOp::Apply));
        assert_eq!(queue.pop_next(), None);

        // 当前任务回调 finish 后可继续执行队首操作。
        gate.finish();
        assert!(!gate.is_busy());
        assert!(gate.try_begin());
        assert!(gate.is_busy());
    }

    #[test]
    fn should_block_saves_before_snapshot_and_reject_invalid_selections() {
        let printers = vec!["Zebra".to_owned()];
        let templates = vec![PrinterTplOption {
            id: 7,
            name: "T1".to_owned(),
        }];

        // 快照未就绪：默认打印保存解析返回 None（拦截写入）。
        assert_eq!(
            resolve_default_print_selection(false, &printers, 0, &templates, 0),
            None
        );
        // 快照就绪但下标非法：返回 None（拦截写入）。
        assert_eq!(
            resolve_default_print_selection(true, &printers, -2, &templates, 0),
            None
        );
        assert_eq!(
            resolve_default_print_selection(true, &printers, 99, &templates, 0),
            None
        );
        assert_eq!(
            resolve_default_print_selection(true, &printers, 0, &templates, -2),
            None
        );
        assert_eq!(
            resolve_default_print_selection(true, &printers, 0, &templates, 99),
            None
        );
        // -1 表示未选：打印机清除、模板保持原配置。
        assert_eq!(
            resolve_default_print_selection(true, &printers, -1, &templates, -1),
            Some((None, None))
        );
        assert_eq!(
            resolve_default_print_selection(true, &printers, 0, &templates, 0),
            Some((Some("Zebra".to_owned()), Some("T1".to_owned())))
        );

        // QR 仅接受 0/1 合法下标；非法下标不写入。
        assert_eq!(qr_sanitize_choice(0), Some(true));
        assert_eq!(qr_sanitize_choice(1), Some(false));
        assert_eq!(qr_sanitize_choice(-1), None);
        assert_eq!(qr_sanitize_choice(2), None);

        // 快照加载状态：失败保持未就绪可重试，成功后幂等。
        assert!(can_start_snapshot_load(false, false));
        assert!(!can_start_snapshot_load(false, true));
        assert!(!can_start_snapshot_load(true, false));
        let page = test_page();
        assert!(!page.is_snapshot_ready());
        page.load_state.borrow_mut().mark_loaded();
        assert!(page.is_snapshot_ready());
        // 加载失败后清除就绪标志，重试成功恢复。
        page.load_state.borrow_mut().mark_failed("boom");
        assert!(!page.is_snapshot_ready());
        page.load_state.borrow_mut().begin_retry();
        assert!(!page.is_snapshot_ready());
        page.load_state.borrow_mut().mark_loaded();
        assert!(page.is_snapshot_ready());
    }

    #[test]
    fn should_expose_load_error_and_clear_on_retry() {
        let mut state = SystemConfigLoadState::Loaded;
        state.mark_failed("boom");
        assert_eq!(state.error_text(), Some("boom"));
        state.begin_retry();
        assert_eq!(state.error_text(), None);
    }

    #[test]
    fn should_retain_saved_default_printer_outside_lister() {
        // 保存名不在系统打印机列表（P1 列表为空）时仍追加为候选并回显。
        let candidates = printer_candidates(&[], Some("Legacy Printer"));
        assert_eq!(candidates, vec!["Legacy Printer".to_owned()]);

        // 仅改模板保存时仍按已保存名称写入，不当作未选清除。
        let templates = vec![PrinterTplOption {
            id: 3,
            name: "Tpl".to_owned(),
        }];
        let resolved = resolve_default_print_selection(true, &candidates, 0, &templates, 0);
        assert_eq!(
            resolved,
            Some((Some("Legacy Printer".to_owned()), Some("Tpl".to_owned())))
        );

        // 列表中已有同名打印机不重复追加；空白/缺失保存名不追加。
        let listed = vec!["Zebra".to_owned(), "Alpha".to_owned()];
        assert_eq!(printer_candidates(&listed, Some("Zebra")), listed);
        assert_eq!(printer_candidates(&listed, Some("  ")), listed);
        assert_eq!(printer_candidates(&listed, None), listed);

        // 混合候选列表：旧名位于追加位置，选中下标回显旧名并保留。
        let mixed = printer_candidates(&listed, Some("Legacy"));
        assert_eq!(mixed.last().map(String::as_str), Some("Legacy"));
        let index = i32::try_from(mixed.iter().position(|name| name == "Legacy").unwrap()).unwrap();
        assert_eq!(
            resolve_default_print_selection(true, &mixed, index, &[], -1),
            Some((Some("Legacy".to_owned()), None))
        );
    }

    #[test]
    fn should_return_precheck_warning_when_restarting_watch_missing_ocr_data() {
        let fixture = setup_services("watch-precheck");
        let target = temp_dir("watch-precheck-target");
        let old_dir = target.join("old");
        let new_dir = target.join("new");
        fs::create_dir_all(&old_dir).unwrap();
        fs::create_dir_all(&new_dir).unwrap();
        let old_text = old_dir.display().to_string();
        let new_text = new_dir.display().to_string();
        fixture.service.set_watch_directory(&old_text).unwrap();
        let old_default = archive_default(&old_text).unwrap();
        fixture
            .service
            .set_archive_directory(Some(&old_default))
            .unwrap();

        let port = FakeWatchPort::watching();
        let output = apply_watch_config(
            &fixture.service,
            &fixture.tpl,
            &fixture.sup,
            &port,
            WatchApplyInput {
                watch_dir: new_text.clone(),
                archive_dir: String::new(),
                archive_enabled: true,
                last_watch_dir: old_text,
                watching: true,
            },
        )
        .unwrap();

        // 预检失败仍保存新目录与归档默认值、停止监控、不启动，并携带完整警告文案。
        let expected_warning = ocr_precheck_warning(false, false).unwrap();
        match output.notice {
            WatchApplyNotice::PrecheckWarning(text) => assert_eq!(text, expected_warning),
            _ => panic!("监控中预检失败应返回 PrecheckWarning"),
        }
        let expected_archive = archive_default(&new_text).unwrap();
        assert_eq!(output.archive_dir, expected_archive);
        assert_eq!(output.last_watch_dir, new_text);
        assert_eq!(
            fixture.service.get_watch_directory().as_deref(),
            Some(new_text.as_str())
        );
        assert_eq!(
            fixture.service.get_archive_directory().as_deref(),
            Some(expected_archive.as_str())
        );
        assert!(fixture.service.is_archive_enabled());
        assert!(!port.is_watching());
        assert_eq!(port.stop_calls.load(Ordering::SeqCst), 1);
        assert_eq!(port.start_calls.load(Ordering::SeqCst), 0);

        let fixture_dir = fixture.dir.clone();
        drop(fixture);
        remove_temp_dir(&fixture_dir);
        remove_temp_dir(&target);
    }

    #[test]
    fn should_validate_watch_directory_inside_start_watch_task() {
        let fixture = setup_services("watch-task");
        let port = FakeWatchPort::ok();

        // 目录校验在后台任务内最先执行，先于预检且不启动端口。
        assert_eq!(
            start_watch_task(&fixture.service, &fixture.tpl, &fixture.sup, &port, "  ").unwrap(),
            WatchToggleOutcome::Invalid("请先填写监控目录".to_owned())
        );
        assert_eq!(
            start_watch_task(
                &fixture.service,
                &fixture.tpl,
                &fixture.sup,
                &port,
                "C:\\definitely-missing-ol-dir"
            )
            .unwrap(),
            WatchToggleOutcome::Invalid("监控目录不存在".to_owned())
        );
        assert_eq!(port.start_calls.load(Ordering::SeqCst), 0);

        // 有效目录但启用数据缺失：返回预检警告，不启动端口。
        let target = temp_dir("watch-task-valid");
        let outcome = start_watch_task(
            &fixture.service,
            &fixture.tpl,
            &fixture.sup,
            &port,
            &target.display().to_string(),
        )
        .unwrap();
        assert!(matches!(outcome, WatchToggleOutcome::PrecheckWarning(_)));
        assert_eq!(port.start_calls.load(Ordering::SeqCst), 0);

        let fixture_dir = fixture.dir.clone();
        drop(fixture);
        remove_temp_dir(&fixture_dir);
        remove_temp_dir(&target);
    }

    #[test]
    fn should_save_valid_watch_directory_and_sync_archive_default() {
        let fixture = setup_services("watch-apply-saved");
        let target = temp_dir("watch-apply-saved-target");
        let new_dir = target.join("new");
        fs::create_dir_all(&new_dir).unwrap();
        let new_text = new_dir.display().to_string();
        let old_text = "C:\\old".to_owned();
        let old_default = archive_default(&old_text).unwrap();
        fixture.service.set_watch_directory(&old_text).unwrap();
        fixture
            .service
            .set_archive_directory(Some(&old_default))
            .unwrap();

        let port = FakeWatchPort::ok();
        let output = apply_watch_config(
            &fixture.service,
            &fixture.tpl,
            &fixture.sup,
            &port,
            WatchApplyInput {
                watch_dir: new_text.clone(),
                archive_dir: old_default,
                archive_enabled: false,
                last_watch_dir: old_text,
                watching: false,
            },
        )
        .unwrap();

        let expected_archive = archive_default(&new_text).unwrap();
        match output.notice {
            WatchApplyNotice::Saved => {}
            _ => panic!("未监控有效目录变化应返回 Saved"),
        }
        assert_eq!(output.archive_dir, expected_archive);
        assert_eq!(
            fixture.service.get_watch_directory().as_deref(),
            Some(new_text.as_str())
        );
        assert_eq!(
            fixture.service.get_archive_directory().as_deref(),
            Some(expected_archive.as_str())
        );
        assert!(!fixture.service.is_archive_enabled());
        assert_eq!(port.start_calls.load(Ordering::SeqCst), 0);
        assert_eq!(port.stop_calls.load(Ordering::SeqCst), 0);

        let fixture_dir = fixture.dir.clone();
        drop(fixture);
        remove_temp_dir(&fixture_dir);
        remove_temp_dir(&target);
    }

    #[test]
    fn should_record_current_actor_for_watch_config_writes() {
        let fixture = setup_services("watch-apply-actor");
        let target = temp_dir("watch-apply-actor-target");
        let new_dir = target.join("new");
        fs::create_dir_all(&new_dir).unwrap();
        let new_text = new_dir.display().to_string();
        let port = FakeWatchPort::ok();

        // 模拟后台任务以捕获的登录用户上下文执行监控配置保存。
        let output = audit::with_actor("alice", || {
            apply_watch_config(
                &fixture.service,
                &fixture.tpl,
                &fixture.sup,
                &port,
                WatchApplyInput {
                    watch_dir: new_text,
                    archive_dir: String::new(),
                    archive_enabled: true,
                    last_watch_dir: "C:\\old".to_owned(),
                    watching: false,
                },
            )
        })
        .unwrap();
        assert!(matches!(output.notice, WatchApplyNotice::Saved));

        // 监控配置的三项写库均记录当前审计人，而非回落为 system。
        for key in [
            WATCH_ARCHIVE_ENABLED_KEY,
            WATCH_ARCHIVE_DIRECTORY_KEY,
            WATCH_DIRECTORY_KEY,
        ] {
            assert_eq!(
                audit_columns(&fixture.pool, key),
                ("alice".to_owned(), "alice".to_owned()),
                "配置键 {key} 的审计人应为当前用户"
            );
        }

        let fixture_dir = fixture.dir.clone();
        drop(fixture);
        remove_temp_dir(&fixture_dir);
        remove_temp_dir(&target);
    }

    #[test]
    fn should_preserve_newer_archive_input_when_apply_result_arrives() {
        // 输入未变化时允许回写同步后的归档目录。
        assert!(should_write_back_archive(
            "C:\\watch\\ocred_images",
            "C:\\watch\\ocred_images"
        ));
        // 用户已输入新归档目录（不同于发起任务时的快照）时不回写，保留最新输入。
        assert!(!should_write_back_archive(
            "C:\\new-archive",
            "C:\\watch\\ocred_images"
        ));
        // 表单已清空输入时同样不回写。
        assert!(!should_write_back_archive("", "C:\\watch\\ocred_images"));
        assert!(should_write_back_archive("", ""));
    }

    #[test]
    fn should_keep_system_config_and_shared_dialog_visual_contract() {
        let page = include_str!("../../ui/pages/system_config.slint").replace("\r\n", "\n");
        assert!(page.contains("PageContainer {"));
        assert!(page.contains("full-size: false"));
        assert!(page.contains("Theme.font-title-4"));
        assert!(page.contains("PopupWindow"));
        assert!(page.contains("FeatherIcons.help_circle"));
        assert!(page.contains("FeatherIcons.folder"));
        assert!(page.contains("FeatherIcons.save"));
        assert!(page.contains("FeatherIcons.refresh_cw"));
        assert!(page.contains("SystemConfigState.load-error"));
        assert!(page.contains("SystemConfigState.retry-load"));
        assert!(!page.contains("Tooltip"));
        // 内容溢出时显示可见纵向滚动条，且聚焦卡片会滚入视口（P-316 修复）。
        assert!(page.contains("TableScrollBar"));
        assert!(page.contains("vbar-visible: cards.preferred-height > flick.height"));
        assert!(page.contains("ensure-card-visible(watch-card.y, watch-card.height)"));
        assert!(page.contains("ensure-card-visible(close-card.y, close-card.height)"));
        // 高缩放/窄内容宽度下卡片行标签上移、双列字段改单列（200% 不压缩控件）。
        assert!(page.contains("component ConfigRow"));
        assert!(page.contains("property <bool> narrow: root.width < Theme.page-max-width + Theme.page-padding-restricted * 2;"));
        // OCR 引擎与档位下拉临时禁用；后续把 ocr-selection-enabled 改为 true 即恢复可选。
        assert!(page.contains("property <bool> ocr-selection-enabled: false;"));
        assert!(
            page.contains("enabled: root.ocr-selection-enabled && SystemConfigState.config-ready;")
        );
        assert!(page.contains("label: \"识别引擎\";"));
        assert!(page.contains("label: \"默认打印机\";"));
        // 关闭图形统一为 Inter 覆盖的乘号（U+00D7），不再使用缺字方框的 U+2715。
        assert!(!page.contains('\u{2715}'));
        assert!(page.contains("每次点 \u{00d7} 询问"));

        let message = include_str!("../../ui/dialogs/message_dialog.slint").replace("\r\n", "\n");
        assert!(message.contains("drop-shadow-blur: Theme.shadow-blur-3"));
        assert!(message.contains("FeatherIcons.alert_triangle"));
        assert!(message.contains("FeatherIcons.alert_octagon"));
        assert!(!message.contains("⚠"));
        assert!(!message.contains("alignment: start"));

        let about = include_str!("../../ui/dialogs/about_dialog.slint").replace("\r\n", "\n");
        assert!(about.contains("FeatherIcons.x"));
        assert!(about.contains("FeatherIcons.info"));
        assert!(about.contains("Theme.font-title-4"));
        assert!(about.contains("drop-shadow-blur: Theme.shadow-blur-3"));
        assert!(about.contains("small: true"));

        let preview =
            include_str!("../../ui/dialogs/image_preview_dialog.slint").replace("\r\n", "\n");
        assert!(preview.contains("FeatherIcons.x"));
        assert!(preview.contains("Theme.radius-card"));
        assert!(preview.contains("drop-shadow-blur: Theme.shadow-blur-3"));
        assert!(preview.contains("close-button.take-focus"));
    }
}
