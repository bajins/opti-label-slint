//! 打印回调执行器的本地 HTTP 契约测试。
//!
//! 核心逻辑：用本地 `TcpListener` 启动假回调服务，验证真实阻塞 HTTP 客户端发出的
//! POST 请求——方法、路径、`Content-Type`、`PrintTaskResult` JSON 字段，以及 HTTP 错误
//! 与连接失败被吞掉后仍继续执行后续回调，不依赖真实外网。

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use ol_print::engine::{PrintCallbackExecutor, PrintTaskResult, PrintTaskStatus};
use serde_json::json;

/// 服务端记录到的一次 HTTP 请求快照。
#[derive(Debug, Clone)]
struct RecordedRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl RecordedRequest {
    /// 按小写头名查找请求头值；不存在返回 `None`。
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

/// 本地假回调服务：按路径返回状态码并记录请求，`Drop` 时停止 accept 线程。
struct FakeCallbackServer {
    addr: SocketAddr,
    requests: Receiver<RecordedRequest>,
    stop: Option<mpsc::Sender<()>>,
    handle: Option<JoinHandle<()>>,
}

impl FakeCallbackServer {
    /// 启动假回调服务。
    ///
    /// 形参 `status_for`：根据请求路径（含查询串）返回响应状态码的闭包。
    fn start<F>(status_for: F) -> Self
    where
        F: Fn(&str) -> u16 + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("本地监听端口应可绑定");
        listener
            .set_nonblocking(true)
            .expect("监听端口应可设为非阻塞");
        let addr = listener.local_addr().expect("应能获取监听地址");
        let (requests_tx, requests) = mpsc::channel::<RecordedRequest>();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let status_for: Arc<dyn Fn(&str) -> u16 + Send + Sync> = Arc::new(status_for);
        let handle = thread::spawn(move || {
            let mut connection_handles = Vec::new();
            loop {
                if stop_rx.try_recv().is_ok() {
                    break;
                }
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        // Windows 上 accept 的套接字继承非阻塞标志，这里显式改回阻塞读。
                        stream
                            .set_nonblocking(false)
                            .expect("连接套接字应可设为阻塞");
                        let requests_tx = requests_tx.clone();
                        let status_for = Arc::clone(&status_for);
                        connection_handles.push(thread::spawn(move || {
                            let Some(request) = read_request(&mut stream) else {
                                return;
                            };
                            let status = status_for(&request.path);
                            let _ = requests_tx.send(request);
                            write_response(&mut stream, status);
                        }));
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for handle in connection_handles {
                let _ = handle.join();
            }
        });
        Self {
            addr,
            requests,
            stop: Some(stop_tx),
            handle: Some(handle),
        }
    }

    /// 等待并在超时内返回下一条记录到的请求。
    ///
    /// 超时需大于客户端连接超时（5 秒），给连接失败回退场景留足余量。
    fn next_request(&self) -> RecordedRequest {
        self.requests
            .recv_timeout(Duration::from_secs(15))
            .expect("应在超时前收到回调请求")
    }
}

impl Drop for FakeCallbackServer {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// 在字节切片中查找子序列首次出现的位置。
fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// 从连接读取一个完整 HTTP/1.x 请求（请求头 + Content-Length 正文）。
fn read_request(stream: &mut TcpStream) -> Option<RecordedRequest> {
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let mut raw = Vec::new();
    let mut buffer = [0_u8; 1024];
    // 先读到请求头结束标记，解析出正文长度后再提取正文。
    let header_end = loop {
        if let Some(position) = find_subslice(&raw, b"\r\n\r\n") {
            break position + 4;
        }
        let read = stream.read(&mut buffer).ok()?;
        if read == 0 {
            return None;
        }
        raw.extend_from_slice(&buffer[..read]);
        if raw.len() > 64 * 1024 {
            return None;
        }
    };
    let header_text = String::from_utf8_lossy(&raw[..header_end - 4]).into_owned();
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let path = parts.next()?.to_owned();
    let mut headers = Vec::new();
    let mut content_length = 0_usize;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim().to_owned();
        if name == "content-length" {
            content_length = value.parse().ok()?;
        }
        headers.push((name, value));
    }
    while raw.len() < header_end + content_length {
        let read = stream.read(&mut buffer).ok()?;
        if read == 0 {
            break;
        }
        raw.extend_from_slice(&buffer[..read]);
    }
    let body_end = (header_end + content_length).min(raw.len());
    let body = String::from_utf8_lossy(&raw[header_end..body_end]).into_owned();
    Some(RecordedRequest {
        method,
        path,
        headers,
        body,
    })
}

/// 写入固定长度的 HTTP 响应并关闭连接。
fn write_response(stream: &mut TcpStream, status: u16) {
    let reason = match status {
        200 => "OK",
        500 => "Internal Server Error",
        _ => "Error",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: 2\r\nConnection: close\r\nContent-Type: text/plain\r\n\r\nok"
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

/// 返回一个当前没有进程监听的本地地址（用于模拟连接失败）。
fn closed_local_addr() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("应能绑定临时端口");
    let addr = listener.local_addr().expect("应能获取监听地址");
    drop(listener);
    addr
}

fn fail_result() -> PrintTaskResult {
    PrintTaskResult {
        task_id: Some("call-fail".to_owned()),
        status: PrintTaskStatus::Fail,
        result_msg: Some("打印失败: 缺纸".to_owned()),
        create_time: 1_700_000_000_000,
        finish_time: 1_700_000_000_500,
    }
}

fn success_result(order: i64) -> PrintTaskResult {
    PrintTaskResult {
        task_id: Some(format!("call-ok-{order}")),
        status: PrintTaskStatus::Success,
        result_msg: Some("打印成功".to_owned()),
        create_time: 1_700_000_001_000 + order,
        finish_time: 1_700_000_001_500 + order,
    }
}

#[test]
fn should_callback_post_json_and_swallow_failure() {
    let server =
        FakeCallbackServer::start(|path| if path.starts_with("/fail") { 500 } else { 200 });
    let executor = PrintCallbackExecutor::new();
    let failed = fail_result();
    let succeeded = success_result(1);

    // 先投递 500 失败回调，再投递正常回调；前者失败应被吞掉且不阻塞后者。
    executor.callback(
        Some(&format!("http://{}/fail?task=1", server.addr)),
        Some(&failed),
    );
    executor.callback(
        Some(&format!("http://{}/callback/print?x=1", server.addr)),
        Some(&succeeded),
    );

    let first = server.next_request();
    assert_eq!(first.method, "POST");
    assert_eq!(first.path, "/fail?task=1");
    assert_eq!(first.header("content-type"), Some("application/json"));
    let first_body: PrintTaskResult =
        serde_json::from_str(&first.body).expect("失败回调体应为 PrintTaskResult JSON");
    assert_eq!(first_body, failed);

    let second = server.next_request();
    assert_eq!(second.method, "POST");
    assert_eq!(second.path, "/callback/print?x=1");
    assert_eq!(second.header("content-type"), Some("application/json"));
    let second_json: serde_json::Value =
        serde_json::from_str(&second.body).expect("成功回调体应为 JSON");
    assert_eq!(
        second_json,
        json!({
            "taskId": "call-ok-1",
            "status": "SUCCESS",
            "resultMsg": "打印成功",
            "createTime": 1_700_000_001_001_i64,
            "finishTime": 1_700_000_001_501_i64
        })
    );
    let second_body: PrintTaskResult =
        serde_json::from_str(&second.body).expect("成功回调体应为 PrintTaskResult JSON");
    assert_eq!(second_body, succeeded);
}

#[test]
fn should_swallow_connection_failure_and_continue() {
    let server = FakeCallbackServer::start(|_| 200);
    let executor = PrintCallbackExecutor::new();
    let dead_addr = closed_local_addr();
    let result = success_result(2);

    executor.callback(Some(&format!("http://{dead_addr}/dead")), Some(&result));
    executor.callback(
        Some(&format!("http://{}/after-dead", server.addr)),
        Some(&result),
    );

    let request = server.next_request();
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/after-dead");
    let body: PrintTaskResult =
        serde_json::from_str(&request.body).expect("回调体应为 PrintTaskResult JSON");
    assert_eq!(body, result);
}
