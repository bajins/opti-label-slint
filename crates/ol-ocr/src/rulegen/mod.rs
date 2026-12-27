//! 规则工作台模型层：OCR 文本行/二维码双轨标记状态、段配置与确认计划收集。
//!
//! 核心逻辑：`model` 持有行轨（OCR 文本行文本、行框与字符偏移命中模型、每行段与
//! 忽略通配区间、行/主规则手改锁）与码轨（多码内容、选中码、码段与忽略区间、主表
//! 规则手改锁），提供拖选注册（同区间复制）、双击取消、清除标记、忽略未标、档位/
//! 目标字段/替换规则配置、字段级同步、回显注册、组号重排、锚点模式与变更快照；
//! `confirm` 把工作台各字段来源聚合为确认计划（字段级覆盖/新增/未生成保留/备注保留、
//! 双主规则回填与清除意图、冲突与覆盖统计），只产出计划不落库；`segment` 定义段与
//! 折叠区间值对象、UTF-16 偏移口径与折叠/互斥区间运算；`tier` 定义字符类型档位；
//! `regex_compose`/`qr_compose` 分别合成行轨正则与主表码模板规则（共享 `compose_support`
//! 的区间分类/折叠/归并），`revert` 反解忽略通配区间，`master` 暴露模型的行规则与
//! 双主规则合成入口。
//! 设计意图：本层不依赖 Slint 与数据库，合成/回显算法为纯函数并消费模型暴露的合成
//! 输入与锁状态；UI 只渲染快照并回传行列坐标/选段偏移。

mod compose_support;
pub mod confirm;
mod master;
pub mod model;
pub mod qr_compose;
pub mod regex_compose;
pub mod revert;
pub mod segment;
pub mod tier;

pub use confirm::{
    AppliedRule, ApplySummary, ConfirmCollector, ConfirmPlan, ConflictRule, FieldSource,
    FieldSourceGroup, MasterRulePlan, PlanStatistics, PlannedRule, RuleBase, initial_master_rule,
    master_rule_plan_from_edit,
};
pub use model::{
    ANCHOR_GAP, CharBounds, LineBounds, LineComposeInput, LineHit, LineSnapshot, LineTrack,
    QrComposeInput, QrEntry, QrOrigin, QrSnapshot, QrTrack, TextLine, WorkbenchModel,
    WorkbenchSnapshot,
};
pub use qr_compose::{
    InvalidMarkedRange, MarkedRange, QrComposition, QrFragment, compose_template_ranges,
    count_qr_hits, extract_groups, sanitize_qr_content,
};
pub use regex_compose::{ComposedRegex, RangeMark, compose_named_ranges};
pub use revert::revert_ignored_ranges;
pub use segment::{FoldedRange, LineMark, QrMark, SegSource, SegmentConfig, SegmentEntry};
pub use tier::ValueTier;
