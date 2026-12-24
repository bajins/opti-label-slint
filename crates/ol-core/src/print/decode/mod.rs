//! 打印模板解码：XML/JSON/YAML 三解码器的统一入口。
//!
//! 核心逻辑：每个解码器把外部文本解析为 [`PrintPanel`]；解析失败返回 `None`，
//! 由调用方在分发边界转为 `AppError` 或按模板格式降级。
//! 设计意图：本模块只做格式解析与源 Java 默认值对齐，不承载渲染或指令生成逻辑；
//! JSON/YAML 解码器与格式注册表随后追加到本模块，各解码器文件相互独立。

pub mod xml;

pub use xml::decode_xml;
pub use xml::decode_xml_bytes;
pub use xml::px_to_mm;
