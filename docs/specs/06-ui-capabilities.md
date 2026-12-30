# Slint UI 能力矩阵与控件契约

> 来源：设计审核 UI M7/M8/M9、架构 M8 修订。Slint 1.19.1 + Rust。所有自建控件位于 `ui/widgets/`，状态与逻辑在 Rust 视图模型。

## 1. 窗口与无边框

- Slint 主窗口 `no-frame: true`，自绘标题栏 40px（左：用户/倒计时；中：应用名；右：置顶/最小化/最大化/关闭，46×38 按钮）。窗口控制按钮可 Tab 聚焦，Enter/Space 等价点击；源系统按钮不可聚焦，属有声明的有意差异（parity P-297）。
- 初始窗口按屏幕逻辑像素 75%×80% 居中，最小 1024×680（逻辑像素，按系统 DPI 折算为物理尺寸）；应用名由配置 `app.name` 注入窗口标题、标题栏、登录/加载/关闭确认与托盘（P-290）。
- **拖动**：标题栏 TouchArea 触发 `window.drag_window()`（Slint 1.19 Window API；底层 winit）。无该 API 时回退 Win32 `ReleaseCapture + SendMessageW(WM_NCLBUTTONDOWN, HTCAPTION)`（`windows` crate）。
- **边缘缩放**：主窗口用 `windows` crate `SetWindowSubclass` 处理 `WM_NCHITTEST`，在非最大化时对 8px 边缘返回 `HTLEFT/HTRIGHT/HTTOP/...` 实现原生缩放；`WM_GETMINMAXINFO` 约束最小 1024×680（按系统 DPI 折算后的物理像素）。
- **双击标题栏**：切换最大化/还原（Slint `window.set_maximized`）。
- **最大化视觉边界**：使用当前显示器工作区（`MonitorFromWindow` + `GetMonitorInfo`），避免遮挡任务栏；最大化时正确切换图标。
- **F11**：全屏（隐藏标题栏 + `set_fullscreen(true)`）；ESC 退出全屏。
- **关闭拦截**：Slint `Window::on_close_requested` 返回 `CloseRequestResponse::HideWindow` 并按 `WindowCloseHandler` 逻辑处理；启动期页面直接退出进程；弹窗打开时标题栏 ✕ 仍响应（先关弹窗或触发主关闭策略按源语义）。
- **置顶**：`set_always_on_top(bool)`。
- 系统属性 `server.port` 无对应：Rust 用环境变量 `OPTILABEL_SERVER_PORT` / CLI `--server-port` > `data/optilabel.yml` > 内置默认 8080。

## 2. 托盘（tray-icon，菜单经其 `menu` 模块）

- `tray-icon 0.28`（独立事件处理器，含 `tray-icon::menu` 右键圆角菜单：显示主界面 / 退出）；workspace 不再直接依赖 `muda`（`muda` 仍作为 slint/tray-icon 的传递依赖保留）。
- 左键单击：`slint::invoke_from_event_loop` 显示并聚焦主窗口（`set_minimized(false)` + `show()` + `set_focus()`）。
- 退出：执行统一 shutdown（停目录监控、停打印队列并等待在途任务（上限 5s）、停 OCR/打印 HTTP 服务、尝试 WAL checkpoint，关闭后台任务运行时）后退出；打印链已接入（见 `03-print-domain.md` 与 parity P-89）。
- 不支持托盘时静默跳过。启动即安装；隐藏到托盘 = `hide()`（不退出事件循环）。

## 3. 自建控件库（`ui/widgets/`）

| 控件 | 契约 |
|---|---|
| Button / IconButton | variant：primary/secondary/outline/danger/ghost；small(26px) 与常规(33px)；hover/pressed/disabled/focus-ring；手型光标 |
| PageContainer | 全尺寸页 padding 5px；受限页 padding 50px、内容最大宽 800px 居中（仅系统配置） |
| ListToolbar / FormRow | 工具栏 40px、控件 26px、图标 14px、小字号 11.2px；表单标签 130px 左对齐 11.2px muted，右侧控件拉伸 |
| Input / PasswordInput / TextArea | 占位符、错误红框、眼睛切换（PasswordInput）、Enter 提交回调、`accessible-label` |
| ComboBox | 可搜索变体（过滤下拉）、`label (value)` 项渲染、自定义提示项、空值 |
| CheckBox / Switch / Radio | 标准 |
| Tabs | 标签页组件（详情页/设计器左侧/右侧） |
| Table（PaginatedTableView） | 见 §4 |
| DialogHost | 见 §5 |
| ToastHost | 右上角通知栈；info/success 3s、warning 6s、error 8s；长文案按 8 字/秒+1s 延长，上限 15s；悬停暂停；手动关闭；层级高于弹窗 |
| Tooltip | 自建浮层：悬停 0.5 秒显示，用于截断文本与表头提示；避免系统 WM_SETCURSOR 闪烁 |
| ContextMenu | 右键浮层（编辑/复制/复制表名/复制单元格）；键盘上下/Enter/Esc |
| Splitters | 可拖动分隔（识别中心 0.6/0.4、数据库查询 0.3） |
| ImageView | contain 适配 + 可选缩放/平移（ImagePreviewDialog 用 1.0–5.0 步进 1.15、拖拽 clamp、双击复位） |
| Spinner / ProgressRing / Skeleton | 加载态 |
| Tag / Badge / StatusDot / Card / TitledPanel | 展示类 |

- 所有可交互控件支持键盘焦点与 `accessibility-role`/`accessibility-label`；焦点环可见。
- 图标：Ikonli 字体承载 72 个源图标（Feather MIT + Material Icons Outlined Apache-2.0，随仓库打包于 `ui/fonts/icons/`，映射在 `ui/icons/`）；窗口控制/置顶图标与品牌 Logo 使用源 SVG/PNG 资产（`ui/assets/`）；不再使用字体内嵌 SVG 图标集。源 Material Filled 字形（搜索、主题、chevron、展开、回车）以 Outlined 字重替换（parity P-296）。
- `PopupMenu`（表格右键菜单、数据库查询右键菜单等）在根内以绝对定位 overlay 呈现，不使用 `PopupWindow` 定位。

## 4. 表格（PaginatedTableView）

- 首列勾选（40px；表头三态全选）；业务列使用「像素最小宽 + 伸展权重」模型，禁止拖拽调宽；窄窗不再压缩或省列，改为横向滚动。
- 表头 40px、加粗，固定在纵向滚动区之外；表体 `content-x` 与表头同步，可见横向/纵向滚动条；排序指示在表头。
- 服务端分页：`PageQuery{pageIndex 0-based, pageSize∈{10,20,50,100}, sort(单列, key, asc/desc), filters}`；默认 `updated_at DESC`；底栏：左「未选中/已选中 N 项」；右「共 N 条 每页[..] 首页/上页 第 X/Y 页 下页/尾页 页码输入跳转」。
- 翻页/改页大小/排序 → 清空选中并重查；**当前页删空且非首页 → 自动回退重查**（页码减一）。
- 行：固定行高默认 42px（识别日志 32px）；斑马纹、行 hover、单击选中（`current-row`）、手型光标；双击=查看；右键=编辑/复制（可空）；截断文本悬停 0.5 秒 Tooltip。
- 列类型：文本、时间（`yyyy-MM-dd HH:mm:ss`）、启用（已启用/已禁用）、状态（成功绿/失败红居中）、数字居中。
- 空态占位文案；加载中 Skeleton。
- 识别日志页状态/审计/业务列全部可排序（状态、创建/更新时间与审计人、识别号、图像路径、OCR 结果、二维码结果、匹配数据、打印时间）；源与 Rust 均为服务端分页排序（源 `setSortPolicy` no-op + Spring Data Sort 重查，Rust 服务端白名单重查），排序键映射与同值次序差异见 parity P-42/P-299。
- 单元格使用 7px 水平内边距；源 JavaFX 表格的纵向网格线与可变行高不复制（数据库查询字段表另以独立表格实现折行，parity P-300）。
- 详情内存子表（SubTable）表头 40px / 行 42px，与主表默认密度一致（识别日志主表保持 32px 紧凑行）；子表滚动定位按行高令牌换算。

## 5. 弹窗栈（DialogHost）

- 实现：内容区最上层 overlay（Stack；非全屏时避开 40px 顶栏，标题栏关闭按钮仍可点；全屏覆盖整窗）；每个弹窗为独立 Slint 组件实例，通过 Rust `DialogState` 驱动；嵌套/多层后开在上，关闭销毁该层。
- 模态遮罩；默认持久弹窗（`persistent=true`）点击遮罩不关闭，Esc 触发取消/关闭按钮动作；仅 ImagePreviewDialog 不响应 Esc/遮罩、仅头部关闭按钮可关闭；SearchDialog/ThemeDialog 保留点击遮罩/Esc 关闭规则。
- 按钮区右下对齐，顺序从左到右：确认/编辑在前、取消/关闭在后；默认按钮 Enter 触发、取消按钮 Esc 触发；危险确认（DANGER_CONFIRM）危险按钮在左、取消在右，**取消为默认且初始焦点**，Enter/Esc 均触发取消，红色按钮非默认，带警示横幅；查看可编辑弹窗 Enter=编辑；单行 `Input.accepted` 与默认动作/Enter 一致。
- 初始焦点、焦点陷阱（Tab 圈闭）、关闭后焦点归还。
- 类型：
  - `FormDialog`：标题+表单+「确认」「取消」；查看模式「编辑」「关闭」（编辑在前、关闭在后，可切编辑）；宽 480 可配（Sup 480、SupMtrl 480、User 560、关联供应商 600、规则查看 600、模板 520）。
  - `MessageDialog`：ERROR/WARNING（单「关闭」）/CONFIRM（「确认」「取消」）/DANGER_CONFIRM（危险按钮在左、「取消」在右）；可折叠 detail。
  - `SearchDialog`（600×600）：输入即过滤，匹配标题、简单类名（如 `OcrMatchView`）、关键词（如 `sys`）与拼音全拼/首字母；空关键字不返回结果（显示「您的搜索结果将显示在此处」）；结果 `父分组 › 页面名`，单击仅选中，双击/结果列表 Enter/「打开」导航；输入框 Enter 不直接打开（P-255）。
  - `ImagePreviewDialog`：标题=文件名，无 footer；`persistent=true` 仅头部关闭按钮可关闭，Esc/遮罩不关闭；弹窗宿主覆盖内容区（含侧栏，不含标题栏），预览卡按整窗居中，源挂载于 `#app-body`（parity P-303）。
  - `OcrLogDetailDialog`（识别日志只读详情，宽 600）：初始焦点「关闭」；Tab 依次遍历只读字段与「关闭」/右上 X（字段可聚焦复制，P-51 已修复）；Esc/Enter 关闭；可见性由 `DialogState.kind == 11` 控制，`OcrLogDetailState.visible` 仅为状态镜像。
  - `AboutDialog`（宽 420）：应用名、版本、OS、Rust 版本、授权状态、到期时间、首次启动。
  - 专用：CloseActionDialog、ThemeDialog（标题「选择主题」、无 footer、3 列视觉网格：浅/深 2 卡 + 5 强调色 + 界面缩放，点击即应用，P-04）、PrintDialog（Chrome 式：左参数 300px + 右预览 544×420，防抖 300ms）、RuleGen 工作台（全幅 90%）。

## 6. 外部能力 crate

| 能力 | crate |
|---|---|
| 文件/文件夹选择 | `rfd`（同步 FileDialog/DirectoryDialog；过滤、初始目录、默认文件名） |
| 剪贴板 | `arboard` |
| 打开 URL/目录 | `open` |
| 拼音搜索（全拼+首字母） | `pinyin`（导航搜索：名称/类名/关键词/拼音） |
| 截图保存（Ctrl+W） | Slint `Window::take_snapshot()` → `image` 编码 PNG → `rfd` 另存（初始目录 `user.home`，默认名 `snapshot.png`） |
| 托盘 | `tray-icon` + menu（`muda` 传递依赖） |
| 系统字体枚举 | `fontdb`（打印字体回退与 UI 字体） |

## 7. 快捷键与隐藏入口

| 键 | 作用域 | 行为 |
|---|---|---|
| `/` | 主界面（焦点不在输入框） | 打开 SearchDialog |
| Ctrl+T | 主界面 | 打开 ThemeDialog |
| Ctrl+W | 主界面 | 当前页面截图另存 PNG |
| F11 / Esc | 全屏切换 / 退出全屏 | 主界面 |
| Ctrl+Z/Y、Ctrl+C/V、Ctrl+D、Delete、方向键(Shift) | 设计器画布聚焦时 | 见设计器规格 |
| Ctrl+F1 或 3 秒内鼠标 右右左右 | 仅登录页 | 打开开发者界面（密码见 01 规格） |
| Enter | 登录/表单提交 | 默认按钮 |

- 焦点在文本输入/下拉中时 `/`、方向键等不触发全局快捷键（设计器同规则）。

## 8. 主题与缩放

- 主题 token 全局结构 `Theme`（`ui/theme.slint`）：Primer Light/Dark 色阶（bg/bg-subtle/bg-inset/fg/fg-muted/fg-subtle/border/accent-fg/accent-emphasis/accent-subtle/neutral-muted/danger/danger-fg/success*/warning*/shadow/table-row-selected）、radius、spacing-0/1/2/4/6/8/10/12/14/16/20/24/32、字号、控件高度、工具栏/表头/表格行高、阴影；设计器另有 paper-fill 等专用令牌；组件仅引用 token，UI 中已无 spacing/padding 字面量（parity P-86）。
- 主题模型保持简化：浅色/深色 + 5 个强调色（蓝/紫/绿/橙/红）+ 离散界面缩放，持久化到 `data/preferences.json`（或配置目录），启动应用；不恢复源项目约 30 套命名主题库及外部 CSS 导入（P-04 已签收）。
- UI 缩放：离散档 50/75/80/90/100/110/125/150/175/200，在主题弹窗「界面缩放」选择，作用于全局字号、控件高度、圆角、图标、表格行高与 spacing 间距令牌（Rust 计算 scale 注入 Theme），即时生效并持久化，无需重启。
- UI 字体：Inter 全字重随仓库打包于 `crates/ol-app/ui/fonts/Inter`（OFL 授权），Slint 编译期嵌入并设为窗口默认字体；打印字体目录为 `data/fonts`（见打印规格）。
- 页面切换保留 500ms 淡入（源 `MainLayer`）；主题切换为即时应用，不恢复源 750ms 淡出。

## 9. 会话域与页面缓存

- 采用单窗口会话模型：登出/授权到期（`enforce_license_expiry`）时在现有窗口内一次性清空全部会话态：页面缓存、编辑态、弹窗栈、Toast、待处理任务、会话代际、Shell 状态、页面全局 `reset_page_globals`，并调用 `watch_port.stop_async()`（登出即异步停止监控；源仅授权到期停止，连续性差异见 parity P-88）；不销毁重建窗口。导航树按当前角色重建（系统配置所有角色可见；用户管理/数据库查询仅 ADMIN）。
- `cacheable` 页面（识别中心、标签模板、打印模板）仅在当前会话内常驻；会话结束即释放；缓存页 `activate()` 首次加载后幂等，重复进入不重复初始化。
- 登出流程：清空 `UserSession` → 清空全部会话态（同上）→ 显示登录页（试用模式保留返回箭头）。

## 10. P2 识别页面实现补充（2026-12-21）

- 识别中心图片预览：`Flickable` + `Image(image-fit: contain)` 按面板宽度等比换算高度，过高时可在框内纵向拖动；不实现缩放（源 ScrollPane 亦无缩放）。
- 二维码输入：`TextArea(submit-on-enter)` 回车提交并阻止换行；入框（聚焦后）、提交与识别回填后均全选输入框（P-43 已修复）。
- 「识别内容」默认收起；展开后显示识别元信息、只读 OCR 原文与「复制原文」按钮；「未识别到任何模板」/「识别失败: 原因」文案逐字对齐 02 规格。
- 目标字段输入行带 `accessible-label`，编辑即时更新模型、失焦提交最终值；无字段显示「无目标字段」；供应商候选少于 2 家或历史恢复时下拉禁用。
- 识别日志：匹配方式为「全部」时关键字输入清空并禁用；Enter 触发查询；筛选、分页与全列排序经服务端重查；双击行打开只读详情，删除前确认并在成功后清选中刷新。

## 11. 2026-12-28 交互对齐补充

- 搜索弹窗：空关键字不返回结果，底部按钮文案「关闭」；下箭头/Tab 把焦点移入结果列表后 Enter 打开高亮项，搜索输入框 Enter 不直接打开（对齐源 ListView，P-255）。
- 数据库配置页：9 个输入框 Enter 等价「初始化数据库」；数据库名按 02 规格的安全兼容规则校验。
- 开发者验证页：进入即聚焦密码框，空密码提示「请输入密码」；返回登录保留凭据；隐藏手势由 Win32 子类化窗口级捕获鼠标释放（同键配对、真实时刻）并仅在登录页消费（P-259）。
- 关闭行为弹窗始终显示「最小化到托盘/退出程序/取消」三项；托盘不可用时最小化回退退出确认（P-260）。
- 标题栏窗口控制按钮可 Tab 聚焦，Enter/Space 等价点击；启动页仅在试用有效/授权临近过期时显示倒计时（P-263/P-294）。
- 关联供应商下拉失焦按「名称 (编码)」精确回填选中项（P-264）；图片预览缩放以视口中心为锚点（P-265）。
- 设计器属性面板在选中集变化时保持已展开分类与滚动偏移（`DesignerPaneState.property-scroll-y`，切换模板清零，P-273）；规则工作台确认弹窗警示区可滚动（P-278）。

## 12. 2026-12-28 剩余 UI 交互收尾

- 导航树键盘：进入主界面聚焦侧栏导航；Up/Down 移动可见行并即时切换页面，Left/Right 折叠/展开分组或进入子项，Home/End 首末行，Enter/Space 激活；键盘焦点行常显焦点边框（P-256）。
- 主题弹窗：点击浅色/深色、强调色或界面缩放档位立即应用并持久化，底部仅「关闭」，Esc/遮罩关闭保留最后选择；主题/搜索/诊断弹窗 Tab 圈闭在弹窗内（P-86/P-294）。
- Ctrl+W 截图裁掉左侧 270px 侧栏与 40px 顶栏（全屏不裁顶栏），按窗口缩放因子换算物理像素（P-261）。
- 标题栏用户 Popover 打开即聚焦「退出登录」，Esc 关闭，Enter/Space 退出登录（P-262）。
- 供应商/供应商物料导入中禁用「导入」按钮（P-267）；识别号文本本身可点击复制（P-270）。
- 标签模板参考图文件缺失时保留完整路径链接，详情点击以 Error 提示「参考图文件不存在」；列表同样使用 Error（P-94/P-269）。
- 系统配置关闭行为选未配置占位保存时清除 `window.close.action` 并提示「窗口关闭行为已保存」（P-272）。
- 打印模板文件弹窗只读「引擎类型」参与 Tab 循环；设计器悬停缩放柄显示对应方向缩放光标（P-275/P-276）。
- 规则工作台文本/码内容条按 `\n` 拆行渲染（换行符不占字符单元、空行保留行高），不可见格式字符显示为 `\x{XX}`，行内 y 命中与可变行高跨行拖选按显示行映射（P-277）。
- 打印机查询表支持点击表头切换升降序、行选中高亮与自绘垂直滚动条拖动（P-274）。
- 规则工作台底部「测试/确认」与段「模板」按钮前显式递增 `escape-flush-seq` 提交替换规则草稿（P-280）；测试二级弹窗初始焦点留在工作台「测试」按钮；确认/格式模板弹窗 Esc 走工作台取消链，未保存时先弹放弃确认，取消放弃后恢复原二级弹窗（P-279）。
- 登录页开发者隐藏手势由 Win32 窗口级鼠标释放捕获（右右左右，相邻间隔 ≤3 秒，总跨度可超过 3 秒），凭据在从开发者页返回时保留（P-259）；弹窗聚焦按钮 Enter 语义经 JavaFX 26 `ButtonBehavior` 源码核实与 Rust 一致（P-257）。
- 启动页（加载/许可证/数据库初始化/登录/开发者/启动错误）建立 Tab 焦点陷阱，焦点在页面首末控件间回绕，不进入标题栏窗口按钮；许可证页初始焦点落「复制」，已通过开发者页焦点留在「返回登录」（P-294）。
- 主题弹窗「界面缩放」选择 50%–200% 档位即应用并持久化，随全局字号与表格行高生效（P-294）。

## 13. 2026-12-31 终审修复波

- 表格滚动条滑块拖动改用绝对指针坐标（`absolute-position + mouse`），纵向/横向共用换算函数；新增纯函数拖拽换算测试与 Slint 绝对坐标静态断言。
- 可见文案清除打包字体缺字字形：下拉箭头、设计器数据/图层/属性面板、规则工作台码轨警示、开发者返回按钮均改用 Feather 图标；组件类型图标由 Rust 稳定 id 映射；新增 Slint 可见文本禁用字形扫描（忽略注释）。
- 系统配置关闭提示统一 `×`（U+00D7）；识别日志/目标字段列伸展权重取像素下限比例；详情 SubTable 表头/行高 40/42。
- 缩放：侧栏宽度、主题弹窗宽度与主题卡片最小高度改为主题令牌并按窗口钳制，主题内容超高可滚动且焦点跟随；初始窗口与原生最小尺寸按系统 DPI 折算逻辑 1024×680；系统配置页卡片行在内容区宽度不足（`page-max-width + page-padding-restricted × 2`，100% 下约窗口逻辑宽 1170px，150/200% 常见宽度亦触发）时标签上移、双列字段改单列，200% 下控件不再压缩（布局取舍见 P-326）。
- 字段级校验：用户/目标字段/关联供应商表单就地错误与红框，目标字段与关联供应商提交失败滚动到首个错误；标签模板详情编码/名称/优先级就地提示。
- 系统配置页新增可见纵向滚动条与卡片级焦点跟随；FormDialogFrame 增加 `reveal-item`，目标字段/关联供应商弹窗按字段焦点滚动。其余差异见 parity P-321～P-325。
