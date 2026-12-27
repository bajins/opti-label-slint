//! 行轨正则合成器（对齐源 `RegexComposer`）。
//!
//! 核心逻辑：行展示文本 + 精确字符区间段 -> 匹配规则正则。未标记部分为字面转义
//! （冒号/空格/连字符归一为字符类，正则元字符反斜杠转义，控制字符与零宽/方向字符
//! 输出 `\x{XX}` 可见转义）；段为命名捕获组，组体按字符类型档位生成（不限 `\S`、
//! 仅数字 `\d`、数字或字母 `[A-Za-z0-9]`），段文本含空白时改空白感知组体，整行段
//! 改字面锚定；包含关系嵌套命名组，部分重叠段降级为前瞻命名组；忽略通配区间折叠为
//! 非捕获惰性通配 `(?:.*?)`。段与字面、段与段在非空白边界补可变空白衔接
//! `[\s　]*`（含全角空格），容忍 OCR 空格/粘连差异；组后随可吞字面锚时按样例长度
//! 加量词上界防贪婪过捕获。
//! 设计意图：与码轨共享区间关系分类/折叠/归并辅助，行轨差异仅在字面归一转义与
//! 衔接符；生成结果必须对样例行命中且命名组捕获值恰为划过子串。

use super::compose_support::{
    MergeItemKind, Span, append_folded_regex, classify, contains_blank, is_ascii_alnum_unit,
    is_blank_unit, is_java_blank_unit, merge_assemble, prepare_folds, utf16_unit_at,
};
use super::segment::{FoldedRange, slice_utf16, utf16_len};
use super::tier::ValueTier;
use ol_core::qrtext::is_invisible_format_char;

/// 行轨衔接符：半角/全角空白与换行（含零空白）。
pub(crate) const JOINER: &str = "[\\s　]*";

/// 行轨合成结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposedRegex {
    /// 匹配规则正则。
    regex: String,
    /// 捕获组数量（供识别提取规则引用边界）。
    group_count: usize,
}

impl ComposedRegex {
    /// 构造合成结果。
    ///
    /// 形参 `regex`：匹配规则正则；
    /// 形参 `group_count`：捕获组数量。
    pub(crate) fn new(regex: String, group_count: usize) -> Self {
        Self { regex, group_count }
    }

    /// 匹配规则正则。
    pub fn regex(&self) -> &str {
        &self.regex
    }

    /// 捕获组数量（不含整段匹配）。
    pub const fn group_count(&self) -> usize {
        self.group_count
    }
}

/// 行轨标记段（精确字符区间 + 持久组名 + 档位）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangeMark {
    /// 开始偏移（UTF-16 码元，含）。
    pub start: usize,
    /// 结束偏移（UTF-16 码元，不含）。
    pub end: usize,
    /// 命名捕获组名（模型层的段持久身份）。
    pub group_name: String,
    /// 字符类型档位。
    pub tier: ValueTier,
}

impl RangeMark {
    /// 构造标记段。
    ///
    /// 形参 `start`：开始偏移（含）；
    /// 形参 `end`：结束偏移（不含）；
    /// 形参 `group_name`：命名捕获组名；
    /// 形参 `tier`：字符类型档位。
    pub fn new(start: usize, end: usize, group_name: impl Into<String>, tier: ValueTier) -> Self {
        Self {
            start,
            end,
            group_name: group_name.into(),
            tier,
        }
    }
}

/// 按字符区间合成命名捕获组正则（忽略通配折叠形态）。
///
/// 形参 `line_text`：行展示文本（段偏移坐标系，UTF-16 码元）；
/// 形参 `marks`：标记段列表（任意顺序）；
/// 形参 `folded_ranges`：忽略通配区间（折叠为 `(?:.*?)`；空列表 = 无折叠）。
pub fn compose_named_ranges(
    line_text: &str,
    marks: &[RangeMark],
    folded_ranges: &[FoldedRange],
) -> ComposedRegex {
    let text_len = utf16_len(line_text);
    let spans: Vec<Span> = marks
        .iter()
        .map(|mark| Span::new(mark.start, mark.end))
        .collect();
    let classification = classify(&spans);
    let folds = prepare_folds(folded_ranges, &classification.top_level, &spans, text_len);

    let mut regex = String::new();
    let mut group_count = 0usize;
    let mut cursor = 0usize;
    let mut fold_index = 0usize;
    for &mark in &classification.top_level {
        let span = spans[mark];
        if span.end <= cursor {
            continue;
        }
        // 忽略折叠区间优先消费（与段互斥，区间必早于或最迟与段相邻；先折叠后段）
        while fold_index < folds.len() && folds[fold_index].start < span.start {
            append_folded_regex(
                &mut regex,
                &mut cursor,
                line_text,
                folds[fold_index],
                escape_fixed,
                true,
            );
            fold_index += 1;
        }
        if span.start > cursor {
            regex.push_str(&escape_fixed(&slice_utf16(line_text, cursor, span.start)));
            // 字面尾部为非空白（如冒号/字母粘连）-> 组前补可变空白衔接。
            if !utf16_unit_at(line_text, span.start - 1).is_some_and(is_blank_unit) {
                regex.push_str(JOINER);
            }
        } else if !regex.is_empty() {
            // 相邻段（无字面间隔）衔接可变空白。
            regex.push_str(JOINER);
        }
        let anchor_after = if span.end < text_len {
            utf16_unit_at(line_text, span.end)
        } else {
            None
        };
        regex.push_str(&build_nested_group(
            mark,
            line_text,
            text_len,
            marks,
            &spans,
            &classification.children,
            &classification.inserts,
            &mut group_count,
            false,
            anchor_after,
        ));
        cursor = span.end.min(text_len);
    }
    // 尾段之后剩余的忽略折叠区间（行尾折叠）
    while fold_index < folds.len() {
        append_folded_regex(
            &mut regex,
            &mut cursor,
            line_text,
            folds[fold_index],
            escape_fixed,
            true,
        );
        fold_index += 1;
    }
    if cursor < text_len {
        // 组后衔接：字面首部为非空白（同词剩余文字）时补可变空白；纯字面行首不补。
        if !regex.is_empty() && !utf16_unit_at(line_text, cursor).is_some_and(is_blank_unit) {
            regex.push_str(JOINER);
        }
        regex.push_str(&escape_fixed(&slice_utf16(line_text, cursor, text_len)));
    }
    ComposedRegex::new(regex, group_count)
}

/// 递归构造段的命名捕获组。
///
/// 形参 `mark`：当前段下标；
/// 形参 `line_text`：行展示文本；
/// 形参 `text_len`：行文本 UTF-16 码元长度；
/// 形参 `marks`：全部标记段；
/// 形参 `spans`：全部段区间；
/// 形参 `children`：主流段下标 -> 直接内段下标；
/// 形参 `inserts`：主流段下标 -> 组内前瞻段下标；
/// 形参 `group_count`：组计数（左括号序，外组先于内组）；
/// 形参 `nested`：是否处于嵌套子树内；
/// 形参 `anchor_after`：顶层组后随码元（行尾组为 `None`；嵌套子树内不适用）。
#[allow(clippy::too_many_arguments)]
fn build_nested_group(
    mark: usize,
    line_text: &str,
    text_len: usize,
    marks: &[RangeMark],
    spans: &[Span],
    children: &[Vec<usize>],
    inserts: &[Vec<usize>],
    group_count: &mut usize,
    nested: bool,
    anchor_after: Option<u16>,
) -> String {
    let span = spans[mark];
    let kids = &children[mark];
    let in_group = &inserts[mark];
    let group_name = &marks[mark].group_name;
    if in_group.is_empty() {
        if nested && kids.is_empty() {
            // 嵌套子树内的无子段内组：档位松捕获；含空白段改空白感知（不吞 \r\n）。
            *group_count += 1;
            let segment_text = slice_utf16(line_text, span.start, span.end);
            if contains_blank(&segment_text) {
                return format!("(?<{group_name}>\\S+(?:[^\\S\\r\\n]+\\S+)*)");
            }
            return format!("(?<{group_name}>{})", tiered_body(marks[mark].tier, -1));
        }
        if !nested && kids.is_empty() {
            // 顶层无嵌套：档位松捕获（含空白/整行/组后吞入三处缺陷修复）。
            *group_count += 1;
            let segment_text = slice_utf16(line_text, span.start, span.end);
            if contains_blank(&segment_text) {
                // 整行段（无前后字面锚）改字面转义，靠原文唯一性唯一定位该行。
                if span.start == 0 && span.end == text_len {
                    return format!("(?<{group_name}>{})", escape_fixed(&segment_text));
                }
                return format!("(?<{group_name}>\\S+(?:[^\\S\\r\\n]+\\S+)*)");
            }
            // 组后随字面锚可被组体档位吞入时按样例长度加上界。
            let bounded =
                anchor_after.is_some_and(|unit| tier_matches_unit(marks[mark].tier, unit));
            let max_len = if bounded {
                i64::try_from(span.end.saturating_sub(span.start)).unwrap_or(i64::MAX)
            } else {
                -1
            };
            return format!(
                "(?<{group_name}>{})",
                tiered_body(marks[mark].tier, max_len)
            );
        }
    }
    // 组装形态（有子段或有前瞻插入）：未标记间隙按样例字面归一转义，前瞻段（零宽）
    // 与子段（消费字符）按起点归并，位置相同时前瞻先行。
    *group_count += 1;
    let mut out = format!("(?<{group_name}>");
    let mut render = |kind: MergeItemKind, index: usize| match kind {
        MergeItemKind::Lookahead => lookahead_group(
            index,
            line_text,
            text_len,
            marks,
            spans,
            children,
            inserts,
            group_count,
        ),
        MergeItemKind::Child => build_nested_group(
            index,
            line_text,
            text_len,
            marks,
            spans,
            children,
            inserts,
            group_count,
            true,
            None,
        ),
    };
    merge_assemble(
        &mut out,
        line_text,
        spans,
        span.start,
        span.end,
        kids,
        in_group,
        escape_fixed,
        &mut render,
    );
    out.push(')');
    out
}

/// 构造交叠段的前瞻命名组 `(?=(?<组名>组体))`。
///
/// 形参 `look`：交叠降级的前瞻段下标；
/// 形参 `line_text`：行展示文本；
/// 形参 `text_len`：行文本 UTF-16 码元长度；
/// 形参 `marks`：全部标记段；
/// 形参 `spans`：全部段区间；
/// 形参 `children`：嵌套子段映射；
/// 形参 `inserts`：前瞻插入映射（递归透传）；
/// 形参 `group_count`：组计数（前瞻命名组计入）。
#[allow(clippy::too_many_arguments)]
fn lookahead_group(
    look: usize,
    line_text: &str,
    text_len: usize,
    marks: &[RangeMark],
    spans: &[Span],
    children: &[Vec<usize>],
    inserts: &[Vec<usize>],
    group_count: &mut usize,
) -> String {
    let anchor_after = if spans[look].end < text_len {
        utf16_unit_at(line_text, spans[look].end)
    } else {
        None
    };
    let group = build_nested_group(
        look,
        line_text,
        text_len,
        marks,
        spans,
        children,
        inserts,
        group_count,
        false,
        anchor_after,
    );
    format!("(?={group})")
}

/// 行轨档位组体：档位单字符类 + 量词；`max_len >= 1` 时 `{1,max_len}`，否则 `+`。
///
/// 形参 `tier`：字符类型档位；
/// 形参 `max_len`：组体量词上界（样例段字符数）；小于 1 = 不限。
fn tiered_body(tier: ValueTier, max_len: i64) -> String {
    let body = match tier {
        ValueTier::Unrestricted => "\\S",
        ValueTier::Numeric => "\\d",
        ValueTier::Alphanumeric => "[A-Za-z0-9]",
    };
    if max_len >= 1 {
        format!("{body}{{1,{max_len}}}")
    } else {
        format!("{body}+")
    }
}

/// 行轨组体字符集是否可匹配指定码元（组后随吞入判定）。
///
/// 形参 `tier`：组体档位；
/// 形参 `unit`：组后随 UTF-16 码元。
fn tier_matches_unit(tier: ValueTier, unit: u16) -> bool {
    match tier {
        ValueTier::Unrestricted => !is_java_blank_unit(unit),
        ValueTier::Numeric => (u16::from(b'0')..=u16::from(b'9')).contains(&unit),
        ValueTier::Alphanumeric => is_ascii_alnum_unit(unit),
    }
}

/// 固定文字最小转义：冒号/空格/连字符归一为字符类，正则元字符反斜杠转义，
/// ISO 控制字符与零宽/方向/软连字符输出 `\x{XX}` 可见转义。
///
/// 不可见判定按源 `toCharArray()` 的 UTF-16 码元口径：补充平面码点（如变体选择符
/// VS17-256 U+E0100-E01EF）由两个代理码元组成，代理码元不命中不可见清单，原样输出
/// （不输出 `\x{E0100}`）。
///
/// 形参 `text`：未标记段原文（固定文字）。
pub(crate) fn escape_fixed(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        let code = u32::from(ch);
        if code <= 0xFFFF && (is_iso_control(code) || is_invisible_format_char(code)) {
            escaped.push_str(&format!("\\x{{{code:02X}}}"));
            continue;
        }
        match ch {
            // 全半角冒号/空格/连字符归一：样例任一形态生成的正则对另一形态双向命中。
            ':' | '：' => escaped.push_str("[:：]"),
            ' ' | '　' => escaped.push_str(JOINER),
            '-' | '－' => escaped.push_str("[-−－]"),
            '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '^' | '$' | '|' => {
                escaped.push('\\');
                escaped.push(ch);
            }
            _ => escaped.push(ch),
        }
    }
    escaped
}

/// 是否为 Java `Character.isISOControl` 码点范围（U+0000-001F、U+007F-009F）。
///
/// 形参 `code`：Unicode 码点。
fn is_iso_control(code: u32) -> bool {
    code <= 0x001F || (0x007F..=0x009F).contains(&code)
}

#[cfg(test)]
mod tests {
    use ol_core::javacompat::regex::JavaRegex;

    use super::{ComposedRegex, RangeMark, compose_named_ranges};
    use crate::rulegen::{FoldedRange, ValueTier};

    /// 构造标记段。
    ///
    /// 形参 `start`：开始偏移；
    /// 形参 `end`：结束偏移；
    /// 形参 `name`：组名；
    /// 形参 `tier`：档位。
    fn mark(start: usize, end: usize, name: &str, tier: ValueTier) -> RangeMark {
        RangeMark::new(start, end, name, tier)
    }

    /// 合成并断言正则与组数。
    ///
    /// 形参 `line`：行文本；
    /// 形参 `marks`：标记段；
    /// 形参 `folds`：忽略区间；
    /// 形参 `expected`：期望正则；
    /// 形参 `group_count`：期望组数。
    fn assert_composed(
        line: &str,
        marks: &[RangeMark],
        folds: &[FoldedRange],
        expected: &str,
        group_count: usize,
    ) {
        let composed = compose_named_ranges(line, marks, folds);
        assert_eq!(composed.regex(), expected, "行文本: {line:?}");
        assert_eq!(composed.group_count(), group_count, "行文本: {line:?}");
    }

    /// 断言合成正则可编译、命中样例行且各组值恰为划过子串。
    ///
    /// 形参 `line`：样例行文本；
    /// 形参 `marks`：标记段；
    /// 形参 `expected`：组名到期望捕获值。
    fn assert_line_invariant(line: &str, marks: &[RangeMark], expected: &[(&str, &str)]) {
        let composed = compose_named_ranges(line, marks, &[]);
        let regex = JavaRegex::compile(composed.regex()).expect("合成正则可编译");
        let matched = regex
            .find(line)
            .unwrap_or_else(|| panic!("合成正则须命中样例行: {}", composed.regex()));
        for (name, value) in expected {
            assert_eq!(
                matched.group_named(name),
                Some(*value),
                "组 {name} 捕获值（正则: {}）",
                composed.regex()
            );
        }
    }

    #[test]
    fn should_compose_colon_and_numeric_groups() {
        assert_composed(
            "PN: ZXMP6A17GQTA",
            &[mark(4, 16, "pn1", ValueTier::Unrestricted)],
            &[],
            r"PN[:：][\s　]*(?<pn1>\S+)",
            1,
        );
        assert_composed(
            "LOT: 20260826",
            &[mark(5, 13, "lot1", ValueTier::Numeric)],
            &[],
            r"LOT[:：][\s　]*(?<lot1>\d+)",
            1,
        );
    }

    #[test]
    fn should_compose_multiple_groups_with_separators_and_hit() {
        let line = "数量:12 单位:PCS";
        let marks = [
            mark(3, 5, "qty1", ValueTier::Unrestricted),
            mark(9, 12, "unit1", ValueTier::Unrestricted),
        ];
        assert_composed(
            line,
            &marks,
            &[],
            r"数量[:：][\s　]*(?<qty1>\S+)[\s　]*单位[:：][\s　]*(?<unit1>\S+)",
            2,
        );
        assert_line_invariant(line, &marks, &[("qty1", "12"), ("unit1", "PCS")]);
    }

    #[test]
    fn should_compose_nested_named_groups_for_contained_ranges() {
        let line = "PN: ZXMP6A17GQTA";
        let marks = [
            mark(4, 16, "pn1", ValueTier::Unrestricted),
            mark(5, 8, "pn2", ValueTier::Unrestricted),
        ];
        assert_composed(
            line,
            &marks,
            &[],
            r"PN[:：][\s　]*(?<pn1>Z(?<pn2>\S+)6A17GQTA)",
            2,
        );
        assert_line_invariant(line, &marks, &[("pn1", "ZXMP6A17GQTA"), ("pn2", "XMP")]);
    }

    #[test]
    fn should_compose_user_nested_selection_with_literal_prefix_and_tail() {
        let line = "XMP6A17GQTA";
        let marks = [
            mark(0, 9, "lotno1", ValueTier::Unrestricted),
            mark(3, 9, "lotno2", ValueTier::Unrestricted),
        ];
        assert_composed(
            line,
            &marks,
            &[],
            r"(?<lotno1>XMP(?<lotno2>\S+))[\s　]*TA",
            2,
        );
        assert_line_invariant(
            line,
            &marks,
            &[("lotno1", "XMP6A17GQ"), ("lotno2", "6A17GQ")],
        );
    }

    #[test]
    fn should_bound_partial_word_group_by_sample_length() {
        let line = "PN: ZXMP6A17GQTA";
        let marks = [mark(4, 7, "pn1", ValueTier::Unrestricted)];
        assert_composed(
            line,
            &marks,
            &[],
            r"PN[:：][\s　]*(?<pn1>\S{1,3})[\s　]*P6A17GQTA",
            1,
        );
        assert_line_invariant(line, &marks, &[("pn1", "ZXM")]);
    }

    #[test]
    fn should_compose_adjacent_ranges_with_joiner_and_bounds() {
        let line = "123456";
        let marks = [
            mark(0, 3, "a1", ValueTier::Unrestricted),
            mark(3, 6, "b1", ValueTier::Numeric),
        ];
        assert_composed(line, &marks, &[], r"(?<a1>\S{1,3})[\s　]*(?<b1>\d+)", 2);
        assert_line_invariant(line, &marks, &[("a1", "123"), ("b1", "456")]);
    }

    #[test]
    fn should_escape_metacharacters_and_normalize_punctuation() {
        assert_composed(
            "A.B/C: X1",
            &[mark(7, 9, "code1", ValueTier::Unrestricted)],
            &[],
            r"A\.B/C[:：][\s　]*(?<code1>\S+)",
            1,
        );
        assert_composed("Lot-No:", &[], &[], r"Lot[-−－]No[:：]", 0);
        assert_composed(
            "PN：X1",
            &[mark(3, 5, "pn1", ValueTier::Unrestricted)],
            &[],
            r"PN[:：][\s　]*(?<pn1>\S+)",
            1,
        );
        assert_composed(
            "PN　X1",
            &[mark(3, 5, "pn1", ValueTier::Unrestricted)],
            &[],
            r"PN[\s　]*(?<pn1>\S+)",
            1,
        );
        assert_composed(
            "Lot－No:1",
            &[mark(7, 8, "n1", ValueTier::Numeric)],
            &[],
            r"Lot[-−－]No[:：][\s　]*(?<n1>\d+)",
            1,
        );
        assert_composed("A\\B$C'D\"E", &[], &[], r#"A\\B\$C'D"E"#, 0);
        assert_composed("A.B+C*D?E", &[], &[], r"A\.B\+C\*D\?E", 0);
    }

    #[test]
    fn should_normalize_fullwidth_samples_bilaterally() {
        let half =
            compose_named_ranges("PN:X1", &[mark(3, 5, "pn1", ValueTier::Unrestricted)], &[]);
        assert!(
            JavaRegex::compile(half.regex())
                .expect("可编译")
                .is_match("PN：X1")
        );
        let fullwidth_space =
            compose_named_ranges("PN　X1", &[mark(3, 5, "pn1", ValueTier::Unrestricted)], &[]);
        assert!(
            JavaRegex::compile(fullwidth_space.regex())
                .expect("可编译")
                .is_match("PN X1")
        );
        assert!(
            JavaRegex::compile(fullwidth_space.regex())
                .expect("可编译")
                .is_match("PNX1")
        );
        let half_hyphen =
            compose_named_ranges("Lot-No:1", &[mark(7, 8, "n1", ValueTier::Numeric)], &[]);
        assert!(
            JavaRegex::compile(half_hyphen.regex())
                .expect("可编译")
                .is_match("Lot－No:1")
        );
    }

    #[test]
    fn should_escape_invisible_chars_as_visible_hex_tokens() {
        let fs = format!("PN{}: ZXMP6A17GQTA", '\u{001C}');
        let fs_marks = [mark(5, 17, "pn1", ValueTier::Unrestricted)];
        assert_composed(&fs, &fs_marks, &[], r"PN\x{1C}[:：][\s　]*(?<pn1>\S+)", 1);
        assert_line_invariant(&fs, &fs_marks, &[("pn1", "ZXMP6A17GQTA")]);

        let zero_width = format!("PN{}: X1", '\u{200B}');
        let zw_marks = [mark(5, 7, "n1", ValueTier::Unrestricted)];
        assert_composed(
            &zero_width,
            &zw_marks,
            &[],
            r"PN\x{200B}[:：][\s　]*(?<n1>\S+)",
            1,
        );
        assert_line_invariant(&zero_width, &zw_marks, &[("n1", "X1")]);

        let tab = "PN\t: X1";
        let tab_marks = [mark(5, 7, "n1", ValueTier::Unrestricted)];
        assert_composed(tab, &tab_marks, &[], r"PN\x{09}[:：][\s　]*(?<n1>\S+)", 1);
        assert_line_invariant(tab, &tab_marks, &[("n1", "X1")]);
    }

    #[test]
    fn should_keep_partial_overlap_ranges_via_lookahead() {
        let line = "PN: ZXMP6A17GQTA";
        let marks = [
            mark(4, 10, "a1", ValueTier::Unrestricted),
            mark(8, 16, "b1", ValueTier::Unrestricted),
        ];
        assert_composed(
            line,
            &marks,
            &[],
            r"PN[:：][\s　]*(?<a1>ZXMP(?=(?<b1>\S+))6A)[\s　]*17GQTA",
            2,
        );
        assert_line_invariant(line, &marks, &[("a1", "ZXMP6A"), ("b1", "6A17GQTA")]);
    }

    #[test]
    fn should_place_lookahead_inside_mainstream_group_body() {
        let line = "X-12345678-YZ";
        let marks = [
            mark(2, 10, "a1", ValueTier::Numeric),
            mark(6, 13, "b1", ValueTier::Unrestricted),
        ];
        assert_composed(
            line,
            &marks,
            &[],
            r"X[-−－][\s　]*(?<a1>1234(?=(?<b1>\S+))5678)[\s　]*[-−－]YZ",
            2,
        );
        assert_line_invariant(line, &marks, &[("a1", "12345678"), ("b1", "5678-YZ")]);
    }

    #[test]
    fn should_keep_chain_overlap_and_mixed_lookahead_segments() {
        let mixed_line = "0123456789";
        let mixed_marks = [
            mark(0, 2, "c1", ValueTier::Unrestricted),
            mark(1, 8, "b1", ValueTier::Unrestricted),
            mark(6, 9, "a1", ValueTier::Unrestricted),
        ];
        assert_composed(
            mixed_line,
            &mixed_marks,
            &[],
            r"(?<c1>0(?=(?<b1>\S{1,7}))1)2345[\s　]*(?<a1>\S{1,3})[\s　]*9",
            3,
        );
        assert_line_invariant(
            mixed_line,
            &mixed_marks,
            &[("c1", "01"), ("b1", "1234567"), ("a1", "678")],
        );

        let chain_line = "0123456789ABC";
        let chain_marks = [
            mark(0, 6, "c1", ValueTier::Unrestricted),
            mark(2, 9, "b1", ValueTier::Unrestricted),
            mark(4, 12, "b2", ValueTier::Unrestricted),
        ];
        assert_composed(
            chain_line,
            &chain_marks,
            &[],
            r"(?<c1>01(?=(?<b1>\S{1,7}))23(?=(?<b2>\S{1,8}))45)[\s　]*6789ABC",
            3,
        );
        assert_line_invariant(
            chain_line,
            &chain_marks,
            &[("c1", "012345"), ("b1", "2345678"), ("b2", "456789AB")],
        );

        let sibling_line = "PN: ZXMP6A17GQTA";
        let sibling_marks = [
            mark(4, 10, "a1", ValueTier::Unrestricted),
            mark(8, 16, "b1", ValueTier::Unrestricted),
            mark(12, 15, "b2", ValueTier::Unrestricted),
        ];
        assert_composed(
            sibling_line,
            &sibling_marks,
            &[],
            r"PN[:：][\s　]*(?<a1>ZXMP(?=(?<b1>\S+))6A)17[\s　]*(?<b2>\S{1,3})[\s　]*A",
            3,
        );
        assert_line_invariant(
            sibling_line,
            &sibling_marks,
            &[("a1", "ZXMP6A"), ("b1", "6A17GQTA"), ("b2", "GQT")],
        );
    }

    #[test]
    fn should_handle_whitespace_span_overcapture_and_full_line_segments() {
        let whitespace_line = "PN: AB CD EF";
        let whitespace_marks = [mark(4, 9, "pn1", ValueTier::Unrestricted)];
        assert_composed(
            whitespace_line,
            &whitespace_marks,
            &[],
            r"PN[:：][\s　]*(?<pn1>\S+(?:[^\S\r\n]+\S+)*)[\s　]*EF",
            1,
        );
        assert_line_invariant(whitespace_line, &whitespace_marks, &[("pn1", "AB CD")]);

        let overcapture_line = "NOTE: Q613593.D1-R002";
        let overcapture_marks = [mark(6, 14, "lotno1", ValueTier::Unrestricted)];
        assert_composed(
            overcapture_line,
            &overcapture_marks,
            &[],
            r"NOTE[:：][\s　]*(?<lotno1>\S{1,8})[\s　]*D1[-−－]R002",
            1,
        );
        assert_line_invariant(
            overcapture_line,
            &overcapture_marks,
            &[("lotno1", "Q613593.")],
        );

        let fullwidth_line = "PN: AB　CD";
        let fullwidth_marks = [mark(4, 6, "pn1", ValueTier::Unrestricted)];
        assert_composed(
            fullwidth_line,
            &fullwidth_marks,
            &[],
            r"PN[:：][\s　]*(?<pn1>\S{1,2})[\s　]*CD",
            1,
        );
        assert_line_invariant(fullwidth_line, &fullwidth_marks, &[("pn1", "AB")]);

        let full_line = "QUANTITY: 1000";
        let full_marks = [mark(0, 14, "skucode1", ValueTier::Unrestricted)];
        assert_composed(
            full_line,
            &full_marks,
            &[],
            r"(?<skucode1>QUANTITY[:：][\s　]*1000)",
            1,
        );
        let composed = compose_named_ranges(full_line, &full_marks, &[]);
        let regex = JavaRegex::compile(composed.regex()).expect("可编译");
        let full_text = "PN: ZXMP6A17GQTA\nQUANTITY: 1000\nPASS\n";
        let matched = regex
            .find(full_text)
            .expect("整行字面组体须在原文出现处命中");
        assert_eq!(matched.group_named("skucode1"), Some("QUANTITY: 1000"));

        let partial_row = "LOT: ABC DEF";
        assert_composed(
            partial_row,
            &[mark(5, 12, "lotno1", ValueTier::Unrestricted)],
            &[],
            r"LOT[:：][\s　]*(?<lotno1>\S+(?:[^\S\r\n]+\S+)*)",
            1,
        );

        let whole_no_blank = "ABC";
        assert_composed(
            whole_no_blank,
            &[mark(0, 3, "all1", ValueTier::Unrestricted)],
            &[],
            r"(?<all1>\S+)",
            1,
        );
        let fullwidth_whole = "AB　CD";
        assert_composed(
            fullwidth_whole,
            &[mark(0, 5, "all1", ValueTier::Unrestricted)],
            &[],
            r"(?<all1>AB[\s　]*CD)",
            1,
        );
        let same_range = "ABCDEF";
        assert_composed(
            same_range,
            &[
                mark(0, 6, "outer", ValueTier::Unrestricted),
                mark(0, 6, "inner", ValueTier::Unrestricted),
            ],
            &[],
            r"(?<outer>(?<inner>\S+))",
            2,
        );
        assert_composed("", &[], &[], "", 0);
        assert_composed(
            "X: A1B2C3",
            &[mark(3, 9, "alnum1", ValueTier::Alphanumeric)],
            &[],
            r"X[:：][\s　]*(?<alnum1>[A-Za-z0-9]+)",
            1,
        );
    }

    #[test]
    fn should_handle_utf16_emoji_chinese_and_special_escape() {
        let emoji_line = "PN: 😀AB";
        let emoji_marks = [mark(4, 6, "emoji1", ValueTier::Unrestricted)];
        assert_composed(
            emoji_line,
            &emoji_marks,
            &[],
            r"PN[:：][\s　]*(?<emoji1>\S{1,2})[\s　]*AB",
            1,
        );
        assert_line_invariant(emoji_line, &emoji_marks, &[("emoji1", "😀")]);

        assert_composed(
            "批号：A１B",
            &[mark(3, 6, "v1", ValueTier::Unrestricted)],
            &[],
            r"批号[:：][\s　]*(?<v1>\S+)",
            1,
        );

        // 补充平面变体选择符 VS17-256：源按 UTF-16 码元判定，代理码元不命中不可见
        // 清单，原样输出（不输出 \x{E0100}）。
        let supplementary = format!("PN{}: X1", '\u{E0100}');
        let supplementary_marks = [mark(6, 8, "n1", ValueTier::Unrestricted)];
        assert_composed(
            &supplementary,
            &supplementary_marks,
            &[],
            "PN\u{E0100}[:：][\\s　]*(?<n1>\\S+)",
            1,
        );
        assert_line_invariant(&supplementary, &supplementary_marks, &[("n1", "X1")]);
        // BMP 变体选择符 VS1-16 仍输出 \x{FE0F}。
        let bmp = "PN\u{FE0F}: X1";
        let bmp_marks = [mark(5, 7, "n1", ValueTier::Unrestricted)];
        assert_composed(
            bmp,
            &bmp_marks,
            &[],
            "PN\\x{FE0F}[:：][\\s　]*(?<n1>\\S+)",
            1,
        );
        assert_line_invariant(bmp, &bmp_marks, &[("n1", "X1")]);
    }

    #[test]
    fn should_fold_ignored_ranges_into_lazy_wildcards() {
        let line = "PN: ZXMP6A17GQTA";
        let marks = [mark(4, 10, "a1", ValueTier::Unrestricted)];
        let composed = compose_named_ranges(line, &marks, &[FoldedRange::new(10, 16)]);
        assert!(composed.regex().contains("(?<a1>"), "段组体为档位松捕获");
        assert!(
            !composed.regex().contains("17GQTA"),
            "忽略区间值不得字面固化"
        );
        assert!(composed.regex().contains("(?:.*?)"), "折叠为惰性非捕获通配");
        assert_composed(
            line,
            &marks,
            &[FoldedRange::new(10, 16)],
            r"PN[:：][\s　]*(?<a1>\S{1,6})[\s　]*(?:.*?)",
            1,
        );
        let regex = JavaRegex::compile(composed.regex()).expect("可编译");
        let sample = regex.find("PN: ZXMP6A17GQTA").expect("样例命中");
        assert_eq!(sample.group_named("a1"), Some("ZXMP6A"));
        let changed = regex.find("PN: ZXMP6AQWERTY").expect("换标签仍命中");
        assert_eq!(changed.group_named("a1"), Some("ZXMP6A"));

        assert_composed(
            "AAA111BBB222CCC",
            &[
                mark(3, 6, "n1", ValueTier::Numeric),
                mark(9, 12, "n2", ValueTier::Numeric),
            ],
            &[FoldedRange::new(0, 3), FoldedRange::new(12, 15)],
            r"(?:.*?)[\s　]*(?<n1>\d+)BBB[\s　]*(?<n2>\d+)[\s　]*(?:.*?)",
            2,
        );

        let structure_line = "LOT: 20260826 X=ABC";
        let structure_marks = [mark(16, 19, "lot1", ValueTier::Unrestricted)];
        assert_composed(
            structure_line,
            &structure_marks,
            &[FoldedRange::new(5, 13)],
            r"LOT[:：][\s　]*(?:.*?)[\s　]*X=[\s　]*(?<lot1>\S+)",
            1,
        );
        assert!(
            !compose_named_ranges(structure_line, &structure_marks, &[FoldedRange::new(5, 13)])
                .regex()
                .contains("20260826")
        );
        let structure = JavaRegex::compile(
            compose_named_ranges(structure_line, &structure_marks, &[FoldedRange::new(5, 13)])
                .regex(),
        )
        .expect("可编译");
        let sample = structure.find("LOT: 19990101 X=DEF").expect("换标签仍命中");
        assert_eq!(sample.group_named("lot1"), Some("DEF"));
        assert!(structure.find("20260826 ABC").is_none(), "缺结构锚不得命中");

        // 与段重叠的折叠为防御剔除，段照常产组。
        assert_composed(
            line,
            &marks,
            &[FoldedRange::new(6, 12)],
            r"PN[:：][\s　]*(?<a1>\S{1,6})[\s　]*17GQTA",
            1,
        );

        assert_composed(
            "Z12345:END",
            &[],
            &[FoldedRange::new(0, 5)],
            r"(?:.*?)[\s　]*5[:：]END",
            0,
        );
        assert_composed(
            "SN:A123456",
            &[mark(0, 2, "sn1", ValueTier::Unrestricted)],
            &[FoldedRange::new(3, 10)],
            r"(?<sn1>\S{1,2})[:：][\s　]*(?:.*?)",
            1,
        );
        assert_composed(
            "LOT:20260826:END",
            &[mark(0, 3, "lot1", ValueTier::Unrestricted)],
            &[FoldedRange::new(4, 12)],
            r"(?<lot1>\S{1,3})[:：][\s　]*(?:.*?)[\s　]*[:：]END",
            1,
        );
        assert_composed(
            "A12B34C",
            &[],
            &[FoldedRange::new(1, 3), FoldedRange::new(4, 6)],
            r"A[\s　]*(?:.*?)B[\s　]*(?:.*?)[\s　]*C",
            0,
        );
        assert_composed("ABC", &[], &[FoldedRange::new(0, 3)], r"(?:.*?)", 0);
        assert_composed(
            "ABC111",
            &[mark(0, 3, "a1", ValueTier::Unrestricted)],
            &[FoldedRange::new(3, 6)],
            r"(?<a1>\S{1,3})[\s　]*(?:.*?)",
            1,
        );
    }

    #[test]
    fn should_expose_accessors_for_composed_regex() {
        let composed = ComposedRegex::new("X".to_owned(), 0);
        assert_eq!(composed.regex(), "X");
        assert_eq!(composed.group_count(), 0);
        assert_eq!(super::JOINER, r"[\s　]*");
    }
}
