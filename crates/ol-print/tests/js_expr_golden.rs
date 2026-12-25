//! JS 表达式 Java Golden 对拍。
//!
//! 读取 `tests/fixtures/render/golden/js_expr` 下的 Java 实测量（源
//! `JsExpressionEvaluator.transformStr` 配合 exp4j 0.4.8 生成），逐条断言
//! `transform_str` 的输出与 Java 逐字一致：括号配对顺序、`substr` 1 基右含截取、
//! 变量保留带方括号、exp4j 可求值集合与 `Double.toString` 数值格式。
//!
//! 本测试不联网、不写文件；Golden 数量固定为 49，增减用例须同步重新生成 Java 夹具。

use std::fs;
use std::path::{Path, PathBuf};

use ol_print::expression::transform_str;
use serde_json::Value;

/// `js_expr` Golden 目录。
fn golden_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("render")
        .join("golden")
        .join("js_expr")
}

/// 列出目录下全部 `.json` 夹具并按文件名排序。
///
/// 形参 `dir`：Golden 目录。
fn list_goldens(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .expect("js_expr Golden 目录应可读取")
        .map(|entry| entry.expect("目录项应可读取").path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .collect();
    files.sort();
    files
}

#[test]
fn should_match_all_java_js_expr_goldens() {
    let files = list_goldens(&golden_dir());
    assert_eq!(
        files.len(),
        49,
        "js_expr Golden 数量应为 49（与 Java 生成器输出一致）"
    );
    let mut failures = Vec::new();
    for path in &files {
        let bytes = fs::read(path).expect("js_expr Golden 应可读取");
        let golden: Value = serde_json::from_slice(&bytes).expect("js_expr Golden 应为合法 JSON");
        let input = golden["input"]
            .as_str()
            .expect("js_expr Golden 缺少字符串字段 input");
        let expected = golden["output"]
            .as_str()
            .expect("js_expr Golden 缺少字符串字段 output");
        let actual = transform_str(input);
        if actual != expected {
            let name = path.file_name().map_or_else(
                || path.display().to_string(),
                |name| name.to_string_lossy().into(),
            );
            failures.push(format!(
                "{name}: input={input:?} expected={expected:?} actual={actual:?}"
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "js_expr Golden 不一致（{} 例）：\n{}",
        failures.len(),
        failures.join("\n")
    );
}
