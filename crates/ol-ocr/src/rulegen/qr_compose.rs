//! 码轨主表规则合成器（对齐源 `QrTemplateComposer`）。
//!
//! 核心逻辑：以选定码全文为模板，未标记部分逐字符字面转义（`*` 只是当前码的字符，
//! 不产生折叠）；标记段为捕获组（命名组或数字组），组体按档位生成（不限 `[^\*]`、
//! 仅数字 `\d`、数字或字母 `[A-Za-z0-9]`，允许空段）；段文本跨 `*` 时改点号通配；
//! 包含关系嵌套捕获组，部分重叠段降级为前瞻命名组；忽略通配区间折叠为非捕获惰性
//! 通配 `(?:.*?)`；控制字符与零宽/方向字符输出 `\x{XX}` 可见转义。全码回测
//! `count_qr_hits` 对全部码逐一查找，命中数 >1 为歧义警示、-1 为正则非法哨兵。
//! 设计意图：与行轨共享区间关系分类/折叠/归并辅助，码轨差异仅在逐字符字面转义与
//! 无空白衔接；片段携带组号与区间，供模型按区间回溯对齐组号与提取值。

use std::fmt;

use ol_core::javacompat::regex::JavaRegex;
use ol_core::javacompat::str::java_is_blank;
use ol_core::qrtext::{is_invisible_format_char, sanitize_qr_content as sanitize_qr_content_impl};

use super::compose_support::{
    MergeItemKind, Span, append_folded_regex, classify, is_ascii_alnum_unit, merge_assemble,
    prepare_folds, utf16_unit_at,
};
use super::segment::{FoldedRange, slice_utf16, utf16_len};
use super::tier::ValueTier;

/// 码轨标记区间非法（零宽/负宽脏输入）错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidMarkedRange {
    /// 请求开始偏移。
    start: usize,
    /// 请求结束偏移。
    end: usize,
}

impl InvalidMarkedRange {
    /// 请求开始偏移。
    pub const fn start(self) -> usize {
        self.start
    }

    /// 请求结束偏移。
    pub const fn end(self) -> usize {
        self.end
    }
}

impl fmt::Display for InvalidMarkedRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "标记区间必须满足 start < end:start={}, end={}",
            self.start, self.end
        )
    }
}

impl std::error::Error for InvalidMarkedRange {}

/// 码轨标记区间（偏移 + 段文本快照 + 命名组 + 档位）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkedRange {
    /// 开始偏移（UTF-16 码元，含）。
    start: usize,
    /// 结束偏移（UTF-16 码元，不含）。
    end: usize,
    /// 段文本快照。
    text: String,
    /// 命名捕获组名；`None` 输出数字捕获组（旧文本片段入口兼容）。
    group_name: Option<String>,
    /// 字符类型档位（不适用嵌套子树）。
    tier: ValueTier,
}

impl MarkedRange {
    /// 构造标记区间；零宽/负宽为脏输入，返回错误而不产生非法量词。
    ///
    /// 形参 `start`：开始偏移（含）；
    /// 形参 `end`：结束偏移（不含）；
    /// 形参 `text`：段文本快照。
    pub fn new(
        start: usize,
        end: usize,
        text: impl Into<String>,
    ) -> Result<Self, InvalidMarkedRange> {
        if start >= end {
            return Err(InvalidMarkedRange { start, end });
        }
        Ok(Self {
            start,
            end,
            text: text.into(),
            group_name: None,
            tier: ValueTier::Unrestricted,
        })
    }

    /// 设置命名捕获组名（默认数字捕获组）。
    ///
    /// 形参 `group_name`：命名捕获组名。
    pub fn with_group_name(mut self, group_name: impl Into<String>) -> Self {
        self.group_name = Some(group_name.into());
        self
    }

    /// 设置字符类型档位（默认不限）。
    ///
    /// 形参 `tier`：字符类型档位。
    pub fn with_tier(mut self, tier: ValueTier) -> Self {
        self.tier = tier;
        self
    }

    /// 开始偏移（含）。
    pub const fn start(&self) -> usize {
        self.start
    }

    /// 结束偏移（不含）。
    pub const fn end(&self) -> usize {
        self.end
    }

    /// 段文本快照。
    pub fn text(&self) -> &str {
        &self.text
    }

    /// 命名捕获组名（`None` = 数字捕获组）。
    pub fn group_name(&self) -> Option<&str> {
        self.group_name.as_deref()
    }

    /// 字符类型档位。
    pub const fn tier(&self) -> ValueTier {
        self.tier
    }
}

/// 码片段（组体登记信息，按组号升序）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrFragment {
    /// 片段原文。
    text: String,
    /// 对应主表码规则捕获组序号（从 1 起，左括号出现序）。
    group_no: usize,
    /// 片段开始偏移（含）。
    start: usize,
    /// 片段结束偏移（不含）。
    end: usize,
}

impl QrFragment {
    /// 片段原文。
    pub fn text(&self) -> &str {
        &self.text
    }

    /// 捕获组序号（从 1 起）。
    pub const fn group_no(&self) -> usize {
        self.group_no
    }

    /// 片段开始偏移（含）。
    pub const fn start(&self) -> usize {
        self.start
    }

    /// 片段结束偏移（不含）。
    pub const fn end(&self) -> usize {
        self.end
    }
}

/// 码模板合成结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrComposition {
    /// 主表二维码匹配规则正则。
    regex: String,
    /// 标记片段列表（按组号登记顺序，外组先于内组）。
    fragments: Vec<QrFragment>,
}

impl QrComposition {
    /// 主表二维码匹配规则正则。
    pub fn regex(&self) -> &str {
        &self.regex
    }

    /// 标记片段列表。
    pub fn fragments(&self) -> &[QrFragment] {
        &self.fragments
    }
}

/// 以偏移区间合成主表码匹配规则（忽略通配折叠形态）。
///
/// 形参 `qr_content`：选定码的完整内容；
/// 形参 `marked_ranges`：用户选段区间列表（任意顺序）；
/// 形参 `folded_ranges`：忽略通配区间（折叠为 `(?:.*?)`；空列表 = 无折叠）。
pub fn compose_template_ranges(
    qr_content: &str,
    marked_ranges: &[MarkedRange],
    folded_ranges: &[FoldedRange],
) -> QrComposition {
    let text_len = utf16_len(qr_content);
    let spans: Vec<Span> = marked_ranges
        .iter()
        .map(|range| Span::new(range.start, range.end))
        .collect();
    let classification = classify(&spans);
    let folds = prepare_folds(folded_ranges, &classification.top_level, &spans, text_len);

    let mut regex = String::new();
    let mut fragments: Vec<QrFragment> = Vec::new();
    let mut cursor = 0usize;
    let mut fold_index = 0usize;
    for &mark in &classification.top_level {
        let span = spans[mark];
        if span.end <= cursor {
            continue;
        }
        // 忽略折叠区间优先消费（与段互斥；先折叠后段）
        while fold_index < folds.len() && folds[fold_index].start < span.start {
            append_folded_regex(
                &mut regex,
                &mut cursor,
                qr_content,
                folds[fold_index],
                escape_literal,
                false,
            );
            fold_index += 1;
        }
        if span.start > cursor {
            regex.push_str(&escape_literal(&slice_utf16(
                qr_content, cursor, span.start,
            )));
        }
        let anchor_after = if span.end < text_len {
            utf16_unit_at(qr_content, span.end)
        } else {
            None
        };
        regex.push_str(&build_group(
            mark,
            qr_content,
            text_len,
            marked_ranges,
            &spans,
            &classification.children,
            &classification.inserts,
            &mut fragments,
            false,
            anchor_after,
        ));
        cursor = span.end.min(text_len);
    }
    // 尾段之后剩余的忽略折叠区间（码尾折叠）
    while fold_index < folds.len() {
        append_folded_regex(
            &mut regex,
            &mut cursor,
            qr_content,
            folds[fold_index],
            escape_literal,
            false,
        );
        fold_index += 1;
    }
    if cursor < text_len {
        regex.push_str(&escape_literal(&slice_utf16(qr_content, cursor, text_len)));
    }
    QrComposition { regex, fragments }
}

/// 递归构造段的捕获组片段。
///
/// 形参 `mark`：当前段下标；
/// 形参 `content`：码全文；
/// 形参 `text_len`：码内容 UTF-16 码元长度；
/// 形参 `ranges`：全部标记区间；
/// 形参 `spans`：全部区间边界；
/// 形参 `children`：主流段下标 -> 直接内段下标；
/// 形参 `inserts`：主流段下标 -> 组内前瞻段下标；
/// 形参 `fragments`：片段收集器（进入即登记，外组先于内组）；
/// 形参 `nested`：是否处于嵌套子树内；
/// 形参 `anchor_after`：顶层组后随码元（码尾组为 `None`；嵌套子树内不适用）。
#[allow(clippy::too_many_arguments)]
fn build_group(
    mark: usize,
    content: &str,
    text_len: usize,
    ranges: &[MarkedRange],
    spans: &[Span],
    children: &[Vec<usize>],
    inserts: &[Vec<usize>],
    fragments: &mut Vec<QrFragment>,
    nested: bool,
    anchor_after: Option<u16>,
) -> String {
    let span = spans[mark];
    let kids = &children[mark];
    let in_group = &inserts[mark];
    let group_name = ranges[mark].group_name();
    let tier = ranges[mark].tier;
    let segment_text = slice_utf16(content, span.start, span.end);
    if in_group.is_empty() {
        if nested && kids.is_empty() {
            // 嵌套子树内的无子段内组：组体按档位生成；跨 * 的段改点号通配。
            register_fragment(fragments, &segment_text, span);
            if segment_text.contains('*') {
                return format!("{}.*)", fragment_group_open(group_name));
            }
            return fragment_group(group_name, tier, -1);
        }
        if !nested && kids.is_empty() {
            // 顶层无嵌套：组体按档位生成；R4 组后随可吞字面锚时按样例长度加上界。
            register_fragment(fragments, &segment_text, span);
            if segment_text.contains('*') {
                let bounded = anchor_after.is_some();
                let width = span.end.saturating_sub(span.start);
                return if bounded {
                    format!(
                        "{}.{})",
                        fragment_group_open(group_name),
                        quantifier_bound(width)
                    )
                } else {
                    format!("{}.*)", fragment_group_open(group_name))
                };
            }
            let bounded = anchor_after.is_some_and(|unit| tier_matches_unit(tier, unit));
            let max_len = if bounded {
                i64::try_from(span.end.saturating_sub(span.start)).unwrap_or(i64::MAX)
            } else {
                -1
            };
            return fragment_group(group_name, tier, max_len);
        }
    }
    // 组装形态（有子段或有前瞻插入）：未标记间隙按样例字面转义，前瞻段（零宽）与子段
    // （消费字符）按起点归并，位置相同时前瞻先行。
    register_fragment(fragments, &segment_text, span);
    let mut out = fragment_group_open(group_name);
    let mut render = |kind: MergeItemKind, index: usize| match kind {
        MergeItemKind::Lookahead => lookahead_fragment(
            index, content, text_len, ranges, spans, children, inserts, fragments,
        ),
        MergeItemKind::Child => build_group(
            index, content, text_len, ranges, spans, children, inserts, fragments, true, None,
        ),
    };
    merge_assemble(
        &mut out,
        content,
        spans,
        span.start,
        span.end,
        kids,
        in_group,
        escape_literal,
        &mut render,
    );
    out.push(')');
    out
}

/// 构造交叠段的前瞻捕获片段 `(?=(?<组名>捕获组))`。
///
/// 形参 `look`：交叠降级的前瞻段下标；
/// 形参 `content`：码全文；
/// 形参 `text_len`：码内容 UTF-16 码元长度；
/// 形参 `ranges`：全部标记区间；
/// 形参 `spans`：全部区间边界；
/// 形参 `children`：嵌套子段映射；
/// 形参 `inserts`：前瞻插入映射（递归透传）；
/// 形参 `fragments`：片段收集器。
#[allow(clippy::too_many_arguments)]
fn lookahead_fragment(
    look: usize,
    content: &str,
    text_len: usize,
    ranges: &[MarkedRange],
    spans: &[Span],
    children: &[Vec<usize>],
    inserts: &[Vec<usize>],
    fragments: &mut Vec<QrFragment>,
) -> String {
    let anchor_after = if spans[look].end < text_len {
        utf16_unit_at(content, spans[look].end)
    } else {
        None
    };
    let group = build_group(
        look,
        content,
        text_len,
        ranges,
        spans,
        children,
        inserts,
        fragments,
        false,
        anchor_after,
    );
    format!("(?={group})")
}

/// 登记片段：组号取左括号出现序（每次进入组时登记，外组先于内组）。
///
/// 形参 `fragments`：片段收集器；
/// 形参 `text`：片段原文；
/// 形参 `span`：片段区间。
fn register_fragment(fragments: &mut Vec<QrFragment>, text: &str, span: Span) -> usize {
    let group_no = fragments.len() + 1;
    fragments.push(QrFragment {
        text: text.to_owned(),
        group_no,
        start: span.start,
        end: span.end,
    });
    group_no
}

/// 捕获组头（开括号部分）：命名组 `(?<组名>` 或数字组 `(`。
///
/// 形参 `group_name`：命名捕获组名；`None`/空白 = 数字组。
fn fragment_group_open(group_name: Option<&str>) -> String {
    match group_name.filter(|name| !java_is_blank(name)) {
        Some(name) => format!("(?<{name}>"),
        None => "(".to_owned(),
    }
}

/// 顶层捕获组片段（档位 + 量词上界）。
///
/// 形参 `group_name`：命名捕获组名；`None` = 数字组；
/// 形参 `tier`：字符类型档位；
/// 形参 `max_len`：组体量词上界（样例捕获长度）；负数 = 不限（松捕获）。
fn fragment_group(group_name: Option<&str>, tier: ValueTier, max_len: i64) -> String {
    format!(
        "{}{})",
        fragment_group_open(group_name),
        tier_body(tier, max_len)
    )
}

/// 档位 -> 码段捕获组体（码内容无空白、`*` 为分隔符；松捕获允许空段）。
///
/// 形参 `tier`：字符类型档位；
/// 形参 `max_len`：组体量词上界；负数 = 不限。
fn tier_body(tier: ValueTier, max_len: i64) -> String {
    let body = match tier {
        ValueTier::Unrestricted => "[^\\*]",
        ValueTier::Numeric => "\\d",
        ValueTier::Alphanumeric => "[A-Za-z0-9]",
    };
    if max_len >= 0 {
        let width = usize::try_from(max_len).unwrap_or(0);
        format!("{body}{}", quantifier_bound(width))
    } else {
        format!("{body}*")
    }
}

/// `{1,N}` 量词文本（N 归一为至少 1，防脏调用产生非法量词）。
///
/// 形参 `max_len`：上界（码元宽度）。
fn quantifier_bound(max_len: usize) -> String {
    format!("{{1,{}}}", max_len.max(1))
}

/// 组体字符集是否可匹配指定码元（组后随吞入判定）。
///
/// 形参 `tier`：组体档位；
/// 形参 `unit`：组后随 UTF-16 码元。
fn tier_matches_unit(tier: ValueTier, unit: u16) -> bool {
    match tier {
        // [^\*]：除 * 分隔符外全部可吞入。
        ValueTier::Unrestricted => unit != u16::from(b'*'),
        ValueTier::Numeric => (u16::from(b'0')..=u16::from(b'9')).contains(&unit),
        ValueTier::Alphanumeric => is_ascii_alnum_unit(unit),
    }
}

/// 未标记间隙的字面转义：逐字符转义，不做折叠（间隙为结构性锚点）。
///
/// 形参 `sample`：间隙样例文本（可空）。
fn escape_literal(sample: &str) -> String {
    let mut escaped = String::with_capacity(sample.len());
    for ch in sample.chars() {
        escaped.push_str(&escape_char(ch));
    }
    escaped
}

/// 单字符正则转义：元字符反斜杠转义；控制字符与零宽/方向/软连字符输出
/// `\x{XX}` 可见转义；其余字符原样输出。
///
/// 不可见判定按源 `toCharArray()` 的 UTF-16 码元口径：补充平面码点（如变体选择符
/// VS17-256 U+E0100-E01EF）由两个代理码元组成，代理码元不命中不可见清单，原样输出
/// （不输出 `\x{E0100}`）。
///
/// 形参 `ch`：待转义字符。
fn escape_char(ch: char) -> String {
    let code = u32::from(ch);
    if code <= 0xFFFF && (is_iso_control(code) || is_invisible_format_char(code)) {
        return format!("\\x{{{code:02X}}}");
    }
    match ch {
        '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '^' | '$' | '|' => {
            format!("\\{ch}")
        }
        _ => ch.to_string(),
    }
}

/// 是否为 Java `Character.isISOControl` 码点范围（U+0000-001F、U+007F-009F）。
///
/// 形参 `code`：Unicode 码点。
fn is_iso_control(code: u32) -> bool {
    code <= 0x001F || (0x007F..=0x009F).contains(&code)
}

/// 全码回测闸门：统计正则在全部码内容上的命中条数。
///
/// 形参 `regex`：主表码规则正则；
/// 形参 `all_qr_contents`：模板图扫到的全部码内容。
/// 返回命中的码条数；`-1` = 正则非法，`0` = 合法未命中，`>1` = 歧义。
pub fn count_qr_hits<S: AsRef<str>>(regex: &str, all_qr_contents: &[S]) -> i32 {
    if java_is_blank(regex) {
        return 0;
    }
    let Ok(compiled) = JavaRegex::compile(regex) else {
        // 缺陷语义：-1 哨兵 = 正则非法（与 0=合法未命中区分）。
        return -1;
    };
    let hits = all_qr_contents
        .iter()
        .filter(|content| compiled.is_match(content.as_ref()))
        .count();
    i32::try_from(hits).unwrap_or(i32::MAX)
}

/// 对指定码内容提取各捕获组值（验证摘要与片段一致性比对用）。
///
/// 形参 `regex`：主表码规则正则；
/// 形参 `content`：码内容。
/// 返回首个命中的各捕获组值（无捕获组返回整段命中）；未命中或正则非法返回空列表。
pub fn extract_groups(regex: &str, content: &str) -> Vec<String> {
    if java_is_blank(regex) {
        return Vec::new();
    }
    let Ok(compiled) = JavaRegex::compile(regex) else {
        return Vec::new();
    };
    let Some(matched) = compiled.find(content) else {
        return Vec::new();
    };
    let group_count = compiled.capture_count();
    if group_count == 0 {
        return vec![matched.full().to_owned()];
    }
    (1..=group_count)
        .map(|group| matched.group(group).unwrap_or("").to_owned())
        .collect()
}

/// 净化码内容：剥离不可见且无业务意义的字符（控制/零宽/方向/软连字符），保留可见
/// 空白（NBSP/全角空格/Tab）、全角字符与 U+FFFD 替换字符。
///
/// 形参 `content`：扫码引擎原始内容。
pub fn sanitize_qr_content(content: &str) -> String {
    sanitize_qr_content_impl(Some(content))
}

#[cfg(test)]
mod tests {
    use ol_core::javacompat::regex::JavaRegex;

    use super::{
        InvalidMarkedRange, MarkedRange, QrComposition, QrFragment, compose_template_ranges,
        count_qr_hits, extract_groups, sanitize_qr_content,
    };
    use crate::rulegen::{FoldedRange, ValueTier};

    const QR1: &str = "*PMJD32C-13*1P*2PMJD32C-13*T2532-R812392.D2*Q721*TQ721*1BR812392.D2-R001";
    const QR2: &str =
        "*PZXMP6A17GQTA*1P*2PZXMP6A17GQTA*T2424-Q613593.D1*Q1000*TQ1000*1BQ613593.D1-R002";

    /// 构造命名标记区间。
    ///
    /// 形参 `start`：开始偏移；
    /// 形参 `end`：结束偏移；
    /// 形参 `text`：段文本；
    /// 形参 `name`：组名；
    /// 形参 `tier`：档位。
    fn named(start: usize, end: usize, text: &str, name: &str, tier: ValueTier) -> MarkedRange {
        MarkedRange::new(start, end, text)
            .expect("合法区间")
            .with_group_name(name)
            .with_tier(tier)
    }

    /// 按片段出现顺序构造数字组区间（游标式定位）。
    ///
    /// 形参 `content`：码内容；
    /// 形参 `fragments`：片段文本列表（按出现顺序）。
    fn ranges_of(content: &str, fragments: &[&str]) -> Vec<MarkedRange> {
        let mut ranges = Vec::new();
        let mut cursor = 0usize;
        for fragment in fragments {
            let index = content[cursor..]
                .find(fragment)
                .map(|offset| cursor + offset)
                .expect("片段属于码内容");
            ranges.push(
                MarkedRange::new(index, index + fragment.len(), *fragment).expect("合法区间"),
            );
            cursor = index + fragment.len();
        }
        ranges
    }

    /// 断言合成正则与组数。
    ///
    /// 形参 `content`：码内容；
    /// 形参 `ranges`：标记区间；
    /// 形参 `folds`：忽略区间；
    /// 形参 `expected`：期望正则；
    /// 形参 `fragment_count`：期望片段数。
    fn assert_composed(
        content: &str,
        ranges: &[MarkedRange],
        folds: &[FoldedRange],
        expected: &str,
        fragment_count: usize,
    ) -> QrComposition {
        let composed = compose_template_ranges(content, ranges, folds);
        assert_eq!(composed.regex(), expected, "码内容: {content:?}");
        assert_eq!(composed.fragments().len(), fragment_count);
        composed
    }

    /// 断言合成正则可编译、命中样例码且各组值恰为片段。
    ///
    /// 形参 `content`：样例码；
    /// 形参 `ranges`：标记区间；
    /// 形参 `expected`：组名到期望捕获值。
    fn assert_qr_invariant(content: &str, ranges: &[MarkedRange], expected: &[(&str, &str)]) {
        let composed = compose_template_ranges(content, ranges, &[]);
        let regex = JavaRegex::compile(composed.regex()).expect("合成正则可编译");
        let matched = regex
            .find(content)
            .unwrap_or_else(|| panic!("合成正则须命中样例码: {}", composed.regex()));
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
    fn should_compose_pure_literal_for_unmarked_parts() {
        let ranges = ranges_of(QR1, &["MJD32C-13", "2532", "721", "R812392.D2-R001"]);
        let composed = assert_composed(
            QR1,
            &ranges,
            &[],
            r"\*P([^\*]*)\*1P\*2PMJD32C-13\*T([^\*]{1,4})-R812392\.D2\*Q([^\*]*)\*TQ721\*1B([^\*]*)",
            4,
        );
        assert!(!composed.regex().contains(".*?"), "纯字面不产生惰性通配");
        assert_eq!(
            extract_groups(composed.regex(), QR1),
            vec!["MJD32C-13", "2532", "721", "R812392.D2-R001"]
        );
        assert_eq!(count_qr_hits(composed.regex(), &[QR1, QR2]), 1);
    }

    #[test]
    fn should_compose_named_nested_and_disjoint_groups() {
        let content = "1,CC570B680002,AWVS00505040220M00,JBT9";
        let composed = assert_composed(
            content,
            &[
                named(15, 27, "AWVS00505040", "lotno1", ValueTier::Unrestricted),
                named(16, 24, "WVS00505", "lotno2", ValueTier::Unrestricted),
            ],
            &[],
            "1,CC570B680002,(?<lotno1>A(?<lotno2>[^\\*]*)040)220M00,JBT9",
            2,
        );
        assert_eq!(composed.fragments()[0].text(), "AWVS00505040");
        assert_eq!(composed.fragments()[0].group_no(), 1);
        assert_eq!(composed.fragments()[1].text(), "WVS00505");
        assert_eq!(composed.fragments()[1].group_no(), 2);
        let regex = JavaRegex::compile(composed.regex()).expect("可编译");
        let matched = regex.find(content).expect("命中");
        assert_eq!(matched.group_named("lotno1"), Some("AWVS00505040"));
        assert_eq!(matched.group_named("lotno2"), Some("WVS00505"));

        assert_composed(
            content,
            &[
                named(15, 27, "AWVS00505040", "lotno1", ValueTier::Unrestricted),
                named(16, 24, "WVS00505", "lotno2", ValueTier::Unrestricted),
                named(34, 38, "JBT9", "sn1", ValueTier::Unrestricted),
            ],
            &[],
            "1,CC570B680002,(?<lotno1>A(?<lotno2>[^\\*]*)040)220M00,(?<sn1>[^\\*]*)",
            3,
        );
    }

    #[test]
    fn should_compose_user_nested_and_multi_level_groups() {
        let content = "XMP6A17GQTA";
        assert_composed(
            content,
            &[
                named(0, 9, "XMP6A17GQ", "lotno1", ValueTier::Unrestricted),
                named(3, 9, "6A17GQ", "lotno2", ValueTier::Unrestricted),
            ],
            &[],
            "(?<lotno1>XMP(?<lotno2>[^\\*]*))TA",
            2,
        );
        let composed = assert_composed(
            content,
            &[
                named(0, 9, "XMP6A17GQ", "g1", ValueTier::Unrestricted),
                named(2, 7, "P6A17", "g2", ValueTier::Unrestricted),
                named(3, 5, "6A", "g3", ValueTier::Unrestricted),
            ],
            &[],
            "(?<g1>XM(?<g2>P(?<g3>[^\\*]*)17)GQ)TA",
            3,
        );
        assert_eq!(composed.fragments()[2].group_no(), 3);
        let regex = JavaRegex::compile(composed.regex()).expect("可编译");
        let matched = regex.find(content).expect("命中");
        assert_eq!(matched.group_named("g1"), Some("XMP6A17GQ"));
        assert_eq!(matched.group_named("g2"), Some("P6A17"));
        assert_eq!(matched.group_named("g3"), Some("6A"));
    }

    #[test]
    fn should_apply_tier_to_top_level_and_nested_groups() {
        let content = "*A123*B456";
        assert_composed(
            content,
            &[named(1, 5, "A123", "seg1", ValueTier::Unrestricted)],
            &[],
            r"\*(?<seg1>[^\*]*)\*B456",
            1,
        );
        assert_composed(
            content,
            &[named(1, 5, "A123", "seg1", ValueTier::Numeric)],
            &[],
            r"\*(?<seg1>\d*)\*B456",
            1,
        );
        assert_composed(
            content,
            &[named(1, 5, "A123", "seg1", ValueTier::Alphanumeric)],
            &[],
            r"\*(?<seg1>[A-Za-z0-9]*)\*B456",
            1,
        );
        assert_composed(
            "XMP6A17GQTA",
            &[
                named(0, 9, "XMP6A17GQ", "lotno1", ValueTier::Numeric),
                named(3, 9, "6A17GQ", "lotno2", ValueTier::Numeric),
            ],
            &[],
            "(?<lotno1>XMP(?<lotno2>\\d*))TA",
            2,
        );
    }

    #[test]
    fn should_fold_ignored_ranges_and_keep_changed_codes_matching() {
        let range = named(1, 5, "A123", "seg1", ValueTier::Unrestricted);
        let composed = compose_template_ranges(
            "*A123B456C789*",
            std::slice::from_ref(&range),
            &[FoldedRange::new(5, 13)],
        );
        assert!(
            !composed.regex().contains("B456C789"),
            "忽略区间值不得字面固化"
        );
        assert!(composed.regex().contains("(?:.*?)"));
        assert_eq!(composed.fragments().len(), 1);
        let regex = JavaRegex::compile(composed.regex()).expect("可编译");
        let sample = regex.find("*A123B456C789*").expect("样例命中");
        assert_eq!(sample.group_named("seg1"), Some("A123"));
        let changed = regex.find("*A123XYZQW*").expect("换码仍命中");
        assert_eq!(changed.group_named("seg1"), Some("A123"));
        assert_composed("*ABC*", &[], &[FoldedRange::new(1, 4)], r"\*(?:.*?)\*", 0);
        assert_composed(
            "*A123B456C789*",
            &[named(1, 5, "A123", "seg1", ValueTier::Unrestricted)],
            &[FoldedRange::new(3, 9)],
            r"\*(?<seg1>[^\*]{1,4})B456C789\*",
            1,
        );
    }

    #[test]
    fn should_keep_partial_overlap_ranges_via_lookahead() {
        let composed = assert_composed(
            "*A123B456C789*",
            &[
                named(1, 11, "A123B456C7", "a1", ValueTier::Unrestricted),
                named(6, 13, "456C789", "b1", ValueTier::Unrestricted),
            ],
            &[],
            r"\*(?<a1>A123B(?=(?<b1>[^\*]*))456C7)89\*",
            2,
        );
        assert_eq!(composed.fragments()[0].group_no(), 1);
        assert_eq!(composed.fragments()[1].group_no(), 2);
        let regex = JavaRegex::compile(composed.regex()).expect("可编译");
        let matched = regex.find("*A123B456C789*").expect("命中");
        assert_eq!(matched.group_named("a1"), Some("A123B456C7"));
        assert_eq!(matched.group_named("b1"), Some("456C789"));
    }

    #[test]
    fn should_bound_group_body_when_followed_by_swallowable_literal() {
        let template = "*T2424-Q613593.D1*Q721*TQ721*1BQ613593.D1-R002";
        let ranges = ranges_of(template, &["2424", "721", "Q613593.D1-R002"]);
        let composed = assert_composed(
            template,
            &ranges,
            &[],
            r"\*T([^\*]{1,4})-Q613593\.D1\*Q([^\*]*)\*TQ721\*1B([^\*]*)",
            3,
        );
        let regex = JavaRegex::compile(composed.regex()).expect("可编译");
        let matched = regex.find(template).expect("命中");
        assert_eq!(matched.group(1), Some("2424"));
        assert_eq!(matched.group(2), Some("721"));
        assert_eq!(matched.group(3), Some("Q613593.D1-R002"));

        assert_composed(
            "*A123*B456",
            &ranges_of("*A123*B456", &["A123"]),
            &[],
            r"\*([^\*]*)\*B456",
            1,
        );
    }

    #[test]
    fn should_compose_dot_wildcard_for_segment_spans_star() {
        let content = "\u{001C}*PZXMP6A17GQTA*1P*2PZXMP6A17GQTA*T2424-Q613593.D1\
                       *Q1000*TQ1000*1BQ613593.D1-R002";
        let range = named(
            3,
            18,
            "ZXMP6A17GQTA*1P",
            "skucode1",
            ValueTier::Unrestricted,
        );
        let composed = compose_template_ranges(content, &[range], &[]);
        assert!(
            composed.regex().contains("(?<skucode1>.{1,15})"),
            "跨 * 段组体改点号通配并加上界: {}",
            composed.regex()
        );
        let regex = JavaRegex::compile(composed.regex()).expect("可编译");
        let matched = regex.find(content).expect("字面形态跨分隔符段仍须命中样例");
        assert_eq!(matched.group_named("skucode1"), Some("ZXMP6A17GQTA*1P"));
    }

    #[test]
    fn should_escape_control_zero_width_emoji_and_chinese() {
        assert_composed(
            "\u{001C}*A9B",
            &[named(3, 4, "9", "g1", ValueTier::Unrestricted)],
            &[],
            r"\x{1C}\*A(?<g1>[^\*]{1,1})B",
            1,
        );
        assert_composed(
            "A\u{200B}B123",
            &[named(3, 6, "123", "g1", ValueTier::Unrestricted)],
            &[],
            "A\\x{200B}B(?<g1>[^\\*]*)",
            1,
        );
        assert_composed(
            "*\u{1F600}A*",
            &[named(1, 3, "\u{1F600}", "g1", ValueTier::Unrestricted)],
            &[],
            r"\*(?<g1>[^\*]{1,2})A\*",
            1,
        );
        assert_composed(
            "批号A１B:123",
            &[named(2, 5, "A１B", "g1", ValueTier::Unrestricted)],
            &[],
            "批号(?<g1>[^\\*]{1,3}):123",
            1,
        );
        // 补充平面变体选择符原样输出；BMP 变体选择符仍 \x{FE0F}。
        let supplementary = format!("A{}B123", '\u{E0100}');
        assert_composed(
            &supplementary,
            &[named(4, 7, "123", "g1", ValueTier::Unrestricted)],
            &[],
            "A\u{E0100}B(?<g1>[^\\*]*)",
            1,
        );
        assert_composed(
            "A\u{FE0F}B123",
            &[named(3, 6, "123", "g1", ValueTier::Unrestricted)],
            &[],
            "A\\x{FE0F}B(?<g1>[^\\*]*)",
            1,
        );
        assert_composed("A.B+C[1]*Q", &[], &[], r"A\.B\+C\[1\]\*Q", 0);
        assert_composed(
            "*A123*B456*",
            &[named(0, 11, "*A123*B456*", "all1", ValueTier::Unrestricted)],
            &[],
            r"(?<all1>.*)",
            1,
        );
        assert_composed("", &[], &[], "", 0);
        assert_composed("*A123*B456", &[], &[], r"\*A123\*B456", 0);
        assert_composed(
            "*ABCDEF*",
            &[
                named(1, 7, "ABCDEF", "outer", ValueTier::Unrestricted),
                named(1, 7, "ABCDEF", "inner", ValueTier::Unrestricted),
            ],
            &[],
            r"\*(?<outer>(?<inner>[^\*]*))\*",
            2,
        );
    }

    #[test]
    fn should_reject_zero_or_negative_width_marked_range() {
        assert_eq!(
            MarkedRange::new(3, 3, "x"),
            Err(InvalidMarkedRange { start: 3, end: 3 })
        );
        let error = MarkedRange::new(5, 2, "x").expect_err("负宽区间");
        assert_eq!(error.start(), 5);
        assert_eq!(error.end(), 2);
        let message = error.to_string();
        assert!(message.contains('5') && message.contains('2'), "{message}");
        assert!(MarkedRange::new(3, 4, "x").is_ok());
    }

    #[test]
    fn should_count_hits_with_invalid_sentinel_and_extract_groups() {
        assert_eq!(count_qr_hits("(unclosed", &[QR1]), -1);
        assert_eq!(count_qr_hits("[invalid", &[QR1, QR2]), -1);
        assert_eq!(count_qr_hits("", &[QR1]), 0);
        assert_eq!(count_qr_hits("   ", &[QR1]), 0);
        assert_eq!(count_qr_hits("ZXMP6A17GQTA", &[QR1, QR2]), 1);
        assert_eq!(extract_groups("(unclosed", QR1), Vec::<String>::new());
        assert_eq!(extract_groups("[invalid", QR1), Vec::<String>::new());
        assert_eq!(extract_groups("", QR1), Vec::<String>::new());
        assert_eq!(extract_groups("NOPE", QR1), Vec::<String>::new());
        assert_eq!(extract_groups("ZXMP6A17GQTA", QR2), vec!["ZXMP6A17GQTA"]);

        let ambiguous = compose_template_ranges(
            QR1,
            &ranges_of(QR1, &["MJD32C-13", "2532", "721", "R812392.D2-R001"]),
            &[
                FoldedRange::new(17, 26),
                FoldedRange::new(32, 43),
                FoldedRange::new(51, 54),
            ],
        );
        assert_eq!(count_qr_hits(ambiguous.regex(), &[QR1, QR2]), 2);
    }

    #[test]
    fn should_sanitize_invisible_qr_characters() {
        assert_eq!(sanitize_qr_content("\u{001C}*P123"), "*P123");
        assert_eq!(sanitize_qr_content("\u{001D}\u{001E}\u{001F}A"), "A");
        assert_eq!(sanitize_qr_content("\u{FEFF}B77\u{007F}"), "B77");
        assert_eq!(sanitize_qr_content(""), "");
        assert_eq!(sanitize_qr_content("批号A１"), "批号A１");
        assert_eq!(
            sanitize_qr_content("A\u{200B}B\u{200C}C\u{200D}D\u{2060}E\u{FEFF}"),
            "ABCDE"
        );
        assert_eq!(
            sanitize_qr_content("\u{200E}X\u{200F}\u{202A}Y\u{202E}Z\u{2066}W\u{2069}"),
            "XYZW"
        );
        assert_eq!(sanitize_qr_content("AB\u{00AD}CD"), "ABCD");
        let visible = "A\u{00A0}B\u{3000}C\tD\u{FFFD}１";
        assert_eq!(sanitize_qr_content(visible), visible);
    }

    #[test]
    fn should_hold_compile_hit_and_exact_capture_invariants() {
        assert_qr_invariant(
            "*A12345456*B",
            &[
                named(2, 5, "123", "g1", ValueTier::Unrestricted),
                named(7, 10, "456", "g2", ValueTier::Unrestricted),
            ],
            &[("g1", "123"), ("g2", "456")],
        );
        assert_qr_invariant(
            "XMP6A17GQTA",
            &[
                named(0, 9, "XMP6A17GQ", "lotno1", ValueTier::Unrestricted),
                named(3, 9, "6A17GQ", "lotno2", ValueTier::Unrestricted),
            ],
            &[("lotno1", "XMP6A17GQ"), ("lotno2", "6A17GQ")],
        );
        assert_qr_invariant(
            "XMP6A17GQTA",
            &[
                named(0, 9, "XMP6A17GQ", "g1", ValueTier::Unrestricted),
                named(2, 7, "P6A17", "g2", ValueTier::Unrestricted),
                named(3, 5, "6A", "g3", ValueTier::Unrestricted),
            ],
            &[("g1", "XMP6A17GQ"), ("g2", "P6A17"), ("g3", "6A")],
        );
        assert_qr_invariant(
            "1,CC570B680002,AWVS00505040220M00,JBT9",
            &[
                named(15, 27, "AWVS00505040", "lotno1", ValueTier::Unrestricted),
                named(16, 24, "WVS00505", "lotno2", ValueTier::Unrestricted),
                named(34, 38, "JBT9", "sn1", ValueTier::Unrestricted),
            ],
            &[
                ("lotno1", "AWVS00505040"),
                ("lotno2", "WVS00505"),
                ("sn1", "JBT9"),
            ],
        );
        assert_qr_invariant(
            "*A123B456C789*",
            &[
                named(1, 11, "A123B456C7", "a1", ValueTier::Unrestricted),
                named(6, 13, "456C789", "b1", ValueTier::Unrestricted),
            ],
            &[("a1", "A123B456C7"), ("b1", "456C789")],
        );
    }

    #[test]
    fn should_expose_fragment_and_range_accessors() {
        let range = MarkedRange::new(1, 5, "A123")
            .expect("合法")
            .with_group_name("seg1")
            .with_tier(ValueTier::Numeric);
        assert_eq!(range.start(), 1);
        assert_eq!(range.end(), 5);
        assert_eq!(range.text(), "A123");
        assert_eq!(range.group_name(), Some("seg1"));
        assert_eq!(range.tier(), ValueTier::Numeric);
        assert_eq!(
            MarkedRange::new(0, 1, "x").expect("合法").group_name(),
            None
        );
        assert_eq!(
            MarkedRange::new(0, 1, "x").expect("合法").tier(),
            ValueTier::Unrestricted
        );

        let composed = QrComposition {
            regex: "X".to_owned(),
            fragments: vec![QrFragment {
                text: "Y".to_owned(),
                group_no: 1,
                start: 0,
                end: 1,
            }],
        };
        assert_eq!(composed.regex(), "X");
        assert_eq!(composed.fragments()[0].text(), "Y");
        assert_eq!(composed.fragments()[0].group_no(), 1);
        assert_eq!(composed.fragments()[0].start(), 0);
        assert_eq!(composed.fragments()[0].end(), 1);
        assert_eq!(
            InvalidMarkedRange { start: 1, end: 0 }.to_string(),
            "标记区间必须满足 start < end:start=1, end=0"
        );
    }
}
