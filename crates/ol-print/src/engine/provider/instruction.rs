//! 指令类打印 Provider：ZPL/TSPL/EPL/ESC-POS 共用的模板分流与发送流程。
//!
//! 核心逻辑：对齐源四个 `*PrintProviderImpl`（结构相同）与 `AbstractPrintProvider`：
//! 路由参数/打印数据校验 → 模板来源解析（`tempPath` 文件存在则保留，否则
//! `tempDataByte = labelTempData`）→ 物理打印机名解析 → 按 `templateFormat` 分流：
//! - 显式非空白且已注册（区分大小写）时走指令生成路径：读取 `tempDataByte`（`tempPath`
//!   命中时源不写该字段，空字节解码得到 `模板解析失败`），生成完整指令并一次性发送；
//! - 否则走占位符路径：先解析目标打印服务，再读取模板，对每条数据做 `#key#` 字面量替换后
//!   逐帧发送。
//!
//! 错误口径：解码失败 `模板解析失败`、发送失败 `打印服务异常:{cause}`、
//! `resolve_target_service` 的业务错误均原样透传，Provider 不再包装。成功返回 `打印成功`。

use std::path::Path;

use ol_core::javacompat::str::java_is_blank;
use ol_core::model::PrtToolType;
use ol_core::print::context::InstructionEnv;
use ol_core::print::context::PdfPrintContext;
use ol_core::print::decode::is_registered_format;
use ol_core::print::dispatch::render_instruction_frames;
use ol_core::print::dispatch::send_instruction_frames;
use ol_core::print::instruction::InstructionKind;
use tracing::debug;
use tracing::error;
use tracing::info;

use crate::engine::error::PrintError;
use crate::engine::request::PrintRequest;

use super::PrintProvider;
use super::PrintRuntime;
use super::check_label_temp_data;
use super::check_print_datas;
use super::check_route_params;
use super::read_template;
use super::require_print_name;
use super::resolve_target_service;

/// 模板内容日志预览长度（对齐源 `InstructionPrintUtil.CONTENT_PREVIEW_LENGTH`）。
const CONTENT_PREVIEW_LENGTH: usize = 30;

/// 指令类打印 Provider：按指令语言与工具类型参数化。
pub struct InstructionPrintProvider {
    /// 对应打印工具类型（路由键）。
    tool_type: PrtToolType,
    /// 指令语言（生成器分派）。
    kind: InstructionKind,
    /// 工具名（日志与 `未找到{tool}打印机` 文案）。
    tool_name: &'static str,
}

impl InstructionPrintProvider {
    /// 创建 ZPL Provider。
    pub fn zpl() -> Self {
        Self {
            tool_type: PrtToolType::Zpl,
            kind: InstructionKind::Zpl,
            tool_name: "ZPL",
        }
    }

    /// 创建 TSPL Provider。
    pub fn tspl() -> Self {
        Self {
            tool_type: PrtToolType::Tspl,
            kind: InstructionKind::Tspl,
            tool_name: "TSPL",
        }
    }

    /// 创建 EPL Provider。
    pub fn epl() -> Self {
        Self {
            tool_type: PrtToolType::Epl,
            kind: InstructionKind::Epl,
            tool_name: "EPL",
        }
    }

    /// 创建 ESC/POS Provider。
    pub fn esc_pos() -> Self {
        Self {
            tool_type: PrtToolType::EscPos,
            kind: InstructionKind::EscPos,
            tool_name: "ESC/POS",
        }
    }

    /// 按模板格式分流生成路径或占位符路径。
    ///
    /// 形参 `request`：打印请求（已解析模板来源与物理打印机名）；
    /// 形参 `env`：运行期端口与资源集合；
    /// 形参 `printer_name`：已解析的物理打印机名。
    fn dispatch(
        &self,
        request: &PrintRequest,
        env: &PrintRuntime,
        printer_name: &str,
    ) -> Result<(), PrintError> {
        let format = request
            .template_format
            .as_deref()
            .filter(|format| !java_is_blank(format) && is_registered_format(format));
        match format {
            Some(format) => self.print_generated(request, env, printer_name, format),
            None => self.print_placeholder(request, env, printer_name),
        }
    }

    /// 指令生成路径：解码模板为面板、生成完整指令并一次性发送。
    ///
    /// 源 `dispatchInstructionPrint` 读取 `tempDataByte`；`tempPath` 命中时
    /// `resolveTemplate` 不写该字段，空字节解码失败即 `模板解析失败`。
    ///
    /// 形参 `request`：打印请求；
    /// 形参 `env`：运行期端口与资源集合；
    /// 形参 `printer_name`：已解析的物理打印机名；
    /// 形参 `format`：已注册且非空白的模板格式名。
    fn print_generated(
        &self,
        request: &PrintRequest,
        env: &PrintRuntime,
        printer_name: &str,
        format: &str,
    ) -> Result<(), PrintError> {
        let template = request.temp_data_byte.as_deref().unwrap_or(&[]);
        let datas = request.print_datas.as_deref().unwrap_or(&[]);
        let frames = render_instruction_frames(
            self.kind,
            Some(format),
            template,
            datas,
            &PdfPrintContext::create_default(),
            &InstructionEnv::default(),
        )
        .map_err(|error| PrintError::System(error.to_string()))?;
        let target = resolve_target_service(printer_name, self.tool_name, &env.names)?;
        send_instruction_frames(env.raw.as_ref(), &target, &frames)
            .map_err(|error| PrintError::System(error.to_string()))
    }

    /// 占位符路径：解析目标服务、读取模板、逐条替换 `#key#` 并发送。
    ///
    /// 源 `doPrint` 先解析目标打印服务再读取模板；模板为空串或数据为空时不发送。
    ///
    /// 形参 `request`：打印请求；
    /// 形参 `env`：运行期端口与资源集合；
    /// 形参 `printer_name`：已解析的物理打印机名。
    fn print_placeholder(
        &self,
        request: &PrintRequest,
        env: &PrintRuntime,
        printer_name: &str,
    ) -> Result<(), PrintError> {
        let target = resolve_target_service(printer_name, self.tool_name, &env.names)?;
        let content = read_template(request);
        let preview: String = content.chars().take(CONTENT_PREVIEW_LENGTH).collect();
        debug!("获取到{}模板内容：{}......", self.tool_name, preview);
        if content.is_empty() {
            return Ok(());
        }
        let Some(datas) = request
            .print_datas
            .as_deref()
            .filter(|rows| !rows.is_empty())
        else {
            return Ok(());
        };
        let frames = render_instruction_frames(
            self.kind,
            None,
            content.as_bytes(),
            datas,
            &PdfPrintContext::create_default(),
            &InstructionEnv::default(),
        )
        .map_err(|error| PrintError::System(error.to_string()))?;
        send_instruction_frames(env.raw.as_ref(), &target, &frames)
            .map_err(|error| PrintError::System(error.to_string()))
    }
}

impl PrintProvider for InstructionPrintProvider {
    /// 返回对应工具类型。
    fn tool_type(&self) -> PrtToolType {
        self.tool_type
    }

    /// 执行指令打印。
    ///
    /// 形参 `request`：打印请求，回写物理打印机名与派生模板字节；
    /// 形参 `env`：运行期端口与资源集合。
    fn print(&self, request: &mut PrintRequest, env: &PrintRuntime) -> Result<String, PrintError> {
        check_route_params(request)?;
        check_print_datas(request)?;
        resolve_template(request)?;
        let printer_name = require_print_name(request, &env.names)?;
        info!("{} 打印开始", self.tool_name);
        let result = self.dispatch(request, env, &printer_name);
        if let Err(error) = &result {
            error!(error = %error, "{} 打印出错", self.tool_name);
        }
        result?;
        info!("{} 打印结束", self.tool_name);
        Ok("打印成功".to_owned())
    }
}

/// 解析模板来源（对齐源 `resolveTemplate`）。
///
/// `tempPath` 非空白且指向存在的普通文件时保留文件模式（不写 `tempDataByte`）；否则校验
/// `labelTempData` 非空并把字节复制到 `tempDataByte`。
///
/// 形参 `request`：打印请求，可能回写 `tempDataByte`。
fn resolve_template(request: &mut PrintRequest) -> Result<(), PrintError> {
    let temp_path_is_file = request
        .temp_path
        .as_deref()
        .is_some_and(|path| !java_is_blank(path) && Path::new(path).is_file());
    if temp_path_is_file {
        return Ok(());
    }
    check_label_temp_data(request)?;
    request.temp_data_byte = request.label_temp_data.clone();
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::InstructionPrintProvider;
    use super::resolve_template;
    use crate::engine::error::PrintError;
    use crate::engine::provider::PrintProvider;
    use crate::engine::request::PrintRequest;
    use crate::fonts::test_support::TempDir;
    use ol_core::model::PrtToolType;

    #[test]
    fn should_expose_instruction_tool_types() {
        assert_eq!(
            InstructionPrintProvider::zpl().tool_type(),
            PrtToolType::Zpl
        );
        assert_eq!(
            InstructionPrintProvider::tspl().tool_type(),
            PrtToolType::Tspl
        );
        assert_eq!(
            InstructionPrintProvider::epl().tool_type(),
            PrtToolType::Epl
        );
        assert_eq!(
            InstructionPrintProvider::esc_pos().tool_type(),
            PrtToolType::EscPos
        );
    }

    #[test]
    fn should_resolve_template_source_like_source() {
        let dir = TempDir::new("resolve-template");
        let file = dir.path().join("tpl.txt");
        fs::write(&file, "FILE").expect("写入模板文件应成功");

        // 文件存在时不写 tempDataByte（生成路径因此读到空字节）。
        let mut request = PrintRequest {
            temp_path: Some(file.display().to_string()),
            label_temp_data: Some(b"LABEL".to_vec()),
            ..PrintRequest::default()
        };
        resolve_template(&mut request).expect("文件存在应成功");
        assert_eq!(request.temp_data_byte, None);

        // 文件不存在时用 labelTempData 派生 tempDataByte。
        let mut missing_path = PrintRequest {
            temp_path: Some("no-such-template-file.txt".to_owned()),
            label_temp_data: Some(b"LABEL".to_vec()),
            ..PrintRequest::default()
        };
        resolve_template(&mut missing_path).expect("文件缺失应回退字节");
        assert_eq!(
            missing_path.temp_data_byte.as_deref(),
            Some(b"LABEL".as_slice())
        );

        // 空白路径按未传处理。
        let mut blank_path = PrintRequest {
            temp_path: Some("   ".to_owned()),
            label_temp_data: Some(b"LABEL".to_vec()),
            ..PrintRequest::default()
        };
        resolve_template(&mut blank_path).expect("空白路径应回退字节");
        assert_eq!(
            blank_path.temp_data_byte.as_deref(),
            Some(b"LABEL".as_slice())
        );
    }

    #[test]
    fn should_reject_missing_or_empty_label_temp_data() {
        let mut missing = PrintRequest::default();
        assert_eq!(
            resolve_template(&mut missing).expect_err("缺模板应失败"),
            PrintError::business(4001, "参数 labelTempData 不能为空")
        );

        let mut empty = PrintRequest {
            label_temp_data: Some(Vec::new()),
            ..PrintRequest::default()
        };
        assert_eq!(
            resolve_template(&mut empty).expect_err("空模板应失败"),
            PrintError::business(4001, "参数 labelTempData 不能为空")
        );
    }
}
