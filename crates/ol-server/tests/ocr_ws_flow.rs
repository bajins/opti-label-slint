//! OCR REST + WebSocket 全链路集成测试：真实监听端口 + 真实临时库服务 + 真实管线。
//!
//! 覆盖 Task 11 契约测试之外的链路：`OcrApiState::from_services` 以真实识别管线、
//! 识别日志与图片服务装配；HTTP 请求经真实 TCP 监听进入 axum，识别结果落库后经
//! `broadcast` 通道推送给真实 WebSocket 客户端。仅 OCR 引擎与条码以 fixture 替身注入。
//! 设计意图：验证「HTTP 识别 → 管线落库 → WS 推送 → 历史/取图回读」在同一进程内闭环，
//! 端口 0 避免端口冲突，每个用例独占临时数据库与目录。

use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::NaiveDateTime;
use futures_util::StreamExt;
use image::DynamicImage;
use ol_core::db::{DbPool, open_pool, run_migrations, validate_db_open};
use ol_core::error::AppError;
use ol_core::javacompat::datetime::JavaTz;
use ol_core::model::label::{
    OcrLabelSup, OcrLabelSupMtrl, OcrLabelTpl, OcrLabelTplRule, OcrLabelTplSup,
};
use ol_core::model::ocr::Barcode;
use ol_core::model::{ModelTier, OcrEngineType};
use ol_core::rule::block::OcrTextBlock;
use ol_core::service::ocr_image::OcrImageService;
use ol_core::service::ocr_label_sup::OcrLabelSupService;
use ol_core::service::ocr_label_sup_mtrl::OcrLabelSupMtrlService;
use ol_core::service::ocr_label_tpl::OcrLabelTplService;
use ol_core::service::ocr_log::OcrLogService;
use ol_core::service::system_config::SystemConfigService;
use ol_ocr::engine::{BarcodeScannerBackend, EngineSelection};
use ol_ocr::events::{OcrDoneEvent, OcrEventSink};
use ol_ocr::pipeline::{
    MtrlLookup, OcrConfigPort, OcrDependencies, OcrEngineRouter, OcrLogStore, OcrPipeline,
    SystemConfigPort, TemplateCatalog,
};
use ol_server::state::{OcrApiState, new_channel, start};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::broadcast;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

/// 创建本测试独占的临时目录（`%TEMP%/ol-server-e2e-<label>-<pid>-<seq>`）。
///
/// 形参 `label`：用途标识，拼入目录名便于识别残留。
fn temp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "ol-server-e2e-{label}-{}-{sequence}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// 删除临时目录；Windows 上连接池后台线程可能短暂持有数据库文件句柄，因此短间隔重试。
///
/// 形参 `dir`：待删除目录。
fn cleanup(dir: &Path) {
    for _ in 0..100 {
        if fs::remove_dir_all(dir).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    fs::remove_dir_all(dir).unwrap();
}

/// 创建已迁移的临时 SQLCipher 数据库并返回目录与连接池。
///
/// 形参 `label`：用途标识，拼入目录名。
fn setup_database(label: &str) -> (PathBuf, DbPool) {
    let dir = temp_dir(label);
    let path = dir.join("server.db");
    validate_db_open(&path, "server-key").unwrap();
    let pool = open_pool(&path, "server-key").unwrap();
    {
        let mut conn = pool.get().unwrap();
        run_migrations(&mut conn).unwrap();
    }
    (dir, pool)
}

/// 真实服务集合：管线与 HTTP 状态共用同一批服务句柄。
struct Services {
    /// 系统配置服务。
    config: Arc<SystemConfigService>,
    /// 标签模板服务。
    templates: Arc<OcrLabelTplService>,
    /// 供应商物料服务。
    mtrls: Arc<OcrLabelSupMtrlService>,
    /// 识别日志服务。
    logs: Arc<OcrLogService>,
    /// 图片归档与读取服务。
    images: Arc<OcrImageService>,
}

/// 装配真实服务并写入样例模板：`(?s:.*)` 文字轨匹配任意非空全文，
/// 规则把全文作为 `sup_mtrl_code` 提取值，保证固定文本行即可命中。
///
/// 形参 `pool`：已迁移连接池。
fn setup_services(pool: DbPool) -> Services {
    let config = Arc::new(SystemConfigService::new(pool.clone()));
    config
        .set_ocr_engine_type(OcrEngineType::RustPaddleOcr)
        .unwrap();
    config.set_ocr_model_tier(ModelTier::V6Small).unwrap();
    let sup = OcrLabelSupService::new(pool.clone())
        .save(&new_sup("S1", "甲"), "server")
        .expect("保存供应商");
    let templates = Arc::new(OcrLabelTplService::new(pool.clone(), Arc::clone(&config)));
    templates
        .save(&sample_template(&sup), "server")
        .expect("保存模板");
    let mtrls = Arc::new(OcrLabelSupMtrlService::new(pool.clone()));
    mtrls
        .save(&sample_mtrl(sup.id), "server")
        .expect("保存供应商物料");
    let logs = Arc::new(OcrLogService::new(pool.clone()));
    let images = Arc::new(OcrImageService::new(pool, Arc::clone(&config)));
    Services {
        config,
        templates,
        mtrls,
        logs,
        images,
    }
}

/// 构造供应商实体。
///
/// 形参 `code`：供应商编码；
/// 形参 `name`：供应商名称。
fn new_sup(code: &str, name: &str) -> OcrLabelSup {
    OcrLabelSup {
        id: 0,
        code: code.to_owned(),
        name: name.to_owned(),
        enabled: true,
        remark: None,
        created_by: String::new(),
        created_at: String::new(),
        updated_by: String::new(),
        updated_at: String::new(),
    }
}

/// 构造模板提取规则。
///
/// 形参 `target_field`：目标字段编码；
/// 形参 `ocr_expression`：文字轨提取表达式。
fn rule(target_field: &str, ocr_expression: Option<&str>) -> OcrLabelTplRule {
    OcrLabelTplRule {
        id: 0,
        template_id: 0,
        target_field: target_field.to_owned(),
        ocr_expression: ocr_expression.map(str::to_owned),
        escape_expression: None,
        qrcode_expression: None,
        enabled: true,
        remark: None,
        created_by: String::new(),
        created_at: String::new(),
        updated_by: String::new(),
        updated_at: String::new(),
    }
}

/// 构造任意全文匹配模板并关联启用供应商。
///
/// 形参 `sup`：已落库的启用供应商。
fn sample_template(sup: &OcrLabelSup) -> OcrLabelTpl {
    OcrLabelTpl {
        id: 0,
        code: "TPL-WS".to_owned(),
        name: "链路模板".to_owned(),
        image_path: None,
        priority: 10,
        enabled: true,
        ocr_match_rule: Some("(?s:.*)".to_owned()),
        qrcode_match_rule: None,
        qrcode_content_sanitize: None,
        remark: None,
        created_by: String::new(),
        created_at: String::new(),
        updated_by: String::new(),
        updated_at: String::new(),
        rules: vec![rule("sup_mtrl_code", Some("$0"))],
        sups: vec![OcrLabelTplSup {
            id: 0,
            template_id: 0,
            sup_id: sup.id,
            priority: Some(1),
            identifier: None,
            feature_rule: None,
            sup: Some(sup.clone()),
            remark: None,
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        }],
    }
}

/// 构造供应商物料映射 `E2E TEXT -> MAT-WS`。
///
/// 形参 `sup_id`：供应商主键。
fn sample_mtrl(sup_id: i64) -> OcrLabelSupMtrl {
    OcrLabelSupMtrl {
        id: 0,
        sup_id,
        sup_code: String::new(),
        sup_name: String::new(),
        sup_mtrl_code: "E2E TEXT".to_owned(),
        mtrl_code: "MAT-WS".to_owned(),
        remark: None,
        created_by: String::new(),
        created_at: String::new(),
        updated_by: String::new(),
        updated_at: String::new(),
    }
}

/// 测试引擎路由器：固定生效引擎，可运行时切换为失败。
struct FakeRouter {
    /// 失败原因；`None` 表示成功返回固定文本行。
    failure: Mutex<Option<String>>,
    /// 成功时的文本行。
    blocks: Vec<OcrTextBlock>,
}

impl FakeRouter {
    /// 构造成功替身。
    ///
    /// 形参 `blocks`：成功时返回的文本行。
    fn new(blocks: Vec<OcrTextBlock>) -> Arc<Self> {
        Arc::new(Self {
            failure: Mutex::new(None),
            blocks,
        })
    }

    /// 切换为失败状态。
    ///
    /// 形参 `message`：失败原因。
    fn fail_with(&self, message: &str) {
        *self.failure.lock().unwrap() = Some(message.to_owned());
    }
}

impl OcrEngineRouter for FakeRouter {
    /// 返回固定 PaddleOCR V6_SMALL 生效档位。
    ///
    /// 形参 `_config`：配置端口（桩不使用）。
    fn effective(&self, _config: &dyn OcrConfigPort) -> Result<EngineSelection, AppError> {
        Ok(EngineSelection {
            engine: OcrEngineType::RustPaddleOcr,
            tier: ModelTier::V6Small,
        })
    }

    /// 返回固定文本行或失败。
    ///
    /// 形参 `_selection`：生效引擎与档位；
    /// 形参 `_path`：待识别图片路径。
    fn recognize_file(
        &self,
        _selection: EngineSelection,
        _path: &Path,
    ) -> Result<Vec<OcrTextBlock>, AppError> {
        match self.failure.lock().unwrap().as_deref() {
            Some(message) => Err(AppError::internal(message.to_owned())),
            None => Ok(self.blocks.clone()),
        }
    }

    /// 内存图像识别返回空行，使块精识别回退首遍文本。
    ///
    /// 形参 `_selection`：生效引擎与档位；
    /// 形参 `_image`：已解码图像。
    fn recognize_image(
        &self,
        _selection: EngineSelection,
        _image: &DynamicImage,
    ) -> Result<Vec<OcrTextBlock>, AppError> {
        match self.failure.lock().unwrap().as_deref() {
            Some(message) => Err(AppError::internal(message.to_owned())),
            None => Ok(Vec::new()),
        }
    }

    /// 预热直接成功。
    ///
    /// 形参 `_selection`：生效引擎与档位。
    fn warm_up(&self, _selection: EngineSelection) -> Result<(), AppError> {
        Ok(())
    }
}

/// 测试条码扫描器：固定返回空列表（本链路聚焦文字轨）。
struct EmptyBarcode;

impl BarcodeScannerBackend for EmptyBarcode {
    /// 文件扫描返回空。
    ///
    /// 形参 `_path`：待扫描图片路径。
    fn scan_matrix(&self, _path: &Path) -> Result<Vec<Barcode>, AppError> {
        Ok(Vec::new())
    }

    /// 内存图像扫描返回空。
    ///
    /// 形参 `_image`：已解码图像；
    /// 形参 `_path`：图片路径。
    fn scan_matrix_image(
        &self,
        _image: &DynamicImage,
        _path: Option<&Path>,
    ) -> Result<Vec<Barcode>, AppError> {
        Ok(Vec::new())
    }

    /// 通用扫描返回空。
    ///
    /// 形参 `_path`：待扫描图片路径。
    fn scan_all(&self, _path: &Path) -> Result<Vec<Barcode>, AppError> {
        Ok(Vec::new())
    }
}

/// 构造固定时刻的识别号时间源。
fn fixed_clock() -> Arc<dyn Fn() -> NaiveDateTime + Send + Sync> {
    Arc::new(|| NaiveDateTime::parse_from_str("2026-12-21 10:30:00", "%Y-%m-%d %H:%M:%S").unwrap())
}

/// 装配生产链路：真实服务 + 假引擎/条码 + 广播事件端口。
///
/// 形参 `services`：真实业务服务；
/// 形参 `data_dir`：应用数据目录（配置端口的 OneOCR 探测目录）；
/// 形参 `router`：引擎路由桩。
fn build_pipeline(
    services: &Services,
    data_dir: &Path,
    router: Arc<FakeRouter>,
) -> (Arc<OcrPipeline>, broadcast::Sender<OcrDoneEvent>) {
    let (events, sink) = new_channel();
    let templates: Arc<dyn TemplateCatalog> = services.templates.clone();
    let mtrl: Arc<dyn MtrlLookup> = services.mtrls.clone();
    let logs: Arc<dyn OcrLogStore> = services.logs.clone();
    let pipeline = OcrPipeline::new(OcrDependencies {
        templates,
        mtrl,
        logs,
        config: Arc::new(SystemConfigPort::new(
            Arc::clone(&services.config),
            data_dir.to_path_buf(),
        )),
        engine: router,
        barcode: Arc::new(EmptyBarcode),
        events: Arc::new(sink) as Arc<dyn OcrEventSink>,
        clock: fixed_clock(),
        tz: Arc::new(|| JavaTz {
            offset_seconds: 8 * 3600,
        }),
        actor: Arc::new(|| "server".to_owned()),
        barcode_join_timeout: Duration::from_secs(5),
    });
    (pipeline, events)
}

/// HTTP 响应：状态行、响应头（键小写）与解码后的响应体。
struct HttpResponse {
    /// 状态行文本（如 `HTTP/1.1 200 OK`）。
    status: String,
    /// 响应头，键统一小写。
    headers: HashMap<String, String>,
    /// 响应体（已解开 chunked 分块）。
    body: Vec<u8>,
}

impl HttpResponse {
    /// 解析响应体为 JSON。
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("响应体应为 JSON")
    }
}

/// 向真实监听地址发送一次 HTTP/1.1 请求并读取完整响应。
///
/// 形参 `addr`：服务监听地址（`0.0.0.0` 时改连回环地址）；
/// 形参 `method`：HTTP 方法；
/// 形参 `path`：请求路径（含查询串）；
/// 形参 `content_type`：可选 `Content-Type`；
/// 形参 `body`：请求体文本。
async fn http_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    content_type: Option<&str>,
    body: &str,
) -> HttpResponse {
    let addr = if addr.ip().is_unspecified() {
        SocketAddr::from(([127, 0, 0, 1], addr.port()))
    } else {
        addr
    };
    let mut stream = TcpStream::connect(addr).await.expect("连接 HTTP 服务");
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    if let Some(value) = content_type {
        request.push_str(&format!("Content-Type: {value}\r\n"));
    }
    request.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    stream
        .write_all(request.as_bytes())
        .await
        .expect("发送请求");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.expect("读取响应");
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("响应应包含头部结束标记");
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut lines = head.split("\r\n");
    let status = lines.next().unwrap_or_default().to_owned();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((key, value)) = line.split_once(':') {
            headers.insert(key.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let body = decode_body(&headers, &raw[split + 4..]);
    HttpResponse {
        status,
        headers,
        body,
    }
}

/// 解码响应体：`Transfer-Encoding: chunked` 时按十六进制长度分块拼接，否则原样返回。
///
/// 形参 `headers`：响应头（键小写）；
/// 形参 `raw`：原始响应体。
fn decode_body(headers: &HashMap<String, String>, raw: &[u8]) -> Vec<u8> {
    if headers
        .get("transfer-encoding")
        .is_none_or(|value| !value.eq_ignore_ascii_case("chunked"))
    {
        return raw.to_vec();
    }
    let mut decoded = Vec::with_capacity(raw.len());
    let mut cursor = 0usize;
    while cursor < raw.len() {
        let line_end = match raw[cursor..]
            .windows(2)
            .position(|window| window == b"\r\n")
        {
            Some(offset) => cursor + offset,
            None => break,
        };
        let size_text = String::from_utf8_lossy(&raw[cursor..line_end]);
        let size = usize::from_str_radix(size_text.trim(), 16).unwrap_or(0);
        if size == 0 {
            break;
        }
        let start = line_end + 2;
        decoded.extend_from_slice(&raw[start..start + size]);
        cursor = start + size + 2;
    }
    decoded
}

/// WebSocket 客户端类型别名。
type WsClient = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// 连接测试服务的 OCR WebSocket。
///
/// 形参 `addr`：服务监听地址（`0.0.0.0` 时改连回环地址）。
async fn connect_ws(addr: SocketAddr) -> WsClient {
    let addr = if addr.ip().is_unspecified() {
        SocketAddr::from(([127, 0, 0, 1], addr.port()))
    } else {
        addr
    };
    let (socket, _) = connect_async(format!("ws://{addr}/ws/ocr"))
        .await
        .expect("WebSocket 应连接成功");
    socket
}

/// 读取下一文本帧并解析 JSON；超时或非文本帧直接失败。
///
/// 形参 `socket`：WebSocket 客户端。
async fn next_json(socket: &mut WsClient) -> Value {
    let message = timeout(Duration::from_secs(10), socket.next())
        .await
        .expect("等待 WebSocket 帧超时")
        .expect("WebSocket 连接应保持")
        .expect("WebSocket 帧应有效");
    match message {
        Message::Text(text) => serde_json::from_str(text.as_str()).expect("文本帧应为 JSON"),
        other => panic!("期望文本帧,实际: {other:?}"),
    }
}

/// 断言状态行为成功响应。
///
/// 形参 `response`：HTTP 响应；
/// 形参 `expected`：期望状态码文本片段（如 `200`）。
fn assert_status(response: &HttpResponse, expected: &str) {
    assert!(
        response.status.contains(expected),
        "期望状态 {expected},实际: {}",
        response.status
    );
}

#[test]
fn should_flow_http_recognize_to_db_and_websocket_with_real_services() {
    let (dir, pool) = setup_database("flow");
    let services = setup_services(pool);
    let router = FakeRouter::new(vec![OcrTextBlock {
        text: "E2E TEXT".to_owned(),
        x: 0,
        y: 0,
        width: 120,
        height: 20,
        confidence: 0.9,
    }]);
    let (pipeline, events) = build_pipeline(&services, &dir, Arc::clone(&router));
    let state = Arc::new(OcrApiState::from_services(
        Arc::clone(&pipeline),
        Arc::clone(&services.logs),
        Arc::clone(&services.images),
        events,
    ));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("创建测试运行时");
    runtime.block_on(async {
        let handle = start(0, state).await.expect("OCR 服务应启动");
        let mut socket = connect_ws(handle.addr).await;

        // 连接即推最新：初始无记录。
        let initial = next_json(&mut socket).await;
        assert_eq!(initial["success"], true);
        assert_eq!(initial["data"], Value::Null);

        // 真实 HTTP 识别：图片路径原样进入管线，结果落真实库。
        let image_path = dir.join("watch").join("label.png");
        fs::create_dir_all(image_path.parent().unwrap()).unwrap();
        let image_bytes = b"\x89PNG\r\nE2E".to_vec();
        fs::write(&image_path, &image_bytes).unwrap();
        let body = format!(
            "{{\"imagePath\":{}}}",
            serde_json::to_string(&image_path.to_string_lossy()).unwrap()
        );
        let recognized = http_request(
            handle.addr,
            "POST",
            "/api/ocr/recognize",
            Some("application/json"),
            &body,
        )
        .await;
        assert_status(&recognized, "200");
        let value = recognized.json();
        assert_eq!(value["success"], true);
        assert_eq!(value["code"], 0);
        assert_eq!(value["data"]["status"], "SUCCESS");
        assert_eq!(value["data"]["matched"], true);
        assert_eq!(value["data"]["selectedSupCode"], "S1");
        assert_eq!(value["data"]["fieldExtractions"][0]["ocrValue"], "E2E TEXT");
        let ocr_no = value["data"]["ocrNo"]
            .as_str()
            .expect("应返回识别号")
            .to_owned();
        let log_id = value["data"]["logId"].as_i64().expect("应返回日志主键");
        assert!(log_id > 0);

        // 真实 WebSocket 收到同一识别结果的广播。
        let pushed = next_json(&mut socket).await;
        assert_eq!(pushed["success"], true);
        assert_eq!(pushed["data"]["ocrNo"], ocr_no);
        assert_eq!(pushed["data"]["logId"], log_id);
        assert_eq!(pushed["data"]["status"], "SUCCESS");

        // 最新记录回读。
        let latest = http_request(handle.addr, "GET", "/api/ocr/latest", None, "").await;
        assert_status(&latest, "200");
        let latest = latest.json();
        assert_eq!(latest["success"], true);
        assert_eq!(latest["data"]["ocrNo"], ocr_no);

        // 二进制取图：字节与媒体类型回归。
        let binary = http_request(
            handle.addr,
            "GET",
            &format!("/api/ocr/images/{ocr_no}?type=blob"),
            None,
            "",
        )
        .await;
        assert_status(&binary, "200");
        assert_eq!(binary.body, image_bytes);
        assert_eq!(binary.headers["content-type"], "image/png");
        assert!(
            binary.headers["content-disposition"].contains(&format!("filename=\"{ocr_no}.png\"")),
            "下载文件名应含识别号: {:?}",
            binary.headers["content-disposition"]
        );

        // Base64 取图契约。
        let base64_body = http_request(
            handle.addr,
            "GET",
            &format!("/api/ocr/images/{ocr_no}"),
            None,
            "",
        )
        .await;
        assert_status(&base64_body, "200");
        let base64_value = base64_body.json();
        assert_eq!(base64_value["data"]["ocrNo"], ocr_no);
        assert_eq!(base64_value["data"]["format"], "base64");
        assert_eq!(base64_value["data"]["mediaType"], "image/png");

        // 失败路径：HTTP 仍 200 + ok(OcrMessage 含 errorMessage)，WS 推 ApiResult 失败双轨。
        router.fail_with("服务器引擎故障");
        let failed = http_request(
            handle.addr,
            "POST",
            "/api/ocr/recognize",
            Some("application/json"),
            &format!(
                "{{\"imagePath\":{}}}",
                serde_json::to_string(&image_path.to_string_lossy()).unwrap()
            ),
        )
        .await;
        assert_status(&failed, "200");
        let failed_value = failed.json();
        assert_eq!(failed_value["success"], true);
        assert_eq!(failed_value["code"], 0);
        assert_eq!(failed_value["data"]["status"], "FAILED");
        assert_eq!(failed_value["data"]["matched"], false);
        assert_eq!(failed_value["data"]["errorMessage"], "服务器引擎故障");
        // 真实管线失败也会尽力落 FAILED 日志，故 REST 回读仍带主键。
        assert!(failed_value["data"]["logId"].as_i64().unwrap() > log_id);

        let failed_push = next_json(&mut socket).await;
        assert_eq!(failed_push["success"], false);
        assert_eq!(failed_push["code"], 50003);
        assert_eq!(failed_push["message"], "服务器引擎故障");
        assert_eq!(failed_push["data"]["errorMessage"], "服务器引擎故障");

        socket.close(None).await.expect("关闭客户端");
        // 关闭底层 TCP：确保服务端连接任务结束并释放共享状态中的数据库句柄。
        drop(socket);
        handle.shutdown().await;
    });
    // 销毁运行时：中止可能遗留的 WebSocket 连接任务并释放其持有的服务句柄。
    drop(runtime);
    drop(pipeline);
    drop(services);
    cleanup(&dir);
}
