# 设计审核报告 — UI 信息架构与接口契约（子 Agent 独立审核）

> 只读审核。结论：修改后批准。
> 路径：S=`E:\projects\opti-label\src\main\java\com\bajins\optilabel`，R=`E:\projects\opti-label\src\main\resources`，D=设计文档，P=`docs/specs/02-ui-data-contracts.md`。

## Blocker

1. **导航树权限/顺序自相矛盾**。D 写「系统管理（仅 ADMIN）：系统配置、用户管理、数据库查询」；P 为「[ADMIN] 用户管理、[ADMIN] 数据库查询、系统配置」；`S\view\layout\MainModel.java:109-115` 只有用户管理/数据库查询在 ADMIN 分支内，系统配置对所有角色追加，顺序 用户→数据库→系统配置。**建议**：改为 `系统管理：系统配置（所有角色）、[ADMIN] 用户管理、[ADMIN] 数据库查询`（按源顺序），并补权限用例。
2. **`PrintException` 双轨响应在 §C1 与 §C3/源码间冲突**。P §C1 写「PrintException→400/40001」，P §C3 又写 `/api/print/execute` 捕获后回 `ApiResult(false, e.errorCode, msg, null)`。证据：`PrintController.java:81-92` 直接返回 `ApiResult(false, e.getErrorCode(), msg, null)`（HTTP 200，code 为 print 错误码 4001/2461/2462/5000）；只有逃逸到全局的 PrintException 才走 `GlobalExceptionHandler.java:84-88`（HTTP 400，code 40001）。**建议**：在 §C1 明确双轨规则：Controller 正常返回恒 HTTP 200；RestControllerAdvice 异常返回对应 HTTP 状态 + ApiResult；`/api/print/execute` 的 PrintException 由 Controller 捕获→200 + `e.errorCode`；WS `execute` 同语义；空 body→500/50000。删除笼统表述。
3. **「从图生成」工作台交互与规格不符/严重欠定义，Slint 无落地路径**。P 把「恢复、添加」写进 footer 且一段话概括；实际工作台含拖选/跨行选择、段色块与忽略通配区间、双击色块取消、同段复制、锚点模式、清除标记、忽略未标、主规则手改+恢复、手动增删改二维码内容、参考图、测试弹窗、格式转换模板、确认结果弹窗、放弃确认、静态识别缓存、viewOnly 全禁用（`RuleGenWorkbenchDialog.java:110-125,755-775,1417-1425,1483-1495,1555-1614,1645-1651,1660-1700`）；footer 实际 `createFooter(test, confirm, cancel)`。**建议**：补独立规则生成工作台规格；设计中增加「OCR 文本行坐标/命中测试由 Rust 模型提供，Slint 只绘制覆盖层」与 P5 垂直切片。

## Major

1. **`/ws/print` execute 漏写同步成功 `markPrinted`**（`PrintWebSocketHandler.java:274-278`）。补 §C4。
2. **时间字段序列化契约未钉死；PrintRequest 字段数表述含糊**。`ConnectTestResult.currentTime` 为 `java.util.Date`（输出 ISO-8601 字符串，需以实际样例确认）；`PrintTaskResult.createTime/finishTime` 为 epoch 毫秒；PrintRequest 线协议 21 字段 + 2 个 @JsonIgnore 派生字段（设计写 23）。**建议**：用 Java 实际序列化样例固定 `currentTime` 格式并标注各时间单位。
3. **数据库查询页 SQLite 元数据规则严重不足**。`DatabaseQueryView.java:489-522` 过滤 INFORMATION_SCHEMA；`:525-575` 用 JDBC REMARKS、TYPE_NAME+size、NOT NULL、PK、COLUMN_DEF；`:355-401` 复制/快捷键。SQLite 无列注释、`sqlite_sequence`/迁移表混入、`VARCHAR(50)` 声明类型再拼长度、PK 列 notnull=0 误显示。**建议**：过滤 `sqlite_%`/迁移表；类型直接取 `PRAGMA table_info.type`；PK 列可空按 notnull；默认值取 dflt_value 原文；备注列为空（或自带注释字典）；补复制/快捷键规格。
4. **系统配置卡片 1（文件夹监控）交互缺口**。`SystemConfigView.java:126`（未勾选归档时归档行整行禁用）、`:178-207`（启停校验文案 `请先填写监控目录`、`监控目录不存在`、`checkOcrDataReady` 预检、`监控已启动`/`监控启动失败: …`/`监控已停止`）、`:216`（归档开关实时保存）、`:288-317`（归档浏览）；`:240-247`（监控目录变化且正在监控时预检失败会 stopWatching）。补入 §B5。
5. **字体回退策略设计自相矛盾**。D 多处 `data/fonts`+系统回退+不打包 CJK，但 D:299 仍写「默认回退内置字体」；P:174 仍列 `fonts-dir-path: fonts`。**建议**：统一为 `data/fonts` 优先 → SimSun/微软雅黑/等线 系统回退，删除「内置字体」；§C5 注明 Rust 默认值覆盖；明确 UI 字体来源。
6. **登出/切换用户/授权到期时的页面缓存与导航树生命周期未定义**。源每次登录 `showMain()` 新建窗口与 `MainLayer/MainModel/pageCache`（`OptiLabelApp.java:640-677,703-730`；`MainLayer.java:61-72,198-236`）；`enforceLicenseExpiry` 清会话、停监控、跳激活页。**建议**：增加「会话域」概念：登出/到期销毁或重置 cacheable VM 与导航树；给出每页重置清单。
7. **Slint 关键能力缺口未落到设计**：无边框窗口（Win11 Snap、边缘缩放、双击还原、最大化图标、F11 隐藏标题栏）；托盘（tray-icon + winit 事件循环集成，左键恢复、右键菜单、implicitExit 语义）；表格（多列自适应、三态全选、服务端单列排序、分页底栏、右键菜单、500ms Tooltip、禁拖拽列宽、OcrLog 行高 32、横向滚动）；弹窗栈（层级、遮罩、Esc/Enter、点击遮罩按 persistent、初始焦点、焦点陷阱/归还、弹窗打开时标题栏 ✕ 仍响应）；原生文件选择（rfd）；拼音搜索（tinypinyin 对应 crate）。**建议**：新增「UI 能力矩阵」章节（每个自建控件属性/事件/键盘模型、Slint/Rust 分工、外部 crate）；先做 P0 垂直切片。
8. **快捷键、开发者入口与可访问性缺失/矛盾**：未列 Ctrl+T、Ctrl+W（截图另存，初始目录 user.home、文件名 snapshot.png）、`/` 的输入框抑制规则；DevTools 按钮源为 JavaFX devtoolsfx（建议 Rust 版替换为诊断/日志或移除）；源按钮恒显示仅处理函数限 ADMIN，P 写「仅 ADMIN」；无键盘/焦点/可访问性条款（Tab 顺序、焦点陷阱、危险确认默认焦点=取消、Slint accessible-*）。
9. **主题精简的副作用：UI 缩放/字体缩放未决策**。源默认字体 Inter 14px、缩放 50–200（10 档离散）。**建议**：保留离散缩放档（UI scale token/全局字号）或明确记录为用户签收差异。

## Minor

1. P 写识别中心图片区「无缩放/拖拽」，源 `imageScroll.setPannable(true)` 可拖拽（无缩放），预高 360、最小 200（`OcrMatchView.java:288-296`）。
2. 侧栏「搜索框」应为按钮「搜索菜单」（提示「按 / 进入弹窗」）打开 600×600 模态 SearchDialog。
3. DevTools 按钮权限表述与源统一（见 Major 8）。
4. 新建模板文件复制到 `./data/templates/{原文件名}`（非 `{name}`），同名覆盖；保存校验失败：名称/引擎/内容为空是 toast，`validateForSave` 失败才弹窗。
5. 远程打印机列名 `IP 地址`（非「客户端 IP」）；本机列表按名称排序。
6. 倒计时文案完整版（<1 天显示到秒、`试用已过期`/`授权已过期`；授权倒计时仅剩余 ≤30 天显示、≤7 天转红）。
7. HIDE_TO_TRAY 失败回退走危险确认 `confirmThenExit()`（`WindowCloseHandler.java:153-161`）。
8. 详情「放弃」按钮独立弹窗：标题「放弃确认」/「确认放弃当前所有改动?」/按钮「放弃」/横幅「放弃后未保存的改动将丢失」，ADD 放弃后回列表（`OcrLabelTplDetailView.java:1710-1730`）；离开/切换确认标题「操作确认」。
9. 识别日志详情补 qrcode_result/matched_data 显示层转义（`\x{XX}`）及删除确认/成功 toast（`OcrLogView.java:225-244,344-352`）。
10. 工作台 footer 描述错误；`/ws/print`、`/ws/discovery` 对非 JSON/无 action/未知 action 同样静默忽略（`PrintWebSocketHandler.java:211-232`；`DiscoveryWebSocketHandler.java:157-171`）。
11. NON_NULL 只作用于 OcrMessage/ImagePayload 顶层；嵌套 FieldExtraction/MtrlMatch/SupInfo 无 @JsonInclude，FieldExtraction.qrcodeValue null 归一为空串；OcrMessage 实为 16 字段（设计写 17）。用契约夹具固化实际 JSON。
12. `/api/discovery/*` `@RequestMapping` 接受任意方法（`DiscoveryController.java:31-88`）；WS「连接即推最新」仅 `/ws/ocr`，`/ws/print`、`/ws/discovery` 连接不推。
13. OcrLabelSupMtrlView 漏写 toolbar（新增/导入/模板/删除/关键字 `编码/名称`/查询）；OcrLabelFieldView 漏写 toolbar（新增/删除）、弹窗审计行、查看态可切编辑。
14. 分页表漏写「当前页删空且非首页自动回退重查」（`PaginatedTableView.java:416-427`）。
