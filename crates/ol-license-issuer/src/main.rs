//! 授权签发命令行工具：读取固定的密钥对目录，生成 `license.lic` 并自验签。
//!
//! 用法：`ol-license-issuer <fingerprint> <maxInstances> [expiryDays=365]`。
//! 私钥与公钥分别来自当前目录 `license-keypair/private-key.pem`（PKCS#8 DER 的
//! 纯 Base64）与 `license-keypair/public-key.pem`（X.509 DER 的纯 Base64）。任一
//! 文件缺失直接失败，绝不自动生成新密钥对，避免与主程序内嵌公钥失配；签发前
//! 断言公钥与主程序内嵌公钥一致，签发后再做一次完整自验签。
//!
//! 时间语义与 Java 版一致：本地墙钟被当作 UTC 计算 epoch 秒。

use std::env;
use std::fs;
use std::path::Path;
use std::process::ExitCode;

use chrono::Local;

use ol_core::crypto::b64_decode_java;
use ol_core::javacompat::str::java_trim;
use ol_core::license::{EMBEDDED_PUBLIC_KEY_B64, generate_license, validate_license_content};

/// 未指定有效期时使用的默认天数。
const DEFAULT_EXPIRY_DAYS: i64 = 365;

/// 密钥对目录名（相对当前工作目录）。
const KEYPAIR_DIR: &str = "license-keypair";

/// 私钥文件名（PKCS#8 DER 的纯 Base64）。
const PRIVATE_KEY_FILE: &str = "private-key.pem";

/// 公钥文件名（X.509 DER 的纯 Base64）。
const PUBLIC_KEY_FILE: &str = "public-key.pem";

/// 输出授权文件名（相对当前工作目录）。
const LICENSE_FILE: &str = "license.lic";

/// 一天的秒数，用于把有效期天数换算为 epoch 秒。
const SECONDS_PER_DAY: i64 = 86_400;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.len() < 2 || args.iter().any(|arg| arg == "--help" || arg == "-h") {
        print_usage();
        return ExitCode::FAILURE;
    }
    match issue(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("错误：{message}");
            ExitCode::FAILURE
        }
    }
}

/// 打印命令行用法。
fn print_usage() {
    println!("用法：ol-license-issuer <fingerprint> <maxInstances> [expiryDays=365]");
    println!(
        "  从当前目录 {KEYPAIR_DIR}/ 读取 {PRIVATE_KEY_FILE} 与 {PUBLIC_KEY_FILE}，签发 {LICENSE_FILE}。"
    );
    println!("  密钥文件缺失时直接失败，不会自动生成新密钥对。");
    println!("示例：ol-license-issuer \"<机器指纹>\" 5 365");
}

/// 解析参数、加载密钥、生成并落盘授权。
///
/// 形参 `args`：已去掉程序名的命令行参数，`args[0]` 为指纹，`args[1]` 为最大实例数，
/// `args[2]` 为可选有效期天数。
fn issue(args: &[String]) -> Result<(), String> {
    let fingerprint = args[0].as_str();
    let max_instances = args[1]
        .parse::<i32>()
        .map_err(|_| format!("最大实例数必须是 32 位整数：{}", args[1]))?;
    let expiry_days = match args.get(2) {
        Some(raw) => raw
            .parse::<i64>()
            .map_err(|_| format!("有效期天数必须是整数：{raw}"))?,
        None => DEFAULT_EXPIRY_DAYS,
    };

    // 密钥文件缺失或不可读时立即失败，绝不尝试生成新密钥对。
    let keypair_dir = Path::new(KEYPAIR_DIR);
    let (private_key_der, public_key_b64) = load_keypair(keypair_dir)?;

    // 签发端公钥必须与主程序编译期内嵌公钥完全一致，否则签出的授权无法通过校验。
    if public_key_b64 != EMBEDDED_PUBLIC_KEY_B64 {
        return Err(format!(
            "{} 与主程序内嵌公钥不一致，拒绝签发",
            keypair_dir.join(PUBLIC_KEY_FILE).display()
        ));
    }

    let issued_at = local_now_epoch_secs();
    let expires_at = expiry_epoch_secs(issued_at, expiry_days)?;

    let license = generate_license(
        fingerprint,
        max_instances,
        expires_at,
        issued_at,
        None,
        &private_key_der,
    )
    .map_err(|error| format!("生成授权失败：{error}"))?;

    // 签发后自验签：以签发时刻作为校验时刻（小于等于到期时间即视为未过期）。
    let check_time = chrono::DateTime::from_timestamp(issued_at, 0)
        .ok_or_else(|| "签发时间超出可表示范围".to_owned())?;
    if !validate_license_content(&license, fingerprint, check_time, EMBEDDED_PUBLIC_KEY_B64).valid {
        return Err("生成的授权未通过自验签，请检查机器指纹与有效期天数".to_owned());
    }

    let license_path = env::current_dir()
        .map_err(|error| format!("获取当前目录失败：{error}"))?
        .join(LICENSE_FILE);
    fs::write(&license_path, license.as_bytes())
        .map_err(|error| format!("写入 {} 失败：{error}", license_path.display()))?;

    println!("License file written to: {}", license_path.display());
    println!("License content:");
    println!("{license}");
    println!();
    println!("Public Key:");
    println!("{public_key_b64}");
    Ok(())
}

/// 读取并解码密钥对文件。
///
/// 形参 `keypair_dir`：密钥对目录，内含纯 Base64 的私钥与公钥文件。
/// 返回 PKCS#8 私钥 DER 与公钥 Base64 文本。
fn load_keypair(keypair_dir: &Path) -> Result<(Vec<u8>, String), String> {
    let private_path = keypair_dir.join(PRIVATE_KEY_FILE);
    let public_path = keypair_dir.join(PUBLIC_KEY_FILE);
    let private_text = read_key_text(&private_path)?;
    let public_text = read_key_text(&public_path)?;
    let private_key_der = b64_decode_java(&private_text)
        .map_err(|error| format!("解析私钥文件 {} 失败：{error}", private_path.display()))?;
    Ok((private_key_der, public_text))
}

/// 读取密钥文件并去除两端空白。
///
/// 形参 `path`：密钥文件路径。
fn read_key_text(path: &Path) -> Result<String, String> {
    let contents = fs::read_to_string(path)
        .map_err(|error| format!("读取密钥文件 {} 失败：{error}", path.display()))?;
    Ok(java_trim(&contents).to_owned())
}

/// 取本地墙钟并按 UTC 解释为 epoch 秒。
fn local_now_epoch_secs() -> i64 {
    Local::now().naive_local().and_utc().timestamp()
}

/// 计算到期时间（epoch 秒），溢出一律报错而非 panic。
///
/// 形参 `issued_at`：签发时间（epoch 秒）；
/// 形参 `expiry_days`：有效期天数。
fn expiry_epoch_secs(issued_at: i64, expiry_days: i64) -> Result<i64, String> {
    let seconds = expiry_days
        .checked_mul(SECONDS_PER_DAY)
        .ok_or_else(|| "有效期天数过大".to_owned())?;
    issued_at
        .checked_add(seconds)
        .ok_or_else(|| "到期时间超出可表示范围".to_owned())
}
