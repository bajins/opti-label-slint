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
use std::thread;
use std::time::{Duration, Instant};

pub mod excel;

/// 默认单次 COM 调用超时（源 Bartender 打印整体超时 30 秒）。
pub const DEFAULT_COM_TIMEOUT: Duration = Duration::from_secs(30);

/// 源 COM 打印瞬时故障重试次数（含首次，对齐 `RetryUtil` 的 3 次尝试）。
pub const COM_RETRY_ATTEMPTS: usize = 3;

/// 源 COM 打印重试退避基数（对齐 `RetryUtil` 的 200ms，指数增长 200/400）。
pub const COM_RETRY_BACKOFF: Duration = Duration::from_millis(200);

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

    /// 调用方法或取值（DISPATCH_METHOD | DISPATCH_PROPERTYGET，对齐 SWT `invoke`）。
    ///
    /// 形参 `object`：目标对象句柄；
    /// 形参 `name`：方法/属性名；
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

/// 无 COM 自动化环境的占位后端：所有创建与调用明确报连接失败。
///
/// 测试与未装配 COM 的宿主使用本实现构造 [`crate::engine::provider::PrintRuntime`]；
/// 调用方（Bartender/CodeSoft Provider）按源错误矩阵映射为「连接失败」文案。
pub struct NoopComBackend;

impl ComBackend for NoopComBackend {
    /// 恒返回 `false`（无自动化服务可探测）。
    ///
    /// 形参 `_prog_id`：COM 组件 ProgID（未使用）。
    fn is_available(&self, _prog_id: &str) -> bool {
        false
    }

    /// 恒返回连接失败。
    ///
    /// 形参 `_prog_id`：COM 组件 ProgID（未使用）；
    /// 形参 `_timeout`：本次调用最长等待时间（未使用）。
    fn create_object(&self, _prog_id: &str, _timeout: Duration) -> Result<ComObject, ComError> {
        Err(NoopComBackend::unavailable())
    }

    /// 恒返回连接失败。
    ///
    /// 形参 `_object`：目标对象句柄（未使用）；
    /// 形参 `_name`：属性名（未使用）；
    /// 形参 `_timeout`：本次调用最长等待时间（未使用）。
    fn get(
        &self,
        _object: &ComObject,
        _name: &str,
        _timeout: Duration,
    ) -> Result<ComValue, ComError> {
        Err(NoopComBackend::unavailable())
    }

    /// 恒返回连接失败。
    ///
    /// 形参 `_object`：目标对象句柄（未使用）；
    /// 形参 `_name`：属性名（未使用）；
    /// 形参 `_value`：写入值（未使用）；
    /// 形参 `_timeout`：本次调用最长等待时间（未使用）。
    fn put(
        &self,
        _object: &ComObject,
        _name: &str,
        _value: ComValue,
        _timeout: Duration,
    ) -> Result<(), ComError> {
        Err(NoopComBackend::unavailable())
    }

    /// 恒返回连接失败。
    ///
    /// 形参 `_object`：目标对象句柄（未使用）；
    /// 形参 `_name`：方法名（未使用）；
    /// 形参 `_args`：调用参数（未使用）；
    /// 形参 `_timeout`：本次调用最长等待时间（未使用）。
    fn call(
        &self,
        _object: &ComObject,
        _name: &str,
        _args: Vec<ComValue>,
        _timeout: Duration,
    ) -> Result<ComValue, ComError> {
        Err(NoopComBackend::unavailable())
    }

    /// 无对象可释放。
    ///
    /// 形参 `_object`：待释放的对象句柄（未使用）。
    fn release_object(&self, _object: &ComObject) {}
}

impl NoopComBackend {
    /// 统一的未装配错误。
    fn unavailable() -> ComError {
        ComError::ConnectionFailed("当前环境未装配 COM 自动化后端".to_owned())
    }
}

/// COM 瞬时故障重试策略（对齐源 `RetryUtil.retryOnly`/`retryOnNull` 的 3 次尝试与
/// 200/400ms 指数退避）。
///
/// 仅 [`ComError::Invoke`] 视为可重试的瞬时故障；未注册、连接失败与超时直接终止
/// （超时表示整体期限已耗尽，重试只会继续失败）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ComRetryPolicy {
    /// 最大尝试次数（含首次）。
    pub attempts: usize,
    /// 首次退避基数；第 n 次失败后等待 `initial_backoff * 2^(n-1)`。
    pub initial_backoff: Duration,
}

impl ComRetryPolicy {
    /// 源默认策略：3 次尝试、200ms 首次退避。
    pub const fn source() -> Self {
        Self {
            attempts: COM_RETRY_ATTEMPTS,
            initial_backoff: COM_RETRY_BACKOFF,
        }
    }

    /// 返回第 `failed_attempts` 次失败后的退避时长（1 基，200/400/800...）。
    ///
    /// 形参 `failed_attempts`：已失败次数（从 1 开始）；0 按首次退避计算。
    fn backoff(&self, failed_attempts: usize) -> Duration {
        let shift = failed_attempts.saturating_sub(1).min(31) as u32;
        self.initial_backoff.saturating_mul(1u32 << shift)
    }

    /// 返回第 `attempt` 次尝试前是否还需要等待，以及等待时长。
    ///
    /// 形参 `attempt`：即将开始尝试的序号（1 基）。
    fn pre_attempt_delay(&self, attempt: usize) -> Option<Duration> {
        (attempt > 1).then(|| self.backoff(attempt - 1))
    }
}

/// 仅重试不处理空值：瞬时故障按策略退避重试，其余错误立即返回。
///
/// 对齐源 `RetryUtil.retryOnly` 的可重试分类与指数退避；重试耗尽返回最后一次错误。
///
/// 形参 `policy`：重试策略；
/// 形参 `action`：单次调用逻辑。
pub fn retry_invoke<T>(
    policy: ComRetryPolicy,
    mut action: impl FnMut() -> Result<T, ComError>,
) -> Result<T, ComError> {
    let attempts = policy.attempts.max(1);
    let mut last_error = None;
    for attempt in 1..=attempts {
        if let Some(delay) = policy.pre_attempt_delay(attempt) {
            thread::sleep(delay);
        }
        match action() {
            Ok(value) => return Ok(value),
            Err(error) => {
                if !is_retryable_com_error(&error) {
                    return Err(error);
                }
                last_error = Some(error);
            }
        }
    }
    Err(last_error.unwrap_or_else(|| ComError::Invoke("重试未执行任何调用".to_owned())))
}

/// 对「返回空值表示失败」的调用做有限重试（对齐源 `RetryUtil.retryOnNull`）。
///
/// 返回 `Ok(Some(value))` 表示某次调用返回非空值；重试耗尽且最后一次返回空值时返回
/// `Ok(None)`（由调用方判定失败）；重试耗尽且最后一次抛出可重试错误时返回该错误。
/// 非瞬时故障（未注册/连接失败/超时）立即返回。
///
/// 空值仅指 [`ComValue::Null`]（VT_NULL）：源判断的是 Variant 引用为 null，而无返回值
/// 的自动化方法返回**空 Variant**（[`ComValue::Empty`]）同样属于成功调用。
///
/// 形参 `policy`：重试策略；
/// 形参 `action`：单次调用逻辑。
pub fn retry_on_null(
    policy: ComRetryPolicy,
    mut action: impl FnMut() -> Result<ComValue, ComError>,
) -> Result<Option<ComValue>, ComError> {
    let attempts = policy.attempts.max(1);
    let mut last_error = None;
    for attempt in 1..=attempts {
        if let Some(delay) = policy.pre_attempt_delay(attempt) {
            thread::sleep(delay);
        }
        match action() {
            Ok(value) => match value {
                ComValue::Null => last_error = None,
                other => return Ok(Some(other)),
            },
            Err(error) => {
                if !is_retryable_com_error(&error) {
                    return Err(error);
                }
                last_error = Some(error);
            }
        }
    }
    match last_error {
        Some(error) => Err(error),
        None => Ok(None),
    }
}

/// 判断 COM 错误是否属于可重试的瞬时故障。
///
/// 形参 `error`：待判定的错误。
fn is_retryable_com_error(error: &ComError) -> bool {
    matches!(error, ComError::Invoke(_))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{
        ComBackend, ComDeadline, ComError, ComObject, ComRetryPolicy, ComValue, NoopComBackend,
        retry_invoke, retry_on_null,
    };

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

    /// 构造零退避的源重试策略，测试不产生真实等待。
    fn instant_policy() -> ComRetryPolicy {
        ComRetryPolicy {
            attempts: 3,
            initial_backoff: Duration::ZERO,
        }
    }

    #[test]
    fn should_retry_transient_invoke_errors_until_success() {
        let policy = instant_policy();
        let mut calls = 0;
        let result = retry_invoke(policy, || {
            calls += 1;
            match calls {
                1 => Err(ComError::Invoke("第一次失败".to_owned())),
                2 => Err(ComError::Invoke("第二次失败".to_owned())),
                _ => Ok(ComValue::Int(7)),
            }
        });
        assert_eq!(result, Ok(ComValue::Int(7)));
        assert_eq!(calls, 3);

        // 重试耗尽返回最后一次错误。
        let mut calls = 0;
        let error = retry_invoke(policy, || {
            calls += 1;
            Err::<ComValue, _>(ComError::Invoke(format!("失败{calls}")))
        })
        .expect_err("重试耗尽应失败");
        assert_eq!(calls, 3);
        assert_eq!(error, ComError::Invoke("失败3".to_owned()));
    }

    #[test]
    fn should_not_retry_terminal_com_errors() {
        for error in [
            ComError::Timeout,
            ComError::NotRegistered("X".to_owned()),
            ComError::ConnectionFailed("断开".to_owned()),
        ] {
            let mut calls = 0;
            let returned = retry_invoke(instant_policy(), || {
                calls += 1;
                Err::<ComValue, _>(error.clone())
            })
            .expect_err("终止错误应直接返回");
            assert_eq!(returned, error);
            assert_eq!(calls, 1, "终止错误不应重试");
        }
    }

    #[test]
    fn should_treat_empty_variant_as_successful_non_null_result() {
        // 无返回值的自动化方法返回空 Variant（VT_EMPTY），源 retryOnNull 视为成功。
        let mut calls = 0;
        let result = retry_on_null(instant_policy(), || {
            calls += 1;
            Ok(ComValue::Empty)
        });
        assert_eq!(result, Ok(Some(ComValue::Empty)));
        assert_eq!(calls, 1);
    }

    #[test]
    fn should_retry_on_null_until_non_empty_value() {
        let mut calls = 0;
        let result = retry_on_null(instant_policy(), || {
            calls += 1;
            match calls {
                1 => Ok(ComValue::Null),
                2 => Err(ComError::Invoke("瞬时失败".to_owned())),
                _ => Ok(ComValue::String("ok".to_owned())),
            }
        });
        assert_eq!(result, Ok(Some(ComValue::String("ok".to_owned()))));
        assert_eq!(calls, 3);
    }

    #[test]
    fn should_return_none_when_null_retries_are_exhausted() {
        let mut calls = 0;
        let result = retry_on_null(instant_policy(), || {
            calls += 1;
            Ok(ComValue::Null)
        });
        assert_eq!(result, Ok(None));
        assert_eq!(calls, 3);
    }

    #[test]
    fn should_prefer_last_attempt_error_over_earlier_null() {
        // 最后一次为异常时按 lastError 抛出；此前返回空值会清空错误记录。
        let mut calls = 0;
        let result = retry_on_null(instant_policy(), || {
            calls += 1;
            match calls {
                1 => Err(ComError::Invoke("先失败".to_owned())),
                2 => Ok(ComValue::Null),
                _ => Err(ComError::Invoke("最后失败".to_owned())),
            }
        });
        assert_eq!(result, Err(ComError::Invoke("最后失败".to_owned())));
        assert_eq!(calls, 3);

        let mut calls = 0;
        let result = retry_on_null(instant_policy(), || {
            calls += 1;
            match calls {
                1 => Err(ComError::Invoke("先失败".to_owned())),
                _ => Ok(ComValue::Null),
            }
        });
        assert_eq!(result, Ok(None), "最后一次为空值时异常记录被清空");
    }

    #[test]
    fn should_provide_noop_backend_with_connection_errors() {
        let backend = NoopComBackend;
        let object = ComObject::new(1, "Noop");
        assert!(!backend.is_available("BarTender.Application"));
        assert_eq!(
            backend.create_object("BarTender.Application", Duration::from_secs(1)),
            Err(ComError::ConnectionFailed(
                "当前环境未装配 COM 自动化后端".to_owned()
            ))
        );
        assert!(backend.get(&object, "Any", Duration::from_secs(1)).is_err());
        assert!(
            backend
                .put(&object, "Any", ComValue::Int(1), Duration::from_secs(1))
                .is_err()
        );
        assert!(
            backend
                .call(&object, "Any", Vec::new(), Duration::from_secs(1))
                .is_err()
        );
        backend.release_object(&object);
    }
}
