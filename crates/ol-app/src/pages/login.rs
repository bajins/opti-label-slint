//! 登录页的纯逻辑：表单校验与开发者入口的鼠标按键手势识别。

use std::fmt;
use std::rc::Rc;
use std::time::{Duration, Instant};

use ol_core::javacompat::str::java_trim;
use ol_core::perf;

use super::{PAGE_LOGIN, StartupController, developer, license, refresh_startup_countdown};
use crate::native_window;
use crate::tasks::is_current_login_request;

/// 开发者入口手势允许的最大时间跨度。
const GESTURE_WINDOW: Duration = Duration::from_secs(3);

/// 登录表单输入。
#[derive(Clone, Default, PartialEq, Eq)]
pub struct LoginForm {
    /// 用户名。
    pub username: String,
    /// 明文密码。
    pub password: String,
}

impl fmt::Debug for LoginForm {
    /// 输出调试表示，密码脱敏为 `<redacted>`，用户名保持原值。
    ///
    /// 形参 `f`：目标格式化器；
    /// 返回值：写入格式化输出失败时返回格式化错误。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginForm")
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .finish()
    }
}

/// 参与开发者入口手势的鼠标按键。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    /// 左键。
    Left,
    /// 右键。
    Right,
}

/// 按 Java `String.trim` 语义归一化登录用户名：去除首尾码点不大于 U+0020 的字符。
///
/// NBSP 等非 ASCII 空白保留原样；密码不参与归一化。
///
/// 形参 `raw`：界面输入的用户名原文。
pub(crate) fn normalize_username(raw: &str) -> String {
    java_trim(raw).to_owned()
}

/// 校验登录表单：用户名与密码都不能为空。
///
/// 形参 `form`：登录表单输入。
pub fn validate_login_form(form: &LoginForm) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    if form.username.trim().is_empty() {
        errors.push("请输入用户名".to_owned());
    }
    if form.password.is_empty() {
        errors.push("请输入密码".to_owned());
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// 判断鼠标按键序列是否匹配开发者入口手势「右右左右」。
///
/// 只检查最后四个按键事件，且首个与末个事件的时间跨度不超过 3 秒。
///
/// 形参 `events`：按发生顺序记录的鼠标按键与时间。
pub fn is_dev_gesture(events: &[(MouseButton, Instant)]) -> bool {
    let Some(window) = events.get(events.len().saturating_sub(4)..) else {
        return false;
    };
    let [first, second, third, fourth] = window else {
        return false;
    };
    // 源按相邻点击间隔判断：任一次与上一次间隔超过 3 秒即清空序列；四击总跨度可超过 3 秒。
    let adjacent_within_window =
        [second, third, fourth]
            .iter()
            .enumerate()
            .all(|(index, event)| {
                let previous = [first, second, third][index];
                event
                    .1
                    .checked_duration_since(previous.1)
                    .is_some_and(|gap| gap <= GESTURE_WINDOW)
            });
    adjacent_within_window
        && matches!(
            (first.0, second.0, third.0, fourth.0),
            (
                MouseButton::Right,
                MouseButton::Right,
                MouseButton::Left,
                MouseButton::Right
            )
        )
}

/// 绑定登录页的提交、返回、开发者入口与鼠标手势回调。
///
/// 形参 `controller`：启动流控制器。
pub fn bind(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };

    {
        let controller = Rc::clone(controller);
        window.on_submit_login(move || submit(&controller));
    }

    {
        let controller = Rc::clone(controller);
        window.on_back_to_license(move || license::show(&controller));
    }

    {
        let controller = Rc::clone(controller);
        window.on_open_developer(move || developer::show(&controller));
    }
}

/// 进入登录页：递增请求令牌、复位忙碌标记，清空错误、用户名与密码，并按试用模式显示返回箭头。
///
/// 形参 `controller`：启动流控制器。
pub fn show(controller: &Rc<StartupController>) {
    show_inner(controller, false);
}

/// 从开发者验证页返回登录页：保留已填用户名与密码（源复用同一 LoginView 实例）。
///
/// 形参 `controller`：启动流控制器。
pub fn show_preserving_inputs(controller: &Rc<StartupController>) {
    show_inner(controller, true);
}

/// 进入登录页的内部实现。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `preserve_inputs`：是否保留当前用户名/密码（仅开发者页返回时为 true）。
fn show_inner(controller: &Rc<StartupController>, preserve_inputs: bool) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    // 每次进入登录页都递增令牌：此前发出的认证结果即使晚到也因令牌不匹配被丢弃。
    controller
        .login_request
        .set(controller.login_request.get().wrapping_add(1));
    controller.login_busy.set(false);
    // 每次进入登录页都从空手势序列开始（源在 Scene 层重新挂载过滤器时重置）。
    controller.mouse_events.borrow_mut().clear();
    window.set_login_error_text("".into());
    if !preserve_inputs {
        window.set_login_username("".into());
        window.set_login_password("".into());
    }
    window.set_trial_mode(controller.trial_mode.get());
    window.set_page(PAGE_LOGIN);
    // 每次进入登录页立即刷新倒计时，覆盖首次进入以及从开发者验证页返回的场景。
    refresh_startup_countdown(controller);
}

/// 校验表单并在后台线程执行认证；成功后写入会话并进入主界面。
///
/// 形参 `controller`：启动流控制器。
fn submit(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let form = LoginForm {
        username: normalize_username(&window.get_login_username()),
        password: window.get_login_password().to_string(),
    };
    if let Err(errors) = validate_login_form(&form) {
        window.set_login_error_text(errors.join("\n").into());
        return;
    }
    // 认证进行中忽略重复提交，避免并发认证与结果互相覆盖。
    if controller.login_busy.get() {
        return;
    }

    let Some(auth) = controller.context.auth.get().cloned() else {
        window.set_login_error_text("系统尚未就绪，请重新启动应用".into());
        return;
    };
    controller.login_busy.set(true);
    perf::mark("login_submitted");
    let request_token = controller.login_request.get();
    let LoginForm { username, password } = form;
    controller.spawn_task(
        move || {
            let _perf = perf::scope("login.authenticate");
            auth.authenticate(&username, &password)
        },
        move |controller, result| {
            let _perf = perf::scope("login.result_ui");
            let Some(window) = controller.window.upgrade() else {
                return;
            };
            // 旧令牌、已离开登录页或重新进入登录页：结果作废，不触碰当前忙碌状态与文案。
            if !is_current_login_request(
                window.get_page(),
                request_token,
                controller.login_request.get(),
            ) {
                return;
            }
            controller.login_busy.set(false);
            match result {
                Ok(user) => {
                    window.set_login_error_text("".into());
                    controller.login_succeeded(user);
                }
                Err(_) => {
                    window.set_login_error_text("用户名或密码错误".into());
                    window.set_login_password("".into());
                }
            }
        },
    );
}

/// 消费原生窗口捕获的鼠标释放事件，仅在登录页参与隐藏手势判定。
///
/// 形参 `controller`：启动流控制器。
pub fn drain_native_mouse_clicks(controller: &Rc<StartupController>) {
    let clicks = native_window::take_mouse_clicks();
    if clicks.is_empty() {
        return;
    }
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    if window.get_page() != PAGE_LOGIN {
        // 源在离开登录页时移除 Scene 过滤器并清空序列；这里丢弃登录页外的事件。
        controller.mouse_events.borrow_mut().clear();
        return;
    }
    for click in clicks {
        let button = match click.button {
            native_window::NativeMouseButton::Left => MouseButton::Left,
            native_window::NativeMouseButton::Right => MouseButton::Right,
        };
        record_mouse_button(controller, button, click.at);
        // 手势命中会立即切到开发者页；同批剩余点击不再计入。
        if window.get_page() != PAGE_LOGIN {
            controller.mouse_events.borrow_mut().clear();
            break;
        }
    }
}

/// 记录一次鼠标按键并检测「右右左右」手势；命中后打开开发者验证页。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `button`：释放的按键；
/// 形参 `at`：释放发生的时刻。
fn record_mouse_button(controller: &Rc<StartupController>, button: MouseButton, at: Instant) {
    let matched = {
        let mut events = controller.mouse_events.borrow_mut();
        events.push((button, at));
        // 只保留最近 8 次，避免长期运行时无界增长。
        if events.len() > 8 {
            let excess = events.len() - 8;
            events.drain(..excess);
        }
        is_dev_gesture(&events)
    };
    if matched {
        controller.mouse_events.borrow_mut().clear();
        developer::show(controller);
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{LoginForm, MouseButton, is_dev_gesture, normalize_username, validate_login_form};

    #[test]
    fn should_expose_back_to_license_as_focusable_icon_button() {
        let source = include_str!("../../ui/pages/login.slint");
        // F3：试用模式返回许可证入口必须是可聚焦图标按钮并进入 Tab 焦点环。
        assert!(source.contains("back-button := IconButton"));
        assert!(source.contains("label: \"返回许可证激活\""));
        assert!(source.contains("back-button.take-focus()"));
        assert!(source.contains("if root.trial-mode && back-button.has-focus"));
        assert!(
            !source.contains("back-touch"),
            "返回入口不得再使用不可聚焦的 TouchArea"
        );
    }

    /// 构造右右左右手势，各事件间隔由 `step` 决定。
    fn gesture(step: Duration) -> Vec<(MouseButton, Instant)> {
        let start = Instant::now();
        vec![
            (MouseButton::Right, start),
            (MouseButton::Right, start + step),
            (MouseButton::Left, start + step * 2),
            (MouseButton::Right, start + step * 3),
        ]
    }

    #[test]
    fn should_detect_dev_gesture_within_three_seconds() {
        assert!(is_dev_gesture(&gesture(Duration::from_secs(1))));
        // 首末事件恰好相隔 3 秒仍视为有效。
        assert!(is_dev_gesture(&gesture(Duration::from_millis(1000))));
    }

    #[test]
    fn should_reject_dev_gesture_with_adjacent_gap_over_three_seconds() {
        let start = Instant::now();
        let events = vec![
            (MouseButton::Right, start),
            (MouseButton::Right, start + Duration::from_millis(1000)),
            (MouseButton::Left, start + Duration::from_millis(2000)),
            (MouseButton::Right, start + Duration::from_millis(5001)),
        ];
        assert!(!is_dev_gesture(&events));
    }

    #[test]
    fn should_accept_dev_gesture_spread_over_three_seconds_when_adjacent_gaps_short() {
        let start = Instant::now();
        let events = vec![
            (MouseButton::Right, start),
            (MouseButton::Right, start + Duration::from_millis(2000)),
            (MouseButton::Left, start + Duration::from_millis(4000)),
            (MouseButton::Right, start + Duration::from_millis(6000)),
        ];
        assert!(is_dev_gesture(&events));
    }

    #[test]
    fn should_reject_incomplete_dev_gesture() {
        let start = Instant::now();
        let events = vec![
            (MouseButton::Right, start),
            (MouseButton::Right, start + Duration::from_millis(100)),
            (MouseButton::Left, start + Duration::from_millis(200)),
        ];
        assert!(!is_dev_gesture(&events));
        assert!(!is_dev_gesture(&[]));
    }

    #[test]
    fn should_reject_dev_gesture_with_extra_left_click() {
        let start = Instant::now();
        let events = vec![
            (MouseButton::Right, start),
            (MouseButton::Right, start + Duration::from_millis(100)),
            (MouseButton::Left, start + Duration::from_millis(200)),
            (MouseButton::Left, start + Duration::from_millis(300)),
            (MouseButton::Right, start + Duration::from_millis(400)),
        ];
        assert!(!is_dev_gesture(&events));
    }

    #[test]
    fn should_redact_password_in_debug_output() {
        let form = LoginForm {
            username: "admin".to_owned(),
            password: "secret".to_owned(),
        };
        let output = format!("{form:?}");

        assert!(output.contains("admin"), "用户名应正常输出：{output}");
        assert!(
            output.contains("<redacted>"),
            "调试输出应包含脱敏标记：{output}"
        );
        assert!(!output.contains("secret"), "调试输出不得包含密码：{output}");
    }

    #[test]
    fn should_trim_username_with_java_trim() {
        assert_eq!(normalize_username(" alice \t"), "alice");
        // Java trim 只去 <= U+0020，NBSP 保留。
        assert_eq!(normalize_username("\u{00A0}alice"), "\u{00A0}alice");
        // U+0020 以内的控制字符同样裁掉，全角空格等非 ASCII 空白保留。
        assert_eq!(normalize_username("\u{001F}admin\u{0020}"), "admin");
        assert_eq!(
            normalize_username("\u{3000}admin\u{3000}"),
            "\u{3000}admin\u{3000}"
        );
    }

    #[test]
    fn should_validate_login_form() {
        let valid = LoginForm {
            username: "admin".to_owned(),
            password: "secret".to_owned(),
        };
        assert!(validate_login_form(&valid).is_ok());

        let empty = LoginForm::default();
        let errors = validate_login_form(&empty).unwrap_err();
        assert!(errors.contains(&"请输入用户名".to_owned()));
        assert!(errors.contains(&"请输入密码".to_owned()));
    }
}
