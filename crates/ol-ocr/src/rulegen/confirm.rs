//! 确认合并收集器：把工作台字段来源聚合为只读确认计划（不落库）。
//!
//! 核心逻辑：按目标字段聚合文字轨/码轨来源，`ocrExpression`/`qrcodeExpression` 为
//! 该字段全部段提取引用按段序拼接（全部指向同一主规则），替换规则为字段级配置——
//! 按文字轨段在前、码轨段在后的顺序收集非空规则行并去重；同时产出与存量同字段的
//! 「将覆盖」信息、双主规则回填 diff（`new_value=None` 表示清除意图）、主规则非法/
//! 全码歧义警示。`apply_to` 按源详情页字段级覆盖语义产出应用视图：非空表达式覆盖、
//! 新字段新增、未生成字段与备注保留，只改内存视图不改持久化。
//! 设计意图：收集层只消费段值对象与规则基准，不依赖数据库实体；正则合法性经
//! `javacompat::regex` 的 PCRE2 Java 兼容编译校验，引用越界校验由后续合成/确认层
//! 复用同一正则工具完成。

use ol_core::javacompat::regex::JavaRegex;
use ol_core::javacompat::str::{java_is_blank, java_trim, split_java_lines};

use super::model::WorkbenchModel;
use super::segment::SegmentEntry;

/// 单字段的一个来源。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldSource {
    /// 该来源主规则（文字轨主规则或码轨主规则；可能含其他字段捕获组）。
    pub regex: String,
    /// 该来源中本字段的段（按段序）。
    pub segments: Vec<SegmentEntry>,
    /// 是否码来源。
    pub is_qr: bool,
    /// 来源标注（如 `识别文本`/`二维码`）。
    pub label: String,
}

/// 按目标字段聚合的一组来源（保持字段首次出现顺序）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldSourceGroup {
    /// 目标字段。
    pub field: String,
    /// 该字段来源（文字来源在前进码来源在后）。
    pub sources: Vec<FieldSource>,
}

/// 计划产出的一条规则（确认弹窗表格 + 落库语义基准）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedRule {
    /// 目标字段。
    pub target_field: String,
    /// 识别提取规则（文字轨引用拼接；`None` = 纯码轨）。
    pub ocr_expression: Option<String>,
    /// 替换规则（字段级；`None` = 未配置）。
    pub escape: Option<String>,
    /// 二维码提取规则（码轨引用拼接；`None` = 纯文字轨）。
    pub qrcode_expression: Option<String>,
    /// 合并来源标注（如 `识别文本`/`二维码`/`识别文本 / 二维码`）。
    pub source_label: String,
    /// 异常警示；`None` = 正常。
    pub anomaly: Option<String>,
}

impl PlannedRule {
    /// 由确认弹窗可编辑输入合并规则（对齐源 `mergeEditable`）。
    ///
    /// 空白输入折叠为 `None`（保留存量值），非空输入 trim 后覆盖；不可编辑列
    /// （目标字段/来源标注/异常）取原计划值。
    ///
    /// 形参 `ocr_expression`：识别提取规则输入框当前值；
    /// 形参 `escape`：替换规则输入框当前值；
    /// 形参 `qrcode_expression`：二维码提取规则输入框当前值。
    pub fn merge_editable(
        &self,
        ocr_expression: Option<&str>,
        escape: Option<&str>,
        qrcode_expression: Option<&str>,
    ) -> Self {
        fn normalize(value: Option<&str>) -> Option<String> {
            value
                .filter(|value| !java_is_blank(value))
                .map(|value| java_trim(value).to_owned())
        }
        Self {
            target_field: self.target_field.clone(),
            ocr_expression: normalize(ocr_expression),
            escape: normalize(escape),
            qrcode_expression: normalize(qrcode_expression),
            source_label: self.source_label.clone(),
            anomaly: self.anomaly.clone(),
        }
    }
}

/// 将覆盖的存量规则（信息展示；确认应用时字段级覆盖）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictRule {
    /// 目标字段。
    pub target_field: String,
    /// 存量识别提取规则。
    pub existing_text: String,
    /// 计划应用后的识别提取规则。
    pub new_text: String,
}

/// 主规则回填计划（原值 -> 新值；`new_value=None` 表示清除意图）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MasterRulePlan {
    /// 原值（无原值为 `None`）。
    pub old_value: Option<String>,
    /// 新值（`None` = 清除既有规则）。
    pub new_value: Option<String>,
}

/// 确认计划（只读汇总，不落库）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmPlan {
    /// 将新增/覆盖的规则（全量产出）。
    pub new_rules: Vec<PlannedRule>,
    /// 与存量同字段「将覆盖」信息。
    pub conflicts: Vec<ConflictRule>,
    /// 主表识别匹配规则回填（无文字轨或新旧无差异为 `None`）。
    pub ocr_master_rule_plan: Option<MasterRulePlan>,
    /// 主表二维码匹配规则回填（无码轨或新旧无差异为 `None`）。
    pub qr_master_rule_plan: Option<MasterRulePlan>,
    /// 工作台内主规则非法等异常警示。
    pub anomalies: Vec<String>,
    /// 主表码规则全码回测命中 >1（歧义闸门）。
    pub qr_ambiguous: bool,
}

/// 确认收集的存量规则基准（与持久化实体解耦，由详情页内存规则表适配）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RuleBase {
    /// 目标字段编码（`None` = 脏数据，冲突检测跳过）。
    pub target_field: Option<String>,
    /// 文字轨提取规则。
    pub ocr_expression: Option<String>,
    /// 二维码轨提取规则。
    pub qrcode_expression: Option<String>,
    /// 替换规则。
    pub escape_expression: Option<String>,
    /// 备注（应用视图保留）。
    pub remark: Option<String>,
}

/// 字段级覆盖后的单条规则视图（只读计划，不落库）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedRule {
    /// 存量规则下标（新规则为 `None`）。
    pub existing_index: Option<usize>,
    /// 目标字段编码。
    pub target_field: Option<String>,
    /// 覆盖后的文字轨提取规则。
    pub ocr_expression: Option<String>,
    /// 覆盖后的二维码轨提取规则。
    pub qrcode_expression: Option<String>,
    /// 覆盖后的替换规则。
    pub escape_expression: Option<String>,
    /// 备注（原样保留）。
    pub remark: Option<String>,
    /// 是否新字段新增。
    pub is_new: bool,
    /// 本次应用是否产生实际变更。
    pub changed: bool,
}

/// 字段级覆盖应用结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplySummary {
    /// 应用后的全部规则视图（存量顺序 + 新字段按计划序追加）。
    pub rules: Vec<AppliedRule>,
    /// 实际变更的字段（按计划序，供首个变更行定位）。
    pub changed_fields: Vec<String>,
}

impl ApplySummary {
    /// 实际变更条数（新增或字段值变化）。
    pub fn changed_count(&self) -> usize {
        self.changed_fields.len()
    }
}

/// 确认计划统计（新增/覆盖/冲突/歧义；覆盖仅计实际值变化）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PlanStatistics {
    /// 计划规则数。
    pub planned_rules: usize,
    /// 存量不存在的新字段数。
    pub new_fields: usize,
    /// 存量同字段且实际发生值变化的覆盖数。
    pub overwritten_fields: usize,
    /// 存量同字段但计划值与存量一致的未变化数。
    pub unchanged_fields: usize,
    /// 「将覆盖」冲突条数（信息展示口径，含未变化项）。
    pub conflicts: usize,
    /// 全码回测歧义。
    pub qr_ambiguous: bool,
    /// 实际新增/覆盖条数（与 `ApplySummary::changed_count` 一致，供
    /// 「已生成/覆盖 N 条规则」提示使用）。
    pub changed: usize,
}

impl ConfirmPlan {
    /// 按存量规则基准统计新增/覆盖/冲突（不改变计划）。
    ///
    /// 覆盖/未变化按字段级覆盖后的实际值差异统计；`conflicts` 为源「将覆盖」
    /// 信息展示口径（存量同字段即计入，不区分是否实际变化）。
    ///
    /// 形参 `existing_rules`：存量规则基准。
    pub fn statistics(&self, existing_rules: &[RuleBase]) -> PlanStatistics {
        let summary = self.apply_to(existing_rules);
        let mut new_fields = 0usize;
        let mut overwritten_fields = 0usize;
        let mut unchanged_fields = 0usize;
        for planned in &self.new_rules {
            let exists = existing_rules
                .iter()
                .any(|rule| rule.target_field.as_deref() == Some(planned.target_field.as_str()));
            if !exists {
                new_fields += 1;
            } else if summary
                .changed_fields
                .iter()
                .any(|field| field == &planned.target_field)
            {
                overwritten_fields += 1;
            } else {
                unchanged_fields += 1;
            }
        }
        PlanStatistics {
            planned_rules: self.new_rules.len(),
            new_fields,
            overwritten_fields,
            unchanged_fields,
            conflicts: self.conflicts.len(),
            qr_ambiguous: self.qr_ambiguous,
            changed: summary.changed_count(),
        }
    }

    /// 按字段级覆盖语义产出应用视图（只改内存视图，不落库）。
    ///
    /// 规则：计划表达式非空白时覆盖对应列，空白/`None` 保留存量（对齐源确认弹窗
    /// `mergeEditable` 将空白折叠为 null 的端到端语义）；新字段追加规则；未生成字段
    /// 与备注原样保留；仅实际值变化或新增计入变更。
    ///
    /// 形参 `existing_rules`：存量规则基准。
    pub fn apply_to(&self, existing_rules: &[RuleBase]) -> ApplySummary {
        let mut rules: Vec<AppliedRule> = existing_rules
            .iter()
            .enumerate()
            .map(|(index, rule)| AppliedRule {
                existing_index: Some(index),
                target_field: rule.target_field.clone(),
                ocr_expression: rule.ocr_expression.clone(),
                qrcode_expression: rule.qrcode_expression.clone(),
                escape_expression: rule.escape_expression.clone(),
                remark: rule.remark.clone(),
                is_new: false,
                changed: false,
            })
            .collect();
        let mut changed_fields = Vec::new();
        for planned in &self.new_rules {
            let existing_index = existing_rules.iter().position(|rule| {
                rule.target_field.as_deref() == Some(planned.target_field.as_str())
            });
            let (index, is_new) = match existing_index {
                Some(index) => (index, false),
                None => {
                    rules.push(AppliedRule {
                        existing_index: None,
                        target_field: Some(planned.target_field.clone()),
                        ocr_expression: None,
                        qrcode_expression: None,
                        escape_expression: None,
                        remark: None,
                        is_new: true,
                        changed: false,
                    });
                    (rules.len() - 1, true)
                }
            };
            let Some(rule) = rules.get_mut(index) else {
                continue;
            };
            let mut field_changed = false;
            if let Some(value) = &planned.ocr_expression
                && !java_is_blank(value)
            {
                // 空白单元格 = 未编辑（源确认弹窗把空白折叠为 null），保留存量
                field_changed |= rule.ocr_expression.as_deref() != Some(value.as_str());
                rule.ocr_expression = Some(value.clone());
            }
            if let Some(value) = &planned.qrcode_expression
                && !java_is_blank(value)
            {
                field_changed |= rule.qrcode_expression.as_deref() != Some(value.as_str());
                rule.qrcode_expression = Some(value.clone());
            }
            if let Some(value) = &planned.escape
                && !java_is_blank(value)
            {
                field_changed |= rule.escape_expression.as_deref() != Some(value.as_str());
                rule.escape_expression = Some(value.clone());
            }
            if is_new || field_changed {
                rule.changed = true;
                changed_fields.push(planned.target_field.clone());
            }
        }
        ApplySummary {
            rules,
            changed_fields,
        }
    }
}

/// 由主规则输入框当前值合成回填计划（双主规则共用）。
///
/// 输入清空且存量有值 → 清除意图 `(旧值, None)`；输入等于打开弹窗时的工作台值 →
/// 透传 `(旧值, trim 后新值)`；用户编辑且与存量不同 → `(旧值, trim 后新值)`；
/// 与存量相同或无任何差异 → `None`。
///
/// 形参 `planned_new_master`：打开弹窗时工作台合成值（无回填计划为 `None`）；
/// 形参 `existing_master`：存量主规则；
/// 形参 `master_text`：输入框当前文本。
pub fn master_rule_plan_from_edit(
    planned_new_master: Option<&str>,
    existing_master: &str,
    master_text: &str,
) -> Option<MasterRulePlan> {
    let old_value = (!java_is_blank(existing_master)).then(|| existing_master.to_owned());
    if java_is_blank(master_text) {
        return old_value.map(|old_value| MasterRulePlan {
            old_value: Some(old_value),
            new_value: None,
        });
    }
    if Some(master_text) == planned_new_master {
        return Some(MasterRulePlan {
            old_value,
            new_value: Some(java_trim(master_text).to_owned()),
        });
    }
    if master_text == existing_master {
        return None;
    }
    Some(MasterRulePlan {
        old_value,
        new_value: Some(java_trim(master_text).to_owned()),
    })
}

/// 确认弹窗主规则初始值：有回填计划取计划新值，否则回落存量值。
///
/// 形参 `plan`：主规则回填计划；
/// 形参 `existing`：存量主规则。
pub fn initial_master_rule(plan: Option<&MasterRulePlan>, existing: &str) -> String {
    plan.and_then(|plan| plan.new_value.clone())
        .unwrap_or_else(|| existing.to_owned())
}

/// 确认合并收集器。
#[derive(Debug, Clone, Default)]
pub struct ConfirmCollector {
    /// 按字段聚合的来源（保持首次出现顺序）。
    sources_by_field: Vec<(String, Vec<FieldSource>)>,
    /// 文字轨主规则。
    ocr_master_rule: Option<String>,
    /// 主表码规则。
    qr_master_rule: Option<String>,
    /// 主表码规则全码回测命中数（`-1` = 正则非法）。
    qr_master_hit_count: i32,
}

impl ConfirmCollector {
    /// 新建空收集器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 添加某字段的一个来源（字段/规则/段为空时忽略）。
    ///
    /// 形参 `field`：目标字段；
    /// 形参 `regex`：来源主规则；
    /// 形参 `segments`：该来源中该字段的段；
    /// 形参 `is_qr`：是否码来源；
    /// 形参 `label`：来源标注。
    pub fn add_field_source(
        &mut self,
        field: &str,
        regex: &str,
        segments: &[SegmentEntry],
        is_qr: bool,
        label: &str,
    ) {
        if java_is_blank(field) || java_is_blank(regex) || segments.is_empty() {
            return;
        }
        let source = FieldSource {
            regex: regex.to_owned(),
            segments: segments.to_vec(),
            is_qr,
            label: label.to_owned(),
        };
        match self
            .sources_by_field
            .iter_mut()
            .find(|(existing, _)| existing == field)
        {
            Some((_, sources)) => sources.push(source),
            None => self.sources_by_field.push((field.to_owned(), vec![source])),
        }
    }

    /// 添加一组按字段聚合的来源。
    ///
    /// 形参 `group`：字段来源组。
    pub fn add_field_source_group(&mut self, group: &FieldSourceGroup) {
        for source in &group.sources {
            self.add_field_source(
                &group.field,
                &source.regex,
                &source.segments,
                source.is_qr,
                &source.label,
            );
        }
    }

    /// 添加工作台模型按字段聚合的来源（文字/码双主规则由合成器提供）。
    ///
    /// 形参 `model`：工作台模型；
    /// 形参 `ocr_master_rule`：文字轨主规则；
    /// 形参 `qr_master_rule`：主表码规则。
    pub fn add_model_sources(
        &mut self,
        model: &WorkbenchModel,
        ocr_master_rule: &str,
        qr_master_rule: &str,
    ) {
        for group in model.field_sources(ocr_master_rule, qr_master_rule) {
            self.add_field_source_group(&group);
        }
    }

    /// 设置文字轨主规则（`None` 表示无文字轨）。
    ///
    /// 形参 `regex`：文字轨主规则。
    pub fn set_ocr_master_rule(&mut self, regex: Option<&str>) {
        self.ocr_master_rule = regex.map(str::to_owned);
    }

    /// 设置主表码规则与全码回测命中数（`-1` = 正则非法）。
    ///
    /// 形参 `regex`：主表码规则；
    /// 形参 `hits`：全码回测命中数（`-1` = 非法）。
    pub fn set_qr_master_rule(&mut self, regex: Option<&str>, hits: i32) {
        self.qr_master_rule = regex.map(str::to_owned);
        self.qr_master_hit_count = hits;
    }

    /// 构建确认计划。
    ///
    /// 形参 `existing_rules`：存量规则基准（冲突检测）；
    /// 形参 `existing_ocr_master`：存量识别匹配规则；
    /// 形参 `existing_qr_master`：存量二维码匹配规则。
    pub fn build(
        &self,
        existing_rules: &[RuleBase],
        existing_ocr_master: &str,
        existing_qr_master: &str,
    ) -> ConfirmPlan {
        let new_rules: Vec<PlannedRule> = self
            .sources_by_field
            .iter()
            .map(|(field, sources)| merge_field(field, sources))
            .collect();
        let mut anomalies = Vec::new();
        if let Some(regex) = self
            .ocr_master_rule
            .as_deref()
            .filter(|regex| !java_is_blank(regex))
            && let Some(description) = JavaRegex::compile_error_description(regex)
        {
            anomalies.push(format!("识别匹配规则正则非法: {description}"));
        }
        let mut conflicts = Vec::new();
        for existing in existing_rules {
            let Some(field) = existing.target_field.as_deref() else {
                continue;
            };
            let Some(planned) = new_rules
                .iter()
                .find(|planned| planned.target_field == field)
            else {
                continue;
            };
            let old = existing.ocr_expression.clone().unwrap_or_default();
            let new_text = match planned.ocr_expression.as_deref() {
                Some(expression) if !java_is_blank(expression) => expression.to_owned(),
                _ => old.clone(),
            };
            conflicts.push(ConflictRule {
                target_field: field.to_owned(),
                existing_text: old,
                new_text,
            });
        }
        let ocr_master_rule_plan =
            master_plan_of(self.ocr_master_rule.as_deref(), existing_ocr_master);
        let qr_master_rule_plan =
            master_plan_of(self.qr_master_rule.as_deref(), existing_qr_master);
        let qr_rule = self
            .qr_master_rule
            .as_deref()
            .filter(|regex| !java_is_blank(regex));
        let qr_ambiguous = qr_rule.is_some() && self.qr_master_hit_count > 1;
        if qr_rule.is_some() && self.qr_master_hit_count < 0 {
            anomalies.push("主表码规则正则非法,请修正后再确认".to_owned());
        }
        ConfirmPlan {
            new_rules,
            conflicts,
            ocr_master_rule_plan,
            qr_master_rule_plan,
            anomalies,
            qr_ambiguous,
        }
    }
}

/// 合并单字段多来源为一条计划规则。
///
/// 形参 `field`：目标字段；
/// 形参 `sources`：该字段全部来源（跨轨并存）。
fn merge_field(field: &str, sources: &[FieldSource]) -> PlannedRule {
    let line_sources: Vec<&FieldSource> = sources.iter().filter(|source| !source.is_qr).collect();
    let qr_sources: Vec<&FieldSource> = sources.iter().filter(|source| source.is_qr).collect();
    let ocr_expression = (!line_sources.is_empty()).then(|| {
        line_sources
            .iter()
            .flat_map(|source| &source.segments)
            .map(|segment| segment.extraction_ref().to_owned())
            .collect::<String>()
    });
    let qrcode_expression = (!qr_sources.is_empty()).then(|| {
        qr_sources
            .iter()
            .flat_map(|source| &source.segments)
            .map(|segment| segment.extraction_ref().to_owned())
            .collect::<String>()
    });
    let mut escape_lines: Vec<String> = Vec::new();
    for source in line_sources.iter().chain(qr_sources.iter()) {
        for segment in &source.segments {
            let Some(escape) = segment.escape().filter(|escape| !java_is_blank(escape)) else {
                continue;
            };
            for line in split_java_lines(escape) {
                let trimmed = java_trim(line);
                if trimmed.is_empty() {
                    continue;
                }
                if !escape_lines.iter().any(|existing| existing == trimmed) {
                    escape_lines.push(trimmed.to_owned());
                }
            }
        }
    }
    let escape = (!escape_lines.is_empty()).then(|| escape_lines.join("\n"));
    let mut label = String::new();
    let mut labels: Vec<&str> = Vec::new();
    for source in &line_sources {
        if labels.contains(&source.label.as_str()) {
            continue;
        }
        labels.push(&source.label);
        if !label.is_empty() {
            label.push('+');
        }
        label.push_str(&source.label);
    }
    if !qr_sources.is_empty() {
        label = if label.is_empty() {
            "二维码".to_owned()
        } else {
            format!("{label} / 二维码")
        };
    }
    PlannedRule {
        target_field: field.to_owned(),
        ocr_expression,
        escape,
        qrcode_expression,
        source_label: label,
        anomaly: None,
    }
}

/// 由合成主规则与存量主规则生成回填计划（无合成值/无差异为 `None`）。
///
/// 形参 `composed`：工作台合成主规则；
/// 形参 `existing`：存量主规则。
fn master_plan_of(composed: Option<&str>, existing: &str) -> Option<MasterRulePlan> {
    let composed = composed.filter(|composed| !java_is_blank(composed))?;
    let old_value = (!java_is_blank(existing)).then(|| existing.to_owned());
    if old_value.as_deref() == Some(composed) {
        return None;
    }
    Some(MasterRulePlan {
        old_value,
        new_value: Some(composed.to_owned()),
    })
}

#[cfg(test)]
mod tests {
    use std::slice;

    use super::{
        ConfirmCollector, MasterRulePlan, RuleBase, initial_master_rule, master_rule_plan_from_edit,
    };
    use crate::rulegen::segment::{SegSource, SegmentEntry};

    fn line_seg(text: &str, reference: &str, field: Option<&str>) -> SegmentEntry {
        let mut segment = SegmentEntry::new(
            SegSource::Line,
            0,
            0,
            text.encode_utf16().count(),
            text,
            "seg1",
        );
        segment.field = field.map(str::to_owned);
        segment.extraction_ref = reference.to_owned();
        segment
    }

    fn qr_seg(text: &str, reference: &str, field: Option<&str>) -> SegmentEntry {
        let mut segment = SegmentEntry::new(
            SegSource::Qr,
            0,
            0,
            text.encode_utf16().count(),
            text,
            "seg1",
        );
        segment.field = field.map(str::to_owned);
        segment.extraction_ref = reference.to_owned();
        segment
    }

    fn seg_with_escape(
        text: &str,
        reference: &str,
        field: Option<&str>,
        escape: &str,
    ) -> SegmentEntry {
        let mut segment = line_seg(text, reference, field);
        segment.escape = Some(escape.to_owned());
        segment
    }

    fn qr_seg_with_escape(
        text: &str,
        reference: &str,
        field: Option<&str>,
        escape: &str,
    ) -> SegmentEntry {
        let mut segment = qr_seg(text, reference, field);
        segment.escape = Some(escape.to_owned());
        segment
    }

    fn existing_rule(field: Option<&str>, ocr: Option<&str>) -> RuleBase {
        RuleBase {
            target_field: field.map(str::to_owned),
            ocr_expression: ocr.map(str::to_owned),
            ..RuleBase::default()
        }
    }

    #[test]
    fn should_single_source_output_named_ref() {
        let mut collector = ConfirmCollector::new();
        collector.add_field_source(
            "pn",
            "PN[:：][\\s　]*(?<pn1>\\S+)",
            &[line_seg("ZXMP", "$pn1", Some("pn"))],
            false,
            "识别文本",
        );
        let plan = collector.build(&[], "", "");
        assert_eq!(plan.new_rules.len(), 1);
        let rule = &plan.new_rules[0];
        assert_eq!(rule.ocr_expression.as_deref(), Some("$pn1"));
        assert_eq!(rule.source_label, "识别文本");
        assert_eq!(rule.anomaly, None);
    }

    #[test]
    fn should_concat_same_field_refs_across_sources() {
        let mut collector = ConfirmCollector::new();
        collector.add_field_source(
            "pn",
            "PN[:：][\\s　]*(?<pn1>\\S+)",
            &[line_seg("ZXMP", "$pn1", Some("pn"))],
            false,
            "识别文本",
        );
        collector.add_field_source(
            "pn",
            "LOT[:：][\\s　]*(?<pn2>\\d+)",
            &[line_seg("2026", "$pn2", Some("pn"))],
            false,
            "识别文本",
        );
        let plan = collector.build(&[], "", "");
        assert_eq!(plan.new_rules.len(), 1);
        assert_eq!(
            plan.new_rules[0].ocr_expression.as_deref(),
            Some("$pn1$pn2")
        );
        assert_eq!(plan.new_rules[0].source_label, "识别文本");
    }

    #[test]
    fn should_keep_dual_track_same_field_without_merge() {
        let mut collector = ConfirmCollector::new();
        collector.add_field_source(
            "mf_date",
            "LOT[:：][\\s　]*(?<lot1>\\d+)",
            &[line_seg("20260826", "$lot1", Some("mf_date"))],
            false,
            "识别文本",
        );
        collector.add_field_source(
            "mf_date",
            "\\*P([^\\*]*)\\*1P",
            &[qr_seg("2532", "$1", Some("mf_date"))],
            true,
            "二维码",
        );
        let plan = collector.build(&[], "", "");
        assert_eq!(plan.new_rules.len(), 1);
        let rule = &plan.new_rules[0];
        assert_eq!(rule.ocr_expression.as_deref(), Some("$lot1"));
        assert_eq!(rule.qrcode_expression.as_deref(), Some("$1"));
        assert_eq!(rule.source_label, "识别文本 / 二维码");
    }

    #[test]
    fn should_not_flag_duplicate_field_same_source_as_anomaly() {
        let mut collector = ConfirmCollector::new();
        collector.add_field_source(
            "pn",
            "A(?<pn1>\\S+)B(?<pn2>\\S+)",
            &[
                line_seg("X", "$pn1", Some("pn")),
                line_seg("Y", "$pn2", Some("pn")),
            ],
            false,
            "识别文本",
        );
        let plan = collector.build(&[], "", "");
        assert!(plan.anomalies.is_empty());
        assert_eq!(
            plan.new_rules[0].ocr_expression.as_deref(),
            Some("$pn1$pn2")
        );
    }

    #[test]
    fn should_qr_only_field_produce_qrcode_expression() {
        let mut collector = ConfirmCollector::new();
        collector.add_field_source(
            "sn",
            "\\*P([^\\*]*)\\*1P([^\\*]*)",
            &[qr_seg("123", "$2", Some("sn"))],
            true,
            "二维码",
        );
        let rule = &collector.build(&[], "", "").new_rules[0];
        assert_eq!(rule.ocr_expression, None);
        assert_eq!(rule.qrcode_expression.as_deref(), Some("$2"));
        assert_eq!(rule.source_label, "二维码");
    }

    #[test]
    fn should_report_existing_rules_to_overwrite() {
        let mut collector = ConfirmCollector::new();
        collector.add_field_source(
            "pn",
            "PN[:：][\\s　]*(?<pn1>\\S+)",
            &[line_seg("ZXMP", "$pn1", Some("pn"))],
            false,
            "识别文本",
        );
        let plan = collector.build(&[existing_rule(Some("pn"), Some("OLD-OUT"))], "", "");
        assert_eq!(plan.conflicts.len(), 1);
        assert_eq!(plan.conflicts[0].existing_text, "OLD-OUT");
        assert_eq!(plan.conflicts[0].new_text, "$pn1");
        assert_eq!(plan.new_rules.len(), 1);
    }

    #[test]
    fn should_keep_existing_output_for_qr_only_conflict() {
        let mut collector = ConfirmCollector::new();
        collector.add_field_source(
            "sn",
            "\\*P([^\\*]*)\\*1P",
            &[qr_seg("123", "$1", Some("sn"))],
            true,
            "二维码",
        );
        let plan = collector.build(&[existing_rule(Some("sn"), Some("OLD-OUT"))], "", "");
        assert_eq!(plan.conflicts.len(), 1);
        assert_eq!(plan.conflicts[0].new_text, "OLD-OUT");
    }

    #[test]
    fn should_skip_existing_rules_without_target_field() {
        let mut collector = ConfirmCollector::new();
        collector.add_field_source(
            "pn",
            "PN[:：][\\s　]*(?<pn1>\\S+)",
            &[line_seg("ZXMP", "$pn1", Some("pn"))],
            false,
            "识别文本",
        );
        let plan = collector.build(&[existing_rule(None, Some("X(.+)"))], "", "");
        assert!(plan.conflicts.is_empty());
        assert_eq!(plan.new_rules.len(), 1);
    }

    #[test]
    fn should_merge_escape_from_both_tracks_in_line_then_qr_order() {
        let mut collector = ConfirmCollector::new();
        collector.add_field_source(
            "mf_date",
            "LOT[:：][\\s　]*(?<lot1>\\d+)",
            &[seg_with_escape(
                "20260826",
                "$lot1",
                Some("mf_date"),
                "@date:yyyy/M/d=>yyyy-M-d",
            )],
            false,
            "识别文本",
        );
        collector.add_field_source(
            "mf_date",
            "\\*P([^\\*]*)\\*1P",
            &[qr_seg_with_escape("2532", "$1", Some("mf_date"), "O=>0")],
            true,
            "二维码",
        );
        let plan = collector.build(&[], "", "");
        assert_eq!(
            plan.new_rules[0].escape.as_deref(),
            Some("@date:yyyy/M/d=>yyyy-M-d\nO=>0")
        );
    }

    #[test]
    fn should_merge_escape_across_segments_and_dedup_lines() {
        let mut collector = ConfirmCollector::new();
        collector.add_field_source(
            "f1",
            "AAA(?<seg1>\\S+)\\nBBB(?<seg2>\\S+)",
            &[
                seg_with_escape("AAA", "$seg1", Some("f1"), "X=>Y\n\n"),
                seg_with_escape("BBB", "$seg2", Some("f1"), "X=>Y\nP=>Q"),
            ],
            false,
            "识别文本",
        );
        let plan = collector.build(&[], "", "");
        assert_eq!(plan.new_rules.len(), 1);
        assert_eq!(plan.new_rules[0].escape.as_deref(), Some("X=>Y\nP=>Q"));
    }

    #[test]
    fn should_dedup_identical_inherited_escape_lines() {
        let mut collector = ConfirmCollector::new();
        collector.add_field_source(
            "mf_date",
            "AAA(?<seg1>\\S+)\\nBBB(?<seg2>\\S+)",
            &[
                seg_with_escape(
                    "AAA",
                    "$seg1",
                    Some("mf_date"),
                    "@date:yyyy/M/d=>yyyy-M-d\nO=>0",
                ),
                seg_with_escape(
                    "BBB",
                    "$seg2",
                    Some("mf_date"),
                    "@date:yyyy/M/d=>yyyy-M-d\nO=>0",
                ),
            ],
            false,
            "识别文本",
        );
        let plan = collector.build(&[], "", "");
        assert_eq!(
            plan.new_rules[0].escape.as_deref(),
            Some("@date:yyyy/M/d=>yyyy-M-d\nO=>0")
        );
    }

    #[test]
    fn should_merge_different_date_instructions_without_dedup() {
        let mut collector = ConfirmCollector::new();
        collector.add_field_source(
            "mf_date",
            "AAA(?<seg1>\\S+)\\nBBB(?<seg2>\\S+)",
            &[
                seg_with_escape("AAA", "$seg1", Some("mf_date"), "@date:yyyy/M/d=>yyyy-M-d"),
                seg_with_escape(
                    "BBB",
                    "$seg2",
                    Some("mf_date"),
                    "@date:yyyy-MM-dd=>yyyy/M/d",
                ),
            ],
            false,
            "识别文本",
        );
        let plan = collector.build(&[], "", "");
        assert_eq!(
            plan.new_rules[0].escape.as_deref(),
            Some("@date:yyyy/M/d=>yyyy-M-d\n@date:yyyy-MM-dd=>yyyy/M/d")
        );
    }

    #[test]
    fn should_skip_blank_escape_without_lines() {
        let mut collector = ConfirmCollector::new();
        collector.add_field_source(
            "mf_date",
            "LOT[:：][\\s　]*(?<lot1>\\d+)",
            &[seg_with_escape(
                "20260826",
                "$lot1",
                Some("mf_date"),
                "  \n\t ",
            )],
            false,
            "识别文本",
        );
        collector.add_field_source(
            "mf_date",
            "\\*P([^\\*]*)\\*1P",
            &[qr_seg_with_escape("2532", "$1", Some("mf_date"), "O=>0")],
            true,
            "二维码",
        );
        let rule = &collector.build(&[], "", "").new_rules[0];
        assert_eq!(rule.escape.as_deref(), Some("O=>0"));
        assert_eq!(rule.ocr_expression.as_deref(), Some("$lot1"));
        assert_eq!(rule.qrcode_expression.as_deref(), Some("$1"));
    }

    #[test]
    fn should_collect_escape_from_qr_only_field() {
        let mut collector = ConfirmCollector::new();
        collector.add_field_source(
            "sn",
            "\\*P([^\\*]*)\\*1P",
            &[qr_seg_with_escape("123", "$1", Some("sn"), "O=>0")],
            true,
            "二维码",
        );
        let rule = &collector.build(&[], "", "").new_rules[0];
        assert_eq!(rule.escape.as_deref(), Some("O=>0"));
        assert_eq!(rule.ocr_expression, None);
        assert_eq!(rule.qrcode_expression.as_deref(), Some("$1"));
    }

    #[test]
    fn should_split_escape_lines_by_java_line_breaks_and_trim() {
        let mut collector = ConfirmCollector::new();
        collector.add_field_source(
            "f1",
            "A(?<s1>\\S+)",
            &[seg_with_escape(
                "A1",
                "$s1",
                Some("f1"),
                "  X=>Y\r\n\r\n\tP=>Q  ",
            )],
            false,
            "识别文本",
        );
        let rule = &collector.build(&[], "", "").new_rules[0];
        assert_eq!(rule.escape.as_deref(), Some("X=>Y\nP=>Q"));
    }

    #[test]
    fn should_build_ocr_master_rule_plan_with_diff() {
        let mut collector = ConfirmCollector::new();
        collector.set_ocr_master_rule(Some("PN[:：][\\s　]*(?<pn1>\\S+)\\n.*?"));
        let plan = collector.build(&[], "PN[:：](.*)\\n.*?", "");
        let master = plan.ocr_master_rule_plan.unwrap();
        assert_eq!(master.old_value.as_deref(), Some("PN[:：](.*)\\n.*?"));
        assert_eq!(
            master.new_value.as_deref(),
            Some("PN[:：][\\s　]*(?<pn1>\\S+)\\n.*?")
        );
    }

    #[test]
    fn should_suppress_master_rule_plan_when_no_diff_or_no_composed() {
        let mut collector = ConfirmCollector::new();
        collector.set_ocr_master_rule(Some("MASTER"));
        assert!(
            collector
                .build(&[], "MASTER", "")
                .ocr_master_rule_plan
                .is_none()
        );
        collector.set_ocr_master_rule(None);
        assert!(
            collector
                .build(&[], "OTHER", "")
                .ocr_master_rule_plan
                .is_none()
        );
        collector.set_qr_master_rule(Some("  "), 0);
        assert!(
            collector
                .build(&[], "", "OLD")
                .qr_master_rule_plan
                .is_none()
        );
    }

    #[test]
    fn should_suppress_qr_master_rule_plan_when_no_diff() {
        let mut collector = ConfirmCollector::new();
        collector.set_qr_master_rule(Some("\\*P(\\d+)\\*1P"), 1);
        assert!(
            collector
                .build(&[], "", "\\*P(\\d+)\\*1P")
                .qr_master_rule_plan
                .is_none()
        );
    }

    #[test]
    fn should_warn_when_ocr_master_rule_regex_invalid() {
        let mut collector = ConfirmCollector::new();
        collector.set_ocr_master_rule(Some("(unclosed"));
        let plan = collector.build(&[], "", "");
        assert!(
            plan.anomalies
                .iter()
                .any(|anomaly| anomaly.contains("识别匹配规则正则非法"))
        );
    }

    #[test]
    fn should_build_qr_master_rule_plan_and_ambiguity() {
        let mut collector = ConfirmCollector::new();
        collector.set_qr_master_rule(Some("\\*P(\\d+)\\*1P"), 1);
        let plan = collector.build(&[], "", "\\*P(.*)\\*1P");
        let master = plan.qr_master_rule_plan.unwrap();
        assert_eq!(master.old_value.as_deref(), Some("\\*P(.*)\\*1P"));
        assert_eq!(master.new_value.as_deref(), Some("\\*P(\\d+)\\*1P"));
        assert!(!plan.qr_ambiguous);

        let mut ambiguous = ConfirmCollector::new();
        ambiguous.set_qr_master_rule(Some("\\*P(\\d+)\\*1P"), 2);
        assert!(ambiguous.build(&[], "", "").qr_ambiguous);
    }

    #[test]
    fn should_warn_when_qr_master_rule_regex_invalid() {
        let mut collector = ConfirmCollector::new();
        collector.set_qr_master_rule(Some("(unclosed"), -1);
        let plan = collector.build(&[], "", "");
        assert!(
            plan.anomalies
                .iter()
                .any(|anomaly| anomaly.contains("主表码规则正则非法"))
        );
        assert!(!plan.qr_ambiguous);
    }

    #[test]
    fn should_apply_plan_with_field_level_overlay_and_remark_preservation() {
        let mut collector = ConfirmCollector::new();
        collector.add_field_source(
            "pn",
            "A(?<pn1>\\S+)",
            &[line_seg("X", "$pn1", Some("pn"))],
            false,
            "识别文本",
        );
        collector.add_field_source(
            "lot",
            "B(?<lot1>\\S+)",
            &[seg_with_escape("Y", "$lot1", Some("lot"), "O=>0")],
            false,
            "识别文本",
        );
        let plan = collector.build(
            &[
                RuleBase {
                    target_field: Some("pn".to_owned()),
                    ocr_expression: Some("OLD-PN".to_owned()),
                    qrcode_expression: Some("OLD-QR".to_owned()),
                    escape_expression: Some("OLD-ESC".to_owned()),
                    remark: Some("保留备注".to_owned()),
                },
                RuleBase {
                    target_field: Some("qty".to_owned()),
                    ocr_expression: Some("KEEP-QTY".to_owned()),
                    qrcode_expression: None,
                    escape_expression: None,
                    remark: Some("数量".to_owned()),
                },
                RuleBase {
                    target_field: None,
                    ocr_expression: Some("DIRTY".to_owned()),
                    ..RuleBase::default()
                },
            ],
            "",
            "",
        );
        let summary = plan.apply_to(&[
            RuleBase {
                target_field: Some("pn".to_owned()),
                ocr_expression: Some("OLD-PN".to_owned()),
                qrcode_expression: Some("OLD-QR".to_owned()),
                escape_expression: Some("OLD-ESC".to_owned()),
                remark: Some("保留备注".to_owned()),
            },
            RuleBase {
                target_field: Some("qty".to_owned()),
                ocr_expression: Some("KEEP-QTY".to_owned()),
                qrcode_expression: None,
                escape_expression: None,
                remark: Some("数量".to_owned()),
            },
            RuleBase {
                target_field: None,
                ocr_expression: Some("DIRTY".to_owned()),
                ..RuleBase::default()
            },
        ]);
        assert_eq!(summary.rules.len(), 4);
        // pn：覆盖识别提取，保留二维码提取/替换规则/备注
        let pn = &summary.rules[0];
        assert_eq!(pn.ocr_expression.as_deref(), Some("$pn1"));
        assert_eq!(pn.qrcode_expression.as_deref(), Some("OLD-QR"));
        assert_eq!(pn.escape_expression.as_deref(), Some("OLD-ESC"));
        assert_eq!(pn.remark.as_deref(), Some("保留备注"));
        assert!(pn.changed);
        // lot：新字段新增（替换规则非空覆盖）
        let lot = &summary.rules[3];
        assert!(lot.is_new);
        assert_eq!(lot.ocr_expression.as_deref(), Some("$lot1"));
        assert_eq!(lot.escape_expression.as_deref(), Some("O=>0"));
        assert_eq!(lot.remark, None);
        assert!(lot.changed);
        // 未生成字段与脏数据原样保留
        assert_eq!(summary.rules[1].ocr_expression.as_deref(), Some("KEEP-QTY"));
        assert!(!summary.rules[1].changed);
        assert_eq!(summary.rules[2].ocr_expression.as_deref(), Some("DIRTY"));
        assert!(!summary.rules[2].changed);
        assert_eq!(summary.changed_fields, vec!["pn", "lot"]);
        assert_eq!(summary.changed_count(), 2);

        let statistics = plan.statistics(&[
            RuleBase {
                target_field: Some("pn".to_owned()),
                ..RuleBase::default()
            },
            RuleBase {
                target_field: Some("qty".to_owned()),
                ..RuleBase::default()
            },
        ]);
        assert_eq!(statistics.planned_rules, 2);
        assert_eq!(statistics.overwritten_fields, 1);
        assert_eq!(statistics.new_fields, 1);
        assert_eq!(statistics.unchanged_fields, 0);
        assert_eq!(statistics.changed, 2);
        assert_eq!(statistics.conflicts, 1);
    }

    #[test]
    fn should_not_change_existing_rule_when_planned_values_are_equal() {
        let mut collector = ConfirmCollector::new();
        collector.add_field_source(
            "pn",
            "A(?<pn1>\\S+)",
            &[line_seg("X", "$pn1", Some("pn"))],
            false,
            "识别文本",
        );
        let existing = RuleBase {
            target_field: Some("pn".to_owned()),
            ocr_expression: Some("$pn1".to_owned()),
            qrcode_expression: None,
            escape_expression: None,
            remark: None,
        };
        let plan = collector.build(slice::from_ref(&existing), "", "");
        let summary = plan.apply_to(slice::from_ref(&existing));
        assert_eq!(summary.changed_count(), 0);
        assert!(!summary.rules[0].changed);

        // 统计按实际值变化：同值同字段为未变化，不计入「已生成/覆盖 N 条」
        let statistics = plan.statistics(slice::from_ref(&existing));
        assert_eq!(statistics.new_fields, 0);
        assert_eq!(statistics.overwritten_fields, 0);
        assert_eq!(statistics.unchanged_fields, 1);
        assert_eq!(statistics.changed, 0);
        assert_eq!(statistics.conflicts, 1);
    }

    #[test]
    fn should_preserve_existing_expression_when_planned_cell_is_blank() {
        let plan = super::ConfirmPlan {
            new_rules: vec![super::PlannedRule {
                target_field: "pn".to_owned(),
                ocr_expression: Some("  ".to_owned()),
                escape: None,
                qrcode_expression: Some(String::new()),
                source_label: "识别文本".to_owned(),
                anomaly: None,
            }],
            conflicts: Vec::new(),
            ocr_master_rule_plan: None,
            qr_master_rule_plan: None,
            anomalies: Vec::new(),
            qr_ambiguous: false,
        };
        let existing = RuleBase {
            target_field: Some("pn".to_owned()),
            ocr_expression: Some("OLD".to_owned()),
            qrcode_expression: Some("OLD-QR".to_owned()),
            ..RuleBase::default()
        };
        let summary = plan.apply_to(slice::from_ref(&existing));
        assert_eq!(summary.rules[0].ocr_expression.as_deref(), Some("OLD"));
        assert_eq!(
            summary.rules[0].qrcode_expression.as_deref(),
            Some("OLD-QR")
        );
        assert!(!summary.rules[0].changed);
        assert_eq!(summary.changed_count(), 0);
    }

    #[test]
    fn should_merge_editable_cells_like_source_dialog() {
        let planned = super::PlannedRule {
            target_field: "pn".to_owned(),
            ocr_expression: Some("OLD".to_owned()),
            escape: Some("OLD-ESC".to_owned()),
            qrcode_expression: Some("OLD-QR".to_owned()),
            source_label: "识别文本 / 二维码".to_owned(),
            anomaly: Some("警示".to_owned()),
        };
        // 空白折叠为 None（保留存量），非空 trim 后覆盖
        let merged = planned.merge_editable(Some("  "), Some("  O=>0  "), None);
        assert_eq!(merged.target_field, "pn");
        assert_eq!(merged.ocr_expression, None);
        assert_eq!(merged.escape.as_deref(), Some("O=>0"));
        assert_eq!(merged.qrcode_expression, None);
        assert_eq!(merged.source_label, "识别文本 / 二维码");
        assert_eq!(merged.anomaly.as_deref(), Some("警示"));
    }

    #[test]
    fn should_build_master_rule_plan_from_confirm_edit() {
        assert_eq!(
            master_rule_plan_from_edit(Some("NEW"), "OLD", ""),
            Some(MasterRulePlan {
                old_value: Some("OLD".to_owned()),
                new_value: None
            })
        );
        assert_eq!(master_rule_plan_from_edit(None, "", ""), None);
        assert_eq!(
            master_rule_plan_from_edit(Some("NEW"), "OLD", "NEW"),
            Some(MasterRulePlan {
                old_value: Some("OLD".to_owned()),
                new_value: Some("NEW".to_owned())
            })
        );
        assert_eq!(
            master_rule_plan_from_edit(Some("NEW"), "NEW", "NEW"),
            Some(MasterRulePlan {
                old_value: Some("NEW".to_owned()),
                new_value: Some("NEW".to_owned())
            }),
            "打开弹窗值优先:工作台值分支原样透传(正常管线中该值必与存量不同)"
        );
        assert_eq!(master_rule_plan_from_edit(None, "NEW", "NEW"), None);
        assert_eq!(master_rule_plan_from_edit(None, "OLD", "OLD"), None);
        assert_eq!(
            master_rule_plan_from_edit(None, "OLD", "  EDITED  "),
            Some(MasterRulePlan {
                old_value: Some("OLD".to_owned()),
                new_value: Some("EDITED".to_owned())
            })
        );
        assert_eq!(
            initial_master_rule(
                Some(&MasterRulePlan {
                    old_value: Some("OLD".to_owned()),
                    new_value: Some("NEW".to_owned())
                }),
                "OLD"
            ),
            "NEW"
        );
        assert_eq!(initial_master_rule(None, "OLD"), "OLD");
        assert_eq!(
            initial_master_rule(
                Some(&MasterRulePlan {
                    old_value: Some("OLD".to_owned()),
                    new_value: None
                }),
                "OLD"
            ),
            "OLD"
        );
    }

    #[test]
    fn should_ignore_blank_field_or_regex_sources() {
        let mut collector = ConfirmCollector::new();
        collector.add_field_source("  ", "R", &[line_seg("A", "$1", None)], false, "x");
        collector.add_field_source("f", "  ", &[line_seg("A", "$1", None)], false, "x");
        collector.add_field_source("f", "R", &[], false, "x");
        assert!(collector.build(&[], "", "").new_rules.is_empty());
    }
}
