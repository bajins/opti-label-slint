//! 渲染 plan：坐标模式、分页与绘制项。
//!
//! 以「左上原点、pt 单位、`Vec<PagePlan>`」统一表达 LegacyPdf 与 Graphics 两种坐标模式的
//! 布局结果，并把模板组件与数据绑定转换为与后端无关的绘制项；光栅与 PDF 后端只消费 plan。
//!
//! 模块分工：`plan` 定义共享数据模型（坐标模式、输入、页计划、绘制项与毫米转点系数）；
//! `groups` 提供 Graphics 模式的组件分组；`graphics` 移植 Graphics 渲染器的分页计划；
//! `legacy` 移植 PDF 生成器的分页布局（页槽、表格/footer 续画与旋转）；`color`/`image`
//! 提供颜色解析与图片解码；`ops` 按两种模式的绘制顺序装配组件绘制项并完成数据绑定。

pub mod color;
pub mod graphics;
pub mod groups;
pub mod image;
pub mod legacy;
pub mod ops;
pub mod plan;

pub use color::color_from_str;
pub use graphics::{
    LabelPlan, build_plan_graphics, build_plan_graphics_with_env, paginate_graphics,
};
pub use groups::{GraphicsGroups, group_graphics};
pub use legacy::{
    LegacyComponentLayout, LegacyComponentRole, LegacyEvent, LegacyLayout, LegacyPageLayout,
    LegacySlotLayout, LegacyTableRectKind, LegacyTableRectLayout, build_legacy_layout,
    build_legacy_layout_with_env, build_plan_legacy, build_plan_legacy_with_env,
};
pub use ops::{
    LabelEmitMode, emit_label, emit_label_with_env, emit_legacy_page, emit_legacy_page_with_env,
};
pub use plan::{
    BorderType, CoordinateMode, DrawItem, POINTS_PER_MM, PagePlan, PathCommand, RectPt,
    RenderInput, RenderPlan, Rgba, StrokeStyle, to_points,
};
