//! pdfium / resvg 光源。
//!
//! 提供把 SVG 字节光栅化为 RGBA 图像、把 PDF 字节按 DPI 逐页光栅化的纯函数；
//! pdfium 动态库缺失或绑定失败时返回 `AppError` 而不得 panic。
//! 实现见后续任务。
