//! 登录成功后的会话状态，供启动页与后续主界面共享。

use ol_core::model::User;

/// 当前登录会话。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    /// 已通过认证的用户。
    pub user: User,
}
