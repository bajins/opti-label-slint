//! 假 COM 后端的调用序列校验工具。
//!
//! 核心逻辑：用可编排的返回值队列模拟 [`ComBackend`]，按发生顺序记录 [`ComCall`]，
//! 供 Provider 测试断言源 Java 的 COM 调用序列（create/get/put/call/release）。
//! 后续 Provider 测试以 `mod com_fake;` 复用本文件中的假后端。
//!
//! 约定：`get` 未编排时返回错误（避免测试误以为拿到了对象）；`call` 未编排时返回
//! [`ComValue::Empty`]（源大部分方法返回值被忽略）；`put`/`release` 默认成功。

use std::collections::{BTreeSet, VecDeque};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use ol_print::engine::com::{ComBackend, ComCall, ComError, ComObject, ComValue};

/// 可编排的假 COM 后端：按队列返回预置结果，并记录全部调用。
pub struct FakeComBackend {
    /// 受互斥锁保护的调用记录与返回值队列。
    state: Mutex<FakeState>,
    /// `is_available` 视为已注册的 ProgID 集合。
    available: BTreeSet<String>,
}

/// 假后端的可变状态。
struct FakeState {
    /// 已发生的调用序列。
    calls: Vec<ComCall>,
    /// 下一个分配的对象句柄 ID（从 1 递增）。
    next_id: u64,
    /// `create_object` 的预置失败队列。
    create_errors: VecDeque<ComError>,
    /// `get` 的预置结果队列。
    get_results: VecDeque<Result<ComValue, ComError>>,
    /// `put` 的预置失败队列。
    put_errors: VecDeque<ComError>,
    /// `call` 的预置结果队列。
    call_results: VecDeque<Result<ComValue, ComError>>,
}

impl FakeComBackend {
    /// 创建空的假后端：无可用 ProgID、无预置结果。
    pub fn new() -> Self {
        Self {
            state: Mutex::new(FakeState {
                calls: Vec::new(),
                next_id: 1,
                create_errors: VecDeque::new(),
                get_results: VecDeque::new(),
                put_errors: VecDeque::new(),
                call_results: VecDeque::new(),
            }),
            available: BTreeSet::new(),
        }
    }

    /// 声明一个视为已注册的 ProgID（`is_available` 返回 `true`）。
    ///
    /// 形参 `prog_id`：COM 组件 ProgID。
    pub fn with_available(mut self, prog_id: &str) -> Self {
        self.available.insert(prog_id.to_owned());
        self
    }

    /// 编排下一次 `create_object` 失败。
    ///
    /// 形参 `error`：要返回的错误。
    pub fn push_create_error(&self, error: ComError) {
        self.lock().create_errors.push_back(error);
    }

    /// 编排下一次 `get` 的成功返回值。
    ///
    /// 形参 `value`：要返回的值。
    pub fn push_get(&self, value: ComValue) {
        self.lock().get_results.push_back(Ok(value));
    }

    /// 编排下一次 `get` 失败。
    ///
    /// 形参 `error`：要返回的错误。
    pub fn push_get_error(&self, error: ComError) {
        self.lock().get_results.push_back(Err(error));
    }

    /// 编排下一次 `put` 失败。
    ///
    /// 形参 `error`：要返回的错误。
    pub fn push_put_error(&self, error: ComError) {
        self.lock().put_errors.push_back(error);
    }

    /// 编排下一次 `call` 的成功返回值。
    ///
    /// 形参 `value`：要返回的值。
    pub fn push_call(&self, value: ComValue) {
        self.lock().call_results.push_back(Ok(value));
    }

    /// 编排下一次 `call` 失败。
    ///
    /// 形参 `error`：要返回的错误。
    pub fn push_call_error(&self, error: ComError) {
        self.lock().call_results.push_back(Err(error));
    }

    /// 返回目前记录的全部调用（克隆快照）。
    pub fn calls(&self) -> Vec<ComCall> {
        self.lock().calls.clone()
    }

    /// 取走目前记录的全部调用（清空记录）。
    pub fn take_calls(&self) -> Vec<ComCall> {
        std::mem::take(&mut self.lock().calls)
    }

    /// 获取状态锁；锁中毒说明测试断言期间发生了 panic，直接报错。
    fn lock(&self) -> MutexGuard<'_, FakeState> {
        self.state.lock().expect("假后端状态锁不应中毒")
    }
}

impl Default for FakeComBackend {
    /// 与 [`FakeComBackend::new`] 等价。
    fn default() -> Self {
        Self::new()
    }
}

impl ComBackend for FakeComBackend {
    /// 仅当 ProgID 通过 [`FakeComBackend::with_available`] 声明时视为可用。
    ///
    /// 形参 `prog_id`：COM 组件 ProgID。
    fn is_available(&self, prog_id: &str) -> bool {
        self.available.contains(prog_id)
    }

    /// 记录 `create` 调用；有预置失败时返回错误，否则自动分配递增句柄。
    ///
    /// 形参 `prog_id`：COM 组件 ProgID；
    /// 形参 `_timeout`：调用超时（假后端忽略）。
    fn create_object(&self, prog_id: &str, _timeout: Duration) -> Result<ComObject, ComError> {
        let mut state = self.lock();
        state.calls.push(ComCall::Create {
            prog_id: prog_id.to_owned(),
        });
        if let Some(error) = state.create_errors.pop_front() {
            return Err(error);
        }
        let id = state.next_id;
        state.next_id += 1;
        Ok(ComObject::new(id, prog_id))
    }

    /// 记录 `get` 调用并返回预置结果。
    ///
    /// 形参 `object`：目标对象句柄；
    /// 形参 `name`：属性名；
    /// 形参 `_timeout`：调用超时（假后端忽略）。
    fn get(
        &self,
        object: &ComObject,
        name: &str,
        _timeout: Duration,
    ) -> Result<ComValue, ComError> {
        let mut state = self.lock();
        state.calls.push(ComCall::Get {
            object: object.clone(),
            name: name.to_owned(),
        });
        match state.get_results.pop_front() {
            Some(result) => result,
            None => Err(ComError::Invoke(format!("假后端未编排 get 返回值：{name}"))),
        }
    }

    /// 记录 `put` 调用；有预置失败时返回错误，否则成功。
    ///
    /// 形参 `object`：目标对象句柄；
    /// 形参 `name`：属性名；
    /// 形参 `value`：写入值；
    /// 形参 `_timeout`：调用超时（假后端忽略）。
    fn put(
        &self,
        object: &ComObject,
        name: &str,
        value: ComValue,
        _timeout: Duration,
    ) -> Result<(), ComError> {
        let mut state = self.lock();
        state.calls.push(ComCall::Put {
            object: object.clone(),
            name: name.to_owned(),
            value,
        });
        match state.put_errors.pop_front() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// 记录 `call` 调用并返回预置结果；未编排时返回 [`ComValue::Empty`]。
    ///
    /// 形参 `object`：目标对象句柄；
    /// 形参 `name`：方法名；
    /// 形参 `args`：按源顺序传入的参数；
    /// 形参 `_timeout`：调用超时（假后端忽略）。
    fn call(
        &self,
        object: &ComObject,
        name: &str,
        args: Vec<ComValue>,
        _timeout: Duration,
    ) -> Result<ComValue, ComError> {
        let mut state = self.lock();
        state.calls.push(ComCall::Invoke {
            object: object.clone(),
            name: name.to_owned(),
            args,
        });
        match state.call_results.pop_front() {
            Some(result) => result,
            None => Ok(ComValue::Empty),
        }
    }

    /// 记录对象释放调用（幂等断言由调用方负责）。
    ///
    /// 形参 `object`：待释放的对象句柄。
    fn release_object(&self, object: &ComObject) {
        self.lock().calls.push(ComCall::Release {
            object: object.clone(),
        });
    }
}

/// 测试用超时：假后端不等待，取值只为满足接口。
const TIMEOUT: Duration = Duration::from_secs(1);

#[test]
fn should_record_full_call_sequence() {
    let backend = FakeComBackend::new();
    let app = backend
        .create_object("BarTender.Application", TIMEOUT)
        .expect("创建应成功");
    let formats = ComObject::new(2, "BarTender.Application.Formats");
    backend.push_get(ComValue::Object(formats.clone()));
    let fetched = backend
        .get(&app, "Formats", TIMEOUT)
        .expect("get 应返回预置对象");
    assert_eq!(fetched, ComValue::Object(formats.clone()));
    backend
        .put(
            &app,
            "Printer",
            ComValue::String("Zebra".to_owned()),
            TIMEOUT,
        )
        .expect("put 应成功");
    backend.push_call(ComValue::Bool(true));
    let printed = backend
        .call(&app, "PrintOut", vec![ComValue::Bool(false)], TIMEOUT)
        .expect("call 应返回预置值");
    assert_eq!(printed, ComValue::Bool(true));
    backend.release_object(&app);

    assert_eq!(
        backend.calls(),
        vec![
            ComCall::Create {
                prog_id: "BarTender.Application".to_owned(),
            },
            ComCall::Get {
                object: app.clone(),
                name: "Formats".to_owned(),
            },
            ComCall::Put {
                object: app.clone(),
                name: "Printer".to_owned(),
                value: ComValue::String("Zebra".to_owned()),
            },
            ComCall::Invoke {
                object: app.clone(),
                name: "PrintOut".to_owned(),
                args: vec![ComValue::Bool(false)],
            },
            ComCall::Release { object: app },
        ]
    );
}

#[test]
fn should_consume_scripted_results_in_order() {
    let backend = FakeComBackend::new();
    let object = backend
        .create_object("Lppx2.Application", TIMEOUT)
        .expect("创建应成功");
    backend.push_get(ComValue::Int(1));
    backend.push_get(ComValue::Int(2));
    assert_eq!(
        backend.get(&object, "Count", TIMEOUT).expect("第一次 get"),
        ComValue::Int(1)
    );
    assert_eq!(
        backend.get(&object, "Count", TIMEOUT).expect("第二次 get"),
        ComValue::Int(2)
    );

    backend.push_get_error(ComError::Timeout);
    assert_eq!(
        backend.get(&object, "Count", TIMEOUT),
        Err(ComError::Timeout)
    );

    backend.push_create_error(ComError::NotRegistered("Missing.App".to_owned()));
    assert_eq!(
        backend.create_object("Missing.App", TIMEOUT),
        Err(ComError::NotRegistered("Missing.App".to_owned()))
    );

    backend.push_put_error(ComError::Invoke("Printer 只读".to_owned()));
    assert_eq!(
        backend.put(&object, "Printer", ComValue::Null, TIMEOUT),
        Err(ComError::Invoke("Printer 只读".to_owned()))
    );

    backend.push_call_error(ComError::ConnectionFailed("服务器已退出".to_owned()));
    assert_eq!(
        backend.call(&object, "Quit", vec![ComValue::Bool(false)], TIMEOUT),
        Err(ComError::ConnectionFailed("服务器已退出".to_owned()))
    );
}

#[test]
fn should_default_call_to_empty_and_reject_unscripted_get() {
    let backend = FakeComBackend::new();
    let object = backend
        .create_object("App.Test", TIMEOUT)
        .expect("创建应成功");
    assert_eq!(
        backend.call(&object, "Close", vec![ComValue::Int(0)], TIMEOUT),
        Ok(ComValue::Empty)
    );
    assert_eq!(
        backend.get(&object, "Unknown", TIMEOUT),
        Err(ComError::Invoke(
            "假后端未编排 get 返回值：Unknown".to_owned()
        ))
    );
}

#[test]
fn should_allocate_increasing_object_handles() {
    let backend = FakeComBackend::new();
    let first = backend
        .create_object("App.One", TIMEOUT)
        .expect("第一次创建");
    let second = backend
        .create_object("App.Two", TIMEOUT)
        .expect("第二次创建");
    assert_eq!(first, ComObject::new(1, "App.One"));
    assert_eq!(second, ComObject::new(2, "App.Two"));
    assert_eq!(first.label(), "App.One");
    assert_eq!(second.id(), 2);
}

#[test]
fn should_report_availability_from_registered_set() {
    let backend = FakeComBackend::new()
        .with_available("Scripting.Dictionary")
        .with_available("BarTender.Application");
    assert!(backend.is_available("Scripting.Dictionary"));
    assert!(backend.is_available("BarTender.Application"));
    assert!(!backend.is_available("Lppx2.Application"));
}

#[test]
fn should_take_calls_and_clear_record() {
    let backend = FakeComBackend::new();
    let _ = backend.create_object("App.Test", TIMEOUT);
    assert_eq!(backend.take_calls().len(), 1);
    assert!(backend.calls().is_empty());
}
