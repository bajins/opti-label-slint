//! 打印调度器：按 `prtToolType` 路由到注册的打印提供者。
//!
//! 核心逻辑对齐源 `PrintDispatcher`：
//! - 构造期按 [`PrintProvider::tool_type`] 建立索引，重复类型视为配置错误并返回错误
//!   （源 `IllegalStateException`「打印提供者类型冲突: type=...」）；
//! - 打印前先执行入口资源校验（[`PrintRequest::validate_ingress`]，Rust 新增 DoS 缓解，
//!   REST/WS/桌面统一生效），随后校验 `prtToolType`（缺失 4001），编码解析或索引查找
//!   失败统一 2461「打印工具类型[code]未找到对应的打印提供者」；
//! - 路由命中后对 `printDatas` 每行写入 `requestTimeZone` 并委托提供者。
//!
//! 时区语义：源对每行 `Date` 值按系统默认时区格式化为 `yyyy-MM-dd HH:mm:ss` 再解析回
//! `Date`，并写入 `java.util.TimeZone` 对象；Rust 数据行的日期以规范日期字符串承载，
//! 不重解析（保持原值），每行写入服务器本地偏移字符串 `UTC`/`UTC±HH:MM`（覆盖既有值），
//! 供模板渲染的行级时区使用（差异登记 parity）。
//!
//! 设计意图：调度器只做路由与时区归一，不感知具体打印工具；提供者索引在构造期固化，
//! 运行期 O(1) 查找。

use std::collections::HashMap;
use std::sync::Arc;

use chrono::Local;
use ol_core::model::PrtToolType;
use ol_core::print::data::REQUEST_TIME_ZONE_KEY;
use serde_json::Value;

use crate::engine::error::CODE_PARAM_REQUIRED;
use crate::engine::error::CODE_UNSUPPORTED_TOOL_TYPE;
use crate::engine::error::PrintError;
use crate::engine::provider::PrintProvider;
use crate::engine::provider::PrintRuntime;
use crate::engine::request::PrintRequest;

/// 打印调度器：工具类型到提供者的索引。
pub struct PrintDispatcher {
    /// 构造期固化的提供者索引。
    providers: HashMap<PrtToolType, Arc<dyn PrintProvider>>,
}

impl PrintDispatcher {
    /// 构造调度器并建立提供者索引。
    ///
    /// 同一工具类型注册多个提供者属配置错误，返回中文冲突文案（源启动期 fail-fast）。
    ///
    /// 形参 `providers`：全部打印提供者。
    pub fn new(providers: Vec<Arc<dyn PrintProvider>>) -> Result<Self, String> {
        let mut index = HashMap::with_capacity(providers.len());
        for provider in providers {
            let tool_type = provider.tool_type();
            if index.contains_key(&tool_type) {
                return Err(format!("打印提供者类型冲突: type={}", tool_type.as_str()));
            }
            index.insert(tool_type, provider);
        }
        Ok(Self { providers: index })
    }

    /// 执行打印调度。
    ///
    /// 形参 `request`：打印请求，路由前先执行入口资源校验，成功后原地写入行级时区并回写
    /// 提供者派生字段；
    /// 形参 `env`：运行期端口与资源集合。
    pub fn print(
        &self,
        request: &mut PrintRequest,
        env: &PrintRuntime,
    ) -> Result<String, PrintError> {
        // 入口大小/别名上限先于路由校验，所有调用方（REST/WS/桌面）统一生效。
        request.validate_ingress()?;
        let provider = self.select_provider(request)?;
        normalize_time_zone(request);
        provider.print(request, env)
    }

    /// 查询系统打印机名称列表（对齐源 `PrintDispatcher.getPrintNames`）。
    ///
    /// 形参 `env`：运行期端口与资源集合（使用其打印机名称缓存）。
    pub fn get_print_names(&self, env: &PrintRuntime) -> Vec<String> {
        env.names.lookup_print_services()
    }

    /// 停机钩子：释放各提供者持有的进程级外部资源（BarTender 自动化单例等）。
    ///
    /// 可重复调用；提供者实现应保证幂等。
    pub fn shutdown(&self) {
        for provider in self.providers.values() {
            provider.shutdown();
        }
    }

    /// 校验工具类型并查找提供者。
    ///
    /// 形参 `request`：打印请求（读取 `prtToolType`）。
    fn select_provider(
        &self,
        request: &PrintRequest,
    ) -> Result<&Arc<dyn PrintProvider>, PrintError> {
        let Some(code) = request.prt_tool_type else {
            return Err(PrintError::business(
                CODE_PARAM_REQUIRED,
                "参数 prtToolType 不能为空",
            ));
        };
        PrtToolType::from_code(code)
            .and_then(|tool_type| self.providers.get(&tool_type))
            .ok_or_else(|| {
                PrintError::business(
                    CODE_UNSUPPORTED_TOOL_TYPE,
                    format!("打印工具类型[{code}]未找到对应的打印提供者"),
                )
            })
    }
}

/// 对 `printDatas` 每行写入服务器本地时区偏移字符串（覆盖既有值）。
///
/// 源对 `Date` 值的重格式化在 Rust 无对应类型，规范日期字符串保持原值；空数据列表
/// 不写入任何字段（对齐源 `normalizeTimeZone` 的提前返回）。
///
/// 形参 `request`：打印请求。
fn normalize_time_zone(request: &mut PrintRequest) {
    if request
        .print_datas
        .as_ref()
        .is_none_or(|rows| rows.is_empty())
    {
        return;
    }
    let time_zone = format_utc_offset(local_offset_seconds());
    request.request_time_zone = Some(time_zone.clone());
    if let Some(rows) = request.print_datas.as_mut() {
        for row in rows {
            row.insert(
                REQUEST_TIME_ZONE_KEY.to_owned(),
                Value::String(time_zone.clone()),
            );
        }
    }
}

/// 返回服务器当前本地时区相对 UTC 的偏移（秒）。
fn local_offset_seconds() -> i32 {
    Local::now().offset().local_minus_utc()
}

/// 把偏移秒数格式化为 `UTC` 或 `UTC±HH:MM`。
///
/// 零偏移写作 `UTC`；其余按两位小时与两位分钟输出（忽略不足一分钟的历史秒级偏移）。
/// 该格式与 `ol-core::print::data` 的行级时区解析保持一致。
///
/// 形参 `offset_seconds`：相对 UTC 的偏移秒数（东八区为 28800）。
fn format_utc_offset(offset_seconds: i32) -> String {
    if offset_seconds == 0 {
        return "UTC".to_owned();
    }
    let sign = if offset_seconds < 0 { '-' } else { '+' };
    let absolute = offset_seconds.unsigned_abs();
    let hours = absolute / 3600;
    let minutes = (absolute % 3600) / 60;
    format!("UTC{sign}{hours:02}:{minutes:02}")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ol_core::model::PrtToolType;
    use ol_core::print::dispatch::RawPrinterBackend;
    use serde_json::json;

    use super::{PrintDispatcher, format_utc_offset, local_offset_seconds, normalize_time_zone};
    use crate::engine::backend::{
        BitmapPrinterBackend, DocPrinterBackend, HtmlRenderer, PrinterCatalog,
    };
    use crate::engine::callback::PrintCallbackExecutor;
    use crate::engine::com::NoopComBackend;
    use crate::engine::error::PrintError;
    use crate::engine::names::PrinterNameCache;
    use crate::engine::provider::PrintProvider;
    use crate::engine::provider::PrintRuntime;
    use crate::engine::queue::PrintQueueService;
    use crate::engine::request::{MAX_CONTENT_BYTES, MAX_TEMPLATE_BYTES, PrintRequest};
    use crate::engine::settings::PrintSettings;
    use crate::engine::strategy::RenderBackends;
    use crate::engine::strategy::test_support::{
        FakeBitmap, FakeDoc, FakeHtml, NoopRaw, empty_fonts,
    };
    use crate::engine::task::PrintTaskManager;

    /// 不执行实际打印的桩提供者。
    struct StubProvider {
        /// 声明的工具类型。
        tool_type: PrtToolType,
    }

    impl PrintProvider for StubProvider {
        fn tool_type(&self) -> PrtToolType {
            self.tool_type
        }

        fn print(
            &self,
            _request: &mut PrintRequest,
            _env: &PrintRuntime,
        ) -> Result<String, PrintError> {
            Ok("stub".to_owned())
        }
    }

    /// 构造一个桩提供者。
    ///
    /// 形参 `tool_type`：工具类型。
    fn provider(tool_type: PrtToolType) -> Arc<dyn PrintProvider> {
        Arc::new(StubProvider { tool_type })
    }

    /// 无打印机的假目录（仅用于构造运行期上下文）。
    struct EmptyCatalog;

    impl PrinterCatalog for EmptyCatalog {
        /// 返回空打印机列表。
        fn list_printer_names(&self) -> Vec<String> {
            Vec::new()
        }
    }

    /// 构造仅用于入口校验测试的最小运行期上下文。
    fn test_runtime() -> PrintRuntime {
        let fonts = Arc::new(empty_fonts("dispatcher-ingress"));
        let bitmap: Arc<dyn BitmapPrinterBackend> = Arc::new(FakeBitmap::new(None));
        let doc: Arc<dyn DocPrinterBackend> = Arc::new(FakeDoc::new());
        let html: Arc<dyn HtmlRenderer> = Arc::new(FakeHtml::new());
        let raw: Arc<dyn RawPrinterBackend> = Arc::new(NoopRaw);
        let backends = RenderBackends::new(
            Arc::clone(&raw),
            Arc::clone(&doc),
            Arc::clone(&bitmap),
            Arc::clone(&html),
            Arc::clone(&fonts),
            None,
        );
        let tasks = Arc::new(PrintTaskManager::new());
        let callback = Arc::new(PrintCallbackExecutor::new());
        let settings = Arc::new(PrintSettings::default());
        let names = Arc::new(PrinterNameCache::new(Arc::new(EmptyCatalog)));
        let queue = Arc::new(PrintQueueService::new(
            backends,
            Arc::clone(&tasks),
            Arc::clone(&callback),
            Arc::clone(&settings),
            Arc::clone(&fonts),
            None,
            Arc::new(EmptyCatalog),
        ));
        PrintRuntime {
            names,
            raw,
            doc,
            bitmap,
            queue,
            settings,
            fonts,
            tasks,
            callback,
            html,
            pdfium_dir: None,
            com: Arc::new(NoopComBackend),
        }
    }

    /// 记录 `print` 调用次数的桩提供者。
    struct CountingProvider {
        /// 声明的工具类型。
        tool_type: PrtToolType,
        /// 已调用次数。
        calls: AtomicUsize,
    }

    impl CountingProvider {
        /// 创建计数提供者。
        ///
        /// 形参 `tool_type`：工具类型。
        fn new(tool_type: PrtToolType) -> Arc<Self> {
            Arc::new(Self {
                tool_type,
                calls: AtomicUsize::new(0),
            })
        }

        /// 返回已调用次数。
        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl PrintProvider for CountingProvider {
        /// 返回声明的工具类型。
        fn tool_type(&self) -> PrtToolType {
            self.tool_type
        }

        /// 累加调用次数并返回固定结果。
        fn print(
            &self,
            _request: &mut PrintRequest,
            _env: &PrintRuntime,
        ) -> Result<String, PrintError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok("stub".to_owned())
        }
    }

    #[test]
    fn should_reject_ingress_limits_before_reaching_provider() {
        let provider = CountingProvider::new(PrtToolType::Zpl);
        let dispatcher = PrintDispatcher::new(vec![provider.clone() as Arc<dyn PrintProvider>])
            .expect("构造调度器应成功");
        let env = test_runtime();

        let mut oversized_template = PrintRequest {
            prt_tool_type: Some(PrtToolType::Zpl.code()),
            label_temp_data: Some(vec![b'x'; MAX_TEMPLATE_BYTES + 1]),
            ..PrintRequest::default()
        };
        let error = dispatcher
            .print(&mut oversized_template, &env)
            .expect_err("模板超限应拒绝");
        assert!(matches!(error, PrintError::System(_)));
        assert!(error.message().contains("模板数据超过大小上限"));
        assert!(error.message().contains("labelTempData"));
        assert_eq!(provider.calls(), 0, "入口校验失败不应触达提供者");

        let mut oversized_content = PrintRequest {
            prt_tool_type: Some(PrtToolType::Zpl.code()),
            pdf_data: Some(vec![0; MAX_CONTENT_BYTES + 1]),
            ..PrintRequest::default()
        };
        let error = dispatcher
            .print(&mut oversized_content, &env)
            .expect_err("内容超限应拒绝");
        assert!(matches!(error, PrintError::System(_)));
        assert!(error.message().contains("内容数据超过大小上限"));
        assert!(error.message().contains("pdfData"));
        assert_eq!(provider.calls(), 0, "入口校验失败不应触达提供者");

        let mut valid = PrintRequest {
            prt_tool_type: Some(PrtToolType::Zpl.code()),
            ..PrintRequest::default()
        };
        assert_eq!(dispatcher.print(&mut valid, &env), Ok("stub".to_owned()));
        assert_eq!(provider.calls(), 1, "通过入口校验后应触达提供者");
    }

    #[test]
    fn should_reject_duplicate_provider_types() {
        let error =
            PrintDispatcher::new(vec![provider(PrtToolType::Zpl), provider(PrtToolType::Zpl)])
                .err()
                .expect("重复类型应失败");
        assert_eq!(error, "打印提供者类型冲突: type=ZPL");

        assert!(
            PrintDispatcher::new(vec![
                provider(PrtToolType::Zpl),
                provider(PrtToolType::Tspl),
            ])
            .is_ok()
        );
    }

    #[test]
    fn should_select_provider_with_4001_and_2461_errors() {
        let dispatcher =
            PrintDispatcher::new(vec![provider(PrtToolType::Zpl)]).expect("构造调度器应成功");

        let missing = PrintRequest::default();
        assert_eq!(
            dispatcher
                .select_provider(&missing)
                .err()
                .expect("缺失工具类型应失败"),
            PrintError::business(4001, "参数 prtToolType 不能为空")
        );

        let unknown = PrintRequest {
            prt_tool_type: Some(99),
            ..PrintRequest::default()
        };
        assert_eq!(
            dispatcher
                .select_provider(&unknown)
                .err()
                .expect("未知编码应失败"),
            PrintError::business(2461, "打印工具类型[99]未找到对应的打印提供者")
        );

        // 合法编码但未注册提供者同样 2461。
        let unregistered = PrintRequest {
            prt_tool_type: Some(5),
            ..PrintRequest::default()
        };
        assert_eq!(
            dispatcher
                .select_provider(&unregistered)
                .err()
                .expect("未注册提供者应失败"),
            PrintError::business(2461, "打印工具类型[5]未找到对应的打印提供者")
        );

        let registered = PrintRequest {
            prt_tool_type: Some(4),
            ..PrintRequest::default()
        };
        assert!(dispatcher.select_provider(&registered).is_ok());
    }

    #[test]
    fn should_format_utc_offsets() {
        assert_eq!(format_utc_offset(0), "UTC");
        assert_eq!(format_utc_offset(8 * 3600), "UTC+08:00");
        assert_eq!(format_utc_offset(-(5 * 3600 + 30 * 60)), "UTC-05:30");
        assert_eq!(format_utc_offset(3600), "UTC+01:00");
        assert_eq!(format_utc_offset(900), "UTC+00:15");
        assert_eq!(format_utc_offset(-60), "UTC-00:01");
    }

    #[test]
    fn should_normalize_time_zone_on_every_row() {
        let mut request = PrintRequest {
            print_datas: Some(vec![
                serde_json::Map::from_iter([
                    ("orderTime".to_owned(), json!("2026-01-02 03:04:05")),
                    ("requestTimeZone".to_owned(), json!("OLD")),
                ]),
                serde_json::Map::from_iter([("qty".to_owned(), json!(1))]),
            ]),
            ..PrintRequest::default()
        };
        normalize_time_zone(&mut request);

        let expected = format_utc_offset(local_offset_seconds());
        assert_eq!(
            request.request_time_zone.as_deref(),
            Some(expected.as_str())
        );
        let rows = request.print_datas.as_ref().expect("数据行应保留");
        for row in rows {
            assert_eq!(
                row.get("requestTimeZone")
                    .and_then(serde_json::Value::as_str),
                Some(expected.as_str()),
                "既有 requestTimeZone 应被覆盖"
            );
        }
        // 规范日期字符串保持原值，不重解析。
        assert_eq!(
            rows[0].get("orderTime"),
            Some(&json!("2026-01-02 03:04:05"))
        );
        assert_eq!(rows[1].get("qty"), Some(&json!(1)));
    }

    #[test]
    fn should_skip_time_zone_normalization_without_rows() {
        for print_datas in [None, Some(Vec::new())] {
            let mut request = PrintRequest {
                print_datas,
                ..PrintRequest::default()
            };
            normalize_time_zone(&mut request);
            assert_eq!(request.request_time_zone, None);
        }
    }
}
