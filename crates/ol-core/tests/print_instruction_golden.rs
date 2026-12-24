//! P3a 打印指令生成器 Golden 校验：各语言指令文本逐字节对齐源生成器。
//!
//! 本文件按指令语言分模块（`zpl`/`tspl`/`epl`/`escpos`），共用夹具读取、
//! 面板反序列化、`typedDatas` 合并、上下文与固定指令环境构造辅助：读取仓库内
//! `cases/instruction/<lang>/*.json`，调用对应语言生成器后与 `golden/instruction/<lang>/<name>.txt`
//! 的 UTF-8 原始字节逐字节比对。夹具是源实现的字节级真理来源，本测试只读不写。

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use chrono::NaiveDate;
use ol_core::print::context::InstructionEnv;
use ol_core::print::context::PageOrientation;
use ol_core::print::context::PdfPrintContext;
use ol_core::print::data::PrintData;
use ol_core::print::instruction::InstructionKind;
use ol_core::print::instruction::generate_by_kind;
use ol_core::print::model::PrintModel;
use ol_core::print::model::PrintPanel;
use serde_json::Value;

/// 指令生成函数签名：面板 + 数据行 + 上下文 + 环境 → 指令文本。
type InstructionGenerate =
    fn(&PrintPanel, &[PrintData], &PdfPrintContext, &InstructionEnv) -> String;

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

/// 把 typedDatas 的十进制文本解析为 JSON 数字：优先整数，失败按浮点。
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
        other => panic!("instruction Golden 不支持 typedDatas 类型: {other}"),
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

/// 构造用例数据行列表（`datas` 合并 `typedDatas` 到首行）。
///
/// 形参 `case`：用例根节点。
fn case_datas(case: &Value) -> Vec<PrintData> {
    let mut rows: Vec<PrintData> = case
        .get("datas")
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
        .map_or(1, |value| value as i32);
    let orientation = if context
        .get("orientation")
        .and_then(Value::as_str)
        .is_some_and(|text| text.eq_ignore_ascii_case("landscape"))
    {
        PageOrientation::Landscape
    } else {
        PageOrientation::Portrait
    };
    let text_to_outlines = context
        .get("textToOutlines")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let embed_subset = context
        .get("embedSubset")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    PdfPrintContext::new(dpi, orientation, copies, text_to_outlines, embed_subset)
        .unwrap_or_else(|error| panic!("ctx 构造失败: {error}"))
}

/// 反序列化用例 `panel` 节点为模板面板。
///
/// 形参 `case`：用例根节点。
fn case_panel(case: &Value) -> PrintPanel {
    serde_json::from_value(case["panel"].clone())
        .unwrap_or_else(|error| panic!("panel 反序列化失败: {error}"))
}

/// 逐用例校验指定语言的指令 Golden（UTF-8 字节逐字节）并检查必备覆盖用例。
///
/// 形参 `lang`：语言目录名（`zpl`/`tspl`/`epl`/`escpos`）；
/// 形参 `generate`：该语言生成函数；
/// 形参 `required`：必须存在的用例主干名列表。
fn assert_instruction_goldens(lang: &str, generate: InstructionGenerate, required: &[&str]) {
    let root = fixture_root();
    let cases_dir = root.join("cases").join("instruction").join(lang);
    let goldens_dir = root.join("golden").join("instruction").join(lang);
    let cases = json_files(&cases_dir);
    assert!(
        cases.len() >= 13,
        "{lang} 指令用例数 {} 低于计划最低覆盖 13",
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

        let panel = case_panel(&case);
        let datas = case_datas(&case);
        let ctx = case_context(&case);
        let env = case_env(&case);
        let actual = generate(&panel, &datas, &ctx, &env);

        let golden_path = goldens_dir.join(format!("{name}.txt"));
        let expected = fs::read(&golden_path)
            .unwrap_or_else(|error| panic!("读取 Golden 失败 {}: {error}", golden_path.display()));
        if actual.as_bytes() != expected.as_slice() {
            panic!(
                "{name} 的 {lang} 指令与 Golden 不一致\n实际输出:\n{actual}\n期望输出:\n{}",
                String::from_utf8_lossy(&expected)
            );
        }
    }

    for name in required {
        assert!(seen.contains(*name), "instruction/{lang} 用例缺少 {name}");
    }
}

/// 四语言静态组件分派：`staticBarcode`/`staticQrcode` 不参与 `$P{}`/`$T{}` 绑定，
/// 动态 `barcode`/`qrcode` 正常完成替换。
#[test]
fn should_dispatch_static_components_in_all_languages() {
    let code_model = |classify: &str, code_text: &str, top: i32| -> PrintModel {
        let code_format = if classify.contains("Qrcode") {
            "QR_CODE"
        } else {
            "CODE_128"
        };
        PrintModel {
            classify: Some(classify.to_owned()),
            code_text: Some(code_text.to_owned()),
            left: 10,
            top,
            width: 20,
            height: 10,
            code_format: Some(code_format.to_owned()),
            ..PrintModel::default()
        }
    };
    let panel = PrintPanel {
        model_list: Some(vec![
            code_model("barcode", "$P{code}", 10),
            code_model("staticBarcode", "$P{code}/$T{col}", 20),
            code_model("qrcode", "$P{qr}", 30),
            code_model("staticQrcode", "$P{qr}/$T{col}", 40),
        ]),
        ..PrintPanel::default()
    };
    let mut row = PrintData::new();
    row.insert("code".to_owned(), Value::String("DYN-CODE".to_owned()));
    row.insert("qr".to_owned(), Value::String("DYN-QR".to_owned()));
    let rows = [row];
    let ctx = PdfPrintContext::create_default();
    let env = case_env(&Value::Null);

    for kind in [
        InstructionKind::Zpl,
        InstructionKind::Tspl,
        InstructionKind::Epl,
        InstructionKind::EscPos,
    ] {
        let output = generate_by_kind(kind, &panel, &rows, &ctx, &env)
            .unwrap_or_else(|| panic!("{kind:?} 生成器应已接入分派"));
        assert!(
            output.contains("DYN-CODE"),
            "{kind:?} 动态 barcode 应替换 $P{{code}}：\n{output}"
        );
        assert!(
            output.contains("DYN-QR"),
            "{kind:?} 动态 qrcode 应替换 $P{{qr}}：\n{output}"
        );
        let static_barcode_lines: Vec<&str> = output
            .lines()
            .filter(|line| line.contains("$P{code}/$T{col}"))
            .collect();
        assert_eq!(
            static_barcode_lines.len(),
            1,
            "{kind:?} staticBarcode 应原样保留占位符：\n{output}"
        );
        assert!(
            !static_barcode_lines[0].contains("DYN-CODE"),
            "{kind:?} staticBarcode 不应绑定数据：\n{output}"
        );
        let static_qrcode_lines: Vec<&str> = output
            .lines()
            .filter(|line| line.contains("$P{qr}/$T{col}"))
            .collect();
        assert_eq!(
            static_qrcode_lines.len(),
            1,
            "{kind:?} staticQrcode 应原样保留占位符：\n{output}"
        );
        assert!(
            !static_qrcode_lines[0].contains("DYN-QR"),
            "{kind:?} staticQrcode 不应绑定数据：\n{output}"
        );
    }
}

mod zpl {
    use chrono::NaiveDate;
    use ol_core::print::context::InstructionEnv;
    use ol_core::print::context::PdfPrintContext;
    use ol_core::print::data::PrintData;
    use ol_core::print::instruction::InstructionKind;
    use ol_core::print::instruction::generate_by_kind;
    use ol_core::print::instruction::zpl::generate_zpl;
    use ol_core::print::model::PrintModel;
    use ol_core::print::model::PrintPanel;
    use serde_json::Value;

    /// 固定指令环境：2026-01-02 03:04:05（东八区）与空系统参数。
    fn instruction_env() -> InstructionEnv {
        InstructionEnv {
            now: NaiveDate::from_ymd_opt(2026, 1, 2)
                .and_then(|date| date.and_hms_opt(3, 4, 5))
                .expect("测试时间字面量应合法"),
            tz_offset_seconds: 8 * 3600,
            sys_params: Default::default(),
        }
    }

    /// ZPL 指令 Golden：覆盖文本、条码、二维码、图形、图片、表格分页、数据绑定与上下文。
    #[test]
    fn should_match_zpl_instruction_goldens_byte_for_byte() {
        super::assert_instruction_goldens(
            "zpl",
            generate_zpl,
            &[
                "barcode_code128",
                "barcode_formats",
                "ctx_landscape_variants",
                "dates_and_sysparams",
                "escpos_rich",
                "image_png",
                "image_skip",
                "multi_datas_pages",
                "qrcode_levels",
                "shapes_lines",
                "table_basic",
                "table_head_fix_hidden",
                "table_need_print_skip",
                "table_paging",
                "text_align_multiline",
                "text_basic",
                "var_text_bind",
            ],
        );
    }

    /// 构造指定类型、位置的条码/二维码组件模型。
    ///
    /// 形参 `classify`：组件类型；
    /// 形参 `code_text`：编码内容；
    /// 形参 `top`：顶部偏移（mm）。
    fn code_model(classify: &str, code_text: &str, top: i32) -> PrintModel {
        let code_format = if classify.contains("Qrcode") {
            "QR_CODE"
        } else {
            "CODE_128"
        };
        PrintModel {
            classify: Some(classify.to_owned()),
            code_text: Some(code_text.to_owned()),
            left: 10,
            top,
            width: 20,
            height: 10,
            code_format: Some(code_format.to_owned()),
            ..PrintModel::default()
        }
    }

    /// 静态组件（staticBarcode/staticQrcode）不参与 `$P{}`/`$T{}` 绑定，动态组件正常替换。
    #[test]
    fn should_dispatch_static_barcode_and_qrcode_without_placeholder_binding() {
        let panel = PrintPanel {
            model_list: Some(vec![
                code_model("barcode", "$P{code}", 10),
                code_model("staticBarcode", "$P{code}/$T{col}", 20),
                code_model("qrcode", "$P{qr}", 30),
                code_model("staticQrcode", "$P{qr}/$T{col}", 40),
            ]),
            ..PrintPanel::default()
        };
        let mut row = PrintData::new();
        row.insert("code".to_owned(), Value::String("DYN-CODE".to_owned()));
        row.insert("qr".to_owned(), Value::String("DYN-QR".to_owned()));
        let output = generate_by_kind(
            InstructionKind::Zpl,
            &panel,
            &[row],
            &PdfPrintContext::create_default(),
            &instruction_env(),
        )
        .expect("ZPL 生成器应已接入分派");

        assert!(
            output.contains("^BCN,80^FDDYN-CODE^FS"),
            "动态 barcode 应替换 $P{{code}}：\n{output}"
        );
        assert!(
            output.contains("^BCN,80^FD$P{code}/$T{col}^FS"),
            "staticBarcode 应原样保留 $P{{}}/$T{{}}：\n{output}"
        );
        assert!(
            output.contains("^FDQA,Q,DYN-QR^FS"),
            "动态 qrcode 应替换 $P{{qr}}：\n{output}"
        );
        assert!(
            output.contains("^FDQA,Q,$P{qr}/$T{col}^FS"),
            "staticQrcode 应原样保留 $P{{}}/$T{{}}：\n{output}"
        );
    }
}

mod tspl {
    use ol_core::print::instruction::tspl::generate_tspl;

    /// TSPL 指令 Golden：覆盖 SIZE/PRINT、文本、条码、二维码、图形、图片、表格分页与上下文。
    #[test]
    fn should_match_tspl_instruction_goldens_byte_for_byte() {
        super::assert_instruction_goldens(
            "tspl",
            generate_tspl,
            &[
                "barcode_code128",
                "barcode_formats",
                "ctx_landscape_variants",
                "dates_and_sysparams",
                "escpos_rich",
                "image_png",
                "image_skip",
                "multi_datas_pages",
                "qrcode_levels",
                "shapes_lines",
                "table_basic",
                "table_head_fix_hidden",
                "table_need_print_skip",
                "table_paging",
                "text_align_multiline",
                "text_basic",
                "var_text_bind",
            ],
        );
    }
}

mod epl {
    use ol_core::print::context::PdfPrintContext;
    use ol_core::print::instruction::InstructionKind;
    use ol_core::print::instruction::epl::generate_epl;
    use ol_core::print::instruction::generate_by_kind;
    use ol_core::print::model::PrintPanel;

    /// EPL 指令 Golden：覆盖 SIZE/PRINT、文本、条码、二维码、图形、图片、表格分页与上下文。
    #[test]
    fn should_match_epl_instruction_goldens_byte_for_byte() {
        super::assert_instruction_goldens(
            "epl",
            generate_epl,
            &[
                "barcode_code128",
                "barcode_formats",
                "ctx_landscape_variants",
                "dates_and_sysparams",
                "escpos_rich",
                "image_png",
                "image_skip",
                "multi_datas_pages",
                "qrcode_levels",
                "shapes_lines",
                "table_basic",
                "table_head_fix_hidden",
                "table_need_print_skip",
                "table_paging",
                "text_align_multiline",
                "text_basic",
                "var_text_bind",
            ],
        );
    }

    /// `InstructionKind::Epl` 分派应接入 EPL 生成器并输出 SIZE/PRINT 包裹。
    #[test]
    fn should_dispatch_epl_kind_to_generator() {
        let output = generate_by_kind(
            InstructionKind::Epl,
            &PrintPanel::default(),
            &[],
            &PdfPrintContext::create_default(),
            &super::case_env(&serde_json::Value::Null),
        )
        .expect("EPL 生成器应已接入分派");
        assert_eq!(output, "SIZE 0 mm,0 mm\nCLS\nPRINT 1\n");
    }
}

mod escpos {
    use ol_core::print::context::PdfPrintContext;
    use ol_core::print::instruction::InstructionKind;
    use ol_core::print::instruction::escpos::generate_escpos;
    use ol_core::print::instruction::generate_by_kind;
    use ol_core::print::model::PrintPanel;

    /// ESC/POS 指令 Golden：覆盖头尾、文本、条码、二维码、图形、图片、表格分页与上下文。
    #[test]
    fn should_match_escpos_instruction_goldens_byte_for_byte() {
        super::assert_instruction_goldens(
            "escpos",
            generate_escpos,
            &[
                "barcode_code128",
                "barcode_formats",
                "ctx_landscape_variants",
                "dates_and_sysparams",
                "escpos_rich",
                "image_png",
                "image_skip",
                "multi_datas_pages",
                "qrcode_levels",
                "shapes_lines",
                "table_basic",
                "table_head_fix_hidden",
                "table_need_print_skip",
                "table_paging",
                "text_align_multiline",
                "text_basic",
                "var_text_bind",
            ],
        );
    }

    /// `InstructionKind::EscPos` 分派应接入 ESC/POS 生成器并输出可读标记包裹。
    #[test]
    fn should_dispatch_escpos_kind_to_generator() {
        let output = generate_by_kind(
            InstructionKind::EscPos,
            &PrintPanel::default(),
            &[],
            &PdfPrintContext::create_default(),
            &super::case_env(&serde_json::Value::Null),
        )
        .expect("ESC/POS 生成器应已接入分派");
        assert_eq!(output, "ESC @\nESC d 1\n");
    }
}
