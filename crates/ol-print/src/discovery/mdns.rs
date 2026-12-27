//! mDNS/DNS-SD 发现 Provider：注册自身服务、浏览同类型服务并周期性续约。
//!
//! 核心逻辑对齐源 `MdnsProvider`（jmDNS 语义，使用 `mdns-sd 0.23` 实现）：
//! * 服务类型默认 `_print-discovery._tcp.local.`，实例名 = `clientId`，端口 = `port`；
//! * TXT 记录：`clientId`、`clientName`、`ip`、`printers`（非空时逗号连接）、
//!   `lastSeen`（epoch 毫秒，续约时刷新），`metadata` 以 `txt_` 前缀平铺；
//! * 浏览同类型服务，解析 TXT 重建 [`PeerInfo`]，过滤自身 `clientId`；服务移除时按实例名
//!   （即 `clientId`）回调下线；
//! * 每个 `renewIntervalSeconds` 以当前时间重建 TXT 并重新注册（mdns-sd 的同名重新注册
//!   即更新公告），对端收到 TXT 变更后再次触发 `ServiceResolved` 续约 `lastSeen`；
//! * `shutdown` 先停止事件线程再关闭守护进程（mdns-sd 在关闭时注销服务并发送 goodbye），
//!   错误仅记录日志，不向外扩散。
//!
//! 设计意图：事件线程使用阻塞 `recv_timeout`（mdns-sd 的事件通道无 async 特性），续约与
//! 事件处理复用同一线程，避免额外调度器；纯逻辑（TXT 构建/解析、主机名清洗）独立为函数，
//! 无网络即可单测。网卡按自身 IP 收敛时仅在该地址属于本机网卡时生效，否则回退全部网卡
//! （源 jmDNS 绑定具体地址失败会拒绝启动，差异见 parity 清单）。

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use mdns_sd::{
    IfKind, Receiver, RecvTimeoutError, ResolvedService, ServiceDaemon, ServiceEvent, ServiceInfo,
    instance_name_unescaped,
};
use network_interface::{Addr, NetworkInterface as NetworkInterfaceInfo, NetworkInterfaceConfig};
use tracing::{debug, info, warn};

use crate::discovery::model::PeerInfo;
use crate::discovery::{DiscoveryCallback, DiscoveryError, MdnsProperties, NowMsFn, system_now_ms};

/// Provider 类型标识（对齐源 `"mdns"`）。
pub const PROVIDER_TYPE: &str = "mdns";
/// TXT 键：客户端唯一标识。
const TXT_CLIENT_ID: &str = "clientId";
/// TXT 键：客户端名称。
const TXT_CLIENT_NAME: &str = "clientName";
/// TXT 键：客户端 IP。
const TXT_IP: &str = "ip";
/// TXT 键：打印机列表（逗号连接）。
const TXT_PRINTERS: &str = "printers";
/// TXT 键：最后心跳时间（epoch 毫秒）。
const TXT_LAST_SEEN: &str = "lastSeen";
/// 元数据 TXT 键前缀（对齐源 `txt_` 平铺约定）。
const TXT_METADATA_PREFIX: &str = "txt_";
/// 事件线程轮询间隔：续约截止时间之外的阻塞上限，保证停止信号可及时响应。
const EVENT_POLL_INTERVAL: Duration = Duration::from_millis(200);
/// 守护进程关闭等待上限（收到 Shutdown 状态即返回）。
const DAEMON_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
/// DNS 主机名单个标签最大字节数（RFC 6762 / mdns-sd 校验）。
const MAX_HOST_LABEL_BYTES: usize = 63;
/// 主机名清洗后为空时的回退标签。
const FALLBACK_HOST_LABEL: &str = "optilabel";

/// 将自身对端信息构建为 TXT 键值对（对齐源 `buildTxtRecords`）。
///
/// 形参 `info`：自身对端信息；
/// 形参 `last_seen`：本次编码使用的心跳时间（续约时传当前时间以刷新）。
///
/// `clientId`/`clientName`/`ip`/`lastSeen` 恒存在（空值写空串）；`printers` 仅在非空时
/// 写入并逗号连接；`metadata` 以 `txt_` 前缀平铺。
pub fn build_txt_records(info: &PeerInfo, last_seen: i64) -> BTreeMap<String, String> {
    let mut records = BTreeMap::new();
    records.insert(TXT_CLIENT_ID.to_owned(), info.client_id.clone());
    records.insert(TXT_CLIENT_NAME.to_owned(), info.client_name.clone());
    records.insert(TXT_IP.to_owned(), info.ip.clone());
    records.insert(TXT_LAST_SEEN.to_owned(), last_seen.to_string());
    if !info.printers.is_empty() {
        records.insert(TXT_PRINTERS.to_owned(), info.printers.join(","));
    }
    for (key, value) in &info.metadata {
        records.insert(format!("{TXT_METADATA_PREFIX}{key}"), value.clone());
    }
    records
}

/// 从 TXT 键值对重建对端信息（对齐源 `parseServiceInfo`）。
///
/// 形参 `port`：服务注册端口（源取 `ServiceInfo.getPort()`）；
/// 形参 `properties`：TXT 键值对（键为原始 TXT 键名）。
///
/// 固定键按 DNS-SD 规范以 ASCII 大小写不敏感匹配；`printers` 按逗号切分并丢弃空段；
/// `lastSeen` 缺失或非法时为 0（源忽略解析异常）；仅小写 `txt_` 前缀键进入 `metadata`
/// （去前缀）。缺失的 `clientId` 保留空串，由聚合层注册表统一忽略。
pub fn parse_txt_records<I>(port: u16, properties: I) -> PeerInfo
where
    I: IntoIterator<Item = (String, String)>,
{
    let mut info = PeerInfo {
        port,
        ..PeerInfo::default()
    };
    for (key, value) in properties {
        // DNS TXT 键大小写不敏感（RFC 6763）；metadata 前缀按源保留大小写敏感语义。
        if key.eq_ignore_ascii_case(TXT_CLIENT_ID) {
            info.client_id = value;
        } else if key.eq_ignore_ascii_case(TXT_CLIENT_NAME) {
            info.client_name = value;
        } else if key.eq_ignore_ascii_case(TXT_IP) {
            info.ip = value;
        } else if key.eq_ignore_ascii_case(TXT_PRINTERS) {
            if !value.is_empty() {
                info.printers = value
                    .split(',')
                    .filter(|printer| !printer.is_empty())
                    .map(str::to_owned)
                    .collect();
            }
        } else if key.eq_ignore_ascii_case(TXT_LAST_SEEN) {
            if !value.is_empty() {
                info.last_seen = value.parse::<i64>().unwrap_or(0);
            }
        } else if let Some(metadata_key) = key.strip_prefix(TXT_METADATA_PREFIX) {
            info.metadata.insert(metadata_key.to_owned(), value);
        }
    }
    info
}

/// 将客户端名称清洗为合法 DNS 主机标签并补 `.local.` 后缀。
///
/// 形参 `client_name`：自身客户端可读名称（可能含中文、空格或标点）。
///
/// 仅保留 ASCII 字母数字与连字符，其余替换为连字符；截断到 63 字节；去除首尾连字符，
/// 为空时回退 `optilabel`。源 jmDNS 以客户端名称作为本机主机名，非 ASCII 名称在其内部
/// 编码规则下不可直接复用（差异见 parity 清单）。
pub fn host_label(client_name: &str) -> String {
    let label: String = client_name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' {
                ch
            } else {
                '-'
            }
        })
        .take(MAX_HOST_LABEL_BYTES)
        .collect();
    let trimmed = label.trim_matches('-');
    let base = if trimmed.is_empty() {
        FALLBACK_HOST_LABEL
    } else {
        trimmed
    };
    format!("{base}.local.")
}

/// mDNS 发现 Provider：未启动时所有触发为空操作。
pub struct MdnsProvider {
    /// mDNS 配置（服务类型与续约间隔）。
    config: MdnsProperties,
    /// 当前时间提供器（续约刷新 `lastSeen`）。
    now_ms: NowMsFn,
    /// 运行期状态；未启动（或已停止）时为 `None`。
    running: Option<MdnsRunning>,
}

/// 已启动 Provider 的运行期状态。
struct MdnsRunning {
    /// mdns-sd 守护进程句柄。
    daemon: ServiceDaemon,
    /// 已注册服务完整名（含转义实例名）。
    fullname: String,
    /// 自身基础信息（续约时仅刷新 `lastSeen`）。
    self_info: PeerInfo,
    /// 主机名（`标签.local.`）。
    host_name: String,
    /// 停止标志：事件线程每 [`EVENT_POLL_INTERVAL`] 检查一次。
    stop: Arc<AtomicBool>,
    /// 事件线程句柄。
    thread: Option<JoinHandle<()>>,
}

impl MdnsProvider {
    /// 使用系统时钟创建 Provider（未启动）。
    ///
    /// 形参 `config`：mDNS 配置。
    pub fn new(config: MdnsProperties) -> Self {
        Self::with_clock(config, Arc::new(system_now_ms))
    }

    /// 使用指定时钟创建 Provider（未启动；测试注入假时钟）。
    ///
    /// 形参 `config`：mDNS 配置；
    /// 形参 `now_ms`：返回当前 epoch 毫秒的函数。
    pub fn with_clock(config: MdnsProperties, now_ms: NowMsFn) -> Self {
        Self {
            config,
            now_ms,
            running: None,
        }
    }

    /// Provider 类型标识（对齐源 `"mdns"`）。
    pub fn provider_type(&self) -> &'static str {
        PROVIDER_TYPE
    }

    /// 返回是否已启动。
    pub fn is_running(&self) -> bool {
        self.running.is_some()
    }

    /// 启动 Provider：注册自身服务并监听同类型服务。
    ///
    /// 形参 `self_info`：自身对端信息（`clientId` 非空）；
    /// 形参 `callback`：对端上线/下线回调。
    ///
    /// 已启动时为空操作；服务类型/自身标识非法返回 [`DiscoveryError::Config`]，
    /// 守护进程创建、浏览或注册失败返回 [`DiscoveryError::Network`]。启动失败时已创建的
    /// 守护进程会被关闭，不残留线程。
    pub fn start(
        &mut self,
        self_info: PeerInfo,
        callback: Arc<dyn DiscoveryCallback>,
    ) -> Result<(), DiscoveryError> {
        if self.running.is_some() {
            return Ok(());
        }
        if self_info.client_id.trim().is_empty() {
            return Err(DiscoveryError::Config("自身 clientId 不能为空".to_owned()));
        }
        if self.config.renew_interval.is_zero() {
            return Err(DiscoveryError::Config("mDNS 续约间隔必须大于 0".to_owned()));
        }
        let host_name = host_label(&self_info.client_name);
        let service = build_service_info(&self.config, &self_info, &host_name, (self.now_ms)())?;
        let fullname = service.get_fullname().to_owned();
        let daemon = ServiceDaemon::new().map_err(network_error)?;
        if let Err(error) = pin_interface(&daemon, &self_info.ip) {
            shutdown_daemon(&daemon);
            return Err(error);
        }
        let receiver = match daemon.browse(&self.config.service_type) {
            Ok(receiver) => receiver,
            Err(error) => {
                shutdown_daemon(&daemon);
                return Err(network_error(error));
            }
        };
        if let Err(error) = daemon.register(service) {
            shutdown_daemon(&daemon);
            return Err(network_error(error));
        }
        let stop = Arc::new(AtomicBool::new(false));
        let loop_state = EventLoopState {
            receiver,
            daemon: daemon.clone(),
            config: self.config.clone(),
            self_info: self_info.clone(),
            host_name: host_name.clone(),
            self_id: self_info.client_id.clone(),
            callback,
            now_ms: Arc::clone(&self.now_ms),
            stop: Arc::clone(&stop),
        };
        let thread = match std::thread::Builder::new()
            .name("discovery-mdns-event".to_owned())
            .spawn(move || loop_state.run())
        {
            Ok(thread) => thread,
            Err(error) => {
                shutdown_daemon(&daemon);
                return Err(DiscoveryError::Network(error));
            }
        };
        info!(
            service_type = %self.config.service_type,
            client_id = %self_info.client_id,
            renew_ms = self.config.renew_interval.as_millis(),
            "mDNS 发现已启动"
        );
        self.running = Some(MdnsRunning {
            daemon,
            fullname,
            self_info,
            host_name,
            stop,
            thread: Some(thread),
        });
        Ok(())
    }

    /// 手动触发一次服务续约（刷新 TXT 中 `lastSeen` 并重新公告）。
    ///
    /// 未启动时为空操作；注册失败仅记录日志（对齐源吞掉异常）。
    pub fn trigger_heartbeat(&self) {
        let Some(running) = &self.running else {
            return;
        };
        let last_seen = (self.now_ms)();
        match build_service_info(
            &self.config,
            &running.self_info,
            &running.host_name,
            last_seen,
        ) {
            Ok(service) => {
                if let Err(error) = running.daemon.register(service) {
                    warn!(%error, "mDNS 手动心跳触发失败");
                } else {
                    debug!(client_id = %running.self_info.client_id, "mDNS 服务续约");
                }
            }
            Err(error) => warn!(%error, "mDNS 手动心跳触发失败"),
        }
    }

    /// 停止 Provider：停止事件线程、关闭守护进程（注销服务并发送 goodbye）。
    ///
    /// 可重复调用；未启动时为空操作。
    pub fn shutdown(&mut self) {
        let Some(mut running) = self.running.take() else {
            return;
        };
        running.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = running.thread.take() {
            let _ = thread.join();
        }
        shutdown_daemon(&running.daemon);
        info!(
            fullname = %running.fullname,
            client_id = %running.self_info.client_id,
            "mDNS 发现已停止"
        );
    }
}

impl Drop for MdnsProvider {
    /// Provider 被丢弃时停止事件线程与守护进程（未显式 shutdown 的兜底）。
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 事件线程运行期状态：浏览事件、续约所需信息与回调。
struct EventLoopState {
    /// mdns-sd 浏览事件接收端。
    receiver: Receiver<ServiceEvent>,
    /// 守护进程句柄（续约重新注册）。
    daemon: ServiceDaemon,
    /// mDNS 配置。
    config: MdnsProperties,
    /// 自身基础信息。
    self_info: PeerInfo,
    /// 主机名。
    host_name: String,
    /// 自身 clientId（过滤自身解析结果）。
    self_id: String,
    /// 对端事件回调。
    callback: Arc<dyn DiscoveryCallback>,
    /// 当前时间提供器。
    now_ms: NowMsFn,
    /// 停止标志。
    stop: Arc<AtomicBool>,
}

impl EventLoopState {
    /// 事件循环主体：阻塞等待浏览事件，按续约截止时间插入续约。
    fn run(self) {
        let mut next_renew = Instant::now() + self.config.renew_interval;
        loop {
            if self.stop.load(Ordering::SeqCst) {
                break;
            }
            let now = Instant::now();
            let wait = next_renew
                .saturating_duration_since(now)
                .min(EVENT_POLL_INTERVAL);
            match self.receiver.recv_timeout(wait) {
                Ok(ServiceEvent::ServiceResolved(resolved)) => self.handle_resolved(&resolved),
                Ok(ServiceEvent::ServiceRemoved(_service_type, fullname)) => {
                    let client_id = instance_name_unescaped(&fullname);
                    debug!(%client_id, "mDNS 服务移除");
                    self.callback.peer_lost(&client_id);
                }
                Ok(ServiceEvent::SearchStopped(_)) => break,
                // ServiceFound 由浏览器在后续自动解析，日志与源 `serviceAdded` 行为等价。
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            if self.stop.load(Ordering::SeqCst) {
                break;
            }
            if Instant::now() >= next_renew {
                self.renew();
                next_renew = Instant::now() + self.config.renew_interval;
            }
        }
        debug!("mDNS 事件线程退出");
    }

    /// 处理解析成功的服务：重建对端信息并过滤自身。
    ///
    /// 形参 `resolved`：mdns-sd 解析结果。
    fn handle_resolved(&self, resolved: &ResolvedService) {
        let peer = parse_txt_records(
            resolved.get_port(),
            resolved
                .get_properties()
                .iter()
                .map(|property| (property.key().to_owned(), property.val_str().to_owned())),
        );
        if peer.client_id == self.self_id {
            return;
        }
        debug!(
            client_id = %peer.client_id,
            client_name = %peer.client_name,
            ip = %peer.ip,
            port = peer.port,
            "mDNS 服务解析"
        );
        self.callback.peer_discovered(peer);
    }

    /// 执行一次周期续约：刷新 TXT 中 `lastSeen` 并重新注册（更新公告）。
    fn renew(&self) {
        let last_seen = (self.now_ms)();
        match build_service_info(&self.config, &self.self_info, &self.host_name, last_seen) {
            Ok(service) => {
                if let Err(error) = self.daemon.register(service)
                    && !self.stop.load(Ordering::SeqCst)
                {
                    warn!(%error, "mDNS 服务续约失败");
                }
            }
            Err(error) => {
                if !self.stop.load(Ordering::SeqCst) {
                    warn!(%error, "mDNS 服务续约失败");
                }
            }
        }
    }
}

/// 构建 DNS-SD 服务信息。
///
/// 形参 `config`：mDNS 配置（服务类型）；
/// 形参 `info`：自身对端信息（实例名取 `clientId`）；
/// 形参 `host_name`：本机 DNS 主机名；
/// 形参 `last_seen`：TXT 中的心跳时间。
///
/// 服务类型/实例名/主机名/TXT 不合法时返回 [`DiscoveryError::Config`]；自身 IP 非数值
/// 地址时不发布地址记录（TXT `ip` 仍原样保留）。
fn build_service_info(
    config: &MdnsProperties,
    info: &PeerInfo,
    host_name: &str,
    last_seen: i64,
) -> Result<ServiceInfo, DiscoveryError> {
    let addresses: Vec<IpAddr> = info.ip.parse::<IpAddr>().into_iter().collect();
    // mdns-sd 的 TXT 输入只接受 HashMap 或元组切片；BTreeMap 先转为有序元组切片，
    // 保证序列化顺序稳定（Golden/诊断可比）。
    let records: Vec<(String, String)> = build_txt_records(info, last_seen).into_iter().collect();
    ServiceInfo::new(
        &config.service_type,
        &info.client_id,
        host_name,
        addresses.as_slice(),
        info.port,
        records.as_slice(),
    )
    .map_err(|error| DiscoveryError::Config(format!("mDNS 服务信息无效: {error}")))
}

/// 在自身 IP 属于本机网卡时收敛 mDNS 到该网卡；否则保持全部网卡。
///
/// 形参 `daemon`：mdns-sd 守护进程；
/// 形参 `ip`：自身 IP 文本。
///
/// 关闭全部网卡成功后启用目标网卡失败时，先尽力恢复全部网卡并返回错误（源绑定具体地址
/// 失败会拒绝启动该 Provider），避免「零网卡静默不发现」；非数值/非本机地址仅告警并
/// 保持全部网卡（网卡能力差异见 parity）。
fn pin_interface(daemon: &ServiceDaemon, ip: &str) -> Result<(), DiscoveryError> {
    let Ok(address) = ip.parse::<IpAddr>() else {
        debug!(ip, "mDNS 自身 IP 非数值地址，使用全部网卡");
        return Ok(());
    };
    if !is_local_interface(address) {
        warn!(ip, "mDNS 自身 IP 不属于本机网卡，使用全部网卡");
        return Ok(());
    }
    if let Err(error) = daemon.disable_interface(IfKind::All) {
        warn!(%error, "mDNS 关闭全部网卡失败");
        return Ok(());
    }
    if let Err(error) = daemon.enable_interface(address) {
        // 源 jmDNS.create(具体地址) 失败会拒绝启动；恢复全部网卡后再返回错误，由调用方
        // 关闭守护进程回滚，避免留下零网卡状态。
        if let Err(restore_error) = daemon.enable_interface(IfKind::All) {
            warn!(%restore_error, "mDNS 恢复全部网卡失败");
        }
        return Err(network_error(error));
    }
    Ok(())
}

/// 判断地址是否属于本机任一网卡。
///
/// 形参 `address`：待判断的 IP 地址。
fn is_local_interface(address: IpAddr) -> bool {
    let interfaces = match <NetworkInterfaceInfo as NetworkInterfaceConfig>::show() {
        Ok(interfaces) => interfaces,
        Err(error) => {
            warn!(%error, "mDNS 枚举网络接口失败");
            return false;
        }
    };
    interfaces.iter().any(|interface| {
        interface.addr.iter().any(|addr| match (addr, address) {
            (Addr::V4(v4), IpAddr::V4(ip)) => v4.ip == ip,
            (Addr::V6(v6), IpAddr::V6(ip)) => v6.ip == ip,
            _ => false,
        })
    })
}

/// 关闭守护进程并等待 Shutdown 状态（最多 [`DAEMON_SHUTDOWN_TIMEOUT`]），错误仅记录日志。
///
/// 形参 `daemon`：mdns-sd 守护进程。
fn shutdown_daemon(daemon: &ServiceDaemon) {
    match daemon.shutdown() {
        Ok(status) => {
            if status.recv_timeout(DAEMON_SHUTDOWN_TIMEOUT).is_err() {
                debug!("mDNS 守护进程关闭状态等待超时");
            }
        }
        Err(error) => warn!(%error, "mDNS 守护进程关闭失败"),
    }
}

/// 将 mdns-sd 错误映射为网络错误（保留诊断文本）。
///
/// 形参 `error`：mdns-sd 错误。
fn network_error(error: mdns_sd::Error) -> DiscoveryError {
    DiscoveryError::Network(std::io::Error::other(format!("mDNS: {error}")))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::{Duration, Instant};

    use super::{
        MdnsProvider, build_txt_records, host_label, is_local_interface, parse_txt_records,
    };
    use crate::discovery::model::PeerInfo;
    use crate::discovery::{DiscoveryCallback, MdnsProperties};

    /// 构造全字段固定对端。
    fn full_peer() -> PeerInfo {
        PeerInfo::new(
            "client-1",
            "node-1",
            "192.168.1.10",
            9000,
            vec!["HP-LaserJet".to_owned(), "Canon-Pixma".to_owned()],
            1000,
            BTreeMap::from([("zone".to_owned(), "A".to_owned())]),
        )
    }

    /// TXT 构建：固定键齐全、printers 逗号连接、metadata 加 `txt_` 前缀、lastSeen 覆写。
    #[test]
    fn should_build_source_txt_records() {
        let records = build_txt_records(&full_peer(), 1_700_000_000_000);
        assert_eq!(
            records.get("clientId").map(String::as_str),
            Some("client-1")
        );
        assert_eq!(
            records.get("clientName").map(String::as_str),
            Some("node-1")
        );
        assert_eq!(records.get("ip").map(String::as_str), Some("192.168.1.10"));
        assert_eq!(
            records.get("printers").map(String::as_str),
            Some("HP-LaserJet,Canon-Pixma")
        );
        assert_eq!(
            records.get("lastSeen").map(String::as_str),
            Some("1700000000000")
        );
        assert_eq!(records.get("txt_zone").map(String::as_str), Some("A"));

        // 无打印机时不写 printers 键；metadata 为空时不写 txt_ 键。
        let bare = PeerInfo::new("c2", "", "", 1, Vec::new(), 5, BTreeMap::new());
        let records = build_txt_records(&bare, 5);
        assert!(!records.contains_key("printers"));
        assert_eq!(records.get("clientName").map(String::as_str), Some(""));
        assert_eq!(records.get("ip").map(String::as_str), Some(""));
        assert_eq!(records.get("lastSeen").map(String::as_str), Some("5"));
        assert_eq!(records.len(), 4);
    }

    /// TXT 解析：全部字段还原、printers 去空段、lastSeen 非法回退 0、仅 txt_ 进 metadata。
    #[test]
    fn should_parse_source_txt_records() {
        let peer = parse_txt_records(
            9000,
            [
                ("clientId".to_owned(), "client-1".to_owned()),
                ("clientName".to_owned(), "节点-1".to_owned()),
                ("ip".to_owned(), "192.168.1.10".to_owned()),
                ("printers".to_owned(), "HP,LaserJet,,PDF,".to_owned()),
                ("lastSeen".to_owned(), "1700000000000".to_owned()),
                ("txt_zone".to_owned(), "A".to_owned()),
                ("txt_".to_owned(), "空键保留".to_owned()),
                ("other".to_owned(), "忽略".to_owned()),
            ],
        );
        assert_eq!(peer.client_id, "client-1");
        assert_eq!(peer.client_name, "节点-1");
        assert_eq!(peer.ip, "192.168.1.10");
        assert_eq!(peer.port, 9000);
        assert_eq!(peer.printers, vec!["HP", "LaserJet", "PDF"]);
        assert_eq!(peer.last_seen, 1_700_000_000_000);
        assert_eq!(
            peer.metadata,
            BTreeMap::from([
                ("".to_owned(), "空键保留".to_owned()),
                ("zone".to_owned(), "A".to_owned()),
            ])
        );

        // lastSeen 缺失/空/非法均为 0；printers 为空串时不写入列表。
        for last_seen in [None, Some(String::new()), Some("soon".to_owned())] {
            let mut properties = vec![("printers".to_owned(), String::new())];
            if let Some(value) = last_seen {
                properties.push(("lastSeen".to_owned(), value));
            }
            let peer = parse_txt_records(1, properties);
            assert_eq!(peer.last_seen, 0);
            assert!(peer.printers.is_empty());
            assert_eq!(peer.client_id, "");
        }

        // DNS TXT 键大小写不敏感：固定键按任意大小写还原；metadata 前缀保持小写语义。
        let peer = parse_txt_records(
            7,
            [
                ("ClientId".to_owned(), "c9".to_owned()),
                ("CLIENTNAME".to_owned(), "节点".to_owned()),
                ("Ip".to_owned(), "10.0.0.9".to_owned()),
                ("LASTSEEN".to_owned(), "42".to_owned()),
                ("TXT_Zone".to_owned(), "忽略".to_owned()),
            ],
        );
        assert_eq!(peer.client_id, "c9");
        assert_eq!(peer.client_name, "节点");
        assert_eq!(peer.ip, "10.0.0.9");
        assert_eq!(peer.last_seen, 42);
        assert!(peer.metadata.is_empty());
    }

    /// 主机名清洗：仅 ASCII 字母数字与连字符、截断 63 字节、空标签回退。
    #[test]
    fn should_sanitize_host_label() {
        assert_eq!(host_label("PC-01"), "PC-01.local.");
        assert_eq!(host_label("图码通@PC 01"), "PC-01.local.");
        assert_eq!(host_label("---"), "optilabel.local.");
        assert_eq!(host_label(""), "optilabel.local.");
        let long = "a".repeat(100);
        let label = host_label(&long);
        assert_eq!(label.len(), "a".repeat(63).len() + ".local.".len());
        assert!(label.ends_with(".local."));
        assert_eq!(label.trim_end_matches(".local.").len(), 63);
    }

    /// 未启动时手动心跳为空操作（对齐源 MdnsProviderTest）。
    #[test]
    fn should_not_panic_when_trigger_heartbeat_before_start() {
        let provider = MdnsProvider::new(MdnsProperties {
            enabled: true,
            service_type: "_print-discovery._tcp.local.".to_owned(),
            renew_interval: Duration::from_secs(10),
        });
        provider.trigger_heartbeat();
        assert!(!provider.is_running());
    }

    /// 空 clientId 与服务类型非法在创建守护进程之前拒绝启动。
    #[test]
    fn should_reject_invalid_identity_and_service_type_before_network() {
        let mut provider = MdnsProvider::new(MdnsProperties {
            enabled: true,
            service_type: "_print-discovery._tcp.local.".to_owned(),
            renew_interval: Duration::from_secs(10),
        });
        let callback = Arc::new(RecordingCallback::default());
        let blank = PeerInfo::new("", "n", "127.0.0.1", 8080, vec![], 0, BTreeMap::new());
        assert!(provider.start(blank, callback.clone()).is_err());

        let mut provider = MdnsProvider::new(MdnsProperties {
            enabled: true,
            service_type: "not-a-service".to_owned(),
            renew_interval: Duration::from_secs(10),
        });
        let peer = PeerInfo::new("c1", "n", "127.0.0.1", 8080, vec![], 0, BTreeMap::new());
        assert!(provider.start(peer, callback).is_err());
        assert!(!provider.is_running());
    }

    /// 未启动的 Provider 停止为空操作且可重复调用。
    #[test]
    fn should_ignore_shutdown_before_start() {
        let mut provider = MdnsProvider::new(MdnsProperties {
            enabled: true,
            service_type: "_print-discovery._tcp.local.".to_owned(),
            renew_interval: Duration::from_secs(10),
        });
        provider.shutdown();
        provider.shutdown();
        assert!(!provider.is_running());
    }

    /// 网卡判定：回环地址属于本机，未指定地址（0.0.0.0）不属于。
    #[test]
    fn should_detect_local_interface_address() {
        assert!(is_local_interface(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert!(!is_local_interface(IpAddr::V4(Ipv4Addr::UNSPECIFIED)));
    }

    /// 真实 mDNS 冒烟：gated（`OL_DISCOVERY_MDNS_SMOKE=1`），环境不支持时输出 SKIP。
    #[test]
    fn should_discover_renew_and_remove_peer_when_mdns_smoke_enabled() {
        if std::env::var("OL_DISCOVERY_MDNS_SMOKE").as_deref() != Ok("1") {
            eprintln!("SKIP: 未设置 OL_DISCOVERY_MDNS_SMOKE=1（mDNS 真实网络冒烟）");
            return;
        }
        let suffix = format!("{}", std::process::id());
        let client_a = format!("mdns-smoke-a-{suffix}");
        let client_b = format!("mdns-smoke-b-{suffix}");
        let properties = MdnsProperties {
            enabled: true,
            service_type: "_print-discovery._tcp.local.".to_owned(),
            // 2 秒：绕过 mdns-sd 每网卡每秒最多一次组播公告的限流，保证停止前状态为
            // Announced（否则 goodbye 会被跳过），同时让续约断言在合理时间内完成。
            renew_interval: Duration::from_secs(2),
        };
        let callback_a = Arc::new(RecordingCallback::default());
        let callback_b = Arc::new(RecordingCallback::default());
        let mut provider_a = MdnsProvider::new(properties.clone());
        let mut provider_b = MdnsProvider::new(properties);
        let peer_a = PeerInfo::new(
            client_a.clone(),
            "smoke-a",
            "127.0.0.1",
            18080,
            vec!["P1".to_owned()],
            0,
            BTreeMap::new(),
        );
        let peer_b = PeerInfo::new(
            client_b.clone(),
            "smoke-b",
            "127.0.0.1",
            18081,
            vec!["P2".to_owned()],
            0,
            BTreeMap::new(),
        );
        if let Err(error) = provider_a.start(peer_a.clone(), callback_a.clone()) {
            eprintln!("SKIP: 无法启动 mDNS Provider A: {error}");
            return;
        }
        // 重复 start 为空操作。
        assert!(provider_a.start(peer_a, callback_a.clone()).is_ok());
        if let Err(error) = provider_b.start(peer_b, callback_b.clone()) {
            eprintln!("SKIP: 无法启动 mDNS Provider B: {error}");
            provider_a.shutdown();
            return;
        }
        if !callback_a.wait_discovered(&client_b, Duration::from_secs(10)) {
            eprintln!("SKIP: 本机 mDNS 组播不可用（A 未发现 B）");
            provider_a.shutdown();
            provider_b.shutdown();
            return;
        }
        assert!(
            callback_b.wait_discovered(&client_a, Duration::from_secs(10)),
            "B 应发现 A"
        );
        let first = callback_a
            .last_seen_of(&client_b)
            .expect("A 应记录 B 的 lastSeen");
        assert!(
            callback_a.wait_renewed(&client_b, first, Duration::from_secs(10)),
            "B 的周期续约应刷新 A 侧的 lastSeen"
        );

        // B 停止：发送 goodbye，A 应收到服务移除。
        provider_b.shutdown();
        assert!(
            callback_a.wait_lost(&client_b, Duration::from_secs(10)),
            "B 停止后 A 应收到下线"
        );
        provider_a.shutdown();
        assert!(!provider_a.is_running());
    }

    /// 记录回调：收集发现/下线事件，支持等待与 lastSeen 断言。
    #[derive(Default)]
    struct RecordingCallback {
        /// 已发现对端（按回调顺序）。
        discovered: Mutex<Vec<PeerInfo>>,
        /// 已下线 clientId。
        lost: Mutex<Vec<String>>,
    }

    impl RecordingCallback {
        /// 返回已记录的对端快照。
        fn discovered(&self) -> Vec<PeerInfo> {
            self.discovered
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        }

        /// 是否已发现指定 clientId。
        fn contains(&self, client_id: &str) -> bool {
            self.discovered()
                .iter()
                .any(|peer| peer.client_id == client_id)
        }

        /// 指定 clientId 最近一次记录的 lastSeen。
        fn last_seen_of(&self, client_id: &str) -> Option<i64> {
            self.discovered()
                .iter()
                .rev()
                .find(|peer| peer.client_id == client_id)
                .map(|peer| peer.last_seen)
        }

        /// 是否存在 lastSeen 大于给定值的记录。
        fn renewed_beyond(&self, client_id: &str, last_seen: i64) -> bool {
            self.discovered()
                .iter()
                .any(|peer| peer.client_id == client_id && peer.last_seen > last_seen)
        }

        /// 指定 clientId 是否已下线。
        fn was_lost(&self, client_id: &str) -> bool {
            self.lost
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .any(|lost| lost == client_id)
        }

        /// 等待发现指定 clientId（最多 `timeout`）。
        fn wait_discovered(&self, client_id: &str, timeout: Duration) -> bool {
            wait_until(timeout, || self.contains(client_id))
        }

        /// 等待出现更大的 lastSeen（周期续约生效）。
        fn wait_renewed(&self, client_id: &str, last_seen: i64, timeout: Duration) -> bool {
            wait_until(timeout, || self.renewed_beyond(client_id, last_seen))
        }

        /// 等待指定 clientId 下线。
        fn wait_lost(&self, client_id: &str, timeout: Duration) -> bool {
            wait_until(timeout, || self.was_lost(client_id))
        }
    }

    impl DiscoveryCallback for RecordingCallback {
        /// 记录发现的对端。
        ///
        /// 形参 `peer`：本次发现或更新的对端。
        fn peer_discovered(&self, peer: PeerInfo) {
            self.discovered
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(peer);
        }

        /// 记录下线的客户端标识。
        ///
        /// 形参 `client_id`：下线对端标识。
        fn peer_lost(&self, client_id: &str) {
            self.lost
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(client_id.to_owned());
        }
    }

    /// 轮询等待条件成立，超时返回最近一次结果。
    ///
    /// 形参 `timeout`：最长等待时间；
    /// 形参 `condition`：待满足条件。
    fn wait_until(timeout: Duration, condition: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if condition() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        condition()
    }
}
