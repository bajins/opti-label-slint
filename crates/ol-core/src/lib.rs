//! `ol-core` 承载 Opti-Label 的核心领域能力（配置、错误、兼容层、许可、数据库与仓储等）。
//!
//! 模块随后续实现任务逐步加入。

pub mod audit;
pub mod config;
pub mod crypto;
pub mod db;
pub mod dbpass;
pub mod error;
pub mod excel;
pub mod fingerprint;
#[cfg(windows)]
mod fingerprint_win;
mod hex;
pub mod javacompat;
pub mod license;
pub mod license_service;
pub mod logging;
pub mod model;
pub mod ocr_no;
pub mod paging;
pub mod perf;
pub mod print;
pub mod qrtext;
pub mod rule;
pub mod service;
pub mod single_instance;
