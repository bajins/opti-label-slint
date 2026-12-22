//! 用户仓储：按用户名/主键查询、创建、密码重置、登录时间与启用状态更新、启用管理员计数。
//!
//! 核心逻辑：所有方法借用已解锁的 SQLCipher 连接执行单条 SQL；读取时把
//! `role` 文本经 [`Role::parse`] 容错解析，未知角色返回 [`DbError::Sqlite`]
//! 而不是崩溃；写入审计人固定为 `system`，审计时间统一为
//! `YYYY-MM-DD HH:MM:SS` 本地时间。

use rusqlite::{Connection, OptionalExtension, Row, params};

use super::{DbError, classify_sqlite, now_timestamp};
use crate::model::{Role, User};

/// 用户表仓储，借用已解锁的数据库连接。
pub struct UserRepo<'a>(pub &'a Connection);

impl UserRepo<'_> {
    /// 按用户名查询用户；不存在时返回 `None`。
    ///
    /// 形参 `username`：登录用户名（精确匹配）。
    pub fn find_by_username(&self, username: &str) -> Result<Option<User>, DbError> {
        self.0
            .query_row(
                "SELECT id, username, password_hash, role, enabled, login_time, created_at, updated_at \
                 FROM users WHERE username = ?1",
                [username],
                read_raw_user,
            )
            .optional()
            .map_err(classify_sqlite)?
            .map(into_user)
            .transpose()
    }

    /// 按主键查询用户；不存在时返回 `None`。
    ///
    /// 形参 `id`：用户主键。
    pub fn find_by_id(&self, id: i64) -> Result<Option<User>, DbError> {
        self.0
            .query_row(
                "SELECT id, username, password_hash, role, enabled, login_time, created_at, updated_at \
                 FROM users WHERE id = ?1",
                [id],
                read_raw_user,
            )
            .optional()
            .map_err(classify_sqlite)?
            .map(into_user)
            .transpose()
    }

    /// 判断用户名是否已存在。
    ///
    /// 形参 `username`：登录用户名（精确匹配）。
    pub fn exists_by_username(&self, username: &str) -> Result<bool, DbError> {
        self.0
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM users WHERE username = ?1)",
                [username],
                |row| row.get(0),
            )
            .map_err(classify_sqlite)
    }

    /// 创建用户并返回自增主键；账户默认启用，审计人为 `system`。
    ///
    /// 形参 `username`：登录用户名；
    /// 形参 `password_hash`：BCrypt 密码哈希；
    /// 形参 `role`：用户角色。
    pub fn insert(&self, username: &str, password_hash: &str, role: Role) -> Result<i64, DbError> {
        let now = now_timestamp();
        self.0
            .execute(
                "INSERT INTO users \
                 (username, password_hash, role, enabled, created_by, created_at, updated_by, updated_at) \
                 VALUES (?1, ?2, ?3, 1, 'system', ?4, 'system', ?4)",
                params![username, password_hash, role.as_str(), now],
            )
            .map_err(classify_sqlite)?;
        Ok(self.0.last_insert_rowid())
    }

    /// 重置密码哈希并启用用户，同时刷新审计人与审计时间。
    ///
    /// 形参 `id`：用户主键；
    /// 形参 `password_hash`：新的 BCrypt 密码哈希。
    pub fn reset_password_and_enable(&self, id: i64, password_hash: &str) -> Result<(), DbError> {
        let now = now_timestamp();
        self.0
            .execute(
                "UPDATE users SET password_hash = ?1, enabled = 1, updated_by = 'system', updated_at = ?2 \
                 WHERE id = ?3",
                params![password_hash, now, id],
            )
            .map_err(classify_sqlite)?;
        Ok(())
    }

    /// 记录登录时间，并同步刷新审计列。
    ///
    /// 形参 `id`：用户主键；
    /// 形参 `now`：登录时间文本（`YYYY-MM-DD HH:MM:SS`）。
    pub fn update_login_time(&self, id: i64, now: &str) -> Result<(), DbError> {
        self.0
            .execute(
                "UPDATE users SET login_time = ?1, updated_by = 'system', updated_at = ?1 \
                 WHERE id = ?2",
                params![now, id],
            )
            .map_err(classify_sqlite)?;
        Ok(())
    }

    /// 启用或禁用用户，并刷新审计时间。
    ///
    /// 形参 `id`：用户主键；
    /// 形参 `enabled`：`true` 启用、`false` 禁用。
    pub fn set_enabled(&self, id: i64, enabled: bool) -> Result<(), DbError> {
        let now = now_timestamp();
        self.0
            .execute(
                "UPDATE users SET enabled = ?1, updated_by = 'system', updated_at = ?2 \
                 WHERE id = ?3",
                params![enabled, now, id],
            )
            .map_err(classify_sqlite)?;
        Ok(())
    }

    /// 统计启用状态的管理员数量。
    pub fn count_enabled_admins(&self) -> Result<i64, DbError> {
        self.0
            .query_row(
                "SELECT COUNT(*) FROM users WHERE enabled = 1 AND role = 'ADMIN'",
                [],
                |row| row.get(0),
            )
            .map_err(classify_sqlite)
    }
}

/// 用户表原始行：`role` 保留文本、`enabled` 保留整数，便于在查询闭包外做容错转换。
struct RawUser {
    /// 自增主键。
    id: i64,
    /// 登录用户名。
    username: String,
    /// BCrypt 密码哈希。
    password_hash: String,
    /// 角色存储文本。
    role: String,
    /// 启用标记（1=启用）。
    enabled: i64,
    /// 最近登录时间。
    login_time: Option<String>,
    /// 创建时间。
    created_at: String,
    /// 更新时间。
    updated_at: String,
}

/// 将查询行映射为原始用户行。
///
/// 形参 `row`：rusqlite 查询结果行。
fn read_raw_user(row: &Row<'_>) -> rusqlite::Result<RawUser> {
    Ok(RawUser {
        id: row.get(0)?,
        username: row.get(1)?,
        password_hash: row.get(2)?,
        role: row.get(3)?,
        enabled: row.get(4)?,
        login_time: row.get(5)?,
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
    })
}

/// 将原始行转换为领域用户；未知角色转为数据层错误。
///
/// 形参 `raw`：数据库查询得到的原始用户行。
fn into_user(raw: RawUser) -> Result<User, DbError> {
    let role =
        Role::parse(&raw.role).ok_or_else(|| DbError::Sqlite(format!("未知角色: {}", raw.role)))?;
    Ok(User {
        id: raw.id,
        username: raw.username,
        password_hash: raw.password_hash,
        role,
        enabled: raw.enabled != 0,
        login_time: raw.login_time,
        created_at: raw.created_at,
        updated_at: raw.updated_at,
    })
}
