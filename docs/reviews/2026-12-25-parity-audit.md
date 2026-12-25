# 功能对齐审计报告（2026-12-25）

> 范围：`E:\projects\opti-label-slint` 相对 Java 源项目 `E:\projects\opti-label`（只读）的 P0–P3a 已实现功能，并盘点 P3b–P5 未实现缺口。
> 方法：6 个分域只读审计（基础/授权/数据、配置域、OCR、P3a 打印、UI 壳与启动流、功能缺口与依赖），逐模块对照 Java 源码、规格与 `docs/parity/README.md`；同时执行全量构建验证。
> 结论口径：**对齐**（行为与源一致或有等价实现）、**基本对齐**（主链路一致，存在已登记或低风险差异）、**部分对齐**（关键分支/交互仍不一致）、**未实现**。

---

## 1. 总体结论

**已实现范围的“核心业务逻辑”对齐度较高，但尚不能称为完整重构对齐。**

- **强项**：授权/加密/指纹、OCR 规则引擎、P3a 打印指令域的实现精度高。P3a 的 201 个 Golden 均由源 Java 编译产物实测生成，四类指令输出逐字节一致；P2 的 Paddle/OneOCR 真实引擎 4 项端到端测试本机实跑通过。
- **不足以判定“效果完全对齐”的原因**：
  1. **产品链路不完整**：P3b 渲染/PDF/预览、P3c 打印调度/队列/GDI、P4 设计器、P5 COM/HTML→PDF/设备发现/从图生成工作台均未实现。识别中心打印仍为 `UnavailablePrintPort`（提示「打印模块尚未接入」），打印模板与打印机查询两页无控制器（显示「页面施工中」）。
  2. **启动与退出链路有规格级偏差**：启动判定与 SQLCipher/迁移/HTTP 服务装配在 UI 线程同步执行，违反「先显示再异步判定」；退出走 `process::exit`，未停止监控/HTTP/任务并关闭连接池。
  3. **数据层存在未登记语义差异**：内置目标字段只在首次迁移时播种（源每次启动补齐）；`system_config` 审计人恒为 `system`（源/规格为当前登录用户）；SQLite 未实现源 `VARCHAR(n)` 长度约束。
  4. **仍有未关闭的兼容差异**：P-11 的 Java 正则行终止符语义在 P2 结束后仍未解决，parity 状态过期；OCR 内部异常在 REST 上由源 500 变为 200+原始内部错误。
  5. **测试强度不均衡**：P3a 有 Java 字节 Golden，但存在夹具字段名错误导致的分支未覆盖；P2 无 Java 差分 Golden，真实引擎测试只断言非空行/落库；P1 Excel 导出无 Java Golden。

### 分域矩阵

| 域 | 结论 | 一句话依据 |
|---|---|---|
| P0 授权/加密/指纹 | 基本对齐 | 验签、GCM/旧 ECB、试用/回拨/到期状态机与 Java Golden 一致；指纹为 WMI 近似 OSHI，缺同机差分自动化 |
| P0 数据库/迁移 | 部分对齐 | 表、唯一约束、外键、种子结构等价；长度约束、内置字段重播、审计人不等价 |
| P0 登录/用户/配置/日志/单实例 | 基本对齐 | 密码/角色/管理员保护一致；BCrypt 代价、配置容错与端口来源有低风险差异 |
| P1 配置域 CRUD/校验/导入 | 基本对齐 | 列表分页/排序/关键词、表单校验、导入原子性主链路一致；少量交互与边界差异未登记 |
| P1 Excel 导出 | 部分对齐 | 读取有 HSSF 夹具；导出仅 Rust 自测，无 Java Golden |
| P2 OCR 规则引擎 | 对齐 | UTF-16 n-gram、锚点、块聚类、双轨打分、二维码净化逐项移植，Fuzzy 哈希与 Java 测试同值；P-11 正则换行仍残留 |
| P2 OCR 管线/引擎/监控 | 基本对齐 | 真实 Paddle/OneOCR 端到端本机通过；OneOCR 缺失组件逐次探测、内部异常契约、时区/登出生命周期有差异 |
| P2 REST/WS/识别页 | 基本对齐 | 契约、16 字段、错误码、打印数据键/别名一致；内部异常 200 与打印占位为主要差异 |
| P3a 打印模型/解码/绑定/分页/四语言指令 | 对齐（指令域） | 201 Golden 来自 Java 实测，逐字节一致；部分分支 Golden 未真正覆盖 |
| P3a Winspool RAW/枚举 | 基本对齐 | 枚举/RAW/错误路径有实现与测试；无实体打印机，真机发送未验证 |
| UI 壳/启动流/导航/会话 | 部分对齐 | 状态机、权限、窗口关闭三态主体一致；异步启动、退出清理、初始焦点、倒计时、主题交互、可访问性不符规格 |
| P3b 渲染/PDF/预览 | 未实现 | 只有计划文件；无 `ol-print`/字体/布局/光栅代码 |
| P3c 打印调度/队列/GDI/REST-WS 打印/页面 | 未实现 | 无 Dispatcher/队列/Provider；两页占位；识别中心打印不可用 |
| P4 设计器 | 未实现 | 无画布/属性/图层/数据面板/快捷键实现 |
| P5 COM/HTML→PDF/设备发现/规则工作台 | 未实现 | 仅配置解析与占位弹窗 |

**产品可用性判断**：识别中心、模板/供应商/物料/字段/用户/系统配置/日志、OCR HTTP/WS 可用；**“OCR→打印”与设计器链路当前不可用**。因此当前版本适合作为 P3a 阶段验收版，不是可交付的完整替代品。

---

## 2. 验证记录

环境：`cargo 1.101.0`、`rustc 1.101.0`；SQLCipher/ocr-rs 构建使用便携 cmake/nasm、Strawberry Perl、`LIBCLANG_PATH`（见 `docs/build-notes.md`）。

首次执行 clippy/test 因未设置 `LIBCLANG_PATH` 在 `ocr-rs` 的 bindgen 处失败；补齐环境后重跑：

| 命令 | 结果 |
|---|---|
| `cargo fmt --all --check` | 通过 |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过（exit 0） |
| `cargo test --workspace --no-fail-fast` | **752 passed / 0 failed / 9 ignored** |
| `cargo test -p ol-ocr --test real_engine_flow -- --ignored --nocapture` | **4 passed**（Paddle 9 行、OneOCR 30 行，均走完整管线落库） |
| `cargo test -p ol-core fingerprint::tests::should_collect_fingerprint_on_windows -- --ignored` | **1 passed** |

9 项默认忽略：6 项真实 OCR 相关（4 项端到端 + 2 项引擎单测）、1 项真实指纹、1 项真实打印机 RAW、1 项文档测试。真实打印机因本机无硬件未验证；真实 OCR（端到端 4 项）与指纹已补跑通过。

---

## 3. 主要未登记差异与缺陷

以下均为“代码/规格静态比对确认”，按影响排序；带 file:line 便于复核。

### 3.1 重要

1. **启动判定与服务装配阻塞 UI 线程**
   - `crates/ol-app/src/main.rs:118-124` 在 50ms 单次定时器里调用 `controller.start()`；`crates/ol-app/src/pages/mod.rs:180-194` 同步执行 `database_ready`/`enter_authenticated_startup`，随后 `context.rs:294-364` 同步打开 SQLCipher、跑迁移、装配 OCR 服务并启动 HTTP。
   - 规格 `docs/specs/02-ui-data-contracts.md:118` 要求「LoadingView 先显示再异步判定」；源 `StartupFlow.java:82-132` 使用后台 executor。当前实现会让加载页在首屏后卡顿，数据库越大、首次迁移越明显。
   - 未登记 parity，也无针对 UI 线程阻塞的测试。

2. **退出未做统一停机**
   - `crates/ol-app/src/app.rs:326-332` 的 `exit_now()` 直接 `process::exit(0)`；托盘退出 `main.rs:185-188`、退出确认均走此路径。注释也承认「接入监控、任务队列与后台服务后补充」。
   - 源 `OptiLabelApp.java:808-825` 关闭 Spring、监控、线程池并做 H2/持久化收尾。当前监控线程、axum 服务、SQLCipher 连接池、日志缓冲均未有序关闭，可能丢失尾部日志/未完成事件，WAL 只能依赖下次打开恢复。
   - 未登记 parity，无退出集成测试。

3. **内置目标字段只在首次迁移播种**
   - `crates/ol-core/src/db/migrations.rs:187-241` 仅在 `run_migrations` 首次应用 v1 时调用 `seed_fields`；迁移已是最新时直接返回。
   - 源 `OcrLabelFieldInitializer.java:33-50` 每次启动按 `fieldCode` 补齐 6 个内置字段，已存在则跳过。用户删除未被规则引用的内置字段后，Java 重启恢复，Rust 永久缺失，影响识别字段下拉与规则配置。
   - 未登记 parity；现有测试只覆盖新库首次播种。

4. **`system_config` 审计人恒为 `system`**
   - `crates/ol-core/src/db/repo_system_config.rs:46-52` 新增/更新均写 `'system'`。
   - 规格 `docs/specs/02-ui-data-contracts.md:35` 要求当前 `UserSession` 用户名，未登录回退 `system`；源 `AuditorConfig.java` 由 JPA 审计自动填充当前用户。系统配置写入产生错误的创建人/更新人，数据库查询页可直接看到。
   - 未登记 parity。

5. **缺少源 `VARCHAR(n)` 长度约束**
   - 规格 `docs/specs/02-ui-data-contracts.md:43-53` 明确 username 50、模板 code 50/name 200、image_path 500、备注 500 等；Rust 迁移全部使用 `TEXT`，服务层也未做长度校验（如 `crates/ol-core/src/db/migrations.rs:22-134`）。
   - Java/H2 会拒绝超长值，Rust 静默入库。超长数据会影响后续导入/迁移与显示，且破坏与源库的数据契约。
   - 未登记 parity。

6. **P-11 正则行终止符语义仍未解决，状态过期**
   - `crates/ol-core/src/javacompat/regex.rs:125-129` 仅设置 `utf(true)`，未设置 PCRE2 newline；pcre2 默认 `LF`。Java `Pattern` 默认 `.` 不匹配 CR/CRLF/NEL/U+2028/U+2029，`$` 可在这些终止符前匹配；两侧在含 CR/U+2028 的 OCR 文本上可能给出不同匹配结果。
   - 现有测试仅覆盖尾部 `\n`（同文件 688）；parity P-11 仍写「待 P2 评估」，而 P2 已收尾。未解决，应改为待修复/待签收。

7. **OCR 内部异常契约改变且泄露内部文案**
   - `crates/ol-ocr/src/pipeline.rs:712-725` 将 `match_templates` 的模板/DB 异常转成失败结果并经 REST 返回 HTTP 200（`error.to_string()` 原样回传）。
   - 源 `OcrService.java` 的 `matchTemplates` 不捕获该类异常，`OcrController.java:58-65` 也不捕获，最终由全局异常处理返回 500/统一文案。Rust 的方案把内部错误变成正常业务失败响应，调用方按契约无法区分「识别失败」与「服务内部故障」。
   - 未登记 parity。

8. **P3b 前置缺口：缺少 `PrintAttributeDefaults.normalize` 等价实现**
   - 源 `PrintAttributeDefaults.java:71-111` 对缺省打印属性做「画布纸张 → 面板纸 → 兜底 60×50」回退，被 `CreatePdfUtil.java:465` 与 `MyPrintTask.java:96` 调用。
   - Rust 只保留 `Option` 字段与零值取值（`print/model.rs:38-63`），P3b 计划 `2026-12-25-p3b-render-pdf-plan.md` 直接以 `print_paper_width * K` 计算页尺寸，未安排 normalize。旧模板缺字段会得到 0 或错误页尺寸，而不是源回退值。
   - 属 P3b 开工前必须补齐的接口，否则渲染 Golden 会从错误前提开始。

9. **P3a 部分 Golden 分支实际未覆盖**
   - `crates/ol-core/tests/fixtures/print/cases/instruction/zpl/table_head_fix_hidden.json` 使用 `table_head_fix`、`first_page_table_head_hidden`，`table_paging.json` 使用 `table_not_print_height`；两侧模型均按 camelCase 解码并忽略未知键，因此这些值从未生效。用例名「table_head_fix_hidden」名不副实。
   - 表头固定/首页隐藏/不打印高度三组指令分支目前只有 Rust 单测，无 Java Golden 对拍。P-70 所称「四语言对拍兜底」也只覆盖 scale=1、零边距、整数 mm 的用例。
   - 应修正夹具为 camelCase 并重生成 Golden，再补对应断言。

10. **退出确认按钮顺序与默认语义不符规格，存在误退风险**
    - `crates/ol-app/ui/app.slint:234-253` 为「取消」在左、「退出」在右；仅 Esc 绑定取消。规格 `docs/specs/02-ui-data-contracts.md:113` 与源 `MessageDialog.java:106-123` 要求危险按钮在左、取消在右、取消为默认按钮且回车恒取消。
    - 当前若键盘焦点移到「退出」后按 Enter，会直接退出；与「防误触」设计目标相反。未登记 parity。

### 3.2 次要（择要）

- **登录体验**：`crates/ol-app/src/pages/login.rs:122-135` 进入登录页不清空用户名；`login.rs:144-165` 认证前不 `trim` 用户名，源 `LoginView.java:291-295` 会 `trim`、每次新建空用户名。带前后空格或登出后残留用户名会造成不必要的登录失败/误解。
- **启动页倒计时缺失**：源登录页/许可证页标题栏显示试用或授权到期倒计时（`OptiLabelApp.java:659-685`）；Rust 的倒计时只在主界面 HeaderBar（`ui/app.slint:608-610`），启动页 TitleBar 无该属性。
- **启动错误落点不同**：Rust 进入 `PAGE_STARTUP_ERROR`（`pages/mod.rs:369-376`）；规格要求错误弹窗后回许可证激活，源 `StartupFlow.java:85-100` 即此行为。错误页可能让用户停留在无恢复路径的页面。
- **无启用管理员进入修复页**：这是 `CLAUDE.md` 明确的设计新增，但未在 parity 登记，且与源「仍进登录页」不同；应在台账中单列，避免后续误判回归。
- **启动页无初始焦点**：`ui/pages/login.slint:29-40`、`db_setup.slint` 未设置初始焦点；源 `LoginView.java:171-179`、`DatabaseSetupView.java:180-186` 会聚焦首个输入框。Ctrl+F1 隐藏入口在首次点击前可能不生效。
- **主题交互与规格不符**：`ui/pages/shell.slint:482-495` 需点「应用」才切换；规格与源 `ThemeDialog.java:76-80` 为点击缩略图即切换、Esc 丢弃。另 Inter 字体未打包、`Theme` 缺 spacing、`#ffffff/#000000` 硬编码、缩放无入口（`theme.rs:20,112,338`）。
- **可访问性缺口**：`ui/widgets/title_bar.slint:7-40` 窗口控制按钮无 FocusScope/`accessible-action-default`；`ui/pages/shell.slint:99-119,363-373,558-568` 搜索/主题/诊断弹窗无焦点圈闭，焦点可逃到遮罩后页面，违反 `docs/specs/06-ui-capabilities.md` 的对话框焦点陷阱要求。
- **许可证页错误位置**：`ui/pages/license.slint:95-111` 错误文案在按钮上方；源 `LicenseActivationView.java:141-143,185-187` 在按钮之后。parity P-10 声称「首屏文案顺序按源保留」，与实际不符。
- **DB 初始化反馈**：规格要求成功 toast、1 秒后进登录；Rust 使用页内文字（`db_setup.slint:174-185`、`db_setup.rs:322-361`）。登录/DB 表单校验也用汇总文字而非字段级红框。
- **OneOCR 缺失组件逐次探测**：`ol-ocr/src/engine/oneocr.rs:228-240` 只缓存非空探测结果；未安装时每次识别可能重跑 PowerShell（最长 10s）。源 `OneOcrEngine.java:116,430-431` 连空结果一起缓存。P-46 已描述机制，但未给出该性能后果。
- **登出停监控**：`shell.rs:1090-1104` 登出即异步停目录监控；源仅在授权到期时停（`OptiLabelApp.java:640-647,700`）。P-24 未点明这一连续性差异。
- **OCR `@date` 时区**：`ocr_services.rs:425-427` 用启动时固定偏移；源 `ZoneId.systemDefault()` 随 DST 变化。跨夏令时切换的长时间运行进程可能差一小时。
- **`matchedData` 显式 null 列表**：`model/ocr.rs:304-374` 对 `fields`/`mtrlMatches` 的显式 null 整体解析失败并清空；源 `OcrResult.java:231-234` 归一为空列表。P-56 只覆盖模板模型。
- **Excel 空白判定口径**：源导入器先 `StringUtils.strip(BLANK_CHARS)`（含 NBSP、全角空格）再判空（`OcrLabelSupImporter.java:72,274`）；Rust 用 `java_is_blank`（`excel/sup.rs:88-105`）。NBSP/U+2000 等边界会出现「源视为空、Rust 视为有值」或反向差异。
- **数据库查询页细节**：表过滤、类型不拼长度、按名排序已在规格 02 顶部定义，但 P-06 未载；单元格右键会改变选中（P-27 只覆盖表项）；长文本省略而非源折行。
- **参考图不存在提示级别**：源 `OcrLabelTplListView.java:253-256` 用 Error；Rust `pages/label_tpl.rs:1695-1699,2392-2398` 用 Warning。
- **`requestTimeZone` 未消费**：`print/data.rs:129-144,291-300` 未使用请求时区；默认时区无差异，非默认时区或 `$P{requestTimeZone}` 会不同（P3c 范围，parity 未登记）。
- **JSON/YAML 列表 null 元素**：Java 接受列表中的 null 元素，Rust 的 serde 转换整篇拒绝（`print/model.rs:109-115` 等），低概率但属未登记差异。
- **P-69 描述不准确**：源表格行 `null` 时保留 `$T{...}` 原文，Rust 归一空行后清空；受影响的是四语言指令输出。应按实际差异修订条目。
- **P-55/P-68 前提不成立**：`preValue` 为 `NaN/Infinity/1e39` 时源 `BigDecimalUtil` 会抛异常中止，Rust 继续输出异常坐标；现条目把它描述为「回退」，需修订。
- **P-72 度量/符号差异**：颜色长度按 UTF-16 还是 chars、7 位串 `+/-` 符号处理未覆盖。
- **P-61 `extProps` 顺序**：`BTreeMap` 改变了键序；P-61 只描述 `$P{}` 交叉占位符的 Map 顺序。
- **OCR HTTP 服务继承性安全暴露（P-54）**：`ol-server/src/state.rs:285-292` 绑定 `0.0.0.0` 且无鉴权，`/api/ocr/recognize` 接受任意本地可读图片路径；与源 Spring 应用同构，但属于需要 P6 明确签收的风险。若交付环境不可信，建议改为回环绑定或加 token。

---

## 4. parity 台账核验

当前 82 条：75 条「待 P6 签收」、2 条已签收（设计）、2 条已签收（用户决策）、1 条「待评估」（P-09）、1 条仍「待 P2 评估」（P-11）、1 条状态说明（P-08）。

**需修订的条目：**

| 条目 | 问题 |
|---|---|
| P-08 | 「已由 rxing 网格兜底覆盖」过度声明。rxing 是 ZXing 策略复刻，不是 ZBar QR/SQ-Code 的召回等价；应改为待签收并说明召回差异。 |
| P-09 | 描述为条件性风险；源与 Rust 均不重算公式，实际差异是缓存值的显示格式。应以含公式的 HSSF/XSSF 夹具实测显示值后关闭或修订，不宜继续停留在「待评估」。 |
| P-10 | 声称许可证首屏文案顺序按源保留，实际错误文案位置与源相反。 |
| P-11 | 仍未解决；状态从「待 P2 评估」改为待修复/待签收，并补 CR/U+2028 用例。 |
| P-24 | 写 `watch_port.stop()`，实际为 `stop_async()`；未说明登出即停监控与源仅到期停的差异。 |
| P-46 | 未说明未安装 OneOCR 时每次识别重探 PowerShell（最长 10s）的性能后果。 |
| P-55/P-68 | 对非有限值的前提描述不成立，源会抛异常中止而非回退。 |
| P-69 | 表格行 null 的实际差异描述错误。 |
| P-72 | 未覆盖长度度量与 7 位颜色符号。 |
| P-04 | 只登记了主题数量精简；「点应用才切换」、无 750ms 淡出、Inter 未打包、缩放无入口未登记。 |

**缺失登记（至少）：** 内置字段启动重播、`system_config` 审计人、长度约束、启动异步/错误页/无管理员修复页、统一停机、退出确认按钮序、登录 trim/清空、启动页倒计时、主题交互、可访问性、OCR 内部异常契约、登出停监控、`@date` 时区、`requestTimeZone`、打印属性 normalize、夹具字段名错误。

---

## 5. 测试强度评估

| 域 | 现有证据 | 评价 |
|---|---|---|
| P3a 打印指令 | 201 Java Golden（math/model/decode/binding/instruction/dispatch/validate），两次运行 SHA256 稳定，MANIFEST 固化 | **强**；但表头固定/隐藏/不打印高度分支因夹具键名错误未覆盖，`image_png` 为全黑图，缩放采样未验证 |
| P2 OCR 规则 | Fuzzy 哈希、Escape 24 格式与 Java 测试同值；大量内联用例 | **中强**；无独立 Java 差分 fixture，规则结果没有自动跨语言对拍 |
| P2 真实引擎 | 4 项 `#[ignore]` 端到端，本次实跑通过；断言非空行/落库 | **中**；未断言识别文本、字段提取、匹配模板与 Java 一致；默认 CI 不跑 |
| P1 配置/导入 | 跨服务集成测试、HSSF 夹具 | **中**；Excel 导出无 Java Golden；UI 纯逻辑单测较多，但启动/退出/主题等关键组合无测试 |
| P0 授权/数据 | Java Golden（ECB/GCM/指纹 JSON/时间边界） | **强**；指纹 Windows 采集仅 `#[ignore]`，本次已实跑通过 |
| UI 壳 | 纯函数单测 + Slint 冒烟 | **弱**；异步启动、退出清理、焦点/弹窗陷阱、快捷键等规格项无自动化覆盖 |

结论：**不能仅凭 752 个通过用例宣称“功能效果完全对齐”**。P3a 的字节级证据最有说服力，OCR 次之；UI 与跨层生命周期证据明显不足。

---

## 6. 第三方依赖审计（按“少量功能优先自研”）

| 依赖 | 实际使用 | 结论 |
|---|---|---|
| `muda` 0.22 | 0 处 `muda::`；菜单经 `tray-icon` 重导出 | **删除** |
| `fs2` 0.4 | 仅 `single_instance.rs:86-96` 一次独占锁 | **替换为 `std::fs::File::try_lock`**（Rust 1.89+，当前 1.101），删除依赖 |
| `uuid` 1.29 | 仅 `ocr_label_tpl.rs` 模板图片文件名 | **自研 UUID v4 文本**（rand 约 15 行，保持 8-4-4-4-12 格式），删除依赖 |
| `hex` 0.4 | 仅 `crypto.rs`、`fingerprint.rs` 摘要转十六进制 | **自研 `format!` 循环**，删除依赖 |
| `arboard` 3.7 | 仅 3 处 `set_text`（数据库查询/许可证/识别中心） | 保留（剪贴板 FFI 边界复杂），但设 `default-features = false` 去掉 image-data |
| `open` 5 | 仅关于页打开链接 1 处 | 保留（避免新增 unsafe FFI）；若愿意扩 FFI 白名单可用 `ShellExecuteW` 自研 |
| `pinyin` 0.10 | 仅导航拼音搜索 1 处 | **保留**；拼音表数据量大，自研不划算 |
| `calamine` 0.38 / `rust_xlsxwriter` 0.79 | Excel 导入 / 两张四列表头模板导出 | **保留**；xlsx 容器与格式兼容成本高 |
| `bigdecimal` 0.4 | `javacompat::floatdec` | **保留**；Java 十进制语义不能用手写浮点替代 |
| `pcre2` 0.2 | Java 正则兼容层 | **保留**；需继续修 P-11 |
| `roxmltree` / `serde_yaml` / `image` | 打印模板解码 / YAML / OCR 与图片 | 保留；`serde_yaml` 已停止维护，P-59 差异明确，P6 前不更换 |
| `notify` / `flate2` / `chrono` / `rand` | 监控 / 日志 gzip / 时间 / 识别号 | 保留 |
| `wmi` / `network-interface` | 机器指纹 | 保留（COM/网卡枚举复杂） |
| `rfd` / `tray-icon` / `raw-window-handle` / `windows` | 文件对话框 / 托盘 / 窗口句柄 / Win32 | 保留；`windows` 可删去未使用的 `Win32_Graphics_Gdi`、`Win32_Security`、`Win32_UI_HiDpi` 特性 |
| `rusqlite`/`r2d2`/`rsa`/`aes-gcm`/`sha2`/`bcrypt`/`base64` | SQLCipher/授权/认证 | **必须保留**，不自研 |
| `ocr-rs` / vendor `oneocr-rs` / `rxing` | Paddle/OneOCR/条码 | **必须保留**，需锁版本并保留真机回归 |
| `tokio-tungstenite`/`tower`/`http-body-util`/`futures-util` | 仅 `ol-server` 测试 | 保留（dev-only） |

补充：`image` 的 workspace 特性为 png/jpeg/bmp/tiff/webp，但 `ocr-rs` 默认依赖把 image 解码面进一步放大（Cargo.lock 中可见）；P3c 若想收敛图片格式，仅改 workspace 特性无效，需要同时处理 `ocr-rs` 的默认特性。P3b 的 `printpdf/pdfium-render/resvg` 尚未加入依赖清单，开工前应按实际功能范围评审，避免一次性引入三套渲染栈。

---

## 7. 未实现范围与用户可见影响

| 阶段 | 缺口 | 用户可见影响 |
|---|---|---|
| P3b | 布局 plan（LegacyPdf/Graphics）、字体解析与度量、条码编码（含缺失码制）、光栅、PDF、pdfium/resvg 光源、预览 | 不能生成/预览标签；打印模板无法排版 |
| P3c | PrintDispatcher、任务/队列/回调、OPTI_LABEL 队列、DocDelivery、GDI 位图打印、REST/WS 打印、打印机查询页、模板列表页、测试打印/预览 | 识别中心「打印」必报「打印模块尚未接入」；导航中的打印模板/打印机查询为空白占位 |
| P4 | 设计器画布、属性/图层/数据面板、工具栏/状态栏、快捷键、保存校验、打印弹窗直调 | 无法可视化编辑或新建模板 |
| P5 | BarTender/CodeSoft COM（含 BIFF8）、HTML→PDF、设备发现三协议、从图生成规则工作台 | 从图生成仅有占位文案；外部模板引擎与设备发现不可用 |
| 其他 | 数据集取数（EXCEL/DATABASE/JSON_URL/SQL）、计算字段求值、字体度量、自动打印辅助 | 复杂模板的数据源与计算字段无法在后续渲染中落地 |

---

## 8. 建议优先级

1. **P3b 开工前修复（阻断后续正确性）**
   - 补 `PrintAttributeDefaults.normalize` 等价并纳入 P3b 计划。
   - 修正 P3a 夹具字段名为 camelCase，重生成 Golden；为表头固定/首页隐藏/不打印高度补 Java 输出对拍。
   - 关闭 P-11：设置 PCRE2 newline 语义或明确签收，并补 CR/CRLF/NEL/U+2028/U+2029 测试。

2. **启动/退出/数据层（高优先级，影响每次使用）**
   - 启动判定与服务装配移到后台线程，LoadingView 先绘制；失败回许可证并弹错误。
   - 统一停机：停监控/HTTP/任务、关闭连接池与日志，再退出。
   - 每次启动补种内置字段；`system_config` 审计人接当前会话；为文本列补应用层长度校验或 SQLite CHECK。
   - 修退出确认按钮顺序与默认 Enter 语义；登录 trim/清空用户名；启动页补倒计时与初始焦点。

3. **OCR 契约与生命周期**
   - `match_templates` 内部异常改回 500/统一文案；修 OneOCR 缺失时缓存空探测结果（避免每次 10s）；补 `@date` 时区与登出监控语义登记。
   - 增加 OCR 结果的 Java 差分夹具（至少覆盖规则提取/模板选择/消息序列化），真实引擎测试增加文本/字段断言。

4. **依赖清理（低风险、可立即做）**
   - 删 `muda`；`fs2`/`uuid`/`hex` 改自研；裁剪 `windows` 未用特性；`arboard` 关闭 image-data。

5. **parity 与交付治理**
   - 修订 P-08/P-09/P-10/P-11/P-24/P-46/P-55/P-68/P-69/P-72/P-04；补登本报告第 3 节未登记项。
   - 在 P3c/P4/P5 开工前补详细计划；P6 前按「阻断/重要/次要」逐项签收，不以“测试通过”替代差异签收。

---

## 9. 结论

**当前 P0–P3a 的核心算法与指令域实现质量较高，P3a 已达到字节级对齐；但“效果对齐”只能限定在已实现的逻辑域。** 作为完整产品，打印、设计器、外部引擎与设备发现尚未交付；作为工程基线，启动/退出/数据审计/正则语义/OCR 异常契约仍存在会影响真实使用的偏差，parity 台账也有过期与遗漏。建议先把 P3b 前置与启动/退出/数据层问题收敛，再进入渲染与打印链开发，否则后续 Golden 会建立在错误前提上。

---

## 10. 处置状态（2026-12-25 功能对齐修复计划）

> 本报告是审计时点快照（当时 `cargo test --workspace` 为 752 passed / 9 ignored）。修复实现与验证记录见 `docs/superpowers/plans/2026-12-25-parity-remediation-plan.md`（Task 1–17）、`docs/parity/README.md` 与 `docs/build-notes.md` §3.8；当前基线为 **781 passed / 0 failed / 9 ignored**，真实引擎门控 4 passed。

### 10.1 已关闭（代码/测试已修复，审计结论不再成立）

| 审计项 | 处置 | 证据 |
|---|---|---|
| 启动判定与服务装配阻塞 UI 线程 | 授权/DB/管理员判定与服务装配移至后台任务；加载页先显示，失败弹「启动失败」并回许可证页 | Task 4 `608938b`、`f66e021`；GUI 冒烟 |
| 退出未统一停机 | 新增 `shutdown`：停目录监控、OCR HTTP 优雅关闭（最多 5s）、尽量 `wal_checkpoint(TRUNCATE)`；托盘/退出确认共用 `exit_process`。在途 Tokio 任务、连接池与日志缓冲残差见 P-89 | Task 5 `464806c` |
| 内置目标字段仅首次迁移播种 | 每次启动幂等补齐缺失内置字段，不覆盖已有名称/启用状态 | Task 6 `692826f` |
| `system_config` 审计人恒为 `system` | 登录设置当前用户、登出/停机清理；系统配置页全部后台写库路径捕获发起时审计人并 `with_actor` | Task 7 `5709d2a`、`e767387` |
| 缺少源 `VARCHAR(n)` 长度约束 | 迁移 v2 创建 53 列 × INSERT/UPDATE 共 106 个触发器；超长写入被拒。错误文案、计数单位与两列排除见 P-84 | Task 8 `02cf793`、`8badeeb` |
| P-11 正则行终止符未解决且状态过期 | 编译前统一 `(*ANY)`，CR/CRLF/LF/NEL/U+2028/U+2029 与 Java 对齐；VT/FF 残差见 P-83；台账状态已更新 | Task 3 `f2fd73e` |
| OCR 内部异常返回 200 并泄露内部文案 | 模板池读取（`find_enabled`）异常返回 HTTP 500 + `50000` +「服务器内部错误」，详情仅日志（物料反查异常在管线内告警并按空结果继续，不上浮）；普通识别失败仍 200；失败事件/FAILED 日志仍按原逻辑发布（可含内部文案，P-48） | Task 12 `96b42e3` |
| P3b 前置缺 `PrintAttributeDefaults.normalize` | 新增四参 `normalize(Option<PrintAttribute>, Option<&PrintPanel>, Option<f32>, Option<f32>)`，只补 `None`；源二参重载未提供，P3b 以 `None, None` 调用（内部接口差异，无用户可见影响） | Task 1 `f85ea34`；P3b 计划 Task 8 已更新 |
| P3a 部分 Golden 分支未覆盖 | 8 个夹具键名改 camelCase 并重生成 Golden；`table_paging` 纸张改为 44mm，0/4 取值在四语言输出中可区分。本报告「从未生效」的描述已过期 | Task 2 `e9ea97d`、`d79a6d6` |
| 退出确认按钮顺序与 Enter 语义不符 | 「退出」危险按钮在左、「取消」在右、取消为初始焦点；捕获阶段拦截 Enter 使任意焦点下均取消 | Task 10 `6e18cbd`；GUI 冒烟含 UIA 聚焦验证 |
| 登录不 trim/不清空、启动页无初始焦点 | 提交前 `java_trim` 归一化用户名、进入登录页清空用户名、登录页与数据库配置页首输入框聚焦 | Task 9 `90cc910`；GUI 冒烟 |
| 启动页倒计时缺失 | 许可证页/登录页标题栏显示倒计时，文案/级别复用同一函数；刷新晚于状态文案计算，Timer 仅在这两页运行。到期守卫仍缺（P-91） | Task 11 `2358b2e`、`5cc566d`；GUI 冒烟含回拨与页面范围 |
| 许可证错误位置与关闭行为说明 | 错误提示移到两个按钮之后；关闭行为弹窗恢复源三段说明，卡片高度自适应 | Task 10 `6e18cbd` |
| OneOCR 缺失组件逐次探测 | Appx 查询结果（含空结果）缓存到进程结束，运行期安装后需重启（P-46） | Task 13 `952684d` |
| 依赖审计：`muda`/`fs2`/`hex`/`uuid` | 删除直接依赖；`fs2` 用标准库 `File::try_lock`；`uuid`/`hex` 本地小工具；`arboard` 关闭 image-data；裁剪 `windows` 未用特性。传递依赖残留见 `docs/build-notes.md` §3.8 | Task 14/15 `98cb0da`、`0ee6bc9` |

### 10.2 仍开放/待 P6 签收（已登记 parity）

- **新增登记**：P-83（PCRE2 VT/FF 正则残差，含 `\Z` 与多行 `^`）、P-84（长度触发器文案/码点计数/两列排除/UPDATE 测试缺口）、P-85（无启用管理员修复页，设计新增）、P-86（主题交互/Inter 字体/缩放入口/无障碍焦点陷阱）、P-87（`@date` 固定时区）、P-88（登出停监控连续性）、P-89（在途 Tokio 任务/连接池/日志缓冲随进程退出）、P-90（OCR 与 `javacompat` 正则 Java 差分夹具缺口）、P-91（启动页倒计时到期守卫）、P-92（数据库初始化成功反馈/表单汇总提示）、P-93（数据库查询页类型/折行/单元格选中）、P-94（参考图不存在提示级别）、P-95（Excel 导入空白判定口径）、P-96（登录/数据库配置页 NBSP 判空与归一化）、P-97（`requestTimeZone` 未消费，P3c 补齐）、P-98（JSON/YAML 列表 null 元素整篇拒绝）、P-99（OCR 识别日志审计人恒为 `system`，未接入当前登录用户）。
- **修订登记**：P-04（主题交互差异）、P-08（rxing 网格不等于 ZBar 召回）、P-09（供应商/物料导入公式缓存值显示实测；`DatasetFetchService` 属后续数据源计划，尚未实现）、P-10（许可证文案顺序）、P-11（已对齐，内联 Java 语义用例；VT/FF 转 P-83）、P-24（`stop_async()` 与登出停监控）、P-38（仅 `PrinterTplOption`，P3c 补后缀）、P-46（Appx 负缓存）、P-48（模板池读取异常的 500 契约与内部详情保留）、P-55/P-68（非有限值源中止、Rust 继续）、P-56（OCR `matchedData` 显式 null）、P-61（`extProps` 键序）、P-69（null/非对象表格行）、P-72（颜色长度度量与符号）。
- **原「未列入本轮计划的次要项」已全部补登**：数据库初始化反馈 P-92、数据库查询页 P-93、参考图提示级别 P-94、Excel 空白判定 P-95、登录 NBSP P-96、`requestTimeZone` P-97、JSON/YAML 列表 null P-98；P6 前逐项签收。
- **编号说明**：P3b 渲染计划中预留的 P-83～P-96 尚未登记，已被本轮 P-83～P-99 占用；后续残留收尾追加 P-100（epoch 换算未按目标时刻时区规则应用 DST）；P3b 开工时应从 P-101 起续写，不得回改既有编号。

### 10.3 用户签收（保持现状，无代码变更）

- **P-54（OCR HTTP `0.0.0.0` 无鉴权）**：用户 2026-12-25 决策签收——保持与源项目同构的 `0.0.0.0` 无鉴权；安全暴露事实不变（任意可达主机的 `/api/ocr/recognize` 可读取本地图片路径，并在归档开启时移动文件），本条不声称已修复。回环绑定与 token 鉴权列为后续可选加固，非本轮范围。
