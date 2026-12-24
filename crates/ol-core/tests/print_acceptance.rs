//! P3a 打印指令域端到端验收：从仓库用例出发走完整链路并与源 Java Golden 逐字节比对。
//!
//! 与各分组 Golden 测试的分工：分组测试按模块验证单一环节（模型、解码、绑定、生成器、
//! 分派、校验），本文件作为验收汇总，把代表性用例串成完整链路——
//! - 指令：用例 `panel` 文本经公开 [`decode_json`] 解码为面板，`datas` 合并 `typedDatas`
//!   构造与 Java harness 相同的数据行，再交给 [`generate_by_kind`] 四语言生成器；
//! - 分派：占位符用例经 [`render_instruction_frames`] 无显式格式路径生成帧，
//!   显式 `json` 用例走生成路径；
//! - 绑定：代表性 `$P{}`/`$T{}` 用例经 `print::data` 替换；
//! - 校验：全部保存校验用例经 [`validate_save`]；
//! - 解码：源项目 `carr`/`seq_lpn` 夹具解码并做 XML→JSON 往返一致性断言。
//!
//! 全部夹具只读，不联网、不调用 Java、不依赖源项目；时间由固定环境注入，结果确定。

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use chrono::NaiveDate;
use ol_core::crypto::b64_decode_java;
use ol_core::print::context::InstructionEnv;
use ol_core::print::context::PageOrientation;
use ol_core::print::context::PdfPrintContext;
use ol_core::print::data::PrintData;
use ol_core::print::data::replace_datasource_parameters;
use ol_core::print::data::replace_table_parameters;
use ol_core::print::decode::decode_json;
use ol_core::print::decode::decode_xml_bytes;
use ol_core::print::dispatch::render_instruction_frames;
use ol_core::print::instruction::InstructionKind;
use ol_core::print::instruction::generate_by_kind;
use ol_core::print::model::ModelParameter;
use ol_core::print::model::PrintModel;
use ol_core::print::model::PrintPanel;
use ol_core::print::validate::ValidationTarget;
use ol_core::print::validate::validate_save;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;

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

/// 取用例文件名主干（不含 `.json`）。
///
/// 形参 `path`：用例文件路径。
fn case_name(path: &Path) -> String {
    path.file_stem()
        .expect("用例应有文件名")
        .to_string_lossy()
        .into_owned()
}

/// 四语言目录名与指令语言的对应关系。
fn instruction_kinds() -> [(&'static str, InstructionKind); 4] {
    [
        ("zpl", InstructionKind::Zpl),
        ("tspl", InstructionKind::Tspl),
        ("epl", InstructionKind::Epl),
        ("escpos", InstructionKind::EscPos),
    ]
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

/// 把十进制文本解析为 JSON 数字：优先整数，失败按浮点。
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

/// 按 typedDatas 的类型名构造 JSON 值。
///
/// Rust `PrintData` 不能携带 Java 运行时类型：`Date` 以规范 `yyyy-MM-dd HH:mm:ss` 字符串承载；
/// `BigDecimal`/`Long`/`Integer`/`Double` 以 JSON 数字承载；`TimeZone` 以时区 ID 字符串承载
/// （指令用例仅携带该字段，不参与 `$P{}` 格式化）；其余类型逐项映射。
///
/// 形参 `kind`：typedDatas 的 `type`；
/// 形参 `text`：typedDatas 的 `value` 文本。
fn typed_value(kind: &str, text: &str) -> Value {
    match kind {
        "Date" | "String" | "TimeZone" => Value::String(text.to_owned()),
        "BigDecimal" | "Long" | "Integer" | "Double" => numeric_value(text),
        "Boolean" => Value::Bool(text == "true"),
        "Null" => Value::Null,
        other => panic!("验收用例不支持 typedDatas 类型: {other}"),
    }
}

/// 把 typedDatas 合并进首行数据（对齐 Java harness `applyTypedDatas`）。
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

/// 构造用例数据行列表：读取 `field` 数组并把 typedDatas 合并进首行。
///
/// 形参 `case`：用例根节点；
/// 形参 `field`：数据行字段名（指令用例为 `datas`，分派用例为 `printDatas`）。
fn case_rows(case: &Value, field: &str) -> Vec<PrintData> {
    let mut rows: Vec<PrintData> = case
        .get(field)
        .and_then(Value::as_array)
        .map(|rows| rows.iter().filter_map(Value::as_object).cloned().collect())
        .unwrap_or_default();
    apply_typed_datas(case.get("typedDatas"), &mut rows);
    rows
}

/// 构造与 Java harness 一致的固定指令环境。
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

/// 按用例 `ctx` 节点构造打印上下文（缺省对齐 `PdfPrintContext.createDefault()`）。
///
/// 形参 `case`：用例根节点。
fn case_context(case: &Value) -> PdfPrintContext {
    let Some(context) = case.get("ctx").filter(|value| value.is_object()) else {
        return PdfPrintContext::create_default();
    };
    let dpi = context
        .get("dpi")
        .and_then(Value::as_f64)
        .map_or(0.0, |value| value as f32);
    let copies = context
        .get("copies")
        .and_then(Value::as_i64)
        .map_or(1, |value| value.clamp(0, i32::MAX as i64) as i32);
    let orientation = if context
        .get("orientation")
        .and_then(Value::as_str)
        .is_some_and(|text| text.eq_ignore_ascii_case("landscape"))
    {
        PageOrientation::Landscape
    } else {
        PageOrientation::Portrait
    };
    PdfPrintContext::new(
        dpi,
        orientation,
        copies,
        context
            .get("textToOutlines")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        context
            .get("embedSubset")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    )
    .unwrap_or_else(|error| panic!("ctx 构造失败: {error}"))
}

/// 解码 Golden 中的分发帧列表（Base64 字符串数组）。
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

/// 代表性源派生指令用例：`var_text_bind`（绑定/数值/日期）、`table_paging`（表格分页）、
/// `multi_datas_pages`（多数据段）、`dates_and_sysparams`（系统参数覆盖）、`image_png`
/// （静态/动态图片）、`ctx_landscape_variants`（DPI/份数/方向）与 `text_basic`（静态文本）。
const INSTRUCTION_CASES: [&str; 7] = [
    "var_text_bind",
    "table_paging",
    "multi_datas_pages",
    "dates_and_sysparams",
    "image_png",
    "ctx_landscape_variants",
    "text_basic",
];

/// 指令端到端验收：用例 JSON → [`decode_json`] 面板 → [`generate_by_kind`] 四语言生成，
/// 输出与 `golden/instruction/<lang>/<name>.txt` 逐字节一致。
#[test]
fn should_generate_instruction_goldens_end_to_end_by_kind() {
    let root = fixture_root();
    for (lang, kind) in instruction_kinds() {
        for name in INSTRUCTION_CASES {
            let case_path = root
                .join("cases")
                .join("instruction")
                .join(lang)
                .join(format!("{name}.json"));
            let case = read_json(&case_path);
            let panel_text = serde_json::to_string(&case["panel"])
                .unwrap_or_else(|error| panic!("{lang}/{name} 的 panel 序列化失败: {error}"));
            let panel = decode_json(&panel_text)
                .unwrap_or_else(|| panic!("{lang}/{name} 的 panel 应可经 decode_json 解码"));
            let datas = case_rows(&case, "datas");
            let actual =
                generate_by_kind(kind, &panel, &datas, &case_context(&case), &case_env(&case))
                    .unwrap_or_else(|| panic!("{lang}/{name} 的生成器应已接入分派"));

            let golden_path = root
                .join("golden")
                .join("instruction")
                .join(lang)
                .join(format!("{name}.txt"));
            let expected = fs::read(&golden_path).unwrap_or_else(|error| {
                panic!("读取 Golden 失败 {}: {error}", golden_path.display())
            });
            assert_eq!(
                actual.as_bytes(),
                expected.as_slice(),
                "{lang}/{name} 的指令与 Golden 不一致\n实际输出:\n{actual}\n期望输出:\n{}",
                String::from_utf8_lossy(&expected)
            );
        }
    }

    // 行为边界：TSPL `PRINT` 取 ctx.copies（3），EPL 恒 `PRINT 1`，已由 ctx 用例的 Golden
    // 逐字节覆盖；此处显式断言便于定位回归。
    let ctx_case = read_json(
        &root
            .join("cases")
            .join("instruction")
            .join("tspl")
            .join("ctx_landscape_variants.json"),
    );
    let ctx_panel =
        decode_json(&serde_json::to_string(&ctx_case["panel"]).expect("ctx 用例 panel 应可序列化"))
            .expect("ctx 用例 panel 应可解码");
    let ctx_datas = case_rows(&ctx_case, "datas");
    let tspl = generate_by_kind(
        InstructionKind::Tspl,
        &ctx_panel,
        &ctx_datas,
        &case_context(&ctx_case),
        &case_env(&ctx_case),
    )
    .expect("TSPL 生成器应已接入分派");
    assert!(
        tspl.ends_with("PRINT 3\n"),
        "TSPL PRINT 应取 ctx.copies：\n{tspl}"
    );
    let epl = generate_by_kind(
        InstructionKind::Epl,
        &ctx_panel,
        &ctx_datas,
        &case_context(&ctx_case),
        &case_env(&ctx_case),
    )
    .expect("EPL 生成器应已接入分派");
    assert!(epl.ends_with("PRINT 1\n"), "EPL PRINT 应恒为 1：\n{epl}");
}

/// 占位符分派验收：`cases/dispatch/placeholder_*.json` 无显式格式的帧与 Golden 一致，
/// 空模板/空数据不产生帧；`generator_zpl_raw` 显式 `json` 生成路径与 Golden 一致。
#[test]
fn should_render_dispatch_goldens_and_skip_empty_send_inputs() {
    let root = fixture_root();
    let cases_dir = root.join("cases").join("dispatch");
    let goldens_dir = root.join("golden").join("dispatch");
    let ctx = PdfPrintContext::create_default();
    let env = case_env(&Value::Null);
    let mut placeholder_cases = 0usize;

    for case_path in json_files(&cases_dir) {
        let name = case_name(&case_path);
        let case = read_json(&case_path);
        let golden = read_json(&goldens_dir.join(format!("{name}.json")));
        let expected = golden_frames(&golden);

        if name == "generator_zpl_raw" {
            // 显式格式路径：面板序列化为 JSON 模板字节，经 `json` 解码后由 ZPL 生成器产出单帧。
            let generator = &case["generator"];
            let panel_bytes = serde_json::to_vec(&generator["panel"])
                .unwrap_or_else(|error| panic!("{name} 的 panel 序列化失败: {error}"));
            let generator_rows: Vec<PrintData> = generator
                .get("datas")
                .and_then(Value::as_array)
                .map(|rows| rows.iter().filter_map(Value::as_object).cloned().collect())
                .unwrap_or_default();
            let actual = render_instruction_frames(
                InstructionKind::Zpl,
                Some("json"),
                &panel_bytes,
                &generator_rows,
                &ctx,
                &env,
            )
            .unwrap_or_else(|error| panic!("{name} 的显式格式生成路径不应失败: {error}"));
            assert_eq!(actual.len(), 1, "{name} 的显式格式生成路径应产生单帧");
            assert_eq!(actual, expected, "{name} 的生成器帧与 Golden 不一致");
            continue;
        }

        let kind = kind_for_tool(case["toolName"].as_str().unwrap_or_default());
        let template = case["template"].as_str().unwrap_or_default();
        let datas = case_rows(&case, "printDatas");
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

        // 发送条件：模板为空串或数据为空时不产生帧（对齐源 doPrint 的发送前置判断）。
        match name.as_str() {
            "placeholder_empty_template" | "placeholder_empty_datas" => {
                assert!(actual.is_empty(), "{name} 不应产生帧");
            }
            _ => {}
        }
        placeholder_cases += 1;
    }

    assert!(
        placeholder_cases >= 6,
        "占位符分派用例数 {placeholder_cases} 低于计划覆盖 6"
    );
}

/// 绑定验收：代表性 `$P{}`（datasource）与 `$T{}`（table）用例经 `print::data` 替换后与
/// Java Golden 一致，覆盖内置变量、日期格式化、未匹配占位符清理与表格行缺失。
#[test]
fn should_bind_representative_datasource_and_table_cases() {
    let root = fixture_root();
    let cases = [
        "builtins_datasource",
        "date_timeformat",
        "table_replace_cleanup",
        "table_no_row",
    ];
    let mut saw_datasource = false;
    let mut saw_table = false;
    for name in cases {
        let case = read_json(
            &root
                .join("cases")
                .join("binding")
                .join(format!("{name}.json")),
        );
        let text = case["text"].as_str().unwrap_or_default();
        let mode = case["mode"].as_str().unwrap_or("datasource");
        let params = case_params(&case);
        let params_slice = (!params.is_empty()).then_some(params.as_slice());
        let env = case_env(&case);
        let current_page = int_field(&case, "currentPage", 1);
        let total_page = int_field(&case, "totalPage", 1);
        let table_sort = int_field(&case, "tableSort", 1);
        let data = case_rows(&case, "datas").into_iter().next();

        let actual = match mode {
            "datasource" => {
                saw_datasource = true;
                replace_datasource_parameters(
                    text,
                    data.as_ref(),
                    params_slice,
                    current_page,
                    total_page,
                    table_sort,
                    &env,
                )
            }
            "table" => {
                saw_table = true;
                let table_data = case.get("tableData").and_then(Value::as_object).cloned();
                replace_table_parameters(
                    text,
                    table_data.as_ref(),
                    data.as_ref(),
                    params_slice,
                    current_page,
                    total_page,
                    table_sort,
                    &env,
                )
            }
            other => panic!("未知 binding mode: {other}"),
        };

        let golden = read_json(
            &root
                .join("golden")
                .join("binding")
                .join(format!("{name}.json")),
        );
        let expected = golden["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{name} 的 Golden 缺少 text"));
        assert_eq!(actual, expected, "{name} 的绑定结果不一致");
    }
    assert!(saw_datasource, "代表性用例应覆盖 datasource 模式");
    assert!(saw_table, "代表性用例应覆盖 table 模式");
}

/// 单个保存校验输入（与夹具 schema 一致）。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ValidateCase {
    /// 纸张模型（可为 null）。
    paper: Option<PrintModel>,
    /// 不含纸张的全部组件。
    models: Vec<PrintModel>,
    /// 纸张宽度（毫米）。
    paper_w: f32,
    /// 纸张高度（毫米）。
    paper_h: f32,
}

/// 保存校验验收：全部 `cases/validate/*.json` 经 [`validate_save`] 后与 Golden 一致。
#[test]
fn should_match_all_validate_goldens_via_validate_save() {
    let cases_dir = fixture_root().join("cases").join("validate");
    let cases = json_files(&cases_dir);
    assert_eq!(cases.len(), 11, "校验 Golden 应包含 11 个用例");
    for case_path in cases {
        let name = case_name(&case_path);
        let case: ValidateCase = serde_json::from_value(read_json(&case_path))
            .unwrap_or_else(|error| panic!("解析校验用例失败 {name}: {error}"));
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
        let expected = read_json(
            &fixture_root()
                .join("golden")
                .join("validate")
                .join(format!("{name}.json")),
        );
        assert_eq!(
            json!({"errors": actual}),
            expected,
            "{name} 的校验结果不一致"
        );
    }
}

/// 源夹具解码验收：`carr`/`seq_lpn` 的纸张与组件计数符合源模板，且 XML 解码结果经
/// JSON 序列化后由 [`decode_json`] 往返一致，串起 XML→JSON 两段解码链路。
#[test]
fn should_decode_source_fixtures_and_keep_json_roundtrip_consistent() {
    let xml_dir = fixture_root().join("cases").join("decode").join("xml");

    let carr_bytes =
        fs::read(xml_dir.join("carr_label_temp_cl_01.xml")).expect("carr 夹具应可读取");
    let carr = decode_xml_bytes(&carr_bytes).expect("carr 夹具应可解码");
    assert_eq!((carr.paper_width, carr.paper_height), (120.0, 80.0));
    assert_eq!(carr.paper_scale, 1);
    assert_eq!(carr.model_list.as_ref().map(Vec::len), Some(3));
    assert_eq!(carr.model_parameter_list.as_ref().map(Vec::len), Some(71));
    let carr_json = serde_json::to_string(&carr).expect("carr 面板应可序列化");
    assert_eq!(
        decode_json(&carr_json).expect("carr 的 JSON 往返应可解码"),
        carr,
        "carr 的 XML→JSON 往返应保持面板一致"
    );

    let seq_bytes =
        fs::read(xml_dir.join("seq_lpn_label_temp_cl_01.xml")).expect("seq_lpn 夹具应可读取");
    let seq = decode_xml_bytes(&seq_bytes).expect("seq_lpn 夹具应可解码");
    assert_eq!((seq.paper_width, seq.paper_height), (60.0, 40.0));
    assert_eq!(seq.paper_scale, 5);
    assert_eq!(seq.model_list.as_ref().map(Vec::len), Some(38));
    let seq_models = seq.model_list.as_ref().expect("seq_lpn 应含 modelList");
    assert_eq!(
        seq_models
            .iter()
            .filter(|model| model.classify.as_deref() == Some("line"))
            .count(),
        12
    );
    assert_eq!(
        seq_models
            .iter()
            .filter(|model| model.classify.as_deref() == Some("varText"))
            .count(),
        10
    );
    let seq_json = serde_json::to_string(&seq).expect("seq_lpn 面板应可序列化");
    assert_eq!(
        decode_json(&seq_json).expect("seq_lpn 的 JSON 往返应可解码"),
        seq,
        "seq_lpn 的 XML→JSON 往返应保持面板一致"
    );
}
