//! EAN/UPC 校验位补全与码文字分段布局。
//!
//! 复刻源项目 `BarcodeTextLayout`：
//! - `complete_code_text`：EAN_8/UPC_E 数据位 7 位、EAN_13/UPC_A 数据位 11/12 位时，
//!   长度等于数据位补校验位、等于数据位 + 1 时重算并替换末位，其余长度原样返回。
//!   校验位算法对齐 JBarcode：EAN 系从末位起按 3/1 交替加权；UPC-A 等价于前补 0 的
//!   EAN-13 计算；UPC-E 先按末位四种规则展开为 11 位 UPC-A 再计算。
//! - `layout_text`：EAN/UPC 按码制模块数分段（比例常量逐项对应源 `drawEan8Text` 等绘制
//!   方法的模块公式），其余格式整段占满并按 paddingType 对齐；EAN/UPC 编码长度不足时
//!   回退整段，避免越界。
//!
//! 所有长度与切片按 UTF-16 码元（[`Utf16Str`]）操作以对齐 Java `String.length`/`substring`；
//! 非 ASCII 数字输入源会抛异常中止模板渲染，本实现按库层不 panic 约定原样返回（parity P-107）。

use ol_core::javacompat::str::{Utf16Str, java_is_blank};
use tracing::warn;

/// EAN-8 数据位长度（不含校验位）。
const EAN8_DATA_LEN: usize = 7;
/// EAN-13 数据位长度（不含校验位）。
const EAN13_DATA_LEN: usize = 12;
/// UPC-A 数据位长度（不含校验位）。
const UPCA_DATA_LEN: usize = 11;
/// UPC-E 数据位长度（不含校验位）。
const UPCE_DATA_LEN: usize = 7;

/// EAN-8 总模块数（静区 + 护线 + 数据 + 中央分隔符）。
const EAN8_TOTAL: f32 = 68.0;
/// EAN-8 左/右半区模块数（4 位数据 × 7 模块/位）。
const EAN8_HALF: f32 = 28.0;
/// EAN-8 左半区起始护线偏移（模块数）。
const EAN8_LEFT: f32 = 13.0;
/// EAN-8 右半区起始护线偏移（模块数）。
const EAN8_RIGHT: f32 = 45.0;
/// EAN/UPC 护线基准偏移：左静区 + 起始护线（模块数）。
const GUARD_BASELINE: f32 = 10.0;
/// EAN-13 总模块数（静区 + 护线 + 数据 + 中央分隔符）。
const EAN13_TOTAL: f32 = 96.0;
/// EAN-13 左/右半区模块跨度（护线起点 8 到半区终点 43）。
const EAN13_HALF: f32 = 43.0;
/// EAN-13 左半区起始护线偏移（模块数）。
const EAN13_LEFT: f32 = 8.0;
/// EAN-13 右半区起始护线偏移（模块数）。
const EAN13_RIGHT: f32 = 50.0;
/// EAN-13 半区内 6 位字符形成的间隔数（6 个字符 5 个间隔）。
const EAN13_CHAR_GAPS: f32 = 5.0;
/// UPC-A 总模块数（静区 + 护线 + 数据 + 中央分隔符）。
const UPCA_TOTAL: f32 = 96.0;
/// UPC-A 左/右半区模块数（5 位数据 × 7 模块/位）。
const UPCA_HALF: f32 = 35.0;
/// UPC-A 左半区起始护线偏移（模块数）。
const UPCA_LEFT: f32 = 20.0;
/// UPC-A 右半区起始护线偏移（模块数）。
const UPCA_RIGHT: f32 = 59.0;
/// UPC-E 总模块数（静区 + 护线 + 数据）。
const UPCE_TOTAL: f32 = 52.0;
/// UPC-E 中间数据区模块数（6 位数据 × 7 模块/位）。
const UPCE_MID: f32 = 42.0;
/// UPC-E 中间数据区起始护线偏移（模块数）。
const UPCE_LEFT: f32 = 13.0;
/// 非 EAN/UPC 格式的 paddingType：2 = 左对齐。
const PADDING_LEFT: i32 = 2;
/// 非 EAN/UPC 格式的 paddingType：3 = 右对齐。
const PADDING_RIGHT: i32 = 3;

/// 码文字分段。
#[derive(Debug, Clone, PartialEq)]
pub struct TextSegment {
    /// 该段文本。
    pub text: String,
    /// 区域起点（相对条码区域宽度的 [0,1] 比例）。
    pub area_start_ratio: f32,
    /// 区域宽度（相对条码区域宽度的 [0,1] 比例；0 表示按点定位，不参与居中计算）。
    pub area_width_ratio: f32,
    /// 区域内对齐方式。
    pub align: SegmentAlign,
}

/// 文本对齐方式。
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum SegmentAlign {
    /// 左对齐：文本起点即区域起点。
    Left,
    /// 居中：文本在区域内水平居中（文本宽于区域时偏移为 0）。
    Center,
    /// 右对齐：文本右端贴合区域右边界。
    Right,
}

/// 补全 EAN/UPC 校验位；其余格式与空入参原样返回。
///
/// 形参 `code_text`：原始编码文本。
/// 形参 `format`：码制名称（仅 EAN_8/EAN_13/UPC_A/UPC_E 参与校验位计算）。
///
/// 数据位长度时追加校验位；已含校验位时重算并替换末位；其他长度、空文本或全空白格式
/// 返回原文。数据位含非 ASCII 数字时无法计算，原样返回并告警（源抛异常，见 parity P-107）。
pub fn complete_code_text(code_text: &str, format: &str) -> String {
    if code_text.is_empty() || java_is_blank(format) {
        return code_text.to_owned();
    }
    match format {
        "EAN_8" => append_check_digit(code_text, EAN8_DATA_LEN, ean_check_digit),
        "EAN_13" => append_check_digit(code_text, EAN13_DATA_LEN, ean_check_digit),
        "UPC_A" => append_check_digit(code_text, UPCA_DATA_LEN, ean_check_digit),
        "UPC_E" => append_check_digit(code_text, UPCE_DATA_LEN, upce_check_digit),
        _ => code_text.to_owned(),
    }
}

/// 生成码文字分段布局。
///
/// 形参 `code_text`：原始编码文本（内部先补全校验位）。
/// 形参 `format`：码制名称（EAN/UPC 走分组布局，其余整段）。
/// 形参 `padding_type`：非 EAN/UPC 格式的对齐方式（1 居中、2 左、3 右，其他居中）。
///
/// 返回分段列表；补全后的文本为空时返回空列表。EAN/UPC 编码长度不足时回退为整段，
/// 避免按固定位切分越界。
pub fn layout_text(code_text: &str, format: &str, padding_type: i32) -> Vec<TextSegment> {
    let completed = complete_code_text(code_text, format);
    if completed.is_empty() {
        return Vec::new();
    }
    match format {
        "EAN_8" => {
            let view = Utf16Str::from_str(&completed);
            // 编码长度不足 8 位时源回退整段，避免 substring 越界。
            if view.len() < 8 {
                return default_segment(&completed, padding_type);
            }
            // 左 4 位、右 4 位各占半区，在护线区域内居中。
            vec![
                TextSegment {
                    text: view.slice(0, 4),
                    area_start_ratio: (EAN8_LEFT - GUARD_BASELINE) / EAN8_TOTAL,
                    area_width_ratio: EAN8_HALF / EAN8_TOTAL,
                    align: SegmentAlign::Center,
                },
                TextSegment {
                    text: view.slice(4, view.len()),
                    area_start_ratio: (EAN8_RIGHT - GUARD_BASELINE) / EAN8_TOTAL,
                    area_width_ratio: EAN8_HALF / EAN8_TOTAL,
                    align: SegmentAlign::Center,
                },
            ]
        }
        "EAN_13" => {
            let view = Utf16Str::from_str(&completed);
            // 编码长度不足 13 位时源回退整段；超长时仍只取前 13 位。
            if view.len() < 13 {
                return default_segment(&completed, padding_type);
            }
            let mut segments = Vec::with_capacity(13);
            // 第 1 位绘制在左侧护线外，按点定位（区域宽度 0）。
            segments.push(TextSegment {
                text: view.slice(0, 1),
                area_start_ratio: 0.0,
                area_width_ratio: 0.0,
                align: SegmentAlign::Left,
            });
            // 半区内 6 位逐字排布：可用宽度（43-8 模块）均分 5 个间隔。
            let half_start = EAN13_LEFT / EAN13_TOTAL;
            let spacing = (EAN13_HALF / EAN13_TOTAL - half_start) / EAN13_CHAR_GAPS;
            for index in 0..6 {
                segments.push(TextSegment {
                    text: view.slice(1 + index, 2 + index),
                    area_start_ratio: half_start + index as f32 * spacing,
                    area_width_ratio: 0.0,
                    align: SegmentAlign::Left,
                });
            }
            let right_start = EAN13_RIGHT / EAN13_TOTAL;
            for index in 0..6 {
                segments.push(TextSegment {
                    text: view.slice(7 + index, 8 + index),
                    area_start_ratio: right_start + index as f32 * spacing,
                    area_width_ratio: 0.0,
                    align: SegmentAlign::Left,
                });
            }
            segments
        }
        "UPC_A" => {
            let view = Utf16Str::from_str(&completed);
            // 编码长度不足 12 位时回退整段。
            if view.len() < 12 {
                return default_segment(&completed, padding_type);
            }
            // 首位护线外、左右各 5 位居中、末位右对齐到整个条码区域。
            vec![
                TextSegment {
                    text: view.slice(0, 1),
                    area_start_ratio: 0.0,
                    area_width_ratio: 0.0,
                    align: SegmentAlign::Left,
                },
                TextSegment {
                    text: view.slice(1, 6),
                    area_start_ratio: (UPCA_LEFT - GUARD_BASELINE) / UPCA_TOTAL,
                    area_width_ratio: UPCA_HALF / UPCA_TOTAL,
                    align: SegmentAlign::Center,
                },
                TextSegment {
                    text: view.slice(6, 11),
                    area_start_ratio: (UPCA_RIGHT - GUARD_BASELINE) / UPCA_TOTAL,
                    area_width_ratio: UPCA_HALF / UPCA_TOTAL,
                    align: SegmentAlign::Center,
                },
                TextSegment {
                    text: view.slice(11, view.len()),
                    area_start_ratio: 0.0,
                    area_width_ratio: 1.0,
                    align: SegmentAlign::Right,
                },
            ]
        }
        "UPC_E" => {
            let view = Utf16Str::from_str(&completed);
            // 编码长度不足 8 位时回退整段。
            if view.len() < 8 {
                return default_segment(&completed, padding_type);
            }
            // 首位护线外、中间 6 位居中、末位右对齐到整个条码区域。
            vec![
                TextSegment {
                    text: view.slice(0, 1),
                    area_start_ratio: 0.0,
                    area_width_ratio: 0.0,
                    align: SegmentAlign::Left,
                },
                TextSegment {
                    text: view.slice(1, 7),
                    area_start_ratio: (UPCE_LEFT - GUARD_BASELINE) / UPCE_TOTAL,
                    area_width_ratio: UPCE_MID / UPCE_TOTAL,
                    align: SegmentAlign::Center,
                },
                TextSegment {
                    text: view.slice(7, view.len()),
                    area_start_ratio: 0.0,
                    area_width_ratio: 1.0,
                    align: SegmentAlign::Right,
                },
            ]
        }
        _ => default_segment(&completed, padding_type),
    }
}

/// 非 EAN/UPC 格式的整段布局：整段占满条码区域，按 paddingType 决定对齐。
///
/// 形参 `text`：待绘制文本。
/// 形参 `padding_type`：对齐方式（2 左、3 右，其他居中）。
fn default_segment(text: &str, padding_type: i32) -> Vec<TextSegment> {
    let align = match padding_type {
        PADDING_LEFT => SegmentAlign::Left,
        PADDING_RIGHT => SegmentAlign::Right,
        _ => SegmentAlign::Center,
    };
    vec![TextSegment {
        text: text.to_owned(),
        area_start_ratio: 0.0,
        area_width_ratio: 1.0,
        align,
    }]
}

/// 按数据位长度补全或重算末位校验位。
///
/// 形参 `code_text`：原始编码文本。
/// 形参 `data_len`：不含校验位的数据位数。
/// 形参 `compute`：由数据位码元计算校验位的函数（含非 ASCII 数字时返回 `None`）。
///
/// 长度等于 `data_len` 时追加校验位，等于 `data_len + 1` 时重算并替换末位；
/// 其他长度或无法计算时原样返回。
fn append_check_digit(
    code_text: &str,
    data_len: usize,
    compute: fn(&[u16]) -> Option<u8>,
) -> String {
    let view = Utf16Str::from_str(code_text);
    let len = view.len();
    if len == data_len {
        if let Some(digit) = compute(view.units()) {
            let mut completed = code_text.to_owned();
            completed.push(char::from(b'0' + digit));
            return completed;
        }
        warn!(data_len, "条码数据位含非 ASCII 数字，跳过校验位补全");
    } else if len == data_len + 1 {
        if let Some(digit) = compute(&view.units()[..data_len]) {
            let mut completed = view.slice(0, data_len);
            completed.push(char::from(b'0' + digit));
            return completed;
        }
        warn!(data_len, "条码数据位含非 ASCII 数字，跳过校验位重算");
    }
    code_text.to_owned()
}

/// EAN 系校验位：从末位起按 3、1 交替加权，取 10 的补数。
///
/// 形参 `data`：不含校验位的数据位码元（须全为 ASCII 数字）。
///
/// 返回 0..=9 的校验位；含非 ASCII 数字时返回 `None`。
fn ean_check_digit(data: &[u16]) -> Option<u8> {
    let mut sum = 0u32;
    for (index, unit) in data.iter().rev().enumerate() {
        let value = ascii_digit_value(*unit)?;
        // 源 `EANEncoder.computeCheckSum` 从末位开始以 3、1 交替加权。
        sum += if index % 2 == 0 { value * 3 } else { value };
    }
    Some(((10 - sum % 10) % 10) as u8)
}

/// UPC-E 校验位：先展开为 11 位 UPC-A 数据，再按 EAN 规则计算。
///
/// 形参 `data`：7 位 UPC-E 码元（首位数字系统 + 6 位数据）。
///
/// 返回校验位；非 ASCII 数字或无法展开时返回 `None`。
fn upce_check_digit(data: &[u16]) -> Option<u8> {
    let upca = upce_to_upca(data)?;
    ean_check_digit(&upca)
}

/// UPC-E 展开为 UPC-A 的 11 位数据（源 `UPCEEncoder.convertUPCEtoUPCA`）。
///
/// 形参 `data`：7 位 UPC-E 码元（首位数字系统 + 6 位数据）。
///
/// 末位 0/1/2、3、4、5..9 四种展开规则对应源实现；末位非 ASCII 数字或长度不符时返回 `None`。
fn upce_to_upca(data: &[u16]) -> Option<[u16; UPCA_DATA_LEN]> {
    if data.len() != UPCE_DATA_LEN {
        return None;
    }
    let zero = u16::from(b'0');
    // 末位码元收窄为 u8 后按 '0'..='9' 区间匹配展开规则，非 ASCII 数字返回 None。
    let last_digit = char::from(u8::try_from(data[6]).ok()?);
    let upca = match last_digit {
        // 0/1/2：厂商前 3 位 + 末位数字，0000 + 厂商后 3 位。
        '0'..='2' => [
            data[0], data[1], data[2], data[6], zero, zero, zero, zero, data[3], data[4], data[5],
        ],
        // 3：厂商前 4 位，00000 + 末两位。
        '3' => [
            data[0], data[1], data[2], data[3], zero, zero, zero, zero, zero, data[4], data[5],
        ],
        // 4：厂商前 5 位，00000 + 末位。
        '4' => [
            data[0], data[1], data[2], data[3], data[4], zero, zero, zero, zero, zero, data[5],
        ],
        // 5..9：厂商 6 位，0000 + 末位数字。
        '5'..='9' => [
            data[0], data[1], data[2], data[3], data[4], data[5], zero, zero, zero, zero, data[6],
        ],
        _ => return None,
    };
    Some(upca)
}

/// 把 ASCII 数字码元转为数值。
///
/// 形参 `unit`：UTF-16 码元。
///
/// 返回 0..=9；非 ASCII 数字（含 Java `Character.isDigit` 接受的全角/其他语种数字）返回
/// `None`，与源产生异常的行为差异见 parity P-107。
fn ascii_digit_value(unit: u16) -> Option<u32> {
    if (u16::from(b'0')..=u16::from(b'9')).contains(&unit) {
        Some(u32::from(unit - u16::from(b'0')))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{SegmentAlign, TextSegment, complete_code_text, layout_text};

    /// 断言单个分段的关键字段。
    ///
    /// 形参 `segment`：实际分段。
    /// 形参 `text`：期望文本。
    /// 形参 `start`：期望区域起点。
    /// 形参 `width`：期望区域宽度。
    /// 形参 `align`：期望对齐方式。
    fn assert_segment(
        segment: &TextSegment,
        text: &str,
        start: f32,
        width: f32,
        align: SegmentAlign,
    ) {
        assert_eq!(segment.text, text);
        assert_eq!(segment.area_start_ratio.to_bits(), start.to_bits());
        assert_eq!(segment.area_width_ratio.to_bits(), width.to_bits());
        assert_eq!(segment.align, align);
    }

    #[test]
    fn should_append_and_recompute_check_digits_for_ean_upc() {
        // EAN-13：12 位补校验位，13 位重算末位。
        assert_eq!(
            complete_code_text("690123456789", "EAN_13"),
            "6901234567892"
        );
        assert_eq!(
            complete_code_text("6901234567890", "EAN_13"),
            "6901234567892"
        );
        // EAN-8：7 位补，8 位重算。
        assert_eq!(complete_code_text("1234567", "EAN_8"), "12345670");
        assert_eq!(complete_code_text("12345679", "EAN_8"), "12345670");
        // UPC-A：11 位补，12 位重算。
        assert_eq!(complete_code_text("12345678901", "UPC_A"), "123456789012");
        assert_eq!(complete_code_text("123456789010", "UPC_A"), "123456789012");
        // UPC-E：7 位补，8 位重算。
        assert_eq!(complete_code_text("1234567", "UPC_E"), "12345670");
        assert_eq!(complete_code_text("12345678", "UPC_E"), "12345670");
        // 全零数据：加权和为 0 时校验位为 0（源的 sum%10==0 分支）。
        assert_eq!(complete_code_text("0000000", "EAN_8"), "00000000");
        assert_eq!(
            complete_code_text("000000000000", "EAN_13"),
            "0000000000000"
        );
        assert_eq!(complete_code_text("00000000000", "UPC_A"), "000000000000");
        assert_eq!(complete_code_text("0000000", "UPC_E"), "00000000");
    }

    #[test]
    fn should_compute_upce_check_digit_with_four_expansion_rules() {
        // 每项均由源 Java 实测（UPC-E 末位 0..9 覆盖四种展开规则）。
        let cases = [
            ("1234560", "12345601"),
            ("1234561", "12345610"),
            ("1234562", "12345629"),
            ("1234563", "12345639"),
            ("1234564", "12345649"),
            ("1234565", "12345656"),
            ("1234566", "12345663"),
            ("1234567", "12345670"),
            ("1234568", "12345687"),
            ("1234569", "12345694"),
            ("9876543", "98765431"),
            ("0000000", "00000000"),
        ];
        for (input, expected) in cases {
            assert_eq!(complete_code_text(input, "UPC_E"), expected, "{input}");
        }
    }

    #[test]
    fn should_keep_other_lengths_and_non_ean_formats_unchanged() {
        // 长度既非数据位也非数据位 + 1 时原样返回（无论补位还是重算都不触发）。
        assert_eq!(complete_code_text("123456", "EAN_8"), "123456");
        assert_eq!(complete_code_text("123456700", "EAN_8"), "123456700");
        assert_eq!(complete_code_text("69012345678", "EAN_13"), "69012345678");
        assert_eq!(
            complete_code_text("69012345678920", "EAN_13"),
            "69012345678920"
        );
        assert_eq!(complete_code_text("1234567890", "UPC_A"), "1234567890");
        assert_eq!(
            complete_code_text("1234567890120", "UPC_A"),
            "1234567890120"
        );
        assert_eq!(complete_code_text("123456", "UPC_E"), "123456");
        assert_eq!(complete_code_text("123456700", "UPC_E"), "123456700");
        // 非 EAN/UPC 码制、未知码制、空文本与全空白格式均原样返回。
        assert_eq!(complete_code_text("HELLO-39", "CODE_39"), "HELLO-39");
        assert_eq!(complete_code_text("1234567", "FOO"), "1234567");
        assert_eq!(complete_code_text("", "EAN_13"), "");
        assert_eq!(complete_code_text("1234567", ""), "1234567");
        assert_eq!(complete_code_text("1234567", "   "), "1234567");
        assert_eq!(complete_code_text("1234567", "\u{3000}"), "1234567");
    }

    #[test]
    fn should_keep_non_digit_ean_text_unchanged_without_panic() {
        // 源在补全/重算时抛 NumberFormatException 或 InvalidAtributeException（parity P-107）。
        assert_eq!(complete_code_text("ABCDEFG", "EAN_8"), "ABCDEFG");
        assert_eq!(complete_code_text("ABCDEFGHIJKL", "EAN_13"), "ABCDEFGHIJKL");
        assert_eq!(complete_code_text("ABCDEFGHIJK", "UPC_A"), "ABCDEFGHIJK");
        assert_eq!(complete_code_text("ABCDEFG", "UPC_E"), "ABCDEFG");
        assert_eq!(complete_code_text("12345A7", "UPC_E"), "12345A7");
        assert_eq!(complete_code_text("123456X", "UPC_E"), "123456X");
        assert_eq!(complete_code_text("123456_", "EAN_8"), "123456_");
        // Java `Character.isDigit` 接受全角数字并按码点减 '0' 计算，Rust 仅接受 ASCII 数字。
        assert_eq!(
            complete_code_text("６９０１２３４５６７８９", "EAN_13"),
            "６９０１２３４５６７８９"
        );
    }

    #[test]
    fn should_layout_ean8_into_two_half_segments() {
        let segments = layout_text("1234567", "EAN_8", 1);
        assert_eq!(segments.len(), 2);
        assert_segment(
            &segments[0],
            "1234",
            (13.0 - 10.0) / 68.0,
            28.0 / 68.0,
            SegmentAlign::Center,
        );
        assert_segment(
            &segments[1],
            "5670",
            (45.0 - 10.0) / 68.0,
            28.0 / 68.0,
            SegmentAlign::Center,
        );
    }

    #[test]
    fn should_layout_ean13_into_first_digit_and_half_groups() {
        let segments = layout_text("690123456789", "EAN_13", 1);
        assert_eq!(segments.len(), 13);
        // 首位按点定位，不参与居中计算。
        assert_segment(&segments[0], "6", 0.0, 0.0, SegmentAlign::Left);
        let half_start = 8.0 / 96.0;
        let spacing = (43.0 / 96.0 - half_start) / 5.0;
        let left = ["9", "0", "1", "2", "3", "4"];
        for (index, expected) in left.iter().enumerate() {
            assert_segment(
                &segments[1 + index],
                expected,
                half_start + index as f32 * spacing,
                0.0,
                SegmentAlign::Left,
            );
        }
        let right = ["5", "6", "7", "8", "9", "2"];
        let right_start = 50.0 / 96.0;
        for (index, expected) in right.iter().enumerate() {
            assert_segment(
                &segments[7 + index],
                expected,
                right_start + index as f32 * spacing,
                0.0,
                SegmentAlign::Left,
            );
        }
    }

    #[test]
    fn should_layout_upca_and_upce_with_edge_digits() {
        let upca = layout_text("12345678901", "UPC_A", 1);
        assert_eq!(upca.len(), 4);
        assert_segment(&upca[0], "1", 0.0, 0.0, SegmentAlign::Left);
        assert_segment(
            &upca[1],
            "23456",
            (20.0 - 10.0) / 96.0,
            35.0 / 96.0,
            SegmentAlign::Center,
        );
        assert_segment(
            &upca[2],
            "78901",
            (59.0 - 10.0) / 96.0,
            35.0 / 96.0,
            SegmentAlign::Center,
        );
        assert_segment(&upca[3], "2", 0.0, 1.0, SegmentAlign::Right);

        let upce = layout_text("1234567", "UPC_E", 1);
        assert_eq!(upce.len(), 3);
        assert_segment(&upce[0], "1", 0.0, 0.0, SegmentAlign::Left);
        assert_segment(
            &upce[1],
            "234567",
            (13.0 - 10.0) / 52.0,
            42.0 / 52.0,
            SegmentAlign::Center,
        );
        assert_segment(&upce[2], "0", 0.0, 1.0, SegmentAlign::Right);
    }

    #[test]
    fn should_fallback_to_single_segment_when_ean_upc_too_short() {
        let cases = [
            ("123456", "EAN_8", 2, SegmentAlign::Left),
            ("69012345678", "EAN_13", 3, SegmentAlign::Right),
            ("1234567890", "UPC_A", 1, SegmentAlign::Center),
            ("123456", "UPC_E", 2, SegmentAlign::Left),
        ];
        for (text, format, padding, align) in cases {
            let segments = layout_text(text, format, padding);
            assert_eq!(segments.len(), 1, "{format}");
            assert_segment(&segments[0], text, 0.0, 1.0, align);
        }
    }

    #[test]
    fn should_keep_overflow_digits_in_edge_segments() {
        // 超长文本源仍按固定位切分：EAN-13 忽略第 14 位之后，UPC-A/UPC-E 末段收纳余位。
        let ean13 = layout_text("69012345678920", "EAN_13", 1);
        assert_eq!(ean13.len(), 13);
        assert_eq!(ean13[12].text, "2");
        let upca = layout_text("1234567890120", "UPC_A", 1);
        assert_eq!(upca.len(), 4);
        assert_eq!(upca[3].text, "20");
        let upce = layout_text("123456700", "UPC_E", 1);
        assert_eq!(upce.len(), 3);
        assert_eq!(upce[2].text, "00");
        let ean8 = layout_text("123456700", "EAN_8", 1);
        assert_eq!(ean8.len(), 2);
        assert_eq!(ean8[1].text, "56700");
    }

    #[test]
    fn should_map_padding_type_for_non_ean_formats() {
        let cases = [
            (1, SegmentAlign::Center),
            (2, SegmentAlign::Left),
            (3, SegmentAlign::Right),
            (0, SegmentAlign::Center),
            (4, SegmentAlign::Center),
            (-1, SegmentAlign::Center),
        ];
        for (padding, align) in cases {
            let segments = layout_text("ABC-123", "CODE_128", padding);
            assert_eq!(segments.len(), 1);
            assert_segment(&segments[0], "ABC-123", 0.0, 1.0, align);
        }
        // 未知/空白格式按非 EAN/UPC 处理。
        for format in ["FOO", ""] {
            let segments = layout_text("XYZ", format, 3);
            assert_eq!(segments.len(), 1);
            assert_segment(&segments[0], "XYZ", 0.0, 1.0, SegmentAlign::Right);
        }
    }

    #[test]
    fn should_return_empty_segments_for_empty_text() {
        assert!(layout_text("", "EAN_13", 1).is_empty());
        assert!(layout_text("", "CODE_128", 1).is_empty());
        assert!(layout_text("", "", 1).is_empty());
    }

    #[test]
    fn should_slice_by_utf16_units_without_panic() {
        // 非 BMP 字符按 UTF-16 计 2 个码元；切在代理对中间时按 U+FFFD 替换（同 P-63 口径）。
        let segments = layout_text("123😀567", "EAN_8", 1);
        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0].text, "123\u{FFFD}");
        assert_eq!(segments[1].text, "\u{FFFD}567");
        // 完整代理对落在段内时保持原字符。
        let intact = layout_text("😀123456", "EAN_8", 1);
        assert_eq!(intact.len(), 2);
        assert_eq!(intact[0].text, "😀12");
        assert_eq!(intact[1].text, "3456");
    }
}
