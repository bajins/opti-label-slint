//! 计算字段求值。
//!
//! 核心逻辑：复刻源 `CalcFieldEvaluator`——公式中的 `$P{id}` 先按当前行取值替换；
//! 替换后整体满足纯算术字符集（数字/运算符/括号/空白，且至少含一个数字）时交给
//! exp4j 兼容求值器，结果按 Java `BigDecimal.valueOf(...).stripTrailingZeros().toPlainString()`
//! 输出；否则按顶层 `+` 做字符串拼接（单/双引号内的 `+` 与字面量引号按源规则处理）。
//! 求值失败回退字符串拼接，保证预览不中断；变量缺失取空串。
//!
//! 设计意图：与数据源取数解耦，行数据统一为 `serde_json::Map`（值可为字符串/数字/布尔/null），
//! 计算字段按声明顺序写回行内，后一个字段可引用前一个结果。

use ol_core::javacompat::floatdec::java_double_to_string;
use std::str;

use ol_core::javacompat::str::{java_is_blank, java_trim};
use ol_print::expression::evaluate_expression;
use serde_json::{Map, Value};

use ol_core::print::model::PanelField;

/// 纯算术表达式字符集：ASCII 数字、ASCII 空白与 `+ - * / ( ) .`。
fn is_arithmetic_char(ch: char) -> bool {
    ch.is_ascii_digit()
        || matches!(ch, ' ' | '\t' | '\n' | '\u{000B}' | '\u{000C}' | '\r')
        || matches!(ch, '+' | '-' | '*' | '/' | '(' | ')' | '.')
}

/// 替换公式中的 `$P{id}` 占位符为当前行取值。
///
/// 占位符规则与源正则 `\$P\{([^}]+)}` 一致：id 至少一个字符且不含 `}`；
/// 未闭合或不含 id 的片段原样保留。替换文本按源 `Matcher.quoteReplacement` 语义
/// 作为字面量写入（不做 `$`/`\` 转义解释）。
///
/// 形参 `formula`：公式原文；
/// 形参 `row`：当前行数据。
fn substitute(formula: &str, row: &Map<String, Value>) -> String {
    let mut result = String::with_capacity(formula.len());
    let mut rest = formula;
    while let Some(start) = rest.find("$P{") {
        result.push_str(&rest[..start]);
        let after = &rest[start + "$P{".len()..];
        match after.find('}') {
            Some(end) if end > 0 => {
                // 与源一致：id 不去除空白，仅取值时才 trim。
                result.push_str(&string_value(row, &after[..end]));
                rest = &after[end + 1..];
            }
            _ => {
                // 空 id 或无闭合：该位置不构成占位符，继续向后扫描。
                result.push_str("$P{");
                rest = after;
            }
        }
    }
    result.push_str(rest);
    result
}

/// 取当前行指定变量的字符串值。
///
/// 先按变量标识精确匹配；未命中时按 ASCII 不区分大小写回退（数据库列标签常为大写，
/// 而 `$P{id}` 通常按小写书写）。行值到字符串的转换对齐 Java `String.valueOf`：
/// null 为空串、布尔为 `true/false`、整数按十进制、浮点按 Java `Double.toString`、
/// 嵌套结构按紧凑 JSON 文本。
///
/// 形参 `row`：当前行数据；
/// 形参 `id`：变量标识（按 Java `String.trim` 去首尾空白后匹配）。
fn string_value(row: &Map<String, Value>, id: &str) -> String {
    let key = java_trim(id);
    let direct = row.get(key);
    let value = direct.or_else(|| {
        row.iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
            .map(|(_, value)| value)
    });
    match value {
        None | Some(Value::Null) => String::new(),
        Some(value) => json_value_to_java_string(value),
    }
}

/// 把行内 JSON 值转为 Java `String.valueOf` 风格的字符串。
///
/// 形参 `value`：行内值。
fn json_value_to_java_string(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => {
            if number.is_i64() || number.is_u64() {
                number.to_string()
            } else {
                number
                    .as_f64()
                    .map(java_double_to_string)
                    .unwrap_or_else(|| number.to_string())
            }
        }
        Value::String(text) => text.clone(),
        Value::Array(_) | Value::Object(_) => {
            serde_json::to_string(value).unwrap_or_else(|_| String::new())
        }
    }
}

/// 按顶层 `+` 拆分并去除字符串字面量引号。
///
/// 单/双引号内不拆 `+`，也不切换另一种引号状态（与源逐字符实现一致，不处理转义）；
/// 每段按 Java `String.trim` 去空白，随后仅在首尾为同种成对引号时去掉这两个字符。
///
/// 形参 `expression`：变量替换后的表达式。
fn concatenate(expression: &str) -> String {
    let mut result = String::with_capacity(expression.len());
    let mut part = String::new();
    let mut in_single = false;
    let mut in_double = false;
    for ch in expression.chars() {
        if ch == '\'' && !in_double {
            in_single = !in_single;
        } else if ch == '"' && !in_single {
            in_double = !in_double;
        }
        if ch == '+' && !in_single && !in_double {
            result.push_str(&strip_quotes(&part));
            part.clear();
        } else {
            part.push(ch);
        }
    }
    result.push_str(&strip_quotes(&part));
    result
}

/// 去除首尾空白与成对包裹的引号。
///
/// 形参 `raw`：片段原文。
fn strip_quotes(raw: &str) -> String {
    let text = java_trim(raw);
    let mut chars = text.chars();
    let (Some(first), Some(last)) = (chars.next(), chars.next_back()) else {
        return text.to_owned();
    };
    let quoted = (first == '\'' && last == '\'') || (first == '"' && last == '"');
    if !quoted || text.chars().count() < 2 {
        return text.to_owned();
    }
    chars.as_str().to_owned()
}

/// 按 Java `BigDecimal.valueOf(value).stripTrailingZeros().toPlainString()` 排版。
///
/// 非有限值（源构造 BigDecimal 时抛 `NumberFormatException`，求值方回退字符串拼接）
/// 返回 `None`。零值（含负零）去掉符号与小数位输出 `0`。
///
/// 形参 `value`：exp4j 求值结果。
pub fn format_arithmetic(value: f64) -> Option<String> {
    if !value.is_finite() {
        return None;
    }
    let text = java_double_to_string(value);
    let (negative, unsigned) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.as_str()),
    };
    let (mantissa, exponent) = match unsigned.find(['E', 'e']) {
        Some(index) => {
            let exponent = unsigned.get(index + 1..)?.parse::<i32>().ok()?;
            (unsigned.get(..index)?, exponent)
        }
        None => (unsigned, 0),
    };
    let (integer_part, fraction_part) = match mantissa.split_once('.') {
        Some((integer, fraction)) => (integer, fraction),
        None => (mantissa, ""),
    };
    let mut digits: Vec<u8> = integer_part
        .bytes()
        .chain(fraction_part.bytes())
        .filter(u8::is_ascii_digit)
        .collect();
    if digits.iter().all(|digit| *digit == b'0') {
        return Some("0".to_owned());
    }
    // 值 = digits（去小数点的数字串）× 10^(exponent - 小数位数)。
    let mut scale = exponent - i32::try_from(fraction_part.len()).ok()?;
    while matches!(digits.last(), Some(b'0')) {
        digits.pop();
        scale += 1;
    }
    let length = i32::try_from(digits.len()).ok()?;
    let mut plain = String::new();
    if negative {
        plain.push('-');
    }
    if scale >= 0 {
        plain.push_str(str::from_utf8(&digits).ok()?);
        for _ in 0..scale {
            plain.push('0');
        }
    } else {
        let point = length + scale;
        if point > 0 {
            let (integer, fraction) = digits.split_at(point as usize);
            plain.push_str(str::from_utf8(integer).ok()?);
            plain.push('.');
            plain.push_str(str::from_utf8(fraction).ok()?);
        } else {
            plain.push_str("0.");
            for _ in 0..(-point) {
                plain.push('0');
            }
            plain.push_str(str::from_utf8(&digits).ok()?);
        }
    }
    Some(plain)
}

/// 判定文本是否含 ASCII 数字且不含 Java 正则 `.` 的行终止符。
///
/// 对齐源 `trimmed.matches(".*\\d.*")`：`.*` 不跨 `\n`/`\r`/`\u0085`/`\u2028`/`\u2029`，
/// 因此多行文本即使算术字符集通过也不进入 exp4j，而回退顶层 `+` 拼接。
///
/// 形参 `text`：已按 Java `String.trim` 去首尾空白的文本。
fn has_digit_on_single_line(text: &str) -> bool {
    let mut has_digit = false;
    for ch in text.chars() {
        if matches!(ch, '\n' | '\r' | '\u{0085}' | '\u{2028}' | '\u{2029}') {
            return false;
        }
        if ch.is_ascii_digit() {
            has_digit = true;
        }
    }
    has_digit
}

/// 对单个公式求值（不处理空公式语义）。
///
/// 纯算术且含数字时走 exp4j 兼容求值；求值失败或非纯算术时按顶层 `+` 拼接。
///
/// 形参 `formula`：公式原文（空串得到空串）；
/// 形参 `row`：当前行数据。
pub fn evaluate_formula(formula: &str, row: &Map<String, Value>) -> String {
    let substituted = substitute(formula, row);
    let trimmed = java_trim(&substituted);
    let pure_arithmetic =
        trimmed.chars().all(is_arithmetic_char) && has_digit_on_single_line(trimmed);
    if pure_arithmetic && let Some(text) = evaluate_expression(trimmed).and_then(format_arithmetic)
    {
        return text;
    }
    concatenate(&substituted)
}

/// 计算字段求值：空公式取行内同名字段值，否则按公式求值。
///
/// `formula` 为 `None` 或 Java 空白（含全角空白）时，返回行内与字段 `id` 同名的值
/// （缺失为空串）；这与任务约定一致，避免未填公式的脏数据在预览中整列空白。
///
/// 形参 `field`：计算字段（`id` 为引用名，`formula` 为公式）；
/// 形参 `row`：当前行数据。
pub fn evaluate_field(field: &PanelField, row: &Map<String, Value>) -> String {
    match field.formula.as_deref() {
        Some(formula) if !java_is_blank(formula) => evaluate_formula(formula, row),
        _ => field
            .id
            .as_deref()
            .map(|id| string_value(row, id))
            .unwrap_or_default(),
    }
}

/// 对数据集每行按声明顺序求计算字段（后一个可引用前一个结果）。
///
/// 与源一致：外层按字段声明顺序、内层按行写回；`id` 缺失的计算字段跳过，
/// 空串 `id` 仍写回（保持源 `row.put("", ...)` 语义）。
///
/// 形参 `calc_fields`：计算字段列表（按声明顺序）；
/// 形参 `rows`：数据行（原地写回）。
pub fn apply_calc_fields(calc_fields: &[PanelField], rows: &mut [Map<String, Value>]) {
    for calc in calc_fields {
        let Some(id) = calc.id.as_deref() else {
            continue;
        };
        for row in rows.iter_mut() {
            let value = evaluate_field(calc, row);
            row.insert(id.to_owned(), Value::String(value));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::slice;

    use ol_core::print::model::PanelField;
    use serde_json::{Map, Value, json};

    use super::{apply_calc_fields, evaluate_field, evaluate_formula, format_arithmetic};

    /// 构造计算字段。
    ///
    /// 形参 `id`：字段标识；
    /// 形参 `formula`：公式（None 表示未填）。
    fn calc_field(id: &str, formula: Option<&str>) -> PanelField {
        PanelField {
            id: Some(id.to_owned()),
            formula: formula.map(str::to_owned),
            ..PanelField::default()
        }
    }

    /// 构建行数据。
    ///
    /// 形参 `entries`：键值对。
    fn row(entries: &[(&str, Value)]) -> Map<String, Value> {
        entries
            .iter()
            .map(|(key, value)| ((*key).to_owned(), value.clone()))
            .collect()
    }

    #[test]
    fn should_evaluate_arithmetic_when_formula_is_pure_math() {
        let data = row(&[("qty", json!(3)), ("price", json!(2.5))]);
        assert_eq!(evaluate_formula("$P{qty} * $P{price} + 1", &data), "8.5");
    }

    #[test]
    fn should_concatenate_strings_when_formula_has_text() {
        let data = row(&[("code", json!("A1")), ("name", json!("电感"))]);
        assert_eq!(
            evaluate_formula("$P{code} + '-' + $P{name}", &data),
            "A1-电感"
        );
    }

    #[test]
    fn should_evaluate_calc_fields_in_declaration_order_when_apply() {
        let mut data = row(&[("qty", json!(4))]);
        let fields = [
            calc_field("double_qty", Some("$P{qty} * 2")),
            calc_field("plus_one", Some("$P{double_qty} + 1")),
        ];
        apply_calc_fields(&fields, slice::from_mut(&mut data));
        assert_eq!(data.get("double_qty"), Some(&Value::String("8".to_owned())));
        assert_eq!(data.get("plus_one"), Some(&Value::String("9".to_owned())));
    }

    #[test]
    fn should_evaluate_constant_arithmetic_when_formula_has_no_variable() {
        let empty = Map::new();
        assert_eq!(evaluate_formula("1 + 2 * 3", &empty), "7");
        assert_eq!(evaluate_formula("10 / 4", &empty), "2.5");
        assert_eq!(evaluate_formula("(1 + 2) * 3", &empty), "9");
        assert_eq!(evaluate_formula("-3 + 10", &empty), "7");
        assert_eq!(
            evaluate_formula("100000000000000000000 * 10", &empty),
            "1000000000000000000000"
        );
    }

    #[test]
    fn should_fall_back_to_concatenation_when_arithmetic_has_line_break() {
        // 源 `.*\d.*` 的 `.` 不跨 Java 行终止符：多行算术不走 exp4j，按顶层 + 拼接。
        let empty = Map::new();
        assert_eq!(evaluate_formula("1 +\n2", &empty), "12");
        assert_eq!(evaluate_formula("1 +\r2", &empty), "12");
        assert_eq!(evaluate_formula("1 +\r\n2", &empty), "12");
        // 非 ASCII 行终止符不在源 String.trim 的去除范围内，拼接结果保留原字符。
        assert_eq!(evaluate_formula("1 +\u{0085}2", &empty), "1\u{0085}2");
        assert_eq!(evaluate_formula("1 +\u{2028}2", &empty), "1\u{2028}2");
        assert_eq!(evaluate_formula("1 +\u{2029}2", &empty), "1\u{2029}2");
        // 垂直制表符不是 Java 行终止符，仍可进入 exp4j（空白分隔）。
        assert_eq!(evaluate_formula("1 +\u{000B}2", &empty), "3");
        // 首尾换行被 Java trim 去除，仍是单行算术。
        assert_eq!(evaluate_formula("\n1 + 2\n", &empty), "3");
    }

    #[test]
    fn should_return_empty_when_formula_empty_or_variable_missing() {
        let empty = Map::new();
        assert_eq!(evaluate_formula("", &empty), "");
        assert_eq!(evaluate_formula("$P{missing}", &empty), "");
        assert_eq!(evaluate_field(&calc_field("x", None), &empty), "");
        // 空公式取同名字段值；行内没有该字段时同样为空串。
        assert_eq!(evaluate_field(&calc_field("x", Some("   ")), &empty), "");
    }

    #[test]
    fn should_keep_plus_inside_quotes_when_concatenate() {
        let data = row(&[("code", json!("B"))]);
        assert_eq!(evaluate_formula("$P{code} + 'A+B'", &data), "BA+B");
        assert_eq!(evaluate_formula("$P{code} + \"A+B\"", &data), "BA+B");
        assert_eq!(evaluate_formula("'x+y' + $P{code}", &data), "x+yB");
    }

    #[test]
    fn should_ignore_null_and_empty_calc_inputs_when_apply() {
        let mut rows = vec![row(&[("qty", json!(1))])];
        apply_calc_fields(&[], &mut rows);
        assert_eq!(rows.len(), 1);
        // id 缺失（None）的计算字段跳过；空串 id 仍写回（源 row.put("", ...) 语义）。
        apply_calc_fields(&[calc_field("", None), PanelField::default()], &mut rows);
        assert_eq!(rows[0].get(""), Some(&Value::String(String::new())));
    }

    #[test]
    fn should_fall_back_to_concatenation_when_arithmetic_fails() {
        let data = row(&[("a", json!("("))]);
        assert_eq!(evaluate_formula("$P{a}", &data), "(");
        assert_eq!(evaluate_formula("1 / 0", &Map::new()), "1 / 0");
        // 纯算术语法不成立时回退拼接：尾部片段按源 trim 后只剩 "1"。
        assert_eq!(evaluate_formula("1 + ", &Map::new()), "1");
    }

    #[test]
    fn should_match_uppercase_row_keys_case_insensitively() {
        let data = row(&[("QTY", json!(4))]);
        assert_eq!(evaluate_formula("$P{qty} * 2", &data), "8");
        // 精确匹配优先于大小写回退。
        let data = row(&[("qty", json!(2)), ("QTY", json!(4))]);
        assert_eq!(evaluate_formula("$P{qty} * 2", &data), "4");
    }

    #[test]
    fn should_return_row_value_when_formula_is_blank() {
        let data = row(&[("code", json!("A1")), ("QTY", json!(4))]);
        assert_eq!(evaluate_field(&calc_field("code", None), &data), "A1");
        assert_eq!(evaluate_field(&calc_field("qty", Some(" ")), &data), "4");
    }

    #[test]
    fn should_format_arithmetic_like_java_bigdecimal() {
        // 向量由 JDK `BigDecimal.valueOf(v).stripTrailingZeros().toPlainString()` 实测。
        for (value, expected) in [
            (8.5, "8.5"),
            (7.0, "7"),
            (2.5, "2.5"),
            (0.1 + 0.2, "0.30000000000000004"),
            (1e20, "100000000000000000000"),
            (1e-7, "0.0000001"),
            (0.0, "0"),
            (-0.0, "0"),
            (100.0, "100"),
            (1e-10, "0.0000000001"),
            (1.2345678901234568e17, "123456789012345680"),
        ] {
            assert_eq!(
                format_arithmetic(value).as_deref(),
                Some(expected),
                "{value}"
            );
        }
        assert_eq!(format_arithmetic(f64::INFINITY), None);
        assert_eq!(format_arithmetic(f64::NAN), None);
    }

    #[test]
    fn should_substitute_all_placeholders_and_keep_unclosed_literals() {
        let data = row(&[("a", json!("1")), ("b", json!("2"))]);
        assert_eq!(evaluate_formula("$P{a}+$P{b}", &data), "3");
        assert_eq!(evaluate_formula("$P{a}$P{a}", &data), "11");
        assert_eq!(evaluate_formula("$P{}", &data), "$P{}");
        assert_eq!(evaluate_formula("$P{a", &data), "$P{a");
    }

    #[test]
    fn should_stringify_boolean_and_nested_values_like_java() {
        let data = row(&[
            ("flag", json!(true)),
            ("obj", json!({"a": 1})),
            ("arr", json!([1, 2])),
            ("nil", Value::Null),
        ]);
        assert_eq!(evaluate_formula("$P{flag}", &data), "true");
        assert_eq!(evaluate_formula("$P{obj}", &data), "{\"a\":1}");
        assert_eq!(evaluate_formula("$P{arr}", &data), "[1,2]");
        assert_eq!(evaluate_formula("$P{nil}", &data), "");
    }

    #[test]
    fn should_skip_calc_field_without_id_but_accept_blank_id() {
        let mut data = row(&[("qty", json!(2))]);
        apply_calc_fields(
            &[
                calc_field("blank", Some("$P{qty}")),
                calc_field("", Some("$P{qty}")),
            ],
            slice::from_mut(&mut data),
        );
        assert_eq!(data.get("blank"), Some(&Value::String("2".to_owned())));
        assert_eq!(data.get(""), Some(&Value::String("2".to_owned())));
    }
}
