//! OCR 与打印服务端：把识别管线与打印引擎以 REST 与 WebSocket 契约对外暴露。
//!
//! 核心逻辑：`state` 以窄端口隔离识别、日志、图片与打印执行/任务/回写能力，并承载
//! 事件广播与服务器生命周期；`ocr`/`ws_ocr` 实现识别、最新记录、按识别号取图与
//! OCR 推送；`print`/`ws_print` 实现连接测试、执行打印、打印机列表、任务状态与任务
//! 进度广播；`discovery`/`ws_discovery` 实现设备发现的 REST/WebSocket 请求-响应接口。
//! REST 与 WebSocket 共用 `ApiResult` 契约，客户端无需为两种传输分别适配。
//! 设计意图：本 crate 不接触 Slint，也不依赖具体数据库、引擎与打印机实现；全部依赖经
//! 状态端口注入，便于真实服务装配与内存假实现单测并存；OCR 专用、OCR+打印与
//! OCR+打印+发现的路由/启动入口并存，未装配后续能力的调用方保持原有行为。

pub mod discovery;
pub mod ocr;
pub mod print;
pub mod state;
pub mod ws_discovery;
pub mod ws_ocr;
pub mod ws_print;

pub use state::{
    BroadcastOcrEventSink, DiscoveryApiState, OcrApiState, OcrServerHandle, PrintApiState,
    PrintExecutor, PrintTaskPort, PrintedMarker, new_channel, router, router_with_print,
    router_with_print_and_discovery, start, start_with_print, start_with_print_and_discovery,
};
