//! UI 主题令牌与缩放计算。
//!
//! 本模块把浅色/深色配色、强调色与界面缩放折算为统一的令牌集合，供后续任务注入
//! Slint 的 `Theme` 全局；当前先以单元测试固化令牌结构、缩放档位与配色契约。
//! 主程序尚未引用这些接口，因此这里暂时放宽未使用告警，接入后立即移除。

#![allow(dead_code)]

use slint::Color;

/// 颜色类型别名：统一使用 Slint 的 RGBA 表示，可直接注入 Slint 全局属性。
pub type Rgba = Color;

/// 支持的 UI 缩放档位（百分比），按升序排列。
const SCALE_STEPS: [u32; 10] = [50, 75, 80, 90, 100, 110, 125, 150, 175, 200];

/// 100% 档位下的中号基础字号。
const BASE_FONT_SIZE_MD: f32 = 14.0;

/// 中号圆角半径（像素），不随 UI 缩放变化。
const RADIUS_MD: f32 = 6.0;

/// 强调色选项，决定主色与悬停色的取值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccentColor {
    /// 蓝色（默认强调色）。
    Blue,
    /// 紫色。
    Purple,
    /// 绿色。
    Green,
    /// 橙色。
    Orange,
    /// 红色。
    Red,
}

/// 主题令牌集合：颜色、圆角与基础字号。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ThemeTokens {
    /// 窗口背景色。
    pub bg: Rgba,
    /// 卡片、次级表面色。
    pub surface: Rgba,
    /// 边框色。
    pub border: Rgba,
    /// 正文文字色。
    pub text: Rgba,
    /// 弱化文字色。
    pub muted: Rgba,
    /// 主色。
    pub primary: Rgba,
    /// 主色悬停态。
    pub primary_hover: Rgba,
    /// 危险操作色。
    pub danger: Rgba,
    /// 成功状态色。
    pub success: Rgba,
    /// 警告状态色。
    pub warning: Rgba,
    /// 中等圆角半径（像素）。
    pub radius_md: f32,
    /// 中号基础字号（像素，已按 UI 缩放折算）。
    pub font_size_md: f32,
}

/// 一组不含强调色的基础配色，供浅色与深色主题复用。
#[derive(Clone, Copy)]
struct Palette {
    /// 窗口背景色。
    bg: Rgba,
    /// 卡片、次级表面色。
    surface: Rgba,
    /// 边框色。
    border: Rgba,
    /// 正文文字色。
    text: Rgba,
    /// 弱化文字色。
    muted: Rgba,
    /// 危险操作色。
    danger: Rgba,
    /// 成功状态色。
    success: Rgba,
    /// 警告状态色。
    warning: Rgba,
}

/// 浅色主题基础配色（GitHub Primer Light 风格）。
const LIGHT_PALETTE: Palette = Palette {
    bg: Color::from_rgb_u8(0xff, 0xff, 0xff),
    surface: Color::from_rgb_u8(0xf6, 0xf8, 0xfa),
    border: Color::from_rgb_u8(0xd0, 0xd7, 0xde),
    text: Color::from_rgb_u8(0x1f, 0x23, 0x28),
    muted: Color::from_rgb_u8(0x65, 0x6d, 0x76),
    danger: Color::from_rgb_u8(0xcf, 0x22, 0x2e),
    success: Color::from_rgb_u8(0x1a, 0x7f, 0x37),
    warning: Color::from_rgb_u8(0x9a, 0x67, 0x00),
};

/// 深色主题基础配色（GitHub Primer Dark 风格）。
const DARK_PALETTE: Palette = Palette {
    bg: Color::from_rgb_u8(0x0d, 0x11, 0x17),
    surface: Color::from_rgb_u8(0x16, 0x1b, 0x22),
    border: Color::from_rgb_u8(0x30, 0x36, 0x3d),
    text: Color::from_rgb_u8(0xe6, 0xed, 0xf3),
    muted: Color::from_rgb_u8(0x8d, 0x96, 0xa0),
    danger: Color::from_rgb_u8(0xf8, 0x51, 0x49),
    success: Color::from_rgb_u8(0x3f, 0xb9, 0x50),
    warning: Color::from_rgb_u8(0xd2, 0x99, 0x22),
};

/// 把基准度量按 UI 缩放百分比折算。
///
/// `base` 为 100% 档位下的度量值；`percent` 为请求的缩放百分比，
/// 会先按支持的档位向下取整（低于 50 取 50，高于 200 取 200）。
pub fn scale_metric(base: f32, percent: u32) -> f32 {
    base * clamp_scale_percent(percent) as f32 / 100.0
}

/// 把任意缩放百分比钳制到不高于请求值的最近支持档位。
///
/// `percent` 为请求的缩放百分比；低于最低档时返回最低档，高于最高档时返回最高档。
fn clamp_scale_percent(percent: u32) -> u32 {
    SCALE_STEPS
        .iter()
        .copied()
        .rfind(|step| *step <= percent)
        .unwrap_or(SCALE_STEPS[0])
}

/// 返回强调色对应的主色与悬停色。
///
/// `accent` 为选定的强调色；返回值依次为主色与悬停色。
fn accent_colors(accent: AccentColor) -> (Rgba, Rgba) {
    match accent {
        AccentColor::Blue => (
            Color::from_rgb_u8(0x09, 0x69, 0xda),
            Color::from_rgb_u8(0x05, 0x50, 0xae),
        ),
        AccentColor::Purple => (
            Color::from_rgb_u8(0x82, 0x50, 0xdf),
            Color::from_rgb_u8(0x66, 0x39, 0xba),
        ),
        AccentColor::Green => (
            Color::from_rgb_u8(0x1a, 0x7f, 0x37),
            Color::from_rgb_u8(0x11, 0x63, 0x29),
        ),
        AccentColor::Orange => (
            Color::from_rgb_u8(0xbc, 0x4c, 0x00),
            Color::from_rgb_u8(0x95, 0x38, 0x00),
        ),
        AccentColor::Red => (
            Color::from_rgb_u8(0xcf, 0x22, 0x2e),
            Color::from_rgb_u8(0xa4, 0x0e, 0x26),
        ),
    }
}

/// 计算一套主题令牌。
///
/// `dark` 表示是否使用深色配色；`accent` 为强调色；`scale_percent` 为 UI 缩放百分比，
/// 只作用于字号等度量，颜色与圆角不随缩放变化。
pub fn compute_theme(dark: bool, accent: AccentColor, scale_percent: u32) -> ThemeTokens {
    let palette = if dark { DARK_PALETTE } else { LIGHT_PALETTE };
    let (primary, primary_hover) = accent_colors(accent);
    ThemeTokens {
        bg: palette.bg,
        surface: palette.surface,
        border: palette.border,
        text: palette.text,
        muted: palette.muted,
        primary,
        primary_hover,
        danger: palette.danger,
        success: palette.success,
        warning: palette.warning,
        radius_md: RADIUS_MD,
        font_size_md: scale_metric(BASE_FONT_SIZE_MD, scale_percent),
    }
}

#[cfg(test)]
mod tests {
    use super::{AccentColor, compute_theme, scale_metric};

    #[test]
    fn should_clamp_scale_to_supported_steps() {
        let at_50 = compute_theme(false, AccentColor::Blue, 50).font_size_md;
        let at_90 = compute_theme(false, AccentColor::Blue, 90).font_size_md;
        let at_200 = compute_theme(false, AccentColor::Blue, 200).font_size_md;

        assert_eq!(
            compute_theme(false, AccentColor::Blue, 60).font_size_md,
            at_50
        );
        assert_eq!(
            compute_theme(false, AccentColor::Blue, 99).font_size_md,
            at_90
        );
        assert_eq!(
            compute_theme(false, AccentColor::Blue, 300).font_size_md,
            at_200
        );
        // 低于最低档时取下限 50%（14 × 50% = 7）。
        assert_eq!(
            compute_theme(false, AccentColor::Blue, 10).font_size_md,
            7.0
        );
    }

    #[test]
    fn should_scale_metrics() {
        assert_eq!(scale_metric(14.0, 100), 14.0);
        assert_eq!(scale_metric(14.0, 150), 21.0);
        assert_eq!(scale_metric(14.0, 50), 7.0);
    }

    #[test]
    fn should_produce_distinct_light_and_dark() {
        assert_ne!(
            compute_theme(true, AccentColor::Blue, 100).bg,
            compute_theme(false, AccentColor::Blue, 100).bg
        );
    }
}
