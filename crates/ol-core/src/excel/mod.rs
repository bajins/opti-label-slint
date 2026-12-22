//! Excel 导入解析与导入模板导出。
//!
//! 提供供应商与供应商物料两类导入器：解析首 Sheet 并按列名匹配表头，
//! 收集表头/行级错误返回给调用方；模板导出生成仅含表头行的 xlsx。

mod cell;
pub mod sup;
pub mod sup_mtrl;

pub use cell::template_column_width;
pub use sup::{
    SUP_HEADER_CODE, SUP_HEADER_ENABLED, SUP_HEADER_NAME, SUP_HEADER_REMARK, SUP_SHEET_NAME,
    SupImportRow, SupParseResult, parse_sup_workbook, write_sup_template,
};
pub use sup_mtrl::{
    SUP_MTRL_HEADER_MTRL_CODE, SUP_MTRL_HEADER_REMARK, SUP_MTRL_HEADER_SUP_CODE,
    SUP_MTRL_HEADER_SUP_MTRL_CODE, SUP_MTRL_SHEET_NAME, SupMtrlImportRow, SupMtrlParseResult,
    parse_sup_mtrl_workbook, write_sup_mtrl_template,
};

#[cfg(test)]
mod tests {
    use super::{parse_sup_mtrl_workbook, parse_sup_workbook};
    use crate::error::{AppError, BusinessCode};

    #[test]
    fn should_report_parse_failure_for_invalid_bytes() {
        let expected = AppError::business(
            BusinessCode::BadRequest,
            "读取或解析导入文件失败,请检查文件是否可读及格式是否正确",
        );
        let invalid = b"definitely not an excel workbook";
        assert_eq!(parse_sup_workbook(invalid).unwrap_err(), expected);
        assert_eq!(parse_sup_mtrl_workbook(invalid).unwrap_err(), expected);
    }
}
