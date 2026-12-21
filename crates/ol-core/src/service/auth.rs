//! 认证服务：BCrypt 凭证校验、登录时间记录与用户创建。
//!
//! 核心逻辑：认证对「用户不存在、账户禁用、密码不匹配」三类失败统一返回
//! 「用户名或密码错误」，避免泄露账户状态；成功后在数据库写入登录时间与审计
//! 时间，并把同一时间回填到返回的用户对象。密码哈希使用 BCrypt 默认代价。

use bcrypt::{DEFAULT_COST, hash, verify};
use r2d2::{Pool, PooledConnection};
use r2d2_sqlite::SqliteConnectionManager;

use crate::db::DbError;
use crate::db::now_timestamp;
use crate::db::repo_users::UserRepo;
use crate::error::{AppError, BusinessCode};
use crate::model::{Role, User};

/// 认证失败统一提示，覆盖用户不存在、账户禁用与密码不匹配。
const INVALID_CREDENTIALS: &str = "用户名或密码错误";

/// 创建用户时的重名提示。
const DUPLICATE_USERNAME: &str = "用户名已存在";

/// 认证服务，借连接池按需取得数据库连接。
pub struct AuthService {
    /// SQLCipher 连接池。
    pool: Pool<SqliteConnectionManager>,
}

impl AuthService {
    /// 创建认证服务。
    ///
    /// 形参 `pool`：已迁移的 SQLCipher 连接池。
    pub fn new(pool: Pool<SqliteConnectionManager>) -> Self {
        Self { pool }
    }

    /// 校验用户名与密码；成功后记录登录时间并返回用户。
    ///
    /// 形参 `username`：登录用户名；
    /// 形参 `password`：明文密码。
    pub fn authenticate(&self, username: &str, password: &str) -> Result<User, AppError> {
        let conn = self.connection()?;
        let repo = UserRepo(&conn);
        let Some(mut user) = repo.find_by_username(username)? else {
            return Err(AppError::business(
                BusinessCode::BusinessError,
                INVALID_CREDENTIALS,
            ));
        };
        // 禁用账户与密码错误返回同一提示，避免暴露账户状态。
        if !user.enabled || !matches!(verify(password, &user.password_hash), Ok(true)) {
            return Err(AppError::business(
                BusinessCode::BusinessError,
                INVALID_CREDENTIALS,
            ));
        }
        let now = now_timestamp();
        repo.update_login_time(user.id, &now)?;
        user.login_time = Some(now.clone());
        user.updated_at = now;
        Ok(user)
    }

    /// 创建用户并返回主键；密码以 BCrypt 默认代价哈希后存储。
    ///
    /// 形参 `username`：登录用户名，需全局唯一；
    /// 形参 `password`：明文密码；
    /// 形参 `role`：用户角色。
    pub fn create_user(&self, username: &str, password: &str, role: Role) -> Result<i64, AppError> {
        let conn = self.connection()?;
        let repo = UserRepo(&conn);
        if repo.exists_by_username(username)? {
            return Err(AppError::business(
                BusinessCode::BusinessError,
                DUPLICATE_USERNAME,
            ));
        }
        let password_hash = hash(password, DEFAULT_COST)
            .map_err(|error| AppError::internal(format!("密码哈希计算失败：{error}")))?;
        Ok(repo.insert(username, &password_hash, role)?)
    }

    /// 从连接池取得连接；池等待超时等故障收敛为内部错误。
    fn connection(&self) -> Result<PooledConnection<SqliteConnectionManager>, AppError> {
        self.pool
            .get()
            .map_err(|error| AppError::from(DbError::Pool(error.to_string())))
    }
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
