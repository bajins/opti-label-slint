//! OCR 识别号生成器。
//!
//! 核心逻辑：为每次识别生成 `OCR-yyyyMMddHHmmss-xxxx` 格式的追溯号，
//! 时间戳取识别发起时刻（秒级），后缀为 4 位小写十六进制随机数（左补零）。
//! 设计意图：时间戳便于人工定位发生时刻，16 位随机后缀区分同秒并发识别；
//! 时间与随机源通过 [`generate_at`] 注入，便于测试捕获确定性基线。

use chrono::{Local, NaiveDateTime};

/// 识别号固定前缀。
const PREFIX: &str = "OCR-";

/// 随机后缀取值上界（开区间，对应 4 位十六进制）。
const RANDOM_SUFFIX_BOUND: i32 = 1 << 16;

/// 生成一个新的识别号，使用本地当前时间与随机后缀。
pub fn generate() -> String {
    generate_at(Local::now().naive_local(), || {
        rand::random_range(0..RANDOM_SUFFIX_BOUND)
    })
}

/// 以指定时刻与随机源生成识别号。
///
/// 形参 `date_time`：识别发起时刻，格式化为秒级时间戳 `yyyyMMddHHmmss`；
/// 形参 `random_sup`：随机源，返回 `[0, 65535]` 范围内的整数作为 4 位十六进制后缀。
pub fn generate_at(date_time: NaiveDateTime, random_sup: impl FnOnce() -> i32) -> String {
    let timestamp = date_time.format("%Y%m%d%H%M%S");
    let suffix = random_sup();
    format!("{PREFIX}{timestamp}-{suffix:04x}")
}

#[cfg(test)]
mod tests {
    use chrono::NaiveDateTime;

    use super::{generate, generate_at};

    fn naive(value: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S").unwrap()
    }

    #[test]
    fn should_generate_ocr_no_with_fixed_time_and_suffix() {
        assert_eq!(
            generate_at(naive("2026-12-21 10:30:00"), || 0xab),
            "OCR-20261221103000-00ab"
        );
        assert_eq!(
            generate_at(naive("2026-12-21 10:30:00"), || 0),
            "OCR-20261221103000-0000"
        );
        assert_eq!(
            generate_at(naive("2026-12-21 10:30:00"), || 0xFFFF),
            "OCR-20261221103000-ffff"
        );
        assert_eq!(
            generate_at(naive("2024-01-02 03:04:05"), || 0xA),
            "OCR-20240102030405-000a"
        );
        assert_eq!(
            generate_at(naive("2024-12-31 23:59:59"), || 0xABCD),
            "OCR-20241231235959-abcd"
        );
    }

    #[test]
    fn should_generate_ocr_no_with_local_time_and_random_suffix() {
        let generated = generate();
        assert_eq!(generated.len(), 23);
        assert!(generated.starts_with("OCR-"));
        let (prefix, suffix) = generated.split_at(19);
        assert_eq!(prefix.len(), 19);
        assert!(prefix[4..18].bytes().all(|b| b.is_ascii_digit()));
        assert_eq!(&prefix[18..], "-");
        assert_eq!(suffix.len(), 4);
        assert!(
            suffix
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
    }
}
