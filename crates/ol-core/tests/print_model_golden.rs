//! P3a 打印模型与 Java 数值 Golden 校验。
//!
//! 只读取仓库内 `tests/fixtures/print/{cases,golden}/{math,model}`：`math` 逐条调用
//! `ol_core::javacompat::floatdec` 与源 Java 输出比对；`model` 用 Jackson 序列化 Golden
//! 校验默认值、null 保留与全字段 round-trip。夹具是源实现的字节级真理来源，本测试不写文件。

use std::fs;
use std::path::Path;
use std::path::PathBuf;

use ol_core::javacompat::floatdec::DEFAULT_DIV_SCALE;
use ol_core::javacompat::floatdec::FloatDecError;
use ol_core::javacompat::floatdec::add;
use ol_core::javacompat::floatdec::div;
use ol_core::javacompat::floatdec::java_double_to_string;
use ol_core::javacompat::floatdec::java_float_to_string;
use ol_core::javacompat::floatdec::java_round;
use ol_core::javacompat::floatdec::mul;
use ol_core::javacompat::floatdec::round_half_up;
use ol_core::javacompat::floatdec::sub;
use ol_core::print::model::ModelParameter;
use ol_core::print::model::PanelDataSource;
use ol_core::print::model::PanelDataset;
use ol_core::print::model::PanelField;
use ol_core::print::model::PanelQueryParam;
use ol_core::print::model::PrintAttribute;
use ol_core::print::model::PrintModel;
use ol_core::print::model::PrintPanel;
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

/// 读取并解析 JSON 文件。
///
/// 形参 `path`：JSON 文件路径。
fn read_json(path: &Path) -> Value {
    let text = fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("读取 JSON 失败 {}: {error}", path.display()));
    serde_json::from_str(&text)
        .unwrap_or_else(|error| panic!("解析 JSON 失败 {}: {error}", path.display()))
}

/// 解析单精度参数。
///
/// 形参 `text`：源用例中的十进制/特殊值文本。
fn parse_f32(text: &str) -> f32 {
    text.parse::<f32>()
        .unwrap_or_else(|error| panic!("解析 f32 失败 {text}: {error}"))
}

/// 按 `math` 用例的 op 调用 Rust 实现，返回与 Golden 同口径的文本结果。
///
/// 形参 `op`：操作名（add/sub/mul/div/round/floatToString/doubleToString/mathRound）；
/// 形参 `args`：用例参数，按源生成器语义解析（div 缺省保留 10 位小数）。
fn run_math(op: &str, args: &[String]) -> Result<String, String> {
    match op {
        "add" => Ok(java_float_to_string(add(
            parse_f32(&args[0]),
            parse_f32(&args[1]),
        ))),
        "sub" => Ok(java_float_to_string(sub(
            parse_f32(&args[0]),
            parse_f32(&args[1]),
        ))),
        "mul" => Ok(java_float_to_string(mul(
            parse_f32(&args[0]),
            parse_f32(&args[1]),
        ))),
        "div" => {
            let scale = args
                .get(2)
                .map_or(DEFAULT_DIV_SCALE, |text| text.parse::<i32>().unwrap());
            match div(parse_f32(&args[0]), parse_f32(&args[1]), scale) {
                Ok(value) => Ok(java_float_to_string(value)),
                Err(FloatDecError::DivideByZero) => Err(FloatDecError::DivideByZero.to_string()),
            }
        }
        "round" => Ok(java_float_to_string(round_half_up(
            parse_f32(&args[0]),
            args[1].parse::<i32>().unwrap(),
        ))),
        "floatToString" => Ok(java_float_to_string(parse_f32(&args[0]))),
        "doubleToString" => Ok(java_double_to_string(
            args[0]
                .parse::<f64>()
                .unwrap_or_else(|error| panic!("解析 f64 失败 {}: {error}", args[0])),
        )),
        "mathRound" => Ok(java_round(parse_f32(&args[0])).to_string()),
        other => panic!("未知 math op: {other}"),
    }
}

#[test]
fn should_format_float_and_double_like_java() {
    let root = fixture_root();
    let cases = json_files(&root.join("cases").join("math"));
    assert!(
        cases.len() >= 50,
        "math 用例数 {} 低于 Golden 语料的最低覆盖",
        cases.len()
    );
    for case_path in cases {
        let case = read_json(&case_path);
        let op = case["op"]
            .as_str()
            .unwrap_or_else(|| panic!("{} 缺少 op", case_path.display()));
        let args: Vec<String> = case["args"]
            .as_array()
            .unwrap_or_else(|| panic!("{} 缺少 args", case_path.display()))
            .iter()
            .map(|arg| arg.as_str().expect("args 应为字符串").to_owned())
            .collect();
        let file_name = case_path.file_name().expect("用例应有文件名");
        let golden = read_json(&root.join("golden").join("math").join(file_name));
        let actual = run_math(op, &args);
        match golden.get("error").and_then(Value::as_str) {
            Some(expected_error) => assert_eq!(
                actual,
                Err(expected_error.to_owned()),
                "{} 的异常结果不一致",
                case_path.display()
            ),
            None => {
                let expected = golden["result"]
                    .as_str()
                    .unwrap_or_else(|| panic!("{} Golden 缺少 result", case_path.display()));
                assert_eq!(
                    actual,
                    Ok(expected.to_owned()),
                    "{} 的结果不一致",
                    case_path.display()
                );
            }
        }
    }

    // 规格点名的补充断言：0.1+0.2、1/3 除法、-0.5 取整、科学计数阈值与除零。
    assert_eq!(java_float_to_string(add(0.1, 0.2)), "0.3");
    assert_eq!(
        java_float_to_string(div(1.0, 3.0, DEFAULT_DIV_SCALE).unwrap()),
        "0.33333334"
    );
    assert_eq!(java_round(-0.5), 0);
    assert_eq!(java_float_to_string(0.001), "0.001");
    assert_eq!(java_float_to_string(1.0e7), "1.0E7");
    assert_eq!(
        div(1.0, 0.0, DEFAULT_DIV_SCALE),
        Err(FloatDecError::DivideByZero)
    );
}

#[test]
fn should_preserve_model_defaults_and_null_fields_like_jackson() {
    let root = fixture_root();
    let expected = |name: &str| {
        read_json(
            &root
                .join("golden")
                .join("model")
                .join(format!("{name}.json")),
        )
    };

    assert_eq!(
        serde_json::to_value(PrintPanel::default()).unwrap(),
        expected("default_print_panel")
    );
    assert_eq!(
        serde_json::to_value(PrintModel::default()).unwrap(),
        expected("default_print_model")
    );
    assert_eq!(
        serde_json::to_value(ModelParameter::default()).unwrap(),
        expected("default_model_parameter")
    );
    assert_eq!(
        serde_json::to_value(PrintAttribute::default()).unwrap(),
        expected("default_print_attribute")
    );
    assert_eq!(
        serde_json::to_value(PanelDataSource::default()).unwrap(),
        expected("default_panel_data_source")
    );
    assert_eq!(
        serde_json::to_value(PanelDataset::default()).unwrap(),
        expected("default_panel_dataset")
    );
    assert_eq!(
        serde_json::to_value(PanelField::default()).unwrap(),
        expected("default_panel_field")
    );
    assert_eq!(
        serde_json::to_value(PanelQueryParam::default()).unwrap(),
        expected("default_panel_query_param")
    );

    // 关键默认值的结构断言：可空字段 null、基本类型 0/false、列表 []。
    let panel = serde_json::to_value(PrintPanel::default()).unwrap();
    assert!(panel["printAttribute"].is_null());
    assert!(panel["modelList"].is_null());
    assert_eq!(panel["paperWidth"], Value::from(0.0f32));

    let model = serde_json::to_value(PrintModel::default()).unwrap();
    assert!(model["extProps"].is_null());
    assert!(model["fontVAlign"].is_null());
    assert_eq!(model["isFix"], Value::from(0));
    assert_eq!(model["fontSize"], Value::from(0.0f32));

    let data_source = serde_json::to_value(PanelDataSource::default()).unwrap();
    assert_eq!(data_source["datasets"], Value::Array(Vec::new()));
    let dataset = serde_json::to_value(PanelDataset::default()).unwrap();
    assert_eq!(dataset["fields"], Value::Array(Vec::new()));
    assert_eq!(dataset["calcFields"], Value::Array(Vec::new()));
}

#[test]
fn should_roundtrip_full_panel_json() {
    let root = fixture_root();
    let panel_text = fs::read_to_string(
        root.join("golden")
            .join("model")
            .join("full_print_panel.json"),
    )
    .expect("全字段面板 Golden 应可读取");
    let expected_panel: Value = serde_json::from_str(&panel_text).unwrap();
    let panel: PrintPanel = serde_json::from_str(&panel_text).unwrap();
    assert_eq!(serde_json::to_value(&panel).unwrap(), expected_panel);

    let model_text = fs::read_to_string(
        root.join("golden")
            .join("model")
            .join("full_print_model.json"),
    )
    .expect("全字段组件 Golden 应可读取");
    let expected_model: Value = serde_json::from_str(&model_text).unwrap();
    let model: PrintModel = serde_json::from_str(&model_text).unwrap();
    assert_eq!(serde_json::to_value(&model).unwrap(), expected_model);

    // 显式 null 与缺键均可解码：isFix 缺键/显式 null 为 0，可空字段保持 None。
    let mut without_keys = expected_model.clone();
    let object = without_keys.as_object_mut().unwrap();
    object.remove("isFix");
    object.remove("extProps");
    let decoded: PrintModel = serde_json::from_value(without_keys).unwrap();
    assert_eq!(decoded.is_fix, 0);
    assert_eq!(decoded.ext_props, None);

    let mut with_nulls = expected_model.clone();
    let object = with_nulls.as_object_mut().unwrap();
    object.insert("isFix".to_owned(), Value::Null);
    object.insert("fontVAlign".to_owned(), Value::Null);
    object.insert("extProps".to_owned(), Value::Null);
    let decoded: PrintModel = serde_json::from_value(with_nulls).unwrap();
    assert_eq!(decoded.is_fix, 0);
    assert_eq!(decoded.font_v_align, None);
    assert_eq!(decoded.ext_props, None);

    // 面板级可空字段 tableNotPrintHeight：显式 null 与缺键均为 None。
    let mut panel_with_null_height = expected_panel.clone();
    panel_with_null_height["tableNotPrintHeight"] = Value::Null;
    let panel: PrintPanel = serde_json::from_value(panel_with_null_height).unwrap();
    assert_eq!(panel.table_not_print_height, None);
    let mut panel_without_height = expected_panel.clone();
    panel_without_height
        .as_object_mut()
        .unwrap()
        .remove("tableNotPrintHeight");
    let panel: PrintPanel = serde_json::from_value(panel_without_height).unwrap();
    assert_eq!(panel.table_not_print_height, None);

    // 列表字段缺键为 []，显式 null 同样归一为空列表。
    let dataset: PanelDataset = serde_json::from_str(r#"{"id":"set-1"}"#).unwrap();
    assert!(dataset.fields.is_empty());
    assert!(dataset.calc_fields.is_empty());
    let dataset: PanelDataset =
        serde_json::from_str(r#"{"fields":null,"calcFields":null}"#).unwrap();
    assert!(dataset.fields.is_empty());
    assert!(dataset.calc_fields.is_empty());
    let data_source: PanelDataSource = serde_json::from_str(r#"{"id":"ds-1"}"#).unwrap();
    assert!(data_source.datasets.is_empty());
    let data_source: PanelDataSource = serde_json::from_str(r#"{"datasets":null}"#).unwrap();
    assert!(data_source.datasets.is_empty());

    // 面板四个列表缺键为 null；显式 null 亦为 None。
    let empty_panel: PrintPanel = serde_json::from_str("{}").unwrap();
    assert_eq!(empty_panel.model_list, None);
    assert_eq!(empty_panel.model_parameter_list, None);
    assert_eq!(empty_panel.datasource_list, None);
    assert_eq!(empty_panel.query_param_list, None);
    let null_panel: PrintPanel =
        serde_json::from_str(r#"{"modelList":null,"queryParamList":null}"#).unwrap();
    assert_eq!(null_panel.model_list, None);
    assert_eq!(null_panel.query_param_list, None);
}

#[test]
fn should_ignore_unknown_fields_when_decoding() {
    // Jackson 默认忽略未知字段：解码成功且不影响已知字段，重新序列化不再带出未知键。
    let panel: PrintPanel = serde_json::from_str(
        r#"{
            "paperWidth": 100.5,
            "unknownPanelField": {"nested": 1},
            "modelList": [
                {"classify": "text", "top": 7, "unknownModelField": [1, 2]}
            ],
            "unknownTail": null
        }"#,
    )
    .unwrap();
    assert_eq!(panel.paper_width, 100.5);
    assert_eq!(panel.model_list.as_ref().map(Vec::len), Some(1));
    let model = &panel.model_list.as_ref().unwrap()[0];
    assert_eq!(model.classify.as_deref(), Some("text"));
    assert_eq!(model.top, 7);

    let value = serde_json::to_value(model).unwrap();
    assert!(value.get("unknownModelField").is_none());
    assert_eq!(value["top"], Value::from(7));

    // 数据集/字段同样忽略未知键且不影响已知字段。
    let dataset: PanelDataset = serde_json::from_str(
        r#"{"id":"set-1","query":"select 1","unknownDatasetField":true,
            "fields":[{"id":"f1","type":"text","unknownField":"x"}]}"#,
    )
    .unwrap();
    assert_eq!(dataset.query.as_deref(), Some("select 1"));
    assert_eq!(dataset.fields.len(), 1);
    assert_eq!(dataset.fields[0].id.as_deref(), Some("f1"));
}
