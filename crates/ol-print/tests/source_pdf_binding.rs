//! pdfium 绑定失败路径测试。
//!
//! 本用例单独放在独立测试二进制中：pdfium-render 的动态库绑定是进程级一次性初始化，
//! 与 `source_golden.rs` 中可能成功绑定的 PDF 用例同进程会互相影响。这里只验证
//! 指向不存在目录时返回 `pdfium 动态库未找到: {path}` 内部错误且不 panic，不依赖本机
//! 是否安装 pdfium。

use std::env;
use std::process;

use ol_core::error::AppError;
use ol_print::source::rasterize_pdf;
use pdfium_render::prelude::Pdfium;

/// 缺库时返回带完整动态库路径的内部错误。
#[test]
fn should_fail_with_missing_pdfium_library_path() {
    let dir = env::temp_dir().join(format!("ol-print-pdfium-missing-{}-{}", process::id(), 0));
    // 刻意不创建目录，保证动态库路径不存在。
    let expected = Pdfium::pdfium_platform_library_name_at_path(&dir);
    let error = rasterize_pdf(b"%PDF-1.4", 96.0, Some(&dir)).expect_err("缺少动态库必须返回错误");
    assert_eq!(
        error,
        AppError::internal(format!("pdfium 动态库未找到: {}", expected.display()))
    );
}
