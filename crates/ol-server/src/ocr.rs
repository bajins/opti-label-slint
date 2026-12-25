//! OCR REST 契约：识别、最新记录与按识别号取图。
//!
//! 核心逻辑：识别接口先经图片端口归档、再交给识别管线，识别号在管线入口生成并落库，
//! 最后按识别号回查日志构造 `OcrMessage`，与 WebSocket 推送共用同一消息结构；
//! 引擎故障、落库失败等普通识别失败仍返回 HTTP 200 + `ApiResult.ok`
//! （`data.errorMessage` 承载原因）；模板池读取异常按源项目语义返回 HTTP 500 +
//! `50000`（物料反查异常在管线内告警并按空结果继续）。错误统一折算为 `ApiResult`：
//! 业务错误保留错误码与文案，内部错误固定返回 500/`服务器内部错误`，诊断详情只写日志、
//! 不暴露给调用方。
//! 设计意图：所有同步端口调用经阻塞线程池执行，避免数据库/磁盘 I/O 阻塞 tokio
//! 工作线程；二进制图片直接下发原始字节，省去 Base64 约 33% 的膨胀。

use std::collections::HashMap;
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ol_core::error::{ApiResult, AppError, BusinessCode};
use ol_core::model::ocr::{ImageFormat, ImagePayload, OcrMessage};
use ol_core::service::ocr_image::OcrImageService;
use serde_json::Value;
use tracing::error;

use crate::state::{OcrApiState, run_blocking};

/// 组装 OCR REST 路由。
pub(crate) fn routes() -> Router<Arc<OcrApiState>> {
    Router::new()
        .route("/api/ocr/recognize", post(recognize))
        .route("/api/ocr/latest", get(latest))
        .route("/api/ocr/images/{ocrNo}", get(image))
}

/// HTTP 错误包装：把领域错误映射为统一 `ApiResult` 响应。
///
/// 孤儿规则禁止在 `ol-server` 内为外部类型 [`AppError`] 直接实现 [`IntoResponse`]，
/// 故用本地新类型承载。
pub(crate) struct ServerError(
    /// 待映射的领域错误。
    pub(crate) AppError,
);

impl From<AppError> for ServerError {
    /// 把领域错误包装为 HTTP 错误响应。
    ///
    /// 形参 `error`：领域错误。
    fn from(error: AppError) -> Self {
        Self(error)
    }
}

impl IntoResponse for ServerError {
    /// 业务错误按错误码对应状态码输出；内部错误固定 500 且不泄露诊断消息。
    fn into_response(self) -> Response {
        match self.0 {
            AppError::Business(code, message) => {
                let status = StatusCode::from_u16(code.http_status())
                    .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                (status, Json(ApiResult::<()>::fail(code, message))).into_response()
            }
            AppError::Internal(detail) => {
                error!("OCR 服务内部错误: {detail}");
                let code = BusinessCode::InternalError;
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(ApiResult::<()>::fail(code, code.default_message())),
                )
                    .into_response()
            }
        }
    }
}

/// 构造「请求体无效」业务错误。
fn invalid_body() -> AppError {
    AppError::business(
        BusinessCode::InvalidBody,
        BusinessCode::InvalidBody.default_message(),
    )
}

/// 从请求体提取 `imagePath`：非法 JSON 或非对象体按请求体不可读处理（400/40002），
/// 字段缺失或为 null 时为 `None`。
///
/// 形参 `body`：Axum JSON 提取结果。
fn extract_image_path(
    body: Result<Json<Value>, JsonRejection>,
) -> Result<Option<String>, ServerError> {
    let Json(Value::Object(mut fields)) = body.map_err(|_| ServerError(invalid_body()))? else {
        return Err(ServerError(invalid_body()));
    };
    Ok(match fields.remove("imagePath") {
        Some(Value::String(path)) => Some(path),
        _ => None,
    })
}

/// 执行 OCR 识别：归档 → 识别 → 按识别号回查日志 → 返回统一消息。
///
/// 形参 `state`：OCR 服务共享状态；
/// 形参 `body`：含可选 `imagePath` 的 JSON 请求体。
async fn recognize(
    State(state): State<Arc<OcrApiState>>,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<Json<ApiResult<OcrMessage>>, ServerError> {
    let image_path = extract_image_path(body)?;
    let images = Arc::clone(&state.images);
    let archived =
        run_blocking(move || Ok(images.archive_if_enabled(image_path.as_deref()))).await?;
    let result = state.recognizer.recognize(archived).await?;
    let ocr_no = result.ocr_no.clone();
    let logs = Arc::clone(&state.logs);
    let log = run_blocking(move || logs.find_by_ocr_no(&ocr_no)).await?;
    Ok(Json(ApiResult::ok(OcrMessage::from_log_result(
        log.as_ref(),
        &result,
    ))))
}

/// 返回最新一条历史识别记录；无记录时 `data` 为 null。
///
/// 形参 `state`：OCR 服务共享状态。
async fn latest(
    State(state): State<Arc<OcrApiState>>,
) -> Result<Json<ApiResult<Option<OcrMessage>>>, ServerError> {
    let logs = Arc::clone(&state.logs);
    let log = run_blocking(move || logs.find_latest()).await?;
    Ok(Json(ApiResult::ok(log.as_ref().map(OcrMessage::from_log))))
}

/// 按识别号下发图片：Base64 返回 JSON，二进制返回原始字节与内联文件名。
///
/// 形参 `state`：OCR 服务共享状态；
/// 形参 `ocr_no`：路径中的识别号；
/// 形参 `query`：查询参数，`type` 缺省或空白为 `base64`。
async fn image(
    State(state): State<Arc<OcrApiState>>,
    Path(ocr_no): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ServerError> {
    let format = ImageFormat::from_arg(query.get("type").map(String::as_str))?;
    let images = Arc::clone(&state.images);
    let ocr_no_for_load = ocr_no.clone();
    let loaded = run_blocking(move || images.load_by_ocr_no(Some(&ocr_no_for_load))).await?;
    if format.is_binary() {
        return Ok(binary_response(&ocr_no, &loaded.media_type, loaded.bytes));
    }
    let payload = ImagePayload {
        ocr_no,
        format: format.wire_name().to_owned(),
        media_type: loaded.media_type,
        image_base64: STANDARD.encode(&loaded.bytes),
    };
    Ok(Json(ApiResult::ok(payload)).into_response())
}

/// 构造二进制图片响应。
///
/// 形参 `ocr_no`：识别号，用于下载文件名；
/// 形参 `media_type`：图片媒体类型；
/// 形参 `bytes`：图片原始字节。
fn binary_response(ocr_no: &str, media_type: &str, bytes: Vec<u8>) -> Response {
    let content_type = HeaderValue::from_str(media_type)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
    let disposition = HeaderValue::from_str(&format!(
        "inline; filename=\"{ocr_no}{}\"",
        OcrImageService::extension_for(media_type)
    ))
    .unwrap_or_else(|_| HeaderValue::from_static("inline"));
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CONTENT_DISPOSITION, disposition),
        ],
        bytes,
    )
        .into_response()
}
