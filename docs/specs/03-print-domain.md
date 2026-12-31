# 打印域规格（源自源项目源码分析）

> **审核修订（2026-12-21，优先于下文）**
> - **多联边距公式更正**：`printLeft=(leftMargin + row*(paperW + printPaperRowMargin))*K`；`printTop=(topMargin + col*(paperH + printPaperColMargin))*K`；`panelMinY` 用 colMargin（源 CreatePdfUtil.java:503-505,536-537 与 PrintPanelGraphicsRenderer.java:243-244）。加 `row=2,col=2,margin 非0` 单测。
> - **两套坐标/分页模式参数化**：`CoordinateMode::LegacyPdf`（CreatePdfUtil：组件坐标 `/s` 后直接加已乘 K 的纸偏移；表格溢出复用下一页槽位）与 `CoordinateMode::Graphics`（PrintPanelGraphicsRenderer：全部 mm×K×dpiScale；表格溢出独占新页）。按 `contentToPdf` 分派：true → LegacyPdf（PDF 预览亦用 LegacyPdf），false → Graphics；GDI 位图打印采用 Graphics 语义与 A4/设备 DPI 规则。两模式各自 Golden。
> - **渲染后端**：PDF 源（VECTOR/BITMAP/VECTOR_DRAW）经 `pdfium-render` 按打印 DPI 光栅化 → GDI 位图打印（非矢量直送，记 parity）；SVG 源经 `resvg` 光栅化；HTML 源经 WebView2 `PrintToPdf`（contentToPdf=true）或 WebView2 截图光栅化（false）；IMAGE 源走 GDI 位图（非 RAW）。RAW/POSTSCRIPT/PCL 仍走 winspool RAW；TEXT_PLAIN 走 TEXT；TIFF 转 PNG（源 DocDelivery 语义）。
> - **模板格式分派**：`TemplateFormatRegistry.sniff` 源全仓未调用；OPTI_LABEL 由 `resolveTemplateFormat` 决定（jsonData→json，否则 xml；非 TEMPLATE 取配置 defaultTemplateFormat）；指令路径只认显式 `templateFormat`（已注册则解码生成，否则 `#key#` 占位符）；filePath 的 `.yaml` 会被注册为 TEMPLATE 却按 XML 解码失败（源行为，保持）。`rect→box`/`roundedRect→circleRectangle` 迁移只在**设计器加载**时做，不在打印解码器。
> - **指令生成器**：不使用多列/行列布局；`SIZE` 取 panel.paperWidth/Height；TSPL `PRINT` 取 ctx.copies（默认 1，`PdfPrintContext.createDefault()` dpi 0→203、copies 1），EPL 恒 `PRINT 1`；只用 left/top margin。ESC/POS 输出**可读标记文本**（`ESC @` 等字符串）经 UTF-8 RAW 发送，不是 0x1B/0x1D 原始控制字节。
> - **指令分派与错误文案（P3a 对齐）**：指令路径仅当 `templateFormat` 显式非空且已注册（`xml`/`json`/`yaml`，区分大小写）时解码模板生成指令并一次性发送（UTF-8 一帧）；否则走占位符路径且不嗅探内容——模板按 UTF-8 损失性解码，模板为空串或 `printDatas` 为空时不发送，否则逐条数据做 `#key#` 字面量替换（`null` → 空串，未出现占位符保留）后每条数据发送一帧。解码失败文案 `模板解析失败`；发送异常由 `dispatch::send_instruction_frames` 统一包装**唯一一层**外层前缀 `打印服务异常:`（`AppError::internal(format!("打印服务异常:{cause}"))`，对应源 `ZplPrintProviderImpl.java:80` 等 Provider 的外层包装；源 `InstructionPrintUtil` 的内层文案 `Print fail: {getErrMsgByException}` 作为原因包含在同一前缀内）。P3c Provider 必须原样透传 `打印服务异常:` 与 `模板解析失败`，不得再次包装或改写。
> - **P3a 实现位置与 parity 引用**：`ol-core::print` 已按本规格落地 `decode`（XML/JSON/YAML）、`data`（`$P{}`/`$T{}`）、`plan`（表格分页）、`instruction`（ZPL/TSPL/EPL/ESC-POS）、`dispatch`（显式格式生成、占位符帧与发送包装）与 `validate`（保存前校验）；打印机枚举与 RAW 发送位于 `ol-app::winspool`（唯一新增的 `unsafe` 白名单模块）。已知差异逐项登记于 `docs/parity/README.md` 并待 P6 签收：显式注册格式 P-60、交叉占位符顺序 P-61、`PrintData` 类型承载 P-62、`text` 前缀截断 P-63、日期模式子集 P-64、动态组件 `codeText=null` 容错 P-65、`printAttribute=None` 容错 P-66、文件回退不在 P3a P-67、表头高度解析 P-68、表格行非对象 P-69、指令坐标 1 ulp P-70、lossy UTF-8 粒度 P-71、ZPL 颜色解析 P-72、四语言图片解码 P-73～P-76、Winspool 枚举/RAW P-77～P-79、YAML/JSON 解码资源上限与解析深度 P-80、图片格式覆盖 P-81、极端坐标加法饱和 P-82、非有限数值回退与显式 null 列表归一 P-55/P-56；Golden 夹具与验收命令见 `docs/build-notes.md` 与 `crates/ol-core/tests/fixtures/print/README.md`。
> - **P3c 实现与实测修订（2026-12-26）**：打印引擎落在 `ol-print::engine`（请求/错误/渲染策略/任务与回调/队列/Dispatcher/五类 Provider），Winspool RAW/GDI 位图/文档投递与打印机枚举位于 `ol-app::winspool`。Rust 可观察差异以 parity 为准：`requestTimeZone` 以 `UTC±HH:MM` 字符串写入每行（P-124/P-142）；队列为 per-printer FIFO 工作线程（P-136）；`printByTemplate` 批次 PDF 后光栅化交位图后端（P-137，源 PDFBox `PdfPageableI` 矢量直送）；自绘式 PDF/SVG/HTML 统一光栅化（P-02/P-128）；指令 Provider 错误单层前缀（P-141）与模板日志差异（P-167）；入口上限由 `PrintDispatcher::print` 路由前统一执行（模板 10 MiB/内容 50 MiB，含 `filePath`/`tempPath` 元数据；请求体 64 MiB/YAML 别名 50，P-125/P-147）；HTML 渲染端口占位（P-130）；输出根目录 `user.dir` 时点（P-165）。规格正文中的 Java 行为保持不变。
> - **方向双语义**：printByTemplate 用 `"p".equalsIgnoreCase` 定 PORTRAIT/LANDSCAPE；CreatePdfUtil.applyPageRotation 用 `Integer.parseInt(printOrientation)` 后原样 `setRotation`（不限 90 倍数，如 `360`；失败 0）。两者都保留。
> - **输出与临时文件**：OPTI_LABEL PDF 输出目录 `user.dir/pdf/yyyy-MM-dd/`；BarTender 临时 `.btw` 不删、CodeSoft `.lbl` 结束时删；其余临时文件（batender 多列数据源、WebView2 user-data）放 `C:\Users\bajins\AppData\Local\Temp`（`std::env::temp_dir()`）。
> - **条码生成**：rxing 必须启用 `encoders` 及所需码制 feature（覆盖 EAN_8/UPC_E/EAN_13/UPC_A/QR/CODE_39/CODE_93/CODE_128/ITF/PDF_417/CODABAR/DATA_MATRIX/TELEPEN/AZTEC）；`barcoders` 2.0 仅 code11/code128/code39/code93/codabar/ean13/ean8/ITF/ean_supp（无 UPC_A/MSI/POSTNET）。**缺失码制自实现**（用户要求零差异）：Code11、MSI/Plessey、Standard 2 of 5、POSTNET、Royal Mail CBC、USPS Intelligent Mail、UCC/EAN-128 与 GS1-128 分段、Code39/93 Extended、BOOKLAND 包装；每项带编码表与测试向量。
> - **字体**：`print.fonts-dir-path` 默认改为 `data/fonts`；扫描 `*.ttf`（+系统字体回退：SimSun/微软雅黑/等线，TTC face 匹配中文名）；优先级 原名>default>任意>系统回退>内置 ASCII 字体（printpdf BuiltinFont，非 CJK）。排版度量统一用 hmtx 线性宽度（无 kerning；逐字符 `Math.round(advance*1000/unitsPerEm)` 取整后求和，再 `*fontSize/1000`，与 PDFBox `getStringWidth` 一致），**光栅与 PDF 共用同一 glyph 位置 run**（cosmic-text 仅负责字形栅格化，不启用 shaping/kerning 影响断行）。
> - **printpdf**：钉 0.14.0；支持 TTF/OTF/TTC（face index）嵌入、保存自动子集、贝塞尔/椭圆/波浪线、虚线、图片 XObject、`glyph_widths`；无 shaping/裁剪、原点左下。
> - **设计器数据源**：密码字段为源 `PasswordObfuscator`（固定异或 + Base64）混淆，必须复刻以保证存量模板可解密；EXCEL 用 calamine 读缓存值（公式求值与 POI 差异记 parity，必要时补基础公式求值）；JSON_URL 实现源 jpath 子集 `$ / $.a.b / $.a.b[*]`（仅 http/https，10s 超时）；SQL 仅允许单条 SELECT/WITH、`:name` 绑定、MAX_ROWS=1000、10s 超时；计算字段 exp4j 纯算术否则顶层 `+` 字符串拼接。DATABASE：SQLite（rusqlite 逐次连接）+ MySQL/PostgreSQL（sqlx，无 sqlite feature）。
> - **打印弹窗**：设计器打印弹窗构造 PrintRequest（写 `tempDataByte`、不设 prtToolType）后**直调 OPTI_LABEL 队列**（`OptiLabelPrintUtils.print(request, TEMPLATE, VECTOR, true, "json", createDefault(), taskId, null)`），不经 PrintDispatcher；VIEW 只读会话打印不落模板；取数合并规则按 `PrintDialog.buildDatas`（首行 merge 入手动行、数据集行合入 `printTableDatas`）。Rust 弹窗为 Slint 内容区模态卡片（左参数 300px 可滚动、右预览 `image-fit: contain`），预览经 `render_preview_with_env` 注入固定系统参数，差异见 P-205/P-206。
> - **COM**：STA 线程 + 消息泵（PeekMessage 循环）；BarTender 持久单例 btApp/btFormats + 退出钩子；DISPID 缓存表；支持 DISPATCH_PROPERTYPUT、VT_DISPATCH/VT_BYREF；PrintOut/PrintLabel 重试 3 次(200ms)；超时后重建工作线程；错误文案矩阵对齐；ProgID 未注册时测试 skip。P5 Task 2 已落地 BarTender/CodeSoft Provider 与多列数据写入（`ol-print::engine::provider` / `ol-print::engine::com::excel`）：`.xlsx` 用 rust_xlsxwriter、`.xls` 用最小 BIFF8（CFB v3 + LABEL/NUMBER/BOOLERR/BLANK，calamine 读回验收）；既有数据源文件重建保留首表名、清空旧行，但丢失其它工作表/样式/公式（P-217/P-218）。源 `BartenderUtils.doPrintCom` 的 `catch (Exception)` 会把 datasPath/datasFileName 缺失与多列写入失败的 `PrintException(5000, ...)` 再包装为 `PrintSystemException("BarTender 打印失败")`；Rust 直接返回规格所列 5000 业务文案（P-222）。数据值形态（Date 字符串、Double/BigDecimal 文本、null/数组/对象）差异见 P-220；CodeSoft 错误包装与超时/重试执行模型见 P-219/P-221。
> - **WebView2**：user-data 放 temp 目录；STA/消息循环；等待 NavigationCompleted；`PrintToPdf` 设置 A4（8.27×11.69in）、ShouldPrintBackgrounds=true、无页眉页脚、scale 1、默认边距、超时与关闭；错误文案「HTML 内容为空」「HTML 渲染 PDF 失败」；与 Flying Saucer 的差异记 parity。P5 Task 3 已落地于 `ol-app::webview2`（每次调用专用 STA 线程 + 30 秒超时；截图白底合成与尺寸重采样；差异见 parity P-223～P-225）。
> - **设备发现**：P5 Task 4 已落地 `ol-print::discovery`（`PeerInfo`/`DiscoveryEvent`/`DiscoveryStatusResult`、注入时钟的 `PeerRegistry`、UDP 报文编解码与本机组播 Provider、Gossip/SWIM 纯状态机 `GossipEngine` 与 TCP/UDP `GossipProvider`）。`PeerInfo` 与 `GossipMessage` 序列化字节、枚举大小写与字段顺序与源 Jackson Golden 哈希逐字节一致（测试固化）；UDP 报文 4096 上限、接口选择排除链路本地地址并以 `IP_MULTICAST_IF` 固定出口、Gossip TCP 帧按源 4 MiB、JOIN 携带成员表修正种子加入缺陷；配置在映射期按源 JSR-303 下界校验并限制定时器上界（0/极值返回错误且不启动任务）；差异见 parity P-226～P-237。P5 Task 5 已落地 mDNS Provider（mdns-sd 0.23，TXT/续约/注销对齐源）、`DiscoveryServiceImpl` 编排（注册表 + 事件广播 + 过期清理）、发现 REST（任意方法）与 `/ws/discovery` 请求-响应接口、应用装配/停机与打印机查询远程表；差异见 P-238～P-243。
> - **外部契约**：PrintRequest JSON 中 `labelTempData/pdfData` 为 Base64 字符串（serde 自定义）；`ConnectTestResult.currentTime` 为 Jackson `java.util.Date` 序列化字符串（以 Java 实测样例固化）；`PrintTaskResult.createTime/finishTime` 与 `PeerInfo.lastSeen` 为 epoch ms；线协议 21 字段 + 2 个 @JsonIgnore 派生字段（tempDataByte/requestTimeZone）。
> - **生命周期**：统一 shutdown coordinator（tokio 任务、打印队列、目录监控、COM STA、WebView2、发现协议）；COM 阻塞调用无法取消时丢弃该 STA 线程并重建。
> - **barcoders 事实**：无 UPC_A/MSI/POSTNET；`rxing` 无 Code11/MSI/POSTNET/RoyalMail/USPS IM。

> 路径缩写：`P/` = `src/main/java/com/bajins/optilabel/print/`，`V/` = `src/main/java/com/bajins/optilabel/view/page/printer/`，`WS/` = `websocket/handler/`。

## 1. PrintRequest / 配置 / 内容来源 / 三模式

**PrintRequest**（JSON 键=字段名驼峰）：
| 字段 | 类型 | 默认 | 说明 |
|---|---|---|---|
| prtToolType | Integer | null | 1-7 |
| printServiceName | String | null | 逻辑名→物理名回写 |
| labelTempData | byte[] | null | 模板直传 |
| tempDataByte | byte[] | null | @JsonIgnore，下游模板字节 |
| tempPath | String | null | 本地模板路径(Bartender/CodeSoft/指令) |
| printDatas | List<Map<String,Object>> | null | 行内字段动态 |
| printMode | String | null(视 sync) | sync/async |
| callbackUrl | String | null | 非空=回调模式 |
| printRenderMode | String | null | 未传用配置 defaultRenderMode |
| contentToPdf | Boolean | null | 未传按来源 |
| templateFormat | String | null | xml/json/yaml |
| textToOutlines / embedSubset | Boolean | null | 未传用配置 |
| htmlData/jsonData/xmlData/textData/imageData/svgData | Object | null | byte[] 或 Base64/明文 String |
| pdfData | byte[] | null | 成品 PDF |
| filePath | String | null | 最高优先级，读文件按扩展名嗅探 |
| ocrNo | String | null | 打印成功后回写 OcrLog.printedAt |
| requestTimeZone | TimeZone | null | @JsonIgnore，Dispatcher 写入每行 |

`isSyncMode()`：callbackUrl 非空→false；`"async".equalsIgnoreCase(printMode)`→false；否则 true。

**PrintConfig**（`print.*`）：printDpi=300、fontsUseTtf=true、fontsDirPath="fonts"、fontsDefault="SimSun"、fontsOptional=""、datasPath="datas"、datasFileName=null、multicolumnPrint=false、defaultRenderMode="vector"、defaultContentToPdf=true、defaultTemplateFormat="json"、defaultTextToOutlines=false、defaultEmbedSubset=false。

**PrintAttribute**：printCopyNum、printPaperWidth/Height Float、printLeft/Right/Top/BottomMargin Integer、printPaperColNum/RowNum Integer、printPaperColMargin/RowMargin Integer、printOrientation（仅 `"p"` 为纵向，其余横向）。归一化默认：份数 1、纸宽/高依次取 画布>面板>60×50mm、边距 0、行列 1、间距 0、方向 `"p"`；仅 null 才补。

**ContentCodec**：null→null；byte[]→UTF-8；String 若长度≥4、4 的倍数、匹配 `^[A-Za-z0-9+/]+={0,2}$`→Base64 解码(UTF-8)，否则明文；其他类型 toString()。图片：byte[] 优先，否则 Base64 解码。

**内容来源优先级**：filePath > htmlData > jsonData > xmlData > pdfData(len>0) > textData > imageData > svgData > labelTempData(TEMPLATE)。filePath 扩展名：pdf→PDF；html/htm→HTML；json/xml→TEMPLATE；txt→TEXT；png/jpg/jpeg/gif/bmp/tif/tiff→IMAGE；svg→SVG；其余若格式注册表已注册该扩展名→TEMPLATE；否则 PrintSystemException("不支持的文件类型")。prepareTemplateSource：jsonData/xmlData 经 ContentCodec 转 UTF-8 写 tempDataByte；否则 labelTempData→tempDataByte。校验：路由必填 prtToolType+printServiceName（错误码 4001）；TEMPLATE 必须 printDatas 非空；PDF/TEXT/IMAGE/SVG 对应字段非空。

**三模式**：callbackUrl 非空→返回 taskId；printMode=async→返回 taskId；否则同步 future.get(60s)：SUCCESS→`"打印成功"`，否则 PrintException(5000, resultMsg)，超时→PrintException(5000,"打印超时") 并 cancel。默认参数：renderMode=RenderMode.fromName(printRenderMode 或配置)；contentToPdf：显式值否则 `(TEMPLATE|HTML) && defaultContentToPdf`；templateFormat：显式值否则 TEMPLATE 时 jsonData→"json"、其余→"xml"，非 TEMPLATE 取配置；ctx=PdfPrintContext(printDpi, PORTRAIT, 1, textToOutlines, embedSubset)。

## 2. 引擎、调度、任务、回调

**PrtToolType**：1 OPTI_LABEL、2 BARTENDER、3 CODESOFT、4 ZPL、5 TSPL、6 EPL、7 ESCPOS。ResultCode：SUCCESS(0,"成功")、UNKNOWN(5000,"未知异常")。错误码：4001 参数缺失、2461 未支持工具类型、2462 不支持渲染组合。

**PrintDispatcher**：按 PrintProvider.getType() 建索引，重复 type 抛 IllegalStateException；print()：prtToolType null→PrintException(4001)；未找到→PrintException(2461, `打印工具类型[%s]未找到对应的打印提供者`)；对每行 printDatas 的 Date 值用默认时区格式化 `yyyy-MM-dd HH:mm:ss` 再解析回 Date，并写 `row["requestTimeZone"]=TimeZone`；委托 provider.print。getPrintNames() = 系统打印机名列表。

**逻辑名解析**：requirePrintName 用 逻辑名→物理名 映射（TTL 60s 缓存）；null→PrintException(5000, `打印服务[%s]未找到`)，成功回写 printServiceName。指令类：map.get(logical) → 遍历打印服务以 PrinterName 忽略大小写 contains 匹配；失败 PrintException(5000, `未找到打印服务`/`未找到指定的打印机`/`未找到{tool}打印机`)。OPTI_LABEL 精确 `getName().equals`，找不到 PrintSystemException("打印机服务不存在")。

**指令类引擎**（ZPL/TSPL/EPL/ESCPOS 结构相同）：校验 route+printDatas；resolveTemplate：tempPath 非空且存在则保留，否则校验 labelTempData 非空→tempDataByte；requirePrintName；dispatchInstructionPrint：templateFormat 显式非空且已注册解码器 → 解码 PrintPanel（失败→系统异常 `模板解析失败`）→ generator.generate(panel, printDatas, PdfPrintContext.createDefault()=dpi0, PORTRAIT, copies1) → UTF-8 字节一次性 sendRaw（AUTOSENSE）；否则占位符模式（不嗅探模板内容）：模板按 UTF-8 损失性解码，模板为空串或 printDatas 为空不发送，否则逐条数据对 `#key#` 字面量替换（`null`→空串、未出现占位符保留）后每条数据 UTF-8 发送一帧。发送异常由 `send_instruction_frames` 统一包装 `打印服务异常:{cause}`（单层前缀 `打印服务异常:`；源 `InstructionPrintUtil` 的内层文案 `Print fail: {getErrMsgByException}` 作为原因包含在内；P3c Provider 原样透传、不重复包装）；成功返回 `"打印成功"`。

**OPTI_LABEL 队列**：组装 files/datas（非模板来源 datas=空列表；TEMPLATE 调 pdfLabelConvert、files=tempDataByte）→ PDF 路径 `user.dir/pdf/yyyy-MM-dd/{AR?}{timestamp}-{uuid8}.pdf`（非模板加 "AR" 前缀）→ 入队。线程池：core 10、max 15、keepAlive 60s、队列 200、CallerRunsPolicy、线程名 `printThreadPool`。PrintQueue：每打印机一个队列（Caffeine max 100, expireAfterAccess 1h, 容量 200）与锁（同配置）串行执行；先 take 再加锁；任务 RUNNING→dispatch→SUCCESS("打印成功")/FAIL。TEMPLATE+contentToPdf=true 走 printByTemplate：按 `colNum*rowNum` 批数据，每批生成 `base_i.pdf`，打印（方向 `"p"` 忽略大小写?PORTRAIT:LANDSCAPE）+ 份数（源 `Copies(printCopyNum)` 原样，不做 `max(1, …)` 兜底）；无重试；失败条数=批内数据数；循环前后设置/清理 embedSubset/textToOutlines 标志与字体缓存。TEMPLATE+false：解码（未注册格式回退 XML）→自绘或投递原字节。HTML+true：HtmlToPdfRenderer.render → renderPdfBytes；PDF → renderPdfBytes；TEXT/IMAGE/SVG → renderViaStrategy 无重试。

**任务模型**：PrintTaskManager（内存表，最大 10000，2h 过期）；submit()=UUID 去横线，PENDING，createTime=now；update(taskId,status,msg) 原地改 PrintTaskResult（status/resultMsg/finishTime=now）并发布 PrintTaskStatusEvent；query。状态 PENDING("待处理")、RUNNING("打印中")、SUCCESS("成功")、FAIL("失败")。PrintTaskResult JSON：`{taskId,status,resultMsg,createTime,finishTime}`。回调：单线程，connect 5000ms/read 10000ms，POST PrintTaskResult JSON 到 callbackUrl，失败仅记日志。sync 超时 60s。

## 3. PrintPanel / PrintModel / 模板解码

**PrintPanel**：bgColor、bgImage、gridShow int 0、gridSize int 0、paperWidth float 0、paperHeight float 0、paperScale int 0、charSet、datasourceId、datasourceName、tableId、printAttribute、modelList、modelParameterList、datasourceList、queryParamList、tableHeadFix int 0、firstPageTableHeadHidden int 0、tableNotPrintHeight Integer null。

**PrintModel**：classify、title、inTable false、codeText、zIndex 0、codeFormat、codeWidth 0、codeHeight 0、qrErrorLevel、rotate 0、codeTextSize 0、qrCodeTextFont、borderWidth 0、borderLineSolid false、borderColor、width 0、height 0、top 0、left 0、background、border false、fontEdit false、fontBold false、fontItalic false、fontUnderline false、fontColor、fontFamily、fontSize 0f、fontAlign、fontVAlign(null 视为 top)、lineHeight 0f、letterSpacing 0f、preValue、needPrint、isFix 0、tableTextFirstShow Integer null、barCodeFontPaddingType 0、extProps Map<String,String> null。compareTo 按 top。

**ModelParameter**：id、text、icon、parentId、value、preValue、fx List<String>、layer List<String>、autoAdd、addNumber 0、autoReset、resetValue 0、resetDate 0、timeFormat。
**PanelDataSource**：id,name,type,jdbcUrl,username,password,excelPath,jsonUrl,datasets[PanelDataset{id,name,dataSourceId,query,fields[PanelField{id,name,type,format,formula}],calcFields}]；**PanelQueryParam**：id,name,type,defaultValue。

**classify 全集**：引擎：`image, panel, text, qrcode, barcode, varText, staticBarcode, staticQrcode, circleRectangle, circle, ellipse, breakeLine, arrow, line, box, table, dynImage`；设计器另含 `paper, richtext, checkbox, tablix, list, bandedlist, container, chart, bullet, sparkline, tableofcontents, triangle, diamond`。参数前缀：`db_ fx_ vn_ sys_ tb_`。PrintModelUtil：content 为 `key=value&&...`（text/varText 取 `&&rotate=`；qrcode 取 text/format/width/qrErrorLevel；barcode 取 text/format/width/height/textSize/qrCodeTextFont/rotate/barCodeFontPaddingType，text 做 `%`/`+` 修补后 URLDecoder）；style 为 CSS 内联（z-index/width/height/top/left/color/font-weight/font-style/text-decoration/font-family/font-size/text-align/background/border）。

**解码差异**：
- XML（dom4j，禁 DOCTYPE/外部实体）：根属性 `charSet, tableHeadFix, tablenotprintH→tableNotPrintHeight, firstPageTableHeadHidden, bgColor, bgImage, gradeShow→gridShow, gradeSize→gridSize, pagerWidth→paperWidth, pagerHeight→paperHeight, pagerScale→paperScale, datasourceId, datasourceName, tableId`（空值跳过）。`<pager>` 属性：printCopyNum(1)、printPagerWidth/Height(1.0)、printLeft/Right/Top/BottomMargin(0)、printPagerColNum/RowNum(1)、printPagerColMargin/RowMargin(0)、printOrientation(空→"p")。`<parameter>`：id/text/icon/value/parentId/preValue("")/fx(逗号)/layer(逗号)/timeFormat；parentId=`vn_` 且 autoAdd=Y 时读 addNumber/resetDate/resetVaue(拼写)/autoReset；id 为前缀之一只设 icon。组件节点：classify=节点名；`isFix` 缺省 1、`tableTextFirstShow` 缺省 0、`zindex`；几何 px→mm：`round(px*2540/7200/scale)`（scale=paperScale==0?1:paperScale），codeWidth/codeHeight 同法；background 非空串；title/border 子元素(缺省 border=true，`false` 关；borderColor/borderWidth/borderLineSolid="true")；非 panel：inTable="true"、codeText 子元素文本及其属性(preValue,fontFamily,fontSize,fontAlign,fontVAlign,fontColor,fontUnderline,fontBold,fontItalic,codeFormat,codeHeight,codeWidth,rotate,qrErrorLevel,codeTextSize,needPrint,qrCodeTextFont；值空或 "null" 忽略)。不读 datasourceList/queryParamList。
- JSON：字段名=JavaBean 名，未知字段忽略；空/失败→null。
- YAML：顶层非 Map→null，转 PrintPanel；失败→null。
- 嗅探：UTF-8 trim；空→yaml；首字符 `<`→xml；`{`/`[`→json；其余 yaml。指令路径**不嗅探**，仅显式 templateFormat；OPTI_LABEL 推断见 §1。

## 4. 指令生成器（ZPL/TSPL/EPL/ESC-POS）

**共性编排**：dpi=`ctx.dpi>0?ctx.dpi:203`；scale=`paperScale==0?1:paperScale`；datas 空→1 个占位段；每条数据建 1..N 段，每段 `emitHeader+内容+emitFooter`；页码 currentPage=i+1、totalPage=段数。分组：首个 `table` 为 tableModel；`inTable`→tableDetail；非 inTable/非 table 且 `top∈[tableTop,tableTop+headerH)` 且 `left∈[tableLeft,tableRight]`→tableHeader；其余→other。`needPrint` 空白视为 Y，非 Y 整组件/整表跳过。坐标：`x=toDots(printLeftMargin + left/s, dpi)`、`y=toDots(printTopMargin + top/s)`、`w/h=toDots(width/s)`；mm→dot=`round(mm*dpi/25.4)`。非表格文本：动态类型(barcode/qrcode/varText/dynImage) 先 `$P{}` 替换；`text` 截去前 5 字符并清理实体（`&nbsp; `→空格、`&nbsp;`→空格、`  `→空格、`<div>`→`"--\n--"`、`</div>`→""、`&lt;`→`<`、`<br/>`→""）。表格几何：headerH=`parseFloat(preValue)/s`(非法0)、detailH=`height/s-headerH`、tableTopMm=printTop+top/s、panelBottom=printTop+paperHeight、availableBottom=panelBottom-tableNotPrintHeight/s；行循环：首行强制入段，后续行 `nextRowBottom<=availableBottom` 才入段；表头绘制 `segPage==1 ? firstPageHidden!=1 : (tableHeadFix==1 || firstPageHidden==1)`；非表格组件仅 segPage==1 绘制；tableSort 1 基；`tableTextFirstShow==1` 的 text 仅 r==0。边框类型：tableHeadFix==1 → 首页段首行 FOUR_LINE 否则 THREE_LINE；firstPageHidden==1 → 段首 NO_BOTTOM、段末 THREE_LINE、中间 ONLY_LEFT_RIGHT；默认段首 FOUR_LINE 其余 THREE_LINE。表内组件 y 偏移：表头 `top/s - tableTopRel`；详情 `top/s - tableTopRel - headerH`。

**ZPL**：头 `^XA\n`、尾 `^XZ\n`。text：`^FOx,y[^FBw,h,fontH,align,0]^A0N,fontH,fontH^FD<text>^FS\n`；fontH=`round(fontSize(默认10)/s*dpi/72)`，align left→L/center→C/right→R；换行 `\n`→`\&`。barcode：`^BY2,2,barH^FOx,y<cmd>,barH^FDdata^FS\n`，barH=codeHeight>0?toDots(codeHeight/s):h；cmd：EAN_13 `^BEN`、CODE_93 `^BKN`、EAN_8 `^B8N`、CODE_39 `^B3N`、ITF `^B2N`、UPC_A `^BUN`、PDF_417 `^B7N`、默认 `^BCN`。qrcode：`^FOx,y^BQN,2,mag^FDQA,ec,data^FS\n`，mag=clamp(w/10,1,10)，ec L/M/Q/H 默认 Q。line：`p`→`^GB1,h,t,color`；`up`→`^GD w,h,t,color,L`；`down`→`^GD...,R`；否则水平 `^GBw,1,t,color`。box `^FOx,y^GBw,h,t,color^FS`；ellipse/circle `^GC min(w,h),t,color`；circleRectangle 退化为 box。image：base64→解码→最近邻缩放到 w×h→灰度<128 置 1（MSB 优先）十六进制→`^GFA,total,total,bpr,hex`。表格边框：FOUR `^GB`；THREE 左/右 `^GB1,h` + 底 `^GBw,1`；NO_BOTTOM 顶+左+右；ONLY_LEFT_RIGHT 左+右。线宽=`borderWidth>0?max(1,round(bw*dpi/72)):1`；颜色灰度<128→B 否则 W。needPrint 对 image 再判一次。

**TSPL**：头 `SIZE wmm,hmm\nDIRECTION 1\nCLS\n`（整数 mm 去 .0）、尾 `PRINT copies\n`。text：每行 `TEXT x,y+i*fontH,"SIMPLIFIED CHINESE",fontH,rotate,"text"\n`。barcode：`BARCODE x,y,"type",barH,0,rotate,2,2,"data"\n`；type：EAN_13→EAN13、CODE_39→39、EAN_8→EAN8、UPC_A→UPCA、ITF→ITF、默认 128。qrcode：`QRCODE x,y,ecc,cell,2,rotate,0,"data"\n`，cell=clamp(w/10,1,10)。line：`p`→`BAR x,y,t,h`；其余水平 `BAR x,y,w,t`。box `BOX x,y,w,h,t`；ellipse `ELLIPSE x,y,w,h,t`，circle `CIRCLE x,y,min(w,h),t`。image：`BITMAP x,y,w,h,0,hex`。表格边框：FOUR `BOX`；其余 `BAR` 组合。字符串转义 `\`→`\\`、`"`→`\"`。

**EPL**：头 `SIZE {round(w)} mm,{round(h)} mm\nCLS\n`、尾 `PRINT 1\n`。text：每行 `T x,y+i*fontH,font(1-5),fontH,rot,"text"\n`，font 按 fontH ≤12→1、≤16→2、≤20→3、≤28→4、否则5；rot 量化到 90 倍数。barcode：`B x,y,TYPE,barH,0,rot,2,4,"data"\n`；TYPE EAN_13→EAN13、CODE_39→CODE39、EAN_8→EAN8、UPC_A→UPCA、默认 CODE128。qrcode：`Q x,y,module,M,2,rot,"data"\n`，module=clamp(w/10,1,10)。line：`p`→`LO x,y,t,h`；up/down→`LO x,y,w,h`；否则 `LO x,y,w,t`。box `X x,y,t,w,h`；ellipse/circle→`X` 方形 min(w,h)。image：`GW x,y,bpr,h\n` 后每行十六进制+`\n`。表格边框：FOUR `X`；其余 `LO` 组合。转义 `"`→`""`。

**ESC/POS**（可读标记文本，非原始字节）：头 `ESC @\n`、尾 `ESC d 1\n`。text：`ESC a {0/1/2}\n` + `GS ! {n}\n` + 每行文本+`\n`；n：k=clamp(round(fontSize(默认8)/8),1,8)，k≤1→0 否则 `k|(k<<3)`。barcode：`GS k m n data\n`；m：EAN_13→2、EAN_8→3、CODE_39→4、UPC_A→0、ITF→5、默认 73(CODE_128)；n=codeText.length()。qrcode：`GS ( k 49 49 2\n` / `49 50 size\n` / `49 51 ec\n`(L0/M1/Q2/H3 默认2) / `49 80 0 len data\n` / `49 81 0\n`；size=clamp(round(w/40),1,16)。line：`p`→`|\n`；up→`/\n`；down→`\\\n`；否则 `-`×max(1,w/8)。box：字符框 `+--+`/`|  |`，cols=max(2,w/8)，rows=min(5,max(2,h/16))；ellipse 用 `*` 框 min(w,h)。image：`GS v 0 0 xL xH yL yH hex\n`（w,h 低/高字节）。表格边框：字符 `+ - |`，cols=max(2,w/8)，FOUR=顶/中/底，THREE=中+底，NO_BOTTOM=顶+中，ONLY_LEFT_RIGHT=中。

## 5. OPTI_LABEL：CreatePdfUtil（PDF 路径）

常量 `POINTS_PER_MM=2.8346457`。buildPDFDoc：空 datas 加 null 占位；`isNeedTotalPage` 当 modelParameterList 存在 id=`totalPage` 或 `Page X of Y` 且 layer 非空 → 每数据 calculateTotalPage 预计算；currentPage=1。

**布局/分页**：K=POINTS_PER_MM；pageW=`printPaperWidth*K`、pageH=`printPaperHeight*K`、panelHeight=`paperH*K`、tableNotPrintHeight=`tableNotPrintHeight/s`(null→0)。每条数据：col=i/rowNum；若 `i==0 || col==colNum` 新建页（col=0,i=0）；row=i%rowNum；**printLeft=`(leftMargin + row*(paperW + printPaperRowMargin))*K`；printTop=`(topMargin + col*(paperH + printPaperColMargin))*K`**（row 控 X 用 RowMargin、col 控 Y 用 ColMargin）；i++。组件 `x=left/s+printLeft, y=top/s+printTop, w=width/s, h=height/s`（**组件 left/top/width/height 仅 /s 后直接与 pt 偏移相加，未乘 K；paper/边距偏移乘 K——需 bug 兼容**）。panelMinY=`(topMargin + ((i-1)/rowNum)*(paperH+colMargin))*K + panelHeight`。坐标转换：`getLineY(y,pageH)=pageH-y`；`getImageY(h,y,pageH)=pageH-y-h`。旋转：所有页 setRotation(parseInt(printOrientation))，整数原样透传（不限 90 倍数），失败 0。

**分组**：sys=classify `box` 且 isFix==1；varText 内容 `$P{key}` 且 key 在系统参数 → sys；inTable→table；定位首个 table：maxTableH=top+height、maxTableW=left+width；其余：maxTableH==0→header；`maxTableW>=left && left>=table.left && maxTableH>=top` → tableHeader(若 top>=table.top 且非 table)+header；否则 footer；footer 按 top 排序；table 追加进 header。表头/表体坐标：header 组件 `y=pageH-y1 + top/s - initTableY`；表体 `y=pageH-y1 - headerH + top/s - initTableY`。

**组件绘制**（坐标均为模板 y，绘制时转 pageH-y）：
- 背景：默认白；background 非空且≠`#FFFFFF`：arrow/breakeLine/circle/circleRectangle/ellipse 仅设填充色，其余填充矩形后恢复白。边框：先重置虚线 `[10000],0`；仅 border==true 时 `border=max(borderWidth/s, 0.2)`，仅对 line/arrow/breakeLine/circle/circleRectangle/ellipse/table/box 设线宽；非实线→虚线 `[border*2]`, phase 2；描边色=borderColor(null→黑)。
- line：codeFormat `l`→(x,y+h/2)→(x+w,y+h/2)；`p`→(x+w/2,y)→(x+w/2,y+h)；`up`→(x,y+h)→(x+w,y)；`down`→(x,y)→(x+w,y+h)。
- box：rectangle(x, pageH-y, w, h, border)。
- circleRectangle：roundedRect(x, pageH-(y+h), w, h)，圆角半径=`min(w,h)/10`。
- circle：圆心 (x+w/2, pageH-(y+h/2))，半径 w/2-border/2；ellipse：rx=w/2-border/2、ry=h/2-border/2。
- breakeLine：y=y+h/2，rx=5.0，breakeLine(x, pageH-y, w, h, 5)。
- arrow：codeFormat.split("-") 需 2 段（dir,type）：dir `l|p|up|down` 决定起止点（l:(x,y+h/2)→(x+w,y+h/2)；p:(x+w/2,y)→(x+w/2,y+h)；up:(x,y+h)→(x+w,y)；down:(x,y)→(x+w,y+h)）；type `left|right|double`；箭头三角边长 3*border，高 1.5*sqrt(3)*border。
- text/varText：fontsUseTtf=true → PdfTextRenderer.writeTextToPdf(doc, cs, model, text, fontSize=model.fontSize/s, x,y,w,h,rotate,pageH,pageW,docFontCache)；false → 文字转位图 drawImage。text 先截前 5 字符+实体清理（`&nbsp; `、`&nbsp;`、`<div>`、`</div>`、`&lt;`、`<br/>`）。
- image：文件名=curCodeText，先找图片目录，不存在则 base64 解码落盘；needPrint 空白→Y；drawImage(x, pageH-y-h, w, h)。
- qrcode/staticQrcode：BarcodeFormat 由 codeFormat（EAN_8/UPC_E/EAN_13/UPC_A/QR_CODE/CODE_128/CODE_93/ITF/PDF_417/CODE_39/CODABAR/DATA_MATRIX/AZTEC，默认 CODE_128）；hints：QR 按 qrErrorLevel(H/L/M/默认Q)、CHARACTER_SET=charSet.toLowerCase()、MARGIN=1；w2=codeWidth/s、h2=codeHeight/s；矩阵渲染（裁剪白边+整数像素放大，ARGB）；drawImage(x, pageH-y-h2, w2, h2)。
- barcode/staticBarcode：BarcodeToImageWriter.writeToPdfContentStream（见 §6）。
- dynImage：base64 解码→校验→needPrint 空白→Y→嵌入→drawImage。
- 动态类型(仅 barcode/qrcode/varText/dynImage) 在 prepareComponent 做 `$P{}`/`$T{}` 替换后调 JsExpressionEvaluator.transformStr。

**表格 drawTable**：背景+边框；initTableY=top/s；headerH=preValue/s；tableStaticHeaderH 首次=initTableY；detailH=modelH-headerH；y1=pageH-(top/s+printTop)；首页且 firstPageHidden==1 → y1+=headerH；tableW 越界→pageWidth-border；表头矩形：firstPageHidden==1 仅 currentPage>1 画，否则总画。每行：`y1 -= (currentPage==1&&tableIndex==0)?headerH:detailH`；若 `y1-detailH-tableNotPrintHeight < pageH-panelMinY` → 分页：tableIndex=0、lastTablePage++、currentPage++、col=i/rowNum、必要时 newPage、calculatePagination、i++、x1 重置、y1=pageH-printTop、重画 sys 组件/背景/边框；drawTableHeaderIfNeeded：headerFix==1 → `y1-=tableStaticHeaderH` 画表头矩形+表头组件+`y1-=headerH`；firstPageHidden==1 且 currentPage>1 → 画表头+`y1-=headerH`。行边框：headerFix==1 → 首页首行 FOUR，其余 THREE；firstPageHidden==1 → tableIndex==0 NO_BOTTOM；tableSort>=总行数 或 `yT-detailH-notPrint <= pageH-panelMinY` → THREE；否则 ONLY_LEFT_RIGHT；默认 tableIndex==0 FOUR 否则 THREE。表内组件 tableTextFirstShow==1 的 text 在 tableIndex>0 跳过。
**footer 分页**：currentPage==1：若 modelY > initTableY+headerH+detailH 则 `modelY += detailH*(tableIndex-1)`；若 `modelY+modelH>panelHeight && isFix!=1` → 分页（currentPage++、initTableY=modelY-detailH*(tableIndex-1)、按需 newPage、y=printTop）。currentPage==lastTablePage：tableY=initTableY+headerH+detailH；modelY>tableY → `modelY=modelY-tableY+detailH*tableIndex`；`modelY+modelH>pageH && isFix!=1` → 分页。其他页：`modelY-=initTableY`。dispatchComponent：tableFlag=(tableLeftX!=-1 && (modelX<tableLeftX||modelX>tableRightX))；tableFlag 且 isFix==1 → APPEND 画到第 0 页；否则当前流。首页表头隐藏时跳过与表头组件同 zIndex 且 isFix!=1 的非固定组件。

**Page X of Y / 系统变量**：dataMap 注入 `currentPage,totalPage,Page X of Y="Page {n} of {m}",Date,Time,Datetime,Year,Month,Day,MADE IN CHINA` + 系统参数覆盖；sys 组件同样做 `$P{}` 替换。calculateTotalPage 预计算同分页逻辑（不绘制）。

**字体**：扫描 fontsDir 下 `*.ttf`，名=font.getFontName(SIMPLIFIED_CHINESE)，filename(去 .ttf)→name；name→path；`default` 键=fontsDir/fontsDefault。解析优先级 name > default > 任意；均无→内置 COURIER。embedSubset=false：线程缓存；true：子集化不缓存。粗体=FILL_STROKE，斜体=矩阵 shearX=0.25；矩阵旋转 getRotateInstance(theta=2π-rotate, tx, ty)，粗+斜 `new Matrix(1,0,0.25,1,tx,ty).rotate(theta)`。writeTextToPdf：文本预处理 `\u00A0`→空格、`--\n--`→`\n`、`\u000D`→""、`\u000A`→`--\n--`，再按 `--\n--` 分段；rotate 90/270 交换 w/h；textSpace=fontSize/2；letterSpacing>0 时 `charSpace=letterSpacing*10/20/min(pageW/w,pageH/h)`；总高=`fontSize*n+textSpace*(n-1)`；vAlign top/center/bottom（free≤0→0）；行 yStart=`i*(fontSize+textSpace)+vOffset`，≥h 截断；断行：`substring(start,i+2)` 宽 `getStringWidth*fontSize/1000>w` 则断在 i+1，空段占一行；xAlign left/center/right；下划线 y=textY+lineWidth/2+spaceHeight(fontSize*6/5)，lineWidth=fontSize/10。主字体 getStringWidth 抛异常且 fontsOptional 非空→逐字符回退：ttfList=[主字体 ttf]+fontsOptional 逗号(含全角)，逐字符递归匹配，按连续同字体分组绘制。**文字转曲线未接入**（TextToOutlinesRenderer 无调用，仅单测）。

**Graphics 路径**（contentToPdf=false）：buildPlan 同分页规则；默认字体 SansSerif 10pt×dpiScale；尺寸 mm→pt 乘 K；PdfPreviewRenderer.renderFirstPage(panel, datas, 96) 供预览。

**预览实测偏差（Task 13）**：Rust `render_preview` 不生成 PDF、不经过 PDFBox，而是按 `contentToPdf` 构建 LegacyPdf/Graphics plan 并复用 tiny-skia 光栅后端首页；Graphics 页面固定 A4 595×842pt，LegacyPdf 页面取归一化打印属性纸尺寸；Rust 对 `dpi<=0` 或非有限值回退 96（源仅判断 `dpi>0`，+Infinity 会透传），空计划返回白底单页，多页计划只返回首页。页面像素按 `round(pt×dpi/72)`，源 PDFBox `renderImage` 按 `floor`（60×40mm@96dpi：源 226×151，Rust 227×151）；源预览 `pushSysParams` 固定 `currentPage=1`、`totalPage=1` 与 `Date`/`Time`/`Datetime`，Rust `$P{totalPage}` 取实际 plan 页数（多页表格首页预览源 1 vs Rust N），日期/时间取调用时墙钟；`textToOutlines` 字段无调用。差异登记 parity P-121/P-122/P-123。预览与打印共用同一 plan 与字体注册表，「所见即所得」的几何口径不变。

## 6. 条码

**格式集合**：ZXing：QR_CODE, CODE_128, CODE_93, ITF, PDF_417, CODE_39, CODABAR, DATA_MATRIX, AZTEC；JBarcode：POSTNET, UPC_A, UPC_E, EAN_13, EAN_8, CODE_11, MSI/Plessey, Standard 2 of 5, CODE_39 Extended, CODE_93 Extended；Barcode4J：Royal Mail Customer Barcode, USPS Intelligent Mail；Barbecue：CODE_128A, CODE_128B, CODE_128C, UCC_128, GS1_128, BOOKLAND。矩阵码=QR_CODE, DATA_MATRIX, AZTEC, PDF_417。未注册格式回退 CODE_128。旋转仅 0/90/180/270（其它→0）。

**校验位**：仅 EAN_8(数据7)、EAN_13(12)、UPC_E(7)、UPC_A(11)：长度==N-1 追加校验位；长度==N 重算并替换末位；其他原样。

**文字分组**（比例相对条码宽）：EAN_8：总 68、半 28、左 13、右 45、基准 10 → 两段 4+4，区域 `(13-10)/68` 起宽 `28/68` 居中；EAN_13：总 96、左 8、右 50、半 43、间隔 5 → 首位 `(0,0,LEFT)`，1..6 位起点 `8/96+i*spacing` 宽 0 LEFT，7..12 位 `50/96+i*spacing`，`spacing=(43/96-8/96)/5`；UPC_A：总 96、左 20、右 59、半 35 → 首位 LEFT、`(20-10)/96` 宽 `35/96` 居中 5 位、`(59-10)/96` 居中 5 位、末位 `(0,1,RIGHT)`；UPC_E：总 52、左 13、中 42 → 首位 LEFT、`(13-10)/52` 宽 `42/52` 居中 6 位、末位 `(0,1,RIGHT)`；不足长度回退整段。非 EAN/UPC：paddingType 1=居中(默认)、2=左、3=右，整段 `(0,1,align)`。

**PDF 路径**：w=`codeWidth/s`、h=`codeHeight/s`；textSize=`codeTextSize/s`；image=renderer.render(text, textSize, format, w, h, rotate)；rotate 90/270 时绘制尺寸 `(h+textSize, w)` 否则 `(w, h+textSize)`，Y=`pageH-(modelY + (rotate90/270? modelW : h+textSize))`；textSize>0 时按 BarcodeTextLayout.layout 逐段用 PDF 字体绘制（fill+stroke，线宽 0.15，矩阵旋转 -rotate）：字体=qrCodeTextFont 非空非 "null"/"undefined" 且 `fontsDir/<font>.ttf` 存在 → 文档缓存 PDType0Font，否则内置 TIMES_ROMAN；基线位置：rotate0 `(x+translate, pageH-(y+h+textSize*0.9)-1)`；90 `(x+textSize*0.1, pageH-(y+translate))`；180 `(x+w-translate, pageH-(y+textSize*0.1))`；270 `(x+h+textSize*0.9, pageH-(y-translate-w))`。

**各库细节**：ZXing：hints `CHARACTER_SET=UTF-8, MARGIN=1`；`encode(text, fmt, round(w), round(h))`；裁剪有效包围盒→scale→newHeight=h*scale、codeTextSize=textSize*scale→RGB(width, newHeight+codeTextSize)→旋转→300 DPI TIFF。JBarcode：X 维度先 1.0 生成取宽，realXdimension=width/origW，去白边 whiteSize：EAN_13/UPC_E/UPC_A=5 否则 10；PDF 路径保持原宽仅缩高；底部文本仅白块清除不绘制。Barbecue：UCC_128 以 `(` 开头时拆 gsId 与文本，否则 EAN128；去白边 20×realXdim×1/2；setBarHeight(h)；setDrawingText(false)；高<24 缩小 textSize。Barcode4J：moduleWidth=1/150 英寸，setFontSize(0)，doQuietZone(false)，300 DPI 画布；若 width>origW 按比例放大 moduleWidth 重生；PDF 保持原宽仅缩高度。

**rxing 替代需复刻**：①校验位补全规则；②EAN/UPC 文字分段比例与对齐（上表常量）；③去白边策略；④旋转语义（先按未旋转宽高渲染再旋转位图，90/270 交换宽高并加文字带）；⑤PDF 中文字独立绘制、字体回退内置 serif、字号 codeTextSize/s、paddingType 1/2/3；⑥输出位图嵌入 PDF；⑦矩阵码（QR ECC、DATA_MATRIX/AZTEC/PDF417）裁剪白边+整数像素放大；⑧JBarcode 专有格式（CODE_11、MSI/Plessey、Standard 2 of 5、CODE_39/93 Extended、POSTNET）、Barcode4J 四态码（Royal Mail CBC、USPS IM）、Barbecue 的 UCC_128/GS1_128/BOOKLAND 需 rxing 支持或自实现（rxing 覆盖 Code128/39/93/Codabar/ITF/EAN8/13/UPCA/E/QR/DataMatrix/Aztec/PDF417 等）；⑨EAN/UPC 编码时关闭库内置文本，PDF 文本仅由内容流绘制。

## 7. 渲染策略矩阵

自绘式(VECTOR/BITMAP/VECTOR_DRAW) 所有来源视为支持；文档投递集合：PDF→{RAW,PDF,POSTSCRIPT,PCL}；TEMPLATE true→同 PDF，false→{RAW,IMAGE}；HTML true→同 PDF，false→{RAW,TEXT_HTML}；TEXT→{RAW,TEXT_PLAIN}；IMAGE→{RAW,IMAGE}；SVG→{RAW}。

| source | contentToPdf | 自绘式已注册 | 文档投递已注册 |
|---|---|---|---|
| PDF | false | PdfRenderStrategy ×3 | RAW/PDF/POSTSCRIPT/PCL |
| PDF | true | 未注册 | RAW/PDF/POSTSCRIPT/PCL |
| TEMPLATE | true | PdfRenderStrategy ×3 | RAW/PDF/POSTSCRIPT/PCL |
| TEMPLATE | false | PrintPanelGraphicsStrategy ×3 | RAW/IMAGE |
| HTML | true | PdfRenderStrategy ×3（先 HtmlToPdfRenderer） | RAW/PDF/POSTSCRIPT/PCL |
| HTML | false | HtmlGraphicsStrategy ×3 | RAW/TEXT_HTML |
| TEXT | false | TextRenderStrategy ×3 | RAW/TEXT_PLAIN |
| TEXT | true | 未注册 | RAW/TEXT_PLAIN |
| IMAGE | false | ImageRenderStrategy ×3 | RAW/IMAGE |
| IMAGE | true | 未注册 | RAW/IMAGE |
| SVG | false | SvgRenderStrategy ×3 | RAW |
| SVG | true | 未注册 | RAW |

不支持→PrintException(2462)；支持未注册→PrintSystemException。RenderMode.fromName：vector→VECTOR，raster/bitmap→BITMAP，vector_draw→VECTOR_DRAW，raw，pdf，ps/postscript→POSTSCRIPT，pcl，text/text_plain→TEXT_PLAIN，html/text_html→TEXT_HTML，image；未知/空→VECTOR。

**DocDelivery DocFlavor 映射**：RAW→AUTOSENSE；PDF→PDF；POSTSCRIPT→POSTSCRIPT；PCL→PCL；TEXT_PLAIN→UTF-8；TEXT_HTML→UTF-8；IMAGE→按魔数 PNG/JPEG/GIF/TIFF(转 PNG) 否则 AUTOSENSE。Rust 版映射：RAW/TEXT_*→winspool RAW（或 TEXT）；PDF/PS/PCL→winspool RAW；IMAGE→按图像类型 RAW（或驱动支持的 datatype）；不可用组合报错。

**自绘式**：PdfRenderStrategy：VECTOR→setPageable；BITMAP→按 dpi 渲染图像；VECTOR_DRAW→PDFPrintable；均 Copies(max(1,copies))。Graphics 策略：A4 595×842pt，dpiScale=dpi>0?dpi/72:1；Text（UTF-8，\r\n→\n，SansSerif 12×dpiScale 左上逐行，仅首页）；Image（居中，仅首页）；Svg；Html（要求 well-formed XHTML，仅首页）；PrintPanelGraphics（PrintPanelGraphicsRenderer）。确定性提示：关闭抗锯齿/文本抗锯齿。

**重试**：仅 PDF 字节自绘路径经 executeWithRetry(action,3,200,60000)（单次超时 60s，退避 200/400ms）；RetryUtil 的可重试判定为非 Error、非 PrintException、非 IAE/NPE/ISE/InterruptedException，但 `PrintQueue.renderPdfBytes` 的 Supplier 把策略异常包装为普通 RuntimeException，故本路径实际全部异常（含业务）按可重试处理并最多尝试 3 次；超时→PrintSystemException("打印超时") 并同样重试。文档投递、HTML 不转 PDF、TEXT/IMAGE/SVG 策略、TEMPLATE printByTemplate 均不重试；HTML 转 PDF 在 `HtmlToPdfRenderer` 生成 PDF 字节后同样进入 PDF 自绘重试路径（P-138）。模板生成失败按批计失败条数。

## 8. HTML→PDF 与 JS 表达式

HtmlToPdfRenderer：blank→PrintSystemException("HTML 内容为空")；注册 fontsDir 下 TTF（useFont(file, fontName)）；useFastMode；baseUri=fontsDir URI；withHtmlContent；toStream；失败→PrintSystemException("HTML 渲染 PDF 失败")。限制：不走 CreatePdfUtil 组件体系（无条码/表格/分页标签），依赖 XHTML 良构，中文字体仅本地 fontsDir 注册，字体目录为空则可能乱码。Rust 版：WebView2 PrintToPdf，字体可注入 @font-face 或系统字体。

**P5 实现/实测（WebView2，2026-12-27）**：`ol-app::webview2::WebView2HtmlRenderer` 实现 `ol_print::engine::backend::HtmlRenderer`，由 `PrintRuntime`/队列在 HTML 来源路径调用。`render_pdf`：HTML 字节按 UTF-8 损失性解码，Java `StringUtils.isBlank` 语义判空（NBSP/U+2007/U+202F/U+0085 不算空白），空白返回 `PrintError::System("HTML 内容为空")`；否则专用 STA 线程 + 隐藏顶层窗口 + `NavigateToString`（脚本执行关闭，对齐源渲染器不执行脚本）后调用 `PrintToPdf`：A4 8.27×11.69 in、`ShouldPrintBackgrounds=true`、`ShouldPrintHeaderAndFooter=false`、`ScaleFactor=1.0`、保留 WebView2 默认 0.4 in 边距，输出 `%TEMP%/ol-webview2-<pid>-<seq>/output.pdf`，无论成败显式 `Close` 控制器并重试清理临时目录（约 2 秒）；整体 30 秒超时，失败/超时统一 `HTML 渲染 PDF 失败`（诊断仅日志），WebView2 Runtime 缺失时快速失败。`rasterize_html`：空白同前；尺寸 0/超过 1 亿像素返回 `位图页面尺寸非法: W×H`；控制器 Bounds=目标像素、`RasterizationScale=1`、`CapturePreview(PNG)` 仅捕获当前视口，解码后按目标尺寸重采样并以 SrcOver 合成白底，失败固定 `HTML 渲染失败`。已知限制：`NavigateToString` 约 2MB HTML 上限（入口 50MB 的 HTML 可能因此失败）、相对资源基址为 about:blank、跨 WebView2 版本的字体/分页/截图差异；本机 Runtime 159.0.4402.78，gated 冒烟验证 A4 MediaBox 595.44×841.68 pt（±2pt）与 200×150 截图非全白。差异登记 parity P-223～P-225；真实运行结果见 `docs/build-notes.md` §3.15。

**JsExpressionEvaluator.transformStr**：收集全部 `[` 与 `]` 按顺序配对（left+1>right 跳过），处理 `[...]`：含 `substr` → 去掉 "substr" 与首尾括号，按 `,` split 需 3 段：`str=split[0]`，`left=parseInt(split[1])-1`，`right=parseInt(split[2])`；left<0→0；right>len→len；left>right→left=right；结果 `substring(left,right)`（**1 基、右端含**）。否则 exp4j：正则 `[a-zA-Z]\w*` 提取变量（排除内置函数 sin,cos,tan,asin,acos,atan,atan2,sinh,cosh,tanh,log,log10,log2,ln,sqrt,cbrt,abs,ceil,floor,round,exp,pow,signum,max,min）→ 含变量时降级返回原 `[expr]`（保留方括号）；纯常量式可求值：整数→`(long)r` 字符串，否则 double；解析失败返回 `[expr]`；最后按出现顺序 replace 原文。仅在 CreatePdfUtil 对动态类型文本调用。

## 9. BarTender / CodeSoft

**BarTender**：ProgID `BarTender.Application`；COM 单线程执行器，整体 future.get(30s)。序列：`btApp=ActiveXComponent("BarTender.Application")`；`btFormats=btApp.Formats`；`btFormat=btFormats.Open(filePath,false,"")`；`printSetup=btFormat.PrintSetup`；`printSetup.Printer=printer`。无数据：`PrintOut(false,false)`。有数据且 `multicolumnPrint=false`：逐行逐键 `SetNamedSubStringValue(key, value)`（Double→String.valueOf；BigDecimal→stripTrailingZeros().toPlainString；单键失败 warn 跳过），每行 `PrintOut(false,false)`。多列：`datasFileName` 以 `xls` 结尾→xls，否则 xlsx；文件 `datasPath/datasFileName` 存在则读第一个 sheet 并清空所有行，否则新建 `Sheet1`；表头=printDatas.get(0).keySet() 顺序写第 0 行；数据行按表头取值（Date→`yyyy-MM-dd HH:mm:ss`，其余 toString）；写失败→PrintException(5000,"写入 bartender 多列打印数据源文件失败")；最后 `PrintOut(false,false)`。PrintOut 均重试 3 次(200ms)。finally `btFormat.Close(0)`；destroy：`btApp.Quit(false)`。错误：UnsatisfiedLinkError/NoClassDefFoundError→PrintSystemException("连接 Bartender 失败，请检查 Jacob 与 Bartender 安装")；ComFailException→"BarTender 打印失败，请检查打印机连接"；其它→"BarTender 打印失败"；超时→"BarTender 打印超时"；datasPath/datasFileName 空→PrintException(5000)。模板：tempPath 存在复用，否则 labelTempData 写 `bartender-template-*.btw`。

**CodeSoft**：ProgID `Lppx2.Application`；序列：`Documents=automation.Documents`；`appDocs.Open(absPath)`（retryOnNull 3×200ms，null→PrintSystemException("Open file fail: ...")）；`ActiveDocument`（失败→"获取打印模板控件属性失败，请用codesoft软件调试后，重新上传模板重试"）；`ActiveDocument.Printer`→`SwitchTo(printerName)`。无数据：`PrintDocument(1)`（retryOnNull，null→"Print fail!"）。有数据：`ActiveDocument.Variables`→`FreeVariables`/`FormVariables`；每行每键：`FreeVariables.Item(key).value(value)` 与 `FormVariables.Item(key).value(value)`（Date→`yyyy-MM-dd HH:mm:ss`、Double→String、BigDecimal→strip；单键失败 warn）；每行 `PrintLabel(1,1,0,1,0,"")`（retryOnNull，null→"Print fail! 第i条数据"）；全部后 `FormFeed()`（retryOnNull）。finally 释放并 `appDocs.CloseAll(1)`。错误：超时→PrintSystemException("CodeSoft 打印超时")；中断→"CodeSoft 打印等待被中断"；模板不可读→"Read file fail: ..."；OLE 异常→PrintException(5000, `打印工具类型[CodeSoft]执行失败: CodeSoft, 错误: {msg}`)；其它→PrintSystemException("CodeSoft 打印执行失败")。模板：tempPath 存在复用，否则 labelTempData 写 `codesoft-template-*.lbl`（结束时删除）。

**P5 实现/实测（BarTender/CodeSoft，2026-12-27）**：纯逻辑端口在 `ol-print::engine::com`（`ComBackend`/`ComValue`/`ComCall`/`ComError`/`ComDeadline`），Windows `IDispatch` STA 后端在 `ol-app::com`（专用线程、消息泵、DISPID 缓存、30/60 秒整体期限按剩余时间分摊、超时后丢弃并重建 STA）。Provider 在 `ol-print::engine::provider::{bartender,codesoft}`：BarTender 持久单例（`Formats`/`Open(path,false,"")`/`PrintSetup.Printer`/`PrintOut`/`Close(0)`，停机 `Quit(false)`），CodeSoft 按上述序列并在 finally 逆序释放 `Open` 文档、`Variables`、`FreeVariables`、`FormVariables` 后 `CloseAll(1)`（源依赖 GC；显式释放为资源差异，行为不可观察）。多列数据源（`multicolumnPrint=true`，`PrintSettings.multicolumn_print/datas_path/datas_file_name`）：文件名 `ends_with("xls")` 选 `.xls`（CFB v3 + 最小 BIFF8：BOF/CodePage/DateMode/FONT×4/XF×2/BoundSheet/Dimensions/LABEL/NUMBER/BOOLERR/BLANK/EOF，不含 SST/样式/公式/多表），否则 `.xlsx`（rust_xlsxwriter）；路径按源 `datasPath + File.separator + fileName` 字符串拼接（绝对 fileName 不逃逸目录）；`datasPath` 空→5000 `客户端配置文件数据源路径datasPath属性不存在,无法使用bartender多列打印,请检查配置文件信息`，`datasFileName` 空→5000 `客户端配置文件数据源文件名datasFileName属性不存在,无法使用bartender多列打印,请检查配置文件信息`，写入失败→5000 `写入 bartender 多列打印数据源文件失败`；既有文件读首表名后重建、清空旧行但丢失其它工作表/样式/公式/列宽（P-217），损坏/不可读回退 `Sheet1`；表头取首行键序，数据按表头取值并一律写文本（整数/浮点 Java `toString`、布尔 `true`/`false`、null 空白、日期为数据层规范字符串 `yyyy-MM-dd HH:mm:ss`）；经 `PrintDispatcher` 打印时每行额外含 `requestTimeZone`（`UTC±HH:MM`），因此数据源末尾多出该列（P-220），CodeSoft 还会把它作为变量写入两组集合。错误矩阵与重试逐字对齐源（`BarTender 打印失败，请检查打印机连接`/`BarTender 打印失败`/`BarTender 打印超时`/`连接 Bartender 失败，请检查 Jacob 与 Bartender 安装`；CodeSoft 包装 `打印工具类型[CodeSoft]执行失败: CodeSoft, 错误: {msg}` 与 `CodeSoft 打印超时`），源 BarTender `catch (Exception)` 将 datasPath/datasFileName 缺失与多列写入失败再包为 `BarTender 打印失败` 的差异按 P-222 保留更具体的 5000 文案。临时文件：BarTender `.btw` 不删除，CodeSoft `.lbl` 由 Provider 创建时在成功/失败后删除，调用方模板不删除。`PrintServices` 已注册 `prtToolType` 2/3（P-153 关闭）。本机未安装 BarTender/CodeSoft，调用序列/错误/重试由假后端验收，真机步骤见 `docs/p5-manual-verification-checklist.md`；验收命令与计数见 `docs/build-notes.md` §3.15。

## 10. 打印 HTTP / WebSocket

REST：`GET /api/print/connect-test`→`{msg:"connect succeed",state:"y",currentTime}`；`POST /api/print/execute`→data 结果字符串；同步成功 markPrinted(ocrNo)；PrintException 透传 errorCode；`GET /api/print/printers`→List<String>；`GET /api/print/tasks/{taskId}/status`→PrintTaskResult（不存在→FAIL/"任务不存在"）。

WebSocket `/ws/print`：入站 `{"action":"..."}`（非 JSON/无 action 忽略）。action：`connect-test`；`execute`（`data`=PrintRequest，缺失/解析失败→fail INVALID_BODY "打印参数不能为空"/"打印参数解析失败"；成功→ApiResult.ok(result)，同步成功 markPrinted；PrintException→fail(errorCode,msg)；其它→fail(5000,"打印服务异常")）；`printers`（异常→fail INTERNAL_ERROR "服务器内部错误"）；`task-status`（`taskId`，不存在→FAIL"任务不存在"）。广播：订阅 PrintTaskStatusEvent（每次 update 触发）→ 对所有在线会话广播 `ApiResult.ok(PrintTaskResult)`；序列化失败硬编码 `{"success":false,"code":5000,"message":"打印响应序列化失败","data":null}`。

## 11. 设计器（TplDesignerPane + designer）

**五区布局**：Top 工具栏；Left TabPane(「控件」/「图层」) 固定 218px；Center 画布 + 底部状态栏；Right TabPane(「属性」/「数据」) 固定 240px；默认 1100×640，默认纸 60×50mm，无纸自动加 paper。状态单一事实源 DesignerContext（panel/models/paper/selection/clipboard/zoom，撤销栈）。

**画布交互**：`MM_TO_PX=96/25.4`；zoom∈[0.2,5.0]（Ctrl+滚轮 ×1.1/0.9，状态栏按钮）；网格步长 `gridSize>0?gridSize:5mm`，标尺 1mm 小/5mm 中/10mm 大；纸张可拖动（resize handle，最小 10mm），组件 8 向缩放最小尺寸 2mm（源 SelectionOverlay）；单击选中、toggleSelection 多选、空白拖拽橡皮筋框选（阈值 3px，相交即选）；拖拽单/组按视觉包围盒(旋转 90/270 交换宽高)钳制纸张，吸附阈值 10px（换算 mm），吸附目标=纸张四边+其它组件四边（每轴 4 组候选），显示参考线+光标标记（1s 后清除）；旋转组件用枢轴偏移反解整数坐标；拖拽/缩放/纸张拖动在画布交互状态机内实时预览、鼠标释放时一次提交（一次手势一个撤销项；纸张拖动/缩放按源不入撤销栈）。状态栏：缩放百分比/光标坐标/选中信息+缩放控件。

**工具栏**：撤销/重做、复制/粘贴/删除；对齐 左/中/右/顶/垂中/底/等宽/等高（以末位选中为焦点，纸张不参与，<2 不操作）；文本组：加粗/斜体/下划线、字体下拉(`SimSun,SimHei,KaiTi,Microsoft YaHei,Arial,Consolas`)、字号(6-48,步长2)、颜色、水平左/中/右、垂直顶/中/底（仅对 text/varText 焦点）；层级：置顶/上移/下移/置底。**快捷键**：Ctrl+Z/Y、Ctrl+C/V、Ctrl+D(原位复制不改剪贴板)、Delete、Esc(取消选中)、方向键微移 1mm / Shift 5mm；焦点在 TextInputControl/ComboBoxBase 内跳过。

**命令**：复制（不含 paper，深拷贝 JSON+标题加 `_副本`）；粘贴（+2mm，组包围盒钳制回纸张，选中新组件）；删除；微移（单组件视觉盒钳制）；层级移动（focus 组件）；纸张(classify="paper")不参与。批量对齐/等宽/等高以末位选中为焦点、纸张不参与、可对齐组件 <2 不操作；等宽/等高直接取焦点尺寸（源实现无最小尺寸钳制）。**撤销**：runEdit/runDataEdit 快照=panel JSON+paper JSON+selection 索引；上限 50 步/32MB。

**图层**：固定纸张头行+组件行（models 倒序，顶层在上）；行=[图标][title(类型名)][眼睛(切换 needPrint 空=Y)][编辑(重命名)]；拖拽重排（2px 插入线，倒序位次换算正序索引，一次撤销）。

**控件库 19 项**：文本框 text、富文本 richtext、线条 line、波浪线 breakeLine、箭头 arrow、图形 box(形状在属性切)、复选框 checkbox、条形码 barcode、二维码 qrcode、图片 image、表格 table、矩表 tablix、列表 list、带状列表 bandedlist、容器 container、图表 chart、数据条 bullet、迷你图 sparkline、目录 tableofcontents。新增默认：left=5,top=5,width=30,height=10；line h=1、breakeLine h=2、arrow h=1；图形 20×20；barcode/qrcode text="123456"；table 50×30；text 内容 `wrapTextContent("文本")`（5 字符前缀+闭合标签）。

**属性面板**（分类 基础/外观/文本/条码/图片/线条/高级/面板/打印/批量；三态：纸张/单选/多选批量）：
- 纸张(面板)：宽、高、背景色(bgColor)、网格显示、网格大小、字符集、纸张缩放
- 打印(PrintAttribute)：打印份数、纸张宽度、纸张高度、左/右/上/下边距、列数、行数、列间距、行间距、打印方向(p/landscape)
- 通用组件基础：控件名、可打印(needPrint Y/N)、X、Y、宽、高、旋转(0/90/180/270)、固定控件(isFix Y/N)
- text/varText 另有内容(表达式，text 走前缀封装)；形状族另有形状类型(box/circleRectangle/circle/ellipse/triangle/diamond)
- 外观：背景色、边框、边框宽度、边框颜色、实线(borderLineSolid)
- 文本(text/varText)：字体、字号、加粗、斜体、下划线、颜色、水平对齐(left/center/right)、垂直对齐(top/center/bottom)、字间距(仅 JSON)
- 条码(barcode)：内容、码制(27 种)、码宽、码高、文字字号、文字字体、文字对齐(居中/左/右)
- 二维码(qrcode)：内容、码制(QR_CODE/DATA_MATRIX/PDF_417/AZTEC)、容错等级(L/M/Q/H)、码宽、码高
- 图片：内容、图片数据(base64/dataURI)
- 线条(line/breakeLine)：方向(l/p/up/down)、线条颜色、线条宽度、实线(breakeLine 仅颜色/宽度/实线)
- 箭头：方向(12 项：l/p/up/down × left/right/double)、颜色、宽度、实线
- 表格：表头高度(preValue)、表头重复(tableHeadFix)、首页隐藏表头(firstPageTableHeadHidden)、底部不打印高度(tableNotPrintHeight)
- 复选框：选中、对齐方式(9 宫格)；富文本：内容、标记类型(None/HTML)
- 报表类扩展(tablix/list/bandedlist/container/chart/bullet/sparkline/tableofcontents)：扩展属性 JSON(extProps)
- 多选批量：可打印、固定控件+对齐/等宽/等高动作

**数据页**：五分组树(数据源/数据集/查询参数/自定义变量/系统变量)；数据源支持 DB/Excel/JSON_URL；数据集含查询、字段、计算字段；查询参数增删/上下移；自定义变量增删；系统变量 `currentPage,totalPage,Page X of Y,Date,Time,Datetime,tableSort`；双击字段/变量向焦点内容型组件(text/varText/barcode/qrcode/image)追加 `$P{id}`（text 按前缀封装；条码/二维码/图片整树重建）。对话框：DataSourceDialog(连接测试超时10s)、DatasetDialog、FieldEditDialog、QueryParamDialog、VariableEditDialog。

**保存校验**：纸张宽高>0；仅允许 1 个 table（后续报"模板只允许一个动态表格"）；`inTable` 或 codeText 含 `$T{` 的组件必须存在 table 且矩形完全在 table 内（含边界），否则"组件「x」…但模板没有表格/必须完全位于表格内"。错误 record(model, message)。

**序列化 round-trip**：PrinterTpl `{name,engineType,paperWidth,paperHeight,templateContent}`；加载：templateContent JSON→PrintPanel，首个 `paper` 置 paperModel，其余入 models；旧词 `rect→box`、`roundedRect→circleRectangle` 迁移；保存：深拷贝 panel，paperWidth/Height 取纸模型（空→60/50），modelList=[paper]+models，重赋 zIndex=i+1，templateContent=JSON(panel)；paperWidth/paperHeight 同步写模板。设计器打印：PrintDialog（Chrome 式，左参数 300px：打印机+打印设置+取值；右预览 544×420，DPI 96，防抖 300ms，PdfPreviewRenderer.renderFirstPage(renderPanel,datas,96)，预览注入固定系统参数 `currentPage=1,totalPage=1,Date,Time,Datetime`；「打印」校验→取数→EDIT 回调写回 PrintAttribute（VIEW 只读不写回）→构造 PrintRequest(printServiceName=打印机, tempDataByte=renderPanel JSON 字节, printDatas，不设 prtToolType)→直调 OPTI_LABEL 队列（TEMPLATE/VECTOR/contentToPdf=true/"json"/默认上下文/taskId/无回调，不经 PrintDispatcher））。

**P4 实现对齐（2026-12-27）**：
- 五区布局与画布：Slint 左栏 218px/右栏 240px，默认 1100×640；画布为 `ol_print::render_preview`（LegacyPdf/Graphics 页面、DPI=96×zoom）生成的位图 + Slint 叠层，与源 JavaFX 节点式画布存在逐像素视觉差异（P-191～P-193）；拖拽/缩放/框选/吸附由 `designer::canvas` 预览状态机在释放时一次提交（P-179），纸张拖动/缩放不入撤销栈；图层面板/属性面板/数据面板与五个数据对话框见 P-196～P-201。
- 模板持久化：`designer::model::{load_template,save_template,serialize_panel}` 实现上述 round-trip；损坏模板返回业务错误（源静默空白，P-171）；保存时非正纸张回退 60×50（P-172）、键序差异见 P-173；详情四态状态机、工具栏与列表接线见 P-202～P-204。
- 数据源：DATABASE 的 SQLite 用 rusqlite（SQLCipher 工作区构建）、MySQL/PostgreSQL 用 sqlx（无 sqlite feature）、H2 不支持（P-5/P-187）；EXCEL 用 calamine 读缓存值（P-185）；JSON_URL 用 reqwest blocking、仅 http/https、10s 超时（P-186）；SQL 仅单条 SELECT/WITH、`:name` 绑定、最多 1000 行、10s 超时（P-187/P-190）。
- 打印弹窗：内容区模态卡片（左参数 300px、右预览 `image-fit: contain`），DPI 96、contentToPdf=true，固定系统参数 `currentPage=1`、`totalPage=1`、`Date`/`Time`/`Datetime`（`render_preview_with_env`，P-206）；确认后 `submit_direct` 直调 OPTI_LABEL 队列（TEMPLATE/VECTOR/contentToPdf=true/"json"/默认上下文/taskId/无回调），等待任务终态无总体超时、关闭弹窗放弃等待但任务继续（P-205）；VIEW 只读不回写，EDIT 以一次数据编辑事务写回 `printAttribute`（P-204/P-205）。

## 12. 打印机发现（P/discovery/）

**配置**（前缀 `discovery`）：enabled=false、clientId(空→UUID)、clientName(空→spring.application.name+hostname)、port(空→server.port)、peerTimeout=15000ms、evictInterval=5000ms；udp.*：enabled=false、multicastGroup=`239.255.255.250`、multicastPort=54321、heartbeatInterval=5s、ttl=1、networkInterface(空自动选非回环支持组播接口)；mdns.*：enabled=false、serviceType=`_print-discovery._tcp.local.`、renewIntervalSeconds=10；gossip.*：enabled=false、tcpPort=54322、udpPort=54323、seedNodes=""(逗号分隔 host:port)、protocolPeriod=1s、indirectProbes=3、suspectTimeout=5s。

**模型** PeerInfo{clientId,clientName,ip,port,printers:List<String>,lastSeen:long(epoch ms),metadata:Map<String,String>}（isExpired(timeout)=now-lastSeen>timeout；equals 按 clientId）。DiscoveryEvent.Type：ONLINE/OFFLINE/UPDATE；PeerRegistry；DiscoveryServiceImpl 启动各启用 provider、定时 evictExpired(peerTimeout) 发布 OFFLINE、peerDiscovered 首次 ONLINE 否则 UPDATE。

**UDP 组播**：报文=`0x01`(1B)+`int32 大端 JSON 长度`+UTF-8 JSON PeerInfo；最大 4096B，socket timeout 3000ms；发送端每 heartbeatInterval 秒向 group:port 发送自身 PeerInfo（lastSeen=now）；接收端 joinGroup，过滤自身 clientId。

**mDNS**：注册服务类型 `_print-discovery._tcp.local.`，实例名=clientId（TXT 含 clientName），端口=port；TXT 键：`clientId, clientName, ip, printers`(逗号连接), `lastSeen`(epoch ms)，metadata 平铺为 `txt_` 前缀键值；监听 serviceAdded/Resolved/Removed；每 renewIntervalSeconds（`discovery.mdns.renew-interval-seconds`，默认 10，@Min(1)）刷新 TXT 中 lastSeen 续约；停止时注销服务并发送 goodbye。

**Gossip/SWIM**：消息 JSON `{type,senderId,targetId,incarnation,members:Map<clientId,MemberState>}`；类型 TCP：`JOIN, LEAVE, PING, ACK, PING_REQ, PING_REQ_ACK, PING_REQ_NACK`；UDP 广播：`ALIVE, SUSPECT, DEAD`。TCP 帧=`int32 长度`+JSON；TCP ServerSocket(tcpPort)；种子节点发 JOIN；每 protocolPeriod 随机选成员 PING（携带增量成员表反熵），ACK 合并；超时→indirectProbes 次 PING_REQ 间接探测（代理代探 target，ACK/NACK）；全失败标 SUSPECT 并 UDP 广播(255.255.255.255:udpPort) + TCP 推随机子集；suspectTimeout 后转 DEAD 广播；ALIVE 反驳(incarnation 更高)；LEAVE 优雅退出；UDP 最大 4096B；成员状态含 incarnation 冲突解决。

**P5 实现/实测（设备发现，2026-12-27）**：模型/编解码/注册表/三协议/服务编排落在 `ol-print::discovery`，REST/WS 在 `ol-server::{discovery,ws_discovery}`，应用装配/停机与打印机查询远程表在 `ol-app`。`PeerInfo` 序列化字段顺序 `clientId,clientName,ip,port,printers,lastSeen,metadata` 与源 Jackson Golden SHA-256 逐字节一致，`lastSeen` 为 epoch ms，未知字段忽略、显式 null 回退默认值；`PeerRegistry` 注入时钟，过期判定 `now - lastSeen > peerTimeout`（严格大于），注册覆写 `lastSeen` 并按首次/重复发布 ONLINE/UPDATE，过期清理按 clientId 排序返回并发布 OFFLINE，空白 clientId 忽略（P-226/P-235）。UDP：`0x01 + int32 大端长度 + UTF-8 JSON`，整包 ≤4096，解码严格校验版本/长度/UTF-8/非空 clientId，畸形丢弃；组播套接字 `SO_REUSEADDR` + `IP_MULTICAST_IF` 固定出口，接口按配置名称或「非 internal、非回环、非 169.254/16、含 IPv4」自动选择，心跳首 tick 立即发送并刷新 `lastSeen`，接收过滤自身 clientId（P-227/P-233）。Gossip：TCP 帧 `int32` 长度 + JSON，读取上限 4 MiB（P-228）；JOIN 携带成员表并合并 ACK（修正源种子加入缺陷，P-229）、十种消息与 UDP 广播、协议轮次/间接探测/SUSPECT→DEAD/ALIVE 反驳由可注入时钟的 `GossipEngine` 纯状态机与 `GossipProvider` 传输层组成；成员冲突按 incarnation 大者胜、相同 ALIVE>SUSPECT>DEAD。mDNS：mdns-sd 0.23 注册 `_print-discovery._tcp.local.`，实例名=`clientId`，TXT `clientId/clientName/ip/printers(逗号)/lastSeen` + `txt_` 前缀 metadata，按 `discovery.mdns.renew-interval-seconds`（默认 10，≥1 秒）续约，停止注销并发送 goodbye（P-238/P-236）。`DiscoveryServiceImpl`：`start` 先按 UDP→mDNS→Gossip 顺序经可替换 `ProviderBuilder` 启动（单 Provider 失败仅告警，`activeProviders` 按配置启用类型列出）、构建自身信息并启动过期清理任务；Provider 回调以 `tokio::sync::broadcast`（容量 128）发布 `DiscoveryEvent{type:ONLINE/UPDATE/OFFLINE,peerInfo}`；`shutdown` 先逐 Provider 释放网络资源/LEAVE/注销，再停清理任务并清空注册表，重复调用幂等；`status` 为 `enabled/peerCount/activeProviders`，未启动 `get_self_info=None`；总开关关闭时不装配 Provider、不建套接字/任务；配置在映射期按源 JSR-303 下界与定时器上界校验（非法返回 `DiscoveryError::Config` 不启动），应用层非法配置告警降级为未启用（P-237/P-239）。接口：`/api/discovery/peers`→`PeerInfo[]`、`/self`→`PeerInfo`（未启动 data=null）、`/heartbeat`→`"heartbeat triggered"`、`/status`→`{enabled,peerCount,activeProviders}`，四端点接受任意 HTTP 方法且仅 `discovery.enabled=true` 且运行中挂载（未启用等价源 Bean 缺失→404）；`/ws/discovery` 为连接内请求-响应 `peers/self/heartbeat/status`，连接不推送、非 JSON/非对象/无 action/未知 action/二进制帧静默忽略，序列化失败硬编码 `50000/发现状态序列化失败`（P-240/P-244）。应用装配 `DiscoveryServices::build/start/shutdown` 在打印服务就绪后启动（装配超时 5 秒、等待余量 3 秒），停机在目录监控之后、打印队列之前；`SwappableDiscoveryPeers` 将 `PeerInfo` 映射为打印机查询远程行（客户端名称/IP 地址/端口/打印机列表），未启用/配置非法返回未启用提示；远程列表刷新摘要 `已刷新:本机 N 台,远程 M 台` / `已刷新:本机 N 台(远程发现未启用)`（P-164 已关闭）。真实网络 gated 冒烟：UDP 组播经 WLAN `192.168.29.26` 通过（0.35s），mDNS 双实例互发现/续约/offline 通过（4.24s），详见 `docs/build-notes.md` §3.15；同机双 Gossip 节点受限（协议统一使用本节点 tcpPort）按源语义由 JOIN 互见与不可达成员 SUSPECT→DEAD 用例覆盖。
