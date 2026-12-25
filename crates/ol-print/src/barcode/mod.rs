//! 条码格式、校验位、文字分段、编码与位图渲染。
//!
//! 负责码制名称映射与旋转归一化（`format`）、EAN/UPC 校验位补全与文字分段布局
//! （`text_layout`）、一维/矩阵码编码（`encode`，含源项目依赖库缺失码制的自实现
//! `missing`）以及带文字带的条码位图生成（`render`）。

mod encode;
mod format;
mod missing;
mod render;
mod text_layout;

pub use encode::{
    BitMatrix, FourState, FourStateBars, LinearPattern, PostnetBar, encode_linear,
    encode_linear_pattern, encode_matrix,
};
pub use format::{BarcodeFormat, normalize_rotation};
pub(crate) use render::resolve_text_font;
pub use render::{BarcodeImage, RenderedTextSegment, render_barcode, render_matrix_image};
pub use text_layout::{SegmentAlign, TextSegment, complete_code_text, layout_text};
