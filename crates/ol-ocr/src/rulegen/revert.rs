//! 忽略区间回显反解器（对齐源 `IgnoredRangeReverter`）。
//!
//! 核心逻辑：保存的主规则正则中，忽略通配标记与值容忍折叠统一折叠为非捕获通配，
//! 回显时无法直接取区间——把顶层白名单通配形态逐个替换为贪婪临时命名组
//! `(?<dynN>.*)`/`(?<dynN>.+)`，用改造正则匹配源文本，各临时组的捕获区间即忽略区间
//! （UTF-16 码元）。白名单按长度优先（先长后短防子串误吞）：`(?:.*?)`、`(?:.+?)`、
//! `.*?`、`.+?`、`.*`、`.+`；转义对整体跳过、字符类整段跳过、括号深度 > 0（组体内）
//! 不替换，避免段组体与前瞻内部通配被误伤。
//! 设计意图：近似反解为已确认产品决策——歧义场景取贪婪解可能偏大或吞入衔接空白，
//! 不影响正则行为与提取语义，用户可重新拖选校正；反解区间直接供模型回显注册
//! （段优先互斥）。

use ol_core::javacompat::regex::JavaRegex;
use ol_core::javacompat::str::java_is_blank;

use super::segment::FoldedRange;

/// 白名单通配命中（原形态推进长度 + 改造命名组文本）。
struct WildcardHit {
    /// 命中的白名单形态字面字节长度（扫描推进步长）。
    length: usize,
    /// 改造后的贪婪命名组文本。
    replacement: String,
}

/// 从合成正则反解忽略通配区间。
///
/// 形参 `regex`：合成正则（可含白名单通配形态）；
/// 形参 `source_text`：源文本（行展示文本/选中码内容，反解区间即该坐标系）。
/// 返回忽略区间列表（按正则中出现顺序）；无白名单通配/编译失败/不命中为空。
pub fn revert_ignored_ranges(regex: &str, source_text: &str) -> Vec<FoldedRange> {
    if regex.is_empty() || java_is_blank(regex) {
        return Vec::new();
    }
    let bytes = regex.as_bytes();
    let mut rebuilt = String::with_capacity(regex.len() + 16);
    let mut wildcard_seq = 0usize;
    let mut depth = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'\\' {
            // 转义对整体跳过：防 \. 后随量词被误判为裸通配。
            let rest = &regex[index + 1..];
            let end = match rest.chars().next() {
                Some(ch) => index + 1 + ch.len_utf8(),
                None => regex.len(),
            };
            rebuilt.push_str(&regex[index..end]);
            index = end;
            continue;
        }
        if byte == b'[' {
            // 字符类整段跳过：内部 .*? 为字面成员。
            let close = end_of_char_class(regex, index);
            rebuilt.push_str(&regex[index..close]);
            index = close;
            continue;
        }
        if depth == 0
            && let Some(hit) = wildcard_group_at(regex, index, wildcard_seq)
        {
            rebuilt.push_str(&hit.replacement);
            index += hit.length;
            wildcard_seq += 1;
            continue;
        }
        if byte == b'(' {
            depth += 1;
        } else if byte == b')' && depth > 0 {
            depth -= 1;
        }
        let Some(ch) = regex[index..].chars().next() else {
            break;
        };
        rebuilt.push(ch);
        index += ch.len_utf8();
    }
    if wildcard_seq == 0 {
        // 快速路径：无白名单通配（如纯手写未参与折叠的字面正则）。
        return Vec::new();
    }
    let Ok(compiled) = JavaRegex::compile(&rebuilt) else {
        // 组名冲突等怪异正则：跳过忽略区间回显（等同现状，无损）。
        return Vec::new();
    };
    let names = compiled.named_group_names();
    let Some(matched) = compiled.find(source_text) else {
        // 与段反解同前提：正则不命中源文本。
        return Vec::new();
    };
    let mut ranges = Vec::with_capacity(wildcard_seq);
    for sequence in 0..wildcard_seq {
        let name = format!("dyn{sequence}");
        if !names.contains(&name) {
            // \Q…\E 引用区等怪异正则下改造桩不产组：防御一律返回空。
            return Vec::new();
        }
        if let Some((start, end)) = matched.group_named_span(&name) {
            // 空捕获（可空通配匹配空，如空行折叠）跳过：该区域不注册忽略区间。
            if end > start {
                ranges.push(FoldedRange::new(start, end));
            }
        }
    }
    ranges
}

/// 在指定字节位置尝试匹配白名单通配并产出改造命名组（长度优先，先长后短）。
///
/// 形参 `regex`：被扫描正则；
/// 形参 `index`：当前扫描字节位置（必为字符边界，顶层）；
/// 形参 `wildcard_seq`：当前通配序号（组名 dynN）。
fn wildcard_group_at(regex: &str, index: usize, wildcard_seq: usize) -> Option<WildcardHit> {
    let rest = &regex[index..];
    let dynamic = |greedy_required: bool| {
        let quantifier = if greedy_required { ".+" } else { ".*" };
        format!("(?<dyn{wildcard_seq}>{quantifier})")
    };
    // 7 字符形态：统一折叠（可空）与开发期形态（非空），均改造为贪婪可空。
    if rest.starts_with("(?:.*?)") {
        return Some(WildcardHit {
            length: 7,
            replacement: dynamic(false),
        });
    }
    if rest.starts_with("(?:.+?)") {
        return Some(WildcardHit {
            length: 7,
            replacement: dynamic(false),
        });
    }
    // 3 字符裸惰性形态：可空改造贪婪可空，非空保持非空。
    if rest.starts_with(".*?") {
        return Some(WildcardHit {
            length: 3,
            replacement: dynamic(false),
        });
    }
    if rest.starts_with(".+?") {
        return Some(WildcardHit {
            length: 3,
            replacement: dynamic(true),
        });
    }
    // 2 字符裸贪婪形态：量词语义原样保留。
    if rest.starts_with(".*") {
        return Some(WildcardHit {
            length: 2,
            replacement: dynamic(false),
        });
    }
    if rest.starts_with(".+") {
        return Some(WildcardHit {
            length: 2,
            replacement: dynamic(true),
        });
    }
    None
}

/// 计算字符类的结束位置（开括号后首个未转义闭括号之后；未闭合吞到末尾）。
///
/// 形参 `regex`：被扫描正则；
/// 形参 `open`：字符类开括号字节位置。
fn end_of_char_class(regex: &str, open: usize) -> usize {
    let bytes = regex.as_bytes();
    let mut index = open + 1;
    while index < bytes.len() {
        match bytes[index] {
            // 字符类内转义（如 \] \-）：跳过反斜杠与下一字节；非 ASCII 续字节不等于
            // `]`/`\`，多跳少跳都不影响闭合括号定位。
            b'\\' => index += 2,
            b']' => return index + 1,
            _ => index += 1,
        }
    }
    regex.len()
}

#[cfg(test)]
mod tests {
    use super::revert_ignored_ranges;
    use crate::rulegen::regex_compose::{RangeMark, compose_named_ranges};
    use crate::rulegen::{FoldedRange, ValueTier};

    #[test]
    fn should_revert_composed_folds_between_anchors() {
        let line = "LOT:20260826:END";
        let regex = compose_named_ranges(
            line,
            &[RangeMark::new(0, 3, "lot1", ValueTier::Unrestricted)],
            &[FoldedRange::new(4, 12)],
        )
        .regex()
        .to_owned();
        assert_eq!(
            revert_ignored_ranges(&regex, line),
            vec![FoldedRange::new(4, 12)]
        );

        // 行尾折叠取贪婪解（惰性只吞 1 字符会严重失真）。
        let trailing = "SN:A123456";
        let regex = compose_named_ranges(
            trailing,
            &[RangeMark::new(0, 2, "sn1", ValueTier::Unrestricted)],
            &[FoldedRange::new(3, 10)],
        )
        .regex()
        .to_owned();
        assert_eq!(
            revert_ignored_ranges(&regex, trailing),
            vec![FoldedRange::new(3, 10)]
        );

        let leading = "Z12345:END";
        let regex = compose_named_ranges(leading, &[], &[FoldedRange::new(0, 5)])
            .regex()
            .to_owned();
        assert_eq!(
            revert_ignored_ranges(&regex, leading),
            vec![FoldedRange::new(0, 5)]
        );

        let multiple = "A12B34C";
        let regex = compose_named_ranges(
            multiple,
            &[],
            &[FoldedRange::new(1, 3), FoldedRange::new(4, 6)],
        )
        .regex()
        .to_owned();
        assert_eq!(
            revert_ignored_ranges(&regex, multiple),
            vec![FoldedRange::new(1, 3), FoldedRange::new(4, 6)]
        );
    }

    #[test]
    fn should_revert_whitelisted_wildcard_forms() {
        assert_eq!(
            revert_ignored_ranges("\\*A(?<seg1>[^\\*]*)\\*B(?:.*?)\\*C", "*A123*B456*C"),
            vec![FoldedRange::new(7, 10)]
        );
        assert_eq!(
            revert_ignored_ranges("PN[:：][\\s　]*.*?", "PN: ABC123"),
            vec![FoldedRange::new(4, 10)]
        );
        assert_eq!(
            revert_ignored_ranges("A(?:.+?)B", "AXB"),
            vec![FoldedRange::new(1, 2)]
        );
        assert_eq!(
            revert_ignored_ranges("PN:.*?X", "PN:ABX"),
            vec![FoldedRange::new(3, 5)]
        );
        assert_eq!(
            revert_ignored_ranges("PN:.+?X", "PN:ABX"),
            vec![FoldedRange::new(3, 5)]
        );
        assert_eq!(
            revert_ignored_ranges("PN:.*X", "PN:ABX"),
            vec![FoldedRange::new(3, 5)]
        );
        assert_eq!(
            revert_ignored_ranges("PN:.+X", "PN:ABX"),
            vec![FoldedRange::new(3, 5)]
        );
    }

    #[test]
    fn should_not_replace_inside_group_body_char_class_or_escape() {
        assert_eq!(
            revert_ignored_ranges("(?<g>.*)X.*?", "ABXCD"),
            vec![FoldedRange::new(3, 5)]
        );
        assert!(revert_ignored_ranges("\\*A(?<pn1>.*)\\*B", "*A123*B").is_empty());
        assert!(revert_ignored_ranges("[.*?]+", "a.b").is_empty());
        assert!(revert_ignored_ranges("A\\.*?B", "A.B").is_empty());
    }

    #[test]
    fn should_return_empty_for_defensive_paths() {
        assert!(revert_ignored_ranges("PN[:：]\\S+", "PN:ABC").is_empty());
        assert!(revert_ignored_ranges("", "ABC").is_empty());
        assert!(revert_ignored_ranges("   ", "ABC").is_empty());
        assert!(revert_ignored_ranges("(?<dyn0>1).*?", "x1").is_empty());
        assert!(revert_ignored_ranges("PN:.*?", "SN:ABC").is_empty());
        assert!(revert_ignored_ranges("(?:.*?)X", "X").is_empty());
        assert_eq!(
            revert_ignored_ranges(
                "\\*A(?<seg1>[^\\*]{1,3})(?:.*?)(?<seg2>[^\\*]{1,3})\\*B",
                "*A12345456*B"
            ),
            vec![FoldedRange::new(5, 9)]
        );
    }

    #[test]
    fn should_revert_utf16_offsets_for_emoji_and_chinese() {
        assert_eq!(
            revert_ignored_ranges("(?:.*?)X", "😀X"),
            vec![FoldedRange::new(0, 2)]
        );
        let line = "批号:A12B34";
        let regex = compose_named_ranges(line, &[], &[FoldedRange::new(3, 5)])
            .regex()
            .to_owned();
        assert_eq!(
            revert_ignored_ranges(&regex, line),
            vec![FoldedRange::new(3, 5)]
        );
    }
}
