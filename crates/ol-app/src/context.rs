//! 应用运行期上下文：配置、数据目录、授权校验器、数据库连接池与各服务。
//!
//! 启动早期数据库尚未就绪，授权校验器通过 [`LazyTrialStore`] 以「服务就绪前尽力而为、
//! 就绪后共享同一实例」的方式访问 `system_config`；数据库初始化完成或启动判定确认
//! 数据库可用后，由 [`ensure_services_with_pool`] 一次性填充连接池、系统配置与认证服务。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock};

use ol_core::config::Config;
use ol_core::db::{
    DbName, DbPool, has_enabled_admin, open_pool, open_pool_if_valid, run_migrations,
};
use ol_core::dbpass::{DbPassConfig, DbPassStore};
use ol_core::error::AppError;
use ol_core::license_service::{LicenseValidator, SystemClock, TrialStore};
use ol_core::model::SYSTEM_ACTOR;
use ol_core::perf;
use ol_core::service::auth::AuthService;
use ol_core::service::database_query::DatabaseQueryService;
use ol_core::service::ocr_label_field::OcrLabelFieldService;
use ol_core::service::ocr_label_sup::OcrLabelSupService;
use ol_core::service::ocr_label_sup_mtrl::OcrLabelSupMtrlService;
use ol_core::service::ocr_label_tpl::OcrLabelTplService;
use ol_core::service::printer_tpl::PrinterTplService;
use ol_core::service::system_config::SystemConfigService;
use ol_core::service::user::UserService;
use ol_core::single_instance::InstanceGuard;
use ol_ocr::engine::{OneOcrPool, PaddlePool};
use ol_print::discovery::DiscoveryService;
use ol_server::DiscoveryApiState;
use tracing::warn;

use crate::discovery_services::DiscoveryServices;
use crate::ocr_services::{OcrServices, build_ocr_services};
use crate::ports::{
    DiscoveryPeersPort, FolderWatchPort, PrinterLister, SwappableDiscoveryPeers,
    SwappableFolderWatch,
};
use crate::print_services::PrintServices;
use crate::session::Session;
use crate::tasks::{SessionEpoch, TaskRunner};
use crate::winspool::WinPrinterLister;

/// 授权校验器共享的系统配置服务单元格；服务就绪前为空。
pub type SystemConfigCell = Arc<OnceLock<Arc<SystemConfigService>>>;

/// 配置域业务服务集合：与认证服务在同一次服务初始化中装配。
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
    /// 打印模板服务；识别中心下拉与打印模板页共用。
    pub printer_tpl: Arc<PrinterTplService>,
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
    /// OCR 应用服务集合；与配置域服务同一次装配填充。
    pub ocr_services: OnceLock<Arc<OcrServices>>,
    /// 打印服务集合；与 OCR 服务同一次装配填充，HTTP 服务同时挂载打印路由。
    pub print_services: OnceLock<Arc<PrintServices>>,
    /// 可延迟绑定的文件夹监控端口；P1 未接入时保持未接入语义。
    pub watch_port: Arc<dyn FolderWatchPort>,
    /// 文件夹监控端口的具体可替换句柄；服务装配完成后绑定真实监控服务。
    pub watch: Arc<SwappableFolderWatch>,
    /// 打印机枚举端口；生产使用 Winspool 真实枚举，测试可注入空实现。
    pub printer_lister: Arc<dyn PrinterLister>,
    /// 可延迟绑定的远程打印机发现句柄；发现服务装配完成后绑定真实服务。
    pub discovery: Arc<SwappableDiscoveryPeers>,
    /// 远程打印机发现端口；与 [`AppContext::discovery`] 指向同一实例，供页面直接使用。
    pub discovery_peers: Arc<dyn DiscoveryPeersPort>,
    /// 客户端发现服务集合；与打印服务同一次装配填充（配置非法时保持为空）。
    pub discovery_services: OnceLock<Arc<DiscoveryServices>>,
    /// 当前登录会话；登录成功前为 `None`。
    pub session: RwLock<Option<Session>>,
    /// OCR 识别日志审计人：登录写入用户名，登出、授权到期与退出恢复为系统操作人。
    ///
    /// OCR 服务在登录前装配并常驻，落库时经注入的提供者读取本状态，从而随会话切换。
    pub ocr_actor: Arc<RwLock<String>>,
    /// 后台任务执行器；阻塞型 I/O 与计算任务经它投递到线程池。
    pub tasks: Arc<TaskRunner>,
    /// 会话代际号；登出或授权到期时推进，用于丢弃旧会话在途结果。
    pub session_epoch: SessionEpoch,
    /// 单实例守卫：启动时获取，应用运行期间保持文件锁；重试路径取出并丢弃后启动新进程。
    pub instance_guard: Mutex<Option<InstanceGuard>>,
}

/// 获取互斥锁；锁中毒时取回内部值，启动流程不因单次中毒而失败。
///
/// 形参 `mutex`：目标互斥锁。
fn lock_or_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl AppContext {
    /// 存入单实例守卫；应用运行期间由上下文持有文件锁。
    ///
    /// 形参 `guard`：启动时获取的单实例守卫。
    pub fn store_instance_guard(&self, guard: InstanceGuard) {
        *lock_or_recover(&self.instance_guard) = Some(guard);
    }

    /// 取出并释放单实例守卫，返回此前是否实际持有。
    ///
    /// 启动错误页的重试路径在启动新进程前调用：守卫在函数返回时丢弃，文件锁随之释放。
    /// `AlreadyRunning` 启动分支没有上下文，因此不会执行到这里。
    pub fn release_instance_guard(&self) -> bool {
        lock_or_recover(&self.instance_guard).take().is_some()
    }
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
    // 生产路径下 `watch_port` 与 `watch` 指向同一实例，服务就绪后即可切换到真实监控；
    // 打印机枚举使用 Winspool，枚举失败由端口内部告警并退化为空列表；远程发现句柄
    // 在服务装配完成后绑定真实发现服务，绑定前按未启用处理。
    let watch = Arc::new(SwappableFolderWatch::new());
    build_context_inner(
        config,
        data_dir,
        fingerprint,
        watch.clone(),
        Arc::new(WinPrinterLister),
        watch,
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
/// 返回错误表示后台任务运行时创建失败。自定义监控端口不参与服务装配后的
/// [`AppContext::watch`] 替换，该字段只保留一个尚未绑定的空句柄。
// 生产启动统一走 `build_context`；本入口保留给需要注入端口的测试与后续装配场景。
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "保留端口注入入口给兼容测试与后续装配场景")
)]
pub fn build_context_with_ports(
    config: Config,
    data_dir: PathBuf,
    fingerprint: String,
    watch_port: Arc<dyn FolderWatchPort>,
    printer_lister: Arc<dyn PrinterLister>,
) -> Result<Arc<AppContext>, AppError> {
    build_context_inner(
        config,
        data_dir,
        fingerprint,
        watch_port,
        printer_lister,
        Arc::new(SwappableFolderWatch::new()),
    )
}

/// 上下文构建主体：端口实现与可替换监控句柄由调用方决定。
///
/// 形参 `config`：合并后的应用配置；
/// 形参 `data_dir`：应用数据目录；
/// 形参 `fingerprint`：本次启动采集的机器指纹；
/// 形参 `watch_port`：文件夹监控端口；
/// 形参 `printer_lister`：打印机枚举端口；
/// 形参 `watch`：可替换监控句柄，服务装配完成后在此绑定真实服务。
fn build_context_inner(
    config: Config,
    data_dir: PathBuf,
    fingerprint: String,
    watch_port: Arc<dyn FolderWatchPort>,
    printer_lister: Arc<dyn PrinterLister>,
    watch: Arc<SwappableFolderWatch>,
) -> Result<Arc<AppContext>, AppError> {
    let tasks = Arc::new(TaskRunner::new()?);
    let system_config: SystemConfigCell = Arc::new(OnceLock::new());
    let discovery = Arc::new(SwappableDiscoveryPeers::new());
    let store: Arc<dyn TrialStore> = Arc::new(LazyTrialStore {
        cell: Arc::clone(&system_config),
    });
    let license = LicenseValidator::new(
        data_dir.join("license.lic"),
        DbPassStore::new(data_dir.join(".dbpass")),
        store,
        Arc::new(SystemClock),
    )
    .with_fingerprint(fingerprint.clone())
    .with_policy(config.app.license);

    Ok(Arc::new(AppContext {
        config,
        data_dir,
        license: Arc::new(license),
        fingerprint,
        db_pool: OnceLock::new(),
        system_config,
        auth: OnceLock::new(),
        config_services: OnceLock::new(),
        ocr_services: OnceLock::new(),
        print_services: OnceLock::new(),
        watch_port,
        watch,
        printer_lister,
        discovery: Arc::clone(&discovery),
        discovery_peers: discovery,
        discovery_services: OnceLock::new(),
        session: RwLock::new(None),
        ocr_actor: Arc::new(RwLock::new(SYSTEM_ACTOR.to_owned())),
        tasks,
        session_epoch: SessionEpoch::new(),
        instance_guard: Mutex::new(None),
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

/// 启动期已打开的数据库：复用同一连接池完成管理员判定与服务装配，避免重复密钥派生。
pub struct StartupDatabase {
    /// 已启用 WAL 并完成迁移的连接池。
    pub pool: DbPool,
    /// 是否存在启用状态的管理员账户。
    pub has_admin: bool,
    /// `.dbpass` 指向的数据库名。
    pub db_name: String,
}

/// 启动期打开数据库并读取启用管理员状态。
///
/// 返回 `Ok(None)` 表示数据库未就绪（`.dbpass` 缺失或无法解密、库名非法、文件不存在，
/// 或密钥错误、文件损坏），由调用方路由到数据库配置页；校验通过后的 WAL 启用、迁移或
/// 管理员查询失败仍返回错误。
///
/// 形参 `context`：应用运行期上下文。
pub fn open_startup_database(context: &AppContext) -> Result<Option<StartupDatabase>, AppError> {
    let _perf = perf::scope("db.open_startup");
    let Some(config) = db_pass_config(context) else {
        return Ok(None);
    };
    let Ok(name) = DbName::parse(&config.db_name) else {
        return Ok(None);
    };
    let path = name.db_path(&context.data_dir);
    // 先确认文件存在，避免 `open_pool_if_valid` 对缺失路径按空库创建。
    if !path.is_file() {
        return Ok(None);
    }
    let Some(pool) = open_pool_if_valid(&path, &config.file_password).map_err(AppError::from)?
    else {
        return Ok(None);
    };
    {
        let _perf = perf::scope("db.open_startup.migrate");
        let mut conn = pool
            .get()
            .map_err(|error| AppError::from(ol_core::db::DbError::Pool(error.to_string())))?;
        run_migrations(&mut conn).map_err(AppError::from)?;
    }
    let has_admin = has_enabled_admin_in_pool(&pool)?;
    Ok(Some(StartupDatabase {
        pool,
        has_admin,
        db_name: config.db_name,
    }))
}

/// 查询连接池中是否存在启用状态的管理员账户。
///
/// 形参 `pool`：已迁移的 SQLCipher 连接池；调用方需先通过 [`ensure_services_with_pool`] 取得连接池。
pub fn has_enabled_admin_in_pool(pool: &DbPool) -> Result<bool, AppError> {
    let _perf = perf::scope("db.admin_query");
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
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "保留管理员判定辅助入口，供测试与诊断复用")
)]
pub fn has_enabled_admin_in_configured_db(
    data_dir: &Path,
    config: &DbPassConfig,
) -> Result<bool, AppError> {
    let _perf = perf::scope("db.admin_check");
    let name = DbName::parse(&config.db_name)?;
    let path = name.db_path(data_dir);
    let pool = open_pool(&path, &config.file_password)?;
    {
        let _perf = perf::scope("db.admin_check.migrate");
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

/// 填充连接池、系统配置、配置域服务、OCR 服务、打印服务、发现服务与认证服务；
/// 顺序重复调用为无操作。
///
/// 形参 `context`：应用运行期上下文。
///
/// 认证服务最后写入：早退条件同时检查认证服务、配置域服务、OCR 服务与打印服务，避免
/// 出现认证已就绪而其余服务为空的半填充状态。OCR 引擎池构造只保存数据目录，不加载模型，
/// 因此不会因缺少模型文件导致启动失败；字体扫描失败只记录警告（`FontRegistry::discover`
/// 内部降级）。打印服务装配失败（如 Provider 类型冲突等内部配置错误）向上返回错误并保持
/// 认证未就绪以便重试。发现服务配置非法时记录告警并按「远程发现未启用」降级（不阻止
/// 桌面端）；发现启用时在启动 HTTP 之前启动，使状态/对端接口立即可用。HTTP 服务绑定失败
/// 只记录警告，桌面端继续可用；打印服务就绪时 HTTP 服务同时挂载打印 REST 与 `/ws/print`，
/// 发现启用时再合并发现 REST 与 `/ws/discovery`。
///
/// 早退检查不是原子操作：并发调用会各自装配并启动 HTTP 服务，启动路径因此由界面层
/// `StartupGate` 串行化，本函数不承担并发去重。
/// 以可选预打开连接池装配服务；`preopened` 非空时直接复用，避免启动期重复开库派生密钥。
///
/// 形参 `context`：应用运行期上下文；
/// 形参 `preopened`：调用方已打开并校验过的连接池，`None` 表示由本函数自行打开。
pub fn ensure_services_with_pool(
    context: &AppContext,
    preopened: Option<DbPool>,
) -> Result<(), AppError> {
    let _perf = perf::scope("services.ensure");
    if context.auth.get().is_some()
        && context.config_services.get().is_some()
        && context.ocr_services.get().is_some()
        && context.print_services.get().is_some()
    {
        return Ok(());
    }
    let pool = match preopened {
        Some(pool) => pool,
        None => {
            let config = db_pass_config(context)
                .ok_or_else(|| AppError::internal("数据库配置缺失或无法解密，无法初始化服务"))?;
            let name = DbName::parse(&config.db_name)?;
            let path = name.db_path(&context.data_dir);
            open_pool(&path, &config.file_password)?
        }
    };
    {
        let _perf = perf::scope("services.open_db_migrate");
        let mut conn = pool
            .get()
            .map_err(|error| AppError::from(ol_core::db::DbError::Pool(error.to_string())))?;
        // 迁移幂等：初始化流程已执行过时这里为无操作。
        run_migrations(&mut conn).map_err(AppError::from)?;
    }

    // OnceLock 并发写入失败表示已由其他路径填充，保留先写入的实例即可。
    let _ = context.db_pool.set(pool.clone());
    // 引擎池只保存数据目录；系统配置切换引擎/档位时经失效钩子让下一次识别重建引擎。
    let paddle = Arc::new(PaddlePool::new(context.data_dir.clone()));
    let oneocr = Arc::new(OneOcrPool::new(context.data_dir.clone()));
    let system_config = Arc::clone(context.system_config.get_or_init(|| {
        let paddle = Arc::clone(&paddle);
        let oneocr = Arc::clone(&oneocr);
        let invalidator: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            paddle.invalidate();
            oneocr.invalidate();
        });
        Arc::new(SystemConfigService::new_with_invalidator(
            pool.clone(),
            Some(invalidator),
        ))
    }));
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
        printer_tpl: Arc::new(PrinterTplService::new(pool.clone())),
    });
    // OCR 服务可能包含未来可失败步骤：先装配再写入配置服务，失败时保持认证未就绪以便重试。
    let ocr = {
        let _perf = perf::scope("services.build_ocr");
        build_ocr_services(
            context,
            &services,
            Arc::clone(&system_config),
            pool.clone(),
            paddle,
            oneocr,
            Arc::clone(&context.tasks),
        )?
    };
    // 打印服务同样先装配：Provider 冲突等内部配置错误时保持认证未就绪以便重试。
    let print = {
        let _perf = perf::scope("services.build_print");
        PrintServices::build(context, &pool, &context.config.print)?
    };
    let _ = context.config_services.set(services);
    let _ = context.ocr_services.set(Arc::clone(&ocr));
    let _ = context.print_services.set(Arc::clone(&print));
    // 系统配置页经公开端口启停监控，绑定后与自动恢复共用同一服务实例。
    context.watch.set_service(Arc::clone(&ocr.watch));
    // 发现服务：配置非法时降级为未启用（源 Spring 校验失败会终止上下文，差异见 parity）；
    // 启用时先启动，再由 HTTP 合并发现路由，保证状态/对端接口立即可用。启动超时时服务
    // 已回滚为未运行（可重试），此轮按「远程发现不可用」降级。
    let _perf_discovery = perf::scope("services.discovery");
    match DiscoveryServices::build(&context.config, &print) {
        Ok(discovery) => {
            context.discovery.bind(Arc::clone(&discovery.service));
            if let Err(error) = discovery.start(&context.tasks) {
                warn!("客户端发现服务启动失败（本次按远程发现不可用处理）: {error}");
            }
            let _ = context.discovery_services.set(discovery);
        }
        Err(error) => {
            warn!("客户端发现服务装配失败（远程发现按未启用处理）: {error}");
        }
    }
    let discovery_state = context
        .discovery_services
        .get()
        .filter(|discovery| discovery.enabled() && discovery.service.is_running())
        .map(|discovery| {
            Arc::new(DiscoveryApiState::new(
                Arc::clone(&discovery.service) as Arc<dyn DiscoveryService>
            ))
        });
    drop(_perf_discovery);
    // 源 Spring 服务随应用常驻启动；P2 绑定失败不阻止桌面端，诊断状态显示未启动。
    {
        let _perf_http = perf::scope("services.http_start");
        if let Err(error) = ocr.start_server(
            context.config.server.port,
            Some(Arc::clone(&print.api_state)),
            discovery_state,
        ) {
            warn!("OCR/打印/发现 HTTP 服务启动失败（桌面端继续运行）: {error}");
        }
    }
    // 认证服务最后写入：它可见即代表本轮全部服务已装配完成。
    let _ = context.auth.set(Arc::new(AuthService::new(pool)));
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use ol_core::config;
    use ol_core::db::repo_users::UserRepo;
    use ol_core::db::{open_pool, run_migrations};
    use ol_core::dbpass::DbPassConfig;
    use ol_core::model::Role;
    use ol_core::service::auth::AuthService;
    use ol_core::single_instance::try_acquire;
    use ol_print::discovery::DiscoveryService;

    use super::{
        build_context, build_context_with_ports, has_enabled_admin_in_configured_db,
        has_enabled_admin_in_pool,
    };
    use crate::pages::db_setup::{DbSetupForm, initialize_database};
    use crate::pages::prepare_services;
    use crate::ports::{EmptyPrinterLister, FolderWatchPort, UnavailableFolderWatch};
    use crate::shutdown::shutdown;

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
    fn should_release_instance_guard_so_restart_can_reacquire_lock() {
        let dir = temp_dir();
        let lock_path = dir.join("optilabel.lock");
        let context = build_context(config::defaults(), dir.clone(), "test-fp".to_owned()).unwrap();
        // 上下文初始没有守卫：重启路径可安全跳过解锁。
        assert!(!context.release_instance_guard());

        let guard = try_acquire(&lock_path, 0).expect("首次获取单实例守卫");
        // 持锁期间第二次获取失败：确认锁真实生效，后续断言才有意义。
        assert!(try_acquire(&lock_path, 0).is_err());
        context.store_instance_guard(guard);
        assert!(context.release_instance_guard());
        // 守卫已丢弃：重启后的新进程可立即重新获取同一把锁。
        let reacquired = try_acquire(&lock_path, 0).expect("释放后应可重新获取");
        // 重复释放为空操作，不得 panic。
        assert!(!context.release_instance_guard());

        drop(reacquired);
        drop(context);
        remove_temp_dir(&dir);
    }

    #[test]
    fn should_keep_custom_watch_port_when_building_context_with_ports() {
        let dir = temp_dir();
        let custom: Arc<dyn FolderWatchPort> = Arc::new(UnavailableFolderWatch);
        let context = build_context_with_ports(
            config::defaults(),
            dir.clone(),
            "test-fp".to_owned(),
            custom,
            Arc::new(EmptyPrinterLister),
        )
        .unwrap();

        // 自定义端口与可替换句柄解耦：句柄保持未绑定，端口保持 P1 未接入语义。
        assert!(!context.watch.is_watching());
        assert!(!context.watch_port.is_watching());
        assert!(context.watch_port.start(Path::new("C:/watch")).is_err());

        drop(context);
        remove_temp_dir(&dir);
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

    #[test]
    fn should_assemble_print_services_and_serve_print_routes() {
        let dir = temp_dir();
        let mut config = config::defaults();
        // 端口 0 由内核分配：测试并行运行不争抢固定端口。
        config.server.port = 0;
        let context = build_context(config, dir.clone(), "test-fp".to_owned()).unwrap();
        initialize_database(&context.data_dir, &db_setup_form()).unwrap();
        prepare_services(&context).unwrap();

        // 打印服务与 OCR 服务在同一轮装配中填充。
        assert!(context.print_services.get().is_some());
        let ocr = context.ocr_services.get().unwrap();
        let addr = ocr
            .server
            .lock()
            .unwrap()
            .as_ref()
            .expect("HTTP 服务应已启动")
            .addr;
        // 合并路由可访问：打印连接测试返回固定文案与服务器时间。
        let response = http_get(
            SocketAddr::from(([127, 0, 0, 1], addr.port())),
            "/api/print/connect-test",
        );
        assert!(
            response.contains("connect succeed"),
            "打印连接测试应可访问: {response}"
        );
        assert!(response.contains("\"y\""), "连接状态应为 y: {response}");

        shutdown(&context);
        drop(context);
        remove_temp_dir(&dir);
    }

    #[test]
    fn should_assemble_disabled_discovery_and_report_no_remote_peers() {
        let dir = temp_dir();
        let mut config = config::defaults();
        config.server.port = 0;
        // 默认 discovery.enabled=false：服务对象存在但未启动，端口按未启用返回 None。
        // 发现端口显式给出合法值，避免测试用临时 HTTP 端口 0 触发发现配置校验失败。
        config.discovery.port = Some(8080);
        let context = build_context(config, dir.clone(), "test-fp".to_owned()).unwrap();
        initialize_database(&context.data_dir, &db_setup_form()).unwrap();
        prepare_services(&context).unwrap();

        let discovery = context
            .discovery_services
            .get()
            .expect("发现服务装配应为禁用状态对象");
        assert!(!discovery.enabled());
        assert!(!discovery.service.is_running());
        assert_eq!(context.discovery_peers.discover_peers(), None);
        let status = discovery.service.status();
        assert!(!status.enabled);
        assert_eq!(status.peer_count, 0);
        assert!(status.active_providers.is_empty());

        let addr = context
            .ocr_services
            .get()
            .unwrap()
            .server
            .lock()
            .unwrap()
            .as_ref()
            .expect("HTTP 服务应已启动")
            .addr;
        // 未启用发现：源控制器 Bean 缺失等价于 404。
        let response = http_get(
            SocketAddr::from(([127, 0, 0, 1], addr.port())),
            "/api/discovery/status",
        );
        assert!(
            response.starts_with("HTTP/1.1 404"),
            "未启用发现时路由应为 404: {response}"
        );

        shutdown(&context);
        drop(context);
        remove_temp_dir(&dir);
    }

    #[test]
    fn should_start_and_stop_enabled_discovery_without_providers() {
        let dir = temp_dir();
        let mut config = config::defaults();
        config.server.port = 0;
        config.discovery.enabled = true;
        // 服务器端口 0 仅用于测试监听；发现端口需显式给出合法值（源 @Min(1) 同样拒绝 0）。
        config.discovery.port = Some(8080);
        // 三个子 Provider 均关闭：不监听任何发现端口，仅验证编排与接口装配。
        let context = build_context(config, dir.clone(), "test-fp".to_owned()).unwrap();
        initialize_database(&context.data_dir, &db_setup_form()).unwrap();
        prepare_services(&context).unwrap();

        let discovery = context
            .discovery_services
            .get()
            .expect("启用发现后应装配服务");
        assert!(discovery.enabled());
        assert!(discovery.service.is_running());
        let status = discovery.service.status();
        assert!(status.enabled);
        assert_eq!(status.peer_count, 0);
        assert!(status.active_providers.is_empty());
        assert_eq!(context.discovery_peers.discover_peers(), Some(Vec::new()));

        let addr = context
            .ocr_services
            .get()
            .unwrap()
            .server
            .lock()
            .unwrap()
            .as_ref()
            .expect("HTTP 服务应已启动")
            .addr;
        let response = http_get(
            SocketAddr::from(([127, 0, 0, 1], addr.port())),
            "/api/discovery/status",
        );
        assert!(
            response.contains("\"enabled\":true"),
            "发现状态接口应返回启用: {response}"
        );
        assert!(
            response.contains("\"activeProviders\":[]"),
            "无子 Provider 时 activeProviders 应为空: {response}"
        );

        shutdown(&context);
        assert!(!discovery.service.is_running(), "停机后发现服务应停止");
        // 幂等：再次停机不 panic。
        shutdown(&context);
        drop(context);
        remove_temp_dir(&dir);
    }

    #[test]
    fn should_fail_soft_when_discovery_config_invalid() {
        let dir = temp_dir();
        let mut config = config::defaults();
        config.server.port = 0;
        config.discovery.enabled = true;
        // peerTimeout 低于源下限：属性映射失败，应用其余服务仍应可用。
        config.discovery.peer_timeout = 999;
        let context = build_context(config, dir.clone(), "test-fp".to_owned()).unwrap();
        initialize_database(&context.data_dir, &db_setup_form()).unwrap();
        prepare_services(&context).unwrap();

        assert!(context.discovery_services.get().is_none());
        assert_eq!(context.discovery_peers.discover_peers(), None);
        assert!(context.print_services.get().is_some());

        shutdown(&context);
        drop(context);
        remove_temp_dir(&dir);
    }

    /// 构造与停机测试一致的标准数据库初始化表单。
    fn db_setup_form() -> DbSetupForm {
        DbSetupForm {
            db_name: "optilabel".to_owned(),
            db_user: "sa".to_owned(),
            db_password: "db-pass".to_owned(),
            confirm_db_password: "db-pass".to_owned(),
            file_password: "file-pass".to_owned(),
            confirm_file_password: "file-pass".to_owned(),
            admin_username: "admin".to_owned(),
            admin_password: "admin-pass".to_owned(),
            confirm_admin_password: "admin-pass".to_owned(),
        }
    }

    /// 以原始 TCP 发送最小 HTTP/1.1 GET 请求并读取完整响应（仅测试使用）。
    ///
    /// 形参 `addr`：目标监听地址；
    /// 形参 `path`：请求路径。
    fn http_get(addr: SocketAddr, path: &str) -> String {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        response
    }
}
