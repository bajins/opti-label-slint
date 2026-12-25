//! P3b 标签渲染与 PDF 导出。
//!
//! 本 crate 只承载打印域的纯逻辑与渲染管线：字体发现与 hmtx 度量（`fonts`）、
//! 文本排版与 glyph run（`text`）、JS 表达式求值（`expression`）、条码格式/校验位/
//! 编码与位图（`barcode`）、两种坐标模式的渲染 plan（`render`）、tiny-skia 光栅后端
//! （`raster`）、printpdf 文档后端（`pdf`）、pdfium/resvg 光源（`source`）与预览
//! （`preview`）。
//!
//! 依赖边界：只允许依赖 `ol-core`（错误类型、Java 兼容语义、打印指令域模型）与渲染所需
//! 第三方库，不依赖 Slint 与 Windows UI；依赖按模块落地进度逐步引入。
//! 字体/图片/PDF 解析失败以 `Result`/`Option` 返回并记录警告，不得中断整份模板渲染。
//!
//! 当前 P3b 进行中：`fonts`、`text`、`expression`、`barcode`（格式/校验位/文字分段/
//! 一维与矩阵编码/位图渲染）、`render`（plan 数据模型/Graphics 分页/组件分组/LegacyPdf
//! 分页布局/组件绘制项与数据绑定）、`raster`（tiny-skia 图元/位图/文本旋转与粗斜体）、
//! `pdf`（printpdf 页面/旋转/字体嵌入/形状/图片 XObject/结构摘要）与 `source`
//! （usvg/resvg SVG 光源、pdfium 动态绑定 PDF 逐页光栅化）已实现，其余子模块由后续
//! 任务逐步落地。

pub mod barcode;
pub mod expression;
pub mod fonts;
pub mod pdf;
pub mod preview;
pub mod raster;
pub mod render;
pub mod source;
pub mod text;
