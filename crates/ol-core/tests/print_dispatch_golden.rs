//! P3a 打印指令分派 Golden 校验：占位符路径逐字节对齐源 `InstructionPrintUtil.doPrint`，
//! 显式格式生成路径逐字节对齐源 `ZplInstructionGenerator.generate`。
//!
//! 读取仓库内 `tests/fixtures/print/cases/dispatch/*.json` 与 `golden/dispatch/*.json`：
//! `generator_zpl_raw` 将 `generator.panel` 序列化为 JSON 模板字节并走显式格式（`json`）生成，
//! 其余用例将模板与数据行交给 `ol_core::print::dispatch::render_instruction_frames` 的占位符
//! 路径，解码 Golden 的 `frames`（Base64）后逐字节比对。夹具是源实现的字节级真理来源，
//! 本测试只读不写。

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use chrono::NaiveDate;
use ol_core::crypto::b64_decode_java;
use ol_core::print::context::InstructionEnv;
use ol_core::print::context::PdfPrintContext;
use ol_core::print::data::PrintData;
use ol_core::print::dispatch::render_instruction_frames;
use ol_core::print::instruction::InstructionKind;
use serde_json::Value;

/// 夹具根目录：`crates/ol-core/tests/fixtures/print`。
fn fixture_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("print")
}

/// 列出目录下的 `.json` 文件并按文件名排序。
///
/// 形参 `dir`：待枚举的目录。
fn json_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("读取目录失败 {}: {error}", dir.display()))
        .map(|entry| entry.expect("目录项应可读取").path())
        .filter(|path| {
            path.extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extension == "json")
        })
        .collect();
    files.sort();
    files
}

/// 读取并解析 JSON 文件（保持对象键序）。
///
/// 形参 `path`：JSON 文件路径。
fn read_json(path: &Path) -> Value {
    let text = fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("读取 JSON 失败 {}: {error}", path.display()));
    serde_json::from_str(&text)
        .unwrap_or_else(|error| panic!("解析 JSON 失败 {}: {error}", path.display()))
}

/// 按 `toolName` 映射指令语言。
///
/// 形参 `tool`：用例中的工具名（`ZPL`/`TSPL`/`EPL`/`ESCPOS`）。
fn kind_for_tool(tool: &str) -> InstructionKind {
    match tool {
        "ZPL" => InstructionKind::Zpl,
        "TSPL" => InstructionKind::Tspl,
        "EPL" => InstructionKind::Epl,
        "ESCPOS" => InstructionKind::EscPos,
        other => panic!("未知 toolName: {other}"),
    }
}

/// 从用例构造打印数据行列表（保持对象键序）。
///
/// 形参 `case`：用例根节点。
fn case_datas(case: &Value) -> Vec<PrintData> {
    case.get("printDatas")
        .and_then(Value::as_array)
        .map(|rows| rows.iter().filter_map(Value::as_object).cloned().collect())
        .unwrap_or_default()
}

/// 解码 Golden 中的帧列表（Base64 字符串数组）。
///
/// 形参 `golden`：Golden 根节点。
fn golden_frames(golden: &Value) -> Vec<Vec<u8>> {
    golden
        .get("frames")
        .and_then(Value::as_array)
        .map(|frames| {
            frames
                .iter()
                .map(|frame| {
                    let text = frame.as_str().expect("Golden 帧应为 Base64 字符串");
                    b64_decode_java(text).expect("Golden 帧应为合法 Base64")
                })
                .collect()
        })
        .unwrap_or_default()
}

/// 固定指令环境：2026-01-02 03:04:05（东八区）与空系统参数。
fn fixed_env() -> InstructionEnv {
    InstructionEnv {
        now: NaiveDate::from_ymd_opt(2026, 1, 2)
            .and_then(|date| date.and_hms_opt(3, 4, 5))
            .expect("测试时间字面量应合法"),
        tz_offset_seconds: 8 * 3600,
        sys_params: Default::default(),
    }
}

#[test]
fn should_match_dispatch_placeholder_goldens_byte_for_byte() {
    let root = fixture_root();
    let cases_dir = root.join("cases").join("dispatch");
    let goldens_dir = root.join("golden").join("dispatch");
    let cases = json_files(&cases_dir);
    assert!(
        cases.len() >= 6,
        "dispatch 用例数 {} 低于计划最低覆盖 6",
        cases.len()
    );
    let ctx = PdfPrintContext::create_default();
    let env = fixed_env();
    let mut seen = BTreeSet::new();
    for case_path in cases {
        let case = read_json(&case_path);
        let name = case_path
            .file_stem()
            .expect("用例应有文件名")
            .to_string_lossy()
            .into_owned();
        seen.insert(name.clone());

        let tool = case["toolName"].as_str().unwrap_or_default();
        let kind = kind_for_tool(tool);
        let golden = read_json(&goldens_dir.join(format!("{name}.json")));
        let expected = golden_frames(&golden);

        if name == "generator_zpl_raw" {
            // 显式格式路径：用例 `generator` 节点给出面板与数据，序列化面板为 JSON 模板字节，
            // 经 `decode_by_name("json")` 解码后由 ZPL 生成器产出单帧。
            let generator = &case["generator"];
            let panel_bytes = serde_json::to_vec(&generator["panel"])
                .unwrap_or_else(|error| panic!("{name} 的 panel 序列化失败: {error}"));
            let gen_datas: Vec<PrintData> = generator
                .get("datas")
                .and_then(Value::as_array)
                .map(|rows| rows.iter().filter_map(Value::as_object).cloned().collect())
                .unwrap_or_default();
            let actual =
                render_instruction_frames(kind, Some("json"), &panel_bytes, &gen_datas, &ctx, &env)
                    .unwrap_or_else(|error| panic!("{name} 的显式格式生成路径不应失败: {error}"));
            assert_eq!(actual.len(), 1, "{name} 的显式格式生成路径应产生单帧");
            assert_eq!(
                actual,
                expected,
                "{name} 的生成器帧与 Golden 不一致（actual={:?}, expected={:?}）",
                actual
                    .iter()
                    .map(|frame| String::from_utf8_lossy(frame).into_owned())
                    .collect::<Vec<_>>(),
                expected
                    .iter()
                    .map(|frame| String::from_utf8_lossy(frame).into_owned())
                    .collect::<Vec<_>>()
            );
            continue;
        }

        let template = case["template"].as_str().unwrap_or_default();
        let datas = case_datas(&case);

        // 占位符路径：不传模板格式（未注册/缺省均走 #key# 替换）。
        let actual = render_instruction_frames(kind, None, template.as_bytes(), &datas, &ctx, &env)
            .unwrap_or_else(|error| panic!("{name} 的占位符路径不应失败: {error}"));
        assert_eq!(
            actual,
            expected,
            "{name} 的占位符帧与 Golden 不一致（actual={:?}, expected={:?}）",
            actual
                .iter()
                .map(|frame| String::from_utf8_lossy(frame).into_owned())
                .collect::<Vec<_>>(),
            expected
                .iter()
                .map(|frame| String::from_utf8_lossy(frame).into_owned())
                .collect::<Vec<_>>()
        );
    }

    assert!(
        seen.contains("generator_zpl_raw"),
        "dispatch 用例缺少 generator_zpl_raw（ZPL 显式格式生成路径）"
    );
    for required in [
        "placeholder_empty_datas",
        "placeholder_empty_template",
        "placeholder_multi_rows",
        "placeholder_multi_vars",
        "placeholder_special_chars",
        "placeholder_utf8",
    ] {
        assert!(
            seen.contains(required),
            "dispatch 占位符用例缺少 {required}"
        );
    }
}
