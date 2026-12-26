//! 打印模板设计器纯逻辑层。
//!
//! 本模块承载设计器与界面无关的判定：模板加载/保存 round-trip、旧词汇迁移与
//! 工具箱控件的默认几何/内容。后续画布、属性、数据与详情页任务只消费这里的接口，
//! Slint 视图不直接拼装或改写打印模型 JSON。

pub mod commands;
pub mod geometry;
pub mod history;
pub mod model;
pub mod snap;
pub mod toolbox;
