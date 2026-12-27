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
    use ol_print::engine::{
        BitmapPrintJob, BitmapPrinterBackend, DocPrinterBackend, PrintError, PrintPage,
        PrinterCatalog,
    };
    use tracing::warn;
    use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, GetLastError};
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateDCW, DIB_RGB_COLORS, DeleteDC, GDI_ERROR,
        GetDeviceCaps, HDC, LOGPIXELSX, LOGPIXELSY, SRCCOPY, StretchDIBits,
    };
    use windows::Win32::Graphics::Printing::{
        ClosePrinter, DOC_INFO_1W, EndDocPrinter, EndPagePrinter, EnumPrintersW,
        GetDefaultPrinterW, OpenPrinterW, PRINTER_ENUM_CONNECTIONS, PRINTER_ENUM_LOCAL,
        PRINTER_HANDLE, PRINTER_INFO_2W, StartDocPrinterW, StartPagePrinter, WritePrinter,
    };
    use windows::Win32::Storage::Xps::{DOCINFOW, EndDoc, EndPage, StartDocW, StartPage};
    use windows::core::{Error, PCWSTR, PWSTR};

    use crate::ports::PrinterLister;

    /// `EnumPrintersW` 返回缓冲区不足时的最大重试次数：并发安装打印机可能让需求增长。
    const MAX_ENUM_ATTEMPTS: usize = 4;

    /// 打印机名称为空时的固定错误文案（不触碰 FFI）。
    const EMPTY_PRINTER_NAME: &str = "打印机名称不能为空";

    /// GDI 打印驱动名（`CreateDCW` 的驱动参数）。
    const WINSPOOL_DRIVER: &str = "WINSPOOL";

    /// GDI 打印文档名（`DOCINFOW.lpszDocName`）。
    const DOC_NAME: &str = "Opti-Label";

    /// DIB 头允许的最大单边尺寸（`i32` 表示上限）。
    const MAX_DIB_DIMENSION: u32 = i32::MAX as u32;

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

    /// 查询系统默认打印机名称（`GetDefaultPrinterW` 两次调用）。
    ///
    /// 首次以空缓冲区取所需字符数（含结尾 NUL），再按需求分配缓冲区读取名称；
    /// 失败、无默认打印机或名称非法 UTF-16 时返回 `None`（端口语义，不向上报错）。
    pub fn default_printer_name() -> Option<String> {
        let mut needed = 0u32;
        // SAFETY: 空缓冲区是 Win32 规定的探测用法；needed 是有效输出参数。
        let probe = unsafe { GetDefaultPrinterW(None, &mut needed) };
        if !probe.as_bool() && needed == 0 {
            return None;
        }
        if needed == 0 {
            return None;
        }
        let mut buffer = vec![0u16; needed as usize];
        // SAFETY: buffer 至少 needed 个 u16；needed 为有效输入输出参数。
        let read = unsafe { GetDefaultPrinterW(Some(PWSTR(buffer.as_mut_ptr())), &mut needed) };
        if !read.as_bool() {
            return None;
        }
        let len = buffer
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(buffer.len());
        Some(String::from_utf16_lossy(&buffer[..len]))
    }

    /// 系统打印机枚举端口：经 Winspool 枚举本机与已连接打印机。
    pub struct WinPrinterLister;

    impl PrinterLister for WinPrinterLister {
        /// 返回系统打印机名称列表；枚举失败时记录告警并返回空列表。
        fn list_printer_names(&self) -> Vec<String> {
            list_printer_names()
        }

        /// 返回系统默认打印机名称。
        fn default_printer_name(&self) -> Option<String> {
            default_printer_name()
        }
    }

    impl PrinterCatalog for WinPrinterLister {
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
    pub fn send_raw(printer_name: &str, data: &[u8]) -> Result<(), AppError> {
        send_raw_with_datatype(printer_name, "RAW", data)
    }

    /// 以指定 Winspool 数据类型发送原始字节。
    ///
    /// 序列与 [`send_raw`] 相同，仅 `StartDocPrinterW` 的 `pDatatype` 使用调用方给出的
    /// 数据类型（如 `RAW`/`PDF`/`TEXT`/`PNG`）。任一失败步骤由 RAII 守卫结束已打开的
    /// 页面/文档并关闭句柄；错误文案与 RAW 发送保持一致。
    ///
    /// 形参 `printer_name`：目标打印机名，空串直接返回错误且不调用 FFI；
    /// 形参 `datatype`：Winspool 数据类型；
    /// 形参 `data`：待发送的字节。
    fn send_raw_with_datatype(
        printer_name: &str,
        datatype: &str,
        data: &[u8],
    ) -> Result<(), AppError> {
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
        let datatype = wide_nul(datatype);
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

    /// Winspool 文档投递后端：按 datatype 发送原始文档字节。
    pub struct WinDocPrinterBackend;

    impl DocPrinterBackend for WinDocPrinterBackend {
        /// 以指定 datatype 发送文档字节。
        ///
        /// 形参 `printer_name`：目标打印机名；
        /// 形参 `datatype`：Winspool 数据类型；
        /// 形参 `data`：待投递的文档字节。
        fn send_document(
            &self,
            printer_name: &str,
            datatype: &str,
            data: &[u8],
        ) -> Result<(), PrintError> {
            send_raw_with_datatype(printer_name, datatype, data)
                .map_err(|error| PrintError::System(error.to_string()))
        }
    }

    /// 创建指定打印机的设备上下文；失败返回含 Win32 错误码的内部错误。
    ///
    /// 形参 `printer_name`：目标打印机名（调用方已保证非空）。
    fn open_printer_dc(printer_name: &str) -> Result<DeviceContext, AppError> {
        let driver = wide_nul(WINSPOOL_DRIVER);
        let name = wide_nul(printer_name);
        // SAFETY: driver/name 为 NUL 结尾 UTF-16 缓冲区且生命期覆盖调用；端口为空表示由
        // 驱动自行选择，DEVMODE 为 None 表示使用设备默认设置。
        let hdc = unsafe {
            CreateDCW(
                PCWSTR(driver.as_ptr()),
                PCWSTR(name.as_ptr()),
                PCWSTR::null(),
                None,
            )
        };
        if hdc.is_invalid() {
            return Err(send_error(
                "创建打印设备上下文",
                printer_name,
                last_error_code(),
            ));
        }
        Ok(DeviceContext(hdc))
    }

    /// 查询打印机分辨率（DPI）：同时查询 X/Y，取 X 作为打印 DPI。
    ///
    /// 空打印机名、设备上下文创建失败或任一分量非正时返回 `None`。
    ///
    /// 形参 `printer_name`：目标打印机名。
    pub fn try_printer_dpi(printer_name: &str) -> Option<u32> {
        if printer_name.is_empty() {
            return None;
        }
        let device = open_printer_dc(printer_name).ok()?;
        // SAFETY: device 来自成功的 CreateDCW，查询期间保持存活。
        let x = unsafe { GetDeviceCaps(Some(device.0), LOGPIXELSX) };
        // SAFETY: 同上；纵向分辨率仅用于判定设备是否给出有效分辨率。
        let y = unsafe { GetDeviceCaps(Some(device.0), LOGPIXELSY) };
        if x > 0 && y > 0 { Some(x as u32) } else { None }
    }

    /// 以 GDI 位图打印方式把页面逐份逐页打印到指定打印机。
    ///
    /// 空打印机名返回与 RAW 发送一致的错误；空页列表或 0 份为空操作（不创建打印作业）。
    /// 页面像素长度与尺寸不一致、尺寸为零或超出 `i32` 表示范围时在进入 FFI 前拒绝。
    ///
    /// 形参 `printer_name`：目标打印机名；
    /// 形参 `pages`：待打印位图页（RGBA8，按页序）；
    /// 形参 `copies`：打印份数。
    pub fn try_print_bitmap_pages(
        printer_name: &str,
        pages: &[PrintPage],
        copies: u32,
    ) -> Result<(), AppError> {
        print_bitmap_pages_with_output(printer_name, pages, copies, None)
    }

    /// 以 GDI 位图打印方式打印页面，可把作业输出重定向到文件（Microsoft Print to PDF 冒烟）。
    ///
    /// 序列：`CreateDCW` → `StartDocW` → 逐份逐页 `StartPage` → `StretchDIBits`
    /// （32bpp `BI_RGB`、负 `biHeight` 表示 top-down、RGBA→BGRA、`SRCCOPY`、整页 0,0 起）
    /// → `EndPage` → `EndDoc` → `DeleteDC`。任一失败步骤由 RAII 守卫结束已打开的页面/
    /// 文档并关闭设备上下文；错误文案为 `{步骤}失败: {错误码}（打印机: {printer}）`。
    ///
    /// 形参 `printer_name`：目标打印机名；
    /// 形参 `pages`：待打印位图页（RGBA8，按页序）；
    /// 形参 `copies`：打印份数；
    /// 形参 `output`：输出文件路径；`None` 交给打印驱动（通常为实际打印机）。
    pub fn print_bitmap_pages_with_output(
        printer_name: &str,
        pages: &[PrintPage],
        copies: u32,
        output: Option<&str>,
    ) -> Result<(), AppError> {
        if printer_name.is_empty() {
            return Err(AppError::internal(EMPTY_PRINTER_NAME));
        }
        if pages.is_empty() || copies == 0 {
            return Ok(());
        }
        // 进入 FFI 前完成全部校验并预构造 DIB 头（失败时不创建打印作业）。
        let infos: Vec<BITMAPINFO> = pages
            .iter()
            .map(|page| {
                validate_page(page)?;
                dib_info(page.width_px, page.height_px)
            })
            .collect::<Result<_, _>>()?;
        let device = open_printer_dc(printer_name)?;
        let doc_name = wide_nul(DOC_NAME);
        let output_wide = output.map(wide_nul);
        let doc_info = DOCINFOW {
            cbSize: size_of::<DOCINFOW>() as i32,
            lpszDocName: PCWSTR(doc_name.as_ptr()),
            lpszOutput: output_wide
                .as_ref()
                .map_or(PCWSTR::null(), |value| PCWSTR(value.as_ptr())),
            lpszDatatype: PCWSTR::null(),
            fwType: 0,
        };
        // SAFETY: device 来自成功的 CreateDCW；doc_info 及其指向的宽字符串在调用期间有效。
        let job_id = unsafe { StartDocW(device.0, &doc_info) };
        if job_id <= 0 {
            return Err(send_error("开始打印文档", printer_name, last_error_code()));
        }
        let mut session = GdiDocSession {
            hdc: device.0,
            doc_open: true,
            page_open: false,
        };
        // 单块 BGRA 复用缓冲：峰值内存只增加一页，避免逐页/逐份复制整批位图。
        let mut bgra = Vec::new();
        for _copy in 0..copies {
            for (page, info) in pages.iter().zip(&infos) {
                // SAFETY: hdc 来自成功的 CreateDCW，当前处于已开始的文档层级。
                let started = unsafe { StartPage(session.hdc) };
                if started <= 0 {
                    return Err(send_error("开始打印页面", printer_name, last_error_code()));
                }
                session.page_open = true;
                rgba_to_bgra(&page.rgba, &mut bgra);
                // SAFETY: hdc 与页面层级有效；bgra 缓冲长度由 validate_page 保证覆盖整页；
                // info 指向本函数栈上的 DIB 头；源与目标矩形一致（整页 1:1）。
                let drawn = unsafe {
                    StretchDIBits(
                        session.hdc,
                        0,
                        0,
                        page.width_px as i32,
                        page.height_px as i32,
                        0,
                        0,
                        page.width_px as i32,
                        page.height_px as i32,
                        Some(bgra.as_ptr().cast::<c_void>()),
                        info,
                        DIB_RGB_COLORS,
                        SRCCOPY,
                    )
                };
                if drawn == GDI_ERROR || drawn == 0 {
                    return Err(send_error("绘制页面", printer_name, last_error_code()));
                }
                session
                    .end_page()
                    .map_err(|code| send_error("结束打印页面", printer_name, code))?;
            }
        }
        session
            .end_doc()
            .map_err(|code| send_error("结束打印文档", printer_name, code))?;
        Ok(())
    }

    /// Winspool GDI 位图打印后端。
    pub struct WinBitmapPrinterBackend;

    impl BitmapPrinterBackend for WinBitmapPrinterBackend {
        /// 逐份逐页打印位图页。
        ///
        /// 形参 `printer`：目标打印机名；
        /// 形参 `pages`：待打印位图页；
        /// 形参 `copies`：打印份数。
        fn print_pages(
            &self,
            printer: &str,
            pages: &[PrintPage],
            copies: u32,
        ) -> Result<(), PrintError> {
            try_print_bitmap_pages(printer, pages, copies)
                .map_err(|error| PrintError::System(error.to_string()))
        }

        /// 查询打印机横向分辨率。
        ///
        /// 形参 `printer`：目标打印机名。
        fn printer_dpi(&self, printer: &str) -> Option<u32> {
            try_printer_dpi(printer)
        }

        /// GDI 支持在单作业内逐页打印，供 PDF 等逐页渲染来源限制内存峰值。
        fn supports_streaming(&self) -> bool {
            true
        }

        /// 打开流式 GDI 打印作业。
        ///
        /// 形参 `printer`：目标打印机名。
        fn begin_print_job(&self, printer: &str) -> Result<Box<dyn BitmapPrintJob>, PrintError> {
            begin_bitmap_print_job(printer)
                .map(|job| Box::new(job) as Box<dyn BitmapPrintJob>)
                .map_err(|error| PrintError::System(error.to_string()))
        }
    }

    /// 流式 GDI 位图打印作业：单打印作业内逐页 `StartPage`/`StretchDIBits`/`EndPage`。
    ///
    /// 内存只驻留调用方提交的当前页与一块复用 BGRA 缓冲；调用方须在全部页面成功后
    /// 调用 [`BitmapPrintJob::finish`]，未 finish 即丢弃由 RAII 结束已打开的文档。
    pub struct WinBitmapPrintJob {
        /// 目标打印机名（错误文案）。
        printer: String,
        /// 已打开的文档会话；Drop 时结束未关闭的页面/文档。
        session: GdiDocSession,
        /// 设备上下文；声明在会话之后，保证 Drop 时先结束文档再 `DeleteDC`。
        _device: DeviceContext,
        /// 复用的 BGRA 转换缓冲。
        bgra: Vec<u8>,
    }

    impl BitmapPrintJob for WinBitmapPrintJob {
        /// 在作业内打印一页。
        ///
        /// 形参 `page`：待打印位图页。
        fn print_page(&mut self, page: PrintPage) -> Result<(), PrintError> {
            draw_bitmap_page(&mut self.session, &self.printer, &page, &mut self.bgra)
                .map_err(|error| PrintError::System(error.to_string()))
        }

        /// 结束页面与文档，把作业提交给打印队列。
        fn finish(&mut self) -> Result<(), PrintError> {
            self.session.end_page().map_err(|code| {
                PrintError::System(send_error("结束打印页面", &self.printer, code).to_string())
            })?;
            self.session.end_doc().map_err(|code| {
                PrintError::System(send_error("结束打印文档", &self.printer, code).to_string())
            })
        }
    }

    /// 打开 GDI 流式打印作业：`CreateDCW` → `StartDocW`，返回逐页提交句柄。
    ///
    /// 空打印机名返回与 RAW 发送一致的错误；`StartDocW` 失败时设备上下文由 RAII 释放。
    ///
    /// 形参 `printer_name`：目标打印机名。
    pub fn begin_bitmap_print_job(printer_name: &str) -> Result<WinBitmapPrintJob, AppError> {
        if printer_name.is_empty() {
            return Err(AppError::internal(EMPTY_PRINTER_NAME));
        }
        let device = open_printer_dc(printer_name)?;
        let doc_name = wide_nul(DOC_NAME);
        let doc_info = DOCINFOW {
            cbSize: size_of::<DOCINFOW>() as i32,
            lpszDocName: PCWSTR(doc_name.as_ptr()),
            lpszOutput: PCWSTR::null(),
            lpszDatatype: PCWSTR::null(),
            fwType: 0,
        };
        // SAFETY: device 来自成功的 CreateDCW；doc_info 及其指向的宽字符串在调用期间有效。
        let job_id = unsafe { StartDocW(device.0, &doc_info) };
        if job_id <= 0 {
            return Err(send_error("开始打印文档", printer_name, last_error_code()));
        }
        Ok(WinBitmapPrintJob {
            printer: printer_name.to_owned(),
            session: GdiDocSession {
                hdc: device.0,
                doc_open: true,
                page_open: false,
            },
            _device: device,
            bgra: Vec::new(),
        })
    }

    /// 在已打开的 GDI 文档内打印一页：`StartPage` → `StretchDIBits` → `EndPage`。
    ///
    /// 进入 FFI 前校验页面像素长度与 DIB 尺寸；任一步失败返回带步骤与错误码的
    /// [`AppError`]，已打开的页面由调用方（作业 Drop）清理。
    ///
    /// 形参 `session`：已 `StartDocW` 的文档会话；
    /// 形参 `printer_name`：目标打印机名（错误文案）；
    /// 形参 `page`：待打印位图页；
    /// 形参 `bgra`：复用的 BGRA 转换缓冲。
    fn draw_bitmap_page(
        session: &mut GdiDocSession,
        printer_name: &str,
        page: &PrintPage,
        bgra: &mut Vec<u8>,
    ) -> Result<(), AppError> {
        validate_page(page)?;
        let info = dib_info(page.width_px, page.height_px)?;
        // SAFETY: hdc 来自成功的 CreateDCW，当前处于已开始的文档层级。
        let started = unsafe { StartPage(session.hdc) };
        if started <= 0 {
            return Err(send_error("开始打印页面", printer_name, last_error_code()));
        }
        session.page_open = true;
        rgba_to_bgra(&page.rgba, bgra);
        // SAFETY: hdc 与页面层级有效；bgra 缓冲长度由 validate_page 保证覆盖整页；
        // info 指向本函数栈上的 DIB 头；源与目标矩形一致（整页 1:1）。
        let drawn = unsafe {
            StretchDIBits(
                session.hdc,
                0,
                0,
                page.width_px as i32,
                page.height_px as i32,
                0,
                0,
                page.width_px as i32,
                page.height_px as i32,
                Some(bgra.as_ptr().cast::<c_void>()),
                &info,
                DIB_RGB_COLORS,
                SRCCOPY,
            )
        };
        if drawn == GDI_ERROR || drawn == 0 {
            return Err(send_error("绘制页面", printer_name, last_error_code()));
        }
        session
            .end_page()
            .map_err(|code| send_error("结束打印页面", printer_name, code))
    }

    /// 校验位图页像素长度与尺寸一致。
    ///
    /// 形参 `page`：待校验位图页。
    fn validate_page(page: &PrintPage) -> Result<(), AppError> {
        let expected = u64::from(page.width_px) * u64::from(page.height_px) * 4;
        if expected != page.rgba.len() as u64 {
            return Err(AppError::internal(format!(
                "位图页面像素长度不一致: {}×{} 应为 {expected} 字节，实际 {} 字节",
                page.width_px,
                page.height_px,
                page.rgba.len()
            )));
        }
        Ok(())
    }

    /// 构造 top-down 32bpp `BI_RGB` 的 DIB 头（`biHeight` 为负）。
    ///
    /// 形参 `width_px`：页面像素宽度；
    /// 形参 `height_px`：页面像素高度。
    pub fn dib_info(width_px: u32, height_px: u32) -> Result<BITMAPINFO, AppError> {
        if width_px == 0
            || height_px == 0
            || width_px > MAX_DIB_DIMENSION
            || height_px > MAX_DIB_DIMENSION
        {
            return Err(AppError::internal(format!(
                "位图页面尺寸非法: {width_px}×{height_px}"
            )));
        }
        let header = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width_px as i32,
            // 负高度表示 top-down：首行即页面顶行，与 RGBA 行优先一致。
            biHeight: -(height_px as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        };
        Ok(BITMAPINFO {
            bmiHeader: header,
            ..BITMAPINFO::default()
        })
    }

    /// 把 RGBA8 像素转换为 BGRA8（原地复用目标缓冲）。
    ///
    /// 形参 `source`：RGBA8 像素（每像素 4 字节，尾部不足一像素的字节忽略）；
    /// 形参 `target`：目标缓冲，先清空再写入。
    pub fn rgba_to_bgra(source: &[u8], target: &mut Vec<u8>) {
        target.clear();
        target.reserve(source.len());
        for pixel in source.as_chunks::<4>().0 {
            target.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
        }
    }

    /// 打印设备上下文：Drop 时必然调用一次 `DeleteDC`，避免失败路径泄漏。
    struct DeviceContext(HDC);

    impl Drop for DeviceContext {
        /// 删除设备上下文；失败无补救手段，交由系统回收。
        fn drop(&mut self) {
            // SAFETY: 句柄来自成功的 CreateDCW 且本守卫独占所有权，Drop 恰好执行一次。
            unsafe {
                let _ = DeleteDC(self.0);
            }
        }
    }

    /// GDI 打印文档/页面的 RAII 状态：Drop 时按打开顺序逆序结束仍打开的层级。
    struct GdiDocSession {
        /// 设备上下文句柄；上下文本体由 `DeviceContext` 负责删除。
        hdc: HDC,
        /// 文档是否仍未结束。
        doc_open: bool,
        /// 页面是否仍未结束。
        page_open: bool,
    }

    impl GdiDocSession {
        /// 结束当前页面并返回 Win32 错误码；页面未打开时为空操作。
        fn end_page(&mut self) -> Result<(), u32> {
            if !self.page_open {
                return Ok(());
            }
            // 先清除标记再调用：失败时 Drop 不重复调用 EndPage。
            self.page_open = false;
            // SAFETY: hdc 来自成功的 CreateDCW；page_open 为真表示页面层级已打开。
            let ended = unsafe { EndPage(self.hdc) };
            if ended > 0 {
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
            // 先清除标记再调用：失败时 Drop 不重复调用 EndDoc。
            self.doc_open = false;
            // SAFETY: hdc 来自成功的 CreateDCW；doc_open 为真表示文档层级已打开。
            let ended = unsafe { EndDoc(self.hdc) };
            if ended > 0 {
                Ok(())
            } else {
                Err(last_error_code())
            }
        }
    }

    impl Drop for GdiDocSession {
        /// 清理已打开的页面与文档；错误无处上报，设备上下文由 `DeviceContext` 删除。
        fn drop(&mut self) {
            let _ = self.end_page();
            let _ = self.end_doc();
        }
    }

    /// Winspool RAW 发送后端：供指令分派器把生成的字节投递为 RAW 作业。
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
    use ol_print::engine::{
        BitmapPrinterBackend, DocPrinterBackend, PrintError, PrintPage, PrinterCatalog,
    };

    use crate::ports::PrinterLister;

    /// 非 Windows 平台没有 Winspool，明确报不支持而不是伪装为空列表。
    pub fn try_list_printer_names() -> Result<Vec<String>, AppError> {
        Err(AppError::internal("当前平台不支持打印机枚举"))
    }

    /// 非 Windows 平台的端口回退：返回空列表。
    pub fn list_printer_names() -> Vec<String> {
        Vec::new()
    }

    /// 非 Windows 平台没有系统默认打印机概念，返回 `None`。
    pub fn default_printer_name() -> Option<String> {
        None
    }

    /// 非 Windows 平台的枚举端口实现。
    pub struct WinPrinterLister;

    impl PrinterLister for WinPrinterLister {
        /// 返回空打印机列表。
        fn list_printer_names(&self) -> Vec<String> {
            list_printer_names()
        }

        /// 返回空默认打印机。
        fn default_printer_name(&self) -> Option<String> {
            default_printer_name()
        }
    }

    impl PrinterCatalog for WinPrinterLister {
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

    /// 非 Windows 平台没有 GDI 位图打印，明确报不支持。
    ///
    /// 形参 `_printer_name`：目标打印机名（未使用）；
    /// 形参 `_pages`：待打印页（未使用）；
    /// 形参 `_copies`：打印份数（未使用）。
    pub fn try_print_bitmap_pages(
        _printer_name: &str,
        _pages: &[PrintPage],
        _copies: u32,
    ) -> Result<(), AppError> {
        Err(AppError::internal("当前平台不支持位图打印"))
    }

    /// 非 Windows 平台的输出重定向变体：同样报不支持。
    ///
    /// 形参 `_printer_name`：目标打印机名（未使用）；
    /// 形参 `_pages`：待打印页（未使用）；
    /// 形参 `_copies`：打印份数（未使用）；
    /// 形参 `_output`：输出文件（未使用）。
    pub fn print_bitmap_pages_with_output(
        _printer_name: &str,
        _pages: &[PrintPage],
        _copies: u32,
        _output: Option<&str>,
    ) -> Result<(), AppError> {
        Err(AppError::internal("当前平台不支持位图打印"))
    }

    /// 非 Windows 平台无法查询打印机 DPI。
    ///
    /// 形参 `_printer_name`：目标打印机名（未使用）。
    pub fn try_printer_dpi(_printer_name: &str) -> Option<u32> {
        None
    }

    /// 非 Windows 平台的位图打印后端实现。
    pub struct WinBitmapPrinterBackend;

    impl BitmapPrinterBackend for WinBitmapPrinterBackend {
        /// 打印位图页（非 Windows 平台恒失败）。
        ///
        /// 形参 `_printer`：目标打印机名（未使用）；
        /// 形参 `_pages`：待打印页（未使用）；
        /// 形参 `_copies`：打印份数（未使用）。
        fn print_pages(
            &self,
            _printer: &str,
            _pages: &[PrintPage],
            _copies: u32,
        ) -> Result<(), PrintError> {
            Err(PrintError::System("当前平台不支持位图打印".to_owned()))
        }

        /// 非 Windows 平台无打印机 DPI。
        ///
        /// 形参 `_printer`：目标打印机名（未使用）。
        fn printer_dpi(&self, _printer: &str) -> Option<u32> {
            None
        }
    }

    /// 非 Windows 平台的文档投递后端实现。
    pub struct WinDocPrinterBackend;

    impl DocPrinterBackend for WinDocPrinterBackend {
        /// 投递文档（非 Windows 平台恒失败）。
        ///
        /// 形参 `_printer`：目标打印机名（未使用）；
        /// 形参 `_datatype`：datatype（未使用）；
        /// 形参 `_bytes`：文档字节（未使用）。
        fn send_document(
            &self,
            _printer: &str,
            _datatype: &str,
            _bytes: &[u8],
        ) -> Result<(), PrintError> {
            Err(PrintError::System("当前平台不支持文档投递打印".to_owned()))
        }
    }
}

pub use platform::WinPrinterLister;
// 打印服务生产装配使用原始/文档/位图后端；其余函数只由测试与诊断调用。
pub use platform::{WinBitmapPrinterBackend, WinDocPrinterBackend, WinRawPrinterBackend};
#[cfg(test)]
pub use platform::{send_raw, try_list_printer_names, try_print_bitmap_pages, try_printer_dpi};

#[cfg(all(test, windows))]
pub use platform::begin_bitmap_print_job;

#[cfg(all(test, windows))]
pub use platform::{dib_info, print_bitmap_pages_with_output, rgba_to_bgra};

#[cfg(all(test, windows))]
mod tests {
    use std::collections::HashSet;
    use std::fs;
    use std::mem::size_of;
    use std::path::PathBuf;
    use std::process;
    use std::slice::from_ref;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ol_core::error::AppError;
    use ol_core::print::dispatch::RawPrinterBackend;
    use ol_print::engine::{
        BitmapPrinterBackend, DocPrinterBackend, PrintError, PrintPage, PrinterCatalog,
    };
    use windows::Win32::Graphics::Gdi::{BI_RGB, BITMAPINFOHEADER};

    use super::{
        WinBitmapPrinterBackend, WinDocPrinterBackend, WinPrinterLister, WinRawPrinterBackend,
        begin_bitmap_print_job, dib_info, print_bitmap_pages_with_output, rgba_to_bgra, send_raw,
        try_list_printer_names, try_print_bitmap_pages, try_printer_dpi,
    };
    use crate::ports::PrinterLister;

    /// 真实 GDI 冒烟临时目录序号。
    static SMOKE_SEQ: AtomicUsize = AtomicUsize::new(0);

    /// 独占临时目录守卫，析构时尽力清理。
    struct TempDir {
        /// 目录路径。
        path: PathBuf,
    }

    impl TempDir {
        /// 创建 `%TEMP%/ol-winspool-gdi-<pid>-<seq>` 独占目录。
        fn new() -> Self {
            let seq = SMOKE_SEQ.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("ol-winspool-gdi-{}-{seq}", process::id()));
            fs::create_dir_all(&path).expect("创建 GDI 冒烟临时目录");
            Self { path }
        }
    }

    impl Drop for TempDir {
        /// 删除临时目录；文件句柄可能延迟释放，失败时忽略。
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    /// 构造纯白小页面。
    fn white_page(width_px: u32, height_px: u32) -> PrintPage {
        PrintPage::white(width_px, height_px).expect("测试位图页应合法")
    }

    #[test]
    fn should_reject_empty_printer_and_skip_empty_bitmap_jobs() {
        let page = white_page(2, 2);
        let empty_printer =
            try_print_bitmap_pages("", from_ref(&page), 1).expect_err("空打印机名应被拒绝");
        assert_eq!(empty_printer, AppError::internal("打印机名称不能为空"));

        // 空页列表与 0 份均为空操作，不创建打印作业（不存在的打印机也不报错）。
        let missing = "__optilabel_missing_printer__";
        try_print_bitmap_pages(missing, &[], 1).expect("空页列表应为空操作");
        try_print_bitmap_pages(missing, from_ref(&page), 0).expect("0 份应为空操作");

        // 页面像素长度与尺寸不一致时在进入 FFI 前拒绝。
        let bad_page = PrintPage {
            width_px: 2,
            height_px: 2,
            rgba: vec![0; 3],
        };
        let error = try_print_bitmap_pages(missing, &[bad_page], 1).expect_err("非法页面应被拒绝");
        assert!(
            error.to_string().contains("位图页面像素长度不一致"),
            "错误文案应指出像素长度不一致: {error}"
        );

        // 打印机 DPI 查询：空名与不存在的打印机均返回 None，不 panic。
        assert_eq!(try_printer_dpi(""), None);
        assert_eq!(try_printer_dpi(missing), None);
    }

    #[test]
    fn should_convert_rgba_to_bgra_pixels() {
        let mut dst = vec![1, 2, 3, 4, 5, 6, 7, 8];
        rgba_to_bgra(&[10, 20, 30, 40, 50, 60, 70, 80], &mut dst);
        assert_eq!(dst, vec![30, 20, 10, 40, 70, 60, 50, 80]);

        // 复用缓冲区：长度缩短并覆盖旧内容。
        rgba_to_bgra(&[1, 2, 3, 255], &mut dst);
        assert_eq!(dst, vec![3, 2, 1, 255]);

        // 不足一个像素的尾部字节被忽略，不 panic。
        rgba_to_bgra(&[9, 8, 7], &mut dst);
        assert!(dst.is_empty());
    }

    #[test]
    fn should_build_top_down_dib_info_header() {
        let info = dib_info(100, 50).expect("合法尺寸应构造成功");
        let header: BITMAPINFOHEADER = info.bmiHeader;
        assert_eq!(header.biSize, size_of::<BITMAPINFOHEADER>() as u32);
        assert_eq!(header.biWidth, 100);
        assert_eq!(header.biHeight, -50, "负高度表示 top-down 位图");
        assert_eq!(header.biPlanes, 1);
        assert_eq!(header.biBitCount, 32);
        assert_eq!(header.biCompression, BI_RGB.0);
        assert_eq!(header.biSizeImage, 0);
        assert_eq!(header.biClrUsed, 0);

        // 零尺寸与超出 i32 表示范围的尺寸返回错误。
        assert!(dib_info(0, 1).is_err());
        assert!(dib_info(1, 0).is_err());
        assert!(dib_info(u32::MAX, 1).is_err());
        assert!(dib_info(1, u32::MAX).is_err());
    }

    #[test]
    fn should_map_win_bitmap_and_doc_printer_backends() {
        let bitmap = WinBitmapPrinterBackend;
        let page = white_page(2, 2);
        let error = bitmap
            .print_pages("", from_ref(&page), 1)
            .expect_err("空打印机名应被拒绝");
        assert_eq!(error, PrintError::System("打印机名称不能为空".to_owned()));
        bitmap
            .print_pages("__optilabel_missing_printer__", &[], 1)
            .expect("空页列表应为空操作");
        assert_eq!(bitmap.printer_dpi("__optilabel_missing_printer__"), None);

        // GDI 后端声明支持流式打印；空名与不存在的打印机在打开作业时返回错误。
        assert!(bitmap.supports_streaming());
        let error = bitmap
            .begin_print_job("")
            .err()
            .expect("空打印机名应被拒绝");
        assert_eq!(error, PrintError::System("打印机名称不能为空".to_owned()));
        let error = begin_bitmap_print_job("")
            .err()
            .expect("空打印机名应被拒绝");
        assert_eq!(error, AppError::internal("打印机名称不能为空"));
        let error = begin_bitmap_print_job("__optilabel_missing_printer__")
            .err()
            .expect("不存在的打印机应打开作业失败");
        let message = error.to_string();
        assert!(
            message.contains("__optilabel_missing_printer__"),
            "错误应包含打印机名: {message}"
        );
        assert!(message.contains("失败:"), "错误应包含失败步骤: {message}");

        let doc = WinDocPrinterBackend;
        let error = doc
            .send_document("", "RAW", b"x")
            .expect_err("空打印机名应被拒绝");
        assert_eq!(error, PrintError::System("打印机名称不能为空".to_owned()));
        let error = doc
            .send_document("__optilabel_missing_printer__", "PDF", b"%PDF")
            .expect_err("不存在的打印机应返回错误");
        assert!(matches!(error, PrintError::System(_)));
        let message = error.message();
        assert!(
            message.contains("__optilabel_missing_printer__"),
            "错误应包含打印机名: {message}"
        );
        assert!(message.contains("失败:"), "错误应包含失败步骤: {message}");
        assert!(
            message.chars().any(|ch| ch.is_ascii_digit()),
            "错误应包含 Win32 错误码: {message}"
        );

        // WinPrinterLister 同时实现打印机枚举端口与 PrinterCatalog。
        let names = <WinPrinterLister as PrinterCatalog>::list_printer_names(&WinPrinterLister);
        let mut seen = HashSet::new();
        for name in &names {
            assert!(!name.is_empty(), "目录端口不应返回空打印机名");
            assert!(
                seen.insert(name.as_str()),
                "目录端口不应返回重复名称: {name}"
            );
        }
        // 默认打印机查询失败由端口吞掉并返回 None；有结果时不得为空串。
        if let Some(default) =
            <WinPrinterLister as PrinterLister>::default_printer_name(&WinPrinterLister)
        {
            assert!(!default.is_empty(), "默认打印机名称不应为空串");
        }
    }

    #[test]
    fn should_print_bitmap_pages_smoke_to_pdf_when_enabled() {
        if std::env::var("OL_PRINT_GDI_SMOKE").as_deref() != Ok("1") {
            eprintln!("跳过真实 GDI 位图打印：未设置 OL_PRINT_GDI_SMOKE=1");
            return;
        }
        let printer = std::env::var("OL_PRINT_GDI_SMOKE_PRINTER")
            .ok()
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "Microsoft Print to PDF".to_owned());
        let names = try_list_printer_names().unwrap_or_default();
        if !names.iter().any(|name| name == &printer) {
            eprintln!("跳过真实 GDI 位图打印：未找到打印机 {printer}，实际: {names:?}");
            return;
        }
        let dir = TempDir::new();
        let output = dir.path.join("smoke.pdf");
        let Some(output_str) = output.to_str() else {
            eprintln!("跳过真实 GDI 位图打印：临时输出路径不是有效 UTF-8");
            return;
        };
        let page = white_page(64, 48);
        let result = print_bitmap_pages_with_output(&printer, from_ref(&page), 1, Some(output_str));
        result.expect("GDI 位图打印到 PDF 应成功");
        let metadata = fs::metadata(&output).expect("应生成 PDF 输出文件");
        assert!(metadata.len() > 0, "PDF 输出文件不应为空");
        let bytes = fs::read(&output).expect("读取 PDF 输出文件");
        assert!(
            bytes.starts_with(b"%PDF"),
            "输出文件应以 %PDF 开头，实际前 4 字节: {:?}",
            &bytes[..bytes.len().min(4)]
        );
    }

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
        let via_port = <WinPrinterLister as PrinterLister>::list_printer_names(&WinPrinterLister);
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
