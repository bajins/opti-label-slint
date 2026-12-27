//! 发现 REST 契约测试。
//!
//! 以假发现服务装配 `DiscoveryApiState`，HTTP 经 `tower::ServiceExt::oneshot`，覆盖
//! `peers`/`self`/`heartbeat`/`status` 四端点：任意 HTTP 方法（源 `@RequestMapping`
//! 未限定方法）、`ApiResult` 四字段、`PeerInfo` camelCase 与 `lastSeen` epoch 毫秒、
//! 无自身信息时 `data=null`，以及「未装配发现状态时路由不存在（404）」的源 Bean 条件
//! 语义与 OCR/打印/发现合并路由的共存。
//! 设计意图：不启动真实监听、不接触数据库与打印机，端口全部以内存假实现注入。

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use ol_core::error::AppError;
use ol_core::model::ocr::{OcrLog, OcrResult};
use ol_core::service::ocr_image::LoadedImage;
use ol_print::discovery::model::{DiscoveryEvent, DiscoveryStatusResult, PeerInfo};
use ol_print::discovery::service::DiscoveryService;
use ol_print::engine::{PrintError, PrintRequest, PrintTaskManager, PrintTaskResult};
use ol_server::discovery::routes as discovery_routes;
use ol_server::state::{
    DiscoveryApiState, OcrApiState, OcrImagePort, OcrLogPort, OcrRecognizer, PrintApiState,
    PrintExecutor, PrintTaskPort, PrintedMarker, new_channel, router_with_print,
    router_with_print_and_discovery,
};
use serde_json::Value;
use tokio::sync::broadcast;
use tower::ServiceExt;

/// 固定在测试中的打印服务当前时间文本（合并路由共存测试使用）。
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
    /// 事件发送端（保持通道存活，供 `subscribe` 返回接收端）。
    events: broadcast::Sender<DiscoveryEvent>,
}

impl FakeDiscovery {
    /// 构造假发现服务。
    ///
    /// 形参 `peers`：在线对端列表；
    /// 形参 `self_info`：自身信息；
    /// 形参 `status`：状态响应。
    fn new(
        peers: Vec<PeerInfo>,
        self_info: Option<PeerInfo>,
        status: DiscoveryStatusResult,
    ) -> Arc<Self> {
        let (events, _receiver) = broadcast::channel(8);
        Arc::new(Self {
            peers: Mutex::new(peers),
            self_info,
            status,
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
fn full_peer() -> PeerInfo {
    PeerInfo::new(
        "client-1",
        "node-1",
        "192.168.1.10",
        9000,
        vec!["HP-LaserJet".to_owned(), "Canon-Pixma".to_owned()],
        1_700_000_000_000,
        std::collections::BTreeMap::from([("zone".to_owned(), "A".to_owned())]),
    )
}

/// 构造状态响应。
fn status() -> DiscoveryStatusResult {
    DiscoveryStatusResult {
        enabled: true,
        peer_count: 2,
        active_providers: vec!["udp-multicast".to_owned(), "mdns".to_owned()],
    }
}

/// 构造发现 REST 状态与服务句柄。
///
/// 形参 `peers`：返回的对端列表；
/// 形参 `self_info`：返回的自身信息。
fn discovery_state(
    peers: Vec<PeerInfo>,
    self_info: Option<PeerInfo>,
) -> (Arc<DiscoveryApiState>, Arc<FakeDiscovery>) {
    let service = FakeDiscovery::new(peers, self_info, status());
    let state = Arc::new(DiscoveryApiState::new(service.clone()));
    (state, service)
}

/// 发送一次请求并解析统一响应体。
///
/// 形参 `router`：待测路由；
/// 形参 `method`：HTTP 方法；
/// 形参 `uri`：请求路径。
async fn call(router: Router, method: &str, uri: &str) -> (StatusCode, Value) {
    let response = router
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .body(Body::empty())
                .expect("构造请求"),
        )
        .await
        .expect("路由应响应");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("读取响应体")
        .to_bytes();
    let value = serde_json::from_slice(&bytes).expect("响应体应为 JSON");
    (status, value)
}

/// peers 端点：任意方法均可访问，`PeerInfo` 字段与 `lastSeen` 毫秒对齐源。
#[tokio::test]
async fn should_return_peers_for_any_http_method() {
    let (state, _service) = discovery_state(vec![full_peer()], Some(full_peer()));
    for method in ["GET", "POST", "PUT", "DELETE"] {
        let (status_code, body) = call(
            discovery_routes().with_state(Arc::clone(&state)),
            method,
            "/api/discovery/peers",
        )
        .await;
        assert_eq!(status_code, StatusCode::OK, "方法 {method}");
        assert_eq!(body["success"], true);
        assert_eq!(body["code"], 0);
        assert_eq!(body["message"], "成功");
        let peers = body["data"].as_array().expect("data 应为数组");
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0]["clientId"], "client-1");
        assert_eq!(peers[0]["clientName"], "node-1");
        assert_eq!(peers[0]["ip"], "192.168.1.10");
        assert_eq!(peers[0]["port"], 9000);
        assert_eq!(peers[0]["printers"][0], "HP-LaserJet");
        assert_eq!(peers[0]["lastSeen"], 1_700_000_000_000_i64);
        assert_eq!(peers[0]["metadata"]["zone"], "A");
    }
}

/// self 端点：有自身信息返回对象，无自身信息 data 为 null。
#[tokio::test]
async fn should_return_self_info_or_null() {
    let (state, _service) = discovery_state(Vec::new(), Some(full_peer()));
    let (status_code, body) = call(
        discovery_routes().with_state(Arc::clone(&state)),
        "GET",
        "/api/discovery/self",
    )
    .await;
    assert_eq!(status_code, StatusCode::OK);
    assert_eq!(body["success"], true);
    assert_eq!(body["data"]["clientId"], "client-1");

    let (state, _service) = discovery_state(Vec::new(), None);
    let (status_code, body) = call(
        discovery_routes().with_state(state),
        "POST",
        "/api/discovery/self",
    )
    .await;
    assert_eq!(status_code, StatusCode::OK);
    assert_eq!(body["success"], true);
    assert!(body["data"].is_null(), "无自身信息时 data 应为 null");
}

/// heartbeat 端点：触发服务心跳并返回源固定文案。
#[tokio::test]
async fn should_trigger_heartbeat_and_return_source_text() {
    let (state, service) = discovery_state(Vec::new(), None);
    let (status_code, body) = call(
        discovery_routes().with_state(state),
        "GET",
        "/api/discovery/heartbeat",
    )
    .await;
    assert_eq!(status_code, StatusCode::OK);
    assert_eq!(body["success"], true);
    assert_eq!(body["data"], "heartbeat triggered");
    assert_eq!(service.heartbeats(), 1);
}

/// status 端点：返回 `enabled`/`peerCount`/`activeProviders` 三字段。
#[tokio::test]
async fn should_report_status_fields() {
    let (state, _service) = discovery_state(vec![full_peer()], None);
    let (status_code, body) = call(
        discovery_routes().with_state(state),
        "GET",
        "/api/discovery/status",
    )
    .await;
    assert_eq!(status_code, StatusCode::OK);
    assert_eq!(body["success"], true);
    assert_eq!(body["data"]["enabled"], true);
    assert_eq!(body["data"]["peerCount"], 2);
    assert_eq!(
        body["data"]["activeProviders"],
        serde_json::json!(["udp-multicast", "mdns"])
    );
}

/// 合并路由：发现路由仅在显式装配时注册；OCR/打印路由保持可用。
#[tokio::test]
async fn should_register_discovery_routes_only_when_configured() {
    let (discovery, _service) = discovery_state(vec![full_peer()], None);
    let merged = router_with_print_and_discovery(ocr_state(), print_state(), discovery);
    let (status_code, body) = call(merged.clone(), "GET", "/api/discovery/peers").await;
    assert_eq!(status_code, StatusCode::OK);
    assert_eq!(body["success"], true);
    // 既有 OCR/打印路由不受影响。
    let (status_code, body) = call(merged, "GET", "/api/print/connect-test").await;
    assert_eq!(status_code, StatusCode::OK);
    assert_eq!(body["data"]["msg"], "connect succeed");

    // 未装配发现状态（旧合并入口）时发现路由不存在：源 `@ConditionalOnProperty` 下
    // Bean 缺失等价于 Spring 默认 404。
    let without_discovery = router_with_print(ocr_state(), print_state());
    let response = without_discovery
        .oneshot(
            Request::builder()
                .uri("/api/discovery/peers")
                .body(Body::empty())
                .expect("构造请求"),
        )
        .await
        .expect("路由应响应");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

/// 恒不执行的假识别器：仅用于装配 OCR 状态验证合并路由。
struct NoopRecognizer;

impl OcrRecognizer for NoopRecognizer {
    /// 返回内部错误（本测试不触发识别）。
    ///
    /// 形参 `_image_path`：待识别图片路径（桩不使用）。
    fn recognize<'a>(
        &'a self,
        _image_path: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<OcrResult, AppError>> + Send + 'a>> {
        Box::pin(async { Err(AppError::internal("发现 REST 测试不应触发识别")) })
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
        Err(AppError::internal("发现 REST 测试不应取图"))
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
