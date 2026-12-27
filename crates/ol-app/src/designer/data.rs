//! 设计器数据页纯模型：五分组树、字段/变量聚合、标识校验与数据列表增删改。
//!
//! 核心逻辑：与源 `DesignerDataPane` + `PanelDataSupport` 对齐——树固定五组
//! （数据源/数据集/查询参数/自定义变量/系统变量），每组携带展示顺序与行项；
//! 自定义变量单独作为参数传入（调用方通常传面板的 `model_parameter_list`），
//! 其余列表直接读 [`DesignerDoc::panel`]。字段/变量/查询参数的增删改与上下移
//! 均为纯列表操作，供视图层包进一次 `run_data_edit` 形成独立撤销项。
//!
//! 设计意图：本模块不依赖 Slint 或任何界面控件；展示文案（空态/分组名/类型徽标）
//! 以常量与行项字段提供，折叠状态、双击插入后的画布重建等视图行为由 Task 8 消费。

use std::collections::HashSet;

use ol_core::error::{AppError, BusinessCode};
use ol_core::javacompat::str::{java_is_blank, java_trim, split_java_lines};
use ol_core::print::model::{
    ModelParameter, PanelDataSource, PanelDataset, PanelField, PanelQueryParam, PrintPanel,
};

use super::context::DesignerSelection;
use super::model::DesignerDoc;
use super::property::text_display_content;
use super::toolbox::wrap_text_content;

/// 系统变量清单（ID → 显示名，顺序对齐源 `PanelDataSupport.systemVariables`）。
pub const SYSTEM_VARIABLES: [(&str, &str); 7] = [
    ("currentPage", "当前页码"),
    ("totalPage", "总页数"),
    ("Page X of Y", "页码（第X页/共Y页）"),
    ("Date", "日期"),
    ("Time", "时间"),
    ("Datetime", "日期时间"),
    ("tableSort", "表格序号"),
];

/// 数据源分组标题。
pub const GROUP_SOURCES: &str = "数据源";
/// 数据集分组标题。
pub const GROUP_DATASETS: &str = "数据集";
/// 查询参数分组标题。
pub const GROUP_QUERY_PARAMS: &str = "查询参数";
/// 自定义变量分组标题。
pub const GROUP_VARIABLES: &str = "自定义变量";
/// 系统变量分组标题。
pub const GROUP_SYSTEM: &str = "系统变量";

/// 数据源分组空态文案。
pub const EMPTY_SOURCES: &str = "暂无数据源，点击下方添加";
/// 数据集分组无数据源时的空态文案。
pub const EMPTY_DATASETS_NO_SOURCE: &str = "暂无数据集，请先添加数据源";
/// 数据集分组空态文案。
pub const EMPTY_DATASETS: &str = "暂无数据集";
/// 查询参数分组空态文案。
pub const EMPTY_QUERY_PARAMS: &str = "暂无查询参数";
/// 自定义变量分组空态文案。
pub const EMPTY_VARIABLES: &str = "暂无自定义变量";

/// 新增数据源链接文案。
pub const ADD_SOURCE_LABEL: &str = "＋ 数据源";
/// 新增数据集链接文案。
pub const ADD_DATASET_LABEL: &str = "＋ 数据集";
/// 新增字段链接文案。
pub const ADD_FIELD_LABEL: &str = "＋ 字段";
/// 新增计算字段链接文案。
pub const ADD_CALC_FIELD_LABEL: &str = "＋ 计算字段";
/// 新增查询参数链接文案。
pub const ADD_QUERY_PARAM_LABEL: &str = "＋ 查询参数";
/// 新增变量链接文案。
pub const ADD_VARIABLE_LABEL: &str = "＋ 新增变量";
/// 批量导入变量链接文案。
pub const IMPORT_VARIABLES_LABEL: &str = "导入";

/// 未命名数据源回退文案。
pub const UNNAMED_SOURCE: &str = "未命名数据源";
/// 未命名数据集回退文案。
pub const UNNAMED_DATASET: &str = "未命名数据集";

/// 支持内容表达式插入的组件类型（源数据页规则，不含 richtext）。
pub const DATA_CONTENT_CLASSIFIES: [&str; 5] = ["text", "varText", "barcode", "qrcode", "image"];

/// 数据页分组。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DataGroup {
    /// 数据源。
    Sources,
    /// 数据集（按数据源分组展示）。
    Datasets,
    /// 查询参数。
    QueryParams,
    /// 自定义变量。
    Variables,
    /// 系统变量。
    System,
}

impl DataGroup {
    /// 分组展示顺序（同时决定页面五组顺序）。
    pub const ORDER: [DataGroup; 5] = [
        DataGroup::Sources,
        DataGroup::Datasets,
        DataGroup::QueryParams,
        DataGroup::Variables,
        DataGroup::System,
    ];

    /// 分组标题。
    pub fn label(self) -> &'static str {
        match self {
            DataGroup::Sources => GROUP_SOURCES,
            DataGroup::Datasets => GROUP_DATASETS,
            DataGroup::QueryParams => GROUP_QUERY_PARAMS,
            DataGroup::Variables => GROUP_VARIABLES,
            DataGroup::System => GROUP_SYSTEM,
        }
    }
}

/// 数据页树节点：一个分组及其行项。
#[derive(Debug, Clone, PartialEq)]
pub struct DataNode {
    /// 分组标识。
    pub group: DataGroup,
    /// 分组标题（与 [`DataGroup::label`] 一致，便于视图直接展示）。
    pub title: &'static str,
    /// 分组条目数（数据集组为全部数据源下的数据集总数）。
    pub count: usize,
    /// 行项，按渲染顺序排列。
    pub items: Vec<DataTreeItem>,
}

/// 数据页行项。
#[derive(Debug, Clone, PartialEq)]
pub enum DataTreeItem {
    /// 分组空态提示。
    Empty {
        /// 提示文案。
        text: &'static str,
    },
    /// 数据源行。
    Source {
        /// 数据源下标。
        index: usize,
        /// 显示名称（空白回退「未命名数据源」）。
        name: String,
        /// 类型徽标（数据库/Excel/JSON；未知类型原样）。
        type_label: String,
    },
    /// 数据集分组中的数据源标题行。
    SourceCaption {
        /// 数据源下标。
        source_index: usize,
        /// 显示名称（空白回退「未命名数据源」）。
        name: String,
    },
    /// 数据集行。
    Dataset {
        /// 所属数据源下标。
        source_index: usize,
        /// 数据集下标。
        dataset_index: usize,
        /// 显示名称（空白回退「未命名数据集」）。
        name: String,
        /// 字段总数（普通字段 + 计算字段）。
        field_count: usize,
    },
    /// 字段行（普通或计算）。
    Field {
        /// 所属数据源下标。
        source_index: usize,
        /// 所属数据集下标。
        dataset_index: usize,
        /// 字段在对应字段列表中的下标。
        field_index: usize,
        /// 是否计算字段。
        calc: bool,
        /// 字段标识（`$P{id}` 引用名，可能为空）。
        id: String,
        /// 显示名称（可能为空）。
        name: String,
    },
    /// 查询参数行。
    QueryParam {
        /// 参数下标。
        index: usize,
        /// 参数标识（对应取数语句中的 `:param`）。
        id: String,
        /// 显示名称。
        name: String,
        /// 类型徽标（文本/数字/日期/…）。
        type_label: String,
        /// 是否首位（上移禁用）。
        first: bool,
        /// 是否末位（下移禁用）。
        last: bool,
    },
    /// 自定义变量行。
    Variable {
        /// 变量下标。
        index: usize,
        /// 变量标识。
        id: String,
        /// 显示名称。
        name: String,
    },
    /// 系统变量行。
    SystemVariable {
        /// 系统变量下标。
        index: usize,
        /// 变量标识（固定清单）。
        id: &'static str,
        /// 显示名称（固定清单）。
        name: &'static str,
    },
    /// 新增数据源动作。
    AddSource,
    /// 新增数据集动作（紧随对应数据源标题，源标题行的「+ 新增数据集」按钮）。
    AddDataset {
        /// 所属数据源下标。
        source_index: usize,
    },
    /// 新增字段/计算字段动作。
    AddField {
        /// 所属数据源下标。
        source_index: usize,
        /// 所属数据集下标。
        dataset_index: usize,
        /// 是否计算字段。
        calc: bool,
    },
    /// 新增查询参数动作。
    AddQueryParam,
    /// 新增自定义变量动作。
    AddVariable,
    /// 批量导入变量动作。
    ImportVariables,
}

/// 构建五分组数据树。
///
/// 形参 `doc`：设计器文档（读取数据源/数据集/查询参数列表）；
/// 形参 `panel_parameters`：自定义变量列表（通常为 `doc.panel.model_parameter_list` 的切片）。
pub fn build_data_tree(doc: &DesignerDoc, panel_parameters: &[ModelParameter]) -> Vec<DataNode> {
    let no_sources: &[PanelDataSource] = &[];
    let sources = doc.panel.datasource_list.as_deref().unwrap_or(no_sources);
    let no_params: &[PanelQueryParam] = &[];
    let query_params = doc.panel.query_param_list.as_deref().unwrap_or(no_params);
    vec![
        build_source_group(sources),
        build_dataset_group(sources),
        build_query_param_group(query_params),
        build_variable_group(panel_parameters),
        build_system_group(),
    ]
}

/// 构建五分组数据树（自定义变量取面板列表）。
///
/// 形参 `doc`：设计器文档。
pub fn build_data_tree_from_doc(doc: &DesignerDoc) -> Vec<DataNode> {
    let parameters = doc
        .panel
        .model_parameter_list
        .as_deref()
        .unwrap_or_default();
    build_data_tree(doc, parameters)
}

/// 构建数据源分组。
///
/// 形参 `sources`：数据源列表。
fn build_source_group(sources: &[PanelDataSource]) -> DataNode {
    let mut items = Vec::with_capacity(sources.len() + 2);
    if sources.is_empty() {
        items.push(DataTreeItem::Empty {
            text: EMPTY_SOURCES,
        });
    }
    for (index, source) in sources.iter().enumerate() {
        items.push(DataTreeItem::Source {
            index,
            name: text_or(source.name.as_deref(), UNNAMED_SOURCE),
            type_label: source_type_label(source.r#type.as_deref()),
        });
    }
    items.push(DataTreeItem::AddSource);
    DataNode {
        group: DataGroup::Sources,
        title: GROUP_SOURCES,
        count: sources.len(),
        items,
    }
}

/// 构建数据集分组（按数据源分组展示）。
///
/// 形参 `sources`：数据源列表。
fn build_dataset_group(sources: &[PanelDataSource]) -> DataNode {
    let mut items = Vec::new();
    let dataset_count: usize = sources.iter().map(|source| source.datasets.len()).sum();
    if sources.is_empty() {
        items.push(DataTreeItem::Empty {
            text: EMPTY_DATASETS_NO_SOURCE,
        });
    }
    for (source_index, source) in sources.iter().enumerate() {
        items.push(DataTreeItem::SourceCaption {
            source_index,
            name: text_or(source.name.as_deref(), UNNAMED_SOURCE),
        });
        items.push(DataTreeItem::AddDataset { source_index });
        if source.datasets.is_empty() {
            items.push(DataTreeItem::Empty {
                text: EMPTY_DATASETS,
            });
        }
        for (dataset_index, dataset) in source.datasets.iter().enumerate() {
            items.push(DataTreeItem::Dataset {
                source_index,
                dataset_index,
                name: text_or(dataset.name.as_deref(), UNNAMED_DATASET),
                field_count: dataset.fields.len() + dataset.calc_fields.len(),
            });
            for (field_index, field) in dataset.fields.iter().enumerate() {
                items.push(field_item(
                    source_index,
                    dataset_index,
                    field_index,
                    field,
                    false,
                ));
            }
            for (field_index, field) in dataset.calc_fields.iter().enumerate() {
                items.push(field_item(
                    source_index,
                    dataset_index,
                    field_index,
                    field,
                    true,
                ));
            }
            items.push(DataTreeItem::AddField {
                source_index,
                dataset_index,
                calc: false,
            });
            items.push(DataTreeItem::AddField {
                source_index,
                dataset_index,
                calc: true,
            });
        }
    }
    DataNode {
        group: DataGroup::Datasets,
        title: GROUP_DATASETS,
        count: dataset_count,
        items,
    }
}

/// 构造字段行项。
///
/// 形参 `source_index`：所属数据源下标；
/// 形参 `dataset_index`：所属数据集下标；
/// 形参 `field_index`：字段在对应列表中的下标；
/// 形参 `field`：字段定义；
/// 形参 `calc`：是否计算字段。
fn field_item(
    source_index: usize,
    dataset_index: usize,
    field_index: usize,
    field: &PanelField,
    calc: bool,
) -> DataTreeItem {
    DataTreeItem::Field {
        source_index,
        dataset_index,
        field_index,
        calc,
        id: field.id.clone().unwrap_or_default(),
        name: field.name.clone().unwrap_or_default(),
    }
}

/// 构建查询参数分组。
///
/// 形参 `params`：查询参数列表。
fn build_query_param_group(params: &[PanelQueryParam]) -> DataNode {
    let mut items = Vec::with_capacity(params.len() + 2);
    if params.is_empty() {
        items.push(DataTreeItem::Empty {
            text: EMPTY_QUERY_PARAMS,
        });
    }
    for (index, param) in params.iter().enumerate() {
        items.push(DataTreeItem::QueryParam {
            index,
            id: param.id.clone().unwrap_or_default(),
            name: param.name.clone().unwrap_or_default(),
            type_label: query_param_type_label(param.r#type.as_deref()),
            first: index == 0,
            last: index + 1 == params.len(),
        });
    }
    items.push(DataTreeItem::AddQueryParam);
    DataNode {
        group: DataGroup::QueryParams,
        title: GROUP_QUERY_PARAMS,
        count: params.len(),
        items,
    }
}

/// 构建自定义变量分组。
///
/// 形参 `variables`：自定义变量列表。
fn build_variable_group(variables: &[ModelParameter]) -> DataNode {
    let mut items = Vec::with_capacity(variables.len() + 3);
    items.push(DataTreeItem::AddVariable);
    items.push(DataTreeItem::ImportVariables);
    if variables.is_empty() {
        items.push(DataTreeItem::Empty {
            text: EMPTY_VARIABLES,
        });
    }
    for (index, variable) in variables.iter().enumerate() {
        items.push(DataTreeItem::Variable {
            index,
            id: variable.id.clone().unwrap_or_default(),
            name: variable.text.clone().unwrap_or_default(),
        });
    }
    DataNode {
        group: DataGroup::Variables,
        title: GROUP_VARIABLES,
        count: variables.len(),
        items,
    }
}

/// 构建系统变量分组（固定 7 项，只读展示）。
fn build_system_group() -> DataNode {
    let items = SYSTEM_VARIABLES
        .iter()
        .enumerate()
        .map(|(index, (id, name))| DataTreeItem::SystemVariable { index, id, name })
        .collect();
    DataNode {
        group: DataGroup::System,
        title: GROUP_SYSTEM,
        count: SYSTEM_VARIABLES.len(),
        items,
    }
}

/// 返回文本或回退文案（Java `isBlank` 判定空白）。
///
/// 形参 `value`：原始文本；
/// 形参 `fallback`：空白时的回退文案。
fn text_or(value: Option<&str>, fallback: &'static str) -> String {
    match value {
        Some(text) if !java_is_blank(text) => text.to_owned(),
        _ => fallback.to_owned(),
    }
}

/// 数据源类型徽标文案。
///
/// 形参 `type_`：数据源类型（DATABASE/EXCEL/JSON_URL）。
pub fn source_type_label(type_: Option<&str>) -> String {
    match type_ {
        Some("DATABASE") => "数据库".to_owned(),
        Some("EXCEL") => "Excel".to_owned(),
        Some("JSON_URL") => "JSON".to_owned(),
        Some(other) => other.to_owned(),
        None => String::new(),
    }
}

/// 查询参数类型徽标文案。
///
/// 形参 `type_`：参数类型（text/number/date/datetime/boolean/dropdown）。
pub fn query_param_type_label(type_: Option<&str>) -> String {
    match type_ {
        Some("text") => "文本".to_owned(),
        Some("number") => "数字".to_owned(),
        Some("date") => "日期".to_owned(),
        Some("datetime") => "日期时间".to_owned(),
        Some("boolean") => "布尔".to_owned(),
        Some("dropdown") => "下拉框".to_owned(),
        Some(other) => other.to_owned(),
        None => String::new(),
    }
}

/// 校验标识符：仅 ASCII 字母、数字、下划线、短横线，且非空。
///
/// 形参 `id`：待校验标识（字段、变量、查询参数共用 `$P{id}` / `:param` 规则）。
pub fn is_valid_identifier(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// 生成模板内唯一 ID：`prefix_序号`，从 1 开始取第一个未占用序号。
///
/// 前缀为 Java 空白时回退 `id`，否则按 Java `String.trim` 去空白。
///
/// 形参 `prefix`：ID 前缀；
/// 形参 `existing`：已占用 ID 集合。
pub fn new_id(prefix: &str, existing: &HashSet<String>) -> String {
    let trimmed = java_trim(prefix);
    let base = if java_is_blank(trimmed) {
        "id"
    } else {
        trimmed
    };
    let mut index: u64 = 1;
    loop {
        let candidate = format!("{base}_{index}");
        if !existing.contains(&candidate) {
            return candidate;
        }
        index = index.saturating_add(1);
    }
}

/// 变量批量导入结果。
#[derive(Debug, Clone, PartialEq)]
pub struct ImportResult {
    /// 成功导入的变量。
    pub accepted: Vec<ModelParameter>,
    /// 被拒绝的原始行（非法标识或重名）。
    pub rejected: Vec<String>,
}

/// 批量导入变量：每行 `id[,名称]`，跳过非法标识与重名（含已存在与本次已接受）。
///
/// 空行忽略；逗号后名称空白转 `None`；行文本按 Java `String.trim` 去空白后进入拒绝列表。
///
/// 形参 `text`：多行变量文本（空串视为无输入）；
/// 形参 `existing`：已存在的模板参数列表。
pub fn import_variables(text: &str, existing: &[ModelParameter]) -> ImportResult {
    let mut used: HashSet<&str> = existing
        .iter()
        .filter_map(|parameter| parameter.id.as_deref())
        .collect();
    let mut accepted = Vec::new();
    let mut rejected = Vec::new();
    for raw_line in split_java_lines(text) {
        let line = java_trim(raw_line);
        if line.is_empty() {
            continue;
        }
        let (id, name) = match line.find(',') {
            Some(comma) => (
                java_trim(&line[..comma]),
                Some(java_trim(&line[comma + 1..])),
            ),
            None => (line, None),
        };
        if !is_valid_identifier(id) || !used.insert(id) {
            rejected.push(line.to_owned());
            continue;
        }
        let name = name.filter(|name| !name.is_empty()).map(str::to_owned);
        accepted.push(ModelParameter {
            id: Some(id.to_owned()),
            text: name,
            ..ModelParameter::default()
        });
    }
    ImportResult { accepted, rejected }
}

/// 补齐面板内可能为 null 的数据集合，保证后续可安全增删。
///
/// Rust 模型中数据源/数据集的 `datasets`/`fields`/`calc_fields` 已是 `Vec`，
/// 此处仅归一三个面板级可选列表；已有列表保持原内容（幂等）。
///
/// 形参 `panel`：模板面板。
pub fn ensure_data_structures(panel: &mut PrintPanel) {
    panel.datasource_list.get_or_insert_with(Vec::new);
    panel.query_param_list.get_or_insert_with(Vec::new);
    panel.model_parameter_list.get_or_insert_with(Vec::new);
}

/// 收集模板内全部普通字段（按数据源→数据集顺序）。
///
/// 形参 `panel`：模板面板。
pub fn all_fields(panel: &PrintPanel) -> Vec<&PanelField> {
    let mut fields = Vec::new();
    for source in panel.datasource_list.iter().flatten() {
        for dataset in &source.datasets {
            fields.extend(dataset.fields.iter());
        }
    }
    fields
}

/// 收集模板内全部计算字段（按数据源→数据集顺序）。
///
/// 形参 `panel`：模板面板。
pub fn all_calc_fields(panel: &PrintPanel) -> Vec<&PanelField> {
    let mut fields = Vec::new();
    for source in panel.datasource_list.iter().flatten() {
        for dataset in &source.datasets {
            fields.extend(dataset.calc_fields.iter());
        }
    }
    fields
}

/// 向面板追加数据源。
///
/// 形参 `panel`：模板面板；
/// 形参 `source`：待追加数据源。
pub fn add_source(panel: &mut PrintPanel, source: PanelDataSource) {
    panel
        .datasource_list
        .get_or_insert_with(Vec::new)
        .push(source);
}

/// 按下标替换数据源（保留原位置）。
///
/// 形参 `panel`：模板面板；
/// 形参 `index`：数据源下标；
/// 形参 `source`：新数据源。
pub fn replace_source(panel: &mut PrintPanel, index: usize, source: PanelDataSource) -> bool {
    match panel
        .datasource_list
        .as_mut()
        .and_then(|sources| sources.get_mut(index))
    {
        Some(slot) => {
            *slot = source;
            true
        }
        None => false,
    }
}

/// 删除指定下标的数据源（其下数据集一并移除）。
///
/// 形参 `panel`：模板面板；
/// 形参 `index`：数据源下标。
pub fn remove_source(panel: &mut PrintPanel, index: usize) -> Option<PanelDataSource> {
    let sources = panel.datasource_list.as_mut()?;
    if index < sources.len() {
        Some(sources.remove(index))
    } else {
        None
    }
}

/// 向数据源追加数据集。
///
/// 形参 `source`：数据源（可写）；
/// 形参 `dataset`：待追加数据集。
pub fn add_dataset(source: &mut PanelDataSource, dataset: PanelDataset) {
    source.datasets.push(dataset);
}

/// 按下标替换数据源下的数据集。
///
/// 形参 `source`：数据源（可写）；
/// 形参 `index`：数据集下标；
/// 形参 `dataset`：新数据集。
pub fn replace_dataset(source: &mut PanelDataSource, index: usize, dataset: PanelDataset) -> bool {
    match source.datasets.get_mut(index) {
        Some(slot) => {
            *slot = dataset;
            true
        }
        None => false,
    }
}

/// 删除数据源下指定下标的数据集。
///
/// 形参 `source`：数据源（可写）；
/// 形参 `index`：数据集下标。
pub fn remove_dataset(source: &mut PanelDataSource, index: usize) -> Option<PanelDataset> {
    if index < source.datasets.len() {
        Some(source.datasets.remove(index))
    } else {
        None
    }
}

/// 向数据集追加普通字段或计算字段。
///
/// 形参 `dataset`：数据集（可写）；
/// 形参 `field`：待追加字段；
/// 形参 `calc`：true 写入计算字段列表，false 写入普通字段列表。
pub fn add_field(dataset: &mut PanelDataset, field: PanelField, calc: bool) {
    if calc {
        dataset.calc_fields.push(field);
    } else {
        dataset.fields.push(field);
    }
}

/// 按下标替换普通字段或计算字段。
///
/// 形参 `dataset`：数据集（可写）；
/// 形参 `index`：字段下标；
/// 形参 `field`：新字段；
/// 形参 `calc`：true 替换计算字段，false 替换普通字段。
pub fn replace_field(
    dataset: &mut PanelDataset,
    index: usize,
    field: PanelField,
    calc: bool,
) -> bool {
    let fields = if calc {
        &mut dataset.calc_fields
    } else {
        &mut dataset.fields
    };
    match fields.get_mut(index) {
        Some(slot) => {
            *slot = field;
            true
        }
        None => false,
    }
}

/// 删除普通字段或计算字段。
///
/// 形参 `dataset`：数据集（可写）；
/// 形参 `index`：字段下标；
/// 形参 `calc`：true 删除计算字段，false 删除普通字段。
pub fn remove_field(dataset: &mut PanelDataset, index: usize, calc: bool) -> Option<PanelField> {
    let fields = if calc {
        &mut dataset.calc_fields
    } else {
        &mut dataset.fields
    };
    if index < fields.len() {
        Some(fields.remove(index))
    } else {
        None
    }
}

/// 向面板追加查询参数。
///
/// 形参 `panel`：模板面板；
/// 形参 `param`：待追加参数。
pub fn add_query_param(panel: &mut PrintPanel, param: PanelQueryParam) {
    panel
        .query_param_list
        .get_or_insert_with(Vec::new)
        .push(param);
}

/// 按下标替换查询参数。
///
/// 形参 `panel`：模板面板；
/// 形参 `index`：参数下标；
/// 形参 `param`：新参数。
pub fn replace_query_param(panel: &mut PrintPanel, index: usize, param: PanelQueryParam) -> bool {
    match panel
        .query_param_list
        .as_mut()
        .and_then(|params| params.get_mut(index))
    {
        Some(slot) => {
            *slot = param;
            true
        }
        None => false,
    }
}

/// 删除指定下标的查询参数。
///
/// 形参 `panel`：模板面板；
/// 形参 `index`：参数下标。
pub fn remove_query_param(panel: &mut PrintPanel, index: usize) -> Option<PanelQueryParam> {
    let params = panel.query_param_list.as_mut()?;
    if index < params.len() {
        Some(params.remove(index))
    } else {
        None
    }
}

/// 把查询参数从指定位次移动 delta 位（负数上移、正数下移），越界目标钳制到首尾。
///
/// 形参 `panel`：模板面板；
/// 形参 `from`：源位次；
/// 形参 `delta`：位移量（负上移、正下移）。
pub fn move_query_param(panel: &mut PrintPanel, from: usize, delta: i32) -> bool {
    let params = panel.query_param_list.get_or_insert_with(Vec::new);
    let len = params.len();
    if from >= len || delta == 0 {
        return false;
    }
    let target = (from as i64 + i64::from(delta)).clamp(0, len as i64 - 1) as usize;
    if target == from {
        return false;
    }
    let moved = params.remove(from);
    params.insert(target, moved);
    true
}

/// 向面板追加自定义变量。
///
/// 形参 `panel`：模板面板；
/// 形参 `variable`：待追加变量。
pub fn add_variable(panel: &mut PrintPanel, variable: ModelParameter) {
    panel
        .model_parameter_list
        .get_or_insert_with(Vec::new)
        .push(variable);
}

/// 按下标替换自定义变量。
///
/// 形参 `panel`：模板面板；
/// 形参 `index`：变量下标；
/// 形参 `variable`：新变量。
pub fn replace_variable(panel: &mut PrintPanel, index: usize, variable: ModelParameter) -> bool {
    match panel
        .model_parameter_list
        .as_mut()
        .and_then(|variables| variables.get_mut(index))
    {
        Some(slot) => {
            *slot = variable;
            true
        }
        None => false,
    }
}

/// 删除指定下标的自定义变量。
///
/// 形参 `panel`：模板面板；
/// 形参 `index`：变量下标。
pub fn remove_variable(panel: &mut PrintPanel, index: usize) -> Option<ModelParameter> {
    let variables = panel.model_parameter_list.as_mut()?;
    if index < variables.len() {
        Some(variables.remove(index))
    } else {
        None
    }
}

/// 重命名单个自定义变量的标识（不级联修改其他变量的 `parentId`，对齐源编辑弹窗）。
///
/// 标识按 Java `String.trim` 去空白后校验：非空、仅字母/数字/下划线/短横线、不与其他变量重名。
///
/// 形参 `panel`：模板面板；
/// 形参 `index`：变量下标；
/// 形参 `new_id`：新变量标识。
pub fn rename_variable(
    panel: &mut PrintPanel,
    index: usize,
    new_id: &str,
) -> Result<bool, AppError> {
    let id = java_trim(new_id);
    if id.is_empty() {
        return Err(business_error("请输入变量标识"));
    }
    if !is_valid_identifier(id) {
        return Err(business_error("变量标识仅允许字母、数字、下划线、短横线"));
    }
    let Some(variables) = panel.model_parameter_list.as_deref() else {
        return Ok(false);
    };
    if index >= variables.len() {
        return Ok(false);
    }
    if variables
        .iter()
        .enumerate()
        .any(|(position, variable)| position != index && variable.id.as_deref() == Some(id))
    {
        return Err(business_error("变量标识已存在"));
    }
    let Some(variables) = panel.model_parameter_list.as_mut() else {
        return Ok(false);
    };
    let Some(slot) = variables.get_mut(index) else {
        return Ok(false);
    };
    if slot.id.as_deref() == Some(id) {
        return Ok(false);
    }
    slot.id = Some(id.to_owned());
    Ok(true)
}

/// 设置自定义变量的默认值（`value` 字段）。
///
/// 新值按 Java `String.trim` 去空白，空白转 `None`；与现值相同返回 `false`。
///
/// 形参 `panel`：模板面板；
/// 形参 `index`：变量下标；
/// 形参 `value`：新默认值。
pub fn set_variable_default_value(
    panel: &mut PrintPanel,
    index: usize,
    value: Option<&str>,
) -> bool {
    let trimmed = value.map(java_trim).filter(|text| !text.is_empty());
    let Some(slot) = panel
        .model_parameter_list
        .as_mut()
        .and_then(|variables| variables.get_mut(index))
    else {
        return false;
    };
    let next = trimmed.map(str::to_owned);
    if slot.value == next {
        return false;
    }
    slot.value = next;
    true
}

/// 向焦点内容型组件追加 `$P{id}` 字段引用。
///
/// 仅 text/varText/barcode/qrcode/image 可插入（text 以 5 字符 `<div>` 前缀契约封装，
/// 其余直接把 token 追加到 `codeText`）；无选中、选中纸张或非内容型组件返回中文业务错误
/// 且文档保持不变。视图层应在插入后按组件类型增量刷新或整树重建（源数据页规则）。
///
/// 形参 `doc`：设计器文档（可写）；
/// 形参 `selection`：设计器选中集（焦点组件为插入目标）；
/// 形参 `target_field_id`：字段/变量标识（插入为 `$P{id}`）。
pub fn insert_field_reference(
    doc: &mut DesignerDoc,
    selection: &DesignerSelection,
    target_field_id: &str,
) -> Result<(), AppError> {
    if java_is_blank(target_field_id) {
        return Err(business_error("字段标识不能为空"));
    }
    let Some(index) = selection.focus_model() else {
        return Err(business_error("请先选中一个内容型组件"));
    };
    let Some(model) = doc.models.get_mut(index) else {
        return Err(business_error("请先选中一个内容型组件"));
    };
    let classify = model.classify.as_deref().unwrap_or_default();
    if !DATA_CONTENT_CLASSIFIES.contains(&classify) {
        return Err(business_error("该组件类型不支持内容表达式"));
    }
    let token = format!("$P{{{target_field_id}}}");
    if classify == "text" {
        let next = format!("{}{token}", text_display_content(model));
        model.code_text = Some(wrap_text_content(&next));
    } else {
        let next = format!("{}{token}", model.code_text.as_deref().unwrap_or_default());
        model.code_text = Some(next);
    }
    Ok(())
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
    use super::{
        ADD_SOURCE_LABEL, DATA_CONTENT_CLASSIFIES, DataGroup, DataTreeItem, EMPTY_DATASETS,
        EMPTY_DATASETS_NO_SOURCE, EMPTY_QUERY_PARAMS, EMPTY_SOURCES, EMPTY_VARIABLES,
        GROUP_DATASETS, GROUP_QUERY_PARAMS, GROUP_SOURCES, GROUP_SYSTEM, GROUP_VARIABLES,
        SYSTEM_VARIABLES, add_dataset, add_field, add_query_param, add_source, add_variable,
        all_calc_fields, all_fields, build_data_tree, build_data_tree_from_doc,
        ensure_data_structures, import_variables, insert_field_reference, is_valid_identifier,
        move_query_param, new_id, query_param_type_label, remove_dataset, remove_field,
        remove_query_param, remove_source, remove_variable, rename_variable, replace_dataset,
        replace_field, replace_query_param, replace_source, replace_variable,
        set_variable_default_value, source_type_label,
    };
    use crate::designer::model::DesignerDoc;

    /// 构造带一个数据源/数据集/字段/参数/变量的文档。
    fn populated_doc() -> DesignerDoc {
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
        let source = PanelDataSource {
            id: Some("src_1".to_owned()),
            name: Some("生产库".to_owned()),
            r#type: Some("DATABASE".to_owned()),
            datasets: vec![dataset],
            ..PanelDataSource::default()
        };
        doc.panel.datasource_list = Some(vec![source]);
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
        doc
    }

    /// 取指定分组节点。
    fn group(nodes: &[super::DataNode], group: DataGroup) -> &super::DataNode {
        nodes
            .iter()
            .find(|node| node.group == group)
            .expect("分组应存在")
    }

    /// 构造内容型组件。
    fn content(classify: &str, code_text: Option<&str>, title: Option<&str>) -> PrintModel {
        PrintModel {
            classify: Some(classify.to_owned()),
            code_text: code_text.map(str::to_owned),
            title: title.map(str::to_owned),
            ..PrintModel::default()
        }
    }

    #[test]
    fn should_list_system_variables_in_order() {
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
    fn should_accept_only_identifier_chars() {
        assert!(is_valid_identifier("mtrl_code-1"));
        assert!(!is_valid_identifier("物料编码"));
        assert!(!is_valid_identifier("a b"));
        assert!(!is_valid_identifier(""));
        assert!(!is_valid_identifier("a.b"));
    }

    #[test]
    fn should_skip_invalid_and_duplicate_when_import_variables() {
        let existing = [ModelParameter {
            id: Some("seq_no".to_owned()),
            ..ModelParameter::default()
        }];
        let result = import_variables(
            "batch_no,批次号\nseq_no,重复\n非法id,非法\n\n inspector ",
            &existing,
        );
        let ids: Vec<&str> = result
            .accepted
            .iter()
            .filter_map(|parameter| parameter.id.as_deref())
            .collect();
        assert_eq!(ids, ["batch_no", "inspector"]);
        assert_eq!(result.accepted.get(1).and_then(|p| p.text.as_deref()), None);
        assert_eq!(result.rejected.len(), 2);
    }

    #[test]
    fn should_import_unicode_line_separators_and_skip_trailing_empty() {
        let result = import_variables("a\u{2028}b\r\nc\u{85}d\u{0B}", &[]);
        let ids: Vec<&str> = result
            .accepted
            .iter()
            .filter_map(|parameter| parameter.id.as_deref())
            .collect();
        assert_eq!(ids, ["a", "b", "c", "d"]);
        assert!(result.rejected.is_empty());
    }

    #[test]
    fn should_collect_fields_in_datasource_dataset_order() {
        let mut doc = populated_doc();
        let mut second = PanelDataset {
            fields: vec![PanelField {
                id: Some("f2".to_owned()),
                ..PanelField::default()
            }],
            calc_fields: vec![PanelField {
                id: Some("c2".to_owned()),
                ..PanelField::default()
            }],
            ..PanelDataset::default()
        };
        let extra_source = PanelDataSource {
            datasets: vec![PanelDataset {
                fields: vec![PanelField {
                    id: Some("f3".to_owned()),
                    ..PanelField::default()
                }],
                ..PanelDataset::default()
            }],
            ..PanelDataSource::default()
        };
        second.name = Some("第二".to_owned());
        if let Some(sources) = doc.panel.datasource_list.as_mut() {
            sources[0].datasets.push(second);
            sources.push(extra_source);
        }
        let ids: Vec<&str> = all_fields(&doc.panel)
            .iter()
            .filter_map(|field| field.id.as_deref())
            .collect();
        assert_eq!(ids, ["mtrl_code", "f2", "f3"]);
        let calc_ids: Vec<&str> = all_calc_fields(&doc.panel)
            .iter()
            .filter_map(|field| field.id.as_deref())
            .collect();
        assert_eq!(calc_ids, ["full_name", "c2"]);

        let empty = PrintPanel::default();
        assert!(all_fields(&empty).is_empty());
        assert!(all_calc_fields(&empty).is_empty());
    }

    #[test]
    fn should_generate_next_free_id_when_new_id() {
        let existing = HashSet::from(["src_1".to_owned(), "src_2".to_owned()]);
        assert_eq!(new_id("src", &existing), "src_3");
        assert_eq!(new_id("src", &HashSet::new()), "src_1");
        assert_eq!(new_id("  ", &HashSet::new()), "id_1");
        assert_eq!(new_id("", &HashSet::new()), "id_1");
    }

    #[test]
    fn should_initialize_null_data_lists_when_ensure_data_structures() {
        let mut panel = PrintPanel::default();
        assert_eq!(panel.datasource_list, None);
        ensure_data_structures(&mut panel);
        assert_eq!(panel.datasource_list, Some(Vec::new()));
        assert_eq!(panel.query_param_list, Some(Vec::new()));
        assert_eq!(panel.model_parameter_list, Some(Vec::new()));
        ensure_data_structures(&mut panel);
        assert_eq!(panel.datasource_list, Some(Vec::new()));
    }

    #[test]
    fn should_build_five_groups_with_rows_and_links() {
        let doc = populated_doc();
        let variables = doc
            .panel
            .model_parameter_list
            .as_deref()
            .expect("变量列表应存在");
        let nodes = build_data_tree(&doc, variables);
        let titles: Vec<&str> = nodes.iter().map(|node| node.title).collect();
        assert_eq!(
            titles,
            [
                GROUP_SOURCES,
                GROUP_DATASETS,
                GROUP_QUERY_PARAMS,
                GROUP_VARIABLES,
                GROUP_SYSTEM
            ]
        );
        assert_eq!(
            nodes.iter().map(|node| node.count).collect::<Vec<_>>(),
            [1, 1, 1, 1, 7]
        );

        let sources = group(&nodes, DataGroup::Sources);
        assert_eq!(
            sources.items,
            [
                DataTreeItem::Source {
                    index: 0,
                    name: "生产库".to_owned(),
                    type_label: "数据库".to_owned(),
                },
                DataTreeItem::AddSource,
            ]
        );

        let datasets = group(&nodes, DataGroup::Datasets);
        assert_eq!(
            datasets.items,
            [
                DataTreeItem::SourceCaption {
                    source_index: 0,
                    name: "生产库".to_owned(),
                },
                DataTreeItem::AddDataset { source_index: 0 },
                DataTreeItem::Dataset {
                    source_index: 0,
                    dataset_index: 0,
                    name: "物料表".to_owned(),
                    field_count: 2,
                },
                DataTreeItem::Field {
                    source_index: 0,
                    dataset_index: 0,
                    field_index: 0,
                    calc: false,
                    id: "mtrl_code".to_owned(),
                    name: "物料编码".to_owned(),
                },
                DataTreeItem::Field {
                    source_index: 0,
                    dataset_index: 0,
                    field_index: 0,
                    calc: true,
                    id: "full_name".to_owned(),
                    name: "完整名称".to_owned(),
                },
                DataTreeItem::AddField {
                    source_index: 0,
                    dataset_index: 0,
                    calc: false,
                },
                DataTreeItem::AddField {
                    source_index: 0,
                    dataset_index: 0,
                    calc: true,
                },
            ]
        );

        let params = group(&nodes, DataGroup::QueryParams);
        assert_eq!(
            params.items,
            [
                DataTreeItem::QueryParam {
                    index: 0,
                    id: "code".to_owned(),
                    name: "编码".to_owned(),
                    type_label: "文本".to_owned(),
                    first: true,
                    last: true,
                },
                DataTreeItem::AddQueryParam,
            ]
        );

        let variables_group = group(&nodes, DataGroup::Variables);
        assert_eq!(
            variables_group.items,
            [
                DataTreeItem::AddVariable,
                DataTreeItem::ImportVariables,
                DataTreeItem::Variable {
                    index: 0,
                    id: "seq_no".to_owned(),
                    name: "流水号".to_owned(),
                },
            ]
        );

        let system = group(&nodes, DataGroup::System);
        assert_eq!(system.items.len(), 7);
        assert!(matches!(
            system.items.first(),
            Some(DataTreeItem::SystemVariable {
                index: 0,
                id: "currentPage",
                name: "当前页码"
            })
        ));
        assert!(matches!(
            system.items.last(),
            Some(DataTreeItem::SystemVariable {
                index: 6,
                id: "tableSort",
                name: "表格序号"
            })
        ));
    }

    #[test]
    fn should_show_empty_states_when_document_blank() {
        let doc = DesignerDoc::new_blank();
        let nodes = build_data_tree_from_doc(&doc);
        let sources = group(&nodes, DataGroup::Sources);
        assert_eq!(
            sources.items,
            [
                DataTreeItem::Empty {
                    text: EMPTY_SOURCES
                },
                DataTreeItem::AddSource,
            ]
        );
        let datasets = group(&nodes, DataGroup::Datasets);
        assert_eq!(
            datasets.items,
            [DataTreeItem::Empty {
                text: EMPTY_DATASETS_NO_SOURCE
            }]
        );
        let params = group(&nodes, DataGroup::QueryParams);
        assert_eq!(
            params.items,
            [
                DataTreeItem::Empty {
                    text: EMPTY_QUERY_PARAMS
                },
                DataTreeItem::AddQueryParam,
            ]
        );
        let variables = group(&nodes, DataGroup::Variables);
        assert_eq!(
            variables.items,
            [
                DataTreeItem::AddVariable,
                DataTreeItem::ImportVariables,
                DataTreeItem::Empty {
                    text: EMPTY_VARIABLES
                },
            ]
        );
        let system = group(&nodes, DataGroup::System);
        assert_eq!(system.count, 7);
    }

    #[test]
    fn should_fallback_names_and_show_empty_dataset_row() {
        let mut doc = DesignerDoc::new_blank();
        doc.panel.datasource_list = Some(vec![PanelDataSource {
            datasets: Vec::new(),
            ..PanelDataSource::default()
        }]);
        let nodes = build_data_tree_from_doc(&doc);
        let sources = group(&nodes, DataGroup::Sources);
        assert_eq!(
            sources.items,
            [
                DataTreeItem::Source {
                    index: 0,
                    name: "未命名数据源".to_owned(),
                    type_label: String::new(),
                },
                DataTreeItem::AddSource,
            ]
        );
        let datasets = group(&nodes, DataGroup::Datasets);
        assert_eq!(
            datasets.items,
            [
                DataTreeItem::SourceCaption {
                    source_index: 0,
                    name: "未命名数据源".to_owned(),
                },
                DataTreeItem::AddDataset { source_index: 0 },
                DataTreeItem::Empty {
                    text: EMPTY_DATASETS
                },
            ]
        );
        assert_eq!(ADD_SOURCE_LABEL, "＋ 数据源");
    }

    #[test]
    fn should_have_unique_content_classifies_without_rich_text() {
        assert!(DATA_CONTENT_CLASSIFIES.contains(&"text"));
        assert!(DATA_CONTENT_CLASSIFIES.contains(&"varText"));
        assert!(DATA_CONTENT_CLASSIFIES.contains(&"barcode"));
        assert!(DATA_CONTENT_CLASSIFIES.contains(&"qrcode"));
        assert!(DATA_CONTENT_CLASSIFIES.contains(&"image"));
        assert!(!DATA_CONTENT_CLASSIFIES.contains(&"richtext"));
        assert!(!DATA_CONTENT_CLASSIFIES.contains(&"box"));
    }

    #[test]
    fn should_crud_sources_datasets_fields_params_and_variables() {
        let mut doc = populated_doc();
        add_source(
            &mut doc.panel,
            PanelDataSource {
                name: Some("第二个".to_owned()),
                ..PanelDataSource::default()
            },
        );
        assert_eq!(doc.panel.datasource_list.as_ref().map(Vec::len), Some(2));
        assert!(replace_source(
            &mut doc.panel,
            1,
            PanelDataSource {
                name: Some("替换".to_owned()),
                ..PanelDataSource::default()
            }
        ));
        assert!(!replace_source(
            &mut doc.panel,
            9,
            PanelDataSource::default()
        ));
        let removed = remove_source(&mut doc.panel, 1).expect("应删除");
        assert_eq!(removed.name.as_deref(), Some("替换"));
        assert!(remove_source(&mut doc.panel, 9).is_none());

        let source = doc
            .panel
            .datasource_list
            .as_mut()
            .and_then(|sources| sources.first_mut())
            .expect("数据源应存在");
        add_dataset(
            source,
            PanelDataset {
                name: Some("新数据集".to_owned()),
                ..PanelDataset::default()
            },
        );
        assert_eq!(source.datasets.len(), 2);
        assert!(replace_dataset(
            source,
            1,
            PanelDataset {
                name: Some("替换数据集".to_owned()),
                ..PanelDataset::default()
            }
        ));
        assert_eq!(
            remove_dataset(source, 1).and_then(|dataset| dataset.name),
            Some("替换数据集".to_owned())
        );
        assert!(remove_dataset(source, 9).is_none());

        let dataset = source.datasets.first_mut().expect("数据集应存在");
        add_field(
            dataset,
            PanelField {
                id: Some("extra".to_owned()),
                ..PanelField::default()
            },
            false,
        );
        add_field(
            dataset,
            PanelField {
                id: Some("extra_calc".to_owned()),
                ..PanelField::default()
            },
            true,
        );
        assert!(replace_field(
            dataset,
            1,
            PanelField {
                id: Some("replaced".to_owned()),
                ..PanelField::default()
            },
            false
        ));
        assert_eq!(
            remove_field(dataset, 1, false).and_then(|field| field.id),
            Some("replaced".to_owned())
        );
        assert!(remove_field(dataset, 9, false).is_none());
        assert_eq!(dataset.fields.len(), 1);
        assert_eq!(dataset.calc_fields.len(), 2);

        add_query_param(
            &mut doc.panel,
            PanelQueryParam {
                id: Some("next".to_owned()),
                ..PanelQueryParam::default()
            },
        );
        assert!(replace_query_param(
            &mut doc.panel,
            1,
            PanelQueryParam {
                id: Some("b".to_owned()),
                ..PanelQueryParam::default()
            }
        ));
        assert_eq!(
            remove_query_param(&mut doc.panel, 1).and_then(|param| param.id),
            Some("b".to_owned())
        );
        assert!(remove_query_param(&mut doc.panel, 9).is_none());

        add_variable(
            &mut doc.panel,
            ModelParameter {
                id: Some("batch_no".to_owned()),
                ..ModelParameter::default()
            },
        );
        assert!(replace_variable(
            &mut doc.panel,
            1,
            ModelParameter {
                id: Some("batch".to_owned()),
                ..ModelParameter::default()
            }
        ));
        assert_eq!(
            remove_variable(&mut doc.panel, 1).and_then(|variable| variable.id),
            Some("batch".to_owned())
        );
        assert!(remove_variable(&mut doc.panel, 9).is_none());
    }

    #[test]
    fn should_move_query_params_with_clamping() {
        let mut panel = PrintPanel::default();
        for id in ["a", "b", "c"] {
            add_query_param(
                &mut panel,
                PanelQueryParam {
                    id: Some(id.to_owned()),
                    ..PanelQueryParam::default()
                },
            );
        }
        let ids = |panel: &ol_core::print::model::PrintPanel| {
            panel
                .query_param_list
                .as_deref()
                .unwrap_or_default()
                .iter()
                .filter_map(|param| param.id.clone())
                .collect::<Vec<_>>()
        };
        assert!(!move_query_param(&mut panel, 0, -1));
        assert!(!move_query_param(&mut panel, 2, 1));
        assert!(!move_query_param(&mut panel, 3, 1));
        assert!(!move_query_param(&mut panel, 0, 0));
        assert!(move_query_param(&mut panel, 0, 1));
        assert_eq!(ids(&panel), ["b", "a", "c"]);
        assert!(move_query_param(&mut panel, 2, -9));
        assert_eq!(ids(&panel), ["c", "b", "a"]);
        assert!(move_query_param(&mut panel, 0, 9));
        assert_eq!(ids(&panel), ["b", "a", "c"]);
    }

    #[test]
    fn should_rename_variables_and_update_default_value() {
        let mut doc = populated_doc();
        assert!(rename_variable(&mut doc.panel, 0, " new_id ").expect("重命名应成功"));
        assert_eq!(
            doc.panel
                .model_parameter_list
                .as_deref()
                .and_then(|vars| vars.first())
                .and_then(|variable| variable.id.as_deref()),
            Some("new_id")
        );
        add_variable(
            &mut doc.panel,
            ModelParameter {
                id: Some("other".to_owned()),
                ..ModelParameter::default()
            },
        );
        let error = rename_variable(&mut doc.panel, 0, "other").expect_err("重名应失败");
        assert!(error.to_string().contains("变量标识已存在"));
        let error = rename_variable(&mut doc.panel, 0, "bad id").expect_err("非法应失败");
        assert!(error.to_string().contains("变量标识仅允许"));
        let error = rename_variable(&mut doc.panel, 0, "  ").expect_err("空白应失败");
        assert!(error.to_string().contains("请输入变量标识"));
        assert!(!rename_variable(&mut doc.panel, 0, "new_id").expect("同名应无变化"));
        assert!(!rename_variable(&mut doc.panel, 9, "x").expect("越界应无变化"));

        assert!(set_variable_default_value(
            &mut doc.panel,
            0,
            Some("  001 ")
        ));
        assert_eq!(
            doc.panel
                .model_parameter_list
                .as_deref()
                .and_then(|vars| vars.first())
                .and_then(|variable| variable.value.as_deref()),
            Some("001")
        );
        assert!(!set_variable_default_value(&mut doc.panel, 0, Some("001")));
        assert!(set_variable_default_value(&mut doc.panel, 0, Some("  ")));
        assert_eq!(
            doc.panel
                .model_parameter_list
                .as_deref()
                .and_then(|vars| vars.first())
                .and_then(|variable| variable.value.as_deref()),
            None
        );
        assert!(!set_variable_default_value(&mut doc.panel, 9, Some("x")));
    }

    /// 构造指定焦点组件的选中集。
    fn selection_for(model_count: usize, index: usize) -> DesignerSelection {
        let mut selection = DesignerSelection::new();
        selection.models_mut().select_only(index, model_count);
        selection
    }

    #[test]
    fn should_insert_reference_into_content_components() {
        for (classify, before, expected) in [
            ("text", Some("<div>A</div>"), "<div>A$P{mtrl_code}</div>"),
            ("text", None, "<div>文本$P{mtrl_code}</div>"),
            ("varText", Some("ABC"), "ABC$P{mtrl_code}"),
            ("barcode", Some("123456"), "123456$P{mtrl_code}"),
            ("qrcode", Some("123456"), "123456$P{mtrl_code}"),
            ("image", Some("logo.png"), "logo.png$P{mtrl_code}"),
        ] {
            let mut doc = DesignerDoc::new_blank();
            doc.models.push(content(classify, before, Some("文本")));
            let selection = selection_for(doc.models.len(), 0);
            insert_field_reference(&mut doc, &selection, "mtrl_code").expect("插入应成功");
            assert_eq!(
                doc.models
                    .first()
                    .and_then(|model| model.code_text.as_deref()),
                Some(expected),
                "classify={classify}"
            );
        }
    }

    #[test]
    fn should_reject_insert_when_no_content_component_focused() {
        let mut doc = DesignerDoc::new_blank();
        doc.models.push(content("box", Some("x"), None));
        let before = doc.clone();
        let empty = DesignerSelection::new();
        let error =
            insert_field_reference(&mut doc, &empty, "mtrl_code").expect_err("无选中应失败");
        assert!(error.to_string().contains("请先选中一个内容型组件"));
        assert_eq!(doc, before);

        let selection = selection_for(doc.models.len(), 0);
        let error =
            insert_field_reference(&mut doc, &selection, "mtrl_code").expect_err("非内容型应失败");
        assert!(error.to_string().contains("该组件类型不支持内容表达式"));
        assert_eq!(doc, before);

        doc.models.push(content("richtext", Some("x"), None));
        let selection = selection_for(doc.models.len(), 1);
        let error = insert_field_reference(&mut doc, &selection, "mtrl_code")
            .expect_err("富文本不属于数据页插入目标");
        assert!(error.to_string().contains("该组件类型不支持内容表达式"));

        let selection = selection_for(doc.models.len(), 0);
        let error = insert_field_reference(&mut doc, &selection, "  ").expect_err("空白标识应失败");
        assert!(error.to_string().contains("字段标识不能为空"));
    }

    #[test]
    fn should_reject_insert_when_paper_selected() {
        let mut doc = DesignerDoc::new_blank();
        doc.models.push(content("text", None, None));
        let mut context = DesignerContext::new(doc.clone());
        context.select_paper();
        let error = insert_field_reference(&mut doc, context.selection(), "mtrl_code")
            .expect_err("纸张不应作为插入目标");
        assert!(error.to_string().contains("请先选中一个内容型组件"));
        assert_eq!(doc.models.len(), 1);
    }

    #[test]
    fn should_render_type_labels_like_source() {
        assert_eq!(source_type_label(Some("DATABASE")), "数据库");
        assert_eq!(source_type_label(Some("EXCEL")), "Excel");
        assert_eq!(source_type_label(Some("JSON_URL")), "JSON");
        assert_eq!(source_type_label(Some("OTHER")), "OTHER");
        assert_eq!(source_type_label(None), "");
        assert_eq!(query_param_type_label(Some("text")), "文本");
        assert_eq!(query_param_type_label(Some("number")), "数字");
        assert_eq!(query_param_type_label(Some("date")), "日期");
        assert_eq!(query_param_type_label(Some("datetime")), "日期时间");
        assert_eq!(query_param_type_label(Some("boolean")), "布尔");
        assert_eq!(query_param_type_label(Some("dropdown")), "下拉框");
        assert_eq!(query_param_type_label(Some("other")), "other");
        assert_eq!(query_param_type_label(None), "");
    }
}
