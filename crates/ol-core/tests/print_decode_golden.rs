//! P3a 打印模板解码 Golden 校验。
//!
//! 本文件由 XML/JSON/YAML 三组解码 Golden 共用：读取仓库内
//! `tests/fixtures/print/cases/decode/<格式>/*`，经对应解码器解码后与
//! `golden/decode/<格式>/*.json` 递归比对；Golden 为字面量 `null` 表示源实现解码失败，
//! 断言返回 `None`。同时移植源 `ClXmlFixtureDecodeTest` 与 `DecodeXMLDocNormalizeTest`
//! 的语义断言，并覆盖默认值、非法 UTF-8 替换、DOCTYPE/XXE 拒绝、JSON/YAML 容错边界、
//! 格式注册表与内容嗅探。夹具是源实现的字节级真理来源，本测试只读不写。

use std::fs;
use std::path::{Path, PathBuf};

use ol_core::print::decode::TemplateFormat;
use ol_core::print::decode::decode_by_name;
use ol_core::print::decode::decode_json;
use ol_core::print::decode::decode_xml;
use ol_core::print::decode::decode_xml_bytes;
use ol_core::print::decode::decode_yaml;
use ol_core::print::decode::is_registered_format;
use ol_core::print::decode::px_to_mm;
use ol_core::print::decode::sniff;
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

/// 指定格式的解码用例目录。
///
/// 形参 `format`：格式目录名（`xml`/`json`/`yaml`）。
fn format_cases_dir(format: &str) -> PathBuf {
    fixture_root().join("cases").join("decode").join(format)
}

/// 指定格式的解码 Golden 目录。
///
/// 形参 `format`：格式目录名（`xml`/`json`/`yaml`）。
fn format_goldens_dir(format: &str) -> PathBuf {
    fixture_root().join("golden").join("decode").join(format)
}

/// XML 解码用例目录。
fn xml_cases_dir() -> PathBuf {
    format_cases_dir("xml")
}

/// 列出目录下指定扩展名的文件并按路径排序。
///
/// 形参 `dir`：待枚举的目录；
/// 形参 `extension`：目标扩展名（不含点）。
fn files_with_extension(dir: &Path, extension: &str) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("读取目录失败 {}: {error}", dir.display()))
        .map(|entry| entry.expect("目录项应可读取").path())
        .filter(|path| {
            path.extension()
                .and_then(|value| value.to_str())
                .is_some_and(|value| value == extension)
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

/// 读取指定格式的用例字节。
///
/// 形参 `format`：格式目录名（`xml`/`json`/`yaml`）；
/// 形参 `name`：用例文件名（含扩展名）。
fn read_case_bytes(format: &str, name: &str) -> Vec<u8> {
    let path = format_cases_dir(format).join(name);
    fs::read(&path).unwrap_or_else(|error| panic!("读取用例失败 {}: {error}", path.display()))
}

/// 读取 XML 夹具文本。
///
/// 形参 `name`：夹具文件名（位于 `cases/decode/xml`）。
fn read_xml_case(name: &str) -> String {
    let path = xml_cases_dir().join(name);
    fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("读取 XML 失败 {}: {error}", path.display()))
}

/// 字节解码函数签名：输入模板字节，输出解码面板。
type ByteDecoder = fn(&[u8]) -> Option<PrintPanel>;

/// JSON 解码字节入口：先按 UTF-8 损失性解码，对齐 Java `new String(bytes, UTF_8)`。
///
/// 形参 `bytes`：JSON 模板字节。
fn decode_json_bytes(bytes: &[u8]) -> Option<PrintPanel> {
    decode_json(&String::from_utf8_lossy(bytes))
}

/// YAML 解码字节入口：先按 UTF-8 损失性解码，对齐 Java `new String(bytes, UTF_8)`。
///
/// 形参 `bytes`：YAML 模板字节。
fn decode_yaml_bytes(bytes: &[u8]) -> Option<PrintPanel> {
    decode_yaml(&String::from_utf8_lossy(bytes))
}

/// 逐用例解码并与 Golden 比对：`null` Golden 断言 `None`，其余比较 JSON 值。
///
/// 形参 `format`：格式目录名（`xml`/`json`/`yaml`）；
/// 形参 `extension`：用例文件扩展名；
/// 形参 `decode`：字节解码函数；
/// 形参 `min_cases`：Golden 语料的最低用例数（防止目录意外清空或漏拷）。
fn assert_format_goldens(format: &str, extension: &str, decode: ByteDecoder, min_cases: usize) {
    let cases_dir = format_cases_dir(format);
    let goldens_dir = format_goldens_dir(format);
    let cases = files_with_extension(&cases_dir, extension);
    assert!(
        cases.len() >= min_cases,
        "{format} 解码用例数 {} 低于 Golden 语料的最低覆盖 {min_cases}",
        cases.len()
    );
    for case_path in cases {
        let bytes = fs::read(&case_path)
            .unwrap_or_else(|error| panic!("读取用例失败 {}: {error}", case_path.display()));
        let file_stem = case_path
            .file_stem()
            .expect("用例应有文件名")
            .to_string_lossy();
        let golden_path = goldens_dir.join(format!("{file_stem}.json"));
        let golden = read_json(&golden_path);
        let actual = decode(&bytes);
        match golden {
            Value::Null => assert!(
                actual.is_none(),
                "{} 的 Golden 为 null，解码应返回 None",
                case_path.display()
            ),
            expected => {
                let panel = actual.unwrap_or_else(|| panic!("{} 应可解码", case_path.display()));
                assert_eq!(
                    serde_json::to_value(&panel).expect("面板应可序列化"),
                    expected,
                    "{} 的解码结果与 Golden 不一致",
                    case_path.display()
                );
            }
        }
    }
}

/// 按组件类型查找首个模型。
///
/// 形参 `panel`：已解码的面板；
/// 形参 `classify`：组件类型名（如 `panel`、`text`、`qrcode`）。
fn first_model<'a>(panel: &'a PrintPanel, classify: &str) -> &'a PrintModel {
    panel
        .model_list
        .as_ref()
        .expect("面板应包含 modelList")
        .iter()
        .find(|model| model.classify.as_deref() == Some(classify))
        .unwrap_or_else(|| panic!("缺少 {classify} 组件"))
}

/// 统计指定类型的组件数量。
///
/// 形参 `panel`：已解码的面板；
/// 形参 `classify`：组件类型名。
fn count_models(panel: &PrintPanel, classify: &str) -> usize {
    panel
        .model_list
        .as_ref()
        .expect("面板应包含 modelList")
        .iter()
        .filter(|model| model.classify.as_deref() == Some(classify))
        .count()
}

#[test]
fn should_match_xml_decode_goldens() {
    assert_format_goldens("xml", "xml", decode_xml_bytes, 8);
}

#[test]
fn should_match_json_decode_goldens() {
    // 12 例：6 例由 XML 派生 + 6 例手写（空/空对象/非法/显式 null/未知字段/pager）。
    assert_format_goldens("json", "json", decode_json_bytes, 12);
}

#[test]
fn should_match_yaml_decode_goldens() {
    // 11 例：6 例由 XML 派生 + 5 例手写（非法/顶层列表/标量/未知字段/全字段）。
    assert_format_goldens("yaml", "yaml", decode_yaml_bytes, 11);
}

#[test]
fn should_preserve_derived_properties_across_json_and_yaml() {
    // 派生用例把 XML 解码结果经 Jackson/SnakeYAML 序列化，字段值与 XML 一致；
    // 逐格式断言组件数、纸张、extProps/fontVAlign 的 null、isFix 与数据源列表。
    let decoders: [(&str, &str, ByteDecoder); 2] = [
        ("json", "json", decode_json_bytes),
        ("yaml", "yaml", decode_yaml_bytes),
    ];
    for (format, extension, decode) in decoders {
        let carr_name = format!("carr_label_temp_cl_01.{extension}");
        let carr = decode(&read_case_bytes(format, &carr_name))
            .unwrap_or_else(|| panic!("{format} 的 carr 派生用例应可解码"));
        assert_eq!((carr.paper_width, carr.paper_height), (120.0, 80.0));
        assert_eq!(carr.paper_scale, 1);
        assert_eq!(carr.model_list.as_ref().map(Vec::len), Some(3));
        assert_eq!(carr.model_parameter_list.as_ref().map(Vec::len), Some(71));
        assert!(carr.datasource_list.is_none());
        assert!(carr.query_param_list.is_none());
        let panel = first_model(&carr, "panel");
        assert_eq!(panel.is_fix, 0);
        assert!(panel.ext_props.is_none());
        assert!(panel.font_v_align.is_none());
        let var_text = first_model(&carr, "varText");
        assert_eq!(var_text.code_text.as_deref(), Some("$P{carr_code}"));
        assert_eq!(var_text.pre_value.as_deref(), Some("carr_code"));
        let qrcode = first_model(&carr, "qrcode");
        assert_eq!(qrcode.qr_error_level.as_deref(), Some("H"));
        assert!(qrcode.ext_props.is_none());
        assert!(qrcode.font_v_align.is_none());

        let seq_name = format!("seq_lpn_label_temp_cl_01.{extension}");
        let seq = decode(&read_case_bytes(format, &seq_name))
            .unwrap_or_else(|| panic!("{format} 的 seq_lpn 派生用例应可解码"));
        assert_eq!((seq.paper_width, seq.paper_height), (60.0, 40.0));
        assert_eq!(seq.paper_scale, 5);
        assert_eq!(seq.model_list.as_ref().map(Vec::len), Some(38));
        assert_eq!(count_models(&seq, "line"), 12);
        assert_eq!(count_models(&seq, "varText"), 10);
        assert_eq!(seq.model_parameter_list.as_ref().map(Vec::len), Some(34));
        assert!(seq.datasource_list.is_none());
        let panel = first_model(&seq, "panel");
        assert_eq!(panel.is_fix, 0);
        // seq_lpn 的全部组件在 XML 中显式 isFix="0"，派生 JSON/YAML 必须保持 0。
        let text = first_model(&seq, "text");
        assert_eq!(text.is_fix, 0);
        assert!(
            text.code_text
                .as_deref()
                .is_some_and(|content| content.starts_with("<div>"))
        );
        assert!(text.font_v_align.is_none());
        assert!(text.ext_props.is_none());
    }
}

#[test]
fn should_ignore_unknown_fields_and_return_none_on_broken_or_empty() {
    // JSON：未知字段忽略，数据源列表照常解析（datasets 缺省为空列表）。
    let json = decode_json_bytes(&read_case_bytes("json", "unknown_fields.json"))
        .expect("JSON 未知字段应容忍");
    assert_eq!(json.char_set.as_deref(), Some("UTF-8"));
    let models = json.model_list.as_ref().expect("应含 modelList");
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].ext_props.as_ref().map(|map| map.len()), Some(1));
    let datasources = json.datasource_list.as_ref().expect("应含 datasourceList");
    assert_eq!(datasources.len(), 1);
    assert_eq!(datasources[0].r#type.as_deref(), Some("DATABASE"));
    assert_eq!(datasources[0].datasets.len(), 1);
    assert!(datasources[0].datasets[0].fields.is_empty());
    assert!(datasources[0].datasets[0].calc_fields.is_empty());

    // JSON 空串、空白、非对象、标量与类型错误 → None。
    assert!(decode_json("").is_none());
    assert!(decode_json(" \n\t ").is_none());
    assert!(decode_json("[]").is_none());
    assert!(decode_json("12345").is_none());
    assert!(decode_json("\"text\"").is_none());
    assert!(decode_json(r#"{"gridSize": {"a": 1}}"#).is_none());

    // YAML：未知字段忽略，可选字段 null 等价缺键。
    let yaml = decode_yaml_bytes(&read_case_bytes("yaml", "unknown_fields.yaml"))
        .expect("YAML 未知字段应容忍");
    assert_eq!(yaml.char_set.as_deref(), Some("UTF-8"));
    assert_eq!(yaml.model_list.as_ref().map(Vec::len), Some(1));
    assert_eq!(yaml.model_parameter_list.as_ref().map(Vec::len), Some(1));
    assert_eq!(
        decode_yaml("{}").map(|panel| (panel.bg_color, panel.model_list)),
        decode_yaml("bgColor: null\nmodelList: null")
            .map(|panel| (panel.bg_color, panel.model_list))
    );
    // YAML 顶层非映射（列表/标量）、空文本、空白与注释文档 → None。
    assert!(decode_yaml_bytes(&read_case_bytes("yaml", "non_mapping.yaml")).is_none());
    assert!(decode_yaml_bytes(&read_case_bytes("yaml", "scalar.yaml")).is_none());
    assert!(decode_yaml("").is_none());
    assert!(decode_yaml(" \n\t ").is_none());
    assert!(decode_yaml("# 只有注释\n").is_none());
}

#[test]
fn should_sniff_formats_with_java_trim_semantics() {
    assert_eq!(sniff(b""), TemplateFormat::Yaml);
    assert_eq!(sniff(b" \t\r\n"), TemplateFormat::Yaml);
    assert_eq!(sniff(b"<model/>"), TemplateFormat::Xml);
    assert_eq!(sniff(b" \t<model/>"), TemplateFormat::Xml);
    assert_eq!(sniff(br#"{"charSet": "UTF-8"}"#), TemplateFormat::Json);
    assert_eq!(sniff(b"[1, 2]"), TemplateFormat::Json);
    assert_eq!(sniff(b"charSet: UTF-8"), TemplateFormat::Yaml);
    // Java String.trim 去掉 <= U+0020：SOH 前导被去掉后按 XML 嗅探。
    assert_eq!(sniff("\u{0001}<model/>".as_bytes()), TemplateFormat::Xml);
    // U+3000 全角空格不属于 Java trim 范围，首字符即非 `<`/`{`/`[` → YAML。
    assert_eq!(sniff("\u{3000}<model/>".as_bytes()), TemplateFormat::Yaml);
    // 仅由控制字符/空白组成的输入 trim 后为空 → YAML。
    assert_eq!(
        sniff("\u{0001}\u{001F} \t".as_bytes()),
        TemplateFormat::Yaml
    );
}

#[test]
fn should_register_lookup_and_decode_by_name() {
    // 三种内置格式可按名解码，结果与直接解码一致。
    for (format, name) in [
        ("xml", "minimal_text.xml"),
        ("json", "minimal_text.json"),
        ("yaml", "minimal_text.yaml"),
    ] {
        let bytes = read_case_bytes(format, name);
        let by_name =
            decode_by_name(format, &bytes).unwrap_or_else(|| panic!("{format} 应按注册名解码成功"));
        let direct = match format {
            "xml" => decode_xml_bytes(&bytes),
            "json" => decode_json_bytes(&bytes),
            _ => decode_yaml_bytes(&bytes),
        };
        assert_eq!(Some(by_name), direct, "{format} 的按名解码应与直接解码一致");
        assert!(is_registered_format(format));
    }

    // 未注册、空串与大小写不匹配 → None（对齐源 Map.get(format) 精确匹配）。
    let json = read_case_bytes("json", "minimal_text.json");
    assert!(decode_by_name("JSON", &json).is_none());
    assert!(decode_by_name("", &json).is_none());
    assert!(decode_by_name("rdlx", &json).is_none());
    assert!(!is_registered_format("JSON"));
    assert!(!is_registered_format(""));

    // 分派不嗅探：JSON 内容按 xml 解码必须失败；若走 sniff 会被改成 json 并成功。
    assert!(decode_by_name("xml", br#"{"charSet":"UTF-8"}"#).is_none());
    // YAML 语法本身接受 JSON 流映射，按 yaml 分派可正常得到字段（非嗅探结果）。
    assert_eq!(
        decode_by_name("yaml", br#"{"charSet":"UTF-8"}"#).and_then(|panel| panel.char_set),
        Some("UTF-8".to_owned())
    );

    // 三种格式统一 UTF-8 lossy（对齐 Java new String(bytes, UTF_8)）。
    let lossy = decode_by_name("json", b"{\"charSet\":\"\xFF\"}").expect("非法 UTF-8 应替换");
    assert_eq!(lossy.char_set.as_deref(), Some("\u{FFFD}"));
}

#[test]
fn should_match_json_decoder_nulls_and_type_coercions() {
    // 显式 null 与缺键：可选字段保持 None，列表字段保持显式空列表。
    let panel = decode_json_bytes(&read_case_bytes("json", "nulls_and_missing.json"))
        .expect("显式 null 应可解码");
    assert_eq!(panel.bg_color, None);
    assert_eq!((panel.paper_width, panel.paper_height), (0.0, 0.0));
    assert!(panel.print_attribute.is_none());
    assert!(panel.model_list.is_none());
    assert_eq!(panel.model_parameter_list, Some(Vec::new()));
    assert!(panel.datasource_list.is_none());
    assert!(panel.query_param_list.is_none());
    assert!(panel.table_not_print_height.is_none());

    // 空对象全部取模型默认值（Golden empty_object.json 的期望）。
    let empty =
        decode_json_bytes(&read_case_bytes("json", "empty_object.json")).expect("空对象应可解码");
    assert_eq!(empty, PrintPanel::default());

    // P-58：Jackson 3 接受字符串↔数字/布尔等宽容转换，serde_json 严格拒绝 → None。
    for coerced in [
        r#"{"gridSize": "5"}"#,
        r#"{"paperWidth": "12.5"}"#,
        r#"{"charSet": 123}"#,
        r#"{"modelList": [{"border": 1}]}"#,
        r#"{"modelList": [{"zIndex": 7.9}]}"#,
    ] {
        assert!(
            decode_json(coerced).is_none(),
            "Jackson 宽容形态不应被 serde_json 接受: {coerced}"
        );
    }

    // 双方都拒绝：对象→字符串、布尔→整数、显式 null→未容错的基本类型。
    for rejected in [
        r#"{"charSet": {"a": 1}}"#,
        r#"{"gridSize": true}"#,
        r#"{"gridSize": null}"#,
    ] {
        assert!(decode_json(rejected).is_none(), "应拒绝: {rejected}");
    }
}

#[test]
fn should_decode_source_xml_fixtures() {
    // carr：组件几何按 px→mm 归一化（340px→120mm）。
    let carr_text = read_xml_case("carr_label_temp_cl_01.xml");
    let carr = decode_xml(&carr_text).expect("carr 夹具应可解码");
    // 纸张尺寸（XML 本身即 mm）。
    assert_eq!(carr.paper_width, 120.0);
    assert_eq!(carr.paper_height, 80.0);
    // 组件构成：panel + qrcode + varText = 3。
    let carr_models = carr.model_list.as_ref().expect("carr 应含 modelList");
    assert_eq!(carr_models.len(), 3);
    // panel 组件：width=340px → 340×2540/7200=119.9→120mm；height=227px→80mm；left=20px→7mm。
    let paper = first_model(&carr, "panel");
    assert_eq!(paper.width, 120);
    assert_eq!(paper.height, 80);
    assert_eq!(paper.left, 7);
    assert_eq!(paper.top, 0);
    // varText：width=338→119mm height=20→7mm top=194→68mm left=0→0mm。
    let var_text = first_model(&carr, "varText");
    assert_eq!(var_text.width, 119);
    assert_eq!(var_text.height, 7);
    assert_eq!(var_text.top, 68);
    assert_eq!(var_text.left, 0);
    // varText 内容与字体（codeText 元素体 + 属性）。
    assert_eq!(var_text.code_text.as_deref(), Some("$P{carr_code}"));
    assert_eq!(var_text.font_family.as_deref(), Some("黑体"));
    assert_eq!(var_text.font_size, 22.0);
    // qrcode：194px→68mm；codeWidth/codeHeight 同步归一化。
    let qrcode = first_model(&carr, "qrcode");
    assert_eq!(qrcode.width, 68);
    assert_eq!(qrcode.height, 68);
    assert_eq!(qrcode.code_width, 68);
    assert_eq!(qrcode.code_height, 68);
    assert_eq!(qrcode.qr_error_level.as_deref(), Some("H"));
    // 变量表：71 个 parameter（含 fx_/vn_ 分组节点）。
    assert_eq!(carr.model_parameter_list.as_ref().map(Vec::len), Some(71));

    // seq_lpn：模板全类型组件归一化。
    let seq_text = read_xml_case("seq_lpn_label_temp_cl_01.xml");
    let seq = decode_xml(&seq_text).expect("seq_lpn 夹具应可解码");
    let seq_models = seq.model_list.as_ref().expect("seq_lpn 应含 modelList");
    // 组件构成：barcode1+box1+line12+panel1+qrcode1+text12+varText10=38。
    assert_eq!(seq_models.len(), 38);
    assert_eq!(count_models(&seq, "line"), 12);
    assert_eq!(count_models(&seq, "varText"), 10);
    // text 内容契约：静态文本 codeText 带 <div> 前缀（引擎 substring(5) 剥离）。
    let text = first_model(&seq, "text");
    let text_content = text.code_text.as_deref().expect("text 应含 codeText");
    assert!(text_content.starts_with("<div>"));
    assert!(text_content.contains("物料标识卡"));
    // 变量表 34 个。
    assert_eq!(seq.model_parameter_list.as_ref().map(Vec::len), Some(34));
    // 精确值锁死 panel 的归一化结果（scale=5 路径：850×2540/(7200×5)=59.97→60；567→40；20→1）。
    let panel_model = first_model(&seq, "panel");
    assert_eq!(panel_model.left, 1);
    assert_eq!(panel_model.top, 0);
    assert_eq!(panel_model.width, 60);
    assert_eq!(panel_model.height, 40);
    // 全部组件几何不超纸张（归一化后须落 mm 量级）。
    for model in seq_models {
        assert!(
            model.left + model.width <= panel_model.width + 1,
            "组件 {:?} 右缘须在纸张内",
            model.title
        );
        assert!(
            model.top + model.height <= panel_model.height + 1,
            "组件 {:?} 下缘须在纸张内",
            model.title
        );
    }
    // 精确值锁死 qrcode 的归一化结果（173→12；left=544→38；top=377→27）。
    let seq_qrcode = first_model(&seq, "qrcode");
    assert_eq!(seq_qrcode.left, 38);
    assert_eq!(seq_qrcode.top, 27);
    assert_eq!(seq_qrcode.width, 12);
    assert_eq!(seq_qrcode.height, 12);
}

#[test]
fn should_normalize_px_to_mm_across_scales() {
    // 源 DecodeXMLDocNormalizeTest 的参数化边界。
    let cases = [
        (340, 1, 120), // carr 纸张宽：120mm×2.8346
        (227, 1, 80),  // carr 纸张高
        (20, 1, 7),    // carr panel left：20px→7.06→7
        (194, 1, 68),  // carr qrcode 边长
        (338, 1, 119), // carr varText 宽
        (300, 5, 21),  // 显示值含倍数场景反归一：300px/(5 倍)=60px→21mm
        (0, 1, 0),
        (100, 0, 35), // paperScale 缺省按 1：100px→35.28→35
        (850, 5, 60), // 60mm 在 ×5 倍下的真实 px：60×2.8346×5=850.4→60
    ];
    for (px, paper_scale, expected_mm) in cases {
        assert_eq!(
            px_to_mm(px, paper_scale),
            expected_mm,
            "px={px}, paper_scale={paper_scale}"
        );
    }

    // Java `Math.round(double)` 为 floor(x + 0.5)：负半值向正无穷进位，而非 Rust `f64::round` 的远离零。
    assert_eq!(px_to_mm(180, 1), 64); // 63.5 → 64
    assert_eq!(px_to_mm(-180, 1), -63); // -63.5 → -63（Rust round 会得 -64）
    assert_eq!(px_to_mm(-360, 1), -127); // -127.0 → -127
    assert_eq!(px_to_mm(-1, 1), 0); // -0.3528 → floor(0.1472)=0
    assert_eq!(px_to_mm(1, 1), 0); // 0.3528 → 0
}

#[test]
fn should_apply_root_pager_component_defaults() {
    let xml = r##"<?xml version="1.0" encoding="UTF-8"?>
<model charSet="" tablenotprintH="9" bgColor="" unknownRoot="ignored">
  <pager printOrientation="" />
  <text width="283" height="57" top="28" left="57">
    <title>默认</title>
    <codeText />
  </text>
  <varText inTable="true" width="100" height="100">
    <border borderWidth="2" borderColor="#123456" borderLineSolid="true">true</border>
    <codeText />
  </varText>
  <varText inTable="false" width="100" height="100">
    <border>false</border>
    <codeText />
  </varText>
  <text />
  <null />
</model>"##;
    let panel = decode_xml(xml).expect("最小模板应可解码");

    // 空根属性跳过：charSet/bgColor 保持 None；tablenotprintH 映射 tableNotPrintHeight。
    assert_eq!(panel.char_set, None);
    assert_eq!(panel.bg_color, None);
    assert_eq!(panel.table_not_print_height, Some(9));

    // pager 缺省：份数 1、纸张宽高 1.0、行列数 1、边距 0；空 printOrientation 归一为纵向 "p"。
    let print_attribute = panel.print_attribute.as_ref().expect("应含 printAttribute");
    assert_eq!(print_attribute.print_copy_num, Some(1));
    assert_eq!(print_attribute.print_paper_width, Some(1.0));
    assert_eq!(print_attribute.print_paper_height, Some(1.0));
    assert_eq!(print_attribute.print_paper_col_num, Some(1));
    assert_eq!(print_attribute.print_paper_row_num, Some(1));
    assert_eq!(print_attribute.print_left_margin, Some(0));
    assert_eq!(print_attribute.print_right_margin, Some(0));
    assert_eq!(print_attribute.print_top_margin, Some(0));
    assert_eq!(print_attribute.print_bottom_margin, Some(0));
    assert_eq!(print_attribute.print_paper_col_margin, Some(0));
    assert_eq!(print_attribute.print_paper_row_margin, Some(0));
    assert_eq!(print_attribute.print_orientation.as_deref(), Some("p"));

    // `<text />` 与 `<null />` 无属性，按源 `attributes().isEmpty()` 跳过。
    let models = panel.model_list.as_ref().expect("应含 modelList");
    assert_eq!(models.len(), 3);

    // 非 panel 默认：isFix=1、tableTextFirstShow=0、无 border 子元素时 border=true，
    // 未显式 inTable 时 in_table=false；空 codeText 元素得到空串。
    let default_text = &models[0];
    assert_eq!(default_text.classify.as_deref(), Some("text"));
    assert_eq!(default_text.is_fix, 1);
    assert_eq!(default_text.table_text_first_show, Some(0));
    assert!(!default_text.in_table);
    assert!(default_text.border);
    assert_eq!(default_text.border_color, None);
    assert_eq!(default_text.border_width, 0);
    assert!(!default_text.border_line_solid);
    assert_eq!(default_text.title.as_deref(), Some("默认"));
    assert_eq!(default_text.code_text.as_deref(), Some(""));

    // inTable="true" 置 in_table；border 子元素文本非 "false" 时读取边框属性。
    let bordered = &models[1];
    assert_eq!(bordered.classify.as_deref(), Some("varText"));
    assert!(bordered.in_table);
    assert!(bordered.border);
    assert_eq!(bordered.border_width, 2);
    assert_eq!(bordered.border_color.as_deref(), Some("#123456"));
    assert!(bordered.border_line_solid);

    // `<border>false</border>` 关闭边框；inTable="false" 为 false。
    let border_off = &models[2];
    assert_eq!(border_off.classify.as_deref(), Some("varText"));
    assert!(!border_off.in_table);
    assert!(!border_off.border);
    assert_eq!(border_off.border_color, None);
}

#[test]
fn should_decode_invalid_utf8_lossily_like_java() {
    // 文本节点内出现非法 UTF-8 字节：对齐 Java `new String(bytes, UTF_8)` 的替换行为，
    // 每个非法字节替换为 U+FFFD 后继续解析，而不是整模板解码失败。
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"<model><text width=\"100\"><title>");
    bytes.extend_from_slice(&[0xFF, 0xFE]);
    bytes.extend_from_slice(b"</title><codeText>");
    bytes.extend_from_slice(&[0x80]);
    bytes.extend_from_slice(b"abc</codeText></text></model>");
    let panel = decode_xml_bytes(&bytes).expect("非法 UTF-8 应替换后继续解析");
    let text = first_model(&panel, "text");
    assert_eq!(text.title.as_deref(), Some("\u{FFFD}\u{FFFD}"));
    assert_eq!(text.code_text.as_deref(), Some("\u{FFFD}abc"));

    // 合法 UTF-8 字节与文本入口结果一致。
    let fixture_bytes = fs::read(xml_cases_dir().join("minimal_text.xml")).expect("夹具应可读取");
    let fixture_text = String::from_utf8(fixture_bytes.clone()).expect("夹具为合法 UTF-8");
    assert_eq!(
        decode_xml_bytes(&fixture_bytes),
        decode_xml(&fixture_text),
        "字节入口与文本入口应一致"
    );
}

#[test]
fn should_reject_doctype_external_entity_and_broken_xml() {
    // 仓库夹具：带内部 DTD 与外部实体声明，源安全解析拒绝 → None。
    let doctype_fixture =
        fs::read(xml_cases_dir().join("doctype_rejected.xml")).expect("doctype 夹具应可读取");
    assert!(
        decode_xml_bytes(&doctype_fixture).is_none(),
        "DOCTYPE 必须被拒绝"
    );

    // 外部实体指向真实存在文件：拒绝解析，绝不读取本地文件内容。
    let xxe = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE model [<!ENTITY xxe SYSTEM "file:///C:/Windows/win.ini">]>
<model charSet="UTF-8"><text width="100"><title>&xxe;</title><codeText>&xxe;</codeText></text></model>"#;
    assert!(decode_xml(xxe).is_none(), "外部实体必须被拒绝");

    // 仅外部 DTD 声明（无内部子集）同样拒绝。
    let external_dtd = r#"<!DOCTYPE model SYSTEM "file:///nonexistent/template.dtd">
<model><text width="100"><codeText>x</codeText></text></model>"#;
    assert!(decode_xml(external_dtd).is_none(), "外部 DTD 必须被拒绝");

    // 未声明实体（&nbsp; 等）无 DTD 时解析失败（对齐源 dom4j 未定义实体报错）。
    let unknown_entity = r#"<model><text width="100"><codeText>a&nbsp;b</codeText></text></model>"#;
    assert!(decode_xml(unknown_entity).is_none());

    // 空输入、仅声明、非 XML 文本与截断 XML 均返回 None。
    assert!(decode_xml("").is_none());
    assert!(decode_xml("   \n\t ").is_none());
    assert!(decode_xml(r#"<?xml version="1.0" encoding="UTF-8"?>"#).is_none());
    assert!(decode_xml("not xml at all").is_none());
    assert!(decode_xml("{\"paperWidth\": 100}").is_none());
    assert!(decode_xml("<model><text></model>").is_none());
    let malformed =
        fs::read(xml_cases_dir().join("malformed.xml")).expect("malformed 夹具应可读取");
    assert!(decode_xml_bytes(&malformed).is_none());
}

#[test]
fn should_decode_table_layout_flags_from_instruction_fixtures() {
    // 四语言表头/分页夹具以 camelCase 声明表头固定、首页隐藏与不打印高度。
    // 用例根是 `{ panel, datas }` 包装，取 `panel` 子节点经 `decode_json` 解码；
    // 字段若未被识别（如误写蛇形键），解码结果回落默认值，本测试即失败。
    for language in ["zpl", "tspl", "epl", "escpos"] {
        let dir = fixture_root()
            .join("cases")
            .join("instruction")
            .join(language);

        let head_case = read_json(&dir.join("table_head_fix_hidden.json"));
        let head_panel = decode_json(&head_case["panel"].to_string()).expect("表头夹具应可解码");
        assert_eq!(head_panel.table_head_fix, 1, "{language} tableHeadFix");
        assert_eq!(
            head_panel.first_page_table_head_hidden, 1,
            "{language} firstPageTableHeadHidden"
        );

        let paging_case = read_json(&dir.join("table_paging.json"));
        let paging_panel =
            decode_json(&paging_case["panel"].to_string()).expect("分页夹具应可解码");
        assert_eq!(
            paging_panel.table_not_print_height,
            Some(4),
            "{language} tableNotPrintHeight"
        );
    }
}
