//! 构建脚本：把 Slint 界面编译为 Rust 代码，并注入编译期 Rust 版本信息。
//! 界面属于应用本体，编译失败必须直接中止构建，而不是让后续编译在缺失生成代码的情况下继续。

/// 查询 rustc 版本：执行 `rustc --version` 并取首个非空行；失败回退 `"unknown"`。
fn detect_rustc_version() -> String {
    std::process::Command::new("rustc")
        .arg("--version")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| {
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "unknown".to_owned())
}

fn main() {
    // 关于弹窗展示的 Rust 版本；构建期读取一次，避免运行时再次拉起进程。
    println!(
        "cargo:rustc-env=OL_RUSTC_VERSION={}",
        detect_rustc_version()
    );
    if let Err(error) = slint_build::compile("ui/app.slint") {
        panic!("Slint UI 编译失败：{error}");
    }
    // Slint 编译器会跟随 import 生成依赖清单；整目录兜底可覆盖新增的页面与控件文件。
    println!("cargo:rerun-if-changed=ui");
}
