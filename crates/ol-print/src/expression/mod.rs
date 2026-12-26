//! JS 表达式求值。
//!
//! 复刻源项目 `JsExpressionEvaluator`：扫描文本中全部 `[`/`]` 并按出现顺序配对，`substr(...)`
//! 片段做 1 基、右端含的子串截取，其余片段交给 exp4j 兼容求值器（见 `parser`/`eval`）；
//! 含变量、语法非法或除零时保留原文（含方括号）。整数结果按 Java `(long)` 饱和转换输出，
//! 其余按 Java `Double.toString` 排版。
//!
//! 设计要点：全部索引按 UTF-16 码元操作以对齐 Java `String.charAt`/`substring`；替换顺序与
//! 新旧清单错位行为逐行复刻源实现；任何异常输入只降级不 panic。与源实现的残差
//! （`substr` 结构异常、深度上限、超越函数末位等）登记于 parity P-106。

mod eval;
mod parser;

use ol_core::javacompat::floatdec::java_double_to_string;
use ol_core::javacompat::str::Utf16Str;
use tracing::warn;

/// 处理文本中的全部 `[表达式]` 片段。
///
/// 形参 `input`：待处理的文本。
///
/// 返回替换后的文本；无法求值的片段按源行为原样保留。
pub fn transform_str(input: &str) -> String {
    let view = Utf16Str::from_str(input);
    let mut left_indexes = Vec::new();
    let mut right_indexes = Vec::new();
    for (index, unit) in view.units().iter().enumerate() {
        if *unit == u16::from(b'[') {
            left_indexes.push(index);
        } else if *unit == u16::from(b']') {
            right_indexes.push(index);
        }
    }
    let mut replace_old = Vec::new();
    let mut replace_new = Vec::new();
    // 源按左右索引序列的较小长度顺序配对，左括号必须位于右括号之前。
    for pair in 0..left_indexes.len().min(right_indexes.len()) {
        let left = left_indexes[pair];
        let right = right_indexes[pair];
        if left + 1 > right {
            continue;
        }
        let expression = view.slice(left + 1, right);
        if expression.contains("substr") {
            // 源在 try 之外剥壳，结构非法会抛异常中止整次转换；库层不 panic，保留原文。
            if replacement_for_substr(&expression, &mut replace_old, &mut replace_new) {
                return input.to_owned();
            }
        } else {
            replace_old.push(format!("[{expression}]"));
            replace_new.push(evaluate_or_keep(&expression));
        }
    }
    // 源以新清单长度循环并读取同下标的旧串：substr 跳过条目会造成新旧错位，此处保持一致。
    let mut result = input.to_owned();
    for (old, new) in replace_old.iter().zip(replace_new.iter()) {
        result = result.replace(old, new);
    }
    result
}

/// 处理单个 `substr` 片段，登记可替换的新旧文本。
///
/// 形参 `expression`：方括号内的原文（不含首尾方括号）；
/// 形参 `replace_old`：源文本替换清单（无论后续是否成功都先登记）；
/// 形参 `replace_new`：替换结果清单（仅成功截取时登记）。
///
/// 返回 `true` 表示源实现会在剥壳阶段抛异常（去掉 `substr` 后长度不足 2），
/// 调用方据此保留整段原文。
fn replacement_for_substr(
    expression: &str,
    replace_old: &mut Vec<String>,
    replace_new: &mut Vec<String>,
) -> bool {
    replace_old.push(format!("[{expression}]"));
    let stripped = Utf16Str::from_str(&expression.replace("substr", ""));
    // 源 `substring(1, length - 1)` 在长度小于 2 时抛越界异常（catch 之外）。
    if stripped.len() < 2 {
        warn!(expression = %expression, "子串表达式结构非法，保留原文");
        return true;
    }
    let inner = stripped.slice(1, stripped.len() - 1);
    let parts = split_java_commas(&inner);
    if parts.len() != 3 {
        return false;
    }
    let (Some(start), Some(end)) = (parse_java_int(parts[1]), parse_java_int(parts[2])) else {
        warn!(expression = %expression, "子串表达式参数非法，跳过替换");
        return false;
    };
    let content = Utf16Str::from_str(parts[0]);
    let content_length = i32::try_from(content.len()).unwrap_or(i32::MAX);
    let mut left = start.wrapping_sub(1);
    let mut right = end;
    if left < 0 {
        left = 0;
    }
    if right > content_length {
        right = content_length;
    }
    if left > right {
        left = right;
    }
    // 右端为负时源 `String.substring` 抛异常并被 catch 跳过（旧串已登记，造成清单错位）。
    if left < 0 || right < 0 {
        warn!(expression = %expression, "子串截取范围越界，跳过替换");
        return false;
    }
    replace_new.push(content.slice(left as usize, right as usize));
    false
}

/// 按 exp4j 0.4.8 语义求值纯数学表达式（供设计器计算字段复用）。
///
/// 仅做解析与求值，不处理 `[...]` 方括号或变量替换；变量与函数超出本任务用法。
/// 语法非法、嵌套过深、除零或含未赋值变量时返回 `None`（不 panic）。
///
/// 形参 `expression`：待求值的数学表达式。
pub fn evaluate_expression(expression: &str) -> Option<f64> {
    let tokens = parser::parse(expression).ok()?;
    eval::evaluate(&tokens).ok()
}

/// 求值单个数学表达式，失败时返回带方括号的原文。
///
/// 形参 `expression`：方括号内的表达式原文。
fn evaluate_or_keep(expression: &str) -> String {
    match parser::parse(expression) {
        Ok(tokens) => match eval::evaluate(&tokens) {
            Ok(value) => format_result(value),
            Err(_) => format!("[{expression}]"),
        },
        Err(parser::ParseError::TooDeep) => {
            warn!(expression = %expression, "表达式嵌套过深，保留原文");
            format!("[{expression}]")
        }
        Err(parser::ParseError::Invalid) => format!("[{expression}]"),
    }
}

/// 按 Java `JsExpressionEvaluator.formatResult` 格式化求值结果。
///
/// 形参 `value`：求值得到的双精度值。
fn format_result(value: f64) -> String {
    // Java: result == Math.floor(result) && !Double.isInfinite(result) 时取 (long) 饱和转换。
    if value == value.floor() && !value.is_infinite() {
        return (value as i64).to_string();
    }
    java_double_to_string(value)
}

/// 按 Java `String.split(",")` 的默认语义切分（尾随空串丢弃，空输入返回单个空串）。
///
/// 形参 `text`：待切分的文本。
fn split_java_commas(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return vec![text];
    }
    let mut parts: Vec<&str> = text.split(',').collect();
    while parts.last().is_some_and(|part| part.is_empty()) {
        parts.pop();
    }
    parts
}

/// 按 Java `Integer.parseInt` 的十进制语义解析整数。
///
/// 形参 `text`：待解析文本（可带一个 `+`/`-` 符号）。
///
/// 空串、非数字或超出 `i32` 范围返回 `None`（源抛 NumberFormatException 后被 catch）。
fn parse_java_int(text: &str) -> Option<i32> {
    let bytes = text.as_bytes();
    let (negative, digits) = match bytes.first()? {
        b'+' => (false, &bytes[1..]),
        b'-' => (true, &bytes[1..]),
        _ => (false, bytes),
    };
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let mut magnitude: i64 = 0;
    for digit in digits {
        magnitude = magnitude
            .checked_mul(10)?
            .checked_add(i64::from(*digit - b'0'))?;
        if magnitude > i64::from(i32::MAX) + 1 {
            return None;
        }
    }
    let signed = if negative { -magnitude } else { magnitude };
    i32::try_from(signed).ok()
}

#[cfg(test)]
mod tests {
    use super::transform_str;

    #[test]
    fn should_keep_expression_when_variable_or_invalid() {
        // 变量名保留时带方括号。
        assert_eq!(transform_str("[a+1]"), "[a+1]");
        assert_eq!(transform_str("[price*2]"), "[price*2]");
        assert_eq!(transform_str("a[b]c"), "a[b]c");
        // 源变量过滤表包含但 exp4j 不支持的名称：不声明变量，分词失败后保留。
        assert_eq!(transform_str("[max(3,7)]"), "[max(3,7)]");
        assert_eq!(transform_str("[round(2.5)]"), "[round(2.5)]");
        assert_eq!(transform_str("[atan2(1,1)]"), "[atan2(1,1)]");
        assert_eq!(transform_str("[ln(2)]"), "[ln(2)]");
        // 源正则把 sin2 整词声明为变量，最长前缀变量覆盖 exp4j 的 sin 函数。
        assert_eq!(transform_str("[sin2]"), "[sin2]");
        // 非法语法/未知运算符/空表达式。
        assert_eq!(transform_str("[1+]"), "[1+]");
        assert_eq!(transform_str("[3!]"), "[3!]");
        assert_eq!(transform_str("[1###2]"), "[1###2]");
        assert_eq!(transform_str("[]"), "[]");
        // exp4j 除零/模零抛 ArithmeticException。
        assert_eq!(transform_str("[1/0]"), "[1/0]");
        assert_eq!(transform_str("[1%0]"), "[1%0]");
        // exp4j 有 cot/log1p/expm1，但源变量表未排除它们：变量与函数重名直接降级。
        assert_eq!(transform_str("[cot(1)]"), "[cot(1)]");
        assert_eq!(transform_str("[log1p(1)]"), "[log1p(1)]");
        assert_eq!(transform_str("[expm1(1)]"), "[expm1(1)]");
    }

    #[test]
    fn should_substr_one_based_inclusive() {
        assert_eq!(transform_str("[substr(abcdef,2,4)]"), "bcd");
        assert_eq!(transform_str("[substr(abcdef,1,1)]"), "a");
        assert_eq!(transform_str("[substr(abcdef,1,6)]"), "abcdef");
        assert_eq!(transform_str("[substr(abcdef,-2,2)]"), "ab");
        assert_eq!(transform_str("[substr(abcdef,0,2)]"), "ab");
        assert_eq!(transform_str("[substr(abcdef,3,99)]"), "cdef");
        assert_eq!(transform_str("[substr(abcdef,5,3)]"), "");
        // Java int 减法回绕：Integer.MIN_VALUE - 1 变正数后被 left>right 钳制。
        assert_eq!(transform_str("[substr(abcdef,-2147483648,2)]"), "");
        assert_eq!(transform_str("[substr(abcdef,2147483647,2)]"), "");
        // 右端为负时 substring 抛异常被 catch，表达式保留。
        assert_eq!(
            transform_str("[substr(abcdef,1,-1)]"),
            "[substr(abcdef,1,-1)]"
        );
        assert_eq!(transform_str("x[substr(中文测试,2,3)]y"), "x文测y");
        // 参数不足或数字非法：源在 catch 内告警，表达式保留。
        assert_eq!(transform_str("[substr(a,1)]"), "[substr(a,1)]");
        assert_eq!(transform_str("[substr(abc,x,2)]"), "[substr(abc,x,2)]");
        // 去掉 substr 后长度不足 2：源在 try 外抛异常；Rust 按不 panic 约定保留原文（P-106）。
        assert_eq!(transform_str("[substr]"), "[substr]");
        assert_eq!(transform_str("[xsubstr]"), "[xsubstr]");
    }

    #[test]
    fn should_eval_functions_and_precedence() {
        assert_eq!(transform_str("[1+2*3]"), "7");
        assert_eq!(transform_str("[(1+2)*3]"), "9");
        assert_eq!(transform_str("[2*-3+1]"), "-5");
        // exp4j 幂右结合，一元负号优先级低于幂。
        assert_eq!(transform_str("[2^3^2]"), "512");
        assert_eq!(transform_str("[-2^2]"), "-4");
        assert_eq!(transform_str("[2--3]"), "5");
        // exp4j 默认开启隐式乘法。
        assert_eq!(transform_str("[2(3)]"), "6");
        assert_eq!(transform_str("[2pi]"), "6.283185307179586");
        // exp4j 在函数与数字之间不插隐式乘号：`sin 2` 等价 sin(2)，全角空格同样跳过。
        assert_eq!(transform_str("[sin 2]"), "0.9092974268256817");
        assert_eq!(transform_str("[sin\u{3000}2]"), "0.9092974268256817");
        assert_eq!(transform_str("[2 sin 3]"), "0.2822400161197344");
        assert_eq!(transform_str("[pow(2,3)]"), "8");
        assert_eq!(transform_str("[log10(1000)]"), "3");
        assert_eq!(transform_str("[sqrt(16)]"), "4");
        assert_eq!(transform_str("[signum(-3)]"), "-1");
        assert_eq!(transform_str("[floor(2.9)]"), "2");
        assert_eq!(transform_str("[ceil(2.1)]"), "3");
        // Java Double.toString 与 (long) 饱和转换。
        assert_eq!(transform_str("[10/3]"), "3.3333333333333335");
        assert_eq!(transform_str("[1e400]"), "Infinity");
        assert_eq!(transform_str("[sqrt(-1)]"), "NaN");
        assert_eq!(transform_str("[log(0)]"), "-Infinity");
        assert_eq!(
            transform_str("[1000000000000000000000]"),
            "9223372036854775807"
        );
        assert_eq!(transform_str("[1.5e-5]"), "1.5E-5");
        assert_eq!(transform_str("[12345678.5]"), "1.23456785E7");
        // 数字分词：末尾 e 回退为常量 e（隐式乘法），Java parseDouble 接受尾点与指数。
        assert_eq!(transform_str("[1e]"), "2.718281828459045");
        assert_eq!(transform_str("[1e+3]"), "1000");
        assert_eq!(transform_str("[5.]"), "5");
        assert_eq!(transform_str("[.5e-1]"), "0.05");
    }

    #[test]
    fn should_not_panic_on_deep_nesting() {
        // 嵌套 64 层（含）可求值。
        let accepted = format!("[{}1{}]", "(".repeat(64), ")".repeat(64));
        assert_eq!(transform_str(&accepted), "1");
        // 超过深度上限：保留原文并告警，不 panic。
        let deep = format!("[{}1{}]", "(".repeat(65), ")".repeat(65));
        assert_eq!(transform_str(&deep), deep);
    }

    #[test]
    fn should_transform_multiple_expressions_in_order() {
        assert_eq!(transform_str("[1+1]和[2+2]"), "2和4");
        assert_eq!(transform_str("[1+1]+[1+1]"), "2+2");
        assert_eq!(transform_str("编号[1+2]号"), "编号3号");
        assert_eq!(transform_str("[substr(abcdef,2,4)]x[1+1]"), "bcdx2");
        assert_eq!(transform_str("普通文本"), "普通文本");
    }

    #[test]
    fn should_keep_pairing_and_replacement_order_like_java() {
        // 源的新旧替换清单在 substr 跳过时错位：后续数学结果替换前一个旧串。
        assert_eq!(transform_str("[substr(a,1)][1+1]"), "2[1+1]");
        assert_eq!(transform_str("[substr(abcdef,2,4,6)][1+1]"), "2[1+1]");
        assert_eq!(transform_str("[substr(abcdef,1,-1)][1+1]"), "2[1+1]");
        assert_eq!(transform_str("[asubstrb][1+1]"), "2[1+1]");
        // 正常成功时不产生错位。
        assert_eq!(transform_str("[substr(abcdef,1,2)][1+1]"), "ab2");
        // 嵌套方括号按左右索引顺序配对，解析失败整体保留。
        assert_eq!(transform_str("[1+[2]]"), "[1+[2]]");
    }
}
