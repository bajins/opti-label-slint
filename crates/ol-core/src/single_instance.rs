//! 单实例守卫与服务器端口解析。
//!
//! 核心逻辑：应用启动时同时执行文件锁与端口探测，两者任一失败即判定已有实例在运行。
//! 文件锁通过 `fs2` 对 `./data/optilabel.lock` 加独占锁实现；对「锁被占用」以外的
//! IO 错误（只读文件系统、权限不足等）按规格降级放行，交由端口探测兜底。端口探测绑定
//! `0.0.0.0`（与 axum 监听地址一致），绑定成功后立即关闭监听 socket，不长期占用端口。
//! 端口来源优先级为命令行 > 环境变量 > `data/optilabel.yml` > 内置默认 8080，
//! 仅采用 `1..=65535` 范围内的值。

use std::fs::{File, OpenOptions};
use std::io::{Error, ErrorKind};
use std::net::TcpListener;
use std::path::Path;

use fs2::FileExt;
use thiserror::Error;

use crate::javacompat::str::java_trim;

/// Windows 下 `LockFileEx` 的锁冲突错误码（`ERROR_LOCK_VIOLATION`）。
const ERROR_LOCK_VIOLATION: i32 = 33;

/// 判断文件锁错误是否表示锁被其他实例占用。
///
/// 形参 `error`：`try_lock_exclusive` 返回的错误；
/// 返回值：锁冲突时为 `true`，其余 IO 错误（权限不足、只读文件系统等）为 `false`。
fn is_lock_conflict(error: &Error) -> bool {
    // Unix 的 flock 冲突表现为 WouldBlock；Windows 的 LockFileEx 冲突返回
    // ERROR_LOCK_VIOLATION，标准库将其归入 Uncategorized，需按原始错误码识别。
    error.kind() == ErrorKind::WouldBlock
        || (cfg!(windows) && error.raw_os_error() == Some(ERROR_LOCK_VIOLATION))
}

/// 单实例判定失败的原因。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum InstanceError {
    /// 已有实例在运行：文件锁被占用，或探测端口无法绑定。
    #[error("Opti-Label 已在运行，请从系统托盘打开或关闭后重试。")]
    AlreadyRunning,
}

/// 文件锁探测结果，区分「已持锁」「锁被占用」与「IO 错误降级」三种情况。
enum LockOutcome {
    /// 已持有独占锁，需由守卫持有该句柄以维持锁。
    Held(File),
    /// 锁被其他实例占用（`WouldBlock`）。
    Busy,
    /// 文件系统异常导致无法加锁，按规格降级放行，由端口探测兜底。
    Degraded,
}

/// 单实例守卫，持有锁文件句柄。
///
/// 守卫被丢弃时文件句柄关闭，操作系统随之释放独占锁；端口探测的监听 socket
/// 在探测成功后已立即关闭，不会长期占用端口。守卫不可克隆，避免同一进程重复持锁。
#[derive(Debug)]
pub struct InstanceGuard {
    /// 持有独占锁的锁文件句柄；降级放行（锁文件不可用）时为 `None`，
    /// 字段本身不被读取，仅靠生命周期维持锁。
    _file: Option<File>,
}

/// 尝试获取单实例守卫。
///
/// 文件锁与端口探测始终都执行，任一失败即释放已获取的文件锁并判定已在运行。
///
/// 形参 `lock_file`：锁文件路径（通常为 `./data/optilabel.lock`），父目录缺失时会尽力创建；
/// 形参 `probe_port`：端口探测使用的服务端口（通常为解析后的服务器端口）。
///
/// 返回值：成功时返回持有文件锁的 [`InstanceGuard`]，直到其被丢弃才释放锁；
/// 已有实例在运行时返回 [`InstanceError::AlreadyRunning`]。
pub fn try_acquire(lock_file: &Path, probe_port: u16) -> Result<InstanceGuard, InstanceError> {
    // 尽力创建父目录；失败不阻断流程，打开锁文件时的 IO 错误交由降级逻辑处理。
    if let Some(parent) = lock_file.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }

    let lock = match OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(lock_file)
    {
        Ok(file) => match file.try_lock_exclusive() {
            Ok(()) => LockOutcome::Held(file),
            // 锁被占用：另一实例正持有锁文件。
            Err(error) if is_lock_conflict(&error) => LockOutcome::Busy,
            // 其余 IO 错误（只读、不可写等）降级放行，交给端口探测兜底。
            Err(_) => LockOutcome::Degraded,
        },
        // 锁文件无法打开同样按降级处理。
        Err(_) => LockOutcome::Degraded,
    };

    // 端口探测：绑定成功即释放监听 socket，证明端口空闲；失败说明端口被占用或不可用。
    let port_ok = TcpListener::bind(("0.0.0.0", probe_port)).is_ok();

    match lock {
        LockOutcome::Held(file) if port_ok => Ok(InstanceGuard { _file: Some(file) }),
        // 降级放行且端口可用：无锁可持有，但按规格允许启动。
        LockOutcome::Degraded if port_ok => Ok(InstanceGuard { _file: None }),
        // 其余组合均判定已在运行；`Held` 中的句柄随分支结束自动关闭并释放锁。
        _ => Err(InstanceError::AlreadyRunning),
    }
}

/// 解析服务器监听端口。
///
/// 优先级为命令行 > 环境变量 > yml 配置 > 默认值；每一级仅采用合法值，
/// 非法值忽略并继续回退。
///
/// 形参 `cli`：命令行显式指定的端口，`Some(0)` 视为未提供；
/// 形参 `env_value`：环境变量 `OPTILABEL_SERVER_PORT` 的原始文本（由调用方读取后传入）；
/// 形参 `yml_port`：`data/optilabel.yml` 中解析出的 `server.port`；
/// 形参 `default`：所有来源都无效时采用的默认端口（内置 8080）。
///
/// 返回值：最终采用的端口，来自环境变量、yml 或 cli 时保证在 `1..=65535` 范围内。
pub fn resolve_server_port(
    cli: Option<u16>,
    env_value: Option<&str>,
    yml_port: Option<i64>,
    default: u16,
) -> u16 {
    if let Some(port) = cli.filter(|port| *port != 0) {
        return port;
    }

    // 环境变量先按 Java 语义 trim（仅去掉码点 <= U+0020 的字符），再按 u16 解析；
    // 空白、非数字、0 以及越过 65535 的文本都会被过滤，继续向下回退。
    if let Some(port) = env_value
        .map(java_trim)
        .and_then(|value| value.parse::<u16>().ok())
        .filter(|port| *port != 0)
    {
        return port;
    }

    // yml 端口只接受 0 < 端口 <= 65535，0、负数与越界值一律忽略。
    if let Some(port) = yml_port
        .and_then(|port| u16::try_from(port).ok())
        .filter(|port| *port != 0)
    {
        return port;
    }

    default
}

#[cfg(test)]
mod tests {
    use super::{InstanceError, resolve_server_port, try_acquire};
    use fs2::FileExt;
    use std::fs::{self, OpenOptions};
    use std::net::TcpListener;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// 创建本测试独占的临时目录。
    ///
    /// 目录名包含进程号与自增序号，保证并行测试之间互不干扰；返回值：新建的目录路径。
    fn temp_dir() -> PathBuf {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("ol-single-{}-{sequence}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 尽力清理临时目录，避免污染系统临时目录。
    ///
    /// 形参 `dir`：待删除的目录路径。
    fn remove_temp_dir(dir: &Path) {
        let _ = fs::remove_dir_all(dir);
    }

    /// 申请一个当前空闲的端口：绑定 0 端口取系统分配值后立即释放。
    ///
    /// 返回值：刚被释放、可立即用于探测的端口号。
    fn free_port() -> u16 {
        let listener = TcpListener::bind(("0.0.0.0", 0)).unwrap();
        listener.local_addr().unwrap().port()
    }

    #[test]
    fn should_acquire_and_release_file_lock() {
        let dir = temp_dir();
        // 父目录尚不存在，获取时应自动创建。
        let lock_path = dir.join("data").join("optilabel.lock");

        let guard = try_acquire(&lock_path, free_port()).unwrap();

        // 持有守卫期间锁文件被占用：即便探测端口空闲，也必须判定已在运行。
        assert!(matches!(
            try_acquire(&lock_path, free_port()),
            Err(InstanceError::AlreadyRunning)
        ));

        // 放下守卫后锁随之释放，可以再次获取。
        drop(guard);
        assert!(try_acquire(&lock_path, free_port()).is_ok());

        // 手工对同一文件加独占锁，模拟另一实例持锁：再次获取必须失败。
        let manual = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        manual.try_lock_exclusive().unwrap();
        assert!(matches!(
            try_acquire(&lock_path, free_port()),
            Err(InstanceError::AlreadyRunning)
        ));

        // 释放手工锁后可重新获取。
        drop(manual);
        assert!(try_acquire(&lock_path, free_port()).is_ok());

        remove_temp_dir(&dir);
    }

    #[test]
    fn should_fail_when_port_busy() {
        let dir = temp_dir();
        let lock_path = dir.join("optilabel.lock");
        let listener = TcpListener::bind(("0.0.0.0", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();

        // 端口被占用时判定已在运行。
        assert!(matches!(
            try_acquire(&lock_path, port),
            Err(InstanceError::AlreadyRunning)
        ));

        // 释放监听 socket 后同一端口探测通过，说明失败路径已释放文件锁。
        drop(listener);
        assert!(try_acquire(&lock_path, port).is_ok());

        remove_temp_dir(&dir);
    }

    #[test]
    fn should_resolve_port_precedence() {
        // 优先级：cli > 环境变量 > yml > 默认值。
        assert_eq!(
            resolve_server_port(Some(9001), Some("9002"), Some(9003), 8080),
            9001
        );
        assert_eq!(
            resolve_server_port(None, Some("9002"), Some(9003), 8080),
            9002
        );
        assert_eq!(resolve_server_port(None, None, Some(9003), 8080), 9003);

        // 环境变量按 Java trim 语义去掉首尾空白后解析。
        assert_eq!(resolve_server_port(None, Some(" 9002 "), None, 8080), 9002);

        // 环境变量空白、非数字、0 或越过 u16 上限时回退到 yml。
        assert_eq!(
            resolve_server_port(None, Some("  "), Some(9003), 8080),
            9003
        );
        assert_eq!(
            resolve_server_port(None, Some("abc"), Some(9003), 8080),
            9003
        );
        assert_eq!(resolve_server_port(None, Some("0"), Some(9003), 8080), 9003);
        assert_eq!(
            resolve_server_port(None, Some("70000"), Some(9003), 8080),
            9003
        );

        // yml 端口 0、负数与越界值一律忽略，回退到默认值。
        assert_eq!(resolve_server_port(None, None, Some(0), 8080), 8080);
        assert_eq!(resolve_server_port(None, None, Some(-1), 8080), 8080);
        assert_eq!(resolve_server_port(None, None, Some(70_000), 8080), 8080);

        // cli 为 0 视为未提供，继续按优先级回退。
        assert_eq!(
            resolve_server_port(Some(0), Some("9002"), Some(9003), 8080),
            9002
        );
        assert_eq!(resolve_server_port(Some(0), None, Some(9003), 8080), 9003);
        assert_eq!(resolve_server_port(Some(0), None, None, 8080), 8080);

        // 全部来源缺失时使用默认值。
        assert_eq!(resolve_server_port(None, None, None, 8080), 8080);
    }
}
