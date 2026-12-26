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
//! 默认值预检码点上限与别名记号预算（近似扫描，差异登记于 P-80）。该预检只是尽力而为的
//! DoS 缓解，不是安全保证：块标量等内容未精确建模可能漏计，普通/块标量中的 `*` 也可能
//! 被多计而误拒合法模板；P3c 入口复用公开的 [`MAX_ALIASES`]/[`count_alias_tokens`] 并
//! 另行限制模板大小。

use serde_yaml::Value as YamlValue;
use tracing::warn;

use crate::print::model::PrintPanel;

/// SnakeYAML `LoaderOptions.codePointLimit` 的默认码点上限。
const MAX_CODE_POINTS: usize = 3_145_728;

/// SnakeYAML `LoaderOptions.maxAliasesForCollections` 的默认别名上限。
pub const MAX_ALIASES: usize = 50;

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
    /// 行注释内部，直到 YAML 行终止符（LF/CR/NEL/U+2028/U+2029）。
    Comment,
}

/// 判断字符是否为 YAML 行终止符：LF、CR、NEL（U+0085）、LS（U+2028）、PS（U+2029）。
///
/// 形参 `ch`：待判断字符。
fn is_yaml_line_break(ch: char) -> bool {
    matches!(ch, '\n' | '\r' | '\u{0085}' | '\u{2028}' | '\u{2029}')
}

/// 判断字符是否为 YAML 分隔空白（空格、制表符或行终止符）。
///
/// 仅用于判定指示符分隔与空白边界；NBSP 等非 YAML 空白字符按普通标量字符处理。
///
/// 形参 `ch`：待判断字符。
fn is_yaml_space(ch: char) -> bool {
    ch == ' ' || ch == '\t' || is_yaml_line_break(ch)
}

/// 判断指示符之后是否为合法分隔（输入结束或 YAML 空白）。
///
/// 形参 `next`：前瞻到的下一字符，输入结束为 `None`。
fn is_indicator_separator(next: Option<char>) -> bool {
    next.is_none_or(is_yaml_space)
}

/// 估算别名记号（`*name`）数量；超过 `limit` 时提前返回。
///
/// SnakeYAML 在解析阶段按别名事件计数并拒绝超限文档，而 `serde_yaml` 在反序列化时展开
/// 别名、无数量限制，小型别名炸弹即可放大内存。扫描器仅在其确认的节点起始位置开启
/// 单/双引号标量并排除行注释，普通标量内部的引号按普通字符处理，避免括号/撇号吞掉后续
/// 别名计数；行注释在 LF/CR/NEL/U+2028/U+2029 处结束。
///
/// 该预检只是尽力而为的 DoS 缓解，不是安全保证：块标量内容、多行普通标量续行、紧凑流式
/// 写法（如 `{"a":"*b"}`）与锚点/标签后的引号未精确建模，可能漏计；块标量/普通标量中的
/// `*` 也可能被多计而误拒合法模板。P3c 入口必须另行限制模板大小与别名数量（P-80）。
///
/// 形参 `text`：UTF-8 YAML 文本；
/// 形参 `limit`：别名预算，计数超过该值即提前返回。
pub fn count_alias_tokens(text: &str, limit: usize) -> usize {
    let mut state = AliasScanState::Plain;
    let mut escaped = false;
    let mut previous: Option<char> = None;
    // 仅当处于节点起始位置时才允许开启引号标量；普通标量内的引号不改变状态。
    let mut node_start = true;
    // 当前行到目前为止仅含缩进空白，用于识别行首 `- `/`? ` 节点指示符。
    let mut line_start = true;
    // 流式集合嵌套深度：仅在流式上下文内 `,`/`[`/`{` 才引导新节点。
    let mut flow_depth = 0usize;
    let mut count = 0usize;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match state {
            AliasScanState::Plain => {
                if is_yaml_line_break(ch) {
                    node_start = true;
                    line_start = true;
                } else if ch == ' ' || ch == '\t' {
                    // 空白保持节点起始与行首缩进状态。
                } else if ch == '\'' && node_start {
                    state = AliasScanState::SingleQuoted;
                    node_start = false;
                    line_start = false;
                } else if ch == '"' && node_start {
                    state = AliasScanState::DoubleQuoted;
                    escaped = false;
                    node_start = false;
                    line_start = false;
                } else if ch == '#' && previous.is_none_or(is_yaml_space) {
                    state = AliasScanState::Comment;
                    node_start = false;
                    line_start = false;
                } else if ch == '*' && at_node_start(previous) {
                    count += 1;
                    if count > limit {
                        return count;
                    }
                    node_start = false;
                    line_start = false;
                } else if matches!(ch, '[' | '{') && (node_start || flow_depth > 0) {
                    flow_depth += 1;
                    node_start = true;
                    line_start = false;
                } else if flow_depth > 0 && matches!(ch, ']' | '}') {
                    flow_depth -= 1;
                    node_start = false;
                    line_start = false;
                } else if flow_depth > 0 && ch == ',' {
                    node_start = true;
                    line_start = false;
                } else if (ch == ':' || (line_start && matches!(ch, '-' | '?')))
                    && is_indicator_separator(chars.peek().copied())
                {
                    // `:` 映射值指示符与行首 `- `/`? ` 指示符之后是节点起点。
                    node_start = true;
                    line_start = false;
                } else {
                    node_start = false;
                    line_start = false;
                }
            }
            AliasScanState::SingleQuoted => {
                if ch == '\'' {
                    // `''` 是标量内的转义单引号，仍处于单引号状态。
                    if chars.peek() == Some(&'\'') {
                        let _ = chars.next();
                    } else {
                        state = AliasScanState::Plain;
                        node_start = false;
                        line_start = false;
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
                    node_start = false;
                    line_start = false;
                }
            }
            AliasScanState::Comment => {
                if is_yaml_line_break(ch) {
                    state = AliasScanState::Plain;
                    node_start = true;
                    line_start = true;
                }
            }
        }
        previous = Some(ch);
    }
    count
}

/// 判断 `*` 是否处于节点起始位置：文本开头、YAML 空白之后或流式/映射指示符之后。
///
/// 普通标量内部的 `*`（如 `a*b`、URL 路径）不计入别名；`:` 或 `,` 之后计入以覆盖紧凑
/// 流式映射/序列写法，可能对 `b:*c` 之类的普通标量多计（仅影响预检精度）。
///
/// 形参 `previous`：当前字符之前的字符，文本开头为 `None`。
fn at_node_start(previous: Option<char>) -> bool {
    match previous {
        None => true,
        Some(prev) => is_yaml_space(prev) || matches!(prev, '[' | '{' | ',' | ':'),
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
        // 普通标量内的引号按普通字符处理，不得开启引号状态吞掉后续别名。
        assert_eq!(count_alias_tokens("t: it's nice\nk: *a\n", MAX_ALIASES), 1);
        assert_eq!(count_alias_tokens("t: a\"b\nk: *a\n", MAX_ALIASES), 1);
        assert_eq!(count_alias_tokens("t: a[b] 'c\nk: *a\n", MAX_ALIASES), 1);
        // 流式上下文中的逗号后仍可开启引号标量。
        assert_eq!(count_alias_tokens("[\"*a\", '*b', *c]", MAX_ALIASES), 1);
        // 行注释在 CR、NEL、LS、PS 处同样结束。
        for separator in ["\r", "\u{0085}", "\u{2028}", "\u{2029}"] {
            assert_eq!(
                count_alias_tokens(&format!("# comment{separator}k: *a\n"), MAX_ALIASES),
                1,
                "注释终止符 {separator:?}"
            );
        }
    }

    #[test]
    fn should_reject_quote_and_comment_precheck_bypasses() {
        // 普通标量内的撇号若被误当作标量起始，会吞掉后续全部别名计数。
        let apostrophe = format!(
            "t: it's nice\nbase: &a x\nl: [{}]\n",
            "*a, ".repeat(MAX_ALIASES) + "*a"
        );
        assert_eq!(
            count_alias_tokens(&apostrophe, MAX_ALIASES),
            MAX_ALIASES + 1
        );
        assert!(decode_yaml(&apostrophe).is_none());

        // 行注释只在 CR 处结束；CR 之后的 51 个别名必须计入并拒绝。
        let cr_comment = format!(
            "base: &a x\n# comment\rl: [{}]\n",
            "*a, ".repeat(MAX_ALIASES) + "*a"
        );
        assert_eq!(
            count_alias_tokens(&cr_comment, MAX_ALIASES),
            MAX_ALIASES + 1
        );
        assert!(decode_yaml(&cr_comment).is_none());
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
