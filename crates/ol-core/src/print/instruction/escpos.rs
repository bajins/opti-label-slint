//! ESC/POS 指令生成器：对齐源 `EscPosInstructionGenerator`。
//!
//! 核心逻辑：
//! - [`EscPosGenerator`] 实现 [`InstructionGenerator`]，委托公共编排 [`generate_with_emitter`]；
//! - `EscPosEmitter` 实现 [`InstructionEmitter`]，按可读标记文本输出头尾、文本、条码、二维码、
//!   线条、矩形、椭圆、图片与表格边框指令；输出绝不包含 0x1B/0x1D 原始控制字节；
//! - 头尾 `ESC @\n` 与 `ESC d 1\n` 为固定可读标记；文本按 `ESC a {对齐}\n` + `GS ! {字号}\n`
//!   逐行输出，字号放大倍数 `k = clamp(java_round((fontSize>0?fontSize:8)/8), 1, 8)` 且
//!   `k<=1 ? 0 : k | (k<<3)`；条码/二维码的数据长度取 UTF-16 码元数（对齐 Java `String.length()`）；
//! - 线条/矩形/椭圆/表格边框为字符近似：水平线 `-`×`max(1, max(1,w)/8)`，字符框列数
//!   `max(2, max(1,w)/8)`、行数 `min(5, max(2, max(1,h)/16))`，椭圆用 `*` 且边长取 `min(w,h)`；
//! - 图片 base64 解码后经共享 helper 最近邻缩放为单色位图，`GS v 0 0` 头按小端低/高字节输出
//!   宽高，位图字节逐字节大写十六进制。
//!
//! 设计意图：生成器不持有状态，输出只依赖传入的面板、数据、上下文与环境，保证同一输入的
//! 字节级确定性；每个分段重复输出 `ESC @` 与 `ESC d 1` 包裹。

use std::fmt::Write;
use std::iter::repeat_n;

use crate::javacompat::floatdec::DEFAULT_DIV_SCALE;
use crate::javacompat::floatdec::div;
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
use crate::print::instruction::scale_to_mono_hex;
use crate::print::instruction::to_dots_round;
use crate::print::model::PrintModel;
use crate::print::model::PrintPanel;
use crate::print::plan::BorderType;

/// 默认字号（pt），模板未指定或非正时使用。
const DEFAULT_FONT_SIZE: f32 = 8.0;

/// 字号每放大 1 倍对应的 pt 步长（源 `fontSizeCode` 中除以 8）。
const FONT_SCALE_STEP_PT: f32 = 8.0;

/// 字号放大倍数上限。
const MAX_FONT_SCALE: i32 = 8;

/// 字符近似时每字符占用的 dot 数（约 1mm@203DPI）。
const DOTS_PER_CHAR: i32 = 8;

/// 字符近似时每行占用的 dot 数（约 2mm@203DPI）。
const DOTS_PER_ROW: i32 = 16;

/// 字符边框最大行数上限。
const MAX_BORDER_ROWS: i32 = 5;

/// 二维码模块尺寸估算分母（每模块约 40 dot）。
const QR_MODULE_DOTS: f32 = 40.0;

/// 二维码模块尺寸下限。
const QR_MIN_MODULE_SIZE: i32 = 1;

/// 二维码模块尺寸上限。
const QR_MAX_MODULE_SIZE: i32 = 16;

/// ESC/POS 指令生成器。
#[derive(Debug, Clone, Copy, Default)]
pub struct EscPosGenerator;

/// 生成 ESC/POS 指令文本。
///
/// 对齐源 `EscPosInstructionGenerator.generate`：经公共编排逐段输出 `ESC @`、组件指令与
/// `ESC d 1`。
///
/// 形参 `panel`：标签模板面板；
/// 形参 `datas`：打印数据行列表，可为空；
/// 形参 `ctx`：打印渲染上下文；
/// 形参 `env`：指令生成环境。
pub fn generate_escpos(
    panel: &PrintPanel,
    datas: &[PrintData],
    ctx: &PdfPrintContext,
    env: &InstructionEnv,
) -> String {
    EscPosGenerator.generate(panel, datas, ctx, env)
}

impl InstructionGenerator for EscPosGenerator {
    fn generate(
        &self,
        panel: &PrintPanel,
        datas: &[PrintData],
        ctx: &PdfPrintContext,
        env: &InstructionEnv,
    ) -> String {
        generate_with_emitter(&EscPosEmitter, panel, datas, ctx, env)
    }
}

/// ESC/POS 指令发射器：实现源 `EscPosInstructionGenerator` 的各项组件指令钩子。
struct EscPosEmitter;

impl InstructionEmitter for EscPosEmitter {
    /// 标签起始指令：`ESC @\n`（可读标记文本，不输出 0x1B 控制字节）。
    ///
    /// 形参 `_meta`：本次生成的元信息（起始指令与元信息无关）。
    fn emit_header(&self, _meta: &GenerateMeta<'_>) -> String {
        "ESC @\n".to_owned()
    }

    /// 标签结束指令：`ESC d 1\n`（可读标记文本，不输出 0x1B 控制字节）。
    ///
    /// 形参 `_meta`：本次生成的元信息（结束指令与元信息无关）。
    fn emit_footer(&self, _meta: &GenerateMeta<'_>) -> String {
        "ESC d 1\n".to_owned()
    }

    /// 毫米换算为 ESC/POS dot：`Math.round(mm * dpi / 25.4)`。
    ///
    /// 形参 `mm`：毫米值；
    /// 形参 `dpi`：当前有效 DPI。
    fn to_dots(&self, mm: f32, dpi: f32) -> i32 {
        to_dots_round(mm, dpi)
    }

    /// 输出文本组件指令：`ESC a {对齐}\n` + `GS ! {字号}\n` + 逐行文本 `\n`。
    ///
    /// 对齐码经 [`align_code`] 映射（left→0/center→1/right→2）；字号码经 [`font_size_code`]
    /// 计算；多行按 `\n` 拆分（保留尾部空行）；空文本静默跳过。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `_meta`：本次生成的元信息（ESC/POS 文本按行推进，不参与输出）；
    /// 形参 `model`：组件模型（对齐方式与字号）；
    /// 形参 `code_text`：已解析的文本内容，空串时静默跳过；
    /// 形参 `_x`：左上角 X（dot，行式打印不用于文本定位）；
    /// 形参 `_y`：左上角 Y（dot，行式打印不用于文本定位）；
    /// 形参 `_w`：宽度（dot，不参与输出）；
    /// 形参 `_h`：高度（dot，不参与输出）。
    #[allow(clippy::too_many_arguments)]
    fn emit_text(
        &self,
        out: &mut String,
        _meta: &GenerateMeta<'_>,
        model: &PrintModel,
        code_text: &str,
        _x: i32,
        _y: i32,
        _w: i32,
        _h: i32,
    ) {
        if code_text.is_empty() {
            return;
        }
        let align = align_code(model.font_align.as_deref());
        let font_code = font_size_code(model.font_size);
        let _ = writeln!(out, "ESC a {align}");
        let _ = writeln!(out, "GS ! {font_code}");
        // 多行文本按 \n 拆分逐行输出（保留尾部空行），每行以 LF 推进。
        for line in code_text.split('\n') {
            out.push_str(line);
            out.push('\n');
        }
    }

    /// 输出一维条码指令：`GS k {m} {n} {数据}\n`。
    ///
    /// `m` 经 [`barcode_mode`] 按条码格式映射；`n` 为数据的 UTF-16 码元数（对齐 Java
    /// `String.length()`）；空数据静默跳过。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `_meta`：本次生成的元信息（ESC/POS 条码不参与坐标换算）；
    /// 形参 `model`：组件模型（条码格式）；
    /// 形参 `code_text`：编码内容，空串时静默跳过；
    /// 形参 `_x`：左上角 X（dot，不参与输出）；
    /// 形参 `_y`：左上角 Y（dot，不参与输出）；
    /// 形参 `_w`：宽度（dot，不参与输出）；
    /// 形参 `_h`：高度（dot，不参与输出）。
    #[allow(clippy::too_many_arguments)]
    fn emit_barcode(
        &self,
        out: &mut String,
        _meta: &GenerateMeta<'_>,
        model: &PrintModel,
        code_text: &str,
        _x: i32,
        _y: i32,
        _w: i32,
        _h: i32,
    ) {
        if code_text.is_empty() {
            return;
        }
        let mode = barcode_mode(model.code_format.as_deref());
        let length = utf16_len(code_text);
        let _ = writeln!(out, "GS k {mode} {length} {code_text}");
    }

    /// 输出二维码指令：`GS ( k` 五行可读标记（模型/尺寸/纠错/存数据/打印）。
    ///
    /// 模块尺寸经 [`qr_size`] 按宽度估算并夹取在 1–16；纠错码经 [`qr_error_code`] 映射
    /// （L→0/M→1/Q→2/H→3，默认 2）；数据长度为 UTF-16 码元数；空数据静默跳过。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `_meta`：本次生成的元信息（ESC/POS 二维码不参与二次换算）；
    /// 形参 `model`：组件模型（纠错等级）；
    /// 形参 `code_text`：编码内容，空串时静默跳过；
    /// 形参 `_x`：左上角 X（dot，不参与输出）；
    /// 形参 `_y`：左上角 Y（dot，不参与输出）；
    /// 形参 `w`：宽度（dot，用于估算模块尺寸）；
    /// 形参 `_h`：高度（dot，不参与输出）。
    #[allow(clippy::too_many_arguments)]
    fn emit_qrcode(
        &self,
        out: &mut String,
        _meta: &GenerateMeta<'_>,
        model: &PrintModel,
        code_text: &str,
        _x: i32,
        _y: i32,
        w: i32,
        _h: i32,
    ) {
        if code_text.is_empty() {
            return;
        }
        let size = qr_size(w);
        let error = qr_error_code(model.qr_error_level.as_deref());
        let data_len = utf16_len(code_text);
        // 模型设置：cn=49 fn=49 n=2（标准模型）。
        let _ = writeln!(out, "GS ( k 49 49 2");
        // 模块尺寸：cn=49 fn=50 n=size。
        let _ = writeln!(out, "GS ( k 49 50 {size}");
        // 纠错等级：cn=49 fn=51 n=ec（0=L/1=M/2=Q/3=H）。
        let _ = writeln!(out, "GS ( k 49 51 {error}");
        // 存数据：cn=49 fn=80 m=0 dataLen data。
        let _ = writeln!(out, "GS ( k 49 80 0 {data_len} {code_text}");
        // 打印符号：cn=49 fn=81 m=0。
        let _ = writeln!(out, "GS ( k 49 81 0");
    }

    /// 输出线条指令：垂直线 `|`、斜线 `/` 或 `\`、水平线 `-`×`max(1, max(1,w)/8)`。
    ///
    /// 方向取组件 `codeFormat`：`p`→`|`、`up`→`/`、`down`→`\`，其余（`l`/缺省/其他）走水平线。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `_meta`：本次生成的元信息（ESC/POS 字符近似不参与二次换算）；
    /// 形参 `model`：组件模型（方向 `codeFormat`）；
    /// 形参 `_x`：左上角 X（dot，不参与输出）；
    /// 形参 `_y`：左上角 Y（dot，不参与输出）；
    /// 形参 `w`：宽度（dot，用于估算水平线字符数）；
    /// 形参 `_h`：高度（dot，不参与输出）。
    fn emit_line(
        &self,
        out: &mut String,
        _meta: &GenerateMeta<'_>,
        model: &PrintModel,
        _x: i32,
        _y: i32,
        w: i32,
        _h: i32,
    ) {
        match model.code_format.as_deref() {
            // 垂直线：行式打印机无法纵向绘制，用单字符 | 占位。
            Some("p") => out.push_str("|\n"),
            // 左下到右上斜线。
            Some("up") => out.push_str("/\n"),
            // 左上到右下斜线。
            Some("down") => out.push_str("\\\n"),
            // 默认水平线（l/缺省/其他）：按宽度生成 - 串。
            _ => {
                let chars = (w.max(1) / DOTS_PER_CHAR).max(1);
                out.extend(repeat_n('-', chars as usize));
                out.push('\n');
            }
        }
    }

    /// 输出矩形边框指令：`+`/`-`/`|` 字符边框近似。
    ///
    /// 列数 `max(2, max(1,w)/8)`、行数 `min(5, max(2, max(1,h)/16))`。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `_meta`：本次生成的元信息（字符近似不参与二次换算）；
    /// 形参 `_model`：组件模型（ESC/POS 矩形不读取样式属性）；
    /// 形参 `_x`：左上角 X（dot，不参与输出）；
    /// 形参 `_y`：左上角 Y（dot，不参与输出）；
    /// 形参 `w`：宽度（dot）；
    /// 形参 `h`：高度（dot）。
    fn emit_box(
        &self,
        out: &mut String,
        _meta: &GenerateMeta<'_>,
        _model: &PrintModel,
        _x: i32,
        _y: i32,
        w: i32,
        h: i32,
    ) {
        append_char_box(out, '+', '-', '|', w, h);
    }

    /// 输出椭圆/圆形指令：`*` 字符边框近似（边长取 `min(w,h)`）。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `_meta`：本次生成的元信息（字符近似不参与二次换算）；
    /// 形参 `_model`：组件模型（ESC/POS 椭圆不读取样式属性）；
    /// 形参 `_x`：左上角 X（dot，不参与输出）；
    /// 形参 `_y`：左上角 Y（dot，不参与输出）；
    /// 形参 `w`：宽度（dot）；
    /// 形参 `h`：高度（dot）。
    fn emit_ellipse(
        &self,
        out: &mut String,
        _meta: &GenerateMeta<'_>,
        _model: &PrintModel,
        _x: i32,
        _y: i32,
        w: i32,
        h: i32,
    ) {
        // 椭圆取宽高较小者为直径参考。
        let diameter = w.min(h);
        append_char_box(out, '*', '*', '*', diameter, diameter);
    }

    /// 输出图片指令：`GS v 0 0 {xL} {xH} {yL} {yH} {hex}\n`。
    ///
    /// 空白 base64、`needPrint` 非 `Y`（空白归一为 `Y`）、非法 base64 或图片解码失败均静默跳过；
    /// 宽高取 `max(1, w/h)`，低/高字节按小端拆分，位图字节逐字节大写十六进制。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `_meta`：本次生成的元信息（ESC/POS 位图不参与二次换算）；
    /// 形参 `model`：组件模型（`needPrint` 判定）；
    /// 形参 `base64`：图片 base64 数据；
    /// 形参 `_x`：左上角 X（dot，不参与输出）；
    /// 形参 `_y`：左上角 Y（dot，不参与输出）；
    /// 形参 `w`：宽度（dot）；
    /// 形参 `h`：高度（dot）。
    #[allow(clippy::too_many_arguments)]
    fn emit_image(
        &self,
        out: &mut String,
        _meta: &GenerateMeta<'_>,
        model: &PrintModel,
        base64: &str,
        _x: i32,
        _y: i32,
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
        // GS v 0 m xL xH yL yH d1...dn；m=0 正常模式，宽高按小端低/高字节拆分。
        let x_low = target_w & 0xFF;
        let x_high = (target_w >> 8) & 0xFF;
        let y_low = target_h & 0xFF;
        let y_high = (target_h >> 8) & 0xFF;
        let _ = write!(out, "GS v 0 0 {x_low} {x_high} {y_low} {y_high} ");
        for byte in &bytes {
            let _ = write!(out, "{byte:02X}");
        }
        out.push('\n');
    }

    /// 输出表格单元格边框指令：`+`/`-`/`|` 字符组合。
    ///
    /// 列数 `max(2, max(1,w)/8)`；四线输出顶/中/底，三线输出中/底，无底输出顶/中，
    /// 仅左右输出中；高度不参与输出。
    ///
    /// 形参 `out`：指令缓冲区；
    /// 形参 `_meta`：本次生成的元信息（字符边框不参与二次换算）；
    /// 形参 `_table_model`：表格组件模型（ESC/POS 边框不读取样式属性）；
    /// 形参 `_x`：左上角 X（dot，不参与输出）；
    /// 形参 `_y`：左上角 Y（dot，不参与输出）；
    /// 形参 `w`：宽度（dot）；
    /// 形参 `_h`：高度（dot，不参与输出）；
    /// 形参 `border_type`：边框类型。
    #[allow(clippy::too_many_arguments)]
    fn emit_table_border(
        &self,
        out: &mut String,
        _meta: &GenerateMeta<'_>,
        _table_model: &PrintModel,
        _x: i32,
        _y: i32,
        w: i32,
        _h: i32,
        border_type: BorderType,
    ) {
        let cols = (w.max(1) / DOTS_PER_CHAR).max(2);
        let mut top_bottom = String::with_capacity(cols as usize);
        top_bottom.push('+');
        top_bottom.extend(repeat_n('-', (cols - 2) as usize));
        top_bottom.push('+');
        let mut middle = String::with_capacity(cols as usize);
        middle.push('|');
        middle.extend(repeat_n(' ', (cols - 2) as usize));
        middle.push('|');
        match border_type {
            // 四线矩形：顶 + 侧 + 底。
            BorderType::FourLine => {
                out.push_str(&top_bottom);
                out.push('\n');
                out.push_str(&middle);
                out.push('\n');
                out.push_str(&top_bottom);
                out.push('\n');
            }
            // 左、右、下三线（无上边）：侧 + 底。
            BorderType::ThreeLine => {
                out.push_str(&middle);
                out.push('\n');
                out.push_str(&top_bottom);
                out.push('\n');
            }
            // 上、左、右三线（无下边）：顶 + 侧。
            BorderType::NoBottom => {
                out.push_str(&top_bottom);
                out.push('\n');
                out.push_str(&middle);
                out.push('\n');
            }
            // 仅左右两线：侧。
            BorderType::OnlyLeftRight => {
                out.push_str(&middle);
                out.push('\n');
            }
        }
    }
}

/// 构造字符边框：顶/底用 `corner` + `fill` 重复，侧边用 `side` + 空格重复。
///
/// 列数 `max(2, max(1,w)/8)`、行数 `min(5, max(2, max(1,h)/16))`，行数恒不小于 2，
/// 因此中间侧边行数为 `rows - 2` 且非负。
///
/// 形参 `out`：指令缓冲区；
/// 形参 `corner`：角字符；
/// 形参 `fill`：水平填充字符；
/// 形参 `side`：垂直侧字符；
/// 形参 `w`：宽度（dot）；
/// 形参 `h`：高度（dot）。
fn append_char_box(out: &mut String, corner: char, fill: char, side: char, w: i32, h: i32) {
    let cols = (w.max(1) / DOTS_PER_CHAR).max(2);
    let rows = (h.max(1) / DOTS_PER_ROW).clamp(2, MAX_BORDER_ROWS);
    let mut top_bottom = String::with_capacity(cols as usize);
    top_bottom.push(corner);
    top_bottom.extend(repeat_n(fill, (cols - 2) as usize));
    top_bottom.push(corner);
    let mut middle = String::with_capacity(cols as usize);
    middle.push(side);
    middle.extend(repeat_n(' ', (cols - 2) as usize));
    middle.push(side);
    out.push_str(&top_bottom);
    out.push('\n');
    // 中间侧边行 rows-2 行。
    for _ in 0..rows - 2 {
        out.push_str(&middle);
        out.push('\n');
    }
    out.push_str(&top_bottom);
    out.push('\n');
}

/// 按条码格式选择 `GS k` 的 `m` 值。
///
/// 映射：`EAN_13`→2、`EAN_8`→3、`CODE_39`→4、`UPC_A`→0、`ITF`→5，其余（含 `CODE_128`、
/// `CODE_93`、`PDF_417` 与 `None`）默认 73（CODE_128）。
///
/// 形参 `code_format`：条码格式字符串。
fn barcode_mode(code_format: Option<&str>) -> i32 {
    match code_format {
        Some("EAN_13") => 2,
        Some("EAN_8") => 3,
        Some("CODE_39") => 4,
        Some("UPC_A") => 0,
        Some("ITF") => 5,
        _ => 73,
    }
}

/// 映射文本对齐方式为 `ESC a` 的 `n` 值（0=左/1=中/2=右）。
///
/// 形参 `align`：对齐方式（left/center/right）。
fn align_code(align: Option<&str>) -> i32 {
    match align {
        Some("center") => 1,
        Some("right") => 2,
        _ => 0,
    }
}

/// 计算字号放大编码 `GS !` 的 `n` 值。
///
/// 字号非正时按 [`DEFAULT_FONT_SIZE`]（8pt）；`k = clamp(round(div(size, 8)), 1, 8)`；
/// 1 倍输出 0，否则宽高同倍编码 `k | (k << 3)`。
///
/// 形参 `font_size_pt`：字号（pt）。
fn font_size_code(font_size_pt: f32) -> i32 {
    let size = if font_size_pt > 0.0 {
        font_size_pt
    } else {
        DEFAULT_FONT_SIZE
    };
    // 每 8pt 放大 1 倍，限制 1-8；源除法走 BigDecimalUtil.div（10 位小数 HALF_UP）。
    let k = div(size, FONT_SCALE_STEP_PT, DEFAULT_DIV_SCALE)
        .map_or(0, java_round)
        .clamp(1, MAX_FONT_SCALE);
    // 1 倍为正常字号，输出 0；否则宽高同倍编码。
    if k <= 1 { 0 } else { k | (k << 3) }
}

/// 估算二维码模块尺寸：`clamp(round(div(w, 40)), 1, 16)`。
///
/// 形参 `w`：宽度（dot）。
fn qr_size(w: i32) -> i32 {
    div(w as f32, QR_MODULE_DOTS, DEFAULT_DIV_SCALE)
        .map_or(0, java_round)
        .clamp(QR_MIN_MODULE_SIZE, QR_MAX_MODULE_SIZE)
}

/// 映射二维码纠错等级为 `GS ( k 49 51` 的 `n` 值（0=L/1=M/2=Q/3=H）。
///
/// 未知值与 `None` 默认 2（Q）。
///
/// 形参 `level`：纠错等级字符串（L/M/Q/H）。
fn qr_error_code(level: Option<&str>) -> i32 {
    match level {
        Some("H") => 3,
        Some("L") => 0,
        Some("M") => 1,
        _ => 2,
    }
}

/// 计算字符串的 UTF-16 码元数（对齐 Java `String.length()`）。
///
/// 形参 `text`：待计数的文本。
fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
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
        EscPosEmitter, EscPosGenerator, align_code, barcode_mode, font_size_code, generate_escpos,
        qr_error_code, qr_size, utf16_len,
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

    /// 构造二维码组件（纠错等级默认 Q）。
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

    /// 以单条空数据与默认上下文生成 ESC/POS。
    ///
    /// 形参 `panel`：标签模板面板。
    fn generate_default(panel: &PrintPanel) -> String {
        generate_escpos(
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

    /// 构造指定尺寸的纯色 PNG 图片并编码为 base64。
    ///
    /// 形参 `width`：宽（像素）；
    /// 形参 `height`：高（像素）；
    /// 形参 `color`：填充颜色。
    fn solid_png_base64(width: u32, height: u32, color: Rgb<u8>) -> String {
        let mut pixels = RgbImage::new(width, height);
        for pixel in pixels.pixels_mut() {
            *pixel = color;
        }
        png_base64(DynamicImage::ImageRgb8(pixels))
    }

    /// 构造 8×8 全黑 PNG 的 base64。
    fn black_square_png_base64() -> String {
        solid_png_base64(8, 8, Rgb([0, 0, 0]))
    }

    #[test]
    fn should_emit_header_footer_and_text_like_source() {
        let panel = base_panel(vec![text_model(10, 20, 80, 20, "12345hello")]);
        assert_eq!(
            generate_default(&panel),
            "ESC @\nESC a 0\nGS ! 0\nhello\nESC d 1\n"
        );

        // 对齐码：center→1、right→2，其余（含 unknown 与缺省）→0。
        assert_eq!(align_code(Some("left")), 0);
        assert_eq!(align_code(Some("center")), 1);
        assert_eq!(align_code(Some("right")), 2);
        assert_eq!(align_code(Some("unknown")), 0);
        assert_eq!(align_code(None), 0);
        for (align, expected) in [("center", 1), ("right", 2), ("unknown", 0)] {
            let mut model = text_model(10, 10, 80, 20, "12345abc");
            model.font_align = Some(align.to_owned());
            assert!(
                generate_default(&base_panel(vec![model])).contains(&format!("ESC a {expected}\n")),
                "align={align}"
            );
        }
        let mut no_align = text_model(10, 10, 80, 20, "12345abc");
        no_align.font_align = None;
        assert!(generate_default(&base_panel(vec![no_align])).contains("ESC a 0\n"));

        // 字号码：k=clamp(round((fontSize>0?fontSize:8)/8),1,8)，k<=1→0，否则 k|(k<<3)。
        for (font_size, expected) in [
            (8.0, 0),
            (4.0, 0),
            (0.0, 0),
            (-5.0, 0),
            (f32::NAN, 0),
            (8.5, 0),
            (11.9, 0),
            (12.0, 18),
            (12.4, 18),
            (14.0, 18),
            (16.0, 18),
            (20.0, 27),
            (24.0, 27),
            (32.0, 36),
            (40.0, 45),
            (48.0, 54),
            (56.0, 63),
            (64.0, 72),
            (72.0, 72),
            (1000.0, 72),
        ] {
            assert_eq!(font_size_code(font_size), expected, "font_size={font_size}");
        }
        // 生成路径：8pt→0、16pt→18、24pt→27、40pt→45；fontSize=0 按默认 8pt→0。
        for (font_size, expected) in [(8.0, 0), (16.0, 18), (24.0, 27), (40.0, 45), (0.0, 0)] {
            let mut model = text_model(10, 10, 80, 20, "12345x");
            model.font_size = font_size;
            assert!(
                generate_default(&base_panel(vec![model])).contains(&format!("GS ! {expected}\n")),
                "font_size={font_size}"
            );
        }
        // 字号不随缩放变化（ESC/POS 字号只看 font_size 本身）。
        let mut scaled = text_model(10, 10, 80, 20, "12345x");
        scaled.font_size = 16.0;
        let mut scaled_panel = base_panel(vec![scaled]);
        scaled_panel.paper_scale = 2;
        assert!(generate_default(&scaled_panel).contains("GS ! 18\n"));

        // 多行按 \n 拆分（保留尾空行），每行 LF 推进。
        let multiline = base_panel(vec![text_model(10, 10, 80, 20, "12345A\nB\n")]);
        assert_eq!(
            generate_default(&multiline),
            "ESC @\nESC a 0\nGS ! 0\nA\nB\n\nESC d 1\n"
        );

        // 引号与反斜杠原样输出（ESC/POS 不做转义）。
        let raw = base_panel(vec![text_model(10, 10, 80, 20, "12345\"引号\"\\反斜杠")]);
        assert_eq!(
            generate_default(&raw),
            "ESC @\nESC a 0\nGS ! 0\n\"引号\"\\反斜杠\nESC d 1\n"
        );

        // 前缀不足 5 字符时原样输出；前缀截取后为空时静默跳过。
        assert_eq!(
            generate_default(&base_panel(vec![text_model(10, 10, 80, 20, "1234")])),
            "ESC @\nESC a 0\nGS ! 0\n1234\nESC d 1\n"
        );
        assert_eq!(
            generate_default(&base_panel(vec![text_model(10, 10, 80, 20, "12345")])),
            "ESC @\nESC d 1\n"
        );
    }

    #[test]
    fn should_emit_barcodes_with_format_mode_and_utf16_length() {
        // m 映射：EAN_13→2、EAN_8→3、CODE_39→4、UPC_A→0、ITF→5，其余默认 73。
        for (format, expected_mode) in [
            ("EAN_13", 2),
            ("EAN_8", 3),
            ("CODE_39", 4),
            ("UPC_A", 0),
            ("ITF", 5),
            ("CODE_128", 73),
            ("CODE_93", 73),
            ("PDF_417", 73),
            ("UNKNOWN_FORMAT", 73),
        ] {
            assert_eq!(barcode_mode(Some(format)), expected_mode, "format={format}");
            let model = barcode_model(10, 10, 80, 40, format, "1234567890");
            assert_eq!(
                generate_default(&base_panel(vec![model])),
                format!("ESC @\nGS k {expected_mode} 10 1234567890\nESC d 1\n"),
                "format={format}"
            );
        }
        assert_eq!(barcode_mode(None), 73);

        // n 按 UTF-16 码元数：BMP 汉字 1 码元/字，非 BMP（😀）2 码元。
        assert_eq!(utf16_len("1234567890"), 10);
        assert_eq!(utf16_len("中文"), 2);
        assert_eq!(utf16_len("A😀B"), 4);
        let emoji = base_panel(vec![barcode_model(10, 10, 80, 40, "CODE_128", "A😀B")]);
        assert_eq!(generate_default(&emoji), "ESC @\nGS k 73 4 A😀B\nESC d 1\n");

        // 空编码内容静默跳过。
        let empty = base_panel(vec![barcode_model(10, 10, 80, 40, "CODE_128", "")]);
        assert_eq!(generate_default(&empty), "ESC @\nESC d 1\n");
    }

    #[test]
    fn should_emit_qrcodes_with_size_clamp_error_level_and_utf16_length() {
        let panel = base_panel(vec![qrcode_model(10, 10, 40, 40, "HELLO")]);
        assert_eq!(
            generate_default(&panel),
            "ESC @\n\
GS ( k 49 49 2\n\
GS ( k 49 50 8\n\
GS ( k 49 51 2\n\
GS ( k 49 80 0 5 HELLO\n\
GS ( k 49 81 0\n\
ESC d 1\n"
        );

        // 模块尺寸 clamp(round(w/40),1,16)：0→1、8→1、160→4、240→6、320→8、639→16、799→16。
        for (width, expected_size) in [
            (0, 1),
            (1, 1),
            (8, 1),
            (39, 1),
            (160, 4),
            (240, 6),
            (320, 8),
            (639, 16),
            (799, 16),
        ] {
            assert_eq!(qr_size(width), expected_size, "width={width}");
        }
        for (width, expected_size) in [(1, 1), (5, 1), (30, 6), (40, 8), (100, 16), (0, 1)] {
            let model = qrcode_model(10, 10, width, 10, "QR");
            let output = generate_default(&base_panel(vec![model]));
            assert!(
                output.contains(&format!("GS ( k 49 50 {expected_size}\n")),
                "width={width}: {output}"
            );
        }

        // 纠错等级：L→0、M→1、Q→2、H→3，未知与缺省→2。
        assert_eq!(qr_error_code(Some("L")), 0);
        assert_eq!(qr_error_code(Some("M")), 1);
        assert_eq!(qr_error_code(Some("Q")), 2);
        assert_eq!(qr_error_code(Some("H")), 3);
        assert_eq!(qr_error_code(Some("UNKNOWN")), 2);
        assert_eq!(qr_error_code(None), 2);
        for (level, expected_ec) in [
            (Some("L"), 0),
            (Some("M"), 1),
            (Some("Q"), 2),
            (Some("H"), 3),
            (Some("UNKNOWN"), 2),
            (None, 2),
        ] {
            let mut model = qrcode_model(10, 10, 30, 30, "QR");
            model.qr_error_level = level.map(str::to_owned);
            let output = generate_default(&base_panel(vec![model]));
            assert!(
                output.contains(&format!("GS ( k 49 51 {expected_ec}\n")),
                "level={level:?}: {output}"
            );
        }

        // 数据长度按 UTF-16 码元数。
        let chinese = base_panel(vec![qrcode_model(10, 10, 30, 30, "QR-数据")]);
        assert!(generate_default(&chinese).contains("GS ( k 49 80 0 5 QR-数据\n"));
        let emoji = base_panel(vec![qrcode_model(10, 10, 30, 30, "A😀")]);
        assert!(generate_default(&emoji).contains("GS ( k 49 80 0 3 A😀\n"));

        // 空编码内容静默跳过。
        let empty = base_panel(vec![qrcode_model(10, 10, 30, 30, "")]);
        assert_eq!(generate_default(&empty), "ESC @\nESC d 1\n");

        // 300 DPI：20mm→236dot→236/40=5.9→6。
        let ctx_300 = PdfPrintContext::new(300.0, PageOrientation::Portrait, 1, false, false)
            .expect("上下文应合法");
        let output = generate_escpos(
            &base_panel(vec![qrcode_model(10, 10, 20, 20, "CTX")]),
            &[PrintData::new()],
            &ctx_300,
            &fixed_env(),
        );
        assert!(output.contains("GS ( k 49 50 6\n"), "{output}");
    }

    #[test]
    fn should_emit_lines_boxes_and_ellipses_like_source() {
        // 水平线：60mm→480dot→60 个 -；l、缺省与其它格式均走水平线。
        for format in [Some("l"), None, Some("diagonal")] {
            let mut line = base_shape("line", 10, 10, 60, 5);
            line.code_format = format.map(str::to_owned);
            assert_eq!(
                generate_default(&base_panel(vec![line])),
                format!("ESC @\n{}\nESC d 1\n", "-".repeat(60)),
                "format={format:?}"
            );
        }
        // 宽 0 或负宽：max(1,w)=1→1/8=0→至少 1 个 -。
        for width in [0, -5] {
            let mut line = base_shape("line", 0, 0, width, 5);
            line.code_format = Some("l".to_owned());
            assert_eq!(
                generate_default(&base_panel(vec![line])),
                "ESC @\n-\nESC d 1\n",
                "width={width}"
            );
        }

        // 垂直线 |、斜线 up→/、down→\。
        for (format, expected) in [("p", "|\n"), ("up", "/\n"), ("down", "\\\n")] {
            let mut line = base_shape("line", 10, 10, 5, 40);
            line.code_format = Some(format.to_owned());
            assert_eq!(
                generate_default(&base_panel(vec![line])),
                format!("ESC @\n{expected}ESC d 1\n"),
                "format={format}"
            );
        }

        // 矩形 40×20mm：320×160dot→40 列、5 行（顶 + 3 侧 + 底）。
        let box_model = base_panel(vec![base_shape("box", 5, 40, 40, 20)]);
        let expected_box = format!(
            "ESC @\n+{}+\n|{}|\n|{}|\n|{}|\n+{}+\nESC d 1\n",
            "-".repeat(38),
            " ".repeat(38),
            " ".repeat(38),
            " ".repeat(38),
            "-".repeat(38)
        );
        assert_eq!(generate_default(&box_model), expected_box);

        // 矩形 8×8mm：64×64dot→8 列、4 行（顶 + 2 侧 + 底）。
        assert_eq!(
            generate_default(&base_panel(vec![base_shape("box", 40, 342, 8, 8)])),
            "ESC @\n+------+\n|      |\n|      |\n+------+\nESC d 1\n"
        );

        // 0 尺寸：列数下限 2、行数下限 2（仅顶与底，无侧边行）。
        assert_eq!(
            generate_default(&base_panel(vec![base_shape("box", 0, 0, 0, 0)])),
            "ESC @\n++\n++\nESC d 1\n"
        );
        // 高度 2mm→16dot→rows=max(2,1)=2：仅顶与底两行（无侧边行）；16mm 宽→128dot→16 列。
        assert_eq!(
            generate_default(&base_panel(vec![base_shape("box", 0, 0, 16, 2)])),
            format!(
                "ESC @\n+{}+\n+{}+\nESC d 1\n",
                "-".repeat(14),
                "-".repeat(14)
            )
        );

        // 圆/椭圆：* 边框，边长取 min(w,h)；30mm→30 列、5 行。
        let circle = generate_default(&base_panel(vec![base_shape("circle", 5, 65, 30, 30)]));
        assert_eq!(
            circle,
            format!(
                "ESC @\n{}\n*{}*\n*{}*\n*{}*\n{}\nESC d 1\n",
                "*".repeat(30),
                " ".repeat(28),
                " ".repeat(28),
                " ".repeat(28),
                "*".repeat(30)
            )
        );
        let ellipse = generate_default(&base_panel(vec![base_shape("ellipse", 40, 65, 50, 25)]));
        assert!(ellipse.contains(&format!("{}\n*{}*\n", "*".repeat(25), " ".repeat(23))));

        // circleRectangle 近似为 box；breakeLine/arrow 简化为水平线。
        let rounded = generate_default(&base_panel(vec![base_shape(
            "circleRectangle",
            5,
            95,
            40,
            15,
        )]));
        assert_eq!(
            rounded,
            format!(
                "ESC @\n+{}+\n|{}|\n|{}|\n|{}|\n+{}+\nESC d 1\n",
                "-".repeat(38),
                " ".repeat(38),
                " ".repeat(38),
                " ".repeat(38),
                "-".repeat(38)
            )
        );
        for classify in ["breakeLine", "arrow"] {
            let output = generate_default(&base_panel(vec![base_shape(classify, 50, 95, 40, 8)]));
            assert!(
                output.contains(&format!("{}\n", "-".repeat(40))),
                "classify={classify}: {output}"
            );
        }

        // 300 DPI：10mm→118dot→14 列（12 个 -），高 118dot→7 行→限长 5 行。
        let ctx_300 = PdfPrintContext::new(300.0, PageOrientation::Portrait, 1, false, false)
            .expect("上下文应合法");
        let output = generate_escpos(
            &base_panel(vec![base_shape("box", 10, 10, 10, 10)]),
            &[PrintData::new()],
            &ctx_300,
            &fixed_env(),
        );
        assert_eq!(
            output,
            "ESC @\n+------------+\n|            |\n|            |\n|            |\n+------------+\nESC d 1\n"
        );

        // 缩放 2：20×10mm→按 10×5mm 换算→80×40dot→10 列、2 行（仅顶与底）。
        let mut scaled_panel = base_panel(vec![base_shape("box", 0, 0, 20, 10)]);
        scaled_panel.paper_scale = 2;
        assert_eq!(
            generate_default(&scaled_panel),
            "ESC @\n+--------+\n+--------+\nESC d 1\n"
        );
    }

    #[test]
    fn should_emit_images_and_skip_blank_invalid_or_not_print() {
        let panel = base_panel(Vec::new());
        let meta = meta_for(&panel);
        let emitter = EscPosEmitter;
        let base64 = black_square_png_base64();
        let mut model = PrintModel {
            classify: Some("image".to_owned()),
            ..PrintModel::default()
        };

        // 8×8 全黑缩放到 64×64：8 字节/行 × 64 行 = 1024 个 F（发射器入参已是 dot）。
        let mut out = String::new();
        emitter.emit_image(&mut out, &meta, &model, &base64, 0, 0, 64, 64);
        assert_eq!(out, format!("GS v 0 0 64 0 64 0 {}\n", "F".repeat(1024)));

        // 9×1：前 8 黑后 1 白 → 每行 2 字节 FF 00。
        let mut pixels = RgbImage::new(9, 1);
        for x in 0..9 {
            let color = if x < 8 {
                Rgb([0, 0, 0])
            } else {
                Rgb([255, 255, 255])
            };
            pixels.put_pixel(x, 0, color);
        }
        let nine_base64 = png_base64(DynamicImage::ImageRgb8(pixels));
        out.clear();
        emitter.emit_image(&mut out, &meta, &model, &nine_base64, 0, 0, 9, 1);
        assert_eq!(out, "GS v 0 0 9 0 1 0 FF00\n");

        // 2×2 多行：左上/右下黑，右上/左下白 → 行 80、40。
        let mut checker = RgbImage::new(2, 2);
        checker.put_pixel(0, 0, Rgb([0, 0, 0]));
        checker.put_pixel(1, 0, Rgb([255, 255, 255]));
        checker.put_pixel(0, 1, Rgb([255, 255, 255]));
        checker.put_pixel(1, 1, Rgb([0, 0, 0]));
        let checker_base64 = png_base64(DynamicImage::ImageRgb8(checker));
        out.clear();
        emitter.emit_image(&mut out, &meta, &model, &checker_base64, 0, 0, 2, 2);
        assert_eq!(out, "GS v 0 0 2 0 2 0 8040\n");

        // 宽高超过 255 时按小端低/高字节拆分：300→(44,1)，260→(4,1)。
        out.clear();
        emitter.emit_image(&mut out, &meta, &model, &nine_base64, 0, 0, 300, 260);
        assert!(out.starts_with("GS v 0 0 44 1 4 1 "), "{out}");
        // 每行 ceil(300/8)=38 字节 × 260 行 × 2 位十六进制。
        let hex_len = out.trim_end().len() - "GS v 0 0 44 1 4 1 ".len();
        assert_eq!(hex_len, 38 * 260 * 2);

        // 空白/非法 base64/非图片字节均静默跳过。
        for invalid in ["", "   ", "not-base64!!", "aGVsbG8="] {
            let mut skipped = String::new();
            emitter.emit_image(&mut skipped, &meta, &model, invalid, 0, 0, 8, 8);
            assert!(skipped.is_empty(), "invalid={invalid:?}");
        }

        // needPrint 非 Y 跳过；空白归一为 Y 照常输出。
        model.need_print = Some("N".to_owned());
        out.clear();
        emitter.emit_image(&mut out, &meta, &model, &base64, 0, 0, 64, 64);
        assert!(out.is_empty());
        model.need_print = Some(" ".to_owned());
        out.clear();
        emitter.emit_image(&mut out, &meta, &model, &base64, 0, 0, 64, 64);
        assert_eq!(out, format!("GS v 0 0 64 0 64 0 {}\n", "F".repeat(1024)));

        // 生成路径：image 取 preValue，dynImage 取解析后的文本；缺省 needPrint 照常输出。
        let mut image = base_shape("image", 5, 5, 8, 8);
        image.pre_value = Some(base64.clone());
        image.need_print = Some("Y".to_owned());
        let mut default_need_print = base_shape("image", 10, 5, 8, 8);
        default_need_print.pre_value = Some(base64.clone());
        let mut dyn_image = base_shape("dynImage", 20, 5, 8, 8);
        dyn_image.code_text = Some("$P{img}".to_owned());
        let panel = base_panel(vec![image, default_need_print, dyn_image]);
        let output = generate_escpos(
            &panel,
            &[data(vec![("img", Value::String(base64.clone()))])],
            &PdfPrintContext::create_default(),
            &fixed_env(),
        );
        let expected_line = format!("GS v 0 0 64 0 64 0 {}", "F".repeat(1024));
        assert_eq!(
            output.matches(&expected_line).count(),
            3,
            "三张图均应输出：{output}"
        );
    }

    #[test]
    fn should_emit_table_borders_for_all_types() {
        let panel = base_panel(Vec::new());
        let meta = meta_for(&panel);
        let emitter = EscPosEmitter;
        let table = base_shape("table", 0, 0, 10, 10);
        let top_bottom = format!("+{}+", "-".repeat(8));
        let middle = format!("|{}|", " ".repeat(8));
        let mut out = String::new();

        emitter.emit_table_border(
            &mut out,
            &meta,
            &table,
            80,
            40,
            80,
            50,
            BorderType::FourLine,
        );
        assert_eq!(out, format!("{top_bottom}\n{middle}\n{top_bottom}\n"));

        out.clear();
        emitter.emit_table_border(
            &mut out,
            &meta,
            &table,
            80,
            40,
            80,
            50,
            BorderType::ThreeLine,
        );
        assert_eq!(out, format!("{middle}\n{top_bottom}\n"));

        out.clear();
        emitter.emit_table_border(
            &mut out,
            &meta,
            &table,
            80,
            40,
            80,
            50,
            BorderType::NoBottom,
        );
        assert_eq!(out, format!("{top_bottom}\n{middle}\n"));

        out.clear();
        emitter.emit_table_border(
            &mut out,
            &meta,
            &table,
            80,
            40,
            80,
            50,
            BorderType::OnlyLeftRight,
        );
        assert_eq!(out, format!("{middle}\n"));

        // 列数下限 2：宽 0/15/16dot 均输出 2 列 `++`/`||`。
        for width in [0, 15, 16] {
            out.clear();
            emitter.emit_table_border(
                &mut out,
                &meta,
                &table,
                0,
                0,
                width,
                0,
                BorderType::FourLine,
            );
            assert_eq!(out, "++\n||\n++\n", "width={width}");
        }
        // 宽 24dot→3 列 `+-+`；宽 639dot→79 列。
        out.clear();
        emitter.emit_table_border(&mut out, &meta, &table, 0, 0, 24, 0, BorderType::NoBottom);
        assert_eq!(out, "+-+\n| |\n");
        out.clear();
        emitter.emit_table_border(&mut out, &meta, &table, 0, 0, 639, 0, BorderType::NoBottom);
        assert_eq!(out, format!("+{}+\n|{}|\n", "-".repeat(77), " ".repeat(77)));

        // 高度不参与表格边框输出。
        out.clear();
        emitter.emit_table_border(&mut out, &meta, &table, 0, 0, 80, 0, BorderType::ThreeLine);
        let zero_height = out.clone();
        out.clear();
        emitter.emit_table_border(
            &mut out,
            &meta,
            &table,
            0,
            0,
            80,
            1000,
            BorderType::ThreeLine,
        );
        assert_eq!(out, zero_height);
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
        let top_bottom = format!("+{}+", "-".repeat(77));
        let middle = format!("|{}|", " ".repeat(77));
        let snapshot = format!(
            "ESC @\n{top_bottom}\n{middle}\n{middle}\n{middle}\n{top_bottom}\n{}\n\
ESC a 0\nGS ! 0\nhello\nGS k 73 10 1234567890\nESC d 1\n",
            "-".repeat(79)
        );
        let first = generate_escpos(&panel, &datas, &ctx, &env);
        let second = EscPosGenerator.generate(&panel, &datas, &ctx, &env);
        assert_eq!(first, snapshot);
        assert_eq!(second, snapshot);
        // 评审 m1：可读标记文本不得包含原始 ESC（0x1B）/GS（0x1D）控制字节。
        assert!(!first.contains('\u{1b}'));
        assert!(!first.contains('\u{1d}'));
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
        let output = generate_escpos(
            &base_panel(vec![text, box_model]),
            &[PrintData::new()],
            &ctx,
            &env,
        );
        assert_eq!(output, "ESC @\nESC d 1\n");

        // needPrint 空白视为默认打印。
        let mut blank = text_model(10, 10, 80, 20, "12345hello");
        blank.need_print = Some(" ".to_owned());
        let output = generate_escpos(&base_panel(vec![blank]), &[PrintData::new()], &ctx, &env);
        assert!(output.contains("hello\n"));

        let mut table_row = PrintData::new();
        table_row.insert("col1".to_owned(), Value::String("v".to_owned()));
        let mut row = PrintData::new();
        row.insert(
            "printTableDatas".to_owned(),
            Value::Array(vec![Value::Object(table_row)]),
        );

        // needPrint=N 的表格整段跳过（含表格内组件）。
        let mut table = base_shape("table", 10, 10, 16, 40);
        table.pre_value = Some("8".to_owned());
        table.need_print = Some("N".to_owned());
        let mut detail = var_text_model(12, 20, 30, 6, "$T{col1}");
        detail.in_table = true;
        let output = generate_escpos(&base_panel(vec![table, detail]), &[row.clone()], &ctx, &env);
        assert_eq!(output, "ESC @\nESC d 1\n");

        // 表格正常但表格内组件 N：边框保留、组件跳过。
        let mut table = base_shape("table", 10, 10, 16, 40);
        table.pre_value = Some("8".to_owned());
        let mut detail = var_text_model(12, 20, 30, 6, "$T{col1}");
        detail.in_table = true;
        detail.need_print = Some("N".to_owned());
        let output = generate_escpos(&base_panel(vec![table, detail]), &[row], &ctx, &env);
        assert!(
            output.contains(&format!("+{}+\n", "-".repeat(14))),
            "{output}"
        );
        assert!(!output.contains("\nv\n"), "N 单元格不应输出：{output}");

        // 空数据按一个占位标签输出一组 ESC @...ESC d 1。
        let panel = base_panel(vec![text_model(10, 10, 80, 20, "12345empty")]);
        let output = generate_escpos(&panel, &[], &ctx, &env);
        assert_eq!(output.matches("ESC @\n").count(), 1);
        assert!(output.contains("empty\n"));
        // 空模板空数据：兜底一个空标签。
        assert_eq!(
            generate_escpos(&PrintPanel::default(), &[], &ctx, &env),
            "ESC @\nESC d 1\n"
        );
    }

    #[test]
    fn should_use_left_top_margins_only_and_respect_dpi() {
        let ctx = PdfPrintContext::create_default();
        let env = fixed_env();
        // ESC/POS 为行式打印，x/y 与多联行列布局不参与输出：不同边距/布局输出完全一致。
        let box_model = base_shape("box", 10, 20, 10, 20);
        let plain = generate_escpos(
            &base_panel(vec![box_model.clone()]),
            &[PrintData::new()],
            &ctx,
            &env,
        );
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
            model_list: Some(vec![box_model]),
            ..PrintPanel::default()
        };
        let with_layout = generate_escpos(&panel, &[PrintData::new()], &ctx, &env);
        assert_eq!(plain, with_layout);
        let top_bottom = format!("+{}+", "-".repeat(8));
        let middle = format!("|{}|", " ".repeat(8));
        assert_eq!(
            plain,
            format!("ESC @\n{top_bottom}\n{middle}\n{middle}\n{middle}\n{top_bottom}\nESC d 1\n")
        );

        // 300 DPI：10mm→118dot→14 列（12 个 -）。
        let ctx_300 = PdfPrintContext::new(300.0, PageOrientation::Portrait, 1, false, false)
            .expect("上下文应合法");
        let output = generate_escpos(
            &base_panel(vec![base_shape("box", 10, 10, 10, 10)]),
            &[PrintData::new()],
            &ctx_300,
            &env,
        );
        assert!(output.contains("+------------+\n"), "{output}");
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
        let output = generate_escpos(
            &panel,
            &[row],
            &PdfPrintContext::create_default(),
            &fixed_env(),
        );
        assert!(
            output.contains("GS k 73 8 DYN-CODE\n"),
            "动态 barcode 应替换 $P{{code}}：{output}"
        );
        assert!(
            output.contains("GS k 73 16 $P{code}/$T{col}\n"),
            "staticBarcode 应原样保留 $P{{}}/$T{{}}：{output}"
        );
        assert!(
            output.contains("GS ( k 49 80 0 6 DYN-QR\n"),
            "动态 qrcode 应替换 $P{{qr}}：{output}"
        );
        assert!(
            output.contains("GS ( k 49 80 0 14 $P{qr}/$T{col}\n"),
            "staticQrcode 应原样保留 $P{{}}/$T{{}}：{output}"
        );
    }
}
