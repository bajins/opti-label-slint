//! Java 日期时间兼容层（`java.time` 模式子集、自动识别、`@date:` 日期指令）。
//!
//! 核心逻辑：手写模式扫描器将模式拆成字段/字面量记号，按 `ResolverStyle.SMART`
//! 解析并归一化为 `NaiveDateTime`；`auto_detect` 负责纯数字位数分流与 28 条自动模式；
//! `parse_time_suffix` / `apply_date_directive` 还原原 Java 的日期补全与替换指令语义。
//! 设计意图：任何不支持的模式字母、越界字段或解析失败均返回 `None`，绝不 panic。

use chrono::{
    DateTime, Datelike, Duration, Months, NaiveDate, NaiveDateTime, NaiveTime, Timelike, Utc,
};

use crate::javacompat::str::{is_pure_digits, java_trim};

/// 自动识别时按顺序尝试的 28 条模式；`[.S]` 表示可选的小数点加 1–3 位毫秒。
const AUTO_DETECT_PATTERN_LIST: [&str; 28] = [
    "yyyy-M-d H:m:s[.S]",
    "yyyy/M/d H:m:s[.S]",
    "yyyy-M-d'T'H:m:s[.S]",
    "yyyy-M-d H:m",
    "yyyy/M/d H:m",
    "yyyy-M-d",
    "yyyy/M/d",
    "yy-M-d",
    "yy/M/d",
    "d/M/yyyy",
    "d-M-yyyy",
    "M/d/yyyy",
    "d.M.yyyy",
    "yyyy.M.d",
    "yy.M.d",
    "y年M月d日",
    "yyyy-M",
    "yy-M",
    "yyyy/M",
    "yy/M",
    "yyyy.M",
    "yy.M",
    "yyyy-w",
    "yy-w",
    "yyyy/w",
    "yy/w",
    "yyyy.w",
    "yy.w",
];

/// 时区偏移，仅用于 epoch 秒/毫秒到本地时间的换算。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JavaTz {
    /// 相对 UTC 的偏移秒数（如东八区为 `8 * 3600`）。
    pub offset_seconds: i32,
}

/// 纯数字自动识别梯队模式串（按梯队优先级顺序）。
const COMPACT_NUMERIC_PATTERN_LIST: [&str; 8] = [
    "yyyyMMddHHmmss",
    "yyyyMMddHHmm",
    "yyyyMMdd",
    "yyMMdd",
    "yyyyMM",
    "yyMM",
    "yyyyww",
    "yyww",
];

/// 日期指令显式源的时间戳关键字（秒级/毫秒级）。
const EPOCH_SOURCE_KEYWORDS: [&str; 2] = ["epoch", "epoch_ms"];

/// 返回自动识别使用的含分隔符日期模式列表（28 条，按优先级顺序）。
pub fn auto_detect_patterns() -> &'static [&'static str] {
    &AUTO_DETECT_PATTERN_LIST
}

/// 返回自动识别使用的纯数字紧凑日期模式列表（按梯队顺序）。
pub fn compact_numeric_patterns() -> &'static [&'static str] {
    &COMPACT_NUMERIC_PATTERN_LIST
}

/// 返回日期指令显式源的时间戳关键字列表。
pub fn epoch_source_keywords() -> &'static [&'static str] {
    &EPOCH_SOURCE_KEYWORDS
}

/// 模式中的字段类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FieldKind {
    /// `y` / `u`：日历年。
    Year,
    /// `Y`（通用路径）或自定义周格式路径中的 `y`：ISO 周历年。
    WeekBasedYear,
    /// `M`：月份 1–12。
    Month,
    /// `d`：月内日。
    Day,
    /// `H`：0–23 时。
    Hour,
    /// `m`：分钟。
    Minute,
    /// `s`：秒。
    Second,
    /// `S`：秒的小数部分。
    Fraction,
    /// `w`：ISO 周（周历年内的周序号）。
    WeekOfWeekYear,
    /// `[.S]`：可选的小数点加 1–3 位毫秒（自动识别模式专用）。
    OptionalMillis,
}

/// 单个字段记号（字母及其连续重复宽度）。
#[derive(Debug, Clone, Copy)]
struct FieldToken {
    /// 字段类型。
    kind: FieldKind,
    /// 模式字母连续重复次数（宽度）。
    width: usize,
}

/// 编译后的模式记号。
#[derive(Debug, Clone)]
enum Token {
    /// 字面文本（含引号字面量）。
    Literal(String),
    /// 字段记号。
    Field(FieldToken),
}

/// 解析过程中收集到的字段集合。
#[derive(Debug, Default)]
struct ParsedFields {
    year: Option<i32>,
    week_year: Option<i32>,
    month: Option<u32>,
    day: Option<u32>,
    hour: Option<u32>,
    minute: Option<u32>,
    second: Option<u32>,
    nanos: Option<u32>,
    week: Option<u32>,
}

/// 按 java.time 模式子集与 SMART 归一化规则解析日期时间文本。
///
/// 形参 `pattern`：java.time 风格模式（含 `'...'` 字面量与 `''` 转义）。
/// 形参 `value`：待解析文本，必须被模式完整消费。
pub fn parse_and_normalize(pattern: &str, value: &str) -> Option<NaiveDateTime> {
    parse_and_normalize_with(pattern, value, false)
}

/// 在允许 `[.S]` 可选毫秒记号的前提下解析并归一化（自动识别模式表使用）。
///
/// 形参 `pattern`：java.time 风格模式。
/// 形参 `value`：待解析文本。
/// 形参 `allow_optional_millis`：是否把 `[.S]` 识别为可选毫秒字段。
fn parse_and_normalize_with(
    pattern: &str,
    value: &str,
    allow_optional_millis: bool,
) -> Option<NaiveDateTime> {
    let week_mode = contains_unquoted_w(pattern);
    let tokens = compile_pattern(pattern, week_mode, allow_optional_millis)?;
    let fields = parse_fields(&tokens, value)?;
    normalize(&fields)
}

/// 按 java.time 模式子集格式化日期时间；遇到不支持的模式字母或未闭合引号返回 `None`。
///
/// 形参 `dt`：待格式化的本地日期时间。
/// 形参 `pattern`：java.time 风格模式。
pub fn format_dt(dt: NaiveDateTime, pattern: &str) -> Option<String> {
    let week_mode = contains_unquoted_w(pattern);
    let tokens = compile_pattern(pattern, week_mode, false)?;
    let mut out = String::new();
    for token in tokens {
        match token {
            Token::Literal(text) => out.push_str(&text),
            Token::Field(field) => out.push_str(&format_field(&field, dt)?),
        }
    }
    Some(out)
}

/// 自动识别日期时间文本。
///
/// 纯数字按位数分流（13 位毫秒、10 位秒、14/12/8 位压缩日期时间、6 位依次尝试
/// `yyMMdd`/`yyyyMM`/`yyyyww`、4 位依次尝试 `yyMM`/`yyww`）；非纯数字按 28 条模式顺序尝试；
/// 全失败且含空格时按首个空格拆分日期与时间后缀递归识别。
///
/// 形参 `value`：待识别文本。
/// 形参 `tz`：epoch 换算使用的时区偏移。
pub fn auto_detect(value: &str, tz: JavaTz) -> Option<NaiveDateTime> {
    if is_pure_digits(value) {
        return match value.len() {
            13 => value
                .parse::<i64>()
                .ok()
                .and_then(|millis| local_from_epoch_millis(millis, tz)),
            10 => value
                .parse::<i64>()
                .ok()
                .and_then(|secs| local_from_epoch_seconds(secs, tz)),
            14 => parse_and_normalize("yyyyMMddHHmmss", value),
            12 => parse_and_normalize("yyyyMMddHHmm", value),
            6 => parse_and_normalize("yyMMdd", value)
                .or_else(|| parse_and_normalize("yyyyMM", value))
                .or_else(|| parse_and_normalize("yyyyww", value)),
            8 => parse_and_normalize("yyyyMMdd", value),
            4 => parse_and_normalize("yyMM", value).or_else(|| parse_and_normalize("yyww", value)),
            _ => None,
        };
    }
    for pattern in AUTO_DETECT_PATTERN_LIST {
        if let Some(dt) = parse_and_normalize_with(pattern, value, true) {
            return Some(dt);
        }
    }
    if let Some(space) = value.find(' ') {
        let date_part = java_trim(&value[..space]);
        let time_part = java_trim(&value[space + 1..]);
        // 日期与时间两段均须非空，否则视为识别失败。
        if !date_part.is_empty() && !time_part.is_empty() {
            let date = auto_detect(date_part, tz)?;
            let time = parse_time_suffix(time_part, tz)?;
            return Some(NaiveDateTime::new(date.date(), time.time()));
        }
    }
    None
}

/// 按显式来源解析日期时间。
///
/// 来源为 `epoch`/`epoch_ms` 时要求纯数字并做时区换算；否则按模式解析，
/// 模式不含未加引号的时间字母且值含空格时拆分时间后缀。
///
/// 形参 `value`：待解析文本。
/// 形参 `source_spec`：`epoch`、`epoch_ms` 或模式串。
/// 形参 `tz`：epoch 换算使用的时区偏移。
pub fn parse_explicit(value: &str, source_spec: &str, tz: JavaTz) -> Option<NaiveDateTime> {
    match source_spec {
        "epoch" => {
            if !is_pure_digits(value) {
                return None;
            }
            return value
                .parse::<i64>()
                .ok()
                .and_then(|secs| local_from_epoch_seconds(secs, tz));
        }
        "epoch_ms" => {
            if !is_pure_digits(value) {
                return None;
            }
            return value
                .parse::<i64>()
                .ok()
                .and_then(|millis| local_from_epoch_millis(millis, tz));
        }
        _ => {}
    }
    let parsed = parse_and_normalize(source_spec, value);
    // 模式本身含时间字母时不拆分时间后缀，保持原解析结果。
    if parsed.is_some() || has_unquoted_time_letter(source_spec) {
        return parsed;
    }
    let space = value.find(' ')?;
    let date_part = java_trim(&value[..space]);
    let time_part = java_trim(&value[space + 1..]);
    if date_part.is_empty() || time_part.is_empty() {
        return None;
    }
    let date = parse_and_normalize(source_spec, date_part)?;
    let time = parse_time_suffix(time_part, tz)?;
    Some(NaiveDateTime::new(date.date(), time.time()))
}

/// 解析时间后缀 `H[:m[:s[(. | :) 1-3 位毫秒]]]`。
///
/// 小数 1–3 位按毫秒放大（`.5` → 500ms、`.05` → 50ms、`.005` → 5ms）；
/// 返回结果日期固定为 1970-01-01，组合时只取时间部分。
///
/// 形参 `value`：时间后缀文本。
/// 形参 `_tz`：保留签名用的时区参数，仅解析时间本身不使用。
pub fn parse_time_suffix(value: &str, _tz: JavaTz) -> Option<NaiveDateTime> {
    let chars: Vec<char> = value.chars().collect();
    let (hour, mut pos) = parse_digits(&chars, 0, 1, 2)?;
    let mut minute = 0u32;
    let mut second = 0u32;
    let mut millis = 0u32;
    if pos < chars.len() && chars[pos] == ':' {
        pos += 1;
        let (m, next) = parse_digits(&chars, pos, 1, 2)?;
        minute = u32::try_from(m).ok()?;
        pos = next;
        if pos < chars.len() && chars[pos] == ':' {
            pos += 1;
            let (s, next) = parse_digits(&chars, pos, 1, 2)?;
            second = u32::try_from(s).ok()?;
            pos = next;
            // 毫秒仅跟在秒之后，`.` 与 `:` 两种分隔符均接受。
            if pos < chars.len() && (chars[pos] == '.' || chars[pos] == ':') {
                pos += 1;
                let digits_start = pos;
                let (fraction, next) = parse_digits(&chars, pos, 1, 3)?;
                let digits = next - digits_start;
                // 1 位小数表示百毫秒、2 位表示十毫秒、3 位表示毫秒。
                millis = u32::try_from(fraction)
                    .ok()?
                    .checked_mul(10u32.pow(3 - digits as u32))?;
                pos = next;
            }
        }
    }
    if pos != chars.len() {
        return None;
    }
    let hour = u32::try_from(hour).ok()?;
    let date = NaiveDate::from_ymd_opt(1970, 1, 1)?;
    let time = NaiveTime::from_hms_milli_opt(hour, minute, second, millis)?;
    Some(NaiveDateTime::new(date, time))
}

/// 应用 `@date:` 指令体（可能多行）。
///
/// 先按行序尝试 `source=>target` 显式对；若全部落空，则用首条裸目标配合
/// `auto_detect` 兜底；全部失败返回 `None` 由调用方保留原值。
///
/// 形参 `value`：待转换的原值。
/// 形参 `body`：`@date:` 之后的指令内容。
/// 形参 `tz`：epoch 换算使用的时区偏移。
pub fn apply_date_directive(value: &str, body: &str, tz: JavaTz) -> Option<String> {
    let mut pairs: Vec<(&str, &str)> = Vec::new();
    let mut first_bare: Option<&str> = None;
    for raw_line in body.lines() {
        let line = java_trim(raw_line);
        if line.is_empty() {
            continue;
        }
        if let Some(index) = line.find("=>") {
            let source = java_trim(&line[..index]);
            let target = java_trim(&line[index + 2..]);
            pairs.push((source, target));
        } else if first_bare.is_none() {
            // 仅记录首条裸目标，后续裸行忽略。
            first_bare = Some(line);
        }
    }
    for (source, target) in pairs {
        if let Some(parsed) = parse_explicit(value, source, tz)
            && let Some(formatted) = format_dt(parsed, target)
        {
            return Some(formatted);
        }
    }
    if let Some(target) = first_bare
        && let Some(parsed) = auto_detect(value, tz)
        && let Some(formatted) = format_dt(parsed, target)
    {
        return Some(formatted);
    }
    None
}

/// 判断模式中是否存在未被单引号包裹的 `w`（命中时走自定义周格式路径）。
///
/// 形参 `pattern`：java.time 风格模式。
fn contains_unquoted_w(pattern: &str) -> bool {
    pattern_has_unquoted(pattern, |c| c == 'w')
}

/// 判断模式中是否存在未加引号的时间字母（`H K h k m s S A a N n`）。
///
/// 形参 `pattern`：java.time 风格模式。
fn has_unquoted_time_letter(pattern: &str) -> bool {
    pattern_has_unquoted(pattern, |c| "HKhkmsSAaNn".contains(c))
}

/// 扫描模式中未被单引号包裹且满足谓词的字符，正确处理 `''` 转义。
///
/// 形参 `pattern`：java.time 风格模式。
/// 形参 `predicate`：字符命中判定。
fn pattern_has_unquoted(pattern: &str, predicate: impl Fn(char) -> bool) -> bool {
    let mut in_quote = false;
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quote {
            if c == '\'' {
                // 引号内的 `''` 表示单个引号字面量，不结束引号状态。
                if chars.peek() == Some(&'\'') {
                    chars.next();
                } else {
                    in_quote = false;
                }
            }
        } else if c == '\'' {
            if chars.peek() == Some(&'\'') {
                chars.next();
            } else {
                in_quote = true;
            }
        } else if predicate(c) {
            return true;
        }
    }
    false
}

/// 把模式编译为记号序列；不支持的字母或未闭合引号返回 `None`。
///
/// 形参 `pattern`：java.time 风格模式。
/// 形参 `week_mode`：是否走自定义周格式路径（只允许 `y`/`w` 与字面量）。
/// 形参 `allow_optional_millis`：是否识别 `[.S]` 可选毫秒记号。
fn compile_pattern(
    pattern: &str,
    week_mode: bool,
    allow_optional_millis: bool,
) -> Option<Vec<Token>> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut tokens = Vec::new();
    let mut literal = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\'' {
            // 对齐 java.time 引号语义：引号内 `''` 视为单个引号；内容为空（`''`）则表示引号字面量。
            let mut end = i + 1;
            let mut closed = false;
            while end < chars.len() {
                if chars[end] == '\'' {
                    if end + 1 < chars.len() && chars[end + 1] == '\'' {
                        end += 2;
                        continue;
                    }
                    closed = true;
                    break;
                }
                end += 1;
            }
            if !closed {
                return None;
            }
            let content: String = chars[i + 1..end].iter().collect();
            if content.is_empty() {
                literal.push('\'');
            } else {
                literal.push_str(&content.replace("''", "'"));
            }
            i = end + 1;
            continue;
        }
        if allow_optional_millis && chars[i..].starts_with(&['[', '.', 'S', ']']) {
            if !literal.is_empty() {
                tokens.push(Token::Literal(std::mem::take(&mut literal)));
            }
            tokens.push(Token::Field(FieldToken {
                kind: FieldKind::OptionalMillis,
                width: 1,
            }));
            i += 4;
            continue;
        }
        if c.is_ascii_alphabetic() {
            let mut j = i;
            while j < chars.len() && chars[j] == c {
                j += 1;
            }
            let width = j - i;
            let kind = match (week_mode, c, width) {
                // 自定义周格式路径：yyyy/yy 映射为周历年，ww/w 映射为 ISO 周。
                (true, 'y', 2 | 4) => FieldKind::WeekBasedYear,
                (true, 'w', 1 | 2) => FieldKind::WeekOfWeekYear,
                (true, _, _) => return None,
                // 通用路径：y/u 为日历年，Y 为周历年。
                (false, 'y' | 'u', 1 | 2 | 4) => FieldKind::Year,
                (false, 'Y', 1 | 2 | 4) => FieldKind::WeekBasedYear,
                (false, 'M', 1 | 2) => FieldKind::Month,
                (false, 'd', 1 | 2) => FieldKind::Day,
                (false, 'H', 1 | 2) => FieldKind::Hour,
                (false, 'm', 1 | 2) => FieldKind::Minute,
                (false, 's', 1 | 2) => FieldKind::Second,
                (false, 'S', 1..=9) => FieldKind::Fraction,
                (false, 'w', 1 | 2) => FieldKind::WeekOfWeekYear,
                (false, _, _) => return None,
            };
            if !literal.is_empty() {
                tokens.push(Token::Literal(std::mem::take(&mut literal)));
            }
            tokens.push(Token::Field(FieldToken { kind, width }));
            i = j;
            continue;
        }
        literal.push(c);
        i += 1;
    }
    if !literal.is_empty() {
        tokens.push(Token::Literal(literal));
    }
    Some(tokens)
}

/// 按记号序列消费整段输入并收集字段值；不完整匹配或字段越界返回 `None`。
///
/// 形参 `tokens`：编译后的模式记号。
/// 形参 `value`：待解析文本。
fn parse_fields(tokens: &[Token], value: &str) -> Option<ParsedFields> {
    let chars: Vec<char> = value.chars().collect();
    let mut fields = ParsedFields::default();
    let mut pos = 0;
    for token in tokens {
        match token {
            Token::Literal(text) => {
                let lit: Vec<char> = text.chars().collect();
                if !chars[pos..].starts_with(&lit) {
                    return None;
                }
                pos += lit.len();
            }
            Token::Field(field) => {
                pos = parse_field(&chars, pos, field, &mut fields)?;
            }
        }
    }
    // 必须完整消费整段输入。
    if pos != chars.len() {
        return None;
    }
    Some(fields)
}

/// 消费单个字段并把取值写入字段集合，返回新的字符位置。
///
/// 形参 `chars`：输入字符序列。
/// 形参 `pos`：当前字符偏移。
/// 形参 `field`：字段记号。
/// 形参 `fields`：字段收集器。
fn parse_field(
    chars: &[char],
    pos: usize,
    field: &FieldToken,
    fields: &mut ParsedFields,
) -> Option<usize> {
    let width = field.width;
    match field.kind {
        FieldKind::OptionalMillis => {
            // 可选段：仅当下一个字符是 `.` 时消费 1–3 位毫秒，否则跳过。
            if pos < chars.len() && chars[pos] == '.' {
                let digits_start = pos + 1;
                let (value, next) = parse_digits(chars, digits_start, 1, 3)?;
                let digits = next - digits_start;
                let millis = u32::try_from(value).ok()?;
                let nanos = millis
                    .checked_mul(10u32.pow(3 - digits as u32))?
                    .checked_mul(1_000_000)?;
                fields.nanos = Some(nanos);
                return Some(next);
            }
            Some(pos)
        }
        FieldKind::Fraction => {
            // java.time 的 S 宽度即精确位数：文本解析严格度独立于 ResolverStyle，
            // 必须恰好消费 width 位，不足或超过均解析失败；数值按宽度右补零换算为纳秒。
            let (value, next) = parse_digits(chars, pos, width, width)?;
            let nanos = u32::try_from(value)
                .ok()?
                .checked_mul(10u32.pow(9 - width as u32))?;
            fields.nanos = Some(nanos);
            Some(next)
        }
        FieldKind::Year => {
            let (year, next) = parse_year(chars, pos, width)?;
            fields.year = Some(year);
            Some(next)
        }
        FieldKind::WeekBasedYear => {
            let (year, next) = parse_year(chars, pos, width)?;
            fields.week_year = Some(year);
            Some(next)
        }
        FieldKind::Month => {
            let (value, next) = parse_number(chars, pos, width)?;
            // 月份越界直接失败，不做钳制。
            if !(1..=12).contains(&value) {
                return None;
            }
            fields.month = Some(u32::try_from(value).ok()?);
            Some(next)
        }
        FieldKind::Day => {
            let (value, next) = parse_number(chars, pos, width)?;
            // 1–31 之外的日直接失败；月内溢出交给归一化按 SMART 规则钳制。
            if !(1..=31).contains(&value) {
                return None;
            }
            fields.day = Some(u32::try_from(value).ok()?);
            Some(next)
        }
        FieldKind::Hour => {
            let (value, next) = parse_number(chars, pos, width)?;
            if !(0..=23).contains(&value) {
                return None;
            }
            fields.hour = Some(u32::try_from(value).ok()?);
            Some(next)
        }
        FieldKind::Minute => {
            let (value, next) = parse_number(chars, pos, width)?;
            if !(0..=59).contains(&value) {
                return None;
            }
            fields.minute = Some(u32::try_from(value).ok()?);
            Some(next)
        }
        FieldKind::Second => {
            let (value, next) = parse_number(chars, pos, width)?;
            if !(0..=59).contains(&value) {
                return None;
            }
            fields.second = Some(u32::try_from(value).ok()?);
            Some(next)
        }
        FieldKind::WeekOfWeekYear => {
            let (value, next) = parse_number(chars, pos, width)?;
            if !(1..=53).contains(&value) {
                return None;
            }
            fields.week = Some(u32::try_from(value).ok()?);
            Some(next)
        }
    }
}

/// 解析年份字段：宽度 2 按 2000–2099 窗口，宽度 4 固定 4 位，宽度 1 变长。
///
/// 形参 `chars`：输入字符序列。
/// 形参 `pos`：当前字符偏移。
/// 形参 `width`：模式字母宽度。
fn parse_year(chars: &[char], pos: usize, width: usize) -> Option<(i32, usize)> {
    match width {
        2 => {
            let (value, next) = parse_digits(chars, pos, 2, 2)?;
            Some((2000 + value as i32, next))
        }
        4 => {
            let (value, next) = parse_digits(chars, pos, 4, 4)?;
            Some((value as i32, next))
        }
        1 => {
            // 单字母年份变长读取，最多 9 位以避免溢出。
            let (value, next) = parse_digits(chars, pos, 1, 9)?;
            Some((value as i32, next))
        }
        _ => None,
    }
}

/// 解析变长数字字段：宽度 1 消费 1–2 位，宽度 2 固定 2 位。
///
/// 形参 `chars`：输入字符序列。
/// 形参 `pos`：当前字符偏移。
/// 形参 `width`：模式字母宽度。
fn parse_number(chars: &[char], pos: usize, width: usize) -> Option<(i64, usize)> {
    if width == 2 {
        parse_digits(chars, pos, 2, 2)
    } else {
        parse_digits(chars, pos, 1, 2)
    }
}

/// 从 `pos` 起读取 1..=`max` 位 ASCII 数字，至少读取 `min` 位。
///
/// 形参 `chars`：输入字符序列。
/// 形参 `pos`：起始偏移。
/// 形参 `min`：最少位数。
/// 形参 `max`：最多位数。
fn parse_digits(chars: &[char], pos: usize, min: usize, max: usize) -> Option<(i64, usize)> {
    let mut end = pos;
    let mut value: i64 = 0;
    while end < chars.len() && end - pos < max {
        let Some(digit) = chars[end].to_digit(10) else {
            break;
        };
        value = value.checked_mul(10)?.checked_add(i64::from(digit))?;
        end += 1;
    }
    if end - pos < min {
        return None;
    }
    Some((value, end))
}

/// 按归一化规则把字段集合组装为 `NaiveDateTime`。
///
/// 优先级：有小时 → 日期时间（日期须完整，时间缺省 0）；有日 → 起始日（须有年与月）；
/// 年+月 → 当月 1 日；周历年+周 → ISO 周周一；否则失败。
///
/// 形参 `fields`：解析收集的字段。
fn normalize(fields: &ParsedFields) -> Option<NaiveDateTime> {
    if let Some(hour) = fields.hour {
        let date = resolve_date(fields)?;
        let time = NaiveTime::from_hms_nano_opt(
            hour,
            fields.minute.unwrap_or(0),
            fields.second.unwrap_or(0),
            fields.nanos.unwrap_or(0),
        )?;
        return Some(NaiveDateTime::new(date, time));
    }
    if let Some(day) = fields.day {
        // 对齐 LocalDate.from 语义：日字段必须同时具备年与月，不做缺省补齐。
        let year = fields.year?;
        let month = fields.month?;
        let date = clamp_date(year, month, day)?;
        return Some(NaiveDateTime::new(date, NaiveTime::MIN));
    }
    if let (Some(year), Some(month)) = (fields.year, fields.month) {
        // YEAR+MONTH 分支是唯一允许把日缺省为 1 的路径。
        let date = NaiveDate::from_ymd_opt(year, month, 1)?;
        return Some(NaiveDateTime::new(date, NaiveTime::MIN));
    }
    if let (Some(week_year), Some(week)) = (fields.week_year, fields.week) {
        let date = normalize_week_date(week_year, week)?;
        return Some(NaiveDateTime::new(date, NaiveTime::MIN));
    }
    None
}

/// 从字段集合解析完整日期：日历年路径要求年、月、日均存在（按 SMART 钳制），
/// 否则回退到周历年+周的 ISO 周一。
///
/// 形参 `fields`：解析收集的字段。
fn resolve_date(fields: &ParsedFields) -> Option<NaiveDate> {
    if let Some(year) = fields.year {
        let month = fields.month?;
        let day = fields.day?;
        return clamp_date(year, month, day);
    }
    let week_year = fields.week_year?;
    let week = fields.week?;
    normalize_week_date(week_year, week)
}

/// 构造日期并把超出行末的日钳制到当月最后一天（SMART 解析语义）。
///
/// 形参 `year`：年份。
/// 形参 `month`：月份（1–12）。
/// 形参 `day`：日（1–31）。
fn clamp_date(year: i32, month: u32, day: u32) -> Option<NaiveDate> {
    let first = NaiveDate::from_ymd_opt(year, month, 1)?;
    let next_month = first.checked_add_months(Months::new(1))?;
    let last_day = next_month.pred_opt()?.day();
    NaiveDate::from_ymd_opt(year, month, day.min(last_day))
}

/// 把周历年与 ISO 周序号换算为该周的周一，并回验周历年一致。
///
/// 形参 `week_year`：ISO 周历年。
/// 形参 `week`：周序号（1–53）。
fn normalize_week_date(week_year: i32, week: u32) -> Option<NaiveDate> {
    let jan4 = NaiveDate::from_ymd_opt(week_year, 1, 4)?;
    // 1 月 4 日所在周即第 1 周，其周一由 1 月 4 日的星期偏移得到。
    let offset = jan4.weekday().num_days_from_monday() as i64;
    let week1_monday = jan4.checked_sub_signed(Duration::days(offset))?;
    let monday =
        week1_monday.checked_add_signed(Duration::days(i64::from(week.checked_sub(1)?) * 7))?;
    // 周序号越界（如 53 周落入下一年）时回验失败。
    if monday.iso_week().year() != week_year {
        return None;
    }
    Some(monday)
}

/// epoch 秒按给定时区偏移换算为本地日期时间。
///
/// 形参 `secs`：Unix 纪元秒。
/// 形参 `tz`：时区偏移。
fn local_from_epoch_seconds(secs: i64, tz: JavaTz) -> Option<NaiveDateTime> {
    let utc: DateTime<Utc> = DateTime::from_timestamp(secs, 0)?;
    utc.naive_utc()
        .checked_add_signed(Duration::seconds(i64::from(tz.offset_seconds)))
}

/// epoch 毫秒按给定时区偏移换算为本地日期时间（商余用欧几里得除余）。
///
/// 形参 `millis`：Unix 纪元毫秒。
/// 形参 `tz`：时区偏移。
fn local_from_epoch_millis(millis: i64, tz: JavaTz) -> Option<NaiveDateTime> {
    let secs = millis.div_euclid(1000);
    let ms = millis.rem_euclid(1000);
    let base = local_from_epoch_seconds(secs, tz)?;
    base.checked_add_signed(Duration::milliseconds(ms))
}

/// 按字段记号格式化日期时间中的对应部分。
///
/// 形参 `field`：字段记号。
/// 形参 `dt`：待格式化的日期时间。
fn format_field(field: &FieldToken, dt: NaiveDateTime) -> Option<String> {
    match field.kind {
        FieldKind::Year => format_year(dt.year(), field.width),
        FieldKind::WeekBasedYear => format_year(dt.iso_week().year(), field.width),
        FieldKind::Month => pad_number(dt.month(), field.width),
        FieldKind::Day => pad_number(dt.day(), field.width),
        FieldKind::Hour => pad_number(dt.hour(), field.width),
        FieldKind::Minute => pad_number(dt.minute(), field.width),
        FieldKind::Second => pad_number(dt.second(), field.width),
        FieldKind::WeekOfWeekYear => pad_number(dt.iso_week().week(), field.width),
        FieldKind::Fraction => {
            if !(1..=9).contains(&field.width) {
                return None;
            }
            // java.time 按宽度向下取整截断（不四舍五入），不足宽度时补零；
            // 取纳秒 9 位零填充字符串的前 width 位可同时满足截断与补齐。
            let full = format!("{:09}", dt.nanosecond());
            Some(full.chars().take(field.width).collect())
        }
        FieldKind::OptionalMillis => Some(format!(".{:03}", dt.nanosecond() / 1_000_000)),
    }
}

/// 按年份宽度格式化：1 不补零、2 取末两位补零、4 补足四位。
///
/// 形参 `year`：年份值。
/// 形参 `width`：模式字母宽度。
fn format_year(year: i32, width: usize) -> Option<String> {
    match width {
        1 => Some(year.to_string()),
        2 => Some(format!("{:02}", year.rem_euclid(100))),
        4 => Some(format!("{:04}", year)),
        _ => None,
    }
}

/// 按宽度格式化普通数字：1 不补零、2 补足两位。
///
/// 形参 `value`：待格式化数值。
/// 形参 `width`：模式字母宽度。
fn pad_number(value: u32, width: usize) -> Option<String> {
    match width {
        1 => Some(value.to_string()),
        2 => Some(format!("{:02}", value)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dt(
        year: i32,
        month: u32,
        day: u32,
        hour: u32,
        minute: u32,
        second: u32,
        nanos: u32,
    ) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(year, month, day)
            .and_then(|d| d.and_hms_nano_opt(hour, minute, second, nanos))
            .expect("测试日期字面量应合法")
    }

    fn tz8() -> JavaTz {
        JavaTz {
            offset_seconds: 8 * 3600,
        }
    }

    #[test]
    fn should_parse_dash_patterns() {
        let tz = tz8();
        assert_eq!(
            auto_detect("2024-1-5 8:3:4", tz),
            Some(dt(2024, 1, 5, 8, 3, 4, 0))
        );
        assert_eq!(
            auto_detect("2024-01-05", tz),
            Some(dt(2024, 1, 5, 0, 0, 0, 0))
        );
        assert_eq!(
            auto_detect("2024-1-5T08:03:04.123", tz),
            Some(dt(2024, 1, 5, 8, 3, 4, 123_000_000))
        );
        assert_eq!(
            parse_and_normalize("yyyy-M-d H:m:s", "2024-1-5 8:3:4"),
            Some(dt(2024, 1, 5, 8, 3, 4, 0))
        );
    }

    #[test]
    fn should_parse_compact_digits() {
        let tz = tz8();
        assert_eq!(
            auto_detect("20240105123045", tz),
            Some(dt(2024, 1, 5, 12, 30, 45, 0))
        );
        assert_eq!(
            auto_detect("202401051230", tz),
            Some(dt(2024, 1, 5, 12, 30, 0, 0))
        );
        assert_eq!(
            auto_detect("20240105", tz),
            Some(dt(2024, 1, 5, 0, 0, 0, 0))
        );
        assert_eq!(auto_detect("240105", tz), Some(dt(2024, 1, 5, 0, 0, 0, 0)));
        assert_eq!(auto_detect("202401", tz), Some(dt(2024, 1, 1, 0, 0, 0, 0)));
        assert_eq!(auto_detect("2401", tz), Some(dt(2024, 1, 1, 0, 0, 0, 0)));
        assert_eq!(auto_detect("2024-01", tz), Some(dt(2024, 1, 1, 0, 0, 0, 0)));
    }

    #[test]
    fn should_parse_epochs_with_tz() {
        let tz = tz8();
        assert_eq!(
            auto_detect("1700000000", tz),
            Some(dt(2023, 11, 15, 6, 13, 20, 0))
        );
        assert_eq!(
            auto_detect("1700000000000", tz),
            Some(dt(2023, 11, 15, 6, 13, 20, 0))
        );
        assert_eq!(
            parse_explicit("1700000000", "epoch", tz),
            Some(dt(2023, 11, 15, 6, 13, 20, 0))
        );
        assert_eq!(
            parse_explicit("1700000000000", "epoch_ms", tz),
            Some(dt(2023, 11, 15, 6, 13, 20, 0))
        );
        assert_eq!(parse_explicit("1700000000x", "epoch", tz), None);
    }

    #[test]
    fn should_parse_iso_week() {
        assert_eq!(
            parse_and_normalize("yyyy-w", "2024-1"),
            Some(dt(2024, 1, 1, 0, 0, 0, 0))
        );
        assert_eq!(parse_and_normalize("yyyy-w", "2024-53"), None);
        assert_eq!(
            auto_detect("202452", tz8()),
            Some(dt(2024, 12, 23, 0, 0, 0, 0))
        );
    }

    #[test]
    fn should_refuse_unsupported_pattern_letters() {
        assert_eq!(parse_and_normalize("yyyy-MMM", "2024-Jan"), None);
        assert_eq!(format_dt(dt(2024, 1, 5, 0, 0, 0, 0), "yyyy-MMM"), None);
        assert_eq!(parse_and_normalize("yyyy-MM-dd'T", "2024-01-05T"), None);
    }

    #[test]
    fn should_parse_time_suffix() {
        let tz = tz8();
        assert_eq!(
            parse_explicit("2024-01-05 08:03", "yyyy-MM-dd", tz),
            Some(dt(2024, 1, 5, 8, 3, 0, 0))
        );
        assert_eq!(
            parse_explicit("2024-01-05 08:03:04.5", "yyyy-MM-dd", tz),
            Some(dt(2024, 1, 5, 8, 3, 4, 500_000_000))
        );
        assert_eq!(
            parse_time_suffix("08:03:04:500", tz),
            Some(dt(1970, 1, 1, 8, 3, 4, 500_000_000))
        );
        assert_eq!(parse_time_suffix("8", tz), Some(dt(1970, 1, 1, 8, 0, 0, 0)));
        assert_eq!(
            parse_time_suffix("08:03:04.05", tz),
            Some(dt(1970, 1, 1, 8, 3, 4, 50_000_000))
        );
        assert_eq!(
            parse_time_suffix("08:03:04.005", tz),
            Some(dt(1970, 1, 1, 8, 3, 4, 5_000_000))
        );
        assert_eq!(parse_time_suffix("08:03:04.1234", tz), None);
        assert_eq!(parse_time_suffix("25", tz), None);
    }

    #[test]
    fn should_apply_date_directive_pairs() {
        let tz = tz8();
        assert_eq!(
            apply_date_directive("20240105", "yyyyMMdd=>yyyy-MM-dd", tz),
            Some("2024-01-05".to_string())
        );
        assert_eq!(
            apply_date_directive("20240105", "yyyyMMdd=>yyyy-MM-dd\nyyyyMMdd=>MM/dd", tz),
            Some("2024-01-05".to_string())
        );
        assert_eq!(
            apply_date_directive("20240105", "yyyy/MM/dd=>yyyy-MM-dd\nyyyyMMdd=>MM/dd", tz),
            Some("01/05".to_string())
        );
        assert_eq!(
            apply_date_directive("2024-01-05", "yyyy/MM/dd", tz),
            Some("2024/01/05".to_string())
        );
        assert_eq!(
            apply_date_directive("not-a-date", "yyyyMMdd=>yyyy-MM-dd", tz),
            None
        );
        assert_eq!(apply_date_directive("not-a-date", "yyyy/MM/dd", tz), None);
    }

    #[test]
    fn should_apply_smart_clamping_and_reject_out_of_range() {
        assert_eq!(
            parse_and_normalize("yyyy-MM-dd", "2024-02-30"),
            Some(dt(2024, 2, 29, 0, 0, 0, 0))
        );
        assert_eq!(
            parse_and_normalize("yyyy-MM-dd", "2023-02-30"),
            Some(dt(2023, 2, 28, 0, 0, 0, 0))
        );
        assert_eq!(parse_and_normalize("yyyy-MM-dd", "2024-13-01"), None);
        assert_eq!(parse_and_normalize("yyyy-MM-dd", "2024-00-01"), None);
        assert_eq!(parse_and_normalize("yyyy-MM-dd", "2024-01-00"), None);
        assert_eq!(parse_and_normalize("yyyy-MM-dd", "2024-01-32"), None);
        assert_eq!(parse_and_normalize("yyyy-MM-dd HH", "2024-01-01 24"), None);
    }

    #[test]
    fn should_reject_incomplete_dates_in_normalization() {
        // 小时分支缺月或日时对齐 LocalDateTime.from：解析失败而非补齐默认值。
        assert_eq!(parse_and_normalize("yyyy HH", "2024 08"), None);
        assert_eq!(parse_and_normalize("yyyy-MM HH:mm", "2024-02 08:00"), None);
        // 日分支缺月时对齐 LocalDate.from：解析失败。
        assert_eq!(parse_and_normalize("yyyy-dd", "2024-05"), None);
        // 正向对照：YEAR+MONTH 分支合法缺省日为 1，完整日期时间正常解析。
        assert_eq!(
            parse_and_normalize("yyyy-MM", "2024-02"),
            Some(dt(2024, 2, 1, 0, 0, 0, 0))
        );
        assert_eq!(
            parse_and_normalize("yyyy-MM-dd HH:mm", "2024-02-03 08:00"),
            Some(dt(2024, 2, 3, 8, 0, 0, 0))
        );
    }

    #[test]
    fn should_format_common_patterns() {
        let value = dt(2024, 1, 5, 8, 3, 4, 123_000_000);
        assert_eq!(
            format_dt(value, "yyyy-MM-dd"),
            Some("2024-01-05".to_string())
        );
        assert_eq!(
            format_dt(value, "yyyy/MM/dd"),
            Some("2024/01/05".to_string())
        );
        assert_eq!(format_dt(value, "yyyyMMdd"), Some("20240105".to_string()));
        assert_eq!(format_dt(value, "MM/dd"), Some("01/05".to_string()));
        assert_eq!(
            format_dt(value, "yyyy-M-d H:m:s"),
            Some("2024-1-5 8:3:4".to_string())
        );
        assert_eq!(
            format_dt(value, "yyyy-MM-dd HH:mm:ss.SSS"),
            Some("2024-01-05 08:03:04.123".to_string())
        );
        assert_eq!(
            format_dt(value, "yyyy-MM-dd'T'HH:mm:ss"),
            Some("2024-01-05T08:03:04".to_string())
        );
        assert_eq!(
            format_dt(dt(2024, 3, 5, 0, 0, 0, 0), "yyMMdd"),
            Some("240305".to_string())
        );
    }

    #[test]
    fn should_format_fraction_with_exact_pattern_width() {
        // 纳秒为 0 时按模式宽度补零（JDK 25 实测 S 宽度即输出位数）。
        let zero = dt(2024, 1, 5, 8, 3, 4, 0);
        assert_eq!(format_dt(zero, "S"), Some("0".to_string()));
        assert_eq!(format_dt(zero, "SS"), Some("00".to_string()));
        assert_eq!(format_dt(zero, "SSS"), Some("000".to_string()));
        assert_eq!(format_dt(zero, "SSSSSSSSS"), Some("000000000".to_string()));
        // 纳秒 123456789：按宽度截断（向下取整，不四舍五入）。
        let full = dt(2024, 1, 5, 8, 3, 4, 123_456_789);
        assert_eq!(format_dt(full, "S"), Some("1".to_string()));
        assert_eq!(format_dt(full, "SS"), Some("12".to_string()));
        assert_eq!(format_dt(full, "SSS"), Some("123".to_string()));
        assert_eq!(format_dt(full, "SSSS"), Some("1234".to_string()));
        assert_eq!(format_dt(full, "SSSSSS"), Some("123456".to_string()));
        assert_eq!(format_dt(full, "SSSSSSSSS"), Some("123456789".to_string()));
        // 尾零按宽度保留：纳秒 120000000 配 SSS 为 120、配 SSSS 为 1200。
        let trailing = dt(2024, 1, 5, 8, 3, 4, 120_000_000);
        assert_eq!(format_dt(trailing, "SSS"), Some("120".to_string()));
        assert_eq!(format_dt(trailing, "SSSS"), Some("1200".to_string()));
        assert_eq!(
            format_dt(trailing, "SSSSSSSSS"),
            Some("120000000".to_string())
        );
        assert_eq!(
            format_dt(dt(2024, 1, 5, 8, 3, 4, 123_000_000), "SSSSSS"),
            Some("123000".to_string())
        );
        // 宽度 10 超出 java.time 的 S 支持上限（1–9），视为不支持的模式。
        assert_eq!(format_dt(full, "SSSSSSSSSS"), None);
    }

    #[test]
    fn should_parse_fraction_with_exact_pattern_width() {
        // S：恰好 1 位，按 1 位小数右补零到纳秒。
        assert_eq!(
            parse_and_normalize("yyyy-MM-dd HH:mm:ss.S", "2024-01-05 08:03:04.5"),
            Some(dt(2024, 1, 5, 8, 3, 4, 500_000_000))
        );
        // 不足宽度（含小数点后 0 位）与超过宽度均拒绝。
        assert_eq!(
            parse_and_normalize("yyyy-MM-dd HH:mm:ss.S", "2024-01-05 08:03:04."),
            None
        );
        assert_eq!(
            parse_and_normalize("yyyy-MM-dd HH:mm:ss.S", "2024-01-05 08:03:04.55"),
            None
        );
        assert_eq!(
            parse_and_normalize("yyyy-MM-dd HH:mm:ss.S", "2024-01-05 08:03:04"),
            None
        );
        // SS：恰好 2 位。
        assert_eq!(
            parse_and_normalize("yyyy-MM-dd HH:mm:ss.SS", "2024-01-05 08:03:04.12"),
            Some(dt(2024, 1, 5, 8, 3, 4, 120_000_000))
        );
        assert_eq!(
            parse_and_normalize("yyyy-MM-dd HH:mm:ss.SS", "2024-01-05 08:03:04.1"),
            None
        );
        assert_eq!(
            parse_and_normalize("yyyy-MM-dd HH:mm:ss.SS", "2024-01-05 08:03:04.123"),
            None
        );
        // SSS：恰好 3 位；前导零与全零都可解析。
        assert_eq!(
            parse_and_normalize("yyyy-MM-dd HH:mm:ss.SSS", "2024-01-05 08:03:04.123"),
            Some(dt(2024, 1, 5, 8, 3, 4, 123_000_000))
        );
        assert_eq!(
            parse_and_normalize("yyyy-MM-dd HH:mm:ss.SSS", "2024-01-05 08:03:04.005"),
            Some(dt(2024, 1, 5, 8, 3, 4, 5_000_000))
        );
        assert_eq!(
            parse_and_normalize("yyyy-MM-dd HH:mm:ss.SSS", "2024-01-05 08:03:04.000"),
            Some(dt(2024, 1, 5, 8, 3, 4, 0))
        );
        assert_eq!(
            parse_and_normalize("yyyy-MM-dd HH:mm:ss.SSS", "2024-01-05 08:03:04.1"),
            None
        );
        assert_eq!(
            parse_and_normalize("yyyy-MM-dd HH:mm:ss.SSS", "2024-01-05 08:03:04.12"),
            None
        );
        assert_eq!(
            parse_and_normalize("yyyy-MM-dd HH:mm:ss.SSS", "2024-01-05 08:03:04.1234"),
            None
        );
        // SSSSSS：恰好 6 位，按微秒精度右补零到纳秒。
        assert_eq!(
            parse_and_normalize("yyyy-MM-dd HH:mm:ss.SSSSSS", "2024-01-05 08:03:04.123456"),
            Some(dt(2024, 1, 5, 8, 3, 4, 123_456_000))
        );
        assert_eq!(
            parse_and_normalize("yyyy-MM-dd HH:mm:ss.SSSSSS", "2024-01-05 08:03:04.123"),
            None
        );
        // SSSSSSSSS：恰好 9 位，完整纳秒；超过 9 位拒绝。
        assert_eq!(
            parse_and_normalize(
                "yyyy-MM-dd HH:mm:ss.SSSSSSSSS",
                "2024-01-05 08:03:04.123456789"
            ),
            Some(dt(2024, 1, 5, 8, 3, 4, 123_456_789))
        );
        assert_eq!(
            parse_and_normalize(
                "yyyy-MM-dd HH:mm:ss.SSSSSSSSS",
                "2024-01-05 08:03:04.1234567891"
            ),
            None
        );
        // 宽度 10 超出支持范围，模式编译即失败。
        assert_eq!(
            parse_and_normalize(
                "yyyy-MM-dd HH:mm:ss.SSSSSSSSSS",
                "2024-01-05 08:03:04.1234567890"
            ),
            None
        );
    }

    #[test]
    fn should_format_and_parse_custom_week_patterns() {
        assert_eq!(
            format_dt(dt(2024, 1, 1, 0, 0, 0, 0), "yyyy-w"),
            Some("2024-1".to_string())
        );
        assert_eq!(
            format_dt(dt(2024, 1, 1, 0, 0, 0, 0), "yyyy-ww"),
            Some("2024-01".to_string())
        );
        assert_eq!(
            format_dt(dt(2024, 12, 30, 0, 0, 0, 0), "yyyy-ww"),
            Some("2025-01".to_string())
        );
        assert_eq!(
            parse_and_normalize("yyyy-ww", "2024-01"),
            Some(dt(2024, 1, 1, 0, 0, 0, 0))
        );
        assert_eq!(
            parse_and_normalize("yy-w", "24-1"),
            Some(dt(2024, 1, 1, 0, 0, 0, 0))
        );
        assert_eq!(parse_and_normalize("yyyy-ww", "2024-00"), None);
    }

    #[test]
    fn should_parse_quoted_literals_and_escapes() {
        assert_eq!(
            parse_and_normalize("yyyy''MM", "2024'01"),
            Some(dt(2024, 1, 1, 0, 0, 0, 0))
        );
        assert_eq!(
            parse_and_normalize("yyyy年M月d日", "2024年1月5日"),
            Some(dt(2024, 1, 5, 0, 0, 0, 0))
        );
        assert_eq!(parse_and_normalize("yyyy-MM-dd", "2024-01-05x"), None);
    }

    #[test]
    fn should_expose_supported_pattern_metadata() {
        let auto = auto_detect_patterns();
        assert_eq!(auto.len(), 28);
        assert_eq!(auto[0], "yyyy-M-d H:m:s[.S]");
        assert_eq!(auto[27], "yy.w");
        assert_eq!(
            compact_numeric_patterns(),
            [
                "yyyyMMddHHmmss",
                "yyyyMMddHHmm",
                "yyyyMMdd",
                "yyMMdd",
                "yyyyMM",
                "yyMM",
                "yyyyww",
                "yyww"
            ]
            .as_slice()
        );
        assert_eq!(epoch_source_keywords(), ["epoch", "epoch_ms"].as_slice());
    }
}
