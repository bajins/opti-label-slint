//! Excel 工作簿读取、单元格文本格式化与模板写出的公共基础。
//!
//! 核心逻辑：统一用 calamine 读取首个 Sheet、按确定性口径把单元格转为清洗后的文本、
//! 按列名建立表头映射，并用 rust_xlsxwriter 生成仅含表头的导入模板。
//! 设计意图：供应商与供应商物料两个导入器共用同一套文本口径与表头匹配规则，
//! 保证列序无关、重复列名取首列、数值不出现科学计数法，以及文件级失败文案一致。

use std::collections::HashMap;
use std::io::Cursor;

use calamine::{Data, HeaderRow, Range, Reader, open_workbook_auto_from_rs};
use rust_xlsxwriter::{Workbook, XlsxError};

use crate::error::{AppError, BusinessCode};
use crate::javacompat::str::strip_blank_chars;

/// 文件级解析失败时返回的用户可见文案。
pub(crate) const PARSE_FAILED_MESSAGE: &str =
    "读取或解析导入文件失败,请检查文件是否可读及格式是否正确";

/// 构造文件级解析失败的业务错误。
fn parse_failed() -> AppError {
    AppError::business(BusinessCode::BadRequest, PARSE_FAILED_MESSAGE)
}

/// 将单元格数据按确定性口径转为两端清洗后的文本。
///
/// 形参 `cell`：calamine 读取到的单元格数据。
pub(crate) fn cell_text(cell: &Data) -> String {
    let raw = match cell {
        Data::String(value) => value.clone(),
        Data::Int(value) => value.to_string(),
        Data::Float(value) => format_number(*value),
        Data::DateTime(value) => format_number(value.as_f64()),
        Data::DateTimeIso(value) | Data::DurationIso(value) => value.clone(),
        Data::Bool(value) => if *value { "TRUE" } else { "FALSE" }.to_owned(),
        Data::Error(_) | Data::Empty => String::new(),
    };
    strip_blank_chars(&raw).to_owned()
}

/// 浮点数转十进制文本：整数值且在 i64 范围内时转整数字符串，否则用 Rust Display（无科学计数法）。
///
/// 形参 `value`：待格式化的浮点值（含 Excel 日期序列号）。
fn format_number(value: f64) -> String {
    // 2^63 是超出 i64 上界的首个可表示 f64，用开区间避免 `as i64` 饱和到 i64::MAX
    if value.fract() == 0.0 && value >= i64::MIN as f64 && value < 9_223_372_036_854_775_808.0 {
        (value as i64).to_string()
    } else {
        format!("{value}")
    }
}

/// 打开工作簿并读取首个 Sheet 的单元格区域。
///
/// 形参 `bytes`：xls/xlsx 文件内容。
pub(crate) fn read_first_sheet(bytes: &[u8]) -> Result<Range<Data>, AppError> {
    let mut workbook =
        open_workbook_auto_from_rs(Cursor::new(bytes)).map_err(|_| parse_failed())?;
    // 显式以第 0 行为表头行，避免 calamine 默认跳过前导空行导致表头错位与行号偏移
    workbook.with_header_row(HeaderRow::Row(0));
    // 无 Sheet 或读取失败统一按文件级解析失败处理
    workbook
        .worksheet_range_at(0)
        .ok_or_else(parse_failed)?
        .map_err(|_| parse_failed())
}

/// 扫描首行表头建立“列名 -> 列下标”映射，重复列名保留首次出现的列。
///
/// 形参 `range`：首个 Sheet 的单元格区域。
pub(crate) fn header_index(range: &Range<Data>) -> HashMap<String, usize> {
    let mut index = HashMap::new();
    if let Some(header) = range.rows().next() {
        for (col, cell) in header.iter().enumerate() {
            index.entry(cell_text(cell)).or_insert(col);
        }
    }
    index
}

/// 查找必需表头列下标；缺失时向 `errors` 追加“表头缺少列”明细并返回 `None`。
///
/// 形参 `header`：表头映射；
/// 形参 `name`：必需列名；
/// 形参 `errors`：错误明细收集器。
pub(crate) fn required_column(
    header: &HashMap<String, usize>,
    name: &str,
    errors: &mut Vec<String>,
) -> Option<usize> {
    match header.get(name).copied() {
        Some(col) => Some(col),
        None => {
            errors.push(format!("表头缺少列: {name}"));
            None
        }
    }
}

/// 计算模板列宽：对表头各码点，`> 0x7F` 计 2、否则计 1，求和后加 4 字符余量。
///
/// 形参 `header`：表头文案。
pub fn template_column_width(header: &str) -> f64 {
    let display_width: usize = header
        .chars()
        .map(|c| if c as u32 > 0x7F { 2 } else { 1 })
        .sum();
    (display_width + 4) as f64
}

/// 写出仅含表头行的 xlsx 模板，并按表头显示宽度设置列宽。
///
/// 形参 `sheet_name`：模板 Sheet 名；
/// 形参 `headers`：表头列名（按列序）；
/// 形参 `failure_message`：写出失败时的内部错误前缀。
pub(crate) fn write_template(
    sheet_name: &str,
    headers: &[&str],
    failure_message: &str,
) -> Result<Vec<u8>, AppError> {
    let internal_error =
        |error: XlsxError| AppError::internal(format!("{failure_message}：{error}"));
    let mut workbook = Workbook::new();
    let sheet = workbook.add_worksheet();
    sheet.set_name(sheet_name).map_err(internal_error)?;
    for (col, header) in headers.iter().enumerate() {
        // 模板列数固定且很小，越界只可能来自调用方传入异常表头列表
        let col = u16::try_from(col).map_err(|_| AppError::internal(failure_message))?;
        sheet
            .write_string(0, col, *header)
            .map_err(internal_error)?;
        sheet
            .set_column_width(col, template_column_width(header))
            .map_err(internal_error)?;
    }
    workbook.save_to_buffer().map_err(internal_error)
}

#[cfg(test)]
mod tests {
    use calamine::{CellErrorType, Data, ExcelDateTime, ExcelDateTimeType};

    use super::cell_text;

    #[test]
    fn should_format_cells_deterministically() {
        assert_eq!(cell_text(&Data::Float(1234567890123.0)), "1234567890123");
        assert_eq!(cell_text(&Data::Float(1001.0)), "1001");
        assert_eq!(cell_text(&Data::Float(1.5)), "1.5");
        assert_eq!(cell_text(&Data::Int(42)), "42");
        assert_eq!(cell_text(&Data::Bool(true)), "TRUE");
        assert_eq!(cell_text(&Data::Bool(false)), "FALSE");
        assert_eq!(cell_text(&Data::String(" s ".into())), "s");
        assert_eq!(
            cell_text(&Data::DateTime(ExcelDateTime::new(
                45000.0,
                ExcelDateTimeType::DateTime,
                false,
            ))),
            "45000"
        );
        assert_eq!(
            cell_text(&Data::DateTimeIso("2024-01-02T03:04:05".into())),
            "2024-01-02T03:04:05"
        );
        assert_eq!(cell_text(&Data::DurationIso("PT1H".into())), "PT1H");
        assert_eq!(cell_text(&Data::Error(CellErrorType::Div0)), "");
        assert_eq!(cell_text(&Data::Empty), "");
    }

    #[test]
    fn should_strip_outer_blank_chars_only() {
        assert_eq!(
            cell_text(&Data::String("\u{3000} S01 \u{00A0}".into())),
            "S01"
        );
        assert_eq!(
            cell_text(&Data::String(" M\u{3000}01 ".into())),
            "M\u{3000}01"
        );
    }
}
