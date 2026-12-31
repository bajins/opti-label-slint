//! 识别中心页：识别结果展示、字段补录、二维码匹配与打印入口。
//!
//! 核心逻辑：页面状态收敛在纯逻辑的 [`MatchState`] 中——字段展示以启用目标字段为基准，
//! 提取值按目标字段回填，字典外/禁用字段追加末尾；二维码优先展示选定码，否则拼接全部码
//! 内容；显示值统一转义不可见字符；打印数据按固定键、别名与缺省值组装。
//! 设计意图：全部文案、排序与取值规则为纯函数，可在无界面环境下单测；控制器只负责后台
//! 任务编排、令牌校验与 Slint 全局同步。识别结果优先由 `OcrDoneEvent` 队列驱动，后台任务
//! 返回值作为兜底并按识别号去重，保证同一次识别在实时事件与兜底路径间只应用一次。

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ol_core::error::AppError;
use ol_core::javacompat::str::{Utf16Str, java_is_blank, java_trim};
use ol_core::model::ocr::{FieldExtraction, OcrResult};
use ol_core::model::{OcrLabelField, OcrLabelSup, OcrLabelSupMtrl, PrinterTpl, PrtToolType};
use ol_core::perf;
use ol_core::qrtext::{escape_control_for_display, unescape_control_from_display};
use ol_ocr::events::OcrDoneEvent;
use serde_json::Value;
use slint::{ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel};
use tracing::warn;

use crate::app::{
    AppWindow, ComboItem as SlintComboItem, MatchFieldRow as SlintMatchFieldRow, OcrMatchState,
};
use crate::nav::PageId;
use crate::page_host::PageController;
use crate::pages::StartupController;
use crate::print_services::RealPrintPort;
use crate::shell::{with_cached_page, with_current_page};
use crate::toast::ToastKind;

/// 预览图最长边上限（像素）：匹配页只按面板宽度等比适配、不支持缩放，
/// 2048 在 200% 界面缩放/高 DPI 下仍有富余，同时避免 20MP 原图常驻与上传卡顿。
const PREVIEW_MAX_EDGE: u32 = 2048;

/// 等待识别时的元信息文案。
pub const META_WAITING: &str = "等待识别";
/// 历史恢复元信息前缀（后接 OCR 字符数）。
pub const HISTORY_META_PREFIX: &str = "最近识别记录(历史)\nOCR 字符数: ";
/// 无任何目标字段时的提示文案。
// Slint 页面直接渲染该文案，Rust 侧仅在测试中引用以固定口径。
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "由 Slint 页面直接渲染，Rust 侧仅测试引用")
)]
pub const NO_TARGET_FIELDS: &str = "无目标字段";
/// 选择图片对话框标题。
pub const SELECT_IMAGE_TITLE: &str = "选择图片文件";
/// 图片文件过滤器名称。
pub const IMAGE_FILTER_NAME: &str = "图片文件";
/// 图片文件过滤器扩展名。
pub const IMAGE_FILTER_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "bmp", "tiff", "tif"];
/// 全文件过滤器名称。
pub const ALL_FILTER_NAME: &str = "所有文件";
/// 全文件过滤器扩展名（`rfd` 以 `"*"` 表示全部文件）。
pub const ALL_FILTER_EXTENSIONS: &[&str] = &["*"];
/// 打印端口未接入时的错误文案。
pub const PRINT_NOT_CONNECTED: &str = "打印模块尚未接入";
/// 打印前未选择打印机的校验文案。
pub const PRINT_SELECT_PRINTER: &str = "请选择打印机";
/// 打印前未选择打印模板的校验文案。
pub const PRINT_SELECT_TEMPLATE: &str = "请选择打印模板";
/// 打印模板缺少引擎类型的校验文案。
pub const PRINT_TEMPLATE_NO_ENGINE: &str = "打印模板未配置引擎类型，请在打印模板页修正";
/// 打印模板内容为空的校验文案。
pub const PRINT_TEMPLATE_CONTENT_EMPTY: &str = "打印模板内容为空，请在打印模板页维护";
/// 文件类引擎的模板文件不存在的校验文案。
pub const PRINT_TEMPLATE_FILE_MISSING: &str = "打印模板文件不存在，请在打印模板页重新上传";
/// 打印前没有任何非空字段值的校验文案。
pub const PRINT_NO_FIELD_DATA: &str = "没有可打印的字段数据，请先识别或录入";

/// 进程级请求令牌序列：跨页面实例唯一，避免重建页面后新旧请求令牌碰撞。
static REQUEST_SEQ: AtomicU64 = AtomicU64::new(0);

/// 分配下一个非零请求令牌。
fn next_request_token() -> u64 {
    REQUEST_SEQ.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
}

/// 把 Slint 下标转换为可选行下标；负数返回 `None`。
///
/// 形参 `index`：Slint 回传的下标。
fn slint_index(index: i32) -> Option<usize> {
    usize::try_from(index).ok()
}

/// 把可选行下标转换为 Slint 下标；缺失时返回 `-1`。
///
/// 形参 `index`：可选行下标。
fn index_to_slint(index: Option<usize>) -> i32 {
    index
        .and_then(|value| i32::try_from(value).ok())
        .unwrap_or(-1)
}

/// 计算文本的 UTF-16 码元个数，对齐 Java `String.length()`；`None` 按 0 处理。
///
/// 形参 `text`：待计数的文本。
fn ocr_text_len(text: Option<&str>) -> usize {
    text.map(Utf16Str::from_str)
        .map(|value| value.len())
        .unwrap_or(0)
}

/// 构造识别元信息文案：失败/命中/未识别三种首行 + OCR 字符数第二行。
///
/// 形参 `result`：识别结果。
pub fn build_meta_text(result: &OcrResult) -> String {
    let body = if let Some(error) = &result.error_message {
        format!("识别失败: {error}")
    } else if let Some(template) = &result.template {
        format!(
            "命中模板: {} ({})\n匹配分数: {:.2}",
            template.name, template.code, result.score
        )
    } else {
        "未识别到任何模板".to_owned()
    };
    format!(
        "{body}\nOCR 字符数: {}",
        ocr_text_len(result.ocr_text.as_deref())
    )
}

/// 计算字段提取明细的显示值：二维码提取值非空优先，否则回退文字轨提取值；
/// 不可见字符经显示层转义为 `\x{XX}` 可见文本。
///
/// 形参 `extraction`：字段提取明细。
pub fn field_display_value(extraction: &FieldExtraction) -> String {
    let raw = if extraction.qrcode_value.is_empty() {
        extraction.ocr_value_text()
    } else {
        extraction.qrcode_value.as_str()
    };
    escape_control_for_display(Some(raw))
}

/// 计算字段标签文字：名称经 `java_trim` 后为空白时只显示编码，否则显示 `编码（名称）`。
///
/// 形参 `field_code`：目标字段编码；
/// 形参 `field_name`：目标字段名称，可为 `None`。
pub fn field_label_text(field_code: &str, field_name: Option<&str>) -> String {
    let name = java_trim(field_name.unwrap_or(""));
    if java_is_blank(name) {
        field_code.to_owned()
    } else {
        format!("{field_code}（{name}）")
    }
}

/// 从落库的 `qrcode_result` JSON 中解析全部条码内容并以 `"; "` 拼接。
///
/// 空/空白、非数组、空数组或解析失败返回 `None`；`content` 缺失或 Java 空白的码被跳过。
///
/// 形参 `qrcode_result`：落库的条码识别结果 JSON，可为 `None`。
pub fn all_qrcode_contents(qrcode_result: Option<&str>) -> Option<String> {
    let raw = qrcode_result?;
    if java_is_blank(raw) {
        return None;
    }
    let items: Vec<Value> = serde_json::from_str(raw).ok()?;
    let mut joined = String::new();
    for item in items {
        let Some(content) = item.get("content").and_then(Value::as_str) else {
            continue;
        };
        if java_is_blank(content) {
            continue;
        }
        if !joined.is_empty() {
            joined.push_str("; ");
        }
        joined.push_str(content);
    }
    if joined.is_empty() {
        None
    } else {
        Some(joined)
    }
}

/// 计算左栏二维码输入框展示文本：选定码非空白优先，否则拼接全部码内容；均无码时为空串。
/// 最终文本经显示层转义。
///
/// 形参 `result`：识别结果。
pub fn build_qrcode_display_text(result: &OcrResult) -> String {
    if let Some(selected) = result
        .selected_qrcode
        .as_deref()
        .filter(|value| !java_is_blank(value))
    {
        return escape_control_for_display(Some(selected));
    }
    all_qrcode_contents(result.qrcode_result.as_deref())
        .map(|all| escape_control_for_display(Some(&all)))
        .unwrap_or_default()
}

/// 目标字段行（纯逻辑形态）：编码、展示标签与当前值。
#[derive(Debug, Clone, PartialEq, Eq)]
struct FieldRow {
    /// 目标字段编码（打印数据键）。
    field_code: String,
    /// 展示标签（`编码（名称）`）。
    label: String,
    /// 当前值（识别回填或操作员手工修改）。
    value: String,
}

/// 识别中心页面状态：字段字典、识别结果、供应商候选与打印选项。
#[derive(Debug, Clone)]
pub struct MatchState {
    /// 启用的目标字段（按字段编码升序）。
    enabled_fields: Vec<OcrLabelField>,
    /// 全部目标字段的编码到名称映射（含禁用字段，用于识别行标签）。
    field_names: BTreeMap<String, String>,
    /// 最近一次识别结果的字段提取明细（供字段字典延迟加载后重渲染）。
    extractions: Vec<FieldExtraction>,
    /// 是否已渲染识别结果；为 `true` 时字典刷新只增补/更新行，不覆盖手工值。
    result_rendered: bool,
    /// 当前字段行。
    field_rows: Vec<FieldRow>,
    /// 当前供应商候选。
    candidates: Vec<OcrLabelSup>,
    /// 当前选中供应商下标。
    selected_sup_index: Option<usize>,
    /// 是否处于历史恢复状态（供应商下拉禁用，名称取日志快照）。
    history_mode: bool,
    /// 历史恢复的供应商名称快照。
    history_sup_name: Option<String>,
    /// 元信息文本。
    meta_text: String,
    /// OCR 原文。
    ocr_text: String,
    /// 二维码展示文本。
    qrcode_text: String,
    /// 识别号展示文本；无结果为 `-`。
    display_ocr_no: String,
    /// 打印回写使用的识别号；识别失败为 `None`。
    ocr_no: Option<String>,
    /// 当前识别图片路径。
    image_path: Option<String>,
    /// 是否已有实时识别结果（历史恢复不算）。
    has_result: bool,
    /// 最近一次应用的实时识别号，用于事件与兜底路径去重。
    last_applied_ocr_no: Option<String>,
    /// 打印机名称列表。
    printers: Vec<String>,
    /// 打印模板实体列表（下拉显示 `名称（ENGINE_TYPE）`，打印需完整实体）。
    templates: Vec<PrinterTpl>,
    /// 选中打印机下标。
    selected_printer_index: Option<usize>,
    /// 选中打印模板下标。
    selected_template_index: Option<usize>,
}

impl Default for MatchState {
    /// 构造等待识别状态：无字段、无结果、无打印选项。
    fn default() -> Self {
        Self {
            enabled_fields: Vec::new(),
            field_names: BTreeMap::new(),
            extractions: Vec::new(),
            result_rendered: false,
            field_rows: Vec::new(),
            candidates: Vec::new(),
            selected_sup_index: None,
            history_mode: false,
            history_sup_name: None,
            meta_text: META_WAITING.to_owned(),
            ocr_text: String::new(),
            qrcode_text: String::new(),
            display_ocr_no: "-".to_owned(),
            ocr_no: None,
            image_path: None,
            has_result: false,
            last_applied_ocr_no: None,
            printers: Vec::new(),
            templates: Vec::new(),
            selected_printer_index: None,
            selected_template_index: None,
        }
    }
}

impl MatchState {
    /// 返回是否已有实时识别结果。
    pub fn has_result(&self) -> bool {
        self.has_result
    }

    /// 返回字段区是否为空（无任何可展示行）。
    pub fn fields_empty(&self) -> bool {
        self.field_rows.is_empty()
    }

    /// 返回识别号展示文本；无结果时以 `-` 占位。
    pub fn display_ocr_no(&self) -> &str {
        &self.display_ocr_no
    }

    /// 返回当前选中供应商。
    fn selected_sup(&self) -> Option<&OcrLabelSup> {
        self.selected_sup_index
            .and_then(|index| self.candidates.get(index))
    }

    /// 判断供应商下拉是否可用：非历史恢复且候选至少 2 家。
    fn sup_enabled(&self) -> bool {
        !self.history_mode && self.candidates.len() >= 2
    }

    /// 返回当前供应商名称：历史恢复取快照，否则取选中候选。
    fn sup_name(&self) -> String {
        if self.history_mode {
            return self.history_sup_name.clone().unwrap_or_default();
        }
        self.selected_sup()
            .map(|sup| sup.name.clone())
            .unwrap_or_default()
    }

    /// 返回当前供应商编码：未选中时为空串。
    fn sup_code(&self) -> String {
        self.selected_sup()
            .map(|sup| sup.code.clone())
            .unwrap_or_default()
    }

    /// 收集打印物料反查的供应商范围：优先选中供应商，否则全部候选（跳过空白编码）。
    fn sup_codes_for_lookup(&self) -> BTreeSet<String> {
        if let Some(sup) = self.selected_sup().filter(|sup| !java_is_blank(&sup.code)) {
            return BTreeSet::from([sup.code.clone()]);
        }
        self.candidates
            .iter()
            .filter(|sup| !java_is_blank(&sup.code))
            .map(|sup| sup.code.clone())
            .collect()
    }

    /// 返回当前字段行值（键为字段编码，含空白值），供打印数据组装。
    fn field_values(&self) -> Vec<(String, String)> {
        self.field_rows
            .iter()
            .map(|row| (row.field_code.clone(), row.value.clone()))
            .collect()
    }

    /// 返回选中打印机名称。
    fn selected_printer(&self) -> Option<&str> {
        self.selected_printer_index
            .and_then(|index| self.printers.get(index))
            .map(String::as_str)
    }

    /// 返回选中打印模板。
    fn selected_template(&self) -> Option<&PrinterTpl> {
        self.selected_template_index
            .and_then(|index| self.templates.get(index))
    }

    /// 更新目标字段字典：启用字段按编码升序；已渲染结果时仅更新既有行标签。
    ///
    /// 形参 `enabled`：启用的目标字段；
    /// 形参 `all`：全部目标字段（含禁用，用于名称映射）。
    pub fn set_fields(&mut self, mut enabled: Vec<OcrLabelField>, all: Vec<OcrLabelField>) {
        enabled.sort_by(|left, right| left.field_code.cmp(&right.field_code));
        self.enabled_fields = enabled;
        let mut names = BTreeMap::new();
        for field in &all {
            names
                .entry(field.field_code.clone())
                .or_insert_with(|| field.field_name.clone());
        }
        self.field_names = names;
        if !self.result_rendered {
            self.render_empty_state();
            return;
        }
        // 已渲染结果：源仅按新名称映射更新标签，不增删/重排字段行，避免覆盖操作员
        // 正在查看或修改的内容；字典外字段回退为仅显示编码。
        let labels: Vec<String> = self
            .field_rows
            .iter()
            .map(|row| self.field_label_text(&row.field_code))
            .collect();
        for (row, label) in self.field_rows.iter_mut().zip(labels) {
            row.label = label;
        }
    }

    /// 应用实时识别结果；同一识别号只应用一次。
    ///
    /// 形参 `result`：识别管线产出的完整结果。
    ///
    /// 返回 `false` 表示该识别号已应用过（事件与兜底路径重复投递）。
    pub fn apply_live_result(&mut self, result: &OcrResult) -> bool {
        if self.last_applied_ocr_no.as_deref() == Some(result.ocr_no.as_str()) {
            return false;
        }
        self.last_applied_ocr_no = Some(result.ocr_no.clone());
        self.has_result = true;
        self.history_mode = false;
        self.history_sup_name = None;
        self.display_ocr_no = result.ocr_no.clone();
        self.ocr_no = if result.is_failed() {
            None
        } else {
            Some(result.ocr_no.clone())
        };
        self.image_path = result.image_path.clone();
        self.meta_text = build_meta_text(result);
        self.ocr_text = result.ocr_text.clone().unwrap_or_default();
        self.qrcode_text = build_qrcode_display_text(result);
        if result.is_failed() {
            // 失败结果清空匹配数据，仅保留图片、OCR 原文与失败原因。
            self.candidates.clear();
            self.selected_sup_index = None;
            self.render_fields(&[]);
        } else {
            self.candidates = result.candidate_sups.clone();
            self.selected_sup_index = result.selected_sup.as_ref().and_then(|selected| {
                self.candidates
                    .iter()
                    .position(|candidate| candidate.code == selected.code)
            });
            self.render_fields(&result.field_extractions);
        }
        true
    }

    /// 应用历史恢复结果：标注历史元信息，供应商下拉无候选且禁用，名称取日志快照。
    ///
    /// 形参 `result`：从最新识别日志恢复的结果。
    ///
    /// 不设置实时结果标记，保证晚到的实时事件仍可覆盖历史内容。
    pub fn apply_history(&mut self, result: &OcrResult) {
        self.history_mode = true;
        self.history_sup_name = result.selected_sup.as_ref().map(|sup| sup.name.clone());
        self.display_ocr_no = result.ocr_no.clone();
        self.ocr_no = if result.is_failed() {
            None
        } else {
            Some(result.ocr_no.clone())
        };
        self.image_path = result.image_path.clone();
        self.ocr_text = result.ocr_text.clone().unwrap_or_default();
        self.qrcode_text = build_qrcode_display_text(result);
        self.meta_text = format!(
            "{HISTORY_META_PREFIX}{}",
            ocr_text_len(result.ocr_text.as_deref())
        );
        self.candidates.clear();
        self.selected_sup_index = None;
        self.render_fields(&result.field_extractions);
    }

    /// 更新供应商下拉选中下标；越界或负数视为未选中。
    ///
    /// 形参 `index`：Slint 回传的下标。
    fn select_sup(&mut self, index: i32) {
        self.selected_sup_index = slint_index(index).filter(|value| *value < self.candidates.len());
    }

    /// 更新打印机选中下标；越界或负数视为未选中。
    ///
    /// 形参 `index`：Slint 回传的下标。
    fn select_printer(&mut self, index: i32) {
        self.selected_printer_index =
            slint_index(index).filter(|value| *value < self.printers.len());
    }

    /// 更新打印模板选中下标；越界或负数视为未选中。
    ///
    /// 形参 `index`：Slint 回传的下标。
    fn select_template(&mut self, index: i32) {
        self.selected_template_index =
            slint_index(index).filter(|value| *value < self.templates.len());
    }

    /// 更新指定字段行的当前值；下标越界返回 `false`。
    ///
    /// 形参 `index`：字段行下标；
    /// 形参 `value`：新的输入值。
    fn set_field_value(&mut self, index: i32, value: &str) -> bool {
        let Some(row) = slint_index(index).and_then(|index| self.field_rows.get_mut(index)) else {
            return false;
        };
        row.value = value.to_owned();
        true
    }

    /// 更新打印选项并尽量保留原选中项：打印机按名称、模板按主键回找。
    ///
    /// 形参 `printers`：最新打印机名称列表；
    /// 形参 `templates`：最新打印模板实体列表。
    fn set_print_options(&mut self, printers: Vec<String>, templates: Vec<PrinterTpl>) {
        let selected_printer = self.selected_printer().map(str::to_owned);
        let selected_template = self.selected_template().map(|template| template.id);
        self.printers = printers;
        self.templates = templates;
        self.selected_printer_index = selected_printer
            .and_then(|name| self.printers.iter().position(|printer| *printer == name));
        self.selected_template_index = selected_template
            .and_then(|id| self.templates.iter().position(|template| template.id == id));
    }

    /// 用识别明细重建字段行：启用字段升序在前，字典外/禁用但有提取值的字段按首现顺序追加。
    ///
    /// 形参 `extractions`：识别结果的字段提取明细；
    /// 形参 `preserved`：编码到保留值的映射（字典刷新时保留手工值，新结果传空表）。
    fn rows_for(
        &self,
        extractions: &[FieldExtraction],
        preserved: &BTreeMap<String, String>,
    ) -> Vec<FieldRow> {
        // 每个目标字段只取首条提取明细，后续重复项丢弃（对齐源实现的 putIfAbsent）。
        let mut remaining: Vec<&FieldExtraction> = Vec::new();
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        for extraction in extractions {
            if seen.insert(extraction.target_field.as_str()) {
                remaining.push(extraction);
            }
        }
        let mut rows = Vec::new();
        for field in &self.enabled_fields {
            let extraction = remaining
                .iter()
                .position(|item| item.target_field == field.field_code)
                .map(|index| remaining.remove(index));
            let value = preserved
                .get(&field.field_code)
                .cloned()
                .or_else(|| extraction.map(field_display_value))
                .unwrap_or_default();
            rows.push(FieldRow {
                field_code: field.field_code.clone(),
                label: self.field_label_text(&field.field_code),
                value,
            });
        }
        for extraction in remaining {
            let value = preserved
                .get(&extraction.target_field)
                .cloned()
                .unwrap_or_else(|| field_display_value(extraction));
            rows.push(FieldRow {
                field_code: extraction.target_field.clone(),
                label: self.field_label_text(&extraction.target_field),
                value,
            });
        }
        rows
    }

    /// 以当前字典渲染空的字段区（尚无识别结果时）。
    fn render_empty_state(&mut self) {
        let rows: Vec<FieldRow> = self
            .enabled_fields
            .iter()
            .map(|field| FieldRow {
                field_code: field.field_code.clone(),
                label: self.field_label_text(&field.field_code),
                value: String::new(),
            })
            .collect();
        self.field_rows = rows;
    }

    /// 以识别明细重建字段区并标记结果已渲染。
    ///
    /// 形参 `extractions`：识别结果的字段提取明细。
    fn render_fields(&mut self, extractions: &[FieldExtraction]) {
        self.result_rendered = true;
        self.extractions = extractions.to_vec();
        self.field_rows = self.rows_for(&self.extractions, &BTreeMap::new());
    }

    /// 计算字段标签：名称取全部字段映射（含禁用），缺失时回退纯编码。
    ///
    /// 形参 `field_code`：目标字段编码。
    fn field_label_text(&self, field_code: &str) -> String {
        field_label_text(
            field_code,
            self.field_names.get(field_code).map(String::as_str),
        )
    }
}

/// 打印端口：把已组装好的单行打印数据交给具体打印实现。
pub trait PrintPort: Send + Sync {
    /// 执行一次打印并返回打印结果文案。
    ///
    /// 形参 `template`：打印模板实体（引擎类型与模板内容）；
    /// 形参 `printer`：打印机名称；
    /// 形参 `print_data`：单行打印数据（键为模板变量名）；
    /// 形参 `ocr_no`：关联识别号，可为 `None`。
    fn print(
        &self,
        template: &PrinterTpl,
        printer: &str,
        print_data: Vec<BTreeMap<String, String>>,
        ocr_no: Option<&str>,
    ) -> Result<String, AppError>;
}

/// 尚未接入真实打印模块时的占位端口：总是返回未接入错误。
pub struct UnavailablePrintPort;

impl PrintPort for UnavailablePrintPort {
    /// 返回未接入内部错误。
    ///
    /// 形参 `_template`：打印模板实体（占位实现忽略）；
    /// 形参 `_printer`：打印机名称（占位实现忽略）；
    /// 形参 `_print_data`：打印数据（占位实现忽略）；
    /// 形参 `_ocr_no`：识别号（占位实现忽略）。
    fn print(
        &self,
        _template: &PrinterTpl,
        _printer: &str,
        _print_data: Vec<BTreeMap<String, String>>,
        _ocr_no: Option<&str>,
    ) -> Result<String, AppError> {
        Err(AppError::internal(PRINT_NOT_CONNECTED))
    }
}

/// 取物料反查结果的首条命中；首条物料编码空白时视为未命中（对齐源 `matches.get(0)`）。
///
/// 形参 `matches`：供应商物料反查结果。
fn first_mtrl_code(matches: Vec<OcrLabelSupMtrl>) -> Option<String> {
    matches
        .into_iter()
        .next()
        .map(|item| item.mtrl_code)
        .filter(|code| !java_is_blank(code))
}

/// 目标变量不存在或值为空白时用来源值填充；操作员对同名字段的输入优先保留。
///
/// 形参 `data`：打印数据；
/// 形参 `key`：目标变量名；
/// 形参 `source_key`：来源变量名。
fn alias_if_blank(data: &mut BTreeMap<String, String>, key: &str, source_key: &str) {
    if data.get(key).is_some_and(|value| !java_is_blank(value)) {
        return;
    }
    let source = data.get(source_key).cloned().unwrap_or_default();
    data.insert(key.to_owned(), source);
}

/// 组装单行打印数据：标准键 + 全部字段输入 + 模板冗余变量名与缺省值 + 物料编码反查。
///
/// 标准键先放、字段值后覆盖；别名仅在目标键缺失或空白时填充；`lpn`/`mtrl_name`/`mtrl_code`
/// 缺失时补空串；`mtrl_code` 已有非空值时不反查，否则用供应商物料编码在给定范围内反查。
///
/// 形参 `ocr_no`：识别号，可为 `None`；
/// 形参 `fields`：字段编码与当前输入值（含空白值）；
/// 形参 `sup_code`：选中供应商编码；
/// 形参 `sup_name`：选中供应商名称；
/// 形参 `qrcode`：反转义后的二维码内容；
/// 形参 `mtrl_code_lookup`：按供应商物料编码反查物料编码的闭包，空范围或无命中返回 `None`。
pub fn build_print_data(
    ocr_no: Option<&str>,
    fields: &[(String, String)],
    sup_code: &str,
    sup_name: &str,
    qrcode: &str,
    mtrl_code_lookup: impl FnOnce(&str) -> Result<Option<String>, AppError>,
) -> BTreeMap<String, String> {
    let mut data = BTreeMap::new();
    data.insert("ocr_no".to_owned(), ocr_no.unwrap_or("").to_owned());
    data.insert("sup_code".to_owned(), sup_code.to_owned());
    data.insert("sup_name".to_owned(), sup_name.to_owned());
    data.insert("qrcode".to_owned(), qrcode.to_owned());
    for (code, value) in fields {
        data.insert(code.clone(), value.clone());
    }
    alias_if_blank(&mut data, "lpn_qty", "qty");
    alias_if_blank(&mut data, "rebo_old_mtrl_code", "sup_mtrl_code");
    data.entry("lpn".to_owned()).or_default();
    data.entry("mtrl_name".to_owned()).or_default();
    data.entry("mtrl_code".to_owned()).or_default();

    let mtrl_code_blank = data
        .get("mtrl_code")
        .is_none_or(|value| java_is_blank(value));
    if mtrl_code_blank
        && let Some(sup_mtrl_code) = data
            .get("sup_mtrl_code")
            .filter(|value| !java_is_blank(value))
            .cloned()
    {
        match mtrl_code_lookup(&sup_mtrl_code) {
            Ok(Some(code)) if !java_is_blank(&code) => {
                data.insert("mtrl_code".to_owned(), code);
            }
            Ok(_) => {}
            // 反查失败不阻断打印，mtrl_code 保持空串。
            Err(error) => warn!("打印物料编码反查失败: {error}"),
        }
    }
    data
}

/// 通过校验的打印请求：目标打印机与打印模板。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrintRequestData {
    /// 打印机名称。
    pub printer: String,
    /// 打印模板实体。
    pub template: PrinterTpl,
}

/// 校验打印输入，错误顺序与文案逐字对齐源 `OcrMatchView.onPrint`。
///
/// 顺序：打印机 → 打印模板 → 引擎类型 → 模板内容 → 文件类引擎的模板文件存在性 →
/// 至少一个非空字段值。OPTI_LABEL 的模板内容是 PrintPanel JSON，不做文件校验。
///
/// 形参 `printer`：选中的打印机名称；
/// 形参 `template`：选中的打印模板实体；
/// 形参 `fields`：全部字段输入值。
///
/// 返回校验通过的打印机名称与模板；失败返回首条错误文案。
pub fn validate_print_inputs(
    printer: Option<&str>,
    template: Option<&PrinterTpl>,
    fields: &[(String, String)],
) -> Result<PrintRequestData, String> {
    let Some(printer) = printer.filter(|value| !java_is_blank(value)) else {
        return Err(PRINT_SELECT_PRINTER.to_owned());
    };
    let Some(template) = template else {
        return Err(PRINT_SELECT_TEMPLATE.to_owned());
    };
    let Some(engine) = template.engine_type else {
        return Err(PRINT_TEMPLATE_NO_ENGINE.to_owned());
    };
    let Some(content) = template
        .template_content
        .as_deref()
        .filter(|value| !java_is_blank(value))
    else {
        return Err(PRINT_TEMPLATE_CONTENT_EMPTY.to_owned());
    };
    // 文件类引擎：内容为模板文件路径，路径非法或文件被删除时给出可操作提示，避免打印链
    // 抛出晦涩错误；Rust 的 `is_file` 对非法路径返回 false，与源捕获 InvalidPathException
    // 后按不存在处理等价。
    if engine != PrtToolType::OptiLabel && !Path::new(content).is_file() {
        return Err(PRINT_TEMPLATE_FILE_MISSING.to_owned());
    }
    if !fields.iter().any(|(_, value)| !java_is_blank(value)) {
        return Err(PRINT_NO_FIELD_DATA.to_owned());
    }
    Ok(PrintRequestData {
        printer: printer.to_owned(),
        template: template.clone(),
    })
}

/// 计算打印模板下拉显示文本：`名称（ENGINE_TYPE）`；引擎类型非法（库中枚举名无法识别）
/// 时只显示名称，由打印校验提示到打印模板页修正。
///
/// 形参 `template`：打印模板实体。
pub fn template_label(template: &PrinterTpl) -> String {
    match template.engine_type {
        Some(engine) => format!("{}（{}）", template.name, engine.as_str()),
        None => template.name.clone(),
    }
}

/// 打印机/模板选项加载结果。
struct PrintOptions {
    /// 打印机名称列表。
    printers: Vec<String>,
    /// 打印模板实体列表。
    templates: Vec<PrinterTpl>,
}

/// 图片解码结果：后台线程产出原始 RGBA 像素，界面线程再转换为 Slint 图片。
struct ImagePixels {
    /// 像素宽度。
    width: u32,
    /// 像素高度。
    height: u32,
    /// RGBA8 像素字节。
    rgba: Vec<u8>,
}

/// 后台解码预览图：超过最长边上限时等比缩略后再转 RGBA，避免大图常驻与 UI 上传卡顿。
///
/// 形参 `path`：图片路径。
fn decode_preview_pixels(path: &Path) -> Result<ImagePixels, AppError> {
    let image = image::open(path).map_err(|error| AppError::internal(error.to_string()))?;
    let image = {
        let _perf = perf::scope("preview.thumbnail");
        if image.width().max(image.height()) > PREVIEW_MAX_EDGE {
            image.thumbnail(PREVIEW_MAX_EDGE, PREVIEW_MAX_EDGE)
        } else {
            image
        }
    };
    let _perf_rgba = perf::scope("preview.to_rgba");
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();
    Ok(ImagePixels {
        width,
        height,
        rgba: rgba.into_raw(),
    })
}

/// 打印操作在界面线程收集的输入快照。
struct PrintSnapshot {
    /// 选中打印机名称。
    printer: Option<String>,
    /// 选中打印模板实体。
    template: Option<PrinterTpl>,
    /// 字段输入值。
    fields: Vec<(String, String)>,
    /// 选中供应商编码。
    sup_code: String,
    /// 选中供应商名称。
    sup_name: String,
    /// 识别号。
    ocr_no: Option<String>,
    /// 物料反查供应商范围。
    sup_codes: BTreeSet<String>,
    /// 打印端口。
    port: Arc<dyn PrintPort>,
}

/// 识别中心页面控制器：持有页面状态、打印进行中标记与异步结果令牌。
pub struct OcrMatchPage {
    /// 启动流控制器弱引用，避免控制器与页面缓存形成引用环。
    controller: Weak<StartupController>,
    /// 页面状态。
    state: RefCell<MatchState>,
    /// 是否已完成首次激活初始化。
    initialized: Cell<bool>,
    /// 打印是否进行中。
    printing: Cell<bool>,
    /// 历史恢复请求令牌。
    history_token: Cell<u64>,
    /// 字段字典请求令牌。
    fields_token: Cell<u64>,
    /// 打印选项请求令牌。
    options_token: Cell<u64>,
    /// 识别（手工/扫码）兜底结果令牌。
    ocr_token: Cell<u64>,
    /// 图片预览加载令牌。
    image_token: Cell<u64>,
    /// 最近一次已请求加载预览的路径；同一路径的结果回填不重复解码。
    preview_path: RefCell<Option<String>>,
}

impl PageController for OcrMatchPage {
    /// 激活页面：首次激活复位全局状态；每次激活刷新字段字典、打印选项，并在无实时结果时恢复历史。
    fn activate(&self) {
        let Some(controller) = self.controller.upgrade() else {
            return;
        };
        if !self.initialized.replace(true)
            && let Some(window) = controller.window.upgrade()
        {
            reset_page_globals(&window);
        }
        // 缓存页重新显示时按内存状态回填字段行，保留切换前的手工输入。
        self.sync_field_globals();
        self.reload_fields(&controller);
        self.reload_print_options(&controller);
        if !self.state.borrow().has_result() {
            self.reload_history(&controller);
        }
    }

    /// 以 `&dyn Any` 暴露自身，供当前页下转型访问。
    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl OcrMatchPage {
    /// 后台加载全部目标字段：启用项用于渲染，全部项用于名称映射；失败按空字典处理。
    ///
    /// 形参 `controller`：启动流控制器，提供配置服务与后台任务入口。
    fn reload_fields(&self, controller: &Rc<StartupController>) {
        let Some(services) = controller.context.config_services.get() else {
            return;
        };
        let service = Arc::clone(&services.field);
        let token = next_request_token();
        self.fields_token.set(token);
        controller.spawn_task(
            move || {
                let _perf = perf::scope("ocr_match.load_fields");
                let all = service.find_all()?;
                let enabled = service.find_enabled()?;
                Ok((all, enabled))
            },
            move |controller, result| {
                let (all, enabled) = match result {
                    Ok(pair) => pair,
                    Err(error) => {
                        // 字典加载失败不影响识别主流程：按空字典渲染提示。
                        warn!("目标字段字典加载失败,按空字典处理: {error}");
                        (Vec::new(), Vec::new())
                    }
                };
                let synced =
                    with_cached_page(controller, PageId::OcrMatch, |page: &OcrMatchPage| {
                        if page.fields_token.get() != token {
                            return None;
                        }
                        let mut state = page.state.borrow_mut();
                        state.set_fields(enabled, all);
                        Some((field_rows_model(&state.field_rows), state.fields_empty()))
                    });
                let Some(Some((rows, empty))) = synced else {
                    return;
                };
                let Some(window) = controller.window.upgrade() else {
                    return;
                };
                let global = window.global::<OcrMatchState>();
                global.set_field_rows(rows);
                global.set_fields_empty(empty);
            },
        );
    }

    /// 后台加载打印选项：打印机名称与打印模板选项，完成后回填并保留原选中项。
    ///
    /// 形参 `controller`：启动流控制器，提供配置域服务（打印模板）与打印机端口。
    fn reload_print_options(&self, controller: &Rc<StartupController>) {
        let Some(services) = controller.context.config_services.get() else {
            return;
        };
        let printer_tpl = Arc::clone(&services.printer_tpl);
        let lister = Arc::clone(&controller.context.printer_lister);
        let token = next_request_token();
        self.options_token.set(token);
        controller.spawn_task(
            move || {
                let _perf = perf::scope("ocr_match.load_print_options");
                let printers = lister.list_printer_names();
                // 模板读取失败使本次选项整体按空列表处理（沿用既有选项加载约定）。
                let templates = printer_tpl.find_all()?;
                Ok(PrintOptions {
                    printers,
                    templates,
                })
            },
            move |controller, result| {
                let options = match result {
                    Ok(options) => options,
                    Err(error) => {
                        // 选项加载失败不阻断识别主流程，打印按钮保持禁用。
                        warn!("打印选项加载失败,按空列表处理: {error}");
                        PrintOptions {
                            printers: Vec::new(),
                            templates: Vec::new(),
                        }
                    }
                };
                let applied =
                    with_cached_page(controller, PageId::OcrMatch, |page: &OcrMatchPage| {
                        if page.options_token.get() != token {
                            return false;
                        }
                        page.state
                            .borrow_mut()
                            .set_print_options(options.printers, options.templates);
                        true
                    });
                if applied == Some(true) {
                    let _ =
                        with_cached_page(controller, PageId::OcrMatch, |page: &OcrMatchPage| {
                            page.sync_print_options_globals();
                        });
                }
            },
        );
    }

    /// 后台读取最近一次识别记录并恢复历史展示；已有实时结果或已离开页面时丢弃。
    ///
    /// 形参 `controller`：启动流控制器，提供 OCR 服务与后台任务入口。
    fn reload_history(&self, controller: &Rc<StartupController>) {
        let Some(services) = controller.context.ocr_services.get() else {
            return;
        };
        let pipeline = Arc::clone(&services.pipeline);
        let token = next_request_token();
        self.history_token.set(token);
        controller.spawn_task(
            move || {
                let _perf = perf::scope("ocr_match.load_history");
                pipeline.get_latest_result()
            },
            move |controller, result| {
                let history = match result {
                    Ok(Some(history)) => history,
                    Ok(None) => return,
                    Err(error) => {
                        // 恢复失败不影响正常使用，实时识别仍正常工作。
                        warn!("恢复最近识别记录失败: {error}");
                        return;
                    }
                };
                let applied =
                    with_cached_page(controller, PageId::OcrMatch, |page: &OcrMatchPage| {
                        if page.history_token.get() != token {
                            return false;
                        }
                        let mut state = page.state.borrow_mut();
                        if state.has_result() {
                            return false;
                        }
                        state.apply_history(&history);
                        true
                    });
                if applied != Some(true) {
                    return;
                }
                let _ = with_cached_page(controller, PageId::OcrMatch, |page: &OcrMatchPage| {
                    page.sync_result_globals();
                    page.load_image();
                });
            },
        );
    }

    /// 应用实时识别结果：去重后同步全部结果相关全局属性、失败提示并加载图片。
    ///
    /// 形参 `result`：识别结果；
    /// 形参 `failure_prefix`：失败提示前缀（手工识别为「识别失败」，扫码匹配为「二维码匹配失败」）。
    ///
    /// 返回 `false` 表示该识别号已应用过或页面已销毁。
    fn apply_result_once(&self, result: &OcrResult, failure_prefix: &str) -> bool {
        let _perf = perf::scope("ui.apply_result_once");
        let Some(controller) = self.controller.upgrade() else {
            return false;
        };
        {
            let mut state = self.state.borrow_mut();
            if !state.apply_live_result(result) {
                return false;
            }
        }
        self.sync_result_globals();
        if result.is_failed() {
            controller.toast(
                ToastKind::Error,
                format!(
                    "{failure_prefix}: {}",
                    result.error_message.as_deref().unwrap_or("")
                ),
            );
        }
        self.load_image();
        true
    }

    /// 处理界面事件队列投递的识别完成事件（由根轮询分发给缓存页）。
    ///
    /// 形参 `events`：按投递顺序排列的识别完成事件。
    pub fn handle_ocr_events(&self, events: Vec<OcrDoneEvent>) {
        for event in events {
            self.apply_result_once(&event.result, "识别失败");
        }
    }

    /// 启动一次手工图片识别：归档后后台执行完整管线，结果经事件队列或兜底路径回到页面。
    ///
    /// 形参 `controller`：启动流控制器；
    /// 形参 `image_path`：待识别的图片路径。
    fn start_recognition(&self, controller: &Rc<StartupController>, image_path: String) {
        let _perf = perf::scope("ui.start_recognition");
        perf::mark("recognize_started");
        let Some(services) = controller.context.ocr_services.get() else {
            controller.toast(ToastKind::Error, "OCR 服务尚未就绪");
            return;
        };
        let services = Arc::clone(services);
        let token = next_request_token();
        self.ocr_token.set(token);
        self.set_loading(true);
        // 归档开启且源图尚未归档时，识别任务会移动源文件（目标路径可能追加序号），
        // 预览改由识别结果路径回填，避免与归档移动竞争同一文件。
        let archive_move_pending = controller
            .context
            .system_config
            .get()
            .is_some_and(|config| config.is_archive_enabled())
            && !services
                .images
                .is_archived_path(Some(Path::new(&image_path)));
        if !archive_move_pending {
            // 选图后立即后台加载预览（与识别并行），不等识别结果回来才显示。
            self.load_preview_for(controller, image_path.clone());
        }
        controller.spawn_task(
            move || -> Result<OcrResult, AppError> {
                let _perf = perf::scope("ocr.recognize_job");
                // 归档（若启用）：先移动后识别；归档关闭/失败时原路径返回。
                let archived = services.images.archive_if_enabled(Some(&image_path));
                // 经服务入口在独立线程上同步等待异步管线，保留识别并发信号量。
                Ok(services.recognize_sync(archived))
            },
            move |controller, result| {
                let _perf = perf::scope("ocr.result_handler");
                let current =
                    with_cached_page(controller, PageId::OcrMatch, |page: &OcrMatchPage| {
                        page.ocr_token.get() == token
                    });
                if current != Some(true) {
                    return;
                }
                match result {
                    Ok(result) => {
                        let _ = with_cached_page(
                            controller,
                            PageId::OcrMatch,
                            |page: &OcrMatchPage| {
                                page.set_loading(false);
                                page.apply_result_once(&result, "识别失败");
                            },
                        );
                    }
                    Err(error) => {
                        let _ = with_cached_page(
                            controller,
                            PageId::OcrMatch,
                            |page: &OcrMatchPage| {
                                page.set_loading(false);
                            },
                        );
                        controller.toast(ToastKind::Error, format!("识别执行异常: {error}"));
                    }
                }
            },
        );
    }

    /// 后台解码当前状态图片路径并回填预览；路径为空时清空预览。
    fn load_image(&self) {
        let Some(controller) = self.controller.upgrade() else {
            return;
        };
        let image_path = self.state.borrow().image_path.clone();
        let Some(path) = image_path.filter(|path| !java_is_blank(path)) else {
            // 无图片：作废在途加载、允许同路径重新请求并清空预览。
            *self.preview_path.borrow_mut() = None;
            self.image_token.set(next_request_token());
            if let Some(window) = controller.window.upgrade() {
                let global = window.global::<OcrMatchState>();
                global.set_preview_image(Image::default());
                global.set_image_width(0);
                global.set_image_height(0);
            }
            return;
        };
        self.load_preview_for(&controller, path);
    }

    /// 后台加载指定路径的预览图：同路径已请求过时跳过，避免选图预览与结果回填重复解码。
    ///
    /// 形参 `controller`：启动流控制器；
    /// 形参 `image_path`：图片路径（调用方已保证非空白）。
    fn load_preview_for(&self, controller: &Rc<StartupController>, image_path: String) {
        {
            let mut current = self.preview_path.borrow_mut();
            if current.as_deref() == Some(image_path.as_str()) {
                return;
            }
            *current = Some(image_path.clone());
        }
        let token = next_request_token();
        self.image_token.set(token);
        let job_path = image_path.clone();
        let error_path = image_path;
        controller.spawn_task(
            move || -> Result<ImagePixels, AppError> {
                let _perf = perf::scope("preview.decode");
                decode_preview_pixels(Path::new(&job_path))
            },
            move |controller, result| {
                let _perf = perf::scope("preview.apply_ui");
                let current =
                    with_cached_page(controller, PageId::OcrMatch, |page: &OcrMatchPage| {
                        page.image_token.get() == token
                    });
                if current != Some(true) {
                    return;
                }
                let Some(window) = controller.window.upgrade() else {
                    return;
                };
                let global = window.global::<OcrMatchState>();
                match result {
                    Ok(pixels) => {
                        let _perf_upload = perf::scope("preview.upload_slint");
                        let buffer = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
                            &pixels.rgba,
                            pixels.width,
                            pixels.height,
                        );
                        global.set_preview_image(Image::from_rgba8(buffer));
                        global.set_image_width(i32::try_from(pixels.width).unwrap_or(i32::MAX));
                        global.set_image_height(i32::try_from(pixels.height).unwrap_or(i32::MAX));
                    }
                    Err(error) => {
                        warn!("图片预览加载失败: {error_path}: {error}");
                        // 失败后清空去重标记：同一路径再次选图/结果回填时应允许重试解码。
                        let _ = with_cached_page(
                            controller,
                            PageId::OcrMatch,
                            |page: &OcrMatchPage| {
                                if page.image_token.get() == token
                                    && page.preview_path.borrow().as_deref()
                                        == Some(error_path.as_str())
                                {
                                    *page.preview_path.borrow_mut() = None;
                                }
                            },
                        );
                        global.set_preview_image(Image::default());
                        global.set_image_width(0);
                        global.set_image_height(0);
                        controller.toast(
                            ToastKind::Warning,
                            format!("图片预览加载失败: {error_path}"),
                        );
                    }
                }
            },
        );
    }

    /// 更新识别中状态到 Slint 全局。
    ///
    /// 形参 `loading`：是否正在识别。
    fn set_loading(&self, loading: bool) {
        let Some(controller) = self.controller.upgrade() else {
            return;
        };
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        window.global::<OcrMatchState>().set_loading(loading);
    }

    /// 同步识别结果相关全局属性：元信息、OCR 原文、二维码、识别号、供应商、字段与图片路径。
    fn sync_result_globals(&self) {
        let _perf = perf::scope("ui.sync_result_globals");
        let Some(controller) = self.controller.upgrade() else {
            return;
        };
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        let state = self.state.borrow();
        let global = window.global::<OcrMatchState>();
        global.set_meta_text(state.meta_text.clone().into());
        global.set_ocr_text(state.ocr_text.clone().into());
        global.set_qrcode_text(state.qrcode_text.clone().into());
        global.set_ocr_no(state.display_ocr_no.clone().into());
        global.set_sup_candidates(sup_items_model(&state.candidates));
        global.set_selected_sup_index(index_to_slint(state.selected_sup_index));
        global.set_sup_enabled(state.sup_enabled());
        global.set_sup_name(state.sup_name().into());
        global.set_field_rows(field_rows_model(&state.field_rows));
        global.set_fields_empty(state.fields_empty());
        global.set_current_image_path(state.image_path.clone().unwrap_or_default().into());
        global.set_can_rerecognize(
            state
                .image_path
                .as_deref()
                .is_some_and(|path| !java_is_blank(path)),
        );
        global.set_loading(false);
        // 回填代际递增：页面监听该属性并在二维码文本更新后全选，便于扫码枪连续覆盖。
        global.set_qrcode_refill_seq(global.get_qrcode_refill_seq().wrapping_add(1));
    }

    /// 同步供应商选中项、可用状态与名称（下拉切换后调用）。
    fn sync_sup_selection_globals(&self) {
        let Some(controller) = self.controller.upgrade() else {
            return;
        };
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        let state = self.state.borrow();
        let global = window.global::<OcrMatchState>();
        global.set_selected_sup_index(index_to_slint(state.selected_sup_index));
        global.set_sup_enabled(state.sup_enabled());
        global.set_sup_name(state.sup_name().into());
    }

    /// 同步字段行与空态提示。
    fn sync_field_globals(&self) {
        let Some(controller) = self.controller.upgrade() else {
            return;
        };
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        let state = self.state.borrow();
        let global = window.global::<OcrMatchState>();
        global.set_field_rows(field_rows_model(&state.field_rows));
        global.set_fields_empty(state.fields_empty());
    }

    /// 同步打印选项与当前选中下标、打印状态。
    fn sync_print_options_globals(&self) {
        let Some(controller) = self.controller.upgrade() else {
            return;
        };
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        let state = self.state.borrow();
        let global = window.global::<OcrMatchState>();
        global.set_printer_options(printer_items_model(&state.printers));
        global.set_template_options(template_items_model(&state.templates));
        global.set_selected_printer_index(index_to_slint(state.selected_printer_index));
        global.set_selected_template_index(index_to_slint(state.selected_template_index));
        drop(state);
        self.sync_print_state_globals();
    }

    /// 同步打印选中下标与按钮可用状态。
    fn sync_print_state_globals(&self) {
        let Some(controller) = self.controller.upgrade() else {
            return;
        };
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        let state = self.state.borrow();
        let global = window.global::<OcrMatchState>();
        global.set_selected_printer_index(index_to_slint(state.selected_printer_index));
        global.set_selected_template_index(index_to_slint(state.selected_template_index));
        global.set_printing(self.printing.get());
        global.set_can_print(
            !self.printing.get()
                && state.selected_printer_index.is_some()
                && state.selected_template_index.is_some(),
        );
    }

    /// 打印结束：恢复按钮可用并同步打印状态。
    fn finish_print(&self) {
        self.printing.set(false);
        self.sync_print_state_globals();
    }
}

/// 创建识别中心页面控制器。
///
/// 形参 `controller`：启动流控制器，提供上下文与窗口弱引用。
pub fn create(controller: &Rc<StartupController>) -> Rc<OcrMatchPage> {
    Rc::new(OcrMatchPage {
        controller: Rc::downgrade(controller),
        state: RefCell::new(MatchState::default()),
        initialized: Cell::new(false),
        printing: Cell::new(false),
        history_token: Cell::new(0),
        fields_token: Cell::new(0),
        options_token: Cell::new(0),
        ocr_token: Cell::new(0),
        image_token: Cell::new(0),
        preview_path: RefCell::new(None),
    })
}

/// 绑定识别中心页的全部 Slint 全局回调。
///
/// 形参 `controller`：启动流控制器。
pub fn bind(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let global = window.global::<OcrMatchState>();

    {
        let controller = Rc::clone(controller);
        global.on_select_image(move || select_image(&controller));
    }

    {
        let controller = Rc::clone(controller);
        global.on_re_recognize(move || re_recognize(&controller));
    }

    {
        let controller = Rc::clone(controller);
        global.on_submit_qrcode(move |text| submit_qrcode(&controller, &text));
    }

    {
        let controller = Rc::clone(controller);
        global.on_copy_ocr_no(move || copy_ocr_no(&controller));
    }

    {
        let controller = Rc::clone(controller);
        global.on_copy_text(move |text| copy_text(&controller, &text));
    }

    {
        let controller = Rc::clone(controller);
        global.on_toggle_ocr_collapsed(move || toggle_ocr_collapsed(&controller));
    }

    {
        let controller = Rc::clone(controller);
        global.on_field_edited(move |index, value| field_edited(&controller, index, &value));
    }

    {
        let controller = Rc::clone(controller);
        global.on_field_committed(move |index, value| field_committed(&controller, index, &value));
    }

    {
        let controller = Rc::clone(controller);
        global.on_sup_changed(move |index| sup_changed(&controller, index));
    }

    {
        let controller = Rc::clone(controller);
        global.on_printer_changed(move |index| printer_changed(&controller, index));
    }

    {
        let controller = Rc::clone(controller);
        global.on_template_changed(move |index| template_changed(&controller, index));
    }

    {
        let controller = Rc::clone(controller);
        global.on_print_requested(move || print_requested(&controller));
    }
}

/// 重置识别中心全局状态，供会话结束/切换时清理旧会话数据。
///
/// 形参 `window`：主窗口实例，用于同步 `OcrMatchState`。
pub fn reset_page_globals(window: &AppWindow) {
    let global = window.global::<OcrMatchState>();
    global.set_ocr_collapsed(true);
    global.set_loading(false);
    global.set_meta_text(META_WAITING.into());
    global.set_ocr_text("".into());
    global.set_qrcode_text("".into());
    global.set_qrcode_refill_seq(0);
    global.set_preview_image(Image::default());
    global.set_image_width(0);
    global.set_image_height(0);
    global.set_ocr_no("-".into());
    global.set_sup_candidates(empty_combo_items());
    global.set_selected_sup_index(-1);
    global.set_sup_enabled(false);
    global.set_sup_name("".into());
    global.set_field_rows(ModelRc::new(VecModel::from(
        Vec::<SlintMatchFieldRow>::new(),
    )));
    global.set_fields_empty(false);
    global.set_printer_options(empty_combo_items());
    global.set_selected_printer_index(-1);
    global.set_template_options(empty_combo_items());
    global.set_selected_template_index(-1);
    global.set_printing(false);
    global.set_can_print(false);
    global.set_can_rerecognize(false);
    global.set_current_image_path("".into());
}

/// 把字段行转换为 Slint 模型。
///
/// 形参 `rows`：字段行列表。
fn field_rows_model(rows: &[FieldRow]) -> ModelRc<SlintMatchFieldRow> {
    ModelRc::new(VecModel::from(
        rows.iter()
            .map(|row| SlintMatchFieldRow {
                field_code: row.field_code.clone().into(),
                field_name: row.label.clone().into(),
                value: row.value.clone().into(),
                placeholder: "".into(),
            })
            .collect::<Vec<_>>(),
    ))
}

/// 把供应商候选转换为下拉项模型（显示编码）。
///
/// 形参 `candidates`：供应商候选列表。
fn sup_items_model(candidates: &[OcrLabelSup]) -> ModelRc<SlintComboItem> {
    ModelRc::new(VecModel::from(
        candidates
            .iter()
            .map(|sup| SlintComboItem {
                value: sup.code.clone().into(),
                label: sup.code.clone().into(),
            })
            .collect::<Vec<_>>(),
    ))
}

/// 把打印机名称转换为下拉项模型。
///
/// 形参 `printers`：打印机名称列表。
fn printer_items_model(printers: &[String]) -> ModelRc<SlintComboItem> {
    ModelRc::new(VecModel::from(
        printers
            .iter()
            .map(|printer| SlintComboItem {
                value: printer.clone().into(),
                label: printer.clone().into(),
            })
            .collect::<Vec<_>>(),
    ))
}

/// 把打印模板实体转换为下拉项模型（显示 `名称（ENGINE_TYPE）`）。
///
/// 形参 `templates`：打印模板实体列表。
fn template_items_model(templates: &[PrinterTpl]) -> ModelRc<SlintComboItem> {
    ModelRc::new(VecModel::from(
        templates
            .iter()
            .map(|template| SlintComboItem {
                value: template.id.to_string().into(),
                label: template_label(template).into(),
            })
            .collect::<Vec<_>>(),
    ))
}

/// 构造空的下拉项模型。
fn empty_combo_items() -> ModelRc<SlintComboItem> {
    ModelRc::new(VecModel::from(Vec::<SlintComboItem>::new()))
}

/// 使模板池缓存失效，确保下一次识别加载数据库中最新的规则与模板。
///
/// 形参 `controller`：启动流控制器，提供配置服务。
fn invalidate_template_cache(controller: &StartupController) {
    if let Some(services) = controller.context.config_services.get() {
        services.tpl.invalidate_cache();
    }
}

/// 「选择图片」动作：选择文件后失效模板缓存并后台识别。
///
/// 形参 `controller`：启动流控制器。
fn select_image(controller: &Rc<StartupController>) {
    perf::mark("select_image_dialog_opened");
    let Some(path) = rfd::FileDialog::new()
        .set_title(SELECT_IMAGE_TITLE)
        .add_filter(IMAGE_FILTER_NAME, IMAGE_FILTER_EXTENSIONS)
        .add_filter(ALL_FILTER_NAME, ALL_FILTER_EXTENSIONS)
        .pick_file()
    else {
        return;
    };
    perf::mark("image_selected");
    invalidate_template_cache(controller);
    let path = path.to_string_lossy().into_owned();
    let _ = with_current_page(controller, move |page: &OcrMatchPage| {
        page.start_recognition(controller, path);
    });
}

/// 「重新识别」动作：对当前图片路径重复识别流程。
///
/// 形参 `controller`：启动流控制器。
fn re_recognize(controller: &Rc<StartupController>) {
    let image_path = with_current_page(controller, |page: &OcrMatchPage| {
        page.state.borrow().image_path.clone()
    });
    let Some(path) = image_path.flatten().filter(|path| !java_is_blank(path)) else {
        return;
    };
    invalidate_template_cache(controller);
    let _ = with_current_page(controller, move |page: &OcrMatchPage| {
        page.start_recognition(controller, path);
    });
}

/// 二维码回车提交：反转义显示文本，有 OCR 原文时后台匹配，否则登记一次性待用码。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `display`：二维码输入框显示文本。
fn submit_qrcode(controller: &Rc<StartupController>, display: &str) {
    if java_is_blank(display) {
        return;
    }
    let content = unescape_control_from_display(Some(display));
    let snapshot = with_current_page(controller, |page: &OcrMatchPage| {
        let state = page.state.borrow();
        (state.ocr_text.clone(), state.image_path.clone())
    });
    let Some((ocr_text, image_path)) = snapshot else {
        return;
    };
    let Some(services) = controller.context.ocr_services.get() else {
        return;
    };
    let pipeline = Arc::clone(&services.pipeline);
    if java_is_blank(&ocr_text) {
        // 先扫码后识别：登记一次性待用码，下一次图片识别自动使用。
        pipeline.register_pending_scanned_qrcode(Some(&content));
        return;
    }
    let token = next_request_token();
    let _ = with_current_page(controller, |page: &OcrMatchPage| page.ocr_token.set(token));
    controller.spawn_task(
        move || -> Result<OcrResult, AppError> {
            Ok(pipeline.recognize_qrcode_blocking(content, Some(ocr_text), image_path))
        },
        move |controller, result| {
            let current = with_cached_page(controller, PageId::OcrMatch, |page: &OcrMatchPage| {
                page.ocr_token.get() == token
            });
            if current != Some(true) {
                return;
            }
            match result {
                // 命中且有字段值时管线发布事件统一刷新；失败结果在此兜底提示并应用一次。
                Ok(result) if result.is_failed() => {
                    let _ =
                        with_cached_page(controller, PageId::OcrMatch, |page: &OcrMatchPage| {
                            page.set_loading(false);
                            page.apply_result_once(&result, "二维码匹配失败");
                        });
                }
                Ok(_) => {}
                Err(error) => {
                    let _ =
                        with_cached_page(controller, PageId::OcrMatch, |page: &OcrMatchPage| {
                            page.set_loading(false);
                        });
                    controller.toast(ToastKind::Error, format!("二维码匹配失败: {error}"));
                }
            }
        },
    );
}

/// 复制识别号展示文本到剪贴板。
///
/// 形参 `controller`：启动流控制器。
fn copy_ocr_no(controller: &Rc<StartupController>) {
    let text = with_current_page(controller, |page: &OcrMatchPage| {
        page.state.borrow().display_ocr_no().to_owned()
    });
    if let Some(text) = text {
        copy_text(controller, &text);
    }
}

/// 复制文本到系统剪贴板；空白文本忽略，失败仅记录告警。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `text`：待复制文本。
fn copy_text(controller: &StartupController, text: &str) {
    if java_is_blank(text) {
        return;
    }
    match arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(text.to_owned())) {
        Ok(()) => controller.toast(ToastKind::Success, format!("已复制: {text}")),
        Err(error) => warn!("复制到剪贴板失败: {error}"),
    }
}

/// 切换「识别内容」折叠状态。
///
/// 形参 `controller`：启动流控制器。
fn toggle_ocr_collapsed(controller: &StartupController) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let global = window.global::<OcrMatchState>();
    global.set_ocr_collapsed(!global.get_ocr_collapsed());
}

/// 字段输入变化：仅更新内存值，避免输入过程中重建模型行导致焦点跳动。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `index`：字段行下标；
/// 形参 `value`：新的输入值。
fn field_edited(controller: &Rc<StartupController>, index: i32, value: &str) {
    let _ = with_current_page(controller, |page: &OcrMatchPage| {
        page.state.borrow_mut().set_field_value(index, value);
    });
}

/// 字段输入失焦提交：更新内存值并写回模型行，保证切换页面后重新渲染仍保留手工修改。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `index`：字段行下标；
/// 形参 `value`：最终输入值。
fn field_committed(controller: &Rc<StartupController>, index: i32, value: &str) {
    let updated = with_current_page(controller, |page: &OcrMatchPage| {
        page.state.borrow_mut().set_field_value(index, value)
    });
    if updated != Some(true) {
        return;
    }
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let global = window.global::<OcrMatchState>();
    let Ok(row_index) = usize::try_from(index) else {
        return;
    };
    let model = global.get_field_rows();
    if let Some(vec_model) = model
        .as_any()
        .downcast_ref::<VecModel<SlintMatchFieldRow>>()
        && let Some(mut row) = vec_model.row_data(row_index)
    {
        if row.value.as_str() != value {
            row.value = value.into();
            vec_model.set_row_data(row_index, row);
        }
        return;
    }
    let _ = with_current_page(controller, |page: &OcrMatchPage| {
        page.sync_field_globals();
    });
}

/// 供应商下拉切换：更新选中下标与名称展示。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `index`：供应商下拉下标。
fn sup_changed(controller: &Rc<StartupController>, index: i32) {
    let updated = with_current_page(controller, |page: &OcrMatchPage| {
        page.state.borrow_mut().select_sup(index);
        true
    });
    if updated == Some(true) {
        let _ = with_current_page(controller, |page: &OcrMatchPage| {
            page.sync_sup_selection_globals();
        });
    }
}

/// 打印机下拉切换：更新选中下标与打印按钮状态。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `index`：打印机下拉下标。
fn printer_changed(controller: &Rc<StartupController>, index: i32) {
    let updated = with_current_page(controller, |page: &OcrMatchPage| {
        page.state.borrow_mut().select_printer(index);
        true
    });
    if updated == Some(true) {
        let _ = with_current_page(controller, |page: &OcrMatchPage| {
            page.sync_print_state_globals();
        });
    }
}

/// 打印模板下拉切换：更新选中下标与打印按钮状态。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `index`：打印模板下拉下标。
fn template_changed(controller: &Rc<StartupController>, index: i32) {
    let updated = with_current_page(controller, |page: &OcrMatchPage| {
        page.state.borrow_mut().select_template(index);
        true
    });
    if updated == Some(true) {
        let _ = with_current_page(controller, |page: &OcrMatchPage| {
            page.sync_print_state_globals();
        });
    }
}

/// 打印请求：在界面线程收集输入并校验，后台组装打印数据、反查物料编码并调用打印端口。
///
/// 形参 `controller`：启动流控制器。
fn print_requested(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let display_qrcode = window
        .global::<OcrMatchState>()
        .get_qrcode_text()
        .to_string();
    // 打印服务在登录前随 OCR 服务一起装配；尚未装配时保留「打印模块尚未接入」占位语义。
    let port: Arc<dyn PrintPort> = match controller.context.print_services.get() {
        Some(print) => Arc::new(RealPrintPort::new(
            Arc::clone(&print.dispatcher),
            print.runtime.clone(),
        )),
        None => Arc::new(UnavailablePrintPort),
    };
    let snapshot = with_current_page(controller, |page: &OcrMatchPage| {
        if page.printing.get() {
            return None;
        }
        let state = page.state.borrow();
        Some(PrintSnapshot {
            printer: state.selected_printer().map(str::to_owned),
            template: state.selected_template().cloned(),
            fields: state.field_values(),
            sup_code: state.sup_code(),
            sup_name: state.sup_name(),
            ocr_no: state.ocr_no.clone(),
            sup_codes: state.sup_codes_for_lookup(),
            port: Arc::clone(&port),
        })
    });
    let Some(Some(snapshot)) = snapshot else {
        return;
    };
    let request = match validate_print_inputs(
        snapshot.printer.as_deref(),
        snapshot.template.as_ref(),
        &snapshot.fields,
    ) {
        Ok(request) => request,
        Err(message) => {
            controller.toast(ToastKind::Error, message);
            return;
        }
    };
    let printer = request.printer;
    let template = request.template;
    let Some(services) = controller.context.ocr_services.get() else {
        controller.toast(ToastKind::Error, "打印失败: OCR 服务尚未就绪".to_owned());
        return;
    };
    let started = with_current_page(controller, |page: &OcrMatchPage| {
        !page.printing.replace(true)
    });
    if started != Some(true) {
        return;
    }
    let _ = with_current_page(controller, |page: &OcrMatchPage| {
        page.sync_print_state_globals();
    });
    let logs = Arc::clone(&services.logs);
    let mtrl = controller
        .context
        .config_services
        .get()
        .map(|services| Arc::clone(&services.sup_mtrl));
    let qrcode = unescape_control_from_display(Some(&display_qrcode));
    let fields = snapshot.fields;
    let sup_codes = snapshot.sup_codes;
    let sup_code = snapshot.sup_code;
    let sup_name = snapshot.sup_name;
    let ocr_no = snapshot.ocr_no;
    let port = snapshot.port;
    controller.spawn_task(
        move || -> Result<String, AppError> {
            let lookup = move |sup_mtrl_code: &str| -> Result<Option<String>, AppError> {
                if sup_codes.is_empty() {
                    return Ok(None);
                }
                let Some(service) = mtrl.as_ref() else {
                    return Ok(None);
                };
                let matches =
                    service.find_mtrl_by_sup_codes_and_sup_mtrl_code(&sup_codes, sup_mtrl_code)?;
                // 对齐源行为：只取首条命中，首条物料编码空白时保持空串。
                Ok(first_mtrl_code(matches))
            };
            let data = build_print_data(
                ocr_no.as_deref(),
                &fields,
                &sup_code,
                &sup_name,
                &qrcode,
                lookup,
            );
            let result = port.print(&template, &printer, vec![data], ocr_no.as_deref())?;
            // 打印成功后回写识别日志打印时间，形成识别→打印闭环。
            if let Some(no) = ocr_no.as_deref().filter(|value| !java_is_blank(value))
                && let Err(error) = logs.mark_printed(no)
            {
                warn!("回写识别日志打印时间失败: {error}");
            }
            Ok(result)
        },
        move |controller, result| {
            let _ = with_cached_page(controller, PageId::OcrMatch, |page: &OcrMatchPage| {
                page.finish_print();
            });
            match result {
                Ok(message) => controller.toast(ToastKind::Success, message),
                Err(error) => controller.toast(ToastKind::Error, format!("打印失败: {error}")),
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use std::cell::Cell as StdCell;
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ol_core::error::AppError;
    use ol_core::model::ocr::{FieldExtraction, OcrResult};
    use ol_core::model::{
        OcrLabelField, OcrLabelSup, OcrLabelSupMtrl, OcrLabelTpl, PrinterTpl, PrtToolType,
    };

    use super::{
        HISTORY_META_PREFIX, META_WAITING, MatchState, NO_TARGET_FIELDS, PRINT_NO_FIELD_DATA,
        PRINT_SELECT_PRINTER, PRINT_SELECT_TEMPLATE, PRINT_TEMPLATE_CONTENT_EMPTY,
        PRINT_TEMPLATE_FILE_MISSING, PRINT_TEMPLATE_NO_ENGINE, PrintPort, PrintRequestData,
        UnavailablePrintPort, all_qrcode_contents, build_meta_text, build_print_data,
        build_qrcode_display_text, decode_preview_pixels, field_display_value, field_label_text,
        first_mtrl_code, template_label, unescape_control_from_display, validate_print_inputs,
    };

    /// 构造启用的目标字段。
    ///
    /// 形参 `code`：字段编码；
    /// 形参 `name`：字段名称。
    fn field(code: &str, name: &str) -> OcrLabelField {
        OcrLabelField {
            id: 0,
            field_code: code.to_owned(),
            field_name: name.to_owned(),
            enabled: true,
            remark: None,
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        }
    }

    /// 构造供应商实体。
    ///
    /// 形参 `code`：供应商编码；
    /// 形参 `name`：供应商名称。
    fn sup(code: &str, name: &str) -> OcrLabelSup {
        OcrLabelSup {
            id: 0,
            code: code.to_owned(),
            name: name.to_owned(),
            enabled: true,
            remark: None,
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        }
    }

    /// 构造标签模板实体。
    fn template() -> OcrLabelTpl {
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
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
            rules: Vec::new(),
            sups: Vec::new(),
        }
    }

    /// 构造未命中模板的基础识别结果。
    ///
    /// 形参 `ocr_no`：识别号。
    fn unmatched_result(ocr_no: &str) -> OcrResult {
        OcrResult {
            ocr_no: ocr_no.to_owned(),
            image_path: Some("C:/images/a.png".to_owned()),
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

    /// 构造字段提取明细。
    ///
    /// 形参 `target`：目标字段编码；
    /// 形参 `ocr_value`：文字轨值；
    /// 形参 `qrcode_value`：二维码轨值。
    fn extraction(target: &str, ocr_value: &str, qrcode_value: &str) -> FieldExtraction {
        FieldExtraction {
            target_field: target.to_owned(),
            ocr_value: Some(ocr_value.to_owned()),
            qrcode_value: qrcode_value.to_owned(),
        }
    }

    /// 构造打印模板实体。
    ///
    /// 形参 `id`：模板主键；
    /// 形参 `name`：模板名称；
    /// 形参 `engine`：引擎类型，`None` 表示库中枚举名非法；
    /// 形参 `content`：模板内容（OPTI_LABEL 为 JSON，其他引擎为模板文件路径）。
    fn printer_tpl(
        id: i64,
        name: &str,
        engine: Option<PrtToolType>,
        content: Option<&str>,
    ) -> PrinterTpl {
        PrinterTpl {
            id,
            name: name.to_owned(),
            engine_type: engine,
            paper_width: None,
            paper_height: None,
            template_content: content.map(str::to_owned),
            remark: None,
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        }
    }

    /// 创建本测试独占的临时目录（打印模板文件校验用）。
    fn temp_dir() -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ol-app-ocr-match-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn should_downscale_preview_to_max_edge_and_preserve_aspect() {
        let dir = temp_dir();
        let big = dir.join("big.png");
        image::RgbImage::from_pixel(3000, 1500, image::Rgb([10, 20, 30]))
            .save(&big)
            .unwrap();
        let pixels = decode_preview_pixels(&big).expect("解码大图预览");
        assert_eq!((pixels.width, pixels.height), (2048, 1024));
        assert_eq!(pixels.rgba.len(), 2048 * 1024 * 4);

        // 未超过上限的图片保持原始尺寸，不额外缩放。
        let small = dir.join("small.png");
        image::RgbImage::from_pixel(640, 480, image::Rgb([1, 2, 3]))
            .save(&small)
            .unwrap();
        let pixels = decode_preview_pixels(&small).expect("解码小图预览");
        assert_eq!((pixels.width, pixels.height), (640, 480));

        fs::remove_dir_all(&dir).ok();
    }

    /// 构造打印字段键值列表。
    ///
    /// 形参 `items`：字段键值对。
    fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
        items
            .iter()
            .map(|(code, value)| ((*code).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn should_build_meta_text_for_matched_unmatched_failed() {
        let mut matched = unmatched_result("OCR-1");
        matched.ocr_text = Some("A😀B".to_owned());
        matched.template = Some(template());
        matched.score = 2.0;
        assert_eq!(
            build_meta_text(&matched),
            "命中模板: 模板A (TPL-001)\n匹配分数: 2.00\nOCR 字符数: 4"
        );

        let unmatched = unmatched_result("OCR-2");
        assert_eq!(
            build_meta_text(&unmatched),
            "未识别到任何模板\nOCR 字符数: 3"
        );

        let failed = OcrResult::failed(
            "OCR-3",
            Some("C:/images/b.png".to_owned()),
            None,
            "引擎故障",
        );
        assert_eq!(
            build_meta_text(&failed),
            "识别失败: 引擎故障\nOCR 字符数: 0"
        );
    }

    #[test]
    fn should_render_fields_in_enabled_order_and_append_unknown() {
        let mut state = MatchState::default();
        // 故意乱序传入启用字段：渲染时必须按编码升序。
        state.set_fields(
            vec![field("b", "乙"), field("a", "甲")],
            vec![field("b", "乙"), field("a", "甲"), field("z", "禁用字段")],
        );
        assert!(!state.fields_empty());
        assert_eq!(state.field_rows.len(), 2);
        assert_eq!(state.field_rows[0].field_code, "a");
        assert_eq!(state.field_rows[0].label, "a（甲）");
        assert_eq!(state.field_rows[0].value, "");

        let mut result = unmatched_result("OCR-1");
        result.template = Some(template());
        result.field_extractions = vec![
            extraction("a", "V1", ""),
            // 同一目标字段重复：只取首条。
            extraction("a", "DUP", ""),
            extraction("b", "X", "Q\u{1C}R"),
            extraction("z", "Z", ""),
            extraction("y", "Y", ""),
        ];
        assert!(state.apply_live_result(&result));
        let rows: Vec<(&str, &str, &str)> = state
            .field_rows
            .iter()
            .map(|row| {
                (
                    row.field_code.as_str(),
                    row.label.as_str(),
                    row.value.as_str(),
                )
            })
            .collect();
        assert_eq!(
            rows,
            vec![
                ("a", "a（甲）", "V1"),
                ("b", "b（乙）", "Q\\x{1C}R"),
                ("z", "z（禁用字段）", "Z"),
                ("y", "y", "Y"),
            ]
        );

        // 字段字典晚到：已渲染结果时不增删/重排行，仅按新名称更新标签并保留手工值。
        state.field_rows[0].value = "EDIT".to_owned();
        state.set_fields(
            vec![field("a", "甲新"), field("b", "乙"), field("c", "丙")],
            vec![field("a", "甲新"), field("b", "乙"), field("c", "丙")],
        );
        let rows: Vec<(&str, &str, &str)> = state
            .field_rows
            .iter()
            .map(|row| {
                (
                    row.field_code.as_str(),
                    row.label.as_str(),
                    row.value.as_str(),
                )
            })
            .collect();
        assert_eq!(
            rows,
            vec![
                ("a", "a（甲新）", "EDIT"),
                ("b", "b（乙）", "Q\\x{1C}R"),
                ("z", "z", "Z"),
                ("y", "y", "Y"),
            ]
        );

        // 无字典、无提取值：字段区为空并显示提示。
        let mut empty = MatchState::default();
        empty.set_fields(Vec::new(), Vec::new());
        empty.render_fields(&[]);
        assert!(empty.fields_empty());
        assert_eq!(NO_TARGET_FIELDS, "无目标字段");
    }

    #[test]
    fn should_build_qrcode_display_and_submit_unescape() {
        // 选定二维码优先，并转义 GS1 分隔符。
        let mut selected = unmatched_result("OCR-1");
        selected.selected_qrcode = Some("10\u{1C}ABC".to_owned());
        assert_eq!(build_qrcode_display_text(&selected), "10\\x{1C}ABC");

        // 未选定时解析全部码内容，以 "; " 拼接并转义不可见字符；空白内容跳过。
        let mut fallback = unmatched_result("OCR-2");
        fallback.qrcode_result = Some(
            "[{\"type\":\"QR_CODE\",\"content\":\"A\\u001dB\"},\
             {\"type\":\"QR_CODE\",\"content\":\"  \"},\
             {\"type\":\"QR_CODE\",\"content\":\"C\\u200BD\"}]"
                .to_owned(),
        );
        assert_eq!(
            build_qrcode_display_text(&fallback),
            "A\\x{1D}B; C\\x{200B}D"
        );
        assert_eq!(
            all_qrcode_contents(fallback.qrcode_result.as_deref()).as_deref(),
            Some("A\u{1D}B; C\u{200B}D")
        );

        // 无码/空数组/损坏 JSON 返回空串。
        let empty = unmatched_result("OCR-3");
        assert_eq!(build_qrcode_display_text(&empty), "");
        let mut empty_array = unmatched_result("OCR-4");
        empty_array.qrcode_result = Some("[]".to_owned());
        assert_eq!(build_qrcode_display_text(&empty_array), "");
        let mut broken = unmatched_result("OCR-5");
        broken.qrcode_result = Some("{{bad".to_owned());
        assert_eq!(build_qrcode_display_text(&broken), "");

        // 提交前反转义两位十六进制；四位形态与非法形态原样保留。
        assert_eq!(
            unescape_control_from_display(Some("ab\\x{1C}cd")),
            "ab\u{1C}cd"
        );
        assert_eq!(
            unescape_control_from_display(Some("\\x{200B}")),
            "\\x{200B}"
        );
        assert_eq!(unescape_control_from_display(None), "");
    }

    #[test]
    fn should_compose_field_display_value_and_label() {
        let priority = extraction("lotno", "OCRVAL", "Q\u{1C}R");
        assert_eq!(field_display_value(&priority), "Q\\x{1C}R");

        let fallback = extraction("lotno", "V\u{200B}1", "");
        assert_eq!(field_display_value(&fallback), "V\\x{200B}1");

        let plain = extraction("qty", "12", "");
        assert_eq!(field_display_value(&plain), "12");

        let empty = FieldExtraction {
            target_field: "qty".to_owned(),
            ocr_value: None,
            qrcode_value: String::new(),
        };
        assert_eq!(field_display_value(&empty), "");

        assert_eq!(field_label_text("lotno", Some("批号")), "lotno（批号）");
        assert_eq!(field_label_text("lotno", Some(" 批号 ")), "lotno（批号）");
        assert_eq!(field_label_text("lotno", None), "lotno");
        assert_eq!(field_label_text("lotno", Some("   ")), "lotno");
    }

    #[test]
    fn should_build_print_data_with_aliases_and_defaults() {
        let fields = pairs(&[
            ("lotno", "LOT-1"),
            ("qty", "10"),
            ("sup_mtrl_code", "SMT-1"),
        ]);
        let lookup_arg = StdCell::new(String::new());
        let data = build_print_data(Some("OCR-1"), &fields, "S1", "供应A", "QR-1", |code| {
            lookup_arg.set(code.to_owned());
            Ok(Some("MC-1".to_owned()))
        });
        assert_eq!(lookup_arg.take(), "SMT-1");
        assert_eq!(data.get("ocr_no").map(String::as_str), Some("OCR-1"));
        assert_eq!(data.get("sup_code").map(String::as_str), Some("S1"));
        assert_eq!(data.get("sup_name").map(String::as_str), Some("供应A"));
        assert_eq!(data.get("qrcode").map(String::as_str), Some("QR-1"));
        assert_eq!(data.get("lotno").map(String::as_str), Some("LOT-1"));
        assert_eq!(data.get("qty").map(String::as_str), Some("10"));
        assert_eq!(data.get("lpn_qty").map(String::as_str), Some("10"));
        assert_eq!(
            data.get("rebo_old_mtrl_code").map(String::as_str),
            Some("SMT-1")
        );
        assert_eq!(data.get("lpn").map(String::as_str), Some(""));
        assert_eq!(data.get("mtrl_name").map(String::as_str), Some(""));
        assert_eq!(data.get("mtrl_code").map(String::as_str), Some("MC-1"));

        // 操作员已填写同名别名与物料编码：保留原值且不触发反查。
        let fields = pairs(&[
            ("lpn_qty", "L"),
            ("rebo_old_mtrl_code", "R"),
            ("mtrl_code", "M"),
            ("qty", "10"),
            ("sup_mtrl_code", "SMT-1"),
        ]);
        let called = StdCell::new(false);
        let data = build_print_data(None, &fields, "", "", "", |_| {
            called.set(true);
            Ok(Some("MC".to_owned()))
        });
        assert!(!called.get());
        assert_eq!(data.get("lpn_qty").map(String::as_str), Some("L"));
        assert_eq!(
            data.get("rebo_old_mtrl_code").map(String::as_str),
            Some("R")
        );
        assert_eq!(data.get("mtrl_code").map(String::as_str), Some("M"));
        assert_eq!(data.get("ocr_no").map(String::as_str), Some(""));

        // 无来源字段：别名与缺省键均补空串。
        let data = build_print_data(None, &[], "", "", "", |_| Ok(None));
        for key in [
            "lpn_qty",
            "rebo_old_mtrl_code",
            "lpn",
            "mtrl_name",
            "mtrl_code",
        ] {
            assert_eq!(data.get(key).map(String::as_str), Some(""));
        }

        // 反查异常或返回空白：保持空串，不阻断组装。
        let fields = pairs(&[("sup_mtrl_code", "SMT-1")]);
        let data = build_print_data(None, &fields, "", "", "", |_| {
            Err(AppError::internal("db down"))
        });
        assert_eq!(data.get("mtrl_code").map(String::as_str), Some(""));
        let data = build_print_data(None, &fields, "", "", "", |_| Ok(Some("  ".to_owned())));
        assert_eq!(data.get("mtrl_code").map(String::as_str), Some(""));
    }

    #[test]
    fn should_validate_print_inputs_like_source() {
        let fields = pairs(&[("lotno", "LOT")]);
        let optilabel = printer_tpl(1, "模板A", Some(PrtToolType::OptiLabel), Some("{\"a\":1}"));
        let dir = temp_dir();
        let existing_file = dir.join("template.zpl");
        fs::write(&existing_file, "^XA^XZ").unwrap();
        let zpl_file = printer_tpl(
            2,
            "斑马模板",
            Some(PrtToolType::Zpl),
            Some(&existing_file.display().to_string()),
        );

        // 校验顺序：打印机 → 模板 → 引擎 → 内容 → 文件存在 → 字段值。
        assert_eq!(
            validate_print_inputs(None, Some(&optilabel), &fields),
            Err(PRINT_SELECT_PRINTER.to_owned())
        );
        assert_eq!(
            validate_print_inputs(Some("  "), Some(&optilabel), &fields),
            Err(PRINT_SELECT_PRINTER.to_owned())
        );
        assert_eq!(
            validate_print_inputs(Some("Zebra"), None, &fields),
            Err(PRINT_SELECT_TEMPLATE.to_owned())
        );

        // 引擎缺失优先于内容检查。
        let no_engine = printer_tpl(3, "坏模板", None, None);
        assert_eq!(
            validate_print_inputs(Some("Zebra"), Some(&no_engine), &fields),
            Err(PRINT_TEMPLATE_NO_ENGINE.to_owned())
        );

        // 内容为空（Java 空白，含全角空格）优先于文件检查。
        for content in [None, Some("   "), Some("\u{3000}")] {
            let empty = printer_tpl(4, "空模板", Some(PrtToolType::Zpl), content);
            assert_eq!(
                validate_print_inputs(Some("Zebra"), Some(&empty), &fields),
                Err(PRINT_TEMPLATE_CONTENT_EMPTY.to_owned())
            );
        }

        // 文件类引擎：路径不存在、目录或非法路径均按文件不存在处理。
        let missing = printer_tpl(
            5,
            "缺失模板",
            Some(PrtToolType::Zpl),
            Some("C:/no-such-template.zpl"),
        );
        assert_eq!(
            validate_print_inputs(Some("Zebra"), Some(&missing), &fields),
            Err(PRINT_TEMPLATE_FILE_MISSING.to_owned())
        );
        let directory = printer_tpl(
            6,
            "目录模板",
            Some(PrtToolType::Zpl),
            Some(&dir.display().to_string()),
        );
        assert_eq!(
            validate_print_inputs(Some("Zebra"), Some(&directory), &fields),
            Err(PRINT_TEMPLATE_FILE_MISSING.to_owned())
        );

        // 字段值检查在文件检查之后：文件缺失时优先报文件错误。
        assert_eq!(
            validate_print_inputs(Some("Zebra"), Some(&missing), &pairs(&[])),
            Err(PRINT_TEMPLATE_FILE_MISSING.to_owned())
        );

        // 文件存在但字段全空白：报字段数据缺失。
        let blank = pairs(&[("a", "  "), ("b", "\u{3000}")]);
        assert_eq!(
            validate_print_inputs(Some("Zebra"), Some(&zpl_file), &blank),
            Err(PRINT_NO_FIELD_DATA.to_owned())
        );
        assert_eq!(
            validate_print_inputs(Some("Zebra"), Some(&zpl_file), &pairs(&[])),
            Err(PRINT_NO_FIELD_DATA.to_owned())
        );

        // 全部通过：返回打印机与完整模板实体。
        assert_eq!(
            validate_print_inputs(Some("Zebra"), Some(&zpl_file), &fields),
            Ok(PrintRequestData {
                printer: "Zebra".to_owned(),
                template: zpl_file.clone(),
            })
        );
        // OPTI_LABEL 的 JSON 内容不做文件存在性校验。
        assert_eq!(
            validate_print_inputs(Some("Zebra"), Some(&optilabel), &fields),
            Ok(PrintRequestData {
                printer: "Zebra".to_owned(),
                template: optilabel.clone(),
            })
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn should_display_template_name_with_engine_suffix() {
        assert_eq!(
            template_label(&printer_tpl(
                1,
                "斑马模板",
                Some(PrtToolType::Zpl),
                Some("C:/a.zpl")
            )),
            "斑马模板（ZPL）"
        );
        assert_eq!(
            template_label(&printer_tpl(
                2,
                "自研模板",
                Some(PrtToolType::OptiLabel),
                Some("{}")
            )),
            "自研模板（OPTI_LABEL）"
        );
        // 引擎类型非法：只显示名称，由打印校验提示到打印模板页修正。
        assert_eq!(
            template_label(&printer_tpl(3, "坏模板", None, Some("{}"))),
            "坏模板"
        );
    }

    #[test]
    fn should_use_first_mtrl_match_only() {
        /// 构造供应商物料反查结果。
        ///
        /// 形参 `mtrl_code`：本系统物料编码。
        fn mtrl(mtrl_code: &str) -> OcrLabelSupMtrl {
            OcrLabelSupMtrl {
                id: 0,
                sup_id: 0,
                sup_code: "S1".to_owned(),
                sup_name: "供应A".to_owned(),
                sup_mtrl_code: "SMT-1".to_owned(),
                mtrl_code: mtrl_code.to_owned(),
                remark: None,
                created_by: String::new(),
                created_at: String::new(),
                updated_by: String::new(),
                updated_at: String::new(),
            }
        }

        // 首条非空：取首条。
        assert_eq!(
            first_mtrl_code(vec![mtrl("MC-1"), mtrl("MC-2")]),
            Some("MC-1".to_owned())
        );
        // 首条空白：不回退后续行（对齐源 matches.get(0)）。
        assert_eq!(first_mtrl_code(vec![mtrl("  "), mtrl("MC-2")]), None);
        assert_eq!(first_mtrl_code(Vec::new()), None);
    }

    #[test]
    fn should_restore_history_message_and_switch_to_live_result() {
        let mut state = MatchState::default();
        state.set_fields(vec![field("a", "甲")], vec![field("a", "甲")]);

        let mut history = unmatched_result("OCR-H");
        history.ocr_text = Some("A😀".to_owned());
        history.selected_sup = Some(sup("S1", "供应A"));
        history.field_extractions = vec![extraction("a", "H", "")];
        state.apply_history(&history);
        assert_eq!(state.meta_text, format!("{HISTORY_META_PREFIX}3"));
        assert!(!state.has_result());
        assert!(!state.sup_enabled());
        assert!(state.candidates.is_empty());
        assert_eq!(state.sup_name(), "供应A");
        assert_eq!(state.field_rows.len(), 1);
        assert_eq!(state.field_rows[0].value, "H");
        assert_eq!(state.display_ocr_no(), "OCR-H");
        assert_eq!(state.ocr_no.as_deref(), Some("OCR-H"));

        // 晚到的实时结果覆盖历史展示，供应商候选 ≥2 时启用下拉。
        let mut live = unmatched_result("OCR-L");
        live.template = Some(template());
        live.ocr_text = Some("LIVE".to_owned());
        live.candidate_sups = vec![sup("S1", "供应A"), sup("S2", "供应B")];
        live.selected_sup = Some(sup("S1", "供应A"));
        live.field_extractions = vec![extraction("a", "L", "")];
        assert!(state.apply_live_result(&live));
        assert!(state.has_result());
        assert!(!state.meta_text.contains("历史"));
        assert!(state.sup_enabled());
        assert_eq!(state.selected_sup_index, Some(0));
        assert_eq!(state.sup_name(), "供应A");
        assert_eq!(state.sup_code(), "S1");
        assert_eq!(state.field_rows[0].value, "L");
        assert_eq!(state.display_ocr_no(), "OCR-L");

        // 同一识别号重复投递（事件与兜底）：只应用一次。
        assert!(!state.apply_live_result(&live));

        // 失败结果清空供应商、二维码与字段值，但保留识别号展示。
        let failed = OcrResult::failed(
            "OCR-F",
            Some("C:/images/f.png".to_owned()),
            Some("TXT".to_owned()),
            "引擎故障",
        );
        assert!(state.apply_live_result(&failed));
        assert!(state.candidates.is_empty());
        assert_eq!(state.selected_sup_index, None);
        assert_eq!(state.qrcode_text, "");
        assert_eq!(state.ocr_no, None);
        assert_eq!(state.display_ocr_no(), "OCR-F");
        assert_eq!(state.field_rows.len(), 1);
        assert_eq!(state.field_rows[0].value, "");
        assert!(state.meta_text.starts_with("识别失败: 引擎故障"));

        // 历史恢复后实时结果即使识别号相同也可应用（历史不参与去重）。
        let mut restored = MatchState::default();
        restored.apply_history(&history);
        assert!(restored.apply_live_result(&history));
        assert!(restored.has_result());
    }

    #[test]
    fn should_collect_supplier_codes_for_mtrl_lookup() {
        let mut state = MatchState {
            candidates: vec![sup("S1", "供应A"), sup("", "空编码"), sup("S2", "供应B")],
            ..MatchState::default()
        };
        assert_eq!(
            state.sup_codes_for_lookup(),
            BTreeSet::from(["S1".to_owned(), "S2".to_owned()])
        );

        state.selected_sup_index = Some(2);
        assert_eq!(
            state.sup_codes_for_lookup(),
            BTreeSet::from(["S2".to_owned()])
        );

        // 历史恢复无候选：反查范围为空。
        state.history_mode = true;
        state.candidates.clear();
        state.selected_sup_index = None;
        assert!(state.sup_codes_for_lookup().is_empty());
    }

    #[test]
    fn should_preserve_print_options_selection_by_name_and_id() {
        let mut state = MatchState::default();
        state.set_print_options(
            vec!["Zebra-1".to_owned(), "PDF".to_owned()],
            vec![
                printer_tpl(1, "斑马模板", Some(PrtToolType::Zpl), Some("C:/a.zpl")),
                printer_tpl(2, "自研模板", Some(PrtToolType::OptiLabel), Some("{}")),
            ],
        );
        state.select_printer(1);
        state.select_template(1);
        assert_eq!(state.selected_printer(), Some("PDF"));
        assert_eq!(
            state.selected_template().map(|template| template.id),
            Some(2)
        );

        // 列表刷新后按名称/主键回找原选中项。
        state.set_print_options(
            vec!["PDF".to_owned(), "Zebra-2".to_owned()],
            vec![
                printer_tpl(1, "斑马模板", Some(PrtToolType::Zpl), Some("C:/a.zpl")),
                printer_tpl(2, "自研模板", Some(PrtToolType::OptiLabel), Some("{}")),
            ],
        );
        assert_eq!(state.selected_printer_index, Some(0));
        assert_eq!(state.selected_template_index, Some(1));
        assert_eq!(state.selected_printer(), Some("PDF"));

        // 原选中项消失：清空选中，打印按钮保持禁用。
        state.set_print_options(
            vec!["Zebra-2".to_owned()],
            vec![printer_tpl(
                3,
                "新模板",
                Some(PrtToolType::Tspl),
                Some("C:/b.tspl"),
            )],
        );
        assert_eq!(state.selected_printer_index, None);
        assert_eq!(state.selected_template_index, None);
    }

    #[test]
    fn should_expose_unavailable_print_port_error() {
        let error = UnavailablePrintPort
            .print(
                &printer_tpl(1, "模板A", Some(PrtToolType::Zpl), Some("C:/a.zpl")),
                "Zebra",
                Vec::new(),
                Some("OCR-1"),
            )
            .unwrap_err();
        assert_eq!(error.to_string(), "打印模块尚未接入");
        assert_eq!(META_WAITING, "等待识别");
    }

    #[test]
    fn should_wire_qrcode_select_all_for_focus_submit_and_refill() {
        let source = include_str!("../../ui/pages/ocr_match.slint");
        // TextArea.select-all() 由 Task 3 提供；页面在入框（获得焦点后）、提交与回填后全选。
        assert!(
            source.contains("focus-changed(focused)"),
            "二维码输入应在入框后全选"
        );
        assert!(
            source.contains("qrcode-refill-mirror: OcrMatchState.qrcode-refill-seq"),
            "识别回填代际应镜像到页面属性"
        );
        assert!(
            source.contains("changed qrcode-refill-mirror"),
            "识别回填应触发二维码全选"
        );
        let calls = source.matches("qr-area.select-all()").count();
        assert!(
            calls >= 3,
            "二维码输入应在入框、提交与回填后各全选一次，实际 {calls} 处"
        );
    }
}
