//! 打印任务结果回调执行器：单线程串行投递、超时控制与失败吞掉。
//!
//! 核心逻辑对齐源 `PrintCallbackExecutor`：
//! - `callback` 只做参数过滤与入队，立即返回，不阻塞调用方；
//! - 后台名为 `print-callback` 的单线程工作线程按入队顺序串行执行回调，
//!   使慢回调或失败回调不占用打印线程、不并发冲击调用方；
//! - 线程内惰性构造阻塞 HTTP 客户端（连接超时 5 秒、请求总超时 10 秒），
//!   以 `POST` + `Content-Type: application/json` 发送 `PrintTaskResult` JSON；
//! - 回调失败（序列化、网络、非 2xx 响应）仅 `warn!` 记录，不抛异常、不影响后续回调；
//! - 线程句柄在析构时直接脱离（不 join），不阻塞进程退出。

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use reqwest::blocking::Client;
use reqwest::header::CONTENT_TYPE;
use tracing::warn;

use crate::engine::task_types::PrintTaskResult;

/// 回调连接超时：建立 TCP 连接最多等待 5 秒（对齐源 `setConnectTimeout(5000)`）。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// 回调请求总超时：等待响应最多 10 秒（对齐源 `setReadTimeout(10000)`）。
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// 回调工作线程名称，便于线程转储与诊断。
const WORKER_THREAD_NAME: &str = "print-callback";

/// 回调投递闭包类型：形参依次为回调 URL 与 JSON 请求体，返回失败原因。
type Poster = Arc<dyn Fn(&str, &str) -> Result<(), String> + Send + Sync>;

/// 回调队列消息：URL 与待序列化的任务结果（由工作线程串行序列化与发送）。
struct CallbackMessage {
    /// 回调目标地址。
    url: String,
    /// 待回调的打印任务结果快照。
    result: PrintTaskResult,
}

/// 打印回调执行器：持有一条单线程队列与工作线程句柄。
pub struct PrintCallbackExecutor {
    /// 回调队列发送端；线程启动失败时为 `None`，后续回调被安全忽略。
    sender: Option<Sender<CallbackMessage>>,
    /// 工作线程句柄；析构时丢弃以脱离线程，不阻塞进程退出。
    worker: Option<JoinHandle<()>>,
}

impl PrintCallbackExecutor {
    /// 创建回调执行器并启动单线程工作线程。
    ///
    /// 默认投递器在工作者线程内首次回调时惰性构造阻塞 HTTP 客户端，
    /// 不在调用方线程或异步运行时上下文内构造。
    pub fn new() -> Self {
        Self::with_poster(default_poster(CONNECT_TIMEOUT, REQUEST_TIMEOUT))
    }

    /// 异步回调打印结果；URL 为空/`None` 或结果 `None` 时直接忽略。
    ///
    /// 消息入队后立即返回，不阻塞调用方；回调串行执行，失败仅记录警告。
    /// 形参 `callback_url`：回调目标地址，`None` 或空串表示不回调；
    /// 形参 `result`：待回调的打印任务结果，`None` 表示无可回调结果。
    pub fn callback(&self, callback_url: Option<&str>, result: Option<&PrintTaskResult>) {
        let Some(url) = callback_url.filter(|url| !url.is_empty()) else {
            return;
        };
        let Some(result) = result else {
            return;
        };
        let Some(sender) = self.sender.as_ref() else {
            warn!(url, "打印回调执行器不可用，忽略回调, url={url}");
            return;
        };
        let message = CallbackMessage {
            url: url.to_owned(),
            result: result.clone(),
        };
        if let Err(error) = sender.send(message) {
            // 工作线程已退出（仅在进程退出或线程启动失败等异常情况下出现）。
            warn!(url, error = %error, "提交打印回调失败, url={url}");
        }
    }

    /// 使用注入的投递闭包创建工作线程（测试可控制投递行为与耗时）。
    ///
    /// 形参 `poster`：接收回调 URL 与 JSON 请求体并返回投递结果的闭包。
    fn with_poster(poster: Poster) -> Self {
        let (sender, receiver) = mpsc::channel::<CallbackMessage>();
        match thread::Builder::new()
            .name(WORKER_THREAD_NAME.to_owned())
            .spawn(move || worker_loop(receiver, poster))
        {
            Ok(handle) => Self {
                sender: Some(sender),
                worker: Some(handle),
            },
            Err(error) => {
                warn!(error = %error, "启动打印回调线程失败，后续回调将被忽略");
                Self {
                    sender: None,
                    worker: None,
                }
            }
        }
    }

    /// 使用自定义连接/请求超时构造默认 HTTP 投递器（测试缩短超时验证超时行为）。
    ///
    /// 形参 `connect_timeout`：建立连接的最大等待时间；
    /// 形参 `request_timeout`：单次请求的总超时时间。
    #[cfg(test)]
    fn with_http_timeouts(connect_timeout: Duration, request_timeout: Duration) -> Self {
        Self::with_poster(default_poster(connect_timeout, request_timeout))
    }
}

impl Default for PrintCallbackExecutor {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for PrintCallbackExecutor {
    fn drop(&mut self) {
        // 先丢弃发送端，工作线程清空队列后自然退出；再丢弃线程句柄使其脱离，
        // 不 join，避免阻塞调用方线程与进程退出。
        let _ = self.sender.take();
        let _ = self.worker.take();
    }
}

/// 构造默认 HTTP 投递闭包：在工作线程内惰性构造阻塞客户端并 POST JSON。
///
/// 形参 `connect_timeout`：建立连接超时；
/// 形参 `request_timeout`：单次请求总超时。
fn default_poster(connect_timeout: Duration, request_timeout: Duration) -> Poster {
    let http = Arc::new(HttpPoster::new(connect_timeout, request_timeout));
    Arc::new(move |url: &str, body: &str| http.post(url, body))
}

/// 阻塞 HTTP 投递器：首次调用时在调用线程（即工作线程）构造并复用客户端。
struct HttpPoster {
    /// 建立连接超时。
    connect_timeout: Duration,
    /// 单次请求总超时。
    request_timeout: Duration,
    /// 惰性构造的阻塞客户端缓存。
    client: Mutex<Option<Client>>,
}

impl HttpPoster {
    /// 构造尚未创建 HTTP 客户端的投递器。
    ///
    /// 形参 `connect_timeout`：建立连接超时；
    /// 形参 `request_timeout`：单次请求总超时。
    fn new(connect_timeout: Duration, request_timeout: Duration) -> Self {
        Self {
            connect_timeout,
            request_timeout,
            client: Mutex::new(None),
        }
    }

    /// 发送一次 JSON POST；非 2xx 响应按失败返回。
    ///
    /// 形参 `url`：回调目标地址；
    /// 形参 `body`：已序列化的 `PrintTaskResult` JSON 文本。
    fn post(&self, url: &str, body: &str) -> Result<(), String> {
        let client = self.client()?;
        let response = client
            .post(url)
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_owned())
            .send()
            .map_err(|error| format!("请求失败: {error}"))?;
        // 源 `postForObject` 对非 2xx 响应抛异常，这里同样视为回调失败。
        response
            .error_for_status()
            .map(|_| ())
            .map_err(|error| format!("回调响应状态异常: {error}"))
    }

    /// 获取（必要时惰性构造）阻塞 HTTP 客户端。
    ///
    /// 返回构造失败原因文本，失败不会写回缓存以便后续重试。
    fn client(&self) -> Result<Client, String> {
        let mut guard = self.client.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(client) = guard.as_ref() {
            return Ok(client.clone());
        }
        let client = Client::builder()
            .connect_timeout(self.connect_timeout)
            .timeout(self.request_timeout)
            .build()
            .map_err(|error| format!("构建回调 HTTP 客户端失败: {error}"))?;
        *guard = Some(client.clone());
        Ok(client)
    }
}

/// 单线程工作循环：串行取出回调消息，序列化后投递，失败仅记录警告。
///
/// 形参 `receiver`：回调消息队列接收端，发送端全部释放后循环结束；
/// 形参 `poster`：实际执行投递的闭包。
fn worker_loop(receiver: Receiver<CallbackMessage>, poster: Poster) {
    while let Ok(message) = receiver.recv() {
        let body = match serde_json::to_string(&message.result) {
            Ok(body) => body,
            Err(error) => {
                warn!(
                    url = %message.url,
                    task_id = ?message.result.task_id,
                    error = %error,
                    "打印结果回调序列化失败, url={}, taskId={:?}",
                    message.url,
                    message.result.task_id
                );
                continue;
            }
        };
        if let Err(error) = poster(&message.url, &body) {
            // 回调失败属外部系统异常，仅记录警告，不中断后续回调。
            warn!(
                url = %message.url,
                task_id = ?message.result.task_id,
                error = %error,
                "打印结果回调失败, url={}, taskId={:?}",
                message.url,
                message.result.task_id
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use crate::engine::task_types::{PrintTaskResult, PrintTaskStatus};

    use super::{Poster, PrintCallbackExecutor};

    /// 构造成功状态的任务结果，供回调编码断言使用。
    fn success_result(task_id: &str) -> PrintTaskResult {
        PrintTaskResult {
            task_id: Some(task_id.to_owned()),
            status: PrintTaskStatus::Success,
            result_msg: Some("打印成功".to_owned()),
            create_time: 1_700_000_000_000,
            finish_time: 1_700_000_000_500,
        }
    }

    /// 启动接受连接但永不响应的本地服务：返回地址、释放信号发送端与线程句柄。
    fn spawn_hanging_listener() -> (SocketAddr, Sender<()>, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("本地监听端口应可绑定");
        let addr = listener.local_addr().expect("应能获取监听地址");
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let handle = thread::spawn(move || {
            if let Ok((_stream, _)) = listener.accept() {
                // 保持连接打开且不写响应，触发客户端请求超时后再由测试释放。
                let _ = release_rx.recv();
            }
        });
        (addr, release_tx, handle)
    }

    /// 启动返回 200 的本地服务：返回地址、首个请求文本接收端与线程句柄。
    fn spawn_ok_listener() -> (SocketAddr, Receiver<String>, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("本地监听端口应可绑定");
        let addr = listener.local_addr().expect("应能获取监听地址");
        let (request_tx, request_rx) = mpsc::channel::<String>();
        let handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buffer = [0_u8; 2048];
                let read = stream.read(&mut buffer).unwrap_or(0);
                let text = String::from_utf8_lossy(&buffer[..read]).into_owned();
                let _ = request_tx.send(text);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                );
            }
        });
        (addr, request_rx, handle)
    }

    #[test]
    fn should_ignore_blank_url_or_missing_result() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_poster = Arc::clone(&calls);
        let poster: Poster = Arc::new(move |_url, _body| {
            calls_for_poster.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        let executor = PrintCallbackExecutor::with_poster(poster);
        let result = success_result("task-ignored");
        executor.callback(None, Some(&result));
        executor.callback(Some(""), Some(&result));
        executor.callback(Some("http://127.0.0.1/callback"), None);
        thread::sleep(Duration::from_millis(60));
        assert_eq!(calls.load(Ordering::SeqCst), 0, "空 URL 或空结果不应投递");
    }

    #[test]
    fn should_callback_serialize_in_order() {
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let recorded = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let (done_tx, done_rx) = mpsc::channel::<()>();

        let poster: Poster = {
            let active = Arc::clone(&active);
            let max_active = Arc::clone(&max_active);
            let recorded = Arc::clone(&recorded);
            Arc::new(move |url: &str, body: &str| {
                let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_active.fetch_max(current, Ordering::SeqCst);
                // 拉长单次回调耗时，若并发执行则 max_active 必然大于 1。
                thread::sleep(Duration::from_millis(60));
                recorded
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push((url.to_owned(), body.to_owned()));
                active.fetch_sub(1, Ordering::SeqCst);
                let _ = done_tx.send(());
                Ok(())
            })
        };
        let executor = PrintCallbackExecutor::with_poster(poster);
        let results = [
            success_result("task-1"),
            success_result("task-2"),
            success_result("task-3"),
        ];
        let enqueue_started = Instant::now();
        for (index, result) in results.iter().enumerate() {
            executor.callback(Some(&format!("http://callback/{index}")), Some(result));
        }
        assert!(
            enqueue_started.elapsed() < Duration::from_millis(100),
            "callback 投递不应阻塞调用方"
        );
        for _ in &results {
            done_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("回调应在超时前完成");
        }
        let entries = recorded
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let urls: Vec<&str> = entries.iter().map(|(url, _)| url.as_str()).collect();
        assert_eq!(
            urls,
            vec![
                "http://callback/0",
                "http://callback/1",
                "http://callback/2"
            ]
        );
        assert_eq!(max_active.load(Ordering::SeqCst), 1, "回调必须串行执行");
        for (entry, expected) in entries.iter().zip(results.iter()) {
            let body: PrintTaskResult =
                serde_json::from_str(&entry.1).expect("回调体应为 PrintTaskResult JSON");
            assert_eq!(&body, expected);
        }
    }

    #[test]
    fn should_swallow_poster_failure_and_continue() {
        let attempted = Arc::new(Mutex::new(Vec::<String>::new()));
        let (done_tx, done_rx) = mpsc::channel::<String>();
        let poster: Poster = {
            let attempted = Arc::clone(&attempted);
            Arc::new(move |url: &str, _body: &str| {
                attempted
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(url.to_owned());
                let outcome = if url.ends_with("/fail") {
                    Err("模拟回调失败".to_owned())
                } else {
                    Ok(())
                };
                let _ = done_tx.send(url.to_owned());
                outcome
            })
        };
        let executor = PrintCallbackExecutor::with_poster(poster);
        let result = success_result("task-failure");
        executor.callback(Some("http://callback/fail"), Some(&result));
        executor.callback(Some("http://callback/ok"), Some(&result));
        assert_eq!(
            done_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("首个回调应执行"),
            "http://callback/fail"
        );
        assert_eq!(
            done_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("失败后应继续执行后续回调"),
            "http://callback/ok"
        );
        assert_eq!(
            attempted
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_slice(),
            [
                "http://callback/fail".to_owned(),
                "http://callback/ok".to_owned()
            ]
            .as_slice()
        );
    }

    #[test]
    fn should_timeout_when_callback_server_does_not_respond() {
        let (hanging_addr, release, hanging_handle) = spawn_hanging_listener();
        let (ok_addr, request_rx, ok_handle) = spawn_ok_listener();
        let executor = PrintCallbackExecutor::with_http_timeouts(
            Duration::from_millis(300),
            Duration::from_millis(150),
        );
        let result = success_result("task-timeout");
        let started = Instant::now();
        executor.callback(Some(&format!("http://{hanging_addr}/hang")), Some(&result));
        executor.callback(Some(&format!("http://{ok_addr}/ok")), Some(&result));
        let request = request_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("超时后应继续执行后续回调");
        assert!(
            started.elapsed() >= Duration::from_millis(100),
            "首个回调应等待请求超时后才失败"
        );
        assert!(
            request.starts_with("POST /ok HTTP/1.1"),
            "后续回调应正常 POST: {request}"
        );
        let _ = release.send(());
        let _ = hanging_handle.join();
        let _ = ok_handle.join();
    }
}
