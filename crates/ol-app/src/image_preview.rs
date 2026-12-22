//! 图片预览的缩放与平移状态：与 Slint `ImagePreviewDialog` 的显示坐标模型保持一致。
//!
//! 设计意图：预览区以视口中心为原点，图片按 [`fit_scale`] 做 contain 适配后再乘以缩放
//! 倍率；缩放以光标为中心保持光标下的图像点不动，偏移按当前缩放倍数钳制在图像边界内
//! （1 倍时偏移恒为 0，与源 Java 实现一致）。

/// 最小缩放倍率（contain 初始态，不允许缩小到留黑边）。
pub const MIN_ZOOM: f32 = 1.0;

/// 最大缩放倍率。
pub const MAX_ZOOM: f32 = 5.0;

/// 滚轮缩放步进倍率（Slint 界面按相同步进发起请求，Rust 侧保留契约常量供校验）。
#[cfg_attr(not(test), expect(dead_code, reason = "P1 公开契约，供后续阶段使用"))]
pub const ZOOM_STEP: f32 = 1.15;

/// 计算 contain 适配的基础缩放：视口宽 85% / 高 78% 内完整显示，小图不放大（上限 1.0）。
///
/// 形参 `view`：视口宽高（像素）；
/// 形参 `image`：原始图片宽高（像素）。
pub fn fit_scale(view: (f32, f32), image: (f32, f32)) -> f32 {
    if image.0 <= 0.0 || image.1 <= 0.0 {
        return MIN_ZOOM;
    }
    (view.0 * 0.85 / image.0)
        .min(view.1 * 0.78 / image.1)
        .min(1.0)
}

/// 图片预览的缩放与平移状态。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PreviewState {
    /// 当前缩放倍率，范围 1.0..=5.0。
    pub zoom: f32,
    /// 图片中心相对视口中心的横向偏移（逻辑像素）。
    pub offset_x: f32,
    /// 图片中心相对视口中心的纵向偏移（逻辑像素）。
    pub offset_y: f32,
}

impl Default for PreviewState {
    fn default() -> Self {
        Self::new()
    }
}

impl PreviewState {
    /// 创建初始预览状态：1 倍缩放、无偏移。
    pub fn new() -> Self {
        Self {
            zoom: MIN_ZOOM,
            offset_x: 0.0,
            offset_y: 0.0,
        }
    }

    /// 按倍率缩放，保持光标下的图像点不动，并钳制缩放范围与偏移。
    ///
    /// 形参 `factor`：缩放倍率（大于 1 放大，小于 1 缩小）；
    /// 形参 `cursor`：光标在视口内的坐标（像素）；
    /// 形参 `view`：视口宽高（像素）；
    /// 形参 `image`：原始图片宽高（像素）。
    pub fn zoom_by(
        &mut self,
        factor: f32,
        cursor: (f32, f32),
        view: (f32, f32),
        image: (f32, f32),
    ) {
        let new_zoom = (self.zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        if new_zoom == self.zoom {
            return;
        }
        // 以视口中心为原点换算光标位置：光标下的图像点保持不变要求
        // 偏移按 `光标 + (旧偏移 - 光标) * 缩放比` 变换。
        let ratio = new_zoom / self.zoom;
        let center_x = cursor.0 - view.0 / 2.0;
        let center_y = cursor.1 - view.1 / 2.0;
        self.offset_x = center_x + (self.offset_x - center_x) * ratio;
        self.offset_y = center_y + (self.offset_y - center_y) * ratio;
        self.zoom = new_zoom;
        self.clamp_offset(view, image);
    }

    /// 按拖拽位移平移并钳制偏移。
    ///
    /// 形参 `dx`：横向位移（像素）；
    /// 形参 `dy`：纵向位移（像素）；
    /// 形参 `view`：视口宽高（像素）；
    /// 形参 `image`：原始图片宽高（像素）。
    pub fn pan_by(&mut self, dx: f32, dy: f32, view: (f32, f32), image: (f32, f32)) {
        self.offset_x += dx;
        self.offset_y += dy;
        self.clamp_offset(view, image);
    }

    /// 复位到初始态：1 倍缩放、偏移归零。
    pub fn reset(&mut self) {
        self.zoom = MIN_ZOOM;
        self.offset_x = 0.0;
        self.offset_y = 0.0;
    }

    /// 按当前缩放把偏移钳制在图像边界内。
    ///
    /// 可平移范围为 `±(zoom - 1) * 基础显示尺寸 / 2`：1 倍时范围为 0，即初始态不允许平移。
    ///
    /// 形参 `view`：视口宽高（像素）；
    /// 形参 `image`：原始图片宽高（像素）。
    pub fn clamp_offset(&mut self, view: (f32, f32), image: (f32, f32)) {
        let base = fit_scale(view, image);
        let max_x = ((self.zoom - 1.0) * image.0 * base / 2.0).max(0.0);
        let max_y = ((self.zoom - 1.0) * image.1 * base / 2.0).max(0.0);
        self.offset_x = self.offset_x.clamp(-max_x, max_x);
        self.offset_y = self.offset_y.clamp(-max_y, max_y);
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_ZOOM, MIN_ZOOM, PreviewState, ZOOM_STEP, fit_scale};

    /// 测试用视口尺寸。
    const VIEW: (f32, f32) = (1000.0, 800.0);

    /// 断言两个浮点数在容差内相等。
    fn assert_close(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() < 1e-3,
            "期望 {expected}，实际 {actual}"
        );
    }

    /// 计算光标下的图像点（相对图片中心的像素坐标）。
    fn image_point(state: &PreviewState, cursor: (f32, f32), image: (f32, f32)) -> (f32, f32) {
        let scale = fit_scale(VIEW, image) * state.zoom;
        (
            (cursor.0 - VIEW.0 / 2.0 - state.offset_x) / scale,
            (cursor.1 - VIEW.1 / 2.0 - state.offset_y) / scale,
        )
    }

    #[test]
    fn should_fit_image_contain_within_85_percent_by_78_percent_and_cap_small() {
        assert_close(fit_scale(VIEW, (1000.0, 1000.0)), 0.624);
        assert_close(fit_scale(VIEW, (200.0, 100.0)), 1.0);
        // 竖图：高度受限，800 * 0.78 / 1200 = 0.52。
        assert_close(fit_scale(VIEW, (800.0, 1200.0)), 0.52);
        assert_eq!(ZOOM_STEP, 1.15);
        assert_eq!(MIN_ZOOM, 1.0);
        assert_eq!(MAX_ZOOM, 5.0);
    }

    #[test]
    fn should_clamp_zoom_between_one_and_five() {
        let mut state = PreviewState::new();
        assert_eq!(state.zoom, 1.0);
        assert_eq!(state.offset_x, 0.0);
        assert_eq!(state.offset_y, 0.0);

        state.zoom_by(10.0, (500.0, 400.0), VIEW, (1000.0, 1000.0));
        assert_eq!(state.zoom, 5.0);

        state.zoom_by(0.01, (500.0, 400.0), VIEW, (1000.0, 1000.0));
        assert_eq!(state.zoom, 1.0);
    }

    #[test]
    fn should_zoom_around_cursor_and_reset_on_double_click() {
        let image = (1000.0, 1000.0);
        let cursor = (700.0, 300.0);
        let mut state = PreviewState::new();

        let before = image_point(&state, cursor, image);
        state.zoom_by(ZOOM_STEP, cursor, VIEW, image);
        assert_eq!(state.zoom, ZOOM_STEP);
        let after = image_point(&state, cursor, image);
        assert!((before.0 - after.0).abs() < 0.01, "{before:?} != {after:?}");
        assert!((before.1 - after.1).abs() < 0.01, "{before:?} != {after:?}");

        state.zoom_by(ZOOM_STEP, cursor, VIEW, image);
        assert!(state.zoom > ZOOM_STEP);
        state.reset();
        assert_eq!(state.zoom, 1.0);
        assert_eq!(state.offset_x, 0.0);
        assert_eq!(state.offset_y, 0.0);
    }

    #[test]
    fn should_clamp_pan_within_bounds() {
        let image = (1000.0, 1000.0);
        let mut state = PreviewState::new();

        // 1 倍缩放时偏移恒为 0。
        state.pan_by(200.0, -150.0, VIEW, image);
        assert_eq!(state.offset_x, 0.0);
        assert_eq!(state.offset_y, 0.0);

        state.zoom_by(2.0, (VIEW.0 / 2.0, VIEW.1 / 2.0), VIEW, image);
        assert_eq!(state.zoom, 2.0);
        let base = fit_scale(VIEW, image);
        let max_x = (state.zoom - 1.0) * image.0 * base / 2.0;
        let max_y = (state.zoom - 1.0) * image.1 * base / 2.0;

        state.pan_by(100_000.0, 100_000.0, VIEW, image);
        assert_close(state.offset_x, max_x);
        assert_close(state.offset_y, max_y);

        state.pan_by(-200_000.0, -200_000.0, VIEW, image);
        assert_close(state.offset_x, -max_x);
        assert_close(state.offset_y, -max_y);
    }
}
