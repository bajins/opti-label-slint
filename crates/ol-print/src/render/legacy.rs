//! LegacyPdf 坐标模式的分页布局计划。
//!
//! 核心逻辑：逐行移植源 `CreatePdfUtil.buildPDFDoc` 的布局与分页流程（不绘制）——
//! 标签按 `row` 控 X（配行间距）、`col` 控 Y（配列间距）排入 `rowNum × colNum` 个页槽；
//! 表格行溢出时复用下一页槽位（槽位计数 `i` 与标签内页码 `currentPage` 递增），
//! 表头按「首页隐藏 / 表头固定」策略在续页重绘，footer 组件按标签面板底部与页高
//! 调整位置并在必要时另起槽位，首页固定组件追加到第 1 页。组件坐标只做 `/s`
//! 后与已乘毫米系数的纸偏移相加（源 legacy 语义，不乘 `K`），几何运算中源
//! `BigDecimalUtil` 的加减除走 `javacompat::floatdec`，源本身的裸 float 运算保持
//! IEEE 单精度语义。
//!
//! 设计意图：分页只做纯计算并记录逐槽绘制事件（组件位置、表格边框矩形及其上下文），
//! 不生成字形/位图；组件绘制项由后续绘制项生成阶段消费本模块的 [`LegacyLayout`]
//! 填充 [`RenderPlan`] 的页面绘制项。`RenderInput` 的 `page_width_mm/page_height_mm`
//! 不参与 LegacyPdf 页尺寸：页尺寸取自归一化后的打印属性纸宽高（源 `buildContext`）。

use ol_core::error::AppError;
use ol_core::javacompat::floatdec::DEFAULT_DIV_SCALE;
use ol_core::javacompat::floatdec::add;
use ol_core::javacompat::floatdec::div;
use ol_core::javacompat::floatdec::sub;
use ol_core::print::context::InstructionEnv;
use ol_core::print::data::PrintData;
use ol_core::print::defaults::DEFAULT_COUNT;
use ol_core::print::defaults::DEFAULT_PAPER_HEIGHT;
use ol_core::print::defaults::DEFAULT_PAPER_WIDTH;
use ol_core::print::defaults::normalize;
use ol_core::print::model::ModelParameter;
use ol_core::print::model::PrintModel;
use ol_core::print::model::PrintPanel;
use ol_core::print::model::should_skip_print;
use ol_core::print::plan::parse_float_safely;
use ol_core::print::plan::table_rows;
use tracing::warn;

use crate::fonts::FontRegistry;
use crate::render::ops::emit_legacy_page_with_env;
use crate::render::plan::BorderType;
use crate::render::plan::CoordinateMode;
use crate::render::plan::POINTS_PER_MM;
use crate::render::plan::PagePlan;
use crate::render::plan::RenderInput;
use crate::render::plan::RenderPlan;

/// 组件在 LegacyPdf 布局中的绘制角色。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegacyComponentRole {
    /// 系统变量组件（固定 box 或命中系统参数的 `$P{}` 变量文本）。
    Sys,
    /// 普通 header/footer 组件。
    Normal,
    /// 表格表头区域组件（续页表头重绘）。
    TableHeader,
    /// 表格详情行内组件。
    TableCell,
}

/// 表格矩形类别：表头矩形或详情行矩形。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegacyTableRectKind {
    /// 表格表头矩形。
    Header,
    /// 表格详情行矩形及其边框策略。
    Row {
        /// 当前标签表格数据行索引（0 基）。
        row_index: usize,
        /// 行边框策略（四线/三线/无底/仅左右）。
        border_type: BorderType,
    },
}

/// 组件绘制事件：组件索引与源模板坐标（左上原点、pt）。
#[derive(Debug, Clone, PartialEq)]
pub struct LegacyComponentLayout {
    /// 组件在 `panel.model_list` 中的索引。
    pub model_index: usize,
    /// 源坐标左边界（pt）。
    pub x: f32,
    /// 源坐标上边界（pt）。
    pub y: f32,
    /// 组件宽度（pt）。
    pub w: f32,
    /// 组件高度（pt）。
    pub h: f32,
    /// 绘制角色。
    pub role: LegacyComponentRole,
    /// 表格数据行索引（表头/详情组件为 `Some`）。
    pub table_row: Option<usize>,
    /// 所属标签在数据列表中的索引。
    pub data_index: usize,
    /// 所属标签总页数（源 `totalPage`）。
    pub total_page: i32,
    /// 绘制时的标签内页码（源 `currentPage`，1 基）。
    pub current_page: i32,
    /// 绘制时的表格排序号（1 基，源 `tableSort`）。
    pub table_sort: i32,
}

/// 表格矩形绘制事件（表头或详情行）。
#[derive(Debug, Clone, PartialEq)]
pub struct LegacyTableRectLayout {
    /// 表格组件在 `panel.model_list` 中的索引。
    pub table_model_index: usize,
    /// 源坐标左边界（pt）。
    pub x: f32,
    /// 源坐标上边界（pt）。
    pub y: f32,
    /// 矩形宽度（pt）。
    pub w: f32,
    /// 矩形高度（pt）。
    pub h: f32,
    /// 矩形类别。
    pub kind: LegacyTableRectKind,
}

/// 单槽绘制事件：按源绘制顺序排列的组件与表格矩形。
#[derive(Debug, Clone, PartialEq)]
pub enum LegacyEvent {
    /// 组件绘制事件。
    Component(LegacyComponentLayout),
    /// 表格矩形绘制事件。
    TableRect(LegacyTableRectLayout),
}

/// 页槽布局：一次「新建页/复用槽位」后的绘制上下文。
///
/// 标签起点、表格溢出续画与 footer 分页续画各产生一个槽；同一物理页可含多个槽。
#[derive(Debug, Clone, PartialEq)]
pub struct LegacySlotLayout {
    /// 当前标签在数据列表中的索引。
    pub data_index: usize,
    /// 标签内页码（源 `currentPage`，1 基）。
    pub current_page: i32,
    /// 标签总页数（源 `totalPage`）。
    pub total_page: i32,
    /// 槽位左偏移（pt）。
    pub print_left_pt: f32,
    /// 槽位上偏移（pt）。
    pub print_top_pt: f32,
    /// 按绘制顺序排列的事件。
    pub events: Vec<LegacyEvent>,
}

/// 物理页布局。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LegacyPageLayout {
    /// 物理页上的槽位，按绘制顺序排列。
    pub slots: Vec<LegacySlotLayout>,
    /// 追加到第 1 页的固定组件绘制（footer 固定组件）。
    pub fixed_overlays: Vec<LegacyComponentLayout>,
}

/// LegacyPdf 布局计划：页尺寸（pt）、统一旋转角与逐页排布。
#[derive(Debug, Clone, PartialEq)]
pub struct LegacyLayout {
    /// 页面宽度（pt）。
    pub page_width_pt: f32,
    /// 页面高度（pt）。
    pub page_height_pt: f32,
    /// 全部页面统一的旋转角（源 `Integer.parseInt(printOrientation)`，失败为 0）。
    pub rotation: i32,
    /// 物理页列表。
    pub pages: Vec<LegacyPageLayout>,
}

/// 构建 LegacyPdf 布局计划：移植源 `buildPDFDoc` 的布局与分页（不绘制）。
///
/// 形参 `input`：渲染输入；LegacyPdf 页尺寸取自归一化后的打印属性纸宽高，
/// `input.page_width_mm/page_height_mm` 不参与。
///
/// 返回：逐页槽位与事件；始终至少一页。
pub fn build_legacy_layout(input: &RenderInput<'_>) -> LegacyLayout {
    build_legacy_layout_with_env(input, &InstructionEnv::default())
}

/// 构建 LegacyPdf 布局计划（指定指令环境）。
///
/// 形参 `input`：渲染输入；LegacyPdf 页尺寸取自归一化后的打印属性纸宽高，
/// `input.page_width_mm/page_height_mm` 不参与；
/// 形参 `env`：指令生成环境（系统参数覆盖参与 `$P{}` 变量文本的系统组件归类）。
///
/// 返回：逐页槽位与事件；始终至少一页。
pub fn build_legacy_layout_with_env(input: &RenderInput<'_>, env: &InstructionEnv) -> LegacyLayout {
    let panel = input.panel;
    let models = panel.model_list.as_deref().unwrap_or(&[]);
    // 源 buildContext 先补全打印属性并写回面板；Rust 侧只保留补全结果，不改写模板。
    let attribute = normalize(panel.print_attribute.clone(), Some(panel), None, None);
    let scale = panel.effective_scale();
    let mut row_num = attribute.print_paper_row_num.unwrap_or(DEFAULT_COUNT);
    if row_num == 0 {
        // 源此处执行 i / rowNum 会抛 ArithmeticException，按 1 行兜底保证库层不 panic。
        warn!("printPaperRowNum 为 0，LegacyPdf 分页按 1 行处理");
        row_num = 1;
    }
    let config = PaginationConfig {
        scale,
        row_num,
        col_num: attribute.print_paper_col_num.unwrap_or(DEFAULT_COUNT),
        left_margin: attribute.print_left_margin.unwrap_or(0),
        top_margin: attribute.print_top_margin.unwrap_or(0),
        row_margin: attribute.print_paper_row_margin.unwrap_or(0),
        col_margin: attribute.print_paper_col_margin.unwrap_or(0),
        paper_width: panel.paper_width,
        paper_height: panel.paper_height,
        page_width: attribute.print_paper_width.unwrap_or(DEFAULT_PAPER_WIDTH) * POINTS_PER_MM,
        page_height: attribute.print_paper_height.unwrap_or(DEFAULT_PAPER_HEIGHT) * POINTS_PER_MM,
        panel_height: panel.paper_height * POINTS_PER_MM,
        table_not_print_height: divide_by_scale(
            panel.table_not_print_height.unwrap_or(0) as f32,
            scale,
        ),
        rotation: page_rotation(attribute.print_orientation.as_deref()),
        table_head_fix: panel.table_head_fix,
        first_page_table_head_hidden: panel.first_page_table_head_hidden,
    };
    let groups = group_legacy(models, env);
    let planner = LegacyPlanner {
        panel,
        models,
        groups,
        config,
        pages: Vec::new(),
        i: 0,
        col: 0,
        row: 0,
        print_left: 0.0,
        print_top: 0.0,
        data_index: 0,
        total_page: 1,
        current_page: 1,
        table_sort: 0,
        table_index: 0,
        init_table_y: 0.0,
        table_header_h: 0.0,
        table_detail_h: 0.0,
        last_table_page: 1,
        table_static_header_h: -1.0,
        table_left_x: -1.0,
        table_right_x: -1.0,
    };
    planner.run(input.datas)
}

/// 分页配置：归一化打印属性与模板面板推导出的固定参数（pt 与源整数语义并存）。
#[derive(Debug, Clone, Copy)]
struct PaginationConfig {
    /// 有效缩放比例（`paperScale == 0` 按 1）。
    scale: i32,
    /// 行数（0 已按 1 兜底）。
    row_num: i32,
    /// 列数。
    col_num: i32,
    /// 左边距（mm）。
    left_margin: i32,
    /// 上边距（mm）。
    top_margin: i32,
    /// 行间距（mm）。
    row_margin: i32,
    /// 列间距（mm）。
    col_margin: i32,
    /// 标签面板宽度（mm）。
    paper_width: f32,
    /// 标签面板高度（mm）。
    paper_height: f32,
    /// 页面宽度（pt）。
    page_width: f32,
    /// 页面高度（pt）。
    page_height: f32,
    /// 标签面板高度（pt）。
    panel_height: f32,
    /// 表格不打印高度（源只除以缩放比例，不乘毫米系数）。
    table_not_print_height: f32,
    /// 页面旋转角。
    rotation: i32,
    /// 表头固定标识（1=固定）。
    table_head_fix: i32,
    /// 首页表头隐藏标识（1=隐藏）。
    first_page_table_head_hidden: i32,
}

/// LegacyPdf 组件分组：索引均指向 `panel.model_list`。
#[derive(Debug, Clone, Default)]
struct LegacyGroups {
    /// 系统变量组件（首个表格之前的固定 box + 命中系统参数的变量文本）。
    sys: Vec<usize>,
    /// 表格详情组件（`inTable == true`）。
    table: Vec<usize>,
    /// 表格表头区域组件。
    table_header: Vec<usize>,
    /// 表头区域组件（含表格本身，表格最后追加）。
    header: Vec<usize>,
    /// 表格下方组件（按 top 稳定排序）。
    footer: Vec<usize>,
}

/// 平移/尺寸矩形（源模板坐标，左上原点、pt）。
#[derive(Debug, Clone, Copy)]
struct RectGeometry {
    /// 左边界。
    x: f32,
    /// 上边界。
    y: f32,
    /// 宽度。
    w: f32,
    /// 高度。
    h: f32,
}

/// LegacyPdf 分页器：持有源 `BuildContext` 的可变分页状态与逐页布局结果。
struct LegacyPlanner<'a> {
    /// 模板面板。
    panel: &'a PrintPanel,
    /// 组件列表。
    models: &'a [PrintModel],
    /// 组件分组。
    groups: LegacyGroups,
    /// 固定分页参数。
    config: PaginationConfig,
    /// 逐物理页布局。
    pages: Vec<LegacyPageLayout>,
    /// 当前物理页已用槽位计数（新建页时归零）。
    i: i32,
    /// 当前列位置（Y 方向）。
    col: i32,
    /// 当前行位置（X 方向）。
    row: i32,
    /// 当前槽位左偏移（pt）。
    print_left: f32,
    /// 当前槽位上偏移（pt）。
    print_top: f32,
    /// 当前标签在数据列表中的索引。
    data_index: usize,
    /// 当前标签总页数（源 `totalPage`）。
    total_page: i32,
    /// 标签内页码（源 `currentPage`）。
    current_page: i32,
    /// 表格排序号（源 `tableSort`）。
    table_sort: i32,
    /// 当前分段内表格行索引（源 `tableIndex`）。
    table_index: i32,
    /// 表格起始 Y（源模板坐标，不含纸偏移）。
    init_table_y: f32,
    /// 表头高度（pt）。
    table_header_h: f32,
    /// 详情行高度（pt）。
    table_detail_h: f32,
    /// 表格最后所在标签内页码。
    last_table_page: i32,
    /// 表格静态表头高度（首次计算后固定）。
    table_static_header_h: f32,
    /// 表格左边界 X（源坐标）。
    table_left_x: f32,
    /// 表格右边界 X（源坐标）。
    table_right_x: f32,
}

impl LegacyPlanner<'_> {
    /// 逐标签执行分页并返回布局计划。
    ///
    /// 形参 `datas`：打印数据列表；空列表按 1 个占位标签渲染。
    fn run(mut self, datas: &[PrintData]) -> LegacyLayout {
        let label_count = if datas.is_empty() { 1 } else { datas.len() };
        let need_total_page = is_need_total_page(self.panel.model_parameter_list.as_deref());
        for label_index in 0..label_count {
            let rows = table_rows(datas.get(label_index));
            let total_page = if need_total_page {
                calculate_total_page(self.models, &self.groups, &rows, &self.config)
            } else {
                1
            };
            self.data_index = label_index;
            self.total_page = total_page;
            self.current_page = 1;
            // 源在标签起点以字面量 1 绘制 sys 组件（不读取上一标签遗留的 tableSort）。
            self.table_sort = 1;
            self.allocate_slot();
            self.table_index = 0;
            self.init_table_y = 0.0;
            self.table_header_h = 0.0;
            self.table_detail_h = 0.0;
            self.last_table_page = 1;
            self.table_static_header_h = -1.0;
            self.table_left_x = -1.0;
            self.table_right_x = -1.0;
            self.draw_header(&rows);
            self.draw_footer();
        }
        if self.pages.is_empty() {
            self.pages.push(LegacyPageLayout::default());
        }
        LegacyLayout {
            page_width_pt: self.config.page_width,
            page_height_pt: self.config.page_height,
            rotation: self.config.rotation,
            pages: self.pages,
        }
    }

    /// 新建物理页并归零槽位计数（源 `createNewPage`）。
    fn create_new_page(&mut self) {
        self.pages.push(LegacyPageLayout::default());
        self.i = 0;
        self.col = 0;
    }

    /// 申请一个页槽：必要时新建物理页，计算纸偏移，追加槽位并绘制系统变量组件。
    fn allocate_slot(&mut self) {
        self.col = java_int_div(self.i, self.config.row_num);
        if self.i == 0 || self.col == self.config.col_num {
            self.create_new_page();
        }
        self.calculate_pagination();
        self.i = self.i.wrapping_add(1);
        self.push_slot();
        self.draw_sys();
    }

    /// 计算当前槽位的行位置与纸偏移（源 `calculatePagination`）。
    fn calculate_pagination(&mut self) {
        self.row = java_int_rem(self.i, self.config.row_num);
        self.print_left = (self.config.left_margin as f32
            + self.row as f32 * (self.config.paper_width + self.config.row_margin as f32))
            * POINTS_PER_MM;
        self.print_top = (self.config.top_margin as f32
            + self.col as f32 * (self.config.paper_height + self.config.col_margin as f32))
            * POINTS_PER_MM;
    }

    /// 计算当前标签面板底边（源模板坐标，pt；源 `calculatePanelMinY`）。
    fn calculate_panel_min_y(&self) -> f32 {
        let spread = self.i.wrapping_sub(1) as f32 / self.config.row_num as f32;
        (self.config.top_margin as f32
            + spread * (self.config.paper_height + self.config.col_margin as f32))
            * POINTS_PER_MM
            + self.config.panel_height
    }

    /// 在当前物理页追加一个槽位。
    fn push_slot(&mut self) {
        if self.pages.is_empty() {
            self.pages.push(LegacyPageLayout::default());
        }
        if let Some(page) = self.pages.last_mut() {
            page.slots.push(LegacySlotLayout {
                data_index: self.data_index,
                current_page: self.current_page,
                total_page: self.total_page,
                print_left_pt: self.print_left,
                print_top_pt: self.print_top,
                events: Vec::new(),
            });
        }
    }

    /// 向当前槽位追加绘制事件。
    ///
    /// 形参 `event`：绘制事件。
    fn push_event(&mut self, event: LegacyEvent) {
        if let Some(slot) = self.pages.last_mut().and_then(|page| page.slots.last_mut()) {
            slot.events.push(event);
        }
    }

    /// 追加组件事件（跳过 `needPrint` 非 Y 的组件）。
    ///
    /// 形参 `model_index`：组件索引；
    /// 形参 `geometry`：组件几何（源坐标）；
    /// 形参 `role`：绘制角色；
    /// 形参 `table_row`：表格数据行索引。
    fn push_component(
        &mut self,
        model_index: usize,
        geometry: RectGeometry,
        role: LegacyComponentRole,
        table_row: Option<usize>,
    ) {
        let Some(model) = self.models.get(model_index) else {
            return;
        };
        if should_skip_print(model) {
            return;
        }
        self.push_event(LegacyEvent::Component(LegacyComponentLayout {
            model_index,
            x: geometry.x,
            y: geometry.y,
            w: geometry.w,
            h: geometry.h,
            role,
            table_row,
            data_index: self.data_index,
            total_page: self.total_page,
            current_page: self.current_page,
            table_sort: self.table_sort,
        }));
    }

    /// 追加固定组件到第 1 页的绘制列表（footer 固定组件 APPEND 语义）。
    ///
    /// 形参 `model_index`：组件索引；
    /// 形参 `geometry`：组件几何（源坐标）。
    fn push_fixed_overlay(&mut self, model_index: usize, geometry: RectGeometry) {
        let Some(model) = self.models.get(model_index) else {
            return;
        };
        if should_skip_print(model) {
            return;
        }
        let component = LegacyComponentLayout {
            model_index,
            x: geometry.x,
            y: geometry.y,
            w: geometry.w,
            h: geometry.h,
            role: LegacyComponentRole::Normal,
            table_row: None,
            data_index: self.data_index,
            total_page: self.total_page,
            current_page: self.current_page,
            table_sort: self.table_sort,
        };
        if let Some(page) = self.pages.first_mut() {
            page.fixed_overlays.push(component);
        }
    }

    /// 追加表格矩形事件。
    ///
    /// 形参 `table_model_index`：表格组件索引；
    /// 形参 `geometry`：矩形几何（源坐标）；
    /// 形参 `kind`：矩形类别。
    fn push_table_rect(
        &mut self,
        table_model_index: usize,
        geometry: RectGeometry,
        kind: LegacyTableRectKind,
    ) {
        self.push_event(LegacyEvent::TableRect(LegacyTableRectLayout {
            table_model_index,
            x: geometry.x,
            y: geometry.y,
            w: geometry.w,
            h: geometry.h,
            kind,
        }));
    }

    /// 绘制系统变量组件到当前槽位（源 `drawSysModelToPdf` 的布局部分）。
    fn draw_sys(&mut self) {
        let indices = self.groups.sys.clone();
        for index in indices {
            let Some(model) = self.models.get(index) else {
                continue;
            };
            let x = add(
                divide_by_scale(model.left as f32, self.config.scale),
                self.print_left,
            );
            let y = add(
                divide_by_scale(model.top as f32, self.config.scale),
                self.print_top,
            );
            let w = divide_by_scale(model.width as f32, self.config.scale);
            let h = divide_by_scale(model.height as f32, self.config.scale);
            self.push_component(
                index,
                RectGeometry { x, y, w, h },
                LegacyComponentRole::Sys,
                None,
            );
        }
    }

    /// 绘制 header 区域组件（源 `drawHeader`）。
    ///
    /// 形参 `rows`：当前标签表格数据行。
    fn draw_header(&mut self, rows: &[PrintData]) {
        let indices = self.groups.header.clone();
        for index in indices {
            let Some(model) = self.models.get(index) else {
                continue;
            };
            let classify = model.classify.as_deref().unwrap_or("");
            let geometry = RectGeometry {
                x: add(
                    divide_by_scale(model.left as f32, self.config.scale),
                    self.print_left,
                ),
                y: add(
                    divide_by_scale(model.top as f32, self.config.scale),
                    self.print_top,
                ),
                w: divide_by_scale(model.width as f32, self.config.scale),
                h: divide_by_scale(model.height as f32, self.config.scale),
            };
            self.table_left_x = -1.0;
            self.table_right_x = -1.0;
            if classify == "table" {
                if should_skip_print(model) {
                    continue;
                }
                self.draw_table(index, geometry, rows);
                continue;
            }
            if self.config.first_page_table_head_hidden == 1 {
                let z_index = model.z_index;
                let skip = self.groups.table_header.iter().any(|&header_index| {
                    self.models
                        .get(header_index)
                        .is_some_and(|header| header.z_index == z_index && header.is_fix != 1)
                });
                if skip {
                    continue;
                }
            }
            self.push_component(index, geometry, LegacyComponentRole::Normal, None);
        }
    }

    /// 绘制表格组件（源 `drawTable` 的分页与表头/行布局）。
    ///
    /// 形参 `table_index`：表格组件索引；
    /// 形参 `geometry`：表格几何（源坐标）；
    /// 形参 `rows`：当前标签表格数据行。
    fn draw_table(&mut self, table_index: usize, geometry: RectGeometry, rows: &[PrintData]) {
        let Some(model) = self.models.get(table_index) else {
            return;
        };
        let model_left = model.left;
        let model_top = model.top;
        let header_text = model.pre_value.clone();
        let border = line_border(model, self.config.scale);
        self.table_left_x = geometry.x;
        self.table_right_x = geometry.x + geometry.w;
        self.init_table_y = divide_by_scale(model_top as f32, self.config.scale);
        self.table_header_h = divide_by_scale(
            parse_float_safely(header_text.as_deref()),
            self.config.scale,
        );
        if self.table_static_header_h == -1.0 {
            self.table_static_header_h = self.init_table_y;
        }
        self.table_detail_h = sub(geometry.h, self.table_header_h);
        let mut y1 = sub(self.config.page_height, geometry.y);
        if self.current_page == 1 && self.config.first_page_table_head_hidden == 1 {
            y1 += self.table_header_h;
        }
        let mut x1 = geometry.x;
        let mut table_w = geometry.w;
        if x1 + table_w + 1.0 > self.config.page_width {
            table_w = self.config.page_width - border;
        }
        let draw_initial_header = if self.config.first_page_table_head_hidden == 1 {
            self.current_page > 1
        } else {
            true
        };
        if draw_initial_header {
            self.push_table_rect(
                table_index,
                RectGeometry {
                    x: x1,
                    y: sub(self.config.page_height, y1),
                    w: table_w,
                    h: self.table_header_h,
                },
                LegacyTableRectKind::Header,
            );
        }
        for row_index in 0..rows.len() {
            let row_step = if self.current_page == 1 && self.table_index == 0 {
                self.table_header_h
            } else {
                self.table_detail_h
            };
            y1 = sub(y1, row_step);
            let panel_min_y = self.calculate_panel_min_y();
            if y1 - self.table_detail_h - self.config.table_not_print_height
                < sub(self.config.page_height, panel_min_y)
            {
                self.table_index = 0;
                self.last_table_page = self.last_table_page.wrapping_add(1);
                self.current_page = self.current_page.wrapping_add(1);
                self.allocate_slot();
                x1 = add(
                    divide_by_scale(model_left as f32, self.config.scale),
                    self.print_left,
                );
                y1 = sub(self.config.page_height, self.print_top);
                y1 = self.draw_continuation_header(table_index, row_index, x1, y1, table_w);
            }
            let border_type = self.choose_border_type(y1, rows.len());
            self.push_table_rect(
                table_index,
                RectGeometry {
                    x: x1,
                    y: sub(self.config.page_height, y1),
                    w: table_w,
                    h: self.table_detail_h,
                },
                LegacyTableRectKind::Row {
                    row_index,
                    border_type,
                },
            );
            self.draw_table_inner_components(row_index, y1);
            self.table_sort = self.table_sort.wrapping_add(1);
            self.table_index = self.table_index.wrapping_add(1);
        }
    }

    /// 表格续页表头重绘（源 `drawTableHeaderIfNeeded`）。
    ///
    /// 形参 `table_index`：表格组件索引；
    /// 形参 `row_index`：触发行溢出的表格行索引；
    /// 形参 `x1`：表格左边界（pt）；
    /// 形参 `y1`：表头矩形上边界（PDF 坐标）；
    /// 形参 `table_w`：表格宽度（pt）。
    ///
    /// 返回：调整后的表格当前 Y（PDF 坐标）。
    fn draw_continuation_header(
        &mut self,
        table_index: usize,
        row_index: usize,
        x1: f32,
        y1: f32,
        table_w: f32,
    ) -> f32 {
        if self.config.table_head_fix == 1 {
            // 表头固定：表头上移到表格静态起始位置（源为裸 float 减法）。
            let header_y = y1 - self.table_static_header_h;
            self.push_table_rect(
                table_index,
                RectGeometry {
                    x: x1,
                    y: sub(self.config.page_height, header_y),
                    w: table_w,
                    h: self.table_header_h,
                },
                LegacyTableRectKind::Header,
            );
            self.draw_table_header_components(row_index, header_y);
            sub(header_y, self.table_header_h)
        } else if self.config.first_page_table_head_hidden == 1 && self.current_page > 1 {
            self.push_table_rect(
                table_index,
                RectGeometry {
                    x: x1,
                    y: sub(self.config.page_height, y1),
                    w: table_w,
                    h: self.table_header_h,
                },
                LegacyTableRectKind::Header,
            );
            self.draw_table_header_components(row_index, y1);
            sub(y1, self.table_header_h)
        } else {
            y1
        }
    }

    /// 绘制表格表头区域组件（源 `drawTableHeaderComponents`）。
    ///
    /// 形参 `row_index`：当前表格数据行索引（用于 `$T{}` 取值）；
    /// 形参 `y1`：表头矩形上边界（PDF 坐标）。
    fn draw_table_header_components(&mut self, row_index: usize, y1: f32) {
        let indices = self.groups.table_header.clone();
        for index in indices {
            let Some(model) = self.models.get(index) else {
                continue;
            };
            let x = add(
                divide_by_scale(model.left as f32, self.config.scale),
                self.print_left,
            );
            let base_y = divide_by_scale(model.top as f32, self.config.scale);
            let w = divide_by_scale(model.width as f32, self.config.scale);
            let h = divide_by_scale(model.height as f32, self.config.scale);
            // 源为裸 float 运算：getLineY(y1) + top/s - initTableY。
            let y = sub(self.config.page_height, y1) + base_y - self.init_table_y;
            self.push_component(
                index,
                RectGeometry { x, y, w, h },
                LegacyComponentRole::TableHeader,
                Some(row_index),
            );
        }
    }

    /// 绘制表格详情行内组件（源 `drawTableInnerComponents`）。
    ///
    /// 形参 `row_index`：当前表格数据行索引；
    /// 形参 `y1`：当前行上边界（PDF 坐标）。
    fn draw_table_inner_components(&mut self, row_index: usize, y1: f32) {
        let indices = self.groups.table.clone();
        for index in indices {
            let Some(model) = self.models.get(index) else {
                continue;
            };
            let classify = model.classify.as_deref().unwrap_or("");
            if classify == "text" && model.table_text_first_show == Some(1) && self.table_index > 0
            {
                continue;
            }
            let x = add(
                divide_by_scale(model.left as f32, self.config.scale),
                self.print_left,
            );
            let base_y = divide_by_scale(model.top as f32, self.config.scale);
            let w = divide_by_scale(model.width as f32, self.config.scale);
            let h = divide_by_scale(model.height as f32, self.config.scale);
            // 源为裸 float 运算：getLineY(y1) - 表头高 + top/s - initTableY。
            let y = (sub(self.config.page_height, y1) - self.table_header_h) + base_y
                - self.init_table_y;
            self.push_component(
                index,
                RectGeometry { x, y, w, h },
                LegacyComponentRole::TableCell,
                Some(row_index),
            );
        }
    }

    /// 选择当前表格行的边框策略（源 `drawTableDetailRow`）。
    ///
    /// 形参 `y1`：当前行上边界（PDF 坐标）；
    /// 形参 `row_count`：当前标签表格数据总行数。
    fn choose_border_type(&self, y1: f32, row_count: usize) -> BorderType {
        if self.config.table_head_fix == 1 {
            if self.table_index == 0 && self.current_page == 1 {
                BorderType::FourLine
            } else {
                BorderType::ThreeLine
            }
        } else if self.config.first_page_table_head_hidden == 1 {
            let row_step = if self.current_page == 1 && self.table_index == 0 {
                self.table_header_h
            } else {
                self.table_detail_h
            };
            let y_t = sub(y1, row_step);
            let panel_min_y = self.calculate_panel_min_y();
            if self.table_index == 0 {
                BorderType::NoBottom
            } else if i64::from(self.table_sort) >= row_count as i64
                || y_t - self.table_detail_h - self.config.table_not_print_height
                    <= sub(self.config.page_height, panel_min_y)
            {
                BorderType::ThreeLine
            } else {
                BorderType::OnlyLeftRight
            }
        } else if self.table_index == 0 {
            BorderType::FourLine
        } else {
            BorderType::ThreeLine
        }
    }

    /// 绘制 footer 区域组件（源 `drawFooter`）。
    fn draw_footer(&mut self) {
        let indices = self.groups.footer.clone();
        for index in indices {
            let Some(model) = self.models.get(index) else {
                continue;
            };
            let classify = model.classify.as_deref().unwrap_or("");
            let left = model.left;
            let top = model.top;
            let is_fix = model.is_fix;
            let mut model_x = add(
                divide_by_scale(left as f32, self.config.scale),
                self.print_left,
            );
            let mut model_y = add(
                divide_by_scale(top as f32, self.config.scale),
                self.print_top,
            );
            let w = divide_by_scale(model.width as f32, self.config.scale);
            let h = divide_by_scale(model.height as f32, self.config.scale);
            if classify == "table" {
                continue;
            }
            if self.current_page == 1 {
                if model_y > self.init_table_y + self.table_header_h + self.table_detail_h {
                    model_y += self.table_detail_h * (self.table_index - 1) as f32;
                }
                if model_y + h > self.config.panel_height && is_fix != 1 {
                    self.current_page = self.current_page.wrapping_add(1);
                    self.init_table_y =
                        model_y - self.table_detail_h * (self.table_index - 1) as f32;
                    self.allocate_slot();
                    model_y = self.print_top;
                    model_x = add(
                        divide_by_scale(left as f32, self.config.scale),
                        self.print_left,
                    );
                }
            } else if self.current_page == self.last_table_page {
                let table_y = self.init_table_y + self.table_header_h + self.table_detail_h;
                if model_y > table_y {
                    model_y = model_y - table_y + self.table_detail_h * self.table_index as f32;
                }
                if model_y + h > self.config.page_height && is_fix != 1 {
                    self.init_table_y = model_y;
                    self.current_page = self.current_page.wrapping_add(1);
                    self.allocate_slot();
                    model_y = self.print_top;
                    model_x = add(
                        divide_by_scale(left as f32, self.config.scale),
                        self.print_left,
                    );
                }
            } else {
                model_y -= self.init_table_y;
            }
            let table_flag = self.table_left_x != -1.0
                && self.table_right_x != -1.0
                && (model_x < self.table_left_x || model_x > self.table_right_x);
            if table_flag {
                if is_fix == 1 {
                    let fixed_y = add(
                        divide_by_scale(top as f32, self.config.scale),
                        self.print_top,
                    );
                    self.push_fixed_overlay(
                        index,
                        RectGeometry {
                            x: model_x,
                            y: fixed_y,
                            w,
                            h,
                        },
                    );
                } else {
                    let normal_y = add(
                        divide_by_scale(top as f32, self.config.scale),
                        self.print_top,
                    );
                    self.push_component(
                        index,
                        RectGeometry {
                            x: model_x,
                            y: normal_y,
                            w,
                            h,
                        },
                        LegacyComponentRole::Normal,
                        None,
                    );
                }
            } else {
                self.push_component(
                    index,
                    RectGeometry {
                        x: model_x,
                        y: model_y,
                        w,
                        h,
                    },
                    LegacyComponentRole::Normal,
                    None,
                );
            }
        }
    }
}

/// 按源 `getModelListMap` 规则分组组件（指定指令环境）。
///
/// 形参 `models`：模板组件列表；
/// 形参 `env`：指令生成环境（系统参数覆盖决定 `$P{}` 变量文本是否归入系统组件）。
fn group_legacy(models: &[PrintModel], env: &InstructionEnv) -> LegacyGroups {
    let mut groups = LegacyGroups::default();
    let mut table_index = None;
    let mut max_table_h = 0.0f32;
    let mut max_table_w = 0.0f32;
    // 第一遍：收集首个表格之前的固定 box，并以首个表格右下边界作为表头区域范围。
    for (index, model) in models.iter().enumerate() {
        let classify = model.classify.as_deref().unwrap_or("");
        if classify == "box" && model.is_fix == 1 {
            groups.sys.push(index);
            continue;
        }
        if classify == "table" {
            max_table_h = model.top.wrapping_add(model.height) as f32;
            max_table_w = model.left.wrapping_add(model.width) as f32;
            table_index = Some(index);
            break;
        }
    }
    // 第二遍：按表头区域/inTable/位置归类。
    for (index, model) in models.iter().enumerate() {
        let classify = model.classify.as_deref().unwrap_or("");
        if classify == "varText"
            && let Some(code_text) = model.code_text.as_deref()
            && let Some(key) = sys_param_key(code_text)
            && is_sys_param(key, env)
        {
            groups.sys.push(index);
            continue;
        }
        if model.in_table {
            groups.table.push(index);
            continue;
        }
        if max_table_h == 0.0 {
            groups.header.push(index);
            continue;
        }
        let table = table_index.and_then(|position| models.get(position));
        let include_table_head = max_table_w >= model.left as f32
            && classify != "table"
            && table.is_some_and(|table| model.left >= table.left);
        if max_table_h >= model.top as f32 && include_table_head {
            if classify != "table" {
                if table.is_some_and(|table| model.top >= table.top) {
                    groups.table_header.push(index);
                }
                groups.header.push(index);
            }
            continue;
        }
        groups.footer.push(index);
    }
    if max_table_h > 0.0
        && let Some(index) = table_index
    {
        groups.header.push(index);
    }
    groups
        .footer
        .sort_by_key(|&index| models.get(index).map_or(0, |model| model.top));
    groups
}

/// 提取变量文本的 `$P{key}` 键名；非该形态返回 `None`。
///
/// 形参 `code_text`：组件文本内容。
fn sys_param_key(code_text: &str) -> Option<&str> {
    if code_text.starts_with("$P{") && code_text.ends_with('}') && code_text.len() >= 4 {
        code_text.get(3..code_text.len() - 1)
    } else {
        None
    }
}

/// 判断键是否为系统参数：源以线程级系统参数覆盖（预览注入）判断非空值。
///
/// 形参 `key`：`$P{}` 中的键名；
/// 形参 `env`：指令生成环境（系统参数覆盖）。
fn is_sys_param(key: &str, env: &InstructionEnv) -> bool {
    env.sys_params
        .get(key)
        .is_some_and(|value| !value.is_empty())
}

/// 是否需要预计算总页数（源 `isNeedTotalPageByMpu`）。
///
/// 源对 `modelParameterList` 与 `layer` 为 null 时抛 NPE；Rust 按空列表/不触发处理。
///
/// 形参 `parameters`：模板参数列表，可为 `None`。
fn is_need_total_page(parameters: Option<&[ModelParameter]>) -> bool {
    parameters.unwrap_or(&[]).iter().any(|parameter| {
        matches!(
            parameter.id.as_deref(),
            Some("totalPage") | Some("Page X of Y")
        ) && parameter
            .layer
            .as_ref()
            .is_some_and(|layer| !layer.is_empty())
    })
}

/// 预计算标签总页数（源 `calculateTotalPage`；只推进分页状态，不绘制）。
///
/// 形参 `models`：模板组件列表；
/// 形参 `groups`：组件分组；
/// 形参 `rows`：当前标签表格数据行；
/// 形参 `config`：分页配置。
fn calculate_total_page(
    models: &[PrintModel],
    groups: &LegacyGroups,
    rows: &[PrintData],
    config: &PaginationConfig,
) -> i32 {
    let mut i = 0i32;
    let mut current_page = 1i32;
    let mut print_top = config.top_margin as f32 * POINTS_PER_MM;
    i = i.wrapping_add(1);
    let mut table_index = 0i32;
    let mut init_table_y = 0.0f32;
    let mut table_header_h = 0.0f32;
    let mut table_detail_h = 0.0f32;
    let mut last_table_page = 1i32;
    for &index in &groups.header {
        let Some(model) = models.get(index) else {
            continue;
        };
        if model.classify.as_deref().unwrap_or("") != "table" {
            continue;
        }
        if should_skip_print(model) {
            continue;
        }
        let model_y = add(divide_by_scale(model.top as f32, config.scale), print_top);
        let model_h = divide_by_scale(model.height as f32, config.scale);
        init_table_y = model_y;
        table_header_h =
            divide_by_scale(parse_float_safely(model.pre_value.as_deref()), config.scale);
        table_detail_h = sub(model_h, table_header_h);
        let mut y1 = sub(config.page_height, model_y);
        for _row in rows {
            let step = if current_page == 1 && table_index == 0 {
                table_header_h
            } else {
                table_detail_h
            };
            y1 = sub(y1, step);
            let spread = i.wrapping_sub(1) as f32 / config.row_num as f32;
            let panel_min_y = (config.top_margin as f32
                + spread * (config.paper_height + config.col_margin as f32))
                * POINTS_PER_MM
                + config.panel_height;
            // 源左侧为裸 float 减法（与主分页一致），右侧 getLineY 走 BigDecimal 减法。
            if y1 - table_detail_h < sub(config.page_height, panel_min_y) {
                table_index = 0;
                last_table_page = last_table_page.wrapping_add(1);
                current_page = current_page.wrapping_add(1);
                let mut col = java_int_div(i, config.row_num);
                if i == 0 || col == config.col_num {
                    col = 0;
                    i = 0;
                }
                print_top = (config.top_margin as f32
                    + col as f32 * (config.paper_height + config.col_margin as f32))
                    * POINTS_PER_MM;
                i = i.wrapping_add(1);
                y1 = sub(config.page_height, print_top);
            }
            table_index = table_index.wrapping_add(1);
        }
    }
    for &index in &groups.footer {
        let Some(model) = models.get(index) else {
            continue;
        };
        if model.classify.as_deref().unwrap_or("") == "table" {
            continue;
        }
        let mut model_y = add(divide_by_scale(model.top as f32, config.scale), print_top);
        let model_h = divide_by_scale(model.height as f32, config.scale);
        if current_page == 1 {
            let table_bottom = init_table_y + table_header_h + table_detail_h;
            if model_y > table_bottom {
                model_y += table_detail_h * (table_index - 1) as f32;
            }
            if model_y + model_h > config.panel_height {
                current_page = current_page.wrapping_add(1);
                init_table_y = model_y - table_detail_h * (table_index - 1) as f32;
                let mut col = java_int_div(i, config.row_num);
                if i == 0 || col == config.col_num {
                    col = 0;
                    i = 0;
                }
                print_top = (config.top_margin as f32
                    + col as f32 * (config.paper_height + config.col_margin as f32))
                    * POINTS_PER_MM;
                i = i.wrapping_add(1);
            }
            continue;
        }
        if current_page == last_table_page {
            let table_y = init_table_y + table_header_h + table_detail_h;
            if model_y > table_y {
                model_y = model_y - table_y + table_detail_h * table_index as f32;
            }
            if model_y + model_h > config.page_height {
                init_table_y = model_y;
                current_page = current_page.wrapping_add(1);
                let mut col = java_int_div(i, config.row_num);
                if i == 0 || col == config.col_num {
                    col = 0;
                    i = 0;
                }
                print_top = (config.top_margin as f32
                    + col as f32 * (config.paper_height + config.col_margin as f32))
                    * POINTS_PER_MM;
                i = i.wrapping_add(1);
            }
        }
    }
    current_page
}

/// 解析页面旋转角：`Integer.parseInt(printOrientation)` 失败为 0。
///
/// 形参 `orientation`：打印方向文本。
fn page_rotation(orientation: Option<&str>) -> i32 {
    orientation
        .and_then(|text| text.parse::<i32>().ok())
        .unwrap_or(0)
}

/// 按有效缩放比例做 `BigDecimalUtil.div` 除法（保留 10 位小数、半进位）。
///
/// 形参 `value`：被除数；
/// 形参 `scale`：有效缩放比例。
fn divide_by_scale(value: f32, scale: i32) -> f32 {
    match div(value, scale as f32, DEFAULT_DIV_SCALE) {
        Ok(result) => result,
        Err(error) => {
            warn!("LegacyPdf 缩放除法失败（除数 {scale}）：{error}");
            if scale == 0 {
                0.0
            } else {
                value / scale as f32
            }
        }
    }
}

/// 计算边框线宽（源 `PdfTextRenderer.setLineParameters` 的返回值部分）。
///
/// 形参 `model`：组件模型；
/// 形参 `scale`：有效缩放比例。
fn line_border(model: &PrintModel, scale: i32) -> f32 {
    if !model.border {
        return 0.0;
    }
    divide_by_scale(model.border_width as f32, scale).max(0.2)
}

/// Java 整数除法（`i32::MIN / -1` 回绕为 `i32::MIN`，不 panic）。
///
/// 形参 `left`：被除数；
/// 形参 `right`：除数（分页路径保证非 0）。
fn java_int_div(left: i32, right: i32) -> i32 {
    left.checked_div(right).unwrap_or(i32::MIN)
}

/// Java 整数取余（`i32::MIN % -1` 为 0，不 panic）。
///
/// 形参 `left`：被除数；
/// 形参 `right`：除数（分页路径保证非 0）。
fn java_int_rem(left: i32, right: i32) -> i32 {
    left.checked_rem(right).unwrap_or(0)
}

/// 构建 LegacyPdf 坐标模式的渲染计划（页面骨架 + 组件绘制项）。
///
/// 分页规则见 [`build_legacy_layout`]；每页按 [`emit_legacy_page`] 装配槽位事件与
/// footer 固定叠层的绘制项（`fixed_overlays` 落在第 1 页页末）。
///
/// 形参 `input`：渲染输入（模板、数据与上下文）；
/// 形参 `fonts`：字体注册表（文本排版与条码码文字度量）。
///
/// 返回：坐标模式为 [`CoordinateMode::LegacyPdf`]、页面尺寸为打印属性纸宽高乘毫米系数的
/// 渲染计划。
pub fn build_plan_legacy(
    input: &RenderInput<'_>,
    fonts: &FontRegistry,
) -> Result<RenderPlan, AppError> {
    build_plan_legacy_with_env(input, fonts, &InstructionEnv::default())
}

/// 构建 LegacyPdf 坐标模式的渲染计划（指定指令环境）。
///
/// 分页规则见 [`build_legacy_layout_with_env`]；每页按 [`emit_legacy_page_with_env`]
/// 装配槽位事件与 footer 固定叠层的绘制项（`fixed_overlays` 落在第 1 页页末）。
///
/// 形参 `input`：渲染输入（模板、数据与上下文）；
/// 形参 `fonts`：字体注册表（文本排版与条码码文字度量）；
/// 形参 `env`：指令生成环境（系统参数覆盖与日期内置变量）。
///
/// 返回：坐标模式为 [`CoordinateMode::LegacyPdf`]、页面尺寸为打印属性纸宽高乘毫米系数的
/// 渲染计划。
pub fn build_plan_legacy_with_env(
    input: &RenderInput<'_>,
    fonts: &FontRegistry,
    env: &InstructionEnv,
) -> Result<RenderPlan, AppError> {
    let layout = build_legacy_layout_with_env(input, env);
    let mut pages = Vec::with_capacity(layout.pages.len());
    for page in &layout.pages {
        pages.push(PagePlan {
            items: emit_legacy_page_with_env(input, page, fonts, env)?,
            rotation: layout.rotation,
        });
    }
    Ok(RenderPlan {
        mode: CoordinateMode::LegacyPdf,
        page_width_pt: layout.page_width_pt,
        page_height_pt: layout.page_height_pt,
        pages,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        LegacyComponentLayout, LegacyComponentRole, LegacyEvent, LegacyLayout, LegacySlotLayout,
        LegacyTableRectKind, LegacyTableRectLayout, build_legacy_layout,
        build_legacy_layout_with_env, build_plan_legacy, build_plan_legacy_with_env,
    };
    use crate::fonts::{FontConfig, FontRegistry};
    use crate::render::plan::{CoordinateMode, POINTS_PER_MM, RenderInput};
    use ol_core::print::context::{InstructionEnv, PdfPrintContext};
    use ol_core::print::data::PrintData;
    use ol_core::print::model::{ModelParameter, PrintAttribute, PrintModel, PrintPanel};
    use ol_core::print::plan::BorderType;
    use serde_json::{Value, json};

    /// 四舍五入到 4 位小数（测试比较口径）。
    ///
    /// 形参 `value`：原始单精度值。
    fn round4(value: f32) -> f64 {
        (f64::from(value) * 10_000.0).round() / 10_000.0
    }

    /// 断言两个单精度值在 4 位小数口径下相等。
    ///
    /// 形参 `actual`：实际值；
    /// 形参 `expected`：期望值。
    fn assert4(actual: f32, expected: f32) {
        assert_eq!(
            round4(actual),
            round4(expected),
            "坐标不一致：actual={actual} expected={expected}"
        );
    }

    /// 构造与源 `CreatePdfUtilTest.buildMinimalPanel` 等价的面板：
    /// 标签 100×150mm、A4 纸、边距 10mm、单行单列、缩放 1、方向 "0"。
    fn minimal_panel() -> PrintPanel {
        PrintPanel {
            paper_width: 100.0,
            paper_height: 150.0,
            paper_scale: 1,
            table_head_fix: 0,
            first_page_table_head_hidden: 0,
            table_not_print_height: Some(0),
            model_list: Some(Vec::new()),
            model_parameter_list: Some(Vec::new()),
            print_attribute: Some(PrintAttribute {
                print_paper_width: Some(210.0),
                print_paper_height: Some(297.0),
                print_left_margin: Some(10),
                print_top_margin: Some(10),
                print_paper_col_num: Some(1),
                print_paper_row_num: Some(1),
                print_paper_col_margin: Some(0),
                print_paper_row_margin: Some(0),
                print_orientation: Some("0".to_owned()),
                ..PrintAttribute::default()
            }),
            ..PrintPanel::default()
        }
    }

    /// 构造单 box 组件（10,10,80,50，1px 黑色实线边框）。
    fn box_model() -> PrintModel {
        PrintModel {
            classify: Some("box".to_owned()),
            left: 10,
            top: 10,
            width: 80,
            height: 50,
            border: true,
            border_width: 1,
            border_color: Some("#000000".to_owned()),
            border_line_solid: true,
            ..PrintModel::default()
        }
    }

    /// 构造表格组件（默认 10,10,180,200，表头高 30mm）。
    ///
    /// 形参 `height`：表格高度（mm）；
    /// 形参 `header`：表头高度文本（`preValue`）。
    fn table_model_with(height: i32, header: &str) -> PrintModel {
        PrintModel {
            classify: Some("table".to_owned()),
            left: 10,
            top: 10,
            width: 180,
            height,
            pre_value: Some(header.to_owned()),
            border: true,
            border_width: 1,
            border_color: Some("#000000".to_owned()),
            border_line_solid: true,
            ..PrintModel::default()
        }
    }

    /// 构造默认表格组件（10,10,180,200，表头高 30mm）。
    fn table_model() -> PrintModel {
        table_model_with(200, "30")
    }

    /// 构造 footer 组件（box 分类）。
    ///
    /// 形参 `left`/`top`：组件位置（mm）；
    /// 形参 `is_fix`：固定标识（1=固定）。
    fn footer_model(left: i32, top: i32, is_fix: i32) -> PrintModel {
        PrintModel {
            classify: Some("box".to_owned()),
            left,
            top,
            width: 10,
            height: 10,
            is_fix,
            border: true,
            border_width: 1,
            border_color: Some("#000000".to_owned()),
            border_line_solid: true,
            ..PrintModel::default()
        }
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

    /// 空字体注册表：分页不消费字体。
    fn empty_fonts() -> FontRegistry {
        FontRegistry::discover(&FontConfig {
            fonts_dir: std::env::temp_dir().join("ol-print-legacy-plan-no-fonts"),
            fonts_default: String::new(),
            fonts_optional: String::new(),
            use_ttf: true,
            system_font_dirs: Vec::new(),
        })
    }

    /// 构造布局结果。
    ///
    /// 形参 `panel`：模板面板；
    /// 形参 `datas`：打印数据列表。
    fn layout_for(panel: &PrintPanel, datas: &[PrintData]) -> LegacyLayout {
        let ctx = PdfPrintContext::create_default();
        let input = RenderInput {
            panel,
            datas,
            ctx: &ctx,
            page_width_mm: 0.0,
            page_height_mm: 0.0,
        };
        build_legacy_layout(&input)
    }

    /// 从槽位中提取组件事件。
    ///
    /// 形参 `slot`：页槽布局。
    fn components(slot: &LegacySlotLayout) -> Vec<&LegacyComponentLayout> {
        slot.events
            .iter()
            .filter_map(|event| match event {
                LegacyEvent::Component(component) => Some(component),
                LegacyEvent::TableRect(_) => None,
            })
            .collect()
    }

    /// 从槽位中提取表格矩形事件。
    ///
    /// 形参 `slot`：页槽布局。
    fn table_rects(slot: &LegacySlotLayout) -> Vec<&LegacyTableRectLayout> {
        slot.events
            .iter()
            .filter_map(|event| match event {
                LegacyEvent::TableRect(rect) => Some(rect),
                LegacyEvent::Component(_) => None,
            })
            .collect()
    }

    /// 从槽位中提取表格表头矩形事件。
    ///
    /// 形参 `slot`：页槽布局。
    fn header_rects(slot: &LegacySlotLayout) -> Vec<&LegacyTableRectLayout> {
        table_rects(slot)
            .into_iter()
            .filter(|rect| matches!(rect.kind, LegacyTableRectKind::Header))
            .collect()
    }

    /// 从槽位中提取表格详情行矩形事件。
    ///
    /// 形参 `slot`：页槽布局。
    fn row_rects(slot: &LegacySlotLayout) -> Vec<&LegacyTableRectLayout> {
        table_rects(slot)
            .into_iter()
            .filter(|rect| matches!(rect.kind, LegacyTableRectKind::Row { .. }))
            .collect()
    }

    /// 断言行矩形与期望的行索引、边框策略、上边界一致。
    ///
    /// 形参 `rect`：行矩形；
    /// 形参 `row_index`：期望行索引；
    /// 形参 `border_type`：期望边框策略；
    /// 形参 `y`：期望上边界（pt）。
    fn assert_row(rect: &LegacyTableRectLayout, row_index: usize, border_type: BorderType, y: f32) {
        assert_eq!(
            rect.kind,
            LegacyTableRectKind::Row {
                row_index,
                border_type
            }
        );
        assert4(rect.y, y);
    }

    #[test]
    fn should_build_single_page_plan_for_empty_template_and_data() {
        let panel = minimal_panel();
        let layout = layout_for(&panel, &[]);
        assert4(layout.page_width_pt, 210.0 * POINTS_PER_MM);
        assert4(layout.page_height_pt, 297.0 * POINTS_PER_MM);
        assert_eq!(layout.rotation, 0);
        assert_eq!(layout.pages.len(), 1);
        let slot = &layout.pages[0].slots[0];
        assert_eq!(slot.data_index, 0);
        assert_eq!(slot.current_page, 1);
        assert_eq!(slot.total_page, 1);
        assert4(slot.print_left_pt, 10.0 * POINTS_PER_MM);
        assert4(slot.print_top_pt, 10.0 * POINTS_PER_MM);
        assert!(slot.events.is_empty());

        let fonts = empty_fonts();
        let ctx = PdfPrintContext::create_default();
        let input = RenderInput {
            panel: &panel,
            datas: &[],
            ctx: &ctx,
            page_width_mm: 1.0,
            page_height_mm: 2.0,
        };
        let plan = build_plan_legacy(&input, &fonts).expect("Legacy plan 应成功");
        assert_eq!(plan.mode, CoordinateMode::LegacyPdf);
        assert4(plan.page_width_pt, 210.0 * POINTS_PER_MM);
        assert4(plan.page_height_pt, 297.0 * POINTS_PER_MM);
        assert_eq!(plan.pages.len(), 1);
        assert_eq!(plan.pages[0].rotation, 0);
        assert!(plan.pages[0].items.is_empty());
    }

    #[test]
    fn should_fill_defaults_when_print_attribute_missing() {
        let mut panel = minimal_panel();
        panel.paper_width = 0.0;
        panel.paper_height = 0.0;
        panel.print_attribute = None;
        let layout = layout_for(&panel, &[PrintData::new()]);
        assert4(layout.page_width_pt, 60.0 * POINTS_PER_MM);
        assert4(layout.page_height_pt, 50.0 * POINTS_PER_MM);
        assert_eq!(layout.rotation, 0);
        assert_eq!(layout.pages.len(), 1);
        let slot = &layout.pages[0].slots[0];
        assert4(slot.print_left_pt, 0.0);
        assert4(slot.print_top_pt, 0.0);
        assert!(slot.events.is_empty());
    }

    #[test]
    fn should_place_box_without_millimeter_scaling() {
        let mut panel = minimal_panel();
        panel.model_list = Some(vec![box_model()]);
        let layout = layout_for(&panel, &[PrintData::new()]);
        assert_eq!(layout.pages.len(), 1);
        let slot = &layout.pages[0].slots[0];
        let events = components(slot);
        assert_eq!(events.len(), 1);
        let event = events[0];
        assert_eq!(event.model_index, 0);
        assert_eq!(event.role, LegacyComponentRole::Normal);
        assert_eq!(event.table_row, None);
        assert_eq!(event.data_index, 0);
        assert_eq!(event.total_page, 1);
        assert_eq!(event.current_page, 1);
        assert_eq!(event.table_sort, 1);
        assert4(event.x, 10.0 + 10.0 * POINTS_PER_MM);
        assert4(event.y, 10.0 + 10.0 * POINTS_PER_MM);
        assert4(event.w, 80.0);
        assert4(event.h, 50.0);
    }

    #[test]
    fn should_layout_multi_up_slots_by_row_and_column_margins() {
        let mut panel = minimal_panel();
        panel.paper_width = 40.0;
        panel.paper_height = 30.0;
        panel.model_list = Some(vec![PrintModel {
            classify: Some("box".to_owned()),
            left: 1,
            top: 2,
            width: 3,
            height: 4,
            ..PrintModel::default()
        }]);
        panel.print_attribute = Some(PrintAttribute {
            print_paper_width: Some(84.0),
            print_paper_height: Some(62.0),
            print_left_margin: Some(5),
            print_top_margin: Some(7),
            print_paper_col_num: Some(2),
            print_paper_row_num: Some(2),
            print_paper_col_margin: Some(4),
            print_paper_row_margin: Some(3),
            print_orientation: Some("0".to_owned()),
            ..PrintAttribute::default()
        });
        let datas = vec![PrintData::new(); 4];
        let layout = layout_for(&panel, &datas);
        assert4(layout.page_width_pt, 84.0 * POINTS_PER_MM);
        assert4(layout.page_height_pt, 62.0 * POINTS_PER_MM);
        assert_eq!(layout.pages.len(), 1);
        let slots = &layout.pages[0].slots;
        assert_eq!(slots.len(), 4);
        let expected_slots = [
            (5.0 * POINTS_PER_MM, 7.0 * POINTS_PER_MM),
            (48.0 * POINTS_PER_MM, 7.0 * POINTS_PER_MM),
            (5.0 * POINTS_PER_MM, 41.0 * POINTS_PER_MM),
            (48.0 * POINTS_PER_MM, 41.0 * POINTS_PER_MM),
        ];
        for (index, slot) in slots.iter().enumerate() {
            assert_eq!(slot.data_index, index);
            assert_eq!(slot.current_page, 1);
            assert4(slot.print_left_pt, expected_slots[index].0);
            assert4(slot.print_top_pt, expected_slots[index].1);
            let events = components(slot);
            assert_eq!(events.len(), 1);
            assert4(events[0].x, 1.0 + expected_slots[index].0);
            assert4(events[0].y, 2.0 + expected_slots[index].1);
            assert4(events[0].w, 3.0);
            assert4(events[0].h, 4.0);
        }

        // 缩放 2：组件坐标与尺寸只除以 s，纸偏移不变。
        panel.paper_scale = 2;
        let layout = layout_for(&panel, &datas);
        let events = components(&layout.pages[0].slots[0]);
        assert4(events[0].x, 0.5 + 5.0 * POINTS_PER_MM);
        assert4(events[0].y, 1.0 + 7.0 * POINTS_PER_MM);
        assert4(events[0].w, 1.5);
        assert4(events[0].h, 2.0);
    }

    #[test]
    fn should_paginate_labels_when_data_exceeds_page_capacity() {
        let mut panel = minimal_panel();
        if let Some(attribute) = panel.print_attribute.as_mut() {
            attribute.print_paper_row_num = Some(2);
            attribute.print_paper_col_num = Some(2);
        }
        let datas = vec![PrintData::new(); 5];
        let layout = layout_for(&panel, &datas);
        assert_eq!(layout.pages.len(), 2, "5 条数据按 2×2 应分 2 页");
        assert_eq!(layout.pages[0].slots.len(), 4);
        assert_eq!(layout.pages[1].slots.len(), 1);
        let expected = [
            (10.0 * POINTS_PER_MM, 10.0 * POINTS_PER_MM),
            (110.0 * POINTS_PER_MM, 10.0 * POINTS_PER_MM),
            (10.0 * POINTS_PER_MM, 160.0 * POINTS_PER_MM),
            (110.0 * POINTS_PER_MM, 160.0 * POINTS_PER_MM),
        ];
        for (index, slot) in layout.pages[0].slots.iter().enumerate() {
            assert4(slot.print_left_pt, expected[index].0);
            assert4(slot.print_top_pt, expected[index].1);
            assert_eq!(slot.data_index, index);
        }
        let last = &layout.pages[1].slots[0];
        assert_eq!(last.data_index, 4);
        assert4(last.print_left_pt, 10.0 * POINTS_PER_MM);
        assert4(last.print_top_pt, 10.0 * POINTS_PER_MM);
    }

    #[test]
    fn should_paginate_table_rows_at_panel_bottom() {
        let mut panel = minimal_panel();
        panel.model_list = Some(vec![table_model()]);
        let datas = vec![table_data(5)];
        let layout = layout_for(&panel, &datas);
        assert_eq!(layout.pages.len(), 3, "5 行表格应按面板底部切 3 页");
        for page in &layout.pages {
            assert_eq!(page.slots.len(), 1);
        }
        let top = 10.0 + 10.0 * POINTS_PER_MM;
        let page1 = &layout.pages[0].slots[0];
        let headers = header_rects(page1);
        assert_eq!(headers.len(), 1);
        assert4(headers[0].x, top);
        assert4(headers[0].y, top);
        assert4(headers[0].w, 180.0);
        assert4(headers[0].h, 30.0);
        let rows = row_rects(page1);
        assert_eq!(rows.len(), 2);
        assert_row(rows[0], 0, BorderType::FourLine, top + 30.0);
        assert_row(rows[1], 1, BorderType::ThreeLine, top + 30.0 + 170.0);
        assert4(rows[0].h, 170.0);
        let page2 = &layout.pages[1].slots[0];
        assert_eq!(page2.current_page, 2);
        assert!(header_rects(page2).is_empty(), "默认不重复绘制表头");
        let rows = row_rects(page2);
        assert_eq!(rows.len(), 2);
        assert_row(rows[0], 2, BorderType::FourLine, 10.0 * POINTS_PER_MM);
        assert_row(
            rows[1],
            3,
            BorderType::ThreeLine,
            10.0 * POINTS_PER_MM + 170.0,
        );
        let page3 = &layout.pages[2].slots[0];
        assert_eq!(page3.current_page, 3);
        let rows = row_rects(page3);
        assert_eq!(rows.len(), 1);
        assert_row(rows[0], 4, BorderType::FourLine, 10.0 * POINTS_PER_MM);
    }

    #[test]
    fn should_repeat_table_header_on_continuation_pages_when_fixed() {
        let mut panel = minimal_panel();
        panel.table_head_fix = 1;
        panel.model_list = Some(vec![table_model()]);
        let layout = layout_for(&panel, &[table_data(5)]);
        assert_eq!(layout.pages.len(), 3);
        for page in &layout.pages[1..] {
            let slot = &page.slots[0];
            let headers = header_rects(slot);
            assert_eq!(headers.len(), 1, "表头固定时续页应重绘表头");
            assert4(headers[0].y, 10.0 + 10.0 * POINTS_PER_MM);
            let rows = row_rects(slot);
            assert4(rows[0].y, 10.0 + 10.0 * POINTS_PER_MM + 30.0);
        }
    }

    #[test]
    fn should_hide_first_page_table_header_and_draw_component_on_continuation() {
        let mut panel = minimal_panel();
        panel.first_page_table_head_hidden = 1;
        let mut header_model = PrintModel {
            classify: Some("varText".to_owned()),
            left: 12,
            top: 12,
            width: 20,
            height: 8,
            z_index: 5,
            ..PrintModel::default()
        };
        header_model.code_text = Some("$P{col1}".to_owned());
        panel.model_list = Some(vec![table_model(), header_model]);
        let layout = layout_for(&panel, &[table_data(5)]);
        assert_eq!(layout.pages.len(), 3);
        let page1 = &layout.pages[0].slots[0];
        assert!(header_rects(page1).is_empty(), "首页表头矩形应隐藏");
        assert!(
            components(page1)
                .iter()
                .all(|event| event.role != LegacyComponentRole::TableHeader),
            "首页表头组件应隐藏"
        );
        let rows = row_rects(page1);
        assert_eq!(rows.len(), 2);
        assert_row(
            rows[0],
            0,
            BorderType::NoBottom,
            10.0 + 10.0 * POINTS_PER_MM,
        );
        assert_row(
            rows[1],
            1,
            BorderType::ThreeLine,
            10.0 + 10.0 * POINTS_PER_MM + 170.0,
        );

        let page2 = &layout.pages[1].slots[0];
        let headers = header_rects(page2);
        assert_eq!(headers.len(), 1);
        assert4(headers[0].y, 10.0 * POINTS_PER_MM);
        let header_components: Vec<&LegacyComponentLayout> = components(page2)
            .into_iter()
            .filter(|event| event.role == LegacyComponentRole::TableHeader)
            .collect();
        assert_eq!(header_components.len(), 1);
        let event = header_components[0];
        assert_eq!(event.model_index, 1);
        assert_eq!(event.table_row, Some(2));
        assert4(event.x, 12.0 + 10.0 * POINTS_PER_MM);
        assert4(event.y, 10.0 * POINTS_PER_MM + 2.0);
        let rows = row_rects(page2);
        assert_row(
            rows[0],
            2,
            BorderType::NoBottom,
            10.0 * POINTS_PER_MM + 30.0,
        );
        let page3 = &layout.pages[2].slots[0];
        let header_components: Vec<&LegacyComponentLayout> = components(page3)
            .into_iter()
            .filter(|event| event.role == LegacyComponentRole::TableHeader)
            .collect();
        assert_eq!(header_components.len(), 1);
        assert_eq!(header_components[0].table_row, Some(4));
    }

    #[test]
    fn should_keep_fixed_table_header_component_on_first_page_when_hidden() {
        let mut panel = minimal_panel();
        panel.first_page_table_head_hidden = 1;
        let header_model = PrintModel {
            classify: Some("varText".to_owned()),
            left: 12,
            top: 12,
            width: 20,
            height: 8,
            z_index: 5,
            is_fix: 1,
            ..PrintModel::default()
        };
        panel.model_list = Some(vec![table_model(), header_model]);
        let layout = layout_for(&panel, &[table_data(5)]);
        let page1_components = components(&layout.pages[0].slots[0]);
        let normal: Vec<&LegacyComponentLayout> = page1_components
            .into_iter()
            .filter(|event| event.model_index == 1)
            .collect();
        assert_eq!(normal.len(), 1, "固定表头组件在首页不应被隐藏");
        assert_eq!(normal[0].role, LegacyComponentRole::Normal);
    }

    #[test]
    fn should_reuse_next_slot_when_table_overflows() {
        let mut panel = minimal_panel();
        panel.paper_width = 50.0;
        panel.paper_height = 30.0;
        panel.print_attribute = Some(PrintAttribute {
            print_paper_width: Some(105.0),
            print_paper_height: Some(30.0),
            print_left_margin: Some(0),
            print_top_margin: Some(0),
            print_paper_col_num: Some(1),
            print_paper_row_num: Some(2),
            print_paper_col_margin: Some(0),
            print_paper_row_margin: Some(0),
            print_orientation: Some("0".to_owned()),
            ..PrintAttribute::default()
        });
        panel.model_list = Some(vec![PrintModel {
            classify: Some("table".to_owned()),
            left: 5,
            top: 10,
            width: 40,
            height: 30,
            pre_value: Some("5".to_owned()),
            ..PrintModel::default()
        }]);
        let layout = layout_for(&panel, &[table_data(3)]);
        assert_eq!(layout.pages.len(), 1, "溢出应复用同一物理页的下一槽位");
        let slots = &layout.pages[0].slots;
        assert_eq!(slots.len(), 2);
        assert_eq!(slots[0].current_page, 1);
        assert4(slots[0].print_left_pt, 0.0);
        let rects = table_rects(&slots[0]);
        assert_eq!(rects.len(), 3);
        assert!(matches!(rects[0].kind, LegacyTableRectKind::Header));
        assert4(rects[0].x, 5.0);
        assert4(rects[0].y, 10.0);
        assert_row(rects[1], 0, BorderType::FourLine, 15.0);
        assert_row(rects[2], 1, BorderType::ThreeLine, 40.0);
        assert_eq!(slots[1].current_page, 2);
        assert4(slots[1].print_left_pt, 50.0 * POINTS_PER_MM);
        assert4(slots[1].print_top_pt, 0.0);
        let rects = table_rects(&slots[1]);
        assert_eq!(rects.len(), 1);
        assert_row(rects[0], 2, BorderType::FourLine, 0.0);
        assert4(rects[0].x, 5.0 + 50.0 * POINTS_PER_MM);

        // 单行单列时溢出另起物理页。
        if let Some(attribute) = panel.print_attribute.as_mut() {
            attribute.print_paper_row_num = Some(1);
            attribute.print_paper_width = Some(55.0);
        }
        let layout = layout_for(&panel, &[table_data(3)]);
        assert_eq!(layout.pages.len(), 2);
        let slot = &layout.pages[1].slots[0];
        assert4(slot.print_left_pt, 0.0);
        assert4(slot.print_top_pt, 0.0);
        let rects = table_rects(slot);
        assert_row(rects[0], 2, BorderType::FourLine, 0.0);
        assert4(rects[0].x, 5.0);
    }

    #[test]
    fn should_reuse_next_row_slot_when_table_overflows_vertically() {
        let mut panel = minimal_panel();
        panel.paper_width = 50.0;
        panel.paper_height = 30.0;
        panel.print_attribute = Some(PrintAttribute {
            print_paper_width: Some(50.0),
            print_paper_height: Some(65.0),
            print_left_margin: Some(0),
            print_top_margin: Some(0),
            print_paper_col_num: Some(2),
            print_paper_row_num: Some(1),
            print_paper_col_margin: Some(5),
            print_paper_row_margin: Some(0),
            print_orientation: Some("0".to_owned()),
            ..PrintAttribute::default()
        });
        panel.model_list = Some(vec![PrintModel {
            classify: Some("table".to_owned()),
            left: 5,
            top: 10,
            width: 40,
            height: 30,
            pre_value: Some("5".to_owned()),
            ..PrintModel::default()
        }]);
        let layout = layout_for(&panel, &[table_data(3)]);
        assert_eq!(layout.pages.len(), 1, "纵向槽位复用不新建物理页");
        let slots = &layout.pages[0].slots;
        assert_eq!(slots.len(), 2);
        assert4(slots[0].print_top_pt, 0.0);
        let rects = table_rects(&slots[0]);
        assert_eq!(rects.len(), 3);
        assert_row(rects[1], 0, BorderType::FourLine, 15.0);
        assert_row(rects[2], 1, BorderType::ThreeLine, 40.0);
        assert_eq!(slots[1].current_page, 2);
        assert4(slots[1].print_left_pt, 0.0);
        assert4(slots[1].print_top_pt, 35.0 * POINTS_PER_MM);
        let rects = table_rects(&slots[1]);
        assert_eq!(rects.len(), 1);
        assert_row(rects[0], 2, BorderType::FourLine, 35.0 * POINTS_PER_MM);
        assert4(rects[0].x, 5.0);
    }

    #[test]
    fn should_paginate_footer_when_component_exceeds_panel() {
        let mut panel = minimal_panel();
        panel.model_list = Some(vec![table_model(), footer_model(20, 400, 0)]);
        let layout = layout_for(&panel, &[table_data(1)]);
        assert_eq!(layout.pages.len(), 2);
        let page1 = &layout.pages[0].slots[0];
        assert_eq!(components(page1).len(), 0);
        assert_eq!(header_rects(page1).len(), 1);
        assert_eq!(row_rects(page1).len(), 1);
        let page2 = &layout.pages[1].slots[0];
        assert_eq!(page2.current_page, 2);
        assert4(page2.print_left_pt, 10.0 * POINTS_PER_MM);
        assert4(page2.print_top_pt, 10.0 * POINTS_PER_MM);
        let events = components(page2);
        assert_eq!(events.len(), 1);
        let event = events[0];
        assert_eq!(event.model_index, 1);
        assert_eq!(event.role, LegacyComponentRole::Normal);
        assert_eq!(event.current_page, 2);
        assert_eq!(event.table_sort, 2);
        assert4(event.x, 20.0 + 10.0 * POINTS_PER_MM);
        assert4(event.y, 10.0 * POINTS_PER_MM);
        assert4(event.w, 10.0);
        assert4(event.h, 10.0);
    }

    #[test]
    fn should_keep_fixed_footer_on_first_page_and_move_normal_footer() {
        let mut fixed_panel = minimal_panel();
        fixed_panel.model_list = Some(vec![table_model(), footer_model(5, 400, 1)]);
        let layout = layout_for(&fixed_panel, &[table_data(1)]);
        assert_eq!(layout.pages.len(), 1, "固定 footer 不触发分页");
        assert_eq!(layout.pages[0].fixed_overlays.len(), 1);
        let overlay = &layout.pages[0].fixed_overlays[0];
        assert_eq!(overlay.model_index, 1);
        assert_eq!(overlay.data_index, 0);
        assert_eq!(overlay.total_page, 1);
        assert_eq!(overlay.current_page, 1);
        assert_eq!(overlay.table_sort, 2);
        assert4(overlay.x, 5.0 + 10.0 * POINTS_PER_MM);
        assert4(overlay.y, 400.0 + 10.0 * POINTS_PER_MM);
        assert_eq!(components(&layout.pages[0].slots[0]).len(), 0);

        let mut normal_panel = minimal_panel();
        normal_panel.model_list = Some(vec![table_model(), footer_model(5, 400, 0)]);
        let layout = layout_for(&normal_panel, &[table_data(1)]);
        assert_eq!(layout.pages.len(), 2);
        let page2 = &layout.pages[1].slots[0];
        let events = components(page2);
        assert_eq!(events.len(), 1);
        // 表格 X 范围外的普通 footer 使用常规 Y（top/s + printTop），不落到槽位顶部。
        assert4(events[0].x, 5.0 + 10.0 * POINTS_PER_MM);
        assert4(events[0].y, 400.0 + 10.0 * POINTS_PER_MM);
    }

    #[test]
    fn should_reuse_slot_when_footer_breaks_in_multi_up_page() {
        let mut panel = minimal_panel();
        // 标签宽 50mm：下一槽位左偏移 60mm，footer 仍在表格 X 范围内（直接按槽位顶部定位）。
        panel.paper_width = 50.0;
        if let Some(attribute) = panel.print_attribute.as_mut() {
            attribute.print_paper_row_num = Some(2);
        }
        panel.model_list = Some(vec![table_model(), footer_model(20, 400, 0)]);
        let layout = layout_for(&panel, &[table_data(1)]);
        assert_eq!(layout.pages.len(), 1, "footer 分页应复用同页下一槽位");
        let slots = &layout.pages[0].slots;
        assert_eq!(slots.len(), 2);
        assert4(slots[1].print_left_pt, 60.0 * POINTS_PER_MM);
        assert4(slots[1].print_top_pt, 10.0 * POINTS_PER_MM);
        let events = components(&slots[1]);
        assert_eq!(events.len(), 1);
        assert4(events[0].x, 20.0 + 60.0 * POINTS_PER_MM);
        assert4(events[0].y, 10.0 * POINTS_PER_MM);
    }

    #[test]
    fn should_keep_table_not_print_height_in_millimeters() {
        // 源把 tableNotPrintHeight 只除以缩放比例、不乘毫米系数；本用例按 pt 边界锁定该语义：
        // 10 行、表头 10、行高 40 时，第 10 行（索引 9）因 20pt 不打印高度触发分页，
        // 首页保留 9 行；若误乘 K（约 56.7pt）会在索引 8 提前分页。
        let mut panel = minimal_panel();
        panel.table_not_print_height = Some(20);
        panel.model_list = Some(vec![table_model_with(50, "10")]);
        let layout = layout_for(&panel, &[table_data(10)]);
        assert_eq!(layout.pages.len(), 2);
        assert_eq!(row_rects(&layout.pages[0].slots[0]).len(), 9);
        assert_eq!(row_rects(&layout.pages[1].slots[0]).len(), 1);
        let rows = row_rects(&layout.pages[1].slots[0]);
        assert_row(rows[0], 9, BorderType::FourLine, 10.0 * POINTS_PER_MM);
    }

    #[test]
    fn should_apply_orientation_rotation_to_every_page() {
        for (orientation, expected) in [
            ("0", 0),
            ("90", 90),
            ("180", 180),
            ("270", 270),
            // 源直接 setRotation(parseInt(...))，非 90 倍数也原样透传。
            ("360", 360),
            ("+180", 180),
            ("abc", 0),
            (" 90", 0),
            ("", 0),
        ] {
            let mut panel = minimal_panel();
            if let Some(attribute) = panel.print_attribute.as_mut() {
                attribute.print_orientation = Some(orientation.to_owned());
            }
            let layout = layout_for(&panel, &[PrintData::new()]);
            assert_eq!(layout.rotation, expected, "方向 {orientation:?}");
            let fonts = empty_fonts();
            let ctx = PdfPrintContext::create_default();
            let input = RenderInput {
                panel: &panel,
                datas: &[PrintData::new()],
                ctx: &ctx,
                page_width_mm: 0.0,
                page_height_mm: 0.0,
            };
            let plan = build_plan_legacy(&input, &fonts).expect("Legacy plan 应成功");
            assert!(
                plan.pages.iter().all(|page| page.rotation == expected),
                "方向 {orientation:?} 的页面旋转应一致"
            );
        }
    }

    #[test]
    fn should_precompute_total_page_when_parameter_requests() {
        let mut panel = minimal_panel();
        panel.model_list = Some(vec![table_model()]);
        panel.model_parameter_list = Some(vec![ModelParameter {
            id: Some("totalPage".to_owned()),
            layer: Some(vec!["1".to_owned()]),
            ..ModelParameter::default()
        }]);
        let layout = layout_for(&panel, &[table_data(5)]);
        assert_eq!(layout.pages.len(), 3);
        assert!(
            layout
                .pages
                .iter()
                .flat_map(|page| &page.slots)
                .all(|slot| slot.total_page == 3),
            "5 行表格应预计算总页数 3"
        );

        if let Some(parameters) = panel.model_parameter_list.as_mut() {
            parameters[0].id = Some("Page X of Y".to_owned());
        }
        let layout = layout_for(&panel, &[table_data(5)]);
        assert!(
            layout
                .pages
                .iter()
                .flat_map(|page| &page.slots)
                .all(|slot| slot.total_page == 3)
        );

        // layer 缺失/空列表或参数列表缺失时不触发预计算（源此处会抛 NPE）。
        if let Some(parameters) = panel.model_parameter_list.as_mut() {
            parameters[0].layer = None;
        }
        let layout = layout_for(&panel, &[table_data(5)]);
        assert!(
            layout
                .pages
                .iter()
                .flat_map(|page| &page.slots)
                .all(|slot| slot.total_page == 1)
        );
        panel.model_parameter_list = None;
        let layout = layout_for(&panel, &[table_data(5)]);
        assert!(
            layout
                .pages
                .iter()
                .flat_map(|page| &page.slots)
                .all(|slot| slot.total_page == 1)
        );
    }

    #[test]
    fn should_treat_zero_row_num_as_single_row() {
        let mut panel = minimal_panel();
        if let Some(attribute) = panel.print_attribute.as_mut() {
            attribute.print_paper_row_num = Some(0);
        }
        let datas = vec![PrintData::new(), PrintData::new()];
        let layout = layout_for(&panel, &datas);
        assert_eq!(
            layout.pages.len(),
            2,
            "行数 0 按 1 行兜底，每个标签独占一页"
        );
        assert!(layout.pages.iter().all(|page| page.slots.len() == 1));
    }

    #[test]
    fn should_skip_components_and_table_when_need_print_not_y() {
        let mut skipped_box = box_model();
        skipped_box.need_print = Some("N".to_owned());
        let mut skipped_table = table_model();
        skipped_table.need_print = Some("N".to_owned());
        let mut panel = minimal_panel();
        panel.model_list = Some(vec![skipped_box, skipped_table]);
        let layout = layout_for(&panel, &[table_data(3)]);
        assert_eq!(layout.pages.len(), 1);
        let slot = &layout.pages[0].slots[0];
        assert!(slot.events.is_empty(), "needPrint=N 的组件与表格均不绘制");
        assert_eq!(slot.total_page, 1);
    }

    #[test]
    fn should_use_literal_one_table_sort_for_label_start_sys_components() {
        // 源在标签起点以字面量 1 绘制 sys 组件（随后表格状态也重置为 1）。
        let fixed = PrintModel {
            classify: Some("box".to_owned()),
            left: 0,
            top: 0,
            width: 10,
            height: 10,
            is_fix: 1,
            ..PrintModel::default()
        };
        let mut panel = minimal_panel();
        panel.model_list = Some(vec![fixed, table_model_with(50, "10")]);
        let datas = vec![table_data(2), PrintData::new()];
        let layout = layout_for(&panel, &datas);
        assert_eq!(layout.pages.len(), 2);
        let first_sys = components(&layout.pages[0].slots[0])
            .into_iter()
            .find(|event| event.role == LegacyComponentRole::Sys)
            .cloned()
            .expect("首页应有 sys 组件");
        assert_eq!(
            first_sys.table_sort, 1,
            "标签起点的 sys 组件固定使用 tableSort=1"
        );
        let second_sys = components(&layout.pages[1].slots[0])
            .into_iter()
            .find(|event| event.role == LegacyComponentRole::Sys)
            .cloned()
            .expect("第二页应有 sys 组件");
        assert_eq!(
            second_sys.table_sort, 1,
            "第二个标签起点的 sys 组件同样固定使用 tableSort=1"
        );
        // 两个标签的固定 footer 都追加到第 1 页：首个沿用表格 2 行后的 tableSort=3，
        // 第二个在空表格标签绘制时为 1。
        assert_eq!(layout.pages[0].fixed_overlays.len(), 2);
        assert_eq!(layout.pages[0].fixed_overlays[0].table_sort, 3);
        assert_eq!(layout.pages[0].fixed_overlays[1].table_sort, 1);
    }

    #[test]
    fn should_paginate_footer_after_table_pages_and_precompute_total_page() {
        let mut panel = minimal_panel();
        panel.model_list = Some(vec![
            table_model(),
            footer_model(20, 400, 0),
            footer_model(20, 900, 0),
            footer_model(20, 1000, 0),
        ]);
        panel.model_parameter_list = Some(vec![ModelParameter {
            id: Some("totalPage".to_owned()),
            layer: Some(vec!["1".to_owned()]),
            ..ModelParameter::default()
        }]);
        let layout = layout_for(&panel, &[table_data(5)]);
        assert_eq!(layout.pages.len(), 4, "表格 3 页后 footer 再溢出 1 页");
        assert!(
            layout
                .pages
                .iter()
                .flat_map(|page| &page.slots)
                .all(|slot| slot.total_page == 4),
            "总页数预计算应包含 footer 分页"
        );
        // 第三页（表格最后一段）绘制首个 footer：按行数修正到表格下一行位置。
        let page3 = &layout.pages[2].slots[0];
        let footer_events: Vec<&LegacyComponentLayout> = components(page3)
            .into_iter()
            .filter(|event| event.model_index == 1)
            .collect();
        assert_eq!(footer_events.len(), 1);
        assert4(footer_events[0].y, 388.3465);
        assert_eq!(footer_events[0].current_page, 3);
        assert_eq!(footer_events[0].table_sort, 6);
        // 第四页：第二个 footer 触发分页，第三个 footer 走 currentPage > lastTablePage 分支。
        let page4 = &layout.pages[3].slots[0];
        assert_eq!(page4.current_page, 4);
        let footer_events: Vec<&LegacyComponentLayout> = components(page4)
            .into_iter()
            .filter(|event| event.model_index >= 2)
            .collect();
        assert_eq!(footer_events.len(), 2);
        assert_eq!(footer_events[0].model_index, 2);
        assert4(footer_events[0].x, 20.0 + 10.0 * POINTS_PER_MM);
        assert4(footer_events[0].y, 10.0 * POINTS_PER_MM);
        assert_eq!(footer_events[0].current_page, 4);
        assert_eq!(footer_events[0].table_sort, 6);
        assert_eq!(footer_events[1].model_index, 3);
        assert4(footer_events[1].y, 140.0);
    }

    #[test]
    fn should_precompute_two_pages_when_footer_breaks_without_table_pagination() {
        let mut panel = minimal_panel();
        panel.model_list = Some(vec![table_model(), footer_model(20, 400, 0)]);
        panel.model_parameter_list = Some(vec![ModelParameter {
            id: Some("totalPage".to_owned()),
            layer: Some(vec!["1".to_owned()]),
            ..ModelParameter::default()
        }]);
        let layout = layout_for(&panel, &[table_data(1)]);
        assert_eq!(layout.pages.len(), 2);
        assert!(
            layout
                .pages
                .iter()
                .flat_map(|page| &page.slots)
                .all(|slot| slot.total_page == 2),
            "footer 在第 1 页溢出时总页数应为 2"
        );
    }

    #[test]
    fn should_prefer_fixed_header_over_hidden_on_continuation_pages() {
        let mut panel = minimal_panel();
        panel.table_head_fix = 1;
        panel.first_page_table_head_hidden = 1;
        panel.model_list = Some(vec![
            table_model(),
            PrintModel {
                classify: Some("varText".to_owned()),
                left: 12,
                top: 12,
                width: 20,
                height: 8,
                z_index: 5,
                code_text: Some("$P{col1}".to_owned()),
                ..PrintModel::default()
            },
        ]);
        let layout = layout_for(&panel, &[table_data(5)]);
        let page1 = &layout.pages[0].slots[0];
        assert!(header_rects(page1).is_empty(), "首页隐藏仍生效");
        assert!(
            components(page1)
                .iter()
                .all(|event| event.role != LegacyComponentRole::TableHeader)
        );
        let page2 = &layout.pages[1].slots[0];
        let headers = header_rects(page2);
        assert_eq!(headers.len(), 1);
        assert4(headers[0].y, 10.0 + 10.0 * POINTS_PER_MM);
        let header_components: Vec<&LegacyComponentLayout> = components(page2)
            .into_iter()
            .filter(|event| event.role == LegacyComponentRole::TableHeader)
            .collect();
        assert_eq!(header_components.len(), 1);
        assert4(header_components[0].y, 10.0 + 10.0 * POINTS_PER_MM + 2.0);
        let rows = row_rects(page2);
        assert4(rows[0].y, 10.0 + 10.0 * POINTS_PER_MM + 30.0);
    }

    #[test]
    fn should_clamp_table_width_to_page_width() {
        let mut panel = minimal_panel();
        panel.model_list = Some(vec![PrintModel {
            classify: Some("table".to_owned()),
            left: 10,
            top: 10,
            width: 600,
            height: 200,
            pre_value: Some("30".to_owned()),
            border: true,
            border_width: 1,
            border_color: Some("#000000".to_owned()),
            border_line_solid: true,
            ..PrintModel::default()
        }]);
        let layout = layout_for(&panel, &[table_data(1)]);
        let slot = &layout.pages[0].slots[0];
        let expected_width = 210.0 * POINTS_PER_MM - 1.0;
        let rects = table_rects(slot);
        assert_eq!(rects.len(), 2);
        assert4(rects[0].w, expected_width);
        assert4(rects[1].w, expected_width);
        assert4(rects[0].x, 10.0 + 10.0 * POINTS_PER_MM);
    }

    #[test]
    fn should_apply_scale_to_table_geometry() {
        let mut panel = minimal_panel();
        panel.paper_scale = 2;
        panel.model_list = Some(vec![PrintModel {
            classify: Some("table".to_owned()),
            left: 10,
            top: 10,
            width: 80,
            height: 50,
            pre_value: Some("10".to_owned()),
            border: true,
            border_width: 1,
            border_color: Some("#000000".to_owned()),
            border_line_solid: true,
            ..PrintModel::default()
        }]);
        let layout = layout_for(&panel, &[table_data(2)]);
        assert_eq!(layout.pages.len(), 1);
        let slot = &layout.pages[0].slots[0];
        let rects = table_rects(slot);
        assert_eq!(rects.len(), 3);
        let x = 5.0 + 10.0 * POINTS_PER_MM;
        assert4(rects[0].x, x);
        assert4(rects[0].y, x);
        assert4(rects[0].w, 40.0);
        assert4(rects[0].h, 5.0);
        assert_row(rects[1], 0, BorderType::FourLine, x + 5.0);
        assert4(rects[1].h, 20.0);
        assert_row(rects[2], 1, BorderType::ThreeLine, x + 25.0);
    }

    #[test]
    fn should_be_deterministic_for_same_input() {
        let mut panel = minimal_panel();
        panel.model_list = Some(vec![table_model(), footer_model(20, 400, 0)]);
        let datas = vec![table_data(5)];
        let first = layout_for(&panel, &datas);
        let second = layout_for(&panel, &datas);
        assert_eq!(first, second);
    }

    /// 收集布局中全部组件事件的角色。
    ///
    /// 形参 `layout`：LegacyPdf 布局计划。
    fn roles(layout: &LegacyLayout) -> Vec<LegacyComponentRole> {
        layout
            .pages
            .iter()
            .flat_map(|page| &page.slots)
            .flat_map(|slot| &slot.events)
            .filter_map(|event| match event {
                LegacyEvent::Component(component) => Some(component.role),
                LegacyEvent::TableRect(_) => None,
            })
            .collect()
    }

    #[test]
    fn should_classify_sys_var_text_only_with_non_empty_sys_params() {
        // 源 `getModelListMap` 仅在系统参数覆盖命中非空值时才把 `$P{}` 变量文本归入系统组件；
        // 普通打印（空覆盖）保持普通 header 组件。
        let mut panel = minimal_panel();
        panel.model_list = Some(vec![PrintModel {
            classify: Some("varText".to_owned()),
            code_text: Some("$P{currentPage}".to_owned()),
            left: 10,
            top: 10,
            width: 20,
            height: 10,
            ..PrintModel::default()
        }]);
        let ctx = PdfPrintContext::create_default();
        let input = RenderInput {
            panel: &panel,
            datas: &[],
            ctx: &ctx,
            page_width_mm: 210.0,
            page_height_mm: 297.0,
        };
        let default_layout = build_legacy_layout(&input);
        assert!(
            roles(&default_layout)
                .iter()
                .all(|role| *role != LegacyComponentRole::Sys),
            "空系统参数覆盖不得把变量文本归入系统组件"
        );

        // 空白值按源 `StringUtils.isEmpty` 视为未命中。
        let mut blank = InstructionEnv::default();
        blank
            .sys_params
            .insert("currentPage".to_owned(), String::new());
        let blank_layout = build_legacy_layout_with_env(&input, &blank);
        assert!(
            roles(&blank_layout)
                .iter()
                .all(|role| *role != LegacyComponentRole::Sys)
        );

        let mut env = InstructionEnv::default();
        env.sys_params
            .insert("currentPage".to_owned(), "1".to_owned());
        let layout = build_legacy_layout_with_env(&input, &env);
        assert!(
            roles(&layout).contains(&LegacyComponentRole::Sys),
            "预览注入 currentPage 后变量文本应归入系统组件"
        );

        // 计划环境同样可传入并生成完整 plan（预览入口使用该分支）。
        let plan = build_plan_legacy_with_env(&input, &empty_fonts(), &env).expect("计划应成功");
        assert_eq!(plan.pages.len(), 1);
    }
}
