//! 面板取数服务：按数据源类型从 SQLite/MySQL/PostgreSQL、Excel 或 JSON URL 读取数据行。
//!
//! 核心逻辑：对齐源 `DatasetFetchService`——统一产出 `serde_json::Map` 行（键为列名/属性名），
//! 取数完成后按声明顺序对每行求计算字段并写回。安全与资源约束：
//! SQL 仅允许单条 SELECT/WITH、一律绑定 `:name` 命名参数、最多 [`MAX_ROWS`] 行、10s 查询超时；
//! JSON URL 仅允许 http/https（拒绝 file: 等本地协议）；Excel/JSON 单次最多 [`MAX_ROWS`] 行，
//! 跳过 Excel 全空行。所有可预期失败返回中文提示（`Err(String)`），不 panic。
//!
//! 设计意图：`DatasetFetcher` 让打印弹窗/预览/测试可替换取数实现；默认实现按数据源类型分派，
//! 并把 HTTP 与 SQL 超时做成可注入的测试缝（生产恒为 10s），避免测试等待真实超时。

use std::collections::HashMap;
use std::io::{Read, Seek};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use calamine::{
    Data, Error as CalamineError, ExcelDateTime, Range, Reader, Sheets, StyleRange,
    open_workbook_auto,
};
use futures_util::TryStreamExt;
use ol_core::javacompat::floatdec::java_double_to_string;
use ol_core::javacompat::str::{java_is_blank, java_trim};
use ol_core::print::model::{PanelDataSource, PanelDataset, PanelField};
use reqwest::Url;
use reqwest::blocking::Client;
use reqwest::redirect::Policy;
use rusqlite::types::ValueRef;
use rusqlite::{Connection as SqliteConnection, Error as RusqliteError, params_from_iter};
use serde_json::{Map, Number, Value};
use sqlx::mysql::{MySqlConnectOptions, MySqlConnection, MySqlRow};
use sqlx::postgres::{PgConnectOptions, PgConnection, PgRow};
use sqlx::{AssertSqlSafe, Column, Connection, Row, TypeInfo, query};
use tokio::runtime::Builder;
use tokio::time::timeout as tokio_timeout;

use super::calc_field::apply_calc_fields;
use super::password::deobfuscate;

/// 单次取数最大行数（内存保护上限）。
pub const MAX_ROWS: usize = 1000;
/// 连接/查询/请求超时（秒）。
pub const TIMEOUT_SECONDS: u64 = 10;
/// 测试连接时的数据库有效性校验超时（秒）。
pub const VALID_TIMEOUT_SECONDS: u64 = 3;
/// SQLite 等待写锁的忙超时（与 sqlite-jdbc 默认 3000ms 对齐）。
const SQLITE_BUSY_TIMEOUT: Duration = Duration::from_millis(3000);
/// SQLite 进度回调的虚拟机指令间隔（约每 1 万条指令检查一次截止时间）。
const SQLITE_PROGRESS_OPS: i32 = 10_000;

/// 数据源取数接口。
///
/// 形参 `source`：数据源配置（类型与连接信息）；
/// 形参 `dataset`：数据集（SQL/工作表/jpath 与字段定义）；
/// 形参 `params`：查询参数名到值的映射（SQL 命名参数绑定用）；
/// 形参 `fields`：普通字段定义（源取数不做类型转换，保留连接参数以对齐接口约定）；
/// 形参 `calc_fields`：计算字段（按声明顺序逐行求值写回）。
pub trait DatasetFetcher: Send + Sync {
    /// 按数据源类型取数并合并计算字段。
    ///
    /// 实现为阻塞调用：JSON/MySQL/PostgreSQL 在专用线程创建 HTTP 客户端或临时运行时，
    /// SQLite/Excel 直接阻塞；应在 UI 后台线程或线程池调用，不要在 tokio 异步任务中同步等待。
    fn fetch(
        &self,
        source: &PanelDataSource,
        dataset: &PanelDataset,
        params: &HashMap<String, String>,
        fields: &[PanelField],
        calc_fields: &[PanelField],
    ) -> Result<Vec<Map<String, Value>>, String>;
}

/// 默认取数实现：SQLite/MySQL/PostgreSQL、Excel、JSON URL。
#[derive(Debug, Clone)]
pub struct DefaultDatasetFetcher {
    /// HTTP 请求超时（生产 10s）。
    http_timeout: Duration,
    /// SQL 连接/查询超时（生产 10s）。
    sql_timeout: Duration,
}

impl Default for DefaultDatasetFetcher {
    fn default() -> Self {
        Self {
            http_timeout: Duration::from_secs(TIMEOUT_SECONDS),
            sql_timeout: Duration::from_secs(TIMEOUT_SECONDS),
        }
    }
}

impl DefaultDatasetFetcher {
    /// 以默认超时（10s）创建取数器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 以自定义超时创建取数器（测试缝；生产不应使用）。
    ///
    /// 形参 `http_timeout`：JSON 请求超时；
    /// 形参 `sql_timeout`：SQL 连接与查询超时。
    pub fn with_timeouts(http_timeout: Duration, sql_timeout: Duration) -> Self {
        Self {
            http_timeout,
            sql_timeout,
        }
    }

    /// 读取数据集并按数据集自带计算字段合并（便利入口）。
    ///
    /// 形参 `source`：数据源；
    /// 形参 `dataset`：数据集；
    /// 形参 `params`：查询参数值。
    pub fn fetch_dataset(
        &self,
        source: &PanelDataSource,
        dataset: &PanelDataset,
        params: &HashMap<String, String>,
    ) -> Result<Vec<Map<String, Value>>, String> {
        self.fetch(
            source,
            dataset,
            params,
            &dataset.fields,
            &dataset.calc_fields,
        )
    }

    /// 按数据源类型分派取数（不合并计算字段）。
    ///
    /// 形参 `source`：数据源；
    /// 形参 `dataset`：数据集；
    /// 形参 `params`：查询参数值。
    fn fetch_rows(
        &self,
        source: &PanelDataSource,
        dataset: &PanelDataset,
        params: &HashMap<String, String>,
    ) -> Result<Vec<Map<String, Value>>, String> {
        let source_type = source.r#type.as_deref().unwrap_or_default();
        match source_type {
            "DATABASE" => self.fetch_database(source, dataset, params),
            "EXCEL" => self.fetch_excel(source, dataset),
            "JSON_URL" => self.fetch_json_url(source, dataset),
            _ => Err(format!(
                "不支持的数据源类型：{}",
                source.r#type.as_deref().unwrap_or("null")
            )),
        }
    }

    /// 执行数据库查询：校验单条 SELECT/WITH、按方言连接并绑定命名参数。
    ///
    /// 形参 `source`：数据源；
    /// 形参 `dataset`：数据集（query 为 SQL）；
    /// 形参 `params`：命名参数值。
    fn fetch_database(
        &self,
        source: &PanelDataSource,
        dataset: &PanelDataset,
        params: &HashMap<String, String>,
    ) -> Result<Vec<Map<String, Value>>, String> {
        let sql = normalize_select(dataset.query.as_deref())?;
        let url = require_jdbc_url(source)?;
        let (jdbc_sql, names) = parse_named_params(&sql);
        let dialect = dialect_for(&url).map_err(|error| format!("数据库取数失败：{error}"))?;
        let outcome = match dialect {
            SqlDialect::Sqlite => {
                fetch_sqlite_rows(&url, &jdbc_sql, &names, params, self.sql_timeout)
            }
            SqlDialect::MySql => {
                fetch_mysql_rows(&url, &jdbc_sql, &names, params, self.sql_timeout, source)
            }
            SqlDialect::Postgres => {
                fetch_postgres_rows(&url, &jdbc_sql, &names, params, self.sql_timeout, source)
            }
        };
        outcome.map_err(|error| format!("数据库取数失败：{error}"))
    }

    /// 读取 Excel：按 query 选择工作表，首行字段名，数据行从第二行起。
    ///
    /// 形参 `source`：数据源（Excel 路径）；
    /// 形参 `dataset`：数据集（query 为 sheet 名）。
    fn fetch_excel(
        &self,
        source: &PanelDataSource,
        dataset: &PanelDataset,
    ) -> Result<Vec<Map<String, Value>>, String> {
        let path = require_excel_path(source)?;
        let mut workbook = open_workbook_auto(&path).map_err(excel_open_error)?;
        let sheet = resolve_excel_sheet(&mut workbook, dataset.query.as_deref())?;
        let range = workbook.worksheet_range(&sheet).map_err(excel_open_error)?;
        let style = workbook.worksheet_style(&sheet).ok();
        Ok(read_excel_sheet(&range, style.as_ref()))
    }

    /// 请求 JSON URL 并按 jpath 解析为行列表。
    ///
    /// 形参 `source`：数据源（JSON URL）；
    /// 形参 `dataset`：数据集（query 为 jpath）。
    fn fetch_json_url(
        &self,
        source: &PanelDataSource,
        dataset: &PanelDataset,
    ) -> Result<Vec<Map<String, Value>>, String> {
        let body = self.fetch_json_body(source.json_url.as_deref())?;
        let root: Value =
            serde_json::from_str(&body).map_err(|error| format!("JSON 解析失败：{error}"))?;
        let node = resolve_jpath_checked(&root, dataset.query.as_deref())?;
        Ok(json_rows(node))
    }

    /// 发起 JSON GET 请求并返回 UTF-8 响应体；仅允许 http/https，仅接受 200。
    ///
    /// 形参 `raw_url`：JSON 接口地址。
    fn fetch_json_body(&self, raw_url: Option<&str>) -> Result<String, String> {
        let raw_url = raw_url.map(str::to_owned);
        let timeout = self.http_timeout;
        run_blocking_task(move || fetch_json_body_blocking(raw_url.as_deref(), timeout))
    }
}

impl DatasetFetcher for DefaultDatasetFetcher {
    fn fetch(
        &self,
        source: &PanelDataSource,
        dataset: &PanelDataset,
        params: &HashMap<String, String>,
        _fields: &[PanelField],
        calc_fields: &[PanelField],
    ) -> Result<Vec<Map<String, Value>>, String> {
        let mut rows = self.fetch_rows(source, dataset, params)?;
        apply_calc_fields(calc_fields, &mut rows);
        Ok(rows)
    }
}

/// 使用默认超时器取数并按数据集自带计算字段合并。
///
/// 形参 `source`：数据源；
/// 形参 `dataset`：数据集；
/// 形参 `params`：查询参数值。
pub fn fetch_dataset(
    source: &PanelDataSource,
    dataset: &PanelDataset,
    params: &HashMap<String, String>,
) -> Result<Vec<Map<String, Value>>, String> {
    DefaultDatasetFetcher::new().fetch_dataset(source, dataset, params)
}

/// 测试数据源连通性，失败时返回可展示的中文提示。
///
/// 形参 `source`：数据源配置（类型与连接信息）。
pub fn test_connection(source: &PanelDataSource) -> Result<(), String> {
    let source_type = source.r#type.as_deref().unwrap_or_default();
    match source_type {
        "DATABASE" => test_database_connection(source),
        "EXCEL" => test_excel_connection(source),
        "JSON_URL" => DefaultDatasetFetcher::new()
            .fetch_json_body(source.json_url.as_deref())
            .map(|_| ()),
        _ => Err(format!(
            "不支持的数据源类型：{}",
            source.r#type.as_deref().unwrap_or("null")
        )),
    }
}

/// 按简化 jpath 表达式定位 JSON 节点。
///
/// 支持 `$`（根）、`$.a.b`（逐级取属性）、`$.a.b[*]`（属性为数组时取全部元素）；
/// 路径非法、不存在或 `[*]` 作用于非数组时返回 `None`。
///
/// 形参 `value`：JSON 根节点；
/// 形参 `jpath`：jpath 表达式（空白视作 `$`）。
pub fn resolve_jpath(value: &Value, jpath: &str) -> Option<Value> {
    resolve_jpath_checked(value, Some(jpath)).ok()
}

/// 按 jpath 定位节点，失败时返回可展示的中文提示。
///
/// 形参 `root`：JSON 根节点；
/// 形参 `query`：jpath 表达式（None/空白视作 `$`）。
fn resolve_jpath_checked(root: &Value, query: Option<&str>) -> Result<Value, String> {
    let path = query.map(java_trim).unwrap_or_default();
    if path.is_empty() || path == "$" {
        return Ok(root.clone());
    }
    if !path.starts_with('$') {
        return Err(format!("jpath 必须以 $ 开头：{path}"));
    }
    let mut expression = &path[1..];
    if let Some(rest) = expression.strip_prefix('.') {
        expression = rest;
    }
    let mut node = root;
    for segment in expression.split('.') {
        let iterate = segment.ends_with("[*]");
        let property = if iterate {
            &segment[..segment.len() - "[*]".len()]
        } else {
            segment
        };
        if !property.is_empty() {
            let Value::Object(object) = node else {
                return Err(format!("jpath 路径不存在：{path}"));
            };
            let Some(next) = object.get(property) else {
                return Err(format!("jpath 路径不存在：{path}"));
            };
            node = next;
        }
        if iterate && !matches!(node, Value::Array(_)) {
            return Err(format!("jpath [*] 只能作用于数组：{path}"));
        }
    }
    Ok(node.clone())
}

/// 将 jpath 命中的节点转换为数据行：数组逐元素成行，非数组作为单行。
///
/// 形参 `node`：jpath 命中的节点。
fn json_rows(node: Value) -> Vec<Map<String, Value>> {
    match node {
        Value::Null => Vec::new(),
        Value::Array(elements) => elements.into_iter().take(MAX_ROWS).map(json_row).collect(),
        other => vec![json_row(other)],
    }
}

/// 将单个 JSON 元素转换为数据行：对象取各属性，标量放入 `value` 键。
///
/// 形参 `element`：数组元素或单值节点。
fn json_row(element: Value) -> Map<String, Value> {
    match element {
        Value::Object(object) => object
            .into_iter()
            .map(|(key, value)| (key, json_scalar_text(value)))
            .collect(),
        other => {
            let mut row = Map::new();
            row.insert("value".to_owned(), json_scalar_text(other));
            row
        }
    }
}

/// 将 JSON 值转为行内值：标量取字符串表示，嵌套结构保留 JSON 文本。
///
/// 对齐 Jackson `JsonNode.asString()`（标量）与 `toString()`（容器）；数字取
/// serde_json 的十进制短表示（极端精度/指数写法差异见 parity）。
///
/// 形参 `value`：JSON 值。
fn json_scalar_text(value: Value) -> Value {
    match value {
        Value::Null => Value::Null,
        Value::String(text) => Value::String(text),
        Value::Bool(flag) => Value::String(flag.to_string()),
        Value::Number(number) => Value::String(number.to_string()),
        container @ (Value::Array(_) | Value::Object(_)) => {
            Value::String(serde_json::to_string(&container).unwrap_or_default())
        }
    }
}

/// 在专用线程执行阻塞任务，避免 reqwest/sqlx 内部运行时与调用方 tokio 运行时嵌套冲突。
///
/// 形参 `task`：阻塞任务（返回可展示错误）。
fn run_blocking_task<T, F>(task: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    thread::Builder::new()
        .name("ol-designer-fetch".to_owned())
        .spawn(task)
        .map_err(|error| format!("取数线程创建失败：{error}"))?
        .join()
        .map_err(|_| "取数线程异常终止".to_owned())?
}

/// 阻塞执行 JSON GET 请求（在专用线程内调用）。
///
/// 形参 `raw_url`：JSON 接口地址；
/// 形参 `timeout`：请求超时。
fn fetch_json_body_blocking(raw_url: Option<&str>, timeout: Duration) -> Result<String, String> {
    let url = parse_http_url(raw_url)?;
    let client = Client::builder()
        .timeout(timeout)
        .redirect(Policy::none())
        .build()
        .map_err(|error| format!("JSON 请求失败：{error}"))?;
    let response = client
        .get(url)
        .send()
        .map_err(|error| format!("JSON 请求失败：{error}"))?;
    if response.status().as_u16() != 200 {
        return Err(format!(
            "JSON 接口返回状态码：{}",
            response.status().as_u16()
        ));
    }
    let body = response
        .bytes()
        .map_err(|error| format!("JSON 请求失败：{error}"))?;
    Ok(String::from_utf8_lossy(&body).into_owned())
}

/// 校验并解析 JSON URL：仅允许 http/https，且必须有主机名。
///
/// 形参 `raw_url`：原始 URL 文本。
fn parse_http_url(raw_url: Option<&str>) -> Result<Url, String> {
    let Some(raw) = raw_url else {
        return Err("JSON URL 未配置".to_owned());
    };
    if java_is_blank(raw) {
        return Err("JSON URL 未配置".to_owned());
    }
    let trimmed = java_trim(raw);
    // Java URI 对反斜杠、以及 `scheme:/path`/`scheme:opaque`（无 `//` authority）分别按
    // 「格式无效」与「缺少主机名」拒绝；reqwest 的 WHATWG 解析会把它们规范化为可用地址，
    // 因此必须在交给 Url 前按源语义拦截。
    if let Some((scheme, rest)) = trimmed.split_once(':') {
        let lower = scheme.to_ascii_lowercase();
        if lower == "http" || lower == "https" {
            if trimmed.contains('\\') {
                return Err(format!("JSON URL 格式无效：{raw}"));
            }
            if let Some(authority_and_rest) = rest.strip_prefix("//") {
                if authority_and_rest.is_empty() {
                    return Err(format!("JSON URL 格式无效：{raw}"));
                }
                let authority = authority_and_rest
                    .split(['/', '?', '#'])
                    .next()
                    .unwrap_or_default();
                if authority.is_empty() {
                    return Err(format!("JSON URL 缺少主机名：{raw}"));
                }
            } else {
                return Err(format!("JSON URL 缺少主机名：{raw}"));
            }
        }
    }
    let url = Url::parse(trimmed).map_err(|_| format!("JSON URL 格式无效：{raw}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("JSON URL 仅支持 http/https 协议".to_owned());
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err(format!("JSON URL 缺少主机名：{raw}"));
    }
    Ok(url)
}

/// 校验并规范化 SQL：仅允许单条 SELECT/WITH，去掉结尾分号后仍含分号时拒绝。
///
/// 形参 `query`：原始 SQL 语句（None 视作空语句）。
pub fn normalize_select(query: Option<&str>) -> Result<String, String> {
    let mut sql = query.map(java_trim).unwrap_or_default().to_owned();
    if let Some(stripped) = sql.strip_suffix(';') {
        sql = java_trim(stripped).to_owned();
    }
    let lower = sql.to_lowercase();
    if !lower.starts_with("select") && !lower.starts_with("with") {
        return Err("仅允许 SELECT/WITH 查询".to_owned());
    }
    if sql.contains(';') {
        return Err("仅允许单条 SQL 语句".to_owned());
    }
    Ok(sql)
}

/// 将 SQL 中的 `:name` 命名参数替换为 `?`，并按出现顺序记录参数名。
///
/// 与源正则 `(?<!:):([A-Za-z_][A-Za-z0-9_]*)` 对齐：排除 PostgreSQL 的 `::` 类型转换；
/// 不区分字符串字面量（源实现同样对字面量内的 `:name` 做替换，保持存量模板行为）。
///
/// 形参 `sql`：已规范化的 SQL 语句。
pub fn parse_named_params(sql: &str) -> (String, Vec<String>) {
    let bytes = sql.as_bytes();
    let mut output = String::with_capacity(sql.len());
    let mut names = Vec::new();
    let mut index = 0;
    let mut copied = 0;
    while index < bytes.len() {
        let is_colon = bytes.get(index) == Some(&b':');
        let previous_colon = index > 0 && bytes.get(index - 1) == Some(&b':');
        let name_start = index + 1;
        let first_ok = bytes
            .get(name_start)
            .is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_');
        if !is_colon || previous_colon || !first_ok {
            index += 1;
            continue;
        }
        let mut end = name_start + 1;
        while bytes
            .get(end)
            .is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
        {
            end += 1;
        }
        output.push_str(&sql[copied..index]);
        output.push('?');
        names.push(sql[name_start..end].to_owned());
        index = end;
        copied = end;
    }
    output.push_str(&sql[copied..]);
    (output, names)
}

/// SQL 方言（由 JDBC URL 前缀识别）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SqlDialect {
    /// SQLite（`jdbc:sqlite:`）。
    Sqlite,
    /// MySQL（`jdbc:mysql:`）。
    MySql,
    /// PostgreSQL（`jdbc:postgresql:`）。
    Postgres,
}

/// 按 JDBC URL 前缀识别方言。
///
/// 形参 `url`：JDBC URL。
fn dialect_for(url: &str) -> Result<SqlDialect, String> {
    if url.starts_with("jdbc:sqlite:") {
        Ok(SqlDialect::Sqlite)
    } else if url.starts_with("jdbc:mysql:") {
        Ok(SqlDialect::MySql)
    } else if url.starts_with("jdbc:postgresql:") {
        Ok(SqlDialect::Postgres)
    } else {
        Err(format!("不支持的 JDBC URL：{url}"))
    }
}

/// 校验并返回 JDBC URL。
///
/// 形参 `source`：数据源配置。
fn require_jdbc_url(source: &PanelDataSource) -> Result<String, String> {
    match source.jdbc_url.as_deref() {
        Some(url) if !java_is_blank(url) => Ok(java_trim(url).to_owned()),
        _ => Err("JDBC URL 未配置".to_owned()),
    }
}

/// 把 `jdbc:` 前缀去掉，得到 sqlx 可解析的 URL。
///
/// 形参 `url`：JDBC URL。
fn sqlx_url(url: &str) -> &str {
    url.strip_prefix("jdbc:").unwrap_or(url)
}

/// 执行 SQLite 查询（`jdbc:sqlite:` 路径映射，进度回调实现查询超时）。
///
/// 形参 `url`：JDBC URL；
/// 形参 `sql`：已替换命名参数占位符的 SQL；
/// 形参 `names`：占位符参数名（按出现顺序）；
/// 形参 `params`：参数值映射；
/// 形参 `timeout`：查询超时。
fn fetch_sqlite_rows(
    url: &str,
    sql: &str,
    names: &[String],
    params: &HashMap<String, String>,
    timeout: Duration,
) -> Result<Vec<Map<String, Value>>, String> {
    let path = sqlite_path(url)?;
    let mut connection = SqliteConnection::open(&path).map_err(|error| error.to_string())?;
    connection
        .busy_timeout(SQLITE_BUSY_TIMEOUT)
        .map_err(|error| error.to_string())?;
    let deadline = Instant::now() + timeout;
    let timed_out = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&timed_out);
    connection
        .progress_handler(
            SQLITE_PROGRESS_OPS,
            Some(move || {
                if Instant::now() >= deadline {
                    flag.store(true, Ordering::SeqCst);
                    true
                } else {
                    false
                }
            }),
        )
        .map_err(|error| error.to_string())?;

    let mut statement = connection
        .prepare(sql)
        .map_err(|error| sqlite_error_text(&timed_out, error))?;
    let columns: Vec<String> = statement.column_names().map(str::to_owned).collect();
    let bindings: Vec<Option<&str>> = names
        .iter()
        .map(|name| params.get(name).map(String::as_str))
        .collect();
    let mut rows = statement
        .query(params_from_iter(bindings))
        .map_err(|error| sqlite_error_text(&timed_out, error))?;
    let mut result = Vec::new();
    while result.len() < MAX_ROWS {
        let row = match rows.next() {
            Ok(Some(row)) => row,
            Ok(None) => break,
            Err(error) => return Err(sqlite_error_text(&timed_out, error)),
        };
        let mut object = Map::new();
        for (index, name) in columns.iter().enumerate() {
            let value = row
                .get_ref(index)
                .map(sqlite_value)
                .map_err(|error| sqlite_error_text(&timed_out, error))?;
            object.insert(name.clone(), value);
        }
        result.push(object);
    }
    Ok(result)
}

/// SQLite 查询错误文案：进度回调已触发时统一为超时提示。
///
/// 形参 `timed_out`：进度回调超时标志；
/// 形参 `error`：rusqlite 错误。
fn sqlite_error_text(timed_out: &AtomicBool, error: RusqliteError) -> String {
    if timed_out.load(Ordering::SeqCst) {
        return "查询超时".to_owned();
    }
    error.to_string()
}

/// 把 SQLite JDBC URL 映射为文件路径。
///
/// 形参 `url`：`jdbc:sqlite:` 开头的 JDBC URL。
fn sqlite_path(url: &str) -> Result<PathBuf, String> {
    let path = url
        .strip_prefix("jdbc:sqlite:")
        .ok_or_else(|| format!("不支持的 JDBC URL：{url}"))?;
    if path.is_empty() {
        return Err(format!("JDBC URL 无效：{url}"));
    }
    Ok(PathBuf::from(path))
}

/// SQLite 单元格值转 JSON：BLOB 以 Base64 文本承载（JDBC 字节数组无稳定文本表示）。
///
/// 形参 `value`：rusqlite 值引用。
fn sqlite_value(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(number) => Value::Number(Number::from(number)),
        ValueRef::Real(number) => Number::from_f64(number)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        ValueRef::Text(bytes) => Value::String(String::from_utf8_lossy(bytes).into_owned()),
        ValueRef::Blob(bytes) => Value::String(STANDARD.encode(bytes)),
    }
}

/// 数据库登录凭据：用户名原样传递，密码按源 `PasswordObfuscator` 解码。
///
/// 不实现 `Debug`，避免明文密码被误日志化。
#[derive(Clone, PartialEq, Eq)]
struct DatabaseLogin {
    /// 数据库用户名（缺失为空串，源 `getConnection(url, username, password)` 同样允许空值）。
    username: String,
    /// 去混淆后的数据库密码（缺失或非法密文为空串，与源 `deobfuscate` 返回空串一致）。
    password: String,
}

/// 从数据源配置提取数据库登录凭据。
///
/// 形参 `source`：数据源配置（`username`/`password` 字段为源 JDBC 登录参数）。
fn database_login(source: &PanelDataSource) -> DatabaseLogin {
    DatabaseLogin {
        username: source.username.clone().unwrap_or_default(),
        password: source
            .password
            .as_deref()
            .and_then(deobfuscate)
            .unwrap_or_default(),
    }
}

/// 由 JDBC URL 与数据源凭据构造 MySQL 连接选项（不建立连接）。
///
/// URL 的 host/port/database/query 参数由 sqlx 解析；随后用数据源配置的 username
/// 与去混淆密码覆盖 URL 中的 userinfo（对齐源显式传参的 `DriverManager.getConnection`）。
///
/// 形参 `url`：`jdbc:mysql:` 开头的 JDBC URL；
/// 形参 `source`：数据源配置（提供 username/password）。
fn mysql_connect_options(
    url: &str,
    source: &PanelDataSource,
) -> Result<MySqlConnectOptions, String> {
    let login = database_login(source);
    MySqlConnectOptions::from_str(sqlx_url(url))
        .map(|options| options.username(&login.username).password(&login.password))
        .map_err(|error| error.to_string())
}

/// 由 JDBC URL 与数据源凭据构造 PostgreSQL 连接选项（不建立连接）。
///
/// 形参 `url`：`jdbc:postgresql:` 开头的 JDBC URL；
/// 形参 `source`：数据源配置（提供 username/password）。
fn postgres_connect_options(
    url: &str,
    source: &PanelDataSource,
) -> Result<PgConnectOptions, String> {
    let login = database_login(source);
    PgConnectOptions::from_str(sqlx_url(url))
        .map(|options| options.username(&login.username).password(&login.password))
        .map_err(|error| error.to_string())
}

/// 执行 MySQL 查询（sqlx 动态 SQL + 阻塞桥接 + 超时）。
///
/// 形参 `url`：JDBC URL；
/// 形参 `sql`：已替换占位符的 SQL；
/// 形参 `names`：参数名（按出现顺序）；
/// 形参 `params`：参数值映射；
/// 形参 `timeout`：连接与查询超时。
fn fetch_mysql_rows(
    url: &str,
    sql: &str,
    names: &[String],
    params: &HashMap<String, String>,
    timeout: Duration,
    source: &PanelDataSource,
) -> Result<Vec<Map<String, Value>>, String> {
    let url = url.to_owned();
    let sql = sql.to_owned();
    let names = names.to_vec();
    let params = params.clone();
    let source = source.clone();
    run_blocking_task(move || {
        fetch_mysql_rows_blocking(&url, &sql, &names, &params, timeout, &source)
    })
}

/// MySQL 查询的阻塞实现（在专用线程内创建临时运行时）。
///
/// 形参含义同 [`fetch_mysql_rows`]。
fn fetch_mysql_rows_blocking(
    url: &str,
    sql: &str,
    names: &[String],
    params: &HashMap<String, String>,
    timeout: Duration,
    source: &PanelDataSource,
) -> Result<Vec<Map<String, Value>>, String> {
    let options = mysql_connect_options(url, source)?;
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    runtime.block_on(async {
        let connected = tokio_timeout(timeout, MySqlConnection::connect_with(&options))
            .await
            .map_err(|_| "连接超时".to_owned())?
            .map_err(|error| error.to_string())?;
        let mut connection = connected;
        let mut query = query(AssertSqlSafe(sql));
        for name in names {
            query = query.bind(params.get(name).map(String::as_str));
        }
        tokio_timeout(timeout, async {
            let mut stream = query.fetch(&mut connection);
            let mut rows = Vec::new();
            while rows.len() < MAX_ROWS {
                let Some(row) = stream.try_next().await.map_err(|error| error.to_string())? else {
                    break;
                };
                rows.push(mysql_row_to_map(&row)?);
            }
            Ok(rows)
        })
        .await
        .map_err(|_| "查询超时".to_owned())?
    })
}

/// 执行 PostgreSQL 查询（sqlx 动态 SQL + 阻塞桥接 + 超时）。
///
/// 形参含义同 [`fetch_mysql_rows`]。
fn fetch_postgres_rows(
    url: &str,
    sql: &str,
    names: &[String],
    params: &HashMap<String, String>,
    timeout: Duration,
    source: &PanelDataSource,
) -> Result<Vec<Map<String, Value>>, String> {
    let url = url.to_owned();
    let sql = sql.to_owned();
    let names = names.to_vec();
    let params = params.clone();
    let source = source.clone();
    run_blocking_task(move || {
        fetch_postgres_rows_blocking(&url, &sql, &names, &params, timeout, &source)
    })
}

/// PostgreSQL 查询的阻塞实现（在专用线程内创建临时运行时）。
///
/// 形参含义同 [`fetch_postgres_rows`]。
fn fetch_postgres_rows_blocking(
    url: &str,
    sql: &str,
    names: &[String],
    params: &HashMap<String, String>,
    timeout: Duration,
    source: &PanelDataSource,
) -> Result<Vec<Map<String, Value>>, String> {
    let options = postgres_connect_options(url, source)?;
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    runtime.block_on(async {
        let connected = tokio_timeout(timeout, PgConnection::connect_with(&options))
            .await
            .map_err(|_| "连接超时".to_owned())?
            .map_err(|error| error.to_string())?;
        let mut connection = connected;
        let mut query = query(AssertSqlSafe(sql));
        for name in names {
            query = query.bind(params.get(name).map(String::as_str));
        }
        tokio_timeout(timeout, async {
            let mut stream = query.fetch(&mut connection);
            let mut rows = Vec::new();
            while rows.len() < MAX_ROWS {
                let Some(row) = stream.try_next().await.map_err(|error| error.to_string())? else {
                    break;
                };
                rows.push(postgres_row_to_map(&row)?);
            }
            Ok(rows)
        })
        .await
        .map_err(|_| "查询超时".to_owned())?
    })
}

/// 把 MySQL 动态行转换为 JSON 行（列名取标签，空标签回退 `column{n}`）。
///
/// 形参 `row`：MySQL 行。
fn mysql_row_to_map(row: &MySqlRow) -> Result<Map<String, Value>, String> {
    let mut object = Map::new();
    for (index, column) in row.columns().iter().enumerate() {
        let name = column.name();
        let key = if name.is_empty() {
            format!("column{}", index + 1)
        } else {
            name.to_owned()
        };
        let bytes = row
            .try_get_unchecked::<Option<Vec<u8>>, _>(index)
            .map_err(|error| error.to_string())?;
        let value = match bytes {
            Some(bytes) => mysql_value(column.type_info().name(), &bytes),
            None => Value::Null,
        };
        object.insert(key, value);
    }
    Ok(object)
}

/// 把 PostgreSQL 动态行转换为 JSON 行（列名取标签，空标签回退 `column{n}`）。
///
/// 形参 `row`：PostgreSQL 行。
fn postgres_row_to_map(row: &PgRow) -> Result<Map<String, Value>, String> {
    let mut object = Map::new();
    for (index, column) in row.columns().iter().enumerate() {
        let name = column.name();
        let key = if name.is_empty() {
            format!("column{}", index + 1)
        } else {
            name.to_owned()
        };
        let bytes = row
            .try_get_unchecked::<Option<Vec<u8>>, _>(index)
            .map_err(|error| error.to_string())?;
        let value = match bytes {
            Some(bytes) => postgres_value(column.type_info().name(), &bytes),
            None => Value::Null,
        };
        object.insert(key, value);
    }
    Ok(object)
}

/// MySQL 二进制协议值解码（按列类型名）。
///
/// 形参 `type_name`：sqlx 列类型名（如 INT/VARCHAR/DATETIME）；
/// 形参 `bytes`：原始值字节（已剔除 NULL）。
fn mysql_value(type_name: &str, bytes: &[u8]) -> Value {
    match type_name {
        "BOOLEAN" => Value::Bool(bytes.first().is_some_and(|byte| *byte != 0)),
        "TINYINT" => Value::Number(Number::from(
            bytes.first().copied().unwrap_or_default() as i8
        )),
        "TINYINT UNSIGNED" => {
            Value::Number(Number::from(bytes.first().copied().unwrap_or_default()))
        }
        "SMALLINT" => Value::Number(Number::from(read_i16_le(bytes))),
        "SMALLINT UNSIGNED" => Value::Number(Number::from(read_u16_le(bytes))),
        "INT" | "MEDIUMINT" => Value::Number(Number::from(read_i32_le(bytes))),
        "INT UNSIGNED" | "MEDIUMINT UNSIGNED" => Value::Number(Number::from(read_u32_le(bytes))),
        "BIGINT" => Value::Number(Number::from(read_i64_le(bytes))),
        "BIGINT UNSIGNED" => Value::Number(Number::from(read_u64_le(bytes))),
        "YEAR" => Value::Number(Number::from(read_u16_le(bytes))),
        "FLOAT" => json_f64(f64::from(f32::from_bits(read_u32_le(bytes)))),
        "DOUBLE" => json_f64(f64::from_bits(read_u64_le(bytes))),
        "BIT" => bit_bytes_to_value(bytes),
        "DATE" | "DATETIME" | "TIMESTAMP" | "TIME" => {
            Value::String(mysql_temporal_text(type_name, bytes))
        }
        "VARCHAR" | "CHAR" | "TEXT" | "TINYTEXT" | "MEDIUMTEXT" | "LONGTEXT" | "ENUM" | "SET"
        | "JSON" | "DECIMAL" => Value::String(String::from_utf8_lossy(bytes).into_owned()),
        "BINARY" | "VARBINARY" | "TINYBLOB" | "BLOB" | "MEDIUMBLOB" | "LONGBLOB" | "GEOMETRY"
        | "VECTOR" => Value::String(STANDARD.encode(bytes)),
        _ => String::from_utf8(bytes.to_vec())
            .map(Value::String)
            .unwrap_or_else(|_| Value::String(STANDARD.encode(bytes))),
    }
}

/// 非有限浮点无法表示为 JSON 数字时回退 Null。
///
/// 形参 `value`：浮点值。
fn json_f64(value: f64) -> Value {
    Number::from_f64(value)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

/// PostgreSQL 二进制协议值解码（按列类型名）。
///
/// 形参 `type_name`：sqlx 列类型名（如 int4/text/timestamp）；
/// 形参 `bytes`：原始值字节（已剔除 NULL）。
fn postgres_value(type_name: &str, bytes: &[u8]) -> Value {
    match type_name {
        "bool" => bytes.first().is_some_and(|byte| *byte != 0).into(),
        "int2" => Value::Number(Number::from(read_i16_be(bytes))),
        "int4" => Value::Number(Number::from(read_i32_be(bytes))),
        "int8" => Value::Number(Number::from(read_i64_be(bytes))),
        "oid" => Value::Number(Number::from(read_u32_be(bytes))),
        "float4" => json_f64(f64::from(f32::from_bits(read_u32_be(bytes)))),
        "float8" => json_f64(f64::from_bits(read_u64_be(bytes))),
        "text" | "varchar" | "bpchar" | "char" | "name" | "citext" | "xml" | "unknown" => {
            Value::String(String::from_utf8_lossy(bytes).into_owned())
        }
        "json" => Value::String(String::from_utf8_lossy(bytes).into_owned()),
        "jsonb" => {
            Value::String(String::from_utf8_lossy(bytes.get(1..).unwrap_or_default()).into_owned())
        }
        "bytea" => Value::String(STANDARD.encode(bytes)),
        "uuid" => Value::String(format_uuid(bytes)),
        "date" => Value::String(pg_date_text(bytes)),
        "timestamp" | "timestamptz" => Value::String(pg_timestamp_text(bytes)),
        "time" | "timetz" => Value::String(pg_time_text(bytes)),
        "numeric" => Value::String(decode_pg_numeric(bytes)),
        _ => String::from_utf8(bytes.to_vec())
            .map(Value::String)
            .unwrap_or_else(|_| Value::String(STANDARD.encode(bytes))),
    }
}

/// 读取小端 i16。
///
/// 形参 `bytes`：至少 2 字节，不足按 0 补齐。
fn read_i16_le(bytes: &[u8]) -> i16 {
    let mut buffer = [0_u8; 2];
    for (slot, byte) in buffer.iter_mut().zip(bytes.iter()) {
        *slot = *byte;
    }
    i16::from_le_bytes(buffer)
}

/// 读取小端 u16。
///
/// 形参 `bytes`：至少 2 字节，不足按 0 补齐。
fn read_u16_le(bytes: &[u8]) -> u16 {
    let mut buffer = [0_u8; 2];
    for (slot, byte) in buffer.iter_mut().zip(bytes.iter()) {
        *slot = *byte;
    }
    u16::from_le_bytes(buffer)
}

/// 读取小端 i32。
///
/// 形参 `bytes`：至少 4 字节，不足按 0 补齐。
fn read_i32_le(bytes: &[u8]) -> i32 {
    let mut buffer = [0_u8; 4];
    for (slot, byte) in buffer.iter_mut().zip(bytes.iter()) {
        *slot = *byte;
    }
    i32::from_le_bytes(buffer)
}

/// 读取小端 u32。
///
/// 形参 `bytes`：至少 4 字节，不足按 0 补齐。
fn read_u32_le(bytes: &[u8]) -> u32 {
    let mut buffer = [0_u8; 4];
    for (slot, byte) in buffer.iter_mut().zip(bytes.iter()) {
        *slot = *byte;
    }
    u32::from_le_bytes(buffer)
}

/// 读取小端 i64。
///
/// 形参 `bytes`：至少 8 字节，不足按 0 补齐。
fn read_i64_le(bytes: &[u8]) -> i64 {
    let mut buffer = [0_u8; 8];
    for (slot, byte) in buffer.iter_mut().zip(bytes.iter()) {
        *slot = *byte;
    }
    i64::from_le_bytes(buffer)
}

/// 读取小端 u64。
///
/// 形参 `bytes`：至少 8 字节，不足按 0 补齐。
fn read_u64_le(bytes: &[u8]) -> u64 {
    let mut buffer = [0_u8; 8];
    for (slot, byte) in buffer.iter_mut().zip(bytes.iter()) {
        *slot = *byte;
    }
    u64::from_le_bytes(buffer)
}

/// 读取大端 i16。
///
/// 形参 `bytes`：至少 2 字节，不足按 0 补齐。
fn read_i16_be(bytes: &[u8]) -> i16 {
    let mut buffer = [0_u8; 2];
    for (slot, byte) in buffer.iter_mut().zip(bytes.iter()) {
        *slot = *byte;
    }
    i16::from_be_bytes(buffer)
}

/// 读取大端 u16。
///
/// 形参 `bytes`：至少 2 字节，不足按 0 补齐。
fn read_u16_be(bytes: &[u8]) -> u16 {
    let mut buffer = [0_u8; 2];
    for (slot, byte) in buffer.iter_mut().zip(bytes.iter()) {
        *slot = *byte;
    }
    u16::from_be_bytes(buffer)
}

/// 读取大端 i32。
///
/// 形参 `bytes`：至少 4 字节，不足按 0 补齐。
fn read_i32_be(bytes: &[u8]) -> i32 {
    let mut buffer = [0_u8; 4];
    for (slot, byte) in buffer.iter_mut().zip(bytes.iter()) {
        *slot = *byte;
    }
    i32::from_be_bytes(buffer)
}

/// 读取大端 u32。
///
/// 形参 `bytes`：至少 4 字节，不足按 0 补齐。
fn read_u32_be(bytes: &[u8]) -> u32 {
    let mut buffer = [0_u8; 4];
    for (slot, byte) in buffer.iter_mut().zip(bytes.iter()) {
        *slot = *byte;
    }
    u32::from_be_bytes(buffer)
}

/// 读取大端 i64。
///
/// 形参 `bytes`：至少 8 字节，不足按 0 补齐。
fn read_i64_be(bytes: &[u8]) -> i64 {
    let mut buffer = [0_u8; 8];
    for (slot, byte) in buffer.iter_mut().zip(bytes.iter()) {
        *slot = *byte;
    }
    i64::from_be_bytes(buffer)
}

/// 读取大端 u64。
///
/// 形参 `bytes`：至少 8 字节，不足按 0 补齐。
fn read_u64_be(bytes: &[u8]) -> u64 {
    let mut buffer = [0_u8; 8];
    for (slot, byte) in buffer.iter_mut().zip(bytes.iter()) {
        *slot = *byte;
    }
    u64::from_be_bytes(buffer)
}

/// BIT 列字节（大端位串）转 JSON 数字；超过 8 字节退化为 Base64。
///
/// 形参 `bytes`：BIT 值字节。
fn bit_bytes_to_value(bytes: &[u8]) -> Value {
    if bytes.len() > 8 {
        return Value::String(STANDARD.encode(bytes));
    }
    let mut value: u64 = 0;
    for byte in bytes {
        value = (value << 8) | u64::from(*byte);
    }
    Value::Number(Number::from(value))
}

/// MySQL DATE/DATETIME/TIMESTAMP/TIME 二进制文本。
///
/// 形参 `type_name`：列类型名；
/// 形参 `bytes`：二进制值（首字节为有效长度）。
fn mysql_temporal_text(type_name: &str, bytes: &[u8]) -> String {
    match type_name {
        "DATE" => {
            let year = read_u16_le(bytes.get(1..).unwrap_or_default());
            let month = bytes.get(3).copied().unwrap_or_default();
            let day = bytes.get(4).copied().unwrap_or_default();
            format!("{year:04}-{month:02}-{day:02}")
        }
        "TIME" => {
            let negative = bytes.get(1).is_some_and(|sign| *sign != 0);
            let days = read_u32_le(bytes.get(2..).unwrap_or_default());
            let hour = bytes.get(6).copied().unwrap_or_default() as u32 + days * 24;
            let minute = bytes.get(7).copied().unwrap_or_default();
            let second = bytes.get(8).copied().unwrap_or_default();
            let micros = read_u32_le(bytes.get(9..).unwrap_or_default());
            let sign = if negative { "-" } else { "" };
            if micros == 0 {
                format!("{sign}{hour:02}:{minute:02}:{second:02}")
            } else {
                format!(
                    "{sign}{hour:02}:{minute:02}:{second:02}.{}",
                    trim_fractional_micros(micros)
                )
            }
        }
        _ => {
            let year = read_u16_le(bytes.get(1..).unwrap_or_default());
            let month = bytes.get(3).copied().unwrap_or_default();
            let day = bytes.get(4).copied().unwrap_or_default();
            let hour = bytes.get(5).copied().unwrap_or_default();
            let minute = bytes.get(6).copied().unwrap_or_default();
            let second = bytes.get(7).copied().unwrap_or_default();
            let micros = read_u32_le(bytes.get(8..).unwrap_or_default());
            if micros == 0 {
                format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}.0")
            } else {
                format!(
                    "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}.{}",
                    trim_fractional_micros(micros)
                )
            }
        }
    }
}

/// 微秒分数按毫秒/微秒裁剪（去掉末尾 0，至少一位）。
///
/// 形参 `micros`：微秒值。
fn trim_fractional_micros(micros: u32) -> String {
    if micros == 0 {
        return "0".to_owned();
    }
    let mut text = format!("{micros:06}");
    while text.ends_with('0') {
        text.pop();
    }
    text
}

/// PostgreSQL DATE 文本（i32 天数，自 2000-01-01 起）。
///
/// 形参 `bytes`：大端 4 字节。
fn pg_date_text(bytes: &[u8]) -> String {
    let days = i64::from(read_i32_be(bytes)) + PG_EPOCH_UNIX_DAYS;
    let (year, month, day) = days_to_ymd(days);
    format!("{year:04}-{month:02}-{day:02}")
}

/// PostgreSQL TIMESTAMP 文本（i64 微秒，自 2000-01-01 起，UTC）。
///
/// 形参 `bytes`：大端 8 字节。
fn pg_timestamp_text(bytes: &[u8]) -> String {
    let micros = read_i64_be(bytes);
    let day_micros = 86_400_000_000_i64;
    let days = micros.div_euclid(day_micros) + PG_EPOCH_UNIX_DAYS;
    let within = micros.rem_euclid(day_micros);
    let (year, month, day) = days_to_ymd(days);
    let hour = within / 3_600_000_000;
    let minute = (within % 3_600_000_000) / 60_000_000;
    let second = (within % 60_000_000) / 1_000_000;
    let micros = (within % 1_000_000) as u32;
    if micros == 0 {
        format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}.0")
    } else {
        format!(
            "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}.{}",
            trim_fractional_micros(micros)
        )
    }
}

/// PostgreSQL TIME 文本（i64 微秒，自午夜起；可选 i32 时区偏移）。
///
/// 形参 `bytes`：二进制值。
fn pg_time_text(bytes: &[u8]) -> String {
    let micros = read_i64_be(bytes);
    let hour = micros / 3_600_000_000;
    let minute = (micros % 3_600_000_000) / 60_000_000;
    let second = (micros % 60_000_000) / 1_000_000;
    if bytes.len() >= 12 {
        // timetz：偏移为「UTC 以西的秒数」；展示为 ±HH:MM。
        let offset = read_i32_be(&bytes[8..]);
        let sign = if offset > 0 { '-' } else { '+' };
        let offset = offset.unsigned_abs();
        return format!(
            "{hour:02}:{minute:02}:{second:02}{sign}{:02}:{:02}",
            offset / 3600,
            (offset % 3600) / 60
        );
    }
    format!("{hour:02}:{minute:02}:{second:02}")
}

/// PostgreSQL NUMERIC 二进制解码为十进制文本。
///
/// 形参 `bytes`：二进制值（ndigits/weight/sign/dscale + base-10000 数字）。
fn decode_pg_numeric(bytes: &[u8]) -> String {
    let Some((negative, special)) = pg_numeric_sign(bytes.get(4..6).unwrap_or_default()) else {
        return STANDARD.encode(bytes);
    };
    if let Some(special) = special {
        return special.to_owned();
    }
    let ndigits = i32::from(read_i16_be(bytes.get(0..).unwrap_or_default()));
    let weight = i32::from(read_i16_be(bytes.get(2..).unwrap_or_default()));
    let dscale = usize::from(read_u16_be(bytes.get(6..).unwrap_or_default()));
    let digits: Vec<u16> = (0..ndigits.max(0) as usize)
        .map(|index| read_u16_be(bytes.get(8 + index * 2..).unwrap_or_default()))
        .collect();
    let digit_at = |position: i32| -> u16 {
        let index = weight - position;
        if index < 0 || index as usize >= digits.len() {
            0
        } else {
            digits[index as usize]
        }
    };
    let mut text = String::new();
    if negative {
        text.push('-');
    }
    if weight < 0 {
        text.push('0');
    } else {
        for position in (0..=weight).rev() {
            let digit = digit_at(position);
            if position == weight {
                text.push_str(&digit.to_string());
            } else {
                text.push_str(&format!("{digit:04}"));
            }
        }
    }
    if dscale > 0 {
        text.push('.');
        let mut remaining = dscale;
        let mut position = -1;
        while remaining > 0 {
            let digit = digit_at(position);
            let group = format!("{digit:04}");
            let take = remaining.min(4);
            text.push_str(&group[..take]);
            remaining -= take;
            position -= 1;
        }
    }
    if text.is_empty() {
        "0".to_owned()
    } else {
        text
    }
}

/// PG NUMERIC 符号位解析：返回（是否负数，特殊值文本）。
///
/// 形参 `bytes`：符号位大端 2 字节。
fn pg_numeric_sign(bytes: &[u8]) -> Option<(bool, Option<&'static str>)> {
    match read_u16_be(bytes) {
        0x0000 => Some((false, None)),
        0x4000 => Some((true, None)),
        0xC000 => Some((false, Some("NaN"))),
        0xD000 => Some((false, Some("Infinity"))),
        0xF000 => Some((false, Some("-Infinity"))),
        _ => None,
    }
}

/// 把 16 字节 UUID 格式化为标准连字符文本。
///
/// 形参 `bytes`：UUID 字节。
fn format_uuid(bytes: &[u8]) -> String {
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    if hex.len() != 32 {
        return STANDARD.encode(bytes);
    }
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// PostgreSQL 纪元（2000-01-01）相对 Unix 纪元的天数。
const PG_EPOCH_UNIX_DAYS: i64 = 10_957;

/// Unix 纪元天数转公历年月日（Howard Hinnant 的 civil_from_days）。
///
/// 形参 `days`：自 1970-01-01 起的天数。
fn days_to_ymd(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    let year = year + if month <= 2 { 1 } else { 0 };
    (year, month as u32, day as u32)
}

/// 公历年月日转 Unix 纪元天数（civil_to_days）。
///
/// 形参 `year`：年；
/// 形参 `month`：月；
/// 形参 `day`：日。
fn days_from_ymd(year: i64, month: i64, day: i64) -> i64 {
    let year = year - if month <= 2 { 1 } else { 0 };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// 从 Excel 日期序列取星期几（0=周日）。
///
/// 形参 `year`：年；
/// 形参 `month`：月；
/// 形参 `day`：日。
fn weekday_index(year: i64, month: i64, day: i64) -> usize {
    (days_from_ymd(year, month, day) + 4).rem_euclid(7) as usize
}

/// 校验并返回 Excel 文件路径。
///
/// 形参 `source`：数据源配置。
fn require_excel_path(source: &PanelDataSource) -> Result<PathBuf, String> {
    let Some(excel_path) = source.excel_path.as_deref() else {
        return Err("Excel 文件路径未配置".to_owned());
    };
    if java_is_blank(excel_path) {
        return Err("Excel 文件路径未配置".to_owned());
    }
    let trimmed = java_trim(excel_path);
    #[cfg(windows)]
    if has_invalid_windows_path_char(trimmed) {
        return Err(format!("Excel 文件路径无效：{trimmed}"));
    }
    let path = PathBuf::from(trimmed);
    if !path.is_file() {
        return Err(format!("Excel 文件不存在：{}", path.display()));
    }
    Ok(path)
}

/// 判断路径是否包含 Windows 非法字符（仅 Windows 生效）。
///
/// 形参 `path`：待检查路径文本。
#[cfg(windows)]
fn has_invalid_windows_path_char(path: &str) -> bool {
    let mut chars = path.chars();
    let first = chars.next();
    let second = chars.next();
    let drive = first.is_some_and(|first| first.is_ascii_alphabetic()) && second == Some(':');
    let extended = path.starts_with(r"\\?\") || path.starts_with(r"\\.\");
    path.chars().enumerate().any(|(index, ch)| {
        matches!(ch, '<' | '>' | '"' | '|' | '?' | '*')
            || (ch == ':' && !extended && !(drive && index == 1))
    })
}

/// 打开 Excel 失败的分类文案：IO 归「读取失败」，其余归「格式无效」。
///
/// 形参 `error`：calamine 错误。
fn excel_open_error(error: CalamineError) -> String {
    match error {
        CalamineError::Io(error) => format!("Excel 文件读取失败：{error}"),
        other => format!("Excel 文件格式无效：{other}"),
    }
}

/// 按名称定位工作表；名称为空时取首个。
///
/// 源 POI `Workbook.getSheet(trim)` 以 `equalsIgnoreCase` 比较表名，命中后返回实际表名；
/// 本函数同样大小写不敏感地匹配并返回工作簿中的真实表名供 calamine 读取。
///
/// 形参 `workbook`：已打开的工作簿；
/// 形参 `query`：sheet 名（None/空白取首个）。
fn resolve_excel_sheet<RS: Read + Seek>(
    workbook: &mut Sheets<RS>,
    query: Option<&str>,
) -> Result<String, String> {
    let names = workbook.sheet_names();
    let Some(first) = names.first() else {
        return Err("Excel 文件不包含工作表".to_owned());
    };
    match query {
        Some(query) if !java_is_blank(query) => {
            let trimmed = java_trim(query);
            // Java `equalsIgnoreCase` 按 Unicode 大小写映射比较；Rust 用 Unicode 小写折叠近似，
            // 表名实际多为 ASCII，非 ASCII 特殊映射差异登记 parity。
            let folded = trimmed.to_lowercase();
            match names.iter().find(|name| name.to_lowercase() == folded) {
                Some(actual) => Ok(actual.clone()),
                None => Err(format!("Excel 工作表不存在：{trimmed}")),
            }
        }
        _ => Ok(first.clone()),
    }
}

/// 读取工作表：首行字段名（空表头用 `column{n}` 兜底），跳过全空行。
///
/// 形参 `range`：工作表值范围；
/// 形参 `style`：单元格样式范围（用于日期格式，可为 None）。
fn read_excel_sheet(range: &Range<Data>, style: Option<&StyleRange>) -> Vec<Map<String, Value>> {
    let Some((header_row, _)) = range.start() else {
        return Vec::new();
    };
    let Some((end_row, end_column)) = range.end() else {
        return Vec::new();
    };
    let format_code = |row: u32, column: u32| -> Option<String> {
        style
            .and_then(|style| style.get((row, column)))
            .and_then(|style| style.number_format.as_ref())
            .map(|format| format.format_code.clone())
            .filter(|code| !code.is_empty())
    };
    let cell_text = |row: u32, column: u32| -> String {
        let value = range.get_value((row, column));
        excel_cell_text(value, format_code(row, column).as_deref())
    };
    let field_names: Vec<String> = (0..=end_column)
        .map(|column| {
            let name = cell_text(header_row, column);
            if name.is_empty() {
                format!("column{}", column + 1)
            } else {
                name
            }
        })
        .collect();
    let mut rows = Vec::new();
    for row in header_row + 1..=end_row {
        if rows.len() >= MAX_ROWS {
            break;
        }
        let mut object = Map::new();
        let mut empty = true;
        for (column, name) in field_names.iter().enumerate() {
            let text = cell_text(row, column as u32);
            if !text.is_empty() {
                empty = false;
            }
            object.insert(name.clone(), Value::String(text));
        }
        if !empty {
            rows.push(object);
        }
    }
    rows
}

/// 读取单元格显示文本（按显示格式，去首尾空白），空安全。
///
/// 形参 `value`：单元格值（可为 None）；
/// 形参 `format_code`：数字格式代码（日期类）。
fn excel_cell_text(value: Option<&Data>, format_code: Option<&str>) -> String {
    let text = match value {
        None | Some(Data::Empty) => String::new(),
        Some(Data::String(text)) => text.clone(),
        Some(Data::Int(number)) => number.to_string(),
        Some(Data::Float(number)) => excel_general_number(*number),
        Some(Data::Bool(flag)) => if *flag { "TRUE" } else { "FALSE" }.to_owned(),
        Some(Data::DateTime(datetime)) => match format_code {
            Some(code) if !code.is_empty() => format_excel_datetime(code, datetime),
            _ => excel_datetime_fallback(datetime),
        },
        Some(Data::DateTimeIso(text)) | Some(Data::DurationIso(text)) => text.clone(),
        Some(Data::Error(error)) => error.to_string(),
    };
    java_trim(&text).to_owned()
}

/// Excel 常规数字格式：整数值按十进制，其余按 Java `Double.toString` 短表示。
///
/// 形参 `value`：浮点值。
fn excel_general_number(value: f64) -> String {
    if !value.is_finite() {
        return value.to_string();
    }
    if value.fract() == 0.0 && value.abs() < 1e15 {
        return (value as i64).to_string();
    }
    java_double_to_string(value)
}

/// 无样式信息时的日期/时间回退格式。
///
/// 形参 `datetime`：Excel 日期值。
fn excel_datetime_fallback(datetime: &ExcelDateTime) -> String {
    let (year, month, day, hour, minute, second, _) = datetime.to_ymd_hms_milli();
    if datetime.as_f64() < 1.0 {
        format!("{hour:02}:{minute:02}:{second:02}")
    } else if hour == 0 && minute == 0 && second == 0 {
        format!("{year:04}-{month:02}-{day:02}")
    } else {
        format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
    }
}

/// 按 Excel 数字格式代码格式化日期/时间（覆盖常见 y/m/d/h/s/AM-PM 组合）。
///
/// 形参 `code`：数字格式代码；
/// 形参 `datetime`：Excel 日期值。
fn format_excel_datetime(code: &str, datetime: &ExcelDateTime) -> String {
    if datetime.is_duration() {
        return format_excel_duration(datetime.as_f64());
    }
    let (year, month, day, hour, minute, second, milli) = datetime.to_ymd_hms_milli();
    let lower = code.to_ascii_lowercase();
    let ampm = lower.contains("am/pm") || lower.contains("a/p");
    let chars: Vec<char> = code.chars().collect();
    let mut output = String::new();
    let mut index = 0;
    let mut previous_time_token = false;
    while let Some(&ch) = chars.get(index) {
        match ch {
            '"' => {
                index += 1;
                while let Some(&literal) = chars.get(index) {
                    index += 1;
                    if literal == '"' {
                        break;
                    }
                    output.push(literal);
                }
            }
            '\\' => {
                index += 1;
                if let Some(&literal) = chars.get(index) {
                    output.push(literal);
                    index += 1;
                }
            }
            '_' | '*' => {
                index += 2;
            }
            '[' => {
                while chars.get(index).is_some_and(|ch| *ch != ']') {
                    index += 1;
                }
                index += 1;
            }
            ';' => break,
            ch if ch.is_ascii_alphabetic() => {
                let mut end = index;
                while chars
                    .get(end)
                    .is_some_and(|next| next.eq_ignore_ascii_case(&ch))
                {
                    end += 1;
                }
                let run = end - index;
                let lower_ch = ch.to_ascii_lowercase();
                let tail: String = chars[index..].iter().collect();
                let tail_lower = tail.to_ascii_lowercase();
                if lower_ch == 'a' && tail_lower.starts_with("am/pm") {
                    output.push_str(if hour < 12 { "AM" } else { "PM" });
                    index += 5;
                    previous_time_token = true;
                    continue;
                }
                if lower_ch == 'a' && tail_lower.starts_with("a/p") {
                    output.push_str(if hour < 12 { "A" } else { "P" });
                    index += 3;
                    previous_time_token = true;
                    continue;
                }
                match lower_ch {
                    'y' => output.push_str(&format_excel_year(year, run)),
                    'm' => {
                        let next_is_second = chars[end..]
                            .iter()
                            .find(|ch| ch.is_ascii_alphabetic())
                            .is_some_and(|ch| ch.eq_ignore_ascii_case(&'s'));
                        if previous_time_token || next_is_second {
                            output.push_str(&format_excel_minute(minute, run));
                            previous_time_token = true;
                        } else {
                            output.push_str(&format_excel_month(month, run));
                            previous_time_token = false;
                        }
                    }
                    'd' => {
                        output.push_str(&format_excel_day(year, month, day, run));
                        previous_time_token = false;
                    }
                    'h' => {
                        output.push_str(&format_excel_hour(hour, run, ampm));
                        previous_time_token = true;
                    }
                    's' => {
                        output.push_str(&format_excel_second(second, milli, run));
                        previous_time_token = true;
                    }
                    _ => {
                        for _ in 0..run {
                            output.push(ch);
                        }
                        previous_time_token = false;
                    }
                }
                index = end;
            }
            other => {
                output.push(other);
                index += 1;
            }
        }
    }
    output
}

/// 年份格式：`yy` 两位，其余四位。
///
/// 形参 `year`：年；
/// 形参 `run`：格式字母个数。
fn format_excel_year(year: u16, run: usize) -> String {
    if run == 2 {
        format!("{:02}", year % 100)
    } else {
        format!("{year:04}")
    }
}

/// 月份格式：`mmm/mmmm` 英文缩写/全名，其余按位数补零。
///
/// 形参 `month`：月；
/// 形参 `run`：格式字母个数。
fn format_excel_month(month: u8, run: usize) -> String {
    const SHORT: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    const LONG: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    match run {
        0 => String::new(),
        1 => month.to_string(),
        2 => format!("{month:02}"),
        3 => SHORT
            .get(usize::from(month.saturating_sub(1)))
            .copied()
            .unwrap_or_default()
            .to_owned(),
        _ => LONG
            .get(usize::from(month.saturating_sub(1)))
            .copied()
            .unwrap_or_default()
            .to_owned(),
    }
}

/// 日/星期格式：`ddd/dddd` 英文星期，其余按位数补零。
///
/// 形参 `year`：年；
/// 形参 `month`：月；
/// 形参 `day`：日；
/// 形参 `run`：格式字母个数。
fn format_excel_day(year: u16, month: u8, day: u8, run: usize) -> String {
    const SHORT: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const LONG: [&str; 7] = [
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
    ];
    match run {
        0 => String::new(),
        1 => day.to_string(),
        2 => format!("{day:02}"),
        3 => SHORT
            .get(weekday_index(
                i64::from(year),
                i64::from(month),
                i64::from(day),
            ))
            .copied()
            .unwrap_or_default()
            .to_owned(),
        _ => LONG
            .get(weekday_index(
                i64::from(year),
                i64::from(month),
                i64::from(day),
            ))
            .copied()
            .unwrap_or_default()
            .to_owned(),
    }
}

/// 小时格式：12 小时制（AM/PM）转换，`hh` 补零。
///
/// 形参 `hour`：24 小时制小时；
/// 形参 `run`：格式字母个数；
/// 形参 `ampm`：是否 12 小时制。
fn format_excel_hour(hour: u8, run: usize, ampm: bool) -> String {
    let value = if ampm {
        let value = hour % 12;
        if value == 0 { 12 } else { value }
    } else {
        hour
    };
    if run >= 2 {
        format!("{value:02}")
    } else {
        value.to_string()
    }
}

/// 分钟/秒格式：两位补零（一位不补）。
///
/// 形参 `value`：分钟或秒；
/// 形参 `run`：格式字母个数。
fn format_excel_minute(value: u8, run: usize) -> String {
    if run >= 2 {
        format!("{value:02}")
    } else {
        value.to_string()
    }
}

/// 秒格式：`ss` 两位补零，`sss` 追加毫秒。
///
/// 形参 `second`：秒；
/// 形参 `milli`：毫秒；
/// 形参 `run`：格式字母个数。
fn format_excel_second(second: u8, milli: u16, run: usize) -> String {
    if run >= 3 {
        format!("{second:02}.{milli:03}")
    } else {
        format_excel_minute(second, run)
    }
}

/// Excel 时间间隔格式（`[h]:mm:ss`）。
///
/// 形参 `value`：Excel 序列值（天）。
fn format_excel_duration(value: f64) -> String {
    if !value.is_finite() || value < 0.0 {
        return value.to_string();
    }
    let total_seconds = (value * 86_400.0).round() as i64;
    format!(
        "{}:{:02}:{:02}",
        total_seconds / 3600,
        (total_seconds % 3600) / 60,
        total_seconds % 60
    )
}

/// 测试 Excel 数据源：校验文件存在且能正常打开。
///
/// 形参 `source`：数据源配置。
fn test_excel_connection(source: &PanelDataSource) -> Result<(), String> {
    let path = require_excel_path(source)?;
    let _workbook = open_workbook_auto(&path).map_err(excel_open_error)?;
    Ok(())
}

/// 测试数据库连接：SQLite 执行 `SELECT 1`；MySQL/PostgreSQL 建立连接并校验。
///
/// 形参 `source`：数据源配置。
fn test_database_connection(source: &PanelDataSource) -> Result<(), String> {
    let url = require_jdbc_url(source)?;
    let dialect = dialect_for(&url).map_err(|error| format!("数据库连接失败：{error}"))?;
    match dialect {
        SqlDialect::Sqlite => {
            let path = sqlite_path(&url).map_err(|error| format!("数据库连接失败：{error}"))?;
            let connection = SqliteConnection::open(&path)
                .map_err(|error| format!("数据库连接失败：{error}"))?;
            connection
                .busy_timeout(SQLITE_BUSY_TIMEOUT)
                .map_err(|error| format!("数据库连接失败：{error}"))?;
            connection
                .query_row("SELECT 1", [], |_| Ok(()))
                .map_err(|error| format!("数据库连接校验失败：{error}"))
        }
        SqlDialect::MySql => test_mysql_connection(&url, source),
        SqlDialect::Postgres => test_postgres_connection(&url, source),
    }
}

/// 测试 MySQL 连接：连接超时 10s，`SELECT 1` 校验超时 3s。
///
/// 形参 `url`：JDBC URL。
fn test_mysql_connection(url: &str, source: &PanelDataSource) -> Result<(), String> {
    let url = url.to_owned();
    let source = source.clone();
    run_blocking_task(move || test_mysql_connection_blocking(&url, &source))
}

/// MySQL 连接测试的阻塞实现（在专用线程内创建临时运行时）。
///
/// 形参 `url`：JDBC URL。
fn test_mysql_connection_blocking(url: &str, source: &PanelDataSource) -> Result<(), String> {
    let options =
        mysql_connect_options(url, source).map_err(|error| format!("数据库连接失败：{error}"))?;
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("数据库连接失败：{error}"))?;
    runtime.block_on(async {
        let mut connection = tokio_timeout(
            Duration::from_secs(TIMEOUT_SECONDS),
            MySqlConnection::connect_with(&options),
        )
        .await
        .map_err(|_| "数据库连接失败：连接超时".to_owned())?
        .map_err(|error| format!("数据库连接失败：{error}"))?;
        let valid = tokio_timeout(
            Duration::from_secs(VALID_TIMEOUT_SECONDS),
            query("SELECT 1").execute(&mut connection),
        )
        .await
        .map_err(|_| "数据库连接校验失败".to_owned())?;
        valid
            .map(|_| ())
            .map_err(|error| format!("数据库连接校验失败：{error}"))
    })
}

/// 测试 PostgreSQL 连接：连接超时 10s，`SELECT 1` 校验超时 3s。
///
/// 形参 `url`：JDBC URL。
fn test_postgres_connection(url: &str, source: &PanelDataSource) -> Result<(), String> {
    let url = url.to_owned();
    let source = source.clone();
    run_blocking_task(move || test_postgres_connection_blocking(&url, &source))
}

/// PostgreSQL 连接测试的阻塞实现（在专用线程内创建临时运行时）。
///
/// 形参 `url`：JDBC URL。
fn test_postgres_connection_blocking(url: &str, source: &PanelDataSource) -> Result<(), String> {
    let options = postgres_connect_options(url, source)
        .map_err(|error| format!("数据库连接失败：{error}"))?;
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("数据库连接失败：{error}"))?;
    runtime.block_on(async {
        let mut connection = tokio_timeout(
            Duration::from_secs(TIMEOUT_SECONDS),
            PgConnection::connect_with(&options),
        )
        .await
        .map_err(|_| "数据库连接失败：连接超时".to_owned())?
        .map_err(|error| format!("数据库连接失败：{error}"))?;
        let valid = tokio_timeout(
            Duration::from_secs(VALID_TIMEOUT_SECONDS),
            query("SELECT 1").execute(&mut connection),
        )
        .await
        .map_err(|_| "数据库连接校验失败".to_owned())?;
        valid
            .map(|_| ())
            .map_err(|error| format!("数据库连接校验失败：{error}"))
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::env;
    use std::fs;
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::path::{Path, PathBuf};
    use std::process;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use rusqlite::Connection;

    use ol_core::print::model::{PanelDataSource, PanelDataset, PanelField};
    use serde_json::{Map, Value, json};
    use sqlx::ConnectOptions;

    use super::{
        DatasetFetcher, DefaultDatasetFetcher, MAX_ROWS, database_login, days_from_ymd,
        days_to_ymd, decode_pg_numeric, mysql_connect_options, mysql_value, normalize_select,
        parse_named_params, postgres_connect_options, postgres_value, resolve_jpath,
        test_connection,
    };
    use crate::designer::password::obfuscate;

    /// 构造数据源。
    fn source(kind: &str) -> PanelDataSource {
        PanelDataSource {
            r#type: Some(kind.to_owned()),
            ..PanelDataSource::default()
        }
    }

    /// 构造数据集。
    fn dataset(query: &str) -> PanelDataset {
        PanelDataset {
            query: Some(query.to_owned()),
            ..PanelDataset::default()
        }
    }

    /// 构造查询参数映射。
    fn params(entries: &[(&str, &str)]) -> HashMap<String, String> {
        entries
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    /// 构造独占临时目录 `%TEMP%/ol-designer-fetch-<pid>-<seq>`。
    fn temp_dir() -> PathBuf {
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!("ol-designer-fetch-{}-{sequence}", process::id()));
        fs::create_dir_all(&dir).expect("应可创建临时目录");
        dir
    }

    /// 创建 SQLite 库文件并返回 `jdbc:sqlite:` URL。
    fn sqlite_url(dir: &Path, script: &str) -> String {
        let path = dir.join("data.db");
        let connection = Connection::open(&path).expect("应可创建临时库");
        connection.execute_batch(script).expect("初始化 SQL 失败");
        drop(connection);
        format!("jdbc:sqlite:{}", path.display())
    }

    /// 可停止的本地 HTTP 假服务：Drop 时自连接唤醒阻塞 accept 并 join，保证线程退出/端口释放。
    struct TestServer {
        /// 访问 URL。
        url: String,
        /// 监听地址（Drop 时自连接唤醒阻塞 accept）。
        address: SocketAddr,
        /// 停止标志。
        stop: Arc<AtomicBool>,
        /// 服务线程句柄。
        handle: Option<JoinHandle<()>>,
    }

    impl TestServer {
        /// 返回访问 URL。
        fn url(&self) -> &str {
            &self.url
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            // 自连接唤醒阻塞在 accept 的服务线程；该连接被 accept 后按停止标志直接退出。
            let _ = TcpStream::connect(self.address);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    /// 启动可停止的 HTTP 假服务（指定状态码、响应体与可选响应延迟）。
    fn spawn_http(status: u16, body: String, delay: Duration) -> TestServer {
        let listener = TcpListener::bind("127.0.0.1:0").expect("应可绑定本地端口");
        let address = listener.local_addr().expect("应可读取本地地址");
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("ol-test-http".to_owned())
            .spawn(move || {
                loop {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            if flag.load(Ordering::SeqCst) {
                                break;
                            }
                            // 在途连接限时读取，避免异常客户端不发送请求导致 Drop join 卡住。
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            // 读到完整请求头（含空行）再响应：未读净请求即关闭会在 Windows 触发 RST。
                            let mut request = Vec::new();
                            let mut chunk = [0_u8; 1024];
                            loop {
                                match stream.read(&mut chunk) {
                                    Ok(0) => break,
                                    Ok(read) => {
                                        request.extend_from_slice(&chunk[..read]);
                                        if request.windows(4).any(|window| window == b"\r\n\r\n")
                                        {
                                            break;
                                        }
                                        if request.len() > 64 * 1024 {
                                            break;
                                        }
                                    }
                                    Err(_) => break,
                                }
                            }
                            if !delay.is_zero() {
                                thread::sleep(delay);
                            }
                            let reason = if status == 200 { "OK" } else { "ERR" };
                            let response = format!(
                                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(response.as_bytes());
                        }
                        Err(_) if flag.load(Ordering::SeqCst) => break,
                        Err(_) => thread::sleep(Duration::from_millis(5)),
                    }
                }
            })
            .expect("应可启动测试 HTTP 线程");
        TestServer {
            url: format!("http://{address}/data"),
            address,
            stop,
            handle: Some(handle),
        }
    }

    /// 用默认取数器取 JSON 行。
    fn fetch_json(url: &str, query: &str) -> Result<Vec<Map<String, Value>>, String> {
        DefaultDatasetFetcher::new().fetch(
            &PanelDataSource {
                r#type: Some("JSON_URL".to_owned()),
                json_url: Some(url.to_owned()),
                ..PanelDataSource::default()
            },
            &dataset(query),
            &HashMap::new(),
            &[],
            &[],
        )
    }

    #[test]
    fn should_resolve_jpath_subset() {
        let root = json!({
            "a": {"b": {"c": 7}},
            "items": [{"code": "A1"}, {"code": "B2"}],
            "list": [1, 2],
            "scalar": 5,
            "nil": null
        });
        assert_eq!(resolve_jpath(&root, "$"), Some(root.clone()));
        assert_eq!(resolve_jpath(&root, "  "), Some(root.clone()));
        assert_eq!(resolve_jpath(&root, "$."), Some(root.clone()));
        assert_eq!(resolve_jpath(&root, "$.a.b.c"), Some(json!(7)));
        assert_eq!(
            resolve_jpath(&root, "$.items[*]"),
            Some(json!([{"code": "A1"}, {"code": "B2"}]))
        );
        assert_eq!(resolve_jpath(&root, "$.list[*]"), Some(json!([1, 2])));
        assert_eq!(
            resolve_jpath(&root, "$.items"),
            Some(json!([{"code": "A1"}, {"code": "B2"}]))
        );
        assert_eq!(resolve_jpath(&root, "$.scalar"), Some(json!(5)));
        assert_eq!(resolve_jpath(&root, "$.nil"), Some(Value::Null));
        assert_eq!(resolve_jpath(&root, "$.missing"), None);
        assert_eq!(resolve_jpath(&root, "$.a.b.c.d"), None);
        assert_eq!(resolve_jpath(&root, "$.items[*].code"), None);
        assert_eq!(resolve_jpath(&root, "$.scalar[*]"), None);
        assert_eq!(resolve_jpath(&root, "a.b"), None);
        assert_eq!(resolve_jpath(&json!([1, 2]), "$[*]"), Some(json!([1, 2])));
        assert_eq!(resolve_jpath(&json!({"a": 1}), "$[*]"), None);
    }

    #[test]
    fn should_parse_named_params_like_source_regex() {
        let (sql, names) = parse_named_params(
            "SELECT * FROM t WHERE a = :a AND b = :b2 AND c = :a AND d = x::int",
        );
        assert_eq!(
            sql,
            "SELECT * FROM t WHERE a = ? AND b = ? AND c = ? AND d = x::int"
        );
        assert_eq!(names, ["a", "b2", "a"]);
        // 与源一致：字符串字面量内的 :name 同样被替换（源正则不区分引号）。
        let (sql, names) = parse_named_params("SELECT ':literal', :y_1, :1z, :");
        assert_eq!(sql, "SELECT '?', ?, :1z, :");
        assert_eq!(names, ["literal", "y_1"]);
        let (sql, names) = parse_named_params("SELECT 1");
        assert_eq!(sql, "SELECT 1");
        assert!(names.is_empty());
    }

    #[test]
    fn should_normalize_single_select_or_with_statement() {
        assert_eq!(
            normalize_select(Some(" select 1 ; ")).as_deref(),
            Ok("select 1")
        );
        assert_eq!(
            normalize_select(Some("WITH x AS (SELECT 1) SELECT * FROM x")).as_deref(),
            Ok("WITH x AS (SELECT 1) SELECT * FROM x")
        );
        for query in [
            Some("DELETE FROM mtrl"),
            Some("SELECT 1; SELECT 2"),
            Some("SELECT 'a;b'"),
            None,
            Some(""),
        ] {
            let error = normalize_select(query).expect_err("应拒绝");
            assert!(
                error == "仅允许 SELECT/WITH 查询" || error == "仅允许单条 SQL 语句",
                "query={query:?}, error={error}"
            );
        }
    }

    #[test]
    fn should_extract_database_login_from_configured_fields() {
        let source = PanelDataSource {
            username: Some("app".to_owned()),
            password: Some(obfuscate("p@ss中文")),
            ..PanelDataSource::default()
        };
        let login = database_login(&source);
        assert_eq!(login.username, "app");
        assert_eq!(login.password, "p@ss中文");
        // 缺失或非法密码按源 deobfuscate 返回空串。
        let empty = database_login(&PanelDataSource::default());
        assert_eq!(empty.username, "");
        assert_eq!(empty.password, "");
        let invalid = PanelDataSource {
            username: Some(String::new()),
            password: Some("not-base64!!".to_owned()),
            ..PanelDataSource::default()
        };
        let login = database_login(&invalid);
        assert_eq!(login.username, "");
        assert_eq!(login.password, "");
    }

    #[test]
    fn should_build_mysql_options_from_jdbc_url_and_config_credentials() {
        let source = PanelDataSource {
            username: Some("app".to_owned()),
            password: Some(obfuscate("secret")),
            ..PanelDataSource::default()
        };
        let options = mysql_connect_options(
            "jdbc:mysql://db.example:3307/appdb?useSSL=false&charset=utf8mb4",
            &source,
        )
        .expect("MySQL 选项应可解析");
        assert_eq!(options.get_host(), "db.example");
        assert_eq!(options.get_port(), 3307);
        assert_eq!(options.get_database(), Some("appdb"));
        assert_eq!(options.get_username(), "app");
        assert_eq!(options.to_url_lossy().password(), Some("secret"));

        // 显式配置覆盖 JDBC URL 内嵌 userinfo（对齐源 DriverManager 显式传参）。
        let options = mysql_connect_options(
            "jdbc:mysql://urluser:urlpass@db.example/appdb",
            &PanelDataSource {
                username: Some("app".to_owned()),
                password: Some(obfuscate("secret")),
                ..PanelDataSource::default()
            },
        )
        .expect("MySQL 选项应可解析");
        assert_eq!(options.get_username(), "app");
        assert_eq!(options.to_url_lossy().password(), Some("secret"));

        // 无端口使用 sqlx 默认 3306；无端点为空、参数仍可解析。
        let options = mysql_connect_options(
            "jdbc:mysql://db.example/appdb?useUnicode=true&characterEncoding=utf8",
            &PanelDataSource::default(),
        )
        .expect("MySQL 选项应可解析");
        assert_eq!(options.get_port(), 3306);
        assert_eq!(options.get_database(), Some("appdb"));
        assert_eq!(options.get_username(), "");
    }

    #[test]
    fn should_build_postgres_options_from_jdbc_url_and_config_credentials() {
        let source = PanelDataSource {
            username: Some("app".to_owned()),
            password: Some(obfuscate("secret")),
            ..PanelDataSource::default()
        };
        let options = postgres_connect_options(
            "jdbc:postgresql://pg.example:5433/appdb?sslmode=disable",
            &source,
        )
        .expect("PostgreSQL 选项应可解析");
        assert_eq!(options.get_host(), "pg.example");
        assert_eq!(options.get_port(), 5433);
        assert_eq!(options.get_database(), Some("appdb"));
        assert_eq!(options.get_username(), "app");
        assert_eq!(options.to_url_lossy().password(), Some("secret"));

        let options = postgres_connect_options(
            "jdbc:postgresql://urluser:urlpass@pg.example/appdb",
            &PanelDataSource {
                username: Some("app".to_owned()),
                password: Some(obfuscate("secret")),
                ..PanelDataSource::default()
            },
        )
        .expect("PostgreSQL 选项应可解析");
        assert_eq!(options.get_username(), "app");
        assert_eq!(options.to_url_lossy().password(), Some("secret"));

        let options = postgres_connect_options(
            "jdbc:postgresql://pg.example/appdb",
            &PanelDataSource::default(),
        )
        .expect("PostgreSQL 选项应可解析");
        assert_eq!(options.get_port(), 5432);
        assert_eq!(options.get_username(), "");
    }

    #[test]
    fn should_bind_named_param_limit_rows_and_apply_calc_fields_on_sqlite() {
        let dir = temp_dir();
        let url = sqlite_url(
            &dir,
            "CREATE TABLE mtrl(code TEXT, name TEXT, qty INTEGER);\
             INSERT INTO mtrl VALUES ('A1','电感',3),('B2','电容',4);",
        );
        let mut source = source("DATABASE");
        source.jdbc_url = Some(url);
        let mut target = dataset("SELECT code, name, qty FROM mtrl WHERE code = :code");
        target.calc_fields = vec![PanelField {
            id: Some("double_qty".to_owned()),
            formula: Some("$P{qty} * 2".to_owned()),
            ..PanelField::default()
        }];
        let rows = DefaultDatasetFetcher::new()
            .fetch_dataset(&source, &target, &params(&[("code", "A1")]))
            .expect("取数应成功");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get("code"), Some(&Value::String("A1".to_owned())));
        assert_eq!(rows[0].get("name"), Some(&Value::String("电感".to_owned())));
        assert_eq!(rows[0].get("qty"), Some(&json!(3)));
        assert_eq!(
            rows[0].get("double_qty"),
            Some(&Value::String("6".to_owned()))
        );

        let rows = DefaultDatasetFetcher::new()
            .fetch_dataset(&source, &target, &params(&[("code", "missing")]))
            .expect("取数应成功");
        assert!(rows.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn should_bind_missing_named_param_as_null() {
        let dir = temp_dir();
        let url = sqlite_url(&dir, "CREATE TABLE t(x INTEGER); INSERT INTO t VALUES (1);");
        let mut source = source("DATABASE");
        source.jdbc_url = Some(url);
        let target = dataset("SELECT :missing IS NULL AS empty");
        let rows = DefaultDatasetFetcher::new()
            .fetch_dataset(&source, &target, &HashMap::new())
            .expect("取数应成功");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get("empty"), Some(&json!(1)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn should_limit_rows_to_max_rows_on_sqlite() {
        let dir = temp_dir();
        let url = sqlite_url(&dir, "CREATE TABLE ignored(x INTEGER);");
        let mut source = source("DATABASE");
        source.jdbc_url = Some(url);
        let target = dataset(
            "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 1005) SELECT x FROM cnt",
        );
        let rows = DefaultDatasetFetcher::new()
            .fetch_dataset(&source, &target, &HashMap::new())
            .expect("取数应成功");
        assert_eq!(rows.len(), MAX_ROWS);
        assert_eq!(rows[0].get("x"), Some(&json!(1)));
        assert_eq!(rows[MAX_ROWS - 1].get("x"), Some(&json!(MAX_ROWS as i64)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn should_timeout_long_running_sqlite_query() {
        let dir = temp_dir();
        let url = sqlite_url(&dir, "CREATE TABLE ignored(x INTEGER);");
        let mut source = source("DATABASE");
        source.jdbc_url = Some(url);
        let target = dataset(
            "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 1000000000) SELECT count(*) FROM cnt",
        );
        let fetcher = DefaultDatasetFetcher::with_timeouts(
            Duration::from_secs(10),
            Duration::from_millis(100),
        );
        let error = fetcher
            .fetch_dataset(&source, &target, &HashMap::new())
            .expect_err("应超时");
        assert!(error.starts_with("数据库取数失败："), "{error}");
        assert!(error.contains("查询超时"), "{error}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn should_reject_non_select_and_unsupported_jdbc_url() {
        let mut source = source("DATABASE");
        source.jdbc_url = Some("jdbc:h2:mem:demo".to_owned());
        let error = DefaultDatasetFetcher::new()
            .fetch_dataset(&source, &dataset("DELETE FROM mtrl"), &HashMap::new())
            .expect_err("非 SELECT 应失败");
        assert_eq!(error, "仅允许 SELECT/WITH 查询");

        let error = DefaultDatasetFetcher::new()
            .fetch_dataset(&source, &dataset("SELECT 1"), &HashMap::new())
            .expect_err("H2 不支持");
        assert!(error.contains("不支持的 JDBC URL"), "{error}");

        source.jdbc_url = Some(String::new());
        let error = DefaultDatasetFetcher::new()
            .fetch_dataset(&source, &dataset("SELECT 1"), &HashMap::new())
            .expect_err("空 URL 应失败");
        assert_eq!(error, "JDBC URL 未配置");
    }

    #[test]
    fn should_test_sqlite_connection_and_reject_h2() {
        let dir = temp_dir();
        let url = sqlite_url(&dir, "CREATE TABLE t(x INTEGER);");
        let source = PanelDataSource {
            r#type: Some("DATABASE".to_owned()),
            jdbc_url: Some(url),
            ..PanelDataSource::default()
        };
        assert_eq!(test_connection(&source), Ok(()));
        let h2 = PanelDataSource {
            r#type: Some("DATABASE".to_owned()),
            jdbc_url: Some("jdbc:h2:mem:x".to_owned()),
            ..PanelDataSource::default()
        };
        let error = test_connection(&h2).expect_err("H2 应拒绝");
        assert!(error.contains("不支持的 JDBC URL"), "{error}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn should_reject_unsupported_or_missing_source_configuration() {
        let mut unsupported = source("XML");
        let error = DefaultDatasetFetcher::new()
            .fetch_dataset(&unsupported, &dataset("SELECT 1"), &HashMap::new())
            .expect_err("类型不支持");
        assert_eq!(error, "不支持的数据源类型：XML");
        unsupported.r#type = None;
        let error = DefaultDatasetFetcher::new()
            .fetch_dataset(&unsupported, &dataset("SELECT 1"), &HashMap::new())
            .expect_err("类型缺失");
        assert_eq!(error, "不支持的数据源类型：null");
        assert_eq!(
            test_connection(&source("EXCEL")).expect_err("缺路径"),
            "Excel 文件路径未配置"
        );
        assert_eq!(
            test_connection(&source("JSON_URL")).expect_err("缺 URL"),
            "JSON URL 未配置"
        );
    }

    #[test]
    fn should_fetch_json_rows_with_jpath_and_scalar_values() {
        let body = r#"{"items":[{"code":"A1","qty":3,"ok":true},{"code":"B2","nested":{"a":1}}],"meta":{"n":2},"scalars":[1,"x",null,true],"nil":null}"#.to_owned();
        let server = spawn_http(200, body, Duration::ZERO);

        let rows = fetch_json(server.url(), "$.items[*]").expect("应成功");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].get("code"), Some(&Value::String("A1".to_owned())));
        assert_eq!(rows[0].get("qty"), Some(&Value::String("3".to_owned())));
        assert_eq!(rows[0].get("ok"), Some(&Value::String("true".to_owned())));
        assert_eq!(
            rows[1].get("nested"),
            Some(&Value::String("{\"a\":1}".to_owned()))
        );

        let rows = fetch_json(server.url(), "$.meta").expect("应成功");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get("n"), Some(&Value::String("2".to_owned())));

        let rows = fetch_json(server.url(), "$").expect("应成功");
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].get("items"),
            Some(&Value::String(
                "[{\"code\":\"A1\",\"qty\":3,\"ok\":true},{\"code\":\"B2\",\"nested\":{\"a\":1}}]"
                    .to_owned()
            ))
        );

        let rows = fetch_json(server.url(), "$.scalars").expect("应成功");
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].get("value"), Some(&Value::String("1".to_owned())));
        assert_eq!(rows[1].get("value"), Some(&Value::String("x".to_owned())));
        assert_eq!(rows[2].get("value"), Some(&Value::Null));
        assert_eq!(
            rows[3].get("value"),
            Some(&Value::String("true".to_owned()))
        );

        let rows = fetch_json(server.url(), "$.items").expect("应成功");
        assert_eq!(rows.len(), 2);
        let rows = fetch_json(server.url(), "$.nil").expect("应成功");
        assert!(rows.is_empty());
    }

    #[test]
    fn should_report_json_jpath_errors_like_source() {
        let server = spawn_http(200, r#"{"items":[],"scalar":1}"#.to_owned(), Duration::ZERO);
        assert_eq!(
            fetch_json(server.url(), "items").expect_err("必须以 $ 开头"),
            "jpath 必须以 $ 开头：items"
        );
        assert_eq!(
            fetch_json(server.url(), "$.missing").expect_err("路径不存在"),
            "jpath 路径不存在：$.missing"
        );
        assert_eq!(
            fetch_json(server.url(), "$.scalar[*]").expect_err("[*] 非数组"),
            "jpath [*] 只能作用于数组：$.scalar[*]"
        );
    }

    #[test]
    fn should_report_json_http_and_parse_errors() {
        let error = fetch_json("file:///C:/secret.json", "$").expect_err("file 协议应拒绝");
        assert_eq!(error, "JSON URL 仅支持 http/https 协议");
        let error = fetch_json("not a url", "$").expect_err("格式非法");
        assert_eq!(error, "JSON URL 格式无效：not a url");
        // Java URI 对裸 `http://` 抛 Expected authority → 源文案为格式无效。
        let error = fetch_json("http://", "$").expect_err("裸 scheme 格式无效");
        assert_eq!(error, "JSON URL 格式无效：http://");
        let error = fetch_json("https://", "$").expect_err("裸 scheme 格式无效");
        assert_eq!(error, "JSON URL 格式无效：https://");
        let error = fetch_json("http://?x=1", "$").expect_err("空 authority 缺主机名");
        assert_eq!(error, "JSON URL 缺少主机名：http://?x=1");
        let error = fetch_json("https:///path", "$").expect_err("空 authority");
        assert_eq!(error, "JSON URL 缺少主机名：https:///path");
        for malformed in ["http:/example.com", "http:example.com", "https:example.com"] {
            let error = fetch_json(malformed, "$").expect_err("无 authority 应缺主机名");
            assert_eq!(error, format!("JSON URL 缺少主机名：{malformed}"));
        }
        let error = fetch_json("http:\\example.com", "$").expect_err("反斜杠格式无效");
        assert_eq!(error, "JSON URL 格式无效：http:\\example.com");
        let error = fetch_json("ftp://example.com/x", "$").expect_err("协议非法");
        assert_eq!(error, "JSON URL 仅支持 http/https 协议");

        let status_server = spawn_http(500, "oops".to_owned(), Duration::ZERO);
        assert_eq!(
            fetch_json(status_server.url(), "$").expect_err("500"),
            "JSON 接口返回状态码：500"
        );
        let invalid_server = spawn_http(200, "{bad".to_owned(), Duration::ZERO);
        let error = fetch_json(invalid_server.url(), "$").expect_err("解析失败");
        assert!(error.starts_with("JSON 解析失败："), "{error}");

        let missing = PanelDataSource {
            r#type: Some("JSON_URL".to_owned()),
            ..PanelDataSource::default()
        };
        let error = DefaultDatasetFetcher::new()
            .fetch_dataset(&missing, &dataset("$"), &HashMap::new())
            .expect_err("缺 URL");
        assert_eq!(error, "JSON URL 未配置");
    }

    #[test]
    fn should_limit_json_rows_and_apply_calc_fields() {
        let mut items = String::from("{\"items\":[");
        for index in 0..1005 {
            if index > 0 {
                items.push(',');
            }
            items.push_str(&format!("{{\"qty\":{index}}}"));
        }
        items.push_str("]}");
        let server = spawn_http(200, items, Duration::ZERO);
        let fetcher = DefaultDatasetFetcher::new();
        let mut target = dataset("$.items[*]");
        target.calc_fields = vec![PanelField {
            id: Some("double".to_owned()),
            formula: Some("$P{qty} * 2".to_owned()),
            ..PanelField::default()
        }];
        let rows = fetcher
            .fetch_dataset(
                &PanelDataSource {
                    r#type: Some("JSON_URL".to_owned()),
                    json_url: Some(server.url().to_owned()),
                    ..PanelDataSource::default()
                },
                &target,
                &HashMap::new(),
            )
            .expect("应成功");
        assert_eq!(rows.len(), MAX_ROWS);
        assert_eq!(
            rows[10].get("double"),
            Some(&Value::String("20".to_owned()))
        );
    }

    #[test]
    fn should_timeout_slow_json_request() {
        let server = spawn_http(200, "{}".to_owned(), Duration::from_millis(300));
        let fetcher = DefaultDatasetFetcher::with_timeouts(
            Duration::from_millis(100),
            Duration::from_secs(10),
        );
        let error = fetcher
            .fetch(
                &PanelDataSource {
                    r#type: Some("JSON_URL".to_owned()),
                    json_url: Some(server.url().to_owned()),
                    ..PanelDataSource::default()
                },
                &dataset("$"),
                &HashMap::new(),
                &[],
                &[],
            )
            .expect_err("应超时");
        assert!(error.starts_with("JSON 请求失败："), "{error}");
    }

    #[test]
    fn should_test_json_connection_with_get_only() {
        let server = spawn_http(200, "{}".to_owned(), Duration::ZERO);
        let source = PanelDataSource {
            r#type: Some("JSON_URL".to_owned()),
            json_url: Some(server.url().to_owned()),
            ..PanelDataSource::default()
        };
        assert_eq!(test_connection(&source), Ok(()));
        let bad = spawn_http(404, String::new(), Duration::ZERO);
        let source = PanelDataSource {
            r#type: Some("JSON_URL".to_owned()),
            json_url: Some(bad.url().to_owned()),
            ..PanelDataSource::default()
        };
        assert_eq!(
            test_connection(&source).expect_err("404"),
            "JSON 接口返回状态码：404"
        );
    }

    /// 创建基础 Excel 夹具并返回文件路径。
    fn write_basic_excel(dir: &Path) -> PathBuf {
        let path = dir.join("data.xlsx");
        let mut workbook = rust_xlsxwriter::Workbook::new();
        let sheet = workbook.add_worksheet();
        sheet.set_name("物料").expect("sheet 名应有效");
        sheet.write_string(0, 0, "code").expect("写表头");
        sheet.write_string(0, 1, "qty").expect("写表头");
        sheet.write_string(0, 2, "").expect("写空表头");
        sheet.write_boolean(0, 3, true).expect("写表头");
        sheet.write_string(1, 0, " A1 ").expect("写数据");
        sheet.write_number(1, 1, 2.5).expect("写数据");
        sheet.write_string(1, 2, "x").expect("写数据");
        sheet.write_boolean(1, 3, false).expect("写数据");
        // 第 2 行全空，应跳过。
        sheet.write_string(3, 0, "B2").expect("写数据");
        workbook.save(&path).expect("保存 Excel");
        path
    }

    #[test]
    fn should_match_excel_sheet_name_ignoring_case() {
        // 源 POI `Workbook.getSheet(trim)` 用 equalsIgnoreCase：`sheet1` 应命中 `Sheet1`。
        let dir = temp_dir();
        let path = dir.join("case.xlsx");
        let mut workbook = rust_xlsxwriter::Workbook::new();
        let sheet = workbook.add_worksheet();
        sheet.set_name("Sheet1").expect("sheet 名应有效");
        sheet.write_string(0, 0, "code").expect("写表头");
        sheet.write_string(1, 0, "A1").expect("写数据");
        workbook.save(&path).expect("保存 Excel");
        let source = PanelDataSource {
            r#type: Some("EXCEL".to_owned()),
            excel_path: Some(path.display().to_string()),
            ..PanelDataSource::default()
        };
        let rows = DefaultDatasetFetcher::new()
            .fetch_dataset(&source, &dataset("sheet1"), &HashMap::new())
            .expect("小写表名应命中 Sheet1");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get("code"), Some(&Value::String("A1".to_owned())));
        // 首尾空白先按 Java trim 去除，再大小写不敏感比较。
        let rows = DefaultDatasetFetcher::new()
            .fetch_dataset(&source, &dataset("  SHEET1 "), &HashMap::new())
            .expect("大写表名应命中 Sheet1");
        assert_eq!(rows.len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn should_read_excel_first_row_as_fields_and_skip_empty_rows() {
        let dir = temp_dir();
        let path = write_basic_excel(&dir);
        let source = PanelDataSource {
            r#type: Some("EXCEL".to_owned()),
            excel_path: Some(path.display().to_string()),
            ..PanelDataSource::default()
        };
        let rows = DefaultDatasetFetcher::new()
            .fetch_dataset(&source, &dataset("物料"), &HashMap::new())
            .expect("应成功");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].get("code"), Some(&Value::String("A1".to_owned())));
        assert_eq!(rows[0].get("qty"), Some(&Value::String("2.5".to_owned())));
        assert_eq!(rows[0].get("column3"), Some(&Value::String("x".to_owned())));
        assert_eq!(
            rows[0].get("TRUE"),
            Some(&Value::String("FALSE".to_owned()))
        );
        assert_eq!(rows[1].get("code"), Some(&Value::String("B2".to_owned())));

        // 空 query 取首个 sheet。
        let rows = DefaultDatasetFetcher::new()
            .fetch_dataset(&source, &dataset(" "), &HashMap::new())
            .expect("应成功");
        assert_eq!(rows.len(), 2);

        assert_eq!(
            DefaultDatasetFetcher::new()
                .fetch_dataset(&source, &dataset("Nope"), &HashMap::new())
                .expect_err("sheet 不存在"),
            "Excel 工作表不存在：Nope"
        );
        assert_eq!(test_connection(&source), Ok(()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn should_format_excel_dates_booleans_and_numbers() {
        let dir = temp_dir();
        let path = dir.join("dates.xlsx");
        let mut workbook = rust_xlsxwriter::Workbook::new();
        let sheet = workbook.add_worksheet();
        sheet.write_string(0, 0, "when").expect("写表头");
        sheet.write_string(0, 1, "amount").expect("写表头");
        let date_format = rust_xlsxwriter::Format::new().set_num_format("yyyy-mm-dd");
        let date = rust_xlsxwriter::ExcelDateTime::from_ymd(2024, 1, 2).expect("日期有效");
        sheet
            .write_datetime_with_format(1, 0, &date, &date_format)
            .expect("写日期");
        sheet.write_number(1, 1, 3).expect("写整数");
        workbook.save(&path).expect("保存 Excel");

        let source = PanelDataSource {
            r#type: Some("EXCEL".to_owned()),
            excel_path: Some(path.display().to_string()),
            ..PanelDataSource::default()
        };
        let rows = DefaultDatasetFetcher::new()
            .fetch_dataset(&source, &dataset(""), &HashMap::new())
            .expect("应成功");
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].get("when"),
            Some(&Value::String("2024-01-02".to_owned())),
            "日期按单元格格式输出"
        );
        assert_eq!(rows[0].get("amount"), Some(&Value::String("3".to_owned())));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn should_reject_missing_or_invalid_excel_path() {
        let dir = temp_dir();
        let missing = PanelDataSource {
            r#type: Some("EXCEL".to_owned()),
            excel_path: Some(dir.join("missing.xlsx").display().to_string()),
            ..PanelDataSource::default()
        };
        let error = DefaultDatasetFetcher::new()
            .fetch_dataset(&missing, &dataset(""), &HashMap::new())
            .expect_err("缺文件");
        assert!(error.starts_with("Excel 文件不存在："), "{error}");
        let invalid = PanelDataSource {
            r#type: Some("EXCEL".to_owned()),
            excel_path: Some("C:/invalid*path/data.xlsx".to_owned()),
            ..PanelDataSource::default()
        };
        let error = DefaultDatasetFetcher::new()
            .fetch_dataset(&invalid, &dataset(""), &HashMap::new())
            .expect_err("非法字符");
        assert!(error.starts_with("Excel "), "{error}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn should_read_workbook_without_data_as_empty() {
        let dir = temp_dir();
        let path = dir.join("empty.xlsx");
        let mut workbook = rust_xlsxwriter::Workbook::new();
        if workbook.save(&path).is_err() {
            let _ = fs::remove_dir_all(&dir);
            return;
        }
        let source = PanelDataSource {
            r#type: Some("EXCEL".to_owned()),
            excel_path: Some(path.display().to_string()),
            ..PanelDataSource::default()
        };
        let rows = DefaultDatasetFetcher::new()
            .fetch_dataset(&source, &dataset(""), &HashMap::new())
            .expect("空工作簿应可读取");
        assert!(rows.is_empty(), "空工作表不产生数据行");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn should_decode_mysql_binary_values() {
        assert_eq!(mysql_value("INT", &3_i32.to_le_bytes()), json!(3));
        assert_eq!(
            mysql_value("BIGINT UNSIGNED", &u64::MAX.to_le_bytes()),
            json!(u64::MAX)
        );
        assert_eq!(mysql_value("BOOLEAN", &[1]), json!(true));
        assert_eq!(mysql_value("BOOLEAN", &[0]), json!(false));
        assert_eq!(
            mysql_value("DECIMAL", b"12.50"),
            Value::String("12.50".to_owned())
        );
        assert_eq!(
            mysql_value("VARCHAR", "电感".as_bytes()),
            Value::String("电感".to_owned())
        );
        assert_eq!(mysql_value("BIT", &[0x01, 0x02]), json!(258));
        // DATETIME: length=7, year=2024 LE, month=1, day=2, hour=3, minute=4, second=5。
        let mut datetime = vec![7, 0xE8, 0x07, 1, 2, 3, 4, 5];
        assert_eq!(
            mysql_value("DATETIME", &datetime),
            Value::String("2024-01-02 03:04:05.0".to_owned())
        );
        // 带微秒（length=11，micros=123456 LE）。
        datetime.extend_from_slice(&123_456_u32.to_le_bytes());
        datetime[0] = 11;
        assert_eq!(
            mysql_value("DATETIME", &datetime),
            Value::String("2024-01-02 03:04:05.123456".to_owned())
        );
        // DATE: length=4。
        assert_eq!(
            mysql_value("DATE", &[4, 0xE8, 0x07, 1, 2]),
            Value::String("2024-01-02".to_owned())
        );
    }

    #[test]
    fn should_decode_postgres_binary_values() {
        assert_eq!(postgres_value("bool", &[1]), json!(true));
        assert_eq!(postgres_value("int4", &42_i32.to_be_bytes()), json!(42));
        assert_eq!(postgres_value("int8", &(-9_i64).to_be_bytes()), json!(-9));
        assert_eq!(postgres_value("float8", &2.5_f64.to_be_bytes()), json!(2.5));
        assert_eq!(
            postgres_value("text", "电感".as_bytes()),
            Value::String("电感".to_owned())
        );
        assert_eq!(
            postgres_value("jsonb", b"\x01{\"a\":1}"),
            Value::String("{\"a\":1}".to_owned())
        );
        // 2024-01-02（自 2000-01-01 起 8767 天）。
        assert_eq!(
            postgres_value("date", &8767_i32.to_be_bytes()),
            Value::String("2024-01-02".to_owned())
        );
        let micros = (8767_i64 * 86_400 + 3 * 3600 + 4 * 60 + 5) * 1_000_000;
        assert_eq!(
            postgres_value("timestamp", &micros.to_be_bytes()),
            Value::String("2024-01-02 03:04:05.0".to_owned())
        );
        let uuid = [
            0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0x4d, 0xef, 0x8a, 0xbc, 0xde, 0xf0, 0x11, 0x22,
            0x33, 0x44,
        ];
        assert_eq!(
            postgres_value("uuid", &uuid),
            Value::String("12345678-9abc-4def-8abc-def011223344".to_owned())
        );
        // numeric 123.45：ndigits=2, weight=0, sign=0, dscale=2, digits=[123,4500]。
        let mut numeric = Vec::new();
        numeric.extend_from_slice(&2_i16.to_be_bytes());
        numeric.extend_from_slice(&0_i16.to_be_bytes());
        numeric.extend_from_slice(&0_u16.to_be_bytes());
        numeric.extend_from_slice(&2_u16.to_be_bytes());
        numeric.extend_from_slice(&123_u16.to_be_bytes());
        numeric.extend_from_slice(&4500_u16.to_be_bytes());
        assert_eq!(decode_pg_numeric(&numeric), "123.45");
        // numeric -0.5：ndigits=1, weight=-1, sign=0x4000, dscale=1, digits=[5000]。
        let mut negative = Vec::new();
        negative.extend_from_slice(&1_i16.to_be_bytes());
        negative.extend_from_slice(&(-1_i16).to_be_bytes());
        negative.extend_from_slice(&0x4000_u16.to_be_bytes());
        negative.extend_from_slice(&1_u16.to_be_bytes());
        negative.extend_from_slice(&5000_u16.to_be_bytes());
        assert_eq!(decode_pg_numeric(&negative), "-0.5");
    }

    #[test]
    fn should_convert_civil_dates_in_both_directions() {
        assert_eq!(days_to_ymd(0), (1970, 1, 1));
        assert_eq!(days_to_ymd(-1), (1969, 12, 31));
        assert_eq!(days_from_ymd(1970, 1, 1), 0);
        assert_eq!(days_from_ymd(2024, 1, 2), 19_724);
        for (year, month, day) in [(2000, 2, 29), (1999, 12, 31), (2100, 3, 1)] {
            let days = days_from_ymd(year, month, day);
            assert_eq!(days_to_ymd(days), (year, month as u32, day as u32));
        }
    }

    #[test]
    fn should_expose_source_limits() {
        assert_eq!(MAX_ROWS, 1000);
        assert_eq!(super::TIMEOUT_SECONDS, 10);
        assert_eq!(super::VALID_TIMEOUT_SECONDS, 3);
    }

    #[test]
    #[ignore = "需要本地 MySQL：设置 OL_TEST_MYSQL_URL=jdbc:mysql://host:3306/db、OL_TEST_MYSQL_USER、OL_TEST_MYSQL_PASSWORD"]
    fn should_fetch_rows_when_local_mysql_available() {
        let Ok(url) = env::var("OL_TEST_MYSQL_URL") else {
            return;
        };
        // 凭据走数据源字段（与产品一致），不写进 URL，避免掩盖凭据丢失缺陷。
        let source = PanelDataSource {
            r#type: Some("DATABASE".to_owned()),
            jdbc_url: Some(url),
            username: env::var("OL_TEST_MYSQL_USER")
                .ok()
                .filter(|value| !value.is_empty()),
            password: env::var("OL_TEST_MYSQL_PASSWORD")
                .ok()
                .filter(|value| !value.is_empty())
                .map(|password| obfuscate(&password)),
            ..PanelDataSource::default()
        };
        let rows = DefaultDatasetFetcher::new()
            .fetch_dataset(&source, &dataset("SELECT 1 AS n"), &HashMap::new())
            .expect("MySQL 取数应成功");
        assert_eq!(rows.len(), 1);
    }

    #[test]
    #[ignore = "需要本地 PostgreSQL：设置 OL_TEST_POSTGRES_URL=jdbc:postgresql://host:5432/db、OL_TEST_POSTGRES_USER、OL_TEST_POSTGRES_PASSWORD"]
    fn should_fetch_rows_when_local_postgres_available() {
        let Ok(url) = env::var("OL_TEST_POSTGRES_URL") else {
            return;
        };
        let source = PanelDataSource {
            r#type: Some("DATABASE".to_owned()),
            jdbc_url: Some(url),
            username: env::var("OL_TEST_POSTGRES_USER")
                .ok()
                .filter(|value| !value.is_empty()),
            password: env::var("OL_TEST_POSTGRES_PASSWORD")
                .ok()
                .filter(|value| !value.is_empty())
                .map(|password| obfuscate(&password)),
            ..PanelDataSource::default()
        };
        let rows = DefaultDatasetFetcher::new()
            .fetch_dataset(&source, &dataset("SELECT 1 AS n"), &HashMap::new())
            .expect("PostgreSQL 取数应成功");
        assert_eq!(rows.len(), 1);
    }
}
