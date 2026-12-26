//! SVG 光源：`usvg` 解析 + `resvg` 渲染到 `tiny-skia` 画布。
//!
//! 画布固定为白底（与源 `SvgRenderStrategy` 把 SVG 合成到白底一致），并把 SVG 内在尺寸
//! 拉伸到调用方请求的像素尺寸：两轴独立缩放，宽高比不一致时拉伸而非留白。
//! 文字由系统字体库解析（`usvg::FontdbResolver::system`，惰性加载一次并在进程内复用，
//! 与源 SVG Salamander 使用系统字体一致）；字体缺失时 `<text>` 不渲染，不报错。
//! 图片 `<image>` 只允许 `data:` URI：`resolve_string` 恒返回 `None`，不读取 SVG 给出的
//! 本地文件路径、不发网络请求（源 SVG Salamander 在流式加载下忽略相对 href，但允许绝对
//! `file:`/http(s) href，属于需要签收的差异，见 parity）。
//!
//! 目标尺寸上限 10000×10000（单图最多 1 亿像素），零尺寸或超限返回 `SVG 渲染失败`；
//! 解析错误返回 `SVG 解析失败: {msg}`；任何路径都不 panic。

use std::sync::OnceLock;

use image::RgbaImage;
use ol_core::error::AppError;
use resvg::usvg;
use tiny_skia::{Color, Pixmap, Transform};
use tracing::debug;

/// 单边像素上限（宽高各自）。
const MAX_SVG_DIMENSION: u32 = 10_000;

/// 统一的渲染失败文案（尺寸非法/画布分配失败/内在尺寸非法等）。
const RENDER_FAILED: &str = "SVG 渲染失败";

/// 进程级系统字体解析器：`FontdbResolver` 内部惰性加载系统字体，首次渲染文字时加载一次。
static FONT_RESOLVER: OnceLock<usvg::FontdbResolver> = OnceLock::new();

/// 加载 SVG 解析树（系统字体解析器 + 仅 data URI 的图片解析器）。
///
/// 形参 `svg`：SVG 文件字节（UTF-8 文本或 svgz）。
fn load_tree(svg: &[u8]) -> Result<usvg::Tree, AppError> {
    let resolver = FONT_RESOLVER.get_or_init(usvg::FontdbResolver::system);
    // 仅保留 data URI 图片解析：默认 string 解析器会把 href 当作路径读取本地文件
    // （绝对路径/CWD 相对路径），使纯函数具备文件系统副作用；此处一律拒绝。
    let image_href = usvg::ImageHrefResolver {
        resolve_data: usvg::ImageHrefResolver::default_data_resolver(),
        resolve_string: Box::new(|_, _, _| None),
    };
    let resolvers = usvg::Resolvers {
        image_href,
        font: resolver,
    };
    usvg::Tree::from_data(svg, &usvg::Options::default(), &resolvers)
        .map_err(|error| AppError::internal(format!("SVG 解析失败: {error}")))
}

/// 把 SVG 字节光栅化为 RGBA 图像。
///
/// SVG 解析成功后按内在尺寸（`width`/`height` 或 `viewBox`，缺省 100×100px）两轴独立
/// 拉伸到请求像素尺寸；背景填充不透明白色。
///
/// 形参 `svg`：SVG 文件字节（UTF-8 文本或 svgz）；
/// 形参 `width_px`：目标画布宽度（像素，1..=10000）；
/// 形参 `height_px`：目标画布高度（像素，1..=10000）。
pub fn rasterize_svg(svg: &[u8], width_px: u32, height_px: u32) -> Result<RgbaImage, AppError> {
    validate_dimensions(width_px, height_px)?;
    let tree = load_tree(svg)?;
    render_tree(&tree, width_px, height_px)
}

/// 把 SVG 字节按内在尺寸光栅化为 RGBA 图像，内在尺寸无效时逐轴回退到给定像素尺寸。
///
/// SVG 只解析一次（内在尺寸与渲染复用同一棵树）。内在尺寸非有限、非正或取整后超过
/// [`MAX_SVG_DIMENSION`] 时，该轴使用回退尺寸。
///
/// 形参 `svg`：SVG 文件字节（UTF-8 文本或 svgz）；
/// 形参 `fallback_width_px`：宽度回退尺寸（像素，1..=10000）；
/// 形参 `fallback_height_px`：高度回退尺寸（像素，1..=10000）。
pub fn rasterize_svg_with_fallback(
    svg: &[u8],
    fallback_width_px: u32,
    fallback_height_px: u32,
) -> Result<RgbaImage, AppError> {
    let tree = load_tree(svg)?;
    let size = tree.size();
    let width_px = target_dimension(size.width(), fallback_width_px);
    let height_px = target_dimension(size.height(), fallback_height_px);
    validate_dimensions(width_px, height_px)?;
    render_tree(&tree, width_px, height_px)
}

/// 按目标像素尺寸渲染已解析的 SVG 树；调用方已保证尺寸合法。
///
/// 形参 `tree`：已解析的 SVG 树；
/// 形参 `width_px`：目标画布宽度（像素）；
/// 形参 `height_px`：目标画布高度（像素）。
fn render_tree(tree: &usvg::Tree, width_px: u32, height_px: u32) -> Result<RgbaImage, AppError> {
    let size = tree.size();
    let (source_width, source_height) = (size.width(), size.height());
    if !source_width.is_finite()
        || !source_height.is_finite()
        || source_width <= 0.0
        || source_height <= 0.0
    {
        debug!("SVG 内在尺寸非法：{source_width}×{source_height}");
        return Err(AppError::internal(RENDER_FAILED));
    }

    let mut pixmap = Pixmap::new(width_px, height_px).ok_or_else(|| {
        debug!("SVG 画布分配失败：{width_px}×{height_px}");
        AppError::internal(RENDER_FAILED)
    })?;
    pixmap.fill(Color::WHITE);
    let transform = Transform::from_scale(
        width_px as f32 / source_width,
        height_px as f32 / source_height,
    );
    resvg::render(tree, transform, &mut pixmap.as_mut());

    let data = pixmap.take_demultiplied();
    RgbaImage::from_raw(width_px, height_px, data).ok_or_else(|| {
        debug!("SVG 画布缓冲尺寸不一致：{width_px}×{height_px}");
        AppError::internal(RENDER_FAILED)
    })
}

/// 选取单轴目标尺寸：内在尺寸有限、为正且取整不超过上限时使用，否则回退。
///
/// 形参 `value`：SVG 内在宽或高（像素，浮点）；
/// 形参 `fallback`：无效时的回退尺寸（像素）。
fn target_dimension(value: f32, fallback: u32) -> u32 {
    if !value.is_finite() || value <= 0.0 {
        return fallback;
    }
    let rounded = value.round();
    if rounded < 1.0 || rounded > MAX_SVG_DIMENSION as f32 {
        return fallback;
    }
    rounded as u32
}

/// 校验目标画布尺寸：必须非零且不超过 [`MAX_SVG_DIMENSION`]。
///
/// 形参 `width_px`/`height_px`：请求的目标像素尺寸。
fn validate_dimensions(width_px: u32, height_px: u32) -> Result<(), AppError> {
    if width_px == 0 || height_px == 0 {
        debug!("SVG 目标尺寸为零：{width_px}×{height_px}");
        return Err(AppError::internal(RENDER_FAILED));
    }
    if width_px > MAX_SVG_DIMENSION || height_px > MAX_SVG_DIMENSION {
        debug!(
            "SVG 目标尺寸超过上限 {MAX_SVG_DIMENSION}×{MAX_SVG_DIMENSION}：{width_px}×{height_px}"
        );
        return Err(AppError::internal(RENDER_FAILED));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 零尺寸与超过 10000 的尺寸都返回统一的渲染失败文案。
    #[test]
    fn should_reject_invalid_canvas_dimensions() {
        for (width, height) in [(0, 1), (1, 0), (10_001, 1), (1, 10_001)] {
            let error = validate_dimensions(width, height).expect_err("尺寸必须非法");
            assert_eq!(error.to_string(), RENDER_FAILED);
        }
        validate_dimensions(1, 1).expect("1×1 合法");
        validate_dimensions(MAX_SVG_DIMENSION, MAX_SVG_DIMENSION).expect("上限本身合法");
    }

    /// 矩形样例：白底、缩放尺寸与颜色；同一输入两次渲染一致。
    #[test]
    fn should_render_rect_and_scale_to_target() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="50"><rect x="10" y="10" width="40" height="20" fill="#e02020"/></svg>"##;
        let image = rasterize_svg(svg, 100, 50).expect("矩形渲染");
        assert_eq!(image.dimensions(), (100, 50));
        assert_eq!(image.get_pixel(0, 0).0, [255, 255, 255, 255]);
        let pixel = image.get_pixel(20, 15).0;
        assert!(pixel[0] > 200 && pixel[1] < 80, "矩形内部颜色：{pixel:?}");

        let scaled = rasterize_svg(svg, 200, 100).expect("缩放渲染");
        assert_eq!(scaled.dimensions(), (200, 100));
        let pixel = scaled.get_pixel(40, 30).0;
        assert!(pixel[0] > 200 && pixel[1] < 80, "缩放后内部颜色：{pixel:?}");

        let again = rasterize_svg(svg, 100, 50).expect("重复渲染");
        assert_eq!(again.as_raw(), image.as_raw());
    }

    /// 内在尺寸有效时按自身尺寸渲染，无效/超上限时回退调用方尺寸；坏 XML 返回解析错误。
    #[test]
    fn should_rasterize_with_intrinsic_or_fallback_size() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="50"><rect width="10" height="10" fill="#000000"/></svg>"##;
        let image = rasterize_svg_with_fallback(svg, 595, 842).expect("按内在尺寸渲染");
        assert_eq!(image.dimensions(), (100, 50));
        assert_eq!(image.get_pixel(50, 40).0, [255, 255, 255, 255]);

        let oversized = br##"<svg xmlns="http://www.w3.org/2000/svg" width="99999" height="99999"><rect width="10" height="10" fill="#000000"/></svg>"##;
        let image = rasterize_svg_with_fallback(oversized, 595, 842).expect("回退尺寸渲染");
        assert_eq!(image.dimensions(), (595, 842));

        let error =
            rasterize_svg_with_fallback(b"<svg><rect", 595, 842).expect_err("坏 XML 应报错");
        assert!(error.to_string().starts_with("SVG 解析失败: "));
    }

    /// 目标尺寸：有限正数且取整不超过上限时取自身尺寸，否则逐轴回退。
    #[test]
    fn should_choose_intrinsic_or_fallback_dimension() {
        assert_eq!(target_dimension(100.4, 595), 100);
        assert_eq!(target_dimension(100.6, 595), 101);
        assert_eq!(target_dimension(10_000.0, 595), 10_000);
        assert_eq!(target_dimension(10_000.6, 595), 595);
        assert_eq!(target_dimension(0.0, 595), 595);
        assert_eq!(target_dimension(0.2, 595), 595);
        assert_eq!(target_dimension(-5.0, 842), 842);
        assert_eq!(target_dimension(f32::NAN, 842), 842);
        assert_eq!(target_dimension(f32::INFINITY, 842), 842);
    }

    /// 坏 XML 与非 UTF-8 字节均返回带底层信息的解析错误。
    #[test]
    fn should_report_parse_error_with_message() {
        let error = rasterize_svg(b"<svg><rect", 10, 10).expect_err("坏 XML");
        let message = error.to_string();
        assert!(message.starts_with("SVG 解析失败: "), "错误文案：{message}");
        assert!(message.len() > "SVG 解析失败: ".len());

        let error = rasterize_svg(&[0xff, 0xfe], 10, 10).expect_err("非 UTF-8");
        assert!(error.to_string().starts_with("SVG 解析失败: "));
    }
}
