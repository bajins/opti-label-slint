//! YAML 模板解码器：对齐源 `print.common.printtpl.YamlTemplateDecoder`。
//!
//! 核心逻辑：`serde_yaml` 先解析为 [`serde_yaml::Value`]，顶层必须是映射（源检查
//! SnakeYAML `instanceof Map`）；随后经 `serde_json::Value` 转换为 [`PrintPanel`]，
//! 字段映射与 JSON 解码器一致（未知字段忽略、缺省键取模型默认值、可选字段 null 保持
//! `Option::None`）；任何解析/转换失败返回 `None` 并告警。
//! 设计意图：源实现为 SnakeYAML 2.7（YAML 1.1）＋Jackson `convertValue`，`serde_yaml`
//! 采用 YAML 1.2 核心模式，重复键、1.1 布尔、时间戳、合并键与非有限数等边缘语义存在
//! 差异；这些差异登记于 `docs/parity/README.md`（P-59），Golden 只覆盖两者一致的形态。
//! 资源约束：`serde_yaml` 在反序列化时展开别名且不限制别名数量，解析前先按 SnakeYAML
//! 默认值预检码点上限与别名记号预算（近似扫描，差异登记于 P-80），防止小型别名炸弹
//! 放大内存。

use serde_yaml::Value as YamlValue;
use tracing::warn;

use crate::print::model::PrintPanel;

/// SnakeYAML `LoaderOptions.codePointLimit` 的默认码点上限。
const MAX_CODE_POINTS: usize = 3_145_728;

/// SnakeYAML `LoaderOptions.maxAliasesForCollections` 的默认别名上限。
const MAX_ALIASES: usize = 50;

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
    // 资源预检：先判字节长度（UTF-8 字节数不小于码点数）避免大输入的双重全量扫描，
    // 再按码点数与别名预算拒绝，均在 `serde_yaml` 解析（会展开别名）之前完成。
    if text.len() > MAX_CODE_POINTS && text.chars().count() > MAX_CODE_POINTS {
        warn!("YAML模板超过码点上限{MAX_CODE_POINTS}, 拒绝解析");
        return None;
    }
    if count_alias_tokens(text, MAX_ALIASES) > MAX_ALIASES {
        warn!("YAML模板别名数超过上限{MAX_ALIASES}, 拒绝解析");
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

/// 别名扫描状态：普通文本、单/双引号标量内部与行注释内部。
#[derive(Clone, Copy)]
enum AliasScanState {
    /// 普通文本；仅此状态下的 `*name` 计为别名记号。
    Plain,
    /// 单引号标量内部，`''` 为转义的单引号。
    SingleQuoted,
    /// 双引号标量内部，反斜杠转义下一字符。
    DoubleQuoted,
    /// 行注释内部，直到换行。
    Comment,
}

/// 估算别名记号（`*name`）数量；超过 `limit` 时提前返回。
///
/// SnakeYAML 在解析阶段按别名事件计数并拒绝超限文档，而 `serde_yaml` 在反序列化时展开
/// 别名、无数量限制，小型别名炸弹即可放大内存。扫描器只排除单/双引号标量与行注释中的
/// `*`；块标量内容与紧凑流式映射写法按普通文本处理，可能把文本中的 `*` 多计为别名——
/// 多计只会更早拒绝、不会放过攻击输入（近似性登记于 parity）。
///
/// 形参 `text`：UTF-8 YAML 文本；
/// 形参 `limit`：别名预算，计数超过该值即提前返回。
fn count_alias_tokens(text: &str, limit: usize) -> usize {
    let mut state = AliasScanState::Plain;
    let mut escaped = false;
    let mut previous: Option<char> = None;
    let mut count = 0usize;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match state {
            AliasScanState::Plain => match ch {
                '\'' => state = AliasScanState::SingleQuoted,
                '"' => state = AliasScanState::DoubleQuoted,
                // `#` 仅在行首或空白之后才开始注释（`a#b` 中的 `#` 属于普通标量）。
                '#' if previous.is_none_or(char::is_whitespace) => {
                    state = AliasScanState::Comment;
                }
                '*' if at_node_start(previous) => {
                    count += 1;
                    if count > limit {
                        return count;
                    }
                }
                _ => {}
            },
            AliasScanState::SingleQuoted => {
                if ch == '\'' {
                    // `''` 是标量内的转义单引号，仍处于单引号状态。
                    if chars.peek() == Some(&'\'') {
                        let _ = chars.next();
                    } else {
                        state = AliasScanState::Plain;
                    }
                }
            }
            AliasScanState::DoubleQuoted => {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    state = AliasScanState::Plain;
                }
            }
            AliasScanState::Comment => {
                if ch == '\n' {
                    state = AliasScanState::Plain;
                }
            }
        }
        previous = Some(ch);
    }
    count
}

/// 判断 `*` 是否处于节点起始位置：文本开头、空白之后或流式集合起始符之后。
///
/// 普通标量内部的 `*`（如 `a*b`、URL 路径）不计入别名；`:` 之后计入以覆盖紧凑流式
/// 映射写法，可能对 `b:*c` 之类的普通标量多计（保守方向，偏安全）。
///
/// 形参 `previous`：当前字符之前的字符，文本开头为 `None`。
fn at_node_start(previous: Option<char>) -> bool {
    match previous {
        None => true,
        Some(prev) => prev.is_whitespace() || matches!(prev, '[' | '{' | ',' | ':'),
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_ALIASES, MAX_CODE_POINTS, count_alias_tokens, decode_yaml};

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
    fn should_count_alias_tokens_outside_quotes_and_comments() {
        assert_eq!(count_alias_tokens("a*b", MAX_ALIASES), 0);
        assert_eq!(count_alias_tokens("\"*a\"", MAX_ALIASES), 0);
        assert_eq!(count_alias_tokens("'*a''*b'", MAX_ALIASES), 0);
        assert_eq!(count_alias_tokens("# *a\nk: v\n", MAX_ALIASES), 0);
        assert_eq!(count_alias_tokens("k: *a\n", MAX_ALIASES), 1);
        assert_eq!(count_alias_tokens("[*a, *b]", MAX_ALIASES), 2);
        assert_eq!(count_alias_tokens("- *a\n- \"x\"\n- *b\n", MAX_ALIASES), 2);
    }

    #[test]
    fn should_reject_alias_bombs_and_oversized_text_before_parsing() {
        // 嵌套锚点 + 51 个别名：超过 SnakeYAML 默认 maxAliasesForCollections=50，
        // 必须在 serde_yaml 展开别名之前快速拒绝。
        let bomb = format!(
            "base: &a0 [x, x]\nlevel1: &a1 [{}]\n",
            "*a0, ".repeat(MAX_ALIASES) + "*a0"
        );
        assert!(decode_yaml(&bomb).is_none());

        // 恰在预算内（50 个别名）仍可解析：未知字段被忽略，别名正常展开。
        let allowed = format!(
            "base: &a0 item\naliasList: [{}]\n",
            "*a0, ".repeat(MAX_ALIASES - 1) + "*a0"
        );
        assert!(decode_yaml(&allowed).is_some());

        // 超过码点上限的文本在解析前被拒绝（无需构造合法 YAML）。
        let oversized = format!("charSet: {}", "a".repeat(MAX_CODE_POINTS));
        assert!(decode_yaml(&oversized).is_none());
    }

    #[test]
    fn should_allow_star_characters_inside_quoted_and_plain_scalars() {
        let panel = decode_yaml(
            "charSet: \"GB*18030\"\n\
             bgColor: 'x * y'\n\
             modelList:\n\
             - {classify: text, codeText: a*b, title: '*not-an-alias'}\n\
             # *comment-token 不是别名\n",
        )
        .expect("引号与普通标量中的 * 不应被当作别名");
        assert_eq!(panel.char_set.as_deref(), Some("GB*18030"));
        assert_eq!(panel.bg_color.as_deref(), Some("x * y"));
        let models = panel.model_list.as_ref().expect("应含 modelList");
        assert_eq!(models[0].code_text.as_deref(), Some("a*b"));
        assert_eq!(models[0].title.as_deref(), Some("*not-an-alias"));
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
