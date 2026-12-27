# P5 扩展能力 Implementation Plan

> 状态：**已执行完成（2026-12-27）**。Task 1–9 全部完成并提交（COM/BarTender/CodeSoft、WebView2、设备发现三协议、规则工作台算法/UI/入口）；终验 `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace` **2130 passed / 0 failed / 11 ignored**（57 套件）、`cargo build --workspace` 全部通过；gated 冒烟（COM/WebView2/UDP/mDNS）全部通过，`scripts/gen-p5-goldens.ps1 -Verify` 输出 `VERIFY PASS`（121 例），启动冒烟标题「图码通」无残留，源项目只读复核一致。验收与门控记录追加至 `docs/build-notes.md` §3.15，人工清单见 `docs/p5-manual-verification-checklist.md`，差异台账见 `docs/parity/README.md`（P-212～P-254；后续从 P-255 起续写），规格同步见 `docs/specs/03-print-domain.md` §8/§9/§12、`docs/specs/02-ui-data-contracts.md` §B3/B4/C3/C4 与 `docs/specs/07-rulegen-workbench.md` §7。

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development（推荐）或 superpowers:executing-plans 逐任务执行。步骤使用 checkbox 跟踪：每任务 = 独立测试周期 + 独立审查门；先写失败测试/Golden → 实现 → 通过 → 独立审查 → 全量回归 → 提交。

**Goal:** 在 P0–P4 之上交付四个扩展能力：BarTender/CodeSoft COM 自动化打印（含多列 `.xls` 最小 BIFF8 写入器与 `.xlsx`）、WebView2 HTML→PDF/HTML 截图（替换 `UnavailableHtmlRenderer` 占位）、设备发现三协议（UDP 组播 / mDNS / Gossip SWIM + REST/WS + 打印机查询远程表）、从图生成规则工作台（`ol-ocr::rulegen` 算法 + `ol-app` 全幅工作台弹窗与详情页接线）。验收：COM 调用序列/数据写入/错误文案用 `ComBackend` 假实现与单元测试固化；WebView2 真实运行时 gated 冒烟；发现协议编解码 Golden + 本地回环/多播/模拟对端测试；规则工作台算法与 Java Golden 对齐、UI 交互纯逻辑单测与 Slint 编译；交付人工验证清单（真实 BarTender/CodeSoft/实体打印机/局域网发现）。

**Architecture:** COM 端口 `ComBackend`/`ComValue`/`ComObject` 定义在 `ol-print::engine::com`，Windows `IDispatch` 晚绑定 + STA 工作线程 + 消息泵 + DISPID 缓存 + 超时/重建在 `ol-app::com`（新增白名单 FFI 模块，模块级 `#[allow(unsafe_code)]`）；BarTender/CodeSoft Provider 的调用序列、重试、数据准备与错误文案在 `ol-print::engine::provider::{bartender,codesoft}`，多列数据源写入（`rust_xlsxwriter` + 自实现最小 BIFF8）在 `ol-print::engine::com::excel`。WebView2 渲染器在 `ol-app::webview2`（新增白名单 FFI 模块），实现 `ol-print::engine::backend::HtmlRenderer` 并注入 `PrintRuntime`/`PrintServices`。发现域：模型/注册表/编解码/三协议/服务在 `ol-print::discovery`（tokio），REST/WS 在 `ol-server::discovery`/`ws_discovery`，应用装配与 `PrinterQuery` 远程表在 `ol-app`，配置沿用 `ol-core::config::DiscoveryConfig`。规则工作台算法在 `ol-ocr::rulegen`（纯逻辑，复用 `ol-core::qrtext` 与 `ol-core::javacompat`），UI 工作台在 `ol-app`（`pages/label_tpl.rs` 入口替换 P-17 占位）。

**Tech Stack:** Rust 2024（`rustc 1.101`，MSVC）、`windows 0.62`（新增 `Win32_System_Com`/`Win32_System_Ole`/`Win32_System_Variant`/`Win32_System_Com_StructuredStorage` 等特性）、`webview2-com = "=0.39.1"`（workspace 已缓存）、`calamine = "=0.38.0"`、`rust_xlsxwriter = "=0.79.4"`（workspace 已有）、`mdns-sd = "0.23"`（新增）、`network-interface`（workspace）、`tokio`（已有）、`reqwest`（已有）、`serde`/`serde_json`、`rand`；Slint 1.19.1；源 Java 项目 `E:\projects\opti-label` 只读。

**Spec:** `docs/specs/03-print-domain.md`（§8 HTML→PDF、§9 COM/BarTender/CodeSoft、§12 设备发现与配置默认值）、`docs/specs/02-ui-data-contracts.md`（§B 打印机查询/标签模板与从图生成入口、§C `/api/discovery/*` 与 `/ws/discovery`）、`docs/specs/07-rulegen-workbench.md`（工作台模块/交互/确认回填/算法/测试策略）、`docs/specs/06-ui-capabilities.md`、`docs/superpowers/specs/2026-12-19-opti-label-rust-slint-design.md`（§6.4/§6.5/§6.6、§3 环境事实）、`docs/superpowers/plans/2026-12-21-opti-label-master-roadmap.md`。源 Java：`print/service/bartender/*`、`print/service/codesoft/*`、`print/util/pdf/HtmlToPdfRenderer.java`、`print/common/renderstrategy/HtmlGraphicsStrategy.java`、`print/discovery/**`、`controller/DiscoveryController.java`、`websocket/handler/DiscoveryWebSocketHandler.java`、`view/page/printer/PrinterQueryView.java`、`view/page/ocr/rulegen/**`、`util/regex/**` 与对应源测试；规格与 Java 冲突按 Java 实测并同步修订规格/parity。

## Global Constraints

- 只写入 `E:\projects\opti-label-slint` 与 `%TEMP%`；源项目只读，禁止编译输出到源目录。
- 提交规范：Conventional Commits；**禁止 `Co-Authored-By` 行**（用户全局规范优先）。
- 库代码禁止 `unwrap()/expect()/panic!`（测试除外）；错误统一 `AppError`/`PrintError`；中文注释；方法注释说明每个形参；禁止注释引用外部文档章节号；禁止行内全限定路径（用文件头 `use`）。
- `unsafe_code = "deny"` 保持；P5 新增白名单仅 `crates/ol-app/src/com.rs` 与 `crates/ol-app/src/webview2.rs`（模块级 `#[allow(unsafe_code)]`，每个 `unsafe` 块写 `// SAFETY:` 依据），并同步更新项目 `CLAUDE.md` §5 FFI 白名单（控制者裁决 1）。
- 所有字符串/日期/数值 Java 语义复用 `ol_core::javacompat`；用户可见文案（中文标点）逐字对齐源；不得自行改写。
- 新增依赖钉版本：`mdns-sd = "0.23"`、`webview2-com = "=0.39.1"`（workspace 加）；`windows` 新特性按需；`socket2` 仅在标准库能力不足时少量引入并说明。所有依赖必须本机编译通过并记录。
- 每个任务结束必须：`cargo fmt --all`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace` 通过，再提交。
- 构建环境（Git Bash）：`export PATH="$TEMP/optilabel-tools/cmake/bin:$TEMP/optilabel-tools/nasm:$PATH"`、`export PERL="$TEMP/optilabel-tools/strawberry/perl/bin/perl.exe"`、`export LIBCLANG_PATH="$TEMP/optilabel-tools/libclang/clang/native"`。并行链接 1102 时用 `CARGO_BUILD_JOBS=4`。
- 测试使用 `%TEMP%/ol-*-<pid>-<seq>` 独占目录并清理；测试禁止共享状态；真实 COM/WebView2/局域网多播/广播用例必须 env-gated（`OL_COM_SMOKE=1`、`OL_WEBVIEW2_SMOKE=1`、`OL_DISCOVERY_NET_SMOKE=1`）可跳过并记录原因，不伪造通过；本机未安装 BarTender/CodeSoft 时 COM 真实调用跳过。
- 注释中文；Slint 只用 `Theme` 令牌；可交互控件焦点环/`accessible-role`/`label`；对话框焦点陷阱/Esc/Enter/焦点归还；画布/工作台点击层事件坐标纯逻辑。
- 所有与源差异登记 `docs/parity/README.md`，编号从 P-212 起续写，状态 `待 P6 签收`。

## Review Focus

1. **COM 边界与资源**：STA 专用线程 + 消息泵；`IDispatch::Invoke` 参数/返回值/VT_DISPATCH/VT_BYREF/DISPATCH_PROPERTYPUT 语义；DISPID 缓存键；超时后重建工作线程；`btApp` 持久单例与退出钩子/CodeSoft `CloseAll(1)`；`.btw` 临时不删、`.lbl` 结束时删；`tempPath` 复用或 `labelTempData` 写临时模板。测试 Task 1/2。
2. **多列数据源**：`datasFileName` 以 `xls` 结尾→`.xls`（BIFF8 最小写入器，calamine 可读回）否则 `.xlsx`（rust_xlsxwriter）；文件存在时读第一个 sheet 清空所有行，否则新建 `Sheet1`；表头=首行 keySet 顺序；数据行按表头取值（Date→`yyyy-MM-dd HH:mm:ss`，其余 toString）；写入失败 → `PrintException(5000,"写入 bartender 多列打印数据源文件失败")`；`datasPath/datasFileName` 为空 → `PrintException(5000)`。测试 Task 2。
3. **HTML→PDF/截图**：WebView2 `PrintToPdf` A4 8.27×11.69in、ShouldPrintBackgrounds、无页眉页脚、scale 1、默认边距、超时与关闭；user-data 目录在 temp；空 HTML→`PrintSystemException("HTML 内容为空")`，失败→`"HTML 渲染 PDF 失败"`；`rasterize_html` 截图/合成白底与源 Flying Saucer 差异登记；HTML 空/文本字节解码；替换占位后 `PrintDispatcher` 路径与 `PrintServices` 装配；真实运行时 gated 冒烟。测试 Task 3。
4. **发现三协议**：UDP 报文 `0x01 + int32 大端长度 + JSON` 最大 4096、TTL 1、心跳 5s、过滤自身；mDNS 服务类型/实例/TXT 键与 10s 续约；Gossip TCP 长度前缀帧 JOIN/LEAVE/PING/ACK/PING_REQ/PING_REQ_ACK/PING_REQ_NACK、UDP 广播 ALIVE/SUSPECT/DEAD、incarnation 冲突、间接探测 3、suspect 5s、成员表反熵；`PeerRegistry` 15s/5s 过期、ONLINE/UPDATE/OFFLINE；`discovery.enabled=false` 不启动、`clientId` 空 UUID、`clientName` 默认；REST/WS 路由仅启用时注册（或按源）；打印机查询远程表数据源与刷新摘要。测试 Task 4/5。
5. **从图生成**：`WorkbenchModel` 行轨/码轨、文本段/码段/折叠区间/忽略区间、字段重排、手改锁优先；`RegexComposer`/`QrTemplateComposer`/`IgnoredRangeReverter` 合成/回显互逆与嵌套/重叠/控制字符转义；`ConfirmCollector` 合并/覆盖/冲突与 `ConfirmPlan`；回填覆盖规则（字段级 `ocrExpression/qrcodeExpression/escapeExpression` 非空覆盖；新字段新增；备注保留；双主规则；dirty/toast/闪烁/不落库）；工作台弹窗打开/OCR/缓存键/加载/失败重试/viewOnly/底部按钮/二级弹窗/未保存关闭确认。测试 Task 6/7/8。
6. **入口/接口**：`PrinterQuery` 远程表（`IP 地址` 等）与无发现提示/刷新摘要；标签模板「从图生成」替换 P-17 占位（VIEW 只读打开）；`/api/discovery/{peers,self,heartbeat,status}` 方法/字段/`lastSeen` epoch ms；`/ws/discovery` 行为；与既有 OCR/print 路由合并监听；停机停止发现提供者与任务。测试 Task 5/8/9。

---

### Task 1: COM 端口与 Windows STA 后端（`ol-print::engine::com` + `ol-app::com`）

**依赖：** 无（P3c `PrintProvider`/`PrintRuntime` 已完成）。

**Files:**
- Create: `crates/ol-print/src/engine/com/mod.rs`（`ComBackend`/`ComObject`/`ComValue`/`ComError`/`ComCall` 等）
- Create: `crates/ol-app/src/com.rs`（Windows `IDispatch` STA 工作线程实现；模块级 `#[allow(unsafe_code)]`）
- Modify: `crates/ol-print/Cargo.toml`（如需 `serde_json`/`tracing` 已有）、`crates/ol-app/Cargo.toml`（`windows` 新特性 `Win32_System_Com`、`Win32_System_Ole`、`Win32_System_Variant`、`Win32_System_Com_StructuredStorage`、`Win32_System_Rpc` 等按编译）、`crates/ol-app/src/main.rs`（`mod com;`）、`CLAUDE.md` §5 FFI 白名单
- Test: 模块内联测试；`crates/ol-print/tests/com_fake.rs`（假后端序列校验工具）；`ol-app::com` 真 COM gated 测试（`OL_COM_SMOKE=1`，如用 `Scripting.Dictionary`/WScript.Shell 等本机已注册 COM 作探针）

**Interfaces:**
- 纯逻辑端口（`ol-print::engine::com`）：
  ```rust
  #[derive(Debug, Clone, PartialEq)]
  pub enum ComValue { Empty, Null, Bool(bool), Int(i64), Double(f64), String(String), Object(ComObject), ByRef(Box<ComValue>) }
  #[derive(Clone)] pub struct ComObject { /* id/name handle in backend, e.g. Arc<dyn ComObjectOps> or opaque u64 + backend Arc */ }
  pub enum ComCall {
      Get { object: ComObject, name: String },
      Put { object: ComObject, name: String, value: ComValue },
      Invoke { object: ComObject, name: String, args: Vec<ComValue> },
  }
  pub trait ComBackend: Send + Sync {
      fn create_object(&self, prog_id: &str) -> Result<ComObject, ComError>;
      fn get(&self, object: &ComObject, name: &str) -> Result<ComValue, ComError>;
      fn put(&self, object: &ComObject, name: &str, value: ComValue) -> Result<(), ComError>;
      fn call(&self, object: &ComObject, name: &str, args: Vec<ComValue>) -> Result<ComValue, ComError>;
      fn is_available(&self, prog_id: &str) -> bool; // 或 create_object 错误映射
      // 持久单例/退出钩子按序：destroy_object 或 provider 调 Quit
  }
  pub enum ComError { NotAvailable(String), ConnectionFailed(String), Invoke(String), Timeout }
  ```
  （实现可调整命名/封装；provider 只依赖该 trait，假后端可在测试构建树/调用记录。）
- `ol-app::com::WindowsComBackend`：
  - 专用 STA 线程（`CoInitializeEx(COINIT_APARTMENTTHREADED)`）循环执行任务并在等待期间处理消息泵（`PeekMessageW`/`TranslateMessage`/`DispatchMessageW`），阻塞调用方等待响应（可超时，超时后丢弃/重建 STA 线程，源 30s/60s 由 Provider 传入）；
  - `CLSIDFromProgID` + `CoCreateInstance::<_, IDispatch>`；`GetIDsOfNames` + DISPID 缓存（按 ProgID/对象类型缓存名称→DISPID）；`Invoke` 支持 `DISPATCH_PROPERTYGET`/`DISPATCH_PROPERTYPUT`/`DISPATCH_METHOD`，参数顺序/`DISPPARAMS` 反转、`VARIANT` 转换（VT_BSTR/VT_R8/VT_I4/VT_BOOL/VT_DISPATCH/VT_BYREF/VT_EMPTY/VT_NULL），`EXCEPINFO`；对象表 `HashMap<u64, IDispatch>` + 释放；`ComError` 映射到源错误分类（`UnsatisfiedLinkError/NoClassDefFoundError`→`连接 Bartender 失败，请检查 Jacob 与 Bartender 安装`；ComFail→对应；其它→通用；测试用假后端验证文案，真实 COM 仅 gated）；
  - `Drop`/退出钩子：释放全部对象；不阻塞退出（线程 daemon/超时）。
  - 单元测试（Windows 纯逻辑可测部分：参数反转/VARIANT 映射/错误映射；真实 COM 探针 `OL_COM_SMOKE=1` 用本机注册 ProgID（如 `Scripting.Dictionary`）验证 get/put/call 并回收）。
- 测试：`ol-print` 假后端记录 `create/get/put/call` 序列；`ol-app::com` 至少编译与 gated 探针；`CLAUDE.md` 白名单更新；无其它 `unsafe` 新增。

- [x] **Step 1: 写失败测试**（端口类型/假后端调用记录/错误映射；真 COM 探针 gated）。
- [x] **Step 2: 实现端口与 STA 后端**。
- [x] **Step 3: 全量检查后提交**：`feat(com): add com dispatch port and windows sta backend`。

**审查门：** STA/消息泵/超时重建；DISPID 缓存；VARIANT/DISPPARAMS 正确性；资源释放/退出不阻塞；FFI 仅在 `com.rs`；`CLAUDE.md` 白名单；gated 记录；无 panic。

**风险：** `windows 0.62` 的 `IDispatch::Invoke` 签名与 `VARIANT`/`VARIANTARG` 布局、BYREF 处理（源码 `OleDispatch.java` 行为需逐项核对）；消息泵与 COM 调用阻塞交互；真实 COM 探针在无桌面/服务会话可能失败（gated）。

---

### Task 2: BarTender / CodeSoft Provider、多列数据写入与注册（`ol-print::engine::provider`）

**依赖：** Task 1。

**Files:**
- Create: `crates/ol-print/src/engine/provider/bartender.rs`、`codesoft.rs`
- Create: `crates/ol-print/src/engine/com/excel.rs`（`.xlsx` 用 `rust_xlsxwriter`、`.xls` 最小 BIFF8 写入器；读回由 `calamine` 测试）
- Modify: `crates/ol-print/Cargo.toml`（`rust_xlsxwriter` 运行依赖，原仅 workspace；`calamine` 仅 dev 或测试）、`crates/ol-print/src/engine/provider/mod.rs`、`PrintRuntime`（新增 `com: Arc<dyn ComBackend>`）、`crates/ol-app/Cargo.toml`（`rust_xlsxwriter`/`calamine` 若需）
- Modify: `crates/ol-app/src/print_services.rs`（`PrintRuntime.com = Arc::new(WindowsComBackend::new())`；`PrintDispatcher` 注册 BarTender/CodeSoft Providers；关闭 P-153 临时 2461）
- Test: 各模块内联测试；`crates/ol-print/tests/com_providers.rs`（假 `ComBackend` 完整调用序列/错误/超时/重试/多列）

**Interfaces:**
- BarTender Provider（`PrtToolType::Bartender`，ProgID `BarTender.Application`）：对齐源 `BartenderPrintProviderImpl`/`BartenderUtils`（03 §9）：
  - 校验路由/printDatas、模板来源（`tempPath` 存在复用，否则 `labelTempData` 写 `%TEMP%/bartender-template-*.btw`；临时文件不删）。
  - 调用序列（30s 总超时、PrintOut 重试 3 次 200ms）：`ActiveXComponent("BarTender.Application")`（持久单例 `btApp`、`Formats`→`Open(filePath,false,"")`→`PrintSetup`→`Printer=printer`）；无数据 `PrintOut(false,false)`；有数据且 `multicolumnPrint=false` 逐行逐键 `SetNamedSubStringValue(key,value)`（Double→String.valueOf；BigDecimal→stripTrailingZeros().toPlainString；单键失败 warn 跳过）→ 每行 `PrintOut(false,false)`；多列（`multicolumnPrint=true`）：`datasFileName` 以 `xls` 结尾→xls，否则 xlsx；文件 `datasPath/datasFileName` 存在则读第一个 sheet 清空所有行，否则新建 `Sheet1`；表头=首行 `printDatas.get(0).keySet()` 顺序；数据行按表头取值（Date→`yyyy-MM-dd HH:mm:ss`，其余 toString）；写失败→`PrintException(5000,"写入 bartender 多列打印数据源文件失败")`；`datasPath`/`datasFileName` 空→`PrintException(5000, ...)`（按源文案核对）；最后 `PrintOut(false,false)`；`finally btFormat.Close(0)`；`destroy` `btApp.Quit(false)`；错误文案 `连接 Bartender 失败，请检查 Jacob 与 Bartender 安装` / `BarTender 打印失败，请检查打印机连接` / `BarTender 打印失败` / `BarTender 打印超时`。
  - 持久 `btApp` 单例与退出钩子（`Drop`/shutdown 调 `Quit(false)`；测试可注入）。
- CodeSoft Provider（`PrtToolType::CodeSoft`，ProgID `Lppx2.Application`）：对齐源 `CodeSoftPrintProviderImpl`/`CodeSoftUtils`（03 §9）：模板 `tempPath` 复用或写 `codesoft-template-*.lbl`（结束时删除）；序列 `Documents`→`Open(absPath)`（retryOnNull 3×200ms，null→`Open file fail: ...`）→`ActiveDocument`（失败→`获取打印模板控件属性失败，请用codesoft软件调试后，重新上传模板重试`）→`Printer`→`SwitchTo(printerName)`；无数据 `PrintDocument(1)`（retryOnNull，null→`Print fail!`）；有数据：`Variables`→`FreeVariables`/`FormVariables`，每行每键 `Item(key).value(value)`（Date/Double/BigDecimal 规则）；每行 `PrintLabel(1,1,0,1,0,"")`（retryOnNull，null→`Print fail! 第i条数据`）；全部后 `FormFeed()`；`finally` 释放并 `CloseAll(1)`；错误映射（超时 `CodeSoft 打印超时`、中断 `CodeSoft 打印等待被中断`、模板不可读 `Read file fail: ...`、OLE→`打印工具类型[CodeSoft]执行失败: CodeSoft, 错误: {msg}`、其它 `CodeSoft 打印执行失败`）。
- `excel.rs`：
  - `pub fn write_multicolumn(path: &Path, headers: &[String], rows: &[Vec<ValueText>], existing_overwrite: bool) -> Result<(), String>`：xlsx 用 rust_xlsxwriter 写 `Sheet1`（存在则先 calamine 读第一 sheet 清空？语义：源用 POI 打开文件清空行后重写表头+数据——实现为读取旧文件（若有）并重建/覆写工作表；按源核对）；xls 用自实现最小 BIFF8（OLE2 复合文档 + Workbook 流：BOF/BOUNDSHEET/SST/LABELSST/NUMBER/LABELSST 或 RK/DATEMODE/EOF，足够被 calamine/Excel 打开）；日期/数字/字符串/布尔/null 映射；空行/空表行为。
  - `pub fn read_first_sheet_headers(...)`（calamine）用于保留/清空语义与测试。
  - 测试：用 `calamine` 读回 xlsx/xls 校验表头与行（含中文、数字、日期文本、空单元格）；损坏/只读路径错误；大行数（如 1000）可读。
- 测试：移植/对齐源 `BartenderUtilsTest`、`CodeSoftUtilsTest`、`BartenderPrintProviderImplTest`/`CodeSoftPrintProviderImplTest`（若存在）与 `print/service/bartender|codesoft` 测试；假 ComBackend 断言完整调用顺序/参数/重试次数/超时/清理（`.lbl` 删除、`.btw` 保留）；多列文件写出并回读；dispatcher 现在能路由类型 2/3（P-153 关闭）；无 COM 环境时测试不失败。

- [x] **Step 1: 写失败测试**（调用序列/错误/重试/多列/BIFF8 roundtrip）。
- [x] **Step 2: 实现 Providers、excel 写入器与注册**。
- [x] **Step 3: 全量检查后提交**：`feat(print): add bartender and codesoft providers with excel writers`。

**审查门：** 调用序列/重试/超时/错误文案逐字对齐；属性 put/get vs method 调用类型；多列文件存在/清空/表头/类型映射；BIFF8 可被 calamine 读回；临时文件生命周期；`PrintRuntime.com` 装配与注册；P-153 关闭；`PrintServices` 测试；无 panic/阻塞 UI。

**风险：** 真实 BarTender/CodeSoft 未安装，调用序列完全依赖源代码与假后端（人工清单交付）；`OleDispatch`/`CodeSoftUtils` 的 BYREF/属性设置细节需对照源；BIFF8 格式（OLE2/CFB 与 Excel 记录）复杂度高，需以 calamine 读回为准；`rust_xlsxwriter` 覆盖现有工作簿能力有限（按源“清空所有行”语义核对，可用 calamine 读旧数据后重建文件）。

---

### Task 3: WebView2 HTML→PDF / HTML 截图渲染器（`ol-app::webview2`）

**依赖：** 无（可并行）；被 `PrintServices`/`PrintRuntime` 消费。

**Files:**
- Create: `crates/ol-app/src/webview2.rs`（模块级 `#[allow(unsafe_code)]`，实现 `ol_print::engine::backend::HtmlRenderer`）
- Modify: `crates/ol-app/Cargo.toml`（`webview2-com = { workspace = true }`、`windows` 特性按需）、根 `Cargo.toml`（`webview2-com = "=0.39.1"`）、`crates/ol-app/src/main.rs`（`mod webview2;`）、`crates/ol-app/src/print_services.rs`（`html: Arc::new(WebView2HtmlRenderer::new())` 替换 `UnavailableHtmlRenderer`；`CLAUDE.md` 白名单）
- Test: `ol-app::webview2` 内联 gated 冒烟（`OL_WEBVIEW2_SMOKE=1`）；`ol-print` 既有假 HtmlRenderer 测试保持；`PrintRuntime` 装配测试。

**Interfaces:**
- `pub struct WebView2HtmlRenderer { ... }`（`Send + Sync`），实现 `ol_print::engine::backend::HtmlRenderer`：
  - `render_pdf(&self, html: &[u8]) -> Result<Vec<u8>, PrintError>`：空/仅空白（按源判定 `StringUtils.isBlank`？核对 `HtmlToPdfRenderer`：blank→`PrintSystemException("HTML 内容为空")`）→`PrintError::System("HTML 内容为空")`；UTF-8 lossy 解码；WebView2 隐藏窗口（`CreateCoreWebView2EnvironmentWithOptions` / `webview2-com`）→ `NavigateToString`（或 data URI）；等待 `NavigationCompleted`（超时，如 30s）；`PrintToPdf` 设置 A4（8.27×11.69 in）、`ShouldPrintBackgrounds=true`、`ShouldPrintHeaderAndFooter=false`、`ScaleFactor=1.0`、默认边距、输出 `%TEMP%` 临时文件；读取字节并清理临时文件（`user-data` 目录在 `%TEMP%` 独占并清理）；失败/超时→`PrintError::System("HTML 渲染 PDF 失败")`（日志 warn/error）。
  - `rasterize_html(&self, html: &[u8], width: u32, height: u32) -> Result<PrintPage, PrintError>`：空→`HTML 内容为空`；WebView2 控制器 `Bounds`/`RasterizationScale` 设置目标像素宽高；`CapturePreview(PNG)` 到 `%TEMP%`；解码 PNG → 白底合成（源 `HtmlGraphicsStrategy` 透明合成白底）→ `PrintPage`；失败→`HTML 渲染 PDF 失败` 或与源 `HtmlGraphicsStrategy` 错误文案核对（源解析异常上抛）。
  - STA/消息循环：专用线程初始化 COM + WebView2 环境、运行消息循环直到操作完成；每次调用新建/复用（超时关闭/重建）；`Drop` 清理临时目录/控制器；不阻塞 UI/tokio 线程（调用方在后台任务）；无 `unwrap/expect/panic`。
- 测试：
  - 纯逻辑：HTML 字节解码空/空白判定、PNG 合成白底、错误文案映射、路径/临时目录生成；`PrintServices` 装配为真实 `WebView2HtmlRenderer`（或注入工厂）。
  - gated 冒烟（`OL_WEBVIEW2_SMOKE=1`；WebView2 Runtime 159 本机已装）：简单 HTML `<h1>Hi</h1>` → `render_pdf` 返回 `%PDF` 且可被 `lopdf`/`printpdf` 解析；`rasterize_html` 返回尺寸匹配 `PrintPage` 且非全白；无运行时/无桌面会话时输出 SKIP 并记录原因。
  - `PrintDispatcher` HTML(true)（需 Queue + WebView2）路径：由假 HtmlRenderer 已有单测 + gated 真实 HTML 打印到假 bitmap 后端/真实 `PrintQueueService` 可选；至少 `PrintServices` 注入后 HTML source 不再报「HTML 渲染尚未接入」。
  - 关闭 P-130 占位 parity，新增 WebView2 vs Flying Saucer 差异（页面尺寸/字体/渲染差异）登记 P-212 起。

- [x] **Step 1: 写失败测试**（纯逻辑 + gated 冒烟骨架）。
- [x] **Step 2: 实现 WebView2 渲染器并注入**。
- [x] **Step 3: 全量检查后提交**：`feat(webview2): add html to pdf and raster renderer`。

**审查门：** WebView2 API/特性版本与 `windows 0.62` 兼容；COM/消息循环线程与超时/清理；PrintToPdf 参数逐项对齐源 `HtmlToPdfRenderer`；空/失败文案；截图白底与尺寸；临时目录与无进度残留；FFI 仅 `webview2.rs`/`CLAUDE.md` 更新；gated 记录；无 panic/阻塞。

**风险：** `webview2-com 0.39` 与 `windows 0.62` 类型兼容（若版本要求 `windows 0.61` 需调整/评估）；`CreateCoreWebView2EnvironmentWithOptions` 需要 `WebView2Loader` 链接/运行时；无桌面会话/隐藏窗口消息泵；`PrintToPdf` 异步完成回调与超时；测试环境可能无法启动 WebView2（gated skip）。

---

### Task 4: 设备发现核心（模型、注册表、UDP 编解码与组播、Gossip SWIM）（`ol-print::discovery`）

**依赖：** 无（`ol-core::config::DiscoveryConfig` 已存在）。

**Files:**
- Create: `crates/ol-print/src/discovery/{mod.rs, model.rs, registry.rs, udp.rs, gossip.rs}`（可按源拆分）
- Modify: `crates/ol-print/src/lib.rs`、`crates/ol-print/Cargo.toml`（`tokio` 扩展 features 如 `net`/`io-util`/`time`/`sync`/`rt` 按需——workspace tokio 已有；`network-interface`；`mdns-sd` 在 Task 5；`serde`/`serde_json`）
- Test: 各模块内联测试；`crates/ol-print/tests/discovery_golden.rs`（UDP/Gossip 报文 JSON Golden、registry、状态机）；本地回环/多播 gated 或短时测试

**Interfaces:**
- 模型（对齐源 `print/discovery/model/*`、`DiscoveryProperties`）：
  - `PeerInfo { client_id, client_name, ip, port: u16, printers: Vec<String>, last_seen: i64, metadata: BTreeMap<String,String> }`（serde camelCase；`lastSeen` epoch ms；`equals` 按 clientId；`isExpired(timeout)` = `now - last_seen > timeout` 语义对齐源）。
  - `DiscoveryEvent { kind: DiscoveryEventType (Online/Offline/Update), peer: PeerInfo }`（JSON 字段名/枚举名对齐源，供 WS 使用；核对源 `DiscoveryEvent` 序列化）。
  - `DiscoveryStatusResult`（源字段：enabled/providers/clientId/clientName/port/udp/mdns/gossip 等——核对 `DiscoveryStatusResult.java` 实现）。
  - `DiscoveryProperties` 由 `ol_core::config::DiscoveryConfig` 映射：`enabled=false`、`client_id` 空→UUID 去横线/格式按源、`client_name` 空→应用名+hostname、`port` 空→server.port、`peer_timeout=15000ms`、`evict_interval=5000ms`；udp: group `239.255.255.250`、port 54321、heartbeat 5s、ttl 1、interface 自动选非回环支持组播；mdns: type `_print-discovery._tcp.local.`、renew 10s；gossip: tcpPort 54322、udpPort 54323、seedNodes 逗号 host:port、protocolPeriod 1s、indirectProbes 3、suspectTimeout 5s。
- `PeerRegistry`：`register/update/remove/get/list/evict_expired(now_ms)`：首次发现→ONLINE，已存在→UPDATE（源 `peerDiscovered`），过期/移除→OFFLINE；`peer_timeout` 15s；线程安全（`Mutex`/`RwLock`），可注入时钟。
- `UdpMessageCodec`：`encode(&PeerInfo) -> Result<Vec<u8>, ...>`：首字节 `0x01` + `i32` 大端长度 + UTF-8 JSON；`decode(&[u8]) -> Option<PeerInfo>`：版本校验、长度与总长一致（≤4096）、JSON 解析、字段校验；Golden 测试向量（中文/emoji/空 printers/metadata/非法长度/超限/错误版本）。
- `UdpMulticastProvider`（tokio）：bind `0.0.0.0:multicast_port`（`SO_REUSEADDR` 按平台）、join group on interface（`network-interface` 选非回环支持组播接口；`network_interface` 配置指定时按其 IP）；发送心跳间隔向 group:port 发送自身 PeerInfo（lastSeen=now，TTL 1）；接收报文 decode 后过滤自身 clientId，交给回调（`PeerRegistry`/publisher）；broadcast/multicast loopback；错误日志不终止循环；`shutdown` 取消任务；配置自定义/源默认；测试：纯 codec Golden + 本机 loopback 多播 gated/短时（若无接口/组播失败跳过并记录）。
- `GossipProvider`（tokio）：对齐源 `GossipProvider`/`GossipState`/`GossipMessage`（03 §12）：
  - 消息 JSON `{type, senderId, targetId, incarnation, members: {clientId: MemberState}}`；TCP 类型 `JOIN, LEAVE, PING, ACK, PING_REQ, PING_REQ_ACK, PING_REQ_NACK`；UDP 广播 `ALIVE, SUSPECT, DEAD`；TCP 帧 `int32 大端长度 + JSON`（最大 4096? 按源），TCP server `tcpPort`；种子节点发送 `JOIN`；周期 `protocolPeriod`（1s）随机选成员 `PING`（携带增量成员表反熵），`ACK` 合并成员；超时→`indirectProbes`（3）次经其他成员 `PING_REQ` 间接探测（代理 `PING` target 并回 `PING_REQ_ACK`/`PING_REQ_NACK`）；全部失败标 `SUSPECT` + UDP 广播 `ALIVE/SUSPECT/DEAD` 到 `255.255.255.255:udpPort`（SO_BROADCAST）+ TCP 推随机子集；`suspectTimeout`（5s）后转 `DEAD` 广播；`ALIVE` 反驳（更高 incarnation）；`LEAVE` 优雅退出；incarnation 冲突解决（按源 `GossipState` 规则）；成员自述/加入/死亡注册表联动（ONLINE/UPDATE/OFFLINE）；`shutdown` 广播 LEAVE/停止任务。
  - 状态机核心可与传输分离（`GossipEngine` 纯逻辑：`on_message(msg, now)` 返回 actions/events，便于确定性测试）；本地 TCP/UDP 测试用 127.0.0.1/临时端口/短周期验证两节点互见与 SUSPECT/DEAD；UDP 广播 255.255.255.255 在测试环境可能不可用→记 SKIP。
  - 测试：移植/对齐源 `GossipMessageTest`、`GossipStateTest`、`GossipProviderTest`、`UdpMessageCodecTest`、`UdpMulticastProviderTest`、`PeerRegistryTest`（若可行用 Java 测试向量）；Golden JSON 字段名/枚举/大小写；状态转换表（JOIN/PING/ACK/PING_REQ/NACK/SUSPECT/ALIVE/DEAD/incarnation）。
- 与源差异登记 P-212 起（如 UDP 接口选择/广播地址/定时实现/消息大小上限等）。

- [x] **Step 1: 写失败测试**（模型/注册表/编解码 Golden/engine 状态机）。
- [x] **Step 2: 实现模型、注册表、UDP、Gossip**。
- [x] **Step 3: 全量检查后提交**：`feat(discovery): add peer registry udp multicast and gossip swim`。

**审查门：** 模型字段/JSON 名/枚举/时间单位；UDP 帧格式/版本/长度/4096/自身过滤/心跳/接口选择；Gossip 状态机转换/incarnation/间接探测/超时/广播与 TCP 帧、shutdown；锁/任务清理/端口绑定失败不崩溃；时钟可注入与确定性测试；无 panic；gated 记录。

**风险：** Gossip 源实现细节多（`GossipProvider.java`/`GossipState.java` 行数大），需逐分支核对并写状态机表；多播/广播在 CI/沙箱可能不可用；UDP 端口复用与多实例测试端口冲突；Gossip TCP 对端模拟复杂。

---

### Task 5: mDNS、DiscoveryService 编排、REST/WS 与打印机查询远程表（`ol-print`/`ol-server`/`ol-app`）

**依赖：** Task 4。

**Files:**
- Create: `crates/ol-print/src/discovery/mdns.rs`、`service.rs`
- Create: `crates/ol-server/src/discovery.rs`、`ws_discovery.rs`
- Modify: `crates/ol-server/src/{lib.rs,state.rs}`（合并 discovery 路由/WS，仅 `discovery.enabled=true` 注册或按源）、`crates/ol-server/Cargo.toml`（`ol-print` 依赖如未加）
- Modify: `crates/ol-app/src/{context.rs,print_services.rs? 或 discovery_services.rs,main.rs,shutdown.rs}`（装配 `DiscoveryService`、事件广播、传给 server 与页面；shutdown 停提供者）
- Modify: `crates/ol-app/src/pages/printer_query.rs`、`ui/pages/printer_query.slint`（远程表使用真实发现服务端口；无发现提示；刷新摘要 success/info 按源；`PeerInfo` 列 `客户端名称/IP 地址/端口/打印机列表`）
- Modify: `crates/ol-app/src/ports.rs`（`DiscoveryPeersPort` 替换/扩展为真实服务，保留 Disabled 测试注入）
- Test: `ol-print` mdns/service 测试（本机 mDNS gated/短时）；`ol-server/tests/discovery_api.rs`、`discovery_ws_flow.rs`；`ol-app` 页面/装配/停机测试。

**Interfaces:**
- `MdnsProvider`（`mdns-sd` 0.23）：注册 `_print-discovery._tcp.local.` 服务，实例名按源（`clientName/clientId` 核对 `MdnsProvider.java`），端口=port；TXT: `clientId`、`clientName`、`ip`、`printers`（逗号连接）、`lastSeen`（epoch ms）、metadata 平铺键值；监听 service added/resolved/removed→PeerRegistry/publisher；每 `renewIntervalSeconds` 更新 TXT `lastSeen` 续约；`shutdown` 注销/停止；错误仅日志；测试码/TXT 构造/解析纯逻辑 + 真实 mDNS gated。
- `DiscoveryServiceImpl`：实现 `DiscoveryService`（`start`, `shutdown`, `get_peers`, `get_self`, `heartbeat`, `status`, `subscribe` 事件）；按 `DiscoveryConfig.enabled` 与各 `udp.enabled/mdns.enabled/gossip.enabled` 启动提供者；`DiscoveryEventPublisher` 将事件送入 broadcast（容量按源/合理 128）并更新 registry；`evict_interval` 定时调用 `evict_expired` 发 OFFLINE；`last_seen` 更新时 ONLINE/UPDATE；`heartbeat` 手动触发自身心跳/返回?（核对源 `DiscoveryController.heartbeat` 行为与响应）；status 字段对齐源 `DiscoveryStatusResult`。
- `ol-server::discovery` REST（02 §C、03 §12）：`GET/POST /api/discovery/peers`（按源返回 peer 列表）、`/api/discovery/self`、`/api/discovery/heartbeat`、`/api/discovery/status`（源 `@RequestMapping` 接受任意 HTTP 方法——按规格/Java 核对）；仅 `discovery.enabled=true` 时注册路由（或默认返回错误，按源 `DiscoveryController` 条件注册/Bean 存在性；核对源 `DiscoveryController`）；`ApiResult` 包装；`PeerInfo.lastSeen` epoch ms。
- `ol-server::ws_discovery`：`/ws/discovery` 行为（连接不推送；入站 action 按源 `DiscoveryWebSocketHandler`：订阅/事件广播? 源实现可能仅广播事件；核对并测试；非 JSON/无 action 忽略；广播 `DiscoveryEvent` 的 `ApiResult` 结构/字段按源）。
- `ol-app` 装配：`AppContext` 增加发现服务字段/`OnceLock`（`ensure_services` 装配；`discovery.enabled=false` 时服务禁用且不监听端口/不启动任务）；`DiscoveryApiState` 传给 `ol-server` 合并路由（`start_with_print_and_discovery` 或统一 server state；保留既有 `start`/`start_with_print` 兼容）；事件广播；`shutdown` 停止发现服务（LEAVE/注销 mDNS）并有超时上限；与 print/ocr 服务共用 runtime。
- `PrinterQuery` 页：`DiscoveryPeersPort` 真实实现读取 `get_peers()`（未启用→None/Disabled）；刷新：本机排序 + 远程行（`client_name/ip/port/printers` 按源顺序与显示；`printers` 逗号/列表格式按源）；toast `已刷新:本机 N 台,远程 M 台`（发现启用且成功）/`已刷新:本机 N 台(远程发现未启用)`（未启用）；数组/空态；后台加载不阻塞 UI；远程表列名 `客户端名称/IP 地址/端口/打印机列表`；空占位 `发现模块未启用或无远程打印机`；P-162/远程占位关闭。
- 测试：`DiscoveryProperties` 默认/映射；`DiscoveryServiceImpl` 启停/事件/过期/status（用假 provider/注入时钟）；REST/WS 契约（axum/loopback、tower、tokio-tungstenite）字段/方法/动作/广播/未启用行为；`PrinterQuery` 刷新摘要/行映射/端口契约；`ol-app` 装配/停机测试；mDNS/UDP/Gossip 真实网络 gated 记录。

- [x] **Step 1: 写失败测试**（mdns 码、service 状态、REST/WS 契约、页面端口）。
- [x] **Step 2: 实现 mDNS/服务/接口/装配/页面**。
- [x] **Step 3: 全量检查后提交**：`feat(discovery): add mdns service discovery APIs and printer query wiring`。

**审查门：** mDNS 注册名/TXT/续约/注销；服务启停/事件/过期/时间单位/广播；REST 方法/路径/字段/未启用注册；WS 行为；与 OCR/print 路由合并与端口复用；装配字段/停机顺序/无残留任务/端口；`PrinterQuery` 文案/映射/异步/刷新摘要；discovery 禁用时零网络监听；parity/关闭记录；无 panic/阻塞 UI。

**风险：** `mdns-sd 0.23` API/Windows 防火墙/组播可用性；源 `DiscoveryController` 注册条件与 WS 协议细节需逐行核对；`ol-server` 当前 `start_with_print` 合并方式需扩展并保持既有测试；`DiscoveryServiceImpl` 停机释放端口/任务。

---

### Task 6: 规则工作台核心模型（`ol-ocr::rulegen` 模型/段/折叠/档位/确认收集）

**依赖：** 无（`ol-core::qrtext` 已有）。

**Files:**
- Create: `crates/ol-ocr/src/rulegen/{mod.rs, model.rs, segment.rs, confirm.rs, tier.rs}`
- Modify: `crates/ol-ocr/src/lib.rs`
- Test: 模块内联测试；`crates/ol-ocr/tests/rulegen_model.rs`（可选内联即可）

**Interfaces:**（逐字段对齐源 `util/regex/{WorkbenchModel,ValueTier,ConfirmCollector,FoldedRange,SegmentComposeSupport}.java` 与 `RuleGenWorkbenchDialog` 交互状态）
- `ValueTier`：码段字符档位枚举（按源枚举名/判定：数字/字母/混合等；`from_content`/显示）。
- `TextLine`/`LineTrack`：OCR 文本行（行索引、文本、行框/字符偏移坐标模型，供 UI 命中）；`QrTrack`：二维码内容列表（支持手动输入/编辑/删除多码，来源 OCR 净化值/手工）。
- 段模型：
  - 文本段（选区范围+字段绑定 target_field+值档位+提取引用/escape引用+替换规则+忽略通配标记/锁定标志等，按源 `WorkbenchModel` 内部类/记录字段）；码段（动态区间、忽略区间、折叠区间 `FoldedRange` 嵌套/部分重叠规则、字段绑定、档位、命名组等）。
  - 字段序号与组名全局重排（新增/删除/改名字段后重排所有段绑定引用；按源 `WorkbenchModel` 方法）。
  - 手改锁优先、自动回落规则（主规则手改输入/`restore`、`reproduceSegment`/`reproduceDynamicRange`/`IgnoredRangeReverter` 回显互斥——模型层状态与锁优先级，合成调用 Task 7）。
  - 同段复制（复制选区/段）、清除标记、忽略未标、双击取消（模型操作函数）；变更事件/快照（供 UI 刷新）。
- `ConfirmCollector` / `ConfirmPlan`：输入当前模型 + 既有模板基准（规则列表+双主规则+字段表）：汇总新增规则列表、字段级覆盖、双主规则回填/清除意图、冲突/覆盖统计；`apply` 语义计划（只产出计划，不改持久化）；字段级覆盖规则（`ocrExpression/qrcodeExpression/escapeExpression` 非空覆盖；新字段新增；未生成保留；备注保留；重算引用校验 warnings 由 Task 7/8 提供或模型提供）。
- 测试：移植/对齐源 `util/regex` 测试（如有 `WorkbenchModelTest`/`ConfirmCollectorTest`/`ValueTierTest`/`FoldedRangeTest`/`SegmentComposeSupportTest`，先搜源测试清单）；模型操作/重排/锁/确认计划统计/字段合并覆盖/双主规则意图；`FoldedRange` 嵌套/重叠规则；边界（空行/空码/全选/跨行/嵌套选区）；无 panic。

- [x] **Step 1: 写失败测试**（模型/段/档位/确认收集）。
- [x] **Step 2: 实现 `rulegen` 模型层**。
- [x] **Step 3: 全量检查后提交**：`feat(rulegen): add workbench model segments and confirm collector`。

**审查门：** 源字段/默认值/枚举/重排规则；选区/段/折叠/锁定优先级；ConfirmPlan 合并/覆盖/双主规则意图；确认不改既有模板/不落库；边界与无 panic；文档/差异 parity（P-212 起）。

**风险：** 源 `WorkbenchModel.java` 体积与内部状态多（需逐方法核对公开行为）；UI 需要的行框/字符偏移坐标系需与 Task 8 画布一致（mm/px? 行框坐标由 OCR 结果/图片尺寸决定）。

---

### Task 7: 规则合成与回显算法（`ol-ocr::rulegen` compose/reproduce + Golden）

**依赖：** Task 6。

**Files:**
- Create: `crates/ol-ocr/src/rulegen/{regex_compose.rs, qr_compose.rs, revert.rs}`
- Modify: `crates/ol-ocr/src/rulegen/mod.rs`
- Create: `tools/java-golden/RuleGenGoldenGen.java`（或复用生成器脚本 `scripts/gen-p5-goldens.ps1`）+ `crates/ol-ocr/tests/fixtures/rulegen/{cases,golden,MANIFEST.sha256,README.md}`（若 Java Golden 可行；否则 Rust 自建向量 + 对照 Java 测试断言并记录）
- Test: `crates/ol-ocr/tests/rulegen_golden.rs`（或内联）

**Interfaces:**
- `RegexComposer`（对齐源 `RegexComposer.java`）：行轨正则合成——字面文本转义（正则元字符/控制字符 `\x{XX}`/换行等按源）、动态捕获组（命名组 `(?<name>...)`/匿名 `(...)` 按字段）、行内/跨行连续选区、忽略通配区间、同段/多段拼接、特殊转义（`\`/`$`/引号）、手改锁时回显（`reproduceSegment`）；`countHits`/回测接口（供测试）。
- `QrTemplateComposer`（对齐源）：`composeTemplateRanges(qr_content, ranges, folded_ranges)`：未划选字符逐字符字面转义；动态标注区间折叠非捕获惰性 `(?:.*?)`；嵌套段命名组/前瞻 `(?=(?<name>...))`（PCRE2 兼容层，`ol-core::javacompat::regex`）；部分重叠跳过；控制字符 `\x{XX}` 转义；`countQrHits` 命中 >1 歧义警示；`sanitizeQrContent` 复用 `ol-core::qrtext`；`reproduceDynamicRange` 回显。
- `IgnoredRangeReverter`：回显反解（正则白名单通配→匹配动态区间）；与 `RegexComposer`/`QrTemplateComposer` 往返一致；`SegmentComposeSupport`/`FoldedRange` 辅助与 `ValueTier` 联合规则。
- 测试：
  - 搜索源测试 `src/test/java/.../util/regex/*Test.java`、`RuleGen*Test`，移植断言；对全部组合（字面/转义/嵌套/忽略/重叠/部分重叠/控制字符/空/中文/emoji）写表驱动测试；
  - 若能以源 Java 生成 Golden（源 `target/classes` + shaded jar，只写 `%TEMP%`），生成 compose/reproduce 往返 JSON fixtures 并 `-Verify`；否则自建 Golden + 引用源测试断言并登记 parity（不得伪造 Java Golden）；
  - 反向回显与再合成一致性（往返固定点/源语义）；`countQrHits` 歧义/多命中；引用校验（双主规则生成后字段引用 `$n`/`$name` 校验 warning 格式对齐源 `RuleExpressionValidator`? 按需要） 。

- [x] **Step 1: 写失败测试**（算法向量/Golden）。
- [x] **Step 2: 实现合成/回显算法**。
- [x] **Step 3: 全量检查后提交**：`feat(rulegen): add regex and qr template compose algorithms`。

**审查门：** 逐字符转义/折叠/嵌套/重叠/忽略/控制字符与源 Java 对照；PCRE2 嵌套命名组语义；回显互斥与往返；`countQrHits`; 特殊输入（空、纯符号、全选、嵌套、跨行、emoji）；无 panic；Golden/测试证据真实。

**风险：** 源算法细节复杂（`QrTemplateComposer`/`RegexComposer` 行数大）；Java Golden 生成需要定位测试入口/反射或类可见性；PCRE2 与 Java 正则回溯/命名组差异；回显反解白名单启发式需精确移植。

---

### Task 8: 从图生成工作台 UI 与入口接线（`ol-app` + Slint）

**依赖：** Task 6/7（算法），`ol-app::pages::label_tpl`（入口，P1）、`ol-app::image_preview`、OCR 管线调用/净化策略、`ol-ocr` 识别结果。

**Files:**
- Create: `crates/ol-app/src/rulegen_services.rs` 或 `pages/rulegen.rs`（工作台控制器/视图模型/OCR 调用缓存/回填）
- Create: `ui/dialogs/rulegen_workbench_dialog.slint`、`ui/dialogs/rulegen_test_dialog.slint`、`ui/dialogs/rulegen_escape_template_dialog.slint`、`ui/dialogs/rulegen_confirm_dialog.slint`、`ui/dialogs/rulegen_qr_content_dialog.slint`（可沿用现有 `rulegen_placeholder_dialog.slint` 替换/删除）
- Modify: `crates/ol-app/src/pages/label_tpl.rs`、`ui/pages/label_tpl.slint`、`crates/ol-app/src/{shell.rs,app.rs,context.rs,main.rs}`、`ui/app.slint`、`ui/pages/shell.slint`（打开/关闭/焦点/快捷键门控）
- Test: 控制器/视图模型纯逻辑测试（打开入参/缓存键/OCR 状态/选择/段/确认回填/取消确认/viewOnly/按钮启用/二级弹窗）；Slint 编译；启动冒烟；可选 gated GUI 冒烟（若环境可登录）

**Interfaces:**（对齐 07 规格 + 源 `RuleGenWorkbenchDialog.java` 及其二级对话框）
- 打开入参：模板编码（详情页编码框为准，空回退实体）、图片路径（暂存文件优先）、存量基准（详情页内存规则列表+双主规则，空集/空串有效）、净化策略下拉当前值（即时写回 workingTemplate 内存）、`viewOnly = (详情页模式==VIEW)`；打开即后台 OCR（复用 OCR 引擎管线/净化策略，不写库/不生成 OCR 日志？核对源调用），识别期间加载态；失败展示错误可重试；静态缓存（键=路径+文件大小+mtime+策略），同输入复用。
- 全幅 90% 弹窗「从图生成 · 规则配置」：左画布（图片/文本行/二维码标记高亮叠层，坐标/命中由 Rust 模型提供，Slint 绘制并回传像素坐标；参考图按钮→ImagePreviewDialog 叠层）；右 Tab（文本轨/码轨）：文本选区/锚点标注/同段复制/清除/忽略未标/字段绑定增删/档位/提取引用/替换规则/主规则手改+恢复/忽略通配；码轨手动增改删二维码（QrContentInputDialog）/动态区间/忽略/折叠嵌套（FoldedRange）/双击取消/同段复制/档位；色块叠加/选中/双击取消；SegmentSelectText 语义（不可编辑仅选择/高亮）。
- 底部：`测试`、`恢复`、`添加`、`取消`、`确认`；`viewOnly` 仅 `测试`+`关闭`，其余禁用；未保存改动关闭/Esc/取消确认放弃；无改动直接关闭。
- 二级弹窗：`RuleGenTestDialog`（当前合成规则对 OCR 文本/二维码回测，显示命中/提取结果）、`EscapeTemplateDialog`（替换规则模板/插入 `@date:` 指令）、`ConfirmResultDialog`（确认计划汇总：新增/覆盖/冲突条数，确认后回填）、`QrContentInputDialog`。
- 回填（applyPlan）：字段级覆盖规则、新字段新增、未生成保留、备注保留、双主规则回填/清除、引用校验 warnings、dirty=true、toast `已生成/覆盖 N 条规则并回填主规则,尚未保存,请点击「保存」生效`、滚动并闪烁首个变更行；不落库；净化策略变化即时写回 workingTemplate 内存。
- 关闭清理：控制器/缓存（静态缓存按源保留或会话清理? 核对源）、焦点归还详情页、快捷键/全局门控放行。
- 文案/按钮启用条件逐函数对齐源 `RuleGenWorkbenchDialog.java` 与二级对话框；与源差异登记 parity P-212 起（Task 6/7 已登记的不重复）。
- 测试：视图模型/控制器纯逻辑（打开/缓存/OCR 完成/失败/重试、文本/码选区与段操作、折叠/忽略、合成/回显调用、测试弹窗回测、确认计划/回填差异、toast/不落库/dirty、viewOnly、未保存关闭确认）；Slint 编译；启动冒烟；GUI 登录后交互如不可行则记录并列入人工清单。

- [x] **Step 1: 写失败测试**（控制器/状态机/回填）。
- [x] **Step 2: 实现工作台控制器 + Slint 工作台与二级弹窗 + 入口接线**。
- [x] **Step 3: 全量检查后提交**：`feat(rulegen): add workbench dialog and label template wiring`。

**审查门：** 打开入参/缓存键/OCR 复用/净化策略即时写回；交互状态/段/折叠/忽略/复制/双击取消；合成与回显接 Task 7；测试弹窗/逃逸模板/二维码输入/确认汇总；回填覆盖/双主规则/备注/引用校验/toast/dirty/不落库/闪烁；viewOnly；关闭确认/焦点归还/快捷键；文案逐字/启用条件；Slint 主题/无障碍/坐标；无 UI 阻塞；P-17 关闭；差异登记。

**风险：** 源 `RuleGenWorkbenchDialog` 体量大、交互细节多（逐函数核对）；图片/行坐标与 OCR 结果映射；Slint 大面积自定义文本框高亮/选择实现；OCR 调用注入/缓存生命周期；GUI 复杂无自动化需人工清单。

---

### Task 9: P5 验收、parity/规格/build-notes 与人工验证清单

**依赖：** Task 1–8。

**Files:**
- Create: `crates/ol-print/tests/p5_acceptance.rs`（COM 假后端序列→Provider→队列/任务；BIFF8/xlsx roundtrip；发现编解码/注册表/状态机；若需 `ol-app` 验收放模块内联）
- Create: `crates/ol-ocr/tests/rulegen_acceptance.rs`（compose/reproduce/确认计划端到端纯逻辑）
- Modify: `docs/parity/README.md`（P-212 起新增/关闭项：P-17/P-120/P-130/P-153/P-162 等状态；编号连续/头部范围）
- Modify: `docs/specs/03-print-domain.md`（§8/§9/§12 实测修订）、`docs/specs/02-ui-data-contracts.md`（§B/§C）、`docs/specs/07-rulegen-workbench.md`（实测/差异）、`docs/build-notes.md`（P5 验证节：命令、计数、gated 跳过原因、WebView2/COM/mDNS 环境事实）、`docs/p5-manual-verification-checklist.md`（真实 BarTender/CodeSoft/实体打印机/局域网发现/工作台人工走查步骤与预期）
- Modify: `docs/superpowers/plans/2026-12-27-p5-extensions-plan.md`（状态/勾选）
- Test: `cargo test --workspace`、gated 冒烟（`OL_WEBVIEW2_SMOKE=1` 若环境可用；`OL_COM_SMOKE=1` 若可用；`OL_DISCOVERY_NET_SMOKE=1` 记录）、`cargo build --workspace`、源项目只读复核

**Interfaces:**
- 验收内容：
  - COM：BarTender/CodeSoft 假后端完整序列、错误分类/重试/超时、多列写出（xlsx/xls 用 calamine 读回表头/行/类型）、临时文件策略、dispatcher 路由 2/3；真实 COM 探针结果/跳过原因。
  - WebView2：`PrintServices` 已注入真实渲染器；gated HTML→PDF 可解析/截图尺寸/白底；无运行时跳过记录。
  - 发现：UDP/Gossip 编解码 Golden、PeerRegistry、GossipEngine 状态机、DiscoveryService 启停/过期/事件、REST/WS 契约、`/api/discovery/*` 启用/未启用行为、PrinterQuery 远程表/摘要；真实 mDNS/多播 gated 结果。
  - 工作台：规则工作台算法 Golden/往返、控制器回填/dirty/不落库/viewOnly/确认文案；Slint 编译/启动冒烟；入口从占位切换；人工清单。
  - 全量命令：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`、`cargo build --workspace`；记录计数/耗时/ignored 组成；源 `git status --porcelain` 前后一致；`%TEMP%` 清理。
  - 文档：parity 无漏记、编号连续、P-17/P-120/P-130/P-153/P-162 等关闭/状态准确；规格与实现一致；build-notes P5 节；人工验证清单；计划勾选 1–9。
- 人工验证清单至少：BarTender（ProgID/模板、单行/多列 xlsx/xls、错误提示）、CodeSoft（Open/Printer/变量/FormFeed/CloseAll）、WebView2（HTML→PDF A4 背景/无页眉页脚、截图）、发现（两台机器 UDP/mDNS/Gossip、禁用时无监听、打印机查询远程表）、从图生成工作台（打开/OCR/标注/折叠/合成/回测/确认回填/保存/VIEW 只读）。

- [x] **Step 1: 编写验收测试并跑通**。
- [x] **Step 2: 全量验证/门控运行并记录**。
- [x] **Step 3: 更新 parity/规格/build-notes/人工清单并提交**：`test(p5): add p5 acceptance coverage` / `docs(p5): record p5 parity verification and manual checklist`。

**审查门：** 全阶段终审；无 Must-Fix；验收真实/非空洞；parity 编号/状态/描述准确（含 P-17/P-120/P-130/P-153/P-162 关闭）；规格/实测同步；build-notes 计数/跳过原因与报告一致；人工清单完整；源只读；无 `unwrap/expect/panic`；无 `Co-Authored-By`。

**风险：** 真实 COM/WebView2/局域网测试环境不可用（均 gated 并记录）；`webview2-com`/`mdns-sd` 依赖编译；测试时长/端口冲突；大范围 parity 文档校对。

---

## 任务依赖与执行顺序

```
Task 1 (COM port/STA) → Task 2 (BarTender/CodeSoft + excel writers + register)
Task 3 (WebView2 HtmlRenderer) — 独立
Task 4 (discovery core: registry/UDP/Gossip) → Task 5 (mdns/service/REST/WS/app/page)
Task 6 (rulegen model) → Task 7 (rulegen compose/reproduce) → Task 8 (rulegen UI/entry)
Task 9 (P5 acceptance/parity/docs/manual checklist) ← Task 1–8
```

- 按 1→2→3→4→5→6→7→8→9 串行执行（SDD 不并行实现者；独立任务可先做风险验证）。
- 每任务结束全量 `fmt/clippy/test workspace`；任务内先跑目标测试快速迭代。阻塞即停并处理。

## SDD 工作区约定（`.superpowers/sdd/`）

- 本次计划工作区：`.superpowers/sdd/2026-12-27-p5-extensions-plan/`（`.superpowers/sdd/.gitignore` 为 `*`，不入库）。
- 进度账本 `progress.md`、`task-XX-brief.md`、`task-XX-report.md`、`review-*.diff`；提交只含仓库代码/文档/fixtures。

## 预检裁决（控制者）

1. **FFI 白名单扩展**：P5 需要 COM 晚绑定与 WebView2 FFI；新增 `ol-app::com` 与 `ol-app::webview2` 两个模块级 `#[allow(unsafe_code)]` 白名单（每个 `unsafe` 带 SAFETY 注释），同步更新项目 `CLAUDE.md` §5 白名单说明；其余代码保持 `unsafe_code = "deny"`。
2. **COM 分层**：`ComBackend` 端口/调用序列/数据准备/错误文案在 `ol-print`（可假后端测试），`ol-app::com` 仅 Windows STA/IDispatch/消息泵/VARIANT；`PrintRuntime` 新增 `com: Arc<dyn ComBackend>`，`PrintServices` 注入并在 dispatcher 注册 Bartender/CodeSoft（关闭 P-153）。
3. **多列 Excel 写入**：`.xlsx` 用 `rust_xlsxwriter`；`.xls` 自实现最小 BIFF8（OLE2 + Workbook 记录），以 `calamine` 读回验证；若无法用 rust_xlsxwriter 清空既有 sheet 行，采用 calamine 读取旧数据后重建/重写文件（语义对齐源，登记实现差异）。
4. **WebView2**：`ol-app::webview2` 实现 `HtmlRenderer`（`PrintToPdf` + `CapturePreview` 截图），`PrintServices` 注入；真实运行时用 `OL_WEBVIEW2_SMOKE=1` gated；失败/不可用按源文案并登记 WebView2 vs Flying Saucer 差异。
5. **发现模块边界**：模型/注册表/三协议/服务在 `ol-print::discovery`（tokio）；REST/WS 在 `ol-server`（新增 `ol-print` 依赖或端口适配，优先窄端口状态 `DiscoveryApiState` 保持可测）；装配/停机/页面在 `ol-app`；配置沿用 `ol-core::config`；`discovery.enabled=false` 不启动任何 socket/task、不注册路由。
6. **Rulegen**：算法在 `ol-ocr::rulegen`、UI/回填在 `ol-app`；Java Golden 优先但若源测试入口不易调用，则用移植源测试断言 + Rust 自建 Golden，并如实记录（不伪造 Java Golden）。
7. **P5 parity 从 P-212 起续写**；每任务可即时登记，Task 9 统一核对连续性与状态（关闭 P-17/P-120/P-130/P-153/P-162 等）。

## Self-Review（计划自查）

- **规格覆盖**：03 §8（HTML）、§9（COM/BarTender/CodeSoft）、§12（发现三协议/配置/模型/REST/WS/页面）→ Task 1–5；07 规格（模块/打开/交互/确认回填/算法/测试）→ Task 6–8；02 §C discovery 接口/WS + §B 页面/入口 → Task 5/8/9；设计 §6.4/§6.5 → 各任务。
- **类型一致性**：`ComBackend`/`ComValue`/`ComObject`（T1）→ T2；`HtmlRenderer` 已存在（P3c）← T3；`PeerInfo/DiscoveryEvent/DiscoveryService`（T4）→ T5/服务器/页面；`WorkbenchModel/ConfirmPlan` 等（T6）→ T7/T8；`RuleGen` 控制器（T8）→ T9。
- **命令可执行性**：全量测试离线/gated；COM/WebView2/发现真实网络用例 env-gated；`mdns-sd`/`webview2-com` 首次构建验证。
- **关键事实已核实**：`DiscoveryConfig` 已在 `ol-core::config` 定义并含 udp/mdns/gossip 字段与默认；`windows 0.62.2`、`webview2-com 0.39.1` 已在 cargo 缓存；`calamine`/`rust_xlsxwriter` workspace 已有；`label_tpl.rs` 有从图生成占位常量/入口（P-17）；`PrinterQuery`/`DiscoveryPeersPort` 在 P3c 预留；`ol-print::engine::backend::HtmlRenderer` 与 `UnavailableHtmlRenderer` 已在 P3c；`ol-core::qrtext` 已有。
- **风险/待确认**：`webview2-com 0.39` 与 `windows 0.62` 特性/类型兼容（Task 3 首建验证，必要时调整 windows 版本特性或绑定层）；`mdns-sd` 网络 mDNS 可用性（gated）；Gossip/发现源细节工作量大（逐源测试/状态机）；BIFF8 写入器复杂度（calamine 读回验收）；规则工作台源实现体量大（Task 6/7/8 分拆）。
