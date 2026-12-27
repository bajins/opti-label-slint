//! P3b 标签渲染与 PDF 导出。
//!
//! 本 crate 只承载打印域的纯逻辑与渲染管线：字体发现与 hmtx 度量（`fonts`）、
//! 文本排版与 glyph run（`text`）、JS 表达式求值（`expression`）、条码格式/校验位/
//! 编码与位图（`barcode`）、两种坐标模式的渲染 plan（`render`）、tiny-skia 光栅后端
//! （`raster`）、printpdf 文档后端（`pdf`）、pdfium/resvg 光源（`source`）与预览
//! （`preview`）。
//!
//! P5 追加设备发现核心（`discovery`）：对端模型与注册表、UDP 组播报文编解码与心跳、
//! Gossip/SWIM 纯状态机与 TCP/UDP Provider；mDNS 与服务编排由后续任务装配。
//!
//! 依赖边界：只允许依赖 `ol-core`（错误类型、Java 兼容语义、打印指令域模型）与渲染所需
//! 第三方库，不依赖 Slint 与 Windows UI。
//! 字体/图片/PDF 解析失败以 `Result`/`Option` 返回并记录警告，不得中断整份模板渲染。
//!
//! P3b 已实现全部子模块：字体与 hmtx 度量、文本排版、JS 表达式、条码（格式/校验位/
//! 文字分段/一维与矩阵编码/位图）、渲染 plan（Graphics 分页/组件分组/LegacyPdf 分页/
//! 组件绘制项与数据绑定）、tiny-skia 光栅、printpdf PDF、usvg/resvg SVG 光源、
//! pdfium 动态绑定 PDF 光栅化与预览（两种坐标模式 + 首页光栅）。

pub mod barcode;
pub mod discovery;
pub mod engine;
pub mod expression;
pub mod fonts;
pub mod pdf;
pub mod preview;
pub mod raster;
pub mod render;
pub mod source;
pub mod text;
