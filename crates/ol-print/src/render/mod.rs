//! 渲染 plan：坐标模式、分页与绘制项。
//!
//! 以「左上原点、pt 单位、`Vec<PagePlan>`」统一表达 LegacyPdf 与 Graphics 两种坐标模式的
//! 布局结果，并把模板组件与数据绑定转换为与后端无关的绘制项；光栅与 PDF 后端只消费 plan。
//!
//! 模块分工：`plan` 定义共享数据模型（坐标模式、输入、页计划、绘制项与毫米转点系数）；
//! `groups` 提供 Graphics 模式的组件分组；`graphics` 移植 Graphics 渲染器的分页计划；
//! `legacy` 移植 PDF 生成器的分页布局（页槽、表格/footer 续画与旋转）。
//! 两种模式的组件绘制项由后续模块填充。

pub mod graphics;
pub mod groups;
pub mod legacy;
pub mod plan;

pub use graphics::{LabelPlan, build_plan_graphics, paginate_graphics};
pub use groups::{GraphicsGroups, group_graphics};
pub use legacy::{
    LegacyComponentLayout, LegacyComponentRole, LegacyEvent, LegacyLayout, LegacyPageLayout,
    LegacySlotLayout, LegacyTableRectKind, LegacyTableRectLayout, build_legacy_layout,
    build_plan_legacy,
};
pub use plan::{
    BorderType, CoordinateMode, DrawItem, POINTS_PER_MM, PagePlan, PathCommand, RectPt,
    RenderInput, RenderPlan, Rgba, StrokeStyle, to_points,
};
