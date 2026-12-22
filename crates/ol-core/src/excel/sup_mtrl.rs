//! 供应商物料 Excel 导入解析与模板导出。
//!
//! 核心逻辑：读取首 Sheet，首行按列名匹配必需列（供应商编码/供应商物料编码/物料编码）与可选列（备注），
//! 数据行三字段任一为空即记录行级错误；表头与行级问题收集到结果中，不因业务校验失败抛异常。
//! 设计意图：与源 Java 导入器保持列序无关、重复表头取首列、缺列短路与全空行跳过等口径一致，
//! 数值编码按十进制输出，避免长数字出现科学计数法。

use crate::error::AppError;
use crate::javacompat::str::java_is_blank;

use super::cell::{cell_text, header_index, read_first_sheet, required_column, write_template};

/// 供应商物料模板 Sheet 名。
pub const SUP_MTRL_SHEET_NAME: &str = "供应商物料";
/// 表头列名：供应商编码。
pub const SUP_MTRL_HEADER_SUP_CODE: &str = "供应商编码";
/// 表头列名：供应商物料编码。
pub const SUP_MTRL_HEADER_SUP_MTRL_CODE: &str = "供应商物料编码";
/// 表头列名：物料编码。
pub const SUP_MTRL_HEADER_MTRL_CODE: &str = "物料编码";
/// 表头列名：备注（可选列）。
pub const SUP_MTRL_HEADER_REMARK: &str = "备注";

/// 模板表头列序。
const SUP_MTRL_HEADERS: [&str; 4] = [
    SUP_MTRL_HEADER_SUP_CODE,
    SUP_MTRL_HEADER_SUP_MTRL_CODE,
    SUP_MTRL_HEADER_MTRL_CODE,
    SUP_MTRL_HEADER_REMARK,
];
/// 生成模板失败时的内部错误前缀。
const TEMPLATE_FAILURE_MESSAGE: &str = "生成供应商物料导入模板失败";

/// 供应商物料导入解析后的数据行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupMtrlImportRow {
    /// Excel 实际行号（1-based，含表头行）。
    pub row_num: usize,
    /// 供应商编码（清洗后非空）。
    pub sup_code: String,
    /// 供应商物料编码（清洗后非空）。
    pub sup_mtrl_code: String,
    /// 物料编码（清洗后非空）。
    pub mtrl_code: String,
    /// 备注（可选列缺失或留空时为空串）。
    pub remark: String,
}

/// 供应商物料导入解析结果：成功数据行与表头/行级错误明细。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupMtrlParseResult {
    /// 校验通过的数据行。
    pub rows: Vec<SupMtrlImportRow>,
    /// 表头与数据行的错误明细。
    pub errors: Vec<String>,
}

/// 解析供应商物料 Excel（自动识别 xls/xlsx）。
///
/// 形参 `bytes`：xls/xlsx 文件内容。
/// 失败语义：文件无法读取/解析时返回 `BadRequest` 业务错误；表头或行级问题写入 `errors`。
pub fn parse_sup_mtrl_workbook(bytes: &[u8]) -> Result<SupMtrlParseResult, AppError> {
    let range = read_first_sheet(bytes)?;
    let header = header_index(&range);
    let mut errors = Vec::new();
    let sup_col = required_column(&header, SUP_MTRL_HEADER_SUP_CODE, &mut errors);
    let sup_mtrl_col = required_column(&header, SUP_MTRL_HEADER_SUP_MTRL_CODE, &mut errors);
    let mtrl_col = required_column(&header, SUP_MTRL_HEADER_MTRL_CODE, &mut errors);
    let remark_col = header.get(SUP_MTRL_HEADER_REMARK).copied();
    let (Some(sup_col), Some(sup_mtrl_col), Some(mtrl_col)) = (sup_col, sup_mtrl_col, mtrl_col)
    else {
        // 缺必需列时无法定位数据列，短路返回已有表头错误
        return Ok(SupMtrlParseResult {
            rows: Vec::new(),
            errors,
        });
    };
    let mut rows = Vec::new();
    // 首行是表头，数据从 0-based 下标 1 起；row_num 与 Excel 1-based 行号一致
    for (index, row) in range.rows().enumerate().skip(1) {
        let cell = |col: usize| row.get(col).map_or_else(String::new, cell_text);
        let sup_code = cell(sup_col);
        let sup_mtrl_code = cell(sup_mtrl_col);
        let mtrl_code = cell(mtrl_col);
        // 备注列缺失时按空串参与全空判断
        let remark = remark_col.map_or_else(String::new, cell);
        if [&sup_code, &sup_mtrl_code, &mtrl_code, &remark]
            .iter()
            .all(|value| java_is_blank(value))
        {
            continue;
        }
        let row_num = index + 1;
        let sup_blank = java_is_blank(&sup_code);
        let sup_mtrl_blank = java_is_blank(&sup_mtrl_code);
        let mtrl_blank = java_is_blank(&mtrl_code);
        if sup_blank {
            errors.push(format!("第{row_num}行: 供应商编码不能为空"));
        }
        if sup_mtrl_blank {
            errors.push(format!("第{row_num}行: 供应商物料编码不能为空"));
        }
        if mtrl_blank {
            errors.push(format!("第{row_num}行: 物料编码不能为空"));
        }
        if sup_blank || sup_mtrl_blank || mtrl_blank {
            continue;
        }
        rows.push(SupMtrlImportRow {
            row_num,
            sup_code,
            sup_mtrl_code,
            mtrl_code,
            remark,
        });
    }
    Ok(SupMtrlParseResult { rows, errors })
}

/// 生成供应商物料导入模板（仅含表头行的 xlsx）。
pub fn write_sup_mtrl_template() -> Result<Vec<u8>, AppError> {
    write_template(
        SUP_MTRL_SHEET_NAME,
        &SUP_MTRL_HEADERS,
        TEMPLATE_FAILURE_MESSAGE,
    )
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use calamine::{Reader, open_workbook_auto_from_rs};
    use rust_xlsxwriter::Workbook;

    use super::{SupMtrlImportRow, parse_sup_mtrl_workbook, write_sup_mtrl_template};
    use crate::excel::cell::cell_text;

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
    fn should_match_sup_mtrl_headers_by_name_when_reordered() {
        let bytes = build_workbook(
            "供应商物料",
            &[
                &["物料编码", "供应商物料编码", "备注", "供应商编码"],
                &["MTRL-001", "1001", "备注M", "SUP-001"],
            ],
        );
        let result = parse_sup_mtrl_workbook(&bytes).unwrap();
        assert!(result.errors.is_empty());
        assert_eq!(
            result.rows,
            vec![SupMtrlImportRow {
                row_num: 2,
                sup_code: "SUP-001".into(),
                sup_mtrl_code: "1001".into(),
                mtrl_code: "MTRL-001".into(),
                remark: "备注M".into(),
            }]
        );
    }

    #[test]
    fn should_report_missing_sup_mtrl_headers_and_short_circuit() {
        let bytes = build_workbook(
            "供应商物料",
            &[
                &["供应商编码", "物料编码", "备注"],
                &["SUP-001", "MTRL-001", "备注M"],
            ],
        );
        let result = parse_sup_mtrl_workbook(&bytes).unwrap();
        assert_eq!(result.errors, vec!["表头缺少列: 供应商物料编码"]);
        assert!(result.rows.is_empty());
    }

    #[test]
    fn should_report_sup_mtrl_row_errors_with_row_numbers() {
        let bytes = build_workbook(
            "供应商物料",
            &[
                &["供应商编码", "供应商物料编码", "物料编码", "备注"],
                &["", "1001", "MTRL-001", ""],
                &["SUP-001", "", "MTRL-001", ""],
                &["SUP-001", "1002", "", ""],
                &["", "", "", "仅备注"],
                &["SUP-002", "1003", "MTRL-002", "正常行"],
            ],
        );
        let result = parse_sup_mtrl_workbook(&bytes).unwrap();
        assert_eq!(
            result.errors,
            vec![
                "第2行: 供应商编码不能为空",
                "第3行: 供应商物料编码不能为空",
                "第4行: 物料编码不能为空",
                "第5行: 供应商编码不能为空",
                "第5行: 供应商物料编码不能为空",
                "第5行: 物料编码不能为空",
            ]
        );
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].row_num, 6);
        assert_eq!(result.rows[0].mtrl_code, "MTRL-002");
    }

    #[test]
    fn should_parse_sup_mtrl_numeric_cells_without_scientific_notation() {
        let mut workbook = Workbook::new();
        let sheet = workbook.add_worksheet();
        sheet.set_name("供应商物料").unwrap();
        for (col, header) in ["供应商编码", "供应商物料编码", "物料编码", "备注"]
            .iter()
            .enumerate()
        {
            sheet.write_string(0, col as u16, *header).unwrap();
        }
        sheet.write_number(1, 0, 1234567890123.0).unwrap();
        sheet.write_number(1, 1, 1001.0).unwrap();
        sheet.write_string(1, 2, "MTRL-001").unwrap();
        sheet.write_string(1, 3, "备注M").unwrap();
        let bytes = workbook.save_to_buffer().unwrap();
        let result = parse_sup_mtrl_workbook(&bytes).unwrap();
        assert!(result.errors.is_empty());
        assert_eq!(
            result.rows,
            vec![SupMtrlImportRow {
                row_num: 2,
                sup_code: "1234567890123".into(),
                sup_mtrl_code: "1001".into(),
                mtrl_code: "MTRL-001".into(),
                remark: "备注M".into(),
            }]
        );
    }

    #[test]
    fn should_parse_sup_mtrl_hssf_fixture() {
        let bytes = include_bytes!("../../tests/fixtures/sup_mtrl_import_hssf.xls");
        let result = parse_sup_mtrl_workbook(bytes).unwrap();
        assert!(result.errors.is_empty());
        assert_eq!(
            result.rows,
            vec![SupMtrlImportRow {
                row_num: 2,
                sup_code: "1234567890123".into(),
                sup_mtrl_code: "1001".into(),
                mtrl_code: "MTRL-001".into(),
                remark: "备注M".into(),
            }]
        );
    }

    #[test]
    fn should_strip_blank_chars_in_sup_mtrl_cells() {
        let bytes = build_workbook(
            "供应商物料",
            &[
                &["供应商编码", "供应商物料编码", "物料编码", "备注"],
                &[
                    "\u{3000} SUP-001 \u{00A0}",
                    " M\u{3000}01 ",
                    "\u{00A0}MTRL-001\u{3000}",
                    " 备注M ",
                ],
            ],
        );
        let result = parse_sup_mtrl_workbook(&bytes).unwrap();
        assert!(result.errors.is_empty());
        assert_eq!(
            result.rows,
            vec![SupMtrlImportRow {
                row_num: 2,
                sup_code: "SUP-001".into(),
                sup_mtrl_code: "M\u{3000}01".into(),
                mtrl_code: "MTRL-001".into(),
                remark: "备注M".into(),
            }]
        );
    }

    #[test]
    fn should_write_sup_mtrl_template_with_sheet_name_and_headers() {
        let bytes = write_sup_mtrl_template().unwrap();
        let (names, rows) = read_sheet(&bytes);
        assert_eq!(names, vec!["供应商物料".to_owned()]);
        assert_eq!(
            rows[0],
            vec!["供应商编码", "供应商物料编码", "物料编码", "备注"]
        );
        let parsed = parse_sup_mtrl_workbook(&bytes).unwrap();
        assert!(parsed.rows.is_empty());
        assert!(parsed.errors.is_empty());
    }
}
