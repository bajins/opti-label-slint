//! 转义规则后处理（`escape_expression` 完整处理：普通替换行 + `@date:` 日期指令行）。
//!
//! 核心逻辑：`apply` 先执行全部普通替换行（`search=>replace`，`search` 为正则、`replace`
//! 遵循 Java `replaceAll` 分组引用语法），再执行 `@date:` 日期指令行（与书写位置无关）。
//! 日期指令语义：显式对（源=>目标）按行序先试，全部落空后用首条裸目标配合自动识别兜底，
//! 仍未命中则保留原值；非法行/非法正则/非法组引用逐行跳过并记警告，不中断处理。
//! 设计意图：普通替换与日期指令的行为、执行顺序与错误容错逐条对齐源项目
//! `EscapeExpressionProcessor`，日期解析全部委托 `javacompat::datetime`。

use tracing::warn;

use crate::javacompat::datetime::{
    JavaTz, auto_detect, auto_detect_patterns, compact_numeric_patterns, epoch_source_keywords,
    format_dt, parse_explicit,
};
use crate::javacompat::regex::{JavaRegex, java_replace_all};
use crate::javacompat::str::{java_is_blank, java_trim, split_java_lines};

/// 替换规则中的日期格式化指令行前缀（行 trim 后以此开头即日期指令）。
pub const DATE_DIRECTIVE_PREFIX: &str = "@date:";

/// 转义规则后处理入口：先全部普通替换行，再执行 `@date:` 日期指令行。
///
/// 形参 `value`：提取到的字段值（`None` 直接返回 `None`）。
/// 形参 `expression`：替换规则全文（可空，可混排普通替换行与 `@date:` 指令行）。
/// 形参 `target_field`：目标字段名（警告日志定位用）。
/// 形参 `tz`：epoch 换算使用的时区偏移。
pub fn apply(
    value: Option<&str>,
    expression: Option<&str>,
    target_field: &str,
    tz: JavaTz,
) -> Option<String> {
    let value = value?;
    let escaped = apply_escape(value, expression, target_field);
    Some(apply_date_format(&escaped, expression, target_field, tz))
}

/// 应用替换规则中的普通替换行（`search=>replace`）；`@date:` 行在此跳过。
///
/// 形参 `value`：命中文本。
/// 形参 `expression`：转义表达式（可空）。
/// 形参 `target_field`：目标字段名（警告日志定位用）。
fn apply_escape(value: &str, expression: Option<&str>, target_field: &str) -> String {
    let Some(expression) = expression else {
        return value.to_string();
    };
    if java_is_blank(expression) {
        return value.to_string();
    }
    let mut result = value.to_string();
    for line in split_java_lines(expression) {
        let trimmed = java_trim(line);
        if trimmed.is_empty() {
            continue;
        }
        // 日期指令行交由 apply_date_format 在全部普通替换行后最后执行。
        if trimmed.starts_with(DATE_DIRECTIVE_PREFIX) {
            continue;
        }
        let Some(sep) = trimmed.find("=>") else {
            warn!("规则 \"{target_field}\" 转义表达式行格式异常(缺少 =>): {trimmed}");
            continue;
        };
        let search = &trimmed[..sep];
        let replace = &trimmed[sep + 2..];
        let re = match JavaRegex::compile(search) {
            Ok(re) => re,
            Err(err) => {
                warn!("规则 \"{target_field}\" 转义表达式 \"{trimmed}\" 应用失败: {err}");
                continue;
            }
        };
        match java_replace_all(&re, &result, replace) {
            Ok(next) => result = next,
            Err(err) => {
                warn!("规则 \"{target_field}\" 转义表达式 \"{trimmed}\" 应用失败: {err}");
            }
        }
    }
    result
}

/// 应用替换规则中的 `@date:` 日期格式化指令。
///
/// 显式对按行序先试（源解析成功且目标格式化成功即返回）；全部落空后按自动识别解析一次并用
/// 首条裸目标格式化；仍落空保留原值并记警告。空指令体与非法目标格式逐行跳过。
///
/// 形参 `value`：普通替换后的文本。
/// 形参 `expression`：替换规则全文（仅处理其中 `@date:` 指令行，可空）。
/// 形参 `target_field`：目标字段名（警告日志定位用）。
/// 形参 `tz`：epoch 换算使用的时区偏移。
fn apply_date_format(
    value: &str,
    expression: Option<&str>,
    target_field: &str,
    tz: JavaTz,
) -> String {
    let Some(expression) = expression else {
        return value.to_string();
    };
    // 空表达式或空白值无格式化意义，直接返回原值（空白值不告警）。
    if java_is_blank(expression) || java_is_blank(value) {
        return value.to_string();
    }
    let directives: Vec<&str> = split_java_lines(expression)
        .into_iter()
        .filter_map(|line| {
            // 行 trim 后去前缀再 trim；普通替换行不参与本方法。
            let trimmed = java_trim(line);
            trimmed.strip_prefix(DATE_DIRECTIVE_PREFIX).map(java_trim)
        })
        .collect();
    if directives.is_empty() {
        return value.to_string();
    }
    // 首条裸目标：显式对全落空且自动识别成功后才消费。
    let mut first_bare_target: Option<&str> = None;
    for body in &directives {
        if body.is_empty() {
            warn!("规则 \"{target_field}\" 日期格式化指令为空,已跳过");
            continue;
        }
        let Some(sep) = body.find("=>") else {
            if first_bare_target.is_none() {
                first_bare_target = Some(body);
            }
            continue;
        };
        let source = java_trim(&body[..sep]);
        let target = java_trim(&body[sep + 2..]);
        let Some(parsed) = parse_explicit(value, source, tz) else {
            continue;
        };
        if let Some(formatted) = format_dt(parsed, target) {
            return formatted;
        }
    }
    if let Some(target) = first_bare_target
        && let Some(parsed) = auto_detect(value, tz)
        && let Some(formatted) = format_dt(parsed, target)
    {
        return formatted;
    }
    warn!("规则 \"{target_field}\" 日期格式化未命中,保留原值: {value}");
    value.to_string()
}

/// 返回「自动识别」支持的含分隔符日期模式列表（识别优先级顺序）。
pub fn supported_auto_detect_patterns() -> &'static [&'static str] {
    auto_detect_patterns()
}

/// 返回「自动识别」支持的纯数字紧凑日期模式列表（识别优先级顺序）。
pub fn supported_compact_numeric_patterns() -> &'static [&'static str] {
    compact_numeric_patterns()
}

/// 返回日期指令显式源的时间戳关键字列表（epoch=秒级 / epoch_ms=毫秒级）。
pub fn supported_epoch_source_keywords() -> &'static [&'static str] {
    epoch_source_keywords()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::javacompat::datetime::JavaTz;

    fn tz8() -> JavaTz {
        JavaTz {
            offset_seconds: 8 * 3600,
        }
    }

    fn apply_value(value: Option<&str>, expression: Option<&str>) -> Option<String> {
        apply(value, expression, "date", tz8())
    }

    #[test]
    fn should_apply_escape_lines_and_skip_bad_lines() {
        // null 值直接原样返回。
        assert_eq!(apply_value(None, Some("B=>8")), None);
        // 空表达式原值返回。
        assert_eq!(apply_value(Some("ABC"), None), Some("ABC".to_string()));
        assert_eq!(
            apply_value(Some("ABC"), Some("  ")),
            Some("ABC".to_string())
        );

        // 多行普通替换按行序串联。
        assert_eq!(
            apply_value(Some("O0I1"), Some("O=>0\nI=>1")),
            Some("0011".to_string())
        );
        // 缺 => 的行跳过,不影响其它行。
        assert_eq!(
            apply_value(Some("ABC"), Some("ABCXYZ\nB=>8")),
            Some("A8C".to_string())
        );
        // 正则非法的行跳过,不抛出。
        assert_eq!(
            apply_value(Some("ABC"), Some("[=>X")),
            Some("ABC".to_string())
        );
        // 反向引用非法(越界/未知命名)的行跳过,保留上一行输出。
        assert_eq!(
            apply_value(Some("ABC"), Some("B=>$1x\nC=>9")),
            Some("AB9".to_string())
        );
        assert_eq!(
            apply_value(Some("ABC"), Some("A=>a\n(B)=>$2\nC=>c")),
            Some("aBc".to_string())
        );
        assert_eq!(
            apply_value(Some("ABC"), Some("A=>a\nB=>$x\nC=>c")),
            Some("aBc".to_string())
        );

        // @date: 行绝不作为普通替换对执行。
        assert_eq!(
            apply_value(Some("axb"), Some("@date:x=>y")),
            Some("axb".to_string())
        );
        // @date: 行在全部普通替换行之后执行(与书写位置无关)。
        assert_eq!(
            apply_value(
                Some("2O24-O1-O5"),
                Some("@date:yyyy-MM-dd=>yyyy/MM/dd\nO=>0")
            ),
            Some("2024/01/05".to_string())
        );
        // Unicode 行分隔符与 CRLF 同样分行。
        assert_eq!(
            apply_value(Some("O0I1"), Some("O=>0\u{2028}I=>1")),
            Some("0011".to_string())
        );
        assert_eq!(
            apply_value(Some("O0I1"), Some("O=>0\r\nI=>1\u{0085}x=>")),
            Some("0011".to_string())
        );
        // 替换串中的分组引用与转义按 Java replaceAll 语义处理。
        assert_eq!(
            apply_value(Some("2024-01-05"), Some(r"(\d+)-(\d+)-(\d+)=>$3$2$1")),
            Some("05012024".to_string())
        );
        assert_eq!(
            apply_value(Some("ab"), Some(r"(a)(b)=>$2$1")),
            Some("ba".to_string())
        );
        assert_eq!(
            apply_value(Some("24"), Some(r"(\d+)=>\$1")),
            Some("$1".to_string())
        );
    }

    #[test]
    fn should_apply_date_directives_with_explicit_and_auto_detect() {
        // epoch 秒/毫秒显式源(东八区)。
        assert_eq!(
            apply_value(Some("1705283445"), Some("@date:epoch=>yyyy-M-d H:m:s")),
            Some("2024-1-15 9:50:45".to_string())
        );
        assert_eq!(
            apply_value(
                Some("1705283445000"),
                Some("@date:epoch_ms=>yyyy-M-d H:m:s")
            ),
            Some("2024-1-15 9:50:45".to_string())
        );
        // 超范围时间戳落空保留原值。
        assert_eq!(
            apply_value(Some("99999999999999999"), Some("@date:epoch=>yyyy-MM-dd")),
            Some("99999999999999999".to_string())
        );
        assert_eq!(
            apply_value(
                Some("99999999999999999999"),
                Some("@date:epoch=>yyyy-MM-dd")
            ),
            Some("99999999999999999999".to_string())
        );

        // 裸目标自动识别。
        assert_eq!(
            apply_value(Some("2024-01-15 10:30:45"), Some("@date:yyyy年M月d日")),
            Some("2024年1月15日".to_string())
        );
        assert_eq!(
            apply_value(Some("20240115"), Some("@date:yyyy-M-d")),
            Some("2024-1-15".to_string())
        );
        assert_eq!(
            apply_value(Some("ABC123"), Some("@date:yyyy-M-d")),
            Some("ABC123".to_string())
        );
        // 目标格式串非法保留原值。
        assert_eq!(
            apply_value(Some("2024-01-15"), Some("@date:yyyy-M-d=>uuuu'未闭合")),
            Some("2024-01-15".to_string())
        );
        // 裸目标 + 13 位 epoch 毫秒自动识别。
        assert_eq!(
            apply_value(Some("1705283445000"), Some("@date:yyyy-M-d H:m:s")),
            Some("2024-1-15 9:50:45".to_string())
        );
        // 中文源格式自动识别。
        assert_eq!(
            apply_value(Some("2024年1月15日"), Some("@date:yyyy-M-d")),
            Some("2024-1-15".to_string())
        );
        // 毫秒尾巴被目标格式截断。
        assert_eq!(
            apply_value(
                Some("2024-01-15 10:30:45.123"),
                Some("@date:yyyy-M-d H:m:s")
            ),
            Some("2024-1-15 10:30:45".to_string())
        );

        // 空指令体跳过;显式对按行序先试;裸目标仅取首条兜底。
        assert_eq!(
            apply_value(
                Some("2024-01-15"),
                Some("@date:\n@date:yyyy-M-d=>yyyy/MM/dd")
            ),
            Some("2024/01/15".to_string())
        );
        assert_eq!(
            apply_value(
                Some("20240105"),
                Some("@date:yyyy/MM/dd=>yyyy-MM-dd\n@date:yyyy-MM-dd")
            ),
            Some("2024-01-05".to_string())
        );
        assert_eq!(
            apply_value(
                Some("20240105"),
                Some("@date:yyyy/MM/dd\n@date:yyyy年M月d日")
            ),
            Some("2024/01/05".to_string())
        );
        // 显式:源解析成功但目标格式非法 -> 继续尝试后续显式对。
        assert_eq!(
            apply_value(
                Some("2024-01-15"),
                Some("@date:yyyy-M-d=>uuuu'未闭合\n@date:yyyy-M-d=>yyyy/MM/dd")
            ),
            Some("2024/01/15".to_string())
        );
        // 空白值不做日期解析。
        assert_eq!(
            apply_value(Some("   "), Some("@date:yyyy-M-d")),
            Some("   ".to_string())
        );
        // Unicode 行分隔符分隔 @date: 指令行。
        assert_eq!(
            apply_value(
                Some("2024-01-15"),
                Some("@date:yyyy-M-d=>yyyy/MM/dd\u{2028}O=>0")
            ),
            Some("2024/01/15".to_string())
        );
    }

    #[test]
    fn should_convert_explicit_source_formats() {
        let cases = [
            ("202608", "@date:yyyyMM=>yyyy-MM-dd", "2026-08-01"),
            ("2608", "@date:yyMM=>yyyy-MM-dd", "2026-08-01"),
            ("2026-08", "@date:yyyy-MM=>yyyy-MM-dd", "2026-08-01"),
            ("26-08", "@date:yy-MM=>yyyy-MM-dd", "2026-08-01"),
            ("2026/08", "@date:yyyy/MM=>yyyy-MM-dd", "2026-08-01"),
            ("26/08", "@date:yy/MM=>yyyy-MM-dd", "2026-08-01"),
            ("2026.08", "@date:yyyy.MM=>yyyy-MM-dd", "2026-08-01"),
            ("26.08", "@date:yy.MM=>yyyy-MM-dd", "2026-08-01"),
            ("202634", "@date:yyyyww=>yyyy-MM-dd", "2026-08-17"),
            ("2608", "@date:yyww=>yyyy-MM-dd", "2026-02-16"),
            ("2026-34", "@date:yyyy-ww=>yyyy-MM-dd", "2026-08-17"),
            ("26-34", "@date:yy-ww=>yyyy-MM-dd", "2026-08-17"),
            ("2026/34", "@date:yyyy/ww=>yyyy-MM-dd", "2026-08-17"),
            ("26/34", "@date:yy/ww=>yyyy-MM-dd", "2026-08-17"),
            ("2026.34", "@date:yyyy.ww=>yyyy-MM-dd", "2026-08-17"),
            ("26.34", "@date:yy.ww=>yyyy-MM-dd", "2026-08-17"),
            ("20260820", "@date:yyyyMMdd=>yyyy-MM-dd", "2026-08-20"),
            ("26-08-20", "@date:yy-MM-dd=>yyyy-MM-dd", "2026-08-20"),
            ("26/08/20", "@date:yy/MM/dd=>yyyy-MM-dd", "2026-08-20"),
            ("2026.08.20", "@date:yyyy.MM.dd=>yyyy-MM-dd", "2026-08-20"),
            ("260820", "@date:yyMMdd=>yyyy-MM-dd", "2026-08-20"),
            ("2026/08/20", "@date:yyyy/MM/dd=>yyyy-MM-dd", "2026-08-20"),
            ("26.08.20", "@date:yy.MM.dd=>yyyy-MM-dd", "2026-08-20"),
            // 跨年边界按 ISO 周历年判定归属周。
            ("2026-12-28", "@date:yyyy-MM-dd=>yyyy-ww", "2026-53"),
            ("2027-01-01", "@date:yyyy-MM-dd=>yyyy-ww", "2026-53"),
            ("2027-01-04", "@date:yyyy-MM-dd=>yyyy-ww", "2027-01"),
            // 年第 1 周跨到上一年 12 月。
            ("202601", "@date:yyyyww=>yyyy-MM-dd", "2025-12-29"),
            // 2 位周历年窗口 2000-2099。
            ("9934", "@date:yyww=>yyyy-MM-dd", "2099-08-17"),
            ("0034", "@date:yyww=>yyyy-MM-dd", "2000-08-21"),
            // 周与日期互转。
            ("2026-34", "@date:yyyy-ww=>yyyy-MM-dd", "2026-08-17"),
            ("2026-08-17", "@date:yyyy-MM-dd=>yyyy-ww", "2026-34"),
        ];
        for (value, expression, expected) in cases {
            assert_eq!(
                apply_value(Some(value), Some(expression)),
                Some(expected.to_string()),
                "value={value}, expression={expression}"
            );
        }
        // 周号越界与非法周格式串落空保留原值。
        assert_eq!(
            apply_value(Some("2027-53"), Some("@date:yyyy-ww=>yyyy-MM-dd")),
            Some("2027-53".to_string())
        );
        assert_eq!(
            apply_value(Some("2026-34"), Some("@date:yyyy-www=>yyyy-MM-dd")),
            Some("2026-34".to_string())
        );
    }

    #[test]
    fn should_auto_detect_dates_and_time_suffixes() {
        let cases = [
            // 6 位歧义:日期 > 年月 > 周。
            ("260820", "@date:yyyy-MM-dd", "2026-08-20"),
            ("202608", "@date:yyyy-MM-dd", "2026-08-01"),
            ("202634", "@date:yyyy-MM-dd", "2026-08-17"),
            // 4 位歧义:年月 > 周。
            ("2634", "@date:yyyy-MM-dd", "2026-08-17"),
            ("2608", "@date:yyyy-MM-dd", "2026-08-01"),
            // 6 位双合法优先日期。
            ("220801", "@date:yyyy-MM-dd", "2022-08-01"),
            // 10/14/12 位纯数字。
            ("1705283445", "@date:yyyy-M-d H:m:s", "2024-1-15 9:50:45"),
            (
                "20260820093530",
                "@date:yyyy-M-d H:m:s",
                "2026-8-20 9:35:30",
            ),
            ("202608200935", "@date:yyyy-M-d H:m", "2026-8-20 9:35"),
            // 2 位年全日期。
            ("26-8-20", "@date:yyyy-MM-dd", "2026-08-20"),
            ("26/8/20", "@date:yyyy-MM-dd", "2026-08-20"),
            ("26.8.20", "@date:yyyy-MM-dd", "2026-08-20"),
            // 年月模式。
            ("2026-08", "@date:yyyy-MM-dd", "2026-08-01"),
            ("26-08", "@date:yyyy-MM-dd", "2026-08-01"),
            ("2026.08", "@date:yyyy-MM-dd", "2026-08-01"),
            ("2026/08", "@date:yyyy-MM-dd", "2026-08-01"),
            ("26/08", "@date:yyyy-MM-dd", "2026-08-01"),
            // ISO 周模式。
            ("2026-34", "@date:yyyy-MM-dd", "2026-08-17"),
            ("26-34", "@date:yyyy-MM-dd", "2026-08-17"),
            ("2026/34", "@date:yyyy-MM-dd", "2026-08-17"),
            ("2026.34", "@date:yyyy-MM-dd", "2026-08-17"),
            // 年月优先于周;变宽周号。
            ("2026-8", "@date:yyyy-MM-dd", "2026-08-01"),
            ("2026-52", "@date:yyyy-MM-dd", "2026-12-21"),
            // 显式/自动识别的时间后缀合并。
            (
                "20260820 10:30:45",
                "@date:yyyyMMdd=>yyyy-M-d H:m:s",
                "2026-8-20 10:30:45",
            ),
            (
                "2026-34 09:05",
                "@date:yyyy-ww=>yyyy-MM-dd HH:mm",
                "2026-08-17 09:05",
            ),
            ("20260820 10:30", "@date:yyyy-M-d H:m", "2026-8-20 10:30"),
            // 时间后缀毫秒兼容点号与冒号分隔。
            (
                "20260820 10:30:45.123",
                "@date:yyyyMMdd=>yyyy-M-d H:m:s",
                "2026-8-20 10:30:45",
            ),
            (
                "20260820 10:30:45:123",
                "@date:yyyyMMdd=>H:m:s.SSS",
                "10:30:45.123",
            ),
        ];
        for (value, expression, expected) in cases {
            assert_eq!(
                apply_value(Some(value), Some(expression)),
                Some(expected.to_string()),
                "value={value}, expression={expression}"
            );
        }
        // 源格式串已含时间字母时不触发拆分,整体解析失败即保留原值。
        assert_eq!(
            apply_value(
                Some("2026-08-20 10:30:45"),
                Some("@date:yyyy-M-d H:m=>yyyy-M-d")
            ),
            Some("2026-08-20 10:30:45".to_string())
        );
    }

    #[test]
    fn should_expose_supported_date_patterns() {
        assert_eq!(DATE_DIRECTIVE_PREFIX, "@date:");
        let patterns = supported_auto_detect_patterns();
        assert_eq!(patterns.len(), 28);
        assert_eq!(patterns[0], "yyyy-M-d H:m:s[.S]");
        assert_eq!(patterns[27], "yy.w");
        assert_eq!(
            supported_compact_numeric_patterns(),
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
        assert_eq!(
            supported_epoch_source_keywords(),
            ["epoch", "epoch_ms"].as_slice()
        );
    }
}
