//! 工作台段与折叠区间值对象、UTF-16 偏移口径与区间互斥运算。
//!
//! 核心逻辑：段以源文本 UTF-16 码元偏移 `[start, end)` 表示，组名为持久身份（创建时
//! 分配 `segN`，此后永不重排），提取引用恒为 `$组名`（回显可携带显式 token 原形态）；
//! 忽略通配区间 `FoldedRange` 与段互斥（段优先），注册时以差集拆分、段注册时吸收重叠；
//! 组号 `group_no` 是合成产物（命名组左括号序），由模型重排。
//! 设计意图：Java `String.substring` 按 UTF-16 码元切分，Rust 以 `Utf16Str` 对齐；
//! 区间运算与文本切片集中在本模块，避免模型/合成/UI 各处重复实现产生口径漂移。

use ol_core::javacompat::str::Utf16Str;

use super::tier::ValueTier;

/// 段来源轨。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SegSource {
    /// OCR 识别文本行。
    Line,
    /// 二维码内容（当前选中码）。
    Qr,
}

/// 单个忽略通配区间（跨标签取值可变，合成时折叠为非捕获惰性通配）。
///
/// 偏移为源文本 UTF-16 码元坐标，`start` 含、`end` 不含。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct FoldedRange {
    /// 区间开始偏移（含）。
    pub start: usize,
    /// 区间结束偏移（不含）。
    pub end: usize,
}

impl FoldedRange {
    /// 构造区间（调用方负责保证 `start <= end`）。
    ///
    /// 形参 `start`：开始偏移（含）；
    /// 形参 `end`：结束偏移（不含）。
    pub const fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    /// 区间长度（码元数）。
    pub const fn len(self) -> usize {
        self.end.saturating_sub(self.start)
    }

    /// 是否为零宽区间。
    pub const fn is_empty(self) -> bool {
        self.start >= self.end
    }

    /// 是否与另一区间相交（零宽区间不与任何区间相交）。
    ///
    /// 形参 `other`：另一区间。
    pub const fn overlaps(self, other: Self) -> bool {
        self.start < other.end && other.start < self.end
    }

    /// 是否完全包含另一区间（含相等）。
    ///
    /// 形参 `other`：被包含区间。
    pub const fn contains(self, other: Self) -> bool {
        self.start <= other.start && other.end <= self.end
    }
}

/// 段配置条目（工作台最小配置单元）。
///
/// `source/source_index/start/end/text/group_name` 为创建后不可变身份；`tier/field/
/// escape/extraction_ref/group_no` 由模型维护。字段对外只读，模型内可直接变更。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentEntry {
    /// 来源轨。
    pub(crate) source: SegSource,
    /// LINE -> 行索引；QR -> 注册时的选中码索引。
    pub(crate) source_index: usize,
    /// 段文本在源文本中的开始偏移（UTF-16 码元，含）。
    pub(crate) start: usize,
    /// 段文本在源文本中的结束偏移（UTF-16 码元，不含）。
    pub(crate) end: usize,
    /// 段文本快照。
    pub(crate) text: String,
    /// 字符类型档位。
    pub(crate) tier: ValueTier,
    /// 目标字段编码；`None` 表示未选择。
    pub(crate) field: Option<String>,
    /// 替换规则；`None` 表示未配置。
    pub(crate) escape: Option<String>,
    /// 提取引用（恒为 `$组名`；回显可携带显式 token 原形态）。
    pub(crate) extraction_ref: String,
    /// 命名捕获组名（段持久身份）。
    pub(crate) group_name: String,
    /// 本次合成中的捕获组序号（从 1 起，模型重排维护；0 表示尚未对齐）。
    pub(crate) group_no: usize,
    /// 模型内唯一段身份（操作定位；0 = 尚未登记到模型）。
    pub(crate) identity: u64,
}

impl SegmentEntry {
    /// 创建段条目（组名沿用给定身份，提取引用默认 `$组名`）。
    ///
    /// 形参 `source`：来源轨；
    /// 形参 `source_index`：来源索引；
    /// 形参 `start`：开始偏移（UTF-16 码元，含）；
    /// 形参 `end`：结束偏移（UTF-16 码元，不含）；
    /// 形参 `text`：段文本快照；
    /// 形参 `group_name`：命名捕获组名（持久身份）。
    pub(crate) fn new(
        source: SegSource,
        source_index: usize,
        start: usize,
        end: usize,
        text: impl Into<String>,
        group_name: impl Into<String>,
    ) -> Self {
        let group_name = group_name.into();
        Self {
            source,
            source_index,
            start,
            end,
            text: text.into(),
            tier: ValueTier::Unrestricted,
            field: None,
            escape: None,
            extraction_ref: format!("${group_name}"),
            group_name,
            group_no: 0,
            identity: 0,
        }
    }

    /// 来源轨。
    pub const fn source(&self) -> SegSource {
        self.source
    }

    /// 来源索引（LINE -> 行索引；QR -> 注册时选中码索引）。
    pub const fn source_index(&self) -> usize {
        self.source_index
    }

    /// 开始偏移（UTF-16 码元，含）。
    pub const fn start(&self) -> usize {
        self.start
    }

    /// 结束偏移（UTF-16 码元，不含）。
    pub const fn end(&self) -> usize {
        self.end
    }

    /// 段文本快照。
    pub fn text(&self) -> &str {
        &self.text
    }

    /// 字符类型档位。
    pub const fn tier(&self) -> ValueTier {
        self.tier
    }

    /// 目标字段编码。
    pub fn field(&self) -> Option<&str> {
        self.field.as_deref()
    }

    /// 替换规则。
    pub fn escape(&self) -> Option<&str> {
        self.escape.as_deref()
    }

    /// 提取引用表达式。
    pub fn extraction_ref(&self) -> &str {
        &self.extraction_ref
    }

    /// 命名捕获组名（持久身份）。
    pub fn group_name(&self) -> &str {
        &self.group_name
    }

    /// 当前合成中的捕获组序号（0 表示尚未对齐）。
    pub const fn group_no(&self) -> usize {
        self.group_no
    }

    /// 模型内唯一段身份（0 表示尚未登记到模型）。
    ///
    /// 用于模型变更/删除定位：显式回显可携带重复组名，身份不受组名冲突影响。
    pub const fn identity(&self) -> u64 {
        self.identity
    }

    /// 段展示名（段文本，超长按纯文本口径截断）。
    pub fn display(&self) -> String {
        Self::truncate_display(&self.text)
    }

    /// 纯文本场景的展示截断口径：超过 24 个 UTF-16 码元取前 24 + 省略号。
    ///
    /// 形参 `text`：原始文本。
    pub fn truncate_display(text: &str) -> String {
        let units = Utf16Str::from_str(text);
        if units.len() > 24 {
            format!("{}…", units.slice(0, 24))
        } else {
            text.to_owned()
        }
    }
}

/// 段配置快照（组名 -> 配置），供手改反解重建时同名段沿用配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentConfig {
    /// 目标字段编码。
    pub field: Option<String>,
    /// 字符类型档位。
    pub tier: ValueTier,
    /// 替换规则。
    pub escape: Option<String>,
}

/// 行轨合成输入中的单个标记段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineMark {
    /// 开始偏移（UTF-16 码元，含）。
    pub start: usize,
    /// 结束偏移（UTF-16 码元，不含）。
    pub end: usize,
    /// 命名捕获组名。
    pub group_name: String,
    /// 字符类型档位。
    pub tier: ValueTier,
}

/// 码轨合成输入中的单个标记段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrMark {
    /// 开始偏移（UTF-16 码元，含）。
    pub start: usize,
    /// 结束偏移（UTF-16 码元，不含）。
    pub end: usize,
    /// 段文本快照。
    pub text: String,
    /// 命名捕获组名。
    pub group_name: String,
    /// 字符类型档位。
    pub tier: ValueTier,
}

/// 按 UTF-16 码元切分文本（对齐 Java `String.substring`；孤立代理项以 U+FFFD 损失化）。
///
/// 形参 `text`：源文本；
/// 形参 `start`：开始码元偏移（含）；
/// 形参 `end`：结束码元偏移（不含）。
pub(crate) fn slice_utf16(text: &str, start: usize, end: usize) -> String {
    Utf16Str::from_str(text).slice(start, end)
}

/// 文本的 UTF-16 码元长度（对齐 Java `String.length()`）。
///
/// 形参 `text`：源文本。
pub(crate) fn utf16_len(text: &str) -> usize {
    Utf16Str::from_str(text).len()
}

/// 把请求区间钳制到 `[0, len]` 并归一方向（反向拖动容错）。
///
/// 形参 `start`：请求开始偏移；
/// 形参 `end`：请求结束偏移；
/// 形参 `len`：源文本 UTF-16 码元长度。
pub(crate) fn clamp_range(start: usize, end: usize, len: usize) -> (usize, usize) {
    let first = start.min(len);
    let second = end.min(len);
    (first.min(second), first.max(second))
}

/// 计算 `[start, end)` 减去全部禁用区间后的剩余子区间（互斥差集）。
///
/// 禁用区间可重叠/乱序；返回值升序且互不重叠，请求区间被完全覆盖时为空。
///
/// 形参 `start`：请求区间开始（含）；
/// 形参 `end`：请求区间结束（不含）；
/// 形参 `blocks`：禁用区间列表（`(start, end)`）。
pub(crate) fn subtract_ranges(
    start: usize,
    end: usize,
    blocks: &[(usize, usize)],
) -> Vec<(usize, usize)> {
    let mut blocks = blocks.to_vec();
    blocks.sort_by_key(|block| block.0);
    let mut remain = Vec::new();
    let mut cursor = start;
    for (block_start, block_end) in blocks {
        if block_end <= cursor {
            continue;
        }
        if block_start >= end {
            break;
        }
        if block_start > cursor {
            remain.push((cursor, block_start.min(end)));
        }
        cursor = cursor.max(block_end);
        if cursor >= end {
            return remain;
        }
    }
    if cursor < end {
        remain.push((cursor, end));
    }
    remain
}

/// 忽略区间注册共享核：请求区间先减去同轨段与既有忽略区间，剩余子区间全部注册。
///
/// 形参 `ranges`：忽略区间列表（原位追加）；
/// 形参 `segments`：同轨既有段（段区间为禁用区，段优先）；
/// 形参 `start`：请求开始偏移（已归一化）；
/// 形参 `end`：请求结束偏移（已归一化）。
/// 返回本次注册的子区间（差集为空时为空列表）。
pub(crate) fn register_ignored(
    ranges: &mut Vec<FoldedRange>,
    segments: &[SegmentEntry],
    start: usize,
    end: usize,
) -> Vec<(usize, usize)> {
    let mut blocks: Vec<(usize, usize)> = segments
        .iter()
        .map(|segment| (segment.start, segment.end))
        .collect();
    blocks.extend(ranges.iter().map(|range| (range.start, range.end)));
    let parts = subtract_ranges(start, end, &blocks);
    for &(part_start, part_end) in &parts {
        ranges.push(FoldedRange::new(part_start, part_end));
    }
    parts
}

/// 从忽略区间列表中剔除与 `[start, end)` 重叠的部分（段优先，相交处拆分保留不交部分）。
///
/// 形参 `ranges`：忽略区间列表（原位修改）；
/// 形参 `start`：段开始偏移（含）；
/// 形参 `end`：段结束偏移（不含）。
pub(crate) fn remove_ignored_overlap(ranges: &mut Vec<FoldedRange>, start: usize, end: usize) {
    let mut kept = Vec::with_capacity(ranges.len());
    for range in ranges.iter().copied() {
        if range.end <= start || range.start >= end {
            kept.push(range);
            continue;
        }
        if range.start < start {
            kept.push(FoldedRange::new(range.start, start));
        }
        if range.end > end {
            kept.push(FoldedRange::new(end, range.end));
        }
    }
    *ranges = kept;
}

/// 段提取引用是否含数字组 token（`$1` 等；`$$` 字面转义与纯命名引用不算）。
///
/// 形参 `reference`：提取引用表达式。
pub(crate) fn contains_numeric_ref(reference: &str) -> bool {
    let bytes = reference.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] != b'$' {
            index += 1;
            continue;
        }
        let Some(next) = bytes.get(index + 1).copied() else {
            break;
        };
        if next == b'$' {
            index += 2;
            continue;
        }
        if next.is_ascii_digit() {
            return true;
        }
        if next.is_ascii_alphabetic() {
            index += 2;
            while bytes
                .get(index)
                .is_some_and(|byte| byte.is_ascii_alphanumeric())
            {
                index += 1;
            }
            continue;
        }
        index += 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::{
        FoldedRange, SegSource, SegmentEntry, clamp_range, contains_numeric_ref, register_ignored,
        remove_ignored_overlap, slice_utf16, subtract_ranges, utf16_len,
    };
    use crate::rulegen::ValueTier;

    #[test]
    fn should_compute_range_relations() {
        let range = FoldedRange::new(2, 8);
        assert_eq!(range.len(), 6);
        assert!(!range.is_empty());
        assert!(range.overlaps(FoldedRange::new(7, 9)));
        assert!(!range.overlaps(FoldedRange::new(8, 9)));
        assert!(range.contains(FoldedRange::new(2, 8)));
        assert!(range.contains(FoldedRange::new(3, 4)));
        assert!(!range.contains(FoldedRange::new(1, 4)));
        assert!(FoldedRange::new(3, 3).is_empty());
    }

    #[test]
    fn should_clamp_and_normalize_ranges() {
        assert_eq!(clamp_range(5, 2, 10), (2, 5));
        assert_eq!(clamp_range(2, 100, 10), (2, 10));
        assert_eq!(clamp_range(100, 200, 10), (10, 10));
    }

    #[test]
    fn should_subtract_overlapping_blocks_in_ascending_order() {
        let parts = subtract_ranges(0, 10, &[(8, 20), (3, 6), (2, 4)]);
        assert_eq!(parts, vec![(0, 2), (6, 8)]);
        assert!(subtract_ranges(0, 10, &[(0, 10)]).is_empty());
        assert!(subtract_ranges(0, 10, &[(0, 4), (4, 8), (8, 10)]).is_empty());
        assert_eq!(subtract_ranges(2, 5, &[]), vec![(2, 5)]);
    }

    #[test]
    fn should_register_ignored_parts_while_segment_priority_holds() {
        let segment = SegmentEntry::new(SegSource::Line, 0, 4, 10, "ZXMP6A", "seg1");
        let mut ranges = vec![FoldedRange::new(2, 3)];
        let parts = register_ignored(&mut ranges, &[segment], 2, 14);
        assert_eq!(parts, vec![(3, 4), (10, 14)]);
        assert_eq!(
            ranges,
            vec![
                FoldedRange::new(2, 3),
                FoldedRange::new(3, 4),
                FoldedRange::new(10, 14)
            ]
        );
        // 完全相同区间再次注册：差集为空，不重复注册
        assert!(register_ignored(&mut ranges, &[], 2, 4).is_empty());
    }

    #[test]
    fn should_split_ignored_ranges_when_segment_overlaps() {
        let mut ranges = vec![FoldedRange::new(2, 14)];
        remove_ignored_overlap(&mut ranges, 4, 10);
        assert_eq!(
            ranges,
            vec![FoldedRange::new(2, 4), FoldedRange::new(10, 14)]
        );
    }

    #[test]
    fn should_detect_numeric_group_tokens_only() {
        assert!(contains_numeric_ref("$1"));
        assert!(contains_numeric_ref("$1$seg2"));
        assert!(contains_numeric_ref("$99999999999999999999"));
        assert!(!contains_numeric_ref("$seg1"));
        assert!(!contains_numeric_ref("$seg1$seg2"));
        assert!(!contains_numeric_ref("$$"));
        assert!(!contains_numeric_ref(""));
    }

    #[test]
    fn should_slice_and_count_by_utf16_code_units() {
        assert_eq!(utf16_len("A😀B"), 4);
        assert_eq!(slice_utf16("A😀B", 1, 3), "😀");
        // UTF-16 截断落在代理对中间：损失化为 U+FFFD（Java 保留孤立代理项）
        assert_eq!(slice_utf16("A😀B", 1, 2), "\u{FFFD}");
        assert_eq!(slice_utf16("ABC", 2, 9), "C");
        assert_eq!(slice_utf16("ABC", 3, 3), "");
    }

    #[test]
    fn should_truncate_display_by_utf16_units() {
        assert_eq!(SegmentEntry::truncate_display("短文本"), "短文本");
        let exact = "A".repeat(24);
        assert_eq!(SegmentEntry::truncate_display(&exact), exact);
        let longer = "B".repeat(25);
        assert_eq!(
            SegmentEntry::truncate_display(&longer),
            format!("{}…", "B".repeat(24))
        );
        // 12 个 emoji = 24 个码元，不截断；13 个 emoji = 26 个码元，取前 12 个 + 省略号
        let twelve = "😀".repeat(12);
        assert_eq!(SegmentEntry::truncate_display(&twelve), twelve);
        let thirteen = "😀".repeat(13);
        assert_eq!(
            SegmentEntry::truncate_display(&thirteen),
            format!("{}…", "😀".repeat(12))
        );
    }

    #[test]
    fn should_expose_segment_accessors_and_defaults() {
        let mut segment = SegmentEntry::new(SegSource::Line, 2, 1, 4, "ABC", "seg3");
        assert_eq!(segment.source(), SegSource::Line);
        assert_eq!(segment.source_index(), 2);
        assert_eq!(segment.start(), 1);
        assert_eq!(segment.end(), 4);
        assert_eq!(segment.text(), "ABC");
        assert_eq!(segment.tier(), ValueTier::Unrestricted);
        assert_eq!(segment.field(), None);
        assert_eq!(segment.escape(), None);
        assert_eq!(segment.extraction_ref(), "$seg3");
        assert_eq!(segment.group_name(), "seg3");
        assert_eq!(segment.group_no(), 0);
        assert_eq!(segment.identity(), 0);
        assert_eq!(segment.display(), "ABC");

        segment.field = Some("pn".to_owned());
        segment.escape = Some("O=>0".to_owned());
        segment.extraction_ref = "$1".to_owned();
        segment.group_no = 2;
        assert_eq!(segment.field(), Some("pn"));
        assert_eq!(segment.escape(), Some("O=>0"));
        assert_eq!(segment.extraction_ref(), "$1");
        assert_eq!(segment.group_no(), 2);
    }
}
