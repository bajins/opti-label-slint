//! 设计器属性模型：属性项全集、三态派生与批量写回。
//!
//! 核心逻辑：对齐源 `PropertyItems`/`DesignerPropertyPane`——按选中状态派生属性组：
//! 无组件选中（含纸张态）显示面板组（宽/高/背景色/网格/字符集/缩放）与打印组
//! （PrintAttribute 全部字段）；单选显示该组件的 classify 属性集；多选只显示批量组
//! （对齐/等宽/等高/批量删除动作入口 + 可打印/固定控件合并值写入全部选中组件）。
//!
//! 属性项分类、标签、选项、顺序与消费说明逐字对齐源；`text` 内容遵守 5 字符前缀契约
//! （显示剥除 `<div>`/`</div>`、写回补齐，codeText 为空时回退标题），`table` 的表头高度
//! 读写 `preValue`、表头重复/首页隐藏/底部不打印高度读写面板级字段，`checkbox`/`richtext`
//! 的结构化扩展属性写 `extProps`，报表类 classify 只暴露扩展属性整袋 JSON。
//!
//! 设计意图：属性层是纯函数——`items_for` 只读文档并返回可渲染的属性组快照，
//! `apply_property` 先完成值解析/选项校验再写回（失败保持原值并返回中文业务错误供 UI toast）；
//! 文档写回由调用方包进一次设计器编辑事务（`DesignerContext::apply_property` 已提供），
//! 保证一次属性提交只产生一个撤销项。

use std::collections::BTreeMap;

use ol_core::error::{AppError, BusinessCode};
use ol_core::javacompat::str::{java_is_blank, java_trim};
use ol_core::print::model::{PanelField, PrintAttribute, PrintModel, PrintPanel};
use serde_json::value::RawValue;

use super::commands::AlignAction;
use super::context::DesignerSelection;
use super::model::DesignerDoc;
use super::toolbox::{TEXT_CONTENT_PREFIX, TEXT_CONTENT_SUFFIX, wrap_text_content};

/// 一维条码码制全集（四库路由 27 种，顺序对齐源码制枚举）。
pub const BARCODE_FORMATS: [&str; 27] = [
    "CODE_128",
    "EAN_13",
    "EAN_8",
    "UPC_A",
    "UPC_E",
    "CODE_39",
    "CODE_93",
    "ITF",
    "CODABAR",
    "CODE_11",
    "MSI/Plessey",
    "Standard 2 of 5",
    "CODE_39 Extended",
    "CODE_93 Extended",
    "POSTNET",
    "Royal Mail Customer Barcode",
    "USPS Intelligent Mail",
    "CODE_128A",
    "CODE_128B",
    "CODE_128C",
    "UCC_128",
    "GS1_128",
    "BOOKLAND",
    "PDF_417",
    "QR_CODE",
    "DATA_MATRIX",
    "AZTEC",
];

/// 一维条码码制的中文显示名（与 [`BARCODE_FORMATS`] 同序）。
const BARCODE_FORMAT_LABELS: [&str; 27] = [
    "Code 128（通用一维）",
    "EAN-13",
    "EAN-8",
    "UPC-A",
    "UPC-E",
    "Code 39",
    "Code 93",
    "ITF 交叉二五码",
    "Codabar",
    "Code 11",
    "MSI/Plessey",
    "标准 2 of 5",
    "Code 39 扩展",
    "Code 93 扩展",
    "POSTNET（邮政）",
    "Royal Mail（英国邮政）",
    "USPS Intelligent Mail（美国邮政）",
    "Code 128A",
    "Code 128B",
    "Code 128C",
    "UCC/EAN-128",
    "GS1-128",
    "Bookland（ISBN）",
    "PDF417（二维）",
    "QR Code（二维码）",
    "Data Matrix（二维码）",
    "Aztec（二维码）",
];

/// 二维码码制子集（仅二维矩阵格式）。
pub const QR_FORMATS: [&str; 4] = ["QR_CODE", "DATA_MATRIX", "PDF_417", "AZTEC"];
/// 二维码码制的中文显示名（与 [`QR_FORMATS`] 同序）。
const QR_FORMAT_LABELS: [&str; 4] = ["QR Code", "Data Matrix", "PDF417", "Aztec"];
/// 图形族形状类型（classify 词汇）。
pub const SHAPE_TYPES: [&str; 6] = [
    "box",
    "circleRectangle",
    "circle",
    "ellipse",
    "triangle",
    "diamond",
];
/// 图形族形状的中文显示名（与 [`SHAPE_TYPES`] 同序）。
const SHAPE_LABELS: [&str; 6] = ["矩形", "圆角矩形", "圆形", "椭圆", "三角", "菱形"];
/// 箭头方向全集（「朝向-箭头侧」词汇）。
pub const ARROW_DIRECTIONS: [&str; 12] = [
    "l-left",
    "l-right",
    "l-double",
    "p-left",
    "p-right",
    "p-double",
    "up-left",
    "up-right",
    "up-double",
    "down-left",
    "down-right",
    "down-double",
];
/// 箭头方向的中文显示名（与 [`ARROW_DIRECTIONS`] 同序）。
const ARROW_LABELS: [&str; 12] = [
    "水平·起点箭头",
    "水平·终点箭头",
    "水平·双向箭头",
    "垂直·起点箭头",
    "垂直·终点箭头",
    "垂直·双向箭头",
    "左下→右上·起点箭头",
    "左下→右上·终点箭头",
    "左下→右上·双向箭头",
    "左上→右下·起点箭头",
    "左上→右下·终点箭头",
    "左上→右下·双向箭头",
];
/// 复选框九宫格对齐词汇。
pub const ALIGN9: [&str; 9] = [
    "LeftTop",
    "CenterTop",
    "RightTop",
    "LeftMiddle",
    "CenterMiddle",
    "RightMiddle",
    "LeftBottom",
    "CenterBottom",
    "RightBottom",
];
/// 九宫格对齐的中文显示名（与 [`ALIGN9`] 同序）。
const ALIGN9_LABELS: [&str; 9] = [
    "左上", "中上", "右上", "左中", "居中", "右中", "左下", "中下", "右下",
];
/// 线条方向词汇（codeFormat）。
const LINE_DIRECTIONS: [&str; 4] = ["l", "p", "up", "down"];
/// 线条方向的中文显示名（与 [`LINE_DIRECTIONS`] 同序）。
const LINE_DIRECTION_LABELS: [&str; 4] = ["水平", "垂直", "左下→右上", "左上→右下"];
/// 字体族候选（开放词表，仅提示不约束）。
pub const FONT_FAMILIES: [&str; 6] = [
    "SimSun",
    "SimHei",
    "KaiTi",
    "Microsoft YaHei",
    "Arial",
    "Consolas",
];
/// 字符集候选（开放词表，仅提示不约束）。
pub const CHARSET_SUGGESTIONS: [&str; 7] = [
    "UTF-8",
    "GBK",
    "GB2312",
    "GB18030",
    "ISO-8859-1",
    "Shift_JIS",
    "Big5",
];
/// 系统变量清单（ID → 显示名，顺序对齐源；权威定义在数据页模块）。
pub use super::data::SYSTEM_VARIABLES;

/// fx 浮层「普通字段」分组标题。
pub const FX_GROUP_FIELDS: &str = "普通字段";
/// fx 浮层「计算字段」分组标题。
pub const FX_GROUP_CALC_FIELDS: &str = "计算字段";
/// fx 浮层「自定义变量」分组标题。
pub const FX_GROUP_VARIABLES: &str = "自定义变量";
/// fx 浮层「系统变量」分组标题。
pub const FX_GROUP_SYSTEM: &str = "系统变量";

/// 报表类 classify（仅提供扩展属性整袋 JSON 编辑）。
const REPORT_CLASSIFIES: [&str; 8] = [
    "tablix",
    "list",
    "bandedlist",
    "container",
    "chart",
    "bullet",
    "sparkline",
    "tableofcontents",
];
/// 可插入 `$P{id}` 的内容型 classify（表达式编辑器可用的组件族）。
const CONTENT_CLASSIFIES: [&str; 6] = ["text", "varText", "barcode", "qrcode", "image", "richtext"];

/// 旋转属性的消费说明：PDF 全组件生效，Graphics 仅一维条码生效。
const DESC_ROTATE: &str = "PDF 链全组件生效；Graphics 直打仅一维条码生效，矩阵码不旋转，序列化保留";
/// 文字字号/文字对齐的消费说明：PDF 与 Graphics 双链依次生效。
const DESC_BARCODE_TEXT: &str = "PDF 与 Graphics 直打双链生效（一维条码）；矩阵码除外，序列化保留";
/// 文字字体的消费说明：仅 PDF 消费，其余链路以无衬线字体近似。
const DESC_BARCODE_TEXT_FONT: &str =
    "当前仅 PDF 打印链消费；画布与 Graphics 直打用无衬线字体近似，序列化保留";
/// 报表类扩展属性的统一说明。
const DESC_REPORT_INERT: &str = "引擎暂不消费，序列化保留";
/// 字间距的导入链说明。
const DESC_LETTER_SPACING: &str = "XML 导入路径不解析，仅 JSON 可设置";
/// 图片数据的内嵌语义说明。
const DESC_IMAGE_DATA: &str = "内嵌 base64 图片数据（兼容 data URI 前缀），引擎打印时据此解码";
/// 扩展属性整袋 JSON 的说明。
const DESC_EXT_PROPS_JSON: &str =
    "扩展属性键袋 JSON（字符串键值）；非法 JSON 保持原值；引擎暂不消费，序列化保留";

/// 属性分组：显示序即 [`PropertyCategory::ORDER`]。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PropertyCategory {
    /// 基础分组（控件标识与几何）。
    Basic,
    /// 外观分组（背景/边框）。
    Appearance,
    /// 文本分组（字体与排版）。
    Text,
    /// 条码分组（码制与码区尺寸）。
    Barcode,
    /// 图片分组。
    Image,
    /// 线条分组（线/箭头/波浪线）。
    Line,
    /// 高级分组（表格/复选/富文本/报表扩展属性）。
    Advanced,
    /// 纸张状态的面板分组。
    Panel,
    /// 纸张状态的打印设置分组。
    Print,
    /// 多选状态的批量分组。
    Batch,
}

impl PropertyCategory {
    /// 全部分组的显示顺序。
    pub const ORDER: [Self; 10] = [
        Self::Basic,
        Self::Appearance,
        Self::Text,
        Self::Barcode,
        Self::Image,
        Self::Line,
        Self::Advanced,
        Self::Panel,
        Self::Print,
        Self::Batch,
    ];

    /// 返回分组的中文显示名。
    pub fn label(self) -> &'static str {
        match self {
            Self::Basic => "基础",
            Self::Appearance => "外观",
            Self::Text => "文本",
            Self::Barcode => "条码",
            Self::Image => "图片",
            Self::Line => "线条",
            Self::Advanced => "高级",
            Self::Panel => "面板",
            Self::Print => "打印",
            Self::Batch => "批量",
        }
    }
}

/// 属性值类型：决定 UI 编辑器形态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PropertyValueType {
    /// 单行文本。
    Text,
    /// 数值（整型或单精度，见 [`NumberKind`]）。
    Number,
    /// 下拉选项（`combo_editable` 为真时可自由输入）。
    Combo,
    /// 布尔开关。
    Bool,
    /// 颜色（`#RRGGBB`）。
    Color,
    /// 多行文本。
    TextArea,
    /// 扩展属性整袋 JSON。
    Extension,
}

/// 数值属性的存储类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NumberKind {
    /// 整型存储（i32）。
    Integer,
    /// 单精度存储（f32）。
    Float,
}

/// 下拉选项：序列化值 + 中文显示名。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PropertyOption {
    /// 写回模型的序列化值。
    pub value: String,
    /// 下拉显示的中文名。
    pub label: String,
}

/// 批量动作入口：由 UI 解释为设计器命令（不入属性写回通道）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchAction {
    /// 几何对齐/等尺寸动作。
    Align(AlignAction),
    /// 批量删除（需 UI 危险确认）。
    DeleteSelected,
}

/// 属性项当前值。
#[derive(Debug, Clone, PartialEq)]
pub enum PropertyValue {
    /// 文本输入（数值/布尔/颜色/枚举行也可用文本提交，由行类型解析）。
    Text(String),
    /// 整型值。
    Integer(i64),
    /// 浮点值。
    Float(f64),
    /// 布尔值。
    Bool(bool),
    /// 颜色值；`None` 表示清空（写入模型空值）。
    Color(Option<String>),
}

/// 属性项快照：键、分类、显示名、值类型、当前值与编辑器提示。
#[derive(Debug, Clone, PartialEq)]
pub struct PropertyItem {
    /// 稳定属性键（写回接口 [`apply_property`] 的入参）。
    pub key: String,
    /// 属性显示名（中文，逐字对齐源）。
    pub label: String,
    /// 属性分组。
    pub category: PropertyCategory,
    /// 值类型。
    pub value_type: PropertyValueType,
    /// 数值行的存储类型；非数值行为 `None`。
    pub number_kind: Option<NumberKind>,
    /// 当前值（读取快照）。
    pub value: PropertyValue,
    /// 下拉选项；非下拉行为空。
    pub options: Vec<PropertyOption>,
    /// 下拉是否允许自由输入（开放词表行）。
    pub combo_editable: bool,
    /// 是否只读（动作入口行为真）。
    pub readonly: bool,
    /// 消费层级说明（tooltip）。
    pub description: String,
    /// 是否表达式属性（内容行：编辑器带 fx 浮层按钮）。
    pub expression: bool,
    /// 是否图片文件选择属性（图片数据行）。
    pub image_file: bool,
    /// 批量动作入口；普通属性行为 `None`。
    pub action: Option<BatchAction>,
}

/// 属性组：同一分类的属性项集合。
#[derive(Debug, Clone, PartialEq)]
pub struct PropertyGroup {
    /// 分组。
    pub category: PropertyCategory,
    /// 组内属性项（按源顺序）。
    pub items: Vec<PropertyItem>,
}

/// 属性面板排列模式（对齐源属性表分类/字母模式切换）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PropertyMode {
    /// 分类模式：保持 `items_for` 派生的源顺序。
    Category,
    /// 字母模式：同一分类内按属性显示名排序。
    Name,
}

/// 按面板模式调整一组属性项的展示顺序。
///
/// 分类模式原序返回；字母模式按 `label` 稳定排序（同分组内，标签相同保持源顺序），
/// 对齐源 `PropertySheet.Mode.NAME` 的名称排序语义。
///
/// 形参 `items`：同一分组内的属性项；
/// 形参 `mode`：属性面板排列模式。
pub fn arrange_items(mut items: Vec<PropertyItem>, mode: PropertyMode) -> Vec<PropertyItem> {
    if mode == PropertyMode::Name {
        // Java String.compareTo 与 Rust 字符串序在 BMP 中文范围内一致；稳定排序保留同标签源顺序。
        items.sort_by(|left, right| left.label.cmp(&right.label));
    }
    items
}

/// fx 浮层字段行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FxField {
    /// `$P{id}` 引用标识。
    pub id: String,
    /// 显示名（空名回退标识）。
    pub name: String,
}

/// fx 浮层分组。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FxGroup {
    /// 分组标题。
    pub title: String,
    /// 组内字段（按数据源 → 数据集 → 字段顺序）。
    pub fields: Vec<FxField>,
}

/// 返回一维条码码制全集（27 种）。
pub fn available_barcode_formats() -> &'static [&'static str] {
    &BARCODE_FORMATS
}

/// 属性分组显式序位（未列出的分组排到末尾）。
///
/// 形参 `category`：属性分组。
fn category_rank(category: PropertyCategory) -> usize {
    PropertyCategory::ORDER
        .iter()
        .position(|candidate| *candidate == category)
        .unwrap_or(PropertyCategory::ORDER.len())
}

/// 把属性项并入对应分组；分组尚不存在时按显示序追加。
///
/// 形参 `groups`：属性组收集列表；
/// 形参 `item`：待并入的属性项。
fn push_item(groups: &mut Vec<PropertyGroup>, item: PropertyItem) {
    if let Some(group) = groups
        .iter_mut()
        .find(|group| group.category == item.category)
    {
        group.items.push(item);
        return;
    }
    groups.push(PropertyGroup {
        category: item.category,
        items: vec![item],
    });
}

/// 构造属性项（默认非数值、非下拉、可编辑）。
///
/// 形参 `key`：稳定属性键；
/// 形参 `label`：中文显示名；
/// 形参 `category`：分组；
/// 形参 `value_type`：值类型；
/// 形参 `value`：读取快照值；
/// 形参 `description`：消费说明。
fn make_item(
    key: &str,
    label: &str,
    category: PropertyCategory,
    value_type: PropertyValueType,
    value: PropertyValue,
    description: &str,
) -> PropertyItem {
    PropertyItem {
        key: key.to_owned(),
        label: label.to_owned(),
        category,
        value_type,
        number_kind: None,
        value,
        options: Vec::new(),
        combo_editable: false,
        readonly: false,
        description: description.to_owned(),
        expression: false,
        image_file: false,
        action: None,
    }
}

/// 构造单行文本属性项。
///
/// 形参 `key`：稳定属性键；
/// 形参 `label`：中文显示名；
/// 形参 `category`：分组；
/// 形参 `value`：当前文本；
/// 形参 `description`：消费说明。
fn text_item(
    key: &str,
    label: &str,
    category: PropertyCategory,
    value: String,
    description: &str,
) -> PropertyItem {
    make_item(
        key,
        label,
        category,
        PropertyValueType::Text,
        PropertyValue::Text(value),
        description,
    )
}

/// 构造表达式文本属性项（内容行：编辑器带 fx 浮层按钮）。
///
/// 形参 `key`：稳定属性键；
/// 形参 `label`：中文显示名；
/// 形参 `category`：分组；
/// 形参 `value`：当前文本；
/// 形参 `description`：消费说明。
fn expression_item(
    key: &str,
    label: &str,
    category: PropertyCategory,
    value: String,
    description: &str,
) -> PropertyItem {
    let mut item = text_item(key, label, category, value, description);
    item.expression = true;
    item
}

/// 构造整型数值属性项。
///
/// 形参 `key`：稳定属性键；
/// 形参 `label`：中文显示名；
/// 形参 `category`：分组；
/// 形参 `value`：当前整型值；
/// 形参 `description`：消费说明。
fn integer_item(
    key: &str,
    label: &str,
    category: PropertyCategory,
    value: i32,
    description: &str,
) -> PropertyItem {
    let mut item = make_item(
        key,
        label,
        category,
        PropertyValueType::Number,
        PropertyValue::Integer(i64::from(value)),
        description,
    );
    item.number_kind = Some(NumberKind::Integer);
    item
}

/// 构造单精度数值属性项。
///
/// 形参 `key`：稳定属性键；
/// 形参 `label`：中文显示名；
/// 形参 `category`：分组；
/// 形参 `value`：当前单精度值；
/// 形参 `description`：消费说明。
fn float_item(
    key: &str,
    label: &str,
    category: PropertyCategory,
    value: f32,
    description: &str,
) -> PropertyItem {
    let mut item = make_item(
        key,
        label,
        category,
        PropertyValueType::Number,
        PropertyValue::Float(f64::from(value)),
        description,
    );
    item.number_kind = Some(NumberKind::Float);
    item
}

/// 构造布尔属性项。
///
/// 形参 `key`：稳定属性键；
/// 形参 `label`：中文显示名；
/// 形参 `category`：分组；
/// 形参 `value`：当前布尔值；
/// 形参 `description`：消费说明。
fn bool_item(
    key: &str,
    label: &str,
    category: PropertyCategory,
    value: bool,
    description: &str,
) -> PropertyItem {
    make_item(
        key,
        label,
        category,
        PropertyValueType::Bool,
        PropertyValue::Bool(value),
        description,
    )
}

/// 颜色属性的读取回退语义（对齐源 `colorItem` 的 fallback 参数）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ColorFallback {
    /// 背景类字段：空/非法值读取为透明（`PropertyValue::Color(None)`）。
    Transparent,
    /// 边框/字体/线条类字段：空/非法值读取为黑色。
    Black,
}

/// 构造颜色属性项（模型存 `#RRGGBB` 文本）。
///
/// 读取值按源回退：空/非法颜色显示为回退色（背景透明、边框/字体/线条黑色），
/// 使颜色控件以回退色回填后提交同值可被等值短路吸收（不产生幽灵撤销项）。
///
/// 形参 `key`：稳定属性键；
/// 形参 `label`：中文显示名；
/// 形参 `category`：分组；
/// 形参 `value`：模型当前颜色文本；
/// 形参 `fallback`：空/非法值的显示回退色；
/// 形参 `description`：消费说明。
fn color_item(
    key: &str,
    label: &str,
    category: PropertyCategory,
    value: Option<&str>,
    fallback: ColorFallback,
    description: &str,
) -> PropertyItem {
    let effective = match fallback {
        ColorFallback::Transparent => value.and_then(normalize_hex),
        ColorFallback::Black => Some(
            value
                .and_then(normalize_hex)
                .unwrap_or_else(|| "#000000".to_owned()),
        ),
    };
    make_item(
        key,
        label,
        category,
        PropertyValueType::Color,
        PropertyValue::Color(effective),
        description,
    )
}

/// 构造下拉属性项。
///
/// 形参 `key`：稳定属性键；
/// 形参 `label`：中文显示名；
/// 形参 `category`：分组；
/// 形参 `value`：当前序列化值；
/// 形参 `options`：下拉选项；
/// 形参 `editable`：是否允许自由输入（开放词表）；
/// 形参 `description`：消费说明。
fn combo_item(
    key: &str,
    label: &str,
    category: PropertyCategory,
    value: String,
    options: Vec<PropertyOption>,
    editable: bool,
    description: &str,
) -> PropertyItem {
    let mut item = make_item(
        key,
        label,
        category,
        PropertyValueType::Combo,
        PropertyValue::Text(value),
        description,
    );
    item.options = options;
    item.combo_editable = editable;
    item
}

/// 按值表与显示名表构造下拉选项（两表须同序同长）。
///
/// 形参 `values`：序列化值表；
/// 形参 `labels`：中文显示名表。
fn options_from(values: &[&str], labels: &[&str]) -> Vec<PropertyOption> {
    values
        .iter()
        .zip(labels.iter())
        .map(|(value, label)| PropertyOption {
            value: (*value).to_owned(),
            label: (*label).to_owned(),
        })
        .collect()
}

/// 读取枚举值的规范表示：命中值表返回原值，缺失/未知回退默认值（对齐源读取归一）。
///
/// 形参 `values`：合法序列化值表；
/// 形参 `fallback`：未知值回退；
/// 形参 `current`：模型当前值。
fn canonical_option(values: &[&str], fallback: &str, current: Option<&str>) -> String {
    match current {
        Some(value) if values.contains(&value) => value.to_owned(),
        _ => fallback.to_owned(),
    }
}

/// 是/否下拉选项。
fn yes_no_options() -> Vec<PropertyOption> {
    options_from(&["Y", "N"], &["是", "否"])
}

/// 旋转变换的度数下拉选项（模型仅支持 0/90/180/270）。
fn rotate_options() -> Vec<PropertyOption> {
    options_from(&["0", "90", "180", "270"], &["0°", "90°", "180°", "270°"])
}

/// 文本水平对齐下拉选项。
fn align_options() -> Vec<PropertyOption> {
    options_from(&["left", "center", "right"], &["左对齐", "居中", "右对齐"])
}

/// 文本垂直对齐下拉选项。
fn v_align_options() -> Vec<PropertyOption> {
    options_from(
        &["top", "center", "bottom"],
        &["顶端对齐", "垂直居中", "底端对齐"],
    )
}

/// 条码文字对齐下拉选项（1=居中、2=左对齐、3=右对齐）。
fn bar_text_align_options() -> Vec<PropertyOption> {
    options_from(&["1", "2", "3"], &["居中", "左对齐", "右对齐"])
}

/// 打印方向下拉选项（引擎仅把 `p` 判为纵向）。
fn orientation_options() -> Vec<PropertyOption> {
    options_from(&["p", "landscape"], &["纵向", "横向"])
}

/// 富文本标记类型下拉选项。
fn markup_options() -> Vec<PropertyOption> {
    options_from(&["None", "HTML"], &["纯文本", "富文本"])
}

/// 线条方向下拉选项。
fn line_direction_options() -> Vec<PropertyOption> {
    options_from(&LINE_DIRECTIONS, &LINE_DIRECTION_LABELS)
}

/// 字体族候选选项（开放词表，仅提示不约束）。
fn font_options() -> Vec<PropertyOption> {
    FONT_FAMILIES
        .iter()
        .map(|family| PropertyOption {
            value: (*family).to_owned(),
            label: (*family).to_owned(),
        })
        .collect()
}

/// 字符集候选选项（开放词表，仅提示不约束）。
fn charset_options() -> Vec<PropertyOption> {
    CHARSET_SUGGESTIONS
        .iter()
        .map(|charset| PropertyOption {
            value: (*charset).to_owned(),
            label: (*charset).to_owned(),
        })
        .collect()
}

/// 读取旋转角下拉值：未知角度按 0°（对齐源 `RotateEnum.of`）。
///
/// 形参 `model`：组件模型。
fn rotate_value(model: &PrintModel) -> &'static str {
    match model.rotate {
        90 => "90",
        180 => "180",
        270 => "270",
        _ => "0",
    }
}

/// 读取可打印标识：仅精确 `"N"` 为否，其余为是（对齐源 `NeedPrintEnum.of`）。
///
/// 形参 `model`：组件模型。
fn need_print_value(model: &PrintModel) -> &'static str {
    if model.need_print.as_deref() == Some("N") {
        "N"
    } else {
        "Y"
    }
}

/// 读取固定控件标识：非 0 为是。
///
/// 形参 `model`：组件模型。
fn fix_value(model: &PrintModel) -> &'static str {
    if model.is_fix != 0 { "Y" } else { "N" }
}

/// 读取水平对齐下拉值：未知/缺失按左对齐。
///
/// 形参 `model`：组件模型。
fn font_align_value(model: &PrintModel) -> String {
    canonical_option(
        &["left", "center", "right"],
        "left",
        model.font_align.as_deref(),
    )
}

/// 读取垂直对齐下拉值：未知/缺失按顶端对齐。
///
/// 形参 `model`：组件模型。
fn font_v_align_value(model: &PrintModel) -> String {
    canonical_option(
        &["top", "center", "bottom"],
        "top",
        model.font_v_align.as_deref(),
    )
}

/// 读取打印方向：空白按纵向，忽略大小写命中 `p` 为纵向，其余一律横向。
///
/// 形参 `value`：`printOrientation` 原值。
fn orientation_value(value: Option<&str>) -> String {
    match value {
        Some(text) if !java_is_blank(text) => {
            if java_trim(text).eq_ignore_ascii_case("p") {
                "p".to_owned()
            } else {
                "landscape".to_owned()
            }
        }
        _ => "p".to_owned(),
    }
}

/// 读取 text 组件的显示内容：剥除 5 字符前缀与闭合标签，空内容回退标题。
///
/// 形参 `model`：组件模型。
pub(crate) fn text_display_content(model: &PrintModel) -> String {
    let code_text = model.code_text.as_deref().unwrap_or_default();
    if code_text.is_empty() {
        return model.title.clone().unwrap_or_default();
    }
    let net = code_text
        .strip_prefix(TEXT_CONTENT_PREFIX)
        .unwrap_or(code_text);
    net.strip_suffix(TEXT_CONTENT_SUFFIX)
        .unwrap_or(net)
        .to_owned()
}

/// 读取扩展属性袋中的字符串值。
///
/// 形参 `model`：组件模型；
/// 形参 `key`：属性键。
fn ext_value<'a>(model: &'a PrintModel, key: &str) -> Option<&'a str> {
    model
        .ext_props
        .as_ref()
        .and_then(|props| props.get(key))
        .map(String::as_str)
}

/// 读取扩展属性袋中的布尔值（仅 `"true"` 忽略大小写为真，对齐 Java `Boolean.parseBoolean`）。
///
/// 形参 `model`：组件模型；
/// 形参 `key`：属性键。
fn ext_bool(model: &PrintModel, key: &str) -> bool {
    ext_value(model, key).is_some_and(|value| value.eq_ignore_ascii_case("true"))
}

/// 扩展属性袋 → JSON 文本（空袋输出 `{}`）。
///
/// 形参 `model`：组件模型。
fn ext_props_json(model: &PrintModel) -> String {
    match &model.ext_props {
        Some(props) => serde_json::to_string(props).unwrap_or_else(|_| "{}".to_owned()),
        None => "{}".to_owned(),
    }
}

/// JSON 文本 → 扩展属性袋；非对象、`null` 值或含非标量值返回 `None`（整袋保持原值）。
///
/// 标量值按源 Jackson `Map<String,String>` 的字符串化语义读取：字符串反转义、布尔转
/// `"true"/"false"`、数字保留原始 JSON 词法（`1e3` → `"1e3"`）。源 Jackson 会把 `null`
/// 读入为 null 值项，但 [`PrintModel::ext_props`] 的 `BTreeMap<String, String>` 无法表达
/// `null`，故含 `null` 的整袋按非法 JSON 处理（保持原值，差异见 parity）。
///
/// 形参 `text`：整袋 JSON 文本。
fn parse_ext_props(text: &str) -> Option<BTreeMap<String, String>> {
    let raw: BTreeMap<String, Box<RawValue>> = serde_json::from_str(text).ok()?;
    let mut props = BTreeMap::new();
    for (key, value) in raw {
        let token = value.get().trim();
        let stored = if token == "null" {
            return None;
        } else if token.starts_with('"') {
            serde_json::from_str::<String>(token).ok()?
        } else if token == "true" || token == "false" {
            token.to_owned()
        } else if token.starts_with('{') || token.starts_with('[') {
            return None;
        } else {
            // 数字保留原始词法（1e3 不归一为 1000.0，对齐源 getValueAsString）。
            token.to_owned()
        };
        props.insert(key, stored);
    }
    Some(props)
}

/// 读取模型 `preValue` 中的表头高度：空白/非法按 0（对齐源 `parseIntOrZero`）。
///
/// 形参 `value`：`preValue` 文本。
fn parse_int_or_zero(value: Option<&str>) -> i32 {
    let Some(text) = value else {
        return 0;
    };
    if java_is_blank(text) {
        return 0;
    }
    java_trim(text).parse::<i32>().unwrap_or(0)
}

/// 打印属性默认值：份数 1、纸张宽高取画布纸张 → 面板 → 60×50mm、边距/间距 0、行列 1、方向纵向。
///
/// 形参 `panel`：面板（纸张宽高回退来源）；
/// 形参 `paper`：纸张模型（设计器会话的纸张真身）。
fn print_defaults(panel: &PrintPanel, paper: &PrintModel) -> PrintAttribute {
    let paper_width = if paper.width > 0 {
        paper.width as f32
    } else if panel.paper_width > 0.0 {
        panel.paper_width
    } else {
        60.0
    };
    let paper_height = if paper.height > 0 {
        paper.height as f32
    } else if panel.paper_height > 0.0 {
        panel.paper_height
    } else {
        50.0
    };
    PrintAttribute {
        print_copy_num: Some(1),
        print_paper_width: Some(paper_width),
        print_paper_height: Some(paper_height),
        print_left_margin: Some(0),
        print_right_margin: Some(0),
        print_top_margin: Some(0),
        print_bottom_margin: Some(0),
        print_paper_col_num: Some(1),
        print_paper_row_num: Some(1),
        print_paper_col_margin: Some(0),
        print_paper_row_margin: Some(0),
        print_orientation: Some("p".to_owned()),
    }
}

/// 合并既有打印属性与默认值（缺失字段按默认值补齐，已有值一律保留）。
///
/// 形参 `panel`：面板（打印属性与纸张尺寸回退来源）；
/// 形参 `paper`：纸张模型。
fn effective_print_attribute(panel: &PrintPanel, paper: &PrintModel) -> PrintAttribute {
    let defaults = print_defaults(panel, paper);
    let attr = panel.print_attribute.clone().unwrap_or_default();
    PrintAttribute {
        print_copy_num: attr.print_copy_num.or(defaults.print_copy_num),
        print_paper_width: attr.print_paper_width.or(defaults.print_paper_width),
        print_paper_height: attr.print_paper_height.or(defaults.print_paper_height),
        print_left_margin: attr.print_left_margin.or(defaults.print_left_margin),
        print_right_margin: attr.print_right_margin.or(defaults.print_right_margin),
        print_top_margin: attr.print_top_margin.or(defaults.print_top_margin),
        print_bottom_margin: attr.print_bottom_margin.or(defaults.print_bottom_margin),
        print_paper_col_num: attr.print_paper_col_num.or(defaults.print_paper_col_num),
        print_paper_row_num: attr.print_paper_row_num.or(defaults.print_paper_row_num),
        print_paper_col_margin: attr
            .print_paper_col_margin
            .or(defaults.print_paper_col_margin),
        print_paper_row_margin: attr
            .print_paper_row_margin
            .or(defaults.print_paper_row_margin),
        print_orientation: attr.print_orientation.or(defaults.print_orientation),
    }
}

/// 物化面板打印属性（缺失字段就地补齐）并返回可变引用。
///
/// 形参 `doc`：设计器文档。
fn ensure_print_attribute(doc: &mut DesignerDoc) -> &mut PrintAttribute {
    let effective = effective_print_attribute(&doc.panel, &doc.paper);
    let attr = doc
        .panel
        .print_attribute
        .get_or_insert_with(PrintAttribute::default);
    attr.print_copy_num = attr.print_copy_num.or(effective.print_copy_num);
    attr.print_paper_width = attr.print_paper_width.or(effective.print_paper_width);
    attr.print_paper_height = attr.print_paper_height.or(effective.print_paper_height);
    attr.print_left_margin = attr.print_left_margin.or(effective.print_left_margin);
    attr.print_right_margin = attr.print_right_margin.or(effective.print_right_margin);
    attr.print_top_margin = attr.print_top_margin.or(effective.print_top_margin);
    attr.print_bottom_margin = attr.print_bottom_margin.or(effective.print_bottom_margin);
    attr.print_paper_col_num = attr.print_paper_col_num.or(effective.print_paper_col_num);
    attr.print_paper_row_num = attr.print_paper_row_num.or(effective.print_paper_row_num);
    attr.print_paper_col_margin = attr
        .print_paper_col_margin
        .or(effective.print_paper_col_margin);
    attr.print_paper_row_margin = attr
        .print_paper_row_margin
        .or(effective.print_paper_row_margin);
    attr.print_orientation = attr
        .print_orientation
        .take()
        .or(effective.print_orientation);
    attr
}

/// 过滤可参与属性编辑的选中组件下标：剔除越界下标与纸张 classify。
///
/// 形参 `doc`：设计器文档；
/// 形参 `selection`：设计器选中集。
fn selected_indices(doc: &DesignerDoc, selection: &DesignerSelection) -> Vec<usize> {
    selection
        .models()
        .indices()
        .iter()
        .copied()
        .filter(|&index| {
            doc.models
                .get(index)
                .is_some_and(|model| model.classify.as_deref() != Some("paper"))
        })
        .collect()
}

/// 追加通用基础组条目（控件名/可打印/几何/旋转/固定控件）。
///
/// 形参 `groups`：属性组收集列表；
/// 形参 `model`：目标组件。
fn push_base_items(groups: &mut Vec<PropertyGroup>, model: &PrintModel) {
    push_item(
        groups,
        text_item(
            "title",
            "控件名",
            PropertyCategory::Basic,
            model.title.clone().unwrap_or_default(),
            "控件名称（引擎不消费，仅图层与属性面板标识）",
        ),
    );
    push_item(
        groups,
        combo_item(
            "needPrint",
            "可打印",
            PropertyCategory::Basic,
            need_print_value(model).to_owned(),
            yes_no_options(),
            false,
            "是否参与打印输出（Y=打印，N=跳过）",
        ),
    );
    push_item(
        groups,
        integer_item(
            "left",
            "X",
            PropertyCategory::Basic,
            model.left,
            "组件距纸张左边缘（mm）",
        ),
    );
    push_item(
        groups,
        integer_item(
            "top",
            "Y",
            PropertyCategory::Basic,
            model.top,
            "组件距纸张上边缘（mm）",
        ),
    );
    push_item(
        groups,
        integer_item(
            "width",
            "宽",
            PropertyCategory::Basic,
            model.width,
            "组件宽度（mm）",
        ),
    );
    push_item(
        groups,
        integer_item(
            "height",
            "高",
            PropertyCategory::Basic,
            model.height,
            "组件高度（mm）",
        ),
    );
    push_item(
        groups,
        combo_item(
            "rotate",
            "旋转",
            PropertyCategory::Basic,
            rotate_value(model).to_owned(),
            rotate_options(),
            false,
            DESC_ROTATE,
        ),
    );
    push_item(
        groups,
        combo_item(
            "isFix",
            "固定控件",
            PropertyCategory::Basic,
            fix_value(model).to_owned(),
            yes_no_options(),
            false,
            "固定控件标识（引擎固定区绘制语义）",
        ),
    );
}

/// 追加外观组条目（背景色/边框开关/边框宽度/边框颜色/实线）。
///
/// 形参 `groups`：属性组收集列表；
/// 形参 `model`：目标组件。
fn push_appearance_items(groups: &mut Vec<PropertyGroup>, model: &PrintModel) {
    push_item(
        groups,
        color_item(
            "background",
            "背景色",
            PropertyCategory::Appearance,
            model.background.as_deref(),
            ColorFallback::Transparent,
            "填充背景色（#RRGGBB）",
        ),
    );
    push_item(
        groups,
        bool_item(
            "border",
            "边框",
            PropertyCategory::Appearance,
            model.border,
            "是否绘制边框",
        ),
    );
    push_item(
        groups,
        integer_item(
            "borderWidth",
            "边框宽度",
            PropertyCategory::Appearance,
            model.border_width,
            "边框线宽（像素）",
        ),
    );
    push_item(
        groups,
        color_item(
            "borderColor",
            "边框颜色",
            PropertyCategory::Appearance,
            model.border_color.as_deref(),
            ColorFallback::Black,
            "边框颜色（#RRGGBB）",
        ),
    );
    push_item(
        groups,
        bool_item(
            "borderLineSolid",
            "实线",
            PropertyCategory::Appearance,
            model.border_line_solid,
            "边框是否为实线",
        ),
    );
}

/// 追加文本组条目（字体/字号/加粗/斜体/下划线/颜色/水平/垂直对齐/字间距）。
///
/// 形参 `groups`：属性组收集列表；
/// 形参 `model`：目标组件。
fn push_text_items(groups: &mut Vec<PropertyGroup>, model: &PrintModel) {
    push_item(
        groups,
        combo_item(
            "fontFamily",
            "字体",
            PropertyCategory::Text,
            model.font_family.clone().unwrap_or_default(),
            font_options(),
            true,
            "字体族（如 SimSun、Arial）",
        ),
    );
    push_item(
        groups,
        float_item(
            "fontSize",
            "字号",
            PropertyCategory::Text,
            model.font_size,
            "字号（pt）",
        ),
    );
    push_item(
        groups,
        bool_item(
            "fontBold",
            "加粗",
            PropertyCategory::Text,
            model.font_bold,
            "字体加粗",
        ),
    );
    push_item(
        groups,
        bool_item(
            "fontItalic",
            "斜体",
            PropertyCategory::Text,
            model.font_italic,
            "字体斜体",
        ),
    );
    push_item(
        groups,
        bool_item(
            "fontUnderline",
            "下划线",
            PropertyCategory::Text,
            model.font_underline,
            "字体下划线",
        ),
    );
    push_item(
        groups,
        color_item(
            "fontColor",
            "颜色",
            PropertyCategory::Text,
            model.font_color.as_deref(),
            ColorFallback::Black,
            "字体颜色（#RRGGBB）",
        ),
    );
    push_item(
        groups,
        combo_item(
            "fontAlign",
            "水平对齐",
            PropertyCategory::Text,
            font_align_value(model),
            align_options(),
            false,
            "文本水平对齐方式",
        ),
    );
    push_item(
        groups,
        combo_item(
            "fontVAlign",
            "垂直对齐",
            PropertyCategory::Text,
            font_v_align_value(model),
            v_align_options(),
            false,
            "文本垂直对齐方式",
        ),
    );
    push_item(
        groups,
        float_item(
            "letterSpacing",
            "字间距",
            PropertyCategory::Text,
            model.letter_spacing,
            DESC_LETTER_SPACING,
        ),
    );
}

/// 追加线条样式条目（颜色/宽度，可选实线）：波浪线与箭头共用同一配置。
///
/// 形参 `groups`：属性组收集列表；
/// 形参 `model`：目标组件；
/// 形参 `solid`：是否追加「实线」行（波浪线真、箭头假）。
fn push_line_style_items(groups: &mut Vec<PropertyGroup>, model: &PrintModel, solid: bool) {
    push_item(
        groups,
        color_item(
            "borderColor",
            "线条颜色",
            PropertyCategory::Line,
            model.border_color.as_deref(),
            ColorFallback::Black,
            "线条颜色（#RRGGBB）",
        ),
    );
    push_item(
        groups,
        integer_item(
            "borderWidth",
            "线条宽度",
            PropertyCategory::Line,
            model.border_width,
            "线条宽度（像素）",
        ),
    );
    if solid {
        push_item(
            groups,
            bool_item(
                "borderLineSolid",
                "实线",
                PropertyCategory::Line,
                model.border_line_solid,
                "线条是否为实线",
            ),
        );
    }
}

/// 追加条码组条目（内容/码制/码区尺寸/文字字号与字体/文字对齐）。
///
/// 形参 `groups`：属性组收集列表；
/// 形参 `model`：条码组件。
fn push_barcode_items(groups: &mut Vec<PropertyGroup>, model: &PrintModel) {
    push_item(
        groups,
        expression_item(
            "codeText",
            "内容",
            PropertyCategory::Barcode,
            model.code_text.clone().unwrap_or_default(),
            "条码内容，$P{...} 变量在打印时替换为数据值",
        ),
    );
    push_item(
        groups,
        combo_item(
            "codeFormat",
            "码制",
            PropertyCategory::Barcode,
            canonical_option(&BARCODE_FORMATS, "CODE_128", model.code_format.as_deref()),
            options_from(&BARCODE_FORMATS, &BARCODE_FORMAT_LABELS),
            false,
            "条码码制（四库路由 27 种，未注册格式回退 CODE_128）",
        ),
    );
    push_item(
        groups,
        integer_item(
            "codeWidth",
            "码宽",
            PropertyCategory::Barcode,
            model.code_width,
            "条码渲染宽度（mm，0=回退组件宽）",
        ),
    );
    push_item(
        groups,
        integer_item(
            "codeHeight",
            "码高",
            PropertyCategory::Barcode,
            model.code_height,
            "条码渲染高度（mm，0=回退组件高）",
        ),
    );
    push_item(
        groups,
        integer_item(
            "codeTextSize",
            "文字字号",
            PropertyCategory::Barcode,
            model.code_text_size,
            DESC_BARCODE_TEXT,
        ),
    );
    push_item(
        groups,
        combo_item(
            "qrCodeTextFont",
            "文字字体",
            PropertyCategory::Barcode,
            model.qr_code_text_font.clone().unwrap_or_default(),
            font_options(),
            true,
            DESC_BARCODE_TEXT_FONT,
        ),
    );
    push_item(
        groups,
        combo_item(
            "barCodeFontPaddingType",
            "文字对齐",
            PropertyCategory::Barcode,
            match model.bar_code_font_padding_type {
                2 => "2".to_owned(),
                3 => "3".to_owned(),
                _ => "1".to_owned(),
            },
            bar_text_align_options(),
            false,
            DESC_BARCODE_TEXT,
        ),
    );
}

/// 追加二维码组条目（内容/码制限定二维/容错等级/码区尺寸）。
///
/// 形参 `groups`：属性组收集列表；
/// 形参 `model`：二维码组件。
fn push_qrcode_items(groups: &mut Vec<PropertyGroup>, model: &PrintModel) {
    push_item(
        groups,
        expression_item(
            "codeText",
            "内容",
            PropertyCategory::Barcode,
            model.code_text.clone().unwrap_or_default(),
            "二维码内容，$P{...} 变量在打印时替换为数据值",
        ),
    );
    push_item(
        groups,
        combo_item(
            "codeFormat",
            "码制",
            PropertyCategory::Barcode,
            canonical_option(&QR_FORMATS, "QR_CODE", model.code_format.as_deref()),
            options_from(&QR_FORMATS, &QR_FORMAT_LABELS),
            false,
            "二维码码制（限定二维格式，避免走一维渲染链）",
        ),
    );
    push_item(
        groups,
        combo_item(
            "qrErrorLevel",
            "容错等级",
            PropertyCategory::Barcode,
            canonical_option(&["L", "M", "Q", "H"], "Q", model.qr_error_level.as_deref()),
            options_from(
                &["L", "M", "Q", "H"],
                &["低（L）", "中（M）", "较高（Q）", "高（H）"],
            ),
            false,
            "二维码纠错等级（仅 QR_CODE 生效，未知值按 Q 处理）",
        ),
    );
    push_item(
        groups,
        integer_item(
            "codeWidth",
            "码宽",
            PropertyCategory::Barcode,
            model.code_width,
            "二维码渲染宽度（mm，0=回退组件宽）",
        ),
    );
    push_item(
        groups,
        integer_item(
            "codeHeight",
            "码高",
            PropertyCategory::Barcode,
            model.code_height,
            "二维码渲染高度（mm，0=回退组件高）",
        ),
    );
}

/// 追加图片组条目（内容来源与内嵌 base64 数据）。
///
/// 形参 `groups`：属性组收集列表；
/// 形参 `model`：图片组件。
fn push_image_items(groups: &mut Vec<PropertyGroup>, model: &PrintModel) {
    push_item(
        groups,
        expression_item(
            "codeText",
            "内容",
            PropertyCategory::Image,
            model.code_text.clone().unwrap_or_default(),
            "图片文件名或 URL（引擎优先按本地图片目录查找）",
        ),
    );
    let mut data = text_item(
        "imageData",
        "图片数据",
        PropertyCategory::Image,
        model.pre_value.clone().unwrap_or_default(),
        DESC_IMAGE_DATA,
    );
    data.value_type = PropertyValueType::TextArea;
    data.image_file = true;
    push_item(groups, data);
}

/// 追加线条组条目（方向/颜色/宽度/实线）。
///
/// 形参 `groups`：属性组收集列表；
/// 形参 `model`：线条组件。
fn push_line_items(groups: &mut Vec<PropertyGroup>, model: &PrintModel) {
    push_item(
        groups,
        combo_item(
            "codeFormat",
            "方向",
            PropertyCategory::Line,
            canonical_option(&LINE_DIRECTIONS, "l", model.code_format.as_deref()),
            line_direction_options(),
            false,
            "线条方向（l 水平 / p 垂直 / up 左下到右上 / down 左上到右下）",
        ),
    );
    push_line_style_items(groups, model, true);
}

/// 追加箭头组条目（方向，codeFormat 为「朝向-箭头侧」词汇；箭身与箭头同源线条样式）。
///
/// 形参 `groups`：属性组收集列表；
/// 形参 `model`：箭头组件。
fn push_arrow_items(groups: &mut Vec<PropertyGroup>, model: &PrintModel) {
    push_item(
        groups,
        combo_item(
            "codeFormat",
            "方向",
            PropertyCategory::Line,
            canonical_option(&ARROW_DIRECTIONS, "l-right", model.code_format.as_deref()),
            options_from(&ARROW_DIRECTIONS, &ARROW_LABELS),
            false,
            "箭头朝向与箭头侧（形如 l-right / p-double）",
        ),
    );
    push_line_style_items(groups, model, false);
}

/// 追加表格的高级组条目：表头高度读写模型 `preValue`，其余三项读写面板级字段。
///
/// 形参 `groups`：属性组收集列表；
/// 形参 `doc`：设计器文档（面板级字段来源）；
/// 形参 `model`：表格组件。
fn push_table_items(groups: &mut Vec<PropertyGroup>, doc: &DesignerDoc, model: &PrintModel) {
    push_item(
        groups,
        integer_item(
            "headerHeight",
            "表头高度",
            PropertyCategory::Advanced,
            parse_int_or_zero(model.pre_value.as_deref()),
            "表头高度 mm，引擎分页按此切表头/详情",
        ),
    );
    push_item(
        groups,
        bool_item(
            "tableHeadFix",
            "表头重复",
            PropertyCategory::Advanced,
            doc.panel.table_head_fix != 0,
            "表头重复=溢出页重绘表头（面板级字段）",
        ),
    );
    push_item(
        groups,
        bool_item(
            "firstPageTableHeadHidden",
            "首页隐藏表头",
            PropertyCategory::Advanced,
            doc.panel.first_page_table_head_hidden != 0,
            "首页隐藏表头（面板级字段）",
        ),
    );
    push_item(
        groups,
        integer_item(
            "tableNotPrintHeight",
            "底部不打印高度",
            PropertyCategory::Advanced,
            doc.panel.table_not_print_height.unwrap_or(0),
            "底部不打印高度 mm（面板级字段）",
        ),
    );
}

/// 追加复选框的结构化扩展属性条目（选中状态/九宫格对齐）。
///
/// 形参 `groups`：属性组收集列表；
/// 形参 `model`：复选框组件。
fn push_checkbox_items(groups: &mut Vec<PropertyGroup>, model: &PrintModel) {
    push_item(
        groups,
        bool_item(
            "checked",
            "选中",
            PropertyCategory::Advanced,
            ext_bool(model, "checked"),
            &format!("{DESC_REPORT_INERT}（extProps.checked）"),
        ),
    );
    push_item(
        groups,
        combo_item(
            "checkAlignment",
            "对齐方式",
            PropertyCategory::Advanced,
            canonical_option(&ALIGN9, "CenterMiddle", ext_value(model, "checkAlignment")),
            options_from(&ALIGN9, &ALIGN9_LABELS),
            false,
            &format!("九宫格对齐（extProps.checkAlignment），{DESC_REPORT_INERT}"),
        ),
    );
}

/// 追加富文本的标记类型条目。
///
/// 形参 `groups`：属性组收集列表；
/// 形参 `model`：富文本组件。
fn push_richtext_items(groups: &mut Vec<PropertyGroup>, model: &PrintModel) {
    let markup =
        if ext_value(model, "markupType").is_some_and(|value| value.eq_ignore_ascii_case("HTML")) {
            "HTML"
        } else {
            "None"
        };
    push_item(
        groups,
        combo_item(
            "markupType",
            "标记类型",
            PropertyCategory::Advanced,
            markup.to_owned(),
            markup_options(),
            false,
            &format!("{DESC_REPORT_INERT}（extProps.markupType：None/HTML）"),
        ),
    );
}

/// 追加「扩展属性」整袋 JSON 编辑条目。
///
/// 形参 `groups`：属性组收集列表；
/// 形参 `model`：报表类组件。
fn push_ext_props_json_item(groups: &mut Vec<PropertyGroup>, model: &PrintModel) {
    let mut item = text_item(
        "extProps",
        "扩展属性",
        PropertyCategory::Advanced,
        ext_props_json(model),
        DESC_EXT_PROPS_JSON,
    );
    item.value_type = PropertyValueType::Extension;
    push_item(groups, item);
}

/// 按 classify 派生单个组件的属性组（定义表逐行落地）。
///
/// 形参 `groups`：属性组收集列表；
/// 形参 `doc`：设计器文档（表格组读面板级字段）；
/// 形参 `model`：目标组件。
fn push_model_items(groups: &mut Vec<PropertyGroup>, doc: &DesignerDoc, model: &PrintModel) {
    let classify = model.classify.as_deref().unwrap_or_default();
    let text_family = matches!(classify, "text" | "varText");
    let shape = SHAPE_TYPES.contains(&classify);

    push_base_items(groups, model);
    if classify == "text" {
        // text 内容显示剥除 5 字符前缀与闭合标签、写回补前缀（沿既有内容契约）。
        push_item(
            groups,
            expression_item(
                "codeText",
                "内容",
                PropertyCategory::Basic,
                text_display_content(model),
                "文本内容（显示层剥除 <div> 前缀，存储补前缀与配对闭合标签）",
            ),
        );
    } else if classify == "varText" {
        push_item(
            groups,
            expression_item(
                "codeText",
                "内容",
                PropertyCategory::Basic,
                model.code_text.clone().unwrap_or_default(),
                "动态文本内容，$P{...} 变量在打印时替换为数据值",
            ),
        );
    }
    if shape {
        push_item(
            groups,
            combo_item(
                "classify",
                "形状类型",
                PropertyCategory::Basic,
                classify.to_owned(),
                options_from(&SHAPE_TYPES, &SHAPE_LABELS),
                false,
                "图形族类型（切换会重建画布节点）",
            ),
        );
    }
    if text_family || shape || classify == "table" {
        push_appearance_items(groups, model);
    }
    if text_family {
        push_text_items(groups, model);
    }
    match classify {
        // 波浪线消费 borderColor/borderWidth/borderLineSolid，无方向语义。
        "breakeLine" => push_line_style_items(groups, model, true),
        "barcode" => push_barcode_items(groups, model),
        "qrcode" => push_qrcode_items(groups, model),
        "image" => push_image_items(groups, model),
        "line" => push_line_items(groups, model),
        "arrow" => push_arrow_items(groups, model),
        "table" => push_table_items(groups, doc, model),
        "checkbox" => push_checkbox_items(groups, model),
        "richtext" => {
            push_item(
                groups,
                expression_item(
                    "codeText",
                    "内容",
                    PropertyCategory::Basic,
                    model.code_text.clone().unwrap_or_default(),
                    "富文本内容，序列化保留（引擎当前不消费）",
                ),
            );
            push_richtext_items(groups, model);
        }
        other if REPORT_CLASSIFIES.contains(&other) => push_ext_props_json_item(groups, model),
        _ => {}
    }
}

/// 派生纸张状态的面板组与打印组。
///
/// 形参 `groups`：属性组收集列表；
/// 形参 `doc`：设计器文档（纸张模型与面板）。
fn push_paper_items(groups: &mut Vec<PropertyGroup>, doc: &DesignerDoc) {
    let paper = &doc.paper;
    let panel = &doc.panel;
    push_item(
        groups,
        integer_item(
            "width",
            "宽",
            PropertyCategory::Panel,
            paper.width,
            "纸张宽度（mm）",
        ),
    );
    push_item(
        groups,
        integer_item(
            "height",
            "高",
            PropertyCategory::Panel,
            paper.height,
            "纸张高度（mm）",
        ),
    );
    push_item(
        groups,
        color_item(
            "bgColor",
            "背景色",
            PropertyCategory::Panel,
            panel.bg_color.as_deref(),
            ColorFallback::Transparent,
            "画布纸张背景色（仅设计器消费，打印引擎不读取，序列化保留）",
        ),
    );
    push_item(
        groups,
        bool_item(
            "gridShow",
            "网格显示",
            PropertyCategory::Panel,
            panel.grid_show != 0,
            "设计器网格显示开关（仅设计器消费，引擎不读取，序列化保留）",
        ),
    );
    push_item(
        groups,
        integer_item(
            "gridSize",
            "网格大小",
            PropertyCategory::Panel,
            panel.grid_size,
            "设计器网格间距（mm，仅设计器消费，引擎不读取，序列化保留）",
        ),
    );
    push_item(
        groups,
        combo_item(
            "charSet",
            "字符集",
            PropertyCategory::Panel,
            panel.char_set.clone().unwrap_or_default(),
            charset_options(),
            true,
            "条码/二维码编码字符集（开放词表，候选为常用集）",
        ),
    );
    push_item(
        groups,
        integer_item(
            "paperScale",
            "纸张缩放",
            PropertyCategory::Panel,
            panel.paper_scale,
            "引擎打印时按该比例换算纸张坐标",
        ),
    );

    let attr = effective_print_attribute(panel, paper);
    push_item(
        groups,
        integer_item(
            "printCopyNum",
            "打印份数",
            PropertyCategory::Print,
            attr.print_copy_num.unwrap_or(1),
            "打印份数",
        ),
    );
    push_item(
        groups,
        float_item(
            "printPaperWidth",
            "纸张宽度",
            PropertyCategory::Print,
            attr.print_paper_width.unwrap_or(0.0),
            "打印纸张宽度（mm）",
        ),
    );
    push_item(
        groups,
        float_item(
            "printPaperHeight",
            "纸张高度",
            PropertyCategory::Print,
            attr.print_paper_height.unwrap_or(0.0),
            "打印纸张高度（mm）",
        ),
    );
    push_item(
        groups,
        integer_item(
            "printLeftMargin",
            "左边距",
            PropertyCategory::Print,
            attr.print_left_margin.unwrap_or(0),
            "打印左边距（mm）",
        ),
    );
    push_item(
        groups,
        integer_item(
            "printRightMargin",
            "右边距",
            PropertyCategory::Print,
            attr.print_right_margin.unwrap_or(0),
            "打印右边距（mm）",
        ),
    );
    push_item(
        groups,
        integer_item(
            "printTopMargin",
            "上边距",
            PropertyCategory::Print,
            attr.print_top_margin.unwrap_or(0),
            "打印上边距（mm）",
        ),
    );
    push_item(
        groups,
        integer_item(
            "printBottomMargin",
            "下边距",
            PropertyCategory::Print,
            attr.print_bottom_margin.unwrap_or(0),
            "打印下边距（mm）",
        ),
    );
    push_item(
        groups,
        integer_item(
            "printPaperColNum",
            "列数",
            PropertyCategory::Print,
            attr.print_paper_col_num.unwrap_or(1),
            "多联排版列数",
        ),
    );
    push_item(
        groups,
        integer_item(
            "printPaperRowNum",
            "行数",
            PropertyCategory::Print,
            attr.print_paper_row_num.unwrap_or(1),
            "多联排版行数",
        ),
    );
    push_item(
        groups,
        integer_item(
            "printPaperColMargin",
            "列间距",
            PropertyCategory::Print,
            attr.print_paper_col_margin.unwrap_or(0),
            "多联排版列间距（mm）",
        ),
    );
    push_item(
        groups,
        integer_item(
            "printPaperRowMargin",
            "行间距",
            PropertyCategory::Print,
            attr.print_paper_row_margin.unwrap_or(0),
            "多联排版行间距（mm）",
        ),
    );
    push_item(
        groups,
        combo_item(
            "printOrientation",
            "打印方向",
            PropertyCategory::Print,
            orientation_value(attr.print_orientation.as_deref()),
            orientation_options(),
            false,
            "打印方向（引擎按 \"p\" 判纵向，其余一律横向）",
        ),
    );
}

/// 构造批量动作条目（只读入口，由 UI 解释为命令）。
///
/// 形参 `key`：稳定属性键；
/// 形参 `label`：动作显示名；
/// 形参 `action`：批量动作。
fn action_item(key: &str, label: &str, action: BatchAction) -> PropertyItem {
    let mut item = make_item(
        key,
        label,
        PropertyCategory::Batch,
        PropertyValueType::Text,
        PropertyValue::Text(String::new()),
        &format!("批量操作：{label}"),
    );
    item.readonly = true;
    item.action = Some(action);
    item
}

/// 派生多选批量组：动作入口（含批量删除）+ 可打印/固定控件合并值。
///
/// 形参 `groups`：属性组收集列表；
/// 形参 `doc`：设计器文档（选中组件来源）；
/// 形参 `indices`：可参与批量的选中组件下标。
fn push_batch_items(groups: &mut Vec<PropertyGroup>, doc: &DesignerDoc, indices: &[usize]) {
    let models: Vec<&PrintModel> = indices
        .iter()
        .filter_map(|index| doc.models.get(*index))
        .collect();
    if models.is_empty() {
        return;
    }
    for (key, label, action) in [
        (
            "actionLeft",
            "左对齐",
            BatchAction::Align(AlignAction::Left),
        ),
        (
            "actionHCenter",
            "水平居中",
            BatchAction::Align(AlignAction::HCenter),
        ),
        (
            "actionRight",
            "右对齐",
            BatchAction::Align(AlignAction::Right),
        ),
        ("actionTop", "顶对齐", BatchAction::Align(AlignAction::Top)),
        (
            "actionVCenter",
            "垂直居中",
            BatchAction::Align(AlignAction::VMiddle),
        ),
        (
            "actionBottom",
            "底对齐",
            BatchAction::Align(AlignAction::Bottom),
        ),
        (
            "actionEqualWidth",
            "等宽",
            BatchAction::Align(AlignAction::EqualWidth),
        ),
        (
            "actionEqualHeight",
            "等高",
            BatchAction::Align(AlignAction::EqualHeight),
        ),
        ("actionDelete", "批量删除", BatchAction::DeleteSelected),
    ] {
        push_item(groups, action_item(key, label, action));
    }
    let need_print = if models
        .iter()
        .all(|model| model.need_print.as_deref() == Some("N"))
    {
        "N"
    } else {
        "Y"
    };
    push_item(
        groups,
        combo_item(
            "needPrint",
            "可打印",
            PropertyCategory::Batch,
            need_print.to_owned(),
            yes_no_options(),
            false,
            "批量设置全部选中组件是否参与打印",
        ),
    );
    let fixed = if models.iter().all(|model| model.is_fix != 0) {
        "Y"
    } else {
        "N"
    };
    push_item(
        groups,
        combo_item(
            "isFix",
            "固定控件",
            PropertyCategory::Batch,
            fixed.to_owned(),
            yes_no_options(),
            false,
            "批量设置全部选中组件的固定标识",
        ),
    );
}

/// 按当前选中状态派生属性组（三态：纸张/单选/多选批量）。
///
/// 组件选中集为空（含纸张态）时返回面板组与打印组；单选返回该组件属性组；
/// 多选返回批量组（动作入口 + 可打印/固定控件）。分组与组内项按源显示序排列。
///
/// 形参 `doc`：设计器文档（只读）；
/// 形参 `selection`：设计器选中集（组件下标 + 纸张选中标志）。
pub fn items_for(doc: &DesignerDoc, selection: &DesignerSelection) -> Vec<PropertyGroup> {
    let indices = selected_indices(doc, selection);
    let mut groups = Vec::new();
    match indices.len() {
        0 => push_paper_items(&mut groups, doc),
        1 => {
            if let Some(model) = doc.models.get(indices[0]) {
                push_model_items(&mut groups, doc, model);
            }
        }
        _ => push_batch_items(&mut groups, doc, &indices),
    }
    groups.sort_by_key(|group| category_rank(group.category));
    groups.retain(|group| !group.items.is_empty());
    groups
}

/// 写回一个属性值（单值或批量），返回文档是否发生变化。
///
/// 先按当前选中状态定位属性行并解析/校验新值，全部通过后才写回模型；
/// 解析失败返回中文业务错误且模型保持原值。调用方应把本函数包进一次
/// `DesignerContext::run_edit` 事务（上下文已提供 [`super::context::DesignerContext`]
/// 的同名便捷方法），使一次属性提交只产生一个撤销项。
///
/// 形参 `doc`：设计器文档（可写）；
/// 形参 `selection`：设计器选中集；
/// 形参 `key`：属性键（[`PropertyItem::key`]）；
/// 形参 `value`：新值（文本/整型/浮点/布尔/颜色）。
pub fn apply_property(
    doc: &mut DesignerDoc,
    selection: &DesignerSelection,
    key: &str,
    value: PropertyValue,
) -> Result<bool, AppError> {
    let indices = selected_indices(doc, selection);
    let groups = items_for(doc, selection);
    let Some(item) = groups
        .iter()
        .flat_map(|group| group.items.iter())
        .find(|item| item.key == key)
    else {
        return Err(business_error(format!("未知属性：{key}")));
    };
    if item.action.is_some() {
        return Err(business_error(format!("批量动作不能作为属性写入：{key}")));
    }
    // 等值短路对齐源 ModelPropertyItem：提交值等于行读取值时不写模型、不产生撤销项。
    if display_value_matches(item, &value)? {
        return Ok(false);
    }
    match indices.as_slice() {
        [] => apply_paper_property(doc, item, value),
        [index] => apply_model_property(doc, *index, item, value),
        _ => apply_batch_property(doc, &indices, item, value),
    }
}

/// 判断文本是否符合源数值编辑器的整型输入形态：可选前导负号 + 数字。
///
/// 源过滤器 `-?\d*` 拒绝加号、前后空白与科学计数法；空串与单独的 `-` 属于中间态，
/// 由提交阶段解析结果决定（空串按 0，`-` 解析失败报错）。
///
/// 形参 `text`：待校验的编辑框文本。
fn is_integer_input(text: &str) -> bool {
    let digits = text.strip_prefix('-').unwrap_or(text);
    digits.chars().all(|character| character.is_ascii_digit())
}

/// 判断文本是否符合源数值编辑器的浮点输入形态：可选负号 + 数字 + 可选小数点与小数位。
///
/// 源过滤器 `-?\d*(\.\d*)?` 接受 `.5`/`1.` 等 Java `Float.parseFloat` 可解析形态，
/// 拒绝加号、前后空白与科学计数法；`.`/`-` 等中间态由提交阶段解析失败处理。
///
/// 形参 `text`：待校验的编辑框文本。
fn is_decimal_input(text: &str) -> bool {
    let body = text.strip_prefix('-').unwrap_or(text);
    let mut parts = body.splitn(2, '.');
    let integer = parts.next().unwrap_or_default();
    let fraction = parts.next();
    integer.chars().all(|character| character.is_ascii_digit())
        && fraction.is_none_or(|fraction| fraction.chars().all(|c| c.is_ascii_digit()))
}

/// 解析整型输入：接受整型/整值浮点/文本；空文本按 0（对齐数值编辑器语义）。
///
/// 文本输入先按源 `NumericEditor` 的 `-?\d*` 形态校验（不接受加号/空白/科学计数法），
/// 通过后才解析；越界或中间态返回中文业务错误。
///
/// 形参 `item`：属性行（错误提示用显示名）；
/// 形参 `value`：新值。
fn expect_integer(item: &PropertyItem, value: PropertyValue) -> Result<i32, AppError> {
    let number = match value {
        PropertyValue::Integer(integer) => integer,
        PropertyValue::Float(float) => {
            if !float.is_finite() || float.fract() != 0.0 {
                return Err(business_error(format!("「{}」必须为整数", item.label)));
            }
            float as i64
        }
        PropertyValue::Text(text) => {
            if text.is_empty() {
                0
            } else if !is_integer_input(&text) {
                return Err(business_error(format!(
                    "「{}」必须为整数：{text}",
                    item.label
                )));
            } else {
                text.parse::<i64>()
                    .map_err(|_| business_error(format!("「{}」必须为整数：{text}", item.label)))?
            }
        }
        _ => return Err(business_error(format!("「{}」必须为整数", item.label))),
    };
    i32::try_from(number).map_err(|_| business_error(format!("「{}」超出整数范围", item.label)))
}

/// 解析单精度输入：接受浮点/整型/文本；空文本按 0，非有限值拒绝。
///
/// 文本输入先按源 `NumericEditor` 的 `-?\d*(\.\d*)?` 形态校验（不接受加号/空白/科学计数法），
/// 通过后才解析；中间态或非有限值返回中文业务错误。
///
/// 形参 `item`：属性行（错误提示用显示名）；
/// 形参 `value`：新值。
fn expect_float(item: &PropertyItem, value: PropertyValue) -> Result<f32, AppError> {
    let number = match value {
        PropertyValue::Float(float) => float,
        PropertyValue::Integer(integer) => integer as f64,
        PropertyValue::Text(text) => {
            if text.is_empty() {
                0.0
            } else if !is_decimal_input(&text) {
                return Err(business_error(format!(
                    "「{}」必须为数字：{text}",
                    item.label
                )));
            } else {
                text.parse::<f64>()
                    .map_err(|_| business_error(format!("「{}」必须为数字：{text}", item.label)))?
            }
        }
        _ => return Err(business_error(format!("「{}」必须为数字", item.label))),
    };
    let cast = number as f32;
    if !number.is_finite() || !cast.is_finite() {
        return Err(business_error(format!("「{}」必须为数字", item.label)));
    }
    Ok(cast)
}

/// 解析布尔输入：接受布尔或 `true`/`false` 文本（忽略大小写）。
///
/// 形参 `item`：属性行（错误提示用显示名）；
/// 形参 `value`：新值。
fn expect_bool(item: &PropertyItem, value: PropertyValue) -> Result<bool, AppError> {
    match value {
        PropertyValue::Bool(flag) => Ok(flag),
        PropertyValue::Text(text) => {
            let trimmed = java_trim(&text);
            if trimmed.eq_ignore_ascii_case("true") {
                Ok(true)
            } else if trimmed.eq_ignore_ascii_case("false") {
                Ok(false)
            } else {
                Err(business_error(format!(
                    "「{}」必须为布尔值：{text}",
                    item.label
                )))
            }
        }
        _ => Err(business_error(format!("「{}」必须为布尔值", item.label))),
    }
}

/// 解析文本输入：文本原样返回，数值转十进制表示。
///
/// 形参 `item`：属性行（错误提示用显示名）；
/// 形参 `value`：新值。
fn expect_text(item: &PropertyItem, value: PropertyValue) -> Result<String, AppError> {
    match value {
        PropertyValue::Text(text) => Ok(text),
        PropertyValue::Integer(integer) => Ok(integer.to_string()),
        PropertyValue::Float(float) => Ok(format!("{float}")),
        _ => Err(business_error(format!("「{}」必须为文本", item.label))),
    }
}

/// 解析下拉输入：开放词表接受任意文本，封闭词表要求命中选项值。
///
/// 形参 `item`：属性行（选项与错误提示来源）；
/// 形参 `value`：新值。
fn expect_combo(item: &PropertyItem, value: PropertyValue) -> Result<String, AppError> {
    let text = expect_text(item, value)?;
    if item.combo_editable || item.options.iter().any(|option| option.value == text) {
        return Ok(text);
    }
    Err(business_error(format!(
        "「{}」不是有效选项：{text}",
        item.label
    )))
}

/// 解析颜色输入：`#RGB`/`#RRGGBB` 归一为 `#RRGGBB`，空文本表示清空。
///
/// 形参 `item`：属性行（错误提示用显示名）；
/// 形参 `value`：新值。
fn expect_color(item: &PropertyItem, value: PropertyValue) -> Result<Option<String>, AppError> {
    let parse = |text: &str| {
        normalize_hex(text)
            .ok_or_else(|| business_error(format!("「{}」不是有效颜色：{text}", item.label)))
    };
    match value {
        PropertyValue::Color(option) => option.as_deref().map(parse).transpose(),
        PropertyValue::Text(text) => {
            let trimmed = java_trim(&text);
            if trimmed.is_empty() {
                Ok(None)
            } else {
                parse(trimmed).map(Some)
            }
        }
        _ => Err(business_error(format!("「{}」不是有效颜色", item.label))),
    }
}

/// 颜色文本归一化为 `#RRGGBB`：接受三位缩写与大小写混用，其他形态返回 `None`。
///
/// 形参 `text`：颜色文本（须以 `#` 开头）。
pub(crate) fn normalize_hex(text: &str) -> Option<String> {
    let digits = text.strip_prefix('#')?;
    let expanded = match digits.chars().count() {
        3 => digits
            .chars()
            .flat_map(|character| [character, character])
            .collect::<String>(),
        6 => digits.to_owned(),
        _ => return None,
    };
    if !expanded
        .chars()
        .all(|character| character.is_ascii_hexdigit())
    {
        return None;
    }
    Some(format!("#{}", expanded.to_ascii_uppercase()))
}

/// 判断保存中的颜色与归一化后的新颜色是否等价（忽略大小写与三位缩写差异）。
///
/// 形参 `current`：模型当前颜色文本；
/// 形参 `next`：已归一化的新颜色。
fn same_color(current: Option<&str>, next: &Option<String>) -> bool {
    match (current, next) {
        (None, None) => true,
        (Some(current), Some(next)) => normalize_hex(current).as_deref() == Some(next.as_str()),
        _ => false,
    }
}

/// 判断提交值是否等于属性行的当前读取值（对齐源 `ModelPropertyItem.setValue` 等值短路）。
///
/// 比较发生在「显示域」：文本行按去 null 后的读取文本、枚举行按归一化后的选项值、
/// 数值行按行类型解析后的数值、颜色行按归一化颜色。等值时属性面板不写模型、不开启撤销事务，
/// 因此混合批量值、未知枚举回退值、`null` 显示空串等不被一次「同值提交」归一化。
///
/// 形参 `item`：属性行（读取值与值类型来源）；
/// 形参 `value`：提交值。
fn display_value_matches(item: &PropertyItem, value: &PropertyValue) -> Result<bool, AppError> {
    match item.value_type {
        PropertyValueType::Text
        | PropertyValueType::Combo
        | PropertyValueType::TextArea
        | PropertyValueType::Extension => {
            let next = expect_text(item, value.clone())?;
            Ok(matches!(&item.value, PropertyValue::Text(current) if *current == next))
        }
        PropertyValueType::Number => match item.number_kind {
            Some(NumberKind::Integer) => {
                let next = expect_integer(item, value.clone())?;
                Ok(
                    matches!(&item.value, PropertyValue::Integer(current) if *current == i64::from(next)),
                )
            }
            _ => {
                let next = expect_float(item, value.clone())?;
                Ok(matches!(&item.value, PropertyValue::Float(current) if *current as f32 == next))
            }
        },
        PropertyValueType::Bool => {
            let next = expect_bool(item, value.clone())?;
            Ok(matches!(&item.value, PropertyValue::Bool(current) if *current == next))
        }
        PropertyValueType::Color => {
            let next = expect_color(item, value.clone())?;
            match &item.value {
                PropertyValue::Color(current) => Ok(same_color(current.as_deref(), &next)),
                _ => Ok(false),
            }
        }
    }
}

/// 写回布尔字段并返回是否变化。
///
/// 形参 `slot`：模型字段；
/// 形参 `next`：新值。
fn write_bool(slot: &mut bool, next: bool) -> bool {
    if *slot == next {
        return false;
    }
    *slot = next;
    true
}

/// 写回整型字段并返回是否变化。
///
/// 形参 `slot`：模型字段；
/// 形参 `next`：新值。
fn write_i32(slot: &mut i32, next: i32) -> bool {
    if *slot == next {
        return false;
    }
    *slot = next;
    true
}

/// 写回单精度字段并返回是否变化。
///
/// 形参 `slot`：模型字段；
/// 形参 `next`：新值。
fn write_f32(slot: &mut f32, next: f32) -> bool {
    if *slot == next {
        return false;
    }
    *slot = next;
    true
}

/// 写回可选字符串字段并返回是否变化。
///
/// 形参 `slot`：模型字段；
/// 形参 `next`：新值。
fn write_option(slot: &mut Option<String>, next: Option<String>) -> bool {
    if *slot == next {
        return false;
    }
    *slot = next;
    true
}

/// 写回打印属性整型字段：先比较生效值（含默认值），变化时才物化属性对象。
///
/// 形参 `doc`：设计器文档；
/// 形参 `item`：属性行；
/// 形参 `value`：新值；
/// 形参 `read`：从生效打印属性读取当前值；
/// 形参 `write`：写入物化后的打印属性。
fn apply_print_integer(
    doc: &mut DesignerDoc,
    item: &PropertyItem,
    value: PropertyValue,
    read: fn(&PrintAttribute) -> i32,
    write: fn(&mut PrintAttribute, i32),
) -> Result<bool, AppError> {
    let next = expect_integer(item, value)?;
    let effective = effective_print_attribute(&doc.panel, &doc.paper);
    if read(&effective) == next {
        return Ok(false);
    }
    write(ensure_print_attribute(doc), next);
    Ok(true)
}

/// 写回打印属性单精度字段：先比较生效值（含默认值），变化时才物化属性对象。
///
/// 形参 `doc`：设计器文档；
/// 形参 `item`：属性行；
/// 形参 `value`：新值；
/// 形参 `read`：从生效打印属性读取当前值；
/// 形参 `write`：写入物化后的打印属性。
fn apply_print_float(
    doc: &mut DesignerDoc,
    item: &PropertyItem,
    value: PropertyValue,
    read: fn(&PrintAttribute) -> f32,
    write: fn(&mut PrintAttribute, f32),
) -> Result<bool, AppError> {
    let next = expect_float(item, value)?;
    let effective = effective_print_attribute(&doc.panel, &doc.paper);
    if read(&effective) == next {
        return Ok(false);
    }
    write(ensure_print_attribute(doc), next);
    Ok(true)
}

/// 写回纸张状态属性（面板组与打印组）。
///
/// 形参 `doc`：设计器文档；
/// 形参 `item`：属性行；
/// 形参 `value`：新值。
fn apply_paper_property(
    doc: &mut DesignerDoc,
    item: &PropertyItem,
    value: PropertyValue,
) -> Result<bool, AppError> {
    match item.key.as_str() {
        "width" => {
            let next = expect_integer(item, value)?;
            if doc.paper.width == next {
                return Ok(false);
            }
            doc.paper.width = next;
            // 面板宽高是纸模型的读取镜像：属性写纸张尺寸后同步，避免保存读到旧值。
            doc.panel.paper_width = next as f32;
            Ok(true)
        }
        "height" => {
            let next = expect_integer(item, value)?;
            if doc.paper.height == next {
                return Ok(false);
            }
            doc.paper.height = next;
            doc.panel.paper_height = next as f32;
            Ok(true)
        }
        "bgColor" => {
            let next = expect_color(item, value)?;
            if same_color(doc.panel.bg_color.as_deref(), &next) {
                return Ok(false);
            }
            doc.panel.bg_color = next;
            Ok(true)
        }
        "gridShow" => {
            let next = i32::from(expect_bool(item, value)?);
            Ok(write_i32(&mut doc.panel.grid_show, next))
        }
        "gridSize" => {
            let next = expect_integer(item, value)?;
            Ok(write_i32(&mut doc.panel.grid_size, next))
        }
        "charSet" => {
            let next = expect_text(item, value)?;
            let mut slot = doc.panel.char_set.clone();
            let changed = write_option(&mut slot, Some(next));
            doc.panel.char_set = slot;
            Ok(changed)
        }
        "paperScale" => {
            let next = expect_integer(item, value)?;
            Ok(write_i32(&mut doc.panel.paper_scale, next))
        }
        "printCopyNum" => apply_print_integer(
            doc,
            item,
            value,
            |attr| attr.print_copy_num.unwrap_or(1),
            |attr, next| attr.print_copy_num = Some(next),
        ),
        "printPaperWidth" => apply_print_float(
            doc,
            item,
            value,
            |attr| attr.print_paper_width.unwrap_or(0.0),
            |attr, next| attr.print_paper_width = Some(next),
        ),
        "printPaperHeight" => apply_print_float(
            doc,
            item,
            value,
            |attr| attr.print_paper_height.unwrap_or(0.0),
            |attr, next| attr.print_paper_height = Some(next),
        ),
        "printLeftMargin" => apply_print_integer(
            doc,
            item,
            value,
            |attr| attr.print_left_margin.unwrap_or(0),
            |attr, next| attr.print_left_margin = Some(next),
        ),
        "printRightMargin" => apply_print_integer(
            doc,
            item,
            value,
            |attr| attr.print_right_margin.unwrap_or(0),
            |attr, next| attr.print_right_margin = Some(next),
        ),
        "printTopMargin" => apply_print_integer(
            doc,
            item,
            value,
            |attr| attr.print_top_margin.unwrap_or(0),
            |attr, next| attr.print_top_margin = Some(next),
        ),
        "printBottomMargin" => apply_print_integer(
            doc,
            item,
            value,
            |attr| attr.print_bottom_margin.unwrap_or(0),
            |attr, next| attr.print_bottom_margin = Some(next),
        ),
        "printPaperColNum" => apply_print_integer(
            doc,
            item,
            value,
            |attr| attr.print_paper_col_num.unwrap_or(1),
            |attr, next| attr.print_paper_col_num = Some(next),
        ),
        "printPaperRowNum" => apply_print_integer(
            doc,
            item,
            value,
            |attr| attr.print_paper_row_num.unwrap_or(1),
            |attr, next| attr.print_paper_row_num = Some(next),
        ),
        "printPaperColMargin" => apply_print_integer(
            doc,
            item,
            value,
            |attr| attr.print_paper_col_margin.unwrap_or(0),
            |attr, next| attr.print_paper_col_margin = Some(next),
        ),
        "printPaperRowMargin" => apply_print_integer(
            doc,
            item,
            value,
            |attr| attr.print_paper_row_margin.unwrap_or(0),
            |attr, next| attr.print_paper_row_margin = Some(next),
        ),
        "printOrientation" => {
            let next = expect_combo(item, value)?;
            let effective = effective_print_attribute(&doc.panel, &doc.paper);
            if orientation_value(effective.print_orientation.as_deref()) == next {
                return Ok(false);
            }
            ensure_print_attribute(doc).print_orientation = Some(next);
            Ok(true)
        }
        _ => Err(business_error(format!("未知属性：{}", item.key))),
    }
}

/// 写回单组件属性（基础/外观/文本/条码/图片/线条/表格/复选/富文本/扩展属性）。
///
/// 形参 `doc`：设计器文档；
/// 形参 `index`：组件下标；
/// 形参 `item`：属性行；
/// 形参 `value`：新值。
fn apply_model_property(
    doc: &mut DesignerDoc,
    index: usize,
    item: &PropertyItem,
    value: PropertyValue,
) -> Result<bool, AppError> {
    let classify = doc
        .models
        .get(index)
        .map(|model| model.classify.clone().unwrap_or_default())
        .ok_or_else(|| business_error("组件不存在"))?;
    match item.key.as_str() {
        "title" => {
            let next = expect_text(item, value)?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            Ok(write_option(&mut model.title, Some(next)))
        }
        "needPrint" => {
            let next = expect_combo(item, value)?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            Ok(write_option(&mut model.need_print, Some(next)))
        }
        "isFix" => {
            let next = i32::from(expect_combo(item, value)? == "Y");
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            Ok(write_i32(&mut model.is_fix, next))
        }
        "left" => {
            let next = expect_integer(item, value)?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            Ok(write_i32(&mut model.left, next))
        }
        "top" => {
            let next = expect_integer(item, value)?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            Ok(write_i32(&mut model.top, next))
        }
        "width" => {
            let next = expect_integer(item, value)?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            Ok(write_i32(&mut model.width, next))
        }
        "height" => {
            let next = expect_integer(item, value)?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            Ok(write_i32(&mut model.height, next))
        }
        "rotate" => {
            let next = expect_combo(item, value)?;
            let rotate = next
                .parse::<i32>()
                .map_err(|_| business_error(format!("「{}」不是有效选项：{next}", item.label)))?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            Ok(write_i32(&mut model.rotate, rotate))
        }
        "codeText" => {
            let next = expect_text(item, value)?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            if classify == "text" {
                if text_display_content(model) == next {
                    return Ok(false);
                }
                model.code_text = Some(wrap_text_content(&next));
                return Ok(true);
            }
            if !CONTENT_CLASSIFIES.contains(&classify.as_str()) {
                return Err(business_error(format!("未知属性：{}", item.key)));
            }
            Ok(write_option(&mut model.code_text, Some(next)))
        }
        "classify" => {
            let next = expect_combo(item, value)?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            Ok(write_option(&mut model.classify, Some(next)))
        }
        "background" => {
            let next = expect_color(item, value)?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            if same_color(model.background.as_deref(), &next) {
                return Ok(false);
            }
            model.background = next;
            Ok(true)
        }
        "borderColor" => {
            let next = expect_color(item, value)?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            if same_color(model.border_color.as_deref(), &next) {
                return Ok(false);
            }
            model.border_color = next;
            Ok(true)
        }
        "fontColor" => {
            let next = expect_color(item, value)?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            if same_color(model.font_color.as_deref(), &next) {
                return Ok(false);
            }
            model.font_color = next;
            Ok(true)
        }
        "border" => {
            let next = expect_bool(item, value)?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            Ok(write_bool(&mut model.border, next))
        }
        "borderWidth" => {
            let next = expect_integer(item, value)?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            Ok(write_i32(&mut model.border_width, next))
        }
        "borderLineSolid" => {
            let next = expect_bool(item, value)?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            Ok(write_bool(&mut model.border_line_solid, next))
        }
        "fontFamily" => {
            let next = expect_combo(item, value)?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            Ok(write_option(&mut model.font_family, Some(next)))
        }
        "fontSize" => {
            let next = expect_float(item, value)?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            Ok(write_f32(&mut model.font_size, next))
        }
        "fontBold" => {
            let next = expect_bool(item, value)?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            Ok(write_bool(&mut model.font_bold, next))
        }
        "fontItalic" => {
            let next = expect_bool(item, value)?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            Ok(write_bool(&mut model.font_italic, next))
        }
        "fontUnderline" => {
            let next = expect_bool(item, value)?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            Ok(write_bool(&mut model.font_underline, next))
        }
        "fontAlign" => {
            let next = expect_combo(item, value)?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            Ok(write_option(&mut model.font_align, Some(next)))
        }
        "fontVAlign" => {
            let next = expect_combo(item, value)?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            Ok(write_option(&mut model.font_v_align, Some(next)))
        }
        "letterSpacing" => {
            let next = expect_float(item, value)?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            Ok(write_f32(&mut model.letter_spacing, next))
        }
        "codeFormat" => {
            let next = expect_combo(item, value)?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            Ok(write_option(&mut model.code_format, Some(next)))
        }
        "codeWidth" => {
            let next = expect_integer(item, value)?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            Ok(write_i32(&mut model.code_width, next))
        }
        "codeHeight" => {
            let next = expect_integer(item, value)?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            Ok(write_i32(&mut model.code_height, next))
        }
        "codeTextSize" => {
            let next = expect_integer(item, value)?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            Ok(write_i32(&mut model.code_text_size, next))
        }
        "qrCodeTextFont" => {
            let next = expect_combo(item, value)?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            Ok(write_option(&mut model.qr_code_text_font, Some(next)))
        }
        "barCodeFontPaddingType" => {
            let next = expect_combo(item, value)?;
            let padding = next
                .parse::<i32>()
                .map_err(|_| business_error(format!("「{}」不是有效选项：{next}", item.label)))?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            Ok(write_i32(&mut model.bar_code_font_padding_type, padding))
        }
        "qrErrorLevel" => {
            let next = expect_combo(item, value)?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            Ok(write_option(&mut model.qr_error_level, Some(next)))
        }
        "imageData" => {
            let next = expect_text(item, value)?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            Ok(write_option(&mut model.pre_value, Some(next)))
        }
        "headerHeight" => {
            let next = expect_integer(item, value)?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            Ok(write_option(&mut model.pre_value, Some(next.to_string())))
        }
        "tableHeadFix" => {
            let next = i32::from(expect_bool(item, value)?);
            Ok(write_i32(&mut doc.panel.table_head_fix, next))
        }
        "firstPageTableHeadHidden" => {
            let next = i32::from(expect_bool(item, value)?);
            Ok(write_i32(&mut doc.panel.first_page_table_head_hidden, next))
        }
        "tableNotPrintHeight" => {
            let next = expect_integer(item, value)?;
            let mut slot = doc.panel.table_not_print_height;
            let changed = if slot == Some(next) {
                false
            } else {
                slot = Some(next);
                true
            };
            doc.panel.table_not_print_height = slot;
            Ok(changed)
        }
        "checked" => {
            let next = expect_bool(item, value)?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            Ok(set_ext_prop(model, "checked", next.to_string()))
        }
        "checkAlignment" => {
            let next = expect_combo(item, value)?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            Ok(set_ext_prop(model, "checkAlignment", next))
        }
        "markupType" => {
            let next = expect_combo(item, value)?;
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            Ok(set_ext_prop(model, "markupType", next))
        }
        "extProps" => {
            let text = expect_text(item, value)?;
            let Some(next) = parse_ext_props(&text) else {
                // 编辑中的半成品 JSON：保持原属性袋，避免一次输入过程清空全部键。
                return Ok(false);
            };
            let Some(model) = doc.models.get_mut(index) else {
                return Err(business_error("组件不存在"));
            };
            if model.ext_props.as_ref() == Some(&next) {
                return Ok(false);
            }
            model.ext_props = Some(next);
            Ok(true)
        }
        _ => Err(business_error(format!("未知属性：{}", item.key))),
    }
}

/// 写入单个扩展属性键（复制原映射后整体替换，未知键保留）并返回是否变化。
///
/// 形参 `model`：目标组件；
/// 形参 `key`：属性键；
/// 形参 `value`：属性值。
fn set_ext_prop(model: &mut PrintModel, key: &str, value: String) -> bool {
    let mut props = model.ext_props.clone().unwrap_or_default();
    if props.get(key) == Some(&value) {
        return false;
    }
    props.insert(key.to_owned(), value);
    model.ext_props = Some(props);
    true
}

/// 写回批量属性（可打印/固定控件写入全部选中组件）。
///
/// 形参 `doc`：设计器文档；
/// 形参 `indices`：参与批量的选中组件下标；
/// 形参 `item`：属性行；
/// 形参 `value`：新值。
fn apply_batch_property(
    doc: &mut DesignerDoc,
    indices: &[usize],
    item: &PropertyItem,
    value: PropertyValue,
) -> Result<bool, AppError> {
    match item.key.as_str() {
        "needPrint" => {
            let next = expect_combo(item, value)?;
            let mut changed = false;
            for index in indices {
                let Some(model) = doc.models.get_mut(*index) else {
                    continue;
                };
                if model.need_print.as_deref() != Some(next.as_str()) {
                    model.need_print = Some(next.clone());
                    changed = true;
                }
            }
            Ok(changed)
        }
        "isFix" => {
            let next = i32::from(expect_combo(item, value)? == "Y");
            let mut changed = false;
            for index in indices {
                let Some(model) = doc.models.get_mut(*index) else {
                    continue;
                };
                if model.is_fix != next {
                    model.is_fix = next;
                    changed = true;
                }
            }
            Ok(changed)
        }
        _ => Err(business_error(format!("未知属性：{}", item.key))),
    }
}

/// 聚合设计器文档的数据字段与变量为 fx 浮层分组（普通字段 → 计算字段 → 自定义变量 → 系统变量）。
///
/// 缺标识的字段与变量跳过，名称空白回退标识；系统变量恒为固定 7 项。
///
/// 形参 `doc`：设计器文档。
pub fn fx_field_groups(doc: &DesignerDoc) -> Vec<FxGroup> {
    let mut fields = Vec::new();
    let mut calc_fields = Vec::new();
    for source in doc.panel.datasource_list.iter().flatten() {
        for dataset in &source.datasets {
            for field in &dataset.fields {
                push_fx_field(&mut fields, field);
            }
            for field in &dataset.calc_fields {
                push_fx_field(&mut calc_fields, field);
            }
        }
    }
    let mut variables = Vec::new();
    for parameter in doc.panel.model_parameter_list.iter().flatten() {
        let Some(id) = parameter.id.as_deref() else {
            continue;
        };
        if java_is_blank(id) {
            continue;
        }
        variables.push(FxField {
            id: id.to_owned(),
            name: display_name(id, parameter.text.as_deref()),
        });
    }
    let system = SYSTEM_VARIABLES
        .iter()
        .map(|(id, name)| FxField {
            id: (*id).to_owned(),
            name: (*name).to_owned(),
        })
        .collect();
    vec![
        FxGroup {
            title: FX_GROUP_FIELDS.to_owned(),
            fields,
        },
        FxGroup {
            title: FX_GROUP_CALC_FIELDS.to_owned(),
            fields: calc_fields,
        },
        FxGroup {
            title: FX_GROUP_VARIABLES.to_owned(),
            fields: variables,
        },
        FxGroup {
            title: FX_GROUP_SYSTEM.to_owned(),
            fields: system,
        },
    ]
}

/// 追加一个字段行（缺标识的脏数据跳过）。
///
/// 形参 `out`：行收集列表；
/// 形参 `field`：数据字段。
fn push_fx_field(out: &mut Vec<FxField>, field: &PanelField) {
    let Some(id) = field.id.as_deref() else {
        return;
    };
    if java_is_blank(id) {
        return;
    }
    out.push(FxField {
        id: id.to_owned(),
        name: display_name(id, field.name.as_deref()),
    });
}

/// 显示名缺省回退标识（空白名称显示为标识本身）。
///
/// 形参 `id`：标识；
/// 形参 `name`：显示名。
fn display_name(id: &str, name: Option<&str>) -> String {
    match name {
        Some(name) if !java_is_blank(name) => name.to_owned(),
        _ => id.to_owned(),
    }
}

/// 构造 `$P{id}` 字段引用 token。
///
/// 形参 `id`：字段/变量标识。
pub fn fx_token(id: &str) -> String {
    format!("$P{{{id}}}")
}

/// 在文本光标的字节位置插入 `$P{id}` token（越界或非字符边界时向前夹取）。
///
/// 形参 `content`：编辑框当前文本；
/// 形参 `caret`：光标字节位置（Slint 文本输入口径）；
/// 形参 `id`：字段/变量标识。
pub fn insert_fx_token(content: &str, caret: usize, id: &str) -> String {
    let mut index = caret.min(content.len());
    // 光标可能落在多字节字符中间：向前夹取到最近的字符边界，避免截断 UTF-8。
    while index > 0 && !content.is_char_boundary(index) {
        index -= 1;
    }
    let token = fx_token(id);
    let mut next = String::with_capacity(content.len() + token.len());
    next.push_str(&content[..index]);
    next.push_str(&token);
    next.push_str(&content[index..]);
    next
}

/// 把 `$P{id}` 追加到焦点组件的内容字段（text 按 5 字符前缀契约封装）。
///
/// 仅内容型 classify（text/varText/barcode/qrcode/image/richtext）可插入；
/// 非内容组件或未选中组件时返回 `false` 且文档不变。
///
/// 形参 `doc`：设计器文档（可写）；
/// 形参 `selection`：设计器选中集（焦点组件为插入目标）；
/// 形参 `id`：字段/变量标识（空白值返回业务错误）。
pub fn insert_fx_placeholder(
    doc: &mut DesignerDoc,
    selection: &DesignerSelection,
    id: &str,
) -> Result<bool, AppError> {
    if java_is_blank(id) {
        return Err(business_error("字段标识不能为空"));
    }
    let Some(index) = selection.focus_model() else {
        return Ok(false);
    };
    let Some(model) = doc.models.get_mut(index) else {
        return Ok(false);
    };
    let classify = model.classify.as_deref().unwrap_or_default();
    let token = fx_token(id);
    if classify == "text" {
        let next = format!("{}{token}", text_display_content(model));
        model.code_text = Some(wrap_text_content(&next));
        return Ok(true);
    }
    if !CONTENT_CLASSIFIES.contains(&classify) {
        return Ok(false);
    }
    let next = format!("{}{token}", model.code_text.as_deref().unwrap_or_default());
    model.code_text = Some(next);
    Ok(true)
}

/// 写入图片选择的复合值：一次调用同步写 `preValue`（base64）与 `codeText`（文件名）。
///
/// 对齐源 `PropertyItems.ImagePick` 的单事务语义（选择图片 = 一个撤销项同时更新两字段）。
/// 仅单选组件可写；多选/纸张态返回业务错误。
///
/// 形参 `doc`：设计器文档（可写）；
/// 形参 `selection`：设计器选中集；
/// 形参 `base64`：图片 base64 数据（写入 `preValue`）；
/// 形参 `file_name`：图片文件名（写入 `codeText`）。
pub fn apply_image_pick(
    doc: &mut DesignerDoc,
    selection: &DesignerSelection,
    base64: &str,
    file_name: &str,
) -> Result<bool, AppError> {
    let indices = selected_indices(doc, selection);
    let [index] = indices.as_slice() else {
        return Err(business_error("图片数据仅支持单选组件写入"));
    };
    let Some(model) = doc.models.get_mut(*index) else {
        return Err(business_error("组件不存在"));
    };
    let data_changed = write_option(&mut model.pre_value, Some(base64.to_owned()));
    let name_changed = write_option(&mut model.code_text, Some(file_name.to_owned()));
    Ok(data_changed || name_changed)
}

/// 构造业务错误（用户可见中文提示）。
///
/// 形参 `message`：中文提示文本。
fn business_error(message: impl Into<String>) -> AppError {
    AppError::business(BusinessCode::BusinessError, message)
}

#[cfg(test)]
mod tests {
    use ol_core::error::AppError;
    use ol_core::print::model::{
        ModelParameter, PanelDataSource, PanelDataset, PanelField, PrintAttribute, PrintModel,
        PrintPanel,
    };

    use super::{
        ALIGN9, ARROW_DIRECTIONS, BARCODE_FORMATS, BatchAction, CHARSET_SUGGESTIONS, FONT_FAMILIES,
        FxGroup, PropertyCategory, PropertyItem, PropertyValue, PropertyValueType, QR_FORMATS,
        SHAPE_TYPES, SYSTEM_VARIABLES, apply_image_pick, apply_property, available_barcode_formats,
        fx_field_groups, fx_token, insert_fx_placeholder, insert_fx_token, items_for,
    };
    use crate::designer::commands::AlignAction;
    use crate::designer::context::{DesignerContext, DesignerSelection};
    use crate::designer::model::DesignerDoc;

    /// 基础分组属性名（所有 classify 均派生）。
    const BASE_LABELS: [&str; 8] = ["控件名", "可打印", "X", "Y", "宽", "高", "旋转", "固定控件"];
    /// 外观分组属性名。
    const APPEARANCE_LABELS: [&str; 5] = ["背景色", "边框", "边框宽度", "边框颜色", "实线"];
    /// 文本分组属性名。
    const TEXT_LABELS: [&str; 9] = [
        "字体",
        "字号",
        "加粗",
        "斜体",
        "下划线",
        "颜色",
        "水平对齐",
        "垂直对齐",
        "字间距",
    ];

    /// 构造纸张模型。
    ///
    /// 形参 `width`：纸张宽度（mm）；
    /// 形参 `height`：纸张高度（mm）。
    fn paper(width: i32, height: i32) -> PrintModel {
        PrintModel {
            classify: Some("paper".to_owned()),
            width,
            height,
            ..PrintModel::default()
        }
    }

    /// 构造设计器文档（面板纸张宽高镜像同步）。
    ///
    /// 形参 `models`：纸张之外的组件；
    /// 形参 `width`：纸张宽度（mm）；
    /// 形参 `height`：纸张高度（mm）。
    fn doc_with(models: Vec<PrintModel>, width: i32, height: i32) -> DesignerDoc {
        let mut panel = PrintPanel {
            paper_width: width as f32,
            paper_height: height as f32,
            ..PrintPanel::default()
        };
        panel.model_list = Some(models.clone());
        DesignerDoc {
            panel,
            paper: paper(width, height),
            models,
        }
    }

    /// 构造指定 classify 的组件（默认 30×10mm）。
    ///
    /// 形参 `classify`：组件分类。
    fn model(classify: &str) -> PrintModel {
        PrintModel {
            classify: Some(classify.to_owned()),
            title: Some(classify.to_owned()),
            width: 30,
            height: 10,
            ..PrintModel::default()
        }
    }

    /// 以组件下标构造选中集（经上下文保证与运行期同一过滤语义）。
    ///
    /// 形参 `doc`：设计器文档；
    /// 形参 `indices`：组件下标序列。
    fn select_models(doc: &DesignerDoc, indices: &[usize]) -> DesignerSelection {
        let mut ctx = DesignerContext::new(doc.clone());
        ctx.set_model_selection(indices.iter().copied());
        ctx.selection().clone()
    }

    /// 构造纸张选中的选中集。
    ///
    /// 形参 `doc`：设计器文档。
    fn select_paper(doc: &DesignerDoc) -> DesignerSelection {
        let mut ctx = DesignerContext::new(doc.clone());
        ctx.select_paper();
        ctx.selection().clone()
    }

    /// 按显示序拍平属性组为属性名列表。
    ///
    /// 形参 `groups`：属性组列表。
    fn labels(groups: &[super::PropertyGroup]) -> Vec<String> {
        groups
            .iter()
            .flat_map(|group| group.items.iter())
            .map(|item| item.label.clone())
            .collect()
    }

    /// 按属性键查找属性项。
    ///
    /// 形参 `groups`：属性组列表；
    /// 形参 `key`：属性键。
    fn item_by_key<'a>(groups: &'a [super::PropertyGroup], key: &str) -> &'a PropertyItem {
        groups
            .iter()
            .flat_map(|group| group.items.iter())
            .find(|item| item.key == key)
            .unwrap_or_else(|| panic!("缺少属性项：{key}"))
    }

    /// 按属性键执行写回。
    ///
    /// 形参 `doc`：设计器文档；
    /// 形参 `selection`：选中集；
    /// 形参 `key`：属性键；
    /// 形参 `value`：新值。
    fn apply(
        doc: &mut DesignerDoc,
        selection: &DesignerSelection,
        key: &str,
        value: PropertyValue,
    ) -> Result<bool, AppError> {
        apply_property(doc, selection, key, value)
    }

    /// 拼接属性名清单。
    ///
    /// 形参 `parts`：多个属性名切片。
    fn concat(parts: &[&[&str]]) -> Vec<String> {
        parts
            .iter()
            .flat_map(|part| part.iter())
            .map(|name| (*name).to_owned())
            .collect()
    }

    /// 返回 classify 的期望属性名清单（对齐源 PropertyItemsTest 的定义表）。
    ///
    /// 形参 `classify`：组件分类。
    fn expected_labels(classify: &str) -> Vec<String> {
        match classify {
            "text" | "varText" => {
                concat(&[&BASE_LABELS, &["内容"], &APPEARANCE_LABELS, &TEXT_LABELS])
            }
            "barcode" => concat(&[
                &BASE_LABELS,
                &[
                    "内容",
                    "码制",
                    "码宽",
                    "码高",
                    "文字字号",
                    "文字字体",
                    "文字对齐",
                ],
            ]),
            "qrcode" => concat(&[&BASE_LABELS, &["内容", "码制", "容错等级", "码宽", "码高"]]),
            "box" | "circleRectangle" | "circle" | "ellipse" | "triangle" | "diamond" => {
                concat(&[&BASE_LABELS, &["形状类型"], &APPEARANCE_LABELS])
            }
            "line" => concat(&[&BASE_LABELS, &["方向", "线条颜色", "线条宽度", "实线"]]),
            "arrow" => concat(&[&BASE_LABELS, &["方向", "线条颜色", "线条宽度"]]),
            "image" => concat(&[&BASE_LABELS, &["内容", "图片数据"]]),
            "table" => concat(&[
                &BASE_LABELS,
                &APPEARANCE_LABELS,
                &["表头高度", "表头重复", "首页隐藏表头", "底部不打印高度"],
            ]),
            "checkbox" => concat(&[&BASE_LABELS, &["选中", "对齐方式"]]),
            "richtext" => concat(&[&BASE_LABELS, &["内容", "标记类型"]]),
            "breakeLine" => concat(&[&BASE_LABELS, &["线条颜色", "线条宽度", "实线"]]),
            "chart" | "tablix" | "list" | "bandedlist" | "container" | "bullet" | "sparkline"
            | "tableofcontents" => concat(&[&BASE_LABELS, &["扩展属性"]]),
            _ => concat(&[&BASE_LABELS]),
        }
    }

    #[test]
    fn should_derive_source_property_sets_for_each_classify() {
        let all = [
            "text",
            "varText",
            "richtext",
            "line",
            "breakeLine",
            "arrow",
            "box",
            "circleRectangle",
            "circle",
            "ellipse",
            "triangle",
            "diamond",
            "checkbox",
            "barcode",
            "qrcode",
            "image",
            "table",
            "tablix",
            "list",
            "bandedlist",
            "container",
            "chart",
            "bullet",
            "sparkline",
            "tableofcontents",
        ];
        for classify in all {
            let doc = doc_with(vec![model(classify)], 60, 40);
            let selection = select_models(&doc, &[0]);
            let groups = items_for(&doc, &selection);
            let names = labels(&groups);
            assert_eq!(names, expected_labels(classify), "classify={classify}");
            // 分组限定在模型七组，且组内属性键不重复。
            for group in &groups {
                assert!(
                    matches!(
                        group.category,
                        PropertyCategory::Basic
                            | PropertyCategory::Appearance
                            | PropertyCategory::Text
                            | PropertyCategory::Barcode
                            | PropertyCategory::Image
                            | PropertyCategory::Line
                            | PropertyCategory::Advanced
                    ),
                    "classify={classify} 出现非模型分组：{:?}",
                    group.category
                );
            }
            let mut keys: Vec<&str> = groups
                .iter()
                .flat_map(|group| group.items.iter())
                .map(|item| item.key.as_str())
                .collect();
            keys.sort_unstable();
            keys.dedup();
            let total: usize = groups.iter().map(|group| group.items.len()).sum();
            assert_eq!(keys.len(), total, "classify={classify} 属性键重复");
            // 死字段（行高/fontEdit）不得暴露。
            for name in &names {
                assert!(!name.contains("行高"), "classify={classify} 暴露行高");
                assert!(
                    !name.contains("fontEdit"),
                    "classify={classify} 暴露 fontEdit"
                );
            }
        }
    }

    #[test]
    fn should_order_groups_and_items_like_source() {
        let doc = doc_with(vec![model("text")], 60, 40);
        let selection = select_models(&doc, &[0]);
        let groups = items_for(&doc, &selection);
        let categories: Vec<PropertyCategory> = groups.iter().map(|group| group.category).collect();
        assert_eq!(
            categories,
            [
                PropertyCategory::Basic,
                PropertyCategory::Appearance,
                PropertyCategory::Text
            ]
        );
        assert_eq!(
            labels(&groups),
            concat(&[&BASE_LABELS, &["内容"], &APPEARANCE_LABELS, &TEXT_LABELS])
        );
    }

    #[test]
    fn should_expose_catalog_constants_like_source() {
        assert_eq!(BARCODE_FORMATS.len(), 27);
        let mut unique: Vec<&str> = BARCODE_FORMATS.to_vec();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), 27, "码制不得重复");
        for value in [
            "CODE_128",
            "EAN_13",
            "UPC_A",
            "MSI/Plessey",
            "Standard 2 of 5",
            "CODE_39 Extended",
            "Royal Mail Customer Barcode",
            "USPS Intelligent Mail",
            "PDF_417",
            "AZTEC",
        ] {
            assert!(BARCODE_FORMATS.contains(&value), "缺少码制：{value}");
        }
        assert_eq!(available_barcode_formats(), &BARCODE_FORMATS);

        assert_eq!(QR_FORMATS, ["QR_CODE", "DATA_MATRIX", "PDF_417", "AZTEC"]);
        assert_eq!(
            SHAPE_TYPES,
            [
                "box",
                "circleRectangle",
                "circle",
                "ellipse",
                "triangle",
                "diamond"
            ]
        );
        assert_eq!(
            ARROW_DIRECTIONS,
            [
                "l-left",
                "l-right",
                "l-double",
                "p-left",
                "p-right",
                "p-double",
                "up-left",
                "up-right",
                "up-double",
                "down-left",
                "down-right",
                "down-double"
            ]
        );
        assert_eq!(
            ALIGN9,
            [
                "LeftTop",
                "CenterTop",
                "RightTop",
                "LeftMiddle",
                "CenterMiddle",
                "RightMiddle",
                "LeftBottom",
                "CenterBottom",
                "RightBottom"
            ]
        );
        assert_eq!(
            FONT_FAMILIES,
            [
                "SimSun",
                "SimHei",
                "KaiTi",
                "Microsoft YaHei",
                "Arial",
                "Consolas"
            ]
        );
        assert_eq!(CHARSET_SUGGESTIONS.len(), 7);
        assert_eq!(
            SYSTEM_VARIABLES,
            [
                ("currentPage", "当前页码"),
                ("totalPage", "总页数"),
                ("Page X of Y", "页码（第X页/共Y页）"),
                ("Date", "日期"),
                ("Time", "时间"),
                ("Datetime", "日期时间"),
                ("tableSort", "表格序号"),
            ]
        );
    }

    #[test]
    fn should_derive_combo_options_with_source_labels() {
        let doc = doc_with(vec![model("barcode"), model("qrcode")], 60, 40);
        let selection = select_models(&doc, &[0]);
        let groups = items_for(&doc, &selection);
        let format = item_by_key(&groups, "codeFormat");
        assert_eq!(format.value_type, PropertyValueType::Combo);
        assert_eq!(format.options.len(), 27);
        assert!(
            format
                .options
                .iter()
                .any(|option| option.value == "EAN_13" && option.label == "EAN-13")
        );
        let text_align = item_by_key(&groups, "barCodeFontPaddingType");
        assert_eq!(text_align.options.len(), 3);
        assert_eq!(
            text_align
                .options
                .iter()
                .map(|option| option.label.as_str())
                .collect::<Vec<_>>(),
            ["居中", "左对齐", "右对齐"]
        );

        let qr_doc = doc_with(vec![model("qrcode")], 60, 40);
        let qr_selection = select_models(&qr_doc, &[0]);
        let qr_groups = items_for(&qr_doc, &qr_selection);
        let qr_format = item_by_key(&qr_groups, "codeFormat");
        assert_eq!(qr_format.options.len(), 4);
        let level = item_by_key(&qr_groups, "qrErrorLevel");
        assert_eq!(level.options.len(), 4);
        assert_eq!(
            level
                .options
                .iter()
                .map(|option| option.value.as_str())
                .collect::<Vec<_>>(),
            ["L", "M", "Q", "H"]
        );

        let text_doc = doc_with(vec![model("text")], 60, 40);
        let text_selection = select_models(&text_doc, &[0]);
        let text_groups = items_for(&text_doc, &text_selection);
        let font = item_by_key(&text_groups, "fontFamily");
        assert!(font.combo_editable);
        assert_eq!(font.options.len(), 6);
        let paper_selection = select_paper(&text_doc);
        let paper_groups = items_for(&text_doc, &paper_selection);
        let charset = item_by_key(&paper_groups, "charSet");
        assert!(charset.combo_editable);
        assert_eq!(charset.options.len(), 7);
    }

    #[test]
    fn should_read_paper_groups_with_print_defaults() {
        let doc = doc_with(Vec::new(), 100, 150);
        let selection = select_paper(&doc);
        let groups = items_for(&doc, &selection);
        let categories: Vec<PropertyCategory> = groups.iter().map(|group| group.category).collect();
        assert_eq!(
            categories,
            [PropertyCategory::Panel, PropertyCategory::Print]
        );
        assert_eq!(
            labels(&groups),
            [
                "宽",
                "高",
                "背景色",
                "网格显示",
                "网格大小",
                "字符集",
                "纸张缩放",
                "打印份数",
                "纸张宽度",
                "纸张高度",
                "左边距",
                "右边距",
                "上边距",
                "下边距",
                "列数",
                "行数",
                "列间距",
                "行间距",
                "打印方向"
            ]
        );
        assert_eq!(
            item_by_key(&groups, "width").value,
            PropertyValue::Integer(100)
        );
        assert_eq!(
            item_by_key(&groups, "height").value,
            PropertyValue::Integer(150)
        );
        assert_eq!(
            item_by_key(&groups, "printCopyNum").value,
            PropertyValue::Integer(1)
        );
        assert_eq!(
            item_by_key(&groups, "printPaperWidth").value,
            PropertyValue::Float(100.0)
        );
        assert_eq!(
            item_by_key(&groups, "printPaperHeight").value,
            PropertyValue::Float(150.0)
        );
        assert_eq!(
            item_by_key(&groups, "printOrientation").value,
            PropertyValue::Text("p".to_owned())
        );
        // 空选中（未选纸张）同样显示纸张属性组。
        let empty_groups = items_for(&doc, &DesignerSelection::new());
        assert_eq!(labels(&empty_groups), labels(&groups));
    }

    #[test]
    fn should_read_existing_print_attribute_values() {
        let mut doc = doc_with(Vec::new(), 60, 40);
        doc.panel.print_attribute = Some(PrintAttribute {
            print_copy_num: Some(4),
            print_paper_width: Some(80.0),
            print_paper_height: Some(45.0),
            print_orientation: Some("landscape".to_owned()),
            print_paper_col_num: Some(2),
            ..PrintAttribute::default()
        });
        let selection = select_paper(&doc);
        let groups = items_for(&doc, &selection);
        assert_eq!(
            item_by_key(&groups, "printCopyNum").value,
            PropertyValue::Integer(4)
        );
        assert_eq!(
            item_by_key(&groups, "printPaperWidth").value,
            PropertyValue::Float(80.0)
        );
        assert_eq!(
            item_by_key(&groups, "printOrientation").value,
            PropertyValue::Text("landscape".to_owned())
        );
        assert_eq!(
            item_by_key(&groups, "printPaperColNum").value,
            PropertyValue::Integer(2)
        );
        // 历史值 "0"/"portrait" 按引擎口径回填横向，空值回填纵向。
        for (value, expected) in [
            (Some("0"), "landscape"),
            (Some("portrait"), "landscape"),
            (Some("P"), "p"),
            (Some(" "), "p"),
            (None, "p"),
        ] {
            doc.panel.print_attribute = Some(PrintAttribute {
                print_orientation: value.map(str::to_owned),
                ..PrintAttribute::default()
            });
            let groups = items_for(&doc, &selection);
            assert_eq!(
                item_by_key(&groups, "printOrientation").value,
                PropertyValue::Text(expected.to_owned()),
                "orientation={value:?}"
            );
        }
    }

    #[test]
    fn should_apply_paper_properties_and_sync_mirror() {
        let mut doc = doc_with(Vec::new(), 60, 40);
        let selection = select_paper(&doc);

        assert!(
            apply(&mut doc, &selection, "width", PropertyValue::Integer(80)).expect("宽度写回")
        );
        assert_eq!(doc.paper.width, 80);
        assert_eq!(doc.panel.paper_width, 80.0);
        assert!(
            !apply(&mut doc, &selection, "width", PropertyValue::Integer(80)).expect("等值写回"),
            "等值写入不产生变化"
        );

        assert!(
            apply(
                &mut doc,
                &selection,
                "height",
                PropertyValue::Text("45".to_owned())
            )
            .expect("高度写回")
        );
        assert_eq!((doc.paper.height, doc.panel.paper_height), (45, 45.0));

        assert!(
            apply(
                &mut doc,
                &selection,
                "bgColor",
                PropertyValue::Text("#123456".to_owned())
            )
            .expect("背景色写回")
        );
        assert_eq!(doc.panel.bg_color.as_deref(), Some("#123456"));

        assert!(
            apply(&mut doc, &selection, "gridShow", PropertyValue::Bool(true)).expect("网格显示")
        );
        assert_eq!(doc.panel.grid_show, 1);
        assert!(
            !apply(&mut doc, &selection, "gridShow", PropertyValue::Bool(true)).expect("等值网格"),
        );
        assert!(
            apply(&mut doc, &selection, "gridSize", PropertyValue::Integer(10)).expect("网格大小")
        );
        assert_eq!(doc.panel.grid_size, 10);
        assert!(
            apply(
                &mut doc,
                &selection,
                "charSet",
                PropertyValue::Text("GBK".to_owned())
            )
            .expect("字符集")
        );
        assert_eq!(doc.panel.char_set.as_deref(), Some("GBK"));
        assert!(
            apply(
                &mut doc,
                &selection,
                "paperScale",
                PropertyValue::Integer(2)
            )
            .expect("纸张缩放")
        );
        assert_eq!(doc.panel.paper_scale, 2);
    }

    #[test]
    fn should_materialize_print_attribute_on_write() {
        let mut doc = doc_with(Vec::new(), 100, 150);
        let selection = select_paper(&doc);
        assert!(doc.panel.print_attribute.is_none());

        assert!(
            apply(
                &mut doc,
                &selection,
                "printCopyNum",
                PropertyValue::Integer(3)
            )
            .expect("份数写回")
        );
        let attr = doc.panel.print_attribute.clone().expect("打印属性已物化");
        assert_eq!(attr.print_copy_num, Some(3));
        assert_eq!(attr.print_paper_width, Some(100.0));
        assert_eq!(attr.print_paper_height, Some(150.0));
        assert_eq!(attr.print_left_margin, Some(0));
        assert_eq!(attr.print_right_margin, Some(0));
        assert_eq!(attr.print_top_margin, Some(0));
        assert_eq!(attr.print_bottom_margin, Some(0));
        assert_eq!(attr.print_paper_col_num, Some(1));
        assert_eq!(attr.print_paper_row_num, Some(1));
        assert_eq!(attr.print_paper_col_margin, Some(0));
        assert_eq!(attr.print_paper_row_margin, Some(0));
        assert_eq!(attr.print_orientation.as_deref(), Some("p"));

        assert!(
            !apply(
                &mut doc,
                &selection,
                "printCopyNum",
                PropertyValue::Integer(3)
            )
            .expect("等值份数")
        );
        assert!(
            apply(
                &mut doc,
                &selection,
                "printOrientation",
                PropertyValue::Text("landscape".to_owned())
            )
            .expect("方向写回")
        );
        assert_eq!(
            doc.panel
                .print_attribute
                .as_ref()
                .and_then(|attr| attr.print_orientation.as_deref()),
            Some("landscape")
        );
        assert!(
            apply(
                &mut doc,
                &selection,
                "printPaperWidth",
                PropertyValue::Float(80.0)
            )
            .expect("纸张宽度写回")
        );
        assert_eq!(
            doc.panel
                .print_attribute
                .as_ref()
                .and_then(|attr| attr.print_paper_width),
            Some(80.0)
        );
    }

    #[test]
    fn should_read_and_apply_text_model_properties() {
        let mut text = model("text");
        text.code_text = Some("<div>标题</div>".to_owned());
        let mut doc = doc_with(vec![text], 60, 40);
        let selection = select_models(&doc, &[0]);
        let groups = items_for(&doc, &selection);
        let content_item = item_by_key(&groups, "codeText");
        assert_eq!(content_item.value, PropertyValue::Text("标题".to_owned()));
        assert!(content_item.expression);
        assert_eq!(
            item_by_key(&groups, "width").value,
            PropertyValue::Integer(30)
        );
        assert_eq!(
            item_by_key(&groups, "rotate").value,
            PropertyValue::Text("0".to_owned())
        );
        assert_eq!(
            item_by_key(&groups, "needPrint").value,
            PropertyValue::Text("Y".to_owned())
        );

        assert!(
            apply(
                &mut doc,
                &selection,
                "codeText",
                PropertyValue::Text("正文".to_owned())
            )
            .expect("内容写回")
        );
        assert_eq!(doc.models[0].code_text.as_deref(), Some("<div>正文</div>"));
        assert_eq!(
            items_for(&doc, &selection)
                .iter()
                .flat_map(|group| group.items.iter())
                .find(|item| item.key == "codeText")
                .map(|item| item.value.clone()),
            Some(PropertyValue::Text("正文".to_owned()))
        );

        assert!(
            apply(
                &mut doc,
                &selection,
                "rotate",
                PropertyValue::Text("180".to_owned())
            )
            .expect("旋转写回")
        );
        assert_eq!(doc.models[0].rotate, 180);
        assert!(
            apply(
                &mut doc,
                &selection,
                "needPrint",
                PropertyValue::Text("N".to_owned())
            )
            .expect("可打印写回")
        );
        assert_eq!(doc.models[0].need_print.as_deref(), Some("N"));
        assert!(
            apply(
                &mut doc,
                &selection,
                "isFix",
                PropertyValue::Text("Y".to_owned())
            )
            .expect("固定写回")
        );
        assert_eq!(doc.models[0].is_fix, 1);
        assert!(
            apply(
                &mut doc,
                &selection,
                "title",
                PropertyValue::Text("改名".to_owned())
            )
            .expect("控件名")
        );
        assert_eq!(doc.models[0].title.as_deref(), Some("改名"));
    }

    #[test]
    fn should_fallback_text_content_to_title_when_code_text_empty() {
        let mut text = model("text");
        text.title = Some("标题".to_owned());
        text.code_text = None;
        let doc = doc_with(vec![text], 60, 40);
        let selection = select_models(&doc, &[0]);
        let groups = items_for(&doc, &selection);
        assert_eq!(
            item_by_key(&groups, "codeText").value,
            PropertyValue::Text("标题".to_owned())
        );
    }

    #[test]
    fn should_apply_shape_classify_and_reject_unknown_shape() {
        let mut doc = doc_with(vec![model("box")], 60, 40);
        let selection = select_models(&doc, &[0]);
        let groups = items_for(&doc, &selection);
        assert_eq!(
            item_by_key(&groups, "classify").value,
            PropertyValue::Text("box".to_owned())
        );
        assert!(
            apply(
                &mut doc,
                &selection,
                "classify",
                PropertyValue::Text("circle".to_owned())
            )
            .expect("形状切换")
        );
        assert_eq!(doc.models[0].classify.as_deref(), Some("circle"));

        let error = apply(
            &mut doc,
            &selection,
            "classify",
            PropertyValue::Text("star".to_owned()),
        )
        .expect_err("未知形状应失败");
        assert!(error.to_string().contains("形状类型"));
        assert_eq!(doc.models[0].classify.as_deref(), Some("circle"));
    }

    #[test]
    fn should_read_and_apply_appearance_and_font_properties() {
        let mut text = model("text");
        text.background = Some("#00ff00".to_owned());
        text.font_color = Some("#ff0000".to_owned());
        text.font_size = 12.0;
        let mut doc = doc_with(vec![text], 60, 40);
        let selection = select_models(&doc, &[0]);
        let groups = items_for(&doc, &selection);
        assert_eq!(
            item_by_key(&groups, "background").value,
            PropertyValue::Color(Some("#00FF00".to_owned())),
            "颜色读取归一为 #RRGGBB"
        );
        assert_eq!(
            item_by_key(&groups, "fontSize").value,
            PropertyValue::Float(12.0)
        );

        assert!(
            apply(
                &mut doc,
                &selection,
                "background",
                PropertyValue::Text("#123456".to_owned())
            )
            .expect("背景色")
        );
        assert_eq!(doc.models[0].background.as_deref(), Some("#123456"));
        assert!(
            !apply(
                &mut doc,
                &selection,
                "background",
                PropertyValue::Text("#123456".to_owned())
            )
            .expect("等值背景色")
        );
        assert!(
            apply(
                &mut doc,
                &selection,
                "fontColor",
                PropertyValue::Color(Some("#ABCDEF".to_owned()))
            )
            .expect("字体颜色")
        );
        assert_eq!(doc.models[0].font_color.as_deref(), Some("#ABCDEF"));
        assert!(
            apply(
                &mut doc,
                &selection,
                "fontSize",
                PropertyValue::Text("14.5".to_owned())
            )
            .expect("字号")
        );
        assert_eq!(doc.models[0].font_size, 14.5);
        assert!(apply(&mut doc, &selection, "fontBold", PropertyValue::Bool(true)).expect("加粗"));
        assert!(doc.models[0].font_bold);
        assert!(
            apply(
                &mut doc,
                &selection,
                "fontAlign",
                PropertyValue::Text("right".to_owned())
            )
            .expect("水平对齐")
        );
        assert_eq!(doc.models[0].font_align.as_deref(), Some("right"));
        assert!(
            apply(
                &mut doc,
                &selection,
                "fontVAlign",
                PropertyValue::Text("center".to_owned())
            )
            .expect("垂直对齐")
        );
        assert_eq!(doc.models[0].font_v_align.as_deref(), Some("center"));
        assert!(
            apply(
                &mut doc,
                &selection,
                "letterSpacing",
                PropertyValue::Float(1.5)
            )
            .expect("字间距")
        );
        assert_eq!(doc.models[0].letter_spacing, 1.5);
    }

    #[test]
    fn should_read_color_fallback_and_short_circuit_backfill() {
        // 新建 text：字体/边框颜色空值回退黑色，背景空值回退透明（对齐源 colorItem fallback）。
        let text = model("text");
        let mut doc = doc_with(vec![text], 60, 40);
        let selection = select_models(&doc, &[0]);
        let groups = items_for(&doc, &selection);
        assert_eq!(
            item_by_key(&groups, "fontColor").value,
            PropertyValue::Color(Some("#000000".to_owned()))
        );
        assert_eq!(
            item_by_key(&groups, "borderColor").value,
            PropertyValue::Color(Some("#000000".to_owned()))
        );
        assert_eq!(
            item_by_key(&groups, "background").value,
            PropertyValue::Color(None)
        );

        // 颜色控件以回退色初始化后回填同值：不写模型、不产生撤销项。
        assert!(
            !apply(
                &mut doc,
                &selection,
                "fontColor",
                PropertyValue::Text("#000000".to_owned())
            )
            .expect("回填字体回退色")
        );
        assert_eq!(doc.models[0].font_color, None);
        assert!(
            !apply(
                &mut doc,
                &selection,
                "borderColor",
                PropertyValue::Color(Some("#000000".to_owned()))
            )
            .expect("回填边框回退色")
        );
        assert_eq!(doc.models[0].border_color, None);
        assert!(
            !apply(
                &mut doc,
                &selection,
                "background",
                PropertyValue::Color(None)
            )
            .expect("回填透明背景")
        );
        assert_eq!(doc.models[0].background, None);

        // 非法存色同样按回退色显示：提交回退色不写回（保留原非法文本）。
        doc.models[0].font_color = Some("red".to_owned());
        doc.models[0].background = Some("bogus".to_owned());
        let groups = items_for(&doc, &selection);
        assert_eq!(
            item_by_key(&groups, "fontColor").value,
            PropertyValue::Color(Some("#000000".to_owned()))
        );
        assert_eq!(
            item_by_key(&groups, "background").value,
            PropertyValue::Color(None)
        );
        assert!(
            !apply(
                &mut doc,
                &selection,
                "fontColor",
                PropertyValue::Color(Some("#000000".to_owned()))
            )
            .expect("非法字体色回退短路")
        );
        assert_eq!(doc.models[0].font_color.as_deref(), Some("red"));

        // 线条颜色（与箭头共用 borderColor）空值回退黑色。
        let mut line = model("line");
        line.border_color = None;
        let mut line_doc = doc_with(vec![line], 60, 40);
        let line_selection = select_models(&line_doc, &[0]);
        let line_groups = items_for(&line_doc, &line_selection);
        assert_eq!(
            item_by_key(&line_groups, "borderColor").value,
            PropertyValue::Color(Some("#000000".to_owned()))
        );
        assert!(
            !apply(
                &mut line_doc,
                &line_selection,
                "borderColor",
                PropertyValue::Text("#000000".to_owned())
            )
            .expect("线条回退短路")
        );
        assert_eq!(line_doc.models[0].border_color, None);

        // 纸张背景色空值回退透明。
        let paper_doc = doc_with(Vec::new(), 60, 40);
        let paper_selection = select_paper(&paper_doc);
        let paper_groups = items_for(&paper_doc, &paper_selection);
        assert_eq!(
            item_by_key(&paper_groups, "bgColor").value,
            PropertyValue::Color(None)
        );

        // 上下文层：回填同值不产生撤销项与脏标记（对齐源属性回填测试）。
        let mut ctx = DesignerContext::new(doc_with(vec![model("text")], 60, 40));
        ctx.select_model_only(0);
        assert!(
            !ctx.apply_property("fontColor", PropertyValue::Text("#000000".to_owned()))
                .expect("上下文回填字体回退色")
        );
        assert_eq!(ctx.state().history.undo_len(), 0);
        assert!(!ctx.is_dirty());
    }

    #[test]
    fn should_normalize_enum_fallbacks_on_read() {
        let mut barcode = model("barcode");
        barcode.rotate = 45;
        barcode.need_print = None;
        barcode.is_fix = 3;
        let qr = model("qrcode");
        let mut line = model("line");
        line.code_format = Some("diagonal".to_owned());
        let mut arrow = model("arrow");
        arrow.code_format = None;
        let mut text = model("text");
        text.font_align = None;
        text.font_v_align = Some("middle".to_owned());
        let doc = doc_with(vec![barcode, qr, line, arrow, text], 60, 40);

        let barcode_groups = items_for(&doc, &select_models(&doc, &[0]));
        assert_eq!(
            item_by_key(&barcode_groups, "codeFormat").value,
            PropertyValue::Text("CODE_128".to_owned())
        );
        assert_eq!(
            item_by_key(&barcode_groups, "rotate").value,
            PropertyValue::Text("0".to_owned())
        );
        assert_eq!(
            item_by_key(&barcode_groups, "needPrint").value,
            PropertyValue::Text("Y".to_owned())
        );
        assert_eq!(
            item_by_key(&barcode_groups, "isFix").value,
            PropertyValue::Text("Y".to_owned())
        );

        let qr_groups = items_for(&doc, &select_models(&doc, &[1]));
        assert_eq!(
            item_by_key(&qr_groups, "codeFormat").value,
            PropertyValue::Text("QR_CODE".to_owned())
        );
        assert_eq!(
            item_by_key(&qr_groups, "qrErrorLevel").value,
            PropertyValue::Text("Q".to_owned())
        );

        let line_groups = items_for(&doc, &select_models(&doc, &[2]));
        assert_eq!(
            item_by_key(&line_groups, "codeFormat").value,
            PropertyValue::Text("l".to_owned())
        );
        let arrow_groups = items_for(&doc, &select_models(&doc, &[3]));
        assert_eq!(
            item_by_key(&arrow_groups, "codeFormat").value,
            PropertyValue::Text("l-right".to_owned())
        );
        let text_groups = items_for(&doc, &select_models(&doc, &[4]));
        assert_eq!(
            item_by_key(&text_groups, "fontAlign").value,
            PropertyValue::Text("left".to_owned())
        );
        assert_eq!(
            item_by_key(&text_groups, "fontVAlign").value,
            PropertyValue::Text("top".to_owned())
        );
    }

    #[test]
    fn should_apply_barcode_and_qrcode_fields() {
        let mut doc = doc_with(vec![model("barcode"), model("qrcode")], 60, 40);
        let barcode_selection = select_models(&doc, &[0]);
        assert!(
            apply(
                &mut doc,
                &barcode_selection,
                "codeFormat",
                PropertyValue::Text("EAN_13".to_owned())
            )
            .expect("码制")
        );
        assert_eq!(doc.models[0].code_format.as_deref(), Some("EAN_13"));
        assert!(
            apply(
                &mut doc,
                &barcode_selection,
                "codeWidth",
                PropertyValue::Integer(50)
            )
            .expect("码宽")
        );
        assert_eq!(doc.models[0].code_width, 50);
        assert!(
            apply(
                &mut doc,
                &barcode_selection,
                "qrCodeTextFont",
                PropertyValue::Text("Arial".to_owned())
            )
            .expect("文字字体")
        );
        assert_eq!(doc.models[0].qr_code_text_font.as_deref(), Some("Arial"));
        assert!(
            apply(
                &mut doc,
                &barcode_selection,
                "barCodeFontPaddingType",
                PropertyValue::Text("2".to_owned())
            )
            .expect("文字对齐")
        );
        assert_eq!(doc.models[0].bar_code_font_padding_type, 2);
        let error = apply(
            &mut doc,
            &barcode_selection,
            "codeFormat",
            PropertyValue::Text("NOPE".to_owned()),
        )
        .expect_err("未知码制应失败");
        assert!(error.to_string().contains("码制"));
        assert_eq!(doc.models[0].code_format.as_deref(), Some("EAN_13"));

        let qr_selection = select_models(&doc, &[1]);
        assert!(
            apply(
                &mut doc,
                &qr_selection,
                "codeFormat",
                PropertyValue::Text("DATA_MATRIX".to_owned())
            )
            .expect("二维码码制")
        );
        assert_eq!(doc.models[1].code_format.as_deref(), Some("DATA_MATRIX"));
        let error = apply(
            &mut doc,
            &qr_selection,
            "codeFormat",
            PropertyValue::Text("CODE_128".to_owned()),
        )
        .expect_err("二维码不接受一维码制");
        assert!(error.to_string().contains("码制"));
        assert!(
            apply(
                &mut doc,
                &qr_selection,
                "qrErrorLevel",
                PropertyValue::Text("H".to_owned())
            )
            .expect("容错等级")
        );
        assert_eq!(doc.models[1].qr_error_level.as_deref(), Some("H"));
        assert!(
            apply(
                &mut doc,
                &qr_selection,
                "codeHeight",
                PropertyValue::Integer(40)
            )
            .expect("码高")
        );
        assert_eq!(doc.models[1].code_height, 40);
    }

    #[test]
    fn should_apply_table_checkbox_richtext_and_ext_props() {
        let mut table = model("table");
        table.pre_value = Some("8".to_owned());
        table.ext_props = Some(Default::default());
        let mut checkbox = model("checkbox");
        checkbox.ext_props = Some([("unknown".to_owned(), "keep".to_owned())].into());
        let mut richtext = model("richtext");
        richtext.ext_props = Some(Default::default());
        let mut chart = model("chart");
        chart.ext_props = Some([("chartType".to_owned(), "bar".to_owned())].into());
        let mut doc = doc_with(vec![table, checkbox, richtext, chart], 60, 40);

        let table_selection = select_models(&doc, &[0]);
        let table_groups = items_for(&doc, &table_selection);
        assert_eq!(
            item_by_key(&table_groups, "headerHeight").value,
            PropertyValue::Integer(8)
        );
        assert!(
            apply(
                &mut doc,
                &table_selection,
                "headerHeight",
                PropertyValue::Text("50".to_owned())
            )
            .expect("表头高度")
        );
        assert_eq!(doc.models[0].pre_value.as_deref(), Some("50"));
        assert!(
            apply(
                &mut doc,
                &table_selection,
                "tableHeadFix",
                PropertyValue::Bool(true)
            )
            .expect("表头重复")
        );
        assert_eq!(doc.panel.table_head_fix, 1);
        assert!(
            apply(
                &mut doc,
                &table_selection,
                "firstPageTableHeadHidden",
                PropertyValue::Bool(true)
            )
            .expect("首页隐藏")
        );
        assert_eq!(doc.panel.first_page_table_head_hidden, 1);
        assert!(
            apply(
                &mut doc,
                &table_selection,
                "tableNotPrintHeight",
                PropertyValue::Integer(5)
            )
            .expect("底部不打印高度")
        );
        assert_eq!(doc.panel.table_not_print_height, Some(5));
        assert_eq!(
            doc.models[0].ext_props,
            Some(Default::default()),
            "表格行写回不得触碰 extProps"
        );

        let checkbox_selection = select_models(&doc, &[1]);
        assert!(
            apply(
                &mut doc,
                &checkbox_selection,
                "checked",
                PropertyValue::Bool(true)
            )
            .expect("选中")
        );
        assert_eq!(
            doc.models[1]
                .ext_props
                .as_ref()
                .and_then(|props| props.get("checked"))
                .map(String::as_str),
            Some("true")
        );
        assert!(
            apply(
                &mut doc,
                &checkbox_selection,
                "checkAlignment",
                PropertyValue::Text("LeftTop".to_owned())
            )
            .expect("对齐方式")
        );
        assert_eq!(
            doc.models[1]
                .ext_props
                .as_ref()
                .and_then(|props| props.get("checkAlignment"))
                .map(String::as_str),
            Some("LeftTop")
        );
        assert_eq!(
            doc.models[1]
                .ext_props
                .as_ref()
                .and_then(|props| props.get("unknown"))
                .map(String::as_str),
            Some("keep"),
            "结构化扩展属性写入保留未知键"
        );

        let richtext_selection = select_models(&doc, &[2]);
        assert!(
            apply(
                &mut doc,
                &richtext_selection,
                "markupType",
                PropertyValue::Text("HTML".to_owned())
            )
            .expect("标记类型")
        );
        assert_eq!(
            doc.models[2]
                .ext_props
                .as_ref()
                .and_then(|props| props.get("markupType"))
                .map(String::as_str),
            Some("HTML")
        );

        let chart_selection = select_models(&doc, &[3]);
        let chart_groups = items_for(&doc, &chart_selection);
        assert!(
            item_by_key(&chart_groups, "extProps")
                .value
                .eq(&PropertyValue::Text("{\"chartType\":\"bar\"}".to_owned()))
        );
        assert!(
            apply(
                &mut doc,
                &chart_selection,
                "extProps",
                PropertyValue::Text("{\"chartType\":\"line\"}".to_owned())
            )
            .expect("扩展属性")
        );
        assert_eq!(
            doc.models[3]
                .ext_props
                .as_ref()
                .and_then(|props| props.get("chartType"))
                .map(String::as_str),
            Some("line")
        );
        let kept = doc.models[3].ext_props.clone();
        assert!(
            !apply(
                &mut doc,
                &chart_selection,
                "extProps",
                PropertyValue::Text("{not-json".to_owned())
            )
            .expect("非法 JSON 保持原值")
        );
        assert_eq!(doc.models[3].ext_props, kept);
    }

    #[test]
    fn should_parse_ext_props_scalars_like_jackson() {
        let mut chart = model("chart");
        chart.ext_props = Some(Default::default());
        let mut doc = doc_with(vec![chart], 60, 40);
        let selection = select_models(&doc, &[0]);

        assert!(
            apply(
                &mut doc,
                &selection,
                "extProps",
                PropertyValue::Text("{\"a\":1,\"b\":true,\"c\":\"x\",\"d\":1e3}".to_owned())
            )
            .expect("标量扩展属性应写回")
        );
        let props = doc.models[0].ext_props.clone().expect("属性袋存在");
        assert_eq!(props.get("a").map(String::as_str), Some("1"));
        assert_eq!(props.get("b").map(String::as_str), Some("true"));
        assert_eq!(props.get("c").map(String::as_str), Some("x"));
        assert_eq!(
            props.get("d").map(String::as_str),
            Some("1e3"),
            "数字按源词法保留（不归一为 1000.0）"
        );
        let groups = items_for(&doc, &selection);
        assert_eq!(
            item_by_key(&groups, "extProps").value,
            PropertyValue::Text(
                "{\"a\":\"1\",\"b\":\"true\",\"c\":\"x\",\"d\":\"1e3\"}".to_owned()
            )
        );

        // null 值：源 Jackson 可读入 null 项，但 BTreeMap<String,String> 无法表达 → 整袋保持原值。
        let kept = doc.models[0].ext_props.clone();
        assert!(
            !apply(
                &mut doc,
                &selection,
                "extProps",
                PropertyValue::Text("{\"a\":null}".to_owned())
            )
            .expect("null 值整袋保持原值")
        );
        assert_eq!(doc.models[0].ext_props, kept);

        // 嵌套对象/数组：整袋保持原值。
        for json in ["{\"a\":{\"b\":1}}", "{\"a\":[1]}"] {
            assert!(
                !apply(
                    &mut doc,
                    &selection,
                    "extProps",
                    PropertyValue::Text(json.to_owned())
                )
                .expect("嵌套值整袋保持原值"),
                "json={json}"
            );
            assert_eq!(doc.models[0].ext_props, kept, "json={json}");
        }
    }

    #[test]
    fn should_apply_image_pick_atomically() {
        let mut image = model("image");
        image.code_text = Some("old.png".to_owned());
        image.pre_value = Some("old".to_owned());
        let mut doc = doc_with(vec![image], 60, 40);
        let selection = select_models(&doc, &[0]);

        assert!(apply_image_pick(&mut doc, &selection, "QUJD", "new.png").expect("图片选择应成功"));
        assert_eq!(doc.models[0].pre_value.as_deref(), Some("QUJD"));
        assert_eq!(doc.models[0].code_text.as_deref(), Some("new.png"));
        assert!(
            !apply_image_pick(&mut doc, &selection, "QUJD", "new.png").expect("等值图片选择应成功"),
            "等值选择不产生变化"
        );

        let paper_selection = select_paper(&doc);
        let error = apply_image_pick(&mut doc, &paper_selection, "QUJD", "new.png")
            .expect_err("纸张态不可写图片数据");
        assert!(error.to_string().contains("图片数据"));
    }

    #[test]
    fn should_apply_image_pick_through_context_as_single_undo() {
        let mut image = model("image");
        image.code_text = Some("old.png".to_owned());
        let mut ctx = DesignerContext::new(doc_with(vec![image], 60, 40));
        ctx.select_model_only(0);

        assert!(
            ctx.apply_image_pick("QUJD", "new.png")
                .expect("上下文图片选择应成功")
        );
        assert_eq!(ctx.doc().models[0].pre_value.as_deref(), Some("QUJD"));
        assert_eq!(ctx.doc().models[0].code_text.as_deref(), Some("new.png"));
        assert_eq!(ctx.state().history.undo_len(), 1, "选图只产生一个撤销项");

        assert!(ctx.undo().expect("撤销应成功"));
        assert_eq!(ctx.doc().models[0].pre_value, None);
        assert_eq!(ctx.doc().models[0].code_text.as_deref(), Some("old.png"));
    }

    #[test]
    fn should_read_and_apply_batch_properties() {
        let mut a = model("text");
        a.need_print = Some("Y".to_owned());
        let mut b = model("barcode");
        b.need_print = Some("N".to_owned());
        let mut doc = doc_with(vec![a, b], 60, 40);
        let selection = select_models(&doc, &[0, 1]);
        let groups = items_for(&doc, &selection);
        assert_eq!(
            groups
                .iter()
                .map(|group| group.category)
                .collect::<Vec<_>>(),
            [PropertyCategory::Batch]
        );
        assert_eq!(
            labels(&groups),
            [
                "左对齐",
                "水平居中",
                "右对齐",
                "顶对齐",
                "垂直居中",
                "底对齐",
                "等宽",
                "等高",
                "批量删除",
                "可打印",
                "固定控件"
            ]
        );
        assert_eq!(
            item_by_key(&groups, "needPrint").value,
            PropertyValue::Text("Y".to_owned()),
            "混合值非全 N 显示 Y"
        );
        assert_eq!(
            item_by_key(&groups, "isFix").value,
            PropertyValue::Text("N".to_owned())
        );
        let left = item_by_key(&groups, "actionLeft");
        assert!(left.readonly);
        assert_eq!(left.action, Some(BatchAction::Align(AlignAction::Left)));
        assert_eq!(
            item_by_key(&groups, "actionDelete").action,
            Some(BatchAction::DeleteSelected)
        );

        assert!(
            apply(
                &mut doc,
                &selection,
                "needPrint",
                PropertyValue::Text("N".to_owned())
            )
            .expect("批量可打印")
        );
        assert_eq!(doc.models[0].need_print.as_deref(), Some("N"));
        assert_eq!(doc.models[1].need_print.as_deref(), Some("N"));
        assert!(
            !apply(
                &mut doc,
                &selection,
                "needPrint",
                PropertyValue::Text("N".to_owned())
            )
            .expect("等值批量可打印")
        );
        assert!(
            apply(
                &mut doc,
                &selection,
                "isFix",
                PropertyValue::Text("Y".to_owned())
            )
            .expect("批量固定")
        );
        assert_eq!((doc.models[0].is_fix, doc.models[1].is_fix), (1, 1));

        let error = apply(
            &mut doc,
            &selection,
            "actionLeft",
            PropertyValue::Bool(true),
        )
        .expect_err("动作项不可写回");
        assert!(matches!(error, AppError::Business(..)));
    }

    #[test]
    fn should_reject_invalid_values_without_touching_model() {
        let mut text = model("text");
        text.width = 30;
        text.font_size = 12.0;
        text.background = None;
        let mut doc = doc_with(vec![text], 60, 40);
        let selection = select_models(&doc, &[0]);

        for (key, value, needle) in [
            ("width", PropertyValue::Text("abc".to_owned()), "宽"),
            (
                "width",
                PropertyValue::Integer(i64::from(i32::MAX) + 1),
                "宽",
            ),
            // 源数值编辑器过滤器拒绝加号/前后空白/科学计数法/中间态。
            ("width", PropertyValue::Text("+1".to_owned()), "宽"),
            ("width", PropertyValue::Text(" 1".to_owned()), "宽"),
            ("width", PropertyValue::Text("1e3".to_owned()), "宽"),
            ("width", PropertyValue::Text("-".to_owned()), "宽"),
            ("fontSize", PropertyValue::Text("NaN".to_owned()), "字号"),
            ("fontSize", PropertyValue::Text("+1.5".to_owned()), "字号"),
            ("fontSize", PropertyValue::Text("1e3".to_owned()), "字号"),
            ("fontSize", PropertyValue::Text(".".to_owned()), "字号"),
            (
                "background",
                PropertyValue::Text("red".to_owned()),
                "背景色",
            ),
            ("fontBold", PropertyValue::Text("yes".to_owned()), "加粗"),
            (
                "fontAlign",
                PropertyValue::Text("middle".to_owned()),
                "水平对齐",
            ),
        ] {
            let error = apply(&mut doc, &selection, key, value).expect_err("非法值应失败");
            assert!(matches!(error, AppError::Business(..)));
            assert!(
                error.to_string().contains(needle),
                "错误提示应含属性名 {needle}：{error}"
            );
        }
        assert_eq!(doc.models[0].width, 30);
        assert_eq!(doc.models[0].font_size, 12.0);
        assert_eq!(doc.models[0].background, None);
        assert!(!doc.models[0].font_bold);

        // 未知键与打印方向非法值同样失败，且不得物化打印属性。
        let mut paper_doc = doc_with(Vec::new(), 60, 40);
        let paper_selection = select_paper(&paper_doc);
        let error = apply(
            &mut paper_doc,
            &paper_selection,
            "printOrientation",
            PropertyValue::Text("diagonal".to_owned()),
        )
        .expect_err("非法方向应失败");
        assert!(error.to_string().contains("打印方向"));
        assert!(paper_doc.panel.print_attribute.is_none());
        let error = apply(
            &mut paper_doc,
            &paper_selection,
            "nope",
            PropertyValue::Bool(true),
        )
        .expect_err("未知键应失败");
        assert!(error.to_string().contains("nope"));
    }

    #[test]
    fn should_short_circuit_equal_display_values_like_source() {
        // 混合批量：显示 Y（非全 N）时提交 Y 不归一化 N 成员（源 ModelPropertyItem 等值短路）。
        let mut a = model("text");
        a.need_print = Some("Y".to_owned());
        let mut b = model("text");
        b.need_print = Some("N".to_owned());
        let mut doc = doc_with(vec![a, b], 60, 40);
        let selection = select_models(&doc, &[0, 1]);
        assert!(
            !apply(
                &mut doc,
                &selection,
                "needPrint",
                PropertyValue::Text("Y".to_owned())
            )
            .expect("等值批量提交")
        );
        assert_eq!(
            doc.models[1].need_print.as_deref(),
            Some("N"),
            "等值显示不归一化批量成员"
        );

        // 未知码制显示回退 CODE_128：提交 CODE_128 不写回（保留原未知值）。
        let mut barcode = model("barcode");
        barcode.code_format = Some("XYZ".to_owned());
        let mut doc = doc_with(vec![barcode], 60, 40);
        let selection = select_models(&doc, &[0]);
        assert!(
            !apply(
                &mut doc,
                &selection,
                "codeFormat",
                PropertyValue::Text("CODE_128".to_owned())
            )
            .expect("等值码制提交")
        );
        assert_eq!(doc.models[0].code_format.as_deref(), Some("XYZ"));

        // 旋转 45° 显示 0°、null 标题/字体显示空串：同值提交均不写回。
        let mut text = model("text");
        text.rotate = 45;
        text.title = None;
        text.font_family = None;
        let mut doc = doc_with(vec![text], 60, 40);
        let selection = select_models(&doc, &[0]);
        assert!(
            !apply(
                &mut doc,
                &selection,
                "rotate",
                PropertyValue::Text("0".to_owned())
            )
            .expect("等值旋转提交")
        );
        assert_eq!(doc.models[0].rotate, 45);
        assert!(
            !apply(
                &mut doc,
                &selection,
                "title",
                PropertyValue::Text(String::new())
            )
            .expect("等值标题提交")
        );
        assert_eq!(doc.models[0].title, None);
        assert!(
            !apply(
                &mut doc,
                &selection,
                "fontFamily",
                PropertyValue::Text(String::new())
            )
            .expect("等值字体提交")
        );
        assert_eq!(doc.models[0].font_family, None);

        // 打印属性未物化：提交显示默认值（份数 1）不物化属性对象。
        let mut paper_doc = doc_with(Vec::new(), 60, 40);
        let paper_selection = select_paper(&paper_doc);
        assert!(
            !apply(
                &mut paper_doc,
                &paper_selection,
                "printCopyNum",
                PropertyValue::Integer(1)
            )
            .expect("等值份数提交")
        );
        assert!(paper_doc.panel.print_attribute.is_none());
    }

    #[test]
    fn should_parse_integer_and_float_from_text_inputs() {
        let mut doc = doc_with(vec![model("text")], 60, 40);
        let selection = select_models(&doc, &[0]);
        assert!(
            apply(
                &mut doc,
                &selection,
                "width",
                PropertyValue::Text("42".to_owned())
            )
            .expect("整型文本")
        );
        assert_eq!(doc.models[0].width, 42);
        assert!(
            apply(
                &mut doc,
                &selection,
                "width",
                PropertyValue::Text(String::new())
            )
            .expect("空串按 0")
        );
        assert_eq!(doc.models[0].width, 0);
        assert!(apply(&mut doc, &selection, "width", PropertyValue::Integer(7)).expect("整型值"));
        assert_eq!(doc.models[0].width, 7);
        assert!(
            apply(
                &mut doc,
                &selection,
                "fontSize",
                PropertyValue::Text("12.5".to_owned())
            )
            .expect("浮点文本")
        );
        assert_eq!(doc.models[0].font_size, 12.5);
        assert!(
            apply(
                &mut doc,
                &selection,
                "fontSize",
                PropertyValue::Float(10.25)
            )
            .expect("浮点值")
        );
        assert_eq!(doc.models[0].font_size, 10.25);

        // 源数值编辑器过滤器允许的 Java 解析形态：前导零与省略整数/小数部分。
        // 「007」解析为 7 与当前显示值相同，按等值短路返回 false（但格式必须被接受）。
        assert!(
            !apply(
                &mut doc,
                &selection,
                "width",
                PropertyValue::Text("007".to_owned())
            )
            .expect("前导零应可解析")
        );
        assert_eq!(doc.models[0].width, 7);
        assert!(
            apply(
                &mut doc,
                &selection,
                "fontSize",
                PropertyValue::Text(".5".to_owned())
            )
            .expect("省略整数部分")
        );
        assert_eq!(doc.models[0].font_size, 0.5);
        assert!(
            apply(
                &mut doc,
                &selection,
                "fontSize",
                PropertyValue::Text("1.".to_owned())
            )
            .expect("省略小数部分")
        );
        assert_eq!(doc.models[0].font_size, 1.0);
    }

    #[test]
    fn should_apply_property_through_context_as_single_undo() {
        let mut ctx = DesignerContext::new(doc_with(vec![model("text")], 60, 40));
        ctx.select_model_only(0);
        assert!(
            ctx.apply_property("width", PropertyValue::Integer(40))
                .expect("上下文属性写回")
        );
        assert_eq!(ctx.doc().models[0].width, 40);
        assert!(ctx.is_dirty());
        assert_eq!(ctx.state().history.undo_len(), 1);

        assert!(
            !ctx.apply_property("width", PropertyValue::Integer(40))
                .expect("等值写回")
        );
        assert_eq!(ctx.state().history.undo_len(), 1, "等值写回不产生撤销项");

        assert!(ctx.undo().expect("撤销应成功"));
        assert_eq!(ctx.doc().models[0].width, 30);
    }

    #[test]
    fn should_build_fx_field_groups_in_source_order() {
        let panel = PrintPanel {
            datasource_list: Some(vec![PanelDataSource {
                datasets: vec![
                    PanelDataset {
                        fields: vec![
                            PanelField {
                                id: Some("f1".to_owned()),
                                name: Some("字段一".to_owned()),
                                ..PanelField::default()
                            },
                            PanelField {
                                id: Some("  ".to_owned()),
                                name: Some("空白标识".to_owned()),
                                ..PanelField::default()
                            },
                            PanelField {
                                id: None,
                                name: Some("无标识".to_owned()),
                                ..PanelField::default()
                            },
                        ],
                        calc_fields: vec![PanelField {
                            id: Some("c1".to_owned()),
                            name: None,
                            ..PanelField::default()
                        }],
                        ..PanelDataset::default()
                    },
                    PanelDataset::default(),
                ],
                ..PanelDataSource::default()
            }]),
            model_parameter_list: Some(vec![
                ModelParameter {
                    id: Some("v1".to_owned()),
                    text: Some("变量一".to_owned()),
                    ..ModelParameter::default()
                },
                ModelParameter {
                    id: Some("".to_owned()),
                    text: Some("空白".to_owned()),
                    ..ModelParameter::default()
                },
                ModelParameter {
                    id: Some("v2".to_owned()),
                    text: None,
                    ..ModelParameter::default()
                },
            ]),
            ..PrintPanel::default()
        };
        let doc = DesignerDoc {
            panel,
            paper: paper(60, 40),
            models: Vec::new(),
        };
        let groups: Vec<FxGroup> = fx_field_groups(&doc);
        assert_eq!(
            groups
                .iter()
                .map(|group| group.title.as_str())
                .collect::<Vec<_>>(),
            ["普通字段", "计算字段", "自定义变量", "系统变量"]
        );
        assert_eq!(
            groups[0].fields,
            [super::FxField {
                id: "f1".to_owned(),
                name: "字段一".to_owned()
            }]
        );
        assert_eq!(
            groups[1].fields,
            [super::FxField {
                id: "c1".to_owned(),
                name: "c1".to_owned()
            }]
        );
        assert_eq!(
            groups[2]
                .fields
                .iter()
                .map(|field| (field.id.as_str(), field.name.as_str()))
                .collect::<Vec<_>>(),
            [("v1", "变量一"), ("v2", "v2")]
        );
        assert_eq!(groups[3].fields.len(), 7);
        assert_eq!(fx_token("f1"), "$P{f1}");
    }

    #[test]
    fn should_insert_fx_placeholder_into_focus_content() {
        let mut text = model("text");
        text.code_text = Some("<div>标题</div>".to_owned());
        let mut var_text = model("varText");
        var_text.code_text = Some("值".to_owned());
        let mut doc = doc_with(vec![text, var_text, model("box")], 60, 40);

        let selection = select_models(&doc, &[0]);
        assert!(insert_fx_placeholder(&mut doc, &selection, "f1").expect("text 插入"));
        assert_eq!(
            doc.models[0].code_text.as_deref(),
            Some("<div>标题$P{f1}</div>")
        );

        let selection = select_models(&doc, &[1]);
        assert!(insert_fx_placeholder(&mut doc, &selection, "f2").expect("varText 插入"));
        assert_eq!(doc.models[1].code_text.as_deref(), Some("值$P{f2}"));

        let selection = select_models(&doc, &[2]);
        assert!(!insert_fx_placeholder(&mut doc, &selection, "f3").expect("非内容组件不插入"));
        assert_eq!(doc.models[2].code_text, None);

        let empty = DesignerSelection::new();
        assert!(!insert_fx_placeholder(&mut doc, &empty, "f4").expect("无选中不插入"));

        let selection = select_models(&doc, &[0]);
        let error = insert_fx_placeholder(&mut doc, &selection, "  ").expect_err("空标识应失败");
        assert!(error.to_string().contains("字段标识"));
    }

    #[test]
    fn should_insert_fx_token_at_utf8_safe_caret() {
        assert_eq!(insert_fx_token("标题X", 0, "f1"), "$P{f1}标题X");
        assert_eq!(insert_fx_token("标题X", 9, "f1"), "标题X$P{f1}");
        // 「标」占 3 字节：位置 2 位于字符内部，向前夹取到 0。
        assert_eq!(insert_fx_token("标X", 2, "f1"), "$P{f1}标X");
        assert_eq!(insert_fx_token("ab", 99, "f1"), "ab$P{f1}");
    }
}
