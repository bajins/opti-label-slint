//! 启动目标判定：根据授权有效性与数据库就绪状态决定进入哪个启动页面。
//!
//! 判定保持与源项目一致的优先级：授权无效时永远先进入许可证激活页，不检查试用；
//! 授权有效但数据库不可用时进入数据库配置页；数据库就绪且存在启用管理员才进入登录页。
//! [`decide_startup_state`] 为纯函数，供后台启动任务在完成 I/O 判定后决定界面落点。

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

/// 启动流程在途闸门：保证同一时刻只有一个启动判定/服务装配任务在执行。
///
/// 启动任务会装配服务、启动 OCR HTTP 服务并绑定目录监控端口；并发执行时 `OnceLock`
/// 只保留其中一个服务实例，另一实例启动的 HTTP 服务与监控绑定会被丢弃，监控事件
/// 因而无法到达界面。闸门由界面线程持有：`try_begin` 接受请求，任务结果回到界面线程
/// （成功或失败）后 `finish` 释放，使失败回许可证页后的重试仍可继续。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StartupGate {
    /// 是否已有启动任务在途。
    in_flight: bool,
}

impl StartupGate {
    /// 尝试占用闸门开始一次启动任务。
    ///
    /// 返回 `true` 表示本次请求被接受；已有任务在途时返回 `false` 且不改变状态，
    /// 调用方应静默忽略重复请求。
    pub fn try_begin(&mut self) -> bool {
        if self.in_flight {
            return false;
        }
        self.in_flight = true;
        true
    }

    /// 释放闸门：启动任务已结束（成功路由或失败回退），允许下一次启动。
    pub fn finish(&mut self) {
        self.in_flight = false;
    }
}

/// 启动流程解析出的目标状态：后台判定完成后据此在界面线程切换页面。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupState {
    /// 许可证无效，进入许可证激活页。
    LicenseActivation,
    /// 许可证有效但数据库不可用，进入数据库配置页。
    DatabaseSetup,
    /// 许可证有效且数据库就绪但缺少启用管理员，进入数据库修复页。
    AdminRepair {
        /// `.dbpass` 指向的数据库名，修复页据此预填目标库。
        db_name: String,
    },
    /// 许可证有效、数据库就绪且存在启用管理员，进入登录页。
    Login,
}

/// 按优先级决定启动状态。
///
/// 形参 `license_valid`：授权文件是否通过校验（从激活页继续启动时视为已通过）；
/// 形参 `db_ready`：`.dbpass` 可读、数据库文件存在且能被文件密码打开；
/// 形参 `has_admin`：目标数据库中是否存在启用状态的管理员账户；
/// 形参 `db_name`：`.dbpass` 指向的数据库名，仅管理员修复状态使用。
pub fn decide_startup_state(
    license_valid: bool,
    db_ready: bool,
    has_admin: bool,
    db_name: &str,
) -> StartupState {
    match resolve_startup_destination(license_valid, db_ready) {
        StartupDestination::LicenseActivation => StartupState::LicenseActivation,
        StartupDestination::DatabaseSetup => StartupState::DatabaseSetup,
        StartupDestination::Login if admin_repair_required(has_admin) => {
            StartupState::AdminRepair {
                db_name: db_name.to_owned(),
            }
        }
        StartupDestination::Login => StartupState::Login,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        StartupDestination, StartupGate, StartupState, admin_repair_required, decide_startup_state,
        resolve_startup_destination,
    };

    #[test]
    fn should_reject_second_startup_while_in_flight_and_allow_after_finish() {
        let mut gate = StartupGate::default();
        assert!(gate.try_begin());
        // 在途期间的第二次点击必须被拒绝：并发启动会重复装配服务并各起一个 OCR HTTP 服务。
        assert!(!gate.try_begin());
        gate.finish();
        // 完成后允许下一次启动（失败回许可证页后用户重试）。
        assert!(gate.try_begin());
    }

    #[test]
    fn should_decide_startup_state_with_priority() {
        assert_eq!(
            decide_startup_state(false, true, false, "optilabel"),
            StartupState::LicenseActivation
        );
        assert_eq!(
            decide_startup_state(true, false, false, "optilabel"),
            StartupState::DatabaseSetup
        );
        assert_eq!(
            decide_startup_state(true, true, false, "optilabel"),
            StartupState::AdminRepair {
                db_name: "optilabel".to_owned()
            }
        );
        assert_eq!(
            decide_startup_state(true, true, true, "optilabel"),
            StartupState::Login
        );
    }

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
