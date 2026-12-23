//! 字面量锚点提取与模板粗筛。
//!
//! 核心逻辑：从模板主匹配规则的正则中提取最长连续字面量片段作为粗筛锚点，
//! 扫描遇元字符或转义序列断开当前片段，`(?` 分组构造按语法前缀整体跳过
//! （组名/旗标等语法字符不进入锚点，后顾与组内内容继续按字面量扫描）；
//! 粗筛按锚点 bigram 在 OCR 全文 n-gram 中的包含系数是否达到阈值筛选模板，
//! 无主规则、主规则空白或锚点过短的模板保守保留，避免假阴性。
//! 设计意图：纯函数无状态，扫描按 UTF-16 码元推进，逐项对齐源项目 `OcrService`
//! 的锚点提取与粗筛判定。

use std::collections::BTreeSet;

use crate::javacompat::str::java_is_blank;
use crate::model::label::OcrLabelTpl;
use crate::rule::fuzzy::{DEFAULT_NGRAM_N, Gram, n_gram_containment_sets, n_grams};

/// 可用锚点的最小长度（按 UTF-16 码元计）。
pub const MIN_ANCHOR_LEN: usize = 2;

/// 粗筛锚点 n-gram 包含系数阈值。
pub const PREFILTER_THRESHOLD: f64 = 0.5;

/// 候选模板数超过该阈值时调用方启用并行打分。
pub const PARALLEL_THRESHOLD: usize = 8;

/// 正则模式缓存容量上限。
pub const PATTERN_CACHE_MAX_SIZE: usize = 16384;

/// 从正则模式中提取最长的连续字面量片段，作为粗筛锚点。
///
/// 遇正则元字符或转义序列 `\x` 即断开当前片段，取所有片段中最长者（等长保留先出现者）；
/// `(?` 分组构造先整体跳过语法前缀，内容继续按字面量扫描。
///
/// 形参 `pattern`：正则模式；无字面量片段时返回空串。
#[must_use]
pub fn extract_literal_anchor(pattern: &str) -> String {
    let units: Vec<u16> = pattern.encode_utf16().collect();
    let len = units.len();
    let mut best: Vec<u16> = Vec::new();
    let mut buf: Vec<u16> = Vec::new();
    let mut index = 0usize;
    while index < len {
        let current = units[index];
        // (? 分组构造：整体跳过语法前缀（组名/旗标等），内容继续按字面量扫描。
        if current == u16::from(b'(')
            && index + 1 < len
            && units[index + 1] == u16::from(b'?')
            && let Some(prefix_end) = group_prefix_end(&units, index)
        {
            flush_segment(&mut buf, &mut best);
            index = prefix_end;
            continue;
        }
        // 转义序列 \x：跳过两码元，断开当前片段。
        if current == u16::from(b'\\') && index + 1 < len {
            flush_segment(&mut buf, &mut best);
            index += 2;
            continue;
        }
        // 元字符：断开当前片段。
        if is_regex_metachar(current) {
            flush_segment(&mut buf, &mut best);
            index += 1;
            continue;
        }
        buf.push(current);
        index += 1;
    }
    flush_segment(&mut buf, &mut best);
    String::from_utf16_lossy(&best)
}

/// 判断模板识别匹配规则的字面量锚点在全文 n-gram 集合中包含达标，或无可用锚点（保守保留）。
///
/// 形参 `template`：标签模板（主匹配规则取自 `ocr_match_rule`）；
/// 形参 `text_grams`：预构建的 OCR 全文 n-gram 集合。
#[must_use]
pub fn template_matches_any_anchor(template: &OcrLabelTpl, text_grams: &BTreeSet<Gram>) -> bool {
    let Some(match_rule) = template.ocr_match_rule.as_deref() else {
        // 无文字轨主规则（纯码轨模板）无法粗筛，保守保留交精排。
        return true;
    };
    if java_is_blank(match_rule) {
        return true;
    }
    let anchor = extract_literal_anchor(match_rule);
    if anchor.encode_utf16().count() < MIN_ANCHOR_LEN {
        // 主规则全元字符，无可用字面量锚点，保守保留交精排。
        return true;
    }
    let anchor_grams = n_grams(Some(&anchor), DEFAULT_NGRAM_N, false);
    n_gram_containment_sets(text_grams, &anchor_grams) >= PREFILTER_THRESHOLD
}

/// 粗筛候选模板：保留锚点 n-gram 包含达标或无可用锚点的模板。
///
/// 形参 `templates`：启用模板池；
/// 形参 `ocr_text`：OCR 全文；空文本直接返回空候选（由调用方回退全量精排）。
#[must_use]
pub fn prefilter_candidates(templates: &[OcrLabelTpl], ocr_text: &str) -> Vec<OcrLabelTpl> {
    if ocr_text.is_empty() {
        return Vec::new();
    }
    // 全文 n-gram 集合构建一次，所有锚点复用。
    let text_grams = n_grams(Some(ocr_text), DEFAULT_NGRAM_N, false);
    templates
        .iter()
        .filter(|template| template_matches_any_anchor(template, &text_grams))
        .cloned()
        .collect()
}

/// 计算 `(?` 分组构造的语法前缀结束下标（不含），供字面量锚点扫描整体跳过。
///
/// 识别非捕获组/前瞻/负前瞻/原子组（前缀 3 码元）、后顾（前缀 4 码元，内容保留扫描）、
/// 命名组（跳过组名至 `>`）与内联旗标（`(?flags)` 跳过至 `)`、`(?flags:...)` 跳过至 `:`）；
/// 无法识别的构造返回 `None`，由调用方按普通元字符处理。全程只做有界下标推进。
///
/// 形参 `units`：正则模式的 UTF-16 码元序列；
/// 形参 `open`：左括号下标（其下一码元固定为 `?`）。
fn group_prefix_end(units: &[u16], open: usize) -> Option<usize> {
    let len = units.len();
    let mut j = open + 2;
    if j >= len {
        return None;
    }
    let current = units[j];
    // (?: / (?= / (?! / (?> : 前缀固定 3 码元。
    if current == u16::from(b':')
        || current == u16::from(b'=')
        || current == u16::from(b'!')
        || current == u16::from(b'>')
    {
        return Some(j + 1);
    }
    // (?<= / (?<!: 前缀 4 码元，后顾内容保留扫描；其余 (?<name> 跳过组名至 >（缺失则吞到末尾）。
    if current == u16::from(b'<') {
        let k = j + 1;
        if k < len && (units[k] == u16::from(b'=') || units[k] == u16::from(b'!')) {
            return Some(k + 1);
        }
        let close = units
            .get(k..)
            .and_then(|tail| tail.iter().position(|&unit| unit == u16::from(b'>')))
            .map(|offset| k + offset);
        return Some(match close {
            Some(index) => index + 1,
            None => len,
        });
    }
    // 内联旗标：(?flags) 无内容，(?flags:...) 内容保留扫描；旗标码元后必须是 ) 或 :。
    while j < len && is_inline_flag(units[j]) {
        j += 1;
    }
    if j < len && (units[j] == u16::from(b')') || units[j] == u16::from(b':')) {
        return Some(j + 1);
    }
    None
}

/// 判断 UTF-16 码元是否为内联旗标字符（`idmsuxU-`）。
///
/// 形参 `unit`：待判定的 UTF-16 码元。
fn is_inline_flag(unit: u16) -> bool {
    matches!(
        char::from_u32(u32::from(unit)),
        Some('i' | 'd' | 'm' | 's' | 'u' | 'x' | 'U' | '-')
    )
}

/// 判断 UTF-16 码元是否为正则元字符（`[](){}.*+?^$|`）。
///
/// 形参 `unit`：待判定的 UTF-16 码元。
fn is_regex_metachar(unit: u16) -> bool {
    matches!(
        char::from_u32(u32::from(unit)),
        Some('[' | ']' | '(' | ')' | '{' | '}' | '.' | '*' | '+' | '?' | '^' | '$' | '|')
    )
}

/// 把当前片段与最长片段比较：更长则替换，然后清空当前片段。
///
/// 形参 `buf`：当前累积片段（返回时为空）；
/// 形参 `best`：当前最长片段。
fn flush_segment(buf: &mut Vec<u16>, best: &mut Vec<u16>) {
    if buf.len() > best.len() {
        *best = std::mem::take(buf);
    } else {
        buf.clear();
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use crate::model::OcrLabelTpl;
    use crate::rule::fuzzy::{DEFAULT_NGRAM_N, n_grams};

    use super::{
        MIN_ANCHOR_LEN, PARALLEL_THRESHOLD, PATTERN_CACHE_MAX_SIZE, PREFILTER_THRESHOLD,
        extract_literal_anchor, prefilter_candidates, template_matches_any_anchor,
    };

    fn sample_template(code: &str, ocr_match_rule: Option<&str>) -> OcrLabelTpl {
        OcrLabelTpl {
            id: 1,
            code: code.to_owned(),
            name: code.to_owned(),
            image_path: None,
            priority: 1,
            enabled: true,
            ocr_match_rule: ocr_match_rule.map(str::to_owned),
            qrcode_match_rule: None,
            qrcode_content_sanitize: None,
            remark: None,
            created_by: "system".to_owned(),
            created_at: "2026-12-21 10:00:00".to_owned(),
            updated_by: "system".to_owned(),
            updated_at: "2026-12-21 10:00:00".to_owned(),
            rules: Vec::new(),
            sups: Vec::new(),
        }
    }

    #[test]
    fn should_extract_prefix_when_named_group_present() {
        assert_eq!(extract_literal_anchor("批号[：:]\\s*(?<b>\\S+)"), "批号");
    }

    #[test]
    fn should_skip_non_capturing_prefix() {
        assert_eq!(extract_literal_anchor("(?:批号)[：:]\\s*(\\S+)"), "批号");
    }

    #[test]
    fn should_skip_lookahead_prefix() {
        assert_eq!(extract_literal_anchor("(?=批号)批号[：:]"), "批号");
    }

    #[test]
    fn should_skip_lookbehind_prefix_but_scan_its_content() {
        assert_eq!(extract_literal_anchor("(?<=前缀)批次[：:]"), "前缀");
    }

    #[test]
    fn should_skip_inline_flags_without_content() {
        assert_eq!(extract_literal_anchor("(?i)批号[：:]"), "批号");
    }

    #[test]
    fn should_skip_inline_flags_scope_prefix() {
        assert_eq!(extract_literal_anchor("(?i:批号)[：:]"), "批号");
    }

    #[test]
    fn should_return_empty_when_pattern_has_no_literal() {
        assert_eq!(extract_literal_anchor("(\\d+)"), "");
    }

    #[test]
    fn should_extract_longest_literal_anchor() {
        // 嵌套前瞻 + 命名组前缀整体跳过，只保留主字面量。
        assert_eq!(extract_literal_anchor("(?=(?<code>\\d{4}))ABC\\d+"), "ABC");
        // 字符类内语法字符不参与最长片段竞争（长度相等保留先出现片段）。
        assert_eq!(extract_literal_anchor("批号[:：]\\s*(\\w+)"), "批号");
        assert_eq!(extract_literal_anchor("[](){}.*+?^$|"), "");
        assert_eq!(extract_literal_anchor(""), "");

        // 转义序列 \x 跳过两码元并断开当前片段。
        assert_eq!(extract_literal_anchor("AB\\dCDE"), "CDE");
        assert_eq!(extract_literal_anchor("AB\\QCDE"), "CDE");
        // 末尾孤立反斜杠不构成转义，作为普通字面量累积。
        assert_eq!(extract_literal_anchor("AB\\"), "AB\\");

        // 原子组/负前瞻/负后顾前缀按固定长度跳过。
        assert_eq!(extract_literal_anchor("(?>AB)C"), "AB");
        assert_eq!(extract_literal_anchor("(?!AB)CDE"), "CDE");
        assert_eq!(extract_literal_anchor("(?<!AB)CDE"), "CDE");

        // 命名组跳过组名至 >，未闭合时吞到模式末尾。
        assert_eq!(extract_literal_anchor("(?<name>ABC)"), "ABC");
        assert_eq!(extract_literal_anchor("(?<nameABC"), "");

        // 内联旗标支持全部旗标字符与 - 组合，无内容跳过至 )，带作用域跳过至 :。
        assert_eq!(extract_literal_anchor("(?idmsuxU-)ABC"), "ABC");
        assert_eq!(extract_literal_anchor("(?i-m:AB)C"), "AB");
        // 非旗标字符的 (? 按普通元字符处理，后续字母按字面量扫描。
        assert_eq!(extract_literal_anchor("(?xyz)ABCD"), "ABCD");
        assert_eq!(extract_literal_anchor("(?xyz)"), "xyz");
        // 不与 (? 构成分组前缀的普通左括号直接断开。
        assert_eq!(extract_literal_anchor("(ABC)DEF"), "ABC");
        // 等长片段取先出现者。
        assert_eq!(extract_literal_anchor("(?<=AB)CD"), "AB");
        // 非 BMP 字符按 UTF-16 码元参与长度比较。
        assert_eq!(extract_literal_anchor("😀AB"), "😀AB");
        assert_eq!(extract_literal_anchor("(?<=😀)AB"), "😀");
    }

    #[test]
    fn should_match_template_anchor_containment_for_prefilter() {
        assert_eq!(MIN_ANCHOR_LEN, 2);
        assert_eq!(PREFILTER_THRESHOLD, 0.5);
        assert_eq!(PARALLEL_THRESHOLD, 8);
        assert_eq!(PATTERN_CACHE_MAX_SIZE, 16384);

        let text_grams = n_grams(Some("批号123ABC"), DEFAULT_NGRAM_N, false);
        // 无主规则或空白主规则保守保留。
        assert!(template_matches_any_anchor(
            &sample_template("NONE", None),
            &BTreeSet::new()
        ));
        assert!(template_matches_any_anchor(
            &sample_template("BLANK", Some("  ")),
            &BTreeSet::new()
        ));
        // 锚点长度不足 2（全元字符/单字）保守保留。
        assert!(template_matches_any_anchor(
            &sample_template("EMPTY", Some("(\\d+)")),
            &BTreeSet::new()
        ));
        assert!(template_matches_any_anchor(
            &sample_template("SHORT", Some("A\\d+")),
            &BTreeSet::new()
        ));
        // 锚点 bigram 包含系数达 0.5 保留；低于 0.5 丢弃。
        assert!(template_matches_any_anchor(
            &sample_template("HIT", Some("批号\\d+")),
            &text_grams
        ));
        assert!(template_matches_any_anchor(
            &sample_template("HALF", Some("ABCDE")),
            &text_grams
        ));
        assert!(!template_matches_any_anchor(
            &sample_template("MISS", Some("ABCXYZ")),
            &text_grams
        ));
    }

    #[test]
    fn should_prefilter_candidates_preserving_order() {
        let templates = vec![
            sample_template("HIT", Some("批号\\d+")),
            sample_template("MISS", Some("ABCXYZ")),
            sample_template("NONE", None),
            sample_template("BLANK", Some(" ")),
            sample_template("SHORT", Some("(\\d+)")),
        ];
        let codes: Vec<String> = prefilter_candidates(&templates, "批号123ABC")
            .into_iter()
            .map(|template| template.code)
            .collect();
        assert_eq!(codes, vec!["HIT", "NONE", "BLANK", "SHORT"]);

        // 空 OCR 全文无锚点可匹配，直接返回空候选。
        assert!(prefilter_candidates(&templates, "").is_empty());
    }
}
