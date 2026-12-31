//! 领域模型：用户角色、窗口关闭行为、可空文本归一、OCR 引擎与模型档位枚举、
//! 用户实体、打印工具类型与打印模板实体/选项、配置域实体（经 [`label`] 导出）与
//! OCR 识别域模型（经 [`ocr`] 导出）。

use std::fmt;

use crate::javacompat::str::java_trim;

pub mod label;
pub mod ocr;
pub use label::*;
pub use ocr::*;

/// 未登录或系统内部写入审计列时使用的操作人标识。
pub const SYSTEM_ACTOR: &str = "system";

/// 可空文本归一：仅零长度空串转为 `None`，其余内容原样保留（不 trim）。
///
/// 形参 `value`：待归一的文本。
pub fn normalize_empty_text(value: &str) -> Option<String> {
    if value.is_empty() {
        None
    } else {
        Some(value.to_owned())
    }
}

/// 可空备注归一：按 Java `String.trim` 语义去除首尾控制/空格后，零长度转为 `None`。
///
/// 形参 `value`：待归一的文本。
pub fn normalize_trimmed_text(value: &str) -> Option<String> {
    let trimmed = java_trim(value);
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// 用户角色，存储值使用枚举名称 `ADMIN`/`OPERATOR`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// 管理员，拥有系统全部权限。
    Admin,
    /// 操作员，仅可使用标签打印与识别功能。
    Operator,
}

impl Role {
    /// 返回存储用的枚举名称。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Admin => "ADMIN",
            Self::Operator => "OPERATOR",
        }
    }

    /// 解析存储的枚举名称；兼容首尾空白与大小写差异。
    ///
    /// 形参 `s`：配置或数据库中的角色文本。
    pub fn parse(s: &str) -> Option<Role> {
        match s.trim().to_ascii_uppercase().as_str() {
            "ADMIN" => Some(Self::Admin),
            "OPERATOR" => Some(Self::Operator),
            _ => None,
        }
    }
}

/// 窗口点击关闭按钮时的行为；三态语义由 [`close_action_from_key`] 承载。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseAction {
    /// 隐藏窗口放入系统托盘，程序驻留后台。
    HideToTray,
    /// 结束并退出程序。
    Exit,
}

impl CloseAction {
    /// 返回存储用的枚举名称。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::HideToTray => "HIDE_TO_TRAY",
            Self::Exit => "EXIT",
        }
    }
}

/// 将配置值容错解析为关闭行为。
///
/// 与二态枚举不同，未配置或非法值返回 `None`，表示「首次需要询问」，
/// 由调用方决定是否弹窗让用户选择。
///
/// 形参 `s`：`window.close.action` 的存储值，可为 `None`。
pub fn close_action_from_key(s: Option<&str>) -> Option<CloseAction> {
    match s?.trim().to_ascii_uppercase().as_str() {
        "HIDE_TO_TRAY" => Some(CloseAction::HideToTray),
        "EXIT" => Some(CloseAction::Exit),
        _ => None,
    }
}

/// OCR 识别引擎类型；存储值为枚举名称 `RUSTPADDLEOCR`/`ONEOCR`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OcrEngineType {
    /// rust-paddle-ocr 引擎，支持 V6 系列模型档位（首次启动默认）。
    #[default]
    RustPaddleOcr,
    /// Windows 11 内置 OCR 引擎。
    OneOcr,
}

impl OcrEngineType {
    /// 所有引擎类型，按声明顺序排列。
    pub const ALL: [Self; 2] = [Self::RustPaddleOcr, Self::OneOcr];

    /// 返回存储用的枚举名称。
    pub fn as_key(&self) -> &'static str {
        match self {
            Self::RustPaddleOcr => "RUSTPADDLEOCR",
            Self::OneOcr => "ONEOCR",
        }
    }

    /// 容错解析引擎类型：去空白并转 ASCII 大写后匹配，空或非法值回退默认 `RustPaddleOcr`。
    ///
    /// 形参 `key`：配置中的引擎存储值，可为 `None`。
    pub fn from_key(key: Option<&str>) -> Self {
        match key
            .map(|value| java_trim(value).to_ascii_uppercase())
            .as_deref()
        {
            Some("RUSTPADDLEOCR") => Self::RustPaddleOcr,
            Some("ONEOCR") => Self::OneOcr,
            _ => Self::RustPaddleOcr,
        }
    }

    /// 返回界面展示名称。
    pub fn display_name(&self) -> &'static str {
        match self {
            Self::RustPaddleOcr => "PaddleOCR",
            Self::OneOcr => "OneOCR",
        }
    }

    /// 返回当前引擎支持的模型档位集合。
    pub fn supported_tiers(&self) -> &'static [ModelTier] {
        match self {
            Self::RustPaddleOcr => &[ModelTier::V6Tiny, ModelTier::V6Small, ModelTier::V6Medium],
            Self::OneOcr => &[ModelTier::SnippingTool, ModelTier::Photos],
        }
    }

    /// 返回当前引擎的默认模型档位。
    pub fn default_tier(&self) -> ModelTier {
        match self {
            Self::RustPaddleOcr => ModelTier::V6Small,
            Self::OneOcr => ModelTier::SnippingTool,
        }
    }
}

/// OCR 模型档位（PaddleOCR 模型级别或 OneOCR 组件来源）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ModelTier {
    /// 轻量 V6 档位。
    V6Tiny,
    /// 平衡 V6 档位（默认）。
    #[default]
    V6Small,
    /// 精准 V6 档位。
    V6Medium,
    /// Windows 11 截图工具组件来源。
    SnippingTool,
    /// Windows 11 照片应用组件来源。
    Photos,
}

impl ModelTier {
    /// 所有档位，按声明顺序排列。
    pub const ALL: [Self; 5] = [
        Self::V6Tiny,
        Self::V6Small,
        Self::V6Medium,
        Self::SnippingTool,
        Self::Photos,
    ];

    /// 返回存储用的枚举名称（非显示名）。
    pub fn as_key(&self) -> &'static str {
        match self {
            Self::V6Tiny => "V6_TINY",
            Self::V6Small => "V6_SMALL",
            Self::V6Medium => "V6_MEDIUM",
            Self::SnippingTool => "SNIPPINGTOOL",
            Self::Photos => "PHOTOS",
        }
    }

    /// 容错解析档位：去空白并转 ASCII 大写后匹配，空或非法值回退默认 `V6Small`。
    ///
    /// 形参 `key`：配置中的档位存储值，可为 `None`。
    pub fn from_key(key: Option<&str>) -> Self {
        match key
            .map(|value| java_trim(value).to_ascii_uppercase())
            .as_deref()
        {
            Some("V6_TINY") => Self::V6Tiny,
            Some("V6_SMALL") => Self::V6Small,
            Some("V6_MEDIUM") => Self::V6Medium,
            Some("SNIPPINGTOOL") => Self::SnippingTool,
            Some("PHOTOS") => Self::Photos,
            _ => Self::V6Small,
        }
    }

    /// 返回界面展示名称。
    pub fn display_name(&self) -> &'static str {
        match self {
            Self::V6Tiny => "V6_TINY（轻量）",
            Self::V6Small => "V6_SMALL（平衡）",
            Self::V6Medium => "V6_MEDIUM（精准）",
            Self::SnippingTool => "SnippingTool",
            Self::Photos => "Photos",
        }
    }

    /// 返回 OneOCR 原生文件目录名；仅 OneOCR 专属档位有目录名。
    pub fn oneocr_dir_name(&self) -> Option<&'static str> {
        match self {
            Self::SnippingTool => Some("SnippingTool"),
            Self::Photos => Some("Photos"),
            _ => None,
        }
    }
}

/// 用户实体，字段取自 `users` 表（审计时间列用于界面展示）。
#[derive(Clone, PartialEq, Eq)]
pub struct User {
    /// 自增主键。
    pub id: i64,
    /// 登录用户名，全局唯一。
    pub username: String,
    /// BCrypt 密码哈希。
    pub password_hash: String,
    /// 用户角色。
    pub role: Role,
    /// 是否启用；禁用账户无法通过认证。
    pub enabled: bool,
    /// 最近一次登录时间，未登录过为 `None`。
    pub login_time: Option<String>,
    /// 创建时间（审计列）。
    pub created_at: String,
    /// 更新时间（审计列）。
    pub updated_at: String,
    /// 备注。
    pub remark: Option<String>,
    /// 创建人（审计列）。
    pub created_by: String,
    /// 更新人（审计列）。
    pub updated_by: String,
}

/// 手写调试输出：密码哈希属于敏感凭据，固定以 `<redacted>` 代替。
impl fmt::Debug for User {
    /// 格式化用户实体，其余字段保持常规调试输出。
    ///
    /// 形参 `self`：待格式化的用户实体；
    /// 形参 `f`：调试格式化器。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("User")
            .field("id", &self.id)
            .field("username", &self.username)
            .field("password_hash", &"<redacted>")
            .field("role", &self.role)
            .field("enabled", &self.enabled)
            .field("login_time", &self.login_time)
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .field("remark", &self.remark)
            .field("created_by", &self.created_by)
            .field("updated_by", &self.updated_by)
            .finish()
    }
}

/// 打印工具类型；存储值与界面后缀均使用枚举名（如 `OPTI_LABEL`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PrtToolType {
    /// OptiLabel 自研标签打印引擎。
    OptiLabel,
    /// Bartender 打印工具。
    Bartender,
    /// CodeSoft 打印工具。
    CodeSoft,
    /// ZPL 指令打印工具。
    Zpl,
    /// TSPL 指令打印工具。
    Tspl,
    /// EPL 指令打印工具。
    Epl,
    /// ESC/POS 热敏小票指令打印工具。
    EscPos,
}

impl PrtToolType {
    /// 全部工具类型，按编码升序排列。
    pub const ALL: [Self; 7] = [
        Self::OptiLabel,
        Self::Bartender,
        Self::CodeSoft,
        Self::Zpl,
        Self::Tspl,
        Self::Epl,
        Self::EscPos,
    ];

    /// 返回工具类型编码（1..7，与源项目 `PrtToolType` 编码一致）。
    pub fn code(self) -> i32 {
        match self {
            Self::OptiLabel => 1,
            Self::Bartender => 2,
            Self::CodeSoft => 3,
            Self::Zpl => 4,
            Self::Tspl => 5,
            Self::Epl => 6,
            Self::EscPos => 7,
        }
    }

    /// 按编码解析工具类型；无匹配值返回 `None`。
    ///
    /// 形参 `code`：工具类型编码。
    pub fn from_code(code: i32) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|tool_type| tool_type.code() == code)
    }

    /// 按枚举名解析工具类型；区分大小写，未知名称返回 `None`。
    ///
    /// 形参 `name`：数据库 `engine_type` 列或界面中的枚举名称。
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "OPTI_LABEL" => Some(Self::OptiLabel),
            "BARTENDER" => Some(Self::Bartender),
            "CODESOFT" => Some(Self::CodeSoft),
            "ZPL" => Some(Self::Zpl),
            "TSPL" => Some(Self::Tspl),
            "EPL" => Some(Self::Epl),
            "ESCPOS" => Some(Self::EscPos),
            _ => None,
        }
    }

    /// 返回存储与展示用的枚举名称。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OptiLabel => "OPTI_LABEL",
            Self::Bartender => "BARTENDER",
            Self::CodeSoft => "CODESOFT",
            Self::Zpl => "ZPL",
            Self::Tspl => "TSPL",
            Self::Epl => "EPL",
            Self::EscPos => "ESCPOS",
        }
    }
}

/// 打印模板实体，对应 `printer_tpl` 表；`engine_type` 为 `None` 表示库中枚举名非法。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrinterTpl {
    /// 自增主键。
    pub id: i64,
    /// 模板名称。
    pub name: String,
    /// 打印引擎类型；库中枚举名无法识别时为 `None`。
    pub engine_type: Option<PrtToolType>,
    /// 纸张宽度（mm）。
    pub paper_width: Option<i32>,
    /// 纸张高度（mm）。
    pub paper_height: Option<i32>,
    /// 模板内容：OPTI_LABEL 为 PrintPanel JSON，其他引擎为模板文件路径。
    pub template_content: Option<String>,
    /// 备注。
    pub remark: Option<String>,
    /// 创建人（审计列）。
    pub created_by: String,
    /// 创建时间（`YYYY-MM-DD HH:MM:SS`）。
    pub created_at: String,
    /// 更新人（审计列）。
    pub updated_by: String,
    /// 更新时间（`YYYY-MM-DD HH:MM:SS`）。
    pub updated_at: String,
}

/// 打印模板下拉选项：仅含主键与名称。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrinterTplOption {
    /// 打印模板主键。
    pub id: i64,
    /// 打印模板名称。
    pub name: String,
}

#[cfg(test)]
mod tests {
    use super::{
        CloseAction, ModelTier, OcrEngineType, PrtToolType, Role, SYSTEM_ACTOR, User,
        close_action_from_key, normalize_empty_text, normalize_trimmed_text,
    };

    #[test]
    fn should_parse_role_and_render_storage_names() {
        assert_eq!(Role::Admin.as_str(), "ADMIN");
        assert_eq!(Role::Operator.as_str(), "OPERATOR");
        assert_eq!(Role::parse("ADMIN"), Some(Role::Admin));
        assert_eq!(Role::parse("OPERATOR"), Some(Role::Operator));
        assert_eq!(Role::parse(" operator "), Some(Role::Operator));
        assert_eq!(Role::parse("ROOT"), None);
        assert_eq!(Role::parse(""), None);
    }

    #[test]
    fn should_parse_close_action_tri_state() {
        assert_eq!(close_action_from_key(None), None);
        assert_eq!(close_action_from_key(Some("")), None);
        assert_eq!(close_action_from_key(Some("   ")), None);
        assert_eq!(close_action_from_key(Some("BAD")), None);
        assert_eq!(
            close_action_from_key(Some("HIDE_TO_TRAY")),
            Some(CloseAction::HideToTray)
        );
        assert_eq!(close_action_from_key(Some("exit")), Some(CloseAction::Exit));
        assert_eq!(
            close_action_from_key(Some(" Exit ")),
            Some(CloseAction::Exit)
        );
    }

    #[test]
    fn should_redact_password_hash_in_user_debug_output() {
        let user = User {
            id: 7,
            username: "admin".to_owned(),
            password_hash: "$2b$12$super-secret-hash".to_owned(),
            role: Role::Admin,
            enabled: true,
            login_time: None,
            remark: Some("备注".to_owned()),
            created_by: "system".to_owned(),
            created_at: "2026-12-20 10:00:00".to_owned(),
            updated_by: "admin".to_owned(),
            updated_at: "2026-12-21 10:00:00".to_owned(),
        };

        let debug = format!("{user:?}");

        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("$2b$12$super-secret-hash"));
        // 其余字段保持正常输出，便于诊断。
        assert!(debug.contains("admin"));
        assert!(debug.contains("Admin"));
        assert!(debug.contains("备注"));
        assert!(debug.contains("system"));
        assert!(debug.contains("created_by"));
        assert!(debug.contains("updated_by"));
    }

    #[test]
    fn should_normalize_empty_and_trimmed_text() {
        assert_eq!(SYSTEM_ACTOR, "system");
        assert_eq!(normalize_empty_text(""), None);
        assert_eq!(normalize_empty_text(" "), Some(" ".to_owned()));
        assert_eq!(normalize_trimmed_text("  "), None);
        assert_eq!(normalize_trimmed_text(" a "), Some("a".to_owned()));
        // 全角空格不属于 Java trim 的去除范围，应原样保留。
        assert_eq!(
            normalize_trimmed_text("\u{3000}"),
            Some("\u{3000}".to_owned())
        );
    }

    #[test]
    fn should_parse_ocr_engine_and_model_tier_keys_with_defaults() {
        assert_eq!(OcrEngineType::from_key(None), OcrEngineType::RustPaddleOcr);
        assert_eq!(
            OcrEngineType::from_key(Some("")),
            OcrEngineType::RustPaddleOcr
        );
        assert_eq!(
            OcrEngineType::from_key(Some("bad")),
            OcrEngineType::RustPaddleOcr
        );
        assert_eq!(
            OcrEngineType::from_key(Some("oneocr")),
            OcrEngineType::OneOcr
        );
        assert_eq!(
            OcrEngineType::from_key(Some(" rustpaddleocr ")),
            OcrEngineType::RustPaddleOcr
        );
        assert_eq!(OcrEngineType::default(), OcrEngineType::RustPaddleOcr);
        assert_eq!(OcrEngineType::ALL.len(), 2);
        for engine in OcrEngineType::ALL {
            assert_eq!(OcrEngineType::from_key(Some(engine.as_key())), engine);
        }
        assert_eq!(OcrEngineType::RustPaddleOcr.as_key(), "RUSTPADDLEOCR");
        assert_eq!(OcrEngineType::OneOcr.as_key(), "ONEOCR");
        assert_eq!(OcrEngineType::RustPaddleOcr.display_name(), "PaddleOCR");
        assert_eq!(OcrEngineType::OneOcr.display_name(), "OneOCR");
        assert_eq!(
            OcrEngineType::OneOcr.supported_tiers(),
            [ModelTier::SnippingTool, ModelTier::Photos]
        );
        assert_eq!(
            OcrEngineType::RustPaddleOcr.supported_tiers(),
            [ModelTier::V6Tiny, ModelTier::V6Small, ModelTier::V6Medium]
        );
        assert_eq!(
            OcrEngineType::RustPaddleOcr.default_tier(),
            ModelTier::V6Small
        );
        assert_eq!(
            OcrEngineType::OneOcr.default_tier(),
            ModelTier::SnippingTool
        );

        assert_eq!(ModelTier::from_key(None), ModelTier::V6Small);
        assert_eq!(ModelTier::from_key(Some("")), ModelTier::V6Small);
        assert_eq!(ModelTier::from_key(Some("bad")), ModelTier::V6Small);
        assert_eq!(ModelTier::from_key(Some(" v6_small ")), ModelTier::V6Small);
        assert_eq!(ModelTier::from_key(Some("v6_tiny")), ModelTier::V6Tiny);
        assert_eq!(ModelTier::default(), ModelTier::V6Small);
        let keys = ["V6_TINY", "V6_SMALL", "V6_MEDIUM", "SNIPPINGTOOL", "PHOTOS"];
        assert_eq!(ModelTier::ALL.len(), 5);
        for (tier, key) in ModelTier::ALL.into_iter().zip(keys) {
            assert_eq!(tier.as_key(), key);
            assert_eq!(ModelTier::from_key(Some(key)), tier);
        }
        let names = [
            "V6_TINY（轻量）",
            "V6_SMALL（平衡）",
            "V6_MEDIUM（精准）",
            "SnippingTool",
            "Photos",
        ];
        for (tier, name) in ModelTier::ALL.into_iter().zip(names) {
            assert_eq!(tier.display_name(), name);
        }
        assert_eq!(
            ModelTier::SnippingTool.oneocr_dir_name(),
            Some("SnippingTool")
        );
        assert_eq!(ModelTier::Photos.oneocr_dir_name(), Some("Photos"));
        assert_eq!(ModelTier::V6Tiny.oneocr_dir_name(), None);
        assert_eq!(ModelTier::V6Small.oneocr_dir_name(), None);
        assert_eq!(ModelTier::V6Medium.oneocr_dir_name(), None);
    }

    #[test]
    fn should_map_tool_type_codes_and_names() {
        let expected = [
            (PrtToolType::OptiLabel, 1, "OPTI_LABEL"),
            (PrtToolType::Bartender, 2, "BARTENDER"),
            (PrtToolType::CodeSoft, 3, "CODESOFT"),
            (PrtToolType::Zpl, 4, "ZPL"),
            (PrtToolType::Tspl, 5, "TSPL"),
            (PrtToolType::Epl, 6, "EPL"),
            (PrtToolType::EscPos, 7, "ESCPOS"),
        ];
        assert_eq!(PrtToolType::ALL.len(), expected.len());
        for (tool_type, code, name) in expected {
            assert_eq!(tool_type.code(), code);
            assert_eq!(tool_type.as_str(), name);
            assert_eq!(PrtToolType::from_code(code), Some(tool_type));
            assert_eq!(PrtToolType::from_name(name), Some(tool_type));
            assert!(PrtToolType::ALL.contains(&tool_type));
        }
        for invalid_code in [0, 8, -1, i32::MAX] {
            assert_eq!(PrtToolType::from_code(invalid_code), None);
        }
        for invalid_name in [
            "",
            "OPTI LABEL",
            "opti_label",
            "zpl",
            " ZPL",
            "ZPL ",
            "UNKNOWN",
        ] {
            assert_eq!(PrtToolType::from_name(invalid_name), None);
        }
    }
}
