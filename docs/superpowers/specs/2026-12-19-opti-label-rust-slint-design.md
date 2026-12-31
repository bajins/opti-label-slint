# Opti-Label Rust + Slint 重构设计

- 日期：2026-12-19
- 状态：待评审
- 源项目：`E:\projects\opti-label`（Java 25 + Spring Boot 4 + JavaFX 26；主代码 338 个文件、约 10.4 万行；含 271 个测试文件共 609 个 Java 文件）
- 目标项目：`E:\projects\opti-label-slint`（Rust + Slint，Windows 桌面应用）
- 审核：2026-12-21 五份独立设计审核已处置，见 `docs/reviews/2026-12-21-design-review-summary.md`

## 1. 背景与意图

Opti-Label（图码通 / 智标OCR）是面向制造/仓储场景的智能标签打印管理系统：监控目录中的产品标签图片，用 OCR + 条码识别提取字段，按可配置的模板规则匹配供应商与物料，把结果推送给界面与外部系统，并驱动标签打印机（自绘模板、ZPL/TSPL/EPL/ESC-POS 指令、BarTender/CodeSoft 外部软件）打印。

本次重构用 Rust + Slint 完整替代原 Java 实现，**功能完整对齐**（用户已确认方案 B），并保持对外契约与存量资产兼容，以获得更小的安装体积、更低的运行内存与更可控的桌面体验。

## 2. 目标 / 非目标 / 反目标

### 2.1 目标

- 完整对齐原版功能域：启动与授权、登录/用户/角色、OCR 识别管线、标签模板/规则/供应商/物料/字段配置、识别日志、打印模板设计器、七类打印引擎、打印任务与回调、REST/WebSocket 对外接口、设备发现、系统配置、数据库浏览、Excel 导入、从图生成规则工作台。
- 兼容存量资产：
  - 许可证 `.lic` 文件格式与签名/加密算法完全一致（已签发许可继续有效）。
  - 打印模板 JSON 结构（`PrintPanel`/`PrintModel`）字段名与语义一致，存量模板可直接导入。
  - REST/WS 契约（路径、请求/响应 JSON 字段、错误码、端口 8080）保持一致。
  - OCR 规则语义（主正则、`$n/$name` 捕获组提取、转义表达式、`@date:` 日期指令、二维码三形态、模板打分、标签块聚类、供应商排序、物料反查）逐条对齐。
  - 现有 PaddleOCR `.mnn` 模型文件（`data/paddleocr/models`）可直接复用。
- 性能与体验不低于原版：冷启动更快、常驻内存更低；UI 交互（识别中心、设计器）流畅。
- 保持可测试：核心算法、指令生成、渲染、许可、规则引擎以单元测试 + Golden Master 固化。

### 2.2 非目标

- 不做跨平台适配：打印（winspool/GDI）、COM（BarTender/CodeSoft）、硬件指纹、WebView2 均为 Windows 专属；macOS/Linux 不在范围内。
- 不做 H2 存量数据迁移（用户选择 SQLCipher 加密库 + 原版式启动流程，数据从新库起步）。
- 不做像素级 UI 复刻：信息架构、页面布局与交互对齐原版；视觉采用 Slint 原生控件 + 自建主题体系。
- 不复刻 AtlantaFX 的 30+ 主题库：提供浅色/深色 + 强调色与少量内置主题。
- 不引入 Web 前端技术栈（无 Electron/WebView UI）；WebView2 仅用于 HTML→PDF 打印内容转换。

### 2.3 反目标

- 不以「简化」为名削减已确认的完整对齐功能。
- 不把未经验证的第三方行为臆造成兼容：凡涉及格式兼容（.lic、模板 JSON、REST 契约、指令输出），以源项目代码与测试为唯一事实来源。
- 不在 UI 线程做阻塞 I/O 或 OCR/打印等重活。

## 3. 约束

- 只能写入 `E:\projects\opti-label-slint` 与 `C:\Users\bajins\AppData\Local\Temp`；源项目只读。
- 运行环境：Windows 11 x64，Rust 1.100 stable（MSVC），cargo 走 rsproxy 镜像。
- 构建环境现状：VS 18 Enterprise（MSVC 工具链可用）、perl 可用、**无 cmake、无 nasm**；WebView2 Runtime 159 已安装；本机无 BarTender/CodeSoft、无实体标签打印机（仅 Microsoft Print to PDF / OneNote / WPS PDF 虚拟打印机）。
  - 因此：cmake/nasm 以便携版下载到 Temp 工具目录并在构建命令中前置 PATH（不写系统目录）。
  - COM 引擎与实体打印以「接口边界 Mock + 虚拟打印机冒烟」验证，真实设备联调留给部署环境。
- 遵循全局《Engineering & Coding Guidelines》与用户风格偏好；Git 提交禁止 `Co-Authored-By`。
- 依赖可用性已通过镜像索引验证：slint 1.19.1、ocr-rs 2.4.1、oneocr-rs 0.1.0、rxing 0.9.4、axum 0.8、tokio 1.54、rusqlite 0.44、tiny-skia 0.12、cosmic-text 0.19、printpdf 0.13、windows 0.101、notify 9、calamine 0.40、rsa 0.10、aes-gcm 0.11、mdns-sd 0.23、webview2-com 0.39 等。

## 4. 方案对比与已确认决策

### 4.1 功能范围（用户选定 B）

| 方案 | 内容 | 结论 |
|---|---|---|
| A 核心全量 | 主闭环 + 设计器 + 自绘/四指令引擎；推迟 COM、发现、HTML→PDF、从图生成、DB 浏览 | 未选 |
| **B 完整对齐** | A + COM 自动化（BarTender/CodeSoft）、设备发现（UDP/mDNS/gossip）、HTML→PDF、从图生成工作台、数据库浏览 | **已选** |
| C MVP | 识别闭环 + 规则 + 识别界面 + ZPL | 未选 |

### 4.2 数据存储（用户选定：SQLCipher 加密库）

- SQLite + SQLCipher 加密，保留原版式「数据库配置页 → `.dbpass` → 登录」启动流程；`.dbpass` 沿用 AES-GCM 加密与密钥分散派生。
- 统一 `rusqlite 0.44` + `r2d2 0.8`（自实现 `SqlCipherManager` 管理连接，`bundled-sqlcipher-vendored-openssl`）；若 OpenSSL 构建受阻则备选改为应用层加密 + 普通 SQLite（需重新评审，不用 libsql）。P0 构建冒烟后定稿。

### 4.3 外部软件打印（用户选定：COM 自动化对齐）

- BarTender（ProgID `BarTender.Application`）与 CodeSoft（ProgID `Lppx2.Application`）用 `windows` crate 的 COM/IDispatch 晚绑定实现，专用 STA 线程 + 超时 + 重试，行为对齐原版调用序列。

### 4.4 授权格式（用户选定：沿用现有 .lic）

- RSA-2048（SHA256withRSA / PKCS#1 v1.5）验签 + AES-256-GCM 解密 + 六项硬件指纹（≥2/6 匹配）+ 30 天试用防时钟回拨（`app.license.trial-days` 默认 30）；内嵌公钥分片与密钥分散片段从源项目原样移植；签发工具作为独立二进制（不随主程序发布）。

### 4.5 其他设计判定（我的判断，评审可推翻）

| 议题 | 判定 | 理由 |
|---|---|---|
| UI 技术 | Slint 1.19 声明式 UI + Rust 视图模型；自建控件库（按钮/输入/表格/弹窗/提示/主题） | 用户指定 |
| 标签渲染 | 单一布局模型 + 双输出后端：光栅后端（tiny-skia 矢量绘制 + cosmic-text 字形栅格化 → RGBA，用于设计器预览/识别打印/GDI 实体打印）与 PDF 后端（printpdf 矢量输出 + 条码位图嵌入，用于 contentToPdf/导出）；布局 plan 参数化 `CoordinateMode::{LegacyPdf, Graphics}`（按 `contentToPdf` 分派，各带 Golden）；文字度量统一 hmtx 线性宽度（无 kerning），双后端共用同一 glyph 位置 run；验收口径为**版式等价 + Rust 自建 Golden 基线** | 渲染一致性可控；跨字体引擎不可能像素级一致 |
| 实体打印 | GDI 位图打印（`CreateDCW("WINSPOOL")` + `StretchDIBits`，按打印机 DPI 渲染）；PDF 源经 `pdfium-render` 光栅化、SVG 经 `resvg`、HTML 经 WebView2；IMAGE 源走 GDI；指令型走 winspool RAW | 无 PDF 渲染器依赖，质量与兼容性可控 |
| PDF 导出 | `printpdf 0.14.0` 生成（字体子集/嵌入、矢量图形、条码图片）；PDF 源渲染用 `pdfium-render` | 与光栅后端共享布局模型 |
| 字体 | `data/fonts` 目录优先（`print.fonts-dir-path` 默认 `data/fonts`），缺失回退 Windows 系统字体（SimSun/微软雅黑/等线），不打包 CJK 字体；PDF 嵌入与 WebView2 HTML→PDF 共用同一来源（HTML 注入 @font-face）；UI 字体打包 Inter（OFL） | 用户确认；体积小、无授权风险 |
| 正则/Java 语义 | `pcre2` 引擎 + Java `replaceAll`/分组引用兼容层 + `ol-core::javacompat`（trim/isBlank/UTF-16 码元/java.time 模式解析），详见 `docs/specs/05-javacompat.md` | 存量规则/转义表达式不可重写，必须兼容 |
| 数据栈 | 统一 `rusqlite 0.44` + `r2d2 0.8`（自实现 `SqlCipherManager` 管理连接，`bundled-sqlcipher-vendored-openssl`）；DATABASE 数据源的 SQLite 复用 rusqlite，MySQL/PostgreSQL 用 sqlx（关闭 sqlite feature）；Windows 统一 `windows 0.62` + `webview2-com 0.39` | 规避 libsqlite3-sys 链接冲突与 windows 版本不兼容 |
| OneOCR | workspace 内 vendor patched oneocr-rs（绝对路径三件套、双变体、RGBA 输入、行数 1000） | 上游 0.1.0 API 不满足需求 |
| HTML→PDF | WebView2 `PrintToPdf`（隐藏窗口） | 系统自带运行时，无额外分发 |
| 数据库访问 | `rusqlite` + `r2d2` 连接池，手写 SQL 与迁移；同步 API 在工作线程中调用 | 简单、可控、无 ORM 魔法 |
| 异步运行时 | 全局 tokio Runtime（多线程），axum 服务、目录监控、OCR、打印队列、回调、发现共享 | 统一并发模型 |
| UI 线程模型 | Slint 主线程事件循环；UI → 命令通道 → 后台任务；后台 → `AppEvent` 单通道 → `invoke_from_event_loop` 批量刷 UI | 避免 UI 阻塞与跨线程共享可变状态 |
| 模板格式 | JSON/YAML/XML 三解码器；沿用 Jackson 风格字段名（驼峰） | 存量模板兼容 |
| 配置 | `data/optilabel.yml` 外部覆盖（同键名），首次启动生成模板 | 原版行为 |
| 日志 | `tracing` + 滚动文件 `./logs/optilabel.log`，控制台同格式 | 原版行为 |
| 图标 | 内嵌 SVG 图标集（自绘/开源图标） | Slint 支持 SVG 图片 |
| 打包 | `cargo build --release` 产出单 exe + `data/` 运行目录；附打包脚本（zip） | 对齐 jpackage app-image 形态 |

### 4.6 Builder check 后的补充决策

| 议题 | 决策 | 说明 |
|---|---|---|
| 渲染/PDF 验收 | 版式等价 + Rust 自建 Golden 基线 | 单一布局模型驱动光栅与 PDF 双后端；不追求与 PDFBox 字节/像素一致；开发期可用 Java 输出做人工视觉比对 |
| 字体 | `data/fonts` 目录优先，回退系统字体，不打包 CJK 字体 | 配置默认 `print.fonts-dir-path: data/fonts`；PDF 嵌入与 WebView2 共用来源 |
| 差异清单 | 目标零差异；先查现成库，缺失码制自实现 | 最终不可消除项须逐项报备并经用户签收；P6 验收相应表述 |
| DATABASE 数据源 | SQLite/MySQL/PostgreSQL（sqlx） | H2 JDBC URL 记差异 |
| COM 多列 `.xls` | 自实现最小 BIFF8 写入器，calamine 读回校验 | `.xlsx` 用 rust_xlsxwriter |
| 签发私钥（用户决策） | 沿用现有密钥对 + 严格隔离 | 私钥不进新仓库/构建/发布包；issuer 独立、缺钥即失败、签发前校验公钥一致 |
| 试用重置弱点（用户决策） | 保持原版行为 | 删库重配可重置首装时间，记入 `docs/parity/` |

> 审核处置：全部 Blocker/Major 修订已写入设计文档与 `docs/specs/01–07`；新增 `05-javacompat.md`（Java 语义）、`06-ui-capabilities.md`（Slint 能力矩阵）、`07-rulegen-workbench.md`（从图生成）。

## 5. 总体架构

### 5.1 Cargo 工作区

```
opti-label-slint/
├─ Cargo.toml                # workspace
├─ crates/
│  ├─ ol-core/               # 领域模型、配置、错误、SQLCipher 数据库与迁移、仓储、许可/指纹、
│  │                         # 用户/认证、系统配置、Excel 导入、规则引擎（正则/转义/模糊/码内容）、
│  │                         # 识别号、单实例、日志初始化、图像归档
│  ├─ ol-ocr/                # OCR 引擎（ocr-rs / oneocr-rs 引擎池）、条码扫描（rxing）、
│  │                         # 识别管线（打分/提取/排序/反查）、目录监控、从图生成规则合成
│  ├─ ol-print/              # PrintPanel/PrintModel 模型、模板解码、四类指令生成器、
│  │                         # 光栅渲染器、PDF 导出、HTML→PDF、Windows 打印（RAW/GDI）、
│  │                         # 打印引擎与分派、任务队列/回调、BarTender/CodeSoft COM、设备发现
│  ├─ ol-server/             # axum REST + 原生 WebSocket（/ws/ocr /ws/print /ws/discovery）
│  ├─ ol-app/                # 主程序：Slint UI（ui/*.slint）、视图模型、页面、弹窗、主题、托盘、
│  │                         # 启动流、组合根 main.rs
│  └─ ol-license-issuer/     # 独立签发 CLI（不随主程序发布，default-members 排除）
├─ vendor/oneocr-rs/         # patched oneocr-rs（绝对路径、双变体、RGBA 输入、行数 1000）
├─ ui/                       # Slint 源文件（由 ol-app build.rs 编译）
├─ assets/                   # 图标、图片、UI 字体（Inter OFL）；打印字体在 data/fonts
├─ data/                     # 运行时数据（首次启动生成）
├─ docs/                     # 设计、计划、规格、审核、parity
└─ scripts/                  # 构建/打包辅助脚本
```

依赖方向：`ol-app → ol-server → ol-print/ol-ocr → ol-core`；`ol-license-issuer → ol-core`（仅加密模块）。crate 之间只通过 `ol-core` 的领域类型交互。`ol-core::javacompat` 提供正则/字符串/日期兼容层（见 `docs/specs/05-javacompat.md`）。核心依赖：`pcre2`、`rusqlite 0.44`+`r2d2`、`sqlx`（仅 mysql/postgres）、`printpdf 0.14.0`、`pdfium-render`、`resvg`、`windows 0.62`、`webview2-com 0.39`、`tiny-skia`、`cosmic-text`、`rxing`（encoders feature）、`barcoders`、`rfd`、`tray-icon`+`muda`、`arboard`、`pinyin`、`fontdb`、`calamine`、`rust_xlsxwriter`、`notify`、`mdns-sd`、`rsa`+`aes-gcm`、`axum`+`tokio`。

### 5.2 运行时模型

- `main.rs` 组合根：解析配置（环境变量/CLI > `data/optilabel.yml` > 内置默认）→ 初始化日志（自写 size+time 滚动 writer：10MB/按天/gzip/30 天/500MB）→ 单实例守卫 → 创建 tokio Runtime → 构建 `AppContext`（配置、懒加载 DB 提供器、服务、事件总线、shutdown coordinator）→ 启动 Slint 主窗口（Loading）→ 启动启动流任务。
- **AppContext**（`Arc`）：持有 `Config`、`DbProvider`（`OnceLock`，**懒加载**：仅 `.dbpass` 解密成功且 DB 打开校验通过后初始化 r2d2 池；许可/数据库配置路径禁止触库）、`EventBus`（tokio broadcast + UI 事件汇聚）、`SystemConfigService`、`LicenseValidator`、`OcrPipeline`、`PrintService`、`ServerHandle`、`DiscoveryService`、`ShutdownCoordinator`。所有后台任务持 `Arc<AppContext>`；退出时统一 shutdown（tokio 任务、打印队列、目录监控、COM STA、WebView2、发现协议）。
- **UI 通信**：
  - UI → 后台：Slint 回调调用 `bridge` 函数，投递 `Command` 到 tokio（`tokio::spawn` 或 mpsc 分发器），完成后以 `AppEvent` 返回。
  - 后台 → UI：`UiEvent` 枚举经 `tokio::sync::mpsc` 汇聚，由 UI 线程上的 Slint 定时器/`invoke_from_event_loop` 批量取出并更新 `ui_state`（Slint 属性/模型）。
  - 进度/广播类事件（OCR 完成、打印任务状态）同时进入 WS 广播器与 UI 事件通道。
- **线程**：tokio 工作线程池（默认，绝不跑阻塞 FFI/打印/COM，统一 `spawn_blocking`/专用线程）；OCR 识别并发信号量 3 + 引擎池 3 实例严格借还 + 块精识别 3 线程；条码扫描专用阻塞线程；打印队列按打印机串行；COM 专用 STA 线程 + 消息泵；目录监控独立线程（notify 回调 → 防抖队列）。

### 5.3 错误处理

- `ol-core` 定义 `AppError`（业务错误：`BusinessCode` + 用户可读消息；系统错误：`Internal` 包装）。业务码枚举对齐原版 `ApiResult.ResponseCode`（0 / 400xx / 404xx / 401xx / 409xx / 500xx，含 HTTP 状态映射）。
- REST 层 `axum` 中间件/提取器统一转换为 `ApiResult` JSON；UI 层统一弹窗/通知；后台任务错误写日志并上浮事件。
- 对外不暴露内部堆栈。

## 6. 领域设计

> 以下各节的常量、字段、算法以源项目代码为准；实现时逐条对照源文件与测试。各节给出「必须对齐的行为清单 + Rust 实现方式」。

### 6.1 启动、单实例与安全

（见 7.1 补充：许可/指纹/.dbpass/单实例精确规格）

启动判定顺序（对齐原版并修复审核发现）：
1. 单实例守卫（文件锁 `data/optilabel.lock` + 端口探测，端口 `OPTILABEL_SERVER_PORT`/CLI > `data/optilabel.yml` > 默认 8080，须 1..65535，探测绑定 0.0.0.0）。
2. 许可校验：`data/license.lic` 存在且有效 → 进入下一步；无效 → 进入许可激活页（显示状态、机器指纹、导入 .lic、继续试用——试用期内可用）。
3. 数据库：按 `.dbpass` 解密出的 `dbName`（白名单 `[A-Za-z0-9_-]`，防穿越）映射为 `data/{dbName}.db`；文件不存在或 `.dbpass` 解密失败 → 数据库配置页（库名/账号/密码/文件密码 → 写入 `.dbpass`）。**就绪判定 = 文件存在 + `.dbpass` 可解密 + 实际打开（`PRAGMA key` + `SELECT count(*) FROM sqlite_master`）成功**；错钥/损坏分流并给出重置入口。
4. 就绪：同步首装时间/记录启动时间 → 登录页 → 登录成功 → 主界面 + 自动恢复目录监控。

- **初始化原子化**：首次数据库配置依次完成 建库+迁移+创建管理员+校验存在启用 ADMIN，全部成功后最后原子写 `.dbpass`；任一步失败回滚半成品（删除新建 DB 文件），不留下「有库无管理员」状态；启动发现无启用 ADMIN 时提供修复入口。
- 首次安装时间与最后启动时间：`.dbpass` 与 `system_config` 双写（格式为 Java `LocalDateTime.toString()` ISO 本地时间），取更早/更晚；当前时间早于记录即判时钟回拨，试用失效。**已知弱点（保持原版行为）**：删库重配会重置首装时间，记入 `docs/parity/`。
- **运行期到期守卫**：独立低频（30–60s）重验授权/到期时间，到期执行 `invalidateCache` + 清会话 + 停监控 + 回激活页（补源仅靠标题栏倒计时的缺口）。
- **开发者界面**：仅登录页经 Ctrl+F1 或 3 秒内鼠标 `右右左右` 进入；密码 = `deriveKey().substring(0,8)`；展示 dbName/dbUser/dbPassword/filePassword/SQLite 路径；属混淆非安全边界。
- 审计：表时间列为 `YYYY-MM-DD HH:MM:SS`；授权/试用相关键（`.dbpass` 与 `system_config`）保留 ISO 格式，二者解析互不混用。

### 6.2 数据模型（SQLite）

表名、列名沿用原 JPA 实体命名（snake_case），统一审计列 `remark/created_by/created_at/updated_by/updated_at`：

- `ocr_label_field`、`ocr_label_tpl`、`ocr_label_tpl_rule`、`ocr_label_tpl_sup`、`ocr_label_sup`、`ocr_label_sup_mtrl`
- `ocr_log`、`printer_tpl`、`system_config`、`users`、`license_info`
- 迁移用 `refinery` 或自建 `schema_migrations` 表；启动时执行未应用的迁移。
- 唯一约束/外键/索引按原实体注解重建（如 `ocr_label_tpl_rule` 唯一 `(template_id, target_field)`、`ocr_label_tpl_sup` 唯一 `(template_id, sup_id)`、`ocr_label_sup_mtrl` 唯一 `(sup_id, sup_mtrl_code)` 等）。
- **连接语义**：每连接 `PRAGMA key`（参数绑定口令）+ `foreign_keys=ON` + `journal_mode=WAL` + `busy_timeout`；固定 SQLCipher 版本与 cipher 参数。
- **删除级联**：`ocr_label_tpl` → `ocr_label_tpl_rule` / `ocr_label_tpl_sup` 用 `ON DELETE CASCADE`；`ocr_label_sup` → 子表 `RESTRICT` 或服务层显式清理；补删除集成测试。
- **主键**：`INTEGER PRIMARY KEY AUTOINCREMENT`（保持 `@OrderBy("id ASC")` 插入序语义）。
- 表时间列统一 `TEXT`（`YYYY-MM-DD HH:MM:SS`）；授权/试用键（`.dbpass`、`system_config.first_install_date/last_boot_time`）为 Java ISO 本地时间格式，单独解析（见 7.1/7.2）。
- 审计填充：仓储写入时从当前会话用户注入 `created_by/updated_by`，未登录为 `system`。

（字段明细见 7.2 数据字典。）

### 6.3 OCR 识别域

（精确规格见 7.3；此处为结构）

- **引擎**：
  - PaddleOCR：`ocr-rs`（MNN 后端），档位 V6_TINY/V6_SMALL/V6_MEDIUM（默认 V6_SMALL），模型 `data/paddleocr/models/PP-OCRv6_{tiny,small,medium}_{det,rec}.mnn` + `ppocr_keys_v6_*.txt` + 方向分类 `PP-LCNet_x1_0_doc_ori.mnn`；单 volatile 池（3 实例）+ tier 字段，切档/切引擎重建（空闲立即销毁、借出归还时销毁）。
  - OneOCR：workspace 内 vendor patched oneocr-rs（绝对路径加载三件套、SNIPPINGTOOL/PHOTOS 双变体、RGBA 内存图输入、`max_recognition_line_count=1000`），三件套 `oneocr.dll/oneocr.onemodel/onnxruntime.dll`，目录 `data/oneocr/<变体>`（缺失时从 Appx 安装目录复制），3 实例池。
  - 引擎选择：`ocr.engine.type` 默认 **RUSTPADDLEOCR**（2026-12-31 用户决策覆盖源默认 ONEOCR；非法回退 RUSTPADDLEOCR，见 parity P-332）；`ocr.model.tier` 按引擎支持集校验回退引擎默认档位；配置 OneOCR 但原生组件不可用时阻断识别并提示 `OCR 引擎 OneOCR（档位）不可用，请在系统配置中切换引擎`（不回退 PaddleOCR）。
  - 并发：识别信号量 3 + 专用 blocking 线程池 + 块精识别 3 线程（不得阻塞 tokio worker）。
- **条码扫描**：`rxing` 统一门面。**源码实际主扫引擎为 ZXING**（`QrCodeScanner.ENGINE=ZXING`）；复刻原版策略：二维格式按序逐格式独立 `decodeMultiple` + 整图未命中降级瓦片扫描（700/350 → 小图放大 2/3 倍 tile 400 step 100；大图 tile 400 step 100）+ 按文本去重；一维格式集合 12 种。结果结构 `{type, content, matrix, bbox}` 对齐。ZBar 兜底（主扫无二维码时 QR/SQCode）：先评估 `zbar` crate（原生 DLL 随包）恢复；不可行则作为 parity 项经签收。
- **管线**（详见 7.3）：条码异步前置 + OCR 并行 → join（30s 超时）→ 待用扫码消费 → 模板两级漏斗（N-Gram 粗筛 0.5 → 标签块聚类 + 块精识别 → 精排）→ 二维码选择（模式 A 主规则 / 模式 B 规则共识 + sanitize/RAW）→ 规则提取（主正则捕获组 `$n/$name` + 二维码三形态 + `EscapeExpressionProcessor` 含 `@date:`）→ 供应商三级排序 → 物料反查 → 组装 `OcrResult` → 落库 → 事件（UI + WS）→ 历史恢复 `getLatestResult`。所有正则/字符串/日期语义经 `ol-core::javacompat`（PCRE2、Java 替换、ASCII 类、UTF-16 码元、java.time 模式）。
- **注意**：当前源码**没有**旧的模糊兜底匹配（tryMatch/fuzzyFallback 已删除）；`ocr.fuzzy.threshold` 配置保留但主管线不消费。
- **运行时共享**：`ol-core::qrtext` 提供 `sanitize_qr_content`、`escape_control_for_display` / `unescape_control_from_display`（P2 即实现）。
- **目录监控**：`notify` 事件映射（递归注册跳过归档子树；新建目录 → 注册 + 补扫；overflow/错误 → 全量重扫；重命名按目标路径）+ 200ms 防抖 + size/mtime 二次快照 + 同路径重排去重 + 归档（按开关）→ 串行识别；存量扫描按 `image_path` 查库去重。
- **从图生成工作台**（`ol-ocr::rulegen` + `docs/specs/07-rulegen-workbench.md`）：`WorkbenchModel`、`QrTemplateComposer`、`RegexComposer`、`IgnoredRangeReverter`、`ValueTier`、`ConfirmCollector`、`FoldedRange`、`SegmentComposeSupport`；文本行坐标/命中测试由 Rust 模型提供，Slint 只绘制覆盖层；纯算法 Golden。

### 6.4 打印域

（精确规格见 7.4；此处为结构）

- **模板模型**：`PrintPanel`/`PrintModel`/`ModelParameter`/`PrintAttribute` 等 Rust 结构体，serde 字段名与 Java 字段一致（含默认值）；`classify` 全集含 17 个引擎类型 + 设计器扩展类型（paper/richtext/checkbox/tablix/list/bandedlist/container/chart/bullet/sparkline/tableofcontents/triangle/diamond）。
- **设计器数据源**：DATABASE 用 `sqlx` 支持 SQLite/MySQL/PostgreSQL（连接串映射）；EXCEL 用 calamine；JSON_URL 用 reqwest。H2 JDBC URL 不支持，记入 `docs/parity/`（如存量模板使用需单独确认）。
- **模板解码**：三个解码器（XML/JSON/YAML）。格式分派按源码：`sniff` 实际未被调用；OPTI_LABEL 用 `resolveTemplateFormat`（jsonData→json，否则 xml；非 TEMPLATE 取配置），指令路径只认显式 `templateFormat`（否则占位符 `#key#` 字面量替换）。XML 解码器有属性名映射与 px→mm 换算（`round(px*2540/7200/scale)`）；旧组件词迁移（`rect→box`、`roundedRect→circleRectangle`）只在设计器加载时做；XXE 防护（禁用 DOCTYPE/外部实体）。
- **指令生成**：`zpl`/`tspl`/`epl`/`escpos` 四个生成器，模板方法结构对齐 `AbstractInstructionGenerator`（四分组 sys/table/tableHeader/other、分页段、表头规则、边框变体、needPrint、`$P{}/$T{}`）；输出与源 Golden 测试逐字节对齐（移植源测试 fixtures）。默认 DPI 203，`mm→dot = round(mm*dpi/25.4)`。
- **渲染**：`ol-print::render` 统一布局 plan，参数化 `CoordinateMode::{LegacyPdf, Graphics}`：LegacyPdf 复刻 `CreatePdfUtil`（组件坐标 `/s` 后直接与已乘 `K=2.8346457` 的纸偏移相加；表格溢出复用下一页槽位；多联 `printLeft=(leftMargin+row*(paperW+rowMargin))*K`、`printTop=(topMargin+col*(paperH+colMargin))*K`）；Graphics 复刻 `PrintPanelGraphicsRenderer`（全量 mm×K×dpiScale、表格溢出独占新页）。按 `contentToPdf` 分派（true→LegacyPdf，预览同；false→Graphics）。文字度量统一 hmtx 线性宽度（无 kerning），双后端共用 glyph 位置 run（cosmic-text 只做字形栅格化）。其余：分页/表头固定/首页隐藏/footer 分页/`Page X of Y`/`$P{}/$T{}`/`JsExpressionEvaluator`（exp4j 常量求值 + `[substr]` 1 基右含）/文本换行对齐/虚线边框/圆角/椭圆/波浪线/箭头。输出 `RgbaImage`；`pdf` 模块用 printpdf 0.14.0 输出 PDF。
- **条码生成**：`rxing`（启用 `encoders` 及所需码制 feature）覆盖 QR/DataMatrix/Aztec/PDF417/Code128/39/93/Codabar/ITF/EAN/UPC/Telepen；`barcoders` 仅补其短板（code11/ean_supp 等）。**缺失码制自实现**（零码制差异）：Code11、MSI/Plessey、Standard 2 of 5、POSTNET、Royal Mail CBC、USPS Intelligent Mail、UCC/EAN-128 与 GS1-128 分段、Code39/93 Extended、BOOKLAND；复刻校验位补全、EAN/UPC 文字分组常量与 PDF 文本独立绘制、裁剪白边+整数像素放大、旋转语义、paddingType。
- **打印**：
  - RAW 指令：winspool `WritePrinter`（datatype RAW，UTF-8 字节；占位符 `#key#` 字面量替换）；ESC/POS 是可读标记文本不是控制字节。
  - 自绘 PrintPanel：GDI 位图打印到指定打印机 DC（DPI 取打印机或 300 默认），支持份数；Graphics 语义与 A4 规则。
  - PDF 源（VECTOR/BITMAP/VECTOR_DRAW）：`pdfium-render` 按打印 DPI 光栅化 → GDI；SVG 源 `resvg` 光栅化；HTML 源：contentToPdf=true 用 WebView2 `PrintToPdf`，false 用 WebView2 截图光栅化；IMAGE 源走 GDI（TIFF 先转 PNG）。
  - PDF/PS/PCL/TEXT 投递：winspool RAW/TEXT datatype；不支持的组合按原版矩阵报错（PrintException 2462）。
  - BarTender / CodeSoft：COM 晚绑定，STA 专用线程 + 消息泵，30s/60s 超时，PrintOut/PrintLabel 重试 3 次（200ms 起），DISPID 表，超时重建线程；多列 Excel 数据源：xlsx 用 `rust_xlsxwriter`，`.xls` 自实现最小 BIFF8（calamine 读回校验）；错误文案对齐。
  - 生命周期：统一 shutdown coordinator；临时文件放 `temp_dir()`；PDF 输出 `user.dir/pdf/yyyy-MM-dd/`。
- **设计器数据源**（详见 03 规格审核修订）：密码字段源 `PasswordObfuscator`（XOR+Base64）必须复刻；EXCEL 用 calamine 读缓存值；JSON_URL 源 jpath 子集；SQL 仅单条 SELECT/WITH、`:name` 绑定、MAX_ROWS 1000、10s 超时；计算字段 exp4j 纯算术否则顶层 `+` 拼接。
- **任务模型**：`PrintTaskManager`（内存表 + 2h TTL/1 万上限）、状态 PENDING/RUNNING/SUCCESS/FAIL、回调 POST（connect 5s / read 10s）、`/ws/print` 广播；打印弹窗直调 OPTI_LABEL 队列（不经 Dispatcher）。
- **设备发现**：UDP 组播（`0x01 + int32大端长度 + JSON`，4KB 上限，TTL=1，心跳 5s）、mDNS（`mdns-sd`，TXT 编码 PeerInfo，10s 续约）、Gossip（SWIM：TCP 长度前缀 JSON + UDP 广播，JOIN/LEAVE/PING/ACK/PING_REQ/PING_REQ_ACK/PING_REQ_NACK + ALIVE/SUSPECT/DEAD，1s 周期，间接探测 3，suspect 5s）；`PeerRegistry` 过期清理（15s/5s）；`discovery.*` 配置键对齐。
- **文字转曲线**：源项目 `TextToOutlinesRenderer` 未接入主链路，Rust 版同样不接入（配置键保留）。

### 6.5 模板设计器（Slint）

- 五区布局：顶部工具栏 / 左侧 Tab（控件 19 项 | 图层）固定 218px / 中央画布 + 底部状态栏 / 右侧 Tab（属性 | 数据）固定 240px（对齐 TplDesignerPane）。
- 画布：Rust 侧用统一渲染器把当前 `PrintPanel` 渲染为位图（按缩放比例），Slint 显示；鼠标事件坐标变换回 mm；选中框/手柄/吸附参考线/网格在 Slint 叠加层绘制。
- 交互：点选/框选（3px 阈值）/多选、拖拽移动（视觉包围盒含旋转 90/270 宽高交换）、8 向缩放（组件最小 2mm、纸张最小 10mm，P-174）、纸张尺寸拖拽、吸附阈值 10px（纸张四边+其它组件四边）、方向键微调 1mm / Shift 5mm、复制/粘贴（+2mm 钳制）/Ctrl+D 原位复制/删除/层级（置顶/上移/下移/置底）、对齐（左/中/右/顶/垂中/底/等宽/等高，末位选中为焦点）、撤销/重做（50 步/32MB 快照）、缩放 0.2–5.0（Ctrl+滚轮 ×1.1/0.9）、保存校验（单表格、inTable 必须完全位于表格内）、预览。
- 属性面板：分类（基础/外观/文本/条码/图片/线条/高级/面板/打印/批量）三态（纸张/单选/多选批量），属性项与原版一致（见 7.4 设计器清单）；含 fx 字段浮层（搜索 + 分组字段/计算字段/自定义变量/系统变量，点击插入 `$P{id}`）；属性修改提交走 `runEdit`（进撤销栈）；DesignerContext 监听器驱动画布/状态栏刷新。
- 数据面板：五分组树（数据源/数据集/查询参数/自定义变量/系统变量）、双击追加 `$P{id}`、数据源/数据集对话框。
- 图层：纸张头行+组件倒序行、眼睛切换 needPrint、重命名、拖拽重排（一次撤销）。

### 6.6 对外接口

- axum 服务监听 `0.0.0.0:8080`（`server.port` 可配）。
- REST：
  - `POST /api/ocr/recognize`、`GET /api/ocr/latest`、`GET /api/ocr/images/{ocrNo}?type=`
  - `GET /api/print/connect-test`、`POST /api/print/execute`、`GET /api/print/printers`、`GET /api/print/tasks/{taskId}/status`
  - `GET/POST /api/discovery/{peers,self,heartbeat,status}`（仅 `discovery.enabled=true` 注册）
- WebSocket：`/ws/ocr`（连接即推最新 + 订阅广播）、`/ws/print`、`/ws/discovery`（连接不推）；文本帧恒 JSON、二进制帧恒图片字节；消息 action 与 `ApiResult<OcrMessage>` 结构对齐；`/ws/print` execute 同步成功 `markPrinted`；非 JSON/无 action/未知 action 静默忽略。
- `ApiResult`：`{success, code, message, data}`；`ResponseCode` 全枚举对齐；**双轨响应**：Controller 正常返回恒 HTTP 200；`/api/print/execute` 与 WS `execute` 的 PrintException → 200/`ApiResult(false, e.errorCode, msg)`；仅逃逸到全局映射的异常用对应 HTTP 状态（400/40001 等）。
- `OcrMessage` 16 字段 + 顶层 `NON_NULL` 省略（嵌套结构不省略）；`PrintRequest` 线协议 21 字段（bytes 以 Base64 字符串传输）+ 2 个 @JsonIgnore 派生字段；时间格式：`ConnectTestResult.currentTime` 按 Jackson Date 实测样例、`PrintTaskResult.createTime/finishTime` 与 `PeerInfo.lastSeen` 为 epoch ms。

### 6.7 UI 信息架构

- 窗口：无边框自绘标题栏（置顶、最小化、最大化、关闭、用户菜单、许可/试用倒计时）、侧栏（Logo、搜索框、导航树、版本页脚、主题按钮、开发者工具按钮）、内容区；系统托盘（显示/退出）；关闭行为三态（首次询问、最小化托盘、退出）。
- 导航树（按角色过滤）：
  - 智标OCR：识别中心（默认）、标签模板、供应商、供应商物料、目标字段、识别日志
  - 打印管理：打印模板（列表 + 设计器）、打印机查询
  - 系统管理：[ADMIN] 用户管理、[ADMIN] 数据库查询、系统配置（所有角色可见）
- 启动流页面：许可激活、数据库配置、登录、开发者界面、加载。
- 会话域：登出/授权到期销毁主窗口、页面缓存与编辑态；每次登录按角色重建导航树。
- 自建控件与 Slint 能力矩阵（无边框窗口、托盘、表格、弹窗栈、快捷键、UI 缩放、可访问性）见 `docs/specs/06-ui-capabilities.md`。
- 页面清单、表格列、筛选、详情表单、弹窗行为见 7.5。

### 6.8 配置与日志

- 配置覆盖顺序：环境变量 `OPTILABEL_SERVER_PORT`/CLI > `data/optilabel.yml` > 内置默认。
- `application.yml` 等价物 → Rust `Config` 结构（内置默认值）：`server.port`、`print.*`、`discovery.*`、`app.*`、`app.license.*`。
- 外部覆盖文件 `data/optilabel.yml`（首次启动生成模板）；键名与默认值对齐原版，其中 `print.fonts-dir-path` 默认值改为 `data/fonts`。
- 日志：`./logs/optilabel.log`，自写 size+time 滚动 writer（10MB/按天/gzip/保留 30 天/总量 500MB），格式 `yyyy-MM-dd HH:mm:ss.SSS [thread] LEVEL logger:line - msg`；级别键对齐。

## 7. 精确规格（详见 `docs/specs/`）

七份参考规格由对源项目代码与测试的逐行分析及 2026-12-21 审核修订产出（审核修订段优先于正文），实现与审查均以其为准：

| 规格文件 | 覆盖内容 |
|---|---|
| `docs/specs/01-license-security.md` | 密钥派生、.lic 格式、校验流程、硬件指纹、试用与回拨、.dbpass、单实例、签发端（含 12-21 修订：私钥隔离、OSHI 管线、时间格式、运行期守卫） |
| `docs/specs/02-ui-data-contracts.md` | 表结构、枚举、仓储语义、Service 校验规则、配置键、UI 信息架构与全部页面交互、REST/WS 契约、日志（含 12-21 修订） |
| `docs/specs/03-print-domain.md` | PrintRequest、七引擎、模板解码、四指令生成器、PDF 渲染布局、条码、渲染矩阵、HTML→PDF、JS 表达式、COM 引擎、设计器、设备发现（含 12-21 修订） |
| `docs/specs/04-ocr-pipeline.md` | 识别管线、两级漏斗、标签块聚类、规则匹配、二维码三形态、EscapeExpressionProcessor、FuzzyTextMatcher、供应商/物料、目录监控、归档、引擎池、条码扫描、识别日志、配置键（含 12-21 修订） |
| `docs/specs/05-javacompat.md` | Java 正则方言（PCRE2 + replaceAll/分组引用层）、字符串原语（trim/isBlank/UTF-16 码元）、java.time 模式解析与 28 条日期模式 |
| `docs/specs/06-ui-capabilities.md` | Slint 能力矩阵：无边框窗口、托盘、自建控件、分页表格、弹窗栈、外部 crate、快捷键/隐藏入口、主题与缩放、会话域 |
| `docs/specs/07-rulegen-workbench.md` | 从图生成规则工作台：模块划分、交互、确认回填、合成/回显算法、测试策略 |

### 7.1 许可与启动安全规格（详见 `docs/specs/01-license-security.md`）

- **密钥**：AES 密钥 = SHA-256(`bR9nL3jZ8cF54k7xQ2mVwT6yH1pA`) 摘要（32 字节）；公钥为内嵌 392 字符 Base64（4×98 分片，原序拼接）。
- **.lic**：整文件标准 Base64 的 `{"encryptedData","signature"}`；`encryptedData` = Base64(`IV12||AES-256-GCM密文||tag16`)；`signature` = Base64(RSASSA-PKCS1-v1_5 + SHA-256 签明文 dataStr)；data JSON 字段 `machineFingerprint,maxInstances,expiresAt(epoch秒),issuedAt(epoch秒),issuer`。兼容未 Base64 的明文 JSON 顶层；拒绝旧版顶层 `data`。
- **校验**：解密→验签→过期（UTC `now.isAfter(expiresAt)` 为过期）→指纹（六键按序计数，≥2 命中）；`cachedValid` 缓存 false 也缓存；文件缺失不缓存；`getLicenseExpiry` 只解密不验签；`activateLicense` 校验通过后原样写入 `./data/license.lic`。
- **指纹**：`cpu/baseboard/system/bios/mac/disk` 六项原始值归一化后各自 SHA-256 hex，紧凑 JSON → Base64；`unknown-*` 占位同样参与；`isValid` 过滤 `unknown/none/default/n/a/not available/to be filled by o.e.m.`。Windows 采集用 WMI/注册表 API 复刻 OSHI 语义（ProcessorId、Win32_BaseBoard.SerialNumber、Win32_ComputerSystemProduct.UUID/Serial、Win32_BIOS 描述/版本/厂商、网卡 MAC 顺序、物理磁盘序列号）。
- **试用**：`app.license.trial-days` 默认 **30**、`expiry-warning-days` 30、`expiry-danger-days` 7；首装时间与 lastBoot 双写 `.dbpass` + `system_config`；回拨检测与倒计时文案按规格逐字对齐。
- **.dbpass**：`data/.dbpass`，`v2:` 前缀 + Base64(IV||ct||tag) GCM；兼容旧 ECB(AES-128) 读取并透明升级；字段 `dbName,dbUser,dbPassword,filePassword,firstInstallDate,lastBootTime`（Rust 版 `dbName` 映射为 SQLite 文件名）。
- **单实例**：`data/optilabel.lock` 文件锁（IO 异常降级放行）+ 端口探测（`server.port` 解析优先级：系统属性 > `data/optilabel.yml` > 默认 8080）；冲突弹窗 `应用已在运行` / `Opti-Label 已在运行，请从系统托盘打开或关闭后重试。` 后退出。
- **签发工具**：`ol-license-issuer` 复用同一加密实现，读取 `license-keypair/`（PKCS#8/X.509 DER 纯 Base64），参数 `fingerprint maxInstances [expiryDays=365]`，输出 `license.lic`。**私钥隔离（用户决策）**：私钥不进新仓库/构建目录/发布包；issuer 独立且不随主程序发布；缺 keypair 直接失败不自动生成；签发前校验 public-key.pem 等于主程序内嵌公钥；签发后自验签。
- **运行期与弱点**：运行期 30–60s 到期守卫；试用重置弱点保持原版行为并记入 `docs/parity/`；`maxInstances`/`license_info` 不消费；指纹 OSHI 管线细节、时间格式与字符串/Base64 语义见 01 规格审核修订与 05 规格。
- **P0 验收**：用源 `data/license.lic` 在本机指纹下验证 ≥2/6 匹配（若硬件项不同则以解包字段对比六项哈希）。

### 7.2 数据字典（详见 `docs/specs/02-ui-data-contracts.md` §A）

- 11 张表：`users`、`ocr_label_tpl`、`ocr_label_tpl_rule`、`ocr_label_tpl_sup`、`ocr_label_sup`、`ocr_label_sup_mtrl`、`ocr_label_field`、`ocr_log`、`printer_tpl`、`system_config`、`license_info`；统一审计 6 列（id/remark/created_by/created_at/updated_by/updated_at）。
- 关键约束：`users.username` 唯一；`ocr_label_tpl.code` 唯一；`ocr_label_tpl_rule(template_id,target_field)` 唯一；`ocr_label_tpl_sup(template_id,sup_id)` 唯一；`ocr_label_sup.code` 唯一；`ocr_label_sup_mtrl(sup_id,sup_mtrl_code)` 唯一；`ocr_label_field.field_code` 唯一；`system_config.config_key` 唯一；`license_info.machine_fingerprint` 唯一。
- 字段类型映射：Java `String`→TEXT/VARCHAR、`Boolean`→INTEGER(0/1)、`LocalDateTime`→TEXT `YYYY-MM-DD HH:MM:SS`、枚举→TEXT 存名称、`TEXT` 列原样。
- 启动种子：`ocr_label_field` 六项（lotno/批号、mf_date/生产日期、qty/数量、sup_mtrl_code/供应商物料编码、dc/日期码、sku_code/SKU编码），已存在跳过。
- 服务校验规则（模板唯一性与规则集签名全局唯一、用户最后管理员保护、供应商/物料/字段唯一性、Excel 导入错误文案）逐条对齐规格 §A5。
- 分页默认 `updated_at DESC`、pageSize 20（选项 10/20/50/100）、单列服务端排序。

### 7.3 OCR 管线规格（详见 `docs/specs/04-ocr-pipeline.md`）

- **并发**：识别信号量 3；条码单线程执行器；块精识别 3 线程；join 超时 30s。
- **两级漏斗**：N-Gram(2) 粗筛（非对称包含系数 ≥0.5，纯码轨模板保留，空候选回退全量）→ 标签块聚类（LabelBlockClusterer 系数）+ 块精识别（LabelRegionRecognizer 裁剪外扩 `max(8, 2%)`，面积 ≥50% 跳过）+ 块/全文双通道打分 → 归约（masterHitCount → score → priority 小优先）。
- **打分**：`masterHitCount` = 文字主规则命中 + 码轨模式 A 命中；每条启用规则 ocrValue/qrcodeValue 非空各 +1（每字段最多 2 分）；模式 B 共识选定不计分。
- **二维码**：模式 A 主正则首个命中；模式 B 全部规则单 `=>` 左段正则均命中；净化策略按模板覆盖/系统默认，剥离不可见格式字符（保留 Tab）。
- **提取**：`ocrExpression` 走 `RegexGroups.replaceGroupRefs`（`$$`、`$n`、`$name`，越界→空串）→ trim → escape 后处理；`qrcodeExpression` 无/单/双 `=>` 三形态。
- **EscapeExpressionProcessor**：普通 `search=>replace` 行（Java `replaceAll` 语义，逐行串联）先执行，`@date:` 最后执行；显式 `source=>target` 对按行序先试（支持 `epoch`/`epoch_ms`/java.time 模式含 `w` 周格式与时间后缀拆分）→ 裸目标自动识别（28 条模式 + 位数分流）→ 全落空保留原值。
- **供应商/物料/识别号**：三级稳定排序（identifier 包含 > featureRule 正则 find > priority 小优先，null 末位，过滤禁用）；物料反查码轨优先回退文字轨，候选供应商范围；识别号 `OCR-yyyyMMddHHmmss-xxxx`。
- **监控/归档**：200ms 防抖 + 稳定快照；归档冲突 `_1.._999`；归档目录默认 `<watch>/ocred_images`，相对路径相对监控目录；跳过归档子树。
- **引擎**：Paddle 三档位三件套 MNN 模型，3 实例池；OneOCR 两变体三件套，3 实例池；配置引擎不可用时阻断识别（不回退，提示在系统配置中切换引擎）。
- **条码**：rxing 逐格式独立扫描 + 瓦片/放大策略 + 文本去重；matrix 判定；结果 `{type,content,matrix,bbox}`。
- **识别日志**：识别号匹配模式 ALL/EXACT/CONTAINS/STARTS_WITH/MULTIPLE（`[,，]` 分割、忽略大小写）+ 状态；`markPrinted` 原子幂等。

### 7.4 打印域规格（详见 `docs/specs/03-print-domain.md`）

- **PrintRequest**：线协议 21 字段 + 2 个 @JsonIgnore 派生字段与 JSON 键对齐（bytes 以 Base64 字符串传输）；内容来源优先级 filePath > htmlData > jsonData > xmlData > pdfData > textData > imageData > svgData > labelTempData；同步（60s）/异步/回调三模式。
- **引擎分派**：PrtToolType 1–7；逻辑名→物理名 TTL 60s 缓存；指令类 `templateFormat` 显式才走模板生成，否则 `#key#` 字面量替换；错误码 4001/2461/2462/5000 与文案对齐。
- **指令生成**：四生成器逐语言输出规则、坐标/字号换算、分页与表头/边框变体、图片位图十六进制、转义规则——以源 Golden fixtures 逐字节对齐。
- **渲染/PDF**：CreatePdfUtil 分页与表格算法、组件绘制参数、字体解析（`data/fonts` TTF 优先，回退系统字体，最后内置 ASCII 字体）、文字换行/对齐/旋转/下划线、Page X of Y、JS 表达式；`CoordinateMode` 双模式与多联边距公式按 03 规格审核修订。
- **条码**：校验位补全、EAN/UPC 文字分组常量、静区/裁剪、旋转、DPI、paddingType；rxing 替代与差异清单。
- **渲染策略矩阵**：source × mode × contentToPdf 支持表；不支持→2462；重试仅 PDF 自绘路径（3 次、200/400ms、60s 超时）。
- **COM**：BarTender/CodeSoft 调用序列、重试、超时、错误文案、多列数据源。
- **设计器**：19 控件、属性面板全项、数据面板、图层、工具栏、快捷键、撤销栈、保存校验、序列化 round-trip、打印预览弹窗。
- **设备发现**：UDP 报文格式、mDNS TXT、Gossip 状态机与报文类型、配置默认值、事件语义。

### 7.5 UI 页面与交互规格（详见 `docs/specs/02-ui-data-contracts.md` §B）

- 框架：无边框窗口（75%×80% 初始、最小 1024×680，原生边缘缩放/双击最大化/WM_NCHITTEST）、自绘标题栏（用户菜单、倒计时、置顶/最小化/最大化/关闭）、侧栏 270px（Logo、搜索按钮与 `/`、导航树+拼音搜索、版本、主题、诊断入口）、托盘（tray-icon+muda）、关闭行为三态、F11 全屏；控件/快捷键/UI 缩放/可访问性见 `docs/specs/06-ui-capabilities.md`。
- 启动流 5 页：Loading、许可激活、数据库配置（三对密码+管理员，原子初始化）、登录（隐藏开发者入口 Ctrl+F1 / 右右左右）、开发者界面。
- OCR 页：识别中心（工具栏、左图/二维码/识别内容折叠区、右匹配数据/供应商下拉/字段区、打印流程与别名、历史恢复）、标签模板（列表+详情状态机+规则/关联供应商子表+从图生成工作台）、供应商、供应商物料、目标字段、识别日志。
- 打印页：打印模板（列表+设计器详情+新建/文件/测试打印弹窗）、打印机查询（本机+远程）。
- 系统页：用户管理（ADMIN）、数据库查询（SQLite 元数据，ADMIN）、系统配置 5 卡片（所有角色）。
- 弹窗与反馈：FormDialog、MessageDialog 四档、SearchDialog、ImagePreviewDialog（缩放 1–5/拖拽/双击复位）、AboutDialog、AppNotification（时长规则）；弹窗栈/焦点/键盘见 06 规格。
- 主题判定：浅色/深色 + 强调色 + 少量内置主题（Primer Light/Dark、Nord Light/Dark、Dracula、Cupertino Light/Dark），保留主题弹窗与持久化；UI 离散缩放 50–200 保留；不复刻 32 主题与外部 CSS 导入。
- 从图生成工作台：交互/状态机/回填按 `docs/specs/07-rulegen-workbench.md`。

## 8. 测试策略

- 单元测试：每个 crate 内 `#[cfg(test)]`，覆盖 javacompat（正则/字符串/日期）、规则引擎、指令生成、渲染布局、许可、配置解析、Excel 解析等。
- Golden 主 oracle：**优先把源 Java 测试断言与 fixtures 移植为 Rust 等价测试**（`src/test/resources/fixtures` 模板、四指令生成器输出、EscapeExpressionProcessor 24 格式、FuzzyTextMatcher、JsExpressionEvaluator、OcrNoGenerator、GossipMessage、UdpMessageCodec、Excel 导入、javacompat 正则/日期语料）；Java 侧一次性生成语料并提交为 fixtures；Rust 自建回归基线补充渲染图像像素哈希与 PDF 结构快照（LegacyPdf/Graphics 两模式）。开发期可选人工视觉比对。
- 引擎/设备测试：真实 OCR 模型、OneOCR（Appx）、BarTender/CodeSoft（ProgID）、实体打印均 env-gate 或 `#[ignore]`，缺失时 skip；管线集成用录制的 blocks/barcodes fixtures 保证确定性与固定时区。
- 集成测试：SQLCipher 建库/迁移/仓储 CRUD/级联删除/并发写/错钥与损坏分支、启动流（空 data 目录、无 ADMIN 修复）、识别管线、REST/WS 契约（含 PrintException 双轨、时间格式与 JSON fixture）、打印任务队列（Mock 打印后端 + 捕获字节）、目录监控补偿事件、存量 .lic 指纹匹配。
- UI：视图模型/状态机单测为主；Slint 冒烟（启动→激活→DB 配置→登录→主界面、页面切换、弹窗栈、设计器交互）；设计器几何/吸附/命令栈纯逻辑单测。
- 回归：每个阶段完成后 `cargo test --workspace` + `cargo clippy -- -D warnings` + `cargo fmt --check`；对源项目行为差异逐项记录在 `docs/parity/` 差异清单中。
- 子 Agent 审核：每个里程碑由独立审查子 Agent 对照本设计与源项目源码做差异审查。

## 9. 实施阶段

| 阶段 | 内容 | 验收 |
|---|---|---|
| P0 地基与冒烟 | 工作区骨架、Config、日志（自写滚动）、错误、javacompat 模块与 Golden；**构建冒烟**：rusqlite 0.43 + r2d2_sqlite 0.38 + SQLCipher（便携 cmake/nasm/perl）、ocr-rs（bindgen/libclang + MNN 下载/离线）、vendor oneocr-rs 双变体加载、windows 0.62 + webview2-com 0.39、pdfium/resvg；DB 迁移/仓储/PRAGMA、.dbpass、单实例、许可/指纹（含源 .lic 验证）、用户/认证；Slint 控件库垂直切片（无边框窗口、托盘、表格、弹窗栈、Toast、主题 token）；启动流（许可→DB 配置/校验→登录） | 可启动、可激活、可登录进主界面；全部构建冒烟通过 |
| P1 配置域 | 模板/规则/供应商/物料/字段 CRUD 页、标签模板详情状态机、Excel 导入与模板导出、系统配置 5 卡片、用户管理、数据库浏览（SQLite 元数据）、关于/关闭/主题/搜索弹窗、会话域与权限 | 全部配置页可用；Excel 导入/校验 Golden 对齐 |
| P2 OCR 域 | 规则引擎（javacompat 接入、qrtext 运行时）、引擎接入（ocr-rs/oneocr vendor/rxing/zbar 兜底）、识别管线、目录监控补偿、归档、日志服务、getLatestResult 历史恢复、预热、REST/WS OCR、识别中心页、识别日志页 | 真实图片端到端识别 + 推送 + 落库；规则/树评估 Golden 对齐 |
| P3a 模板与指令 | PrintPanel/PrintModel、三解码器、格式分派、四指令生成器、模板校验、winspool RAW、打印服务枚举 | 指令输出与源 Java fixtures 逐字节对齐 |
| P3b 渲染与 PDF | 布局 plan（LegacyPdf/Graphics）、字体解析与度量、条码生成（rxing/barcoders + 缺失码制自实现）、光栅后端、PDF（printpdf）、pdfium/resvg 光源、预览渲染 | 渲染像素/PDF 结构 Golden；两坐标模式测试通过 |
| P3c 打印引擎与接口 | PrintDispatcher、PrintTaskManager/回调、OPTI_LABEL 队列、DocDelivery、GDI 位图打印、REST/WS 打印、打印机查询页、打印模板列表页、测试打印/预览弹窗 | 模板可渲染/导出/打印到虚拟打印机（Microsoft Print to PDF）；接口契约测试通过 |
| P4 设计器 | 画布交互、选择/拖拽/缩放/吸附/对齐/层级/撤销重做、属性面板（含 fx 浮层）、图层面板、数据面板（数据源/数据集对话框）、工具栏、状态栏、快捷键、打印弹窗直调、保存校验 | 可视化设计模板并保存/回读一致；几何/吸附/命令栈单测通过 |
| P5 扩展能力 | BarTender/CodeSoft COM（含 BIFF8 写入器）、HTML→PDF（WebView2）、设备发现三协议、从图生成工作台（07 规格） | 各自单元/集成测试通过；真实设备验证清单交付 |
| P6 收尾 | 全量回归、差异清单逐项消除（不可消除项须用户签收）、打包脚本、性能/内存检查、文档 | 发布包 + 验收报告 |

每阶段内按「计划 → TDD 实现 → 子 Agent 审查 → 修复 → 回归」循环执行。

## 10. 风险与缓解

| 风险 | 缓解 |
|---|---|
| ocr-rs 构建需 cmake + bindgen（libclang）+ MNN 下载，环境缺 cmake/nasm | P0 构建冒烟；便携 cmake/nasm 放 Temp 工具目录；检查 LLVM/LIBCLANG_PATH；MNN 预编译产物离线缓存；失败评估 `mnn-dynamic` 或预编译产物 |
| SQLCipher（vendored OpenSSL）在 Windows 构建失败 | P0 冒烟（nasm/perl）；备选改为**应用层加密 + 普通 SQLite**（需重新评审；不用 libsql，其 encryption 非 SQLCipher 兼容） |
| oneocr-rs 上游 API 不足 | workspace vendor patched 版本；P0 双变体/图像输入冒烟；失败则自写 ~200 行 FFI 封装 |
| 正则/日期/字符串语义偏差 | `05-javacompat.md` 差分 Golden（Java 生成语料）；保存时显式报错不支持语法 |
| 渲染两套坐标系/分页偏差 | `CoordinateMode::{LegacyPdf, Graphics}` 参数化 + 各自 Golden（含多联边距、表格溢出） |
| COM 引擎无真实软件可测 | 抽象 `ComBackend` trait；晚绑定逻辑单测（IDispatch 调用序列以 Mock 捕获）；ProgID 未注册 skip；交付人工验证清单 |
| 实体打印机不可用 | 虚拟打印机（Microsoft Print to PDF）+ 后端 Mock；RAW 指令以字节 Golden 验证 |
| 指令/渲染与原版差异 | 优先移植源 Java 测试断言/fixtures 为 Rust 等价测试（主 oracle）；Rust 自建回归基线；开发期可选人工视觉比对；差异写入 `docs/parity/` 并逐项确认 |
| 缺失码制/扫描能力无现成库 | rxing/barcoders 覆盖已知范围；缺失码制自实现（零差异目标）；ZBar 兜底评估 zbar crate；不可消除项报备签收 |
| 设计器/工作台 Slint 交互复杂度 | 渲染与命中测试放 Rust 纯逻辑层，Slint 只做显示与事件转发；先做垂直切片验证 |
| 采购/进度低估 | 主代码 10.4 万行、设计器 1.47 万行基线；按阶段子 Agent 并行与审查 |
| 上下文超限 | 设计/计划/规格落盘 `docs/`；子 Agent 只读必要文件；按 crate 分派 |
| 许可证/密钥细节偏差 | 以源测试 Golden 向量逐项对齐；源 .lic 本机实测；签发→验证闭环测试 |

## 11. 留给实现者的决策

- 渲染器内部模块拆分与字体缓存策略（度量契约与坐标模式已定）。
- COM 晚绑定的具体封装形态（`IDispatch::Invoke` 辅助层设计，STA 线程与消息泵已定）。
- CSS 无关的主题 token 命名与组件样式细节。
- 设备发现各协议的具体 tokio 任务结构。
- 设备发现/COM/WebView2 的测试 gating 细节。
- 各阶段内部任务拆分与顺序（由 writing-plans 细化）。
