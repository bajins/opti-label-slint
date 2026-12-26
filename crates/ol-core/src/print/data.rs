//! 打印数据绑定：`$P{}` / `$T{}` 占位符替换、`text` 前缀截断与 HTML 实体清理。
//!
//! 核心逻辑：对齐源 `AutoPrintUtil.replaceDatasourceParameterByData` /
//! `replaceTableParameterByData` / `formatPlaceholderValue` 与 `AbstractInstructionGenerator`
//! 的 `resolveCodeText` / `cleanTextEntity`。数据行副本 → 内置变量（`Entry`、页码、`Page X of Y`、
//! `tableSort`、六个日期变量）→ 线程级系统参数依次覆盖后，按合并 Map 的插入顺序逐键做字面量
//! 替换，最后用 Java 兼容正则清除未匹配占位符；值格式化遵循 Java 运行时类型（`Date`、`Double`、
//! `BigDecimal` 与其他类型的 `timeFormat` 分支）。
//! 设计意图：源实现对 `$P{}` 使用 `HashMap` 遍历，交叉占位符（值中含另一占位符）的结果依赖
//! JVM 哈希顺序；Rust 钉死为「数据行原序 → 内置变量 → 系统参数」的确定性顺序，差异登记于
//! `docs/parity/README.md`。占位符清理统一走 `javacompat::regex::java_replace_all`，不另写扫描。
//! 行级时区：数据行存在 `requestTimeZone` 键时，六个日期内置变量按该时区的墙钟生成
//! （Rust 以 `UTC`/`UTC±HH:MM` 字符串承载时区偏移，换算自 [`InstructionEnv::now`]）。

use std::collections::HashMap;

#[cfg(test)]
use std::collections::BTreeMap;

use chrono::Duration;
#[cfg(test)]
use chrono::NaiveDate;
use chrono::NaiveDateTime;
use serde_json::Value;
use tracing::debug;
use tracing::warn;

use crate::javacompat::datetime::format_dt;
use crate::javacompat::datetime::parse_and_normalize;
use crate::javacompat::floatdec::java_double_to_string;
use crate::javacompat::regex::JavaRegex;
use crate::javacompat::regex::java_replace_all;
use crate::javacompat::str::java_is_blank;
use crate::print::context::InstructionEnv;
use crate::print::model::ModelParameter;
use crate::print::model::PrintModel;
use crate::print::model::PrintPanel;

/// 打印数据行：键为参数名（`$P{key}` / `$T{key}` 的 `key`），值保持 JSON 类型与键插入顺序。
///
/// 键顺序即替换遍历顺序（源 `HashMap` 顺序在 Rust 侧钉死为插入序，见模块文档）；
/// 行内 `printTableDatas` 为数组，由表格分页逻辑单独消费。
pub type PrintData = serde_json::Map<String, Value>;

/// `$P{}` 未匹配占位符清理正则（对齐源 `"\\$P\\{[^}]+\\}"`）。
const DATASOURCE_CLEAN_PATTERN: &str = r"\$P\{[^}]+\}";

/// `$T{}` 未匹配占位符清理正则（对齐源 `"\\$T\\{[^}]+\\}"`）。
const TABLE_CLEAN_PATTERN: &str = r"\$T\{[^}]+\}";

/// 数据行中承载行级时区的键（对齐源 `PrintModelUtil.REQUEST_TIME_ZONE`）。
pub const REQUEST_TIME_ZONE_KEY: &str = "requestTimeZone";

/// `Date` 值未配置 `timeFormat` 时的缺省模式，对齐源 `DEFAULT_DATETIME_PATTERN`。
const DEFAULT_DATETIME_PATTERN: &str = "yyyy-MM-dd HH:mm:ss";

/// 把 JSON 值渲染为 Java `String.valueOf` 风格的文本（顶层 `null` 为空串）。
///
/// 与源替换逻辑一致：自定义数据中的 `null` 值替换为空串；嵌套在列表/映射中的 `null`
/// 按 `String.valueOf` 输出 `null`。字符串不加引号，整数输出十进制，浮点按
/// [`java_double_to_string`] 输出（如 `1.0`、`1.0E7`）。
///
/// 形参 `value`：待渲染的 JSON 值。
pub fn java_value_to_string(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        other => java_nested_to_string(other),
    }
}

/// 渲染嵌套值：`null` → `null`，其余同顶层规则，列表/映射递归并保持插入顺序。
///
/// 形参 `value`：嵌套的 JSON 值。
fn java_nested_to_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => java_number_to_string(number),
        Value::String(text) => text.clone(),
        Value::Array(items) => {
            let rendered: Vec<String> = items.iter().map(java_nested_to_string).collect();
            format!("[{}]", rendered.join(", "))
        }
        Value::Object(map) => {
            let rendered: Vec<String> = map
                .iter()
                .map(|(key, item)| format!("{key}={}", java_nested_to_string(item)))
                .collect();
            format!("{{{}}}", rendered.join(", "))
        }
    }
}

/// 按 Java 数字 `toString` 渲染 JSON 数字：整数十进制，浮点用 `Double.toString`。
///
/// 形参 `number`：待渲染的 JSON 数字。
fn java_number_to_string(number: &serde_json::Number) -> String {
    if let Some(value) = number.as_i64() {
        return value.to_string();
    }
    if let Some(value) = number.as_u64() {
        return value.to_string();
    }
    number
        .as_f64()
        .map_or_else(|| number.to_string(), java_double_to_string)
}

/// 替换数据源参数（`$P{}`）。
///
/// 合并顺序：数据行副本（保持原键序）→ 内置变量覆盖（`Entry`、`currentPage`、`totalPage`、
/// `Page X of Y`、`tableSort`、`Date/Time/Datetime/Year/Month/Day`，日期取自
/// [`InstructionEnv::now`] 并按数据行 `requestTimeZone` 换算）→ [`InstructionEnv::sys_params`]
/// 最后覆盖。内置键若与数据行同名，值被覆盖但键保留数据行中的原位置（`IndexMap` 原位更新
/// 语义）。数据行含 `requestTimeZone` 时该键原样保留，`$P{requestTimeZone}` 输出其字符串值。
/// 随后按合并 Map 的插入顺序逐键把 `$P{key}` 字面量替换为格式化值（`null` → 空串），
/// 最后清除所有未匹配的 `$P{...}`。
///
/// 形参 `text`：待替换文本；
/// 形参 `data`：数据行，可为 `None`；
/// 形参 `params`：模板参数配置（提供 `timeFormat`），可为 `None`；
/// 形参 `current_page`：当前页码（1 基）；
/// 形参 `total_page`：总页数；
/// 形参 `table_sort`：表格排序号（非表格组件由调用方固定传 1）；
/// 形参 `env`：指令生成环境（本地时间、时区偏移与系统参数覆盖）。
pub fn replace_datasource_parameters(
    text: &str,
    data: Option<&PrintData>,
    params: Option<&[ModelParameter]>,
    current_page: i32,
    total_page: i32,
    table_sort: i32,
    env: &InstructionEnv,
) -> String {
    // 副本避免污染调用方数据行；保留原键序作为替换顺序。
    let mut merged = data.cloned().unwrap_or_default();
    merged.insert("Entry".to_owned(), Value::String("--\n--".to_owned()));
    merged.insert("currentPage".to_owned(), Value::from(current_page));
    merged.insert("totalPage".to_owned(), Value::from(total_page));
    merged.insert(
        "Page X of Y".to_owned(),
        Value::String(format!("Page {current_page} of {total_page}")),
    );
    merged.insert("tableSort".to_owned(), Value::from(table_sort));
    let builtin_now = builtin_reference_time(data, env);
    for (key, value) in builtin_date_variables(builtin_now) {
        merged.insert(key.to_owned(), Value::String(value));
    }
    // 系统参数线程级覆盖最后落地，优先于数据行与内置默认值。
    for (key, value) in &env.sys_params {
        merged.insert(key.clone(), Value::String(value.clone()));
    }
    let param_map = build_param_map(params);
    replace_placeholder(
        text,
        "P",
        &merged,
        &param_map,
        "数据源参数",
        DATASOURCE_CLEAN_PATTERN,
    )
}

/// 替换表格参数（`$T{}`）：先做 `$P{}`，存在表格行时再做 `$T{}` 并清理未匹配项。
///
/// 对齐源 `replaceTableParameterByData`：表格行数据不做内置变量/系统参数合并，直接作为
/// `$T{key}` 的取值来源；表格行为 `None` 时（源 `printTableData == null`）保留 `$T{...}`
/// 占位符原文，不做 `$T` 清理。
///
/// 形参 `text`：待替换文本；
/// 形参 `table_row`：当前表格行数据，可为 `None`；
/// 形参 `data`：数据源行，可为 `None`；
/// 形参 `params`：模板参数配置，可为 `None`；
/// 形参 `current_page`：当前页码（1 基）；
/// 形参 `total_page`：总页数；
/// 形参 `table_sort`：表格排序号；
/// 形参 `env`：指令生成环境。
#[allow(clippy::too_many_arguments)]
pub fn replace_table_parameters(
    text: &str,
    table_row: Option<&PrintData>,
    data: Option<&PrintData>,
    params: Option<&[ModelParameter]>,
    current_page: i32,
    total_page: i32,
    table_sort: i32,
    env: &InstructionEnv,
) -> String {
    let text = replace_datasource_parameters(
        text,
        data,
        params,
        current_page,
        total_page,
        table_sort,
        env,
    );
    let Some(table_row) = table_row else {
        return text;
    };
    let param_map = build_param_map(params);
    replace_placeholder(
        &text,
        "T",
        table_row,
        &param_map,
        "表格参数",
        TABLE_CLEAN_PATTERN,
    )
}

/// 清理 `text` 组件的 HTML 实体与换行标签，严格按源顺序做单轮字面量替换。
///
/// 顺序：`&nbsp; ` → 空格、`&nbsp;` → 空格、`  `（两个半角空格）→ 空格（**单轮替换，不循环
/// 压缩**，四个连续空格只变两个）、`<div>` → `--\n--`、`</div>` → 空、`&lt;` → `<`、
/// `<br/>` → 空。
///
/// 形参 `text`：待清理的文本。
pub fn clean_text_entity(text: &str) -> String {
    text.replace("&nbsp; ", " ")
        .replace("&nbsp;", " ")
        .replace("  ", " ")
        .replace("<div>", "--\n--")
        .replace("</div>", "")
        .replace("&lt;", "<")
        .replace("<br/>", "")
}

/// 判断组件类型是否为需要参数替换的动态类型（`barcode/qrcode/varText/dynImage`）。
///
/// `staticBarcode`/`staticQrcode` 与 `text` 不在集合内，不做 `$P{}`/`$T{}` 替换。
///
/// 形参 `classify`：组件类型分类。
pub fn is_dynamic_classify(classify: &str) -> bool {
    matches!(classify, "barcode" | "qrcode" | "varText" | "dynImage")
}

/// 对 `text` 组件文本执行绘制前处理：截去 5 个 UTF-16 码元前缀并清理 HTML 实体。
///
/// 对齐源 `CreatePdfUtil.drawModelToPdf` 的 `text`/`varText` 分支对 `text` 的处理；该处理在
/// 绘制阶段对表格内外的 `text` 一致生效（LegacyPdf 链）。指令生成与 Graphics 链的非表格
/// `text` 在 [`resolve_text`] 中已应用；LegacyPdf 表格内 `text` 需由绘制项生成阶段调用本函数。
///
/// 形参 `text`：组件文本（通常为 `codeText` 或已完成 `$P/$T` 替换的文本）。
pub fn prepare_text_for_draw(text: &str) -> String {
    clean_text_entity(&truncate_text_prefix(text))
}

/// 解析组件最终输出文本：动态类型绑定数据，`text` 截取 5 码元前缀并清理实体。
///
/// 对齐源 `AbstractInstructionGenerator.resolveCodeText` 与 `emitTableComponent`：
/// - 非表格动态类型做 `$P{}`，`tableSort` 固定为 1；
/// - 表格内动态类型（表头单元格与数据行）做 `$P{}` 后 `$T{}`，`tableSort` 用调用方传入值；
///   表格行 `None` 时不做 `$T`（保留占位符）；
/// - `staticBarcode`/`staticQrcode` 及其他静态类型原样返回；
/// - 非表格 `text` 在 UTF-16 码元长度 ≥5 时截去前 5 个码元（不足 5 仅告警不截），再清理实体；
///   表格内 `text` 不截断、不清理（Graphics 链表格单元格路径；LegacyPdf 绘制阶段另做
///   [`prepare_text_for_draw`] 处理）。
///
/// 形参 `panel`：模板面板（提供参数配置）；
/// 形参 `model`：当前组件；
/// 形参 `row`：数据源行，可为 `None`；
/// 形参 `is_table`：是否位于表格路径（表头单元格或数据行）；
/// 形参 `table_row`：表格行数据，可为 `None`；
/// 形参 `table_sort`：表格排序号；
/// 形参 `current_page`：当前页码（1 基）；
/// 形参 `total_page`：总页数；
/// 形参 `env`：指令生成环境。
#[allow(clippy::too_many_arguments)]
pub fn resolve_text(
    panel: &PrintPanel,
    model: &PrintModel,
    row: Option<&PrintData>,
    is_table: bool,
    table_row: Option<&PrintData>,
    table_sort: i32,
    current_page: i32,
    total_page: i32,
    env: &InstructionEnv,
) -> String {
    let classify = model.classify.as_deref().unwrap_or_default();
    let code_text = model.code_text.as_deref().unwrap_or_default();
    let params = panel.model_parameter_list.as_deref();
    if is_dynamic_classify(classify) {
        return if is_table {
            replace_table_parameters(
                code_text,
                table_row,
                row,
                params,
                current_page,
                total_page,
                table_sort,
                env,
            )
        } else {
            replace_datasource_parameters(code_text, row, params, current_page, total_page, 1, env)
        };
    }
    if !is_table && classify == "text" {
        return prepare_text_for_draw(code_text);
    }
    code_text.to_owned()
}

/// 格式化日期值为参数字符串：缺省 `yyyy-MM-dd HH:mm:ss`，支持 java.time 模式子集。
///
/// 模式仅支持 [`crate::javacompat::datetime`] 覆盖的字母子集；不支持的模式回退为缺省格式
/// 并告警（Java `DateTimeFormatter` 支持更完整的模式，差异登记 parity）。
/// 入参时间已是经调用方换算好的本地墙钟时间（行级时区由 [`builtin_reference_time`] 在
/// 生成内置日期变量前完成换算），因此 `tz_offset_seconds` 不参与格式化，参数保留以兼容
/// 既有签名。
///
/// 形参 `value`：待格式化的本地日期时间；
/// 形参 `time_format`：Java 风格模式串，`None` 或 Java 空白时使用缺省模式；
/// 形参 `_tz_offset_seconds`：时区偏移秒数，不参与格式化（入参已是目标时区墙钟）。
pub fn format_date_for_param(
    value: NaiveDateTime,
    time_format: Option<&str>,
    _tz_offset_seconds: i32,
) -> String {
    let pattern = time_format
        .filter(|pattern| !java_is_blank(pattern))
        .unwrap_or(DEFAULT_DATETIME_PATTERN);
    if let Some(formatted) = format_dt(value, pattern) {
        return formatted;
    }
    warn!("不支持的日期格式模式：{pattern}，回退为缺省格式");
    format_dt(value, DEFAULT_DATETIME_PATTERN).unwrap_or_default()
}

/// 计算内置日期变量使用的参考墙钟时间。
///
/// 对齐源 `AutoPrintUtil.replaceDatasourceParameterByData`：数据行存在非 null 的
/// `requestTimeZone` 键时，六个日期内置变量按该时区的当前墙钟生成；否则使用本地墙钟。
/// Rust 的行级时区是 `UTC`/`UTC±HH:MM` 字符串，而 [`InstructionEnv::now`] 已是
/// `env.tz_offset_seconds` 偏移下的本地墙钟，因此换算为先取同一时刻再转到行级偏移：
/// `env.now + (行偏移 - 本地偏移)`。行级偏移与服务器本地偏移一致时结果不变。
/// `requestTimeZone` 只从数据行读取（系统参数覆盖在之后统一应用，不改变本次换算）；
/// 非字符串或格式无法识别的值告警并回退本地墙钟。
///
/// 形参 `data`：原始数据行，可为 `None`；
/// 形参 `env`：提供本地墙钟与本地偏移的指令生成环境。
fn builtin_reference_time(data: Option<&PrintData>, env: &InstructionEnv) -> NaiveDateTime {
    let Some(value) = data.and_then(|row| row.get(REQUEST_TIME_ZONE_KEY)) else {
        return env.now;
    };
    if value.is_null() {
        return env.now;
    }
    let Some(text) = value.as_str() else {
        warn!("requestTimeZone 不是字符串，忽略行级时区: {value}");
        return env.now;
    };
    let Some(offset_seconds) = parse_time_zone_offset(text) else {
        warn!("requestTimeZone 格式无法识别，回退本地时区: {text}");
        return env.now;
    };
    let delta = i64::from(offset_seconds) - i64::from(env.tz_offset_seconds);
    let Some(duration) = Duration::try_seconds(delta) else {
        warn!("requestTimeZone 偏移超出可表示范围: {text}");
        return env.now;
    };
    match env.now.checked_add_signed(duration) {
        Some(adjusted) => adjusted,
        None => {
            warn!("requestTimeZone 换算溢出，回退本地时区: {text}");
            env.now
        }
    }
}

/// 解析 `UTC`/`UTC±HH:MM` 形式的行级时区偏移（秒）。
///
/// 零偏移写作 `UTC`；其它形如 `UTC+08:00`、`UTC-05:30`（两位小时与两位分钟）。
/// 格式不合法返回 `None`。
///
/// 形参 `text`：行级时区字符串。
fn parse_time_zone_offset(text: &str) -> Option<i32> {
    let rest = text.strip_prefix("UTC")?;
    if rest.is_empty() {
        return Some(0);
    }
    let sign = match rest.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let (hours_text, minutes_text) = rest[1..].split_once(':')?;
    if hours_text.len() != 2 || minutes_text.len() != 2 {
        return None;
    }
    if !hours_text.bytes().all(|byte| byte.is_ascii_digit())
        || !minutes_text.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let hours: i32 = hours_text.parse().ok()?;
    let minutes: i32 = minutes_text.parse().ok()?;
    if hours > 23 || minutes > 59 {
        return None;
    }
    Some(sign * (hours * 3600 + minutes * 60))
}

/// 构造六个日期内置变量（对齐源按墙钟生成的值；Rust 由 [`builtin_reference_time`] 注入）。
///
/// 形参 `now`：内置日期变量使用的墙钟时间。
fn builtin_date_variables(now: NaiveDateTime) -> [(&'static str, String); 6] {
    [
        ("Date", format_env_date(now, "yyyy-MM-dd")),
        ("Time", format_env_date(now, "HH:mm:ss")),
        ("Datetime", format_env_date(now, DEFAULT_DATETIME_PATTERN)),
        ("Year", format_env_date(now, "yyyy")),
        ("Month", format_env_date(now, "MM")),
        ("Day", format_env_date(now, "dd")),
    ]
}

/// 用固定模式格式化内置日期变量；模式恒受支持，失败时告警并返回空串（不 panic）。
///
/// 形参 `now`：本地日期时间；
/// 形参 `pattern`：内置变量的固定模式。
fn format_env_date(now: NaiveDateTime, pattern: &str) -> String {
    format_dt(now, pattern).unwrap_or_else(|| {
        warn!("内置日期变量格式化失败：{pattern}");
        String::new()
    })
}

/// 以参数标识建立配置索引；同一标识后者覆盖前者（对齐源 `buildParamMap`）。
///
/// 形参 `params`：模板参数配置，可为 `None`。
fn build_param_map(params: Option<&[ModelParameter]>) -> HashMap<&str, &ModelParameter> {
    let mut param_map = HashMap::new();
    for param in params.unwrap_or(&[]) {
        if let Some(id) = param.id.as_deref() {
            param_map.insert(id, param);
        }
    }
    param_map
}

/// 统一执行占位符替换：逐键字面量替换（`null` → 空串）后清理未匹配占位符。
///
/// 迭代顺序即数据 Map 的插入顺序；值中的占位符在后续键仍会被替换（交叉占位符），
/// 已遍历过的键不会回扫（确定性，对齐 Rust 侧口径而非 JVM `HashMap` 顺序）。
///
/// 形参 `text`：待替换文本；
/// 形参 `prefix`：占位符前缀（`P` 或 `T`）；
/// 形参 `data`：键值来源（已合并内置/系统参数的数据源 Map，或表格行 Map）；
/// 形参 `param_map`：参数配置索引；
/// 形参 `log_label`：日志标签（`数据源参数` / `表格参数`）；
/// 形参 `clean_pattern`：未匹配占位符清理正则。
fn replace_placeholder(
    text: &str,
    prefix: &str,
    data: &PrintData,
    param_map: &HashMap<&str, &ModelParameter>,
    log_label: &str,
    clean_pattern: &str,
) -> String {
    let mut result = text.to_owned();
    for (key, value) in data {
        let placeholder = format!("${prefix}{{{key}}}");
        // 仅当文本（含前面已替换的值）包含该占位符时才做替换。
        if !result.contains(&placeholder) {
            continue;
        }
        let formatted = format_placeholder_value(value, key, param_map, log_label);
        result = result.replace(&placeholder, &formatted);
    }
    clean_unmatched_placeholders(&result, clean_pattern)
}

/// 用 Java 兼容正则清除未匹配占位符；正则编译/替换失败时告警并保留当前文本。
///
/// 形参 `text`：待清理文本；
/// 形参 `pattern`：占位符清理正则（恒为合法常量，失败分支仅防御引擎异常）。
fn clean_unmatched_placeholders(text: &str, pattern: &str) -> String {
    let regex = match JavaRegex::compile(pattern) {
        Ok(regex) => regex,
        Err(error) => {
            warn!("占位符清理正则编译失败，保留原文: {error}");
            return text.to_owned();
        }
    };
    match java_replace_all(&regex, text, "") {
        Ok(cleaned) => cleaned,
        Err(error) => {
            warn!("占位符清理替换失败，保留原文: {error}");
            text.to_owned()
        }
    }
}

/// 按值类型格式化占位符取值（对齐源 `formatPlaceholderValue`）。
///
/// 类型分支与源一致：浮点数按 Java `Double.toString` 直接输出（不参与 `timeFormat`）；
/// 其余类型（字符串、整数、布尔、列表、映射及以规范字符串承载的 `Date`）在参数
/// `timeFormat` 非空白时先按 `DateUtils.parse(String)` 推断解析，成功再格式化，失败回退
/// `toString`。JSON 中无法表达的 Java `BigDecimal` 以数字承载，输出与 `Double.toString`
/// 同口径（精度差异登记 parity）。
///
/// 形参 `value`：原始 JSON 值；
/// 形参 `param_key`：参数名（查询 `timeFormat`）；
/// 形参 `param_map`：参数配置索引；
/// 形参 `log_label`：日志标签。
fn format_placeholder_value(
    value: &Value,
    param_key: &str,
    param_map: &HashMap<&str, &ModelParameter>,
    log_label: &str,
) -> String {
    match value {
        Value::Number(number) if number.is_f64() => {
            java_double_to_string(number.as_f64().unwrap_or(f64::NAN))
        }
        _ => {
            let raw = java_value_to_string(value);
            apply_time_format(&raw, param_key, param_map, log_label)
        }
    }
}

/// 对非浮点取值应用参数 `timeFormat`：解析成功则格式化，失败/无配置时原样返回。
///
/// 形参 `raw`：值的 `toString` 文本；
/// 形参 `param_key`：参数名；
/// 形参 `param_map`：参数配置索引；
/// 形参 `log_label`：日志标签。
fn apply_time_format(
    raw: &str,
    param_key: &str,
    param_map: &HashMap<&str, &ModelParameter>,
    log_label: &str,
) -> String {
    let Some(param) = param_map.get(param_key) else {
        return raw.to_owned();
    };
    let Some(time_format) = param.time_format.as_deref() else {
        return raw.to_owned();
    };
    if java_is_blank(time_format) {
        return raw.to_owned();
    }
    let Some(parsed) = parse_auto_datetime(raw) else {
        debug!("{log_label} [{param_key}] 按日期格式 [{time_format}] 解析失败，回退为 toString");
        return raw.to_owned();
    };
    match format_dt(parsed, time_format) {
        Some(formatted) => formatted,
        None => {
            debug!("{log_label} [{param_key}] 不支持目标日期格式 [{time_format}]，回退为 toString");
            raw.to_owned()
        }
    }
}

/// 按源 `DateUtils.parse(String)` 规则推断模式并解析日期时间。
///
/// 先把 `/` 替换为 `-`，再按首个空格、冒号个数与秒后小数点推断
/// `yyyy-MM-dd` / `yyyy-MM-dd HH` / `yyyy-MM-dd HH:mm` / `yyyy-MM-dd HH:mm:ss` /
/// `yyyy-MM-dd HH:mm:ss.SSS`，最后按 java.time SMART 语义解析；失败返回 `None`。
///
/// 形参 `text`：待解析文本。
fn parse_auto_datetime(text: &str) -> Option<NaiveDateTime> {
    let normalized = text.replace('/', "-");
    let pattern = infer_datetime_pattern(&normalized);
    parse_and_normalize(pattern, &normalized)
}

/// 从已把 `/` 归一为 `-` 的文本推断日期时间模式（对齐源单参 `DateUtils.parse`）。
///
/// 形参 `normalized`：归一后的文本。
fn infer_datetime_pattern(normalized: &str) -> &'static str {
    let Some(space) = normalized.find(' ') else {
        return "yyyy-MM-dd";
    };
    // 从空格位置起查第一个冒号；空格本身不是冒号，等价于从空格之后查找。
    let Some(first_colon) = normalized[space..].find(':').map(|index| space + index) else {
        return "yyyy-MM-dd HH";
    };
    let Some(second_colon) = normalized[first_colon + 1..]
        .find(':')
        .map(|index| first_colon + 1 + index)
    else {
        return "yyyy-MM-dd HH:mm";
    };
    if normalized[second_colon + 1..].contains('.') {
        "yyyy-MM-dd HH:mm:ss.SSS"
    } else {
        "yyyy-MM-dd HH:mm:ss"
    }
}

/// 截取 `text` 组件的前 5 个 UTF-16 码元前缀。
///
/// 长度不足 5 时告警并原样返回；第 5 个码元落在代理对中间（字符跨度 4–5）时回退到该字符
/// 起点（截去 4 个码元）并告警，避免 Rust 字符串产生孤立代理（Java 会保留孤立代理，
/// 差异登记 parity）。
///
/// 形参 `text`：组件原始文本。
fn truncate_text_prefix(text: &str) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() < 5 {
        warn!("text 组件文本长度不足5，跳过前缀截取：{text}");
        return text.to_owned();
    }
    let mut cut = 5;
    if (0xD800..=0xDBFF).contains(&units[cut - 1]) {
        cut -= 1;
        warn!("text 组件前缀截取落入代理对中间，按字符边界回退：{text}");
    }
    String::from_utf16_lossy(&units[cut..])
}

/// 供单元测试复用的固定指令环境：2026-01-02 03:04:05（东八区）与空系统参数。
#[cfg(test)]
fn fixed_env() -> InstructionEnv {
    InstructionEnv {
        now: NaiveDate::from_ymd_opt(2026, 1, 2)
            .and_then(|date| date.and_hms_opt(3, 4, 5))
            .expect("测试时间字面量应合法"),
        tz_offset_seconds: 8 * 3600,
        sys_params: BTreeMap::new(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use chrono::NaiveDate;
    use serde_json::{Value, json};

    use super::{
        PrintData, clean_text_entity, fixed_env, format_date_for_param, is_dynamic_classify,
        java_value_to_string, parse_auto_datetime, prepare_text_for_draw,
        replace_datasource_parameters, replace_table_parameters, resolve_text,
    };
    use crate::print::context::InstructionEnv;
    use crate::print::model::ModelParameter;
    use crate::print::model::PrintModel;
    use crate::print::model::PrintPanel;

    /// 构造保持键序的数据行。
    ///
    /// 形参 `entries`：按键序给出的键值对。
    fn data(entries: Vec<(&str, serde_json::Value)>) -> PrintData {
        let mut map = PrintData::new();
        for (key, value) in entries {
            map.insert(key.to_owned(), value);
        }
        map
    }

    /// 构造带 `timeFormat` 的参数配置。
    ///
    /// 形参 `id`：参数标识；
    /// 形参 `time_format`：日期格式模式。
    fn param(id: &str, time_format: &str) -> ModelParameter {
        ModelParameter {
            id: Some(id.to_owned()),
            time_format: Some(time_format.to_owned()),
            ..ModelParameter::default()
        }
    }

    #[test]
    fn should_replace_datasource_parameters_with_builtins_and_overlay() {
        let env = fixed_env();
        // 内置变量覆盖数据行同名键；页码/tableSort/Page X of Y 按入参注入。
        let row = data(vec![
            ("Entry", json!("row-entry")),
            ("currentPage", json!(99)),
            ("tableSort", json!(42)),
        ]);
        assert_eq!(
            replace_datasource_parameters(
                "$P{Entry}|$P{currentPage}/$P{totalPage}|$P{Page X of Y}|$P{tableSort}",
                Some(&row),
                None,
                3,
                7,
                5,
                &env,
            ),
            "--\n--|3/7|Page 3 of 7|5"
        );

        // 数据行 null → 空串；未匹配占位符清除。
        let row = data(vec![("n", serde_json::Value::Null)]);
        assert_eq!(
            replace_datasource_parameters("[$P{n}][$P{missing}]", Some(&row), None, 1, 1, 1, &env),
            "[][]"
        );

        // sys_params 覆盖数据行与内置变量（日期变量同样可被覆盖）。
        let mut env_with_overlay = fixed_env();
        env_with_overlay
            .sys_params
            .insert("custom".to_owned(), "sys".to_owned());
        env_with_overlay
            .sys_params
            .insert("Date".to_owned(), "1999-12-31".to_owned());
        let row = data(vec![("custom", json!("row"))]);
        assert_eq!(
            replace_datasource_parameters(
                "$P{Date}|$P{custom}|$P{currentPage}",
                Some(&row),
                None,
                1,
                2,
                1,
                &env_with_overlay,
            ),
            "1999-12-31|sys|1"
        );

        // 无数据行时六个日期内置变量仍由 env.now 生成。
        let no_data = replace_datasource_parameters(
            "$P{Date}|$P{Time}|$P{Datetime}|$P{Year}/$P{Month}/$P{Day}",
            None,
            None,
            1,
            1,
            1,
            &env,
        );
        assert_eq!(
            no_data,
            "2026-01-02|03:04:05|2026-01-02 03:04:05|2026/01/02"
        );
    }

    #[test]
    fn should_replace_cross_placeholders_deterministically() {
        let env = fixed_env();
        // a 在 b 之前：a 的值在 b 替换时被再次展开 → "X"。
        let forward = data(vec![("a", json!("$P{b}")), ("b", json!("X"))]);
        assert_eq!(
            replace_datasource_parameters("$P{a}", Some(&forward), None, 1, 1, 1, &env),
            "X"
        );
        // b 在 a 之前：a 展开出的 $P{b} 不回扫 → 最终被清理为空串。
        // Java 源用 HashMap 遍历（本例哈希序为 a、b），Golden 记为 "X"，差异登记 parity。
        let reverse = data(vec![("b", json!("X")), ("a", json!("$P{b}"))]);
        assert_eq!(
            replace_datasource_parameters("$P{a}", Some(&reverse), None, 1, 1, 1, &env),
            ""
        );
        // 互相引用：任何遍历顺序都清理为空，仅保留分隔符。
        let symmetric = data(vec![("a", json!("$P{b}")), ("b", json!("$P{a}"))]);
        assert_eq!(
            replace_datasource_parameters("$P{a}|$P{b}", Some(&symmetric), None, 1, 1, 1, &env),
            "|"
        );
    }

    #[test]
    fn should_format_values_like_java_tostring() {
        assert_eq!(java_value_to_string(&json!(null)), "");
        assert_eq!(java_value_to_string(&json!("raw")), "raw");
        assert_eq!(java_value_to_string(&json!(7)), "7");
        assert_eq!(java_value_to_string(&json!(1.0)), "1.0");
        assert_eq!(java_value_to_string(&json!(10000000.0)), "1.0E7");
        assert_eq!(java_value_to_string(&json!(true)), "true");
        assert_eq!(java_value_to_string(&json!([1, "a", null])), "[1, a, null]");
        // 对象键序保持 JSON 插入顺序（preserve_order），嵌套值递归渲染。
        let object = serde_json::from_str::<serde_json::Value>(r#"{"b":2,"a":"x","n":null}"#)
            .expect("测试 JSON 应合法");
        assert_eq!(java_value_to_string(&object), "{b=2, a=x, n=null}");
        let nested =
            serde_json::from_str::<serde_json::Value>(r#"{"l":[1,"a",null,{"k":"v"},[2,3]]}"#)
                .expect("测试 JSON 应合法");
        assert_eq!(
            java_value_to_string(&nested),
            "{l=[1, a, null, {k=v}, [2, 3]]}"
        );
    }

    #[test]
    fn should_format_placeholder_values_with_java_types() {
        let env = fixed_env();
        // Date 以规范 yyyy-MM-dd HH:mm:ss 字符串承载：无 timeFormat 原样输出（等于 Java 缺省格式）。
        let row = data(vec![
            ("d", json!("2026-01-02 03:04:05")),
            ("big", json!(1234.5)),
            ("long", json!(9_007_199_254_740_993i64)),
            ("double", json!(1.0)),
        ]);
        assert_eq!(
            replace_datasource_parameters(
                "$P{d}|$P{big}|$P{long}|$P{double}",
                Some(&row),
                None,
                1,
                1,
                1,
                &env,
            ),
            "2026-01-02 03:04:05|1234.5|9007199254740993|1.0"
        );
        // Date + timeFormat 走字符串日期解析分支。
        let params = [param("d", "yyyy/MM/dd HH:mm")];
        assert_eq!(
            replace_datasource_parameters("$P{d}", Some(&row), Some(&params), 1, 1, 1, &env),
            "2026/01/02 03:04"
        );
        // Double 即使配置 timeFormat 也不做日期解析（对齐源 Double 分支）。
        let params = [param("double", "yyyy")];
        assert_eq!(
            replace_datasource_parameters("$P{double}", Some(&row), Some(&params), 1, 1, 1, &env),
            "1.0"
        );
    }

    #[test]
    fn should_apply_time_format_to_non_date_values() {
        let env = fixed_env();
        let row = data(vec![
            ("s1", json!("2026-01-02")),
            ("s2", json!("2026-01-02 03:04:05")),
            ("s3", json!("2026/01/02 03:04")),
            ("plain", json!("abc")),
            ("num", json!(12)),
            ("blank", json!("2026-01-02")),
        ]);
        let params = [
            param("s1", "yyyy/MM/dd"),
            param("s2", "HH:mm"),
            param("s3", "yyyy-MM-dd HH:mm"),
            param("plain", "yyyy/MM/dd"),
            param("num", "yyyy"),
            param("blank", "  "),
        ];
        assert_eq!(
            replace_datasource_parameters(
                "$P{s1}|$P{s2}|$P{s3}|$P{plain}|$P{num}|$P{blank}",
                Some(&row),
                Some(&params),
                1,
                1,
                1,
                &env,
            ),
            "2026/01/02|03:04|2026-01-02 03:04|abc|12|2026-01-02"
        );
        // 缺参不格式化；源 DateUtils.parse 的单参规则可识别中文年月日以外的分隔日期。
        assert_eq!(
            replace_datasource_parameters("$P{s1}", Some(&row), None, 1, 1, 1, &env),
            "2026-01-02"
        );
        assert_eq!(
            parse_auto_datetime("2026-01-02 03").map(|value| value.to_string()),
            Some("2026-01-02 03:00:00".to_owned())
        );
        assert_eq!(parse_auto_datetime("2026-13-02 03:04:05"), None);
    }

    #[test]
    fn should_clean_text_entity_in_source_order() {
        assert_eq!(clean_text_entity("&nbsp; a"), " a");
        assert_eq!(clean_text_entity("a&nbsp;b"), "a b");
        // 单轮空格替换：四个连续空格只压缩一次为两个。
        assert_eq!(clean_text_entity("a    b"), "a  b");
        assert_eq!(clean_text_entity("x<div>y</div>z"), "x--\n--yz");
        assert_eq!(clean_text_entity("&lt;tag<br/>"), "<tag");
    }

    #[test]
    fn should_prepare_draw_text_with_prefix_and_entity_cleanup() {
        // 与 resolve_text 的非表格 text 分支同口径，供 LegacyPdf 表格内 text 复用。
        assert_eq!(prepare_text_for_draw("PAD12Hello&nbsp;x"), "Hello x");
        assert_eq!(prepare_text_for_draw("12345"), "");
        // 不足 5 个码元只告警不截断，实体仍清理。
        assert_eq!(prepare_text_for_draw("a&b"), "a&b");
        // 长度达到 5 码元时仍先截前缀，再清理截后文本中的实体。
        assert_eq!(prepare_text_for_draw("a&nbsp;b"), "p;b");
        // 代理对跨第 5 码元时回退到字符起点。
        assert_eq!(prepare_text_for_draw("abcd😀e"), "😀e");
    }

    #[test]
    fn should_truncate_text_prefix_by_utf16_units() {
        let env = fixed_env();
        let model = |code_text: &str, classify: &str| PrintModel {
            classify: Some(classify.to_owned()),
            code_text: Some(code_text.to_owned()),
            ..PrintModel::default()
        };
        let panel = PrintPanel::default();
        // 恰好 5 字符：截后为空串；不足 5：仅告警不截断。
        assert_eq!(
            resolve_text(
                &panel,
                &model("12345", "text"),
                None,
                false,
                None,
                1,
                1,
                1,
                &env
            ),
            ""
        );
        assert_eq!(
            resolve_text(
                &panel,
                &model("abc", "text"),
                None,
                false,
                None,
                1,
                1,
                1,
                &env
            ),
            "abc"
        );
        // 前缀后实体清理按源顺序执行（前缀含 5 个 UTF-16 码元）。
        assert_eq!(
            resolve_text(
                &panel,
                &model("PAD12&nbsp; &lt;x&gt;<div>row</div>", "text"),
                None,
                false,
                None,
                1,
                1,
                1,
                &env
            ),
            " <x&gt;--\n--row"
        );
        // 代理对跨第 5 码元（"a😀bc" 的 5 个码元为 a + 高低代理 + b + c 之外）：
        // "abcd😀e" 的前 5 码元恰为 "abcd" + 半个代理，回退到字符起点后保留完整表情。
        assert_eq!(
            resolve_text(
                &panel,
                &model("abcd😀e", "text"),
                None,
                false,
                None,
                1,
                1,
                1,
                &env
            ),
            "😀e"
        );
    }

    #[test]
    fn should_resolve_dynamic_and_static_components() {
        let env = fixed_env();
        let panel = PrintPanel {
            model_parameter_list: Some(vec![param("when", "HH:mm")]),
            ..PrintPanel::default()
        };
        let row = data(vec![
            ("name", json!("张三")),
            ("when", json!("2026-01-02 03:04:05")),
        ]);
        let model = |classify: &str, code_text: &str| PrintModel {
            classify: Some(classify.to_owned()),
            code_text: Some(code_text.to_owned()),
            ..PrintModel::default()
        };

        // 非表格动态类型：$P 替换，tableSort 固定 1。
        assert_eq!(
            resolve_text(
                &panel,
                &model("varText", "$P{name}|$P{tableSort}|$P{when}"),
                Some(&row),
                false,
                None,
                9,
                2,
                3,
                &env
            ),
            "张三|1|03:04"
        );
        // staticBarcode/staticQrcode 不做替换。
        for classify in ["staticBarcode", "staticQrcode"] {
            assert_eq!(
                resolve_text(
                    &panel,
                    &model(classify, "$P{name}"),
                    Some(&row),
                    false,
                    None,
                    1,
                    1,
                    1,
                    &env
                ),
                "$P{name}"
            );
        }
        // 表格内动态类型：先 $P 后 $T，tableSort 用传入值；表格行 None 时保留 $T。
        let table_row = data(vec![("cell", json!("T1"))]);
        assert_eq!(
            resolve_text(
                &panel,
                &model("varText", "$P{name}|$P{tableSort}|$T{cell}|$T{missing}"),
                Some(&row),
                true,
                Some(&table_row),
                4,
                1,
                1,
                &env
            ),
            "张三|4|T1|"
        );
        assert_eq!(
            resolve_text(
                &panel,
                &model("varText", "$P{name}|$T{cell}"),
                Some(&row),
                true,
                None,
                1,
                1,
                1,
                &env
            ),
            "张三|$T{cell}"
        );
        // 表格内 text 不截断、不清理；表格头空 Map 清理 $T。
        assert_eq!(
            resolve_text(
                &panel,
                &model("text", "12345&nbsp;x"),
                None,
                true,
                None,
                1,
                1,
                1,
                &env
            ),
            "12345&nbsp;x"
        );
        assert_eq!(
            resolve_text(
                &panel,
                &model("varText", "$T{cell}"),
                None,
                true,
                Some(&PrintData::new()),
                1,
                1,
                1,
                &env
            ),
            ""
        );
        // 表格内静态类型原样返回。
        assert_eq!(
            resolve_text(
                &panel,
                &model("staticBarcode", "$T{cell}"),
                None,
                true,
                Some(&table_row),
                1,
                1,
                1,
                &env
            ),
            "$T{cell}"
        );
        assert!(is_dynamic_classify("dynImage"));
        assert!(!is_dynamic_classify("text"));
    }

    #[test]
    fn should_handle_empty_table_rows_and_page_numbers() {
        let env = fixed_env();
        // table_row=None 不替换也不清理 $T；$P 仍注入页码/tableSort。
        assert_eq!(
            replace_table_parameters(
                "$P{currentPage}/$P{totalPage}/$P{tableSort}|$T{t}",
                None,
                None,
                None,
                2,
                4,
                9,
                &env,
            ),
            "2/4/9|$T{t}"
        );
        // 有表格行：$T 替换后清理未匹配项。
        let table_row = data(vec![("t", json!("T1"))]);
        assert_eq!(
            replace_table_parameters(
                "$T{t}|$P{missing}|$P{p}|$T{spare}",
                Some(&table_row),
                Some(&data(vec![("p", json!("P1"))])),
                None,
                1,
                1,
                2,
                &env,
            ),
            "T1||P1|"
        );
        // 空表格 Map：所有 $T 被清理。
        assert_eq!(
            replace_table_parameters(
                "$T{a}|$T{b}",
                Some(&PrintData::new()),
                None,
                None,
                1,
                1,
                1,
                &env,
            ),
            "|"
        );
    }

    #[test]
    fn should_format_date_for_param_with_default_and_subset_patterns() {
        let value = NaiveDate::from_ymd_opt(2024, 1, 5)
            .and_then(|date| date.and_hms_milli_opt(8, 3, 4, 123))
            .expect("测试时间字面量应合法");
        assert_eq!(format_date_for_param(value, None, 0), "2024-01-05 08:03:04");
        assert_eq!(
            format_date_for_param(value, Some("yyyy/MM/dd HH:mm:ss.SSS"), 0),
            "2024/01/05 08:03:04.123"
        );
        // Java 空白模式按未配置处理。
        assert_eq!(
            format_date_for_param(value, Some(" \t"), 0),
            "2024-01-05 08:03:04"
        );
        // 不支持的模式字母回退缺省格式（Java 全量模式的差异登记 parity）。
        assert_eq!(
            format_date_for_param(value, Some("yyyy-MM-dd EEE"), 0),
            "2024-01-05 08:03:04"
        );
    }

    #[test]
    fn should_keep_sys_params_override_outside_row_order() {
        // 键序证据：数据行原有键保持原位置，内置/系统参数新增键按追加顺序参与替换。
        let mut env = InstructionEnv {
            sys_params: BTreeMap::new(),
            ..fixed_env()
        };
        env.sys_params.insert("z".to_owned(), "$P{a}".to_owned());
        let row = data(vec![("a", json!("A"))]);
        // 数据行 a 先替换，sys 的 z 值为 $P{a}，此时 a 已替换过，z 展开的结果不再回扫；
        // 最后一次 `$P{...}` 清理把残留占位符移除。
        assert_eq!(
            replace_datasource_parameters("$P{a}|$P{z}", Some(&row), None, 1, 1, 1, &env),
            "A|"
        );
    }

    #[test]
    fn should_apply_row_time_zone_to_builtin_date_variables() {
        // 固定环境：本地墙钟 2026-01-02 03:04:05，服务器本地偏移东八区。
        let env = fixed_env();

        // 行级时区与服务器本地偏移一致：内置日期变量仍等于 env.now，占位符输出该字符串。
        let row = data(vec![("requestTimeZone", json!("UTC+08:00"))]);
        assert_eq!(
            replace_datasource_parameters(
                "$P{requestTimeZone}|$P{Date}|$P{Time}|$P{Datetime}|$P{Year}/$P{Month}/$P{Day}",
                Some(&row),
                None,
                1,
                1,
                1,
                &env,
            ),
            "UTC+08:00|2026-01-02|03:04:05|2026-01-02 03:04:05|2026/01/02"
        );

        // 行级时区 UTC：东八区墙钟 2026-01-02 03:04:05 的同一时刻在 UTC 为 2026-01-01 19:04:05。
        let row = data(vec![("requestTimeZone", json!("UTC"))]);
        assert_eq!(
            replace_datasource_parameters(
                "$P{Date}|$P{Time}|$P{Datetime}|$P{Year}/$P{Month}/$P{Day}",
                Some(&row),
                None,
                1,
                1,
                1,
                &env,
            ),
            "2026-01-01|19:04:05|2026-01-01 19:04:05|2026/01/01"
        );

        // 行级时区 UTC-05:30：UTC 19:04:05 再减 5.5 小时 → 2026-01-01 13:34:05。
        let row = data(vec![("requestTimeZone", json!("UTC-05:30"))]);
        assert_eq!(
            replace_datasource_parameters(
                "$P{Datetime}|$P{requestTimeZone}",
                Some(&row),
                None,
                1,
                1,
                1,
                &env,
            ),
            "2026-01-01 13:34:05|UTC-05:30"
        );

        // 键缺失、null 或非法形态（非字符串/非 UTC±HH:MM）：回退 env.now。
        for row in [
            data(vec![]),
            data(vec![("requestTimeZone", Value::Null)]),
            data(vec![("requestTimeZone", json!("Asia/Shanghai"))]),
            data(vec![("requestTimeZone", json!(8))]),
        ] {
            assert_eq!(
                replace_datasource_parameters("$P{Datetime}", Some(&row), None, 1, 1, 1, &env),
                "2026-01-02 03:04:05"
            );
        }

        // 系统参数覆盖仍优先于行级时区生成的日期内置变量。
        let mut env_overlay = fixed_env();
        env_overlay
            .sys_params
            .insert("Date".to_owned(), "1999-12-31".to_owned());
        let row = data(vec![("requestTimeZone", json!("UTC"))]);
        assert_eq!(
            replace_datasource_parameters(
                "$P{Date}|$P{Time}",
                Some(&row),
                None,
                1,
                1,
                1,
                &env_overlay,
            ),
            "1999-12-31|19:04:05"
        );
    }
}
