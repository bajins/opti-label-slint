# P5 扩展能力人工验证清单（真实环境）

> 适用版本：P5 完成（2026-12-27，计划 `docs/superpowers/plans/2026-12-27-p5-extensions-plan.md`）。
> 自动化验收见 `docs/build-notes.md` §3.15；本清单只覆盖无法在 CI/假后端中验证的真实
> BarTender/CodeSoft、实体打印机、WebView2 运行时、局域网发现与工作台 GUI 交互。
> 每项记录「通过 / 失败 / 跳过（原因）」，失败时附截图、日志与错误文案原文；不得以
> 自动化结果替代真实环境结论。

## 0. 前置条件

- Windows 10/11 x64；已安装并可正常启动的目标软件：
  - BarTender（Automation 可用，注册 ProgID `BarTender.Application`；建议 2019 及以上）；
  - CodeSoft（注册 ProgID `Lppx2.Application`，模板可被其打开）；
  - 至少一台实体/虚拟打印机（如 Zebra 热敏、Microsoft Print to PDF）。
- 图码通已安装许可证、初始化 SQLite 数据库并存在启用 ADMIN；能进入登录后的主界面。
- 准备测试素材：
  - BarTender `.btw` 模板：含 2–3 个命名子串（如 `name`、`qty`、`createTime`），
    可接受外部 Excel 数据源；
  - CodeSoft `.lbl` 模板：含变量 `name`、`qty` 等；
  - 标签图片：含中文行、数字、二维码（用于工作台）；
  - 两台同一局域网机器（发现验证）；防火墙放行 TCP `54322`、UDP `54321`/`54323`、
    mDNS UDP `5353`（或临时关闭防火墙对比）。
- 观察工具：`Event Viewer`/应用日志 `data/logs`（或 `logs/optilabel.log`）、
  `netstat -ano`、`curl.exe`、WebSocket 客户端（如 `websocat`）、任务管理器。
- 安全：使用测试打印机与测试模板；验证结束清理 `%TEMP%/bartender-template-*.btw`
  与 `%TEMP%/codesoft-template-*.lbl` 残留（前者按源语义保留，可人工删除）。

## 1. BarTender（`prtToolType=2`）

| # | 操作 | 预期结果 | 记录 |
| --- | --- | --- | --- |
| B1 | 在 Windows「运行」输入 `reg query HKCR\BarTender.Application\CLSID` | 返回 CLSID（ProgID 已注册）；应用启动无 COM 连接错误 | |
| B2 | 打印模板页选择 BarTender 模板与打印机，单行数据（`name=Tom,qty=2`）测试打印 | 返回 `打印成功`；标签按模板变量打印；BarTender 窗口按自动化方式启动/复用，不弹模态阻塞 | |
| B3 | 再次测试打印第二行数据 | 复用同一 BarTender 应用实例（任务管理器只有一个 BarTender 进程）；变量更新正确 | |
| B4 | 配置多列：`multicolumnPrint=true`、`datasPath=%TEMP%/p5-bartender-datas`、`datasFileName=labels.xlsx`，打印 3 行数据 | 打印成功；生成 `labels.xlsx`，首表 `Sheet1`（或既有首表名），表头=首行字段顺序（经详情页测试打印时末尾含 `requestTimeZone`），数据行为文本；整数/浮点/布尔/日期 `yyyy-MM-dd HH:mm:ss` 正确，null 为空白；BarTender 一次 `PrintOut` 打出全部行 | |
| B5 | 数据源文件名改为 `labels.xls` 重复 B4 | 生成可被 Excel 打开的 `.xls`（BIFF8），首表/表头/数据同 B4；中文与 emoji 不截断 | |
| B6 | 预先放置一个含第二工作表/样式的 `labels.xlsx` 后重复 B4 | 首表名保留、旧行清空；第二工作表/样式/公式丢失（P-217 已有意重建）；BarTender 仍可读取首表 | |
| B7 | `multicolumnPrint=true` 且 `datasPath` 为空 | 业务错误 5000：`客户端配置文件数据源路径datasPath属性不存在,无法使用bartender多列打印,请检查配置文件信息`；不打印、不生成文件 | |
| B8 | `multicolumnPrint=true` 且 `datasFileName` 为空 | 业务错误 5000：`客户端配置文件数据源文件名datasFileName属性不存在,无法使用bartender多列打印,请检查配置文件信息` | |
| B9 | 数据源目录设为只读/不存在且不可创建 | 业务错误 5000：`写入 bartender 多列打印数据源文件失败`；不打印 | |
| B10 | 使用不存在的 `.btw` 模板或损坏模板 | 用户可见 `BarTender 打印失败，请检查打印机连接`（已建对象后的失败）或 `BarTender 打印失败`；不崩溃、不挂起 UI | |
| B11 | 选择离线打印机后打印 | `BarTender 打印失败，请检查打印机连接` | |
| B12 | 退出图码通（正常关闭） | 通过 `PrintServices::shutdown` → `Dispatcher.shutdown` → `Quit(false)` 退出自动化实例；任务管理器无残留 BarTender 进程（异常终止不保证，见 P-222） | |
| B13 | 使用 `labelTempData` 上传模板（打印模板页新建非 OPTI_LABEL 模板） | 生成 `%TEMP%/bartender-template-*.btw` 并打印；按源语义临时文件保留，不自动删除 | |

## 2. CodeSoft（`prtToolType=3`）

| # | 操作 | 预期结果 | 记录 |
| --- | --- | --- | --- |
| C1 | `reg query HKCR\Lppx2.Application\CLSID` | 返回 CLSID；应用可被无窗口自动化激活 | |
| C2 | 选择 `.lbl` 模板与打印机，单行 `name=Tom,qty=2` 测试打印 | 返回 `打印成功`；CodeSoft 打开模板、切换到指定打印机、变量写入成功、打印一次并执行 FormFeed | |
| C3 | 多行（3 行）打印 | 每行变量更新后各 `PrintLabel` 一次，最后统一 `FormFeed`；行间无变量串值 | |
| C4 | 输入控件观察（可选，Process Monitor/CodeSoft 状态） | `Open` → `ActiveDocument` → `Printer.SwitchTo` → `Variables`（Free/Form）→ `PrintLabel` → `FormFeed` → `CloseAll(1)`；`CloseAll` 在成功/失败后都执行 | |
| C5 | 用错误模板路径/不可读文件 | 5000：`打印工具类型[CodeSoft]执行失败: CodeSoft, 错误: Read file fail: {原因}` 或 `Open file fail: {绝对路径}`（重试 3 次后） | |
| C6 | 模板缺少活动文档/无法打开 | 5000 内含源文案：`获取打印模板控件属性失败，请用codesoft软件调试后，重新上传模板重试` | |
| C7 | 打印机离线或拒绝任务 | 5000 包装 `打印工具类型[CodeSoft]执行失败: CodeSoft, 错误: {COM/打印失败}`；超时（60s）为 `CodeSoft 打印超时`；失败后 `CloseAll(1)` 清理 | |
| C8 | 用 `labelTempData` 上传 `.lbl` | 生成 `%TEMP%/codesoft-template-*.lbl`，成功或失败结束后删除；调用方自带模板不删除 | |
| C9 | 通过详情页测试打印（非直接 Provider） | 请求行包含 `requestTimeZone`，CodeSoft 两组变量集合都应写入该值（多出的变量不影响模板） | |

## 3. WebView2 HTML 渲染（真实运行时）

| # | 操作 | 预期结果 | 记录 |
| --- | --- | --- | --- |
| W1 | 系统查询 WebView2 Runtime（`Get-ItemProperty HKLM:\SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5} DisplayVersion`） | 有版本号（本机自动化实测 159.0.4402.78）；缺失时应用快速失败而非加载崩溃 | |
| W2 | HTML 打印（contentToPdf=true）：页面含彩色背景、页眉页脚文字、图片与中文 | 输出 A4 PDF；背景色保留；无浏览器页眉/页脚/URL；缩放 1.0、默认约 0.4in 边距；中文使用系统字体 | |
| W3 | 用 `lopdf`/PDF 工具检查页面尺寸 | A4 MediaBox ≈595.44×841.68 pt（±2pt） | |
| W4 | HTML 自绘（contentToPdf=false）打印彩色块 | 目标像素尺寸截图，背景为白色（透明区域合成白底），非全白；仅首页/当前视口 | |
| W5 | HTML 含 `<script>document.body...</script>` | 脚本不执行（与源渲染器一致），页面静态内容正常 | |
| W6 | 空 HTML/仅空白 HTML | 系统错误 `HTML 内容为空`；不生成文件 | |
| W7 | 故意构造渲染失败（如超大 HTML >约 2MB） | 失败固定文案 `HTML 渲染 PDF 失败`（2MB 限制见 P-223）；UI 不阻塞 | |
| W8 | 临时目录检查 | 每次调用创建 `%TEMP%/ol-webview2-<pid>-<seq>`，结束后删除；失败时重试约 2 秒，极端情况可能残留至进程退出（P-225） | |
| W9 | 无 WebView2 Runtime 的机器（可选） | 快速失败并记录「当前环境缺少 WebView2 Runtime」类诊断；gated 冒烟打印 SKIP 原因，不伪造通过 | |

## 4. 设备发现（两台机器）

### 4.1 配置与启动

| # | 操作 | 预期结果 | 记录 |
| --- | --- | --- | --- |
| D1 | 两台机器 `discovery.enabled=true`，设置不同 `clientId`/`clientName`、相同 `port`，启用 udp/mdns/gossip；确认 `server.port` 与发现端口不冲突 | 两台应用启动后 `/api/discovery/status` 返回 `enabled=true`、`activeProviders=["udp-multicast","mdns","gossip"]` | |
| D2 | 两机同一子网，防火墙放行（或临时关闭） | 30 秒内双方 `/api/discovery/peers` 看到对方 `clientId/clientName/ip/port/printers/lastSeen`；`peerCount=1` | |
| D3 | 在 A 机触发心跳：`curl -X POST http://127.0.0.1:8080/api/discovery/heartbeat` | 返回 `"heartbeat triggered"`；B 机该 peer 的 `lastSeen` 刷新 | |
| D4 | 关闭 B 机应用 | A 机在 peerTimeout（默认 15s）+清理间隔内收到 OFFLINE，`peers` 移除 B；`status.peerCount=0` | |
| D5 | 重启 B 机 | A 机重新 ONLINE，打印机列表随 B 机配置更新 | |
| D6 | B 机修改 `clientName` 后重启 | A 机收到 UPDATE/ONLINE，名称更新 | |

### 4.2 分协议验证

| # | 操作 | 预期结果 | 记录 |
| --- | --- | --- | --- |
| D7 | 仅启用 UDP 组播（关闭 mdns/gossip） | 两机互见；`netstat -ano` 可见 UDP 54321 绑定；抓包报文首字节 `0x01` + 大端长度 + JSON（可选） | |
| D8 | 仅启用 mDNS | 两机互见；`dns-sd -B _print-discovery._tcp local`（或 mDNS 浏览器）能看到实例名=clientId，TXT 含 `clientId/clientName/ip/printers/lastSeen` | |
| D9 | 仅启用 Gossip，A 配置 seedNodes=B:54322 | A JOIN 后互见；等待 protocolPeriod 后成员表稳定；关闭 B 后 A 在 suspectTimeout 后标记 DEAD 并移除 | |
| D10 | 同时启用三协议 | 同一 peer 只出现一次（按 clientId 聚合）；打印机列表取最新 | |

### 4.3 禁用与接口

| # | 操作 | 预期结果 | 记录 |
| --- | --- | --- | --- |
| D11 | 两机均 `discovery.enabled=false` 启动 | 无 UDP/TCP 发现端口监听（`netstat -ano \| findstr ":54321 :54322 :54323"` 为空）；`/api/discovery/peers` 返回 404；打印机查询页显示 `已刷新:本机 N 台(远程发现未启用)` 与占位 `发现模块未启用或无远程打印机` | |
| D12 | 配置非法（如 `discovery.port=0` 且开启） | 应用仍可启动；日志告警并按未启用降级；远程表未启用提示 | |
| D13 | 打印机查询页刷新 | 远程表列 `客户端名称/IP 地址/端口/打印机列表`，行来自在线 peer；`printers` 显示 `[A, B]` 形式，空列表 `[]`；摘要 `已刷新:本机 N 台,远程 M 台` | |
| D14 | REST 契约：`curl http://127.0.0.1:8080/api/discovery/peers`、`/self`、`/status` | 返回 `ApiResult{success:true,code:0,message:"成功",data:...}`；`self` 包含自身信息；`status` 字段 `enabled/peerCount/activeProviders`；任意 HTTP 方法均可（源 `@RequestMapping`） | |
| D15 | WS 契约：连接 `ws://127.0.0.1:8080/ws/discovery`，发送 `{"action":"peers"}`、`{"action":"status"}` | 连接不主动推送；每个请求收到一次 `ApiResult` 响应；非 JSON/未知 action/`{"action":null}` 静默忽略且连接保持（P-244） | |
| D16 | 退出应用 | 发现服务在目录监控后、打印队列前停止；Gossip LEAVE/mDNS goodbye、端口释放；另一机在超时内收到 OFFLINE | |

## 5. 从图生成工作台（GUI）

> 前置：标签模板详情页存在参考图；至少 2 个启用目标字段；OCR 引擎可用；准备一张含
> 中文行与二维码的图片。以下步骤在 EDIT 与 VIEW 两种详情模式下分别抽查。

### 5.1 打开与识别

| # | 操作 | 预期结果 | 记录 |
| --- | --- | --- | --- |
| R1 | 详情页有图、非 VIEW，点击「从图生成」 | 打开全幅 90% 弹窗「从图生成 · 规则配置」；左侧参考图，右侧「识别文本/二维码文本」Tab；识别中显示「识别中…」；完成后显示行文本与二维码 | |
| R2 | 无参考图时点击入口 | 入口禁用或提示需先选择图片（按源启用条件）；不打开空工作台 | |
| R3 | 重复点击入口/弹窗已打开 | 不叠层、不重复打开 | |
| R4 | 使用损坏/不可读图片或 OCR 引擎不可用 | 文字轨显示「文字识别失败:…」可重试；二维码轨独立错误；弹窗可关闭；重试后恢复 | |
| R5 | 关闭后再次打开同一图片 | 命中静态缓存（路径+大小+mtime+净化策略），立即显示上次识别结果；更换净化策略后重新识别 | |

### 5.2 标记与合成

| # | 操作 | 预期结果 | 记录 |
| --- | --- | --- | --- |
| R6 | 在文本轨拖选中文值，点击「忽略未标」 | 生成段色块（组名 segN）；未标行/字符显示忽略通配折叠；底部规则可继续添加 | |
| R7 | 同区间再拖选一次 | 复制新段（新组名），两段独立配置 | |
| R8 | 双击段色块/忽略色块 | 取消该段/恢复忽略区间；IF 撤销不可用（按源无撤销） | |
| R9 | 跨行拖选 | 行内分段/跨行段按源规则生成；主规则严格模式以 `\n` 连接 | |
| R10 | 为段选择目标字段（含同区间兄弟段同字段） | 兄弟段同字段被拒绝并清空选择；不同区间可绑定同一字段 | |
| R11 | 切换值档位（不限/数字/字母数字） | 主规则组体随档位变化；数字引用 `$n` 正确显示 | |
| R12 | 编辑替换规则并失焦；打开「模板」插入 `@date:` | 替换规则写回段/字段级并跨行同步；格式转换模板弹窗可勾选/取消/日期源与目标格式，反馈文案与计数正确；零变更不写回 | |
| R13 | 主规则输入框编辑后回车；点击「恢复」 | 手改规则生效；恢复回到自动合成；引用失配按行警示（重复失配去重） | |
| R14 | 锚点模式开启/关闭 | 锚点模式仅含段行以 `\n[\s\S]*?` 连接；关闭回严格模式；忽略-only 行在锚点模式丢弃 | |
| R15 | 二维码轨：输入/编辑/删除手动码，切换多码，拖选动态区间 | 码内容输入弹窗显示转义预填，还原/净化/空白拒绝；切码清空码段与忽略；删除手动码需确认；歧义命中提示 | |
| R16 | 码轨忽略/包含恢复/双击取消/同段复制 | 与文本轨一致；码主规则折叠为 `(?:.*?)` | |
| R17 | 左侧参考图画布 | 行框/段/忽略/二维码叠层位置与右侧文本一致（等宽近似允许少量像素差）；点击叠层选段、双击取消、空白按行框字符命中选段；不支持图片拖选 | |
| R18 | 参考图预览 | 打开/关闭预览后工作台状态保留；预览期间工作台卸载、关闭后重挂 | |

### 5.3 测试与确认

| # | 操作 | 预期结果 | 记录 |
| --- | --- | --- | --- |
| R19 | 点击「测试」 | 测试弹窗预填识别全文与码行；输入防抖 300ms/失焦回测；三列结果与 ✓ 命中；码主规则全码命中正确 | |
| R20 | 点击「确认」 | 打开确认结果弹窗（最大 1040px、随父宽自适应；源固定 960px）：双主规则 + 四列可编辑规则表；**不显示新增/覆盖/冲突统计条数**；footer「返回 / 确认」；异常警示可见 | |
| R21 | 编辑规则单元格为空白后确认 | 空格子折叠为保留存量表达式，不误清；非空 trim 后覆盖 | |
| R22 | 清空主规则输入框后确认 | 生成清除意图，应用后详情页主规则置空；若输入等于打开时工作台值则原样回填（即使与存量相同）；初始显示值回落到存量（P-247/源 `initialMasterRule`） | |
| R23 | 主规则非法/引用越界/`@date:` 条数错误时确认 | 聚合错误提示阻止应用；修正后可确认 | |
| R24 | 确认应用 | 弹窗关闭；详情页规则表按 targetField 覆盖（ocr/qrcode/escape 非空覆盖）、新字段追加、未生成字段与备注保留；双主规则回填；dirty=true；toast `已生成/覆盖 N 条规则并回填主规则,尚未保存,请点击「保存」生效`；首个变更行滚动并双脉冲高亮、选中 | |
| R25 | 不点详情页「保存」直接返回列表或重新打开 | 规则/主规则**不落库**，仍为原值（工作台回填仅内存） | |
| R26 | 点击「保存」后重开详情/工作台 | 规则与双主规则已持久化；再次打开工作台回显存量规则（`reproduce_existing`），组名/字段/档位/替换规则/忽略区间保持一致 | |
| R27 | 工作台有改动时 Esc/取消/✕ | 弹「放弃确认」，危险按钮「放弃/删除」默认焦点为「取消」，Enter 恒取消；无改动直接关闭；查看模式/识别中直接关闭 | |
| R28 | 关闭工作台与各二级弹窗 | 焦点归还工作台默认按钮（编辑「确认」/查看「测试」）或详情页面；Tab/Shift+Tab 在弹窗首尾回绕，不逃逸到主壳；主壳 F11/全局快捷键在弹窗打开时不生效，关闭后恢复 | |
| R29 | VIEW 模式打开 | 弹窗只读；footer 仅「测试 / 关闭」；无「添加/恢复/确认」等编辑动作；识别与测试可执行；关闭后详情不变 | |
| R30 | 打开工作台后主界面截图/主题/搜索等快捷键 | 弹窗期间全局快捷键让位；关闭后恢复；工作台不被主壳弹窗覆盖 | |
| R31 | 画布缩放/滚动/Unicode 宽字符/emoji | 叠层随图片缩放对齐；宽字符/emoji 使用 UTF-16 偏移近似，允许像素级差异（P-245/P-252），段范围/提取值正确 | |

## 6. 结果汇总模板

- 环境：Windows 版本、BarTender/CodeSoft 版本、WebView2 Runtime 版本、打印机型号、
  两台机器 IP/主机名、图码通版本与配置（`discovery.*`）。
- 通过：列出编号；失败：编号 + 实际文案/截图/日志；跳过：编号 + 原因（如未安装软件、
  无实体打印机、无第二台机器）。
- 已知差异复核：P-217/P-218/P-220/P-222（BarTender 多列/BIFF8/时区列/catch-all）、
  P-223～P-225（WebView2）、P-226～P-244（发现）、P-245～P-254（工作台）是否可接受；
  用户签字后写入 `docs/parity/README.md` 的 P6 签收状态。
