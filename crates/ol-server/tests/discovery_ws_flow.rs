//! 发现 WebSocket 契约测试。
//!
//! 以真实 `start_with_print_and_discovery(0, ...)` 监听与 `tokio-tungstenite` 客户端覆盖
//! `/ws/discovery`：连接不推送、`peers`/`self`/`heartbeat`/`status` 请求-响应、非 JSON/
//! 非对象/无 action/未知 action 与二进制帧静默忽略、`ApiResult` 契约，以及未装配发现
//! 状态时不注册端点（握手 404）。同时验证 `/ws/print` 在同一监听上保持可用。
//! 设计意图：全部端口以内存假实现注入，不接触数据库、打印机与真实发现网络；发现源
//! 处理器为纯请求-响应协议，无事件广播与连接即推语义。

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use ol_core::error::AppError;
use ol_core::model::ocr::{OcrLog, OcrResult};
use ol_core::service::ocr_image::LoadedImage;
use ol_print::discovery::model::{DiscoveryEvent, DiscoveryStatusResult, PeerInfo};
use ol_print::discovery::service::DiscoveryService;
use ol_print::engine::{PrintError, PrintRequest, PrintTaskManager, PrintTaskResult};
use ol_server::state::{
    DiscoveryApiState, OcrApiState, OcrImagePort, OcrLogPort, OcrRecognizer, OcrServerHandle,
    PrintApiState, PrintExecutor, PrintTaskPort, PrintedMarker, new_channel, start_with_print,
    start_with_print_and_discovery,
};
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::sync::broadcast;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

/// 固定在测试中的打印服务当前时间文本。
const FIXED_NOW: &str = "2026-01-02T03:04:05.000Z";

/// 假发现服务：返回固定对端/自身/状态并记录心跳触发次数。
struct FakeDiscovery {
    /// 在线对端列表。
    peers: Mutex<Vec<PeerInfo>>,
    /// 自身信息。
    self_info: Option<PeerInfo>,
    /// 状态响应。
    status: DiscoveryStatusResult,
    /// 心跳触发次数。
    heartbeats: AtomicUsize,
    /// 事件发送端（保持通道存活）。
    events: broadcast::Sender<DiscoveryEvent>,
}

impl FakeDiscovery {
    /// 构造假发现服务。
    ///
    /// 形参 `peers`：在线对端列表；
    /// 形参 `self_info`：自身信息。
    fn new(peers: Vec<PeerInfo>, self_info: Option<PeerInfo>) -> Arc<Self> {
        let (events, _receiver) = broadcast::channel(8);
        Arc::new(Self {
            peers: Mutex::new(peers),
            self_info,
            status: DiscoveryStatusResult {
                enabled: true,
                peer_count: 1,
                active_providers: vec!["udp-multicast".to_owned(), "gossip".to_owned()],
            },
            heartbeats: AtomicUsize::new(0),
            events,
        })
    }

    /// 返回心跳触发次数。
    fn heartbeats(&self) -> usize {
        self.heartbeats.load(Ordering::SeqCst)
    }
}

impl DiscoveryService for FakeDiscovery {
    /// 返回预置对端列表。
    fn get_peers(&self) -> Vec<PeerInfo> {
        self.peers.lock().expect("对端锁").clone()
    }

    /// 返回预置自身信息。
    fn get_self_info(&self) -> Option<PeerInfo> {
        self.self_info.clone()
    }

    /// 记录一次心跳触发。
    fn trigger_heartbeat<'a>(&'a self) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        self.heartbeats.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {})
    }

    /// 返回预置状态响应。
    fn status(&self) -> DiscoveryStatusResult {
        self.status.clone()
    }

    /// 订阅事件（本测试不产生事件）。
    fn subscribe(&self) -> broadcast::Receiver<DiscoveryEvent> {
        self.events.subscribe()
    }
}

/// 构造全字段对端。
fn peer() -> PeerInfo {
    PeerInfo::new(
        "client-1",
        "node-1",
        "192.168.1.10",
        9000,
        vec!["HP-LaserJet".to_owned()],
        1_700_000_000_000,
        Default::default(),
    )
}

/// 发现测试夹具。
struct Fixture {
    /// 假发现服务。
    discovery: Arc<FakeDiscovery>,
    /// 发现服务共享状态。
    state: Arc<DiscoveryApiState>,
}

/// 构造发现测试夹具（自身信息为固定对端）。
fn fixture() -> Fixture {
    let discovery = FakeDiscovery::new(vec![peer()], Some(peer()));
    let state = Arc::new(DiscoveryApiState::new(discovery.clone()));
    Fixture { discovery, state }
}

/// 启动 OCR+打印+发现合并监听。
///
/// 形参 `fixture`：发现测试夹具。
async fn start_discovery_server(fixture: &Fixture) -> OcrServerHandle {
    start_with_print_and_discovery(0, ocr_state(), print_state(), Arc::clone(&fixture.state))
        .await
        .expect("合并服务应启动")
}

/// WebSocket 客户端类型别名。
type WsClient = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// 连接指定 WebSocket 端点。
///
/// 形参 `addr`：服务实际监听地址；
/// 形参 `path`：端点路径。
async fn connect_ws(addr: SocketAddr, path: &str) -> WsClient {
    let addr = if addr.ip().is_unspecified() {
        SocketAddr::from(([127, 0, 0, 1], addr.port()))
    } else {
        addr
    };
    let (socket, _) = tokio_tungstenite::connect_async(format!("ws://{addr}{path}"))
        .await
        .expect("WebSocket 应连接成功");
    socket
}

/// 发送一条文本消息。
///
/// 形参 `socket`：WebSocket 客户端；
/// 形参 `payload`：文本消息内容。
async fn send_text(socket: &mut WsClient, payload: &str) {
    socket
        .send(Message::Text(payload.to_owned().into()))
        .await
        .expect("发送文本帧");
}

/// 读取下一文本帧并解析 JSON。
///
/// 形参 `socket`：WebSocket 客户端。
async fn next_json(socket: &mut WsClient) -> Value {
    let message = timeout(Duration::from_secs(5), socket.next())
        .await
        .expect("等待 WebSocket 帧超时")
        .expect("WebSocket 连接应保持")
        .expect("WebSocket 帧应有效");
    match message {
        Message::Text(text) => serde_json::from_str(text.as_str()).expect("文本帧应为 JSON"),
        other => panic!("期望文本帧,实际: {other:?}"),
    }
}

/// 断言在给定时间内没有收到任何帧（连接不推送/静默忽略语义）。
///
/// 形参 `socket`：WebSocket 客户端。
async fn assert_silent(socket: &mut WsClient) {
    let outcome = timeout(Duration::from_millis(300), socket.next()).await;
    assert!(outcome.is_err(), "不应收到任何帧: {outcome:?}");
}

/// 连接后不推送任何历史，四个动作均为请求-响应且字段对齐源。
#[tokio::test]
async fn should_answer_discovery_actions_without_initial_push() {
    let fixture = fixture();
    let handle = start_discovery_server(&fixture).await;
    let mut socket = connect_ws(handle.addr, "/ws/discovery").await;
    // 发现模块无「连接即推」语义。
    assert_silent(&mut socket).await;

    send_text(&mut socket, r#"{"action":"peers"}"#).await;
    let frame = next_json(&mut socket).await;
    assert_eq!(frame["success"], true);
    assert_eq!(frame["code"], 0);
    assert_eq!(frame["message"], "成功");
    assert_eq!(frame["data"][0]["clientId"], "client-1");
    assert_eq!(frame["data"][0]["lastSeen"], 1_700_000_000_000_i64);

    send_text(&mut socket, r#"{"action":"self"}"#).await;
    let frame = next_json(&mut socket).await;
    assert_eq!(frame["success"], true);
    assert_eq!(frame["data"]["clientName"], "node-1");

    send_text(&mut socket, r#"{"action":"heartbeat"}"#).await;
    let frame = next_json(&mut socket).await;
    assert_eq!(frame["success"], true);
    assert_eq!(frame["data"], "heartbeat triggered");
    assert_eq!(fixture.discovery.heartbeats(), 1);

    send_text(&mut socket, r#"{"action":"status"}"#).await;
    let frame = next_json(&mut socket).await;
    assert_eq!(frame["success"], true);
    assert_eq!(frame["data"]["enabled"], true);
    assert_eq!(frame["data"]["peerCount"], 1);
    assert_eq!(
        frame["data"]["activeProviders"],
        serde_json::json!(["udp-multicast", "gossip"])
    );

    handle.shutdown().await;
}

/// 非 JSON、非对象、无 action、未知 action 与二进制帧静默忽略，随后请求仍可应答。
#[tokio::test]
async fn should_ignore_invalid_frames_and_keep_connection() {
    let fixture = fixture();
    let handle = start_discovery_server(&fixture).await;
    let mut socket = connect_ws(handle.addr, "/ws/discovery").await;

    for payload in [
        "not a json",
        "[1,2,3]",
        r#"{"x":1}"#,
        r#"{"action":"nope"}"#,
        r#"{"action":123}"#,
        // 源对 null action 会在 switch 处 NPE 断连；Rust 按无 action 忽略（P-244）。
        r#"{"action":null}"#,
        r#"{"action":true}"#,
    ] {
        send_text(&mut socket, payload).await;
    }
    socket
        .send(Message::Binary(vec![1_u8, 2, 3].into()))
        .await
        .expect("发送二进制帧");
    assert_silent(&mut socket).await;

    // 连接仍可用：有效请求得到单发响应。
    send_text(&mut socket, r#"{"action":"peers"}"#).await;
    let frame = next_json(&mut socket).await;
    assert_eq!(frame["success"], true);

    handle.shutdown().await;
}

/// 未装配发现状态时不注册 `/ws/discovery`（握手 404），打印端点仍可用。
#[tokio::test]
async fn should_not_register_discovery_websocket_when_disabled() {
    let handle = start_with_print(0, ocr_state(), print_state())
        .await
        .expect("OCR+打印服务应启动");
    let addr = if handle.addr.ip().is_unspecified() {
        SocketAddr::from(([127, 0, 0, 1], handle.addr.port()))
    } else {
        handle.addr
    };
    let outcome = tokio_tungstenite::connect_async(format!("ws://{addr}/ws/discovery")).await;
    assert!(outcome.is_err(), "未注册端点握手应失败");

    // 打印 WebSocket 与 OCR WebSocket 在同一监听上保持可用。
    let mut print_socket = connect_ws(handle.addr, "/ws/print").await;
    send_text(&mut print_socket, r#"{"action":"connect-test"}"#).await;
    let frame = next_json(&mut print_socket).await;
    assert_eq!(frame["success"], true);
    assert_eq!(frame["data"]["msg"], "connect succeed");

    handle.shutdown().await;
}

/// 恒不执行的假识别器：仅用于装配 OCR 状态。
struct NoopRecognizer;

impl OcrRecognizer for NoopRecognizer {
    /// 返回内部错误（本测试不触发识别）。
    ///
    /// 形参 `_image_path`：待识别图片路径（桩不使用）。
    fn recognize<'a>(
        &'a self,
        _image_path: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<OcrResult, AppError>> + Send + 'a>> {
        Box::pin(async { Err(AppError::internal("发现 WebSocket 测试不应触发识别")) })
    }
}

/// 恒空的假识别日志端口。
struct NoopLogs;

impl OcrLogPort for NoopLogs {
    /// 恒无最新记录。
    fn find_latest(&self) -> Result<Option<OcrLog>, AppError> {
        Ok(None)
    }

    /// 恒无匹配记录。
    ///
    /// 形参 `_ocr_no`：识别号（桩不使用）。
    fn find_by_ocr_no(&self, _ocr_no: &str) -> Result<Option<OcrLog>, AppError> {
        Ok(None)
    }
}

/// 恒失败的假图片端口。
struct NoopImages;

impl OcrImagePort for NoopImages {
    /// 不归档，返回 `None`。
    ///
    /// 形参 `_image_path`：待归档图片路径（桩不使用）。
    fn archive_if_enabled(&self, _image_path: Option<&str>) -> Option<String> {
        None
    }

    /// 返回内部错误（本测试不取图）。
    ///
    /// 形参 `_ocr_no`：识别号（桩不使用）。
    fn load_by_ocr_no(&self, _ocr_no: Option<&str>) -> Result<LoadedImage, AppError> {
        Err(AppError::internal("发现 WebSocket 测试不应取图"))
    }
}

/// 构造仅含空端口的 OCR 状态。
fn ocr_state() -> Arc<OcrApiState> {
    let (events, _sink) = new_channel();
    Arc::new(OcrApiState::new(
        Arc::new(NoopRecognizer),
        Arc::new(NoopLogs),
        Arc::new(NoopImages),
        events,
    ))
}

/// 假打印执行端口：恒成功且无打印机。
struct NoopExecutor;

impl PrintExecutor for NoopExecutor {
    /// 恒返回成功文案。
    ///
    /// 形参 `_request`：打印请求（桩不使用）。
    fn execute(&self, _request: PrintRequest) -> Result<String, PrintError> {
        Ok("打印成功".to_owned())
    }

    /// 无打印机。
    fn printer_names(&self) -> Vec<String> {
        Vec::new()
    }
}

/// 假任务端口：委托真实任务管理器。
struct NoopTasks {
    /// 真实任务管理器。
    manager: PrintTaskManager,
}

impl PrintTaskPort for NoopTasks {
    /// 委托任务管理器查询快照。
    ///
    /// 形参 `task_id`：任务 ID。
    fn query(&self, task_id: &str) -> Option<PrintTaskResult> {
        self.manager.query(task_id)
    }

    /// 委托任务管理器订阅状态事件。
    fn subscribe(&self) -> broadcast::Receiver<PrintTaskResult> {
        self.manager.subscribe()
    }
}

/// 假打印时间回写端口。
struct NoopMarker;

impl PrintedMarker for NoopMarker {
    /// 空操作。
    ///
    /// 形参 `_ocr_no`：识别号（桩不使用）。
    fn mark_printed(&self, _ocr_no: &str) {}
}

/// 构造仅含空端口的打印状态。
fn print_state() -> Arc<PrintApiState> {
    Arc::new(PrintApiState::new(
        Arc::new(NoopExecutor),
        Arc::new(NoopTasks {
            manager: PrintTaskManager::new(),
        }),
        Arc::new(NoopMarker),
        Arc::new(|| FIXED_NOW.to_owned()),
    ))
}
