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
| P-08 | ZBar 二维兜底（QR/SQCode）若 zbar crate 不可行则缺失 | 依赖评估后定 | 已由 rxing 网格兜底覆盖（见 P-35） |
| P-09 | Excel 公式求值若 calamine 缓存值不足则部分公式不重算 | 库能力差异 | 待评估 |
| P-10 | 源 `LicenseActivationView` 首屏文案顺序等已知小怪癖按源保留 | 对齐原版 | 已签收（设计） |
| P-11 | 正则行终止符语义：Java 默认 `$` 匹配 CR/CRLF/NEL/U+2028 前且 `.` 不匹配这些字符；pcre2 0.2 默认 newline=LF（crate 仅暴露 ANYCRLF），`$`/`.` 对 CR、U+2028 等行为不同 | 正则引擎默认差异；P2 规则匹配前用 Java Golden 夹具核对，必要时经 pcre2-sys 设置 `PCRE2_NEWLINE_ANY` | 待 P2 评估（2026-12-21 Java 25 实测确认差异） |
| P-12 | 零宽正则全局替换的推进单位：Java 按 UTF-16 码元推进可拆开代理对；Rust `String` 无法表示孤立代理，按 Unicode 码点推进。UTF-16 截断（`rule::fuzzy::extract_value` 与 `rule::fuzzy::extract_near_anchor`）落在非 BMP 代理对中间时，Java 保留孤立代理（后续编码显示为 `?`），Rust `from_utf16_lossy` 产 U+FFFD；仅显示级差异 | 语言字符串表示差异；仅影响非 BMP 文本上的零宽匹配替换与截断显示 | 待 P6 签收 |
| P-13 | 分页/模板启用池稳定次序：分页排序同值追加 `id DESC`；`findEnabled` 在 `priority ASC` 后追加 `id ASC`；子表一律 `id ASC`（源同值次序未定义） | 源同值次序未定义，补充确定性排序 | 待 P6 签收 |
| P-14 | 关键词模糊搜索使用 SQLite `LOWER()`（仅 ASCII 大小写折叠；绑定前 keyword 转小写）；中文无大小写、非 ASCII 拉丁字母与源 `Locale.ROOT` 有差异 | SQLite 内置大小写折叠范围差异 | 待 P6 签收 |
| P-15 | 系统配置卡片 4「默认打印机」下拉在 P3a 已接入真实 Winspool 枚举（`WinPrinterLister`）；`EmptyPrinterLister` 仅保留给测试注入与未装配场景 | 阶段边界已消除：P1 空列表由 P3a 真实枚举替换；枚举差异见 P-77 | 待 P6 签收 |
| P-16 | 系统配置卡片 1 文件夹监控已在 P2 接入真实 `FolderWatchService`（`SwappableFolderWatch` 绑定；服务未就绪期间仍返回 `文件夹监控模块尚未接入`）；登录后自动恢复监控与自动隐藏入托盘已实现（隐藏机制差异见 P-36） | 阶段边界已消除：P1 占位由 P2 真实监控替换 | 待 P6 签收 |
| P-17 | 标签模板「从图生成」在 P1 仅保留入口（含 VIEW 只读打开）与占位弹窗（正文 `从图生成工作台将在后续版本提供`），工作台在 P5 接入 | 阶段边界：规则生成工作台尚未接入 | 待 P6 签收 |
| P-18 | 关于弹窗「Rust 版本」显示 `rustc --version` 首行 trim（构建脚本注入，失败 `unknown`）；操作系统显示简化为 `Windows（x86_64）` 风格（无 FFI），源为 `os.name os.version（os.arch）` 与 `java.version（java.vendor）` | 平台信息获取方式差异，避免引入额外 FFI | 待 P6 签收 |
| P-19 | 供应商删除由服务层前置预检：模板关联报 `供应商已被标签模板关联，无法删除`，物料关联报 `供应商已被供应商物料引用，无法删除`（源为数据库外键异常消息透传） | 服务层显式预检替代数据库外键异常透传 | 待 P6 签收 |
| P-20 | Excel HSSF 由 calamine 读取；`DateTime` 单元格以十进制 Excel 序列号文本输出、`DateTimeIso`/`DurationIso` 原样输出、数字无科学计数法；复杂显示格式/公式缓存与 POI `DataFormatter` 存在差异 | 表格解析库能力差异 | 待 P6 签收 |
| P-21 | 供应商物料同 `(sup_id, sup_mtrl_code)` 不同 `mtrl_code`：源 `importAll` 注释/规格曾称合法新记录，但实体唯一约束使实际 flush 抛 DB 异常；Rust 统一按行级错误聚合阻止整批（规格 A5 已同步修订） | 依据实体唯一约束统一为行级错误（裁决口径） | 待 P6 签收 |
| P-22 | 可空文本落库口径：仅零长度空串写 NULL（`None`），不 trim 表达式/标识/特征（仅空格保留 `Some(" ")`）；`remark` 先 `java_trim`；签名 `None≡""` 不 trim；清除 `image_path` 空串写 NULL（源 JPA 可能存空串，读取语义等价） | 源 JPA 空串/NULL 语义差异，读取语义等价 | 待 P6 签收 |
| P-23 | OneOCR 可用性检查 P1 仅检查 `{data_dir}/oneocr/<变体>/` 三件套，不探测 Windows Appx 安装目录；P2 已在管线配置端口与系统配置页卡片 2 切换到带 Appx 回退的目录发现 | 阶段边界已消除：P2 支持仅经 Appx 安装的 OneOCR | 待 P6 签收 |
| P-24 | 会话登出/到期采用 P0 单窗口清空全部会话态（页面缓存、编辑态、弹窗栈、Toast、待处理任务、代际、Shell 状态、调用 `watch_port.stop()`），不销毁重建窗口；源为销毁主窗口后重建 | 单窗口架构差异，会话态清空语义等价 | 待 P6 签收 |
| P-25 | 导航搜索使用 Rust `pinyin = "=0.10.0"` 生成拼音全拼/首字母，匹配标题、简单类名（如 `OcrMatchView`）与关键词（`sys`），未包含 Java 全限定类名（`com.bajins...`）；拼音库对多音字/非中文字符处理与源 tinypinyin 可能存在细微差异 | 拼音库实现差异 | 待 P6 签收 |
| P-26 | 系统配置卡片 1「归档目录」浏览初始目录回退顺序：依次取当前归档目录（存在）→其父目录（存在）→当前监控目录（存在）→无初始目录；源仅在归档输入为空白时回退监控目录 | 按 P1 简报优先级链实现，便于归档目录缺失时从相邻目录定位 | 待 P6 签收 |
| P-27 | 数据库查询页右键数据表项会先选中该表并触发字段详情加载（源右键「复制表名」直接取命中表名，不切换选中/不加载列）；表清单与字段详情共用同一加载态标识 | Slint 回调无表名参数且需保证右键目标与选中态一致（副作用为额外加载字段详情） | 待 P6 签收 |
| P-28 | 供应商物料导入混合错误按 Excel 行号稳定排序聚合（同一行内保持重复→供应商不存在→物料对冲突的收集顺序）；源按校验阶段顺序输出 | 按行号聚合可在混合错误场景给出一致的逐行明细；阻止整批与错误内容不变 | 待 P6 签收 |
| P-29 | 标签模板详情参考图缩略图固定 200×140、`image-fit: contain` 显示；源按宽 200 `fitWidth` 等比决定高度 | Slint 固定布局尺寸，保证详情卡片视觉稳定 | 待 P6 签收 |
| P-30 | 通用消息弹窗细节：详情折叠按钮文案为「展开详情/收起详情」（源为三点图标按钮）、无标题图标（按类型着色标题）、危险确认横幅使用 `Theme.danger` 边框与文字；关于/从图生成占位/消息弹窗由 Slint 自绘，单「关闭」弹窗 Esc 与 Enter 均等价点击「关闭」 | Slint 自绘控件与 JavaFX 图标/主题差异，交互语义等价 | 待 P6 签收 |
| P-31 | 图片预览加载失败提示为 `图片预览加载失败: {LoadImageError}`（Slint 固定错误文本 `The image cannot be loaded`），源为 Java 加载异常消息 | 图片解码栈差异导致错误文本不同 | 待 P6 签收 |
| P-32 | 标签模板关联供应商弹窗校验错误在表单底部逐条红色展示（源为字段级校验装饰 + 警告通知，且编辑标识/优先级时立即刷新）；候选供应商由后台 `find_enabled` 异步加载，打开瞬间可能短暂显示空候选/「无匹配项」 | Slint 表单统一错误列表展示与异步候选加载实现差异 | 待 P6 签收 |
| P-33 | 分页表格右键菜单浮层仅覆盖表格根区域，点击表格外不会立即关闭（由切换页面、数据/列变化、菜单再次打开或会话重置关闭）；菜单打开期间 Tab 不关闭菜单，键盘由组件焦点域经 Rust 状态机桥接 | 菜单作为组件根内浮层的架构限制，避免跨组件全局遮罩 | 待 P6 签收 |
| P-34 | 表单弹窗校验错误以底部红色列表逐条展示（源为字段级红色边框/ValidationSupport 提示）；用户表单密码显示/隐藏切换使用文字按钮「显示/隐藏」（源为眼睛图标） | Slint 自绘表单控件样式差异，校验文案与提交行为一致 | 待 P6 签收 |
| P-35 | 条码扫描仅保留 rxing 主扫，不引入 ZBar/BarLeader 原生依赖；源 ZBar 二维兜底（QR-Code/SQ-Code）改由 rxing 的 QR/DataMatrix 瓦片网格兜底覆盖，不补扫 SQ-Code 专有格式 | 原生依赖收敛；rxing 无 SQ-Code 解码器，网格兜底提升密集小码召回 | 待 P6 签收 |
| P-36 | 登录后自动隐藏到托盘不使用源 `TrayManager.hideToTray()`，改为 `window.window().hide()`；仅当自动恢复监控无警告（`Clean`/`Started`）且窗口关闭行为为 `HIDE_TO_TRAY`、托盘可用（`tray-available`）时隐藏，任何警告弹窗均保持窗口可见；隐藏后托盘图标/菜单仍由既有托盘实现负责恢复窗口 | 平台差异：Slint 原生窗口隐藏替代 JavaFX 托盘管理器封装 | 待 P6 签收 |
| P-37 | 识别中心打印在 P2 使用 `UnavailablePrintPort` 占位（提示 `打印模块尚未接入`），仅校验打印机/模板/至少一个非空字段值；模板引擎类型、模板内容与模板文件存在性校验延后 P3c；`EmptyPrinterLister` 在 P3a 前返回空打印机列表，打印按钮实际保持禁用 | 阶段边界：真实打印链与打印机枚举尚未接入 | 待 P6 签收 |
| P-38 | 识别中心打印模板下拉仅显示模板名称，缺少源 `名称（ENGINE_TYPE）` 后缀 | `PrinterTplOption` 仅含 id/name，完整 `PrinterTpl` 实体在 P3a 接入 | 待 P6 签收 |
| P-39 | 识别完成事件对识别中心缓存页统一应用（页面不在前台也刷新并提示失败），源页面仅在场景挂载期间订阅事件、重新进入时恢复历史；识别完成事件按识别开始时的会话代际登记，登出后旧会话事件不会进入下一次登录的 UI 队列；WebSocket 广播不受登录态过滤（与源服务端一致） | 单窗口缓存页架构差异；回到页面时展示结果一致 | 待 P6 签收 |
| P-40 | 识别中心图片预览加载失败提示使用路径文案 `图片预览加载失败: {path}`，源同时可能展示 Java 解码异常消息 | 图片解码栈差异导致异常文本不同 | 待 P6 签收 |
| P-41 | 打印成功后 `mark_printed` 回写失败仅记录告警并仍提示打印成功，源在回写异常时走打印失败提示 | 打印已成功，日志时间缺失不影响业务追溯主链路（与 `OcrLogService::mark_printed` 设计一致） | 待 P6 签收 |
| P-42 | 识别日志表格仅「打印时间」列可排序；源 `OcrLogView` 的状态列（显式 sortKey `status`）与审计四列（`PropertyValueFactory`）也可排序；识别号/路径/OCR 结果/二维码结果/匹配数据两侧均不可排序 | P2 分页表未为状态与审计列声明排序键；筛选、分页与打印时间排序语义一致 | 待 P6 签收 |
| P-43 | 二维码输入框回车提交后未全选输入框（源 `onSubmitQrcode` 提交后与识别结果回填后均 `selectAll`，从外部点击进入输入框时也全选），下一枪扫码的覆盖体验不同 | Slint TextArea 未暴露选区控制；提交与待用码登记语义一致 | 待 P6 签收 |
| P-44 | 目录监控以 notify `RecommendedWatcher` 单根递归注册，并在事件/扫描两层过滤归档子树（源为逐目录注册 WatchKey）；事件溢出/丢失时根目录全量重扫。符号链接：扫描层用 `DirEntry::metadata` 判断目录、不主动下钻目录链接，事件层 `is_dir/exists` 跟随链接，notify 递归遍历是否穿过链接由平台后端决定，未做链接专项测试；源 `walkFileTree` 默认不跟随 | 递归注册 + 两层过滤可避免逐目录注册失败与新建子树空窗；链接语义存在未验证差异 | 待 P6 签收 |
| P-45 | 归档移动以 `create_new` 原子占位目标，先 `fs::rename`，跨卷（`CrossesDevices`）回退复制+删除，目标已存在时拒绝覆盖（对齐 Java `Files.move` 无 `REPLACE_EXISTING`）；Windows 路径前缀比较大小写敏感（源 `WindowsPath` 不敏感）；删除源文件失败可能残留目标副本；占位文件崩溃窗口与复制路径不保留源时间戳 | 平台移动/路径语义差异；主链路（同卷重命名、冲突序号、归档目录跳过）一致 | 待 P6 签收 |
| P-46 | OneOCR 可用性探测 `ol_ocr::engine::oneocr::find_native_dir/is_available` 在分发目录缺失时可能启动 PowerShell 查询 Appx（10s 超时）并把 WindowsApps 三件套复制到 `{data_dir}/oneocr/<变体>`；源可用性检查只读、复制发生在引擎构造。`SystemConfigService::is_ocr_engine_available` 保留 P1 只读语义，P2 管线配置端口与系统配置页卡片 2 使用带 Appx 回退的新函数；Appx 查询结果仅缓存非空结果，超时/失败下次重查，首次调用仍可能有时延 | 可用性检查与目录复用的阶段边界调整，便于仅经 Appx 安装的环境直接使用 | 待 P6 签收 |
| P-47 | Paddle 引擎经 ocr-rs 2.4.1（MNN prebuilt）识别，模型目录固定 `{data_dir}/paddleocr/models` 并校验 det/rec/keys 与方向模型 `PP-LCNet_x1_0_doc_ori.mnn`；档位池 3 实例、切档整池重建。ocr-rs 输出行排序/置信度与源 Java native 可能细微差异；条码为 rxing 0.9.4 复刻 ZXing 多码/瓦片策略，扫描细节与结果点舍入存在实现差异（既有 fixture 与真实引擎测试覆盖主路径） | 引擎与扫描库实现差异；真实 Paddle/OneOCR 冒烟已通过 | 待 P6 签收 |
| P-48 | 管线新增内部失败文案 `识别执行异常`（阻塞任务 panic/JoinError 罕见路径）；`ol-ocr::pipeline::SYSTEM_ACTOR` 与 `ol_core::model::SYSTEM_ACTOR` 同为 `"system"`（应用装配使用 ol-core 常量）；识别完成/失败事件无论识别中心是否在前台都广播并进入 UI 事件队列（源页面仅在场景挂载期间订阅） | 内部兜底文案与事件分发架构差异；失败事件仍落 FAILED 日志并推送 | 待 P6 签收 |
| P-49 | REST/WS JSON 边界：`/api/ocr/recognize` 仅接受 JSON 对象，null/数组/字符串等按 400/40002 拒绝；数字/布尔型 `imagePath`/`ocrNo`/`type` 不转字符串（按缺失处理）；缺失或错误 `Content-Type` 由 axum JSON 提取器拒绝为 400/40002（Spring 可能 415 或 500）；`Content-Disposition` 把 `ocrNo` 原样拼入，非 ASCII 等非法头值时退化为裸 `inline` | 框架 JSON/HTTP 头语义差异；正常请求与错误码双轨契约一致 | 待 P6 签收 |
| P-50 | 识别中心小差异：匹配分数用 Rust `{:.2}`（半偶舍入），源 `String.format("%.2f")` 为 HALF_UP；手工扫码失败时控制器以「二维码匹配失败」兜底提示，管线同时发布失败事件由页面按「识别失败」应用，二者按识别号去重、极少数场景提示前缀不同；打印机与打印模板选项在同一后台任务加载，任一失败两者一起置空；打印模板下拉无引擎类型后缀见 P-38 | Slint 数值格式化与异步事件/选项加载架构差异；正常提示与打印数据构建一致 | 待 P6 签收 |
| P-51 | 识别日志详情只读：Slint 弹窗 Tab 始终回到「关闭」按钮，只读字段不在 Tab 焦点循环（源 JavaFX 表单可 Tab 遍历）；`OcrLogDetailState.visible` 仅为状态镜像，实际可见性由 `DialogState.kind == 11` 控制 | 自绘弹窗焦点管理与状态分层差异，关闭/Esc/Enter 语义一致 | 待 P6 签收 |
| P-52 | 真实引擎/条码集成测试以 `#[ignore]` 门控（`OL_PADDLE_MODEL_DIR`/`OL_ONEOCR_DIR`/`OL_OCR_TEST_IMAGE`）；默认与源项目内 OneOCR 路径仅做只读三件套检查后直接使用（分发包命中时不会触发 Appx 复制），仅显式指向其他可写目录才允许 Appx 回退复制；显式 Paddle 模型目录支持 data 根/标准模型目录，非标准直接模型目录暂存到 `%TEMP%`；无模型/OneOCR 环境跳过，不阻断 CI；显式配置但资源无法解析时直接失败 | 原生模型与 Appx 组件不适合纳入默认 CI，且测试必须保持源项目只读；本机真实冒烟结果见 `docs/build-notes.md` | 待 P6 签收 |
| P-53 | 条码识别每次请求派生独立 worker 线程，经进程级互斥串行（源为单线程执行器排队）；超过 30s join 上限后调用方降级无条码继续，后台线程完成扫描后自然退出；共享原图以 `Arc` 传递避免深拷贝。代价：病态超长扫描叠加持续请求时 worker 线程数可增长 | 线程模型差异；正常负载下保持单线程串行与降级语义 | 待 P6 签收 |
| P-54 | OCR HTTP 服务绑定 `0.0.0.0` 且无鉴权，`/api/ocr/recognize` 接受任意本地可读图片路径并在归档开启时移动文件（源 Spring 应用同构）。属继承的安全暴露，需 P6 签收；若要求收敛，后续改为回环绑定或 token 校验 | 与源服务端同构的继承性安全暴露 | 待 P6 签收 |
| P-55 | `javacompat::floatdec` 的 `add/sub/mul/div/round_half_up` 对非有限输入（NaN/±Infinity）回退为 IEEE 原生结果或原值；源 `new BigDecimal(Float.toString(v))` 抛 `NumberFormatException` | Rust 签名不可失败且库层禁止 panic；非有限值无法由 JSON 模板数据产生（模板数值均为有限十进制），不影响用户可见结果 | 待 P6 签收 |
| P-56 | JSON 显式 `null` 的 `PanelDataSource.datasets`、`PanelDataset.fields/calcFields` 归一为空列表；Java/Jackson 对可空 List 字段保留 null | 模型层按源 `new ArrayList<>()` 默认空列表建模，且源消费端对列表均有 null 守卫；缺键、空列表与显式 null 语义等价 | 待 P6 签收 |
| P-57 | XML 模板解码用 roxmltree（UTF-8 文本入口）：非法 UTF-8 字节按 U+FFFD 替换后继续（对齐 Java `new String(bytes, UTF_8)`），但 XML 声明中的非 UTF-8 编码（如 GBK）不做转码；整数/浮点属性解析仅接受 ASCII 十进制文本（Java `Integer.parseInt`/`Float.parseFloat` 还接受 Unicode 数字、十六进制浮点与 `f`/`d` 后缀）；带命名空间前缀的属性按本地名匹配（源 dom4j 按无命名空间 QName 匹配） | 解析库与入口类型差异（计划裁决 XML 仅 UTF-8）；常见 UTF-8 模板与全部 XML Golden 完全一致 | 待 P6 签收 |
| P-58 | JSON/YAML 模板解码最终都用 `serde_json` 严格类型转换（YAML 先经 `serde_json::Value` 中转），未复刻 Jackson 3.1.8 的标量宽容转换：Jackson 接受 `"5"`→int、`5.9`→5、`123`/`true`→String、`"TRUE"`/`1`→boolean 等形态，Rust 一律返回 `None`；显式 `null` 写入基本类型时 Jackson 3 默认 `FAIL_ON_NULL_FOR_PRIMITIVES` 拒绝，Rust 同样拒绝，仅模型层 `isFix` 保留 null→0 容错（列表字段 null 容错见 P-56）；重复键双方均为后者覆盖，未知字段双方均忽略，根节点双方均只接受对象（Rust 显式拒绝数组/标量） | 序列化库类型判定差异（Jackson 3.1.8 实测）；Golden 的派生 JSON/YAML 均由 Jackson 序列化产生，不含宽容转换形态 | 待 P6 签收 |
| P-59 | YAML 模板解码用 `serde_yaml` 0.9（YAML 1.2 核心模式）而非 SnakeYAML 2.7（YAML 1.1）＋Jackson `convertValue`：重复键 SnakeYAML 后者覆盖并告警、serde_yaml 报错；`yes/no/on/off` SnakeYAML 解析为布尔（字符串字段得 `"true"`/`"false"`），serde_yaml 保留原字符串（布尔字段类型不符）；时间戳 SnakeYAML 解析为 `Date` 再被 Jackson 转 ISO 字符串，serde_yaml 保留原文本；合并键 `<<` SnakeYAML 展开、serde_yaml 视为普通未知键；`.inf/.nan` 等非有限数 Jackson 可写入 float 字段，serde_json 无法表示而解码失败；整数/布尔映射键双方均按未知键忽略，null 键双方均失败；此外 Jackson `convertValue` 的标量宽容同样作用于 YAML 转换（Rust 严格拒绝，见 P-58） | YAML 引擎与标量解析差异（SnakeYAML 2.7 / Jackson 3.1.8 实测）；Golden 的派生 YAML 由 JSON dump 产生，不含上述边缘形态 | 待 P6 签收 |
| P-60 | 模板格式注册表仅内置 `xml`/`json`/`yaml` 三种，`from_name` 区分大小写，不支持源 `TemplateFormatRegistry.register` 的运行期扩展格式；P3a 指令分派只按调用方显式给出的格式名查表，绝不调用 `sniff` 改变用户指定格式（`sniff` 仅作为公开工具函数保留） | 阶段范围：运行期格式扩展不是 P3a 需求；内置三种格式的查找/解码结果与源注册表一致 | 待 P6 签收 |
| P-61 | `$P{}` 交叉占位符（值中内含另一占位符）的结果依赖替换遍历顺序：源 `replacePlaceholder` 遍历 `HashMap`（JVM 哈希序），Rust 钉死合并 Map 的插入序（数据行原序 → 内置变量 → `sysParams`；内置覆盖同名键时原位更新）。例：`{"b":"X","a":"$P{b}"}` 对文本 `$P{a}`，源得 `X`、Rust 得空串；binding Golden 保留 Java 值，Rust 测试对 `cross_reverse` 按插入序断言并排除字节比对，`cross_symmetric` 与顺序无关 | 语言 Map 实现差异（源顺序未定义）；普通（非交叉）占位符结果完全一致 | 待 P6 签收 |
| P-62 | `PrintData` 的 Java 运行时类型承载：`Date` 以规范 `yyyy-MM-dd HH:mm:ss` 字符串表示（无 `timeFormat` 时原样输出恰等于 Java 缺省格式，有 `timeFormat` 时走字符串日期解析分支）；`BigDecimal`/`Long`/`Integer`/`Double` 以 JSON 数字表示，`BigDecimal.stripTrailingZeros().toPlainString()` 与 `Double.toString` 在超出 f64 精度或 `1.0` 等尾零形态下可能不同（Golden 以 `1234.500`→`1234.5` 对齐） | Rust `PrintData` 无 Java 类型标记；规范化由 P3c `PrintDispatcher` 负责 | 待 P6 签收 |
| P-63 | `text` 组件 5 码元前缀截断落在 UTF-16 代理对中间时，Rust 回退到该字符起始边界（保留完整字符）并告警；Java `substring(5)` 保留孤立代理，最终编码显示为 `?`（与 P-12 同类） | 语言字符串表示差异；仅影响非 BMP 前缀文本 | 待 P6 签收 |
| P-64 | 日期格式化仅支持 `javacompat::datetime` 的 java.time 模式子集：参数 `timeFormat`、内置日期变量与 `format_date_for_param` 遇到不支持的 Java 模式字母时回退原串/缺省格式并告警（源 `DateTimeFormatter` 支持完整模式） | 模式引擎子集差异；Golden 覆盖模板常用模式 | 待 P6 签收 |
| P-65 | 非表格动态组件（`barcode/qrcode/varText/dynImage`）的 `codeText` 为 `null` 时，Rust 按空串处理并输出空内容；源 `resolveCodeText` 虽先把局部变量归一为空串，却仍把 `model` 传入 `replaceDatasourceParameterByData` 重新读取 `null`，在内置占位符遍历时对 `null` 调用 `contains` 抛 NPE（表格路径源已显式归一为空串，无差异） | 畸形模板容错差异：源崩溃、Rust 降级为空内容 | 待 P6 签收 |
| P-66 | 指令编排读取边距时源 `leftMargin/topMargin` 直接调用 `panel.getPrintAttribute().getPrintLeftMargin()`，`printAttribute` 为 null 时抛 NPE；Rust 侧 `printAttribute` 为 `None` 时边距按 0 并告警（`Some` 且字段 null 仍按源视为 0），不 panic、不抛错 | 新增容错：缺 `printAttribute` 的畸形模板源崩溃、Rust 按 0 边距输出 | 待 P6 签收 |
| P-67 | 指令分派仅接收内存模板字节；源 `InstructionPrintUtil.readTemplate` 的 `tempPath` 文件回退（`BufferedReader.readLine` 逐行拼接并丢弃换行）不在 P3a 分派范围，由 P3c Provider 按源补齐 | 阶段范围：文件读取属于 Provider/队列层，内存字节路径与源 `tempDataByte` 分支一致 | 待 P6 签收 |
| P-68 | `plan::parse_float_safely`（表格 `preValue` 表头高度）在 `java_is_blank` 检查后经 `java_trim` 去除首尾 `<= U+0020` 空白、接受 `f/F/d/D` 后缀再交 Rust `f32` 解析；Rust `f32::parse` 额外接受大小写不敏感的 `inf`/`infinity`/`nan`（Java `Float.parseFloat` 只接受精确 `Infinity`/`NaN`），且不接受 Java 的十六进制浮点与 Unicode 数字（与 P-57 XML 属性解析同口径） | 解析器实现差异；模板 `preValue` 为普通十进制表头高度，Golden 不受影响 | 待 P6 签收 |
| P-69 | `printTableDatas` 数组元素非对象时源按 `List<Map>` 强转，访问到该行会抛类型转换异常；Rust 将非对象元素归一为空行（畸形模板容错，不 panic） | 畸形模板容错差异：源崩溃、Rust 降级为空行 | 待 P6 签收 |
| P-70 | 指令坐标部分运算源用原生 `float`（`printLeftMm + BigDecimalUtil.div(...)`、`firstRowTopMm + (r - segStart) * detailHMm`），Rust 按计划统一用 `javacompat::floatdec::{add,mul}`（`Float.toString` → `BigDecimal` → `floatValue`），极端小数可能产生 1 ulp 差异；由 instruction golden 四语言对拍兜底 | 计划强制几何统一走 floatdec；语义偏精确十进制，Golden 整数几何逐位一致 | 待 P6 签收 |
| P-71 | UTF-8 损失性解码的替换粒度：Rust `String::from_utf8_lossy` 按每个非法字节/序列产生 U+FFFD（如代理区 `ED A0 80` → 3 个 U+FFFD），Java `new String(bytes, UTF_8)` 将整个畸形序列替换为 1 个 U+FFFD；仅影响非法 UTF-8 占位符模板的替换字符个数 | 语言解码器实现差异；合法 UTF-8 与 `x FF y` 等常见畸形输入一致 | 待 P6 签收 |
| P-72 | ZPL 边框/线条颜色解析（源 `AutoPrintUtil.getPlainColor`）：4/7 位颜色串含非十六进制字符或索引字符无法解析时，源 `Integer.parseInt` 抛 `NumberFormatException` 中止指令生成；Rust 侧告警并按黑色（`B`）降级输出。空串、`null`、`normal` 及非 4/7 长度两侧一致按黑色处理 | 畸形模板容错：库层禁止 panic；合法 `#RGB`/`#RRGGBB` 与 Golden 一致 | 待 P6 签收 |
| P-73 | ZPL 图片（`image`/`dynImage`）解码使用 `image` crate 替代 Java `ImageIO`：JPEG 色度上采样/IDCT 的像素级差异，以及透明通道处理不同——源 `scaleToMono` 把图片绘制到 `TYPE_INT_RGB`（黑底、source-over 合成透明像素），Rust `to_rgb8()` 直接丢弃 alpha，半透明/透明像素的 RGB 取值可能不同；Golden 的 8×8 不透明全黑 PNG 两侧逐字节一致 | 图片解码库与合成语义差异；不透明 PNG 结果一致 | 待 P6 签收 |
| P-74 | TSPL 图片（`image`/`dynImage`）解码使用 `image` crate 替代 Java `ImageIO`，差异口径同 P-73（JPEG 色度上采样/IDCT 像素差异、透明通道处理不同——源 `scaleToMono` 绘制到 `TYPE_INT_RGB` 黑底合成，Rust `to_rgb8()` 丢弃 alpha）；源在 Base64/图片解码异常时记录告警并跳过、Rust 静默跳过（两侧输出均无 `BITMAP` 指令）。Golden 的不透明全黑 PNG 两侧逐字节一致 | 图片解码库与合成语义差异；不透明 PNG 结果一致 | 待 P6 签收 |
| P-75 | EPL 图片（`image`/`dynImage`）解码使用 `image` crate 替代 Java `ImageIO`，差异口径同 P-73（JPEG 色度上采样/IDCT 像素差异、透明通道处理不同——源 `scaleToMono` 绘制到 `TYPE_INT_RGB` 黑底合成，Rust `to_rgb8()` 丢弃 alpha）；源在 Base64/图片解码异常时记录告警并跳过、Rust 静默跳过（两侧输出均无 `GW` 指令）。Golden 的不透明全黑 PNG 两侧逐字节一致 | 图片解码库与合成语义差异；不透明 PNG 结果一致 | 待 P6 签收 |
| P-76 | ESC/POS 图片（`image`/`dynImage`）解码使用 `image` crate 替代 Java `ImageIO`，差异口径同 P-73（JPEG 色度上采样/IDCT 像素差异、透明通道处理不同——源 `scaleToMono` 绘制到 `TYPE_INT_RGB` 黑底合成，Rust `to_rgb8()` 丢弃 alpha）；源在 Base64/图片解码异常时记录告警并跳过、Rust 静默跳过（两侧输出均无 `GS v 0` 指令）。Golden 的不透明全黑 PNG 两侧逐字节一致 | 图片解码库与合成语义差异；不透明 PNG 结果一致 | 待 P6 签收 |
| P-77 | 打印机枚举来源改为 Winspool `EnumPrintersW(PRINTER_ENUM_LOCAL + PRINTER_ENUM_CONNECTIONS, level 2)`，源为 Java `PrintServiceLookup.lookupPrintServices(null, null)`：列表内容可能不同（Microsoft Print to PDF/Microsoft XPS Document Writer/OneNote 等虚拟打印机仅在系统注册时出现）、顺序按假脱机程序返回顺序而非 JDK 枚举顺序；空名过滤并按名称精确首次去重（JDK 可能返回重名或不同名称形态）；枚举失败文案 `枚举打印机失败: {code}` 为 Rust 独有 | Win32 与 JDK 打印服务枚举模型差异；系统配置页只需名称候选，顺序/重复不承载业务语义 | 待 P6 签收 |
| P-78 | Winspool RAW 发送与源 JDK `DocPrintJob` 差异：显式数据类型 `RAW`（源 `DocFlavor.BYTE_ARRAY.AUTOSENSE` 由 JDK 映射到 RAW）、作业名 `pDocName=null`（假脱机程序生成默认名，源未显式命名）、错误文案为 `{步骤}失败: {GetLastError}（打印机: {name}）`（源为 `Print fail: {JDK 异常消息}`，P3c 外层再包装 `打印服务异常:`）；成功判定以 EndDocPrinter 成功为准 | Winspool 直接调用与 JDK 打印服务栈差异；指令字节、目标打印机与失败可见性一致 | 待 P6 签收 |
| P-79 | `send_raw` 允许空字节数据：仍执行 Open/StartDoc/StartPage/EndPage/EndDoc 并创建空作业（对齐源 `SimpleDoc(byte[0])` 的 JDK 行为）；单元测试仅以不存在的打印机验证错误路径，空作业需真机经 `OL_TEST_PRINTER` 门控验证 | Winspool/Java 空文档语义一致，记录测试覆盖边界 | 待 P6 签收 |
