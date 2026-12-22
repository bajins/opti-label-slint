# 差异与已知弱点清单（parity）

> 每项记录：编号、描述、来源、原因、用户签收状态。实现中发现不可消除项追加于此，并在 P6 由用户签收。

| # | 描述 | 原因/性质 | 状态 |
|---|---|---|---|
| P-01 | 删库重配可重置试用首装时间（`saveDbConfig` 写 now） | 保持源项目行为（用户决策 2026-12-21） | 已签收（用户决策） |
| P-02 | PDF/SVG/HTML 源的自绘打印改为打印 DPI 光栅（pdfium / resvg / WebView2 → GDI 位图），非源 PDFBox 矢量直送 | 平台渲染栈差异；视觉等价，DPI 可按需提高 | 待 P6 签收 |
| P-03 | HTML→PDF 由 WebView2 渲染（原 Flying Saucer/OpenHTMLtoPDF）：非良构 HTML 容忍度与分页可能不同 | 渲染引擎差异 | 待 P6 签收 |
| P-04 | 主题精简为浅/深 + 强调色 + 少量内置主题，无外部 CSS 导入 | 用户已确认的设计判定 | 已签收（设计） |
| P-05 | 不兼容 H2 JDBC URL 数据源 | DATABASE 只支持 SQLite/MySQL/PostgreSQL（用户决策） | 已签收（用户决策） |
| P-06 | 数据库查询页表/列备注为空或来自硬编码注释字典（SQLite 无 REMARKS） | 引擎差异 | 待 P6 签收 |
| P-07 | JavaFX DevTools 按钮替换为「诊断」信息入口 | 平台差异 | 待 P6 签收 |
| P-08 | ZBar 二维兜底（QR/SQCode）若 zbar crate 不可行则缺失 | 依赖评估后定 | 待评估 |
| P-09 | Excel 公式求值若 calamine 缓存值不足则部分公式不重算 | 库能力差异 | 待评估 |
| P-10 | 源 `LicenseActivationView` 首屏文案顺序等已知小怪癖按源保留 | 对齐原版 | 已签收（设计） |
| P-11 | 正则行终止符语义：Java 默认 `$` 匹配 CR/CRLF/NEL/U+2028 前且 `.` 不匹配这些字符；pcre2 0.2 默认 newline=LF（crate 仅暴露 ANYCRLF），`$`/`.` 对 CR、U+2028 等行为不同 | 正则引擎默认差异；P2 规则匹配前用 Java Golden 夹具核对，必要时经 pcre2-sys 设置 `PCRE2_NEWLINE_ANY` | 待 P2 评估（2026-12-21 Java 25 实测确认差异） |
| P-12 | 零宽正则全局替换的推进单位：Java 按 UTF-16 码元推进可拆开代理对；Rust `String` 无法表示孤立代理，按 Unicode 码点推进 | 语言字符串表示差异；仅影响非 BMP 文本上的零宽匹配替换 | 待 P6 签收 |
| P-13 | 分页/模板启用池稳定次序：分页排序同值追加 `id DESC`；`findEnabled` 在 `priority ASC` 后追加 `id ASC`；子表一律 `id ASC`（源同值次序未定义） | 源同值次序未定义，补充确定性排序 | 待 P6 签收 |
| P-14 | 关键词模糊搜索使用 SQLite `LOWER()`（仅 ASCII 大小写折叠；绑定前 keyword 转小写）；中文无大小写、非 ASCII 拉丁字母与源 `Locale.ROOT` 有差异 | SQLite 内置大小写折叠范围差异 | 待 P6 签收 |
| P-15 | 系统配置卡片 4「默认打印机」下拉在 P1 使用 `EmptyPrinterLister` 空列表，打印机枚举在 P3a 接入 | 阶段边界：打印机枚举能力尚未接入 | 待 P6 签收 |
| P-16 | 系统配置卡片 1 文件夹监控在 P1 使用 `UnavailableFolderWatch` 占位（启动失败 `监控启动失败: 文件夹监控模块尚未接入`）；P1 不实现登录自动恢复监控与登录后自动隐藏入托盘，P2/P3c 接入 | 阶段边界：文件夹监控模块尚未接入 | 待 P6 签收 |
| P-17 | 标签模板「从图生成」在 P1 仅保留入口（含 VIEW 只读打开）与占位弹窗（正文 `从图生成工作台将在后续版本提供`），工作台在 P5 接入 | 阶段边界：规则生成工作台尚未接入 | 待 P6 签收 |
| P-18 | 关于弹窗「Rust 版本」显示 `rustc --version` 首行 trim（构建脚本注入，失败 `unknown`）；操作系统显示简化为 `Windows（x86_64）` 风格（无 FFI），源为 `os.name os.version（os.arch）` 与 `java.version（java.vendor）` | 平台信息获取方式差异，避免引入额外 FFI | 待 P6 签收 |
| P-19 | 供应商删除由服务层前置预检：模板关联报 `供应商已被标签模板关联，无法删除`，物料关联报 `供应商已被供应商物料引用，无法删除`（源为数据库外键异常消息透传） | 服务层显式预检替代数据库外键异常透传 | 待 P6 签收 |
| P-20 | Excel HSSF 由 calamine 读取；`DateTime` 单元格以十进制 Excel 序列号文本输出、`DateTimeIso`/`DurationIso` 原样输出、数字无科学计数法；复杂显示格式/公式缓存与 POI `DataFormatter` 存在差异 | 表格解析库能力差异 | 待 P6 签收 |
| P-21 | 供应商物料同 `(sup_id, sup_mtrl_code)` 不同 `mtrl_code`：源 `importAll` 注释/规格曾称合法新记录，但实体唯一约束使实际 flush 抛 DB 异常；Rust 统一按行级错误聚合阻止整批（规格 A5 已同步修订） | 依据实体唯一约束统一为行级错误（裁决口径） | 待 P6 签收 |
| P-22 | 可空文本落库口径：仅零长度空串写 NULL（`None`），不 trim 表达式/标识/特征（仅空格保留 `Some(" ")`）；`remark` 先 `java_trim`；签名 `None≡""` 不 trim；清除 `image_path` 空串写 NULL（源 JPA 可能存空串，读取语义等价） | 源 JPA 空串/NULL 语义差异，读取语义等价 | 待 P6 签收 |
| P-23 | OneOCR 可用性检查 P1 仅检查 `{data_dir}/oneocr/<变体>/` 三件套，不探测 Windows Appx 安装目录；Appx 回退随 P2 引擎接入补齐 | 阶段边界：OneOCR 引擎接入在 P2 | 待 P6 签收 |
| P-24 | 会话登出/到期采用 P0 单窗口清空全部会话态（页面缓存、编辑态、弹窗栈、Toast、待处理任务、代际、Shell 状态、调用 `watch_port.stop()`），不销毁重建窗口；源为销毁主窗口后重建 | 单窗口架构差异，会话态清空语义等价 | 待 P6 签收 |
| P-25 | 导航搜索使用 Rust `pinyin = "=0.10.0"` 生成拼音全拼/首字母，匹配标题、简单类名（如 `OcrMatchView`）与关键词（`sys`），未包含 Java 全限定类名（`com.bajins...`）；拼音库对多音字/非中文字符处理与源 tinypinyin 可能存在细微差异 | 拼音库实现差异 | 待 P6 签收 |
