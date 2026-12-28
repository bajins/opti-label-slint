//! 组件绘制项与数据绑定：把两种坐标模式的分页结果转换为后端无关的 [`DrawItem`]。
//!
//! 核心逻辑：Graphics 模式按源 `PrintPanelGraphicsRenderer` 的绘制顺序装配——每个标签分段
//! 先绘非表格组件，再绘表格段（表头矩形/表头组件、逐行边框与详情组件）；LegacyPdf 模式按
//! [`LegacyPageLayout`] 的槽位/事件顺序装配（系统变量、header、表格矩形/单元格、footer 固定
//! 叠层）。数据绑定复用 `ol_core::print::data`：`$P{}`/`$T{}` 替换、`text` 前缀截断与实体清理；
//! LegacyPdf 的动态类型（`barcode/qrcode/varText/dynImage`）追加 `JsExpressionEvaluator`
//! 等价实现，Graphics 按规格不调用 JS。图片/条码解码失败只告警并跳过，不中断整份模板。
//!
//! 设计意图：绘制项坐标统一为「左上原点、pt」；Graphics 保留毫米×系数的浮点坐标（DPI 缩放
//! 由光栅后端施加），LegacyPdf 保留源「组件坐标只除缩放、纸偏移已乘系数」的语义。`needPrint`
//! 非 Y 的组件在绘制入口整组跳过（含背景与边框）；表格 needPrint 非 Y 时整段跳过。颜色、线宽、
//! 虚线与几何按源 `CreatePdfUtil.drawModelToPdf`/`PdfBoxUtil` 的绘制语义生成，
//! Graphics 与 LegacyPdf 共用同一几何以保持「预览所见 = 打印所得」。

use ol_core::error::AppError;
use ol_core::javacompat::floatdec;
use ol_core::javacompat::floatdec::DEFAULT_DIV_SCALE;
use ol_core::print::context::InstructionEnv;
use ol_core::print::data::PrintData;
use ol_core::print::data::is_dynamic_classify;
use ol_core::print::data::prepare_text_for_draw;
use ol_core::print::data::resolve_text;
use ol_core::print::defaults::DEFAULT_PAPER_HEIGHT;
use ol_core::print::defaults::DEFAULT_PAPER_WIDTH;
use ol_core::print::defaults::normalize;
use ol_core::print::model::PrintModel;
use ol_core::print::model::PrintPanel;
use ol_core::print::model::should_skip_print;
use ol_core::print::plan::parse_float_safely;
use ol_core::print::plan::table_rows;
use tracing::warn;

use crate::barcode::BarcodeFormat;
use crate::barcode::RenderedTextSegment;
use crate::barcode::encode_matrix;
use crate::barcode::normalize_rotation as normalize_barcode_rotation;
use crate::barcode::render_barcode;
use crate::barcode::render_matrix_image;
use crate::barcode::resolve_text_font;
use crate::expression::transform_str;
use crate::fonts::FontRegistry;
use crate::render::color::BLACK;
use crate::render::color::color_from_str;
use crate::render::graphics::LabelPlan;
use crate::render::groups::GraphicsGroups;
use crate::render::groups::group_graphics;
use crate::render::image::decode_base64_image;
use crate::render::image::load_static_image;
use crate::render::legacy::LegacyComponentLayout;
use crate::render::legacy::LegacyComponentRole;
use crate::render::legacy::LegacyEvent;
use crate::render::legacy::LegacyPageLayout;
use crate::render::legacy::LegacyTableRectKind;
use crate::render::plan::BorderType;
use crate::render::plan::CoordinateMode;
use crate::render::plan::DrawItem;
use crate::render::plan::POINTS_PER_MM;
use crate::render::plan::PathCommand;
use crate::render::plan::RectPt;
use crate::render::plan::RenderInput;
use crate::render::plan::Rgba;
use crate::render::plan::StrokeStyle;
use crate::render::plan::to_points;
use crate::text::TextAlign;
use crate::text::TextLayout;
use crate::text::TextStyle;
use crate::text::TextVAlign;
use crate::text::layout_text;

/// Graphics 标签绘制模式：物理页序号与计划总页数。
///
/// 源 `PrintPanelGraphicsRenderer.drawPage` 把 `$P{currentPage}` 绑定为当前物理页序号 + 1，
/// `$P{totalPage}` 绑定为渲染计划总页数（不是单个标签的表格分段数）；`LabelPlan` 只描述标签
/// 分段，故由调用方把页上下文一并传入。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LabelEmitMode {
    /// 当前物理页序号（0 基）。
    pub page_index: usize,
    /// 渲染计划总页数。
    pub total_pages: usize,
}

/// 单次绘制项生成的共享上下文（模板、字体、环境、缩放与坐标模式）。
struct ComponentContext<'a> {
    /// 模板面板（提供参数配置与字体/颜色等组件属性）。
    panel: &'a PrintPanel,
    /// 字体注册表（文本排版、条码码文字度量）。
    fonts: &'a FontRegistry,
    /// 指令生成环境（日期内置变量与系统参数覆盖）。
    env: &'a InstructionEnv,
    /// 有效缩放比例（`paperScale == 0` 按 1）。
    scale: i32,
    /// 坐标模式。
    mode: CoordinateMode,
    /// 页面宽度（pt），用于文本字间距缩放。
    page_w_pt: f32,
    /// 页面高度（pt），用于文本字间距缩放。
    page_h_pt: f32,
}

/// 边框参数：描边样式与几何线宽（源 `PdfTextRenderer.setLineParameters` 的返回值部分）。
struct BorderSpec {
    /// 描边样式（颜色、线宽、虚线）。
    stroke: StrokeStyle,
    /// 几何线宽：`border == true` 时为 `max(borderWidth/s, 0.2)`，否则 0（圆/椭圆半径与箭头
    /// 三角尺寸按源使用该值）。
    geometry: f32,
}

/// 组件数据绑定上下文（$P/$T 数据、页码/表格序号与 LegacyPdf JS 开关）。
struct Binding<'a> {
    /// `$P{}` 绑定数据行（不含 `printTableDatas`）。
    data: Option<&'a PrintData>,
    /// 是否表格上下文：`$T{}` 绑定；LegacyPdf 绘制阶段对 `text` 做前缀截断与实体清理。
    is_table: bool,
    /// 当前表格行（表头/详情组件）。
    table_row: Option<&'a PrintData>,
    /// 表格排序号。
    table_sort: i32,
    /// 当前页（1 基）。
    current_page: i32,
    /// 总页数。
    total_page: i32,
    /// 是否应用 LegacyPdf 动态类型的 JS 表达式求值（源系统变量组件不调用）。
    apply_js: bool,
}

/// 生成 Graphics 标签分段的绘制项。
///
/// 形参 `input`：渲染输入（模板、数据、上下文与页面尺寸）；
/// 形参 `label`：Graphics 分页段；
/// 形参 `mode`：物理页上下文（$P 页码绑定口径）；
/// 形参 `fonts`：字体注册表。
///
/// 返回按源绘制顺序排列的绘制项；组件数据绑定失败/条码编码失败/图片解码失败只告警跳过。
pub fn emit_label(
    input: &RenderInput<'_>,
    label: &LabelPlan,
    mode: LabelEmitMode,
    fonts: &FontRegistry,
) -> Result<Vec<DrawItem>, AppError> {
    emit_label_with_env(input, label, mode, fonts, &InstructionEnv::default())
}

/// 生成 Graphics 标签分段的绘制项（指定指令环境）。
///
/// 形参 `input`：渲染输入（模板、数据、上下文与页面尺寸）；
/// 形参 `label`：Graphics 分页段；
/// 形参 `mode`：物理页上下文（$P 页码绑定口径）；
/// 形参 `fonts`：字体注册表；
/// 形参 `env`：指令生成环境（日期内置变量与系统参数覆盖，预览注入固定系统参数时使用）。
///
/// 返回按源绘制顺序排列的绘制项；组件数据绑定失败/条码编码失败/图片解码失败只告警跳过。
pub fn emit_label_with_env(
    input: &RenderInput<'_>,
    label: &LabelPlan,
    mode: LabelEmitMode,
    fonts: &FontRegistry,
    env: &InstructionEnv,
) -> Result<Vec<DrawItem>, AppError> {
    let panel = input.panel;
    let models = panel.model_list.as_deref().unwrap_or(&[]);
    let groups = group_graphics(panel);
    let data = input.datas.get(label.data_index);
    let rows = table_rows(data);
    let plain = plain_data(data);
    let context = ComponentContext {
        panel,
        fonts,
        env,
        scale: panel.effective_scale(),
        mode: CoordinateMode::Graphics,
        page_w_pt: to_points(input.page_width_mm),
        page_h_pt: to_points(input.page_height_mm),
    };
    let current_page = page_number(mode.page_index);
    let total_page = i32::try_from(mode.total_pages).unwrap_or(i32::MAX);
    let mut items = Vec::new();
    if label.draw_non_table {
        // 非表格组件：$P{tableSort} 固定为 1，Graphics 不调用 JS。
        let binding = Binding {
            data: plain.as_ref(),
            is_table: false,
            table_row: None,
            table_sort: 1,
            current_page,
            total_page,
            apply_js: false,
        };
        for &index in &groups.other {
            let Some(model) = models.get(index) else {
                continue;
            };
            let frame = graphics_frame(
                label.print_left_mm,
                label.print_top_mm,
                model,
                context.scale,
            );
            emit_model(&mut items, &context, model, frame, &binding);
        }
    }
    if let Some(table_index) = groups.table
        && let Some(table) = models.get(table_index)
    {
        emit_graphics_table(
            &mut items,
            &context,
            label,
            table,
            &groups,
            models,
            &rows,
            plain.as_ref(),
            current_page,
            total_page,
        );
    }
    Ok(items)
}

/// 生成 LegacyPdf 物理页的绘制项。
///
/// 形参 `input`：渲染输入（模板与数据）；
/// 形参 `page`：LegacyPdf 物理页布局（槽位事件 + footer 固定叠层）；
/// 形参 `fonts`：字体注册表。
///
/// 返回按槽位/事件顺序排列的绘制项，`fixed_overlays` 按记录顺序追加在页末（源第 1 页
/// APPEND 语义）。所有组件坐标沿用布局阶段已换算的左上原点 pt。
pub fn emit_legacy_page(
    input: &RenderInput<'_>,
    page: &LegacyPageLayout,
    fonts: &FontRegistry,
) -> Result<Vec<DrawItem>, AppError> {
    emit_legacy_page_with_env(input, page, fonts, &InstructionEnv::default())
}

/// 生成 LegacyPdf 物理页的绘制项（指定指令环境）。
///
/// 形参 `input`：渲染输入（模板与数据）；
/// 形参 `page`：LegacyPdf 物理页布局（槽位事件 + footer 固定叠层）；
/// 形参 `fonts`：字体注册表；
/// 形参 `env`：指令生成环境（日期内置变量与系统参数覆盖）。
///
/// 返回按槽位/事件顺序排列的绘制项，`fixed_overlays` 按记录顺序追加在页末（源第 1 页
/// APPEND 语义）。所有组件坐标沿用布局阶段已换算的左上原点 pt。
pub fn emit_legacy_page_with_env(
    input: &RenderInput<'_>,
    page: &LegacyPageLayout,
    fonts: &FontRegistry,
    env: &InstructionEnv,
) -> Result<Vec<DrawItem>, AppError> {
    let panel = input.panel;
    let models = panel.model_list.as_deref().unwrap_or(&[]);
    let scale = panel.effective_scale();
    // 页面尺寸与布局阶段一致：取归一化后的打印属性纸宽高 × 毫米系数。
    let attribute = normalize(panel.print_attribute.clone(), Some(panel), None, None);
    let page_w_pt = attribute.print_paper_width.unwrap_or(DEFAULT_PAPER_WIDTH) * POINTS_PER_MM;
    let page_h_pt = attribute.print_paper_height.unwrap_or(DEFAULT_PAPER_HEIGHT) * POINTS_PER_MM;
    let context = ComponentContext {
        panel,
        fonts,
        env,
        scale,
        mode: CoordinateMode::LegacyPdf,
        page_w_pt,
        page_h_pt,
    };
    let mut items = Vec::new();
    for slot in &page.slots {
        let data = input.datas.get(slot.data_index);
        let rows = table_rows(data);
        let plain = plain_data(data);
        // 每个槽位最多为每个表格组件填充一次背景（源 drawTable 每次调用先填表背景）。
        let mut table_backgrounds: Vec<usize> = Vec::new();
        for event in &slot.events {
            match event {
                LegacyEvent::Component(component) => {
                    let Some(model) = models.get(component.model_index) else {
                        continue;
                    };
                    let is_table = matches!(
                        component.role,
                        LegacyComponentRole::TableHeader | LegacyComponentRole::TableCell
                    );
                    // 系统变量组件使用源合成数据 Map（不含数据行），普通组件用当前行数据。
                    let row = if component.role == LegacyComponentRole::Sys {
                        None
                    } else {
                        plain.as_ref()
                    };
                    let table_row = if is_table {
                        component
                            .table_row
                            .and_then(|row_index| rows.get(row_index))
                    } else {
                        None
                    };
                    let binding = Binding {
                        data: row,
                        is_table,
                        table_row,
                        table_sort: component.table_sort,
                        current_page: component.current_page,
                        total_page: component.total_page,
                        // 源 drawSysModelToPdf 只做 $P 替换，不调用 JS 表达式求值。
                        apply_js: component.role != LegacyComponentRole::Sys,
                    };
                    emit_model(
                        &mut items,
                        &context,
                        model,
                        RectPt {
                            x: component.x,
                            y: component.y,
                            w: component.w,
                            h: component.h,
                        },
                        &binding,
                    );
                }
                LegacyEvent::TableRect(rect) => {
                    let Some(table) = models.get(rect.table_model_index) else {
                        continue;
                    };
                    emit_legacy_table_background(
                        &mut items,
                        &context,
                        slot.print_left_pt,
                        slot.print_top_pt,
                        table,
                        rect.table_model_index,
                        &mut table_backgrounds,
                    );
                    let border = border_spec(table, scale);
                    let target = RectPt {
                        x: rect.x,
                        y: rect.y,
                        w: rect.w,
                        h: rect.h,
                    };
                    match rect.kind {
                        // 表头矩形按 Rect + 描边表达（源 PdfBoxUtil.rectangle 四条边）。
                        LegacyTableRectKind::Header => items.push(DrawItem::Rect {
                            rect: target,
                            fill: None,
                            stroke: Some(border.stroke),
                            radius: 0.0,
                        }),
                        LegacyTableRectKind::Row { border_type, .. } => {
                            items.push(DrawItem::TableBorder {
                                rect: target,
                                border_type,
                                stroke: border.stroke,
                            });
                        }
                    }
                }
            }
        }
    }
    // footer 固定组件：源 APPEND 到第 1 页，按记录顺序追加在页末。
    for overlay in &page.fixed_overlays {
        let Some(model) = models.get(overlay.model_index) else {
            continue;
        };
        let plain = plain_data(input.datas.get(overlay.data_index));
        emit_legacy_overlay(&mut items, &context, model, overlay, plain.as_ref());
    }
    Ok(items)
}

/// 追加 footer 固定叠层组件。
///
/// 形参 `items`：绘制项输出；
/// 形参 `context`：绘制上下文；
/// 形参 `model`：组件；
/// 形参 `overlay`：布局记录的组件几何与分页上下文；
/// 形参 `data`：所属标签的普通数据行。
fn emit_legacy_overlay(
    items: &mut Vec<DrawItem>,
    context: &ComponentContext<'_>,
    model: &PrintModel,
    overlay: &LegacyComponentLayout,
    data: Option<&PrintData>,
) {
    let binding = Binding {
        data,
        is_table: false,
        table_row: None,
        table_sort: overlay.table_sort,
        current_page: overlay.current_page,
        total_page: overlay.total_page,
        apply_js: true,
    };
    emit_model(
        items,
        context,
        model,
        RectPt {
            x: overlay.x,
            y: overlay.y,
            w: overlay.w,
            h: overlay.h,
        },
        &binding,
    );
}

/// 表格背景填充（LegacyPdf）：源每次 drawTable 先按当前槽位偏移填充整表背景。
///
/// 形参 `items`：绘制项输出；
/// 形参 `context`：绘制上下文；
/// 形参 `print_left_pt`：槽位左偏移（pt）；
/// 形参 `print_top_pt`：槽位上偏移（pt）；
/// 形参 `table`：表格组件；
/// 形参 `table_index`：表格组件索引（用于去重）；
/// 形参 `emitted`：本槽位已填充背景的表格索引集合。
fn emit_legacy_table_background(
    items: &mut Vec<DrawItem>,
    context: &ComponentContext<'_>,
    print_left_pt: f32,
    print_top_pt: f32,
    table: &PrintModel,
    table_index: usize,
    emitted: &mut Vec<usize>,
) {
    if emitted.contains(&table_index) {
        return;
    }
    emitted.push(table_index);
    let Some(fill) = background_color(table) else {
        return;
    };
    let frame = RectPt {
        x: floatdec::add(
            divide_by_scale(table.left as f32, context.scale),
            print_left_pt,
        ),
        y: floatdec::add(
            divide_by_scale(table.top as f32, context.scale),
            print_top_pt,
        ),
        w: divide_by_scale(table.width as f32, context.scale),
        h: divide_by_scale(table.height as f32, context.scale),
    };
    items.push(DrawItem::Rect {
        rect: frame,
        fill: Some(fill),
        stroke: None,
        radius: 0.0,
    });
}

/// 生成 Graphics 表格段绘制项：表头矩形/表头组件、逐行边框与详情组件。
///
/// 形参 `items`：绘制项输出；
/// 形参 `context`：绘制上下文；
/// 形参 `label`：标签分段；
/// 形参 `table`：表格组件；
/// 形参 `groups`：Graphics 组件分组；
/// 形参 `models`：组件列表；
/// 形参 `rows`：表格行数据；
/// 形参 `data`：普通数据行（$P 绑定源）；
/// 形参 `current_page`：物理页序号（1 基）；
/// 形参 `total_page`：计划总页数。
#[allow(clippy::too_many_arguments)]
fn emit_graphics_table(
    items: &mut Vec<DrawItem>,
    context: &ComponentContext<'_>,
    label: &LabelPlan,
    table: &PrintModel,
    groups: &GraphicsGroups,
    models: &[PrintModel],
    rows: &[PrintData],
    data: Option<&PrintData>,
    current_page: i32,
    total_page: i32,
) {
    // needPrint 非 Y 的表格整段跳过（表头矩形、行边框与表格内组件），分页计划不受影响。
    if should_skip_print(table) {
        return;
    }
    let scale = context.scale;
    let header_h_mm = divide_by_scale(parse_float_safely(table.pre_value.as_deref()), scale);
    let detail_h_mm = floatdec::sub(divide_by_scale(table.height as f32, scale), header_h_mm);
    let table_top_mm = floatdec::add(label.print_top_mm, divide_by_scale(table.top as f32, scale));
    let table_top_rel_mm = divide_by_scale(table.top as f32, scale);
    // 首页段以表格顶部为基准，溢出页以标签顶部为基准；绘表头时下移表头高度。
    let base_top_mm = if label.seg_page == 1 {
        table_top_mm
    } else {
        label.print_top_mm
    };
    let header_top_mm = base_top_mm;
    let first_row_top_mm = if label.draw_header {
        floatdec::add(base_top_mm, header_h_mm)
    } else {
        base_top_mm
    };
    let x_pt = to_points(floatdec::add(
        label.print_left_mm,
        divide_by_scale(table.left as f32, scale),
    ));
    let w_pt = to_points(divide_by_scale(table.width as f32, scale));
    let header_h_pt = to_points(header_h_mm);
    let detail_h_pt = to_points(detail_h_mm);
    let border = border_spec(table, scale);

    if label.draw_header {
        items.push(DrawItem::Rect {
            rect: RectPt {
                x: x_pt,
                y: to_points(header_top_mm),
                w: w_pt,
                h: header_h_pt,
            },
            fill: None,
            stroke: Some(border.stroke.clone()),
            radius: 0.0,
        });
        // 表头组件绑定本段首行数据（无行时空 Map，$T 占位符按源清理为空）。
        let empty_row = PrintData::new();
        let header_row = rows.get(label.table_row_start).unwrap_or(&empty_row);
        let binding = Binding {
            data,
            is_table: true,
            table_row: Some(header_row),
            table_sort: label.table_sort_base,
            current_page,
            total_page,
            apply_js: false,
        };
        for &index in &groups.header {
            let Some(model) = models.get(index) else {
                continue;
            };
            let frame = table_cell_frame(
                label.print_left_mm,
                model,
                scale,
                header_top_mm,
                table_top_rel_mm,
                header_h_mm,
                true,
            );
            emit_model(items, context, model, frame, &binding);
        }
    }

    let mut row_top_pt = to_points(first_row_top_mm);
    for row_index in label.table_row_start..label.table_row_end {
        let Some(row) = rows.get(row_index) else {
            continue;
        };
        let local_index = row_index - label.table_row_start;
        let table_sort = label
            .table_sort_base
            .saturating_add(i32::try_from(local_index).unwrap_or(i32::MAX));
        let border_type = graphics_border_type(
            context.panel.table_head_fix,
            context.panel.first_page_table_head_hidden,
            label,
            local_index,
        );
        items.push(DrawItem::TableBorder {
            rect: RectPt {
                x: x_pt,
                y: row_top_pt,
                w: w_pt,
                h: detail_h_pt,
            },
            border_type,
            stroke: border.stroke.clone(),
        });
        let row_base_mm = first_row_top_mm + local_index as f32 * detail_h_mm;
        let binding = Binding {
            data,
            is_table: true,
            table_row: Some(row),
            table_sort,
            current_page,
            total_page,
            apply_js: false,
        };
        for &index in &groups.detail {
            let Some(model) = models.get(index) else {
                continue;
            };
            // tableTextFirstShow=1 的文本组件仅首行显示（源按全局行索引 > 0 跳过）。
            if model.classify.as_deref() == Some("text")
                && model.table_text_first_show == Some(1)
                && row_index > 0
            {
                continue;
            }
            let frame = table_cell_frame(
                label.print_left_mm,
                model,
                scale,
                row_base_mm,
                table_top_rel_mm,
                header_h_mm,
                false,
            );
            emit_model(items, context, model, frame, &binding);
        }
        row_top_pt += detail_h_pt;
    }
}

/// 计算 Graphics 表格内组件的绝对矩形。
///
/// 形参 `print_left_mm`：标签左偏移（毫米）；
/// 形参 `model`：组件（取模板坐标与宽高）；
/// 形参 `scale`：缩放比例；
/// 形参 `base_top_mm`：组件基准顶部（表头顶部或当前行顶部，毫米）；
/// 形参 `table_top_rel_mm`：表格顶部相对标签的偏移（毫米）；
/// 形参 `header_h_mm`：表头高度（毫米）；
/// 形参 `is_header_cell`：是否表头组件。
fn table_cell_frame(
    print_left_mm: f32,
    model: &PrintModel,
    scale: i32,
    base_top_mm: f32,
    table_top_rel_mm: f32,
    header_h_mm: f32,
    is_header_cell: bool,
) -> RectPt {
    let top_mm = divide_by_scale(model.top as f32, scale);
    let rel_top_mm = if is_header_cell {
        floatdec::sub(top_mm, table_top_rel_mm)
    } else {
        floatdec::sub(floatdec::sub(top_mm, table_top_rel_mm), header_h_mm)
    };
    RectPt {
        // 源 drawTableComponent 的 X 为普通浮点加法（toPoint 内部再乘系数）。
        x: to_points(print_left_mm + divide_by_scale(model.left as f32, scale)),
        y: to_points(floatdec::add(base_top_mm, rel_top_mm)),
        w: to_points(divide_by_scale(model.width as f32, scale)),
        h: to_points(divide_by_scale(model.height as f32, scale)),
    }
}

/// 按源 Graphics `chooseBorderType` 选择行边框类型。
///
/// 形参 `table_head_fix`：表头固定标识（1=固定）；
/// 形参 `first_page_hidden`：首页表头隐藏标识（1=隐藏）；
/// 形参 `label`：标签分段；
/// 形参 `local_index`：行在本段内的局部序号（0 基）。
fn graphics_border_type(
    table_head_fix: i32,
    first_page_hidden: i32,
    label: &LabelPlan,
    local_index: usize,
) -> BorderType {
    let segment_len = label.table_row_end.saturating_sub(label.table_row_start);
    let is_segment_first = local_index == 0;
    let is_segment_last = local_index + 1 == segment_len;
    if table_head_fix == 1 {
        // 表头固定：仅标签首页的首行四线，其余三线。
        return if is_segment_first && label.seg_page == 1 {
            BorderType::FourLine
        } else {
            BorderType::ThreeLine
        };
    }
    if first_page_hidden == 1 {
        // 首页表头隐藏：段首行无底线、段末行三线、中间行仅左右线。
        if is_segment_first {
            return BorderType::NoBottom;
        }
        if is_segment_last {
            return BorderType::ThreeLine;
        }
        return BorderType::OnlyLeftRight;
    }
    // 默认：段首行四线，其余三线。
    if is_segment_first {
        BorderType::FourLine
    } else {
        BorderType::ThreeLine
    }
}

/// 计算 Graphics 组件矩形（毫米坐标 × 系数）。
///
/// 形参 `print_left_mm`：标签左偏移（毫米）；
/// 形参 `print_top_mm`：标签上偏移（毫米）；
/// 形参 `model`：组件；
/// 形参 `scale`：缩放比例。
fn graphics_frame(print_left_mm: f32, print_top_mm: f32, model: &PrintModel, scale: i32) -> RectPt {
    RectPt {
        x: to_points(print_left_mm + divide_by_scale(model.left as f32, scale)),
        y: to_points(print_top_mm + divide_by_scale(model.top as f32, scale)),
        w: to_points(divide_by_scale(model.width as f32, scale)),
        h: to_points(divide_by_scale(model.height as f32, scale)),
    }
}

/// 生成单个组件的绘制项（背景 → 类型图形/文本/图片/条码），按源 `drawModelToPdf` 语义。
///
/// 形参 `items`：绘制项输出；
/// 形参 `context`：绘制上下文；
/// 形参 `model`：组件；
/// 形参 `frame`：组件绝对矩形（左上原点、pt）；
/// 形参 `binding`：数据绑定上下文（$P/$T、页码/表格序号与 JS 开关）。
fn emit_model(
    items: &mut Vec<DrawItem>,
    context: &ComponentContext<'_>,
    model: &PrintModel,
    frame: RectPt,
    binding: &Binding<'_>,
) {
    // needPrint 非 Y：整组跳过（含背景与边框），与源三条绘制链的公共出口一致。
    if should_skip_print(model) {
        return;
    }
    let classify = model.classify.as_deref().unwrap_or("");
    if classify.is_empty() {
        return;
    }
    let border = border_spec(model, context.scale);
    let background = background_color(model);
    // 背景：图形类组件只把背景色作为图形填充色，其余类型先填充一个矩形。
    let shape_fill = if is_background_only_shape(classify) {
        background
    } else {
        if let Some(fill) = background {
            items.push(DrawItem::Rect {
                rect: frame,
                fill: Some(fill),
                stroke: None,
                radius: 0.0,
            });
        }
        None
    };
    // 文本类组件按需做数据绑定（含 LegacyPdf 的 JS 表达式求值与绘制阶段 text 处理）。
    let code_text = if needs_text_binding(classify) {
        let mut text = resolve_text(
            context.panel,
            model,
            binding.data,
            binding.is_table,
            binding.table_row,
            binding.table_sort,
            binding.current_page,
            binding.total_page,
            context.env,
        );
        if context.mode == CoordinateMode::LegacyPdf {
            // 源 drawSysModelToPdf 不调用 JS；其余 LegacyPdf 路径对动态类型求值表达式。
            if binding.apply_js && is_dynamic_classify(classify) {
                text = transform_str(&text);
            }
            // 源 drawModelToPdf 的 text 分支在绘制阶段统一截断 5 码元前缀并清理实体，
            // 表格内 text 同样处理（Graphics 表格文本按源保持原样）。
            if binding.is_table && classify == "text" {
                text = prepare_text_for_draw(&text);
            }
        }
        text
    } else {
        String::new()
    };
    match classify {
        "line" => {
            let (from, to) = line_endpoints(model.code_format.as_deref(), frame);
            items.push(DrawItem::Line {
                from,
                to,
                stroke: border.stroke,
            });
        }
        "box" => items.push(DrawItem::Rect {
            rect: frame,
            fill: None,
            stroke: Some(border.stroke),
            radius: 0.0,
        }),
        "circleRectangle" => {
            // 源 drawModelToPdf 的圆角半径 = 短边 / 10（PDF 链几何，两种模式共用）。
            let radius = frame.w.min(frame.h) / 10.0;
            items.push(DrawItem::Rect {
                rect: frame,
                fill: shape_fill,
                stroke: Some(border.stroke),
                radius,
            });
        }
        "circle" => {
            // 圆半径 = 宽/2 - 边框/2（源忽略高度，按宽度画圆）。
            let radius = (frame.w / 2.0 - border.geometry / 2.0).max(0.0);
            items.push(DrawItem::Path {
                commands: ellipse_commands(
                    frame.x + frame.w / 2.0,
                    frame.y + frame.h / 2.0,
                    radius,
                    radius,
                ),
                fill: shape_fill,
                stroke: Some(border.stroke),
            });
        }
        "ellipse" => {
            let radius_x = (frame.w / 2.0 - border.geometry / 2.0).max(0.0);
            let radius_y = (frame.h / 2.0 - border.geometry / 2.0).max(0.0);
            items.push(DrawItem::Path {
                commands: ellipse_commands(
                    frame.x + frame.w / 2.0,
                    frame.y + frame.h / 2.0,
                    radius_x,
                    radius_y,
                ),
                fill: shape_fill,
                stroke: Some(border.stroke),
            });
        }
        "breakeLine" => items.push(DrawItem::Path {
            commands: wave_commands(frame),
            fill: None,
            stroke: Some(border.stroke),
        }),
        "arrow" => emit_arrow(
            items,
            model.code_format.as_deref().unwrap_or(""),
            frame,
            &border,
            shape_fill,
        ),
        "text" | "varText" => {
            let font_size = text_font_size(model, context);
            emit_text(items, context, model, frame, &code_text, font_size);
        }
        "image" => {
            // Graphics 源只消费 preValue 的 Base64；LegacyPdf 先查图片目录再回退 Base64。
            let image = match context.mode {
                CoordinateMode::Graphics => model
                    .pre_value
                    .as_deref()
                    .and_then(|value| decode_base64_image(value, true)),
                CoordinateMode::LegacyPdf => load_static_image(
                    model.code_text.as_deref().unwrap_or(""),
                    model.pre_value.as_deref(),
                ),
            };
            if let Some(image) = image {
                items.push(DrawItem::Image { rect: frame, image });
            }
        }
        "dynImage" => {
            if let Some(image) = decode_base64_image(&code_text, false) {
                items.push(DrawItem::Image { rect: frame, image });
            }
        }
        "qrcode" | "staticQrcode" | "barcode" | "staticBarcode" => {
            emit_barcode(items, context, model, frame, &code_text);
        }
        _ => {
            // 未支持类型（含 table/panel）：背景已按源填充，图形本体忽略。
        }
    }
}

/// 追加文本排版绘制项（绝对坐标）。
///
/// 形参 `items`：绘制项输出；
/// 形参 `context`：绘制上下文；
/// 形参 `model`：文本组件；
/// 形参 `frame`：组件矩形；
/// 形参 `text`：已解析文本；
/// 形参 `font_size`：字号（pt）。
fn emit_text(
    items: &mut Vec<DrawItem>,
    context: &ComponentContext<'_>,
    model: &PrintModel,
    frame: RectPt,
    text: &str,
    font_size: f32,
) {
    // 源在空文本时不绘制文本本体（背景已由调用方处理）。
    if text.is_empty() {
        return;
    }
    let primary = context
        .fonts
        .resolve(model.font_family.as_deref().unwrap_or(""));
    let style = TextStyle {
        font_size,
        box_w: frame.w,
        box_h: frame.h,
        page_w: context.page_w_pt,
        page_h: context.page_h_pt,
        align: text_align(model.font_align.as_deref()),
        valign: text_valign(model.font_v_align.as_deref()),
        rotate: model.rotate,
        letter_spacing: model.letter_spacing,
        underline: model.font_underline,
        bold: model.font_bold,
        italic: model.font_italic,
    };
    let mut layout = layout_text(text, &style, context.fonts, primary);
    if layout.lines.is_empty() {
        return;
    }
    translate_layout(&mut layout, frame.x, frame.y);
    items.push(DrawItem::Text {
        layout,
        color: color_from_str(model.font_color.as_deref().unwrap_or("")).unwrap_or(BLACK),
    });
}

/// 文本字号：Graphics 源对非正字号使用默认 10pt；LegacyPdf 源直接使用配置值。
///
/// 形参 `model`：文本组件；
/// 形参 `context`：绘制上下文（提供模式与缩放）。
fn text_font_size(model: &PrintModel, context: &ComponentContext<'_>) -> f32 {
    let base = match context.mode {
        CoordinateMode::Graphics => {
            if model.font_size > 0.0 {
                model.font_size
            } else {
                10.0
            }
        }
        CoordinateMode::LegacyPdf => model.font_size,
    };
    divide_by_scale(base, context.scale)
}

/// 把排版结果的局部坐标平移到绝对坐标（行与 glyph 同步偏移）。
///
/// 形参 `layout`：排版结果；
/// 形参 `dx`/`dy`：绝对原点偏移（pt）。
fn translate_layout(layout: &mut TextLayout, dx: f32, dy: f32) {
    // 组件盒原点同步平移：绘制后端按源旋转公式从盒原点反推行内偏移。
    layout.style.origin_x += dx;
    layout.style.origin_y += dy;
    for line in &mut layout.lines {
        line.x += dx;
        line.y += dy;
        for glyph in &mut line.glyphs {
            glyph.x += dx;
            glyph.y += dy;
        }
    }
}

/// 生成条码/二维码绘制项（矩阵码与一维码统一入口）。
///
/// 形参 `items`：绘制项输出；
/// 形参 `context`：绘制上下文；
/// 形参 `model`：条码组件；
/// 形参 `frame`：组件矩形；
/// 形参 `text`：已解析编码内容（静态码制不做替换）。
fn emit_barcode(
    items: &mut Vec<DrawItem>,
    context: &ComponentContext<'_>,
    model: &PrintModel,
    frame: RectPt,
    text: &str,
) {
    // 源对空编码内容直接跳过，不视为错误。
    if text.is_empty() {
        return;
    }
    let format_name = model.code_format.as_deref().unwrap_or("");
    let format = BarcodeFormat::from_name(format_name).unwrap_or(BarcodeFormat::Code128);
    let width_pt = barcode_dimension(model.code_width, model.width, context);
    let height_pt = barcode_dimension(model.code_height, model.height, context);
    if format.is_matrix() {
        // 矩阵码按 qrErrorLevel 编码后裁剪白边并按整数倍率放大；源矩阵路径不消费旋转与码文字。
        let matrix = match encode_matrix(
            format,
            text,
            model.qr_error_level.as_deref(),
            context.panel.char_set.as_deref(),
        ) {
            Ok(matrix) => matrix,
            Err(error) => {
                warn!("矩阵码编码失败，跳过绘制：{error}");
                return;
            }
        };
        match render_matrix_image(&matrix, width_pt, height_pt) {
            Ok(Some(image)) => {
                items.push(DrawItem::Barcode {
                    rect: RectPt {
                        x: frame.x,
                        y: frame.y,
                        w: image.width() as f32,
                        h: image.height() as f32,
                    },
                    image,
                    text: Vec::new(),
                });
            }
            Ok(None) => {}
            Err(error) => warn!("矩阵码位图渲染失败，跳过绘制：{error}"),
        }
        return;
    }
    let text_size = barcode_text_size(model.code_text_size, context);
    let rendered = match render_barcode(
        format_name,
        text,
        width_pt,
        height_pt,
        text_size,
        model.rotate,
        model.bar_code_font_padding_type,
        context.fonts,
        model.qr_code_text_font.as_deref(),
    ) {
        Ok(Some(barcode)) => barcode,
        Ok(None) => return,
        Err(error) => {
            warn!("条码渲染失败，跳过绘制（格式 {format_name}）：{error}");
            return;
        }
    };
    let rect = RectPt {
        x: frame.x,
        y: frame.y,
        w: rendered.image.width() as f32,
        h: rendered.image.height() as f32,
    };
    let layouts = barcode_text_layouts(
        &rendered.text_segments,
        rect,
        context,
        model,
        text_size,
        width_pt,
        height_pt,
    );
    items.push(DrawItem::Barcode {
        rect,
        image: rendered.image,
        text: layouts,
    });
}

/// 条码目标边长（pt）：`codeWidth/codeHeight` 为正时取配置值，否则回退组件宽高。
///
/// Graphics 模式模板单位为毫米，目标为 `toPoint(codeWidth/s)`；LegacyPdf 模式模板单位即 pt，
/// 目标为 `codeWidth/s`（源两条链路的口径差异）。
///
/// 形参 `configured`：模板 `codeWidth`/`codeHeight`（0 表示未配置）；
/// 形参 `fallback`：组件宽高（模板单位）；
/// 形参 `context`：绘制上下文（提供模式与缩放）。
fn barcode_dimension(configured: i32, fallback: i32, context: &ComponentContext<'_>) -> f32 {
    let value = if configured > 0 { configured } else { fallback };
    let scaled = divide_by_scale(value as f32, context.scale);
    match context.mode {
        CoordinateMode::Graphics => to_points(scaled),
        CoordinateMode::LegacyPdf => scaled,
    }
}

/// 条码码文字号（pt）：Graphics 按 `codeTextSize/s` 浮点除法；LegacyPdf 按源整数除法截断。
///
/// 形参 `code_text_size`：模板 `codeTextSize`；
/// 形参 `context`：绘制上下文（提供模式与缩放）。
fn barcode_text_size(code_text_size: i32, context: &ComponentContext<'_>) -> f32 {
    match context.mode {
        CoordinateMode::Graphics => divide_by_scale(code_text_size as f32, context.scale),
        CoordinateMode::LegacyPdf => {
            // 源 `int codeTextSize = model.getCodeTextSize() / s;` 截断取整；除零分支仅防御。
            code_text_size
                .checked_div(context.scale)
                .map_or(code_text_size as f32, |size| size as f32)
        }
    }
}

/// 把码文字段转换为绝对坐标的文本排版段（含 0/90/180/270 旋转）。
///
/// 形参 `segments`：条码渲染产出的文字段（未旋转位图坐标）；
/// 形参 `rect`：条码图像目标矩形（旋转后尺寸；左上布局基准为 `rect.x/rect.y`）；
/// 形参 `context`：绘制上下文；
/// 形参 `model`：条码组件（提供 `qrCodeTextFont` 与 `rotate`）；
/// 形参 `text_size`：码文字号（pt）；
/// 形参 `target_width_pt`：未旋转条码区宽度（pt，源 `modelW`）；
/// 形参 `target_height_pt`：未旋转条码区高度（pt，源 `modelH`）。
#[allow(clippy::too_many_arguments)]
fn barcode_text_layouts(
    segments: &[RenderedTextSegment],
    rect: RectPt,
    context: &ComponentContext<'_>,
    model: &PrintModel,
    text_size: f32,
    target_width_pt: f32,
    target_height_pt: f32,
) -> Vec<TextLayout> {
    if segments.is_empty() {
        return Vec::new();
    }
    // 与位图渲染同口径：文字高度取整并截断到条码区高度。
    let target_height_px = if target_height_pt.is_nan() {
        1.0
    } else {
        target_height_pt.round().max(1.0)
    };
    let font_size = text_size.round().max(0.0).min(target_height_px);
    if font_size <= 0.0 {
        return Vec::new();
    }
    let rotate = normalize_barcode_rotation(model.rotate);
    let primary = resolve_text_font(context.fonts, model.qr_code_text_font.as_deref());
    segments
        .iter()
        .map(|segment| {
            let style = TextStyle {
                font_size,
                // 单行整段：盒宽取极大值避免再次断行（源条码文字按分段整体绘制）。
                box_w: f32::MAX,
                box_h: font_size,
                page_w: rect.w.max(1.0),
                page_h: rect.h.max(1.0),
                align: TextAlign::Left,
                valign: TextVAlign::Top,
                // 先在未旋转文本空间排版，再按源旋转公式改写几何。
                rotate: 0,
                letter_spacing: 0.0,
                underline: false,
                bold: false,
                italic: false,
            };
            let mut layout = layout_text(&segment.text, &style, context.fonts, primary);
            place_barcode_text(
                &mut layout,
                rotate,
                segment,
                rect,
                target_width_pt,
                target_height_pt,
                font_size,
            );
            layout
        })
        .collect()
}

/// 按源 `drawTextToContentStreamInPdf` 的旋转公式放置码文字段。
///
/// 源按旋转角计算段起点（左上原点基线）：
/// - 0：`(x + tw, y + segment.y)`；
/// - 90：`(x + 0.1·字号, y + tw)`；
/// - 180：`(x + 区宽 − tw, y + 0.1·字号)`；
/// - 270：`(x + 区高 + 0.9·字号, y − tw + 区宽)`。
///
/// 其中 `tw` 为段内对齐后的水平偏移（源 `translateWidth`），文本沿旋转方向按字形前进量
/// 推进。本函数把排版结果的行/字形/盒几何改写成共享基线公式
/// （[`crate::text::geometry::glyph_baseline`]）可反推出上述坐标的形式，光栅与 PDF 后端
/// 只消费 `style.rotate`，不需要再针对条码特判。
///
/// 形参 `layout`：未旋转、已排版的单行文本（原地改写）；
/// 形参 `rotate`：归一后的条码旋转角（0/90/180/270）；
/// 形参 `segment`：文字段（提供对齐偏移 `x` 与基线 `y`）；
/// 形参 `rect`：条码图像目标矩形（左上角为源 `modelX/modelY`）；
/// 形参 `area_width`/`area_height`：未旋转条码区宽高（源 `modelW/modelH`）；
/// 形参 `font_size`：码文字号（pt）。
#[allow(clippy::too_many_arguments)]
fn place_barcode_text(
    layout: &mut TextLayout,
    rotate: i32,
    segment: &RenderedTextSegment,
    rect: RectPt,
    area_width: f32,
    area_height: f32,
    font_size: f32,
) {
    // 源对负的 translateWidth 钳到 0。
    let tw = if segment.x.is_finite() {
        segment.x.max(0.0)
    } else {
        0.0
    };
    let (tx, ty) = match rotate {
        90 => (rect.x + font_size * 0.1, rect.y + tw),
        180 => (rect.x + area_width - tw, rect.y + font_size * 0.1),
        270 => (
            rect.x + area_height + font_size * 0.9,
            rect.y - tw + area_width,
        ),
        _ => (rect.x + tw, rect.y + segment.y),
    };
    for line in &mut layout.lines {
        let line_start = line.x;
        let prefixes: Vec<f32> = line
            .glyphs
            .iter()
            .map(|glyph| glyph.x - line_start)
            .collect();
        // 逐字形推进：0 向右、90 向下、180 向左、270 向上（左上原点屏幕坐标）。
        for (glyph, advance) in line.glyphs.iter_mut().zip(prefixes) {
            match rotate {
                90 => {
                    glyph.x = ty + advance;
                    glyph.y = font_size;
                }
                180 => {
                    glyph.x = advance;
                    glyph.y = font_size;
                }
                270 => {
                    glyph.x = advance;
                    glyph.y = tx;
                }
                _ => {
                    glyph.x = tx + advance;
                    glyph.y = ty;
                }
            }
        }
        match rotate {
            270 => {
                line.x = 0.0;
                line.y = tx - font_size;
            }
            90 | 180 => {
                line.x = 0.0;
                line.y = 0.0;
            }
            _ => {
                line.x = tx;
                line.y = ty - font_size;
            }
        }
    }
    layout.style.origin_x = 0.0;
    layout.style.origin_y = 0.0;
    layout.style.rotate = rotate;
    match rotate {
        90 => layout.style.box_w = tx + font_size,
        180 => {
            layout.style.box_w = tx;
            layout.style.box_h = ty + font_size;
        }
        270 => layout.style.box_h = ty,
        _ => {}
    }
}

/// 组件是否需要数据绑定文本（动态类型 + 静态条码 + text/varText）。
///
/// 形参 `classify`：组件类型。
fn needs_text_binding(classify: &str) -> bool {
    matches!(
        classify,
        "text" | "varText" | "barcode" | "qrcode" | "staticBarcode" | "staticQrcode" | "dynImage"
    )
}

/// 背景只作为图形填充色的组件类型（源 `fillBgColorForModel` 的特殊分支）。
///
/// 形参 `classify`：组件类型。
fn is_background_only_shape(classify: &str) -> bool {
    matches!(
        classify,
        "arrow" | "breakeLine" | "circle" | "circleRectangle" | "ellipse"
    )
}

/// 组件背景填充色：背景为空或恰为 `#FFFFFF` 时视为无背景。
///
/// 形参 `model`：组件。
fn background_color(model: &PrintModel) -> Option<Rgba> {
    let background = model.background.as_deref()?;
    if background.is_empty() || background == "#FFFFFF" {
        return None;
    }
    color_from_str(background)
}

/// 计算描边参数（颜色、线宽、虚线与几何线宽）。
///
/// 对齐源 `PdfTextRenderer.setLineParameters`：`border == true` 时线宽为
/// `max(borderWidth/s, 0.2)`，非实线为虚线（段长 `border*2`，phase 2 由后端实现）；
/// `border == false` 时源不设置线宽/颜色（沿用内容流状态），Rust 取确定性 1pt 黑色实线。
///
/// 形参 `model`：组件；
/// 形参 `scale`：缩放比例。
fn border_spec(model: &PrintModel, scale: i32) -> BorderSpec {
    let color = color_from_str(model.border_color.as_deref().unwrap_or("")).unwrap_or(BLACK);
    let geometry = if model.border {
        divide_by_scale(model.border_width as f32, scale).max(0.2)
    } else {
        0.0
    };
    let width = if model.border { geometry } else { 1.0 };
    let dash = if model.border && !model.border_line_solid {
        Some(vec![geometry * 2.0, geometry * 2.0])
    } else {
        None
    };
    BorderSpec {
        stroke: StrokeStyle { width, color, dash },
        geometry,
    }
}

/// 线条端点：源 `codeFormat` 的 `l/p/up/down` 四方向（未知取水平线，与 Graphics 一致）。
///
/// 形参 `format`：组件 `codeFormat`；
/// 形参 `frame`：组件矩形。
fn line_endpoints(format: Option<&str>, frame: RectPt) -> ((f32, f32), (f32, f32)) {
    match format {
        Some("p") => (
            (frame.x + frame.w / 2.0, frame.y),
            (frame.x + frame.w / 2.0, frame.y + frame.h),
        ),
        Some("up") => ((frame.x, frame.y + frame.h), (frame.x + frame.w, frame.y)),
        Some("down") => ((frame.x, frame.y), (frame.x + frame.w, frame.y + frame.h)),
        // 源 drawLineToPdf 的默认分支为水平线。
        _ => (
            (frame.x, frame.y + frame.h / 2.0),
            (frame.x + frame.w, frame.y + frame.h / 2.0),
        ),
    }
}

/// 用四段三次贝塞尔近似椭圆（控制点系数 4/3×(√2−1)，与源 `PdfBoxUtil.ellipse` 一致）。
///
/// 形参 `center_x`/`center_y`：椭圆中心；
/// 形参 `radius_x`/`radius_y`：水平/垂直半径。
fn ellipse_commands(
    center_x: f32,
    center_y: f32,
    radius_x: f32,
    radius_y: f32,
) -> Vec<PathCommand> {
    /// 四分之一圆弧的三次贝塞尔控制点系数。
    const BEZIER: f32 = 0.552_284_8;
    let offset_x = BEZIER * radius_x;
    let offset_y = BEZIER * radius_y;
    vec![
        PathCommand::MoveTo(center_x + radius_x, center_y),
        PathCommand::CubicTo(
            center_x + radius_x,
            center_y - offset_y,
            center_x + offset_x,
            center_y - radius_y,
            center_x,
            center_y - radius_y,
        ),
        PathCommand::CubicTo(
            center_x - offset_x,
            center_y - radius_y,
            center_x - radius_x,
            center_y - offset_y,
            center_x - radius_x,
            center_y,
        ),
        PathCommand::CubicTo(
            center_x - radius_x,
            center_y + offset_y,
            center_x - offset_x,
            center_y + radius_y,
            center_x,
            center_y + radius_y,
        ),
        PathCommand::CubicTo(
            center_x + offset_x,
            center_y + radius_y,
            center_x + radius_x,
            center_y + offset_y,
            center_x + radius_x,
            center_y,
        ),
    ]
}

/// 波浪线路径：按源 `PdfBoxUtil.breakeLine` 的半波宽 5pt、四分之一周期循环。
///
/// 形参 `frame`：组件矩形（中心线为 `y + h/2`，峰峰值等于高度）。
fn wave_commands(frame: RectPt) -> Vec<PathCommand> {
    /// 源固定的半波水平宽度（pt）。
    const HALF_WAVE_WIDTH: f32 = 5.0;
    const BEZIER: f32 = 0.552_284_8;
    let half_wave_height = frame.h / 2.0;
    let center_y = frame.y + frame.h / 2.0;
    let control_x = BEZIER * HALF_WAVE_WIDTH;
    let control_y = BEZIER * half_wave_height;
    let limit = frame.w / HALF_WAVE_WIDTH;
    let mut commands = Vec::new();
    let mut current_x = frame.x;
    let mut index = 0i32;
    while (index as f32) < limit {
        match index % 4 {
            0 => {
                if index > 0 {
                    current_x += 4.0 * HALF_WAVE_WIDTH;
                }
                commands.push(PathCommand::MoveTo(current_x, center_y));
                commands.push(PathCommand::CubicTo(
                    current_x,
                    center_y - control_y,
                    current_x + control_x,
                    center_y - half_wave_height,
                    current_x + HALF_WAVE_WIDTH,
                    center_y - half_wave_height,
                ));
            }
            1 => {
                commands.push(PathCommand::MoveTo(
                    current_x + HALF_WAVE_WIDTH,
                    center_y - half_wave_height,
                ));
                commands.push(PathCommand::CubicTo(
                    current_x + HALF_WAVE_WIDTH + control_x,
                    center_y - half_wave_height,
                    current_x + 2.0 * HALF_WAVE_WIDTH,
                    center_y - control_y,
                    current_x + 2.0 * HALF_WAVE_WIDTH,
                    center_y,
                ));
            }
            2 => {
                commands.push(PathCommand::MoveTo(
                    current_x + 2.0 * HALF_WAVE_WIDTH,
                    center_y,
                ));
                commands.push(PathCommand::CubicTo(
                    current_x + 2.0 * HALF_WAVE_WIDTH,
                    center_y + control_y,
                    current_x + 2.0 * HALF_WAVE_WIDTH + control_x,
                    center_y + half_wave_height,
                    current_x + 3.0 * HALF_WAVE_WIDTH,
                    center_y + half_wave_height,
                ));
            }
            _ => {
                commands.push(PathCommand::MoveTo(
                    current_x + 3.0 * HALF_WAVE_WIDTH,
                    center_y + half_wave_height,
                ));
                commands.push(PathCommand::CubicTo(
                    current_x + 3.0 * HALF_WAVE_WIDTH + control_x,
                    center_y + half_wave_height,
                    current_x + 4.0 * HALF_WAVE_WIDTH,
                    center_y + control_y,
                    current_x + 4.0 * HALF_WAVE_WIDTH,
                    center_y,
                ));
            }
        }
        index += 1;
    }
    commands
}

/// 生成箭头绘制项：源 `PdfBoxUtil.arrow` 的等边三角箭头 + 箭身线。
///
/// 形参 `items`：绘制项输出；
/// 形参 `code_format`：组件 `codeFormat`（`<方向>-<箭头侧>`，方向 `l/p/up/down`，
/// 箭头侧 `left/right/double`）；
/// 形参 `frame`：组件矩形；
/// 形参 `border`：边框参数（三角尺寸取几何线宽）；
/// 形参 `fill`：三角填充色（背景色，可为 `None`）。
fn emit_arrow(
    items: &mut Vec<DrawItem>,
    code_format: &str,
    frame: RectPt,
    border: &BorderSpec,
    fill: Option<Rgba>,
) {
    // 源要求 codeFormat.split("-") 至少两段，否则告警并跳过绘制；多余段忽略。
    let mut parts = code_format.split('-');
    let direction = parts.next().unwrap_or("");
    let Some(arrow_type) = parts.next() else {
        warn!("箭头组件 codeFormat 格式不合法，缺少方向描述：{code_format}");
        return;
    };
    let left_arrow = matches!(arrow_type, "left" | "double");
    let right_arrow = matches!(arrow_type, "right" | "double");
    let (x1, y1, x2, y2) = match direction {
        "l" => (
            frame.x,
            frame.y + frame.h / 2.0,
            frame.x + frame.w,
            frame.y + frame.h / 2.0,
        ),
        "p" => (
            frame.x + frame.w / 2.0,
            frame.y,
            frame.x + frame.w / 2.0,
            frame.y + frame.h,
        ),
        "up" => (frame.x, frame.y + frame.h, frame.x + frame.w, frame.y),
        "down" => (frame.x, frame.y, frame.x + frame.w, frame.y + frame.h),
        _ => {
            // 源未识别方向时端点为 0，会产生退化图形；这里告警并跳过，避免绘制到页面原点。
            warn!("箭头组件方向不受支持：{code_format}");
            return;
        }
    };
    let delta_x = x2 - x1;
    let delta_y = y2 - y1;
    let distance = (delta_x * delta_x + delta_y * delta_y).sqrt();
    if !distance.is_finite() || distance <= f32::EPSILON {
        warn!("箭头组件长度非法，跳过绘制：{code_format}");
        return;
    }
    // 与源一致：源在 PDF 坐标系（Y 向上）计算，sin 取 endY-startY = y1-y2（模板 Y 向下）。
    let line_angle = f64::from((y1 - y2) / distance).asin();
    let right_angle = line_angle.abs() - std::f64::consts::FRAC_PI_6;
    let left_angle = std::f64::consts::FRAC_PI_3 - line_angle.abs();
    let right_cos = right_angle.cos() as f32;
    let right_sin = right_angle.sin() as f32;
    let left_cos = left_angle.cos() as f32;
    let left_sin = left_angle.sin() as f32;
    let arrow_width = border.geometry;
    let arrow_height = 1.5 * 3.0f64.sqrt() * f64::from(arrow_width);
    let projection_x = (arrow_height * line_angle.cos()) as f32;
    let projection_y = (arrow_height * line_angle.sin()) as f32;
    // 模板坐标（Y 向下）下的箭身端点：起点沿连线推进、终点回退。
    let body_start = (x1 + projection_x, y1 - projection_y);
    let body_end = (x2 - projection_x, y2 + projection_y);
    let pointing_down = y2 > y1;
    // 三角描边固定 0.1pt（源 arrow 对箭头头部单独设置线宽），虚线与颜色沿用组件边框。
    let head_stroke = StrokeStyle {
        width: 0.1,
        color: border.stroke.color,
        dash: border.stroke.dash.clone(),
    };
    let body_stroke = StrokeStyle {
        width: arrow_width,
        color: border.stroke.color,
        dash: border.stroke.dash.clone(),
    };
    if left_arrow {
        let head = (
            x1 + 3.0 * arrow_width * right_cos,
            directed_y(y1, 3.0 * arrow_width * right_sin, pointing_down),
        );
        let tail = (
            x1 + 3.0 * arrow_width * left_sin,
            directed_y(y1, 3.0 * arrow_width * left_cos, pointing_down),
        );
        items.push(DrawItem::Path {
            commands: vec![
                PathCommand::MoveTo(x1, y1),
                PathCommand::LineTo(head.0, head.1),
                PathCommand::LineTo(tail.0, tail.1),
                PathCommand::LineTo(x1, y1),
            ],
            fill,
            stroke: Some(head_stroke.clone()),
        });
    } else {
        items.push(DrawItem::Line {
            from: (x1, y1),
            to: body_start,
            stroke: body_stroke.clone(),
        });
    }
    items.push(DrawItem::Line {
        from: body_start,
        to: body_end,
        stroke: body_stroke.clone(),
    });
    if right_arrow {
        let right = (
            x2 - 3.0 * arrow_width * right_cos,
            directed_y(y2, 3.0 * arrow_width * right_sin, !pointing_down),
        );
        let left = (
            x2 - 3.0 * arrow_width * left_sin,
            directed_y(y2, 3.0 * arrow_width * left_cos, !pointing_down),
        );
        items.push(DrawItem::Path {
            commands: vec![
                PathCommand::MoveTo(right.0, right.1),
                PathCommand::LineTo(left.0, left.1),
                PathCommand::LineTo(x2, y2),
                PathCommand::LineTo(right.0, right.1),
            ],
            fill,
            stroke: Some(head_stroke),
        });
    } else {
        items.push(DrawItem::Line {
            from: body_end,
            to: (x2, y2),
            stroke: body_stroke,
        });
    }
}

/// 箭头三角底边的 Y 偏移：源 `directedY` 的模板坐标（Y 向下）等价换算。
///
/// 形参 `base`：基准 Y（模板坐标）；
/// 形参 `delta`：偏移量；
/// 形参 `pointing_down`：是否向下（源 PDF 坐标中的 `endY < startY`）。
fn directed_y(base: f32, delta: f32, pointing_down: bool) -> f32 {
    if pointing_down {
        base + delta
    } else {
        base - delta
    }
}

/// 解析组件文本类型为水平对齐方式。
///
/// 形参 `align`：模板 `fontAlign`（`center`/`right`，其余左对齐）。
fn text_align(align: Option<&str>) -> TextAlign {
    match align {
        Some("center") => TextAlign::Center,
        Some("right") => TextAlign::Right,
        _ => TextAlign::Left,
    }
}

/// 解析组件文本类型为垂直对齐方式。
///
/// 形参 `valign`：模板 `fontVAlign`（`center`/`bottom`，其余顶部）。
fn text_valign(valign: Option<&str>) -> TextVAlign {
    match valign {
        Some("center") => TextVAlign::Center,
        Some("bottom") => TextVAlign::Bottom,
        _ => TextVAlign::Top,
    }
}

/// 构造普通数据行（源 `extractPrintData`/`devidePrintDatesAndTableSourceDates` 的口径）：
/// 复制除 `printTableDatas` 外的键值，避免把大表格数组一并深拷贝。
///
/// 形参 `data`：原始数据行。
fn plain_data(data: Option<&PrintData>) -> Option<PrintData> {
    data.map(|row| {
        let mut plain = PrintData::new();
        for (key, value) in row {
            if key != "printTableDatas" {
                plain.insert(key.clone(), value.clone());
            }
        }
        plain
    })
}

/// 物理页序号/总页数转 1 基 i32（饱和，避免超大索引回绕）。
///
/// 形参 `value`：0 基页序号或总页数。
fn page_number(value: usize) -> i32 {
    i32::try_from(value)
        .map(|number| number.saturating_add(1))
        .unwrap_or(i32::MAX)
}

/// 按有效缩放比例做 `BigDecimalUtil.div` 除法（保留 10 位小数、半进位）。
///
/// 形参 `value`：被除数；
/// 形参 `scale`：缩放比例（`effective_scale` 保证非 0，除零分支仅防御）。
fn divide_by_scale(value: f32, scale: i32) -> f32 {
    match floatdec::div(value, scale as f32, DEFAULT_DIV_SCALE) {
        Ok(result) => result,
        Err(error) => {
            warn!("绘制缩放除法失败（除数 {scale}）：{error}");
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
    use super::{
        LabelEmitMode, ellipse_commands, emit_label, emit_legacy_page, line_endpoints, page_number,
        place_barcode_text, wave_commands,
    };
    use crate::barcode::{RenderedTextSegment, SegmentAlign};
    use crate::fonts::FontId;
    use crate::fonts::{FontConfig, FontRegistry};
    use crate::render::graphics::build_plan_graphics;
    use crate::render::plan::{BorderType, DrawItem, RectPt, RenderInput};
    use crate::text::geometry::glyph_baseline;
    use crate::text::{GlyphRun, TextLayout, TextLine, TextRunStyle};
    use ol_core::print::context::PdfPrintContext;
    use ol_core::print::data::PrintData;
    use ol_core::print::model::{PrintAttribute, PrintModel, PrintPanel};

    /// 构造 100×100mm、单行单列、零边距、缩放 1 的面板。
    fn panel(models: Vec<PrintModel>) -> PrintPanel {
        PrintPanel {
            paper_width: 100.0,
            paper_height: 100.0,
            paper_scale: 1,
            model_list: Some(models),
            model_parameter_list: Some(Vec::new()),
            print_attribute: Some(PrintAttribute {
                print_paper_width: Some(100.0),
                print_paper_height: Some(100.0),
                print_paper_row_num: Some(1),
                print_paper_col_num: Some(1),
                print_orientation: Some("0".to_owned()),
                ..PrintAttribute::default()
            }),
            ..PrintPanel::default()
        }
    }

    /// 空字体注册表。
    fn empty_fonts() -> FontRegistry {
        FontRegistry::discover(&FontConfig {
            fonts_dir: std::env::temp_dir().join("ol-print-ops-unit-no-fonts"),
            fonts_default: String::new(),
            fonts_optional: String::new(),
            use_ttf: true,
            system_font_dirs: Vec::new(),
        })
    }

    /// 生成一页 Graphics 绘制项。
    ///
    /// 形参 `models`：组件列表；`datas`：数据行。
    fn graphics_items(models: Vec<PrintModel>, datas: &[PrintData]) -> Vec<DrawItem> {
        let panel = panel(models);
        let ctx = PdfPrintContext::create_default();
        let fonts = empty_fonts();
        let input = RenderInput {
            panel: &panel,
            datas,
            ctx: &ctx,
            page_width_mm: 100.0,
            page_height_mm: 100.0,
        };
        let plan = build_plan_graphics(&input, &fonts).expect("plan 应成功");
        plan.pages
            .into_iter()
            .next()
            .map_or_else(Vec::new, |page| page.items)
    }

    /// 构造未旋转的单行码文字排版（字形前缀 0/6，基线 10）。
    fn barcode_layout() -> TextLayout {
        TextLayout {
            lines: vec![TextLine {
                text: String::from("AB"),
                x: 0.0,
                y: 0.0,
                width: 12.0,
                glyphs: vec![
                    GlyphRun {
                        face: FontId(0),
                        glyph_id: 1,
                        x: 0.0,
                        y: 10.0,
                        font_size: 10.0,
                    },
                    GlyphRun {
                        face: FontId(0),
                        glyph_id: 2,
                        x: 6.0,
                        y: 10.0,
                        font_size: 10.0,
                    },
                ],
            }],
            total_height: 10.0,
            font_size: 10.0,
            fonts: Vec::new(),
            style: TextRunStyle {
                bold: false,
                italic: false,
                underline: false,
                rotate: 0,
                origin_x: 0.0,
                origin_y: 0.0,
                box_w: f32::MAX,
                box_h: 10.0,
                char_space: None,
            },
        }
    }

    /// 码文字段按源 `drawTextToContentStreamInPdf` 的四种旋转放置：
    /// 0 向右、90 向下、180 向左、270 向上；基线与源公式逐值一致。
    #[test]
    fn should_place_rotated_barcode_text_like_source() {
        let segment = RenderedTextSegment {
            text: String::from("AB"),
            x: 12.0,
            y: 30.0,
            area_start_ratio: 0.0,
            area_width_ratio: 1.0,
            align: SegmentAlign::Center,
        };
        let rect = RectPt {
            x: 10.0,
            y: 20.0,
            w: 60.0,
            h: 40.0,
        };
        // (rotate, 首字形, 次字形)：区宽 50、区高 40、字号 10、tw 12。
        for (rotate, first, second) in [
            (0, (22.0, 50.0), (28.0, 50.0)),
            (90, (11.0, 32.0), (11.0, 38.0)),
            (180, (48.0, 21.0), (42.0, 21.0)),
            (270, (59.0, 58.0), (59.0, 52.0)),
        ] {
            let mut layout = barcode_layout();
            place_barcode_text(&mut layout, rotate, &segment, rect, 50.0, 40.0, 10.0);
            assert_eq!(layout.style.rotate, rotate);
            let line = &layout.lines[0];
            assert_eq!(
                glyph_baseline(&layout.style, line, &line.glyphs[0], rotate),
                first,
                "rotate {rotate} 首字形"
            );
            assert_eq!(
                glyph_baseline(&layout.style, line, &line.glyphs[1], rotate),
                second,
                "rotate {rotate} 次字形"
            );
        }
    }

    #[test]
    fn should_map_line_endpoints_for_all_directions() {
        let frame = RectPt {
            x: 10.0,
            y: 20.0,
            w: 30.0,
            h: 40.0,
        };
        assert_eq!(
            line_endpoints(Some("p"), frame),
            ((25.0, 20.0), (25.0, 60.0))
        );
        assert_eq!(
            line_endpoints(Some("up"), frame),
            ((10.0, 60.0), (40.0, 20.0))
        );
        assert_eq!(
            line_endpoints(Some("down"), frame),
            ((10.0, 20.0), (40.0, 60.0))
        );
        assert_eq!(
            line_endpoints(Some("l"), frame),
            ((10.0, 40.0), (40.0, 40.0))
        );
        // 未知/缺失方向按源默认水平线。
        assert_eq!(line_endpoints(None, frame), ((10.0, 40.0), (40.0, 40.0)));
    }

    #[test]
    fn should_build_ellipse_and_wave_paths_without_panicking() {
        let ellipse = ellipse_commands(100.0, 50.0, 20.0, 10.0);
        assert_eq!(ellipse.len(), 5);
        assert!(matches!(ellipse[0], super::PathCommand::MoveTo(_, _)));
        // 零半径/负尺寸不 panic，仍生成闭合命令。
        let flat = ellipse_commands(0.0, 0.0, 0.0, 0.0);
        assert_eq!(flat.len(), 5);
        let frame = RectPt {
            x: 0.0,
            y: 0.0,
            w: 0.0,
            h: 10.0,
        };
        assert!(wave_commands(frame).is_empty());
        let frame = RectPt {
            x: 0.0,
            y: 0.0,
            w: 20.0,
            h: 10.0,
        };
        // 20pt / 5pt = 4 个半波，每个半波 move + curve 两条命令。
        assert_eq!(wave_commands(frame).len(), 8);
    }

    #[test]
    fn should_map_page_numbers_saturating() {
        assert_eq!(page_number(0), 1);
        assert_eq!(page_number(3), 4);
        assert_eq!(page_number(usize::MAX), i32::MAX);
    }

    #[test]
    fn should_emit_empty_items_for_empty_template() {
        assert!(graphics_items(Vec::new(), &[]).is_empty());
    }

    #[test]
    fn should_emit_table_header_rect_and_row_borders() {
        let mut table = PrintModel {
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
        };
        table.z_index = 1;
        let datas = vec![PrintData::new()];
        let items = graphics_items(vec![table], &datas);
        // 无行时仍绘制表头矩形；边框为四线矩形（Rect + 描边）。
        assert_eq!(items.len(), 1);
        assert!(matches!(
            &items[0],
            DrawItem::Rect { stroke: Some(stroke), .. } if stroke.width == 1.0
        ));
        // 表格 needPrint 非 Y 时整段跳过。
        let mut skipped = PrintModel {
            classify: Some("table".to_owned()),
            left: 10,
            top: 10,
            width: 80,
            height: 50,
            pre_value: Some("10".to_owned()),
            need_print: Some("N".to_owned()),
            ..PrintModel::default()
        };
        skipped.border = true;
        assert!(graphics_items(vec![skipped], &datas).is_empty());
    }

    #[test]
    fn should_emit_table_border_types_for_second_segment() {
        // 直接构造 LabelPlan 覆盖「续页段」分支，验证行边框类型与逐页归属。
        let mut table = PrintModel {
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
        };
        table.z_index = 1;
        let panel = panel(vec![table]);
        let ctx = PdfPrintContext::create_default();
        let fonts = empty_fonts();
        let mut row = PrintData::new();
        row.insert(
            "printTableDatas".to_owned(),
            serde_json::Value::Array(vec![
                serde_json::json!({ "col1": "a" }),
                serde_json::json!({ "col1": "b" }),
            ]),
        );
        let datas = vec![row];
        let input = RenderInput {
            panel: &panel,
            datas: &datas,
            ctx: &ctx,
            page_width_mm: 100.0,
            page_height_mm: 100.0,
        };
        let label = crate::render::graphics::LabelPlan {
            data_index: 0,
            print_left_mm: 0.0,
            print_top_mm: 0.0,
            table_row_start: 0,
            table_row_end: 2,
            seg_page: 2,
            draw_header: false,
            table_sort_base: 3,
            draw_non_table: false,
        };
        let items = emit_label(
            &input,
            &label,
            LabelEmitMode {
                page_index: 1,
                total_pages: 2,
            },
            &fonts,
        )
        .expect("标签绘制项应成功");
        let borders: Vec<BorderType> = items
            .iter()
            .filter_map(|item| match item {
                DrawItem::TableBorder { border_type, .. } => Some(*border_type),
                _ => None,
            })
            .collect();
        assert_eq!(borders, vec![BorderType::FourLine, BorderType::ThreeLine]);
    }

    #[test]
    fn should_emit_legacy_page_without_slots_as_empty() {
        let panel = panel(Vec::new());
        let ctx = PdfPrintContext::create_default();
        let fonts = empty_fonts();
        let datas: Vec<PrintData> = Vec::new();
        let input = RenderInput {
            panel: &panel,
            datas: &datas,
            ctx: &ctx,
            page_width_mm: 100.0,
            page_height_mm: 100.0,
        };
        let page = crate::render::legacy::LegacyPageLayout::default();
        assert!(
            emit_legacy_page(&input, &page, &fonts)
                .expect("空页应成功")
                .is_empty()
        );
    }
}
