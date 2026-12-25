//! P3b 渲染 Golden 夹具清单校验。
//!
//! 只读取仓库内 `tests/fixtures/render`：逐条核对 `MANIFEST.sha256` 与文件 SHA256，
//! 统计各组用例数并断言最低覆盖，确认每个用例都有对应 Golden 且 Golden 无孤立文件。
//! 本测试不联网、不调用 Java，也不写入任何文件。

use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// 夹具根目录：`crates/ol-print/tests/fixtures/render`。
fn fixture_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("render")
}

/// 递归列出目录下所有普通文件，返回相对 `root` 的 `/` 分隔路径，并按路径排序。
fn list_files(root: &Path) -> Vec<String> {
    let mut result = Vec::new();
    collect_files(root, root, &mut result);
    result.sort();
    result
}

/// 递归收集文件相对路径。
fn collect_files(root: &Path, dir: &Path, result: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_files(root, &path, result);
        } else if path.is_file() {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            result.push(rel);
        }
    }
}

/// 计算文件字节的 SHA256 小写十六进制。
fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// 读取并解析 MANIFEST，返回相对 `golden/` 的路径到 SHA256 的映射。
fn read_manifest(path: &Path) -> Vec<(String, String)> {
    let text = fs::read_to_string(path).expect("MANIFEST.sha256 应可读取");
    let mut entries = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let (hash, rel) = line
            .split_once("  ")
            .unwrap_or_else(|| panic!("MANIFEST 行格式应为 '<sha256>  <path>': {line}"));
        assert_eq!(
            hash.len(),
            64,
            "MANIFEST 哈希应为 64 位小写十六进制: {line}"
        );
        assert!(
            hash.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "MANIFEST 哈希应为小写十六进制: {line}"
        );
        let golden_rel = rel
            .strip_prefix("golden/")
            .unwrap_or_else(|| panic!("MANIFEST 路径应以 golden/ 开头: {line}"));
        entries.push((golden_rel.to_string(), hash.to_string()));
    }
    entries
}

/// 统计某目录下指定扩展名的用例文件主干名。
fn case_stems(dir: &Path, ext: &str) -> Vec<String> {
    let mut stems: Vec<String> = list_files(dir)
        .into_iter()
        .filter(|rel| !rel.contains('/') && rel.ends_with(ext))
        .map(|rel| rel.trim_end_matches(ext).to_string())
        .collect();
    stems.sort();
    stems
}

/// 取相对路径去掉最后扩展名后的主干（仅处理同一目录下的文件名）。
fn golden_rel_for_case(case_rel: &str, golden_ext: &str) -> String {
    let dot = case_rel.rfind('.').unwrap_or(case_rel.len());
    format!("{}{golden_ext}", &case_rel[..dot])
}

/// 校验单组用例与 Golden 的一一对应关系并返回用例数。
fn assert_group(
    root: &Path,
    group: &str,
    case_ext: &str,
    golden_ext: &str,
    golden_keys: &BTreeSet<String>,
) -> usize {
    let case_dir = root.join("cases").join(group);
    let stems = case_stems(&case_dir, case_ext);
    for stem in &stems {
        let expected = format!(
            "{}/{}",
            group,
            golden_rel_for_case(&format!("{stem}{case_ext}"), golden_ext)
        );
        assert!(
            golden_keys.contains(&expected),
            "用例 {group}/{stem}{case_ext} 缺少对应 Golden: {expected}"
        );
    }
    stems.len()
}

/// 各组固定用例数：夹具增删必须同步修改本断言，确保覆盖变化经过审查。
const BARCODE_TEXT_CASES: usize = 35;
const JS_EXPR_CASES: usize = 49;
const FONT_METRICS_CASES: usize = 32;
const BARCODE_MATRIX_CASES: usize = 12;
const GRAPHICS_PLAN_CASES: usize = 9;

#[test]
fn should_match_manifest_and_every_golden_file() {
    let root = fixture_root();
    let manifest_path = root.join("MANIFEST.sha256");
    let entries = read_manifest(&manifest_path);
    assert!(!entries.is_empty(), "MANIFEST 不应为空");

    let mut manifest_map = std::collections::BTreeMap::new();
    for (rel, hash) in entries {
        assert!(
            manifest_map.insert(rel.clone(), hash).is_none(),
            "MANIFEST 存在重复路径: {rel}"
        );
    }

    let golden_files = list_files(&root.join("golden"));
    let golden_set: BTreeSet<String> = golden_files.iter().cloned().collect();
    let manifest_set: BTreeSet<String> = manifest_map.keys().cloned().collect();
    assert_eq!(
        golden_set, manifest_set,
        "MANIFEST 条目应与 golden/ 文件集合完全一致"
    );

    for (rel, expected) in &manifest_map {
        let path = root.join("golden").join(rel);
        let bytes = fs::read(&path).unwrap_or_else(|e| panic!("读取 Golden 失败 {rel}: {e}"));
        let actual = sha256_hex(&bytes);
        assert_eq!(&actual, expected, "Golden 哈希不一致: {rel}");
    }
}

#[test]
fn should_cover_all_groups_and_bidirectional_mapping() {
    let root = fixture_root();
    let golden_files = list_files(&root.join("golden"));
    let golden_keys: BTreeSet<String> = golden_files.iter().cloned().collect();

    let barcode_text = assert_group(&root, "barcode_text", ".json", ".json", &golden_keys);
    let js_expr = assert_group(&root, "js_expr", ".json", ".json", &golden_keys);
    let font_metrics = assert_group(&root, "font_metrics", ".json", ".json", &golden_keys);
    let barcode_matrix = assert_group(&root, "barcode_matrix", ".json", ".json", &golden_keys);
    let graphics_plan = assert_group(&root, "graphics_plan", ".json", ".json", &golden_keys);

    assert_eq!(
        barcode_text, BARCODE_TEXT_CASES,
        "barcode_text 用例数应恰为 {BARCODE_TEXT_CASES}"
    );
    assert_eq!(
        js_expr, JS_EXPR_CASES,
        "js_expr 用例数应恰为 {JS_EXPR_CASES}"
    );
    assert_eq!(
        font_metrics, FONT_METRICS_CASES,
        "font_metrics 用例数应恰为 {FONT_METRICS_CASES}"
    );
    assert_eq!(
        barcode_matrix, BARCODE_MATRIX_CASES,
        "barcode_matrix 用例数应恰为 {BARCODE_MATRIX_CASES}"
    );
    assert_eq!(
        graphics_plan, GRAPHICS_PLAN_CASES,
        "graphics_plan 用例数应恰为 {GRAPHICS_PLAN_CASES}"
    );

    // 反向检查：golden/ 下每个文件都必须能追溯到一个用例，防止遗留孤立 Golden。
    let mut expected_golden = BTreeSet::new();
    for group in [
        "barcode_text",
        "js_expr",
        "font_metrics",
        "barcode_matrix",
        "graphics_plan",
    ] {
        for stem in case_stems(&root.join("cases").join(group), ".json") {
            expected_golden.insert(format!("{group}/{stem}.json"));
        }
    }
    let orphan: Vec<&String> = golden_keys.difference(&expected_golden).collect();
    assert!(orphan.is_empty(), "存在无对应用例的孤立 Golden: {orphan:?}");
}

#[test]
fn should_keep_golden_files_lf_terminated_json() {
    let root = fixture_root();
    for rel in list_files(&root.join("golden")) {
        let bytes = fs::read(root.join("golden").join(&rel)).expect("读取 Golden 失败");
        assert!(
            !bytes.contains(&b'\r'),
            "Golden 不应包含 CR（换行必须为 LF）: {rel}"
        );
        assert!(bytes.ends_with(b"\n"), "Golden 应以单个 LF 结尾: {rel}");
    }
}
