//! OCR 基础设施：PaddleOCR/OneOCR 引擎池、rxing 条码扫描器与识别管线。
//!
//! 核心逻辑：`engine` 以 trait 隔离文本识别/条码扫描后端，并提供生效引擎的纯函数裁决、
//! 固定大小的 PaddleOCR 引擎池，以及 Windows 11 内置 OneOCR（oneocr.dll）的目录发现与
//! 双变体引擎池；`barcode` 复刻源 ZXing 扫描策略（逐格式多码扫描、QR/DataMatrix 网格兜底、
//! 坐标回映与按文本去重）；`pipeline` 编排「条码前置并行 → OCR 结构化识别 → 模板匹配 →
//! 供应商/物料反查 → 落库 → 事件发布」的完整流程，`refine` 提供标签块裁剪重识别，`events`
//! 定义识别完成事件与推送端口，`watch` 递归监听监控目录并以防抖调度归档与识别，
//! `rulegen` 提供从图生成规则工作台的行/码双轨标记状态、段/折叠区间/档位、确认计划收集，
//! 以及行轨/码轨正则合成与忽略区间回显反解（纯函数，含 Java Golden 对齐）。
//! 设计意图：本 crate 不依赖 Slint，供 `ol-app` 与后续任务组合使用；引擎资源与扫描器均
//! 无全局可变状态泄漏给上层，DB/配置未就绪时也不阻塞调用方，所有外部依赖经 trait 注入
//! 以便无引擎环境下全量单测。

pub mod barcode;
pub mod engine;
pub mod events;
pub mod pipeline;
pub mod refine;
pub mod rulegen;
pub mod watch;
