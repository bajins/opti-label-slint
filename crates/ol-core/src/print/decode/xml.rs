//! XML 模板解码器：对齐源 `print.common.printtpl.DecodeXMLDoc`。
//!
//! 核心逻辑：
//! - 根属性表 → [`PrintPanel`] 页面配置（空值跳过、未知属性忽略、数值容错解析）；
//! - `<pager>` → [`PrintAttribute`]（缺省份数/行列数为 1、纸张宽高 1.0、方向 `"p"`）；
//! - `<parameter>` → [`ModelParameter`]（系统分组 `db_`/`fx_`/`vn_`/`sys_`/`tb_` 只设图标；
//!   自定义参数读 `fx`/`layer` 逗号列表与 `vn_` 父级的自增序列配置）；
//! - 其余带属性的子节点 → [`PrintModel`]（`classify`=节点名、几何与码宽高 px→mm、
//!   `border`/`codeText` 子元素的文本与属性）。
//!
//! 设计意图：把源实现的隐式约定逐项显式化——无属性节点不进入组件列表、空属性跳过、
//! 数值解析失败取源默认值、未知节点/属性静默忽略；模型层只输出解码结果，不做
//! `rect`/`roundedRect` 之类的组件迁移。安全上 roxmltree 以 `allow_dtd = false` 解析，
//! DOCTYPE/DTD/外部实体一律拒绝，解析过程不访问文件或网络。

use roxmltree::Document;
use roxmltree::Node;
use roxmltree::ParsingOptions;
use tracing::warn;

use crate::javacompat::str::java_trim;
use crate::print::model::ModelParameter;
use crate::print::model::PrintAttribute;
use crate::print::model::PrintModel;
use crate::print::model::PrintPanel;

/// 系统内置参数分组 ID：只设置图标，不读取值/公式/层级等自定义属性。
const SYSTEM_PARAMETER_IDS: [&str; 5] = ["db_", "fx_", "vn_", "sys_", "tb_"];

/// 解码 XML 模板文本。
///
/// 语义对齐源 `DecodeXMLDoc.decodeXMLDoc(InputStream)`：解析失败返回 `None`（源返回 null）。
/// 空文本、仅 XML 声明无根元素、非 XML 文本、带 DOCTYPE/DTD 的输入同样返回 `None` 并记录告警。
/// 根元素名称不做校验（源实现取任意根元素）。
///
/// 形参 `text`：UTF-8 XML 模板文本。
pub fn decode_xml(text: &str) -> Option<PrintPanel> {
    if text.trim().is_empty() {
        warn!("XML 模板为空，无法解析");
        return None;
    }
    // allow_dtd=false：DOCTYPE/DTD 直接报错（含空 DTD）；未提供 entity_resolver，
    // 因此不存在外部实体解析路径，也不会读取文件或网络。
    let options = ParsingOptions {
        allow_dtd: false,
        ..ParsingOptions::default()
    };
    let document = match Document::parse_with_options(text, options) {
        Ok(document) => document,
        Err(error) => {
            warn!("解析 XML 模板失败: {error}");
            return None;
        }
    };
    // 解析成功的文档必有元素根节点；防御性兜底，避免依赖 roxmltree 的 panic 接口。
    let Some(root) = document.root().children().find(|child| child.is_element()) else {
        warn!("XML 模板缺少根元素");
        return None;
    };
    Some(decode_panel(root))
}

/// 解码 XML 模板字节。
///
/// 对齐 Java `new String(bytes, UTF_8)`：非法 UTF-8 字节按 U+FFFD 替换后继续解析，
/// 不因编码错误直接返回 None；XML 声明中的非 UTF-8 编码不受支持（输入已按 UTF-8 解码）。
///
/// 形参 `bytes`：模板原始字节。
pub fn decode_xml_bytes(bytes: &[u8]) -> Option<PrintPanel> {
    decode_xml(&String::from_utf8_lossy(bytes))
}

/// 构建面板对象树：先应用根属性（`paperScale` 参与后续几何换算），再按子节点名分发。
///
/// 形参 `root`：XML 根元素节点。
fn decode_panel(root: Node<'_, '_>) -> PrintPanel {
    let mut panel = PrintPanel::default();
    apply_root_attributes(root, &mut panel);
    let mut models = Vec::new();
    let mut parameters = Vec::new();
    let mut print_attribute = PrintAttribute::default();
    for child in root.children().filter(|node| node.is_element()) {
        match child.tag_name().name() {
            "pager" => apply_pager(child, &mut print_attribute),
            "parameter" => parameters.push(decode_parameter(child)),
            // 非 pager/parameter 的节点一律按组件处理；无属性节点在内部跳过。
            _ => {
                if let Some(model) = decode_model(child, panel.paper_scale) {
                    models.push(model);
                }
            }
        }
    }
    // 源实现始终设置这三个字段：无 pager 节点时 printAttribute 为全空对象，
    // 列表为空时序列化为 []（而非 null）。
    panel.print_attribute = Some(print_attribute);
    panel.model_list = Some(models);
    panel.model_parameter_list = Some(parameters);
    panel
}

/// 应用根节点属性表：空值属性跳过、未知属性忽略，数值类属性走容错解析。
///
/// 形参 `root`：XML 根元素节点；
/// 形参 `panel`：待填充的面板。
fn apply_root_attributes(root: Node<'_, '_>, panel: &mut PrintPanel) {
    for attribute in root.attributes() {
        let value = attribute.value();
        // 空值属性不设置，保持源 if-continue 链语义。
        if value.is_empty() {
            continue;
        }
        match attribute.name() {
            "charSet" => panel.char_set = Some(value.to_owned()),
            "tableHeadFix" => panel.table_head_fix = safe_parse_int(Some(value), 0),
            // 源属性名拼写为 tablenotprintH（沿用源拼写）。
            "tablenotprintH" => {
                panel.table_not_print_height = Some(safe_parse_int(Some(value), 0));
            }
            "firstPageTableHeadHidden" => {
                panel.first_page_table_head_hidden = safe_parse_int(Some(value), 0);
            }
            "bgColor" => panel.bg_color = Some(value.to_owned()),
            "bgImage" => panel.bg_image = Some(value.to_owned()),
            "gradeShow" => panel.grid_show = safe_parse_int(Some(value), 0),
            "gradeSize" => panel.grid_size = safe_parse_int(Some(value), 0),
            "pagerWidth" => panel.paper_width = safe_parse_float(Some(value), 0.0),
            "pagerHeight" => panel.paper_height = safe_parse_float(Some(value), 0.0),
            "pagerScale" => panel.paper_scale = safe_parse_int(Some(value), 0),
            "datasourceId" => panel.datasource_id = Some(value.to_owned()),
            "datasourceName" => panel.datasource_name = Some(value.to_owned()),
            "tableId" => panel.table_id = Some(value.to_owned()),
            _ => {}
        }
    }
}

/// 解析 `<pager>` 节点为打印属性。
///
/// 形参 `node`：`<pager>` 元素；
/// 形参 `print_attribute`：待填充的打印属性。
fn apply_pager(node: Node<'_, '_>, print_attribute: &mut PrintAttribute) {
    print_attribute.print_copy_num = Some(get_integer_num(node, "printCopyNum", 1));
    print_attribute.print_paper_width = Some(get_float_num(node, "printPagerWidth"));
    print_attribute.print_paper_height = Some(get_float_num(node, "printPagerHeight"));
    print_attribute.print_left_margin = Some(get_integer_num(node, "printLeftMargin", 0));
    print_attribute.print_right_margin = Some(get_integer_num(node, "printRightMargin", 0));
    print_attribute.print_top_margin = Some(get_integer_num(node, "printTopMargin", 0));
    print_attribute.print_bottom_margin = Some(get_integer_num(node, "printBottomMargin", 0));
    print_attribute.print_paper_col_num = Some(get_integer_num(node, "printPagerColNum", 1));
    print_attribute.print_paper_row_num = Some(get_integer_num(node, "printPagerRowNum", 1));
    print_attribute.print_paper_col_margin = Some(get_integer_num(node, "printPagerColMargin", 0));
    print_attribute.print_paper_row_margin = Some(get_integer_num(node, "printPagerRowMargin", 0));
    // 打印方向缺省或空串归一为纵向 "p"。
    print_attribute.print_orientation = Some(match attr(node, "printOrientation") {
        Some(value) if !value.is_empty() => value.to_owned(),
        _ => "p".to_owned(),
    });
}

/// 解析 `<parameter>` 节点为模板参数。
///
/// 系统分组节点（ID 恰为 `db_`/`fx_`/`vn_`/`sys_`/`tb_`）只设置 id/text/icon；
/// 自定义参数读取值、父级、预值、`fx`/`layer` 逗号列表，父级为 `vn_` 且 `autoAdd="Y"`
/// 时额外读取自增序列配置（`addNumber`/`resetDate`/`resetVaue`（源拼写）/`autoReset`）。
///
/// 形参 `node`：`<parameter>` 元素。
fn decode_parameter(node: Node<'_, '_>) -> ModelParameter {
    let id = attr(node, "id");
    let mut parameter = ModelParameter {
        id: id.map(str::to_owned),
        text: attr(node, "text").map(str::to_owned),
        icon: attr(node, "icon").map(str::to_owned),
        ..ModelParameter::default()
    };
    if id.is_some_and(|id| SYSTEM_PARAMETER_IDS.contains(&id)) {
        return parameter;
    }
    parameter.value = attr(node, "value").map(str::to_owned);
    parameter.parent_id = attr(node, "parentId").map(str::to_owned);
    // 预值缺省为 ""（源对 null 显式替换为空串），与普通可空字段区分。
    parameter.pre_value = Some(attr(node, "preValue").unwrap_or("").to_owned());
    parameter.fx = Some(split_list(attr(node, "fx")));
    parameter.layer = Some(split_list(attr(node, "layer")));
    if parameter.parent_id.as_deref() == Some("vn_") {
        parameter.auto_add = attr(node, "autoAdd").map(str::to_owned);
        if parameter.auto_add.as_deref() == Some("Y") {
            parameter.add_number = get_integer_num(node, "addNumber", 0);
            parameter.reset_date = get_integer_num(node, "resetDate", 0);
            // 源读取的属性名拼写为 resetVaue，为保持兼容沿用该拼写。
            parameter.reset_value = get_integer_num(node, "resetVaue", 0);
            parameter.auto_reset = attr(node, "autoReset").map(str::to_owned);
        }
    }
    parameter.time_format = attr(node, "timeFormat").map(str::to_owned);
    parameter
}

/// 解析组件节点为打印模型；无属性节点返回 `None`（源实现跳过、不加入列表）。
///
/// 形参 `node`：组件元素（非 `pager`/`parameter` 的根子节点）；
/// 形参 `paper_scale`：根属性读取的纸张缩放倍数（0 视为 1）。
fn decode_model(node: Node<'_, '_>, paper_scale: i32) -> Option<PrintModel> {
    let classify = node.tag_name().name();
    let mut model = PrintModel {
        classify: Some(classify.to_owned()),
        ..PrintModel::default()
    };
    // 无属性的节点直接跳过（源 `attributes().isEmpty()` 早退）：无首个属性即返回 None。
    node.attributes().next()?;
    if (classify == "barcode" || classify == "staticBarcode")
        && let Some(value) = attr(node, "barCodeFontPaddingType").filter(|value| !value.is_empty())
    {
        model.bar_code_font_padding_type = safe_parse_int(Some(value), 0);
    }
    let table_text_first_show = attr(node, "tableTextFirstShow").unwrap_or("0");
    let is_fix = attr(node, "isFix").unwrap_or("1");
    model.table_text_first_show = Some(safe_parse_int(Some(table_text_first_show), 0));
    model.is_fix = safe_parse_int(Some(is_fix), 1);
    model.z_index = safe_parse_int(attr(node, "zindex"), 0);
    let scale = if paper_scale == 0 { 1 } else { paper_scale };
    model.width = px_to_mm(safe_parse_int(attr(node, "width"), 0), scale);
    model.height = px_to_mm(safe_parse_int(attr(node, "height"), 0), scale);
    model.top = px_to_mm(safe_parse_int(attr(node, "top"), 0), scale);
    model.left = px_to_mm(safe_parse_int(attr(node, "left"), 0), scale);
    // 空串背景视为未设置；属性缺省同样保持 null。
    if let Some(background) = attr(node, "background").filter(|value| !value.is_empty()) {
        model.background = Some(background.to_owned());
    }
    model.title = element_text(node, "title");
    // border 子元素文本恰为 "false" 时关闭边框；否则开启并读取边框属性（子元素可缺失）。
    match element_text(node, "border").as_deref() {
        Some("false") => model.border = false,
        _ => {
            model.border = true;
            if let Some(border) = child_element(node, "border") {
                model.border_color = attr(border, "borderColor").map(str::to_owned);
                model.border_width = safe_parse_int(attr(border, "borderWidth"), 0);
                model.border_line_solid = attr(border, "borderLineSolid") == Some("true");
            }
        }
    }
    // 非 panel 组件读取 inTable、codeText 子元素文本与属性（panel 不读 codeText）。
    if classify != "panel" {
        model.in_table = attr(node, "inTable") == Some("true");
        model.code_text = element_text(node, "codeText");
        if let Some(code_text) = child_element(node, "codeText") {
            for attribute in code_text.attributes() {
                set_value_in_model(&mut model, attribute.name(), attribute.value());
            }
        }
    }
    // 码宽高与组件几何同为 px 语义，codeText 属性读取后再统一归一化；0 透传（引擎回退组件宽高）。
    model.code_width = px_to_mm(model.code_width, scale);
    model.code_height = px_to_mm(model.code_height, scale);
    Some(model)
}

/// 把 codeText 元素属性写入模型：空串或字面量 `"null"` 视为未设置。
///
/// 形参 `model`：待写入的组件模型；
/// 形参 `name`：属性名（仅白名单内的名称生效，其余忽略）；
/// 形参 `value`：属性值。
fn set_value_in_model(model: &mut PrintModel, name: &str, value: &str) {
    if value.is_empty() || value == "null" {
        return;
    }
    match name {
        "preValue" => model.pre_value = Some(value.to_owned()),
        "fontFamily" => model.font_family = Some(value.to_owned()),
        "fontSize" => model.font_size = safe_parse_float(Some(value), 0.0),
        "fontAlign" => model.font_align = Some(value.to_owned()),
        "fontVAlign" => model.font_v_align = Some(value.to_owned()),
        "fontColor" => model.font_color = Some(value.to_owned()),
        "fontUnderline" => model.font_underline = value == "true",
        "fontBold" => model.font_bold = value == "true",
        "fontItalic" => model.font_italic = value == "true",
        "codeFormat" => model.code_format = Some(value.to_owned()),
        "codeHeight" => model.code_height = safe_parse_int(Some(value), 0),
        "codeWidth" => model.code_width = safe_parse_int(Some(value), 0),
        "rotate" => model.rotate = safe_parse_int(Some(value), 0),
        "qrErrorLevel" => model.qr_error_level = Some(value.to_owned()),
        "codeTextSize" => model.code_text_size = safe_parse_int(Some(value), 0),
        "needPrint" => model.need_print = Some(value.to_owned()),
        "qrCodeTextFont" => model.qr_code_text_font = Some(value.to_owned()),
        _ => {}
    }
}

/// 像素几何归一化为毫米。
///
/// 对齐源 `DecodeXMLDoc.pxToMm`：`Math.round(px * 2540.0 / 7200.0 / scale)`，全程 double
/// 运算（不使用 f32），`paper_scale` 为 0 时按 1。`Math.round` 语义为 floor(x+0.5)
///（负数半值向正无穷，与 Rust `f64::round` 的远离零不同），结果按 Java `(int) long`
/// 窄化（取低 32 位）；Rust `as i32` 为饱和转换，仅在绝对值超出 i32 范围时与 Java
/// 回绕不同（模板几何不可达该量级）。
///
/// 形参 `px`：XML 像素值（mm×2.8346×纸张缩放倍数，72dpi 基准）；
/// 形参 `paper_scale`：纸张缩放倍数，0 视为 1。
pub fn px_to_mm(px: i32, paper_scale: i32) -> i32 {
    let scale = if paper_scale == 0 { 1 } else { paper_scale };
    let millimeters = f64::from(px) * 2540.0 / 7200.0 / f64::from(scale);
    java_round_double(millimeters) as i32
}

/// 对齐 Java `Math.round(double)`：`floor(value + 0.5)`，半值向正无穷。
///
/// NaN → 0；±Infinity 与超出 i64 范围的值由 Rust 饱和转换得到 i64 边界（与 Java
/// `Math.round` 的饱和语义一致）。
///
/// 形参 `value`：待取整的双精度值。
fn java_round_double(value: f64) -> i64 {
    if value.is_nan() {
        return 0;
    }
    (value + 0.5).floor() as i64
}

/// 读取元素属性值（源 `attributeValue` 缺省返回 null，此处映射 `None`）。
///
/// 形参 `node`：待读取的元素；
/// 形参 `name`：属性本地名。
fn attr<'a>(node: Node<'a, '_>, name: &str) -> Option<&'a str> {
    node.attribute(name)
}

/// 查找首个同名的子元素（源 dom4j `element(name)` 语义）。
///
/// 形参 `node`：父元素；
/// 形参 `name`：子元素本地名。
fn child_element<'a, 'input>(node: Node<'a, 'input>, name: &str) -> Option<Node<'a, 'input>> {
    node.children()
        .find(|child| child.is_element() && child.tag_name().name() == name)
}

/// 读取子元素的文本（源 dom4j `elementText(name)` 语义）。
///
/// 子元素缺失返回 `None`；存在但无文本返回 `Some("")`。文本为直接文本子节点的拼接
///（roxmltree 已把 CDATA 转为文本节点），与 dom4j `Element.getText()` 一致，不进入子元素。
///
/// 形参 `node`：父元素；
/// 形参 `name`：子元素本地名。
fn element_text(node: Node<'_, '_>, name: &str) -> Option<String> {
    let element = child_element(node, name)?;
    let mut text = String::new();
    for child in element.children() {
        if child.is_text()
            && let Some(part) = child.text()
        {
            text.push_str(part);
        }
    }
    Some(text)
}

/// 读取整数属性（源 `getIntegerNum`：空或格式非法时取默认值）。
///
/// 形参 `node`：待读取的元素；
/// 形参 `name`：属性本地名；
/// 形参 `default`：缺省或解析失败时的返回值。
fn get_integer_num(node: Node<'_, '_>, name: &str, default: i32) -> i32 {
    safe_parse_int(attr(node, name), default)
}

/// 读取浮点属性（源 `getFloatNum`：缺省或解析失败时为 1.0）。
///
/// 形参 `node`：待读取的元素；
/// 形参 `name`：属性本地名。
fn get_float_num(node: Node<'_, '_>, name: &str) -> f32 {
    safe_parse_float(attr(node, name), 1.0)
}

/// 容错解析整数：`None`/空串/非法格式返回默认值（源 `safeParseInt`）。
///
/// 形参 `value`：属性原始值；
/// 形参 `default`：缺省或解析失败时的返回值。
fn safe_parse_int(value: Option<&str>, default: i32) -> i32 {
    let Some(text) = value.filter(|text| !text.is_empty()) else {
        return default;
    };
    match text.parse::<i32>() {
        Ok(parsed) => parsed,
        Err(_) => {
            warn!("解析整数失败, 使用默认值{default}, 原始值:{text}");
            default
        }
    }
}

/// 容错解析浮点数：`None`/空串/非法格式返回默认值（源 `safeParseFloat`）。
///
/// 对齐 Java `Float.parseFloat`：忽略首尾 ASCII 空白后再解析；不接受十六进制浮点与
/// `f`/`d` 后缀（模板不产生此类取值）。
///
/// 形参 `value`：属性原始值；
/// 形参 `default`：缺省或解析失败时的返回值。
fn safe_parse_float(value: Option<&str>, default: f32) -> f32 {
    let Some(text) = value.filter(|text| !text.is_empty()) else {
        return default;
    };
    match java_trim(text).parse::<f32>() {
        Ok(parsed) => parsed,
        Err(_) => {
            warn!("解析浮点数失败, 使用默认值{default}, 原始值:{text}");
            default
        }
    }
}

/// 解析 `fx`/`layer` 属性为列表：缺省或空串为空列表，否则按逗号切分。
///
/// 形参 `value`：属性原始值。
fn split_list(value: Option<&str>) -> Vec<String> {
    match value {
        Some(text) if !text.is_empty() => java_split_comma(text),
        _ => Vec::new(),
    }
}

/// 按逗号切分并丢弃尾随空串（对齐 Java `String.split(",")` 的 limit=0 语义）。
///
/// 中间空串保留（`"a,,b"` → `["a", "", "b"]`），全空输入（如 `","`）得到空列表。
///
/// 形参 `text`：非空的原始列表文本。
fn java_split_comma(text: &str) -> Vec<String> {
    let mut parts: Vec<String> = text.split(',').map(str::to_owned).collect();
    while parts.last().is_some_and(|part| part.is_empty()) {
        parts.pop();
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::{
        decode_xml, java_round_double, java_split_comma, px_to_mm, safe_parse_float,
        safe_parse_int, split_list,
    };

    #[test]
    fn should_split_comma_list_like_java_string_split() {
        assert_eq!(java_split_comma("a,b"), vec!["a", "b"]);
        // 尾随空串丢弃，中间空串保留（Java split limit=0 语义）。
        assert_eq!(java_split_comma("a,"), vec!["a"]);
        assert!(java_split_comma(",").is_empty());
        assert_eq!(java_split_comma(",a"), vec!["", "a"]);
        assert_eq!(java_split_comma("a,,b"), vec!["a", "", "b"]);
        // 缺省与空串均为空列表。
        assert!(split_list(None).is_empty());
        assert!(split_list(Some("")).is_empty());
        assert_eq!(split_list(Some("x,y")), vec!["x", "y"]);
    }

    #[test]
    fn should_parse_numbers_with_source_defaults() {
        assert_eq!(safe_parse_int(None, 5), 5);
        assert_eq!(safe_parse_int(Some(""), 5), 5);
        assert_eq!(safe_parse_int(Some("12"), 0), 12);
        assert_eq!(safe_parse_int(Some("-4"), 0), -4);
        assert_eq!(safe_parse_int(Some("+3"), 0), 3);
        assert_eq!(safe_parse_int(Some("bad"), 7), 7);
        // 整数不做空白裁剪（Java Integer.parseInt 不接受空白）。
        assert_eq!(safe_parse_int(Some(" 3"), 7), 7);

        assert_eq!(safe_parse_float(None, 1.0), 1.0);
        assert_eq!(safe_parse_float(Some(""), 1.0), 1.0);
        assert_eq!(safe_parse_float(Some("12.5"), 0.0), 12.5);
        assert_eq!(safe_parse_float(Some("bad"), 0.0), 0.0);
        // 浮点解析忽略首尾 ASCII 空白（Java Float.parseFloat 语义）。
        assert_eq!(safe_parse_float(Some(" 2.5 "), 0.0), 2.5);
    }

    #[test]
    fn should_round_double_like_java_math_round() {
        assert_eq!(java_round_double(f64::NAN), 0);
        assert_eq!(java_round_double(f64::INFINITY), i64::MAX);
        assert_eq!(java_round_double(f64::NEG_INFINITY), i64::MIN);
        assert_eq!(java_round_double(2.5), 3);
        assert_eq!(java_round_double(-0.5), 0);
        assert_eq!(java_round_double(-63.5), -63);
        assert_eq!(java_round_double(-0.500_000_1), -1);
        assert_eq!(java_round_double(63.5), 64);
        // 与 Rust f64::round 的差异点：负数半值向正无穷而非远离零。
        assert_ne!(java_round_double(-63.5), (-63.5f64).round() as i64);
    }

    #[test]
    fn should_normalize_negative_px_with_java_rounding() {
        assert_eq!(px_to_mm(-180, 1), -63);
        assert_eq!(px_to_mm(-180, 0), -63);
        assert_eq!(px_to_mm(-1, 1), 0);
    }

    #[test]
    fn should_concatenate_direct_text_and_cdata_nodes() {
        let xml = r#"<model>
  <text width="100">
    <title>标题</title>
    <codeText>a<![CDATA[<b>]]>c</codeText>
  </text>
</model>"#;
        let panel = decode_xml(xml).expect("CDATA 模板应可解码");
        let models = panel.model_list.as_ref().expect("应含 modelList");
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].code_text.as_deref(), Some("a<b>c"));
        assert_eq!(models[0].title.as_deref(), Some("标题"));
    }
}
