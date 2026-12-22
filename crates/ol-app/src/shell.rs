//! 主界面会话状态：当前角色、当前页面与页面缓存，以及登出时的统一清理。
//!
//! 会话域在每次登录成功后重建；登出或授权到期时清空当前会话、页面缓存与编辑态，
//! 下一次登录按新角色重新构建导航树。

use std::collections::HashMap;
use std::env::{current_dir, var_os};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::RwLock;

use image::{ImageFormat, RgbaImage};
use ol_core::license_service::{Clock, SystemClock};
use ol_core::model::{Role, User};
use open::that as open_url;
use slint::{ComponentHandle, ModelRc, VecModel};
use tracing::{error, warn};

use crate::app::{AppWindow, NavRow, PAGE_PLACEHOLDER, SearchResult, show_main_window};
use crate::context::AppContext;
use crate::countdown::{self, CountdownLevel, header_countdown};
use crate::nav::{self, PageId};
use crate::pages::{StartupController, license, login};
use crate::session::Session;
use crate::theme::{self, AccentColor};

/// 主界面会话内的界面状态。
#[derive(Debug, Clone)]
pub struct ShellState {
    /// 当前登录角色。
    pub role: Role,
    /// 当前页面；未选择页面时为 `None`。
    pub current_page: Option<PageId>,
    /// 页面缓存占位；P0 阶段仅记录已访问页面，后续由各业务页填充实例。
    pub cache: HashMap<PageId, ()>,
}

impl ShellState {
    /// 按角色创建空白会话状态。
    ///
    /// 形参 `role`：当前登录角色。
    pub fn for_role(role: Role) -> Self {
        Self {
            role,
            current_page: None,
            cache: HashMap::new(),
        }
    }

    /// 校验权限后设置当前页面；越权页面不会写入状态。
    ///
    /// 形参 `page`：待设置的页面。
    ///
    /// 返回 `true` 表示页面已生效；`false` 表示角色无权访问且当前页面保持不变。
    pub fn set_current_page(&mut self, page: PageId) -> bool {
        if !nav::can_access(self.role, page) {
            return false;
        }
        self.current_page = Some(page);
        true
    }

    /// 记录一次页面切换：权限校验通过后更新当前页并写入页面缓存。
    ///
    /// 形参 `page`：待切换的页面。
    ///
    /// 返回 `true` 表示切换成功；`false` 表示越权被拒绝，状态保持不变。
    pub fn select_page(&mut self, page: PageId) -> bool {
        if !self.set_current_page(page) {
            return false;
        }
        // P0 只记录访问过的页面；后续由各业务页把实例放入缓存。
        self.cache.insert(page, ());
        true
    }

    /// 清空当前页面与页面缓存；角色保留到下次登录重建。
    pub fn reset(&mut self) {
        self.current_page = None;
        self.cache.clear();
    }
}

/// 清空会话并重置界面状态，供登出与授权到期共用。
///
/// 形参 `session`：应用上下文中的当前会话单元格；
/// 形参 `state`：主界面会话状态。
///
/// 角色统一重置为操作员，避免登出后残留管理员权限。
pub fn reset_session(session: &RwLock<Option<Session>>, state: &mut ShellState) {
    if let Ok(mut current) = session.write() {
        *current = None;
    }
    // 登出后不保留管理员身份：防止快速切换账号时短暂的越权导航。
    state.role = Role::Operator;
    state.reset();
}

/// 登出：清空应用上下文中的会话并返回全新的空白界面状态。
///
/// 形参 `ctx`：应用运行期上下文。
pub fn logout(ctx: &AppContext) -> ShellState {
    let mut state = ShellState::for_role(Role::Operator);
    reset_session(&ctx.session, &mut state);
    state
}

/// 绑定主界面壳的全部界面回调。
///
/// 形参 `controller`：启动流控制器，提供上下文与窗口弱引用。
pub fn bind(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };

    {
        let controller = Rc::clone(controller);
        window.on_shell_nav_select(move |page| select_page(&controller, page));
    }

    {
        let controller = Rc::clone(controller);
        window.on_shell_toggle_group(move |index| toggle_group(&controller, index));
    }

    {
        let controller = Rc::clone(controller);
        window.on_shell_logout(move || logout_to_login(&controller));
    }

    {
        let controller = Rc::clone(controller);
        window.on_shell_search_query_changed(move |query| refresh_search(&controller, &query));
    }

    {
        let controller = Rc::clone(controller);
        window.on_shell_theme_apply(move |dark, accent| apply_theme(&controller, dark, accent));
    }

    {
        let controller = Rc::clone(controller);
        window.on_shell_homepage_open(move || open_homepage(&controller));
    }

    {
        let controller = Rc::clone(controller);
        window.on_shell_countdown_tick(move || tick_countdown(&controller));
    }

    {
        let controller = Rc::clone(controller);
        window.on_shell_expiry_check(move || enforce_expiry(&controller));
    }

    {
        let controller = Rc::clone(controller);
        window.on_shell_screenshot(move || take_screenshot(&controller));
    }

    {
        let controller = Rc::clone(controller);
        window.on_shell_fullscreen(move |fullscreen| set_fullscreen(&controller, fullscreen));
    }
}

/// 登录成功后初始化主界面壳：重建会话状态、导航树、用户信息、主题与倒计时。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `user`：已认证用户。
pub fn enter(controller: &Rc<StartupController>, user: &User) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };

    // 默认页为识别中心；每次登录重建会话状态与页面缓存。
    {
        let mut state = controller.shell.borrow_mut();
        *state = ShellState::for_role(user.role);
        // 默认页经同一权限入口设置，避免恢复路径留下越权页。
        state.set_current_page(PageId::OcrMatch);
    }
    *controller.nav_expanded.borrow_mut() = vec![true; nav::nav_tree(user.role).len()];

    let config = &controller.context.config;
    window.set_shell_app_name(config.app.name.clone().into());
    window.set_shell_version(config.app.version.clone().into());
    window.set_shell_homepage(config.app.homepage.clone().into());
    window.set_shell_admin(user.role == Role::Admin);
    window.set_shell_username(user.username.clone().into());
    window.set_shell_role(user.role.as_str().into());
    window.set_shell_created_at(user.created_at.clone().into());
    window.set_shell_updated_at(user.updated_at.clone().into());
    window.set_shell_login_time(
        user.login_time
            .clone()
            .unwrap_or_else(|| "--".to_owned())
            .into(),
    );
    window.set_shell_current_page(PageId::OcrMatch.index());
    window.set_shell_page_title(PageId::OcrMatch.title().into());
    window.set_shell_search_results(ModelRc::new(VecModel::from(Vec::new())));
    window.set_shell_log_path(log_path().into());
    window.set_shell_api_status("未启动".into());

    let preferences = *controller.preferences.borrow();
    window.set_shell_theme_dark(preferences.dark);
    window.set_shell_theme_accent(preferences.accent.index());

    // 新会话从非全屏开始，避免上一次会话退出后残留原生全屏。
    window.set_shell_fullscreen_active(false);
    window.window().set_fullscreen(false);
    refresh_nav(controller, user.role);
    refresh_countdown(controller);
    window.set_page(PAGE_PLACEHOLDER);
}

/// 重建扁平导航行模型（分组行 + 展开分组内的页面行）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `role`：当前登录角色。
fn refresh_nav(controller: &StartupController, role: Role) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let expanded = controller.nav_expanded.borrow();
    let mut rows = Vec::new();
    for (group_index, (title, items)) in nav::nav_tree(role).into_iter().enumerate() {
        let group_expanded = expanded.get(group_index).copied().unwrap_or(true);
        rows.push(NavRow {
            group: true,
            title: title.into(),
            page: -1,
            group_index: i32::try_from(group_index).unwrap_or(0),
            expanded: group_expanded,
        });
        if group_expanded {
            rows.extend(items.into_iter().map(|item| NavRow {
                group: false,
                title: item.title.into(),
                page: item.page.index(),
                group_index: i32::try_from(group_index).unwrap_or(0),
                expanded: false,
            }));
        }
    }
    window.set_shell_nav_rows(ModelRc::new(VecModel::from(rows)));
}

/// 选择页面：更新当前页、写入页面缓存并刷新内容区标题。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：界面传入的页面编号。
fn select_page(controller: &Rc<StartupController>, page: i32) {
    let Some(page) = PageId::from_index(page) else {
        return;
    };
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    {
        let mut state = controller.shell.borrow_mut();
        // 界面回调不可信：越权页面保持当前页与缓存不变，仅记录告警。
        if !state.select_page(page) {
            warn!(
                "拒绝越权页面切换：角色 {} 无权访问「{}」",
                state.role.as_str(),
                page.title()
            );
            return;
        }
    }
    window.set_shell_current_page(page.index());
    window.set_shell_page_title(page.title().into());
}

/// 切换导航分组展开状态并重建导航行模型。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `index`：分组序号。
fn toggle_group(controller: &Rc<StartupController>, index: i32) {
    let role = controller.shell.borrow().role;
    let Ok(index) = usize::try_from(index) else {
        return;
    };
    let mut expanded = controller.nav_expanded.borrow_mut();
    let Some(slot) = expanded.get_mut(index) else {
        return;
    };
    *slot = !*slot;
    drop(expanded);
    refresh_nav(controller, role);
}

/// 按关键字刷新搜索结果（P0 为标题包含匹配，忽略大小写）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `query`：搜索关键字。
fn refresh_search(controller: &Rc<StartupController>, query: &str) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let role = controller.shell.borrow().role;
    let rows: Vec<SearchResult> = nav::search_items(role, query)
        .into_iter()
        .map(|(group, page, title)| SearchResult {
            group: group.into(),
            title: title.into(),
            page: page.index(),
        })
        .collect();
    window.set_shell_search_results(ModelRc::new(VecModel::from(rows)));
}

/// 应用主题弹窗选择：更新偏好、注入令牌并持久化。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `dark`：是否深色；
/// 形参 `accent_index`：强调色色块下标。
fn apply_theme(controller: &Rc<StartupController>, dark: bool, accent_index: i32) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let accent = AccentColor::from_index(accent_index).unwrap_or(AccentColor::Blue);
    let preferences = {
        let mut current = controller.preferences.borrow_mut();
        current.dark = dark;
        current.accent = accent;
        *current
    };
    theme::apply_preferences(&window, &preferences);
    window.set_shell_theme_dark(preferences.dark);
    window.set_shell_theme_accent(preferences.accent.index());
    if let Err(error) = theme::save_preferences(&controller.context.data_dir, &preferences) {
        warn!("保存主题偏好失败：{error}");
    }
}

/// 打开应用主页（系统默认浏览器）；主页为空时无动作。
///
/// 形参 `controller`：启动流控制器。
fn open_homepage(controller: &Rc<StartupController>) {
    let homepage = controller.context.config.app.homepage.trim();
    if homepage.is_empty() {
        return;
    }
    if let Err(error) = open_url(homepage) {
        warn!("打开应用主页失败：{error}");
    }
}

/// 刷新标题栏倒计时文案与颜色级别。
///
/// 形参 `controller`：启动流控制器。
fn refresh_countdown(controller: &StartupController) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    match header_countdown(
        SystemClock.now_local(),
        SystemClock.now_utc(),
        &controller.context.license,
    ) {
        Some(countdown) => {
            window.set_shell_countdown_text(countdown.text.into());
            window.set_shell_countdown_level(countdown.level.index());
            window.set_shell_countdown_visible(true);
        }
        None => {
            window.set_shell_countdown_level(CountdownLevel::None.index());
            window.set_shell_countdown_visible(false);
        }
    }
}

/// 切换原生窗口全屏；HeaderBar 的显示/隐藏由界面侧按同一状态协调。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `fullscreen`：`true` 进入全屏，`false` 退出全屏。
fn set_fullscreen(controller: &StartupController, fullscreen: bool) {
    if let Some(window) = controller.window.upgrade() {
        window.set_shell_fullscreen_active(fullscreen);
        window.window().set_fullscreen(fullscreen);
    }
}

/// 倒计时每秒回调：刷新文案，并在到期瞬间触发一次运行期守卫。
///
/// 形参 `controller`：启动流控制器。
fn tick_countdown(controller: &Rc<StartupController>) {
    refresh_countdown(controller);
    if countdown::is_expired(
        SystemClock.now_local(),
        SystemClock.now_utc(),
        &controller.context.license,
    ) {
        enforce_expiry(controller);
    }
}

/// 运行期到期守卫：失效授权缓存、清会话与页面缓存、恢复窗口并跳转许可证激活页。
///
/// 形参 `controller`：启动流控制器。
fn enforce_expiry(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    // 只在主界面生效，避免登出后残留的定时回调重复触发。
    if window.get_page() != PAGE_PLACEHOLDER {
        return;
    }
    if !countdown::is_expired(
        SystemClock.now_local(),
        SystemClock.now_utc(),
        &controller.context.license,
    ) {
        return;
    }

    controller.context.license.invalidate_cache();
    // 推进会话代际并清理待处理任务：旧会话在途结果不再进入许可证激活页。
    controller.reset_session_epoch();
    *controller.shell.borrow_mut() = logout(&controller.context);
    controller.nav_expanded.borrow_mut().clear();
    reset_shell_properties(&window);
    // 授权到期时恢复可能隐藏在托盘中的主窗口。
    show_main_window(&window);
    license::show(controller);
}

/// 退出登录：清会话、丢弃主界面状态与缓存，回到登录页（保留试用模式返回箭头）。
///
/// 形参 `controller`：启动流控制器。
fn logout_to_login(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    // 推进会话代际并清理待处理任务：登出后旧会话在途结果全部作废。
    controller.reset_session_epoch();
    *controller.shell.borrow_mut() = logout(&controller.context);
    controller.nav_expanded.borrow_mut().clear();
    reset_shell_properties(&window);
    // 登录页沿用现有试用模式状态，试用进入时仍显示返回许可证激活页的箭头。
    login::show(controller);
}

/// 清空主界面相关的界面属性，避免下次登录短暂显示上一次会话内容。
///
/// 形参 `window`：主窗口组件实例。
fn reset_shell_properties(window: &AppWindow) {
    // 会话结束时必须退出原生全屏，否则下次进入登录页仍是全屏窗口。
    window.set_shell_fullscreen_active(false);
    window.window().set_fullscreen(false);
    window.set_shell_current_page(-1);
    window.set_shell_page_title("".into());
    window.set_shell_nav_rows(ModelRc::new(VecModel::from(Vec::new())));
    window.set_shell_search_results(ModelRc::new(VecModel::from(Vec::new())));
    window.set_shell_countdown_visible(false);
}

/// 当前页面截图：抓取窗口像素、编码 PNG 并弹出另存对话框。
///
/// 形参 `controller`：启动流控制器。
fn take_screenshot(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let buffer = match window.window().take_snapshot() {
        Ok(buffer) => buffer,
        Err(error) => {
            error!("截图失败：{error}");
            return;
        }
    };
    let (width, height) = (buffer.width(), buffer.height());
    let Some(image) = RgbaImage::from_raw(width, height, buffer.as_bytes().to_vec()) else {
        error!("截图数据格式无效");
        return;
    };

    let mut dialog = rfd::FileDialog::new()
        .set_file_name("snapshot.png")
        .add_filter("PNG 图片", &["png"]);
    if let Some(home) = user_home_dir() {
        dialog = dialog.set_directory(home);
    }
    let Some(path) = dialog.save_file() else {
        return;
    };
    if let Err(error) = image.save_with_format(&path, ImageFormat::Png) {
        error!("保存截图失败：{error}");
    }
}

/// 返回当前用户主目录，供截图对话框作为初始目录。
fn user_home_dir() -> Option<PathBuf> {
    var_os("USERPROFILE")
        .or_else(|| var_os("HOME"))
        .map(PathBuf::from)
}

/// 返回日志目录的绝对路径，供诊断弹窗展示。
fn log_path() -> String {
    current_dir()
        .map(|dir| dir.join("logs").display().to_string())
        .unwrap_or_else(|_| "logs".to_owned())
}

#[cfg(test)]
mod tests {
    use std::sync::RwLock;

    use ol_core::model::{Role, User};

    use super::{ShellState, reset_session};
    use crate::nav::PageId;
    use crate::session::Session;

    /// 构造指定角色的测试用户。
    fn user(role: Role) -> User {
        User {
            id: 1,
            username: "tester".to_owned(),
            password_hash: "hash".to_owned(),
            role,
            enabled: true,
            login_time: Some("2026-12-21 10:00:00".to_owned()),
            created_at: "2026-12-20 10:00:00".to_owned(),
            updated_at: "2026-12-21 10:00:00".to_owned(),
            remark: None,
            created_by: "system".to_owned(),
            updated_by: "system".to_owned(),
        }
    }

    #[test]
    fn should_reset_session_on_logout() {
        let session = RwLock::new(Some(Session {
            user: user(Role::Admin),
        }));
        let mut state = ShellState::for_role(Role::Admin);
        state.current_page = Some(PageId::UserManage);
        state.cache.insert(PageId::OcrMatch, ());

        reset_session(&session, &mut state);

        assert!(session.read().unwrap().is_none());
        assert!(state.current_page.is_none());
        assert!(state.cache.is_empty());
        assert_eq!(state.role, Role::Operator);
    }

    #[test]
    fn should_reject_admin_page_when_operator_selects() {
        let mut state = ShellState::for_role(Role::Operator);
        assert!(state.select_page(PageId::OcrMatch));

        assert!(!state.select_page(PageId::UserManage));

        assert_eq!(state.current_page, Some(PageId::OcrMatch));
        assert!(!state.cache.contains_key(&PageId::UserManage));
    }

    #[test]
    fn should_allow_admin_pages_when_admin_selects() {
        let mut state = ShellState::for_role(Role::Admin);

        assert!(state.select_page(PageId::UserManage));
        assert!(state.select_page(PageId::DatabaseQuery));

        assert_eq!(state.current_page, Some(PageId::DatabaseQuery));
        assert!(state.cache.contains_key(&PageId::UserManage));
        assert!(state.cache.contains_key(&PageId::DatabaseQuery));
    }

    #[test]
    fn should_allow_operator_to_select_system_config() {
        let mut state = ShellState::for_role(Role::Operator);

        assert!(state.select_page(PageId::SystemConfig));

        assert_eq!(state.current_page, Some(PageId::SystemConfig));
    }

    #[test]
    fn should_not_leave_unauthorized_page_on_current_page_set() {
        let mut state = ShellState::for_role(Role::Operator);
        assert!(!state.set_current_page(PageId::DatabaseQuery));
        assert!(state.current_page.is_none());

        assert!(state.set_current_page(PageId::OcrMatch));
        assert!(!state.set_current_page(PageId::UserManage));
        assert_eq!(state.current_page, Some(PageId::OcrMatch));
    }
}
