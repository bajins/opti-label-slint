//! 打印模板解码：XML/JSON/YAML 三解码器与格式注册表的统一入口。
//!
//! 核心逻辑：每个解码器把外部文本解析为 [`PrintPanel`]；解析失败返回 `None`，
//! 由调用方在分发边界转为 `AppError` 或按模板格式降级。
//! 设计意图：本模块只做格式解析与源 Java 默认值对齐，不承载渲染或指令生成逻辑；
//! 各解码器文件相互独立，格式注册表只负责按显式格式名分派，不替调用方嗅探内容。

pub mod json;
pub mod registry;
pub mod xml;
pub mod yaml;

pub use json::decode_json;
pub use json::try_decode_json;
pub use registry::TemplateFormat;
pub use registry::decode_by_name;
pub use registry::is_registered_format;
pub use registry::sniff;
pub use xml::decode_xml;
pub use xml::decode_xml_bytes;
pub use xml::px_to_mm;
pub use yaml::MAX_ALIASES;
pub use yaml::count_alias_tokens;
pub use yaml::decode_yaml;
