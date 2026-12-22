//! 滚动日志写入器与全局日志初始化。
//!
//! 设计目标：与既有 logback 日志契约保持一致——活动文件 `optilabel.log` 持续追加，
//! 按「自然日 + 单文件大小」滚动为 gzip 历史文件 `optilabel.{yyyy-MM-dd}.{i}.log.gz`，
//! 并按保留天数与总量上限自动清理。滚动与清理全部内聚在写入器中，
//! 调用方只需通过 [`std::io::Write`] 写入字节。
//!
//! 关键约束：Windows 下删除被打开的文件会失败，因此滚动时先关闭活动文件句柄，
//! 压缩完成后再删除原文件并重新打开；`tracing` 文件层通过互斥锁串行化多线程写入。

use std::fmt;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::SystemTime;

use chrono::{DateTime, Local, NaiveDate};
use flate2::Compression;
use flate2::write::GzEncoder;
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::format::{DefaultFields, FormatEvent, Writer};
use tracing_subscriber::fmt::time::FormatTime;
use tracing_subscriber::fmt::{FmtContext, MakeWriter};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt;

use crate::error::AppError;

/// 活动日志文件名。
const LOG_FILE_NAME: &str = "optilabel.log";

/// 滚动日志文件名前缀（完整形态 `optilabel.yyyy-MM-dd.i.log.gz`）。
const ROLLED_PREFIX: &str = "optilabel.";

/// 滚动日志文件名后缀。
const ROLLED_SUFFIX: &str = ".log.gz";

/// 单文件默认上限：10MB。
const DEFAULT_MAX_BYTES: u64 = 10 * 1024 * 1024;

/// 滚动日志默认保留天数：30 天。
const DEFAULT_KEEP_DAYS: i64 = 30;

/// 滚动日志默认总量上限：500MB。
const DEFAULT_MAX_TOTAL_BYTES: u64 = 500 * 1024 * 1024;

/// 滚动策略：单文件上限、保留天数与滚动文件总量上限。
#[derive(Debug, Clone, Copy)]
pub struct RollingPolicy {
    /// 活动文件达到该字节数后立即滚动。
    pub max_bytes: u64,
    /// 滚动日志按日期保留的天数，超过该天数的文件在清理时删除。
    pub keep_days: i64,
    /// 所有滚动日志的总字节上限，超出后从最旧的文件开始删除。
    pub max_total_bytes: u64,
}

impl Default for RollingPolicy {
    /// 返回契约默认值：10MB、30 天、500MB。
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_BYTES,
            keep_days: DEFAULT_KEEP_DAYS,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
        }
    }
}

/// 滚动日志文件的元信息。
struct RolledFile {
    /// 文件完整路径。
    path: PathBuf,
    /// 文件名中携带的日期。
    date: NaiveDate,
    /// 同一天内的滚动序号。
    index: u32,
    /// 文件字节数。
    size: u64,
}

/// 解析滚动日志文件名，返回日期与序号；不符合命名约定时返回 `None`。
///
/// 形参 `name`：目录项的文件名字符串。
fn parse_rolled_name(name: &str) -> Option<(NaiveDate, u32)> {
    let stem = name
        .strip_prefix(ROLLED_PREFIX)?
        .strip_suffix(ROLLED_SUFFIX)?;
    let (date_text, index_text) = stem.rsplit_once('.')?;
    let date = NaiveDate::parse_from_str(date_text, "%Y-%m-%d").ok()?;
    let index = index_text.parse::<u32>().ok()?;
    Some((date, index))
}

/// 列出目录中符合命名约定的滚动日志。
///
/// 读取失败的目录项与缺失元信息的文件会被忽略（清理为尽力而为，不阻断写入）。
///
/// 形参 `dir`：日志目录。
fn list_rolled_files(dir: &Path) -> Vec<RolledFile> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let (date, index) = parse_rolled_name(name.to_str()?)?;
            let size = entry.metadata().ok()?.len();
            Some(RolledFile {
                path: entry.path(),
                date,
                index,
                size,
            })
        })
        .collect()
}

/// 推导活动日志内容所属的本地日期。
///
/// 活动文件非空且修改时间可读时使用修改时间对应的本地日期，
/// 使上次运行遗留的日志在跨天后的首次写入时按正确日期归档；
/// 修改时间晚于当前时间时钳制为当前本地日期，避免生成未来日期的归档文件；
/// 文件为空或修改时间不可读时回退为当前本地日期。
///
/// 形参 `len`：活动文件字节数；
/// 形参 `modified`：活动文件的修改时间，读取失败时为 `Err`；
/// 形参 `now`：当前本地时间，用于回退与未来时间钳制；
/// 返回值：活动日志内容所属的本地日期。
fn initial_active_date(
    len: u64,
    modified: io::Result<SystemTime>,
    now: DateTime<Local>,
) -> NaiveDate {
    match modified {
        Ok(time) if len > 0 => {
            let modified = DateTime::<Local>::from(time);
            if modified > now {
                now.date_naive()
            } else {
                modified.date_naive()
            }
        }
        _ => now.date_naive(),
    }
}

/// 追加写入 `optilabel.log` 的滚动日志写入器。
///
/// 每次写入前检查自然日是否变化，写入后检查文件大小是否达到阈值，
/// 满足条件即把当前文件压缩为带日期与序号的历史文件并重建空的活动文件。
/// `file` 仅在滚动过程中的极短窗口内为 `None`（旧句柄已关闭、新句柄尚未打开）。
pub struct RollingFileWriter {
    /// 日志目录。
    dir: PathBuf,
    /// 活动日志文件完整路径。
    path: PathBuf,
    /// 活动文件句柄；滚动期间短暂为 `None`，确保 Windows 下可删除旧文件。
    file: Option<File>,
    /// 当前活动文件内容所属的本地日期；构造时由非空活动文件的修改时间推导。
    date: NaiveDate,
    /// 滚动策略。
    policy: RollingPolicy,
}

impl RollingFileWriter {
    /// 使用默认策略创建写入器。
    ///
    /// 形参 `dir`：日志目录，不存在时会创建；
    /// 返回值：成功时返回已以追加模式打开 `optilabel.log` 的写入器，并完成一次清理。
    pub fn new(dir: PathBuf) -> io::Result<Self> {
        Self::new_with_policy(dir, RollingPolicy::default())
    }

    /// 使用指定策略创建写入器（测试可用小阈值触发滚动）。
    ///
    /// 形参 `dir`：日志目录，不存在时会创建；
    /// 形参 `policy`：滚动策略；
    /// 返回值：成功时返回已以追加模式打开 `optilabel.log` 的写入器，并完成一次清理。
    pub fn new_with_policy(dir: PathBuf, policy: RollingPolicy) -> io::Result<Self> {
        Self::new_with_policy_at(dir, policy, Local::now())
    }

    /// 使用指定策略与注入的当前时间创建写入器。
    ///
    /// 形参 `dir`：日志目录，不存在时会创建；
    /// 形参 `policy`：滚动策略；
    /// 形参 `now`：当前本地时间，用于推导初始活动日期与回退；
    /// 返回值：成功时返回已以追加模式打开 `optilabel.log` 的写入器，并完成一次清理。
    fn new_with_policy_at(
        dir: PathBuf,
        policy: RollingPolicy,
        now: DateTime<Local>,
    ) -> io::Result<Self> {
        fs::create_dir_all(&dir)?;
        let path = dir.join(LOG_FILE_NAME);
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        // 元信息读取失败时按空文件处理并回退当前日期，不阻断日志初始化
        let (len, modified) = match file.metadata() {
            Ok(metadata) => (metadata.len(), metadata.modified()),
            Err(error) => (0, Err(error)),
        };
        let date = initial_active_date(len, modified, now);
        let writer = Self {
            dir,
            path,
            file: Some(file),
            date,
            policy,
        };
        writer.cleanup();
        Ok(writer)
    }

    /// 返回活动文件句柄；仅在滚动过程中的短暂窗口内可能缺失。
    fn active_file(&self) -> io::Result<&File> {
        self.file
            .as_ref()
            .ok_or_else(|| io::Error::other("日志文件句柄在滚动期间不可用"))
    }

    /// 返回活动文件当前字节数。
    fn active_len(&self) -> io::Result<u64> {
        Ok(self.active_file()?.metadata()?.len())
    }

    /// 滚动当前活动文件。
    ///
    /// 形参 `roll_date`：写入压缩文件名中的日期（跨天滚动用旧日期，按大小滚动用当天）；
    /// 返回值：压缩、删除旧文件或重新打开活动文件失败时返回 IO 错误。
    ///
    /// 顺序约束：先关闭句柄再压缩与删除（Windows 不允许操作被打开的文件），
    /// 最后重新打开空的活动文件；即使压缩失败也保证写入器仍有可用句柄。
    /// 压缩失败时保留旧日期，使下次写入仍能识别跨天并重试归档。
    fn roll(&mut self, roll_date: NaiveDate) -> io::Result<()> {
        self.roll_with(roll_date, compress_active_file)
    }

    /// 使用指定压缩实现滚动当前活动文件，便于测试注入压缩失败。
    ///
    /// 形参 `roll_date`：写入压缩文件名中的日期；
    /// 形参 `compress`：把活动文件压缩为历史文件的实现；
    /// 返回值：压缩、删除旧文件或重新打开活动文件失败时返回 IO 错误。
    ///
    /// 只有压缩成功后才把活动日期更新为当前本地日期并清理旧文件；
    /// 压缩失败时保留原日期，确保下次写入以旧日期重试跨天归档。
    fn roll_with(
        &mut self,
        roll_date: NaiveDate,
        compress: impl FnOnce(&Path, &Path, NaiveDate) -> io::Result<()>,
    ) -> io::Result<()> {
        self.flush()?;
        // 取出并丢弃旧句柄，确保后续压缩与删除不受打开的文件占用
        drop(self.file.take());
        let compress_result = compress(&self.dir, &self.path, roll_date);
        self.file = Some(
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)?,
        );
        compress_result?;
        self.date = Local::now().date_naive();
        self.cleanup();
        Ok(())
    }

    /// 清理滚动日志：先删除超过保留天数的文件，再按最旧优先删除以收敛到总量上限。
    ///
    /// 全程尽力而为：目录读取与删除失败均被忽略；活动文件 `optilabel.log`
    /// 不匹配滚动命名，天然不参与删除。
    fn cleanup(&self) {
        let today = Local::now().date_naive();
        let mut files = list_rolled_files(&self.dir);
        files.retain(|file| {
            let expired = (today - file.date).num_days() > self.policy.keep_days;
            if expired {
                let _ = fs::remove_file(&file.path);
            }
            !expired
        });
        let mut total: u64 = files.iter().map(|file| file.size).sum();
        if total <= self.policy.max_total_bytes {
            return;
        }
        // 日期升序、同日期序号升序：从最旧的文件开始删除
        files.sort_by_key(|file| (file.date, file.index));
        for file in files {
            if total <= self.policy.max_total_bytes {
                break;
            }
            if fs::remove_file(&file.path).is_ok() {
                total = total.saturating_sub(file.size);
            }
        }
    }
}

impl Write for RollingFileWriter {
    /// 写入日志字节，并按跨天与文件大小条件触发滚动。
    ///
    /// 形参 `buf`：待写入的字节切片；
    /// 返回值：实际接收的字节数（与 [`std::io::Write`] 契约一致）。
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let today = Local::now().date_naive();
        // 跨天且活动文件非空：先把旧内容按旧日期归档，避免新旧日期内容混在同一文件
        if today != self.date && self.active_len()? > 0 {
            self.roll(self.date)?;
        }
        self.date = today;
        let written = self.active_file()?.write(buf)?;
        // 单次写入可能一次性超过阈值，此时立即滚动，允许活动文件暂时只剩尾部残片
        if written > 0 && self.active_len()? >= self.policy.max_bytes {
            self.roll(today)?;
        }
        Ok(written)
    }

    /// 刷新活动文件。
    fn flush(&mut self) -> io::Result<()> {
        self.active_file()?.flush()
    }
}

/// 把活动文件压缩为 `optilabel.{date}.{i}.log.gz` 并删除原文件。
///
/// 形参 `dir`：日志目录；
/// 形参 `active_path`：活动文件路径；
/// 形参 `date`：写入压缩文件名的日期；
/// 返回值：序号耗尽、读写失败或删除原文件失败时返回 IO 错误。
fn compress_active_file(dir: &Path, active_path: &Path, date: NaiveDate) -> io::Result<()> {
    let mut source = File::open(active_path)?;
    // 序号按 logback 的 %i 语义单调递增：取当天已有最大序号 + 1，不复用清理产生的空洞，
    // 避免刚滚出的日志因序号最小而在随后的清理中被当作最旧文件删除
    let mut index = list_rolled_files(dir)
        .iter()
        .filter(|file| file.date == date)
        .map(|file| file.index)
        .max()
        .map_or(0, |max_index| max_index.saturating_add(1));
    loop {
        let target_path = dir.join(format!("{ROLLED_PREFIX}{date}.{index}{ROLLED_SUFFIX}"));
        // create_new 保证不覆盖同名历史文件；已存在则顺延到下一个序号
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target_path)
        {
            Ok(target) => {
                let mut encoder = GzEncoder::new(target, Compression::default());
                let copied = io::copy(&mut source, &mut encoder);
                let finished = encoder.finish();
                if let Err(error) = copied.and(finished.map(|_| ())) {
                    // 压缩半途失败时删除残缺的 gz，保持目录整洁
                    let _ = fs::remove_file(&target_path);
                    return Err(error);
                }
                // 关闭读取句柄后再删除原文件，避免 Windows 文件占用
                drop(source);
                return fs::remove_file(active_path);
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                index = index
                    .checked_add(1)
                    .ok_or_else(|| io::Error::other("滚动日志序号耗尽"))?;
            }
            Err(error) => return Err(error),
        }
    }
}

/// 供 `tracing_subscriber` 使用的线程安全写入器：每个日志事件短暂持有互斥锁。
#[derive(Clone)]
struct SharedLogWriter {
    /// 共享的滚动写入器。
    inner: Arc<Mutex<RollingFileWriter>>,
}

impl SharedLogWriter {
    /// 包装滚动写入器。
    ///
    /// 形参 `writer`：底层滚动写入器；
    /// 返回值：可跨线程克隆共享的写入器。
    fn new(writer: RollingFileWriter) -> Self {
        Self {
            inner: Arc::new(Mutex::new(writer)),
        }
    }
}

/// 持有互斥锁的写入句柄，生命周期结束即释放锁。
struct LockedLogWriter<'a>(MutexGuard<'a, RollingFileWriter>);

impl Write for LockedLogWriter<'_> {
    /// 在持锁状态下写入日志字节。
    ///
    /// 形参 `buf`：待写入的字节切片；
    /// 返回值：底层滚动写入器返回的实际写入字节数。
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    /// 在持锁状态下刷新底层滚动写入器。
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl<'a> MakeWriter<'a> for SharedLogWriter {
    type Writer = LockedLogWriter<'a>;

    /// 获取当前事件专属的加锁写入句柄；锁中毒时恢复内部数据继续写入。
    fn make_writer(&'a self) -> Self::Writer {
        LockedLogWriter(self.inner.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// 按日志契约输出本地时间 `yyyy-MM-dd HH:mm:ss.SSS` 的计时器。
#[derive(Debug, Default)]
struct LocalTime;

impl FormatTime for LocalTime {
    /// 把当前本地时间写入格式化输出端。
    ///
    /// 形参 `writer`：`tracing_subscriber` 提供的格式化输出端。
    fn format_time(&self, writer: &mut Writer<'_>) -> fmt::Result {
        write!(writer, "{}", Local::now().format("%Y-%m-%d %H:%M:%S%.3f"))
    }
}

/// 事件字段访问器：提取 `message`，其余结构化字段以 `key=value` 追加。
#[derive(Default)]
struct MessageVisitor {
    /// 格式化后的消息文本。
    message: String,
}

impl Visit for MessageVisitor {
    /// 记录字符串字段；`message` 作为正文，其余字段以 `key=value` 追加。
    ///
    /// 形参 `field`：字段元信息（字段名等）；
    /// 形参 `value`：字段的字符串值。
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message.push_str(value);
        } else {
            let _ = write!(self.message, " {}={value}", field.name());
        }
    }

    /// 记录 Debug 字段；`message` 展开为正文，其余字段以 `key=value` 追加。
    ///
    /// 形参 `field`：字段元信息（字段名等）；
    /// 形参 `value`：字段的 Debug 显示值。
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            // 消息以 `format_args!` 的 Debug 形式记录，展开即原始文本
            let _ = write!(self.message, "{value:?}");
        } else {
            let _ = write!(self.message, " {}={value:?}", field.name());
        }
    }
}

/// 与日志契约一致的事件格式化器：`时间 [线程] 级别 target:line - 消息`。
#[derive(Debug, Default)]
struct OptiLabelEventFormat {
    /// 本地时间计时器。
    timer: LocalTime,
}

impl<S> FormatEvent<S, DefaultFields> for OptiLabelEventFormat
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    /// 按契约格式输出单条日志事件。
    ///
    /// 形参 `_ctx`：订阅器上下文（本格式不读取 span 信息）；
    /// 形参 `writer`：格式化输出端；
    /// 形参 `event`：待输出的日志事件。
    fn format_event(
        &self,
        _ctx: &FmtContext<'_, S, DefaultFields>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        self.timer.format_time(&mut writer)?;
        let thread = thread::current();
        // 优先使用线程名，未命名线程退化为线程 ID
        let label = match thread.name() {
            Some(name) => name.to_owned(),
            None => format!("{:?}", thread.id()),
        };
        let metadata = event.metadata();
        let level = metadata.level();
        let target = metadata.target();
        let line = metadata.line().unwrap_or(0);
        write!(writer, " [{label}] {level:<5} {target}:{line} - ")?;
        let mut visitor = MessageVisitor::default();
        event.record(&mut visitor);
        writeln!(writer, "{}", visitor.message)
    }
}

/// 初始化全局日志：文件层写入 `log_dir/optilabel.log`，可选同时输出到控制台。
///
/// 过滤级别取自 `RUST_LOG` 环境变量，缺省为 `info`。
///
/// 形参 `log_dir`：日志目录（通常为 `./logs`），不存在时创建；
/// 形参 `console`：是否额外输出到标准输出（打包后的桌面端通常关闭）；
/// 返回值：目录创建、文件打开或全局订阅器注册失败时返回内部错误。
pub fn init_logging(log_dir: &Path, console: bool) -> Result<(), AppError> {
    fs::create_dir_all(log_dir).map_err(|error| {
        let dir = log_dir.display();
        AppError::internal(format!("创建日志目录 {dir} 失败: {error}"))
    })?;
    let writer = RollingFileWriter::new(log_dir.to_path_buf())
        .map_err(|error| AppError::internal(format!("打开日志文件失败: {error}")))?;
    let file_layer = tracing_subscriber::fmt::layer()
        .event_format(OptiLabelEventFormat::default())
        .with_ansi(false)
        .with_writer(SharedLogWriter::new(writer));
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let registry = tracing_subscriber::registry().with(filter);
    if console {
        let console_layer =
            tracing_subscriber::fmt::layer().event_format(OptiLabelEventFormat::default());
        registry.with(file_layer).with(console_layer).try_init()
    } else {
        registry.with(file_layer).try_init()
    }
    .map_err(|error| AppError::internal(format!("初始化日志系统失败: {error}")))
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, MutexGuard};
    use std::time::SystemTime;

    use chrono::{Local, NaiveDate, TimeDelta, TimeZone};
    use flate2::read::GzDecoder;
    use tracing_subscriber::fmt::MakeWriter;
    use tracing_subscriber::layer::SubscriberExt;

    use super::{OptiLabelEventFormat, RollingFileWriter, RollingPolicy, initial_active_date};

    /// 独立临时目录，测试结束时尽力清理。
    struct TempDir {
        /// 临时目录路径。
        path: PathBuf,
    }

    impl TempDir {
        /// 创建带进程号与自增序号的临时目录。
        ///
        /// 形参 `tag`：用于区分同进程内不同测试的目录标签；
        /// 返回值：已就绪的空临时目录。
        fn new(tag: &str) -> Self {
            static SEQ: AtomicUsize = AtomicUsize::new(0);
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("ol-logging-{}-{seq}-{tag}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("创建测试临时目录");
            Self { path }
        }

        /// 返回临时目录路径。
        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    /// 列出目录中符合滚动命名约定的文件，按文件名升序返回。
    fn rolled_files(dir: &Path) -> Vec<(String, PathBuf)> {
        let mut files: Vec<(String, PathBuf)> = std::fs::read_dir(dir)
            .expect("读取测试目录")
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name().to_str()?.to_owned();
                let is_rolled = name.starts_with("optilabel.") && name.ends_with(".log.gz");
                is_rolled.then(|| (name, entry.path()))
            })
            .collect();
        files.sort();
        files
    }

    /// 解压目录内全部滚动日志并按文件名升序拼接内容。
    fn decompress_all(dir: &Path) -> Vec<u8> {
        let mut bytes = Vec::new();
        for (_, path) in rolled_files(dir) {
            let file = std::fs::File::open(&path).expect("打开滚动日志");
            let mut decoder = GzDecoder::new(file);
            decoder.read_to_end(&mut bytes).expect("解压滚动日志");
        }
        bytes
    }

    /// 把文件的本地修改时间设置为指定时刻。
    ///
    /// 形参 `path`：目标文件路径；
    /// 形参 `time`：要写入的修改时间。
    fn set_modified(path: &Path, time: SystemTime) {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("打开待修改时间的文件");
        file.set_modified(time).expect("设置文件修改时间");
    }

    /// 返回指定本地日期正午对应的 `SystemTime`，避免落在跨日边界上。
    ///
    /// 形参 `date`：本地日期；
    /// 返回值：该日期 12:00 本地时间对应的系统时间。
    fn local_noon(date: NaiveDate) -> SystemTime {
        let naive = date.and_hms_opt(12, 0, 0).expect("构造正午时间");
        let local = Local
            .from_local_datetime(&naive)
            .earliest()
            .expect("正午本地时间应唯一");
        SystemTime::from(local)
    }

    #[test]
    fn should_archive_existing_log_by_mtime_date_on_first_write() {
        let temp = TempDir::new("mtime-roll");
        let active = temp.path().join("optilabel.log");
        std::fs::write(&active, b"old content").expect("写入旧活动日志");
        let yesterday = (Local::now() - TimeDelta::days(1)).date_naive();
        set_modified(&active, local_noon(yesterday));

        let mut writer =
            RollingFileWriter::new_with_policy(temp.path().to_path_buf(), RollingPolicy::default())
                .expect("创建写入器");
        writer.write_all(b"new content").expect("写入新日志");
        writer.flush().expect("刷新日志");
        drop(writer);

        let expected = temp.path().join(format!("optilabel.{yesterday}.0.log.gz"));
        let files = rolled_files(temp.path());
        assert_eq!(files.len(), 1, "应只生成一个滚动文件: {files:?}");
        assert!(expected.exists(), "旧内容应归档到 {expected:?}");
        let file = std::fs::File::open(&expected).expect("打开滚动日志");
        let mut decoder = GzDecoder::new(file);
        let mut rolled_content = Vec::new();
        decoder
            .read_to_end(&mut rolled_content)
            .expect("解压滚动日志");
        assert_eq!(rolled_content, b"old content", "滚动文件应只含旧内容");
        assert_eq!(
            std::fs::read(&active).expect("读取活动日志"),
            b"new content",
            "新活动文件应只含新内容"
        );
    }

    #[test]
    fn should_not_archive_empty_active_log_by_mtime() {
        let temp = TempDir::new("mtime-empty");
        let active = temp.path().join("optilabel.log");
        std::fs::write(&active, b"").expect("创建空活动日志");
        let yesterday = (Local::now() - TimeDelta::days(1)).date_naive();
        set_modified(&active, local_noon(yesterday));

        let mut writer =
            RollingFileWriter::new_with_policy(temp.path().to_path_buf(), RollingPolicy::default())
                .expect("创建写入器");
        writer.write_all(b"fresh").expect("写入新日志");
        writer.flush().expect("刷新日志");
        drop(writer);

        assert!(
            rolled_files(temp.path()).is_empty(),
            "空文件不应按旧日期归档"
        );
        assert_eq!(
            std::fs::read(&active).expect("读取活动日志"),
            b"fresh",
            "空文件应直接写入新内容"
        );
    }

    #[test]
    fn should_fall_back_to_today_when_active_log_missing() {
        let temp = TempDir::new("missing");
        let now = Local::now();
        let mut writer = RollingFileWriter::new_with_policy_at(
            temp.path().to_path_buf(),
            RollingPolicy::default(),
            now,
        )
        .expect("创建写入器");
        assert_eq!(writer.date, now.date_naive(), "缺失文件应回退当前日期");

        writer.write_all(b"first").expect("写入新日志");
        writer.flush().expect("刷新日志");
        drop(writer);

        assert!(
            rolled_files(temp.path()).is_empty(),
            "缺失文件不应生成旧日期归档"
        );
        assert_eq!(
            std::fs::read(temp.path().join("optilabel.log")).expect("读取活动日志"),
            b"first",
            "新活动文件应只含新内容"
        );
    }

    #[test]
    fn should_derive_initial_date_from_modified_time() {
        let now = Local
            .with_ymd_and_hms(2026, 12, 22, 12, 0, 0)
            .single()
            .expect("构造当前时间");
        let modified_at = Local
            .with_ymd_and_hms(2026, 12, 21, 23, 59, 0)
            .single()
            .expect("构造修改时间");
        let modified = SystemTime::from(modified_at);
        assert_eq!(
            initial_active_date(8, Ok(modified), now),
            NaiveDate::from_ymd_opt(2026, 12, 21).expect("构造期望日期"),
            "非空文件应使用 mtime 对应的本地日期"
        );
    }

    #[test]
    fn should_fall_back_to_today_when_modified_time_unreadable() {
        let now = Local
            .with_ymd_and_hms(2026, 12, 22, 12, 0, 0)
            .single()
            .expect("构造当前时间");
        let modified = Err(std::io::Error::other("mtime 不可读"));
        assert_eq!(
            initial_active_date(8, modified, now),
            now.date_naive(),
            "mtime 不可读时应回退当前日期"
        );
    }

    #[test]
    fn should_fall_back_to_today_for_empty_file_with_old_modified_time() {
        let now = Local
            .with_ymd_and_hms(2026, 12, 22, 12, 0, 0)
            .single()
            .expect("构造当前时间");
        let modified_at = Local
            .with_ymd_and_hms(2026, 12, 21, 12, 0, 0)
            .single()
            .expect("构造修改时间");
        assert_eq!(
            initial_active_date(0, Ok(SystemTime::from(modified_at)), now),
            now.date_naive(),
            "空文件即使 mtime 较早也应回退当前日期"
        );
    }

    #[test]
    fn should_clamp_future_modified_time_to_now_date() {
        let now = Local
            .with_ymd_and_hms(2026, 12, 22, 12, 0, 0)
            .single()
            .expect("构造当前时间");
        let future = Local
            .with_ymd_and_hms(2026, 12, 23, 12, 0, 0)
            .single()
            .expect("构造未来修改时间");
        assert_eq!(
            initial_active_date(8, Ok(SystemTime::from(future)), now),
            now.date_naive(),
            "未来 mtime 应钳制为当前本地日期"
        );
    }

    #[test]
    fn should_not_generate_future_archive_for_future_mtime() {
        let temp = TempDir::new("mtime-future");
        let active = temp.path().join("optilabel.log");
        std::fs::write(&active, b"old content").expect("写入旧活动日志");
        let now = Local::now();
        set_modified(&active, SystemTime::from(now + TimeDelta::days(1)));

        let mut writer = RollingFileWriter::new_with_policy_at(
            temp.path().to_path_buf(),
            RollingPolicy::default(),
            now,
        )
        .expect("创建写入器");
        assert_eq!(writer.date, now.date_naive(), "未来 mtime 应钳制为当前日期");

        writer.write_all(b"new content").expect("写入新日志");
        writer.flush().expect("刷新日志");
        drop(writer);

        assert!(
            rolled_files(temp.path()).is_empty(),
            "未来 mtime 不应生成未来日期归档"
        );
        assert_eq!(
            std::fs::read(&active).expect("读取活动日志"),
            b"old contentnew content",
            "钳制后应在原活动文件追加而非归档"
        );
    }

    #[test]
    fn should_retry_cross_day_roll_after_compress_failure() {
        let temp = TempDir::new("roll-retry");
        let active = temp.path().join("optilabel.log");
        std::fs::write(&active, b"old content").expect("写入旧活动日志");
        let yesterday = (Local::now() - TimeDelta::days(1)).date_naive();
        set_modified(&active, local_noon(yesterday));
        let mut writer =
            RollingFileWriter::new_with_policy(temp.path().to_path_buf(), RollingPolicy::default())
                .expect("创建写入器");
        assert_eq!(writer.date, yesterday, "初始日期应取自旧 mtime");

        let error = writer
            .roll_with(yesterday, |_dir, _path, _date| {
                Err(std::io::Error::other("模拟压缩失败"))
            })
            .unwrap_err();
        assert_eq!(error.to_string(), "模拟压缩失败");
        assert_eq!(writer.date, yesterday, "压缩失败后应保留旧日期");
        assert!(
            rolled_files(temp.path()).is_empty(),
            "压缩失败不应生成归档文件"
        );
        assert_eq!(
            std::fs::read(&active).expect("读取活动日志"),
            b"old content",
            "压缩失败应保留原活动文件"
        );

        // 下次写入应检测到跨天并使用旧日期重试归档
        writer.write_all(b"new content").expect("重试写入新日志");
        writer.flush().expect("刷新日志");
        drop(writer);

        let expected = temp.path().join(format!("optilabel.{yesterday}.0.log.gz"));
        assert!(
            expected.exists(),
            "重试应以旧日期归档: {:?}",
            rolled_files(temp.path())
        );
        assert_eq!(
            decompress_all(temp.path()),
            b"old content",
            "重试归档应包含原活动文件内容"
        );
        assert_eq!(
            std::fs::read(&active).expect("读取活动日志"),
            b"new content",
            "重试成功后活动文件应只含新内容"
        );
    }

    #[test]
    fn should_roll_on_size_and_gzip() {
        let temp = TempDir::new("roll-size");
        let policy = RollingPolicy {
            max_bytes: 64,
            keep_days: 30,
            max_total_bytes: u64::MAX,
        };
        let mut writer = RollingFileWriter::new_with_policy(temp.path().to_path_buf(), policy)
            .expect("创建写入器");
        let payload: Vec<u8> = (0..200u32).map(|value| (value % 251) as u8).collect();
        writer.write_all(&payload).expect("写入日志");
        writer.flush().expect("刷新日志");
        drop(writer);

        let today = Local::now().date_naive();
        let first_roll = temp.path().join(format!("optilabel.{today}.0.log.gz"));
        assert!(first_roll.exists(), "应生成 {first_roll:?}");
        assert_eq!(decompress_all(temp.path()), payload, "压缩内容应与写入一致");

        let active = temp.path().join("optilabel.log");
        let active_len = std::fs::metadata(&active).expect("活动日志存在").len();
        assert!(
            active_len < 64 + one_line_len(),
            "活动日志应只剩少量残片，实际 {active_len} 字节"
        );
    }

    #[test]
    fn should_clean_old_files_by_age_and_total_size() {
        let temp = TempDir::new("clean");
        let today = Local::now().date_naive();
        let old_path = temp.path().join("optilabel.2000-01-01.0.log.gz");
        std::fs::write(&old_path, vec![b'o'; 100]).expect("写入过期滚动日志");
        // 最近 5 天各放一个 100 字节的历史文件，用于验证按日期最旧优先删除
        for days_ago in 1..=5 {
            let date = today - TimeDelta::days(days_ago);
            let path = temp.path().join(format!("optilabel.{date}.0.log.gz"));
            std::fs::write(&path, vec![b'f'; 100]).expect("写入历史滚动日志");
        }
        let today_first = temp.path().join(format!("optilabel.{today}.0.log.gz"));
        std::fs::write(&today_first, vec![b'f'; 100]).expect("写入当天滚动日志");

        let policy = RollingPolicy {
            max_bytes: 16,
            keep_days: 30,
            max_total_bytes: 110,
        };
        let mut writer = RollingFileWriter::new_with_policy(temp.path().to_path_buf(), policy)
            .expect("创建写入器");

        // 构造时清理：过期文件删除；总量超限时先删最旧日期，当天 .0 恰好保留
        assert!(!old_path.exists(), "超过保留天数的滚动日志应被删除");
        for days_ago in 1..=5 {
            let date = today - TimeDelta::days(days_ago);
            let path = temp.path().join(format!("optilabel.{date}.0.log.gz"));
            assert!(!path.exists(), "总量超限时最旧日期的 {date} 应被删除");
        }
        assert!(today_first.exists(), "最新的当天文件应保留");
        assert!(
            temp.path().join("optilabel.log").exists(),
            "活动日志不应被删除"
        );

        // 写入触发滚动：创建当天 .1，滚动后清理应从最旧的 .0 开始删除
        writer.write_all(&[b'x'; 64]).expect("写入日志");
        writer.flush().expect("刷新日志");
        drop(writer);

        assert!(!today_first.exists(), "滚动后清理应继续从最旧删除");
        let today_second = temp.path().join(format!("optilabel.{today}.1.log.gz"));
        assert!(today_second.exists(), "新滚动的 .1 文件应保留");
        let mut total = 0u64;
        for (_, path) in rolled_files(temp.path()) {
            if let Ok(meta) = std::fs::metadata(&path) {
                total += meta.len();
            }
        }
        assert!(total <= 110, "滚动日志总量 {total} 应不超过上限");
        assert!(
            temp.path().join("optilabel.log").exists(),
            "活动日志不应被删除"
        );
    }

    #[test]
    fn should_not_reuse_freed_roll_index() {
        let temp = TempDir::new("monotonic-index");
        let today = Local::now().date_naive();
        for index in 0..=1 {
            let path = temp
                .path()
                .join(format!("optilabel.{today}.{index}.log.gz"));
            std::fs::write(&path, vec![b'f'; 100]).expect("写入假滚动日志");
        }

        // 构造清理会删除 .0 仅保留 .1；若复用空洞，新滚动会生成 .0 并被随后清理当作最旧删除
        let policy = RollingPolicy {
            max_bytes: 16,
            keep_days: 30,
            max_total_bytes: 110,
        };
        let mut writer = RollingFileWriter::new_with_policy(temp.path().to_path_buf(), policy)
            .expect("创建写入器");
        assert!(
            !temp
                .path()
                .join(format!("optilabel.{today}.0.log.gz"))
                .exists(),
            "构造清理应删除更旧的 .0"
        );

        writer.write_all(&[b'x'; 64]).expect("写入日志");
        writer.flush().expect("刷新日志");
        drop(writer);

        let fresh = temp.path().join(format!("optilabel.{today}.2.log.gz"));
        assert!(
            fresh.exists(),
            "新滚动应使用最大序号 + 1，而不是复用空洞 .0"
        );
        assert!(
            !temp
                .path()
                .join(format!("optilabel.{today}.1.log.gz"))
                .exists(),
            "滚动后清理应删除更旧的 .1"
        );
        let mut total = 0u64;
        for (_, path) in rolled_files(temp.path()) {
            if let Ok(meta) = std::fs::metadata(&path) {
                total += meta.len();
            }
        }
        assert!(total <= 110, "滚动日志总量 {total} 应不超过上限");
    }

    #[test]
    fn should_keep_append_across_instances() {
        let temp = TempDir::new("append");
        let mut first = RollingFileWriter::new(temp.path().to_path_buf()).expect("创建首个写入器");
        first.write_all(b"abc").expect("写入 abc");
        first.flush().expect("刷新首个写入器");
        drop(first);

        let mut second =
            RollingFileWriter::new(temp.path().to_path_buf()).expect("创建第二个写入器");
        second.write_all(b"def").expect("写入 def");
        second.flush().expect("刷新第二个写入器");
        drop(second);

        let content =
            std::fs::read_to_string(temp.path().join("optilabel.log")).expect("读取活动日志");
        assert_eq!(content, "abcdef", "新实例应追加而非截断");
    }

    #[test]
    fn should_format_line_like_logback_pattern() {
        let buffer = TestBuffer::default();
        let subscriber = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .event_format(OptiLabelEventFormat::default())
                .with_ansi(false)
                .with_writer(buffer.clone()),
        );
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(answer = 42, "你好");
        });

        let line = buffer.contents();
        let today = Local::now().format("%Y-%m-%d").to_string();
        assert!(line.starts_with(&today), "行应以本地日期开头: {line}");
        assert!(
            line.contains(" INFO  ol_core::logging"),
            "级别与目标不符: {line}"
        );
        assert!(
            line.ends_with(" - 你好 answer=42\n"),
            "消息与字段不符: {line}"
        );
        assert!(
            line.contains('[') && line.contains(']'),
            "应包含线程标签: {line}"
        );
    }

    #[test]
    fn should_init_logging_and_write_file() {
        let temp = TempDir::new("init");
        super::init_logging(temp.path(), false).expect("初始化日志");
        tracing::info!("init_logging 冒烟测试");

        let log_path = temp.path().join("optilabel.log");
        assert!(log_path.exists(), "应创建 optilabel.log");
        if std::env::var_os("RUST_LOG").is_none() {
            let content = std::fs::read_to_string(&log_path).expect("读取日志文件");
            assert!(
                content.contains("init_logging 冒烟测试"),
                "默认 info 级别下应写入 INFO 日志: {content}"
            );
        }
    }

    /// 返回一条典型日志行的长度上界，用于校验活动文件残片大小。
    fn one_line_len() -> u64 {
        128
    }

    /// 线程安全的内存输出端，供格式测试捕获 `tracing` 输出。
    #[derive(Clone, Default)]
    struct TestBuffer(Arc<Mutex<Vec<u8>>>);

    impl TestBuffer {
        /// 返回已捕获输出的 UTF-8 文本。
        fn contents(&self) -> String {
            String::from_utf8(self.0.lock().expect("测试缓冲区锁").clone()).expect("UTF-8 输出")
        }
    }

    /// 持有测试缓冲区互斥锁的写入句柄。
    struct TestBufferGuard<'a>(MutexGuard<'a, Vec<u8>>);

    impl Write for TestBufferGuard<'_> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.write(buf)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.0.flush()
        }
    }

    impl<'a> MakeWriter<'a> for TestBuffer {
        type Writer = TestBufferGuard<'a>;

        fn make_writer(&'a self) -> Self::Writer {
            TestBufferGuard(self.0.lock().expect("测试缓冲区锁"))
        }
    }
}
