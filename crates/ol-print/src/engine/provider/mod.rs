//! 打印提供者公共契约与模板/打印机名辅助逻辑。
//!
//! 核心逻辑：对齐源 `PrintProvider`、`AbstractPrintProvider`、`PrintCheckHelper` 与
//! `InstructionPrintUtil.readTemplate`：
//! - [`PrintRuntime`] 汇聚一次打印所需的全部端口与运行期资源，由装配层构造后按引用传入；
//! - [`PrintProvider`] 声明工具类型、打印入口与停机钩子，`PrintDispatcher` 按其建立路由索引；
//! - 参数校验与物理打印机名解析沿用源错误码/文案（4001 参数缺失、5000 未知）；
//! - [`read_template`] 复刻 `tempDataByte` 优先、`tempPath` 文件 `readLine` 逐行拼接、
//!   统一 UTF-8 损失性解码的取值顺序；
//! - [`resolve_target_service`] 复刻指令类打印的打印机解析：逻辑名→物理名映射后，对系统
//!   服务名做忽略大小写包含匹配，返回系统服务名。
//!
//! 设计意图：把四类指令 Provider、OPTI_LABEL 与 COM 类 Provider（BarTender/CodeSoft）
//! 共用的纯逻辑集中在此，既不依赖平台 API，也不吞掉业务异常。

use std::collections::HashMap;
use std::fs;
use std::io::{self, ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ol_core::model::PrtToolType;
use ol_core::print::dispatch::RawPrinterBackend;
use tracing::warn;

use crate::engine::backend::BitmapPrinterBackend;
use crate::engine::backend::DocPrinterBackend;
use crate::engine::backend::HtmlRenderer;
use crate::engine::callback::PrintCallbackExecutor;
use crate::engine::com::ComBackend;
use crate::engine::error::{CODE_PARAM_REQUIRED, CODE_UNKNOWN, PrintError};
use crate::engine::names::PrinterNameCache;
use crate::engine::queue::PrintQueueService;
use crate::engine::request::PrintRequest;
use crate::engine::settings::PrintSettings;
use crate::engine::task::PrintTaskManager;
use crate::fonts::FontRegistry;

pub mod bartender;
pub mod codesoft;
pub mod instruction;
pub mod optilabel;

pub use bartender::BartenderPrintProvider;
pub use codesoft::CodeSoftPrintProvider;
pub use instruction::InstructionPrintProvider;
pub use optilabel::OptiLabelPrintProvider;

/// 一次打印运行期所需的端口与资源集合。
///
/// 由装配层（`ol-app::print_services`）构造，测试以内存假实现构造；端口与资源均以 `Arc`
/// 共享或轻量值持有，克隆开销可忽略。
#[derive(Clone)]
pub struct PrintRuntime {
    /// 打印机名称缓存（逻辑名映射与系统服务列表）。
    pub names: Arc<PrinterNameCache>,
    /// 原始指令发送后端（ZPL/TSPL/EPL/ESC-POS）。
    pub raw: Arc<dyn RawPrinterBackend>,
    /// 文档投递式打印后端（OPTI_LABEL 策略使用）。
    pub doc: Arc<dyn DocPrinterBackend>,
    /// 位图打印后端（OPTI_LABEL 自绘式策略使用）。
    pub bitmap: Arc<dyn BitmapPrinterBackend>,
    /// 打印队列服务（OPTI_LABEL Provider 使用）。
    pub queue: Arc<PrintQueueService>,
    /// 运行期打印设置。
    pub settings: Arc<PrintSettings>,
    /// 字体注册表。
    pub fonts: Arc<FontRegistry>,
    /// 打印任务管理器。
    pub tasks: Arc<PrintTaskManager>,
    /// 打印任务结果回调执行器。
    pub callback: Arc<PrintCallbackExecutor>,
    /// HTML 渲染端口（P3c 为占位实现）。
    pub html: Arc<dyn HtmlRenderer>,
    /// pdfium 动态库目录；`None` 按平台默认库名从系统搜索路径加载。
    pub pdfium_dir: Option<PathBuf>,
    /// COM 自动化后端（BarTender/CodeSoft Provider 使用；测试注入假后端）。
    pub com: Arc<dyn ComBackend>,
}

/// 打印提供者：由工具类型声明路由键，`print` 执行实际打印。
pub trait PrintProvider: Send + Sync {
    /// 返回本提供者对应的打印工具类型。
    fn tool_type(&self) -> PrtToolType;

    /// 执行打印。
    ///
    /// 形参 `request`：打印请求，方法可回写派生字段（物理打印机名、模板字节等）；
    /// 形参 `env`：运行期端口与资源集合。
    ///
    /// 成功返回结果消息（同步模式为 `打印成功`，异步/回调模式为任务 ID）；业务错误与
    /// 系统错误分别以 [`PrintError`] 变体透传。
    fn print(&self, request: &mut PrintRequest, env: &PrintRuntime) -> Result<String, PrintError>;

    /// 停机钩子：释放进程级外部资源（如 BarTender 自动化单例）。
    ///
    /// 默认空实现；由 `PrintDispatcher::shutdown` 在应用停机时调用，幂等。
    fn shutdown(&self) {}
}

/// 校验路由必填参数：`prtToolType` 与 `printServiceName`（对齐源 `checkRouteParams`）。
/// `printServiceName` 按源 `isEmpty` 判定：仅缺失或空串算空，纯空白串合法。
///
/// 形参 `request`：待校验的打印请求。
pub fn check_route_params(request: &PrintRequest) -> Result<(), PrintError> {
    if request.prt_tool_type.is_none() {
        return Err(PrintError::business(
            CODE_PARAM_REQUIRED,
            "参数 prtToolType 不能为空",
        ));
    }
    if request
        .print_service_name
        .as_deref()
        .is_none_or(str::is_empty)
    {
        return Err(PrintError::business(
            CODE_PARAM_REQUIRED,
            "参数 printServiceName 不能为空",
        ));
    }
    Ok(())
}

/// 校验打印数据列表非空（对齐源 `checkPrintDatas`）。
///
/// 形参 `request`：待校验的打印请求。
pub fn check_print_datas(request: &PrintRequest) -> Result<(), PrintError> {
    if request
        .print_datas
        .as_ref()
        .is_none_or(|rows| rows.is_empty())
    {
        return Err(PrintError::business(
            CODE_PARAM_REQUIRED,
            "参数 printDatas 不能为空",
        ));
    }
    Ok(())
}

/// 校验模板字节非空（对齐源 `checkLabelTempData`）。
///
/// 形参 `request`：待校验的打印请求。
pub fn check_label_temp_data(request: &PrintRequest) -> Result<(), PrintError> {
    if request
        .label_temp_data
        .as_ref()
        .is_none_or(|bytes| bytes.is_empty())
    {
        return Err(PrintError::business(
            CODE_PARAM_REQUIRED,
            "参数 labelTempData 不能为空",
        ));
    }
    Ok(())
}

/// 解析物理打印机名并回写 `printServiceName`（对齐源 `requirePrintName`）。
///
/// 源 `String.format("打印服务[%s]未找到", null)` 输出 `null` 占位；逻辑名缺失、映射缺失
/// 与无打印机统一返回业务错误 5000。
///
/// 形参 `request`：打印请求，命中时回写物理打印机名；
/// 形参 `names`：打印机名称缓存。
pub fn require_print_name(
    request: &mut PrintRequest,
    names: &PrinterNameCache,
) -> Result<String, PrintError> {
    let logical = request.print_service_name.clone();
    let physical = logical.as_deref().and_then(|name| {
        names
            .get_print_name_map()
            .and_then(|map| map.get(name).cloned())
    });
    match physical {
        Some(name) => {
            request.print_service_name = Some(name.clone());
            Ok(name)
        }
        None => Err(PrintError::business(
            CODE_UNKNOWN,
            format!("打印服务[{}]未找到", logical.as_deref().unwrap_or("null")),
        )),
    }
}

/// 读取指令模板文本（对齐源 `InstructionPrintUtil.readTemplate`）。
///
/// `tempDataByte` 有值时按 UTF-8 损失性解码（空字节同样优先于文件）；否则当 `tempPath`
/// 指向存在的普通文件时按 `BufferedReader.readLine` 语义逐行拼接并丢弃换行
/// （`\n`/`\r\n`/`\r`），读取失败仅告警并返回空串；其余情况返回空串。
///
/// 形参 `request`：打印请求（读取 `tempDataByte` 与 `tempPath`）。
pub fn read_template(request: &PrintRequest) -> String {
    if let Some(bytes) = &request.temp_data_byte {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let Some(path) = request.temp_path.as_deref() else {
        return String::new();
    };
    let path = Path::new(path);
    if !path.is_file() {
        return String::new();
    }
    match fs::read(path) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            join_lines(&text)
        }
        Err(error) => {
            warn!(path = %path.display(), %error, "读取模板文件失败");
            String::new()
        }
    }
}

/// 按 Java `BufferedReader.readLine` 语义拼接文本：丢弃 `\n`/`\r\n`/`\r` 行终止符。
///
/// 形参 `text`：已解码的模板文本。
fn join_lines(text: &str) -> String {
    let mut joined = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let Some(index) = rest.find(['\r', '\n']) else {
            joined.push_str(rest);
            break;
        };
        joined.push_str(&rest[..index]);
        let mut chars = rest[index..].chars();
        let terminator = chars.next();
        let terminator_len = terminator.map_or(0, char::len_utf8);
        rest = &rest[index + terminator_len..];
        // `\r\n` 整体视为一个行终止符。
        if terminator == Some('\r')
            && let Some(stripped) = rest.strip_prefix('\n')
        {
            rest = stripped;
        }
        // 以行终止符结尾时不追加尾部空行（readLine 返回 null 结束循环）。
        if rest.is_empty() {
            break;
        }
    }
    joined
}

/// 解析目标系统打印服务（对齐源 `InstructionPrintUtil.resolveTargetService`）。
///
/// 逻辑名先经映射得到物理名，再遍历系统服务列表做忽略大小写的包含匹配，返回首个匹配的
/// 系统服务名。业务错误码均为 5000：无打印机 `未找到打印服务`、映射缺失
/// `未找到指定的打印机`、无匹配服务 `未找到{tool}打印机`。
///
/// 形参 `print_service_name`：打印机逻辑名（`require_print_name` 回写后为物理名）；
/// 形参 `tool_name`：指令工具名（`ZPL`/`TSPL`/`EPL`/`ESC/POS`）；
/// 形参 `names`：打印机名称缓存。
pub fn resolve_target_service(
    print_service_name: &str,
    tool_name: &str,
    names: &PrinterNameCache,
) -> Result<String, PrintError> {
    let printer_map = names.get_print_name_map();
    let services = names.lookup_print_services();
    resolve_target_service_with(
        print_service_name,
        tool_name,
        printer_map.as_ref(),
        &services,
    )
}

/// 在显式给定的映射与服务列表上执行目标服务解析（供测试注入两套查询不一致的快照）。
///
/// 形参 `print_service_name`：打印机逻辑名；
/// 形参 `tool_name`：指令工具名；
/// 形参 `printer_map`：逻辑名→物理名映射，无打印机时为 `None`；
/// 形参 `services`：系统打印机名称列表。
fn resolve_target_service_with(
    print_service_name: &str,
    tool_name: &str,
    printer_map: Option<&HashMap<String, String>>,
    services: &[String],
) -> Result<String, PrintError> {
    let Some(printer_map) = printer_map else {
        return Err(PrintError::business(CODE_UNKNOWN, "未找到打印服务"));
    };
    let Some(printer) = printer_map.get(print_service_name) else {
        return Err(PrintError::business(CODE_UNKNOWN, "未找到指定的打印机"));
    };
    let needle = printer.to_lowercase();
    for service in services {
        if service.to_lowercase().contains(&needle) {
            // 返回系统服务名（源返回 PrintService 的 PrinterName 属性值），而非映射值。
            return Ok(service.clone());
        }
    }
    Err(PrintError::business(
        CODE_UNKNOWN,
        format!("未找到{tool_name}打印机"),
    ))
}

/// 在指定目录创建唯一临时文件并写入字节（对齐源 `Files.createTempFile` + `Files.write`）。
///
/// 文件名形如 `{prefix}{pid}-{seq}.{extension}`；使用 `create_new` 避免覆盖既有文件，
/// 命名冲突时递增序号重试。写入失败时尽力删除半成品文件。
///
/// 形参 `dir`：临时文件目录；
/// 形参 `prefix`：文件名前缀；
/// 形参 `extension`：扩展名（不含点）；
/// 形参 `bytes`：写入内容。
pub(crate) fn create_provider_temp_file(
    dir: &Path,
    prefix: &str,
    extension: &str,
    bytes: &[u8],
) -> io::Result<PathBuf> {
    /// 进程内临时文件序号，保证同一进程内文件名唯一。
    static TEMP_FILE_SEQ: AtomicUsize = AtomicUsize::new(0);
    for _ in 0..100 {
        let sequence = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("{prefix}{}-{sequence}.{extension}", process::id()));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                if let Err(error) = file.write_all(bytes) {
                    drop(file);
                    let _ = fs::remove_file(&path);
                    return Err(error);
                }
                return Ok(path);
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        ErrorKind::AlreadyExists,
        "无法创建唯一临时模板文件",
    ))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs;
    use std::sync::Arc;

    use super::{
        check_label_temp_data, check_print_datas, check_route_params, join_lines, read_template,
        require_print_name, resolve_target_service, resolve_target_service_with,
    };
    use crate::engine::backend::PrinterCatalog;
    use crate::engine::error::PrintError;
    use crate::engine::names::PrinterNameCache;
    use crate::engine::request::PrintRequest;
    use crate::fonts::test_support::TempDir;

    /// 固定名称列表的假打印机目录。
    struct StaticCatalog {
        /// 系统打印机名称。
        names: Vec<String>,
    }

    impl PrinterCatalog for StaticCatalog {
        fn list_printer_names(&self) -> Vec<String> {
            self.names.clone()
        }
    }

    /// 以固定名称列表构造打印机名称缓存。
    ///
    /// 形参 `names`：系统打印机名称。
    fn cache(names: &[&str]) -> PrinterNameCache {
        PrinterNameCache::new(Arc::new(StaticCatalog {
            names: names.iter().map(|name| (*name).to_owned()).collect(),
        }))
    }

    #[test]
    fn should_check_route_params_like_source() {
        let mut request = PrintRequest {
            prt_tool_type: None,
            print_service_name: Some("printer".to_owned()),
            ..PrintRequest::default()
        };
        assert_eq!(
            check_route_params(&request),
            Err(PrintError::business(4001, "参数 prtToolType 不能为空"))
        );

        request.prt_tool_type = Some(4);
        request.print_service_name = None;
        assert_eq!(
            check_route_params(&request),
            Err(PrintError::business(4001, "参数 printServiceName 不能为空"))
        );

        request.print_service_name = Some(String::new());
        assert_eq!(
            check_route_params(&request),
            Err(PrintError::business(4001, "参数 printServiceName 不能为空"))
        );

        // 源 isEmpty（非 trim）：纯空白串合法。
        request.print_service_name = Some("   ".to_owned());
        assert!(check_route_params(&request).is_ok());
    }

    #[test]
    fn should_check_print_datas_and_label_temp_data() {
        let mut request = PrintRequest::default();
        assert_eq!(
            check_print_datas(&request),
            Err(PrintError::business(4001, "参数 printDatas 不能为空"))
        );
        request.print_datas = Some(Vec::new());
        assert_eq!(
            check_print_datas(&request),
            Err(PrintError::business(4001, "参数 printDatas 不能为空"))
        );
        request.print_datas = Some(vec![serde_json::Map::new()]);
        assert!(check_print_datas(&request).is_ok());

        let mut request = PrintRequest::default();
        assert_eq!(
            check_label_temp_data(&request),
            Err(PrintError::business(4001, "参数 labelTempData 不能为空"))
        );
        request.label_temp_data = Some(Vec::new());
        assert_eq!(
            check_label_temp_data(&request),
            Err(PrintError::business(4001, "参数 labelTempData 不能为空"))
        );
        request.label_temp_data = Some(vec![0]);
        assert!(check_label_temp_data(&request).is_ok());
    }

    #[test]
    fn should_require_print_name_and_write_back_physical_name() {
        let names = cache(&["PrinterA"]);
        let mut request = PrintRequest {
            print_service_name: Some("PrinterA".to_owned()),
            ..PrintRequest::default()
        };
        assert_eq!(
            require_print_name(&mut request, &names).expect("映射应命中"),
            "PrinterA"
        );
        assert_eq!(request.print_service_name.as_deref(), Some("PrinterA"));

        // 缺失逻辑名按源 String.format 输出 null 占位。
        let mut missing = PrintRequest::default();
        assert_eq!(
            require_print_name(&mut missing, &names).expect_err("缺失逻辑名应失败"),
            PrintError::business(5000, "打印服务[null]未找到")
        );

        // 逻辑名无映射与系统无打印机均为同一业务错误。
        let mut unknown = PrintRequest {
            print_service_name: Some("Missing".to_owned()),
            ..PrintRequest::default()
        };
        assert_eq!(
            require_print_name(&mut unknown, &names).expect_err("无映射应失败"),
            PrintError::business(5000, "打印服务[Missing]未找到")
        );
        let empty = cache(&[]);
        assert_eq!(
            require_print_name(&mut unknown, &empty).expect_err("无打印机应失败"),
            PrintError::business(5000, "打印服务[Missing]未找到")
        );
    }

    #[test]
    fn should_read_template_from_bytes_before_file() {
        let dir = TempDir::new("read-template-priority");
        let file = dir.path().join("tpl.txt");
        fs::write(&file, "FILE_#x#").expect("写入模板文件应成功");
        let request = PrintRequest {
            temp_data_byte: Some(b"BYTE_#x#".to_vec()),
            temp_path: Some(file.display().to_string()),
            ..PrintRequest::default()
        };
        assert_eq!(read_template(&request), "BYTE_#x#");

        // 空 tempDataByte 仍优先于文件（源 tempData != null 判定）。
        let empty_bytes = PrintRequest {
            temp_data_byte: Some(Vec::new()),
            temp_path: Some(file.display().to_string()),
            ..PrintRequest::default()
        };
        assert_eq!(read_template(&empty_bytes), "");
    }

    #[test]
    fn should_read_template_file_with_read_line_semantics() {
        let dir = TempDir::new("read-template-lines");
        let file = dir.path().join("tpl.txt");
        let request = |path: &std::path::Path| PrintRequest {
            temp_path: Some(path.display().to_string()),
            ..PrintRequest::default()
        };

        fs::write(&file, "line1\r\nline2\nline3\rline4").expect("写入模板文件应成功");
        assert_eq!(read_template(&request(&file)), "line1line2line3line4");

        fs::write(&file, "trailing\n").expect("写入模板文件应成功");
        assert_eq!(read_template(&request(&file)), "trailing");

        fs::write(&file, "a\n\nb").expect("写入模板文件应成功");
        assert_eq!(read_template(&request(&file)), "ab");

        fs::write(&file, "a\r\r\nb").expect("写入模板文件应成功");
        assert_eq!(read_template(&request(&file)), "ab");

        fs::write(&file, "").expect("写入空模板应成功");
        assert_eq!(read_template(&request(&file)), "");
    }

    #[test]
    fn should_return_empty_template_without_bytes_or_regular_file() {
        assert_eq!(read_template(&PrintRequest::default()), "");
        let missing = PrintRequest {
            temp_path: Some("no-such-template-file.txt".to_owned()),
            ..PrintRequest::default()
        };
        assert_eq!(read_template(&missing), "");
        let dir = TempDir::new("read-template-directory");
        let directory = PrintRequest {
            temp_path: Some(dir.path().display().to_string()),
            ..PrintRequest::default()
        };
        assert_eq!(read_template(&directory), "");
    }

    #[test]
    fn should_decode_invalid_utf8_lossily() {
        let request = PrintRequest {
            temp_data_byte: Some(b"x\xFFy".to_vec()),
            ..PrintRequest::default()
        };
        assert_eq!(read_template(&request), "x\u{FFFD}y");

        // Rust 逐非法字节替换；Java 对代理区畸形序列整体替换（P-71 粒度差异）。
        let directory = TempDir::new("read-template-lossy");
        let file = directory.path().join("tpl.txt");
        fs::write(&file, b"\xED\xA0\x80").expect("写入非法 UTF-8 应成功");
        let request = PrintRequest {
            temp_path: Some(file.display().to_string()),
            ..PrintRequest::default()
        };
        assert_eq!(read_template(&request), "\u{FFFD}\u{FFFD}\u{FFFD}");
    }

    #[test]
    fn should_join_lines_like_buffered_read_line() {
        assert_eq!(join_lines(""), "");
        assert_eq!(join_lines("a"), "a");
        assert_eq!(join_lines("a\n"), "a");
        assert_eq!(join_lines("\r\n"), "");
        assert_eq!(join_lines("a\rb\nc\r\nd"), "abcd");
        assert_eq!(join_lines("a\n\n"), "a");
    }

    #[test]
    fn should_resolve_target_service_from_identity_map() {
        let names = cache(&["MyPrinter"]);
        assert_eq!(
            resolve_target_service("MyPrinter", "ZPL", &names).expect("包含匹配应命中"),
            "MyPrinter"
        );

        let error = resolve_target_service("Missing", "ZPL", &names).expect_err("映射缺失应失败");
        assert_eq!(error, PrintError::business(5000, "未找到指定的打印机"));

        let empty = cache(&[]);
        let error = resolve_target_service("A", "ZPL", &empty).expect_err("无打印机应失败");
        assert_eq!(error, PrintError::business(5000, "未找到打印服务"));
    }

    #[test]
    fn should_resolve_target_service_by_case_insensitive_contains() {
        // 映射值与系统服务名不同（测试注入），验证返回系统服务名而非映射值。
        let map = HashMap::from([("logical".to_owned(), "zebra".to_owned())]);
        assert_eq!(
            resolve_target_service_with(
                "logical",
                "TSPL",
                Some(&map),
                &["ZEbra 300".to_owned(), "other".to_owned()],
            )
            .expect("忽略大小写包含匹配应命中"),
            "ZEbra 300"
        );

        let error =
            resolve_target_service_with("logical", "ESC/POS", Some(&map), &["other".to_owned()])
                .expect_err("无包含匹配应失败");
        assert_eq!(error, PrintError::business(5000, "未找到ESC/POS打印机"));

        let error = resolve_target_service_with("logical", "EPL", Some(&map), &[])
            .expect_err("空服务列表应失败");
        assert_eq!(error, PrintError::business(5000, "未找到EPL打印机"));
    }
}
