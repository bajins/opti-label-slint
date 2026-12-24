//! 打印指令域：模板模型、打印上下文与后续解码/数据绑定/指令生成模块的统一入口。
//!
//! 本模块保持纯逻辑与数据层，不依赖 Slint 或 Windows API；解码、分页与指令生成模块
//! 随后续任务加入。

pub mod context;
pub mod data;
pub mod decode;
pub mod dispatch;
pub mod instruction;
pub mod model;
pub mod plan;
