//! 审计人上下文：以线程局部变量保存当前操作者用户名。
//!
//! 核心逻辑：数据层写入审计字段（`created_by`/`updated_by`）时读取
//! [`current_actor`]；未显式设置时回落为 `"system"`。界面线程在登录成功时
//! 设置、登出/授权到期/进程退出时清理；后台任务通过 [`with_actor`] 在发起
//! 时捕获的审计人上下文中执行，执行完毕（含 panic）自动恢复进入前的值。

use std::cell::RefCell;

/// 未设置审计人时的默认用户名。
const DEFAULT_ACTOR: &str = "system";

thread_local! {
    /// 当前线程的审计人用户名；`None` 表示未设置。
    static ACTOR: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// 返回当前线程的审计人用户名；未设置时返回 `"system"`。
pub fn current_actor() -> String {
    // 线程局部已销毁（如析构阶段）时按未设置处理，避免访问 panic。
    ACTOR
        .try_with(|actor| actor.borrow().clone())
        .ok()
        .flatten()
        .unwrap_or_else(|| DEFAULT_ACTOR.to_owned())
}

/// 设置当前线程的审计人用户名。
///
/// 形参 `actor`：审计人用户名。
pub fn set_current_actor(actor: &str) {
    let _ = ACTOR.try_with(|slot| *slot.borrow_mut() = Some(actor.to_owned()));
}

/// 清除当前线程的审计人设置，此后读取回落为 `"system"`。
pub fn clear_current_actor() {
    let _ = ACTOR.try_with(|slot| *slot.borrow_mut() = None);
}

/// 在指定审计人上下文中执行闭包，结束后恢复进入前的值（闭包 panic 时同样恢复）。
///
/// 形参 `actor`：闭包执行期间使用的审计人用户名；
/// 形参 `f`：需要以该审计人身份执行的闭包。
pub fn with_actor<R>(actor: &str, f: impl FnOnce() -> R) -> R {
    /// 作用域守卫：离开作用域时写回进入前的审计人，借 `Drop` 覆盖 panic 展开路径。
    struct RestoreActor(Option<String>);

    impl Drop for RestoreActor {
        /// 恢复进入 `with_actor` 前保存的审计人。
        fn drop(&mut self) {
            let previous = self.0.take();
            let _ = ACTOR.try_with(|slot| *slot.borrow_mut() = previous);
        }
    }

    let previous = ACTOR
        .try_with(|slot| slot.borrow_mut().replace(actor.to_owned()))
        .unwrap_or(None);
    let _guard = RestoreActor(previous);
    f()
}

#[cfg(test)]
mod tests {
    use super::{clear_current_actor, current_actor, set_current_actor, with_actor};

    #[test]
    fn should_default_actor_to_system_when_unset() {
        clear_current_actor();
        assert_eq!(current_actor(), "system");
        clear_current_actor();
    }

    #[test]
    fn should_set_and_clear_current_actor() {
        clear_current_actor();
        set_current_actor("alice");
        assert_eq!(current_actor(), "alice");
        clear_current_actor();
        assert_eq!(current_actor(), "system");
    }

    #[test]
    fn should_restore_previous_actor_after_with_actor() {
        clear_current_actor();
        set_current_actor("outer");
        let seen = with_actor("inner", current_actor);
        assert_eq!(seen, "inner");
        assert_eq!(current_actor(), "outer");
        clear_current_actor();
    }

    #[test]
    fn should_restore_actor_when_with_actor_panics() {
        clear_current_actor();
        set_current_actor("outer");
        let result = std::panic::catch_unwind(|| with_actor("inner", || panic!("boom")));
        assert!(result.is_err());
        assert_eq!(current_actor(), "outer");
        clear_current_actor();
    }
}
