//! Graphics 坐标模式的模板组件分组。
//!
//! 核心逻辑：按源 `PrintPanelGraphicsRenderer` 的构造期分组规则，把模板组件归类为
//! 首个 `table`、表格表头区域组件、表格详情组件（`inTable`）与其它非表格组件；索引指向
//! `panel.model_list`，保留源列表顺序。分页与绘制项生成共用该分组结果。
//!
//! 设计意图：分组规则与打印指令域的分页计划完全一致（首表优先、`inTable` 优先于表头区域、
//! 表头横向右边界闭区间），因此复用 `ol_core::print::plan` 的分组实现，避免两处规则漂移。

use ol_core::print::model::PrintPanel;
use ol_core::print::plan::group_components;

/// Graphics 模式的组件分组结果：索引均指向 `panel.model_list`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphicsGroups {
    /// 首个 `table` 组件索引，无表格时为 `None`。
    pub table: Option<usize>,
    /// 表格表头区域组件索引（非 `inTable`、非 `table`，且位置落在表头矩形内）。
    pub header: Vec<usize>,
    /// 表格详情组件索引（`inTable == true`，优先于表头区域判定）。
    pub detail: Vec<usize>,
    /// 其它非表格组件索引（保留模板列表顺序）。
    pub other: Vec<usize>,
}

/// 按 Graphics 渲染器的构造期规则分组模板组件。
///
/// 规则与源 `findTableModel` / `collectTableDetailComponents` /
/// `collectTableHeaderComponents` / `collectOtherComponents` 一致：
/// - `table` 取模板列表中首个 `classify == "table"` 的组件；
/// - `detail` 取全部 `inTable == true` 的组件；
/// - `header` 取非 `table`、非 `inTable`，且 `top` 落在 `[表头顶部, 表头顶部+表头高)`、
///   `left` 落在 `[表格左边, 表格左边+表格宽]`（右边界闭区间）的组件；
/// - `other` 取其余组件，保持模板列表顺序。
///
/// 形参 `panel`：打印模板面板；`model_list` 缺失时四类均为空。
pub fn group_graphics(panel: &PrintPanel) -> GraphicsGroups {
    let groups = group_components(panel);
    GraphicsGroups {
        table: groups.table,
        header: groups.header,
        detail: groups.detail,
        other: groups.other,
    }
}

#[cfg(test)]
mod tests {
    use super::group_graphics;
    use ol_core::print::model::{PrintModel, PrintPanel};

    /// 构造带指定列表的面板。
    ///
    /// 形参 `models`：组件列表。
    fn panel_with_models(models: Vec<PrintModel>) -> PrintPanel {
        PrintPanel {
            model_list: Some(models),
            ..PrintPanel::default()
        }
    }

    /// 构造表格组件（80×50mm，表头高 10mm）。
    ///
    /// 形参 `left`/`top`：组件左上角位置（mm）。
    fn table_model(left: i32, top: i32) -> PrintModel {
        PrintModel {
            classify: Some("table".to_owned()),
            left,
            top,
            width: 80,
            height: 50,
            pre_value: Some("10".to_owned()),
            ..PrintModel::default()
        }
    }

    /// 构造文本组件。
    ///
    /// 形参 `classify`：组件类型；
    /// 形参 `left`/`top`：组件左上角位置（mm）；
    /// 形参 `in_table`：是否属于表格详情。
    fn text_model(classify: &str, left: i32, top: i32, in_table: bool) -> PrintModel {
        PrintModel {
            classify: Some(classify.to_owned()),
            left,
            top,
            width: 30,
            height: 8,
            in_table,
            ..PrintModel::default()
        }
    }

    #[test]
    fn should_classify_table_header_detail_and_other_components() {
        let panel = panel_with_models(vec![
            table_model(10, 10),
            text_model("varText", 12, 12, false),
            text_model("varText", 12, 25, true),
            text_model("box", 0, 0, false),
            // 右边界恰为表格右缘（10+80）时仍属表头区域（源为闭区间）。
            text_model("text", 90, 15, false),
            // 纵向恰为表头下缘（10+10）时不属于表头区域（源为开区间）。
            text_model("text", 20, 20, false),
            // 第二个 table 组件不参与表头/其它分组。
            table_model(0, 0),
            // inTable 优先于表头区域：在表头矩形内也归为详情。
            text_model("varText", 12, 14, true),
        ]);
        let groups = group_graphics(&panel);
        assert_eq!(groups.table, Some(0));
        assert_eq!(groups.header, vec![1, 4]);
        assert_eq!(groups.detail, vec![2, 7]);
        assert_eq!(groups.other, vec![3, 5]);
    }

    #[test]
    fn should_return_empty_groups_when_model_list_missing() {
        let panel = PrintPanel::default();
        let groups = group_graphics(&panel);
        assert_eq!(groups.table, None);
        assert!(groups.header.is_empty());
        assert!(groups.detail.is_empty());
        assert!(groups.other.is_empty());
    }

    #[test]
    fn should_use_unscaled_header_height_for_grouping() {
        // 表头高度取 preValue 原值（不除以缩放比例）：paperScale=2 时表头带仍为 10mm。
        let mut panel =
            panel_with_models(vec![table_model(10, 10), text_model("text", 12, 15, false)]);
        panel.paper_scale = 2;
        let groups = group_graphics(&panel);
        assert_eq!(groups.header, vec![1]);
        assert!(groups.other.is_empty());
    }
}
