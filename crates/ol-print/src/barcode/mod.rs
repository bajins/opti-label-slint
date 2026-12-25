//! 条码格式、校验位、文字分段、编码与位图渲染。
//!
//! 负责码制名称映射与旋转归一化（`format`）、EAN/UPC 校验位补全与文字分段布局
//! （`text_layout`）、一维/矩阵码编码（含源项目依赖库缺失码制的自实现）以及带文字带的
//! 条码位图生成。编码与位图渲染见后续任务。

mod format;
mod text_layout;

pub use format::{BarcodeFormat, normalize_rotation};
pub use text_layout::{SegmentAlign, TextSegment, complete_code_text, layout_text};
