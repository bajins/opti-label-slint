//! 打印引擎错误模型：区分可预期业务异常与内部系统异常。
//!
//! 核心逻辑：对齐源 `PrintException`（业务错误码 + 用户可见文案）与
//! `PrintSystemException`（仅内部诊断，对外映射 5000/50000）。业务错误经
//! [`PrintError::code`]/[`PrintError::message`] 原样透传到 REST 响应；
//! 系统错误对外统一使用 [`CODE_UNKNOWN`]，消息仅用于日志与诊断。

use std::fmt;

use ol_core::error::AppError;

/// 参数必填校验失败的错误码（对齐源 `PrintDispatcher.CODE_PARAM_REQUIRED`）。
pub const CODE_PARAM_REQUIRED: i32 = 4001;

/// 打印工具类型未找到对应提供者的错误码（对齐源 `PrintDispatcher.CODE_UNSUPPORTED_TOOL_TYPE`）。
pub const CODE_UNSUPPORTED_TOOL_TYPE: i32 = 2461;

/// 内容来源与渲染模式组合不支持的错误码（对齐源 `RenderStrategyResolver`）。
pub const CODE_UNSUPPORTED_RENDER: i32 = 2462;

/// 未知/系统错误的兜底错误码（对齐源 `ApiResult.ResponseCode.INTERNAL_ERROR`）。
pub const CODE_UNKNOWN: i32 = 5000;

/// 打印引擎错误：区分可预期业务异常与不可预期系统异常。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrintError {
    /// 业务异常：错误码 + 用户可见文案（对齐源 PrintException）。
    Business {
        /// 业务错误码（如 4001/2461/2462/5000）。
        code: i32,
        /// 用户可见文案（逐字对齐源 Java 文案）。
        message: String,
    },
    /// 系统异常：仅用于日志/内部诊断（对齐源 PrintSystemException；对外映射 5000/50000）。
    System(String),
}

impl PrintError {
    /// 构造业务异常。
    ///
    /// 形参 `code`：业务错误码；
    /// 形参 `message`：用户可见文案，接受任意可转为 `String` 的文本。
    pub fn business(code: i32, message: impl Into<String>) -> Self {
        Self::Business {
            code,
            message: message.into(),
        }
    }

    /// 构造系统异常。
    ///
    /// 形参 `message`：内部诊断消息，接受任意可转为 `String` 的文本。
    pub fn system(message: impl Into<String>) -> Self {
        Self::System(message.into())
    }

    /// 返回对外业务错误码：业务异常返回自身错误码，系统异常返回 [`CODE_UNKNOWN`]。
    pub fn code(&self) -> i32 {
        match self {
            Self::Business { code, .. } => *code,
            Self::System(_) => CODE_UNKNOWN,
        }
    }

    /// 返回错误消息：业务异常返回用户可见文案，系统异常返回诊断串。
    pub fn message(&self) -> &str {
        match self {
            Self::Business { message, .. } => message,
            Self::System(message) => message,
        }
    }
}

impl fmt::Display for PrintError {
    /// 按错误消息输出，与源异常 `getMessage()` 口径一致。
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for PrintError {}

impl From<AppError> for PrintError {
    /// 把底层错误折算为打印系统异常，保留诊断文案（对齐系统异常仅内部诊断的口径）。
    ///
    /// 形参 `error`：底层 `AppError`。
    fn from(error: AppError) -> Self {
        Self::System(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CODE_PARAM_REQUIRED, CODE_UNKNOWN, CODE_UNSUPPORTED_RENDER, CODE_UNSUPPORTED_TOOL_TYPE,
        PrintError,
    };

    #[test]
    fn should_expose_error_code_constants() {
        assert_eq!(CODE_PARAM_REQUIRED, 4001);
        assert_eq!(CODE_UNSUPPORTED_TOOL_TYPE, 2461);
        assert_eq!(CODE_UNSUPPORTED_RENDER, 2462);
        assert_eq!(CODE_UNKNOWN, 5000);
    }

    #[test]
    fn should_build_business_and_system_errors() {
        let business = PrintError::business(
            CODE_UNSUPPORTED_TOOL_TYPE,
            "打印工具类型[99]未找到对应的打印提供者",
        );
        assert_eq!(
            business,
            PrintError::Business {
                code: 2461,
                message: "打印工具类型[99]未找到对应的打印提供者".to_owned(),
            }
        );
        assert_eq!(business.code(), 2461);
        assert_eq!(business.message(), "打印工具类型[99]未找到对应的打印提供者");
        assert_eq!(
            business.to_string(),
            "打印工具类型[99]未找到对应的打印提供者"
        );

        let system = PrintError::system("模板解析失败");
        assert_eq!(system, PrintError::System("模板解析失败".to_owned()));
        // 系统异常对外统一映射 5000，消息仍返回诊断串。
        assert_eq!(system.code(), CODE_UNKNOWN);
        assert_eq!(system.message(), "模板解析失败");
        assert_eq!(system.to_string(), "模板解析失败");

        // 业务错误码 5000 与系统异常同为 5000，但保留各自消息。
        let business_unknown = PrintError::business(CODE_UNKNOWN, "打印服务[printer]未找到");
        assert_eq!(business_unknown.code(), 5000);
        assert_eq!(business_unknown.message(), "打印服务[printer]未找到");
    }
}
