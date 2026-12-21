//! 领域模型：用户角色、窗口关闭行为与用户实体。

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
#[derive(Debug, Clone, PartialEq, Eq)]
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

#[cfg(test)]
mod tests {
    use super::{CloseAction, Role, close_action_from_key};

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
}
