//! 二维码内容净化与显示转义工具。
//!
//! 核心逻辑：以 Unicode 码点为单位识别不可见格式字符（ISO 控制字符、零宽字符、
//! 方向控制符、行/段分隔符、隐藏运算符、变体选择符与软连字符），提供净化剥离、
//! 显示转义与反转义三组纯函数；Tab（U+0009）作为可见空白业务数据例外保留。
//! 设计意图：扫码引擎可能输出前导控制字符或零宽字符，净化用于统一去除无业务意义的
//! 不可见字符；显示转义用于在输入框中以 `\x{XX}` 可见文本承载原始码点，二者共享同一
//! 判定清单，避免双写漂移。

/// 判断码点是否为需要从二维码内容中剥离的不可见格式字符。
///
/// Tab（U+0009）例外返回 `false`；NBSP、全角空格等可见空白不在此列。
///
/// 形参 `cp`：待判定的 Unicode 码点。
pub fn is_invisible_format_char(cp: u32) -> bool {
    // Tab 例外：可见空白业务数据，优先于 ISO 控制范围判定。
    if cp == 0x0009 {
        return false;
    }
    // ISO 控制字符：U+0000-001F 与 U+007F-009F（含 GS1 分隔符与 DEL）。
    if cp <= 0x001F || (0x007F..=0x009F).contains(&cp) {
        return true;
    }
    // 零宽家族：U+200B/200C/200D/2060/FEFF。
    if matches!(cp, 0x200B | 0x200C | 0x200D | 0x2060 | 0xFEFF) {
        return true;
    }
    // 方向控制：ALM/LRM/RLM、双向嵌入 U+202A-202E、双向隔离 U+2066-2069。
    if cp == 0x061C
        || matches!(cp, 0x200E | 0x200F)
        || (0x202A..=0x202E).contains(&cp)
        || (0x2066..=0x2069).contains(&cp)
    {
        return true;
    }
    // 行/段分隔符 U+2028/U+2029。
    if matches!(cp, 0x2028 | 0x2029) {
        return true;
    }
    // 隐藏运算符 U+2061-2064 与行间标注 U+FFF9-FFFB。
    if (0x2061..=0x2064).contains(&cp) || (0xFFF9..=0xFFFB).contains(&cp) {
        return true;
    }
    // 变体选择符：VS1-16（BMP）与 VS17-256（14 平面）。
    if (0xFE00..=0xFE0F).contains(&cp) || (0xE0100..=0xE01EF).contains(&cp) {
        return true;
    }
    // 软连字符 U+00AD。
    cp == 0x00AD
}

/// 净化二维码内容：剥离不可见格式字符，保留可见空白、全角字符与替换字符。
///
/// 形参 `content`：扫码引擎原始内容，`None` 返回空串。
pub fn sanitize_qr_content(content: Option<&str>) -> String {
    let Some(content) = content else {
        return String::new();
    };
    content
        .chars()
        .filter(|ch| !is_invisible_format_char(*ch as u32))
        .collect()
}

/// 码内容显示转义：将不可见格式字符转为 `\x{XX}` 可见文本。
///
/// 十六进制大写、最少两位（如 `\x{1C}`、`\x{200B}`）；Tab 例外保留原样。
///
/// 形参 `content`：原始码内容，`None` 返回空串。
pub fn escape_control_for_display(content: Option<&str>) -> String {
    let Some(content) = content else {
        return String::new();
    };
    let mut escaped = String::with_capacity(content.len());
    for ch in content.chars() {
        let cp = ch as u32;
        if is_invisible_format_char(cp) {
            // 超过两位的码点（如 U+200B、U+E0100）按实际十六进制位数输出。
            escaped.push_str(&format!("\\x{{{cp:02X}}}"));
        } else {
            escaped.push(ch);
        }
    }
    escaped
}

/// 显示反转义：将 `\x{XX}` 文本还原为对应码点，是显示转义的逆操作。
///
/// 仅识别反斜杠 + `x` + 大括号内恰好两位十六进制（大小写均可）；
/// 长度不符、非十六进制或缺少大括号的形态原样保留。
///
/// 形参 `text`：输入框显示文本，`None` 返回空串。
pub fn unescape_control_from_display(text: Option<&str>) -> String {
    let Some(text) = text else {
        return String::new();
    };
    let chars: Vec<char> = text.chars().collect();
    let mut restored = String::with_capacity(text.len());
    let mut index = 0;
    while index < chars.len() {
        // `\x{XX}` 恰好六字符形态：整体反转义，其余原样输出。
        if index + 5 < chars.len()
            && chars[index] == '\\'
            && chars[index + 1] == 'x'
            && chars[index + 2] == '{'
            && chars[index + 5] == '}'
            && let (Some(high), Some(low)) =
                (chars[index + 3].to_digit(16), chars[index + 4].to_digit(16))
            && let Some(ch) = char::from_u32(high * 16 + low)
        {
            restored.push(ch);
            index += 6;
            continue;
        }
        restored.push(chars[index]);
        index += 1;
    }
    restored
}

#[cfg(test)]
mod tests {
    use super::{
        escape_control_for_display, is_invisible_format_char, sanitize_qr_content,
        unescape_control_from_display,
    };

    #[test]
    fn should_strip_invisible_qr_chars_but_keep_tab_and_spaces() {
        let raw = "\u{1C}AB\tC\u{200B}\u{2028}\u{FE0F}D\u{00A0}\u{3000}";
        assert_eq!(sanitize_qr_content(Some(raw)), "AB\tCD\u{00A0}\u{3000}");
        assert_eq!(
            escape_control_for_display(Some(raw)),
            "\\x{1C}AB\tC\\x{200B}\\x{2028}\\x{FE0F}D\u{00A0}\u{3000}"
        );
        // 仅两位十六进制转义可往返还原（超过两位的 \x{200B} 等按非法形态原样保留）。
        let two_digit_raw = "\u{1C}AB\tCD";
        let escaped = escape_control_for_display(Some(two_digit_raw));
        assert_eq!(escaped, "\\x{1C}AB\tCD");
        assert_eq!(unescape_control_from_display(Some(&escaped)), two_digit_raw);
        assert_eq!(
            unescape_control_from_display(Some("\\x{200B}")),
            "\\x{200B}"
        );
        // 仅识别恰好两位十六进制，非法形态原样保留。
        assert_eq!(unescape_control_from_display(Some("\\x{1}")), "\\x{1}");
        assert_eq!(unescape_control_from_display(Some("\\x{GG}")), "\\x{GG}");
        assert_eq!(unescape_control_from_display(Some("\\x{123}")), "\\x{123}");
        assert_eq!(
            unescape_control_from_display(Some("\\x{1c}A\\x{41}")),
            "\u{1C}AA"
        );
        assert_eq!(sanitize_qr_content(None), "");
        assert_eq!(escape_control_for_display(None), "");
        assert_eq!(unescape_control_from_display(None), "");
        // 其余不可见格式字符范围与 Tab 例外。
        assert_eq!(
            sanitize_qr_content(Some("\u{00AD}A\u{202E}\u{2066}\u{2061}\u{FFF9}\u{E0100}")),
            "A"
        );
        assert_eq!(escape_control_for_display(Some("\u{E0100}")), "\\x{E0100}");
        assert!(!is_invisible_format_char(0x09));
        assert!(is_invisible_format_char(0x00));
        assert!(is_invisible_format_char(0x1F));
        assert!(is_invisible_format_char(0x7F));
        assert!(is_invisible_format_char(0x9F));
        assert!(is_invisible_format_char(0x061C));
        assert!(is_invisible_format_char(0x200E));
        assert!(is_invisible_format_char(0x200F));
        assert!(is_invisible_format_char(0x202A));
        assert!(is_invisible_format_char(0x202E));
        assert!(is_invisible_format_char(0x2066));
        assert!(is_invisible_format_char(0x2069));
        assert!(is_invisible_format_char(0x2064));
        assert!(is_invisible_format_char(0xFFFB));
        assert!(is_invisible_format_char(0xFE00));
        assert!(is_invisible_format_char(0xFE0F));
        assert!(is_invisible_format_char(0xE0100));
        assert!(is_invisible_format_char(0xE01EF));
        assert!(!is_invisible_format_char(0x00A0));
        assert!(!is_invisible_format_char(0x3000));
        assert!(!is_invisible_format_char(0xFFFD));
    }
}
