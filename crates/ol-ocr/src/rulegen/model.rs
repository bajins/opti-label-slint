//! 工作台会话状态模型：OCR 文本行轨与二维码轨、段/忽略区间标记、手改锁与快照。
//!
//! 核心逻辑：行轨以 OCR 块文本为展示坐标系（UTF-16 码元偏移），每行独立持有段与
//! 忽略通配区间；码轨持有多个码内容（扫码/手动），同一时刻仅选中码参与生成。段注册
//! 精确字符区间（同区间再拖 = 复制新身份），忽略区间以差集注册且与段互斥（段优先）；
//! 任何标记变化释放对应轨手改锁并把数字组引用规范回 `$组名`（组号会漂移，组名是
//! 持久身份）；组号按命名组左括号序（同起点外层长段优先）重排。行框/字符偏移由 OCR
//! 块几何按 UTF-16 码元均分推导，供 UI 命中与覆盖层换算。
//! 设计意图：模型不依赖 Slint/数据库；正则合成（行/码主规则）与回显反解由后续合成器
//! 消费本模块暴露的 `line_compose_input`/`qr_compose_input` 与手改锁状态，保证模型层
//! 可全量单测且后续 UI/合成实现共享同一份状态语义。

use std::collections::{BTreeMap, BTreeSet};

use ol_core::javacompat::regex::JavaRegex;
use ol_core::javacompat::str::java_is_blank;
use ol_core::rule::block::OcrTextBlock;

use super::confirm::{FieldSource, FieldSourceGroup};
use super::segment::{
    FoldedRange, LineMark, QrMark, SegSource, SegmentConfig, SegmentEntry, clamp_range,
    contains_numeric_ref, register_ignored, remove_ignored_overlap, slice_utf16, utf16_len,
};
use super::tier::ValueTier;

/// 锚点模式行间连接符（跨行惰性通配）。
pub const ANCHOR_GAP: &str = "\\n[\\s\\S]*?";

/// 行框（OCR 图片像素坐标）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LineBounds {
    /// 左上角 x 坐标。
    pub x: f32,
    /// 左上角 y 坐标。
    pub y: f32,
    /// 宽度。
    pub width: f32,
    /// 高度。
    pub height: f32,
}

impl LineBounds {
    /// 右边界 `x + width`。
    pub fn right(self) -> f32 {
        self.x + self.width
    }

    /// 下边界 `y + height`。
    pub fn bottom(self) -> f32 {
        self.y + self.height
    }

    /// 点是否落在行框内（右/下边界不含）。
    ///
    /// 形参 `x`：图片 x 坐标；
    /// 形参 `y`：图片 y 坐标。
    pub fn contains(self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }
}

/// 单个 UTF-16 码元的字符命中盒（图片像素坐标；非 BMP 字符占两个相邻码元）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CharBounds {
    /// 左边界 x 坐标。
    pub x: f32,
    /// 上边界 y 坐标。
    pub y: f32,
    /// 宽度。
    pub width: f32,
    /// 高度。
    pub height: f32,
}

/// 命中结果（行索引 + 行内 UTF-16 码元偏移）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineHit {
    /// 行索引。
    pub line_index: usize,
    /// 行内 UTF-16 码元偏移（0..=行长度）。
    pub char_offset: usize,
}

/// 单个 OCR 文本行：展示文本 + 行框 + UTF-16 码元计数。
#[derive(Debug, Clone, PartialEq)]
pub struct TextLine {
    /// 行索引（加载顺序）。
    index: usize,
    /// 行展示文本（段偏移与拖选区间的共同坐标系）。
    text: String,
    /// 行框（图片像素坐标）；纯文本载入时为 `None`。
    bounds: Option<LineBounds>,
    /// UTF-16 码元长度（Java `String.length()` 口径）。
    utf16_len: usize,
}

impl TextLine {
    /// 构造文本行。
    ///
    /// 形参 `index`：行索引；
    /// 形参 `text`：行展示文本；
    /// 形参 `bounds`：行框（可空）。
    fn new(index: usize, text: impl Into<String>, bounds: Option<LineBounds>) -> Self {
        let text = text.into();
        Self {
            index,
            utf16_len: utf16_len(&text),
            text,
            bounds,
        }
    }

    /// 行索引。
    pub const fn index(&self) -> usize {
        self.index
    }

    /// 行展示文本。
    pub fn text(&self) -> &str {
        &self.text
    }

    /// 行框（图片像素坐标）。
    pub const fn bounds(&self) -> Option<LineBounds> {
        self.bounds
    }

    /// UTF-16 码元长度。
    pub const fn utf16_len(&self) -> usize {
        self.utf16_len
    }

    /// 单个 UTF-16 码元的命中盒：行框宽度按码元线性均分（等宽近似）。
    ///
    /// 形参 `offset`：行内 UTF-16 码元偏移（0 起）。
    pub fn char_bounds(&self, offset: usize) -> Option<CharBounds> {
        let bounds = self.bounds?;
        if self.utf16_len == 0 || offset >= self.utf16_len {
            return None;
        }
        let cell_width = bounds.width / self.utf16_len as f32;
        Some(CharBounds {
            x: bounds.x + cell_width * offset as f32,
            y: bounds.y,
            width: cell_width,
            height: bounds.height,
        })
    }

    /// 字符区间覆盖框（图片像素坐标；空区间或越界后为空返回 `None`）。
    ///
    /// 形参 `start`：开始码元偏移（含）；
    /// 形参 `end`：结束码元偏移（不含）。
    pub fn range_bounds(&self, start: usize, end: usize) -> Option<LineBounds> {
        let bounds = self.bounds?;
        if self.utf16_len == 0 {
            return None;
        }
        let (start, end) = clamp_range(start, end, self.utf16_len);
        if start >= end {
            return None;
        }
        let cell_width = bounds.width / self.utf16_len as f32;
        Some(LineBounds {
            x: bounds.x + cell_width * start as f32,
            y: bounds.y,
            width: cell_width * (end - start) as f32,
            height: bounds.height,
        })
    }

    /// 图片坐标命中行内 UTF-16 码元偏移：行框垂直范围外返回 `None`；左缘前为 0，
    /// 右缘及之后为行尾（水平方向越界按最近码元钳制，便于拖选越过行尾）。
    ///
    /// 形参 `x`：图片 x 坐标；
    /// 形参 `y`：图片 y 坐标。
    pub fn hit_test(&self, x: f32, y: f32) -> Option<usize> {
        let bounds = self.bounds?;
        if self.utf16_len == 0 || y < bounds.y || y >= bounds.bottom() {
            return None;
        }
        if x < bounds.x {
            return Some(0);
        }
        if x >= bounds.right() || bounds.width <= 0.0 {
            return Some(self.utf16_len);
        }
        let ratio = (x - bounds.x) / bounds.width;
        let offset = (ratio * self.utf16_len as f32).floor() as usize;
        Some(offset.min(self.utf16_len - 1))
    }
}

/// OCR 文本行轨：行文本、行框与全文。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LineTrack {
    /// 行列表（引擎原序）。
    lines: Vec<TextLine>,
    /// 块文本按 `\n` 拼接的全文（调用方提供或由块列表生成）。
    full_text: String,
}

impl LineTrack {
    /// 由 OCR 块列表构造行轨（每块一行，保留行框）。
    ///
    /// 形参 `blocks`：OCR 文本块列表（引擎原序）。
    pub fn from_blocks(blocks: &[OcrTextBlock]) -> Self {
        let lines = blocks
            .iter()
            .enumerate()
            .map(|(index, block)| {
                TextLine::new(
                    index,
                    block.text.clone(),
                    Some(LineBounds {
                        x: block.x as f32,
                        y: block.y as f32,
                        width: block.width as f32,
                        height: block.height as f32,
                    }),
                )
            })
            .collect();
        let full_text = blocks
            .iter()
            .map(|block| block.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        Self { lines, full_text }
    }

    /// 由纯文本行构造行轨（无行框几何）。
    ///
    /// 形参 `texts`：行文本列表；
    /// 形参 `full_text`：块按 `\n` 拼接的全文（源工作台入参兼容，原样保存）。
    pub fn from_texts<T: AsRef<str>>(texts: &[T], full_text: &str) -> Self {
        let lines = texts
            .iter()
            .enumerate()
            .map(|(index, text)| TextLine::new(index, text.as_ref(), None))
            .collect();
        Self {
            lines,
            full_text: full_text.to_owned(),
        }
    }

    /// 行数。
    pub fn len(&self) -> usize {
        self.lines.len()
    }

    /// 是否无行。
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// 全部行（引擎原序）。
    pub fn lines(&self) -> &[TextLine] {
        &self.lines
    }

    /// 指定行。
    ///
    /// 形参 `index`：行索引。
    pub fn line(&self, index: usize) -> Option<&TextLine> {
        self.lines.get(index)
    }

    /// 指定行文本。
    ///
    /// 形参 `index`：行索引。
    pub fn text(&self, index: usize) -> Option<&str> {
        self.line(index).map(TextLine::text)
    }

    /// 块文本按 `\n` 拼接的全文。
    pub fn full_text(&self) -> &str {
        &self.full_text
    }

    /// 图片坐标命中行与行内偏移（重叠行框取行序首个命中）。
    ///
    /// 形参 `x`：图片 x 坐标；
    /// 形参 `y`：图片 y 坐标。
    pub fn hit_test(&self, x: f32, y: f32) -> Option<LineHit> {
        self.lines.iter().find_map(|line| {
            line.hit_test(x, y).map(|char_offset| LineHit {
                line_index: line.index(),
                char_offset,
            })
        })
    }
}

/// 码内容来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QrOrigin {
    /// 识别（扫码）来源；不可删除。
    #[default]
    Scanned,
    /// 手动添加来源；可编辑/删除。
    Manual,
}

/// 码内容条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrEntry {
    /// 码内容（入口已归一为空串，无 null）。
    content: String,
    /// 来源（扫码条目不可删除）。
    origin: QrOrigin,
}

impl QrEntry {
    /// 码内容。
    pub fn content(&self) -> &str {
        &self.content
    }

    /// 来源。
    pub const fn origin(&self) -> QrOrigin {
        self.origin
    }

    /// 是否手动添加条目。
    pub const fn is_manual(&self) -> bool {
        matches!(self.origin, QrOrigin::Manual)
    }
}

/// 二维码轨：多码内容、选中码、码段/忽略区间与主表规则手改锁。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QrTrack {
    /// 码内容列表。
    entries: Vec<QrEntry>,
    /// 当前选中码（`None` = 无选中码）。
    selected: Option<usize>,
    /// 当前选中码的段（按起始偏移升序）。
    segments: Vec<SegmentEntry>,
    /// 当前选中码的忽略通配区间。
    ignored_ranges: Vec<FoldedRange>,
    /// 主表码规则手改锁。
    manual_rule: Option<String>,
}

impl QrTrack {
    /// 码条数。
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 是否无码。
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 全部码条目。
    pub fn entries(&self) -> &[QrEntry] {
        &self.entries
    }

    /// 全部码内容。
    pub fn contents(&self) -> Vec<&str> {
        self.entries
            .iter()
            .map(|entry| entry.content.as_str())
            .collect()
    }

    /// 当前选中码索引。
    pub const fn selected_index(&self) -> Option<usize> {
        self.selected
    }

    /// 当前选中码内容（无选中码为空串）。
    pub fn selected_content(&self) -> &str {
        self.selected
            .and_then(|index| self.entries.get(index))
            .map_or("", |entry| entry.content.as_str())
    }

    /// 指定码是否手动添加（越界为 false）。
    ///
    /// 形参 `index`：码索引。
    pub fn is_manual(&self, index: usize) -> bool {
        self.entries.get(index).is_some_and(QrEntry::is_manual)
    }

    /// 当前选中码的段。
    pub fn segments(&self) -> &[SegmentEntry] {
        &self.segments
    }

    /// 当前选中码的忽略通配区间。
    pub fn ignored_ranges(&self) -> &[FoldedRange] {
        &self.ignored_ranges
    }

    /// 主表码规则手改锁。
    pub fn manual_rule(&self) -> Option<&str> {
        self.manual_rule.as_deref()
    }

    /// 清空当前选中码的段、忽略区间与主表手改锁（切码/重载共用）。
    fn clear_marks(&mut self) {
        self.segments.clear();
        self.ignored_ranges.clear();
        self.manual_rule = None;
    }
}

/// 行轨合成输入（供后续正则合成器消费）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineComposeInput {
    /// 行展示文本。
    pub text: String,
    /// 标记段（按起始偏移升序）。
    pub marks: Vec<LineMark>,
    /// 忽略通配区间。
    pub ignored_ranges: Vec<FoldedRange>,
}

/// 码轨合成输入（供后续正则合成器消费）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrComposeInput {
    /// 选中码内容（无选中码为空串）。
    pub content: String,
    /// 码段（按起始偏移升序）。
    pub marks: Vec<QrMark>,
    /// 忽略通配区间。
    pub ignored_ranges: Vec<FoldedRange>,
}

/// 行轨快照项。
#[derive(Debug, Clone, PartialEq)]
pub struct LineSnapshot {
    /// 行索引。
    pub index: usize,
    /// 行展示文本。
    pub text: String,
    /// 行框（图片像素坐标）。
    pub bounds: Option<LineBounds>,
    /// 段列表。
    pub segments: Vec<SegmentEntry>,
    /// 忽略通配区间。
    pub ignored_ranges: Vec<FoldedRange>,
    /// 行手改正则。
    pub manual_rule: Option<String>,
}

/// 码轨快照。
#[derive(Debug, Clone, PartialEq)]
pub struct QrSnapshot {
    /// 码条目。
    pub entries: Vec<QrEntry>,
    /// 选中码索引。
    pub selected: Option<usize>,
    /// 当前选中码的段。
    pub segments: Vec<SegmentEntry>,
    /// 当前选中码的忽略区间。
    pub ignored_ranges: Vec<FoldedRange>,
    /// 主表码规则手改锁。
    pub manual_rule: Option<String>,
}

/// 工作台状态快照（供 UI 刷新/差异比较）。
#[derive(Debug, Clone, PartialEq)]
pub struct WorkbenchSnapshot {
    /// 变更序号（每次状态变更递增）。
    pub revision: u64,
    /// 行轨快照。
    pub lines: Vec<LineSnapshot>,
    /// 码轨快照。
    pub qr: QrSnapshot,
    /// 文字轨主规则手改锁。
    pub ocr_manual_rule: Option<String>,
    /// 文字轨锚点生成模式。
    pub ocr_anchor_mode: bool,
}

/// 工作台会话状态模型。
#[derive(Debug, Clone, Default)]
pub struct WorkbenchModel {
    /// 行轨文本与几何。
    lines: LineTrack,
    /// 每行段（与行索引对齐）。
    line_segments: Vec<Vec<SegmentEntry>>,
    /// 每行忽略通配区间（与行索引对齐）。
    line_ignored_ranges: Vec<Vec<FoldedRange>>,
    /// 行手改正则锁（行索引 -> 正则）。
    line_manual_rules: BTreeMap<usize, String>,
    /// 码轨。
    qr: QrTrack,
    /// 文字轨主规则手改锁。
    ocr_manual_rule: Option<String>,
    /// 文字轨锚点生成模式。
    ocr_anchor_mode: bool,
    /// 行轨组名分配计数（删除不回收）。
    line_group_seq: usize,
    /// 码轨组名分配计数（与行轨独立）。
    qr_group_seq: usize,
    /// 段身份分配计数（模型内唯一，用于变更/删除定位）。
    segment_identity_seq: u64,
    /// 状态变更序号。
    revision: u64,
}

impl WorkbenchModel {
    /// 新建空工作台模型。
    pub fn new() -> Self {
        Self::default()
    }

    /// 当前变更序号。
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// 状态变更序号自增（供 UI 判断是否需要刷新快照）。
    fn bump(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    /// 载入识别文本行（纯文本，无行框），并清空全部行标记与手改锁。
    ///
    /// 形参 `block_texts`：OCR 块文本列表（引擎原序，每块一行）；
    /// 形参 `ocr_full_text`：块按 `\n` 拼接的全文（原样保存）。
    pub fn load_lines<T: AsRef<str>>(&mut self, block_texts: &[T], ocr_full_text: &str) {
        self.lines = LineTrack::from_texts(block_texts, ocr_full_text);
        let count = block_texts.len();
        self.line_segments = vec![Vec::new(); count];
        self.line_ignored_ranges = vec![Vec::new(); count];
        self.line_manual_rules.clear();
        self.ocr_manual_rule = None;
        self.bump();
    }

    /// 载入 OCR 块列表（每块一行，保留行框几何），并清空全部行标记与手改锁。
    ///
    /// 形参 `blocks`：OCR 文本块列表（引擎原序）。
    pub fn load_ocr_blocks(&mut self, blocks: &[OcrTextBlock]) {
        self.lines = LineTrack::from_blocks(blocks);
        let count = blocks.len();
        self.line_segments = vec![Vec::new(); count];
        self.line_ignored_ranges = vec![Vec::new(); count];
        self.line_manual_rules.clear();
        self.ocr_manual_rule = None;
        self.bump();
    }

    /// 行轨文本/几何视图。
    pub const fn line_track(&self) -> &LineTrack {
        &self.lines
    }

    /// 行数。
    pub fn line_count(&self) -> usize {
        self.lines.len()
    }

    /// 行展示文本。
    ///
    /// 形参 `line_index`：行索引。
    pub fn line_text(&self, line_index: usize) -> Option<&str> {
        self.lines.text(line_index)
    }

    /// 指定行段（按起始偏移升序）。
    ///
    /// 形参 `line_index`：行索引。
    pub fn segments_of(&self, line_index: usize) -> Option<&[SegmentEntry]> {
        self.line_segments.get(line_index).map(Vec::as_slice)
    }

    /// 指定行忽略通配区间。
    ///
    /// 形参 `line_index`：行索引。
    pub fn ignored_ranges_of(&self, line_index: usize) -> Option<&[FoldedRange]> {
        self.line_ignored_ranges.get(line_index).map(Vec::as_slice)
    }

    /// 全部行段（行序）。
    pub fn all_line_segments(&self) -> Vec<&SegmentEntry> {
        self.line_segments.iter().flatten().collect()
    }

    /// 全工作台段总数（行段 + 码段）。
    pub fn segment_count(&self) -> usize {
        self.qr.segments.len() + self.line_segments.iter().map(Vec::len).sum::<usize>()
    }

    /// 是否存在任何工作（取消保护判定）：任一标记或主规则手改锁。
    pub fn has_any_work(&self) -> bool {
        self.has_ocr_rules()
            || self.has_qr_rules()
            || self.ocr_manual_rule.is_some()
            || self.qr.manual_rule.is_some()
    }

    /// 文字轨是否有工作（任一行有段或忽略区间）。
    pub fn has_ocr_rules(&self) -> bool {
        self.line_segments
            .iter()
            .any(|segments| !segments.is_empty())
            || self
                .line_ignored_ranges
                .iter()
                .any(|ranges| !ranges.is_empty())
    }

    /// 码轨是否有工作（码段或忽略区间）。
    pub fn has_qr_rules(&self) -> bool {
        !self.qr.segments.is_empty() || !self.qr.ignored_ranges.is_empty()
    }

    /// 注册行字符区间段（精确区间；同区间再注册 = 复制新身份）。
    ///
    /// 形参 `line_index`：行索引；
    /// 形参 `start`：开始偏移（UTF-16 码元，含；反向/越界自动归一钳制）；
    /// 形参 `end`：结束偏移（不含）。
    /// 返回是否产生注册/复制（空区间或行索引越界为 false）。
    pub fn add_segment_range(&mut self, line_index: usize, start: usize, end: usize) -> bool {
        let Some(line) = self.lines.line(line_index) else {
            return false;
        };
        let text = line.text().to_owned();
        let (start, end) = clamp_range(start, end, line.utf16_len());
        if start == end {
            return false;
        }
        let copied = self.line_segments.get(line_index).and_then(|segments| {
            segments
                .iter()
                .find(|segment| segment.start == start && segment.end == end)
                .cloned()
        });
        let group_name = self.allocate_line_group_name();
        let mut segment = SegmentEntry::new(
            SegSource::Line,
            line_index,
            start,
            end,
            slice_utf16(&text, start, end),
            group_name,
        );
        segment.identity = self.next_segment_identity();
        if let Some(existing) = copied {
            segment.tier = existing.tier;
            segment.escape = existing.escape;
            let Some(segments) = self.line_segments.get_mut(line_index) else {
                return false;
            };
            segments.push(segment);
            self.release_line_manual_locks(line_index);
            self.reindex();
            self.bump();
            return true;
        }
        let Some(segments) = self.line_segments.get_mut(line_index) else {
            return false;
        };
        segments.push(segment);
        self.release_line_manual_locks(line_index);
        if let Some(ranges) = self.line_ignored_ranges.get_mut(line_index) {
            remove_ignored_overlap(ranges, start, end);
        }
        self.reindex();
        self.bump();
        true
    }

    /// 注册行忽略通配区间（差集注册：段与既有忽略区间优先，剩余子区间分别注册）。
    ///
    /// 形参 `line_index`：行索引；
    /// 形参 `start`：开始偏移（UTF-16 码元，含；越界钳制）；
    /// 形参 `end`：结束偏移（不含）。
    /// 返回是否产生新注册（差集为空/空区间/越界为 false）。
    pub fn register_ignored_range(&mut self, line_index: usize, start: usize, end: usize) -> bool {
        let Some(line) = self.lines.line(line_index) else {
            return false;
        };
        let (start, end) = clamp_range(start, end, line.utf16_len());
        if start == end {
            return false;
        }
        let registered = {
            let Some(segments) = self.line_segments.get(line_index) else {
                return false;
            };
            let Some(ranges) = self.line_ignored_ranges.get_mut(line_index) else {
                return false;
            };
            register_ignored(ranges, segments, start, end)
        };
        if registered.is_empty() {
            return false;
        }
        self.release_line_manual_locks(line_index);
        self.reindex();
        self.bump();
        true
    }

    /// 精确取消指定行忽略通配区间（无命中为无变化）。
    ///
    /// 形参 `line_index`：行索引；
    /// 形参 `start`：区间开始偏移（含）；
    /// 形参 `end`：区间结束偏移（不含）。
    pub fn cancel_ignored_range(&mut self, line_index: usize, start: usize, end: usize) -> bool {
        let Some(ranges) = self.line_ignored_ranges.get_mut(line_index) else {
            return false;
        };
        let (start, end) = if start <= end {
            (start, end)
        } else {
            (end, start)
        };
        let before = ranges.len();
        ranges.retain(|range| range.start != start || range.end != end);
        if ranges.len() == before {
            return false;
        }
        self.release_line_manual_locks(line_index);
        self.reindex();
        self.bump();
        true
    }

    /// 把整行无任何标记的非空行全部标记为忽略通配区间。
    ///
    /// 返回本次标记的行索引（升序）；无可标记行为空列表。标记后释放相关行手改锁与
    /// 文字轨主规则手改锁，并把全轨数字引用规范回 `$组名`。
    pub fn mark_unmarked_lines_as_ignored(&mut self) -> Vec<usize> {
        let mut marked = Vec::new();
        for line_index in 0..self.lines.len() {
            let (empty_text, line_len) = self
                .lines
                .line(line_index)
                .map_or((true, 0), |line| (line.text().is_empty(), line.utf16_len()));
            let has_segments = self
                .line_segments
                .get(line_index)
                .is_some_and(|segments| !segments.is_empty());
            let has_ignored = self
                .line_ignored_ranges
                .get(line_index)
                .is_some_and(|ranges| !ranges.is_empty());
            if has_segments || has_ignored || empty_text {
                continue;
            }
            if let Some(ranges) = self.line_ignored_ranges.get_mut(line_index) {
                ranges.push(FoldedRange::new(0, line_len));
            }
            self.line_manual_rules.remove(&line_index);
            marked.push(line_index);
        }
        if !marked.is_empty() {
            self.ocr_manual_rule = None;
            self.normalize_all_line_refs();
            self.reindex();
            self.bump();
        }
        marked
    }

    /// 恢复「忽略未标」批量标记：清空指定行的全部忽略区间（段保留）。
    ///
    /// 形参 `line_indexes`：待清空忽略区间的行索引集合（越界索引忽略）。
    /// 返回是否至少移除一个忽略区间。
    pub fn remove_ignored_ranges_of_lines(&mut self, line_indexes: &[usize]) -> bool {
        let mut changed = false;
        for &line_index in line_indexes {
            let has_ranges = self
                .line_ignored_ranges
                .get(line_index)
                .is_some_and(|ranges| !ranges.is_empty());
            if !has_ranges {
                continue;
            }
            if let Some(ranges) = self.line_ignored_ranges.get_mut(line_index) {
                ranges.clear();
            }
            self.line_manual_rules.remove(&line_index);
            changed = true;
        }
        if changed {
            self.ocr_manual_rule = None;
            self.normalize_all_line_refs();
            self.reindex();
            self.bump();
        }
        changed
    }

    /// 移除指定段（双击已选段色块 = 取消该段）。
    ///
    /// 形参 `segment`：目标段（按来源轨 + 持久组名定位，允许为先前快照的旧副本）。
    /// 返回是否移除（段不存在为 false）。
    pub fn remove_segment(&mut self, segment: &SegmentEntry) -> bool {
        let Some((source, track_index, segment_index)) = self.locate_segment(segment) else {
            return false;
        };
        match source {
            SegSource::Line => {
                if let Some(segments) = self.line_segments.get_mut(track_index) {
                    segments.remove(segment_index);
                }
                self.release_line_manual_locks(track_index);
            }
            SegSource::Qr => {
                self.qr.segments.remove(segment_index);
                self.release_qr_manual_locks();
            }
        }
        self.reindex();
        self.bump();
        true
    }

    /// 清除某识别行全部段与忽略区间，并解除该行/文字轨主规则手改锁。
    ///
    /// 形参 `line_index`：行索引。
    pub fn clear_line_segments(&mut self, line_index: usize) -> bool {
        if line_index >= self.lines.len() {
            return false;
        }
        if let Some(segments) = self.line_segments.get_mut(line_index) {
            segments.clear();
        }
        if let Some(ranges) = self.line_ignored_ranges.get_mut(line_index) {
            ranges.clear();
        }
        self.release_line_manual_locks(line_index);
        self.reindex();
        self.bump();
        true
    }

    /// 清除识别区所有行的全部段与忽略区间、行手改正则与文字轨主规则手改锁。
    pub fn clear_all_line_segments(&mut self) -> bool {
        let mut changed = !self.line_manual_rules.is_empty() || self.ocr_manual_rule.is_some();
        for line_index in 0..self.lines.len() {
            changed |= self
                .line_segments
                .get(line_index)
                .is_some_and(|segments| !segments.is_empty());
            changed |= self
                .line_ignored_ranges
                .get(line_index)
                .is_some_and(|ranges| !ranges.is_empty());
            if let Some(segments) = self.line_segments.get_mut(line_index) {
                segments.clear();
            }
            if let Some(ranges) = self.line_ignored_ranges.get_mut(line_index) {
                ranges.clear();
            }
            self.release_line_manual_locks(line_index);
        }
        self.reindex();
        if changed {
            self.bump();
        }
        changed
    }

    /// 回显注册段（显式组名/字段/引用/替换规则；不触发复制继承）。
    ///
    /// 形参 `source`：来源轨；
    /// 形参 `source_index`：来源索引（LINE -> 行索引；QR -> 注册时选中码索引）；
    /// 形参 `start`：开始偏移（UTF-16 码元，含；越界钳制）；
    /// 形参 `end`：结束偏移（不含）；
    /// 形参 `group_name`：显式组名（空白则分配新名）；
    /// 形参 `field`：目标字段（空白归一为未选择）；
    /// 形参 `extraction_ref`：显式提取引用 token（空白回落 `$组名`）；
    /// 形参 `escape`：替换规则（空白归一为未配置）。
    /// 返回注册的段副本；空区间/行索引越界为 `None`。
    #[allow(clippy::too_many_arguments)]
    pub fn reproduce_segment(
        &mut self,
        source: SegSource,
        source_index: usize,
        start: usize,
        end: usize,
        group_name: Option<&str>,
        field: Option<&str>,
        extraction_ref: Option<&str>,
        escape: Option<&str>,
    ) -> Option<SegmentEntry> {
        let source_text = match source {
            SegSource::Line => self.lines.text(source_index)?.to_owned(),
            SegSource::Qr => self.qr.selected_content().to_owned(),
        };
        let (start, end) = clamp_range(start, end, utf16_len(&source_text));
        if start == end {
            return None;
        }
        let name = match group_name.filter(|name| !java_is_blank(name)) {
            Some(name) => name.to_owned(),
            None => match source {
                SegSource::Line => self.allocate_line_group_name(),
                SegSource::Qr => self.allocate_qr_group_name(),
            },
        };
        let mut segment = SegmentEntry::new(
            source,
            source_index,
            start,
            end,
            slice_utf16(&source_text, start, end),
            name,
        );
        segment.identity = self.next_segment_identity();
        segment.field = field
            .filter(|field| !java_is_blank(field))
            .map(str::to_owned);
        if let Some(reference) = extraction_ref.filter(|reference| !java_is_blank(reference)) {
            segment.extraction_ref = reference.to_owned();
        }
        segment.escape = escape
            .filter(|escape| !java_is_blank(escape))
            .map(str::to_owned);
        match source {
            SegSource::Line => {
                let segments = self.line_segments.get_mut(source_index)?;
                segments.push(segment.clone());
            }
            SegSource::Qr => self.qr.segments.push(segment.clone()),
        }
        self.reindex();
        self.bump();
        Some(segment)
    }

    /// 回显注册忽略通配区间（无取消语义；与既有段/忽略区间差集注册，段优先）。
    ///
    /// 形参 `source`：来源轨；
    /// 形参 `source_index`：来源索引（LINE -> 行索引；QR -> 选中码索引）；
    /// 形参 `start`：开始偏移（含；越界钳制）；
    /// 形参 `end`：结束偏移（不含）。
    /// 返回钳制后的请求区间；空区间/行索引越界为 `None`。
    pub fn reproduce_ignored_range(
        &mut self,
        source: SegSource,
        source_index: usize,
        start: usize,
        end: usize,
    ) -> Option<FoldedRange> {
        let source_text = match source {
            SegSource::Line => self.lines.text(source_index)?.to_owned(),
            SegSource::Qr => self.qr.selected_content().to_owned(),
        };
        let (start, end) = clamp_range(start, end, utf16_len(&source_text));
        if start == end {
            return None;
        }
        let registered = match source {
            SegSource::Line => {
                let segments = self.line_segments.get(source_index)?;
                let ranges = self.line_ignored_ranges.get_mut(source_index)?;
                register_ignored(ranges, segments, start, end)
            }
            SegSource::Qr => {
                let QrTrack {
                    ignored_ranges,
                    segments,
                    ..
                } = &mut self.qr;
                register_ignored(ignored_ranges, segments, start, end)
            }
        };
        if !registered.is_empty() {
            self.bump();
        }
        Some(FoldedRange::new(start, end))
    }

    /// 按轨收集段配置快照（组名 -> 字段/档位/替换规则；首见优先）。
    ///
    /// 形参 `source`：目标轨（仅收集该轨段）。
    pub fn segment_config_snapshot(&self, source: SegSource) -> BTreeMap<String, SegmentConfig> {
        let mut snapshot = BTreeMap::new();
        let segments: Vec<&SegmentEntry> = match source {
            SegSource::Line => self.line_segments.iter().flatten().collect(),
            SegSource::Qr => self.qr.segments.iter().collect(),
        };
        for segment in segments {
            snapshot
                .entry(segment.group_name.clone())
                .or_insert_with(|| SegmentConfig {
                    field: segment.field.clone(),
                    tier: segment.tier,
                    escape: segment.escape.clone(),
                });
        }
        snapshot
    }

    /// 反解重建用：清空指定行的段与忽略区间（不触碰手改锁）。
    ///
    /// 形参 `line_index`：行索引。
    pub fn clear_line_marks_for_rebuild(&mut self, line_index: usize) -> bool {
        if line_index >= self.lines.len() {
            return false;
        }
        if let Some(segments) = self.line_segments.get_mut(line_index) {
            segments.clear();
        }
        if let Some(ranges) = self.line_ignored_ranges.get_mut(line_index) {
            ranges.clear();
        }
        self.reindex();
        self.bump();
        true
    }

    /// 反解重建用：清空当前选中码的段与忽略区间（不触碰码规则手改锁）。
    pub fn clear_qr_marks_for_rebuild(&mut self) -> bool {
        self.qr.segments.clear();
        self.qr.ignored_ranges.clear();
        self.reindex();
        self.bump();
        true
    }

    /// 设置段目标字段（空白归一为清空）；同源同区间兄弟段已用该字段时拒绝。
    ///
    /// 字段由空变非空且段替换规则为空时，带入字段既有整份替换规则。
    ///
    /// 形参 `segment`：目标段（按来源轨 + 组名定位）；
    /// 形参 `field`：目标字段编码（空白/`None` 清空）。
    /// 返回是否已应用（兄弟段占用冲突或段不存在为 false）。
    pub fn set_segment_field(&mut self, segment: &SegmentEntry, field: Option<&str>) -> bool {
        let Some((source, track_index, segment_index)) = self.locate_segment(segment) else {
            return false;
        };
        let normalized = field
            .filter(|field| !java_is_blank(field))
            .map(str::to_owned);
        if let Some(field_value) = normalized.as_deref()
            && self.same_range_sibling_uses_field(source, track_index, segment_index, field_value)
        {
            return false;
        }
        let inherited = normalized
            .as_deref()
            .and_then(|field_value| self.existing_escape_of_field(segment, field_value));
        let target = match source {
            SegSource::Line => self
                .line_segments
                .get_mut(track_index)
                .and_then(|segments| segments.get_mut(segment_index)),
            SegSource::Qr => self.qr.segments.get_mut(segment_index),
        };
        let Some(target) = target else {
            return false;
        };
        target.field = normalized;
        if target.escape.is_none() {
            target.escape = inherited;
        }
        self.reindex();
        self.bump();
        true
    }

    /// 同源同区间兄弟段已使用的字段编码集合（保持插入序）。
    ///
    /// 形参 `segment`：目标段。
    pub fn used_fields_of_same_range_siblings(&self, segment: &SegmentEntry) -> Vec<String> {
        let Some((source, track_index, segment_index)) = self.locate_segment(segment) else {
            return Vec::new();
        };
        let peers = match source {
            SegSource::Line => self
                .line_segments
                .get(track_index)
                .map(Vec::as_slice)
                .unwrap_or(&[]),
            SegSource::Qr => &self.qr.segments,
        };
        let mut fields: Vec<String> = Vec::new();
        for (index, other) in peers.iter().enumerate() {
            if index == segment_index || other.start != segment.start || other.end != segment.end {
                continue;
            }
            let Some(field) = other.field.as_deref().filter(|field| !java_is_blank(field)) else {
                continue;
            };
            if !fields.iter().any(|existing| existing == field) {
                fields.push(field.to_owned());
            }
        }
        fields
    }

    /// 设置段字符类型档位（`None` 回落不限），并释放对应轨手改锁。
    ///
    /// 形参 `segment`：目标段；
    /// 形参 `tier`：档位（`None` = 不限）。
    pub fn set_segment_tier(&mut self, segment: &SegmentEntry, tier: Option<ValueTier>) -> bool {
        let Some((source, track_index, segment_index)) = self.locate_segment(segment) else {
            return false;
        };
        let target = match source {
            SegSource::Line => self
                .line_segments
                .get_mut(track_index)
                .and_then(|segments| segments.get_mut(segment_index)),
            SegSource::Qr => self.qr.segments.get_mut(segment_index),
        };
        let Some(target) = target else {
            return false;
        };
        target.tier = tier.unwrap_or_default();
        match source {
            SegSource::Line => self.release_line_manual_locks(track_index),
            SegSource::Qr => self.release_qr_manual_locks(),
        }
        self.bump();
        true
    }

    /// 回显/反解重建专用：恢复段档位，不释放手改锁、不规范化引用、不重排组号。
    ///
    /// 形参 `segment`：目标段（按模型内唯一段身份定位）；
    /// 形参 `tier`：要恢复的字符类型档位。
    /// 返回是否找到并应用段。
    pub fn restore_segment_tier(&mut self, segment: &SegmentEntry, tier: ValueTier) -> bool {
        let Some((source, track_index, segment_index)) = self.locate_segment(segment) else {
            return false;
        };
        let target = match source {
            SegSource::Line => self
                .line_segments
                .get_mut(track_index)
                .and_then(|segments| segments.get_mut(segment_index)),
            SegSource::Qr => self.qr.segments.get_mut(segment_index),
        };
        let Some(target) = target else {
            return false;
        };
        target.tier = tier;
        self.bump();
        true
    }

    /// 设置段替换规则（空白归一为清空），并按字段级同步同字段全部段。
    ///
    /// 形参 `segment`：编辑来源段；
    /// 形参 `escape`：替换规则全文（`None`/空白 = 清空整份字段规则）。
    pub fn set_segment_escape(&mut self, segment: &SegmentEntry, escape: Option<&str>) -> bool {
        let Some((source, track_index, segment_index)) = self.locate_segment(segment) else {
            return false;
        };
        let normalized = escape
            .filter(|escape| !java_is_blank(escape))
            .map(str::to_owned);
        let target = match source {
            SegSource::Line => self
                .line_segments
                .get_mut(track_index)
                .and_then(|segments| segments.get_mut(segment_index)),
            SegSource::Qr => self.qr.segments.get_mut(segment_index),
        };
        let Some(target) = target else {
            return false;
        };
        target.escape = normalized.clone();
        let Some(field) = target
            .field
            .as_deref()
            .filter(|field| !java_is_blank(field))
            .map(str::to_owned)
        else {
            self.bump();
            return true;
        };
        for segments in &mut self.line_segments {
            for other in segments {
                if other.identity == segment.identity {
                    continue;
                }
                if other.field.as_deref() == Some(field.as_str()) {
                    other.escape = normalized.clone();
                }
            }
        }
        for other in &mut self.qr.segments {
            if other.identity == segment.identity {
                continue;
            }
            if other.field.as_deref() == Some(field.as_str()) {
                other.escape = normalized.clone();
            }
        }
        self.bump();
        true
    }

    /// 设置行手改正则（空白/`None` 解除手改）。
    ///
    /// 形参 `line_index`：行索引；
    /// 形参 `regex`：手改正则（`None`/空白解除）。
    pub fn manual_edit_line_rule(&mut self, line_index: usize, regex: Option<&str>) -> bool {
        if line_index >= self.lines.len() {
            return false;
        }
        match regex.filter(|regex| !java_is_blank(regex)) {
            Some(regex) => {
                let changed =
                    self.line_manual_rules.get(&line_index).map(String::as_str) != Some(regex);
                self.line_manual_rules.insert(line_index, regex.to_owned());
                if changed {
                    self.bump();
                }
            }
            None => {
                if self.line_manual_rules.remove(&line_index).is_some() {
                    self.bump();
                }
            }
        }
        true
    }

    /// 查询行手改正则。
    ///
    /// 形参 `line_index`：行索引。
    pub fn manual_line_rule(&self, line_index: usize) -> Option<&str> {
        self.line_manual_rules.get(&line_index).map(String::as_str)
    }

    /// 手改文字轨主规则（空白/`None` 解除手改）。
    ///
    /// 形参 `regex`：手改规则（`None`/空白解除）。
    pub fn manual_edit_ocr_rule(&mut self, regex: Option<&str>) {
        let normalized = regex
            .filter(|regex| !java_is_blank(regex))
            .map(str::to_owned);
        if self.ocr_manual_rule != normalized {
            self.ocr_manual_rule = normalized;
            self.bump();
        }
    }

    /// 恢复文字轨主规则为自动合成（清除手改锁定，选段保留）。
    pub fn reset_ocr_master_rule_to_auto(&mut self) -> bool {
        if self.ocr_manual_rule.take().is_some() {
            self.bump();
            return true;
        }
        false
    }

    /// 文字轨主规则手改锁当前值。
    pub fn manual_ocr_rule(&self) -> Option<&str> {
        self.ocr_manual_rule.as_deref()
    }

    /// 是否启用文字轨锚点生成模式。
    pub const fn is_ocr_anchor_mode(&self) -> bool {
        self.ocr_anchor_mode
    }

    /// 设置文字轨锚点生成模式（仅影响自动合成，已手改规则文本保持不变）。
    ///
    /// 形参 `anchor_mode`：`true` = 锚点模式。
    pub fn set_ocr_anchor_mode(&mut self, anchor_mode: bool) {
        if self.ocr_anchor_mode != anchor_mode {
            self.ocr_anchor_mode = anchor_mode;
            self.bump();
        }
    }

    /// 行轨合成输入（文本 + 段标记 + 忽略区间）。
    ///
    /// 形参 `line_index`：行索引。
    pub fn line_compose_input(&self, line_index: usize) -> Option<LineComposeInput> {
        let line = self.lines.line(line_index)?;
        let mut marks: Vec<LineMark> = self
            .line_segments
            .get(line_index)?
            .iter()
            .map(|segment| LineMark {
                start: segment.start,
                end: segment.end,
                group_name: segment.group_name.clone(),
                tier: segment.tier,
            })
            .collect();
        marks.sort_by_key(|mark| mark.start);
        Some(LineComposeInput {
            text: line.text().to_owned(),
            marks,
            ignored_ranges: self
                .line_ignored_ranges
                .get(line_index)
                .cloned()
                .unwrap_or_default(),
        })
    }

    /// 码轨合成输入（选中码内容 + 码段标记 + 忽略区间）。
    pub fn qr_compose_input(&self) -> QrComposeInput {
        let mut marks: Vec<QrMark> = self
            .qr
            .segments
            .iter()
            .map(|segment| QrMark {
                start: segment.start,
                end: segment.end,
                text: segment.text.clone(),
                group_name: segment.group_name.clone(),
                tier: segment.tier,
            })
            .collect();
        marks.sort_by_key(|mark| mark.start);
        QrComposeInput {
            content: self.qr.selected_content().to_owned(),
            marks,
            ignored_ranges: self.qr.ignored_ranges.clone(),
        }
    }

    /// 按目标字段聚合的工作台来源（文字轨每字段一条，码轨每字段一条）。
    ///
    /// 形参 `ocr_master_rule`：文字轨主规则（由合成器提供；忽略区间工作计入入口判定）；
    /// 形参 `qr_master_rule`：主表码规则（由合成器提供）。
    pub fn field_sources(
        &self,
        ocr_master_rule: &str,
        qr_master_rule: &str,
    ) -> Vec<FieldSourceGroup> {
        let mut groups: Vec<FieldSourceGroup> = Vec::new();
        if self.has_ocr_rules() {
            let mut by_field: Vec<(String, Vec<SegmentEntry>)> = Vec::new();
            for segments in &self.line_segments {
                for segment in segments {
                    let Some(field) = segment
                        .field
                        .as_deref()
                        .filter(|field| !java_is_blank(field))
                    else {
                        continue;
                    };
                    match by_field.iter_mut().find(|(existing, _)| existing == field) {
                        Some((_, field_segments)) => field_segments.push(segment.clone()),
                        None => by_field.push((field.to_owned(), vec![segment.clone()])),
                    }
                }
            }
            for (field, segments) in by_field {
                push_field_source(
                    &mut groups,
                    field,
                    FieldSource {
                        regex: ocr_master_rule.to_owned(),
                        segments,
                        is_qr: false,
                        label: "识别文本".to_owned(),
                    },
                );
            }
        }
        if !self.qr.segments.is_empty() {
            let mut by_field: Vec<(String, Vec<SegmentEntry>)> = Vec::new();
            for segment in &self.qr.segments {
                let Some(field) = segment
                    .field
                    .as_deref()
                    .filter(|field| !java_is_blank(field))
                else {
                    continue;
                };
                match by_field.iter_mut().find(|(existing, _)| existing == field) {
                    Some((_, field_segments)) => field_segments.push(segment.clone()),
                    None => by_field.push((field.to_owned(), vec![segment.clone()])),
                }
            }
            for (field, segments) in by_field {
                push_field_source(
                    &mut groups,
                    field,
                    FieldSource {
                        regex: qr_master_rule.to_owned(),
                        segments,
                        is_qr: true,
                        label: "二维码".to_owned(),
                    },
                );
            }
        }
        groups
    }

    /// 码条数。
    pub fn qr_count(&self) -> usize {
        self.qr.entries.len()
    }

    /// 全部码内容。
    pub fn qr_contents(&self) -> Vec<&str> {
        self.qr.contents()
    }

    /// 码轨视图。
    pub const fn qr_track(&self) -> &QrTrack {
        &self.qr
    }

    /// 当前选中码索引。
    pub const fn selected_qr_index(&self) -> Option<usize> {
        self.qr.selected
    }

    /// 当前选中码内容（无选中码为空串）。
    pub fn selected_qr_content(&self) -> &str {
        self.qr.selected_content()
    }

    /// 指定码是否为手动添加。
    ///
    /// 形参 `index`：码索引。
    pub fn is_qr_manual(&self, index: usize) -> bool {
        self.qr.is_manual(index)
    }

    /// 载入扫码结果（只读条目；默认选中第 0 条），并清空码标记与主表手改锁。
    ///
    /// 形参 `contents`：码内容列表（引擎原序）。
    pub fn load_qr_contents<T: AsRef<str>>(&mut self, contents: &[T]) {
        self.qr = QrTrack {
            entries: contents
                .iter()
                .map(|content| QrEntry {
                    content: content.as_ref().to_owned(),
                    origin: QrOrigin::Scanned,
                })
                .collect(),
            selected: (!contents.is_empty()).then_some(0),
            ..QrTrack::default()
        };
        self.bump();
    }

    /// 切换选中码（同时清空码段、忽略区间与主表手改锁）。
    ///
    /// 形参 `index`：码索引。
    pub fn select_qr(&mut self, index: usize) -> bool {
        if index >= self.qr.entries.len() {
            return false;
        }
        self.qr.selected = Some(index);
        self.qr.clear_marks();
        self.bump();
        true
    }

    /// 追加手动码内容并选中（清空旧码标记与主表手改锁）。
    ///
    /// 形参 `content`：码内容。
    /// 返回新条目索引（即新的选中码索引）。
    pub fn add_qr_content(&mut self, content: impl Into<String>) -> usize {
        self.qr.entries.push(QrEntry {
            content: content.into(),
            origin: QrOrigin::Manual,
        });
        let index = self.qr.entries.len() - 1;
        self.qr.selected = Some(index);
        self.qr.clear_marks();
        self.bump();
        index
    }

    /// 替换指定码内容（手动标志保留；替换选中码时清空标记与主表手改锁）。
    ///
    /// 形参 `index`：码索引；
    /// 形参 `content`：新码内容。
    /// 返回是否已替换（索引越界为 false）。
    pub fn replace_qr_content(&mut self, index: usize, content: &str) -> bool {
        let Some(entry) = self.qr.entries.get_mut(index) else {
            return false;
        };
        entry.content = content.to_owned();
        if self.qr.selected == Some(index) {
            self.qr.clear_marks();
        }
        self.bump();
        true
    }

    /// 删除指定手动码条目（扫码条目不可删）。
    ///
    /// 形参 `index`：码索引。
    /// 返回是否已删除（越界或扫码条目为 false）。
    pub fn remove_qr_content(&mut self, index: usize) -> bool {
        if !self.qr.is_manual(index) {
            return false;
        }
        self.qr.entries.remove(index);
        let selected = self.qr.selected;
        if self.qr.entries.is_empty() {
            self.qr.selected = None;
            self.qr.clear_marks();
        } else if selected == Some(index) {
            self.qr.selected = Some(index.min(self.qr.entries.len() - 1));
            self.qr.clear_marks();
        } else if let Some(selected) = selected.filter(|selected| index < *selected) {
            self.qr.selected = Some(selected - 1);
        }
        self.bump();
        true
    }

    /// 当前选中码的段。
    pub fn qr_segments(&self) -> &[SegmentEntry] {
        &self.qr.segments
    }

    /// 当前选中码的忽略通配区间。
    pub fn qr_ignored_ranges(&self) -> &[FoldedRange] {
        &self.qr.ignored_ranges
    }

    /// 注册码内容字符区间段（精确区间；同区间再注册 = 复制新身份；越界不注册）。
    ///
    /// 形参 `start`：选择开始偏移（UTF-16 码元，含）；
    /// 形参 `end`：结束偏移（不含）。
    pub fn add_qr_segment(&mut self, start: usize, end: usize) -> bool {
        let (start, end) = if start <= end {
            (start, end)
        } else {
            (end, start)
        };
        if start == end {
            return false;
        }
        let content = self.qr.selected_content().to_owned();
        let copied = self
            .qr
            .segments
            .iter()
            .find(|segment| segment.start == start && segment.end == end)
            .cloned();
        if let Some(existing) = copied {
            let group_name = self.allocate_qr_group_name();
            let mut segment = SegmentEntry::new(
                SegSource::Qr,
                self.qr.selected.unwrap_or(0),
                start,
                end,
                slice_utf16(&content, start, end),
                group_name,
            );
            segment.identity = self.next_segment_identity();
            segment.tier = existing.tier;
            segment.escape = existing.escape;
            self.qr.segments.push(segment);
            self.release_qr_manual_locks();
            self.reindex();
            self.bump();
            return true;
        }
        let len = utf16_len(&content);
        if end > len {
            return false;
        }
        let group_name = self.allocate_qr_group_name();
        let mut segment = SegmentEntry::new(
            SegSource::Qr,
            self.qr.selected.unwrap_or(0),
            start,
            end,
            slice_utf16(&content, start, end),
            group_name,
        );
        segment.identity = self.next_segment_identity();
        self.qr.segments.push(segment);
        self.release_qr_manual_locks();
        remove_ignored_overlap(&mut self.qr.ignored_ranges, start, end);
        self.reindex();
        self.bump();
        true
    }

    /// 清空全部码段与码忽略区间，并解除主表码规则手改锁。
    pub fn clear_qr_segments(&mut self) -> bool {
        self.qr.segments.clear();
        self.qr.ignored_ranges.clear();
        self.release_qr_manual_locks();
        self.reindex();
        self.bump();
        true
    }

    /// 注册码轨忽略通配区间（差集注册；越界不注册）。
    ///
    /// 形参 `start`：选择开始偏移（含）；
    /// 形参 `end`：结束偏移（不含）。
    pub fn register_qr_ignored_range(&mut self, start: usize, end: usize) -> bool {
        let (start, end) = if start <= end {
            (start, end)
        } else {
            (end, start)
        };
        if start == end {
            return false;
        }
        let content_len = utf16_len(self.qr.selected_content());
        if end > content_len {
            return false;
        }
        let registered = {
            let QrTrack {
                ignored_ranges,
                segments,
                ..
            } = &mut self.qr;
            register_ignored(ignored_ranges, segments, start, end)
        };
        if registered.is_empty() {
            return false;
        }
        self.release_qr_manual_locks();
        self.reindex();
        self.bump();
        true
    }

    /// 精确取消码轨忽略通配区间（无命中为无变化）。
    ///
    /// 形参 `start`：区间开始偏移（含）；
    /// 形参 `end`：区间结束偏移（不含）。
    pub fn cancel_qr_ignored_range(&mut self, start: usize, end: usize) -> bool {
        let (start, end) = if start <= end {
            (start, end)
        } else {
            (end, start)
        };
        let before = self.qr.ignored_ranges.len();
        self.qr
            .ignored_ranges
            .retain(|range| range.start != start || range.end != end);
        if self.qr.ignored_ranges.len() == before {
            return false;
        }
        self.release_qr_manual_locks();
        self.reindex();
        self.bump();
        true
    }

    /// 把选中码中未被段/忽略区间覆盖的剩余子区间全部注册为忽略通配区间。
    ///
    /// 返回本次注册的区间（升序互斥）；无选中码/空内容/无剩余时为空列表。
    pub fn mark_qr_unmarked_as_ignored(&mut self) -> Vec<FoldedRange> {
        let content = self.qr.selected_content().to_owned();
        if content.is_empty() {
            return Vec::new();
        }
        let parts = {
            let QrTrack {
                ignored_ranges,
                segments,
                ..
            } = &mut self.qr;
            register_ignored(ignored_ranges, segments, 0, utf16_len(&content))
        };
        if parts.is_empty() {
            return Vec::new();
        }
        self.release_qr_manual_locks();
        self.reindex();
        self.bump();
        parts
            .into_iter()
            .map(|(start, end)| FoldedRange::new(start, end))
            .collect()
    }

    /// 恢复「忽略未标」码轨批量标记：移除完全落在给定区间内的忽略区间。
    ///
    /// 形参 `created`：批量标记时新增的忽略区间（恢复范围基准）。
    /// 返回移除的区间数。
    pub fn remove_qr_ignored_ranges_contained_in(&mut self, created: &[FoldedRange]) -> usize {
        if created.is_empty() || self.qr.ignored_ranges.is_empty() {
            return 0;
        }
        let before = self.qr.ignored_ranges.len();
        self.qr.ignored_ranges.retain(|range| {
            !created
                .iter()
                .any(|created_range| created_range.contains(*range))
        });
        let removed = before - self.qr.ignored_ranges.len();
        if removed > 0 {
            self.release_qr_manual_locks();
            self.reindex();
            self.bump();
        }
        removed
    }

    /// 手改主表码规则（空白/`None` 解除手改）。
    ///
    /// 形参 `regex`：手改规则（`None`/空白解除）。
    pub fn manual_edit_qr_rule(&mut self, regex: Option<&str>) {
        let normalized = regex
            .filter(|regex| !java_is_blank(regex))
            .map(str::to_owned);
        if self.qr.manual_rule != normalized {
            self.qr.manual_rule = normalized;
            self.bump();
        }
    }

    /// 恢复主表码规则为自动合成（仅清除手改锁定，选段保留）。
    pub fn reset_qr_master_rule_to_auto(&mut self) -> bool {
        if self.qr.manual_rule.take().is_some() {
            self.bump();
            return true;
        }
        false
    }

    /// 主表码规则手改锁当前值。
    pub fn manual_qr_rule(&self) -> Option<&str> {
        self.qr.manual_rule()
    }

    /// 全部行段提取引用对指定文字轨主规则的失配校验。
    ///
    /// 形参 `master_regex`：主规则（通常为用户手改后的文本）。
    /// 返回引用不可寻址的段（自洽合成态为空；正则非法时无法校验，返回空）。
    pub fn ocr_ref_mismatch<'a>(&'a self, master_regex: &str) -> Vec<&'a SegmentEntry> {
        if java_is_blank(master_regex) || !self.has_ocr_rules() {
            return Vec::new();
        }
        let segments: Vec<&SegmentEntry> = self.line_segments.iter().flatten().collect();
        ref_mismatches(&segments, master_regex)
    }

    /// 码段提取引用对指定主表码规则的失配校验。
    ///
    /// 形参 `master_regex`：主表码规则（通常为用户手改后的文本）。
    pub fn qr_ref_mismatch(&self, master_regex: &str) -> Vec<&SegmentEntry> {
        if java_is_blank(master_regex) || self.qr.segments.is_empty() {
            return Vec::new();
        }
        let segments: Vec<&SegmentEntry> = self.qr.segments.iter().collect();
        ref_mismatches(&segments, master_regex)
    }

    /// 单行段提取引用对指定行正则的失配校验。
    ///
    /// 形参 `line_index`：行索引；
    /// 形参 `line_regex`：行正则（通常为用户手改后的文本）。
    pub fn line_ref_mismatch(&self, line_index: usize, line_regex: &str) -> Vec<&SegmentEntry> {
        let Some(segments) = self.line_segments.get(line_index) else {
            return Vec::new();
        };
        if java_is_blank(line_regex) || segments.is_empty() {
            return Vec::new();
        }
        let segments: Vec<&SegmentEntry> = segments.iter().collect();
        ref_mismatches(&segments, line_regex)
    }

    /// 工作台状态快照。
    pub fn snapshot(&self) -> WorkbenchSnapshot {
        let lines = (0..self.lines.len())
            .filter_map(|line_index| {
                let line = self.lines.line(line_index)?;
                Some(LineSnapshot {
                    index: line.index(),
                    text: line.text().to_owned(),
                    bounds: line.bounds(),
                    segments: self
                        .line_segments
                        .get(line_index)
                        .cloned()
                        .unwrap_or_default(),
                    ignored_ranges: self
                        .line_ignored_ranges
                        .get(line_index)
                        .cloned()
                        .unwrap_or_default(),
                    manual_rule: self.line_manual_rules.get(&line_index).cloned(),
                })
            })
            .collect();
        WorkbenchSnapshot {
            revision: self.revision,
            lines,
            qr: QrSnapshot {
                entries: self.qr.entries.clone(),
                selected: self.qr.selected,
                segments: self.qr.segments.clone(),
                ignored_ranges: self.qr.ignored_ranges.clone(),
                manual_rule: self.qr.manual_rule.clone(),
            },
            ocr_manual_rule: self.ocr_manual_rule.clone(),
            ocr_anchor_mode: self.ocr_anchor_mode,
        }
    }

    /// 定位段（按模型内唯一段身份；显式回显重名不影响定位）。
    fn locate_segment(&self, segment: &SegmentEntry) -> Option<(SegSource, usize, usize)> {
        if segment.identity == 0 {
            return None;
        }
        match segment.source {
            SegSource::Line => {
                for (line_index, segments) in self.line_segments.iter().enumerate() {
                    if let Some(segment_index) = segments
                        .iter()
                        .position(|candidate| candidate.identity == segment.identity)
                    {
                        return Some((SegSource::Line, line_index, segment_index));
                    }
                }
                None
            }
            SegSource::Qr => self
                .qr
                .segments
                .iter()
                .position(|candidate| candidate.identity == segment.identity)
                .map(|segment_index| (SegSource::Qr, 0, segment_index)),
        }
    }

    /// 同源同区间兄弟段（排除自身）是否已使用指定字段。
    fn same_range_sibling_uses_field(
        &self,
        source: SegSource,
        track_index: usize,
        segment_index: usize,
        field: &str,
    ) -> bool {
        let (segments, start, end) = match source {
            SegSource::Line => {
                let Some(segments) = self.line_segments.get(track_index) else {
                    return false;
                };
                let Some(segment) = segments.get(segment_index) else {
                    return false;
                };
                (segments, segment.start, segment.end)
            }
            SegSource::Qr => {
                let Some(segment) = self.qr.segments.get(segment_index) else {
                    return false;
                };
                (&self.qr.segments, segment.start, segment.end)
            }
        };
        segments.iter().enumerate().any(|(index, other)| {
            index != segment_index
                && other.start == start
                && other.end == end
                && other
                    .field
                    .as_deref()
                    .is_some_and(|candidate| !java_is_blank(candidate) && candidate == field)
        })
    }

    /// 查找字段既有整份替换规则（跨行/跨轨任一同字段段持有即返回，首见优先）。
    fn existing_escape_of_field(&self, segment: &SegmentEntry, field: &str) -> Option<String> {
        for segments in &self.line_segments {
            for other in segments {
                if !is_same_segment(other, segment)
                    && other.field.as_deref() == Some(field)
                    && other.escape.is_some()
                {
                    return other.escape.clone();
                }
            }
        }
        for other in &self.qr.segments {
            if !is_same_segment(other, segment)
                && other.field.as_deref() == Some(field)
                && other.escape.is_some()
            {
                return other.escape.clone();
            }
        }
        None
    }

    /// 分配模型内唯一段身份（从 1 递增；回显显式重名不阻止，但身份定位互不干扰）。
    fn next_segment_identity(&mut self) -> u64 {
        self.segment_identity_seq = self.segment_identity_seq.wrapping_add(1);
        self.segment_identity_seq
    }

    /// 行轨组名分配（segN 递增，跳过回显段已占用名，删除不回收序号）。
    fn allocate_line_group_name(&mut self) -> String {
        loop {
            self.line_group_seq += 1;
            let candidate = format!("seg{}", self.line_group_seq);
            let in_use = self
                .line_segments
                .iter()
                .flatten()
                .any(|segment| segment.group_name == candidate);
            if !in_use {
                return candidate;
            }
        }
    }

    /// 码轨组名分配（与行轨独立计数）。
    fn allocate_qr_group_name(&mut self) -> String {
        loop {
            self.qr_group_seq += 1;
            let candidate = format!("seg{}", self.qr_group_seq);
            let in_use = self
                .qr
                .segments
                .iter()
                .any(|segment| segment.group_name == candidate);
            if !in_use {
                return candidate;
            }
        }
    }

    /// 重排全部段组号（命名组左括号序：start 升序、end 降序；同区间按注册序）。
    fn reindex(&mut self) {
        for segments in &mut self.line_segments {
            reindex_segments(segments);
        }
        reindex_segments(&mut self.qr.segments);
    }

    /// 行轨标记变化收口：释放该行手改锁与文字轨主规则手改锁，并把全部行段数字引用
    /// 规范回 `$组名`。
    fn release_line_manual_locks(&mut self, line_index: usize) {
        self.line_manual_rules.remove(&line_index);
        self.ocr_manual_rule = None;
        self.normalize_all_line_refs();
    }

    /// 码轨标记变化收口：释放主表码规则手改锁，并把全部码段数字引用规范回 `$组名`。
    fn release_qr_manual_locks(&mut self) {
        self.qr.manual_rule = None;
        for segment in &mut self.qr.segments {
            normalize_numeric_ref(segment);
        }
    }

    /// 全部行段数字引用规范回 `$组名`。
    fn normalize_all_line_refs(&mut self) {
        for segments in &mut self.line_segments {
            for segment in segments {
                normalize_numeric_ref(segment);
            }
        }
    }
}

/// 按命名组左括号序重排段组号：先按 start 升序稳定排序，再按 end 降序（同起点外层优先）。
///
/// 形参 `segments`：目标段列表（原位排序并回填组号）。
fn reindex_segments(segments: &mut [SegmentEntry]) {
    segments.sort_by_key(|segment| segment.start);
    let mut order: Vec<usize> = (0..segments.len()).collect();
    order.sort_by(|&left, &right| {
        segments[left]
            .start
            .cmp(&segments[right].start)
            .then_with(|| segments[right].end.cmp(&segments[left].end))
    });
    for (position, &segment_index) in order.iter().enumerate() {
        if let Some(segment) = segments.get_mut(segment_index) {
            segment.group_no = position + 1;
        }
    }
}

/// 段引用含数字组 token 时规范回 `$组名`（纯命名引用与 `$$` 字面转义不动）。
///
/// 形参 `segment`：目标段。
fn normalize_numeric_ref(segment: &mut SegmentEntry) {
    if contains_numeric_ref(&segment.extraction_ref) {
        segment.extraction_ref = format!("${}", segment.group_name);
    }
}

/// 逐段检查提取引用 token 在目标正则中是否可寻址（命名组存在、数字组号不越界）。
///
/// 形参 `segments`：待检查段；
/// 形参 `regex`：目标正则（行正则或主规则）。
/// 返回引用失配的段；正则非法时返回空（非法正则由确认/校验层另行警示）。
fn ref_mismatches<'a>(segments: &[&'a SegmentEntry], regex: &str) -> Vec<&'a SegmentEntry> {
    let Ok(compiled) = JavaRegex::compile(regex) else {
        return Vec::new();
    };
    let group_count = compiled.capture_count();
    let names: BTreeSet<String> = compiled.named_group_names().into_iter().collect();
    segments
        .iter()
        .copied()
        .filter(|segment| is_ref_mismatch(segment.extraction_ref(), &names, group_count))
        .collect()
}

/// 单段提取引用是否失配（引用 token 命名组不存在或数字组号越界）。
///
/// 形参 `reference`：提取引用表达式；
/// 形参 `names`：目标正则命名组名集合；
/// 形参 `group_count`：目标正则捕获组总数。
fn is_ref_mismatch(reference: &str, names: &BTreeSet<String>, group_count: usize) -> bool {
    let bytes = reference.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] != b'$' {
            // 非 `$` 字符按码点推进，避免在多字节字符中间切片。
            index += reference[index..].chars().next().map_or(1, char::len_utf8);
            continue;
        }
        let after = &bytes[index + 1..];
        match after.first() {
            // `$$` 字面转义：非组引用，跳过。
            Some(b'$') => index += 2,
            Some(byte) if byte.is_ascii_digit() => {
                let len = after
                    .iter()
                    .take_while(|byte| byte.is_ascii_digit())
                    .count();
                let digits = &reference[index + 1..index + 1 + len];
                let valid = digits
                    .parse::<usize>()
                    .ok()
                    .is_some_and(|group_no| group_no <= group_count);
                if !valid {
                    return true;
                }
                index += 1 + len;
            }
            Some(byte) if byte.is_ascii_alphabetic() => {
                let len = after
                    .iter()
                    .take_while(|byte| byte.is_ascii_alphanumeric())
                    .count();
                let name = &reference[index + 1..index + 1 + len];
                if !names.contains(name) {
                    return true;
                }
                index += 1 + len;
            }
            _ => index += 1,
        }
    }
    false
}

/// 两个段是否同一逻辑段（同一模型内唯一段身份；身份 0 视为不同段）。
///
/// 形参 `left`：段 a；
/// 形参 `right`：段 b。
fn is_same_segment(left: &SegmentEntry, right: &SegmentEntry) -> bool {
    left.identity != 0 && left.identity == right.identity
}

/// 向字段来源组追加来源（字段首次出现时新建组）。
///
/// 形参 `groups`：字段来源组列表；
/// 形参 `field`：目标字段；
/// 形参 `source`：该字段来源。
fn push_field_source(groups: &mut Vec<FieldSourceGroup>, field: String, source: FieldSource) {
    match groups.iter_mut().find(|group| group.field == field) {
        Some(group) => group.sources.push(source),
        None => groups.push(FieldSourceGroup {
            field,
            sources: vec![source],
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use ol_core::rule::block::OcrTextBlock;

    use super::{LineTrack, QrOrigin, TextLine, WorkbenchModel};
    use crate::rulegen::segment::{FoldedRange, SegSource, SegmentEntry};
    use crate::rulegen::{ConfirmCollector, ValueTier};

    fn model_with_lines() -> WorkbenchModel {
        let mut model = WorkbenchModel::new();
        model.load_lines(
            &["PN: ZXMP6A17GQTA", "LOT:20260826"],
            "PN: ZXMP6A17GQTA\nLOT:20260826",
        );
        model
    }

    fn model_with_qr() -> WorkbenchModel {
        let mut model = WorkbenchModel::new();
        model.load_qr_contents(&["*A123*B456"]);
        model
    }

    fn block(text: &str, x: i32, y: i32, width: i32, height: i32) -> OcrTextBlock {
        OcrTextBlock {
            text: text.to_owned(),
            x,
            y,
            width,
            height,
            confidence: 0.9,
        }
    }

    #[test]
    fn should_register_char_range_segment_with_persistent_identity() {
        let mut model = model_with_lines();
        assert!(model.segments_of(0).unwrap().is_empty());
        assert!(model.add_segment_range(0, 4, 16));
        let segment = model.segments_of(0).unwrap()[0].clone();
        assert_eq!(segment.text(), "ZXMP6A17GQTA");
        assert_eq!(segment.start(), 4);
        assert_eq!(segment.end(), 16);
        assert_eq!(segment.group_name(), "seg1");
        assert_eq!(segment.extraction_ref(), "$seg1");
        assert_eq!(segment.group_no(), 1);
        assert!(model.set_segment_field(&segment, Some("pn")));
        let segment = model.segments_of(0).unwrap()[0].clone();
        assert_eq!(segment.group_name(), "seg1");
        assert_eq!(segment.extraction_ref(), "$seg1");
        assert_eq!(segment.field(), Some("pn"));
        assert_eq!(model.compose_group_numbers(0), vec![1]);
    }

    /// 测试辅助：读取行段组号（避免测试直接访问私有字段）。
    impl WorkbenchModel {
        fn compose_group_numbers(&self, line_index: usize) -> Vec<usize> {
            self.segments_of(line_index)
                .unwrap()
                .iter()
                .map(SegmentEntry::group_no)
                .collect()
        }
    }

    #[test]
    fn should_duplicate_same_range_with_inherited_tier_and_escape() {
        let mut model = model_with_lines();
        assert!(model.add_segment_range(0, 4, 16));
        let first = model.segments_of(0).unwrap()[0].clone();
        assert!(model.set_segment_field(&first, Some("pn")));
        assert!(model.set_segment_tier(&first, Some(ValueTier::Alphanumeric)));
        assert!(model.set_segment_escape(&first, Some("A=>B")));

        assert!(model.add_segment_range(0, 4, 16));
        let segments = model.segments_of(0).unwrap();
        assert_eq!(segments.len(), 2);
        let copy = &segments[1];
        assert_eq!(copy.group_name(), "seg2");
        assert_eq!(copy.field(), None);
        assert_eq!(copy.tier(), ValueTier::Alphanumeric);
        assert_eq!(copy.escape(), Some("A=>B"));
        assert_eq!(
            segments
                .iter()
                .map(SegmentEntry::group_no)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[test]
    fn should_keep_group_name_stable_across_field_and_sibling_changes() {
        let mut model = model_with_lines();
        assert!(model.add_segment_range(0, 4, 16));
        assert!(model.add_segment_range(1, 4, 12));
        let first = model.segments_of(0).unwrap()[0].clone();
        let second = model.segments_of(1).unwrap()[0].clone();
        assert!(model.set_segment_field(&first, Some("pn")));
        assert!(model.set_segment_field(&second, Some("lot")));
        assert_eq!(model.segments_of(0).unwrap()[0].group_name(), "seg1");
        assert_eq!(model.segments_of(1).unwrap()[0].group_name(), "seg2");

        assert!(model.remove_segment(&first));
        assert_eq!(model.segments_of(1).unwrap()[0].group_name(), "seg2");
        assert!(model.add_segment_range(0, 0, 3));
        assert_eq!(model.segments_of(0).unwrap()[0].group_name(), "seg3");
    }

    #[test]
    fn should_register_exact_partial_word_and_overlapping_ranges() {
        let mut model = model_with_lines();
        assert!(model.add_segment_range(0, 4, 7));
        assert_eq!(model.segments_of(0).unwrap()[0].text(), "ZXM");
        assert!(model.add_segment_range(0, 4, 16));
        assert_eq!(model.segments_of(0).unwrap().len(), 2);
        assert!(model.add_segment_range(0, 4, 7));
        let groups: Vec<&str> = model
            .segments_of(0)
            .unwrap()
            .iter()
            .map(SegmentEntry::group_name)
            .collect();
        assert_eq!(groups, vec!["seg1", "seg2", "seg3"]);
    }

    #[test]
    fn should_align_group_numbers_for_same_start_nested_segments() {
        let mut model = WorkbenchModel::new();
        model.load_lines(&["XMP6A17GQTA"], "");
        assert!(model.add_segment_range(0, 0, 6)); // 内段
        assert!(model.add_segment_range(0, 0, 9)); // 外段（同起点更长）
        let segments = model.segments_of(0).unwrap();
        let inner = segments.iter().find(|segment| segment.end() == 6).unwrap();
        let outer = segments.iter().find(|segment| segment.end() == 9).unwrap();
        assert_eq!(outer.group_no(), 1);
        assert_eq!(inner.group_no(), 2);
    }

    #[test]
    fn should_align_group_numbers_for_nested_chain_and_disjoint_segments() {
        let mut model = model_with_lines();
        assert!(model.add_segment_range(0, 4, 16));
        assert!(model.add_segment_range(0, 4, 16));
        assert!(model.add_segment_range(0, 5, 16));
        assert_eq!(model.compose_group_numbers(0), vec![1, 2, 3]);

        let mut disjoint = model_with_lines();
        assert!(disjoint.add_segment_range(0, 4, 16));
        assert!(disjoint.add_segment_range(0, 0, 3));
        assert_eq!(disjoint.compose_group_numbers(0), vec![1, 2]);
    }

    #[test]
    fn should_manage_qr_segments_and_independent_group_counters() {
        let mut model = WorkbenchModel::new();
        model.load_qr_contents(&["*A123*B456*C789", "*X9*Y8*Z7"]);
        assert_eq!(model.selected_qr_index(), Some(0));
        assert!(model.add_qr_segment(1, 5));
        assert!(model.add_qr_segment(11, 15));
        assert_eq!(model.qr_segments().len(), 2);
        assert_eq!(model.qr_segments()[0].group_name(), "seg1");
        assert_eq!(model.qr_segments()[0].group_no(), 1);
        assert_eq!(model.qr_segments()[1].group_no(), 2);
        assert!(model.add_qr_segment(1, 5));
        let groups: BTreeSet<&str> = model
            .qr_segments()
            .iter()
            .map(SegmentEntry::group_name)
            .collect();
        assert_eq!(
            groups,
            ["seg1", "seg2", "seg3"]
                .into_iter()
                .collect::<BTreeSet<_>>()
        );

        // 行/码两轨独立计数
        let mut both = model_with_lines();
        assert!(both.add_segment_range(0, 4, 16));
        assert_eq!(both.segments_of(0).unwrap()[0].group_name(), "seg1");
        both.load_qr_contents(&["*A123*B456"]);
        assert!(both.add_qr_segment(1, 5));
        assert_eq!(both.qr_segments()[0].group_name(), "seg1");
    }

    #[test]
    fn should_release_line_manual_locks_on_mark_changes_only() {
        let mut model = model_with_lines();
        assert!(model.add_segment_range(0, 4, 16));
        assert!(model.manual_edit_line_rule(0, Some("PN[:：]\\s*(?<x1>.+)")));
        model.manual_edit_ocr_rule(Some("MANUAL-MASTER"));
        assert_eq!(model.manual_line_rule(0), Some("PN[:：]\\s*(?<x1>.+)"));
        assert_eq!(model.manual_ocr_rule(), Some("MANUAL-MASTER"));

        // 同区间复制：标记变化释放行/主规则手改锁
        assert!(model.add_segment_range(0, 4, 16));
        assert_eq!(model.manual_line_rule(0), None);
        assert_eq!(model.manual_ocr_rule(), None);

        // 忽略区间注册无变化：锁保留
        assert!(model.register_ignored_range(0, 0, 3));
        assert!(model.manual_edit_line_rule(0, Some("LOCKED")));
        model.manual_edit_ocr_rule(Some("LOCKED-MASTER"));
        assert!(!model.register_ignored_range(0, 0, 3));
        assert_eq!(model.manual_line_rule(0), Some("LOCKED"));
        assert_eq!(model.manual_ocr_rule(), Some("LOCKED-MASTER"));

        // 精确取消忽略区间：释放
        assert!(model.cancel_ignored_range(0, 0, 3));
        assert_eq!(model.manual_line_rule(0), None);
        assert_eq!(model.manual_ocr_rule(), None);

        // 取消无命中：零副作用
        assert!(model.manual_edit_line_rule(0, Some("LOCKED")));
        assert!(!model.cancel_ignored_range(0, 1, 2));
        assert_eq!(model.manual_line_rule(0), Some("LOCKED"));
    }

    #[test]
    fn should_release_locks_on_clear_and_reload() {
        let mut model = model_with_lines();
        assert!(model.add_segment_range(0, 4, 16));
        assert!(model.add_segment_range(1, 4, 12));
        assert!(model.manual_edit_line_rule(0, Some("A")));
        assert!(model.manual_edit_line_rule(1, Some("B")));
        model.manual_edit_ocr_rule(Some("MANUAL"));
        assert!(model.clear_all_line_segments());
        assert_eq!(model.manual_line_rule(0), None);
        assert_eq!(model.manual_line_rule(1), None);
        assert_eq!(model.manual_ocr_rule(), None);

        assert!(model.add_segment_range(0, 4, 16));
        assert!(model.manual_edit_line_rule(0, Some("STALE")));
        model.load_lines(&["PN: OTHER123"], "PN: OTHER123");
        assert_eq!(model.manual_line_rule(0), None);
        assert_eq!(model.segments_of(0).unwrap().len(), 0);
    }

    #[test]
    fn should_normalize_numeric_refs_on_mark_changes() {
        let mut model = model_with_lines();
        let segment = model
            .reproduce_segment(
                SegSource::Line,
                0,
                4,
                16,
                Some("seg1"),
                Some("pn"),
                Some("$1"),
                None,
            )
            .unwrap();
        assert_eq!(segment.extraction_ref(), "$1");
        assert!(model.add_segment_range(1, 4, 12));
        assert_eq!(model.segments_of(0).unwrap()[0].extraction_ref(), "$seg1");

        // 混合引用整体回落组名；$$ 字面转义不动
        let mixed = model
            .reproduce_segment(
                SegSource::Line,
                0,
                0,
                3,
                Some("seg3"),
                Some("x"),
                Some("$1$seg2"),
                None,
            )
            .unwrap();
        let literal = model
            .reproduce_segment(
                SegSource::Line,
                1,
                0,
                3,
                Some("seg4"),
                Some("y"),
                Some("$$"),
                None,
            )
            .unwrap();
        assert!(model.add_segment_range(1, 4, 12));
        assert_eq!(
            model
                .segments_of(0)
                .unwrap()
                .iter()
                .find(|s| s.group_name() == mixed.group_name())
                .unwrap()
                .extraction_ref(),
            "$seg3"
        );
        assert_eq!(
            model
                .segments_of(1)
                .unwrap()
                .iter()
                .find(|s| s.group_name() == literal.group_name())
                .unwrap()
                .extraction_ref(),
            "$$"
        );
    }

    #[test]
    fn should_track_work_for_cancel_guard() {
        let mut model = model_with_lines();
        assert!(!model.has_any_work());
        assert!(model.add_segment_range(1, 4, 12));
        assert!(model.has_any_work());
        let mut manual = model_with_lines();
        manual.manual_edit_ocr_rule(Some("PN[::]"));
        assert!(manual.has_any_work());

        let mut ignored_only = model_with_lines();
        assert!(ignored_only.register_ignored_range(1, 4, 12));
        assert!(ignored_only.has_ocr_rules());
        assert!(ignored_only.has_any_work());
        assert!(!ignored_only.has_qr_rules());
    }

    #[test]
    fn should_register_and_cancel_ignored_ranges_with_segment_priority() {
        let mut model = model_with_lines();
        assert!(model.register_ignored_range(0, 2, 14));
        assert!(model.add_segment_range(0, 4, 10));
        assert_eq!(
            model.ignored_ranges_of(0).unwrap(),
            &[FoldedRange::new(2, 4), FoldedRange::new(10, 14)]
        );
        assert!(!model.register_ignored_range(0, 2, 4));
        assert!(model.cancel_ignored_range(0, 2, 4));
        assert_eq!(
            model.ignored_ranges_of(0).unwrap(),
            &[FoldedRange::new(10, 14)]
        );
        // 段吸收忽略区间重叠（行 1 文本长度 12，请求区间越界钳制）
        assert!(model.register_ignored_range(1, 2, 14));
        assert!(model.add_segment_range(1, 4, 10));
        assert_eq!(
            model.ignored_ranges_of(1).unwrap(),
            &[FoldedRange::new(2, 4), FoldedRange::new(10, 12)]
        );
    }

    #[test]
    fn should_bulk_mark_and_restore_unmarked_lines() {
        let mut model = WorkbenchModel::new();
        model.load_lines(&["AAA", "", "BBB"], "");
        assert!(model.add_segment_range(0, 0, 3));
        assert!(model.manual_edit_line_rule(2, Some("BBB")));
        model.manual_edit_ocr_rule(Some("MANUAL-MASTER"));
        let marked = model.mark_unmarked_lines_as_ignored();
        assert_eq!(marked, vec![2]);
        assert!(model.ignored_ranges_of(0).unwrap().is_empty());
        assert!(model.ignored_ranges_of(1).unwrap().is_empty());
        assert_eq!(
            model.ignored_ranges_of(2).unwrap(),
            &[FoldedRange::new(0, 3)]
        );
        assert_eq!(model.manual_line_rule(2), None);
        assert_eq!(model.manual_ocr_rule(), None);

        // 幂等：已标记行不重复标记，既有锁不动
        assert!(model.manual_edit_line_rule(0, Some("PN[::]")));
        model.manual_edit_ocr_rule(Some("MANUAL-MASTER"));
        assert!(model.mark_unmarked_lines_as_ignored().is_empty());
        assert_eq!(model.manual_line_rule(0), Some("PN[::]"));
        assert_eq!(model.manual_ocr_rule(), Some("MANUAL-MASTER"));

        // 恢复：清空批量标记行忽略区间，段与既有忽略区间保留
        let mut restore = WorkbenchModel::new();
        restore.load_lines(&["AAA", "BBB", "CCC"], "");
        assert!(restore.add_segment_range(0, 0, 3));
        assert!(restore.register_ignored_range(2, 0, 3));
        let marked = restore.mark_unmarked_lines_as_ignored();
        assert_eq!(marked, vec![1]);
        restore.manual_edit_ocr_rule(Some("MANUAL-MASTER"));
        assert!(restore.remove_ignored_ranges_of_lines(&marked));
        assert!(restore.ignored_ranges_of(1).unwrap().is_empty());
        assert!(restore.ignored_ranges_of(0).unwrap().is_empty());
        assert_eq!(
            restore.ignored_ranges_of(2).unwrap(),
            &[FoldedRange::new(0, 3)]
        );
        assert_eq!(restore.manual_ocr_rule(), None);
        assert!(!restore.remove_ignored_ranges_of_lines(&marked));
    }

    #[test]
    fn should_manage_qr_ignored_ranges_and_bulk_marking() {
        let mut model = WorkbenchModel::new();
        model.load_qr_contents(&["ABCDEFGHXY"]);
        assert!(model.add_qr_segment(3, 5));
        assert!(model.register_qr_ignored_range(6, 8));
        let added = model.mark_qr_unmarked_as_ignored();
        assert_eq!(
            added,
            vec![
                FoldedRange::new(0, 3),
                FoldedRange::new(5, 6),
                FoldedRange::new(8, 10)
            ]
        );
        // 恢复：批量区间内残留（段拆分出来的）一并移除，既有 [6,8) 保留
        assert!(model.add_qr_segment(0, 1));
        model.manual_edit_qr_rule(Some("MANUAL-QR"));
        assert_eq!(model.remove_qr_ignored_ranges_contained_in(&added), 3);
        assert_eq!(model.qr_ignored_ranges(), &[FoldedRange::new(6, 8)]);
        assert_eq!(model.manual_qr_rule(), None);
        assert_eq!(model.remove_qr_ignored_ranges_contained_in(&added), 0);

        // 空内容/未选中码：无操作
        let mut empty = WorkbenchModel::new();
        assert!(empty.mark_qr_unmarked_as_ignored().is_empty());
        empty.load_qr_contents(&[""]);
        assert!(empty.mark_qr_unmarked_as_ignored().is_empty());
    }

    #[test]
    fn should_clear_qr_ignored_ranges_on_select_and_reload() {
        let mut model = WorkbenchModel::new();
        model.load_qr_contents(&["*A123B456C789", "*X9*Y8"]);
        assert!(model.register_qr_ignored_range(5, 13));
        assert!(!model.qr_ignored_ranges().is_empty());
        assert!(model.select_qr(1));
        assert!(model.qr_ignored_ranges().is_empty());
        assert!(model.register_qr_ignored_range(1, 3));
        model.load_qr_contents(&["*NEW*"]);
        assert!(model.qr_ignored_ranges().is_empty());
        assert_eq!(model.selected_qr_index(), Some(0));
    }

    #[test]
    fn should_manage_qr_selection_and_manual_entries() {
        let mut model = WorkbenchModel::new();
        model.load_qr_contents(&["SCANNED"]);
        assert!(model.add_qr_segment(0, 7));
        let index = model.add_qr_content("MANUAL");
        assert_eq!(index, 1);
        assert_eq!(model.qr_contents(), vec!["SCANNED", "MANUAL"]);
        assert_eq!(model.selected_qr_index(), Some(1));
        assert!(!model.is_qr_manual(0));
        assert!(model.is_qr_manual(1));
        assert!(model.qr_segments().is_empty());

        // 替换选中码：清空标记与手改锁，手动标志保留
        model.load_qr_contents(&["ABC123"]);
        assert!(model.add_qr_segment(0, 3));
        model.manual_edit_qr_rule(Some("LOCKED"));
        assert!(model.replace_qr_content(0, "XYZ789"));
        assert_eq!(model.qr_contents(), vec!["XYZ789"]);
        assert!(model.qr_segments().is_empty());
        assert_eq!(model.manual_qr_rule(), None);
        assert!(!model.is_qr_manual(0));

        // 替换未选中码不影响当前标记
        model.load_qr_contents(&["SELECTED", "OTHER"]);
        assert!(model.add_qr_segment(0, 8));
        assert!(model.replace_qr_content(1, "REPLACED"));
        assert_eq!(model.qr_segments().len(), 1);

        // 越界/扫码条目删除拒绝
        assert!(!model.replace_qr_content(2, "X"));
        assert!(!model.remove_qr_content(2));
        assert!(!model.remove_qr_content(0));
        assert_eq!(model.qr_contents(), vec!["SELECTED", "REPLACED"]);
    }

    #[test]
    fn should_remove_manual_qr_and_degrade_selection() {
        let mut model = WorkbenchModel::new();
        model.load_qr_contents(&["S1", "S2"]);
        let m1 = model.add_qr_content("M1");
        let m2 = model.add_qr_content("M2");
        assert_eq!(m2, 3);
        assert!(model.remove_qr_content(m2));
        assert_eq!(model.selected_qr_index(), Some(2));
        assert!(model.remove_qr_content(m1));
        assert_eq!(model.selected_qr_index(), Some(1));
        assert_eq!(model.qr_contents(), vec!["S1", "S2"]);
        assert!(model.qr_segments().is_empty());

        // 删除选中码之前的条目：选中索引前移，标记保持
        let mut shift = WorkbenchModel::new();
        shift.load_qr_contents(&["S1"]);
        shift.add_qr_content("M1");
        shift.add_qr_content("M2");
        assert!(shift.add_qr_segment(0, 2));
        assert!(shift.remove_qr_content(1));
        assert_eq!(shift.selected_qr_index(), Some(1));
        assert_eq!(shift.qr_contents(), vec!["S1", "M2"]);
        assert_eq!(shift.qr_segments().len(), 1);

        // 删空列表：选中哨兵 None，标记与合成输入清空
        let mut only = WorkbenchModel::new();
        let index = only.add_qr_content("ONLY");
        assert!(only.add_qr_segment(0, 2));
        assert!(only.remove_qr_content(index));
        assert_eq!(only.qr_count(), 0);
        assert_eq!(only.selected_qr_index(), None);
        assert!(only.qr_segments().is_empty());
        assert!(only.qr_compose_input().marks.is_empty());
    }

    #[test]
    fn should_reject_same_field_on_same_range_siblings() {
        let mut model = model_with_lines();
        assert!(model.add_segment_range(0, 4, 16));
        assert!(model.add_segment_range(0, 4, 16));
        let a = model.segments_of(0).unwrap()[0].clone();
        let b = model.segments_of(0).unwrap()[1].clone();
        assert!(model.set_segment_field(&a, Some("pn")));
        assert!(!model.set_segment_field(&b, Some("pn")));
        assert_eq!(model.segments_of(0).unwrap()[1].field(), None);
        assert_eq!(model.used_fields_of_same_range_siblings(&b), vec!["pn"]);
        assert!(model.set_segment_field(&b, Some("lot")));
        assert_eq!(model.used_fields_of_same_range_siblings(&b), vec!["pn"]);
        // 空白字段归一为清空
        assert!(model.set_segment_field(&a, Some("  ")));
        assert_eq!(model.segments_of(0).unwrap()[0].field(), None);
        assert!(model.set_segment_field(&b, Some("pn")));
    }

    #[test]
    fn should_inherit_and_sync_field_escape() {
        let mut model = model_with_lines();
        assert!(model.add_segment_range(0, 4, 7));
        assert!(model.add_segment_range(1, 4, 12));
        let seg1 = model.segments_of(0).unwrap()[0].clone();
        let seg2 = model.segments_of(1).unwrap()[0].clone();
        assert!(model.set_segment_field(&seg1, Some("pn")));
        assert!(model.set_segment_escape(&seg1, Some("l=>1")));
        // 新段选同字段：带入字段既有规则
        assert!(model.set_segment_field(&seg2, Some("pn")));
        assert_eq!(model.segments_of(1).unwrap()[0].escape(), Some("l=>1"));
        // 任一段编辑：同字段跨行同步
        assert!(model.set_segment_escape(&seg1, Some("l=>2")));
        assert_eq!(model.segments_of(1).unwrap()[0].escape(), Some("l=>2"));

        // 跨轨同字段同步
        model.load_qr_contents(&["*A123"]);
        assert!(model.add_qr_segment(1, 5));
        let qr_segment = model.qr_segments()[0].clone();
        assert!(model.set_segment_field(&qr_segment, Some("pn")));
        assert!(model.set_segment_escape(&seg1, Some("l=>3")));
        assert_eq!(model.qr_segments()[0].escape(), Some("l=>3"));
        assert_eq!(model.segments_of(1).unwrap()[0].escape(), Some("l=>3"));

        // 清空同步
        assert!(model.set_segment_escape(&seg1, None));
        assert_eq!(model.segments_of(1).unwrap()[0].escape(), None);
        assert_eq!(model.qr_segments()[0].escape(), None);

        // 非空显式配置不被带入覆盖；未归属段只更新自身
        let mut explicit = model_with_lines();
        assert!(explicit.add_segment_range(0, 4, 7));
        assert!(explicit.add_segment_range(0, 8, 11));
        let pn = explicit.segments_of(0).unwrap()[0].clone();
        let lot = explicit.segments_of(0).unwrap()[1].clone();
        assert!(explicit.set_segment_field(&pn, Some("pn")));
        assert!(explicit.set_segment_escape(&pn, Some("a=>b")));
        assert!(explicit.set_segment_escape(&lot, Some("x=>y")));
        assert!(explicit.set_segment_field(&lot, Some("lot")));
        assert_eq!(explicit.segments_of(0).unwrap()[1].escape(), Some("x=>y"));
    }

    #[test]
    fn should_release_manual_locks_when_tier_changes() {
        let mut model = model_with_lines();
        assert!(model.add_segment_range(0, 4, 16));
        let segment = model.segments_of(0).unwrap()[0].clone();
        model.manual_edit_ocr_rule(Some("LOCKED"));
        assert!(model.set_segment_tier(&segment, Some(ValueTier::Numeric)));
        assert_eq!(model.manual_ocr_rule(), None);
        assert_eq!(model.segments_of(0).unwrap()[0].tier(), ValueTier::Numeric);
        assert_eq!(model.segments_of(0).unwrap()[0].extraction_ref(), "$seg1");

        let mut qr = model_with_qr();
        assert!(qr.add_qr_segment(1, 5));
        let qr_segment = qr.qr_segments()[0].clone();
        qr.manual_edit_qr_rule(Some("LOCKED\\*QR"));
        assert!(qr.set_segment_tier(&qr_segment, Some(ValueTier::Numeric)));
        assert_eq!(qr.manual_qr_rule(), None);
        assert_eq!(qr.qr_segments()[0].tier(), ValueTier::Numeric);
    }

    #[test]
    fn should_reproduce_segments_and_ignored_ranges_with_clamping() {
        let mut model = model_with_lines();
        let segment = model
            .reproduce_segment(
                SegSource::Line,
                0,
                4,
                16,
                Some("lotno1"),
                Some("lotno"),
                Some("$lotno1"),
                Some("O=>0"),
            )
            .unwrap();
        assert_eq!(segment.text(), "ZXMP6A17GQTA");
        assert_eq!(segment.group_name(), "lotno1");
        assert_eq!(segment.field(), Some("lotno"));
        assert_eq!(segment.extraction_ref(), "$lotno1");
        assert_eq!(segment.escape(), Some("O=>0"));
        assert!(
            model
                .reproduce_segment(SegSource::Line, 0, 100, 200, Some("x"), None, None, None)
                .is_none()
        );
        assert!(
            model
                .reproduce_segment(SegSource::Line, 0, 5, 5, Some("x"), None, None, None)
                .is_none()
        );

        // 回显忽略区间：越界钳制；空区间返回 None
        model.load_lines(&["PN: ABC"], "");
        assert_eq!(
            model.reproduce_ignored_range(SegSource::Line, 0, 2, 100),
            Some(FoldedRange::new(2, 7))
        );
        assert_eq!(
            model.ignored_ranges_of(0).unwrap(),
            &[FoldedRange::new(2, 7)]
        );
        assert!(
            model
                .reproduce_ignored_range(SegSource::Line, 0, 5, 5)
                .is_none()
        );
    }

    #[test]
    fn should_reproduce_qr_segment_and_skip_group_name_conflicts() {
        let mut model = WorkbenchModel::new();
        model.load_qr_contents(&["1,CC570B680002,AWVS00505040220M00,JBT9"]);
        let segment = model
            .reproduce_segment(
                SegSource::Qr,
                0,
                15,
                27,
                Some("lotno1"),
                Some("lotno"),
                Some("$lotno1"),
                None,
            )
            .unwrap();
        assert_eq!(segment.text(), "AWVS00505040");
        assert_eq!(model.qr_segments()[0].extraction_ref(), "$lotno1");

        // 回显占用 seg1：新段分配避让
        let mut lines = model_with_lines();
        lines
            .reproduce_segment(
                SegSource::Line,
                0,
                4,
                16,
                Some("seg1"),
                Some("lotno"),
                Some("$seg1"),
                None,
            )
            .unwrap();
        assert!(lines.add_segment_range(0, 0, 3));
        let new_segment = lines
            .segments_of(0)
            .unwrap()
            .iter()
            .find(|segment| segment.start() == 0)
            .unwrap();
        assert_eq!(new_segment.group_name(), "seg2");
    }

    #[test]
    fn should_snapshot_segment_configs_per_track() {
        let mut model = model_with_lines();
        assert!(model.add_segment_range(0, 4, 16));
        let line_segment = model.segments_of(0).unwrap()[0].clone();
        assert!(model.set_segment_field(&line_segment, Some("pn")));
        assert!(model.set_segment_tier(&line_segment, Some(ValueTier::Alphanumeric)));
        assert!(model.set_segment_escape(&line_segment, Some("A=>B")));
        assert!(model.register_ignored_range(0, 0, 3));
        model.manual_edit_ocr_rule(Some("MANUAL"));

        let snapshot = model.segment_config_snapshot(SegSource::Line);
        let config = snapshot.get("seg1").unwrap();
        assert_eq!(config.field.as_deref(), Some("pn"));
        assert_eq!(config.tier, ValueTier::Alphanumeric);
        assert_eq!(config.escape.as_deref(), Some("A=>B"));

        assert!(model.clear_line_marks_for_rebuild(0));
        assert!(model.segments_of(0).unwrap().is_empty());
        assert!(model.ignored_ranges_of(0).unwrap().is_empty());
        assert_eq!(model.manual_ocr_rule(), Some("MANUAL"));

        // 码轨快照按轨取图：跨轨同名 seg1 各归各轨
        model.load_qr_contents(&["*A123*B"]);
        assert!(model.add_qr_segment(2, 5));
        let qr_segment = model.qr_segments()[0].clone();
        assert!(model.set_segment_field(&qr_segment, Some("sn")));
        model.register_qr_ignored_range(6, 7);
        model.manual_edit_qr_rule(Some("QR-MANUAL"));
        let qr_snapshot = model.segment_config_snapshot(SegSource::Qr);
        assert_eq!(snapshot.get("seg1").unwrap().field.as_deref(), Some("pn"));
        assert_eq!(
            qr_snapshot.get("seg1").unwrap().field.as_deref(),
            Some("sn")
        );
        assert!(model.clear_qr_marks_for_rebuild());
        assert!(model.qr_segments().is_empty());
        assert_eq!(model.manual_qr_rule(), Some("QR-MANUAL"));
    }

    #[test]
    fn should_build_field_sources_grouped_by_field_and_track() {
        let mut model = model_with_lines();
        assert!(model.add_segment_range(0, 4, 16));
        assert!(model.add_segment_range(1, 4, 12));
        let first = model.segments_of(0).unwrap()[0].clone();
        let second = model.segments_of(1).unwrap()[0].clone();
        assert!(model.set_segment_field(&first, Some("lotno")));
        assert!(model.set_segment_field(&second, Some("lotno")));
        model.load_qr_contents(&["*AWVS00505040220M00,JBT9"]);
        assert!(model.add_qr_segment(16, 24));
        let qr_segment = model.qr_segments()[0].clone();
        assert!(model.set_segment_field(&qr_segment, Some("lotno")));

        let groups = model.field_sources("OCR-MASTER", "QR-MASTER");
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].field, "lotno");
        assert_eq!(groups[0].sources.len(), 2);
        assert_eq!(groups[0].sources[0].regex, "OCR-MASTER");
        assert!(!groups[0].sources[0].is_qr);
        assert_eq!(groups[0].sources[0].label, "识别文本");
        assert_eq!(groups[0].sources[0].segments.len(), 2);
        assert_eq!(groups[0].sources[1].regex, "QR-MASTER");
        assert!(groups[0].sources[1].is_qr);
        assert_eq!(groups[0].sources[1].label, "二维码");
    }

    #[test]
    fn should_expose_compose_inputs_and_anchor_mode() {
        let mut model = model_with_lines();
        assert!(model.add_segment_range(0, 4, 16));
        let segment = model.segments_of(0).unwrap()[0].clone();
        assert!(model.set_segment_field(&segment, Some("pn")));
        assert!(model.set_segment_tier(&segment, Some(ValueTier::Numeric)));
        assert!(model.register_ignored_range(1, 4, 12));
        let input = model.line_compose_input(0).unwrap();
        assert_eq!(input.text, "PN: ZXMP6A17GQTA");
        assert_eq!(input.marks.len(), 1);
        assert_eq!(input.marks[0].group_name, "seg1");
        assert_eq!(input.marks[0].tier, ValueTier::Numeric);
        assert!(input.ignored_ranges.is_empty());
        let second = model.line_compose_input(1).unwrap();
        assert_eq!(second.marks.len(), 0);
        assert_eq!(second.ignored_ranges, vec![FoldedRange::new(4, 12)]);

        assert!(!model.is_ocr_anchor_mode());
        model.set_ocr_anchor_mode(true);
        assert!(model.is_ocr_anchor_mode());

        model.load_qr_contents(&["*A123*B456"]);
        assert!(model.add_qr_segment(1, 5));
        let qr_input = model.qr_compose_input();
        assert_eq!(qr_input.content, "*A123*B456");
        assert_eq!(qr_input.marks.len(), 1);
        assert_eq!(qr_input.marks[0].group_name, "seg1");
        assert_eq!(qr_input.marks[0].text, "A123");
    }

    #[test]
    fn should_compute_line_geometry_and_hit_tests() {
        let mut model = WorkbenchModel::new();
        model.load_ocr_blocks(&[block("ABCD", 10, 20, 40, 10), block("EF", 10, 40, 20, 10)]);
        let line = model.line_track().line(0).unwrap();
        assert_eq!(line.utf16_len(), 4);
        assert_eq!(
            line.bounds(),
            Some(super::LineBounds {
                x: 10.0,
                y: 20.0,
                width: 40.0,
                height: 10.0
            })
        );
        assert_eq!(line.hit_test(10.0, 25.0), Some(0));
        assert_eq!(line.hit_test(19.0, 25.0), Some(0));
        assert_eq!(line.hit_test(20.0, 25.0), Some(1));
        assert_eq!(line.hit_test(49.9, 25.0), Some(3));
        assert_eq!(line.hit_test(50.0, 25.0), Some(4));
        assert_eq!(line.hit_test(9.0, 25.0), Some(0));
        assert_eq!(line.hit_test(10.0, 15.0), None);
        assert_eq!(
            line.char_bounds(1),
            Some(super::CharBounds {
                x: 20.0,
                y: 20.0,
                width: 10.0,
                height: 10.0
            })
        );
        assert_eq!(line.char_bounds(4), None);
        assert_eq!(
            line.range_bounds(1, 3),
            Some(super::LineBounds {
                x: 20.0,
                y: 20.0,
                width: 20.0,
                height: 10.0
            })
        );
        assert_eq!(line.range_bounds(3, 3), None);
        assert_eq!(
            model.line_track().hit_test(15.0, 45.0),
            Some(super::LineHit {
                line_index: 1,
                char_offset: 0
            })
        );
        assert_eq!(model.line_track().hit_test(15.0, 100.0), None);

        // 载入块清除既有标记与锁
        let mut marked = model_with_lines();
        assert!(marked.add_segment_range(0, 4, 16));
        marked.manual_edit_ocr_rule(Some("MANUAL"));
        marked.load_ocr_blocks(&[block("NEW", 0, 0, 30, 10)]);
        assert!(marked.segments_of(0).unwrap().is_empty());
        assert_eq!(marked.manual_ocr_rule(), None);
        assert_eq!(marked.line_text(0), Some("NEW"));
    }

    #[test]
    fn should_handle_utf16_segments_and_geometry() {
        let mut model = WorkbenchModel::new();
        model.load_ocr_blocks(&[block("A😀B", 0, 0, 40, 10)]);
        assert_eq!(model.line_track().line(0).unwrap().utf16_len(), 4);
        assert!(model.add_segment_range(0, 1, 3));
        assert_eq!(model.segments_of(0).unwrap()[0].text(), "😀");
        assert_eq!(
            model.segments_of(0).unwrap()[0].end(),
            3,
            "段偏移按 UTF-16 码元"
        );
        // 行列命中偏移为 UTF-16 码元
        assert_eq!(
            model.line_track().hit_test(30.0, 5.0),
            Some(super::LineHit {
                line_index: 0,
                char_offset: 3
            })
        );
    }

    #[test]
    fn should_keep_snapshot_and_revision_in_sync() {
        let mut model = model_with_lines();
        let start = model.revision();
        assert!(model.add_segment_range(0, 4, 16));
        assert!(model.revision() > start);
        let snapshot = model.snapshot();
        assert_eq!(snapshot.revision, model.revision());
        assert_eq!(snapshot.lines.len(), 2);
        assert_eq!(snapshot.lines[0].segments.len(), 1);
        assert_eq!(snapshot.lines[0].text, "PN: ZXMP6A17GQTA");
        assert_eq!(snapshot.qr.entries.len(), 0);

        assert_eq!(model.add_qr_content("MANUAL"), 0);
        let snapshot = model.snapshot();
        assert_eq!(snapshot.qr.entries.len(), 1);
        assert_eq!(snapshot.qr.selected, Some(0));
        assert!(snapshot.qr.entries[0].is_manual());

        // 快照与后续变更隔离
        assert!(model.set_segment_field(&model.segments_of(0).unwrap()[0].clone(), Some("pn")));
        assert_eq!(snapshot.lines[0].segments[0].field(), None);
    }

    #[test]
    fn should_not_panic_on_out_of_range_operations() {
        let mut model = model_with_lines();
        assert!(!model.add_segment_range(9, 0, 2));
        assert!(!model.register_ignored_range(9, 0, 2));
        assert!(!model.cancel_ignored_range(9, 0, 2));
        assert!(!model.clear_line_segments(9));
        assert!(!model.manual_edit_line_rule(9, Some("X")));
        assert!(model.segments_of(9).is_none());
        assert!(model.ignored_ranges_of(9).is_none());
        assert!(model.line_compose_input(9).is_none());
        assert!(!model.select_qr(0));
        assert!(!model.replace_qr_content(0, "X"));
        assert!(!model.remove_qr_content(0));
        assert!(!model.add_qr_segment(0, 1));
        assert!(!model.register_qr_ignored_range(0, 1));
        assert!(model.qr_compose_input().marks.is_empty());
        assert!(!model.clear_line_marks_for_rebuild(9));
        let orphan = SegmentEntry::new(SegSource::Line, 0, 0, 1, "x", "ghost");
        assert!(!model.remove_segment(&orphan));
        assert!(!model.set_segment_field(&orphan, Some("pn")));
        assert!(!model.set_segment_tier(&orphan, None));
        assert!(!model.set_segment_escape(&orphan, None));
        assert!(model.used_fields_of_same_range_siblings(&orphan).is_empty());
    }

    #[test]
    fn should_clear_qr_segments_and_manual_lock() {
        let mut model = WorkbenchModel::new();
        model.load_qr_contents(&["*A123*B456"]);
        assert!(model.add_qr_segment(1, 5));
        model.manual_edit_qr_rule(Some("STALE\\*MANUAL"));
        assert!(model.remove_segment(&model.qr_segments()[0].clone()));
        assert_eq!(model.manual_qr_rule(), None);
        assert!(model.qr_segments().is_empty());
        assert!(model.add_qr_segment(1, 5));
        assert_eq!(model.qr_segments()[0].group_name(), "seg2");

        model.manual_edit_qr_rule(Some("PENDING"));
        assert!(model.clear_qr_segments());
        assert!(model.qr_segments().is_empty());
        assert_eq!(model.manual_qr_rule(), None);

        // 恢复语义：仅清锁，选段保留
        let mut keep = model_with_qr();
        assert!(keep.add_qr_segment(1, 5));
        keep.manual_edit_qr_rule(Some("*X*"));
        assert_eq!(keep.manual_qr_rule(), Some("*X*"));
        assert!(keep.reset_qr_master_rule_to_auto());
        assert_eq!(keep.manual_qr_rule(), None);
        assert_eq!(keep.qr_segments().len(), 1);
    }

    #[test]
    fn should_keep_group_names_for_underscore_fields_and_fields_do_not_rename() {
        let mut model = WorkbenchModel::new();
        model.load_lines(&["MF_DATE 20260826 12345"], "");
        assert!(model.add_segment_range(0, 8, 16));
        let segment = model.segments_of(0).unwrap()[0].clone();
        assert!(model.set_segment_field(&segment, Some("mf_date")));
        let updated = model.segments_of(0).unwrap()[0].clone();
        assert_eq!(updated.group_name(), "seg1");
        assert_eq!(updated.extraction_ref(), "$seg1");

        let mut codes = WorkbenchModel::new();
        codes.load_lines(&["SUP A SKU 2026"], "");
        for (start, end, field) in [
            (4, 5, "sup_mtrl_code"),
            (6, 9, "sku_code"),
            (10, 14, "2026lot"),
        ] {
            assert!(codes.add_segment_range(0, start, end));
            let segment = codes
                .segments_of(0)
                .unwrap()
                .iter()
                .find(|segment| segment.start() == start)
                .unwrap()
                .clone();
            assert!(codes.set_segment_field(&segment, Some(field)));
        }
        assert_eq!(
            codes
                .segments_of(0)
                .unwrap()
                .iter()
                .map(SegmentEntry::group_name)
                .collect::<Vec<_>>(),
            vec!["seg1", "seg2", "seg3"]
        );
    }

    #[test]
    fn should_respect_anchor_mode_and_manual_rule_independence() {
        let mut model = model_with_lines();
        assert!(model.add_segment_range(0, 4, 16));
        assert!(model.add_segment_range(1, 4, 12));
        model.manual_edit_ocr_rule(Some("MANUAL-MASTER"));
        model.set_ocr_anchor_mode(true);
        assert_eq!(model.manual_ocr_rule(), Some("MANUAL-MASTER"));
        assert!(model.is_ocr_anchor_mode());
    }

    #[test]
    fn should_expose_text_line_fields() {
        let line = TextLine::new(3, "TEXT", None);
        assert_eq!(line.index(), 3);
        assert_eq!(line.text(), "TEXT");
        assert_eq!(line.bounds(), None);
        assert_eq!(line.utf16_len(), 4);
        assert_eq!(line.char_bounds(0), None);
        assert_eq!(line.hit_test(1.0, 1.0), None);
        let empty = LineTrack::from_texts(&["", "A"], "");
        assert_eq!(empty.len(), 2);
        assert!(!empty.is_empty());
        assert_eq!(empty.text(0), Some(""));
        assert_eq!(empty.text(2), None);
        assert_eq!(empty.full_text(), "");
        assert_eq!(QrOrigin::default(), QrOrigin::Scanned);
    }

    #[test]
    fn should_exclude_segment_overlap_when_marking_ignored() {
        let mut line = model_with_lines();
        assert!(line.add_segment_range(0, 4, 10));
        assert!(line.register_ignored_range(0, 8, 14));
        assert_eq!(
            line.ignored_ranges_of(0).unwrap(),
            &[FoldedRange::new(10, 14)]
        );

        let mut qr = WorkbenchModel::new();
        qr.load_qr_contents(&["*A123B456C789*"]);
        assert!(qr.add_qr_segment(1, 5));
        assert!(qr.register_qr_ignored_range(3, 9));
        assert_eq!(qr.qr_ignored_ranges(), &[FoldedRange::new(5, 9)]);
        assert!(!qr.register_qr_ignored_range(5, 9));
        assert!(qr.cancel_qr_ignored_range(9, 5));
        assert!(qr.qr_ignored_ranges().is_empty());
    }

    #[test]
    fn should_keep_partial_overlap_segments_as_independent_groups() {
        let mut line = model_with_lines();
        assert!(line.add_segment_range(0, 4, 10));
        assert!(line.add_segment_range(0, 8, 16));
        assert_eq!(line.compose_group_numbers(0), vec![1, 2]);

        let mut qr = WorkbenchModel::new();
        qr.load_qr_contents(&["*AWVS00505040220M00,JBT9"]);
        assert!(qr.add_qr_segment(1, 12));
        assert!(qr.add_qr_segment(6, 18));
        assert_eq!(
            qr.qr_segments()
                .iter()
                .map(SegmentEntry::group_no)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[test]
    fn should_handle_full_line_empty_line_and_out_of_range_edges() {
        let mut model = WorkbenchModel::new();
        model.load_lines(&["ABC", ""], "");
        assert!(model.add_segment_range(0, 0, 3));
        assert_eq!(model.segments_of(0).unwrap()[0].text(), "ABC");
        assert!(!model.add_segment_range(0, 100, 200));
        assert!(!model.add_segment_range(1, 0, 0));
        assert!(!model.register_ignored_range(1, 0, 0));

        // 整行忽略区间先标，再整行选段：段吸收重叠，忽略区间清空
        let mut folded = WorkbenchModel::new();
        folded.load_lines(&["ABC"], "");
        assert!(folded.register_ignored_range(0, 0, 3));
        assert_eq!(
            folded.ignored_ranges_of(0).unwrap(),
            &[FoldedRange::new(0, 3)]
        );
        assert!(folded.add_segment_range(0, 0, 3));
        assert!(folded.ignored_ranges_of(0).unwrap().is_empty());
        assert!(folded.has_ocr_rules());
    }

    #[test]
    fn should_feed_model_sources_into_confirm_plan() {
        let mut model = model_with_lines();
        assert!(model.add_segment_range(0, 4, 16));
        assert!(model.add_segment_range(1, 4, 12));
        let first = model.segments_of(0).unwrap()[0].clone();
        let second = model.segments_of(1).unwrap()[0].clone();
        assert!(model.set_segment_field(&first, Some("lotno")));
        assert!(model.set_segment_field(&second, Some("lotno")));
        model.load_qr_contents(&["*AWVS00505040220M00,JBT9"]);
        assert!(model.add_qr_segment(16, 24));
        let qr_segment = model.qr_segments()[0].clone();
        assert!(model.set_segment_field(&qr_segment, Some("lotno")));

        let mut collector = ConfirmCollector::new();
        collector.add_model_sources(&model, "OCR-MASTER", "QR-MASTER");
        collector.set_ocr_master_rule(Some("OCR-MASTER"));
        collector.set_qr_master_rule(Some("QR-MASTER"), 1);
        let plan = collector.build(&[], "", "");
        assert_eq!(plan.new_rules.len(), 1);
        let rule = &plan.new_rules[0];
        assert_eq!(rule.ocr_expression.as_deref(), Some("$seg1$seg2"));
        assert_eq!(rule.qrcode_expression.as_deref(), Some("$seg1"));
        assert_eq!(rule.source_label, "识别文本 / 二维码");
        assert_eq!(
            plan.ocr_master_rule_plan
                .as_ref()
                .and_then(|master| master.new_value.as_deref()),
            Some("OCR-MASTER")
        );
        assert_eq!(
            plan.qr_master_rule_plan
                .as_ref()
                .and_then(|master| master.new_value.as_deref()),
            Some("QR-MASTER")
        );
    }

    #[test]
    fn should_detect_ref_mismatches_against_manual_rules() {
        // 文字轨：自洽无失配；手改丢弃 seg1 命名组 -> 失配
        let mut model = model_with_lines();
        assert!(model.add_segment_range(0, 4, 16));
        let segment = model.segments_of(0).unwrap()[0].clone();
        assert!(model.set_segment_field(&segment, Some("lotno")));
        assert!(model.ocr_ref_mismatch("(?<seg1>\\S+)").is_empty());
        assert_eq!(
            model
                .ocr_ref_mismatch("(?<other>\\S+)")
                .iter()
                .map(|segment| segment.extraction_ref())
                .collect::<Vec<_>>(),
            vec!["$seg1"]
        );
        assert!(model.ocr_ref_mismatch("").is_empty());
        assert!(model.ocr_ref_mismatch("   ").is_empty());

        // 行轨：逐行独立校验，数字组号越界失配
        assert_eq!(model.line_ref_mismatch(0, "(?<x1>.+)").len(), 1);
        let mut numeric = model_with_lines();
        numeric
            .reproduce_segment(
                SegSource::Line,
                0,
                4,
                16,
                Some("seg1"),
                Some("pn"),
                Some("$2"),
                None,
            )
            .unwrap();
        assert_eq!(
            numeric.line_ref_mismatch(0, "PN[:：]\\s*(?<x1>.+)").len(),
            1
        );
        let mut overflow = model_with_lines();
        overflow
            .reproduce_segment(
                SegSource::Line,
                0,
                4,
                16,
                Some("seg1"),
                Some("pn"),
                Some("$99999999999999999999"),
                None,
            )
            .unwrap();
        assert_eq!(
            overflow.line_ref_mismatch(0, "PN[:：]\\s*(?<x1>.+)").len(),
            1
        );

        // 码轨：手改业务组名 -> $seg1/$seg2 失配
        let mut qr = WorkbenchModel::new();
        qr.load_qr_contents(&["*A123*B456*C789"]);
        assert!(qr.add_qr_segment(1, 5));
        assert!(qr.add_qr_segment(11, 15));
        assert!(
            qr.qr_ref_mismatch("(?<seg1>[^\\*]*)(?<seg2>[^\\*]*)")
                .is_empty()
        );
        assert_eq!(
            qr.qr_ref_mismatch("\\*P(?<lotno1>[^\\*]*)\\*1P(?<mfdate1>[^\\*]*)")
                .len(),
            2
        );
    }

    #[test]
    fn should_align_qr_group_numbers_for_nested_and_same_range_segments() {
        let mut model = WorkbenchModel::new();
        model.load_qr_contents(&["1,CC570B680002,AWVS00505040220M00,JBT9"]);
        assert!(model.add_qr_segment(15, 27));
        assert!(model.add_qr_segment(16, 24));
        let outer = model
            .qr_segments()
            .iter()
            .find(|segment| segment.end() == 27)
            .unwrap();
        let inner = model
            .qr_segments()
            .iter()
            .find(|segment| segment.end() == 24)
            .unwrap();
        assert_eq!(outer.group_no(), 1);
        assert_eq!(inner.group_no(), 2);

        // 同区间多段：按注册序嵌套（外组 1/内组 2）
        let mut same = WorkbenchModel::new();
        same.load_qr_contents(&["ABCDEF"]);
        let outer = same
            .reproduce_segment(
                SegSource::Qr,
                0,
                0,
                6,
                Some("outer"),
                None,
                Some("$outer"),
                None,
            )
            .unwrap();
        let inner = same
            .reproduce_segment(
                SegSource::Qr,
                0,
                0,
                6,
                Some("inner"),
                None,
                Some("$inner"),
                None,
            )
            .unwrap();
        let outer = same
            .qr_segments()
            .iter()
            .find(|segment| segment.group_name() == outer.group_name())
            .unwrap();
        let inner = same
            .qr_segments()
            .iter()
            .find(|segment| segment.group_name() == inner.group_name())
            .unwrap();
        assert_eq!(outer.group_no(), 1);
        assert_eq!(inner.group_no(), 2);
    }

    #[test]
    fn should_release_qr_manual_lock_on_copy_and_cancel_miss() {
        let mut model = WorkbenchModel::new();
        model.load_qr_contents(&["*A123B456C789*"]);
        assert!(model.add_qr_segment(1, 5));
        model.manual_edit_qr_rule(Some("STALE\\*MANUAL"));
        assert!(model.add_qr_segment(1, 5));
        assert_eq!(model.manual_qr_rule(), None);

        assert!(model.register_qr_ignored_range(5, 13));
        model.manual_edit_qr_rule(Some("MANUAL-QR"));
        assert!(!model.cancel_qr_ignored_range(1, 5));
        assert_eq!(model.qr_ignored_ranges(), &[FoldedRange::new(5, 13)]);
        assert_eq!(model.manual_qr_rule(), Some("MANUAL-QR"));
    }

    #[test]
    fn should_count_work_variants_for_cancel_guard() {
        let mut line_manual = model_with_lines();
        assert!(line_manual.manual_edit_line_rule(0, Some("X")));
        assert!(
            !line_manual.has_any_work(),
            "行级手改锁不计入取消保护(源语义)"
        );
        line_manual.manual_edit_ocr_rule(Some("Y"));
        assert!(line_manual.has_any_work());

        let mut qr_ignored = WorkbenchModel::new();
        qr_ignored.load_qr_contents(&["*A123B456C789"]);
        assert!(qr_ignored.register_qr_ignored_range(5, 13));
        assert!(qr_ignored.has_qr_rules());
        assert!(qr_ignored.has_any_work());

        let mut qr_manual = WorkbenchModel::new();
        qr_manual.load_qr_contents(&["ABC"]);
        qr_manual.manual_edit_qr_rule(Some("X"));
        assert!(qr_manual.has_any_work());
        assert!(!qr_manual.has_qr_rules());
    }

    #[test]
    fn should_clear_ignored_ranges_with_all_segments() {
        let mut model = model_with_lines();
        assert!(model.register_ignored_range(0, 10, 16));
        assert!(model.has_any_work());
        assert!(model.clear_all_line_segments());
        assert!(model.ignored_ranges_of(0).unwrap().is_empty());
        assert!(!model.has_any_work());
    }

    #[test]
    fn should_reject_same_field_on_qr_same_range_sibling() {
        let mut model = WorkbenchModel::new();
        model.load_qr_contents(&["1,CC570B680002,AWVS00505040220M00,JBT9"]);
        assert!(model.add_qr_segment(15, 27));
        assert!(model.add_qr_segment(15, 27));
        let a = model.qr_segments()[0].clone();
        let b = model.qr_segments()[1].clone();
        assert!(model.set_segment_field(&a, Some("lotno")));
        assert!(!model.set_segment_field(&b, Some("lotno")));
        assert_eq!(model.qr_segments()[1].field(), None);
        assert_eq!(model.used_fields_of_same_range_siblings(&b), vec!["lotno"]);
        assert!(model.used_fields_of_same_range_siblings(&a).is_empty());
        assert!(model.set_segment_field(&b, Some("sn")));
        assert_eq!(model.used_fields_of_same_range_siblings(&b), vec!["lotno"]);
    }

    #[test]
    fn should_preserve_manual_flag_and_clear_marks_on_selected_replace() {
        let mut model = WorkbenchModel::new();
        let index = model.add_qr_content("MANUAL");
        assert!(model.replace_qr_content(index, "EDITED"));
        assert!(model.is_qr_manual(index));
        assert!(model.remove_qr_content(index));
        assert!(model.qr_contents().is_empty());
    }

    #[test]
    fn should_exclude_reproduced_segment_overlap_when_reproducing_ignored() {
        let mut model = WorkbenchModel::new();
        model.load_lines(&["PN: ZXMP6A17GQTA-XYZ"], "");
        model
            .reproduce_segment(
                SegSource::Line,
                0,
                4,
                16,
                Some("lotno1"),
                Some("lotno"),
                Some("$lotno1"),
                None,
            )
            .unwrap();
        model.reproduce_ignored_range(SegSource::Line, 0, 10, 20);
        assert_eq!(
            model.ignored_ranges_of(0).unwrap(),
            &[FoldedRange::new(16, 20)]
        );
    }

    #[test]
    fn should_normalize_line_refs_when_bulk_marking() {
        let mut model = model_with_lines();
        model
            .reproduce_segment(
                SegSource::Line,
                0,
                4,
                16,
                Some("seg1"),
                Some("pn"),
                Some("$1"),
                None,
            )
            .unwrap();
        model.load_lines(&["AAA", "BBB"], "");
        model
            .reproduce_segment(
                SegSource::Line,
                0,
                0,
                3,
                Some("seg1"),
                Some("pn"),
                Some("$1"),
                None,
            )
            .unwrap();
        // 行 1 无标记：批量忽略使其成为最后操作者，数字引用规范回组名
        assert_eq!(model.mark_unmarked_lines_as_ignored(), vec![1]);
        assert_eq!(model.segments_of(0).unwrap()[0].extraction_ref(), "$seg1");
    }

    #[test]
    fn should_keep_remaining_group_when_one_of_nested_pair_removed() {
        let mut model = model_with_lines();
        assert!(model.add_segment_range(0, 4, 16)); // seg1（先注册 = 外组）
        assert!(model.add_segment_range(0, 4, 16)); // seg2（同区间嵌套内组）
        assert_eq!(model.segments_of(0).unwrap().len(), 2);

        assert!(model.remove_segment(&model.segments_of(0).unwrap()[0].clone()));
        let remaining = model.segments_of(0).unwrap()[0].clone();
        assert_eq!(remaining.group_name(), "seg2");
        assert_eq!(remaining.start(), 4);
        assert_eq!(remaining.end(), 16);
        assert_eq!(remaining.extraction_ref(), "$seg2");
        assert_eq!(remaining.group_no(), 1);

        assert!(model.remove_segment(&remaining));
        assert!(model.segments_of(0).unwrap().is_empty());
    }

    #[test]
    fn should_preserve_explicit_ref_when_field_changes_after_reproduce() {
        let mut model = model_with_lines();
        let segment = model
            .reproduce_segment(
                SegSource::Line,
                0,
                4,
                16,
                Some("seg1"),
                Some("lotno"),
                Some("$1"),
                None,
            )
            .unwrap();
        assert!(model.set_segment_field(&segment, Some("pn")));
        let updated = model.segments_of(0).unwrap()[0].clone();
        assert_eq!(updated.group_name(), "seg1");
        assert_eq!(updated.extraction_ref(), "$1");
    }

    #[test]
    fn should_restore_tier_without_releasing_locks_or_normalizing_refs() {
        let mut line = model_with_lines();
        assert!(line.manual_edit_line_rule(0, Some("LOCKED-LINE")));
        line.manual_edit_ocr_rule(Some("LOCKED-MASTER"));
        let segment = line
            .reproduce_segment(
                SegSource::Line,
                0,
                4,
                16,
                Some("seg1"),
                Some("pn"),
                Some("$1"),
                None,
            )
            .unwrap();
        // 回显注册本身不释放手改锁；恢复档位同样不释放、不规范化引用
        assert_eq!(line.manual_line_rule(0), Some("LOCKED-LINE"));
        assert_eq!(line.manual_ocr_rule(), Some("LOCKED-MASTER"));
        assert!(line.restore_segment_tier(&segment, ValueTier::Numeric));
        let updated = line.segments_of(0).unwrap()[0].clone();
        assert_eq!(updated.tier(), ValueTier::Numeric);
        assert_eq!(updated.extraction_ref(), "$1");
        assert_eq!(line.manual_line_rule(0), Some("LOCKED-LINE"));
        assert_eq!(line.manual_ocr_rule(), Some("LOCKED-MASTER"));

        let mut qr = WorkbenchModel::new();
        qr.load_qr_contents(&["*A123*B456"]);
        qr.manual_edit_qr_rule(Some("LOCKED-QR"));
        let qr_segment = qr
            .reproduce_segment(
                SegSource::Qr,
                0,
                1,
                5,
                Some("seg1"),
                Some("pn"),
                Some("$1"),
                None,
            )
            .unwrap();
        assert_eq!(qr.manual_qr_rule(), Some("LOCKED-QR"));
        assert!(qr.restore_segment_tier(&qr_segment, ValueTier::Alphanumeric));
        assert_eq!(qr.qr_segments()[0].tier(), ValueTier::Alphanumeric);
        assert_eq!(qr.qr_segments()[0].extraction_ref(), "$1");
        assert_eq!(qr.manual_qr_rule(), Some("LOCKED-QR"));
    }

    #[test]
    fn should_locate_segments_by_identity_when_group_names_duplicate() {
        let mut model = model_with_lines();
        let first = model
            .reproduce_segment(
                SegSource::Line,
                0,
                0,
                3,
                Some("dup"),
                Some("pn"),
                Some("$dup"),
                None,
            )
            .unwrap();
        let second = model
            .reproduce_segment(
                SegSource::Line,
                1,
                0,
                3,
                Some("dup"),
                Some("lot"),
                Some("$dup"),
                None,
            )
            .unwrap();
        assert_ne!(first.identity(), second.identity());

        // 按身份改一段不影响同名另一段
        assert!(model.set_segment_field(&first, Some("sn")));
        assert_eq!(model.segments_of(0).unwrap()[0].field(), Some("sn"));
        assert_eq!(model.segments_of(1).unwrap()[0].field(), Some("lot"));

        // 按身份删除同名一段，另一段保留
        assert!(model.remove_segment(&second));
        assert_eq!(model.segments_of(0).unwrap().len(), 1);
        assert!(model.segments_of(1).unwrap().is_empty());
        assert!(!model.remove_segment(&second));
    }
}
