//! P3c 打印引擎公共类型入口：错误模型、打印请求线协议、任务类型、渲染策略与后端端口。
//!
//! 本模块只承载纯逻辑与数据类型，不依赖 Slint 与 Windows API；平台实现（GDI 位图打印、
//! Winspool 文档投递、打印机枚举）位于 `ol-app::winspool`，经 trait 端口注入。

pub mod backend;
pub mod callback;
pub mod error;
pub mod request;
pub mod strategy;
pub mod task;
pub mod task_types;

pub use backend::BitmapPrinterBackend;
pub use backend::DocPrinterBackend;
pub use backend::HtmlRenderer;
pub use backend::PrintPage;
pub use backend::PrinterCatalog;
pub use backend::UNAVAILABLE_HTML_MESSAGE;
pub use backend::UnavailableHtmlRenderer;
pub use callback::PrintCallbackExecutor;
pub use error::CODE_PARAM_REQUIRED;
pub use error::CODE_UNKNOWN;
pub use error::CODE_UNSUPPORTED_RENDER;
pub use error::CODE_UNSUPPORTED_TOOL_TYPE;
pub use error::PrintError;
pub use request::ContentSource;
pub use request::ContentValue;
pub use request::MAX_CONTENT_BYTES;
pub use request::MAX_REQUEST_BODY_BYTES;
pub use request::MAX_TEMPLATE_BYTES;
pub use request::PrintRequest;
pub use request::RenderMode;
pub use strategy::DocDeliveryStrategy;
pub use strategy::HtmlGraphicsStrategy;
pub use strategy::ImageRenderStrategy;
pub use strategy::PdfRenderStrategy;
pub use strategy::PrintPanelGraphicsStrategy;
pub use strategy::RenderBackends;
pub use strategy::RenderContent;
pub use strategy::RenderRequest;
pub use strategy::RenderStrategy;
pub use strategy::SvgRenderStrategy;
pub use strategy::TextRenderStrategy;
pub use strategy::resolve_strategy;
pub use task::MAX_TASKS;
pub use task::PrintTaskManager;
pub use task::TASK_TTL_MS;
pub use task_types::ConnectTestResult;
pub use task_types::PrintTaskResult;
pub use task_types::PrintTaskStatus;
