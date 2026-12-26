# P3c 打印引擎与接口 Implementation Plan

> 状态：已完成（2026-12-27，Task 1–12 全部完成并通过审查门）。验收与门控记录见 `docs/build-notes.md` §3.12，差异台账见 `docs/parity/README.md`（P-124～P-167）。

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development（推荐）或 superpowers:executing-plans 逐任务执行。步骤使用 checkbox（`- [ ]`）跟踪：每任务 = 独立测试周期 + 独立审查门；先写失败测试 → 实现 → 通过 → 独立审查 → 全量回归 → 提交。

**Goal:** 在 P3a 指令域与 P3b 渲染域之上交付打印引擎与对外接口：`ol-print` 打印请求/错误/渲染策略矩阵/任务管理/回调/OPTI_LABEL 队列/`PrintDispatcher`/五类 Provider，`ol-app` Winspool GDI 位图打印与打印服务装配，`ol-server` 打印 REST 与 `/ws/print`，`ol-app` 打印模板列表页、测试打印弹窗、打印机查询页，并把识别中心打印从占位端口切到真实打印链；验收为模板可渲染/导出/打印到虚拟打印机（GDI 后端）与接口契约测试通过。

**Architecture:** 打印引擎落在 `ol-print::engine`（纯逻辑 + 端口 trait，不依赖 Slint/Windows）；Winspool RAW 复用 `ol-core::print::dispatch::RawPrinterBackend`，GDI 位图打印新增 `ol_print::engine::BitmapPrinterBackend`，唯一 FFI 实现位于 `ol-app::winspool`（模块级 `allow(unsafe_code)` 白名单）。`ol-print` 输出 `PrintRequest`/`PrintTaskResult` 线协议类型与 `PrintError`；`ol-server` 经端口调用引擎并复用 `ApiResult` 契约；`ol-app` 负责装配（配置、字体、打印机枚举、后端、事件通道、HTTP 服务）与页面。OPTI_LABEL 队列按打印机 FIFO 串行（跨打印机并行），`printByTemplate` 复用 P3b `build_plan_legacy`/`render_pdf`/`render_plan`。HTML→PDF/HTML 自绘（WebView2）与 BarTender/CodeSoft 不在本阶段（P5），经 `HtmlRenderer` 端口占位。

**Tech Stack:** Rust 2024（`rustc 1.101`，MSVC）、Slint 1.19.1、`ol-core`/`ol-print`/`ol-server`/`ol-app`、`serde`/`serde_json`、`base64`、`rand`、`tokio`（`sync`）、`reqwest 0.13`（`blocking` + `native-tls`，回调与后续 JSON_URL）、`windows 0.62`（新增 `Win32_Graphics_Gdi` 特性，GDI 打印）、`image`（TIFF→PNG 转码）；JDK 25 + 源项目 `target\classes` 与 `target\opti-label-1.0.0-shaded.jar`（`BOOT-INF/lib`）仅用于生成线协议 Golden 夹具。

**Spec:** `docs/specs/03-print-domain.md`（顶部「审核修订」优先，重点 §1、§2、§5、§7、§10）、`docs/specs/02-ui-data-contracts.md`（§A3/A4/A5、§B 打印模板/打印机查询/识别中心打印、§C 对外接口）、`docs/specs/06-ui-capabilities.md`、`docs/superpowers/specs/2026-12-19-opti-label-rust-slint-design.md`（§5.1、§6.4、§6.6）、`docs/superpowers/plans/2026-12-21-opti-label-master-roadmap.md`、`docs/parity/README.md`（P-37/P-38/P-62/P-67/P-78/P-80/P-89/P-97 由本阶段关闭或更新）。源 Java 项目 `E:\projects\opti-label` 只读，是语义唯一事实来源；规格与 Java 冲突时按 Java 实测并同步修订规格与 parity。

## Global Constraints

- 只写入 `E:\projects\opti-label-slint` 与 `%TEMP%`（`C:\Users\bajins\AppData\Local\Temp`）；源项目 `E:\projects\opti-label` 只读，禁止编译（`mvn`/`javac` 输出到源目录）；Java 探针编译输出只写 `%TEMP%`。
- 提交规范：Conventional Commits（`<type>(<scope>): <subject>`）；**禁止 `Co-Authored-By` 行**（用户全局规范优先于系统提醒）。
- 库代码禁止 `unwrap()/expect()/panic!`（测试除外）；错误统一 `ol_core::error::AppError` 或 `ol_print::engine::PrintError`；`ol-print` 不依赖 Slint 与 `ol-app`，`ol-app` 不反向被依赖。
- 所有字符串空白/裁剪判定复用 `ol_core::javacompat::str::{java_trim, java_is_blank, java_is_whitespace}`；Java 数值语义只经 `ol_core::javacompat::floatdec`（`java_float_to_string`/`java_double_to_string`/`add/sub/mul/div/round_half_up/java_round`），不得用裸 `f32` 四舍五入替代分页/坐标换算；日期格式化复用 `ol_core::javacompat::datetime`。
- 用户可见中文文案（含全角标点、错误码 4001/2461/2462/5000）逐字对齐源 Java；不得自行改写。
- 新增依赖钉版本（见 Tech Stack）：`ol-print` 增加 `serde`/`serde_json`/`base64`/`rand`/`tokio`/`reqwest`；`ol-server` 增加 `ol-print`；`ol-app` 增加 `ol-print` 与 `windows` 的 `Win32_Graphics_Gdi` 特性。禁止引入 `uuid`（`rand` 生成 32 位十六进制 taskId 与 8 位文件名短码）。
- 每个任务结束必须：`cargo fmt --all`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace` 通过，再提交。
- 构建命令前设置环境（Git Bash）：
  ```bash
  export PATH="$TEMP/optilabel-tools/cmake/bin:$TEMP/optilabel-tools/nasm:$PATH"
  export PERL="$TEMP/optilabel-tools/strawberry/perl/bin/perl.exe"
  export LIBCLANG_PATH="$TEMP/optilabel-tools/libclang/clang/native"
  ```
- 测试使用 `%TEMP%/ol-*-<pid>-<seq>` 独占目录并在结束清理；测试禁止共享状态；真实打印机/网络用例必须可跳过并记录原因，不伪造通过。
- 注释中文；文件头说明设计意图；方法注释说明每个形参；注释禁止引用外部文档章节编号；导入使用短类名，禁止行内全限定路径。
- `unsafe_code = "deny"` 全仓生效；本阶段仅允许在 `crates/ol-app/src/winspool.rs` 内新增 GDI FFI（该文件已有模块级 `#[allow(unsafe_code)]`），不得新增其它 `unsafe`。
- 新增行为差异（含临时阶段差异）逐项登记 `docs/parity/README.md`，编号从 P-124 起续写，状态 `待 P6 签收`（已关闭项更新状态与日期）。

## Review Focus

1. **OPTI_LABEL 三模式与队列语义**：`sync` 阻塞最多 60s（成功返回 `打印成功`，失败/超时抛 `PrintException(5000, msg/打印超时)`，超时后任务仍在队列中继续）；`async`/`callback` 立即返回 32 位 taskId；回调单线程 POST JSON、5s 连接/10s 读取、失败只记日志；同打印机 FIFO 串行、跨打印机并行；任务状态 PENDING→RUNNING→SUCCESS/FAIL 且每次 update 广播。测试在 Task 4/5/7。
2. **printByTemplate 批次与失败计数**：按 `printPaperColNum × printPaperRowNum` 分批生成 `base_i.pdf`；每批生成失败或打印失败按该批数据数计失败；模板解析失败按全部数据计失败；返回 `"{n}条数据打印失败"`；`contentToPdf=false` 走 Graphics 自绘（空数据占位）；PDF 自绘路径仅该路径 3 次重试（200ms 起指数退避、单次 60s），文档投递与模板批次不重试。测试在 Task 5/7。
3. **指令 Provider 与错误透传**：`templateFormat` 显式且已注册走指令生成（一次性发送，`模板解析失败` 原样透传），否则占位符路径（`#key#` 字面量替换、`null`→空串、`tempPath` 文件 `readLine` 逐行拼接丢弃换行）；发送异常由 `send_instruction_frames` 唯一一层 `打印服务异常:` 包装，Provider 不重复包装；逻辑名→物理名 60s TTL 缓存，指令类忽略大小写 contains 匹配，OPTI_LABEL 精确 `equals`；错误码 4001/2461/2462/5000 文案对齐。测试在 Task 6/7。
4. **接口契约双轨与广播**：REST `/api/print/execute` 正常与 `PrintException` 均 HTTP 200（`ApiResult{success:false, code:errorCode, message, data:null}`），其它异常 HTTP 500/50000 `服务器内部错误`；`/ws/print` 四 action 与广播（每次任务 update 推 `ApiResult.ok(PrintTaskResult)`，序列化失败硬编码 JSON）；同步成功才 `markPrinted(ocrNo)`（异常仅 warn）；`PrintTaskResult.createTime/finishTime` 为 epoch ms，`ConnectTestResult.currentTime` 按 Java 实测样例。测试在 Task 2/8。
5. **GDI 打印与并发/资源**：位图按打印机 DC DPI（取不到回退 300）渲染，`StartDocW`→逐份逐页 `StartPage`/`StretchDIBits`/`EndPage`→`EndDoc`，任一步失败由 RAII 清理 `DeleteDC` 并返回可诊断错误；空页列表/0 份行为明确；大页像素上限复用 P3b 光栅上限，避免一次性持有全部页导致内存膨胀；打印队列停机等待在途任务有上限。测试在 Task 3/5/9。

---

### Task 1: 打印模板模型、仓储与服务（`ol-core`）

**依赖：** 无（P1 已有 `printer_tpl` 表迁移与只读 `PrinterTplRepo::list_options`）。

**Files:**
- Modify: `crates/ol-core/src/model.rs`（新增 `PrtToolType`、`PrinterTpl`；`PrinterTplOption` 保留或扩展见 Interfaces）
- Modify: `crates/ol-core/src/db/repo_printer_tpl.rs`（完整 CRUD、分页、按引擎查询）
- Create: `crates/ol-core/src/service/printer_tpl.rs`（`PrinterTplService`）
- Modify: `crates/ol-core/src/service/mod.rs`、`crates/ol-core/src/lib.rs`（如模块导出需要）
- Test: `crates/ol-core/src/db/repo_printer_tpl.rs`、`crates/ol-core/src/service/printer_tpl.rs` 内联测试

**Interfaces:**
- `#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)] pub enum PrtToolType { OptiLabel, Bartender, CodeSoft, Zpl, Tspl, Epl, EscPos }`
  - `pub fn code(self) -> i32`（1..7，对齐 `PrintConstants.PrtToolType`：OPTI_LABEL=1、BARTENDER=2、CODESOFT=3、ZPL=4、TSPL=5、EPL=6、ESCPOS=7）
  - `pub fn from_code(code: i32) -> Option<Self>`
  - `pub fn from_name(name: &str) -> Option<Self>`（区分大小写，`OPTI_LABEL` 等枚举名；DB `engine_type` 列存储枚举名）
  - `pub fn as_str(self) -> &'static str`（枚举名，供 DB 与 UI 后缀 `名称（ENGINE_TYPE）`）
- `#[derive(Debug, Clone, PartialEq, Eq)] pub struct PrinterTpl { pub id: i64, pub name: String, pub engine_type: PrtToolType, pub paper_width: Option<i32>, pub paper_height: Option<i32>, pub template_content: Option<String>, pub remark: Option<String>, pub created_by: String, pub created_at: String, pub updated_by: String, pub updated_at: String }`
  - `PrinterTplOption` 保留 `{ id, name }` 不破坏既有页面；新增 `PrinterTplOption::display_name(&self) -> String` 仅当无引擎信息时不使用（识别中心改读完整 `PrinterTpl`，见 Task 9）。若实现选择给 `PrinterTplOption` 增加 `engine_type`，必须同步修改 system_config 及其测试，不得破坏既有用例。
- `PrinterTplRepo`（借用 `&Connection`，沿用其它 repo 的 `DbError`/`classify_sqlite` 模式）：
  - `list_options(&self) -> Result<Vec<PrinterTplOption>, DbError>`（既有，保留）
  - `list_all(&self) -> Result<Vec<PrinterTpl>, DbError>`（`ORDER BY id ASC`）
  - `find_by_id(&self, id: i64) -> Result<Option<PrinterTpl>, DbError>`
  - `find_by_engine_type(&self, engine_type: PrtToolType) -> Result<Vec<PrinterTpl>, DbError>`
  - `page(&self, query: &PageQuery) -> Result<PageResult<PrinterTpl>, DbError>`（默认 `updated_at DESC`，支持单列排序白名单与分页；对齐其它列表页语义）
  - `insert(&self, tpl: &NewPrinterTpl) -> Result<i64, DbError>` / `update(&self, tpl: &PrinterTpl) -> Result<usize, DbError>` / `delete_by_ids(&self, ids: &[i64]) -> Result<usize, DbError>`（审计列写入规则与既有 repo 一致）
  - `NewPrinterTpl` 结构体或直接以字段传参；审计 `created_by/updated_by` 由服务层取当前会话用户（未登录 `system`，复用 `audit::current_actor()` 或既有仓储写法）。
- `PrinterTplService`（持有 `DbPool`，模式对齐 `UserService`/`OcrLabelFieldService`）：
  - `page(&self, query: PageQuery) -> Result<PageResult<PrinterTpl>, AppError>`
  - `find_all(&self) -> Result<Vec<PrinterTpl>, AppError>`
  - `find_by_id(&self, id: i64) -> Result<Option<PrinterTpl>, AppError>`
  - `save(&self, tpl: PrinterTplDraft) -> Result<PrinterTpl, AppError>`（`id` 为 `None` 插入、`Some` 更新；无唯一校验，对齐源 `PrinterTplService.saveTemplate`）
  - `delete(&self, id: i64) -> Result<(), AppError>` / `delete_many(&self, ids: &[i64]) -> Result<usize, AppError>`
  - `PrinterTplDraft { pub id: Option<i64>, pub name: String, pub engine_type: PrtToolType, pub paper_width: Option<i32>, pub paper_height: Option<i32>, pub template_content: Option<String>, pub remark: Option<String> }`（`remark` 按现有可空文本口径：零长度空串写 NULL，不 trim 其余字段）
- 测试：`should_map_tool_type_codes_and_names`（1..7、非法 code/name）；`should_crud_printer_templates_with_audit`（插入/回读/更新审计列/删除）；`should_page_templates_default_updated_desc_and_sort`；`should_find_by_engine_type_and_list_options`；`should_save_draft_insert_and_update`。

- [x] **Step 1: 写失败测试**（枚举映射、repo CRUD、分页、服务保存/删除）。
- [x] **Step 2: 实现模型、仓储与服务**；保持 `list_options` 既有行为不变。
- [x] **Step 3: 跑 `cargo test -p ol-core printer_tpl` 与全量检查后提交**：`feat(core): add printer template model repository and service`。

**审查门：** `PrtToolType` 编码/名称与源枚举一致；审计列与可空文本口径对齐既有服务；分页默认排序与排序白名单；无唯一校验；既有 `list_options`/system_config 测试不被破坏。

**风险：** `printer_tpl.remark` 是否已在迁移中存在（核对 `migrations.rs` 的 `printer_tpl` 定义；若缺失列则不得在 P3c 私自改表结构，需先确认——预计表已含 `remark` 与审计列）。

---

### Task 2: 打印请求、线协议、错误与行级时区（`ol-print::engine` + `ol-core`）

**依赖：** Task 1（`PrtToolType` 编码用于 `prtToolType` 校验/文档）。

**Files:**
- Create: `crates/ol-print/src/engine/mod.rs`、`error.rs`、`request.rs`、`task_types.rs`（或 `task.rs` 的类型部分）
- Modify: `crates/ol-print/Cargo.toml`（增加 `serde`、`serde_json`、`base64`、`rand`；`serde_json` 从 dev-dependencies 提升为依赖）
- Modify: `crates/ol-core/src/error.rs`（`ApiResult::fail_code(code: i32, message)`，序列化四字段）
- Modify: `crates/ol-core/src/print/data.rs`（`requestTimeZone` 行级时区：内置日期变量与 `$P{requestTimeZone}`）
- Modify: `crates/ol-core/src/print/decode/mod.rs`/`yaml.rs`（公开 YAML 别名预检供 ingress 复用）
- Create: `tools/java-golden/PrintWireGoldenGen.java`（或等价探针）+ `scripts/gen-p3c-goldens.ps1`（可选，见下）
- Create: `crates/ol-print/tests/fixtures/wire/`（`connect_test.json`、`print_request_*.json`、`print_task_result.json`、`MANIFEST.sha256`）
- Test: 各模块内联测试；`crates/ol-print/tests/wire_contract.rs`

**Interfaces:**
- `PrintError`：
  ```rust
  #[derive(Debug, Clone, PartialEq, Eq)]
  pub enum PrintError {
      /// 业务异常：错误码 + 用户可见文案（对齐源 PrintException）。
      Business { code: i32, message: String },
      /// 系统异常：仅用于日志/内部诊断（对齐源 PrintSystemException；对外映射 5000/50000）。
      System(String),
  }
  impl PrintError {
      pub fn business(code: i32, message: impl Into<String>) -> Self;
      pub fn system(message: impl Into<String>) -> Self;
      pub fn code(&self) -> i32;      // Business.code 或 5000
      pub fn message(&self) -> &str;  // 用户可见消息（System 返回诊断串）
  }
  pub const CODE_PARAM_REQUIRED: i32 = 4001;
  pub const CODE_UNSUPPORTED_TOOL_TYPE: i32 = 2461;
  pub const CODE_UNSUPPORTED_RENDER: i32 = 2462;
  pub const CODE_UNKNOWN: i32 = 5000;
  ```
- `RenderMode`：`Vector, Bitmap, VectorDraw, Raw, Pdf, Postscript, Pcl, TextPlain, TextHtml, Image`；`from_name(&str) -> RenderMode`（trim + ASCII 小写；别名 `raster`/`bitmap`→Bitmap、`vector`→Vector、`vector_draw`→VectorDraw、`raw`→Raw、`pdf`→Pdf、`ps`/`postscript`→Postscript、`pcl`→Pcl、`text`/`text_plain`→TextPlain、`html`/`text_html`→TextHtml、`image`→Image；空/未知→Vector）；`is_self_drawn()`；`is_doc_delivery()`。
- `ContentSource`：`Template, Pdf, Html, Text, Image, Svg`（枚举名大写 `TEMPLATE`/`PDF`/… 用于 `内容{source}不支持渲染模式{mode}` 文案：实现 `as_str()` 返回枚举名）。
- `PrintTaskStatus`：`Pending, Running, Success, Fail`；`description()` → `待处理`/`打印中`/`成功`/`失败`；serde 序列化为枚举名（`PENDING` 等，Jackson 默认）。
- `PrintTaskResult`：`{ task_id: String, status: PrintTaskStatus, result_msg: Option<String>, create_time: i64, finish_time: i64 }`，serde 重命名为 `taskId/status/resultMsg/createTime/finishTime`；`finishTime` 未完成时 0；`resultMsg` 为 `null` 时序列化输出 `null`（Jackson 默认包含 null 字段）。提供 `PrintTaskResult::missing() -> Self { task_id: String::new(), status: Fail, result_msg: Some("任务不存在"), create_time: 0, finish_time: 0 }`（对齐源 `new PrintTaskResult()` 的 `taskId=null` → 用 `Option<String>` 表示 `taskId` 与 `resultMsg`，缺失时 `taskId: None` 序列化为 `null`）。
- `ConnectTestResult`：`{ msg: String, state: String, current_time: String }`，serde `msg/state/currentTime`；`current_time` 为 Java `java.util.Date` 在源 Jackson 下的实测格式（探针生成样例固化，不得凭记忆猜测；探针输出写入 `fixtures/wire/connect_test.json`，Rust 测试用同一格式构造）。
- `PrintRequest`（serde，21 个线协议字段 + 2 个 `#[serde(skip)]` 派生字段）：
  - `prt_tool_type: Option<i32>`、`print_service_name: Option<String>`、`label_temp_data: Option<Vec<u8>>`（Base64 字符串线格式，反序列化兼容字符串与数字数组）、`#[serde(skip)] temp_data_byte: Option<Vec<u8>>`、`temp_path: Option<String>`、`print_datas: Option<Vec<PrintData>>`（`PrintData = serde_json::Map<String, Value>`，保留键序）、`print_mode: Option<String>`、`callback_url: Option<String>`、`print_render_mode: Option<String>`、`content_to_pdf: Option<bool>`、`template_format: Option<String>`、`text_to_outlines: Option<bool>`、`embed_subset: Option<bool>`、`html_data/json_data/xml_data/text_data/image_data/svg_data: Option<ContentValue>`、`pdf_data: Option<Vec<u8>>`（Base64）、`file_path: Option<String>`、`ocr_no: Option<String>`、`#[serde(skip)] request_time_zone: Option<String>`。
  - 所有字段 `Option`（缺失与 `null` 等价）；未知字段忽略（Jackson 默认）。
  - `ContentValue`：保存 JSON 形态；`decode_text(&self) -> Option<String>` 复刻 `ContentCodec.decodeText`（`byte[]`→UTF-8；字符串若长度≥4、为 4 的倍数且匹配 `^[A-Za-z0-9+/]+={0,2}$` → Base64 解码 UTF-8，失败回退原文；其它值 `toString` 风格）；`as_bytes(&self)` 用于图片（byte[] 优先，否则 Base64 字符串解码，失败 None）。反序列化：JSON 字符串→字符串；JSON 数字数组→按 `List<Integer>` 的 `toString` 形态 `"[72, 105]"`（保持源 `toString` 行为，测试固化）；其它→原值字符串化。
  - `is_sync_mode(&self) -> bool`：`callback_url` 非空→false；`print_mode` 忽略大小写等于 `async`→false；否则 true。
  - `validate_ingress(&self) -> Result<(), PrintError>`：模板字节 ≤ 10 MiB（`label_temp_data`/`temp_data_byte`/`json_data`/`xml_data` 解码后），内容 ≤ 50 MiB（`pdf_data`/`image_data`/`svg_data`/`html_data`/`text_data`），YAML 模板（显式 `template_format` 为 `yaml` 或推断为 yaml 时）复用 `ol_core` 的别名预检（>50 拒绝）；超限返回 `PrintError::System` 带明确中文文案（新行为登记 parity）。常量公开供 server 设置请求体上限（`MAX_REQUEST_BODY_BYTES = 64 * 1024 * 1024`）。
- `ol-core::error::ApiResult::fail_code(code: i32, message: impl Into<String>) -> ApiResult<()>`（`success=false, code=code, message, data=None`）。
- `ol-core::print::data`：`replace_datasource_parameters` 中当数据行存在 `requestTimeZone` 键时，内置 `Date/Time/Datetime/Year/Month/Day` 使用行级时区（Rust 的 `requestTimeZone` 为字符串 `"UTC+08:00"` 形式，表示服务器本地偏移；`env.now` 已是本地墙钟，因此默认时区结果不变；`$P{requestTimeZone}` 输出该字符串）。`format_date_for_param` 的 `_tz_offset_seconds` 参数按需接入（若内置变量由 `env.now` 生成则可保持不参与，但需在注释/parity 说明）。
- Java 探针：编译输出只写 `%TEMP%`，classpath 用源 `target\classes` + `target\opti-label-1.0.0-shaded.jar` 内 `BOOT-INF/lib`（与 P3b `scripts/gen-p3b-goldens.ps1` 相同方式），用 Spring Boot 自动配置的 `tools.jackson.databind.ObjectMapper`（或 `JsonMapper` 等价配置）序列化 `ConnectTestResult`、`PrintTaskResult`、`PrintRequest` 样例并固化到 `fixtures/wire/`；脚本支持 `-Verify`（可选，若探针仅一次性生成则记录命令与 SHA256 于 fixtures README）。
- 测试：`wire_contract.rs` 读取 fixtures 断言 `ConnectTestResult`/`PrintTaskResult` JSON 与样例逐键一致；`PrintRequest` 反序列化 21 字段样例（含 Base64 `labelTempData`/`pdfData`、`printDatas` 保留键序）、未知字段忽略、`tempDataByte`/`requestTimeZone` 不出现在序列化；`ContentCodec` 明文/Base64/短串/非 4 倍数字符串/数组形态；`RenderMode::from_name` 全别名；`PrintError` 码与消息；`validate_ingress` 边界（10 MiB、50 MiB、YAML 51 个别名）；`ApiResult::fail_code`；`requestTimeZone` 数据绑定（行含 `requestTimeZone` 时 `$P{requestTimeZone}` 输出该字符串、内置日期变量仍按 `env.now`；`Date/Time` 不受影响）。

- [x] **Step 1: 写失败测试**（先写 `wire_contract.rs` 与 ContentCodec/RenderMode/ingress 单测；探针生成 fixture 后转绿）。
- [x] **Step 2: 实现 `engine::error`/`request`/`task_types` 与 `ol-core` 改动**。
- [x] **Step 3: 全量检查后提交**：`feat(print): add print request wire types and error model`（夹具可拆 `test(print): add p3c wire contract fixtures`）。

**审查门：** 21+2 字段与 @JsonIgnore 语义；Base64 线格式与 Jackson 兼容；ContentCodec 判定顺序（先 byte[] 再字符串 Base64 判定）；`is_sync_mode` 回调优先；错误码常量；ingress 上限与 YAML 别名预检复用；`requestTimeZone` 不破坏 P3b 数据绑定既有 Golden（全量 `cargo test -p ol-core` 通过）；探针确由源 Java 生成而非手写。

**风险：** Jackson 3（`tools.jackson`）`java.util.Date` 输出格式需实测；`ContentValue` 数组形态的 `toString` 细节；`serde_json` 的 `preserve_order` 已启用（保持键序）。

---

### Task 3: 渲染策略矩阵、后端端口与 GDI 位图后端（`ol-print::engine::strategy` + `ol-app::winspool`）

**依赖：** Task 2（`PrintError`/`RenderMode`/`ContentSource`）。

**Files:**
- Create: `crates/ol-print/src/engine/backend.rs`（`BitmapPrinterBackend`、`PrintPage`、`PrinterCatalog`）
- Create: `crates/ol-print/src/engine/strategy/mod.rs`、`doc_delivery.rs`、`pdf.rs`、`panel_graphics.rs`、`text.rs`、`image.rs`、`svg.rs`、`html.rs`
- Modify: `crates/ol-print/src/engine/mod.rs`
- Modify: `crates/ol-print/Cargo.toml`（`image` 已含 tiff/png；如需 `base64` 已有）
- Modify: `crates/ol-app/Cargo.toml`（`ol-print` 依赖、`windows` 特性 `Win32_Graphics_Gdi`）
- Modify: `crates/ol-app/src/winspool.rs`（GDI 位图打印 `try_print_bitmap_pages` / `WinBitmapPrinterBackend` / `printer_dpi`）
- Test: 各策略/解析器内联测试；`crates/ol-app/src/winspool.rs` 内联测试（无打印机时跳过真实打印）；`crates/ol-print/tests/strategy_matrix.rs`

**Interfaces:**
- `pub struct PrintPage { pub width_px: u32, pub height_px: u32, pub rgba: Vec<u8> }`（RGBA8，行优先，长度 = width*height*4）。
- `pub trait BitmapPrinterBackend: Send + Sync { fn print_pages(&self, printer: &str, pages: &[PrintPage], copies: u32) -> Result<(), PrintError>; fn printer_dpi(&self, printer: &str) -> Option<u32>; }`
- `pub trait PrinterCatalog: Send + Sync { fn list_printer_names(&self) -> Vec<String>; }`（`ol-app` 以 `WinPrinterLister` 适配）。
- `pub struct RenderRequest<'a> { pub source: ContentSource, pub mode: RenderMode, pub content_to_pdf: bool, pub content: RenderContent<'a>, pub ctx: &'a PdfPrintContext }`；`RenderContent::{Bytes(&'a [u8]), Panel(&'a PrintPanel)}`。
- `pub trait RenderStrategy: Send + Sync { fn render(&self, request: &RenderRequest<'_>, printer: &str, backends: &RenderBackends) -> Result<(), PrintError>; }`；`RenderBackends<'a> { pub raw: &'a dyn RawPrinterBackend, pub bitmap: &'a dyn BitmapPrinterBackend }`（或把 backends 放进策略上下文的 `Arc`）。
- `pub fn resolve_strategy(source: ContentSource, mode: RenderMode, content_to_pdf: bool) -> Result<Arc<dyn RenderStrategy>, PrintError>`：
  - 支持矩阵逐项对齐源 `RenderStrategyResolver.isSupported`（规格 §7 表）：自绘式（VECTOR/BITMAP/VECTOR_DRAW）所有来源支持；文档投递式：PDF→{RAW,PDF,POSTSCRIPT,PCL}；TEMPLATE(true)→同 PDF；TEMPLATE(false)→{RAW,IMAGE}；HTML(true)→同 PDF；HTML(false)→{RAW,TEXT_HTML}；TEXT→{RAW,TEXT_PLAIN}；IMAGE→{RAW,IMAGE}；SVG→{RAW}。不支持→`PrintError::Business{code:2462, message: format!("内容{}不支持渲染模式{}", source.as_str(), mode.as_str())}`。
  - 源策略按 `(source, mode, content_to_pdf)` 注册；Rust 可用同一解析函数直接匹配（无运行期注册扩展，登记 parity）。
- 策略实现（所有自绘式最终渲染为 `PrintPage` 列表交给 `BitmapPrinterBackend::print_pages`，份数 `copies = max(1, ctx.copies)`）：
  - `PdfRenderStrategy`（PDF；TEMPLATE(true)/HTML(true) 由队列先产出 PDF 字节再走此策略）：`effective_dpi = if ctx.dpi > 0 { ctx.dpi } else { backend.printer_dpi(printer).map(f32::from).unwrap_or(72.0) }`（源 BITMAP 兜底 72；VECTOR/VECTOR_DRAW 由 PDFBox 按 ctx.dpi 投递；Rust 统一光栅化，登记 parity）；`ol_print::source::rasterize_pdf(pdf, effective_dpi, pdfium_dir)`；pdfium 目录由 `RenderBackends` 或策略上下文提供（`data/pdfium`，缺失时返回 `PrintError::System` 含「pdfium 动态库未找到」）。VECTOR/BITMAP/VECTOR_DRAW 三种模式统一走光栅化位图打印（登记 parity：源 VECTOR 为矢量直送，Rust 经位图/GDI）。
  - `PrintPanelGraphicsStrategy`（TEMPLATE, contentToPdf=false, 自绘式）：`build_plan_graphics`（空数据 `&[]`，页面 A4 595×842pt：`page_width_mm = 595 / K`、`page_height_mm = 842 / K`），`ctx` 的 dpi 为 0 时用后端 `printer_dpi` 回退 300；`render_plan(&plan, dpi)` → `PrintPage`；`ctx.dpi` 语义：源 Graphics 策略 `dpiScale = dpi>0 ? dpi/72 : 1` 且 PrinterJob 打印；Rust 按「有效 DPI = ctx.dpi>0 ? ctx.dpi : 打印机 DPI 或 300」光栅化到目标打印机（登记 parity）。空计划兜底至少一页白底。
  - `TextRenderStrategy`（TEXT, 自绘式）：UTF-8 解码，`\r\n`→`\n`、`\r`→`\n`；页面 A4 595×842pt，字号 `12 × dpi_scale`（`dpi_scale = ctx.dpi>0 ? ctx.dpi/72 : 1` 的等效像素：直接用像素坐标 `page_w_px = round(595 × dpi/72)`，字号 px = `12 × dpi/72`）；左上逐行绘制（行高取字体度量，源码用 `FontMetrics.getHeight`，Rust 用 `ol_print::text` 的 hmtx/行高或默认字体回退；字体差异登记 parity）；仅首页。
  - `ImageRenderStrategy`（IMAGE, 自绘式）：`image::load_from_memory` 解码（失败→`PrintError::System`，源抛 IllegalArgumentException → 系统异常）；白底 A4 画布（像素 = `round(595×dpi/72)` × `round(842×dpi/72)`），图片居中 `max(0, (page - img)/2)` 1:1 绘制；仅首页。
  - `SvgRenderStrategy`（SVG, 自绘式）：`rasterize_svg(svg, w, h)`；尺寸优先 SVG 自身宽高（resvg 默认 tree size），为 0/无效时回退 A4 页面像素；合成到白底；仅首页。
  - `HtmlGraphicsStrategy` / HTML(true) 的 HTML→PDF：依赖 `HtmlRenderer` 端口（`pub trait HtmlRenderer: Send + Sync { fn render_pdf(&self, html: &[u8]) -> Result<Vec<u8>, PrintError>; fn rasterize_html(&self, html: &[u8], width: u32, height: u32) -> Result<PrintPage, PrintError>; }`）；P3c 默认实现返回 `PrintError::System("HTML 渲染尚未接入")`；P5 注入 WebView2 实现。空 HTML 的源文案（`HTML 内容为空`/`HTML 渲染 PDF 失败`）由 P5 实现负责；P3c 测试注入假 `HtmlRenderer` 验证策略路由与调用。
  - `DocDeliveryStrategy`（文档投递式）：`content` 必须为字节；POSTSCRIPT 用 InputStream 语义但 winspool 统一 RAW；IMAGE 且 TIFF（LE `49 49 2A 00` / BE `4D 4D 00 2A`）→ `image` 解码转 PNG 再投递（失败→`PrintError::System` 含「TIFF 转码失败」）；其余按模式选择 datatype：`RAW`→`"RAW"`、`PDF`→`"PDF"`、`POSTSCRIPT`→`"POSTSCRIPT"`、`PCL`→`"PCL"`、`TEXT_PLAIN`→`"TEXT"`、`TEXT_HTML`→`"HTML"`、`IMAGE`→按魔数 PNG/JPEG/GIF 的 datatype（`"PNG"`/`"JPEG"`/`"GIF"`），未知→`"RAW"`；通过 `RawPrinterBackend` 扩展或新增 `RawPrinterBackend::send_raw_with_datatype(printer, datatype, bytes)`？**实现约束**：既有 `RawPrinterBackend::send_raw(printer, bytes)` 为 P3a 指令链所用不得破坏；在 `ol-print::engine::backend` 定义 `DocPrinterBackend`（`fn send_document(&self, printer: &str, datatype: &str, bytes: &[u8]) -> Result<(), PrintError>`），`ol-app::winspool` 实现时以 `StartDocPrinterW` 的 `pDatatype` 传 datatype（`WinRawPrinterBackend` 复用底层发送函数，保持既有 `send_raw` 行为与错误文案 P-78 不变）。
- `ol-app::winspool` GDI 实现：
  - `pub fn try_print_bitmap_pages(printer_name: &str, pages: &[ol_print::engine::PrintPage], copies: u32) -> Result<(), AppError>`：空打印机名错误同 RAW；空页列表或 copies==0 → 空操作成功（或按源 Copies(max(1))：copies 由调用方保证 ≥1；空页不创建作业）。
  - `pub fn try_printer_dpi(printer_name: &str) -> Option<u32>`：`CreateDCW("WINSPOOL", printer, None, None)` → `GetDeviceCaps(LOGPIXELSX/LOGPIXELSY)`（取 X，非法/0 回退 None）→ `DeleteDC`。
  - 打印序列：`CreateDCW` → `StartDocW`（`DOCINFOW { cbSize, lpszDocName: "Opti-Label", lpszOutput: null, lpszDatatype: null, fwType: 0 }`）→ 逐份逐页 `StartPage` → `StretchDIBits`（32bpp `BI_RGB`、`biHeight` 为负表示 top-down、RGBA→BGRA 转换、`SRCCOPY`、整页 0,0 起）→ `EndPage` → `EndDoc` → `DeleteDC`；任一步失败以 RAII 守卫结束已开页面/文档并关闭 DC，错误文案 `{步骤}失败: {错误码}（打印机: {printer}）`（与 P-78 同风格）；`StartDocW`/`EndPage`/`EndDoc` 返回 `<= 0` 视为失败。
  - `WinBitmapPrinterBackend` 实现 `ol_print::engine::BitmapPrinterBackend`；`WinPrinterLister` 另以薄包装实现 `PrinterCatalog`（或 `ol-app` 侧适配器）。
  - 测试：不依赖真实打印机的纯逻辑（DIB 字节序转换、RGBA→BGRA、页尺寸换算）单测；真实 GDI 打印用例仅在存在打印机且设置环境变量 `OL_PRINT_GDI_SMOKE=1` 时运行，否则跳过并记录原因（打印到 `Microsoft Print to PDF` 时使用 `lpszOutput` 指向 `%TEMP%` 文件，校验文件生成；不伪造通过）。

- [x] **Step 1: 写失败测试**（矩阵支持/2462 文案、各策略假后端捕获页面尺寸/像素/份数、DocDelivery datatype/TIFF 转码、GDI 纯逻辑）。
- [x] **Step 2: 实现策略、端口与 winspool GDI**。
- [x] **Step 3: 全量检查后提交**：`feat(print): add render strategies and gdi bitmap backend`。

**审查门：** 支持矩阵逐项对齐规格 §7；2462 文案；自绘式页面尺寸/DPI/份数/白底/居中/仅首页；PDF 光栅化 DPI 与 pdfium 缺失错误；TIFF 转码魔数；文档投递 datatype 映射；GDI FFI 仅在 `winspool.rs`、RAII 清理、无 panic；`RawPrinterBackend::send_raw` 既有行为不变；`ol-print` 不依赖 `ol-app`/Slint。

**风险：** `windows` 0.62 的 GDI API 签名与特性名（`Win32_Graphics_Gdi`）；`StretchDIBits` 参数与 BGRA 行序；打印机 DPI 查询失败回退；大页内存（每页 RGBA 在 300dpi A4 约 36MB，需避免复制多次）。

---

### Task 4: 打印任务管理、回调与事件（`ol-print::engine::task`/`callback`）

**依赖：** Task 2（`PrintTaskResult`/`PrintTaskStatus`/`PrintError`）。

**Files:**
- Create: `crates/ol-print/src/engine/task.rs`（`PrintTaskManager`）
- Create: `crates/ol-print/src/engine/callback.rs`（`PrintCallbackExecutor`）
- Modify: `crates/ol-print/Cargo.toml`（`tokio` 仅 `sync` 特性可用：`tokio = { workspace = true }`；`reqwest`）
- Modify: `Cargo.toml`（workspace 增加 `reqwest = { version = "0.13", default-features = false, features = ["blocking", "native-tls"] }`）
- Test: 两个模块内联测试 + `crates/ol-print/tests/callback_http.rs`（本地 `TcpListener` 假回调服务）

**Interfaces:**
- `PrintTaskManager`（`Arc` 共享，内部 `Mutex`）：
  - `pub fn new(now_ms: Arc<dyn Fn() -> i64 + Send + Sync>) -> Self`（或 `new()` 使用系统时钟 + `with_clock` 测试构造）；容量常量 `MAX_TASKS = 10_000`、TTL `2h`（`7_200_000 ms`）。
  - `pub fn submit(&self) -> String`：生成 32 位十六进制 taskId（16 随机字节 `rand::random::<[u8; 16]>()` 格式化为小写 hex，对齐 `UUID.randomUUID().toString().replace("-", "")` 的形态），插入 `PENDING`、`createTime=now`、`finishTime=0`、`resultMsg=None`；超过容量时淘汰最早写入（过期条目先清理）；返回 taskId。
  - `pub fn update(&self, task_id: &str, status: PrintTaskStatus, result_msg: Option<&str>)`：taskId 空/不存在（含已过期）时忽略；原地更新 `status/resultMsg/finishTime=now` 并广播 `PrintTaskResult` 快照（`tokio::sync::broadcast::Sender<PrintTaskResult>`，容量 128；无订阅者忽略发送错误）。
  - `pub fn query(&self, task_id: &str) -> Option<PrintTaskResult>`：过期条目视为不存在（惰性清理）。
  - `pub fn subscribe(&self) -> broadcast::Receiver<PrintTaskResult>`。
  - 过期语义：按写入时间（submit 时间）+ 2h；update 不延长过期（源 Caffeine `expireAfterWrite` 从 put 起算）。
- `PrintCallbackExecutor`：
  - `pub struct PrintCallbackExecutor { /* 单线程队列 + 线程句柄（daemon 语义：Drop/不阻塞进程退出） */ }`；`pub fn new() -> Self`；`pub fn callback(&self, callback_url: Option<&str>, result: Option<&PrintTaskResult>)`（url 空/None 或 result None 直接忽略；投递到单线程串行执行，不阻塞调用方）。
  - 线程内用 `reqwest::blocking::Client::builder().connect_timeout(5s).timeout(10s).build()` POST JSON（`Content-Type: application/json`，body 为 `PrintTaskResult` 序列化；响应类型不关心）；失败仅 `warn!` 记录（不 panic、不影响打印流程）。
  - 测试注入 `poster` 闭包（`Arc<dyn Fn(&str, &str) -> Result<(), String> + Send + Sync>`）或本地 HTTP 服务验证：请求方法 POST、路径、JSON body 字段、串行顺序（两次回调不并发）、失败吞掉；超时行为用连接不响应的本地 listener 验证（可缩短测试超时或注入）。
- 测试：`should_submit_update_query_and_emit_event`（状态/时间戳/事件内容）；`should_ignore_unknown_or_blank_task`；`should_evict_oldest_and_expire_after_two_hours`（假时钟推进）；`should_format_task_id_as_32_lowercase_hex`；`should_callback_post_json_and_swallow_failure`；`should_callback_serialize_in_order`。

- [x] **Step 1: 写失败测试**。
- [x] **Step 2: 实现 `PrintTaskManager` 与 `PrintCallbackExecutor`**。
- [x] **Step 3: 全量检查后提交**：`feat(print): add print task manager and callback executor`。

**审查门：** taskId 形态；TTL 2h 与 1 万上限淘汰；update 广播每次触发；回调串行、超时 5s/10s、失败仅日志、URL 空忽略；无阻塞调用方；库代码无 `unwrap/expect`；测试不依赖真实外网。

**风险：** `reqwest` 0.13 API 与特性；阻塞客户端在线程中构造；broadcast 无订阅者错误处理；`PrintTaskResult` 的 `taskId` 可空表示（`Option<String>`）与 serde 输出一致。

---

### Task 5: OPTI_LABEL 队列与 `printByTemplate`（`ol-print::engine::queue`/`optilabel_utils`）

**依赖：** Task 3（策略/后端）、Task 4（任务管理/回调）。

**Files:**
- Create: `crates/ol-print/src/engine/queue.rs`（`PrintQueueService`、`PrintJob`、`PrintPayload`、worker 调度）
- Create: `crates/ol-print/src/engine/optilabel_utils.rs`（`assemble_content`、`enqueue_optilabel`、`print_by_template`、PDF 路径生成）
- Modify: `crates/ol-print/src/engine/mod.rs`
- Test: 各模块内联测试；`crates/ol-print/tests/optilabel_queue.rs`

**Interfaces:**
- `PrintJob`/`PrintPayload`：
  ```rust
  pub enum PrintPayload {
      /// TEMPLATE + contentToPdf=true：按批生成 PDF 并打印。
      TemplateToPdf { panel_bytes: Vec<u8>, template_format: Option<String>, datas: Vec<PrintData> },
      /// 其余路径：由策略渲染/投递。
      Render(RenderContentOwned), // Bytes(Vec<u8>) 或 Panel(Box<PrintPanel>)
  }
  pub struct PrintJob {
      pub task_id: String,
      pub printer: String,          // 物理打印机名
      pub payload: PrintPayload,
      pub source: ContentSource,
      pub render_mode: RenderMode,
      pub content_to_pdf: bool,
      pub template_format: Option<String>,
      pub ctx: PdfPrintContext,
      pub pdf_path: PathBuf,        // user.dir/pdf/yyyy-MM-dd/{AR?}{timestamp}-{uuid8}.pdf
      pub callback_url: Option<String>,
      pub reply: Option<SyncReply>, // sync 等待者
  }
  ```
  （实现可等价调整字段组织，但需保留上述语义与可测试性；`SyncReply` 用 `Arc<(Mutex<Option<PrintTaskResult>>, Condvar)>` 或 channel 支持 60s 等待。）
- `PrintQueueService`（`Arc` 共享）：
  - 构造：`pub fn new(backends: RenderBackends, tasks: Arc<PrintTaskManager>, callback: Arc<PrintCallbackExecutor>, settings: Arc<PrintSettings>, fonts: Arc<FontRegistry>, pdfium_dir: Option<PathBuf>) -> Self`（`RenderBackends` 持有 `Arc<dyn DocPrinterBackend>`/`Arc<dyn BitmapPrinterBackend>`/`Arc<dyn RawPrinterBackend>`/`Arc<dyn HtmlRenderer>`；`PrintSettings` 提供 `user_dir`、dpi 等；测试可注入假后端）。
  - `pub fn enqueue(&self, job: PrintJob) -> Result<(), PrintError>`：按 `job.printer` 取/建 per-printer FIFO 队列（容量 200，满时阻塞形成背压；最多 100 个打印机队列，空闲 1h 回收——实现可简化但需满足容量与上限语义），确保该打印机存在工作线程；工作线程 FIFO 取任务、串行执行、执行前 `tasks.update(RUNNING, None)`，执行后 `SUCCESS("打印成功")` 或 `FAIL(msg)`，更新 future/reply、触发回调。
  - `pub fn shutdown(&self, timeout: Duration)`：停止接收新任务（后续 `enqueue` 返回系统错误「打印队列已停止」）、等待在途任务至超时（超时记录警告）、唤醒并结束空闲工作线程；可重复调用。
  - 任务失败消息规则：`dispatch` 返回 `Err(PrintError)` 时：`Business{message}` 直接作为 FAIL 的 resultMsg；`System(msg)` 作为 FAIL 的 resultMsg？**核对源**：`PrintQueue.run` 捕获 `dispatch` 返回的 `failMsg`（`printByTemplate` 的 `"{n}条数据打印失败"`）置 FAIL；`dispatch` 抛异常时 `completeTask(FAIL, "打印失败: " + e.getMessage())`。因此：`dispatch` 内部策略/投递错误（异常）→ `"打印失败: {message}"`；`printByTemplate` 失败计数→ `"{n}条数据打印失败"`。同步等待者拿到 result：非 SUCCESS → `PrintException(5000, resultMsg)`；超时 → `PrintException(5000, "打印超时")`（任务继续执行）。同步等待期间收到其他异常/通道断开 → `PrintException(5000, "打印失败: {msg}")`（源 awaitSync 通用分支）。
  - `dispatch` 分流（对齐源 `PrintQueue.dispatch`）：
    - `TemplateToPdf` → `print_by_template`；失败条数 > 0 → 返回 `Err(DispatchFailure::Count(n))`（消息 `"{n}条数据打印失败"`）。
    - `Render(Bytes)`：`PDF` → 策略解析 `(Pdf, mode, false)`，自绘式（mode.is_self_drawn）时用重试 `execute_with_retry(3 次, 退避 200ms 起指数, 单次超时 60s)`（重试仅对自绘式；文档投递不重试）；`HTML(true)` → 先 `HtmlRenderer::render_pdf` 再按 `(Html, mode, true)` 走 `render_pdf_bytes`（自绘式重试/文档投递不重试）；`HTML(false)`/`TEXT`/`IMAGE`/`SVG` → `resolve_strategy` + `render`（无重试）。
    - `Render(Panel)`（TEMPLATE + contentToPdf=false 自绘式）→ `(Template, mode, false)` 策略；文档投递式 → 以模板原字节 `(Template, mode, false)`（源 `renderTemplateDirect`）。
    - 模板解码（TEMPLATE(false) 与 printByTemplate）：`decode_by_name(format)`；未注册/None 回退 XML 解码（`decode_xml_bytes`）并 `warn!`（源 `decodeTemplate` 回退 `DecodeXMLDoc`）；解码返回 None → 系统错误（`模板解析失败, format=..., taskId=...` 用于 Template(false) 直接渲染；printByTemplate 返回 `datas.size()` 失败）。
  - 重试工具：`execute_with_retry` 语义对齐源 `RetryUtil`：3 次尝试、退避 200/400ms（指数）、单次超时 60s；可重试条件：非业务错误、非不可重试的非法参数类错误（Rust 以 `PrintError::Business` 与系统错误区分；超时 → `PrintSystemException("打印超时")`）；测试用可注入重试次数/退避/超时参数（默认常量），避免测试等待。
- `optilabel_utils`：
  - `pub fn generate_pdf_file_name(prefix: &str, now_ms: i64, short: &str) -> String` → `{prefix}{timestamp}-{short}.pdf`（`short` 为 8 位小写 hex，由随机 4 字节生成）；`pub fn pdf_output_dir(user_dir: &Path, now: NaiveDate) -> PathBuf` → `{user_dir}/pdf/yyyy-MM-dd`（`mkdirs` 失败仅 warn）。
  - `pub fn assemble_content(request: &PrintRequest, source: ContentSource, settings: &PrintSettings) -> Result<AssembledContent, PrintError>`（源 `OptiLabelPrintUtils.print` 前半段）：按来源取 `files` 与 `datas`（PDF/HTML/TEXT/SVG/IMAGE datas 为空列表；TEMPLATE 检查 `print_datas` 非 null（源 `打印数据为空`）并复制，`files = temp_data_byte`（空→`模板数据为空`）；PDF 空→`PDF 数据为空`；HTML 解码文本空→`HTML 数据为空`；TEXT→`文本数据为空`；SVG→`SVG 数据为空`；IMAGE 按 byte[]/Base64→`图片数据为空`）；`PrintConvertUtils.getPrintConvert()` 在 Rust 无扩展 → 不转换。
  - `pub fn enqueue_optilabel(...) -> Result<PrintQueueHandle, PrintError>`：调用 `assemble_content`、生成 pdf_path、构造 job 入队，返回可等待结果句柄。
  - `pub fn print_by_template(queue_ctx, panel_bytes, template_format, datas, pdf_path, printer, ctx) -> usize`（失败条数）：解码模板（失败 → `datas.len()`）；归一化 printAttribute（`ol_core::print::defaults::normalize(panel.print_attribute.clone(), Some(panel), None, None)`）取 `col_num`/`row_num`（`print_paper_col_num`/`print_paper_row_num` 已由 normalize 补 1）；`data_nums = col*row`；`print_nums`：`data_size == 0 || data_nums == 0 → 1`，整除→`data_size/data_nums`，否则 `+1`；`base = pdf_path` 去最后一个 `.` 后缀（`dot > 0` 时截断）；逐批取 `[i*data_nums, (i+1)*data_nums)` 数据，路径 `base_{i}.pdf`；每批：`page_w_mm`/`page_h_mm` 取归一化 printAttribute（`print_paper_width/height`），`RenderInput` + `build_plan_legacy` + `render_pdf` 写 PDF 文件（失败计入该批数据数并 `warn!`）；成功后按有效 DPI（`ctx.dpi > 0 ? ctx.dpi : printer_dpi(printer).unwrap_or(300)`）`render_plan` 得页位图 → `bitmap.print_pages(printer, &pages, copies = max(1, attr.print_copy_num))`（失败计入该批数据数并 `warn!`）；批次失败数累加返回。**注意**：源 `printByTemplate` 使用 `CreatePdfUtil` 的页面旋转与 `PdfPageableI` 方向（`"p"` 忽略大小写→PORTRAIT 否则 LANDSCAPE）；Rust `build_plan_legacy` 已按 `print_orientation` parseInt 设页面旋转并由 `render_plan` 旋转像素；`PdfPageableI` 的方向/缩放语义差异登记 parity（打印位图即模板纸尺寸物理大小）。`embedSubset`/`textToOutlines` 标志源在循环前后设置/清理；Rust 无对应线程级状态（P3b P-123 已登记不接入）。
  - 测试：`should_assemble_content_for_all_sources_and_errors`（各空错误文案）；`should_generate_pdf_file_name_and_dir`（前缀 AR、timestamp、8 位 hex、目录创建）；`should_batch_template_pdf_and_count_failures`（5 条数据 2×2 → 2 批 `base_0.pdf`/`base_1.pdf`，假后端捕获页数/份数；模板解析失败→5 条失败；PDF 生成/打印失败计数）；`should_run_same_printer_fifo_and_different_printers_concurrently`（假后端阻塞验证串行/并行）；`should_update_task_status_and_emit_events`；`should_wait_sync_result_and_timeout`（可注入 60s→短超时或直接测试等待逻辑）；`should_retry_pdf_self_drawn_only`（前两次失败第三次成功；文档投递不重试；业务错误不重试）；`should_call_callback_with_final_result`。

- [x] **Step 1: 写失败测试**（批次/计数/队列顺序/重试/任务状态/同步等待）。
- [x] **Step 2: 实现队列、工具与 `printByTemplate`**。
- [x] **Step 3: 全量检查后提交**：`feat(print): add optilabel print queue and template batching`。

**审查门：** 批次公式与路径命名；失败条数统计（生成失败/打印失败按批数据数、模板解析失败按全部）；重试仅 PDF 自绘路径（3 次/200ms 退避/60s 超时）；同打印机 FIFO 串行/跨打印机并行；任务状态 RUNNING→SUCCESS/FAIL 与事件；回调在终态后触发；同步等待成功/失败/超时文案；`user.dir` 与日期目录；`PrintQueue.shutdown` 行为；无 panic/死锁（锁顺序：先队列锁后打印机锁；等待不持锁）。

**风险：** 队列/锁死锁与测试超时（测试用短超时与可注入时钟）；`render_plan` 大页内存（批次内逐页渲染/打印，避免一次性持有多页）；PDF 文件写入失败路径；`print_orientation` 与页面旋转语义。

---

### Task 6: `PrintDispatcher`、逻辑名解析与指令类 Provider（`ol-print::engine::dispatcher`/`provider`）

**依赖：** Task 2/3（错误/请求/策略/后端）、Task 4（任务管理可选）。

**Files:**
- Create: `crates/ol-print/src/engine/names.rs`（`PrinterNameCache`：60s TTL 逻辑名→物理名映射）
- Create: `crates/ol-print/src/engine/provider/mod.rs`、`instruction.rs`
- Create: `crates/ol-print/src/engine/dispatcher.rs`
- Modify: `crates/ol-print/src/engine/mod.rs`
- Test: 各模块内联测试；`crates/ol-print/tests/instruction_provider.rs`

**Interfaces:**
- `PrinterNameCache`：持有 `Arc<dyn PrinterCatalog>` 与可注入时钟（`now_ms`），`get_print_name_map(&self) -> Option<HashMap<String, String>>`（无打印机时 `None`；否则 name→name；60s 缓存、双重检查等价语义）；`lookup_print_services(&self) -> Vec<String>`（60s 缓存）；`invalidate(&self)` 供测试。线程安全（`Mutex`/`RwLock`）。
- `PrintProvider` trait：
  ```rust
  pub trait PrintProvider: Send + Sync {
      fn tool_type(&self) -> PrtToolType;
      fn print(&self, request: &mut PrintRequest, env: &PrintRuntime) -> Result<String, PrintError>;
  }
  ```
  `PrintRuntime` 汇聚 `names: Arc<PrinterNameCache>`、`raw: Arc<dyn RawPrinterBackend>`、`doc: Arc<dyn DocPrinterBackend>`、`bitmap: Arc<dyn BitmapPrinterBackend>`、`queue: Arc<PrintQueueService>`、`settings: Arc<PrintSettings>`、`fonts: Arc<FontRegistry>`、`tasks: Arc<PrintTaskManager>`、`callback: Arc<PrintCallbackExecutor>`、`html: Arc<dyn HtmlRenderer>`、`pdfium_dir: Option<PathBuf>`（测试以假实现构造）。
- `PrintDispatcher`：
  - `pub fn new(providers: Vec<Arc<dyn PrintProvider>>) -> Result<Self, String>`：重复 `tool_type` 返回错误（源 `IllegalStateException`「打印提供者类型冲突: type=...」；构造失败为编程错误，启动期返回 Err）。
  - `pub fn print(&self, request: &mut PrintRequest, env: &PrintRuntime) -> Result<String, PrintError>`：`prt_tool_type` 为 None → `PrintError::business(4001, "参数 prtToolType 不能为空")`；`PrtToolType::from_code` 无或索引无该 provider → `PrintError::business(2461, format!("打印工具类型[{}]未找到对应的打印提供者", code))`；`normalize_time_zone(request)`（遍历 `print_datas`：对每行写入 `requestTimeZone` 为 `"UTC±HH:MM"` 形式字符串——系统本地偏移，覆盖既有值；行内值为规范日期字符串时保持；具体语义与 parity 见 Task 2）；委托 `provider.print(request, env)`。
  - `pub fn get_print_names(&self, env: &PrintRuntime) -> Vec<String>`：`env.names.lookup_print_services()`（对齐 `PrintDispatcher.getPrintNames`）。
- `AbstractPrintProvider` 公共逻辑（`provider/mod.rs` 自由函数或结构）：
  - `require_print_name(request, names) -> Result<String, PrintError>`：`names.get_print_name_map()` → `map.get(print_service_name)`；None → `PrintError::business(5000, format!("打印服务[{}]未找到", name_or_empty))`（Java `String.format("打印服务[%s]未找到", null)` → `打印服务[null]未找到`；`Option` 用 `"null"` 占位）；命中则回写 `request.print_service_name = Some(physical)` 并返回。
  - `check_route_params(request)`：`prt_tool_type` None → 4001 `参数 prtToolType 不能为空`；`print_service_name` None/空串 → 4001 `参数 printServiceName 不能为空`（Java `isEmpty`，非 trim；空白串不算空）。
  - `check_print_datas(request)`：`print_datas` None/空 → 4001 `参数 printDatas 不能为空`。
  - `check_label_temp_data(request)`：`label_temp_data` None/空 → 4001 `参数 labelTempData 不能为空`。
  - `read_template(request) -> String`：`temp_data_byte` 有值 → `String::from_utf8_lossy`（Java `new String(bytes, UTF_8)` 损失性）；否则 `temp_path` 为存在的文件 → 按 UTF-8 `readLine` 语义逐行拼接丢弃换行（`\n`/`\r\n`/`\r`；读取失败仅 `warn!` 返回已读内容）；否则空串。
  - 指令工具名（用于错误 `未找到{tool}打印机`）：ZPL=`ZPL`、TSPL=`TSPL`、EPL=`EPL`、ESCPOS=`ESC/POS`（以源各 Provider 的 `toolName` 为准核对）。
- 指令 Provider（ZPL/TSPL/EPL/ESC-POS，结构相同）：
  - `print`：`check_route_params` → `check_print_datas` → `resolve_template`（`temp_path` 非空白且 `Path::is_file` → 保留；否则 `check_label_temp_data` → `temp_data_byte = label_temp_data`）→ `require_print_name` → `dispatch_instruction_print`：
    - `format = request.template_format`；若 `format` 非空白且 `is_registered_format`（`ol_core::print::decode`，区分大小写）→ `render_instruction_frames(kind, Some(format), temp_data_byte_or_file_bytes, print_datas, &PdfPrintContext::create_default(), &InstructionEnv::default())`（`temp_data_byte` 或 `temp_path` 文件字节；源 `dispatchInstructionPrint` 读 `params.getTempDataByte()`——注意指令生成路径在 `tempPath` 存在时 `tempDataByte` 为空：核对源 `ZplPrintProviderImpl.resolveTemplate`：tempPath 存在时直接 return，`dispatchInstructionPrint` 取 `params.getTempDataByte()` 为 null → decoder.decode(null) → null → `模板解析失败`？实际源 `InstructionPrintUtil.readTemplate` 不在生成路径；需按源核对 `dispatchInstructionPrint` 对 null tempData 的行为并在测试固化：`decode_by_name` 对空字节返回 None → `模板解析失败`）；生成器用 `ol_core::print::instruction::generate_by_kind`（`kind` 由 provider 类型决定）；生成失败（解码失败）→ `PrintError::System("模板解析失败")`（原样透传，不包装）；成功 → 发送帧：`send_instruction_frames` 等价（通过 `ol_core::print::dispatch::send_instruction_frames`，其错误为 `AppError::Internal("打印服务异常:{cause}")` → 转为 `PrintError::System` 原样消息）；**不得再加一层 `打印服务异常:`**。
    - 否则占位符路径：`content = read_template`；若 `content` 非空且 `print_datas` 非空：逐行对每个 `(key, value)` 构造 `#key#` 并字面量替换（仅当包含；`value` null → 空串，其他用 `java_value_to_string`——源 `entry.getValue().toString()`：JSON 数字/布尔/字符串用 Java toString，嵌套对象/数组用 `java_nested_to_string`）；每行 UTF-8 字节经 `resolve_target_service` + `RawPrinterBackend::send_raw` 发送（`InstructionPrintUtil.doPrint` 内层错误 `Print fail: {msg}`，外层 Provider 捕获再包装 `打印服务异常:` → 最终消息为 `打印服务异常:` + 内层文案；按源 `PrintSystemException("打印服务异常:", e)` 的 `getMessage()` 实际为 `"打印服务异常:" + e`（Java `RuntimeException(String, Throwable)` 的 message 就是第一个参数，不拼接 cause！）——**重要**：源 `ZplPrintProviderImpl` 抛 `new PrintSystemException("打印服务异常:", e)`，其 `getMessage()` 恰为 `"打印服务异常:"`（不含 cause）；而 `InstructionPrintUtil` 的 `Print fail: ...` 仅存在于 cause。P3a 规格称 `send_instruction_frames` 统一包装唯一一层 `打印服务异常:{cause}`（见规格 §2 审核修订），Rust 以规格为准：发送失败返回 `打印服务异常:{cause}`，Provider 原样透传不再包装。占位符路径中 `resolve_target_service` 的业务错误（`未找到打印服务`/`未找到指定的打印机`/`未找到{tool}打印机`）为 `PrintError::Business{code:5000, message}`，透传不包装（源 `doPrint` 捕获 `PrintException` 直接重抛）。）
    - `resolve_target_service(name, tool_name, names) -> Result<String, PrintError>`：`get_print_name_map()` None → business(5000, "未找到打印服务")；`map.get(name)` None → business(5000, "未找到指定的打印机")；遍历 `lookup_print_services()` 找 `printer_name.to_lowercase().contains(&printer.to_lowercase())` 首个 → 返回物理服务名（注意返回的是系统服务名 `printerName`，不是映射值）；找不到 → business(5000, format!("未找到{tool_name}打印机"))。
    - 测试：移植源 `InstructionPrintUtilTest`、`ZplPrintProviderImplTest`、`TsplPrintProviderImplTest`、`EplPrintProviderImplTest`、`EscPosPrintProviderImplTest`、`InstructionGenerationIntegrationTest` 的关键断言（用假 `RawPrinterBackend` 捕获帧）；`tempPath` 文件回退（P-67）；生成路径与占位符路径分流；错误码/文案（4001/2461/5000/模板解析失败/打印服务异常:）；逻辑名解析 TTL 与 contains 匹配；dispatcher 路由与重复 provider 错误。

- [x] **Step 1: 写失败测试**。
- [x] **Step 2: 实现 names/provider/dispatcher**。
- [x] **Step 3: 全量检查后提交**：`feat(print): add print dispatcher and instruction providers`。

**审查门：** 错误码与文案逐字；`require_print_name` 与 `resolve_target_service` 两套名称解析的区别（OPTI_LABEL 精确 vs 指令 contains）；TTL 60s；模板读取回退与损失性 UTF-8；`templateFormat` 仅显式且已注册才走生成；占位符 `#key#` 字面量与 null；发送错误唯一前缀不重复；无 panic。

**风险：** 源 `dispatchInstructionPrint` 生成路径在 `tempPath` 存在时的 `tempDataByte` 语义；`ZplPrintProviderImpl` 外层包装的真实消息（以规格 P3a 审核修订为准并核对源）；`PrintConvert` 扩展为空。

---

### Task 7: OPTI_LABEL Provider（`ol-print::engine::provider::optilabel`）

**依赖：** Task 2/3/4/5（队列/策略/任务/请求）。

**Files:**
- Create: `crates/ol-print/src/engine/provider/optilabel.rs`
- Modify: `crates/ol-print/src/engine/provider/mod.rs`
- Test: `crates/ol-print/tests/optilabel_provider.rs`（或模块内联 + 集成）

**Interfaces:**
- `OptiLabelPrintProvider`（实现 `PrintProvider`，`tool_type() == PrtToolType::OptiLabel`）：
  - `print(request, env) -> Result<String, PrintError>` 逐段对齐源 `OptiLabelPrintProviderImpl.print`：
    1. `resolve_content_source(request, env)`：`file_path` 非空（Java `isPresent(String)`：非空串；`file_path` 为 Some 且非空）→ `load_from_file`（读文件失败 → `PrintError::System(format!("读取文件失败: {path}"))`；扩展名取最后一个 `.` 后小写（无 `.` 时整个文件名作 ext，源 `lastIndexOf` 返回 -1 → substring(0) 为整个文件名）；`pdf`→PDF；`html`/`htm`→HTML；`json`/`xml`→写 `temp_data_byte`→TEMPLATE；`txt`→TEXT；`png`/`jpg`/`jpeg`/`gif`/`bmp`/`tif`/`tiff`→IMAGE；`svg`→SVG；否则若 `is_registered_format(ext)` → TEMPLATE 写 `temp_data_byte`；否则 `PrintError::System(format!("不支持的文件类型: {ext}"))`；注意源 `loadFromFile` 对 pdf 等设置对应字段，对 json/xml 设置 `tempDataByte`）；否则按 `html_data`（`is_present`：非空串/非空字节）→HTML、`json_data`→TEMPLATE、`xml_data`→TEMPLATE、`pdf_data` 长度>0→PDF、`text_data`→TEXT、`image_data`→IMAGE、`svg_data`→SVG，最后默认 TEMPLATE（`labelTempData` 直传）。
    2. `check_params_by_source`：`check_route_params`；按来源：HTML 要求 `html_data` 非空（`PrintError::business(5000, "参数 htmlData 不能为空")`，源 `requirePresent` 用 `ResultCode.UNKNOWN=5000`）；TEMPLATE：`temp_data_byte` 为空时若 `json_data` 与 `xml_data` 均非空？源：`if (tempDataByte == null || length == 0) { if (!isPresent(jsonData) && !isPresent(xmlData)) checkLabelTempData(params); }` 然后 `checkPrintDatas(params)`；PDF 要求 `pdf_data` 非空（`参数 pdfData 不能为空`）；TEXT `参数 textData 不能为空`；IMAGE `参数 imageData 不能为空`；SVG `参数 svgData 不能为空`。
    3. `require_print_name`（AbstractPrintProvider：逻辑名→物理名映射；None → business(5000, `打印服务[{name}]未找到`)；回写物理名）。
    4. 模式：`print_mode = if present(print_mode) { print_mode } else { "sync" }`（`isPresent(String)` 非空串）；`callback_url = request.callback_url`（非空判定在分支处）。
    5. 主体包在 catch-all：`PrintError::Business` 直接透传；其它错误（System）源外层捕获 Exception → `PrintSystemException("打印服务异常:", e)`（消息按 P3a 规格 `打印服务异常:{cause}`？**核对**：源 `OptiLabelPrintProviderImpl.print` catch Exception → `throw new PrintSystemException("打印服务异常:", e)`，message 为 `"打印服务异常:"`；Rust 采用与 P3a 一致的 `打印服务异常:{cause}` 包装，登记 parity 或在测试按规格；实现需在报告中明确采用口径）。
    6. `prepare_template_source`：仅 TEMPLATE：`temp_data_byte` 非空跳过；`json_data` 非空 → `decode_inline_template`（`ContentCodec.decode_text` 为空 → `PrintError::System("模板内容为空")`，写 UTF-8 字节到 `temp_data_byte`）；`xml_data` 同理；否则 `temp_data_byte = label_temp_data`。
    7. 路由参数：`render_mode = if present(print_render_mode) { RenderMode::from_name } else { RenderMode::from_name(settings.default_render_mode) }`；`content_to_pdf = request.content_to_pdf.unwrap_or((source == TEMPLATE || source == HTML) && settings.default_content_to_pdf)`；`template_format = if present(template_format) { 值 } else if source == TEMPLATE { if present(json_data) { "json" } else { "xml" } } else { settings.default_template_format }`；`ctx = PdfPrintContext::new(settings.print_dpi as f32, Portrait, 1, request.text_to_outlines.unwrap_or(settings.default_text_to_outlines), request.embed_subset.unwrap_or(settings.default_embed_subset))`。
    8. `task_id = env.tasks.submit()`；调用 `enqueue_optilabel`（队列服务：`getUsedPrintService` 精确 `equals` 查 `lookup_print_services`；不存在 → `PrintError::System(format!("打印机服务不存在: {name}"))`（在队列提交前抛系统异常，被外层包装）；组装内容等错误为 System）；获得结果句柄。
    9. 模式分支：`callback_url` 非空（Some 且非空）→ 返回 `task_id`；否则 `print_mode` 忽略大小写等于 `async` → 返回 `task_id`；否则 `await_sync(handle, 60s)`：成功 → `"打印成功"`；失败 → `PrintError::business(5000, result_msg_or("打印失败"))`；超时 → `PrintError::business(5000, "打印超时")`；等待异常 → `PrintError::business(5000, format!("打印失败: {e}"))`。
  - 测试：移植 `OptiLabelPrintProviderImplTiffTest` 与 `OptiLabelPrintUtilsTest` 相关断言；覆盖内容来源优先级（filePath > html > json > xml > pdf > text > image > svg > labelTempData）、文件扩展名嗅探（含不支持文件类型/读取失败/未知扩展名注册格式）、各来源校验错误文案、`prepareTemplateSource`（Base64/明文/空模板）、`resolveRenderMode`/`resolveContentToPdf`/`resolveTemplateFormat` 默认与显式、`buildPrintContext`、三模式（同步成功/失败/超时；async 返回 taskId；callback 返回 taskId 并回调）、打印机不存在 `打印机服务不存在: {name}`、外层错误包装。

- [x] **Step 1: 写失败测试**。
- [x] **Step 2: 实现 `OptiLabelPrintProvider`**。
- [x] **Step 3: 全量检查后提交**：`feat(print): add optilabel print provider`。

**审查门：** 内容来源优先级与 `isPresent` 语义（空串/空字节）；扩展名提取与 `TemplateFormatRegistry` 回退；参数校验文案与错误码（5000/4001）；模式优先级（callback 优先于 async 优先于 sync）；同步超时文案；外层包装不吞业务异常；`print_mode` 空白串按源 `isPresent` 视为未传（空串）还是空白串？源 `isPresent(String)` 为 `!isEmpty()`（非 trim），空白串被视为存在 → `printMode=" "` 不等于 async → sync；对齐。

**风险：** 源 `resolveContentSource` 对 `filePath` 扩展名 `json`/`xml` 直接写 `tempDataByte` 而 `prepareTemplateSource` 跳过；`templateFormat` 推断在 filePath(json/xml) 时走默认 xml（源只看 `jsonData` 是否存在）；实现按源逐行核对。

---

### Task 8: 打印 REST 与 `/ws/print` 接口（`ol-server`）

**依赖：** Task 2（线协议/错误/ApiResult）、Task 4（任务事件）、Task 6/7（引擎入口）。

**Files:**
- Create: `crates/ol-server/src/print.rs`、`crates/ol-server/src/ws_print.rs`
- Modify: `crates/ol-server/src/lib.rs`、`state.rs`（合并路由与启动；`PrintApiState`）
- Modify: `crates/ol-server/Cargo.toml`（增加 `ol-print`、`ol-core` 已有）
- Test: `crates/ol-server/tests/print_api.rs`、`crates/ol-server/tests/print_ws_flow.rs`

**Interfaces:**
- `PrintApiState`（`Arc`）：
  ```rust
  pub trait PrintExecutor: Send + Sync {
      fn execute(&self, request: PrintRequest) -> Result<String, PrintError>;
      fn printer_names(&self) -> Vec<String>;
  }
  pub trait PrintTaskPort: Send + Sync {
      fn query(&self, task_id: &str) -> Option<PrintTaskResult>;
      fn subscribe(&self) -> tokio::sync::broadcast::Receiver<PrintTaskResult>;
  }
  pub trait PrintedMarker: Send + Sync {
      fn mark_printed(&self, ocr_no: &str);
  }
  pub struct PrintApiState { pub executor: Arc<dyn PrintExecutor>, pub tasks: Arc<dyn PrintTaskPort>, pub marker: Arc<dyn PrintedMarker>, pub now: Arc<dyn Fn() -> String + Send + Sync> /* currentTime 字符串 */ }
  ```
  （生产适配器在 `ol-app`：`PrintExecutor` 调 `PrintDispatcher::print`（需要 `&mut PrintRequest` 与 `PrintRuntime`）；`PrintTaskPort` 调 `PrintTaskManager`；`PrintedMarker` 调 `OcrLogService::mark_printed` 并 warn 失败；`now` 生成 Jackson Date 格式字符串。测试注入假实现。）
- REST（`ol-server::print::routes()`）：
  - `GET /api/print/connect-test` → `ApiResult::ok(ConnectTestResult { msg: "connect succeed", state: "y", current_time })`（HTTP 200）。
  - `POST /api/print/execute`：`Result<Json<Value>, JsonRejection>`；空 body/非 JSON：按规格「空 body → 500/50000」（`ApiResult::fail(BusinessCode::InternalError, "服务器内部错误")` + HTTP 500）？**核对**：源 `@RequestBody PrintRequest` 空 body 触发 `HttpMessageNotReadableException` → 全局 400/40002；规格 02 审核修订写「空 body → 500/50000」，以规格为准（并登记/核对 Java 实测；实现前用 Java 探针或源码确认，若与规格不符同步修订规格并在报告说明）。执行 `executor.execute(request)`：`Ok(result)` → 若 `request.is_sync_mode()` → `marker.mark_printed(ocr_no)`（仅非空 ocrNo；异常仅 warn）→ HTTP 200 `ApiResult::ok(result)`；`Err(PrintError::Business{code, message})` → HTTP 200 `ApiResult::fail_code(code, message)`；`Err(PrintError::System(detail))` → 记日志 → HTTP 500 `ApiResult::fail(BusinessCode::InternalError, "服务器内部错误")`。
  - `GET /api/print/printers` → `ApiResult::ok(Vec<String>)`。
  - `GET /api/print/tasks/{taskId}/status` → `tasks.query(taskId)`，None → `PrintTaskResult::missing()`；`ApiResult::ok(result)`。
  - 请求体上限：print 路由使用 `DefaultBodyLimit::max(MAX_REQUEST_BODY_BYTES)`（64 MiB）。
- WebSocket `/ws/print`：
  - 升级后不推送历史；每连接先 `tasks.subscribe()`；`tokio::select!` 接收文本消息与任务事件。
  - 入站：非 JSON/非对象/无 `action` 字段 → 静默忽略；`action` 非字符串 → 按无 action 忽略（源 `node.get("action").asText(null)` 对非文本可能返回字符串化值，核对后对齐）。
    - `connect-test` → 单发 `ApiResult::ok(ConnectTestResult)`。
    - `execute`：取 `data`；缺失/null → `ApiResult::fail(InvalidBody, "打印参数不能为空")`；解析为 `PrintRequest` 失败（类型不匹配/非对象）→ `ApiResult::fail(InvalidBody, "打印参数解析失败")`；成功 → 同 REST：`Ok(result)` → 同步模式 `mark_printed` → `ApiResult::ok(result)`；`PrintError::Business` → `ApiResult::fail_code(code, message)`；`PrintError::System` → 记日志 → `ApiResult::fail_code(5000, "打印服务异常")`。
    - `printers`：`Ok` → `ApiResult::ok(names)`；`Err`（端口异常）→ `ApiResult::fail(InternalError, "服务器内部错误")`。
    - `task-status`：`taskId = node.get("taskId")` 字符串（缺失/非字符串 → None）；query None → `PrintTaskResult::missing()`；`ApiResult::ok(result)`；异常兜底 `ApiResult::fail(InternalError, "服务器内部错误")`。
  - 广播：收到任务事件 → 序列化 `ApiResult::ok(PrintTaskResult)` 向所有在线连接发送；序列化失败 → 发送硬编码 `{"success":false,"code":5000,"message":"打印响应序列化失败","data":null}`。慢连接 `Lagged` 跳过并 warn；发送失败移除连接。
  - 序列化：`ApiResult::ok(PrintTaskResult)` 四字段 + `PrintTaskResult` 五字段（含 `null`）。
- 服务合并：`ol-server` 提供 `pub fn router_with_print(ocr: Arc<OcrApiState>, print: Arc<PrintApiState>) -> Router` 与 `pub fn start_with_print(port: u16, ocr: Arc<OcrApiState>, print: Arc<PrintApiState>) -> Result<OcrServerHandle, AppError>`（保留既有 `router`/`start` 给 OCR 专用测试/调用，或统一为 `ServerState`；现有 OCR 测试必须保持通过）。`ol-app` 在 Task 9 改用 `start_with_print`（无 print state 时保留 `start`）。
- 测试（`print_api.rs` 用 `tower::ServiceExt::oneshot` 或真实监听 + `reqwest`/`hyper`；`print_ws_flow.rs` 用 `tokio-tungstenite`，已有 dev-deps）：
  - REST 四端点成功与失败分支（connect-test JSON 字段/时间格式；execute 同步成功调用 mark_printed 一次、异步/callback 不调用、Business 透传 code/message、System → 500/50000、空 body 行为；printers；task status 存在/不存在；非 JSON/空 body 状态码）。
  - WS：四个 action 响应；非 JSON/无 action/未知 action 无回复；execute data 缺失/解析失败/成功/业务失败/系统失败；task-status 缺失/存在；任务 update 时所有连接收到广播；序列化失败硬编码（可用不可序列化假状态或直接测试辅助函数）；连接关闭清理。

- [x] **Step 1: 写失败测试**（先写契约测试；用假 executor/tasks 端口）。
- [x] **Step 2: 实现 REST/WS 与合并路由**。
- [x] **Step 3: 全量检查后提交**：`feat(server): add print rest and websocket endpoints`。

**审查门：** 双轨响应（REST 200 vs 500/50000；WS 5000 `打印服务异常`）；`markPrinted` 仅同步成功且仅非空 ocrNo、失败仅 warn；`task-status` 不存在结构（taskId null、FAIL、任务不存在、时间 0）；广播每次 update；硬编码序列化失败 JSON；非 JSON 忽略；请求体上限；不破坏既有 OCR 路由与测试；`/ws/print` 与 `/ws/ocr` 共存同一监听。

**风险：** `ApiResult` 序列化顺序与 `PrintTaskResult` null 字段；axum `JsonRejection` 对空 body 的状态码；WS 广播与单发并发（单连接发送串行化）；广播通道无订阅者；`start_with_print` 生命周期与关闭超时。

---

### Task 9: 应用装配、识别中心真实打印与停机（`ol-app`）

**依赖：** Task 1（`PrinterTplService`）、Task 2–8（引擎/接口/后端）。

**Files:**
- Create: `crates/ol-app/src/print_services.rs`（`PrintServices` 装配：配置→`PrintSettings`、`FontRegistry`、`WinPrinterLister`/`WinRawPrinterBackend`/`WinBitmapPrinterBackend`、`PrintTaskManager`、`PrintCallbackExecutor`、`PrintQueueService`、`PrintDispatcher`（五类 provider）、`PrintApiState` 适配器、`RealPrintPort`）
- Modify: `crates/ol-app/Cargo.toml`（`ol-print` 依赖）
- Modify: `crates/ol-app/src/context.rs`（`AppContext` 增加 `print_services: OnceLock<Arc<PrintServices>>`；`ensure_services` 装配并启动带 print 的 HTTP 服务）
- Modify: `crates/ol-app/src/ocr_services.rs`（`start_server` 接受可选 `Arc<PrintApiState>` 或改为由 `PrintServices` 提供；改用 `start_with_print`）
- Modify: `crates/ol-app/src/pages/ocr_match.rs`（`UnavailablePrintPort` → 真实 `PrintPort` 实现；校验引擎/内容/文件存在性；模板下拉用 `PrinterTpl` 显示 `名称（ENGINE_TYPE）`；构造 `PrintRequest`（OPTI_LABEL→`json_data`，其他→`temp_path`，`prt_tool_type=engine_type.code()`，`print_service_name`，`print_datas`，`ocr_no`）；成功后 `mark_printed`；失败 toast `打印失败: ...`）
- Modify: `crates/ol-app/src/context.rs` 中 `ConfigServices` 增加 `printer_tpl: Arc<PrinterTplService>`（供打印模板页与识别中心使用）
- Modify: `crates/ol-app/src/shutdown.rs`（停机：先停监控、再 `print_services.shutdown()` 停队列与在途任务（上限 5s）、再停 HTTP 服务（含 print WS）、WAL checkpoint；如可行关闭 `TaskRunner` 运行时（`shutdown_timeout`）——按 P-89 要求补 Runtime 关闭/队列停机；注意 `TaskRunner` 被 `Arc` 共享，关闭 API 需由 `AppContext` 持有或在 `main` 退出前调用，设计最小可行方案并测试不悬挂）
- Modify: `docs/parity/README.md`（P-37、P-38 关闭；P-62/P-89/P-97 更新；新差异登记）
- Test: `crates/ol-app/src/print_services.rs` 内联测试（配置转换、FontConfig 构造、装配冒烟）；`ocr_match.rs` 打印校验/请求构造/下拉显示测试；`shutdown.rs` 测试（打印队列停机被调用/不悬挂）；`context.rs` 测试（ensure_services 装配 print services）。

**Interfaces:**
- `PrintSettings`（`ol-print::engine::request`）：由 `ol_core::config::PrintConfig` 构造：`print_dpi: u32`、`default_render_mode`、`default_content_to_pdf`、`default_template_format`、`default_text_to_outlines`、`default_embed_subset`、`fonts_dir_path`（相对路径相对当前工作目录/数据目录按源 `user.dir` 语义：源 `fonts-dir-path` 相对 `user.dir`；Rust 默认 `data/fonts`，若为相对路径按当前工作目录解析，或当路径以 `data/` 开头且存在 data_dir 时相对 data_dir；实现需明确并在报告记录）、`user_dir: PathBuf`（`std::env::current_dir()`，PDF 输出目录 `user_dir/pdf/...`）、`pdfium_dir: Option<PathBuf>`（`data_dir/pdfium` 或 `user_dir/data/pdfium`，存在时用）。
- `PrintServices`：
  - `pub fn build(context: &AppContext, pool: &DbPool, config: &ol_core::config::PrintConfig) -> Result<Arc<PrintServices>, AppError>`（装配失败仅来自内部配置；字体发现不失败）。
  - 字段：`dispatcher: Arc<PrintDispatcher>`、`tasks: Arc<PrintTaskManager>`、`queue: Arc<PrintQueueService>`、`callback: Arc<PrintCallbackExecutor>`、`fonts: Arc<FontRegistry>`、`settings: Arc<PrintSettings>`、`api_state: Arc<PrintApiState>`。
  - `pub fn shutdown(&self)`（调用 `queue.shutdown(Duration::from_secs(5))`）。
  - `RealPrintPort` 实现 `ocr_match::PrintPort`：构造 `PrintRequest`（`prt_tool_type`、`print_service_name`、`print_datas`、`ocr_no`、OPTI_LABEL→`json_data=template_content`（字符串明文）否则 `temp_path=template_content`），`dispatcher.print(&mut request, &runtime)`，`PrintError` → `AppError`（Business → `AppError::Business(BusinessCode::BusinessError, message)`；System → `AppError::Internal(message)`，UI 显示 `error.to_string()`）；成功返回结果字符串；`mark_printed` 由 OCR 页面在成功且 ocrNo 非空时调用（与源一致；`OcrLogService::mark_printed` 已有）。
- 识别中心校验（对齐源 `OcrMatchView.onPrint`）：无打印机 → `请选择打印机`；无模板 → `请选择打印模板`；模板无引擎类型（`PrinterTpl` 总有 engine_type，但 DB 可能非法字符串 → `PrinterTpl` 加载时如何表示？repo 读取非法枚举值处理：`PrtToolType::from_name` None → 读取失败或保留 `Option<PrtToolType>`；为支持「模板未配置引擎类型」提示，`PrinterTpl.engine_type` 可用 `Option<PrtToolType>` 或 repo 映射为错误；实现选择：`PrinterTpl` 存 `Option<PrtToolType>` 并在页面检查 None → `打印模板未配置引擎类型，请在打印模板页修正`）；内容空 → `打印模板内容为空，请在打印模板页维护`；非 OPTI_LABEL 且模板内容非存在文件 → `打印模板文件不存在，请在打印模板页重新上传`；无任何字段输入非空 → `没有可打印的字段数据，请先识别或录入`。
  - 模板下拉显示 `format!("{}（{}）", name, engine_type.as_str())`（P-38）；保留原选中项按主键回找。
  - 打印成功 toast 返回结果（`打印成功` 或 taskId）；失败 toast `打印失败: {message}`。
- 服务启动：`ensure_services` 在 `build_ocr_services` 后构建 `PrintServices` 并写入 `context.print_services`；`ocr.start_server(port, Some(print.api_state.clone()))` 使用 `ol_server::start_with_print`。
- 停机：`shutdown(context)` 顺序：`watch_port.stop()` → `print_services.shutdown()`（队列停止/等待上限 5s）→ `ocr.shutdown_server()`（HTTP/WS 关闭，上限 5s）→ `checkpoint_wal`；Runtime 关闭：若 `TaskRunner` 提供 `shutdown`（`Runtime::shutdown_timeout` 需所有权；`TaskRunner` 可能为 `Arc` 被多处持有——最小方案：在 `exit_process` 的最后对安装的 `Arc<AppContext>` 检查 `Arc::try_unwrap`/`Weak` 后调用 `tasks.shutdown_timeout(Duration::from_secs(2))`，若仍有强引用则跳过并 warn；实现需保证不阻塞、不 panic、不影响正常退出）。
- 测试：`should_build_print_services_with_config`（`PrintConfig`→`PrintSettings`/`FontConfig`/dispatcher 5 provider 注册成功）；`should_map_print_error_to_app_error`；`should_build_real_print_request_for_optilabel_and_other_engines`；`should_validate_print_inputs_like_source`（各错误文案）；`should_display_template_name_with_engine_suffix`；`should_shutdown_print_queue_before_http`；`ensure_services` 集成测试（用临时 DB 装配并确认 `print_services` 填充、server 启动含 `/api/print/connect-test` 可访问——若端口 0 可读 handle.addr，验证后关闭）。

- [x] **Step 1: 写失败测试**（配置转换、请求构造、校验文案、装配/停机）。
- [x] **Step 2: 实现 `PrintServices` 与 `ocr_match` 接入、启动/停机改动**。
- [x] **Step 3: 全量检查后提交**：`feat(app): wire print services and real ocr match printing`。

**审查门：** 识别中心校验顺序与文案逐字（源 `onPrint` 顺序：打印机→模板→引擎→内容→文件存在→字段值）；下拉 `名称（ENGINE_TYPE）`；`PrintRequest` 字段映射（OPTI_LABEL jsonData、其他 tempPath、ocrNo）；成功 mark_printed 仅一次且失败不阻断成功提示；错误映射与 UI 显示；HTTP 服务同时提供 OCR 与 print 路由；停机顺序与超时；P-37/P-38 关闭记录；无 UI 线程阻塞（打印走后台任务 `tasks`，打印按钮禁用防重复）。

**风险：** `PrinterTpl` 加载非法引擎类型；`user_dir` 相对路径（测试工作目录）；`ensure_services` 并发/早退条件加入 print services；`shutdown` 从界面线程调用 `block_on` 与 print worker 等待的交互（避免在 tokio 运行时内 `block_on`）。

---

### Task 10: 打印模板列表页与弹窗（`ol-app` + Slint）

**依赖：** Task 1（`PrinterTplService`）、Task 9（`PrintServices` 测试打印）。

**Files:**
- Create: `crates/ol-app/src/pages/printer_tpl.rs`
- Create: `crates/ol-app/ui/pages/printer_tpl.slint`
- Modify: `crates/ol-app/src/pages/mod.rs`、`factory.rs`、`crates/ol-app/src/app.rs`（页面属性/回调如需要）、`crates/ol-app/ui/pages/shell.slint`（挂载页面）、`crates/ol-app/src/page_host.rs`（如需）
- Modify: `crates/ol-app/src/context.rs`（`ConfigServices` 增加 `printer_tpl`，或由 `PrintServices` 暴露）
- Modify: `docs/parity/README.md`（OPTI_LABEL 设计器占位临时差异；P4 关闭）
- Test: `crates/ol-app/src/pages/printer_tpl.rs` 内联测试（视图模型/校验/解析/文案）；GUI 冒烟（短时）

**Interfaces:**
- 列表视图（对齐源 `PrinterTplListView` + `PrinterTplView` 列表分支）：
  - Toolbar：`新增`、`删除`（无选中禁用）、`测试打印`（仅选 1 行启用）、Spacer。
  - 表格列：勾选（40px 三态）、`模板名称`、`引擎类型`、`纸张宽度(mm)`、`纸张高度(mm)`、`备注`、审计 4 列（创建人/创建时间/更新人/更新时间）；分页 10/20/50/100、默认 `updated_at DESC`、单列排序；空态、选中计数等复用既有 `table.rs`/分页表组件模式（参考 `label_tpl.rs`/`field.rs`）。
  - 行交互：双击=查看、右键「编辑」「复制」（对齐列表页统一交互）。
  - 引擎分流：OPTI_LABEL 行 → P3c 显示提示（`打印模板设计器将在后续版本提供`；对齐 P-17 先例，登记 parity；P4 接入设计器详情页）；其他引擎 → 文件弹窗。
  - 新增弹窗「新建模板」：引擎类型下拉（7 项，`PrtToolType` 枚举名）、模板名称、纸张宽度、纸张高度、模板文件（引擎≠OPTI_LABEL 显示；选择文件后复制到 `./data/templates/{原文件名}`（同名覆盖），失败 toast `上传失败: {msg}`）、备注（选填，最多 500 字符）。校验：未选引擎 `请选择引擎类型`；名称空 `模板名称不能为空`；宽高非数字 `纸张尺寸必须为数字`；非 OPTI_LABEL 未选文件 `请先选择文件`。提交：非 OPTI_LABEL 保存并 toast `模板保存成功`、刷新；OPTI_LABEL 显示设计器占位提示（不保存，P4 接管预填）。
  - 文件弹窗（VIEW/EDIT/COPY）：引擎只读、名称/宽高/备注可编辑（VIEW 只读）、文件选择（VIEW 禁用）；COPY 名称加 `（副本）` 且 id 清空；保存校验名称非空/已选文件；toast `模板保存成功`。
  - 删除：二次确认 `删除确认` / `确定要删除选中的 N 个打印模板吗?` / 危险按钮 `删除` / 横幅 `此操作不可恢复`；成功 toast `已删除 N 个打印模板`。
  - 测试打印弹窗 `测试打印 - {name}`：打印机下拉（本机打印机按名称排序）、打印数据 JSON 多行输入（提示 `打印数据 JSON 数组(可选)，如 [{"name":"test"}]`）；未选打印机 `请选择打印机`；空文本→空列表；JSON 解析失败 toast `打印数据 JSON 解析失败: {msg}` 并中止；提交构造 `PrintRequest`（引擎类型 code、打印机、`print_datas`、OPTI_LABEL→`json_data=template_content` 其他→`temp_path=template_content`）经 `PrintDispatcher` 后台执行；成功 toast `打印结果: {result}`；失败 toast `打印失败: {message}`。
  - 页面可缓存（`is_cacheable(PageId::PrinterTpl)` 已存在）；首次进入加载，切回刷新（源 `PrinterTplView.showList` 刷新列表）。
  - 文件选择用 `rfd`（ol-app 已有依赖）；路径复制逻辑用纯函数便于测试。
- 视图模型纯逻辑（无 Slint 依赖可单测）：`parse_print_datas(&str) -> Result<Vec<PrintData>, String>`（空/空白→空列表；解析为数组且元素均为对象；失败返回错误文案）；`template_display_name(&PrinterTpl)`；`validate_create_form(...)`/`validate_file_form(...)`；`copy_name(&str) -> String`（`{name}（副本）`）；`copy_template_file(source, templates_dir) -> Result<PathBuf, String>`（创建目录、复制覆盖）。
- 测试：上述纯逻辑单测 + 页面创建/导航注册测试（`factory::create` 返回 `Some`）+ 简短 GUI 冒烟（可选，若环境可运行；不得残留进程）。

- [x] **Step 1: 写失败测试**（纯逻辑 + 页面注册）。
- [x] **Step 2: 实现页面与 Slint UI**（复用现有控件/主题令牌/无障碍属性约定；焦点环/accessible-label 按 06 规格）。
- [x] **Step 3: 全量检查后提交**：`feat(app): add printer template list page and dialogs`。

**审查门：** 文案逐字（含全角标点）；表格列/工具栏/禁用联动；引擎分流（OPTI_LABEL 占位 vs 文件弹窗）；文件复制目录与同名覆盖；测试打印 JSON 解析与请求构造；分页/排序/刷新；主题令牌与无障碍；无 UI 线程阻塞；无 `unwrap`；不破坏既有页面测试。

**风险：** 大型页面文件（参考 `label_tpl.rs` 体量，保持模块职责清晰）；Slint 表格/弹窗组件复用方式；`rfd` 文件对话框在无桌面测试环境的行为（纯逻辑与文件复制分离测试）。

---

### Task 11: 打印机查询页（`ol-app` + Slint）

**依赖：** Task 9（`PrinterLister` 装配；发现服务 P5 未接入）。

**Files:**
- Create: `crates/ol-app/src/pages/printer_query.rs`
- Create: `crates/ol-app/ui/pages/printer_query.slint`
- Modify: `crates/ol-app/src/pages/mod.rs`、`factory.rs`、`app.rs`、`ui/pages/shell.slint`
- Test: `crates/ol-app/src/pages/printer_query.rs` 内联测试

**Interfaces:**
- 对齐源 `PrinterQueryView`：
  - Toolbar：`刷新`（ACCENT）。
  - 上表「本机打印机」单列 `本机打印机名称`，本机打印机名称按字典序排序（源 `sorted()`）；占位 `未发现本机打印机`。
  - 下表「远程打印机」列 `客户端名称`、`IP 地址`、`端口`、`打印机列表`；占位 `发现模块未启用或无远程打印机`。
  - 进入页面时加载一次（源首次加入场景加载；Rust 在 `activate`/首次进入时加载并允许刷新）。
  - 刷新：本机从 `PrinterLister::list_printer_names()` 取并排序；远程从发现服务端口取（P5 前无发现服务 → 视为未启用）：远程为空且发现未启用 → info toast `已刷新: 本机 {N} 台(远程发现未启用)`；若发现服务可用（P5 注入）→ success toast `已刷新: 本机 {N} 台,远程 {M} 台`。定义一个 `DiscoveryPeersPort`（默认 `Disabled` 返回 None）供 P5 替换，避免后续重构。
  - 纯逻辑函数：`sort_local_printers(Vec<String>) -> Vec<String>`；`build_refresh_summary(local_count, remote: Option<usize>) -> (ToastKind, String)`；远程表格行构造（`PeerInfo` 模型可先在 P5 引入；P3c 用最小 `RemotePrinterRow { client_name, ip, port, printers }` 占位并在 P5 映射 `PeerInfo`）。
- 测试：排序、摘要文案（启用/未启用）、空态、页面工厂注册。

- [x] **Step 1: 写失败测试**。
- [x] **Step 2: 实现页面与 Slint UI**。
- [x] **Step 3: 全量检查后提交**：`feat(app): add printer query page`。

**审查门：** 列名/占位/文案逐字；本机排序；远程占位与提示；刷新不阻塞 UI；主题/无障碍；工厂注册。

**风险：** 发现服务 P5 前接口占位；`PrinterLister` 失败返回空列表语义。

---

### Task 12: P3c 验收、parity 与文档收尾

**依赖：** Task 1–11。

**Files:**
- Modify: `docs/parity/README.md`（更新 P-37、P-38、P-62、P-67、P-78、P-80、P-89、P-97；新增 P-124 起的 P3c 差异；表头编号说明更新为「P3c 已登记 P-124～P-1xx，后续从 P-1xx+1 起续写」）
- Modify: `docs/build-notes.md`（P3c 验收记录、Java 线协议夹具生成方法、GDI 冒烟环境变量与虚拟打印机说明、测试计数）
- Modify: `docs/specs/03-print-domain.md` / `docs/specs/02-ui-data-contracts.md`（若实测与规格偏差，修订并记录）
- Modify: `docs/superpowers/plans/2026-12-26-p3c-print-engine-plan.md`（勾选与状态）
- Test: `crates/ol-print/tests/p3c_acceptance.rs`（端到端：模板 → `printByTemplate` 生成 PDF 文件 → 假 GDI 后端捕获页/份数；REST/WS 契约由 Task 8 覆盖；`ol-app` 装配由 Task 9 覆盖）；`scripts/gen-p3c-goldens.ps1 -Verify`（若建立）

**Interfaces:**
- 验收内容：
  - 端到端打印链：构造含文本/条码/表格的 `PrintPanel` → `PrintDispatcher`（OPTI_LABEL）→ 队列 → `printByTemplate` 生成 `%TEMP%` 下 PDF 文件（校验可被 `lopdf`/printpdf 解析、页数/尺寸）→ 假位图后端收到预期页数×份数；再以 `PrinterTpl` + `PrinterTplService` 路径测试打印（非 OPTI_LABEL ZPL 模板走指令 Provider 捕获 RAW 帧）。
  - 可选真实 GDI 冒烟：设置 `OL_PRINT_GDI_SMOKE=1` 且存在 `Microsoft Print to PDF` 时打印到 `%TEMP%` 输出文件（若驱动不支持 `lpszOutput` 则记录跳过原因）；脚本/说明写入 build-notes。
  - 全量命令：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`、`cargo build --workspace`；记录 passed/failed/ignored 计数。
  - 源项目只读复核：`git -C E:/projects/opti-label status --porcelain` 前后一致；`%TEMP%` 清理。
  - parity 清单（至少）：GDI 位图替代 Java2D/PDFBox 矢量直送（VECTOR/VECTOR_DRAW 统一光栅化）；打印队列并发模型（per-printer FIFO worker vs ThreadPoolExecutor 10/15/200/CallerRuns）；`requestTimeZone` 字符串形态 vs Java TimeZone 对象（`$P{requestTimeZone}` 输出不同；Date/Time 内置变量默认时区一致）；Date 规范化（P-62 关闭说明）；ingress 大小/YAML 别名上限；HTML 打印依赖 `HtmlRenderer` 端口（P3c 返回系统错误，P5 接入）；OPTI_LABEL 设计器入口占位（P4 接入）；`PrintConvert` 扩展为空；指令 Provider 外层错误消息口径（`打印服务异常:{cause}` 按 P3a 规格）；TIFF→PNG 与文档投递 datatype（RAW/PDF/POSTSCRIPT/PCL/TEXT/HTML/PNG/JPEG/GIF）；`printByTemplate` 位图打印替代 PDFBox `PdfPageableI`（方向/缩放差异）；字体/光栅像素差异沿用 P-118；PDF 生成沿用 P-119；回调 HTTP 客户端差异（reqwest vs RestTemplate，超时一致）；OPTI_LABEL 同步等待超时实现（任务继续）；模板解码回退 XML（未注册格式）与 P-80；`user.dir` 语义；任务过期惰性清理。
  - 文档记录 Java 探针命令与 fixtures SHA256；`docs/build-notes.md` 追加 P3c 验证节。
- 验收命令：
  ```bash
  cargo fmt --all -- --check
  cargo clippy --workspace --all-targets -- -D warnings
  cargo test --workspace
  cargo build --workspace
  git diff --exit-code -- crates/ol-print/tests/fixtures/wire
  ```

- [x] **Step 1: 编写端到端验收测试并跑通**。
- [x] **Step 2: 全量验证并记录输出/耗时/跳过原因**。
- [x] **Step 3: 更新 parity/build-notes/规格并提交**：`docs(print): record p3c parity and verification`。

**审查门：** 全阶段终审；无 Must-Fix 遗留；parity 无漏记且编号连续（从 P-124）；P-37/P-38 等已关闭项状态正确；验收证据可复现；源项目只读；无 `unwrap/expect/panic`；无 `Co-Authored-By`。

**风险：** 真实虚拟打印机不可用/弹窗导致冒烟无法自动化（以假后端 + 可选 gated 冒烟为准并记录）；PDF 解析校验依赖；测试时长（打印队列等待）。

---

## 任务依赖与执行顺序

```
Task 1 (ol-core 打印模板)
Task 2 (线协议/错误/时区)
  ├─ Task 3 (策略 + GDI 后端)
  │    └─ Task 5 (队列 + printByTemplate)
  ├─ Task 4 (任务管理/回调)
  │    └─ Task 5
  ├─ Task 6 (dispatcher + 指令 Provider)
  └─ Task 7 (OPTI_LABEL Provider，依赖 3/4/5)
Task 8 (REST/WS，依赖 2/4/6/7 接口)
Task 9 (app 装配/识别中心/停机，依赖 1–8)
  ├─ Task 10 (打印模板列表页，依赖 1/9)
  └─ Task 11 (打印机查询页，依赖 9)
Task 12 (验收/parity/docs，依赖 1–11)
```

- 串行关键路径：1 → 2 → 3 → 4 → 5 → 6 → 7 → 8 → 9 → 10/11 → 12。
- 每个任务结束跑全量 `fmt/clippy/test workspace`；任务内先跑目标测试快速迭代。任务失败即停止后续批次并修复。

## SDD 工作区约定（`.superpowers/sdd/`）

- 本次计划工作区：`.superpowers/sdd/2026-12-26-p3c-print-engine-plan/`（`.superpowers/sdd/.gitignore` 为 `*`，全部不入库）。
- 文件：`progress.md`（任务/实现者/状态/提交号/测试摘要/审查结论/阻塞项/裁决）、`task-XX-brief.md`、`task-XX-report.md`、`review-*.diff`。
- 流程：实现者完成任务 → 写报告 → 控制者生成审查包并分派独立审查者 → 必须修复项修复并回归 → 复审通过后回写 `progress.md` 并继续（提交只含仓库代码/文档/fixtures，不含 `.superpowers/sdd`）。

## 预检裁决（控制者）

1. **GDI FFI 归属**：设计文档把 Windows 打印列在 `ol-print`，但项目约束只允许 `ol-app::winspool` 模块级 `unsafe`；裁决：`ol-print` 定义 `BitmapPrinterBackend`/`DocPrinterBackend` 端口，FFI 实现放 `ol-app::winspool`。
2. **OPTI_LABEL 设计器入口**：P3c 列表页对 OPTI_LABEL 行只给占位提示（登记临时 parity），设计器详情与打印/预览弹窗由 P4 交付（复用 P3b `render_preview`）。
3. **HTML 来源**：WebView2 HTML→PDF/自绘属于 P5；P3c 定义 `HtmlRenderer` 端口并默认返回系统错误，P5 注入实现并关闭 parity。
4. **队列并发模型**：以 per-printer FIFO 串行 worker（跨打印机并行、容量 200、最多 100 打印机、空闲回收）替代 Java 线程池 10/15/200/CallerRuns；可观察语义（同打印机串行 FIFO、跨打印机并行、任务状态与回调）一致，内部模型登记 parity。
5. **`requestTimeZone` 与 Date 规范化**：Rust `PrintData` 为 JSON 值，`PrintDispatcher` 每行写入 `requestTimeZone` 字符串（`UTC±HH:MM`）；规范日期字符串不重解析；`$P{requestTimeZone}` 输出与源 `TimeZone.toString()` 不同，登记 parity；P-62/P-97 据此关闭。
6. **ingress 上限**：模板 10 MiB、内容 50 MiB、请求体 64 MiB、YAML 别名 >50 拒绝（复用解码器预检）；新行为登记 parity（P-80 要求入口限制）。
7. **HTML 错误文案**：P3c 占位错误为 `HTML 渲染尚未接入`（System），P5 实现后恢复源文案 `HTML 内容为空`/`HTML 渲染 PDF 失败`。
8. **文档收尾**：P3c parity 从 P-124 起编号；每个任务可即时登记其引入的差异，Task 12 统一核对连续性与状态。

## Self-Review（计划自查）

- **规格覆盖**：§1 PrintRequest/内容来源/三模式 → Task 2/7；§2 Dispatcher/逻辑名/指令 Provider/OPTI_LABEL 队列/任务/回调 → Task 4/5/6/7；§5 printByTemplate/字体 → Task 5（复用 P3b）；§7 策略矩阵/重试/文档投递/GDI → Task 3/5；§10 REST/WS → Task 8；§B 打印模板列表/打印机查询/识别中心打印 → Task 9/10/11；P-37/P-38/P-62/P-67/P-78/P-80/P-89/P-97 → Task 2/5/6/9/12。
- **类型一致性**：`PrintError`/`PrintRequest`/`RenderMode`/`ContentSource`（Task 2）→ 3/4/5/6/7/8/9；`BitmapPrinterBackend`/`DocPrinterBackend`/`PrinterCatalog`（Task 3）→ 5/6/9；`PrintTaskManager`/`PrintTaskResult`（Task 4）→ 5/8；`PrintQueueService`/`PrintJob`（Task 5）→ 7；`PrintProvider`/`PrintRuntime`/`PrintDispatcher`（Task 6）→ 7/9；`PrintApiState`（Task 8）→ 9；`PrintServices`/`RealPrintPort`（Task 9）→ 10/11。
- **命令可执行性**：全部单测可离线；真实 GDI/HTTP 回调测试 gated 或使用本地假服务；Java 探针只写 `%TEMP%`。
- **关键事实已核实**：源 `PrintDispatcher`/`AbstractPrintProvider`/`InstructionPrintUtil`/四指令 Provider/`OptiLabelPrintProviderImpl`/`OptiLabelPrintUtils`/`PrintQueue`/`PrintTaskManager`/`PrintCallbackExecutor`/`PrintController`/`PrintWebSocketHandler`/`RenderStrategyResolver`/各策略/`PrinterTplService`/`PrinterTplListView`/`PrinterQueryView`/`OcrMatchView.onPrint`/`ContentCodec`/`AutoPrintUtil`/`GlobalExceptionHandler` 已读；P3b `ol-print` API（`build_plan_legacy`/`build_plan_graphics`/`render_plan`/`render_pdf`/`rasterize_pdf`/`rasterize_svg`/`render_preview`/`FontRegistry`）与 `ol-core::print::dispatch` 已核对。
- **风险/待确认**：无阻塞性待确认；新依赖 `reqwest 0.13` 与 `windows Win32_Graphics_Gdi` 在 Task 3/4 首建时验证，若 API/特性差异按编译结果调整并在报告记录。
