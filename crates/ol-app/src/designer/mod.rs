//! 打印模板设计器纯逻辑层。
//!
//! 本模块承载设计器与界面无关的判定：模板加载/保存 round-trip、旧词汇迁移、
//! 工具箱控件默认值、几何/命中/吸附、命令与撤销栈、设计器状态中枢与变更通知、
//! 画布交互状态机（预览与释放一次提交）、快捷键映射与状态栏文本。后续画布渲染、
//! 属性、数据与详情页任务只消费这里的接口，Slint 视图不直接拼装或改写打印模型 JSON。

#[cfg(test)]
mod acceptance;
pub mod calc_field;
pub mod canvas;
pub mod commands;
pub mod context;
pub mod data;
pub mod dataset_fetch;
pub mod datasource;
pub mod geometry;
pub mod history;
pub mod model;
pub mod panes;
pub mod password;
pub mod print_dialog;
pub mod print_model_util;
pub mod property;
pub mod shortcuts;
pub mod snap;
pub mod status;
pub mod toolbar;
pub mod toolbox;
pub mod view;
