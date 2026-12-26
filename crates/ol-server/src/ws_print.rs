//! 打印 WebSocket 契约：连接测试、执行打印、打印机列表、任务状态与任务进度广播。
//!
//! 核心逻辑逐字对齐源 `PrintWebSocketHandler`：
//! - 连接建立后先订阅任务状态事件，不推送历史；客户端文本 JSON 按 `action` 分发：
//!   `connect-test` 单发连接测试结果；`execute` 取 `data` 解析为打印请求并执行（缺失/
//!   `null` 回 `40002/打印参数不能为空`，解析失败回 `40002/打印参数解析失败`，业务错误
//!   透传错误码，系统异常固定 `5000/打印服务异常`）；`printers` 回打印机名称列表；
//!   `task-status` 回任务快照（不存在时 `taskId=null`、`FAIL`、`任务不存在`）；
//! - 非 JSON、非对象、无 `action` 或未知 `action` 静默忽略，避免对误发/探测产生噪声；
//! - 任务状态更新广播给所有在线连接，快照包装为 `ApiResult`；序列化失败回退硬编码
//!   `{"success":false,"code":5000,"message":"打印响应序列化失败","data":null}`。
//!
//! 帧顺序与背压：单连接内所有发送串行执行，天然保持帧顺序；事件订阅复用任务管理器的
//! 容量 128 广播通道，慢连接积压时收到 `Lagged` 并跳过最旧事件。
//! 设计意图：查询与执行经阻塞线程池完成，WebSocket 任务不因数据库/打印机 I/O 占用
//! tokio 工作线程；每个连接独立订阅，连接断开即释放订阅。

use std::sync::Arc;

use axum::Router;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::Response;
use axum::routing::get;
use ol_core::error::{ApiResult, BusinessCode};
use ol_print::engine::{CODE_UNKNOWN, PrintError, PrintRequest, PrintTaskResult};
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::broadcast::error::RecvError;
use tracing::{debug, error, warn};

use crate::print::{connect_test_result, execute_and_mark};
use crate::state::{PrintApiState, run_blocking};

/// 序列化失败时下发的硬编码错误 JSON，绕过序列化器避免二次失败。
const SERIALIZE_FAIL_JSON: &str =
    r#"{"success":false,"code":5000,"message":"打印响应序列化失败","data":null}"#;

/// 执行打印系统异常时对外的固定文案（对齐源 WebSocket 处理器）。
const PRINT_SYSTEM_FAIL_MESSAGE: &str = "打印服务异常";

/// 组装打印 WebSocket 路由。
pub fn routes() -> Router<Arc<PrintApiState>> {
    Router::new().route("/ws/print", get(upgrade))
}

/// 处理打印 WebSocket 升级请求。
///
/// 形参 `upgrade`：Axum WebSocket 升级提取器；
/// 形参 `state`：打印服务共享状态。
async fn upgrade(upgrade: WebSocketUpgrade, State(state): State<Arc<PrintApiState>>) -> Response {
    upgrade.on_upgrade(move |socket| handle_socket(socket, state))
}

/// 单连接主循环：在客户端消息与任务状态广播之间择一处理。
///
/// 形参 `socket`：已升级的 WebSocket 连接；
/// 形参 `state`：打印服务共享状态。
async fn handle_socket(mut socket: WebSocket, state: Arc<PrintApiState>) {
    // 先订阅事件通道，保证订阅建立后的任务更新不会漏推；打印端点无连接即推语义。
    let mut events = state.tasks.subscribe();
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
                    Ok(result) => {
                        if !send_response(&mut socket, &ApiResult::ok(result)).await {
                            break;
                        }
                    }
                    // 慢连接积压：跳过已丢弃的最旧事件，继续接收后续最新状态。
                    Err(RecvError::Lagged(skipped)) => {
                        warn!("WebSocket 打印任务事件积压,已丢弃最旧 {skipped} 条");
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
/// 形参 `state`：打印服务共享状态；
/// 形参 `payload`：客户端原始文本。
async fn handle_client_text(
    socket: &mut WebSocket,
    state: &Arc<PrintApiState>,
    payload: &str,
) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(payload) else {
        debug!("无法解析 WebSocket 打印消息: {payload}");
        return true;
    };
    // 非对象消息与无 action 字段消息静默忽略，避免对误发/探测产生噪声回复。
    if !value.is_object() {
        return true;
    }
    let Some(action) = value.get("action").and_then(Value::as_str) else {
        return true;
    };
    match action {
        "connect-test" => send_response(socket, &ApiResult::ok(connect_test_result(state))).await,
        "execute" => handle_execute(socket, state, &value).await,
        "printers" => handle_printers(socket, state).await,
        "task-status" => handle_task_status(socket, state, &value).await,
        other => {
            debug!("未知 WebSocket action: {other}");
            true
        }
    }
}

/// 处理 `execute` 动作：解析 `data` 并执行打印，异常按源双轨折算。
///
/// 形参 `socket`：WebSocket 连接；
/// 形参 `state`：打印服务共享状态；
/// 形参 `value`：已解析的客户端消息（含 `data`）。
async fn handle_execute(socket: &mut WebSocket, state: &Arc<PrintApiState>, value: &Value) -> bool {
    let request = match value.get("data") {
        None | Some(Value::Null) => {
            return send_response(
                socket,
                &ApiResult::<String>::fail(BusinessCode::InvalidBody, "打印参数不能为空"),
            )
            .await;
        }
        // 直接从已解析的 `data` 引用反序列化，避免为大载荷请求再克隆一份完整 JSON 树。
        Some(data) => match PrintRequest::deserialize(data) {
            Ok(request) => request,
            Err(error) => {
                debug!("execute 动作 data 解析失败: {error}");
                return send_response(
                    socket,
                    &ApiResult::<String>::fail(BusinessCode::InvalidBody, "打印参数解析失败"),
                )
                .await;
            }
        },
    };
    match execute_and_mark(state, request).await {
        Ok(result) => send_response(socket, &ApiResult::ok(result)).await,
        // 业务异常透传打印包错误码与文案。
        Err(PrintError::Business { code, message }) => {
            send_response(socket, &ApiResult::<()>::fail_code(code, message)).await
        }
        Err(PrintError::System(detail)) => {
            error!("WebSocket execute 打印异常: {detail}");
            send_response(
                socket,
                &ApiResult::<()>::fail_code(CODE_UNKNOWN, PRINT_SYSTEM_FAIL_MESSAGE),
            )
            .await
        }
    }
}

/// 处理 `printers` 动作：查询打印机名称列表并单发。
///
/// 形参 `socket`：WebSocket 连接；
/// 形参 `state`：打印服务共享状态。
async fn handle_printers(socket: &mut WebSocket, state: &Arc<PrintApiState>) -> bool {
    let executor = Arc::clone(&state.executor);
    match run_blocking(move || Ok(executor.printer_names())).await {
        Ok(names) => send_response(socket, &ApiResult::ok(names)).await,
        Err(error) => {
            error!("WebSocket printers 查询异常: {error}");
            send_response(socket, &internal_failure()).await
        }
    }
}

/// 处理 `task-status` 动作：按 `taskId` 查询任务快照并单发。
///
/// 形参 `socket`：WebSocket 连接；
/// 形参 `state`：打印服务共享状态；
/// 形参 `value`：已解析的客户端消息（含可选 `taskId`）。
async fn handle_task_status(
    socket: &mut WebSocket,
    state: &Arc<PrintApiState>,
    value: &Value,
) -> bool {
    // 缺失/null 按空值查询（任务不存在）；非字符串按缺失处理（源 asText 会把数字/布尔
    // 字符串化，边界差异见 parity 清单）。
    let task_id = value
        .get("taskId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let tasks = Arc::clone(&state.tasks);
    let queried =
        run_blocking(move || Ok(tasks.query(task_id.as_deref().unwrap_or_default()))).await;
    match queried {
        Ok(result) => {
            let result = result.unwrap_or_else(PrintTaskResult::missing);
            send_response(socket, &ApiResult::ok(result)).await
        }
        Err(error) => {
            error!("WebSocket task-status 查询异常: {error}");
            send_response(socket, &internal_failure()).await
        }
    }
}

/// 构造内部错误响应：固定错误码与默认文案，不暴露诊断细节。
fn internal_failure() -> ApiResult<()> {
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
        warn!("WebSocket 打印响应序列化失败,使用硬编码错误: {error}");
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
        assert_eq!(
            SERIALIZE_FAIL_JSON,
            r#"{"success":false,"code":5000,"message":"打印响应序列化失败","data":null}"#
        );
    }
}
