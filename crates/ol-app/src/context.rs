//! 应用运行期上下文：配置、数据目录、授权校验器、数据库连接池与各服务。
//!
//! 启动早期数据库尚未就绪，授权校验器通过 [`LazyTrialStore`] 以「服务就绪前尽力而为、
//! 就绪后共享同一实例」的方式访问 `system_config`；数据库初始化完成或启动判定确认
//! 数据库可用后，由 [`ensure_services`] 一次性填充连接池、系统配置与认证服务。

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};

use ol_core::config::Config;
use ol_core::db::{DbName, DbPool, has_enabled_admin, open_pool, run_migrations, validate_db_open};
use ol_core::dbpass::{DbPassConfig, DbPassStore};
use ol_core::error::AppError;
use ol_core::license_service::{LicenseValidator, SystemClock, TrialStore};
use ol_core::service::auth::AuthService;
use ol_core::service::database_query::DatabaseQueryService;
use ol_core::service::ocr_label_field::OcrLabelFieldService;
use ol_core::service::ocr_label_sup::OcrLabelSupService;
use ol_core::service::ocr_label_sup_mtrl::OcrLabelSupMtrlService;
use ol_core::service::ocr_label_tpl::OcrLabelTplService;
use ol_core::service::system_config::SystemConfigService;
use ol_core::service::user::UserService;

use crate::ports::{EmptyPrinterLister, FolderWatchPort, PrinterLister, UnavailableFolderWatch};
use crate::session::Session;
use crate::tasks::{SessionEpoch, TaskRunner};

/// 授权校验器共享的系统配置服务单元格；服务就绪前为空。
pub type SystemConfigCell = Arc<OnceLock<Arc<SystemConfigService>>>;

/// 配置域业务服务集合：与认证服务在同一次服务初始化中装配。
#[allow(dead_code)] // 各服务字段由任务 13–20 的页面读取，接入完成后移除本临时 allow。
pub struct ConfigServices {
    /// 标签模板服务。
    pub tpl: Arc<OcrLabelTplService>,
    /// 供应商服务。
    pub sup: Arc<OcrLabelSupService>,
    /// 供应商物料服务。
    pub sup_mtrl: Arc<OcrLabelSupMtrlService>,
    /// 目标字段服务。
    pub field: Arc<OcrLabelFieldService>,
    /// 用户管理服务。
    pub user: Arc<UserService>,
    /// 数据库元数据查询服务。
    pub database_query: Arc<DatabaseQueryService>,
}

/// 应用运行期上下文，按启动进度逐步填充。
pub struct AppContext {
    /// 合并后的应用配置；主界面壳与标题栏倒计时读取。
    pub config: Config,
    /// 应用数据目录（通常为 `./data`）。
    pub data_dir: PathBuf,
    /// 授权校验器。
    pub license: Arc<LicenseValidator>,
    /// 当前机器指纹。
    pub fingerprint: String,
    /// 数据库连接池；启动判定确认数据库可用或初始化完成后填充。
    pub db_pool: OnceLock<DbPool>,
    /// 系统配置服务；与连接池同时填充。
    pub system_config: SystemConfigCell,
    /// 认证服务；与连接池同时填充。
    pub auth: OnceLock<Arc<AuthService>>,
    /// 配置域业务服务集合；与认证服务同时填充。
    pub config_services: OnceLock<Arc<ConfigServices>>,
    /// 文件夹监控端口；P1 使用未接入占位实现。
    pub watch_port: Arc<dyn FolderWatchPort>,
    /// 打印机枚举端口；P1 使用空占位实现。
    #[allow(dead_code)] // 由任务 20 的系统配置页读取，接入完成后移除本临时 allow。
    pub printer_lister: Arc<dyn PrinterLister>,
    /// 当前登录会话；登录成功前为 `None`。
    pub session: RwLock<Option<Session>>,
    /// 后台任务执行器；阻塞型 I/O 与计算任务经它投递到线程池。
    pub tasks: Arc<TaskRunner>,
    /// 会话代际号；登出或授权到期时推进，用于丢弃旧会话在途结果。
    pub session_epoch: SessionEpoch,
}

/// 延迟绑定的试用期记录存储：服务未就绪时读取返回空、写入静默忽略。
///
/// 启动早期（数据库尚未初始化）授权校验器已经在运行，此时试用期记录的持久化位置
/// 尚不存在；数据库就绪后调用 `sync_first_install_to_db` 与 `record_boot_time`
/// 会把记录补写到数据库，因此这里的写入失败不影响最终一致性。
struct LazyTrialStore {
    /// 系统配置服务单元格，与 [`AppContext::system_config`] 共享。
    cell: SystemConfigCell,
}

impl TrialStore for LazyTrialStore {
    /// 读取试用期冗余记录；服务未就绪时返回 `None`。
    ///
    /// 形参 `key`：`first_install_date` 或 `last_boot_time`。
    fn get(&self, key: &str) -> Option<String> {
        self.cell.get().and_then(|service| service.get(key))
    }

    /// 写入试用期冗余记录；服务未就绪时静默忽略（后续会补写）。
    ///
    /// 形参 `key`：`first_install_date` 或 `last_boot_time`；
    /// 形参 `value`：待写入的时间文本。
    fn set(&self, key: &str, value: &str) {
        if let Some(service) = self.cell.get() {
            let _ = service.set(key, value);
        }
    }
}

/// 构建应用运行期上下文，并注入已采集的机器指纹。
///
/// 形参 `config`：合并后的应用配置；
/// 形参 `data_dir`：应用数据目录；
/// 形参 `fingerprint`：本次启动采集的机器指纹。
///
/// 返回错误表示后台任务运行时创建失败。
pub fn build_context(
    config: Config,
    data_dir: PathBuf,
    fingerprint: String,
) -> Result<Arc<AppContext>, AppError> {
    build_context_with_ports(
        config,
        data_dir,
        fingerprint,
        Arc::new(UnavailableFolderWatch),
        Arc::new(EmptyPrinterLister),
    )
}

/// 构建应用运行期上下文，并注入已采集的机器指纹与外部端口实现。
///
/// 形参 `config`：合并后的应用配置；
/// 形参 `data_dir`：应用数据目录；
/// 形参 `fingerprint`：本次启动采集的机器指纹；
/// 形参 `watch_port`：文件夹监控端口；
/// 形参 `printer_lister`：打印机枚举端口。
///
/// 返回错误表示后台任务运行时创建失败。
pub fn build_context_with_ports(
    config: Config,
    data_dir: PathBuf,
    fingerprint: String,
    watch_port: Arc<dyn FolderWatchPort>,
    printer_lister: Arc<dyn PrinterLister>,
) -> Result<Arc<AppContext>, AppError> {
    let tasks = Arc::new(TaskRunner::new()?);
    let system_config: SystemConfigCell = Arc::new(OnceLock::new());
    let store: Arc<dyn TrialStore> = Arc::new(LazyTrialStore {
        cell: Arc::clone(&system_config),
    });
    let license = LicenseValidator::new(
        data_dir.join("license.lic"),
        DbPassStore::new(data_dir.join(".dbpass")),
        store,
        Arc::new(SystemClock),
    )
    .with_fingerprint(fingerprint.clone());

    Ok(Arc::new(AppContext {
        config,
        data_dir,
        license: Arc::new(license),
        fingerprint,
        db_pool: OnceLock::new(),
        system_config,
        auth: OnceLock::new(),
        config_services: OnceLock::new(),
        watch_port,
        printer_lister,
        session: RwLock::new(None),
        tasks,
        session_epoch: SessionEpoch::new(),
    }))
}

/// 读取并解密 `.dbpass`；文件缺失或解密失败返回 `None`。
///
/// 形参 `context`：应用运行期上下文。
pub fn db_pass_config(context: &AppContext) -> Option<DbPassConfig> {
    DbPassStore::new(context.data_dir.join(".dbpass")).read()
}

/// 返回数据库文件路径；`.dbpass` 缺失或数据库名非法时返回 `None`。
///
/// 形参 `context`：应用运行期上下文。
pub fn database_path(context: &AppContext) -> Option<PathBuf> {
    let config = db_pass_config(context)?;
    let name = DbName::parse(&config.db_name).ok()?;
    Some(name.db_path(&context.data_dir))
}

/// 判断数据库是否就绪：`.dbpass` 可读、数据库文件存在且能被文件密码打开。
///
/// 形参 `context`：应用运行期上下文。
pub fn database_ready(context: &AppContext) -> bool {
    let Some(config) = db_pass_config(context) else {
        return false;
    };
    let Ok(name) = DbName::parse(&config.db_name) else {
        return false;
    };
    let path = name.db_path(&context.data_dir);
    // 先确认文件存在，避免 `validate_db_open` 对缺失路径按空库创建。
    path.is_file() && validate_db_open(&path, &config.file_password).is_ok()
}

/// 查询连接池中是否存在启用状态的管理员账户。
///
/// 形参 `pool`：已迁移的 SQLCipher 连接池；调用方需先通过 [`ensure_services`] 取得连接池。
pub fn has_enabled_admin_in_pool(pool: &DbPool) -> Result<bool, AppError> {
    let conn = pool
        .get()
        .map_err(|error| AppError::from(ol_core::db::DbError::Pool(error.to_string())))?;
    has_enabled_admin(&conn).map_err(AppError::from)
}

/// 在 `.dbpass` 指向的数据库上检查是否存在启用管理员。
///
/// 打开临时连接池并执行幂等迁移后立即释放，不填充应用上下文。启动期必须先完成
/// 管理员判定再决定是否绑定服务：缺少管理员时修复页会重写 `.dbpass`，若提前绑定
/// 服务，登录仍会使用旧库并导致认证失败。
///
/// 形参 `data_dir`：应用数据目录；
/// 形参 `config`：已解密的 `.dbpass` 配置，数据库名与文件密码决定目标库。
pub fn has_enabled_admin_in_configured_db(
    data_dir: &Path,
    config: &DbPassConfig,
) -> Result<bool, AppError> {
    let name = DbName::parse(&config.db_name)?;
    let path = name.db_path(data_dir);
    let pool = open_pool(&path, &config.file_password)?;
    {
        let mut conn = pool
            .get()
            .map_err(|error| AppError::from(ol_core::db::DbError::Pool(error.to_string())))?;
        // 迁移幂等：既有库通常已迁移；半初始化库补齐 users 表后再查询。
        run_migrations(&mut conn).map_err(AppError::from)?;
    }
    let present = has_enabled_admin_in_pool(&pool)?;
    drop(pool);
    Ok(present)
}

/// 填充连接池、系统配置、配置域服务与认证服务；重复调用为无操作。
///
/// 形参 `context`：应用运行期上下文。
///
/// 认证服务最后写入：早退条件同时检查认证服务与配置域服务，避免出现认证已就绪
/// 而配置服务为空的半填充状态。
pub fn ensure_services(context: &AppContext) -> Result<(), AppError> {
    if context.auth.get().is_some() && context.config_services.get().is_some() {
        return Ok(());
    }
    let config = db_pass_config(context)
        .ok_or_else(|| AppError::internal("数据库配置缺失或无法解密，无法初始化服务"))?;
    let name = DbName::parse(&config.db_name)?;
    let path = name.db_path(&context.data_dir);

    let pool = open_pool(&path, &config.file_password)?;
    {
        let mut conn = pool
            .get()
            .map_err(|error| AppError::from(ol_core::db::DbError::Pool(error.to_string())))?;
        // 迁移幂等：初始化流程已执行过时这里为无操作。
        run_migrations(&mut conn).map_err(AppError::from)?;
    }

    // OnceLock 并发写入失败表示已由其他路径填充，保留先写入的实例即可。
    let _ = context.db_pool.set(pool.clone());
    let system_config = Arc::clone(
        context
            .system_config
            .get_or_init(|| Arc::new(SystemConfigService::new(pool.clone()))),
    );
    let services = Arc::new(ConfigServices {
        tpl: Arc::new(OcrLabelTplService::new(
            pool.clone(),
            Arc::clone(&system_config),
        )),
        sup: Arc::new(OcrLabelSupService::new(pool.clone())),
        sup_mtrl: Arc::new(OcrLabelSupMtrlService::new(pool.clone())),
        field: Arc::new(OcrLabelFieldService::new(pool.clone())),
        user: Arc::new(UserService::new(pool.clone())),
        database_query: Arc::new(DatabaseQueryService::new(pool.clone())),
    });
    let _ = context.config_services.set(services);
    // 认证服务最后写入：它可见即代表本轮全部服务已装配完成。
    let _ = context.auth.set(Arc::new(AuthService::new(pool)));
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ol_core::db::repo_users::UserRepo;
    use ol_core::db::{open_pool, run_migrations};
    use ol_core::dbpass::DbPassConfig;
    use ol_core::model::Role;
    use ol_core::service::auth::AuthService;

    use super::{has_enabled_admin_in_configured_db, has_enabled_admin_in_pool};

    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// 创建本测试独占的临时目录。
    fn temp_dir() -> PathBuf {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("ol-app-context-{}-{sequence}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 删除测试临时目录；连接池后台线程可能短暂持有文件句柄，故重试。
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
    fn should_detect_missing_enabled_admin() {
        let dir = temp_dir();
        let pool = open_pool(&dir.join("optilabel.db"), "file-pass").unwrap();
        {
            let mut conn = pool.get().unwrap();
            run_migrations(&mut conn).unwrap();
            // 新建库没有用户，必须进入管理员修复流程。
            assert!(!has_enabled_admin_in_pool(&pool).unwrap());
        }

        let auth = AuthService::new(pool.clone());
        let admin_id = auth
            .create_user("admin", "admin-pass", Role::Admin)
            .unwrap();
        assert!(has_enabled_admin_in_pool(&pool).unwrap());

        // 仅存在禁用管理员时同样必须进入修复流程。
        {
            let conn = pool.get().unwrap();
            UserRepo(&conn).set_enabled(admin_id, false).unwrap();
            assert!(!has_enabled_admin_in_pool(&pool).unwrap());
        }

        drop(auth);
        drop(pool);
        remove_temp_dir(&dir);
    }

    #[test]
    fn should_check_admin_in_configured_database_by_dbpass_target() {
        let dir = temp_dir();
        let file_password = "custom-file-pass";
        let db_path = dir.join("custom-db.db");
        let pool = open_pool(&db_path, file_password).unwrap();
        {
            let mut conn = pool.get().unwrap();
            run_migrations(&mut conn).unwrap();
        }
        let auth = AuthService::new(pool.clone());
        // 库名与文件密码均与界面默认值不同，判定必须使用 `.dbpass` 的目标库。
        let config = DbPassConfig {
            db_name: "custom-db".to_owned(),
            db_user: "sa".to_owned(),
            db_password: "db-pass".to_owned(),
            file_password: file_password.to_owned(),
            first_install_date: None,
            last_boot_time: None,
        };

        assert!(!has_enabled_admin_in_configured_db(&dir, &config).unwrap());
        assert!(!dir.join("optilabel.db").exists());

        let admin_id = auth
            .create_user("admin", "admin-pass", Role::Admin)
            .unwrap();
        assert!(has_enabled_admin_in_configured_db(&dir, &config).unwrap());

        {
            let conn = pool.get().unwrap();
            UserRepo(&conn).set_enabled(admin_id, false).unwrap();
        }
        assert!(!has_enabled_admin_in_configured_db(&dir, &config).unwrap());

        drop(auth);
        drop(pool);
        remove_temp_dir(&dir);
    }
}
