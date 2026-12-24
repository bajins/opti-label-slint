//! 打印上下文与指令生成环境：对齐源 `PdfPrintContext` 与打印指令的运行时输入。
//!
//! 核心逻辑：`PdfPrintContext` 是打印渲染参数（DPI、方向、份数、文字转轮廓、子集嵌入）的
//! 不可变值对象，构造时校验非负；`InstructionEnv` 固化一次指令生成所用的本地时间、时区偏移
//! 与系统参数覆盖，保证同一环境多次生成结果确定。
//! 设计意图：时间与参数可注入，测试用固定值替换默认本地时间，避免用例依赖系统时钟。

use std::collections::BTreeMap;

use chrono::Local;
use chrono::NaiveDateTime;

use crate::error::AppError;
use crate::javacompat::floatdec::java_float_to_string;

/// 打印方向，对齐源 `org.apache.pdfbox.printing.Orientation` 的纵向/横向两态。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PageOrientation {
    /// 纵向（默认）。
    #[default]
    Portrait,
    /// 横向。
    Landscape,
}

/// PDF 打印渲染上下文。
///
/// 源实现以不可变值对象在渲染请求中传递，保证各渲染策略读取的上下文一致；Rust 侧以
/// `Copy` 值类型保持同样语义。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PdfPrintContext {
    /// 打印 DPI；0 表示使用打印机默认分辨率。
    pub dpi: f32,
    /// 打印方向。
    pub orientation: PageOrientation,
    /// 打印份数。
    pub copies: i32,
    /// 是否将文字转为轮廓（避免字体缺失导致乱码）。
    pub text_to_outlines: bool,
    /// 是否嵌入字体子集（减小 PDF 体积）。
    pub embed_subset: bool,
}

impl PdfPrintContext {
    /// 创建默认上下文：dpi=0、纵向、份数 1、文字不转轮廓、不嵌入子集。
    ///
    /// 对应源 `PdfPrintContext.createDefault()`。
    pub fn create_default() -> Self {
        Self {
            dpi: 0.0,
            orientation: PageOrientation::Portrait,
            copies: 1,
            text_to_outlines: false,
            embed_subset: false,
        }
    }

    /// 全参构造并校验上下文。
    ///
    /// 负 DPI 或负份数视为内部缺陷，返回 [`AppError::Internal`]，文案逐字对齐源
    /// `IllegalArgumentException`（`DPI 不能为负: {v}` / `打印份数 copies 不能为负: {v}`）。
    /// 源实现还校验方向非空；Rust 的 [`PageOrientation`] 无空值，故无对应分支。
    ///
    /// 形参 `dpi`：打印 DPI，0 表示默认分辨率，不可为负；
    /// 形参 `orientation`：打印方向；
    /// 形参 `copies`：打印份数，不可为负；
    /// 形参 `text_to_outlines`：是否将文字转为轮廓；
    /// 形参 `embed_subset`：是否嵌入字体子集。
    pub fn new(
        dpi: f32,
        orientation: PageOrientation,
        copies: i32,
        text_to_outlines: bool,
        embed_subset: bool,
    ) -> Result<Self, AppError> {
        if dpi < 0.0 {
            return Err(AppError::internal(format!(
                "DPI 不能为负: {}",
                java_float_to_string(dpi)
            )));
        }
        if copies < 0 {
            return Err(AppError::internal(format!(
                "打印份数 copies 不能为负: {copies}"
            )));
        }
        Ok(Self {
            dpi,
            orientation,
            copies,
            text_to_outlines,
            embed_subset,
        })
    }

    /// 返回有效 DPI：0 表示打印机默认分辨率，按 203 处理。
    pub fn effective_dpi(&self) -> f32 {
        if self.dpi > 0.0 { self.dpi } else { 203.0 }
    }
}

/// 打印指令生成环境：一次生成过程中固定的时间、时区与系统参数。
///
/// 源实现在缺少 `sysParams` 覆盖时用墙钟生成 `Date/Time/Datetime/Year/Month/Day`
/// 内置变量；Rust 侧把这些输入收敛为显式环境，便于测试注入固定时间与偏移。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstructionEnv {
    /// 当前本地时间（不含时区），用于内置日期时间变量。
    pub now: NaiveDateTime,
    /// 当前时区相对 UTC 的偏移秒数（东八区为 28800）。
    pub tz_offset_seconds: i32,
    /// 系统参数覆盖，优先于数据行与内置变量。
    pub sys_params: BTreeMap<String, String>,
}

impl Default for InstructionEnv {
    /// 以本地当前时间、本地时区偏移与空系统参数创建环境。
    fn default() -> Self {
        let now = Local::now();
        Self {
            now: now.naive_local(),
            tz_offset_seconds: now.offset().local_minus_utc(),
            sys_params: BTreeMap::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use chrono::Local;

    use super::{InstructionEnv, PageOrientation, PdfPrintContext};
    use crate::error::AppError;

    #[test]
    fn should_build_context_and_reject_negative_values() {
        let default = PdfPrintContext::create_default();
        assert_eq!(default.dpi, 0.0);
        assert_eq!(default.orientation, PageOrientation::Portrait);
        assert_eq!(default.copies, 1);
        assert!(!default.text_to_outlines);
        assert!(!default.embed_subset);
        assert_eq!(default.effective_dpi(), 203.0);

        let context =
            PdfPrintContext::new(300.0, PageOrientation::Landscape, 2, true, true).unwrap();
        assert_eq!(context.dpi, 300.0);
        assert_eq!(context.orientation, PageOrientation::Landscape);
        assert_eq!(context.copies, 2);
        assert!(context.text_to_outlines);
        assert!(context.embed_subset);
        assert_eq!(context.effective_dpi(), 300.0);

        let dpi_error =
            PdfPrintContext::new(-1.5, PageOrientation::Portrait, 1, false, false).unwrap_err();
        assert_eq!(dpi_error, AppError::internal("DPI 不能为负: -1.5"));

        let copies_error =
            PdfPrintContext::new(0.0, PageOrientation::Portrait, -2, false, false).unwrap_err();
        assert_eq!(
            copies_error,
            AppError::internal("打印份数 copies 不能为负: -2")
        );

        // 0 与 -0.0 均不视为负，允许通过（对齐源 `dpi < 0` / `copies < 0`）。
        assert!(PdfPrintContext::new(-0.0, PageOrientation::Portrait, 0, false, false).is_ok());
    }

    #[test]
    fn should_default_instruction_env_to_local_now() {
        let before = Local::now().naive_local();
        let env = InstructionEnv::default();
        let after = Local::now().naive_local();
        assert!(env.now >= before && env.now <= after);
        // 地球时区偏移在 ±14 小时以内。
        assert!(env.tz_offset_seconds.abs() <= 14 * 3600);
        assert_eq!(env.sys_params, BTreeMap::new());
    }
}
