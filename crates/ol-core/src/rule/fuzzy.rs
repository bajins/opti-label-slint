//! 模糊文本匹配工具（对齐 Java `FuzzyTextMatcher` 的 UTF-16 语义）。
//!
//! 核心逻辑：提供莱文斯坦距离与相似度、n-gram Jaccard 相似度与包含系数、
//! 锚点定位（精确与模糊滑动窗口）、锚点后/附近字段提取、启发式加权打分与布尔检索。
//! 设计意图：偏移、长度与截断均按 UTF-16 码元计算，大小写折叠使用 Locale.ROOT 语义，
//! 空白判定遵循 Java `Character.isWhitespace`，以便与源项目 Java 行为逐字一致。

use std::borrow::Cow;
use std::collections::BTreeSet;

use crate::javacompat::str::{Utf16Str, jaccard, java_is_whitespace, java_trim, to_lower_root};

/// 默认 n-gram 粒度：bigram，对中文相邻二字组合友好且兼顾区分度与鲁棒性。
pub const DEFAULT_NGRAM_N: usize = 2;

/// 以 UTF-16 码元序列表示的 n-gram。
pub type Gram = Vec<u16>;

/// 锚点在文本中的 UTF-16 码元定位结果。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AnchorSpot {
    /// 匹配子串起始码元下标（含）。
    pub start: usize,
    /// 匹配子串结束码元下标（不含）。
    pub end: usize,
    /// 匹配相似度，范围 `[0, 1]`，精确匹配为 `1.0`。
    pub similarity: f64,
}

impl AnchorSpot {
    /// 构造定位结果并校正越界值。
    ///
    /// 形参 `start`：起始下标，负数校正为 0。
    /// 形参 `end`：结束下标，小于起始下标时校正为起始下标。
    /// 形参 `similarity`：匹配相似度，钳制到 `[0, 1]`。
    pub fn new(start: i64, end: i64, similarity: f64) -> Self {
        let start = start.max(0);
        let end = end.max(start);
        Self {
            start: start as usize,
            end: end as usize,
            // clamp 对 NaN 保留原值，与 Java 比较式校正语义一致。
            similarity: similarity.clamp(0.0, 1.0),
        }
    }

    /// 返回匹配子串的 UTF-16 码元长度。
    pub fn length(&self) -> usize {
        self.end.saturating_sub(self.start)
    }
}

/// 启发式匹配词条：关键词及其命中权重与相似度阈值。
#[derive(Debug, Clone, PartialEq)]
pub struct HeuristicTerm {
    /// 关键词，空串视为无效条目。
    pub keyword: String,
    /// 命中贡献权重，负值校正为 0。
    pub weight: f64,
    /// 相似度阈值 `[0, 1]`，`>= 1.0` 走精确匹配。
    pub threshold: f64,
}

impl HeuristicTerm {
    /// 构造启发式词条并校正取值范围。
    ///
    /// 形参 `keyword`：关键词，可为 `&str` 或 `String`。
    /// 形参 `weight`：命中权重，负值校正为 0。
    /// 形参 `threshold`：相似度阈值，钳制到 `[0, 1]`。
    pub fn new(keyword: impl Into<String>, weight: f64, threshold: f64) -> Self {
        let weight = if weight < 0.0 { 0.0 } else { weight };
        Self {
            keyword: keyword.into(),
            weight,
            threshold: threshold.clamp(0.0, 1.0),
        }
    }

    /// 构造精确匹配词条（阈值固定为 `1.0`）。
    ///
    /// 形参 `keyword`：关键词。
    /// 形参 `weight`：命中权重，负值校正为 0。
    pub fn exact(keyword: impl Into<String>, weight: f64) -> Self {
        Self::new(keyword, weight, 1.0)
    }

    /// 构造模糊匹配词条。
    ///
    /// 形参 `keyword`：关键词。
    /// 形参 `weight`：命中权重，负值校正为 0。
    /// 形参 `threshold`：相似度阈值，钳制到 `[0, 1]`。
    pub fn fuzzy(keyword: impl Into<String>, weight: f64, threshold: f64) -> Self {
        Self::new(keyword, weight, threshold)
    }
}

/// 按 UTF-16 码元计算两串的莱文斯坦编辑距离。
///
/// 采用动态规划与滚动数组，空间复杂度为 `O(min(m, n))`。
///
/// 形参 `s1`：字符串一，`None` 视为空串。
/// 形参 `s2`：字符串二，`None` 视为空串。
/// 形参 `ignore_case`：为 `true` 时先按 Locale.ROOT 语义小写再比较。
pub fn levenshtein_distance(s1: Option<&str>, s2: Option<&str>, ignore_case: bool) -> usize {
    let first = s1.unwrap_or("");
    let second = s2.unwrap_or("");
    let (first, second): (Cow<'_, str>, Cow<'_, str>) = if ignore_case {
        (
            Cow::Owned(to_lower_root(first)),
            Cow::Owned(to_lower_root(second)),
        )
    } else {
        (Cow::Borrowed(first), Cow::Borrowed(second))
    };
    let first: Vec<u16> = first.encode_utf16().collect();
    let second: Vec<u16> = second.encode_utf16().collect();
    if first == second {
        return 0;
    }
    // 令较短串作为列方向，滚动数组空间收敛到 O(min(m, n))。
    let (short, long) = if first.len() <= second.len() {
        (first, second)
    } else {
        (second, first)
    };
    let n = short.len();
    let mut prev: Vec<usize> = (0..=n).collect();
    let mut curr = vec![0; n + 1];
    for (j, &long_unit) in long.iter().enumerate() {
        curr[0] = j + 1;
        for i in 1..=n {
            // 相同码元替换代价 0，否则为 1；curr[i-1]+1 为删除，prev[i]+1 为插入。
            let cost = usize::from(short[i - 1] != long_unit);
            curr[i] = (curr[i - 1] + 1).min(prev[i] + 1).min(prev[i - 1] + cost);
        }
        // 交换两行，下一轮复用。
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[n]
}

/// 按 UTF-16 码元计算两串的莱文斯坦相似度，归一化为 `1 - 距离 / 最长长度`。
///
/// 形参 `s1`：字符串一，`None` 视为空串。
/// 形参 `s2`：字符串二，`None` 视为空串。
/// 形参 `ignore_case`：为 `true` 时忽略大小写。
pub fn levenshtein_similarity(s1: Option<&str>, s2: Option<&str>, ignore_case: bool) -> f64 {
    let first = s1.unwrap_or("");
    let second = s2.unwrap_or("");
    let max_len = first
        .encode_utf16()
        .count()
        .max(second.encode_utf16().count());
    // 两空串视为完全相同，避免除零。
    if max_len == 0 {
        return 1.0;
    }
    let distance = levenshtein_distance(s1, s2, ignore_case);
    1.0 - distance as f64 / max_len as f64
}

/// 从 UTF-16 码元切片构建 n-gram 集合。
///
/// 短于 `n` 的非空切片整体作为单个 gram（对齐 Java `FuzzyTextMatcher.nGrams`）。
///
/// 形参 `units`：UTF-16 码元切片。
/// 形参 `n`：gram 粒度。
fn grams_from_units(units: &[u16], n: usize) -> BTreeSet<Gram> {
    if n == 0 || units.is_empty() {
        return BTreeSet::new();
    }
    if units.len() < n {
        return BTreeSet::from([units.to_vec()]);
    }
    units.windows(n).map(|window| window.to_vec()).collect()
}

/// 按 UTF-16 码元构建文本的 n-gram 集合。
///
/// 短于 `n` 的非空文本整体作为一个 gram；`None`、空文本或 `n == 0` 返回空集。
///
/// 形参 `text`：源文本。
/// 形参 `n`：gram 粒度。
/// 形参 `ignore_case`：为 `true` 时先按 Locale.ROOT 语义小写再切分。
pub fn n_grams(text: Option<&str>, n: usize, ignore_case: bool) -> BTreeSet<Gram> {
    let Some(text) = text else {
        return BTreeSet::new();
    };
    if n == 0 {
        return BTreeSet::new();
    }
    if ignore_case {
        let folded = to_lower_root(text);
        let units: Vec<u16> = folded.encode_utf16().collect();
        return grams_from_units(&units, n);
    }
    let units: Vec<u16> = text.encode_utf16().collect();
    grams_from_units(&units, n)
}

/// 计算两串 n-gram 集合的 Jaccard 相似度。
///
/// 两串 gram 集合均为空时返回 `1.0`；仅一侧为空时返回 `0.0`。
///
/// 形参 `a`：字符串一。
/// 形参 `b`：字符串二。
/// 形参 `n`：gram 粒度。
/// 形参 `ignore_case`：为 `true` 时忽略大小写。
pub fn n_gram_similarity(a: Option<&str>, b: Option<&str>, n: usize, ignore_case: bool) -> f64 {
    // jaccard 本身已覆盖双空为 1.0、单空为 0.0 的边界。
    jaccard(&n_grams(a, n, ignore_case), &n_grams(b, n, ignore_case))
}

/// 计算 anchor 的 n-gram 在 text 中的包含系数（非对称）。
///
/// 包含系数为 `|anchorGrams ∩ textGrams| / |anchorGrams|`。
///
/// 形参 `text`：目标文本。
/// 形参 `anchor`：锚点文本。
/// 形参 `n`：gram 粒度。
/// 形参 `ignore_case`：为 `true` 时忽略大小写。
pub fn n_gram_containment(
    text: Option<&str>,
    anchor: Option<&str>,
    n: usize,
    ignore_case: bool,
) -> f64 {
    n_gram_containment_sets(
        &n_grams(text, n, ignore_case),
        &n_grams(anchor, n, ignore_case),
    )
}

/// 计算预构建锚点 n-gram 集合在目标 n-gram 集合中的包含系数。
///
/// 形参 `text_grams`：预构建的目标文本 n-gram 集合。
/// 形参 `anchor_grams`：预构建的锚点 n-gram 集合。
pub fn n_gram_containment_sets(text_grams: &BTreeSet<Gram>, anchor_grams: &BTreeSet<Gram>) -> f64 {
    if anchor_grams.is_empty() || text_grams.is_empty() {
        return 0.0;
    }
    let hit = anchor_grams.intersection(text_grams).count();
    hit as f64 / anchor_grams.len() as f64
}

/// 在文本中定位多个锚点，按输入顺序返回每个锚点的最佳匹配位置。
///
/// 形参 `text`：目标文本，`None` 或空串返回空列表。
/// 形参 `anchors`：锚点关键词列表，空串锚点跳过。
/// 形参 `threshold`：相似度阈值 `[0, 1]`，`>= 1.0` 走精确匹配。
pub fn find_anchors(text: Option<&str>, anchors: &[String], threshold: f64) -> Vec<AnchorSpot> {
    let Some(text) = text.filter(|value| !value.is_empty()) else {
        return Vec::new();
    };
    anchors
        .iter()
        .filter(|anchor| !anchor.is_empty())
        .filter_map(|anchor| best_spot(text, anchor, threshold))
        .collect()
}

/// 在文本中定位单个锚点，返回最佳（最高相似度）匹配位置。
///
/// 形参 `text`：目标文本。
/// 形参 `anchor`：锚点关键词。
/// 形参 `threshold`：相似度阈值 `[0, 1]`，`>= 1.0` 走精确匹配。
pub fn find_first_anchor(text: Option<&str>, anchor: &str, threshold: f64) -> Option<AnchorSpot> {
    if anchor.is_empty() {
        return None;
    }
    let text = text.filter(|value| !value.is_empty())?;
    best_spot(text, anchor, threshold)
}

/// 在文本中查找与锚点相似度最高且达到阈值的子串窗口。
///
/// 形参 `text`：非空目标文本。
/// 形参 `anchor`：非空锚点关键词。
/// 形参 `threshold`：相似度阈值。
fn best_spot(text: &str, anchor: &str, threshold: f64) -> Option<AnchorSpot> {
    let text_units = Utf16Str::from_str(text);
    let anchor_units = Utf16Str::from_str(anchor);
    let anchor_len = anchor_units.len();
    let text_len = text_units.len();
    // 精确匹配快路径：阈值 >= 1.0 直接按 UTF-16 码元查找。
    if threshold >= 1.0 {
        let index = text_units.index_of(anchor)?;
        return Some(AnchorSpot::new(
            index as i64,
            (index + anchor_len) as i64,
            1.0,
        ));
    }
    let anchor_grams = n_grams(Some(anchor), DEFAULT_NGRAM_N, false);
    if anchor_grams.is_empty() {
        return None;
    }
    // 锚点长于全文时退化为整体 Jaccard 相似度比较。
    if anchor_len > text_len {
        let similarity = jaccard(&anchor_grams, &n_grams(Some(text), DEFAULT_NGRAM_N, false));
        return (similarity >= threshold).then(|| AnchorSpot::new(0, text_len as i64, similarity));
    }
    // 模糊滑动窗口：窗口长度为锚点长度 ± 25%，步长 1 扫描。
    let delta = (anchor_len / 4).max(1);
    let min_win = anchor_len.saturating_sub(delta).max(1);
    let max_win = text_len.min(anchor_len + delta);
    let units = text_units.units();
    let mut best: Option<AnchorSpot> = None;
    for win in min_win..=max_win {
        for start in 0..=(text_len - win) {
            // 直接在 UTF-16 码元切片上构建 gram，避免拆分代理对时产生替换字符。
            let similarity = jaccard(
                &anchor_grams,
                &grams_from_units(&units[start..start + win], DEFAULT_NGRAM_N),
            );
            if similarity >= threshold && best.is_none_or(|spot| similarity > spot.similarity) {
                let spot = AnchorSpot::new(start as i64, (start + win) as i64, similarity);
                // 撞到完全匹配立即返回，无需继续扫描。
                if similarity >= 1.0 {
                    return Some(spot);
                }
                best = Some(spot);
            }
        }
    }
    best
}

/// 定位锚点后提取首个连续非空白字段值。
///
/// 从锚点结束位置跳过 Java 空白与中英文冒号前缀，取连续非空白 token；
/// `max_len > 0` 时按 UTF-16 码元截断，结果经 Java `trim` 语义裁剪。
///
/// 形参 `text`：目标文本。
/// 形参 `anchor`：锚点关键词。
/// 形参 `max_len`：字段值最大长度，`<= 0` 表示不截断。
/// 形参 `threshold`：相似度阈值 `[0, 1]`，`>= 1.0` 走精确匹配。
pub fn extract_after_anchor(
    text: Option<&str>,
    anchor: &str,
    max_len: i32,
    threshold: f64,
) -> Option<String> {
    let text = text.filter(|value| !value.is_empty())?;
    let spot = find_first_anchor(Some(text), anchor, threshold)?;
    extract_value(text, spot.end, max_len)
}

/// 从指定 UTF-16 码元偏移提取字段值。
///
/// 形参 `text`：目标文本。
/// 形参 `from`：起始码元偏移（锚点结束位置）。
/// 形参 `max_len`：字段值最大长度，`<= 0` 表示不截断。
fn extract_value(text: &str, from: usize, max_len: i32) -> Option<String> {
    let units: Vec<u16> = text.encode_utf16().collect();
    let len = units.len();
    let mut index = from;
    // 跳过分隔符前缀：Java 空白与中英文冒号。
    while index < len && is_prefix_delim(units[index]) {
        index += 1;
    }
    if index >= len {
        return None;
    }
    let start = index;
    // 取连续非空白码元作为字段值，遇 Java 空白停止。
    while index < len && !is_java_whitespace_unit(units[index]) {
        index += 1;
    }
    let limit = if max_len > 0 {
        index.min(start + max_len as usize)
    } else {
        index
    };
    let value = String::from_utf16_lossy(&units[start..limit]);
    let trimmed = java_trim(&value);
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// 判断 UTF-16 码元是否为锚点后的分隔符前缀。
///
/// 分隔符为 Java 空白或中英文冒号。
///
/// 形参 `unit`：待判定的 UTF-16 码元。
fn is_prefix_delim(unit: u16) -> bool {
    unit == u16::from(b':') || unit == '：' as u16 || is_java_whitespace_unit(unit)
}

/// 判断 UTF-16 码元是否为 Java 语义空白，代理码元视为非空白。
///
/// 形参 `unit`：待判定的 UTF-16 码元。
fn is_java_whitespace_unit(unit: u16) -> bool {
    char::from_u32(u32::from(unit)).is_some_and(java_is_whitespace)
}

/// 定位锚点并提取其前后指定码元范围的窗口文本。
///
/// 窗口起止按 UTF-16 码元计算并裁剪到文本边界，结果经 Java `trim` 语义裁剪；
/// 定位成功时即便裁剪结果为空串也返回 `Some`。
///
/// 形参 `text`：目标文本。
/// 形参 `anchor`：锚点关键词。
/// 形参 `window_before`：锚点起始向前取的码元数，`<= 0` 不向前取。
/// 形参 `window_after`：锚点结束向后取的码元数，`<= 0` 不向后取。
/// 形参 `threshold`：相似度阈值 `[0, 1]`，`>= 1.0` 走精确匹配。
pub fn extract_near_anchor(
    text: Option<&str>,
    anchor: &str,
    window_before: i32,
    window_after: i32,
    threshold: f64,
) -> Option<String> {
    let text = text.filter(|value| !value.is_empty())?;
    let spot = find_first_anchor(Some(text), anchor, threshold)?;
    let units = Utf16Str::from_str(text);
    let before = window_before.max(0) as usize;
    let after = window_after.max(0) as usize;
    let start = spot.start.saturating_sub(before);
    let end = spot.end.saturating_add(after).min(units.len());
    let window = units.slice(start, end);
    Some(java_trim(&window).to_owned())
}

/// 对文本按词条列表做启发式加权打分。
///
/// 每个词条以自身阈值调用锚点定位，命中则累加权重；空关键词词条跳过。
///
/// 形参 `text`：目标文本。
/// 形参 `terms`：启发式词条列表。
pub fn heuristic_score(text: Option<&str>, terms: &[HeuristicTerm]) -> f64 {
    let Some(text) = text.filter(|value| !value.is_empty()) else {
        return 0.0;
    };
    terms
        .iter()
        .filter(|term| !term.keyword.is_empty())
        .filter(|term| find_first_anchor(Some(text), &term.keyword, term.threshold).is_some())
        .map(|term| term.weight)
        .sum()
}

/// 判断文本是否全部包含给定精确关键词（AND 逻辑）。
///
/// 形参 `text`：目标文本。
/// 形参 `terms`：关键词列表，空列表返回 `false`，任一词为空串返回 `false`。
/// 形参 `ignore_case`：为 `true` 时按 Locale.ROOT 语义忽略大小写。
pub fn contains_all(text: Option<&str>, terms: &[String], ignore_case: bool) -> bool {
    let Some(text) = text else {
        return false;
    };
    if terms.is_empty() {
        return false;
    }
    let haystack: Cow<'_, str> = if ignore_case {
        Cow::Owned(to_lower_root(text))
    } else {
        Cow::Borrowed(text)
    };
    terms.iter().all(|term| {
        if term.is_empty() {
            return false;
        }
        let needle: Cow<'_, str> = if ignore_case {
            Cow::Owned(to_lower_root(term))
        } else {
            Cow::Borrowed(term.as_str())
        };
        haystack.contains(needle.as_ref())
    })
}

/// 判断文本是否任一包含给定精确关键词（OR 逻辑）。
///
/// 形参 `text`：目标文本。
/// 形参 `terms`：关键词列表，空列表返回 `false`，空串词跳过。
/// 形参 `ignore_case`：为 `true` 时按 Locale.ROOT 语义忽略大小写。
pub fn contains_any(text: Option<&str>, terms: &[String], ignore_case: bool) -> bool {
    let Some(text) = text else {
        return false;
    };
    if terms.is_empty() {
        return false;
    }
    let haystack: Cow<'_, str> = if ignore_case {
        Cow::Owned(to_lower_root(text))
    } else {
        Cow::Borrowed(text)
    };
    terms.iter().any(|term| {
        if term.is_empty() {
            return false;
        }
        let needle: Cow<'_, str> = if ignore_case {
            Cow::Owned(to_lower_root(term))
        } else {
            Cow::Borrowed(term.as_str())
        };
        haystack.contains(needle.as_ref())
    })
}

/// 判断文本是否全部模糊包含给定关键词（模糊 AND 逻辑）。
///
/// 每个关键词用锚点定位按相似度阈值判定，全部命中才算通过。
///
/// 形参 `text`：目标文本。
/// 形参 `terms`：关键词列表，空列表或任一词为空串返回 `false`。
/// 形参 `threshold`：相似度阈值 `[0, 1]`，`>= 1.0` 走精确匹配。
pub fn contains_all_fuzzy(text: Option<&str>, terms: &[String], threshold: f64) -> bool {
    let Some(text) = text else {
        return false;
    };
    if terms.is_empty() {
        return false;
    }
    terms
        .iter()
        .all(|term| !term.is_empty() && find_first_anchor(Some(text), term, threshold).is_some())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use sha2::{Digest, Sha256};

    use super::{
        AnchorSpot, DEFAULT_NGRAM_N, Gram, HeuristicTerm, contains_all, contains_all_fuzzy,
        contains_any, extract_after_anchor, extract_near_anchor, find_anchors, find_first_anchor,
        heuristic_score, levenshtein_distance, levenshtein_similarity, n_gram_containment,
        n_gram_containment_sets, n_gram_similarity, n_grams,
    };

    const DOUBLE_TOLERANCE: f64 = 1e-9;

    fn assert_close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < DOUBLE_TOLERANCE,
            "actual {actual} not close to expected {expected}"
        );
    }

    fn assert_spot(actual: AnchorSpot, start: usize, end: usize, similarity: f64) {
        assert_eq!(actual.start, start);
        assert_eq!(actual.end, end);
        assert_close(actual.similarity, similarity);
    }

    fn grams_of(items: &[&str]) -> BTreeSet<Gram> {
        items
            .iter()
            .map(|item| item.encode_utf16().collect())
            .collect()
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    fn sha256_hex(input: &str) -> String {
        crate::hex::encode_lower(&Sha256::digest(input.as_bytes()))
    }

    fn java_double_string(value: f64) -> String {
        // Java `Double.toString` 对整数取值的浮点保留 `.0`，其余最短表示与 Rust 一致。
        if value.fract() == 0.0 {
            format!("{value:.1}")
        } else {
            value.to_string()
        }
    }

    #[test]
    fn should_clamp_start_to_zero_when_negative() {
        let spot = AnchorSpot::new(-5, 2, 0.8);
        assert_spot(spot, 0, 2, 0.8);
    }

    #[test]
    fn should_clamp_end_to_start_when_end_less_than_start() {
        let spot = AnchorSpot::new(3, 1, 0.5);
        assert_spot(spot, 3, 3, 0.5);
    }

    #[test]
    fn should_clamp_similarity_when_out_of_range() {
        assert_spot(AnchorSpot::new(0, 1, -0.5), 0, 1, 0.0);
        assert_spot(AnchorSpot::new(0, 1, 1.5), 0, 1, 1.0);
    }

    #[test]
    fn should_return_length_when_spot_valid() {
        assert_eq!(AnchorSpot::new(2, 5, 1.0).length(), 3);
        assert_eq!(AnchorSpot::new(0, 0, 0.0).length(), 0);
    }

    #[test]
    fn should_clamp_term_fields_when_constructing() {
        let empty = HeuristicTerm::new("", 1.0, 0.8);
        assert_eq!(empty.keyword, "");
        let negative = HeuristicTerm::new("kw", -2.0, 0.8);
        assert_eq!(negative.weight, 0.0);
        assert_eq!(negative.threshold, 0.8);
        assert_eq!(HeuristicTerm::fuzzy("kw", 1.0, -0.5).threshold, 0.0);
        assert_eq!(HeuristicTerm::fuzzy("kw", 1.0, 2.0).threshold, 1.0);
    }

    #[test]
    fn should_set_threshold_to_one_when_exact_term() {
        let term = HeuristicTerm::exact("kw", 2.0);
        assert_eq!(term.keyword, "kw");
        assert_eq!(term.weight, 2.0);
        assert_eq!(term.threshold, 1.0);
    }

    #[test]
    fn should_pass_threshold_when_fuzzy_term() {
        assert_eq!(HeuristicTerm::fuzzy("kw", 2.0, 0.8).threshold, 0.8);
    }

    #[test]
    fn should_compute_levenshtein_with_utf16_and_case() {
        assert_eq!(
            levenshtein_distance(Some("kitten"), Some("sitting"), false),
            3
        );
        assert_eq!(levenshtein_similarity(Some(""), Some(""), false), 1.0);
        // 非 BMP 字符按 UTF-16 代理对计为 2 个码元，总长 3。
        assert_eq!(levenshtein_distance(Some("😀a"), Some("😀b"), false), 1);
        assert_close(
            levenshtein_similarity(Some("😀a"), Some("😀b"), false),
            2.0 / 3.0,
        );
        // İ 按 Locale.ROOT 小写展开为 i + 组合点。
        assert_eq!(levenshtein_distance(Some("İ"), Some("i\u{0307}"), true), 0);
        assert_eq!(
            levenshtein_similarity(Some("İ"), Some("i\u{0307}"), true),
            1.0
        );
        assert_eq!(levenshtein_distance(Some("İ"), Some("i"), true), 1);
    }

    #[test]
    fn should_return_expected_distances_when_classic_cases() {
        assert_eq!(levenshtein_distance(Some("abc"), Some("abc"), false), 0);
        assert_eq!(levenshtein_distance(Some(""), Some(""), false), 0);
        assert_eq!(levenshtein_distance(None, Some("abc"), false), 3);
        assert_eq!(levenshtein_distance(Some("abc"), None, false), 3);
        assert_eq!(
            levenshtein_distance(Some("Sunday"), Some("Saturday"), false),
            3
        );
        assert_eq!(levenshtein_distance(Some("flaw"), Some("lawn"), false), 2);
        assert_eq!(
            levenshtein_distance(Some("gumbo"), Some("gambol"), false),
            2
        );
        assert_eq!(levenshtein_distance(Some("abc"), Some("abd"), false), 1);
        assert_eq!(levenshtein_distance(Some("abc"), Some("abcd"), false), 1);
        assert_eq!(levenshtein_distance(Some("abcd"), Some("abc"), false), 1);
        assert_eq!(levenshtein_distance(Some("批号"), Some("批好"), false), 1);
        assert_eq!(levenshtein_distance(Some("批号"), Some("批号码"), false), 1);
        assert_eq!(
            levenshtein_distance(Some("kitten"), Some("sitting"), false),
            levenshtein_distance(Some("sitting"), Some("kitten"), false)
        );
    }

    #[test]
    fn should_respect_case_when_computing_levenshtein() {
        assert_eq!(levenshtein_distance(Some("ABc"), Some("abc"), false), 2);
        assert_eq!(levenshtein_distance(Some("ABc"), Some("abc"), true), 0);
        assert_eq!(levenshtein_similarity(Some("ABc"), Some("abc"), true), 1.0);
        assert_close(
            levenshtein_similarity(Some("ABc"), Some("abc"), false),
            1.0 / 3.0,
        );
    }

    #[test]
    fn should_compute_levenshtein_similarity_when_various_inputs() {
        assert_close(levenshtein_similarity(Some(""), Some("abc"), false), 0.0);
        assert_close(levenshtein_similarity(Some("abc"), Some(""), false), 0.0);
        assert_eq!(levenshtein_similarity(Some("abc"), Some("abc"), false), 1.0);
        assert_close(
            levenshtein_similarity(Some("kitten"), Some("sitting"), false),
            4.0 / 7.0,
        );
        assert_close(
            levenshtein_similarity(Some("abc"), Some("abd"), false),
            2.0 / 3.0,
        );
        assert_close(
            levenshtein_similarity(Some("abc"), Some("abcd"), false),
            0.75,
        );
        assert_close(
            levenshtein_similarity(Some("批号"), Some("批好"), false),
            0.5,
        );
    }

    #[test]
    fn should_build_ngrams_by_utf16_code_unit() {
        let expected = BTreeSet::from([
            vec![0x0061, 0xD83D],
            vec![0xD83D, 0xDE00],
            vec![0xDE00, 0x0062],
        ]);
        assert_eq!(n_grams(Some("a😀b"), DEFAULT_NGRAM_N, false), expected);
        // 长度 1 的文本整体作为单个 gram；n = 0 返回空集。
        assert_eq!(n_grams(Some("a"), 2, false), grams_of(&["a"]));
        assert!(n_grams(Some("abc"), 0, false).is_empty());
        assert!(n_grams(None, 2, false).is_empty());
        assert!(n_grams(Some(""), 2, false).is_empty());
    }

    #[test]
    fn should_return_whole_string_when_shorter_than_n() {
        assert_eq!(n_grams(Some("a"), 2, false), grams_of(&["a"]));
        assert_eq!(n_grams(Some("ab"), 3, false), grams_of(&["ab"]));
    }

    #[test]
    fn should_return_bigrams_and_dedupe_when_normal_text() {
        assert_eq!(
            n_grams(Some("abcd"), 2, false),
            grams_of(&["ab", "bc", "cd"])
        );
        assert_eq!(n_grams(Some("abab"), 2, false), grams_of(&["ab", "ba"]));
        assert_eq!(n_grams(Some("ABC"), 2, true), grams_of(&["ab", "bc"]));
        assert_eq!(n_grams(Some("ABC"), 2, false), grams_of(&["AB", "BC"]));
        assert_eq!(
            n_grams(Some("批号123"), 2, false),
            grams_of(&["批号", "号1", "12", "23"])
        );
        assert_eq!(n_grams(Some("abc"), 1, false), grams_of(&["a", "b", "c"]));
    }

    #[test]
    fn should_compute_ngram_similarity_when_various_inputs() {
        assert_eq!(
            n_gram_similarity(Some(""), Some(""), DEFAULT_NGRAM_N, false),
            1.0
        );
        assert_close(
            n_gram_similarity(Some("abc"), Some(""), DEFAULT_NGRAM_N, false),
            0.0,
        );
        assert_eq!(
            n_gram_similarity(Some("abc"), Some("abc"), DEFAULT_NGRAM_N, false),
            1.0
        );
        assert_close(
            n_gram_similarity(Some("abc"), Some("abd"), DEFAULT_NGRAM_N, false),
            1.0 / 3.0,
        );
        assert_close(
            n_gram_similarity(Some("abc"), Some("xyz"), DEFAULT_NGRAM_N, false),
            0.0,
        );
        assert_close(
            n_gram_similarity(Some("abcdef"), Some("abc"), DEFAULT_NGRAM_N, false),
            0.4,
        );
        assert_close(
            n_gram_similarity(Some("abcdef"), Some("abc"), DEFAULT_NGRAM_N, false),
            n_gram_similarity(Some("abc"), Some("abcdef"), DEFAULT_NGRAM_N, false),
        );
        assert_close(
            n_gram_similarity(Some("批号1"), Some("批号2"), DEFAULT_NGRAM_N, false),
            1.0 / 3.0,
        );
        assert_close(n_gram_similarity(Some("abc"), Some("abd"), 1, false), 0.5);
    }

    #[test]
    fn should_compute_ngram_containment_when_various_inputs() {
        assert_close(
            n_gram_containment(Some("abcdef"), Some("abc"), DEFAULT_NGRAM_N, false),
            1.0,
        );
        assert_close(
            n_gram_containment(Some("abcdef"), Some("abd"), DEFAULT_NGRAM_N, false),
            0.5,
        );
        assert_close(
            n_gram_containment(Some("abcdef"), Some("xyz"), DEFAULT_NGRAM_N, false),
            0.0,
        );
        assert_close(
            n_gram_containment(Some("abc"), Some(""), DEFAULT_NGRAM_N, false),
            0.0,
        );
        assert_close(
            n_gram_containment(Some(""), Some("abc"), DEFAULT_NGRAM_N, false),
            0.0,
        );
        assert_close(
            n_gram_containment(Some("abc"), Some("abcdef"), DEFAULT_NGRAM_N, false),
            0.4,
        );
        assert_close(
            n_gram_containment(Some("ABCDEF"), Some("abc"), DEFAULT_NGRAM_N, true),
            1.0,
        );
    }

    #[test]
    fn should_reuse_prebuilt_ngram_sets_when_computing_containment() {
        let text_grams = n_grams(Some("abcdef"), 2, false);
        let anchor_grams = n_grams(Some("abc"), 2, false);
        assert_close(n_gram_containment_sets(&text_grams, &anchor_grams), 1.0);
        assert_close(n_gram_containment_sets(&text_grams, &BTreeSet::new()), 0.0);
        assert_close(
            n_gram_containment_sets(&BTreeSet::new(), &anchor_grams),
            0.0,
        );
    }

    #[test]
    fn should_return_none_when_find_first_anchor_input_empty() {
        assert_eq!(find_first_anchor(None, "abc", 0.8), None);
        assert_eq!(find_first_anchor(Some(""), "abc", 0.8), None);
        assert_eq!(find_first_anchor(Some("abc"), "", 0.8), None);
    }

    #[test]
    fn should_find_exact_match_when_threshold_one() {
        assert_spot(
            find_first_anchor(Some("批号:123456"), "批号", 1.0).unwrap(),
            0,
            2,
            1.0,
        );
        assert_eq!(find_first_anchor(Some("无锚点文本"), "批号", 1.0), None);
    }

    #[test]
    fn should_find_fuzzy_match_when_threshold_below_one() {
        assert_spot(
            find_first_anchor(Some("hello world"), "world", 0.8).unwrap(),
            6,
            11,
            1.0,
        );
        assert_spot(
            find_first_anchor(Some("批号123"), "批号", 0.8).unwrap(),
            0,
            2,
            1.0,
        );
        assert_spot(
            find_first_anchor(Some("abcdefg"), "bcd", 0.6).unwrap(),
            1,
            4,
            1.0,
        );
        // 多次出现时返回首个完全匹配位置。
        assert_spot(
            find_first_anchor(Some("X批号Y批号Z"), "批号", 0.8).unwrap(),
            1,
            3,
            1.0,
        );
    }

    #[test]
    fn should_find_partial_match_when_ocr_noise() {
        assert_spot(
            find_first_anchor(Some("XbceY"), "bcd", 0.3).unwrap(),
            1,
            3,
            0.5,
        );
        assert_spot(
            find_first_anchor(Some("wrold"), "world", 0.1).unwrap(),
            1,
            5,
            1.0 / 6.0,
        );
        assert_eq!(find_first_anchor(Some("胖号123"), "批号", 0.5), None);
    }

    #[test]
    fn should_match_whole_text_when_anchor_longer_than_text() {
        assert_spot(
            find_first_anchor(Some("ab"), "abcd", 0.3).unwrap(),
            0,
            2,
            1.0 / 3.0,
        );
        assert_eq!(find_first_anchor(Some("ab"), "abcd", 0.5), None);
    }

    #[test]
    fn should_return_empty_spots_when_find_anchors_input_empty() {
        assert!(find_anchors(None, &["a".to_owned()], 0.8).is_empty());
        assert!(find_anchors(Some(""), &["a".to_owned()], 0.8).is_empty());
        assert!(find_anchors(Some("abc"), &[], 0.8).is_empty());
    }

    #[test]
    fn should_skip_empty_anchors_when_finding_anchors() {
        let anchors = strings(&["", "ab"]);
        let spots = find_anchors(Some("abc"), &anchors, 1.0);
        assert_eq!(spots.len(), 1);
        assert_spot(spots[0], 0, 2, 1.0);
    }

    #[test]
    fn should_find_multiple_anchors_in_input_order() {
        let anchors = strings(&["批号", "日期"]);
        let spots = find_anchors(Some("批号:123 日期:456"), &anchors, 1.0);
        assert_eq!(spots.len(), 2);
        assert_spot(spots[0], 0, 2, 1.0);
        assert_spot(spots[1], 7, 9, 1.0);

        let reversed = strings(&["日期", "批号"]);
        let spots = find_anchors(Some("批号123日期456"), &reversed, 1.0);
        assert_eq!(spots.len(), 2);
        assert_eq!(spots[0].start, 5);
        assert_eq!(spots[1].start, 0);

        let partial = find_anchors(Some("批号123"), &strings(&["批号", "日期"]), 1.0);
        assert_eq!(partial.len(), 1);
        assert_spot(partial[0], 0, 2, 1.0);
    }

    #[test]
    fn should_match_anchors_and_extract_values() {
        assert_spot(
            find_first_anchor(Some("批号: AB12"), "批号", 1.0).unwrap(),
            0,
            2,
            1.0,
        );
        assert_eq!(
            extract_after_anchor(Some("批号: AB12"), "批号", 4, 1.0),
            Some("AB12".to_owned())
        );
        // 全角冒号同样作为分隔符前缀跳过。
        assert_eq!(
            extract_after_anchor(Some("批号：123456"), "批号", 100, 1.0),
            Some("123456".to_owned())
        );
        // 窗口裁剪：start = max(0, 1-1) = 0，end = min(5, 3+2) = 5。
        assert_eq!(
            extract_near_anchor(Some("X批号Y"), "批号", 1, 2, 1.0),
            Some("X批号Y".to_owned())
        );
    }

    #[test]
    fn should_extract_after_anchor_when_label_value_pattern() {
        assert_eq!(
            extract_after_anchor(Some("批号:123456"), "批号", 100, 1.0),
            Some("123456".to_owned())
        );
        assert_eq!(
            extract_after_anchor(Some("批号:123456"), "批号", 3, 1.0),
            Some("123".to_owned())
        );
        assert_eq!(
            extract_after_anchor(Some("批号: 123 456"), "批号", 100, 1.0),
            Some("123".to_owned())
        );
        assert_eq!(extract_after_anchor(Some("批号:"), "批号", 100, 1.0), None);
        assert_eq!(extract_after_anchor(Some("无锚点"), "批号", 100, 1.0), None);
        assert_eq!(
            extract_after_anchor(Some("批号:\n123"), "批号", 100, 1.0),
            Some("123".to_owned())
        );
        assert_eq!(
            extract_after_anchor(Some("批号:123456"), "批号", 0, 1.0),
            Some("123456".to_owned())
        );
        assert_eq!(
            extract_after_anchor(Some("批号:123456"), "批号", -1, 1.0),
            Some("123456".to_owned())
        );
        assert_eq!(
            extract_after_anchor(Some("批号123"), "批号", 100, 0.8),
            Some("123".to_owned())
        );
        // maxLen 按 UTF-16 码元截断：😀 占 2 个码元。
        assert_eq!(
            extract_after_anchor(Some("批号:😀A"), "批号", 2, 1.0),
            Some("😀".to_owned())
        );
    }

    #[test]
    fn should_extract_near_anchor_when_window_variants() {
        assert_eq!(
            extract_near_anchor(Some("X批号"), "批号", 5, 0, 1.0),
            Some("X批号".to_owned())
        );
        assert_eq!(extract_near_anchor(Some("无锚点"), "批号", 1, 1, 1.0), None);
        assert_eq!(
            extract_near_anchor(Some("批号Y"), "批号", 0, 2, 1.0),
            Some("批号Y".to_owned())
        );
        // 负窗口按 0 处理；窗口文本经 Java trim。
        assert_eq!(
            extract_near_anchor(Some("批号Y"), "批号", -3, -1, 1.0),
            Some("批号".to_owned())
        );
        assert_eq!(
            extract_near_anchor(Some(" 批号 Y "), "批号", 2, 2, 1.0),
            Some("批号 Y".to_owned())
        );
        // 空白锚点裁剪后为空串，仍返回 Some。
        assert_eq!(
            extract_near_anchor(Some(" "), " ", 0, 0, 1.0),
            Some(String::new())
        );
    }

    #[test]
    fn should_score_heuristic_and_containment_with_nbsp() {
        // NBSP 不是 Java 空白：不会被当作分隔符跳过，也不会被 trim 去除。
        assert_eq!(
            extract_after_anchor(Some("批号:\u{00A0}AB"), "批号", 100, 1.0),
            Some("\u{00A0}AB".to_owned())
        );
        assert_eq!(
            extract_after_anchor(Some("批号:AB\u{00A0}CD"), "批号", 100, 1.0),
            Some("AB\u{00A0}CD".to_owned())
        );
        // 普通空格会终止 token。
        assert_eq!(
            extract_after_anchor(Some("批号:AB CD"), "批号", 100, 1.0),
            Some("AB".to_owned())
        );
        // 包含系数非对称。
        assert_close(
            n_gram_containment(Some("abc"), Some("abcdef"), DEFAULT_NGRAM_N, false),
            0.4,
        );
        assert_close(
            n_gram_containment(Some("abcdef"), Some("abc"), DEFAULT_NGRAM_N, false),
            1.0,
        );
        // contains_all_fuzzy 阈值边界：XbceY 中 bcd 最佳相似度为 0.5。
        assert!(contains_all_fuzzy(Some("XbceY"), &strings(&["bcd"]), 0.3));
        assert!(contains_all_fuzzy(Some("XbceY"), &strings(&["bcd"]), 0.5));
        assert!(!contains_all_fuzzy(Some("XbceY"), &strings(&["bcd"]), 0.6));
    }

    #[test]
    fn should_return_zero_when_heuristic_input_empty() {
        assert_close(
            heuristic_score(None, &[HeuristicTerm::exact("a", 1.0)]),
            0.0,
        );
        assert_close(
            heuristic_score(Some(""), &[HeuristicTerm::exact("a", 1.0)]),
            0.0,
        );
        assert_close(heuristic_score(Some("abc"), &[]), 0.0);
    }

    #[test]
    fn should_accumulate_weights_when_heuristic_hits() {
        assert_close(
            heuristic_score(
                Some("产品A批号123"),
                &[
                    HeuristicTerm::exact("批号", 1.0),
                    HeuristicTerm::exact("日期", 2.0),
                ],
            ),
            1.0,
        );
        assert_close(
            heuristic_score(
                Some("批号123日期456"),
                &[
                    HeuristicTerm::exact("批号", 1.0),
                    HeuristicTerm::exact("日期", 2.0),
                ],
            ),
            3.0,
        );
    }

    #[test]
    fn should_skip_empty_keyword_when_scoring() {
        assert_close(
            heuristic_score(
                Some("批号123"),
                &[
                    HeuristicTerm::exact("", 5.0),
                    HeuristicTerm::exact("批号", 1.0),
                ],
            ),
            1.0,
        );
    }

    #[test]
    fn should_respect_threshold_per_term_when_scoring() {
        assert_close(
            heuristic_score(
                Some("产品A批号123"),
                &[
                    HeuristicTerm::fuzzy("批号", 1.0, 0.8),
                    HeuristicTerm::fuzzy("胖号", 0.5, 0.5),
                ],
            ),
            1.0,
        );
        assert_close(
            heuristic_score(Some("批号123"), &[HeuristicTerm::new("批号", -3.0, 1.0)]),
            0.0,
        );
    }

    #[test]
    fn should_evaluate_contains_all_when_terms_variants() {
        assert!(contains_all(
            Some("hello world"),
            &strings(&["hello", "world"]),
            false
        ));
        assert!(!contains_all(
            Some("hello world"),
            &strings(&["hello", "foo"]),
            false
        ));
        assert!(!contains_all(Some("abc"), &[], false));
        assert!(!contains_all(None, &strings(&["a"]), false));
        assert!(!contains_all(Some("abc"), &strings(&["a", ""]), false));
        assert!(contains_all(Some("HELLO"), &strings(&["hello"]), true));
        assert!(!contains_all(Some("HELLO"), &strings(&["hello"]), false));
    }

    #[test]
    fn should_evaluate_contains_any_when_terms_variants() {
        assert!(contains_any(
            Some("hello world"),
            &strings(&["foo", "world"]),
            false
        ));
        assert!(!contains_any(
            Some("hello world"),
            &strings(&["foo", "bar"]),
            false
        ));
        assert!(!contains_any(Some("abc"), &[], false));
        assert!(!contains_any(None, &strings(&["hello"]), false));
        assert!(contains_any(Some("hello"), &strings(&["", "hello"]), false));
        assert!(contains_any(Some("HELLO"), &strings(&["hello"]), true));
        assert!(!contains_any(Some("HELLO"), &strings(&["hello"]), false));
    }

    #[test]
    fn should_evaluate_contains_all_fuzzy_when_terms_variants() {
        assert!(contains_all_fuzzy(
            Some("批号123日期456"),
            &strings(&["批号", "日期"]),
            0.8
        ));
        assert!(!contains_all_fuzzy(
            Some("批号123"),
            &strings(&["批号", "日期"]),
            0.8
        ));
        assert!(!contains_all_fuzzy(Some("abc"), &[], 0.8));
        assert!(!contains_all_fuzzy(Some("abc"), &strings(&["a", ""]), 0.8));
        assert!(!contains_all_fuzzy(None, &strings(&["a"]), 0.8));
        assert!(contains_all_fuzzy(
            Some("产品批号123"),
            &strings(&["批号"]),
            0.8
        ));
    }

    #[test]
    fn should_match_baseline_hash_when_levenshtein_matrix() {
        let words = [
            "", "a", "ab", "abc", "kitten", "sitting", "Sunday", "Saturday", "批号", "批好", "ABc",
            "abc",
        ];
        let mut buffer = String::new();
        for (i, &left) in words.iter().enumerate() {
            for (j, &right) in words.iter().enumerate() {
                if !buffer.is_empty() {
                    buffer.push(';');
                }
                let distance = levenshtein_distance(Some(left), Some(right), false);
                buffer.push_str(&format!("{i},{j}={distance}"));
            }
        }
        assert_eq!(
            sha256_hex(&buffer),
            "eb23a7484a15687c9b8d52d8135acf5a3f126e624c0678d18df564de88c9c255"
        );
    }

    #[test]
    fn should_match_baseline_hash_when_ngram_similarity_matrix() {
        let words = ["abc", "abd", "xyz", "批号", "批好", "abcdef", "", "a"];
        let mut buffer = String::new();
        for (i, &left) in words.iter().enumerate() {
            for (j, &right) in words.iter().enumerate() {
                if !buffer.is_empty() {
                    buffer.push(';');
                }
                let similarity = n_gram_similarity(Some(left), Some(right), DEFAULT_NGRAM_N, false);
                buffer.push_str(&format!("{i},{j}={}", java_double_string(similarity)));
            }
        }
        assert_eq!(
            sha256_hex(&buffer),
            "e105842e28f67ae8aa870f1b75cc3fcde0db0050ca915defc92158542e210f44"
        );
    }

    #[test]
    fn should_match_baseline_hash_when_anchor_spot_matrix() {
        let cases: [(&str, &str, f64); 10] = [
            ("hello world", "world", 0.8),
            ("XbceY", "bcd", 0.3),
            ("wrold", "world", 0.1),
            ("ab", "abcd", 0.3),
            ("批号123", "批号", 0.8),
            ("胖号123", "批号", 0.5),
            ("批号:123456", "批号", 1.0),
            ("abcdefg", "bcd", 0.6),
            ("X批号Y批号Z", "批号", 0.8),
            ("无匹配文本", "xyz", 0.5),
        ];
        let mut buffer = String::new();
        for (i, &(text, anchor, threshold)) in cases.iter().enumerate() {
            if i > 0 {
                buffer.push(';');
            }
            match find_first_anchor(Some(text), anchor, threshold) {
                None => buffer.push_str(&format!("{i}=EMPTY")),
                Some(spot) => buffer.push_str(&format!(
                    "{i}={},{},{}",
                    spot.start,
                    spot.end,
                    java_double_string(spot.similarity)
                )),
            }
        }
        assert_eq!(
            sha256_hex(&buffer),
            "9dc53662f82b5afe58898a1eafede24d984d358421e819ebf160e351a7740c1d"
        );
    }
}
