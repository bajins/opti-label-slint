//! 统一停机：停止文件夹监控、关闭 OCR HTTP 服务并合并数据库 WAL，然后结束进程。
//!
//! 托盘「退出」、关闭确认与启动期页面关闭都经 [`exit_process`] 进入同一条停机路径：
//! 先同步停止目录监控以阻断新的图片处理，再等待 OCR HTTP 服务优雅关闭（最多 5 秒，
//! 超时由进程退出终止剩余任务），最后尽力把 WAL 合并回主库。tokio 运行时的在途任务
//! 不在此处逐一等待；WAL 合并失败只记录告警，不会阻止退出。

use std::process;
use std::sync::{Arc, OnceLock};

use ol_core::audit;
use ol_core::model::SYSTEM_ACTOR;
use tracing::{info, warn};

use crate::context::AppContext;

/// 已安装的停机上下文；`main` 在装配成功后写入，供无参数的退出路径复用。
static INSTALLED_CONTEXT: OnceLock<Arc<AppContext>> = OnceLock::new();

/// 安装停机上下文；重复安装被忽略并保留首次写入的实例。
///
/// 形参 `context`：已完成装配的应用运行期上下文。
pub fn install(context: Arc<AppContext>) {
    let _ = INSTALLED_CONTEXT.set(context);
}

/// 执行统一停机：停止目录监控、关闭 OCR HTTP 服务并尝试合并 WAL。
///
/// 形参 `context`：应用运行期上下文。
///
/// 可重复调用：监控停止、HTTP 服务句柄取出与 WAL 合并都按空操作处理，第二次调用
/// 不会 panic。需在界面线程调用：HTTP 服务关闭在共享运行时上阻塞等待任务结束。
pub fn shutdown(context: &AppContext) {
    // 先停目录监控：同步回收监控线程，避免停机期间继续派发识别与写库。
    context.watch_port.stop();
    // 再停 OCR HTTP 服务：优雅关闭最多等待 5 秒，超时后由进程退出终止剩余任务。
    if let Some(ocr) = context.ocr_services.get() {
        ocr.shutdown_server();
    }
    // 最后把 WAL 合并回主库：失败仅告警，WAL 残留时下次打开仍可自动恢复。
    checkpoint_wal(context);
    // 进程退出前清空当前操作者与 OCR 审计人，避免残留身份参与退出阶段的审计写入。
    audit::clear_current_actor();
    if let Ok(mut actor) = context.ocr_actor.write() {
        *actor = SYSTEM_ACTOR.to_owned();
    }
}

/// 尝试执行 `PRAGMA wal_checkpoint(TRUNCATE)`；数据库未就绪或合并失败时只记录日志。
///
/// 形参 `context`：应用运行期上下文。
fn checkpoint_wal(context: &AppContext) {
    let Some(pool) = context.db_pool.get() else {
        return;
    };
    let conn = match pool.get() {
        Ok(conn) => conn,
        Err(error) => {
            warn!("停机合并 WAL 失败（获取数据库连接）：{error}");
            return;
        }
    };
    // busy 为 0 表示合并完成；非 0 说明仍有其它连接读写，WAL 保留到下次打开时恢复。
    match conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
        row.get::<_, i64>(0)
    }) {
        Ok(0) => info!("停机 WAL 合并完成"),
        Ok(busy) => warn!("停机 WAL 合并未完成：仍有 {busy} 个连接占用"),
        Err(error) => warn!("停机 WAL 合并失败：{error}"),
    }
}

/// 执行统一停机后结束进程。
///
/// 未安装上下文时（如单实例失败分支在装配前退出）为空停机，直接结束进程。
pub fn exit_process() -> ! {
    if let Some(context) = INSTALLED_CONTEXT.get() {
        shutdown(context);
    }
    process::exit(0);
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ol_core::audit;
    use ol_core::config;

    use super::shutdown;
    use crate::context::build_context;
    use crate::pages::db_setup::{DbSetupForm, initialize_database};
    use crate::pages::prepare_services;
    use crate::ports::FolderWatchPort;

    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// 创建本测试独占的临时目录。
    fn temp_dir() -> PathBuf {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("ol-app-shutdown-{}-{sequence}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 删除测试临时目录；连接池与监控句柄可能延迟释放，短间隔重试。
    fn remove_temp_dir(dir: &Path) {
        for _ in 0..100 {
            if fs::remove_dir_all(dir).is_ok() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn should_stop_watch_and_http_server() {
        let dir = temp_dir();
        let mut config = config::defaults();
        config.server.port = 0;
        let context = build_context(config, dir.clone(), "test-fp".to_owned()).unwrap();
        let form = DbSetupForm {
            db_name: "optilabel".to_owned(),
            db_user: "sa".to_owned(),
            db_password: "db-pass".to_owned(),
            confirm_db_password: "db-pass".to_owned(),
            file_password: "file-pass".to_owned(),
            confirm_file_password: "file-pass".to_owned(),
            admin_username: "admin".to_owned(),
            admin_password: "admin-pass".to_owned(),
            confirm_admin_password: "admin-pass".to_owned(),
        };
        initialize_database(&context.data_dir, &form).unwrap();
        prepare_services(&context).unwrap();
        context.watch.start(&dir).unwrap();
        assert!(context.watch.is_watching());

        // 停机路径清理当前审计人：退出后读取回落为默认值。
        audit::set_current_actor("alice");
        *context.ocr_actor.write().unwrap() = "alice".to_owned();
        assert_eq!(audit::current_actor(), "alice");
        shutdown(&context);
        assert_eq!(audit::current_actor(), "system");
        assert_eq!(*context.ocr_actor.read().unwrap(), "system");
        assert!(!context.watch.is_watching());
        assert!(!context.ocr_services.get().unwrap().is_server_running());

        // 幂等：第二次不得 panic。
        shutdown(&context);
        drop(context);
        remove_temp_dir(&dir);
    }
}
