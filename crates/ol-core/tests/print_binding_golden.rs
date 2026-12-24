//! P3a 打印数据绑定 Golden 校验：`$P{}` / `$T{}` 替换与打印数值 `toString`。
//!
//! 只读取仓库内 `tests/fixtures/print/{cases,golden}/binding`：按用例字段（mode/text/datas/
//! typedDatas/params/currentPage/totalPage/tableSort/sysParams/tableData）构造与 Java harness
//! 相同的数据行与固定指令环境，调用 `ol_core::print::data` 的替换函数并与源实现输出逐字节比对。
//! 夹具是源实现的字节级真理来源，本测试不写文件。

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use chrono::NaiveDate;
use ol_core::print::context::InstructionEnv;
use ol_core::print::data::PrintData;
use ol_core::print::data::replace_datasource_parameters;
use ol_core::print::data::replace_table_parameters;
use ol_core::print::model::ModelParameter;
use serde_json::Value;

/// 交叉占位符用例依赖遍历顺序：Java `$P` 用 `HashMap` 哈希序，Rust 钉死数据行插入序。
///
/// 条目为（用例名，Rust 插入序期望，是否与 Java Golden 字节一致）：
/// - `cross_forward`：数据行 `a→b`，Java 哈希序同为 `a→b`，两侧都得 `X`；
/// - `cross_reverse`：数据行 `b→a`，Rust 得空串，Java 哈希序得 `X`；Golden 保留 Java 值，
///   Rust 按插入序断言并登记 parity。
const ORDER_DEPENDENT_CASES: &[(&str, &str, bool)] =
    &[("cross_forward", "X", true), ("cross_reverse", "", false)];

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

/// 读取用例整数字段，缺省或非整数时返回默认值。
///
/// 形参 `case`：用例根节点；
/// 形参 `name`：字段名；
/// 形参 `default`：缺省值。
fn int_field(case: &Value, name: &str, default: i32) -> i32 {
    case.get(name)
        .and_then(Value::as_i64)
        .map_or(default, |value| value as i32)
}

/// 按 typedDatas 的类型名构造 JSON 值。
///
/// Rust `PrintData` 不能携带 Java 运行时类型：`Date` 以规范 `yyyy-MM-dd HH:mm:ss` 字符串承载
/// （无 `timeFormat` 时原样输出恰好等于 Java 缺省格式）；`BigDecimal`/`Long`/`Integer`/`Double`
/// 以 JSON 数字承载（源 `BigDecimal.toString` 与 `Double.toString` 的精度差异登记 parity）。
///
/// 形参 `kind`：typedDatas 的 `type`；
/// 形参 `text`：typedDatas 的 `value` 文本。
fn typed_value(kind: &str, text: &str) -> Value {
    match kind {
        "Date" => Value::String(text.to_owned()),
        "BigDecimal" | "Long" | "Integer" | "Double" => numeric_value(text),
        "Boolean" => Value::Bool(text == "true"),
        "String" => Value::String(text.to_owned()),
        "Null" => Value::Null,
        other => panic!("binding Golden 不支持 typedDatas 类型: {other}"),
    }
}

/// 把十进制文本解析为 JSON 数字：优先整数（`Long`），失败按浮点（`BigDecimal`/`Double`）。
///
/// 形参 `text`：十进制文本。
fn numeric_value(text: &str) -> Value {
    if let Ok(value) = text.parse::<i64>() {
        return Value::from(value);
    }
    let value = text
        .parse::<f64>()
        .unwrap_or_else(|error| panic!("解析 typedDatas 数字失败 {text}: {error}"));
    Value::from(value)
}

/// 把 typedDatas 合并进首行数据（对齐 Java `applyTypedDatas`）。
///
/// 数据行缺失时先创建空行；已存在的键原位覆盖，新键按声明顺序追加。
///
/// 形参 `node`：用例的 `typedDatas` 节点；
/// 形参 `rows`：数据行列表。
fn apply_typed_datas(node: Option<&Value>, rows: &mut Vec<PrintData>) {
    let Some(items) = node.and_then(Value::as_array) else {
        return;
    };
    if items.is_empty() {
        return;
    }
    if rows.is_empty() {
        rows.push(PrintData::new());
    }
    let Some(first_row) = rows.first_mut() else {
        return;
    };
    for item in items {
        let key = item["key"].as_str().unwrap_or_default();
        let kind = item["type"].as_str().unwrap_or_default();
        let text = item["value"].as_str().unwrap_or_default();
        first_row.insert(key.to_owned(), typed_value(kind, text));
    }
}

/// 构造用例首行数据（datas[0] 合并 typedDatas）。
///
/// 形参 `case`：用例根节点。
fn case_data(case: &Value) -> Option<PrintData> {
    let mut rows: Vec<PrintData> = case
        .get("datas")
        .and_then(Value::as_array)
        .map(|rows| rows.iter().filter_map(Value::as_object).cloned().collect())
        .unwrap_or_default();
    apply_typed_datas(case.get("typedDatas"), &mut rows);
    rows.into_iter().next()
}

/// 读取用例的参数配置列表（仅 `id` 与 `timeFormat` 参与值格式化）。
///
/// 形参 `case`：用例根节点。
fn case_params(case: &Value) -> Vec<ModelParameter> {
    case.get("params")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|item| ModelParameter {
                    id: item["id"].as_str().map(str::to_owned),
                    time_format: item["timeFormat"].as_str().map(str::to_owned),
                    ..ModelParameter::default()
                })
                .collect()
        })
        .unwrap_or_default()
}

/// 构造与 Java harness 完全一致的固定指令环境。
///
/// `now` 固定为 2026-01-02 03:04:05（东八区）；六个日期变量强制写入 `sys_params`
/// （用例显式值优先），从而与 Java 侧 `pushSysParams` 的固定值逐字对齐。
///
/// 形参 `case`：用例根节点（读取 `sysParams` 覆盖）。
fn case_env(case: &Value) -> InstructionEnv {
    let mut sys_params = BTreeMap::new();
    if let Some(overrides) = case.get("sysParams").and_then(Value::as_object) {
        for (key, value) in overrides {
            if let Some(text) = value.as_str() {
                sys_params.insert(key.clone(), text.to_owned());
            }
        }
    }
    // 用例显式提供的日期变量优先，其余按 Java harness 的固定值补齐。
    for (key, value) in [
        ("Date", "2026-01-02"),
        ("Time", "03:04:05"),
        ("Datetime", "2026-01-02 03:04:05"),
        ("Year", "2026"),
        ("Month", "01"),
        ("Day", "02"),
    ] {
        sys_params
            .entry(key.to_owned())
            .or_insert_with(|| value.to_owned());
    }
    InstructionEnv {
        now: NaiveDate::from_ymd_opt(2026, 1, 2)
            .and_then(|date| date.and_hms_opt(3, 4, 5))
            .expect("测试时间字面量应合法"),
        tz_offset_seconds: 8 * 3600,
        sys_params,
    }
}

/// 读取表格行数据（`tableData` 对象），缺失或 null 时为 `None`。
///
/// 形参 `case`：用例根节点。
fn case_table_data(case: &Value) -> Option<PrintData> {
    case.get("tableData").and_then(Value::as_object).cloned()
}

/// 逐条执行 binding 用例并与 Java Golden 比对。
#[test]
fn should_match_binding_goldens_with_java_semantics() {
    let root = fixture_root();
    let cases = json_files(&root.join("cases").join("binding"));
    assert!(
        cases.len() >= 12,
        "binding 用例数 {} 低于计划最低覆盖 12",
        cases.len()
    );
    let mut seen = BTreeSet::new();
    for case_path in cases {
        let case = read_json(&case_path);
        let name = case_path
            .file_stem()
            .expect("用例应有文件名")
            .to_string_lossy()
            .into_owned();
        seen.insert(name.clone());

        let text = case["text"].as_str().unwrap_or_default();
        let mode = case["mode"].as_str().unwrap_or("datasource");
        let data = case_data(&case);
        let params = case_params(&case);
        let params_slice = (!params.is_empty()).then_some(params.as_slice());
        let env = case_env(&case);
        let current_page = int_field(&case, "currentPage", 1);
        let total_page = int_field(&case, "totalPage", 1);
        let table_sort = int_field(&case, "tableSort", 1);

        let actual = match mode {
            "datasource" => replace_datasource_parameters(
                text,
                data.as_ref(),
                params_slice,
                current_page,
                total_page,
                table_sort,
                &env,
            ),
            "table" => replace_table_parameters(
                text,
                case_table_data(&case).as_ref(),
                data.as_ref(),
                params_slice,
                current_page,
                total_page,
                table_sort,
                &env,
            ),
            other => panic!("未知 binding mode: {other}（{}）", case_path.display()),
        };

        let golden = read_json(
            &root
                .join("golden")
                .join("binding")
                .join(format!("{name}.json")),
        );
        let expected = golden["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{} Golden 缺少 text", case_path.display()));

        // 交叉占位符按插入序断言；Order-dependent 用例不再以 Java 值做字节比对。
        if let Some(&(_, rust_text, matches_java)) = ORDER_DEPENDENT_CASES
            .iter()
            .find(|(case_name, _, _)| *case_name == name)
        {
            assert_eq!(actual, rust_text, "{name} 的 Rust 插入序结果不一致");
            if matches_java {
                assert_eq!(actual, expected, "{name} 的 Java Golden 应恰好一致");
            } else {
                assert_eq!(
                    expected, "X",
                    "{name} 的 Java Golden 应记录 HashMap 顺序结果"
                );
            }
            continue;
        }
        assert_eq!(actual, expected, "{} 的绑定结果不一致", case_path.display());
    }

    // 计划点名的覆盖项必须存在（防止用例被误删导致语义静默失守）。
    for required in [
        "builtins_datasource",
        "builtins_override_row",
        "sysparams_overlay",
        "null_and_missing",
        "values_nested",
        "date_default",
        "date_timeformat",
        "bigdecimal_scale",
        "long_value",
        "string_date_timeformat",
        "string_date_fallback",
        "cross_forward",
        "cross_reverse",
        "cross_symmetric",
        "table_replace_cleanup",
        "table_no_row",
        "datasource_t_literal",
    ] {
        assert!(seen.contains(required), "binding 用例缺少 {required}");
    }
}
