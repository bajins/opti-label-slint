//! 授权文件的签发、解码与校验。
//!
//! 核心逻辑：授权数据 JSON（camelCase 字段）以 RSA PKCS#1 v1.5 + SHA-256 对明文签名，
//! 再用由 SecurityKey 派生的 AES-256-GCM 加密；顶层封装 `{"encryptedData","signature"}`
//! 后整体标准 Base64。校验严格按解码 → 解密 → 验签 → 到期判定 → 指纹匹配的顺序执行，
//! 任何一步失败都返回无效结果且不 panic；到期时间解析复刻 Jackson `asLong` 的强制转换语义。

use chrono::{DateTime, Utc};
use rsa::pkcs8::{DecodePrivateKey, DecodePublicKey};
use rsa::{PrivateKey, PublicKey};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::Sha256;

use crate::crypto::{
    aes_gcm_decrypt, aes_gcm_encrypt, b64_decode_java, b64_encode, derive_aes_key,
};
use crate::error::AppError;
use crate::fingerprint::is_match;
use crate::javacompat::str::java_trim;

/// 主程序编译期内嵌的授权验签公钥（X.509 SubjectPublicKeyInfo DER 的标准 Base64，392 字符）。
pub const EMBEDDED_PUBLIC_KEY_B64: &str = concat!(
    "MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEA7WF9d0zYaQQZRKt0Asq2zyxd7PxHRn12",
    "LPnrICv8B3eiO2d9Hc53A/Ff9gmd8iPAUkTcw/upzWN68IX7zYl98s6XDHDzi0Or4koQx6bzOeIDLa",
    "GcKor7aqpO4Qh1k6hzFGccUVI2sgfvFFvhddKKCpI6IA2/+Bh+opGfr04bYt+aVW3NJvSpfjVBS4uk",
    "/TZpfe+zniyTSARiEo6IFCGfug7RTTTfDOu1HZNw12+Ufc0LRNSudByocIfzYI59IEmIb1wSD4z5V3",
    "TApkE24tZXRg0ciIpqCfJ1Ch4Ycb35KaZucBEnsiG7aszdydlsH0CM1YxTLmEMY9o07cyM7pQt/wID",
    "AQAB"
);

/// 授权数据明文 JSON，字段顺序与 Java 版签发端一致。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LicenseData {
    /// 目标机器指纹（`machineFingerprint`）。
    pub machine_fingerprint: String,
    /// 最大实例数（`maxInstances`），仅存储不参与校验。
    pub max_instances: i32,
    /// 到期时间（`expiresAt`），epoch 秒（按 UTC 解释）。
    pub expires_at: i64,
    /// 签发时间（`issuedAt`），epoch 秒（按 UTC 解释），仅存储不参与校验。
    pub issued_at: i64,
    /// 签发方（`issuer`），可为 null。
    pub issuer: Option<String>,
}

/// 授权校验结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LicenseCheck {
    /// 签名、有效期与指纹是否全部通过。
    pub valid: bool,
    /// 授权到期时间（UTC）；仅在解密验签成功且未过期时给出。
    pub expiry: Option<DateTime<Utc>>,
}

/// 授权顶层封装 JSON，键序固定为 `encryptedData`、`signature`。
#[derive(Serialize)]
struct LicenseEnvelope {
    /// Base64 的 `IV || 密文 || tag`。
    #[serde(rename = "encryptedData")]
    encrypted_data: String,
    /// 对明文 dataStr 的 Base64 RSA 签名。
    signature: String,
}

/// 将授权内容解码为顶层 JSON 明文。
///
/// 形参 `content`：授权文件原始内容，允许整体 Base64 包装或明文 JSON。
/// 空内容返回空串；以 `{` 开头按明文返回；否则按 Java Base64 语义解码为
/// UTF-8 JSON，Base64 或 UTF-8 解码失败时返回原 trim 串。
pub fn decode_license_json(content: &str) -> Option<String> {
    let trimmed = java_trim(content);
    if trimmed.is_empty() {
        return Some(String::new());
    }
    // 以 `{` 开头视为未包装的明文 JSON（调试或旧格式），原样交给后续解析。
    if trimmed.starts_with('{') {
        return Some(trimmed.to_owned());
    }
    // 解码失败时返回原串，由后续 JSON 解析失败统一判定为无效。
    let decoded = b64_decode_java(trimmed)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok());
    Some(decoded.unwrap_or_else(|| trimmed.to_owned()))
}

/// 校验授权内容：解码、解密、验签、到期判定与指纹匹配。
///
/// 形参 `content`：授权文件原始内容；
/// 形参 `current_fp`：当前机器指纹；
/// 形参 `now_utc`：校验时刻（UTC）；
/// 形参 `pubkey_b64`：验签公钥（X.509 DER 的标准 Base64）。
pub fn validate_license_content(
    content: &str,
    current_fp: &str,
    now_utc: DateTime<Utc>,
    pubkey_b64: &str,
) -> LicenseCheck {
    // 任一环节失败都收敛为无效结果，不向调用方抛出内部错误。
    validate_license_inner(content, current_fp, now_utc, pubkey_b64).unwrap_or(LicenseCheck {
        valid: false,
        expiry: None,
    })
}

/// 执行完整校验流程，任一步失败返回 `None`（映射为无效结果）。
///
/// 形参 `content`：授权文件原始内容；
/// 形参 `current_fp`：当前机器指纹；
/// 形参 `now_utc`：校验时刻（UTC）；
/// 形参 `pubkey_b64`：验签公钥（X.509 DER 的标准 Base64）。
fn validate_license_inner(
    content: &str,
    current_fp: &str,
    now_utc: DateTime<Utc>,
    pubkey_b64: &str,
) -> Option<LicenseCheck> {
    let decoded = decode_license_json(content)?;
    let envelope: Value = serde_json::from_str(&decoded).ok()?;
    let encrypted_data = envelope.get("encryptedData")?.as_str()?;
    let signature_b64 = envelope.get("signature")?.as_str()?;

    let ciphertext = b64_decode_java(encrypted_data).ok()?;
    let key = derive_aes_key(32).ok()?;
    let data_bytes = aes_gcm_decrypt(&key, &ciphertext).ok()?;
    // dataStr 必须是合法 UTF-8；签名与解析都基于解密后的原始字节。
    let data_str = std::str::from_utf8(&data_bytes).ok()?;

    let public_der = b64_decode_java(pubkey_b64).ok()?;
    let public_key = PublicKey::from_public_key_der(&public_der).ok()?;
    let signature = b64_decode_java(signature_b64).ok()?;
    public_key
        .pkcs1v15_verify::<Sha256>(&data_bytes, &signature)
        .ok()?;

    let data: Value = serde_json::from_str(data_str).ok()?;
    let expires_at = jackson_as_long(data.get("expiresAt"))?;
    let expiry = DateTime::<Utc>::from_timestamp(expires_at, 0)?;

    // 严格晚于到期秒才算过期；相等仍视为有效。
    if now_utc > expiry {
        return Some(LicenseCheck {
            valid: false,
            expiry: None,
        });
    }

    let licensed_fingerprint = data
        .get("machineFingerprint")
        .and_then(Value::as_str)
        .unwrap_or("");
    Some(LicenseCheck {
        valid: is_match(current_fp, licensed_fingerprint),
        expiry: Some(expiry),
    })
}

/// 按 Jackson `JsonNode.asLong()` 语义解析到期秒数。
///
/// 形参 `node`：`expiresAt` 节点；缺失或 JSON null 返回 `None`，数字取整数值，
/// 数字字符串尝试解析（失败回退 0），布尔、数组、对象等一律回退 0。
pub(crate) fn jackson_as_long(node: Option<&Value>) -> Option<i64> {
    match node? {
        Value::Null => None,
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value as i64)),
        Value::String(text) => Some(java_trim(text).parse::<i64>().unwrap_or(0)),
        _ => Some(0),
    }
}

/// 生成授权文件内容。
///
/// 形参 `fingerprint`：目标机器指纹；
/// 形参 `max_instances`：最大实例数；
/// 形参 `expires_at_epoch_secs`：到期时间（epoch 秒）；
/// 形参 `issued_at_epoch_secs`：签发时间（epoch 秒）；
/// 形参 `issuer`：签发方，可为空（序列化为 JSON null）；
/// 形参 `private_key_der`：PKCS#8 DER 私钥字节。
pub fn generate_license(
    fingerprint: &str,
    max_instances: i32,
    expires_at_epoch_secs: i64,
    issued_at_epoch_secs: i64,
    issuer: Option<&str>,
    private_key_der: &[u8],
) -> Result<String, AppError> {
    let data = LicenseData {
        machine_fingerprint: fingerprint.to_owned(),
        max_instances,
        expires_at: expires_at_epoch_secs,
        issued_at: issued_at_epoch_secs,
        issuer: issuer.map(str::to_owned),
    };
    // 紧凑序列化，字段顺序即结构体声明顺序；issuer 为空时保留 "issuer":null。
    let data_str = serde_json::to_string(&data)
        .map_err(|error| AppError::internal(format!("序列化授权数据失败：{error}")))?;

    let private_key = PrivateKey::from_pkcs8_der(private_key_der)
        .map_err(|error| AppError::internal(format!("解析 PKCS#8 私钥失败：{error}")))?;
    // 签名对象是明文 dataStr 的 UTF-8 字节，而非密文。
    let signature = private_key
        .pkcs1v15_sign::<Sha256>(data_str.as_bytes())
        .map_err(|error| AppError::internal(format!("生成授权签名失败：{error}")))?;

    let key = derive_aes_key(32)?;
    let ciphertext = aes_gcm_encrypt(&key, data_str.as_bytes())?;
    let envelope = LicenseEnvelope {
        encrypted_data: b64_encode(&ciphertext),
        signature: b64_encode(&signature),
    };
    let envelope_json = serde_json::to_string(&envelope)
        .map_err(|error| AppError::internal(format!("序列化授权封装失败：{error}")))?;
    Ok(b64_encode(envelope_json.as_bytes()))
}

#[cfg(test)]
mod tests {
    use std::sync::OnceLock;

    use rand::SeedableRng;
    use rand::rngs::StdRng;
    use rsa::pkcs8::{DecodePrivateKey, DecodePublicKey, EncodePrivateKey};
    use rsa::{PrivateKey, PublicKey};
    use serde_json::Value;

    use super::{
        EMBEDDED_PUBLIC_KEY_B64, decode_license_json, generate_license, validate_license_content,
    };
    use crate::crypto::{aes_gcm_decrypt, b64_decode_java, b64_encode, derive_aes_key};

    /// 授权校验使用的固定当前时间（2027-01-15T08:00:00Z）。
    const NOW_EPOCH: i64 = 1_800_000_000;

    /// 测试授权到期时间（2100-01-01T00:00:00Z）。
    const EXPIRES_EPOCH: i64 = 4_102_444_800;

    /// 测试签发时间（2023-11-14T22:13:20Z）。
    const ISSUED_EPOCH: i64 = 1_700_000_000;

    /// 生成一次 RSA-2048 测试密钥对，返回 PKCS#8 私钥 DER 与公钥 Base64。
    fn test_keypair() -> &'static (Vec<u8>, String) {
        static KEYPAIR: OnceLock<(Vec<u8>, String)> = OnceLock::new();
        KEYPAIR.get_or_init(|| {
            let mut rng = StdRng::seed_from_u64(7);
            let private = PrivateKey::new(&mut rng, 2048).unwrap();
            let private_der = private.to_pkcs8_der().unwrap().as_bytes().to_vec();
            let public_b64 = {
                use rsa::pkcs8::EncodePublicKey;
                b64_encode(
                    private
                        .to_public_key()
                        .to_public_key_der()
                        .unwrap()
                        .as_bytes(),
                )
            };
            (private_der, public_b64)
        })
    }

    /// 将授权内容外层 Base64 解开为顶层封装 JSON 明文。
    fn decode_envelope(license: &str) -> String {
        let bytes = b64_decode_java(license).unwrap();
        String::from_utf8(bytes).unwrap()
    }

    /// 解密授权内容中的 `encryptedData`，返回 dataStr 明文。
    fn decrypt_data_str(license: &str) -> String {
        let envelope: Value = serde_json::from_str(&decode_envelope(license)).unwrap();
        let ciphertext = b64_decode_java(envelope["encryptedData"].as_str().unwrap()).unwrap();
        let plaintext = aes_gcm_decrypt(&derive_aes_key(32).unwrap(), &ciphertext).unwrap();
        String::from_utf8(plaintext).unwrap()
    }

    /// 用测试私钥对任意 dataStr 手动签名并加密，构造完整授权内容。
    fn build_license_from_data(data_str: &str) -> String {
        let (private_der, _) = test_keypair();
        let private = PrivateKey::from_pkcs8_der(private_der).unwrap();
        let signature = private
            .pkcs1v15_sign::<sha2::Sha256>(data_str.as_bytes())
            .unwrap();
        let ciphertext =
            crate::crypto::aes_gcm_encrypt(&derive_aes_key(32).unwrap(), data_str.as_bytes())
                .unwrap();
        let envelope = format!(
            r#"{{"encryptedData":"{}","signature":"{}"}}"#,
            b64_encode(&ciphertext),
            b64_encode(&signature)
        );
        b64_encode(envelope.as_bytes())
    }

    /// 构造六键齐全的测试指纹，`suffix` 用于区分不同指纹。
    fn fingerprint_with_suffix(suffix: &str) -> String {
        let json = format!(
            concat!(
                r#"{{"cpu":"cpu-{0}","baseboard":"baseboard-{0}","system":"system-{0}","#,
                r#""bios":"bios-{0}","mac":"mac-{0}","disk":"disk-{0}"}}"#
            ),
            suffix
        );
        b64_encode(json.as_bytes())
    }

    /// 目标机器指纹。
    fn test_fingerprint() -> String {
        fingerprint_with_suffix("1")
    }

    /// 与目标机器六项全不相同的指纹。
    fn other_fingerprint() -> String {
        fingerprint_with_suffix("2")
    }

    #[test]
    fn should_parse_embedded_public_key() {
        assert_eq!(EMBEDDED_PUBLIC_KEY_B64.len(), 392);
        let der = b64_decode_java(EMBEDDED_PUBLIC_KEY_B64).unwrap();
        assert_eq!(der.len(), 294);
        assert!(PublicKey::from_public_key_der(&der).is_ok());
    }

    #[test]
    fn should_roundtrip_generate_and_validate() {
        let (private_der, public_b64) = test_keypair();
        let fingerprint = test_fingerprint();
        let license = generate_license(
            &fingerprint,
            1,
            EXPIRES_EPOCH,
            ISSUED_EPOCH,
            Some("图码通"),
            private_der,
        )
        .unwrap();

        // 字段顺序、紧凑格式与 issuer 原样保留。
        assert_eq!(
            decrypt_data_str(&license),
            format!(
                concat!(
                    r#"{{"machineFingerprint":"{0}","maxInstances":1,"expiresAt":4102444800,"#,
                    r#""issuedAt":1700000000,"issuer":"图码通"}}"#
                ),
                fingerprint
            )
        );

        let now = chrono::DateTime::<chrono::Utc>::from_timestamp(NOW_EPOCH, 0).unwrap();
        let check = validate_license_content(&license, &fingerprint, now, public_b64);
        assert!(check.valid);
        assert_eq!(
            check.expiry,
            Some(chrono::DateTime::<chrono::Utc>::from_timestamp(EXPIRES_EPOCH, 0).unwrap())
        );

        // 指纹不匹配：无效但仍给出到期时间。
        let other = validate_license_content(&license, &other_fingerprint(), now, public_b64);
        assert!(!other.valid);
        assert!(other.expiry.is_some());

        // 过期：严格晚于到期秒即无效，且不给出到期时间。
        let after = chrono::DateTime::<chrono::Utc>::from_timestamp(EXPIRES_EPOCH + 1, 0).unwrap();
        let expired = validate_license_content(&license, &fingerprint, after, public_b64);
        assert!(!expired.valid);
        assert_eq!(expired.expiry, None);

        // 篡改密文。
        let mut envelope: Value = serde_json::from_str(&decode_envelope(&license)).unwrap();
        let mut ciphertext = b64_decode_java(envelope["encryptedData"].as_str().unwrap()).unwrap();
        ciphertext[13] ^= 0x01;
        envelope["encryptedData"] = Value::String(b64_encode(&ciphertext));
        let tampered_ciphertext = b64_encode(serde_json::to_string(&envelope).unwrap().as_bytes());
        assert!(
            !validate_license_content(&tampered_ciphertext, &fingerprint, now, public_b64).valid
        );

        // 篡改签名。
        let mut envelope: Value = serde_json::from_str(&decode_envelope(&license)).unwrap();
        let mut signature = b64_decode_java(envelope["signature"].as_str().unwrap()).unwrap();
        assert_eq!(signature.len(), 256);
        signature[0] ^= 0x01;
        envelope["signature"] = Value::String(b64_encode(&signature));
        let tampered_signature = b64_encode(serde_json::to_string(&envelope).unwrap().as_bytes());
        assert!(
            !validate_license_content(&tampered_signature, &fingerprint, now, public_b64).valid
        );

        // 错误公钥（另一密钥对）验签失败。
        let mut rng = StdRng::seed_from_u64(11);
        let other_key = PrivateKey::new(&mut rng, 2048).unwrap();
        let other_pub = {
            use rsa::pkcs8::EncodePublicKey;
            b64_encode(
                other_key
                    .to_public_key()
                    .to_public_key_der()
                    .unwrap()
                    .as_bytes(),
            )
        };
        assert!(!validate_license_content(&license, &fingerprint, now, &other_pub).valid);
    }

    #[test]
    fn should_serialize_null_issuer() {
        let (private_der, _) = test_keypair();
        let fingerprint = test_fingerprint();
        let license = generate_license(
            &fingerprint,
            0,
            EXPIRES_EPOCH,
            ISSUED_EPOCH,
            None,
            private_der,
        )
        .unwrap();
        assert_eq!(
            decrypt_data_str(&license),
            format!(
                concat!(
                    r#"{{"machineFingerprint":"{0}","maxInstances":0,"expiresAt":4102444800,"#,
                    r#""issuedAt":1700000000,"issuer":null}}"#
                ),
                fingerprint
            )
        );
    }

    #[test]
    fn should_accept_plaintext_json_and_reject_legacy_data_field() {
        let (private_der, public_b64) = test_keypair();
        let fingerprint = test_fingerprint();
        let license = generate_license(
            &fingerprint,
            1,
            EXPIRES_EPOCH,
            ISSUED_EPOCH,
            None,
            private_der,
        )
        .unwrap();
        let now = chrono::DateTime::<chrono::Utc>::from_timestamp(NOW_EPOCH, 0).unwrap();

        // 未整体 Base64 包装的明文顶层 JSON 与 Base64 包装结果一致。
        let plaintext = decode_envelope(&license);
        let base64_check = validate_license_content(&license, &fingerprint, now, public_b64);
        let plaintext_check = validate_license_content(&plaintext, &fingerprint, now, public_b64);
        assert!(base64_check.valid);
        assert_eq!(plaintext_check, base64_check);

        // 旧格式顶层 data 字段不被接受。
        let legacy = format!(
            r#"{{"data":{{"machineFingerprint":"{fingerprint}","maxInstances":1,"expiresAt":4102444800,"issuedAt":0}}}}"#
        );
        assert!(!validate_license_content(&legacy, &fingerprint, now, public_b64).valid);

        // 缺少 encryptedData 或 signature 同样无效。
        assert!(
            !validate_license_content(r#"{"encryptedData":""}"#, &fingerprint, now, public_b64)
                .valid
        );
        assert!(
            !validate_license_content(r#"{"signature":""}"#, &fingerprint, now, public_b64).valid
        );
    }

    #[test]
    fn should_parse_expires_as_long_coercion() {
        let (_, public_b64) = test_keypair();
        let fingerprint = test_fingerprint();
        let now = chrono::DateTime::<chrono::Utc>::from_timestamp(NOW_EPOCH, 0).unwrap();

        // 数字字符串按数值解析。
        let numeric_string = build_license_from_data(&format!(
            concat!(
                r#"{{"machineFingerprint":"{0}","maxInstances":1,"expiresAt":"4102444800","#,
                r#""issuedAt":0,"issuer":null}}"#
            ),
            fingerprint
        ));
        let check = validate_license_content(&numeric_string, &fingerprint, now, public_b64);
        assert!(check.valid);
        assert_eq!(
            check.expiry,
            Some(chrono::DateTime::<chrono::Utc>::from_timestamp(EXPIRES_EPOCH, 0).unwrap())
        );

        // 非数字文本回退 0（1970），视为已过期。
        let non_numeric = build_license_from_data(&format!(
            concat!(
                r#"{{"machineFingerprint":"{0}","maxInstances":1,"expiresAt":"abc","#,
                r#""issuedAt":0,"issuer":null}}"#
            ),
            fingerprint
        ));
        let expired = validate_license_content(&non_numeric, &fingerprint, now, public_b64);
        assert!(!expired.valid);
        assert_eq!(expired.expiry, None);

        // 缺失或 null 均视为无到期时间，直接无效。
        for missing in [
            format!(
                r#"{{"machineFingerprint":"{fingerprint}","maxInstances":1,"issuedAt":0,"issuer":null}}"#
            ),
            format!(
                r#"{{"machineFingerprint":"{fingerprint}","maxInstances":1,"expiresAt":null,"issuedAt":0,"issuer":null}}"#
            ),
        ] {
            let license = build_license_from_data(&missing);
            let check = validate_license_content(&license, &fingerprint, now, public_b64);
            assert!(!check.valid);
            assert_eq!(check.expiry, None);
        }
    }

    #[test]
    fn should_tolerate_unpadded_base64_variants() {
        let (private_der, public_b64) = test_keypair();
        let fingerprint = test_fingerprint();
        let license = generate_license(
            &fingerprint,
            1,
            EXPIRES_EPOCH,
            ISSUED_EPOCH,
            None,
            private_der,
        )
        .unwrap();
        let now = chrono::DateTime::<chrono::Utc>::from_timestamp(NOW_EPOCH, 0).unwrap();

        // 外层 Base64 去掉末尾填充仍可解码。
        let unpadded_license = license.trim_end_matches('=');
        assert!(validate_license_content(unpadded_license, &fingerprint, now, public_b64).valid);

        // 签名字段去掉末尾填充仍可解码。
        let mut envelope: Value = serde_json::from_str(&decode_envelope(&license)).unwrap();
        let signature = envelope["signature"]
            .as_str()
            .unwrap()
            .trim_end_matches('=');
        envelope["signature"] = Value::String(signature.to_owned());
        let unpadded_signature = b64_encode(serde_json::to_string(&envelope).unwrap().as_bytes());
        assert!(validate_license_content(&unpadded_signature, &fingerprint, now, public_b64).valid);
    }

    #[test]
    fn should_decode_license_content_with_fallbacks() {
        // 空白内容解码为空串，交由后续 JSON 解析失败。
        assert_eq!(decode_license_json("  \r\n\t"), Some(String::new()));
        // 明文 JSON 原样返回（仅去除两端 ASCII 空白）。
        assert_eq!(
            decode_license_json(" \n{\"a\":1}\t "),
            Some("{\"a\":1}".to_owned())
        );
        // 合法 Base64 解码为 UTF-8 JSON。
        assert_eq!(
            decode_license_json(&b64_encode(br#"{"a":1}"#)),
            Some(r#"{"a":1}"#.to_owned())
        );
        // Base64 解码失败（含空白）时返回原 trim 串。
        assert_eq!(
            decode_license_json(" not base64! "),
            Some("not base64!".to_owned())
        );
        // Base64 合法但 UTF-8 非法时同样返回原 trim 串。
        assert_eq!(
            decode_license_json(&b64_encode(&[0xFF, 0xFE])),
            Some(b64_encode(&[0xFF, 0xFE]))
        );
        // 空内容解码为空串。
        assert_eq!(decode_license_json(""), Some(String::new()));
    }
}
