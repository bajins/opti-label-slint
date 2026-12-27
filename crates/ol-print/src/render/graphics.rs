//! Graphics 坐标模式的分页计划。
//!
//! 核心逻辑：逐行移植源 `PrintPanelGraphicsRenderer` 构造期的 `buildPlan`——
//! 以页内槽位计数 `i` 按 `row = i % rowNum`、`col = i / rowNum` 布局
//! `rowNum × colNum` 个标签（`row` 控制 X 并配行间距，`col` 控制 Y 并配列间距）；
//! 表格行溢出时每段独占新页并重置槽位；表头按 `decideDrawHeader` 的首页隐藏/表头固定
//! 策略绘制；空数据按 1 个占位标签渲染；最终保证至少一页。
//!
//! 设计意图：分页只做纯计算，不绘制、不依赖字体；mm 偏移保留在 [`LabelPlan`] 中，
//! 由绘制项生成阶段统一乘以毫米转点系数。几何运算中源 `BigDecimalUtil` 的部分走
//! `javacompat::floatdec`，源本身的裸 float 运算保持 IEEE 单精度语义，逐项与源一致。

use ol_core::error::AppError;
use ol_core::javacompat::floatdec::DEFAULT_DIV_SCALE;
use ol_core::javacompat::floatdec::add;
use ol_core::javacompat::floatdec::div;
use ol_core::javacompat::floatdec::sub;
use ol_core::print::context::InstructionEnv;
use ol_core::print::model::PrintModel;
use ol_core::print::plan::decide_draw_header;
use ol_core::print::plan::parse_float_safely;
use ol_core::print::plan::table_rows;
use tracing::warn;

use crate::fonts::FontRegistry;
use crate::render::groups::group_graphics;
use crate::render::ops::LabelEmitMode;
use crate::render::ops::emit_label_with_env;
use crate::render::plan::CoordinateMode;
use crate::render::plan::PagePlan;
use crate::render::plan::RenderInput;
use crate::render::plan::RenderPlan;
use crate::render::plan::to_points;

/// Graphics 分页结果中的一个标签分段：一个标签在一页上的绘制单元。
///
/// 无表格标签整标签对应一个分段；含表格标签按行溢出切分为多个分段，
/// 首段可与前序标签共页，溢出段独占新页。不可变值对象，分页期确定、绘制期只读。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LabelPlan {
    /// 标签在数据列表中的索引。
    pub data_index: usize,
    /// 标签左偏移（毫米）。
    pub print_left_mm: f32,
    /// 标签上偏移（毫米）。
    pub print_top_mm: f32,
    /// 表格行区间起始（0 基含；无表格时为 0）。
    pub table_row_start: usize,
    /// 表格行区间结束（0 基不含；无表格时为 0）。
    pub table_row_end: usize,
    /// 段页码（1 基），标识本段属于该标签的第几页。
    pub seg_page: i32,
    /// 是否绘制表格表头。
    pub draw_header: bool,
    /// 本段首行的表格行序号基值（1 基）。
    pub table_sort_base: i32,
    /// 是否绘制非表格组件（仅标签首页段为 true，溢出页不重绘）。
    pub draw_non_table: bool,
}

/// 构建 Graphics 分页计划：按源 `buildPlan` 规则把每条数据（含表格行溢出）映射到页与行区间。
///
/// 形参 `input`：渲染输入（模板、数据、上下文与页面尺寸）；分页只读取模板与数据，
/// 页面尺寸留给 [`build_plan_graphics`] 转换为点。
///
/// 返回：有序页列表，每页为若干 [`LabelPlan`] 分段；始终至少一页。
pub fn paginate_graphics(input: &RenderInput) -> Vec<Vec<LabelPlan>> {
    let panel = input.panel;
    let attribute = panel.print_attribute.as_ref();
    if attribute.is_none() {
        warn!("printAttribute 为空，Graphics 分页按单行单列、零边距处理");
    }
    // 行列数缺省为 1；行数为 0 时源会除零，按 1 行兜底保证库层不 panic。
    let mut row_num = attribute
        .and_then(|value| value.print_paper_row_num)
        .unwrap_or(1);
    if row_num == 0 {
        warn!("printPaperRowNum 为 0，Graphics 分页按 1 行处理");
        row_num = 1;
    }
    let col_num = attribute
        .and_then(|value| value.print_paper_col_num)
        .unwrap_or(1);
    let left_margin = attribute
        .and_then(|value| value.print_left_margin)
        .unwrap_or(0);
    let top_margin = attribute
        .and_then(|value| value.print_top_margin)
        .unwrap_or(0);
    let row_margin = attribute
        .and_then(|value| value.print_paper_row_margin)
        .unwrap_or(0);
    let col_margin = attribute
        .and_then(|value| value.print_paper_col_margin)
        .unwrap_or(0);
    let paper_w = panel.paper_width;
    let paper_h = panel.paper_height;
    let scale = panel.effective_scale();
    // 表格底部不打印区域按缩放比例换算（null 视为 0）。
    let table_not_print_h_mm =
        divide_by_scale(panel.table_not_print_height.unwrap_or(0) as f32, scale);
    let table_model: Option<&PrintModel> = group_graphics(panel).table.and_then(|index| {
        panel
            .model_list
            .as_deref()
            .and_then(|models| models.get(index))
    });

    let mut pages: Vec<Vec<LabelPlan>> = Vec::new();
    let mut current_page: Vec<LabelPlan> = Vec::new();
    // 页内标签位置计数器；表格溢出建页时重置（对齐源的重置语义）。
    let mut i = 0i32;
    let data_count = if input.datas.is_empty() {
        1
    } else {
        input.datas.len()
    };
    for label_index in 0..data_count {
        // 数据为空时只有占位标签（索引 0），取值自然为 None。
        let data_object = input.datas.get(label_index);
        let mut col = i / row_num;
        if i == 0 || col >= col_num {
            if !current_page.is_empty() {
                pages.push(std::mem::take(&mut current_page));
            }
            i = 0;
            col = 0;
        }
        let row = i % row_num;
        let print_left_mm = left_margin as f32 + (row as f32) * (paper_w + row_margin as f32);
        let print_top_mm = top_margin as f32 + (col as f32) * (paper_h + col_margin as f32);

        let Some(table) = table_model else {
            // 无表格标签：整标签单段绘制，占一个标签槽。
            current_page.push(LabelPlan {
                data_index: label_index,
                print_left_mm,
                print_top_mm,
                table_row_start: 0,
                table_row_end: 0,
                seg_page: 1,
                draw_header: false,
                table_sort_base: 0,
                draw_non_table: true,
            });
            i = i.wrapping_add(1);
            continue;
        };

        // 含表格标签：按行溢出切分多个分段，溢出段独占新页，首段可与前序标签共页。
        let rows = table_rows(data_object);
        let header_h_mm = divide_by_scale(parse_float_safely(table.pre_value.as_deref()), scale);
        let detail_h_mm = sub(divide_by_scale(table.height as f32, scale), header_h_mm);
        let table_top_mm = print_top_mm + divide_by_scale(table.top as f32, scale);
        let panel_bottom_mm = print_top_mm + paper_h;
        // 表格行可用底部 = 面板底部 - 不打印高度。
        let available_bottom_mm = sub(panel_bottom_mm, table_not_print_h_mm);
        let total_rows = rows.len();
        let mut r = 0usize;
        let mut table_sort = 1i32;
        let mut seg_page = 1i32;
        let mut first_segment = true;
        while r < total_rows {
            // 本段表头策略：首页只受首页隐藏影响，后续页按表头固定或首页隐藏绘制。
            let draw_header = decide_draw_header(
                seg_page,
                panel.table_head_fix,
                panel.first_page_table_head_hidden,
            );
            // 首页段以表格顶部为基准，溢出页以标签顶部为基准；绘表头时下移表头高度。
            let base_top_mm = if seg_page == 1 {
                table_top_mm
            } else {
                print_top_mm
            };
            let content_top_mm = if draw_header {
                add(base_top_mm, header_h_mm)
            } else {
                base_top_mm
            };
            let seg_start = r;
            // 首行始终放入（即使超界也强制绘制一行，避免死循环）。
            let mut row_top_mm = add(content_top_mm, detail_h_mm);
            r += 1;
            table_sort = table_sort.wrapping_add(1);
            while r < total_rows {
                let next_row_bottom = add(row_top_mm, detail_h_mm);
                if next_row_bottom > available_bottom_mm {
                    break;
                }
                row_top_mm = next_row_bottom;
                r += 1;
                table_sort = table_sort.wrapping_add(1);
            }
            let seg_end = r;
            let seg_len = i32::try_from(seg_end - seg_start).unwrap_or(i32::MAX);
            let table_sort_base = table_sort.wrapping_sub(seg_len);
            let label = LabelPlan {
                data_index: label_index,
                print_left_mm,
                print_top_mm,
                table_row_start: seg_start,
                table_row_end: seg_end,
                seg_page,
                draw_header,
                table_sort_base,
                draw_non_table: first_segment,
            };
            if first_segment {
                // 首段：可与前序无表格标签共页，占一个标签槽。
                current_page.push(label);
                i = i.wrapping_add(1);
                first_segment = false;
            } else {
                // 溢出段：先落前页，再以边距位置独占新页，并重置槽位计数。
                if !current_page.is_empty() {
                    pages.push(std::mem::take(&mut current_page));
                }
                i = 0;
                current_page.push(LabelPlan {
                    print_left_mm: left_margin as f32,
                    print_top_mm: top_margin as f32,
                    ..label
                });
                pages.push(std::mem::take(&mut current_page));
            }
            seg_page = seg_page.wrapping_add(1);
        }
        if total_rows == 0 {
            // 无表格行：占一个标签槽绘制表头与其它组件。
            let draw_header =
                decide_draw_header(1, panel.table_head_fix, panel.first_page_table_head_hidden);
            current_page.push(LabelPlan {
                data_index: label_index,
                print_left_mm,
                print_top_mm,
                table_row_start: 0,
                table_row_end: 0,
                seg_page: 1,
                draw_header,
                table_sort_base: 0,
                draw_non_table: true,
            });
            i = i.wrapping_add(1);
        }
    }
    // 落最后未满页；再兜底至少一页（空模板空数据场景）。
    if !current_page.is_empty() {
        pages.push(current_page);
    }
    if pages.is_empty() {
        pages.push(Vec::new());
    }
    pages
}

/// 构建 Graphics 坐标模式的渲染计划（页面尺寸转点、逐页组件绘制项）。
///
/// 分页规则见 [`paginate_graphics`]；每页按 [`emit_label`] 依次装配标签分段的绘制项，
/// 页上下文（物理页序号与总页数）用于 `$P{currentPage}`/`$P{totalPage}` 数据绑定。
///
/// 形参 `input`：渲染输入（模板、数据、上下文与页面尺寸）；
/// 形参 `fonts`：字体注册表（文本排版与条码码文字度量）。
///
/// 返回：坐标模式为 [`CoordinateMode::Graphics`]、页面尺寸为毫米乘系数的渲染计划。
pub fn build_plan_graphics(
    input: &RenderInput,
    fonts: &FontRegistry,
) -> Result<RenderPlan, AppError> {
    build_plan_graphics_with_env(input, fonts, &InstructionEnv::default())
}

/// 构建 Graphics 坐标模式的渲染计划（指定指令环境）。
///
/// 分页规则见 [`paginate_graphics`]；每页按 [`emit_label_with_env`] 依次装配标签分段的
/// 绘制项，页上下文（物理页序号与总页数）用于 `$P{currentPage}`/`$P{totalPage}` 数据绑定。
///
/// 形参 `input`：渲染输入（模板、数据、上下文与页面尺寸）；
/// 形参 `fonts`：字体注册表（文本排版与条码码文字度量）；
/// 形参 `env`：指令生成环境（系统参数覆盖与日期内置变量）。
///
/// 返回：坐标模式为 [`CoordinateMode::Graphics`]、页面尺寸为毫米乘系数的渲染计划。
pub fn build_plan_graphics_with_env(
    input: &RenderInput,
    fonts: &FontRegistry,
    env: &InstructionEnv,
) -> Result<RenderPlan, AppError> {
    let pages = paginate_graphics(input);
    let total_pages = pages.len();
    let mut planned = Vec::with_capacity(total_pages);
    for (page_index, labels) in pages.iter().enumerate() {
        let mode = LabelEmitMode {
            page_index,
            total_pages,
        };
        let mut items = Vec::new();
        for label in labels {
            items.extend(emit_label_with_env(input, label, mode, fonts, env)?);
        }
        planned.push(PagePlan { items, rotation: 0 });
    }
    Ok(RenderPlan {
        mode: CoordinateMode::Graphics,
        page_width_pt: to_points(input.page_width_mm),
        page_height_pt: to_points(input.page_height_mm),
        pages: planned,
    })
}

/// 按有效缩放比例做 `BigDecimalUtil.div` 除法（保留 10 位小数、半进位）。
///
/// `effective_scale()` 保证除数非 0；万一出现除零（内部缺陷），告警并按 IEEE 语义回退。
///
/// 形参 `value`：被除数；
/// 形参 `scale`：有效缩放比例。
fn divide_by_scale(value: f32, scale: i32) -> f32 {
    match div(value, scale as f32, DEFAULT_DIV_SCALE) {
        Ok(result) => result,
        Err(error) => {
            warn!("Graphics 分页缩放除法失败（除数 {scale}）：{error}");
            if scale == 0 {
                0.0
            } else {
                value / scale as f32
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{LabelPlan, build_plan_graphics, paginate_graphics};
    use crate::fonts::{FontConfig, FontRegistry};
    use crate::render::plan::{CoordinateMode, POINTS_PER_MM, RenderInput};
    use ol_core::print::context::PdfPrintContext;
    use ol_core::print::data::PrintData;
    use ol_core::print::model::{PrintAttribute, PrintModel, PrintPanel};
    use serde_json::{Value, json};

    /// 构造最小面板：100×100mm、1 行 1 列、零边距、无组件、缩放 1。
    fn basic_panel() -> PrintPanel {
        PrintPanel {
            paper_width: 100.0,
            paper_height: 100.0,
            paper_scale: 1,
            table_head_fix: 0,
            first_page_table_head_hidden: 0,
            table_not_print_height: Some(0),
            model_list: None,
            print_attribute: Some(PrintAttribute {
                print_paper_width: Some(100.0),
                print_paper_height: Some(100.0),
                print_left_margin: Some(0),
                print_top_margin: Some(0),
                print_paper_row_num: Some(1),
                print_paper_col_num: Some(1),
                print_paper_row_margin: Some(0),
                print_paper_col_margin: Some(0),
                print_orientation: Some("0".to_owned()),
                ..PrintAttribute::default()
            }),
            ..PrintPanel::default()
        }
    }

    /// 构造表格面板：表格 80×50mm，位于 (10,10)，表头高取 `pre_value`。
    ///
    /// 形参 `head_fix`：表头固定标识；
    /// 形参 `first_hidden`：首页表头隐藏标识；
    /// 形参 `scale`：缩放比例；
    /// 形参 `not_print`：表格不打印高度；
    /// 形参 `pre_value`：表头高度文本。
    fn table_panel(
        head_fix: i32,
        first_hidden: i32,
        scale: i32,
        not_print: Option<i32>,
        pre_value: &str,
    ) -> PrintPanel {
        let mut panel = basic_panel();
        panel.paper_scale = scale;
        panel.table_head_fix = head_fix;
        panel.first_page_table_head_hidden = first_hidden;
        panel.table_not_print_height = not_print;
        panel.model_list = Some(vec![PrintModel {
            classify: Some("table".to_owned()),
            left: 10,
            top: 10,
            width: 80,
            height: 50,
            pre_value: Some(pre_value.to_owned()),
            ..PrintModel::default()
        }]);
        panel
    }

    /// 构造含 `rows` 行表格数据的数据行。
    ///
    /// 形参 `rows`：表格行数。
    fn table_data(rows: usize) -> PrintData {
        let mut data = PrintData::new();
        let rows: Vec<Value> = (0..rows)
            .map(|index| json!({ "col1": format!("v{index}") }))
            .collect();
        data.insert("printTableDatas".to_owned(), Value::Array(rows));
        data
    }

    /// 空字体注册表：字体目录不存在、不扫描系统字体，只有分页用不到字体。
    fn empty_fonts() -> FontRegistry {
        FontRegistry::discover(&FontConfig {
            fonts_dir: std::env::temp_dir().join("ol-print-graphics-plan-no-fonts"),
            fonts_default: String::new(),
            fonts_optional: String::new(),
            use_ttf: true,
            system_font_dirs: Vec::new(),
        })
    }

    /// 构造默认渲染上下文。
    fn default_ctx() -> PdfPrintContext {
        PdfPrintContext::create_default()
    }

    /// 断言分页结果与期望完全一致。
    ///
    /// 形参 `label`：实际分段；
    /// 形参 `expected`：期望字段元组
    /// （数据索引、左偏移、上偏移、行区间、段页码、表头、行序号基值、非表格组件）。
    fn assert_label(
        label: &LabelPlan,
        expected: (usize, f32, f32, (usize, usize), i32, bool, i32, bool),
    ) {
        assert_eq!(
            (
                label.data_index,
                label.print_left_mm,
                label.print_top_mm,
                (label.table_row_start, label.table_row_end),
                label.seg_page,
                label.draw_header,
                label.table_sort_base,
                label.draw_non_table,
            ),
            expected,
            "标签分段字段不一致: {label:?}"
        );
    }

    #[test]
    fn should_layout_labels_by_row_column_and_margins() {
        let mut panel = basic_panel();
        panel.paper_width = 40.0;
        panel.paper_height = 30.0;
        panel.print_attribute = Some(PrintAttribute {
            print_paper_width: Some(40.0),
            print_paper_height: Some(30.0),
            print_left_margin: Some(5),
            print_top_margin: Some(7),
            print_paper_row_num: Some(2),
            print_paper_col_num: Some(2),
            print_paper_row_margin: Some(3),
            print_paper_col_margin: Some(4),
            print_orientation: Some("0".to_owned()),
            ..PrintAttribute::default()
        });
        let datas = vec![PrintData::new(); 5];
        let ctx = default_ctx();
        let input = RenderInput {
            panel: &panel,
            datas: &datas,
            ctx: &ctx,
            page_width_mm: 40.0,
            page_height_mm: 30.0,
        };
        let pages = paginate_graphics(&input);
        assert_eq!(pages.len(), 2, "5 个标签按 2×2 应分 2 页");
        assert_eq!(pages[0].len(), 4);
        assert_eq!(pages[1].len(), 1);
        // 页内槽位：row 控制 X 并配行间距，col 控制 Y 并配列间距。
        let coords: Vec<(f32, f32)> = pages[0]
            .iter()
            .map(|label| (label.print_left_mm, label.print_top_mm))
            .collect();
        assert_eq!(
            coords,
            vec![(5.0, 7.0), (48.0, 7.0), (5.0, 41.0), (48.0, 41.0)]
        );
        assert_eq!(pages[1][0].print_left_mm, 5.0);
        assert_eq!(pages[1][0].print_top_mm, 7.0);
        for (index, label) in pages.iter().flatten().enumerate() {
            assert_eq!(label.data_index, index);
            assert!(label.draw_non_table);
            assert_eq!(label.seg_page, 1);
            assert_eq!((label.table_row_start, label.table_row_end), (0, 0));
            assert!(!label.draw_header, "无表格标签不绘制表头");
        }
    }

    #[test]
    fn should_paginate_single_column_labels_one_per_page() {
        let panel = basic_panel();
        let datas = vec![PrintData::new(), PrintData::new(), PrintData::new()];
        let ctx = default_ctx();
        let input = RenderInput {
            panel: &panel,
            datas: &datas,
            ctx: &ctx,
            page_width_mm: 100.0,
            page_height_mm: 100.0,
        };
        let pages = paginate_graphics(&input);
        assert_eq!(pages.len(), 3, "1×1 布局下 3 条数据应分 3 页");
        for (index, page) in pages.iter().enumerate() {
            assert_eq!(page.len(), 1);
            assert_label(&page[0], (index, 0.0, 0.0, (0, 0), 1, false, 0, true));
        }
    }

    #[test]
    fn should_split_overflowing_table_rows_into_exclusive_pages() {
        let panel = table_panel(0, 0, 1, Some(0), "10");
        let datas = vec![table_data(5)];
        let ctx = default_ctx();
        let input = RenderInput {
            panel: &panel,
            datas: &datas,
            ctx: &ctx,
            page_width_mm: 100.0,
            page_height_mm: 100.0,
        };
        let pages = paginate_graphics(&input);
        assert_eq!(pages.len(), 3, "5 行按 2 行/页应分 3 页");
        assert_label(&pages[0][0], (0, 0.0, 0.0, (0, 2), 1, true, 1, true));
        assert_label(&pages[1][0], (0, 0.0, 0.0, (2, 4), 2, false, 3, false));
        assert_label(&pages[2][0], (0, 0.0, 0.0, (4, 5), 3, false, 5, false));
    }

    #[test]
    fn should_repeat_table_header_when_fixed() {
        let panel = table_panel(1, 0, 1, Some(0), "10");
        let datas = vec![table_data(5)];
        let ctx = default_ctx();
        let input = RenderInput {
            panel: &panel,
            datas: &datas,
            ctx: &ctx,
            page_width_mm: 100.0,
            page_height_mm: 100.0,
        };
        let headers: Vec<bool> = paginate_graphics(&input)
            .iter()
            .flatten()
            .map(|label| label.draw_header)
            .collect();
        assert_eq!(headers, vec![true, true, true]);
    }

    #[test]
    fn should_hide_first_page_header_when_configured() {
        let panel = table_panel(0, 1, 1, Some(0), "10");
        let datas = vec![table_data(5)];
        let ctx = default_ctx();
        let input = RenderInput {
            panel: &panel,
            datas: &datas,
            ctx: &ctx,
            page_width_mm: 100.0,
            page_height_mm: 100.0,
        };
        let headers: Vec<bool> = paginate_graphics(&input)
            .iter()
            .flatten()
            .map(|label| label.draw_header)
            .collect();
        assert_eq!(headers, vec![false, true, true]);
    }

    #[test]
    fn should_add_placeholder_label_when_datas_empty() {
        let mut panel = basic_panel();
        if let Some(attribute) = panel.print_attribute.as_mut() {
            attribute.print_left_margin = Some(5);
            attribute.print_top_margin = Some(8);
        }
        let datas = Vec::new();
        let ctx = default_ctx();
        let input = RenderInput {
            panel: &panel,
            datas: &datas,
            ctx: &ctx,
            page_width_mm: 100.0,
            page_height_mm: 100.0,
        };
        let pages = paginate_graphics(&input);
        assert_eq!(pages.len(), 1);
        assert_eq!(pages[0].len(), 1);
        assert_label(&pages[0][0], (0, 5.0, 8.0, (0, 0), 1, false, 0, true));
    }

    #[test]
    fn should_add_table_label_when_rows_empty() {
        let panel = table_panel(0, 0, 1, Some(0), "10");
        let datas = vec![PrintData::new()];
        let ctx = default_ctx();
        let input = RenderInput {
            panel: &panel,
            datas: &datas,
            ctx: &ctx,
            page_width_mm: 100.0,
            page_height_mm: 100.0,
        };
        let pages = paginate_graphics(&input);
        assert_eq!(pages.len(), 1);
        assert_label(&pages[0][0], (0, 0.0, 0.0, (0, 0), 1, true, 0, true));
    }

    #[test]
    fn should_share_first_table_segment_with_previous_label() {
        let mut panel = table_panel(0, 0, 1, Some(0), "10");
        if let Some(attribute) = panel.print_attribute.as_mut() {
            attribute.print_paper_col_num = Some(2);
        }
        let datas = vec![PrintData::new(), table_data(3)];
        let ctx = default_ctx();
        let input = RenderInput {
            panel: &panel,
            datas: &datas,
            ctx: &ctx,
            page_width_mm: 100.0,
            page_height_mm: 100.0,
        };
        let pages = paginate_graphics(&input);
        assert_eq!(pages.len(), 2);
        assert_eq!(pages[0].len(), 2, "首段与前一标签共页");
        assert_label(&pages[0][0], (0, 0.0, 0.0, (0, 0), 1, true, 0, true));
        // 第二槽位的标签上偏移 = 上边距 + 1×(纸高 + 列间距)。
        assert_label(&pages[0][1], (1, 0.0, 100.0, (0, 2), 1, true, 1, true));
        assert_label(&pages[1][0], (1, 0.0, 0.0, (2, 3), 2, false, 3, false));
    }

    #[test]
    fn should_reset_slot_counter_after_overflow() {
        let panel = table_panel(0, 0, 1, Some(0), "10");
        let datas = vec![table_data(5), table_data(5)];
        let ctx = default_ctx();
        let input = RenderInput {
            panel: &panel,
            datas: &datas,
            ctx: &ctx,
            page_width_mm: 100.0,
            page_height_mm: 100.0,
        };
        let pages = paginate_graphics(&input);
        assert_eq!(pages.len(), 6, "两条 5 行表格各分 3 页，溢出后槽位重置");
        let data_indices: Vec<usize> = pages
            .iter()
            .flatten()
            .map(|label| label.data_index)
            .collect();
        assert_eq!(data_indices, vec![0, 0, 0, 1, 1, 1]);
        let seg_pages: Vec<i32> = pages.iter().flatten().map(|label| label.seg_page).collect();
        assert_eq!(seg_pages, vec![1, 2, 3, 1, 2, 3]);
    }

    #[test]
    fn should_apply_scale_to_table_geometry() {
        // 缩放 2：表头 20/2=10mm、详情 50/2-10=15mm、表格顶部 10/2=5mm、
        // 不打印高度 20/2=10mm，可用底部 100-10=90mm。
        let panel = table_panel(0, 0, 2, Some(20), "20");
        let datas = vec![table_data(7)];
        let ctx = default_ctx();
        let input = RenderInput {
            panel: &panel,
            datas: &datas,
            ctx: &ctx,
            page_width_mm: 100.0,
            page_height_mm: 100.0,
        };
        let pages = paginate_graphics(&input);
        assert_eq!(pages.len(), 2);
        assert_label(&pages[0][0], (0, 0.0, 0.0, (0, 5), 1, true, 1, true));
        assert_label(&pages[1][0], (0, 0.0, 0.0, (5, 7), 2, false, 6, false));
    }

    #[test]
    fn should_tolerate_zero_row_num_without_panicking() {
        let mut panel = basic_panel();
        if let Some(attribute) = panel.print_attribute.as_mut() {
            attribute.print_paper_row_num = Some(0);
        }
        let datas = vec![PrintData::new(), PrintData::new()];
        let ctx = default_ctx();
        let input = RenderInput {
            panel: &panel,
            datas: &datas,
            ctx: &ctx,
            page_width_mm: 100.0,
            page_height_mm: 100.0,
        };
        // 源此处会抛 ArithmeticException；按 1 行兜底后每个标签独占一页。
        let pages = paginate_graphics(&input);
        assert_eq!(pages.len(), 2);
        assert!(pages.iter().all(|page| page.len() == 1));
    }

    #[test]
    fn should_tolerate_missing_print_attribute() {
        let mut panel = basic_panel();
        panel.print_attribute = None;
        let datas = vec![PrintData::new(), PrintData::new()];
        let ctx = default_ctx();
        let input = RenderInput {
            panel: &panel,
            datas: &datas,
            ctx: &ctx,
            page_width_mm: 100.0,
            page_height_mm: 100.0,
        };
        // 源此处会抛 NullPointerException；按单行单列、零边距兜底。
        let pages = paginate_graphics(&input);
        assert_eq!(pages.len(), 2);
        assert!(
            pages
                .iter()
                .flatten()
                .all(|label| label.print_left_mm == 0.0 && label.print_top_mm == 0.0)
        );
    }

    #[test]
    fn should_build_graphics_plan_in_points_without_dpi_or_rotation() {
        let mut panel = basic_panel();
        if let Some(attribute) = panel.print_attribute.as_mut() {
            attribute.print_orientation = Some("90".to_owned());
        }
        let datas = vec![PrintData::new()];
        let fonts = empty_fonts();
        let mut ctx = PdfPrintContext::create_default();
        ctx.dpi = 300.0;
        let input = RenderInput {
            panel: &panel,
            datas: &datas,
            ctx: &ctx,
            page_width_mm: 100.0,
            page_height_mm: 50.0,
        };
        let plan = build_plan_graphics(&input, &fonts).expect("Graphics plan 应成功");
        assert_eq!(plan.mode, CoordinateMode::Graphics);
        assert_eq!(plan.page_width_pt, 100.0 * POINTS_PER_MM);
        assert_eq!(plan.page_height_pt, 50.0 * POINTS_PER_MM);
        assert_eq!(plan.pages.len(), 1);
        // Graphics 渲染器不消费打印方向；DPI 缩放由光栅后端施加，不进入 plan。
        assert!(plan.pages.iter().all(|page| page.rotation == 0));

        let default_ctx = PdfPrintContext::create_default();
        let default_input = RenderInput {
            ctx: &default_ctx,
            ..input
        };
        let default_plan =
            build_plan_graphics(&default_input, &fonts).expect("默认上下文 Graphics plan 应成功");
        assert_eq!(plan.pages.len(), default_plan.pages.len());
        assert_eq!(plan.page_width_pt, default_plan.page_width_pt);
        assert_eq!(plan.page_height_pt, default_plan.page_height_pt);
    }

    #[test]
    fn should_be_deterministic_for_same_input() {
        let panel = table_panel(0, 0, 1, Some(0), "10");
        let datas = vec![table_data(5)];
        let ctx = default_ctx();
        let input = RenderInput {
            panel: &panel,
            datas: &datas,
            ctx: &ctx,
            page_width_mm: 100.0,
            page_height_mm: 100.0,
        };
        assert_eq!(paginate_graphics(&input), paginate_graphics(&input));
    }
}
