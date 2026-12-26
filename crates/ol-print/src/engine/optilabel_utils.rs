//! OPTI_LABEL 打印工具：内容组装、PDF 路径生成、队列提交与模板分批打印。
//!
//! 核心逻辑对齐源 `OptiLabelPrintUtils.print` 与 `PrintQueue.printByTemplate`：
//! - 按内容来源组装打印字节与数据行：PDF/HTML/TEXT/IMAGE/SVG 取对应输入且数据为空，
//!   TEMPLATE 复制 `printDatas` 并取 `tempDataByte`；各缺失场景返回源系统错误文案；
//! - PDF 输出路径为 `user_dir/pdf/yyyy-MM-dd/{AR?}{timestamp}-{uuid8}.pdf`，模板来源无
//!   `AR` 前缀，直接字节来源带 `AR` 前缀；目录创建失败仅告警；
//! - `printByTemplate` 按模板行列数分批：每批写入 `{base}_{i}.pdf`，成功写盘后按有效 DPI
//!   光栅化为位图并交位图后端打印（份数取 `max(1, printCopyNum)`）；生成/写盘/打印失败
//!   按该批数据条数计入失败，模板解析失败按全部数据条数计入失败。
//!
//! 设计意图：PDF 先写成功再打印，保证失败路径不产生“打印了未生成内容”的假成功；
//! 模板解码优先按显式注册格式，未注册/缺失时回退 XML 解码（对齐源 `decodeTemplate`）。

use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Local, NaiveDate};
use ol_core::print::context::PdfPrintContext;
use ol_core::print::data::PrintData;
use ol_core::print::decode::decode_by_name;
use ol_core::print::decode::decode_xml_bytes;
use ol_core::print::decode::is_registered_format;
use ol_core::print::defaults::DEFAULT_PAPER_HEIGHT;
use ol_core::print::defaults::DEFAULT_PAPER_WIDTH;
use ol_core::print::defaults::normalize;
use ol_core::print::model::PrintPanel;
use tracing::debug;
use tracing::error;
use tracing::warn;

use crate::engine::backend::PrintPage;
use crate::engine::error::PrintError;
use crate::engine::queue::PrintJob;
use crate::engine::queue::PrintPayload;
use crate::engine::queue::PrintQueueHandle;
use crate::engine::queue::PrintQueueService;
use crate::engine::queue::RenderContentOwned;
use crate::engine::request::ContentSource;
use crate::engine::request::ContentValue;
use crate::engine::request::PrintRequest;
use crate::engine::request::RenderMode;
use crate::engine::settings::PrintSettings;
use crate::engine::strategy::RenderBackends;
use crate::engine::strategy::positive_dpi;
use crate::engine::strategy::printer_dpi;
use crate::pdf::render_pdf;
use crate::raster::render_plan;
use crate::render::RenderInput;
use crate::render::build_plan_legacy;

/// 组装后的打印输入：文档/模板字节与数据行。
#[derive(Debug, Clone)]
pub struct AssembledContent {
    /// PDF/HTML/TEXT/IMAGE/SVG 字节或模板原始字节。
    pub files: Vec<u8>,
    /// 打印数据行（非模板来源为空）。
    pub datas: Vec<PrintData>,
}

/// 按内容来源组装打印字节与数据行（对齐源 `OptiLabelPrintUtils.print` 前半段）。
///
/// 形参 `request`：打印请求（各内容字段与模板字段）；
/// 形参 `source`：已解析的内容来源；
/// 形参 `settings`：打印设置（当前组装流程不读取配置，保留以对齐装配接口）。
///
/// 数据缺失返回源系统错误文案（`打印数据为空`/`模板数据为空`/`PDF 数据为空`/
/// `HTML 数据为空`/`文本数据为空`/`SVG 数据为空`/`图片数据为空`）。
pub fn assemble_content(
    request: &PrintRequest,
    source: ContentSource,
    settings: &PrintSettings,
) -> Result<AssembledContent, PrintError> {
    let _ = settings;
    match source {
        ContentSource::Pdf => {
            let files = request
                .pdf_data
                .clone()
                .filter(|bytes| !bytes.is_empty())
                .ok_or_else(|| PrintError::system("PDF 数据为空"))?;
            Ok(AssembledContent {
                files,
                datas: Vec::new(),
            })
        }
        ContentSource::Html => {
            let text = request
                .html_data
                .as_ref()
                .and_then(decoded_non_empty)
                .ok_or_else(|| PrintError::system("HTML 数据为空"))?;
            Ok(AssembledContent {
                files: text.into_bytes(),
                datas: Vec::new(),
            })
        }
        ContentSource::Text => {
            let text = request
                .text_data
                .as_ref()
                .and_then(decoded_non_empty)
                .ok_or_else(|| PrintError::system("文本数据为空"))?;
            Ok(AssembledContent {
                files: text.into_bytes(),
                datas: Vec::new(),
            })
        }
        ContentSource::Svg => {
            let text = request
                .svg_data
                .as_ref()
                .and_then(decoded_non_empty)
                .ok_or_else(|| PrintError::system("SVG 数据为空"))?;
            Ok(AssembledContent {
                files: text.into_bytes(),
                datas: Vec::new(),
            })
        }
        ContentSource::Image => {
            let files = request
                .image_data
                .as_ref()
                .and_then(|value| value.as_bytes())
                .filter(|bytes| !bytes.is_empty())
                .ok_or_else(|| PrintError::system("图片数据为空"))?;
            Ok(AssembledContent {
                files,
                datas: Vec::new(),
            })
        }
        ContentSource::Template => {
            let datas = request
                .print_datas
                .clone()
                .ok_or_else(|| PrintError::system("打印数据为空"))?;
            let files = request
                .temp_data_byte
                .clone()
                .filter(|bytes| !bytes.is_empty())
                .ok_or_else(|| PrintError::system("模板数据为空"))?;
            Ok(AssembledContent { files, datas })
        }
    }
}

/// 对内容值做「解码文本且非空」的判定。
///
/// 形参 `value`：待解码的内容值；解码结果为空串时返回 `None`。
fn decoded_non_empty(value: &ContentValue) -> Option<String> {
    value.decode_text().filter(|text| !text.is_empty())
}

/// 生成 PDF 文件名：`{prefix}{timestamp}-{short}.pdf`。
///
/// 形参 `prefix`：文件名前缀（非模板来源为 `AR`，模板为空串）；
/// 形参 `now_ms`：当前 epoch 毫秒时间戳；
/// 形参 `short`：8 位小写十六进制随机短码。
pub fn generate_pdf_file_name(prefix: &str, now_ms: i64, short: &str) -> String {
    format!("{prefix}{now_ms}-{short}.pdf")
}

/// 返回（必要时创建）按日期分类的 PDF 输出目录。
///
/// 形参 `user_dir`：工作目录（源 `user.dir`）；
/// 形参 `now`：目录日期（`yyyy-MM-dd`）。
///
/// 目录已存在时不重复创建；创建失败仅告警并仍返回目标路径。
pub fn pdf_output_dir(user_dir: &Path, now: NaiveDate) -> PathBuf {
    let dir = user_dir
        .join("pdf")
        .join(now.format("%Y-%m-%d").to_string());
    if !dir.exists()
        && let Err(error) = fs::create_dir_all(&dir)
    {
        warn!(path = %dir.display(), %error, "创建PDF目录失败");
    }
    dir
}

/// 生成随机 8 位小写十六进制短码（4 随机字节，对齐源 UUID 前 8 位）。
fn random_short_hex() -> String {
    const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";
    let bytes = rand::random::<[u8; 4]>();
    let mut short = String::with_capacity(8);
    for byte in bytes {
        short.push(HEX_DIGITS[usize::from(byte >> 4)] as char);
        short.push(HEX_DIGITS[usize::from(byte & 0x0F)] as char);
    }
    short
}

/// 生成一次任务的 PDF 输出路径（并创建日期目录）。
///
/// 形参 `user_dir`：工作目录；
/// 形参 `source`：内容来源（决定 `AR` 前缀）；
/// 形参 `now`：当前本地时间（日期目录与时间戳）。
fn build_pdf_path(user_dir: &Path, source: ContentSource, now: DateTime<Local>) -> PathBuf {
    let prefix = if source == ContentSource::Template {
        ""
    } else {
        "AR"
    };
    pdf_output_dir(user_dir, now.date_naive()).join(generate_pdf_file_name(
        prefix,
        now.timestamp_millis(),
        &random_short_hex(),
    ))
}

/// 按名称解码模板；未注册或缺失格式回退 XML 解码。
///
/// 形参 `bytes`：模板字节；
/// 形参 `format`：显式模板格式（`xml`/`json`/`yaml`），`None` 表示未提供。
///
/// 已注册格式解析失败返回 `None`（不回退），仅未注册/缺失格式才回退 XML。
pub(crate) fn decode_template(bytes: &[u8], format: Option<&str>) -> Option<PrintPanel> {
    match format {
        Some(format) if is_registered_format(format) => decode_by_name(format, bytes),
        Some(format) => {
            warn!(format, "模板格式解码器未注册，回退 XML 解码");
            decode_xml_bytes(bytes)
        }
        None => {
            warn!("模板格式缺失，回退 XML 解码");
            decode_xml_bytes(bytes)
        }
    }
}

/// 把模板数据按行列数分批生成 PDF 并打印，返回失败条数。
///
/// 形参 `backends`：渲染后端（字体、位图打印与打印机 DPI）；
/// 形参 `panel_bytes`：模板原始字节；
/// 形参 `template_format`：显式模板格式（未注册/缺失回退 XML）；
/// 形参 `datas`：待打印数据行；
/// 形参 `pdf_path`：PDF 基础路径（批次文件为 `{base}_{i}.pdf`）；
/// 形参 `printer`：目标打印机名；
/// 形参 `ctx`：打印渲染上下文（DPI/方向等）。
///
/// 失败计数规则：模板解析失败按全部数据条数计；单批生成/写盘/打印失败按该批数据条数计。
pub fn print_by_template(
    backends: &RenderBackends,
    panel_bytes: &[u8],
    template_format: Option<&str>,
    datas: &[PrintData],
    pdf_path: &Path,
    printer: &str,
    ctx: &PdfPrintContext,
) -> usize {
    let Some(panel) = decode_template(panel_bytes, template_format) else {
        error!(
            format = template_format.unwrap_or("null"),
            "模板解析失败，全部数据计入失败"
        );
        return datas.len();
    };
    let print_attribute = normalize(panel.print_attribute.clone(), Some(&panel), None, None);
    // 每页可打印数据条数 = 列数 × 行数；显式 0 由下方按单页处理。
    let col_num = i64::from(print_attribute.print_paper_col_num.unwrap_or(1));
    let row_num = i64::from(print_attribute.print_paper_row_num.unwrap_or(1));
    let data_nums = col_num.saturating_mul(row_num);
    let data_size = i64::try_from(datas.len()).unwrap_or(i64::MAX);
    let print_nums = if data_size == 0 || data_nums == 0 {
        1
    } else if data_size % data_nums == 0 {
        data_size / data_nums
    } else {
        data_size / data_nums + 1
    };
    // 负数（异常模板）按 0 批处理，对齐源 for 循环不执行的行为。
    let print_nums = usize::try_from(print_nums).unwrap_or(0);
    // 去除最后一个扩展名作为批次基础路径（与源 lastIndexOf('.') 的 dot>0 判定一致）。
    let path_text = pdf_path.to_string_lossy();
    let base = match path_text.rfind('.') {
        Some(index) if index > 0 => path_text[..index].to_owned(),
        _ => path_text.into_owned(),
    };
    let page_width_mm = print_attribute
        .print_paper_width
        .unwrap_or(DEFAULT_PAPER_WIDTH);
    let page_height_mm = print_attribute
        .print_paper_height
        .unwrap_or(DEFAULT_PAPER_HEIGHT);
    let copies = print_attribute.print_copy_num.unwrap_or(1).max(1) as u32;
    let dpi = positive_dpi(ctx.dpi).unwrap_or_else(|| printer_dpi(backends, printer, 300.0));

    let mut total_fail = 0_usize;
    for batch in 0..print_nums {
        let mut batch_datas: Vec<PrintData> = Vec::new();
        if !datas.is_empty() {
            let start = i64::try_from(batch)
                .unwrap_or(i64::MAX)
                .saturating_mul(data_nums);
            let end = start.saturating_add(data_nums);
            let mut index = start;
            while index < end && index < data_size {
                if let Some(data) = usize::try_from(index)
                    .ok()
                    .and_then(|index| datas.get(index))
                {
                    batch_datas.push(data.clone());
                }
                index += 1;
            }
        }
        let batch_path = PathBuf::from(format!("{base}_{batch}.pdf"));
        let input = RenderInput {
            panel: &panel,
            datas: &batch_datas,
            ctx,
            page_width_mm,
            page_height_mm,
        };
        let plan = match build_plan_legacy(&input, &backends.fonts) {
            Ok(plan) => plan,
            Err(error) => {
                total_fail += batch_datas.len();
                warn!(
                    path = %batch_path.display(),
                    error = %error,
                    "生成PDF失败（布局计划）"
                );
                continue;
            }
        };
        let pdf_bytes = match render_pdf(&plan, &backends.fonts) {
            Ok(bytes) => bytes,
            Err(error) => {
                total_fail += batch_datas.len();
                warn!(
                    path = %batch_path.display(),
                    error = %error,
                    "生成PDF失败（写入文档）"
                );
                continue;
            }
        };
        // 必须先写 PDF 成功再打印，避免打印失败被误判为成功。
        if let Err(error) = fs::write(&batch_path, &pdf_bytes) {
            total_fail += batch_datas.len();
            warn!(
                path = %batch_path.display(),
                %error,
                "生成PDF失败（写盘）"
            );
            continue;
        }
        debug!(path = %batch_path.display(), "PDF文件路径");
        let pages: Vec<PrintPage> = match render_plan(&plan, dpi) {
            Ok(images) => images.into_iter().map(PrintPage::from_rgba_image).collect(),
            Err(error) => {
                total_fail += batch_datas.len();
                warn!(
                    path = %batch_path.display(),
                    error = %error,
                    "打印失败（光栅化）"
                );
                continue;
            }
        };
        if let Err(error) = backends.bitmap.print_pages(printer, &pages, copies) {
            total_fail += batch_datas.len();
            warn!(
                printer,
                path = %batch_path.display(),
                error = %error.message(),
                "打印失败（位图后端）"
            );
        }
    }
    total_fail
}

/// 按源 `OptiLabelPrintUtils.print` 组装内容并提交打印队列，返回同步等待句柄。
///
/// 形参 `queue`：打印队列服务（提供打印机目录、设置与入队）；
/// 形参 `request`：打印请求；
/// 形参 `source`：内容来源；
/// 形参 `render_mode`：渲染模式；
/// 形参 `content_to_pdf`：是否先将内容转为 PDF；
/// 形参 `template_format`：模板格式（非模板来源可传 `None`）；
/// 形参 `ctx`：打印渲染上下文；
/// 形参 `task_id`：任务管理器中的任务 ID；
/// 形参 `callback_url`：回调地址（非空时完成回调）。
///
/// 打印机不存在时在组装内容前返回 `打印机服务不存在: {name}`；数据缺失返回对应系统
/// 错误；队列关闭时返回 `打印队列已停止`。
#[allow(clippy::too_many_arguments)]
pub fn enqueue_optilabel(
    queue: &PrintQueueService,
    request: &PrintRequest,
    source: ContentSource,
    render_mode: RenderMode,
    content_to_pdf: bool,
    template_format: Option<String>,
    ctx: PdfPrintContext,
    task_id: &str,
    callback_url: Option<String>,
) -> Result<PrintQueueHandle, PrintError> {
    // 先解析物理打印机（对齐源顺序），未命中时不触碰内容字段。
    let printer = match request.print_service_name.as_deref() {
        Some(name) => queue.resolve_printer(name)?,
        // 源 getUsedPrintService(null) 直接返回 null，错误文案按 Java 字符串拼接为 null。
        None => return Err(PrintError::system("打印机服务不存在: null")),
    };
    let assembled = assemble_content(request, source, queue.settings())?;
    let pdf_path = build_pdf_path(&queue.settings().user_dir, source, Local::now());
    let payload = if source == ContentSource::Template && content_to_pdf {
        PrintPayload::TemplateToPdf {
            panel_bytes: assembled.files,
            template_format: template_format.clone(),
            datas: assembled.datas,
        }
    } else {
        PrintPayload::Render(RenderContentOwned::Bytes(assembled.files))
    };
    let job = PrintJob {
        task_id: task_id.to_owned(),
        printer,
        payload,
        source,
        render_mode,
        content_to_pdf,
        template_format,
        ctx,
        pdf_path,
        callback_url,
        reply: None,
    };
    queue.enqueue(job)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    use chrono::{DateTime, Local, NaiveDate};
    use ol_core::print::context::PdfPrintContext;
    use ol_core::print::data::PrintData;
    use serde_json::Value;

    use super::{
        AssembledContent, assemble_content, build_pdf_path, enqueue_optilabel,
        generate_pdf_file_name, pdf_output_dir, print_by_template, random_short_hex,
    };
    use crate::engine::backend::{BitmapPrinterBackend, PrintPage, PrinterCatalog};
    use crate::engine::callback::PrintCallbackExecutor;
    use crate::engine::error::PrintError;
    use crate::engine::queue::PrintQueueService;
    use crate::engine::request::{ContentSource, ContentValue, PrintRequest, RenderMode};
    use crate::engine::settings::PrintSettings;
    use crate::engine::strategy::RenderBackends;
    use crate::engine::strategy::test_support::{
        FakeBitmap, FakeDoc, FakeHtml, NoopRaw, backends, empty_fonts,
    };
    use crate::engine::task::PrintTaskManager;
    use crate::engine::task_types::PrintTaskStatus;
    use crate::fonts::test_support::TempDir;

    /// 构造单行打印数据。
    ///
    /// 形参 `value`：`name` 字段的值。
    fn print_data(value: &str) -> PrintData {
        let mut row = PrintData::new();
        row.insert("name".to_owned(), Value::String(value.to_owned()));
        row
    }

    /// 构造分页参数为 `col×row`、份数 `copies`、纸寸 `width×height`（mm）的 JSON 模板。
    ///
    /// 形参 `col`：每页列数（X 方向标签数）；
    /// 形参 `row`：每页行数（Y 方向标签数）；
    /// 形参 `copies`：打印份数；
    /// 形参 `width`：纸张宽度（mm）；
    /// 形参 `height`：纸张高度（mm）。
    fn json_template(col: i32, row: i32, copies: i32, width: f32, height: f32) -> Vec<u8> {
        format!(
            r#"{{"paperWidth":{width},"paperHeight":{height},"paperScale":1,"printAttribute":{{"printCopyNum":{copies},"printPaperWidth":{width},"printPaperHeight":{height},"printPaperColNum":{col},"printPaperRowNum":{row},"printOrientation":"p"}}}}"#
        )
        .into_bytes()
    }

    /// 构造 XML 模板（仅含 `<pager>` 打印属性）。
    ///
    /// 形参 `col`：每页列数；
    /// 形参 `row`：每页行数；
    /// 形参 `copies`：打印份数；
    /// 形参 `width`：纸张宽度（mm）；
    /// 形参 `height`：纸张高度（mm）。
    fn xml_template(col: i32, row: i32, copies: i32, width: f32, height: f32) -> Vec<u8> {
        format!(
            r#"<model pagerWidth="{width}" pagerHeight="{height}" pagerScale="1"><pager printCopyNum="{copies}" printPagerWidth="{width}" printPagerHeight="{height}" printPagerColNum="{col}" printPagerRowNum="{row}" printOrientation="p"/></model>"#
        )
        .into_bytes()
    }

    /// 断言结果为指定文案的系统错误。
    ///
    /// 形参 `result`：组装结果；
    /// 形参 `expected`：期望的系统错误消息。
    fn assert_system_message(result: Result<AssembledContent, PrintError>, expected: &str) {
        let error = result.expect_err("应返回系统错误");
        assert_eq!(error, PrintError::system(expected));
    }

    /// 打印恒失败且 DPI 固定的位图后端。
    struct FailingBitmap;

    impl BitmapPrinterBackend for FailingBitmap {
        /// 恒返回系统错误。
        fn print_pages(
            &self,
            _printer: &str,
            _pages: &[PrintPage],
            _copies: u32,
        ) -> Result<(), PrintError> {
            Err(PrintError::system("模拟打印失败"))
        }

        /// 返回固定 72 DPI。
        fn printer_dpi(&self, _printer: &str) -> Option<u32> {
            Some(72)
        }
    }

    /// 固定名称列表的假打印机目录。
    struct StaticCatalog {
        /// 打印机名称列表。
        names: Vec<String>,
    }

    impl PrinterCatalog for StaticCatalog {
        /// 返回构造时名称列表。
        fn list_printer_names(&self) -> Vec<String> {
            self.names.clone()
        }
    }

    /// 构造 5 条测试数据。
    fn five_datas() -> Vec<PrintData> {
        (0..5)
            .map(|index| print_data(&format!("row-{index}")))
            .collect()
    }

    #[test]
    fn should_generate_pdf_file_name_and_dir() {
        assert_eq!(
            generate_pdf_file_name("AR", 1_700_000_000_000, "0123abcd"),
            "AR1700000000000-0123abcd.pdf"
        );
        assert_eq!(
            generate_pdf_file_name("", 123, "deadbeef"),
            "123-deadbeef.pdf"
        );
        let dir = TempDir::new("pdf-dir");
        let date = NaiveDate::from_ymd_opt(2026, 12, 26).expect("日期应合法");
        let output = pdf_output_dir(dir.path(), date);
        assert_eq!(output, dir.path().join("pdf").join("2026-12-26"));
        assert!(output.is_dir(), "应按日期创建 PDF 输出目录");
        // 目录已存在时重复调用不报错。
        assert_eq!(pdf_output_dir(dir.path(), date), output);
    }

    #[test]
    fn should_generate_unique_file_names_with_prefix_and_hex_short_code() {
        // 移植源 OptiLabelPrintUtilsTest：同毫秒多次生成不冲突、前缀与 .pdf 后缀正确。
        let mut names = std::collections::HashSet::new();
        for _ in 0..100 {
            let short = random_short_hex();
            assert_eq!(short.len(), 8);
            assert!(
                short
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            );
            let name = generate_pdf_file_name("AR", 1_700_000_000_000, &short);
            assert!(name.starts_with("AR"));
            assert!(name.ends_with(".pdf"));
            assert!(name.contains('-'));
            assert!(names.insert(name.clone()), "文件名应唯一: {name}");
        }
        // 无前缀时以时间戳开头（源断言去掉 .pdf 后含 '-' 分隔的短码）。
        assert_eq!(
            generate_pdf_file_name("", 123, "deadbeef"),
            "123-deadbeef.pdf"
        );
    }

    #[test]
    fn should_build_pdf_path_with_source_prefix_and_date() {
        // 使用 %TEMP% 独占目录，避免写入仓库或任意绝对路径。
        let dir = TempDir::new("pdf-path");
        let root = dir.path().to_path_buf();
        let now: DateTime<Local> = Local::now();
        let date_dir = now.date_naive().format("%Y-%m-%d").to_string();
        let pdf_path = build_pdf_path(&root, ContentSource::Pdf, now);
        assert_eq!(
            pdf_path.parent(),
            Some(root.join("pdf").join(date_dir).as_path())
        );
        let name = pdf_path
            .file_name()
            .and_then(|name| name.to_str())
            .expect("文件名应为 UTF-8");
        assert!(name.starts_with("AR"), "非模板来源应带 AR 前缀: {name}");
        assert!(name.ends_with(".pdf"));

        let template_path = build_pdf_path(&root, ContentSource::Template, now);
        let template_name = template_path
            .file_name()
            .and_then(|name| name.to_str())
            .expect("文件名应为 UTF-8");
        assert!(
            !template_name.starts_with("AR"),
            "模板来源不应带 AR 前缀: {template_name}"
        );
        assert!(template_name.ends_with(".pdf"));
    }

    #[test]
    fn should_assemble_content_for_all_sources_and_errors() {
        let settings = PrintSettings::default();

        // PDF：非空字节；缺失或空字节 → PDF 数据为空。
        let request = PrintRequest {
            pdf_data: Some(vec![1, 2, 3]),
            ..PrintRequest::default()
        };
        let assembled =
            assemble_content(&request, ContentSource::Pdf, &settings).expect("PDF 组装应成功");
        assert_eq!(assembled.files, vec![1, 2, 3]);
        assert!(assembled.datas.is_empty());
        assert_system_message(
            assemble_content(&PrintRequest::default(), ContentSource::Pdf, &settings),
            "PDF 数据为空",
        );
        assert_system_message(
            assemble_content(
                &PrintRequest {
                    pdf_data: Some(Vec::new()),
                    ..PrintRequest::default()
                },
                ContentSource::Pdf,
                &settings,
            ),
            "PDF 数据为空",
        );

        // HTML：解码文本非空；空或缺失 → HTML 数据为空。
        let request = PrintRequest {
            html_data: Some(ContentValue::Text("hello".to_owned())),
            ..PrintRequest::default()
        };
        let assembled =
            assemble_content(&request, ContentSource::Html, &settings).expect("HTML 组装应成功");
        assert_eq!(assembled.files, b"hello");
        assert!(assembled.datas.is_empty());
        let request = PrintRequest {
            html_data: Some(ContentValue::Bytes(b"<p>x</p>".to_vec())),
            ..PrintRequest::default()
        };
        assert_eq!(
            assemble_content(&request, ContentSource::Html, &settings)
                .expect("HTML 字节应组装成功")
                .files,
            b"<p>x</p>"
        );
        assert_system_message(
            assemble_content(
                &PrintRequest {
                    html_data: Some(ContentValue::Text(String::new())),
                    ..PrintRequest::default()
                },
                ContentSource::Html,
                &settings,
            ),
            "HTML 数据为空",
        );
        assert_system_message(
            assemble_content(&PrintRequest::default(), ContentSource::Html, &settings),
            "HTML 数据为空",
        );

        // TEXT：解码文本非空；空或缺失 → 文本数据为空。
        let request = PrintRequest {
            text_data: Some(ContentValue::Text("文本".to_owned())),
            ..PrintRequest::default()
        };
        let assembled =
            assemble_content(&request, ContentSource::Text, &settings).expect("文本组装应成功");
        assert_eq!(assembled.files, "文本".as_bytes());
        assert_system_message(
            assemble_content(
                &PrintRequest {
                    text_data: Some(ContentValue::Text(String::new())),
                    ..PrintRequest::default()
                },
                ContentSource::Text,
                &settings,
            ),
            "文本数据为空",
        );
        assert_system_message(
            assemble_content(&PrintRequest::default(), ContentSource::Text, &settings),
            "文本数据为空",
        );

        // SVG：解码文本非空；空或缺失 → SVG 数据为空。
        let request = PrintRequest {
            svg_data: Some(ContentValue::Text("<svg/>".to_owned())),
            ..PrintRequest::default()
        };
        let assembled =
            assemble_content(&request, ContentSource::Svg, &settings).expect("SVG 组装应成功");
        assert_eq!(assembled.files, b"<svg/>");
        assert_system_message(
            assemble_content(&PrintRequest::default(), ContentSource::Svg, &settings),
            "SVG 数据为空",
        );

        // IMAGE：字节形态与 Base64 文本形态；非法/空 → 图片数据为空。
        for (value, expected) in [
            (ContentValue::Bytes(vec![0x89, 0x50]), vec![0x89, 0x50]),
            (ContentValue::Text("aGk=".to_owned()), b"hi".to_vec()),
        ] {
            let request = PrintRequest {
                image_data: Some(value),
                ..PrintRequest::default()
            };
            let assembled = assemble_content(&request, ContentSource::Image, &settings)
                .expect("图片组装应成功");
            assert_eq!(assembled.files, expected);
            assert!(assembled.datas.is_empty());
        }
        for value in [
            None,
            Some(ContentValue::Text("not base64!".to_owned())),
            Some(ContentValue::Bytes(Vec::new())),
        ] {
            let request = PrintRequest {
                image_data: value,
                ..PrintRequest::default()
            };
            assert_system_message(
                assemble_content(&request, ContentSource::Image, &settings),
                "图片数据为空",
            );
        }

        // TEMPLATE：printDatas 缺失优先报「打印数据为空」；模板字节空 → 模板数据为空。
        let request = PrintRequest {
            temp_data_byte: Some(b"<model/>".to_vec()),
            print_datas: None,
            ..PrintRequest::default()
        };
        assert_system_message(
            assemble_content(&request, ContentSource::Template, &settings),
            "打印数据为空",
        );
        let request = PrintRequest {
            temp_data_byte: None,
            print_datas: Some(vec![print_data("A")]),
            ..PrintRequest::default()
        };
        assert_system_message(
            assemble_content(&request, ContentSource::Template, &settings),
            "模板数据为空",
        );
        let request = PrintRequest {
            temp_data_byte: Some(Vec::new()),
            print_datas: Some(vec![print_data("A")]),
            ..PrintRequest::default()
        };
        assert_system_message(
            assemble_content(&request, ContentSource::Template, &settings),
            "模板数据为空",
        );
        let request = PrintRequest {
            temp_data_byte: Some(b"<model/>".to_vec()),
            print_datas: Some(vec![print_data("A"), print_data("B")]),
            ..PrintRequest::default()
        };
        let assembled =
            assemble_content(&request, ContentSource::Template, &settings).expect("模板组装应成功");
        assert_eq!(assembled.files, b"<model/>");
        assert_eq!(assembled.datas.len(), 2);
        // 空数据列表是合法输入（生成占位页）。
        let request = PrintRequest {
            temp_data_byte: Some(b"<model/>".to_vec()),
            print_datas: Some(Vec::new()),
            ..PrintRequest::default()
        };
        let assembled = assemble_content(&request, ContentSource::Template, &settings)
            .expect("空数据模板应组装成功");
        assert!(assembled.datas.is_empty());
    }

    #[test]
    fn should_batch_template_pdf_and_count_failures() {
        let dir = TempDir::new("batch");
        let bitmap = Arc::new(FakeBitmap::new(Some(72)));
        let set = backends(
            Arc::clone(&bitmap),
            Arc::new(FakeDoc::new()),
            Arc::new(FakeHtml::new()),
            empty_fonts("batch-fonts"),
            None,
        );
        let template = json_template(2, 2, 2, 60.0, 40.0);
        let datas = five_datas();
        let mut ctx = PdfPrintContext::create_default();
        ctx.dpi = 72.0;
        let pdf_path = dir.path().join("report.pdf");

        let failed = print_by_template(
            &set,
            &template,
            Some("json"),
            &datas,
            &pdf_path,
            "Printer-Label",
            &ctx,
        );
        assert_eq!(failed, 0, "5 条数据按 2×2 分 2 批应全部成功");
        let first = dir.path().join("report_0.pdf");
        let second = dir.path().join("report_1.pdf");
        assert!(first.is_file(), "应写出 report_0.pdf");
        assert!(second.is_file(), "应写出 report_1.pdf");
        assert!(!pdf_path.exists(), "占位路径不应写出");
        let first_bytes = fs::read(&first).expect("应可读取批次 PDF");
        assert!(first_bytes.starts_with(b"%PDF-"), "应为 PDF 文件");

        let records = bitmap.records();
        assert_eq!(records.len(), 2, "两个批次各打印一次");
        for record in &records {
            assert_eq!(record.printer, "Printer-Label");
            assert_eq!(record.copies, 2, "份数取 printCopyNum");
            assert_eq!(record.pages.len(), 1, "每批仅一页");
            assert_eq!(
                (record.pages[0].width_px, record.pages[0].height_px),
                (170, 113)
            );
        }

        // 模板解析失败：全部数据计入失败，不生成文件、不调用打印。
        let fail_bitmap = Arc::new(FakeBitmap::new(Some(72)));
        let fail_set = backends(
            Arc::clone(&fail_bitmap),
            Arc::new(FakeDoc::new()),
            Arc::new(FakeHtml::new()),
            empty_fonts("batch-invalid"),
            None,
        );
        let fail_path = dir.path().join("invalid.pdf");
        let failed = print_by_template(
            &fail_set,
            b"not-a-json",
            Some("json"),
            &datas,
            &fail_path,
            "Printer-Label",
            &ctx,
        );
        assert_eq!(failed, 5, "模板解析失败按全部数据计数");
        assert!(!dir.path().join("invalid_0.pdf").exists());
        assert!(fail_bitmap.records().is_empty());

        // 无扩展名路径同样追加批次序号。
        let no_ext_path = dir.path().join("noext");
        let failed = print_by_template(
            &set,
            &template,
            Some("json"),
            &datas[..1],
            &no_ext_path,
            "Printer-Label",
            &ctx,
        );
        assert_eq!(failed, 0, "单数据批应打印成功");
        assert!(dir.path().join("noext_0.pdf").is_file());
    }

    #[test]
    fn should_count_failures_for_generation_write_and_print() {
        let dir = TempDir::new("batch-failures");
        let set = backends(
            Arc::new(FakeBitmap::new(Some(72))),
            Arc::new(FakeDoc::new()),
            Arc::new(FakeHtml::new()),
            empty_fonts("batch-failures-fonts"),
            None,
        );
        let datas = five_datas();
        let mut ctx = PdfPrintContext::create_default();
        ctx.dpi = 72.0;

        // 页面尺寸非法（显式 0）→ PDF 生成失败：按各批数据数累计（4 + 1）。
        let zero_dim = br#"{"printAttribute":{"printPaperWidth":0,"printPaperHeight":0,"printPaperColNum":2,"printPaperRowNum":2}}"#;
        let failed = print_by_template(
            &set,
            zero_dim,
            Some("json"),
            &datas,
            &dir.path().join("zero.pdf"),
            "Printer-Label",
            &ctx,
        );
        assert_eq!(failed, 5);
        assert!(!dir.path().join("zero_0.pdf").exists());

        // 输出目录不存在 → PDF 写入失败：按各批数据数累计。
        let template = json_template(2, 2, 1, 60.0, 40.0);
        let missing_dir = dir.path().join("missing-dir").join("write.pdf");
        let failed = print_by_template(
            &set,
            &template,
            Some("json"),
            &datas,
            &missing_dir,
            "Printer-Label",
            &ctx,
        );
        assert_eq!(failed, 5);

        // 打印失败：PDF 已写出，按各批数据数累计。
        let fonts = Arc::new(empty_fonts("batch-print-fail"));
        let print_fail_set = RenderBackends::new(
            Arc::new(NoopRaw),
            Arc::new(FakeDoc::new()),
            Arc::new(FailingBitmap),
            Arc::new(FakeHtml::new()),
            fonts,
            None,
        );
        let print_path = dir.path().join("printfail.pdf");
        let failed = print_by_template(
            &print_fail_set,
            &template,
            Some("json"),
            &datas,
            &print_path,
            "Printer-Label",
            &ctx,
        );
        assert_eq!(failed, 5);
        assert!(dir.path().join("printfail_0.pdf").is_file());
        assert!(dir.path().join("printfail_1.pdf").is_file());

        // dataNums 为 0：按单页处理（不除零），生成空数据页面并成功打印。
        let bitmap = Arc::new(FakeBitmap::new(Some(72)));
        let zero_nums_set = backends(
            Arc::clone(&bitmap),
            Arc::new(FakeDoc::new()),
            Arc::new(FakeHtml::new()),
            empty_fonts("batch-zero-nums"),
            None,
        );
        let zero_nums = json_template(0, 0, 1, 60.0, 40.0);
        let zero_nums_path = dir.path().join("zeronums.pdf");
        let failed = print_by_template(
            &zero_nums_set,
            &zero_nums,
            Some("json"),
            &datas,
            &zero_nums_path,
            "Printer-Label",
            &ctx,
        );
        assert_eq!(failed, 0);
        assert!(dir.path().join("zeronums_0.pdf").is_file());
        assert_eq!(bitmap.records().len(), 1);
        assert_eq!(bitmap.records()[0].pages.len(), 1);
    }

    #[test]
    fn should_decode_xml_fallback_for_unregistered_or_missing_format() {
        let dir = TempDir::new("xml-fallback");
        let datas = five_datas();
        let mut ctx = PdfPrintContext::create_default();
        ctx.dpi = 72.0;
        let template = xml_template(2, 2, 1, 60.0, 40.0);
        for (label, format) in [("unregistered", Some("rdlx")), ("missing", None)] {
            let bitmap = Arc::new(FakeBitmap::new(Some(72)));
            let set = backends(
                Arc::clone(&bitmap),
                Arc::new(FakeDoc::new()),
                Arc::new(FakeHtml::new()),
                empty_fonts(&format!("xml-fallback-{label}")),
                None,
            );
            let pdf_path = dir.path().join(format!("{label}.pdf"));
            let failed = print_by_template(
                &set,
                &template,
                format,
                &datas,
                &pdf_path,
                "Printer-Label",
                &ctx,
            );
            assert_eq!(failed, 0, "{label} 格式应回退 XML 解码成功");
            assert!(dir.path().join(format!("{label}_0.pdf")).is_file());
            assert_eq!(bitmap.records().len(), 2);
        }
    }

    #[test]
    fn should_use_effective_dpi_and_clamp_copies_for_template() {
        let dir = TempDir::new("dpi-copies");
        let template = json_template(1, 1, 0, 60.0, 40.0);
        let datas = vec![print_data("A")];
        let ctx = PdfPrintContext::create_default();

        // ctx.dpi=0 → 打印机 DPI 144；份数 0 按 1 处理。
        let bitmap = Arc::new(FakeBitmap::new(Some(144)));
        let set = backends(
            Arc::clone(&bitmap),
            Arc::new(FakeDoc::new()),
            Arc::new(FakeHtml::new()),
            empty_fonts("dpi-144"),
            None,
        );
        let failed = print_by_template(
            &set,
            &template,
            Some("json"),
            &datas,
            &dir.path().join("dpi144.pdf"),
            "Printer-Label",
            &ctx,
        );
        assert_eq!(failed, 0);
        let records = bitmap.records();
        assert_eq!(records[0].copies, 1);
        assert_eq!(
            (records[0].pages[0].width_px, records[0].pages[0].height_px),
            (340, 227)
        );

        // 打印机 DPI 不可用 → 回退 300。
        let bitmap_300 = Arc::new(FakeBitmap::new(None));
        let set_300 = backends(
            Arc::clone(&bitmap_300),
            Arc::new(FakeDoc::new()),
            Arc::new(FakeHtml::new()),
            empty_fonts("dpi-300"),
            None,
        );
        let failed = print_by_template(
            &set_300,
            &template,
            Some("json"),
            &datas,
            &dir.path().join("dpi300.pdf"),
            "Printer-Label",
            &ctx,
        );
        assert_eq!(failed, 0);
        let records_300 = bitmap_300.records();
        assert_eq!(
            (
                records_300[0].pages[0].width_px,
                records_300[0].pages[0].height_px
            ),
            (709, 472)
        );

        // 显式份数 3 保留。
        let copy_template = json_template(1, 1, 3, 60.0, 40.0);
        let bitmap_3 = Arc::new(FakeBitmap::new(Some(72)));
        let set_3 = backends(
            Arc::clone(&bitmap_3),
            Arc::new(FakeDoc::new()),
            Arc::new(FakeHtml::new()),
            empty_fonts("copies-3"),
            None,
        );
        let failed = print_by_template(
            &set_3,
            &copy_template,
            Some("json"),
            &datas,
            &dir.path().join("copies3.pdf"),
            "Printer-Label",
            &ctx,
        );
        assert_eq!(failed, 0);
        assert_eq!(bitmap_3.records()[0].copies, 3);
    }

    /// 构造队列服务与临时用户目录设置。
    ///
    /// 形参 `dir`：临时目录（作为 `user_dir`）；
    /// 形参 `bitmap`：位图后端；
    /// 形参 `doc`：文档后端。
    fn build_queue(
        dir: &TempDir,
        bitmap: Arc<FakeBitmap>,
        doc: Arc<FakeDoc>,
    ) -> (PrintQueueService, Arc<PrintTaskManager>, Arc<PrintSettings>) {
        let fonts = Arc::new(empty_fonts("enqueue-fonts"));
        let set = RenderBackends::new(
            Arc::new(NoopRaw),
            doc,
            bitmap,
            Arc::new(FakeHtml::new()),
            Arc::clone(&fonts),
            None,
        );
        let tasks = Arc::new(PrintTaskManager::new());
        let callback = Arc::new(PrintCallbackExecutor::new());
        let settings = Arc::new(PrintSettings {
            user_dir: dir.path().to_path_buf(),
            ..PrintSettings::default()
        });
        let catalog = Arc::new(StaticCatalog {
            names: vec!["Printer-Label".to_owned()],
        });
        let service = PrintQueueService::new(
            set,
            Arc::clone(&tasks),
            callback,
            Arc::clone(&settings),
            fonts,
            None,
            catalog,
        );
        (service, tasks, settings)
    }

    #[test]
    fn should_enqueue_optilabel_template_to_pdf_flow() {
        let dir = TempDir::new("enqueue-template");
        let bitmap = Arc::new(FakeBitmap::new(Some(72)));
        let doc = Arc::new(FakeDoc::new());
        let (service, tasks, settings) = build_queue(&dir, Arc::clone(&bitmap), doc);
        let request = PrintRequest {
            print_service_name: Some("Printer-Label".to_owned()),
            temp_data_byte: Some(json_template(1, 1, 1, 60.0, 40.0)),
            print_datas: Some(vec![print_data("A")]),
            ..PrintRequest::default()
        };
        let mut ctx = PdfPrintContext::create_default();
        ctx.dpi = 72.0;
        let task_id = tasks.submit();
        let handle = enqueue_optilabel(
            &service,
            &request,
            ContentSource::Template,
            RenderMode::Vector,
            true,
            Some("json".to_owned()),
            ctx,
            &task_id,
            None,
        )
        .expect("模板任务入队应成功");
        let result = handle
            .wait_result(Duration::from_secs(5))
            .expect("任务应完成");
        assert_eq!(result.status, PrintTaskStatus::Success);
        assert_eq!(result.result_msg.as_deref(), Some("打印成功"));
        assert_eq!(
            tasks.query(&task_id).map(|item| item.status),
            Some(PrintTaskStatus::Success)
        );
        let records = bitmap.records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].printer, "Printer-Label");
        assert_eq!(records[0].pages.len(), 1);

        let date_dir = settings
            .user_dir
            .join("pdf")
            .join(Local::now().date_naive().format("%Y-%m-%d").to_string());
        assert!(date_dir.is_dir(), "应在 user_dir/pdf/yyyy-MM-dd 生成目录");
        let pdf_files: Vec<PathBuf> = fs::read_dir(&date_dir)
            .expect("应可读取 PDF 目录")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "pdf"))
            .collect();
        assert_eq!(pdf_files.len(), 1, "应生成一个批次 PDF 文件");
        let name = pdf_files[0]
            .file_name()
            .and_then(|name| name.to_str())
            .expect("文件名应为 UTF-8");
        assert!(name.ends_with("_0.pdf"), "批次文件应带 _0 后缀: {name}");
        assert!(!name.starts_with("AR"), "模板文件名不应带 AR 前缀: {name}");
        assert!(
            fs::read(&pdf_files[0])
                .expect("应可读取批次 PDF")
                .starts_with(b"%PDF-")
        );
    }

    #[test]
    fn should_enqueue_optilabel_pdf_fast_path_and_validate_lazily() {
        let dir = TempDir::new("enqueue-pdf");
        let bitmap = Arc::new(FakeBitmap::new(Some(72)));
        let doc = Arc::new(FakeDoc::new());
        let (service, tasks, settings) = build_queue(&dir, bitmap, Arc::clone(&doc));

        // 打印机名缺失：源 null 名称拼接为「打印机服务不存在: null」。
        let error = enqueue_optilabel(
            &service,
            &PrintRequest::default(),
            ContentSource::Template,
            RenderMode::Vector,
            true,
            Some("json".to_owned()),
            PdfPrintContext::create_default(),
            "task-null-printer",
            None,
        )
        .expect_err("打印机名缺失应报错");
        assert_eq!(error, PrintError::system("打印机服务不存在: null"));

        // 打印机不存在优先于数据校验报系统错误。
        let empty_request = PrintRequest {
            print_service_name: Some("Unknown".to_owned()),
            ..PrintRequest::default()
        };
        let error = enqueue_optilabel(
            &service,
            &empty_request,
            ContentSource::Template,
            RenderMode::Vector,
            true,
            Some("json".to_owned()),
            PdfPrintContext::create_default(),
            "task-missing",
            None,
        )
        .expect_err("打印机不存在应报错");
        assert_eq!(error, PrintError::system("打印机服务不存在: Unknown"));

        // 组装错误直接返回（不产生任务更新）。
        let bad_request = PrintRequest {
            print_service_name: Some("Printer-Label".to_owned()),
            ..PrintRequest::default()
        };
        let error = enqueue_optilabel(
            &service,
            &bad_request,
            ContentSource::Template,
            RenderMode::Vector,
            true,
            Some("json".to_owned()),
            PdfPrintContext::create_default(),
            "task-empty",
            None,
        )
        .expect_err("打印数据为空应报错");
        assert_eq!(error, PrintError::system("打印数据为空"));

        // 成品 PDF 直投路径：文档投递收到原始字节。
        let pdf_request = PrintRequest {
            print_service_name: Some("Printer-Label".to_owned()),
            pdf_data: Some(b"%PDF-1.4".to_vec()),
            ..PrintRequest::default()
        };
        let task_id = tasks.submit();
        let handle = enqueue_optilabel(
            &service,
            &pdf_request,
            ContentSource::Pdf,
            RenderMode::Raw,
            false,
            None,
            PdfPrintContext::create_default(),
            &task_id,
            None,
        )
        .expect("PDF 任务入队应成功");
        let result = handle
            .wait_result(Duration::from_secs(5))
            .expect("任务应完成");
        assert_eq!(result.status, PrintTaskStatus::Success);
        let records = doc.records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].printer, "Printer-Label");
        assert_eq!(records[0].datatype, "RAW");
        assert_eq!(records[0].bytes, b"%PDF-1.4");
        assert!(
            settings
                .user_dir
                .join("pdf")
                .join(Local::now().date_naive().format("%Y-%m-%d").to_string())
                .is_dir()
        );
    }
}
