//! printpdf 文档后端。
//!
//! 把渲染 plan 写成 PDF：页面尺寸与旋转、嵌入 TTF/TTC 字体与 glyph run、矢量形状、
//! 图片与条码位图的 XObject；并提供文档结构摘要（页数/尺寸/旋转/字体/图像/操作数）
//! 供结构 Golden 断言。
//!
//! 坐标口径：plan 为「左上原点、pt 单位」，PDF 为「左下原点、pt」；绘制项落笔前统一做
//! `y = page_h - y` 翻转。页旋转按源 `CreatePdfUtil.applyPageRotation` 写入页面 `/Rotate`
//! （`printOrientation` 原样透传，不限于 90 的整数倍）。字体缺字节/解析失败退回内置
//! Courier 并告警；任何坏绘制项跳过或返回 [`AppError`]，不 panic。
//!
//! printpdf 0.13.4 的页面模型没有旋转字段，写 `/Rotate` 需在 `to_lopdf_document` 产出的
//! 页面字典上设置后再压缩保存；该路径与 printpdf 自身 `save` 的差异仅是少了
//! `/ActualText` 冗余清理（结构摘要不含该信息）。

mod draw;
mod font;
mod summary;

use lopdf::{Object, ObjectId};
use ol_core::error::AppError;
use printpdf::{Mm, PdfDocument, PdfPage, PdfParseErrorSeverity, PdfSaveOptions, PdfWarnMsg};
use tracing::{debug, warn};

use crate::fonts::FontRegistry;
use crate::render::{POINTS_PER_MM, RenderPlan};

pub use summary::{PdfSummary, summarize};

/// 文档标题：固定值，不进入结构摘要。
const DOCUMENT_TITLE: &str = "OptiLabel";
/// 页面边长上限（pt，约 352 米）：超出视为异常模板，返回错误而非生成不可用 PDF。
const MAX_PAGE_PT: f32 = 1_000_000.0;

/// 把渲染计划写成 PDF 字节。
///
/// 每页建立一个 [`PdfPage`]；页面尺寸由 plan 的 pt 值按毫米系数换算后交给 printpdf；
/// 页旋转写入页面字典 `/Rotate`。绘制项按顺序生成内容流，字体按 [`FontId`] 在同一文档内
/// 复用；字体字节缺失/解析失败时使用内置 Courier 并告警。
///
/// 形参 `plan`：渲染计划（左上原点、pt 单位）；
/// 形参 `fonts`：字体注册表（提供字体字节、TTC 面索引与展示名）。
pub fn render_pdf(plan: &RenderPlan, fonts: &FontRegistry) -> Result<Vec<u8>, AppError> {
    let _perf = ol_core::perf::scope("print.render_pdf");
    validate_page_size(plan.page_width_pt, plan.page_height_pt)?;
    let mut doc = PdfDocument::new(DOCUMENT_TITLE);
    let mut cache = font::FontCache::new();
    let mut pages = Vec::with_capacity(plan.pages.len());
    let mut rotations = Vec::with_capacity(plan.pages.len());
    for page in &plan.pages {
        let mut ops = Vec::new();
        for item in &page.items {
            draw::draw_item(
                &mut doc,
                fonts,
                &mut cache,
                plan.page_height_pt,
                &mut ops,
                item,
            );
        }
        // plan 的 pt 页面尺寸按同一毫米系数换回 Mm，printpdf 再转回 Pt 写入媒体框。
        let width_mm = plan.page_width_pt / POINTS_PER_MM;
        let height_mm = plan.page_height_pt / POINTS_PER_MM;
        pages.push(PdfPage::new(Mm(width_mm), Mm(height_mm), ops));
        rotations.push(page.rotation);
    }
    doc.with_pages(pages);
    save_document(&doc, &rotations)
}

/// 校验页面尺寸可写入 PDF：非有限、非正或超出上限返回错误。
///
/// 形参 `width_pt`/`height_pt`：页面尺寸（pt）。
fn validate_page_size(width_pt: f32, height_pt: f32) -> Result<(), AppError> {
    if !width_pt.is_finite()
        || !height_pt.is_finite()
        || width_pt <= 0.0
        || height_pt <= 0.0
        || width_pt > MAX_PAGE_PT
        || height_pt > MAX_PAGE_PT
    {
        return Err(AppError::internal(format!(
            "PDF 页面尺寸非法：{width_pt}×{height_pt} pt"
        )));
    }
    Ok(())
}

/// 保存文档并在每页写入 `/Rotate`。
///
/// 形参 `doc`：已装配页面与资源的文档；
/// 形参 `rotations`：按页序的旋转角（角度，原样写入）。
fn save_document(doc: &PdfDocument, rotations: &[i32]) -> Result<Vec<u8>, AppError> {
    let options = PdfSaveOptions::default();
    let mut warnings: Vec<PdfWarnMsg> = Vec::new();
    let mut lopdf_doc = doc.to_lopdf_document(&options, &mut warnings);
    log_pdf_warnings(&warnings, "PDF 保存告警");
    // 页面对象按页码顺序（1 基）取对象号；缺失/类型异常时跳过该页旋转，不中断保存。
    let page_ids: Vec<ObjectId> = lopdf_doc.get_pages().into_values().collect();
    for (id, rotation) in page_ids.iter().zip(rotations.iter()) {
        let Ok(object) = lopdf_doc.get_object_mut(*id) else {
            continue;
        };
        let Ok(dictionary) = object.as_dict_mut() else {
            continue;
        };
        dictionary.set("Rotate", Object::Integer(i64::from(*rotation)));
    }
    lopdf_doc.compress();
    let mut bytes = Vec::new();
    lopdf_doc
        .save_to(&mut bytes)
        .map_err(|error| AppError::internal(format!("PDF 写入失败: {error}")))?;
    Ok(bytes)
}

/// 记录 printpdf 的保存/回读告警：错误/警告级用 `warn!`，纯进度信息降为 `debug!`。
///
/// 形参 `warnings`：printpdf 告警列表；
/// 形参 `context`：日志上下文（保存或回读）。
pub(crate) fn log_pdf_warnings(warnings: &[PdfWarnMsg], context: &str) {
    let significant = warnings
        .iter()
        .filter(|warning| warning.severity != PdfParseErrorSeverity::Info)
        .count();
    if significant > 0 {
        warn!(
            significant,
            total = warnings.len(),
            "{context}：printpdf 报告问题"
        );
    } else if !warnings.is_empty() {
        debug!(total = warnings.len(), "{context}");
    }
}
