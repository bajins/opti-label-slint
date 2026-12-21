//! Windows 硬件指纹采集：通过 WMI 逐项复刻 OSHI 的归一化管线。
//!
//! CPU 取 `Win32_Processor.ProcessorId`（非空时 trim，全 `0` 视为空串）；主板取
//! `Win32_BaseBoard.SerialNumber`；整机取 `Win32_ComputerSystemProduct.IdentifyingNumber`，
//! 无效时回退 BIOS 序列号；BIOS 由 Description、Version、Manufacturer 三字段以 `|`
//! 拼接（null/空值取 `unknown`）；MAC 优先通过 network-interface 按 `GetAdaptersAddresses`
//! 适配器链的系统顺序枚举（与 JDK `NetworkInterface` 同源，含无 IP 的适配器），枚举失败
//! 时回退 WMI；磁盘取首个磁盘序列号并先做十六进制还原。
//! 单项采集失败退化为对应 unknown 占位，连接层失败由调用方走兜底指纹。

use network_interface::{NetworkInterface as NetworkInterfaceInfo, NetworkInterfaceConfig};
use serde::Deserialize;
use wmi::WMIConnection;

use crate::fingerprint::{RawHardware, hex_string_to_string, normalize_serial};
use crate::javacompat::str::java_trim;

/// CPU 处理器标识查询。
const PROCESSOR_QUERY: &str = "SELECT ProcessorId FROM Win32_Processor";

/// 主板序列号查询。
const BASEBOARD_QUERY: &str = "SELECT SerialNumber FROM Win32_BaseBoard";

/// 整机标识查询。
const SYSTEM_PRODUCT_QUERY: &str = "SELECT IdentifyingNumber FROM Win32_ComputerSystemProduct";

/// 主 BIOS 的信息与序列号查询（序列号同时用于整机序列号回退）。
const BIOS_QUERY: &str = "SELECT SerialNumber, Description, Version, Manufacturer FROM Win32_BIOS WHERE PrimaryBIOS = TRUE";

/// 网卡查询（仅作 network-interface 枚举失败时的回退），按系统枚举顺序返回。
const NETWORK_ADAPTER_QUERY: &str = "SELECT Name, MACAddress FROM Win32_NetworkAdapter";

/// 磁盘驱动器查询，按系统枚举顺序返回。
const DISK_DRIVE_QUERY: &str = "SELECT SerialNumber FROM Win32_DiskDrive";

/// `Win32_Processor` 采集字段。
#[derive(Debug, Deserialize)]
struct Win32Processor {
    /// 处理器 ID。
    #[serde(rename = "ProcessorId")]
    processor_id: Option<String>,
}

/// `Win32_BaseBoard` 采集字段。
#[derive(Debug, Deserialize)]
struct Win32BaseBoard {
    /// 主板序列号。
    #[serde(rename = "SerialNumber")]
    serial_number: Option<String>,
}

/// `Win32_ComputerSystemProduct` 采集字段。
#[derive(Debug, Deserialize)]
struct Win32ComputerSystemProduct {
    /// 整机标识号。
    #[serde(rename = "IdentifyingNumber")]
    identifying_number: Option<String>,
}

/// `Win32_BIOS` 采集字段。
#[derive(Debug, Deserialize)]
struct Win32Bios {
    /// BIOS 序列号。
    #[serde(rename = "SerialNumber")]
    serial_number: Option<String>,
    /// 固件描述。
    #[serde(rename = "Description")]
    description: Option<String>,
    /// 固件版本。
    #[serde(rename = "Version")]
    version: Option<String>,
    /// 固件制造商。
    #[serde(rename = "Manufacturer")]
    manufacturer: Option<String>,
}

/// `Win32_NetworkAdapter` 采集字段。
#[derive(Debug, Deserialize)]
struct Win32NetworkAdapter {
    /// 网卡名称（回环接口过滤用）。
    #[serde(rename = "Name")]
    name: Option<String>,
    /// MAC 地址。
    #[serde(rename = "MACAddress")]
    mac_address: Option<String>,
}

/// `Win32_DiskDrive` 采集字段。
#[derive(Debug, Deserialize)]
struct Win32DiskDrive {
    /// 磁盘序列号（可能是十六进制编码文本）。
    #[serde(rename = "SerialNumber")]
    serial_number: Option<String>,
}

/// 通过 WMI 采集六项硬件原始标识。
///
/// 连接初始化失败返回 `Err`（由调用方回退兜底指纹）；单项查询失败按 empty 处理，
/// 复用各字段的 unknown 占位。
pub(crate) fn collect_raw_hardware() -> Result<RawHardware, String> {
    let connection =
        WMIConnection::new().map_err(|error| format!("初始化 WMI 连接失败：{error}"))?;
    // BIOS 信息同时服务整机序列号回退与 BIOS 组合字段，只查询一次。
    let bios = query_first::<Win32Bios>(&connection, BIOS_QUERY);

    Ok(RawHardware {
        cpu: collect_cpu(&connection),
        baseboard: collect_baseboard(&connection),
        system: collect_system(&connection, bios.as_ref()),
        bios: collect_bios(bios.as_ref()),
        mac: collect_mac(&connection),
        disk: collect_disk(&connection),
    })
}

/// 执行查询并取首条记录；查询失败或无记录返回 `None`。
///
/// 形参 `connection`：WMI 连接；
/// 形参 `query`：WQL 查询语句。
fn query_first<T: serde::de::DeserializeOwned>(
    connection: &WMIConnection,
    query: &str,
) -> Option<T> {
    connection.raw_query::<T>(query).ok()?.into_iter().next()
}

/// 采集 CPU 处理器标识。
///
/// 形参 `connection`：WMI 连接。
fn collect_cpu(connection: &WMIConnection) -> String {
    let Some(processor_id) = connection
        .raw_query::<Win32Processor>(PROCESSOR_QUERY)
        .ok()
        .and_then(|rows| rows.into_iter().find_map(|row| row.processor_id))
    else {
        return "unknown-cpu".to_owned();
    };
    let trimmed = java_trim(&processor_id);
    // 部分平台的 ProcessorId 以全 0 填充，与缺失等价，返回空串而非 unknown-cpu。
    if trimmed.chars().all(|character| character == '0') {
        return String::new();
    }
    trimmed.to_owned()
}

/// 采集主板序列号。
///
/// 形参 `connection`：WMI 连接。
fn collect_baseboard(connection: &WMIConnection) -> String {
    let serial = query_first::<Win32BaseBoard>(connection, BASEBOARD_QUERY)
        .and_then(|row| row.serial_number);
    normalize_serial(serial.as_deref(), "unknown-baseboard")
}

/// 采集整机序列号，无效时回退 BIOS 序列号。
///
/// 形参 `connection`：WMI 连接；
/// 形参 `bios`：已查询到的 BIOS 记录，可为空。
fn collect_system(connection: &WMIConnection, bios: Option<&Win32Bios>) -> String {
    let identifying = query_first::<Win32ComputerSystemProduct>(connection, SYSTEM_PRODUCT_QUERY)
        .and_then(|row| row.identifying_number);
    if let Some(serial) = valid_serial(identifying.as_deref()) {
        return serial;
    }
    let bios_serial = bios.and_then(|row| row.serial_number.as_deref());
    valid_serial(bios_serial).unwrap_or_else(|| "unknown-system".to_owned())
}

/// 采集 BIOS 标识：描述、版本与制造商以 `|` 拼接。
///
/// 形参 `bios`：已查询到的 BIOS 记录，可为空。
fn collect_bios(bios: Option<&Win32Bios>) -> String {
    let Some(bios) = bios else {
        return "unknown-bios".to_owned();
    };
    let combined = format!(
        "{}|{}|{}",
        bios_field(bios.description.as_deref()),
        bios_field(bios.version.as_deref()),
        bios_field(bios.manufacturer.as_deref())
    );
    // 三字段全为空白时组合串只剩分隔符，按未知处理。
    if java_trim(&combined.replace('|', "")).is_empty() {
        return "unknown-bios".to_owned();
    }
    combined
}

/// 单个 BIOS 字段的 OSHI 语义取值：null 或空串替换为 `unknown`。
///
/// 形参 `value`：WMI 返回的原始字段值。
fn bios_field(value: Option<&str>) -> &str {
    match value {
        Some(text) if !text.is_empty() => text,
        _ => "unknown",
    }
}

/// 采集首个非回环网卡的 MAC 地址（大写十六进制，无分隔符）。
///
/// 形参 `connection`：WMI 连接，仅在接口枚举失败时用于回退。
/// 优先按 `GetAdaptersAddresses` 适配器链的系统顺序枚举；仅按名称过滤以 `lo`
/// 开头的接口（与 Java 端一致），跳过缺失、空或全零的地址，不限制物理网卡类型。
fn collect_mac(connection: &WMIConnection) -> String {
    match collect_mac_from_interfaces() {
        Ok(Some(mac)) => mac,
        Ok(None) => "unknown-mac".to_owned(),
        // 仅在接口枚举整体失败时回退 WMI，避免掩盖正常的“无有效 MAC”结果。
        Err(_) => collect_mac_from_wmi(connection),
    }
}

/// 通过 network-interface 枚举接口并返回首个有效 MAC。
///
/// 返回 `Err` 表示接口枚举失败（调用方回退 WMI）；`Ok(None)` 表示枚举成功但
/// 没有满足条件的 MAC。
fn collect_mac_from_interfaces() -> network_interface::Result<Option<String>> {
    let interfaces = <NetworkInterfaceInfo as NetworkInterfaceConfig>::show()?;
    for interface in interfaces {
        if interface.name.to_lowercase().starts_with("lo") {
            continue;
        }
        let Some(mac) = interface.mac_addr else {
            continue;
        };
        if mac.is_empty() || mac == "00:00:00:00:00:00" {
            continue;
        }
        return Ok(Some(mac.replace([':', '-'], "").to_uppercase()));
    }
    Ok(None)
}

/// 通过 WMI 枚举网卡并返回首个有效 MAC（接口枚举失败时的回退路径）。
///
/// 形参 `connection`：WMI 连接。
fn collect_mac_from_wmi(connection: &WMIConnection) -> String {
    let Ok(adapters) = connection.raw_query::<Win32NetworkAdapter>(NETWORK_ADAPTER_QUERY) else {
        return "unknown-mac".to_owned();
    };
    for adapter in adapters {
        if adapter
            .name
            .is_some_and(|name| name.to_lowercase().starts_with("lo"))
        {
            continue;
        }
        let Some(mac) = adapter.mac_address else {
            continue;
        };
        if mac.is_empty() || mac == "00:00:00:00:00:00" {
            continue;
        }
        return mac.replace([':', '-'], "").to_uppercase();
    }
    "unknown-mac".to_owned()
}

/// 采集首个磁盘序列号，先按 OSHI 语义做十六进制还原。
///
/// 形参 `connection`：WMI 连接。
fn collect_disk(connection: &WMIConnection) -> String {
    let serial = query_first::<Win32DiskDrive>(connection, DISK_DRIVE_QUERY)
        .and_then(|row| row.serial_number)
        .map(|serial| hex_string_to_string(&serial));
    normalize_serial(serial.as_deref(), "unknown-disk")
}

/// 序列号有效时返回其 Java trim 结果，否则返回 `None`。
///
/// 形参 `raw`：原始序列号。
fn valid_serial(raw: Option<&str>) -> Option<String> {
    let normalized = normalize_serial(raw, "");
    if normalized.is_empty() {
        None
    } else {
        Some(normalized)
    }
}
