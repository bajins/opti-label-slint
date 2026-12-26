//! 统一错误模型与 API 响应包装。
//!
//! 将业务错误码、HTTP 状态与默认中文文案收敛在 [`BusinessCode`]，
//! 由 [`ApiResult`] 统一输出 `{success, code, message, data}` 四字段契约。

use serde::Serialize;
use serde::ser::{SerializeStruct, Serializer};
use thiserror::Error;

/// 业务错误码，内聚数值编码、HTTP 状态与默认中文文案。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusinessCode {
    /// 成功。
    Success,
    /// 请求参数错误。
    BadRequest,
    /// 业务处理失败。
    BusinessError,
    /// 请求体无效。
    InvalidBody,
    /// 资源不存在。
    NotFound,
    /// 认证失败。
    Unauthorized,
    /// 数据冲突。
    Conflict,
    /// 服务器内部错误。
    InternalError,
    /// OCR 引擎故障。
    OcrEngineError,
    /// 识别失败。
    OcrFailed,
}

impl BusinessCode {
    /// 返回业务错误码数值。
    pub fn code(self) -> i32 {
        match self {
            Self::Success => 0,
            Self::BadRequest => 40000,
            Self::BusinessError => 40001,
            Self::InvalidBody => 40002,
            Self::NotFound => 40400,
            Self::Unauthorized => 40100,
            Self::Conflict => 40900,
            Self::InternalError => 50000,
            Self::OcrEngineError => 50001,
            Self::OcrFailed => 50003,
        }
    }

    /// 返回该错误码对应的 HTTP 状态码。
    pub fn http_status(self) -> u16 {
        match self {
            Self::Success => 200,
            // 参数、业务、请求体类错误统一映射为 400
            Self::BadRequest | Self::BusinessError | Self::InvalidBody => 400,
            Self::NotFound => 404,
            Self::Unauthorized => 401,
            Self::Conflict => 409,
            // 内部错误、OCR 引擎故障与识别失败统一映射为 500
            Self::InternalError | Self::OcrEngineError | Self::OcrFailed => 500,
        }
    }

    /// 返回该错误码的默认中文提示文案。
    pub fn default_message(self) -> &'static str {
        match self {
            Self::Success => "成功",
            Self::BadRequest => "请求参数错误",
            Self::BusinessError => "业务处理失败",
            Self::InvalidBody => "请求体无效",
            Self::NotFound => "资源不存在",
            Self::Unauthorized => "认证失败",
            Self::Conflict => "数据冲突",
            Self::InternalError => "服务器内部错误",
            Self::OcrEngineError => "OCR 引擎故障",
            Self::OcrFailed => "识别失败",
        }
    }
}

/// 统一应用错误：区分可预期的业务错误与不可预期的内部故障。
#[derive(Debug, Clone, PartialEq, Error)]
pub enum AppError {
    /// 业务错误：携带业务错误码与用户可见消息。
    #[error("{1}")]
    Business(BusinessCode, String),
    /// 内部故障：携带底层诊断消息，不直接暴露给用户。
    #[error("{0}")]
    Internal(String),
}

impl AppError {
    /// 构造业务错误。
    ///
    /// - `code`：业务错误码；
    /// - `message`：用户可见消息，接受任意可转为 `String` 的文本。
    pub fn business(code: BusinessCode, message: impl Into<String>) -> Self {
        Self::Business(code, message.into())
    }

    /// 构造内部故障错误。
    ///
    /// - `message`：底层诊断消息，接受任意可转为 `String` 的文本。
    pub fn internal(message: impl Into<String>) -> Self {
        Self::Internal(message.into())
    }
}

/// 统一 API 响应包装，序列化时恒输出四个字段。
#[derive(Debug, Clone, PartialEq)]
pub struct ApiResult<T> {
    /// 是否成功。
    pub success: bool,
    /// 业务错误码，成功时为 `BusinessCode::Success` 对应的数值。
    pub code: i32,
    /// 响应消息，成功时为 `BusinessCode::Success` 的默认文案。
    pub message: String,
    /// 业务数据，未携带数据的失败响应或 `ok_unit` 时为 `None`。
    pub data: Option<T>,
}

impl<T> ApiResult<T> {
    /// 构造成功响应。
    ///
    /// - `data`：返回给调用方的业务数据。
    pub fn ok(data: T) -> Self {
        Self {
            success: true,
            code: BusinessCode::Success.code(),
            message: BusinessCode::Success.default_message().to_owned(),
            data: Some(data),
        }
    }

    /// 构造失败响应。
    ///
    /// - `code`：业务错误码；
    /// - `message`：错误消息，接受任意可转为 `String` 的文本；
    /// - `data` 恒为 `None`，序列化时输出为 `null`。
    pub fn fail(code: BusinessCode, message: impl Into<String>) -> Self {
        Self {
            success: false,
            code: code.code(),
            message: message.into(),
            data: None,
        }
    }

    /// 构造携带业务数据的失败响应。
    ///
    /// - `code`：业务错误码；
    /// - `message`：错误消息，接受任意可转为 `String` 的文本；
    /// - `data`：失败时仍需回传的业务数据（如识别号与错误明细）。
    pub fn fail_with_data(code: BusinessCode, message: impl Into<String>, data: T) -> Self {
        Self {
            success: false,
            code: code.code(),
            message: message.into(),
            data: Some(data),
        }
    }

    /// 构造自定义提示消息的成功响应。
    ///
    /// - `message`：覆盖默认成功文案的提示消息；
    /// - `data`：返回给调用方的业务数据。
    pub fn ok_with_message(message: impl Into<String>, data: T) -> Self {
        Self {
            success: true,
            code: BusinessCode::Success.code(),
            message: message.into(),
            data: Some(data),
        }
    }
}

impl ApiResult<()> {
    /// 构造无业务数据的成功响应（`data` 序列化为 `null`）。
    pub fn ok_unit() -> Self {
        Self::ok(())
    }

    /// 以原始 int 错误码构造失败响应（`data` 恒为 `None`，序列化为 `null`）。
    ///
    /// 供打印等使用独立错误码（如 4001/2461/2462/5000）的场景使用，
    /// 序列化仍输出 `success`、`code`、`message`、`data` 四字段。
    ///
    /// - `code`：业务错误码数值；
    /// - `message`：用户可见错误消息，接受任意可转为 `String` 的文本。
    pub fn fail_code(code: i32, message: impl Into<String>) -> Self {
        Self {
            success: false,
            code,
            message: message.into(),
            data: None,
        }
    }
}

impl<T: Serialize> Serialize for ApiResult<T> {
    /// 按 `success`、`code`、`message`、`data` 固定顺序序列化四个字段。
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut state = serializer.serialize_struct("ApiResult", 4)?;
        state.serialize_field("success", &self.success)?;
        state.serialize_field("code", &self.code)?;
        state.serialize_field("message", &self.message)?;
        // `None` 会被序列化为 `null`，保证失败响应也带完整四字段
        state.serialize_field("data", &self.data)?;
        state.end()
    }
}

#[cfg(test)]
mod tests {
    use super::{ApiResult, AppError, BusinessCode};
    use serde_json::json;

    #[test]
    fn should_map_all_response_codes() {
        let cases = [
            (BusinessCode::Success, 0, 200, "成功"),
            (BusinessCode::BadRequest, 40000, 400, "请求参数错误"),
            (BusinessCode::BusinessError, 40001, 400, "业务处理失败"),
            (BusinessCode::InvalidBody, 40002, 400, "请求体无效"),
            (BusinessCode::NotFound, 40400, 404, "资源不存在"),
            (BusinessCode::Unauthorized, 40100, 401, "认证失败"),
            (BusinessCode::Conflict, 40900, 409, "数据冲突"),
            (BusinessCode::InternalError, 50000, 500, "服务器内部错误"),
            (BusinessCode::OcrEngineError, 50001, 500, "OCR 引擎故障"),
            (BusinessCode::OcrFailed, 50003, 500, "识别失败"),
        ];
        assert_eq!(cases.len(), 10);
        for (variant, code, http_status, message) in cases {
            assert_eq!(variant.code(), code, "{variant:?}");
            assert_eq!(variant.http_status(), http_status, "{variant:?}");
            assert_eq!(variant.default_message(), message, "{variant:?}");
        }
    }

    #[test]
    fn should_serialize_api_result_with_all_keys() {
        let value = serde_json::to_value(ApiResult::<()>::fail(BusinessCode::NotFound, "x"));
        assert_eq!(
            value.unwrap(),
            json!({"success": false, "code": 40400, "message": "x", "data": null})
        );
    }

    #[test]
    fn should_serialize_ok_with_data() {
        let value = serde_json::to_value(ApiResult::ok(7));
        assert_eq!(
            value.unwrap(),
            json!({"success": true, "code": 0, "message": "成功", "data": 7})
        );
    }

    #[test]
    fn should_fail_with_data_preserve_four_fields() {
        let failed = ApiResult::fail_with_data(BusinessCode::OcrFailed, "原因", 7);
        assert!(!failed.success);
        assert_eq!(failed.code, 50003);
        assert_eq!(failed.message, "原因");
        assert_eq!(failed.data, Some(7));
        assert_eq!(
            serde_json::to_string(&failed).unwrap(),
            r#"{"success":false,"code":50003,"message":"原因","data":7}"#
        );

        let ok = ApiResult::ok_with_message("已保存", 7);
        assert!(ok.success);
        assert_eq!(ok.code, 0);
        assert_eq!(ok.message, "已保存");
        assert_eq!(ok.data, Some(7));
        assert_eq!(
            serde_json::to_string(&ok).unwrap(),
            r#"{"success":true,"code":0,"message":"已保存","data":7}"#
        );
    }

    #[test]
    fn should_build_fail_code_with_four_fields() {
        // 打印等使用 int 错误码的场景：失败响应仍输出 success/code/message/data 四字段。
        let failed = ApiResult::<()>::fail_code(2461, "打印工具类型[99]未找到对应的打印提供者");
        assert!(!failed.success);
        assert_eq!(failed.code, 2461);
        assert_eq!(failed.message, "打印工具类型[99]未找到对应的打印提供者");
        assert_eq!(failed.data, None);
        assert_eq!(
            serde_json::to_string(&failed).unwrap(),
            r#"{"success":false,"code":2461,"message":"打印工具类型[99]未找到对应的打印提供者","data":null}"#
        );
    }

    #[test]
    fn should_build_app_error_and_ok_unit() {
        let business = AppError::business(BusinessCode::BusinessError, "失败");
        assert_eq!(
            business,
            AppError::Business(BusinessCode::BusinessError, "失败".to_owned())
        );
        assert_eq!(business.to_string(), "失败");

        let internal = AppError::internal("底层故障");
        assert_eq!(internal, AppError::Internal("底层故障".to_owned()));
        assert_eq!(internal.to_string(), "底层故障");

        let value = serde_json::to_value(ApiResult::ok_unit());
        assert_eq!(
            value.unwrap(),
            json!({"success": true, "code": 0, "message": "成功", "data": null})
        );
    }
}
