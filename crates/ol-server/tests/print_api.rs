//! 打印 REST 契约测试。
//!
//! 用假执行/任务/回写端口装配 `PrintApiState`，HTTP 走 `tower::ServiceExt::oneshot`，
//! 覆盖连接测试、执行打印的同步/异步/回调分支与双轨错误映射、打印机列表、任务状态、
//! 请求体边界（空 body/非 JSON/JSON `null`）以及 OCR 与打印合并路由的共存。
//! 设计意图：不启动真实监听、不接触数据库与打印机，直接以端口替身固化 `ApiResult`
//! 四字段契约与 HTTP 状态码；当前时间由注入的固定字符串提供，REST 与 WebSocket 共用。

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use ol_core::error::AppError;
use ol_core::model::ocr::{OcrLog, OcrResult};
use ol_core::service::ocr_image::LoadedImage;
use ol_print::engine::{
    MAX_REQUEST_BODY_BYTES, PrintError, PrintRequest, PrintTaskManager, PrintTaskResult,
    PrintTaskStatus,
};
use ol_server::print::routes;
use ol_server::state::{
    OcrApiState, OcrImagePort, OcrLogPort, OcrRecognizer, PrintApiState, PrintExecutor,
    PrintTaskPort, PrintedMarker, new_channel, router_with_print,
};
use serde_json::Value;
use tokio::sync::broadcast;
use tower::ServiceExt;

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
    fn with_printers(outcome: Result<String, PrintError>, printers: Vec<String>) -> Arc<Self> {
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

/// 构造无打印机的测试夹具。
///
/// 形参 `outcome`：执行端口每次返回的结果。
fn fixture(outcome: Result<String, PrintError>) -> Fixture {
    fixture_with_printers(outcome, Vec::new())
}

/// 构造指定打印机列表的测试夹具。
///
/// 形参 `outcome`：执行端口每次返回的结果；
/// 形参 `printers`：打印机名称列表。
fn fixture_with_printers(outcome: Result<String, PrintError>, printers: Vec<String>) -> Fixture {
    let executor = FakeExecutor::with_printers(outcome, printers);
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

/// 以打印状态装配仅含打印路由的应用。
///
/// 形参 `fixture`：打印测试夹具。
fn app(fixture: &Fixture) -> Router {
    routes().with_state(Arc::clone(&fixture.state))
}

/// 发送请求并读取完整响应体。
///
/// 形参 `app`：路由；
/// 形参 `request`：HTTP 请求。
async fn send(app: &Router, request: Request<Body>) -> (StatusCode, Vec<u8>) {
    let response = app.clone().oneshot(request).await.expect("请求应成功");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("响应体应可读")
        .to_bytes()
        .to_vec();
    (status, bytes)
}

/// 构造执行打印请求（JSON 内容类型）。
///
/// 形参 `body`：原始请求体文本。
fn post_execute(body: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/api/print/execute")
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .expect("构造执行打印请求")
}

/// 构造 GET 请求。
///
/// 形参 `uri`：请求路径。
fn get(uri: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("构造 GET 请求")
}

/// 解析响应体为 JSON。
///
/// 形参 `bytes`：响应体字节。
fn parse_json(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).expect("响应应为 JSON")
}

#[tokio::test]
async fn should_return_connect_test_payload_with_injected_time() {
    let fixture = fixture(Ok("打印成功".to_owned()));
    let (status, bytes) = send(&app(&fixture), get("/api/print/connect-test")).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        parse_json(&bytes),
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
}

#[tokio::test]
async fn should_execute_and_mark_printed_once_in_sync_mode() {
    let fixture = fixture(Ok("打印成功".to_owned()));
    let (status, bytes) = send(
        &app(&fixture),
        post_execute(r#"{"prtToolType":4,"ocrNo":"OCR-REST-1"}"#),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        parse_json(&bytes),
        serde_json::json!({
            "success": true,
            "code": 0,
            "message": "成功",
            "data": "打印成功"
        })
    );
    let requests = fixture.executor.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].prt_tool_type, Some(4));
    assert_eq!(requests[0].ocr_no.as_deref(), Some("OCR-REST-1"));
    assert_eq!(fixture.marker.calls(), vec!["OCR-REST-1".to_owned()]);
}

#[tokio::test]
async fn should_skip_mark_printed_in_async_and_callback_modes() {
    let fixture = fixture(Ok("task-123".to_owned()));
    for body in [
        r#"{"prtToolType":4,"ocrNo":"OCR-ASYNC","printMode":"async"}"#,
        r#"{"prtToolType":4,"ocrNo":"OCR-CALLBACK","callbackUrl":"http://127.0.0.1/cb"}"#,
    ] {
        let (status, bytes) = send(&app(&fixture), post_execute(body)).await;
        assert_eq!(status, StatusCode::OK);
        let value = parse_json(&bytes);
        assert_eq!(value["success"], true);
        assert_eq!(value["data"], "task-123");
    }
    assert_eq!(fixture.executor.requests().len(), 2);
    assert!(fixture.marker.calls().is_empty(), "异步/回调模式不应回写");
}

#[tokio::test]
async fn should_skip_mark_printed_when_ocr_no_missing_or_empty() {
    let fixture = fixture(Ok("打印成功".to_owned()));
    for body in [r#"{"prtToolType":4}"#, r#"{"prtToolType":4,"ocrNo":""}"#] {
        let (status, bytes) = send(&app(&fixture), post_execute(body)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(parse_json(&bytes)["success"], true);
    }
    assert_eq!(fixture.executor.requests().len(), 2);
    assert!(fixture.marker.calls().is_empty(), "缺失或空识别号不应回写");
}

#[tokio::test]
async fn should_pass_through_business_error_with_http_200() {
    let fixture = fixture(Err(PrintError::business(
        2461,
        "打印工具类型[99]未找到对应的打印提供者",
    )));
    let (status, bytes) = send(&app(&fixture), post_execute(r#"{"prtToolType":99}"#)).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        parse_json(&bytes),
        serde_json::json!({
            "success": false,
            "code": 2461,
            "message": "打印工具类型[99]未找到对应的打印提供者",
            "data": null
        })
    );
    assert!(
        fixture.marker.calls().is_empty(),
        "业务失败不应回写打印时间"
    );
}

#[tokio::test]
async fn should_map_system_error_to_http_500_without_leaking_detail() {
    let fixture = fixture(Err(PrintError::system("secret detail")));
    let (status, bytes) = send(&app(&fixture), post_execute(r#"{"prtToolType":4}"#)).await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let value = parse_json(&bytes);
    assert_eq!(value["success"], false);
    assert_eq!(value["code"], 50000);
    assert_eq!(value["message"], "服务器内部错误");
    assert_eq!(value["data"], Value::Null);
    assert!(!String::from_utf8_lossy(&bytes).contains("secret detail"));
}

#[tokio::test]
async fn should_reject_empty_malformed_and_non_object_bodies_with_400() {
    let fixture = fixture(Ok("打印成功".to_owned()));
    for body in ["", "{", "[]", r#"{"prtToolType":"x"}"#] {
        let (status, bytes) = send(&app(&fixture), post_execute(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "请求体 {body:?}");
        assert_eq!(
            parse_json(&bytes),
            serde_json::json!({
                "success": false,
                "code": 40002,
                "message": "请求体无效",
                "data": null
            }),
            "请求体 {body:?}"
        );
    }
    assert!(
        fixture.executor.requests().is_empty(),
        "不可读请求体不应进入执行端口"
    );
}

#[tokio::test]
async fn should_reject_json_null_body_with_400() {
    let fixture = fixture(Ok("打印成功".to_owned()));
    // 源 Spring 7.1 对 required 的 @RequestBody 读到 JSON null 时抛
    // HttpMessageNotReadableException（Required request body is missing），映射 400/40002；
    // 控制器内 Objects.requireNonNull 仅在直接调用方法时可达，HTTP 路径到不了。
    let (status, bytes) = send(&app(&fixture), post_execute("null")).await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        parse_json(&bytes),
        serde_json::json!({
            "success": false,
            "code": 40002,
            "message": "请求体无效",
            "data": null
        })
    );
    assert!(fixture.executor.requests().is_empty());
}

#[tokio::test]
async fn should_reject_body_over_sixty_four_mib_with_413() {
    let fixture = fixture(Ok("打印成功".to_owned()));
    // 请求体上限 64 MiB：超过 1 字节即由提取层拒绝，不进入执行端口。
    let oversized = " ".repeat(MAX_REQUEST_BODY_BYTES + 1);
    let (status, bytes) = send(&app(&fixture), post_execute(&oversized)).await;

    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        parse_json(&bytes),
        serde_json::json!({
            "success": false,
            "code": 40002,
            "message": "请求体无效",
            "data": null
        })
    );
    assert!(
        fixture.executor.requests().is_empty(),
        "超限请求体不应进入执行端口"
    );
}

#[tokio::test]
async fn should_accept_empty_object_and_pass_through_missing_tool_type_4001() {
    // `{}` 是合法空请求：REST 层不按请求体无效拒绝，交由打印调度器返回 4001。
    let fixture = fixture(Err(PrintError::business(4001, "参数 prtToolType 不能为空")));
    let (status, bytes) = send(&app(&fixture), post_execute("{}")).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        parse_json(&bytes),
        serde_json::json!({
            "success": false,
            "code": 4001,
            "message": "参数 prtToolType 不能为空",
            "data": null
        })
    );
    let requests = fixture.executor.requests();
    assert_eq!(requests.len(), 1, "空对象应进入执行端口");
    assert_eq!(requests[0].prt_tool_type, None);
    assert!(
        fixture.marker.calls().is_empty(),
        "业务失败不应回写打印时间"
    );
}

#[tokio::test]
async fn should_return_printer_names() {
    let fixture = fixture_with_printers(
        Ok("打印成功".to_owned()),
        vec!["PrinterA".to_owned(), "PrinterB".to_owned()],
    );
    let (status, bytes) = send(&app(&fixture), get("/api/print/printers")).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        parse_json(&bytes),
        serde_json::json!({
            "success": true,
            "code": 0,
            "message": "成功",
            "data": ["PrinterA", "PrinterB"]
        })
    );
}

#[tokio::test]
async fn should_return_task_status_from_port() {
    let fixture = fixture(Ok("打印成功".to_owned()));
    let task_id = fixture.tasks.manager.submit();
    fixture
        .tasks
        .manager
        .update(&task_id, PrintTaskStatus::Running, None);

    let (status, bytes) = send(
        &app(&fixture),
        get(&format!("/api/print/tasks/{task_id}/status")),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    let value = parse_json(&bytes);
    assert_eq!(value["success"], true);
    assert_eq!(value["data"]["taskId"], task_id);
    assert_eq!(value["data"]["status"], "RUNNING");
    assert_eq!(value["data"]["resultMsg"], Value::Null);
    assert!(value["data"]["createTime"].as_i64().unwrap() > 0);
    assert!(value["data"]["finishTime"].as_i64().unwrap() > 0);
}

#[tokio::test]
async fn should_return_missing_task_status_structure() {
    let fixture = fixture(Ok("打印成功".to_owned()));
    let (status, bytes) = send(&app(&fixture), get("/api/print/tasks/not-exists/status")).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        parse_json(&bytes),
        serde_json::json!({
            "success": true,
            "code": 0,
            "message": "成功",
            "data": {
                "taskId": null,
                "status": "FAIL",
                "resultMsg": "任务不存在",
                "createTime": 0,
                "finishTime": 0
            }
        })
    );
}

/// 恒不执行的假识别器：仅用于装配 OCR 状态验证合并路由。
struct NoopRecognizer;

impl OcrRecognizer for NoopRecognizer {
    /// 返回内部错误（合并路由测试不触发识别）。
    ///
    /// 形参 `_image_path`：待识别图片路径（桩不使用）。
    fn recognize<'a>(
        &'a self,
        _image_path: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<OcrResult, AppError>> + Send + 'a>> {
        Box::pin(async { Err(AppError::internal("合并路由测试不应触发识别")) })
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

    /// 返回内部错误（合并路由测试不取图）。
    ///
    /// 形参 `_ocr_no`：识别号（桩不使用）。
    fn load_by_ocr_no(&self, _ocr_no: Option<&str>) -> Result<LoadedImage, AppError> {
        Err(AppError::internal("合并路由测试不应取图"))
    }
}

#[tokio::test]
async fn should_serve_ocr_and_print_rest_on_merged_router() {
    let fixture = fixture(Ok("打印成功".to_owned()));
    let (events, _sink) = new_channel();
    let ocr = Arc::new(OcrApiState::new(
        Arc::new(NoopRecognizer),
        Arc::new(NoopLogs),
        Arc::new(NoopImages),
        events,
    ));
    let merged = router_with_print(ocr, Arc::clone(&fixture.state));

    let (status, bytes) = send(&merged, get("/api/ocr/latest")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(parse_json(&bytes)["success"], true);
    assert_eq!(parse_json(&bytes)["data"], Value::Null);

    let (status, bytes) = send(&merged, get("/api/print/connect-test")).await;
    assert_eq!(status, StatusCode::OK);
    let value = parse_json(&bytes);
    assert_eq!(value["success"], true);
    assert_eq!(value["data"]["currentTime"], FIXED_NOW);
}
