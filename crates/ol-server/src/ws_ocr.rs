//! OCR WebSocket 契约：连接即推最新识别、事件广播与按识别号取图。
//!
//! 核心逻辑：连接建立后先订阅事件通道再查询最新日志，既推送当前最新记录，也不漏掉
//! 订阅之后到达的识别完成事件；事件统一经 `OcrMessage::to_api_result` 折算为
//! `ApiResult`（失败事件为 `success=false`、错误码 `OcrFailed`，`data` 仍携带消息），
//! 与 REST 共用同一 JSON 契约。客户端文本 JSON 按 `action` 分发：`latest` 单发最新记录，
//! `image` 按 `type` 返回 Base64 文本帧或原始字节二进制帧；任何错误一律回文本帧
//! `ApiResult.fail`，保证「文本帧恒 JSON、二进制帧恒图片字节」。非 JSON、无 `action`
//! 或未知 `action` 静默忽略，避免对误发/探测产生噪声。
//!
//! 帧顺序与背压：单连接内所有发送串行执行，天然保持帧顺序；事件订阅复用容量 128 的
//! broadcast，慢客户端积压时收到 `Lagged` 并跳过最旧事件，与源项目「有界队列满丢最旧」
//! 的推送语义一致，识别线程永不被慢客户端阻塞。
//! 设计意图：查询日志与读取图片经阻塞线程池执行，WebSocket 任务不因数据库/磁盘 I/O
//! 占用 tokio 工作线程；序列化失败回退硬编码错误 JSON，避免客户端静默收不到消息。

use std::sync::Arc;

use axum::Router;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::Response;
use axum::routing::get;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ol_core::error::{ApiResult, AppError, BusinessCode};
use ol_core::model::ocr::{ImageFormat, ImagePayload, OcrMessage};
use serde::Serialize;
use serde_json::Value;
use tokio::sync::broadcast::error::RecvError;
use tracing::{debug, error, warn};

use crate::state::{OcrApiState, run_blocking};

/// 序列化失败时下发的硬编码错误 JSON，绕过序列化器避免二次失败。
const SERIALIZE_FAIL_JSON: &str =
    r#"{"success":false,"code":50000,"message":"识别结果序列化失败","data":null}"#;

/// 组装 OCR WebSocket 路由。
pub(crate) fn routes() -> Router<Arc<OcrApiState>> {
    Router::new().route("/ws/ocr", get(upgrade))
}

/// 处理 OCR WebSocket 升级请求。
///
/// 形参 `upgrade`：Axum WebSocket 升级提取器；
/// 形参 `state`：OCR 服务共享状态。
async fn upgrade(upgrade: WebSocketUpgrade, State(state): State<Arc<OcrApiState>>) -> Response {
    upgrade.on_upgrade(move |socket| handle_socket(socket, state))
}

/// 单连接主循环：先推最新记录，随后在客户端消息与事件广播之间择一处理。
///
/// 形参 `socket`：已升级的 WebSocket 连接；
/// 形参 `state`：OCR 服务共享状态。
async fn handle_socket(mut socket: WebSocket, state: Arc<OcrApiState>) {
    // 先订阅事件通道再查询历史：保证订阅建立后到达的识别事件不会因查库耗时被跳过。
    let mut events = state.events.subscribe();
    if !send_response(&mut socket, &latest_response(&state).await).await {
        return;
    }
    loop {
        tokio::select! {
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        if !handle_client_text(&mut socket, &state, text.as_str()).await {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Err(error)) => {
                        debug!("WebSocket 接收失败: {error}");
                        break;
                    }
                    // 二进制帧与 Ping/Pong 等非文本请求帧静默忽略，Pong 由底层自动回应。
                    Some(Ok(_)) => {}
                }
            }
            event = events.recv() => {
                match event {
                    Ok(event) => {
                        let response = OcrMessage::to_api_result(event.log.as_ref(), &event.result);
                        if !send_response(&mut socket, &response).await {
                            break;
                        }
                    }
                    // 慢连接积压：跳过已丢弃的最旧事件，继续接收后续最新结果。
                    Err(RecvError::Lagged(skipped)) => {
                        warn!("WebSocket 事件积压,已丢弃最旧 {skipped} 条");
                    }
                    Err(RecvError::Closed) => break,
                }
            }
        }
    }
}

/// 处理客户端文本消息；返回 `false` 表示发送失败应结束连接。
///
/// 形参 `socket`：WebSocket 连接；
/// 形参 `state`：OCR 服务共享状态；
/// 形参 `payload`：客户端原始文本。
async fn handle_client_text(
    socket: &mut WebSocket,
    state: &Arc<OcrApiState>,
    payload: &str,
) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(payload) else {
        debug!("无法解析 WebSocket 客户端消息: {payload}");
        return true;
    };
    let Some(action) = value.get("action").and_then(Value::as_str) else {
        return true;
    };
    match action {
        "latest" => send_response(socket, &latest_response(state).await).await,
        "image" => handle_image_action(socket, state, &value).await,
        other => {
            debug!("未知 WebSocket action: {other}");
            true
        }
    }
}

/// 处理 `image` 动作：Base64 回文本帧，二进制回原始字节帧，错误一律回文本帧。
///
/// 形参 `socket`：WebSocket 连接；
/// 形参 `state`：OCR 服务共享状态；
/// 形参 `value`：已解析的客户端消息（含可选 `ocrNo` 与 `type`）。
async fn handle_image_action(
    socket: &mut WebSocket,
    state: &Arc<OcrApiState>,
    value: &Value,
) -> bool {
    let ocr_no = value
        .get("ocrNo")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let format = match ImageFormat::from_arg(value.get("type").and_then(Value::as_str)) {
        Ok(format) => format,
        Err(error) => return send_failure(socket, error).await,
    };
    let images = Arc::clone(&state.images);
    let ocr_no_for_load = ocr_no.clone();
    let loaded = match run_blocking(move || images.load_by_ocr_no(ocr_no_for_load.as_deref())).await
    {
        Ok(loaded) => loaded,
        Err(error) => return send_failure(socket, error).await,
    };
    if format.is_binary() {
        return socket
            .send(Message::Binary(loaded.bytes.into()))
            .await
            .is_ok();
    }
    let payload = ImagePayload {
        ocr_no: loaded.ocr_no,
        format: format.wire_name().to_owned(),
        media_type: loaded.media_type,
        image_base64: STANDARD.encode(&loaded.bytes),
    };
    send_response(socket, &ApiResult::ok(payload)).await
}

/// 查询最新识别记录并折算为统一响应；查询失败回内部错误文案。
///
/// 形参 `state`：OCR 服务共享状态。
async fn latest_response(state: &Arc<OcrApiState>) -> ApiResult<Option<OcrMessage>> {
    let logs = Arc::clone(&state.logs);
    match run_blocking(move || logs.find_latest()).await {
        Ok(log) => ApiResult::ok(log.as_ref().map(OcrMessage::from_log)),
        Err(AppError::Business(code, message)) => ApiResult::fail(code, message),
        Err(AppError::Internal(detail)) => {
            error!("WebSocket 最新识别查询失败: {detail}");
            internal_failure()
        }
    }
}

/// 发送文本帧失败响应；业务错误透传错误码与文案，内部错误统一兜底文案。
///
/// 形参 `socket`：WebSocket 连接；
/// 形参 `error`：待折算的领域错误。
async fn send_failure(socket: &mut WebSocket, error: AppError) -> bool {
    match error {
        AppError::Business(code, message) => {
            send_response(socket, &ApiResult::<()>::fail(code, message)).await
        }
        AppError::Internal(detail) => {
            error!("WebSocket OCR 内部错误: {detail}");
            send_response(socket, &internal_failure::<()>()).await
        }
    }
}

/// 构造内部错误响应：固定错误码与默认文案，不暴露诊断细节。
fn internal_failure<T>() -> ApiResult<T> {
    ApiResult::fail(
        BusinessCode::InternalError,
        BusinessCode::InternalError.default_message(),
    )
}

/// 发送统一响应文本帧；返回发送是否成功。
///
/// 形参 `socket`：WebSocket 连接；
/// 形参 `result`：待序列化的统一响应。
async fn send_response<T: Serialize>(socket: &mut WebSocket, result: &ApiResult<T>) -> bool {
    socket
        .send(Message::Text(serialize_response(result).into()))
        .await
        .is_ok()
}

/// 序列化统一响应；失败时返回硬编码错误 JSON。
///
/// 形参 `result`：待序列化的统一响应。
fn serialize_response<T: Serialize>(result: &ApiResult<T>) -> String {
    serde_json::to_string(result).unwrap_or_else(|error| {
        warn!("WebSocket 响应序列化失败,使用硬编码错误: {error}");
        SERIALIZE_FAIL_JSON.to_owned()
    })
}

#[cfg(test)]
mod tests {
    use std::fmt;

    use ol_core::error::ApiResult;
    use serde::ser::{Error as _, Serializer};

    use super::{SERIALIZE_FAIL_JSON, serialize_response};

    /// 始终序列化失败的载荷，用于验证硬编码兜底路径。
    struct Broken;

    impl serde::Serialize for Broken {
        /// 直接返回序列化错误。
        ///
        /// 形参 `_serializer`：调用方提供的序列化器（不使用）。
        fn serialize<S: Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
            Err(S::Error::custom("boom"))
        }
    }

    impl fmt::Debug for Broken {
        /// 输出占位名，满足调试格式要求。
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("Broken")
        }
    }

    #[test]
    fn should_fall_back_to_hardcoded_json_when_serialization_fails() {
        let response = ApiResult::ok(Broken);
        assert_eq!(serialize_response(&response), SERIALIZE_FAIL_JSON);
    }
}
