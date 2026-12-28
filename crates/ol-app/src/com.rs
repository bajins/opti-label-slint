//! Windows COM 自动化后端：专用 STA 线程 + IDispatch 调度。
//!
//! 核心逻辑：BarTender/CodeSoft 打印通过 COM 自动化驱动外部程序，本模块提供
//! `ol_print::engine::com::ComBackend` 的 Windows 实现：
//! - 专用线程以 `CoInitializeEx(COINIT_APARTMENTTHREADED)` 初始化 STA，串行执行
//!   `CLSIDFromProgID` + `CoCreateInstance` 创建、`GetIDsOfNames`（DISPID 缓存）与
//!   `IDispatch::Invoke`（属性读 / 属性写 / 方法调用）；
//! - 等待任务期间处理 Win32 消息泵，保证外部自动化服务的跨套间调用可被分发；
//! - 调用方按传入超时等待响应；超时后立即重建 STA 线程并返回 `ComError::Timeout`，
//!   旧线程在挂起调用返回后自行退出并释放对象，不阻塞调用方与进程退出；
//! - 对象表与 DISPID 缓存只存在于 STA 线程内，跨线程只传数值句柄，因此后端满足
//!   `Send + Sync`，调用方应放在后台任务中，避免阻塞 UI 线程。
//!
//! FFI 边界：所有 Win32/COM 不安全调用集中在本模块，每个 `unsafe` 块注明安全依据。

#![allow(unsafe_code)]

/// Windows 平台实现。
#[cfg(windows)]
mod platform {
    use std::collections::HashMap;
    use std::mem::ManuallyDrop;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use ol_print::engine::com::{ComBackend, ComError, ComObject, ComValue};
    use windows::Win32::Foundation::VARIANT_BOOL;
    use windows::Win32::System::Com::{
        CLSCTX_ALL, CLSIDFromProgID, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize, DISPATCH_METHOD, DISPATCH_PROPERTYGET, DISPATCH_PROPERTYPUT, DISPPARAMS,
        EXCEPINFO, IDispatch,
    };
    use windows::Win32::System::Ole::DISPID_PROPERTYPUT;
    use windows::Win32::System::Variant::{
        VARENUM, VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_BSTR, VT_BYREF,
        VT_DATE, VT_DISPATCH, VT_EMPTY, VT_ERROR, VT_I2, VT_I4, VT_I8, VT_NULL, VT_R4, VT_R8,
        VT_UI1, VT_UI2, VT_UI4, VT_UI8, VT_UNKNOWN, VT_VARIANT,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
    };
    use windows::core::{BSTR, Error as WinError, GUID, IUnknown, Interface, PCWSTR};

    /// `GetIDsOfNames` / `Invoke` 使用的用户默认 LCID（0x0400，与常见自动化示例一致）。
    const LOCALE_USER_DEFAULT: u32 = 0x0400;

    /// STA 线程空闲等待任务的轮询间隔：每轮等待前处理一次消息泵。
    const IDLE_PUMP_INTERVAL: Duration = Duration::from_millis(10);

    /// 释放对象句柄时等待 STA 线程响应的最长时间。
    const RELEASE_TIMEOUT: Duration = Duration::from_secs(5);

    /// 后端析构时等待 STA 线程退出的最长时间；卡死的线程不阻塞退出。
    const SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(500);

    /// VT_BYREF 解引用最大嵌套深度，防御异常服务端返回自引用指针。
    const MAX_BYREF_DEPTH: u8 = 4;

    /// 空 IID：按 DISPID 调用时 `riid` 必须为 IID_NULL。
    const NULL_IID: GUID = GUID::zeroed();

    /// Windows COM 后端：延迟创建专用 STA 工作线程，所有 IDispatch 操作串行执行。
    pub struct WindowsComBackend {
        /// 当前 STA 工作线程槽（超时 / 断连后重建）。
        slot: Mutex<StaSlot>,
        /// 全局对象 ID 分配器；跨 STA 重建不复用，旧句柄不会误命中新对象。
        next_id: Arc<AtomicU64>,
    }

    /// 工作线程槽。
    struct StaSlot {
        /// 当前工作线程；`None` 表示尚未启动或已断开。
        worker: Option<StaWorker>,
    }

    impl WindowsComBackend {
        /// 创建后端；STA 线程在首次调用 COM 操作时惰性启动。
        pub fn new() -> Self {
            Self {
                slot: Mutex::new(StaSlot { worker: None }),
                next_id: Arc::new(AtomicU64::new(1)),
            }
        }

        /// 提交任务并在超时内等待 STA 线程响应。
        ///
        /// 形参 `kind`：任务类型；
        /// 形参 `timeout`：最长等待时间；超时后重建 STA 线程并返回 [`ComError::Timeout`]。
        fn run_job(&self, kind: JobKind, timeout: Duration) -> Result<JobReply, ComError> {
            if timeout.is_zero() {
                return Err(ComError::Timeout);
            }
            let mut slot = self
                .slot
                .lock()
                .map_err(|_| ComError::ConnectionFailed("COM 后端状态锁已损坏".to_owned()))?;
            if slot.worker.is_none() {
                let worker = StaWorker::spawn(&self.next_id).map_err(|error| {
                    ComError::ConnectionFailed(format!("创建 COM STA 线程失败：{error}"))
                })?;
                slot.worker = Some(worker);
            }
            let submission = match slot.worker.as_ref() {
                Some(worker) => worker.submit(kind, timeout),
                None => {
                    return Err(ComError::ConnectionFailed("COM STA 线程不可用".to_owned()));
                }
            };
            match submission {
                Ok(result) => result,
                Err(SubmitError::Timeout) => {
                    // 挂起的原生调用无法中断：通知旧线程排队退出（调用返回后自行清理对象并
                    // 反初始化），下次调用会重建新 STA，旧对象句柄随对象表丢弃而失效。
                    if let Some(worker) = slot.worker.take() {
                        worker.request_shutdown();
                    }
                    Err(ComError::Timeout)
                }
                Err(SubmitError::Disconnected) => {
                    slot.worker = None;
                    Err(ComError::ConnectionFailed("COM STA 线程已停止".to_owned()))
                }
            }
        }
    }

    impl Default for WindowsComBackend {
        /// 与 [`WindowsComBackend::new`] 等价。
        fn default() -> Self {
            Self::new()
        }
    }

    impl Drop for WindowsComBackend {
        /// 尽力通知 STA 线程释放全部对象并退出；只做有限等待，避免阻塞进程退出。
        fn drop(&mut self) {
            let Ok(mut slot) = self.slot.lock() else {
                // 锁中毒（此前有线程 panic）：放弃清理，进程退出时由系统回收 COM 资源。
                return;
            };
            if let Some(mut worker) = slot.worker.take() {
                worker.shutdown_and_wait(SHUTDOWN_TIMEOUT);
            }
        }
    }

    impl ComBackend for WindowsComBackend {
        /// 通过注册表查询 ProgID（不启动自动化服务）。
        ///
        /// 形参 `prog_id`：COM 组件 ProgID。
        fn is_available(&self, prog_id: &str) -> bool {
            clsid_from_prog_id(prog_id).is_ok()
        }

        /// 在 STA 线程创建自动化对象。
        ///
        /// 形参 `prog_id`：COM 组件 ProgID；
        /// 形参 `timeout`：本次调用最长等待时间。
        fn create_object(&self, prog_id: &str, timeout: Duration) -> Result<ComObject, ComError> {
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let reply = self.run_job(
                JobKind::Create {
                    prog_id: prog_id.to_owned(),
                    id,
                },
                timeout,
            )?;
            match reply {
                JobReply::Object(object) => Ok(object),
                other => Err(ComError::Invoke(format!(
                    "创建对象返回了非对象结果：{other:?}"
                ))),
            }
        }

        /// 在 STA 线程读取属性（DISPATCH_PROPERTYGET）。
        ///
        /// 形参 `object`：目标对象句柄；
        /// 形参 `name`：属性名；
        /// 形参 `timeout`：本次调用最长等待时间。
        fn get(
            &self,
            object: &ComObject,
            name: &str,
            timeout: Duration,
        ) -> Result<ComValue, ComError> {
            let reply = self.run_job(
                JobKind::Get {
                    object: object.clone(),
                    name: name.to_owned(),
                },
                timeout,
            )?;
            match reply {
                JobReply::Value(value) => Ok(value),
                other => Err(ComError::Invoke(format!(
                    "读取属性返回了非值结果：{other:?}"
                ))),
            }
        }

        /// 在 STA 线程写入属性（DISPATCH_PROPERTYPUT）。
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
        ) -> Result<(), ComError> {
            let reply = self.run_job(
                JobKind::Put {
                    object: object.clone(),
                    name: name.to_owned(),
                    value,
                },
                timeout,
            )?;
            match reply {
                JobReply::Unit => Ok(()),
                other => Err(ComError::Invoke(format!(
                    "写入属性返回了非空结果：{other:?}"
                ))),
            }
        }

        /// 在 STA 线程调用方法（DISPATCH_METHOD，参数按逆序装入 DISPPARAMS）。
        ///
        /// 形参 `object`：目标对象句柄；
        /// 形参 `name`：方法名；
        /// 形参 `args`：按源顺序传入的参数；
        /// 形参 `timeout`：本次调用最长等待时间。
        fn call(
            &self,
            object: &ComObject,
            name: &str,
            args: Vec<ComValue>,
            timeout: Duration,
        ) -> Result<ComValue, ComError> {
            let reply = self.run_job(
                JobKind::Invoke {
                    object: object.clone(),
                    name: name.to_owned(),
                    args,
                },
                timeout,
            )?;
            match reply {
                JobReply::Value(value) => Ok(value),
                other => Err(ComError::Invoke(format!(
                    "调用方法返回了非值结果：{other:?}"
                ))),
            }
        }

        /// 尽力释放对象句柄；超时 / 断连结果只影响内部诊断，调用方无需处理。
        ///
        /// 形参 `object`：待释放的对象句柄。
        fn release_object(&self, object: &ComObject) {
            let _ = self.run_job(
                JobKind::Release {
                    object: object.clone(),
                },
                RELEASE_TIMEOUT,
            );
        }
    }

    /// 提交给 STA 线程的任务。
    struct Job {
        /// 任务类型。
        kind: JobKind,
        /// 执行结果回传通道。
        reply: Sender<Result<JobReply, ComError>>,
    }

    /// 任务类型；跨线程只携带句柄与值，不携带原生接口指针。
    enum JobKind {
        /// 创建对象。
        Create {
            /// COM 组件 ProgID。
            prog_id: String,
            /// 预先分配的全局对象 ID。
            id: u64,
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
        /// 释放全部对象并退出线程。
        Shutdown,
    }

    /// 任务成功时的回复内容。
    #[derive(Debug)]
    enum JobReply {
        /// 无返回值。
        Unit,
        /// 新建或返回的对象句柄。
        Object(ComObject),
        /// 属性 / 方法返回值。
        Value(ComValue),
    }

    /// 等待 STA 线程回复的失败原因。
    enum SubmitError {
        /// 超过调用方给定的等待时限。
        Timeout,
        /// 工作线程已退出（通道断开）。
        Disconnected,
    }

    /// 单次任务提交结果：内层为任务执行结果，外层区分等待超时 / 通道断开。
    type Submission = Result<Result<JobReply, ComError>, SubmitError>;

    /// STA 工作线程及其任务通道。
    struct StaWorker {
        /// 任务发送端。
        tx: Sender<Job>,
        /// 线程句柄；仅在线程确认退出后 join，避免卡死线程阻塞退出。
        join: Option<JoinHandle<()>>,
    }

    impl StaWorker {
        /// 启动专用 STA 线程。
        ///
        /// 形参 `next_id`：全局对象 ID 分配器（线程内为新对象取 ID）。
        fn spawn(next_id: &Arc<AtomicU64>) -> std::io::Result<Self> {
            let (tx, rx) = mpsc::channel();
            let next_id = Arc::clone(next_id);
            let join = thread::Builder::new()
                .name("optilabel-com-sta".to_owned())
                .spawn(move || worker_main(rx, next_id))?;
            Ok(Self {
                tx,
                join: Some(join),
            })
        }

        /// 提交任务并按超时等待回复。
        ///
        /// 形参 `kind`：任务类型；
        /// 形参 `timeout`：最长等待时间。
        fn submit(&self, kind: JobKind, timeout: Duration) -> Submission {
            let (reply_tx, reply_rx) = mpsc::channel();
            if self
                .tx
                .send(Job {
                    kind,
                    reply: reply_tx,
                })
                .is_err()
            {
                return Err(SubmitError::Disconnected);
            }
            match reply_rx.recv_timeout(timeout) {
                Ok(reply) => Ok(reply),
                Err(RecvTimeoutError::Timeout) => Err(SubmitError::Timeout),
                Err(RecvTimeoutError::Disconnected) => Err(SubmitError::Disconnected),
            }
        }

        /// 排队一个关闭任务，不等待确认（用于超时后淘汰卡住的旧线程）。
        fn request_shutdown(&self) {
            let (reply_tx, _reply_rx) = mpsc::channel();
            let _ = self.tx.send(Job {
                kind: JobKind::Shutdown,
                reply: reply_tx,
            });
        }

        /// 请求关闭并有限等待确认；确认后 join，未确认则丢弃句柄（线程调用返回后自行退出）。
        ///
        /// 形参 `timeout`：等待关闭确认的最长时间。
        fn shutdown_and_wait(&mut self, timeout: Duration) {
            let (reply_tx, reply_rx) = mpsc::channel();
            let acknowledged = self
                .tx
                .send(Job {
                    kind: JobKind::Shutdown,
                    reply: reply_tx,
                })
                .is_ok()
                && reply_rx.recv_timeout(timeout).is_ok();
            if acknowledged && let Some(join) = self.join.take() {
                let _ = join.join();
            }
        }
    }

    impl Drop for StaWorker {
        /// 丢弃时尽力通知线程退出（不等待）。
        fn drop(&mut self) {
            self.request_shutdown();
        }
    }

    /// STA 工作线程主循环：初始化套间、串行执行任务并在空闲时处理消息泵。
    ///
    /// 形参 `rx`：任务接收端；
    /// 形参 `next_id`：全局对象 ID 分配器。
    fn worker_main(rx: Receiver<Job>, next_id: Arc<AtomicU64>) {
        // SAFETY: 当前是全新线程，套间初始化只在此处发生一次；失败时以降级错误回复。
        let init = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let initialized = init.is_ok();
        let init_error = if initialized {
            None
        } else {
            Some(format!("CoInitializeEx 失败（0x{:08X}）", init.0))
        };
        let mut state = StaState::new(next_id);
        loop {
            // 等待任务期间处理消息泵，保证其他套间的跨线程调用能被分发。
            pump_messages();
            match rx.recv_timeout(IDLE_PUMP_INTERVAL) {
                Ok(job) => {
                    if matches!(&job.kind, JobKind::Shutdown) {
                        state.release_all();
                        let _ = job.reply.send(Ok(JobReply::Unit));
                        break;
                    }
                    let result = match &init_error {
                        Some(error) => Err(ComError::ConnectionFailed(error.clone())),
                        None => state.execute(job.kind),
                    };
                    let _ = job.reply.send(result);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    state.release_all();
                    break;
                }
            }
        }
        if initialized {
            // SAFETY: 与成功的 CoInitializeEx 配对；每个成功初始化调用一次 CoUninitialize。
            unsafe { CoUninitialize() };
        }
    }

    /// 处理当前线程消息队列中的全部消息（非阻塞）。
    fn pump_messages() {
        let mut message = MSG::default();
        // SAFETY: message 为有效的 MSG 存储；PeekMessageW 只读取并移除当前线程队列消息。
        while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
            // SAFETY: 消息由 PeekMessageW 填充；TranslateMessage / DispatchMessageW 按 Win32 契约调用。
            unsafe {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }

    /// STA 线程内的对象表、DISPID 缓存与返回值转换。
    struct StaState {
        /// 对象句柄 ID 到 IDispatch 的映射（仅本线程访问）。
        objects: HashMap<u64, IDispatch>,
        /// 「对象 ID + 成员名」到 DISPID 的缓存。
        disp_ids: HashMap<(u64, String), i32>,
        /// 全局对象 ID 分配器。
        next_id: Arc<AtomicU64>,
    }

    impl StaState {
        /// 创建空状态。
        ///
        /// 形参 `next_id`：全局对象 ID 分配器。
        fn new(next_id: Arc<AtomicU64>) -> Self {
            Self {
                objects: HashMap::new(),
                disp_ids: HashMap::new(),
                next_id,
            }
        }

        /// 执行一个任务。
        ///
        /// 形参 `kind`：任务类型。
        fn execute(&mut self, kind: JobKind) -> Result<JobReply, ComError> {
            match kind {
                JobKind::Create { prog_id, id } => self.create_object(&prog_id, id),
                JobKind::Get { object, name } => self.get(&object, &name).map(JobReply::Value),
                JobKind::Put {
                    object,
                    name,
                    value,
                } => self.put(&object, &name, &value).map(|()| JobReply::Unit),
                JobKind::Invoke { object, name, args } => {
                    self.call(&object, &name, &args).map(JobReply::Value)
                }
                JobKind::Release { object } => {
                    self.release(&object);
                    Ok(JobReply::Unit)
                }
                JobKind::Shutdown => Ok(JobReply::Unit),
            }
        }

        /// 创建自动化对象并登记到对象表。
        ///
        /// 形参 `prog_id`：COM 组件 ProgID；
        /// 形参 `id`：预先分配的对象句柄 ID。
        fn create_object(&mut self, prog_id: &str, id: u64) -> Result<JobReply, ComError> {
            let clsid = clsid_from_prog_id(prog_id)
                .map_err(|_| ComError::NotRegistered(prog_id.to_owned()))?;
            // SAFETY: 本线程已按 STA 初始化；clsid 来自注册表；请求 IDispatch 接口。
            let dispatch: IDispatch =
                unsafe { CoCreateInstance(&clsid, None::<&IUnknown>, CLSCTX_ALL) }.map_err(
                    |error| ComError::ConnectionFailed(format!("创建 {prog_id} 失败：{error}")),
                )?;
            let object = ComObject::new(id, prog_id);
            self.objects.insert(id, dispatch);
            Ok(JobReply::Object(object))
        }

        /// 读取属性（DISPATCH_PROPERTYGET）。
        ///
        /// 形参 `object`：目标对象句柄；
        /// 形参 `name`：属性名。
        fn get(&mut self, object: &ComObject, name: &str) -> Result<ComValue, ComError> {
            let dispatch = self.dispatch(object)?;
            let dispid = self.disp_id(object, name, &dispatch)?;
            let params = DISPPARAMS::default();
            let mut result = VARIANT::default();
            let mut excepinfo = EXCEPINFO::default();
            // SAFETY: STA 线程内调用；params 无参数；result / excepinfo 为有效存储；按 DISPID 定位。
            let status = unsafe {
                dispatch.Invoke(
                    dispid,
                    &NULL_IID,
                    LOCALE_USER_DEFAULT,
                    DISPATCH_PROPERTYGET,
                    &params,
                    Some(std::ptr::from_mut(&mut result)),
                    Some(std::ptr::from_mut(&mut excepinfo)),
                    None,
                )
            };
            let exception = take_exception(&mut excepinfo);
            status.map_err(|error| exception.into_error(name, error))?;
            let label = format!("{}.{}", object.label(), name);
            self.variant_to_value(&result, &label)
        }

        /// 写入属性（DISPATCH_PROPERTYPUT，单参数 + 命名参数 DISPID_PROPERTYPUT）。
        ///
        /// 形参 `object`：目标对象句柄；
        /// 形参 `name`：属性名；
        /// 形参 `value`：写入值。
        fn put(
            &mut self,
            object: &ComObject,
            name: &str,
            value: &ComValue,
        ) -> Result<(), ComError> {
            let dispatch = self.dispatch(object)?;
            let dispid = self.disp_id(object, name, &dispatch)?;
            let mut variant = self.value_to_variant(value)?;
            let mut named_args = [DISPID_PROPERTYPUT];
            let params = DISPPARAMS {
                rgvarg: std::ptr::from_mut(&mut variant),
                rgdispidNamedArgs: named_args.as_mut_ptr(),
                cArgs: 1,
                cNamedArgs: 1,
            };
            let mut excepinfo = EXCEPINFO::default();
            // SAFETY: STA 线程内调用；参数 VARIANT 与命名参数数组存活至调用结束；无返回值。
            let status = unsafe {
                dispatch.Invoke(
                    dispid,
                    &NULL_IID,
                    LOCALE_USER_DEFAULT,
                    DISPATCH_PROPERTYPUT,
                    &params,
                    None,
                    Some(std::ptr::from_mut(&mut excepinfo)),
                    None,
                )
            };
            let exception = take_exception(&mut excepinfo);
            status.map_err(|error| exception.into_error(name, error))
        }

        /// 调用方法或取值（DISPATCH_METHOD | DISPATCH_PROPERTYGET）。
        ///
        /// 源 Java 侧 SWT `OleAutomation.invoke` 同时置 METHOD 与 PROPERTYGET 位，
        /// 因此 CodeSoft 的 `Documents`/`ActiveDocument`/变量 `value` 等成员均走本路径。
        ///
        /// 形参 `object`：目标对象句柄；
        /// 形参 `name`：方法/属性名；
        /// 形参 `args`：按源顺序传入的参数。
        fn call(
            &mut self,
            object: &ComObject,
            name: &str,
            args: &[ComValue],
        ) -> Result<ComValue, ComError> {
            let dispatch = self.dispatch(object)?;
            let dispid = self.disp_id(object, name, &dispatch)?;
            let mut variants = self.build_args(args)?;
            let c_args = u32::try_from(variants.len())
                .map_err(|_| ComError::Invoke("COM 参数数量超出 u32".to_owned()))?;
            let params = DISPPARAMS {
                rgvarg: if variants.is_empty() {
                    std::ptr::null_mut()
                } else {
                    variants.as_mut_ptr()
                },
                rgdispidNamedArgs: std::ptr::null_mut(),
                cArgs: c_args,
                cNamedArgs: 0,
            };
            let mut result = VARIANT::default();
            let mut excepinfo = EXCEPINFO::default();
            // SAFETY: STA 线程内调用；参数数组存活至调用结束；result / excepinfo 为有效存储。
            let status = unsafe {
                dispatch.Invoke(
                    dispid,
                    &NULL_IID,
                    LOCALE_USER_DEFAULT,
                    DISPATCH_METHOD | DISPATCH_PROPERTYGET,
                    &params,
                    Some(std::ptr::from_mut(&mut result)),
                    Some(std::ptr::from_mut(&mut excepinfo)),
                    None,
                )
            };
            let exception = take_exception(&mut excepinfo);
            status.map_err(|error| exception.into_error(name, error))?;
            let label = format!("{}.{}", object.label(), name);
            self.variant_to_value(&result, &label)
        }

        /// 释放对象句柄并从对象表、DISPID 缓存中移除（幂等）。
        ///
        /// 形参 `object`：待释放的对象句柄。
        fn release(&mut self, object: &ComObject) {
            self.objects.remove(&object.id());
            self.disp_ids.retain(|(id, _), _| *id != object.id());
        }

        /// 释放全部对象与缓存（线程退出前调用）。
        fn release_all(&mut self) {
            self.disp_ids.clear();
            self.objects.clear();
        }

        /// 取得对象句柄对应的 IDispatch 克隆（AddRef，调用后自动释放）。
        ///
        /// 形参 `object`：目标对象句柄。
        fn dispatch(&self, object: &ComObject) -> Result<IDispatch, ComError> {
            self.objects
                .get(&object.id())
                .cloned()
                .ok_or_else(|| ComError::Invoke(format!("COM 对象 {object} 不存在或已释放")))
        }

        /// 解析成员名的 DISPID，命中缓存时直接复用。
        ///
        /// 形参 `object`：目标对象句柄（缓存键的一部分）；
        /// 形参 `name`：成员名；
        /// 形参 `dispatch`：目标对象的 IDispatch。
        fn disp_id(
            &mut self,
            object: &ComObject,
            name: &str,
            dispatch: &IDispatch,
        ) -> Result<i32, ComError> {
            let key = (object.id(), name.to_owned());
            if let Some(dispid) = self.disp_ids.get(&key) {
                return Ok(*dispid);
            }
            let wide = wide_null(name);
            let names = [PCWSTR::from_raw(wide.as_ptr())];
            let mut dispid = 0;
            // SAFETY: wide 以 NUL 结尾且存活至调用结束；names 指向该宽字符串。
            unsafe {
                dispatch.GetIDsOfNames(
                    &NULL_IID,
                    names.as_ptr(),
                    1,
                    LOCALE_USER_DEFAULT,
                    &mut dispid,
                )
            }
            .map_err(|error| ComError::Invoke(format!("未知的 COM 成员 {name}：{error}")))?;
            self.disp_ids.insert(key, dispid);
            Ok(dispid)
        }

        /// 构建 DISPPARAMS 参数数组：COM 要求实参按逆序存放（最后一个实参在最前）。
        ///
        /// 形参 `args`：按源调用顺序排列的参数。
        fn build_args(&self, args: &[ComValue]) -> Result<Vec<VARIANT>, ComError> {
            let mut variants = Vec::with_capacity(args.len());
            for arg in args.iter().rev() {
                variants.push(self.value_to_variant(arg)?);
            }
            Ok(variants)
        }

        /// 把端口值转换为 VARIANT 参数。
        ///
        /// 形参 `value`：待转换的端口值。
        fn value_to_variant(&self, value: &ComValue) -> Result<VARIANT, ComError> {
            match value {
                ComValue::Empty => Ok(VARIANT::default()),
                ComValue::Null => Ok(null_variant()),
                ComValue::Bool(value) => Ok((*value).into()),
                ComValue::Int(value) => match i32::try_from(*value) {
                    Ok(value) => Ok(value.into()),
                    Err(_) => Ok((*value).into()),
                },
                ComValue::Double(value) => Ok((*value).into()),
                ComValue::String(value) => Ok(value.as_str().into()),
                ComValue::Object(object) => {
                    let dispatch = self.objects.get(&object.id()).ok_or_else(|| {
                        ComError::Invoke(format!("COM 对象 {object} 不存在或已释放"))
                    })?;
                    Ok(dispatch.clone().into())
                }
                ComValue::ByRef(_) => Err(ComError::Invoke("不支持 VT_BYREF 参数".to_owned())),
            }
        }

        /// 把 VARIANT 返回值转换为端口值。
        ///
        /// 形参 `variant`：Invoke 填充的返回值；
        /// 形参 `label`：返回值若为对象时使用的诊断标签前缀。
        fn variant_to_value(
            &mut self,
            variant: &VARIANT,
            label: &str,
        ) -> Result<ComValue, ComError> {
            self.variant_to_value_at(variant, label, 0)
        }

        /// 带嵌套深度的 VARIANT 转换（VT_BYREF|VT_VARIANT 递归解引用）。
        ///
        /// 形参 `variant`：待转换的 VARIANT；
        /// 形参 `label`：对象标签前缀；
        /// 形参 `depth`：已解引用的 BYREF 层数。
        fn variant_to_value_at(
            &mut self,
            variant: &VARIANT,
            label: &str,
            depth: u8,
        ) -> Result<ComValue, ComError> {
            if depth > MAX_BYREF_DEPTH {
                return Err(ComError::Invoke("VT_BYREF 嵌套过深".to_owned()));
            }
            let vt = variant.vt();
            if vt.0 & VT_BYREF.0 != 0 {
                let base = VARENUM(vt.0 & !VT_BYREF.0);
                return self.byref_to_value(variant, base, label, depth);
            }
            match vt {
                VT_EMPTY => Ok(ComValue::Empty),
                VT_NULL => Ok(ComValue::Null),
                VT_BOOL => {
                    // SAFETY: vt 为 VT_BOOL，boolVal 是活动字段（VARIANT_BOOL 非零即真）。
                    let raw = unsafe { variant.Anonymous.Anonymous.Anonymous.boolVal.0 };
                    Ok(ComValue::Bool(raw != 0))
                }
                VT_I2 => {
                    // SAFETY: vt 为 VT_I2，iVal 是活动字段。
                    let value = unsafe { variant.Anonymous.Anonymous.Anonymous.iVal };
                    Ok(ComValue::Int(i64::from(value)))
                }
                VT_I4 => {
                    // SAFETY: vt 为 VT_I4，lVal 是活动字段。
                    let value = unsafe { variant.Anonymous.Anonymous.Anonymous.lVal };
                    Ok(ComValue::Int(i64::from(value)))
                }
                VT_I8 => {
                    // SAFETY: vt 为 VT_I8，llVal 是活动字段。
                    let value = unsafe { variant.Anonymous.Anonymous.Anonymous.llVal };
                    Ok(ComValue::Int(value))
                }
                VT_UI1 => {
                    // SAFETY: vt 为 VT_UI1，bVal 是活动字段。
                    let value = unsafe { variant.Anonymous.Anonymous.Anonymous.bVal };
                    Ok(ComValue::Int(i64::from(value)))
                }
                VT_UI2 => {
                    // SAFETY: vt 为 VT_UI2，uiVal 是活动字段。
                    let value = unsafe { variant.Anonymous.Anonymous.Anonymous.uiVal };
                    Ok(ComValue::Int(i64::from(value)))
                }
                VT_UI4 => {
                    // SAFETY: vt 为 VT_UI4，ulVal 是活动字段。
                    let value = unsafe { variant.Anonymous.Anonymous.Anonymous.ulVal };
                    Ok(ComValue::Int(i64::from(value)))
                }
                VT_UI8 => {
                    // SAFETY: vt 为 VT_UI8，ullVal 是活动字段。
                    let value = unsafe { variant.Anonymous.Anonymous.Anonymous.ullVal };
                    match i64::try_from(value) {
                        Ok(value) => Ok(ComValue::Int(value)),
                        // 超出 i64 范围的无符号整数退化为浮点，避免截断。
                        Err(_) => Ok(ComValue::Double(value as f64)),
                    }
                }
                VT_R4 => {
                    // SAFETY: vt 为 VT_R4，fltVal 是活动字段。
                    let value = unsafe { variant.Anonymous.Anonymous.Anonymous.fltVal };
                    Ok(ComValue::Double(f64::from(value)))
                }
                VT_R8 => {
                    // SAFETY: vt 为 VT_R8，dblVal 是活动字段。
                    let value = unsafe { variant.Anonymous.Anonymous.Anonymous.dblVal };
                    Ok(ComValue::Double(value))
                }
                VT_DATE => {
                    // SAFETY: vt 为 VT_DATE，date 是活动字段（OLE 自动化日期）。
                    let value = unsafe { variant.Anonymous.Anonymous.Anonymous.date };
                    Ok(ComValue::Double(value))
                }
                VT_BSTR => {
                    // SAFETY: vt 为 VT_BSTR，bstrVal 是活动字段；仅借用，随 VARIANT 释放。
                    let text = unsafe { variant.Anonymous.Anonymous.Anonymous.bstrVal.to_string() };
                    Ok(ComValue::String(text))
                }
                VT_DISPATCH => {
                    let dispatch = IDispatch::try_from(variant).map_err(|error| {
                        ComError::Invoke(format!("VT_DISPATCH 读取失败：{error}"))
                    })?;
                    Ok(ComValue::Object(
                        self.intern_object(dispatch, label.to_owned()),
                    ))
                }
                VT_UNKNOWN => {
                    let unknown = IUnknown::try_from(variant).map_err(|error| {
                        ComError::Invoke(format!("VT_UNKNOWN 读取失败：{error}"))
                    })?;
                    let dispatch: IDispatch = unknown.cast().map_err(|error| {
                        ComError::Invoke(format!("VT_UNKNOWN 转换为 IDispatch 失败：{error}"))
                    })?;
                    Ok(ComValue::Object(
                        self.intern_object(dispatch, label.to_owned()),
                    ))
                }
                VT_ERROR => {
                    // SAFETY: vt 为 VT_ERROR，scode 是活动字段。
                    let code = unsafe { variant.Anonymous.Anonymous.Anonymous.scode };
                    Err(ComError::Invoke(format!(
                        "COM 返回错误码 0x{:08X}",
                        code as u32
                    )))
                }
                other => Err(ComError::Invoke(format!(
                    "不支持的 COM 返回值类型 0x{:04X}",
                    other.0
                ))),
            }
        }

        /// 解引用 VT_BYREF 返回值。
        ///
        /// 形参 `variant`：带 BYREF 标记的 VARIANT；
        /// 形参 `base`：去掉 BYREF 标记后的基础类型；
        /// 形参 `label`：对象标签前缀；
        /// 形参 `depth`：已解引用层数。
        fn byref_to_value(
            &mut self,
            variant: &VARIANT,
            base: VARENUM,
            label: &str,
            depth: u8,
        ) -> Result<ComValue, ComError> {
            match base {
                VT_VARIANT => {
                    // SAFETY: vt 为 VT_VARIANT|VT_BYREF，pvarVal 是活动字段。
                    let pointer = unsafe { variant.Anonymous.Anonymous.Anonymous.pvarVal };
                    // SAFETY: 服务端保证引用在 Invoke 返回后的转换期间有效；仅读取。
                    let inner = unsafe { pointer.as_ref() }.ok_or_else(|| {
                        ComError::Invoke("VT_BYREF|VT_VARIANT 指针为空".to_owned())
                    })?;
                    self.variant_to_value_at(inner, label, depth + 1)
                }
                VT_I2 => byref_value(
                    // SAFETY: vt 为 VT_I2|VT_BYREF，piVal 是活动字段。
                    unsafe { variant.Anonymous.Anonymous.Anonymous.piVal },
                    |value: i16| ComValue::Int(i64::from(value)),
                ),
                VT_I4 => byref_value(
                    // SAFETY: vt 为 VT_I4|VT_BYREF，plVal 是活动字段。
                    unsafe { variant.Anonymous.Anonymous.Anonymous.plVal },
                    |value: i32| ComValue::Int(i64::from(value)),
                ),
                VT_I8 => byref_value(
                    // SAFETY: vt 为 VT_I8|VT_BYREF，pllVal 是活动字段。
                    unsafe { variant.Anonymous.Anonymous.Anonymous.pllVal },
                    ComValue::Int,
                ),
                VT_UI1 => byref_value(
                    // SAFETY: vt 为 VT_UI1|VT_BYREF，pbVal 是活动字段。
                    unsafe { variant.Anonymous.Anonymous.Anonymous.pbVal },
                    |value: u8| ComValue::Int(i64::from(value)),
                ),
                VT_UI2 => byref_value(
                    // SAFETY: vt 为 VT_UI2|VT_BYREF，puiVal 是活动字段。
                    unsafe { variant.Anonymous.Anonymous.Anonymous.puiVal },
                    |value: u16| ComValue::Int(i64::from(value)),
                ),
                VT_UI4 => byref_value(
                    // SAFETY: vt 为 VT_UI4|VT_BYREF，pulVal 是活动字段。
                    unsafe { variant.Anonymous.Anonymous.Anonymous.pulVal },
                    |value: u32| ComValue::Int(i64::from(value)),
                ),
                VT_UI8 => byref_value(
                    // SAFETY: vt 为 VT_UI8|VT_BYREF，pullVal 是活动字段。
                    unsafe { variant.Anonymous.Anonymous.Anonymous.pullVal },
                    |value: u64| match i64::try_from(value) {
                        Ok(value) => ComValue::Int(value),
                        Err(_) => ComValue::Double(value as f64),
                    },
                ),
                VT_R4 => byref_value(
                    // SAFETY: vt 为 VT_R4|VT_BYREF，pfltVal 是活动字段。
                    unsafe { variant.Anonymous.Anonymous.Anonymous.pfltVal },
                    |value: f32| ComValue::Double(f64::from(value)),
                ),
                VT_R8 => byref_value(
                    // SAFETY: vt 为 VT_R8|VT_BYREF，pdblVal 是活动字段。
                    unsafe { variant.Anonymous.Anonymous.Anonymous.pdblVal },
                    ComValue::Double,
                ),
                VT_DATE => byref_value(
                    // SAFETY: vt 为 VT_DATE|VT_BYREF，pdate 是活动字段。
                    unsafe { variant.Anonymous.Anonymous.Anonymous.pdate },
                    ComValue::Double,
                ),
                VT_BOOL => byref_value(
                    // SAFETY: vt 为 VT_BOOL|VT_BYREF，pboolVal 是活动字段。
                    unsafe { variant.Anonymous.Anonymous.Anonymous.pboolVal },
                    |value: VARIANT_BOOL| ComValue::Bool(value.0 != 0),
                ),
                VT_BSTR => {
                    // SAFETY: vt 为 VT_BSTR|VT_BYREF，pbstrVal 是活动字段。
                    let pointer = unsafe { variant.Anonymous.Anonymous.Anonymous.pbstrVal };
                    // SAFETY: 服务端保证引用在转换期间有效；仅读取，不取得 BSTR 所有权。
                    match unsafe { pointer.as_ref() } {
                        Some(text) => Ok(ComValue::String(text.to_string())),
                        None => Err(ComError::Invoke("VT_BYREF|VT_BSTR 指针为空".to_owned())),
                    }
                }
                VT_DISPATCH => {
                    // SAFETY: vt 为 VT_DISPATCH|VT_BYREF，ppdispVal 是活动字段。
                    let pointer = unsafe { variant.Anonymous.Anonymous.Anonymous.ppdispVal };
                    // SAFETY: 服务端保证引用在转换期间有效；克隆时 AddRef。
                    let dispatch = match unsafe { pointer.as_ref() } {
                        Some(Some(dispatch)) => dispatch.clone(),
                        _ => {
                            return Err(ComError::Invoke(
                                "VT_BYREF|VT_DISPATCH 指针为空".to_owned(),
                            ));
                        }
                    };
                    Ok(ComValue::Object(
                        self.intern_object(dispatch, label.to_owned()),
                    ))
                }
                VT_UNKNOWN => {
                    // SAFETY: vt 为 VT_UNKNOWN|VT_BYREF，ppunkVal 是活动字段。
                    let pointer = unsafe { variant.Anonymous.Anonymous.Anonymous.ppunkVal };
                    // SAFETY: 服务端保证引用在转换期间有效；克隆时 AddRef。
                    let unknown = match unsafe { pointer.as_ref() } {
                        Some(Some(unknown)) => unknown.clone(),
                        _ => {
                            return Err(ComError::Invoke(
                                "VT_BYREF|VT_UNKNOWN 指针为空".to_owned(),
                            ));
                        }
                    };
                    let dispatch: IDispatch = unknown.cast().map_err(|error| {
                        ComError::Invoke(format!(
                            "VT_BYREF|VT_UNKNOWN 转换为 IDispatch 失败：{error}"
                        ))
                    })?;
                    Ok(ComValue::Object(
                        self.intern_object(dispatch, label.to_owned()),
                    ))
                }
                other => Err(ComError::Invoke(format!(
                    "不支持的 VT_BYREF 返回值类型 0x{:04X}",
                    other.0
                ))),
            }
        }

        /// 登记一个来自返回值的对象并分配句柄。
        ///
        /// 形参 `dispatch`：返回的对象接口（所有权移入对象表）；
        /// 形参 `label`：诊断标签。
        fn intern_object(&mut self, dispatch: IDispatch, label: String) -> ComObject {
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let object = ComObject::new(id, label);
            self.objects.insert(id, dispatch);
            object
        }
    }

    /// 读取 VT_BYREF 指针并映射为端口值；空指针按异常服务端处理。
    ///
    /// 形参 `pointer`：服务端返回的按引用指针；
    /// 形参 `map`：把指针指向的标量映射为端口值。
    fn byref_value<T: Copy>(
        pointer: *const T,
        map: impl FnOnce(T) -> ComValue,
    ) -> Result<ComValue, ComError> {
        // SAFETY: 调用方只在本 VARIANT 的活动按引用字段上调用；服务端保证指针在转换期间有效。
        match unsafe { pointer.as_ref() } {
            Some(value) => Ok(map(*value)),
            None => Err(ComError::Invoke("VT_BYREF 指针为空".to_owned())),
        }
    }

    /// 构造 VT_NULL 变体（不携带所有权载荷）。
    fn null_variant() -> VARIANT {
        // VT_NULL 无载荷：直接以零初始化字段构造，避免改写已初始化的变体。
        VARIANT {
            Anonymous: VARIANT_0 {
                Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                    vt: VT_NULL,
                    wReserved1: 0,
                    wReserved2: 0,
                    wReserved3: 0,
                    Anonymous: VARIANT_0_0_0::default(),
                }),
            },
        }
    }

    /// 把 Rust 字符串编码为以 NUL 结尾的 UTF-16，供 Win32 宽字符 API 使用。
    ///
    /// 形参 `text`：待编码文本。
    fn wide_null(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// 查询 ProgID 对应的 CLSID。
    ///
    /// 形参 `prog_id`：COM 组件 ProgID。
    fn clsid_from_prog_id(prog_id: &str) -> Result<GUID, String> {
        let wide = wide_null(prog_id);
        // SAFETY: wide 以 NUL 结尾且在调用期间存活；CLSIDFromProgID 只读取注册表。
        unsafe { CLSIDFromProgID(PCWSTR::from_raw(wide.as_ptr())) }
            .map_err(|error| format!("{error}"))
    }

    /// 服务端通过 EXCEPINFO 交回的异常信息（字符串所有权已取走，随 BSTR Drop 释放）。
    struct ExceptionInfo {
        /// 异常来源（通常为服务端 ProgID）。
        source: Option<String>,
        /// 异常描述。
        description: Option<String>,
        /// 帮助文件路径。
        help: Option<String>,
    }

    impl ExceptionInfo {
        /// 组合为调用失败诊断。
        ///
        /// 形参 `member`：成员名；
        /// 形参 `error`：Invoke 返回的 HRESULT 错误。
        fn into_error(self, member: &str, error: WinError) -> ComError {
            let mut detail = self.description.unwrap_or_else(|| error.to_string());
            if let Some(source) = self.source {
                detail = format!("{source}: {detail}");
            }
            if let Some(help) = self.help {
                detail = format!("{detail}（帮助：{help}）");
            }
            ComError::Invoke(format!("{member}: {detail}"))
        }
    }

    /// 取走 EXCEPINFO 中的 BSTR（ManuallyDrop，需且仅需取走一次）。
    ///
    /// 形参 `excepinfo`：Invoke 填充的异常信息结构。
    fn take_exception(excepinfo: &mut EXCEPINFO) -> ExceptionInfo {
        ExceptionInfo {
            source: non_empty(take_excepinfo_bstr(&mut excepinfo.bstrSource)),
            description: non_empty(take_excepinfo_bstr(&mut excepinfo.bstrDescription)),
            help: non_empty(take_excepinfo_bstr(&mut excepinfo.bstrHelpFile)),
        }
    }

    /// 取走单个 EXCEPINFO BSTR 字段并转为字符串。
    ///
    /// 形参 `field`：EXCEPINFO 的 `ManuallyDrop<BSTR>` 字段。
    fn take_excepinfo_bstr(field: &mut ManuallyDrop<BSTR>) -> String {
        // SAFETY: 该字段由 Invoke 填充，且每个字段只在此处取走一次；取走后由 BSTR 的
        // Drop 调用 SysFreeString 释放，不会二次释放。
        let bstr = unsafe { ManuallyDrop::take(field) };
        bstr.to_string()
    }

    /// 空字符串归一为 `None`。
    ///
    /// 形参 `text`：待归一文本。
    fn non_empty(text: String) -> Option<String> {
        if text.is_empty() { None } else { Some(text) }
    }

    /// Windows COM 后端单元测试。
    #[cfg(test)]
    mod tests {
        use std::sync::Arc;
        use std::sync::atomic::AtomicU64;
        use std::time::{Duration, Instant};

        use ol_print::engine::com::{ComBackend, ComError, ComValue};
        use windows::Win32::System::Variant::{VT_BOOL, VT_BSTR, VT_I4, VT_I8, VT_NULL, VT_R8};

        use super::{StaState, WindowsComBackend};

        /// 构造只用于值转换测试的 STA 状态（不初始化 COM）。
        fn state() -> StaState {
            StaState::new(Arc::new(AtomicU64::new(1)))
        }

        /// 往返转换一个端口值。
        fn roundtrip(value: ComValue) -> ComValue {
            let mut state = state();
            let variant = state.value_to_variant(&value).expect("值转 VARIANT 应成功");
            state
                .variant_to_value(&variant, "Test.Value")
                .expect("VARIANT 转回应成功")
        }

        #[test]
        fn should_roundtrip_scalar_values_through_variants() {
            assert_eq!(roundtrip(ComValue::Empty), ComValue::Empty);
            assert_eq!(roundtrip(ComValue::Null), ComValue::Null);
            assert_eq!(roundtrip(ComValue::Bool(true)), ComValue::Bool(true));
            assert_eq!(roundtrip(ComValue::Bool(false)), ComValue::Bool(false));
            assert_eq!(roundtrip(ComValue::Int(7)), ComValue::Int(7));
            assert_eq!(roundtrip(ComValue::Int(-3)), ComValue::Int(-3));
            let large = i64::from(i32::MAX) + 1;
            assert_eq!(roundtrip(ComValue::Int(large)), ComValue::Int(large));
            assert_eq!(roundtrip(ComValue::Double(1.25)), ComValue::Double(1.25));
            let text = String::from("标签\u{4e2d}\u{1F600}");
            assert_eq!(
                roundtrip(ComValue::String(text.clone())),
                ComValue::String(text)
            );
        }

        #[test]
        fn should_map_variant_types_like_source_java_ints() {
            let state = state();
            let small = state
                .value_to_variant(&ComValue::Int(7))
                .expect("小整数应成功");
            assert_eq!(small.vt(), VT_I4);
            let large = state
                .value_to_variant(&ComValue::Int(i64::from(i32::MAX) + 1))
                .expect("大整数应成功");
            assert_eq!(large.vt(), VT_I8);
            let null = state
                .value_to_variant(&ComValue::Null)
                .expect("VT_NULL 应成功");
            assert_eq!(null.vt(), VT_NULL);
            let boolean = state
                .value_to_variant(&ComValue::Bool(true))
                .expect("布尔应成功");
            assert_eq!(boolean.vt(), VT_BOOL);
            let double = state
                .value_to_variant(&ComValue::Double(2.5))
                .expect("浮点应成功");
            assert_eq!(double.vt(), VT_R8);
            let text = state
                .value_to_variant(&ComValue::String(String::from("x")))
                .expect("字符串应成功");
            assert_eq!(text.vt(), VT_BSTR);
        }

        #[test]
        fn should_reject_byref_arguments_like_source_never_using_them() {
            let state = state();
            match state.value_to_variant(&ComValue::ByRef(Box::new(ComValue::Int(1)))) {
                Ok(_) => panic!("VT_BYREF 参数应被拒绝"),
                Err(error) => {
                    assert_eq!(error, ComError::Invoke("不支持 VT_BYREF 参数".to_owned()))
                }
            }
        }

        #[test]
        fn should_reverse_dispatch_arguments() {
            let state = state();
            let variants = state
                .build_args(&[
                    ComValue::Int(1),
                    ComValue::String(String::from("b")),
                    ComValue::Bool(true),
                ])
                .expect("参数转换应成功");
            assert_eq!(variants.len(), 3);
            assert_eq!(variants[0].vt(), VT_BOOL);
            assert_eq!(variants[1].vt(), VT_BSTR);
            assert_eq!(variants[2].vt(), VT_I4);
        }

        #[test]
        fn should_map_unregistered_prog_id_to_not_registered() {
            let backend = WindowsComBackend::new();
            let prog_id = "OptiLabel.Smoke.NoSuch.ProgId";
            let error = backend
                .create_object(prog_id, Duration::from_secs(5))
                .expect_err("未注册 ProgID 应失败");
            assert_eq!(error, ComError::NotRegistered(prog_id.to_owned()));
            assert!(!backend.is_available(prog_id));
            assert!(!backend.is_available("OptiLabel.Smoke.NoSuch.ProgId.2"));
        }

        #[test]
        fn should_time_out_zero_deadline_and_keep_worker_usable() {
            let backend = WindowsComBackend::new();
            assert_eq!(
                backend.create_object("OptiLabel.Smoke.NoSuch.ProgId", Duration::ZERO),
                Err(ComError::Timeout)
            );
            // 零期限不应破坏工作线程：后续调用仍能创建工作线程并返回未注册分类。
            let error = backend
                .create_object("OptiLabel.Smoke.NoSuch.ProgId", Duration::from_secs(5))
                .expect_err("仍未注册");
            assert!(matches!(error, ComError::NotRegistered(_)));
        }

        #[test]
        fn should_shut_down_sta_thread_promptly_on_drop() {
            let started = Instant::now();
            {
                let backend = WindowsComBackend::new();
                let _ =
                    backend.create_object("OptiLabel.Smoke.NoSuch.ProgId", Duration::from_secs(5));
            }
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "Drop 不应长时间阻塞"
            );
        }

        #[test]
        fn should_drive_real_com_when_smoke_enabled() {
            if std::env::var("OL_COM_SMOKE").as_deref() != Ok("1") {
                eprintln!("SKIP: 未设置 OL_COM_SMOKE=1，跳过真实 COM 探针");
                return;
            }
            let backend = WindowsComBackend::new();
            let timeout = Duration::from_secs(10);
            if !backend.is_available("Scripting.Dictionary") {
                eprintln!("SKIP: 本机未注册 Scripting.Dictionary");
                return;
            }
            let dictionary = backend
                .create_object("Scripting.Dictionary", timeout)
                .expect("创建 Scripting.Dictionary 应成功");
            backend
                .put(&dictionary, "CompareMode", ComValue::Int(1), timeout)
                .expect("写入 CompareMode 应成功");
            assert_eq!(
                backend
                    .get(&dictionary, "CompareMode", timeout)
                    .expect("读取 CompareMode 应成功"),
                ComValue::Int(1)
            );
            let _ = backend
                .call(
                    &dictionary,
                    "Add",
                    vec![ComValue::String(String::from("k")), ComValue::Int(42)],
                    timeout,
                )
                .expect("调用 Add 应成功");
            assert_eq!(
                backend
                    .call(
                        &dictionary,
                        "Exists",
                        vec![ComValue::String(String::from("k"))],
                        timeout,
                    )
                    .expect("调用 Exists 应成功"),
                ComValue::Bool(true)
            );
            assert_eq!(
                backend
                    .get(&dictionary, "Count", timeout)
                    .expect("读取 Count 应成功"),
                ComValue::Int(1)
            );
            let unknown = backend
                .call(&dictionary, "OptiLabelNoSuchMethod", Vec::new(), timeout)
                .expect_err("未知方法应失败");
            match unknown {
                ComError::Invoke(detail) => assert!(detail.contains("OptiLabelNoSuchMethod")),
                other => panic!("期望 Invoke 分类，实际为 {other:?}"),
            }
            backend.release_object(&dictionary);
            let stale = backend
                .get(&dictionary, "Count", timeout)
                .expect_err("已释放对象应失败");
            assert!(matches!(stale, ComError::Invoke(_)));

            if !backend.is_available("WScript.Shell") {
                eprintln!("SKIP: 本机未注册 WScript.Shell，跳过字符串返回值探针");
                return;
            }
            let shell = backend
                .create_object("WScript.Shell", timeout)
                .expect("创建 WScript.Shell 应成功");
            let expanded = backend
                .call(
                    &shell,
                    "ExpandEnvironmentStrings",
                    vec![ComValue::String(String::from("%TEMP%"))],
                    timeout,
                )
                .expect("展开环境变量应成功");
            match expanded {
                ComValue::String(text) => assert!(!text.is_empty()),
                other => panic!("期望字符串返回值，实际为 {}", other.type_name()),
            }
            backend.release_object(&shell);
        }
    }
}

/// 非 Windows 平台的显式不支持实现：项目目标为 Windows，其他平台保持可编译。
#[cfg(not(windows))]
#[allow(dead_code)]
mod platform {
    use std::time::Duration;

    use ol_print::engine::com::{ComBackend, ComError, ComObject, ComValue};

    /// 非 Windows 平台没有 COM 自动化，所有操作明确报不支持。
    pub struct WindowsComBackend;

    impl WindowsComBackend {
        /// 构造占位后端。
        pub fn new() -> Self {
            Self
        }
    }

    impl Default for WindowsComBackend {
        /// 与 [`WindowsComBackend::new`] 等价。
        fn default() -> Self {
            Self::new()
        }
    }

    /// 非 Windows 平台始终不可用。
    impl ComBackend for WindowsComBackend {
        /// 恒返回 `false`。
        ///
        /// 形参 `_prog_id`：COM 组件 ProgID（未使用）。
        fn is_available(&self, _prog_id: &str) -> bool {
            false
        }

        /// 恒返回连接失败。
        ///
        /// 形参 `_prog_id`：COM 组件 ProgID（未使用）；
        /// 形参 `_timeout`：调用超时（未使用）。
        fn create_object(&self, _prog_id: &str, _timeout: Duration) -> Result<ComObject, ComError> {
            Err(unsupported())
        }

        /// 恒返回连接失败。
        ///
        /// 形参 `_object`：目标对象句柄（未使用）；
        /// 形参 `_name`：属性名（未使用）；
        /// 形参 `_timeout`：调用超时（未使用）。
        fn get(
            &self,
            _object: &ComObject,
            _name: &str,
            _timeout: Duration,
        ) -> Result<ComValue, ComError> {
            Err(unsupported())
        }

        /// 恒返回连接失败。
        ///
        /// 形参 `_object`：目标对象句柄（未使用）；
        /// 形参 `_name`：属性名（未使用）；
        /// 形参 `_value`：写入值（未使用）；
        /// 形参 `_timeout`：调用超时（未使用）。
        fn put(
            &self,
            _object: &ComObject,
            _name: &str,
            _value: ComValue,
            _timeout: Duration,
        ) -> Result<(), ComError> {
            Err(unsupported())
        }

        /// 恒返回连接失败。
        ///
        /// 形参 `_object`：目标对象句柄（未使用）；
        /// 形参 `_name`：方法名（未使用）；
        /// 形参 `_args`：参数（未使用）；
        /// 形参 `_timeout`：调用超时（未使用）。
        fn call(
            &self,
            _object: &ComObject,
            _name: &str,
            _args: Vec<ComValue>,
            _timeout: Duration,
        ) -> Result<ComValue, ComError> {
            Err(unsupported())
        }

        /// 非 Windows 平台无对象可释放。
        ///
        /// 形参 `_object`：对象句柄（未使用）。
        fn release_object(&self, _object: &ComObject) {}
    }

    /// 统一的平台不支持错误。
    fn unsupported() -> ComError {
        ComError::ConnectionFailed("当前平台不支持 COM 自动化".to_owned())
    }
}

pub use platform::WindowsComBackend;
