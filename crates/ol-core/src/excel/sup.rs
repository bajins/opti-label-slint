//! 供应商 Excel 导入解析与模板导出。
//!
//! 核心逻辑：读取首 Sheet，首行按列名匹配必需列（供应商编码/供应商名称/是否启用）与可选列（备注），
//! 数据行逐行校验必填并以宽松规则解析启用列；表头与行级问题收集到结果中，不因业务校验失败抛异常。
//! 设计意图：与源 Java 导入器保持列序无关、重复表头取首列、缺列短路、全空行跳过与默认启用等口径一致。

use crate::error::AppError;
use crate::javacompat::str::{java_is_blank, to_lower_root};

use super::cell::{cell_text, header_index, read_first_sheet, required_column, write_template};

/// 供应商模板 Sheet 名。
pub const SUP_SHEET_NAME: &str = "供应商";
/// 表头列名：供应商编码。
pub const SUP_HEADER_CODE: &str = "供应商编码";
/// 表头列名：供应商名称。
pub const SUP_HEADER_NAME: &str = "供应商名称";
/// 表头列名：是否启用。
pub const SUP_HEADER_ENABLED: &str = "是否启用";
/// 表头列名：备注（可选列）。
pub const SUP_HEADER_REMARK: &str = "备注";

/// 模板表头列序。
const SUP_HEADERS: [&str; 4] = [
    SUP_HEADER_CODE,
    SUP_HEADER_NAME,
    SUP_HEADER_ENABLED,
    SUP_HEADER_REMARK,
];
/// 启用列中视为禁用的取值（比较前统一按 Locale.ROOT 小写）。
const ENABLED_FALSE_VALUES: [&str; 4] = ["否", "false", "0", "禁用"];
/// 生成模板失败时的内部错误前缀。
const TEMPLATE_FAILURE_MESSAGE: &str = "生成供应商导入模板失败";

/// 供应商导入解析后的数据行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupImportRow {
    /// Excel 实际行号（1-based，含表头行）。
    pub row_num: usize,
    /// 供应商编码（清洗后非空）。
    pub code: String,
    /// 供应商名称（清洗后非空）。
    pub name: String,
    /// 是否启用（宽松解析，空或无法识别时为默认 true）。
    pub enabled: bool,
    /// 备注（可选列缺失或留空时为空串）。
    pub remark: String,
}

/// 供应商导入解析结果：成功数据行与表头/行级错误明细。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupParseResult {
    /// 校验通过的数据行。
    pub rows: Vec<SupImportRow>,
    /// 表头与数据行的错误明细。
    pub errors: Vec<String>,
}

/// 解析供应商 Excel（自动识别 xls/xlsx）。
///
/// 形参 `bytes`：xls/xlsx 文件内容。
/// 失败语义：文件无法读取/解析时返回 `BadRequest` 业务错误；表头或行级问题写入 `errors`。
pub fn parse_sup_workbook(bytes: &[u8]) -> Result<SupParseResult, AppError> {
    let range = read_first_sheet(bytes)?;
    let header = header_index(&range);
    let mut errors = Vec::new();
    let code_col = required_column(&header, SUP_HEADER_CODE, &mut errors);
    let name_col = required_column(&header, SUP_HEADER_NAME, &mut errors);
    let enabled_col = required_column(&header, SUP_HEADER_ENABLED, &mut errors);
    let remark_col = header.get(SUP_HEADER_REMARK).copied();
    let (Some(code_col), Some(name_col), Some(enabled_col)) = (code_col, name_col, enabled_col)
    else {
        // 缺必需列时无法定位数据列，短路返回已有表头错误
        return Ok(SupParseResult {
            rows: Vec::new(),
            errors,
        });
    };
    let mut rows = Vec::new();
    // 首行是表头，数据从 0-based 下标 1 起；row_num 与 Excel 1-based 行号一致
    for (index, row) in range.rows().enumerate().skip(1) {
        let cell = |col: usize| row.get(col).map_or_else(String::new, cell_text);
        let code = cell(code_col);
        let name = cell(name_col);
        let enabled_text = cell(enabled_col);
        // 备注列缺失时按空串参与全空判断
        let remark = remark_col.map_or_else(String::new, cell);
        if [&code, &name, &enabled_text, &remark]
            .iter()
            .all(|value| java_is_blank(value))
        {
            continue;
        }
        let row_num = index + 1;
        let code_blank = java_is_blank(&code);
        let name_blank = java_is_blank(&name);
        if code_blank {
            errors.push(format!("第{row_num}行: 供应商编码不能为空"));
        }
        if name_blank {
            errors.push(format!("第{row_num}行: 供应商名称不能为空"));
        }
        if code_blank || name_blank {
            continue;
        }
        rows.push(SupImportRow {
            row_num,
            code,
            name,
            enabled: parse_enabled(&enabled_text),
            remark,
        });
    }
    Ok(SupParseResult { rows, errors })
}

/// 宽松解析启用列：`否/false/0/禁用`（忽略大小写）为 false，其余（含空与无法识别）为 true。
///
/// 形参 `text`：启用列清洗后的单元格文本。
fn parse_enabled(text: &str) -> bool {
    !ENABLED_FALSE_VALUES.contains(&to_lower_root(text).as_str())
}

/// 生成供应商导入模板（仅含表头行的 xlsx）。
pub fn write_sup_template() -> Result<Vec<u8>, AppError> {
    write_template(SUP_SHEET_NAME, &SUP_HEADERS, TEMPLATE_FAILURE_MESSAGE)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use calamine::{Reader, open_workbook_auto_from_rs};
    use rust_xlsxwriter::Workbook;

    use super::{SupImportRow, parse_sup_workbook, write_sup_template};
    use crate::excel::cell::cell_text;
    use crate::excel::template_column_width;

    fn build_workbook(sheet_name: &str, rows: &[&[&str]]) -> Vec<u8> {
        let mut workbook = Workbook::new();
        let sheet = workbook.add_worksheet();
        sheet.set_name(sheet_name).unwrap();
        for (row, values) in rows.iter().enumerate() {
            for (col, value) in values.iter().enumerate() {
                sheet.write_string(row as u32, col as u16, *value).unwrap();
            }
        }
        workbook.save_to_buffer().unwrap()
    }

    fn read_sheet(bytes: &[u8]) -> (Vec<String>, Vec<Vec<String>>) {
        let mut workbook = open_workbook_auto_from_rs(Cursor::new(bytes)).unwrap();
        let names = workbook.sheet_names();
        let range = workbook.worksheet_range_at(0).unwrap().unwrap();
        let rows = range
            .rows()
            .map(|row| row.iter().map(cell_text).collect())
            .collect();
        (names, rows)
    }

    #[test]
    fn should_match_sup_headers_by_name_when_reordered() {
        let bytes = build_workbook(
            "供应商",
            &[
                &["是否启用", "供应商编码", "供应商名称"],
                &["否", "SUP-001", "供应商A"],
            ],
        );
        let result = parse_sup_workbook(&bytes).unwrap();
        assert!(result.errors.is_empty());
        assert_eq!(
            result.rows,
            vec![SupImportRow {
                row_num: 2,
                code: "SUP-001".into(),
                name: "供应商A".into(),
                enabled: false,
                remark: String::new(),
            }]
        );
    }

    #[test]
    fn should_report_missing_sup_headers_and_short_circuit() {
        let bytes = build_workbook("供应商", &[&["供应商编码", "备注"], &["SUP-001", "备注A"]]);
        let result = parse_sup_workbook(&bytes).unwrap();
        assert_eq!(
            result.errors,
            vec!["表头缺少列: 供应商名称", "表头缺少列: 是否启用"]
        );
        assert!(result.rows.is_empty());
    }

    #[test]
    fn should_keep_first_duplicate_header_column() {
        let bytes = build_workbook(
            "供应商",
            &[
                &["供应商编码", "供应商编码", "供应商名称", "是否启用"],
                &["FIRST", "SECOND", "名称A", "是"],
            ],
        );
        let result = parse_sup_workbook(&bytes).unwrap();
        assert!(result.errors.is_empty());
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].code, "FIRST");
    }

    #[test]
    fn should_treat_row_zero_as_header_even_when_blank() {
        let mut workbook = Workbook::new();
        let sheet = workbook.add_worksheet();
        sheet.set_name("供应商").unwrap();
        // 第 1 行留空，验证仍以首行为表头且不跳过前导空行
        for (col, header) in ["供应商编码", "供应商名称", "是否启用"].iter().enumerate()
        {
            sheet.write_string(1, col as u16, *header).unwrap();
        }
        sheet.write_string(2, 0, "SUP-001").unwrap();
        sheet.write_string(2, 1, "供应商A").unwrap();
        sheet.write_string(2, 2, "是").unwrap();
        let bytes = workbook.save_to_buffer().unwrap();
        let result = parse_sup_workbook(&bytes).unwrap();
        assert!(result.rows.is_empty());
        assert_eq!(
            result.errors,
            vec![
                "表头缺少列: 供应商编码",
                "表头缺少列: 供应商名称",
                "表头缺少列: 是否启用",
            ]
        );
    }

    #[test]
    fn should_skip_blank_sup_rows_and_keep_remark_only_row() {
        let bytes = build_workbook(
            "供应商",
            &[
                &["供应商编码", "供应商名称", "是否启用", "备注"],
                &["SUP-001", "供应商A", "是", "备注A"],
                &["", "", "", ""],
                &["", "", "", "仅备注"],
                &["SUP-002", "供应商B", "否", "备注B"],
            ],
        );
        let result = parse_sup_workbook(&bytes).unwrap();
        assert_eq!(
            result.errors,
            vec!["第4行: 供应商编码不能为空", "第4行: 供应商名称不能为空",]
        );
        let row_nums: Vec<usize> = result.rows.iter().map(|row| row.row_num).collect();
        assert_eq!(row_nums, vec![2, 5]);
    }

    #[test]
    fn should_report_sup_row_errors_with_row_numbers() {
        let bytes = build_workbook(
            "供应商",
            &[
                &["供应商编码", "供应商名称", "是否启用"],
                &["", "名称A", "是"],
                &["SUP-002", "", "是"],
                &["", "", "是"],
                &["SUP-003", "名称C", "是"],
            ],
        );
        let result = parse_sup_workbook(&bytes).unwrap();
        assert_eq!(
            result.errors,
            vec![
                "第2行: 供应商编码不能为空",
                "第3行: 供应商名称不能为空",
                "第4行: 供应商编码不能为空",
                "第4行: 供应商名称不能为空",
            ]
        );
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].row_num, 5);
        assert_eq!(result.rows[0].code, "SUP-003");
    }

    #[test]
    fn should_parse_enabled_column_leniently() {
        let cases = [
            ("是", true),
            ("true", true),
            ("TRUE", true),
            ("1", true),
            ("启用", true),
            ("", true),
            ("无法识别", true),
            ("否", false),
            ("false", false),
            ("FALSE", false),
            ("0", false),
            ("禁用", false),
        ];
        let mut rows: Vec<Vec<String>> = vec![vec![
            "供应商编码".to_owned(),
            "供应商名称".to_owned(),
            "是否启用".to_owned(),
        ]];
        for (index, (text, _)) in cases.iter().enumerate() {
            rows.push(vec![
                format!("SUP-{index}"),
                format!("名称{index}"),
                (*text).to_owned(),
            ]);
        }
        let row_refs: Vec<Vec<&str>> = rows
            .iter()
            .map(|row| row.iter().map(String::as_str).collect())
            .collect();
        let slice_refs: Vec<&[&str]> = row_refs.iter().map(Vec::as_slice).collect();
        let bytes = build_workbook("供应商", &slice_refs);
        let result = parse_sup_workbook(&bytes).unwrap();
        assert!(result.errors.is_empty());
        assert_eq!(result.rows.len(), cases.len());
        for (row, (text, expected)) in result.rows.iter().zip(cases) {
            assert_eq!(row.enabled, expected, "启用列取值 {text:?}");
        }
    }

    #[test]
    fn should_parse_remark_optional_column_and_blank_cell() {
        let without_remark = build_workbook(
            "供应商",
            &[
                &["供应商编码", "供应商名称", "是否启用"],
                &["SUP-001", "名称A", "是"],
            ],
        );
        let result = parse_sup_workbook(&without_remark).unwrap();
        assert!(result.errors.is_empty());
        assert_eq!(result.rows[0].remark, "");

        let with_remark = build_workbook(
            "供应商",
            &[
                &["供应商编码", "供应商名称", "是否启用", "备注"],
                &["SUP-001", "名称A", "是", "\u{3000} 备注A \u{00A0}"],
                &["SUP-002", "名称B", "是", ""],
            ],
        );
        let result = parse_sup_workbook(&with_remark).unwrap();
        assert!(result.errors.is_empty());
        assert_eq!(result.rows[0].remark, "备注A");
        assert_eq!(result.rows[1].remark, "");
    }

    #[test]
    fn should_write_sup_template_with_sheet_name_and_headers() {
        let bytes = write_sup_template().unwrap();
        let (names, rows) = read_sheet(&bytes);
        assert_eq!(names, vec!["供应商".to_owned()]);
        assert_eq!(
            rows[0],
            vec!["供应商编码", "供应商名称", "是否启用", "备注"]
        );
        assert_eq!(template_column_width("供应商编码"), 14.0);
        let parsed = parse_sup_workbook(&bytes).unwrap();
        assert!(parsed.rows.is_empty());
        assert!(parsed.errors.is_empty());
    }

    #[test]
    fn should_parse_sup_hssf_fixture() {
        let bytes = include_bytes!("../../tests/fixtures/sup_import_hssf.xls");
        let result = parse_sup_workbook(bytes).unwrap();
        assert!(result.errors.is_empty());
        assert_eq!(
            result.rows,
            vec![SupImportRow {
                row_num: 2,
                code: "SUP-001".into(),
                name: "供应商A".into(),
                enabled: false,
                remark: "备注A".into(),
            }]
        );
    }
}
