//! P3a 打印指令域 Golden 夹具清单校验。
//!
//! 只读取仓库内 `tests/fixtures/print`：逐条核对 `MANIFEST.sha256` 与文件 SHA256，
//! 统计各组用例数并断言最低覆盖，确认每个用例都有对应 Golden 且 Golden 无孤立文件。
//! 本测试不联网、不调用 Java，也不写入任何文件。

use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// 夹具根目录：`crates/ol-core/tests/fixtures/print`。
fn fixture_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("print")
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
    case_group: &str,
    case_ext: &str,
    golden_group: &str,
    golden_ext: &str,
    golden_keys: &BTreeSet<String>,
) -> usize {
    let case_dir = root.join("cases").join(case_group);
    let stems = case_stems(&case_dir, case_ext);
    for stem in &stems {
        let expected = format!(
            "{}/{}",
            golden_group,
            golden_rel_for_case(&format!("{stem}{case_ext}"), golden_ext)
        );
        assert!(
            golden_keys.contains(&expected),
            "用例 {case_group}/{stem}{case_ext} 缺少对应 Golden: {expected}"
        );
    }
    stems.len()
}

/// 打印分组摘要并断言最低覆盖。
fn assert_min(label: &str, actual: usize, min: usize) {
    assert!(
        actual >= min,
        "{label} 用例数 {actual} 低于计划最低覆盖 {min}"
    );
}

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

    let math = assert_group(&root, "math", ".json", "math", ".json", &golden_keys);
    let model = assert_group(&root, "model", ".json", "model", ".json", &golden_keys);
    let decode_xml = assert_group(
        &root,
        "decode/xml",
        ".xml",
        "decode/xml",
        ".json",
        &golden_keys,
    );
    let decode_json = assert_group(
        &root,
        "decode/json",
        ".json",
        "decode/json",
        ".json",
        &golden_keys,
    );
    let decode_yaml = assert_group(
        &root,
        "decode/yaml",
        ".yaml",
        "decode/yaml",
        ".json",
        &golden_keys,
    );
    let binding = assert_group(&root, "binding", ".json", "binding", ".json", &golden_keys);
    let validate = assert_group(
        &root,
        "validate",
        ".json",
        "validate",
        ".json",
        &golden_keys,
    );
    let dispatch = assert_group(
        &root,
        "dispatch",
        ".json",
        "dispatch",
        ".json",
        &golden_keys,
    );

    let mut instruction_total = 0usize;
    for lang in ["zpl", "tspl", "epl", "escpos"] {
        let count = assert_group(
            &root,
            &format!("instruction/{lang}"),
            ".json",
            &format!("instruction/{lang}"),
            ".txt",
            &golden_keys,
        );
        assert_min(&format!("instruction/{lang}"), count, 13);
        instruction_total += count;
    }

    assert_min("math", math, 30);
    assert_min("model", model, 4);
    assert_min("decode/xml", decode_xml, 6);
    assert_min("decode/json", decode_json, 6);
    assert_min("decode/yaml", decode_yaml, 4);
    assert_min("binding", binding, 10);
    assert_min("instruction", instruction_total, 13 * 4);
    assert_min("dispatch", dispatch, 4);
    assert_min("validate", validate, 6);

    // 反向检查：golden/ 下每个文件都必须能追溯到一个用例，防止遗留孤立 Golden。
    let mut expected_golden = BTreeSet::new();
    let group_specs: [(&str, &str, &str, &str); 9] = [
        ("math", ".json", "math", ".json"),
        ("model", ".json", "model", ".json"),
        ("decode/xml", ".xml", "decode/xml", ".json"),
        ("decode/json", ".json", "decode/json", ".json"),
        ("decode/yaml", ".yaml", "decode/yaml", ".json"),
        ("binding", ".json", "binding", ".json"),
        ("dispatch", ".json", "dispatch", ".json"),
        ("validate", ".json", "validate", ".json"),
        ("instruction/zpl", ".json", "instruction/zpl", ".txt"),
    ];
    for (case_group, case_ext, golden_group, golden_ext) in group_specs {
        for stem in case_stems(&root.join("cases").join(case_group), case_ext) {
            expected_golden.insert(format!(
                "{golden_group}/{}",
                golden_rel_for_case(&format!("{stem}{case_ext}"), golden_ext)
            ));
        }
    }
    for lang in ["tspl", "epl", "escpos"] {
        for stem in case_stems(&root.join("cases/instruction").join(lang), ".json") {
            expected_golden.insert(format!("instruction/{lang}/{stem}.txt"));
        }
    }
    let orphan: Vec<&String> = golden_keys.difference(&expected_golden).collect();
    assert!(orphan.is_empty(), "存在无对应用例的孤立 Golden: {orphan:?}");
}

/// 在文本中查找机器相关路径片段，命中时返回附近片段用于定位：
/// Windows 盘符路径（盘符前不得紧邻字母/数字，排除 `https://`、`file:///` 等 URL 协议）、
/// 用户目录（`/Users/`、`\Users\`、`/home/`、`\home\`）与已知用户名。
fn machine_path_hint(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    for i in 0..bytes.len().saturating_sub(2) {
        let is_drive_path = bytes[i].is_ascii_alphabetic()
            && bytes[i + 1] == b':'
            && (bytes[i + 2] == b'/' || bytes[i + 2] == b'\\')
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric());
        if is_drive_path {
            return Some(path_snippet(&lower, i));
        }
    }
    for fragment in ["/users/", "\\users\\", "/home/", "\\home\\", "bajins"] {
        if let Some(index) = lower.find(fragment) {
            return Some(path_snippet(&lower, index));
        }
    }
    None
}

/// 截取命中位置起的可读片段（ASCII 命中点必为字符边界）。
fn path_snippet(text: &str, index: usize) -> String {
    text[index..].chars().take(32).collect()
}

#[test]
fn should_distinguish_machine_paths_from_urls() {
    for sample in [
        r"C:\Users\alice\file.txt",
        r"E:\projects\opti-label\target",
        "/Users/alice/file.txt",
        r"\Users\alice\file.txt",
        "/home/bob/notes.txt",
        r"\home\bob\notes.txt",
        "user bajins",
    ] {
        assert!(
            machine_path_hint(sample).is_some(),
            "应识别为机器路径: {sample}"
        );
    }
    for sample in [
        "https://example.invalid/data.json",
        "jdbc:sqlite:demo.db",
        "file:///nonexistent/xxe/secret.txt",
        "http://apache.org/xml/features/disallow-doctype-decl",
        "time 03:04:05",
    ] {
        assert!(machine_path_hint(sample).is_none(), "不应误报: {sample}");
    }
}

#[test]
fn should_keep_fixtures_free_of_machine_paths() {
    let root = fixture_root();
    for group in ["golden", "cases"] {
        for rel in list_files(&root.join(group)) {
            let bytes = fs::read(root.join(group).join(&rel)).expect("读取夹具失败");
            let text = String::from_utf8_lossy(&bytes);
            if let Some(hint) = machine_path_hint(&text) {
                panic!("{group}/{rel} 不应包含绝对路径或机器名（命中 {hint:?}）");
            }
        }
    }
}
