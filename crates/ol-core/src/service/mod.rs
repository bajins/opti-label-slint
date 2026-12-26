//! 服务层：认证、系统配置与配置域业务服务。

pub mod auth;
pub mod database_query;
pub mod ocr_image;
pub mod ocr_label_field;
pub mod ocr_label_sup;
pub mod ocr_label_sup_mtrl;
pub mod ocr_label_tpl;
pub mod ocr_log;
pub mod printer_tpl;
pub mod system_config;
pub mod user;

#[cfg(test)]
pub(crate) mod test_support {
    //! 服务层测试共享的临时 SQLCipher 数据库夹具。

    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::db::{DbPool, open_pool, run_migrations, validate_db_open};

    /// 测试临时目录的进程内自增序号。
    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// 创建本测试独占的临时目录与已迁移的连接池。
    ///
    /// 目录名包含进程号与自增序号，保证并行测试之间互不干扰；
    /// 返回的临时目录路径供 [`cleanup`] 清理。
    pub(crate) fn setup_database() -> (PathBuf, DbPool) {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("ol-service-{}-{sequence}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("service.db");
        validate_db_open(&path, "service-key").unwrap();
        let pool = open_pool(&path, "service-key").unwrap();
        {
            let mut conn = pool.get().unwrap();
            run_migrations(&mut conn).unwrap();
        }
        (dir, pool)
    }

    /// 删除测试临时目录；Windows 上连接池后台线程可能短暂持有数据库文件句柄，
    /// 因此以短间隔重试，最迟约两秒后仍失败则让测试失败。
    ///
    /// 形参 `dir`：待删除的临时目录。
    pub(crate) fn cleanup(dir: &Path) {
        for _ in 0..100 {
            if fs::remove_dir_all(dir).is_ok() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
