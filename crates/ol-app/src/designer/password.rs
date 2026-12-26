//! 模板数据源密码的可逆混淆。
//!
//! 核心逻辑：与源 `PasswordObfuscator` 逐字节一致——固定 UTF-8 密钥按位置循环异或，
//! 再做标准 Base64 编码；解码按 Java `Base64.getDecoder()` 语义（末段可省略填充、
//! 允许末段未用位、拒绝错误填充与非法字符）。该方案仅防止密码在模板 JSON 中明文直读，
//! 不构成加密强度，密钥固化在客户端内。
//!
//! 设计意图：存量模板中的混淆密码必须能被本实现还原，故固定密钥与编码规则不可替换；
//! 解码失败以 `None` 表达（调用方按登录失败语义显示空密码），不 panic。

use base64::Engine;
use base64::alphabet;
use base64::engine::general_purpose::{GeneralPurpose, PAD_INDIFFERENT};

/// 混淆密钥（与源 `PasswordObfuscator.KEY` 逐字节一致）。
pub const OBFUSCATION_KEY: &[u8] = b"opti-label-obfuscation";

/// Java `Base64.getDecoder()` 兼容解码引擎：标准字母表，填充可省略，
/// 且不校验末段未用位（与 `ol-core::crypto` 的 Java 语义解码配置一致）。
const JAVA_BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    PAD_INDIFFERENT.with_decode_allow_trailing_bits(true),
);

/// 可逆混淆（异或 + Base64）。
///
/// 空串原样返回（对齐源：不产生任何编码）；其余文本按 UTF-8 字节异或后编码。
///
/// 形参 `plain`：明文密码。
pub fn obfuscate(plain: &str) -> String {
    if plain.is_empty() {
        return String::new();
    }
    let masked: Vec<u8> = plain
        .as_bytes()
        .iter()
        .enumerate()
        .map(|(index, byte)| byte ^ OBFUSCATION_KEY[index % OBFUSCATION_KEY.len()])
        .collect();
    JAVA_BASE64.encode(masked)
}

/// 解混淆。
///
/// 空串返回 `Some(空串)`（源视为空密码）；非法 Base64 返回 `None`（源返回空串，
/// 调用方以 `unwrap_or_default` 映射）。合法密文解出的字节按 Java `new String(bytes, UTF_8)`
/// 语义以 U+FFFD 替换非法序列。
///
/// 形参 `encoded`：混淆文本。
pub fn deobfuscate(encoded: &str) -> Option<String> {
    if encoded.is_empty() {
        return Some(String::new());
    }
    let masked = JAVA_BASE64.decode(encoded).ok()?;
    let data: Vec<u8> = masked
        .iter()
        .enumerate()
        .map(|(index, byte)| byte ^ OBFUSCATION_KEY[index % OBFUSCATION_KEY.len()])
        .collect();
    Some(String::from_utf8_lossy(&data).into_owned())
}

#[cfg(test)]
mod tests {
    use super::{deobfuscate, obfuscate};

    #[test]
    fn should_restore_plain_text_when_obfuscate_then_deobfuscate() {
        // 源 PasswordObfuscatorTest 主向量：中文按 UTF-8 多字节参与异或。
        let obfuscated = obfuscate("p@ss中文");
        assert_eq!(obfuscated, "HzAHGsnUzITz6w==");
        assert_ne!(obfuscated, "p@ss中文");
        assert_eq!(deobfuscate(&obfuscated).as_deref(), Some("p@ss中文"));
    }

    #[test]
    fn should_match_source_vectors_byte_for_byte() {
        // 向量由源算法（固定密钥异或 + 标准 Base64）实测固化。
        for (plain, encoded) in [
            ("secret", "HBUXG0gY"),
            ("a", "Dg=="),
            ("密码", "it/yjo3t"),
            (
                "1234567890abcdefghijklmnopqrstuvwxyz",
                "XkJHXRhaVlpcXEwNAQIQFQQJHQMEAgIeGxlcHhIWEBpaFxsc",
            ),
        ] {
            assert_eq!(obfuscate(plain), encoded, "plain={plain}");
            assert_eq!(deobfuscate(encoded).as_deref(), Some(plain));
        }
    }

    #[test]
    fn should_keep_empty_and_reject_invalid_text_when_deobfuscate() {
        assert_eq!(obfuscate(""), "");
        assert_eq!(deobfuscate("").as_deref(), Some(""));
        // 源：null / 空串 / 非法 Base64 均返回空串；Rust 以 None 表达非法密文。
        assert_eq!(deobfuscate("not-base64!!"), None);
        assert_eq!(deobfuscate("QU JD"), None);
        assert_eq!(deobfuscate("QUJD\n"), None);
    }

    #[test]
    fn should_accept_unpadded_and_reject_mis_padded_base64_like_java() {
        // Java 基础解码器接受省略填充，拒绝多余/错误填充。
        // 解码后仍要异或密钥：'A' ^ 'o' = '.'，'ABC' ^ "opt" = ".27"。
        assert_eq!(deobfuscate("QQ").as_deref(), Some("."));
        assert_eq!(deobfuscate("QQ==").as_deref(), Some("."));
        assert_eq!(deobfuscate("QUJD").as_deref(), Some(".27"));
        assert_eq!(deobfuscate("QUJD="), None);
        assert_eq!(deobfuscate("Q==="), None);
        assert_eq!(deobfuscate("===="), None);
    }

    #[test]
    fn should_keep_plaintext_for_non_ascii_roundtrip() {
        for plain in ["中文密码", "pässwörd", "𝔘𝔫𝔦𝔠𝔬𝔡𝔢", " 空格 "] {
            let encoded = obfuscate(plain);
            assert_eq!(deobfuscate(&encoded).as_deref(), Some(plain), "{plain}");
        }
    }
}
