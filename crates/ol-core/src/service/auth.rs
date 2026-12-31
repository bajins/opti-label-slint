//! 认证服务：BCrypt 凭证校验、登录时间记录与用户创建。
//!
//! 核心逻辑：认证对「用户不存在、账户禁用、密码不匹配」三类失败统一返回
//! 「用户名或密码错误」，避免泄露账户状态；成功后在数据库写入登录时间与审计
//! 时间，并把同一时间回填到返回的用户对象。密码哈希使用 BCrypt 默认代价。

use bcrypt::{DEFAULT_COST, hash, verify};

use crate::db::DbError;
use crate::db::now_timestamp;
use crate::db::repo_users::UserRepo;
use crate::db::{DbConnection, DbPool};
use crate::error::{AppError, BusinessCode};
use crate::model::{Role, SYSTEM_ACTOR, User, normalize_trimmed_text};
use crate::perf;

/// 认证失败统一提示，覆盖用户不存在、账户禁用与密码不匹配。
const INVALID_CREDENTIALS: &str = "用户名或密码错误";

/// 创建用户时的重名提示。
const DUPLICATE_USERNAME: &str = "用户名已存在";

/// 同名操作员账户占用管理员用户名时的提示。
const OPERATOR_USERNAME_CONFLICT: &str = "用户名已被操作员账户占用，请更换管理员用户名";

/// 认证服务，借连接池按需取得数据库连接。
pub struct AuthService {
    /// SQLCipher 连接池。
    pool: DbPool,
}

impl AuthService {
    /// 创建认证服务。
    ///
    /// 形参 `pool`：已迁移的 SQLCipher 连接池。
    pub fn new(pool: DbPool) -> Self {
        Self { pool }
    }

    /// 校验用户名与密码；成功后记录登录时间并返回用户。
    ///
    /// 形参 `username`：登录用户名；
    /// 形参 `password`：明文密码。
    pub fn authenticate(&self, username: &str, password: &str) -> Result<User, AppError> {
        let conn = {
            let _perf = perf::scope("auth.connection");
            self.connection()?
        };
        let repo = UserRepo(&conn);
        let found_user = {
            let _perf = perf::scope("auth.find_user");
            repo.find_by_username(username)?
        };
        let Some(mut user) = found_user else {
            return Err(AppError::business(
                BusinessCode::BusinessError,
                INVALID_CREDENTIALS,
            ));
        };
        // 禁用账户与密码错误返回同一提示，避免暴露账户状态。
        let password_ok = {
            let _perf = perf::scope("auth.bcrypt_verify");
            user.enabled && matches!(verify(password, &user.password_hash), Ok(true))
        };
        if !password_ok {
            return Err(AppError::business(
                BusinessCode::BusinessError,
                INVALID_CREDENTIALS,
            ));
        }
        let now = now_timestamp();
        {
            let _perf = perf::scope("auth.update_login_time");
            repo.update_login_time(user.id, &now)?;
        }
        user.login_time = Some(now.clone());
        user.updated_at = now;
        Ok(user)
    }

    /// 创建用户并返回主键；密码以 BCrypt 默认代价哈希后存储。
    ///
    /// 无备注且审计人固定为系统；保留供初始化与既有调用方使用。
    ///
    /// 形参 `username`：登录用户名，需全局唯一；
    /// 形参 `password`：明文密码；
    /// 形参 `role`：用户角色。
    pub fn create_user(&self, username: &str, password: &str, role: Role) -> Result<i64, AppError> {
        self.create_user_with_remark(username, password, role, None, SYSTEM_ACTOR)
    }

    /// 创建带备注与操作人的用户并返回主键；密码以 BCrypt 默认代价哈希后存储。
    ///
    /// 形参 `username`：登录用户名，需全局唯一；
    /// 形参 `password`：明文密码；
    /// 形参 `role`：用户角色；
    /// 形参 `remark`：备注，经 Java trim 归一后空串落库为 `None`；
    /// 形参 `actor`：当前操作人，写入创建/更新审计列。
    pub fn create_user_with_remark(
        &self,
        username: &str,
        password: &str,
        role: Role,
        remark: Option<&str>,
        actor: &str,
    ) -> Result<i64, AppError> {
        let conn = self.connection()?;
        let repo = UserRepo(&conn);
        if repo.exists_by_username(username)? {
            return Err(AppError::business(
                BusinessCode::BusinessError,
                DUPLICATE_USERNAME,
            ));
        }
        let password_hash = hash_password(password)?;
        let remark = remark.and_then(normalize_trimmed_text);
        Ok(repo.insert_with_remark(username, &password_hash, role, remark.as_deref(), actor)?)
    }

    /// 确保指定用户名存在一个启用状态的管理员账户，供数据库初始化与修复使用。
    ///
    /// 用户名不存在时创建启用管理员；同名用户为禁用管理员时重置密码并重新启用；
    /// 同名用户为已启用管理员时保持幂等且不改写密码；同名用户为操作员时拒绝，避免静默提权。
    ///
    /// 形参 `username`：管理员用户名；
    /// 形参 `password`：明文管理员密码，仅在新建或修复禁用管理员时写入 BCrypt 哈希。
    pub fn ensure_enabled_admin(&self, username: &str, password: &str) -> Result<i64, AppError> {
        let conn = self.connection()?;
        let repo = UserRepo(&conn);
        let Some(user) = repo.find_by_username(username)? else {
            let password_hash = hash_password(password)?;
            return Ok(repo.insert(username, &password_hash, Role::Admin)?);
        };
        match user.role {
            // 已启用的同名管理员视为满足前置条件，不改写密码与审计信息。
            Role::Admin if user.enabled => Ok(user.id),
            Role::Admin => {
                let password_hash = hash_password(password)?;
                repo.reset_password_and_enable(user.id, &password_hash)?;
                Ok(user.id)
            }
            Role::Operator => Err(AppError::business(
                BusinessCode::BusinessError,
                OPERATOR_USERNAME_CONFLICT,
            )),
        }
    }

    /// 从连接池取得连接；池等待超时等故障收敛为内部错误。
    fn connection(&self) -> Result<DbConnection, AppError> {
        self.pool
            .get()
            .map_err(|error| AppError::from(DbError::Pool(error.to_string())))
    }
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
    use super::AuthService;
    use crate::db::DbError;
    use crate::db::repo_users::UserRepo;
    use crate::error::{AppError, BusinessCode};
    use crate::model::Role;
    use crate::service::test_support::{cleanup, setup_database};

    #[test]
    fn should_authenticate_and_update_login_time() {
        let (dir, pool) = setup_database();
        let auth = AuthService::new(pool.clone());

        let id = auth.create_user("admin", "secret", Role::Admin).unwrap();
        let user = auth.authenticate("admin", "secret").unwrap();
        assert_eq!(user.id, id);
        assert_eq!(user.username, "admin");
        assert_eq!(user.role, Role::Admin);
        assert!(user.enabled);
        let login_time = user.login_time.clone().unwrap();
        assert!(!login_time.is_empty());

        // 登录时间已持久化到数据库。
        {
            let conn = pool.get().unwrap();
            let stored = UserRepo(&conn).find_by_id(id).unwrap().unwrap();
            assert_eq!(stored.login_time.as_deref(), Some(login_time.as_str()));
        }

        // 错误密码与用户不存在返回同一条业务错误，避免泄露账户状态。
        for (username, password) in [("admin", "wrong"), ("ghost", "secret")] {
            let error = auth.authenticate(username, password).unwrap_err();
            assert_eq!(
                error,
                AppError::business(BusinessCode::BusinessError, "用户名或密码错误")
            );
        }

        // 禁用账户同样按凭证错误处理。
        {
            let conn = pool.get().unwrap();
            UserRepo(&conn).set_enabled(id, false).unwrap();
        }
        let error = auth.authenticate("admin", "secret").unwrap_err();
        assert_eq!(
            error,
            AppError::business(BusinessCode::BusinessError, "用户名或密码错误")
        );

        drop(auth);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_reject_duplicate_username() {
        let (dir, pool) = setup_database();
        let auth = AuthService::new(pool.clone());

        auth.create_user("admin", "secret", Role::Admin).unwrap();
        let error = auth
            .create_user("admin", "other", Role::Operator)
            .unwrap_err();
        assert_eq!(
            error,
            AppError::business(BusinessCode::BusinessError, "用户名已存在")
        );

        {
            let conn = pool.get().unwrap();
            let repo = UserRepo(&conn);
            assert!(repo.exists_by_username("admin").unwrap());
            assert!(!repo.exists_by_username("other").unwrap());
            assert!(repo.find_by_id(i64::MAX).unwrap().is_none());
        }

        drop(auth);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_create_enabled_admin_when_username_absent() {
        let (dir, pool) = setup_database();
        let auth = AuthService::new(pool.clone());

        let id = auth.ensure_enabled_admin("admin", "secret").unwrap();

        let user = auth.authenticate("admin", "secret").unwrap();
        assert_eq!(user.id, id);
        assert_eq!(user.role, Role::Admin);
        assert!(user.enabled);

        drop(auth);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_repair_disabled_admin_when_ensuring_enabled_admin() {
        let (dir, pool) = setup_database();
        let auth = AuthService::new(pool.clone());
        let admin_id = auth.create_user("admin", "old-pass", Role::Admin).unwrap();
        let old_hash = {
            let conn = pool.get().unwrap();
            let repo = UserRepo(&conn);
            repo.set_enabled(admin_id, false).unwrap();
            // 固定旧审计值，验证修复会刷新审计时间与审计人。
            conn.execute(
                "UPDATE users SET updated_by = 'tester', updated_at = '2000-01-01 00:00:00' \
                 WHERE id = ?1",
                [admin_id],
            )
            .unwrap();
            repo.find_by_id(admin_id).unwrap().unwrap().password_hash
        };
        assert_eq!(
            auth.authenticate("admin", "old-pass").unwrap_err(),
            AppError::business(BusinessCode::BusinessError, "用户名或密码错误")
        );

        let repaired_id = auth.ensure_enabled_admin("admin", "new-pass").unwrap();
        assert_eq!(repaired_id, admin_id);
        {
            let conn = pool.get().unwrap();
            let stored = UserRepo(&conn).find_by_id(admin_id).unwrap().unwrap();
            assert_eq!(stored.role, Role::Admin);
            assert!(stored.enabled);
            assert_ne!(stored.password_hash, old_hash);
            let (updated_by, updated_at): (String, String) = conn
                .query_row(
                    "SELECT updated_by, updated_at FROM users WHERE id = ?1",
                    [admin_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(updated_by, "system");
            assert_ne!(updated_at, "2000-01-01 00:00:00");
        }

        let user = auth.authenticate("admin", "new-pass").unwrap();
        assert_eq!(user.id, admin_id);
        assert_eq!(user.role, Role::Admin);
        assert!(user.enabled);
        assert_eq!(
            auth.authenticate("admin", "old-pass").unwrap_err(),
            AppError::business(BusinessCode::BusinessError, "用户名或密码错误")
        );

        drop(auth);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_reject_operator_username_when_ensuring_enabled_admin() {
        let (dir, pool) = setup_database();
        let auth = AuthService::new(pool.clone());
        let operator_id = auth
            .create_user("admin", "operator-pass", Role::Operator)
            .unwrap();
        let old_hash = {
            let conn = pool.get().unwrap();
            UserRepo(&conn)
                .find_by_id(operator_id)
                .unwrap()
                .unwrap()
                .password_hash
        };

        // 无论操作员当前启用还是禁用，都不得静默提权。
        for enabled in [true, false] {
            {
                let conn = pool.get().unwrap();
                UserRepo(&conn).set_enabled(operator_id, enabled).unwrap();
            }
            let error = auth.ensure_enabled_admin("admin", "new-pass").unwrap_err();
            assert_eq!(
                error,
                AppError::business(
                    BusinessCode::BusinessError,
                    "用户名已被操作员账户占用，请更换管理员用户名"
                )
            );
            let conn = pool.get().unwrap();
            let stored = UserRepo(&conn).find_by_id(operator_id).unwrap().unwrap();
            assert_eq!(stored.role, Role::Operator);
            assert_eq!(stored.enabled, enabled);
            assert_eq!(stored.password_hash, old_hash);
        }

        drop(auth);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_keep_enabled_admin_password_when_ensuring_enabled_admin() {
        let (dir, pool) = setup_database();
        let auth = AuthService::new(pool.clone());
        let admin_id = auth
            .create_user("admin", "original-pass", Role::Admin)
            .unwrap();

        let ensured_id = auth
            .ensure_enabled_admin("admin", "different-pass")
            .unwrap();
        assert_eq!(ensured_id, admin_id);

        let user = auth.authenticate("admin", "original-pass").unwrap();
        assert_eq!(user.id, admin_id);
        assert_eq!(user.role, Role::Admin);
        assert!(user.enabled);
        assert_eq!(
            auth.authenticate("admin", "different-pass").unwrap_err(),
            AppError::business(BusinessCode::BusinessError, "用户名或密码错误")
        );

        drop(auth);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_count_enabled_admins() {
        let (dir, pool) = setup_database();
        let auth = AuthService::new(pool.clone());

        let admin_id = auth.create_user("admin-a", "secret", Role::Admin).unwrap();
        auth.create_user("admin-b", "secret", Role::Admin).unwrap();
        auth.create_user("operator", "secret", Role::Operator)
            .unwrap();

        {
            let conn = pool.get().unwrap();
            let repo = UserRepo(&conn);
            assert_eq!(repo.count_enabled_admins().unwrap(), 2);

            repo.set_enabled(admin_id, false).unwrap();
            assert_eq!(repo.count_enabled_admins().unwrap(), 1);
            // 与数据库层既有判定保持一致。
            assert!(crate::db::has_enabled_admin(&conn).unwrap());
        }

        drop(auth);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_reject_unknown_role_from_repository() {
        let (dir, pool) = setup_database();

        {
            let conn = pool.get().unwrap();
            conn.execute(
                "INSERT INTO users \
                 (username, password_hash, role, enabled, created_by, created_at, updated_by, updated_at) \
                 VALUES ('legacy', 'hash', 'ROOT', 1, 'system', '2026-12-21 08:00:00', 'system', '2026-12-21 08:00:00')",
                [],
            )
            .unwrap();
            let error = UserRepo(&conn).find_by_username("legacy").unwrap_err();
            assert_eq!(error, DbError::Sqlite("未知角色: ROOT".to_owned()));
        }

        drop(pool);
        cleanup(&dir);
    }
}
