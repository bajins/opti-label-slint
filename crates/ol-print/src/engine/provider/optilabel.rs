//! OPTI_LABEL 打印 Provider：内容来源解析、按来源校验、模板准备与三模式队列打印。
//!
//! 核心逻辑逐段对齐源 `OptiLabelPrintProviderImpl.print`：
//! - 内容来源优先级 `filePath > htmlData > jsonData > xmlData > pdfData(非空) >
//!   textData > imageData > svgData > labelTempData`；`filePath` 读取本地文件并按最后一个
//!   `.` 之后的扩展名嗅探类型、注入对应字段，未注册扩展名报 `不支持的文件类型`；
//! - 按来源校验必填参数（HTML/PDF/TEXT/IMAGE/SVG 缺字段为业务错误 5000，TEMPLATE 的
//!   `labelTempData`/`printDatas` 为 4001），随后解析物理打印机名（5000
//!   `打印服务[...]未找到`）；
//! - 模板准备把 `jsonData`/`xmlData`（明文或 Base64）解码为 UTF-8 字节写入
//!   `tempDataByte`，均缺失时直接取 `labelTempData`；
//! - 渲染路由参数未显式传入时取全局设置；同步模式等待队列结果 60 秒，异步/回调模式
//!   立即返回任务 ID；
//! - 错误分层与源一致：来源解析、参数校验、打印机名解析位于外层（系统错误不包装、
//!   业务错误原样透传）；主体系统错误按 P3a 单层口径包装为 `打印服务异常:{cause}`，
//!   业务错误（同步失败/超时）不包装。
//!
//! 设计意图：Provider 只做参数解析与模式分流，内容组装、PDF 路径生成与入队由
//! `enqueue_optilabel` 承担，精确同名打印机匹配在队列内完成。

use std::fs;
use std::time::Duration;

use ol_core::model::PrtToolType;
use ol_core::print::context::PageOrientation;
use ol_core::print::context::PdfPrintContext;
use ol_core::print::decode::is_registered_format;
use tracing::error;
use tracing::info;
use tracing::warn;

use crate::engine::error::{CODE_UNKNOWN, PrintError};
use crate::engine::optilabel_utils::enqueue_optilabel;
use crate::engine::provider::PrintProvider;
use crate::engine::provider::PrintRuntime;
use crate::engine::provider::check_label_temp_data;
use crate::engine::provider::check_print_datas;
use crate::engine::provider::check_route_params;
use crate::engine::provider::require_print_name;
use crate::engine::queue::PrintQueueHandle;
use crate::engine::queue::SYNC_WAIT_TIMEOUT;
use crate::engine::request::{ContentSource, ContentValue, PrintRequest, RenderMode};
use crate::engine::settings::PrintSettings;
use crate::engine::task_types::PrintTaskStatus;

/// 异步模式标识（对齐源 `MODE_ASYNC`）。
const MODE_ASYNC: &str = "async";

/// 同步模式标识（默认，对齐源 `MODE_SYNC`）。
const MODE_SYNC: &str = "sync";

/// 系统错误外层包装前缀（P3a 单层口径，对齐源 `PrintSystemException("打印服务异常:", e)`）。
const SERVICE_ERROR_PREFIX: &str = "打印服务异常:";

/// OPTI_LABEL 打印 Provider。
#[derive(Debug, Clone, Copy, Default)]
pub struct OptiLabelPrintProvider;

impl OptiLabelPrintProvider {
    /// 创建 OPTI_LABEL 打印 Provider。
    pub fn new() -> Self {
        Self
    }
}

impl PrintProvider for OptiLabelPrintProvider {
    /// 返回 OPTI_LABEL 工具类型。
    fn tool_type(&self) -> PrtToolType {
        PrtToolType::OptiLabel
    }

    /// 执行 PDF 标签打印。
    ///
    /// 形参 `request`：打印请求，回写物理打印机名与派生模板字节；
    /// 形参 `env`：运行期端口与资源集合。
    ///
    /// 同步模式成功返回 `打印成功`，异步/回调模式返回任务 ID；业务错误与系统错误分别
    /// 以 [`PrintError`] 变体返回，系统错误按 P3a 口径包装为 `打印服务异常:{cause}`。
    fn print(&self, request: &mut PrintRequest, env: &PrintRuntime) -> Result<String, PrintError> {
        // 以下三段与源一致位于外层：文件读取/扩展名嗅探的系统错误与参数/打印机名业务
        // 错误均不做外层包装。
        let source = resolve_content_source(request)?;
        check_params_by_source(request, source)?;
        require_print_name(request, &env.names)?;
        // 源 isPresent(String) 为非空判定（非 trim）：空串按未传处理，空白串视为已传。
        let print_mode = request
            .print_mode
            .as_deref()
            .filter(|mode| !mode.is_empty())
            .unwrap_or(MODE_SYNC)
            .to_owned();
        let callback_url = request.callback_url.clone();
        info!(
            source = %source,
            print_mode = %print_mode,
            // 源日志只区分 callbackUrl 是否传入（null 判定），与分支的非空判定不同。
            callback = callback_url.is_some(),
            "PDF标签打印开始"
        );
        let outcome = run_print(request, env, source, &print_mode, callback_url);
        match outcome {
            Ok(message) => Ok(message),
            // 业务异常（同步失败/超时）直接向上返回，不包装为系统异常。
            Err(error @ PrintError::Business { .. }) => Err(error),
            Err(PrintError::System(cause)) => {
                error!(error = %cause, "PDF标签打印出错");
                Err(PrintError::System(format!("{SERVICE_ERROR_PREFIX}{cause}")))
            }
        }
    }
}

/// 执行外层校验之后的打印主体（对齐源 `print` 的 try 块）。
///
/// 形参 `request`：打印请求，回写 `tempDataByte`；
/// 形参 `env`：运行期端口与资源集合；
/// 形参 `source`：已解析的内容来源；
/// 形参 `print_mode`：已解析的调用模式（非空，默认 `sync`）；
/// 形参 `callback_url`：回调地址（分支处判定非空）。
///
/// 准备模板、解析渲染参数、提交任务并入队后按模式返回：回调优先，其次异步，最后同步
/// 等待结果。
fn run_print(
    request: &mut PrintRequest,
    env: &PrintRuntime,
    source: ContentSource,
    print_mode: &str,
    callback_url: Option<String>,
) -> Result<String, PrintError> {
    prepare_template_source(request, source)?;
    let render_mode = resolve_render_mode(request, &env.settings);
    let content_to_pdf = resolve_content_to_pdf(request, source, &env.settings);
    let template_format = resolve_template_format(request, source, &env.settings);
    let ctx = build_print_context(request, &env.settings)?;
    // 先生成任务 ID 并登记，再提交队列（源顺序一致；入队失败的任务停留在 PENDING）。
    let task_id = env.tasks.submit();
    let handle = enqueue_optilabel(
        &env.queue,
        request,
        source,
        render_mode,
        content_to_pdf,
        Some(template_format),
        ctx,
        &task_id,
        callback_url.clone(),
    )?;
    if callback_url.as_deref().is_some_and(|url| !url.is_empty()) {
        // 回调模式：立即返回 taskId，完成时由队列异步回调。
        return Ok(task_id);
    }
    if print_mode.eq_ignore_ascii_case(MODE_ASYNC) {
        // 异步模式：立即返回 taskId，调用方凭 taskId 查询。
        return Ok(task_id);
    }
    await_sync(&handle, SYNC_WAIT_TIMEOUT)
}

/// 解析内容来源（对齐源 `resolveContentSource`）。
///
/// 形参 `request`：打印请求；`filePath` 命中时回写按扩展名注入的内容字段。
///
/// 优先级：`filePath > htmlData > jsonData > xmlData > pdfData(非空) > textData >
/// imageData > svgData`，全部缺失时回退 `TEMPLATE`（`labelTempData` 直传）。
fn resolve_content_source(request: &mut PrintRequest) -> Result<ContentSource, PrintError> {
    if request
        .file_path
        .as_deref()
        .is_some_and(|path| !path.is_empty())
    {
        return load_from_file(request);
    }
    if content_is_present(request.html_data.as_ref()) {
        return Ok(ContentSource::Html);
    }
    if content_is_present(request.json_data.as_ref()) {
        return Ok(ContentSource::Template);
    }
    if content_is_present(request.xml_data.as_ref()) {
        return Ok(ContentSource::Template);
    }
    if request
        .pdf_data
        .as_ref()
        .is_some_and(|bytes| !bytes.is_empty())
    {
        return Ok(ContentSource::Pdf);
    }
    if content_is_present(request.text_data.as_ref()) {
        return Ok(ContentSource::Text);
    }
    if content_is_present(request.image_data.as_ref()) {
        return Ok(ContentSource::Image);
    }
    if content_is_present(request.svg_data.as_ref()) {
        return Ok(ContentSource::Svg);
    }
    Ok(ContentSource::Template)
}

/// 从本地文件读取字节，按扩展名嗅探内容类型并注入请求字段（对齐源 `loadFromFile`）。
///
/// 形参 `request`：打印请求（读取 `filePath`，命中时回写对应内容字段）。
///
/// 扩展名取最后一个 `.` 之后的部分并转小写；无 `.` 时为空串（源
/// `lastIndexOf` 为负时显式取空串）。读取失败返回系统错误 `读取文件失败: {path}`；
/// 未识别且非已注册格式的扩展名返回系统错误 `不支持的文件类型: {ext}`。
fn load_from_file(request: &mut PrintRequest) -> Result<ContentSource, PrintError> {
    let file_path = request.file_path.clone().unwrap_or_default();
    let bytes = match fs::read(&file_path) {
        Ok(bytes) => bytes,
        Err(error) => {
            warn!(path = %file_path, %error, "读取文件失败");
            return Err(PrintError::system(format!("读取文件失败: {file_path}")));
        }
    };
    let ext = match file_path.rfind('.') {
        Some(index) => file_path[index + 1..].to_lowercase(),
        None => String::new(),
    };
    match ext.as_str() {
        "pdf" => {
            request.pdf_data = Some(bytes);
            Ok(ContentSource::Pdf)
        }
        "html" | "htm" => {
            request.html_data = Some(ContentValue::Bytes(bytes));
            Ok(ContentSource::Html)
        }
        // 模板文件字节直接写入 tempDataByte（prepareTemplateSource 会跳过）。
        "json" | "xml" => {
            request.temp_data_byte = Some(bytes);
            Ok(ContentSource::Template)
        }
        "txt" => {
            request.text_data = Some(ContentValue::Bytes(bytes));
            Ok(ContentSource::Text)
        }
        "png" | "jpg" | "jpeg" | "gif" | "bmp" | "tif" | "tiff" => {
            request.image_data = Some(ContentValue::Bytes(bytes));
            Ok(ContentSource::Image)
        }
        "svg" => {
            request.svg_data = Some(ContentValue::Bytes(bytes));
            Ok(ContentSource::Svg)
        }
        // 已注册模板格式扩展名（如 yaml）：视为模板文件。
        _ if is_registered_format(&ext) => {
            request.temp_data_byte = Some(bytes);
            Ok(ContentSource::Template)
        }
        _ => Err(PrintError::system(format!("不支持的文件类型: {ext}"))),
    }
}

/// 按内容来源校验必填参数（对齐源 `checkParamsBySource`）。
///
/// 形参 `request`：打印请求；
/// 形参 `source`：已解析的内容来源。
///
/// 先校验路由参数（4001）；HTML/PDF/TEXT/IMAGE/SVG 的对应字段缺失为业务错误 5000；
/// TEMPLATE 在 `tempDataByte` 为空且 `jsonData`/`xmlData` 均缺失时要求 `labelTempData`
/// （4001），随后始终要求 `printDatas`（4001）。
fn check_params_by_source(request: &PrintRequest, source: ContentSource) -> Result<(), PrintError> {
    check_route_params(request)?;
    match source {
        ContentSource::Html => require_content_present(request.html_data.as_ref(), "htmlData"),
        ContentSource::Template => {
            if request
                .temp_data_byte
                .as_ref()
                .is_none_or(|bytes| bytes.is_empty())
                && !content_is_present(request.json_data.as_ref())
                && !content_is_present(request.xml_data.as_ref())
            {
                check_label_temp_data(request)?;
            }
            check_print_datas(request)
        }
        ContentSource::Pdf => require_bytes_non_empty(request.pdf_data.as_ref(), "pdfData"),
        ContentSource::Text => require_content_present(request.text_data.as_ref(), "textData"),
        ContentSource::Image => require_content_present(request.image_data.as_ref(), "imageData"),
        ContentSource::Svg => require_content_present(request.svg_data.as_ref(), "svgData"),
    }
}

/// 准备模板源，把模板字节统一写入 `tempDataByte`（对齐源 `prepareTemplateSource`）。
///
/// 形参 `request`：打印请求（可能回写 `tempDataByte`）；
/// 形参 `source`：已解析的内容来源。
///
/// 仅 TEMPLATE 处理：`tempDataByte` 非空时跳过（`filePath` 已在读取时写入）；否则
/// `jsonData` 优先、其次 `xmlData` 解码写入；均缺失时直接取 `labelTempData`。
fn prepare_template_source(
    request: &mut PrintRequest,
    source: ContentSource,
) -> Result<(), PrintError> {
    if source != ContentSource::Template {
        return Ok(());
    }
    if request
        .temp_data_byte
        .as_ref()
        .is_some_and(|bytes| !bytes.is_empty())
    {
        return Ok(());
    }
    let inline = request
        .json_data
        .as_ref()
        .filter(|value| content_value_is_present(value))
        .or_else(|| {
            request
                .xml_data
                .as_ref()
                .filter(|value| content_value_is_present(value))
        });
    let decoded = match inline {
        Some(value) => Some(decode_inline_template(value)?),
        None => None,
    };
    match decoded {
        Some(bytes) => request.temp_data_byte = Some(bytes),
        None => request.temp_data_byte = request.label_temp_data.clone(),
    }
    Ok(())
}

/// 把直接传入的模板内容解码为 UTF-8 字节（对齐源 `decodeInlineTemplate`）。
///
/// 形参 `value`：模板内容值（明文或 Base64 文本/字节形态）。
///
/// 解码文本为空时返回系统错误 `模板内容为空`（源同）。
fn decode_inline_template(value: &ContentValue) -> Result<Vec<u8>, PrintError> {
    let text = value
        .decode_text()
        .filter(|text| !text.is_empty())
        .ok_or_else(|| PrintError::system("模板内容为空"))?;
    Ok(text.into_bytes())
}

/// 解析渲染模式（对齐源 `resolveRenderMode`）。
///
/// 形参 `request`：打印请求（读取 `printRenderMode`）；
/// 形参 `settings`：打印设置（提供默认渲染模式）。
///
/// 显式非空名称按别名解析，否则使用全局默认名称解析（未知名称回退 `Vector`）。
fn resolve_render_mode(request: &PrintRequest, settings: &PrintSettings) -> RenderMode {
    match request
        .print_render_mode
        .as_deref()
        .filter(|mode| !mode.is_empty())
    {
        Some(mode) => RenderMode::from_name(mode),
        None => RenderMode::from_name(&settings.default_render_mode),
    }
}

/// 解析是否先将内容转为 PDF（对齐源 `resolveContentToPdf`）。
///
/// 形参 `request`：打印请求（读取 `contentToPdf`）；
/// 形参 `source`：已解析的内容来源；
/// 形参 `settings`：打印设置（提供默认开关）。
///
/// 显式值优先；否则仅 TEMPLATE/HTML 跟随全局开关，其余来源恒为 `false`。
fn resolve_content_to_pdf(
    request: &PrintRequest,
    source: ContentSource,
    settings: &PrintSettings,
) -> bool {
    request.content_to_pdf.unwrap_or(
        matches!(source, ContentSource::Template | ContentSource::Html)
            && settings.default_content_to_pdf,
    )
}

/// 解析模板格式（对齐源 `resolveTemplateFormat`）。
///
/// 形参 `request`：打印请求（读取 `templateFormat` 与 `jsonData`）；
/// 形参 `source`：已解析的内容来源；
/// 形参 `settings`：打印设置（提供默认模板格式）。
///
/// 显式非空值优先；TEMPLATE 来源按 `jsonData` 是否存在推断 `json`/`xml`（`filePath`
/// 写入的 `tempDataByte` 不参与推断，与源一致）；其余来源取全局默认。
fn resolve_template_format(
    request: &PrintRequest,
    source: ContentSource,
    settings: &PrintSettings,
) -> String {
    if let Some(format) = request
        .template_format
        .as_deref()
        .filter(|format| !format.is_empty())
    {
        return format.to_owned();
    }
    if source == ContentSource::Template {
        return if content_is_present(request.json_data.as_ref()) {
            "json".to_owned()
        } else {
            "xml".to_owned()
        };
    }
    settings.default_template_format.clone()
}

/// 构建打印渲染上下文（对齐源 `buildPrintContext`）。
///
/// 形参 `request`：打印请求（读取 `textToOutlines`/`embedSubset` 显式值）；
/// 形参 `settings`：打印设置（DPI 与两个默认开关）。
///
/// DPI 取自全局设置，方向固定纵向、份数固定 1（模板方向/份数由模板属性读取，不依赖
/// 上下文）；显式值优先，否则取全局默认。
fn build_print_context(
    request: &PrintRequest,
    settings: &PrintSettings,
) -> Result<PdfPrintContext, PrintError> {
    let text_to_outlines = request
        .text_to_outlines
        .unwrap_or(settings.default_text_to_outlines);
    let embed_subset = request
        .embed_subset
        .unwrap_or(settings.default_embed_subset);
    PdfPrintContext::new(
        settings.print_dpi as f32,
        PageOrientation::Portrait,
        1,
        text_to_outlines,
        embed_subset,
    )
    .map_err(|error| PrintError::system(error.to_string()))
}

/// 同步等待打印结果（对齐源 `awaitSync`）。
///
/// 形参 `handle`：入队返回的等待句柄；
/// 形参 `timeout`：最长等待时间。
///
/// 任务成功返回 `打印成功`；任务失败返回业务错误 5000（消息取任务结果，空时回退
/// `打印失败`）；等待超时返回业务错误 5000 `打印超时`（任务继续在队列中执行）。
fn await_sync(handle: &PrintQueueHandle, timeout: Duration) -> Result<String, PrintError> {
    match handle.wait_result(timeout) {
        Ok(result) if result.status == PrintTaskStatus::Success => Ok("打印成功".to_owned()),
        Ok(result) => Err(PrintError::business(
            CODE_UNKNOWN,
            result.result_msg.unwrap_or_else(|| "打印失败".to_owned()),
        )),
        Err(error) => Err(error),
    }
}

/// 判断内容值是否有效非空（对齐源 `isPresent(Object)`：`byte[]` 看长度、`String` 看非空）。
///
/// 形参 `value`：内容值引用。
fn content_value_is_present(value: &ContentValue) -> bool {
    match value {
        ContentValue::Bytes(bytes) => !bytes.is_empty(),
        ContentValue::Text(text) => !text.is_empty(),
    }
}

/// 判断可选内容字段是否有效非空。
///
/// 形参 `value`：内容字段；`None` 视为空。
fn content_is_present(value: Option<&ContentValue>) -> bool {
    value.is_some_and(content_value_is_present)
}

/// 校验内容字段有效非空，为空返回业务错误 5000 `参数 {name} 不能为空`（对齐源
/// `requirePresent`）。
///
/// 形参 `value`：内容字段；
/// 形参 `name`：参数名（错误文案）。
fn require_content_present(value: Option<&ContentValue>, name: &str) -> Result<(), PrintError> {
    if content_is_present(value) {
        Ok(())
    } else {
        Err(PrintError::business(
            CODE_UNKNOWN,
            format!("参数 {name} 不能为空"),
        ))
    }
}

/// 校验字节字段非空，为空返回业务错误 5000 `参数 {name} 不能为空`（对齐源
/// `requireNonEmpty`）。
///
/// 形参 `value`：字节字段；
/// 形参 `name`：参数名（错误文案）。
fn require_bytes_non_empty(value: Option<&Vec<u8>>, name: &str) -> Result<(), PrintError> {
    if value.is_some_and(|bytes| !bytes.is_empty()) {
        Ok(())
    } else {
        Err(PrintError::business(
            CODE_UNKNOWN,
            format!("参数 {name} 不能为空"),
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::Duration;

    use ol_core::crypto::b64_encode;
    use ol_core::model::PrtToolType;
    use ol_core::print::context::PageOrientation;
    use ol_core::print::data::PrintData;
    use serde_json::Value;

    use super::{
        OptiLabelPrintProvider, await_sync, build_print_context, check_params_by_source,
        decode_inline_template, load_from_file, prepare_template_source, resolve_content_source,
        resolve_content_to_pdf, resolve_render_mode, resolve_template_format,
    };
    use crate::engine::error::PrintError;
    use crate::engine::provider::PrintProvider;
    use crate::engine::queue::{PrintQueueHandle, SyncReply};
    use crate::engine::request::{ContentSource, ContentValue, PrintRequest, RenderMode};
    use crate::engine::settings::PrintSettings;
    use crate::engine::task_types::{PrintTaskResult, PrintTaskStatus};
    use crate::fonts::test_support::TempDir;

    /// 构造带路由必填字段的基础请求。
    ///
    /// 形参 `printer`：逻辑打印机名。
    fn base_request(printer: &str) -> PrintRequest {
        PrintRequest {
            prt_tool_type: Some(PrtToolType::OptiLabel.code()),
            print_service_name: Some(printer.to_owned()),
            ..PrintRequest::default()
        }
    }

    /// 构造单行打印数据。
    ///
    /// 形参 `value`：`name` 字段值。
    fn print_row(value: &str) -> PrintData {
        let mut row = PrintData::new();
        row.insert("name".to_owned(), Value::String(value.to_owned()));
        row
    }

    /// 构造任务结果快照。
    ///
    /// 形参 `status`：任务状态；
    /// 形参 `result_msg`：结果消息。
    fn task_result(status: PrintTaskStatus, result_msg: Option<&str>) -> PrintTaskResult {
        PrintTaskResult {
            task_id: Some("task".to_owned()),
            status,
            result_msg: result_msg.map(str::to_owned),
            create_time: 0,
            finish_time: 1,
        }
    }

    #[test]
    fn should_expose_optilabel_tool_type() {
        assert_eq!(
            OptiLabelPrintProvider::new().tool_type(),
            PrtToolType::OptiLabel
        );
    }

    #[test]
    fn should_resolve_content_source_in_priority_order() {
        let dir = TempDir::new("priority");
        let file = dir.path().join("content.txt");
        fs::write(&file, "FILE").expect("写入文件应成功");

        // filePath 最高优先级，并注入嗅探字段。
        let mut request = PrintRequest {
            file_path: Some(file.display().to_string()),
            html_data: Some(ContentValue::Text("<p>x</p>".to_owned())),
            json_data: Some(ContentValue::Text("{}".to_owned())),
            pdf_data: Some(vec![1]),
            ..PrintRequest::default()
        };
        assert_eq!(
            resolve_content_source(&mut request),
            Ok(ContentSource::Text)
        );
        assert_eq!(
            request.text_data,
            Some(ContentValue::Bytes(b"FILE".to_vec()))
        );

        // htmlData 优先于 json/xml/pdf 等。
        let mut request = PrintRequest {
            html_data: Some(ContentValue::Text("<p>x</p>".to_owned())),
            json_data: Some(ContentValue::Text("{}".to_owned())),
            xml_data: Some(ContentValue::Text("<model/>".to_owned())),
            pdf_data: Some(vec![1]),
            ..PrintRequest::default()
        };
        assert_eq!(
            resolve_content_source(&mut request),
            Ok(ContentSource::Html)
        );

        // 空串/空字节不算存在：空 htmlData 回退到 jsonData。
        let mut request = PrintRequest {
            html_data: Some(ContentValue::Text(String::new())),
            json_data: Some(ContentValue::Text("{}".to_owned())),
            ..PrintRequest::default()
        };
        assert_eq!(
            resolve_content_source(&mut request),
            Ok(ContentSource::Template)
        );
        let mut request = PrintRequest {
            html_data: Some(ContentValue::Bytes(Vec::new())),
            xml_data: Some(ContentValue::Text("<model/>".to_owned())),
            ..PrintRequest::default()
        };
        assert_eq!(
            resolve_content_source(&mut request),
            Ok(ContentSource::Template)
        );

        // pdfData 需长度大于 0；空字节回退到 textData。
        let mut request = PrintRequest {
            pdf_data: Some(vec![1, 2, 3]),
            text_data: Some(ContentValue::Text("text".to_owned())),
            ..PrintRequest::default()
        };
        assert_eq!(resolve_content_source(&mut request), Ok(ContentSource::Pdf));
        let mut request = PrintRequest {
            pdf_data: Some(Vec::new()),
            text_data: Some(ContentValue::Text("text".to_owned())),
            ..PrintRequest::default()
        };
        assert_eq!(
            resolve_content_source(&mut request),
            Ok(ContentSource::Text)
        );

        // text > image > svg，空值跳过。
        let mut request = PrintRequest {
            text_data: Some(ContentValue::Text(String::new())),
            image_data: Some(ContentValue::Text("aGk=".to_owned())),
            svg_data: Some(ContentValue::Text("<svg/>".to_owned())),
            ..PrintRequest::default()
        };
        assert_eq!(
            resolve_content_source(&mut request),
            Ok(ContentSource::Image)
        );
        let mut request = PrintRequest {
            image_data: Some(ContentValue::Bytes(Vec::new())),
            svg_data: Some(ContentValue::Text("<svg/>".to_owned())),
            ..PrintRequest::default()
        };
        assert_eq!(resolve_content_source(&mut request), Ok(ContentSource::Svg));

        // 全部缺失时回退 labelTempData 模板来源。
        let mut request = PrintRequest {
            label_temp_data: Some(b"<model/>".to_vec()),
            ..PrintRequest::default()
        };
        assert_eq!(
            resolve_content_source(&mut request),
            Ok(ContentSource::Template)
        );
    }

    #[test]
    fn should_load_from_file_sniff_extensions_and_inject_bytes() {
        let dir = TempDir::new("sniff");
        let data = b"DATA";

        /// 断言注入字段为原始文件字节。
        ///
        /// 形参 `request`：嗅探后的请求；
        /// 形参 `field`：期望字段名；
        /// 形参 `expected`：期望字节。
        fn assert_field(request: &PrintRequest, field: &str, expected: &[u8]) {
            let actual: Option<Vec<u8>> = match field {
                "pdf" => request.pdf_data.clone(),
                "html" => match request.html_data.as_ref() {
                    Some(ContentValue::Bytes(bytes)) => Some(bytes.clone()),
                    _ => None,
                },
                "template" => request.temp_data_byte.clone(),
                "text" => match request.text_data.as_ref() {
                    Some(ContentValue::Bytes(bytes)) => Some(bytes.clone()),
                    _ => None,
                },
                "image" => match request.image_data.as_ref() {
                    Some(ContentValue::Bytes(bytes)) => Some(bytes.clone()),
                    _ => None,
                },
                "svg" => match request.svg_data.as_ref() {
                    Some(ContentValue::Bytes(bytes)) => Some(bytes.clone()),
                    _ => None,
                },
                other => panic!("未知字段 {other}"),
            };
            assert_eq!(actual.as_deref(), Some(expected), "字段 {field}");
        }

        let cases: [(&str, ContentSource, &str); 14] = [
            ("a.pdf", ContentSource::Pdf, "pdf"),
            ("a.html", ContentSource::Html, "html"),
            ("a.htm", ContentSource::Html, "html"),
            ("a.json", ContentSource::Template, "template"),
            ("a.xml", ContentSource::Template, "template"),
            ("a.txt", ContentSource::Text, "text"),
            ("a.png", ContentSource::Image, "image"),
            ("a.jpg", ContentSource::Image, "image"),
            ("a.jpeg", ContentSource::Image, "image"),
            ("a.gif", ContentSource::Image, "image"),
            ("a.bmp", ContentSource::Image, "image"),
            ("a.tif", ContentSource::Image, "image"),
            ("a.tiff", ContentSource::Image, "image"),
            ("a.svg", ContentSource::Svg, "svg"),
        ];
        for (name, expected_source, field) in cases {
            let path = dir.path().join(name);
            fs::write(&path, data).expect("写入嗅探文件应成功");
            let mut request = PrintRequest {
                file_path: Some(path.display().to_string()),
                ..PrintRequest::default()
            };
            assert_eq!(
                load_from_file(&mut request),
                Ok(expected_source),
                "文件 {name}"
            );
            assert_field(&request, field, data);
        }

        // 扩展名大小写不敏感（源 toLowerCase(Locale.ROOT)）。
        let upper = dir.path().join("UPPER.PDF");
        fs::write(&upper, data).expect("写入大写扩展名文件应成功");
        let mut request = PrintRequest {
            file_path: Some(upper.display().to_string()),
            ..PrintRequest::default()
        };
        assert_eq!(load_from_file(&mut request), Ok(ContentSource::Pdf));
        assert_field(&request, "pdf", data);

        // 已注册格式扩展名（yaml）按模板字节处理。
        let yaml = dir.path().join("tpl.yaml");
        fs::write(&yaml, data).expect("写入 YAML 模板应成功");
        let mut request = PrintRequest {
            file_path: Some(yaml.display().to_string()),
            ..PrintRequest::default()
        };
        assert_eq!(load_from_file(&mut request), Ok(ContentSource::Template));
        assert_field(&request, "template", data);

        // TIFF 字节原样注入（保留 LE 魔数）。
        let tiff = dir.path().join("image.tif");
        fs::write(&tiff, b"II*\x00rest").expect("写入 TIFF 字节应成功");
        let mut request = PrintRequest {
            file_path: Some(tiff.display().to_string()),
            ..PrintRequest::default()
        };
        assert_eq!(load_from_file(&mut request), Ok(ContentSource::Image));
        assert_eq!(
            request.image_data,
            Some(ContentValue::Bytes(b"II*\x00rest".to_vec()))
        );
    }

    #[test]
    fn should_reject_unreadable_files_and_unsupported_extensions() {
        let dir = TempDir::new("bad-files");

        // 读取失败：缺失文件。
        let missing = dir.path().join("missing.pdf");
        let mut request = PrintRequest {
            file_path: Some(missing.display().to_string()),
            ..PrintRequest::default()
        };
        assert_eq!(
            load_from_file(&mut request),
            Err(PrintError::system(format!(
                "读取文件失败: {}",
                missing.display()
            )))
        );

        // 目录路径同样读取失败（源 Files.readAllBytes 对目录抛 IOException）。
        let directory = dir.path().join("subdir");
        fs::create_dir_all(&directory).expect("创建子目录应成功");
        let mut request = PrintRequest {
            file_path: Some(directory.display().to_string()),
            ..PrintRequest::default()
        };
        assert_eq!(
            load_from_file(&mut request),
            Err(PrintError::system(format!(
                "读取文件失败: {}",
                directory.display()
            )))
        );

        // 未注册扩展名：小写化后出现在错误文案中。
        for (name, expected) in [
            ("data.bin", "不支持的文件类型: bin"),
            ("DATA.BIN", "不支持的文件类型: bin"),
            // 无点号时源扩展名为空串。
            ("plain", "不支持的文件类型: "),
        ] {
            let path = dir.path().join(name);
            fs::write(&path, b"x").expect("写入文件应成功");
            let mut request = PrintRequest {
                file_path: Some(path.display().to_string()),
                ..PrintRequest::default()
            };
            assert_eq!(
                load_from_file(&mut request),
                Err(PrintError::system(expected)),
                "文件 {name}"
            );
        }
    }

    #[test]
    fn should_check_params_by_source_like_source() {
        // 路由参数缺失返回 4001。
        assert_eq!(
            check_params_by_source(&PrintRequest::default(), ContentSource::Template),
            Err(PrintError::business(4001, "参数 prtToolType 不能为空"))
        );
        let mut request = PrintRequest {
            prt_tool_type: Some(1),
            ..PrintRequest::default()
        };
        assert_eq!(
            check_params_by_source(&request, ContentSource::Template),
            Err(PrintError::business(4001, "参数 printServiceName 不能为空"))
        );
        request = base_request("Printer");

        // HTML：要求 htmlData 有效，错误码 5000。
        assert_eq!(
            check_params_by_source(&request, ContentSource::Html),
            Err(PrintError::business(5000, "参数 htmlData 不能为空"))
        );
        let mut html = request.clone();
        html.html_data = Some(ContentValue::Text(String::new()));
        assert_eq!(
            check_params_by_source(&html, ContentSource::Html),
            Err(PrintError::business(5000, "参数 htmlData 不能为空"))
        );
        html.html_data = Some(ContentValue::Text("<p>x</p>".to_owned()));
        assert_eq!(check_params_by_source(&html, ContentSource::Html), Ok(()));

        // TEMPLATE：tempDataByte 为空且无 json/xml 时要求 labelTempData（4001），随后始终要求 printDatas。
        assert_eq!(
            check_params_by_source(&request, ContentSource::Template),
            Err(PrintError::business(4001, "参数 labelTempData 不能为空"))
        );
        let mut label = request.clone();
        label.label_temp_data = Some(b"<model/>".to_vec());
        assert_eq!(
            check_params_by_source(&label, ContentSource::Template),
            Err(PrintError::business(4001, "参数 printDatas 不能为空"))
        );
        label.print_datas = Some(Vec::new());
        assert_eq!(
            check_params_by_source(&label, ContentSource::Template),
            Err(PrintError::business(4001, "参数 printDatas 不能为空"))
        );
        label.print_datas = Some(vec![print_row("A")]);
        assert_eq!(
            check_params_by_source(&label, ContentSource::Template),
            Ok(())
        );

        // tempDataByte 非空时跳过 labelTempData 校验。
        let mut temp = request.clone();
        temp.temp_data_byte = Some(b"<model/>".to_vec());
        assert_eq!(
            check_params_by_source(&temp, ContentSource::Template),
            Err(PrintError::business(4001, "参数 printDatas 不能为空"))
        );
        temp.print_datas = Some(vec![print_row("A")]);
        assert_eq!(
            check_params_by_source(&temp, ContentSource::Template),
            Ok(())
        );

        // jsonData/xmlData 任一存在即跳过 labelTempData 校验。
        let mut inline = request.clone();
        inline.xml_data = Some(ContentValue::Text("<model/>".to_owned()));
        inline.print_datas = Some(vec![print_row("A")]);
        assert_eq!(
            check_params_by_source(&inline, ContentSource::Template),
            Ok(())
        );

        // PDF：pdfData 为空或缺失返回 5000。
        assert_eq!(
            check_params_by_source(&request, ContentSource::Pdf),
            Err(PrintError::business(5000, "参数 pdfData 不能为空"))
        );
        let mut pdf = request.clone();
        pdf.pdf_data = Some(Vec::new());
        assert_eq!(
            check_params_by_source(&pdf, ContentSource::Pdf),
            Err(PrintError::business(5000, "参数 pdfData 不能为空"))
        );
        pdf.pdf_data = Some(vec![1]);
        assert_eq!(check_params_by_source(&pdf, ContentSource::Pdf), Ok(()));

        // TEXT/IMAGE/SVG：对应字段有效即可，错误码 5000。
        assert_eq!(
            check_params_by_source(&request, ContentSource::Text),
            Err(PrintError::business(5000, "参数 textData 不能为空"))
        );
        assert_eq!(
            check_params_by_source(&request, ContentSource::Image),
            Err(PrintError::business(5000, "参数 imageData 不能为空"))
        );
        assert_eq!(
            check_params_by_source(&request, ContentSource::Svg),
            Err(PrintError::business(5000, "参数 svgData 不能为空"))
        );
        let mut image = request.clone();
        // 非空字符串即视为存在（源 isPresent(Object) 不看能否 Base64 解码）。
        image.image_data = Some(ContentValue::Text("not base64!".to_owned()));
        assert_eq!(check_params_by_source(&image, ContentSource::Image), Ok(()));
    }

    #[test]
    fn should_prepare_template_source_from_inline_bytes_and_label() {
        // 非 TEMPLATE 来源不做准备。
        let mut request = PrintRequest {
            label_temp_data: Some(b"LABEL".to_vec()),
            ..PrintRequest::default()
        };
        assert_eq!(
            prepare_template_source(&mut request, ContentSource::Pdf),
            Ok(())
        );
        assert_eq!(request.temp_data_byte, None);

        // tempDataByte 非空时跳过。
        let mut request = PrintRequest {
            temp_data_byte: Some(b"BYTES".to_vec()),
            label_temp_data: Some(b"LABEL".to_vec()),
            ..PrintRequest::default()
        };
        assert_eq!(
            prepare_template_source(&mut request, ContentSource::Template),
            Ok(())
        );
        assert_eq!(request.temp_data_byte.as_deref(), Some(b"BYTES".as_slice()));

        // 明文 jsonData：UTF-8 写入 tempDataByte。
        let mut request = PrintRequest {
            json_data: Some(ContentValue::Text("{\"a\":1}".to_owned())),
            ..PrintRequest::default()
        };
        assert_eq!(
            prepare_template_source(&mut request, ContentSource::Template),
            Ok(())
        );
        assert_eq!(
            request.temp_data_byte.as_deref(),
            Some(b"{\"a\":1}".as_slice())
        );

        // Base64 jsonData：解码后写入 tempDataByte。
        let mut request = PrintRequest {
            json_data: Some(ContentValue::Text(b64_encode(b"{\"b\":2}"))),
            ..PrintRequest::default()
        };
        assert_eq!(
            prepare_template_source(&mut request, ContentSource::Template),
            Ok(())
        );
        assert_eq!(
            request.temp_data_byte.as_deref(),
            Some(b"{\"b\":2}".as_slice())
        );

        // 空 jsonData 不算存在：回退 xmlData。
        let mut request = PrintRequest {
            json_data: Some(ContentValue::Text(String::new())),
            xml_data: Some(ContentValue::Text("<model/>".to_owned())),
            ..PrintRequest::default()
        };
        assert_eq!(
            prepare_template_source(&mut request, ContentSource::Template),
            Ok(())
        );
        assert_eq!(
            request.temp_data_byte.as_deref(),
            Some(b"<model/>".as_slice())
        );

        // 无内联模板：labelTempData 直接写入。
        let mut request = PrintRequest {
            label_temp_data: Some(b"<model/>".to_vec()),
            ..PrintRequest::default()
        };
        assert_eq!(
            prepare_template_source(&mut request, ContentSource::Template),
            Ok(())
        );
        assert_eq!(
            request.temp_data_byte.as_deref(),
            Some(b"<model/>".as_slice())
        );

        // 内联模板解码为空文本 → 系统错误「模板内容为空」。
        assert_eq!(
            decode_inline_template(&ContentValue::Text(String::new())),
            Err(PrintError::system("模板内容为空"))
        );
        assert_eq!(
            decode_inline_template(&ContentValue::Bytes(b"<model/>".to_vec())),
            Ok(b"<model/>".to_vec())
        );
    }

    #[test]
    fn should_resolve_render_mode_and_flags_with_defaults_and_overrides() {
        let settings = PrintSettings::default();
        let request = PrintRequest::default();
        assert_eq!(resolve_render_mode(&request, &settings), RenderMode::Vector);
        let explicit = PrintRequest {
            print_render_mode: Some("BITMAP".to_owned()),
            ..PrintRequest::default()
        };
        assert_eq!(
            resolve_render_mode(&explicit, &settings),
            RenderMode::Bitmap
        );
        // 空串按未传处理，取全局默认；空白串按已传处理，from_name 去空白后回退 Vector。
        let empty = PrintRequest {
            print_render_mode: Some(String::new()),
            ..PrintRequest::default()
        };
        assert_eq!(resolve_render_mode(&empty, &settings), RenderMode::Vector);
        let blank = PrintRequest {
            print_render_mode: Some("   ".to_owned()),
            ..PrintRequest::default()
        };
        assert_eq!(resolve_render_mode(&blank, &settings), RenderMode::Vector);
        let custom = PrintSettings {
            default_render_mode: "raw".to_owned(),
            ..PrintSettings::default()
        };
        assert_eq!(resolve_render_mode(&request, &custom), RenderMode::Raw);

        // contentToPdf：显式值优先；默认仅 TEMPLATE/HTML 跟随全局开关。
        assert!(resolve_content_to_pdf(
            &request,
            ContentSource::Template,
            &settings
        ));
        assert!(resolve_content_to_pdf(
            &request,
            ContentSource::Html,
            &settings
        ));
        assert!(!resolve_content_to_pdf(
            &request,
            ContentSource::Pdf,
            &settings
        ));
        let no_pdf = PrintSettings {
            default_content_to_pdf: false,
            ..PrintSettings::default()
        };
        assert!(!resolve_content_to_pdf(
            &request,
            ContentSource::Template,
            &no_pdf
        ));
        let explicit_false = PrintRequest {
            content_to_pdf: Some(false),
            ..PrintRequest::default()
        };
        assert!(!resolve_content_to_pdf(
            &explicit_false,
            ContentSource::Template,
            &settings
        ));
        let explicit_true = PrintRequest {
            content_to_pdf: Some(true),
            ..PrintRequest::default()
        };
        assert!(resolve_content_to_pdf(
            &explicit_true,
            ContentSource::Pdf,
            &settings
        ));

        // templateFormat：显式值优先；TEMPLATE 按 jsonData 是否存在推断；其余取全局默认。
        assert_eq!(
            resolve_template_format(&request, ContentSource::Template, &settings),
            "xml"
        );
        let json = PrintRequest {
            json_data: Some(ContentValue::Text("{}".to_owned())),
            ..PrintRequest::default()
        };
        assert_eq!(
            resolve_template_format(&json, ContentSource::Template, &settings),
            "json"
        );
        assert_eq!(
            resolve_template_format(&request, ContentSource::Pdf, &settings),
            "json"
        );
        let explicit = PrintRequest {
            template_format: Some("yaml".to_owned()),
            ..PrintRequest::default()
        };
        assert_eq!(
            resolve_template_format(&explicit, ContentSource::Template, &settings),
            "yaml"
        );
        let empty = PrintRequest {
            template_format: Some(String::new()),
            ..PrintRequest::default()
        };
        assert_eq!(
            resolve_template_format(&empty, ContentSource::Pdf, &settings),
            "json"
        );
        let custom = PrintSettings {
            default_template_format: "yaml".to_owned(),
            ..PrintSettings::default()
        };
        assert_eq!(
            resolve_template_format(&request, ContentSource::Svg, &custom),
            "yaml"
        );
    }

    #[test]
    fn should_build_print_context_from_settings_and_request() {
        let settings = PrintSettings::default();
        let context =
            build_print_context(&PrintRequest::default(), &settings).expect("默认上下文应成功");
        assert_eq!(context.dpi, 300.0);
        assert_eq!(context.orientation, PageOrientation::Portrait);
        assert_eq!(context.copies, 1);
        assert!(!context.text_to_outlines);
        assert!(!context.embed_subset);

        let request = PrintRequest {
            text_to_outlines: Some(true),
            embed_subset: Some(true),
            ..PrintRequest::default()
        };
        let context = build_print_context(&request, &settings).expect("显式上下文应成功");
        assert!(context.text_to_outlines);
        assert!(context.embed_subset);

        let custom = PrintSettings {
            print_dpi: 203,
            default_text_to_outlines: true,
            default_embed_subset: true,
            ..PrintSettings::default()
        };
        let context =
            build_print_context(&PrintRequest::default(), &custom).expect("全局默认应生效");
        assert_eq!(context.dpi, 203.0);
        assert!(context.text_to_outlines);
        assert!(context.embed_subset);
    }

    #[test]
    fn should_await_sync_result_variants() {
        let reply = SyncReply::new();
        reply.complete(Some(task_result(
            PrintTaskStatus::Success,
            Some("打印成功"),
        )));
        let handle = PrintQueueHandle::new("task".to_owned(), reply);
        assert_eq!(
            await_sync(&handle, Duration::ZERO),
            Ok("打印成功".to_owned())
        );

        let reply = SyncReply::new();
        reply.complete(Some(task_result(PrintTaskStatus::Fail, Some("队列失败"))));
        let handle = PrintQueueHandle::new("task".to_owned(), reply);
        assert_eq!(
            await_sync(&handle, Duration::ZERO),
            Err(PrintError::business(5000, "队列失败"))
        );

        // FAIL 且结果消息为空：回退「打印失败」。
        let reply = SyncReply::new();
        reply.complete(Some(task_result(PrintTaskStatus::Fail, None)));
        let handle = PrintQueueHandle::new("task".to_owned(), reply);
        assert_eq!(
            await_sync(&handle, Duration::ZERO),
            Err(PrintError::business(5000, "打印失败"))
        );

        // 完成但结果为空（任务不存在）：业务错误「打印失败」。
        let reply = SyncReply::new();
        reply.complete(None);
        let handle = PrintQueueHandle::new("task".to_owned(), reply);
        assert_eq!(
            await_sync(&handle, Duration::ZERO),
            Err(PrintError::business(5000, "打印失败"))
        );

        // 等待超时：业务错误「打印超时」。
        let handle = PrintQueueHandle::new("pending".to_owned(), SyncReply::new());
        assert_eq!(
            await_sync(&handle, Duration::from_millis(5)),
            Err(PrintError::business(5000, "打印超时"))
        );
    }
}
