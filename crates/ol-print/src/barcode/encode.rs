//! 一维/矩阵码编码路由。
//!
//! 路由优先级对齐源项目四库注册表：rxing 覆盖 ZXing 的 9 种矩阵/一维格式与
//! EAN/UPC 族；barcoders 提供 BOOKLAND 的 EAN-13 位串；源库专有码制（Code11、
//! MSI/Plessey、Standard 2 of 5、POSTNET、Royal Mail CBC、USPS Intelligent Mail、
//! UCC/EAN-128/GS1-128、Code39/93 Extended）由 `missing` 自实现，逐位对齐 Java 实测。
//! 未知格式名回退 CODE_128（由渲染入口完成）。
//!
//! 一维码位串以 `Vec<bool>` 表达（true 为黑条）。POSTNET 与四态码的条高无法用单比特
//! 表达，另以 [`LinearPattern`] 返回富结构供渲染层使用；[`encode_linear`] 将其投影为
//! 条形/空白交替的模块串。矩阵码使用 rxing [`BitMatrix`]，QR 固定
//! `CHARACTER_SET=UTF-8`、`MARGIN=1` 与纠错等级（默认 Q）。
//!
//! 所有编码失败以 [`AppError`] 返回，不 panic；空内容与源库一致视为错误。

use ol_core::error::AppError;
use rxing::Writer;
pub use rxing::common::BitMatrix;
use rxing::oned::OneDimensionalCodeWriter;
use tracing::debug;

pub use super::format::BarcodeFormat;
use super::missing;

/// POSTNET 条高（两态）。
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum PostnetBar {
    /// 矮条。
    Short,
    /// 高条（起止符与数字位 1）。
    Full,
}

/// 四态条（Royal Mail CBC / USPS Intelligent Mail）。
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum FourState {
    /// 仅跟踪条（中部短线）。
    Track,
    /// 上延条（含跟踪段向上延伸）。
    Ascender,
    /// 下延条（含跟踪段向下延伸）。
    Descender,
    /// 全高条。
    Full,
}

/// 四态码编码结果与渲染比例。
#[derive(Debug, Clone, PartialEq)]
pub struct FourStateBars {
    /// 65（USPS IM）或 4 态码字数（Royal Mail CBC）个条状态。
    pub states: Vec<FourState>,
    /// 条宽占条距（条宽 + 间隔）的比例。
    pub module_ratio: f32,
    /// 跟踪条高度占全高比例。
    pub track_ratio: f32,
    /// 上/下延段高度占全高比例。
    pub ascender_ratio: f32,
}

/// 一维码编码模式。
#[derive(Debug, Clone, PartialEq)]
pub enum LinearPattern {
    /// 模块串：true 为黑条、false 为空白（含条间空白）。
    Modules(Vec<bool>),
    /// POSTNET 逐条高度（条间由渲染层按 1:1 间隔补齐）。
    Postnet(Vec<PostnetBar>),
    /// 四态码逐条状态。
    FourState(FourStateBars),
}

impl LinearPattern {
    /// 投影为模块串（四态码与 POSTNET 按「条、空白」交替展开）。
    ///
    /// 返回的 `Vec<bool>` 中 true 表示条所在模块，false 表示条间空白；条高信息丢失，
    /// 仅用于统一接口与简单覆盖测试。
    pub fn to_modules(&self) -> Vec<bool> {
        match self {
            Self::Modules(bits) => bits.clone(),
            Self::Postnet(bars) => {
                let mut modules = Vec::with_capacity(bars.len() * 2);
                for _ in bars {
                    modules.push(true);
                    modules.push(false);
                }
                if !modules.is_empty() {
                    modules.pop();
                }
                modules
            }
            Self::FourState(bars) => {
                let mut modules = Vec::with_capacity(bars.states.len() * 2);
                for _ in &bars.states {
                    modules.push(true);
                    modules.push(false);
                }
                if !modules.is_empty() {
                    modules.pop();
                }
                modules
            }
        }
    }
}

/// 将编码错误转成带码制上下文的 [`AppError`]。
///
/// 形参 `format`：码制名；`error`：底层错误。
fn encode_error(format: &str, error: impl std::fmt::Display) -> AppError {
    AppError::internal(format!("{format} 编码失败: {error}"))
}

/// 校验内容非空。
///
/// 形参 `format`：码制名；`text`：待编码文本。
fn require_content(format: &str, text: &str) -> Result<(), AppError> {
    if text.is_empty() {
        Err(AppError::internal(format!("{format} 内容为空")))
    } else {
        Ok(())
    }
}

/// 调用 rxing 一维写入器的 `encode_oned`。
///
/// 形参 `writer`：rxing 具体写入器；`format`：码制名（错误上下文）；`text`：内容。
fn encode_with_writer<W: rxing::oned::OneDimensionalCodeWriter>(
    writer: &W,
    format: &str,
    text: &str,
) -> Result<Vec<bool>, AppError> {
    writer
        .encode_oned(text)
        .map_err(|error| encode_error(format, error))
}

/// 调用 rxing Code128 写入器并强制码集。
///
/// 形参 `code_set`：`A`/`B`/`C`；`format`：码制名；`text`：内容。
fn encode_code128_forced(code_set: &str, format: &str, text: &str) -> Result<Vec<bool>, AppError> {
    let hints = rxing::EncodeHints {
        ForceCodeSet: Some(code_set.to_owned()),
        ..rxing::EncodeHints::default()
    };
    let writer = rxing::oned::Code128Writer;
    writer
        .encode_oned_with_hints(text, &hints)
        .map_err(|error| encode_error(format, error))
}

/// 返回 EAN/UPC 码制的源名称（用于校验位补全）。
///
/// 形参 `format`：码制枚举；非 EAN/UPC 返回 `None`。
fn ean_name(format: BarcodeFormat) -> Option<&'static str> {
    match format {
        BarcodeFormat::Ean8 => Some("EAN_8"),
        BarcodeFormat::Ean13 => Some("EAN_13"),
        BarcodeFormat::UpcA => Some("UPC_A"),
        BarcodeFormat::UpcE => Some("UPC_E"),
        _ => None,
    }
}

/// 编码一维码为模块串。
///
/// 形参 `format`：码制（矩阵码返回错误）；`text`：编码内容（EAN/UPC 自动补全校验位）。
///
/// 返回 true 为黑条的模块串；POSTNET 与四态码按条/空白交替投影。
pub fn encode_linear(format: BarcodeFormat, text: &str) -> Result<Vec<bool>, AppError> {
    Ok(encode_linear_pattern(format, text)?.to_modules())
}

/// 编码一维码为富模式（含 POSTNET/四态条高）。
///
/// 形参 `format`：码制（矩阵码返回错误）；`text`：编码内容。
pub fn encode_linear_pattern(format: BarcodeFormat, text: &str) -> Result<LinearPattern, AppError> {
    require_content("条码", text)?;
    if format.is_matrix() {
        return Err(AppError::internal(format!(
            "{format:?} 是矩阵码，不能按一维码编码"
        )));
    }
    let pattern = match format {
        BarcodeFormat::Code128 => LinearPattern::Modules(encode_with_writer(
            &rxing::oned::Code128Writer,
            "CODE_128",
            text,
        )?),
        BarcodeFormat::Code128A => {
            LinearPattern::Modules(encode_code128_forced("A", "CODE_128A", text)?)
        }
        BarcodeFormat::Code128B => {
            LinearPattern::Modules(encode_code128_forced("B", "CODE_128B", text)?)
        }
        BarcodeFormat::Code128C => {
            // 源 Barbecue Code128C 静默丢弃非数字（可能留下空模块），并对奇数位前补 `0`
            // 组成整对（`12345` → `012345`）。Rust 过滤非数字后按合法 C 模式编码。
            let digits: String = text.chars().filter(char::is_ascii_digit).collect();
            if digits.is_empty() {
                return Err(AppError::internal("CODE_128C 需要至少一位 ASCII 数字"));
            }
            let padded = if digits.chars().count() % 2 == 1 {
                format!("0{digits}")
            } else {
                digits
            };
            LinearPattern::Modules(encode_code128_forced("C", "CODE_128C", &padded)?)
        }
        BarcodeFormat::Code93 => LinearPattern::Modules(encode_with_writer(
            &rxing::oned::Code93Writer,
            "CODE_93",
            text,
        )?),
        BarcodeFormat::Itf => {
            LinearPattern::Modules(encode_with_writer(&rxing::oned::ITFWriter, "ITF", text)?)
        }
        BarcodeFormat::Code39 => LinearPattern::Modules(encode_with_writer(
            &rxing::oned::Code39Writer,
            "CODE_39",
            text,
        )?),
        BarcodeFormat::Codabar => LinearPattern::Modules(encode_with_writer(
            &rxing::oned::CodaBarWriter,
            "CODABAR",
            text,
        )?),
        BarcodeFormat::Ean8 => {
            let completed = super::complete_code_text(text, "EAN_8");
            LinearPattern::Modules(encode_with_writer(
                &rxing::oned::EAN8Writer,
                "EAN_8",
                &completed,
            )?)
        }
        BarcodeFormat::Ean13 => {
            let completed = super::complete_code_text(text, "EAN_13");
            LinearPattern::Modules(encode_with_writer(
                &rxing::oned::EAN13Writer,
                "EAN_13",
                &completed,
            )?)
        }
        BarcodeFormat::UpcA => {
            let completed = super::complete_code_text(text, "UPC_A");
            // UPC-A 等价于前补 0 的 EAN-13（源 ZXing UPCAWriter 同口径）。
            let ean = format!("0{completed}");
            LinearPattern::Modules(encode_with_writer(
                &rxing::oned::EAN13Writer,
                "UPC_A",
                &ean,
            )?)
        }
        BarcodeFormat::UpcE => {
            let completed = super::complete_code_text(text, "UPC_E");
            LinearPattern::Modules(encode_with_writer(
                &rxing::oned::UPCEWriter,
                "UPC_E",
                &completed,
            )?)
        }
        BarcodeFormat::Postnet => LinearPattern::Postnet(missing::postnet(text)?),
        BarcodeFormat::Code11 => LinearPattern::Modules(missing::code11(text)?),
        BarcodeFormat::MsiPlessey => LinearPattern::Modules(missing::msi_plessey(text)?),
        BarcodeFormat::Standard2Of5 => LinearPattern::Modules(missing::standard_2of5(text)?),
        BarcodeFormat::Code39Extended => LinearPattern::Modules(missing::code39_extended(text)?),
        BarcodeFormat::Code93Extended => LinearPattern::Modules(missing::code93_extended(text)?),
        BarcodeFormat::RoyalMailCbc => LinearPattern::FourState(missing::royal_mail(text)?),
        BarcodeFormat::UspsIntelligentMail => {
            LinearPattern::FourState(missing::usps_intelligent_mail(text)?)
        }
        BarcodeFormat::Ucc128 => LinearPattern::Modules(missing::ucc_ean128(false, text)?),
        BarcodeFormat::Gs1_128 => LinearPattern::Modules(missing::ucc_ean128(true, text)?),
        BarcodeFormat::Bookland => LinearPattern::Modules(missing::bookland(text)?),
        BarcodeFormat::QrCode
        | BarcodeFormat::DataMatrix
        | BarcodeFormat::Aztec
        | BarcodeFormat::Pdf417 => {
            return Err(AppError::internal(format!(
                "{format:?} 是矩阵码，不能按一维码编码"
            )));
        }
    };
    if let Some(name) = ean_name(format) {
        // EAN/UPC 的 Rxing 写入器自带校验位校验；补全由 complete_code_text 完成。
        debug!(
            format = name,
            modules = pattern.to_modules().len(),
            "EAN/UPC 编码完成"
        );
    }
    Ok(pattern)
}

/// 根据纠错等级字符串选择 QR 纠错等级（H/L/M，其余含 Q 默认 Q）。
///
/// 形参 `ecc`：模板 `qrErrorLevel` 原值（大小写敏感，与源一致）。
fn qr_error_correction(ecc: Option<&str>) -> &'static str {
    match ecc {
        Some("H") => "H",
        Some("L") => "L",
        Some("M") => "M",
        _ => "Q",
    }
}

/// 将矩阵码制映射为 rxing 格式。
///
/// 形参 `format`：矩阵码枚举。
fn rxing_matrix_format(format: BarcodeFormat) -> Result<rxing::BarcodeFormat, AppError> {
    match format {
        BarcodeFormat::QrCode => Ok(rxing::BarcodeFormat::QR_CODE),
        BarcodeFormat::DataMatrix => Ok(rxing::BarcodeFormat::DATA_MATRIX),
        BarcodeFormat::Aztec => Ok(rxing::BarcodeFormat::AZTEC),
        BarcodeFormat::Pdf417 => Ok(rxing::BarcodeFormat::PDF_417),
        _ => Err(AppError::internal(format!(
            "{format:?} 不是矩阵码，不能按矩阵码编码"
        ))),
    }
}

/// 归一化模板字符集名到 rxing 可识别的名称（对齐 Java ZXing `CharacterSetECI` 别名）。
///
/// 形参 `charset`：模板 `charSet` 或默认值。
///
/// 统一小写；`GBK`/`GB2312`/`EUC_CN` 在 Java ZXing 中共享 `GB18030` 枚举，rxing 未收录
/// 这些别名，故映射为 `gb18030`；`SJIS` 映射为 `shift_jis`，`ISO88591` 映射为 `iso-8859-1`。
fn normalize_charset(charset: &str) -> String {
    let lower = charset.to_lowercase();
    match lower.as_str() {
        "gbk" | "gb2312" | "euc_cn" | "euc-cn" => "gb18030".to_owned(),
        "sjis" | "shift-jis" => "shift_jis".to_owned(),
        "iso88591" => "iso-8859-1".to_owned(),
        _ => lower,
    }
}

/// 编码矩阵码为位矩阵。
///
/// 形参 `format`：矩阵码（QR/DataMatrix/Aztec/PDF417）；
/// 形参 `text`：编码内容；
/// 形参 `ecc`：QR 纠错等级（H/L/M，其余默认 Q）；其他矩阵码忽略；
/// 形参 `char_set`：模板面板字符集（`None` 按源 Graphics 分支使用 `UTF-8`，统一转小写）。
///
/// 所有矩阵码均设置 `CHARACTER_SET` 与 `MARGIN=1`；仅 QR 设置纠错等级。
/// 返回的位矩阵包含编码库默认静区，渲染层再裁剪有效包围盒。
pub fn encode_matrix(
    format: BarcodeFormat,
    text: &str,
    ecc: Option<&str>,
    char_set: Option<&str>,
) -> Result<BitMatrix, AppError> {
    require_content("矩阵码", text)?;
    let rxing_format = rxing_matrix_format(format)?;
    let (width, height) = (0, 0);
    let charset = normalize_charset(char_set.unwrap_or("UTF-8"));
    let hints = rxing::EncodeHints {
        CharacterSet: Some(charset),
        Margin: Some("1".to_owned()),
        ErrorCorrection: if matches!(format, BarcodeFormat::QrCode) {
            Some(qr_error_correction(ecc).to_owned())
        } else {
            None
        },
        ..rxing::EncodeHints::default()
    };
    let writer = rxing::MultiFormatWriter;
    let matrix = writer
        .encode_with_hints(text, &rxing_format, width, height, &hints)
        .map_err(|error| encode_error(&format!("{format:?}"), error))?;
    debug!(
        format = ?format,
        width = matrix.width(),
        height = matrix.height(),
        "矩阵码编码完成"
    );
    Ok(matrix)
}

/// 一维码渲染净静区模块数（源去白边后的净效果）。
///
/// 形参 `format`：码制。
///
/// JBarcode 原始静区 10 模块、按格式去白边 5（EAN_13/UPC_A/UPC_E）或 10 模块，
/// 故仅这三种保留 5 模块；其余库（ZXing 去包围盒、Barcode4J 关闭静区、Barbecue
/// 按 20×realXdim×1/2 去白边）净静区为 0。
pub(crate) fn quiet_modules(format: BarcodeFormat) -> usize {
    match format {
        BarcodeFormat::Ean13 | BarcodeFormat::UpcA | BarcodeFormat::UpcE => 5,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 把位串折叠为 0/1 字符串。
    fn bits_string(bits: &[bool]) -> String {
        bits.iter()
            .map(|bit| if *bit { '1' } else { '0' })
            .collect()
    }

    #[test]
    fn should_encode_code128_code_sets_like_barbecue() {
        // Barbecue 1.5-beta1 实测核心位串（去掉左右 10 模块静区）。
        assert_eq!(
            bits_string(&encode_linear(BarcodeFormat::Code128A, "ABC123").expect("编码")),
            "11010000100101000110001000101100010001000110100111001101100111001011001011100100100001101100011101011"
        );
        assert_eq!(
            bits_string(&encode_linear(BarcodeFormat::Code128B, "Abc123").expect("编码")),
            "11010010000101000110001001000011010000101100100111001101100111001011001011100110111001001100011101011"
        );
        assert_eq!(
            bits_string(&encode_linear(BarcodeFormat::Code128C, "123456").expect("编码")),
            "11010011100101100111001000101100011100010110100011011101100011101011"
        );
    }

    #[test]
    fn should_pad_odd_code128c_like_barbecue() {
        // Barbecue 1.5-beta1 实测核心位串：12345 → 01/23/45 + 校验 81。
        assert_eq!(
            bits_string(&encode_linear(BarcodeFormat::Code128C, "12345").expect("编码")),
            "11010011100110011011001110110111010111011000100101111001100011101011"
        );
        // 非数字被源静默丢弃（`12AB` 只编码 12；源同时会留下非法空模块，Rust 不复制该缺陷）。
        let filtered = encode_linear(BarcodeFormat::Code128C, "12AB").expect("过滤非数字");
        let digits = encode_linear(BarcodeFormat::Code128C, "12").expect("纯数字");
        assert_eq!(filtered, digits);
        assert_eq!(
            bits_string(&digits),
            "1101001110010110011100100110011101100011101011"
        );
        assert!(encode_linear(BarcodeFormat::Code128C, "AB").is_err());
    }

    #[test]
    fn should_encode_code128_valid_control_chars() {
        // Code128A 支持 ASCII 控制字符；源 Barbecue 实测核心位串。
        assert_eq!(
            bits_string(&encode_linear(BarcodeFormat::Code128A, "ABC\u{0001}").expect("编码")),
            "1101000010010100011000100010110001000100011010010110000111010110001100011101011"
        );
    }

    #[test]
    fn should_reject_code128_ab_out_of_set_like_source_invalid_output() {
        // 源 Barbecue 非优化模式不切换码集：A 模式小写只产出「起止 + 单个非法符号」，
        // B 模式控制字符被错映射；这些不是可解码的合法条码，Rust 返回错误（P-108）。
        assert!(encode_linear(BarcodeFormat::Code128A, "abc").is_err());
        assert!(encode_linear(BarcodeFormat::Code128B, "abc\u{0001}").is_err());
    }

    #[test]
    fn should_encode_ean_upc_like_jbarcode() {
        assert_eq!(
            bits_string(&encode_linear(BarcodeFormat::Ean8, "1234567").expect("编码")),
            "1010011001001001101111010100011010101001110101000010001001110010101"
        );
        assert_eq!(
            bits_string(&encode_linear(BarcodeFormat::Ean13, "690123456789").expect("编码")),
            "10100010110100111011001100110110111101010001101010100111010100001000100100100011101001101100101"
        );
        assert_eq!(
            bits_string(&encode_linear(BarcodeFormat::UpcA, "12345678901").expect("编码")),
            "10100110010010011011110101000110110001010111101010100010010010001110100111001011001101101100101"
        );
        assert_eq!(
            bits_string(&encode_linear(BarcodeFormat::UpcE, "1234567").expect("编码")),
            "101001001101111010100011011100100001010010001010101"
        );
    }

    #[test]
    fn should_complete_ean_check_digits_before_encoding() {
        for (format, with_check, without_check) in [
            (BarcodeFormat::Ean8, "12345670", "1234567"),
            (BarcodeFormat::Ean13, "6901234567892", "690123456789"),
            (BarcodeFormat::UpcA, "123456789012", "12345678901"),
            (BarcodeFormat::UpcE, "12345670", "1234567"),
        ] {
            let with = encode_linear(format, with_check).expect("含校验位编码");
            let without = encode_linear(format, without_check).expect("补校验位编码");
            assert_eq!(with, without, "{format:?}");
        }
    }

    #[test]
    fn should_reject_wrong_length_ean() {
        assert!(encode_linear(BarcodeFormat::Ean13, "123456").is_err());
        assert!(encode_linear(BarcodeFormat::Ean8, "12345").is_err());
        assert!(encode_linear(BarcodeFormat::UpcA, "12345").is_err());
        assert!(encode_linear(BarcodeFormat::UpcE, "12345").is_err());
        assert!(encode_linear(BarcodeFormat::Ean13, "69012345678A").is_err());
    }

    #[test]
    fn should_encode_code39_and_code93_families() {
        let code39 = encode_linear(BarcodeFormat::Code39, "HELLO-39").expect("编码");
        assert_eq!(code39.len(), 13 * 8 + 25, "Code39 8 字符长度公式");
        let code93 = encode_linear(BarcodeFormat::Code93, "HELLO93").expect("编码");
        assert_eq!(
            code93.len(),
            (7 + 2 + 2) * 9 + 1,
            "Code93 内容 + 起止 + C/K 校验，每字符 9 模块加终止条"
        );
        assert!(encode_linear(BarcodeFormat::Code39Extended, "Hello").is_ok());
        assert!(encode_linear(BarcodeFormat::Code93Extended, "Hello").is_ok());
    }

    #[test]
    fn should_encode_itf_and_codabar() {
        let itf = encode_linear(BarcodeFormat::Itf, "123456").expect("ITF 编码");
        assert_eq!(itf.len(), 9 + 9 * 6, "ITF 长度 = 起止 9 + 每数字 9 模块");
        assert!(encode_linear(BarcodeFormat::Itf, "12345").is_err());
        assert!(encode_linear(BarcodeFormat::Codabar, "A1234B").is_ok());
    }

    #[test]
    fn should_encode_postnet_and_four_state_patterns() {
        match encode_linear_pattern(BarcodeFormat::Postnet, "12345").expect("POSTNET") {
            LinearPattern::Postnet(bars) => {
                assert_eq!(bars.len(), 2 + (5 + 1) * 5);
                assert_eq!(bars[0], PostnetBar::Full);
                assert_eq!(bars[bars.len() - 1], PostnetBar::Full);
            }
            other => panic!("应为 POSTNET 模式: {other:?}"),
        }
        match encode_linear_pattern(BarcodeFormat::RoyalMailCbc, "HELLO").expect("RM") {
            LinearPattern::FourState(bars) => assert_eq!(bars.states.len(), 26),
            other => panic!("应为四态模式: {other:?}"),
        }
        match encode_linear_pattern(
            BarcodeFormat::UspsIntelligentMail,
            "0123456709498765432101234567891",
        )
        .expect("USPS")
        {
            LinearPattern::FourState(bars) => assert_eq!(bars.states.len(), 65),
            other => panic!("应为四态模式: {other:?}"),
        }
    }

    #[test]
    fn should_reject_matrix_formats_in_linear_encoder() {
        for format in [
            BarcodeFormat::QrCode,
            BarcodeFormat::DataMatrix,
            BarcodeFormat::Aztec,
            BarcodeFormat::Pdf417,
        ] {
            assert!(encode_linear(format, "HELLO").is_err(), "{format:?}");
        }
    }

    #[test]
    fn should_reject_linear_formats_in_matrix_encoder() {
        for format in [
            BarcodeFormat::Code128,
            BarcodeFormat::Ean13,
            BarcodeFormat::Postnet,
        ] {
            assert!(
                encode_matrix(format, "HELLO", None, None).is_err(),
                "{format:?}"
            );
        }
    }

    #[test]
    fn should_encode_qr_with_hints() {
        for (ecc, expected_min) in [("L", 21), ("M", 21), ("Q", 21), ("H", 21), ("", 21)] {
            let matrix = encode_matrix(
                BarcodeFormat::QrCode,
                "HELLO",
                if ecc.is_empty() { None } else { Some(ecc) },
                None,
            )
            .expect("QR 编码");
            // MARGIN=1：位矩阵边长为内容模块数 + 2。
            assert!(
                matrix.width() >= expected_min && matrix.width() == matrix.height(),
                "{ecc}: {}x{}",
                matrix.width(),
                matrix.height()
            );
            assert_eq!(matrix.width() % 2, 1, "QR 含两侧各 1 模块静区后仍为奇数");
        }
        let low = encode_matrix(BarcodeFormat::QrCode, "HELLO", Some("L"), None).expect("L");
        let high = encode_matrix(BarcodeFormat::QrCode, "HELLO", Some("H"), None).expect("H");
        let low_bits: Vec<bool> = (0..low.height())
            .flat_map(|y| (0..low.width()).map(move |x| (x, y)))
            .map(|(x, y)| low.get(x, y))
            .collect();
        let high_bits: Vec<bool> = (0..high.height())
            .flat_map(|y| (0..high.width()).map(move |x| (x, y)))
            .map(|(x, y)| high.get(x, y))
            .collect();
        assert_ne!(low_bits, high_bits, "不同纠错等级应产生不同位矩阵");
    }

    #[test]
    fn should_default_qr_ecc_to_q() {
        let default = encode_matrix(BarcodeFormat::QrCode, "HELLO", None, None).expect("默认");
        let q = encode_matrix(BarcodeFormat::QrCode, "HELLO", Some("Q"), None).expect("Q");
        let unknown = encode_matrix(BarcodeFormat::QrCode, "HELLO", Some("h"), None).expect("未知");
        let bits = |matrix: &BitMatrix| -> Vec<bool> {
            (0..matrix.height())
                .flat_map(|y| (0..matrix.width()).map(move |x| (x, y)))
                .map(|(x, y)| matrix.get(x, y))
                .collect()
        };
        assert_eq!(bits(&default), bits(&q));
        assert_eq!(bits(&unknown), bits(&q));
    }

    #[test]
    fn should_encode_utf8_qr() {
        let matrix = encode_matrix(BarcodeFormat::QrCode, "标签测试", Some("M"), None).expect("QR");
        assert!(matrix.width() >= 21);
    }

    #[test]
    fn should_use_template_charset_for_matrix_codes() {
        let bits = |matrix: &BitMatrix| -> Vec<bool> {
            (0..matrix.height())
                .flat_map(|y| (0..matrix.width()).map(move |x| (x, y)))
                .map(|(x, y)| matrix.get(x, y))
                .collect()
        };
        let default =
            encode_matrix(BarcodeFormat::QrCode, "标签测试", Some("M"), None).expect("默认字符集");
        let upper = encode_matrix(BarcodeFormat::QrCode, "标签测试", Some("M"), Some("UTF-8"))
            .expect("显式 UTF-8");
        let lower = encode_matrix(BarcodeFormat::QrCode, "标签测试", Some("M"), Some("utf-8"))
            .expect("小写 UTF-8");
        assert_eq!(bits(&default), bits(&upper), "缺省应等同 UTF-8");
        assert_eq!(bits(&upper), bits(&lower), "字符集名应大小写不敏感");
        let gbk =
            encode_matrix(BarcodeFormat::QrCode, "标签测试", Some("M"), Some("GBK")).expect("GBK");
        assert_ne!(bits(&upper), bits(&gbk), "非 UTF-8 字符集应改变编码字节");
    }

    #[test]
    fn should_encode_other_matrix_formats() {
        for format in [
            BarcodeFormat::DataMatrix,
            BarcodeFormat::Aztec,
            BarcodeFormat::Pdf417,
        ] {
            let matrix = encode_matrix(format, "HELLO", None, None).expect("矩阵码编码");
            assert!(matrix.width() > 0 && matrix.height() > 0, "{format:?}");
        }
    }

    #[test]
    fn should_reject_empty_content() {
        for format in [
            BarcodeFormat::Code128,
            BarcodeFormat::Ean13,
            BarcodeFormat::Postnet,
            BarcodeFormat::RoyalMailCbc,
            BarcodeFormat::Bookland,
        ] {
            assert!(encode_linear(format, "").is_err(), "{format:?}");
        }
        for format in [
            BarcodeFormat::QrCode,
            BarcodeFormat::DataMatrix,
            BarcodeFormat::Aztec,
            BarcodeFormat::Pdf417,
        ] {
            assert!(encode_matrix(format, "", None, None).is_err(), "{format:?}");
        }
    }

    #[test]
    fn should_route_all_non_matrix_formats() {
        let samples = [
            (BarcodeFormat::Code128, "ABC-123"),
            (BarcodeFormat::Code93, "HELLO93"),
            (BarcodeFormat::Itf, "123456"),
            (BarcodeFormat::Code39, "HELLO-39"),
            (BarcodeFormat::Codabar, "A1234B"),
            (BarcodeFormat::Ean8, "12345670"),
            (BarcodeFormat::Ean13, "6901234567892"),
            (BarcodeFormat::UpcA, "123456789012"),
            (BarcodeFormat::UpcE, "12345670"),
            (BarcodeFormat::Postnet, "12345"),
            (BarcodeFormat::Code11, "123-45"),
            (BarcodeFormat::MsiPlessey, "1234"),
            (BarcodeFormat::Standard2Of5, "12345"),
            (BarcodeFormat::Code39Extended, "Hello"),
            (BarcodeFormat::Code93Extended, "Hello"),
            (BarcodeFormat::RoyalMailCbc, "HELLO"),
            (
                BarcodeFormat::UspsIntelligentMail,
                "0123456709498765432101234567891",
            ),
            (BarcodeFormat::Code128A, "ABC123"),
            (BarcodeFormat::Code128B, "Abc123"),
            (BarcodeFormat::Code128C, "123456"),
            (BarcodeFormat::Ucc128, "0941919600001"),
            (BarcodeFormat::Gs1_128, "0941919600001"),
            (BarcodeFormat::Bookland, "0306406152"),
        ];
        assert_eq!(samples.len(), 23, "非矩阵码制共 23 种");
        for (format, content) in samples {
            let pattern = encode_linear_pattern(format, content).expect("编码");
            assert!(!pattern.to_modules().is_empty(), "{format:?}");
        }
    }

    #[test]
    fn should_keep_declared_quiet_zones() {
        assert_eq!(quiet_modules(BarcodeFormat::Ean13), 5);
        assert_eq!(quiet_modules(BarcodeFormat::UpcA), 5);
        assert_eq!(quiet_modules(BarcodeFormat::UpcE), 5);
        for format in [
            BarcodeFormat::Ean8,
            BarcodeFormat::Code128,
            BarcodeFormat::Code39Extended,
            BarcodeFormat::Postnet,
            BarcodeFormat::RoyalMailCbc,
            BarcodeFormat::Bookland,
        ] {
            assert_eq!(quiet_modules(format), 0, "{format:?}");
        }
    }
}
