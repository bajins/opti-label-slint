//! ZPL 指令生成器：对齐源 `ZplInstructionGenerator`。
//!
//! 核心逻辑：
//! - [`ZplGenerator`] 实现 [`InstructionGenerator`]，委托公共编排 [`generate_with_emitter`]；
//! - `ZplEmitter` 实现 [`InstructionEmitter`]，按 ZPL 语法输出文本、条码、二维码、线条、
//!   矩形、椭圆、图片与表格边框指令；
//! - 坐标与尺寸由公共编排按 `mm -> dot` 换算，字号、条码高度、线宽与颜色在本模块按
//!   `dpi`/`scale` 二次换算；文本与条码数据经 `escapeFd` 仅把换行替换为 `\&`；
//! - 颜色解析对齐源 `AutoPrintUtil.getPlainColor`（`#RGB`/`#RRGGBB`、空/null/normal 为黑），
//!   RGB 均值整数除法小于 128 取 `B`，否则 `W`；非法十六进制值告警并按黑色降级。
//!
//! 设计意图：生成器不持有状态，输出只依赖传入的面板、数据、上下文与环境，保证同一输入的
//! 字节级确定性；表格边框端点与线宽规则逐项对齐源实现（`THREE_LINE` 等的线端不加 `max(1)`）。

use std::fmt::Write;

use tracing::warn;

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

/// 二值化阈值：RGB 均值小于该值视为黑色。
const BW_THRESHOLD: u32 = 128;

/// ZPL 指令生成器。
#[derive(Debug, Clone, Copy, Default)]
pub struct ZplGenerator;

/// 生成 ZPL 指令文本。
///
/// 对齐源 `ZplInstructionGenerator.generate`：经公共编排逐段输出 `^XA`/`^XZ` 与组件指令。
///
/// 形参 `panel`：标签模板面板；
/// 形参 `datas`：打印数据行列表，可为空；
/// 形参 `ctx`：打印渲染上下文；
/// 形参 `env`：指令生成环境。
pub fn generate_zpl(
    panel: &PrintPanel,
    datas: &[PrintData],
    ctx: &PdfPrintContext,
    env: &InstructionEnv,
) -> String {
    ZplGenerator.generate(panel, datas, ctx, env)
}

impl InstructionGenerator for ZplGenerator {
    fn generate(
        &self,
        panel: &PrintPanel,
        datas: &[PrintData],
        ctx: &PdfPrintContext,
        env: &InstructionEnv,
    ) -> String {
        generate_with_emitter(&ZplEmitter, panel, datas, ctx, env)
    }
}

/// ZPL 指令发射器：实现源 `ZplInstructionGenerator` 的各项组件指令钩子。
struct ZplEmitter;

impl InstructionEmitter for ZplEmitter {
    /// 标签起始指令：`^XA\n`。
    ///
    /// 形参 `_meta`：本次生成的元信息（起始指令与元信息无关）。
    fn emit_header(&self, _meta: &GenerateMeta<'_>) -> String {
        "^XA\n".to_owned()
    }

    /// 标签结束指令：`^XZ\n`。
    ///
    /// 形参 `_meta`：本次生成的元信息（结束指令与元信息无关）。
    fn emit_footer(&self, _meta: &GenerateMeta<'_>) -> String {
        "^XZ\n".to_owned()
    }

    /// 毫米换算为 ZPL dot：`Math.round(mm * dpi / 25.4)`。
    ///
    /// 形参 `mm`：毫米值；
    /// 形参 `dpi`：当前有效 DPI。
    fn to_dots(&self, mm: f32, dpi: f32) -> i32 {
        to_dots_round(mm, dpi)
    }

    /// 输出文本组件指令：`^FO` + 可选 `^FB` 块对齐 + `^A0N` 字体 + `^FD` 数据。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `meta`：本次生成的元信息（提供缩放与 DPI）；
    /// 形参 `model`：组件模型（字号与对齐方式）；
    /// 形参 `code_text`：已解析的文本内容，空串时静默跳过；
    /// 形参 `x`：左上角 X（dot）；
    /// 形参 `y`：左上角 Y（dot）；
    /// 形参 `w`：宽度（dot），大于 0 时输出 `^FB`；
    /// 形参 `h`：高度（dot）。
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
    ) {
        if code_text.is_empty() {
            return;
        }
        // 字号 pt -> dot：fontSize / scale * dpi / 72，至少 1 dot。
        let font_size_pt = if model.font_size > 0.0 {
            model.font_size
        } else {
            DEFAULT_FONT_SIZE
        };
        let font_height =
            java_round(divide_by_scale(font_size_pt, meta.scale) * meta.dpi / 72.0_f32).max(1);
        let align = map_align(model.font_align.as_deref());
        let _ = write!(out, "^FO{x},{y}");
        // 宽度大于 0 时使用 ^FB 块格式实现对齐。
        if w > 0 {
            let _ = write!(out, "^FB{w},{h},{font_height},{align},0");
        }
        let _ = writeln!(
            out,
            "^A0N,{font_height},{font_height}^FD{}^FS",
            escape_fd(code_text)
        );
    }

    /// 输出一维条码指令：`^BY` 默认参数 + `^FO` + 条码指令 + `^FD` 数据。
    ///
    /// 高度优先取 `codeHeight`（按缩放除以 scale 后换算 dot），否则取组件高度 `h`，两者均至少 1。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `meta`：本次生成的元信息（提供缩放与 DPI）；
    /// 形参 `model`：组件模型（条码格式与 `codeHeight`）；
    /// 形参 `code_text`：编码内容，空串时静默跳过；
    /// 形参 `x`：左上角 X（dot）；
    /// 形参 `y`：左上角 Y（dot）；
    /// 形参 `_w`：宽度（dot，ZPL 条码宽度由 `^BY` 决定，此处不参与输出）；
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
        let cmd = barcode_command(model.code_format.as_deref());
        let _ = writeln!(
            out,
            "^BY{DEFAULT_BAR_NARROW_WIDTH},{DEFAULT_BAR_RATIO},{bar_height}^FO{x},{y}{cmd},{bar_height}^FD{}^FS",
            escape_fd(code_text)
        );
    }

    /// 输出二维码指令：`^FO` + `^BQN,2,放大倍数` + `^FDQA,纠错,数据`。
    ///
    /// 放大倍数按宽度估算（每模块约 10 dot）并限制在 1–10。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `_meta`：本次生成的元信息；
    /// 形参 `model`：组件模型（纠错等级）；
    /// 形参 `code_text`：编码内容，空串时静默跳过；
    /// 形参 `x`：左上角 X（dot）；
    /// 形参 `y`：左上角 Y（dot）；
    /// 形参 `w`：宽度（dot）；
    /// 形参 `_h`：高度（dot，ZPL 二维码为方形，此处不参与输出）。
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
        let magnification = (w / 10).clamp(1, 10);
        let ec = map_qr_error_level(model.qr_error_level.as_deref());
        let _ = writeln!(
            out,
            "^FO{x},{y}^BQN,2,{magnification}^FDQA,{ec},{}^FS",
            escape_fd(code_text)
        );
    }

    /// 输出线条指令：`p` 垂直线、`up`/`down` 斜线（`^GD`），其余为水平线。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `meta`：本次生成的元信息（提供 DPI）；
    /// 形参 `model`：组件模型（方向 `codeFormat`、线宽与颜色）；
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
        let color = zpl_color(model.border_color.as_deref());
        match model.code_format.as_deref() {
            // 垂直线：宽度固定 1，高度至少 1。
            Some("p") => emit_vertical_line(out, x, y, h.max(1), thickness, color),
            // 左下到右上斜线。
            Some("up") => {
                let _ = writeln!(out, "^FO{x},{y}^GD{w},{h},{thickness},{color},L^FS");
            }
            // 左上到右下斜线。
            Some("down") => {
                let _ = writeln!(out, "^FO{x},{y}^GD{w},{h},{thickness},{color},R^FS");
            }
            // 默认水平线：高度固定 1，宽度至少 1。
            _ => emit_horizontal_line(out, x, y, w.max(1), thickness, color),
        }
    }

    /// 输出矩形边框指令：`^FO` + `^GB`。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `meta`：本次生成的元信息（提供 DPI）；
    /// 形参 `model`：组件模型（线宽与颜色）；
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
        let color = zpl_color(model.border_color.as_deref());
        emit_box_command(out, x, y, w.max(1), h.max(1), thickness, color);
    }

    /// 输出椭圆/圆形指令：`^FO` + `^GC`，直径取宽高较小者（至少 1）。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `meta`：本次生成的元信息（提供 DPI）；
    /// 形参 `model`：组件模型（线宽与颜色）；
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
        let color = zpl_color(model.border_color.as_deref());
        let diameter = w.min(h).max(1);
        let _ = writeln!(out, "^FO{x},{y}^GC{diameter},{thickness},{color}^FS");
    }

    /// 输出图片指令：base64 解码 → 最近邻缩放为单色位图 → `^GFA` 十六进制。
    ///
    /// 空白 base64、`needPrint` 非 `Y`、非法 base64 或图片解码失败均静默跳过。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `_meta`：本次生成的元信息；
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
        // needPrint 默认 Y，控制是否实际输出。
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
        let (bytes, bytes_per_row) = scale_to_mono_hex(&image, target_w, target_h);
        let total_bytes = bytes_per_row * target_h as usize;
        let mut hex = String::with_capacity(total_bytes * 2);
        for byte in &bytes {
            let _ = write!(hex, "{byte:02X}");
        }
        let _ = writeln!(
            out,
            "^FO{x},{y}^GFA,{total_bytes},{total_bytes},{bytes_per_row},{hex}^FS"
        );
    }

    /// 输出表格单元格边框指令：按 [`BorderType`] 画出四线/三线/无底/仅左右线组合。
    ///
    /// 线端坐标为 `x + w` 与 `y + h`；`THREE_LINE`/`NO_BOTTOM`/`ONLY_LEFT_RIGHT` 的宽度与
    /// 高度直接输出（与源实现一致，不额外做 `max(1)`）。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `meta`：本次生成的元信息（提供 DPI）；
    /// 形参 `table_model`：表格组件模型（线宽与颜色）；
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
        let color = zpl_color(table_model.border_color.as_deref());
        let right = x.saturating_add(w);
        let bottom = y.saturating_add(h);
        match border_type {
            // 四线矩形。
            BorderType::FourLine => {
                emit_box_command(out, x, y, w.max(1), h.max(1), thickness, color);
            }
            // 左、右、下三线（无上边）。
            BorderType::ThreeLine => {
                emit_vertical_line(out, x, y, h, thickness, color);
                emit_vertical_line(out, right, y, h, thickness, color);
                emit_horizontal_line(out, x, bottom, w, thickness, color);
            }
            // 上、左、右三线（无下边）。
            BorderType::NoBottom => {
                emit_horizontal_line(out, x, y, w, thickness, color);
                emit_vertical_line(out, x, y, h, thickness, color);
                emit_vertical_line(out, right, y, h, thickness, color);
            }
            // 仅左右两线（其余值默认同此）。
            BorderType::OnlyLeftRight => {
                emit_vertical_line(out, x, y, h, thickness, color);
                emit_vertical_line(out, right, y, h, thickness, color);
            }
        }
    }
}

/// 输出矩形 `^GB` 指令（尺寸由调用方决定是否做 `max(1)`）。
///
/// 形参 `out`：指令缓冲区；
/// 形参 `x`：左上角 X；
/// 形参 `y`：左上角 Y；
/// 形参 `w`：宽度（dot）；
/// 形参 `h`：高度（dot）；
/// 形参 `thickness`：线宽（dot）；
/// 形参 `color`：颜色代码（`B`/`W`）。
fn emit_box_command(out: &mut String, x: i32, y: i32, w: i32, h: i32, thickness: i32, color: &str) {
    let _ = writeln!(out, "^FO{x},{y}^GB{w},{h},{thickness},{color}^FS");
}

/// 输出水平线指令（高度 1 的 `^GB`）。
///
/// 形参 `out`：指令缓冲区；
/// 形参 `x`：左上角 X；
/// 形参 `y`：左上角 Y；
/// 形参 `w`：宽度（dot）；
/// 形参 `thickness`：线宽（dot）；
/// 形参 `color`：颜色代码（`B`/`W`）。
fn emit_horizontal_line(out: &mut String, x: i32, y: i32, w: i32, thickness: i32, color: &str) {
    let _ = writeln!(out, "^FO{x},{y}^GB{w},1,{thickness},{color}^FS");
}

/// 输出垂直线指令（宽度 1 的 `^GB`）。
///
/// 形参 `out`：指令缓冲区；
/// 形参 `x`：左上角 X；
/// 形参 `y`：左上角 Y；
/// 形参 `h`：高度（dot）；
/// 形参 `thickness`：线宽（dot）；
/// 形参 `color`：颜色代码（`B`/`W`）。
fn emit_vertical_line(out: &mut String, x: i32, y: i32, h: i32, thickness: i32, color: &str) {
    let _ = writeln!(out, "^FO{x},{y}^GB1,{h},{thickness},{color}^FS");
}

/// 按条码格式选择 ZPL 条码指令前缀。
///
/// 映射：`EAN_13`→`^BEN`、`CODE_93`→`^BKN`、`EAN_8`→`^B8N`、`CODE_39`→`^B3N`、`ITF`→`^B2N`、
/// `UPC_A`→`^BUN`、`PDF_417`→`^B7N`，其余（含 `CODE_128`、`None`）默认 `^BCN`。
///
/// 形参 `code_format`：条码格式字符串。
fn barcode_command(code_format: Option<&str>) -> &'static str {
    match code_format {
        Some("EAN_13") => "^BEN",
        Some("CODE_93") => "^BKN",
        Some("EAN_8") => "^B8N",
        Some("CODE_39") => "^B3N",
        Some("ITF") => "^B2N",
        Some("UPC_A") => "^BUN",
        Some("PDF_417") => "^B7N",
        _ => "^BCN",
    }
}

/// 映射二维码纠错等级为 ZPL 代码：`H`/`L`/`M` 原值，其余默认 `Q`。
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

/// 映射文本对齐方式为 ZPL `^FB` 对齐代码：`center`→`C`、`right`→`R`，其余（含 `None`）→`L`。
///
/// 形参 `align`：对齐方式字符串。
fn map_align(align: Option<&str>) -> &'static str {
    match align {
        Some("center") => "C",
        Some("right") => "R",
        _ => "L",
    }
}

/// 转义 `^FD` 数据：仅把换行替换为 ZPL 多行分隔符 `\&`，其余字符（含 `^`/`~`）原样保留。
///
/// 形参 `text`：原始文本。
fn escape_fd(text: &str) -> String {
    text.replace('\n', "\\&")
}

/// 将颜色字符串映射为 ZPL 颜色代码（`B` 黑 / `W` 白）。
///
/// 对齐源 `AutoPrintUtil.getPlainColor`：空串、`null`、`normal` 及长度非 4/7 的值按黑色；
/// 7 位按 `#RRGGBB`、4 位按 `#RGB`（每位重复展开为两位）解析；灰度取 RGB 均值整数除法，
/// 小于 128 为 `B`，否则为 `W`。非法十六进制值在源实现抛 `NumberFormatException`，
/// 这里告警并按黑色降级（库层禁止 panic，差异登记于 parity）。
///
/// 形参 `color_str`：模板中的颜色文本，可为 `None`。
fn zpl_color(color_str: Option<&str>) -> &'static str {
    let Some(text) = color_str else {
        return "B";
    };
    if text.is_empty() || text == "null" || text == "normal" {
        return "B";
    }
    let chars: Vec<char> = text.chars().collect();
    let (r, g, b) = match chars.len() {
        7 => match (
            parse_hex_pair(chars.get(1..3)),
            parse_hex_pair(chars.get(3..5)),
            parse_hex_pair(chars.get(5..7)),
        ) {
            (Some(r), Some(g), Some(b)) => (r, g, b),
            _ => return invalid_color_fallback(text),
        },
        4 => match (
            parse_hex_digit(chars[1]),
            parse_hex_digit(chars[2]),
            parse_hex_digit(chars[3]),
        ) {
            (Some(r), Some(g), Some(b)) => (r * 17, g * 17, b * 17),
            _ => return invalid_color_fallback(text),
        },
        _ => (0, 0, 0),
    };
    if (r + g + b) / 3 < BW_THRESHOLD {
        "B"
    } else {
        "W"
    }
}

/// 解析单个十六进制数字字符。
///
/// 形参 `digit`：待解析字符。
fn parse_hex_digit(digit: char) -> Option<u32> {
    digit.to_digit(16)
}

/// 解析两位十六进制字符为一个字节值。
///
/// 形参 `pair`：恰好两位的字符切片，切片缺失时返回 `None`。
fn parse_hex_pair(pair: Option<&[char]>) -> Option<u32> {
    let pair = pair?;
    let high = parse_hex_digit(*pair.first()?)?;
    let low = parse_hex_digit(*pair.get(1)?)?;
    Some(high * 16 + low)
}

/// 非法颜色文本的降级处理：告警并返回黑色代码。
///
/// 形参 `text`：待解析的原始颜色文本。
fn invalid_color_fallback(text: &str) -> &'static str {
    warn!("无法解析边框颜色：{text}，按黑色处理");
    "B"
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
        ZplEmitter, ZplGenerator, barcode_command, escape_fd, generate_zpl, map_align,
        map_qr_error_level, zpl_color,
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

    /// 以单条空数据与默认上下文生成 ZPL。
    ///
    /// 形参 `panel`：标签模板面板。
    fn generate_default(panel: &PrintPanel) -> String {
        generate_zpl(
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
    fn should_emit_text_with_align_multiline_font_size_and_zero_width() {
        let panel = base_panel(vec![text_model(10, 20, 80, 20, "12345hello")]);
        assert_eq!(
            generate_default(&panel),
            "^XA\n^FO80,160^FB639,160,17,L,0^A0N,17,17^FDhello^FS\n^XZ\n"
        );

        // 对齐映射：center→C、right→R、left/未知/None→L。
        assert_eq!(map_align(Some("center")), "C");
        assert_eq!(map_align(Some("right")), "R");
        assert_eq!(map_align(Some("left")), "L");
        assert_eq!(map_align(Some("unknown")), "L");
        assert_eq!(map_align(None), "L");

        // ^FD 仅转义换行，^ 与 ~ 等原样保留。
        assert_eq!(escape_fd("A\nB^C~D\\E"), "A\\&B^C~D\\E");
        let multiline = base_panel(vec![text_model(10, 10, 80, 20, "12345A\nB^C~D")]);
        assert!(generate_default(&multiline).contains("^FDA\\&B^C~D^FS"));

        // 空文本（5 字符前缀后为空）静默跳过。
        let empty = base_panel(vec![text_model(10, 10, 80, 20, "12345")]);
        assert_eq!(generate_default(&empty), "^XA\n^XZ\n");

        // fontSize<=0 使用默认 10pt：round(10*203/72)=28。
        let mut default_font = text_model(10, 10, 80, 20, "12345x");
        default_font.font_size = 0.0;
        assert!(generate_default(&base_panel(vec![default_font])).contains("^A0N,28,28^FDx^FS"));

        // 缩放 2：8pt 先除以 2 得 4pt，round(4*203/72)=11。
        let mut scaled = text_model(10, 10, 80, 20, "12345x");
        scaled.font_size = 8.0;
        let mut scaled_panel = base_panel(vec![scaled]);
        scaled_panel.paper_scale = 2;
        assert!(generate_default(&scaled_panel).contains("^A0N,11,11^FDx^FS"));

        // 宽度为 0 时不输出 ^FB。
        let zero_width = base_panel(vec![text_model(10, 10, 0, 20, "12345hi")]);
        assert_eq!(
            generate_default(&zero_width),
            "^XA\n^FO80,80^A0N,17,17^FDhi^FS\n^XZ\n"
        );
    }

    #[test]
    fn should_emit_barcodes_with_formats_code_height_and_empty_content() {
        let formats = [
            ("EAN_13", "^BEN", "6901234567892"),
            ("EAN_8", "^B8N", "96385074"),
            ("CODE_39", "^B3N", "ABC-123"),
            ("CODE_93", "^BKN", "ABC123"),
            ("UPC_A", "^BUN", "012345678905"),
            ("ITF", "^B2N", "1234567890"),
            ("PDF_417", "^B7N", "PDFDATA"),
            ("CODE_128", "^BCN", "CODE128"),
            ("UNKNOWN", "^BCN", "X"),
        ];
        for (format, cmd, text) in formats {
            let mut model = barcode_model(10, 10, 80, 20, format, text);
            // codeHeight=0 回退到组件高度 20mm→160dot。
            model.code_height = 0;
            assert_eq!(
                generate_default(&base_panel(vec![model])),
                format!("^XA\n^BY2,2,160^FO80,80{cmd},160^FD{text}^FS\n^XZ\n"),
                "format={format}"
            );
        }
        assert_eq!(barcode_command(None), "^BCN");

        // codeHeight>0 优先：40mm→320dot，不使用组件高度 20mm。
        let mut tall = barcode_model(10, 10, 80, 20, "CODE_128", "1234567890");
        tall.code_height = 40;
        assert!(
            generate_default(&base_panel(vec![tall]))
                .contains("^BY2,2,320^FO80,80^BCN,320^FD1234567890^FS")
        );

        // scale=2：codeHeight 30/2=15mm→120dot；坐标 10/2=5mm→40dot。
        let mut scaled = barcode_model(10, 10, 80, 20, "CODE_128", "1234567890");
        scaled.code_height = 30;
        let mut panel = base_panel(vec![scaled]);
        panel.paper_scale = 2;
        assert!(generate_default(&panel).contains("^BY2,2,120^FO40,40^BCN,120^FD1234567890^FS"));

        // 空 codeText 静默跳过；换行同样转义为 \&。
        let empty = base_panel(vec![barcode_model(10, 10, 80, 20, "CODE_128", "")]);
        assert_eq!(generate_default(&empty), "^XA\n^XZ\n");
        let multiline = base_panel(vec![barcode_model(10, 10, 80, 20, "CODE_128", "A\nB")]);
        assert!(generate_default(&multiline).contains("^FDA\\&B^FS"));
    }

    #[test]
    fn should_emit_qrcode_levels_magnification_and_empty_content() {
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
                format!("^XA\n^FO80,80^BQN,2,10^FDQA,{code},QR^FS\n^XZ\n")
            );
        }
        assert_eq!(map_qr_error_level(None), "Q");

        // 放大倍数按 w/10 夹在 1–10：5mm→40dot→4；1mm→8dot→1；100mm→799dot→10。
        for (width, magnitude) in [(5, 4), (1, 1), (100, 10)] {
            let model = qrcode_model(10, 10, width, 10, "QR");
            let output = generate_default(&base_panel(vec![model]));
            assert!(
                output.contains(&format!("^BQN,2,{magnitude}^FDQA,Q,QR^FS")),
                "width={width}: {output}"
            );
        }

        // 空 codeText 静默跳过；换行转义。
        let empty = base_panel(vec![qrcode_model(10, 10, 30, 30, "")]);
        assert_eq!(generate_default(&empty), "^XA\n^XZ\n");
        let multiline = base_panel(vec![qrcode_model(10, 10, 30, 30, "A\nB")]);
        assert!(generate_default(&multiline).contains("^FDQA,Q,A\\&B^FS"));
    }

    #[test]
    fn should_emit_lines_shapes_with_thickness_colors_and_directions() {
        // 水平线（codeFormat=l 与缺省均走水平线）。
        let mut horizontal = base_shape("line", 10, 10, 80, 5);
        horizontal.code_format = Some("l".to_owned());
        assert_eq!(
            generate_default(&base_panel(vec![horizontal])),
            "^XA\n^FO80,80^GB639,1,3,B^FS\n^XZ\n"
        );
        let default_line = base_panel(vec![base_shape("line", 10, 10, 80, 5)]);
        assert!(generate_default(&default_line).contains("^FO80,80^GB639,1,3,B^FS"));

        // 垂直线 p：高度 40mm→320dot；borderWidth=2→线宽 6；白色→W。
        let mut vertical = base_shape("line", 10, 10, 5, 40);
        vertical.code_format = Some("p".to_owned());
        vertical.border_width = 2;
        vertical.border_color = Some("#FFFFFF".to_owned());
        assert_eq!(
            generate_default(&base_panel(vec![vertical])),
            "^XA\n^FO80,80^GB1,320,6,W^FS\n^XZ\n"
        );

        // 垂直线高度 0 按 1；水平线宽度 0 按 1。
        let mut zero_vertical = base_shape("line", 10, 10, 5, 0);
        zero_vertical.code_format = Some("p".to_owned());
        assert!(
            generate_default(&base_panel(vec![zero_vertical])).contains("^FO80,80^GB1,1,3,B^FS")
        );
        let zero_horizontal = base_panel(vec![base_shape("line", 10, 10, 0, 5)]);
        assert!(generate_default(&zero_horizontal).contains("^FO80,80^GB1,1,3,B^FS"));

        // 斜线 up/down：w/h 原样输出。
        let mut up = base_shape("line", 15, 12, 40, 20);
        up.code_format = Some("up".to_owned());
        assert!(generate_default(&base_panel(vec![up])).contains("^FO120,96^GD320,160,3,B,L^FS"));
        let mut down = base_shape("line", 60, 12, 40, 20);
        down.code_format = Some("down".to_owned());
        assert!(generate_default(&base_panel(vec![down])).contains("^FO480,96^GD320,160,3,B,R^FS"));

        // 矩形：宽 0 按 1，borderWidth=2→线宽 6。
        let mut box_model = base_shape("box", 10, 10, 0, 5);
        box_model.border_width = 2;
        assert_eq!(
            generate_default(&base_panel(vec![box_model])),
            "^XA\n^FO80,80^GB1,40,6,B^FS\n^XZ\n"
        );

        // circleRectangle 近似为矩形；circle/ellipse 用 ^GC 直径 min(w,h)。
        let rounded = base_panel(vec![base_shape("circleRectangle", 10, 10, 40, 15)]);
        assert_eq!(
            generate_default(&rounded),
            "^XA\n^FO80,80^GB320,120,3,B^FS\n^XZ\n"
        );
        let circle = base_panel(vec![base_shape("circle", 5, 65, 30, 30)]);
        assert!(generate_default(&circle).contains("^FO40,519^GC240,3,B^FS"));
        let ellipse = base_panel(vec![base_shape("ellipse", 40, 65, 50, 25)]);
        assert!(generate_default(&ellipse).contains("^FO320,519^GC200,3,B^FS"));
        let flat = base_panel(vec![base_shape("ellipse", 0, 0, 0, 10)]);
        assert!(generate_default(&flat).contains("^FO0,0^GC1,3,B^FS"));

        // breakeLine/arrow 简化为水平线。
        let broken = base_panel(vec![base_shape("breakeLine", 50, 95, 40, 8)]);
        assert!(generate_default(&broken).contains("^FO400,759^GB320,1,3,B^FS"));
        let arrow = base_panel(vec![base_shape("arrow", 100, 95, 40, 8)]);
        assert!(generate_default(&arrow).contains("^FO799,759^GB320,1,3,B^FS"));

        // 颜色映射：空/null/normal/非 4-7 位/非法十六进制均按黑色；灰度均值 <128 为 B。
        assert_eq!(zpl_color(None), "B");
        assert_eq!(zpl_color(Some("")), "B");
        assert_eq!(zpl_color(Some("null")), "B");
        assert_eq!(zpl_color(Some("normal")), "B");
        assert_eq!(zpl_color(Some("red")), "B");
        assert_eq!(zpl_color(Some("#000000")), "B");
        assert_eq!(zpl_color(Some("#FFFFFF")), "W");
        assert_eq!(zpl_color(Some("#7F7F7F")), "B");
        assert_eq!(zpl_color(Some("#808080")), "W");
        assert_eq!(zpl_color(Some("#ABC")), "W");
        assert_eq!(zpl_color(Some("#00F")), "B");
        assert_eq!(zpl_color(Some("#GGGGGG")), "B");
    }

    #[test]
    fn should_emit_images_and_skip_blank_invalid_or_not_print() {
        let panel = base_panel(Vec::new());
        let meta = meta_for(&panel);
        let emitter = ZplEmitter;
        let base64 = nine_pixel_png_base64();
        let mut model = PrintModel {
            classify: Some("image".to_owned()),
            ..PrintModel::default()
        };

        // 9×1：前 8 黑最后 1 白 → 每行 2 字节 FF 00，hex 大写 FF00。
        let mut out = String::new();
        emitter.emit_image(&mut out, &meta, &model, &base64, 0, 0, 9, 1);
        assert_eq!(out, "^FO0,0^GFA,2,2,2,FF00^FS\n");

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
        assert_eq!(out, "^FO0,0^GFA,1,1,1,80^FS\n");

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
        assert!(out.starts_with("^FO0,0^GFA,2,2,2,FF00"));

        // 生成路径：image 取 preValue，dynImage 取解析后的文本；8mm→64dot。
        let mut image = base_shape("image", 5, 5, 8, 8);
        image.pre_value = Some(base64.clone());
        let mut dyn_image = base_shape("dynImage", 20, 5, 8, 8);
        dyn_image.code_text = Some("$P{img}".to_owned());
        let panel = base_panel(vec![image, dyn_image]);
        let output = generate_zpl(
            &panel,
            &[data(vec![("img", Value::String(base64))])],
            &PdfPrintContext::create_default(),
            &fixed_env(),
        );
        assert!(output.contains("^FO40,40^GFA,512,512,8,"), "{output}");
        assert!(output.contains("^FO160,40^GFA,512,512,8,"), "{output}");
    }

    #[test]
    fn should_emit_table_borders_for_all_types() {
        let panel = base_panel(Vec::new());
        let meta = meta_for(&panel);
        let emitter = ZplEmitter;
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
        assert_eq!(out, "^FO80,40^GB100,50,3,B^FS\n");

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
        assert_eq!(
            out,
            "^FO80,40^GB1,50,3,B^FS\n^FO180,40^GB1,50,3,B^FS\n^FO80,90^GB100,1,3,B^FS\n"
        );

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
        assert_eq!(
            out,
            "^FO80,40^GB100,1,3,B^FS\n^FO80,40^GB1,50,3,B^FS\n^FO180,40^GB1,50,3,B^FS\n"
        );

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
        assert_eq!(out, "^FO80,40^GB1,50,3,B^FS\n^FO180,40^GB1,50,3,B^FS\n");

        // 多线边框的 h/w 直接输出（与源一致）；四线矩形做 max(1)。
        out.clear();
        emitter.emit_table_border(&mut out, &meta, &table, 0, 0, 0, 0, BorderType::ThreeLine);
        assert_eq!(
            out,
            "^FO0,0^GB1,0,3,B^FS\n^FO0,0^GB1,0,3,B^FS\n^FO0,0^GB0,1,3,B^FS\n"
        );
        out.clear();
        emitter.emit_table_border(&mut out, &meta, &table, 0, 0, 0, 0, BorderType::FourLine);
        assert_eq!(out, "^FO0,0^GB1,1,3,B^FS\n");

        // 线宽/颜色取表格组件：borderWidth=0→1，白色→W。
        let mut white = table.clone();
        white.border_width = 0;
        white.border_color = Some("#FFFFFF".to_owned());
        out.clear();
        emitter.emit_table_border(
            &mut out,
            &meta,
            &white,
            10,
            20,
            30,
            40,
            BorderType::FourLine,
        );
        assert_eq!(out, "^FO10,20^GB30,40,1,W^FS\n");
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
        let snapshot = "^XA\n\
^FO80,80^GB639,400,3,B^FS\n\
^FO80,519^GB639,1,3,B^FS\n\
^FO80,679^FB639,160,17,L,0^A0N,17,17^FDhello^FS\n\
^BY2,2,320^FO80,879^BCN,320^FD1234567890^FS\n\
^XZ\n";
        let first = generate_zpl(&panel, &datas, &ctx, &env);
        let second = ZplGenerator.generate(&panel, &datas, &ctx, &env);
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
        let output = generate_zpl(
            &base_panel(vec![text, box_model]),
            &[PrintData::new()],
            &ctx,
            &env,
        );
        assert_eq!(output, "^XA\n^XZ\n");

        // needPrint 空白视为默认打印。
        let mut blank = text_model(10, 10, 80, 20, "12345hello");
        blank.need_print = Some(" ".to_owned());
        let output = generate_zpl(&base_panel(vec![blank]), &[PrintData::new()], &ctx, &env);
        assert!(output.contains("^FDhello^FS"));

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
        let output = generate_zpl(&base_panel(vec![table, detail]), &[row.clone()], &ctx, &env);
        assert_eq!(output, "^XA\n^XZ\n");

        // 表格正常但表格内组件 N：边框保留、组件跳过。
        let mut table = base_shape("table", 10, 10, 80, 50);
        table.pre_value = Some("10".to_owned());
        let mut detail = var_text_model(12, 25, 30, 8, "$T{col1}");
        detail.in_table = true;
        detail.need_print = Some("N".to_owned());
        let output = generate_zpl(&base_panel(vec![table, detail]), &[row], &ctx, &env);
        assert!(output.contains("^GB"), "边框应保留：{output}");
        assert!(!output.contains("^FD"), "N 单元格不应输出：{output}");

        // 空数据按一个占位标签输出一组 ^XA...^XZ。
        let panel = base_panel(vec![text_model(10, 10, 80, 20, "12345empty")]);
        let output = generate_zpl(&panel, &[], &ctx, &env);
        assert_eq!(output.matches("^XA").count(), 1);
        assert!(output.contains("^FDempty^FS"));
        // 空模板空数据：兜底一个空标签。
        assert_eq!(
            generate_zpl(&PrintPanel::default(), &[], &ctx, &env),
            "^XA\n^XZ\n"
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
        let output = generate_zpl(&panel, &[PrintData::new()], &ctx, &env);
        assert_eq!(output, "^XA\n^FO104,192^GB240,320,3,B^FS\n^XZ\n");

        // 300 DPI：10mm→118dot，线宽 round(1*300/72)=4。
        let ctx_300 = PdfPrintContext::new(300.0, PageOrientation::Portrait, 1, false, false)
            .expect("上下文应合法");
        let panel = base_panel(vec![base_shape("box", 10, 10, 10, 10)]);
        let output = generate_zpl(&panel, &[PrintData::new()], &ctx_300, &env);
        assert_eq!(output, "^XA\n^FO118,118^GB118,118,4,B^FS\n^XZ\n");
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
        let output = generate_zpl(
            &panel,
            &[data_map],
            &PdfPrintContext::create_default(),
            &fixed_env(),
        );
        let expected = "^XA\n\
^FO80,80^GB639,48,3,B^FS\n\
^FO96,80^FB160,40,14,L,0^A0N,14,14^FDr0^FS\n\
^FO360,80^FB160,40,14,L,0^A0N,14,14^FD12345首行^FS\n\
^XZ\n\
^XA\n\
^FO80,0^GB639,32,3,B^FS\n\
^FO80,32^GB1,48,3,B^FS\n\
^FO719,32^GB1,48,3,B^FS\n\
^FO80,80^GB639,1,3,B^FS\n\
^FO96,32^FB160,40,14,L,0^A0N,14,14^FDr1^FS\n\
^FO80,80^GB1,48,3,B^FS\n\
^FO719,80^GB1,48,3,B^FS\n\
^FO80,128^GB639,1,3,B^FS\n\
^FO96,80^FB160,40,14,L,0^A0N,14,14^FDr2^FS\n\
^XZ\n";
        assert_eq!(output, expected);
    }
}
