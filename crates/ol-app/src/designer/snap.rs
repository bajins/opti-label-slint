//! 设计器移动吸附：按移动盒与目标盒（其他组件 + 纸张）外缘的 8 种组合求 mm 修正。
//!
//! 核心逻辑：对齐源 `SnapGuide` 的纯函数部分——阈值 10 视觉 px 按 `10/(MM_TO_PX×zoom)`
//! 换算为毫米域；每根轴只比较两盒的左/右（或上/下）外缘 4 种组合，绝对差在阈值内且
//! 严格小于当前最优者替换；绝对差相同保留先遍历到的候选（目标列表顺序优先、纸张最后）。
//! 命中轴返回目标线位置用于绘制参考线；未命中轴修正为 0。
//!
//! 设计意图：拖动中只调用本函数画参考线与计算修正，落位与 Ctrl 禁用吸附由画布交互
//! 状态机负责；本模块不依赖 Slint，可独立单测。

use crate::designer::geometry::{Bounds, px_to_mm};

/// 吸附阈值（视觉像素），对齐源 `SnapGuide.THRESHOLD_PX`。
pub const SNAP_THRESHOLD_PX: f32 = 10.0;

/// 参考线所在轴：垂直参考线固定 x、水平参考线固定 y。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Axis {
    /// 垂直参考线（位置为 x，跨纸张全高）。
    Vertical,
    /// 水平参考线（位置为 y，跨纸张全宽）。
    Horizontal,
}

/// 一条吸附参考线：轴 + 目标线位置（纸张内毫米）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Guide {
    /// 参考线所在轴。
    pub axis: Axis,
    /// 命中的目标线位置（纸张内毫米）。
    pub position_mm: f32,
}

/// 吸附结果：两轴修正量（毫米）与命中的参考线。
#[derive(Debug, Clone, PartialEq)]
pub struct SnapResult {
    /// 水平修正量（毫米，无吸附为 0）。
    pub dx: f32,
    /// 垂直修正量（毫米，无吸附为 0）。
    pub dy: f32,
    /// 参考线列表，顺序为垂直参考线、水平参考线；未命中的轴不出现。
    pub guides: Vec<Guide>,
}

impl SnapResult {
    /// 无吸附结果（修正 0、无参考线）。
    pub fn none() -> Self {
        Self {
            dx: 0.0,
            dy: 0.0,
            guides: Vec::new(),
        }
    }
}

/// 计算移动盒的吸附修正与参考线。
///
/// 对齐源 `SnapGuide.computeSnap`：阈值按 `threshold_px/(MM_TO_PX×zoom)` 换算到毫米域；
/// 每个目标（`targets` 顺序在前、纸张最后）按外缘 8 组合提交候选——水平轴为
/// `目标左/右 → 移动盒左/右` 4 组、垂直轴为 `目标上/下 → 移动盒上/下` 4 组；每轴保留
/// 绝对差最小且不超过阈值者，绝对差相同保留先提交的候选。纸张以自身坐标系
/// `(0,0,w,h)` 参与。Ctrl 禁用吸附与被拖拽组件排除由调用方处理（`targets` 不得包含
/// 正在移动的组件）。
///
/// 形参 `moving`：移动后的视觉盒（毫米）；
/// 形参 `targets`：其他组件的视觉盒（毫米，按模型顺序）；
/// 形参 `paper`：纸张宽高（毫米）；
/// 形参 `zoom`：画布缩放倍数（非正/非有限时返回无吸附）；
/// 形参 `threshold_px`：吸附阈值（视觉像素）。
pub fn compute_snap(
    moving: Bounds,
    targets: &[Bounds],
    paper: (f32, f32),
    zoom: f32,
    threshold_px: f32,
) -> SnapResult {
    if !zoom.is_finite() || zoom <= 0.0 {
        return SnapResult::none();
    }
    let threshold_mm = px_to_mm(threshold_px, zoom);
    if !threshold_mm.is_finite() || threshold_mm < 0.0 {
        return SnapResult::none();
    }
    let mut horizontal = AxisSnap::new();
    let mut vertical = AxisSnap::new();
    for target in targets {
        accumulate(
            *target,
            moving,
            threshold_mm,
            &mut horizontal,
            &mut vertical,
        );
    }
    // 纸张最后参与：同轴同差值时其他组件优先（源遍历顺序）。
    accumulate(
        Bounds::new(0.0, 0.0, paper.0, paper.1),
        moving,
        threshold_mm,
        &mut horizontal,
        &mut vertical,
    );
    let mut guides = Vec::with_capacity(2);
    if let Some(position_mm) = horizontal.guide_mm {
        guides.push(Guide {
            axis: Axis::Vertical,
            position_mm,
        });
    }
    if let Some(position_mm) = vertical.guide_mm {
        guides.push(Guide {
            axis: Axis::Horizontal,
            position_mm,
        });
    }
    SnapResult {
        dx: horizontal.delta,
        dy: vertical.delta,
        guides,
    }
}

/// 单轴最优候选。
struct AxisSnap {
    /// 当前最优修正量（毫米）。
    delta: f32,
    /// 当前最优绝对差（毫米），无候选时为无穷大。
    best_abs: f32,
    /// 当前最优候选命中的目标线位置（毫米）。
    guide_mm: Option<f32>,
}

impl AxisSnap {
    /// 构造无候选的累加器。
    fn new() -> Self {
        Self {
            delta: 0.0,
            best_abs: f32::INFINITY,
            guide_mm: None,
        }
    }

    /// 提交一个候选：绝对差在阈值内且严格小于当前最优时替换。
    ///
    /// 形参 `diff`：候选修正量 = 目标线 - 移动盒对应缘（毫米）；
    /// 形参 `target_line_mm`：该候选命中的目标线位置（毫米）；
    /// 形参 `threshold_mm`：吸附阈值（毫米）。
    fn offer(&mut self, diff: f32, target_line_mm: f32, threshold_mm: f32) {
        let abs = diff.abs();
        if abs <= threshold_mm && abs < self.best_abs {
            self.best_abs = abs;
            self.delta = diff;
            self.guide_mm = Some(target_line_mm);
        }
    }
}

/// 累加一个目标盒外缘的 8 组合候选。
///
/// 形参 `target`：目标盒（毫米）；
/// 形参 `moving`：移动盒（毫米）；
/// 形参 `threshold_mm`：吸附阈值（毫米）；
/// 形参 `horizontal`：水平轴累加器；
/// 形参 `vertical`：垂直轴累加器。
fn accumulate(
    target: Bounds,
    moving: Bounds,
    threshold_mm: f32,
    horizontal: &mut AxisSnap,
    vertical: &mut AxisSnap,
) {
    let target_left = target.left;
    let target_top = target.top;
    let target_right = target.right();
    let target_bottom = target.bottom();
    let moving_left = moving.left;
    let moving_top = moving.top;
    let moving_right = moving.right();
    let moving_bottom = moving.bottom();
    // 水平：目标左/右缘 → 移动盒左/右缘（差值 = 目标线 - 移动线）。
    horizontal.offer(target_left - moving_left, target_left, threshold_mm);
    horizontal.offer(target_right - moving_left, target_right, threshold_mm);
    horizontal.offer(target_right - moving_right, target_right, threshold_mm);
    horizontal.offer(target_left - moving_right, target_left, threshold_mm);
    // 垂直：目标上/下缘 → 移动盒上/下缘。
    vertical.offer(target_top - moving_top, target_top, threshold_mm);
    vertical.offer(target_bottom - moving_top, target_bottom, threshold_mm);
    vertical.offer(target_bottom - moving_bottom, target_bottom, threshold_mm);
    vertical.offer(target_top - moving_bottom, target_top, threshold_mm);
}

#[cfg(test)]
mod tests {
    use crate::designer::geometry::{Bounds, MM_TO_PX, mm_to_px, visual_bounds_at};

    use super::{Axis, SNAP_THRESHOLD_PX, SnapResult, compute_snap};

    /// 吸附修正/参考线断言容差。
    const EPS: f32 = 1e-5;

    /// 断言两个浮点值足够接近。
    ///
    /// 形参 `actual`：实际值；
    /// 形参 `expected`：期望值；
    /// 形参 `context`：断言上下文。
    fn assert_close(actual: f32, expected: f32, context: &str) {
        assert!(
            (actual - expected).abs() <= EPS,
            "{context}: 期望 {expected}，实际 {actual}"
        );
    }

    /// 源 SnapGuideTest 的固定目标盒：20×20 位于 (0,0)。
    fn other() -> Bounds {
        Bounds::new(0.0, 0.0, 20.0, 20.0)
    }

    /// 源 SnapGuideTest 的固定移动盒：30×10 位于 (10,10)。
    fn moving() -> Bounds {
        Bounds::new(10.0, 10.0, 30.0, 10.0)
    }

    /// 计算单目标 + 纸 60×40 场景下的吸附。
    ///
    /// 形参 `moving`：移动后视觉盒；
    /// 形参 `zoom`：画布缩放倍数；
    /// 形参 `threshold_px`：吸附阈值（视觉像素）。
    fn snap_with_other(moving: Bounds, zoom: f32, threshold_px: f32) -> SnapResult {
        compute_snap(moving, &[other()], (60.0, 40.0), zoom, threshold_px)
    }

    #[test]
    fn should_expose_source_threshold() {
        assert_eq!(SNAP_THRESHOLD_PX, 10.0);
    }

    #[test]
    fn should_snap_eight_outer_edge_combinations() {
        // 逐项移植源 SnapGuideTest：每例仅一个方向的组合落入阈值。
        let cases = [
            (-9.0_f32, 0.0_f32, -1.0_f32, 0.0_f32),
            (9.0, 0.0, 1.0, 0.0),
            (-19.0, 0.0, -1.0, 0.0),
            (-38.5, 0.0, -1.5, 0.0),
            (0.0, -9.0, 0.0, -1.0),
            (0.0, 9.0, 0.0, 1.0),
            (0.0, 1.0, 0.0, -1.0),
            (0.0, -19.0, 0.0, -1.0),
        ];
        for (dx, dy, expected_dx, expected_dy) in cases {
            let moving = Bounds::new(moving().left + dx, moving().top + dy, 30.0, 10.0);
            let result = snap_with_other(moving, 1.0, SNAP_THRESHOLD_PX);
            assert_close(result.dx, expected_dx, &format!("dx 输入 ({dx},{dy})"));
            assert_close(result.dy, expected_dy, &format!("dy 输入 ({dx},{dy})"));
        }
    }

    #[test]
    fn should_snap_rotated_moving_by_visual_box() {
        // 30×10 rotate=90 → 视觉盒 10×30@(20,0)；视觉上缘 -1 与目标上缘 0 差 +1。
        let visual = visual_bounds_at(10.0, 10.0, 30, 10, 90);
        let moving = Bounds::new(visual.left, visual.top - 1.0, visual.width, visual.height);
        let result = snap_with_other(moving, 1.0, SNAP_THRESHOLD_PX);
        assert_close(result.dx, 0.0, "水平已对齐");
        assert_close(result.dy, 1.0, "垂直按视觉上缘吸附");
        assert_eq!(result.guides.len(), 2, "两轴均命中参考线");
        assert_eq!(
            result.guides[0],
            super::Guide {
                axis: Axis::Vertical,
                position_mm: 20.0,
            }
        );
        assert_eq!(
            result.guides[1],
            super::Guide {
                axis: Axis::Horizontal,
                position_mm: 0.0,
            }
        );
    }

    #[test]
    fn should_not_snap_when_diff_beyond_threshold() {
        // top=3 与目标上缘 0 差 3mm > zoom=1 阈值 2.6458mm。
        let result = snap_with_other(Bounds::new(10.0, 3.0, 30.0, 10.0), 1.0, SNAP_THRESHOLD_PX);
        assert_eq!((result.dx, result.dy), (0.0, 0.0));
        assert!(result.guides.is_empty());
    }

    #[test]
    fn should_scale_threshold_by_zoom() {
        // zoom=1 阈值 2.6458mm：差 1.5mm 吸附；zoom=2 阈值 1.3229mm：1.5mm 不吸附、1.0mm 吸附。
        let result = snap_with_other(Bounds::new(10.0, 1.5, 30.0, 10.0), 1.0, SNAP_THRESHOLD_PX);
        assert_close(result.dy, -1.5, "zoom=1 差 1.5mm");
        let result = snap_with_other(Bounds::new(10.0, 1.5, 30.0, 10.0), 2.0, SNAP_THRESHOLD_PX);
        assert_eq!(result.dy, 0.0, "zoom=2 差 1.5mm 超出阈值");
        let result = snap_with_other(Bounds::new(10.0, 1.0, 30.0, 10.0), 2.0, SNAP_THRESHOLD_PX);
        assert_close(result.dy, -1.0, "zoom=2 差 1.0mm 仍在阈值内");
    }

    #[test]
    fn should_snap_on_threshold_boundary() {
        // 令毫米阈值恰好为 1.0mm：差 1.0 命中（源 abs <= threshold），差 1.1 不命中。
        let threshold_px = MM_TO_PX;
        let result = snap_with_other(Bounds::new(10.0, 1.0, 30.0, 10.0), 1.0, threshold_px);
        assert_close(result.dy, -1.0, "阈值边界命中");
        let result = snap_with_other(Bounds::new(10.0, 1.1, 30.0, 10.0), 1.0, threshold_px);
        assert_eq!(result.dy, 0.0, "超过阈值不命中");
    }

    #[test]
    fn should_report_target_line_position_when_snapped() {
        // 与源 SnapGuideTest 一致：我右 59 接近纸右 60，水平参考线必须是目标线 60 而非移动缘 59；
        // 垂直方向移动盒底边与 goal 底边 20 已对齐，参考线为 20。
        let result = snap_with_other(Bounds::new(29.0, 10.0, 30.0, 10.0), 1.0, SNAP_THRESHOLD_PX);
        assert_close(result.dx, 1.0, "纸右→我右修正");
        assert_close(result.dy, 0.0, "垂直已对齐");
        assert_eq!(
            result.guides[0],
            super::Guide {
                axis: Axis::Vertical,
                position_mm: 60.0,
            }
        );
        assert_eq!(
            result.guides[1],
            super::Guide {
                axis: Axis::Horizontal,
                position_mm: 20.0,
            }
        );
    }

    #[test]
    fn should_snap_to_all_four_paper_edges() {
        // 仅纸张参与：四条边各取一个接近位置。
        let cases = [
            (Bounds::new(1.0, 15.0, 30.0, 10.0), -1.0_f32, 0.0_f32),
            (Bounds::new(29.0, 15.0, 30.0, 10.0), 1.0, 0.0),
            (Bounds::new(15.0, 1.0, 30.0, 10.0), 0.0, -1.0),
            (Bounds::new(15.0, 29.0, 30.0, 10.0), 0.0, 1.0),
        ];
        for (moving, expected_dx, expected_dy) in cases {
            let result = compute_snap(moving, &[], (60.0, 40.0), 1.0, SNAP_THRESHOLD_PX);
            assert_close(result.dx, expected_dx, "纸边水平修正");
            assert_close(result.dy, expected_dy, "纸边垂直修正");
            assert_eq!(result.guides.len(), 1, "仅命中一根轴");
        }
    }

    #[test]
    fn should_prefer_first_target_on_tie() {
        // A 右缘 41 与 B 左缘 9 对移动盒（left=10）绝对差同为 1mm：先遍历到的 A 胜出。
        let a = Bounds::new(0.0, 0.0, 41.0, 10.0);
        let b = Bounds::new(9.0, 20.0, 10.0, 10.0);
        let result = compute_snap(moving(), &[a, b], (60.0, 40.0), 1.0, SNAP_THRESHOLD_PX);
        assert_close(result.dx, 1.0, "先到的 A 胜出");
        assert_eq!(
            result.guides[0],
            super::Guide {
                axis: Axis::Vertical,
                position_mm: 41.0,
            }
        );
        let result = compute_snap(moving(), &[b, a], (60.0, 40.0), 1.0, SNAP_THRESHOLD_PX);
        assert_close(result.dx, -1.0, "反序后 B 胜出");
        assert_eq!(
            result.guides[0],
            super::Guide {
                axis: Axis::Vertical,
                position_mm: 9.0,
            }
        );
    }

    #[test]
    fn should_record_aligned_axes_as_zero_delta_guides() {
        // 已对齐：修正 0 仍记录参考线（拖动中显示对齐提示）。
        let result = compute_snap(
            Bounds::new(20.0, 10.0, 30.0, 10.0),
            &[other()],
            (60.0, 40.0),
            1.0,
            SNAP_THRESHOLD_PX,
        );
        assert_eq!((result.dx, result.dy), (0.0, 0.0));
        assert_eq!(result.guides.len(), 2);
    }

    #[test]
    fn should_return_none_when_no_candidate() {
        let result = compute_snap(
            Bounds::new(25.0, 15.0, 5.0, 5.0),
            &[],
            (60.0, 40.0),
            1.0,
            SNAP_THRESHOLD_PX,
        );
        assert_eq!((result.dx, result.dy), (0.0, 0.0));
        assert!(result.guides.is_empty());
    }

    #[test]
    fn should_reject_invalid_zoom_without_snapping() {
        for zoom in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            let result = compute_snap(moving(), &[other()], (60.0, 40.0), zoom, SNAP_THRESHOLD_PX);
            assert_eq!((result.dx, result.dy), (0.0, 0.0), "zoom={zoom}");
            assert!(result.guides.is_empty(), "zoom={zoom}");
        }
    }

    #[test]
    fn should_convert_threshold_pixels_to_mm() {
        // 直接以 mm 值构造移动盒，验证阈值像素换算：10px@zoom=1 = 2.6458mm。
        let moving = Bounds::new(10.0, 2.6458, 30.0, 10.0);
        let result = snap_with_other(moving, 1.0, SNAP_THRESHOLD_PX);
        assert_close(result.dy, -2.645_8, "刚过阈值的差应吸附");
        let moving = Bounds::new(10.0, 2.65, 30.0, 10.0);
        let result = snap_with_other(moving, 1.0, SNAP_THRESHOLD_PX);
        assert_eq!(result.dy, 0.0, "略超阈值不吸附");
    }

    #[test]
    fn should_express_zoom_sensitivity_in_pixels() {
        // 同样的 1mm 差在 zoom=0.2 时阈值 13.23mm（吸附），在 zoom=5 时阈值 0.53mm（不吸附）。
        let moving = Bounds::new(10.0, 1.0, 30.0, 10.0);
        let low = snap_with_other(moving, 0.2, SNAP_THRESHOLD_PX);
        assert_close(low.dy, -1.0, "zoom=0.2 吸附");
        let high = snap_with_other(moving, 5.0, SNAP_THRESHOLD_PX);
        assert_eq!(high.dy, 0.0, "zoom=5 不吸附");
        // 阈值像素越小，毫米域阈值同步收紧。
        let tight = snap_with_other(moving, 1.0, mm_to_px(0.5, 1.0));
        assert_eq!(tight.dy, 0.0, "0.5px 阈值连 1mm 也不吸附");
    }
}
