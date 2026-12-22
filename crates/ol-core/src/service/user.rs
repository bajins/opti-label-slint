//! 用户管理服务：用户分页查询、创建、资料更新、启用切换与批量删除。
//!
//! 核心逻辑：创建委托 [`AuthService::create_user_with_remark`] 后回读完整用户；
//! 更新按「存在 → 改名查重 → 禁用保护」顺序校验，密码仅非空白时重新 BCrypt 哈希；
//! 启用切换与批量删除复用同一套「当前用户保护」与「最后一个启用管理员保护」；
//! 备注统一按 Java trim 语义归一，空串落库为 `None`。

use bcrypt::{DEFAULT_COST, hash};
use r2d2::PooledConnection;
use r2d2_sqlite::SqliteConnectionManager;

use crate::db::repo_users::UserRepo;
use crate::db::{DbError, DbPool};
use crate::error::{AppError, BusinessCode};
use crate::javacompat::str::java_is_blank;
use crate::model::{Role, User, normalize_trimmed_text};
use crate::paging::{PageQuery, PageResult};
use crate::service::auth::AuthService;

/// 目标用户不存在时的提示。
const USER_NOT_FOUND: &str = "用户不存在";

/// 用户名已被占用时的提示。
const DUPLICATE_USERNAME: &str = "用户名已存在";

/// 禁用动作动词，用于拼接保护性错误文案。
const ACTION_DISABLE: &str = "禁用";

/// 删除动作动词，用于拼接保护性错误文案。
const ACTION_DELETE: &str = "删除";

/// 创建用户后回读失败时的内部错误提示。
const CREATE_RELOAD_FAILED: &str = "创建用户后回读失败";

/// 更新用户后回读失败时的内部错误提示。
const UPDATE_RELOAD_FAILED: &str = "更新用户后回读失败";

/// 用户管理服务，借连接池按需取得数据库连接。
pub struct UserService {
    /// SQLCipher 连接池。
    pool: DbPool,
}

impl UserService {
    /// 创建用户管理服务。
    ///
    /// 形参 `pool`：已迁移的 SQLCipher 连接池。
    pub fn new(pool: DbPool) -> Self {
        Self { pool }
    }

    /// 分页查询用户。
    ///
    /// 形参 `query`：分页、排序与筛选参数。
    pub fn page(&self, query: PageQuery) -> Result<PageResult<User>, AppError> {
        let conn = self.connection()?;
        Ok(UserRepo(&conn).page(&query)?)
    }

    /// 按主键查询用户；不存在时返回 `None`。
    ///
    /// 形参 `id`：用户主键。
    pub fn find_by_id(&self, id: i64) -> Result<Option<User>, AppError> {
        let conn = self.connection()?;
        Ok(UserRepo(&conn).find_by_id(id)?)
    }

    /// 创建用户并返回完整实体；备注经 Java trim 归一，空串落库为 `None`。
    ///
    /// 形参 `username`：登录用户名；
    /// 形参 `password`：明文密码；
    /// 形参 `role`：用户角色；
    /// 形参 `remark`：备注；
    /// 形参 `actor`：当前操作人，写入创建/更新审计列。
    pub fn create_user(
        &self,
        username: &str,
        password: &str,
        role: Role,
        remark: Option<&str>,
        actor: &str,
    ) -> Result<User, AppError> {
        let auth = AuthService::new(self.pool.clone());
        let id = auth.create_user_with_remark(username, password, role, remark, actor)?;
        self.find_by_id(id)?
            .ok_or_else(|| AppError::internal(CREATE_RELOAD_FAILED))
    }

    /// 更新用户资料（用户名、可选密码、启用状态、备注）并返回更新后的完整实体。
    ///
    /// 校验顺序：目标存在 → 改名查重（改回自己原名跳过）→ 仅在启用状态由
    /// true 变为 false 时执行禁用保护（不能禁用当前登录用户、不能禁用最后一个
    /// 启用管理员）。密码为 `None` 或 Java 空白时保留原哈希。
    ///
    /// 形参 `id`：用户主键；
    /// 形参 `new_username`：新用户名；
    /// 形参 `new_password`：新明文密码，`None` 或空白表示不修改；
    /// 形参 `enabled`：是否启用；
    /// 形参 `remark`：新备注；
    /// 形参 `current_user_id`：当前登录用户主键，用于禁用自身保护；
    /// 形参 `actor`：当前操作人，写入更新审计列。
    // 接口签名由任务约定固定，参数较多但语义独立。
    #[allow(clippy::too_many_arguments)]
    pub fn update_user(
        &self,
        id: i64,
        new_username: &str,
        new_password: Option<&str>,
        enabled: bool,
        remark: Option<&str>,
        current_user_id: i64,
        actor: &str,
    ) -> Result<User, AppError> {
        let conn = self.connection()?;
        let repo = UserRepo(&conn);
        let Some(user) = repo.find_by_id(id)? else {
            return Err(AppError::business(
                BusinessCode::BusinessError,
                USER_NOT_FOUND,
            ));
        };
        // 仅当用户名实际变更时查重，避免对自身误判为冲突。
        if user.username != new_username && repo.exists_by_username(new_username)? {
            return Err(AppError::business(
                BusinessCode::BusinessError,
                DUPLICATE_USERNAME,
            ));
        }
        // 仅在 true→false 的禁用方向校验，启用方向无需保护。
        if user.enabled && !enabled {
            assert_not_self(id, current_user_id, ACTION_DISABLE)?;
            // 模拟禁用：目标用户即将失效。
            assert_not_last_enabled_admin(&repo, |admin| admin.id == id, ACTION_DISABLE)?;
        }
        let password_hash = match new_password {
            Some(password) if !java_is_blank(password) => Some(hash_password(password)?),
            _ => None,
        };
        let remark = remark.and_then(normalize_trimmed_text);
        repo.update_profile(
            id,
            new_username,
            password_hash.as_deref(),
            enabled,
            remark.as_deref(),
            actor,
        )?;
        repo.find_by_id(id)?
            .ok_or_else(|| AppError::internal(UPDATE_RELOAD_FAILED))
    }

    /// 切换用户启用状态；目标不存在时静默成功。
    ///
    /// 启用→禁用方向执行与 [`Self::update_user`] 一致的禁用保护，
    /// 禁用→启用方向直接放行；备注保持原值不变。
    ///
    /// 形参 `id`：用户主键；
    /// 形参 `current_user_id`：当前登录用户主键，用于禁用自身保护；
    /// 形参 `actor`：当前操作人，写入更新审计列。
    pub fn toggle_enabled(
        &self,
        id: i64,
        current_user_id: i64,
        actor: &str,
    ) -> Result<(), AppError> {
        let conn = self.connection()?;
        let repo = UserRepo(&conn);
        let Some(user) = repo.find_by_id(id)? else {
            return Ok(());
        };
        let next_enabled = !user.enabled;
        if !next_enabled {
            assert_not_self(id, current_user_id, ACTION_DISABLE)?;
            assert_not_last_enabled_admin(&repo, |admin| admin.id == id, ACTION_DISABLE)?;
        }
        repo.update_profile(
            id,
            &user.username,
            None,
            next_enabled,
            user.remark.as_deref(),
            actor,
        )?;
        Ok(())
    }

    /// 批量删除用户；空集合直接返回。
    ///
    /// 校验顺序：待删除集合包含当前登录用户时拒绝；若本次删除会清空所有
    /// 启用状态的管理员则拒绝（仅统计启用管理员，禁用管理员不抵消）。
    ///
    /// 形参 `ids`：待删除的用户主键列表；
    /// 形参 `current_user_id`：当前登录用户主键，用于删除自身保护。
    pub fn delete_users(&self, ids: &[i64], current_user_id: i64) -> Result<(), AppError> {
        if ids.is_empty() {
            return Ok(());
        }
        let conn = self.connection()?;
        let repo = UserRepo(&conn);
        if ids.contains(&current_user_id) {
            return Err(AppError::business(
                BusinessCode::BusinessError,
                format!("不能{ACTION_DELETE}当前登录用户"),
            ));
        }
        // 删除等价于把命中删除集合的管理员视为失效。
        assert_not_last_enabled_admin(&repo, |admin| ids.contains(&admin.id), ACTION_DELETE)?;
        repo.delete_by_ids(ids)?;
        Ok(())
    }

    /// 从连接池取得连接；池等待超时等故障收敛为内部错误。
    fn connection(&self) -> Result<PooledConnection<SqliteConnectionManager>, AppError> {
        self.pool
            .get()
            .map_err(|error| AppError::from(DbError::Pool(error.to_string())))
    }
}

/// 自我操作保护：目标主键等于当前登录用户主键时拒绝操作。
///
/// 形参 `id`：操作目标用户主键；
/// 形参 `current_user_id`：当前登录用户主键；
/// 形参 `action`：操作动词（如「禁用」「删除」），用于拼接错误文案。
fn assert_not_self(id: i64, current_user_id: i64, action: &str) -> Result<(), AppError> {
    if id == current_user_id {
        return Err(AppError::business(
            BusinessCode::BusinessError,
            format!("不能{action}当前登录用户"),
        ));
    }
    Ok(())
}

/// 启用管理员兜底校验：操作后系统至少仍保留一个启用状态的管理员。
///
/// 系统当前没有任何管理员时直接放行（源行为）；否则必须存在一个当前已启用
/// 且不会被本次操作判定为失效的管理员。
///
/// 形参 `repo`：用户仓储；
/// 形参 `would_become_ineffective`：判断某个管理员在本次操作后是否失效；
/// 形参 `action`：操作动词（如「禁用」「删除」），用于拼接错误文案。
fn assert_not_last_enabled_admin(
    repo: &UserRepo<'_>,
    would_become_ineffective: impl Fn(&User) -> bool,
    action: &str,
) -> Result<(), AppError> {
    let admins = repo.find_by_role(Role::Admin)?;
    if admins.is_empty() {
        return Ok(());
    }
    let any_effective_remains = admins
        .iter()
        .any(|admin| admin.enabled && !would_become_ineffective(admin));
    if !any_effective_remains {
        return Err(AppError::business(
            BusinessCode::BusinessError,
            format!("不能{action}最后一个启用的管理员"),
        ));
    }
    Ok(())
}

/// 计算明文密码的 BCrypt 哈希，失败时收敛为内部错误。
///
/// 形参 `password`：待哈希的明文密码。
fn hash_password(password: &str) -> Result<String, AppError> {
    hash(password, DEFAULT_COST)
        .map_err(|error| AppError::internal(format!("密码哈希计算失败：{error}")))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use bcrypt::verify;

    use super::UserService;
    use crate::db::repo_users::UserRepo;
    use crate::error::{AppError, BusinessCode};
    use crate::model::{Role, User};
    use crate::paging::{PageQuery, SortSpec};
    use crate::service::auth::AuthService;
    use crate::service::test_support::{cleanup, setup_database};

    /// 构造统一的业务错误断言值。
    fn business_error(message: &str) -> AppError {
        AppError::business(BusinessCode::BusinessError, message)
    }

    #[test]
    fn should_create_user_with_remark_and_actor() {
        let (dir, pool) = setup_database();
        let service = UserService::new(pool.clone());

        let user = service
            .create_user(
                "alice",
                "secret",
                Role::Admin,
                Some("  创建人备注  "),
                "operator-a",
            )
            .unwrap();
        assert!(user.enabled);
        assert_eq!(user.role, Role::Admin);
        assert_eq!(user.username, "alice");
        assert_eq!(user.remark.as_deref(), Some("创建人备注"));
        assert_eq!(user.created_by, "operator-a");
        assert_eq!(user.updated_by, "operator-a");
        assert!(verify("secret", &user.password_hash).unwrap());
        assert_eq!(service.find_by_id(user.id).unwrap().unwrap(), user);

        // 重名创建被拒绝。
        let error = service
            .create_user("alice", "other", Role::Operator, None, "operator-a")
            .unwrap_err();
        assert_eq!(error, business_error("用户名已存在"));

        // 纯空白备注归一为 None。
        let blank = service
            .create_user("bob", "secret", Role::Operator, Some("   "), "operator-a")
            .unwrap();
        assert_eq!(blank.remark, None);
        assert_eq!(blank.created_by, "operator-a");

        // 无备注创建为 None。
        let none = service
            .create_user("carol", "secret", Role::Operator, None, "system")
            .unwrap();
        assert_eq!(none.remark, None);
        assert_eq!(none.created_by, "system");

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_update_user_validation_and_password_rules() {
        let (dir, pool) = setup_database();
        let service = UserService::new(pool.clone());
        let admin = service
            .create_user("admin", "admin-pass", Role::Admin, None, "system")
            .unwrap();
        let bob = service
            .create_user("bob", "bob-pass", Role::Operator, Some("旧备注"), "system")
            .unwrap();

        // 目标用户不存在。
        let error = service
            .update_user(i64::MAX, "ghost", None, true, None, admin.id, "admin")
            .unwrap_err();
        assert_eq!(error, business_error("用户不存在"));

        // 改名为他人已用用户名。
        let error = service
            .update_user(bob.id, "admin", None, true, None, admin.id, "admin")
            .unwrap_err();
        assert_eq!(error, business_error("用户名已存在"));

        // 改回自己原名允许，并可正常改名后再改回。
        let same_name = service
            .update_user(bob.id, "bob", None, true, Some("旧备注"), admin.id, "admin")
            .unwrap();
        assert_eq!(same_name.username, "bob");
        let renamed = service
            .update_user(
                bob.id,
                "bobby",
                None,
                true,
                Some("旧备注"),
                admin.id,
                "admin",
            )
            .unwrap();
        assert_eq!(renamed.username, "bobby");
        let restored = service
            .update_user(bob.id, "bob", None, true, Some(" 备注 "), admin.id, "admin")
            .unwrap();
        assert_eq!(restored.username, "bob");
        assert_eq!(restored.remark.as_deref(), Some("备注"));
        assert_eq!(restored.updated_by, "admin");

        // 密码为 None 或空白时保留原哈希。
        let original_hash = restored.password_hash.clone();
        for new_password in [None, Some(""), Some("   ")] {
            let updated = service
                .update_user(
                    bob.id,
                    "bob",
                    new_password,
                    true,
                    Some(" 备注 "),
                    admin.id,
                    "admin",
                )
                .unwrap();
            assert_eq!(updated.password_hash, original_hash);
            assert_eq!(updated.updated_by, "admin");
        }

        // 非空白新密码重新哈希，且可用于认证；空白备注归一为 None。
        let updated = service
            .update_user(
                bob.id,
                "bob",
                Some("new-pass"),
                true,
                Some("   "),
                admin.id,
                "admin",
            )
            .unwrap();
        assert_ne!(updated.password_hash, original_hash);
        assert!(verify("new-pass", &updated.password_hash).unwrap());
        assert_eq!(updated.remark, None);
        assert!(updated.enabled);
        assert_eq!(updated.updated_by, "admin");
        let auth = AuthService::new(pool.clone());
        assert_eq!(auth.authenticate("bob", "new-pass").unwrap().id, bob.id);
        drop(auth);

        // 启用状态与备注直接覆盖。
        let disabled = service
            .update_user(
                bob.id,
                "bob",
                None,
                false,
                Some(" 新备注 "),
                admin.id,
                "auditor",
            )
            .unwrap();
        assert!(!disabled.enabled);
        assert_eq!(disabled.remark.as_deref(), Some("新备注"));
        assert_eq!(disabled.updated_by, "auditor");
        assert_eq!(disabled.password_hash, updated.password_hash);

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_prevent_disabling_self_or_last_enabled_admin() {
        let (dir, pool) = setup_database();
        let service = UserService::new(pool.clone());
        let admin_a = service
            .create_user("admin-a", "secret", Role::Admin, None, "system")
            .unwrap();
        let admin_b = service
            .create_user("admin-b", "secret", Role::Admin, None, "system")
            .unwrap();

        // 不能禁用当前登录用户。
        let error = service
            .update_user(
                admin_a.id, "admin-a", None, false, None, admin_a.id, "admin-a",
            )
            .unwrap_err();
        assert_eq!(error, business_error("不能禁用当前登录用户"));

        // 存在另一启用管理员时允许禁用。
        let disabled_b = service
            .update_user(
                admin_b.id, "admin-b", None, false, None, admin_a.id, "admin-a",
            )
            .unwrap();
        assert!(!disabled_b.enabled);

        // 唯一启用管理员被他人禁用时拒绝。
        let error = service
            .update_user(
                admin_a.id, "admin-a", None, false, None, admin_b.id, "admin-b",
            )
            .unwrap_err();
        assert_eq!(error, business_error("不能禁用最后一个启用的管理员"));

        // 禁用方向 false→true 不触发保护。
        let enabled_b = service
            .update_user(
                admin_b.id, "admin-b", None, true, None, admin_a.id, "admin-a",
            )
            .unwrap();
        assert!(enabled_b.enabled);
        // 现在有两名启用管理员，可禁用其中一名。
        let disabled_a = service
            .update_user(
                admin_a.id, "admin-a", None, false, None, admin_b.id, "admin-b",
            )
            .unwrap();
        assert!(!disabled_a.enabled);

        drop(service);
        drop(pool);
        cleanup(&dir);

        // 系统无任何 ADMIN 时放行（源行为）。
        let (dir, pool) = setup_database();
        let service = UserService::new(pool.clone());
        let operator = service
            .create_user("operator", "secret", Role::Operator, None, "system")
            .unwrap();
        let disabled = service
            .update_user(operator.id, "operator", None, false, None, 999, "actor")
            .unwrap();
        assert!(!disabled.enabled);

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_toggle_enabled_with_guards() {
        let (dir, pool) = setup_database();
        let service = UserService::new(pool.clone());
        let admin_a = service
            .create_user("admin-a", "secret", Role::Admin, None, "system")
            .unwrap();
        let admin_b = service
            .create_user("admin-b", "secret", Role::Admin, None, "system")
            .unwrap();
        let operator = service
            .create_user("operator", "secret", Role::Operator, Some("备注"), "system")
            .unwrap();

        // 不存在的用户静默成功。
        service
            .toggle_enabled(i64::MAX, admin_a.id, "admin-a")
            .unwrap();
        assert_eq!(service.find_by_id(i64::MAX).unwrap(), None);

        // 启用→禁用走相同保护：不能禁用当前登录用户。
        let error = service
            .toggle_enabled(admin_a.id, admin_a.id, "admin-a")
            .unwrap_err();
        assert_eq!(error, business_error("不能禁用当前登录用户"));

        // 禁用普通操作员成功并刷新审计人。
        service
            .toggle_enabled(operator.id, admin_a.id, "admin-a")
            .unwrap();
        let toggled = service.find_by_id(operator.id).unwrap().unwrap();
        assert!(!toggled.enabled);
        assert_eq!(toggled.remark.as_deref(), Some("备注"));
        assert_eq!(toggled.updated_by, "admin-a");

        // 禁用→启用直接成功。
        service
            .toggle_enabled(operator.id, admin_a.id, "admin-a")
            .unwrap();
        assert!(service.find_by_id(operator.id).unwrap().unwrap().enabled);

        // 禁用 admin-b 后，admin-a 成为最后一个启用管理员。
        service
            .toggle_enabled(admin_b.id, admin_a.id, "admin-a")
            .unwrap();
        assert!(!service.find_by_id(admin_b.id).unwrap().unwrap().enabled);
        let error = service
            .toggle_enabled(admin_a.id, admin_b.id, "admin-b")
            .unwrap_err();
        assert_eq!(error, business_error("不能禁用最后一个启用的管理员"));
        assert!(service.find_by_id(admin_a.id).unwrap().unwrap().enabled);

        // 重新启用 admin-b 后，admin-a 可被禁用。
        service
            .toggle_enabled(admin_b.id, admin_a.id, "admin-a")
            .unwrap();
        service
            .toggle_enabled(admin_a.id, admin_b.id, "admin-b")
            .unwrap();
        assert!(!service.find_by_id(admin_a.id).unwrap().unwrap().enabled);

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_delete_users_with_self_and_last_admin_guards() {
        let (dir, pool) = setup_database();
        let service = UserService::new(pool.clone());
        let admin_a = service
            .create_user("admin-a", "secret", Role::Admin, None, "system")
            .unwrap();
        let admin_b = service
            .create_user("admin-b", "secret", Role::Admin, None, "system")
            .unwrap();
        let operator = service
            .create_user("operator", "secret", Role::Operator, None, "system")
            .unwrap();
        let disabled_admin = service
            .create_user("admin-c", "secret", Role::Admin, None, "system")
            .unwrap();
        service
            .update_user(
                disabled_admin.id,
                "admin-c",
                None,
                false,
                None,
                admin_a.id,
                "admin-a",
            )
            .unwrap();

        // 空集合无操作。
        service.delete_users(&[], admin_a.id).unwrap();
        assert!(service.find_by_id(operator.id).unwrap().is_some());

        // 包含当前登录用户被拒绝。
        let error = service
            .delete_users(&[operator.id, admin_a.id], admin_a.id)
            .unwrap_err();
        assert_eq!(error, business_error("不能删除当前登录用户"));

        // 同时删除全部启用管理员被拒绝（仅统计启用，禁用管理员不抵消）。
        let error = service
            .delete_users(&[admin_a.id, admin_b.id], operator.id)
            .unwrap_err();
        assert_eq!(error, business_error("不能删除最后一个启用的管理员"));
        assert!(service.find_by_id(admin_a.id).unwrap().is_some());
        assert!(service.find_by_id(admin_b.id).unwrap().is_some());

        // 删除禁用管理员成功（仍有启用管理员）。
        service
            .delete_users(&[disabled_admin.id], admin_a.id)
            .unwrap();
        assert!(service.find_by_id(disabled_admin.id).unwrap().is_none());

        // 删除普通操作员成功。
        service.delete_users(&[operator.id], admin_a.id).unwrap();
        assert!(service.find_by_id(operator.id).unwrap().is_none());

        // 删除非最后一个启用管理员成功。
        service.delete_users(&[admin_b.id], admin_a.id).unwrap();
        assert!(service.find_by_id(admin_b.id).unwrap().is_none());
        assert!(service.find_by_id(admin_a.id).unwrap().is_some());

        // 唯一启用管理员 + 禁用管理员同时删除：仅统计启用管理员，仍被拒绝。
        let disabled_admin_d = service
            .create_user("admin-d", "secret", Role::Admin, None, "system")
            .unwrap();
        service
            .update_user(
                disabled_admin_d.id,
                "admin-d",
                None,
                false,
                None,
                admin_a.id,
                "admin-a",
            )
            .unwrap();
        let error = service
            .delete_users(&[admin_a.id, disabled_admin_d.id], 999)
            .unwrap_err();
        assert_eq!(error, business_error("不能删除最后一个启用的管理员"));
        assert!(service.find_by_id(admin_a.id).unwrap().is_some());
        assert!(service.find_by_id(disabled_admin_d.id).unwrap().is_some());

        // 仅删除禁用管理员仍成功。
        service
            .delete_users(&[disabled_admin_d.id], admin_a.id)
            .unwrap();
        assert!(service.find_by_id(disabled_admin_d.id).unwrap().is_none());
        assert!(service.find_by_id(admin_a.id).unwrap().is_some());

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_page_users_delegates_and_orders() {
        let (dir, pool) = setup_database();
        let service = UserService::new(pool.clone());
        let alice = service
            .create_user("alice", "secret", Role::Operator, None, "system")
            .unwrap();
        let bob = service
            .create_user("bob", "secret", Role::Operator, None, "system")
            .unwrap();
        let carol = service
            .create_user("carol", "secret", Role::Operator, None, "system")
            .unwrap();

        // 固定 updated_at 以验证默认按 updated_at DESC、同值按 id DESC。
        {
            let conn = pool.get().unwrap();
            conn.execute(
                "UPDATE users SET updated_at = '2026-01-02 00:00:00' WHERE id = ?1",
                [alice.id],
            )
            .unwrap();
            conn.execute(
                "UPDATE users SET updated_at = '2026-01-03 00:00:00' WHERE id IN (?1, ?2)",
                [bob.id, carol.id],
            )
            .unwrap();
        }

        let page = service.page(PageQuery::default()).unwrap();
        let usernames: Vec<&str> = page
            .content
            .iter()
            .map(|user| user.username.as_str())
            .collect();
        assert_eq!(usernames, ["carol", "bob", "alice"]);
        assert_eq!(page.total_elements, 3);
        assert_eq!(page.total_pages, 1);
        assert_eq!(page.page_index, 0);
        assert_eq!(page.page_size, 20);

        let sorted = service
            .page(PageQuery::new(
                0,
                20,
                Some(SortSpec {
                    key: "username".to_owned(),
                    ascending: true,
                }),
                BTreeMap::new(),
            ))
            .unwrap();
        let usernames: Vec<&str> = sorted
            .content
            .iter()
            .map(|user| user.username.as_str())
            .collect();
        assert_eq!(usernames, ["alice", "bob", "carol"]);
        assert_eq!(sorted.total_elements, 3);

        // 按用户名降序。
        let descending = service
            .page(PageQuery::new(
                0,
                20,
                Some(SortSpec {
                    key: "username".to_owned(),
                    ascending: false,
                }),
                BTreeMap::new(),
            ))
            .unwrap();
        let usernames: Vec<&str> = descending
            .content
            .iter()
            .map(|user| user.username.as_str())
            .collect();
        assert_eq!(usernames, ["carol", "bob", "alice"]);

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_auth_create_user_defaults_remark_none_and_system_actor() {
        let (dir, pool) = setup_database();
        let auth = AuthService::new(pool.clone());
        let id = auth
            .create_user("legacy", "secret", Role::Operator)
            .unwrap();

        let user: User = {
            let conn = pool.get().unwrap();
            let (remark_is_null, created_by, updated_by): (bool, String, String) = conn
                .query_row(
                    "SELECT remark IS NULL, created_by, updated_by FROM users WHERE id = ?1",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap();
            assert!(remark_is_null);
            assert_eq!(created_by, "system");
            assert_eq!(updated_by, "system");
            UserRepo(&conn).find_by_id(id).unwrap().unwrap()
        };
        assert_eq!(user.remark, None);
        assert!(user.enabled);
        assert_eq!(user.role, Role::Operator);
        assert!(verify("secret", &user.password_hash).unwrap());

        drop(auth);
        drop(pool);
        cleanup(&dir);
    }
}
