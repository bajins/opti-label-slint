//! 配置域实体：目标字段、供应商、供应商物料、标签模板及其规则与供应商关联。
//!
//! 所有实体沿用 BaseEntity 审计列（`id/remark/created_by/created_at/updated_by/updated_at`）；
//! `id == 0` 表示未持久化；布尔列以 `bool` 映射 SQLite 整数 0/1，可空列以 `Option` 表示。

/// 目标字段实体，对应 `ocr_label_field` 表。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OcrLabelField {
    /// 自增主键；`0` 表示未持久化。
    pub id: i64,
    /// 字段编码，全局唯一。
    pub field_code: String,
    /// 字段显示名称。
    pub field_name: String,
    /// 是否启用。
    pub enabled: bool,
    /// 备注。
    pub remark: Option<String>,
    /// 创建人。
    pub created_by: String,
    /// 创建时间（`YYYY-MM-DD HH:MM:SS`）。
    pub created_at: String,
    /// 更新人。
    pub updated_by: String,
    /// 更新时间（`YYYY-MM-DD HH:MM:SS`）。
    pub updated_at: String,
}

/// 供应商实体，对应 `ocr_label_sup` 表。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OcrLabelSup {
    /// 自增主键；`0` 表示未持久化。
    pub id: i64,
    /// 供应商编码，全局唯一。
    pub code: String,
    /// 供应商名称。
    pub name: String,
    /// 是否启用。
    pub enabled: bool,
    /// 备注。
    pub remark: Option<String>,
    /// 创建人。
    pub created_by: String,
    /// 创建时间（`YYYY-MM-DD HH:MM:SS`）。
    pub created_at: String,
    /// 更新人。
    pub updated_by: String,
    /// 更新时间（`YYYY-MM-DD HH:MM:SS`）。
    pub updated_at: String,
}

/// 供应商分页列表项：供应商实体及其关联模板数量。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OcrLabelSupListItem {
    /// 供应商实体。
    pub sup: OcrLabelSup,
    /// 关联的标签模板数量。
    pub template_count: i64,
}

/// 供应商物料实体，对应 `ocr_label_sup_mtrl` 表。
///
/// `sup_code/sup_name` 来自关联供应商 JOIN，不属于本表列。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OcrLabelSupMtrl {
    /// 自增主键；`0` 表示未持久化。
    pub id: i64,
    /// 所属供应商主键。
    pub sup_id: i64,
    /// 关联供应商编码（查询时由 JOIN 填充）。
    pub sup_code: String,
    /// 关联供应商名称（查询时由 JOIN 填充）。
    pub sup_name: String,
    /// 供应商物料编码，同一供应商下唯一。
    pub sup_mtrl_code: String,
    /// 标准物料编码。
    pub mtrl_code: String,
    /// 备注。
    pub remark: Option<String>,
    /// 创建人。
    pub created_by: String,
    /// 创建时间（`YYYY-MM-DD HH:MM:SS`）。
    pub created_at: String,
    /// 更新人。
    pub updated_by: String,
    /// 更新时间（`YYYY-MM-DD HH:MM:SS`）。
    pub updated_at: String,
}

/// 标签模板规则实体，对应 `ocr_label_tpl_rule` 表。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OcrLabelTplRule {
    /// 自增主键；`0` 表示未持久化。
    pub id: i64,
    /// 所属模板主键。
    pub template_id: i64,
    /// 目标字段编码。
    pub target_field: String,
    /// 文字轨提取表达式。
    pub ocr_expression: Option<String>,
    /// 替换规则表达式。
    pub escape_expression: Option<String>,
    /// 二维码轨提取表达式。
    pub qrcode_expression: Option<String>,
    /// 是否启用。
    pub enabled: bool,
    /// 备注。
    pub remark: Option<String>,
    /// 创建人。
    pub created_by: String,
    /// 创建时间（`YYYY-MM-DD HH:MM:SS`）。
    pub created_at: String,
    /// 更新人。
    pub updated_by: String,
    /// 更新时间（`YYYY-MM-DD HH:MM:SS`）。
    pub updated_at: String,
}

/// 标签模板-供应商关联实体，对应 `ocr_label_tpl_sup` 表。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OcrLabelTplSup {
    /// 自增主键；`0` 表示未持久化。
    pub id: i64,
    /// 所属模板主键。
    pub template_id: i64,
    /// 关联供应商主键。
    pub sup_id: i64,
    /// 匹配优先级（数值越小越优先，可空）。
    pub priority: Option<i32>,
    /// 供应商标识字段。
    pub identifier: Option<String>,
    /// 供应商特征规则。
    pub feature_rule: Option<String>,
    /// 关联供应商实体（详情/启用查询时填充）。
    pub sup: Option<OcrLabelSup>,
    /// 备注。
    pub remark: Option<String>,
    /// 创建人。
    pub created_by: String,
    /// 创建时间（`YYYY-MM-DD HH:MM:SS`）。
    pub created_at: String,
    /// 更新人。
    pub updated_by: String,
    /// 更新时间（`YYYY-MM-DD HH:MM:SS`）。
    pub updated_at: String,
}

/// 标签模板实体，对应 `ocr_label_tpl` 表及其规则/供应商关联集合。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OcrLabelTpl {
    /// 自增主键；`0` 表示未持久化。
    pub id: i64,
    /// 模板编码，全局唯一。
    pub code: String,
    /// 模板名称。
    pub name: String,
    /// 模板参考图路径（可空）。
    pub image_path: Option<String>,
    /// 匹配优先级（数值越小越优先）。
    pub priority: i32,
    /// 是否启用。
    pub enabled: bool,
    /// 文字轨主匹配规则。
    pub ocr_match_rule: Option<String>,
    /// 二维码轨主匹配规则。
    pub qrcode_match_rule: Option<String>,
    /// 二维码内容净化开关覆盖（`None` 表示跟随系统配置）。
    pub qrcode_content_sanitize: Option<bool>,
    /// 备注。
    pub remark: Option<String>,
    /// 创建人。
    pub created_by: String,
    /// 创建时间（`YYYY-MM-DD HH:MM:SS`）。
    pub created_at: String,
    /// 更新人。
    pub updated_by: String,
    /// 更新时间（`YYYY-MM-DD HH:MM:SS`）。
    pub updated_at: String,
    /// 规则集合（详情查询时按 id 升序填充）。
    pub rules: Vec<OcrLabelTplRule>,
    /// 关联供应商集合（详情查询时按 id 升序填充）。
    pub sups: Vec<OcrLabelTplSup>,
}

/// 标签模板分页列表项：模板实体及规则/关联供应商数量。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OcrLabelTplListItem {
    /// 模板实体（不含子表）。
    pub tpl: OcrLabelTpl,
    /// 规则数量。
    pub rule_count: i64,
    /// 关联供应商数量。
    pub sup_count: i64,
}
