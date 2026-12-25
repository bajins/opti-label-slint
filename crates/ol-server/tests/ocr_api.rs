//! OCR REST 与 WebSocket 契约测试。
//!
//! 用假识别器/日志/图片端口装配状态，HTTP 走 `tower::ServiceExt::oneshot`，
//! WebSocket 走真实 `start(0, state)` 监听与 `tokio-tungstenite` 客户端，
//! 覆盖契约字段、错误映射、帧类型与静默忽略行为。

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use futures_util::{SinkExt, StreamExt};
use http_body_util::BodyExt;
use ol_core::error::{AppError, BusinessCode};
use ol_core::model::ocr::{FieldExtraction, LogStatus, OcrLog, OcrResult};
use ol_core::service::ocr_image::LoadedImage;
use ol_ocr::events::OcrDoneEvent;
use ol_server::state::{
    OcrApiState, OcrImagePort, OcrLogPort, OcrRecognizer, new_channel, router, start,
};
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::sync::broadcast;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use tower::ServiceExt;

/// 假识别器：记录收到的图片路径并恒定返回预置结果。
struct FakeRecognizer {
    /// 每次识别返回的结果。
    result: OcrResult,
    /// 收到的图片路径（按调用顺序）。
    paths: Mutex<Vec<Option<String>>>,
}

impl FakeRecognizer {
    /// 构造返回固定结果的假识别器。
    ///
    /// 形参 `result`：每次识别返回的结果。
    fn new(result: OcrResult) -> Arc<Self> {
        Arc::new(Self {
            result,
            paths: Mutex::new(Vec::new()),
        })
    }

    /// 返回已记录的识别入参路径。
    fn paths(&self) -> Vec<Option<String>> {
        self.paths.lock().expect("识别路径锁").clone()
    }
}

impl OcrRecognizer for FakeRecognizer {
    /// 记录路径后立即返回预置结果。
    ///
    /// 形参 `image_path`：待识别图片路径。
    fn recognize<'a>(
        &'a self,
        image_path: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<OcrResult, AppError>> + Send + 'a>> {
        self.paths.lock().expect("识别路径锁").push(image_path);
        let result = self.result.clone();
        Box::pin(async move { Ok(result) })
    }
}

/// 恒定失败的假识别器：模拟模板/数据库异常逃逸到服务层。
struct FailingRecognizer;

impl OcrRecognizer for FailingRecognizer {
    /// 立即返回内部错误（含敏感细节，验证响应不泄露）。
    ///
    /// 形参 `_image_path`：待识别图片路径（桩不使用）。
    fn recognize<'a>(
        &'a self,
        _image_path: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<OcrResult, AppError>> + Send + 'a>> {
        Box::pin(async { Err(AppError::internal("secret detail")) })
    }
}

/// 假识别日志端口：内存查询，可注入内部故障。
#[derive(Default)]
struct FakeLogs {
    /// 最新日志。
    latest: Mutex<Option<OcrLog>>,
    /// 按识别号索引的日志。
    by_no: Mutex<HashMap<String, OcrLog>>,
    /// 为真时所有查询返回内部错误。
    fail: bool,
}

impl FakeLogs {
    /// 构造所有查询均失败的日志端口。
    fn failing() -> Self {
        Self {
            fail: true,
            ..Self::default()
        }
    }

    /// 设置最新日志。
    ///
    /// 形参 `log`：作为最新记录的日志。
    fn set_latest(&self, log: OcrLog) {
        *self.latest.lock().expect("最新日志锁") = Some(log);
    }

    /// 按识别号登记日志。
    ///
    /// 形参 `log`：待登记的日志（识别号缺失时以空串为键）。
    fn insert(&self, log: OcrLog) {
        let key = log.ocr_no.clone().unwrap_or_default();
        self.by_no.lock().expect("按号日志锁").insert(key, log);
    }
}

impl OcrLogPort for FakeLogs {
    /// 返回最新日志或注入的内部故障。
    fn find_latest(&self) -> Result<Option<OcrLog>, AppError> {
        if self.fail {
            return Err(AppError::internal("数据库连接失败: secret detail"));
        }
        Ok(self.latest.lock().expect("最新日志锁").clone())
    }

    /// 按识别号返回日志或注入的内部故障。
    ///
    /// 形参 `ocr_no`：识别号。
    fn find_by_ocr_no(&self, ocr_no: &str) -> Result<Option<OcrLog>, AppError> {
        if self.fail {
            return Err(AppError::internal("数据库连接失败: secret detail"));
        }
        Ok(self.by_no.lock().expect("按号日志锁").get(ocr_no).cloned())
    }
}

/// 假图片端口：记录归档入参，按识别号返回内存图片。
#[derive(Default)]
struct FakeImages {
    /// `archive_if_enabled` 的返回值。
    archive_result: Option<String>,
    /// 归档调用收到的入参。
    archived_inputs: Mutex<Vec<Option<String>>>,
    /// 按识别号索引的图片。
    loaded: Mutex<HashMap<String, LoadedImage>>,
    /// 为真时加载返回内部错误。
    fail: bool,
}

impl FakeImages {
    /// 构造归档返回指定路径的假图片端口。
    ///
    /// 形参 `path`：归档后返回的路径。
    fn with_archive(path: &str) -> Self {
        Self {
            archive_result: Some(path.to_owned()),
            ..Self::default()
        }
    }

    /// 登记一张可加载的图片。
    ///
    /// 形参 `image`：按识别号索引的图片。
    fn insert_image(&self, image: LoadedImage) {
        self.loaded
            .lock()
            .expect("图片锁")
            .insert(image.ocr_no.clone(), image);
    }

    /// 返回归档调用收到的入参序列。
    fn archived_inputs(&self) -> Vec<Option<String>> {
        self.archived_inputs.lock().expect("归档入参锁").clone()
    }
}

impl OcrImagePort for FakeImages {
    /// 记录入参并返回预置的归档路径。
    ///
    /// 形参 `image_path`：待归档图片路径。
    fn archive_if_enabled(&self, image_path: Option<&str>) -> Option<String> {
        self.archived_inputs
            .lock()
            .expect("归档入参锁")
            .push(image_path.map(str::to_owned));
        self.archive_result.clone()
    }

    /// 按识别号返回内存图片；未登记返回 `NotFound`。
    ///
    /// 形参 `ocr_no`：识别号，可为 `None`。
    fn load_by_ocr_no(&self, ocr_no: Option<&str>) -> Result<LoadedImage, AppError> {
        if self.fail {
            return Err(AppError::internal("图片读取失败: secret detail"));
        }
        let Some(ocr_no) = ocr_no else {
            return Err(AppError::business(
                BusinessCode::BadRequest,
                "识别号不能为空",
            ));
        };
        self.loaded
            .lock()
            .expect("图片锁")
            .get(ocr_no)
            .cloned()
            .ok_or_else(|| {
                AppError::business(BusinessCode::NotFound, format!("识别号不存在: {ocr_no}"))
            })
    }
}

/// 装配测试状态并返回事件发送端。
///
/// 形参 `recognizer`：识别端口；
/// 形参 `logs`：日志端口；
/// 形参 `images`：图片端口。
fn build_state(
    recognizer: Arc<dyn OcrRecognizer>,
    logs: Arc<dyn OcrLogPort>,
    images: Arc<dyn OcrImagePort>,
) -> (Arc<OcrApiState>, broadcast::Sender<OcrDoneEvent>) {
    let (sender, _sink) = new_channel();
    let state = Arc::new(OcrApiState::new(recognizer, logs, images, sender.clone()));
    (state, sender)
}

/// 构造成功识别结果。
///
/// 形参 `ocr_no`：识别号。
fn success_result(ocr_no: &str) -> OcrResult {
    OcrResult {
        ocr_no: ocr_no.to_owned(),
        image_path: Some("C:/archive/a.png".to_owned()),
        ocr_text: Some("OCR TEXT".to_owned()),
        qrcode_result: None,
        template: None,
        score: 0.0,
        candidate_sups: Vec::new(),
        selected_sup: None,
        field_extractions: vec![FieldExtraction::new("mtrlCode", "M-1", None)],
        hit_rules: Vec::new(),
        mtrl_matches: Vec::new(),
        selected_qrcode: None,
        error_message: None,
    }
}

/// 构造历史识别日志。
///
/// 形参 `id`：日志主键；
/// 形参 `ocr_no`：识别号；
/// 形参 `status`：日志状态。
fn sample_log(id: i64, ocr_no: &str, status: LogStatus) -> OcrLog {
    OcrLog {
        id,
        ocr_no: Some(ocr_no.to_owned()),
        image_path: Some("C:/img/a.png".to_owned()),
        ocr_result: Some("OCR TEXT".to_owned()),
        qrcode_result: None,
        matched_data: Some(
            r#"{"sup":null,"fields":[{"targetField":"mtrlCode","ocrValue":"M-1","qrcodeValue":""}],"mtrlMatches":[],"selectedQrcode":null}"#
                .to_owned(),
        ),
        status,
        printed_at: None,
        remark: None,
        created_by: "system".to_owned(),
        created_at: "2026-12-21 10:00:00".to_owned(),
        updated_by: "system".to_owned(),
        updated_at: "2026-12-21 10:00:00".to_owned(),
    }
}

/// 发送请求并读取完整响应体。
///
/// 形参 `app`：路由；
/// 形参 `request`：HTTP 请求。
async fn send(app: &Router, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = app.clone().oneshot(request).await.expect("请求应成功");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("响应体应可读")
        .to_bytes()
        .to_vec();
    (status, headers, bytes)
}

/// 构造识别请求。
///
/// 形参 `body`：原始 JSON 文本。
fn post_recognize(body: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/api/ocr/recognize")
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .expect("构造识别请求")
}

/// 构造 GET 请求。
///
/// 形参 `uri`：请求路径（可含查询串）。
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

/// WebSocket 客户端类型别名。
type WsClient = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// 连接测试服务的 OCR WebSocket。
///
/// 形参 `addr`：服务实际监听地址（`0.0.0.0` 时改连回环地址）。
async fn connect_ws(addr: std::net::SocketAddr) -> WsClient {
    let addr = if addr.ip().is_unspecified() {
        std::net::SocketAddr::from(([127, 0, 0, 1], addr.port()))
    } else {
        addr
    };
    let url = format!("ws://{addr}/ws/ocr");
    let (socket, _) = tokio_tungstenite::connect_async(url)
        .await
        .expect("WebSocket 应连接成功");
    socket
}

/// 读取下一帧（超时即失败）。
///
/// 形参 `socket`：WebSocket 客户端。
async fn next_message(socket: &mut WsClient) -> Message {
    timeout(Duration::from_secs(5), socket.next())
        .await
        .expect("等待 WebSocket 帧超时")
        .expect("WebSocket 连接应保持")
        .expect("WebSocket 帧应有效")
}

/// 读取下一文本帧并解析 JSON。
///
/// 形参 `socket`：WebSocket 客户端。
async fn next_json(socket: &mut WsClient) -> Value {
    match next_message(socket).await {
        Message::Text(text) => serde_json::from_str(text.as_str()).expect("文本帧应为 JSON"),
        other => panic!("期望文本帧,实际: {other:?}"),
    }
}

#[tokio::test]
async fn should_archive_then_recognize_and_return_ocr_message() {
    let recognizer = FakeRecognizer::new(success_result("OCR-1"));
    let logs = Arc::new(FakeLogs::default());
    logs.insert(sample_log(9, "OCR-1", LogStatus::Success));
    let images = Arc::new(FakeImages::with_archive("C:/archive/a.png"));
    let (state, _events) = build_state(recognizer.clone(), logs, images.clone());

    let (status, _headers, bytes) = send(
        &router(state),
        post_recognize(r#"{"imagePath":"C:/tmp/a.png"}"#),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    let value = parse_json(&bytes);
    assert_eq!(value["success"], true);
    assert_eq!(value["code"], 0);
    assert_eq!(value["data"]["logId"], 9);
    assert_eq!(value["data"]["ocrNo"], "OCR-1");
    assert_eq!(value["data"]["status"], "SUCCESS");
    assert_eq!(
        value["data"]["fieldExtractions"][0]["targetField"],
        "mtrlCode"
    );
    assert_eq!(
        recognizer.paths(),
        vec![Some("C:/archive/a.png".to_owned())]
    );
    assert_eq!(
        images.archived_inputs(),
        vec![Some("C:/tmp/a.png".to_owned())]
    );
}

#[tokio::test]
async fn should_return_null_latest_when_no_logs() {
    let (state, _events) = build_state(
        FakeRecognizer::new(success_result("OCR-1")),
        Arc::new(FakeLogs::default()),
        Arc::new(FakeImages::default()),
    );

    let (status, _headers, bytes) = send(&router(state), get("/api/ocr/latest")).await;

    assert_eq!(status, StatusCode::OK);
    let value = parse_json(&bytes);
    assert_eq!(value["success"], true);
    assert_eq!(value["data"], Value::Null);
}

#[tokio::test]
async fn should_return_latest_log_message() {
    let logs = Arc::new(FakeLogs::default());
    logs.set_latest(sample_log(5, "OCR-LATEST", LogStatus::Success));
    let (state, _events) = build_state(
        FakeRecognizer::new(success_result("OCR-1")),
        logs,
        Arc::new(FakeImages::default()),
    );

    let (status, _headers, bytes) = send(&router(state), get("/api/ocr/latest")).await;

    assert_eq!(status, StatusCode::OK);
    let value = parse_json(&bytes);
    assert_eq!(value["success"], true);
    assert_eq!(value["data"]["logId"], 5);
    assert_eq!(value["data"]["ocrNo"], "OCR-LATEST");
    assert_eq!(value["data"]["matched"], true);
    assert_eq!(
        value["data"]["fieldExtractions"][0]["targetField"],
        "mtrlCode"
    );
}

#[tokio::test]
async fn should_serve_image_as_base64_payload() {
    let images = Arc::new(FakeImages::default());
    let bytes = vec![0x89, b'P', b'N', b'G'];
    images.insert_image(LoadedImage {
        ocr_no: "OCR-IMG".to_owned(),
        media_type: "image/png".to_owned(),
        bytes: bytes.clone(),
    });
    let (state, _events) = build_state(
        FakeRecognizer::new(success_result("OCR-1")),
        Arc::new(FakeLogs::default()),
        images,
    );

    let (status, _headers, body) = send(&router(state), get("/api/ocr/images/OCR-IMG")).await;

    assert_eq!(status, StatusCode::OK);
    let value = parse_json(&body);
    assert_eq!(value["success"], true);
    assert_eq!(value["data"]["ocrNo"], "OCR-IMG");
    assert_eq!(value["data"]["format"], "base64");
    assert_eq!(value["data"]["mediaType"], "image/png");
    assert_eq!(value["data"]["imageBase64"], STANDARD.encode(&bytes));
}

#[tokio::test]
async fn should_serve_image_as_binary_with_headers() {
    let images = Arc::new(FakeImages::default());
    let bytes = vec![0xFF, 0xD8, 0xFF, 0xE0];
    images.insert_image(LoadedImage {
        ocr_no: "OCR-JPG".to_owned(),
        media_type: "image/jpeg".to_owned(),
        bytes: bytes.clone(),
    });
    let (state, _events) = build_state(
        FakeRecognizer::new(success_result("OCR-1")),
        Arc::new(FakeLogs::default()),
        images,
    );

    let (status, headers, body) =
        send(&router(state), get("/api/ocr/images/OCR-JPG?type=blob")).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, bytes);
    assert_eq!(
        headers.get("content-type").expect("应带媒体类型"),
        "image/jpeg"
    );
    assert_eq!(
        headers.get("content-disposition").expect("应带下载文件名"),
        "inline; filename=\"OCR-JPG.jpg\""
    );
}

#[tokio::test]
async fn should_reject_unsupported_image_type() {
    let (state, _events) = build_state(
        FakeRecognizer::new(success_result("OCR-1")),
        Arc::new(FakeLogs::default()),
        Arc::new(FakeImages::default()),
    );

    let (status, _headers, bytes) =
        send(&router(state), get("/api/ocr/images/OCR-1?type=pdf")).await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    let value = parse_json(&bytes);
    assert_eq!(value["success"], false);
    assert_eq!(value["code"], 40000);
    assert_eq!(value["message"], "不支持的图片类型: pdf");
    assert_eq!(value["data"], Value::Null);
}

#[tokio::test]
async fn should_return_not_found_for_missing_image() {
    let (state, _events) = build_state(
        FakeRecognizer::new(success_result("OCR-1")),
        Arc::new(FakeLogs::default()),
        Arc::new(FakeImages::default()),
    );

    let (status, _headers, bytes) = send(&router(state), get("/api/ocr/images/OCR-MISSING")).await;

    assert_eq!(status, StatusCode::NOT_FOUND);
    let value = parse_json(&bytes);
    assert_eq!(value["success"], false);
    assert_eq!(value["code"], 40400);
    assert_eq!(value["message"], "识别号不存在: OCR-MISSING");
}

#[tokio::test]
async fn should_reject_invalid_json_body() {
    let (state, _events) = build_state(
        FakeRecognizer::new(success_result("OCR-1")),
        Arc::new(FakeLogs::default()),
        Arc::new(FakeImages::default()),
    );

    let (status, _headers, bytes) = send(&router(state), post_recognize("{")).await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    let value = parse_json(&bytes);
    assert_eq!(value["success"], false);
    assert_eq!(value["code"], 40002);
    assert_eq!(value["message"], "请求体无效");
}

#[tokio::test]
async fn should_pass_none_and_still_return_ok_when_image_path_missing() {
    let recognizer = FakeRecognizer::new(OcrResult::failed(
        "OCR-FAIL",
        None,
        Some(String::new()),
        "引擎故障",
    ));
    let (state, _events) = build_state(
        recognizer.clone(),
        Arc::new(FakeLogs::default()),
        Arc::new(FakeImages::default()),
    );

    let (status, _headers, bytes) = send(&router(state), post_recognize("{}")).await;

    assert_eq!(status, StatusCode::OK);
    let value = parse_json(&bytes);
    assert_eq!(value["success"], true);
    assert_eq!(value["code"], 0);
    assert_eq!(value["data"]["ocrNo"], "OCR-FAIL");
    assert_eq!(value["data"]["errorMessage"], "引擎故障");
    assert!(value["data"].get("logId").is_none());
    assert_eq!(recognizer.paths(), vec![None]);
}

#[tokio::test]
async fn should_map_internal_error_without_leaking_message() {
    let (state, _events) = build_state(
        FakeRecognizer::new(success_result("OCR-1")),
        Arc::new(FakeLogs::failing()),
        Arc::new(FakeImages::default()),
    );

    let (status, _headers, bytes) = send(&router(state), get("/api/ocr/latest")).await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let value = parse_json(&bytes);
    assert_eq!(value["success"], false);
    assert_eq!(value["code"], 50000);
    assert_eq!(value["message"], "服务器内部错误");
    assert!(!String::from_utf8_lossy(&bytes).contains("secret detail"));
}

#[tokio::test]
async fn should_map_internal_recognition_error_to_http_500() {
    let state = build_state(
        Arc::new(FailingRecognizer),
        Arc::new(FakeLogs::default()),
        Arc::new(FakeImages::default()),
    )
    .0;
    let (status, _headers, bytes) = send(
        &router(state),
        post_recognize(r#"{"imagePath":"C:/a.png"}"#),
    )
    .await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let body = parse_json(&bytes);
    assert_eq!(body["success"], false);
    assert_eq!(body["code"], 50000);
    assert_eq!(body["message"], "服务器内部错误");
    assert!(!String::from_utf8_lossy(&bytes).contains("secret detail"));
}

#[tokio::test]
async fn should_push_latest_then_broadcast_success_and_failure_events() {
    let logs = Arc::new(FakeLogs::default());
    logs.set_latest(sample_log(1, "OCR-LATEST", LogStatus::Success));
    let (state, events) = build_state(
        FakeRecognizer::new(success_result("OCR-1")),
        logs,
        Arc::new(FakeImages::default()),
    );
    let handle = start(0, state).await.expect("服务应启动");
    let mut socket = connect_ws(handle.addr).await;

    let latest = next_json(&mut socket).await;
    assert_eq!(latest["success"], true);
    assert_eq!(latest["data"]["ocrNo"], "OCR-LATEST");
    assert_eq!(latest["data"]["logId"], 1);

    events
        .send(OcrDoneEvent {
            log: Some(sample_log(2, "OCR-2", LogStatus::Success)),
            result: success_result("OCR-2"),
        })
        .expect("事件应广播成功");
    let success = next_json(&mut socket).await;
    assert_eq!(success["success"], true);
    assert_eq!(success["code"], 0);
    assert_eq!(success["data"]["ocrNo"], "OCR-2");
    assert_eq!(success["data"]["logId"], 2);

    events
        .send(OcrDoneEvent {
            log: Some(sample_log(3, "OCR-3", LogStatus::Failed)),
            result: OcrResult::failed("OCR-3", None, None, "引擎故障"),
        })
        .expect("失败事件应广播成功");
    let failed = next_json(&mut socket).await;
    assert_eq!(failed["success"], false);
    assert_eq!(failed["code"], 50003);
    assert_eq!(failed["message"], "引擎故障");
    assert_eq!(failed["data"]["ocrNo"], "OCR-3");
    assert_eq!(failed["data"]["errorMessage"], "引擎故障");

    socket.close(None).await.expect("关闭客户端");
    handle.shutdown().await;
}

#[tokio::test]
async fn should_answer_latest_action_on_ws() {
    let logs = Arc::new(FakeLogs::default());
    logs.set_latest(sample_log(1, "OCR-FIRST", LogStatus::Success));
    let (state, _events) = build_state(
        FakeRecognizer::new(success_result("OCR-1")),
        logs.clone(),
        Arc::new(FakeImages::default()),
    );
    let handle = start(0, state).await.expect("服务应启动");
    let mut socket = connect_ws(handle.addr).await;
    let initial = next_json(&mut socket).await;
    assert_eq!(initial["data"]["ocrNo"], "OCR-FIRST");

    logs.set_latest(sample_log(2, "OCR-SECOND", LogStatus::Success));
    socket
        .send(Message::Text(r#"{"action":"latest"}"#.into()))
        .await
        .expect("发送 latest 动作");

    let refreshed = next_json(&mut socket).await;
    assert_eq!(refreshed["success"], true);
    assert_eq!(refreshed["data"]["ocrNo"], "OCR-SECOND");
    assert_eq!(refreshed["data"]["logId"], 2);

    socket.close(None).await.expect("关闭客户端");
    handle.shutdown().await;
}

#[tokio::test]
async fn should_serve_ws_image_actions_as_text_and_binary_frames() {
    let images = Arc::new(FakeImages::default());
    let bytes = vec![0x89, b'P', b'N', b'G', 0x01];
    images.insert_image(LoadedImage {
        ocr_no: "OCR-IMG".to_owned(),
        media_type: "image/png".to_owned(),
        bytes: bytes.clone(),
    });
    let (state, _events) = build_state(
        FakeRecognizer::new(success_result("OCR-1")),
        Arc::new(FakeLogs::default()),
        images,
    );
    let handle = start(0, state).await.expect("服务应启动");
    let mut socket = connect_ws(handle.addr).await;
    let latest = next_json(&mut socket).await;
    assert_eq!(latest["data"], Value::Null);

    socket
        .send(Message::Text(
            r#"{"action":"image","ocrNo":"OCR-IMG"}"#.into(),
        ))
        .await
        .expect("发送 base64 图片动作");
    let payload = next_json(&mut socket).await;
    assert_eq!(payload["success"], true);
    assert_eq!(payload["data"]["format"], "base64");
    assert_eq!(payload["data"]["mediaType"], "image/png");
    assert_eq!(payload["data"]["imageBase64"], STANDARD.encode(&bytes));

    socket
        .send(Message::Text(
            r#"{"action":"image","ocrNo":"OCR-IMG","type":"arraybuffer"}"#.into(),
        ))
        .await
        .expect("发送二进制图片动作");
    match next_message(&mut socket).await {
        Message::Binary(received) => assert_eq!(received.as_ref(), bytes.as_slice()),
        other => panic!("期望二进制帧,实际: {other:?}"),
    }

    socket
        .send(Message::Text(
            r#"{"action":"image","ocrNo":"OCR-MISSING"}"#.into(),
        ))
        .await
        .expect("发送缺失图片动作");
    let missing = next_json(&mut socket).await;
    assert_eq!(missing["success"], false);
    assert_eq!(missing["code"], 40400);
    assert_eq!(missing["message"], "识别号不存在: OCR-MISSING");

    socket.close(None).await.expect("关闭客户端");
    handle.shutdown().await;
}

#[tokio::test]
async fn should_send_internal_error_frame_when_ws_latest_query_fails() {
    let (state, _events) = build_state(
        FakeRecognizer::new(success_result("OCR-1")),
        Arc::new(FakeLogs::failing()),
        Arc::new(FakeImages::default()),
    );
    let handle = start(0, state).await.expect("服务应启动");
    let mut socket = connect_ws(handle.addr).await;

    let frame = next_json(&mut socket).await;
    assert_eq!(frame["success"], false);
    assert_eq!(frame["code"], 50000);
    assert_eq!(frame["message"], "服务器内部错误");
    assert!(!frame.to_string().contains("secret detail"));

    socket.close(None).await.expect("关闭客户端");
    handle.shutdown().await;
}

#[tokio::test]
async fn should_ignore_malformed_and_unknown_ws_actions() {
    let logs = Arc::new(FakeLogs::default());
    logs.set_latest(sample_log(1, "OCR-LATEST", LogStatus::Success));
    let (state, _events) = build_state(
        FakeRecognizer::new(success_result("OCR-1")),
        logs,
        Arc::new(FakeImages::default()),
    );
    let handle = start(0, state).await.expect("服务应启动");
    let mut socket = connect_ws(handle.addr).await;
    let _initial = next_json(&mut socket).await;

    for payload in ["not json", r#"{"foo":1}"#, r#"{"action":"unknown"}"#] {
        socket
            .send(Message::Text(payload.into()))
            .await
            .expect("发送忽略消息");
    }
    socket
        .send(Message::Text(r#"{"action":"latest"}"#.into()))
        .await
        .expect("发送 latest 动作");

    let response = next_json(&mut socket).await;
    assert_eq!(response["success"], true);
    assert_eq!(response["data"]["ocrNo"], "OCR-LATEST");

    socket.close(None).await.expect("关闭客户端");
    handle.shutdown().await;
}
