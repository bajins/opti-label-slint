//! 启动流页面模块：许可证激活、数据库初始化、登录与开发者信息页。
//!
//! [`StartupController`] 持有应用上下文与窗口弱引用，负责启动判定、页面路由以及
//! 登录会话写入。页面回调只通过控制器访问共享状态，避免各页重复持有上下文副本。

pub mod db_setup;
pub mod developer;
pub mod license;
pub mod login;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use ol_core::error::AppError;
use ol_core::model::{Role, User};
use slint::{ComponentHandle, Weak};

use crate::app::{AppState, AppWindow, AppWindowUi, PAGE_STARTUP_ERROR};
use crate::context::{self, AppContext};
use crate::session::Session;
use crate::shell::{self, ShellState};
use crate::startup::{StartupDestination, admin_repair_required, resolve_startup_destination};
use crate::theme::ThemePreferences;

/// 许可证激活页编号。
pub const PAGE_LICENSE: i32 = 1;
/// 数据库初始化页编号。
pub const PAGE_DB_SETUP: i32 = 2;
/// 登录页编号。
pub const PAGE_LOGIN: i32 = 3;
/// 开发者验证页编号。
pub const PAGE_DEVELOPER: i32 = 4;

/// 数据库缺少启用管理员时数据库修复页的提示文本。
pub const ADMIN_REPAIR_MESSAGE: &str =
    "当前数据库没有启用状态的管理员账户，请配置管理员账户以完成恢复";

/// 启动流控制器：封装上下文、窗口弱引用与页面间共享的临时状态。
pub struct StartupController {
    /// 应用运行期上下文。
    pub context: Arc<AppContext>,
    /// 主窗口弱引用。
    pub window: Weak<AppWindow>,
    /// 主窗口运行期状态，用于服务就绪后刷新关闭行为。
    pub app_state: Rc<AppState>,
    /// 主界面会话状态（当前角色、当前页面与页面缓存）。
    pub shell: RefCell<ShellState>,
    /// 导航分组展开状态，与当前角色的导航分组一一对应。
    pub nav_expanded: RefCell<Vec<bool>>,
    /// 当前主题偏好；主题弹窗修改后持久化并立即应用。
    pub preferences: RefCell<ThemePreferences>,
    /// 是否处于试用模式（登录页显示返回许可证页的箭头）。
    pub trial_mode: Cell<bool>,
    /// 登录页最近记录的鼠标按键，用于识别「右右左右」开发者入口手势。
    pub mouse_events: RefCell<Vec<(login::MouseButton, Instant)>>,
}

impl StartupController {
    /// 创建启动流控制器。
    ///
    /// 形参 `ui`：主窗口封装，用于取得窗口弱引用与运行期状态；
    /// 形参 `context`：应用运行期上下文；
    /// 形参 `preferences`：启动时读取的主题偏好。
    pub fn new(
        ui: &AppWindowUi,
        context: Arc<AppContext>,
        preferences: ThemePreferences,
    ) -> Rc<Self> {
        Rc::new(Self {
            context,
            window: ui.window().as_weak(),
            app_state: ui.shared_state(),
            // 登录前没有会话，先以权限最低的角色占位。
            shell: RefCell::new(ShellState::for_role(Role::Operator)),
            nav_expanded: RefCell::new(Vec::new()),
            preferences: RefCell::new(preferences),
            trial_mode: Cell::new(false),
            mouse_events: RefCell::new(Vec::new()),
        })
    }

    /// 绑定全部启动页面与主界面壳的界面回调。
    pub fn wire(self: &Rc<Self>) {
        license::bind(self);
        db_setup::bind(self);
        login::bind(self);
        developer::bind(self);
        shell::bind(self);
    }

    /// 执行启动判定并切换到目标页面。
    ///
    /// 授权无效时进入许可证激活页；授权有效但数据库不可用时进入数据库配置页；
    /// 两者都就绪时准备服务，存在启用管理员则进入登录页，否则进入数据库修复页。
    pub fn start(self: &Rc<Self>) {
        let license_valid = self.context.license.is_valid();
        let db_ready = context::database_ready(&self.context);
        match resolve_startup_destination(license_valid, db_ready) {
            StartupDestination::LicenseActivation => license::show(self),
            StartupDestination::DatabaseSetup => {
                // 启动判定仅在授权有效时进入数据库配置页，因此这里不属于试用模式。
                db_setup::show(self);
            }
            StartupDestination::Login => {
                self.trial_mode.set(false);
                self.enter_authenticated_startup();
            }
        }
    }

    /// 授权激活成功或进入试用后继续启动：数据库就绪准备服务并选择落点，否则进入数据库配置页。
    ///
    /// 形参 `trial`：本次是否通过试用进入（决定登录页是否显示返回箭头）。
    pub fn continue_after_license(self: &Rc<Self>, trial: bool) {
        self.trial_mode.set(trial);
        if context::database_ready(&self.context) {
            self.enter_authenticated_startup();
        } else {
            db_setup::show(self);
        }
    }

    /// 数据库初始化完成后准备连接池与服务，并补写首装时间与启动时间。
    ///
    /// 返回错误表示数据库可打开但服务初始化失败，由调用方决定提示方式。
    pub fn activate_services_after_database(&self) -> Result<(), AppError> {
        context::ensure_services(&self.context)?;
        self.context.license.sync_first_install_to_db();
        self.context.license.record_boot_time();
        // 服务就绪后把持久化的关闭行为读入内存。
        self.app_state.refresh_close_action();
        Ok(())
    }

    /// 登录成功后写入会话、构建主界面会话状态并进入主界面壳。
    ///
    /// 形参 `user`：已通过认证的用户。
    pub fn login_succeeded(self: &Rc<Self>, user: User) {
        if let Ok(mut session) = self.context.session.write() {
            *session = Some(Session { user: user.clone() });
        }
        shell::enter(self, &user);
    }

    /// 显示启动错误页；该页属于启动期页面，关闭窗口直接退出。
    ///
    /// 形参 `title`：错误标题；
    /// 形参 `message`：错误内容。
    pub fn show_startup_error(&self, title: &str, message: &str) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        window.set_startup_error_title(title.into());
        window.set_startup_error_text(message.into());
        window.set_page(PAGE_STARTUP_ERROR);
    }

    /// 数据库就绪后的落点：先检查启用管理员，再决定是否初始化服务。
    ///
    /// 检查必须先于 `ensure_services`：缺少启用管理员时进入修复页，修复页提交后会
    /// 重写 `.dbpass`；若提前绑定服务，登录仍会使用旧库并导致认证失败。存在启用
    /// 管理员时才准备服务并进入登录页。
    fn enter_authenticated_startup(self: &Rc<Self>) {
        let Some(config) = context::db_pass_config(&self.context) else {
            self.show_startup_error(
                "启动失败",
                "数据库配置缺失或无法解密，请重新初始化数据库或联系技术支持。",
            );
            return;
        };
        match context::has_enabled_admin_in_configured_db(&self.context.data_dir, &config) {
            Ok(has_admin) if !admin_repair_required(has_admin) => {
                if self.prepare_services() {
                    login::show(self);
                }
            }
            Ok(_) => db_setup::show_repair(self, ADMIN_REPAIR_MESSAGE, &config.db_name),
            Err(error) => self.show_startup_error(
                "启动失败",
                &format!("检查管理员账户失败，请重试或联系技术支持。\n{error}"),
            ),
        }
    }

    /// 准备数据库服务；失败时切换到启动错误页并返回 `false`。
    fn prepare_services(self: &Rc<Self>) -> bool {
        match self.activate_services_after_database() {
            Ok(()) => true,
            Err(error) => {
                self.show_startup_error(
                    "启动失败",
                    &format!("启动过程中发生异常，请重试或联系技术支持。\n{error}"),
                );
                false
            }
        }
    }
}
