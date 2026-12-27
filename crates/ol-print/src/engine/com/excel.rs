//! 多列打印数据源 Excel 写入与首表信息读取。
//!
//! 核心逻辑：对齐源 `BartenderUtils.multiPrintByWorkbook` 的数据源语义——文件存在且可读时
//! 复用首表表名并清空其全部行，否则新建 `Sheet1`；表头写第 0 行、数据行从第 1 行开始；
//! `.xlsx` 由 rust_xlsxwriter 重建；文件名以 `xls` 结尾（区分大小写，对齐源
//! `endsWith("xls")`）时由最小 BIFF8 写入器生成 OLE2 复合文档（cfb）承载的 Workbook 记录流。
//!
//! 与源 POI 的差异：源打开既有工作簿后仅清除首表行，保留其它工作表、样式、公式与列宽；
//! Rust 的两套写入器都无法原地编辑，改为读取首表名后重建整个文件，除首表外的内容丢失
//! （登记 parity）。多列打印数据由 Provider 统一转为文本后写入（对齐源
//! `cell.setCellValue(String)`）；写入器额外保留数字/布尔/空白能力供复用与读回测试。

use std::fs::File;
use std::io::Write as _;
use std::path::Path;

use calamine::{Data, Reader as _, open_workbook_auto};
use cfb::{CompoundFile, Version};
use ol_core::javacompat::floatdec::java_double_to_string;
use rust_xlsxwriter::Workbook;

/// 新建数据源工作表的默认表名。
const DEFAULT_SHEET_NAME: &str = "Sheet1";

/// BIFF8 单条记录负载上限（[MS-XLS] 记录最长 8224 字节）。
const MAX_BIFF8_PAYLOAD: usize = 8224;

/// BIFF8 工作表名最大字符数。
const MAX_BIFF8_SHEET_NAME: usize = 31;

/// BIFF8 最大列数（0..=255）。
const MAX_BIFF8_COLUMNS: usize = 256;

/// BIFF8 最大行数（0..=65535）。
const MAX_BIFF8_ROWS: usize = 65_536;

/// 单元格文本记录固定前缀长度：row(2)+col(2)+xf(2)+cch(2)+flags(1)。
const LABEL_PREFIX_LEN: usize = 9;

/// 多列数据源写入格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExcelFormat {
    /// BIFF8（`.xls`，OLE2 复合文档承载 Workbook 流）。
    Xls,
    /// Office Open XML（`.xlsx`，rust_xlsxwriter）。
    Xlsx,
}

impl ExcelFormat {
    /// 按数据源文件名选择写入格式（对齐源 `endsWith("xls")`，区分大小写）。
    ///
    /// 形参 `file_name`：数据源文件名。
    pub fn for_file_name(file_name: &str) -> Self {
        if file_name.ends_with("xls") {
            Self::Xls
        } else {
            Self::Xlsx
        }
    }
}

/// 多列数据源单元格值。
#[derive(Debug, Clone, PartialEq)]
pub enum CellValue {
    /// 文本单元格。
    Text(String),
    /// 数值单元格（IEEE 754 双精度）。
    Number(f64),
    /// 布尔单元格。
    Bool(bool),
    /// 空白单元格。
    Blank,
}

/// 写入多列数据源文件（重建整个工作簿，保留可读文件的首表表名）。
///
/// 文件存在时先尝试读取首表名（损坏/不可读按源 IOException 回退新建 `Sheet1`），随后
/// 以表头第 0 行、数据行从第 1 行重新生成文件；同一路径的既有内容被覆盖。
///
/// 形参 `path`：目标数据源文件路径；
/// 形参 `format`：写入格式（由数据源文件名决定）；
/// 形参 `headers`：表头（首行键序）；
/// 形参 `rows`：数据行，每行列数与表头一致。
pub fn write_multicolumn(
    path: &Path,
    format: ExcelFormat,
    headers: &[String],
    rows: &[Vec<CellValue>],
) -> Result<(), String> {
    let sheet_name = match path.exists() {
        // 保留首表名只需工作簿元数据；不加载整表单元格区域（源 POI 清空首表行，
        // 不保留旧单元格内容，读取旧数据没有语义价值）。
        true => read_first_sheet_name(path)
            .map(|name| sanitize_sheet_name(&name))
            .unwrap_or_else(|| DEFAULT_SHEET_NAME.to_owned()),
        false => DEFAULT_SHEET_NAME.to_owned(),
    };
    match format {
        ExcelFormat::Xlsx => write_xlsx(path, &sheet_name, headers, rows),
        ExcelFormat::Xls => write_xls(path, &sheet_name, headers, rows),
    }
}

/// 读取既有数据源文件的首表名（轻量 API：只取工作簿元数据，不加载单元格区域）。
///
/// xlsx 读取器仅解析工作簿元数据；xls 读取器打开时解析整份 BIFF 工作簿，但本函数不
/// 复制单元格区域。文件不存在或无法作为工作簿读取时返回 `None`（写入方回退 `Sheet1`）。
///
/// 形参 `path`：数据源文件路径。
pub fn read_first_sheet_name(path: &Path) -> Option<String> {
    if !path.exists() {
        return None;
    }
    let workbook = open_workbook_auto(path).ok()?;
    workbook.sheet_names().first().cloned()
}

/// 读取既有数据源文件的首表名与首行文本（诊断/测试辅助）。
///
/// 写入路径不使用本函数（仅用 [`read_first_sheet_name`] 保留表名，避免加载整张表）；
/// 本函数保留给测试与诊断，会读取首表单元格区域。文件不存在或无法读取时返回 `None`。
///
/// 形参 `path`：数据源文件路径。
pub fn read_first_sheet_headers(path: &Path) -> Option<(String, Vec<String>)> {
    if !path.exists() {
        return None;
    }
    let mut workbook = open_workbook_auto(path).ok()?;
    let name = workbook.sheet_names().first().cloned()?;
    let range = workbook.worksheet_range(&name).ok()?;
    let headers = range
        .rows()
        .next()
        .map(|row| row.iter().map(data_to_text).collect())
        .unwrap_or_default();
    Some((name, headers))
}

/// 把单元格值转为 Java `toString` 风格的文本（首表名读取仅用于表头与诊断）。
///
/// 形参 `data`：calamine 读取的单元格值。
fn data_to_text(data: &Data) -> String {
    match data {
        Data::String(text) => text.clone(),
        Data::Int(value) => value.to_string(),
        Data::Float(value) => java_double_to_string(*value),
        Data::Bool(flag) => flag.to_string(),
        Data::DateTime(value) => java_double_to_string(value.as_f64()),
        Data::DateTimeIso(text) | Data::DurationIso(text) => text.clone(),
        Data::Error(_) | Data::Empty => String::new(),
    }
}

/// 把既有表名归一为合法的工作表名；非法时回退默认表名。
///
/// Excel 工作表名限制：1..=31 个字符，且不含 `[ ] : * ? / \`。
///
/// 形参 `name`：候选表名。
fn sanitize_sheet_name(name: &str) -> String {
    let invalid = name.is_empty()
        || name.chars().count() > MAX_BIFF8_SHEET_NAME
        || name
            .chars()
            .any(|c| matches!(c, '[' | ']' | ':' | '*' | '?' | '/' | '\\'));
    if invalid {
        DEFAULT_SHEET_NAME.to_owned()
    } else {
        name.to_owned()
    }
}

/// 以 rust_xlsxwriter 重建 `.xlsx` 工作簿。
///
/// 形参 `path`：目标文件；
/// 形参 `sheet_name`：首表表名；
/// 形参 `headers`：表头；
/// 形参 `rows`：数据行。
fn write_xlsx(
    path: &Path,
    sheet_name: &str,
    headers: &[String],
    rows: &[Vec<CellValue>],
) -> Result<(), String> {
    let mut workbook = Workbook::new();
    {
        let worksheet = workbook.add_worksheet();
        // 表名非法时保持写入器的默认 `Sheet1`，避免因既有文件的异常表名导致整次写入失败。
        if worksheet.set_name(sheet_name).is_err() {
            // 保留默认表名。
        }
        for (col, header) in headers.iter().enumerate() {
            let col = xlsx_column(col)?;
            worksheet
                .write_string(0, col, header.as_str())
                .map_err(|error| format!("写入 xlsx 单元格失败：{error}"))?;
        }
        for (row_index, row) in rows.iter().enumerate() {
            let row_number =
                u32::try_from(row_index + 1).map_err(|_| "xlsx 数据行数超出上限".to_owned())?;
            for (col_index, value) in row.iter().enumerate() {
                let col_number = xlsx_column(col_index)?;
                match value {
                    CellValue::Text(text) if text.is_empty() => {}
                    CellValue::Text(text) => {
                        worksheet
                            .write_string(row_number, col_number, text.as_str())
                            .map_err(|error| format!("写入 xlsx 文本单元格失败：{error}"))?;
                    }
                    CellValue::Number(number) => {
                        worksheet
                            .write_number(row_number, col_number, *number)
                            .map_err(|error| format!("写入 xlsx 数值单元格失败：{error}"))?;
                    }
                    CellValue::Bool(flag) => {
                        worksheet
                            .write_boolean(row_number, col_number, *flag)
                            .map_err(|error| format!("写入 xlsx 布尔单元格失败：{error}"))?;
                    }
                    CellValue::Blank => {}
                }
            }
        }
    }
    workbook
        .save(path)
        .map_err(|error| format!("保存 xlsx 文件失败：{error}"))
}

/// 把零基列号转换为 xlsx 列号。
///
/// 形参 `col`：零基列下标。
fn xlsx_column(col: usize) -> Result<u16, String> {
    u16::try_from(col).map_err(|_| "xlsx 列数超出上限".to_owned())
}

/// 以最小 BIFF8 写入器重建 `.xls` 工作簿（OLE2 复合文档 + Workbook 记录流）。
///
/// 形参 `path`：目标文件；
/// 形参 `sheet_name`：首表表名；
/// 形参 `headers`：表头；
/// 形参 `rows`：数据行。
fn write_xls(
    path: &Path,
    sheet_name: &str,
    headers: &[String],
    rows: &[Vec<CellValue>],
) -> Result<(), String> {
    let stream = build_biff8_workbook(sheet_name, headers, rows)?;
    let file = File::create(path).map_err(|error| format!("创建 xls 文件失败：{error}"))?;
    // 使用 CFB v3（512 字节扇区）：既有 .xls 与 calamine 读取器均按 v3 处理根目录迷你流。
    let mut compound = CompoundFile::create_with_version(Version::V3, file)
        .map_err(|error| format!("创建 xls 复合文档失败：{error}"))?;
    {
        let mut workbook = compound
            .create_stream("Workbook")
            .map_err(|error| format!("创建 Workbook 流失败：{error}"))?;
        workbook
            .write_all(&stream)
            .map_err(|error| format!("写入 Workbook 流失败：{error}"))?;
    }
    compound
        .flush()
        .map_err(|error| format!("保存 xls 文件失败：{error}"))
}

/// BIFF8 全局子流 BOF 负载（对齐 POI HSSFWorkbook 的版本/构建号字段）。
const BOF_GLOBALS: [u8; 16] = [
    0x00, 0x06, 0x05, 0x00, 0xD3, 0x10, 0xCC, 0x07, 0x41, 0x00, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00,
];

/// BIFF8 工作表子流 BOF 负载。
const BOF_WORKSHEET: [u8; 16] = [
    0x00, 0x06, 0x10, 0x00, 0xBB, 0x0D, 0xCC, 0x07, 0xC1, 0x00, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00,
];

/// FONT 记录负载（Arial 10pt，对齐 POI 默认字体）。
const FONT_PAYLOAD: [u8; 21] = [
    0xC8, 0x00, 0x00, 0x00, 0xFF, 0x7F, 0x90, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05, 0x00,
    0x41, 0x72, 0x69, 0x61, 0x6C,
];

/// 样式 XF 负载（索引 0，Normal 样式）。
const XF_STYLE_PAYLOAD: [u8; 20] = [
    0x00, 0x00, 0x00, 0x00, 0xF5, 0xFF, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0xC0, 0x20,
];

/// 单元格 XF 负载（索引 1，引用 FONT 索引 1）。
const XF_CELL_PAYLOAD: [u8; 20] = [
    0x01, 0x00, 0x00, 0x00, 0xF5, 0xFF, 0x20, 0x00, 0x00, 0xF4, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0xC0, 0x20,
];

/// 构造最小 BIFF8 Workbook 流：全局子流（CodePage/DateMode/Font/XF/BoundSheet）+ 工作表子流。
///
/// 形参 `sheet_name`：首表表名（已归一）；
/// 形参 `headers`：表头文本；
/// 形参 `rows`：数据行。
fn build_biff8_workbook(
    sheet_name: &str,
    headers: &[String],
    rows: &[Vec<CellValue>],
) -> Result<Vec<u8>, String> {
    if headers.len() > MAX_BIFF8_COLUMNS {
        return Err(format!("列数超出 .xls 上限（{} 列）", headers.len()));
    }
    let total_rows = rows.len() + 1;
    if total_rows > MAX_BIFF8_ROWS {
        return Err(format!("行数超出 .xls 上限（{total_rows} 行）"));
    }
    let mut stream = Vec::new();
    push_record(&mut stream, 0x0809, &BOF_GLOBALS);
    // CodePage 1200（UTF-16）与 1900 日期系统，保证压缩字符串按 Unicode 低字节解码。
    push_record(&mut stream, 0x0042, &1200u16.to_le_bytes());
    push_record(&mut stream, 0x0022, &0u16.to_le_bytes());
    // 与 POI 默认输出一致写 4 个 FONT（单元格 XF 引用索引 1）。
    for _ in 0..4 {
        push_record(&mut stream, 0x0031, &FONT_PAYLOAD);
    }
    push_record(&mut stream, 0x00E0, &XF_STYLE_PAYLOAD);
    push_record(&mut stream, 0x00E0, &XF_CELL_PAYLOAD);
    // BoundSheet 的 lbPlyPos 在全局子流构造完成后回填。
    let position_slot = stream.len() + 4;
    let mut boundsheet = vec![0u8; 6];
    let (name_chars, name_flags, name_bytes) = encode_biff8_text(sheet_name);
    boundsheet.push(u8::try_from(name_chars).map_err(|_| "工作表名过长".to_owned())?);
    boundsheet.push(name_flags);
    boundsheet.extend_from_slice(&name_bytes);
    push_record(&mut stream, 0x0085, &boundsheet);
    push_record(&mut stream, 0x000A, &[]);
    let sheet_start = u32::try_from(stream.len()).map_err(|_| "Workbook 流过长".to_owned())?;
    stream[position_slot..position_slot + 4].copy_from_slice(&sheet_start.to_le_bytes());

    push_record(&mut stream, 0x0809, &BOF_WORKSHEET);
    let mut dimensions = Vec::with_capacity(14);
    dimensions.extend_from_slice(&0u32.to_le_bytes());
    dimensions.extend_from_slice(&(total_rows as u32).to_le_bytes());
    dimensions.extend_from_slice(&0u16.to_le_bytes());
    let columns = u16::try_from(headers.len()).map_err(|_| "列数超出 .xls 上限".to_owned())?;
    dimensions.extend_from_slice(&columns.to_le_bytes());
    dimensions.extend_from_slice(&0u16.to_le_bytes());
    push_record(&mut stream, 0x0200, &dimensions);

    for (col, header) in headers.iter().enumerate() {
        push_cell_label(&mut stream, 0, biff8_column(col)?, header)?;
    }
    for (row_index, row) in rows.iter().enumerate() {
        let row_number =
            u16::try_from(row_index + 1).map_err(|_| "行数超出 .xls 上限".to_owned())?;
        for (col_index, value) in row.iter().enumerate() {
            let col_number = biff8_column(col_index)?;
            match value {
                CellValue::Text(text) if text.is_empty() => {
                    push_cell_blank(&mut stream, row_number, col_number);
                }
                CellValue::Text(text) => {
                    push_cell_label(&mut stream, row_number, col_number, text)?
                }
                CellValue::Number(number) => {
                    push_cell_number(&mut stream, row_number, col_number, *number);
                }
                CellValue::Bool(flag) => {
                    push_cell_bool(&mut stream, row_number, col_number, *flag);
                }
                CellValue::Blank => push_cell_blank(&mut stream, row_number, col_number),
            }
        }
    }
    push_record(&mut stream, 0x000A, &[]);
    Ok(stream)
}

/// 把零基列号转换为 BIFF8 列号（0..=255）。
///
/// 形参 `col`：零基列下标。
fn biff8_column(col: usize) -> Result<u16, String> {
    let col_number = u16::try_from(col).map_err(|_| "列数超出 .xls 上限".to_owned())?;
    if usize::from(col_number) >= MAX_BIFF8_COLUMNS {
        return Err(format!("列数超出 .xls 上限（{} 列）", col + 1));
    }
    Ok(col_number)
}

/// 追加一条 BIFF8 记录（类型 + 负载长度 + 负载）。
///
/// 形参 `stream`：Workbook 流；
/// 形参 `record_type`：记录类型；
/// 形参 `payload`：记录负载（≤8224 字节，由调用方保证）。
fn push_record(stream: &mut Vec<u8>, record_type: u16, payload: &[u8]) {
    stream.extend_from_slice(&record_type.to_le_bytes());
    stream.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    stream.extend_from_slice(payload);
}

/// 追加 LABEL 文本单元格记录（BIFF8 行内字符串，不依赖 SST）。
///
/// 形参 `stream`：Workbook 流；
/// 形参 `row`：零基行号；
/// 形参 `col`：零基列号；
/// 形参 `text`：单元格文本。
fn push_cell_label(stream: &mut Vec<u8>, row: u16, col: u16, text: &str) -> Result<(), String> {
    let char_count = text.chars().count();
    if char_count > 32_767 {
        return Err(format!("单元格文本超出 Excel 上限（{char_count} 字符）"));
    }
    let (chars, flags, bytes) = encode_biff8_text(text);
    let payload_len = LABEL_PREFIX_LEN + bytes.len();
    if payload_len > MAX_BIFF8_PAYLOAD {
        return Err(format!(
            "单元格文本超出 .xls 单条记录上限（{chars} 字符），无法写入"
        ));
    }
    let mut payload = Vec::with_capacity(payload_len);
    payload.extend_from_slice(&row.to_le_bytes());
    payload.extend_from_slice(&col.to_le_bytes());
    payload.extend_from_slice(&1u16.to_le_bytes());
    payload.extend_from_slice(&(chars as u16).to_le_bytes());
    payload.push(flags);
    payload.extend_from_slice(&bytes);
    push_record(stream, 0x0204, &payload);
    Ok(())
}

/// 追加 NUMBER 数值单元格记录。
///
/// 形参 `stream`：Workbook 流；
/// 形参 `row`：零基行号；
/// 形参 `col`：零基列号；
/// 形参 `number`：数值。
fn push_cell_number(stream: &mut Vec<u8>, row: u16, col: u16, number: f64) {
    let mut payload = Vec::with_capacity(14);
    payload.extend_from_slice(&row.to_le_bytes());
    payload.extend_from_slice(&col.to_le_bytes());
    payload.extend_from_slice(&1u16.to_le_bytes());
    payload.extend_from_slice(&number.to_le_bytes());
    push_record(stream, 0x0203, &payload);
}

/// 追加 BOOLERR 布尔单元格记录。
///
/// 形参 `stream`：Workbook 流；
/// 形参 `row`：零基行号；
/// 形参 `col`：零基列号；
/// 形参 `flag`：布尔值。
fn push_cell_bool(stream: &mut Vec<u8>, row: u16, col: u16, flag: bool) {
    let mut payload = Vec::with_capacity(8);
    payload.extend_from_slice(&row.to_le_bytes());
    payload.extend_from_slice(&col.to_le_bytes());
    payload.extend_from_slice(&1u16.to_le_bytes());
    payload.push(u8::from(flag));
    payload.push(0);
    push_record(stream, 0x0205, &payload);
}

/// 追加 BLANK 空白单元格记录。
///
/// 形参 `stream`：Workbook 流；
/// 形参 `row`：零基行号；
/// 形参 `col`：零基列号。
fn push_cell_blank(stream: &mut Vec<u8>, row: u16, col: u16) {
    let mut payload = Vec::with_capacity(6);
    payload.extend_from_slice(&row.to_le_bytes());
    payload.extend_from_slice(&col.to_le_bytes());
    payload.extend_from_slice(&1u16.to_le_bytes());
    push_record(stream, 0x0201, &payload);
}

/// 编码 BIFF8 Unicode 字符串：全部码元 ≤ U+00FF 时用压缩 8 位形态，否则 UTF-16LE。
///
/// 返回（字符数，标志位 0=压缩/1=UTF-16，字符字节）。
///
/// 形参 `text`：待编码文本。
fn encode_biff8_text(text: &str) -> (usize, u8, Vec<u8>) {
    if text.chars().all(|c| u32::from(c) <= 0xFF) {
        let char_count = text.chars().count();
        let mut bytes = Vec::with_capacity(char_count);
        bytes.extend(text.chars().map(|c| c as u8));
        (char_count, 0, bytes)
    } else {
        // BIFF8 的 cch 以 UTF-16 码元计数，代理对（如 emoji）占两个码元。
        let mut bytes = Vec::with_capacity(text.len() * 2);
        let mut units = 0usize;
        for unit in text.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
            units += 1;
        }
        (units, 1, bytes)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use calamine::{Data, Reader as _, open_workbook_auto};

    use super::{
        CellValue, ExcelFormat, read_first_sheet_headers, read_first_sheet_name, write_multicolumn,
        write_xls, write_xlsx,
    };
    use crate::fonts::test_support::TempDir;

    /// 读取首表名称与全部单元格（calamine 读回）。
    ///
    /// 形参 `path`：工作簿路径。
    fn read_sheet(path: &Path) -> (String, Vec<Vec<CellValue>>) {
        let mut workbook = open_workbook_auto(path).expect("工作簿应可读回");
        let name = workbook.sheet_names().first().cloned().expect("应有首表");
        let range = workbook.worksheet_range(&name).expect("首表应可读取");
        let rows = range
            .rows()
            .map(|row| {
                row.iter()
                    .map(|data| match data {
                        Data::String(text) => CellValue::Text(text.clone()),
                        Data::Int(value) => CellValue::Number(*value as f64),
                        Data::Float(value) => CellValue::Number(*value),
                        Data::Bool(flag) => CellValue::Bool(*flag),
                        Data::Empty
                        | Data::DateTime(_)
                        | Data::DateTimeIso(_)
                        | Data::DurationIso(_)
                        | Data::Error(_) => CellValue::Blank,
                    })
                    .collect()
            })
            .collect();
        (name, rows)
    }

    #[test]
    fn should_write_and_read_xlsx_text_rows() {
        let dir = TempDir::new("excel-xlsx-text");
        let path = dir.path().join("data.xlsx");
        let headers = vec!["姓名".to_owned(), "年龄".to_owned()];
        let rows = vec![
            vec![
                CellValue::Text("张三".to_owned()),
                CellValue::Text("25".to_owned()),
            ],
            vec![CellValue::Blank, CellValue::Text("30".to_owned())],
        ];
        write_multicolumn(&path, ExcelFormat::Xlsx, &headers, &rows).expect("写入应成功");

        let (name, read_rows) = read_sheet(&path);
        assert_eq!(name, "Sheet1");
        assert_eq!(
            read_rows,
            vec![
                vec![
                    CellValue::Text("姓名".to_owned()),
                    CellValue::Text("年龄".to_owned())
                ],
                rows[0].clone(),
                rows[1].clone(),
            ]
        );
    }

    #[test]
    fn should_write_and_read_biff8_text_rows() {
        let dir = TempDir::new("excel-xls-text");
        let path = dir.path().join("data.xls");
        let headers = vec!["姓名".to_owned(), "createTime".to_owned()];
        let rows = vec![
            vec![
                CellValue::Text("张三".to_owned()),
                CellValue::Text("2026-07-28 15:45:30".to_owned()),
            ],
            vec![CellValue::Text("标签😀".to_owned()), CellValue::Blank],
        ];
        write_multicolumn(&path, ExcelFormat::Xls, &headers, &rows).expect("写入应成功");

        let (name, read_rows) = read_sheet(&path);
        assert_eq!(name, "Sheet1");
        assert_eq!(
            read_rows,
            vec![
                vec![
                    CellValue::Text("姓名".to_owned()),
                    CellValue::Text("createTime".to_owned())
                ],
                rows[0].clone(),
                rows[1].clone(),
            ]
        );
    }

    #[test]
    fn should_write_numeric_boolean_and_blank_cells() {
        let dir = TempDir::new("excel-cells");
        for (file_name, format) in [
            ("cells.xlsx", ExcelFormat::Xlsx),
            ("cells.xls", ExcelFormat::Xls),
        ] {
            let path = dir.path().join(file_name);
            let headers = vec!["n".to_owned(), "b".to_owned(), "e".to_owned()];
            let rows = vec![vec![
                CellValue::Number(1.5),
                CellValue::Bool(true),
                CellValue::Blank,
            ]];
            write_multicolumn(&path, format, &headers, &rows).expect("写入应成功");
            let (_, read_rows) = read_sheet(&path);
            assert_eq!(read_rows[1][0], CellValue::Number(1.5), "{file_name}");
            assert_eq!(read_rows[1][1], CellValue::Bool(true), "{file_name}");
            assert_eq!(read_rows[1][2], CellValue::Blank, "{file_name}");
        }
    }

    #[test]
    fn should_preserve_existing_first_sheet_name_and_replace_rows() {
        let dir = TempDir::new("excel-preserve");
        for (file_name, format) in [
            ("keep.xlsx", ExcelFormat::Xlsx),
            ("keep.xls", ExcelFormat::Xls),
        ] {
            let path = dir.path().join(file_name);
            // 直接以命名首表写出既有文件夹具（源场景为 POI 打开既有工作簿）。
            match format {
                ExcelFormat::Xlsx => write_xlsx(
                    &path,
                    "数据源",
                    &["old".to_owned()],
                    &[vec![CellValue::Text("旧数据".to_owned())]],
                ),
                ExcelFormat::Xls => write_xls(
                    &path,
                    "数据源",
                    &["old".to_owned()],
                    &[vec![CellValue::Text("旧数据".to_owned())]],
                ),
            }
            .expect("夹具写入应成功");
            write_multicolumn(
                &path,
                format,
                &["新".to_owned()],
                &[vec![CellValue::Text("新数据".to_owned())]],
            )
            .expect("重建应成功");

            let (name, rows) = read_sheet(&path);
            assert_eq!(name, "数据源", "{file_name} 应保留首表名");
            assert_eq!(
                rows,
                vec![
                    vec![CellValue::Text("新".to_owned())],
                    vec![CellValue::Text("新数据".to_owned())],
                ],
                "{file_name} 应清空旧行"
            );
            assert_eq!(
                read_first_sheet_headers(&path),
                Some(("数据源".to_owned(), vec!["新".to_owned()])),
                "{file_name} 首行文本应可读"
            );
        }
    }

    #[test]
    fn should_read_first_sheet_name_without_row_data() {
        let dir = TempDir::new("excel-sheet-name");
        let path = dir.path().join("name.xlsx");
        write_xlsx(&path, "数据源", &["h".to_owned()], &[]).expect("夹具写入应成功");
        assert_eq!(read_first_sheet_name(&path).as_deref(), Some("数据源"));
        assert_eq!(
            read_first_sheet_name(&dir.path().join("missing.xlsx")),
            None
        );
        let broken = dir.path().join("broken.xls");
        fs::write(&broken, b"not excel").expect("写入损坏文件应成功");
        assert_eq!(read_first_sheet_name(&broken), None);
    }

    #[test]
    fn should_fallback_to_sheet1_when_existing_file_is_unreadable() {
        let dir = TempDir::new("excel-unreadable");
        for (file_name, format) in [
            ("broken.xlsx", ExcelFormat::Xlsx),
            ("broken.xls", ExcelFormat::Xls),
        ] {
            let path = dir.path().join(file_name);
            fs::write(&path, b"not an excel workbook").expect("写入损坏文件应成功");
            write_multicolumn(
                &path,
                format,
                &["a".to_owned()],
                &[vec![CellValue::Text("1".to_owned())]],
            )
            .expect("损坏文件应回退新建");
            let (name, rows) = read_sheet(&path);
            assert_eq!(name, "Sheet1", "{file_name}");
            assert_eq!(
                rows[1],
                vec![CellValue::Text("1".to_owned())],
                "{file_name}"
            );
        }
    }

    #[test]
    fn should_read_back_one_thousand_rows() {
        let dir = TempDir::new("excel-large");
        let headers = vec!["a".to_owned(), "b".to_owned()];
        let rows: Vec<Vec<CellValue>> = (0..1000)
            .map(|index| {
                vec![
                    CellValue::Text(format!("v{index}")),
                    CellValue::Text(format!("值{index}")),
                ]
            })
            .collect();
        for (file_name, format) in [
            ("large.xlsx", ExcelFormat::Xlsx),
            ("large.xls", ExcelFormat::Xls),
        ] {
            let path = dir.path().join(file_name);
            write_multicolumn(&path, format, &headers, &rows).expect("大行数写入应成功");
            let (_, read_rows) = read_sheet(&path);
            assert_eq!(read_rows.len(), 1001, "{file_name}");
            assert_eq!(read_rows[1000][0], CellValue::Text("v999".to_owned()));
            assert_eq!(read_rows[1000][1], CellValue::Text("值999".to_owned()));
        }
    }

    #[test]
    fn should_reject_biff8_text_exceeding_single_record() {
        let dir = TempDir::new("excel-long-text");
        let path = dir.path().join("long.xls");
        let text = "汉".repeat(5000);
        let error = write_multicolumn(
            &path,
            ExcelFormat::Xls,
            &["h".to_owned()],
            &[vec![CellValue::Text(text)]],
        )
        .expect_err("超长文本应拒绝写入");
        assert!(error.contains("超出"), "错误应说明记录上限: {error}");
    }

    #[test]
    fn should_report_error_for_invalid_output_directory() {
        let dir = TempDir::new("excel-invalid-dir");
        let path = dir.path().join("missing").join("data.xlsx");
        assert!(
            write_multicolumn(
                &path,
                ExcelFormat::Xlsx,
                &["a".to_owned()],
                &[vec![CellValue::Text("1".to_owned())]]
            )
            .is_err()
        );
        let path = dir.path().join("missing").join("data.xls");
        assert!(
            write_multicolumn(
                &path,
                ExcelFormat::Xls,
                &["a".to_owned()],
                &[vec![CellValue::Text("1".to_owned())]]
            )
            .is_err()
        );
    }

    #[test]
    fn should_choose_format_by_case_sensitive_xls_suffix() {
        assert_eq!(ExcelFormat::for_file_name("data.xls"), ExcelFormat::Xls);
        assert_eq!(ExcelFormat::for_file_name("data.xlsx"), ExcelFormat::Xlsx);
        assert_eq!(ExcelFormat::for_file_name("data.XLS"), ExcelFormat::Xlsx);
        assert_eq!(ExcelFormat::for_file_name("xls"), ExcelFormat::Xls);
    }
}
