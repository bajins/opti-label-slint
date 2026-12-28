//! UI 主题令牌、缩放计算与偏好持久化。
//!
//! 本模块把浅色/深色配色、强调色与界面缩放折算为统一的令牌集合，并负责把令牌
//! 注入 Slint 的 `Theme` 全局；主题弹窗修改后的偏好写入 `data/preferences.json`，
//! 启动时读取并在窗口创建后立即应用，避免首帧闪烁。

use std::fs;
use std::io::{Error, Result};
use std::path::Path;

use serde_json::Value;
use slint::{Color, ComponentHandle};

use crate::app::{AppWindow, Theme};
use crate::designer::view::{
    DEFAULT_HEIGHT_PX, DEFAULT_WIDTH_PX, LEFT_PANEL_WIDTH_PX, RIGHT_PANEL_WIDTH_PX,
    RULER_FONT_SIZE_PX, RULER_SIZE_PX, STATUS_BAR_HEIGHT_PX,
};

/// 颜色类型别名：统一使用 Slint 的 RGBA 表示，可直接注入 Slint 全局属性。
pub type Rgba = Color;

/// 支持的 UI 缩放档位（百分比），按升序排列。
const SCALE_STEPS: [u32; 10] = [50, 75, 80, 90, 100, 110, 125, 150, 175, 200];

/// 100% 档位下的中号基础字号。
const BASE_FONT_SIZE_MD: f32 = 14.0;

/// 100% 档位下的小号基础字号。
const BASE_FONT_SIZE_SM: f32 = 12.0;

/// 间距/内边距基准档位（像素，对应 Theme.spacing-0/1/2/4/…/32）。
const SPACING_STEPS: [f32; 13] = [
    0.0, 1.0, 2.0, 4.0, 6.0, 8.0, 10.0, 12.0, 14.0, 16.0, 20.0, 24.0, 32.0,
];

/// 中号圆角半径（像素），不随 UI 缩放变化。
const RADIUS_MD: f32 = 6.0;

/// 表格与列表的 100% 行高（像素），随 UI 缩放折算。
const ROW_HEIGHT: f32 = 32.0;

/// 主色/危险色按钮上的前景色，固定为白色。
const ON_PRIMARY: Rgba = Color::from_rgb_u8(0xff, 0xff, 0xff);

/// 模态遮罩与按下反馈的黑色底层。
const SCRIM: Rgba = Color::from_rgb_u8(0x00, 0x00, 0x00);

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

impl AccentColor {
    /// 返回持久化到 `preferences.json` 的小写键名。
    pub fn as_key(self) -> &'static str {
        match self {
            AccentColor::Blue => "blue",
            AccentColor::Purple => "purple",
            AccentColor::Green => "green",
            AccentColor::Orange => "orange",
            AccentColor::Red => "red",
        }
    }

    /// 解析持久化键名；非法值返回 `None`。
    ///
    /// 形参 `key`：`preferences.json` 中的强调色文本。
    pub fn parse(key: &str) -> Option<Self> {
        match key.trim().to_ascii_lowercase().as_str() {
            "blue" => Some(AccentColor::Blue),
            "purple" => Some(AccentColor::Purple),
            "green" => Some(AccentColor::Green),
            "orange" => Some(AccentColor::Orange),
            "red" => Some(AccentColor::Red),
            _ => None,
        }
    }

    /// 返回 Slint 主题弹窗中使用的色块下标。
    pub fn index(self) -> i32 {
        match self {
            AccentColor::Blue => 0,
            AccentColor::Purple => 1,
            AccentColor::Green => 2,
            AccentColor::Orange => 3,
            AccentColor::Red => 4,
        }
    }

    /// 按色块下标还原强调色；越界返回 `None`。
    ///
    /// 形参 `index`：主题弹窗传入的色块下标。
    pub fn from_index(index: i32) -> Option<Self> {
        match index {
            0 => Some(AccentColor::Blue),
            1 => Some(AccentColor::Purple),
            2 => Some(AccentColor::Green),
            3 => Some(AccentColor::Orange),
            4 => Some(AccentColor::Red),
            _ => None,
        }
    }
}

/// 界面主题偏好，持久化到 `data/preferences.json`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThemePreferences {
    /// 是否使用深色主题。
    pub dark: bool,
    /// 强调色。
    pub accent: AccentColor,
    /// UI 缩放百分比；P0 固定 100，字段先持久化以便后续接入缩放弹窗。
    pub scale: u32,
}

impl Default for ThemePreferences {
    fn default() -> Self {
        Self {
            dark: false,
            accent: AccentColor::Blue,
            scale: 100,
        }
    }
}

/// 偏好文件名（位于应用数据目录下）。
const PREFERENCES_FILE: &str = "preferences.json";

/// 读取主题偏好；文件缺失、JSON 非法或字段类型不符时按字段回退默认值。
///
/// 形参 `data_dir`：应用数据目录。
pub fn load_preferences(data_dir: &Path) -> ThemePreferences {
    let Ok(text) = fs::read_to_string(data_dir.join(PREFERENCES_FILE)) else {
        return ThemePreferences::default();
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return ThemePreferences::default();
    };
    ThemePreferences {
        dark: value.get("dark").and_then(Value::as_bool).unwrap_or(false),
        accent: value
            .get("accent")
            .and_then(Value::as_str)
            .and_then(AccentColor::parse)
            .unwrap_or(AccentColor::Blue),
        scale: value
            .get("scale")
            .and_then(Value::as_u64)
            .and_then(|scale| u32::try_from(scale).ok())
            .map_or(100, clamp_scale),
    }
}

/// 保存主题偏好到 `data/preferences.json`。
///
/// 形参 `data_dir`：应用数据目录；
/// 形参 `preferences`：待保存的主题偏好。
pub fn save_preferences(data_dir: &Path, preferences: &ThemePreferences) -> Result<()> {
    fs::create_dir_all(data_dir)?;
    let value = serde_json::json!({
        "dark": preferences.dark,
        "accent": preferences.accent.as_key(),
        "scale": preferences.scale,
    });
    let text = serde_json::to_string_pretty(&value).map_err(Error::other)?;
    fs::write(data_dir.join(PREFERENCES_FILE), text)
}

/// 把主题偏好折算为令牌并注入 Slint 的 `Theme` 全局。
///
/// 形参 `window`：主窗口组件实例；
/// 形参 `preferences`：待应用的主题偏好。
pub fn apply_preferences(window: &AppWindow, preferences: &ThemePreferences) {
    let tokens = compute_theme(preferences.dark, preferences.accent, preferences.scale);
    let theme = window.global::<Theme>();
    theme.set_bg(tokens.bg);
    theme.set_surface(tokens.surface);
    theme.set_border(tokens.border);
    theme.set_text(tokens.text);
    theme.set_muted(tokens.muted);
    theme.set_primary(tokens.primary);
    theme.set_primary_hover(tokens.primary_hover);
    theme.set_danger(tokens.danger);
    theme.set_success(tokens.success);
    theme.set_warning(tokens.warning);
    theme.set_radius_md(tokens.radius_md);
    theme.set_spacing_0(tokens.spacing[0]);
    theme.set_spacing_1(tokens.spacing[1]);
    theme.set_spacing_2(tokens.spacing[2]);
    theme.set_spacing_4(tokens.spacing[3]);
    theme.set_spacing_6(tokens.spacing[4]);
    theme.set_spacing_8(tokens.spacing[5]);
    theme.set_spacing_10(tokens.spacing[6]);
    theme.set_spacing_12(tokens.spacing[7]);
    theme.set_spacing_14(tokens.spacing[8]);
    theme.set_spacing_16(tokens.spacing[9]);
    theme.set_spacing_20(tokens.spacing[10]);
    theme.set_spacing_24(tokens.spacing[11]);
    theme.set_spacing_32(tokens.spacing[12]);
    theme.set_font_size_md(tokens.font_size_md);
    theme.set_on_primary(tokens.on_primary);
    theme.set_scrim(SCRIM);
    theme.set_font_size_sm(tokens.font_size_sm);
    theme.set_row_height(tokens.row_height);
    theme.set_designer_canvas_bg(tokens.designer_canvas_bg);
    theme.set_designer_canvas_grid(tokens.designer_canvas_grid);
    theme.set_designer_paper_border(tokens.designer_paper_border);
    theme.set_designer_selection(tokens.designer_selection);
    theme.set_designer_guide(tokens.designer_guide);
    theme.set_designer_cursor(tokens.designer_cursor);
    theme.set_designer_marquee(tokens.designer_marquee);
    theme.set_designer_ruler_bg(tokens.designer_ruler_bg);
    theme.set_designer_ruler_text(tokens.designer_ruler_text);
    // 设计器布局尺寸与 Rust 视图模型常量保持单一来源（Slint 默认值仅作预览兜底）。
    theme.set_designer_default_width(DEFAULT_WIDTH_PX);
    theme.set_designer_default_height(DEFAULT_HEIGHT_PX);
    theme.set_designer_left_pane_width(LEFT_PANEL_WIDTH_PX);
    theme.set_designer_right_pane_width(RIGHT_PANEL_WIDTH_PX);
    theme.set_designer_ruler_size(RULER_SIZE_PX);
    theme.set_designer_ruler_font(RULER_FONT_SIZE_PX);
    theme.set_designer_status_height(STATUS_BAR_HEIGHT_PX);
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
    /// 间距/内边距令牌（像素，按 UI 缩放折算；顺序对应 spacing-0/1/2/…/32）。
    pub spacing: [f32; 13],
    /// 中号基础字号（像素，已按 UI 缩放折算）。
    pub font_size_md: f32,
    /// 主色/危险色按钮前景色。
    pub on_primary: Rgba,
    /// 小号字号（像素，已按 UI 缩放折算）。
    pub font_size_sm: f32,
    /// 表格/列表行高（像素，已按 UI 缩放折算）。
    pub row_height: f32,
    /// 设计器工作区底色。
    pub designer_canvas_bg: Rgba,
    /// 设计器网格线颜色。
    pub designer_canvas_grid: Rgba,
    /// 设计器纸张描边颜色。
    pub designer_paper_border: Rgba,
    /// 设计器选中框与手柄颜色。
    pub designer_selection: Rgba,
    /// 设计器吸附参考线颜色。
    pub designer_guide: Rgba,
    /// 设计器吸附游标十字颜色。
    pub designer_cursor: Rgba,
    /// 设计器框选矩形颜色。
    pub designer_marquee: Rgba,
    /// 设计器标尺底色。
    pub designer_ruler_bg: Rgba,
    /// 设计器标尺刻度与文字颜色。
    pub designer_ruler_text: Rgba,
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
    base * clamp_scale(percent) as f32 / 100.0
}

/// 把任意缩放百分比钳制到不高于请求值的最近支持档位。
///
/// 形参 `percent`：请求的缩放百分比；低于最低档时返回最低档，高于最高档时返回最高档。
pub fn clamp_scale(percent: u32) -> u32 {
    SCALE_STEPS
        .iter()
        .copied()
        .rfind(|step| *step <= percent)
        .unwrap_or(SCALE_STEPS[0])
}

/// 返回缩放百分比在支持档位中的下标（先按 [`clamp_scale`] 归一）。
///
/// 形参 `percent`：请求的缩放百分比。
pub fn scale_index(percent: u32) -> i32 {
    let clamped = clamp_scale(percent);
    SCALE_STEPS
        .iter()
        .position(|step| *step == clamped)
        .map_or(0, |index| index as i32)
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
/// 作用于字号与行高等度量，颜色与圆角不随缩放变化。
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
        spacing: SPACING_STEPS.map(|value| scale_metric(value, scale_percent)),
        font_size_md: scale_metric(BASE_FONT_SIZE_MD, scale_percent),
        on_primary: ON_PRIMARY,
        font_size_sm: scale_metric(BASE_FONT_SIZE_SM, scale_percent),
        row_height: scale_metric(ROW_HEIGHT, scale_percent),
        // 画布工作区/网格随浅深主题切换；选中/参考线/框选使用源设计器固定色。
        designer_canvas_bg: if dark {
            Color::from_rgb_u8(0x21, 0x26, 0x2d)
        } else {
            Color::from_rgb_u8(0xe0, 0xe0, 0xe0)
        },
        designer_canvas_grid: if dark {
            Color::from_rgb_u8(0x3d, 0x44, 0x4d)
        } else {
            Color::from_rgb_u8(0xb0, 0xb0, 0xb0)
        },
        designer_paper_border: if dark {
            Color::from_rgb_u8(0x6e, 0x76, 0x81)
        } else {
            Color::from_rgb_u8(0x80, 0x80, 0x80)
        },
        designer_selection: Color::from_rgb_u8(0x1e, 0x90, 0xff),
        designer_guide: Color::from_rgb_u8(0x32, 0xc7, 0xae),
        designer_cursor: Color::from_rgb_u8(0xe5, 0x48, 0x4d),
        designer_marquee: Color::from_rgb_u8(0x1e, 0x90, 0xff),
        designer_ruler_bg: palette.surface,
        designer_ruler_text: palette.muted,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{
        AccentColor, ThemePreferences, compute_theme, load_preferences, save_preferences,
        scale_index, scale_metric,
    };
    use slint::Color;

    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// 创建本测试独占的临时目录。
    fn temp_dir() -> PathBuf {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("ol-app-theme-{}-{sequence}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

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
    fn should_map_scale_percent_to_supported_index() {
        assert_eq!(scale_index(50), 0);
        assert_eq!(scale_index(100), 4);
        assert_eq!(scale_index(150), 7);
        assert_eq!(scale_index(200), 9);
        // 非标准档位按不高于请求值的最近档位归一。
        assert_eq!(scale_index(60), 0);
        assert_eq!(scale_index(99), 3);
        assert_eq!(scale_index(300), 9);
    }

    #[test]
    fn should_scale_spacing_tokens() {
        let normal = compute_theme(false, AccentColor::Blue, 100);
        assert_eq!(
            normal.spacing,
            [
                0.0, 1.0, 2.0, 4.0, 6.0, 8.0, 10.0, 12.0, 14.0, 16.0, 20.0, 24.0, 32.0
            ]
        );

        let scaled = compute_theme(false, AccentColor::Blue, 150);
        assert_eq!(scaled.spacing[5], 12.0);
        assert_eq!(scaled.spacing[7], 18.0);
        assert_eq!(scaled.spacing[11], 36.0);
    }

    #[test]
    fn should_expose_on_primary_and_small_font_tokens() {
        let tokens = compute_theme(false, AccentColor::Blue, 100);
        assert_eq!(tokens.on_primary, Color::from_rgb_u8(255, 255, 255));
        assert_eq!(tokens.font_size_sm, 12.0);
        assert_eq!(tokens.row_height, 32.0);

        let scaled = compute_theme(false, AccentColor::Blue, 150);
        assert_eq!(scaled.font_size_sm, 18.0);
        assert_eq!(scaled.row_height, 48.0);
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

    #[test]
    fn should_roundtrip_preferences() {
        let dir = temp_dir();
        // 缺失文件使用默认偏好。
        assert_eq!(load_preferences(&dir), ThemePreferences::default());

        let preferences = ThemePreferences {
            dark: true,
            accent: AccentColor::Purple,
            scale: 100,
        };
        save_preferences(&dir, &preferences).unwrap();
        assert_eq!(load_preferences(&dir), preferences);

        // 非法字段按字段回退默认值，不影响其余字段。
        fs::write(
            dir.join("preferences.json"),
            r#"{"dark":true,"accent":"unknown","scale":"big"}"#,
        )
        .unwrap();
        let tolerant = load_preferences(&dir);
        assert!(tolerant.dark);
        assert_eq!(tolerant.accent, AccentColor::Blue);
        assert_eq!(tolerant.scale, 100);

        // 非标准档位读入时按支持档位归一，避免界面显示与 Theme 实际字号不一致。
        fs::write(
            dir.join("preferences.json"),
            r#"{"dark":false,"accent":"blue","scale":60}"#,
        )
        .unwrap();
        assert_eq!(load_preferences(&dir).scale, 50);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn should_embed_all_source_icons() {
        let feather = include_str!("../ui/icons/feather.slint");
        let material = include_str!("../ui/icons/material.slint");
        assert_eq!(feather.matches("out property <string>").count(), 56);
        assert_eq!(material.matches("out property <string>").count(), 16);
        assert!(feather.contains(r#"trash: "\u{e0f5}""#));
        assert!(material.contains(r#"account_circle: "\u{e015}""#));
    }
}
