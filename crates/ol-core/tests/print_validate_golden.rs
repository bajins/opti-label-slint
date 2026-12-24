//! 打印模板保存校验 Golden：逐例比较错误目标、顺序与中文提示。
//!
//! 夹具由源 Java 校验器生成，测试只读；`model` 使用组件下标或 `null`（纸张错误）。

use std::fs;
use std::path::{Path, PathBuf};

use ol_core::print::model::{PrintModel, PrintPanel};
use ol_core::print::validate::{ValidationTarget, validate_save};
use serde::Deserialize;
use serde_json::{Value, json};

/// 单个校验输入。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ValidateCase {
    paper: Option<PrintModel>,
    models: Vec<PrintModel>,
    paper_w: f32,
    paper_h: f32,
}

/// 返回校验夹具根目录。
fn fixture_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("print")
}

/// 读取 JSON 文件。
///
/// 形参 `path`：JSON 文件路径。
fn read_json(path: &Path) -> Value {
    let text = fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("读取 JSON 失败 {}: {error}", path.display()));
    serde_json::from_str(&text)
        .unwrap_or_else(|error| panic!("解析 JSON 失败 {}: {error}", path.display()))
}

#[test]
fn should_match_all_validate_goldens() {
    let cases_dir = fixture_root().join("cases").join("validate");
    let mut cases: Vec<PathBuf> = fs::read_dir(&cases_dir)
        .unwrap_or_else(|error| panic!("读取目录失败 {}: {error}", cases_dir.display()))
        .map(|entry| entry.expect("目录项应可读取").path())
        .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("json"))
        .collect();
    cases.sort();
    assert_eq!(cases.len(), 11, "校验 Golden 应包含 11 个用例");

    for case_path in cases {
        let case: ValidateCase = serde_json::from_value(read_json(&case_path))
            .unwrap_or_else(|error| panic!("解析用例失败 {}: {error}", case_path.display()));
        let errors = validate_save(
            Option::<&PrintPanel>::None,
            case.paper.as_ref(),
            &case.models,
            case.paper_w,
            case.paper_h,
        );
        let actual: Vec<Value> = errors
            .iter()
            .map(|error| {
                let model = match error.target {
                    ValidationTarget::Paper => {
                        if case.paper.is_some() {
                            json!("paper")
                        } else {
                            Value::Null
                        }
                    }
                    ValidationTarget::Model(index) => json!(index),
                };
                json!({"model": model, "message": error.message})
            })
            .collect();
        let name = case_path
            .file_stem()
            .expect("用例应有文件名")
            .to_string_lossy();
        let golden_path = fixture_root()
            .join("golden")
            .join("validate")
            .join(format!("{name}.json"));
        let expected = read_json(&golden_path);
        assert_eq!(
            json!({"errors": actual}),
            expected,
            "{} 的校验结果不一致",
            case_path.display()
        );
    }
}
