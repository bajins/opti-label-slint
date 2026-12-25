//! 打印指令域：模板模型、上下文、解码、数据绑定、分页计划、指令编排与分派发送的统一入口。
//!
//! 本模块保持纯逻辑与数据层，不依赖 Slint 或 Windows API：`decode` 解析 XML/JSON/YAML，
//! `defaults` 补全打印属性缺失字段，`data` 完成 `$P{}`/`$T{}` 绑定，`plan` 生成表格分页计划，
//! `instruction` 提供公共编排与四语言生成器接缝，`dispatch` 负责显式格式/占位符分派与帧发送，
//! `validate` 负责模板保存前校验。

pub mod context;
pub mod data;
pub mod decode;
pub mod defaults;
pub mod dispatch;
pub mod instruction;
pub mod model;
pub mod plan;
pub mod validate;
