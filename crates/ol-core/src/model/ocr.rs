//! OCR 领域模型：识别日志实体与状态/筛选枚举、字段提取与匹配数据编解码、
//! 识别结果与推送消息、图片下发契约。
//!
//! 核心逻辑：`matchedData` 以 `{sup, fields, mtrlMatches, selectedQrcode}` 对象落库，
//! 反序列化兼容旧版顶层字段数组；`OcrMessage` 按 Java record 字段顺序序列化，
//! 顶层可空字段采用 NON_NULL 语义省略，三个列表字段恒输出数组。
//! 设计意图：识别结果在内存中保留模板/供应商实体引用，落库与推送只携带快照与纯值对象，
//! 避免实体关联带来的循环引用与懒加载问题。

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use tracing::warn;

use super::label::{OcrLabelSup, OcrLabelTpl, OcrLabelTplRule};
use crate::error::{ApiResult, AppError, BusinessCode};
use crate::javacompat::str::{java_is_blank, java_trim, to_lower_root};

/// 识别日志状态，存储值使用枚举名称 `SUCCESS`/`FAILED`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LogStatus {
    /// 成功：识别命中模板。
    #[default]
    Success,
    /// 失败：识别管线异常或未命中模板。
    Failed,
}

impl LogStatus {
    /// 返回存储用的枚举名称。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Success => "SUCCESS",
            Self::Failed => "FAILED",
        }
    }

    /// 容错解析日志状态：去首尾空白并忽略 ASCII 大小写，未知值回退 `Success`。
    ///
    /// 形参 `key`：日志状态文本，可为 `None`。
    pub fn from_key(key: Option<&str>) -> Self {
        match key
            .map(|value| java_trim(value).to_ascii_uppercase())
            .as_deref()
        {
            Some("FAILED") => Self::Failed,
            _ => Self::Success,
        }
    }
}

impl fmt::Display for LogStatus {
    /// 输出存储用的枚举名称。
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// 识别号筛选匹配方式，供识别日志列表页按识别号过滤时选择语义。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OcrNoMatchMode {
    /// 全部：不按识别号过滤（默认）。
    #[default]
    All,
    /// 等于：单值精确匹配。
    Exact,
    /// 模糊：单值子串匹配。
    Contains,
    /// 前缀：单值开头匹配。
    StartsWith,
    /// 多选：中英文逗号分割多值匹配。
    Multiple,
}

impl OcrNoMatchMode {
    /// 默认匹配方式：全部。
    pub const DEFAULT: Self = Self::All;

    /// 返回界面展示名称。
    pub fn display_name(&self) -> &'static str {
        match self {
            Self::All => "全部",
            Self::Exact => "等于",
            Self::Contains => "模糊",
            Self::StartsWith => "前缀",
            Self::Multiple => "多选",
        }
    }

    /// 返回存储/传输用的枚举名称。
    pub fn as_key(&self) -> &'static str {
        match self {
            Self::All => "ALL",
            Self::Exact => "EXACT",
            Self::Contains => "CONTAINS",
            Self::StartsWith => "STARTS_WITH",
            Self::Multiple => "MULTIPLE",
        }
    }

    /// 解析匹配方式：`java_trim` 后精确匹配枚举名称，未知值回退 `All`。
    ///
    /// 形参 `key`：匹配方式文本，可为 `None`。
    pub fn from_key(key: Option<&str>) -> Self {
        match key.map(java_trim) {
            Some("EXACT") => Self::Exact,
            Some("CONTAINS") => Self::Contains,
            Some("STARTS_WITH") => Self::StartsWith,
            Some("MULTIPLE") => Self::Multiple,
            _ => Self::All,
        }
    }
}

/// 识别日志状态筛选枚举，在 [`LogStatus`] 基础上增加「全部」选项。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StatusFilter {
    /// 全部：不按状态过滤。
    #[default]
    All,
    /// 成功。
    Success,
    /// 失败。
    Failed,
}

impl StatusFilter {
    /// 返回界面展示名称。
    pub fn display_name(&self) -> &'static str {
        match self {
            Self::All => "全部",
            Self::Success => "成功",
            Self::Failed => "失败",
        }
    }

    /// 返回对应的日志状态；`All` 返回 `None`（不按状态过滤）。
    pub fn status(&self) -> Option<LogStatus> {
        match self {
            Self::All => None,
            Self::Success => Some(LogStatus::Success),
            Self::Failed => Some(LogStatus::Failed),
        }
    }

    /// 解析状态筛选：接受枚举名称（忽略 ASCII 大小写）或中文显示名，未知值回退 `All`。
    ///
    /// 形参 `key`：状态筛选文本，可为 `None`。
    pub fn from_key(key: Option<&str>) -> Self {
        match key
            .map(|value| java_trim(value).to_ascii_uppercase())
            .as_deref()
        {
            Some("SUCCESS") | Some("成功") => Self::Success,
            Some("FAILED") | Some("失败") => Self::Failed,
            _ => Self::All,
        }
    }
}

/// OCR 识别日志实体，对应 `ocr_log` 表。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OcrLog {
    /// 自增主键；`0` 表示未持久化。
    pub id: i64,
    /// 识别号（唯一追溯标识）。
    pub ocr_no: Option<String>,
    /// 图像路径。
    pub image_path: Option<String>,
    /// OCR 原始识别全文。
    pub ocr_result: Option<String>,
    /// 二维码/条码识别结果 JSON。
    pub qrcode_result: Option<String>,
    /// 规则匹配后的结构化数据 JSON。
    pub matched_data: Option<String>,
    /// 记录状态（`SUCCESS`/`FAILED`）。
    pub status: LogStatus,
    /// 打印成功时间；为空表示未打印。
    pub printed_at: Option<String>,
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

/// 反序列化可空文本：JSON `null` 归一为空串。
///
/// 形参 `deserializer`：待读取的 JSON 反序列化器。
fn deserialize_null_default<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

/// 单条 OCR 规则的目标字段提取明细。
///
/// `ocr_value` 保留源 Java 可空语义：旧格式 JSON 缺少 `ocrValue` 或值为 null 时为 `None`；
/// `qrcode_value` 的 null/缺失统一归一为空串。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FieldExtraction {
    /// 目标字段编码。
    pub target_field: String,
    /// 文字轨提取值（可空）。
    #[serde(default)]
    pub ocr_value: Option<String>,
    /// 二维码轨提取值（缺失或 null 归一为空串）。
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub qrcode_value: String,
}

impl FieldExtraction {
    /// 构造字段提取明细：`ocr_value` 包装为 `Some`，`qrcode_value` 的 `None` 归一为空串。
    ///
    /// 形参 `target_field`：目标字段编码；
    /// 形参 `ocr_value`：文字轨提取值；
    /// 形参 `qrcode_value`：二维码轨提取值，`None` 归一为空串。
    pub fn new(
        target_field: impl Into<String>,
        ocr_value: impl Into<String>,
        qrcode_value: Option<&str>,
    ) -> Self {
        Self {
            target_field: target_field.into(),
            ocr_value: Some(ocr_value.into()),
            qrcode_value: qrcode_value.unwrap_or_default().to_owned(),
        }
    }

    /// 返回文字轨提取值文本；`None` 视为空串。
    pub fn ocr_value_text(&self) -> &str {
        self.ocr_value.as_deref().unwrap_or("")
    }
}

/// 单个二维码（矩阵码）识别结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QrCodeItem {
    /// 二维码格式名（识别器原始值）。
    #[serde(rename = "type")]
    pub r#type: String,
    /// 二维码内容文本。
    pub content: String,
}

/// 条码位置的轴对齐外接矩形，对应源 `java.awt.Rectangle` 的几何字段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BarcodeBbox {
    /// 左上角 x 坐标。
    pub left: i32,
    /// 左上角 y 坐标。
    pub top: i32,
    /// 宽度。
    pub width: i32,
    /// 高度。
    pub height: i32,
}

/// 条码识别明细，对应源 `QrCodeScanner.Barcode`（含类型、内容、矩阵码标志与可选位置）。
#[derive(Debug, Clone, PartialEq)]
pub struct Barcode {
    /// 条码格式名（识别器原始值）。
    pub r#type: String,
    /// 条码内容原文。
    pub content: String,
    /// 是否为二维矩阵码（`false` 表示一维条码）。
    pub matrix: bool,
    /// 外接矩形；`None` 表示识别器未提供位置。
    pub bbox: Option<BarcodeBbox>,
}

/// 单条供应商物料反查匹配结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MtrlMatch {
    /// 供应商编码。
    pub sup_code: String,
    /// 供应商物料编码（标签上提取的）。
    pub sup_mtrl_code: String,
    /// 本系统物料编码（反查得到的目标编码）。
    pub mtrl_code: String,
}

/// 选定供应商快照，仅含编码与名称。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupSnapshot {
    /// 供应商编码。
    pub code: String,
    /// 供应商名称。
    pub name: String,
}

/// `matchedData` 落库的包装结构：选定供应商快照、字段提取明细、物料匹配列表与选定二维码。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MatchedData {
    /// 选定供应商快照；模板未关联供应商或旧格式记录时为 `None`。
    pub sup: Option<SupSnapshot>,
    /// 字段提取明细列表。
    #[serde(default)]
    pub fields: Vec<FieldExtraction>,
    /// 物料反查匹配列表。
    #[serde(default)]
    pub mtrl_matches: Vec<MtrlMatch>,
    /// 选定二维码内容；未选定任何码或旧格式记录时为 `None`。
    pub selected_qrcode: Option<String>,
}

/// 序列化 `matchedData`：对象含 `sup`/`fields`/`mtrlMatches`/`selectedQrcode`，保留 null 节点。
///
/// 形参 `sup`：选定供应商快照，可为 `None`；
/// 形参 `fields`：字段提取明细列表；
/// 形参 `mtrl_matches`：物料反查匹配列表；
/// 形参 `selected_qrcode`：选定二维码内容，可为 `None`。
pub fn serialize_matched_data(
    sup: Option<&SupSnapshot>,
    fields: &[FieldExtraction],
    mtrl_matches: &[MtrlMatch],
    selected_qrcode: Option<&str>,
) -> String {
    let data = MatchedData {
        sup: sup.cloned(),
        fields: fields.to_vec(),
        mtrl_matches: mtrl_matches.to_vec(),
        selected_qrcode: selected_qrcode.map(str::to_owned),
    };
    match serde_json::to_string(&data) {
        Ok(json) => json,
        Err(error) => {
            warn!("matchedData 序列化失败,回退空结构: {error}");
            r#"{"sup":null,"fields":[],"mtrlMatches":[],"selectedQrcode":null}"#.to_owned()
        }
    }
}

/// 反序列化 `matchedData`，兼容新版对象与旧版顶层字段数组。
///
/// 空/空白返回默认值；损坏 JSON 记 `warn!` 后回退默认值；顶层数组按字段列表恢复，
/// 其余字段保持默认（`sup=None`、`mtrl_matches` 空、`selected_qrcode=None`）。
///
/// 形参 `raw`：落库的 `matchedData` 文本，可为 `None`。
pub fn deserialize_matched_data(raw: Option<&str>) -> MatchedData {
    let Some(raw) = raw.filter(|text| !java_is_blank(text)) else {
        return MatchedData::default();
    };
    let parsed = serde_json::from_str::<Value>(raw).and_then(|value| {
        if value.is_array() {
            // 旧格式：纯字段数组，无供应商快照、物料匹配与选定二维码。
            serde_json::from_value::<Vec<FieldExtraction>>(value).map(|fields| MatchedData {
                fields,
                ..MatchedData::default()
            })
        } else {
            serde_json::from_value::<MatchedData>(value)
        }
    });
    match parsed {
        Ok(data) => data,
        Err(error) => {
            warn!("matchedData 反序列化失败,回退空结构: {error}");
            MatchedData::default()
        }
    }
}

/// 序列化二维码识别明细列表为 JSON 数组；空列表返回 `None`。
///
/// 形参 `items`：二维码识别明细列表。
pub fn serialize_qrcodes(items: &[QrCodeItem]) -> Option<String> {
    if items.is_empty() {
        return None;
    }
    match serde_json::to_string(items) {
        Ok(json) => Some(json),
        Err(error) => {
            warn!("qrcodeResult 序列化失败: {error}");
            None
        }
    }
}

/// 反序列化二维码识别明细列表；空/空白或损坏 JSON 返回空列表。
///
/// 形参 `raw`：落库的 `qrcode_result` 文本，可为 `None`。
pub fn deserialize_qrcodes(raw: Option<&str>) -> Vec<QrCodeItem> {
    let Some(raw) = raw.filter(|text| !java_is_blank(text)) else {
        return Vec::new();
    };
    match serde_json::from_str(raw) {
        Ok(items) => items,
        Err(error) => {
            warn!("qrcodeResult 反序列化失败,回退空列表: {error}");
            Vec::new()
        }
    }
}

/// 单次 OCR 识别管线的完整结果。
///
/// 三态语义：`error_message` 为空且 `template` 为 `Some` 表示识别成功；
/// `error_message` 为空且 `template` 为 `None` 表示未识别；`error_message` 非空表示失败。
#[derive(Debug, Clone, PartialEq)]
pub struct OcrResult {
    /// 本次识别的唯一追溯号。
    pub ocr_no: String,
    /// 实时图路径。
    pub image_path: Option<String>,
    /// OCR 原始全文。
    pub ocr_text: Option<String>,
    /// 二维码/条码识别结果 JSON。
    pub qrcode_result: Option<String>,
    /// 命中的标签模板，未识别时为 `None`。
    pub template: Option<OcrLabelTpl>,
    /// 命中模板的得分，未识别时为 `0.0`。
    pub score: f64,
    /// 候选供应商列表。
    pub candidate_sups: Vec<OcrLabelSup>,
    /// 自动选定的供应商，无候选时为 `None`。
    pub selected_sup: Option<OcrLabelSup>,
    /// 命中模板全部启用规则的目标字段提取明细。
    pub field_extractions: Vec<FieldExtraction>,
    /// 命中的规则列表（调试用）。
    pub hit_rules: Vec<OcrLabelTplRule>,
    /// 物料反查匹配列表。
    pub mtrl_matches: Vec<MtrlMatch>,
    /// 选定二维码内容，未选定时为 `None`。
    pub selected_qrcode: Option<String>,
    /// 识别失败原因，非空表示管线异常失败。
    pub error_message: Option<String>,
}

impl OcrResult {
    /// 是否成功识别到模板（未失败且命中模板）。
    pub fn is_matched(&self) -> bool {
        self.error_message.is_none() && self.template.is_some()
    }

    /// 是否为管线异常失败（`error_message` 非空）。
    pub fn is_failed(&self) -> bool {
        self.error_message.is_some()
    }

    /// 是否命中模板且至少一个目标字段提取到非空值（文字轨或码轨任一非 Java 空白）。
    pub fn has_matched_field_values(&self) -> bool {
        if !self.is_matched() {
            return false;
        }
        self.field_extractions.iter().any(|field| {
            field
                .ocr_value
                .as_deref()
                .is_some_and(|value| !java_is_blank(value))
                || !java_is_blank(&field.qrcode_value)
        })
    }

    /// 构造失败结果：仅保留识别号、图像路径、OCR 文本与失败原因，其余字段为空/0。
    ///
    /// 形参 `ocr_no`：识别号；
    /// 形参 `image_path`：图像路径；
    /// 形参 `ocr_text`：OCR 原始文本；
    /// 形参 `error_message`：失败原因。
    pub fn failed(
        ocr_no: impl Into<String>,
        image_path: Option<String>,
        ocr_text: Option<String>,
        error_message: impl Into<String>,
    ) -> Self {
        Self {
            ocr_no: ocr_no.into(),
            image_path,
            ocr_text,
            qrcode_result: None,
            template: None,
            score: 0.0,
            candidate_sups: Vec::new(),
            selected_sup: None,
            field_extractions: Vec::new(),
            hit_rules: Vec::new(),
            mtrl_matches: Vec::new(),
            selected_qrcode: None,
            error_message: Some(error_message.into()),
        }
    }
}

/// 候选供应商精简信息，仅含前端展示与改选所需的编码/名称。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupInfo {
    /// 供应商编码。
    pub code: String,
    /// 供应商名称。
    pub name: String,
}

/// OCR 识别结果推送消息。
///
/// 字段顺序对齐源 Java record；顶层可空字段序列化时省略（NON_NULL），
/// `candidate_sups`/`field_extractions`/`mtrl_matches` 恒输出数组。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OcrMessage {
    /// 识别日志 ID。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_id: Option<i64>,
    /// 识别号。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ocr_no: Option<String>,
    /// 实时图路径。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_path: Option<String>,
    /// 日志状态（`SUCCESS`/`FAILED`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// 是否成功匹配到模板。
    pub matched: bool,
    /// 命中模板的得分（历史恢复时为 `None`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
    /// 命中模板编码。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub template_code: Option<String>,
    /// 命中模板名称。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub template_name: Option<String>,
    /// 自动选定供应商编码。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_sup_code: Option<String>,
    /// 自动选定供应商名称。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_sup_name: Option<String>,
    /// 候选供应商列表（恒输出数组）。
    #[serde(default)]
    pub candidate_sups: Vec<SupInfo>,
    /// 字段提取明细（恒输出数组）。
    #[serde(default)]
    pub field_extractions: Vec<FieldExtraction>,
    /// OCR 原始全文。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ocr_text: Option<String>,
    /// 二维码/条码识别结果 JSON。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub qrcode_result: Option<String>,
    /// 物料反查匹配列表（恒输出数组）。
    #[serde(default)]
    pub mtrl_matches: Vec<MtrlMatch>,
    /// 识别失败原因。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
}

impl OcrMessage {
    /// 从识别日志与识别结果构建推送消息。
    ///
    /// `score` 恒为 `Some(result.score)`；`log` 为 `None` 时省略 `logId` 与 `status`。
    ///
    /// 形参 `log`：已落库的识别日志，落库失败时为 `None`；
    /// 形参 `result`：识别管线产出的完整结果。
    pub fn from_log_result(log: Option<&OcrLog>, result: &OcrResult) -> Self {
        let template = result.template.as_ref();
        let selected = result.selected_sup.as_ref();
        Self {
            log_id: log.map(|entry| entry.id),
            ocr_no: Some(result.ocr_no.clone()),
            image_path: result.image_path.clone(),
            status: log.map(|entry| entry.status.as_str().to_owned()),
            matched: result.is_matched(),
            score: Some(result.score),
            template_code: template.map(|item| item.code.clone()),
            template_name: template.map(|item| item.name.clone()),
            selected_sup_code: selected.map(|sup| sup.code.clone()),
            selected_sup_name: selected.map(|sup| sup.name.clone()),
            candidate_sups: result
                .candidate_sups
                .iter()
                .map(|sup| SupInfo {
                    code: sup.code.clone(),
                    name: sup.name.clone(),
                })
                .collect(),
            field_extractions: result.field_extractions.clone(),
            ocr_text: result.ocr_text.clone(),
            qrcode_result: result.qrcode_result.clone(),
            mtrl_matches: result.mtrl_matches.clone(),
            error_message: result.error_message.clone(),
        }
    }

    /// 从历史识别日志构建推送消息。
    ///
    /// `matched` 按 `status == Success` 判定；模板/得分/失败原因等仅存在于内存结果的字段置空，
    /// 供应商、字段提取与物料匹配从 `matchedData` 反序列化恢复。
    ///
    /// 形参 `log`：历史识别日志。
    pub fn from_log(log: &OcrLog) -> Self {
        let MatchedData {
            sup,
            fields,
            mtrl_matches,
            ..
        } = deserialize_matched_data(log.matched_data.as_deref());
        Self {
            log_id: Some(log.id),
            ocr_no: log.ocr_no.clone(),
            image_path: log.image_path.clone(),
            status: Some(log.status.as_str().to_owned()),
            matched: log.status == LogStatus::Success,
            score: None,
            template_code: None,
            template_name: None,
            selected_sup_code: sup.as_ref().map(|snapshot| snapshot.code.clone()),
            selected_sup_name: sup.as_ref().map(|snapshot| snapshot.name.clone()),
            candidate_sups: Vec::new(),
            field_extractions: fields,
            ocr_text: log.ocr_result.clone(),
            qrcode_result: log.qrcode_result.clone(),
            mtrl_matches,
            error_message: None,
        }
    }

    /// 将识别结果包装为统一 API 响应。
    ///
    /// 识别失败返回 `success=false`、错误码 `OcrFailed`、消息为失败原因，但 `data` 仍携带
    /// `OcrMessage` 供客户端追溯；成功或未识别返回 `ok`。
    ///
    /// 形参 `log`：已落库的识别日志，可为 `None`；
    /// 形参 `result`：识别管线产出的完整结果。
    pub fn to_api_result(log: Option<&OcrLog>, result: &OcrResult) -> ApiResult<Self> {
        let message = Self::from_log_result(log, result);
        if result.is_failed() {
            return ApiResult::fail_with_data(
                BusinessCode::OcrFailed,
                result.error_message.clone().unwrap_or_default(),
                message,
            );
        }
        ApiResult::ok(message)
    }
}

/// 通过识别号获取图片时客户端指定的返回类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    /// Base64 字符串（文本/JSON 形态）。
    Base64,
    /// 二进制：JS Blob 视图。
    Blob,
    /// 二进制：JS ArrayBuffer 视图。
    ArrayBuffer,
    /// 二进制：JS ArrayBufferView（Uint8Array 等）视图。
    ArrayBufferView,
}

impl ImageFormat {
    /// 解析客户端传入的 `type` 参数。
    ///
    /// `None` 或 Java 空白默认 `Base64`；其余按 `java_trim` + Locale.ROOT 小写后匹配别名
    /// （`base64`/`blob`/`arraybuffer`/`array-buffer`/`arraybufferview`/`array-buffer-view`/`uint8array`）；
    /// 非法值返回 `BadRequest`，错误文案保留原始入参。
    ///
    /// 形参 `raw`：客户端原始 `type` 取值，可为 `None`。
    pub fn from_arg(raw: Option<&str>) -> Result<Self, AppError> {
        let Some(raw) = raw else {
            return Ok(Self::Base64);
        };
        if java_is_blank(raw) {
            return Ok(Self::Base64);
        }
        let normalized = to_lower_root(java_trim(raw));
        match normalized.as_str() {
            "base64" => Ok(Self::Base64),
            "blob" => Ok(Self::Blob),
            "arraybuffer" | "array-buffer" => Ok(Self::ArrayBuffer),
            "arraybufferview" | "array-buffer-view" | "uint8array" => Ok(Self::ArrayBufferView),
            _ => Err(AppError::business(
                BusinessCode::BadRequest,
                format!("不支持的图片类型: {raw}"),
            )),
        }
    }

    /// 返回对外标准名（小写无连字符）。
    pub fn wire_name(&self) -> &'static str {
        match self {
            Self::Base64 => "base64",
            Self::Blob => "blob",
            Self::ArrayBuffer => "arraybuffer",
            Self::ArrayBufferView => "arraybufferview",
        }
    }

    /// 是否为二进制下发形态（决定走原始字节而非 Base64 JSON）。
    pub fn is_binary(&self) -> bool {
        !matches!(self, Self::Base64)
    }
}

/// 按识别号获取图片（Base64 形态）的响应载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImagePayload {
    /// 识别号。
    pub ocr_no: String,
    /// 返回形态标准名（恒为 `"base64"`）。
    pub format: String,
    /// 图片媒体类型。
    pub media_type: String,
    /// 图片纯 Base64 字符串（不含 `data:` 前缀）。
    pub image_base64: String,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        FieldExtraction, ImageFormat, ImagePayload, LogStatus, MatchedData, MtrlMatch, OcrLog,
        OcrMessage, OcrNoMatchMode, OcrResult, QrCodeItem, StatusFilter, SupInfo, SupSnapshot,
        deserialize_matched_data, deserialize_qrcodes, serialize_matched_data, serialize_qrcodes,
    };
    use crate::error::{AppError, BusinessCode};
    use crate::model::{OcrLabelSup, OcrLabelTpl};

    fn sample_template() -> OcrLabelTpl {
        OcrLabelTpl {
            id: 1,
            code: "TPL-001".to_owned(),
            name: "模板A".to_owned(),
            image_path: None,
            priority: 1,
            enabled: true,
            ocr_match_rule: None,
            qrcode_match_rule: None,
            qrcode_content_sanitize: None,
            remark: None,
            created_by: "system".to_owned(),
            created_at: "2026-12-21 10:00:00".to_owned(),
            updated_by: "system".to_owned(),
            updated_at: "2026-12-21 10:00:00".to_owned(),
            rules: Vec::new(),
            sups: Vec::new(),
        }
    }

    fn sample_sup() -> OcrLabelSup {
        OcrLabelSup {
            id: 3,
            code: "S01".to_owned(),
            name: "Acme".to_owned(),
            enabled: true,
            remark: None,
            created_by: "system".to_owned(),
            created_at: "2026-12-21 10:00:00".to_owned(),
            updated_by: "system".to_owned(),
            updated_at: "2026-12-21 10:00:00".to_owned(),
        }
    }

    fn sample_log(status: LogStatus) -> OcrLog {
        OcrLog {
            id: 7,
            ocr_no: Some("OCR-20261221103000-00ab".to_owned()),
            image_path: Some("/img/a.png".to_owned()),
            ocr_result: Some("ABC".to_owned()),
            qrcode_result: None,
            matched_data: None,
            status,
            printed_at: None,
            remark: None,
            created_by: "system".to_owned(),
            created_at: "2026-12-21 10:30:00".to_owned(),
            updated_by: "system".to_owned(),
            updated_at: "2026-12-21 10:30:00".to_owned(),
        }
    }

    fn unmatched_result() -> OcrResult {
        OcrResult {
            ocr_no: "OCR-20261221103000-00ab".to_owned(),
            image_path: Some("/img/a.png".to_owned()),
            ocr_text: Some("ABC".to_owned()),
            qrcode_result: None,
            template: None,
            score: 0.0,
            candidate_sups: Vec::new(),
            selected_sup: None,
            field_extractions: Vec::new(),
            hit_rules: Vec::new(),
            mtrl_matches: Vec::new(),
            selected_qrcode: None,
            error_message: None,
        }
    }

    #[test]
    fn should_roundtrip_matched_data_and_accept_legacy_array() {
        let sup = SupSnapshot {
            code: "S01".to_owned(),
            name: "Acme".to_owned(),
        };
        let fields = vec![FieldExtraction::new("name", "screw", None)];
        let raw = serialize_matched_data(Some(&sup), &fields, &[], None);
        assert_eq!(
            raw,
            r#"{"sup":{"code":"S01","name":"Acme"},"fields":[{"targetField":"name","ocrValue":"screw","qrcodeValue":""}],"mtrlMatches":[],"selectedQrcode":null}"#
        );
        assert_eq!(
            serialize_matched_data(None, &[], &[], None),
            r#"{"sup":null,"fields":[],"mtrlMatches":[],"selectedQrcode":null}"#
        );
        let mtrl = vec![MtrlMatch {
            sup_code: "S01".to_owned(),
            sup_mtrl_code: "SUP01".to_owned(),
            mtrl_code: "M001".to_owned(),
        }];
        assert_eq!(
            serialize_matched_data(Some(&sup), &fields, &mtrl, None),
            r#"{"sup":{"code":"S01","name":"Acme"},"fields":[{"targetField":"name","ocrValue":"screw","qrcodeValue":""}],"mtrlMatches":[{"supCode":"S01","supMtrlCode":"SUP01","mtrlCode":"M001"}],"selectedQrcode":null}"#
        );

        let fields = vec![
            FieldExtraction::new("name", "screw", Some("QR-SCREW")),
            FieldExtraction::new("batch", "B07", None),
        ];
        let raw = serialize_matched_data(Some(&sup), &fields, &mtrl, Some("QR-SEL"));
        let data = deserialize_matched_data(Some(&raw));
        assert_eq!(data.sup, Some(sup));
        assert_eq!(data.fields, fields);
        assert_eq!(data.mtrl_matches, mtrl);
        assert_eq!(data.selected_qrcode.as_deref(), Some("QR-SEL"));

        // 旧格式顶层数组：旧键 value 不映射，缺失的 ocrValue/qrcodeValue 归一为 None/空串。
        let legacy = r#"[{"targetField":"name","value":"screw","pattern":"P","ocrExpression":"$1","escapeExpression":""}]"#;
        let data = deserialize_matched_data(Some(legacy));
        assert_eq!(data.sup, None);
        assert_eq!(data.fields.len(), 1);
        assert_eq!(data.fields[0].target_field, "name");
        assert_eq!(data.fields[0].ocr_value, None);
        assert_eq!(data.fields[0].ocr_value_text(), "");
        assert_eq!(data.fields[0].qrcode_value, "");
        assert!(data.mtrl_matches.is_empty());
        assert_eq!(data.selected_qrcode, None);

        // 旧数组显式携带 ocrValue 时正常恢复，缺失的 qrcodeValue 归一为空串。
        let legacy = r#"[{"targetField":"qty","ocrValue":"1"}]"#;
        let data = deserialize_matched_data(Some(legacy));
        assert_eq!(
            data.fields,
            vec![FieldExtraction {
                target_field: "qty".to_owned(),
                ocr_value: Some("1".to_owned()),
                qrcode_value: String::new(),
            }]
        );

        // 未知字段忽略；旧对象缺少 mtrlMatches/selectedQrcode 时归一为空/None。
        let raw = r#"{"sup":{"code":"S01","name":"Acme","extra":"v"},"fields":[{"targetField":"name","ocrValue":"v","matched":true,"unknown":1}],"matched":true,"version":2}"#;
        let data = deserialize_matched_data(Some(raw));
        assert_eq!(data.sup.as_ref().map(|s| s.code.as_str()), Some("S01"));
        assert_eq!(data.sup.as_ref().map(|s| s.name.as_str()), Some("Acme"));
        assert_eq!(data.fields, vec![FieldExtraction::new("name", "v", None)]);
        assert!(data.mtrl_matches.is_empty());
        assert_eq!(data.selected_qrcode, None);

        let raw =
            r#"{"sup":{"code":"S01","name":"Acme"},"fields":[{"targetField":"name","value":"v"}]}"#;
        let data = deserialize_matched_data(Some(raw));
        assert_eq!(data.sup.as_ref().map(|s| s.code.as_str()), Some("S01"));
        assert_eq!(data.fields.len(), 1);
        assert_eq!(data.fields[0].ocr_value, None);
        assert_eq!(data.fields[0].qrcode_value, "");
        assert!(data.mtrl_matches.is_empty());

        // null/空白/损坏回退默认值。
        let nulls = r#"[{"targetField":"x","ocrValue":null,"qrcodeValue":null}]"#;
        let data = deserialize_matched_data(Some(nulls));
        assert_eq!(data.fields.len(), 1);
        assert_eq!(data.fields[0].ocr_value, None);
        assert_eq!(data.fields[0].qrcode_value, "");
        assert_eq!(deserialize_matched_data(None), MatchedData::default());
        assert_eq!(
            deserialize_matched_data(Some("   ")),
            MatchedData::default()
        );
        assert_eq!(
            deserialize_matched_data(Some("{{not a json")),
            MatchedData::default()
        );
    }

    #[test]
    fn should_serialize_qrcodes_and_message_with_non_null_fields() {
        assert_eq!(serialize_qrcodes(&[]), None);
        let items = vec![QrCodeItem {
            r#type: "QR_CODE".to_owned(),
            content: "ABC123".to_owned(),
        }];
        let raw = serialize_qrcodes(&items).unwrap();
        assert_eq!(raw, r#"[{"type":"QR_CODE","content":"ABC123"}]"#);
        assert_eq!(deserialize_qrcodes(Some(&raw)), items);
        assert!(deserialize_qrcodes(None).is_empty());
        assert!(deserialize_qrcodes(Some("  ")).is_empty());
        assert!(deserialize_qrcodes(Some("{{bad")).is_empty());

        let log = sample_log(LogStatus::Success);
        let result = unmatched_result();
        let message = OcrMessage::from_log_result(Some(&log), &result);
        assert_eq!(
            serde_json::to_string(&message).unwrap(),
            r#"{"logId":7,"ocrNo":"OCR-20261221103000-00ab","imagePath":"/img/a.png","status":"SUCCESS","matched":false,"score":0.0,"candidateSups":[],"fieldExtractions":[],"ocrText":"ABC","mtrlMatches":[]}"#
        );
        let value = serde_json::to_value(&message).unwrap();
        let keys: Vec<&str> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys.len(), 10);
        for omitted in [
            "templateCode",
            "templateName",
            "selectedSupCode",
            "selectedSupName",
            "qrcodeResult",
            "errorMessage",
        ] {
            assert!(!value.as_object().unwrap().contains_key(omitted));
        }
        assert_eq!(value.get("score"), Some(&json!(0.0)));
        assert_eq!(value.get("matched"), Some(&json!(false)));
        assert_eq!(value.get("candidateSups"), Some(&json!([])));
        assert_eq!(value.get("fieldExtractions"), Some(&json!([])));
        assert_eq!(value.get("mtrlMatches"), Some(&json!([])));
        let decoded: OcrMessage =
            serde_json::from_str(&serde_json::to_string(&message).unwrap()).unwrap();
        assert_eq!(decoded, message);

        // 无日志时省略 logId/status，其余顺序与 NON_NULL 语义不变。
        let message = OcrMessage::from_log_result(None, &result);
        assert_eq!(
            serde_json::to_string(&message).unwrap(),
            r#"{"ocrNo":"OCR-20261221103000-00ab","imagePath":"/img/a.png","matched":false,"score":0.0,"candidateSups":[],"fieldExtractions":[],"ocrText":"ABC","mtrlMatches":[]}"#
        );

        // 命中模板：16 字段顺序与嵌套对象字段名对齐 Java record。
        let matched_result = OcrResult {
            ocr_no: "OCR-1".to_owned(),
            image_path: Some("/img/a.png".to_owned()),
            ocr_text: Some("OCR 全文".to_owned()),
            qrcode_result: Some(r#"[{"type":"QR_CODE","content":"ABC123"}]"#.to_owned()),
            template: Some(sample_template()),
            score: 2.0,
            candidate_sups: vec![sample_sup()],
            selected_sup: Some(sample_sup()),
            field_extractions: vec![FieldExtraction::new("name", "screw", None)],
            hit_rules: Vec::new(),
            mtrl_matches: vec![MtrlMatch {
                sup_code: "S01".to_owned(),
                sup_mtrl_code: "SUP01".to_owned(),
                mtrl_code: "M001".to_owned(),
            }],
            selected_qrcode: Some("ABC123".to_owned()),
            error_message: None,
        };
        let mut matched_log = sample_log(LogStatus::Success);
        matched_log.id = 9;
        let message = OcrMessage::from_log_result(Some(&matched_log), &matched_result);
        assert_eq!(
            serde_json::to_string(&message).unwrap(),
            r#"{"logId":9,"ocrNo":"OCR-1","imagePath":"/img/a.png","status":"SUCCESS","matched":true,"score":2.0,"templateCode":"TPL-001","templateName":"模板A","selectedSupCode":"S01","selectedSupName":"Acme","candidateSups":[{"code":"S01","name":"Acme"}],"fieldExtractions":[{"targetField":"name","ocrValue":"screw","qrcodeValue":""}],"ocrText":"OCR 全文","qrcodeResult":"[{\"type\":\"QR_CODE\",\"content\":\"ABC123\"}]","mtrlMatches":[{"supCode":"S01","supMtrlCode":"SUP01","mtrlCode":"M001"}]}"#
        );

        // 失败结果：ApiResult 四字段 + data 仍携带 OcrMessage。
        let failed = OcrResult::failed(
            "OCR-2",
            Some("/img/b.png".to_owned()),
            Some("TEXT".to_owned()),
            "原因",
        );
        let api = OcrMessage::to_api_result(None, &failed);
        assert!(!api.success);
        assert_eq!(api.code, BusinessCode::OcrFailed.code());
        assert_eq!(api.message, "原因");
        assert_eq!(
            serde_json::to_string(&api).unwrap(),
            r#"{"success":false,"code":50003,"message":"原因","data":{"ocrNo":"OCR-2","imagePath":"/img/b.png","matched":false,"score":0.0,"candidateSups":[],"fieldExtractions":[],"ocrText":"TEXT","mtrlMatches":[],"errorMessage":"原因"}}"#
        );
        let ok = OcrMessage::to_api_result(None, &unmatched_result());
        assert!(ok.success);
        assert_eq!(ok.code, 0);
        assert_eq!(ok.message, "成功");
        assert!(ok.data.is_some());
    }

    #[test]
    fn should_build_history_message_from_log() {
        let mut log = sample_log(LogStatus::Success);
        log.id = 42;
        log.ocr_result = Some("OCR TEXT".to_owned());
        log.qrcode_result = Some(r#"[{"type":"QR_CODE","content":"ABC123"}]"#.to_owned());
        log.matched_data = Some(serialize_matched_data(
            Some(&SupSnapshot {
                code: "S01".to_owned(),
                name: "Acme".to_owned(),
            }),
            &[FieldExtraction::new("name", "screw", Some("QR-SCREW"))],
            &[MtrlMatch {
                sup_code: "S01".to_owned(),
                sup_mtrl_code: "SUP01".to_owned(),
                mtrl_code: "M001".to_owned(),
            }],
            Some("ABC123"),
        ));

        let message = OcrMessage::from_log(&log);
        assert_eq!(message.log_id, Some(42));
        assert_eq!(message.ocr_no.as_deref(), Some("OCR-20261221103000-00ab"));
        assert_eq!(message.image_path.as_deref(), Some("/img/a.png"));
        assert_eq!(message.status.as_deref(), Some("SUCCESS"));
        assert!(message.matched);
        assert_eq!(message.score, None);
        assert_eq!(message.template_code, None);
        assert_eq!(message.template_name, None);
        assert_eq!(message.selected_sup_code.as_deref(), Some("S01"));
        assert_eq!(message.selected_sup_name.as_deref(), Some("Acme"));
        assert!(message.candidate_sups.is_empty());
        assert_eq!(
            message.field_extractions,
            vec![FieldExtraction::new("name", "screw", Some("QR-SCREW"))]
        );
        assert_eq!(message.ocr_text.as_deref(), Some("OCR TEXT"));
        assert_eq!(
            message.qrcode_result.as_deref(),
            Some(r#"[{"type":"QR_CODE","content":"ABC123"}]"#)
        );
        assert_eq!(
            message.mtrl_matches,
            vec![MtrlMatch {
                sup_code: "S01".to_owned(),
                sup_mtrl_code: "SUP01".to_owned(),
                mtrl_code: "M001".to_owned(),
            }]
        );
        assert_eq!(message.error_message, None);
        assert_eq!(
            serde_json::to_string(&message).unwrap(),
            r#"{"logId":42,"ocrNo":"OCR-20261221103000-00ab","imagePath":"/img/a.png","status":"SUCCESS","matched":true,"selectedSupCode":"S01","selectedSupName":"Acme","candidateSups":[],"fieldExtractions":[{"targetField":"name","ocrValue":"screw","qrcodeValue":"QR-SCREW"}],"ocrText":"OCR TEXT","qrcodeResult":"[{\"type\":\"QR_CODE\",\"content\":\"ABC123\"}]","mtrlMatches":[{"supCode":"S01","supMtrlCode":"SUP01","mtrlCode":"M001"}]}"#
        );

        // FAILED 历史日志：matched=false，matchedData 缺失时字段与物料为空。
        let mut failed_log = sample_log(LogStatus::Failed);
        failed_log.matched_data = None;
        let message = OcrMessage::from_log(&failed_log);
        assert!(!message.matched);
        assert_eq!(message.status.as_deref(), Some("FAILED"));
        assert_eq!(message.selected_sup_code, None);
        assert!(message.candidate_sups.is_empty());
        assert!(message.field_extractions.is_empty());
        assert!(message.mtrl_matches.is_empty());
        let value = serde_json::to_value(&message).unwrap();
        assert!(!value.as_object().unwrap().contains_key("score"));
        assert_eq!(value.get("candidateSups"), Some(&json!([])));
    }

    #[test]
    fn should_parse_image_format_aliases_and_reject_unknown() {
        assert_eq!(ImageFormat::from_arg(None).unwrap(), ImageFormat::Base64);
        assert_eq!(
            ImageFormat::from_arg(Some("  ")).unwrap(),
            ImageFormat::Base64
        );
        assert_eq!(
            ImageFormat::from_arg(Some("\u{3000}")).unwrap(),
            ImageFormat::Base64
        );
        assert_eq!(
            ImageFormat::from_arg(Some(" Base64 ")).unwrap(),
            ImageFormat::Base64
        );
        assert_eq!(
            ImageFormat::from_arg(Some("BLOB")).unwrap(),
            ImageFormat::Blob
        );
        assert_eq!(
            ImageFormat::from_arg(Some("array-buffer")).unwrap(),
            ImageFormat::ArrayBuffer
        );
        assert_eq!(
            ImageFormat::from_arg(Some("ArrayBuffer")).unwrap(),
            ImageFormat::ArrayBuffer
        );
        assert_eq!(
            ImageFormat::from_arg(Some("array-buffer-view")).unwrap(),
            ImageFormat::ArrayBufferView
        );
        assert_eq!(
            ImageFormat::from_arg(Some("uint8array")).unwrap(),
            ImageFormat::ArrayBufferView
        );
        assert_eq!(
            ImageFormat::from_arg(Some("arraybufferview")).unwrap(),
            ImageFormat::ArrayBufferView
        );
        assert_eq!(ImageFormat::Base64.wire_name(), "base64");
        assert_eq!(ImageFormat::Blob.wire_name(), "blob");
        assert_eq!(ImageFormat::ArrayBuffer.wire_name(), "arraybuffer");
        assert_eq!(ImageFormat::ArrayBufferView.wire_name(), "arraybufferview");
        assert!(!ImageFormat::Base64.is_binary());
        assert!(ImageFormat::Blob.is_binary());
        assert!(ImageFormat::ArrayBuffer.is_binary());
        assert!(ImageFormat::ArrayBufferView.is_binary());

        let error = ImageFormat::from_arg(Some("png")).unwrap_err();
        assert_eq!(
            error,
            AppError::business(BusinessCode::BadRequest, "不支持的图片类型: png")
        );
        // 非法值错误文案使用原始入参（不 trim）。
        let error = ImageFormat::from_arg(Some(" PNG ")).unwrap_err();
        assert_eq!(
            error,
            AppError::business(BusinessCode::BadRequest, "不支持的图片类型:  PNG ")
        );

        let payload = ImagePayload {
            ocr_no: "OCR-1".to_owned(),
            format: ImageFormat::Base64.wire_name().to_owned(),
            media_type: "image/png".to_owned(),
            image_base64: "AAA".to_owned(),
        };
        assert_eq!(
            serde_json::to_string(&payload).unwrap(),
            r#"{"ocrNo":"OCR-1","format":"base64","mediaType":"image/png","imageBase64":"AAA"}"#
        );
    }

    #[test]
    fn should_parse_log_status_filters_and_modes() {
        assert_eq!(LogStatus::Success.as_str(), "SUCCESS");
        assert_eq!(LogStatus::Failed.as_str(), "FAILED");
        assert_eq!(LogStatus::Success.to_string(), "SUCCESS");
        assert_eq!(LogStatus::Failed.to_string(), "FAILED");
        assert_eq!(LogStatus::from_key(None), LogStatus::Success);
        assert_eq!(LogStatus::from_key(Some("")), LogStatus::Success);
        assert_eq!(LogStatus::from_key(Some(" FAILED ")), LogStatus::Failed);
        assert_eq!(LogStatus::from_key(Some("failed")), LogStatus::Failed);
        assert_eq!(LogStatus::from_key(Some("unknown")), LogStatus::Success);

        assert_eq!(OcrNoMatchMode::DEFAULT, OcrNoMatchMode::All);
        assert_eq!(OcrNoMatchMode::from_key(None), OcrNoMatchMode::All);
        assert_eq!(
            OcrNoMatchMode::from_key(Some(" EXACT ")),
            OcrNoMatchMode::Exact
        );
        // 仅 java_trim 后精确匹配，大小写不同视为未知回退 All。
        assert_eq!(OcrNoMatchMode::from_key(Some("exact")), OcrNoMatchMode::All);
        assert_eq!(
            OcrNoMatchMode::from_key(Some("STARTS_WITH")),
            OcrNoMatchMode::StartsWith
        );
        assert_eq!(
            OcrNoMatchMode::from_key(Some("MULTIPLE")),
            OcrNoMatchMode::Multiple
        );
        assert_eq!(OcrNoMatchMode::from_key(Some("bad")), OcrNoMatchMode::All);
        let modes = [
            (OcrNoMatchMode::All, "全部", "ALL"),
            (OcrNoMatchMode::Exact, "等于", "EXACT"),
            (OcrNoMatchMode::Contains, "模糊", "CONTAINS"),
            (OcrNoMatchMode::StartsWith, "前缀", "STARTS_WITH"),
            (OcrNoMatchMode::Multiple, "多选", "MULTIPLE"),
        ];
        for (mode, name, key) in modes {
            assert_eq!(mode.display_name(), name);
            assert_eq!(mode.as_key(), key);
            assert_eq!(OcrNoMatchMode::from_key(Some(key)), mode);
        }

        assert_eq!(StatusFilter::All.display_name(), "全部");
        assert_eq!(StatusFilter::Success.display_name(), "成功");
        assert_eq!(StatusFilter::Failed.display_name(), "失败");
        assert_eq!(StatusFilter::All.status(), None);
        assert_eq!(StatusFilter::Success.status(), Some(LogStatus::Success));
        assert_eq!(StatusFilter::Failed.status(), Some(LogStatus::Failed));
        assert_eq!(
            StatusFilter::from_key(Some("SUCCESS")),
            StatusFilter::Success
        );
        assert_eq!(StatusFilter::from_key(Some("Failed")), StatusFilter::Failed);
        assert_eq!(StatusFilter::from_key(Some("成功")), StatusFilter::Success);
        assert_eq!(StatusFilter::from_key(Some(" 失败 ")), StatusFilter::Failed);
        assert_eq!(StatusFilter::from_key(Some("全部")), StatusFilter::All);
        assert_eq!(StatusFilter::from_key(None), StatusFilter::All);
        assert_eq!(StatusFilter::from_key(Some("bad")), StatusFilter::All);
    }

    #[test]
    fn should_describe_ocr_result_states() {
        let mut unmatched = unmatched_result();
        unmatched.field_extractions = vec![FieldExtraction::new("sn", "OCR-1", Some("QR-1"))];
        assert!(!unmatched.is_matched());
        assert!(!unmatched.is_failed());
        assert!(!unmatched.has_matched_field_values());

        let matched = OcrResult {
            template: Some(sample_template()),
            score: 1.0,
            field_extractions: vec![FieldExtraction::new("sn", "", Some("QR-1"))],
            ..unmatched_result()
        };
        assert!(matched.is_matched());
        assert!(!matched.is_failed());
        assert!(matched.has_matched_field_values());

        let blank = OcrResult {
            field_extractions: vec![
                FieldExtraction::new("sn", "  ", None),
                FieldExtraction {
                    target_field: "lot".to_owned(),
                    ocr_value: None,
                    qrcode_value: String::new(),
                },
            ],
            ..matched.clone()
        };
        assert!(!blank.has_matched_field_values());
        // NBSP 不属于 Java 空白，视为有效字段值。
        let nbsp = OcrResult {
            field_extractions: vec![FieldExtraction::new("sn", "\u{00A0}", None)],
            ..matched.clone()
        };
        assert!(nbsp.has_matched_field_values());

        let failed_with_template = OcrResult {
            error_message: Some("识别失败".to_owned()),
            ..matched.clone()
        };
        assert!(failed_with_template.is_failed());
        assert!(!failed_with_template.is_matched());
        assert!(!failed_with_template.has_matched_field_values());

        let failed = OcrResult::failed(
            "OCR-2",
            Some("/img/b.png".to_owned()),
            Some("TEXT".to_owned()),
            "原因",
        );
        assert_eq!(failed.ocr_no, "OCR-2");
        assert_eq!(failed.image_path.as_deref(), Some("/img/b.png"));
        assert_eq!(failed.ocr_text.as_deref(), Some("TEXT"));
        assert_eq!(failed.qrcode_result, None);
        assert_eq!(failed.template, None);
        assert_eq!(failed.score, 0.0);
        assert!(failed.candidate_sups.is_empty());
        assert_eq!(failed.selected_sup, None);
        assert!(failed.field_extractions.is_empty());
        assert!(failed.hit_rules.is_empty());
        assert!(failed.mtrl_matches.is_empty());
        assert_eq!(failed.selected_qrcode, None);
        assert_eq!(failed.error_message.as_deref(), Some("原因"));
        assert!(failed.is_failed());
        assert!(!failed.is_matched());

        let sup_info = SupInfo {
            code: "S01".to_owned(),
            name: "Acme".to_owned(),
        };
        assert_eq!(
            serde_json::to_string(&sup_info).unwrap(),
            r#"{"code":"S01","name":"Acme"}"#
        );
    }
}
