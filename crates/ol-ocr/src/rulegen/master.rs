//! 工作台主规则合成（对齐源 `WorkbenchModel` 的行/码主规则入口）。
//!
//! 核心逻辑：行规则 = 手改锁优先，否则按行段 + 忽略区间合成；文字轨主规则严格模式
//! 为全部识别行按行序以 `\n` 连接（未标记行整行字面转义），锚点模式只保留含段行并以
//! 跨行惰性通配连接；主表码规则 = 主表码手改锁优先，否则按选中码段 + 码忽略区间
//! 模板化合成；全码回测命中数透传 `count_qr_hits`（-1 = 正则非法）。手改锁的捕获组数
//! 由正则编译结果给出（非法正则防御为 0，不阻断编辑）。
//! 设计意图：模型只持有状态与合成输入，合成算法在纯函数模块实现；Task 8 的测试弹窗与
//! 确认回填消费同一组入口，避免 UI 层重复拼装正则或回测逻辑。

use ol_core::javacompat::regex::JavaRegex;

use super::model::{ANCHOR_GAP, LineComposeInput, WorkbenchModel};
use super::qr_compose::{MarkedRange, compose_template_ranges, count_qr_hits};
use super::regex_compose::{ComposedRegex, RangeMark, compose_named_ranges};

impl WorkbenchModel {
    /// 行正则合成（手改优先）：手改锁定时直接返回手改正则（编译失败防御为 0 组）；
    /// 否则该行段为精确字符区间捕获组、段外文本固定转义。
    ///
    /// 形参 `line_index`：行索引。
    pub fn compose_line(&self, line_index: usize) -> Option<ComposedRegex> {
        self.line_compose_input(line_index)?;
        match self.manual_line_rule(line_index) {
            Some(manual) => Some(ComposedRegex::new(
                manual.to_owned(),
                compiled_group_count(manual),
            )),
            None => self.auto_line_rule(line_index),
        }
    }

    /// 自动合成行正则（手改锁无关的自动态视图）：按当前行段与忽略区间合成。
    ///
    /// 形参 `line_index`：行索引。
    pub fn auto_line_rule(&self, line_index: usize) -> Option<ComposedRegex> {
        let input = self.line_compose_input(line_index)?;
        Some(compose_line_input(&input))
    }

    /// 文字轨主规则（手改优先，否则按当前模式自动合成）。
    pub fn compose_ocr_master_rule(&self) -> String {
        match self.manual_ocr_rule() {
            Some(manual) => manual.to_owned(),
            None => self.auto_ocr_master_rule(),
        }
    }

    /// 自动合成文字轨主规则。
    ///
    /// 严格模式（默认）：全部识别行严格从上到下以 `\n` 连接，有段或忽略区间的行走行
    /// 合成，未标记行整行字面转义。锚点模式：只保留含段行片段，行间以跨行惰性通配
    /// `\n[\s\S]*?` 连接，未标记行（含仅标忽略区间、无段的行）丢弃。
    pub fn auto_ocr_master_rule(&self) -> String {
        if self.is_ocr_anchor_mode() {
            return self.auto_ocr_anchor_rule();
        }
        if !self.has_ocr_rules() {
            return String::new();
        }
        let mut master = String::new();
        for line_index in 0..self.line_count() {
            if !master.is_empty() {
                // 行间连接符是正则转义 `\n`（两个字符），不是真实换行。
                master.push_str("\\n");
            }
            let Some(input) = self.line_compose_input(line_index) else {
                continue;
            };
            if input.marks.is_empty() && input.ignored_ranges.is_empty() {
                // 未标记行：按行文本字面转义（所见即所得）。
                master.push_str(compose_named_ranges(&input.text, &[], &[]).regex());
            } else {
                // 有段或标有忽略区间的行：走行合成（段产组、忽略区间折叠为通配）。
                master.push_str(compose_line_input(&input).regex());
            }
        }
        master
    }

    /// 锚点模式自动合成：按行序仅收含段的行规则，行片段之间以跨行惰性通配连接；
    /// 无含段行时为空串。
    fn auto_ocr_anchor_rule(&self) -> String {
        let mut chunks: Vec<String> = Vec::new();
        for line_index in 0..self.line_count() {
            let Some(input) = self.line_compose_input(line_index) else {
                continue;
            };
            if !input.marks.is_empty() {
                chunks.push(compose_line_input(&input).regex().to_owned());
            }
        }
        chunks.join(ANCHOR_GAP)
    }

    /// 主表码规则（主表码手改优先，否则按码段模板化合成）。
    pub fn compose_qr_master_rule(&self) -> String {
        match self.manual_qr_rule() {
            Some(manual) => manual.to_owned(),
            None => self.auto_qr_master_rule(),
        }
    }

    /// 自动合成主表码规则（手改锁无关的自动态视图）：按当前码段与忽略区间模板化合成；
    /// 无码段且无忽略区间时为空串。
    pub fn auto_qr_master_rule(&self) -> String {
        if !self.has_qr_rules() {
            return String::new();
        }
        let input = self.qr_compose_input();
        let ranges: Vec<MarkedRange> = input
            .marks
            .iter()
            .filter_map(|mark| {
                // 模型层保证非空区间；防御性跳过非法脏区间而不中断合成。
                MarkedRange::new(mark.start, mark.end, mark.text.clone())
                    .ok()
                    .map(|range| {
                        range
                            .with_group_name(mark.group_name.clone())
                            .with_tier(mark.tier)
                    })
            })
            .collect();
        compose_template_ranges(&input.content, &ranges, &input.ignored_ranges)
            .regex()
            .to_owned()
    }

    /// 主表码规则全码回测命中数（透传 `count_qr_hits`）：
    /// 命中数 >1 = 歧义警示；-1 = 正则非法；0 = 合法未命中。
    pub fn qr_master_rule_hit_count(&self) -> i32 {
        count_qr_hits(&self.compose_qr_master_rule(), &self.qr_contents())
    }
}

/// 把行合成输入转换为合成器参数并合成。
///
/// 形参 `input`：行合成输入（文本 + 标记段 + 忽略区间）。
fn compose_line_input(input: &LineComposeInput) -> ComposedRegex {
    let marks: Vec<RangeMark> = input
        .marks
        .iter()
        .map(|mark| RangeMark::new(mark.start, mark.end, mark.group_name.clone(), mark.tier))
        .collect();
    compose_named_ranges(&input.text, &marks, &input.ignored_ranges)
}

/// 手改正则的捕获组数（非法正则防御为 0，不阻断编辑）。
///
/// 形参 `regex`：手改正则。
fn compiled_group_count(regex: &str) -> usize {
    JavaRegex::compile(regex).map_or(0, |compiled| compiled.capture_count())
}

#[cfg(test)]
mod tests {
    use crate::rulegen::WorkbenchModel;

    const QR1: &str = "*PMJD32C-13*1P*2PMJD32C-13*T2532-R812392.D2*Q721*TQ721*1BR812392.D2-R001";
    const QR2: &str =
        "*PZXMP6A17GQTA*1P*2PZXMP6A17GQTA*T2424-Q613593.D1*Q1000*TQ1000*1BQ613593.D1-R002";

    /// 构造两行工作台模型（PN/LOT 各一段）。
    fn model_with_lines() -> WorkbenchModel {
        let mut model = WorkbenchModel::new();
        model.load_lines(
            &["PN: ZXMP6A17GQTA", "LOT:20260826"],
            "PN: ZXMP6A17GQTA\nLOT:20260826",
        );
        assert!(model.add_segment_range(0, 4, 16));
        assert!(model.add_segment_range(1, 4, 12));
        model
    }

    #[test]
    fn should_compose_strict_master_and_line_rules() {
        let model = model_with_lines();
        assert_eq!(
            model.compose_line(0).expect("行存在").regex(),
            r"PN[:：][\s　]*(?<seg1>\S+)"
        );
        assert_eq!(model.compose_line(0).expect("行存在").group_count(), 1);
        assert_eq!(model.compose_line(1).expect("行存在").group_count(), 1);
        assert_eq!(
            model.compose_ocr_master_rule(),
            "PN[:：][\\s　]*(?<seg1>\\S+)\\nLOT[:：][\\s　]*(?<seg2>\\S+)"
        );
        assert_eq!(
            model.compose_ocr_master_rule(),
            model.auto_ocr_master_rule()
        );
        assert_eq!(model.compose_qr_master_rule(), "");
        assert_eq!(model.qr_master_rule_hit_count(), 0);
        assert!(model.compose_line(9).is_none());
        assert!(model.auto_line_rule(9).is_none());
    }

    #[test]
    fn should_compose_unmarked_and_ignored_lines_in_strict_mode() {
        let mut model = WorkbenchModel::new();
        model.load_lines(&["AAA", "IGNORED-LINE", "BBB"], "");
        assert!(model.add_segment_range(0, 0, 3));
        assert!(model.add_segment_range(2, 0, 3));
        assert!(model.register_ignored_range(1, 0, 12));
        assert_eq!(model.compose_line(1).expect("行存在").regex(), "(?:.*?)");
        assert_eq!(
            model.compose_ocr_master_rule(),
            "(?<seg1>\\S+)\\n(?:.*?)\\n(?<seg2>\\S+)"
        );

        let mut unmarked = WorkbenchModel::new();
        unmarked.load_lines(&["PN: A.B"], "");
        assert_eq!(
            unmarked.compose_line(0).expect("行存在").regex(),
            r"PN[:：][\s　]*A\.B"
        );
        assert_eq!(unmarked.compose_ocr_master_rule(), "");
    }

    #[test]
    fn should_join_anchor_mode_with_cross_line_gap() {
        let mut model = WorkbenchModel::new();
        model.load_lines(&["PN: A1", "MIDDLE", "LOT: B2"], "");
        assert!(model.add_segment_range(0, 4, 6));
        assert!(model.add_segment_range(2, 5, 7));
        assert!(model.register_ignored_range(1, 0, 6));
        model.set_ocr_anchor_mode(true);
        assert_eq!(
            model.auto_ocr_master_rule(),
            "PN[:：][\\s　]*(?<seg1>\\S+)\\n[\\s\\S]*?LOT[:：][\\s　]*(?<seg2>\\S+)"
        );
        // 忽略区间行与未标记行在锚点模式下丢弃；无含段行时为空串。
        let mut ignored_only = WorkbenchModel::new();
        ignored_only.load_lines(&["A", "B"], "");
        assert!(ignored_only.register_ignored_range(0, 0, 1));
        ignored_only.set_ocr_anchor_mode(true);
        assert_eq!(ignored_only.auto_ocr_master_rule(), "");
    }

    #[test]
    fn should_prefer_manual_rules_but_keep_auto_view() {
        let mut model = model_with_lines();
        assert!(model.manual_edit_line_rule(0, Some("PN[:：]\\s*(?<x1>.+)")));
        model.manual_edit_ocr_rule(Some("MANUAL-OCR"));
        assert_eq!(
            model.compose_line(0).expect("行存在").regex(),
            "PN[:：]\\s*(?<x1>.+)"
        );
        assert_eq!(model.compose_line(0).expect("行存在").group_count(), 1);
        assert_eq!(
            model.auto_line_rule(0).expect("行存在").regex(),
            r"PN[:：][\s　]*(?<seg1>\S+)"
        );
        assert_eq!(model.compose_ocr_master_rule(), "MANUAL-OCR");
        assert_eq!(
            model.auto_ocr_master_rule(),
            "PN[:：][\\s　]*(?<seg1>\\S+)\\nLOT[:：][\\s　]*(?<seg2>\\S+)"
        );

        // 非法手改正则：捕获组数防御为 0。
        assert!(model.manual_edit_line_rule(1, Some("(unclosed")));
        assert_eq!(model.compose_line(1).expect("行存在").group_count(), 0);
    }

    #[test]
    fn should_compose_qr_master_rule_and_hit_count() {
        let mut model = WorkbenchModel::new();
        model.load_lines(&["PN: X1"], "");
        model.load_qr_contents(&["*A123*B456"]);
        assert!(model.add_qr_segment(1, 5));
        assert!(model.add_qr_segment(6, 10));
        assert_eq!(
            model.compose_qr_master_rule(),
            r"\*(?<seg1>[^\*]*)\*(?<seg2>[^\*]*)"
        );
        assert_eq!(model.qr_master_rule_hit_count(), 1);

        // 手改优先，自动视图保持模板化；命中数按手改规则计算。
        model.manual_edit_qr_rule(Some("\\*A(?<q1>[^\\*]*)\\*B456"));
        assert_eq!(model.compose_qr_master_rule(), "\\*A(?<q1>[^\\*]*)\\*B456");
        assert_eq!(
            model.auto_qr_master_rule(),
            r"\*(?<seg1>[^\*]*)\*(?<seg2>[^\*]*)"
        );
        assert_eq!(model.qr_master_rule_hit_count(), 1);

        // 纯忽略区间码轨：自动主规则仍产折叠通配；空码轨为空串。
        let mut fold_only = WorkbenchModel::new();
        fold_only.load_lines(&["PN: X1"], "");
        fold_only.load_qr_contents(&["*A123*B456"]);
        assert!(fold_only.register_qr_ignored_range(6, 9));
        assert_eq!(fold_only.auto_qr_master_rule(), r"\*A123\*(?:.*?)6");
        assert_eq!(fold_only.qr_master_rule_hit_count(), 1);
        let empty = WorkbenchModel::new();
        assert_eq!(empty.auto_qr_master_rule(), "");
        assert_eq!(empty.qr_master_rule_hit_count(), 0);
    }

    #[test]
    fn should_detect_ambiguous_qr_hits_from_folded_master() {
        let mut model = WorkbenchModel::new();
        model.load_lines(&["PN: X1"], "");
        model.load_qr_contents(&[QR1, QR2]);
        let fragments = ["MJD32C-13", "2532", "721", "R812392.D2-R001"];
        let mut cursor = 0usize;
        for fragment in fragments {
            let index = QR1[cursor..]
                .find(fragment)
                .map(|offset| cursor + offset)
                .expect("片段存在");
            assert!(model.add_qr_segment(index, index + fragment.len()));
            cursor = index + fragment.len();
        }
        assert!(model.register_qr_ignored_range(17, 26));
        assert!(model.register_qr_ignored_range(32, 43));
        assert!(model.register_qr_ignored_range(51, 54));
        assert_eq!(model.qr_master_rule_hit_count(), 2);
    }

    #[test]
    fn should_compose_utf16_emoji_and_chinese_lines() {
        let mut model = WorkbenchModel::new();
        model.load_lines(&["批号：😀AB", "PN: X1"], "");
        assert!(model.add_segment_range(0, 3, 7));
        assert!(model.add_segment_range(1, 4, 6));
        assert_eq!(
            model.compose_line(0).expect("行存在").regex(),
            r"批号[:：][\s　]*(?<seg1>\S+)"
        );
        assert_eq!(
            model.compose_ocr_master_rule(),
            "批号[:：][\\s　]*(?<seg1>\\S+)\\nPN[:：][\\s　]*(?<seg2>\\S+)"
        );
        assert_eq!(model.compose_qr_master_rule(), "");
    }
}
