//! 数据库初始化表单与原子初始化流程。
//!
//! 初始化顺序固定为：校验表单 → 建库并迁移 → 确保存在启用管理员 → 最后写入
//! `.dbpass`。失败时只回滚本次新建的数据库文件（含 WAL/SHM 旁文件）；调用前已存在
//! 的数据库（例如仅丢失 `.dbpass`，或需要补建管理员）一律保留。由于 `.dbpass` 最后
//! 写入，失败时不会留下可被启动判定误认为「数据库已就绪」的配置。

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use ol_core::db::{DbName, has_enabled_admin, open_pool, run_migrations};
use ol_core::dbpass::{DbPassConfig, DbPassStore};
use ol_core::error::{AppError, BusinessCode};
use ol_core::license_service::{Clock, SystemClock, java_local_datetime_to_string};
use ol_core::service::auth::AuthService;
use slint::{ComponentHandle, Timer};

use super::{PAGE_DB_SETUP, StartupController, login, prepare_services};
use crate::app::AppWindow;
use crate::context;

/// 删除半成品数据库文件的最大尝试次数；Windows 上连接池后台线程可能短暂持有句柄。
const REMOVE_ATTEMPTS: u32 = 50;

/// 删除半成品数据库文件的尝试间隔。
const REMOVE_RETRY_DELAY: Duration = Duration::from_millis(20);

/// 数据库初始化表单输入。
#[derive(Clone, Default, PartialEq, Eq)]
pub struct DbSetupForm {
    /// 数据库名称（不含扩展名）。
    pub db_name: String,
    /// 数据库账户。
    pub db_user: String,
    /// 数据库密码。
    pub db_password: String,
    /// 确认数据库密码。
    pub confirm_db_password: String,
    /// SQLCipher 文件加密密码。
    pub file_password: String,
    /// 确认文件加密密码。
    pub confirm_file_password: String,
    /// 管理员用户名。
    pub admin_username: String,
    /// 管理员密码。
    pub admin_password: String,
    /// 确认管理员密码。
    pub confirm_admin_password: String,
}

impl fmt::Debug for DbSetupForm {
    /// 输出调试表示，所有密码及其确认字段脱敏为 `<redacted>`，其余字段保持原值。
    ///
    /// 形参 `f`：目标格式化器；
    /// 返回值：写入格式化输出失败时返回格式化错误。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DbSetupForm")
            .field("db_name", &self.db_name)
            .field("db_user", &self.db_user)
            .field("db_password", &"<redacted>")
            .field("confirm_db_password", &"<redacted>")
            .field("file_password", &"<redacted>")
            .field("confirm_file_password", &"<redacted>")
            .field("admin_username", &self.admin_username)
            .field("admin_password", &"<redacted>")
            .field("confirm_admin_password", &"<redacted>")
            .finish()
    }
}

/// 校验数据库初始化表单，返回全部问题（中文、一条一个问题）。
///
/// 形参 `form`：数据库初始化表单输入。
pub fn validate(form: &DbSetupForm) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();

    let db_name = form.db_name.trim();
    if db_name.is_empty() {
        errors.push("数据库名称不能为空".to_owned());
    } else if DbName::parse(db_name).is_err() {
        errors.push("数据库名称格式不正确".to_owned());
    }
    if form.db_user.trim().is_empty() {
        errors.push("数据库账户不能为空".to_owned());
    }
    if form.db_password.is_empty() {
        errors.push("数据库密码不能为空".to_owned());
    } else if form.db_password != form.confirm_db_password {
        errors.push("数据库密码两次输入不一致".to_owned());
    }
    if form.file_password.is_empty() {
        errors.push("文件加密密码不能为空".to_owned());
    } else if form.file_password != form.confirm_file_password {
        errors.push("文件加密密码两次输入不一致".to_owned());
    }
    if form.admin_username.trim().is_empty() {
        errors.push("管理员用户名不能为空".to_owned());
    }
    if form.admin_password.is_empty() {
        errors.push("管理员密码不能为空".to_owned());
    } else if form.admin_password != form.confirm_admin_password {
        errors.push("管理员密码两次输入不一致".to_owned());
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// 原子初始化数据库：校验表单、建库迁移、确保启用管理员，最后写入 `.dbpass`。
///
/// 失败时仅删除本次新建的数据库文件（含 WAL/SHM 旁文件），调用前已存在的数据库保留。
///
/// 形参 `data_dir`：应用数据目录；
/// 形参 `form`：数据库初始化表单输入。
pub fn initialize_database(data_dir: &Path, form: &DbSetupForm) -> Result<(), AppError> {
    initialize_database_with_admin(data_dir, form, |auth, form| {
        auth.ensure_enabled_admin(form.admin_username.trim(), &form.admin_password)
            .map(|_| ())
    })
}

/// 带管理员确保钩子的初始化入口；供测试注入故障以验证回滚。
///
/// 形参 `data_dir`：应用数据目录；
/// 形参 `form`：数据库初始化表单输入；
/// 形参 `create_admin`：管理员确保步骤（新建或修复禁用管理员），失败时触发整体回滚（仅限本次新建的数据库）。
fn initialize_database_with_admin(
    data_dir: &Path,
    form: &DbSetupForm,
    create_admin: impl FnOnce(&AuthService, &DbSetupForm) -> Result<(), AppError>,
) -> Result<(), AppError> {
    if let Err(errors) = validate(form) {
        return Err(AppError::business(
            BusinessCode::BadRequest,
            errors.join("\n"),
        ));
    }
    // 校验已保证数据库名合法，这里的错误分支仅用于收敛类型。
    let db_name = DbName::parse(form.db_name.trim())?;
    fs::create_dir_all(data_dir)
        .map_err(|error| AppError::internal(format!("创建数据目录失败：{error}")))?;
    let db_path = db_name.db_path(data_dir);
    // 必须在打开前记录：`validate_db_open` 会为缺失路径创建空库，打开后再判断会失真。
    let db_existed = db_path.exists();

    let result = create_database(&db_name, &db_path, data_dir, form, create_admin);
    if let Err(error) = result {
        // 既有数据库（含用户数据）不能因本次操作失败而删除；只回滚本次新建的库。
        if !db_existed {
            remove_database_files(&db_path);
        }
        return Err(error);
    }
    Ok(())
}

/// 执行建库、迁移、确保启用管理员与 `.dbpass` 写入；失败时由调用方负责回滚。
///
/// 既有数据库若已存在启用管理员（例如仅丢失 `.dbpass`），跳过管理员确保步骤，
/// 直接复用现有账户写入配置，避免重名错误导致初始化失败。
///
/// 形参 `db_name`：已校验的数据库名；
/// 形参 `db_path`：数据库文件路径；
/// 形参 `data_dir`：应用数据目录（`.dbpass` 所在目录）；
/// 形参 `form`：数据库初始化表单输入；
/// 形参 `create_admin`：管理员确保步骤。
fn create_database(
    db_name: &DbName,
    db_path: &Path,
    data_dir: &Path,
    form: &DbSetupForm,
    create_admin: impl FnOnce(&AuthService, &DbSetupForm) -> Result<(), AppError>,
) -> Result<(), AppError> {
    let pool = open_pool(db_path, &form.file_password)?;
    {
        let mut conn = pool
            .get()
            .map_err(|error| AppError::from(ol_core::db::DbError::Pool(error.to_string())))?;
        run_migrations(&mut conn).map_err(AppError::from)?;
    }

    let auth = AuthService::new(pool.clone());
    let has_admin = {
        let conn = pool
            .get()
            .map_err(|error| AppError::from(ol_core::db::DbError::Pool(error.to_string())))?;
        has_enabled_admin(&conn).map_err(AppError::from)?
    };
    // 既有库已有启用管理员时无需也无法重复创建同名账户，直接进入配置写入。
    if !has_admin {
        create_admin(&auth, form)?;
    }
    {
        let conn = pool
            .get()
            .map_err(|error| AppError::from(ol_core::db::DbError::Pool(error.to_string())))?;
        if !has_enabled_admin(&conn).map_err(AppError::from)? {
            return Err(AppError::business(
                BusinessCode::BusinessError,
                "初始化后未找到启用状态的管理员账户",
            ));
        }
    }
    drop(auth);
    drop(pool);

    // `.dbpass` 必须最后写入：它是启动判定认为「数据库已就绪」的信号。
    let now = java_local_datetime_to_string(SystemClock.now_local());
    let config = DbPassConfig {
        db_name: db_name.as_str().to_owned(),
        db_user: form.db_user.trim().to_owned(),
        db_password: form.db_password.clone(),
        file_password: form.file_password.clone(),
        first_install_date: Some(now.clone()),
        last_boot_time: Some(now),
    };
    DbPassStore::new(data_dir.join(".dbpass")).write(&config)
}

/// 删除数据库文件及其 WAL/SHM 旁文件，按固定间隔重试以容忍句柄延迟释放。
///
/// 形参 `db_path`：数据库文件路径。
fn remove_database_files(db_path: &Path) {
    for path in sidecar_paths(db_path) {
        for _ in 0..REMOVE_ATTEMPTS {
            if !path.exists() || fs::remove_file(&path).is_ok() {
                break;
            }
            std::thread::sleep(REMOVE_RETRY_DELAY);
        }
    }
}

/// 返回数据库主文件与 WAL/SHM 旁文件的路径列表。
///
/// 形参 `db_path`：数据库文件路径。
fn sidecar_paths(db_path: &Path) -> Vec<PathBuf> {
    let mut paths = vec![db_path.to_path_buf()];
    for suffix in ["-wal", "-shm"] {
        let mut name = db_path.as_os_str().to_os_string();
        name.push(suffix);
        paths.push(PathBuf::from(name));
    }
    paths
}

/// 数据库修复页的预填值：目标库名与 `.dbpass` 中的连接凭据。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RepairPrefill {
    /// 目标数据库名称。
    pub db_name: String,
    /// 数据库账户。
    pub db_user: String,
    /// 数据库密码。
    pub db_password: String,
    /// SQLCipher 文件加密密码。
    pub file_password: String,
}

/// 由 `.dbpass` 配置生成修复页预填值。
///
/// 形参 `db_name`：启动状态给出的目标库名（`.dbpass` 无法解密时的兜底）；
/// 形参 `config`：已解密的 `.dbpass` 配置；`None` 时仅保留目标库名。
///
/// 修复既有库必须沿用原文件密码才能打开数据库，因此连接凭据全部取自 `.dbpass`，
/// 而不是让用户重新输入。
pub fn repair_prefill(db_name: &str, config: Option<&DbPassConfig>) -> RepairPrefill {
    match config {
        Some(config) => RepairPrefill {
            db_name: config.db_name.clone(),
            db_user: config.db_user.clone(),
            db_password: config.db_password.clone(),
            file_password: config.file_password.clone(),
        },
        // `.dbpass` 不可解密时仍给出启动状态中的目标库名，其余字段交给用户填写。
        None => RepairPrefill {
            db_name: db_name.to_owned(),
            ..RepairPrefill::default()
        },
    }
}

/// 绑定数据库初始化页的提交回调。
///
/// 形参 `controller`：启动流控制器，提供数据目录与服务状态。
pub fn bind(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let controller = Rc::clone(controller);
    window.on_submit_db_setup(move || submit(&controller));
}

/// 进入数据库初始化页：重置提示状态，数据库名为空时回填默认值。
///
/// 形参 `controller`：启动流控制器。
pub fn show(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    if window.get_db_name().is_empty() {
        window.set_db_name("optilabel".into());
    }
    window.set_db_setup_repair_mode(false);
    window.set_db_setup_repair_notice("".into());
    reset_feedback(&window);
    window.set_page(PAGE_DB_SETUP);
}

/// 进入数据库修复页：显示独立标题与修复原因，预填 `.dbpass` 的目标库与连接凭据。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `notice`：修复原因提示；
/// 形参 `db_name`：既有 `.dbpass` 指向的数据库名，`.dbpass` 不可解密时作为兜底预填。
pub fn show_repair(controller: &Rc<StartupController>, notice: &str, db_name: &str) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let config = context::db_pass_config(&controller.context);
    let prefill = repair_prefill(db_name, config.as_ref());
    window.set_db_name(prefill.db_name.into());
    window.set_db_user(prefill.db_user.into());
    window.set_db_password(prefill.db_password.clone().into());
    window.set_confirm_db_password(prefill.db_password.into());
    window.set_file_password(prefill.file_password.clone().into());
    window.set_confirm_file_password(prefill.file_password.into());
    // 修复必须显式输入新的管理员账户，避免沿用上次残留的密码。
    window.set_admin_username("".into());
    window.set_admin_password("".into());
    window.set_confirm_admin_password("".into());
    window.set_db_setup_repair_mode(true);
    window.set_db_setup_repair_notice(notice.into());
    reset_feedback(&window);
    window.set_page(PAGE_DB_SETUP);
}

/// 复位成功与错误提示、忙碌标记。
///
/// 形参 `window`：主窗口组件实例。
fn reset_feedback(window: &AppWindow) {
    window.set_db_setup_error_text("".into());
    window.set_db_setup_success(false);
    window.set_db_setup_busy(false);
}

/// 收集表单并在后台线程执行原子初始化与服务准备，成功后 1 秒进入登录页。
///
/// 形参 `controller`：启动流控制器。
fn submit(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    if window.get_db_setup_busy() {
        return;
    }

    let form = DbSetupForm {
        db_name: window.get_db_name().to_string(),
        db_user: window.get_db_user().to_string(),
        db_password: window.get_db_password().to_string(),
        confirm_db_password: window.get_confirm_db_password().to_string(),
        file_password: window.get_file_password().to_string(),
        confirm_file_password: window.get_confirm_file_password().to_string(),
        admin_username: window.get_admin_username().to_string(),
        admin_password: window.get_admin_password().to_string(),
        confirm_admin_password: window.get_confirm_admin_password().to_string(),
    };

    if let Err(errors) = validate(&form) {
        window.set_db_setup_error_text(errors.join("\n").into());
        return;
    }

    window.set_db_setup_busy(true);
    window.set_db_setup_success(false);
    window.set_db_setup_error_text("".into());

    let context = Arc::clone(&controller.context);
    controller.spawn_task(
        move || {
            // 建库与服务准备在同一后台任务内完成：服务未就绪前界面不会看到成功状态。
            initialize_database(&context.data_dir, &form)?;
            prepare_services(&context)
        },
        |controller, result| {
            let Some(window) = controller.window.upgrade() else {
                return;
            };
            match result {
                Ok(()) => {
                    controller.app_state.refresh_close_action();
                    // 成功提示展示期间保持 busy，直到 1 秒后的 Timer 一并复位并进入登录页。
                    window.set_db_setup_success(true);
                    let weak_window = window.as_weak();
                    let weak_controller = Rc::downgrade(controller);
                    Timer::single_shot(Duration::from_secs(1), move || {
                        if let Some(window) = weak_window.upgrade() {
                            window.set_db_setup_success(false);
                            window.set_db_setup_busy(false);
                            if let Some(controller) = weak_controller.upgrade() {
                                login::show(&controller);
                            }
                        }
                    });
                }
                Err(error) => {
                    window.set_db_setup_busy(false);
                    window.set_db_setup_error_text(format!("初始化失败: {error}").into());
                }
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ol_core::db::repo_users::UserRepo;
    use ol_core::db::{DbName, has_enabled_admin, open_pool, run_migrations};
    use ol_core::dbpass::{DbPassConfig, DbPassStore};
    use ol_core::error::{AppError, BusinessCode};
    use ol_core::model::Role;
    use ol_core::service::auth::AuthService;

    use super::repair_prefill;
    use super::{DbSetupForm, initialize_database, initialize_database_with_admin, validate};

    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// 创建本测试独占的临时目录。
    fn temp_dir() -> PathBuf {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("ol-app-db-setup-{}-{sequence}", std::process::id()));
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

    /// 构造合法的表单输入。
    fn sample_form() -> DbSetupForm {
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

    #[test]
    fn should_redact_passwords_in_debug_output() {
        let form = sample_form();
        let output = format!("{form:?}");

        for secret in ["db-pass", "file-pass", "admin-pass"] {
            assert!(
                !output.contains(secret),
                "调试输出不得包含明文密码 {secret}：{output}"
            );
        }
        assert_eq!(
            output.matches("<redacted>").count(),
            6,
            "六个密码字段均应脱敏：{output}"
        );
        for visible in ["DbSetupForm", "optilabel", "sa", "admin"] {
            assert!(
                output.contains(visible),
                "非密码字段应正常输出 {visible}：{output}"
            );
        }
    }

    #[test]
    fn should_validate_form() {
        let mut form = sample_form();
        form.db_name = "../bad".to_owned();
        form.db_user.clear();
        form.confirm_db_password = "different".to_owned();
        form.confirm_file_password.clear();
        form.admin_username.clear();

        let errors = validate(&form).unwrap_err();
        for expected in [
            "数据库名称格式不正确",
            "数据库账户不能为空",
            "数据库密码两次输入不一致",
            "文件加密密码两次输入不一致",
            "管理员用户名不能为空",
        ] {
            assert!(
                errors.contains(&expected.to_owned()),
                "缺少校验错误：{expected}，实际：{errors:?}"
            );
        }
        assert!(validate(&sample_form()).is_ok());

        // 空数据库名只提示必填，不再叠加格式错误。
        let mut empty_name = sample_form();
        empty_name.db_name.clear();
        let errors = validate(&empty_name).unwrap_err();
        assert_eq!(errors, vec!["数据库名称不能为空".to_owned()]);
    }

    #[test]
    fn should_initialize_atomically() {
        let dir = temp_dir();
        let form = sample_form();
        initialize_database(&dir, &form).unwrap();

        let store = DbPassStore::new(dir.join(".dbpass"));
        let config = store.read().unwrap();
        assert_eq!(config.db_name, "optilabel");
        assert_eq!(config.db_user, "sa");
        assert_eq!(config.db_password, "db-pass");
        assert_eq!(config.file_password, "file-pass");
        assert!(config.first_install_date.is_some());
        assert!(config.last_boot_time.is_some());

        let db_path = DbName::parse(&config.db_name).unwrap().db_path(&dir);
        assert!(db_path.is_file());
        let pool = open_pool(&db_path, &config.file_password).unwrap();
        let conn = pool.get().unwrap();
        assert!(has_enabled_admin(&conn).unwrap());
        drop(conn);
        let auth = AuthService::new(pool.clone());
        let admin = auth.authenticate("admin", "admin-pass").unwrap();
        assert_eq!(admin.role, Role::Admin);
        assert!(admin.enabled);
        drop(auth);
        drop(pool);

        // 故障注入：管理员创建失败时必须删除半成品数据库，且不写 `.dbpass`。
        let failed_dir = temp_dir();
        let error = initialize_database_with_admin(&failed_dir, &form, |_auth, _form| {
            Err(AppError::internal("模拟创建管理员失败"))
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "模拟创建管理员失败");
        assert!(!failed_dir.join("optilabel.db").exists());
        assert!(!failed_dir.join("optilabel.db-wal").exists());
        assert!(!failed_dir.join("optilabel.db-shm").exists());
        assert!(!failed_dir.join(".dbpass").exists());

        remove_temp_dir(&dir);
        remove_temp_dir(&failed_dir);
    }

    #[test]
    fn should_recover_dbpass_for_existing_database_with_enabled_admin() {
        let dir = temp_dir();
        let form = sample_form();
        initialize_database(&dir, &form).unwrap();

        // 模拟 `.dbpass` 丢失：数据库与管理员仍在，再次初始化必须复用现有管理员。
        let dbpass_path = dir.join(".dbpass");
        fs::remove_file(&dbpass_path).unwrap();
        initialize_database(&dir, &form).unwrap();

        let config = DbPassStore::new(dbpass_path.clone()).read().unwrap();
        assert_eq!(config.db_name, form.db_name);
        assert_eq!(config.file_password, form.file_password);
        let db_path = DbName::parse(&config.db_name).unwrap().db_path(&dir);
        // 既有数据库（含可能存在的 WAL/SHM 旁文件）不得被删除。
        assert!(db_path.is_file());
        assert!(dbpass_path.is_file());

        remove_temp_dir(&dir);
    }

    #[test]
    fn should_repair_disabled_admin_with_same_username() {
        let dir = temp_dir();
        let form = sample_form();
        initialize_database(&dir, &form).unwrap();

        let db_path = DbName::parse(&form.db_name).unwrap().db_path(&dir);
        let admin_id = {
            let pool = open_pool(&db_path, &form.file_password).unwrap();
            let conn = pool.get().unwrap();
            let repo = UserRepo(&conn);
            let admin = repo.find_by_username("admin").unwrap().unwrap();
            repo.set_enabled(admin.id, false).unwrap();
            admin.id
        };

        // 修复提交同名管理员与新密码，既有库不得被当作新建库回滚。
        let mut repair_form = form.clone();
        repair_form.admin_password = "new-admin-pass".to_owned();
        repair_form.confirm_admin_password = "new-admin-pass".to_owned();
        initialize_database(&dir, &repair_form).unwrap();
        assert!(db_path.is_file());

        let config = DbPassStore::new(dir.join(".dbpass")).read().unwrap();
        assert_eq!(config.db_user, repair_form.db_user);
        assert_eq!(config.db_password, repair_form.db_password);
        let pool = open_pool(&db_path, &config.file_password).unwrap();
        let auth = AuthService::new(pool.clone());
        let admin = auth.authenticate("admin", "new-admin-pass").unwrap();
        assert_eq!(admin.id, admin_id);
        assert_eq!(admin.role, Role::Admin);
        assert!(admin.enabled);
        assert_eq!(
            auth.authenticate("admin", "admin-pass").unwrap_err(),
            AppError::business(BusinessCode::BusinessError, "用户名或密码错误")
        );
        drop(auth);
        drop(pool);

        remove_temp_dir(&dir);
    }

    #[test]
    fn should_reject_operator_username_and_keep_existing_database() {
        let dir = temp_dir();
        let form = sample_form();
        let db_name = DbName::parse(&form.db_name).unwrap();
        let db_path = db_name.db_path(&dir);
        fs::create_dir_all(&dir).unwrap();
        let operator_id = {
            let pool = open_pool(&db_path, &form.file_password).unwrap();
            {
                let mut conn = pool.get().unwrap();
                run_migrations(&mut conn).unwrap();
            }
            let auth = AuthService::new(pool.clone());
            auth.create_user("admin", "operator-pass", Role::Operator)
                .unwrap()
        };
        let store = DbPassStore::new(dir.join(".dbpass"));
        let original_config = DbPassConfig {
            db_name: form.db_name.clone(),
            db_user: "old-sa".to_owned(),
            db_password: "old-db-pass".to_owned(),
            file_password: form.file_password.clone(),
            first_install_date: Some("2026-01-01T00:00".to_owned()),
            last_boot_time: Some("2026-01-01T00:00".to_owned()),
        };
        store.write(&original_config).unwrap();

        let mut repair_form = sample_form();
        repair_form.db_user = "new-sa".to_owned();
        repair_form.db_password = "new-db-pass".to_owned();
        repair_form.confirm_db_password = "new-db-pass".to_owned();
        repair_form.admin_password = "new-admin-pass".to_owned();
        repair_form.confirm_admin_password = "new-admin-pass".to_owned();
        let error = initialize_database(&dir, &repair_form).unwrap_err();
        assert_eq!(
            error,
            AppError::business(
                BusinessCode::BusinessError,
                "用户名已被操作员账户占用，请更换管理员用户名"
            )
        );

        // 既有库与 `.dbpass` 均保留，操作员不得被静默提权或改动密码。
        assert!(db_path.is_file());
        let pool = open_pool(&db_path, &form.file_password).unwrap();
        {
            let conn = pool.get().unwrap();
            let stored = UserRepo(&conn).find_by_id(operator_id).unwrap().unwrap();
            assert_eq!(stored.role, Role::Operator);
            assert!(stored.enabled);
            let enabled_admins: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM users WHERE enabled = 1 AND role = 'ADMIN'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(enabled_admins, 0);
        }
        drop(pool);
        assert_eq!(store.read().unwrap(), original_config);

        remove_temp_dir(&dir);
    }

    #[test]
    fn should_not_reset_enabled_admin_password_when_rewriting_dbpass() {
        let dir = temp_dir();
        let form = sample_form();
        initialize_database(&dir, &form).unwrap();

        // 模拟 `.dbpass` 丢失后用不同管理员密码重新初始化：既有启用管理员不得被重置密码。
        let dbpass_path = dir.join(".dbpass");
        fs::remove_file(&dbpass_path).unwrap();
        let mut rewrite_form = form.clone();
        rewrite_form.admin_password = "changed-admin-pass".to_owned();
        rewrite_form.confirm_admin_password = "changed-admin-pass".to_owned();
        initialize_database(&dir, &rewrite_form).unwrap();

        let config = DbPassStore::new(&dbpass_path).read().unwrap();
        assert_eq!(config.db_name, form.db_name);
        assert_eq!(config.file_password, form.file_password);
        let db_path = DbName::parse(&config.db_name).unwrap().db_path(&dir);
        let pool = open_pool(&db_path, &config.file_password).unwrap();
        let auth = AuthService::new(pool.clone());
        let admin = auth.authenticate("admin", "admin-pass").unwrap();
        assert_eq!(admin.role, Role::Admin);
        assert_eq!(
            auth.authenticate("admin", "changed-admin-pass")
                .unwrap_err(),
            AppError::business(BusinessCode::BusinessError, "用户名或密码错误")
        );
        drop(auth);
        drop(pool);

        remove_temp_dir(&dir);
    }

    #[test]
    fn should_keep_existing_database_when_file_password_is_wrong() {
        let dir = temp_dir();
        let mut form = sample_form();
        initialize_database(&dir, &form).unwrap();
        fs::remove_file(dir.join(".dbpass")).unwrap();

        // 文件密码错误：打开失败，但既有数据库必须保留，不得按半成品回滚。
        form.file_password = "wrong-file-pass".to_owned();
        form.confirm_file_password = "wrong-file-pass".to_owned();
        initialize_database(&dir, &form).unwrap_err();

        assert!(dir.join("optilabel.db").is_file());
        assert!(!dir.join(".dbpass").exists());

        remove_temp_dir(&dir);
    }

    #[test]
    fn should_rewrite_first_install_time_when_reinitializing() {
        let dir = temp_dir();
        let form = sample_form();
        initialize_database(&dir, &form).unwrap();

        // 模拟旧配置中的历史首装时间。
        let store = DbPassStore::new(dir.join(".dbpass"));
        let mut config = store.read().unwrap();
        config.first_install_date = Some("2000-01-01T00:00".to_owned());
        store.write(&config).unwrap();

        // 二次初始化复用已有启用管理员，无需更换用户名。
        initialize_database(&dir, &form).unwrap();

        let config = store.read().unwrap();
        let first_install = config.first_install_date.unwrap();
        assert_ne!(first_install, "2000-01-01T00:00");
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        assert!(
            first_install.starts_with(&today),
            "首装时间应重写为当前时间：{first_install}"
        );

        remove_temp_dir(&dir);
    }

    #[test]
    fn should_prefill_repair_form_from_dbpass_target_and_credentials() {
        let config = DbPassConfig {
            db_name: "custom-db".to_owned(),
            db_user: "custom-sa".to_owned(),
            db_password: "custom-db-pass".to_owned(),
            file_password: "custom-file-pass".to_owned(),
            first_install_date: None,
            last_boot_time: None,
        };

        // 修复页必须沿用 `.dbpass` 的目标库与文件密码，否则打不开既有库。
        let prefill = repair_prefill("optilabel", Some(&config));
        assert_eq!(
            prefill,
            super::RepairPrefill {
                db_name: "custom-db".to_owned(),
                db_user: "custom-sa".to_owned(),
                db_password: "custom-db-pass".to_owned(),
                file_password: "custom-file-pass".to_owned(),
            }
        );

        // 配置不可用时只保留启动状态给出的目标库名，其余字段交给用户填写。
        let fallback = repair_prefill("optilabel", None);
        assert_eq!(fallback.db_name, "optilabel");
        assert!(fallback.db_user.is_empty());
        assert!(fallback.db_password.is_empty());
        assert!(fallback.file_password.is_empty());
    }

    #[test]
    fn should_render_repair_mode_with_distinct_title_and_notice() {
        let source = include_str!("../../ui/pages/db_setup.slint");
        assert!(
            source.contains("root.repair-mode ? \"数据库修复\" : \"数据库初始化配置\""),
            "修复页必须显示独立标题"
        );
        assert!(
            source.contains("root.repair-notice"),
            "修复页必须显示原因说明"
        );
        assert!(
            source.contains("root.repair-mode ? \"修复数据库\" : \"初始化数据库\""),
            "修复页提交按钮文案应区分修复与初始化"
        );
    }
}
