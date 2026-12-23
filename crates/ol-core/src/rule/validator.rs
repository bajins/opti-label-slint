//! 规则表达式校验器（识别提取规则、替换规则、二维码提取规则）。
//!
//! 核心逻辑：对齐 Java `RuleExpressionValidator` 的校验语义——匹配规则必填且可编译；
//! 识别提取规则检查 `$n`/`$组名` 引用不超出主规则捕获组与命名组（`$$` 为字面转义豁免）；
//! 替换规则限制 `@date:` 日期指令最多一条；二维码提取规则按 `=>` 分三形态校验各段正则
//! 与引用边界。所有校验返回 `None` 表示合法，`Some` 为给用户的错误文案。
//! 设计意图：纯函数、无内部状态，跨字段分组数实时读取主规则，错误文案逐字对齐源项目。

use std::collections::BTreeSet;

use crate::javacompat::regex::JavaRegex;
use crate::javacompat::str::{java_is_blank, java_trim, split_java_lines};
use crate::rule::escape::DATE_DIRECTIVE_PREFIX;

/// 校验匹配规则：必填且必须为合法正则。
///
/// 形参 `pattern`：匹配规则原文（可空）。
pub fn validate_pattern(pattern: Option<&str>) -> Option<String> {
    let Some(pattern) = pattern else {
        return Some("匹配规则不能为空".to_string());
    };
    if java_is_blank(pattern) {
        return Some("匹配规则不能为空".to_string());
    }
    JavaRegex::compile_error_description(pattern).map(|desc| format!("匹配规则正则非法: {desc}"))
}

/// 校验识别提取规则：可空；非空时检查 `$n`/`$组名` 引用是否超出主规则捕获组。
///
/// 主规则为空或非法时跳过越界检查（该错误由匹配规则字段自身报出，避免双字段重复标红）。
///
/// 形参 `text`：识别提取规则原文（可空）。
/// 形参 `master_rule`：主表识别匹配规则原文（引用分组数的判定来源，可空）。
pub fn validate_ocr_expression(text: Option<&str>, master_rule: Option<&str>) -> Option<String> {
    let text = text?;
    if java_is_blank(text) {
        return None;
    }
    compiled_group_count(master_rule)?;
    check_ref_bounds(text, master_rule, "识别提取规则")
}

/// 校验替换规则：可空；`@date:` 日期指令行最多一条。
///
/// 普通替换行不设条数限制；行 trim 后以 `@date:` 开头才计入指令，
/// 行中出现 `@date:` 字样但不在行首的视为普通替换行。
///
/// 形参 `escape`：替换规则原文（可空）。
pub fn validate_escape(escape: Option<&str>) -> Option<String> {
    let escape = escape?;
    if java_is_blank(escape) {
        return None;
    }
    let date_directives = split_java_lines(escape)
        .into_iter()
        .filter(|line| java_trim(line).starts_with(DATE_DIRECTIVE_PREFIX))
        .count();
    if date_directives > 1 {
        return Some("替换规则的 @date: 日期指令最多只能有一条".to_string());
    }
    None
}

/// 校验二维码提取规则：可空；非空时单行 + 三形态语法校验。
///
/// 按 `=>` 以首个/末个出现位置分段：无 `=>` 时整段引用主表分组；单个 `=>` 时左段为正则、
/// 右段引用左段分组；双及以上 `=>` 时左段引用主表、中间段为正则、右段引用中间段分组。
///
/// 形参 `qrcode`：二维码提取规则原文（可空）。
/// 形参 `master_rule`：主表「二维码匹配规则」原文（可空）。
pub fn validate_qrcode(qrcode: Option<&str>, master_rule: Option<&str>) -> Option<String> {
    let qrcode = qrcode?;
    if java_is_blank(qrcode) {
        return None;
    }
    // 多行不支持：规则以单行书写为约定（对齐运行时告警语义）。
    if qrcode.contains('\n') || qrcode.contains('\r') {
        return Some("二维码提取规则仅支持单行".to_string());
    }
    let expr = java_trim(qrcode);
    let Some(first) = expr.find("=>") else {
        // 形态一：整段引用主表匹配规则分组。
        if let Some(err) = master_rule_error(master_rule) {
            return Some(err);
        }
        return check_ref_bounds(expr, master_rule, "二维码提取规则");
    };
    let last = expr.rfind("=>").unwrap_or(first);
    if first == last {
        // 形态二：左段为正则，右段组合左段分组。
        let left = &expr[..first];
        if compiled_group_count(Some(left)).is_none() {
            return Some(format!(
                "二维码提取规则左段正则非法: {}",
                compile_error(left)
            ));
        }
        return check_ref_bounds(&expr[last + 2..], Some(left), "二维码提取规则右段");
    }
    // 形态三：左段引用主表分组得中间值，中间段为正则，右段组合中间段分组。
    let left_ref = &expr[..first];
    let middle = &expr[first + 2..last];
    let right = &expr[last + 2..];
    if let Some(err) = master_rule_error(master_rule) {
        return Some(err);
    }
    if let Some(err) = check_ref_bounds(left_ref, master_rule, "二维码提取规则左段") {
        return Some(err);
    }
    if compiled_group_count(Some(middle)).is_none() {
        return Some(format!(
            "二维码提取规则中间段正则非法: {}",
            compile_error(middle)
        ));
    }
    check_ref_bounds(right, Some(middle), "二维码提取规则右段")
}

/// 从正则中提取命名组名集合；空或非法 pattern 返回空集合。
///
/// 形参 `pattern`：正则原文（可空）。
pub fn extract_named_groups(pattern: Option<&str>) -> BTreeSet<String> {
    let Some(pattern) = pattern else {
        return BTreeSet::new();
    };
    if java_is_blank(pattern) {
        return BTreeSet::new();
    }
    JavaRegex::compile(pattern)
        .map(|re| re.named_group_names().into_iter().collect())
        .unwrap_or_default()
}

/// 校验引用主表分组的形态是否可用：主表必须已配置且为合法正则。
///
/// 形参 `master_rule`：主表匹配规则原文（可空）。
fn master_rule_error(master_rule: Option<&str>) -> Option<String> {
    let Some(rule) = master_rule else {
        return Some("该语法引用主表分组,需先在「基本信息」配置二维码匹配规则".to_string());
    };
    if java_is_blank(rule) {
        return Some("该语法引用主表分组,需先在「基本信息」配置二维码匹配规则".to_string());
    }
    if compiled_group_count(Some(rule)).is_none() {
        return Some(format!(
            "主表「二维码匹配规则」正则非法: {}",
            compile_error(rule)
        ));
    }
    None
}

/// 检查表达式中的 `$n`/`$组名` 引用是否合法。
///
/// token 扫描等价于正则 `\$\$|\$(?:(\d+)|([A-Za-z][A-Za-z0-9]*))`：`$$` 为字面转义豁免；
/// `$n` 引用组号须不大于捕获组数（`$0` 为整段命中始终合法）；`$组名` 须存在于命名组。
///
/// 形参 `expression`：待检查表达式。
/// 形参 `pattern`：引用分组来源的正则（可空/非法时数字按越界、命名按不存在处理）。
/// 形参 `field_label`：字段标签（错误文案定位用）。
fn check_ref_bounds(expression: &str, pattern: Option<&str>, field_label: &str) -> Option<String> {
    let groups = compiled_group_count(pattern);
    let named = extract_named_groups(pattern);
    let bytes = expression.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'$' {
            // 非 `$` 字符按码点推进，避免在多字节字符中间切片。
            i += expression[i..].chars().next().map_or(1, char::len_utf8);
            continue;
        }
        let after = &bytes[i + 1..];
        match after.first() {
            // `$$` 字面转义：输出字面 `$`，不作为组引用，跳过校验。
            Some(b'$') => i += 2,
            Some(byte) if byte.is_ascii_digit() => {
                let len = after.iter().take_while(|b| b.is_ascii_digit()).count();
                let digits = &expression[i + 1..i + 1 + len];
                let valid = digits
                    .parse::<usize>()
                    .ok()
                    .zip(groups)
                    .is_some_and(|(idx, count)| idx <= count);
                if !valid {
                    // 超长数字截断展示（前 8 位加省略号），保证文案可读。
                    let display = if digits.len() > 8 {
                        format!("{}...", &digits[..8])
                    } else {
                        digits.to_string()
                    };
                    let total = groups.map_or(-1i64, |count| count as i64);
                    return Some(format!(
                        "{field_label}引用 ${display} 超出对应正则捕获组数(共 {total} 组,$0=整段命中)"
                    ));
                }
                i += 1 + len;
            }
            Some(byte) if byte.is_ascii_alphabetic() => {
                let len = after
                    .iter()
                    .take_while(|b| b.is_ascii_alphanumeric())
                    .count();
                let name = &expression[i + 1..i + 1 + len];
                if !named.contains(name) {
                    return Some(format!("{field_label}引用 ${name} 超出现有捕获组/命名组"));
                }
                i += 1 + len;
            }
            // 未构成引用 token 的 `$` 原样跳过。
            _ => i += 1,
        }
    }
    None
}

/// 编译正则并返回捕获组数；空或非法返回 `None`。
///
/// 形参 `pattern`：正则原文（可空）。
fn compiled_group_count(pattern: Option<&str>) -> Option<usize> {
    let pattern = pattern?;
    if java_is_blank(pattern) {
        return None;
    }
    JavaRegex::compile(pattern)
        .ok()
        .map(|re| re.capture_count())
}

/// 返回正则编译错误描述；调用方已判定非法时返回兜底通用文案。
///
/// 形参 `pattern`：已判定非法的正则原文。
fn compile_error(pattern: &str) -> String {
    JavaRegex::compile_error_description(pattern).unwrap_or_else(|| "语法错误".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error_of(result: Option<String>) -> String {
        result.expect("应返回错误文案")
    }

    #[test]
    fn should_validate_patterns_and_group_references() {
        // 匹配规则:必填 + 可编译。
        assert_eq!(validate_pattern(None), Some("匹配规则不能为空".to_string()));
        assert_eq!(
            validate_pattern(Some("")),
            Some("匹配规则不能为空".to_string())
        );
        assert_eq!(
            validate_pattern(Some("   ")),
            Some("匹配规则不能为空".to_string())
        );
        assert_eq!(
            validate_pattern(Some("\u{3000}\t")),
            Some("匹配规则不能为空".to_string())
        );
        let err = error_of(validate_pattern(Some(r"PN[:：]\s*(\S+")));
        assert!(err.starts_with("匹配规则正则非法: "), "unexpected: {err}");
        assert!(err.len() > "匹配规则正则非法: ".len());
        assert_eq!(validate_pattern(Some(r"PN[:：]\s*(\S+)")), None);
        assert_eq!(validate_pattern(Some("LOT[0-9]+")), None);

        // 识别提取规则:留空通过。
        assert_eq!(validate_ocr_expression(None, Some(r"PN:(\S+)")), None);
        assert_eq!(validate_ocr_expression(Some(""), Some(r"PN:(\S+)")), None);
        assert_eq!(validate_ocr_expression(Some("  "), Some(r"PN:(\S+)")), None);

        // 组号在捕获组范围内通过。
        assert_eq!(
            validate_ocr_expression(Some("$1$2"), Some(r"PN:(\S+)-(\d+)")),
            None
        );
        assert_eq!(
            validate_ocr_expression(Some("$0"), Some(r"PN:(\S+)-(\d+)")),
            None
        );
        assert_eq!(
            validate_ocr_expression(Some("PN:$1"), Some(r"PN:(\S+)-(\d+)")),
            None
        );

        // 组号越界:精确文案;无捕获组时仅 $0 合法。
        assert_eq!(
            validate_ocr_expression(Some("$1-$3"), Some(r"PN:(\S+)-(\d+)")),
            Some("识别提取规则引用 $3 超出对应正则捕获组数(共 2 组,$0=整段命中)".to_string())
        );
        assert_eq!(validate_ocr_expression(Some("$0"), Some("LOT[0-9]+")), None);
        assert_eq!(
            validate_ocr_expression(Some("$1"), Some("LOT[0-9]+")),
            Some("识别提取规则引用 $1 超出对应正则捕获组数(共 0 组,$0=整段命中)".to_string())
        );

        // 主规则为空/非法时跳过越界检查。
        assert_eq!(validate_ocr_expression(Some("$9"), Some("(unclosed")), None);
        assert_eq!(validate_ocr_expression(Some("$9"), Some("  ")), None);
        assert_eq!(validate_ocr_expression(Some("$9"), None), None);

        // 命名组引用存在性。
        assert_eq!(
            validate_ocr_expression(Some("$code"), Some(r"PN:(?<code>\S+)")),
            None
        );
        assert_eq!(
            validate_ocr_expression(Some("$code$0"), Some(r"PN:(?<code>\S+)")),
            None
        );
        assert_eq!(
            validate_ocr_expression(Some("$A$"), Some(r"PN:(\S+)")),
            Some("识别提取规则引用 $A 超出现有捕获组/命名组".to_string())
        );
        assert_eq!(
            validate_ocr_expression(Some("$bad"), Some(r"PN:(?<code>\S+)")),
            Some("识别提取规则引用 $bad 超出现有捕获组/命名组".to_string())
        );

        // 超长数字组号:溢出按越界报错,展示截断为前 8 位加省略号。
        assert_eq!(
            validate_ocr_expression(Some("$99999999999999"), Some(r"PN:(\S+)")),
            Some(
                "识别提取规则引用 $99999999... 超出对应正则捕获组数(共 1 组,$0=整段命中)"
                    .to_string()
            )
        );
        assert_eq!(
            validate_ocr_expression(Some("$99999999999999999999"), Some(r"PN:(\S+)")),
            Some(
                "识别提取规则引用 $99999999... 超出对应正则捕获组数(共 1 组,$0=整段命中)"
                    .to_string()
            )
        );

        // $$ 字面转义豁免;$ 后孤立数字/其它字符按 token 规则处理。
        assert_eq!(validate_ocr_expression(Some("$$"), Some(r"PN:(\S+)")), None);
        assert_eq!(
            validate_ocr_expression(Some("$$$1"), Some(r"PN:(\S+)")),
            None
        );
        assert_eq!(validate_qrcode(Some("$$$1"), Some(r"PN:(\S+)")), None);
        assert_eq!(
            validate_ocr_expression(Some("$$$5"), Some(r"PN:(\S+)")),
            Some("识别提取规则引用 $5 超出对应正则捕获组数(共 1 组,$0=整段命中)".to_string())
        );
        assert_eq!(
            validate_qrcode(Some("$$$5"), Some(r"PN:(\S+)")),
            Some("二维码提取规则引用 $5 超出对应正则捕获组数(共 1 组,$0=整段命中)".to_string())
        );
        // 非 ASCII 字母与孤立 $ 不构成引用 token。
        assert_eq!(
            validate_ocr_expression(Some("$ 价格 $中文 $"), Some(r"PN:(\S+)")),
            None
        );
    }

    #[test]
    fn should_validate_escape_date_directive_limit() {
        assert_eq!(validate_escape(None), None);
        assert_eq!(validate_escape(Some("")), None);
        assert_eq!(validate_escape(Some("  ")), None);
        assert_eq!(validate_escape(Some("O=>0\n\\s=>")), None);
        assert_eq!(validate_escape(Some("O=>0\n@date:yyyy-MM-dd")), None);
        assert_eq!(validate_escape(Some("  @date:epoch=>yyyy-MM-dd  ")), None);
        assert_eq!(
            validate_escape(Some(
                "O=>0\n@date:yyyy/M/d=>yyyy-M-d\n@date:epoch=>yyyy-MM-dd"
            )),
            Some("替换规则的 @date: 日期指令最多只能有一条".to_string())
        );
        // 行中含 @date: 但不是行首:普通替换行,不计数。
        assert_eq!(validate_escape(Some("x@date:=>\n@date:yyyy-MM-dd")), None);
        // Unicode 行分隔符同样作为分行符。
        assert_eq!(
            validate_escape(Some("@date:yyyy-MM-dd\u{2028}@date:yyyy/MM/dd")),
            Some("替换规则的 @date: 日期指令最多只能有一条".to_string())
        );
        assert_eq!(
            validate_escape(Some("@date:yyyy-MM-dd\r\n@date:yyyy/MM/dd")),
            Some("替换规则的 @date: 日期指令最多只能有一条".to_string())
        );
    }

    #[test]
    fn should_validate_qrcode_three_forms() {
        // 空值与多行。
        assert_eq!(validate_qrcode(None, Some(r"PN:(\S+)")), None);
        assert_eq!(validate_qrcode(Some(""), Some(r"PN:(\S+)")), None);
        assert_eq!(validate_qrcode(Some("  "), None), None);
        assert_eq!(
            validate_qrcode(Some("$1\n$2"), Some(r"PN:(\S+)(\d+)")),
            Some("二维码提取规则仅支持单行".to_string())
        );
        assert_eq!(
            validate_qrcode(Some("$1\r$2"), Some(r"PN:(\S+)(\d+)")),
            Some("二维码提取规则仅支持单行".to_string())
        );

        // 形态一:无 =>,整段引用主表分组。
        assert_eq!(validate_qrcode(Some("$1$2"), Some(r"PN:(\S+)-(\d+)")), None);
        assert_eq!(
            validate_qrcode(Some("$1"), Some("  ")),
            Some("该语法引用主表分组,需先在「基本信息」配置二维码匹配规则".to_string())
        );
        assert_eq!(
            validate_qrcode(Some("$1"), None),
            Some("该语法引用主表分组,需先在「基本信息」配置二维码匹配规则".to_string())
        );
        let err = error_of(validate_qrcode(Some("$1"), Some("(unclosed")));
        assert!(
            err.starts_with("主表「二维码匹配规则」正则非法: "),
            "unexpected: {err}"
        );
        assert_eq!(
            validate_qrcode(Some("$1$3"), Some(r"PN:(\S+)-(\d+)")),
            Some("二维码提取规则引用 $3 超出对应正则捕获组数(共 2 组,$0=整段命中)".to_string())
        );

        // 形态二:单 =>,左段自带正则,右段引用左段分组。
        assert_eq!(
            validate_qrcode(Some(r"SN:(\S+)=>$1"), Some(r"PN:(\S+)")),
            None
        );
        assert_eq!(validate_qrcode(Some(r"SN:(\S+)=>$1"), None), None);
        let err = error_of(validate_qrcode(Some(r"SN:(\S+=>"), None));
        assert!(
            err.starts_with("二维码提取规则左段正则非法: "),
            "unexpected: {err}"
        );
        assert_eq!(
            validate_qrcode(Some(r"SN:(\S+)=>$1$2"), None),
            Some("二维码提取规则右段引用 $2 超出对应正则捕获组数(共 1 组,$0=整段命中)".to_string())
        );
        assert_eq!(validate_qrcode(Some(r"SN:(?<sn>\S+)=>$sn$1"), None), None);
        assert_eq!(
            validate_qrcode(Some(r"SN:(\S+)=>$A$1"), None),
            Some("二维码提取规则右段引用 $A 超出现有捕获组/命名组".to_string())
        );

        // 形态三:双 =>,左段引用主表,中间段自带正则,右段引用中间段。
        assert_eq!(
            validate_qrcode(Some(r"$1=>LOT(\d+)=>$1"), Some(r"PN:(\S+)")),
            None
        );
        assert_eq!(
            validate_qrcode(Some(r"$1=>LOT(\d+)=>$1"), None),
            Some("该语法引用主表分组,需先在「基本信息」配置二维码匹配规则".to_string())
        );
        let err = error_of(validate_qrcode(Some(r"$1=>LOT(\d+=>$1"), Some(r"PN:(\S+)")));
        assert!(
            err.starts_with("二维码提取规则中间段正则非法: "),
            "unexpected: {err}"
        );
        assert_eq!(
            validate_qrcode(Some(r"$1$2=>LOT(\d+)=>$1"), Some(r"PN:(\S+)")),
            Some("二维码提取规则左段引用 $2 超出对应正则捕获组数(共 1 组,$0=整段命中)".to_string())
        );
        assert_eq!(
            validate_qrcode(Some(r"$1=>LOT(\d+)=>$1$2"), Some(r"PN:(\S+)")),
            Some("二维码提取规则右段引用 $2 超出对应正则捕获组数(共 1 组,$0=整段命中)".to_string())
        );
        // 前后空白先 trim 再分段。
        assert_eq!(validate_qrcode(Some(r"  SN:(\S+)=>$1  "), None), None);
    }

    #[test]
    fn should_extract_named_groups() {
        assert_eq!(
            extract_named_groups(Some(r"PN:(?<code>\S+)-(?<num>\d+)")),
            BTreeSet::from(["code".to_string(), "num".to_string()])
        );
        assert!(extract_named_groups(Some(r"PN:(\S+)")).is_empty());
        assert!(extract_named_groups(Some("(unclosed")).is_empty());
        assert!(extract_named_groups(Some("   ")).is_empty());
        assert!(extract_named_groups(None).is_empty());
    }
}
