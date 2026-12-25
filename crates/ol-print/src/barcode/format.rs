//! 条码码制名称映射、矩阵码判定与旋转角归一化。
//!
//! 码制名逐字对齐源项目 `BarcodeToImageWriter` 的四库注册表（ZXing / JBarcode /
//! Barcode4J / Barbecue，共 27 种标识）：名称即模板 `codeFormat` 字段原值，大小写与空格
//! 都是协议的一部分，不做 trim 或大小写折叠。未注册名称返回 `None`，由调用方回退
//! [`BarcodeFormat::Code128`]，与源路由表「未注册格式回退 CODE_128」一致。
//! 旋转角仅接受 0/90/180/270（源 `normalizeRotation`），其余值（含负数）一律归零。

/// 条码码制（源项目模板 `codeFormat` 的 27 种取值）。
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
pub enum BarcodeFormat {
    /// QR 二维码（ZXing）。
    QrCode,
    /// CODE 128（ZXing）。
    Code128,
    /// CODE 93（ZXing）。
    Code93,
    /// 交叉二五码 ITF（ZXing）。
    Itf,
    /// PDF417（ZXing）。
    Pdf417,
    /// CODE 39（ZXing）。
    Code39,
    /// Codabar（ZXing）。
    Codabar,
    /// Data Matrix（ZXing）。
    DataMatrix,
    /// Aztec（ZXing）。
    Aztec,
    /// POSTNET（JBarcode）。
    Postnet,
    /// UPC-A（JBarcode）。
    UpcA,
    /// UPC-E（JBarcode）。
    UpcE,
    /// EAN-13（JBarcode）。
    Ean13,
    /// EAN-8（JBarcode）。
    Ean8,
    /// CODE 11（JBarcode）。
    Code11,
    /// MSI/Plessey（JBarcode）。
    MsiPlessey,
    /// Standard 2 of 5（JBarcode）。
    Standard2Of5,
    /// CODE 39 Extended（JBarcode）。
    Code39Extended,
    /// CODE 93 Extended（JBarcode）。
    Code93Extended,
    /// Royal Mail Customer Barcode（Barcode4J）。
    RoyalMailCbc,
    /// USPS Intelligent Mail（Barcode4J）。
    UspsIntelligentMail,
    /// CODE 128A（Barbecue）。
    Code128A,
    /// CODE 128B（Barbecue）。
    Code128B,
    /// CODE 128C（Barbecue）。
    Code128C,
    /// UCC/EAN-128（Barbecue）。
    Ucc128,
    /// GS1-128（Barbecue）。
    Gs1_128,
    /// BOOKLAND（Barbecue，ISBN 书号包装）。
    Bookland,
}

impl BarcodeFormat {
    /// 按源项目码制名映射格式。
    ///
    /// 形参 `name`：模板 `codeFormat` 原值（大小写与空格敏感，不做裁剪）。
    ///
    /// 返回对应格式；未注册名称返回 `None`，调用方回退 CODE_128。
    pub fn from_name(name: &str) -> Option<Self> {
        let format = match name {
            "QR_CODE" => Self::QrCode,
            "CODE_128" => Self::Code128,
            "CODE_93" => Self::Code93,
            "ITF" => Self::Itf,
            "PDF_417" => Self::Pdf417,
            "CODE_39" => Self::Code39,
            "CODABAR" => Self::Codabar,
            "DATA_MATRIX" => Self::DataMatrix,
            "AZTEC" => Self::Aztec,
            "POSTNET" => Self::Postnet,
            "UPC_A" => Self::UpcA,
            "UPC_E" => Self::UpcE,
            "EAN_13" => Self::Ean13,
            "EAN_8" => Self::Ean8,
            "CODE_11" => Self::Code11,
            "MSI/Plessey" => Self::MsiPlessey,
            "Standard 2 of 5" => Self::Standard2Of5,
            "CODE_39 Extended" => Self::Code39Extended,
            "CODE_93 Extended" => Self::Code93Extended,
            "Royal Mail Customer Barcode" => Self::RoyalMailCbc,
            "USPS Intelligent Mail" => Self::UspsIntelligentMail,
            "CODE_128A" => Self::Code128A,
            "CODE_128B" => Self::Code128B,
            "CODE_128C" => Self::Code128C,
            "UCC_128" => Self::Ucc128,
            "GS1_128" => Self::Gs1_128,
            "BOOKLAND" => Self::Bookland,
            _ => return None,
        };
        Some(format)
    }

    /// 判断是否为矩阵码（QR_CODE/DATA_MATRIX/AZTEC/PDF_417）。
    ///
    /// 矩阵码不走一维条码的码文字带与去白边语义。
    pub fn is_matrix(self) -> bool {
        matches!(
            self,
            Self::QrCode | Self::DataMatrix | Self::Aztec | Self::Pdf417
        )
    }
}

/// 归一化旋转角：仅 0/90/180/270，其余（含负数）一律返回 0。
///
/// 形参 `rotate`：模板配置的旋转角度（度）。
pub fn normalize_rotation(rotate: i32) -> i32 {
    if rotate == 90 || rotate == 180 || rotate == 270 {
        rotate
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::{BarcodeFormat, normalize_rotation};

    #[test]
    fn should_map_all_source_format_names() {
        let names = [
            ("QR_CODE", BarcodeFormat::QrCode),
            ("CODE_128", BarcodeFormat::Code128),
            ("CODE_93", BarcodeFormat::Code93),
            ("ITF", BarcodeFormat::Itf),
            ("PDF_417", BarcodeFormat::Pdf417),
            ("CODE_39", BarcodeFormat::Code39),
            ("CODABAR", BarcodeFormat::Codabar),
            ("DATA_MATRIX", BarcodeFormat::DataMatrix),
            ("AZTEC", BarcodeFormat::Aztec),
            ("POSTNET", BarcodeFormat::Postnet),
            ("UPC_A", BarcodeFormat::UpcA),
            ("UPC_E", BarcodeFormat::UpcE),
            ("EAN_13", BarcodeFormat::Ean13),
            ("EAN_8", BarcodeFormat::Ean8),
            ("CODE_11", BarcodeFormat::Code11),
            ("MSI/Plessey", BarcodeFormat::MsiPlessey),
            ("Standard 2 of 5", BarcodeFormat::Standard2Of5),
            ("CODE_39 Extended", BarcodeFormat::Code39Extended),
            ("CODE_93 Extended", BarcodeFormat::Code93Extended),
            ("Royal Mail Customer Barcode", BarcodeFormat::RoyalMailCbc),
            ("USPS Intelligent Mail", BarcodeFormat::UspsIntelligentMail),
            ("CODE_128A", BarcodeFormat::Code128A),
            ("CODE_128B", BarcodeFormat::Code128B),
            ("CODE_128C", BarcodeFormat::Code128C),
            ("UCC_128", BarcodeFormat::Ucc128),
            ("GS1_128", BarcodeFormat::Gs1_128),
            ("BOOKLAND", BarcodeFormat::Bookland),
        ];
        assert_eq!(names.len(), 27, "源项目共注册 27 种码制标识");
        for (name, expected) in names {
            assert_eq!(BarcodeFormat::from_name(name), Some(expected), "{name}");
        }
    }

    #[test]
    fn should_fallback_unknown_format_to_code128() {
        // 名称大小写、空格与别名都不是合法注册项；调用方回退 CODE_128。
        for unknown in ["", "FOO", "code_128", "CODE_128 ", " MSI/Plessey", "EAN13"] {
            assert_eq!(BarcodeFormat::from_name(unknown), None, "{unknown}");
            assert_eq!(
                BarcodeFormat::from_name(unknown).unwrap_or(BarcodeFormat::Code128),
                BarcodeFormat::Code128,
                "{unknown}"
            );
        }
    }

    #[test]
    fn should_judge_matrix_formats() {
        for format in [
            BarcodeFormat::QrCode,
            BarcodeFormat::DataMatrix,
            BarcodeFormat::Aztec,
            BarcodeFormat::Pdf417,
        ] {
            assert!(format.is_matrix(), "{format:?}");
        }
        for format in [
            BarcodeFormat::Code128,
            BarcodeFormat::Code39,
            BarcodeFormat::Itf,
            BarcodeFormat::Codabar,
            BarcodeFormat::Ean13,
            BarcodeFormat::RoyalMailCbc,
            BarcodeFormat::Bookland,
        ] {
            assert!(!format.is_matrix(), "{format:?}");
        }
    }

    #[test]
    fn should_normalize_rotation() {
        assert_eq!(normalize_rotation(0), 0);
        assert_eq!(normalize_rotation(90), 90);
        assert_eq!(normalize_rotation(180), 180);
        assert_eq!(normalize_rotation(270), 270);
        // 其余角度（含负角度与 360 的倍数）一律归零。
        assert_eq!(normalize_rotation(45), 0);
        assert_eq!(normalize_rotation(-90), 0);
        assert_eq!(normalize_rotation(-270), 0);
        assert_eq!(normalize_rotation(360), 0);
        assert_eq!(normalize_rotation(i32::MIN), 0);
        assert_eq!(normalize_rotation(i32::MAX), 0);
    }
}
