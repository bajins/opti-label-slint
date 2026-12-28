//! 外部配置加载与内置默认值。
//!
//! 核心逻辑：配置分三层叠加——内置默认值 [`defaults`]、外部 `data/optilabel.yml`
//! 与启动参数（命令行端口、环境变量端口）。首次启动且外部文件缺失时生成带中文注释的
//! 模板 [`EXTERNAL_YML_TEMPLATE`]；外部文件存在时按「缺失键保留默认、未知键忽略、
//! 类型不符的叶子值忽略」的规则合并，单个坏键不会导致整份配置失效。服务器端口最终按
//! 命令行 > 环境变量 > yml > 内置默认的顺序解析。
//!
//! 设计意图：外部文件由用户手工编辑，加载必须尽力而为——目录创建、写入、读取、解析
//! 任一环节失败都回退默认值而非中断启动；已存在的文件永不被覆盖，避免抹掉用户修改。

use std::path::Path;

use serde_yaml::Value;

use crate::single_instance::resolve_server_port;

/// 内置默认服务器端口。
const DEFAULT_SERVER_PORT: u16 = 8080;

/// 服务器配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerConfig {
    /// HTTP 服务监听端口。
    pub port: u16,
}

/// 打印模块配置（对应外部 yml 的 `print` 分组）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrintConfig {
    /// 打印 DPI。
    pub print_dpi: u32,
    /// 是否使用 TTF 字体。
    pub fonts_use_ttf: bool,
    /// 字体目录路径。
    pub fonts_dir_path: String,
    /// 默认字体名称。
    pub fonts_default: String,
    /// 备选字体列表（逗号分隔的 TTF 文件名）。
    pub fonts_optional: String,
    /// 数据目录路径。
    pub datas_path: String,
    /// 数据文件名（空表示不启用多列模式）。
    pub datas_file_name: String,
    /// 是否启用多列打印。
    pub multicolumn_print: bool,
    /// 默认渲染模式。
    pub default_render_mode: String,
    /// 默认是否先将内容转为 PDF。
    pub default_content_to_pdf: bool,
    /// 默认模板格式。
    pub default_template_format: String,
    /// 默认是否将文字转为轮廓。
    pub default_text_to_outlines: bool,
    /// 默认是否嵌入字体子集。
    pub default_embed_subset: bool,
}

/// UDP 组播发现配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UdpDiscoveryConfig {
    /// 是否启用 UDP 组播发现。
    pub enabled: bool,
    /// 组播地址。
    pub multicast_group: String,
    /// 组播端口。
    pub multicast_port: u16,
    /// 心跳间隔（秒）。
    pub heartbeat_interval: u64,
    /// 组播 TTL。
    pub ttl: u32,
    /// 绑定的网络接口（空表示自动选择）。
    pub network_interface: String,
}

/// mDNS 发现配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MdnsDiscoveryConfig {
    /// 是否启用 mDNS 发现。
    pub enabled: bool,
    /// mDNS 服务类型。
    pub service_type: String,
    /// 服务续约间隔（秒），刷新 TXT 中的 `lastSeen`。
    pub renew_interval_seconds: u64,
}

/// Gossip 协议发现配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GossipDiscoveryConfig {
    /// 是否启用 Gossip 协议。
    pub enabled: bool,
    /// Gossip TCP 端口。
    pub tcp_port: u16,
    /// Gossip UDP 端口。
    pub udp_port: u16,
    /// 种子节点（逗号分隔的 `host:port`）。
    pub seed_nodes: String,
    /// 协议周期（秒）。
    pub protocol_period: u64,
    /// 每轮间接探测节点数。
    pub indirect_probes: u32,
    /// 可疑节点超时（秒）。
    pub suspect_timeout: u64,
}

/// 打印机发现模块配置（对应外部 yml 的 `discovery` 分组）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryConfig {
    /// 发现模块总开关。
    pub enabled: bool,
    /// 客户端标识（空表示自动生成）。
    pub client_id: String,
    /// 客户端名称（空表示使用主机名）。
    pub client_name: String,
    /// 发现服务端口（未配置时为 `None`）。
    pub port: Option<u16>,
    /// 对等节点超时（毫秒）。
    pub peer_timeout: u64,
    /// 过期节点清理间隔（毫秒）。
    pub evict_interval: u64,
    /// UDP 组播发现配置。
    pub udp: UdpDiscoveryConfig,
    /// mDNS 发现配置。
    pub mdns: MdnsDiscoveryConfig,
    /// Gossip 协议发现配置。
    pub gossip: GossipDiscoveryConfig,
}

/// 授权策略配置（对应外部 yml 的 `app.license` 分组）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LicenseConfig {
    /// 未激活状态下允许的试用天数。
    pub trial_days: i64,
    /// 授权剩余天数小于等于该值时显示临近到期倒计时。
    pub expiry_warning_days: i64,
    /// 授权剩余天数小于等于该值时倒计时转为危险色。
    pub expiry_danger_days: i64,
}

impl Default for LicenseConfig {
    /// 源项目 `app.license.*` 的默认值：试用 30 天、预警 30 天、危险 7 天。
    fn default() -> Self {
        Self {
            trial_days: 30,
            expiry_warning_days: 30,
            expiry_danger_days: 7,
        }
    }
}

/// 应用信息配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppConfig {
    /// 应用名称。
    pub name: String,
    /// 应用版本。
    pub version: String,
    /// 应用主页（空表示不展示链接）。
    pub homepage: String,
    /// 授权策略。
    pub license: LicenseConfig,
}

/// 应用完整配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// 服务器配置。
    pub server: ServerConfig,
    /// 打印模块配置。
    pub print: PrintConfig,
    /// 打印机发现模块配置。
    pub discovery: DiscoveryConfig,
    /// 应用信息配置。
    pub app: AppConfig,
}

/// 外部配置文件模板。
///
/// 内容与 [`defaults`] 完全一致，覆盖 `server.port`、全部 `print.*` 与 `discovery.*`
/// （含嵌套的 `udp`/`mdns`/`gossip`）键；键名使用 kebab-case，并附带中文注释。
/// 应用信息分组不写入模板，避免用户误改应用名称与版本；仅把外部可配的授权策略
/// `app.license` 纳入模板，键名与源项目一致。
pub const EXTERNAL_YML_TEMPLATE: &str = r#"# Opti-Label 外部配置文件。
# 首次启动时若本文件缺失会自动生成；已存在时不会覆盖，可放心手工修改。
# 未填写的键使用内置默认值，无法识别的键与类型不符的值会被忽略。
# 服务器端口优先级：命令行 > 环境变量 OPTILABEL_SERVER_PORT > 本文件 > 内置默认 8080。

server:
  # 服务监听端口
  port: 8080

# ==================== 打印模块配置 ====================
print:
  # 打印 DPI
  print-dpi: 300
  # 是否使用 TTF 字体
  fonts-use-ttf: true
  # 字体目录路径
  fonts-dir-path: data/fonts
  # 默认字体名称
  fonts-default: SimSun
  # 备选字体列表（逗号分隔的 TTF 文件名，可留空）
  fonts-optional:
  # 数据目录路径
  datas-path: datas
  # 数据文件名（留空不启用多列模式）
  datas-file-name:
  # 是否启用多列打印
  multicolumn-print: false
  # 默认渲染模式（vector/bitmap/vector_draw/raw/pdf 等）
  default-render-mode: vector
  # 默认是否先将内容转为 PDF（对 TEMPLATE/HTML 生效）
  default-content-to-pdf: true
  # 默认模板格式（xml/json/yaml）
  default-template-format: json
  # 默认是否将文字转为轮廓
  default-text-to-outlines: false
  # 默认是否嵌入字体子集
  default-embed-subset: false

# ==================== 打印机发现模块配置 ====================
discovery:
  # 是否启用发现模块（总开关）
  enabled: false
  # 客户端标识（留空自动生成）
  client-id:
  # 客户端名称（留空使用主机名）
  client-name:
  # 发现服务端口（留空自动选择）
  port:
  # 对等节点超时（毫秒）
  peer-timeout: 15000
  # 过期节点清理间隔（毫秒）
  evict-interval: 5000
  udp:
    # 是否启用 UDP 组播发现
    enabled: false
    # 组播地址
    multicast-group: 239.255.255.250
    # 组播端口
    multicast-port: 54321
    # 心跳间隔（秒）
    heartbeat-interval: 5
    # 组播 TTL
    ttl: 1
    # 绑定的网络接口（留空自动选择）
    network-interface:
  mdns:
    # 是否启用 mDNS 发现
    enabled: false
    # mDNS 服务类型
    service-type: "_print-discovery._tcp.local."
    # 服务续约间隔（秒，刷新 TXT 中的 lastSeen）
    renew-interval-seconds: 10
  gossip:
    # 是否启用 Gossip 协议
    enabled: false
    # Gossip TCP 端口
    tcp-port: 54322
    # Gossip UDP 端口
    udp-port: 54323
    # 种子节点（逗号分隔的 host:port，可留空）
    seed-nodes:
    # 协议周期（秒）
    protocol-period: 1
    # 间接探测节点数
    indirect-probes: 3
    # 可疑节点超时（秒）
    suspect-timeout: 5

# ==================== 应用授权配置 ====================
app:
  license:
    # 未激活试用天数（源 app.license.trial-days）
    trial-days: 30
    # 授权剩余天数小于等于该值显示临近到期倒计时
    expiry-warning-days: 30
    # 授权剩余天数小于等于该值倒计时转危险色
    expiry-danger-days: 7
"#;

/// 返回内置于程序中的规格默认配置。
///
/// 返回值：所有键均取默认值的完整配置。
pub fn defaults() -> Config {
    Config {
        server: ServerConfig {
            port: DEFAULT_SERVER_PORT,
        },
        print: PrintConfig {
            print_dpi: 300,
            fonts_use_ttf: true,
            fonts_dir_path: String::from("data/fonts"),
            fonts_default: String::from("SimSun"),
            fonts_optional: String::new(),
            datas_path: String::from("datas"),
            datas_file_name: String::new(),
            multicolumn_print: false,
            default_render_mode: String::from("vector"),
            default_content_to_pdf: true,
            default_template_format: String::from("json"),
            default_text_to_outlines: false,
            default_embed_subset: false,
        },
        discovery: DiscoveryConfig {
            enabled: false,
            client_id: String::new(),
            client_name: String::new(),
            port: None,
            peer_timeout: 15000,
            evict_interval: 5000,
            udp: UdpDiscoveryConfig {
                enabled: false,
                multicast_group: String::from("239.255.255.250"),
                multicast_port: 54321,
                heartbeat_interval: 5,
                ttl: 1,
                network_interface: String::new(),
            },
            mdns: MdnsDiscoveryConfig {
                enabled: false,
                service_type: String::from("_print-discovery._tcp.local."),
                renew_interval_seconds: 10,
            },
            gossip: GossipDiscoveryConfig {
                enabled: false,
                tcp_port: 54322,
                udp_port: 54323,
                seed_nodes: String::new(),
                protocol_period: 1,
                indirect_probes: 3,
                suspect_timeout: 5,
            },
        },
        app: AppConfig {
            name: String::from("图码通"),
            version: String::from("1.0.0"),
            homepage: String::new(),
            license: LicenseConfig::default(),
        },
    }
}

/// 加载应用配置。
///
/// 先尽力确保数据目录存在；外部 `optilabel.yml` 缺失时写入模板（写入失败继续用默认值），
/// 已存在时读取并合并到默认值且永不覆盖。最后按命令行 > 环境变量 > yml > 内置默认的
/// 顺序解析服务器端口。
///
/// 形参 `data_dir`：数据目录（通常为 `./data`），外部文件位于其下；
/// 形参 `cli_port`：命令行显式指定的端口；
/// 形参 `env_port`：环境变量 `OPTILABEL_SERVER_PORT` 的原始文本。
///
/// 返回值：合并后的完整配置；任何读取或解析异常都回退内置默认值。
pub fn load_config(data_dir: &Path, cli_port: Option<u16>, env_port: Option<&str>) -> Config {
    // 尽力创建数据目录；失败不阻断，后续读写按文件缺失处理。
    let _ = std::fs::create_dir_all(data_dir);
    let path = data_dir.join("optilabel.yml");

    // 外部文件缺失时生成模板；写入失败同样不阻断，读取失败会回退默认值。
    if !path.exists() {
        let _ = std::fs::write(&path, EXTERNAL_YML_TEMPLATE);
    }

    let document = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_yaml::from_str::<Value>(&text).ok());

    let mut config = defaults();
    let yml_port = match document {
        Some(root) => {
            merge_from_yaml(&root, &mut config);
            server_port_from_yaml(&root)
        }
        None => None,
    };

    config.server.port = resolve_server_port(cli_port, env_port, yml_port, DEFAULT_SERVER_PORT);
    config
}

/// 将 YAML 文档中的已知键合并进配置。
///
/// 缺失键、未知键、类型不符或越界的叶子值均被忽略，目标字段保持原值；
/// 分组本身不是映射时整组忽略。
///
/// 形参 `root`：整份 YAML 文档；
/// 形参 `config`：已载入默认值的配置，命中键时被覆盖。
fn merge_from_yaml(root: &Value, config: &mut Config) {
    if let Some(server) = child(root, "server") {
        apply_unsigned(server, "port", &mut config.server.port);
    }

    if let Some(print) = child(root, "print") {
        apply_unsigned(print, "print-dpi", &mut config.print.print_dpi);
        apply_bool(print, "fonts-use-ttf", &mut config.print.fonts_use_ttf);
        apply_string(print, "fonts-dir-path", &mut config.print.fonts_dir_path);
        apply_string(print, "fonts-default", &mut config.print.fonts_default);
        apply_string(print, "fonts-optional", &mut config.print.fonts_optional);
        apply_string(print, "datas-path", &mut config.print.datas_path);
        apply_string(print, "datas-file-name", &mut config.print.datas_file_name);
        apply_bool(
            print,
            "multicolumn-print",
            &mut config.print.multicolumn_print,
        );
        apply_string(
            print,
            "default-render-mode",
            &mut config.print.default_render_mode,
        );
        apply_bool(
            print,
            "default-content-to-pdf",
            &mut config.print.default_content_to_pdf,
        );
        apply_string(
            print,
            "default-template-format",
            &mut config.print.default_template_format,
        );
        apply_bool(
            print,
            "default-text-to-outlines",
            &mut config.print.default_text_to_outlines,
        );
        apply_bool(
            print,
            "default-embed-subset",
            &mut config.print.default_embed_subset,
        );
    }

    if let Some(app) = child(root, "app")
        && let Some(license) = child(app, "license")
    {
        apply_i64(license, "trial-days", &mut config.app.license.trial_days);
        apply_i64(
            license,
            "expiry-warning-days",
            &mut config.app.license.expiry_warning_days,
        );
        apply_i64(
            license,
            "expiry-danger-days",
            &mut config.app.license.expiry_danger_days,
        );
    }

    if let Some(discovery) = child(root, "discovery") {
        apply_bool(discovery, "enabled", &mut config.discovery.enabled);
        apply_string(discovery, "client-id", &mut config.discovery.client_id);
        apply_string(discovery, "client-name", &mut config.discovery.client_name);
        apply_optional_port(discovery, "port", &mut config.discovery.port);
        apply_unsigned(
            discovery,
            "peer-timeout",
            &mut config.discovery.peer_timeout,
        );
        apply_unsigned(
            discovery,
            "evict-interval",
            &mut config.discovery.evict_interval,
        );

        if let Some(udp) = child(discovery, "udp") {
            apply_bool(udp, "enabled", &mut config.discovery.udp.enabled);
            apply_string(
                udp,
                "multicast-group",
                &mut config.discovery.udp.multicast_group,
            );
            apply_unsigned(
                udp,
                "multicast-port",
                &mut config.discovery.udp.multicast_port,
            );
            apply_unsigned(
                udp,
                "heartbeat-interval",
                &mut config.discovery.udp.heartbeat_interval,
            );
            apply_unsigned(udp, "ttl", &mut config.discovery.udp.ttl);
            apply_string(
                udp,
                "network-interface",
                &mut config.discovery.udp.network_interface,
            );
        }

        if let Some(mdns) = child(discovery, "mdns") {
            apply_bool(mdns, "enabled", &mut config.discovery.mdns.enabled);
            apply_string(
                mdns,
                "service-type",
                &mut config.discovery.mdns.service_type,
            );
            apply_unsigned(
                mdns,
                "renew-interval-seconds",
                &mut config.discovery.mdns.renew_interval_seconds,
            );
        }

        if let Some(gossip) = child(discovery, "gossip") {
            apply_bool(gossip, "enabled", &mut config.discovery.gossip.enabled);
            apply_unsigned(gossip, "tcp-port", &mut config.discovery.gossip.tcp_port);
            apply_unsigned(gossip, "udp-port", &mut config.discovery.gossip.udp_port);
            apply_string(
                gossip,
                "seed-nodes",
                &mut config.discovery.gossip.seed_nodes,
            );
            apply_unsigned(
                gossip,
                "protocol-period",
                &mut config.discovery.gossip.protocol_period,
            );
            apply_unsigned(
                gossip,
                "indirect-probes",
                &mut config.discovery.gossip.indirect_probes,
            );
            apply_unsigned(
                gossip,
                "suspect-timeout",
                &mut config.discovery.gossip.suspect_timeout,
            );
        }
    }

    if let Some(app) = child(root, "app") {
        apply_string(app, "name", &mut config.app.name);
        apply_string(app, "version", &mut config.app.version);
        apply_string(app, "homepage", &mut config.app.homepage);
    }
}

/// 读取 YAML 映射中的子分组。
///
/// 形参 `value`：父级 YAML 值；
/// 形参 `key`：子分组键名。
///
/// 返回值：键存在且值为映射时返回该子映射，否则返回 `None`。
fn child<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value.get(key).filter(|child| child.is_mapping())
}

/// 当 YAML 键存在且为布尔值时覆盖目标字段。
///
/// 形参 `value`：当前层级的 YAML 映射；
/// 形参 `key`：kebab-case 键名；
/// 形参 `target`：待覆盖的布尔字段。
fn apply_bool(value: &Value, key: &str, target: &mut bool) {
    if let Some(Value::Bool(flag)) = value.get(key) {
        *target = *flag;
    }
}

/// 当 YAML 键存在且为字符串时覆盖目标字段。
///
/// 形参 `value`：当前层级的 YAML 映射；
/// 形参 `key`：kebab-case 键名；
/// 形参 `target`：待覆盖的字符串字段。
fn apply_string(value: &Value, key: &str, target: &mut String) {
    if let Some(Value::String(text)) = value.get(key) {
        target.clone_from(text);
    }
}

/// 当 YAML 键存在且为非负整数并能换算为目标类型时覆盖目标字段。
///
/// 形参 `value`：当前层级的 YAML 映射；
/// 形参 `key`：kebab-case 键名；
/// 形参 `target`：待覆盖的无符号整数字段。
fn apply_unsigned<T>(value: &Value, key: &str, target: &mut T)
where
    T: TryFrom<u64>,
{
    if let Some(number) = value.get(key).and_then(Value::as_u64)
        && let Ok(converted) = T::try_from(number)
    {
        *target = converted;
    }
}

/// 当 YAML 键存在且为 64 位整数时覆盖目标字段。
///
/// 形参 `value`：当前层级的 YAML 映射；
/// 形参 `key`：kebab-case 键名；
/// 形参 `target`：待覆盖的有符号整数字段。
fn apply_i64(value: &Value, key: &str, target: &mut i64) {
    if let Some(number) = value.get(key).and_then(Value::as_i64) {
        *target = number;
    }
}

/// 当 YAML 键存在且为可换算为 `u16` 的非负整数时覆盖可选端口字段。
///
/// 键缺失、值为 `null`、类型不符或超出端口范围时保持原值（默认 `None`）。
///
/// 形参 `value`：当前层级的 YAML 映射；
/// 形参 `key`：kebab-case 键名；
/// 形参 `target`：待覆盖的可选端口字段。
fn apply_optional_port(value: &Value, key: &str, target: &mut Option<u16>) {
    if let Some(number) = value.get(key).and_then(Value::as_u64) {
        *target = u16::try_from(number).ok();
    }
}

/// 从 YAML 文档读取 `server.port` 作为端口候选值。
///
/// 接受整数与数值字符串两种写法；缺失、其它类型或无法解析为 `i64` 时返回 `None`，
/// 由端口优先级解析继续回退。
///
/// 形参 `root`：整份 YAML 文档。
///
/// 返回值：解析出的端口候选值。
fn server_port_from_yaml(root: &Value) -> Option<i64> {
    let port = child(root, "server")?.get("port")?;
    match port {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => text.parse::<i64>().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{EXTERNAL_YML_TEMPLATE, defaults, load_config};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// 测试目录自增序号，与进程号组合保证并行测试互不干扰。
    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// 创建本测试独占的临时目录。
    ///
    /// 返回值：新建的目录路径（`%TEMP%/ol-config-<pid>-<seq>`）。
    fn temp_dir() -> PathBuf {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("ol-config-{}-{sequence}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 尽力清理临时目录，避免污染系统临时目录。
    ///
    /// 形参 `dir`：待删除的目录路径。
    fn remove_temp_dir(dir: &Path) {
        let _ = fs::remove_dir_all(dir);
    }

    /// 在数据目录下写入指定内容的 `optilabel.yml`。
    ///
    /// 形参 `data_dir`：数据目录路径；
    /// 形参 `content`：yml 文件内容。
    fn write_yml(data_dir: &Path, content: &str) {
        fs::create_dir_all(data_dir).unwrap();
        fs::write(data_dir.join("optilabel.yml"), content).unwrap();
    }

    #[test]
    fn should_have_spec_defaults() {
        let config = defaults();

        assert_eq!(config.server.port, 8080);

        assert_eq!(config.print.print_dpi, 300);
        assert!(config.print.fonts_use_ttf);
        assert_eq!(config.print.fonts_dir_path, "data/fonts");
        assert_eq!(config.print.fonts_default, "SimSun");
        assert_eq!(config.print.fonts_optional, "");
        assert_eq!(config.print.datas_path, "datas");
        assert_eq!(config.print.datas_file_name, "");
        assert!(!config.print.multicolumn_print);
        assert_eq!(config.print.default_render_mode, "vector");
        assert!(config.print.default_content_to_pdf);
        assert_eq!(config.print.default_template_format, "json");
        assert!(!config.print.default_text_to_outlines);
        assert!(!config.print.default_embed_subset);

        assert!(!config.discovery.enabled);
        assert_eq!(config.discovery.client_id, "");
        assert_eq!(config.discovery.client_name, "");
        assert!(config.discovery.port.is_none());
        assert_eq!(config.discovery.peer_timeout, 15000);
        assert_eq!(config.discovery.evict_interval, 5000);

        assert!(!config.discovery.udp.enabled);
        assert_eq!(config.discovery.udp.multicast_group, "239.255.255.250");
        assert_eq!(config.discovery.udp.multicast_port, 54321);
        assert_eq!(config.discovery.udp.heartbeat_interval, 5);
        assert_eq!(config.discovery.udp.ttl, 1);
        assert_eq!(config.discovery.udp.network_interface, "");

        assert!(!config.discovery.mdns.enabled);
        assert_eq!(
            config.discovery.mdns.service_type,
            "_print-discovery._tcp.local."
        );
        assert_eq!(config.discovery.mdns.renew_interval_seconds, 10);

        assert!(!config.discovery.gossip.enabled);
        assert_eq!(config.discovery.gossip.tcp_port, 54322);
        assert_eq!(config.discovery.gossip.udp_port, 54323);
        assert_eq!(config.discovery.gossip.seed_nodes, "");
        assert_eq!(config.discovery.gossip.protocol_period, 1);
        assert_eq!(config.discovery.gossip.indirect_probes, 3);
        assert_eq!(config.discovery.gossip.suspect_timeout, 5);

        assert_eq!(config.app.name, "图码通");
        assert_eq!(config.app.version, "1.0.0");
        assert_eq!(config.app.homepage, "");
        assert_eq!(config.app.license.trial_days, 30);
        assert_eq!(config.app.license.expiry_warning_days, 30);
        assert_eq!(config.app.license.expiry_danger_days, 7);
    }

    #[test]
    fn should_generate_template_once_and_not_overwrite() {
        let dir = temp_dir();
        let data_dir = dir.join("data");

        // 空目录首次加载：自动生成模板，模板值与默认值完全一致。
        let config = load_config(&data_dir, None, None);
        assert_eq!(config, defaults());

        let path = data_dir.join("optilabel.yml");
        let template = fs::read_to_string(&path).unwrap();
        assert_eq!(template, EXTERNAL_YML_TEMPLATE);

        // 模板必须覆盖全部可配置分组与关键键。
        for key in [
            "server:",
            "print:",
            "print-dpi: 300",
            "fonts-dir-path: data/fonts",
            "discovery:",
            "peer-timeout: 15000",
            "evict-interval: 5000",
            "udp:",
            "multicast-group: 239.255.255.250",
            "mdns:",
            "service-type: \"_print-discovery._tcp.local.\"",
            "renew-interval-seconds: 10",
            "gossip:",
            "tcp-port: 54322",
            "udp-port: 54323",
        ] {
            assert!(template.contains(key), "模板缺少键: {key}");
        }
        // 模板不包含应用名称/版本分组，但包含外部可配的 app.license 授权策略。
        assert!(!template.contains("name: 图码通"));
        for key in [
            "app:",
            "license:",
            "trial-days: 30",
            "expiry-warning-days: 30",
            "expiry-danger-days: 7",
        ] {
            assert!(template.contains(key), "模板缺少授权键: {key}");
        }

        // 改写端口后再加载：读取到新端口，且已存在文件不被覆盖。
        let edited = template.replace("port: 8080", "port: 9999");
        assert_ne!(edited, template);
        fs::write(&path, &edited).unwrap();

        let config = load_config(&data_dir, None, None);
        assert_eq!(config.server.port, 9999);
        assert_eq!(fs::read_to_string(&path).unwrap(), edited);

        remove_temp_dir(&dir);
    }

    #[test]
    fn should_apply_port_precedence() {
        let dir = temp_dir();
        let data_dir = dir.join("data");

        // 先以默认模板初始化，再把 yml 端口改写为 9999。
        load_config(&data_dir, None, None);
        let path = data_dir.join("optilabel.yml");
        let template = fs::read_to_string(&path).unwrap();
        fs::write(&path, template.replace("port: 8080", "port: 9999")).unwrap();

        // 命令行 > 环境变量 > yml。
        assert_eq!(
            load_config(&data_dir, Some(9001), Some("9002")).server.port,
            9001
        );
        // 环境变量 > yml。
        assert_eq!(load_config(&data_dir, None, Some("9002")).server.port, 9002);
        // 仅 yml。
        assert_eq!(load_config(&data_dir, None, None).server.port, 9999);

        // yml 中的数值字符串端口同样生效。
        write_yml(&data_dir, "server:\n  port: \"7777\"\n");
        assert_eq!(load_config(&data_dir, None, None).server.port, 7777);

        // yml 端口非法或缺失时回退内置默认值。
        write_yml(&data_dir, "server:\n  port: abc\n");
        assert_eq!(load_config(&data_dir, None, None).server.port, 8080);
        write_yml(&data_dir, "print:\n  print-dpi: 200\n");
        assert_eq!(load_config(&data_dir, None, None).server.port, 8080);

        remove_temp_dir(&dir);
    }

    #[test]
    fn should_ignore_unknown_keys_in_yml() {
        let dir = temp_dir();
        let data_dir = dir.join("data");
        let content = r#"unknown-top: [1, 2, 3]
server:
  port: 9999
  unknown-server: true
print:
  fonts-default: FangSong
  unknown-print:
    nested: value
discovery:
  peer-timeout: 12000
  unknown-discovery: x
  udp:
    multicast-port: 60000
    unknown-udp: x
"#;
        write_yml(&data_dir, content);

        let config = load_config(&data_dir, None, None);

        // 已知键正常生效，未知键被忽略。
        assert_eq!(config.server.port, 9999);
        assert_eq!(config.print.fonts_default, "FangSong");
        assert_eq!(config.discovery.peer_timeout, 12000);
        assert_eq!(config.discovery.udp.multicast_port, 60000);
        // 其余默认值不受影响。
        assert_eq!(config.print.print_dpi, 300);
        assert_eq!(config.discovery.evict_interval, 5000);
        assert_eq!(config.discovery.udp.ttl, 1);
        // 已存在文件不被覆盖。
        assert_eq!(
            fs::read_to_string(data_dir.join("optilabel.yml")).unwrap(),
            content
        );

        remove_temp_dir(&dir);
    }

    #[test]
    fn should_apply_license_policy_from_yml() {
        let dir = temp_dir();
        let data_dir = dir.join("data");
        write_yml(
            &data_dir,
            "app:\n  license:\n    trial-days: 7\n    expiry-warning-days: 12\n    expiry-danger-days: 3\n",
        );

        let config = load_config(&data_dir, None, None);
        assert_eq!(config.app.license.trial_days, 7);
        assert_eq!(config.app.license.expiry_warning_days, 12);
        assert_eq!(config.app.license.expiry_danger_days, 3);
        // 应用名称/版本不通过外部文件覆盖。
        assert_eq!(config.app.name, "图码通");
        assert_eq!(config.app.version, "1.0.0");

        remove_temp_dir(&dir);
    }

    #[test]
    fn should_apply_mdns_renew_interval_from_yml() {
        let dir = temp_dir();
        let data_dir = dir.join("data");
        write_yml(
            &data_dir,
            "discovery:\n  mdns:\n    renew-interval-seconds: 3\n",
        );

        let config = load_config(&data_dir, None, None);

        // 显式配置覆盖默认 10 秒；同文件的其它默认值不变。
        assert_eq!(config.discovery.mdns.renew_interval_seconds, 3);
        assert!(!config.discovery.mdns.enabled);
        assert_eq!(
            config.discovery.mdns.service_type,
            "_print-discovery._tcp.local."
        );

        // 类型不符时保留默认值。
        write_yml(
            &data_dir,
            "discovery:\n  mdns:\n    renew-interval-seconds: soon\n",
        );
        assert_eq!(
            load_config(&data_dir, None, None)
                .discovery
                .mdns
                .renew_interval_seconds,
            10
        );

        remove_temp_dir(&dir);
    }

    #[test]
    fn should_keep_default_for_wrong_typed_leaf() {
        let dir = temp_dir();
        let data_dir = dir.join("data");
        let content = r#"server:
  port: [8080]
print:
  print-dpi: abc
  fonts-default: FangSong
  default-content-to-pdf: "true"
discovery:
  enabled: yes-please
  port: text
  udp:
    multicast-port: 70000
  mdns:
    service-type: 123
"#;
        write_yml(&data_dir, content);

        let config = load_config(&data_dir, None, None);

        // 类型不符或越界的叶子键保留默认值。
        assert_eq!(config.server.port, 8080);
        assert_eq!(config.print.print_dpi, 300);
        assert!(config.print.default_content_to_pdf);
        assert!(!config.discovery.enabled);
        assert!(config.discovery.port.is_none());
        assert_eq!(config.discovery.udp.multicast_port, 54321);
        assert_eq!(
            config.discovery.mdns.service_type,
            "_print-discovery._tcp.local."
        );
        // 同文件中的合法键仍然生效。
        assert_eq!(config.print.fonts_default, "FangSong");

        remove_temp_dir(&dir);
    }

    #[test]
    fn should_fall_back_to_defaults_on_invalid_yaml() {
        let dir = temp_dir();
        let data_dir = dir.join("data");
        // 未闭合的流式集合：整份文档无法解析。
        let content = "server: [8080\nprint: {";
        write_yml(&data_dir, content);

        let config = load_config(&data_dir, None, None);

        assert_eq!(config, defaults());
        // 解析失败同样不覆盖用户文件。
        assert_eq!(
            fs::read_to_string(data_dir.join("optilabel.yml")).unwrap(),
            content
        );

        remove_temp_dir(&dir);
    }
}
