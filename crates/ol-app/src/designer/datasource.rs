//! 数据页对话框的纯表单状态：数据源/数据集/字段/查询参数/自定义变量。
//!
//! 核心逻辑：逐个复刻源 `DataSourceDialog`/`DatasetDialog`/`FieldEditDialog`/
//! `QueryParamDialog`/`VariableEditDialog` 的校验分支、错误文案与 DTO 构建规则
//! （必填项、标识规则、重名检查、密码混淆、整数字段、逗号列表、默认值），
//! 但不持有任何 JavaFX/Slint 控件；视图层只负责控件值与这些结构互转。
//!
//! 设计意图：所有潜在失败（校验不通过/数字非法）在提交前以错误列表或 `None` 表达，
//! 成功构建的 DTO 与表单互不共享可变引用，保证弹窗取消不会反向污染草稿。

use std::collections::HashSet;
use std::time::Duration;

use ol_core::javacompat::str::{java_is_blank, java_trim};
use ol_core::print::model::{
    ModelParameter, PanelDataSource, PanelDataset, PanelField, PanelQueryParam,
};
use reqwest::Url;
use uuid::Uuid;

use super::data::{is_valid_identifier, source_type_label};
use super::password::{deobfuscate, obfuscate};

/// 数据源类型下拉项（DTO 常量，顺序对齐源）。
pub const DATASOURCE_TYPES: [&str; 3] = ["DATABASE", "EXCEL", "JSON_URL"];
/// 普通字段类型下拉项（与 `PanelField.type` 约定一致）。
pub const FIELD_TYPES: [&str; 5] = ["text", "number", "date", "datetime", "boolean"];
/// 普通字段默认类型。
pub const DEFAULT_FIELD_TYPE: &str = "text";
/// 查询参数类型下拉项（DTO 常量，界面显示由 [`query_param_type_label`] 映射）。
pub const QUERY_PARAM_TYPES: [&str; 6] =
    ["text", "number", "date", "datetime", "boolean", "dropdown"];
/// 查询参数默认类型。
pub const DEFAULT_QUERY_PARAM_TYPE: &str = "text";
/// 自动递增下拉项（Y/N）。
pub const AUTO_ADD_VALUES: [&str; 2] = ["Y", "N"];
/// 自动递增默认值（关闭）。
pub const DEFAULT_AUTO_ADD: &str = "N";
/// 重置周期下拉项；空串表示不重置。
pub const AUTO_RESET_VALUES: [&str; 4] = ["D", "M", "Y", ""];

/// 下拉选值：选项下标未变化时保留模型原值，改选后取词表值。
///
/// 源 ComboBox 允许 `setValue` 词表外字符串并原样回写；Rust 的封闭下拉只能显示词表项，
/// 因此记录打开时的显示下标：用户未改选（下标相同）即回写原值（未知枚举不被静默归一），
/// 改选后才写入词表值。源 `DataSourceDialog` 对未知类型在提交校验时报「不支持的数据源类型」。
///
/// 形参 `original`：模型原值（可为 None）；
/// 形参 `shown_index`：打开弹窗时显示的选项下标；
/// 形参 `selected_index`：提交时控件下标；
/// 形参 `options`：下拉词表。
pub fn keep_or_select(
    original: Option<&str>,
    shown_index: i32,
    selected_index: i32,
    options: &[&str],
) -> Option<String> {
    if shown_index == selected_index {
        return original.map(str::to_owned);
    }
    options
        .get(selected_index.max(0) as usize)
        .map(|value| (*value).to_owned())
}

/// 新建数据源 ID 前缀。
pub const SOURCE_ID_PREFIX: &str = "src_";
/// 新建数据集 ID 前缀。
pub const DATASET_ID_PREFIX: &str = "ds_";
/// 连接测试看门狗超时（源弹窗在服务超时外再叠加的界面级超时）。
pub const CONNECTION_TEST_TIMEOUT: Duration = Duration::from_secs(10);
/// 连接测试超时提示。
pub const CONNECTION_TEST_TIMEOUT_MESSAGE: &str = "连接测试超时（10s）";

/// 数据源编辑表单状态。
#[derive(Debug, Clone, PartialEq)]
pub struct DataSourceForm {
    /// 编辑中的既有数据源 ID；None 表示新增（提交时生成 UUID）。
    pub id: Option<String>,
    /// 名称。
    pub name: String,
    /// 类型（DATABASE/EXCEL/JSON_URL）；新增默认 DATABASE。
    pub source_type: Option<String>,
    /// JDBC URL（DATABASE）。
    pub jdbc_url: String,
    /// 数据库用户名（DATABASE）。
    pub username: String,
    /// 数据库密码明文（DATABASE，提交时混淆）。
    pub password: String,
    /// Excel 文件绝对路径（EXCEL）。
    pub excel_path: String,
    /// JSON URL（JSON_URL）。
    pub json_url: String,
    /// 数据集草稿（本弹窗不编辑，仅原样带回）。
    pub datasets: Vec<PanelDataset>,
}

impl Default for DataSourceForm {
    fn default() -> Self {
        Self {
            id: None,
            name: String::new(),
            source_type: Some("DATABASE".to_owned()),
            jdbc_url: String::new(),
            username: String::new(),
            password: String::new(),
            excel_path: String::new(),
            json_url: String::new(),
            datasets: Vec::new(),
        }
    }
}

impl DataSourceForm {
    /// 由既有数据源回填编辑表单（密码还原为明文，类型/数据集原样承接）。
    ///
    /// 形参 `source`：既有数据源。
    pub fn from_source(source: &PanelDataSource) -> Self {
        Self {
            id: source.id.clone(),
            name: source.name.clone().unwrap_or_default(),
            source_type: source.r#type.clone(),
            jdbc_url: source.jdbc_url.clone().unwrap_or_default(),
            username: source.username.clone().unwrap_or_default(),
            password: source
                .password
                .as_deref()
                .and_then(deobfuscate)
                .unwrap_or_default(),
            excel_path: source.excel_path.clone().unwrap_or_default(),
            json_url: source.json_url.clone().unwrap_or_default(),
            datasets: source.datasets.clone(),
        }
    }

    /// 校验表单，返回全部可展示的中文错误信息。
    pub fn validate(&self) -> Vec<String> {
        validate_data_source(self)
    }

    /// 由表单构建数据源 DTO（不做校验，密码始终混淆后写入）。
    pub fn to_source(&self) -> PanelDataSource {
        build_data_source(self)
    }

    /// 按当前表单构建草稿并测试连接；成功返回「连接成功」。
    pub fn test_connection(&self) -> Result<String, String> {
        super::dataset_fetch::test_connection(&self.to_source()).map(|()| "连接成功".to_owned())
    }
}

/// 校验数据源表单。
///
/// 形参 `form`：数据源编辑表单。
pub fn validate_data_source(form: &DataSourceForm) -> Vec<String> {
    let mut errors = Vec::new();
    if java_is_blank(&form.name) {
        errors.push("请输入数据源名称".to_owned());
    }
    let Some(source_type) = form.source_type.as_deref() else {
        errors.push("请选择数据源类型".to_owned());
        return errors;
    };
    match source_type {
        "DATABASE" => {
            if trim_to_null(&form.jdbc_url).is_none() {
                errors.push("请输入 JDBC URL".to_owned());
            }
        }
        "EXCEL" => {
            if trim_to_null(&form.excel_path).is_none() {
                errors.push("请选择 Excel 文件".to_owned());
            }
        }
        "JSON_URL" => {
            let url = trim_to_null(&form.json_url);
            if url.is_none() {
                errors.push("请输入 JSON URL".to_owned());
            } else if !url.as_deref().is_some_and(is_http_url) {
                errors.push("JSON URL 仅支持 http/https 协议".to_owned());
            }
        }
        other => errors.push(format!("不支持的数据源类型：{other}")),
    }
    errors
}

/// 由数据源表单构建 DTO。
///
/// 仅填充当前类型对应的连接信息，其他类型字段保持 `None`；密码经
/// [`obfuscate`] 混淆后写入，数据集草稿原样带回。
///
/// 形参 `form`：数据源编辑表单。
pub fn build_data_source(form: &DataSourceForm) -> PanelDataSource {
    let mut source = PanelDataSource {
        id: form
            .id
            .clone()
            .or_else(|| Some(format!("{SOURCE_ID_PREFIX}{}", Uuid::new_v4()))),
        name: trim_to_null(&form.name),
        r#type: form.source_type.clone(),
        datasets: form.datasets.clone(),
        ..PanelDataSource::default()
    };
    match form.source_type.as_deref().unwrap_or_default() {
        "DATABASE" => {
            source.jdbc_url = trim_to_null(&form.jdbc_url);
            source.username = trim_to_null(&form.username);
            source.password = if java_is_blank(&form.password) {
                None
            } else {
                Some(obfuscate(&form.password))
            };
        }
        "EXCEL" => source.excel_path = trim_to_null(&form.excel_path),
        "JSON_URL" => source.json_url = trim_to_null(&form.json_url),
        _ => {}
    }
    source
}

/// 判断 URL 是否为带主机名的 http/https 地址。
///
/// 形参 `value`：待校验 URL。
pub fn is_http_url(value: &str) -> bool {
    let Ok(url) = Url::parse(value) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    if !url.host_str().is_some_and(|host| !host.is_empty()) {
        return false;
    }
    // Java URI 对 `https:///path` 视作空 authority（host 为 null）；Url 会把它解析为
    // 主机 path，故额外要求 `://` 后的 authority 段非空。
    match value.split_once("://") {
        Some((_, rest)) => {
            let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
            !authority.is_empty()
        }
        None => false,
    }
}

/// 数据集编辑表单状态。
#[derive(Debug, Clone, PartialEq)]
pub struct DatasetForm {
    /// 编辑中的既有数据集 ID；None 表示新增。
    pub id: Option<String>,
    /// 所属数据源 ID。
    pub source_id: Option<String>,
    /// 所属数据源类型（决定查询字段标签/提示）。
    pub source_type: Option<String>,
    /// 数据集名称。
    pub name: String,
    /// 查询语句/工作表/JSON 路径。
    pub query: String,
    /// 普通字段草稿。
    pub fields: Vec<PanelField>,
    /// 计算字段草稿。
    pub calc_fields: Vec<PanelField>,
}

impl DatasetForm {
    /// 创建数据集表单：新增为空草稿，编辑时复制字段列表。
    ///
    /// 形参 `source`：所属数据源；
    /// 形参 `existing`：既有数据集（None 表示新增）。
    pub fn new(source: &PanelDataSource, existing: Option<&PanelDataset>) -> Self {
        match existing {
            Some(dataset) => Self {
                id: dataset.id.clone(),
                source_id: source.id.clone(),
                source_type: source.r#type.clone(),
                name: dataset.name.clone().unwrap_or_default(),
                query: dataset.query.clone().unwrap_or_default(),
                fields: dataset.fields.clone(),
                calc_fields: dataset.calc_fields.clone(),
            },
            None => Self {
                id: None,
                source_id: source.id.clone(),
                source_type: source.r#type.clone(),
                name: String::new(),
                query: String::new(),
                fields: Vec::new(),
                calc_fields: Vec::new(),
            },
        }
    }

    /// 校验表单，返回全部可展示的中文错误信息。
    pub fn validate(&self) -> Vec<String> {
        validate_dataset(self)
    }

    /// 由表单构建数据集 DTO（字段逐项深拷贝）。
    pub fn to_dataset(&self) -> PanelDataset {
        build_dataset(self)
    }
}

/// 校验数据集表单：名称/查询必填，字段标识合法且普通/计算字段之间不得重复。
///
/// 形参 `form`：数据集编辑表单。
pub fn validate_dataset(form: &DatasetForm) -> Vec<String> {
    let mut errors = Vec::new();
    if java_is_blank(&form.name) {
        errors.push("请输入数据集名称".to_owned());
    }
    if java_is_blank(&form.query) {
        errors.push("请输入查询语句/工作表/JSON 路径".to_owned());
    }
    let mut seen = HashSet::new();
    for field in form.fields.iter().chain(&form.calc_fields) {
        let id = field.id.as_deref();
        if !id.is_some_and(is_valid_identifier) {
            errors.push(format!("字段标识不合法：{}", id.unwrap_or("null")));
        } else if let Some(id) = id
            && !seen.insert(id)
        {
            errors.push(format!("字段标识重复：{id}"));
        }
    }
    errors
}

/// 由数据集表单构建 DTO。
///
/// 形参 `form`：数据集编辑表单。
pub fn build_dataset(form: &DatasetForm) -> PanelDataset {
    PanelDataset {
        id: form
            .id
            .clone()
            .or_else(|| Some(format!("{DATASET_ID_PREFIX}{}", Uuid::new_v4()))),
        name: trim_to_null(&form.name),
        data_source_id: form.source_id.clone(),
        query: trim_to_null(&form.query),
        fields: form.fields.clone(),
        calc_fields: form.calc_fields.clone(),
    }
}

/// 字段编辑表单状态（普通字段与计算字段共用）。
#[derive(Debug, Clone, PartialEq)]
pub struct FieldForm {
    /// 是否计算字段。
    pub calc: bool,
    /// 字段标识（`$P{id}` 引用名）。
    pub id: String,
    /// 显示名称。
    pub name: String,
    /// 普通字段类型（text/number/date/datetime/boolean）。
    pub field_type: Option<String>,
    /// 普通字段显示格式。
    pub format: String,
    /// 计算字段公式。
    pub formula: String,
}

impl FieldForm {
    /// 创建字段表单：新增时使用默认普通字段类型。
    ///
    /// 形参 `calc`：是否计算字段。
    pub fn new(calc: bool) -> Self {
        Self {
            calc,
            id: String::new(),
            name: String::new(),
            field_type: Some(DEFAULT_FIELD_TYPE.to_owned()),
            format: String::new(),
            formula: String::new(),
        }
    }

    /// 由既有字段回填表单。
    ///
    /// 形参 `calc`：是否计算字段；
    /// 形参 `field`：既有字段。
    pub fn from_field(calc: bool, field: &PanelField) -> Self {
        if calc {
            Self {
                calc,
                id: field.id.clone().unwrap_or_default(),
                name: field.name.clone().unwrap_or_default(),
                field_type: Some(DEFAULT_FIELD_TYPE.to_owned()),
                format: String::new(),
                formula: field.formula.clone().unwrap_or_default(),
            }
        } else {
            Self {
                calc,
                id: field.id.clone().unwrap_or_default(),
                name: field.name.clone().unwrap_or_default(),
                field_type: Some(
                    field
                        .r#type
                        .clone()
                        .unwrap_or_else(|| DEFAULT_FIELD_TYPE.to_owned()),
                ),
                format: field.format.clone().unwrap_or_default(),
                formula: String::new(),
            }
        }
    }

    /// 校验字段标识与计算字段公式。
    ///
    /// 形参 `existing_ids`：其他字段已占用的标识集合（编辑时已排除自身）。
    pub fn validate(&self, existing_ids: Option<&HashSet<String>>) -> Vec<String> {
        validate_field(self, existing_ids)
    }

    /// 由表单构建字段 DTO：普通字段 formula 恒为 None，计算字段 type/format 恒为 None。
    pub fn to_field(&self) -> PanelField {
        build_field(self)
    }
}

/// 校验字段表单。
///
/// 形参 `form`：字段编辑表单；
/// 形参 `existing_ids`：其他字段已占用的标识集合（可为 None）。
pub fn validate_field(form: &FieldForm, existing_ids: Option<&HashSet<String>>) -> Vec<String> {
    let mut errors = Vec::new();
    let id = trim_to_null(&form.id);
    match id.as_deref() {
        None => errors.push("请输入字段标识".to_owned()),
        Some(id) if !is_valid_identifier(id) => {
            errors.push("字段标识仅允许字母、数字、下划线、短横线".to_owned());
        }
        Some(id) if existing_ids.is_some_and(|ids| ids.contains(id)) => {
            errors.push("字段标识已存在".to_owned());
        }
        Some(_) => {}
    }
    if form.calc && java_is_blank(&form.formula) {
        errors.push("请输入计算公式".to_owned());
    }
    errors
}

/// 由字段表单构建 DTO。
///
/// 形参 `form`：字段编辑表单。
pub fn build_field(form: &FieldForm) -> PanelField {
    if form.calc {
        PanelField {
            id: trim_to_null(&form.id),
            name: trim_to_null(&form.name),
            r#type: None,
            format: None,
            formula: trim_to_null(&form.formula),
        }
    } else {
        PanelField {
            id: trim_to_null(&form.id),
            name: trim_to_null(&form.name),
            r#type: form.field_type.clone(),
            format: trim_to_null(&form.format),
            formula: None,
        }
    }
}

/// 查询参数编辑表单状态。
#[derive(Debug, Clone, PartialEq)]
pub struct QueryParamForm {
    /// 参数标识（对应取数语句中的 `:param`）。
    pub id: String,
    /// 显示名称。
    pub name: String,
    /// 类型（text/number/date/datetime/boolean/dropdown）。
    pub param_type: Option<String>,
    /// 默认值。
    pub default_value: String,
}

impl Default for QueryParamForm {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            param_type: Some(DEFAULT_QUERY_PARAM_TYPE.to_owned()),
            default_value: String::new(),
        }
    }
}

impl QueryParamForm {
    /// 由既有查询参数回填表单。
    ///
    /// 形参 `param`：既有查询参数。
    pub fn from_param(param: &PanelQueryParam) -> Self {
        Self {
            id: param.id.clone().unwrap_or_default(),
            name: param.name.clone().unwrap_or_default(),
            param_type: Some(
                param
                    .r#type
                    .clone()
                    .unwrap_or_else(|| DEFAULT_QUERY_PARAM_TYPE.to_owned()),
            ),
            default_value: param.default_value.clone().unwrap_or_default(),
        }
    }

    /// 校验参数标识、重名与类型必选。
    ///
    /// 形参 `existing_ids`：其他参数已占用的标识集合（可为 None）。
    pub fn validate(&self, existing_ids: Option<&HashSet<String>>) -> Vec<String> {
        let mut errors = Vec::new();
        let id = trim_to_null(&self.id);
        match id.as_deref() {
            None => errors.push("请输入参数标识".to_owned()),
            Some(id) if !is_valid_identifier(id) => {
                errors.push("参数标识仅允许字母、数字、下划线、短横线".to_owned());
            }
            Some(id) if existing_ids.is_some_and(|ids| ids.contains(id)) => {
                errors.push("参数标识已存在".to_owned());
            }
            Some(_) => {}
        }
        if self.param_type.is_none() {
            errors.push("请选择参数类型".to_owned());
        }
        errors
    }

    /// 由表单构建查询参数 DTO。
    pub fn to_param(&self) -> PanelQueryParam {
        PanelQueryParam {
            id: trim_to_null(&self.id),
            name: trim_to_null(&self.name),
            r#type: self.param_type.clone(),
            default_value: trim_to_null(&self.default_value),
        }
    }
}

/// 查询参数类型中文标签（权威定义在数据页模块）。
pub use super::data::query_param_type_label;

/// 自定义变量编辑表单状态。
#[derive(Debug, Clone, PartialEq)]
pub struct VariableForm {
    /// 变量标识（`$P{id}` 引用名）。
    pub id: String,
    /// 显示名称（对应 `ModelParameter.text`）。
    pub name: String,
    /// 默认值（对应 `ModelParameter.value`）。
    pub value: String,
    /// 预置值。
    pub pre_value: String,
    /// 图标标识。
    pub icon: String,
    /// 父级变量标识。
    pub parent_id: String,
    /// 自动递增（Y/N）。
    pub auto_add: Option<String>,
    /// 自动递增步长文本（空白按 0）。
    pub add_number: String,
    /// 重置周期（D/M/Y/空串）。
    pub auto_reset: Option<String>,
    /// 自动重置值文本（空白按 0）。
    pub reset_value: String,
    /// 重置日期文本（空白按 0）。
    pub reset_date: String,
    /// 时间格式模式串。
    pub time_format: String,
    /// 特效列表（逗号分隔文本）。
    pub fx: String,
    /// 图层列表（逗号分隔文本）。
    pub layer: String,
}

impl Default for VariableForm {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            value: String::new(),
            pre_value: String::new(),
            icon: String::new(),
            parent_id: String::new(),
            auto_add: Some(DEFAULT_AUTO_ADD.to_owned()),
            add_number: String::new(),
            auto_reset: Some(String::new()),
            reset_value: String::new(),
            reset_date: String::new(),
            time_format: String::new(),
            fx: String::new(),
            layer: String::new(),
        }
    }
}

impl VariableForm {
    /// 由既有变量回填表单（0 整数显示为空串，空重置周期显示「不重置」）。
    ///
    /// 形参 `parameter`：既有变量。
    pub fn from_parameter(parameter: &ModelParameter) -> Self {
        Self {
            id: parameter.id.clone().unwrap_or_default(),
            name: parameter.text.clone().unwrap_or_default(),
            value: parameter.value.clone().unwrap_or_default(),
            pre_value: parameter.pre_value.clone().unwrap_or_default(),
            icon: parameter.icon.clone().unwrap_or_default(),
            parent_id: parameter.parent_id.clone().unwrap_or_default(),
            auto_add: Some(
                parameter
                    .auto_add
                    .clone()
                    .unwrap_or_else(|| DEFAULT_AUTO_ADD.to_owned()),
            ),
            add_number: count_to_text(parameter.add_number),
            auto_reset: Some(parameter.auto_reset.clone().unwrap_or_default()),
            reset_value: count_to_text(parameter.reset_value),
            reset_date: count_to_text(parameter.reset_date),
            time_format: parameter.time_format.clone().unwrap_or_default(),
            fx: join_list(parameter.fx.as_deref()),
            layer: join_list(parameter.layer.as_deref()),
        }
    }

    /// 校验变量标识与三个整数字段。
    ///
    /// 形参 `existing_ids`：其他变量已占用的标识集合（可为 None）。
    pub fn validate(&self, existing_ids: Option<&HashSet<String>>) -> Vec<String> {
        let mut errors = Vec::new();
        let id = trim_to_null(&self.id);
        match id.as_deref() {
            None => errors.push("请输入变量标识".to_owned()),
            Some(id) if !is_valid_identifier(id) => {
                errors.push("变量标识仅允许字母、数字、下划线、短横线".to_owned());
            }
            Some(id) if existing_ids.is_some_and(|ids| ids.contains(id)) => {
                errors.push("变量标识已存在".to_owned());
            }
            Some(_) => {}
        }
        if parse_count(&self.add_number).is_none() {
            errors.push("自动递增步长必须为整数".to_owned());
        }
        if parse_count(&self.reset_value).is_none() {
            errors.push("自动重置值必须为整数".to_owned());
        }
        if parse_count(&self.reset_date).is_none() {
            errors.push("重置日期必须为整数".to_owned());
        }
        errors
    }

    /// 由表单构建变量 DTO；任一整数字段非法时返回 None。
    pub fn to_parameter(&self) -> Option<ModelParameter> {
        let add_number = parse_count(&self.add_number)?;
        let reset_value = parse_count(&self.reset_value)?;
        let reset_date = parse_count(&self.reset_date)?;
        Some(ModelParameter {
            id: trim_to_null(&self.id),
            text: trim_to_null(&self.name),
            icon: trim_to_null(&self.icon),
            parent_id: trim_to_null(&self.parent_id),
            value: trim_to_null(&self.value),
            pre_value: trim_to_null(&self.pre_value),
            fx: Some(split_list(&self.fx)),
            layer: Some(split_list(&self.layer)),
            auto_add: trim_to_null(self.auto_add.as_deref().unwrap_or_default()),
            add_number,
            auto_reset: trim_to_null(self.auto_reset.as_deref().unwrap_or_default()),
            reset_value,
            reset_date,
            time_format: trim_to_null(&self.time_format),
        })
    }
}

/// 自动递增下拉显示文本。
///
/// 形参 `value`：DTO 值（Y/N）。
pub fn auto_add_label(value: Option<&str>) -> String {
    match value {
        Some("Y") => "是（Y）",
        Some("N") => "否（N）",
        Some(other) => other,
        None => "",
    }
    .to_owned()
}

/// 重置周期下拉显示文本。
///
/// 形参 `value`：DTO 值（D/M/Y/空串）。
pub fn auto_reset_label(value: Option<&str>) -> String {
    match value {
        None | Some("") => "不重置",
        Some("D") => "按日（D）",
        Some("M") => "按月（M）",
        Some("Y") => "按年（Y）",
        Some(other) => other,
    }
    .to_owned()
}

/// 数据集查询字段标签（按数据源类型：SQL 语句 / 工作表 / JSON 路径）。
///
/// 形参 `source_type`：数据源类型。
pub fn query_field_label(source_type: Option<&str>) -> &'static str {
    match source_type {
        Some("EXCEL") => "工作表",
        Some("JSON_URL") => "JSON 路径",
        _ => "SQL 语句",
    }
}

/// 数据集查询输入提示（按数据源类型）。
///
/// 形参 `source_type`：数据源类型。
pub fn query_field_prompt(source_type: Option<&str>) -> &'static str {
    match source_type {
        Some("EXCEL") => "工作表名称",
        Some("JSON_URL") => "如 $.data[*]",
        _ => "如 SELECT * FROM mtrl WHERE code = :code",
    }
}

/// 数据源类型徽标（复用数据页口径）。
///
/// 形参 `type_`：数据源类型。
pub fn data_source_type_label(type_: Option<&str>) -> String {
    source_type_label(type_)
}

/// 按 Java `String.trim` 去空白，空白结果转 `None`。
///
/// 形参 `value`：原始文本。
fn trim_to_null(value: &str) -> Option<String> {
    let trimmed = java_trim(value);
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// 解析可空整数文本：空白按 0，非整数或越界返回 None（Java `Integer.parseInt` 语义）。
///
/// 形参 `text`：原始文本。
fn parse_count(text: &str) -> Option<i32> {
    let trimmed = java_trim(text);
    if trimmed.is_empty() {
        return Some(0);
    }
    let mut chars = trimmed.chars();
    let first = chars.next()?;
    let (negative, digits) = match first {
        '+' => (false, chars.as_str()),
        '-' => (true, chars.as_str()),
        _ => (false, trimmed),
    };
    if digits.is_empty() {
        return None;
    }
    let mut value: i64 = 0;
    for ch in digits.chars() {
        let digit = i64::from(ch.to_digit(10)?);
        value = value.checked_mul(10)?.checked_add(digit)?;
        if value > i64::from(i32::MAX) + 1 {
            return None;
        }
    }
    let signed = if negative { -value } else { value };
    i32::try_from(signed).ok()
}

/// 整数字段回填：0 视为未设置显示空串，其余转字符串。
///
/// 形参 `value`：整数值。
fn count_to_text(value: i32) -> String {
    if value == 0 {
        String::new()
    } else {
        value.to_string()
    }
}

/// 拆分逗号分隔文本为列表（逐项 trim 并跳过空项）；空白输入返回空列表。
///
/// 形参 `text`：逗号分隔文本。
fn split_list(text: &str) -> Vec<String> {
    let trimmed = java_trim(text);
    if trimmed.is_empty() {
        return Vec::new();
    }
    trimmed
        .split(',')
        .map(java_trim)
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect()
}

/// 将列表拼接为逗号分隔文本（用于编辑回填）。
///
/// 形参 `values`：字符串列表（可为 None）。
fn join_list(values: Option<&[String]>) -> String {
    values.unwrap_or_default().join(",")
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::env;
    use std::fs;
    use std::path::PathBuf;
    use std::process;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use rusqlite::Connection;

    use ol_core::print::model::{
        ModelParameter, PanelDataSource, PanelDataset, PanelField, PanelQueryParam,
    };

    use super::{
        AUTO_ADD_VALUES, AUTO_RESET_VALUES, DATASOURCE_TYPES, DEFAULT_FIELD_TYPE, DataSourceForm,
        DatasetForm, FieldForm, QUERY_PARAM_TYPES, QueryParamForm, VariableForm, auto_add_label,
        auto_reset_label, build_data_source, build_dataset, build_field, is_http_url,
        keep_or_select, query_field_label, query_field_prompt, query_param_type_label,
        validate_data_source, validate_dataset, validate_field,
    };
    use crate::designer::data::{is_valid_identifier, source_type_label};
    use crate::designer::password::{deobfuscate, obfuscate};

    /// 构造独占临时目录 `%TEMP%/ol-designer-datasource-<pid>-<seq>`。
    fn temp_dir() -> PathBuf {
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        env::temp_dir().join(format!(
            "ol-designer-datasource-{}-{sequence}",
            process::id()
        ))
    }

    #[test]
    fn should_build_database_source_and_obfuscate_password() {
        let form = DataSourceForm {
            name: " 生产库 ".to_owned(),
            jdbc_url: " jdbc:sqlite:demo.db ".to_owned(),
            username: " sa ".to_owned(),
            password: "secret".to_owned(),
            ..DataSourceForm::default()
        };
        let source = build_data_source(&form);
        assert!(
            source
                .id
                .as_deref()
                .is_some_and(|id| id.starts_with("src_"))
        );
        assert_eq!(source.name.as_deref(), Some("生产库"));
        assert_eq!(source.r#type.as_deref(), Some("DATABASE"));
        assert_eq!(source.jdbc_url.as_deref(), Some("jdbc:sqlite:demo.db"));
        assert_eq!(source.username.as_deref(), Some("sa"));
        assert_ne!(source.password.as_deref(), Some("secret"));
        assert_eq!(
            source.password.as_deref().and_then(deobfuscate).as_deref(),
            Some("secret")
        );
        assert!(source.excel_path.is_none());
        assert!(source.json_url.is_none());
    }

    #[test]
    fn should_fill_only_selected_type_fields_when_build() {
        let excel = DataSourceForm {
            name: "表".to_owned(),
            source_type: Some("EXCEL".to_owned()),
            excel_path: " C:/data.xlsx ".to_owned(),
            jdbc_url: "jdbc:mysql://x".to_owned(),
            ..DataSourceForm::default()
        };
        let source = build_data_source(&excel);
        assert_eq!(source.excel_path.as_deref(), Some("C:/data.xlsx"));
        assert!(source.jdbc_url.is_none());
        assert!(source.password.is_none());

        let json = DataSourceForm {
            name: "接口".to_owned(),
            source_type: Some("JSON_URL".to_owned()),
            json_url: " https://example.com/data.json ".to_owned(),
            ..DataSourceForm::default()
        };
        let source = build_data_source(&json);
        assert_eq!(
            source.json_url.as_deref(),
            Some("https://example.com/data.json")
        );
        assert!(source.excel_path.is_none());
    }

    #[test]
    fn should_reject_blank_name_or_missing_url_when_validate() {
        let mut form = DataSourceForm::default();
        assert_eq!(
            validate_data_source(&form),
            ["请输入数据源名称", "请输入 JDBC URL"]
        );
        form.name = "库".to_owned();
        assert_eq!(validate_data_source(&form), ["请输入 JDBC URL"]);
        form.source_type = Some("EXCEL".to_owned());
        assert_eq!(validate_data_source(&form), ["请选择 Excel 文件"]);
        form.source_type = None;
        assert_eq!(
            validate_data_source(&form),
            ["请选择数据源类型"],
            "类型缺失时源实现提前返回，不再校验类型字段"
        );
    }

    #[test]
    fn should_require_http_url_when_json_url_invalid() {
        let mut form = DataSourceForm {
            name: "接口".to_owned(),
            source_type: Some("JSON_URL".to_owned()),
            ..DataSourceForm::default()
        };
        assert_eq!(validate_data_source(&form), ["请输入 JSON URL"]);
        form.json_url = "ftp://example.com/data.json".to_owned();
        assert_eq!(
            validate_data_source(&form),
            ["JSON URL 仅支持 http/https 协议"]
        );
        form.json_url = "https://example.com/data.json".to_owned();
        assert!(validate_data_source(&form).is_empty());
        form.json_url = "http:///path".to_owned();
        assert_eq!(
            validate_data_source(&form),
            ["JSON URL 仅支持 http/https 协议"]
        );
    }

    #[test]
    fn should_keep_unknown_enum_values_when_selection_unchanged() {
        // 未改选：未知类型原样回写（源 ComboBox setValue 词表外值后原样写回）。
        assert_eq!(
            keep_or_select(Some("LEGACY"), 0, 0, &DATASOURCE_TYPES),
            Some("LEGACY".to_owned())
        );
        // 改选：写入词表值。
        assert_eq!(
            keep_or_select(Some("LEGACY"), 0, 2, &DATASOURCE_TYPES),
            Some("JSON_URL".to_owned())
        );
        // 已知值未改选同样原样保留。
        assert_eq!(
            keep_or_select(Some("EXCEL"), 1, 1, &DATASOURCE_TYPES),
            Some("EXCEL".to_owned())
        );
        // 变量重置周期空串（不重置）与未知自动递增保留。
        assert_eq!(
            keep_or_select(Some(""), 3, 3, &AUTO_RESET_VALUES),
            Some(String::new())
        );
        assert_eq!(
            keep_or_select(Some("X"), 1, 1, &AUTO_ADD_VALUES),
            Some("X".to_owned())
        );
        // 未知类型仍由校验阻止保存（源「不支持的数据源类型」）。
        let form = DataSourceForm {
            name: "源".to_owned(),
            source_type: Some("LEGACY".to_owned()),
            ..DataSourceForm::default()
        };
        assert_eq!(
            validate_data_source(&form),
            ["不支持的数据源类型：LEGACY".to_owned()]
        );
    }

    #[test]
    fn should_reject_unknown_source_type_when_validate() {
        let form = DataSourceForm {
            name: "x".to_owned(),
            source_type: Some("H2".to_owned()),
            ..DataSourceForm::default()
        };
        assert_eq!(validate_data_source(&form), ["不支持的数据源类型：H2"]);
    }

    #[test]
    fn should_detect_http_url_like_dialog() {
        assert!(is_http_url("https://example.com/data.json"));
        assert!(is_http_url("HTTPS://example.com/data.json"));
        assert!(is_http_url("http://127.0.0.1:8080/a"));
        assert!(!is_http_url("ftp://example.com/data.json"));
        assert!(!is_http_url("file:///C:/secret.json"));
        assert!(!is_http_url("https:///path"));
        assert!(!is_http_url("not a url"));
    }

    #[test]
    fn should_prefill_form_from_source_and_restore_plain_password() {
        let source = PanelDataSource {
            id: Some("src_1".to_owned()),
            name: Some("生产库".to_owned()),
            r#type: Some("DATABASE".to_owned()),
            jdbc_url: Some("jdbc:sqlite:demo.db".to_owned()),
            username: Some("sa".to_owned()),
            password: Some(obfuscate("secret")),
            datasets: vec![PanelDataset::default()],
            ..PanelDataSource::default()
        };
        let form = DataSourceForm::from_source(&source);
        assert_eq!(form.id.as_deref(), Some("src_1"));
        assert_eq!(form.password, "secret");
        assert_eq!(form.source_type.as_deref(), Some("DATABASE"));
        assert_eq!(form.datasets.len(), 1);
        let rebuilt = form.to_source();
        assert_eq!(rebuilt.id.as_deref(), Some("src_1"));
        assert_eq!(
            rebuilt.password.as_deref().and_then(deobfuscate).as_deref(),
            Some("secret")
        );
        assert_eq!(rebuilt.datasets.len(), 1);
    }

    #[test]
    fn should_keep_datasets_reference_free_when_building_source() {
        let form = DataSourceForm {
            name: "库".to_owned(),
            datasets: vec![PanelDataset {
                name: Some("原始".to_owned()),
                ..PanelDataset::default()
            }],
            ..DataSourceForm::default()
        };
        let source = build_data_source(&form);
        assert_eq!(
            source.datasets.first().and_then(|ds| ds.name.as_deref()),
            Some("原始")
        );
    }

    #[test]
    fn should_build_dataset_with_fields_and_deep_copy_drafts() {
        let source = PanelDataSource {
            id: Some("src_1".to_owned()),
            r#type: Some("DATABASE".to_owned()),
            ..PanelDataSource::default()
        };
        let mut form = DatasetForm::new(&source, None);
        form.name = "物料".to_owned();
        form.query = "SELECT * FROM mtrl".to_owned();
        form.fields.push(PanelField {
            id: Some("code".to_owned()),
            name: Some("编码".to_owned()),
            ..PanelField::default()
        });
        let dataset = build_dataset(&form);
        assert!(
            dataset
                .id
                .as_deref()
                .is_some_and(|id| id.starts_with("ds_"))
        );
        assert_eq!(dataset.data_source_id.as_deref(), Some("src_1"));
        assert_eq!(
            dataset.fields.first().and_then(|field| field.id.as_deref()),
            Some("code")
        );
        assert!(dataset.calc_fields.is_empty());

        let copied = dataset.fields.first().cloned().expect("字段应存在");
        let mut edited = copied;
        edited.name = Some("改后".to_owned());
        assert_eq!(
            form.fields.first().and_then(|field| field.name.as_deref()),
            Some("编码"),
            "构建结果不得反向改动表单草稿"
        );
    }

    #[test]
    fn should_reject_blank_query_and_duplicate_or_invalid_field_ids() {
        let source = PanelDataSource::default();
        let mut form = DatasetForm::new(&source, None);
        form.name = "物料".to_owned();
        assert_eq!(validate_dataset(&form), ["请输入查询语句/工作表/JSON 路径"]);
        form.query = "SELECT 1".to_owned();
        form.fields.push(PanelField {
            id: Some("code".to_owned()),
            ..PanelField::default()
        });
        form.calc_fields.push(PanelField {
            id: Some("code".to_owned()),
            ..PanelField::default()
        });
        form.fields.push(PanelField {
            id: Some("bad id".to_owned()),
            ..PanelField::default()
        });
        form.fields.push(PanelField::default());
        let errors = validate_dataset(&form);
        // 源实现先校验普通字段（含非法/空标识），再累计计算字段的重名。
        assert_eq!(
            errors,
            [
                "字段标识不合法：bad id",
                "字段标识不合法：null",
                "字段标识重复：code"
            ]
        );
    }

    #[test]
    fn should_build_calc_and_normal_fields_exclusively() {
        let mut calc = FieldForm::new(true);
        calc.id = " full_name ".to_owned();
        calc.name = "完整名称".to_owned();
        calc.formula = " $P{a} + '-' + $P{b} ".to_owned();
        let field = build_field(&calc);
        assert_eq!(field.id.as_deref(), Some("full_name"));
        assert_eq!(field.formula.as_deref(), Some("$P{a} + '-' + $P{b}"));
        assert!(field.r#type.is_none());
        assert!(field.format.is_none());

        let mut normal = FieldForm::new(false);
        normal.id = "ship_date".to_owned();
        normal.field_type = Some("date".to_owned());
        normal.format = "yyyy-MM-dd".to_owned();
        normal.formula = "ignored".to_owned();
        let field = build_field(&normal);
        assert_eq!(field.r#type.as_deref(), Some("date"));
        assert_eq!(field.format.as_deref(), Some("yyyy-MM-dd"));
        assert!(field.formula.is_none());
        assert_eq!(DEFAULT_FIELD_TYPE, "text");
    }

    #[test]
    fn should_validate_field_identifier_and_formula() {
        let mut form = FieldForm::new(false);
        assert_eq!(validate_field(&form, None), ["请输入字段标识"]);
        form.id = "bad id".to_owned();
        assert_eq!(
            validate_field(&form, None),
            ["字段标识仅允许字母、数字、下划线、短横线"]
        );
        form.id = "code".to_owned();
        let existing = HashSet::from(["code".to_owned()]);
        assert_eq!(validate_field(&form, Some(&existing)), ["字段标识已存在"]);
        let mut calc = FieldForm::new(true);
        calc.id = "total".to_owned();
        assert_eq!(validate_field(&calc, None), ["请输入计算公式"]);
    }

    #[test]
    fn should_prefill_field_form_and_defaults() {
        let field = PanelField {
            id: Some("code".to_owned()),
            name: Some("编码".to_owned()),
            r#type: None,
            format: Some("yyyy".to_owned()),
            formula: None,
        };
        let normal = FieldForm::from_field(false, &field);
        assert_eq!(normal.field_type.as_deref(), Some(DEFAULT_FIELD_TYPE));
        assert_eq!(normal.format, "yyyy");
        let calc_field = PanelField {
            formula: Some("$P{a}".to_owned()),
            ..PanelField::default()
        };
        let calc = FieldForm::from_field(true, &calc_field);
        assert_eq!(calc.formula, "$P{a}");
        assert_eq!(calc.field_type.as_deref(), Some(DEFAULT_FIELD_TYPE));
    }

    #[test]
    fn should_build_query_param_with_all_types_and_labels() {
        assert_eq!(QUERY_PARAM_TYPES.len(), 6);
        for (code, label) in [
            ("text", "文本"),
            ("number", "数字"),
            ("date", "日期"),
            ("datetime", "日期时间"),
            ("boolean", "布尔"),
            ("dropdown", "下拉框"),
        ] {
            assert_eq!(query_param_type_label(Some(code)), label);
        }
        assert_eq!(query_param_type_label(Some("custom")), "custom");
        assert_eq!(query_param_type_label(None), "");

        let form = QueryParamForm {
            id: " mtrl_code_q ".to_owned(),
            name: "物料编码（查询）".to_owned(),
            param_type: Some("dropdown".to_owned()),
            default_value: " A1 ".to_owned(),
        };
        let param = form.to_param();
        assert_eq!(param.id.as_deref(), Some("mtrl_code_q"));
        assert_eq!(param.name.as_deref(), Some("物料编码（查询）"));
        assert_eq!(param.r#type.as_deref(), Some("dropdown"));
        assert_eq!(param.default_value.as_deref(), Some("A1"));
    }

    #[test]
    fn should_validate_query_param_identifier_and_type() {
        let mut form = QueryParamForm::default();
        assert_eq!(form.validate(None), ["请输入参数标识"]);
        form.id = "bad id".to_owned();
        assert_eq!(
            form.validate(None),
            ["参数标识仅允许字母、数字、下划线、短横线"]
        );
        form.id = "code".to_owned();
        let existing = HashSet::from(["code".to_owned()]);
        assert_eq!(form.validate(Some(&existing)), ["参数标识已存在"]);
        form.param_type = None;
        assert_eq!(form.validate(None), ["请选择参数类型"]);
    }

    #[test]
    fn should_prefill_query_param_form() {
        let form = QueryParamForm::from_param(&PanelQueryParam {
            id: Some("code".to_owned()),
            name: Some("编码".to_owned()),
            r#type: None,
            default_value: Some("A1".to_owned()),
        });
        assert_eq!(form.param_type.as_deref(), Some("text"));
        assert_eq!(form.default_value, "A1");
    }

    #[test]
    fn should_build_variable_with_all_fields_and_split_lists() {
        let form = VariableForm {
            id: " seq_no ".to_owned(),
            name: "流水号".to_owned(),
            value: "0001".to_owned(),
            pre_value: "0000".to_owned(),
            icon: "icon-seq".to_owned(),
            parent_id: "vn_".to_owned(),
            auto_add: Some("Y".to_owned()),
            add_number: " 2 ".to_owned(),
            auto_reset: Some("D".to_owned()),
            reset_value: "0000".to_owned(),
            reset_date: "30".to_owned(),
            time_format: "yyyyMMdd".to_owned(),
            fx: " shadow, glow ,,".to_owned(),
            layer: "L1,L2".to_owned(),
        };
        let parameter = form.to_parameter().expect("变量应可构建");
        assert_eq!(parameter.id.as_deref(), Some("seq_no"));
        assert_eq!(parameter.text.as_deref(), Some("流水号"));
        assert_eq!(parameter.value.as_deref(), Some("0001"));
        assert_eq!(parameter.pre_value.as_deref(), Some("0000"));
        assert_eq!(parameter.icon.as_deref(), Some("icon-seq"));
        assert_eq!(parameter.parent_id.as_deref(), Some("vn_"));
        assert_eq!(parameter.auto_add.as_deref(), Some("Y"));
        assert_eq!(parameter.add_number, 2);
        assert_eq!(parameter.auto_reset.as_deref(), Some("D"));
        assert_eq!(parameter.reset_value, 0);
        assert_eq!(parameter.reset_date, 30);
        assert_eq!(parameter.time_format.as_deref(), Some("yyyyMMdd"));
        assert_eq!(
            parameter.fx.as_deref(),
            Some(&["shadow".to_owned(), "glow".to_owned()][..])
        );
        assert_eq!(
            parameter.layer.as_deref(),
            Some(&["L1".to_owned(), "L2".to_owned()][..])
        );
    }

    #[test]
    fn should_convert_blank_auto_reset_and_numbers_like_source() {
        let form = VariableForm {
            id: "seq_no".to_owned(),
            auto_reset: Some(String::new()),
            auto_add: None,
            ..VariableForm::default()
        };
        let parameter = form.to_parameter().expect("变量应可构建");
        assert_eq!(parameter.auto_reset, None);
        assert_eq!(parameter.auto_add, None);
        assert_eq!(parameter.add_number, 0);
        assert_eq!(parameter.fx.as_deref(), Some(&[][..]));
        assert_eq!(parameter.layer.as_deref(), Some(&[][..]));
        assert_eq!(AUTO_ADD_VALUES, ["Y", "N"]);
        assert_eq!(AUTO_RESET_VALUES, ["D", "M", "Y", ""]);
        assert_eq!(auto_add_label(Some("Y")), "是（Y）");
        assert_eq!(auto_add_label(Some("N")), "否（N）");
        assert_eq!(auto_add_label(None), "");
        assert_eq!(auto_reset_label(None), "不重置");
        assert_eq!(auto_reset_label(Some("")), "不重置");
        assert_eq!(auto_reset_label(Some("D")), "按日（D）");
        assert_eq!(auto_reset_label(Some("M")), "按月（M）");
        assert_eq!(auto_reset_label(Some("Y")), "按年（Y）");
        assert_eq!(auto_reset_label(Some("x")), "x");
    }

    #[test]
    fn should_reject_invalid_variable_count_and_identifier() {
        let mut form = VariableForm::default();
        assert_eq!(form.validate(None), ["请输入变量标识"]);
        form.id = "bad id".to_owned();
        assert_eq!(
            form.validate(None),
            ["变量标识仅允许字母、数字、下划线、短横线"]
        );
        form.id = "seq_no".to_owned();
        let existing = HashSet::from(["seq_no".to_owned()]);
        assert_eq!(form.validate(Some(&existing)), ["变量标识已存在"]);
        form.add_number = "abc".to_owned();
        form.reset_value = "1.5".to_owned();
        form.reset_date = "9".to_owned();
        let errors = form.validate(None);
        assert_eq!(errors, ["自动递增步长必须为整数", "自动重置值必须为整数"]);
        form.add_number = "2".to_owned();
        form.reset_value = "2".to_owned();
        assert_eq!(
            form.to_parameter().map(|parameter| parameter.reset_date),
            Some(9)
        );
        form.add_number = "abc".to_owned();
        assert!(form.to_parameter().is_none());
        // Rust 解析仅接受 ASCII 数字（Java Character.digit 接受全角等 Unicode 数字，登记 parity）。
        form.add_number = "９".to_owned();
        assert!(form.to_parameter().is_none());
    }

    #[test]
    fn should_prefill_variable_form_from_parameter() {
        let form = VariableForm::from_parameter(&ModelParameter {
            id: Some("seq_no".to_owned()),
            text: Some("流水号".to_owned()),
            add_number: 0,
            reset_value: 7,
            reset_date: 0,
            auto_reset: None,
            fx: Some(vec!["shadow".to_owned(), "glow".to_owned()]),
            ..ModelParameter::default()
        });
        assert_eq!(form.id, "seq_no");
        assert_eq!(form.add_number, "");
        assert_eq!(form.reset_value, "7");
        assert_eq!(form.reset_date, "");
        assert_eq!(form.auto_add.as_deref(), Some("N"));
        assert_eq!(form.auto_reset.as_deref(), Some(""));
        assert_eq!(form.fx, "shadow,glow");
    }

    #[test]
    fn should_render_dataset_query_labels_by_source_type() {
        assert_eq!(query_field_label(Some("EXCEL")), "工作表");
        assert_eq!(query_field_label(Some("JSON_URL")), "JSON 路径");
        assert_eq!(query_field_label(Some("DATABASE")), "SQL 语句");
        assert_eq!(query_field_label(None), "SQL 语句");
        assert_eq!(query_field_prompt(Some("EXCEL")), "工作表名称");
        assert_eq!(query_field_prompt(Some("JSON_URL")), "如 $.data[*]");
        assert_eq!(
            query_field_prompt(Some("DATABASE")),
            "如 SELECT * FROM mtrl WHERE code = :code"
        );
    }

    #[test]
    fn should_expose_shared_identifier_type_labels_and_connection_watchdog() {
        assert_eq!(super::CONNECTION_TEST_TIMEOUT, Duration::from_secs(10));
        assert_eq!(
            super::CONNECTION_TEST_TIMEOUT_MESSAGE,
            "连接测试超时（10s）"
        );
        assert!(is_valid_identifier("src-1"));
        assert_eq!(DATASOURCE_TYPES, ["DATABASE", "EXCEL", "JSON_URL"]);
        assert_eq!(source_type_label(Some("JSON_URL")), "JSON");
    }

    #[test]
    fn should_test_sqlite_connection_successfully() {
        let dir = temp_dir();
        if let Err(error) = fs::create_dir_all(&dir) {
            panic!("创建临时目录失败：{error}");
        }
        let path = dir.join("data.db");
        let connection = Connection::open(&path).expect("应可创建临时 SQLite 库");
        connection
            .execute_batch("CREATE TABLE t(x INTEGER); INSERT INTO t VALUES (1);")
            .expect("初始化表失败");
        drop(connection);

        let form = DataSourceForm {
            name: "本地库".to_owned(),
            jdbc_url: format!("jdbc:sqlite:{}", path.display()),
            ..DataSourceForm::default()
        };
        assert_eq!(form.test_connection().as_deref(), Ok("连接成功"));
        let missing = DataSourceForm {
            name: "缺文件".to_owned(),
            source_type: Some("EXCEL".to_owned()),
            ..DataSourceForm::default()
        };
        assert!(
            missing
                .test_connection()
                .is_err_and(|message| message.contains("Excel"))
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
