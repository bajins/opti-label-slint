//! OCR 服务端：把识别管线以 REST 与 WebSocket 契约对外暴露。
//!
//! 核心逻辑：`state` 以窄端口隔离识别、日志与图片能力，并承载事件广播与服务器生命周期；
//! `ocr` 实现识别、最新记录与按识别号取图三个 REST 端点；`ws_ocr` 实现连接即推最新、
//! 事件广播与客户端 `latest`/`image` 动作。REST 与 WebSocket 共用 `ApiResult` 与
//! `OcrMessage` 契约，客户端无需为两种传输分别适配。
//! 设计意图：本 crate 不接触 Slint，也不依赖具体数据库与引擎实现；全部依赖经状态端口
//! 注入，便于真实服务装配与内存假实现单测并存。

pub mod ocr;
pub mod state;
pub mod ws_ocr;

pub use state::{BroadcastOcrEventSink, OcrApiState, OcrServerHandle, new_channel, router, start};
