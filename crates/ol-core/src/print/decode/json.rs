//! JSON 模板解码器：对齐源 `print.common.printtpl.JsonTemplateDecoder`。
//!
//! 核心逻辑：先把 JSON 文本解析为 `serde_json::Value` 并校验根节点为对象，再反序列化为
//! [`PrintPanel`]——未知字段忽略、缺省键取模型默认值、可选字段的显式 `null` 保持
//! `Option::None`；空文本、语法错误或字段类型不匹配返回 `None` 并记录告警。
//! 设计意图：源实现用 Jackson 3（`FAIL_ON_UNKNOWN_PROPERTIES=false`）映射同一套 DTO，
//! 本实现保持相同的容错边界；Jackson 的标量宽容转换（`"5"`→int、`123`→String 等）刻意
//! 不复刻，由 `serde_json` 严格判定类型，差异登记于 `docs/parity/README.md`（P-58）。

use tracing::warn;

use crate::print::model::PrintPanel;

/// 解码 JSON 模板文本。
///
/// 语义对齐源 `JsonTemplateDecoder.decode(String)`：空文本直接返回 `None`（源不记录
/// 日志）；解析失败或字段类型不匹配返回 `None` 并记录告警（源记录 error 日志）。
/// 未知字段忽略；缺省键使用模型默认值；可选字段的显式 `null` 等价于缺省。
///
/// 形参 `text`：UTF-8 JSON 模板文本。
pub fn decode_json(text: &str) -> Option<PrintPanel> {
    if text.is_empty() {
        return None;
    }
    match try_decode_json(text) {
        Ok(panel) => Some(panel),
        Err(error) => {
            warn!("解析JSON模板失败: {error}");
            None
        }
    }
}

/// 解析 JSON 模板文本并返回失败原因，供设计器加载把原因转换为用户提示。
///
/// 容错边界与 [`decode_json`] 完全一致：未知字段忽略、缺省键取默认值、显式 `null`
/// 仅对可选字段生效；根节点必须为对象（数组/标量按源 Jackson 的 MismatchedInput 失败）。
///
/// 形参 `text`：UTF-8 JSON 模板文本。
pub fn try_decode_json(text: &str) -> Result<PrintPanel, String> {
    let value: serde_json::Value = serde_json::from_str(text).map_err(|error| error.to_string())?;
    // 源 Jackson 只接受对象作为根（数组/标量按 MismatchedInput 失败）。serde 的 struct
    // 默认还能从序列反序列化，必须先拒绝非对象根，避免 "[]" 被当作全默认面板。
    if !value.is_object() {
        return Err("模板根节点不是对象".to_owned());
    }
    serde_json::from_value(value).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::{decode_json, try_decode_json};

    #[test]
    fn should_return_reason_when_try_decode_fails() {
        // 设计器加载需要区分失败原因：语法错误、根非对象与字段类型错误均返回 Err。
        for text in ["", "  \n\t ", "[]", "\"hello\"", "123", "{\"paperWidth\": "] {
            assert!(try_decode_json(text).is_err(), "text={text:?}");
        }
        let non_object = try_decode_json("[]").expect_err("数组根应失败");
        assert_eq!(non_object, "模板根节点不是对象");
        let type_error = try_decode_json(r#"{"gridSize": {"a": 1}}"#).expect_err("类型错误应失败");
        assert!(!type_error.is_empty());

        let panel = try_decode_json(r#"{"charSet": "UTF-8", "modelList": []}"#)
            .expect("合法对象应解码成功");
        assert_eq!(panel.char_set.as_deref(), Some("UTF-8"));
        assert_eq!(panel.model_list, Some(Vec::new()));
    }

    #[test]
    fn should_reject_empty_broken_and_non_object_documents() {
        // 空文本在源实现中提前返回 null；空白文本交给解析器后按失败返回 null。
        assert!(decode_json("").is_none());
        assert!(decode_json("  \n\t ").is_none());
        assert!(decode_json("[]").is_none());
        assert!(decode_json("\"hello\"").is_none());
        assert!(decode_json("123").is_none());
        assert!(decode_json("{\"paperWidth\": ").is_none());
        assert!(decode_json("{\"gridSize\": {\"a\": 1}}").is_none());
    }

    #[test]
    fn should_ignore_unknown_fields_and_keep_optional_nulls() {
        let panel = decode_json(
            r#"{
                "charSet": "UTF-8",
                "unknownTop": 1,
                "printAttribute": null,
                "modelList": null,
                "modelParameterList": []
            }"#,
        )
        .expect("未知字段与显式 null 应可解码");
        assert_eq!(panel.char_set.as_deref(), Some("UTF-8"));
        assert!(panel.print_attribute.is_none());
        assert!(panel.model_list.is_none());
        assert_eq!(panel.model_parameter_list, Some(Vec::new()));
        // 可选字段的显式 null 与缺省键等价。
        assert_eq!(
            decode_json("{}").map(|panel| panel.char_set),
            decode_json(r#"{"charSet": null}"#).map(|panel| panel.char_set)
        );
    }

    #[test]
    fn should_stay_strict_where_jackson_coerces_scalars() {
        // P-58：Jackson 3 接受 "5"→int、123→String、1→boolean 等宽容形态；
        // serde_json 类型不匹配直接失败，不静默复刻 Jackson 转换。
        assert!(decode_json(r#"{"gridSize": "5"}"#).is_none());
        assert!(decode_json(r#"{"charSet": 123}"#).is_none());
        assert!(decode_json(r#"{"modelList": [{"border": 1}]}"#).is_none());
        assert!(decode_json(r#"{"modelList": [{"zIndex": 7.9}]}"#).is_none());
    }

    #[test]
    fn should_reject_null_for_primitives_like_jackson() {
        // Jackson 3 默认 FAIL_ON_NULL_FOR_PRIMITIVES：显式 null→基本类型失败；
        // serde_json 对未标注容错的基元字段同样失败。
        assert!(decode_json(r#"{"gridSize": null}"#).is_none());
        assert!(decode_json(r#"{"modelList": [{"zIndex": null}]}"#).is_none());
        // isFix 是模型层的显式容错（null→0），属已知差异（P-58）。
        let panel =
            decode_json(r#"{"modelList": [{"isFix": null}]}"#).expect("isFix null 应容错为 0");
        assert_eq!(
            panel.model_list.as_ref().map(|models| models[0].is_fix),
            Some(0)
        );
    }
}
