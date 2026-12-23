//! OCR 基础设施：PaddleOCR/OneOCR 引擎池与基于 rxing 的条码扫描器。
//!
//! 核心逻辑：`engine` 以 trait 隔离文本识别/条码扫描后端，并提供生效引擎的纯函数裁决、
//! 固定大小的 PaddleOCR 引擎池，以及 Windows 11 内置 OneOCR（oneocr.dll）的目录发现与
//! 双变体引擎池；`barcode` 复刻源 ZXing 扫描策略（逐格式多码扫描、QR/DataMatrix 网格兜底、
//! 坐标回映与按文本去重）。
//! 设计意图：本 crate 不依赖 Slint，供 `ol-app` 与后续任务组合使用；引擎资源与扫描器均
//! 无全局可变状态泄漏给上层，DB/配置未就绪时也不阻塞调用方。

pub mod barcode;
pub mod engine;
