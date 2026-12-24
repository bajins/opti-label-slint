//! EPL 指令生成器：对齐源 `EplInstructionGenerator`。
//!
//! 核心逻辑：
//! - [`EplGenerator`] 实现 [`InstructionGenerator`]，委托公共编排 [`generate_with_emitter`]；
//! - `EplEmitter` 实现 [`InstructionEmitter`]，按 EPL2 语法输出文本、条码、二维码、线条、
//!   矩形、椭圆、图片与表格边框指令；
//! - 头尾 `SIZE {mmInt(宽)} mm,{mmInt(高)} mm\nCLS\n` 与 `PRINT 1\n`（恒为 1，不随份数变化）：
//!   SIZE 取面板纸宽/高经 [`mm_int`]（Java `Math.round`）取整；两者均来自 [`GenerateMeta`]，
//!   生成器不持有可变状态；
//! - 文本按 `\n` 拆分逐行输出，字高 `max(1, round(fontSize/scale*dpi/72))`，字体按字高阈值
//!   （12/16/20/28）映射到 1–5，旋转量化到 90 的倍数（负角先归一到 0–359）；文本/条码/二维码
//!   数据经 [`escape_text`] 仅把双引号双写；
//! - 图片 base64 解码后经共享 helper 最近邻缩放为单色位图，`GW` 头后按行输出大写十六进制。
//!
//! 设计意图：生成器不持有状态，输出只依赖传入的面板、数据、上下文与环境，保证同一输入的
//! 字节级确定性；每个分段重复输出 `SIZE...CLS` 与 `PRINT 1` 包裹。

use std::fmt::Write;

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
const DEFAULT_BAR_NARROW: i32 = 2;

/// 默认条码宽模块宽度（dot），对应宽窄比 2:1。
const DEFAULT_BAR_WIDE: i32 = 4;

/// EPL 指令生成器。
#[derive(Debug, Clone, Copy, Default)]
pub struct EplGenerator;

/// 生成 EPL 指令文本。
///
/// 对齐源 `EplInstructionGenerator.generate`：经公共编排逐段输出 `SIZE/CLS`、组件指令与
/// `PRINT 1`。
///
/// 形参 `panel`：标签模板面板；
/// 形参 `datas`：打印数据行列表，可为空；
/// 形参 `ctx`：打印渲染上下文；
/// 形参 `env`：指令生成环境。
pub fn generate_epl(
    panel: &PrintPanel,
    datas: &[PrintData],
    ctx: &PdfPrintContext,
    env: &InstructionEnv,
) -> String {
    EplGenerator.generate(panel, datas, ctx, env)
}

impl InstructionGenerator for EplGenerator {
    fn generate(
        &self,
        panel: &PrintPanel,
        datas: &[PrintData],
        ctx: &PdfPrintContext,
        env: &InstructionEnv,
    ) -> String {
        generate_with_emitter(&EplEmitter, panel, datas, ctx, env)
    }
}

/// EPL 指令发射器：实现源 `EplInstructionGenerator` 的各项组件指令钩子。
struct EplEmitter;

impl InstructionEmitter for EplEmitter {
    /// 标签起始指令：`SIZE {宽} mm,{高} mm\nCLS\n`。
    ///
    /// 宽高取面板纸宽/高，经 [`mm_int`]（Java `Math.round`）取整为整数毫米。
    ///
    /// 形参 `meta`：本次生成的元信息（提供面板纸宽/高）。
    fn emit_header(&self, meta: &GenerateMeta<'_>) -> String {
        format!(
            "SIZE {} mm,{} mm\nCLS\n",
            mm_int(meta.panel.paper_width),
            mm_int(meta.panel.paper_height)
        )
    }

    /// 标签结束指令：`PRINT 1\n`（恒为 1，不随上下文份数变化）。
    ///
    /// 形参 `_meta`：本次生成的元信息（结束指令与元信息无关）。
    fn emit_footer(&self, _meta: &GenerateMeta<'_>) -> String {
        "PRINT 1\n".to_owned()
    }

    /// 毫米换算为 EPL dot：`Math.round(mm * dpi / 25.4)`。
    ///
    /// 形参 `mm`：毫米值；
    /// 形参 `dpi`：当前有效 DPI。
    fn to_dots(&self, mm: f32, dpi: f32) -> i32 {
        to_dots_round(mm, dpi)
    }

    /// 输出文本组件指令：`T x,y,字体,字高,旋转,"文本"`。
    ///
    /// 字高按 `max(1, round(fontSize/scale*dpi/72))` 换算；字体按字高经 [`choose_font`]
    /// 映射到 1–5；多行按 `\n` 拆分逐行输出（保留尾部空行），每行 Y 递增一个字高；
    /// 数据经 [`escape_text`] 仅把双引号双写。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `meta`：本次生成的元信息（提供缩放与 DPI）；
    /// 形参 `model`：组件模型（字号与旋转角度）；
    /// 形参 `code_text`：已解析的文本内容，空串时静默跳过；
    /// 形参 `x`：左上角 X（dot）；
    /// 形参 `y`：左上角 Y（dot）；
    /// 形参 `_w`：宽度（dot，EPL 文本宽度由字体决定，不参与输出）；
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
        let font_height = font_height(meta, model);
        let font = choose_font(font_height);
        let rotation = epl_rotation(model.rotate);
        // 多行拆分：每行一条 T 指令，Y 递增字高（保留尾部空行）。
        for (index, line) in code_text.split('\n').enumerate() {
            let line_y = y + index as i32 * font_height;
            let _ = writeln!(
                out,
                "T {x},{line_y},{font},{font_height},{rotation},\"{}\"",
                escape_text(line)
            );
        }
    }

    /// 输出一维条码指令：`B x,y,类型,高度,0,旋转,2,4,"数据"`。
    ///
    /// 高度优先取 `codeHeight`（按缩放除以 scale 后换算 dot），否则取组件高度 `h`，均至少 1；
    /// 类型经 [`barcode_type`] 映射。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `meta`：本次生成的元信息（提供缩放与 DPI）；
    /// 形参 `model`：组件模型（条码格式、`codeHeight` 与旋转角度）；
    /// 形参 `code_text`：编码内容，空串时静默跳过；
    /// 形参 `x`：左上角 X（dot）；
    /// 形参 `y`：左上角 Y（dot）；
    /// 形参 `_w`：宽度（dot，EPL 条码宽度由窄宽与宽窄比决定，不参与输出）；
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
        let rotation = epl_rotation(model.rotate);
        let _ = writeln!(
            out,
            "B {x},{y},{barcode_type},{bar_height},0,{rotation},{DEFAULT_BAR_NARROW},{DEFAULT_BAR_WIDE},\"{}\"",
            escape_text(code_text)
        );
    }

    /// 输出二维码指令：`Q x,y,模块大小,M,2,旋转,"数据"`。
    ///
    /// 模块大小按宽度估算（每模块约 10 dot）并夹取在 1–10。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `_meta`：本次生成的元信息（EPL 二维码不二次换算）；
    /// 形参 `model`：组件模型（旋转角度）；
    /// 形参 `code_text`：编码内容，空串时静默跳过；
    /// 形参 `x`：左上角 X（dot）；
    /// 形参 `y`：左上角 Y（dot）；
    /// 形参 `w`：宽度（dot，用于估算模块大小）；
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
        let module_size = (w / 10).clamp(1, 10);
        let rotation = epl_rotation(model.rotate);
        let _ = writeln!(
            out,
            "Q {x},{y},{module_size},M,2,{rotation},\"{}\"",
            escape_text(code_text)
        );
    }

    /// 输出线条指令：`p` 为垂直线（`LO x,y,线宽,高`），`up`/`down` 近似为
    /// `LO x,y,宽,高`（宽高至少 1），其余为水平线（`LO x,y,宽,线宽`）。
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
            // 垂直线：宽度为线宽，高度为线长（至少 1）。
            Some("p") => emit_vertical_lo(out, x, y, h.max(1), thickness),
            // 斜线近似：EPL 无原生斜线指令，用 LO 画对角矩形。
            Some("up") | Some("down") => {
                let _ = writeln!(out, "LO {x},{y},{},{}", w.max(1), h.max(1));
            }
            // 默认水平线（l 或缺省）：宽度为线长（至少 1），高度为线宽。
            _ => emit_horizontal_lo(out, x, y, w.max(1), thickness),
        }
    }

    /// 输出矩形边框指令：`X x,y,线宽,宽,高`，宽高至少 1。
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
        let _ = writeln!(out, "X {x},{y},{thickness},{},{}", w.max(1), h.max(1));
    }

    /// 输出椭圆/圆形指令：EPL 无原生椭圆指令，用 `X` 方框近似（直径取宽高较小者，至少 1）。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `meta`：本次生成的元信息（提供 DPI）；
    /// 形参 `model`：组件模型（线宽）；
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
        let diameter = w.min(h).max(1);
        let _ = writeln!(out, "X {x},{y},{thickness},{diameter},{diameter}");
    }

    /// 输出图片指令：base64 解码 → 最近邻缩放为单色位图 → `GW` 头 + 每行十六进制。
    ///
    /// 空白 base64、`needPrint` 非 `Y`（空白归一为 `Y`）、非法 base64 或图片解码失败均静默跳过。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `_meta`：本次生成的元信息（EPL 位图不二次换算）；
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
        let (bytes, bytes_per_row) = scale_to_mono_hex(&image, target_w, target_h);
        let _ = writeln!(out, "GW {x},{y},{bytes_per_row},{target_h}");
        // 每行 bytesPerRow 字节，逐字节大写十六进制后换行。
        for row in bytes.chunks(bytes_per_row.max(1)) {
            let mut line = String::with_capacity(bytes_per_row * 2);
            for byte in row {
                let _ = write!(line, "{byte:02X}");
            }
            let _ = writeln!(out, "{line}");
        }
    }

    /// 输出表格单元格边框指令：四线用 `X`，其余用 `LO` 线组合。
    ///
    /// 三线为左/右/下，无底为顶/左/右，仅左右为左右；多线组合的长度与高度直接输出
    /// （与源 `emitVerticalLo`/`emitHorizontalLo` 一致，不额外做 `max(1)`）。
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
            // 四线矩形：X 画完整边框（宽高至少 1）。
            BorderType::FourLine => {
                let _ = writeln!(out, "X {x},{y},{thickness},{},{}", w.max(1), h.max(1));
            }
            // 左、右、下三线（无上边）。
            BorderType::ThreeLine => {
                emit_vertical_lo(out, x, y, h, thickness);
                emit_vertical_lo(out, right, y, h, thickness);
                emit_horizontal_lo(out, x, bottom, w, thickness);
            }
            // 上、左、右三线（无下边）。
            BorderType::NoBottom => {
                emit_horizontal_lo(out, x, y, w, thickness);
                emit_vertical_lo(out, x, y, h, thickness);
                emit_vertical_lo(out, right, y, h, thickness);
            }
            // 仅左右两线（其余值默认同此）。
            BorderType::OnlyLeftRight => {
                emit_vertical_lo(out, x, y, h, thickness);
                emit_vertical_lo(out, right, y, h, thickness);
            }
        }
    }
}

/// 输出水平 `LO` 指令（宽×线宽）。
///
/// 形参 `out`：指令缓冲区；
/// 形参 `x`：左上角 X；
/// 形参 `y`：左上角 Y；
/// 形参 `w`：宽度（dot）；
/// 形参 `thickness`：线宽（dot）。
fn emit_horizontal_lo(out: &mut String, x: i32, y: i32, w: i32, thickness: i32) {
    let _ = writeln!(out, "LO {x},{y},{w},{thickness}");
}

/// 输出垂直 `LO` 指令（线宽×高）。
///
/// 形参 `out`：指令缓冲区；
/// 形参 `x`：左上角 X；
/// 形参 `y`：左上角 Y；
/// 形参 `h`：高度（dot）；
/// 形参 `thickness`：线宽（dot）。
fn emit_vertical_lo(out: &mut String, x: i32, y: i32, h: i32, thickness: i32) {
    let _ = writeln!(out, "LO {x},{y},{thickness},{h}");
}

/// 计算文本组件字高（dot）：`max(1, round(fontSize/scale*dpi/72))`。
///
/// 字号非正时按 [`DEFAULT_FONT_SIZE`]（10pt）处理。
///
/// 形参 `meta`：本次生成的元信息（提供缩放与 DPI）；
/// 形参 `model`：组件模型（字号）。
fn font_height(meta: &GenerateMeta<'_>, model: &PrintModel) -> i32 {
    let font_size_pt = if model.font_size > 0.0 {
        model.font_size
    } else {
        DEFAULT_FONT_SIZE
    };
    java_round(divide_by_scale(font_size_pt, meta.scale) * meta.dpi / 72.0_f32).max(1)
}

/// 按字高选择 EPL 内置位图字体编号（1–5）。
///
/// 阈值对齐源 `chooseFont`：`<=12`→1、`<=16`→2、`<=20`→3、`<=28`→4，否则 5。
///
/// 形参 `font_height`：字高（dot）。
fn choose_font(font_height: i32) -> i32 {
    if font_height <= 12 {
        1
    } else if font_height <= 16 {
        2
    } else if font_height <= 20 {
        3
    } else if font_height <= 28 {
        4
    } else {
        5
    }
}

/// 将旋转角度量化为 EPL 支持的 90 倍数（0/90/180/270）。
///
/// 对齐源 `eplRotation`：先按 `((rotate % 360) + 360) % 360` 归一到 0–359，
/// 再以 `Math.round(normalized / 90f) * 90 % 360` 量化（315° 四舍五入为 360° 后归 0°）。
///
/// 形参 `rotate`：原始旋转角度。
fn epl_rotation(rotate: i32) -> i32 {
    let normalized = rotate.rem_euclid(360);
    (java_round(normalized as f32 / 90.0_f32) * 90) % 360
}

/// 转义 EPL 文本数据：双引号双写，避免破坏指令引号边界。
///
/// 形参 `text`：原始文本。
fn escape_text(text: &str) -> String {
    text.replace('"', "\"\"")
}

/// 将毫米值格式化为整数毫米（Java `Math.round` 语义，四舍五入到 i32）。
///
/// 形参 `mm`：毫米值。
fn mm_int(mm: f32) -> i32 {
    java_round(mm)
}

/// 按条码格式选择 EPL 条码类型名。
///
/// 映射：`EAN_13`→`EAN13`、`CODE_39`→`CODE39`、`EAN_8`→`EAN8`、`UPC_A`→`UPCA`，
/// 其余（含 `CODE_128` 与 `None`）默认 `CODE128`。
///
/// 形参 `code_format`：条码格式字符串。
fn barcode_type(code_format: Option<&str>) -> &'static str {
    match code_format {
        Some("EAN_13") => "EAN13",
        Some("CODE_39") => "CODE39",
        Some("EAN_8") => "EAN8",
        Some("UPC_A") => "UPCA",
        _ => "CODE128",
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
        EplEmitter, EplGenerator, barcode_type, choose_font, epl_rotation, escape_text,
        generate_epl, mm_int,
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

    /// 以单条空数据与默认上下文生成 EPL。
    ///
    /// 形参 `panel`：标签模板面板。
    fn generate_default(panel: &PrintPanel) -> String {
        generate_epl(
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

    /// 将动态图片编码为 PNG base64。
    ///
    /// 形参 `image`：待编码图片。
    fn png_base64(image: DynamicImage) -> String {
        let mut cursor = Cursor::new(Vec::new());
        image
            .write_to(&mut cursor, ImageFormat::Png)
            .expect("PNG 编码应成功");
        STANDARD.encode(cursor.into_inner())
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
        png_base64(DynamicImage::ImageRgb8(pixels))
    }

    #[test]
    fn should_emit_header_footer_and_text_like_source() {
        let panel = base_panel(vec![text_model(10, 20, 80, 20, "12345hello")]);
        assert_eq!(
            generate_default(&panel),
            "SIZE 100 mm,100 mm\nCLS\nT 80,160,3,17,0,\"hello\"\nPRINT 1\n"
        );

        // SIZE 取面板纸宽/高经 Math.round 取整；mmInt 语义直接断言。
        assert_eq!(mm_int(100.0), 100);
        assert_eq!(mm_int(100.4), 100);
        assert_eq!(mm_int(100.5), 101);
        assert_eq!(mm_int(-0.5), 0);
        assert_eq!(mm_int(f32::NAN), 0);
        assert_eq!(mm_int(f32::INFINITY), i32::MAX);
        let rounded = PrintPanel {
            paper_width: 100.5,
            paper_height: 60.4,
            ..PrintPanel::default()
        };
        assert_eq!(
            generate_epl(
                &rounded,
                &[],
                &PdfPrintContext::create_default(),
                &fixed_env()
            ),
            "SIZE 101 mm,60 mm\nCLS\nPRINT 1\n"
        );

        // PRINT 恒为 1，不随上下文份数变化。
        let ctx = PdfPrintContext {
            copies: 3,
            ..PdfPrintContext::create_default()
        };
        let output = generate_epl(
            &base_panel(vec![text_model(10, 10, 80, 20, "12345x")]),
            &[PrintData::new()],
            &ctx,
            &fixed_env(),
        );
        assert!(output.ends_with("PRINT 1\n"), "{output}");

        // 字体阈值边界：<=12→1、<=16→2、<=20→3、<=28→4，否则 5。
        assert_eq!(choose_font(0), 1);
        assert_eq!(choose_font(12), 1);
        assert_eq!(choose_font(13), 2);
        assert_eq!(choose_font(16), 2);
        assert_eq!(choose_font(17), 3);
        assert_eq!(choose_font(20), 3);
        assert_eq!(choose_font(21), 4);
        assert_eq!(choose_font(28), 4);
        assert_eq!(choose_font(29), 5);

        // 字号 pt -> 字高 dot：8pt→23（字体 4）、16pt→45（5）、24pt→68（5）、40pt→113（5）。
        for (font_size, font, font_height) in
            [(8.0, 4, 23), (16.0, 5, 45), (24.0, 5, 68), (40.0, 5, 113)]
        {
            let mut model = text_model(10, 10, 80, 20, "12345x");
            model.font_size = font_size;
            let output = generate_default(&base_panel(vec![model]));
            assert!(
                output.contains(&format!("T 80,80,{font},{font_height},0,\"x\"\n")),
                "font_size={font_size}: {output}"
            );
        }

        // fontSize<=0 使用默认 10pt：round(10*203/72)=28，字体 4。
        let mut default_font = text_model(10, 10, 80, 20, "12345x");
        default_font.font_size = 0.0;
        assert!(
            generate_default(&base_panel(vec![default_font])).contains("T 80,80,4,28,0,\"x\"\n")
        );

        // 缩放 2：8pt/2=4pt→round(4*203/72)=11（字体 1）；坐标同除缩放。
        let mut scaled = text_model(10, 10, 80, 20, "12345x");
        scaled.font_size = 8.0;
        let mut scaled_panel = base_panel(vec![scaled]);
        scaled_panel.paper_scale = 2;
        assert!(
            generate_default(&scaled_panel).contains("T 40,40,1,11,0,\"x\"\n"),
            "{}",
            generate_default(&scaled_panel)
        );

        // 多行按 \n 拆分（保留尾空行），Y 递增字高；双引号双写、反斜杠原样。
        let multiline = base_panel(vec![
            text_model(10, 10, 80, 20, "12345A\nB\n"),
            text_model(10, 30, 80, 20, "12345\"引号\"\\反斜杠"),
        ]);
        let expected = "SIZE 100 mm,100 mm\n\
CLS\n\
T 80,80,3,17,0,\"A\"\n\
T 80,97,3,17,0,\"B\"\n\
T 80,114,3,17,0,\"\"\n\
T 80,240,3,17,0,\"\"\"引号\"\"\\反斜杠\"\n\
PRINT 1\n";
        assert_eq!(generate_default(&multiline), expected);
        assert_eq!(escape_text("\"引号\"\\反斜杠"), "\"\"引号\"\"\\反斜杠");

        // 空文本（5 字符前缀后为空）静默跳过。
        let empty = base_panel(vec![text_model(10, 10, 80, 20, "12345")]);
        assert_eq!(
            generate_default(&empty),
            "SIZE 100 mm,100 mm\nCLS\nPRINT 1\n"
        );
    }

    #[test]
    fn should_emit_barcodes_with_format_height_rotation_and_escape() {
        let formats = [
            ("EAN_13", "EAN13", "6901234567892"),
            ("EAN_8", "EAN8", "96385074"),
            ("CODE_39", "CODE39", "ABC-123"),
            ("UPC_A", "UPCA", "012345678905"),
            ("CODE_128", "CODE128", "1234567890"),
            ("CODE_93", "CODE128", "ABC123"),
            ("ITF", "CODE128", "1234567890"),
            ("PDF_417", "CODE128", "PDFDATA"),
            ("UNKNOWN", "CODE128", "XYZ"),
        ];
        for (format, expected_type, text) in formats {
            let model = barcode_model(10, 10, 80, 40, format, text);
            assert_eq!(
                generate_default(&base_panel(vec![model])),
                format!(
                    "SIZE 100 mm,100 mm\nCLS\nB 80,80,{expected_type},320,0,0,2,4,\"{text}\"\nPRINT 1\n"
                ),
                "format={format}"
            );
        }
        assert_eq!(barcode_type(None), "CODE128");

        // codeHeight=0 回退到组件高度 20mm→160dot。
        let mut fallback = barcode_model(10, 10, 80, 20, "CODE_128", "X");
        fallback.code_height = 0;
        assert!(
            generate_default(&base_panel(vec![fallback]))
                .contains("B 80,80,CODE128,160,0,0,2,4,\"X\"\n")
        );

        // codeHeight>0 优先：30mm→240dot。
        let mut tall = barcode_model(10, 10, 80, 20, "CODE_128", "ROT");
        tall.code_height = 30;
        tall.rotate = 90;
        assert!(
            generate_default(&base_panel(vec![tall]))
                .contains("B 80,80,CODE128,240,0,90,2,4,\"ROT\"\n")
        );

        // scale=2：codeHeight 30/2=15mm→120dot；坐标 10/2=5mm→40dot。
        let mut scaled = barcode_model(10, 10, 80, 40, "CODE_128", "S");
        scaled.code_height = 30;
        let mut panel = base_panel(vec![scaled]);
        panel.paper_scale = 2;
        assert!(generate_default(&panel).contains("B 40,40,CODE128,120,0,0,2,4,\"S\"\n"));

        // 旋转量化：0/90/180/270 与任意角、负角、超 360 角。
        for (rotate, expected) in [
            (0, 0),
            (90, 90),
            (180, 180),
            (270, 270),
            (360, 0),
            (450, 90),
            (-90, 270),
            (-450, 270),
            (30, 0),
            (45, 90),
            (134, 90),
            (135, 180),
            (225, 270),
            (315, 0),
            (404, 0),
            (405, 90),
        ] {
            assert_eq!(epl_rotation(rotate), expected, "rotate={rotate}");
        }

        // 空 codeText 静默跳过；双引号双写。
        let empty = base_panel(vec![barcode_model(10, 10, 80, 40, "CODE_128", "")]);
        assert_eq!(
            generate_default(&empty),
            "SIZE 100 mm,100 mm\nCLS\nPRINT 1\n"
        );
        let escaped = base_panel(vec![barcode_model(10, 10, 80, 40, "CODE_128", r#"A"B"#)]);
        assert!(generate_default(&escaped).contains("B 80,80,CODE128,320,0,0,2,4,\"A\"\"B\"\n"));
    }

    #[test]
    fn should_emit_qrcodes_with_module_clamp_rotation_and_escape() {
        let panel = base_panel(vec![qrcode_model(10, 10, 30, 30, "QR")]);
        assert_eq!(
            generate_default(&panel),
            "SIZE 100 mm,100 mm\nCLS\nQ 80,80,10,M,2,0,\"QR\"\nPRINT 1\n"
        );

        // 模块大小 clamp(w/10, 1, 10)：5mm→40dot→4；1mm→8dot→0→1；100mm→799dot→10。
        for (width, module) in [(5, 4), (1, 1), (100, 10), (0, 1)] {
            let model = qrcode_model(10, 10, width, 10, "QR");
            let output = generate_default(&base_panel(vec![model]));
            assert!(
                output.contains(&format!("Q 80,80,{module},M,2,0,\"QR\"\n")),
                "width={width}: {output}"
            );
        }

        // 旋转与转义；空文本跳过。
        let mut rotated = qrcode_model(10, 10, 20, 20, r#"A"B"#);
        rotated.rotate = 180;
        let output = generate_default(&base_panel(vec![rotated]));
        assert!(output.contains("Q 80,80,10,M,2,180,\"A\"\"B\"\n"));
        let empty = base_panel(vec![qrcode_model(10, 10, 30, 30, "")]);
        assert_eq!(
            generate_default(&empty),
            "SIZE 100 mm,100 mm\nCLS\nPRINT 1\n"
        );
    }

    #[test]
    fn should_emit_lines_boxes_and_ellipses_like_source() {
        // 水平线（codeFormat=l 与缺省均走水平线）。
        let mut horizontal = base_shape("line", 10, 10, 80, 5);
        horizontal.code_format = Some("l".to_owned());
        assert_eq!(
            generate_default(&base_panel(vec![horizontal])),
            "SIZE 100 mm,100 mm\nCLS\nLO 80,80,639,3\nPRINT 1\n"
        );
        let default_line = base_panel(vec![base_shape("line", 10, 10, 80, 5)]);
        assert!(generate_default(&default_line).contains("LO 80,80,639,3\n"));

        // 垂直线 p：线宽×高；borderWidth=2→线宽 6。
        let mut vertical = base_shape("line", 10, 10, 5, 80);
        vertical.code_format = Some("p".to_owned());
        vertical.border_width = 2;
        assert_eq!(
            generate_default(&base_panel(vec![vertical])),
            "SIZE 100 mm,100 mm\nCLS\nLO 80,80,6,639\nPRINT 1\n"
        );

        // 斜线 up/down 近似 LO 矩形（宽高至少 1）。
        let mut up = base_shape("line", 15, 12, 40, 20);
        up.code_format = Some("up".to_owned());
        assert!(generate_default(&base_panel(vec![up])).contains("LO 120,96,320,160\n"));
        let mut down = base_shape("line", 60, 12, 40, 20);
        down.code_format = Some("down".to_owned());
        assert!(generate_default(&base_panel(vec![down])).contains("LO 480,96,320,160\n"));
        let mut zero_diagonal = base_shape("line", 10, 10, 0, 0);
        zero_diagonal.code_format = Some("up".to_owned());
        assert!(generate_default(&base_panel(vec![zero_diagonal])).contains("LO 80,80,1,1\n"));

        // 矩形：borderWidth=2→线宽 6；宽 0 按 1。
        let mut box_model = base_shape("box", 10, 10, 80, 50);
        box_model.border_width = 2;
        assert_eq!(
            generate_default(&base_panel(vec![box_model])),
            "SIZE 100 mm,100 mm\nCLS\nX 80,80,6,639,400\nPRINT 1\n"
        );
        let mut zero_box = base_shape("box", 10, 10, 0, 5);
        zero_box.border_width = 0;
        assert!(generate_default(&base_panel(vec![zero_box])).contains("X 80,80,1,1,40\n"));

        // 圆/椭圆用 X 方框近似（直径 min(w,h)，至少 1）。
        let circle = base_panel(vec![base_shape("circle", 5, 65, 30, 30)]);
        assert!(generate_default(&circle).contains("X 40,519,3,240,240\n"));
        let ellipse = base_panel(vec![base_shape("ellipse", 40, 65, 50, 25)]);
        assert!(generate_default(&ellipse).contains("X 320,519,3,200,200\n"));
        let narrow = base_panel(vec![base_shape("circle", 0, 0, 40, 10)]);
        assert!(generate_default(&narrow).contains("X 0,0,3,80,80\n"));

        // circleRectangle 近似为 X 矩形；breakeLine/arrow 简化为水平线。
        let rounded = base_panel(vec![base_shape("circleRectangle", 5, 95, 40, 15)]);
        assert!(generate_default(&rounded).contains("X 40,759,3,320,120\n"));
        let broken = base_panel(vec![base_shape("breakeLine", 50, 95, 40, 8)]);
        assert!(generate_default(&broken).contains("LO 400,759,320,3\n"));
        let arrow = base_panel(vec![base_shape("arrow", 100, 95, 40, 8)]);
        assert!(generate_default(&arrow).contains("LO 799,759,320,3\n"));

        // 300 DPI：10mm→118dot，线宽 round(1*300/72)=4。
        let ctx_300 = PdfPrintContext::new(300.0, PageOrientation::Portrait, 1, false, false)
            .expect("上下文应合法");
        let output = generate_epl(
            &base_panel(vec![base_shape("box", 10, 10, 10, 10)]),
            &[PrintData::new()],
            &ctx_300,
            &fixed_env(),
        );
        assert_eq!(
            output,
            "SIZE 100 mm,100 mm\nCLS\nX 118,118,4,118,118\nPRINT 1\n"
        );
    }

    #[test]
    fn should_emit_images_and_skip_blank_invalid_or_not_print() {
        let panel = base_panel(Vec::new());
        let meta = meta_for(&panel);
        let emitter = EplEmitter;
        let base64 = nine_pixel_png_base64();
        let mut model = PrintModel {
            classify: Some("image".to_owned()),
            ..PrintModel::default()
        };

        // 9×1：前 8 黑最后 1 白 → 每行 2 字节 FF 00，逐行换行。
        let mut out = String::new();
        emitter.emit_image(&mut out, &meta, &model, &base64, 0, 0, 9, 1);
        assert_eq!(out, "GW 0,0,2,1\nFF00\n");

        // 2×1：黑+白 → 1 字节 0x80。
        let mut two = RgbImage::new(2, 1);
        two.put_pixel(0, 0, Rgb([0, 0, 0]));
        two.put_pixel(1, 0, Rgb([255, 255, 255]));
        let two_base64 = png_base64(DynamicImage::ImageRgb8(two));
        out.clear();
        emitter.emit_image(&mut out, &meta, &model, &two_base64, 0, 0, 2, 1);
        assert_eq!(out, "GW 0,0,1,1\n80\n");

        // 2×2 多行：左上/右下黑，右上/左下白 → 行 80、40。
        let mut checker = RgbImage::new(2, 2);
        checker.put_pixel(0, 0, Rgb([0, 0, 0]));
        checker.put_pixel(1, 0, Rgb([255, 255, 255]));
        checker.put_pixel(0, 1, Rgb([255, 255, 255]));
        checker.put_pixel(1, 1, Rgb([0, 0, 0]));
        let checker_base64 = png_base64(DynamicImage::ImageRgb8(checker));
        out.clear();
        emitter.emit_image(&mut out, &meta, &model, &checker_base64, 0, 0, 2, 2);
        assert_eq!(out, "GW 0,0,1,2\n80\n40\n");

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
        assert_eq!(out, "GW 0,0,2,1\nFF00\n");

        // 生成路径：image 取 preValue，dynImage 取解析后的文本；8mm→64dot，bpr=8。
        let mut pixels = RgbImage::new(8, 8);
        for pixel in pixels.pixels_mut() {
            *pixel = Rgb([0, 0, 0]);
        }
        let black_base64 = png_base64(DynamicImage::ImageRgb8(pixels));
        let mut image = base_shape("image", 5, 5, 8, 8);
        image.pre_value = Some(black_base64.clone());
        image.need_print = Some("Y".to_owned());
        let mut dyn_image = base_shape("dynImage", 20, 5, 8, 8);
        dyn_image.code_text = Some("$P{img}".to_owned());
        let panel = base_panel(vec![image, dyn_image]);
        let output = generate_epl(
            &panel,
            &[data(vec![("img", Value::String(black_base64))])],
            &PdfPrintContext::create_default(),
            &fixed_env(),
        );
        assert!(
            output.contains("GW 40,40,8,64\nFFFFFFFFFFFFFFFF\n"),
            "{output}"
        );
        assert!(
            output.contains("GW 160,40,8,64\nFFFFFFFFFFFFFFFF\n"),
            "{output}"
        );
    }

    #[test]
    fn should_emit_table_borders_for_all_types() {
        let panel = base_panel(Vec::new());
        let meta = meta_for(&panel);
        let emitter = EplEmitter;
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
        assert_eq!(out, "X 80,40,3,100,50\n");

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
        assert_eq!(out, "LO 80,40,3,50\nLO 180,40,3,50\nLO 80,90,100,3\n");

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
        assert_eq!(out, "LO 80,40,100,3\nLO 80,40,3,50\nLO 180,40,3,50\n");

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
        assert_eq!(out, "LO 80,40,3,50\nLO 180,40,3,50\n");

        // 多线边框 h/w 直接输出（与源一致）；四线矩形做 max(1)。
        out.clear();
        emitter.emit_table_border(&mut out, &meta, &table, 0, 0, 0, 0, BorderType::ThreeLine);
        assert_eq!(out, "LO 0,0,3,0\nLO 0,0,3,0\nLO 0,0,0,3\n");
        out.clear();
        emitter.emit_table_border(&mut out, &meta, &table, 0, 0, 0, 0, BorderType::FourLine);
        assert_eq!(out, "X 0,0,3,1,1\n");

        // 线宽取表格组件：borderWidth=0→1。
        let mut thin = table.clone();
        thin.border_width = 0;
        out.clear();
        emitter.emit_table_border(&mut out, &meta, &thin, 10, 20, 30, 40, BorderType::FourLine);
        assert_eq!(out, "X 10,20,1,30,40\n");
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
        let snapshot = "SIZE 100 mm,100 mm\n\
CLS\n\
X 80,80,3,639,400\n\
LO 80,519,639,3\n\
T 80,679,3,17,0,\"hello\"\n\
B 80,879,CODE128,320,0,0,2,4,\"1234567890\"\n\
PRINT 1\n";
        let first = generate_epl(&panel, &datas, &ctx, &env);
        let second = EplGenerator.generate(&panel, &datas, &ctx, &env);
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
        let output = generate_epl(
            &base_panel(vec![text, box_model]),
            &[PrintData::new()],
            &ctx,
            &env,
        );
        assert_eq!(output, "SIZE 100 mm,100 mm\nCLS\nPRINT 1\n");

        // needPrint 空白视为默认打印。
        let mut blank = text_model(10, 10, 80, 20, "12345hello");
        blank.need_print = Some(" ".to_owned());
        let output = generate_epl(&base_panel(vec![blank]), &[PrintData::new()], &ctx, &env);
        assert!(output.contains("T 80,80,3,17,0,\"hello\"\n"));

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
        let output = generate_epl(&base_panel(vec![table, detail]), &[row.clone()], &ctx, &env);
        assert_eq!(output, "SIZE 100 mm,100 mm\nCLS\nPRINT 1\n");

        // 表格正常但表格内组件 N：边框保留、组件跳过。
        let mut table = base_shape("table", 10, 10, 80, 50);
        table.pre_value = Some("10".to_owned());
        let mut detail = var_text_model(12, 25, 30, 8, "$T{col1}");
        detail.in_table = true;
        detail.need_print = Some("N".to_owned());
        let output = generate_epl(&base_panel(vec![table, detail]), &[row], &ctx, &env);
        assert!(output.contains("X "), "边框应保留：{output}");
        assert!(!output.contains("\nT "), "N 单元格不应输出：{output}");

        // 空数据按一个占位标签输出一组 SIZE...PRINT。
        let panel = base_panel(vec![text_model(10, 10, 80, 20, "12345empty")]);
        let output = generate_epl(&panel, &[], &ctx, &env);
        assert_eq!(output.matches("SIZE 100 mm,100 mm").count(), 1);
        assert!(output.contains("T 80,80,3,17,0,\"empty\"\n"));
        // 空模板空数据：兜底一个空标签（面板默认纸宽/高 0）。
        assert_eq!(
            generate_epl(&PrintPanel::default(), &[], &ctx, &env),
            "SIZE 0 mm,0 mm\nCLS\nPRINT 1\n"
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
        let output = generate_epl(&panel, &[PrintData::new()], &ctx, &env);
        assert_eq!(
            output,
            "SIZE 0 mm,0 mm\nCLS\nX 104,192,3,240,320\nPRINT 1\n"
        );

        // 300 DPI：10mm→118dot，线宽 round(1*300/72)=4。
        let ctx_300 = PdfPrintContext::new(300.0, PageOrientation::Portrait, 1, false, false)
            .expect("上下文应合法");
        let panel = base_panel(vec![base_shape("box", 10, 10, 10, 10)]);
        let output = generate_epl(&panel, &[PrintData::new()], &ctx_300, &env);
        assert_eq!(
            output,
            "SIZE 100 mm,100 mm\nCLS\nX 118,118,4,118,118\nPRINT 1\n"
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
        let output = generate_epl(
            &panel,
            &[data_map],
            &PdfPrintContext::create_default(),
            &fixed_env(),
        );
        let expected = "SIZE 100 mm,20 mm\n\
CLS\n\
X 80,80,3,639,48\n\
T 96,80,2,14,0,\"r0\"\n\
T 360,80,2,14,0,\"12345首行\"\n\
PRINT 1\n\
SIZE 100 mm,20 mm\n\
CLS\n\
X 80,0,3,639,32\n\
LO 80,32,3,48\n\
LO 719,32,3,48\n\
LO 80,80,639,3\n\
T 96,32,2,14,0,\"r1\"\n\
LO 80,80,3,48\n\
LO 719,80,3,48\n\
LO 80,128,639,3\n\
T 96,80,2,14,0,\"r2\"\n\
PRINT 1\n";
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
        let output = generate_epl(
            &panel,
            &[row],
            &PdfPrintContext::create_default(),
            &fixed_env(),
        );
        assert!(
            output.contains("B 80,80,CODE128,80,0,0,2,4,\"DYN-CODE\"\n"),
            "{output}"
        );
        assert!(
            output.contains("B 80,160,CODE128,80,0,0,2,4,\"$P{code}/$T{col}\"\n"),
            "{output}"
        );
        assert!(
            output.contains("Q 80,240,10,M,2,0,\"DYN-QR\"\n"),
            "{output}"
        );
        assert!(
            output.contains("Q 80,320,10,M,2,0,\"$P{qr}/$T{col}\"\n"),
            "{output}"
        );
    }
}
