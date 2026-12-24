//! 打印指令公共编排：对齐源 `AbstractInstructionGenerator` 的生成流程与抽象钩子。
//!
//! 核心逻辑：
//! - [`GenerateMeta`] 固化单次生成的面板、缩放、DPI 与份数，供各语言发射器读取；
//! - [`InstructionEmitter`] 定义源抽象钩子（头尾、坐标换算与各组件输出），
//!   `emit_round_rect` 默认降级为 `emit_box`；
//! - [`generate_with_emitter`] 逐行移植源 `generate`：分组 → 分段计划 → 逐段输出头尾与
//!   标签段（非表格组件仅首页段、表格在输出阶段按 `needPrint` 跳过、表内组件 `$P/$T`
//!   绑定与坐标偏移、`tableTextFirstShow` 仅对 `text` 且非首行跳过）；
//! - 图片辅助把 base64 图片解码为 `DynamicImage` 并最近邻缩放为单色位图字节；
//!   数值辅助提供 `to_dots_round` 与 `line_thickness` 的 Java `Math.round` 语义。
//!
//! 设计意图：公共编排只做组件遍历、数据绑定、坐标换算与分派，不输出任何语言指令；
//! 四种语言生成器只需实现 [`InstructionEmitter`]，从而与源模板方法模式保持一致。

pub mod epl;
pub mod escpos;
pub mod tspl;
pub mod zpl;

use image::DynamicImage;

use crate::crypto::b64_decode_java;
use crate::javacompat::floatdec::add;
use crate::javacompat::floatdec::java_round;
use crate::javacompat::floatdec::mul;
use crate::javacompat::floatdec::sub;
use crate::javacompat::str::java_is_blank;
use crate::print::context::InstructionEnv;
use crate::print::context::PdfPrintContext;
use crate::print::data::PrintData;
use crate::print::data::resolve_text;
use crate::print::model::PrintModel;
use crate::print::model::PrintPanel;
use crate::print::model::should_skip_print;
use crate::print::plan::BorderType;
use crate::print::plan::ComponentGroups;
use crate::print::plan::LabelSegment;
use crate::print::plan::build_segments;
use crate::print::plan::choose_border_type;
use crate::print::plan::divide_by_scale;
use crate::print::plan::group_components;
use crate::print::plan::left_margin;
use crate::print::plan::parse_float_safely;
use crate::print::plan::table_rows;
use crate::print::plan::top_margin;
use tracing::debug;

/// 默认 DPI（`ctx.dpi <= 0` 时使用，对应 ZPL 常见 8 dot/mm 分辨率）。
pub const DEFAULT_DPI: f32 = 203.0;

/// 单色位图二值化阈值：RGB 均值小于该值视为黑色（打印为 1）。
const BW_THRESHOLD: u32 = 128;

/// 指令生成元信息：承载单次生成的面板参数与打印上下文。
///
/// 源实现通过 `LabelContext` 把面板、缩放、DPI 与份数传给子类钩子；Rust 侧收敛为
/// 不可变值对象，避免生成器实例持有可变状态。
#[derive(Debug, Clone, Copy)]
pub struct GenerateMeta<'a> {
    /// 标签模板面板。
    pub panel: &'a PrintPanel,
    /// 有效缩放比例（`paper_scale == 0` 时按 1 处理）。
    pub scale: i32,
    /// 有效 DPI（`ctx.dpi <= 0` 时为 [`DEFAULT_DPI`]）。
    pub dpi: f32,
    /// 打印份数（取 `ctx.copies`，由生成器按语言规则使用）。
    pub copies: i32,
}

/// 指令发射器钩子：各语言生成器实现组件指令格式与坐标单位换算。
///
/// 方法签名与源 `AbstractInstructionGenerator` 的抽象钩子一一对应：`out` 为指令缓冲区，
/// `meta` 替代源 `LabelContext` 提供 dpi/scale/panel/copies，`model` 为当前组件，
/// `x/y/w/h` 已由公共编排换算为目标语言坐标单位。
#[allow(clippy::too_many_arguments)]
pub trait InstructionEmitter {
    /// 输出标签起始指令。
    ///
    /// 形参 `meta`：本次生成的元信息。
    fn emit_header(&self, meta: &GenerateMeta<'_>) -> String;

    /// 输出标签结束指令。
    ///
    /// 形参 `meta`：本次生成的元信息。
    fn emit_footer(&self, meta: &GenerateMeta<'_>) -> String;

    /// 把毫米换算为目标语言坐标单位。
    ///
    /// 形参 `mm`：毫米值；
    /// 形参 `dpi`：当前有效 DPI。
    fn to_dots(&self, mm: f32, dpi: f32) -> i32;

    /// 输出文本组件指令。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `meta`：本次生成的元信息；
    /// 形参 `model`：组件模型；
    /// 形参 `code_text`：已解析的文本内容；
    /// 形参 `x`：左上角 X；
    /// 形参 `y`：左上角 Y；
    /// 形参 `w`：宽度；
    /// 形参 `h`：高度。
    fn emit_text(
        &self,
        out: &mut String,
        meta: &GenerateMeta<'_>,
        model: &PrintModel,
        code_text: &str,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    );

    /// 输出一维条码指令。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `meta`：本次生成的元信息；
    /// 形参 `model`：组件模型；
    /// 形参 `code_text`：编码内容；
    /// 形参 `x`：左上角 X；
    /// 形参 `y`：左上角 Y；
    /// 形参 `w`：宽度；
    /// 形参 `h`：高度。
    fn emit_barcode(
        &self,
        out: &mut String,
        meta: &GenerateMeta<'_>,
        model: &PrintModel,
        code_text: &str,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    );

    /// 输出二维码指令。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `meta`：本次生成的元信息；
    /// 形参 `model`：组件模型；
    /// 形参 `code_text`：编码内容；
    /// 形参 `x`：左上角 X；
    /// 形参 `y`：左上角 Y；
    /// 形参 `w`：宽度；
    /// 形参 `h`：高度。
    fn emit_qrcode(
        &self,
        out: &mut String,
        meta: &GenerateMeta<'_>,
        model: &PrintModel,
        code_text: &str,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    );

    /// 输出线条指令。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `meta`：本次生成的元信息；
    /// 形参 `model`：组件模型；
    /// 形参 `x`：左上角 X；
    /// 形参 `y`：左上角 Y；
    /// 形参 `w`：宽度；
    /// 形参 `h`：高度。
    fn emit_line(
        &self,
        out: &mut String,
        meta: &GenerateMeta<'_>,
        model: &PrintModel,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    );

    /// 输出矩形边框指令。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `meta`：本次生成的元信息；
    /// 形参 `model`：组件模型；
    /// 形参 `x`：左上角 X；
    /// 形参 `y`：左上角 Y；
    /// 形参 `w`：宽度；
    /// 形参 `h`：高度。
    fn emit_box(
        &self,
        out: &mut String,
        meta: &GenerateMeta<'_>,
        model: &PrintModel,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    );

    /// 输出椭圆/圆形指令。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `meta`：本次生成的元信息；
    /// 形参 `model`：组件模型；
    /// 形参 `x`：左上角 X；
    /// 形参 `y`：左上角 Y；
    /// 形参 `w`：宽度；
    /// 形参 `h`：高度。
    fn emit_ellipse(
        &self,
        out: &mut String,
        meta: &GenerateMeta<'_>,
        model: &PrintModel,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    );

    /// 输出图片指令。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `meta`：本次生成的元信息；
    /// 形参 `model`：组件模型；
    /// 形参 `base64`：图片 base64 数据（`image` 组件取 `preValue`，`dynImage` 取解析后文本）；
    /// 形参 `x`：左上角 X；
    /// 形参 `y`：左上角 Y；
    /// 形参 `w`：宽度；
    /// 形参 `h`：高度。
    fn emit_image(
        &self,
        out: &mut String,
        meta: &GenerateMeta<'_>,
        model: &PrintModel,
        base64: &str,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    );

    /// 输出表格单元格边框指令。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `meta`：本次生成的元信息；
    /// 形参 `table_model`：表格组件模型；
    /// 形参 `x`：左上角 X；
    /// 形参 `y`：左上角 Y；
    /// 形参 `w`：宽度；
    /// 形参 `h`：高度；
    /// 形参 `border_type`：边框类型。
    fn emit_table_border(
        &self,
        out: &mut String,
        meta: &GenerateMeta<'_>,
        table_model: &PrintModel,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        border_type: BorderType,
    );

    /// 输出圆角矩形指令：默认简化为普通矩形，子类可覆盖以输出更精确的圆角指令。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `meta`：本次生成的元信息；
    /// 形参 `model`：组件模型；
    /// 形参 `x`：左上角 X；
    /// 形参 `y`：左上角 Y；
    /// 形参 `w`：宽度；
    /// 形参 `h`：高度。
    fn emit_round_rect(
        &self,
        out: &mut String,
        meta: &GenerateMeta<'_>,
        model: &PrintModel,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) {
        self.emit_box(out, meta, model, x, y, w, h);
    }
}

/// 指令语言生成器接口：对已解码的模板面板生成完整指令文本。
pub trait InstructionGenerator {
    /// 生成打印机指令文本。
    ///
    /// 形参 `panel`：标签模板面板；
    /// 形参 `datas`：打印数据行列表，可为空（空数据按一个占位标签处理）；
    /// 形参 `ctx`：打印渲染上下文；
    /// 形参 `env`：指令生成环境（时间与系统参数覆盖）。
    fn generate(
        &self,
        panel: &PrintPanel,
        datas: &[PrintData],
        ctx: &PdfPrintContext,
        env: &InstructionEnv,
    ) -> String;
}

/// 指令语言种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstructionKind {
    /// ZPL（Zebra Programming Language）。
    Zpl,
    /// TSPL（TSC Printer Language）。
    Tspl,
    /// EPL（Eltron Programming Language）。
    Epl,
    /// ESC/POS。
    EscPos,
}

/// 按指令语言分派具体生成器。
///
/// 显式接缝：ZPL、TSPL、EPL 与 ESC/POS 四种语言均已接入；保留 `Option` 返回以便未来
/// 新增语言时由分派层转为内部错误，不使用 `panic!`/`unimplemented!`。
///
/// 形参 `kind`：指令语言；
/// 形参 `panel`：已解码的模板面板；
/// 形参 `datas`：打印数据行；
/// 形参 `ctx`：打印上下文；
/// 形参 `env`：指令生成环境。
pub fn generate_by_kind(
    kind: InstructionKind,
    panel: &PrintPanel,
    datas: &[PrintData],
    ctx: &PdfPrintContext,
    env: &InstructionEnv,
) -> Option<String> {
    match kind {
        InstructionKind::Zpl => Some(zpl::generate_zpl(panel, datas, ctx, env)),
        InstructionKind::Tspl => Some(tspl::generate_tspl(panel, datas, ctx, env)),
        InstructionKind::Epl => Some(epl::generate_epl(panel, datas, ctx, env)),
        InstructionKind::EscPos => Some(escpos::generate_escpos(panel, datas, ctx, env)),
    }
}

/// 使用给定发射器生成完整指令文本，逐行移植源 `AbstractInstructionGenerator.generate`。
///
/// 流程：
/// 1. 计算有效缩放与 DPI（`dpi <= 0` 时取 [`DEFAULT_DPI`]），构造 [`GenerateMeta`]；
/// 2. 按 [`group_components`] 分组并由 [`build_segments`] 构建分段（空数据占位段、空模板兜底段）；
/// 3. 逐段输出 `emit_header + emitLabelSegment + emit_footer`，`currentPage = i + 1`、
///    `totalPage = segments.len()`；
/// 4. 标签段内先输出非表格组件（仅 `draw_non_table_components` 为 true 的首页段），
///    再输出表格段；表格在输出阶段按 `needPrint` 整段跳过，分页计划不受影响。
///
/// 形参 `emitter`：目标语言发射器；
/// 形参 `panel`：标签模板面板；
/// 形参 `datas`：打印数据行列表，可为空；
/// 形参 `ctx`：打印渲染上下文；
/// 形参 `env`：指令生成环境。
pub fn generate_with_emitter<E: InstructionEmitter + ?Sized>(
    emitter: &E,
    panel: &PrintPanel,
    datas: &[PrintData],
    ctx: &PdfPrintContext,
    env: &InstructionEnv,
) -> String {
    let scale = panel.effective_scale();
    let dpi = if ctx.dpi > 0.0 { ctx.dpi } else { DEFAULT_DPI };
    let meta = GenerateMeta {
        panel,
        scale,
        dpi,
        copies: ctx.copies,
    };
    let groups = group_components(panel);
    let segments = build_segments(panel, datas);
    let models = panel.model_list.as_deref().unwrap_or(&[]);
    let total_page = segments.len() as i32;
    let mut out = String::new();
    for (index, segment) in segments.iter().enumerate() {
        let current_page = index as i32 + 1;
        out.push_str(&emitter.emit_header(&meta));
        emit_label_segment(
            emitter,
            &mut out,
            &meta,
            panel,
            models,
            &groups,
            segment,
            datas,
            current_page,
            total_page,
            env,
        );
        out.push_str(&emitter.emit_footer(&meta));
    }
    out
}

/// 输出单个标签分段：非表格组件（仅首页段）+ 表格段。
///
/// 形参 `emitter`：目标语言发射器；
/// 形参 `out`：指令缓冲区；
/// 形参 `meta`：本次生成的元信息；
/// 形参 `panel`：标签模板面板；
/// 形参 `models`：面板组件列表；
/// 形参 `groups`：组件分组；
/// 形参 `segment`：当前分段描述；
/// 形参 `datas`：打印数据行列表；
/// 形参 `current_page`：当前段对应的全局页码（1 基）；
/// 形参 `total_page`：总段数；
/// 形参 `env`：指令生成环境。
#[allow(clippy::too_many_arguments)]
fn emit_label_segment<E: InstructionEmitter + ?Sized>(
    emitter: &E,
    out: &mut String,
    meta: &GenerateMeta<'_>,
    panel: &PrintPanel,
    models: &[PrintModel],
    groups: &ComponentGroups,
    segment: &LabelSegment,
    datas: &[PrintData],
    current_page: i32,
    total_page: i32,
    env: &InstructionEnv,
) {
    // 空 datas 时 datas.get(0) 为 None，对应源 `lc.datas.isEmpty() ? null : get(labelIndex)`。
    let data_object = datas.get(segment.label_index);
    let print_left_mm = left_margin(panel) as f32;
    let print_top_mm = top_margin(panel) as f32;
    if segment.draw_non_table_components {
        let data_map = extract_print_data(data_object);
        for &index in &groups.other {
            if let Some(model) = models.get(index) {
                emit_non_table_component(
                    emitter,
                    out,
                    meta,
                    panel,
                    model,
                    &data_map,
                    print_left_mm,
                    print_top_mm,
                    current_page,
                    total_page,
                    env,
                );
            }
        }
    }
    if groups.table.is_some() {
        emit_table_segment(
            emitter,
            out,
            meta,
            panel,
            models,
            groups,
            segment,
            data_object,
            print_left_mm,
            print_top_mm,
            current_page,
            total_page,
            env,
        );
    }
}

/// 输出单个非表格组件：坐标换算 + `$P{}` 数据绑定 + 类型分发。
///
/// 形参 `emitter`：目标语言发射器；
/// 形参 `out`：指令缓冲区；
/// 形参 `meta`：本次生成的元信息；
/// 形参 `panel`：标签模板面板（提供参数配置）；
/// 形参 `model`：当前组件；
/// 形参 `data_map`：已剔除 `printTableDatas` 的数据源映射；
/// 形参 `print_left_mm`：标签左偏移（mm）；
/// 形参 `print_top_mm`：标签上偏移（mm）；
/// 形参 `current_page`：当前页码；
/// 形参 `total_page`：总页数；
/// 形参 `env`：指令生成环境。
#[allow(clippy::too_many_arguments)]
fn emit_non_table_component<E: InstructionEmitter + ?Sized>(
    emitter: &E,
    out: &mut String,
    meta: &GenerateMeta<'_>,
    panel: &PrintPanel,
    model: &PrintModel,
    data_map: &PrintData,
    print_left_mm: f32,
    print_top_mm: f32,
    current_page: i32,
    total_page: i32,
    env: &InstructionEnv,
) {
    let Some(classify) = model.classify.as_deref() else {
        return;
    };
    let scale = meta.scale;
    let x = to_x(
        emitter,
        meta,
        add(print_left_mm, divide_by_scale(model.left as f32, scale)),
    );
    let y = to_y(
        emitter,
        meta,
        add(print_top_mm, divide_by_scale(model.top as f32, scale)),
    );
    let w = to_dots(emitter, meta, divide_by_scale(model.width as f32, scale));
    let h = to_dots(emitter, meta, divide_by_scale(model.height as f32, scale));
    let code_text = resolve_text(
        panel,
        model,
        Some(data_map),
        false,
        None,
        1,
        current_page,
        total_page,
        env,
    );
    emit_component(emitter, out, meta, model, classify, &code_text, x, y, w, h);
}

/// 按组件类型分发指令输出（公共出口），`table` 不在此分发。
///
/// 分发清单与源 `emitComponent` 一致：`needPrint` 非打印先短路；`text|varText` → 文本；
/// `line` → 线；`box` → 框；`circleRectangle` → 圆角矩形（默认框）；`circle|ellipse` → 椭圆；
/// `breakeLine|arrow` → 线；`image` → 图片（`preValue`）；`dynImage` → 图片（解析后文本）；
/// `qrcode|staticQrcode` → 二维码；`barcode|staticBarcode` → 条码；其余仅 `debug!` 跳过。
///
/// 形参 `emitter`：目标语言发射器；
/// 形参 `out`：指令缓冲区；
/// 形参 `meta`：本次生成的元信息；
/// 形参 `model`：当前组件；
/// 形参 `classify`：组件类型；
/// 形参 `code_text`：已解析的文本内容；
/// 形参 `x`：左上角 X；
/// 形参 `y`：左上角 Y；
/// 形参 `w`：宽度；
/// 形参 `h`：高度。
#[allow(clippy::too_many_arguments)]
fn emit_component<E: InstructionEmitter + ?Sized>(
    emitter: &E,
    out: &mut String,
    meta: &GenerateMeta<'_>,
    model: &PrintModel,
    classify: &str,
    code_text: &str,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
) {
    if should_skip_print(model) {
        return;
    }
    match classify {
        "text" | "varText" => {
            emitter.emit_text(out, meta, model, code_text, x, y, w, h);
        }
        "line" => emitter.emit_line(out, meta, model, x, y, w, h),
        "box" => emitter.emit_box(out, meta, model, x, y, w, h),
        "circleRectangle" => emitter.emit_round_rect(out, meta, model, x, y, w, h),
        "circle" | "ellipse" => emitter.emit_ellipse(out, meta, model, x, y, w, h),
        "breakeLine" | "arrow" => emitter.emit_line(out, meta, model, x, y, w, h),
        "image" => emitter.emit_image(
            out,
            meta,
            model,
            model.pre_value.as_deref().unwrap_or_default(),
            x,
            y,
            w,
            h,
        ),
        "dynImage" => emitter.emit_image(out, meta, model, code_text, x, y, w, h),
        "qrcode" | "staticQrcode" => emitter.emit_qrcode(out, meta, model, code_text, x, y, w, h),
        "barcode" | "staticBarcode" => {
            emitter.emit_barcode(out, meta, model, code_text, x, y, w, h);
        }
        other => debug!("未支持的组件类型，跳过指令输出：{other}"),
    }
}

/// 输出表格分段：表头边框+表头组件、每行边框+详情组件。
///
/// 几何推导对齐源 `emitTableSegment`：首页以表格顶部为基准，溢出页以标签顶部为基准；
/// 表头行取 `rows[table_row_start]`（越界时为空行）；数据行逐行累加 `detailHMm`；
/// `needPrint` 非打印的表格整段跳过，但分页计划不受影响。
///
/// 形参 `emitter`：目标语言发射器；
/// 形参 `out`：指令缓冲区；
/// 形参 `meta`：本次生成的元信息；
/// 形参 `panel`：标签模板面板；
/// 形参 `models`：面板组件列表；
/// 形参 `groups`：组件分组；
/// 形参 `segment`：当前分段描述；
/// 形参 `data_object`：当前标签原始数据；
/// 形参 `print_left_mm`：标签左偏移（mm）；
/// 形参 `print_top_mm`：标签上偏移（mm）；
/// 形参 `current_page`：当前页码；
/// 形参 `total_page`：总页数；
/// 形参 `env`：指令生成环境。
#[allow(clippy::too_many_arguments)]
fn emit_table_segment<E: InstructionEmitter + ?Sized>(
    emitter: &E,
    out: &mut String,
    meta: &GenerateMeta<'_>,
    panel: &PrintPanel,
    models: &[PrintModel],
    groups: &ComponentGroups,
    segment: &LabelSegment,
    data_object: Option<&PrintData>,
    print_left_mm: f32,
    print_top_mm: f32,
    current_page: i32,
    total_page: i32,
    env: &InstructionEnv,
) {
    let Some(table_model) = groups.table.and_then(|index| models.get(index)) else {
        return;
    };
    if should_skip_print(table_model) {
        return;
    }
    let rows = table_rows(data_object);
    let total_rows = rows.len();
    let scale = meta.scale;
    let header_h_mm = divide_by_scale(parse_float_safely(table_model.pre_value.as_deref()), scale);
    let detail_h_mm = sub(
        divide_by_scale(table_model.height as f32, scale),
        header_h_mm,
    );
    let table_top_mm = add(print_top_mm, divide_by_scale(table_model.top as f32, scale));
    let table_top_rel_mm = divide_by_scale(table_model.top as f32, scale);
    // 表头/首行顶部：首页以表格顶部为基准，溢出页以标签顶部为基准。
    let base_top_mm = if segment.seg_page == 1 {
        table_top_mm
    } else {
        print_top_mm
    };
    let first_row_top_mm = if segment.draw_table_header {
        add(base_top_mm, header_h_mm)
    } else {
        base_top_mm
    };
    let x_dot = to_x(
        emitter,
        meta,
        add(
            print_left_mm,
            divide_by_scale(table_model.left as f32, scale),
        ),
    );
    let w_dot = to_dots(
        emitter,
        meta,
        divide_by_scale(table_model.width as f32, scale),
    );
    let header_h_dot = to_dots(emitter, meta, header_h_mm);
    let detail_h_dot = to_dots(emitter, meta, detail_h_mm);

    if segment.draw_table_header {
        emitter.emit_table_border(
            out,
            meta,
            table_model,
            x_dot,
            to_y(emitter, meta, base_top_mm),
            w_dot,
            header_h_dot,
            BorderType::FourLine,
        );
        let header_row = rows
            .get(segment.table_row_start)
            .cloned()
            .unwrap_or_default();
        let data_map = extract_print_data(data_object);
        for &header_index in &groups.header {
            if let Some(header_model) = models.get(header_index) {
                emit_table_component(
                    emitter,
                    out,
                    meta,
                    panel,
                    header_model,
                    Some(&header_row),
                    &data_map,
                    print_left_mm,
                    base_top_mm,
                    table_top_rel_mm,
                    header_h_mm,
                    true,
                    current_page,
                    total_page,
                    segment.table_sort_base,
                    env,
                );
            }
        }
    }

    let data_map = extract_print_data(data_object);
    let seg_len = segment
        .table_row_end
        .saturating_sub(segment.table_row_start);
    let mut row_top_mm = first_row_top_mm;
    for r in segment.table_row_start..segment.table_row_end {
        if r >= total_rows {
            break;
        }
        let local_idx = r - segment.table_row_start;
        let table_sort = segment.table_sort_base + local_idx as i32;
        let border_type = choose_border_type(panel, segment, local_idx, seg_len);
        emitter.emit_table_border(
            out,
            meta,
            table_model,
            x_dot,
            to_y(emitter, meta, row_top_mm),
            w_dot,
            detail_h_dot,
            border_type,
        );
        let Some(row_data) = rows.get(r) else {
            break;
        };
        for &detail_index in &groups.detail {
            if let Some(detail_model) = models.get(detail_index) {
                // tableTextFirstShow=1 的文本组件仅首行（全局行号 r==0）显示。
                if detail_model.classify.as_deref() == Some("text")
                    && detail_model.table_text_first_show == Some(1)
                    && r > 0
                {
                    continue;
                }
                let component_top_mm = add(
                    first_row_top_mm,
                    mul((r - segment.table_row_start) as f32, detail_h_mm),
                );
                emit_table_component(
                    emitter,
                    out,
                    meta,
                    panel,
                    detail_model,
                    Some(row_data),
                    &data_map,
                    print_left_mm,
                    component_top_mm,
                    table_top_rel_mm,
                    header_h_mm,
                    false,
                    current_page,
                    total_page,
                    table_sort,
                    env,
                );
            }
        }
        row_top_mm = add(row_top_mm, detail_h_mm);
    }
}

/// 输出表格内组件（表头/详情单元格）：`$T{}` 表格数据绑定 + 坐标按表格段几何偏移。
///
/// 形参 `emitter`：目标语言发射器；
/// 形参 `out`：指令缓冲区；
/// 形参 `meta`：本次生成的元信息；
/// 形参 `panel`：标签模板面板（提供参数配置）；
/// 形参 `model`：表格内组件模型；
/// 形参 `table_row`：当前行表格数据，可为 `None`；
/// 形参 `data_map`：已剔除 `printTableDatas` 的数据源映射；
/// 形参 `print_left_mm`：标签左偏移（mm）；
/// 形参 `base_top_mm`：组件基准顶部绝对 Y（mm）；
/// 形参 `table_top_rel_mm`：表格顶部相对标签的 Y（mm）；
/// 形参 `header_h_mm`：表头高度（mm）；
/// 形参 `is_header_cell`：是否表头组件；
/// 形参 `current_page`：当前页码；
/// 形参 `total_page`：总页数；
/// 形参 `table_sort`：表格行序号；
/// 形参 `env`：指令生成环境。
#[allow(clippy::too_many_arguments)]
fn emit_table_component<E: InstructionEmitter + ?Sized>(
    emitter: &E,
    out: &mut String,
    meta: &GenerateMeta<'_>,
    panel: &PrintPanel,
    model: &PrintModel,
    table_row: Option<&PrintData>,
    data_map: &PrintData,
    print_left_mm: f32,
    base_top_mm: f32,
    table_top_rel_mm: f32,
    header_h_mm: f32,
    is_header_cell: bool,
    current_page: i32,
    total_page: i32,
    table_sort: i32,
    env: &InstructionEnv,
) {
    let Some(classify) = model.classify.as_deref() else {
        return;
    };
    let scale = meta.scale;
    let top_mm = divide_by_scale(model.top as f32, scale);
    // 组件相对表格的纵向偏移：表头以表格顶部为基准，详情以「表格顶部+表头高」为基准。
    let rel_top_mm = if is_header_cell {
        sub(top_mm, table_top_rel_mm)
    } else {
        sub(sub(top_mm, table_top_rel_mm), header_h_mm)
    };
    let x = to_x(
        emitter,
        meta,
        add(print_left_mm, divide_by_scale(model.left as f32, scale)),
    );
    let y = to_y(emitter, meta, add(base_top_mm, rel_top_mm));
    let w = to_dots(emitter, meta, divide_by_scale(model.width as f32, scale));
    let h = to_dots(emitter, meta, divide_by_scale(model.height as f32, scale));
    let code_text = resolve_text(
        panel,
        model,
        Some(data_map),
        true,
        table_row,
        table_sort,
        current_page,
        total_page,
        env,
    );
    emit_component(emitter, out, meta, model, classify, &code_text, x, y, w, h);
}

/// 从原始数据对象分离普通打印数据（剔除 `printTableDatas`）。
///
/// 对齐源 `extractPrintData`：`printTableDatas` 由表格单独处理，不混入普通 `$P{}` 数据源。
///
/// 形参 `data_object`：当前标签原始数据，可为 `None`。
fn extract_print_data(data_object: Option<&PrintData>) -> PrintData {
    let mut result = PrintData::new();
    if let Some(row) = data_object {
        for (key, value) in row {
            if key != "printTableDatas" {
                result.insert(key.clone(), value.clone());
            }
        }
    }
    result
}

/// X 坐标换算（mm → 目标单位）。
///
/// 形参 `emitter`：目标语言发射器；
/// 形参 `meta`：本次生成的元信息；
/// 形参 `mm`：毫米值。
fn to_x<E: InstructionEmitter + ?Sized>(emitter: &E, meta: &GenerateMeta<'_>, mm: f32) -> i32 {
    emitter.to_dots(mm, meta.dpi)
}

/// Y 坐标换算（mm → 目标单位）。
///
/// 形参 `emitter`：目标语言发射器；
/// 形参 `meta`：本次生成的元信息；
/// 形参 `mm`：毫米值。
fn to_y<E: InstructionEmitter + ?Sized>(emitter: &E, meta: &GenerateMeta<'_>, mm: f32) -> i32 {
    emitter.to_dots(mm, meta.dpi)
}

/// 尺寸换算（mm → 目标单位）。
///
/// 形参 `emitter`：目标语言发射器；
/// 形参 `meta`：本次生成的元信息；
/// 形参 `mm`：毫米值。
fn to_dots<E: InstructionEmitter + ?Sized>(emitter: &E, meta: &GenerateMeta<'_>, mm: f32) -> i32 {
    emitter.to_dots(mm, meta.dpi)
}

/// 毫米换算为目标语言坐标单位（对齐源 `Math.round(mm * dpi / 25.4F)`）。
///
/// 形参 `mm`：毫米值；
/// 形参 `dpi`：当前 DPI。
pub fn to_dots_round(mm: f32, dpi: f32) -> i32 {
    java_round(mm * dpi / 25.4_f32)
}

/// 计算边框/线条线宽（目标单位 dot），对齐源 `lineThickness`。
///
/// `border_width > 0` 时按 `border_width * dpi / 72` 四舍五入并至少为 1；否则恒为 1。
///
/// 形参 `dpi`：当前 DPI；
/// 形参 `border_width`：边框宽度（像素）。
pub fn line_thickness(dpi: f32, border_width: i32) -> i32 {
    if border_width > 0 {
        java_round(border_width as f32 * dpi / 72.0_f32).max(1)
    } else {
        1
    }
}

/// 解码图片 base64 数据为标准图片对象。
///
/// 对齐源 `Base64.getDecoder().decode` + `ImageIO.read`：空白串、非法 base64 或无法识别的
/// 图片格式均返回 `None`（源实现静默跳过或告警跳过，不抛错）。
///
/// 形参 `data`：图片 base64 文本。
pub fn decode_base64_image(data: &str) -> Option<DynamicImage> {
    if java_is_blank(data) {
        return None;
    }
    let bytes = b64_decode_java(data).ok()?;
    image::load_from_memory(&bytes).ok()
}

/// 将图片最近邻缩放到目标尺寸并转为单色位图字节（每像素 1 bit，黑色=1，MSB 优先）。
///
/// 目标尺寸按 `max(1, target_w) × max(1, target_h)` 取整；源像素按目标像素中心采样
/// `src = floor((x + 0.5) * src / dst)`，与 Java2D `Graphics2D.drawImage` 的
/// `NEAREST_NEIGHBOR` 行为一致（JDK 25 实测：3→2 取源 0、2，2→1 取源 1，2→3 取 0、1、1）。
/// 空源图（任一维为 0）直接返回空字节与 `bytesPerRow = 0`，不访问像素、不 panic。
/// 灰度按 `getRGB` 的 RGB 通道均值取整，小于 128 视为黑色；透明通道按 RGB 通道取值
/// （测试使用不透明 PNG）。
///
/// 形参 `img`：原始图片；
/// 形参 `target_w`：目标宽度（坐标单位）；
/// 形参 `target_h`：目标高度（坐标单位）。
/// 返回：按行打包的位图字节与每行字节数 `bytesPerRow = (w + 7) / 8`。
pub fn scale_to_mono_hex(img: &DynamicImage, target_w: i32, target_h: i32) -> (Vec<u8>, usize) {
    let target_w = target_w.max(1) as u32;
    let target_h = target_h.max(1) as u32;
    let rgb = img.to_rgb8();
    let src_w = rgb.width();
    let src_h = rgb.height();
    if src_w == 0 || src_h == 0 {
        return (Vec::new(), 0);
    }
    let bytes_per_row = (target_w as usize).div_ceil(8);
    let mut bytes = vec![0u8; bytes_per_row * target_h as usize];
    for y in 0..target_h {
        // 目标像素中心采样：src = floor((2*y + 1) * src_h / (2 * target_h))。
        let src_y = ((2 * u64::from(y) + 1) * u64::from(src_h) / (2 * u64::from(target_h)))
            .min(u64::from(src_h - 1)) as u32;
        for x in 0..target_w {
            let src_x = ((2 * u64::from(x) + 1) * u64::from(src_w) / (2 * u64::from(target_w)))
                .min(u64::from(src_w - 1)) as u32;
            let pixel = rgb.get_pixel(src_x, src_y);
            let gray = (u32::from(pixel[0]) + u32::from(pixel[1]) + u32::from(pixel[2])) / 3;
            if gray < BW_THRESHOLD {
                let byte_index = y as usize * bytes_per_row + (x as usize) / 8;
                let bit = 7 - (x % 8);
                bytes[byte_index] |= 1 << bit;
            }
        }
    }
    (bytes, bytes_per_row)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::io::Cursor;
    use std::slice::from_ref;

    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use chrono::NaiveDate;
    use image::{DynamicImage, ImageFormat, Rgb, RgbImage};
    use serde_json::json;

    use super::{
        DEFAULT_DPI, GenerateMeta, InstructionEmitter, decode_base64_image, generate_with_emitter,
        line_thickness, scale_to_mono_hex, to_dots_round,
    };
    use crate::print::context::{InstructionEnv, PdfPrintContext};
    use crate::print::data::PrintData;
    use crate::print::model::{PrintAttribute, PrintModel, PrintPanel};
    use crate::print::plan::{BorderType, build_segments};

    /// 记录到的发射器调用。
    #[derive(Debug, Clone, PartialEq)]
    enum RecordedCall {
        /// 标签头（附带元信息关键字段）。
        Header {
            /// 有效 DPI。
            dpi: f32,
            /// 有效缩放。
            scale: i32,
            /// 打印份数。
            copies: i32,
        },
        /// 标签尾。
        Footer,
        /// 文本组件。
        Text {
            /// 组件类型。
            classify: Option<String>,
            /// 解析后文本。
            code_text: String,
            /// 左上角 X。
            x: i32,
            /// 左上角 Y。
            y: i32,
            /// 宽度。
            w: i32,
            /// 高度。
            h: i32,
        },
        /// 条码组件。
        Barcode {
            /// 编码内容。
            code_text: String,
            /// 左上角 X。
            x: i32,
            /// 左上角 Y。
            y: i32,
            /// 宽度。
            w: i32,
            /// 高度。
            h: i32,
        },
        /// 二维码组件。
        Qrcode {
            /// 编码内容。
            code_text: String,
            /// 左上角 X。
            x: i32,
            /// 左上角 Y。
            y: i32,
            /// 宽度。
            w: i32,
            /// 高度。
            h: i32,
        },
        /// 线条组件。
        Line {
            /// 左上角 X。
            x: i32,
            /// 左上角 Y。
            y: i32,
            /// 宽度。
            w: i32,
            /// 高度。
            h: i32,
        },
        /// 矩形组件。
        Box {
            /// 左上角 X。
            x: i32,
            /// 左上角 Y。
            y: i32,
            /// 宽度。
            w: i32,
            /// 高度。
            h: i32,
        },
        /// 椭圆组件。
        Ellipse {
            /// 左上角 X。
            x: i32,
            /// 左上角 Y。
            y: i32,
            /// 宽度。
            w: i32,
            /// 高度。
            h: i32,
        },
        /// 图片组件。
        Image {
            /// 图片 base64 数据。
            base64: String,
            /// 左上角 X。
            x: i32,
            /// 左上角 Y。
            y: i32,
            /// 宽度。
            w: i32,
            /// 高度。
            h: i32,
        },
        /// 表格边框。
        TableBorder {
            /// 左上角 X。
            x: i32,
            /// 左上角 Y。
            y: i32,
            /// 宽度。
            w: i32,
            /// 高度。
            h: i32,
            /// 边框类型。
            border_type: BorderType,
        },
    }

    /// 测试用记录发射器：不输出真实指令，只记录调用与关键参数。
    struct RecordingEmitter {
        /// 已记录调用。
        calls: RefCell<Vec<RecordedCall>>,
    }

    impl RecordingEmitter {
        /// 创建空记录发射器。
        fn new() -> Self {
            Self {
                calls: RefCell::new(Vec::new()),
            }
        }

        /// 取出已记录调用列表。
        fn calls(&self) -> Vec<RecordedCall> {
            self.calls.borrow().clone()
        }
    }

    impl InstructionEmitter for RecordingEmitter {
        fn emit_header(&self, meta: &GenerateMeta<'_>) -> String {
            self.calls.borrow_mut().push(RecordedCall::Header {
                dpi: meta.dpi,
                scale: meta.scale,
                copies: meta.copies,
            });
            "H\n".to_owned()
        }

        fn emit_footer(&self, _meta: &GenerateMeta<'_>) -> String {
            self.calls.borrow_mut().push(RecordedCall::Footer);
            "F\n".to_owned()
        }

        fn to_dots(&self, mm: f32, dpi: f32) -> i32 {
            to_dots_round(mm, dpi)
        }

        fn emit_text(
            &self,
            _out: &mut String,
            _meta: &GenerateMeta<'_>,
            model: &PrintModel,
            code_text: &str,
            x: i32,
            y: i32,
            w: i32,
            h: i32,
        ) {
            self.calls.borrow_mut().push(RecordedCall::Text {
                classify: model.classify.clone(),
                code_text: code_text.to_owned(),
                x,
                y,
                w,
                h,
            });
        }

        fn emit_barcode(
            &self,
            _out: &mut String,
            _meta: &GenerateMeta<'_>,
            _model: &PrintModel,
            code_text: &str,
            x: i32,
            y: i32,
            w: i32,
            h: i32,
        ) {
            self.calls.borrow_mut().push(RecordedCall::Barcode {
                code_text: code_text.to_owned(),
                x,
                y,
                w,
                h,
            });
        }

        fn emit_qrcode(
            &self,
            _out: &mut String,
            _meta: &GenerateMeta<'_>,
            _model: &PrintModel,
            code_text: &str,
            x: i32,
            y: i32,
            w: i32,
            h: i32,
        ) {
            self.calls.borrow_mut().push(RecordedCall::Qrcode {
                code_text: code_text.to_owned(),
                x,
                y,
                w,
                h,
            });
        }

        fn emit_line(
            &self,
            _out: &mut String,
            _meta: &GenerateMeta<'_>,
            _model: &PrintModel,
            x: i32,
            y: i32,
            w: i32,
            h: i32,
        ) {
            self.calls
                .borrow_mut()
                .push(RecordedCall::Line { x, y, w, h });
        }

        fn emit_box(
            &self,
            _out: &mut String,
            _meta: &GenerateMeta<'_>,
            _model: &PrintModel,
            x: i32,
            y: i32,
            w: i32,
            h: i32,
        ) {
            self.calls
                .borrow_mut()
                .push(RecordedCall::Box { x, y, w, h });
        }

        fn emit_ellipse(
            &self,
            _out: &mut String,
            _meta: &GenerateMeta<'_>,
            _model: &PrintModel,
            x: i32,
            y: i32,
            w: i32,
            h: i32,
        ) {
            self.calls
                .borrow_mut()
                .push(RecordedCall::Ellipse { x, y, w, h });
        }

        fn emit_image(
            &self,
            _out: &mut String,
            _meta: &GenerateMeta<'_>,
            _model: &PrintModel,
            base64: &str,
            x: i32,
            y: i32,
            w: i32,
            h: i32,
        ) {
            self.calls.borrow_mut().push(RecordedCall::Image {
                base64: base64.to_owned(),
                x,
                y,
                w,
                h,
            });
        }

        fn emit_table_border(
            &self,
            _out: &mut String,
            _meta: &GenerateMeta<'_>,
            _table_model: &PrintModel,
            x: i32,
            y: i32,
            w: i32,
            h: i32,
            border_type: BorderType,
        ) {
            self.calls.borrow_mut().push(RecordedCall::TableBorder {
                x,
                y,
                w,
                h,
                border_type,
            });
        }
    }

    /// 只记录 `emit_round_rect` 的发射器，用于验证圆角矩形分发。
    struct RoundRectEmitter {
        /// 记录到的圆角矩形坐标。
        calls: RefCell<Vec<(i32, i32, i32, i32)>>,
    }

    impl InstructionEmitter for RoundRectEmitter {
        fn emit_header(&self, _meta: &GenerateMeta<'_>) -> String {
            String::new()
        }

        fn emit_footer(&self, _meta: &GenerateMeta<'_>) -> String {
            String::new()
        }

        fn to_dots(&self, mm: f32, dpi: f32) -> i32 {
            to_dots_round(mm, dpi)
        }

        fn emit_text(
            &self,
            _out: &mut String,
            _meta: &GenerateMeta<'_>,
            _model: &PrintModel,
            _code_text: &str,
            _x: i32,
            _y: i32,
            _w: i32,
            _h: i32,
        ) {
        }

        fn emit_barcode(
            &self,
            _out: &mut String,
            _meta: &GenerateMeta<'_>,
            _model: &PrintModel,
            _code_text: &str,
            _x: i32,
            _y: i32,
            _w: i32,
            _h: i32,
        ) {
        }

        fn emit_qrcode(
            &self,
            _out: &mut String,
            _meta: &GenerateMeta<'_>,
            _model: &PrintModel,
            _code_text: &str,
            _x: i32,
            _y: i32,
            _w: i32,
            _h: i32,
        ) {
        }

        fn emit_line(
            &self,
            _out: &mut String,
            _meta: &GenerateMeta<'_>,
            _model: &PrintModel,
            _x: i32,
            _y: i32,
            _w: i32,
            _h: i32,
        ) {
        }

        fn emit_box(
            &self,
            _out: &mut String,
            _meta: &GenerateMeta<'_>,
            _model: &PrintModel,
            _x: i32,
            _y: i32,
            _w: i32,
            _h: i32,
        ) {
        }

        fn emit_ellipse(
            &self,
            _out: &mut String,
            _meta: &GenerateMeta<'_>,
            _model: &PrintModel,
            _x: i32,
            _y: i32,
            _w: i32,
            _h: i32,
        ) {
        }

        fn emit_image(
            &self,
            _out: &mut String,
            _meta: &GenerateMeta<'_>,
            _model: &PrintModel,
            _base64: &str,
            _x: i32,
            _y: i32,
            _w: i32,
            _h: i32,
        ) {
        }

        fn emit_table_border(
            &self,
            _out: &mut String,
            _meta: &GenerateMeta<'_>,
            _table_model: &PrintModel,
            _x: i32,
            _y: i32,
            _w: i32,
            _h: i32,
            _border_type: BorderType,
        ) {
        }

        fn emit_round_rect(
            &self,
            _out: &mut String,
            _meta: &GenerateMeta<'_>,
            _model: &PrintModel,
            x: i32,
            y: i32,
            w: i32,
            h: i32,
        ) {
            self.calls.borrow_mut().push((x, y, w, h));
        }
    }

    /// 固定指令环境：2026-01-02 03:04:05（东八区）与空系统参数。
    fn fixed_env() -> InstructionEnv {
        InstructionEnv {
            now: NaiveDate::from_ymd_opt(2026, 1, 2)
                .and_then(|date| date.and_hms_opt(3, 4, 5))
                .expect("测试时间字面量应合法"),
            tz_offset_seconds: 8 * 3600,
            sys_params: BTreeMap::new(),
        }
    }

    /// 构造带左边距/上边距的面板属性。
    ///
    /// 形参 `left`：左边距（mm）；
    /// 形参 `top`：上边距（mm）。
    fn print_attribute(left: i32, top: i32) -> PrintAttribute {
        PrintAttribute {
            print_left_margin: Some(left),
            print_top_margin: Some(top),
            ..PrintAttribute::default()
        }
    }

    /// 构造标准几何组件（left=10, top=20, width=30, height=40）。
    ///
    /// 形参 `classify`：组件类型；
    /// 形参 `code_text`：组件文本。
    fn positioned(classify: &str, code_text: &str) -> PrintModel {
        PrintModel {
            classify: Some(classify.to_owned()),
            code_text: Some(code_text.to_owned()),
            left: 10,
            top: 20,
            width: 30,
            height: 40,
            ..PrintModel::default()
        }
    }

    /// 构造保持键序的数据行。
    ///
    /// 形参 `entries`：按键序给出的键值对。
    fn data(entries: Vec<(&str, serde_json::Value)>) -> PrintData {
        let mut map = PrintData::new();
        for (key, value) in entries {
            map.insert(key.to_owned(), value);
        }
        map
    }

    #[test]
    fn should_dispatch_component_types_like_source() {
        let mut image = positioned("image", "ignored");
        image.pre_value = Some("BASE64".to_owned());
        let mut dyn_image = positioned("dynImage", "$P{name}");
        dyn_image.pre_value = Some("ignored".to_owned());
        let mut skipped = positioned("text", "12345跳过");
        skipped.need_print = Some("N".to_owned());
        let mut blank_need_print = positioned("text", "12345空白");
        blank_need_print.need_print = Some(" ".to_owned());
        let no_classify = PrintModel {
            classify: None,
            code_text: Some("12345x".to_owned()),
            ..PrintModel::default()
        };
        let models = vec![
            positioned("text", "12345abc"),
            positioned("varText", "$P{name}"),
            positioned("line", ""),
            positioned("box", ""),
            positioned("circleRectangle", ""),
            positioned("circle", ""),
            positioned("ellipse", ""),
            positioned("breakeLine", ""),
            positioned("arrow", ""),
            image,
            dyn_image,
            positioned("qrcode", "$P{name}"),
            positioned("staticQrcode", "$P{name}"),
            positioned("barcode", "$P{name}"),
            positioned("staticBarcode", "$P{name}"),
            positioned("mystery", "ignored"),
            no_classify,
            skipped,
            blank_need_print,
            positioned("varText", "$P{printTableDatas}"),
        ];
        let panel = PrintPanel {
            model_list: Some(models),
            ..PrintPanel::default()
        };
        let row = data(vec![
            ("name", json!("N")),
            ("printTableDatas", json!([{"a": 1}])),
        ]);
        let emitter = RecordingEmitter::new();
        let output = generate_with_emitter(
            &emitter,
            &panel,
            &[row],
            &PdfPrintContext::create_default(),
            &fixed_env(),
        );
        assert_eq!(output, "H\nF\n");

        let geometry = |x: i32, y: i32, w: i32, h: i32| (x, y, w, h);
        let (x, y, w, h) = geometry(80, 160, 240, 320);
        assert_eq!(
            emitter.calls(),
            vec![
                RecordedCall::Header {
                    dpi: DEFAULT_DPI,
                    scale: 1,
                    copies: 1,
                },
                RecordedCall::Text {
                    classify: Some("text".to_owned()),
                    code_text: "abc".to_owned(),
                    x,
                    y,
                    w,
                    h,
                },
                RecordedCall::Text {
                    classify: Some("varText".to_owned()),
                    code_text: "N".to_owned(),
                    x,
                    y,
                    w,
                    h,
                },
                RecordedCall::Line { x, y, w, h },
                RecordedCall::Box { x, y, w, h },
                // circleRectangle 走默认 emit_round_rect → emit_box。
                RecordedCall::Box { x, y, w, h },
                RecordedCall::Ellipse { x, y, w, h },
                RecordedCall::Ellipse { x, y, w, h },
                RecordedCall::Line { x, y, w, h },
                RecordedCall::Line { x, y, w, h },
                RecordedCall::Image {
                    base64: "BASE64".to_owned(),
                    x,
                    y,
                    w,
                    h,
                },
                RecordedCall::Image {
                    base64: "N".to_owned(),
                    x,
                    y,
                    w,
                    h,
                },
                RecordedCall::Qrcode {
                    code_text: "N".to_owned(),
                    x,
                    y,
                    w,
                    h,
                },
                // staticQrcode/staticBarcode 不做 $P{} 替换。
                RecordedCall::Qrcode {
                    code_text: "$P{name}".to_owned(),
                    x,
                    y,
                    w,
                    h,
                },
                RecordedCall::Barcode {
                    code_text: "N".to_owned(),
                    x,
                    y,
                    w,
                    h,
                },
                RecordedCall::Barcode {
                    code_text: "$P{name}".to_owned(),
                    x,
                    y,
                    w,
                    h,
                },
                // needPrint 空白的文本正常输出；未识别类型、classify=None 与 N 跳过。
                RecordedCall::Text {
                    classify: Some("text".to_owned()),
                    code_text: "空白".to_owned(),
                    x,
                    y,
                    w,
                    h,
                },
                // printTableDatas 不进入普通数据源，占位符被清理为空串。
                RecordedCall::Text {
                    classify: Some("varText".to_owned()),
                    code_text: String::new(),
                    x,
                    y,
                    w,
                    h,
                },
                RecordedCall::Footer,
            ]
        );

        // circleRectangle 分发到 emit_round_rect 钩子。
        let emitter = RoundRectEmitter {
            calls: RefCell::new(Vec::new()),
        };
        let panel = PrintPanel {
            model_list: Some(vec![positioned("circleRectangle", "")]),
            ..PrintPanel::default()
        };
        generate_with_emitter(
            &emitter,
            &panel,
            &[],
            &PdfPrintContext::create_default(),
            &fixed_env(),
        );
        assert_eq!(*emitter.calls.borrow(), vec![(80, 160, 240, 320)]);
    }

    #[test]
    fn should_generate_placeholder_segment_when_datas_empty() {
        let panel = PrintPanel {
            model_list: Some(vec![positioned(
                "varText",
                "$P{currentPage}/$P{totalPage}|$P{name}",
            )]),
            ..PrintPanel::default()
        };
        let emitter = RecordingEmitter::new();
        let output = generate_with_emitter(
            &emitter,
            &panel,
            &[],
            &PdfPrintContext::create_default(),
            &fixed_env(),
        );
        assert_eq!(output, "H\nF\n");
        assert_eq!(
            emitter.calls(),
            vec![
                RecordedCall::Header {
                    dpi: DEFAULT_DPI,
                    scale: 1,
                    copies: 1,
                },
                RecordedCall::Text {
                    classify: Some("varText".to_owned()),
                    code_text: "1/1|".to_owned(),
                    x: 80,
                    y: 160,
                    w: 240,
                    h: 320,
                },
                RecordedCall::Footer,
            ]
        );

        // 多条数据：每数据一个分段，currentPage 递增、totalPage 为段数。
        let emitter = RecordingEmitter::new();
        let rows = [
            data(vec![("name", json!("A"))]),
            data(vec![("name", json!("B"))]),
        ];
        let output = generate_with_emitter(
            &emitter,
            &panel,
            &rows,
            &PdfPrintContext::create_default(),
            &fixed_env(),
        );
        assert_eq!(output, "H\nF\nH\nF\n");
        let calls = emitter.calls();
        assert_eq!(calls.len(), 6);
        assert_eq!(
            calls[1],
            RecordedCall::Text {
                classify: Some("varText".to_owned()),
                code_text: "1/2|A".to_owned(),
                x: 80,
                y: 160,
                w: 240,
                h: 320,
            }
        );
        assert_eq!(
            calls[4],
            RecordedCall::Text {
                classify: Some("varText".to_owned()),
                code_text: "2/2|B".to_owned(),
                x: 80,
                y: 160,
                w: 240,
                h: 320,
            }
        );

        // 空模板（无组件）也输出一个兜底分段。
        let emitter = RecordingEmitter::new();
        let output = generate_with_emitter(
            &emitter,
            &PrintPanel::default(),
            &[],
            &PdfPrintContext::create_default(),
            &fixed_env(),
        );
        assert_eq!(output, "H\nF\n");
        assert_eq!(emitter.calls().len(), 2);
    }

    #[test]
    fn should_emit_table_segments_with_header_detail_and_offsets() {
        let table = PrintModel {
            classify: Some("table".to_owned()),
            left: 10,
            top: 10,
            width: 80,
            height: 50,
            pre_value: Some("10".to_owned()),
            ..PrintModel::default()
        };
        let header_text = PrintModel {
            classify: Some("text".to_owned()),
            left: 12,
            top: 12,
            width: 30,
            height: 8,
            code_text: Some("12345表头A".to_owned()),
            ..PrintModel::default()
        };
        let header_var = PrintModel {
            classify: Some("varText".to_owned()),
            left: 45,
            top: 12,
            width: 30,
            height: 8,
            code_text: Some("$T{col2}".to_owned()),
            ..PrintModel::default()
        };
        let detail_var = PrintModel {
            classify: Some("varText".to_owned()),
            left: 12,
            top: 25,
            width: 30,
            height: 8,
            code_text: Some("$P{currentPage}/$P{totalPage}/$P{tableSort}/$T{col1}".to_owned()),
            in_table: true,
            ..PrintModel::default()
        };
        let detail_text = PrintModel {
            classify: Some("text".to_owned()),
            left: 45,
            top: 25,
            width: 30,
            height: 8,
            code_text: Some("12345$T{col2}".to_owned()),
            in_table: true,
            ..PrintModel::default()
        };
        let detail_first_text = PrintModel {
            classify: Some("text".to_owned()),
            left: 12,
            top: 35,
            width: 30,
            height: 8,
            code_text: Some("12345首行".to_owned()),
            in_table: true,
            table_text_first_show: Some(1),
            ..PrintModel::default()
        };
        let detail_first_var = PrintModel {
            classify: Some("varText".to_owned()),
            left: 12,
            top: 35,
            width: 30,
            height: 8,
            code_text: Some("$T{col1}".to_owned()),
            in_table: true,
            table_text_first_show: Some(1),
            ..PrintModel::default()
        };
        let other = PrintModel {
            classify: Some("text".to_owned()),
            left: 5,
            top: 2,
            width: 20,
            height: 5,
            code_text: Some("12345页眉".to_owned()),
            ..PrintModel::default()
        };
        let panel = PrintPanel {
            paper_height: 100.0,
            print_attribute: Some(print_attribute(0, 0)),
            model_list: Some(vec![
                table,
                header_text,
                header_var,
                detail_var,
                detail_text,
                detail_first_text,
                detail_first_var,
                other,
            ]),
            ..PrintPanel::default()
        };
        let row = data(vec![
            ("name", json!("ignore")),
            (
                "printTableDatas",
                json!([
                    {"col1": "v0", "col2": "甲"},
                    {"col1": "v1", "col2": "乙"},
                    {"col1": "v2", "col2": "丙"}
                ]),
            ),
        ]);
        let emitter = RecordingEmitter::new();
        let output = generate_with_emitter(
            &emitter,
            &panel,
            &[row],
            &PdfPrintContext::create_default(),
            &fixed_env(),
        );
        assert_eq!(output, "H\nF\nH\nF\n");

        let text_call = |classify: &str, code_text: &str, x: i32, y: i32| RecordedCall::Text {
            classify: Some(classify.to_owned()),
            code_text: code_text.to_owned(),
            x,
            y,
            w: 240,
            h: 64,
        };
        let border = |y: i32, h: i32, border_type: BorderType| RecordedCall::TableBorder {
            x: 80,
            y,
            w: 639,
            h,
            border_type,
        };
        let calls = emitter.calls();
        assert_eq!(
            calls,
            vec![
                RecordedCall::Header {
                    dpi: DEFAULT_DPI,
                    scale: 1,
                    copies: 1,
                },
                // 其它非表格组件仅在首页段输出（text 截去 5 码元前缀并清理）。
                RecordedCall::Text {
                    classify: Some("text".to_owned()),
                    code_text: "页眉".to_owned(),
                    x: 40,
                    y: 16,
                    w: 160,
                    h: 40,
                },
                border(80, 80, BorderType::FourLine),
                // 表头组件：表格内 text 原样输出，varText 用首行数据绑定 $T。
                text_call("text", "12345表头A", 96, 96),
                text_call("varText", "甲", 360, 96),
                // 数据行 0：首行四线，tableSort=1。
                border(160, 320, BorderType::FourLine),
                text_call("varText", "1/2/1/v0", 96, 200),
                text_call("text", "12345$T{col2}", 360, 200),
                text_call("text", "12345首行", 96, 280),
                text_call("varText", "v0", 96, 280),
                // 数据行 1：三线，tableSort=2；tableTextFirstShow 的 text 在 r>0 跳过，
                // 非 text 组件不跳过。
                border(480, 320, BorderType::ThreeLine),
                text_call("varText", "1/2/2/v1", 96, 519),
                text_call("text", "12345$T{col2}", 360, 519),
                text_call("varText", "v1", 96, 599),
                RecordedCall::Footer,
                // 溢出页：不画表头与非表格组件，首行以标签顶部为基准。
                RecordedCall::Header {
                    dpi: DEFAULT_DPI,
                    scale: 1,
                    copies: 1,
                },
                border(0, 320, BorderType::FourLine),
                text_call("varText", "2/2/3/v2", 96, 40),
                text_call("text", "12345$T{col2}", 360, 40),
                text_call("varText", "v2", 96, 120),
                RecordedCall::Footer,
            ]
        );
    }

    #[test]
    fn should_handle_table_without_rows_and_header_hidden() {
        let table = PrintModel {
            classify: Some("table".to_owned()),
            left: 10,
            top: 10,
            width: 80,
            height: 30,
            pre_value: Some("8".to_owned()),
            ..PrintModel::default()
        };
        let header_var = PrintModel {
            classify: Some("varText".to_owned()),
            left: 12,
            top: 11,
            width: 30,
            height: 6,
            code_text: Some("$T{h}".to_owned()),
            ..PrintModel::default()
        };
        let other = PrintModel {
            classify: Some("text".to_owned()),
            left: 5,
            top: 2,
            width: 20,
            height: 5,
            code_text: Some("12345其他".to_owned()),
            ..PrintModel::default()
        };
        let panel = PrintPanel {
            paper_height: 100.0,
            print_attribute: Some(print_attribute(0, 0)),
            model_list: Some(vec![table, header_var, other]),
            ..PrintPanel::default()
        };
        let emitter = RecordingEmitter::new();
        generate_with_emitter(
            &emitter,
            &panel,
            &[PrintData::new()],
            &PdfPrintContext::create_default(),
            &fixed_env(),
        );
        assert_eq!(
            emitter.calls(),
            vec![
                RecordedCall::Header {
                    dpi: DEFAULT_DPI,
                    scale: 1,
                    copies: 1,
                },
                RecordedCall::Text {
                    classify: Some("text".to_owned()),
                    code_text: "其他".to_owned(),
                    x: 40,
                    y: 16,
                    w: 160,
                    h: 40,
                },
                RecordedCall::TableBorder {
                    x: 80,
                    y: 80,
                    w: 639,
                    h: 64,
                    border_type: BorderType::FourLine,
                },
                // 无表格行时表头行是空 Map，$T 被清理为空串。
                RecordedCall::Text {
                    classify: Some("varText".to_owned()),
                    code_text: String::new(),
                    x: 96,
                    y: 88,
                    w: 240,
                    h: 48,
                },
                RecordedCall::Footer,
            ]
        );

        // 首页隐藏表头：无行分段仍占一段，但不画表头边框与表头组件。
        let hidden = PrintPanel {
            first_page_table_head_hidden: 1,
            ..panel
        };
        let emitter = RecordingEmitter::new();
        generate_with_emitter(
            &emitter,
            &hidden,
            &[PrintData::new()],
            &PdfPrintContext::create_default(),
            &fixed_env(),
        );
        assert_eq!(
            emitter.calls(),
            vec![
                RecordedCall::Header {
                    dpi: DEFAULT_DPI,
                    scale: 1,
                    copies: 1,
                },
                RecordedCall::Text {
                    classify: Some("text".to_owned()),
                    code_text: "其他".to_owned(),
                    x: 40,
                    y: 16,
                    w: 160,
                    h: 40,
                },
                RecordedCall::Footer,
            ]
        );
    }

    #[test]
    fn should_use_scale_dpi_and_margins_in_meta_and_coordinates() {
        let panel = PrintPanel {
            paper_scale: 2,
            print_attribute: Some(print_attribute(3, 4)),
            model_list: Some(vec![positioned("text", "12345X")]),
            ..PrintPanel::default()
        };
        let ctx =
            PdfPrintContext::new(300.0, Default::default(), 2, false, false).expect("上下文应合法");
        let emitter = RecordingEmitter::new();
        generate_with_emitter(&emitter, &panel, &[], &ctx, &fixed_env());
        assert_eq!(
            emitter.calls(),
            vec![
                RecordedCall::Header {
                    dpi: 300.0,
                    scale: 2,
                    copies: 2,
                },
                RecordedCall::Text {
                    classify: Some("text".to_owned()),
                    code_text: "X".to_owned(),
                    x: 94,
                    y: 165,
                    w: 177,
                    h: 236,
                },
                RecordedCall::Footer,
            ]
        );

        // 兜底：paperScale=0 按 1、dpi=0 按 203；printAttribute=None 边距按 0。
        let fallback = PrintPanel {
            paper_scale: 0,
            print_attribute: None,
            model_list: Some(vec![positioned("text", "12345Y")]),
            ..PrintPanel::default()
        };
        let emitter = RecordingEmitter::new();
        generate_with_emitter(
            &emitter,
            &fallback,
            &[],
            &PdfPrintContext::create_default(),
            &fixed_env(),
        );
        assert_eq!(
            emitter.calls(),
            vec![
                RecordedCall::Header {
                    dpi: DEFAULT_DPI,
                    scale: 1,
                    copies: 1,
                },
                RecordedCall::Text {
                    classify: Some("text".to_owned()),
                    code_text: "Y".to_owned(),
                    x: 80,
                    y: 160,
                    w: 240,
                    h: 320,
                },
                RecordedCall::Footer,
            ]
        );
    }

    #[test]
    fn should_skip_table_and_components_by_need_print() {
        let table = PrintModel {
            classify: Some("table".to_owned()),
            left: 10,
            top: 10,
            width: 80,
            height: 40,
            pre_value: Some("8".to_owned()),
            need_print: Some("N".to_owned()),
            ..PrintModel::default()
        };
        let header_var = PrintModel {
            classify: Some("varText".to_owned()),
            left: 12,
            top: 11,
            width: 30,
            height: 6,
            code_text: Some("$T{h}".to_owned()),
            ..PrintModel::default()
        };
        let detail_var = PrintModel {
            classify: Some("varText".to_owned()),
            left: 12,
            top: 20,
            width: 30,
            height: 6,
            code_text: Some("$T{c1}".to_owned()),
            in_table: true,
            ..PrintModel::default()
        };
        let other = |top: i32, need_print: Option<&str>, code_text: &str| PrintModel {
            classify: Some("text".to_owned()),
            left: 5,
            top,
            width: 40,
            height: 8,
            code_text: Some(code_text.to_owned()),
            need_print: need_print.map(str::to_owned),
            ..PrintModel::default()
        };
        let models = vec![
            table,
            header_var,
            detail_var,
            other(55, None, "12345默认打印"),
            other(65, Some(" "), "12345空白打印"),
            other(75, Some("y"), "12345小写跳过"),
            other(85, Some("N"), "12345N跳过"),
        ];
        let panel = PrintPanel {
            paper_height: 100.0,
            print_attribute: Some(print_attribute(0, 0)),
            model_list: Some(models),
            ..PrintPanel::default()
        };
        let data = data(vec![("printTableDatas", json!([{"c1": "v", "h": "H"}]))]);

        // needPrint 跳过只发生在输出阶段，分页计划不变。
        let mut print_panel = panel.clone();
        if let Some(models) = print_panel.model_list.as_mut() {
            models[0].need_print = None;
        }
        assert_eq!(
            build_segments(&panel, from_ref(&data)),
            build_segments(&print_panel, from_ref(&data))
        );

        let emitter = RecordingEmitter::new();
        generate_with_emitter(
            &emitter,
            &panel,
            &[data],
            &PdfPrintContext::create_default(),
            &fixed_env(),
        );
        assert_eq!(
            emitter.calls(),
            vec![
                RecordedCall::Header {
                    dpi: DEFAULT_DPI,
                    scale: 1,
                    copies: 1,
                },
                RecordedCall::Text {
                    classify: Some("text".to_owned()),
                    code_text: "默认打印".to_owned(),
                    x: 40,
                    y: 440,
                    w: 320,
                    h: 64,
                },
                RecordedCall::Text {
                    classify: Some("text".to_owned()),
                    code_text: "空白打印".to_owned(),
                    x: 40,
                    y: 519,
                    w: 320,
                    h: 64,
                },
                RecordedCall::Footer,
            ]
        );
    }

    #[test]
    fn should_compute_dots_and_line_thickness_like_source() {
        assert_eq!(to_dots_round(0.0, 203.0), 0);
        assert_eq!(to_dots_round(10.0, 203.0), 80);
        assert_eq!(to_dots_round(25.4, 203.0), 203);
        assert_eq!(to_dots_round(1.0, 300.0), 12);
        assert_eq!(to_dots_round(f32::NAN, 203.0), 0);
        assert_eq!(to_dots_round(-1.0, 25.4), -1);

        assert_eq!(line_thickness(203.0, 0), 1);
        assert_eq!(line_thickness(203.0, -1), 1);
        assert_eq!(line_thickness(203.0, 1), 3);
        assert_eq!(line_thickness(203.0, 2), 6);
        assert_eq!(line_thickness(300.0, 1), 4);
        assert_eq!(line_thickness(f32::NAN, 1), 1);
    }

    #[test]
    fn should_decode_base64_image_and_scale_to_mono() {
        // 2×2 图片：左上/右下黑，右上/左下白。
        let mut image = RgbImage::new(2, 2);
        image.put_pixel(0, 0, Rgb([0, 0, 0]));
        image.put_pixel(1, 0, Rgb([255, 255, 255]));
        image.put_pixel(0, 1, Rgb([255, 255, 255]));
        image.put_pixel(1, 1, Rgb([0, 0, 0]));
        let dynamic = DynamicImage::ImageRgb8(image);
        let mut cursor = Cursor::new(Vec::new());
        dynamic
            .write_to(&mut cursor, ImageFormat::Png)
            .expect("PNG 编码应成功");
        let base64 = STANDARD.encode(cursor.into_inner());

        let decoded = decode_base64_image(&base64).expect("合法 PNG 应可解码");
        assert_eq!((decoded.width(), decoded.height()), (2, 2));
        assert!(decode_base64_image("").is_none());
        assert!(decode_base64_image("   ").is_none());
        assert!(decode_base64_image("not-base64!!").is_none());
        assert!(decode_base64_image("aGVsbG8=").is_none());

        // 原尺寸：每行 1 字节，MSB 优先（黑=1）。
        let (bytes, bpr) = scale_to_mono_hex(&decoded, 2, 2);
        assert_eq!(bpr, 1);
        assert_eq!(bytes, vec![0x80, 0x40]);

        // 最近邻放大到 10×2：源像素 x=0..4 取黑/白、x=5..9 取白/黑，每行 2 字节。
        let (bytes, bpr) = scale_to_mono_hex(&decoded, 10, 2);
        assert_eq!(bpr, 2);
        assert_eq!(bytes, vec![0xF8, 0x00, 0x07, 0xC0]);

        // 目标尺寸 0 按 1 处理；2→1 中心采样取源 (1,1)（黑）。
        let (bytes, bpr) = scale_to_mono_hex(&decoded, 0, 0);
        assert_eq!(bpr, 1);
        assert_eq!(bytes, vec![0x80]);

        // 区分性向量（Java2D 中心采样）：
        // 2→1 取源 x=1（白）→ 0x00；块采样取 x=0（黑）会得到 0x80。
        let mut row = RgbImage::new(2, 1);
        row.put_pixel(0, 0, Rgb([0, 0, 0]));
        row.put_pixel(1, 0, Rgb([255, 255, 255]));
        let row = DynamicImage::ImageRgb8(row);
        assert_eq!(scale_to_mono_hex(&row, 1, 1), (vec![0x00], 1));

        // 3→2 取源 x=0、2（均黑）→ 0b1100_0000；块采样取 0、1 会得到 0x80。
        let mut row = RgbImage::new(3, 1);
        row.put_pixel(0, 0, Rgb([0, 0, 0]));
        row.put_pixel(1, 0, Rgb([255, 255, 255]));
        row.put_pixel(2, 0, Rgb([0, 0, 0]));
        let row = DynamicImage::ImageRgb8(row);
        assert_eq!(scale_to_mono_hex(&row, 2, 1), (vec![0xC0], 1));

        // 2→3 放大取源 0、1、1（黑、白、白）→ 仅 x=0 置位 0x80。
        let mut row = RgbImage::new(2, 1);
        row.put_pixel(0, 0, Rgb([0, 0, 0]));
        row.put_pixel(1, 0, Rgb([255, 255, 255]));
        let row = DynamicImage::ImageRgb8(row);
        assert_eq!(scale_to_mono_hex(&row, 3, 1), (vec![0x80], 1));

        // 纵向同样按中心采样：3→2 取源 y=0、2（均黑）→ 两行 0x80。
        let mut column = RgbImage::new(1, 3);
        column.put_pixel(0, 0, Rgb([0, 0, 0]));
        column.put_pixel(0, 1, Rgb([255, 255, 255]));
        column.put_pixel(0, 2, Rgb([0, 0, 0]));
        let column = DynamicImage::ImageRgb8(column);
        assert_eq!(scale_to_mono_hex(&column, 1, 2), (vec![0x80, 0x80], 1));

        // 0 维源图早退：返回空字节与 bytesPerRow=0，不 panic。
        let empty = DynamicImage::ImageRgb8(RgbImage::new(0, 0));
        assert_eq!(scale_to_mono_hex(&empty, 4, 4), (Vec::new(), 0));
    }
}
