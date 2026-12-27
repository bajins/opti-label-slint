//! 行轨/码轨共享的区间合成辅助（对齐源 `SegmentComposeSupport`）。
//!
//! 核心逻辑：区间关系分类与前瞻归属（start 升序、end 降序后判定包含/部分重叠）、
//! 忽略折叠区间预处理（排序、钳制与主流段重叠防御）、折叠输出（非捕获惰性通配
//! `(?:.*?)`）与组装归并（前瞻零宽段先于消费字符的子段）。两轨差异点由调用方注入：
//! 行轨间隙为归一转义并补可变空白衔接，码轨间隙为逐字符字面转义。
//! 设计意图：分类与归并只保留一份实现，避免行轨/码轨在嵌套、部分重叠与折叠组合下
//! 产生语义漂移；分类结果以输入下标表达，天然区分同区间复制段。

use ol_core::javacompat::str::Utf16Str;

use super::regex_compose::JOINER;
use super::segment::{FoldedRange, slice_utf16};

/// 区间段的最小边界形状（两轨标记段共享）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Span {
    /// 开始偏移（含，UTF-16 码元）。
    pub start: usize,
    /// 结束偏移（不含，UTF-16 码元）。
    pub end: usize,
}

impl Span {
    /// 构造区间。
    ///
    /// 形参 `start`：开始偏移（含）；
    /// 形参 `end`：结束偏移（不含）。
    pub(crate) const fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    /// 区间长度（码元数）。
    fn len(self) -> usize {
        self.end.saturating_sub(self.start)
    }
}

/// 区间关系分类结果（下标均指向输入段列表）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Classification {
    /// 顶层段（无外层包含，组装游标直接消费）。
    pub top_level: Vec<usize>,
    /// 主流段下标 -> 直接内段下标（包含关系嵌套）。
    pub children: Vec<Vec<usize>>,
    /// 主流段下标 -> 组内前瞻段下标（按起点升序）。
    pub inserts: Vec<Vec<usize>>,
}

/// 区间关系分类 + 前瞻归属（与源两轨共享算法同构）。
///
/// 排序后对每个段与全部已接受主流段判定：被包含则挂到最内层包含者（嵌套）；与主流段
/// 部分重叠且互不包含则降级为前瞻段；否则为顶层段。分类完成后前瞻段挂到包含其起点的
/// 最内层主流段。同区间多段按注册序形成嵌套链（复制段场景）。
///
/// 形参 `spans`：标记段区间列表（任意顺序）。
pub(crate) fn classify(spans: &[Span]) -> Classification {
    let mut order: Vec<usize> = (0..spans.len()).collect();
    order.sort_by(|&left, &right| {
        spans[left]
            .start
            .cmp(&spans[right].start)
            .then_with(|| spans[right].end.cmp(&spans[left].end))
    });
    let mut mainstream: Vec<usize> = Vec::new();
    let mut top_level: Vec<usize> = Vec::new();
    let mut children = vec![Vec::new(); spans.len()];
    let mut lookahead: Vec<usize> = Vec::new();
    for &mark in &order {
        let mark_span = spans[mark];
        let mut host: Option<usize> = None;
        let mut overlaps_mainstream = false;
        for &accepted in &mainstream {
            let accepted_span = spans[accepted];
            let accepted_contains =
                accepted_span.start <= mark_span.start && mark_span.end <= accepted_span.end;
            let mark_contains =
                mark_span.start <= accepted_span.start && accepted_span.end <= mark_span.end;
            if accepted_contains {
                // 取最内层包含者；同长（同区间复制链）取后处理者以形成正确嵌套链。
                if host.is_none_or(|current| accepted_span.len() <= spans[current].len()) {
                    host = Some(accepted);
                }
            } else if !mark_contains
                && accepted_span.start < mark_span.end
                && mark_span.start < accepted_span.end
            {
                overlaps_mainstream = true;
            }
        }
        if overlaps_mainstream {
            lookahead.push(mark);
            continue;
        }
        match host {
            Some(host) => children[host].push(mark),
            None => top_level.push(mark),
        }
        mainstream.push(mark);
    }
    let mut inserts = vec![Vec::new(); spans.len()];
    for look in lookahead {
        let look_start = spans[look].start;
        let mut owner: Option<usize> = None;
        for &main in &mainstream {
            let main_span = spans[main];
            if main_span.start <= look_start
                && look_start < main_span.end
                && owner.is_none_or(|current| main_span.len() < spans[current].len())
            {
                owner = Some(main);
            }
        }
        if let Some(owner) = owner {
            inserts[owner].push(look);
        }
    }
    Classification {
        top_level,
        children,
        inserts,
    }
}

/// 预处理忽略折叠区间：归一方向并钳制到 `[0, text_len]`，丢弃零宽/越界与主流段重叠
/// 的区间（模型层已保证互斥，此处为防御车道），结果按起点升序。
///
/// 形参 `folded_ranges`：忽略折叠区间（可乱序、可重叠）；
/// 形参 `top_level`：主流顶层段下标；
/// 形参 `spans`：全部标记段区间（与下标对应）；
/// 形参 `text_len`：文本 UTF-16 码元长度。
pub(crate) fn prepare_folds(
    folded_ranges: &[FoldedRange],
    top_level: &[usize],
    spans: &[Span],
    text_len: usize,
) -> Vec<FoldedRange> {
    let mut folds = Vec::new();
    for fold in folded_ranges {
        let start = fold.start.min(fold.end);
        let end = fold.end.max(fold.start).min(text_len);
        if start >= end {
            continue;
        }
        let overlaps = top_level
            .iter()
            .any(|&main| start < spans[main].end && end > spans[main].start);
        if !overlaps {
            folds.push(FoldedRange::new(start, end));
        }
    }
    folds.sort_by_key(|fold| fold.start);
    folds
}

/// 输出单个忽略折叠区间：区间前间隙由调用方转义后推进游标，本体输出非捕获惰性通配
/// `(?:.*?)`，游标推进到区间终点。行轨在折叠前边界非空白时补可变空白衔接。
///
/// 形参 `regex`：正则累积器；
/// 形参 `cursor`：主流游标（跨调用推进）；
/// 形参 `text`：源文本（供间隙切片）；
/// 形参 `fold`：忽略折叠区间；
/// 形参 `gap_escaper`：区间前间隙转义（行轨归一转义、码轨字面转义）；
/// 形参 `pad_joiner`：是否执行行轨「非空白边界补可变空白衔接」分支。
pub(crate) fn append_folded_regex<G: Fn(&str) -> String>(
    regex: &mut String,
    cursor: &mut usize,
    text: &str,
    fold: FoldedRange,
    gap_escaper: G,
    pad_joiner: bool,
) {
    if fold.start > *cursor {
        regex.push_str(&gap_escaper(&slice_utf16(text, *cursor, fold.start)));
        *cursor = fold.start;
    }
    if pad_joiner
        && !regex.is_empty()
        && fold.start > 0
        && !utf16_unit_at(text, fold.start - 1).is_some_and(is_blank_unit)
    {
        regex.push_str(JOINER);
    }
    regex.push_str("(?:.*?)");
    *cursor = fold.end;
}

/// 组装归并动作类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MergeItemKind {
    /// 组内前瞻段（零宽断言，游标不前进）。
    Lookahead,
    /// 消费字符的嵌套子段。
    Child,
}

/// 组装归并：前瞻段（零宽）与嵌套子段（消费字符）按起点归并，位置相同时前瞻先行；
/// 每段前与尾部剩余间隙由调用方转义。游标只前进不回退（防御分类缺陷下的重叠并列）。
///
/// 形参 `out`：组体正则累积器（调用方已写入组头开括号）；
/// 形参 `text`：源文本；
/// 形参 `spans`：全部标记段区间（与下标对应）；
/// 形参 `from`：组起点偏移（含，归并游标初值）；
/// 形参 `to`：组终点偏移（不含，尾部剩余间隙终点）；
/// 形参 `kids`：直接内段下标（按起点升序）；
/// 形参 `in_group`：组内前瞻段下标（按起点升序）；
/// 形参 `gap_escaper`：未标记间隙转义；
/// 形参 `render`：按动作类别渲染片段（前瞻/子段，调用方递归构造）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn merge_assemble<G, R>(
    out: &mut String,
    text: &str,
    spans: &[Span],
    from: usize,
    to: usize,
    kids: &[usize],
    in_group: &[usize],
    gap_escaper: G,
    render: &mut R,
) where
    G: Fn(&str) -> String,
    R: FnMut(MergeItemKind, usize) -> String,
{
    let mut cursor = from;
    let mut kid_index = 0usize;
    let mut insert_index = 0usize;
    while kid_index < kids.len() || insert_index < in_group.len() {
        let kid = kids.get(kid_index).copied();
        let insert = in_group.get(insert_index).copied();
        let take_insert = match (insert, kid) {
            (Some(_), None) => true,
            (Some(insert), Some(kid)) => spans[insert].start <= spans[kid].start,
            (None, Some(_)) => false,
            (None, None) => false,
        };
        if take_insert {
            let Some(insert) = insert else {
                break;
            };
            if spans[insert].start > cursor {
                out.push_str(&gap_escaper(&slice_utf16(
                    text,
                    cursor,
                    spans[insert].start,
                )));
            }
            out.push_str(&render(MergeItemKind::Lookahead, insert));
            cursor = cursor.max(spans[insert].start);
            insert_index += 1;
        } else {
            let Some(kid) = kid else {
                break;
            };
            if spans[kid].start > cursor {
                out.push_str(&gap_escaper(&slice_utf16(text, cursor, spans[kid].start)));
            }
            out.push_str(&render(MergeItemKind::Child, kid));
            cursor = cursor.max(spans[kid].end);
            kid_index += 1;
        }
    }
    out.push_str(&gap_escaper(&slice_utf16(text, cursor, cursor.max(to))));
}

/// 取文本指定 UTF-16 码元偏移处的码元（对齐 Java `String.charAt`）；越界返回 `None`。
///
/// 形参 `text`：源文本；
/// 形参 `offset`：码元偏移。
pub(crate) fn utf16_unit_at(text: &str, offset: usize) -> Option<u16> {
    Utf16Str::from_str(text).units().get(offset).copied()
}

/// 是否为行轨衔接空白（半角空格、ASCII 控制区 `\t..\r` 与全角空格 U+3000）。
///
/// 形参 `unit`：UTF-16 码元。
pub(crate) fn is_blank_unit(unit: u16) -> bool {
    unit == 0x20 || (0x09..=0x0D).contains(&unit) || unit == 0x3000
}

/// 是否为 ASCII 字母或数字码元（档位组体 `[A-Za-z0-9]`）。
///
/// 形参 `unit`：UTF-16 码元。
pub(crate) fn is_ascii_alnum_unit(unit: u16) -> bool {
    (u16::from(b'0')..=u16::from(b'9')).contains(&unit)
        || (u16::from(b'A')..=u16::from(b'Z')).contains(&unit)
        || (u16::from(b'a')..=u16::from(b'z')).contains(&unit)
}

/// 是否为 Java `\s` 空白成员（半角空格与 `\t..\r`；不含全角空格，可被 `\S` 吞入）。
///
/// 形参 `unit`：UTF-16 码元。
pub(crate) fn is_java_blank_unit(unit: u16) -> bool {
    unit == 0x20 || (0x09..=0x0D).contains(&unit)
}

/// 文本是否含行轨衔接空白字符（用于段文本空白感知组体判定）。
///
/// 形参 `text`：段文本。
pub(crate) fn contains_blank(text: &str) -> bool {
    text.chars().any(|ch| match u16::try_from(u32::from(ch)) {
        Ok(unit) => is_blank_unit(unit),
        Err(_) => false,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        MergeItemKind, Span, classify, contains_blank, is_blank_unit, is_java_blank_unit,
        merge_assemble, prepare_folds, utf16_unit_at,
    };
    use crate::rulegen::segment::FoldedRange;

    #[test]
    fn should_classify_containment_lookahead_and_folds() {
        // a1 [4,10) 与 b1 [8,16) 部分重叠：b1 降级前瞻挂到 a1。
        let spans = [Span::new(4, 10), Span::new(8, 16)];
        let classification = classify(&spans);
        assert_eq!(classification.top_level, vec![0]);
        assert!(classification.children[0].is_empty());
        assert_eq!(classification.inserts[0], vec![1]);

        // 同区间复制：先注册者为外层，后注册者为内层。
        let copies = [Span::new(0, 6), Span::new(0, 6)];
        let classification = classify(&copies);
        assert_eq!(classification.top_level, vec![0]);
        assert_eq!(classification.children[0], vec![1]);

        // 嵌套 + 不相交 + 折叠防御（零宽/越界/与顶层重叠均丢弃）。
        let nested = [Span::new(4, 16), Span::new(5, 8), Span::new(20, 22)];
        let classification = classify(&nested);
        assert_eq!(classification.top_level, vec![0, 2]);
        assert_eq!(classification.children[0], vec![1]);
        let folds = prepare_folds(
            &[
                FoldedRange::new(0, 3),
                FoldedRange::new(6, 12),
                FoldedRange::new(9, 9),
                FoldedRange::new(100, 120),
            ],
            &classification.top_level,
            &nested,
            24,
        );
        assert_eq!(folds, vec![FoldedRange::new(0, 3)]);
    }

    #[test]
    fn should_merge_lookahead_before_child_at_same_start() {
        let spans = [Span::new(0, 6), Span::new(2, 9), Span::new(2, 4)];
        let mut out = String::new();
        let mut render = |kind: MergeItemKind, index: usize| match kind {
            MergeItemKind::Lookahead => format!("<look:{index}>"),
            MergeItemKind::Child => format!("<kid:{index}>"),
        };
        // 同起点：前瞻先于消费字符的子段。
        merge_assemble(
            &mut out,
            "ABCDEFGH",
            &spans,
            0,
            6,
            &[2],
            &[1],
            |gap| format!("[{gap}]"),
            &mut render,
        );
        assert_eq!(out, "[AB]<look:1><kid:2>[EF]");
    }

    #[test]
    fn should_recognize_utf16_units_and_blank_classes() {
        assert_eq!(utf16_unit_at("A😀B", 1), Some(0xD83D));
        assert_eq!(utf16_unit_at("A😀B", 2), Some(0xDE00));
        assert_eq!(utf16_unit_at("A😀B", 3), Some(u16::from(b'B')));
        assert_eq!(utf16_unit_at("A😀B", 4), None);
        assert!(is_blank_unit(u16::from(b' ')));
        assert!(is_blank_unit(0x3000));
        assert!(is_java_blank_unit(u16::from(b'\t')));
        assert!(!is_java_blank_unit(0x3000));
        assert!(contains_blank("AB CD"));
        assert!(contains_blank("AB　CD"));
        assert!(!contains_blank("AB😀CD"));
    }
}
