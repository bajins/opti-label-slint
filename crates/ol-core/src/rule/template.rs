//! 模板打分、双轨字段提取、标签块候选与供应商/物料反查。
//!
//! 核心逻辑：按模板双主规则（文字轨识别匹配规则与码轨模式 A 匹配规则）命中数决定
//! 命中资格与排序首键，双轨字段命中分（每字段最多 2 分）为次键，模板 priority 升序为末键；
//! 码内容按模板净化策略整体净化后同时进入选定与提取，避免「选定用原始、提取用净化」错位；
//! 二维码提取支持无 `=>`、单 `=>`、双及以上 `=>` 三形态，单 `=>` 以选定码整段内容为匹配范围；
//! 逐标签块打分仅接受文字轨主规则命中的块，无块命中时逐模板回退全文通道。
//! 设计意图：纯函数无状态，正则、空白与大小写语义全部委托 `javacompat`，与源项目
//! `OcrService` 的选定、提取、排序与容错逐项一致，便于全量单测。

use std::collections::BTreeSet;
use std::sync::OnceLock;

use tracing::warn;

use crate::error::AppError;
use crate::javacompat::datetime::JavaTz;
use crate::javacompat::regex::{JavaRegex, MatchSnapshot, replace_group_refs_snapshot};
use crate::javacompat::str::{java_is_blank, java_trim, to_lower_root};
use crate::model::label::{
    OcrLabelSup, OcrLabelSupMtrl, OcrLabelTpl, OcrLabelTplRule, OcrLabelTplSup,
};
use crate::model::ocr::{Barcode, FieldExtraction, MtrlMatch, QrCodeItem};
use crate::qrtext::sanitize_qr_content;
use crate::rule::anchor::{
    MIN_ANCHOR_LEN, PREFILTER_THRESHOLD, extract_literal_anchor, prefilter_candidates,
};
use crate::rule::block::{
    LabelBlock, OcrTextBlock, cluster, matrix_only, qr_items_by_block, qr_items_of,
};
use crate::rule::escape;
use crate::rule::fuzzy::{DEFAULT_NGRAM_N, n_gram_containment_sets, n_grams};

/// 单 `=>` 二维码提取形态的整段内容匹配范围模式（点号跨行匹配整段内容）。
pub const FULL_CONTENT_PATTERN: &str = "(?s:.*)";

/// 文字轨主规则匹配结果。
#[derive(Debug, Clone, PartialEq)]
pub struct OcrSelection {
    /// 主规则是否命中。
    pub hit: bool,
    /// 主规则首个命中快照（规则分组引用来源）；未命中为 `None`。
    pub snapshot: Option<MatchSnapshot>,
    /// 整段匹配快照视图，命中时与 `snapshot` 同值；未命中为 `None`。
    pub full: Option<MatchSnapshot>,
}

impl OcrSelection {
    /// 构造未命中结果。
    fn miss() -> Self {
        Self {
            hit: false,
            snapshot: None,
            full: None,
        }
    }
}

/// 二维码选定结果（模式 A 主规则命中或模式 B 规则共识选定）。
#[derive(Debug, Clone, PartialEq)]
pub struct QrSelection {
    /// 选定码内容；未选定任何码时为 `None`。
    pub content: Option<String>,
    /// 模式 A 主规则是否命中（共识选定不计分，恒为 `false`）。
    pub hit: bool,
    /// 模式 A 主规则在选定码上的匹配快照；模式 B 或未选定时为 `None`。
    pub snapshot: Option<MatchSnapshot>,
    /// 选定码整段内容快照（单 `=>` 提取的匹配范围）；未选定时为 `None`。
    pub full_match: Option<MatchSnapshot>,
}

impl QrSelection {
    /// 构造未选定结果。
    fn miss() -> Self {
        Self {
            content: None,
            hit: false,
            snapshot: None,
            full_match: None,
        }
    }
}

/// 单个模板的打分明细。
#[derive(Debug, Clone, PartialEq)]
pub struct TemplateScore {
    /// 被打分的模板。
    pub template: OcrLabelTpl,
    /// 双主规则命中数：文字轨命中 +1、码轨模式 A 命中 +1。
    pub master_hit_count: u8,
    /// 文字轨主规则是否命中（标签块候选资格）。
    pub ocr_master_hit: bool,
    /// 双轨字段命中分：每字段文字轨非空 +1、码轨非空 +1。
    pub score: f64,
    /// 选定二维码内容（模式 A 命中或模式 B 共识选定）。
    pub selected_qrcode: Option<String>,
    /// 至少一轨取到非空值的规则（按规则存储顺序）。
    pub hits: Vec<OcrLabelTplRule>,
    /// 全部启用规则的字段提取明细（按规则存储顺序，未命中值为空串）。
    pub extractions: Vec<FieldExtraction>,
    /// 二维码选定结果。
    pub qr_selection: QrSelection,
    /// 文字轨主规则匹配结果。
    pub ocr_selection: OcrSelection,
}

/// 单个模板的候选打分结果：打分明细与产出该打分的标签块。
#[derive(Debug, Clone, PartialEq)]
pub struct TemplateChoice {
    /// 打分明细（块通道或全文回退通道）。
    pub score: TemplateScore,
    /// 产出该打分的标签块；全文回退时为 `None`。
    pub block: Option<LabelBlock>,
}

/// 按净化策略映射单条码明细：内容剥离不可见格式字符，类型原样保留。
///
/// 形参 `item`：条码识别明细（内容为引擎原始输出）。
#[must_use]
pub fn sanitize_qr_item(item: &QrCodeItem) -> QrCodeItem {
    QrCodeItem {
        r#type: item.r#type.clone(),
        content: sanitize_qr_content(Some(&item.content)),
    }
}

/// 为单个模板执行文字轨主规则匹配：对 OCR 全文查找首个命中。
///
/// 主规则未配置、Java 空白、文本为空、正则非法或未命中均返回未命中；
/// 命中时保留快照供各规则的文字轨提取引用。
///
/// 形参 `template`：标签模板（提供文字轨主规则）；
/// 形参 `ocr_text`：OCR 全文，可为 `None`。
#[must_use]
pub fn select_ocr(template: &OcrLabelTpl, ocr_text: Option<&str>) -> OcrSelection {
    let Some(match_rule) = template.ocr_match_rule.as_deref() else {
        return OcrSelection::miss();
    };
    if java_is_blank(match_rule) {
        return OcrSelection::miss();
    }
    let Some(text) = ocr_text.filter(|text| !text.is_empty()) else {
        return OcrSelection::miss();
    };
    let Ok(regex) = JavaRegex::compile(match_rule) else {
        return OcrSelection::miss();
    };
    match regex.find_snapshot(text) {
        Some(snapshot) => OcrSelection {
            hit: true,
            full: Some(snapshot.clone()),
            snapshot: Some(snapshot),
        },
        None => OcrSelection::miss(),
    }
}

/// 按规则的识别提取表达式从文字轨主规则快照组合字段值并做转义后处理。
///
/// 提取表达式未配置或主规则未命中时返回空串；组合结果经 Java `trim` 后交给
/// [`escape::apply`]（普通替换行先执行、日期指令最后执行）。
///
/// 形参 `rule`：模板规则（提供识别提取表达式与替换规则）；
/// 形参 `ocr_sel`：文字轨主规则匹配结果；
/// 形参 `rule_escape`：替换规则，可空；
/// 形参 `target_field`：目标字段编码（日志定位用）；
/// 形参 `tz`：epoch 换算使用的时区偏移。
#[must_use]
pub fn extract_ocr_value(
    rule: &OcrLabelTplRule,
    ocr_sel: &OcrSelection,
    rule_escape: Option<&str>,
    target_field: &str,
    tz: JavaTz,
) -> String {
    let Some(expression) = rule.ocr_expression.as_deref() else {
        return String::new();
    };
    if java_is_blank(expression) {
        return String::new();
    }
    let Some(snapshot) = ocr_sel.snapshot.as_ref() else {
        return String::new();
    };
    let composed = replace_group_refs_snapshot(expression, snapshot);
    let trimmed = java_trim(&composed);
    escape::apply(Some(trimmed), rule_escape, target_field, tz).unwrap_or_default()
}

/// 为单个模板选定二维码（模式 A 主规则优先，否则模式 B 规则共识）。
///
/// 模式 A：主规则非法视为未选定；按码列表顺序查找首个命中，命中时保存该码内容与快照。
/// 模式 B：收集启用且提取表达式非空的规则；无此类规则返回未选定；逐码检查全部规则
/// 能否按单 `=>` 单行形态提取成功，首个全命中码被选定（不计分、无快照）。
///
/// 形参 `template`：标签模板（提供码轨主规则与规则集）；
/// 形参 `qr_items`：条码识别明细列表（按识别器返回顺序）。
#[must_use]
pub fn select_qrcode(template: &OcrLabelTpl, qr_items: &[QrCodeItem]) -> QrSelection {
    if let Some(match_rule) = template.qrcode_match_rule.as_deref()
        && !java_is_blank(match_rule)
    {
        let Ok(regex) = JavaRegex::compile(match_rule) else {
            return QrSelection::miss();
        };
        for item in qr_items {
            if let Some(snapshot) = regex.find_snapshot(&item.content) {
                return QrSelection {
                    content: Some(item.content.clone()),
                    hit: true,
                    snapshot: Some(snapshot),
                    full_match: full_content_snapshot(&item.content),
                };
            }
        }
        return QrSelection::miss();
    }
    // 模式 B：启用且配置提取表达式的规则全部满足才选定。
    let consensus_rules: Vec<&OcrLabelTplRule> = template
        .rules
        .iter()
        .filter(|rule| {
            rule.enabled
                && rule
                    .qrcode_expression
                    .as_deref()
                    .is_some_and(|expression| !java_is_blank(expression))
        })
        .collect();
    if consensus_rules.is_empty() {
        return QrSelection::miss();
    }
    for item in qr_items {
        let all_hit = consensus_rules.iter().all(|rule| {
            rule.qrcode_expression
                .as_deref()
                .is_some_and(|expression| consensus_rule_hits(expression, &item.content))
        });
        if all_hit {
            return QrSelection {
                content: Some(item.content.clone()),
                hit: false,
                snapshot: None,
                full_match: full_content_snapshot(&item.content),
            };
        }
    }
    QrSelection::miss()
}

/// 判断二维码提取表达式是否非「单 `=>` 单行」形态。
///
/// `None`、Java `trim` 后含换行、无 `=>` 或含两个及以上 `=>` 均返回 `true`。
///
/// 形参 `expression`：二维码提取表达式原文，可空。
#[must_use]
pub fn is_not_single_arrow_form(expression: Option<&str>) -> bool {
    let Some(expression) = expression else {
        return true;
    };
    let trimmed = java_trim(expression);
    if trimmed.contains('\n') || trimmed.contains('\r') {
        return true;
    }
    let Some(first) = trimmed.find("=>") else {
        return true;
    };
    first != trimmed.rfind("=>").unwrap_or(first)
}

/// 模式 B 共识判定：单 `=>` 形态规则的左段正则是否在码内容中命中。
///
/// 非单 `=>` 形态或左段正则非法均视为未命中。
///
/// 形参 `expression`：二维码提取表达式（调用方保证非空白）；
/// 形参 `content`：待检查的码内容。
fn consensus_rule_hits(expression: &str, content: &str) -> bool {
    if is_not_single_arrow_form(Some(expression)) {
        return false;
    }
    let trimmed = java_trim(expression);
    let Some(separator) = trimmed.find("=>") else {
        return false;
    };
    let Ok(regex) = JavaRegex::compile(&trimmed[..separator]) else {
        return false;
    };
    regex.is_match(content)
}

/// 按规则的二维码提取表达式从选定码提取字段值并做转义后处理。
///
/// 未选定码、表达式含换行或所需主规则快照缺失时返回 `None`；单 `=>` 形态以选定码
/// 整段内容为匹配范围，其余形态以模式 A 主规则快照为分组引用来源。
///
/// 形参 `qr_expr`：二维码提取表达式（调用方保证非空白）；
/// 形参 `qr_sel`：二维码选定结果；
/// 形参 `rule_escape`：替换规则，可空；
/// 形参 `target_field`：目标字段编码（日志定位用）；
/// 形参 `tz`：epoch 换算使用的时区偏移。
#[must_use]
pub fn extract_qrcode_value(
    qr_expr: &str,
    qr_sel: &QrSelection,
    rule_escape: Option<&str>,
    target_field: &str,
    tz: JavaTz,
) -> Option<String> {
    let content = qr_sel.content.as_deref()?;
    let expression = java_trim(qr_expr);
    if expression.contains('\n') || expression.contains('\r') {
        return None;
    }
    let first = expression.find("=>");
    let last = expression.rfind("=>");
    let single_arrow = first.is_some() && first == last;
    // 非单 => 形态依赖模式 A 主规则快照引用分组；模式 B（无快照）必失败。
    if !single_arrow && qr_sel.snapshot.is_none() {
        return None;
    }
    let master = if single_arrow {
        // 单 => 形态以选定码整段内容为匹配范围；选定阶段已算好的快照优先复用。
        qr_sel
            .full_match
            .clone()
            .or_else(|| full_content_snapshot(content))
    } else {
        qr_sel.snapshot.clone()
    };
    let extracted = extract_qr_value(Some(qr_expr), master.as_ref())?;
    let trimmed = java_trim(&extracted);
    escape::apply(Some(trimmed), rule_escape, target_field, tz)
}

/// 二维码提取表达式三形态分派纯函数。
///
/// 表达式 Java `trim` 后按 `=>` 的首次/末次位置分段：无 `=>` 时整段引用主规则快照分组；
/// 单 `=>` 时左段正则对主规则整段命中文本查找，右段引用左段分组；双及以上 `=>` 时
/// 左段引用主规则分组得中间值，中间段正则对中间值查找，右段引用中间段分组。
/// 表达式为空、含换行、所需主规则快照缺失、任一分段正则非法或未命中时返回 `None`。
///
/// 形参 `qrcode_expression`：二维码提取表达式原文，可空；
/// 形参 `master`：主规则在选定码上的匹配快照（单 `=>` 形态传入整段内容快照）。
#[must_use]
pub fn extract_qr_value(
    qrcode_expression: Option<&str>,
    master: Option<&MatchSnapshot>,
) -> Option<String> {
    let expression = java_trim(qrcode_expression?);
    if expression.is_empty() || expression.contains('\n') || expression.contains('\r') {
        return None;
    }
    let first = expression.find("=>");
    let Some(first) = first else {
        // 形态一（无 =>）：整段为主规则分组引用。
        let master = master?;
        return Some(replace_group_refs_snapshot(expression, master));
    };
    let last = expression.rfind("=>").unwrap_or(first);
    if first == last {
        // 形态二（单 =>）：左正则对整段命中区查找，右段引用左正则分组。
        let master = master?;
        let left = &expression[..first];
        let right = &expression[last + 2..];
        let regex = JavaRegex::compile(left).ok()?;
        let snapshot = regex.find_snapshot(master.full())?;
        Some(replace_group_refs_snapshot(right, &snapshot))
    } else {
        // 形态三（双及以上 =>）：左段引用主表分组，中间正则二次提取，右段引用中间分组。
        let master = master?;
        let left_ref = &expression[..first];
        let middle = &expression[first + 2..last];
        let right = &expression[last + 2..];
        let middle_value = replace_group_refs_snapshot(left_ref, master);
        let regex = JavaRegex::compile(middle).ok()?;
        let snapshot = regex.find_snapshot(&middle_value)?;
        Some(replace_group_refs_snapshot(right, &snapshot))
    }
}

/// 返回选定码整段内容的匹配快照（`(?s:.*)` 命中区恒为整段内容）。
///
/// 形参 `content`：选定码内容。
fn full_content_snapshot(content: &str) -> Option<MatchSnapshot> {
    static FULL_CONTENT: OnceLock<Option<JavaRegex>> = OnceLock::new();
    FULL_CONTENT
        .get_or_init(|| JavaRegex::compile(FULL_CONTENT_PATTERN).ok())
        .as_ref()?
        .find_snapshot(content)
}

/// 对单个模板算分并逐规则产出双轨字段提取明细。
///
/// 码内容先按模板净化策略整体净化（模板覆盖优先，`None` 交调用方配置解析），
/// 再执行文字轨与码轨选定；任一主规则命中计入 `master_hit_count`，文字轨命中同时
/// 置位块候选资格。启用规则按存储顺序逐条提取，文字轨与码轨非空各计 1 分，
/// 任一轨非空即记命中规则；无论命中与否都产出一行提取明细。
///
/// 形参 `template`：标签模板；
/// 形参 `ocr_text`：OCR 全文，可为 `None`；
/// 形参 `qr_items`：条码识别明细列表（引擎原始内容）；
/// 形参 `resolve_sanitize`：按模板覆盖值解析净化策略的回调；
/// 形参 `tz`：epoch 换算使用的时区偏移。
#[must_use]
pub fn score_template(
    template: &OcrLabelTpl,
    ocr_text: Option<&str>,
    qr_items: &[QrCodeItem],
    resolve_sanitize: impl Fn(Option<bool>) -> bool,
    tz: JavaTz,
) -> TemplateScore {
    let effective_items: Vec<QrCodeItem> = if resolve_sanitize(template.qrcode_content_sanitize) {
        qr_items.iter().map(sanitize_qr_item).collect()
    } else {
        qr_items.to_vec()
    };
    let ocr_selection = select_ocr(template, ocr_text);
    let qr_selection = select_qrcode(template, &effective_items);
    let mut master_hit_count = 0u8;
    if ocr_selection.hit {
        master_hit_count += 1;
    }
    if qr_selection.hit {
        master_hit_count += 1;
    }
    let mut score = 0.0f64;
    let mut hits = Vec::new();
    let mut extractions = Vec::with_capacity(template.rules.len());
    for rule in &template.rules {
        if !rule.enabled {
            continue;
        }
        let field = rule.target_field.as_str();
        let rule_escape = rule.escape_expression.as_deref();
        // 码轨仅在配置提取表达式时参与，与文字轨命中与否无关。
        let qrcode_value = match rule.qrcode_expression.as_deref() {
            Some(expression) if !java_is_blank(expression) => {
                extract_qrcode_value(expression, &qr_selection, rule_escape, field, tz)
                    .unwrap_or_default()
            }
            _ => String::new(),
        };
        let ocr_value = extract_ocr_value(rule, &ocr_selection, rule_escape, field, tz);
        if !java_is_blank(&ocr_value) {
            score += 1.0;
        }
        if !java_is_blank(&qrcode_value) {
            score += 1.0;
        }
        if !java_is_blank(&ocr_value) || !java_is_blank(&qrcode_value) {
            hits.push(rule.clone());
        }
        extractions.push(FieldExtraction::new(field, ocr_value, Some(&qrcode_value)));
    }
    TemplateScore {
        template: template.clone(),
        master_hit_count,
        ocr_master_hit: ocr_selection.hit,
        score,
        selected_qrcode: qr_selection.content.clone(),
        hits,
        extractions,
        qr_selection,
        ocr_selection,
    }
}

/// 为单个模板产出候选打分：优先取文字轨主规则命中的标签块中分数最高者。
///
/// 全文通道先行打分，块通道无文字轨命中时回退全文；块内分数并列取包围盒面积大者
/// （更接近完整标签，避免碎片块抢占）。
///
/// 形参 `template`：标签模板；
/// 形参 `ocr_text`：OCR 全文（全文回退通道）；
/// 形参 `blocks`：聚类后的标签块列表（块通道）；
/// 形参 `block_texts`：与 `blocks` 同序的块文本（缺失时回退块自带文本）；
/// 形参 `all_qr_items`：全量条码项（全文通道）；
/// 形参 `block_qr_items`：与 `blocks` 同序的块内条码项；
/// 形参 `resolve_sanitize`：净化策略解析回调；
/// 形参 `tz`：epoch 换算使用的时区偏移。
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn choose_template_candidate(
    template: &OcrLabelTpl,
    ocr_text: Option<&str>,
    blocks: &[LabelBlock],
    block_texts: &[String],
    all_qr_items: &[QrCodeItem],
    block_qr_items: &[Vec<QrCodeItem>],
    resolve_sanitize: impl Fn(Option<bool>) -> bool,
    tz: JavaTz,
) -> TemplateChoice {
    let full = score_template(template, ocr_text, all_qr_items, &resolve_sanitize, tz);
    let mut best_block: Option<(LabelBlock, TemplateScore)> = None;
    for (index, block) in blocks.iter().enumerate() {
        let text = block_texts
            .get(index)
            .map_or(block.text.as_str(), String::as_str);
        let qr_items: &[QrCodeItem] = block_qr_items.get(index).map_or(&[], Vec::as_slice);
        let score = score_template(template, Some(text), qr_items, &resolve_sanitize, tz);
        // 仅文字轨主规则命中的块参与候选：未命中说明该块无法承载模板文字锚点。
        if !score.ocr_master_hit {
            continue;
        }
        let better = best_block.as_ref().is_none_or(|(best_block, best_score)| {
            score.score > best_score.score
                || (score.score == best_score.score && block.area() > best_block.area())
        });
        if better {
            best_block = Some((block.clone(), score));
        }
    }
    match best_block {
        Some((block, score)) => TemplateChoice {
            score,
            block: Some(block),
        },
        // 逐模板全文回退：主规则跨块或聚类把标签拆开时保持全文匹配语义。
        None => TemplateChoice {
            score: full,
            block: None,
        },
    }
}

/// 模板优劣比较（三键排序，严格优于才返回 `true`）。
///
/// 双主规则命中数多者优先，其次双轨字段命中分高者优先，再按模板 priority 数值小者优先。
///
/// 形参 `current`：当前候选打分明细；
/// 形参 `best`：当前最优打分明细。
#[must_use]
pub fn beats(current: &TemplateScore, best: &TemplateScore) -> bool {
    if current.master_hit_count != best.master_hit_count {
        return current.master_hit_count > best.master_hit_count;
    }
    if current.score != best.score {
        return current.score > best.score;
    }
    current.template.priority < best.template.priority
}

/// 遍历启用模板选出最优命中模板及其候选标签块。
///
/// 粗筛锚点达标模板组成候选集，空候选回退全量精排；标签块聚类后，命中任意模板锚点
/// 且有图片路径与正宽高的块调用精识别回调（失败或空白回退首遍文本）；逐候选模板
/// 执行全文与块通道打分，仅双主规则至少命中一次（`master_hit_count > 0`）的模板参与
/// 归约，三键排序取最优。实现保持串行，结果与候选顺序确定。
///
/// 形参 `image_path`：识别图片路径，可为 `None`（不触发块精识别）；
/// 形参 `ocr_text`：OCR 全文，可为 `None`；
/// 形参 `blocks`：OCR 结构化文本块列表；
/// 形参 `barcodes`：条码识别明细列表（函数内仅取矩阵码）；
/// 形参 `templates`：启用模板池；
/// 形参 `refine`：标签块裁剪重识别回调，返回空白或 `None` 时回退首遍文本；
/// 形参 `resolve_sanitize`：净化策略解析回调；
/// 形参 `tz`：epoch 换算使用的时区偏移。
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn pick_best_template(
    image_path: Option<&str>,
    ocr_text: Option<&str>,
    blocks: &[OcrTextBlock],
    barcodes: &[Barcode],
    templates: &[OcrLabelTpl],
    refine: &mut dyn FnMut(&LabelBlock) -> Option<String>,
    resolve_sanitize: impl Fn(Option<bool>) -> bool,
    tz: JavaTz,
) -> Option<TemplateChoice> {
    if templates.is_empty() {
        return None;
    }
    // 粗筛缩减候选集；空候选回退全量精排，避免极端错字导致全部锚点 miss 时漏识别。
    let candidates = match ocr_text {
        Some(text) if !text.is_empty() => prefilter_candidates(templates, text),
        _ => Vec::new(),
    };
    let candidates = if candidates.is_empty() {
        templates.to_vec()
    } else {
        candidates
    };
    let label_blocks = cluster(blocks);
    let mut block_texts = Vec::with_capacity(label_blocks.len());
    for block in &label_blocks {
        let refinable = image_path.is_some()
            && block.width > 0
            && block.height > 0
            && has_usable_anchor(block, templates);
        let text = if refinable {
            // 空白精识别结果与失败同义，保留首遍块文本。
            refine(block)
                .filter(|text| !java_is_blank(text))
                .unwrap_or_else(|| block.text.clone())
        } else {
            block.text.clone()
        };
        block_texts.push(text);
    }
    // 码轨仅收矩阵码：一维码不参与二维码选定与提取。
    let matrix_barcodes = matrix_only(barcodes);
    let all_qr_items = qr_items_of(&matrix_barcodes);
    let block_qr_items = qr_items_by_block(&label_blocks, &matrix_barcodes);
    let mut best: Option<TemplateChoice> = None;
    for template in &candidates {
        let current = choose_template_candidate(
            template,
            ocr_text,
            &label_blocks,
            &block_texts,
            &all_qr_items,
            &block_qr_items,
            &resolve_sanitize,
            tz,
        );
        if current.score.master_hit_count == 0 {
            continue;
        }
        if best
            .as_ref()
            .is_none_or(|best| beats(&current.score, &best.score))
        {
            best = Some(current);
        }
    }
    best
}

/// 判断标签块是否含可用于触发裁剪重识别的字面量锚点。
///
/// 任一模板的文字轨主规则非空白、字面量锚点达到最小长度、且锚点 bigram 在块文本中的
/// 包含系数达到粗筛阈值即视为可用；无可用锚点返回 `false`（非标签文本区域不触发重识别）。
///
/// 形参 `block`：标签块（提供待判定文本）；
/// 形参 `templates`：启用模板池（提供各模板主规则）。
#[must_use]
pub fn has_usable_anchor(block: &LabelBlock, templates: &[OcrLabelTpl]) -> bool {
    let text_grams = n_grams(Some(&block.text), DEFAULT_NGRAM_N, false);
    templates.iter().any(|template| {
        let Some(match_rule) = template.ocr_match_rule.as_deref() else {
            return false;
        };
        if java_is_blank(match_rule) {
            return false;
        }
        let anchor = extract_literal_anchor(match_rule);
        if anchor.encode_utf16().count() < MIN_ANCHOR_LEN {
            return false;
        }
        let anchor_grams = n_grams(Some(&anchor), DEFAULT_NGRAM_N, false);
        n_gram_containment_sets(&text_grams, &anchor_grams) >= PREFILTER_THRESHOLD
    })
}

/// 对命中模板的关联供应商按「标识命中 → 特征命中 → 优先级升序」稳定排序。
///
/// 标识命中为 OCR 全文忽略大小写包含 identifier，特征命中为 feature_rule 正则 find；
/// 非法特征正则视为未命中；priority 空值排末位。排序后过滤禁用供应商与缺失供应商
/// 实体的关联，保留全部启用候选。
///
/// 形参 `sup_rels`：模板关联供应商记录；
/// 形参 `ocr_text`：OCR 全文。
#[must_use]
pub fn rank_sups(sup_rels: &[OcrLabelTplSup], ocr_text: &str) -> Vec<OcrLabelSup> {
    let text_lower = to_lower_root(ocr_text);
    let mut ranked: Vec<(&OcrLabelTplSup, bool, bool)> = sup_rels
        .iter()
        .map(|rel| {
            let id_hit = rel.identifier.as_deref().is_some_and(|identifier| {
                !java_is_blank(identifier) && text_lower.contains(&to_lower_root(identifier))
            });
            let feature_hit = rel.feature_rule.as_deref().is_some_and(|rule| {
                !java_is_blank(rule)
                    && JavaRegex::compile(rule).is_ok_and(|regex| regex.is_match(ocr_text))
            });
            (rel, id_hit, feature_hit)
        })
        .collect();
    // 稳定排序：三键相同保持关联输入顺序。
    ranked.sort_by_key(|(rel, id_hit, feature_hit)| {
        (!*id_hit, !*feature_hit, rel.priority.unwrap_or(i32::MAX))
    });
    ranked
        .into_iter()
        .filter_map(|(rel, _, _)| rel.sup.as_ref().filter(|sup| sup.enabled).cloned())
        .collect()
}

/// 供应商物料反查回调：按启用供应商编码集合与供应商物料编码查询映射。
pub type MtrlLookup<'a> =
    dyn FnMut(&BTreeSet<String>, &str) -> Result<Vec<OcrLabelSupMtrl>, AppError> + 'a;

/// 从字段提取明细的供应商物料编码在启用供应商范围内反查本系统物料编码。
///
/// 候选值按「码轨值优先、文字轨值其次」去重保序；供应商范围取模板关联中启用且编码
/// 非空者（排序去重）。按候选顺序调用反查回调，首个非空结果映射为物料匹配列表；
/// 无候选/无启用供应商立即返回空列表，反查异常记警告并返回空列表。
///
/// 形参 `template`：命中模板（提供供应商范围）；
/// 形参 `fields`：字段提取明细列表；
/// 形参 `lookup`：按供应商编码集合与供应商物料编码反查的回调。
#[must_use]
pub fn resolve_mtrl_matches(
    template: &OcrLabelTpl,
    fields: &[FieldExtraction],
    lookup: &mut MtrlLookup<'_>,
) -> Vec<MtrlMatch> {
    let mut candidates: Vec<String> = Vec::new();
    for field in fields {
        if field.target_field != "sup_mtrl_code" {
            continue;
        }
        if !java_is_blank(&field.qrcode_value) && !candidates.contains(&field.qrcode_value) {
            candidates.push(field.qrcode_value.clone());
        }
        if let Some(ocr_value) = field
            .ocr_value
            .as_deref()
            .filter(|value| !java_is_blank(value))
            && !candidates.iter().any(|candidate| candidate == ocr_value)
        {
            candidates.push(ocr_value.to_owned());
        }
    }
    if candidates.is_empty() {
        return Vec::new();
    }
    let mut sup_codes: BTreeSet<String> = BTreeSet::new();
    for rel in &template.sups {
        if let Some(sup) = rel.sup.as_ref()
            && sup.enabled
            && !java_is_blank(&sup.code)
        {
            sup_codes.insert(sup.code.clone());
        }
    }
    if sup_codes.is_empty() {
        return Vec::new();
    }
    for candidate in &candidates {
        match lookup(&sup_codes, candidate) {
            Ok(matches) if !matches.is_empty() => {
                return matches
                    .into_iter()
                    .map(|item| MtrlMatch {
                        sup_code: item.sup_code,
                        sup_mtrl_code: item.sup_mtrl_code,
                        mtrl_code: item.mtrl_code,
                    })
                    .collect();
            }
            // 当前候选无结果时继续下一个候选（码轨无果回退文字轨）。
            Ok(_) => {}
            Err(error) => {
                warn!("物料编码反查失败(supMtrlCode={candidate}, supCodes={sup_codes:?}): {error}");
                return Vec::new();
            }
        }
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::BTreeSet;

    use super::{
        FULL_CONTENT_PATTERN, beats, choose_template_candidate, extract_qr_value,
        extract_qrcode_value, has_usable_anchor, is_not_single_arrow_form, pick_best_template,
        rank_sups, resolve_mtrl_matches, sanitize_qr_item, score_template, select_qrcode,
    };
    use crate::error::{AppError, BusinessCode};
    use crate::javacompat::datetime::JavaTz;
    use crate::javacompat::regex::{JavaRegex, MatchSnapshot};
    use crate::model::label::{
        OcrLabelSup, OcrLabelSupMtrl, OcrLabelTpl, OcrLabelTplRule, OcrLabelTplSup,
    };
    use crate::model::ocr::{Barcode, FieldExtraction, MtrlMatch, QrCodeItem};
    use crate::rule::anchor::{extract_literal_anchor, prefilter_candidates};
    use crate::rule::block::{LabelBlock, OcrTextBlock};

    /// 东八区时区偏移，日期指令测试统一使用。
    fn tz8() -> JavaTz {
        JavaTz {
            offset_seconds: 8 * 3600,
        }
    }

    /// 构造模板规则：仅覆盖断言关心的字段，审计列使用固定占位。
    fn rule(
        id: i64,
        target_field: &str,
        ocr_expression: Option<&str>,
        escape_expression: Option<&str>,
        qrcode_expression: Option<&str>,
    ) -> OcrLabelTplRule {
        OcrLabelTplRule {
            id,
            template_id: 1,
            target_field: target_field.to_owned(),
            ocr_expression: ocr_expression.map(str::to_owned),
            escape_expression: escape_expression.map(str::to_owned),
            qrcode_expression: qrcode_expression.map(str::to_owned),
            enabled: true,
            remark: None,
            created_by: "system".to_owned(),
            created_at: "2026-12-21 10:00:00".to_owned(),
            updated_by: "system".to_owned(),
            updated_at: "2026-12-21 10:00:00".to_owned(),
        }
    }

    /// 构造标签模板：主规则与供应商关联由用例按需覆盖。
    fn template(code: &str, priority: i32, rules: Vec<OcrLabelTplRule>) -> OcrLabelTpl {
        OcrLabelTpl {
            id: 1,
            code: code.to_owned(),
            name: code.to_owned(),
            image_path: None,
            priority,
            enabled: true,
            ocr_match_rule: None,
            qrcode_match_rule: None,
            qrcode_content_sanitize: None,
            remark: None,
            created_by: "system".to_owned(),
            created_at: "2026-12-21 10:00:00".to_owned(),
            updated_by: "system".to_owned(),
            updated_at: "2026-12-21 10:00:00".to_owned(),
            rules,
            sups: Vec::new(),
        }
    }

    /// 构造供应商实体。
    fn sup(code: &str, name: &str, enabled: bool) -> OcrLabelSup {
        OcrLabelSup {
            id: 1,
            code: code.to_owned(),
            name: name.to_owned(),
            enabled,
            remark: None,
            created_by: "system".to_owned(),
            created_at: "2026-12-21 10:00:00".to_owned(),
            updated_by: "system".to_owned(),
            updated_at: "2026-12-21 10:00:00".to_owned(),
        }
    }

    /// 构造模板-供应商关联，供应商实体随关联携带。
    fn rel(
        sup: OcrLabelSup,
        identifier: Option<&str>,
        feature_rule: Option<&str>,
        priority: Option<i32>,
    ) -> OcrLabelTplSup {
        OcrLabelTplSup {
            id: 1,
            template_id: 1,
            sup_id: sup.id,
            priority,
            identifier: identifier.map(str::to_owned),
            feature_rule: feature_rule.map(str::to_owned),
            sup: Some(sup),
            remark: None,
            created_by: "system".to_owned(),
            created_at: "2026-12-21 10:00:00".to_owned(),
            updated_by: "system".to_owned(),
            updated_at: "2026-12-21 10:00:00".to_owned(),
        }
    }

    /// 构造供应商物料映射实体。
    fn mtrl_of(sup_code: &str, sup_mtrl_code: &str, mtrl_code: &str) -> OcrLabelSupMtrl {
        OcrLabelSupMtrl {
            id: 1,
            sup_id: 1,
            sup_code: sup_code.to_owned(),
            sup_name: String::new(),
            sup_mtrl_code: sup_mtrl_code.to_owned(),
            mtrl_code: mtrl_code.to_owned(),
            remark: None,
            created_by: "system".to_owned(),
            created_at: "2026-12-21 10:00:00".to_owned(),
            updated_by: "system".to_owned(),
            updated_at: "2026-12-21 10:00:00".to_owned(),
        }
    }

    /// 构造矩阵码条目。
    fn qr_item(content: &str) -> QrCodeItem {
        QrCodeItem {
            r#type: "QR_CODE".to_owned(),
            content: content.to_owned(),
        }
    }

    /// 构造无位置信息的条码明细。
    fn barcode(content: &str) -> Barcode {
        Barcode {
            r#type: "QR_CODE".to_owned(),
            content: content.to_owned(),
            matrix: true,
            bbox: None,
        }
    }

    /// 构造标签块（坐标与文本由用例给定）。
    fn block(text: &str, x: i32, y: i32, width: i32, height: i32) -> LabelBlock {
        LabelBlock {
            x,
            y,
            width,
            height,
            text: text.to_owned(),
            line_indices: vec![0],
        }
    }

    /// 构造单行 OCR 文本框。
    fn line(text: &str) -> OcrTextBlock {
        OcrTextBlock {
            text: text.to_owned(),
            x: 0,
            y: 0,
            width: 100,
            height: 24,
            confidence: 0.9,
        }
    }

    /// 以主规则与文本构造首个匹配快照。
    fn master(pattern: &str, text: &str) -> MatchSnapshot {
        JavaRegex::compile(pattern)
            .expect("pattern compiles")
            .find_snapshot(text)
            .expect("match exists")
    }

    #[test]
    fn should_score_template_with_both_master_rules_and_double_track() {
        let mut disabled = rule(3, "ignored", Some("$b"), None, Some("$1"));
        disabled.enabled = false;
        let mut tpl = template(
            "TPL-A",
            0,
            vec![
                rule(1, "batch", Some("$b"), None, None),
                rule(2, "sn", None, None, Some("$1")),
                disabled,
            ],
        );
        tpl.ocr_match_rule = Some("批号[：:]\\s*(?<b>\\S+)".to_owned());
        tpl.qrcode_match_rule = Some("SN:(\\w+)".to_owned());

        let score = score_template(
            &tpl,
            Some("批号：BN01"),
            &[qr_item("SN:ABC123")],
            |_| false,
            tz8(),
        );
        assert_eq!(score.master_hit_count, 2);
        assert!(score.ocr_master_hit);
        assert_eq!(score.score, 2.0);
        assert_eq!(score.selected_qrcode.as_deref(), Some("SN:ABC123"));
        assert!(score.qr_selection.hit);
        assert_eq!(
            score
                .qr_selection
                .snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.group(1)),
            Some("ABC123")
        );
        // 禁用规则跳过，命中与提取行按规则存储顺序产出。
        assert_eq!(
            score.hits.iter().map(|rule| rule.id).collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(score.extractions.len(), 2);
        assert_eq!(score.extractions[0].target_field, "batch");
        assert_eq!(score.extractions[0].ocr_value.as_deref(), Some("BN01"));
        assert_eq!(score.extractions[0].qrcode_value, "");
        assert_eq!(score.extractions[1].target_field, "sn");
        assert_eq!(score.extractions[1].ocr_value.as_deref(), Some(""));
        assert_eq!(score.extractions[1].qrcode_value, "ABC123");

        // 模式 B 共识选定不计主规则命中：仅文字轨命中计 1，字段双轨各计分。
        let mut mode_b = template(
            "TPL-B",
            0,
            vec![
                rule(1, "sn", None, None, Some("SN:(\\w+)=>$1")),
                rule(2, "lot", None, None, Some("LOT:(\\w+)=>$1")),
                rule(3, "batch", Some("$1"), None, None),
            ],
        );
        mode_b.ocr_match_rule = Some("批号[：:]\\s*(\\S+)".to_owned());
        let score = score_template(
            &mode_b,
            Some("批号：BN01"),
            &[qr_item("SN:AAA LOT:BBB")],
            |_| false,
            tz8(),
        );
        assert_eq!(score.master_hit_count, 1);
        assert!(!score.qr_selection.hit);
        assert_eq!(score.selected_qrcode.as_deref(), Some("SN:AAA LOT:BBB"));
        assert_eq!(score.score, 3.0);

        // 字段未命中仍产出空值提取行，便于界面按规则行渲染完整字段清单。
        let mut miss = template(
            "TPL-MISS",
            0,
            vec![rule(1, "batch", Some("$1"), None, None)],
        );
        miss.ocr_match_rule = Some("批号[：:]\\s*(\\S+)".to_owned());
        let score = score_template(&miss, Some("无关文本"), &[], |_| false, tz8());
        assert_eq!(score.master_hit_count, 0);
        assert_eq!(score.score, 0.0);
        assert_eq!(score.extractions.len(), 1);
        assert_eq!(score.extractions[0].ocr_value.as_deref(), Some(""));
        assert!(score.hits.is_empty());
    }

    #[test]
    fn should_sanitize_qr_content_by_template_policy() {
        let item = QrCodeItem {
            r#type: "QR_CODE".to_owned(),
            content: "\u{001C}SN:ABC123".to_owned(),
        };
        let sanitized = sanitize_qr_item(&item);
        assert_eq!(sanitized.content, "SN:ABC123");
        assert_eq!(sanitized.r#type, "QR_CODE");

        let mut tpl = template(
            "TPL-SANITIZE",
            0,
            vec![rule(1, "sn", None, None, Some("$1"))],
        );
        tpl.qrcode_match_rule = Some("^SN:(\\w+)".to_owned());
        tpl.qrcode_content_sanitize = Some(true);
        let with_policy = score_template(
            &tpl,
            None,
            std::slice::from_ref(&item),
            |flag| flag.unwrap_or(false),
            tz8(),
        );
        assert_eq!(with_policy.selected_qrcode.as_deref(), Some("SN:ABC123"));
        assert_eq!(with_policy.master_hit_count, 1);
        assert_eq!(with_policy.extractions[0].qrcode_value, "ABC123");

        // RAW 策略原样透传：`^SN:` 锚定对前导控制字符必不命中。
        let raw = score_template(&tpl, None, &[item], |_| false, tz8());
        assert_eq!(raw.selected_qrcode, None);
        assert_eq!(raw.master_hit_count, 0);
    }

    #[test]
    fn should_select_qrcode_by_mode_a_and_mode_b_consensus() {
        // 模式 A 按 items 顺序取首个命中；快照与整段匹配快照同时保留。
        let mut mode_a = template("TPL-A", 0, Vec::new());
        mode_a.qrcode_match_rule = Some("SN:(\\w+)".to_owned());
        let selection = select_qrcode(
            &mode_a,
            &[qr_item("MISC"), qr_item("SN:ABC"), qr_item("SN:DEF")],
        );
        assert!(selection.hit);
        assert_eq!(selection.content.as_deref(), Some("SN:ABC"));
        assert_eq!(
            selection
                .snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.group(1)),
            Some("ABC")
        );
        assert_eq!(
            selection.full_match.as_ref().map(MatchSnapshot::full),
            Some("SN:ABC")
        );

        // 非法主规则与全未命中均视为未选定。
        mode_a.qrcode_match_rule = Some("(".to_owned());
        let selection = select_qrcode(&mode_a, &[qr_item("SN:ABC")]);
        assert!(!selection.hit);
        assert_eq!(selection.content, None);
        assert_eq!(selection.snapshot, None);
        mode_a.qrcode_match_rule = Some("SN:(\\w+)".to_owned());
        assert_eq!(select_qrcode(&mode_a, &[qr_item("MISC")]).content, None);

        // 模式 B：启用且配置提取表达式的规则全部满足才选定，hit=false。
        let mode_b = template(
            "TPL-B",
            0,
            vec![
                rule(1, "sn", None, None, Some("SN:(\\w+)=>$1")),
                rule(2, "lot", None, None, Some("LOT:(\\w+)=>$1")),
            ],
        );
        let selection = select_qrcode(&mode_b, &[qr_item("MISC"), qr_item("SN:AAA LOT:BBB")]);
        assert_eq!(selection.content.as_deref(), Some("SN:AAA LOT:BBB"));
        assert!(!selection.hit);
        assert_eq!(selection.snapshot, None);

        // 任一规则非单 => 单行形态（无箭头/多行/双箭头）或左正则非法 → 共识失败。
        let mut disabled = rule(2, "lot", None, None, Some("LOT:(\\w+)=>$1"));
        disabled.enabled = false;
        let failing_cases = [
            vec![rule(1, "sn", None, None, Some("$1"))],
            vec![rule(1, "sn", None, None, Some("SN:(\\w+)\n=>$1"))],
            vec![rule(1, "sn", None, None, Some("$1=>\\d=>$1"))],
            vec![rule(1, "sn", None, None, Some("(=>$1"))],
            vec![
                rule(1, "sn", None, None, Some("SN:(\\w+)=>$1")),
                rule(2, "lot", None, None, Some("LOT:(\\w+)=>$1")),
            ],
        ];
        for rules in failing_cases {
            let tpl = template("TPL-FAIL", 0, rules);
            assert_eq!(select_qrcode(&tpl, &[qr_item("SN:ABC")]).content, None);
        }
        // 禁用规则不参与共识：唯一启用的单 => 规则命中即选定。
        let tpl = template(
            "TPL-DISABLED",
            0,
            vec![rule(1, "sn", None, None, Some("SN:(\\w+)=>$1")), disabled],
        );
        assert_eq!(
            select_qrcode(&tpl, &[qr_item("SN:ABC")]).content.as_deref(),
            Some("SN:ABC")
        );

        // 单 => 形态判定覆盖 null/单行/多行/无箭头/双箭头。
        assert!(is_not_single_arrow_form(None));
        assert!(is_not_single_arrow_form(Some("AB")));
        assert!(is_not_single_arrow_form(Some("A=>B=>C")));
        assert!(is_not_single_arrow_form(Some("A\nB=>C")));
        assert!(!is_not_single_arrow_form(Some("A=>B")));
    }

    #[test]
    fn should_extract_three_qrcode_expression_forms() {
        assert_eq!(FULL_CONTENT_PATTERN, "(?s:.*)");
        let snapshot = master("SN:(\\w+)", "SN:ABC123");
        // 无 =>：引用主规则快照分组；master 缺失失败。
        assert_eq!(
            extract_qr_value(Some("$1"), Some(&snapshot)).as_deref(),
            Some("ABC123")
        );
        assert_eq!(
            extract_qr_value(Some("$0"), Some(&snapshot)).as_deref(),
            Some("SN:ABC123")
        );
        assert_eq!(extract_qr_value(Some("$1"), None), None);

        // 单 =>：左正则对整段命中区 find，右段引用左正则分组。
        let full = master(FULL_CONTENT_PATTERN, "SN:XYZ");
        assert_eq!(
            extract_qr_value(Some("([A-Z]{3})=>prefix-$1"), Some(&full)).as_deref(),
            Some("prefix-XYZ")
        );
        assert_eq!(extract_qr_value(Some("(\\d+)=>$1"), Some(&full)), None);
        assert_eq!(extract_qr_value(Some("([A-Z]{3})=>$1"), None), None);

        // 双 =>：左段引用主表分组得中间值，中间正则二次提取。
        let eight = master("SN:(\\d{8})", "SN:20240115");
        assert_eq!(
            extract_qr_value(Some("$1=>\\d{4}(\\d{4})=>$1"), Some(&eight)).as_deref(),
            Some("0115")
        );
        assert_eq!(
            extract_qr_value(Some("$1=>(=>$1"), Some(&eight)),
            None,
            "非法中间正则返回 None"
        );
        assert_eq!(extract_qr_value(Some("$1=>\\d{4}(\\d{4})=>$1"), None), None);

        // 多行/空白/null 表达式失败；单 => 整段范围跨行可用。
        assert_eq!(extract_qr_value(Some("$1\nX=>Y"), Some(&snapshot)), None);
        assert_eq!(extract_qr_value(Some("   "), Some(&snapshot)), None);
        assert_eq!(extract_qr_value(None, Some(&snapshot)), None);
        let multiline = master(FULL_CONTENT_PATTERN, "SN:A\nB");
        assert_eq!(
            extract_qr_value(Some("(?s)SN:(.*)=>[$1]"), Some(&multiline)).as_deref(),
            Some("[A\nB]")
        );

        // 运行时提取：模式 B 单 => 无主表快照也可提取；非单 => 无快照失败。
        let mode_b = template(
            "TPL-B",
            0,
            vec![rule(1, "sn", None, None, Some("SN:(\\w+)=>$1"))],
        );
        let selection = select_qrcode(&mode_b, &[qr_item("SN:ABC")]);
        assert_eq!(
            extract_qrcode_value("SN:(\\w+)=>__$1", &selection, None, "sn", tz8()).as_deref(),
            Some("__ABC")
        );
        assert_eq!(
            extract_qrcode_value("$1", &selection, None, "sn", tz8()),
            None
        );

        // 模式 A 单 => 对选定码内容提取，并应用转义后处理。
        let mut mode_a = template("TPL-A", 0, Vec::new());
        mode_a.qrcode_match_rule = Some("SN:(\\S+)".to_owned());
        let selection = select_qrcode(&mode_a, &[qr_item("SN:2O24-O1-15")]);
        assert_eq!(
            extract_qrcode_value("$1", &selection, Some("O=>0"), "sn", tz8()).as_deref(),
            Some("2024-01-15")
        );
        assert_eq!(
            extract_qrcode_value("$1\nSN:(\\w+)=>$1", &selection, None, "sn", tz8()),
            None
        );
    }

    #[test]
    fn should_prefer_master_hits_then_score_then_priority() {
        // 双主规则都命中的模板即使字段分更低，也优先于单主规则高分的模板。
        let mut double = template(
            "TPL-DOUBLE",
            5,
            vec![rule(1, "sn", None, None, Some("LOT:(\\w+)=>$1"))],
        );
        double.ocr_match_rule = Some("批号[：:]\\s*(\\S+)".to_owned());
        double.qrcode_match_rule = Some("SN:(\\w+)".to_owned());
        let mut single = template(
            "TPL-SINGLE",
            0,
            vec![rule(1, "batch", Some("$1"), None, None)],
        );
        single.ocr_match_rule = Some("批号[：:]\\s*(\\S+)".to_owned());
        let mut skip_refine = |_: &LabelBlock| -> Option<String> { None };
        let choice = pick_best_template(
            None,
            Some("批号：BN01"),
            &[],
            &[barcode("SN:MISC")],
            &[single.clone(), double.clone()],
            &mut skip_refine,
            |_| false,
            tz8(),
        )
        .expect("double master template wins");
        assert_eq!(choice.score.template.code, "TPL-DOUBLE");
        assert_eq!(choice.score.master_hit_count, 2);
        assert_eq!(choice.score.score, 0.0);

        // 命中数与分数并列时按 priority 数值升序；beats 只在严格更优时返回 true。
        let mut high = template(
            "TPL-HIGH",
            10,
            vec![rule(1, "batch", Some("$1"), None, None)],
        );
        high.ocr_match_rule = Some("批号[：:]\\s*(\\S+)".to_owned());
        let mut low = template("TPL-LOW", 1, vec![rule(1, "batch", Some("$1"), None, None)]);
        low.ocr_match_rule = Some("批号[：:]\\s*(\\S+)".to_owned());
        let high_score = score_template(&high, Some("批号：BN01"), &[], |_| false, tz8());
        let low_score = score_template(&low, Some("批号：BN01"), &[], |_| false, tz8());
        assert!(beats(&low_score, &high_score));
        assert!(!beats(&high_score, &low_score));
        assert!(!beats(&low_score, &low_score));
        let choice = pick_best_template(
            None,
            Some("批号：BN01"),
            &[],
            &[],
            &[high, low],
            &mut skip_refine,
            |_| false,
            tz8(),
        )
        .expect("lower priority wins tie");
        assert_eq!(choice.score.template.code, "TPL-LOW");

        // 无启用模板时直接返回 None。
        assert!(
            pick_best_template(
                None,
                Some("批号：BN01"),
                &[],
                &[],
                &[],
                &mut skip_refine,
                |_| false,
                tz8(),
            )
            .is_none()
        );
    }

    #[test]
    fn should_choose_block_candidate_and_fallback_full_text() {
        let mut tpl = template("TPL-A", 0, vec![rule(1, "batch", Some("$1"), None, None)]);
        tpl.ocr_match_rule = Some("批号[：:]\\s*(\\S+)".to_owned());

        // 块分数并列取包围盒面积大者（更接近完整标签）。
        let blocks = vec![
            block("批号：A1", 0, 0, 100, 24),
            block("批号：B2", 200, 0, 200, 100),
        ];
        let texts = vec!["批号：A1".to_owned(), "批号：B2".to_owned()];
        let choice = choose_template_candidate(
            &tpl,
            Some("批号：FULL"),
            &blocks,
            &texts,
            &[],
            &[Vec::new(), Vec::new()],
            |_| false,
            tz8(),
        );
        assert_eq!(
            choice.block.as_ref().map(|block| block.text.as_str()),
            Some("批号：B2")
        );
        assert_eq!(choice.score.extractions[0].ocr_value.as_deref(), Some("B2"));

        // 块通道命中优先于全文通道。
        let single = vec![block("批号：BLOCK", 0, 0, 100, 24)];
        let choice = choose_template_candidate(
            &tpl,
            Some("批号：FULL"),
            &single,
            &["批号：BLOCK".to_owned()],
            &[],
            &[Vec::new()],
            |_| false,
            tz8(),
        );
        assert_eq!(
            choice.block.as_ref().map(|block| block.text.as_str()),
            Some("批号：BLOCK")
        );
        assert_eq!(
            choice.score.extractions[0].ocr_value.as_deref(),
            Some("BLOCK")
        );

        // 无块命中文字轨主规则 -> 逐模板回退全文通道。
        let no_hit = vec![block("无关", 0, 0, 100, 24)];
        let choice = choose_template_candidate(
            &tpl,
            Some("批号：FULL"),
            &no_hit,
            &["无关".to_owned()],
            &[],
            &[Vec::new()],
            |_| false,
            tz8(),
        );
        assert_eq!(choice.block, None);
        assert_eq!(
            choice.score.extractions[0].ocr_value.as_deref(),
            Some("FULL")
        );

        // 仅码轨命中的块不参与块候选（ocr_master_hit=false），仍回退全文。
        let mut qr_only = template("TPL-QR", 0, Vec::new());
        qr_only.qrcode_match_rule = Some("SN:(\\w+)".to_owned());
        let choice = choose_template_candidate(
            &qr_only,
            Some("任意"),
            &single,
            &["批号：BLOCK".to_owned()],
            &[qr_item("SN:ABC")],
            &[vec![qr_item("SN:ABC")]],
            |_| false,
            tz8(),
        );
        assert_eq!(choice.block, None);
        assert_eq!(choice.score.master_hit_count, 1);

        // pick_best_template：粗筛保留纯码轨模板并凭码轨命中胜出。
        let mut text_tpl = template("TPL-TEXT", 0, Vec::new());
        text_tpl.ocr_match_rule = Some("批号[：:]\\s*(\\S+)".to_owned());
        let mut qr_tpl = template("TPL-QR", 1, vec![rule(1, "sn", None, None, Some("$1"))]);
        qr_tpl.qrcode_match_rule = Some("SN:(\\w+)".to_owned());
        let mut refine_calls = 0;
        let mut skip_refine = |_: &LabelBlock| {
            refine_calls += 1;
            None
        };
        let choice = pick_best_template(
            None,
            Some("随便文本"),
            &[],
            &[barcode("SN:ABC")],
            &[text_tpl, qr_tpl],
            &mut skip_refine,
            |_| false,
            tz8(),
        )
        .expect("qualified template exists");
        assert_eq!(choice.score.template.code, "TPL-QR");
        assert_eq!(choice.block, None);
        assert_eq!(choice.score.selected_qrcode.as_deref(), Some("SN:ABC"));
        assert_eq!(refine_calls, 0);

        // 空候选回退全量精排：最长字面量锚点 "ZZZZ" 不在全文中（粗筛候选为空），
        // 但可选前缀规则对全文 "ABC" 仍命中；删除回退分支时本断言将拿不到模板。
        let mut fallback = template(
            "TPL-FALLBACK",
            0,
            vec![rule(1, "code", Some("$0"), None, None)],
        );
        fallback.ocr_match_rule = Some("(?:ZZZZ)?ABC".to_owned());
        assert_eq!(extract_literal_anchor("(?:ZZZZ)?ABC"), "ZZZZ");
        assert!(prefilter_candidates(std::slice::from_ref(&fallback), "ABC").is_empty());
        let choice = pick_best_template(
            None,
            Some("ABC"),
            &[],
            &[],
            std::slice::from_ref(&fallback),
            &mut |_: &LabelBlock| None,
            |_| false,
            tz8(),
        )
        .expect("fallback candidate matches");
        assert_eq!(choice.score.template.code, "TPL-FALLBACK");
        assert_eq!(
            choice.score.extractions[0].ocr_value.as_deref(),
            Some("ABC")
        );

        // OCR 全文为 None/空串时候选集恒为空 -> 回退全量，纯码轨模板仍可凭码轨命中。
        let mut qr_only_tpl = template(
            "TPL-QR-ONLY",
            0,
            vec![rule(1, "sn", None, None, Some("$1"))],
        );
        qr_only_tpl.qrcode_match_rule = Some("SN:(\\w+)".to_owned());
        for ocr_text in [None, Some("")] {
            let choice = pick_best_template(
                None,
                ocr_text,
                &[],
                &[barcode("SN:PURE1")],
                std::slice::from_ref(&qr_only_tpl),
                &mut |_: &LabelBlock| None,
                |_| false,
                tz8(),
            )
            .expect("empty candidates fall back to all templates");
            assert_eq!(choice.score.template.code, "TPL-QR-ONLY");
            assert_eq!(choice.score.master_hit_count, 1);
            assert_eq!(choice.score.selected_qrcode.as_deref(), Some("SN:PURE1"));
        }

        // 精识别失败回退首遍块文本；成功则替换块文本；无图片路径不触发精识别。
        let mut refine_tpl = template(
            "TPL-REFINE",
            0,
            vec![rule(1, "batch", Some("$1"), None, None)],
        );
        refine_tpl.ocr_match_rule = Some("批号[：:]\\s*(\\S+)".to_owned());
        let lines = vec![line("批号：FIRST")];
        let mut fail_refine = |_: &LabelBlock| -> Option<String> { None };
        let choice = pick_best_template(
            Some("/img.png"),
            Some("批号：FULL"),
            &lines,
            &[],
            std::slice::from_ref(&refine_tpl),
            &mut fail_refine,
            |_| false,
            tz8(),
        )
        .expect("refine template matches");
        assert_eq!(
            choice.score.extractions[0].ocr_value.as_deref(),
            Some("FIRST")
        );
        let mut succeed_refine = |_: &LabelBlock| Some("批号：REFINED".to_owned());
        let choice = pick_best_template(
            Some("/img.png"),
            Some("批号：FULL"),
            &lines,
            &[],
            std::slice::from_ref(&refine_tpl),
            &mut succeed_refine,
            |_| false,
            tz8(),
        )
        .expect("refined template matches");
        assert_eq!(
            choice.score.extractions[0].ocr_value.as_deref(),
            Some("REFINED")
        );
        let mut called = false;
        let mut no_path_refine = |_: &LabelBlock| {
            called = true;
            Some("批号：REFINED".to_owned())
        };
        let choice = pick_best_template(
            None,
            Some("批号：FULL"),
            &lines,
            &[],
            std::slice::from_ref(&refine_tpl),
            &mut no_path_refine,
            |_| false,
            tz8(),
        )
        .expect("full text matches");
        assert!(!called);
        assert_eq!(
            choice.score.extractions[0].ocr_value.as_deref(),
            Some("FIRST")
        );

        // 可用锚点判定：无主规则/空白/锚点过短/包含不达标均不触发。
        let mut anchor_tpl = template("TPL-ANCHOR", 0, Vec::new());
        anchor_tpl.ocr_match_rule = Some("批号[：:]\\s*(\\S+)".to_owned());
        assert!(has_usable_anchor(
            &block("批号：A1", 0, 0, 10, 10),
            std::slice::from_ref(&anchor_tpl)
        ));
        assert!(!has_usable_anchor(
            &block("无关文本", 0, 0, 10, 10),
            &[template("TPL-NONE", 0, Vec::new())]
        ));
        let mut short_tpl = template("TPL-SHORT", 0, Vec::new());
        short_tpl.ocr_match_rule = Some("A\\d+".to_owned());
        assert!(!has_usable_anchor(
            &block("A1", 0, 0, 10, 10),
            std::slice::from_ref(&short_tpl)
        ));
        assert!(!has_usable_anchor(&block("A1", 0, 0, 10, 10), &[]));
    }

    #[test]
    fn should_rank_sups_and_resolve_mtrl_matches() {
        // 三级排序：标识命中 -> 特征命中 -> priority 升序（null 末位）。
        let sup_a = sup("SA", "SupA", true);
        let sup_b = sup("SB", "SupB", true);
        let sup_c = sup("SC", "SupC", true);
        let rels = vec![
            rel(sup_c.clone(), None, None, Some(0)),
            rel(sup_b.clone(), None, Some("FT002"), Some(1)),
            rel(sup_a.clone(), Some("ID001"), None, Some(2)),
        ];
        let ranked = rank_sups(&rels, "标识：ID001 特征：FT002 批号：BN01");
        assert_eq!(
            ranked
                .iter()
                .map(|sup| sup.code.as_str())
                .collect::<Vec<_>>(),
            vec!["SA", "SB", "SC"]
        );

        // null priority 排末位；标识大小写不敏感；非法特征规则视为未命中但保留。
        let rels = vec![
            rel(sup("SY", "SupY", true), None, None, None),
            rel(sup("SX", "SupX", true), None, None, Some(5)),
            rel(sup("SC", "SupC", true), Some("ACME"), None, Some(0)),
            rel(sup("SB", "SupB", true), None, Some("[(非法"), Some(1)),
        ];
        let ranked = rank_sups(&rels, "acme corp");
        assert_eq!(
            ranked
                .iter()
                .map(|sup| sup.code.as_str())
                .collect::<Vec<_>>(),
            vec!["SC", "SB", "SX", "SY"]
        );

        // 禁用供应商过滤；无 sup 的关联跳过；同键保持输入顺序。
        let mut orphan = rel(sup("SO", "SupO", true), None, None, Some(0));
        orphan.sup = None;
        let rels = vec![
            rel(sup("SD", "SupD", true), None, None, Some(9)),
            rel(sup("SE", "SupE", false), None, None, Some(0)),
            rel(sup("SF", "SupF", true), None, None, Some(9)),
            orphan,
        ];
        let ranked = rank_sups(&rels, "无关文本");
        assert_eq!(
            ranked
                .iter()
                .map(|sup| sup.code.as_str())
                .collect::<Vec<_>>(),
            vec!["SD", "SF"]
        );

        // 物料反查：码轨值优先、无果回退文字轨；供应商范围仅启用去重。
        let mut tpl = template("TPL-MTRL", 0, Vec::new());
        tpl.sups = vec![
            rel(sup("S01", "Acme", true), None, None, Some(0)),
            rel(sup("S01", "Acme", true), None, None, Some(1)),
            rel(sup("S02", "Disabled", false), None, None, Some(2)),
        ];
        let fields = vec![FieldExtraction::new(
            "sup_mtrl_code",
            "OCR-MTRL",
            Some("QR-MTRL"),
        )];
        let calls: RefCell<Vec<(BTreeSet<String>, String)>> = RefCell::new(Vec::new());
        let mut lookup = |sup_codes: &BTreeSet<String>, code: &str| {
            calls
                .borrow_mut()
                .push((sup_codes.clone(), code.to_owned()));
            if code == "QR-MTRL" {
                Ok(Vec::new())
            } else {
                Ok(vec![mtrl_of("S01", code, "M-OCR")])
            }
        };
        let matches = resolve_mtrl_matches(&tpl, &fields, &mut lookup);
        assert_eq!(
            matches,
            vec![MtrlMatch {
                sup_code: "S01".to_owned(),
                sup_mtrl_code: "OCR-MTRL".to_owned(),
                mtrl_code: "M-OCR".to_owned(),
            }]
        );
        let calls = calls.borrow();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].1, "QR-MTRL");
        assert_eq!(calls[1].1, "OCR-MTRL");
        assert_eq!(calls[0].0, BTreeSet::from(["S01".to_owned()]));

        // 首个非空结果即返回，不再查询后续候选。
        let calls: RefCell<Vec<String>> = RefCell::new(Vec::new());
        let mut hit_lookup = |_: &BTreeSet<String>, code: &str| {
            calls.borrow_mut().push(code.to_owned());
            Ok(vec![mtrl_of("S01", "QR-MTRL", "M-QR")])
        };
        let matches = resolve_mtrl_matches(&tpl, &fields, &mut hit_lookup);
        assert_eq!(
            matches,
            vec![MtrlMatch {
                sup_code: "S01".to_owned(),
                sup_mtrl_code: "QR-MTRL".to_owned(),
                mtrl_code: "M-QR".to_owned(),
            }]
        );
        assert_eq!(calls.borrow().len(), 1);
        assert_eq!(calls.borrow()[0], "QR-MTRL");

        // 无 sup_mtrl_code 字段、两轨皆空白、无启用供应商均不调用反查。
        let mut untouched = |_: &BTreeSet<String>, _: &str| {
            panic!("lookup should not be called");
        };
        assert!(
            resolve_mtrl_matches(
                &tpl,
                &[FieldExtraction::new("batch", "BN01", None)],
                &mut untouched
            )
            .is_empty()
        );
        assert!(
            resolve_mtrl_matches(
                &tpl,
                &[FieldExtraction::new("sup_mtrl_code", "  ", None)],
                &mut untouched
            )
            .is_empty()
        );
        let mut disabled_only = template("TPL-DIS", 0, Vec::new());
        disabled_only.sups = vec![rel(sup("S02", "Disabled", false), None, None, Some(0))];
        assert!(resolve_mtrl_matches(&disabled_only, &fields, &mut untouched).is_empty());

        // 反查异常容错为空列表。
        let mut failing = |_: &BTreeSet<String>, _: &str| {
            Err(AppError::business(BusinessCode::InternalError, "DB down"))
        };
        assert!(resolve_mtrl_matches(&tpl, &fields, &mut failing).is_empty());
    }
}
