//! pdfium / resvg 光源。
//!
//! 提供把 SVG 字节光栅化为 RGBA 图像、把 PDF 字节按 DPI 逐页光栅化的纯函数：
//! SVG 经 `usvg` 解析、`resvg` 渲染到 `tiny-skia` 画布；PDF 经 `pdfium-render`
//! 动态绑定 pdfium 动态库后逐页渲染。两个入口都校验尺寸/页数上限，失败统一返回
//! [`ol_core::error::AppError`]；pdfium 动态库缺失或绑定失败时返回错误而不得 panic。
//!
//! 绑定生命周期：pdfium 的全局绑定在进程内只能初始化一次，本模块用进程级实例缓存
//! 复用首次成功绑定，进程结束前不卸载动态库（避免渲染中 DLL 被卸载）。
//! 实现见 `svg`/`pdf`/`pdfium` 子模块。

mod pdf;
mod pdfium;
mod svg;

pub use pdf::rasterize_pdf;
pub use pdf::rasterize_pdf_visit;
pub use svg::rasterize_svg;
pub use svg::rasterize_svg_with_fallback;
