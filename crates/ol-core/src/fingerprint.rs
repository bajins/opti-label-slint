//! 硬件指纹的规范化、哈希、编码与匹配。
//!
//! 六项原始标识（CPU、主板、整机、BIOS、MAC、磁盘）按固定顺序各自 SHA-256 后
//! 组成紧凑 JSON，再整体标准 Base64，得到便于复制传输的指纹串。匹配时解析双方
//! 指纹并按固定六键逐项比较，至少两项相同即认定同一台机器；`unknown-*` 占位
//! 同样被哈希并参与匹配。采集失败时回退为仅含 CPU 项的兜底指纹。

use std::collections::BTreeMap;

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::crypto::{b64_decode_java, b64_encode};
use crate::javacompat::str::{java_trim, to_lower_root};

/// 指纹的固定六键顺序。
const FINGERPRINT_KEYS: [&str; 6] = ["cpu", "baseboard", "system", "bios", "mac", "disk"];

/// 判定同一台机器所需的最少匹配项数。
const MATCH_THRESHOLD: usize = 2;

/// 常见无效序列号占位符（小写比较）。
const INVALID_SERIALS: [&str; 6] = [
    "unknown",
    "none",
    "default",
    "n/a",
    "not available",
    "to be filled by o.e.m.",
];

/// 六项硬件原始标识（已按 OSHI 管线归一化）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawHardware {
    /// CPU 处理器标识。
    pub cpu: String,
    /// 主板序列号。
    pub baseboard: String,
    /// 整机序列号。
    pub system: String,
    /// BIOS 描述、版本与制造商组合。
    pub bios: String,
    /// 首个物理网卡 MAC 地址（去掉分隔符并大写）。
    pub mac: String,
    /// 首个磁盘序列号。
    pub disk: String,
}

/// 六项原始标识各自 SHA-256 后的哈希集合，序列化即指纹 JSON 的键序。
#[derive(Debug, Serialize)]
struct FingerprintHashes {
    cpu: String,
    baseboard: String,
    system: String,
    bios: String,
    mac: String,
    disk: String,
}

impl FingerprintHashes {
    /// 对六项原始串逐一计算 SHA-256 小写十六进制摘要。
    ///
    /// 形参 `raw`：已归一化的六项硬件原始串。
    fn from_raw(raw: &RawHardware) -> Self {
        Self {
            cpu: sha256_hex(raw.cpu.as_bytes()),
            baseboard: sha256_hex(raw.baseboard.as_bytes()),
            system: sha256_hex(raw.system.as_bytes()),
            bios: sha256_hex(raw.bios.as_bytes()),
            mac: sha256_hex(raw.mac.as_bytes()),
            disk: sha256_hex(raw.disk.as_bytes()),
        }
    }
}

/// 兜底指纹载体：采集失败时仅含 CPU 项。
#[derive(Debug, Serialize)]
struct FallbackFingerprint {
    cpu: String,
}

/// 计算六项原始标识的规范化指纹（各字段 SHA-256 hex → 紧凑 JSON → 标准 Base64）。
///
/// 形参 `raw`：已归一化的六项硬件原始串。
pub fn canonical_fingerprint(raw: &RawHardware) -> String {
    encode_hashes(&FingerprintHashes::from_raw(raw))
}

/// 把哈希集合编码为紧凑 JSON 并整体 Base64。
///
/// 形参 `hashes`：六项哈希值。
fn encode_hashes(hashes: &FingerprintHashes) -> String {
    // 键名固定为 ASCII、值为十六进制摘要，不存在需要转义的字符，直接拼装即可
    // 精确复刻 Java LinkedHashMap 的键序与紧凑格式。
    let json = format!(
        "{{\"cpu\":\"{}\",\"baseboard\":\"{}\",\"system\":\"{}\",\"bios\":\"{}\",\"mac\":\"{}\",\"disk\":\"{}\"}}",
        hashes.cpu, hashes.baseboard, hashes.system, hashes.bios, hashes.mac, hashes.disk
    );
    b64_encode(json.as_bytes())
}

/// 解析指纹为键值映射。
///
/// 形参 `fingerprint`：Base64 包装的指纹 JSON，兼容明文 JSON 输入。
/// 先按 Java Base64 语义解码并转 UTF-8，解码失败则按明文 JSON 处理；
/// 任何解析失败返回空映射。
pub fn parse_fingerprint(fingerprint: &str) -> BTreeMap<String, String> {
    let json = match b64_decode_java(fingerprint) {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(json) => json,
            // Base64 合法但不是 UTF-8 文本，按解析失败处理。
            Err(_) => return BTreeMap::new(),
        },
        Err(_) => fingerprint.to_owned(),
    };
    serde_json::from_str(&json).unwrap_or_default()
}

/// 判断两个指纹是否来自同一台机器（至少两项一致）。
///
/// 形参 `fp1`：第一个指纹；
/// 形参 `fp2`：第二个指纹。
pub fn is_match(fp1: &str, fp2: &str) -> bool {
    let first = parse_fingerprint(fp1);
    let second = parse_fingerprint(fp2);
    if first.is_empty() || second.is_empty() {
        return false;
    }
    let mut matched = 0;
    for key in FINGERPRINT_KEYS {
        let same = first
            .get(key)
            .is_some_and(|value| second.get(key) == Some(value));
        if same {
            matched += 1;
        }
    }
    matched >= MATCH_THRESHOLD
}

/// 归一化序列号：缺失、空白或通用占位符返回 `unknown` 占位串。
///
/// 形参 `raw`：原始序列号；
/// 形参 `unknown`：无效时返回的占位串（如 `unknown-disk`）。
pub fn normalize_serial(raw: Option<&str>, unknown: &str) -> String {
    let Some(value) = raw else {
        return unknown.to_owned();
    };
    let trimmed = java_trim(value);
    if trimmed.is_empty() {
        return unknown.to_owned();
    }
    let lower = to_lower_root(trimmed);
    if INVALID_SERIALS.contains(&lower.as_str()) {
        return unknown.to_owned();
    }
    trimmed.to_owned()
}

/// 采集当前机器的硬件指纹；采集失败时返回兜底指纹（仅含 CPU 项）。
pub fn collect_hardware_fingerprint() -> String {
    collect_raw_hardware()
        .ok()
        .map(|raw| encode_hashes(&FingerprintHashes::from_raw(&raw)))
        .unwrap_or_else(fallback_fingerprint)
}

/// 采集六项硬件原始标识，连接层失败返回 `Err`。
#[cfg(windows)]
fn collect_raw_hardware() -> Result<RawHardware, String> {
    crate::fingerprint_win::collect_raw_hardware()
}

/// 非 Windows 平台无法通过 WMI 采集，统一走兜底指纹。
#[cfg(not(windows))]
fn collect_raw_hardware() -> Result<RawHardware, String> {
    Err("非 Windows 平台不支持 WMI 硬件指纹采集".to_owned())
}

/// 构造兜底指纹：`{"cpu": sha256("fallback-"+用户名)}` 的 Base64。
fn fallback_fingerprint() -> String {
    let user_name = std::env::var("USERNAME").unwrap_or_else(|_| "unknown".to_owned());
    let fallback = FallbackFingerprint {
        cpu: sha256_hex(format!("fallback-{user_name}").as_bytes()),
    };
    // 单字段序列化实际不会失败，失败时按约定退化为空 JSON。
    let json = serde_json::to_string(&fallback).unwrap_or_else(|_| "{}".to_owned());
    b64_encode(json.as_bytes())
}

/// 计算字节串的 SHA-256 小写十六进制摘要。
///
/// 形参 `bytes`：待哈希的字节。
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    crate::hex::encode_lower(&Sha256::digest(bytes))
}

/// 按 OSHI `ParseUtil.hexStringToString` 语义把十六进制文本还原为字符串。
///
/// 形参 `hex_text`：来自 WMI 的磁盘序列号原始文本。
/// 奇数长度、含非法十六进制字符或任一字节不在 `32..=127` 区间时原样返回；
/// 否则逐字节还原为对应 ASCII 字符。
pub(crate) fn hex_string_to_string(hex_text: &str) -> String {
    if hex_text.is_empty() || !hex_text.len().is_multiple_of(2) {
        return hex_text.to_owned();
    }
    let bytes = hex_text.as_bytes();
    let mut decoded = String::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let (Some(high), Some(low)) = (hex_nibble(pair[0]), hex_nibble(pair[1])) else {
            return hex_text.to_owned();
        };
        let byte = (high << 4) | low;
        if !(32..=127).contains(&byte) {
            return hex_text.to_owned();
        }
        decoded.push(char::from(byte));
    }
    decoded
}

/// 把单个 ASCII 十六进制字符转换为半字节值。
///
/// 形参 `byte`：待转换的字节。
fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{
        RawHardware, canonical_fingerprint, is_match, normalize_serial, parse_fingerprint,
    };
    use crate::crypto::b64_encode;
    #[cfg(windows)]
    use {super::collect_hardware_fingerprint, crate::crypto::b64_decode_java};

    /// 六项全为 unknown 占位时的规范化指纹 Base64。
    const ALL_UNKNOWN_FINGERPRINT_B64: &str = concat!(
        "eyJjcHUiOiIxNWNhODAzZjM3MDZhNDg3ZDZjZGNlZmI2YjhhMmRjNGY3ODg0Yzc0MjMzZTgw",
        "MjU3NTlkODhiNWE5ZTcxMjYyIiwiYmFzZWJvYXJkIjoiZTgzNWY3OTM2ZTBjMDlmOTUwMWUx",
        "ZTdlOWMzNmRmYmUxN2YwYzAwYTlhMTIwNzAzODU4ZTE5MDBlNzgzODgyYSIsInN5c3RlbSI6",
        "ImIwZTkyODU1NzRmNGViNzNiMGQ0OTg2ZjBiMWRmZmI3ZDBiMjhhYTk2OTU1N2I4MDY2N2M4",
        "MDBmYWNjMTcwMDMiLCJiaW9zIjoiYTZlNGE4NmJjNzA4YTk5MGVjMzZjYTNmYmNkOWNkZDNh",
        "OTJkZTlkN2M0MTk3M2E1Y2NmNGVlNzk1ZmE1MzgzOSIsIm1hYyI6IjQ5Zjg1NDJlOGU3N2Qy",
        "Y2Y4NDgwMGZlNGQyMjQ2NzU4ZGQwZGRkNDA1YWU5OTU1ZmM2N2RjM2Y4YjQ5YWRkZDIiLCJk",
        "aXNrIjoiMzYzYjdiNTk5Mzc5ZWQ0NDQ0MzVmNjY5MTk1NzJiYjY4ZTAyYTcxYjQ0YTZmNTA5",
        "MDljNmU5NTFhMTI5YjhkNiJ9"
    );

    /// 构造六项全为 unknown 占位的原始硬件标识。
    fn all_unknown_raw() -> RawHardware {
        RawHardware {
            cpu: "unknown-cpu".to_owned(),
            baseboard: "unknown-baseboard".to_owned(),
            system: "unknown-system".to_owned(),
            bios: "unknown-bios".to_owned(),
            mac: "unknown-mac".to_owned(),
            disk: "unknown-disk".to_owned(),
        }
    }

    /// 以固定六键构造指纹 Base64（值原样作为映射值）。
    fn fingerprint_with(pairs: [(&str, &str); 6]) -> String {
        let map: BTreeMap<&str, &str> = pairs.into_iter().collect();
        let json = serde_json::to_string(&map).unwrap();
        b64_encode(json.as_bytes())
    }

    #[test]
    fn should_hash_raw_fields_like_java() {
        assert_eq!(
            crate::fingerprint::sha256_hex(b"unknown-cpu"),
            "15ca803f3706a487d6cdcefb6b8a2dc4f7884c74233e8025759d88b5a9e71262"
        );
        assert_eq!(
            crate::fingerprint::sha256_hex(b"unknown-baseboard"),
            "e835f7936e0c09f9501e1e7e9c36dfbe17f0c00a9a120703858e1900e783882a"
        );
        assert_eq!(
            crate::fingerprint::sha256_hex(b"unknown-system"),
            "b0e9285574f4eb73b0d4986f0b1dffb7d0b28aa969557b80667c800facc17003"
        );
        assert_eq!(
            crate::fingerprint::sha256_hex(b"unknown-bios"),
            "a6e4a86bc708a990ec36ca3fbcd9cdd3a92de9d7c41973a5ccf4ee795fa53839"
        );
        assert_eq!(
            crate::fingerprint::sha256_hex(b"unknown-mac"),
            "49f8542e8e77d2cf84800fe4d2246758dd0ddd405ae9955fc67dc3f8b49addd2"
        );
        assert_eq!(
            crate::fingerprint::sha256_hex(b"unknown-disk"),
            "363b7b599379ed444435f66919572bb68e02a71b44a6f50909c6e951a129b8d6"
        );

        let fingerprint = canonical_fingerprint(&all_unknown_raw());
        assert_eq!(fingerprint, ALL_UNKNOWN_FINGERPRINT_B64);

        // 解析回来应还原六项哈希（键序固定）。
        let parsed = parse_fingerprint(&fingerprint);
        assert_eq!(parsed.len(), 6);
        assert_eq!(
            parsed["cpu"],
            "15ca803f3706a487d6cdcefb6b8a2dc4f7884c74233e8025759d88b5a9e71262"
        );
        assert_eq!(
            parsed["bios"],
            "a6e4a86bc708a990ec36ca3fbcd9cdd3a92de9d7c41973a5ccf4ee795fa53839"
        );
    }

    #[test]
    fn should_match_fingerprint_threshold() {
        let shared_cpu = crate::fingerprint::sha256_hex(b"unknown-cpu");
        let shared_baseboard = crate::fingerprint::sha256_hex(b"unknown-baseboard");
        let first = fingerprint_with([
            ("cpu", shared_cpu.as_str()),
            ("baseboard", shared_baseboard.as_str()),
            ("system", "system-1"),
            ("bios", "bios-1"),
            ("mac", "mac-1"),
            ("disk", "disk-1"),
        ]);

        // 仅一项相同 → 不匹配。
        let one_match = fingerprint_with([
            ("cpu", shared_cpu.as_str()),
            ("baseboard", "baseboard-2"),
            ("system", "system-2"),
            ("bios", "bios-2"),
            ("mac", "mac-2"),
            ("disk", "disk-2"),
        ]);
        assert!(!is_match(&first, &one_match));

        // 两项相同（含 unknown-* 的哈希值）→ 匹配。
        let two_matches = fingerprint_with([
            ("cpu", shared_cpu.as_str()),
            ("baseboard", shared_baseboard.as_str()),
            ("system", "system-2"),
            ("bios", "bios-2"),
            ("mac", "mac-2"),
            ("disk", "disk-2"),
        ]);
        assert!(is_match(&first, &two_matches));
        assert!(is_match(&two_matches, &first));

        // 任一指纹解析为空 → 不匹配。
        let empty = b64_encode(b"{}");
        assert!(!is_match(&first, &empty));
        assert!(!is_match(&empty, &first));
        assert!(!is_match("not a fingerprint", &first));
        assert!(!is_match(&first, ""));

        // 明文 JSON 指纹按原样解析。
        let plain = serde_json::to_string(&BTreeMap::from([
            ("cpu".to_owned(), shared_cpu),
            ("baseboard".to_owned(), shared_baseboard),
            ("system".to_owned(), "system-1".to_owned()),
            ("bios".to_owned(), "bios-1".to_owned()),
            ("mac".to_owned(), "mac-1".to_owned()),
            ("disk".to_owned(), "disk-1".to_owned()),
        ]))
        .unwrap();
        assert!(is_match(&first, &plain));
        assert_eq!(parse_fingerprint(&plain).len(), 6);
    }

    #[test]
    fn should_normalize_serial_like_java() {
        assert_eq!(normalize_serial(None, "unknown-x"), "unknown-x");
        assert_eq!(normalize_serial(Some(""), "unknown-x"), "unknown-x");
        assert_eq!(normalize_serial(Some("  \t\r\n"), "unknown-x"), "unknown-x");
        for placeholder in [
            "unknown",
            "NONE",
            " Default ",
            "n/a",
            "Not Available",
            "To be filled by o.e.m.",
        ] {
            assert_eq!(
                normalize_serial(Some(placeholder), "unknown-x"),
                "unknown-x",
                "{placeholder:?} 应被视为无效序列号"
            );
        }
        assert_eq!(
            normalize_serial(Some("  SN-12345 \t"), "unknown-x"),
            "SN-12345"
        );
        // 仅前缀匹配或包含占位词的序列号仍视为有效。
        assert_eq!(normalize_serial(Some("unknownX"), "unknown-x"), "unknownX");
        assert_eq!(
            normalize_serial(Some("to be filled by o.e.m. later"), "unknown-x"),
            "to be filled by o.e.m. later"
        );
        // Java trim 只去除不大于 U+0020 的字符，NBSP 保留并视为有效内容。
        assert_eq!(normalize_serial(Some("\u{00A0}"), "unknown-x"), "\u{00A0}");
    }

    #[test]
    fn should_convert_oshi_hex_serial() {
        // 成对十六进制且落在 32..=127 区间 → 转为对应 ASCII 字符。
        assert_eq!(crate::fingerprint::hex_string_to_string("414243"), "ABC");
        assert_eq!(crate::fingerprint::hex_string_to_string("7E21"), "~!");
        // 奇数长度、非法十六进制、越界字节一律原样返回。
        assert_eq!(crate::fingerprint::hex_string_to_string("414"), "414");
        assert_eq!(crate::fingerprint::hex_string_to_string("ZZ41"), "ZZ41");
        assert_eq!(crate::fingerprint::hex_string_to_string("41FF"), "41FF");
        assert_eq!(crate::fingerprint::hex_string_to_string("4100"), "4100");
        assert_eq!(crate::fingerprint::hex_string_to_string("411F"), "411F");
        assert_eq!(crate::fingerprint::hex_string_to_string(""), "");
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "人工集成测试：依赖真实 Windows WMI 硬件信息"]
    fn should_collect_fingerprint_on_windows() {
        let fingerprint = collect_hardware_fingerprint();
        let json = String::from_utf8(b64_decode_java(&fingerprint).unwrap()).unwrap();
        let parsed: BTreeMap<String, String> = serde_json::from_str(&json).unwrap();
        for key in ["cpu", "baseboard", "system", "bios", "mac", "disk"] {
            assert!(parsed.contains_key(key), "缺少指纹项 {key}");
        }
    }
}
