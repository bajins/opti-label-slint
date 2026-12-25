//! 十六进制小写编码。
//!
//! 项目内只需 SHA-256 摘要与 UUID 文本的十六进制输出，直接提供小写编码，
//! 不再引入通用 `hex` 依赖。

use std::fmt::Write;

/// 把字节串编码为小写十六进制文本，每字节固定两位。
///
/// 形参 `bytes`：待编码的字节切片。
pub(crate) fn encode_lower(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        // 写入 String 永不失败，返回值无需处理。
        let _ = write!(text, "{byte:02x}");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::encode_lower;

    #[test]
    fn should_encode_lowercase_hex() {
        assert_eq!(encode_lower(b""), "");
        assert_eq!(encode_lower(&[0x00, 0x0f, 0xa5, 0xff]), "000fa5ff");
        assert_eq!(
            encode_lower(b"The quick brown fox"),
            "54686520717569636b2062726f776e20666f78"
        );
    }
}
