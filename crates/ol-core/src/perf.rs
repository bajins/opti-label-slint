//! 可选运行期性能采样：设置环境变量 `OL_PERF_OUT` 后，按线程调用栈记录各阶段实际耗时，
//! 逐条写出 JSONL 时间线，用于生成火焰图与定位用户感知耗时；未设置时所有入口立即返回，
//! 不改变业务行为。
//!
//! 记录字段：`t` 为相对进程首次采样时的纳秒起点，`dur` 为包含子阶段的耗时，`self` 为扣除
//! 直接子阶段后的自身耗时，`thread` 为线程名，`stack` 为以分号拼接的嵌套阶段名。`mark`
//! 事件用于对齐用户动作边界（如窗口显示、登录提交）。

use std::cell::RefCell;
use std::fs::File;
use std::io::Write;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

/// 采样输出文件路径环境变量。
const ENV_PERF_OUT: &str = "OL_PERF_OUT";

/// 线程内当前打开的采样阶段栈帧。
struct Frame {
    /// 阶段名（固定静态字符串，不含转义字符）。
    name: &'static str,
    /// 阶段开始时间（相对采样起点纳秒）。
    start_ns: u128,
    /// 直接子阶段累计耗时（包含子阶段自身耗时），用于计算自身耗时。
    children_ns: u128,
}

thread_local! {
    /// 当前线程嵌套阶段栈：构造 [`Scope`] 时压栈，析构时弹栈。
    static STACK: RefCell<Vec<Frame>> = const { RefCell::new(Vec::new()) };
}

/// 采样时间起点：进程内首次调用采样入口时初始化。
static BASE: OnceLock<Instant> = OnceLock::new();
/// 是否启用采样：进程内只读取一次环境变量。
static ENABLED: OnceLock<bool> = OnceLock::new();
/// 输出文件句柄：多个线程并发追加时经互斥锁串行写入。
static SINK: Mutex<Option<File>> = Mutex::new(None);

/// 判断是否启用采样：`OL_PERF_OUT` 存在且非空。
fn enabled() -> bool {
    *ENABLED.get_or_init(|| std::env::var_os(ENV_PERF_OUT).is_some_and(|value| !value.is_empty()))
}

/// 返回相对采样起点的纳秒时间。
fn now_ns() -> u128 {
    BASE.get_or_init(Instant::now).elapsed().as_nanos()
}

/// 初始化采样时钟与输出文件；在程序入口尽早调用，未设置环境变量时为空操作。
pub fn init() {
    if !enabled() {
        return;
    }
    let _ = BASE.get_or_init(Instant::now);
    let Some(path) = std::env::var_os(ENV_PERF_OUT).filter(|value| !value.is_empty()) else {
        return;
    };
    if let Ok(file) = File::create(&path) {
        *SINK.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(file);
    }
}

/// 写入一条时间线标记事件，供自动化脚本与阶段记录对齐；未启用采样时为空操作。
///
/// 形参 `name`：标记名（固定静态字符串）。
pub fn mark(name: &'static str) {
    if !enabled() {
        return;
    }
    write_line(&format!(
        "{{\"mark\":\"{}\",\"t\":{}}}",
        escape(name),
        now_ns()
    ));
}

/// 向输出文件追加一行；未打开输出文件时静默忽略。
///
/// 形参 `line`：待写入的完整 JSON 行。
fn write_line(line: &str) {
    let mut sink = SINK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(file) = sink.as_mut() {
        let _ = writeln!(file, "{line}");
    }
}

/// 转义 JSON 字符串中的反斜杠与双引号；阶段名来自静态常量，正常无需转义。
///
/// 形参 `text`：原始文本。
fn escape(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}

/// 作用域守卫：构造时压栈计时，析构时弹栈并写出一条阶段记录。
#[must_use]
pub struct Scope {
    /// 是否实际压栈（未启用采样时为 `false`，析构不触碰线程局部状态）。
    active: bool,
}

impl Scope {
    /// 构造未启用的空守卫。
    fn inactive() -> Self {
        Self { active: false }
    }
}

/// 开始一个命名阶段；未启用采样时返回空守卫。
///
/// 形参 `name`：阶段名（固定静态字符串，不含分号）。
pub fn scope(name: &'static str) -> Scope {
    if !enabled() {
        return Scope::inactive();
    }
    let start_ns = now_ns();
    STACK.with(|stack| {
        stack.borrow_mut().push(Frame {
            name,
            start_ns,
            children_ns: 0,
        });
    });
    Scope { active: true }
}

impl Drop for Scope {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let now = now_ns();
        let thread = std::thread::current()
            .name()
            .unwrap_or("unnamed")
            .to_owned();
        let record = STACK.with(|stack| {
            let mut stack = stack.borrow_mut();
            let frame = stack.pop()?;
            let duration = now.saturating_sub(frame.start_ns);
            let self_ns = duration.saturating_sub(frame.children_ns);
            if let Some(parent) = stack.last_mut() {
                parent.children_ns = parent.children_ns.saturating_add(duration);
            }
            let mut path = String::new();
            for ancestor in stack.iter() {
                path.push_str(ancestor.name);
                path.push(';');
            }
            path.push_str(frame.name);
            Some((frame.start_ns, duration, self_ns, path))
        });
        if let Some((start_ns, duration_ns, self_ns, path)) = record {
            // 阶段名与线程名均为受控 ASCII 标识符，仍统一转义以保持 JSON 有效。
            write_line(&format!(
                "{{\"t\":{start_ns},\"dur\":{duration_ns},\"self\":{self_ns},\"thread\":\"{}\",\"stack\":\"{}\"}}",
                escape(&thread),
                escape(&path)
            ));
        }
    }
}
