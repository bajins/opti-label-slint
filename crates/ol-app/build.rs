//! 构建脚本：把 Slint 界面编译为 Rust 代码。界面属于应用本体，编译失败必须直接中止构建，
//! 而不是让后续编译在缺失生成代码的情况下继续。

fn main() {
    if let Err(error) = slint_build::compile("ui/app.slint") {
        panic!("Slint UI 编译失败：{error}");
    }
    // Slint 编译器会跟随 import 生成依赖清单；整目录兜底可覆盖新增的页面与控件文件。
    println!("cargo:rerun-if-changed=ui");
}
