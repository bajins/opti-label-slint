//! 启动目标判定：根据授权有效性与数据库就绪状态决定进入哪个启动页面。
//!
//! 判定保持与源项目一致的优先级：授权无效时永远先进入许可证激活页，不检查试用；
//! 授权有效但数据库不可用时进入数据库配置页；两者都就绪才进入登录页。

/// 启动流程解析出的目标页面。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupDestination {
    /// 许可证无效，进入许可证激活页。
    LicenseActivation,
    /// 许可证有效但数据库不可用，进入数据库配置页。
    DatabaseSetup,
    /// 许可证有效且数据库就绪，进入登录页。
    Login,
}

/// 解析启动目标页面。
///
/// 形参 `license_valid`：授权文件是否通过校验；
/// 形参 `db_ready`：`.dbpass` 可读、数据库文件存在且能被文件密码打开。
pub fn resolve_startup_destination(license_valid: bool, db_ready: bool) -> StartupDestination {
    if !license_valid {
        StartupDestination::LicenseActivation
    } else if db_ready {
        StartupDestination::Login
    } else {
        StartupDestination::DatabaseSetup
    }
}

/// 判断是否需要进入管理员修复流程。
///
/// 数据库中不存在启用状态的管理员时，登录必然失败且用户无法自行恢复；
/// 设计规范要求此时提供修复入口，即复用数据库配置页补建管理员。
///
/// 形参 `has_admin`：数据库中是否存在启用状态的管理员账户。
pub fn admin_repair_required(has_admin: bool) -> bool {
    !has_admin
}

#[cfg(test)]
mod tests {
    use super::{StartupDestination, admin_repair_required, resolve_startup_destination};

    #[test]
    fn should_require_admin_repair_without_enabled_admin() {
        assert!(admin_repair_required(false));
        assert!(!admin_repair_required(true));
    }

    #[test]
    fn should_require_license_when_license_invalid() {
        assert_eq!(
            resolve_startup_destination(false, false),
            StartupDestination::LicenseActivation
        );
        // 即使数据库已就绪，授权无效也必须先进入许可证激活页。
        assert_eq!(
            resolve_startup_destination(false, true),
            StartupDestination::LicenseActivation
        );
    }

    #[test]
    fn should_enter_login_when_license_valid_and_db_ready() {
        assert_eq!(
            resolve_startup_destination(true, true),
            StartupDestination::Login
        );
    }

    #[test]
    fn should_enter_database_setup_when_license_valid_but_db_missing() {
        assert_eq!(
            resolve_startup_destination(true, false),
            StartupDestination::DatabaseSetup
        );
    }
}
