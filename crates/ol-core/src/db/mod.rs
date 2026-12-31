//! SQLCipher 数据层：数据库名校验、打开校验、连接池、结构迁移与仓储。
//!
//! 核心逻辑：所有池连接在取得时先执行 `PRAGMA key` 解锁 SQLCipher，再启用外键、
//! 忙等待与 `synchronous=NORMAL`；打开数据库前用临时直连做一次解密校验，
//! 以区分「密钥错误/文件损坏」与普通 IO/SQLite 故障；迁移按 `schema_migrations`
//! 版本号幂等推进，版本 1 建 11 张业务表，版本 2 安装文本长度触发器，每次启动
//! 按编码补齐 6 条目标字段种子。

mod migrations;

pub mod repo_ocr_label_field;
pub mod repo_ocr_label_sup;
pub mod repo_ocr_label_sup_mtrl;
pub mod repo_ocr_label_tpl;
pub mod repo_ocr_log;
pub mod repo_printer_tpl;
pub mod repo_system_config;
pub mod repo_users;

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::Local;
use r2d2::{ManageConnection, Pool, PooledConnection};
use rusqlite::{Connection, ErrorCode};
use thiserror::Error;

use crate::error::{AppError, BusinessCode};
use crate::paging::SortSpec;
use crate::perf;

pub use migrations::run_migrations;

/// 每个新连接解锁后立即生效的 PRAGMA 序列。
const CONNECTION_PRAGMAS: &str =
    "PRAGMA foreign_keys=ON; PRAGMA busy_timeout=5000; PRAGMA synchronous=NORMAL;";

/// SQLCipher 连接池类型别名。
pub type DbPool = Pool<SqlCipherManager>;

/// 连接池借出的连接类型别名。
pub type DbConnection = PooledConnection<SqlCipherManager>;

/// 已校验的数据库名：兼容源项目既有库名（允许中文、点号与空格等），
/// 但拒绝绝对/相对路径逃逸与 Windows 非法文件名字符。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbName(String);

impl DbName {
    /// 校验并构造数据库名，非法输入返回业务错误。
    ///
    /// 形参 `candidate`：待校验的数据库名（不含扩展名）。
    ///
    /// 规则：非空；不能是 `.` 或 `..`；不能含路径分隔符、NUL、控制字符或 Windows
    /// 文件名非法字符（`<>:"|?*`）。其余字符（中文、点号、空格、任意长度）保持源项目
    /// 的宽容口径，以便打开既有 `.dbpass` 指向的库。
    pub fn parse(candidate: &str) -> Result<Self, AppError> {
        let invalid_char = |character: char| {
            matches!(
                character,
                '/' | '\\' | '\0' | '<' | '>' | ':' | '"' | '|' | '?' | '*' | '\u{7f}'
            ) || character.is_control()
        };
        let valid = !candidate.is_empty()
            && candidate != "."
            && candidate != ".."
            && !candidate.chars().any(invalid_char);
        if valid {
            Ok(Self(candidate.to_owned()))
        } else {
            Err(AppError::business(
                BusinessCode::BadRequest,
                "数据库名称格式不正确",
            ))
        }
    }

    /// 返回校验后的数据库名。
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// 在数据目录下解析数据库文件路径，形如 `{data_dir}/{db_name}.db`。
    ///
    /// 形参 `data_dir`：应用数据目录。
    pub fn db_path(&self, data_dir: &Path) -> PathBuf {
        data_dir.join(format!("{}.db", self.0))
    }
}

impl fmt::Display for DbName {
    /// 输出数据库名本身。
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// 数据层错误：区分密钥/文件损坏、IO、SQLite 与连接池四类故障。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DbError {
    /// 密钥错误或数据库文件已损坏（SQLCipher 无法解密）。
    #[error("数据库密钥错误或文件损坏")]
    WrongKeyOrCorrupt,
    /// 文件打开或读写失败。
    #[error("数据库文件访问失败：{0}")]
    Io(String),
    /// SQLite/SQLCipher 语句执行失败。
    #[error("数据库操作失败：{0}")]
    Sqlite(String),
    /// 连接池创建失败。
    #[error("数据库连接池初始化失败：{0}")]
    Pool(String),
}

impl From<DbError> for AppError {
    /// 将数据层错误收敛为内部故障，保留可识别的错误标记与中文提示。
    ///
    /// 形参 `error`：数据层错误。
    fn from(error: DbError) -> Self {
        match error {
            DbError::WrongKeyOrCorrupt => {
                Self::internal("数据库打开失败：密钥错误或文件损坏（WrongKeyOrCorrupt）")
            }
            DbError::Io(detail) => Self::internal(format!("数据库文件访问失败：{detail}")),
            DbError::Sqlite(detail) => Self::internal(format!("数据库操作失败：{detail}")),
            DbError::Pool(detail) => Self::internal(format!("数据库连接池初始化失败：{detail}")),
        }
    }
}

/// SQLCipher 连接管理器：首个连接直接复用启动校验时已解锁的连接，其余连接按需创建并解锁。
///
/// 启动期一次数据库校验即可同时作为连接池的第一个连接，避免为校验、启用 WAL 与连接池
/// 初始化重复执行 SQLCipher 密钥派生（每次约百毫秒级）；后续借出并发不足时再新建连接。
pub struct SqlCipherManager {
    /// 数据库文件路径。
    db_path: PathBuf,
    /// SQLCipher 文件密钥（口令形式）。
    key: String,
    /// 启动校验阶段已解锁并设置连接级 PRAGMA 的首个连接，供连接池首次建立时取用。
    first: Mutex<Option<Connection>>,
}

impl fmt::Debug for SqlCipherManager {
    /// 调试输出固定脱敏密钥，避免日志泄露。
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SqlCipherManager")
            .field("db_path", &self.db_path)
            .field("key", &"<redacted>")
            .finish()
    }
}

impl SqlCipherManager {
    /// 构造连接管理器。
    ///
    /// 形参 `db_path`：数据库文件路径；
    /// 形参 `key`：SQLCipher 文件密钥；
    /// 形参 `first`：已解锁的首个连接，可为 `None`。
    fn new(db_path: &Path, key: &str, first: Option<Connection>) -> Self {
        Self {
            db_path: db_path.to_path_buf(),
            key: key.to_owned(),
            first: Mutex::new(first),
        }
    }

    /// 依次执行解锁与连接级 PRAGMA。
    ///
    /// 形参 `conn`：新建的 SQLite 连接；
    /// 形参 `key`：SQLCipher 文件密钥。
    fn configure(conn: &mut Connection, key: &str) -> rusqlite::Result<()> {
        apply_key(conn, key)?;
        conn.execute_batch(CONNECTION_PRAGMAS)
    }
}

impl ManageConnection for SqlCipherManager {
    type Connection = Connection;
    type Error = rusqlite::Error;

    /// 优先交出启动校验时已解锁的连接；已被取用或后续扩容时新开连接并解锁。
    fn connect(&self) -> Result<Connection, Self::Error> {
        if let Some(conn) = self
            .first
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            return Ok(conn);
        }
        let mut conn = Connection::open(&self.db_path)?;
        Self::configure(&mut conn, &self.key)?;
        Ok(conn)
    }

    /// 与 r2d2_sqlite 默认口径一致：借出前的健康检查不额外执行查询。
    ///
    /// 形参 `_conn`：待检查连接。
    fn is_valid(&self, _conn: &mut Connection) -> Result<(), Self::Error> {
        Ok(())
    }

    /// 本地文件连接不做快速断开探测。
    ///
    /// 形参 `_conn`：待检查连接。
    fn has_broken(&self, _conn: &mut Connection) -> bool {
        false
    }
}

/// 打开数据库连接池：单连接完成解密校验、启用 WAL 后直接作为池内首个连接。
///
/// 形参 `db_path`：数据库文件路径；
/// 形参 `key`：SQLCipher 文件密钥。
pub fn open_pool(db_path: &Path, key: &str) -> Result<DbPool, DbError> {
    let _perf = perf::scope("db.open_pool");
    let conn = open_validated_connection(db_path, key)?;
    finish_pool(conn, db_path, key)
}

/// 启动期打开数据库连接池：密钥错误/损坏/无法打开时返回 `Ok(None)`，其余初始化失败照常报错。
///
/// 校验失败与 [`validate_db_open`] 失败同口径，调用方按「数据库未就绪」处理；校验通过后的
/// WAL 启用与连接池构建失败仍返回错误。
///
/// 形参 `db_path`：数据库文件路径；
/// 形参 `key`：SQLCipher 文件密钥。
pub fn open_pool_if_valid(db_path: &Path, key: &str) -> Result<Option<DbPool>, DbError> {
    let _perf = perf::scope("db.open_pool_if_valid");
    let conn = match open_validated_connection(db_path, key) {
        Ok(conn) => conn,
        Err(_) => return Ok(None),
    };
    finish_pool(conn, db_path, key).map(Some)
}

/// 打开连接并校验密钥：应用密钥、读取 `sqlite_master` 并设置连接级 PRAGMA。
///
/// 形参 `db_path`：数据库文件路径；
/// 形参 `key`：SQLCipher 文件密钥。
fn open_validated_connection(db_path: &Path, key: &str) -> Result<Connection, DbError> {
    let conn = Connection::open(db_path).map_err(classify_sqlite)?;
    apply_key(&conn, key).map_err(classify_sqlite)?;
    // 只要 sqlite_master 可读即证明密钥正确；查询结果本身无需使用。
    let _: i64 = conn
        .query_row("SELECT count(*) FROM sqlite_master", [], |row| row.get(0))
        .map_err(classify_sqlite)?;
    conn.execute_batch(CONNECTION_PRAGMAS)
        .map_err(classify_sqlite)?;
    Ok(conn)
}

/// 在已校验连接上启用 WAL 并构建连接池，首个连接直接注入连接池。
///
/// 形参 `conn`：已解锁并完成连接级 PRAGMA 的连接；
/// 形参 `db_path`：数据库文件路径；
/// 形参 `key`：SQLCipher 文件密钥。
fn finish_pool(conn: Connection, db_path: &Path, key: &str) -> Result<DbPool, DbError> {
    let _perf_wal = perf::scope("db.open_pool.enable_wal");
    let mode: String = conn
        .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
        .map_err(classify_sqlite)?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(DbError::Sqlite(format!(
            "启用 WAL 日志模式失败：journal_mode={mode}"
        )));
    }
    let _perf_build = perf::scope("db.open_pool.pool_build");
    Pool::builder()
        .max_size(8)
        .min_idle(Some(1))
        .build(SqlCipherManager::new(db_path, key, Some(conn)))
        .map_err(|error| DbError::Pool(error.to_string()))
}

/// 校验数据库可被给定密钥打开；不存在的文件会按空库创建。
///
/// 形参 `db_path`：数据库文件路径；
/// 形参 `key`：SQLCipher 文件密钥。
pub fn validate_db_open(db_path: &Path, key: &str) -> Result<(), DbError> {
    let _perf = perf::scope("db.validate_db_open");
    open_validated_connection(db_path, key).map(|_| ())
}

/// 查询是否存在启用状态的管理员账户。
///
/// 形参 `conn`：已解锁的连接。
pub fn has_enabled_admin(conn: &Connection) -> Result<bool, DbError> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM users WHERE enabled = 1 AND role = 'ADMIN')",
        [],
        |row| row.get(0),
    )
    .map_err(classify_sqlite)
}

/// 生成 `YYYY-MM-DD HH:MM:SS` 格式的本地时间文本，用作审计时间。
pub(crate) fn now_timestamp() -> String {
    Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

/// 生成白名单排序子句：排序键非法或缺失时回退默认 `updated_at DESC`，
/// 并追加主键降序以稳定同值次序。
///
/// 形参 `sort`：调用方请求的排序规则，可为 `None`；
/// 形参 `whitelist`：允许的 `(排序键, 列表达式)` 列表；
/// 形参 `default_column`：默认排序列表达式；
/// 形参 `id_column`：主键列表达式，用于追加稳定次序。
pub(crate) fn order_by_clause(
    sort: Option<&SortSpec>,
    whitelist: &[(&str, &str)],
    default_column: &str,
    id_column: &str,
) -> String {
    let resolved = sort.and_then(|spec| {
        whitelist
            .iter()
            .find(|(key, _)| *key == spec.key.as_str())
            .map(|(_, column)| (*column, spec.ascending))
    });
    match resolved {
        Some((column, ascending)) => format!(
            "{column} {}, {id_column} DESC",
            if ascending { "ASC" } else { "DESC" }
        ),
        None => format!("{default_column} DESC, {id_column} DESC"),
    }
}

/// 生成 `IN` 子句的匿名占位符列表（如 `?, ?, ?`）。
///
/// 形参 `count`：占位符数量；调用方需保证非空场景下才调用。
pub(crate) fn in_placeholders(count: usize) -> String {
    vec!["?"; count].join(", ")
}

/// 执行 `PRAGMA key`。SQLCipher 只接受字面量参数，故对单引号做双写转义。
///
/// 形参 `conn`：待解锁的连接；
/// 形参 `key`：SQLCipher 文件密钥。
fn apply_key(conn: &Connection, key: &str) -> rusqlite::Result<()> {
    conn.execute_batch(&format!("PRAGMA key = '{}';", key.replace('\'', "''")))
}

/// 将 rusqlite 错误归类为数据层错误。
///
/// 形参 `error`：rusqlite 返回的原始错误。
pub(crate) fn classify_sqlite(error: rusqlite::Error) -> DbError {
    let code = match &error {
        rusqlite::Error::SqliteFailure(failure, _) => Some(failure.code),
        _ => None,
    };
    match code {
        // SQLCipher 在密钥错误或文件头无法识别时统一返回「file is not a database」。
        Some(ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt) => DbError::WrongKeyOrCorrupt,
        Some(
            ErrorCode::CannotOpen
            | ErrorCode::SystemIoFailure
            | ErrorCode::ReadOnly
            | ErrorCode::DiskFull,
        ) => DbError::Io(error.to_string()),
        _ => DbError::Sqlite(error.to_string()),
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    //! 仓储测试共享的临时 SQLCipher 数据库夹具。

    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use rusqlite::Connection;

    use super::{CONNECTION_PRAGMAS, apply_key, run_migrations};

    /// 测试临时目录的进程内自增序号。
    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// 创建本测试独占的临时目录并返回已迁移的直连。
    ///
    /// 目录名包含进程号与自增序号，保证并行测试之间互不干扰；
    /// 返回的临时目录路径供 [`cleanup`] 清理。
    pub(crate) fn setup_connection() -> (PathBuf, Connection) {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("ol-core-repo-{}-{sequence}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("repo.db");
        let mut conn = Connection::open(&path).unwrap();
        apply_key(&conn, "repo-key").unwrap();
        conn.execute_batch(CONNECTION_PRAGMAS).unwrap();
        run_migrations(&mut conn).unwrap();
        (dir, conn)
    }

    /// 删除测试临时目录；Windows 上文件句柄可能延迟释放，因此短间隔重试。
    ///
    /// 形参 `dir`：待删除的临时目录。
    pub(crate) fn cleanup(dir: &Path) {
        for _ in 0..100 {
            if fs::remove_dir_all(dir).is_ok() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use rusqlite::{Connection, params};

    use super::migrations::TEXT_LIMITS;
    use super::{
        DbError, DbName, apply_key, has_enabled_admin, open_pool, open_pool_if_valid,
        run_migrations, validate_db_open,
    };

    /// 迁移种子与测试数据统一使用的审计时间。
    const NOW: &str = "2026-12-21 08:00:00";

    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// 创建本测试独占的临时目录。
    ///
    /// 目录名包含进程号与自增序号，保证并行测试之间互不干扰。
    fn temp_dir() -> PathBuf {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("ol-core-db-{}-{sequence}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 删除测试临时目录；Windows 上连接池后台线程可能短暂持有数据库文件句柄，
    /// 因此以短间隔重试，最迟约两秒后仍失败则让测试失败。
    ///
    /// 形参 `dir`：待删除的临时目录。
    fn remove_temp_dir(dir: &Path) {
        for _ in 0..100 {
            if fs::remove_dir_all(dir).is_ok() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        fs::remove_dir_all(dir).unwrap();
    }

    /// 打开已解锁的直连，供迁移与断言使用。
    ///
    /// 形参 `path`：数据库文件路径；
    /// 形参 `key`：SQLCipher 文件密钥。
    fn direct_connection(path: &Path, key: &str) -> Connection {
        let conn = Connection::open(path).unwrap();
        apply_key(&conn, key).unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON").unwrap();
        conn
    }

    /// 插入一条标签模板并返回自增主键。
    ///
    /// 形参 `conn`：已解锁连接；
    /// 形参 `code`：模板编码（唯一）。
    fn insert_template(conn: &Connection, code: &str) -> i64 {
        conn.execute(
            "INSERT INTO ocr_label_tpl \
             (code, name, priority, enabled, created_by, created_at, updated_by, updated_at) \
             VALUES (?1, '测试模板', 0, 1, 'tester', ?2, 'tester', ?2)",
            params![code, NOW],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    /// 插入一条模板规则并返回自增主键。
    ///
    /// 形参 `conn`：已解锁连接；
    /// 形参 `template_id`：所属模板主键；
    /// 形参 `target_field`：目标字段编码。
    fn insert_rule(conn: &Connection, template_id: i64, target_field: &str) -> i64 {
        conn.execute(
            "INSERT INTO ocr_label_tpl_rule \
             (template_id, target_field, created_by, created_at, updated_by, updated_at) \
             VALUES (?1, ?2, 'tester', ?3, 'tester', ?3)",
            params![template_id, target_field, NOW],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    #[test]
    fn should_validate_db_name() {
        let long_name = "a".repeat(100);
        for valid in [
            "optilabel",
            "a-b_1",
            "生产库 2026.v1",
            "名称（含括号）",
            long_name.as_str(),
        ] {
            assert!(DbName::parse(valid).is_ok(), "应接受合法库名：{valid:?}");
        }

        for invalid in [
            "../x", "", ".", "..", "a/b", "a\\b", "a\0b", "a:b", "a*b", "a?b", "a\nb",
        ] {
            assert!(
                DbName::parse(invalid).is_err(),
                "应拒绝非法库名：{invalid:?}"
            );
        }

        let name = DbName::parse("生产库 2026.v1").unwrap();
        let path = name.db_path(Path::new("data"));
        assert_eq!(path, PathBuf::from("data").join("生产库 2026.v1.db"));
        assert_eq!(path.parent(), Some(Path::new("data")));
        assert_eq!(
            DbName::parse("optilabel")
                .unwrap()
                .db_path(Path::new("data")),
            PathBuf::from("data").join("optilabel.db")
        );
    }

    #[test]
    fn should_reject_wrong_key_and_corrupt_file() {
        let dir = temp_dir();
        let path = dir.join("secure.db");
        validate_db_open(&path, "key-A").unwrap();
        // SQLCipher 新建库在首次写入前保持 0 字节，任何密钥都可按空库打开；
        // 先写入一页建立加密文件头，才能验证错误密钥被拒绝。
        let conn = direct_connection(&path, "key-A");
        conn.execute_batch("CREATE TABLE probe (id INTEGER);")
            .unwrap();
        drop(conn);
        validate_db_open(&path, "key-A").unwrap();
        assert_eq!(
            validate_db_open(&path, "key-B"),
            Err(DbError::WrongKeyOrCorrupt)
        );

        // 非 SQLite/SQLCipher 头的垃圾文件必须归类为密钥错误或文件损坏。
        let garbage = dir.join("garbage.db");
        fs::write(&garbage, vec![b'x'; 256]).unwrap();
        assert_eq!(
            validate_db_open(&garbage, "key-A"),
            Err(DbError::WrongKeyOrCorrupt)
        );

        remove_temp_dir(&dir);
    }

    #[test]
    fn should_hand_out_validated_connection_first_and_open_later_connections() {
        let dir = temp_dir();
        let path = dir.join("pool.db");
        let pool = open_pool(&path, "pool-key").unwrap();
        // 首个连接复用启动校验连接；并发借出第二个连接时必须能独立解锁并读取同一库。
        let mut first = pool.get().unwrap();
        let second = pool.get().unwrap();
        run_migrations(&mut first).unwrap();
        let count: i64 = second
            .query_row("SELECT count(*) FROM schema_migrations", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(count >= 1);
        drop(first);
        drop(second);
        drop(pool);

        // 启动期开库：密钥错误按未就绪返回 None，正确密钥返回可用连接池。
        assert!(
            open_pool_if_valid(&path, "wrong-key")
                .expect("错误密钥按未就绪处理")
                .is_none()
        );
        let reopened = open_pool_if_valid(&path, "pool-key")
            .expect("正确密钥应成功")
            .expect("连接池应就绪");
        let conn = reopened.get().unwrap();
        let tables: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'table'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(tables > 0);
        drop(conn);
        drop(reopened);
        remove_temp_dir(&dir);
    }

    #[test]
    fn should_apply_migrations_idempotently() {
        let dir = temp_dir();
        let path = dir.join("migrate.db");
        validate_db_open(&path, "migrate-key").unwrap();
        let mut conn = direct_connection(&path, "migrate-key");

        run_migrations(&mut conn).unwrap();
        // 第二次执行必须幂等：不重复写入种子，仅补齐缺失项。
        run_migrations(&mut conn).unwrap();

        let mut stmt = conn
            .prepare(
                "SELECT name FROM sqlite_master \
                 WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
            )
            .unwrap();
        let tables: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            tables,
            [
                "license_info",
                "ocr_label_field",
                "ocr_label_sup",
                "ocr_label_sup_mtrl",
                "ocr_label_tpl",
                "ocr_label_tpl_rule",
                "ocr_label_tpl_sup",
                "ocr_log",
                "printer_tpl",
                "schema_migrations",
                "system_config",
                "users",
            ]
            .map(str::to_owned)
            .to_vec()
        );
        drop(stmt);

        let mut stmt = conn
            .prepare("SELECT field_code, field_name FROM ocr_label_field ORDER BY id")
            .unwrap();
        let seeds: Vec<(String, String)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            seeds,
            [
                ("lotno", "批号"),
                ("mf_date", "生产日期"),
                ("qty", "数量"),
                ("sup_mtrl_code", "供应商物料编码"),
                ("dc", "日期码"),
                ("sku_code", "SKU编码"),
            ]
            .map(|(code, name)| (code.to_owned(), name.to_owned()))
            .to_vec()
        );
        drop(stmt);

        let applied: i64 = conn
            .query_row("SELECT COUNT(*) FROM schema_migrations", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(applied, 2);

        drop(conn);
        remove_temp_dir(&dir);
    }

    #[test]
    fn should_reject_text_over_spec_length() {
        let dir = temp_dir();
        let path = dir.join("optilabel.db");
        let mut conn = direct_connection(&path, "file-pass");
        run_migrations(&mut conn).unwrap();

        let too_long = "x".repeat(51);
        let insert = conn.execute(
            "INSERT INTO users (username, password_hash, role, enabled, created_by, created_at, updated_by, updated_at) \
             VALUES (?1, 'hash', 'OPERATOR', 1, 'system', '2026-01-01 00:00:00', 'system', '2026-01-01 00:00:00')",
            params![too_long],
        );
        assert!(insert.is_err());
        assert!(
            insert
                .unwrap_err()
                .to_string()
                .contains("TEXT_TOO_LONG:users.username")
        );

        // 恰好 50 字符允许。
        conn.execute(
            "INSERT INTO users (username, password_hash, role, enabled, created_by, created_at, updated_by, updated_at) \
             VALUES (?1, 'hash', 'OPERATOR', 1, 'system', '2026-01-01 00:00:00', 'system', '2026-01-01 00:00:00')",
            params!["y".repeat(50)],
        )
        .unwrap();

        drop(conn);
        remove_temp_dir(&dir);
    }

    #[test]
    fn should_register_all_text_limit_triggers() {
        let dir = temp_dir();
        let mut conn = direct_connection(&dir.join("optilabel.db"), "file-pass");
        run_migrations(&mut conn).unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger' AND name LIKE 'trg_text_len_%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, (TEXT_LIMITS.len() * 2) as i64);
        drop(conn);
        remove_temp_dir(&dir);
    }

    #[test]
    fn should_upgrade_v1_database_to_v2_without_touching_existing_overlong_row() {
        let dir = temp_dir();
        let path = dir.join("upgrade.db");
        let mut conn = direct_connection(&path, "upgrade-key");
        // 构造仅应用版本 1 的既有库，并写入一条超出 50 字符上限的历史用户名。
        conn.execute_batch(
            "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL);",
        )
        .unwrap();
        conn.execute_batch(super::migrations::MIGRATION_V1).unwrap();
        conn.execute(
            "INSERT INTO schema_migrations (version, applied_at) VALUES (1, ?1)",
            params![NOW],
        )
        .unwrap();
        let legacy_username = "z".repeat(51);
        conn.execute(
            "INSERT INTO users (username, password_hash, role, enabled, created_by, created_at, updated_by, updated_at) \
             VALUES (?1, 'hash', 'OPERATOR', 1, 'system', ?2, 'system', ?2)",
            params![legacy_username, NOW],
        )
        .unwrap();

        run_migrations(&mut conn).unwrap();

        let mut stmt = conn
            .prepare("SELECT version FROM schema_migrations ORDER BY version")
            .unwrap();
        let versions: Vec<i64> = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(versions, vec![1, 2]);
        drop(stmt);

        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger' AND name LIKE 'trg_text_len_%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, (TEXT_LIMITS.len() * 2) as i64);

        // 既有超长行在迁移期间不被扫描或改写。
        let preserved: String = conn
            .query_row("SELECT username FROM users", [], |row| row.get(0))
            .unwrap();
        assert_eq!(preserved, legacy_username);

        // 升级后新的超长写入被触发器拒绝。
        let insert = conn.execute(
            "INSERT INTO users (username, password_hash, role, enabled, created_by, created_at, updated_by, updated_at) \
             VALUES (?1, 'hash', 'OPERATOR', 1, 'system', ?2, 'system', ?2)",
            params!["w".repeat(51), NOW],
        );
        assert!(insert.is_err());
        assert!(
            insert
                .unwrap_err()
                .to_string()
                .contains("TEXT_TOO_LONG:users.username")
        );

        drop(conn);
        remove_temp_dir(&dir);
    }

    #[test]
    fn should_restore_deleted_builtin_field_without_overwriting_custom_edits() {
        let dir = temp_dir();
        let path = dir.join("optilabel.db");
        let mut conn = direct_connection(&path, "file-pass");
        run_migrations(&mut conn).unwrap();

        conn.execute(
            "UPDATE ocr_label_field SET field_name = '自定义批号' WHERE field_code = 'qty'",
            [],
        )
        .unwrap();
        conn.execute("DELETE FROM ocr_label_field WHERE field_code = 'lotno'", [])
            .unwrap();

        // 第二次启动：删除的内置字段恢复，用户改过的字段不被覆盖。
        run_migrations(&mut conn).unwrap();
        let lotno: String = conn
            .query_row(
                "SELECT field_name FROM ocr_label_field WHERE field_code = 'lotno'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let qty: String = conn
            .query_row(
                "SELECT field_name FROM ocr_label_field WHERE field_code = 'qty'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(lotno, "批号");
        assert_eq!(qty, "自定义批号");

        drop(conn);
        remove_temp_dir(&dir);
    }

    #[test]
    fn should_enforce_foreign_keys_and_cascade() {
        let dir = temp_dir();
        let path = dir.join("foreign-keys.db");
        let pool = open_pool(&path, "fk-key").unwrap();
        let mut conn = pool.get().unwrap();
        run_migrations(&mut conn).unwrap();

        let foreign_keys: i64 = conn
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .unwrap();
        assert_eq!(foreign_keys, 1);

        let template_id = insert_template(&conn, "TPL-FK");
        insert_rule(&conn, template_id, "lotno");
        conn.execute(
            "INSERT INTO ocr_label_sup \
             (code, name, created_by, created_at, updated_by, updated_at) \
             VALUES ('SUP-FK', '测试供应商', 'tester', ?1, 'tester', ?1)",
            [NOW],
        )
        .unwrap();
        let sup_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO ocr_label_tpl_sup \
             (template_id, sup_id, created_by, created_at, updated_by, updated_at) \
             VALUES (?1, ?2, 'tester', ?3, 'tester', ?3)",
            params![template_id, sup_id, NOW],
        )
        .unwrap();

        conn.execute("DELETE FROM ocr_label_tpl WHERE id = ?1", [template_id])
            .unwrap();

        let rules: i64 = conn
            .query_row("SELECT COUNT(*) FROM ocr_label_tpl_rule", [], |row| {
                row.get(0)
            })
            .unwrap();
        let links: i64 = conn
            .query_row("SELECT COUNT(*) FROM ocr_label_tpl_sup", [], |row| {
                row.get(0)
            })
            .unwrap();
        let sups: i64 = conn
            .query_row("SELECT COUNT(*) FROM ocr_label_sup", [], |row| row.get(0))
            .unwrap();
        assert_eq!((rules, links, sups), (0, 0, 1));

        drop(conn);
        drop(pool);
        remove_temp_dir(&dir);
    }

    #[test]
    fn should_autoincrement_ids() {
        let dir = temp_dir();
        let path = dir.join("autoincrement.db");
        let pool = open_pool(&path, "inc-key").unwrap();
        let mut conn = pool.get().unwrap();
        run_migrations(&mut conn).unwrap();

        let template_id = insert_template(&conn, "TPL-INC");
        let first = insert_rule(&conn, template_id, "lotno");
        conn.execute("DELETE FROM ocr_label_tpl_rule WHERE id = ?1", [first])
            .unwrap();
        let second = insert_rule(&conn, template_id, "lotno");
        assert!(
            second > first,
            "AUTOINCREMENT 必须保证 id 不复用：{second} <= {first}"
        );

        drop(conn);
        drop(pool);
        remove_temp_dir(&dir);
    }

    #[test]
    fn should_detect_enabled_admin() {
        let dir = temp_dir();
        let path = dir.join("admin.db");
        let pool = open_pool(&path, "admin-key").unwrap();
        let mut conn = pool.get().unwrap();
        run_migrations(&mut conn).unwrap();

        assert!(!has_enabled_admin(&conn).unwrap());
        conn.execute(
            "INSERT INTO users \
             (username, password_hash, role, enabled, created_by, created_at, updated_by, updated_at) \
             VALUES ('admin', 'hash', 'ADMIN', 1, 'system', ?1, 'system', ?1)",
            [NOW],
        )
        .unwrap();
        assert!(has_enabled_admin(&conn).unwrap());

        // 禁用后不再视为可用管理员。
        conn.execute("UPDATE users SET enabled = 0", []).unwrap();
        assert!(!has_enabled_admin(&conn).unwrap());

        drop(conn);
        drop(pool);
        remove_temp_dir(&dir);
    }
}
