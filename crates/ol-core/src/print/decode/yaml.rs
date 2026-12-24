//! YAML 模板解码器：对齐源 `print.common.printtpl.YamlTemplateDecoder`。
//!
//! 核心逻辑：`serde_yaml` 先解析为 [`serde_yaml::Value`]，顶层必须是映射（源检查
//! SnakeYAML `instanceof Map`）；随后经 `serde_json::Value` 转换为 [`PrintPanel`]，
//! 字段映射与 JSON 解码器一致（未知字段忽略、缺省键取模型默认值、可选字段 null 保持
//! `Option::None`）；任何解析/转换失败返回 `None` 并告警。
//! 设计意图：源实现为 SnakeYAML 2.7（YAML 1.1）＋Jackson `convertValue`，`serde_yaml`
//! 采用 YAML 1.2 核心模式，重复键、1.1 布尔、时间戳、合并键与非有限数等边缘语义存在
//! 差异；这些差异登记于 `docs/parity/README.md`（P-59），Golden 只覆盖两者一致的形态。

use serde_yaml::Value as YamlValue;
use tracing::warn;

use crate::print::model::PrintPanel;

/// 解码 YAML 模板文本。
///
/// 语义对齐源 `YamlTemplateDecoder.decode(String)`：空文本直接返回 `None`（源不记录
/// 日志）；解析失败返回 `None` 并记录告警；顶层不是映射时返回 `None`（源同样静默返回
/// null）。顶层映射经 JSON 值中转后复用 JSON 解码器相同的字段映射规则。
///
/// 形参 `text`：UTF-8 YAML 模板文本。
pub fn decode_yaml(text: &str) -> Option<PrintPanel> {
    if text.is_empty() {
        return None;
    }
    let value: YamlValue = match serde_yaml::from_str(text) {
        Ok(value) => value,
        Err(error) => {
            warn!("解析YAML模板失败: {error}");
            return None;
        }
    };
    // 源 `root instanceof Map` 检查：顶层列表/标量/空文档一律按失败返回 null，
    // 不记录日志（与源的静默返回一致）。
    if !value.is_mapping() {
        return None;
    }
    // 与源一致：YAML 树先转为 JSON 值，再复用 JSON 的字段映射规则。
    let json = match serde_json::to_value(value) {
        Ok(json) => json,
        Err(error) => {
            warn!("转换YAML模板失败: {error}");
            return None;
        }
    };
    match serde_json::from_value(json) {
        Ok(panel) => Some(panel),
        Err(error) => {
            warn!("解析YAML模板失败: {error}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::decode_yaml;

    #[test]
    fn should_require_mapping_root_and_reject_empty_or_broken_documents() {
        assert!(decode_yaml("").is_none());
        assert!(decode_yaml("   \n\t ").is_none());
        assert!(decode_yaml("# 只有注释\n").is_none());
        assert!(decode_yaml("null").is_none());
        assert!(decode_yaml("- a\n- b").is_none());
        assert!(decode_yaml("hello").is_none());
        assert!(decode_yaml("paperWidth: [1, 2").is_none());
    }

    #[test]
    fn should_ignore_unknown_fields_and_treat_optional_nulls_as_missing() {
        let panel = decode_yaml(
            "charSet: UTF-8\n\
             unknownTop: 1\n\
             printAttribute: null\n\
             modelList: null\n\
             tableNotPrintHeight: null\n\
             modelParameterList: []\n",
        )
        .expect("未知字段与可空字段应可解码");
        assert_eq!(panel.char_set.as_deref(), Some("UTF-8"));
        assert!(panel.print_attribute.is_none());
        assert!(panel.model_list.is_none());
        assert!(panel.table_not_print_height.is_none());
        assert_eq!(panel.model_parameter_list, Some(Vec::new()));
        // 可选字段的显式 null 与缺省键等价。
        assert_eq!(
            decode_yaml("{}").map(|panel| panel.bg_color),
            decode_yaml("bgColor: null").map(|panel| panel.bg_color)
        );
    }

    #[test]
    fn should_resolve_anchors_aliases_and_plain_scalars() {
        let panel = decode_yaml(
            "grid: &g 7\n\
             gridSize: *g\n\
             paperWidth: 10.5\n\
             modelList:\n\
             - {classify: text, codeText: '$P{x}', border: true}\n",
        )
        .expect("锚点、别名与普通标量应可解码");
        assert_eq!(panel.grid_size, 7);
        assert_eq!(panel.paper_width, 10.5);
        let models = panel.model_list.as_ref().expect("应含 modelList");
        assert_eq!(models[0].classify.as_deref(), Some("text"));
        assert_eq!(models[0].code_text.as_deref(), Some("$P{x}"));
        assert!(models[0].border);
    }

    #[test]
    fn should_document_snakeyaml_engine_differences() {
        // P-59：SnakeYAML 对重复键后者覆盖并告警；serde_yaml 报错。
        assert!(decode_yaml("gridSize: 1\ngridSize: 2").is_none());
        // YAML 1.1 布尔 yes/on：SnakeYAML 解为 true；serde_yaml 保留字符串，
        // 布尔字段类型不符，字符串字段则保留 "yes" 而非 "true"。
        assert!(decode_yaml("modelList: [{border: yes}]").is_none());
        assert!(decode_yaml("modelList: [{border: on}]").is_none());
        let panel = decode_yaml("charSet: yes").expect("yes 按字符串解出");
        assert_eq!(panel.char_set.as_deref(), Some("yes"));
        // 时间戳：SnakeYAML 解为 Date 再被 Jackson 转 ISO 字符串；serde_yaml 保留原文本。
        let panel = decode_yaml("charSet: 2020-01-01").expect("时间戳按字符串解出");
        assert_eq!(panel.char_set.as_deref(), Some("2020-01-01"));
        // 合并键 <<：SnakeYAML 展开后覆盖；serde_yaml 视为普通未知键，模型保持默认值。
        let panel = decode_yaml("base: &b {gridSize: 7}\n<<: *b").expect("合并键不报错");
        assert_eq!(panel.grid_size, 0);
        // 非字符串映射键：整数/布尔键转成未知字符串键后被忽略（与 Jackson 一致）；
        // null 键转 JSON 失败（源 Jackson 同样拒绝 null 键）。
        let panel = decode_yaml("true: x\n1: y\ngridSize: 3").expect("布尔/整数键应被忽略");
        assert_eq!(panel.grid_size, 3);
        assert!(decode_yaml("null: x\ngridSize: 3").is_none());
        // 非有限数：Jackson 可写入 float 字段；serde_json 无法表示，解码失败。
        assert!(decode_yaml("paperWidth: .inf").is_none());
        assert!(decode_yaml("modelList: [{fontSize: .nan}]").is_none());
    }
}
