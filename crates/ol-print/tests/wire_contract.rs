//! P3c 线协议契约测试：读取源 Java 探针生成的 `tests/fixtures/wire` 夹具，
//! 逐键断言 `ConnectTestResult`、`PrintTaskResult`、`PrintRequest` 与 `ContentCodec`
//! 的序列化/反序列化结果，并核对 MANIFEST.sha256 与全部夹具文件一致。
//!
//! 夹具全部由源 Java 项目（Spring Boot 4.2.0 + Jackson 3.1.8）实测生成，
//! 生成脚本为 `scripts/gen-p3c-goldens.ps1`，来源与证据见同目录 `README.md`。
//! 本测试不联网、不调用 Java，也不写入任何文件。

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use ol_print::engine::{
    CODE_PARAM_REQUIRED, CODE_UNKNOWN, CODE_UNSUPPORTED_RENDER, CODE_UNSUPPORTED_TOOL_TYPE,
    ConnectTestResult, ContentSource, ContentValue, MAX_REQUEST_BODY_BYTES, PrintError,
    PrintRequest, PrintTaskResult, PrintTaskStatus, RenderMode,
};
use serde_json::Value;
use serde_json::json;
use sha2::Digest;
use sha2::Sha256;

/// 线协议夹具根目录：`crates/ol-print/tests/fixtures/wire`。
fn fixture_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("wire")
}

/// 读取夹具文本（UTF-8）。
///
/// 形参 `name`：夹具文件名（相对 wire 目录）。
fn read_fixture(name: &str) -> String {
    fs::read_to_string(fixture_root().join(name))
        .unwrap_or_else(|error| panic!("读取夹具 {name} 失败: {error}"))
}

/// 读取夹具并解析为 JSON 值（保留键序）。
///
/// 形参 `name`：夹具文件名（相对 wire 目录）。
fn fixture_value(name: &str) -> Value {
    serde_json::from_str(&read_fixture(name))
        .unwrap_or_else(|error| panic!("解析夹具 {name} 失败: {error}"))
}

/// 计算字节的 SHA256 小写十六进制。
///
/// 形参 `bytes`：待摘要字节。
fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

#[test]
fn should_match_manifest_sha256_for_wire_fixtures() {
    let root = fixture_root();
    let manifest = read_fixture("MANIFEST.sha256");
    let mut listed = BTreeMap::new();
    for line in manifest.lines().filter(|line| !line.trim().is_empty()) {
        let (hash, rel) = line
            .split_once("  ")
            .unwrap_or_else(|| panic!("MANIFEST 行格式应为 '<sha256>  <path>': {line}"));
        assert_eq!(hash.len(), 64, "MANIFEST 哈希应为 64 位: {line}");
        assert!(
            hash.bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
            "MANIFEST 哈希应为小写十六进制: {line}"
        );
        assert!(
            listed.insert(rel.to_owned(), hash.to_owned()).is_none(),
            "MANIFEST 路径重复: {rel}"
        );
    }

    // 仓库夹具目录内的 *.json 与 MANIFEST 一一对应（README.md 与 MANIFEST 自身除外）。
    let mut actual_files = Vec::new();
    for entry in fs::read_dir(&root).expect("wire 夹具目录应可读取") {
        let entry = entry.expect("目录项应可读取");
        if !entry.file_type().expect("文件类型应可读取").is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "README.md" || name == "MANIFEST.sha256" {
            continue;
        }
        actual_files.push(name);
    }
    actual_files.sort();
    assert_eq!(
        actual_files,
        listed.keys().cloned().collect::<Vec<_>>(),
        "MANIFEST 应覆盖且仅覆盖 wire 目录内全部夹具"
    );

    for (rel, expected) in &listed {
        let bytes = fs::read(root.join(rel)).unwrap_or_else(|e| panic!("读取 {rel} 失败: {e}"));
        assert_eq!(&sha256_hex(&bytes), expected, "夹具哈希不一致: {rel}");
    }

    for required in [
        "connect_test.json",
        "print_request_full.json",
        "print_request_minimal.json",
        "print_request_unknown.json",
        "print_task_result.json",
        "print_task_result_pending.json",
        "print_task_result_missing.json",
        "content_codec.json",
    ] {
        assert!(listed.contains_key(required), "缺少夹具: {required}");
    }
}

#[test]
fn should_serialize_connect_test_result_matching_java_fixture() {
    let expected = fixture_value("connect_test.json");
    let result = ConnectTestResult {
        msg: "connect succeed".to_owned(),
        state: "y".to_owned(),
        // 源 Spring Boot Jackson 对 java.util.Date 的实测格式：UTC ISO-8601 带毫秒 + Z。
        current_time: "2026-01-02T03:04:05.000Z".to_owned(),
    };
    let actual = serde_json::to_value(&result).expect("ConnectTestResult 应可序列化");
    assert_eq!(actual, expected);
    // 反序列化同样支持线协议字段名。
    let parsed: ConnectTestResult =
        serde_json::from_value(expected).expect("ConnectTestResult 应可反序列化");
    assert_eq!(parsed, result);
}

#[test]
fn should_serialize_print_task_results_matching_java_fixtures() {
    let success = PrintTaskResult {
        task_id: Some("0123456789abcdef0123456789abcdef".to_owned()),
        status: PrintTaskStatus::Success,
        result_msg: Some("打印成功".to_owned()),
        create_time: 1_767_323_045_000,
        finish_time: 1_767_323_046_000,
    };
    assert_eq!(
        serde_json::to_value(&success).expect("成功结果应可序列化"),
        fixture_value("print_task_result.json")
    );

    let pending = PrintTaskResult {
        task_id: Some("fedcba9876543210fedcba9876543210".to_owned()),
        status: PrintTaskStatus::Pending,
        result_msg: None,
        create_time: 1_767_323_045_000,
        finish_time: 0,
    };
    assert_eq!(
        serde_json::to_value(&pending).expect("待处理结果应可序列化"),
        fixture_value("print_task_result_pending.json")
    );

    // 任务不存在：对齐源 PrintController 的 new PrintTaskResult() + FAIL + 任务不存在。
    let missing = PrintTaskResult::missing();
    assert_eq!(missing.task_id, None);
    assert_eq!(missing.status, PrintTaskStatus::Fail);
    assert_eq!(missing.result_msg.as_deref(), Some("任务不存在"));
    assert_eq!((missing.create_time, missing.finish_time), (0, 0));
    assert_eq!(
        serde_json::to_value(&missing).expect("缺失结果应可序列化"),
        fixture_value("print_task_result_missing.json")
    );

    // 状态枚举按 Jackson 默认序列化为大写枚举名，中文描述逐字对齐源枚举。
    assert_eq!(
        serde_json::to_value(PrintTaskStatus::Running).expect("枚举应可序列化"),
        json!("RUNNING")
    );
    let statuses = [
        (PrintTaskStatus::Pending, "PENDING", "待处理"),
        (PrintTaskStatus::Running, "RUNNING", "打印中"),
        (PrintTaskStatus::Success, "SUCCESS", "成功"),
        (PrintTaskStatus::Fail, "FAIL", "失败"),
    ];
    for (status, wire, description) in statuses {
        assert_eq!(
            serde_json::to_value(status).expect("枚举应可序列化"),
            json!(wire)
        );
        assert_eq!(status.description(), description);
    }
}

#[test]
fn should_deserialize_and_reserialize_full_print_request_fixture() {
    let raw = read_fixture("print_request_full.json");
    let expected: Value = serde_json::from_str(&raw).expect("全字段夹具应为合法 JSON");
    let request: PrintRequest = serde_json::from_str(&raw).expect("21 字段样例应可反序列化");

    assert_eq!(request.prt_tool_type, Some(1));
    assert_eq!(request.print_service_name.as_deref(), Some("测试打印机"));
    assert_eq!(
        request.label_temp_data.as_deref(),
        Some("label-temp-data-测试".as_bytes())
    );
    // @JsonIgnore 派生字段不参与反序列化。
    assert_eq!(request.temp_data_byte, None);
    assert_eq!(request.request_time_zone, None);
    assert_eq!(request.temp_path.as_deref(), Some("C:/temp/demo.btw"));
    assert_eq!(request.print_mode.as_deref(), Some("async"));
    assert_eq!(
        request.callback_url.as_deref(),
        Some("http://127.0.0.1:9000/callback")
    );
    assert_eq!(request.print_render_mode.as_deref(), Some("vector_draw"));
    assert_eq!(request.content_to_pdf, Some(true));
    assert_eq!(request.template_format.as_deref(), Some("yaml"));
    assert_eq!(request.text_to_outlines, Some(false));
    assert_eq!(request.embed_subset, Some(true));
    assert_eq!(
        request.pdf_data.as_deref(),
        Some("%PDF-1.4 测试".as_bytes())
    );
    assert_eq!(request.file_path.as_deref(), Some("C:/data/order.pdf"));
    assert_eq!(request.ocr_no.as_deref(), Some("OCR-20260102-0001"));

    // printDatas 保留行内键序与值类型（含 null）。
    let rows = request.print_datas.as_ref().expect("printDatas 应存在");
    assert_eq!(rows.len(), 2);
    let first_keys: Vec<&str> = rows[0].keys().map(String::as_str).collect();
    assert_eq!(
        first_keys,
        ["orderNo", "商品名", "qty", "amount", "flag", "note"]
    );
    assert_eq!(rows[0]["orderNo"], json!("SO-001"));
    assert_eq!(rows[0]["商品名"], json!("标签纸"));
    assert_eq!(rows[0]["qty"], json!(2));
    assert_eq!(rows[0]["amount"], json!(12.5));
    assert_eq!(rows[0]["flag"], json!(true));
    assert_eq!(rows[0]["note"], Value::Null);
    assert_eq!(rows[1].len(), 1);
    assert_eq!(rows[1]["orderNo"], json!("SO-002"));

    // ContentValue 解码：文本字段保持原样，图片字段 Base64 解码为 PNG 魔数。
    let text_of = |value: &Option<ContentValue>| {
        value
            .as_ref()
            .and_then(ContentValue::decode_text)
            .expect("文本内容应可解码")
    };
    assert_eq!(text_of(&request.html_data), "<html>测试</html>");
    assert_eq!(text_of(&request.json_data), "{\"charSet\":\"UTF-8\"}");
    assert_eq!(
        text_of(&request.xml_data),
        "<?xml version=\"1.0\"?><label/>"
    );
    assert_eq!(text_of(&request.text_data), "hello 世界");
    assert_eq!(
        text_of(&request.svg_data),
        "<svg xmlns=\"http://www.w3.org/2000/svg\"/>"
    );
    assert_eq!(
        request
            .image_data
            .as_ref()
            .and_then(ContentValue::as_bytes)
            .as_deref(),
        Some([0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A].as_slice())
    );

    // 重新序列化与 Java 夹具逐键一致，且派生/忽略字段不出现在输出中。
    let actual = serde_json::to_value(&request).expect("PrintRequest 应可序列化");
    assert_eq!(actual, expected);
    assert_eq!(
        actual.as_object().map(serde_json::Map::len),
        Some(21),
        "线协议应恰好输出 21 个字段"
    );
    let actual_text = serde_json::to_string(&request).expect("PrintRequest 应可序列化");
    for forbidden in ["tempDataByte", "requestTimeZone", "syncMode"] {
        assert!(
            !actual_text.contains(forbidden),
            "序列化结果不应包含 {forbidden}: {actual_text}"
        );
    }
}

#[test]
fn should_serialize_minimal_print_request_with_all_null_fields_and_no_ignored_fields() {
    let expected = fixture_value("print_request_minimal.json");
    let raw = read_fixture("print_request_minimal.json");
    let request: PrintRequest = serde_json::from_str(&raw).expect("空请求应可反序列化");
    assert_eq!(request, PrintRequest::default());

    let actual = serde_json::to_value(&request).expect("PrintRequest 应可序列化");
    assert_eq!(actual, expected);
    let object = actual.as_object().expect("序列化结果应为对象");
    assert_eq!(object.len(), 21);
    for key in ["tempDataByte", "requestTimeZone", "syncMode"] {
        assert!(!object.contains_key(key), "不应包含字段 {key}");
    }
}

#[test]
fn should_ignore_unknown_fields_like_spring_boot_jackson() {
    let expected = fixture_value("print_request_unknown.json");
    // 在源夹具输入基础上追加未知字段，验证反序列化忽略未知属性。
    let mut input = expected.clone();
    let object = input.as_object_mut().expect("夹具应为对象");
    object.insert("unknownField".to_owned(), json!({"a": 1}));
    object.insert("anotherUnknown".to_owned(), json!("ignored"));
    let request: PrintRequest = serde_json::from_value(input).expect("未知字段应被忽略");
    assert_eq!(request.prt_tool_type, Some(4));
    assert_eq!(request.print_service_name.as_deref(), Some("ZPL 打印机"));
    assert_eq!(
        serde_json::to_value(&request).expect("PrintRequest 应可序列化"),
        expected
    );
}

#[test]
fn should_decode_content_values_like_java_content_codec_fixture() {
    let fixture = fixture_value("content_codec.json");
    let expected_map = fixture.as_object().expect("content_codec 夹具应为对象");
    // 与 tools/java-golden/PrintWireGoldenGen.java 的输入 JSON 保持一致；
    // JSON 数组/对象经 Jackson 反序列化为 List/Map 后按 Java toString 文本形态保存。
    let inputs = [
        ("plain", json!("hello 世界")),
        ("base64", json!("aGVsbG8g5LiW55WM")),
        ("padded_base64", json!("aGk=")),
        ("no_pad_base64", json!("YWJj")),
        ("short", json!("ab")),
        ("non_multiple_of_4", json!("abcde")),
        ("invalid_padding", json!("A===")),
        ("with_space", json!("YW Jj")),
        ("trailing_bits", json!("AB==")),
        ("invalid_utf8", json!("1234")),
        ("array_numbers", json!([72, 105])),
        ("array_mixed", json!([72, "a", null, true])),
        ("object", json!({"b": 2, "a": "x"})),
        ("number", json!(72)),
        ("double", json!(1.5)),
        ("bool", json!(true)),
        ("null", Value::Null),
    ];
    assert_eq!(expected_map.len(), inputs.len());

    for (name, input) in inputs {
        let expected = expected_map
            .get(name)
            .unwrap_or_else(|| panic!("夹具缺少用例 {name}"));
        let content: Option<ContentValue> = serde_json::from_value(input)
            .unwrap_or_else(|error| panic!("用例 {name} 解析失败: {error}"));
        let decoded = content.and_then(|value| value.decode_text());
        let actual = serde_json::to_value(decoded).expect("解码结果应可序列化");
        assert_eq!(&actual, expected, "ContentCodec 用例 {name} 不一致");
    }
}

#[test]
fn should_parse_render_modes_and_content_sources_like_java() {
    let cases = [
        ("vector", RenderMode::Vector),
        ("VECTOR", RenderMode::Vector),
        ("raster", RenderMode::Bitmap),
        ("bitmap", RenderMode::Bitmap),
        ("vector_draw", RenderMode::VectorDraw),
        ("  VECTOR_DRAW\t", RenderMode::VectorDraw),
        ("\u{0001}pdf", RenderMode::Pdf),
        ("raw", RenderMode::Raw),
        ("pdf", RenderMode::Pdf),
        ("ps", RenderMode::Postscript),
        ("postscript", RenderMode::Postscript),
        ("pcl", RenderMode::Pcl),
        ("text", RenderMode::TextPlain),
        ("text_plain", RenderMode::TextPlain),
        ("html", RenderMode::TextHtml),
        ("text_html", RenderMode::TextHtml),
        ("image", RenderMode::Image),
        ("", RenderMode::Vector),
        ("   ", RenderMode::Vector),
        ("unknown", RenderMode::Vector),
        ("text/html", RenderMode::Vector),
    ];
    for (name, expected) in cases {
        assert_eq!(RenderMode::from_name(name), expected, "模式名 {name:?}");
    }

    let modes = [
        (RenderMode::Vector, "VECTOR", true),
        (RenderMode::Bitmap, "BITMAP", true),
        (RenderMode::VectorDraw, "VECTOR_DRAW", true),
        (RenderMode::Raw, "RAW", false),
        (RenderMode::Pdf, "PDF", false),
        (RenderMode::Postscript, "POSTSCRIPT", false),
        (RenderMode::Pcl, "PCL", false),
        (RenderMode::TextPlain, "TEXT_PLAIN", false),
        (RenderMode::TextHtml, "TEXT_HTML", false),
        (RenderMode::Image, "IMAGE", false),
    ];
    for (mode, name, self_drawn) in modes {
        assert_eq!(mode.as_str(), name);
        assert_eq!(mode.to_string(), name);
        assert_eq!(mode.is_self_drawn(), self_drawn);
        assert_eq!(mode.is_doc_delivery(), !self_drawn);
    }

    let sources = [
        (ContentSource::Template, "TEMPLATE"),
        (ContentSource::Pdf, "PDF"),
        (ContentSource::Html, "HTML"),
        (ContentSource::Text, "TEXT"),
        (ContentSource::Image, "IMAGE"),
        (ContentSource::Svg, "SVG"),
    ];
    for (source, name) in sources {
        assert_eq!(source.as_str(), name);
        assert_eq!(source.to_string(), name);
    }
    assert_eq!(
        format!(
            "内容{}不支持渲染模式{}",
            ContentSource::Svg.as_str(),
            RenderMode::Pdf.as_str()
        ),
        "内容SVG不支持渲染模式PDF"
    );
}

#[test]
fn should_expose_error_codes_and_messages() {
    assert_eq!(CODE_PARAM_REQUIRED, 4001);
    assert_eq!(CODE_UNSUPPORTED_TOOL_TYPE, 2461);
    assert_eq!(CODE_UNSUPPORTED_RENDER, 2462);
    assert_eq!(CODE_UNKNOWN, 5000);
    assert_eq!(MAX_REQUEST_BODY_BYTES, 64 * 1024 * 1024);

    let business = PrintError::business(
        CODE_UNSUPPORTED_TOOL_TYPE,
        "打印工具类型[99]未找到对应的打印提供者",
    );
    assert_eq!(business.code(), 2461);
    assert_eq!(business.message(), "打印工具类型[99]未找到对应的打印提供者");
    assert_eq!(
        business.to_string(),
        "打印工具类型[99]未找到对应的打印提供者"
    );

    let system = PrintError::system("模板数据为空");
    assert_eq!(system.code(), 5000);
    assert_eq!(system.message(), "模板数据为空");
    assert_eq!(system.to_string(), "模板数据为空");
}
