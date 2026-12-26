//! 打印 WebSocket 契约测试。
//!
//! 以真实 `start_with_print(0, ...)` 监听与 `tokio-tungstenite` 客户端覆盖 `/ws/print`
//! 四个动作（连接测试/执行打印/打印机列表/任务状态）、execute 双轨错误、任务状态缺失
//! 结构、非 JSON/未知 action 静默忽略、任务状态事件广播（无历史回放、关闭连接后继续
//! 广播），以及 `/ws/print` 与 `/ws/ocr` 同一监听的共存性。
//! 设计意图：全部端口以内存假实现注入，不接触数据库与打印机；当前时间固定，广播直接
//! 驱动真实任务管理器产生事件，验证「订阅后仅推送未来事件」的源语义。

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use ol_core::error::AppError;
use ol_core::model::ocr::{OcrLog, OcrResult};
use ol_core::service::ocr_image::LoadedImage;
use ol_print::engine::{
    PrintError, PrintRequest, PrintTaskManager, PrintTaskResult, PrintTaskStatus,
};
use ol_server::state::{
    OcrApiState, OcrImagePort, OcrLogPort, OcrRecognizer, OcrServerHandle, PrintApiState,
    PrintExecutor, PrintTaskPort, PrintedMarker, new_channel, start_with_print,
};
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::sync::broadcast;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

/// 固定在测试中的服务器当前时间文本（Jackson `Date` 形态）。
const FIXED_NOW: &str = "2026-01-02T03:04:05.000Z";

/// 假打印执行端口：记录请求并返回预设结果。
struct FakeExecutor {
    /// 每次执行返回的结果（克隆返回，支持多次调用）。
    outcome: Mutex<Result<String, PrintError>>,
    /// `printer_names` 返回的名称列表。
    printers: Vec<String>,
    /// 收到的打印请求（按调用顺序）。
    requests: Mutex<Vec<PrintRequest>>,
}

impl FakeExecutor {
    /// 构造指定打印机列表的假执行端口。
    ///
    /// 形参 `outcome`：每次执行返回的结果；
    /// 形参 `printers`：`printer_names` 返回的名称列表。
    fn new(outcome: Result<String, PrintError>, printers: Vec<String>) -> Arc<Self> {
        Arc::new(Self {
            outcome: Mutex::new(outcome),
            printers,
            requests: Mutex::new(Vec::new()),
        })
    }

    /// 返回已记录的打印请求副本。
    fn requests(&self) -> Vec<PrintRequest> {
        self.requests.lock().expect("打印请求锁").clone()
    }
}

impl PrintExecutor for FakeExecutor {
    /// 记录请求并返回预设结果。
    ///
    /// 形参 `request`：待执行的打印请求。
    fn execute(&self, request: PrintRequest) -> Result<String, PrintError> {
        self.requests.lock().expect("打印请求锁").push(request);
        self.outcome.lock().expect("打印结果锁").clone()
    }

    /// 返回预置打印机名称列表。
    fn printer_names(&self) -> Vec<String> {
        self.printers.clone()
    }
}

/// 假任务端口：委托真实任务管理器，事件广播一并复用。
struct FakeTasks {
    /// 真实任务管理器。
    manager: PrintTaskManager,
}

impl FakeTasks {
    /// 构造空任务表端口。
    fn new() -> Arc<Self> {
        Arc::new(Self {
            manager: PrintTaskManager::new(),
        })
    }
}

impl PrintTaskPort for FakeTasks {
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

/// 假打印时间回写端口：记录回写入参。
#[derive(Default)]
struct FakeMarker {
    /// 回写调用收到的识别号（按调用顺序）。
    calls: Mutex<Vec<String>>,
}

impl FakeMarker {
    /// 返回已记录的识别号副本。
    fn calls(&self) -> Vec<String> {
        self.calls.lock().expect("回写记录锁").clone()
    }
}

impl PrintedMarker for FakeMarker {
    /// 记录一次回写调用。
    ///
    /// 形参 `ocr_no`：打印请求携带的识别号。
    fn mark_printed(&self, ocr_no: &str) {
        self.calls
            .lock()
            .expect("回写记录锁")
            .push(ocr_no.to_owned());
    }
}

/// 打印测试夹具：共享状态与各端口句柄。
struct Fixture {
    /// 假执行端口。
    executor: Arc<FakeExecutor>,
    /// 假任务端口。
    tasks: Arc<FakeTasks>,
    /// 假回写端口。
    marker: Arc<FakeMarker>,
    /// 打印服务共享状态。
    state: Arc<PrintApiState>,
}

/// 构造打印测试夹具。
///
/// 形参 `outcome`：执行端口每次返回的结果；
/// 形参 `printers`：打印机名称列表。
fn fixture(outcome: Result<String, PrintError>, printers: Vec<String>) -> Fixture {
    let executor = FakeExecutor::new(outcome, printers);
    let tasks = FakeTasks::new();
    let marker = Arc::new(FakeMarker::default());
    let now: Arc<dyn Fn() -> String + Send + Sync> = Arc::new(|| FIXED_NOW.to_owned());
    let state = Arc::new(PrintApiState::new(
        executor.clone(),
        tasks.clone(),
        marker.clone(),
        now,
    ));
    Fixture {
        executor,
        tasks,
        marker,
        state,
    }
}

/// 恒不执行的假识别器：仅用于装配 OCR 状态验证同监听共存。
struct NoopRecognizer;

impl OcrRecognizer for NoopRecognizer {
    /// 返回内部错误（本测试不触发识别）。
    ///
    /// 形参 `_image_path`：待识别图片路径（桩不使用）。
    fn recognize<'a>(
        &'a self,
        _image_path: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<OcrResult, AppError>> + Send + 'a>> {
        Box::pin(async { Err(AppError::internal("WebSocket 共存测试不应触发识别")) })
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
        Err(AppError::internal("WebSocket 共存测试不应取图"))
    }
}

/// 构造仅含空端口的 OCR 状态，用于验证合并监听。
fn ocr_state() -> Arc<OcrApiState> {
    let (events, _sink) = new_channel();
    Arc::new(OcrApiState::new(
        Arc::new(NoopRecognizer),
        Arc::new(NoopLogs),
        Arc::new(NoopImages),
        events,
    ))
}

/// 启动打印与 OCR 合并监听并返回句柄与夹具。
///
/// 形参 `outcome`：执行端口每次返回的结果；
/// 形参 `printers`：打印机名称列表。
async fn start_print_server(
    outcome: Result<String, PrintError>,
    printers: Vec<String>,
) -> (OcrServerHandle, Fixture) {
    let fixture = fixture(outcome, printers);
    let handle = start_with_print(0, ocr_state(), Arc::clone(&fixture.state))
        .await
        .expect("合并服务应启动");
    (handle, fixture)
}

/// WebSocket 客户端类型别名。
type WsClient = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// 连接指定 WebSocket 端点。
///
/// 形参 `addr`：服务实际监听地址（`0.0.0.0` 时改连回环地址）；
/// 形参 `path`：端点路径（如 `/ws/print`）。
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

/// 关闭客户端连接。
///
/// 形参 `socket`：WebSocket 客户端。
async fn close(socket: &mut WsClient) {
    socket.close(None).await.expect("关闭客户端");
}

/// 完成连接握手：发送 `connect-test` 并收到响应。
///
/// 服务端在进入读循环前订阅任务广播，收到该响应可确认订阅已建立，避免握手完成后
/// 立即触发任务更新时广播被漏收的竞态。
///
/// 形参 `socket`：WebSocket 客户端。
async fn handshake(socket: &mut WsClient) {
    send_text(socket, r#"{"action":"connect-test"}"#).await;
    let frame = next_json(socket).await;
    assert_eq!(frame["success"], true);
    assert_eq!(frame["data"]["msg"], "connect succeed");
}

#[tokio::test]
async fn should_answer_connect_test_and_keep_ocr_websocket_on_same_listener() {
    let (handle, _fixture) = start_print_server(Ok("打印成功".to_owned()), Vec::new()).await;
    let mut print_socket = connect_ws(handle.addr, "/ws/print").await;
    send_text(&mut print_socket, r#"{"action":"connect-test"}"#).await;

    let frame = next_json(&mut print_socket).await;
    assert_eq!(
        frame,
        serde_json::json!({
            "success": true,
            "code": 0,
            "message": "成功",
            "data": {
                "msg": "connect succeed",
                "state": "y",
                "currentTime": FIXED_NOW
            }
        })
    );

    // OCR 端点仍在同一监听上：连接即推最新记录（无记录时为 null）。
    let mut ocr_socket = connect_ws(handle.addr, "/ws/ocr").await;
    let latest = next_json(&mut ocr_socket).await;
    assert_eq!(latest["success"], true);
    assert_eq!(latest["data"], Value::Null);

    close(&mut ocr_socket).await;
    close(&mut print_socket).await;
    handle.shutdown().await;
}

#[tokio::test]
async fn should_execute_sync_print_and_mark_printed_once() {
    let (handle, fixture) = start_print_server(Ok("打印成功".to_owned()), Vec::new()).await;
    let mut socket = connect_ws(handle.addr, "/ws/print").await;
    send_text(
        &mut socket,
        r#"{"action":"execute","data":{"prtToolType":4,"ocrNo":"OCR-WS-1"}}"#,
    )
    .await;

    let frame = next_json(&mut socket).await;
    assert_eq!(frame["success"], true);
    assert_eq!(frame["code"], 0);
    assert_eq!(frame["data"], "打印成功");
    assert_eq!(
        fixture.marker.calls(),
        vec!["OCR-WS-1".to_owned()],
        "同步成功应回写一次识别日志"
    );
    let requests = fixture.executor.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].ocr_no.as_deref(), Some("OCR-WS-1"));

    close(&mut socket).await;
    handle.shutdown().await;
}

#[tokio::test]
async fn should_coerce_scalars_when_deserializing_ws_execute_data() {
    // WS 直接从已解析的 `data` 引用反序列化（不克隆），标量宽容转换必须同样生效。
    let (handle, fixture) = start_print_server(Ok("打印成功".to_owned()), Vec::new()).await;
    let mut socket = connect_ws(handle.addr, "/ws/print").await;
    send_text(
        &mut socket,
        r#"{"action":"execute","data":{"prtToolType":"4","ocrNo":123,"contentToPdf":"true"}}"#,
    )
    .await;

    let frame = next_json(&mut socket).await;
    assert_eq!(frame["success"], true);
    let requests = fixture.executor.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].prt_tool_type, Some(4));
    assert_eq!(requests[0].ocr_no.as_deref(), Some("123"));
    assert_eq!(requests[0].content_to_pdf, Some(true));
    assert_eq!(fixture.marker.calls(), vec!["123".to_owned()]);

    close(&mut socket).await;
    handle.shutdown().await;
}

#[tokio::test]
async fn should_skip_mark_printed_for_async_and_callback_modes() {
    let (handle, fixture) = start_print_server(Ok("task-123".to_owned()), Vec::new()).await;
    let mut socket = connect_ws(handle.addr, "/ws/print").await;
    for payload in [
        r#"{"action":"execute","data":{"prtToolType":4,"ocrNo":"OCR-ASYNC","printMode":"async"}}"#,
        r#"{"action":"execute","data":{"prtToolType":4,"ocrNo":"OCR-CALLBACK","callbackUrl":"http://127.0.0.1/cb"}}"#,
    ] {
        send_text(&mut socket, payload).await;
        let frame = next_json(&mut socket).await;
        assert_eq!(frame["success"], true);
        assert_eq!(frame["data"], "task-123");
    }
    assert_eq!(fixture.executor.requests().len(), 2);
    assert!(fixture.marker.calls().is_empty(), "异步/回调模式不应回写");

    close(&mut socket).await;
    handle.shutdown().await;
}

#[tokio::test]
async fn should_reject_execute_without_data_or_with_unparseable_data() {
    let (handle, fixture) = start_print_server(Ok("打印成功".to_owned()), Vec::new()).await;
    let mut socket = connect_ws(handle.addr, "/ws/print").await;

    for payload in [
        r#"{"action":"execute"}"#,
        r#"{"action":"execute","data":null}"#,
    ] {
        send_text(&mut socket, payload).await;
        let frame = next_json(&mut socket).await;
        assert_eq!(frame["success"], false, "请求 {payload}");
        assert_eq!(frame["code"], 40002, "请求 {payload}");
        assert_eq!(frame["message"], "打印参数不能为空", "请求 {payload}");
        assert_eq!(frame["data"], Value::Null, "请求 {payload}");
    }
    for payload in [
        r#"{"action":"execute","data":"x"}"#,
        r#"{"action":"execute","data":[]}"#,
        r#"{"action":"execute","data":{"prtToolType":"x"}}"#,
    ] {
        send_text(&mut socket, payload).await;
        let frame = next_json(&mut socket).await;
        assert_eq!(frame["success"], false, "请求 {payload}");
        assert_eq!(frame["code"], 40002, "请求 {payload}");
        assert_eq!(frame["message"], "打印参数解析失败", "请求 {payload}");
        assert_eq!(frame["data"], Value::Null, "请求 {payload}");
    }
    assert!(
        fixture.executor.requests().is_empty(),
        "参数无效不应进入执行端口"
    );

    close(&mut socket).await;
    handle.shutdown().await;
}

#[tokio::test]
async fn should_pass_through_business_error_on_ws() {
    let (handle, _fixture) = start_print_server(
        Err(PrintError::business(4001, "参数 prtToolType 不能为空")),
        Vec::new(),
    )
    .await;
    let mut socket = connect_ws(handle.addr, "/ws/print").await;
    send_text(
        &mut socket,
        r#"{"action":"execute","data":{"printServiceName":"PrinterA"}}"#,
    )
    .await;

    let frame = next_json(&mut socket).await;
    assert_eq!(
        frame,
        serde_json::json!({
            "success": false,
            "code": 4001,
            "message": "参数 prtToolType 不能为空",
            "data": null
        })
    );

    close(&mut socket).await;
    handle.shutdown().await;
}

#[tokio::test]
async fn should_map_system_error_to_5000_on_ws_without_leaking_detail() {
    let (handle, _fixture) =
        start_print_server(Err(PrintError::system("secret detail")), Vec::new()).await;
    let mut socket = connect_ws(handle.addr, "/ws/print").await;
    send_text(
        &mut socket,
        r#"{"action":"execute","data":{"prtToolType":4}}"#,
    )
    .await;

    let frame = next_json(&mut socket).await;
    assert_eq!(frame["success"], false);
    assert_eq!(frame["code"], 5000);
    assert_eq!(frame["message"], "打印服务异常");
    assert_eq!(frame["data"], Value::Null);
    assert!(!frame.to_string().contains("secret detail"));

    close(&mut socket).await;
    handle.shutdown().await;
}

#[tokio::test]
async fn should_not_mark_printed_when_ws_print_fails_with_business_error() {
    let (handle, fixture) = start_print_server(
        Err(PrintError::business(
            2461,
            "打印工具类型[99]未找到对应的打印提供者",
        )),
        Vec::new(),
    )
    .await;
    let mut socket = connect_ws(handle.addr, "/ws/print").await;
    send_text(
        &mut socket,
        r#"{"action":"execute","data":{"prtToolType":99,"ocrNo":"OCR-WS-FAIL"}}"#,
    )
    .await;

    let frame = next_json(&mut socket).await;
    assert_eq!(frame["success"], false);
    assert_eq!(frame["code"], 2461);
    assert_eq!(frame["message"], "打印工具类型[99]未找到对应的打印提供者");
    assert_eq!(frame["data"], Value::Null);
    assert_eq!(fixture.executor.requests().len(), 1);
    assert!(
        fixture.marker.calls().is_empty(),
        "业务失败不应回写打印时间"
    );

    close(&mut socket).await;
    handle.shutdown().await;
}

#[tokio::test]
async fn should_return_printer_names_on_ws() {
    let (handle, _fixture) = start_print_server(
        Ok("打印成功".to_owned()),
        vec!["PrinterA".to_owned(), "PrinterB".to_owned()],
    )
    .await;
    let mut socket = connect_ws(handle.addr, "/ws/print").await;
    send_text(&mut socket, r#"{"action":"printers"}"#).await;

    let frame = next_json(&mut socket).await;
    assert_eq!(frame["success"], true);
    assert_eq!(frame["data"], serde_json::json!(["PrinterA", "PrinterB"]));

    close(&mut socket).await;
    handle.shutdown().await;
}

#[tokio::test]
async fn should_return_task_status_and_missing_structure_on_ws() {
    let (handle, fixture) = start_print_server(Ok("打印成功".to_owned()), Vec::new()).await;
    let task_id = fixture.tasks.manager.submit();
    fixture
        .tasks
        .manager
        .update(&task_id, PrintTaskStatus::Success, Some("打印成功"));
    let mut socket = connect_ws(handle.addr, "/ws/print").await;

    send_text(
        &mut socket,
        &format!(r#"{{"action":"task-status","taskId":"{task_id}"}}"#),
    )
    .await;
    let frame = next_json(&mut socket).await;
    assert_eq!(frame["success"], true);
    assert_eq!(frame["data"]["taskId"], task_id);
    assert_eq!(frame["data"]["status"], "SUCCESS");
    assert_eq!(frame["data"]["resultMsg"], "打印成功");

    for payload in [
        r#"{"action":"task-status","taskId":"not-exists"}"#.to_owned(),
        // 非字符串 taskId 按缺失处理（源 asText 会字符串化数字，差异见 parity）。
        r#"{"action":"task-status","taskId":123}"#.to_owned(),
    ] {
        send_text(&mut socket, &payload).await;
        let frame = next_json(&mut socket).await;
        assert_eq!(frame["success"], true, "请求 {payload}");
        assert_eq!(
            frame["data"],
            serde_json::json!({
                "taskId": null,
                "status": "FAIL",
                "resultMsg": "任务不存在",
                "createTime": 0,
                "finishTime": 0
            }),
            "请求 {payload}"
        );
    }

    close(&mut socket).await;
    handle.shutdown().await;
}

#[tokio::test]
async fn should_ignore_non_json_missing_action_and_unknown_action() {
    let (handle, _fixture) = start_print_server(Ok("打印成功".to_owned()), Vec::new()).await;
    let mut socket = connect_ws(handle.addr, "/ws/print").await;

    for payload in [
        "not json",
        r#"{"foo":1}"#,
        r#"{"action":123}"#,
        r#"{"action":"unknown"}"#,
        "[]",
    ] {
        send_text(&mut socket, payload).await;
    }
    // 打印端点无连接即推；被忽略消息若误回帧会先于 connect-test 响应到达。
    send_text(&mut socket, r#"{"action":"connect-test"}"#).await;
    let frame = next_json(&mut socket).await;
    assert_eq!(frame["success"], true);
    assert_eq!(frame["data"]["currentTime"], FIXED_NOW);

    close(&mut socket).await;
    handle.shutdown().await;
}

#[tokio::test]
async fn should_broadcast_task_updates_without_history_and_survive_closed_connection() {
    let (handle, fixture) = start_print_server(Ok("打印成功".to_owned()), Vec::new()).await;
    let mut first = connect_ws(handle.addr, "/ws/print").await;
    let mut second = connect_ws(handle.addr, "/ws/print").await;
    // 两连接均先完成握手，确保服务端已订阅广播通道（否则立即更新可能漏收）。
    handshake(&mut first).await;
    handshake(&mut second).await;

    let task_id = fixture.tasks.manager.submit();
    fixture
        .tasks
        .manager
        .update(&task_id, PrintTaskStatus::Success, Some("打印成功"));

    for socket in [&mut first, &mut second] {
        let frame = next_json(socket).await;
        assert_eq!(frame["success"], true);
        assert_eq!(frame["code"], 0);
        assert_eq!(frame.as_object().expect("响应应为对象").len(), 4);
        let data = frame["data"].as_object().expect("data 应为对象");
        assert_eq!(data.len(), 5, "任务结果应输出五个字段（含 null）");
        for key in ["taskId", "status", "resultMsg", "createTime", "finishTime"] {
            assert!(data.contains_key(key), "缺少字段 {key}");
        }
        assert_eq!(frame["data"]["taskId"], task_id);
        assert_eq!(frame["data"]["status"], "SUCCESS");
        assert_eq!(frame["data"]["resultMsg"], "打印成功");
    }

    // 连接不推送历史：新连接先收到自身 connect-test 响应。
    let mut third = connect_ws(handle.addr, "/ws/print").await;
    handshake(&mut third).await;

    // 关闭一个连接后再次更新，其余在线连接仍收到广播。
    close(&mut first).await;
    fixture
        .tasks
        .manager
        .update(&task_id, PrintTaskStatus::Running, None);
    let frame = next_json(&mut second).await;
    assert_eq!(frame["data"]["status"], "RUNNING");
    assert_eq!(frame["data"]["resultMsg"], Value::Null);

    close(&mut third).await;
    close(&mut second).await;
    handle.shutdown().await;
}
