//! 打印模型内容（content）与样式（style）字符串生成：对齐源 `PrintModelUtil` 的解析契约。
//!
//! 核心逻辑：源项目只保留解析方向（`getContentParams`/`getStyleParam`），本模块实现其严格逆
//! ——给定 [`PrintModel`] 生成源解析器可无损读回的 `key=value&&...` 内容串与 CSS 内联样式串。
//! 内容串按源解析器的键序输出：`text`/`varText` 为净值 + `&&rotate=`；`qrcode` 为
//! text/format/width/qrErrorLevel；`barcode` 为 text/format/width/height/textSize/
//! qrCodeTextFont/rotate/barCodeFontPaddingType；`image` 直接输出净值；`line`/`arrow`
//! 输出 `codeFormat`；无解析规则的类型（形状、表格、纸张等）输出空串。
//!
//! URL 修补对齐源解析器的两步修复：文本先 `%`→`%25`、再 `+`→`%2B`（单遍替换），
//! 保证源 `URLDecoder.decode` 能还原原始字符；源格式对文本中的 `&&` 与结尾 `px` 无转义
//! （解析器按 `&&` 切键、`getParam` 去尾部 `px`），本模块同样不额外转义，保持逐字一致。
//! 已知边界：`text`/`varText` 的 `codeText` 自身含 `&&rotate=` 时生成串不可被源解析器读回
//! （源按首个分隔符切分后对残余文本执行 `Float.parseFloat` 会抛 `NumberFormatException`）；
//! 本模块不引入额外转义方言，该边界登记于 parity。
//!
//! 设计意图：字符串格式只在服务端兼容场景使用（服务端按源 `PrintModelUtil` 解读），
//! 生成器不引入任何模板/转义方言；样式串始终按源键序输出 z-index/width/height/top/left/
//! color/font-weight/font-style/text-decoration/font-family/font-size/text-align/
//! background/border，可选文本字段（颜色/字体族/水平对齐）仅在模型字段为 `Some` 时输出
//! （空串仍输出 `color:;` 等，保持 `Some("")` 与缺失可区分），避免把 `null` 归一为空串。

use ol_core::print::model::PrintModel;

/// text 内容的分隔键：源解析器按 `&&rotate=` 切分内容与旋转角。
const ROTATE_KEY: &str = "&&rotate=";

/// 生成组件的内容字符串（源 `PrintModelUtil` 内容格式）。
///
/// 键序与源解析器的读取顺序一致；`image`/`dynImage` 直接输出净值，`line`/`arrow`
/// 输出 `codeFormat`，无内容规则的 classify（形状/表格/纸张等）输出空串。
/// 文本类 URL 修补使用单遍替换（`%`→`%25`、`+`→`%2B`），与源解析器的两步修复互逆。
/// `text`/`varText` 的 `codeText` 自身含 `&&rotate=` 时生成串无法被源解析器读回
/// （源对首个分隔符后的残余文本执行数值解析），保持逐字输出、不做额外转义。
///
/// 形参 `model`：待序列化的打印模型。
pub fn content(model: &PrintModel) -> String {
    let code_text = model.code_text.as_deref().unwrap_or_default();
    match model.classify.as_deref().unwrap_or_default() {
        "image" | "dynImage" => code_text.to_owned(),
        "text" | "varText" => format!("{code_text}{ROTATE_KEY}{}", model.rotate),
        "qrcode" | "staticQrcode" => {
            let text = encode_source_text(code_text);
            let format = model.code_format.as_deref().unwrap_or_default();
            let width = model.code_width;
            let level = model.qr_error_level.as_deref().unwrap_or_default();
            format!("text={text}&&format={format}&&width={width}&&qrErrorLevel={level}")
        }
        "barcode" | "staticBarcode" => {
            let text = encode_source_text(code_text);
            let format = model.code_format.as_deref().unwrap_or_default();
            let font = model.qr_code_text_font.as_deref().unwrap_or_default();
            let width = model.code_width;
            let height = model.code_height;
            let text_size = model.code_text_size;
            let rotate = model.rotate;
            let padding = model.bar_code_font_padding_type;
            format!(
                "text={text}&&format={format}&&width={width}&&height={height}&&\
                 textSize={text_size}&&qrCodeTextFont={font}&&rotate={rotate}&&\
                 barCodeFontPaddingType={padding}"
            )
        }
        "line" | "arrow" => model.code_format.clone().unwrap_or_default(),
        _ => String::new(),
    }
}

/// 生成组件的 CSS 内联样式字符串（源 `PrintModelUtil` 样式格式）。
///
/// 键序固定为 z-index/width/height/top/left/color/font-weight/font-style/
/// text-decoration/font-family/font-size/text-align/background/border；
/// 可选文本字段（颜色/字体族/水平对齐）仅在字段为 `Some` 时输出（空串仍输出
/// `color:;` 等，保持 `Some("")` 与缺失可区分），避免 `null` 归一为空串；
/// 背景缺省输出 `none`、无边框输出 `border:none;`（源解析器据此跳过写入）。
///
/// 形参 `model`：待序列化的打印模型。
pub fn style(model: &PrintModel) -> String {
    let mut css = String::new();
    css.push_str(&format!("z-index:{};", model.z_index));
    css.push_str(&format!("width:{}px;", model.width));
    css.push_str(&format!("height:{}px;", model.height));
    css.push_str(&format!("top:{}px;", model.top));
    css.push_str(&format!("left:{}px;", model.left));
    if let Some(color) = &model.font_color {
        css.push_str(&format!("color:{color};"));
    }
    css.push_str(if model.font_bold {
        "font-weight:bold;"
    } else {
        "font-weight:normal;"
    });
    css.push_str(if model.font_italic {
        "font-style:italic;"
    } else {
        "font-style:normal;"
    });
    css.push_str(if model.font_underline {
        "text-decoration:underline;"
    } else {
        "text-decoration:none;"
    });
    if let Some(family) = &model.font_family {
        css.push_str(&format!("font-family:{family};"));
    }
    css.push_str(&format!("font-size:{}px;", model.font_size));
    if let Some(align) = &model.font_align {
        css.push_str(&format!("text-align:{align};"));
    }
    match &model.background {
        Some(background) => css.push_str(&format!("background:{background};")),
        None => css.push_str("background:none;"),
    }
    if model.border {
        let mut parts = vec![format!("{}px", model.border_width)];
        // 空颜色不进入边框串：源解析器对空片段会写入「非实线」，两段式输出可保持原值。
        if let Some(color) = &model.border_color
            && !color.is_empty()
        {
            parts.push(color.clone());
        }
        parts.push(
            if model.border_line_solid {
                "solid"
            } else {
                "dashed"
            }
            .to_owned(),
        );
        css.push_str(&format!("border:{};", parts.join(" ")));
    } else {
        css.push_str("border:none;");
    }
    css
}

/// 按源解析器的修补目标编码内容文本：单遍把 `%` 替换为 `%25`、`+` 替换为 `%2B`。
///
/// 生成后的文本经源 `URLDecoder.decode`（先修补裸 `%`、再修补裸 `+`）可还原原值；
/// 其余字符（含非 ASCII 与单个 `&`）原样输出，与源格式一致。
///
/// 形参 `text`：原始编码内容。
fn encode_source_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '%' => out.push_str("%25"),
            '+' => out.push_str("%2B"),
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use ol_core::print::model::PrintModel;

    use super::{content, style};

    /// 构造指定 classify 与编码内容的模型。
    ///
    /// 形参 `classify`：组件分类；
    /// 形参 `code_text`：编码内容。
    fn model(classify: &str, code_text: &str) -> PrintModel {
        PrintModel {
            classify: Some(classify.to_owned()),
            code_text: Some(code_text.to_owned()),
            ..PrintModel::default()
        }
    }

    /// 源 `getParam` 的测试替身：取左右边界之间的值并去除尾部 `px`。
    ///
    /// 形参 `content`：内容字符串；
    /// 形参 `left`：左边界；
    /// 形参 `right`：右边界，空串表示截取到末尾。
    fn get_param(content: &str, left: &str, right: &str) -> String {
        let Some(left_index) = content.find(left) else {
            return String::new();
        };
        let start = left_index + left.len();
        let result = if right.is_empty() {
            &content[start..]
        } else {
            let Some(offset) = content[start..].find(right) else {
                return String::new();
            };
            &content[start..start + offset]
        };
        result.strip_suffix("px").unwrap_or(result).to_owned()
    }

    /// 源 `URLDecoder` 的测试替身：先做 `%`/`+` 修补，再按 UTF-8 百分号解码。
    ///
    /// 形参 `text`：待解码文本。
    fn decode_like_source(text: &str) -> String {
        // 第一步：未成对的百分号补齐为 %25（与源正则有界回看语义等价）。
        let chars: Vec<char> = text.chars().collect();
        let mut repaired = String::with_capacity(text.len());
        let mut index = 0;
        while index < chars.len() {
            if chars[index] == '%'
                && !(index + 2 < chars.len()
                    && chars[index + 1].is_ascii_hexdigit()
                    && chars[index + 2].is_ascii_hexdigit())
            {
                repaired.push_str("%25");
                index += 1;
                continue;
            }
            repaired.push(chars[index]);
            index += 1;
        }
        // 第二步：裸加号修补为 %2B，随后统一按 UTF-8 百分号解码。
        let repaired = repaired.replace('+', "%2B");
        let raw = repaired.as_bytes();
        let mut out = Vec::with_capacity(raw.len());
        let mut cursor = 0;
        while cursor < raw.len() {
            if raw[cursor] == b'%' && cursor + 2 < raw.len() {
                let hex = std::str::from_utf8(&raw[cursor + 1..cursor + 3]).unwrap_or("");
                if let Ok(byte) = u8::from_str_radix(hex, 16) {
                    out.push(byte);
                    cursor += 3;
                    continue;
                }
            }
            out.push(raw[cursor]);
            cursor += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    #[test]
    fn should_serialize_text_content_with_rotate_suffix() {
        let mut text = model("text", "<div>标题</div>");
        text.rotate = 90;
        assert_eq!(content(&text), "<div>标题</div>&&rotate=90");

        let mut var_text = model("varText", "$P{carr_code}");
        var_text.rotate = 0;
        assert_eq!(content(&var_text), "$P{carr_code}&&rotate=0");
    }

    #[test]
    fn should_serialize_image_and_unknown_classifies_as_source() {
        for classify in ["image", "dynImage"] {
            let image = model(classify, "base64data");
            assert_eq!(content(&image), "base64data", "{classify}");
        }
        // 形状/表格/纸张等源解析器无内容规则的 classify 输出空串。
        for classify in ["box", "circle", "table", "paper", "richtext", "unknown"] {
            let other = model(classify, "ignored");
            assert_eq!(content(&other), "", "{classify}");
        }
        let no_text = PrintModel {
            classify: Some("image".to_owned()),
            ..PrintModel::default()
        };
        assert_eq!(content(&no_text), "");
    }

    #[test]
    fn should_serialize_line_and_arrow_code_format_verbatim() {
        let mut line = model("line", "ignored");
        line.code_format = Some("p".to_owned());
        assert_eq!(content(&line), "p");

        let mut arrow = model("arrow", "ignored");
        arrow.code_format = Some("up-double".to_owned());
        assert_eq!(content(&arrow), "up-double");

        let none = model("line", "ignored");
        assert_eq!(content(&none), "");
    }

    #[test]
    fn should_serialize_qrcode_with_source_key_order_and_url_repair() {
        let mut qr = model("qrcode", "ab+c%20d&x");
        qr.code_format = Some("QR_CODE".to_owned());
        qr.code_width = 100;
        qr.qr_error_level = Some("H".to_owned());
        let encoded = content(&qr);
        assert_eq!(
            encoded,
            "text=ab%2Bc%2520d&x&&format=QR_CODE&&width=100&&qrErrorLevel=H"
        );
        // 源解析器按同一键序取回原始文本（含加号/百分号/中文）。
        assert_eq!(
            decode_like_source(&get_param(&encoded, "text=", "&&format=")),
            "ab+c%20d&x"
        );
        assert_eq!(get_param(&encoded, "format=", "&&width="), "QR_CODE");
        assert_eq!(get_param(&encoded, "width=", "&&qrErrorLevel="), "100");
        assert_eq!(get_param(&encoded, "qrErrorLevel=", ""), "H");

        let mut static_qr = model("staticQrcode", "中文+%");
        static_qr.code_format = Some("DATA_MATRIX".to_owned());
        static_qr.code_width = 80;
        static_qr.qr_error_level = Some("L".to_owned());
        assert_eq!(
            content(&static_qr),
            "text=中文%2B%25&&format=DATA_MATRIX&&width=80&&qrErrorLevel=L"
        );
    }

    #[test]
    fn should_serialize_barcode_like_source_test_vector() {
        // 源 PrintModelUtilTest 的条码向量的逆：模型 → 与源测试同形的内容串。
        let mut barcode = model("barcode", "123");
        barcode.code_format = Some("CODE_128".to_owned());
        barcode.code_width = 200;
        barcode.code_height = 80;
        barcode.code_text_size = 12;
        barcode.qr_code_text_font = Some("Arial".to_owned());
        barcode.rotate = 0;
        barcode.bar_code_font_padding_type = 1;
        let encoded = content(&barcode);
        assert_eq!(
            encoded,
            "text=123&&format=CODE_128&&width=200&&height=80&&textSize=12&&\
             qrCodeTextFont=Arial&&rotate=0&&barCodeFontPaddingType=1"
        );
        assert_eq!(
            decode_like_source(&get_param(&encoded, "text=", "&&format=")),
            "123"
        );
        assert_eq!(get_param(&encoded, "format=", "&&width="), "CODE_128");
        assert_eq!(get_param(&encoded, "width=", "&&height="), "200");
        assert_eq!(get_param(&encoded, "height=", "&&textSize="), "80");
        assert_eq!(get_param(&encoded, "textSize=", "&&qrCodeTextFont="), "12");
        assert_eq!(get_param(&encoded, "qrCodeTextFont=", "&&rotate="), "Arial");
        assert_eq!(
            get_param(&encoded, "rotate=", "&&barCodeFontPaddingType="),
            "0"
        );
        assert_eq!(get_param(&encoded, "barCodeFontPaddingType=", ""), "1");

        // 静态条码共用同一规则；字体缺失输出空值（源解析器将空串写入字体字段）。
        let mut static_bar = model("staticBarcode", "A+B%");
        static_bar.code_format = Some("EAN_13".to_owned());
        static_bar.qr_code_text_font = None;
        let encoded = content(&static_bar);
        assert_eq!(
            encoded,
            "text=A%2BB%25&&format=EAN_13&&width=0&&height=0&&textSize=0&&\
             qrCodeTextFont=&&rotate=0&&barCodeFontPaddingType=0"
        );
    }

    #[test]
    fn should_serialize_full_style_in_source_key_order() {
        let mut text = model("text", "<div>标题</div>");
        text.z_index = 3;
        text.width = 30;
        text.height = 10;
        text.top = 5;
        text.left = 6;
        text.font_color = Some("#FF0000".to_owned());
        text.font_bold = true;
        text.font_italic = true;
        text.font_underline = true;
        text.font_family = Some("SimSun".to_owned());
        text.font_size = 12.5;
        text.font_align = Some("center".to_owned());
        text.background = Some("#00FF00".to_owned());
        text.border = true;
        text.border_width = 2;
        text.border_color = Some("#000000".to_owned());
        text.border_line_solid = true;
        assert_eq!(
            style(&text),
            "z-index:3;width:30px;height:10px;top:5px;left:6px;color:#FF0000;\
             font-weight:bold;font-style:italic;text-decoration:underline;\
             font-family:SimSun;font-size:12.5px;text-align:center;background:#00FF00;\
             border:2px #000000 solid;"
        );
    }

    #[test]
    fn should_serialize_default_style_with_none_background_and_border() {
        let model = PrintModel::default();
        assert_eq!(
            style(&model),
            "z-index:0;width:0px;height:0px;top:0px;left:0px;font-weight:normal;\
             font-style:normal;text-decoration:none;font-size:0px;background:none;border:none;"
        );

        // 可选文本字段只在有值时输出：红色缺失时不得出现 color 键。
        assert!(!style(&model).contains("color:"));
        assert!(!style(&model).contains("font-family:"));

        let border = PrintModel {
            border: true,
            border_width: 1,
            border_line_solid: false,
            ..PrintModel::default()
        };
        assert_eq!(
            style(&border),
            "z-index:0;width:0px;height:0px;top:0px;left:0px;font-weight:normal;\
             font-style:normal;text-decoration:none;font-size:0px;background:none;\
             border:1px dashed;"
        );
    }

    #[test]
    fn should_extract_style_values_like_source_get_param() {
        let model = PrintModel {
            z_index: 9,
            width: 100,
            height: 50,
            top: 10,
            left: 20,
            font_color: Some("#FF0000".to_owned()),
            font_size: 14.0,
            background: Some("#00FF00".to_owned()),
            border: true,
            border_width: 3,
            border_color: Some("#123456".to_owned()),
            border_line_solid: true,
            ..PrintModel::default()
        };
        let css = style(&model);
        assert_eq!(get_param(&css, "z-index:", ";"), "9");
        assert_eq!(get_param(&css, "width:", ";"), "100");
        assert_eq!(get_param(&css, "height:", ";"), "50");
        assert_eq!(get_param(&css, "top:", ";"), "10");
        assert_eq!(get_param(&css, "left:", ";"), "20");
        assert_eq!(get_param(&css, "color:", ";"), "#FF0000");
        assert_eq!(get_param(&css, "font-size:", ";"), "14");
        assert_eq!(get_param(&css, "background:", ";"), "#00FF00");
        let border = get_param(&css, "border:", ";");
        assert_eq!(border, "3px #123456 solid");
        let parts: Vec<&str> = border.split(' ').collect();
        assert_eq!(parts, ["3px", "#123456", "solid"]);
    }
}
