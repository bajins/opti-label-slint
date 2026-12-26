//! P3c 打印引擎公共类型入口：错误模型、打印请求线协议、任务与连接测试结果类型。
//!
//! 本模块只承载纯逻辑与数据类型，不依赖 Slint 与 Windows API；后续任务在同一模块下
//! 增加渲染策略矩阵、后端端口、任务管理、回调、队列与 Provider。

pub mod error;
pub mod request;
pub mod task_types;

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
pub use task_types::ConnectTestResult;
pub use task_types::PrintTaskResult;
pub use task_types::PrintTaskStatus;
