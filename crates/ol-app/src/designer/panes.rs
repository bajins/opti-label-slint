//! 设计器面板视图模型：图层行、属性行、数据树、fx 浮层与数据编辑动作的纯逻辑。
//!
//! 核心逻辑：把 [`DesignerDoc`] 与选中集派生为 Slint 可直接渲染的行模型（图层倒序行、
//! 属性分类/行/下拉选项、五分组数据树、fx 字段行），并把面板交互映射为设计器上下文的
//! 一次编辑事务（眼睛切换 needPrint、行内改名、拖拽重排、属性写回、数据增删改、字段引用插入）。
//! 图层行的显示名/改名回退与可打印判定、重排位次换算逐条对齐源图层树的纯函数与交互语义；
//! 属性显示文本按源数值编辑器的规范显示格式输出；数据树折叠只影响可见行，不修改文档。
//!
//! 设计意图：Slint 只渲染本模块产出的行模型并回发动作；业务判定、校验、事务边界与模型
//! 转换全部留在 Rust 纯逻辑，供单元测试覆盖。对话框表单本身由 `designer::datasource`
//! 提供，本模块补充草稿字段列表与文档写回动作。

use std::collections::HashSet;

use ol_core::error::{AppError, BusinessCode};
use ol_core::javacompat::str::{java_is_blank, java_trim};
use ol_core::print::model::{PanelField, PrintModel};

use super::context::{DesignerContext, DesignerSelection};
use super::data::{self, DataGroup, DataTreeItem};
use super::datasource::{DataSourceForm, DatasetForm, QueryParamForm, VariableForm};
use super::model::DesignerDoc;
use super::property::{
    self, BatchAction, NumberKind, PropertyGroup, PropertyItem, PropertyValue, PropertyValueType,
};
use super::toolbox;
use super::view::TOOLBOX_ENTRIES;

/// 图层改名空标题的回退文案（源 `DesignerLayerPane.displayName`）。
pub const RENAME_FALLBACK: &str = "组件";
/// 字段标识空白时的用户可见提示。
pub const EMPTY_FIELD_ID_ERROR: &str = "字段标识不能为空";
/// 非表达式属性尝试插入字段时的用户可见提示。
pub const FX_UNSUPPORTED_ERROR: &str = "该属性不支持字段插入";
/// 数据源下标失效时的业务错误。
const SOURCE_NOT_FOUND: &str = "数据源不存在";
/// 数据集下标失效时的业务错误。
const DATASET_NOT_FOUND: &str = "数据集不存在";

/// 图层组件行（不含纸张头行）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayerItem {
    /// 组件在 `doc.models` 中的下标。
    pub index: usize,
    /// 行显示名（标题 → 中文类型名 → 「组件」）。
    pub label: String,
    /// 模型原始标题（改名预填，空/null 为空串，对齐源 `model.getTitle()`）。
    pub title: String,
    /// 中文类型名（未知分类原样）。
    pub kind: String,
    /// 类型图标的稳定标识（工具箱 Feather id；未知类型回退 square）。
    pub icon: String,
    /// 是否参与打印（needPrint 空值语义为 Y）。
    pub printable: bool,
    /// 是否选中。
    pub selected: bool,
    /// 是否选中焦点（多选末位）。
    pub focused: bool,
}

/// 图层纸张头行标题：`纸张 W×Hmm · N 个组件`。
///
/// 形参 `doc`：设计器文档。
pub fn paper_title(doc: &DesignerDoc) -> String {
    format!(
        "纸张 {}×{}mm · {} 个组件",
        doc.paper.width,
        doc.paper.height,
        doc.models.len()
    )
}

/// 判断组件是否需要打印（needPrint 空/空白/Y 视为可打印）。
///
/// 形参 `model`：组件模型。
pub fn is_printable(model: &PrintModel) -> bool {
    match model.need_print.as_deref() {
        None => true,
        Some(value) if java_is_blank(value) => true,
        Some(value) => java_trim(value).eq_ignore_ascii_case("Y"),
    }
}

/// 返回眼睛切换后的 needPrint 值：可打印 → `N`，否则 → `Y`。
///
/// 形参 `model`：组件模型。
pub fn toggled_need_print(model: &PrintModel) -> &'static str {
    if is_printable(model) { "N" } else { "Y" }
}

/// 组件显示名：标题优先，缺失回退中文类型名，再回退「组件」。
///
/// 形参 `model`：组件模型。
pub fn display_name(model: &PrintModel) -> String {
    if let Some(title) = model.title.as_deref()
        && !java_is_blank(title)
    {
        return title.to_owned();
    }
    let type_name = toolbox::type_name(model.classify.as_deref().unwrap_or_default());
    if java_is_blank(type_name) {
        RENAME_FALLBACK.to_owned()
    } else {
        type_name.to_owned()
    }
}

/// 组件类型图标：复用工具箱 Feather 图标稳定标识，未知类型回退 `square`。
///
/// 返回稳定 id（由 Slint 侧 `DesignerToolIcons` 映射为码点），Rust 不写字体码点。
///
/// 形参 `model`：组件模型。
pub fn display_icon(model: &PrintModel) -> &'static str {
    let classify = model.classify.as_deref().unwrap_or_default();
    TOOLBOX_ENTRIES
        .iter()
        .find(|entry| entry.classify == classify)
        .map(|entry| entry.icon)
        .unwrap_or("square")
}

/// 构造图层组件行：按 models 倒序（顶层在上）。
///
/// 形参 `doc`：设计器文档；
/// 形参 `selection`：当前选中集。
pub fn layer_items(doc: &DesignerDoc, selection: &DesignerSelection) -> Vec<LayerItem> {
    let focus = selection.focus_model();
    doc.models
        .iter()
        .enumerate()
        .rev()
        .map(|(index, model)| LayerItem {
            index,
            label: display_name(model),
            title: model.title.clone().unwrap_or_default(),
            kind: toolbox::type_name(model.classify.as_deref().unwrap_or_default()).to_owned(),
            icon: display_icon(model).to_owned(),
            printable: is_printable(model),
            selected: selection.contains_model(index),
            focused: focus == Some(index),
        })
        .collect()
}

/// 切换指定组件的可打印状态（一次切换 = 一个撤销项）。
///
/// 形参 `ctx`：设计器上下文；
/// 形参 `index`：组件下标。
pub fn toggle_print(ctx: &mut DesignerContext, index: usize) -> Result<bool, AppError> {
    let Some(model) = ctx.doc().models.get(index) else {
        return Ok(false);
    };
    let next = toggled_need_print(model).to_owned();
    ctx.run_edit(move |doc, _| {
        if let Some(model) = doc.models.get_mut(index) {
            model.need_print = Some(next);
        }
        Ok(())
    })
}

/// 计算改名后的标题：去空白；空输入写回中文类型名（未知分类写回空串，对齐源）。
///
/// 显示层（[`display_name`]）在标题/类型名均空白时才回退「组件」，写回值不回退。
///
/// 形参 `model`：组件模型；
/// 形参 `text`：用户输入。
pub fn rename_title(model: &PrintModel, text: &str) -> String {
    let trimmed = java_trim(text);
    if !trimmed.is_empty() {
        return trimmed.to_owned();
    }
    toolbox::type_name(model.classify.as_deref().unwrap_or_default()).to_owned()
}

/// 写回组件标题（一次改名 = 一个撤销项）。
///
/// 形参 `ctx`：设计器上下文；
/// 形参 `index`：组件下标；
/// 形参 `text`：新标题（空回退类型名）。
pub fn rename_item(ctx: &mut DesignerContext, index: usize, text: &str) -> Result<bool, AppError> {
    if index >= ctx.doc().models.len() {
        return Ok(false);
    }
    ctx.run_edit(move |doc, _| {
        if let Some(model) = doc.models.get_mut(index) {
            let title = rename_title(model, text);
            model.title = Some(title);
        }
        Ok(())
    })
}

/// 倒序视图插入位换算为 models 正序目标索引（含首尾钳制）。
///
/// 形参 `view_index`：目标行在移除拖动行后的倒序视图位次（0=最顶层）；
/// 形参 `insert_below`：是否落在目标行下沿（更低层级）；
/// 形参 `size`：模型总数（移动前后不变）。
pub fn reorder_target(view_index: usize, insert_below: bool, size: usize) -> usize {
    if size == 0 {
        return 0;
    }
    let slot = view_index.saturating_add(usize::from(insert_below));
    (size - 1).saturating_sub(slot)
}

/// 把源组件拖拽重排到目标行上/下沿（一次拖拽 = 一个撤销项），并同步选中下标。
///
/// 形参 `ctx`：设计器上下文；
/// 形参 `source_view`：被拖动组件在倒序视图中的位次；
/// 形参 `target_view`：目标组件在倒序视图中的位次；
/// 形参 `insert_below`：是否落在目标行下沿。
pub fn reorder_components(
    ctx: &mut DesignerContext,
    source_view: usize,
    target_view: usize,
    insert_below: bool,
) -> Result<bool, AppError> {
    let size = ctx.doc().models.len();
    if size < 2 || source_view >= size || target_view >= size {
        return Ok(false);
    }
    let source_index = size - 1 - source_view;
    if source_index == size - 1 - target_view {
        return Ok(false);
    }
    // 源行在目标行上方时，移除后目标行的倒序位次前移一位。
    let post_removal = target_view - usize::from(source_view < target_view);
    let to = reorder_target(post_removal, insert_below, size);
    ctx.run_edit(move |doc, selection| {
        let Some(model) = doc.models.get(source_index).cloned() else {
            return Ok(());
        };
        doc.models.remove(source_index);
        let insert_at = to.min(doc.models.len());
        doc.models.insert(insert_at, model);
        let count = doc.models.len();
        let remapped: Vec<usize> = selection
            .indices()
            .iter()
            .map(|&index| remapped_index(index, source_index, insert_at))
            .collect();
        selection.set(remapped, count);
        Ok(())
    })
}

/// 重排后单个旧下标的新位次。
///
/// 形参 `index`：旧下标；
/// 形参 `from`：被移动元素旧下标；
/// 形参 `to`：移动元素在移除后列表中的插入位次。
fn remapped_index(index: usize, from: usize, to: usize) -> usize {
    if index == from {
        return to;
    }
    if index < from {
        return if index < to { index } else { index + 1 };
    }
    let shifted = index - 1;
    if shifted < to { shifted } else { shifted + 1 }
}

/// 属性行编辑器形态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PropertyEditorKind {
    /// 单行文本。
    Text,
    /// 数值（整型/浮点，提交时按行类型解析）。
    Number,
    /// 下拉/可编辑下拉。
    Combo,
    /// 布尔复选。
    Bool,
    /// 颜色输入（文本 + 色块）。
    Color,
    /// 多行文本。
    TextArea,
    /// 扩展属性整袋 JSON（多行）。
    Extension,
    /// 批量动作入口（执行按钮）。
    Action,
    /// 图片文件选择（选择图片按钮）。
    ImagePick,
}

impl PropertyEditorKind {
    /// 返回传给 Slint 的编辑器编码。
    pub fn code(self) -> i32 {
        match self {
            Self::Text => 0,
            Self::Number => 1,
            Self::Combo => 2,
            Self::Bool => 3,
            Self::Color => 4,
            Self::TextArea => 5,
            Self::Extension => 6,
            Self::Action => 7,
            Self::ImagePick => 8,
        }
    }
}

/// 属性分类头行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PropertyGroupView {
    /// 分类显示名。
    pub title: String,
    /// 可见属性行数。
    pub count: usize,
    /// 是否展开。
    pub expanded: bool,
}

/// 属性下拉选项（扁平行号索引，避免 Slint 嵌套数组）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PropertyOptionRow {
    /// 所属属性行在 [`PropertyPaneModel::rows`] 中的下标。
    pub row: usize,
    /// 序列化值。
    pub value: String,
    /// 中文显示名。
    pub label: String,
}

/// 属性行。
#[derive(Debug, Clone, PartialEq)]
pub struct PropertyRowView {
    /// 分类显示名（用于按分类过滤渲染）。
    pub group: String,
    /// 分类下标。
    pub group_index: usize,
    /// 稳定属性键。
    pub key: String,
    /// 属性显示名。
    pub label: String,
    /// 编辑器形态。
    pub editor: PropertyEditorKind,
    /// 文本显示值（文本/数值/颜色/多行/扩展）。
    pub value: String,
    /// 布尔显示值。
    pub checked: bool,
    /// 是否可编辑（只读行为 false；VIEW 模式由界面整体禁用）。
    pub editable: bool,
    /// 下拉是否允许自由输入（开放词表）；封闭下拉只能从候选选择。
    pub combo_editable: bool,
    /// 消费说明。
    pub description: String,
    /// 是否表达式属性（编辑器带 fx 按钮）。
    pub expression: bool,
    /// 是否图片文件选择行。
    pub image_file: bool,
    /// 颜色色块文本（`#RRGGBB`）；非颜色行为 None。
    pub swatch: Option<String>,
}

/// 属性面板模型：分类、行、扁平下拉选项与解析后的展开分类。
#[derive(Debug, Clone, PartialEq)]
pub struct PropertyPaneModel {
    /// 分类头行。
    pub groups: Vec<PropertyGroupView>,
    /// 属性行。
    pub rows: Vec<PropertyRowView>,
    /// 扁平下拉选项。
    pub options: Vec<PropertyOptionRow>,
    /// 解析后的展开分类（无匹配时取首个分类；无分组为 None）。
    pub expanded: Option<String>,
}

/// 构造属性面板模型：按关键字过滤行、按分类分组并按名恢复展开分类。
///
/// 形参 `groups`：`items_for` 派生的属性组；
/// 形参 `keyword`：搜索关键字（空串展示全部，匹配显示名包含）；
/// 形参 `expanded`：期望展开的分类名（None 或失效时取首个分类）。
pub fn build_property_model(
    groups: &[PropertyGroup],
    keyword: &str,
    expanded: Option<&str>,
) -> PropertyPaneModel {
    let keyword = java_trim(keyword);
    let filtered: Vec<(String, Vec<&PropertyItem>)> = groups
        .iter()
        .map(|group| {
            let items = group
                .items
                .iter()
                .filter(|item| keyword.is_empty() || item.label.contains(keyword))
                .collect::<Vec<_>>();
            (group.category.label().to_owned(), items)
        })
        .filter(|(_, items)| !items.is_empty())
        .collect();
    let titles: Vec<String> = filtered.iter().map(|(title, _)| title.clone()).collect();
    // 空串表示用户主动收起全部分类；None/失效名回退首个分类（源 Accordion 默认展开首组）。
    let expanded = match expanded {
        Some("") => None,
        Some(name) if titles.iter().any(|title| title == name) => Some(name.to_owned()),
        _ => titles.first().cloned(),
    };

    let mut rows = Vec::new();
    let mut options = Vec::new();
    for (group_index, (title, items)) in filtered.iter().enumerate() {
        for item in items {
            push_property_row(&mut rows, &mut options, item, title, group_index);
        }
    }
    let group_views = filtered
        .iter()
        .map(|(title, items)| PropertyGroupView {
            title: title.clone(),
            count: items.len(),
            expanded: expanded.as_deref() == Some(title.as_str()),
        })
        .collect();
    PropertyPaneModel {
        groups: group_views,
        rows,
        options,
        expanded,
    }
}

/// 构造扁平属性面板模型（NAME 模式）：无分类头，行按输入顺序渲染。
///
/// 源 `PropertySheet.Mode.NAME` 把全部条目放入一个扁平列表并按插入顺序展示；
/// 调用方负责先把 `items_for` 的分组按顺序展平，本函数只做关键字过滤与行模型转换。
///
/// 形参 `items`：扁平排列的属性项（`items_for` 插入顺序）；
/// 形参 `keyword`：搜索关键字（空串展示全部，匹配显示名包含）。
pub fn build_flat_property_model(items: Vec<PropertyItem>, keyword: &str) -> PropertyPaneModel {
    let keyword = java_trim(keyword);
    let mut rows = Vec::new();
    let mut options = Vec::new();
    for item in &items {
        if keyword.is_empty() || item.label.contains(keyword) {
            push_property_row(&mut rows, &mut options, item, item.category.label(), 0);
        }
    }
    PropertyPaneModel {
        groups: Vec::new(),
        rows,
        options,
        expanded: None,
    }
}

/// 把单个属性项追加为属性行与扁平下拉选项。
///
/// 形参 `rows`：属性行收集列表；
/// 形参 `options`：扁平下拉选项收集列表；
/// 形参 `item`：属性项；
/// 形参 `group`：行所属分类显示名（扁平模式仅作信息保留）；
/// 形参 `group_index`：分类下标（扁平模式为 0）。
fn push_property_row(
    rows: &mut Vec<PropertyRowView>,
    options: &mut Vec<PropertyOptionRow>,
    item: &PropertyItem,
    group: &str,
    group_index: usize,
) {
    let row = rows.len();
    for option in &item.options {
        options.push(PropertyOptionRow {
            row,
            value: option.value.clone(),
            label: option.label.clone(),
        });
    }
    rows.push(PropertyRowView {
        group: group.to_owned(),
        group_index,
        key: item.key.clone(),
        label: item.label.clone(),
        editor: editor_kind(item),
        value: property_display_text(item),
        checked: matches!(item.value, PropertyValue::Bool(true)),
        editable: !item.readonly,
        combo_editable: item.combo_editable,
        description: item.description.clone(),
        expression: item.expression,
        image_file: item.image_file,
        swatch: match item.value_type {
            PropertyValueType::Color => match &item.value {
                PropertyValue::Color(Some(value)) => Some(value.clone()),
                _ => None,
            },
            _ => None,
        },
    });
}

/// 属性行的编辑器形态。
///
/// 形参 `item`：属性行。
fn editor_kind(item: &PropertyItem) -> PropertyEditorKind {
    if item.action.is_some() {
        return PropertyEditorKind::Action;
    }
    if item.image_file {
        return PropertyEditorKind::ImagePick;
    }
    match item.value_type {
        PropertyValueType::Text => PropertyEditorKind::Text,
        PropertyValueType::Number => PropertyEditorKind::Number,
        PropertyValueType::Combo => PropertyEditorKind::Combo,
        PropertyValueType::Bool => PropertyEditorKind::Bool,
        PropertyValueType::Color => PropertyEditorKind::Color,
        PropertyValueType::TextArea => PropertyEditorKind::TextArea,
        PropertyValueType::Extension => PropertyEditorKind::Extension,
    }
}

/// 属性行的文本显示值（数值按源 NumericEditor 规范显示）。
///
/// 形参 `item`：属性行。
pub fn property_display_text(item: &PropertyItem) -> String {
    match item.value_type {
        PropertyValueType::Text
        | PropertyValueType::Combo
        | PropertyValueType::TextArea
        | PropertyValueType::Extension => match &item.value {
            PropertyValue::Text(text) => text.clone(),
            _ => String::new(),
        },
        PropertyValueType::Number => match &item.value {
            PropertyValue::Integer(integer) => integer.to_string(),
            PropertyValue::Float(float) => match item.number_kind {
                Some(NumberKind::Float) => format_float(*float as f32),
                _ => format_float64(*float),
            },
            _ => String::new(),
        },
        PropertyValueType::Bool => {
            if matches!(item.value, PropertyValue::Bool(true)) {
                "true".to_owned()
            } else {
                "false".to_owned()
            }
        }
        PropertyValueType::Color => match &item.value {
            PropertyValue::Color(Some(value)) => value.clone(),
            _ => String::new(),
        },
    }
}

/// 单精度数值的规范显示：整数不带 `.0`，非有限值显示 Java 风格文本。
///
/// 形参 `value`：单精度值。
fn format_float(value: f32) -> String {
    if value.is_nan() {
        "NaN".to_owned()
    } else if value == f32::INFINITY {
        "Infinity".to_owned()
    } else if value == f32::NEG_INFINITY {
        "-Infinity".to_owned()
    } else {
        format!("{value}")
    }
}

/// 双精度数值的规范显示（数值行仅浮点行走单精度，此处兜底整型行收到的浮点值）。
///
/// 形参 `value`：双精度值。
fn format_float64(value: f64) -> String {
    if value.is_nan() {
        "NaN".to_owned()
    } else if value == f64::INFINITY {
        "Infinity".to_owned()
    } else if value == f64::NEG_INFINITY {
        "-Infinity".to_owned()
    } else if value.fract() == 0.0 && value.abs() < 1e15 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

/// 解析颜色文本为 RGBA；None/非法返回透明。
///
/// 形参 `text`：颜色文本（`#RGB`/`#RRGGBB`/`#RRGGBBAA`/`0x` 前缀）。
pub fn parse_swatch(text: Option<&str>) -> [u8; 4] {
    let Some(raw) = text else {
        return [0, 0, 0, 0];
    };
    let trimmed = java_trim(raw);
    let Some(hex) = trimmed
        .strip_prefix('#')
        .or_else(|| trimmed.strip_prefix("0x"))
        .or_else(|| trimmed.strip_prefix("0X"))
    else {
        return [0, 0, 0, 0];
    };
    if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return [0, 0, 0, 0];
    }
    /// 解析十六进制颜色为 RGBA；位数非法返回 None。
    ///
    /// 形参 `hex`：去掉前缀的十六进制文本。
    fn parse(hex: &str) -> Option<[u8; 4]> {
        let digit = |index: usize| -> Option<u8> {
            hex.as_bytes()
                .get(index)
                .and_then(|byte| char::from(*byte).to_digit(16))
                .map(|value| value as u8)
        };
        match hex.len() {
            3 => Some([digit(0)? * 17, digit(1)? * 17, digit(2)? * 17, 255]),
            6 => Some([
                digit(0)? * 16 + digit(1)?,
                digit(2)? * 16 + digit(3)?,
                digit(4)? * 16 + digit(5)?,
                255,
            ]),
            8 => Some([
                digit(0)? * 16 + digit(1)?,
                digit(2)? * 16 + digit(3)?,
                digit(4)? * 16 + digit(5)?,
                digit(6)? * 16 + digit(7)?,
            ]),
            _ => None,
        }
    }
    parse(hex).unwrap_or([0, 0, 0, 0])
}

/// 以文本值提交一个属性（数值/布尔/颜色/枚举按行类型解析）。
///
/// 形参 `ctx`：设计器上下文；
/// 形参 `key`：属性键；
/// 形参 `text`：用户输入文本。
pub fn apply_text(ctx: &mut DesignerContext, key: &str, text: &str) -> Result<bool, AppError> {
    ctx.apply_property(key, PropertyValue::Text(text.to_owned()))
}

/// 以布尔值提交一个属性。
///
/// 形参 `ctx`：设计器上下文；
/// 形参 `key`：属性键；
/// 形参 `checked`：新布尔值。
pub fn apply_bool(ctx: &mut DesignerContext, key: &str, checked: bool) -> Result<bool, AppError> {
    ctx.apply_property(key, PropertyValue::Bool(checked))
}

/// 查找属性键对应的批量动作。
///
/// 形参 `groups`：当前属性组；
/// 形参 `key`：属性键。
pub fn batch_action_for(groups: &[PropertyGroup], key: &str) -> Option<BatchAction> {
    groups
        .iter()
        .flat_map(|group| group.items.iter())
        .find(|item| item.key == key)
        .and_then(|item| item.action)
}

/// 执行批量动作（对齐/等尺寸或批量删除）。
///
/// 形参 `ctx`：设计器上下文；
/// 形参 `action`：批量动作。
pub fn apply_batch_action(
    ctx: &mut DesignerContext,
    action: BatchAction,
) -> Result<bool, AppError> {
    match action {
        BatchAction::Align(action) => ctx.align(action),
        BatchAction::DeleteSelected => ctx.delete(),
    }
}

/// 在表达式属性文本的光标处插入 `$P{id}` 并立即写回模型。
///
/// 形参 `ctx`：设计器上下文；
/// 形参 `key`：属性键（须为表达式行）；
/// 形参 `caret`：光标字节位置；
/// 形参 `id`：字段/变量标识。
pub fn insert_fx_into_property(
    ctx: &mut DesignerContext,
    key: &str,
    caret: usize,
    id: &str,
) -> Result<bool, AppError> {
    if java_is_blank(id) {
        return Err(business_error(EMPTY_FIELD_ID_ERROR));
    }
    let groups = property::items_for(ctx.doc(), ctx.selection());
    let Some(item) = groups
        .iter()
        .flat_map(|group| group.items.iter())
        .find(|item| item.key == key)
    else {
        return Err(business_error(format!("未知属性：{key}")));
    };
    if !item.expression {
        return Err(business_error(FX_UNSUPPORTED_ERROR));
    }
    let current = property_display_text(item);
    let next = property::insert_fx_token(&current, caret, id);
    ctx.apply_property(key, PropertyValue::Text(next))
}

/// fx 浮层分组标题（固定四组）。
///
/// 形参 `doc`：设计器文档。
pub fn fx_group_titles(doc: &DesignerDoc) -> Vec<String> {
    property::fx_field_groups(doc)
        .into_iter()
        .map(|group| group.title)
        .collect()
}

/// fx 浮层字段行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FxRowView {
    /// 分组下标。
    pub group: usize,
    /// `$P{id}` 标识。
    pub id: String,
    /// 显示名。
    pub name: String,
}

/// 按关键字过滤 fx 字段行（匹配标识或显示名，不区分大小写）。
///
/// 形参 `doc`：设计器文档；
/// 形参 `keyword`：搜索关键字。
pub fn fx_rows(doc: &DesignerDoc, keyword: &str) -> Vec<FxRowView> {
    let key = java_trim(keyword).to_lowercase();
    let mut rows = Vec::new();
    for (group_index, group) in property::fx_field_groups(doc).into_iter().enumerate() {
        for field in group.fields {
            if !key.is_empty()
                && !field.id.to_lowercase().contains(&key)
                && !field.name.to_lowercase().contains(&key)
            {
                continue;
            }
            rows.push(FxRowView {
                group: group_index,
                id: field.id,
                name: field.name,
            });
        }
    }
    rows
}

/// 判断每个 fx 分组是否至少有一行可见字段（源浮层不渲染空分组标题）。
///
/// 形参 `group_count`：分组总数（固定四组）；
/// 形参 `rows`：过滤后的可见字段行。
pub fn fx_active_groups(group_count: usize, rows: &[FxRowView]) -> Vec<bool> {
    (0..group_count)
        .map(|group| rows.iter().any(|row| row.group == group))
        .collect()
}

/// 数据面板字段新增行打开的字段弹窗请求。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldAddRequest {
    /// 所属数据源下标。
    pub source: usize,
    /// 所属数据集下标。
    pub dataset: usize,
    /// 是否计算字段（来自字段新增行的 `calc` 标记，不再由下标推断）。
    pub calc: bool,
}

/// 校验字段新增行上下标并构造弹窗请求；负下标返回 `None`。
///
/// 形参 `source`：数据源下标（Slint int）；
/// 形参 `dataset`：数据集下标（Slint int）；
/// 形参 `calc`：是否计算字段。
pub fn field_add_request(source: i32, dataset: i32, calc: bool) -> Option<FieldAddRequest> {
    if source < 0 || dataset < 0 {
        return None;
    }
    Some(FieldAddRequest {
        source: source as usize,
        dataset: dataset as usize,
        calc,
    })
}

/// 设计器文本/下拉焦点计数：获得 +1、失去 -1，计数大于 0 时快捷键整体让位。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TextFocusCounter {
    /// 当前持有焦点的输入控件数（不低于 0）。
    count: i32,
}

impl TextFocusCounter {
    /// 创建空计数。
    pub fn new() -> Self {
        Self::default()
    }

    /// 应用一次焦点变化，返回当前是否应暂停快捷键。
    ///
    /// 形参 `focused`：true 获得焦点、false 失去焦点。
    pub fn apply(&mut self, focused: bool) -> bool {
        let delta = if focused { 1 } else { -1 };
        self.count = self.count.saturating_add(delta).max(0);
        self.active()
    }

    /// 当前是否有输入控件持有焦点。
    pub fn active(&self) -> bool {
        self.count > 0
    }

    /// 返回当前焦点计数（不小于 0）。
    pub fn count(&self) -> i32 {
        self.count
    }

    /// 清空计数（选中集变化/文档切换/弹窗打开后复位）。
    pub fn reset(&mut self) {
        self.count = 0;
    }
}

/// 数据行种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataRowKind {
    /// 数据源行。
    Source,
    /// 数据集分组中的数据源标题行。
    SourceCaption,
    /// 数据集行。
    Dataset,
    /// 字段行。
    Field,
    /// 字段新增链接行（普通/计算）。
    FieldAdd,
    /// 查询参数行。
    QueryParam,
    /// 自定义变量行。
    Variable,
    /// 系统变量行。
    System,
    /// 分组空态提示。
    Empty,
    /// 新增数据源链接。
    AddSource,
    /// 新增查询参数链接。
    AddQueryParam,
    /// 新增自定义变量链接。
    AddVariable,
    /// 批量导入变量链接。
    Import,
}

impl DataRowKind {
    /// 返回传给 Slint 的行种类编码。
    pub fn code(self) -> i32 {
        match self {
            Self::Source => 0,
            Self::SourceCaption => 1,
            Self::Dataset => 2,
            Self::Field => 3,
            Self::FieldAdd => 4,
            Self::QueryParam => 5,
            Self::Variable => 6,
            Self::System => 7,
            Self::Empty => 8,
            Self::AddSource => 9,
            Self::AddQueryParam => 10,
            Self::AddVariable => 11,
            Self::Import => 12,
        }
    }
}

/// 数据面板行操作编码。
pub const DATA_ACTION_OPEN: i32 = 1;
/// 删除数据行对应对象。
pub const DATA_ACTION_DELETE: i32 = 2;
/// 查询参数上移。
pub const DATA_ACTION_UP: i32 = 3;
/// 查询参数下移。
pub const DATA_ACTION_DOWN: i32 = 4;
/// 新增行（数据源/数据集/字段/参数/变量）。
pub const DATA_ACTION_ADD: i32 = 5;
/// 打开批量导入变量对话框。
pub const DATA_ACTION_IMPORT: i32 = 7;

/// 数据分组头行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataGroupView {
    /// 分组标识。
    pub group: DataGroup,
    /// 分组标题。
    pub title: String,
    /// 分组条目数。
    pub count: usize,
    /// 是否展开。
    pub expanded: bool,
}

/// 数据行（扁平模型，`group` 为分组下标）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataRowView {
    /// 所属分组下标。
    pub group: usize,
    /// 行种类。
    pub kind: DataRowKind,
    /// 数据源下标（无关行为 -1）。
    pub source: i32,
    /// 数据集下标（无关行为 -1）。
    pub dataset: i32,
    /// 字段/参数/变量下标（无关行为 -1）。
    pub index: i32,
    /// 是否计算字段（字段行/字段新增行）。
    pub calc: bool,
    /// 字段/变量/参数标识。
    pub id: String,
    /// 显示名。
    pub name: String,
    /// 类型徽标/计数。
    pub badge: String,
    /// 查询参数是否首位。
    pub first: bool,
    /// 查询参数是否末位。
    pub last: bool,
    /// 是否可双击插入 `$P{id}`。
    pub insertable: bool,
}

/// 数据面板模型：分组头与可见行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataPaneModel {
    /// 五分组头行。
    pub groups: Vec<DataGroupView>,
    /// 可见数据行（折叠分组不产生行）。
    pub rows: Vec<DataRowView>,
}

/// 构造数据面板模型：折叠状态只影响可见行。
///
/// 形参 `doc`：设计器文档；
/// 形参 `collapsed`：已折叠分组集合。
pub fn build_data_model(doc: &DesignerDoc, collapsed: &HashSet<DataGroup>) -> DataPaneModel {
    let nodes = data::build_data_tree_from_doc(doc);
    let mut groups = Vec::with_capacity(nodes.len());
    let mut rows = Vec::new();
    for (group_index, node) in nodes.into_iter().enumerate() {
        let expanded = !collapsed.contains(&node.group);
        groups.push(DataGroupView {
            group: node.group,
            title: node.title.to_owned(),
            count: node.count,
            expanded,
        });
        if !expanded {
            continue;
        }
        for item in node.items {
            // 数据集新增入口在数据源标题行的「＋」按钮上：数据树里的独立新增行不渲染。
            if matches!(item, DataTreeItem::AddDataset { .. }) {
                continue;
            }
            rows.push(data_row(group_index, item));
        }
    }
    DataPaneModel { groups, rows }
}

/// 数据树条目 → 数据行。
///
/// 形参 `group`：所属分组下标；
/// 形参 `item`：数据树条目。
fn data_row(group: usize, item: DataTreeItem) -> DataRowView {
    let mut row = DataRowView {
        group,
        kind: DataRowKind::Empty,
        source: -1,
        dataset: -1,
        index: -1,
        calc: false,
        id: String::new(),
        name: String::new(),
        badge: String::new(),
        first: false,
        last: false,
        insertable: false,
    };
    match item {
        DataTreeItem::Empty { text } => {
            row.kind = DataRowKind::Empty;
            row.name = text.to_owned();
        }
        DataTreeItem::Source {
            index,
            name,
            type_label,
        } => {
            row.kind = DataRowKind::Source;
            row.source = index as i32;
            row.name = name;
            row.badge = type_label;
        }
        DataTreeItem::SourceCaption { source_index, name } => {
            row.kind = DataRowKind::SourceCaption;
            row.source = source_index as i32;
            row.name = name;
        }
        DataTreeItem::Dataset {
            source_index,
            dataset_index,
            name,
            field_count,
        } => {
            row.kind = DataRowKind::Dataset;
            row.source = source_index as i32;
            row.dataset = dataset_index as i32;
            row.name = name;
            row.badge = format!("{field_count} 字段");
        }
        DataTreeItem::Field {
            source_index,
            dataset_index,
            field_index,
            calc,
            id,
            name,
        } => {
            row.kind = DataRowKind::Field;
            row.source = source_index as i32;
            row.dataset = dataset_index as i32;
            row.index = field_index as i32;
            row.calc = calc;
            row.insertable = !java_is_blank(&id);
            row.id = id;
            row.name = name;
            row.badge = if calc {
                "ƒ".to_owned()
            } else {
                "○".to_owned()
            };
        }
        DataTreeItem::QueryParam {
            index,
            id,
            name,
            type_label,
            first,
            last,
        } => {
            row.kind = DataRowKind::QueryParam;
            row.index = index as i32;
            row.id = format!(":{}", id);
            row.name = name;
            row.badge = type_label;
            row.first = first;
            row.last = last;
        }
        DataTreeItem::Variable { index, id, name } => {
            row.kind = DataRowKind::Variable;
            row.index = index as i32;
            row.insertable = !java_is_blank(&id);
            row.id = id;
            row.name = name;
            row.badge = "V".to_owned();
        }
        DataTreeItem::SystemVariable { index, id, name } => {
            row.kind = DataRowKind::System;
            row.index = index as i32;
            row.id = id.to_owned();
            row.name = name.to_owned();
            row.insertable = true;
        }
        // 独立新增数据集行已由 build_data_model 过滤（入口在数据源标题行），此处兜底不改行种类。
        DataTreeItem::AddDataset { .. } => {}
        DataTreeItem::AddSource => {
            row.kind = DataRowKind::AddSource;
            row.name = data::ADD_SOURCE_LABEL.to_owned();
        }
        DataTreeItem::AddField {
            source_index,
            dataset_index,
            calc,
        } => {
            row.kind = DataRowKind::FieldAdd;
            row.source = source_index as i32;
            row.dataset = dataset_index as i32;
            row.calc = calc;
            row.name = if calc {
                data::ADD_CALC_FIELD_LABEL.to_owned()
            } else {
                data::ADD_FIELD_LABEL.to_owned()
            };
        }
        DataTreeItem::AddQueryParam => {
            row.kind = DataRowKind::AddQueryParam;
            row.name = data::ADD_QUERY_PARAM_LABEL.to_owned();
        }
        DataTreeItem::AddVariable => {
            row.kind = DataRowKind::AddVariable;
            row.name = data::ADD_VARIABLE_LABEL.to_owned();
        }
        DataTreeItem::ImportVariables => {
            row.kind = DataRowKind::Import;
            row.name = data::IMPORT_VARIABLES_LABEL.to_owned();
        }
    }
    row
}

/// 向焦点内容型组件插入 `$P{id}` 引用（一次插入 = 一个撤销项）。
///
/// 形参 `ctx`：设计器上下文；
/// 形参 `id`：字段/变量标识。
pub fn insert_field_reference_action(
    ctx: &mut DesignerContext,
    id: &str,
) -> Result<bool, AppError> {
    ctx.run_edit(|doc, selection| {
        // 事务内选中集只含组件下标：包装为设计器选中集复用数据页的插入规则。
        let mut full = DesignerSelection::new();
        full.models_mut()
            .set(selection.indices().iter().copied(), doc.models.len());
        data::insert_field_reference(doc, &full, id)?;
        Ok(())
    })
}

/// 新增或替换数据源（一次提交 = 一个撤销项）。
///
/// 形参 `ctx`：设计器上下文；
/// 形参 `index`：既有数据源下标（None 或失效时追加）；
/// 形参 `form`：数据源表单。
pub fn apply_source_form(
    ctx: &mut DesignerContext,
    index: Option<usize>,
    form: &DataSourceForm,
) -> Result<bool, AppError> {
    let source = form.to_source();
    ctx.run_data_edit(move |doc, _| {
        let replaced =
            index.is_some_and(|index| data::replace_source(&mut doc.panel, index, source.clone()));
        if !replaced {
            data::add_source(&mut doc.panel, source.clone());
        }
        Ok(())
    })
}

/// 新增或替换数据集（一次提交 = 一个撤销项）。
///
/// 形参 `ctx`：设计器上下文；
/// 形参 `source_index`：所属数据源下标；
/// 形参 `dataset_index`：既有数据集下标（None 或失效时追加）；
/// 形参 `form`：数据集表单。
pub fn apply_dataset_form(
    ctx: &mut DesignerContext,
    source_index: usize,
    dataset_index: Option<usize>,
    form: &DatasetForm,
) -> Result<bool, AppError> {
    let dataset = form.to_dataset();
    ctx.run_data_edit(move |doc, _| {
        let source = doc
            .panel
            .datasource_list
            .as_mut()
            .and_then(|sources| sources.get_mut(source_index))
            .ok_or_else(|| business_error(SOURCE_NOT_FOUND))?;
        let replaced = dataset_index
            .is_some_and(|index| data::replace_dataset(source, index, dataset.clone()));
        if !replaced {
            data::add_dataset(source, dataset.clone());
        }
        Ok(())
    })
}

/// 新增或替换数据集字段（一次提交 = 一个撤销项）。
///
/// 形参 `ctx`：设计器上下文；
/// 形参 `source_index`：数据源下标；
/// 形参 `dataset_index`：数据集下标；
/// 形参 `field_index`：既有字段下标（None 或失效时追加）；
/// 形参 `calc`：是否计算字段；
/// 形参 `field`：字段定义。
pub fn apply_field_form(
    ctx: &mut DesignerContext,
    source_index: usize,
    dataset_index: usize,
    field_index: Option<usize>,
    calc: bool,
    field: PanelField,
) -> Result<bool, AppError> {
    ctx.run_data_edit(move |doc, _| {
        let source = doc
            .panel
            .datasource_list
            .as_mut()
            .and_then(|sources| sources.get_mut(source_index))
            .ok_or_else(|| business_error(SOURCE_NOT_FOUND))?;
        let dataset = source
            .datasets
            .get_mut(dataset_index)
            .ok_or_else(|| business_error(DATASET_NOT_FOUND))?;
        let replaced = field_index
            .is_some_and(|index| data::replace_field(dataset, index, field.clone(), calc));
        if !replaced {
            data::add_field(dataset, field.clone(), calc);
        }
        Ok(())
    })
}

/// 新增或替换查询参数（一次提交 = 一个撤销项）。
///
/// 形参 `ctx`：设计器上下文；
/// 形参 `index`：既有参数下标（None 或失效时追加）；
/// 形参 `form`：查询参数表单。
pub fn apply_query_param_form(
    ctx: &mut DesignerContext,
    index: Option<usize>,
    form: &QueryParamForm,
) -> Result<bool, AppError> {
    let param = form.to_param();
    ctx.run_data_edit(move |doc, _| {
        let replaced = index
            .is_some_and(|index| data::replace_query_param(&mut doc.panel, index, param.clone()));
        if !replaced {
            data::add_query_param(&mut doc.panel, param.clone());
        }
        Ok(())
    })
}

/// 新增或替换自定义变量（一次提交 = 一个撤销项）。
///
/// 形参 `ctx`：设计器上下文；
/// 形参 `index`：既有变量下标（None 或失效时追加）；
/// 形参 `form`：变量表单。
pub fn apply_variable_form(
    ctx: &mut DesignerContext,
    index: Option<usize>,
    form: &VariableForm,
) -> Result<bool, AppError> {
    let Some(variable) = form.to_parameter() else {
        return Err(business_error("请输入有效的数字"));
    };
    ctx.run_data_edit(move |doc, _| {
        let replaced = index
            .is_some_and(|index| data::replace_variable(&mut doc.panel, index, variable.clone()));
        if !replaced {
            data::add_variable(&mut doc.panel, variable.clone());
        }
        Ok(())
    })
}

/// 删除数据源（其下数据集一并删除，一次删除 = 一个撤销项）。
///
/// 形参 `ctx`：设计器上下文；
/// 形参 `index`：数据源下标。
pub fn delete_source(ctx: &mut DesignerContext, index: usize) -> Result<bool, AppError> {
    ctx.run_data_edit(move |doc, _| {
        data::remove_source(&mut doc.panel, index);
        Ok(())
    })
}

/// 删除数据集（一次删除 = 一个撤销项）。
///
/// 形参 `ctx`：设计器上下文；
/// 形参 `source_index`：数据源下标；
/// 形参 `dataset_index`：数据集下标。
pub fn delete_dataset(
    ctx: &mut DesignerContext,
    source_index: usize,
    dataset_index: usize,
) -> Result<bool, AppError> {
    ctx.run_data_edit(move |doc, _| {
        if let Some(source) = doc
            .panel
            .datasource_list
            .as_mut()
            .and_then(|sources| sources.get_mut(source_index))
        {
            data::remove_dataset(source, dataset_index);
        }
        Ok(())
    })
}

/// 删除查询参数（一次删除 = 一个撤销项）。
///
/// 形参 `ctx`：设计器上下文；
/// 形参 `index`：参数下标。
pub fn delete_query_param(ctx: &mut DesignerContext, index: usize) -> Result<bool, AppError> {
    ctx.run_data_edit(move |doc, _| {
        data::remove_query_param(&mut doc.panel, index);
        Ok(())
    })
}

/// 上移/下移查询参数（一次移动 = 一个撤销项）。
///
/// 形参 `ctx`：设计器上下文；
/// 形参 `index`：源位次；
/// 形参 `delta`：位移量（负上移、正下移）。
pub fn move_query_param_action(
    ctx: &mut DesignerContext,
    index: usize,
    delta: i32,
) -> Result<bool, AppError> {
    ctx.run_data_edit(move |doc, _| {
        data::move_query_param(&mut doc.panel, index, delta);
        Ok(())
    })
}

/// 删除自定义变量（一次删除 = 一个撤销项）。
///
/// 形参 `ctx`：设计器上下文；
/// 形参 `index`：变量下标。
pub fn delete_variable(ctx: &mut DesignerContext, index: usize) -> Result<bool, AppError> {
    ctx.run_data_edit(move |doc, _| {
        data::remove_variable(&mut doc.panel, index);
        Ok(())
    })
}

/// 批量导入变量：合法行一次入栈，返回导入结果供提示。
///
/// 形参 `ctx`：设计器上下文；
/// 形参 `text`：多行变量文本（每行 `id[,名称]`）。
pub fn import_variables_action(
    ctx: &mut DesignerContext,
    text: &str,
) -> Result<data::ImportResult, AppError> {
    let existing = ctx
        .doc()
        .panel
        .model_parameter_list
        .clone()
        .unwrap_or_default();
    let result = data::import_variables(text, &existing);
    if !result.accepted.is_empty() {
        let accepted = result.accepted.clone();
        ctx.run_data_edit(move |doc, _| {
            doc.panel
                .model_parameter_list
                .get_or_insert_with(Vec::new)
                .extend(accepted);
            Ok(())
        })?;
    }
    Ok(result)
}

/// 收集数据集字段标识（可选排除正在编辑的字段自身）。
///
/// 形参 `fields`：普通字段；
/// 形参 `calc_fields`：计算字段；
/// 形参 `exclude`：排除项 `(是否计算字段, 下标)`。
pub fn collect_field_ids(
    fields: &[PanelField],
    calc_fields: &[PanelField],
    exclude: Option<(bool, usize)>,
) -> HashSet<String> {
    let mut ids = HashSet::new();
    for (calc, list) in [(false, fields), (true, calc_fields)] {
        for (index, field) in list.iter().enumerate() {
            if exclude == Some((calc, index)) {
                continue;
            }
            if let Some(id) = field.id.as_deref()
                && !java_is_blank(id)
            {
                ids.insert(id.to_owned());
            }
        }
    }
    ids
}

/// 把字段写入草稿列表：既有下标有效时原位替换，否则追加。
///
/// 形参 `list`：草稿字段列表；
/// 形参 `existing`：既有字段下标；
/// 形参 `field`：新字段。
pub fn upsert_field(list: &mut Vec<PanelField>, existing: Option<usize>, field: PanelField) {
    match existing {
        Some(index) if index < list.len() => list[index] = field,
        _ => list.push(field),
    }
}

/// 构造业务错误（用户可见中文提示）。
///
/// 形参 `message`：中文提示文本。
fn business_error(message: impl Into<String>) -> AppError {
    AppError::business(BusinessCode::BusinessError, message)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use ol_core::print::model::{
        ModelParameter, PanelDataSource, PanelDataset, PanelField, PanelQueryParam, PrintModel,
        PrintPanel,
    };

    use super::super::context::{DesignerContext, DesignerSelection};
    use super::super::datasource::{
        DataSourceForm, DatasetForm, FieldForm, QueryParamForm, VariableForm,
    };
    use super::super::model::DesignerDoc;
    use super::super::property;
    use super::{
        DATA_ACTION_ADD, DataGroup, DataPaneModel, DataRowKind, FieldAddRequest, LayerItem,
        PropertyEditorKind, PropertyPaneModel, PropertyRowView, RENAME_FALLBACK, TextFocusCounter,
        apply_batch_action, apply_bool, apply_dataset_form, apply_field_form,
        apply_query_param_form, apply_source_form, apply_text, apply_variable_form,
        batch_action_for, build_data_model, build_flat_property_model, build_property_model,
        collect_field_ids, delete_dataset, delete_query_param, delete_source, delete_variable,
        display_icon, display_name, field_add_request, fx_active_groups, fx_group_titles, fx_rows,
        insert_field_reference_action, insert_fx_into_property, is_printable, layer_items,
        move_query_param_action, paper_title, parse_swatch, rename_item, rename_title,
        reorder_components, reorder_target, toggle_print, toggled_need_print, upsert_field,
    };
    use crate::designer::commands::AlignAction;

    /// 构造文本组件。
    ///
    /// 形参 `title`：标题；
    /// 形参 `code_text`：条码/文本内容（None 表示未设置）。
    fn text(title: &str, code_text: Option<&str>) -> PrintModel {
        PrintModel {
            classify: Some("text".to_owned()),
            title: Some(title.to_owned()),
            code_text: code_text.map(str::to_owned),
            width: 10,
            height: 10,
            ..PrintModel::default()
        }
    }

    /// 构造设计器文档。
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
            paper: PrintModel {
                classify: Some("paper".to_owned()),
                width,
                height,
                ..PrintModel::default()
            },
            models,
        }
    }

    /// 构造带组件的设计器上下文。
    ///
    /// 形参 `models`：纸张之外的组件。
    fn context_with(models: Vec<PrintModel>) -> DesignerContext {
        DesignerContext::new(doc_with(models, 60, 40))
    }

    /// 构造带一个数据源/数据集/字段/参数/变量的上下文。
    fn populated_context() -> DesignerContext {
        let mut doc = DesignerDoc::new_blank();
        let field = PanelField {
            id: Some("mtrl_code".to_owned()),
            name: Some("物料编码".to_owned()),
            r#type: Some("text".to_owned()),
            ..PanelField::default()
        };
        let calc = PanelField {
            id: Some("full_name".to_owned()),
            name: Some("完整名称".to_owned()),
            formula: Some("$P{mtrl_code}".to_owned()),
            ..PanelField::default()
        };
        let dataset = PanelDataset {
            id: Some("ds_1".to_owned()),
            name: Some("物料表".to_owned()),
            data_source_id: Some("src_1".to_owned()),
            query: Some("SELECT * FROM mtrl".to_owned()),
            fields: vec![field],
            calc_fields: vec![calc],
        };
        doc.panel.datasource_list = Some(vec![PanelDataSource {
            id: Some("src_1".to_owned()),
            name: Some("生产库".to_owned()),
            r#type: Some("DATABASE".to_owned()),
            datasets: vec![dataset],
            ..PanelDataSource::default()
        }]);
        doc.panel.query_param_list = Some(vec![PanelQueryParam {
            id: Some("code".to_owned()),
            name: Some("编码".to_owned()),
            r#type: Some("text".to_owned()),
            ..PanelQueryParam::default()
        }]);
        doc.panel.model_parameter_list = Some(vec![ModelParameter {
            id: Some("seq_no".to_owned()),
            text: Some("流水号".to_owned()),
            ..ModelParameter::default()
        }]);
        DesignerContext::new(doc)
    }

    /// 按属性键查找行。
    ///
    /// 形参 `model`：属性面板模型；
    /// 形参 `key`：属性键。
    fn find_row<'a>(model: &'a PropertyPaneModel, key: &str) -> &'a PropertyRowView {
        model
            .rows
            .iter()
            .find(|row| row.key == key)
            .unwrap_or_else(|| panic!("属性行 {key} 应存在"))
    }

    /// 按分组标题查找数据分组。
    ///
    /// 形参 `model`：数据面板模型；
    /// 形参 `group`：分组标识。
    fn find_group(model: &DataPaneModel, group: DataGroup) -> &super::DataGroupView {
        model
            .groups
            .iter()
            .find(|view| view.group == group)
            .expect("分组应存在")
    }

    /// 提取数据源/数据集标识。
    fn doc_source(doc: &DesignerDoc, source: usize) -> &PanelDataSource {
        &doc.panel.datasource_list.as_deref().expect("数据源列表")[source]
    }

    #[test]
    fn should_build_layer_items_reversed_with_print_state() {
        let mut ctx = context_with(vec![text("底层", None), text("顶层", None)]);
        ctx.run_edit(|doc, _| {
            doc.models[1].need_print = Some("N".to_owned());
            Ok(())
        })
        .expect("编辑应成功");
        assert_eq!(paper_title(ctx.doc()), "纸张 60×40mm · 2 个组件");

        let items: Vec<LayerItem> = layer_items(ctx.doc(), ctx.selection());
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].index, 1, "顶层在上");
        assert_eq!(items[0].label, "顶层");
        assert_eq!(items[0].title, "顶层", "原始标题供改名预填");
        assert_eq!(items[0].kind, "文本");
        assert_eq!(items[0].icon, "type");
        assert!(!items[0].printable);
        assert_eq!(items[1].index, 0);
        assert!(items[1].printable, "needPrint 空值语义为 Y");
        assert!(!items[0].selected && !items[1].selected);

        assert!(ctx.select_model_only(0));
        let items = layer_items(ctx.doc(), ctx.selection());
        assert!(items[1].selected);
        assert!(items[1].focused);
        assert!(!items[0].selected);

        let mut unknown = text("", None);
        unknown.classify = Some("customKind".to_owned());
        unknown.title = None;
        assert_eq!(display_name(&unknown), "customKind");
        assert_eq!(display_icon(&unknown), "square");
        // 已知分类映射到工具箱 Feather 稳定 id（文本 → type）。
        assert_eq!(display_icon(&text("x", None)), "type");
        let blank = PrintModel::default();
        assert_eq!(blank.title, None);
        assert_eq!(display_name(&blank), RENAME_FALLBACK);
        let items = layer_items(&doc_with(vec![blank], 60, 40), &DesignerSelection::new());
        assert_eq!(items[0].title, "", "无标题模型改名预填空串");
        assert_eq!(items[0].label, RENAME_FALLBACK);
    }

    #[test]
    fn should_toggle_need_print_like_source() {
        let mut ctx = context_with(vec![text("A", None)]);
        assert!(is_printable(&ctx.doc().models[0]));
        assert_eq!(toggled_need_print(&ctx.doc().models[0]), "N");
        assert!(toggle_print(&mut ctx, 0).expect("切换应成功"));
        assert_eq!(ctx.doc().models[0].need_print.as_deref(), Some("N"));
        assert_eq!(ctx.state().history.undo_len(), 1);
        assert!(!is_printable(&ctx.doc().models[0]));
        assert_eq!(toggled_need_print(&ctx.doc().models[0]), "Y");

        assert!(toggle_print(&mut ctx, 0).expect("切换应成功"));
        assert_eq!(ctx.doc().models[0].need_print.as_deref(), Some("Y"));
        assert_eq!(ctx.state().history.undo_len(), 2);

        assert!(!toggle_print(&mut ctx, 9).expect("越界应无变化"));
        assert_eq!(ctx.state().history.undo_len(), 2);
        assert!(ctx.undo().expect("撤销应成功"));
        assert_eq!(ctx.doc().models[0].need_print.as_deref(), Some("N"));
    }

    #[test]
    fn should_rename_with_source_fallback() {
        let mut ctx = context_with(vec![text("旧名", None)]);
        assert_eq!(rename_title(&ctx.doc().models[0], " 新名 "), "新名");
        assert_eq!(rename_title(&ctx.doc().models[0], "   "), "文本");
        let mut unknown = text("x", None);
        unknown.classify = None;
        unknown.title = None;
        assert_eq!(rename_title(&unknown, ""), "", "未知分类空标题写回空串");
        assert_eq!(
            display_name(&unknown),
            RENAME_FALLBACK,
            "显示层才回退「组件」"
        );
        assert_eq!(rename_title(&unknown, "  保留  "), "保留");

        assert!(rename_item(&mut ctx, 0, " 新名 ").expect("改名应成功"));
        assert_eq!(ctx.doc().models[0].title.as_deref(), Some("新名"));
        assert_eq!(ctx.state().history.undo_len(), 1);
        assert!(!rename_item(&mut ctx, 0, "新名").expect("同名应无变化"));
        assert!(rename_item(&mut ctx, 0, "  ").expect("空名回退应成功"));
        assert_eq!(ctx.doc().models[0].title.as_deref(), Some("文本"));
        assert_eq!(ctx.state().history.undo_len(), 2);
        assert!(!rename_item(&mut ctx, 9, "x").expect("越界应无变化"));
    }

    #[test]
    fn should_compute_reorder_target() {
        assert_eq!(reorder_target(0, false, 3), 2);
        assert_eq!(reorder_target(0, true, 3), 1);
        assert_eq!(reorder_target(1, false, 3), 1);
        assert_eq!(reorder_target(1, true, 3), 0);
        assert_eq!(reorder_target(2, false, 3), 0);
        assert_eq!(reorder_target(2, true, 3), 0, "越界钳制到首尾");
        assert_eq!(reorder_target(9, true, 3), 0);
        assert_eq!(reorder_target(0, false, 1), 0);
    }

    #[test]
    fn should_reorder_components_and_remap_selection() {
        let mut ctx = context_with(vec![text("A", None), text("B", None), text("C", None)]);
        ctx.set_model_selection([0, 2]);
        // 倒序视图：0=C、1=B、2=A；把 C 拖到 B 下沿。
        assert!(reorder_components(&mut ctx, 0, 1, true).expect("重排应成功"));
        let titles: Vec<&str> = ctx
            .doc()
            .models
            .iter()
            .map(|model| model.title.as_deref().unwrap_or_default())
            .collect();
        assert_eq!(titles, ["A", "C", "B"]);
        assert_eq!(
            ctx.selection().models().indices(),
            &[0, 1],
            "选中随组件同步"
        );
        assert_eq!(ctx.selection().focus_model(), Some(1));
        assert_eq!(ctx.state().history.undo_len(), 1, "一次拖拽一个撤销项");
        assert!(ctx.undo().expect("撤销应成功"));
        assert_eq!(
            ctx.selection().models().indices(),
            &[0, 2],
            "撤销恢复原选中"
        );
    }

    #[test]
    fn should_skip_invalid_reorder_and_keep_one_undo() {
        let mut ctx = context_with(vec![text("A", None), text("B", None), text("C", None)]);
        assert!(!reorder_components(&mut ctx, 1, 1, false).expect("自身行应无变化"));
        assert!(!reorder_components(&mut ctx, 9, 0, false).expect("越界应无变化"));
        assert!(!reorder_components(&mut ctx, 0, 9, false).expect("越界应无变化"));
        assert_eq!(ctx.state().history.undo_len(), 0);

        assert!(reorder_components(&mut ctx, 2, 0, false).expect("重排应成功"));
        let titles: Vec<&str> = ctx
            .doc()
            .models
            .iter()
            .map(|model| model.title.as_deref().unwrap_or_default())
            .collect();
        assert_eq!(titles, ["B", "C", "A"], "A 拖到 C 上沿成为顶层");
        assert_eq!(ctx.state().history.undo_len(), 1, "一次拖拽一个撤销项");
        assert!(ctx.undo().expect("撤销应成功"));
        let titles: Vec<&str> = ctx
            .doc()
            .models
            .iter()
            .map(|model| model.title.as_deref().unwrap_or_default())
            .collect();
        assert_eq!(titles, ["A", "B", "C"]);
    }

    #[test]
    fn should_build_property_rows_for_paper_state() {
        let ctx = DesignerContext::new(doc_with(Vec::new(), 60, 40));
        let groups = property::items_for(ctx.doc(), ctx.selection());
        let model = build_property_model(&groups, "", None);
        assert_eq!(model.expanded.as_deref(), Some("面板"));
        let panel = model
            .groups
            .iter()
            .find(|group| group.title == "面板")
            .expect("面板分组应存在");
        assert!(panel.expanded);
        let width = find_row(&model, "width");
        assert_eq!(width.editor, PropertyEditorKind::Number);
        assert_eq!(width.value, "60");
        let bg = find_row(&model, "bgColor");
        assert_eq!(bg.editor, PropertyEditorKind::Color);
        assert_eq!(bg.value, "");
        assert_eq!(bg.swatch.as_deref(), None);
        assert!(find_row(&model, "gridShow").editor == PropertyEditorKind::Bool);
        let charset = find_row(&model, "charSet");
        assert_eq!(charset.editor, PropertyEditorKind::Combo);
        assert!(charset.combo_editable, "字符集为开放词表可自由输入");
        let orientation = find_row(&model, "printOrientation");
        assert_eq!(orientation.editor, PropertyEditorKind::Combo);
        assert!(!orientation.combo_editable, "打印方向为封闭词表");
        assert!(
            model.options.iter().any(|option| option.value == "UTF-8"),
            "字符集候选进入扁平选项"
        );
        assert!(model.rows.iter().all(|row| row.editable));
    }

    #[test]
    fn should_build_single_text_rows_with_expression_and_options() {
        let mut model = text("文本", Some("<div>你好</div>"));
        model.font_family = Some("SimSun".to_owned());
        model.font_bold = true;
        model.need_print = None;
        let mut ctx = context_with(vec![model]);
        ctx.select_model_only(0);
        let groups = property::items_for(ctx.doc(), ctx.selection());
        let model = build_property_model(&groups, "", None);

        let content = find_row(&model, "codeText");
        assert_eq!(content.value, "你好", "text 内容剥除 5 字符前缀");
        assert!(content.expression);
        assert_eq!(content.editor, PropertyEditorKind::Text);

        let font = find_row(&model, "fontFamily");
        assert_eq!(font.editor, PropertyEditorKind::Combo);
        assert_eq!(font.value, "SimSun");
        assert!(font.editable, "字体为开放词表");
        assert!(font.combo_editable, "开放词表可自由输入");
        let font_index = model
            .rows
            .iter()
            .position(|row| row.key == "fontFamily")
            .expect("字体行应存在");
        assert!(
            model
                .options
                .iter()
                .any(|option| option.label == "SimSun" && option.row == font_index)
        );

        let bold = find_row(&model, "fontBold");
        assert_eq!(bold.editor, PropertyEditorKind::Bool);
        assert!(bold.checked);

        let print = find_row(&model, "needPrint");
        assert_eq!(print.editor, PropertyEditorKind::Combo);
        assert_eq!(print.value, "Y");
        assert!(!print.combo_editable, "可打印为封闭下拉");
        assert!(!find_row(&model, "rotate").combo_editable);
        let print_index = model
            .rows
            .iter()
            .position(|row| row.key == "needPrint")
            .expect("可打印行应存在");
        assert_eq!(
            model
                .options
                .iter()
                .filter(|option| option.row == print_index)
                .count(),
            2
        );
    }

    #[test]
    fn should_build_batch_rows_with_actions() {
        let mut ctx = context_with(vec![text("A", None), text("B", None)]);
        ctx.set_model_selection([0, 1]);
        let groups = property::items_for(ctx.doc(), ctx.selection());
        let model = build_property_model(&groups, "", None);
        assert_eq!(model.groups.len(), 1);
        let delete = find_row(&model, "actionDelete");
        assert_eq!(delete.editor, PropertyEditorKind::Action);
        assert!(!delete.editable);
        let need_print = find_row(&model, "needPrint");
        assert_eq!(need_print.value, "Y");
        assert_eq!(
            batch_action_for(&groups, "actionLeft"),
            Some(super::BatchAction::Align(AlignAction::Left))
        );
        assert_eq!(
            batch_action_for(&groups, "actionDelete"),
            Some(super::BatchAction::DeleteSelected)
        );
        assert_eq!(batch_action_for(&groups, "needPrint"), None);
    }

    #[test]
    fn should_filter_property_rows_and_drop_empty_groups() {
        let mut ctx = context_with(vec![text("A", Some("<div>A</div>"))]);
        ctx.select_model_only(0);
        let groups = property::items_for(ctx.doc(), ctx.selection());
        let filtered = build_property_model(&groups, "字号", None);
        assert_eq!(filtered.rows.len(), 1);
        assert_eq!(filtered.rows[0].key, "fontSize");
        assert_eq!(filtered.groups.len(), 1);
        assert_eq!(filtered.groups[0].title, "文本");
        assert!(filtered.groups[0].expanded);

        let filtered = build_property_model(&groups, "不存在", None);
        assert!(filtered.rows.is_empty());
        assert!(filtered.groups.is_empty());
        assert_eq!(filtered.expanded, None);

        let collapsed = build_property_model(&groups, "", Some(""));
        assert_eq!(collapsed.expanded, None, "空串表示显式全部收起");
        assert!(collapsed.groups.iter().all(|group| !group.expanded));
        let unknown = build_property_model(&groups, "", Some("不存在的分组"));
        assert_eq!(
            unknown.expanded.as_deref(),
            Some("基础"),
            "失效名回退首个分类"
        );
    }

    #[test]
    fn should_build_flat_property_model_in_insertion_order_without_groups() {
        let mut ctx = context_with(vec![text("A", Some("<div>A</div>"))]);
        ctx.select_model_only(0);
        let groups = property::items_for(ctx.doc(), ctx.selection());
        let expected: Vec<String> = groups
            .iter()
            .flat_map(|group| group.items.iter().map(|item| item.key.clone()))
            .collect();
        let flat: Vec<_> = groups
            .clone()
            .into_iter()
            .flat_map(|group| group.items)
            .collect();
        let model = build_flat_property_model(flat, "");
        assert!(model.groups.is_empty(), "NAME 模式无分类头");
        assert_eq!(model.expanded, None, "NAME 模式无展开分组");
        let keys: Vec<String> = model.rows.iter().map(|row| row.key.clone()).collect();
        assert_eq!(keys, expected, "扁平行按 items_for 插入顺序，不排序");

        // 关键字过滤只保留匹配行，相对顺序不变。
        let flat: Vec<_> = groups.into_iter().flat_map(|group| group.items).collect();
        let filtered = build_flat_property_model(flat, "字号");
        assert_eq!(filtered.rows.len(), 1);
        assert_eq!(filtered.rows[0].key, "fontSize");
        assert!(filtered.groups.is_empty());
    }

    #[test]
    fn should_apply_property_text_bool_and_reject_invalid() {
        let mut ctx = DesignerContext::new(doc_with(Vec::new(), 60, 40));
        assert!(apply_text(&mut ctx, "width", "70").expect("宽度应写回"));
        assert_eq!(ctx.doc().paper.width, 70);
        assert_eq!(ctx.state().history.undo_len(), 1);
        let error = apply_text(&mut ctx, "width", "abc").expect_err("非法数字应失败");
        assert!(error.to_string().contains("必须为整数"));
        assert_eq!(ctx.doc().paper.width, 70);

        let mut ctx = context_with(vec![text("A", Some("<div>旧</div>"))]);
        ctx.select_model_only(0);
        assert!(apply_text(&mut ctx, "codeText", "新").expect("内容应写回"));
        assert_eq!(
            ctx.doc().models[0].code_text.as_deref(),
            Some("<div>新</div>")
        );
        assert!(apply_bool(&mut ctx, "fontBold", true).expect("布尔写回应成功"));
        assert!(ctx.doc().models[0].font_bold);
        assert_eq!(ctx.state().history.undo_len(), 2);

        let mut wide = text("B", None);
        wide.width = 20;
        let mut ctx = context_with(vec![text("A", None), wide]);
        ctx.set_model_selection([0, 1]);
        let groups = property::items_for(ctx.doc(), ctx.selection());
        let action = batch_action_for(&groups, "actionEqualWidth").expect("动作应存在");
        assert!(apply_batch_action(&mut ctx, action).expect("等宽应成功"));
        assert_eq!(ctx.doc().models[1].width, ctx.doc().models[0].width);
    }

    #[test]
    fn should_insert_fx_token_at_property_caret() {
        let mut ctx = context_with(vec![text("A", Some("<div>AB</div>"))]);
        ctx.select_model_only(0);
        assert!(insert_fx_into_property(&mut ctx, "codeText", 1, "mtrl_code").expect("插入应成功"));
        assert_eq!(
            ctx.doc().models[0].code_text.as_deref(),
            Some("<div>A$P{mtrl_code}B</div>")
        );
        assert_eq!(ctx.state().history.undo_len(), 1);

        let error =
            insert_fx_into_property(&mut ctx, "fontBold", 0, "x").expect_err("非表达式应失败");
        assert!(error.to_string().contains("不支持字段插入"));
        let error = insert_fx_into_property(&mut ctx, "codeText", 0, "  ").expect_err("空白应失败");
        assert!(error.to_string().contains("字段标识不能为空"));
    }

    #[test]
    fn should_build_and_filter_fx_rows() {
        let ctx = populated_context();
        let titles = fx_group_titles(ctx.doc());
        assert_eq!(titles, ["普通字段", "计算字段", "自定义变量", "系统变量"]);
        let rows = fx_rows(ctx.doc(), "");
        assert!(
            rows.iter()
                .any(|row| row.id == "mtrl_code" && row.group == 0)
        );
        assert!(
            rows.iter()
                .any(|row| row.id == "full_name" && row.group == 1)
        );
        assert!(rows.iter().any(|row| row.id == "seq_no" && row.group == 2));
        assert_eq!(rows.iter().filter(|row| row.group == 3).count(), 7);

        let filtered = fx_rows(ctx.doc(), "MTRL");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].id, "mtrl_code");
        let filtered = fx_rows(ctx.doc(), "完整");
        assert_eq!(filtered[0].id, "full_name");
        assert!(fx_rows(ctx.doc(), "不存在").is_empty());
    }

    #[test]
    fn should_parse_swatch_colors() {
        assert_eq!(parse_swatch(Some("#abc")), [170, 187, 204, 255]);
        assert_eq!(parse_swatch(Some("#112233")), [17, 34, 51, 255]);
        assert_eq!(parse_swatch(Some("0x102030")), [16, 32, 48, 255]);
        assert_eq!(parse_swatch(Some("#11223344")), [17, 34, 51, 68]);
        assert_eq!(parse_swatch(None), [0, 0, 0, 0]);
        assert_eq!(parse_swatch(Some("not-a-color")), [0, 0, 0, 0]);
    }

    #[test]
    fn should_build_data_model_with_groups_and_rows() {
        let ctx = populated_context();
        let model = build_data_model(ctx.doc(), &HashSet::new());
        let titles: Vec<&str> = model
            .groups
            .iter()
            .map(|group| group.title.as_str())
            .collect();
        assert_eq!(
            titles,
            ["数据源", "数据集", "查询参数", "自定义变量", "系统变量"]
        );
        assert_eq!(
            model
                .groups
                .iter()
                .map(|group| group.count)
                .collect::<Vec<_>>(),
            [1, 1, 1, 1, 7]
        );
        assert!(model.groups.iter().all(|group| group.expanded));

        let kinds: Vec<DataRowKind> = model.rows.iter().map(|row| row.kind).collect();
        for kind in [
            DataRowKind::Source,
            DataRowKind::AddSource,
            DataRowKind::SourceCaption,
            DataRowKind::Dataset,
            DataRowKind::Field,
            DataRowKind::FieldAdd,
            DataRowKind::QueryParam,
            DataRowKind::AddQueryParam,
            DataRowKind::AddVariable,
            DataRowKind::Import,
            DataRowKind::Variable,
            DataRowKind::System,
        ] {
            assert!(kinds.contains(&kind), "应包含 {kind:?}");
        }

        let field = model
            .rows
            .iter()
            .find(|row| row.kind == DataRowKind::Field && !row.calc)
            .expect("普通字段行");
        assert_eq!(field.id, "mtrl_code");
        assert!(field.insertable);
        assert_eq!(field.source, 0);
        assert_eq!(field.dataset, 0);
        assert_eq!(field.index, 0);
        let calc = model
            .rows
            .iter()
            .find(|row| row.kind == DataRowKind::Field && row.calc)
            .expect("计算字段行");
        assert_eq!(calc.id, "full_name");

        let param = model
            .rows
            .iter()
            .find(|row| row.kind == DataRowKind::QueryParam)
            .expect("查询参数行");
        assert!(param.first && param.last);
        assert_eq!(param.badge, "文本");

        let source = model
            .rows
            .iter()
            .find(|row| row.kind == DataRowKind::Source)
            .expect("数据源行");
        assert_eq!(source.name, "生产库");
        assert_eq!(source.badge, "数据库");

        let dataset = model
            .rows
            .iter()
            .find(|row| row.kind == DataRowKind::Dataset)
            .expect("数据集行");
        assert_eq!(dataset.name, "物料表");
        assert_eq!(dataset.badge, "2 字段");
        let variables = model
            .rows
            .iter()
            .filter(|row| row.kind == DataRowKind::Variable)
            .count();
        assert_eq!(variables, 1);
        assert_eq!(
            model
                .rows
                .iter()
                .filter(|row| row.kind == DataRowKind::System)
                .count(),
            7
        );

        let mut collapsed = HashSet::new();
        collapsed.insert(DataGroup::Sources);
        let model = build_data_model(ctx.doc(), &collapsed);
        assert!(!find_group(&model, DataGroup::Sources).expanded);
        assert!(
            !model
                .rows
                .iter()
                .any(|row| row.group == 0 && row.kind == DataRowKind::Source),
            "折叠分组不产生行"
        );
        assert!(model.rows.iter().any(|row| row.group == 1));
    }

    #[test]
    fn should_insert_field_reference_into_focused_content_model() {
        let mut ctx = context_with(vec![text("A", Some("<div>A</div>"))]);
        ctx.select_model_only(0);
        assert!(insert_field_reference_action(&mut ctx, "mtrl_code").expect("插入应成功"));
        assert_eq!(
            ctx.doc().models[0].code_text.as_deref(),
            Some("<div>A$P{mtrl_code}</div>")
        );
        assert_eq!(ctx.state().history.undo_len(), 1);

        let error = insert_field_reference_action(&mut ctx, "  ").expect_err("空白标识应失败");
        assert!(error.to_string().contains("字段标识不能为空"));
        ctx.clear_selection();
        let error = insert_field_reference_action(&mut ctx, "x").expect_err("无选中应失败");
        assert!(error.to_string().contains("请先选中一个内容型组件"));
    }

    #[test]
    fn should_apply_source_dataset_field_param_and_variable_forms() {
        let mut ctx = DesignerContext::new(DesignerDoc::new_blank());
        let source_form = DataSourceForm {
            name: "生产库".to_owned(),
            jdbc_url: "jdbc:sqlite:demo.db".to_owned(),
            ..DataSourceForm::default()
        };
        assert!(apply_source_form(&mut ctx, None, &source_form).expect("新增数据源应成功"));
        assert_eq!(
            ctx.doc()
                .panel
                .datasource_list
                .as_deref()
                .map(|sources| sources.len()),
            Some(1)
        );
        assert_eq!(ctx.state().history.undo_len(), 1);

        let existing = doc_source(ctx.doc(), 0).clone();
        let mut rename = DataSourceForm::from_source(&existing);
        rename.name = "改名库".to_owned();
        assert!(apply_source_form(&mut ctx, Some(0), &rename).expect("替换数据源应成功"));
        assert_eq!(doc_source(ctx.doc(), 0).name.as_deref(), Some("改名库"));
        assert_eq!(
            ctx.doc()
                .panel
                .datasource_list
                .as_deref()
                .map(|sources| sources.len()),
            Some(1),
            "替换不新增"
        );

        let source = doc_source(ctx.doc(), 0).clone();
        let mut dataset_form = DatasetForm::new(&source, None);
        dataset_form.name = "物料表".to_owned();
        dataset_form.query = "SELECT 1".to_owned();
        dataset_form.fields.push(PanelField {
            id: Some("code".to_owned()),
            ..PanelField::default()
        });
        assert!(apply_dataset_form(&mut ctx, 0, None, &dataset_form).expect("新增数据集应成功"));
        assert_eq!(doc_source(ctx.doc(), 0).datasets.len(), 1);
        assert!(apply_dataset_form(&mut ctx, 9, None, &dataset_form).is_err());

        let field = FieldForm {
            calc: false,
            id: "code2".to_owned(),
            name: "第二字段".to_owned(),
            field_type: Some("text".to_owned()),
            format: String::new(),
            formula: String::new(),
        }
        .to_field();
        assert!(apply_field_form(&mut ctx, 0, 0, None, false, field).expect("新增字段应成功"));
        assert_eq!(doc_source(ctx.doc(), 0).datasets[0].fields.len(), 2);
        assert!(
            apply_field_form(
                &mut ctx,
                0,
                0,
                Some(1),
                false,
                PanelField {
                    id: Some("code3".to_owned()),
                    ..PanelField::default()
                }
            )
            .expect("替换字段应成功")
        );
        assert_eq!(
            doc_source(ctx.doc(), 0).datasets[0].fields[1].id.as_deref(),
            Some("code3")
        );
        assert!(
            apply_field_form(
                &mut ctx,
                0,
                9,
                None,
                false,
                PanelField {
                    id: Some("x".to_owned()),
                    ..PanelField::default()
                }
            )
            .is_err()
        );

        let param_form = QueryParamForm {
            id: "mtrl_code".to_owned(),
            name: "物料编码".to_owned(),
            ..QueryParamForm::default()
        };
        assert!(apply_query_param_form(&mut ctx, None, &param_form).expect("新增参数应成功"));
        let mut renamed = param_form.clone();
        renamed.name = "编码".to_owned();
        assert!(apply_query_param_form(&mut ctx, Some(0), &renamed).expect("替换参数应成功"));
        assert_eq!(
            ctx.doc()
                .panel
                .query_param_list
                .as_deref()
                .and_then(|params| params.first())
                .and_then(|param| param.name.as_deref()),
            Some("编码")
        );

        let variable_form = VariableForm {
            id: "seq_no".to_owned(),
            name: "流水号".to_owned(),
            ..VariableForm::default()
        };
        assert!(apply_variable_form(&mut ctx, None, &variable_form).expect("新增变量应成功"));
        let mut renamed = variable_form.clone();
        renamed.value = "0001".to_owned();
        assert!(apply_variable_form(&mut ctx, Some(0), &renamed).expect("替换变量应成功"));
        assert_eq!(
            ctx.doc()
                .panel
                .model_parameter_list
                .as_deref()
                .and_then(|variables| variables.first())
                .and_then(|variable| variable.value.as_deref()),
            Some("0001")
        );
    }

    #[test]
    fn should_delete_move_and_import_data_rows() {
        let mut ctx = populated_context();
        assert!(delete_source(&mut ctx, 0).expect("删除数据源应成功"));
        assert_eq!(
            ctx.doc()
                .panel
                .datasource_list
                .as_deref()
                .map(|sources| sources.len()),
            Some(0)
        );
        assert!(ctx.undo().expect("撤销应成功"));

        assert!(delete_dataset(&mut ctx, 0, 0).expect("删除数据集应成功"));
        assert_eq!(doc_source(ctx.doc(), 0).datasets.len(), 0);
        assert!(!delete_dataset(&mut ctx, 0, 9).expect("越界应无变化"));
        assert!(ctx.undo().expect("撤销应成功"));

        ctx.run_data_edit(|doc, _| {
            doc.panel.query_param_list = Some(Vec::new());
            Ok(())
        })
        .expect("重置参数列表应成功");
        for id in ["a", "b", "c"] {
            let form = QueryParamForm {
                id: id.to_owned(),
                ..QueryParamForm::default()
            };
            apply_query_param_form(&mut ctx, None, &form).expect("新增参数应成功");
        }
        assert!(move_query_param_action(&mut ctx, 0, 1).expect("下移应成功"));
        let ids: Vec<&str> = ctx
            .doc()
            .panel
            .query_param_list
            .as_deref()
            .expect("参数列表")
            .iter()
            .filter_map(|param| param.id.as_deref())
            .collect();
        assert_eq!(ids, ["b", "a", "c"]);
        assert!(delete_query_param(&mut ctx, 1).expect("删除参数应成功"));
        assert_eq!(
            ctx.doc()
                .panel
                .query_param_list
                .as_deref()
                .map(|params| params.len()),
            Some(2)
        );

        let imported =
            super::import_variables_action(&mut ctx, "batch_no,批次号\n非法id,x\nseq_no,重复")
                .expect("导入应成功");
        assert_eq!(imported.accepted.len(), 1);
        assert_eq!(imported.rejected.len(), 2);
        assert!(delete_variable(&mut ctx, 0).expect("删除变量应成功"));
    }

    #[test]
    fn should_collect_field_ids_and_upsert_drafts() {
        let fields = vec![PanelField {
            id: Some("a".to_owned()),
            ..PanelField::default()
        }];
        let calc = vec![PanelField {
            id: Some("b".to_owned()),
            ..PanelField::default()
        }];
        assert_eq!(
            collect_field_ids(&fields, &calc, None),
            HashSet::from(["a".to_owned(), "b".to_owned()])
        );
        assert_eq!(
            collect_field_ids(&fields, &calc, Some((false, 0))),
            HashSet::from(["b".to_owned()])
        );

        let mut drafts = vec![PanelField {
            id: Some("a".to_owned()),
            ..PanelField::default()
        }];
        upsert_field(
            &mut drafts,
            Some(0),
            PanelField {
                id: Some("a2".to_owned()),
                ..PanelField::default()
            },
        );
        assert_eq!(drafts[0].id.as_deref(), Some("a2"));
        upsert_field(
            &mut drafts,
            Some(9),
            PanelField {
                id: Some("b".to_owned()),
                ..PanelField::default()
            },
        );
        assert_eq!(drafts.len(), 2);
        assert_eq!(DATA_ACTION_ADD, 5, "动作编码与 Slint 契约一致");
    }

    #[test]
    fn should_mark_active_fx_groups_and_hide_empty() {
        let ctx = populated_context();
        let all = fx_rows(ctx.doc(), "");
        assert_eq!(fx_active_groups(4, &all), [true, true, true, true]);
        let fields_only = fx_rows(ctx.doc(), "MTRL");
        assert_eq!(
            fx_active_groups(4, &fields_only),
            [true, false, false, false],
            "过滤后无可见字段的分组不显示标题"
        );
        assert_eq!(fx_active_groups(4, &[]), [false, false, false, false]);
    }

    #[test]
    fn should_distinguish_add_field_calc_requests_and_row_flags() {
        let ctx = populated_context();
        let model = build_data_model(ctx.doc(), &HashSet::new());
        let adds: Vec<(i32, i32, bool)> = model
            .rows
            .iter()
            .filter(|row| row.kind == DataRowKind::FieldAdd)
            .map(|row| (row.source, row.dataset, row.calc))
            .collect();
        assert_eq!(
            adds,
            [(0, 0, false), (0, 0, true)],
            "普通/计算字段新增行各自携带 calc 标记且 index 保持 -1"
        );
        let add_rows: Vec<&super::DataRowView> = model
            .rows
            .iter()
            .filter(|row| row.kind == DataRowKind::FieldAdd)
            .collect();
        assert!(add_rows.iter().all(|row| row.index == -1));

        let normal = field_add_request(0, 2, false).expect("普通字段请求应有效");
        assert_eq!(
            normal,
            FieldAddRequest {
                source: 0,
                dataset: 2,
                calc: false
            }
        );
        let calc = field_add_request(0, 2, true).expect("计算字段请求应有效");
        assert!(calc.calc, "显式 calc 标记决定打开计算字段弹窗");
        assert!(field_add_request(-1, 0, false).is_none());
        assert!(field_add_request(0, -1, true).is_none());
    }

    #[test]
    fn should_count_text_and_combo_focus_for_shortcut_gating() {
        let mut counter = TextFocusCounter::new();
        assert!(!counter.active());
        assert!(counter.apply(true));
        assert_eq!(counter.count(), 1);
        assert!(counter.apply(true));
        assert_eq!(counter.count(), 2, "嵌套/切换输入时计数叠加");
        assert!(counter.apply(false));
        assert_eq!(counter.count(), 1);
        assert!(counter.active());
        assert!(!counter.apply(false));
        assert_eq!(counter.count(), 0);
        assert!(!counter.apply(false), "失去焦点多于获得时钳制为 0");
        assert_eq!(counter.count(), 0);
        assert!(counter.apply(true));
        counter.reset();
        assert!(!counter.active());
        assert_eq!(counter.count(), 0);
    }
}
