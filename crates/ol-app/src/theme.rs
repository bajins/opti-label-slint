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

/// 标题字号档位（100% 档位，像素，对应 font-title-1…4）。
const FONT_TITLE_SIZES: [f32; 4] = [28.0, 24.5, 21.0, 17.5];

/// 小号字号（100% 档位，像素）。
const BASE_FONT_SMALL: f32 = 11.2;

/// 常规控件高度（100% 档位，像素；输入框/按钮）。
const CONTROL_HEIGHT: f32 = 33.0;

/// 小号控件高度（100% 档位，像素；紧凑按钮/分页）。
const CONTROL_HEIGHT_SM: f32 = 26.0;

/// 页面工具栏高度（100% 档位，像素）。
const TOOLBAR_HEIGHT: f32 = 40.0;

/// 表格表头高度（100% 档位，像素）。
const TABLE_HEADER_HEIGHT: f32 = 40.0;

/// 表格默认行高（100% 档位，像素）。
const TABLE_ROW_HEIGHT: f32 = 42.0;

/// 表格紧凑行高与菜单/列表行高（100% 档位，像素）。
const TABLE_ROW_HEIGHT_COMPACT: f32 = 32.0;

/// 表格单元格水平 padding（100% 档位，像素；源 7px）。
const TABLE_CELL_PADDING: f32 = 7.0;

/// 控件圆角半径（像素）。
const RADIUS_CONTROL: f32 = 4.0;

/// 卡片与弹窗圆角半径（像素）。
const RADIUS_CARD: f32 = 6.0;

/// 登录/许可证/数据库页卡片圆角半径（像素）。
const RADIUS_LOGIN: f32 = 12.0;

/// 图标常规边长（像素）。
const ICON_SIZE: f32 = 16.0;

/// 工具栏/正文图标边长（像素）。
const ICON_SIZE_SM: f32 = 14.0;

/// 常规图标按钮边长（像素）。
const ICON_BUTTON_SIZE: f32 = 32.0;

/// 焦点环描边宽度（像素）。
const FOCUS_RING_WIDTH: f32 = 2.0;

/// 通知/空态等大图标边长（像素）。
const ICON_SIZE_LG: f32 = 24.0;

/// 全尺寸页面四周内边距（像素）。
const PAGE_PADDING: f32 = 5.0;

/// 受限页面四周内边距（像素）。
const PAGE_PADDING_RESTRICTED: f32 = 50.0;

/// 受限页面内容最大宽度（像素）。
const PAGE_MAX_WIDTH: f32 = 800.0;

/// 表单行左侧标签固定宽度（像素）。
const FORM_LABEL_WIDTH: f32 = 130.0;

/// 列表工具栏搜索框宽度（像素）。
const TOOLBAR_SEARCH_WIDTH: f32 = 220.0;

/// 侧栏固定宽度（100% 档位，像素；源 270px，随 UI 缩放折算避免 200% 裁切）。
const SIDEBAR_WIDTH: f32 = 270.0;

/// 主题弹窗基准宽度（100% 档位，像素；实例上再按窗口宽度钳制）。
const THEME_DIALOG_WIDTH: f32 = 520.0;

/// 主题卡片/色块的最小高度（100% 档位，像素；内容更高时自适应撑开）。
const THEME_TILE_HEIGHT: f32 = 88.0;

/// 三级阴影模糊半径（像素，对应 Primer 的 2/8/12px）。
const SHADOW_BLUR_1: f32 = 2.0;
/// 二级阴影模糊半径（像素）。
const SHADOW_BLUR_2: f32 = 8.0;
/// 三级阴影模糊半径（像素）。
const SHADOW_BLUR_3: f32 = 12.0;

/// 阴影垂直偏移（像素，取源 dropshadow 的 0 2）。
const SHADOW_OFFSET_Y: f32 = 2.0;

/// 登录/数据库配置卡等大阴影的垂直偏移（像素，取源 dropshadow 的 0 4）。
const SHADOW_OFFSET_Y_LG: f32 = 4.0;

/// 主色/危险色按钮上的前景色，固定为白色。
const ON_PRIMARY: Rgba = Color::from_rgb_u8(0xff, 0xff, 0xff);

/// 模态遮罩与按下反馈的黑色底层。
const SCRIM: Rgba = Color::from_rgb_u8(0x00, 0x00, 0x00);

/// 构造不透明颜色，缩短配色表声明。
///
/// 形参 `red`/`green`/`blue`：颜色通道值。
const fn rgb(red: u8, green: u8, blue: u8) -> Rgba {
    Color::from_rgb_u8(red, green, blue)
}

/// 构造带透明度的颜色。
///
/// 形参 `red`/`green`/`blue`：颜色通道值；
/// 形参 `alpha`：不透明度（0–255）。
const fn rgba(red: u8, green: u8, blue: u8, alpha: u8) -> Rgba {
    Color::from_argb_u8(alpha, red, green, blue)
}

/// 强调色选项，决定文字、填充与选中底色的取值。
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
    theme.set_bg_subtle(tokens.bg_subtle);
    theme.set_bg_inset(tokens.bg_inset);
    theme.set_fg(tokens.fg);
    theme.set_fg_muted(tokens.fg_muted);
    theme.set_fg_subtle(tokens.fg_subtle);
    theme.set_border_muted(tokens.border_muted);
    theme.set_accent_fg(tokens.accent_fg);
    theme.set_accent_emphasis(tokens.accent_emphasis);
    theme.set_accent_subtle(tokens.accent_subtle);
    theme.set_neutral_muted(tokens.neutral_muted);
    theme.set_danger_emphasis(tokens.danger_emphasis);
    theme.set_danger_fg(tokens.danger_fg);
    theme.set_success_fg(tokens.success_fg);
    theme.set_success_emphasis(tokens.success_emphasis);
    theme.set_warning_fg(tokens.warning_fg);
    theme.set_warning_emphasis(tokens.warning_emphasis);
    theme.set_shadow(tokens.shadow);
    theme.set_table_row_selected(tokens.table_row_selected);
    theme.set_radius_control(tokens.radius_control);
    theme.set_radius_card(tokens.radius_card);
    theme.set_radius_login(tokens.radius_login);
    theme.set_font_title_1(tokens.font_title_1);
    theme.set_font_title_2(tokens.font_title_2);
    theme.set_font_title_3(tokens.font_title_3);
    theme.set_font_title_4(tokens.font_title_4);
    theme.set_font_small(tokens.font_small);
    theme.set_control_height(tokens.control_height);
    theme.set_control_height_sm(tokens.control_height_sm);
    theme.set_toolbar_height(tokens.toolbar_height);
    theme.set_table_header_height(tokens.table_header_height);
    theme.set_table_row_height(tokens.table_row_height);
    theme.set_table_row_height_compact(tokens.table_row_height_compact);
    theme.set_table_cell_padding(tokens.table_cell_padding);
    theme.set_shadow_blur_1(tokens.shadow_blur_1);
    theme.set_shadow_blur_2(tokens.shadow_blur_2);
    theme.set_shadow_blur_3(tokens.shadow_blur_3);
    theme.set_shadow_offset_y(tokens.shadow_offset_y);
    theme.set_icon_size(tokens.icon_size);
    theme.set_icon_size_sm(tokens.icon_size_sm);
    theme.set_icon_button_size(tokens.icon_button_size);
    theme.set_focus_ring_width(tokens.focus_ring_width);
    theme.set_icon_size_lg(tokens.icon_size_lg);
    theme.set_page_padding(tokens.page_padding);
    theme.set_page_padding_restricted(tokens.page_padding_restricted);
    theme.set_page_max_width(tokens.page_max_width);
    theme.set_form_label_width(tokens.form_label_width);
    theme.set_toolbar_search_width(tokens.toolbar_search_width);
    theme.set_sidebar_width(tokens.sidebar_width);
    theme.set_theme_dialog_width(tokens.theme_dialog_width);
    theme.set_theme_tile_height(tokens.theme_tile_height);
    theme.set_shadow_offset_y_lg(tokens.shadow_offset_y_lg);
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

/// 主题令牌集合：Primer 颜色、字号、控件度量、圆角与阴影。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ThemeTokens {
    /// 窗口背景色。
    pub bg: Rgba,
    /// 卡片、次级表面色（`bg_subtle` 的旧别名）。
    pub surface: Rgba,
    /// 边框色。
    pub border: Rgba,
    /// 正文文字色（`fg` 的旧别名）。
    pub text: Rgba,
    /// 弱化文字色（`fg_muted` 的旧别名）。
    pub muted: Rgba,
    /// 主色（`accent_emphasis` 的旧别名）。
    pub primary: Rgba,
    /// 主色悬停态；按 Primer 语义保持与主色一致，不加深。
    pub primary_hover: Rgba,
    /// 危险操作色（`danger_emphasis` 的旧别名）。
    pub danger: Rgba,
    /// 成功状态色（`success_fg` 的旧别名）。
    pub success: Rgba,
    /// 警告状态色（`warning_fg` 的旧别名）。
    pub warning: Rgba,
    /// 中等圆角半径（像素，`radius_card` 的旧别名）。
    pub radius_md: f32,
    /// 间距/内边距令牌（像素，按 UI 缩放折算；顺序对应 spacing-0/1/2/…/32）。
    pub spacing: [f32; 13],
    /// 中号基础字号（像素，已按 UI 缩放折算）。
    pub font_size_md: f32,
    /// 主色/危险色按钮前景色。
    pub on_primary: Rgba,
    /// 小号字号（像素，已按 UI 缩放折算；旧令牌，新增代码优先用 `font_small`）。
    pub font_size_sm: f32,
    /// 菜单/列表紧凑行高（像素，已按 UI 缩放折算；`table_row_height_compact` 的旧别名）。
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
    /// 次级表面/卡片底色。
    pub bg_subtle: Rgba,
    /// 凹陷区域底色。
    pub bg_inset: Rgba,
    /// 正文文字色。
    pub fg: Rgba,
    /// 弱化文字色。
    pub fg_muted: Rgba,
    /// 更弱的辅助文字/图标色。
    pub fg_subtle: Rgba,
    /// 弱化边框色。
    pub border_muted: Rgba,
    /// 强调色文字/图标色。
    pub accent_fg: Rgba,
    /// 强调色填充按钮/焦点环色。
    pub accent_emphasis: Rgba,
    /// 强调色选中/悬浮底色。
    pub accent_subtle: Rgba,
    /// 中性遮罩/悬浮底色。
    pub neutral_muted: Rgba,
    /// 危险操作强调色（填充、边框、背景）。
    pub danger_emphasis: Rgba,
    /// 危险状态文字/图标色。
    pub danger_fg: Rgba,
    /// 成功状态文字色。
    pub success_fg: Rgba,
    /// 成功状态填充色。
    pub success_emphasis: Rgba,
    /// 警告状态文字色。
    pub warning_fg: Rgba,
    /// 警告状态填充色。
    pub warning_emphasis: Rgba,
    /// 阴影颜色。
    pub shadow: Rgba,
    /// 表格选中行底色。
    pub table_row_selected: Rgba,
    /// 控件圆角半径（像素，已按 UI 缩放折算）。
    pub radius_control: f32,
    /// 卡片与弹窗圆角半径（像素，已按 UI 缩放折算）。
    pub radius_card: f32,
    /// 登录/许可证/数据库页卡片圆角半径（像素，已按 UI 缩放折算）。
    pub radius_login: f32,
    /// 一级标题字号（像素，已按 UI 缩放折算）。
    pub font_title_1: f32,
    /// 二级标题字号（像素，已按 UI 缩放折算）。
    pub font_title_2: f32,
    /// 三级标题字号（像素，已按 UI 缩放折算）。
    pub font_title_3: f32,
    /// 四级标题字号（像素，已按 UI 缩放折算）。
    pub font_title_4: f32,
    /// 小号字号（像素，已按 UI 缩放折算）。
    pub font_small: f32,
    /// 常规控件高度（像素，已按 UI 缩放折算）。
    pub control_height: f32,
    /// 小号控件高度（像素，已按 UI 缩放折算）。
    pub control_height_sm: f32,
    /// 页面工具栏高度（像素，已按 UI 缩放折算）。
    pub toolbar_height: f32,
    /// 表格表头高度（像素，已按 UI 缩放折算）。
    pub table_header_height: f32,
    /// 表格默认行高（像素，已按 UI 缩放折算）。
    pub table_row_height: f32,
    /// 表格紧凑行高（像素，已按 UI 缩放折算）。
    pub table_row_height_compact: f32,
    /// 表格单元格水平 padding（像素，已按 UI 缩放折算）。
    pub table_cell_padding: f32,
    /// 一级阴影模糊半径（像素，已按 UI 缩放折算）。
    pub shadow_blur_1: f32,
    /// 二级阴影模糊半径（像素，已按 UI 缩放折算）。
    pub shadow_blur_2: f32,
    /// 三级阴影模糊半径（像素，已按 UI 缩放折算）。
    pub shadow_blur_3: f32,
    /// 阴影垂直偏移（像素，已按 UI 缩放折算）。
    pub shadow_offset_y: f32,
    /// 常规图标边长（像素，已按 UI 缩放折算）。
    pub icon_size: f32,
    /// 工具栏/正文图标边长（像素，已按 UI 缩放折算）。
    pub icon_size_sm: f32,
    /// 常规图标按钮边长（像素，已按 UI 缩放折算）。
    pub icon_button_size: f32,
    /// 焦点环描边宽度（像素，已按 UI 缩放折算）。
    pub focus_ring_width: f32,
    /// 通知/空态等大图标边长（像素，已按 UI 缩放折算）。
    pub icon_size_lg: f32,
    /// 全尺寸页面四周内边距（像素，已按 UI 缩放折算）。
    pub page_padding: f32,
    /// 受限页面四周内边距（像素，已按 UI 缩放折算）。
    pub page_padding_restricted: f32,
    /// 受限页面内容最大宽度（像素，已按 UI 缩放折算）。
    pub page_max_width: f32,
    /// 表单行左侧标签固定宽度（像素，已按 UI 缩放折算）。
    pub form_label_width: f32,
    /// 列表工具栏搜索框宽度（像素，已按 UI 缩放折算）。
    pub toolbar_search_width: f32,
    /// 侧栏固定宽度（像素，已按 UI 缩放折算）。
    pub sidebar_width: f32,
    /// 主题弹窗基准宽度（像素，已按 UI 缩放折算）。
    pub theme_dialog_width: f32,
    /// 主题卡片/色块最小高度（像素，已按 UI 缩放折算）。
    pub theme_tile_height: f32,
    /// 大阴影垂直偏移（像素，已按 UI 缩放折算）。
    pub shadow_offset_y_lg: f32,
}

/// 一组不含强调色的基础配色，供浅色与深色主题复用。
#[derive(Clone, Copy)]
struct Palette {
    /// 窗口背景色。
    bg: Rgba,
    /// 次级表面/卡片底色。
    bg_subtle: Rgba,
    /// 凹陷区域底色。
    bg_inset: Rgba,
    /// 正文文字色。
    fg: Rgba,
    /// 弱化文字色。
    fg_muted: Rgba,
    /// 更弱的辅助文字/图标色。
    fg_subtle: Rgba,
    /// 边框色。
    border: Rgba,
    /// 弱化边框色。
    border_muted: Rgba,
    /// 中性遮罩/悬浮底色。
    neutral_muted: Rgba,
    /// 危险操作强调色。
    danger_emphasis: Rgba,
    /// 危险状态文字/图标色。
    danger_fg: Rgba,
    /// 成功状态文字色。
    success_fg: Rgba,
    /// 成功状态填充色。
    success_emphasis: Rgba,
    /// 警告状态文字色。
    warning_fg: Rgba,
    /// 警告状态填充色。
    warning_emphasis: Rgba,
    /// 阴影颜色。
    shadow: Rgba,
    /// 表格选中行底色。
    table_row_selected: Rgba,
}

/// 浅色主题基础配色（Primer Light）。
const LIGHT_PALETTE: Palette = Palette {
    bg: rgb(0xff, 0xff, 0xff),
    bg_subtle: rgb(0xf6, 0xf8, 0xfa),
    bg_inset: rgb(0xf6, 0xf8, 0xfa),
    fg: rgb(0x24, 0x29, 0x2f),
    fg_muted: rgb(0x57, 0x60, 0x6a),
    fg_subtle: rgb(0x6e, 0x77, 0x81),
    border: rgb(0xd0, 0xd7, 0xde),
    border_muted: rgb(0xd0, 0xd7, 0xde),
    neutral_muted: rgba(0xaf, 0xb8, 0xc1, 0x33),
    danger_emphasis: rgb(0xcf, 0x22, 0x2e),
    danger_fg: rgb(0xcf, 0x22, 0x2e),
    success_fg: rgb(0x1a, 0x7f, 0x37),
    success_emphasis: rgb(0x2d, 0xa4, 0x4e),
    warning_fg: rgb(0x9a, 0x67, 0x00),
    warning_emphasis: rgb(0xbf, 0x87, 0x00),
    shadow: rgb(0xd0, 0xd7, 0xde),
    table_row_selected: rgb(0xea, 0xee, 0xf2),
};

/// 深色主题基础配色（Primer Dark）。
const DARK_PALETTE: Palette = Palette {
    bg: rgb(0x0d, 0x11, 0x17),
    bg_subtle: rgb(0x16, 0x1b, 0x22),
    bg_inset: rgb(0x01, 0x04, 0x09),
    fg: rgb(0xc9, 0xd1, 0xd9),
    fg_muted: rgb(0x8b, 0x94, 0x9e),
    fg_subtle: rgb(0x6e, 0x76, 0x81),
    border: rgb(0x30, 0x36, 0x3d),
    border_muted: rgb(0x21, 0x26, 0x2d),
    neutral_muted: rgba(0x6e, 0x76, 0x81, 0x33),
    danger_emphasis: rgb(0xda, 0x36, 0x33),
    danger_fg: rgb(0xf8, 0x51, 0x49),
    success_fg: rgb(0x3f, 0xb9, 0x50),
    success_emphasis: rgb(0x23, 0x86, 0x36),
    warning_fg: rgb(0xd2, 0x99, 0x22),
    warning_emphasis: rgb(0x9e, 0x6a, 0x03),
    shadow: rgb(0x01, 0x04, 0x09),
    table_row_selected: rgb(0x21, 0x26, 0x2d),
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

/// 强调色在指定明暗模式下的三档颜色。
#[derive(Clone, Copy)]
struct AccentPalette {
    /// 文字/图标颜色。
    fg: Rgba,
    /// 填充按钮/焦点环颜色。
    emphasis: Rgba,
    /// 选中/悬浮底色。
    subtle: Rgba,
}

/// 返回强调色对应的文字、填充与选中底色。
///
/// 形参 `accent`：选定的强调色；
/// 形参 `dark`：是否使用深色模式；深色下的文字色取 Primer 深色色阶以保证对比度。
fn accent_palette(accent: AccentColor, dark: bool) -> AccentPalette {
    match (accent, dark) {
        (AccentColor::Blue, false) => AccentPalette {
            fg: rgb(0x09, 0x69, 0xda),
            emphasis: rgb(0x09, 0x69, 0xda),
            subtle: rgb(0xdd, 0xf4, 0xff),
        },
        (AccentColor::Blue, true) => AccentPalette {
            fg: rgb(0x58, 0xa6, 0xff),
            emphasis: rgb(0x1f, 0x6f, 0xeb),
            subtle: rgba(0x38, 0x8b, 0xfd, 0x26),
        },
        (AccentColor::Purple, false) => AccentPalette {
            fg: rgb(0x82, 0x50, 0xdf),
            emphasis: rgb(0x82, 0x50, 0xdf),
            subtle: rgb(0xfb, 0xef, 0xff),
        },
        (AccentColor::Purple, true) => AccentPalette {
            fg: rgb(0xbc, 0x8c, 0xff),
            emphasis: rgb(0x89, 0x57, 0xe5),
            subtle: rgba(0xa3, 0x71, 0xf7, 0x26),
        },
        (AccentColor::Green, false) => AccentPalette {
            fg: rgb(0x1a, 0x7f, 0x37),
            emphasis: rgb(0x1a, 0x7f, 0x37),
            subtle: rgb(0xda, 0xfb, 0xe1),
        },
        (AccentColor::Green, true) => AccentPalette {
            fg: rgb(0x3f, 0xb9, 0x50),
            emphasis: rgb(0x23, 0x86, 0x36),
            subtle: rgba(0x2e, 0xa0, 0x43, 0x26),
        },
        (AccentColor::Orange, false) => AccentPalette {
            fg: rgb(0xbc, 0x4c, 0x00),
            emphasis: rgb(0xbc, 0x4c, 0x00),
            subtle: rgb(0xff, 0xf1, 0xe5),
        },
        (AccentColor::Orange, true) => AccentPalette {
            fg: rgb(0xf0, 0x88, 0x3e),
            emphasis: rgb(0xbd, 0x56, 0x1d),
            subtle: rgba(0xdb, 0x6d, 0x28, 0x26),
        },
        (AccentColor::Red, false) => AccentPalette {
            fg: rgb(0xcf, 0x22, 0x2e),
            emphasis: rgb(0xcf, 0x22, 0x2e),
            subtle: rgb(0xff, 0xeb, 0xe9),
        },
        (AccentColor::Red, true) => AccentPalette {
            fg: rgb(0xff, 0x7b, 0x72),
            emphasis: rgb(0xda, 0x36, 0x33),
            subtle: rgba(0xf8, 0x51, 0x49, 0x26),
        },
    }
}

/// 计算一套主题令牌。
///
/// `dark` 表示是否使用深色配色；`accent` 为强调色；`scale_percent` 为 UI 缩放百分比，
/// 作用于字号、控件高度、行高、圆角与阴影等度量，颜色不随缩放变化。
pub fn compute_theme(dark: bool, accent: AccentColor, scale_percent: u32) -> ThemeTokens {
    let palette = if dark { DARK_PALETTE } else { LIGHT_PALETTE };
    let accent = accent_palette(accent, dark);
    let scale = |base: f32| scale_metric(base, scale_percent);
    ThemeTokens {
        bg: palette.bg,
        surface: palette.bg_subtle,
        border: palette.border,
        text: palette.fg,
        muted: palette.fg_muted,
        primary: accent.emphasis,
        // 按 Primer 状态语义，主色悬停保持 accent-emphasis，不加深。
        primary_hover: accent.emphasis,
        danger: palette.danger_emphasis,
        success: palette.success_fg,
        warning: palette.warning_fg,
        radius_md: scale(RADIUS_CARD),
        spacing: SPACING_STEPS.map(|value| scale_metric(value, scale_percent)),
        font_size_md: scale(BASE_FONT_SIZE_MD),
        on_primary: ON_PRIMARY,
        font_size_sm: scale(BASE_FONT_SIZE_SM),
        row_height: scale(TABLE_ROW_HEIGHT_COMPACT),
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
        designer_ruler_bg: palette.bg_subtle,
        designer_ruler_text: palette.fg_muted,
        bg_subtle: palette.bg_subtle,
        bg_inset: palette.bg_inset,
        fg: palette.fg,
        fg_muted: palette.fg_muted,
        fg_subtle: palette.fg_subtle,
        border_muted: palette.border_muted,
        accent_fg: accent.fg,
        accent_emphasis: accent.emphasis,
        accent_subtle: accent.subtle,
        neutral_muted: palette.neutral_muted,
        danger_emphasis: palette.danger_emphasis,
        danger_fg: palette.danger_fg,
        success_fg: palette.success_fg,
        success_emphasis: palette.success_emphasis,
        warning_fg: palette.warning_fg,
        warning_emphasis: palette.warning_emphasis,
        shadow: palette.shadow,
        table_row_selected: palette.table_row_selected,
        radius_control: scale(RADIUS_CONTROL),
        radius_card: scale(RADIUS_CARD),
        radius_login: scale(RADIUS_LOGIN),
        font_title_1: scale(FONT_TITLE_SIZES[0]),
        font_title_2: scale(FONT_TITLE_SIZES[1]),
        font_title_3: scale(FONT_TITLE_SIZES[2]),
        font_title_4: scale(FONT_TITLE_SIZES[3]),
        font_small: scale(BASE_FONT_SMALL),
        control_height: scale(CONTROL_HEIGHT),
        control_height_sm: scale(CONTROL_HEIGHT_SM),
        toolbar_height: scale(TOOLBAR_HEIGHT),
        table_header_height: scale(TABLE_HEADER_HEIGHT),
        table_row_height: scale(TABLE_ROW_HEIGHT),
        table_row_height_compact: scale(TABLE_ROW_HEIGHT_COMPACT),
        table_cell_padding: scale(TABLE_CELL_PADDING),
        shadow_blur_1: scale(SHADOW_BLUR_1),
        shadow_blur_2: scale(SHADOW_BLUR_2),
        shadow_blur_3: scale(SHADOW_BLUR_3),
        shadow_offset_y: scale(SHADOW_OFFSET_Y),
        icon_size: scale(ICON_SIZE),
        icon_size_sm: scale(ICON_SIZE_SM),
        icon_button_size: scale(ICON_BUTTON_SIZE),
        focus_ring_width: scale(FOCUS_RING_WIDTH),
        icon_size_lg: scale(ICON_SIZE_LG),
        page_padding: scale(PAGE_PADDING),
        page_padding_restricted: scale(PAGE_PADDING_RESTRICTED),
        page_max_width: scale(PAGE_MAX_WIDTH),
        form_label_width: scale(FORM_LABEL_WIDTH),
        toolbar_search_width: scale(TOOLBAR_SEARCH_WIDTH),
        sidebar_width: scale(SIDEBAR_WIDTH),
        theme_dialog_width: scale(THEME_DIALOG_WIDTH),
        theme_tile_height: scale(THEME_TILE_HEIGHT),
        shadow_offset_y_lg: scale(SHADOW_OFFSET_Y_LG),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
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
    fn should_use_primer_light_and_dark_tokens() {
        let light = compute_theme(false, AccentColor::Blue, 100);
        assert_eq!(light.bg, Color::from_rgb_u8(0xff, 0xff, 0xff));
        assert_eq!(light.bg_subtle, Color::from_rgb_u8(0xf6, 0xf8, 0xfa));
        assert_eq!(light.bg_inset, Color::from_rgb_u8(0xf6, 0xf8, 0xfa));
        assert_eq!(light.fg, Color::from_rgb_u8(0x24, 0x29, 0x2f));
        assert_eq!(light.fg_muted, Color::from_rgb_u8(0x57, 0x60, 0x6a));
        assert_eq!(light.fg_subtle, Color::from_rgb_u8(0x6e, 0x77, 0x81));
        assert_eq!(light.border, Color::from_rgb_u8(0xd0, 0xd7, 0xde));
        assert_eq!(light.border_muted, Color::from_rgb_u8(0xd0, 0xd7, 0xde));
        assert_eq!(light.accent_fg, Color::from_rgb_u8(0x09, 0x69, 0xda));
        assert_eq!(light.accent_emphasis, Color::from_rgb_u8(0x09, 0x69, 0xda));
        assert_eq!(light.accent_subtle, Color::from_rgb_u8(0xdd, 0xf4, 0xff));
        assert_eq!(
            light.neutral_muted,
            Color::from_argb_u8(0x33, 0xaf, 0xb8, 0xc1)
        );
        assert_eq!(light.danger_emphasis, Color::from_rgb_u8(0xcf, 0x22, 0x2e));
        assert_eq!(light.success_fg, Color::from_rgb_u8(0x1a, 0x7f, 0x37));
        assert_eq!(light.success_emphasis, Color::from_rgb_u8(0x2d, 0xa4, 0x4e));
        assert_eq!(light.warning_fg, Color::from_rgb_u8(0x9a, 0x67, 0x00));
        assert_eq!(light.warning_emphasis, Color::from_rgb_u8(0xbf, 0x87, 0x00));
        assert_eq!(light.shadow, Color::from_rgb_u8(0xd0, 0xd7, 0xde));
        assert_eq!(
            light.table_row_selected,
            Color::from_rgb_u8(0xea, 0xee, 0xf2)
        );

        let dark = compute_theme(true, AccentColor::Blue, 100);
        assert_eq!(dark.bg, Color::from_rgb_u8(0x0d, 0x11, 0x17));
        assert_eq!(dark.bg_subtle, Color::from_rgb_u8(0x16, 0x1b, 0x22));
        assert_eq!(dark.bg_inset, Color::from_rgb_u8(0x01, 0x04, 0x09));
        assert_eq!(dark.fg, Color::from_rgb_u8(0xc9, 0xd1, 0xd9));
        assert_eq!(dark.fg_muted, Color::from_rgb_u8(0x8b, 0x94, 0x9e));
        assert_eq!(dark.fg_subtle, Color::from_rgb_u8(0x6e, 0x76, 0x81));
        assert_eq!(dark.border, Color::from_rgb_u8(0x30, 0x36, 0x3d));
        assert_eq!(dark.border_muted, Color::from_rgb_u8(0x21, 0x26, 0x2d));
        assert_eq!(dark.accent_fg, Color::from_rgb_u8(0x58, 0xa6, 0xff));
        assert_eq!(dark.accent_emphasis, Color::from_rgb_u8(0x1f, 0x6f, 0xeb));
        assert_eq!(
            dark.accent_subtle,
            Color::from_argb_u8(0x26, 0x38, 0x8b, 0xfd)
        );
        assert_eq!(
            dark.neutral_muted,
            Color::from_argb_u8(0x33, 0x6e, 0x76, 0x81)
        );
        assert_eq!(dark.danger_emphasis, Color::from_rgb_u8(0xda, 0x36, 0x33));
        assert_eq!(dark.success_fg, Color::from_rgb_u8(0x3f, 0xb9, 0x50));
        assert_eq!(dark.success_emphasis, Color::from_rgb_u8(0x23, 0x86, 0x36));
        assert_eq!(dark.warning_fg, Color::from_rgb_u8(0xd2, 0x99, 0x22));
        assert_eq!(dark.warning_emphasis, Color::from_rgb_u8(0x9e, 0x6a, 0x03));
        assert_eq!(dark.shadow, Color::from_rgb_u8(0x01, 0x04, 0x09));
        assert_eq!(
            dark.table_row_selected,
            Color::from_rgb_u8(0x21, 0x26, 0x2d)
        );
    }

    #[test]
    fn should_keep_legacy_token_aliases() {
        for dark in [false, true] {
            let tokens = compute_theme(dark, AccentColor::Blue, 100);
            assert_eq!(tokens.primary, tokens.accent_emphasis);
            assert_eq!(tokens.surface, tokens.bg_subtle);
            assert_eq!(tokens.text, tokens.fg);
            assert_eq!(tokens.muted, tokens.fg_muted);
            assert_eq!(tokens.danger, tokens.danger_emphasis);
            assert_eq!(tokens.success, tokens.success_fg);
            assert_eq!(tokens.warning, tokens.warning_fg);
        }
    }

    #[test]
    fn should_use_primer_danger_text_tokens() {
        let light = compute_theme(false, AccentColor::Blue, 100);
        assert_eq!(light.danger_fg, Color::from_rgb_u8(0xcf, 0x22, 0x2e));
        let dark = compute_theme(true, AccentColor::Blue, 100);
        assert_eq!(dark.danger_fg, Color::from_rgb_u8(0xf8, 0x51, 0x49));
        // 深色下文字红必须亮于填充红，避免危险文本对比度低于 AA。
        assert_ne!(dark.danger, dark.danger_fg);
    }

    #[test]
    fn should_map_all_accent_variants_in_both_schemes() {
        for dark in [false, true] {
            for accent in [
                AccentColor::Blue,
                AccentColor::Purple,
                AccentColor::Green,
                AccentColor::Orange,
                AccentColor::Red,
            ] {
                let tokens = compute_theme(dark, accent, 100);
                assert_eq!(tokens.primary, tokens.accent_emphasis);
                if dark {
                    // 深色文字色与填充色分离，避免强调色填充值直接作文本。
                    assert_ne!(tokens.accent_fg, tokens.accent_emphasis, "{accent:?}");
                    assert!(
                        tokens.accent_subtle.to_argb_u8().alpha < 255,
                        "{accent:?} dark subtle must be translucent"
                    );
                } else {
                    assert_eq!(tokens.accent_fg, tokens.accent_emphasis);
                    assert_eq!(tokens.accent_subtle.to_argb_u8().alpha, 255);
                }
            }
        }
    }

    #[test]
    fn should_use_primer_typography_and_radii() {
        let tokens = compute_theme(false, AccentColor::Blue, 100);
        assert_eq!(tokens.font_title_1, 28.0);
        assert_eq!(tokens.font_title_2, 24.5);
        assert_eq!(tokens.font_title_3, 21.0);
        assert_eq!(tokens.font_title_4, 17.5);
        assert_eq!(tokens.font_small, 11.2);
        assert_eq!(tokens.control_height_sm, 26.0);
        assert_eq!(tokens.table_header_height, 40.0);
        assert_eq!(tokens.table_row_height_compact, 32.0);
        assert_eq!(tokens.table_cell_padding, 7.0);
        assert_eq!(tokens.radius_control, 4.0);
        assert_eq!(tokens.radius_card, 6.0);
        assert_eq!(tokens.radius_login, 12.0);
        assert_eq!(tokens.shadow_blur_1, 2.0);
        assert_eq!(tokens.shadow_blur_2, 8.0);
        assert_eq!(tokens.shadow_blur_3, 12.0);
        assert_eq!(tokens.shadow_offset_y, 2.0);

        let scaled = compute_theme(false, AccentColor::Blue, 200);
        assert_eq!(scaled.font_title_1, 56.0);
        assert_eq!(scaled.radius_login, 24.0);
        assert_eq!(scaled.shadow_blur_3, 24.0);
        assert_eq!(scaled.shadow_offset_y, 4.0);
        assert_eq!(scaled.control_height_sm, 52.0);
    }

    #[test]
    fn should_scale_all_component_metrics() {
        let at_100 = compute_theme(false, AccentColor::Blue, 100);
        let at_200 = compute_theme(false, AccentColor::Blue, 200);
        assert_eq!(at_100.control_height, 33.0);
        assert_eq!(at_200.control_height, 66.0);
        assert_eq!(at_100.toolbar_height, 40.0);
        assert_eq!(at_200.toolbar_height, 80.0);
        assert_eq!(at_100.table_row_height, 42.0);
        assert_eq!(at_200.table_row_height, 84.0);
        assert_eq!(at_100.table_cell_padding, 7.0);
        assert_eq!(at_200.table_cell_padding, 14.0);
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

    /// 页面/表单/工具栏专用令牌在 100% 下取设计值，并随 UI 缩放折算。
    #[test]
    fn should_scale_page_and_form_tokens() {
        let tokens = compute_theme(false, AccentColor::Blue, 100);
        assert_eq!(tokens.page_padding, 5.0);
        assert_eq!(tokens.page_padding_restricted, 50.0);
        assert_eq!(tokens.page_max_width, 800.0);
        assert_eq!(tokens.form_label_width, 130.0);
        assert_eq!(tokens.toolbar_search_width, 220.0);
        assert_eq!(tokens.icon_size_lg, 24.0);
        assert_eq!(tokens.shadow_offset_y_lg, 4.0);

        let scaled = compute_theme(false, AccentColor::Blue, 200);
        assert_eq!(scaled.page_padding, 10.0);
        assert_eq!(scaled.page_padding_restricted, 100.0);
        assert_eq!(scaled.page_max_width, 1600.0);
        assert_eq!(scaled.form_label_width, 260.0);
        assert_eq!(scaled.toolbar_search_width, 440.0);
        assert_eq!(scaled.icon_size_lg, 48.0);
        assert_eq!(scaled.shadow_offset_y_lg, 8.0);
        // 侧栏与主题弹窗几何随 UI 缩放折算（200% 时 540/1040/176，50% 时减半）。
        assert_eq!(tokens.sidebar_width, 270.0);
        assert_eq!(tokens.theme_dialog_width, 520.0);
        assert_eq!(tokens.theme_tile_height, 88.0);
        assert_eq!(scaled.sidebar_width, 540.0);
        assert_eq!(scaled.theme_dialog_width, 1040.0);
        assert_eq!(scaled.theme_tile_height, 176.0);
        let half = compute_theme(false, AccentColor::Blue, 50);
        assert_eq!(half.sidebar_width, 135.0);
        assert_eq!(half.theme_dialog_width, 260.0);
        assert_eq!(half.theme_tile_height, 44.0);
    }

    /// 基础控件必须引用主题令牌，不得回退到旧的 32px 字面量高度。
    #[test]
    fn should_not_use_legacy_literal_heights_in_base_widgets() {
        let widgets = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui/widgets");
        for file in [
            "button.slint",
            "input.slint",
            "tabs.slint",
            "form_row.slint",
            "combo_box.slint",
            "searchable_combo.slint",
        ] {
            let source = std::fs::read_to_string(widgets.join(file)).unwrap();
            assert!(!source.contains("height: 32px;"), "{file} still uses 32px");
        }
        // 下拉控件与输入框同高同圆角，必须显式引用令牌而不只是删除旧字面量。
        for file in ["combo_box.slint", "searchable_combo.slint"] {
            let source = std::fs::read_to_string(widgets.join(file)).unwrap();
            assert!(
                source.contains("height: Theme.control-height;"),
                "{file} must use control-height"
            );
            assert!(
                source.contains("border-radius: Theme.radius-control;"),
                "{file} must use radius-control"
            );
        }
    }

    /// 所有使用 FormDialogFrame 的业务弹窗必须把右上关闭 X 纳入 Tab 循环，
    /// 保证关闭按钮键盘可达（Tab 进入边界、Shift+Tab 反向进入）。
    #[test]
    fn should_include_close_button_in_form_dialog_focus_cycles() {
        let dialogs = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui/dialogs");
        let mut checked = 0;
        for entry in std::fs::read_dir(&dialogs).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("slint") {
                continue;
            }
            let source = std::fs::read_to_string(&path).unwrap();
            if !source.contains("form_dialog_frame.slint") {
                continue;
            }
            let name = path.file_name().unwrap().to_string_lossy();
            assert!(
                source.contains("frame.close-has-focus"),
                "{name} missing close-has-focus"
            );
            assert!(
                source.contains("frame.focus-close"),
                "{name} missing focus-close"
            );
            checked += 1;
        }
        // 识别日志详情弹窗因正文需随窗口高度伸缩而使用自有弹窗框架（不再引用 FormDialogFrame），
        // 其字段与两个关闭入口的 Tab 循环由 `pages::ocr_log` 的静态契约测试覆盖。
        assert!(
            checked >= 15,
            "expected at least 15 FormDialogFrame dialogs, found {checked}"
        );
    }

    /// FormRow 布局契约：标签固定 130px、右侧控件横向伸展；禁止主轴向 start 对齐
    /// 导致控件按首选宽塌缩（R13 实证：Input 曾缩为 8px）。
    #[test]
    fn should_keep_form_row_stretch_contract() {
        let source = include_str!("../ui/widgets/form_row.slint");
        assert!(
            !source.contains("alignment: start"),
            "FormRow 不得用 alignment: start 阻止横向伸展"
        );
        assert!(source.contains("min-width: Theme.form-label-width"));
        assert!(source.contains("preferred-width: Theme.form-label-width"));
        assert!(source.contains("max-width: Theme.form-label-width"));
        assert!(source.contains("horizontal-stretch: 1"));
        assert!(source.contains("min-width: 0px"));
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

    /// 递归遍历 Slint 源文件；`visitor` 收到文件路径与源码。
    fn visit_slint_sources(dir: &Path, visitor: &mut impl FnMut(&Path, &str)) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                visit_slint_sources(&path, visitor);
            } else if path.extension().and_then(|ext| ext.to_str()) == Some("slint") {
                let source = fs::read_to_string(&path).unwrap();
                visitor(&path, &source);
            }
        }
    }

    /// 可见文案不得再出现打包字体缺字的 Unicode 符号（P-302 收口）：
    /// `▾/▴/▸/◉/✎/✕/＋/↑/↓/←/▤/≡/⚠` 等必须以 Feather/Material 图标或 Inter/CJK
    /// 覆盖的字形表达；扫描时忽略 `//` 行注释，避免注释中的对照说明误报。
    /// 允许保留的可见字符：`✓`（勾选）、`−`（部分选中）、`×`（关闭/乘号）、`○/ƒ`
    /// （源设计器字段类型标记）、中文全角标点与 `＋` 之外的 CJK 符号。
    #[test]
    fn should_not_use_unsupported_unicode_glyphs_in_visible_slint_text() {
        const DISALLOWED: &[char] = &[
            '\u{25be}', '\u{25b4}', '\u{25b8}', '\u{25c9}', '\u{270e}', '\u{2715}', '\u{ff0b}',
            '\u{2191}', '\u{2193}', '\u{2190}', '\u{25a4}', '\u{2261}', '\u{26a0}', '\u{25a5}',
            '\u{25a6}', '\u{25a3}', '\u{229e}', '\u{229f}', '\u{2630}', '\u{2263}', '\u{25ad}',
            '\u{25d4}', '\u{25ac}', '\u{2307}',
        ];
        let ui = Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
        let mut offenders = Vec::new();
        let mut scanned = 0;
        visit_slint_sources(&ui, &mut |path, source| {
            scanned += 1;
            for (line_no, line) in source.lines().enumerate() {
                let visible = line.split("//").next().unwrap_or("");
                if let Some(ch) = DISALLOWED.iter().find(|ch| visible.contains(**ch)) {
                    offenders.push(format!(
                        "{}:{} 含禁用字形 U+{:04X}",
                        path.display(),
                        line_no + 1,
                        *ch as u32
                    ));
                }
            }
        });
        assert!(scanned > 50, "应扫描到全部 Slint 源文件，实际 {scanned}");
        assert!(
            offenders.is_empty(),
            "可见文案含禁用字形：\n{}",
            offenders.join("\n")
        );
    }
}
