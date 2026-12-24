//! Winspool 打印后端：系统打印机枚举与 RAW 指令投递（Windows FFI 白名单模块）。
//!
//! 本模块是 `ol-app` 中除 `native_window.rs` 外唯一允许 `unsafe` 的模块（文件级 allow）；
//! 所有 Win32 调用集中在平台子模块，公开 API 保持安全签名：
//! - [`try_list_printer_names`] / [`list_printer_names`]：`EnumPrintersW` level 2 两次调用
//!   枚举 `PRINTER_ENUM_LOCAL | PRINTER_ENUM_CONNECTIONS`，按系统返回顺序过滤空名并按
//!   名称首次去重；失败按 `GetLastError` 转 `AppError::internal`（文案见 parity）；
//! - [`send_raw`]：`OpenPrinterW` → `StartDocPrinterW`(RAW) → `StartPagePrinter` →
//!   `WritePrinter` 部分写循环 → `EndPagePrinter` → `EndDocPrinter` → `ClosePrinter`；
//!   任一步骤失败由 RAII 守卫结束已打开的页面/文档并关闭句柄；空数据仍创建空作业；
//! - [`WinPrinterLister`] / [`WinRawPrinterBackend`]：分别实现打印机枚举端口与原始发送 trait。
//!
//! 设计意图：Winspool 只在平台层出现一次；上层（系统配置页、P3c Provider）只依赖端口与
//! trait，测试可注入空枚举或伪后端，不需要实体打印机。

#![allow(unsafe_code)]

/// Windows 平台实现：Winspool 枚举与 RAW 打印序列。
#[cfg(windows)]
mod platform {
    use std::collections::HashSet;
    use std::ffi::c_void;
    use std::iter::once;
    use std::mem::size_of;
    use std::slice::from_raw_parts_mut;

    use ol_core::error::AppError;
    use ol_core::print::dispatch::RawPrinterBackend;
    use tracing::warn;
    use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, GetLastError};
    use windows::Win32::Graphics::Printing::{
        ClosePrinter, DOC_INFO_1W, EndDocPrinter, EndPagePrinter, EnumPrintersW, OpenPrinterW,
        PRINTER_ENUM_CONNECTIONS, PRINTER_ENUM_LOCAL, PRINTER_HANDLE, PRINTER_INFO_2W,
        StartDocPrinterW, StartPagePrinter, WritePrinter,
    };
    use windows::core::{Error, PCWSTR, PWSTR};

    use crate::ports::PrinterLister;

    /// `EnumPrintersW` 返回缓冲区不足时的最大重试次数：并发安装打印机可能让需求增长。
    const MAX_ENUM_ATTEMPTS: usize = 4;

    /// 打印机名称为空时的固定错误文案（不触碰 FFI）。
    const EMPTY_PRINTER_NAME: &str = "打印机名称不能为空";

    /// 枚举系统打印机名称。
    ///
    /// 采用两次调用模式：先以空缓冲区取所需字节数（无打印机时 `needed == 0`），再按
    /// 需求分配 `Vec<u64>` 缓冲区（保证 `PRINTER_INFO_2W` 的指针宽度对齐）；若并发变化
    /// 导致 `ERROR_INSUFFICIENT_BUFFER` 且需求增长，按新需求重试有限次数。
    ///
    /// 返回系统返回顺序的打印机名列表：过滤空名、按名称精确去重并保留首次出现。
    pub fn try_list_printer_names() -> Result<Vec<String>, AppError> {
        let flags = PRINTER_ENUM_LOCAL | PRINTER_ENUM_CONNECTIONS;
        let mut needed = 0u32;
        let mut returned = 0u32;
        // SAFETY: 空指针/零长度缓冲区是 Win32 规定的探测用法；needed/returned 是有效输出参数。
        match unsafe { EnumPrintersW(flags, PCWSTR::null(), 2, None, &mut needed, &mut returned) } {
            Ok(()) if needed == 0 => return Ok(Vec::new()),
            Ok(()) => {}
            Err(error) => {
                let code = win32_code(&error);
                // 有打印机时首次调用返回 ERROR_INSUFFICIENT_BUFFER 并写入所需字节数；
                // 其他错误或未给出需求时直接上报。
                if code != ERROR_INSUFFICIENT_BUFFER.0 || needed == 0 {
                    return Err(enum_error(code));
                }
            }
        }
        for _ in 0..MAX_ENUM_ATTEMPTS {
            // 字节容量按 8 字节向上取整到 u64 数量，缓冲区起始地址满足结构体对齐要求。
            let mut buffer = vec![0u64; needed.div_ceil(8) as usize];
            let mut needed_now = 0u32;
            let mut returned_now = 0u32;
            // SAFETY: buffer 独占且实际分配字节数不小于 needed；切片长度取 needed 字节。
            let bytes =
                unsafe { from_raw_parts_mut(buffer.as_mut_ptr().cast::<u8>(), needed as usize) };
            // SAFETY: 切片长度即 cbBuf；needed_now/returned_now 为有效输出参数。
            match unsafe {
                EnumPrintersW(
                    flags,
                    PCWSTR::null(),
                    2,
                    Some(bytes),
                    &mut needed_now,
                    &mut returned_now,
                )
            } {
                Ok(()) => {
                    return Ok(extract_printer_names(
                        &buffer,
                        needed as usize,
                        returned_now,
                    ));
                }
                Err(error) => {
                    let code = win32_code(&error);
                    // 并发安装打印机使需求增长时按新需求重试；否则按错误码上报。
                    if code == ERROR_INSUFFICIENT_BUFFER.0 && needed_now > needed {
                        needed = needed_now;
                        continue;
                    }
                    return Err(enum_error(code));
                }
            }
        }
        // 重试次数耗尽仍不足：返回最后一次错误码，避免无限重试。
        Err(enum_error(ERROR_INSUFFICIENT_BUFFER.0))
    }

    /// 返回系统打印机名称列表；枚举失败记录告警并返回空列表。
    pub fn list_printer_names() -> Vec<String> {
        match try_list_printer_names() {
            Ok(names) => names,
            Err(error) => {
                // 端口语义：枚举失败不阻断系统配置页，退化为空列表。
                warn!("打印机枚举失败，返回空列表: {error}");
                Vec::new()
            }
        }
    }

    /// 系统打印机枚举端口：经 Winspool 枚举本机与已连接打印机。
    pub struct WinPrinterLister;

    impl PrinterLister for WinPrinterLister {
        /// 返回系统打印机名称列表；枚举失败时记录告警并返回空列表。
        fn list_printer_names(&self) -> Vec<String> {
            list_printer_names()
        }
    }

    /// 以 RAW 数据类型把指令字节投递到指定打印机。
    ///
    /// 序列：`OpenPrinterW` → `StartDocPrinterW`(level 1, `RAW`) → `StartPagePrinter` →
    /// `WritePrinter`（按已写字节累积循环）→ `EndPagePrinter` → `EndDocPrinter` →
    /// `ClosePrinter`。任一失败步骤由 RAII 守卫结束已打开的页面/文档并关闭句柄；
    /// 空数据仍创建空作业（Winspool 与源 `SimpleDoc(byte[0])` 同语义，见 parity P-79）。
    ///
    /// 形参 `printer_name`：目标打印机名，空串直接返回错误且不调用 FFI；
    /// 形参 `data`：待发送的原始指令字节。
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "P3c 打印 Provider 接入前仅由测试覆盖")
    )]
    pub fn send_raw(printer_name: &str, data: &[u8]) -> Result<(), AppError> {
        if printer_name.is_empty() {
            return Err(AppError::internal(EMPTY_PRINTER_NAME));
        }
        let name = wide_nul(printer_name);
        let mut opened = PRINTER_HANDLE::default();
        // SAFETY: name 为 NUL 结尾 UTF-16 缓冲区且生命期覆盖调用；opened 是有效输出参数；
        // pDefault 为 None 表示使用默认打印访问权限。
        if let Err(error) = unsafe { OpenPrinterW(PCWSTR(name.as_ptr()), &mut opened, None) } {
            return Err(send_error("打开打印机", printer_name, win32_code(&error)));
        }
        let handle = OpenPrinterHandle(opened);
        let datatype = wide_nul("RAW");
        let doc_info = DOC_INFO_1W {
            // 源使用 JDK DocPrintJob 且未显式命名作业；null 交给假脱机程序生成默认名。
            pDocName: PWSTR::null(),
            pOutputFile: PWSTR::null(),
            pDatatype: PWSTR(datatype.as_ptr().cast_mut()),
        };
        // SAFETY: handle 来自成功的 OpenPrinterW；doc_info 及 pDatatype 指向的宽字符串在
        // 调用期间有效；level 1 对应 DOC_INFO_1W。
        let job_id = unsafe { StartDocPrinterW(handle.0, 1, &doc_info) };
        if job_id == 0 {
            return Err(send_error("开始打印文档", printer_name, last_error_code()));
        }
        let mut session = SpoolSession {
            handle: &handle,
            doc_open: true,
            page_open: false,
        };
        // SAFETY: handle 来自成功的 OpenPrinterW，且当前文档已开始；页面尚未打开，调用层级正确。
        let page_started = unsafe { StartPagePrinter(handle.0) };
        if !page_started.as_bool() {
            // session 尚未标记页面已打开：Drop 只结束文档并关闭句柄。
            return Err(send_error("开始打印页面", printer_name, last_error_code()));
        }
        session.page_open = true;
        write_all(handle.0, printer_name, data)?;
        // 显式结束页面/文档并把失败上抛；未执行的层级由 SpoolSession::drop 兜底。
        session
            .end_page()
            .map_err(|code| send_error("结束打印页面", printer_name, code))?;
        session
            .end_doc()
            .map_err(|code| send_error("结束打印文档", printer_name, code))?;
        Ok(())
    }

    /// Winspool RAW 发送后端：供指令分派器把生成的字节投递为 RAW 作业。
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "P3c 打印 Provider 接入前仅由测试覆盖")
    )]
    pub struct WinRawPrinterBackend;

    impl RawPrinterBackend for WinRawPrinterBackend {
        /// 发送一帧原始指令字节到指定打印机。
        ///
        /// 形参 `printer_name`：目标打印机名；
        /// 形参 `data`：待发送的原始指令字节。
        fn send_raw(&self, printer_name: &str, data: &[u8]) -> Result<(), AppError> {
            self::send_raw(printer_name, data)
        }
    }

    /// 已打开的打印机句柄：Drop 时必然调用一次 `ClosePrinter`，避免失败路径泄漏。
    struct OpenPrinterHandle(PRINTER_HANDLE);

    impl Drop for OpenPrinterHandle {
        /// 关闭句柄；关闭失败无补救手段，交由系统回收。
        fn drop(&mut self) {
            // SAFETY: 句柄来自成功的 OpenPrinterW 且本守卫独占所有权，Drop 恰好执行一次。
            unsafe {
                let _ = ClosePrinter(self.0);
            }
        }
    }

    /// 打印文档/页面的 RAII 状态：Drop 时按打开顺序逆序结束仍打开的层级。
    struct SpoolSession<'a> {
        /// 已打开的打印机句柄；句柄本体由 `OpenPrinterHandle` 负责关闭。
        handle: &'a OpenPrinterHandle,
        /// 文档是否仍未结束。
        doc_open: bool,
        /// 页面是否仍未结束。
        page_open: bool,
    }

    impl SpoolSession<'_> {
        /// 结束当前页面并返回 Win32 错误码；页面未打开时为空操作。
        fn end_page(&mut self) -> Result<(), u32> {
            if !self.page_open {
                return Ok(());
            }
            // 先清除标记再调用：失败时 Drop 不重复调用 EndPagePrinter。
            self.page_open = false;
            // SAFETY: handle 来自成功的 OpenPrinterW；page_open 为真表示页面层级已打开，
            // 且页面/文档层级由本会话独占管理。
            let ended = unsafe { EndPagePrinter(self.handle.0) };
            if ended.as_bool() {
                Ok(())
            } else {
                Err(last_error_code())
            }
        }

        /// 结束当前文档并返回 Win32 错误码；文档未打开时为空操作。
        fn end_doc(&mut self) -> Result<(), u32> {
            if !self.doc_open {
                return Ok(());
            }
            // 先清除标记再调用：失败时 Drop 不重复调用 EndDocPrinter。
            self.doc_open = false;
            // SAFETY: handle 来自成功的 OpenPrinterW；doc_open 为真表示文档层级已打开，
            // 且页面/文档层级由本会话独占管理。
            let ended = unsafe { EndDocPrinter(self.handle.0) };
            if ended.as_bool() {
                Ok(())
            } else {
                Err(last_error_code())
            }
        }
    }

    impl Drop for SpoolSession<'_> {
        /// 清理已打开的页面与文档；错误无处上报，句柄关闭由 `OpenPrinterHandle` 完成。
        fn drop(&mut self) {
            let _ = self.end_page();
            let _ = self.end_doc();
        }
    }

    /// 把全部字节写入已打开的打印作业，支持部分写。
    ///
    /// 形参 `handle`：已打开且已开始文档/页面的打印机句柄；
    /// 形参 `printer_name`：目标打印机名，仅用于错误信息；
    /// 形参 `data`：待写入的原始指令字节。
    fn write_all(handle: PRINTER_HANDLE, printer_name: &str, data: &[u8]) -> Result<(), AppError> {
        let mut offset = 0usize;
        while offset < data.len() {
            // Winspool 单次写入长度为 u32；超大帧按 u32::MAX 分段。
            let chunk_len = (data.len() - offset).min(u32::MAX as usize);
            let mut written = 0u32;
            // SAFETY: handle 已打开且处于文档/页面中；切片起点在 data 范围内且长度
            // chunk_len 不越界；written 是有效输出参数。
            let result = unsafe {
                WritePrinter(
                    handle,
                    data[offset..].as_ptr().cast::<c_void>(),
                    chunk_len as u32,
                    &mut written,
                )
            };
            if !result.as_bool() {
                return Err(send_error("写入打印机", printer_name, last_error_code()));
            }
            // 防止成功却未推进偏移导致死循环；该异常不属于 Win32 失败，使用固定文案而不读
            // 可能为 0 或陈旧的 GetLastError。
            if written == 0 {
                return Err(AppError::internal(format!(
                    "写入打印机失败: 写入未推进（打印机: {printer_name}）"
                )));
            }
            offset += written as usize;
        }
        Ok(())
    }

    /// 从 `EnumPrintersW` 输出缓冲区提取打印机名。
    ///
    /// 形参 `buffer`：按 8 字节对齐的枚举缓冲区；
    /// 形参 `used_bytes`：本次调用实际可用的字节数（cbBuf）；
    /// 形参 `returned`：系统写入的 `PRINTER_INFO_2W` 条目数（pcReturned）。
    ///
    /// 返回系统返回顺序的名称列表：过滤空名与空指针，按名称精确去重并保留首次出现。
    fn extract_printer_names(buffer: &[u64], used_bytes: usize, returned: u32) -> Vec<String> {
        // 防御性裁剪：条目数不得超过缓冲区可容纳的完整结构体数量。
        let entries = (returned as usize).min(used_bytes / size_of::<PRINTER_INFO_2W>());
        let mut names = Vec::with_capacity(entries);
        let mut seen = HashSet::with_capacity(entries);
        let base = buffer.as_ptr().cast::<PRINTER_INFO_2W>();
        for index in 0..entries {
            // SAFETY: level 2 枚举在缓冲区起始处写入 returned 个连续 PRINTER_INFO_2W；
            // entries 已按可用字节数裁剪，读取不会越界；Vec<u64> 保证指针宽度对齐。
            let info = unsafe { *base.add(index) };
            if info.pPrinterName.is_null() {
                continue;
            }
            // SAFETY: pPrinterName 指向系统写入缓冲区的 NUL 结尾 UTF-16 字符串，缓冲区在
            // 本函数调用期间保持存活；非法 UTF-16 按损失性解码，避免因个别字符丢整条名称。
            let name = unsafe { String::from_utf16_lossy(info.pPrinterName.as_wide()) };
            if name.is_empty() {
                continue;
            }
            // 按名称精确首次去重，保持系统返回顺序。
            if seen.insert(name.clone()) {
                names.push(name);
            }
        }
        names
    }

    /// 把 Rust 字符串编码为 Win32 需要的 NUL 结尾 UTF-16 缓冲区。
    ///
    /// 形参 `text`：待编码文本；空串生成仅含终止符的缓冲区。
    fn wide_nul(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(once(0)).collect()
    }

    /// 从 windows crate 的错误中还原 Win32 错误码。
    ///
    /// 形参 `error`：`BOOL::ok()`/`Result` 返回的错误；其 HRESULT 由 `GetLastError`
    /// 经 `HRESULT_FROM_WIN32` 包装（`0x8007xxxx`），低 16 位即原始 Win32 错误码。
    fn win32_code(error: &Error) -> u32 {
        (error.code().0 as u32) & 0xFFFF
    }

    /// 读取当前线程最近一次 Win32 错误码。
    fn last_error_code() -> u32 {
        // SAFETY: GetLastError 无参数，只读取线程局部状态，不会失败。
        unsafe { GetLastError().0 }
    }

    /// 构造枚举失败的内部错误。
    ///
    /// 形参 `code`：`GetLastError` 返回的 Win32 错误码。
    fn enum_error(code: u32) -> AppError {
        AppError::internal(format!("枚举打印机失败: {code}"))
    }

    /// 构造包含失败步骤、打印机名与 Win32 错误码的发送错误。
    ///
    /// 形参 `action`：失败步骤名称（如 `打开打印机`）；
    /// 形参 `printer_name`：目标打印机名；
    /// 形参 `code`：`GetLastError` 返回的 Win32 错误码。
    fn send_error(action: &str, printer_name: &str, code: u32) -> AppError {
        AppError::internal(format!("{action}失败: {code}（打印机: {printer_name}）"))
    }
}

/// 非 Windows 平台的显式不支持实现：项目目标为 Windows，其他平台保持可编译。
#[cfg(not(windows))]
#[allow(dead_code)]
mod platform {
    use ol_core::error::AppError;
    use ol_core::print::dispatch::RawPrinterBackend;

    use crate::ports::PrinterLister;

    /// 非 Windows 平台没有 Winspool，明确报不支持而不是伪装为空列表。
    pub fn try_list_printer_names() -> Result<Vec<String>, AppError> {
        Err(AppError::internal("当前平台不支持打印机枚举"))
    }

    /// 非 Windows 平台的端口回退：返回空列表。
    pub fn list_printer_names() -> Vec<String> {
        Vec::new()
    }

    /// 非 Windows 平台的枚举端口实现。
    pub struct WinPrinterLister;

    impl PrinterLister for WinPrinterLister {
        /// 返回空打印机列表。
        fn list_printer_names(&self) -> Vec<String> {
            list_printer_names()
        }
    }

    /// 非 Windows 平台没有 Winspool，RAW 发送直接报不支持。
    ///
    /// 形参 `_printer_name`：目标打印机名（未使用）；
    /// 形参 `_data`：待发送字节（未使用）。
    pub fn send_raw(_printer_name: &str, _data: &[u8]) -> Result<(), AppError> {
        Err(AppError::internal("当前平台不支持 RAW 打印"))
    }

    /// 非 Windows 平台的原始发送后端实现。
    pub struct WinRawPrinterBackend;

    impl RawPrinterBackend for WinRawPrinterBackend {
        /// 发送原始指令（非 Windows 平台恒失败）。
        ///
        /// 形参 `_printer_name`：目标打印机名（未使用）；
        /// 形参 `_data`：待发送字节（未使用）。
        fn send_raw(&self, _printer_name: &str, _data: &[u8]) -> Result<(), AppError> {
            Err(AppError::internal("当前平台不支持 RAW 打印"))
        }
    }
}

pub use platform::WinPrinterLister;
// 发送后端在 P3c 接入前只由测试使用；进入生产装配后再移出测试门控。
#[cfg(test)]
pub use platform::{WinRawPrinterBackend, send_raw, try_list_printer_names};

#[cfg(all(test, windows))]
mod tests {
    use std::collections::HashSet;

    use ol_core::error::AppError;
    use ol_core::print::dispatch::RawPrinterBackend;

    use super::{WinPrinterLister, WinRawPrinterBackend, send_raw, try_list_printer_names};
    use crate::ports::PrinterLister;

    /// 枚举结果应返回成功、无空名且无重复；仅在显式给出期望打印机时校验命中。
    #[test]
    fn should_list_printers_without_empty_names_or_duplicates() {
        let names = try_list_printer_names().expect("枚举系统打印机应成功（无打印机时允许空列表）");
        let mut seen = HashSet::new();
        for name in &names {
            assert!(!name.is_empty(), "打印机名不应为空");
            assert!(seen.insert(name.as_str()), "打印机名不应重复: {name}");
        }
        // 端口同样返回结构合法的列表；不对二次枚举做相等断言，避免系统打印机变化时抖动。
        let via_port = WinPrinterLister.list_printer_names();
        let mut port_seen = HashSet::new();
        for name in &via_port {
            assert!(!name.is_empty(), "端口不应返回空打印机名");
            assert!(
                port_seen.insert(name.as_str()),
                "端口返回的打印机名不应重复: {name}"
            );
        }
        if let Some(expected) = std::env::var("OL_WINSPOOL_EXPECT_PRINTER")
            .ok()
            .filter(|expected| !expected.is_empty())
        {
            assert!(
                names.iter().any(|name| name == &expected),
                "枚举结果应包含 {expected}，实际: {names:?}"
            );
        }
    }

    /// 空打印机名必须在进入 FFI 前被拒绝，错误文案固定。
    #[test]
    fn should_reject_empty_printer_name_without_ffi() {
        let error = send_raw("", b"x").expect_err("空打印机名应被拒绝");
        assert_eq!(error, AppError::internal("打印机名称不能为空"));
    }

    /// 不存在的打印机应返回含打印机名与 Win32 错误码的错误且不 panic；
    /// 重复失败用于人工观察句柄数不随调用次数线性增长（关闭由 RAII 守卫保证）。
    #[test]
    fn should_wrap_raw_printer_backend() {
        let backend = WinRawPrinterBackend;
        let missing = "__optilabel_missing_printer__";
        for _ in 0..50 {
            let error = backend
                .send_raw(missing, b"^XA^XZ")
                .expect_err("不存在的打印机应返回错误");
            let message = error.to_string();
            assert!(message.contains(missing), "错误应包含打印机名: {message}");
            assert!(
                message.chars().any(|ch| ch.is_ascii_digit()),
                "错误应包含 Win32 错误码: {message}"
            );
            assert!(message.contains("失败:"), "错误应包含失败步骤: {message}");
        }
    }

    /// 真机发送仅由环境变量门控；未设置时打印跳过原因并直接返回。
    #[test]
    #[ignore = "需要 OL_TEST_PRINTER 指定实体打印机；本机无实体打印机，默认跳过"]
    fn should_send_raw_to_real_printer() {
        let Ok(printer) = std::env::var("OL_TEST_PRINTER") else {
            eprintln!("跳过真实打印机发送：未设置 OL_TEST_PRINTER（本机无实体打印机）");
            return;
        };
        if printer.is_empty() {
            eprintln!("跳过真实打印机发送：OL_TEST_PRINTER 为空");
            return;
        }
        send_raw(&printer, b"^XA^XZ").expect("向真实打印机发送 ZPL 指令应成功");
    }
}
