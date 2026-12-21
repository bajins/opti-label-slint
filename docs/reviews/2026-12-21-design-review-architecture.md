# 设计审核报告 — 架构与技术可行性（子 Agent 独立审核）

> 只读审核。结论：修改后批准（4 Blocker 需先修订）。

## Blocker

1. **OneOCR 引擎池与 oneocr-rs 0.1.0 API 不匹配**。设计要「SNIPPINGTOOL/PHOTOS 两变体、目录 data/oneocr/<变体>、每变体 3 实例池、recognizeImage 复用」；oneocr-rs 0.1.0 的 `OcrEngine::new()` 固定 `Library::new("oneocr.dll")`（裸名搜索），模型路径固定 `current_exe().parent()/oneocr.onemodel`，无变体/目录/内存图像参数；0.3.0 才加入 ImageInput，仍固定路径。证据：oneocr-rs v0.1.0 `src/ocr_engine.rs:36`、`get_model_path:228-243`。**建议**：自写约 200 行 FFI 封装（dll/onemodel 绝对路径 + RGBA 输入）或 fork oneocr-rs；至少 0.3.x；P0 双变体加载冒烟。
2. **打印架构缺少 PDF/SVG/HTML 光栅化，IMAGE 投递语义也不等价**。源 PDF 的 VECTOR/BITMAP/VECTOR_DRAW 经 PDFBox `PDFRenderer` 渲染，SVG 经 Batik，HTML 经 WebView 截图；设计只描述 PrintPanel GDI 位图，并把 PDF/PS/PCL/TEXT/IMAGE 一律映射 winspool RAW/TEXT。IMAGE 的 DocFlavor.PNG/JPEG 由 Java 打印服务转码，RAW 直送 PNG 到普通驱动会乱码。证据：`PdfRenderStrategy.java:129/141`、`SvgRenderStrategy.java`、`HtmlGraphicsStrategy.java:36`、`DocDeliveryStrategy.java:95-150`。**建议**：引入 pdfium-render（pdfium.dll）或 WebView2 打印 PDF/HTML；resvg 渲 SVG；IMAGE 走 GDI StretchDIBits；重画支持矩阵。
3. **rusqlite 0.44 与 sqlx SQLite 无法同二进制链接**。rusqlite 0.44 → libsqlite3-sys ^0.41；sqlx-sqlite 0.9.1 要求 >=0.30.1,<0.41；libsqlite3-sys 声明 `links="sqlite3"`，Cargo 禁止两版本同链。r2d2_sqlite 0.38 要求 rusqlite ^0.43。**建议**：sqlx 只开 MySQL/PostgreSQL，SQLite 数据集复用 rusqlite 池；或统一 rusqlite 0.43 + r2d2_sqlite 0.38；P0 用 `cargo tree -d`/链接冒烟验证。
4. **OCR 规则引擎未选定兼容 Java 的正则实现**。规则生成器会生成 Java 前瞻命名组 `(?=(?<name>...))`，Rust regex 不支持 lookaround；Java `\d/\w` 默认 ASCII、`$` 可匹配末尾换行前；`replaceAll` 语义（`$n`、反斜杠）不同。证据：`QrTemplateComposer.java:153/321`、`RegexComposer.java:242/260`、`RegexGroups.java:312`。**建议**：fancy-regex 或 PCRE2，统一 ASCII 字符类，自实现 Java 替换/分组引用层，Java Golden 对照，P0/P1 验收。

## Major

1. **规模基线严重低估**：主代码实测 338 文件 / 103,628 行（609 是含 271 个测试文件的总数）；view 层 111 文件 / 44,888 行，设计器 14,713 行，测试 13,272 行。更正基线，增加「Slint 控件库/表格/弹窗」工作流。
2. **P1 先于 P2/P3 导致返工**：P1 端到端识别依赖模板/规则/供应商 CRUD（P2），识别中心打印还依赖 P3 PrinterTpl/PrintService。**建议**：P1 前置最小配置 CRUD 或导入工具，并明确打印按钮 stub 边界。
3. **线程模型自相矛盾且可能阻塞 tokio**：设计写「OCR 单线程串行」，spec 04 为识别信号量 3、块精识别 3 线程。**建议**：专用 blocking 池/spawn_blocking + 信号量 3，明确引擎借还顺序。
4. **SQLite 连接语义缺失**：未设计每连接 `PRAGMA key/foreign_keys=ON/journal_mode=WAL/busy_timeout`；SQLite 默认 FK 不生效且无 ON DELETE CASCADE；并发写会 SQLITE_BUSY。**建议**：r2d2 自定义 ConnectionCustomizer，仓储显式级联删除，P0 并发写测试。
5. **Paddle 方向分类模型被遗漏**：源引擎每实例传 `PP-LCNet_x1_0_doc_ori.mnn`（`RustPaddleOcr.java:68/335/805/817`）。**建议**：加入 ori 模型与阈值配置。
6. **Java `@date:` 模式无实现方案**：chrono 格式语言不兼容；需实现 Java 模式翻译/自定义解析器，28 条自动识别模式做 Java Golden。
7. **外部 JSON 契约细节缺失**：Jackson 把 `labelTempData`/`pdfData` byte[] 序列化为 Base64（`PrintRequest.java:37/94`），Rust `Vec<u8>` 默认是数字数组；`requestTimeZone`、`ConnectTestResult.currentTime`、`PrintTaskResult.createTime` 格式未定义。**建议**：字节数组 base64 serde，逐字段契约测试。
8. **Slint 能力缺口未交代**：无边框窗口需原生 hit-test/拖动（winit `drag_window()` 或 WM_NCHITTEST）、文件/文件夹选择（rfd）、剪贴板（arboard）、打开主页（open）、DevTools 无等价物、`system-tray` feature 与软件渲染回退未列；`window` 的 startSystemMove 缺失。**建议**：补依赖与 P0 垂直切片验证。
9. **PDF 文字度量一致性只有目标没有机制**：printpdf 不做 shaping；必须用 cosmic-text 的 shaping/advance 生成逐行/逐字位置再写入 PDF，否则光栅与 PDF 版式不等价。**建议**：共享「布局 run + glyph 位置」接口，双后端消费同一 run，PDF Golden 覆盖 CJK/旋转/字距。
10. **码制缺口与工作量被低估**：rxing 0.9.4 编码无 Code11、MSI、Standard 2 of 5、POSTNET、Royal Mail CBC、USPS IM；Code39/93 Extended、UCC/GS1-128 需包装。**建议**：P3 就排入实现与测试向量，Royal Mail/USPS IM 单独估时并预留签收差异。
11. **日志滚动行为不等价**：spec C6 要求 10MB+按天+gzip+30 天+500MB 总上限；tracing-appender 只支持按时间滚动。**建议**：自写 size+time 滚动 writer 或 rolling-file 类库。
12. **退出/取消生命周期缺失**：无统一 shutdown；COM 30s/60s 超时无法取消阻塞 IDispatch，线程会被永久占用。**建议**：shutdown coordinator + 每请求可弃线程/独立 helper 进程。
13. **存量许可兼容缺少验收项**：指纹采集 OSHI 与 Rust 实现顺序可能不同。**建议**：用源 `data/license.lic` 做本机指纹 ≥2/6 的 P0 测试。
14. **测试策略不足以证明完整对齐**：源 271 测试文件/13,272 行；只做自建 Golden。**建议**：优先移植指令生成、escape/date、正则、模板打分、Excel 导入的源 fixtures，Java 基线一次性生成并提交。
15. **构建前置与备选方案判断不完整**：ocr-rs 2.4.1 build.rs 无条件 bindgen（需 libclang）、MNN prebuilt 从 GitHub Releases 下载（设计只提 cmake/nasm）；`libsql` encryption 非 SQLCipher 兼容且 API 不同。**建议**：P0 增加 LLVM/LIBCLANG_PATH/离线 prebuilt 检查；备选改应用层加密+普通 SQLite，而非 libsql。

## Minor / 核对通过

- 核对通过：`OcrLabelSupMtrl` 唯一约束确为 `(sup_id, sup_mtrl_code)`；`OcrLabelTplRule`、`OcrLabelTplSup` 一致。
- 设计写 OcrMessage「17 字段」，源码为 16。
- 时间统一 `YYYY-MM-DD HH:MM:SS` 与源 DB 高精度 LocalDateTime、`.dbpass` 的 `LocalDateTime.toString()` 不一致；分页按秒级文本排序需加 id 次序键。
- 设计 `assets/ 字体` 与 4.5/4.6、用户决定「fonts 放 data」矛盾，应删除。
- 「系统属性 server.port」在 Rust 无对应，应定义环境变量/CLI。
- 系统配置限制为 ADMIN 为误（源仅用户管理/数据库查询限 ADMIN）。
- 未覆盖拼音导航搜索（`Nav.java:83-94`）与主题缩放 50–200；DevToolsFX 无等价实现。
- 数据库查询页 SQLite 无表注释，需硬编码注释表或接受空注释。
- Excel 导入模板导出需 rust_xlsxwriter（设计仅在 COM 多列提到）。
