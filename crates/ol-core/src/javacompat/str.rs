//! Java 字符串原语与 UTF-16 码元封装。
//!
//! 核心逻辑：以 Java `java.lang.String` / `Character` 的语义为基准，提供空白判定、
//! 裁剪、忽略大小写匹配，以及按 UTF-16 码元操作的 `Utf16Str` 与 n-gram Jaccard 相似度。
//! 设计意图：Rust 的 Unicode 空白表与 Java 不同（例如 Rust 将 NBSP 视为空白），
//! 因此空白判定按 Java `Character.isWhitespace(int)` 的显式规则实现，不委托给 `char::is_whitespace`。

use std::collections::BTreeSet;

/// 去除首尾码点不大于 U+0020 的字符（对齐 Java `String.trim`）。
///
/// NBSP、U+3000 等非 ASCII 空白不会被去除。
///
/// 形参 `s`：待裁剪的字符串。
pub fn java_trim(s: &str) -> &str {
    s.trim_matches(|c: char| c <= '\u{0020}')
}

/// 判断字符是否为 Java 语义的空白。
///
/// 规则：Unicode Zs/Zl/Zp 分隔符但排除 U+00A0、U+2007、U+202F，
/// 另含 `\t \n \x0B \f \r \x1C \x1D \x1E \x1F`。
///
/// 形参 `c`：待判定的字符。
pub fn java_is_whitespace(c: char) -> bool {
    // Java 将 Zs 中的 U+00A0/U+2007/U+202F 排除在空白之外，同时不把 U+0085 视为空白，
    // 因此这里显式列举符合规则的码点，而不使用 Unicode 表不同的 `char::is_whitespace`。
    matches!(
        c,
        '\t' | '\n'
            | '\u{000B}'
            | '\u{000C}'
            | '\r'
            | '\u{001C}'..='\u{001F}'
            | ' '
            | '\u{1680}'
            | '\u{2000}'..='\u{2006}'
            | '\u{2008}'..='\u{200A}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{205F}'
            | '\u{3000}'
    )
}

/// 判断字符串是否全由 Java 空白组成（对齐 Java `String.isBlank`，空串为 true）。
///
/// 形参 `s`：待判定的字符串。
pub fn java_is_blank(s: &str) -> bool {
    s.chars().all(java_is_whitespace)
}

/// 按 Java `String.split("\\R")` 语义切分行。
///
/// 换行点包括 `\r\n`（作为一个换行）、`\n`、`\r`、`\u{000B}`、`\u{000C}`、
/// `\u{0085}`、`\u{2028}`、`\u{2029}`；与 Java `split` 默认 limit=0 一致，
/// 尾随空串被丢弃，空输入返回单个空串。
///
/// 形参 `s`：待切分的字符串。
pub fn split_java_lines(s: &str) -> Vec<&str> {
    if s.is_empty() {
        return vec![s];
    }
    let mut lines = Vec::new();
    let mut start = 0usize;
    let mut chars = s.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        let is_break = matches!(
            ch,
            '\n' | '\r' | '\u{000B}' | '\u{000C}' | '\u{0085}' | '\u{2028}' | '\u{2029}'
        );
        if !is_break {
            continue;
        }
        lines.push(&s[start..idx]);
        // CRLF 作为一个换行整体消费。
        if ch == '\r' && chars.peek().is_some_and(|&(_, next)| next == '\n') {
            chars.next();
        }
        start = chars.peek().map_or(s.len(), |&(next_idx, _)| next_idx);
    }
    if start < s.len() {
        lines.push(&s[start..]);
    }
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    lines
}

/// 判断字符串是否非空且全部为 ASCII 数字 `0-9`。
///
/// 形参 `s`：待判定的字符串。
pub fn is_pure_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// 去除字符串两端出现的 `" \t\r\n\u{00A0}\u{3000}"` 字符（Excel 导入清洗用）。
///
/// 形参 `s`：待清洗的字符串。
pub fn strip_blank_chars(s: &str) -> &str {
    s.trim_matches(|c: char| matches!(c, ' ' | '\t' | '\r' | '\n' | '\u{00A0}' | '\u{3000}'))
}

/// 按 Locale.ROOT 语义做 Unicode 小写转换（Rust `str::to_lowercase`）。
///
/// 形参 `s`：待转换的字符串。
pub fn to_lower_root(s: &str) -> String {
    s.to_lowercase()
}

/// 忽略大小写判断子串包含关系，两侧均按 Locale.ROOT 小写后比较。
///
/// 形参 `haystack`：被搜索的字符串。
/// 形参 `needle`：待查找的子串。
pub fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    to_lower_root(haystack).contains(&to_lower_root(needle))
}

/// 以 UTF-16 码元视图封装字符串，用于对齐 Java `charAt` / `substring` 的偏移语义。
pub struct Utf16Str {
    units: Vec<u16>,
}

impl Utf16Str {
    /// 从 UTF-8 字符串构造 UTF-16 码元视图。
    ///
    /// 形参 `s`：源字符串。
    // 按接口约定保留 `from_str` 命名，不作为 `FromStr` trait 实现。
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Self {
        Self {
            units: s.encode_utf16().collect(),
        }
    }

    /// 返回 UTF-16 码元个数（非 BMP 字符计为 2）。
    pub fn len(&self) -> usize {
        self.units.len()
    }

    /// 判断是否不含任何 UTF-16 码元。
    pub fn is_empty(&self) -> bool {
        self.units.is_empty()
    }

    /// 返回底层 UTF-16 码元切片。
    pub fn units(&self) -> &[u16] {
        &self.units
    }

    /// 按 UTF-16 码元范围 `[start, end)` 切片并转为损失性字符串（对齐 Java `substring`）。
    ///
    /// 范围越界时钳制到有效区间；`start >= end` 时返回空串，不 panic。
    ///
    /// 形参 `start`：起始码元偏移（含）。
    /// 形参 `end`：结束码元偏移（不含）。
    pub fn slice(&self, start: usize, end: usize) -> String {
        let len = self.units.len();
        // 越界范围统一钳制到有效码元区间，避免索引 panic。
        let start = start.min(len);
        let end = end.min(len);
        if start >= end {
            return String::new();
        }
        String::from_utf16_lossy(&self.units[start..end])
    }

    /// 生成所有长度为 `n` 的连续 UTF-16 码元 n-gram 集合。
    ///
    /// 当 `n == 0` 或 `n` 大于码元总数时返回空集合。
    ///
    /// 形参 `n`：n-gram 长度。
    pub fn ngrams(&self, n: usize) -> BTreeSet<Vec<u16>> {
        if n == 0 || n > self.units.len() {
            return BTreeSet::new();
        }
        self.units
            .windows(n)
            .map(|window| window.to_vec())
            .collect()
    }

    /// 在 UTF-16 码元序列中查找子串首次出现位置，返回码元偏移。
    ///
    /// 空子串返回 `Some(0)`；未找到返回 `None`。
    ///
    /// 形参 `needle`：待查找的子串。
    pub fn index_of(&self, needle: &str) -> Option<usize> {
        let needle: Vec<u16> = needle.encode_utf16().collect();
        // 空子串按 Java `String.indexOf` 语义在偏移 0 命中；同时避免空窗口查询 panic。
        if needle.is_empty() {
            return Some(0);
        }
        self.units
            .windows(needle.len())
            .position(|window| window == needle.as_slice())
    }
}

/// 计算两个 n-gram 集合的 Jaccard 相似度。
///
/// 两个集合均为空时视为完全相似返回 1.0；仅一侧为空返回 0.0；
/// 否则为 `|A∩B| / |A∪B|`。
///
/// 形参 `a`：第一个 n-gram 集合。
/// 形参 `b`：第二个 n-gram 集合。
pub fn jaccard(a: &BTreeSet<Vec<u16>>, b: &BTreeSet<Vec<u16>>) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let intersection = a.intersection(b).count() as f64;
    let union = a.union(b).count() as f64;
    intersection / union
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_trim_only_ascii_control_and_space() {
        assert_eq!(java_trim("\u{00A0} a \u{3000}"), "\u{00A0} a \u{3000}");
        assert_eq!(java_trim(" \t a \r\n"), "a");
    }

    #[test]
    fn should_follow_java_whitespace_rules() {
        assert!(!java_is_whitespace('\u{00A0}'));
        assert!(java_is_whitespace('\u{3000}'));
        assert!(java_is_whitespace('\u{001F}'));
        assert!(!java_is_whitespace('\u{2007}'));
    }

    #[test]
    fn should_judge_blank_like_java() {
        assert!(java_is_blank("\u{3000} \t"));
        assert!(!java_is_blank("\u{00A0}"));
        assert!(java_is_blank(""));
    }

    #[test]
    fn should_use_utf16_code_units() {
        let s = Utf16Str::from_str("😀a");
        assert_eq!(s.len(), 3);
        assert_eq!(s.slice(0, 2), "😀");
        assert_eq!(s.index_of("a"), Some(2));
        let grams = s.ngrams(2);
        assert!(grams.contains(&vec![0xD83D, 0xDE00]));
        assert!(grams.contains(&vec![0xDE00, 0x0061]));
    }

    #[test]
    fn should_compute_jaccard_edges() {
        let empty = BTreeSet::new();
        let ab = BTreeSet::from([vec![b'a' as u16], vec![b'b' as u16]]);
        let bc = BTreeSet::from([vec![b'b' as u16], vec![b'c' as u16]]);
        assert_eq!(jaccard(&empty, &empty), 1.0);
        assert_eq!(jaccard(&ab, &empty), 0.0);
        assert_eq!(jaccard(&empty, &ab), 0.0);
        assert!((jaccard(&ab, &bc) - 1.0 / 3.0).abs() < f64::EPSILON);
    }

    #[test]
    fn should_strip_blank_chars_and_ignore_case() {
        assert_eq!(strip_blank_chars("\u{3000} abc \u{00A0}"), "abc");
        assert!(contains_ignore_case("AbC", "bc"));
    }

    #[test]
    fn should_treat_nel_and_excluded_spaces_as_non_whitespace() {
        assert!(!java_is_whitespace('\u{0085}'));
        assert!(!java_is_whitespace('\u{202F}'));
        assert!(java_is_whitespace('\u{2028}'));
        assert!(java_is_whitespace('\u{2029}'));
        assert!(java_is_whitespace(' '));
    }

    #[test]
    fn should_validate_pure_digits() {
        assert!(is_pure_digits("0123456789"));
        assert!(!is_pure_digits(""));
        assert!(!is_pure_digits("12a"));
        assert!(!is_pure_digits("１２"));
    }

    #[test]
    fn should_handle_utf16_edge_ranges() {
        let s = Utf16Str::from_str("ab");
        assert!(s.ngrams(0).is_empty());
        assert!(s.ngrams(3).is_empty());
        assert_eq!(s.index_of(""), Some(0));
        assert_eq!(s.index_of("z"), None);
        assert_eq!(s.slice(5, 9), "");
        assert_eq!(s.slice(2, 1), "");
        assert_eq!(s.slice(1, 99), "b");
        assert_eq!(s.units(), &[0x0061, 0x0062]);
    }

    #[test]
    fn should_lower_case_with_turkish_dotted_i_without_locale() {
        assert_eq!(to_lower_root("\u{0130}"), "i\u{0307}");
        assert!(!contains_ignore_case("I", "\u{0131}"));
    }

    #[test]
    fn should_split_lines_like_java_regex_linebreak() {
        // Java String.split("\\R"):空串保留一个空元素;尾随空串丢弃。
        assert_eq!(split_java_lines(""), vec![""]);
        assert!(split_java_lines("\n").is_empty());
        assert_eq!(split_java_lines("a\n"), vec!["a"]);
        assert_eq!(split_java_lines("a\r\n\r\nb"), vec!["a", "", "b"]);
        assert_eq!(split_java_lines("a\r\rb"), vec!["a", "", "b"]);
        // 全部 Java line break 种类,CRLF 只算一个换行。
        assert_eq!(
            split_java_lines("a\r\nb\nc\rd\u{000B}e\u{000C}f\u{0085}g\u{2028}h\u{2029}i"),
            vec!["a", "b", "c", "d", "e", "f", "g", "h", "i"]
        );
        assert_eq!(split_java_lines("一行"), vec!["一行"]);
    }
}
