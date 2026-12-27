//! COM 自动化调度端口：以纯逻辑类型描述 IDispatch 创建、属性读写、方法调用与错误分类。
//!
//! 核心逻辑：源项目 BarTender/CodeSoft 打印通过 Jacob/SWT OLE 在单一线程上按名称驱动
//! 外部自动化程序；本模块把「创建对象、读写属性、调用方法、释放句柄」抽象为
//! [`ComBackend`]，Provider 只依赖该端口，Windows 实现（专用 STA 线程 + IDispatch）
//! 位于 `ol-app::com`，测试以可编排的假后端断言调用序列。
//!
//! 设计意图：
//! - [`ComObject`] 只携带后端分配的数值句柄与诊断标签，不暴露原生指针，保证跨线程安全；
//! - [`ComValue`] 覆盖源调用涉及的 VARIANT 形态，对象以句柄表示；
//! - [`ComError`] 按「未注册 / 连接失败 / 调用失败 / 超时」分类，用户可见文案由 Provider
//!   按源错误分类映射，本模块不写死 BarTender/CodeSoft 文案；
//! - 每次调用显式传入超时，Provider 以 [`ComDeadline`] 汇总源的整体超时（Bartender 30s、
//!   CodeSoft 60s），避免多次调用总耗时超出源行为。

use std::fmt;
use std::time::{Duration, Instant};

/// 默认单次 COM 调用超时（源 Bartender 打印整体超时 30 秒）。
pub const DEFAULT_COM_TIMEOUT: Duration = Duration::from_secs(30);

/// COM 自动化对象句柄：后端分配的数值 ID 与诊断标签。
///
/// 句柄本身不持有原生接口指针，可自由跨线程克隆；真正的 `IDispatch` 由后端线程内部
/// 维护，句柄失效（超时重建、已释放）时后续调用返回 [`ComError::Invoke`]。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ComObject {
    /// 后端分配的全局递增 ID（跨 STA 重建不复用）。
    id: u64,
    /// 诊断标签（ProgID 或「父对象.成员名」形式，仅用于日志与断言）。
    label: String,
}

impl ComObject {
    /// 构造对象句柄；正常调用方应使用 [`ComBackend::create_object`] 的返回值。
    ///
    /// 形参 `id`：后端分配的数值 ID；
    /// 形参 `label`：用于日志与测试断言的诊断标签。
    pub fn new(id: u64, label: impl Into<String>) -> Self {
        Self {
            id,
            label: label.into(),
        }
    }

    /// 返回后端分配的数值 ID。
    pub fn id(&self) -> u64 {
        self.id
    }

    /// 返回诊断标签。
    pub fn label(&self) -> &str {
        &self.label
    }
}

impl fmt::Display for ComObject {
    /// 输出「标签#ID」，便于日志定位对象。
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}#{}", self.label, self.id)
    }
}

/// COM 自动化值：对应源调用涉及的 VARIANT 形态。
#[derive(Debug, Clone, PartialEq)]
pub enum ComValue {
    /// 空值（VT_EMPTY）。
    Empty,
    /// 数据库空值（VT_NULL）。
    Null,
    /// 布尔值（VT_BOOL）。
    Bool(bool),
    /// 整数；i32 范围内按 VT_I4 传递（对齐源 Java int），否则按 VT_I8。
    Int(i64),
    /// 双精度浮点（VT_R8）。
    Double(f64),
    /// 字符串（VT_BSTR，UTF-16 与 Rust UTF-8 间按损失性规则转换）。
    String(String),
    /// COM 对象（VT_DISPATCH），以句柄表示。
    Object(ComObject),
    /// 按引用传递的包装（VT_BYREF）；源 Bartender/CodeSoft 调用从未使用，Windows
    /// 后端对其作为参数时明确报不支持，返回方向则解引用为普通值。
    ByRef(Box<ComValue>),
}

impl ComValue {
    /// 返回变体类型的中文名称，用于诊断与错误消息。
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Empty => "Empty",
            Self::Null => "Null",
            Self::Bool(_) => "Bool",
            Self::Int(_) => "Int",
            Self::Double(_) => "Double",
            Self::String(_) => "String",
            Self::Object(_) => "Object",
            Self::ByRef(_) => "ByRef",
        }
    }

    /// 取出对象句柄；非对象值返回 [`ComError::Invoke`] 诊断错误。
    ///
    /// 形参 `self`：待解包的值（消耗所有权）。
    pub fn into_object(self) -> Result<ComObject, ComError> {
        match self {
            Self::Object(object) => Ok(object),
            other => Err(ComError::Invoke(format!(
                "期望 COM 对象返回值，实际为 {}",
                other.type_name()
            ))),
        }
    }
}

impl From<bool> for ComValue {
    /// 由布尔值构造。
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<i32> for ComValue {
    /// 由 32 位整数构造。
    fn from(value: i32) -> Self {
        Self::Int(i64::from(value))
    }
}

impl From<i64> for ComValue {
    /// 由 64 位整数构造。
    fn from(value: i64) -> Self {
        Self::Int(value)
    }
}

impl From<f64> for ComValue {
    /// 由双精度浮点构造。
    fn from(value: f64) -> Self {
        Self::Double(value)
    }
}

impl From<&str> for ComValue {
    /// 由字符串切片构造。
    fn from(value: &str) -> Self {
        Self::String(value.to_owned())
    }
}

impl From<String> for ComValue {
    /// 由字符串构造。
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

impl From<ComObject> for ComValue {
    /// 由对象句柄构造。
    fn from(value: ComObject) -> Self {
        Self::Object(value)
    }
}

/// 一次后端调用的记录：供假后端进行调用序列断言。
#[derive(Debug, Clone, PartialEq)]
pub enum ComCall {
    /// 创建对象。
    Create {
        /// COM 组件 ProgID。
        prog_id: String,
    },
    /// 读取属性。
    Get {
        /// 目标对象句柄。
        object: ComObject,
        /// 属性名。
        name: String,
    },
    /// 写入属性。
    Put {
        /// 目标对象句柄。
        object: ComObject,
        /// 属性名。
        name: String,
        /// 写入值。
        value: ComValue,
    },
    /// 调用方法。
    Invoke {
        /// 目标对象句柄。
        object: ComObject,
        /// 方法名。
        name: String,
        /// 按源顺序传入的参数。
        args: Vec<ComValue>,
    },
    /// 释放对象句柄。
    Release {
        /// 待释放的对象句柄。
        object: ComObject,
    },
}

/// COM 自动化错误分类：Provider 据此映射源用户可见文案。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComError {
    /// ProgID 未注册或无法解析为 CLSID。
    NotRegistered(String),
    /// 创建对象失败（服务未安装、启动失败、跨套间连接失败等）。
    ConnectionFailed(String),
    /// IDispatch 调用失败（成员不存在、参数不匹配、服务端异常等），附诊断详情。
    Invoke(String),
    /// 调用超时；Windows 后端已在返回前重建 STA 工作线程。
    Timeout,
}

impl fmt::Display for ComError {
    /// 输出内部诊断文案（用户可见文案由 Provider 按错误分类映射）。
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRegistered(prog_id) => write!(formatter, "COM 组件[{prog_id}]未注册"),
            Self::ConnectionFailed(detail) => write!(formatter, "COM 连接失败：{detail}"),
            Self::Invoke(detail) => write!(formatter, "COM 调用失败：{detail}"),
            Self::Timeout => formatter.write_str("COM 调用超时"),
        }
    }
}

impl std::error::Error for ComError {}

/// 调用期限：把源「整体超时」换算为每次 COM 调用的剩余超时。
///
/// Provider 在打印流程开始时以源超时（Bartender 30 秒、CodeSoft 60 秒）构造，每次调用
/// 取 [`ComDeadline::remaining`] 传入后端，期限耗尽后不再发起调用。
#[derive(Debug, Clone)]
pub struct ComDeadline {
    /// 期限截止时刻。
    expires_at: Instant,
}

impl ComDeadline {
    /// 以当前时刻加 `timeout` 构造期限。
    ///
    /// 形参 `timeout`：整体超时时长；`Instant` 溢出时退化为立即到期，避免 panic。
    pub fn new(timeout: Duration) -> Self {
        let now = Instant::now();
        Self {
            expires_at: now.checked_add(timeout).unwrap_or(now),
        }
    }

    /// 返回剩余时长；已到期（或恰好为零）时返回 `None`。
    pub fn remaining(&self) -> Option<Duration> {
        self.expires_at
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
    }
}

/// COM 自动化后端：Provider 只依赖本端口，平台实现负责线程套间与原生调度。
pub trait ComBackend: Send + Sync {
    /// 判断 ProgID 是否已在本机注册（只查注册表，不启动自动化服务）。
    ///
    /// 形参 `prog_id`：COM 组件 ProgID。
    fn is_available(&self, prog_id: &str) -> bool;

    /// 创建自动化对象。
    ///
    /// 形参 `prog_id`：COM 组件 ProgID；
    /// 形参 `timeout`：本次调用最长等待时间，超时返回 [`ComError::Timeout`]。
    fn create_object(&self, prog_id: &str, timeout: Duration) -> Result<ComObject, ComError>;

    /// 读取属性值（DISPATCH_PROPERTYGET，无参数）。
    ///
    /// 形参 `object`：目标对象句柄；
    /// 形参 `name`：属性名；
    /// 形参 `timeout`：本次调用最长等待时间。
    fn get(&self, object: &ComObject, name: &str, timeout: Duration) -> Result<ComValue, ComError>;

    /// 写入属性值（DISPATCH_PROPERTYPUT）。
    ///
    /// 形参 `object`：目标对象句柄；
    /// 形参 `name`：属性名；
    /// 形参 `value`：写入值；
    /// 形参 `timeout`：本次调用最长等待时间。
    fn put(
        &self,
        object: &ComObject,
        name: &str,
        value: ComValue,
        timeout: Duration,
    ) -> Result<(), ComError>;

    /// 调用方法（DISPATCH_METHOD）。
    ///
    /// 形参 `object`：目标对象句柄；
    /// 形参 `name`：方法名；
    /// 形参 `args`：按源顺序传入的参数（后端负责反转 DISPPARAMS 参数顺序）；
    /// 形参 `timeout`：本次调用最长等待时间。
    fn call(
        &self,
        object: &ComObject,
        name: &str,
        args: Vec<ComValue>,
        timeout: Duration,
    ) -> Result<ComValue, ComError>;

    /// 释放对象句柄（幂等；释放失败仅记录日志，不影响调用方）。
    ///
    /// 形参 `object`：待释放的对象句柄。
    fn release_object(&self, object: &ComObject);
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{ComDeadline, ComError, ComObject, ComValue};

    #[test]
    fn should_construct_scalar_values_from_rust_types() {
        assert_eq!(ComValue::from(true), ComValue::Bool(true));
        assert_eq!(ComValue::from(1), ComValue::Int(1));
        assert_eq!(ComValue::from(i64::MAX), ComValue::Int(i64::MAX));
        assert_eq!(ComValue::from(1.5), ComValue::Double(1.5));
        assert_eq!(
            ComValue::from("标签\u{4e2d}"),
            ComValue::String("标签\u{4e2d}".to_owned())
        );
        assert_eq!(
            ComValue::from(String::from("x")),
            ComValue::String("x".to_owned())
        );
        let object = ComObject::new(7, "App.Object");
        assert_eq!(ComValue::from(object.clone()), ComValue::Object(object));
    }

    #[test]
    fn should_name_value_types_and_unpack_objects() {
        assert_eq!(ComValue::Empty.type_name(), "Empty");
        assert_eq!(ComValue::Null.type_name(), "Null");
        assert_eq!(ComValue::Bool(false).type_name(), "Bool");
        assert_eq!(ComValue::Int(0).type_name(), "Int");
        assert_eq!(ComValue::Double(0.0).type_name(), "Double");
        assert_eq!(ComValue::String(String::new()).type_name(), "String");
        let object = ComObject::new(1, "App");
        assert_eq!(ComValue::Object(object.clone()).type_name(), "Object");
        assert_eq!(
            ComValue::ByRef(Box::new(ComValue::Int(1))).type_name(),
            "ByRef"
        );

        assert_eq!(ComValue::Object(object.clone()).into_object(), Ok(object));
        assert_eq!(
            ComValue::Int(3).into_object(),
            Err(ComError::Invoke(
                "期望 COM 对象返回值，实际为 Int".to_owned()
            ))
        );
    }

    #[test]
    fn should_expose_object_identity_and_display() {
        let object = ComObject::new(42, "BarTender.Application.Formats");
        assert_eq!(object.id(), 42);
        assert_eq!(object.label(), "BarTender.Application.Formats");
        assert_eq!(object.to_string(), "BarTender.Application.Formats#42");
        assert_eq!(object, object.clone());
        assert_ne!(object, ComObject::new(43, "BarTender.Application.Formats"));
    }

    #[test]
    fn should_display_com_error_categories() {
        assert_eq!(
            ComError::NotRegistered("Lppx2.Application".to_owned()).to_string(),
            "COM 组件[Lppx2.Application]未注册"
        );
        assert_eq!(
            ComError::ConnectionFailed("服务启动失败".to_owned()).to_string(),
            "COM 连接失败：服务启动失败"
        );
        assert_eq!(
            ComError::Invoke("未知成员 Close".to_owned()).to_string(),
            "COM 调用失败：未知成员 Close"
        );
        assert_eq!(ComError::Timeout.to_string(), "COM 调用超时");
    }

    #[test]
    fn should_track_deadline_remaining_time() {
        // 零超时立即到期，Provider 据此直接返回超时而不发起调用。
        assert_eq!(ComDeadline::new(Duration::ZERO).remaining(), None);
        let remaining = ComDeadline::new(Duration::from_secs(30))
            .remaining()
            .expect("30 秒期限应未到期");
        assert!(remaining <= Duration::from_secs(30));
        assert!(!remaining.is_zero());
    }
}
