//! 模板格式注册表：对齐源 `print.common.printtpl.TemplateFormatRegistry` 与
//! `PrintStrategyBootstrap` 的内置解码器注册。
//!
//! 核心逻辑：内置 `xml`/`json`/`yaml` 三种格式（[`TemplateFormat`]）按名称区分大小写
//! 查找，统一先把字节按 UTF-8 损失性解码（对齐 Java `new String(bytes, UTF_8)`）再交给
//! 对应解码器；`sniff` 按 Java `TemplateFormatRegistry.sniff` 的首字符规则推断格式。
//! 设计意图：P3a 的指令分派只按调用方显式给出的格式名查表，绝不调用 `sniff` 改变用户
//! 指定的格式（`sniff` 仅作为公开工具供明确需要嗅探的调用方使用）；源实现支持运行期
//! 注册任意扩展格式，P3a 只固定内置三种，差异登记于 `docs/parity/README.md`（P-60）。

use crate::javacompat::str::java_trim;
use crate::print::decode::json::decode_json;
use crate::print::decode::xml::decode_xml;
use crate::print::decode::yaml::decode_yaml;
use crate::print::model::PrintPanel;

/// 内置模板格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TemplateFormat {
    /// XML 模板（源 `xml` 适配器，委托 `DecodeXMLDoc`）。
    Xml,
    /// JSON 模板（源 `json` 适配器，委托 `JsonTemplateDecoder`）。
    Json,
    /// YAML 模板（源 `yaml` 解码器）。
    Yaml,
}

impl TemplateFormat {
    /// 返回格式的注册名（与源 `TemplateFormatDecoder.format()` 一致）。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Xml => "xml",
            Self::Json => "json",
            Self::Yaml => "yaml",
        }
    }

    /// 按注册名查找内置格式，区分大小写（对齐源 `Map.get(format)`）。
    ///
    /// 形参 `name`：格式注册名（`xml`/`json`/`yaml`）。
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "xml" => Some(Self::Xml),
            "json" => Some(Self::Json),
            "yaml" => Some(Self::Yaml),
            _ => None,
        }
    }

    /// 解码模板字节：先按 UTF-8 损失性解码，再交给对应格式解码器。
    ///
    /// 对齐 Java `new String(bytes, UTF_8)`：非法 UTF-8 字节替换为 U+FFFD 后继续解析，
    /// 不因编码错误直接返回 `None`。空字节视为空文本，各解码器按失败返回 `None`。
    ///
    /// 形参 `bytes`：模板原始字节。
    pub fn decode(&self, bytes: &[u8]) -> Option<PrintPanel> {
        let text = String::from_utf8_lossy(bytes);
        match self {
            Self::Xml => decode_xml(&text),
            Self::Json => decode_json(&text),
            Self::Yaml => decode_yaml(&text),
        }
    }
}

/// 按格式注册名解码模板字节。
///
/// 未注册的格式（含空串与大小写不匹配）返回 `None`，与源
/// `TemplateFormatRegistry.getDecoder(format) == null` 的分派结果一致。
///
/// 形参 `format`：格式注册名（区分大小写）；
/// 形参 `bytes`：模板原始字节。
pub fn decode_by_name(format: &str, bytes: &[u8]) -> Option<PrintPanel> {
    TemplateFormat::from_name(format)?.decode(bytes)
}

/// 判断格式是否为内置注册格式（仅 `xml`/`json`/`yaml`，区分大小写）。
///
/// 形参 `format`：格式注册名。
pub fn is_registered_format(format: &str) -> bool {
    TemplateFormat::from_name(format).is_some()
}

/// 按模板内容推断格式。
///
/// 对齐源 `TemplateFormatRegistry.sniff`：空字节或 `String.trim()` 后为空 → YAML；
/// 首字符 `<` → XML；`{`/`[` → JSON；其余 → YAML。此处 `trim` 使用
/// [`java_trim`]（去掉首尾码点 `<= U+0020`），因此前导 `\u{0001}` 会被去掉，
/// 而 U+3000 等非 ASCII 空白不会被去掉。
pub fn sniff(bytes: &[u8]) -> TemplateFormat {
    let text = String::from_utf8_lossy(bytes);
    match java_trim(&text).chars().next() {
        Some('<') => TemplateFormat::Xml,
        Some('{' | '[') => TemplateFormat::Json,
        _ => TemplateFormat::Yaml,
    }
}

#[cfg(test)]
mod tests {
    use super::{TemplateFormat, decode_by_name, is_registered_format, sniff};

    #[test]
    fn should_lookup_format_names_case_sensitively() {
        assert_eq!(TemplateFormat::from_name("xml"), Some(TemplateFormat::Xml));
        assert_eq!(
            TemplateFormat::from_name("json"),
            Some(TemplateFormat::Json)
        );
        assert_eq!(
            TemplateFormat::from_name("yaml"),
            Some(TemplateFormat::Yaml)
        );
        assert_eq!(TemplateFormat::Xml.as_str(), "xml");
        assert_eq!(TemplateFormat::Json.as_str(), "json");
        assert_eq!(TemplateFormat::Yaml.as_str(), "yaml");
        // 源 Map.get(format) 区分大小写，也不接受首尾空白。
        assert_eq!(TemplateFormat::from_name("XML"), None);
        assert_eq!(TemplateFormat::from_name(" yaml"), None);
        assert_eq!(TemplateFormat::from_name(""), None);
    }

    #[test]
    fn should_sniff_with_java_trim_semantics() {
        assert_eq!(sniff(b""), TemplateFormat::Yaml);
        assert_eq!(sniff(b" \t\r\n"), TemplateFormat::Yaml);
        assert_eq!(sniff(b"<model/>"), TemplateFormat::Xml);
        assert_eq!(sniff(b" \t<model/>"), TemplateFormat::Xml);
        assert_eq!(sniff(br#"{"charSet": "UTF-8"}"#), TemplateFormat::Json);
        assert_eq!(sniff(b"[1, 2]"), TemplateFormat::Json);
        assert_eq!(sniff(b"charSet: UTF-8"), TemplateFormat::Yaml);
        // Java String.trim 去掉 <= U+0020：SOH 被去掉后可嗅探到 XML。
        assert_eq!(sniff("\u{0001}<model/>".as_bytes()), TemplateFormat::Xml);
        // U+3000 不属于 Java trim 范围：首字符即全角空格，落入 YAML。
        assert_eq!(sniff("\u{3000}<model/>".as_bytes()), TemplateFormat::Yaml);
        // 仅由 SOH/空白组成的输入 trim 后为空 → YAML。
        assert_eq!(
            sniff("\u{0001}\u{001F} \t".as_bytes()),
            TemplateFormat::Yaml
        );
    }

    #[test]
    fn should_decode_by_registered_name_without_sniffing() {
        let xml = br#"<model charSet="UTF-8"><text width="10" height="10"><codeText>x</codeText></text></model>"#;
        let json = br#"{"charSet":"UTF-8"}"#;
        let yaml = b"charSet: UTF-8\n";
        assert_eq!(
            decode_by_name("xml", xml).and_then(|panel| panel.char_set),
            Some("UTF-8".to_owned())
        );
        assert_eq!(
            decode_by_name("json", json).and_then(|panel| panel.char_set),
            Some("UTF-8".to_owned())
        );
        assert_eq!(
            decode_by_name("yaml", yaml).and_then(|panel| panel.char_set),
            Some("UTF-8".to_owned())
        );
        assert!(is_registered_format("xml"));
        assert!(is_registered_format("json"));
        assert!(is_registered_format("yaml"));

        // 未注册、空串与大小写不匹配 → None。
        assert!(decode_by_name("JSON", json).is_none());
        assert!(decode_by_name("", json).is_none());
        assert!(decode_by_name("rdlx", json).is_none());
        assert!(!is_registered_format("JSON"));
        assert!(!is_registered_format(""));

        // 分派不嗅探：JSON 内容按 xml 解码必须失败（若走 sniff 会被改成 json 并成功）。
        assert!(decode_by_name("xml", json).is_none());
        // YAML 语法接受 JSON 流映射，按 yaml 分派可正常得到字段。
        assert_eq!(
            decode_by_name("yaml", json).and_then(|panel| panel.char_set),
            Some("UTF-8".to_owned())
        );

        // 三种格式的字节入口统一 UTF-8 lossy（对齐 Java new String(bytes, UTF_8)）。
        let lossy = decode_by_name("json", b"{\"charSet\":\"\xFF\"}").expect("非法 UTF-8 应替换");
        assert_eq!(lossy.char_set.as_deref(), Some("\u{FFFD}"));
    }
}
