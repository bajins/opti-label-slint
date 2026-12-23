//! 识别完成事件与推送端口。
//!
//! 核心逻辑：管线在识别成功、未识别与失败三条路径上统一产出 [`OcrDoneEvent`]，
//! 由注入的 [`OcrEventSink`] 决定推送方式（WebSocket 广播、UI 轮询队列或完全丢弃）。
//! 事件同时携带已落库日志（落库失败时为 `None`）与完整识别结果，消费方无需再查库；
//! [`NoopEventSink`] 供测试与无界面场景静默吞掉事件。
//! 设计意图：`ol-ocr` 不依赖具体传输层，仅定义窄接口；推送实现（如服务端广播）
//! 由上层 crate 提供，保证管线可在无网络环境下独立运行与单测。

use ol_core::model::ocr::{OcrLog, OcrResult};

/// 单次识别完成事件（成功、未识别与失败共用）。
#[derive(Debug, Clone)]
pub struct OcrDoneEvent {
    /// 已落库的识别日志；落库失败时为 `None`。
    pub log: Option<OcrLog>,
    /// 识别管线产出的完整结果（失败时 `error_message` 非空）。
    pub result: OcrResult,
}

/// 识别完成事件推送端口。
pub trait OcrEventSink: Send + Sync {
    /// 发布一次识别完成事件。
    ///
    /// 形参 `event`：识别完成事件；实现方不得阻塞识别线程过久。
    fn publish(&self, event: OcrDoneEvent);

    /// 识别开始时登记会话归属（默认空实现，不破坏既有推送实现）。
    ///
    /// 形参 `ocr_no`：本次识别号；实现方可据此把完成事件归到开始时刻的会话。
    fn begin_recognition(&self, _ocr_no: &str) {}

    /// 撤销登记：本次识别已确定不会发布事件时调用（默认空实现）。
    ///
    /// 形参 `ocr_no`：本次识别号。
    fn end_recognition(&self, _ocr_no: &str) {}
}

/// 空实现：静默丢弃所有事件。
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopEventSink;

impl OcrEventSink for NoopEventSink {
    /// 丢弃事件。
    ///
    /// 形参 `_event`：识别完成事件（丢弃）。
    fn publish(&self, _event: OcrDoneEvent) {}
}

#[cfg(test)]
mod tests {
    use super::{NoopEventSink, OcrDoneEvent, OcrEventSink};
    use ol_core::model::ocr::OcrResult;

    #[test]
    fn should_publish_and_drop_event_via_noop_sink() {
        let result = OcrResult::failed(
            "OCR-TEST-0001",
            Some("C:/tmp/a.png".to_owned()),
            Some(String::new()),
            "引擎故障",
        );
        let event = OcrDoneEvent {
            log: None,
            result: result.clone(),
        };
        // Noop 端口不持有状态，仅验证 trait 对象调用可用且不 panic。
        let sink: Box<dyn OcrEventSink> = Box::new(NoopEventSink);
        sink.publish(event);
        assert!(result.is_failed());
    }
}
