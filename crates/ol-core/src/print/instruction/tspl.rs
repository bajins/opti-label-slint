//! TSPL 指令生成器：对齐源 `TsplInstructionGenerator`。
//!
//! 核心逻辑：
//! - [`TsplGenerator`] 实现 [`InstructionGenerator`]，委托公共编排 [`generate_with_emitter`]；
//! - `TsplEmitter` 实现 [`InstructionEmitter`]，按 TSPL 语法输出文本、条码、二维码、线条、
//!   矩形、椭圆、图片与表格边框指令；
//! - 头尾 `SIZE {宽},{高}\nDIRECTION 1\nCLS\n` 与 `PRINT {copies}\n`：SIZE 取面板纸宽/高
//!   毫米经 [`format_mm`] 格式化（整数值去 `.0`，非有限值按 `0`），份数按源 `resolveCopies`
//!   口径 `copies <= 0 ? 1 : copies`；两者均来自 [`GenerateMeta`]，生成器不持有可变状态；
//! - 文本多行按 `\n` 拆分逐行输出（Y 递增字高），文本/条码/二维码数据经 [`escape_text`]
//!   转义反斜杠与双引号；
//! - 图片 base64 解码后经共享 helper 最近邻缩放为单色位图并转大写十六进制。
//!
//! 设计意图：生成器不持有状态，输出只依赖传入的面板、数据、上下文与环境，保证同一输入的
//! 字节级确定性；每个分段重复输出 `SIZE...CLS` 与 `PRINT` 包裹。

use std::fmt::Write;

use crate::javacompat::floatdec::java_float_to_string;
use crate::javacompat::floatdec::java_round;
use crate::javacompat::str::java_is_blank;
use crate::print::context::InstructionEnv;
use crate::print::context::PdfPrintContext;
use crate::print::data::PrintData;
use crate::print::instruction::GenerateMeta;
use crate::print::instruction::InstructionEmitter;
use crate::print::instruction::InstructionGenerator;
use crate::print::instruction::decode_base64_image;
use crate::print::instruction::generate_with_emitter;
use crate::print::instruction::line_thickness;
use crate::print::instruction::scale_to_mono_hex;
use crate::print::instruction::to_dots_round;
use crate::print::model::PrintModel;
use crate::print::model::PrintPanel;
use crate::print::plan::BorderType;
use crate::print::plan::divide_by_scale;

/// 默认字号（pt），模板未指定或非正时使用。
const DEFAULT_FONT_SIZE: f32 = 10.0;

/// 默认条码窄模块宽度（dot）。
const DEFAULT_BAR_NARROW_WIDTH: i32 = 2;

/// 默认条码宽窄比。
const DEFAULT_BAR_RATIO: i32 = 2;

/// 默认中文字体名（TSPL 位图字体，保证中文可印）。
const TSPL_FONT: &str = "SIMPLIFIED CHINESE";

/// TSPL 指令生成器。
#[derive(Debug, Clone, Copy, Default)]
pub struct TsplGenerator;

/// 生成 TSPL 指令文本。
///
/// 对齐源 `TsplInstructionGenerator.generate`：经公共编排逐段输出
/// `SIZE/DIRECTION/CLS`、组件指令与 `PRINT`。
///
/// 形参 `panel`：标签模板面板；
/// 形参 `datas`：打印数据行列表，可为空；
/// 形参 `ctx`：打印渲染上下文；
/// 形参 `env`：指令生成环境。
pub fn generate_tspl(
    panel: &PrintPanel,
    datas: &[PrintData],
    ctx: &PdfPrintContext,
    env: &InstructionEnv,
) -> String {
    TsplGenerator.generate(panel, datas, ctx, env)
}

impl InstructionGenerator for TsplGenerator {
    fn generate(
        &self,
        panel: &PrintPanel,
        datas: &[PrintData],
        ctx: &PdfPrintContext,
        env: &InstructionEnv,
    ) -> String {
        generate_with_emitter(&TsplEmitter, panel, datas, ctx, env)
    }
}

/// TSPL 指令发射器：实现源 `TsplInstructionGenerator` 的各项组件指令钩子。
struct TsplEmitter;

impl InstructionEmitter for TsplEmitter {
    /// 标签起始指令：`SIZE {宽},{高}\nDIRECTION 1\nCLS\n`。
    ///
    /// SIZE 取面板纸宽/高（非 `printAttribute`），经 [`format_mm`] 格式化。
    ///
    /// 形参 `meta`：本次生成的元信息（提供面板纸宽/高）。
    fn emit_header(&self, meta: &GenerateMeta<'_>) -> String {
        format!(
            "SIZE {},{}\nDIRECTION 1\nCLS\n",
            format_mm(meta.panel.paper_width),
            format_mm(meta.panel.paper_height)
        )
    }

    /// 标签结束指令：`PRINT {copies}\n`，份数按 [`resolve_copies`] 口径解析。
    ///
    /// 形参 `meta`：本次生成的元信息（提供上下文份数）。
    fn emit_footer(&self, meta: &GenerateMeta<'_>) -> String {
        format!("PRINT {}\n", resolve_copies(meta.copies))
    }

    /// 毫米换算为 TSPL dot：`Math.round(mm * dpi / 25.4)`。
    ///
    /// 形参 `mm`：毫米值；
    /// 形参 `dpi`：当前有效 DPI。
    fn to_dots(&self, mm: f32, dpi: f32) -> i32 {
        to_dots_round(mm, dpi)
    }

    /// 输出文本组件指令：`TEXT x,y,"SIMPLIFIED CHINESE",字号,旋转,"文本"`。
    ///
    /// 字号 pt 按 `fontSize/scale*dpi/72` 换算为 dot（至少 1）；多行按 `\n` 拆分逐行输出，
    /// 每行 Y 递增一个字高；数据经 [`escape_text`] 转义反斜杠与双引号。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `meta`：本次生成的元信息（提供缩放与 DPI）；
    /// 形参 `model`：组件模型（字号与旋转角度）；
    /// 形参 `code_text`：已解析的文本内容，空串时静默跳过；
    /// 形参 `x`：左上角 X（dot）；
    /// 形参 `y`：左上角 Y（dot）；
    /// 形参 `_w`：宽度（dot，TSPL 文本宽度由字体决定，不参与输出）；
    /// 形参 `_h`：高度（dot，不参与输出）。
    #[allow(clippy::too_many_arguments)]
    fn emit_text(
        &self,
        out: &mut String,
        meta: &GenerateMeta<'_>,
        model: &PrintModel,
        code_text: &str,
        x: i32,
        y: i32,
        _w: i32,
        _h: i32,
    ) {
        if code_text.is_empty() {
            return;
        }
        // 字号 pt -> dot：fontSize/scale * dpi / 72，至少 1 dot。
        let font_size_pt = if model.font_size > 0.0 {
            model.font_size
        } else {
            DEFAULT_FONT_SIZE
        };
        let font_height =
            java_round(divide_by_scale(font_size_pt, meta.scale) * meta.dpi / 72.0_f32).max(1);
        let rotation = model.rotate;
        // 多行拆分：TSPL TEXT 不支持换行，每行独立输出，Y 递增字高（保留尾部空行）。
        for (index, line) in code_text.split('\n').enumerate() {
            let line_y = y + index as i32 * font_height;
            let _ = writeln!(
                out,
                "TEXT {x},{line_y},\"{TSPL_FONT}\",{font_height},{rotation},\"{}\"",
                escape_text(line)
            );
        }
    }

    /// 输出一维条码指令：`BARCODE x,y,"类型",高度,0,旋转,2,2,"数据"`。
    ///
    /// 高度优先取 `codeHeight`（按缩放除以 scale 后换算 dot），否则取组件高度 `h`，均至少 1。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `meta`：本次生成的元信息（提供缩放与 DPI）；
    /// 形参 `model`：组件模型（条码格式、`codeHeight` 与旋转角度）；
    /// 形参 `code_text`：编码内容，空串时静默跳过；
    /// 形参 `x`：左上角 X（dot）；
    /// 形参 `y`：左上角 Y（dot）；
    /// 形参 `_w`：宽度（dot，TSPL 条码宽度由窄宽与宽窄比决定，不参与输出）；
    /// 形参 `h`：高度（dot）。
    #[allow(clippy::too_many_arguments)]
    fn emit_barcode(
        &self,
        out: &mut String,
        meta: &GenerateMeta<'_>,
        model: &PrintModel,
        code_text: &str,
        x: i32,
        y: i32,
        _w: i32,
        h: i32,
    ) {
        if code_text.is_empty() {
            return;
        }
        let bar_height = if model.code_height > 0 {
            to_dots_round(
                divide_by_scale(model.code_height as f32, meta.scale),
                meta.dpi,
            )
            .max(1)
        } else {
            h.max(1)
        };
        let barcode_type = barcode_type(model.code_format.as_deref());
        let rotation = model.rotate;
        let _ = writeln!(
            out,
            "BARCODE {x},{y},\"{barcode_type}\",{bar_height},0,{rotation},{DEFAULT_BAR_NARROW_WIDTH},{DEFAULT_BAR_RATIO},\"{}\"",
            escape_text(code_text)
        );
    }

    /// 输出二维码指令：`QRCODE x,y,ECC,单元宽,2,旋转,0,"数据"`。
    ///
    /// 单元宽度按宽度估算（每模块约 10 dot）并夹取在 1–10；纠错等级经
    /// [`map_qr_error_level`] 映射。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `meta`：本次生成的元信息（TSPL 二维码不二次换算）；
    /// 形参 `model`：组件模型（纠错等级与旋转角度）；
    /// 形参 `code_text`：编码内容，空串时静默跳过；
    /// 形参 `x`：左上角 X（dot）；
    /// 形参 `y`：左上角 Y（dot）；
    /// 形参 `w`：宽度（dot，用于估算单元宽度）；
    /// 形参 `_h`：高度（dot，不参与输出）。
    #[allow(clippy::too_many_arguments)]
    fn emit_qrcode(
        &self,
        out: &mut String,
        _meta: &GenerateMeta<'_>,
        model: &PrintModel,
        code_text: &str,
        x: i32,
        y: i32,
        w: i32,
        _h: i32,
    ) {
        if code_text.is_empty() {
            return;
        }
        let cell_width = (w / 10).clamp(1, 10);
        let ecc = map_qr_error_level(model.qr_error_level.as_deref());
        let rotation = model.rotate;
        let _ = writeln!(
            out,
            "QRCODE {x},{y},{ecc},{cell_width},2,{rotation},0,\"{}\"",
            escape_text(code_text)
        );
    }

    /// 输出线条指令：`p` 为垂直线（`BAR x,y,线宽,高`），其余（含斜线）为水平线
    /// （`BAR x,y,宽,线宽`）。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `meta`：本次生成的元信息（提供 DPI）；
    /// 形参 `model`：组件模型（方向 `codeFormat` 与线宽）；
    /// 形参 `x`：左上角 X（dot）；
    /// 形参 `y`：左上角 Y（dot）；
    /// 形参 `w`：宽度（dot）；
    /// 形参 `h`：高度（dot）。
    fn emit_line(
        &self,
        out: &mut String,
        meta: &GenerateMeta<'_>,
        model: &PrintModel,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) {
        let thickness = line_thickness(meta.dpi, model.border_width);
        match model.code_format.as_deref() {
            // 垂直线：宽度为线宽，高度为组件高。
            Some("p") => emit_vertical_bar(out, x, y, h, thickness),
            // 水平线及斜线（TSPL 无斜线原生指令，近似为水平 BAR）。
            _ => emit_horizontal_bar(out, x, y, w, thickness),
        }
    }

    /// 输出矩形边框指令：`BOX x,y,宽,高,线宽`，宽高至少 1。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `meta`：本次生成的元信息（提供 DPI）；
    /// 形参 `model`：组件模型（线宽）；
    /// 形参 `x`：左上角 X（dot）；
    /// 形参 `y`：左上角 Y（dot）；
    /// 形参 `w`：宽度（dot）；
    /// 形参 `h`：高度（dot）。
    fn emit_box(
        &self,
        out: &mut String,
        meta: &GenerateMeta<'_>,
        model: &PrintModel,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) {
        let thickness = line_thickness(meta.dpi, model.border_width);
        let _ = writeln!(out, "BOX {x},{y},{},{},{thickness}", w.max(1), h.max(1));
    }

    /// 输出椭圆/圆形指令：`ellipse` 用 `ELLIPSE`，其余（`circle`）用 `CIRCLE`
    /// 且直径取宽高较小者（均至少 1）。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `meta`：本次生成的元信息（提供 DPI）；
    /// 形参 `model`：组件模型（类型与线宽）；
    /// 形参 `x`：左上角 X（dot）；
    /// 形参 `y`：左上角 Y（dot）；
    /// 形参 `w`：宽度（dot）；
    /// 形参 `h`：高度（dot）。
    fn emit_ellipse(
        &self,
        out: &mut String,
        meta: &GenerateMeta<'_>,
        model: &PrintModel,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) {
        let thickness = line_thickness(meta.dpi, model.border_width);
        if model.classify.as_deref() == Some("ellipse") {
            let _ = writeln!(out, "ELLIPSE {x},{y},{},{},{thickness}", w.max(1), h.max(1));
        } else {
            let diameter = w.min(h).max(1);
            let _ = writeln!(out, "CIRCLE {x},{y},{diameter},{thickness}");
        }
    }

    /// 输出图片指令：base64 解码 → 最近邻缩放为单色位图 → `BITMAP x,y,宽,高,0,十六进制`。
    ///
    /// 空白 base64、`needPrint` 非 `Y`、非法 base64 或图片解码失败均静默跳过。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `_meta`：本次生成的元信息（TSPL 位图不二次换算）；
    /// 形参 `model`：组件模型（`needPrint` 判定）；
    /// 形参 `base64`：图片 base64 数据；
    /// 形参 `x`：左上角 X（dot）；
    /// 形参 `y`：左上角 Y（dot）；
    /// 形参 `w`：宽度（dot）；
    /// 形参 `h`：高度（dot）。
    #[allow(clippy::too_many_arguments)]
    fn emit_image(
        &self,
        out: &mut String,
        _meta: &GenerateMeta<'_>,
        model: &PrintModel,
        base64: &str,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) {
        if java_is_blank(base64) {
            return;
        }
        // needPrint 默认 Y，空白归一为 Y；仅 Y 实际输出。
        if let Some(need_print) = model.need_print.as_deref()
            && !java_is_blank(need_print)
            && need_print != "Y"
        {
            return;
        }
        let Some(image) = decode_base64_image(base64) else {
            return;
        };
        let target_w = w.max(1);
        let target_h = h.max(1);
        let (bytes, _) = scale_to_mono_hex(&image, target_w, target_h);
        let mut hex = String::with_capacity(bytes.len() * 2);
        for byte in &bytes {
            let _ = write!(hex, "{byte:02X}");
        }
        let _ = writeln!(out, "BITMAP {x},{y},{target_w},{target_h},0,{hex}");
    }

    /// 输出表格单元格边框指令：四线用 `BOX`，其余用 `BAR` 组合。
    ///
    /// 三线为左/右/下，无底为顶/左/右，仅左右为左右；`BAR` 的长度与线宽分别按
    /// `max(1)` 处理（与源 `emitVerticalBar`/`emitHorizontalBar` 一致）。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `meta`：本次生成的元信息（提供 DPI）；
    /// 形参 `table_model`：表格组件模型（线宽）；
    /// 形参 `x`：左上角 X（dot）；
    /// 形参 `y`：左上角 Y（dot）；
    /// 形参 `w`：宽度（dot）；
    /// 形参 `h`：高度（dot）；
    /// 形参 `border_type`：边框类型。
    #[allow(clippy::too_many_arguments)]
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
    ) {
        let thickness = line_thickness(meta.dpi, table_model.border_width);
        let right = x.saturating_add(w);
        let bottom = y.saturating_add(h);
        match border_type {
            // 四线矩形：直接 BOX。
            BorderType::FourLine => {
                let _ = writeln!(out, "BOX {x},{y},{},{},{thickness}", w.max(1), h.max(1));
            }
            // 左、右、下三线（无上边）。
            BorderType::ThreeLine => {
                emit_vertical_bar(out, x, y, h, thickness);
                emit_vertical_bar(out, right, y, h, thickness);
                emit_horizontal_bar(out, x, bottom, w, thickness);
            }
            // 上、左、右三线（无下边）。
            BorderType::NoBottom => {
                emit_horizontal_bar(out, x, y, w, thickness);
                emit_vertical_bar(out, x, y, h, thickness);
                emit_vertical_bar(out, right, y, h, thickness);
            }
            // 仅左右两线（其余值默认同此）。
            BorderType::OnlyLeftRight => {
                emit_vertical_bar(out, x, y, h, thickness);
                emit_vertical_bar(out, right, y, h, thickness);
            }
        }
    }
}

/// 输出水平 `BAR` 指令（宽×线宽），宽至少 1。
///
/// 形参 `out`：指令缓冲区；
/// 形参 `x`：左上角 X；
/// 形参 `y`：左上角 Y；
/// 形参 `w`：宽度（dot）；
/// 形参 `thickness`：线宽（dot）。
fn emit_horizontal_bar(out: &mut String, x: i32, y: i32, w: i32, thickness: i32) {
    let _ = writeln!(out, "BAR {x},{y},{},{thickness}", w.max(1));
}

/// 输出垂直 `BAR` 指令（线宽×高），高至少 1。
///
/// 形参 `out`：指令缓冲区；
/// 形参 `x`：左上角 X；
/// 形参 `y`：左上角 Y；
/// 形参 `h`：高度（dot）；
/// 形参 `thickness`：线宽（dot）。
fn emit_vertical_bar(out: &mut String, x: i32, y: i32, h: i32, thickness: i32) {
    let _ = writeln!(out, "BAR {x},{y},{thickness},{}", h.max(1));
}

/// 格式化毫米值：整数值去 `.0`，非有限值按 `0`。
///
/// 对齐源 `formatMm`：`Infinity`/`NaN` 输出 `0`；`mm == Math.floor(mm)` 时按 `(int) mm`
/// 输出整数（Rust `as i32` 与 Java 同为饱和转换）；其余按 Java `Float.toString` 输出。
///
/// 形参 `mm`：毫米值。
fn format_mm(mm: f32) -> String {
    if mm.is_nan() || mm.is_infinite() {
        return "0".to_owned();
    }
    if mm == mm.floor() {
        return (mm as i32).to_string();
    }
    java_float_to_string(mm)
}

/// 解析打印份数：对齐源 `resolveCopies`，`copies <= 0` 按 1。
///
/// 形参 `copies`：上下文份数。
fn resolve_copies(copies: i32) -> i32 {
    if copies <= 0 { 1 } else { copies }
}

/// 转义 TSPL 字符串数据：先转义反斜杠 `\`→`\\`，再转义双引号 `"`→`\"`。
///
/// 对齐源 `escapeText`：只处理反斜杠与双引号，换行等其他字符原样保留。
///
/// 形参 `text`：原始文本。
fn escape_text(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}

/// 映射条码格式为 TSPL 类型字符串。
///
/// 映射：`EAN_13`→`EAN13`、`CODE_39`→`39`、`EAN_8`→`EAN8`、`UPC_A`→`UPCA`、`ITF`→`ITF`，
/// 其余（含 `CODE_128` 与 `None`）默认 `128`。
///
/// 形参 `code_format`：条码格式字符串。
fn barcode_type(code_format: Option<&str>) -> &'static str {
    match code_format {
        Some("EAN_13") => "EAN13",
        Some("CODE_39") => "39",
        Some("EAN_8") => "EAN8",
        Some("UPC_A") => "UPCA",
        Some("ITF") => "ITF",
        _ => "128",
    }
}

/// 映射二维码纠错等级为 TSPL 代码：`H`/`L`/`M` 原值，其余（含 `None`）默认 `Q`。
///
/// 形参 `level`：纠错等级字符串。
fn map_qr_error_level(level: Option<&str>) -> &'static str {
    match level {
        Some("H") => "H",
        Some("L") => "L",
        Some("M") => "M",
        _ => "Q",
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::Cursor;

    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use chrono::NaiveDate;
    use image::DynamicImage;
    use image::ImageFormat;
    use image::Rgb;
    use image::RgbImage;
    use serde_json::Value;

    use super::{
        TsplEmitter, TsplGenerator, barcode_type, escape_text, format_mm, generate_tspl,
        map_qr_error_level, resolve_copies,
    };
    use crate::print::context::InstructionEnv;
    use crate::print::context::PageOrientation;
    use crate::print::context::PdfPrintContext;
    use crate::print::data::PrintData;
    use crate::print::instruction::GenerateMeta;
    use crate::print::instruction::InstructionEmitter;
    use crate::print::instruction::InstructionGenerator;
    use crate::print::model::PrintAttribute;
    use crate::print::model::PrintModel;
    use crate::print::model::PrintPanel;
    use crate::print::plan::BorderType;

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

    /// 构造 100×100mm、缩放 1、边距 0 的基础面板。
    ///
    /// 形参 `models`：组件列表。
    fn base_panel(models: Vec<PrintModel>) -> PrintPanel {
        PrintPanel {
            paper_width: 100.0,
            paper_height: 100.0,
            paper_scale: 1,
            print_attribute: Some(PrintAttribute {
                print_left_margin: Some(0),
                print_top_margin: Some(0),
                ..PrintAttribute::default()
            }),
            model_list: Some(models),
            model_parameter_list: Some(Vec::new()),
            ..PrintPanel::default()
        }
    }

    /// 构造带 1px 黑色边框的基础图形组件。
    ///
    /// 形参 `classify`：组件类型；
    /// 形参 `left`：左偏移（mm）；
    /// 形参 `top`：顶偏移（mm）；
    /// 形参 `width`：宽度（mm）；
    /// 形参 `height`：高度（mm）。
    fn base_shape(classify: &str, left: i32, top: i32, width: i32, height: i32) -> PrintModel {
        PrintModel {
            classify: Some(classify.to_owned()),
            left,
            top,
            width,
            height,
            border: true,
            border_width: 1,
            border_color: Some("#000000".to_owned()),
            border_line_solid: true,
            ..PrintModel::default()
        }
    }

    /// 构造文本组件（6pt、左对齐、含 5 字符前缀）。
    ///
    /// 形参 `left`：左偏移（mm）；
    /// 形参 `top`：顶偏移（mm）；
    /// 形参 `width`：宽度（mm）；
    /// 形参 `height`：高度（mm）；
    /// 形参 `code_text`：组件文本。
    fn text_model(left: i32, top: i32, width: i32, height: i32, code_text: &str) -> PrintModel {
        PrintModel {
            code_text: Some(code_text.to_owned()),
            font_family: Some("SansSerif".to_owned()),
            font_size: 6.0,
            font_color: Some("#000000".to_owned()),
            font_align: Some("left".to_owned()),
            ..base_shape("text", left, top, width, height)
        }
    }

    /// 构造动态文本组件（8pt、左对齐）。
    ///
    /// 形参 `left`：左偏移（mm）；
    /// 形参 `top`：顶偏移（mm）；
    /// 形参 `width`：宽度（mm）；
    /// 形参 `height`：高度（mm）；
    /// 形参 `code_text`：含占位符的文本。
    fn var_text_model(left: i32, top: i32, width: i32, height: i32, code_text: &str) -> PrintModel {
        PrintModel {
            code_text: Some(code_text.to_owned()),
            font_family: Some("SansSerif".to_owned()),
            font_size: 8.0,
            font_color: Some("#000000".to_owned()),
            font_align: Some("left".to_owned()),
            ..base_shape("varText", left, top, width, height)
        }
    }

    /// 构造条码组件（`codeHeight` 默认等于组件高度）。
    ///
    /// 形参 `left`：左偏移（mm）；
    /// 形参 `top`：顶偏移（mm）；
    /// 形参 `width`：宽度（mm）；
    /// 形参 `height`：高度（mm）；
    /// 形参 `code_format`：条码格式；
    /// 形参 `code_text`：编码内容。
    fn barcode_model(
        left: i32,
        top: i32,
        width: i32,
        height: i32,
        code_format: &str,
        code_text: &str,
    ) -> PrintModel {
        PrintModel {
            code_format: Some(code_format.to_owned()),
            code_text: Some(code_text.to_owned()),
            code_width: width,
            code_height: height,
            ..base_shape("barcode", left, top, width, height)
        }
    }

    /// 构造二维码组件。
    ///
    /// 形参 `left`：左偏移（mm）；
    /// 形参 `top`：顶偏移（mm）；
    /// 形参 `width`：宽度（mm）；
    /// 形参 `height`：高度（mm）；
    /// 形参 `code_text`：编码内容。
    fn qrcode_model(left: i32, top: i32, width: i32, height: i32, code_text: &str) -> PrintModel {
        PrintModel {
            code_format: Some("QR_CODE".to_owned()),
            code_text: Some(code_text.to_owned()),
            code_width: width,
            code_height: height,
            qr_error_level: Some("Q".to_owned()),
            ..base_shape("qrcode", left, top, width, height)
        }
    }

    /// 构造保持键序的数据行。
    ///
    /// 形参 `entries`：按键序给出的键值对。
    fn data(entries: Vec<(&str, Value)>) -> PrintData {
        let mut map = PrintData::new();
        for (key, value) in entries {
            map.insert(key.to_owned(), value);
        }
        map
    }

    /// 以单条空数据与默认上下文生成 TSPL。
    ///
    /// 形参 `panel`：标签模板面板。
    fn generate_default(panel: &PrintPanel) -> String {
        generate_tspl(
            panel,
            &[PrintData::new()],
            &PdfPrintContext::create_default(),
            &fixed_env(),
        )
    }

    /// 用基础面板构造发射器测试元信息（203 DPI、缩放 1）。
    ///
    /// 形参 `panel`：元信息引用的面板。
    fn meta_for(panel: &PrintPanel) -> GenerateMeta<'_> {
        GenerateMeta {
            panel,
            scale: 1,
            dpi: 203.0,
            copies: 1,
        }
    }

    /// 构造 9×1 图片：前 8 像素黑、最后 1 像素白，返回 PNG base64。
    fn nine_pixel_png_base64() -> String {
        let mut pixels = RgbImage::new(9, 1);
        for x in 0..9 {
            let color = if x < 8 {
                Rgb([0, 0, 0])
            } else {
                Rgb([255, 255, 255])
            };
            pixels.put_pixel(x, 0, color);
        }
        let mut cursor = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(pixels)
            .write_to(&mut cursor, ImageFormat::Png)
            .expect("PNG 编码应成功");
        STANDARD.encode(cursor.into_inner())
    }

    #[test]
    fn should_emit_size_header_footer_and_format_mm_like_source() {
        let panel = base_panel(vec![text_model(10, 20, 80, 20, "12345hello")]);
        let output = generate_default(&panel);
        assert!(output.starts_with("SIZE 100,100\nDIRECTION 1\nCLS\n"));
        assert!(output.ends_with("PRINT 1\n"));
        assert!(output.contains("TEXT 80,160,\"SIMPLIFIED CHINESE\",17,0,\"hello\"\n"));

        // SIZE 取面板纸宽/高（非 printAttribute），小数保留 Float.toString 形态。
        let custom = PrintPanel {
            paper_width: 100.5,
            paper_height: 60.25,
            print_attribute: Some(PrintAttribute {
                print_paper_width: Some(200.0),
                print_paper_height: Some(300.0),
                print_left_margin: Some(0),
                print_top_margin: Some(0),
                ..PrintAttribute::default()
            }),
            model_list: Some(Vec::new()),
            ..PrintPanel::default()
        };
        assert_eq!(
            generate_tspl(
                &custom,
                &[],
                &PdfPrintContext::create_default(),
                &fixed_env()
            ),
            "SIZE 100.5,60.25\nDIRECTION 1\nCLS\nPRINT 1\n"
        );

        // formatMm：整数去 .0，非有限值按 0。
        assert_eq!(format_mm(100.0), "100");
        assert_eq!(format_mm(100.5), "100.5");
        assert_eq!(format_mm(100.3), "100.3");
        assert_eq!(format_mm(0.0), "0");
        assert_eq!(format_mm(-0.0), "0");
        assert_eq!(format_mm(f32::NAN), "0");
        assert_eq!(format_mm(f32::INFINITY), "0");
        assert_eq!(format_mm(f32::NEG_INFINITY), "0");

        // resolveCopies：<=0 按 1，正值原样。
        assert_eq!(resolve_copies(0), 1);
        assert_eq!(resolve_copies(-1), 1);
        assert_eq!(resolve_copies(3), 3);
        for (copies, expected) in [(0, "PRINT 1\n"), (-1, "PRINT 1\n"), (3, "PRINT 3\n")] {
            let ctx = PdfPrintContext {
                copies,
                ..PdfPrintContext::create_default()
            };
            let output = generate_tspl(&base_panel(Vec::new()), &[], &ctx, &fixed_env());
            assert!(output.ends_with(expected), "copies={copies}: {output}");
        }
    }

    #[test]
    fn should_emit_text_multiline_escape_default_font_and_scale() {
        let panel = base_panel(vec![text_model(10, 20, 80, 20, "12345hello")]);
        assert_eq!(
            generate_default(&panel),
            "SIZE 100,100\nDIRECTION 1\nCLS\nTEXT 80,160,\"SIMPLIFIED CHINESE\",17,0,\"hello\"\nPRINT 1\n"
        );

        // 多行按 \n 拆分（保留尾空行），Y 递增字高；转义反斜杠与双引号。
        let multiline = base_panel(vec![
            text_model(10, 10, 80, 20, "12345第一行\n第二行\n"),
            {
                let mut model = text_model(10, 30, 80, 20, r#"12345"引号"\反斜杠"#);
                model.rotate = 90;
                model
            },
        ]);
        let expected = r#"SIZE 100,100
DIRECTION 1
CLS
TEXT 80,80,"SIMPLIFIED CHINESE",17,0,"第一行"
TEXT 80,97,"SIMPLIFIED CHINESE",17,0,"第二行"
TEXT 80,114,"SIMPLIFIED CHINESE",17,0,""
TEXT 80,240,"SIMPLIFIED CHINESE",17,90,"\"引号\"\\反斜杠"
PRINT 1
"#;
        assert_eq!(generate_default(&multiline), expected);

        // 转义只处理反斜杠与双引号，换行原样保留。
        assert_eq!(escape_text(r#""引号"\反斜杠"#), r#"\"引号\"\\反斜杠"#);
        assert_eq!(escape_text("A\nB"), "A\nB");

        // 空文本（5 字符前缀后为空）静默跳过。
        let empty = base_panel(vec![text_model(10, 10, 80, 20, "12345")]);
        assert_eq!(
            generate_default(&empty),
            "SIZE 100,100\nDIRECTION 1\nCLS\nPRINT 1\n"
        );

        // fontSize<=0 使用默认 10pt：round(10*203/72)=28。
        let mut default_font = text_model(10, 10, 80, 20, "12345x");
        default_font.font_size = 0.0;
        assert!(
            generate_default(&base_panel(vec![default_font]))
                .contains("TEXT 80,80,\"SIMPLIFIED CHINESE\",28,0,\"x\"\n")
        );

        // 缩放 2：8pt 先除以 2 得 4pt，round(4*203/72)=11；坐标同除缩放。
        let mut scaled = text_model(10, 10, 80, 20, "12345x");
        scaled.font_size = 8.0;
        let mut scaled_panel = base_panel(vec![scaled]);
        scaled_panel.paper_scale = 2;
        assert!(
            generate_default(&scaled_panel)
                .contains("TEXT 40,40,\"SIMPLIFIED CHINESE\",11,0,\"x\"\n")
        );
    }

    #[test]
    fn should_emit_barcodes_with_type_mapping_code_height_and_empty_content() {
        let formats = [
            ("EAN_13", "EAN13", "6901234567892"),
            ("CODE_39", "39", "ABC-123"),
            ("EAN_8", "EAN8", "96385074"),
            ("UPC_A", "UPCA", "012345678905"),
            ("ITF", "ITF", "1234567890"),
            ("CODE_128", "128", "CODE128"),
            ("UNKNOWN", "128", "X"),
        ];
        for (format, expected_type, text) in formats {
            let model = barcode_model(10, 10, 80, 40, format, text);
            assert_eq!(
                generate_default(&base_panel(vec![model])),
                format!(
                    "SIZE 100,100\nDIRECTION 1\nCLS\nBARCODE 80,80,\"{expected_type}\",320,0,0,2,2,\"{text}\"\nPRINT 1\n"
                ),
                "format={format}"
            );
        }
        assert_eq!(barcode_type(None), "128");

        // codeHeight=0 回退到组件高度 20mm→160dot。
        let mut fallback = barcode_model(10, 10, 80, 20, "CODE_128", "X");
        fallback.code_height = 0;
        assert!(
            generate_default(&base_panel(vec![fallback]))
                .contains("BARCODE 80,80,\"128\",160,0,0,2,2,\"X\"\n")
        );

        // 旋转与 codeHeight 优先：30mm→240dot。
        let mut rotated = barcode_model(10, 10, 80, 40, "CODE_128", "ROT");
        rotated.rotate = 90;
        rotated.code_height = 30;
        assert!(
            generate_default(&base_panel(vec![rotated]))
                .contains("BARCODE 80,80,\"128\",240,0,90,2,2,\"ROT\"\n")
        );

        // scale=2：codeHeight 30/2=15mm→120dot；坐标 10/2=5mm→40dot。
        let mut scaled = barcode_model(10, 10, 80, 40, "CODE_128", "S");
        scaled.code_height = 30;
        let mut panel = base_panel(vec![scaled]);
        panel.paper_scale = 2;
        assert!(generate_default(&panel).contains("BARCODE 40,40,\"128\",120,0,0,2,2,\"S\"\n"));

        // 空 codeText 静默跳过；双引号/反斜杠转义。
        let empty = base_panel(vec![barcode_model(10, 10, 80, 40, "CODE_128", "")]);
        assert_eq!(
            generate_default(&empty),
            "SIZE 100,100\nDIRECTION 1\nCLS\nPRINT 1\n"
        );
        let escaped = base_panel(vec![barcode_model(10, 10, 80, 40, "CODE_128", r#"A"B\C"#)]);
        assert!(
            generate_default(&escaped).contains(r#"BARCODE 80,80,"128",320,0,0,2,2,"A\"B\\C""#)
        );
    }

    #[test]
    fn should_emit_qrcode_levels_cell_width_and_empty_content() {
        for (level, code) in [
            (Some("H"), "H"),
            (Some("L"), "L"),
            (Some("M"), "M"),
            (Some("Q"), "Q"),
            (Some("UNKNOWN"), "Q"),
            (None, "Q"),
        ] {
            let mut model = qrcode_model(10, 10, 30, 30, "QR");
            model.qr_error_level = level.map(str::to_owned);
            // 宽度 30mm→240dot，240/10=24 夹到 10。
            assert_eq!(
                generate_default(&base_panel(vec![model])),
                format!(
                    "SIZE 100,100\nDIRECTION 1\nCLS\nQRCODE 80,80,{code},10,2,0,0,\"QR\"\nPRINT 1\n"
                )
            );
        }
        assert_eq!(map_qr_error_level(None), "Q");

        // 单元宽度 clamp(w/10, 1, 10)：5mm→40dot→4；1mm→8dot→0→1；100mm→799dot→10。
        for (width, cell) in [(5, 4), (1, 1), (100, 10)] {
            let model = qrcode_model(10, 10, width, 10, "QR");
            let output = generate_default(&base_panel(vec![model]));
            assert!(
                output.contains(&format!("QRCODE 80,80,Q,{cell},2,0,0,\"QR\"\n")),
                "width={width}: {output}"
            );
        }

        // 旋转与转义；空文本跳过。
        let mut rotated = qrcode_model(10, 10, 20, 20, r#"A"B\C"#);
        rotated.rotate = 180;
        let output = generate_default(&base_panel(vec![rotated]));
        assert!(output.contains(r#"QRCODE 80,80,Q,10,2,180,0,"A\"B\\C""#));
        let empty = base_panel(vec![qrcode_model(10, 10, 30, 30, "")]);
        assert_eq!(
            generate_default(&empty),
            "SIZE 100,100\nDIRECTION 1\nCLS\nPRINT 1\n"
        );
    }

    #[test]
    fn should_emit_lines_shapes_with_thickness_directions_and_classify() {
        // 水平线（codeFormat=l 与缺省均走水平线）。
        let mut horizontal = base_shape("line", 10, 10, 80, 5);
        horizontal.code_format = Some("l".to_owned());
        assert_eq!(
            generate_default(&base_panel(vec![horizontal])),
            "SIZE 100,100\nDIRECTION 1\nCLS\nBAR 80,80,639,3\nPRINT 1\n"
        );
        let default_line = base_panel(vec![base_shape("line", 10, 10, 80, 5)]);
        assert!(generate_default(&default_line).contains("BAR 80,80,639,3\n"));

        // 垂直线 p：线宽×高；borderWidth=2→线宽 6。
        let mut vertical = base_shape("line", 10, 10, 5, 80);
        vertical.code_format = Some("p".to_owned());
        vertical.border_width = 2;
        assert_eq!(
            generate_default(&base_panel(vec![vertical])),
            "SIZE 100,100\nDIRECTION 1\nCLS\nBAR 80,80,6,639\nPRINT 1\n"
        );

        // 斜线 up/down 与 breakeLine/arrow 近似为水平 BAR；宽/高 0 按 1。
        let mut up = base_shape("line", 10, 10, 0, 20);
        up.code_format = Some("up".to_owned());
        assert!(generate_default(&base_panel(vec![up])).contains("BAR 80,80,1,3\n"));
        let mut down = base_shape("line", 10, 10, 40, 0);
        down.code_format = Some("down".to_owned());
        assert!(generate_default(&base_panel(vec![down])).contains("BAR 80,80,320,3\n"));
        let broken = base_panel(vec![base_shape("breakeLine", 50, 95, 40, 8)]);
        assert!(generate_default(&broken).contains("BAR 400,759,320,3\n"));
        let arrow = base_panel(vec![base_shape("arrow", 100, 95, 40, 8)]);
        assert!(generate_default(&arrow).contains("BAR 799,759,320,3\n"));

        // 矩形：宽 0 按 1，borderWidth=2→线宽 6。
        let mut box_model = base_shape("box", 10, 10, 0, 5);
        box_model.border_width = 2;
        assert_eq!(
            generate_default(&base_panel(vec![box_model])),
            "SIZE 100,100\nDIRECTION 1\nCLS\nBOX 80,80,1,40,6\nPRINT 1\n"
        );

        // circleRectangle 近似为 BOX；ellipse 用 ELLIPSE；circle 用 CIRCLE（直径 min(w,h)）。
        let rounded = base_panel(vec![base_shape("circleRectangle", 10, 10, 40, 15)]);
        assert!(generate_default(&rounded).contains("BOX 80,80,320,120,3\n"));
        let circle = base_panel(vec![base_shape("circle", 5, 65, 30, 30)]);
        assert!(generate_default(&circle).contains("CIRCLE 40,519,240,3\n"));
        let ellipse = base_panel(vec![base_shape("ellipse", 40, 65, 50, 25)]);
        assert!(generate_default(&ellipse).contains("ELLIPSE 320,519,400,200,3\n"));
        let flat = base_panel(vec![base_shape("ellipse", 0, 0, 0, 10)]);
        assert!(generate_default(&flat).contains("ELLIPSE 0,0,1,80,3\n"));
        let narrow = base_panel(vec![base_shape("circle", 0, 0, 40, 10)]);
        assert!(generate_default(&narrow).contains("CIRCLE 0,0,80,3\n"));

        // 300 DPI：10mm→118dot，线宽 round(1*300/72)=4。
        let ctx_300 = PdfPrintContext::new(300.0, PageOrientation::Portrait, 1, false, false)
            .expect("上下文应合法");
        let output = generate_tspl(
            &base_panel(vec![base_shape("line", 10, 10, 10, 5)]),
            &[PrintData::new()],
            &ctx_300,
            &fixed_env(),
        );
        assert!(output.contains("BAR 118,118,118,4\n"), "{output}");
    }

    #[test]
    fn should_emit_images_and_skip_blank_invalid_or_not_print() {
        let panel = base_panel(Vec::new());
        let meta = meta_for(&panel);
        let emitter = TsplEmitter;
        let base64 = nine_pixel_png_base64();
        let mut model = PrintModel {
            classify: Some("image".to_owned()),
            ..PrintModel::default()
        };

        // 9×1：前 8 黑最后 1 白 → 每行 2 字节 FF 00。
        let mut out = String::new();
        emitter.emit_image(&mut out, &meta, &model, &base64, 0, 0, 9, 1);
        assert_eq!(out, "BITMAP 0,0,9,1,0,FF00\n");

        // 2×1：黑+白 → 1 字节 0x80。
        let mut two = RgbImage::new(2, 1);
        two.put_pixel(0, 0, Rgb([0, 0, 0]));
        two.put_pixel(1, 0, Rgb([255, 255, 255]));
        let mut cursor = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(two)
            .write_to(&mut cursor, ImageFormat::Png)
            .expect("PNG 编码应成功");
        let two_base64 = STANDARD.encode(cursor.into_inner());
        out.clear();
        emitter.emit_image(&mut out, &meta, &model, &two_base64, 0, 0, 2, 1);
        assert_eq!(out, "BITMAP 0,0,2,1,0,80\n");

        // 空白/非法 base64/非图片字节均静默跳过。
        for invalid in ["", "   ", "not-base64!!", "aGVsbG8="] {
            let mut skipped = String::new();
            emitter.emit_image(&mut skipped, &meta, &model, invalid, 0, 0, 9, 1);
            assert!(skipped.is_empty(), "invalid={invalid:?}");
        }

        // needPrint 非 Y 跳过；空白归一为 Y 照常输出。
        model.need_print = Some("N".to_owned());
        out.clear();
        emitter.emit_image(&mut out, &meta, &model, &base64, 0, 0, 9, 1);
        assert!(out.is_empty());
        model.need_print = Some(" ".to_owned());
        out.clear();
        emitter.emit_image(&mut out, &meta, &model, &base64, 0, 0, 9, 1);
        assert_eq!(out, "BITMAP 0,0,9,1,0,FF00\n");

        // 生成路径：image 取 preValue，dynImage 取解析后的文本；8mm→64dot。
        let mut image = base_shape("image", 5, 5, 8, 8);
        image.pre_value = Some(base64.clone());
        let mut dyn_image = base_shape("dynImage", 20, 5, 8, 8);
        dyn_image.code_text = Some("$P{img}".to_owned());
        let panel = base_panel(vec![image, dyn_image]);
        let output = generate_tspl(
            &panel,
            &[data(vec![("img", Value::String(base64))])],
            &PdfPrintContext::create_default(),
            &fixed_env(),
        );
        assert!(output.contains("BITMAP 40,40,64,64,0,FFFFFFFF"), "{output}");
        assert!(
            output.contains("BITMAP 160,40,64,64,0,FFFFFFFF"),
            "{output}"
        );
    }

    #[test]
    fn should_emit_table_borders_for_all_types() {
        let panel = base_panel(Vec::new());
        let meta = meta_for(&panel);
        let emitter = TsplEmitter;
        let table = base_shape("table", 0, 0, 10, 10);
        let mut out = String::new();

        emitter.emit_table_border(
            &mut out,
            &meta,
            &table,
            80,
            40,
            100,
            50,
            BorderType::FourLine,
        );
        assert_eq!(out, "BOX 80,40,100,50,3\n");

        out.clear();
        emitter.emit_table_border(
            &mut out,
            &meta,
            &table,
            80,
            40,
            100,
            50,
            BorderType::ThreeLine,
        );
        assert_eq!(out, "BAR 80,40,3,50\nBAR 180,40,3,50\nBAR 80,90,100,3\n");

        out.clear();
        emitter.emit_table_border(
            &mut out,
            &meta,
            &table,
            80,
            40,
            100,
            50,
            BorderType::NoBottom,
        );
        assert_eq!(out, "BAR 80,40,100,3\nBAR 80,40,3,50\nBAR 180,40,3,50\n");

        out.clear();
        emitter.emit_table_border(
            &mut out,
            &meta,
            &table,
            80,
            40,
            100,
            50,
            BorderType::OnlyLeftRight,
        );
        assert_eq!(out, "BAR 80,40,3,50\nBAR 180,40,3,50\n");

        // 多线边框 h/w 按 max(1)（与源 emitVerticalBar/emitHorizontalBar 一致）。
        out.clear();
        emitter.emit_table_border(&mut out, &meta, &table, 0, 0, 0, 0, BorderType::ThreeLine);
        assert_eq!(out, "BAR 0,0,3,1\nBAR 0,0,3,1\nBAR 0,0,1,3\n");
        out.clear();
        emitter.emit_table_border(&mut out, &meta, &table, 0, 0, 0, 0, BorderType::FourLine);
        assert_eq!(out, "BOX 0,0,1,1,3\n");

        // 线宽取表格组件：borderWidth=0→1。
        let mut thin = table.clone();
        thin.border_width = 0;
        out.clear();
        emitter.emit_table_border(&mut out, &meta, &thin, 10, 20, 30, 40, BorderType::FourLine);
        assert_eq!(out, "BOX 10,20,30,40,1\n");
    }

    #[test]
    fn should_match_source_golden_master_snapshot_deterministically() {
        let mut line = base_shape("line", 10, 65, 80, 5);
        line.code_format = Some("l".to_owned());
        let panel = base_panel(vec![
            base_shape("box", 10, 10, 80, 50),
            line,
            text_model(10, 85, 80, 20, "12345hello"),
            barcode_model(10, 110, 80, 40, "CODE_128", "1234567890"),
        ]);
        let datas = [PrintData::new()];
        let ctx = PdfPrintContext::create_default();
        let env = fixed_env();
        let snapshot = r#"SIZE 100,100
DIRECTION 1
CLS
BOX 80,80,639,400,3
BAR 80,519,639,3
TEXT 80,679,"SIMPLIFIED CHINESE",17,0,"hello"
BARCODE 80,879,"128",320,0,0,2,2,"1234567890"
PRINT 1
"#;
        let first = generate_tspl(&panel, &datas, &ctx, &env);
        let second = TsplGenerator.generate(&panel, &datas, &ctx, &env);
        assert_eq!(first, snapshot);
        assert_eq!(second, snapshot);
    }

    #[test]
    fn should_skip_by_need_print_and_emit_placeholder_for_empty_datas() {
        let ctx = PdfPrintContext::create_default();
        let env = fixed_env();

        // needPrint=N 的文本与 box 均不输出。
        let mut text = text_model(10, 10, 80, 20, "12345hello");
        text.need_print = Some("N".to_owned());
        let mut box_model = base_shape("box", 10, 10, 80, 50);
        box_model.need_print = Some("N".to_owned());
        let output = generate_tspl(
            &base_panel(vec![text, box_model]),
            &[PrintData::new()],
            &ctx,
            &env,
        );
        assert_eq!(output, "SIZE 100,100\nDIRECTION 1\nCLS\nPRINT 1\n");

        // needPrint 空白视为默认打印。
        let mut blank = text_model(10, 10, 80, 20, "12345hello");
        blank.need_print = Some(" ".to_owned());
        let output = generate_tspl(&base_panel(vec![blank]), &[PrintData::new()], &ctx, &env);
        assert!(output.contains("TEXT 80,80,\"SIMPLIFIED CHINESE\",17,0,\"hello\"\n"));

        let mut table_row = PrintData::new();
        table_row.insert("col1".to_owned(), Value::String("v0".to_owned()));
        let mut row = PrintData::new();
        row.insert(
            "printTableDatas".to_owned(),
            Value::Array(vec![Value::Object(table_row)]),
        );

        // needPrint=N 的表格整段跳过（含表格内组件）。
        let mut table = base_shape("table", 10, 10, 80, 50);
        table.pre_value = Some("10".to_owned());
        table.need_print = Some("N".to_owned());
        let mut detail = var_text_model(12, 25, 30, 8, "$T{col1}");
        detail.in_table = true;
        let output = generate_tspl(&base_panel(vec![table, detail]), &[row.clone()], &ctx, &env);
        assert_eq!(output, "SIZE 100,100\nDIRECTION 1\nCLS\nPRINT 1\n");

        // 表格正常但表格内组件 N：边框保留、组件跳过。
        let mut table = base_shape("table", 10, 10, 80, 50);
        table.pre_value = Some("10".to_owned());
        let mut detail = var_text_model(12, 25, 30, 8, "$T{col1}");
        detail.in_table = true;
        detail.need_print = Some("N".to_owned());
        let output = generate_tspl(&base_panel(vec![table, detail]), &[row], &ctx, &env);
        assert!(output.contains("BOX"), "边框应保留：{output}");
        assert!(!output.contains("TEXT"), "N 单元格不应输出：{output}");

        // 空数据按一个占位标签输出一组 SIZE...PRINT。
        let panel = base_panel(vec![text_model(10, 10, 80, 20, "12345empty")]);
        let output = generate_tspl(&panel, &[], &ctx, &env);
        assert_eq!(output.matches("SIZE 100,100").count(), 1);
        assert!(output.contains("TEXT 80,80,\"SIMPLIFIED CHINESE\",17,0,\"empty\"\n"));
        // 空模板空数据：兜底一个空标签（面板默认纸宽/高 0）。
        assert_eq!(
            generate_tspl(&PrintPanel::default(), &[], &ctx, &env),
            "SIZE 0,0\nDIRECTION 1\nCLS\nPRINT 1\n"
        );
    }

    #[test]
    fn should_use_left_top_margins_only_and_respect_dpi() {
        let ctx = PdfPrintContext::create_default();
        let env = fixed_env();
        // 多联行列/间距不参与指令坐标，仅取 left/top margin：
        // x = round((3+10)*203/25.4)=104，y = round((4+20)*203/25.4)=192。
        let panel = PrintPanel {
            print_attribute: Some(PrintAttribute {
                print_left_margin: Some(3),
                print_top_margin: Some(4),
                print_paper_col_num: Some(2),
                print_paper_row_num: Some(2),
                print_paper_col_margin: Some(5),
                print_paper_row_margin: Some(6),
                ..PrintAttribute::default()
            }),
            model_list: Some(vec![base_shape("box", 10, 20, 30, 40)]),
            ..PrintPanel::default()
        };
        let output = generate_tspl(&panel, &[PrintData::new()], &ctx, &env);
        assert_eq!(
            output,
            "SIZE 0,0\nDIRECTION 1\nCLS\nBOX 104,192,240,320,3\nPRINT 1\n"
        );

        // 300 DPI：10mm→118dot，线宽 round(1*300/72)=4。
        let ctx_300 = PdfPrintContext::new(300.0, PageOrientation::Portrait, 1, false, false)
            .expect("上下文应合法");
        let panel = base_panel(vec![base_shape("box", 10, 10, 10, 10)]);
        let output = generate_tspl(&panel, &[PrintData::new()], &ctx_300, &env);
        assert_eq!(
            output,
            "SIZE 100,100\nDIRECTION 1\nCLS\nBOX 118,118,118,118,4\nPRINT 1\n"
        );
    }

    #[test]
    fn should_handle_table_text_first_show_and_hidden_header_paging() {
        let mut table = base_shape("table", 10, 10, 80, 10);
        table.pre_value = Some("4".to_owned());
        let mut detail = var_text_model(12, 14, 20, 5, "$T{c1}");
        detail.in_table = true;
        detail.font_size = 5.0;
        let mut first_show = text_model(45, 14, 20, 5, "12345首行");
        first_show.in_table = true;
        first_show.table_text_first_show = Some(1);
        first_show.font_size = 5.0;

        let panel = PrintPanel {
            paper_width: 100.0,
            paper_height: 20.0,
            paper_scale: 1,
            table_head_fix: 1,
            first_page_table_head_hidden: 1,
            print_attribute: Some(PrintAttribute {
                print_left_margin: Some(0),
                print_top_margin: Some(0),
                ..PrintAttribute::default()
            }),
            model_list: Some(vec![table, detail, first_show]),
            model_parameter_list: Some(Vec::new()),
            ..PrintPanel::default()
        };
        let rows = ["r0", "r1", "r2"]
            .into_iter()
            .map(|value| {
                let mut row = PrintData::new();
                row.insert("c1".to_owned(), Value::String(value.to_owned()));
                Value::Object(row)
            })
            .collect();
        let mut data_map = PrintData::new();
        data_map.insert("printTableDatas".to_owned(), Value::Array(rows));

        // 首页隐藏表头：仅第 0 行（四线）且 tableTextFirstShow 文本显示；
        // 溢出页绘制表头（32dot），两行均为三线，tableTextFirstShow 文本因 r>0 跳过。
        let output = generate_tspl(
            &panel,
            &[data_map],
            &PdfPrintContext::create_default(),
            &fixed_env(),
        );
        let expected = r#"SIZE 100,20
DIRECTION 1
CLS
BOX 80,80,639,48,3
TEXT 96,80,"SIMPLIFIED CHINESE",14,0,"r0"
TEXT 360,80,"SIMPLIFIED CHINESE",14,0,"12345首行"
PRINT 1
SIZE 100,20
DIRECTION 1
CLS
BOX 80,0,639,32,3
BAR 80,32,3,48
BAR 719,32,3,48
BAR 80,80,639,3
TEXT 96,32,"SIMPLIFIED CHINESE",14,0,"r1"
BAR 80,80,3,48
BAR 719,80,3,48
BAR 80,128,639,3
TEXT 96,80,"SIMPLIFIED CHINESE",14,0,"r2"
PRINT 1
"#;
        assert_eq!(output, expected);
    }

    #[test]
    fn should_keep_static_barcode_and_qrcode_placeholders() {
        let mut static_barcode = barcode_model(10, 20, 20, 10, "CODE_128", "$P{code}/$T{col}");
        static_barcode.classify = Some("staticBarcode".to_owned());
        let mut static_qrcode = qrcode_model(10, 40, 20, 10, "$P{qr}/$T{col}");
        static_qrcode.classify = Some("staticQrcode".to_owned());
        let panel = base_panel(vec![
            barcode_model(10, 10, 20, 10, "CODE_128", "$P{code}"),
            static_barcode,
            qrcode_model(10, 30, 20, 10, "$P{qr}"),
            static_qrcode,
        ]);
        let row = data(vec![
            ("code", Value::String("DYN-CODE".to_owned())),
            ("qr", Value::String("DYN-QR".to_owned())),
        ]);
        let output = generate_tspl(
            &panel,
            &[row],
            &PdfPrintContext::create_default(),
            &fixed_env(),
        );
        assert!(
            output.contains("BARCODE 80,80,\"128\",80,0,0,2,2,\"DYN-CODE\"\n"),
            "{output}"
        );
        assert!(
            output.contains("BARCODE 80,160,\"128\",80,0,0,2,2,\"$P{code}/$T{col}\"\n"),
            "{output}"
        );
        assert!(
            output.contains("QRCODE 80,240,Q,10,2,0,0,\"DYN-QR\"\n"),
            "{output}"
        );
        assert!(
            output.contains("QRCODE 80,320,Q,10,2,0,0,\"$P{qr}/$T{col}\"\n"),
            "{output}"
        );
    }
}
