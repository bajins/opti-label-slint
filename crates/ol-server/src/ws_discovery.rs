//! 发现 WebSocket 契约：`/ws/discovery` 请求-响应协议。
//!
//! 核心逻辑逐字对齐源 `DiscoveryWebSocketHandler`：连接建立后不推送任何历史或事件；
//! 客户端文本 JSON 按 `action` 分发并单发给请求连接——`peers`（对端列表）、`self`
//! （自身信息，缺失时为 null）、`heartbeat`（触发心跳后回固定文案）、`status`（模块
//! 状态）；非 JSON、非对象、无 `action` 或未知 `action` 静默忽略（仅 debug 日志），
//! 二进制帧与 Ping/Pong 同样静默忽略。
//!
//! 与源的差异仅为传输适配：源处理器把会话加入集合以支持传输错误清理，本实现每个连接
//! 一个任务、断开即释放，无跨连接状态；发现模块无事件广播（源同）。
//! 序列化失败时下发硬编码 `{"success":false,"code":50000,"message":"发现状态序列化失败",
//! "data":null}`，绕过序列化器避免二次失败。

use std::sync::Arc;

use axum::Router;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::Response;
use axum::routing::get;
use ol_core::error::ApiResult;
use serde::Serialize;
use serde_json::Value;
use tracing::debug;

use crate::state::DiscoveryApiState;

/// 序列化失败时下发的硬编码错误 JSON（对齐源 `DiscoveryWebSocketHandler`）。
const SERIALIZE_FAIL_JSON: &str =
    r#"{"success":false,"code":50000,"message":"发现状态序列化失败","data":null}"#;

/// 组装发现 WebSocket 路由。
pub fn routes() -> Router<Arc<DiscoveryApiState>> {
    Router::new().route("/ws/discovery", get(upgrade))
}

/// 处理发现 WebSocket 升级请求。
///
/// 形参 `upgrade`：Axum WebSocket 升级提取器；
/// 形参 `state`：发现服务共享状态。
async fn upgrade(
    upgrade: WebSocketUpgrade,
    State(state): State<Arc<DiscoveryApiState>>,
) -> Response {
    upgrade.on_upgrade(move |socket| handle_socket(socket, state))
}

/// 单连接主循环：读取客户端文本帧并按 action 应答。
///
/// 形参 `socket`：已升级的 WebSocket 连接；
/// 形参 `state`：发现服务共享状态。
async fn handle_socket(mut socket: WebSocket, state: Arc<DiscoveryApiState>) {
    loop {
        match socket.recv().await {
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
}

/// 处理客户端文本消息；返回 `false` 表示发送失败应结束连接。
///
/// 形参 `socket`：WebSocket 连接；
/// 形参 `state`：发现服务共享状态；
/// 形参 `payload`：客户端原始文本。
async fn handle_client_text(
    socket: &mut WebSocket,
    state: &Arc<DiscoveryApiState>,
    payload: &str,
) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(payload) else {
        debug!("无法解析 WebSocket 发现消息: {payload}");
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
        "peers" => send_response(socket, &ApiResult::ok(state.service.get_peers())).await,
        "self" => send_response(socket, &ApiResult::ok(state.service.get_self_info())).await,
        "heartbeat" => {
            state.service.trigger_heartbeat().await;
            send_response(socket, &ApiResult::ok("heartbeat triggered")).await
        }
        "status" => send_response(socket, &ApiResult::ok(state.service.status())).await,
        other => {
            debug!("未知 WebSocket action: {other}");
            true
        }
    }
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
        tracing::warn!("WebSocket 发现响应序列化失败,使用硬编码错误: {error}");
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
            r#"{"success":false,"code":50000,"message":"发现状态序列化失败","data":null}"#
        );
    }
}
