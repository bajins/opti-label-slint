//! 标签块聚类与条码归属。
//!
//! 核心逻辑：把整图 OCR 文本行按空间邻近关系聚类为物理标签区域，分两级聚类——
//! 行级并查集按较小行高阈值合并相交或邻近行框；块级按包围盒行带/列带迭代归并，
//! 归并后的并集包围盒参与下一轮判定。条码按外接矩形中心点归属标签块
//! （包围盒按宽高 5%、至少 1px 扩边，多块命中取面积最小者），无位置码广播到每个块末尾。
//! 设计意图：纯逻辑无状态，阈值、间隙计算、迭代顺序与块内行序逐项对齐源项目
//! `LabelBlockClusterer` 与 `OcrService` 的块归属实现，保证块划分与码归属结果一致。

use crate::javacompat::str::java_is_blank;
use crate::model::ocr::{Barcode, BarcodeBbox, QrCodeItem};

/// 行级垂直间隙阈值系数（相对两框较小行高）。
const VERTICAL_GAP_FACTOR: f64 = 1.2;
/// 行级水平间隙阈值系数（相对两框较小行高）。
const HORIZONTAL_GAP_FACTOR: f64 = 1.5;
/// 块级行带垂直重叠比例门槛（相对较矮块高度）。
const ROW_OVERLAP_RATIO: f64 = 0.6;
/// 块级行带水平间隙上限系数（相对较高块高度）。
const ROW_HEIGHT_GAP_FACTOR: f64 = 1.2;
/// 块级行带水平间隙上限系数（相对两块中位行高较大者）。
const ROW_GAP_FACTOR: f64 = 5.5;
/// 块级行带允许的中位行高尺度比上限。
const ROW_SCALE_RATIO: f64 = 4.0;
/// 块级列带水平重叠比例门槛（相对较窄块宽度）。
const COLUMN_OVERLAP_RATIO: f64 = 0.6;
/// 块级列带垂直间隙上限系数（相对两块中位行高较大者）。
const COLUMN_GAP_FACTOR: f64 = 2.0;
/// 块级列带允许的中位行高尺度比上限。
const COLUMN_SCALE_RATIO: f64 = 2.0;

/// OCR 引擎返回的单行文本框，对应源 `OcrService.OcrTextBlock`。
#[derive(Debug, Clone, PartialEq)]
pub struct OcrTextBlock {
    /// 行文本。
    pub text: String,
    /// 左上角 x 坐标。
    pub x: i32,
    /// 左上角 y 坐标。
    pub y: i32,
    /// 宽度。
    pub width: i32,
    /// 高度。
    pub height: i32,
    /// 识别置信度。
    pub confidence: f32,
}

/// 同一物理标签上的行分组及其并集包围盒。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LabelBlock {
    /// 并集包围盒左上角 x 坐标。
    pub x: i32,
    /// 并集包围盒左上角 y 坐标。
    pub y: i32,
    /// 并集包围盒宽度。
    pub width: i32,
    /// 并集包围盒高度。
    pub height: i32,
    /// 块文本：块内非 Java 空白行按引擎原序以 `\n` 原样拼接。
    pub text: String,
    /// 块内行下标（升序，对应引擎输入原序）。
    pub line_indices: Vec<usize>,
}

impl LabelBlock {
    /// 计算包围盒面积，供多块重叠归属时按最小面积裁决。
    #[must_use]
    pub fn area(&self) -> i64 {
        i64::from(self.width) * i64::from(self.height)
    }

    /// 由行下标集合构造标签块：包围盒取对应行框并集，文本跳过 Java 空白行后拼接。
    ///
    /// 形参 `lines`：引擎原序的文本行列表；
    /// 形参 `indices`：组成该块的行下标（保持调用方给定顺序）；越界下标忽略。
    #[must_use]
    pub fn new_from_lines(lines: &[OcrTextBlock], indices: &[usize]) -> Self {
        let mut bounds: Option<(i32, i32, i32, i32)> = None;
        let mut texts: Vec<&str> = Vec::new();
        for &index in indices {
            let Some(line) = lines.get(index) else {
                continue;
            };
            let right = line.x + line.width;
            let bottom = line.y + line.height;
            bounds = Some(match bounds {
                None => (line.x, line.y, right, bottom),
                Some((min_x, min_y, max_x, max_y)) => (
                    min_x.min(line.x),
                    min_y.min(line.y),
                    max_x.max(right),
                    max_y.max(bottom),
                ),
            });
            // 过滤口径与源标签块构造一致：Java 空白行不参与块文本。
            if !java_is_blank(&line.text) {
                texts.push(&line.text);
            }
        }
        let (x, y, width, height) = match bounds {
            Some((min_x, min_y, max_x, max_y)) => (min_x, min_y, max_x - min_x, max_y - min_y),
            None => (0, 0, 0, 0),
        };
        Self {
            x,
            y,
            width,
            height,
            text: texts.join("\n"),
            line_indices: indices.to_vec(),
        }
    }
}

/// 把 OCR 文本行聚类为物理标签块。
///
/// 先做行级并查集两两判交，再做块级行带/列带迭代归并；块按首次出现顺序输出，
/// 块内行保持引擎原序。
///
/// 形参 `lines`：引擎原序的文本行列表；空输入返回空列表。
#[must_use]
pub fn cluster(lines: &[OcrTextBlock]) -> Vec<LabelBlock> {
    let count = lines.len();
    let mut parent: Vec<usize> = (0..count).collect();
    for (i, first) in lines.iter().enumerate() {
        for (j, second) in lines.iter().enumerate().skip(i + 1) {
            if should_merge(first, second) {
                union(&mut parent, i, j);
            }
        }
    }
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut root_slots: Vec<Option<usize>> = vec![None; count];
    for index in 0..count {
        let root = find(&mut parent, index);
        match root_slots[root] {
            Some(group_index) => groups[group_index].push(index),
            None => {
                root_slots[root] = Some(groups.len());
                groups.push(vec![index]);
            }
        }
    }
    merge_same_label_blocks(&mut groups, lines);
    groups
        .iter()
        .map(|group| LabelBlock::new_from_lines(lines, group))
        .collect()
}

/// 判断两个行框是否应合并到同一标签块。
///
/// 相交即合并；否则以较小行高为尺度，要求垂直间隙达标且水平重叠或水平间隙达标。
///
/// 形参 `a`：行框 a；
/// 形参 `b`：行框 b。
fn should_merge(a: &OcrTextBlock, b: &OcrTextBlock) -> bool {
    let overlap_x = (a.x + a.width).min(b.x + b.width) - a.x.max(b.x);
    let overlap_y = (a.y + a.height).min(b.y + b.height) - a.y.max(b.y);
    if overlap_x > 0 && overlap_y > 0 {
        return true;
    }
    // 间隙为负表示该轴已重叠；仅一轴重叠时另一轴仍须在阈值内，避免斜向远距离误并。
    let min_height = a.height.min(b.height);
    let vertical_gap = a.y.max(b.y) - (a.y + a.height).min(b.y + b.height);
    let horizontal_gap = a.x.max(b.x) - (a.x + a.width).min(b.x + b.width);
    f64::from(vertical_gap) <= VERTICAL_GAP_FACTOR * f64::from(min_height)
        && (overlap_x > 0
            || f64::from(horizontal_gap) <= HORIZONTAL_GAP_FACTOR * f64::from(min_height))
}

/// 块级迭代归并：反复合并处于同一行带或列带的块，直到不再变化。
///
/// 合并保持左操作数位置，块顺序仍为首次出现顺序；合并后行下标升序排列。
///
/// 形参 `groups`：行框下标分组（原地归并）；
/// 形参 `lines`：引擎原序的文本行列表（提供行框）。
fn merge_same_label_blocks(groups: &mut Vec<Vec<usize>>, lines: &[OcrTextBlock]) {
    let mut merged = true;
    while merged {
        merged = false;
        'scan: for i in 0..groups.len() {
            for j in (i + 1)..groups.len() {
                if is_same_label(&groups[i], &groups[j], lines) {
                    let tail = groups.remove(j);
                    groups[i].extend(tail);
                    groups[i].sort_unstable();
                    merged = true;
                    break 'scan;
                }
            }
        }
    }
}

/// 判断两个块是否属于同一物理标签（同一行带或同一列带）。
///
/// 形参 `first`：块 a 的行下标分组；
/// 形参 `second`：块 b 的行下标分组；
/// 形参 `lines`：引擎原序的文本行列表。
fn is_same_label(first: &[usize], second: &[usize], lines: &[OcrTextBlock]) -> bool {
    let a = union_bounds(first, lines);
    let b = union_bounds(second, lines);
    let median_a = median_height(first, lines);
    let median_b = median_height(second, lines);
    let max_median = median_a.max(median_b);
    let min_median = median_a.min(median_b);
    is_row_band_aligned(a, b, max_median, min_median)
        || is_column_band_aligned(a, b, max_median, min_median)
}

/// 行带对齐：垂直重叠充分（标签内左右并排），水平间隙不超过块高度与中位行高上限的较小者。
///
/// 形参 `a`：块 a 的包围盒；
/// 形参 `b`：块 b 的包围盒；
/// 形参 `max_median`：两块中位行高的较大者；
/// 形参 `min_median`：两块中位行高的较小者。
fn is_row_band_aligned(a: Bounds, b: Bounds, max_median: f64, min_median: f64) -> bool {
    let min_height = a.height.min(b.height);
    if min_height <= 0 || min_median <= 0.0 || max_median > min_median * ROW_SCALE_RATIO {
        return false;
    }
    let overlap_y = a.bottom().min(b.bottom()) - a.y.max(b.y);
    if overlap_y <= 0 || f64::from(overlap_y) < ROW_OVERLAP_RATIO * f64::from(min_height) {
        return false;
    }
    let horizontal_gap = a.x.max(b.x) - a.right().min(b.right());
    // 双上限取较小者：块高度上限约束相对块尺寸的距离，中位行高上限消除对行数的依赖。
    let allowed_gap = (ROW_HEIGHT_GAP_FACTOR * f64::from(a.height.max(b.height)))
        .min(ROW_GAP_FACTOR * max_median);
    f64::from(horizontal_gap) <= allowed_gap
}

/// 列带对齐：横向重叠充分（标签内上下行），垂直间隙不超过中位行高较大者的两倍。
///
/// 形参 `a`：块 a 的包围盒；
/// 形参 `b`：块 b 的包围盒；
/// 形参 `max_median`：两块中位行高的较大者；
/// 形参 `min_median`：两块中位行高的较小者。
fn is_column_band_aligned(a: Bounds, b: Bounds, max_median: f64, min_median: f64) -> bool {
    let min_width = a.width.min(b.width);
    if min_width <= 0 || min_median <= 0.0 || max_median > min_median * COLUMN_SCALE_RATIO {
        return false;
    }
    let overlap_x = a.right().min(b.right()) - a.x.max(b.x);
    if overlap_x <= 0 || f64::from(overlap_x) < COLUMN_OVERLAP_RATIO * f64::from(min_width) {
        return false;
    }
    let vertical_gap = a.y.max(b.y) - a.bottom().min(b.bottom());
    f64::from(vertical_gap) <= COLUMN_GAP_FACTOR * max_median
}

/// 计算一组行框的并集包围盒。
///
/// 形参 `group`：行框下标分组（非空）；
/// 形参 `lines`：引擎原序的文本行列表。
fn union_bounds(group: &[usize], lines: &[OcrTextBlock]) -> Bounds {
    let Some((&first, rest)) = group.split_first() else {
        return Bounds {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        };
    };
    let line = &lines[first];
    let mut min_x = line.x;
    let mut min_y = line.y;
    let mut max_x = line.x + line.width;
    let mut max_y = line.y + line.height;
    for &index in rest {
        let line = &lines[index];
        min_x = min_x.min(line.x);
        min_y = min_y.min(line.y);
        max_x = max_x.max(line.x + line.width);
        max_y = max_y.max(line.y + line.height);
    }
    Bounds {
        x: min_x,
        y: min_y,
        width: max_x - min_x,
        height: max_y - min_y,
    }
}

/// 计算一组行框的中位行高：对旋转文本的高框与个别大标题更稳健，作为块级间隙的尺度基准。
///
/// 形参 `group`：行框下标分组（非空）；
/// 形参 `lines`：引擎原序的文本行列表。
fn median_height(group: &[usize], lines: &[OcrTextBlock]) -> f64 {
    if group.is_empty() {
        return 0.0;
    }
    let mut heights: Vec<i32> = group.iter().map(|&index| lines[index].height).collect();
    heights.sort_unstable();
    let middle = heights.len() / 2;
    if heights.len().is_multiple_of(2) {
        (f64::from(heights[middle - 1]) + f64::from(heights[middle])) / 2.0
    } else {
        f64::from(heights[middle])
    }
}

/// 并查集查找（带路径压缩）。
///
/// 形参 `parent`：父指针数组；
/// 形参 `index`：待查找下标。
fn find(parent: &mut [usize], index: usize) -> usize {
    let mut root = index;
    while parent[root] != root {
        root = parent[root];
    }
    // 路径压缩：二轮遍历把沿途节点直接挂到根上，摊还近常数时间。
    let mut cursor = index;
    while parent[cursor] != root {
        let next = parent[cursor];
        parent[cursor] = root;
        cursor = next;
    }
    root
}

/// 并查集合并两个下标所属集合。
///
/// 形参 `parent`：父指针数组；
/// 形参 `a`：下标 a；
/// 形参 `b`：下标 b。
fn union(parent: &mut [usize], a: usize, b: usize) {
    let root_a = find(parent, a);
    let root_b = find(parent, b);
    if root_a != root_b {
        parent[root_b] = root_a;
    }
}

/// 行框并集包围盒，供块级归并的间隙判定使用。
#[derive(Debug, Clone, Copy)]
struct Bounds {
    /// 左上角 x 坐标。
    x: i32,
    /// 左上角 y 坐标。
    y: i32,
    /// 宽度。
    width: i32,
    /// 高度。
    height: i32,
}

impl Bounds {
    /// 返回右边界 `x + width`。
    fn right(self) -> i32 {
        self.x + self.width
    }

    /// 返回下边界 `y + height`。
    fn bottom(self) -> i32 {
        self.y + self.height
    }
}

/// 二维码轨道取码：仅保留矩阵码，一维码不参与二维码选定与提取。
///
/// 形参 `barcodes`：条码识别明细列表；返回矩阵码列表，保持引擎原序。
#[must_use]
pub fn matrix_only(barcodes: &[Barcode]) -> Vec<Barcode> {
    barcodes
        .iter()
        .filter(|barcode| barcode.matrix)
        .cloned()
        .collect()
}

/// 把条码识别明细映射为纯值条码项（`type`/`content`），不净化内容。
///
/// 形参 `barcodes`：条码识别明细列表；返回顺序与入参一致。
#[must_use]
pub fn qr_items_of(barcodes: &[Barcode]) -> Vec<QrCodeItem> {
    barcodes.iter().map(qr_item_of).collect()
}

/// 把条码按位置归属到标签块，为块通道打分产出块内码列表。
///
/// 有位置码按中心点归块（多块命中取面积最小者，并列保留先出现块，块外码丢弃）；
/// 无位置码统一追加到每个块的位置码之后；每个块均有对应列表项（可能为空）。
///
/// 形参 `blocks`：聚类后的标签块列表（顺序即聚类输出顺序，面积并列裁决依赖此顺序）；
/// 形参 `barcodes`：条码识别明细列表（顺序即引擎输出顺序，块内码序保持该顺序）。
#[must_use]
pub fn qr_items_by_block(blocks: &[LabelBlock], barcodes: &[Barcode]) -> Vec<Vec<QrCodeItem>> {
    let mut by_block: Vec<Vec<QrCodeItem>> = vec![Vec::new(); blocks.len()];
    let mut positionless: Vec<QrCodeItem> = Vec::new();
    for barcode in barcodes {
        let item = qr_item_of(barcode);
        let Some(bbox) = barcode.bbox.as_ref() else {
            // 无位置码先收齐，循环结束后统一追加，保证其排在每个块的位置码之后。
            positionless.push(item);
            continue;
        };
        let mut owner: Option<(usize, i64)> = None;
        for (index, block) in blocks.iter().enumerate() {
            let area = block.area();
            if center_inside(block, bbox) && owner.is_none_or(|(_, best_area)| area < best_area) {
                owner = Some((index, area));
            }
        }
        // 块外码不参与块通道；全文回退通道使用全量码，不受此处丢弃影响。
        if let Some((index, _)) = owner {
            by_block[index].push(item);
        }
    }
    if !positionless.is_empty() {
        for items in &mut by_block {
            items.extend(positionless.iter().cloned());
        }
    }
    by_block
}

/// 判断条码外接矩形的中心点是否落在标签块按宽高 5%（至少 1px）扩边后的范围内。
///
/// 形参 `block`：标签块；
/// 形参 `bbox`：条码位置的轴对齐外接矩形。
#[must_use]
pub fn center_inside(block: &LabelBlock, bbox: &BarcodeBbox) -> bool {
    let center_x = f64::from(bbox.left) + f64::from(bbox.width) / 2.0;
    let center_y = f64::from(bbox.top) + f64::from(bbox.height) / 2.0;
    let pad_x = (f64::from(block.width) * 0.05).max(1.0);
    let pad_y = (f64::from(block.height) * 0.05).max(1.0);
    center_x >= f64::from(block.x) - pad_x
        && center_x <= f64::from(block.x) + f64::from(block.width) + pad_x
        && center_y >= f64::from(block.y) - pad_y
        && center_y <= f64::from(block.y) + f64::from(block.height) + pad_y
}

/// 把单条条码映射为纯值条码项。
///
/// 形参 `barcode`：条码识别明细。
fn qr_item_of(barcode: &Barcode) -> QrCodeItem {
    QrCodeItem {
        r#type: barcode.r#type.clone(),
        content: barcode.content.clone(),
    }
}

#[cfg(test)]
mod tests {
    use crate::model::ocr::{Barcode, BarcodeBbox, QrCodeItem};

    use super::{
        LabelBlock, OcrTextBlock, center_inside, cluster, matrix_only, qr_items_by_block,
        qr_items_of,
    };

    fn line(text: &str, x: i32, y: i32, width: i32, height: i32) -> OcrTextBlock {
        OcrTextBlock {
            text: text.to_owned(),
            x,
            y,
            width,
            height,
            confidence: 0.9,
        }
    }

    fn positioned_qr(content: &str, bbox: BarcodeBbox) -> Barcode {
        Barcode {
            r#type: "QR_CODE".to_owned(),
            content: content.to_owned(),
            matrix: true,
            bbox: Some(bbox),
        }
    }

    fn positionless_qr(content: &str) -> Barcode {
        Barcode {
            r#type: "QR_CODE".to_owned(),
            content: content.to_owned(),
            matrix: true,
            bbox: None,
        }
    }

    #[test]
    fn should_keep_side_by_side_labels_as_separate_blocks() {
        let lines = vec![
            line("LABEL-A1", 0, 0, 120, 20),
            line("LABEL-B1", 300, 0, 120, 20),
            line("LABEL-A2", 0, 24, 120, 20),
            line("LABEL-B2", 300, 24, 120, 20),
        ];
        let blocks = cluster(&lines);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].text, "LABEL-A1\nLABEL-A2");
        assert_eq!(blocks[1].text, "LABEL-B1\nLABEL-B2");
    }

    #[test]
    fn should_merge_lines_of_one_label_and_preserve_order() {
        let lines = vec![
            line("A1", 0, 0, 120, 20),
            line("A2", 0, 24, 120, 20),
            line("A3", 0, 48, 120, 20),
        ];
        let blocks = cluster(&lines);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].text, "A1\nA2\nA3");
    }

    #[test]
    fn should_not_merge_adjacent_labels_when_vertical_gap_exceeds_threshold() {
        let lines = vec![line("TOP", 0, 0, 120, 20), line("BOTTOM", 0, 200, 120, 20)];
        assert_eq!(cluster(&lines).len(), 2);
    }

    #[test]
    fn should_use_smaller_line_height_when_computing_gap() {
        let lines = vec![line("TITLE", 0, 0, 300, 80), line("FIELD", 0, 110, 300, 20)];
        assert_eq!(cluster(&lines).len(), 2);
    }

    #[test]
    fn should_merge_tilted_lines_when_bounding_boxes_overlap() {
        let lines = vec![line("T1", 0, 10, 120, 30), line("T2", 10, 15, 120, 30)];
        let blocks = cluster(&lines);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].text, "T1\nT2");
    }

    #[test]
    fn should_return_empty_when_no_lines() {
        assert!(cluster(&[]).is_empty());
    }

    #[test]
    fn should_union_bounding_boxes_when_merging() {
        let lines = vec![line("A1", 10, 20, 100, 20), line("A2", 30, 44, 60, 20)];
        let blocks = cluster(&lines);
        let block = &blocks[0];
        assert_eq!(block.x, 10);
        assert_eq!(block.y, 20);
        assert_eq!(block.width, 100);
        assert_eq!(block.height, 44);
    }

    #[test]
    fn should_merge_side_by_side_columns_when_they_share_row_band() {
        let lines = vec![
            line("LEFT-1", 0, 0, 100, 30),
            line("RIGHT-1", 220, 0, 100, 30),
            line("LEFT-2", 0, 40, 100, 30),
            line("RIGHT-2", 220, 40, 100, 30),
            line("LEFT-3", 0, 80, 100, 30),
            line("RIGHT-3", 220, 80, 100, 30),
        ];
        let blocks = cluster(&lines);
        assert_eq!(blocks.len(), 1);
        assert_eq!(
            blocks[0].text,
            "LEFT-1\nRIGHT-1\nLEFT-2\nRIGHT-2\nLEFT-3\nRIGHT-3"
        );
    }

    #[test]
    fn should_merge_same_column_blocks_when_vertical_gap_within_row_pitch() {
        let lines = vec![
            line("A1", 0, 0, 120, 30),
            line("A2", 0, 40, 120, 30),
            line("B1", 0, 125, 120, 30),
        ];
        let blocks = cluster(&lines);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].text, "A1\nA2\nB1");
    }

    #[test]
    fn should_absorb_edge_fragment_when_it_shares_row_band() {
        let lines = vec![
            line("TITLE", 0, 0, 200, 100),
            line("FIELD", 0, 120, 200, 100),
            line("R", 260, 180, 30, 30),
        ];
        let blocks = cluster(&lines);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].text, "TITLE\nFIELD\nR");
    }

    #[test]
    fn should_keep_tiny_fragment_separate_when_scale_mismatch() {
        let lines = vec![
            line("BIG-1", 0, 0, 100, 100),
            line("BIG-2", 100, 100, 100, 100),
            line("TINY", 10, 180, 10, 10),
        ];
        let blocks = cluster(&lines);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].width, 200);
        assert_eq!(blocks[0].height, 200);
        assert_eq!(blocks[1].width, 10);
        assert_eq!(blocks[1].height, 10);
    }

    #[test]
    fn should_keep_tall_side_by_side_labels_separate_when_gutter_exceeds_line_scale() {
        let mut lines = Vec::new();
        for i in 0..20 {
            let y = i * 24;
            lines.push(line(&format!("LEFT-{i}"), 0, y, 120, 20));
            lines.push(line(&format!("RIGHT-{i}"), 300, y, 120, 20));
        }
        assert_eq!(cluster(&lines).len(), 2);
    }

    #[test]
    fn should_keep_side_by_side_labels_separate_when_vertical_overlap_below_row_band_ratio() {
        let lines = vec![
            line("LEFT-1", 0, 0, 120, 20),
            line("LEFT-2", 0, 24, 120, 20),
            line("RIGHT-1", 170, 30, 120, 20),
            line("RIGHT-2", 170, 54, 120, 20),
        ];
        assert_eq!(cluster(&lines).len(), 2);
    }

    #[test]
    fn should_merge_columns_when_gutter_between_five_and_five_and_half_line_heights() {
        let mut lines = Vec::new();
        for i in 0..6 {
            let y = i * 24;
            lines.push(line(&format!("L{i}"), 0, y, 120, 20));
            lines.push(line(&format!("R{i}"), 225, y, 120, 20));
        }
        let blocks = cluster(&lines);
        assert_eq!(blocks.len(), 1);
        assert!(blocks[0].text.contains("L0"));
        assert!(blocks[0].text.contains("R5"));
    }

    #[test]
    fn should_keep_columns_separate_when_gutter_exceeds_five_and_half_line_heights() {
        let mut lines = Vec::new();
        for i in 0..6 {
            let y = i * 24;
            lines.push(line(&format!("L{i}"), 0, y, 120, 20));
            lines.push(line(&format!("R{i}"), 235, y, 120, 20));
        }
        assert_eq!(cluster(&lines).len(), 2);
    }

    #[test]
    fn should_cluster_adjacent_lines_into_blocks() {
        let lines = vec![
            line("ALPHA", 0, 0, 100, 20),
            line("   ", 0, 24, 100, 20),
            line("", 0, 48, 100, 20),
            line("\u{00A0}", 0, 72, 100, 20),
            line("BETA", 0, 96, 100, 20),
        ];
        let blocks = cluster(&lines);
        assert_eq!(blocks.len(), 1);
        // Java isBlank 跳过空白行（含空串/空格），NBSP 非 Java 空白原样保留。
        assert_eq!(blocks[0].text, "ALPHA\n\u{00A0}\nBETA");
        assert_eq!(blocks[0].line_indices, vec![0, 1, 2, 3, 4]);
        assert_eq!(blocks[0].x, 0);
        assert_eq!(blocks[0].y, 0);
        assert_eq!(blocks[0].width, 100);
        assert_eq!(blocks[0].height, 116);

        // 显式按下标构造：包围盒取子集并集，空白行同样跳过。
        let block = LabelBlock::new_from_lines(&lines, &[0, 1, 4]);
        assert_eq!(block.text, "ALPHA\nBETA");
        assert_eq!(block.line_indices, vec![0, 1, 4]);
        assert_eq!(
            (&block.x, &block.y, &block.width, &block.height),
            (&0, &0, &100, &116)
        );
        assert_eq!(block.area(), 11_600);

        // 面积按 i64 计算，避免 width*height 溢出。
        let large = LabelBlock {
            x: 0,
            y: 0,
            width: 100_000,
            height: 100_000,
            text: String::new(),
            line_indices: Vec::new(),
        };
        assert_eq!(large.area(), 10_000_000_000);
    }

    #[test]
    fn should_prefer_own_block_barcode_when_outside_barcode_comes_first() {
        let blocks = cluster(&[line("TEXT", 0, 0, 100, 100), line("TEXT", 300, 0, 100, 100)]);
        assert_eq!(blocks.len(), 2);
        let barcodes = vec![
            positioned_qr(
                "outside",
                BarcodeBbox {
                    left: 350,
                    top: 50,
                    width: 10,
                    height: 10,
                },
            ),
            positioned_qr(
                "own",
                BarcodeBbox {
                    left: 45,
                    top: 45,
                    width: 10,
                    height: 10,
                },
            ),
        ];
        let by_block = qr_items_by_block(&blocks, &barcodes);
        assert_eq!(by_block.len(), 2);
        assert_eq!(by_block[0], vec![qr_item("own")]);
        assert_eq!(by_block[1], vec![qr_item("outside")]);
    }

    #[test]
    fn should_append_positionless_barcode_last() {
        let blocks = cluster(&[line("TEXT", 0, 0, 100, 100), line("TEXT", 300, 0, 100, 100)]);
        let barcodes = vec![
            positionless_qr("free"),
            positioned_qr(
                "inA",
                BarcodeBbox {
                    left: 45,
                    top: 45,
                    width: 10,
                    height: 10,
                },
            ),
        ];
        let by_block = qr_items_by_block(&blocks, &barcodes);
        assert_eq!(by_block[0], vec![qr_item("inA"), qr_item("free")]);
        assert_eq!(by_block[1], vec![qr_item("free")]);
    }

    #[test]
    fn should_assign_to_smallest_block_when_center_in_multiple_blocks() {
        let blocks = cluster(&[
            line("TEXT", 0, 0, 100, 100),
            line("TEXT", 100, 100, 100, 100),
            line("TEXT", 10, 180, 10, 10),
        ]);
        assert_eq!(blocks.len(), 2);
        let large = &blocks[0];
        let small = &blocks[1];
        assert_eq!(large.width, 200);
        assert_eq!(large.height, 200);
        assert_eq!(small.width, 10);
        assert_eq!(small.height, 10);
        let by_block = qr_items_by_block(
            &blocks,
            &[positioned_qr(
                "overlap",
                BarcodeBbox {
                    left: 10,
                    top: 180,
                    width: 10,
                    height: 10,
                },
            )],
        );
        assert_eq!(by_block[1], vec![qr_item("overlap")]);
        assert!(by_block[0].is_empty());
    }

    #[test]
    fn should_keep_barcode_unassigned_when_outside_all_blocks() {
        let blocks = cluster(&[line("TEXT", 0, 0, 100, 100), line("TEXT", 300, 0, 100, 100)]);
        let by_block = qr_items_by_block(
            &blocks,
            &[positioned_qr(
                "outside",
                BarcodeBbox {
                    left: 1000,
                    top: 1000,
                    width: 10,
                    height: 10,
                },
            )],
        );
        assert_eq!(by_block.len(), 2);
        assert!(by_block.iter().all(Vec::is_empty));
    }

    #[test]
    fn should_attribute_center_with_default_padding_when_block_sizes_vary() {
        let block = LabelBlock {
            x: 0,
            y: 0,
            width: 100,
            height: 100,
            text: String::new(),
            line_indices: Vec::new(),
        };
        // 扩边 5px：中心 x=105 命中闭区间，105.5 越界。
        assert!(center_inside(
            &block,
            &BarcodeBbox {
                left: 100,
                top: 40,
                width: 10,
                height: 10,
            }
        ));
        assert!(!center_inside(
            &block,
            &BarcodeBbox {
                left: 100,
                top: 40,
                width: 11,
                height: 10,
            }
        ));
        // 上边界同样扩 5px（y=-5），中心 y=-5 命中，-6 越界。
        assert!(center_inside(
            &block,
            &BarcodeBbox {
                left: 40,
                top: -10,
                width: 10,
                height: 10,
            }
        ));
        assert!(!center_inside(
            &block,
            &BarcodeBbox {
                left: 40,
                top: -11,
                width: 10,
                height: 10,
            }
        ));

        // 宽度 40 的 5% 为 2px；宽度 10 时 5% 不足 1px，按 1px 下限扩边。
        let medium = LabelBlock {
            x: 0,
            y: 0,
            width: 40,
            height: 40,
            text: String::new(),
            line_indices: Vec::new(),
        };
        assert!(center_inside(
            &medium,
            &BarcodeBbox {
                left: 42,
                top: 0,
                width: 0,
                height: 0,
            }
        ));
        assert!(!center_inside(
            &medium,
            &BarcodeBbox {
                left: 43,
                top: 0,
                width: 0,
                height: 0,
            }
        ));
        let small = LabelBlock {
            x: 0,
            y: 0,
            width: 10,
            height: 10,
            text: String::new(),
            line_indices: Vec::new(),
        };
        assert!(center_inside(
            &small,
            &BarcodeBbox {
                left: 6,
                top: 4,
                width: 10,
                height: 2,
            }
        ));
        assert!(!center_inside(
            &small,
            &BarcodeBbox {
                left: 7,
                top: 4,
                width: 10,
                height: 2,
            }
        ));
    }

    #[test]
    fn should_keep_earlier_block_when_containing_areas_tie() {
        let block_a = LabelBlock {
            x: 0,
            y: 0,
            width: 10,
            height: 10,
            text: String::new(),
            line_indices: vec![0],
        };
        let block_b = LabelBlock {
            x: 0,
            y: 0,
            width: 10,
            height: 10,
            text: String::new(),
            line_indices: vec![1],
        };
        let by_block = qr_items_by_block(
            &[block_a, block_b],
            &[positioned_qr(
                "tie",
                BarcodeBbox {
                    left: 0,
                    top: 0,
                    width: 10,
                    height: 10,
                },
            )],
        );
        assert_eq!(by_block[0], vec![qr_item("tie")]);
        assert!(by_block[1].is_empty());
    }

    #[test]
    fn should_filter_matrix_only_and_map_qr_items_without_sanitizing() {
        let barcodes = vec![
            Barcode {
                r#type: "QR_CODE".to_owned(),
                content: "\u{200B}raw A".to_owned(),
                matrix: true,
                bbox: None,
            },
            Barcode {
                r#type: "EAN_13".to_owned(),
                content: "6901234567890".to_owned(),
                matrix: false,
                bbox: None,
            },
            Barcode {
                r#type: "DATA_MATRIX".to_owned(),
                content: "raw B\u{200D}".to_owned(),
                matrix: true,
                bbox: Some(BarcodeBbox {
                    left: 1,
                    top: 2,
                    width: 3,
                    height: 4,
                }),
            },
        ];
        let matrix = matrix_only(&barcodes);
        assert_eq!(matrix.len(), 2);
        assert_eq!(matrix[0].content, "\u{200B}raw A");
        assert_eq!(matrix[1].r#type, "DATA_MATRIX");
        assert_eq!(
            qr_items_of(&barcodes),
            vec![
                QrCodeItem {
                    r#type: "QR_CODE".to_owned(),
                    content: "\u{200B}raw A".to_owned(),
                },
                QrCodeItem {
                    r#type: "EAN_13".to_owned(),
                    content: "6901234567890".to_owned(),
                },
                QrCodeItem {
                    r#type: "DATA_MATRIX".to_owned(),
                    content: "raw B\u{200D}".to_owned(),
                },
            ]
        );
        assert!(qr_items_by_block(&[], &barcodes).is_empty());
    }

    fn qr_item(content: &str) -> QrCodeItem {
        QrCodeItem {
            r#type: "QR_CODE".to_owned(),
            content: content.to_owned(),
        }
    }
}
