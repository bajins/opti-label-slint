//! 领域模型：用户角色、窗口关闭行为与用户实体。

use std::fmt;

/// 用户角色，存储值使用枚举名称 `ADMIN`/`OPERATOR`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// 管理员，拥有系统全部权限。
    Admin,
    /// 操作员，仅可使用标签打印与识别功能。
    Operator,
}

impl Role {
    /// 返回存储用的枚举名称。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Admin => "ADMIN",
            Self::Operator => "OPERATOR",
        }
    }

    /// 解析存储的枚举名称；兼容首尾空白与大小写差异。
    ///
    /// 形参 `s`：配置或数据库中的角色文本。
    pub fn parse(s: &str) -> Option<Role> {
        match s.trim().to_ascii_uppercase().as_str() {
            "ADMIN" => Some(Self::Admin),
            "OPERATOR" => Some(Self::Operator),
            _ => None,
        }
    }
}

/// 窗口点击关闭按钮时的行为；三态语义由 [`close_action_from_key`] 承载。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseAction {
    /// 隐藏窗口放入系统托盘，程序驻留后台。
    HideToTray,
    /// 结束并退出程序。
    Exit,
}

impl CloseAction {
    /// 返回存储用的枚举名称。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::HideToTray => "HIDE_TO_TRAY",
            Self::Exit => "EXIT",
        }
    }
}

/// 将配置值容错解析为关闭行为。
///
/// 与二态枚举不同，未配置或非法值返回 `None`，表示「首次需要询问」，
/// 由调用方决定是否弹窗让用户选择。
///
/// 形参 `s`：`window.close.action` 的存储值，可为 `None`。
pub fn close_action_from_key(s: Option<&str>) -> Option<CloseAction> {
    match s?.trim().to_ascii_uppercase().as_str() {
        "HIDE_TO_TRAY" => Some(CloseAction::HideToTray),
        "EXIT" => Some(CloseAction::Exit),
        _ => None,
    }
}

/// 用户实体，字段取自 `users` 表（审计时间列用于界面展示）。
#[derive(Clone, PartialEq, Eq)]
pub struct User {
    /// 自增主键。
    pub id: i64,
    /// 登录用户名，全局唯一。
    pub username: String,
    /// BCrypt 密码哈希。
    pub password_hash: String,
    /// 用户角色。
    pub role: Role,
    /// 是否启用；禁用账户无法通过认证。
    pub enabled: bool,
    /// 最近一次登录时间，未登录过为 `None`。
    pub login_time: Option<String>,
    /// 创建时间（审计列）。
    pub created_at: String,
    /// 更新时间（审计列）。
    pub updated_at: String,
}

/// 手写调试输出：密码哈希属于敏感凭据，固定以 `<redacted>` 代替。
impl fmt::Debug for User {
    /// 格式化用户实体，其余字段保持常规调试输出。
    ///
    /// 形参 `self`：待格式化的用户实体；
    /// 形参 `f`：调试格式化器。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("User")
            .field("id", &self.id)
            .field("username", &self.username)
            .field("password_hash", &"<redacted>")
            .field("role", &self.role)
            .field("enabled", &self.enabled)
            .field("login_time", &self.login_time)
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::{CloseAction, Role, User, close_action_from_key};

    #[test]
    fn should_parse_role_and_render_storage_names() {
        assert_eq!(Role::Admin.as_str(), "ADMIN");
        assert_eq!(Role::Operator.as_str(), "OPERATOR");
        assert_eq!(Role::parse("ADMIN"), Some(Role::Admin));
        assert_eq!(Role::parse("OPERATOR"), Some(Role::Operator));
        assert_eq!(Role::parse(" operator "), Some(Role::Operator));
        assert_eq!(Role::parse("ROOT"), None);
        assert_eq!(Role::parse(""), None);
    }

    #[test]
    fn should_parse_close_action_tri_state() {
        assert_eq!(close_action_from_key(None), None);
        assert_eq!(close_action_from_key(Some("")), None);
        assert_eq!(close_action_from_key(Some("   ")), None);
        assert_eq!(close_action_from_key(Some("BAD")), None);
        assert_eq!(
            close_action_from_key(Some("HIDE_TO_TRAY")),
            Some(CloseAction::HideToTray)
        );
        assert_eq!(close_action_from_key(Some("exit")), Some(CloseAction::Exit));
        assert_eq!(
            close_action_from_key(Some(" Exit ")),
            Some(CloseAction::Exit)
        );
    }

    #[test]
    fn should_redact_password_hash_in_user_debug_output() {
        let user = User {
            id: 7,
            username: "admin".to_owned(),
            password_hash: "$2b$12$super-secret-hash".to_owned(),
            role: Role::Admin,
            enabled: true,
            login_time: None,
            created_at: "2026-12-20 10:00:00".to_owned(),
            updated_at: "2026-12-21 10:00:00".to_owned(),
        };

        let debug = format!("{user:?}");

        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("$2b$12$super-secret-hash"));
        // 其余字段保持正常输出，便于诊断。
        assert!(debug.contains("admin"));
        assert!(debug.contains("Admin"));
    }
}
