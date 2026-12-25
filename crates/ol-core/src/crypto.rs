//! 加密原语：密钥派生、AES-GCM 加解密、Base64 兼容编解码与旧版 AES-128-ECB 加解密。
//!
//! 核心逻辑：以 SecurityKey 拼接明文常量经 SHA-256 派生 AES 密钥；新版持久化文件
//! 使用 AES-256-GCM（每次随机 12 字节 IV，输出 `IV || 密文 || tag`）；旧版文件使用
//! AES-128-ECB/PKCS#5，仅保留读取兼容与测试辅助能力。Base64 解码对齐 Java
//! `Base64.getDecoder()`：允许末段省略 `=` 填充，但拒绝空白与非法字符。

use aes::Aes128;
use aes::cipher::consts::U12;
use aes::cipher::{BlockCipherDecrypt, BlockCipherEncrypt};
use aes_gcm::aead::{Aead, Generate, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine;
use base64::alphabet;
use base64::engine::general_purpose::{GeneralPurpose, PAD_INDIFFERENT};
use sha2::{Digest, Sha256};

use crate::error::AppError;

/// SecurityKey 四片段按 2、4、1、3 顺序拼接后的明文密钥串（28 ASCII 字节）。
pub const KEY_PLAIN: &str = "bR9nL3jZ8cF54k7xQ2mVwT6yH1pA";

/// AES-GCM 的 IV 字节数。
const GCM_IV_LEN: usize = 12;

/// AES-GCM 的认证标签字节数（128 bit）。
const GCM_TAG_LEN: usize = 16;

/// AES 分组字节数（AES-128/256 通用）。
const AES_BLOCK_LEN: usize = 16;

/// Java 语义的 Base64 解码引擎：标准字母表，末段可省略填充，并忽略末段未用位
/// （Java `Base64.getDecoder()` 对 padding bits 不做校验）。
const JAVA_BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    PAD_INDIFFERENT.with_decode_allow_trailing_bits(true),
);

/// 返回 [`KEY_PLAIN`] 的 SHA-256 摘要小写十六进制串（64 字符）。
pub fn derive_key_hex() -> String {
    crate::hex::encode_lower(&Sha256::digest(KEY_PLAIN.as_bytes()))
}

/// 取 SHA-256 摘要的前 `n` 字节作为 AES 密钥（截断派生，非独立 KDF）。
///
/// 形参 `n`：所需密钥字节数，必须在 `1..=32` 之间，越界返回 [`AppError::Internal`]。
pub fn derive_aes_key(n: usize) -> Result<Vec<u8>, AppError> {
    if !(1..=32).contains(&n) {
        return Err(AppError::internal(format!(
            "AES 密钥长度必须在 1..=32 之间，实际为 {n}"
        )));
    }
    Ok(Sha256::digest(KEY_PLAIN.as_bytes())[..n].to_vec())
}

/// 以 AES-256-GCM 加密，返回 `IV(12) || 密文 || tag(16)`，无附加认证数据。
///
/// 形参 `key`：AES-256 密钥，长度必须为 32 字节；
/// 形参 `plaintext`：任意长度明文（允许为空）。
pub fn aes_gcm_encrypt(key: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, AppError> {
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| {
        AppError::internal(format!(
            "AES-256-GCM 密钥长度必须为 32 字节，实际为 {}",
            key.len()
        ))
    })?;
    // 每次加密重新生成随机 IV，杜绝同一密钥下的 IV 复用。
    let nonce = Nonce::<U12>::try_generate()
        .map_err(|error| AppError::internal(format!("生成随机 IV 失败：{error}")))?;
    let ciphertext = cipher
        .encrypt(&nonce, plaintext)
        .map_err(|_| AppError::internal("AES-GCM 加密失败"))?;

    let mut payload = Vec::with_capacity(GCM_IV_LEN + ciphertext.len());
    payload.extend_from_slice(&nonce);
    payload.extend_from_slice(&ciphertext);
    Ok(payload)
}

/// 解密 [`aes_gcm_encrypt`] 生成的 `IV(12) || 密文 || tag(16)` 载荷。
///
/// 形参 `key`：AES-256 密钥，长度必须为 32 字节；
/// 形参 `payload`：至少包含 12 字节 IV 与 16 字节 tag；任何校验失败均返回
/// [`AppError::Internal`]。
pub fn aes_gcm_decrypt(key: &[u8], payload: &[u8]) -> Result<Vec<u8>, AppError> {
    if payload.len() < GCM_IV_LEN + GCM_TAG_LEN {
        return Err(AppError::internal(format!(
            "AES-GCM 载荷至少需要 {} 字节，实际为 {}",
            GCM_IV_LEN + GCM_TAG_LEN,
            payload.len()
        )));
    }
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| {
        AppError::internal(format!(
            "AES-256-GCM 密钥长度必须为 32 字节，实际为 {}",
            key.len()
        ))
    })?;
    let (iv, ciphertext_and_tag) = payload.split_at(GCM_IV_LEN);
    let nonce = Nonce::<U12>::try_from(iv)
        .map_err(|_| AppError::internal("AES-GCM 载荷中的 IV 长度无效"))?;
    cipher
        .decrypt(&nonce, ciphertext_and_tag)
        .map_err(|_| AppError::internal("AES-GCM 解密失败（密钥错误或数据被篡改）"))
}

/// 以标准 Base64 编码（字母表 RFC 4648，带 `=` 填充）。
///
/// 形参 `bytes`：待编码的字节切片。
pub fn b64_encode(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// 按 Java `Base64.getDecoder()` 语义解码标准 Base64。
///
/// 接受末段省略 `=` 的输入（如 `"YQ"`），但拒绝空白字符、非法字符与错误填充。
///
/// 形参 `s`：待解码的 Base64 文本。
pub fn b64_decode_java(s: &str) -> Result<Vec<u8>, AppError> {
    if !has_java_base64_padding(s) {
        return Err(AppError::internal("Base64 解码失败：填充位置或数量不正确"));
    }
    JAVA_BASE64
        .decode(s)
        .map_err(|error| AppError::internal(format!("Base64 解码失败：{error}")))
}

/// 校验 Base64 文本的填充形状是否符合 Java 解码器要求。
///
/// `=` 只允许出现在末尾且至多两个；出现填充时总长度必须是 4 的倍数
/// （因此 `"YQ="`、`"YWJj="` 之类不完整末段会被拒绝）。无填充时由解码引擎
/// 负责拒绝长度为 1 mod 4 的末段。
///
/// 形参 `s`：待校验的 Base64 文本。
fn has_java_base64_padding(s: &str) -> bool {
    let bytes = s.as_bytes();
    let padding = bytes.iter().rev().take_while(|&&byte| byte == b'=').count();
    if padding > 2 {
        return false;
    }
    // 填充段之前不允许再出现 `=`，否则就是内部填充。
    if bytes[..bytes.len() - padding].contains(&b'=') {
        return false;
    }
    padding == 0 || bytes.len().is_multiple_of(4)
}

/// 以 AES-128-ECB + PKCS#5 填充加密；仅供旧版文件兼容测试使用。
///
/// PKCS#5 的填充块长度为 16 字节：明文长度恰为 16 的倍数时追加完整填充块，
/// 空明文同样产生一个填充块。密钥长度不为 16 时返回空向量（接口不携带错误，
/// 生产代码不会以非法密钥调用）。
///
/// 形参 `key16`：AES-128 密钥，长度必须为 16 字节；
/// 形参 `plaintext`：任意长度明文。
pub fn aes_ecb_encrypt_pkcs5(key16: &[u8], plaintext: &[u8]) -> Vec<u8> {
    let Ok(cipher) = Aes128::new_from_slice(key16) else {
        return Vec::new();
    };
    let padding = AES_BLOCK_LEN - plaintext.len() % AES_BLOCK_LEN;
    let mut padded = plaintext.to_vec();
    padded.resize(plaintext.len() + padding, padding as u8);
    for chunk in padded.as_chunks_mut::<AES_BLOCK_LEN>().0 {
        let mut block = aes::Block::default();
        block.copy_from_slice(chunk);
        cipher.encrypt_block(&mut block);
        chunk.copy_from_slice(&block);
    }
    padded
}

/// 以 AES-128-ECB 解密并校验 PKCS#5 填充；仅供旧版 `.dbpass` 读取使用。
///
/// 密文必须非空且长度为 16 的整数倍；填充字节必须在 `1..=16` 且全部相同，
/// 否则返回 `None`（表示数据无效，而不是内部故障）。
///
/// 形参 `key16`：AES-128 密钥，长度必须为 16 字节；
/// 形参 `ciphertext`：ECB 密文。
pub(crate) fn aes_ecb_decrypt_pkcs5(key16: &[u8], ciphertext: &[u8]) -> Option<Vec<u8>> {
    if key16.len() != 16 || ciphertext.is_empty() || !ciphertext.len().is_multiple_of(AES_BLOCK_LEN)
    {
        return None;
    }
    let cipher = Aes128::new_from_slice(key16).ok()?;
    let mut plaintext = ciphertext.to_vec();
    for chunk in plaintext.as_chunks_mut::<AES_BLOCK_LEN>().0 {
        let mut block = aes::Block::default();
        block.copy_from_slice(chunk);
        cipher.decrypt_block(&mut block);
        chunk.copy_from_slice(&block);
    }

    let padding = *plaintext.last()? as usize;
    if padding == 0 || padding > AES_BLOCK_LEN {
        return None;
    }
    let message_len = plaintext.len() - padding;
    if plaintext[message_len..]
        .iter()
        .any(|&byte| byte as usize != padding)
    {
        return None;
    }
    plaintext.truncate(message_len);
    Some(plaintext)
}

#[cfg(test)]
mod tests {
    use super::{
        KEY_PLAIN, aes_ecb_decrypt_pkcs5, aes_ecb_encrypt_pkcs5, aes_gcm_decrypt, aes_gcm_encrypt,
        b64_decode_java, b64_encode, derive_aes_key, derive_key_hex,
    };
    use crate::error::AppError;

    /// Java 生成金标时使用的配置 JSON（紧凑、camelCase）。
    const JAVA_GOLDEN_JSON: &str = concat!(
        "{\"dbName\":\"optilabel\",\"dbUser\":\"sa\",\"dbPassword\":\"db-pass\",",
        "\"filePassword\":\"file-pass\",\"firstInstallDate\":\"2026-12-21T08:30\",",
        "\"lastBootTime\":\"2026-12-21T09:05:12\"}"
    );

    /// Java `AES/ECB/PKCS5Padding` + 标准 Base64 的确定性输出。
    const JAVA_GOLDEN_ECB_B64: &str = concat!(
        "LuJ3pXMk3PHlq7yoHpa3xlp2Pt2BtxLtamNxv1BmmJZ6ri64vZcUaR2FUHga06YF",
        "8OI9YR2vppGNR2sR37709M+sBN6qdgRCMXnR3yBvwwrarKKQGexf/42+SUzFQLLG",
        "rpI1bh1mI00FqkhJPix4bFQIMuOzltSmiFfpJCnqyam4vlNZk7VIrtrUnldPzvK",
        "KPYGGYqhMeexiT3o8ECrXNRERuVTqxssj9ygXsERnkxg="
    );

    /// Java `AES/GCM/NoPadding` 使用固定 IV `000102...0b` 的 `IV || 密文 || tag` 输出。
    const JAVA_GOLDEN_GCM_B64: &str = concat!(
        "AAECAwQFBgcICQoLVfVH7ChFQPRFvyK7uGSHAsplg30ZWZC/D4A7vsvoFcmgObq/",
        "OEy9SzAeKTA1bT+KnRPXtY7SY+43QT+CnL/UoKLafiU/mOgT1YoHPznqvNnFukDR2",
        "RpKkBCP7ugPRX9aYsZcw7+ig86rxpz/nJAgRtXl6B9d6oEcI+GaAHXw2mgbPzULy4",
        "J2b1M2jW6NeXTBZpu/p3bL341Yl3c+jXHMKra9OtW4Cku14joX91CB8CU8"
    );

    #[test]
    fn should_derive_documented_key() {
        assert_eq!(KEY_PLAIN, "bR9nL3jZ8cF54k7xQ2mVwT6yH1pA");
        assert_eq!(
            derive_key_hex(),
            "02f248b68e42a9a1f386a386ed66b574e6864b255f3dd3f5640b3de0d4c7c1b7"
        );
        // 密钥字节经小写十六进制重编码后与金标串逐字符一致。
        assert_eq!(
            crate::hex::encode_lower(&derive_aes_key(16).unwrap()),
            "02f248b68e42a9a1f386a386ed66b574"
        );
        assert_eq!(
            crate::hex::encode_lower(&derive_aes_key(32).unwrap()),
            "02f248b68e42a9a1f386a386ed66b574e6864b255f3dd3f5640b3de0d4c7c1b7"
        );
        assert!(matches!(derive_aes_key(0), Err(AppError::Internal(_))));
        assert!(matches!(derive_aes_key(33), Err(AppError::Internal(_))));
    }

    #[test]
    fn should_roundtrip_gcm_and_detect_tamper() {
        let key = derive_aes_key(32).unwrap();
        let plaintext = b"dbName=optilabel\0binary";
        let first = aes_gcm_encrypt(&key, plaintext).unwrap();
        let second = aes_gcm_encrypt(&key, plaintext).unwrap();
        // 每次加密使用随机 IV，两次密文必须不同。
        assert_ne!(first, second);
        assert_eq!(first.len(), 12 + plaintext.len() + 16);
        assert_eq!(aes_gcm_decrypt(&key, &first).unwrap(), plaintext.to_vec());

        // 翻转 IV、密文或 tag 的任意一个字节都必须解密失败。
        for index in 0..first.len() {
            let mut tampered = first.clone();
            tampered[index] ^= 0x01;
            assert!(
                aes_gcm_decrypt(&key, &tampered).is_err(),
                "第 {index} 字节被篡改后仍然解密成功"
            );
        }

        // 空明文允许，此时载荷只剩 IV 与 tag。
        let empty = aes_gcm_encrypt(&key, b"").unwrap();
        assert_eq!(empty.len(), 12 + 16);
        assert!(aes_gcm_decrypt(&key, &empty).unwrap().is_empty());

        // 密钥长度必须为 32 字节，载荷至少包含 IV 与 tag。
        assert!(aes_gcm_encrypt(&key[..31], plaintext).is_err());
        assert!(aes_gcm_decrypt(&key[..31], &first).is_err());
        assert!(aes_gcm_decrypt(&key, &first[..27]).is_err());
    }

    #[test]
    fn should_decode_unpadded_base64_and_reject_whitespace() {
        assert_eq!(b64_decode_java("YQ").unwrap(), b"a".to_vec());
        assert_eq!(b64_decode_java("YQ==").unwrap(), b"a".to_vec());
        assert!(b64_decode_java("").unwrap().is_empty());
        // Java 解码器不校验末段未用位：`"YR"` 与 `"YQ"` 解码结果相同。
        assert_eq!(b64_decode_java("YR").unwrap(), b"a".to_vec());
        assert_eq!(b64_encode(b"a"), "YQ==");
        assert_eq!(b64_encode(b""), "");

        for invalid in [
            "Y Q", "YQ\n", "YQ\t", "YQ\r", "YQ=", "YQ===", "YWJj=", "=", "====", "Y!", "@@@@",
        ] {
            assert!(b64_decode_java(invalid).is_err(), "{invalid:?} 应解码失败");
        }
    }

    #[test]
    fn should_pad_and_unpad_legacy_ecb() {
        let key = derive_aes_key(16).unwrap();
        // 空明文也必须补满一个 16 字节填充块。
        assert_eq!(aes_ecb_encrypt_pkcs5(&key, b"").len(), 16);
        assert_eq!(aes_ecb_encrypt_pkcs5(&key, b"0123456789abcdef").len(), 32);

        let ciphertext = aes_ecb_encrypt_pkcs5(&key, b"three");
        assert_eq!(
            aes_ecb_decrypt_pkcs5(&key, &ciphertext).unwrap(),
            b"three".to_vec()
        );

        // 破坏末字节即破坏 PKCS#5 填充，必须返回 None。
        let mut tampered = ciphertext;
        let last = tampered.len() - 1;
        tampered[last] ^= 0xFF;
        assert!(aes_ecb_decrypt_pkcs5(&key, &tampered).is_none());

        // 非法密钥长度与非整块密文一律拒绝。
        assert!(aes_ecb_encrypt_pkcs5(&key[..15], b"abc").is_empty());
        assert!(aes_ecb_decrypt_pkcs5(&key, &[0u8; 15]).is_none());
        assert!(aes_ecb_decrypt_pkcs5(&key, &[]).is_none());
    }

    #[test]
    fn should_match_java_legacy_ecb_and_gcm_golden() {
        let ciphertext =
            aes_ecb_encrypt_pkcs5(&derive_aes_key(16).unwrap(), JAVA_GOLDEN_JSON.as_bytes());
        assert_eq!(b64_encode(&ciphertext), JAVA_GOLDEN_ECB_B64);

        let payload = b64_decode_java(JAVA_GOLDEN_GCM_B64).unwrap();
        let plaintext = aes_gcm_decrypt(&derive_aes_key(32).unwrap(), &payload).unwrap();
        assert_eq!(plaintext, JAVA_GOLDEN_JSON.as_bytes());
    }
}
