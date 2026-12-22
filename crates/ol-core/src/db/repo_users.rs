//! 用户仓储：按用户名/主键/角色查询、分页、创建、资料更新、密码重置、
//! 登录时间与启用状态更新、批量删除与启用管理员计数。
//!
//! 核心逻辑：所有方法借用已解锁的 SQLCipher 连接执行 SQL；读取时把
//! `role` 文本经 [`Role::parse`] 容错解析，未知角色返回 [`DbError::Sqlite`]
//! 而不是崩溃；旧写入方法审计人固定为 `system`，新增写入方法使用传入的 `actor`；
//! 审计时间统一为 `YYYY-MM-DD HH:MM:SS` 本地时间。

use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};

use super::{DbError, classify_sqlite, in_placeholders, now_timestamp, order_by_clause};
use crate::model::{Role, User};
use crate::paging::{PageQuery, PageResult, effective_page_size};

/// 用户表查询列清单（含新增备注与创建/更新审计人）。
const USER_COLUMNS: &str = "id, username, password_hash, role, enabled, login_time, remark, \
                            created_by, created_at, updated_by, updated_at";

/// 用户分页排序白名单：排序键到列表达式。
const USER_SORT_COLUMNS: &[(&str, &str)] = &[
    ("username", "username"),
    ("role", "role"),
    ("enabled", "enabled"),
    ("remark", "remark"),
    ("created_by", "created_by"),
    ("created_at", "created_at"),
    ("updated_by", "updated_by"),
    ("updated_at", "updated_at"),
];

/// 用户表仓储，借用已解锁的数据库连接。
pub struct UserRepo<'a>(pub &'a Connection);

impl UserRepo<'_> {
    /// 按用户名查询用户；不存在时返回 `None`。
    ///
    /// 形参 `username`：登录用户名（精确匹配）。
    pub fn find_by_username(&self, username: &str) -> Result<Option<User>, DbError> {
        let sql = format!("SELECT {USER_COLUMNS} FROM users WHERE username = ?1");
        self.0
            .query_row(&sql, [username], read_raw_user)
            .optional()
            .map_err(classify_sqlite)?
            .map(into_user)
            .transpose()
    }

    /// 按主键查询用户；不存在时返回 `None`。
    ///
    /// 形参 `id`：用户主键。
    pub fn find_by_id(&self, id: i64) -> Result<Option<User>, DbError> {
        let sql = format!("SELECT {USER_COLUMNS} FROM users WHERE id = ?1");
        self.0
            .query_row(&sql, [id], read_raw_user)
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

    /// 分页查询用户；忽略 `filters`，按白名单排序，非法键回退 `updated_at DESC, id DESC`。
    ///
    /// 形参 `query`：分页、排序与筛选参数。
    pub fn page(&self, query: &PageQuery) -> Result<PageResult<User>, DbError> {
        let page_size = effective_page_size(query.page_size);
        let offset = i64::from(query.page_index) * i64::from(page_size);
        let total: i64 = self
            .0
            .query_row("SELECT COUNT(*) FROM users", [], |row| row.get(0))
            .map_err(classify_sqlite)?;
        let order = order_by_clause(query.sort.as_ref(), USER_SORT_COLUMNS, "updated_at", "id");
        let sql = format!("SELECT {USER_COLUMNS} FROM users ORDER BY {order} LIMIT ?1 OFFSET ?2");
        let mut stmt = self.0.prepare(&sql).map_err(classify_sqlite)?;
        let rows = stmt
            .query_map(params![i64::from(page_size), offset], read_raw_user)
            .map_err(classify_sqlite)?;
        let mut users = Vec::new();
        for row in rows {
            let raw = row.map_err(classify_sqlite)?;
            users.push(into_user(raw)?);
        }
        Ok(PageResult::from_content(
            users,
            total,
            query.page_index,
            page_size,
        ))
    }

    /// 创建带备注的用户并返回自增主键；账户默认启用，审计人使用 `actor`。
    ///
    /// 形参 `username`：登录用户名；
    /// 形参 `password_hash`：BCrypt 密码哈希；
    /// 形参 `role`：用户角色；
    /// 形参 `remark`：备注；
    /// 形参 `actor`：当前操作人。
    pub fn insert_with_remark(
        &self,
        username: &str,
        password_hash: &str,
        role: Role,
        remark: Option<&str>,
        actor: &str,
    ) -> Result<i64, DbError> {
        let now = now_timestamp();
        self.0
            .execute(
                "INSERT INTO users \
                 (username, password_hash, role, enabled, remark, created_by, created_at, \
                  updated_by, updated_at) \
                 VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6, ?5, ?6)",
                params![username, password_hash, role.as_str(), remark, actor, now],
            )
            .map_err(classify_sqlite)?;
        Ok(self.0.last_insert_rowid())
    }

    /// 更新用户资料（用户名、可选密码哈希、启用状态、备注）并刷新更新审计列。
    ///
    /// `password_hash` 为 `None` 时保留原密码哈希；创建审计列保持不变。
    ///
    /// 形参 `id`：用户主键；
    /// 形参 `username`：新登录用户名；
    /// 形参 `password_hash`：新密码哈希，`None` 表示不改密码；
    /// 形参 `enabled`：是否启用；
    /// 形参 `remark`：备注，`None` 写入空值；
    /// 形参 `actor`：当前操作人。
    pub fn update_profile(
        &self,
        id: i64,
        username: &str,
        password_hash: Option<&str>,
        enabled: bool,
        remark: Option<&str>,
        actor: &str,
    ) -> Result<(), DbError> {
        let now = now_timestamp();
        self.0
            .execute(
                "UPDATE users SET username = ?1, \
                 password_hash = COALESCE(?2, password_hash), enabled = ?3, remark = ?4, \
                 updated_by = ?5, updated_at = ?6 WHERE id = ?7",
                params![username, password_hash, enabled, remark, actor, now, id],
            )
            .map_err(classify_sqlite)?;
        Ok(())
    }

    /// 按主键批量删除用户；空集合返回 0。
    ///
    /// 形参 `ids`：待删除的用户主键列表。
    pub fn delete_by_ids(&self, ids: &[i64]) -> Result<usize, DbError> {
        if ids.is_empty() {
            return Ok(0);
        }
        let placeholders = in_placeholders(ids.len());
        let sql = format!("DELETE FROM users WHERE id IN ({placeholders})");
        self.0
            .execute(&sql, params_from_iter(ids.iter()))
            .map_err(classify_sqlite)
    }

    /// 按角色查询用户，按主键升序。
    ///
    /// 形参 `role`：目标角色。
    pub fn find_by_role(&self, role: Role) -> Result<Vec<User>, DbError> {
        let sql = format!("SELECT {USER_COLUMNS} FROM users WHERE role = ?1 ORDER BY id ASC");
        let mut stmt = self.0.prepare(&sql).map_err(classify_sqlite)?;
        let rows = stmt
            .query_map([role.as_str()], read_raw_user)
            .map_err(classify_sqlite)?;
        let mut users = Vec::new();
        for row in rows {
            let raw = row.map_err(classify_sqlite)?;
            users.push(into_user(raw)?);
        }
        Ok(users)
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
    /// 备注。
    remark: Option<String>,
    /// 创建人。
    created_by: String,
    /// 创建时间。
    created_at: String,
    /// 更新人。
    updated_by: String,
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
        remark: row.get(6)?,
        created_by: row.get(7)?,
        created_at: row.get(8)?,
        updated_by: row.get(9)?,
        updated_at: row.get(10)?,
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
        remark: raw.remark,
        created_by: raw.created_by,
        updated_by: raw.updated_by,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::db::test_support::{cleanup, setup_connection};
    use crate::model::Role;
    use crate::paging::{PageQuery, SortSpec};

    use super::UserRepo;

    #[test]
    fn should_page_users_with_new_audit_fields() {
        let (dir, conn) = setup_connection();
        let repo = UserRepo(&conn);
        assert_eq!(repo.delete_by_ids(&[]).unwrap(), 0);

        let alice_id = repo
            .insert_with_remark("alice", "hash-a", Role::Admin, Some("r1"), "bob")
            .unwrap();
        let bob_id = repo
            .insert_with_remark("bob", "hash-b", Role::Operator, None, "system")
            .unwrap();
        let carol_id = repo
            .insert_with_remark("carol", "hash-c", Role::Operator, Some("a-remark"), "alice")
            .unwrap();

        let alice = repo.find_by_id(alice_id).unwrap().unwrap();
        assert_eq!(alice.remark.as_deref(), Some("r1"));
        assert_eq!(alice.created_by, "bob");
        assert_eq!(alice.updated_by, "bob");
        assert!(alice.enabled);
        assert_eq!(alice.password_hash, "hash-a");
        assert_eq!(repo.find_by_username("alice").unwrap().unwrap(), alice);

        // 固定 updated_at 以验证默认排序与同值主键降序。
        conn.execute(
            "UPDATE users SET updated_at = '2026-01-02 00:00:00' WHERE id = ?1",
            [alice_id],
        )
        .unwrap();
        conn.execute(
            "UPDATE users SET updated_at = '2026-01-03 00:00:00' WHERE id IN (?1, ?2)",
            [bob_id, carol_id],
        )
        .unwrap();

        let page = repo.page(&PageQuery::default()).unwrap();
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
        let carol = &page.content[0];
        assert_eq!(carol.remark.as_deref(), Some("a-remark"));
        assert_eq!(carol.created_by, "alice");
        assert_eq!(carol.updated_by, "alice");

        let sorted = repo
            .page(&PageQuery::new(
                0,
                20,
                Some(SortSpec {
                    key: "remark".to_owned(),
                    ascending: true,
                }),
                BTreeMap::from([("keyword".to_owned(), "ignored".to_owned())]),
            ))
            .unwrap();
        let usernames: Vec<&str> = sorted
            .content
            .iter()
            .map(|user| user.username.as_str())
            .collect();
        assert_eq!(usernames, ["bob", "carol", "alice"]);

        // update_profile：password_hash=None 保留原哈希；created_at/created_by 保留。
        let original_created_at = alice.created_at.clone();
        repo.update_profile(alice_id, "alice2", None, false, Some("new remark"), "carol")
            .unwrap();
        let updated = repo.find_by_id(alice_id).unwrap().unwrap();
        assert_eq!(updated.username, "alice2");
        assert_eq!(updated.password_hash, "hash-a");
        assert!(!updated.enabled);
        assert_eq!(updated.remark.as_deref(), Some("new remark"));
        assert_eq!(updated.created_by, "bob");
        assert_eq!(updated.created_at, original_created_at);
        assert_eq!(updated.updated_by, "carol");
        assert_ne!(updated.updated_at, "2026-01-02 00:00:00");

        repo.update_profile(alice_id, "alice2", Some("hash-new"), true, None, "system")
            .unwrap();
        let updated = repo.find_by_id(alice_id).unwrap().unwrap();
        assert_eq!(updated.password_hash, "hash-new");
        assert!(updated.enabled);
        assert!(updated.remark.is_none());
        assert_eq!(updated.created_by, "bob");
        assert_eq!(updated.created_at, original_created_at);

        let operators = repo.find_by_role(Role::Operator).unwrap();
        let names: Vec<&str> = operators
            .iter()
            .map(|user| user.username.as_str())
            .collect();
        assert_eq!(names, ["bob", "carol"]);
        assert!(
            repo.find_by_role(Role::Admin)
                .unwrap()
                .iter()
                .any(|user| user.id == alice_id)
        );

        let legacy_id = repo.insert("legacy", "hash-l", Role::Operator).unwrap();
        let legacy = repo.find_by_id(legacy_id).unwrap().unwrap();
        assert_eq!(legacy.created_by, "system");
        assert_eq!(legacy.updated_by, "system");
        assert!(legacy.remark.is_none());
        assert!(legacy.enabled);

        assert_eq!(repo.delete_by_ids(&[alice_id]).unwrap(), 1);
        assert!(repo.find_by_id(alice_id).unwrap().is_none());
        assert_eq!(repo.delete_by_ids(&[alice_id]).unwrap(), 0);
        assert_eq!(repo.delete_by_ids(&[]).unwrap(), 0);

        drop(conn);
        cleanup(&dir);
    }
}
