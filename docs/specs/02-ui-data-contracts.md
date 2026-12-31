# UI 信息架构 + 数据模型 + 对外接口契约规格（源自源项目源码分析）

> **审核修订（2026-12-21，优先于下文）**
> - **导航树权限/顺序更正**：系统管理 = `[ADMIN] 用户管理`、`[ADMIN] 数据库查询`、`系统配置（所有角色可见，关键词 sys）`；按源顺序排在最后（`MainModel.java:109-115`）。系统配置不是 ADMIN 专属。
> - **PrintException 双轨**：Controller 正常返回恒 HTTP 200；`/api/print/execute` 与 WS `execute` 捕获 PrintException → HTTP 200 / `ApiResult{success:false, code:e.errorCode, message, data:null}`（code 为 print 包错误码 4001/2461/2462/5000）；仅逃逸到全局处理器的 PrintException 才走 HTTP 400 + 40001。空 body/非 JSON/JSON `null` → HTTP 400 + 40002「请求体无效」（Spring 7.1 实测：required `@RequestBody` 读到 null 视为缺失请求体，控制器 `Objects.requireNonNull` 在 HTTP 路径不可达）。异常映射表其余不变。
> - **`/ws/print` execute**：同步模式成功时 `markPrinted(ocrNo)`（异常仅 warn，不改变成功响应）。`/ws/print`、`/ws/discovery` 对非 JSON/无 action/未知 action 静默忽略；仅 `/ws/ocr` 连接即推最新，其余连接不推。
> - **discovery REST**：`@RequestMapping` 接受任意 HTTP 方法。
> - **时间序列化**：`ConnectTestResult.currentTime` = Jackson `java.util.Date` 输出字符串（以 Java 实测样例固化）；`PrintTaskResult.createTime/finishTime` = epoch ms；`PeerInfo.lastSeen` = epoch ms。
> - **PrintRequest 线协议 21 字段 + 2 个 @JsonIgnore 派生字段**（tempDataByte/requestTimeZone）；`labelTempData`/`pdfData` 为 Base64 字符串。
> - **OcrMessage 实为 16 字段**（非 17）；`@JsonInclude(NON_NULL)` 仅顶层 OcrMessage/ImagePayload；嵌套 FieldExtraction/MtrlMatch/SupInfo 不省略 null，`FieldExtraction.qrcodeValue` null 归一为空串。用 JSON fixture 固化。
> - **SQLite 数据库查询页**：过滤 `sqlite_%` 与迁移表；类型取 `PRAGMA table_info.type` 原样不拼长度；`notnull=0 && pk>0` 按 NOT NULL/主键；`dflt_value` 原样；表/列备注为空（或硬编码注释字典）；左表右键「复制表名」、右表单元格右键「复制」/Ctrl+C；toast `已复制到剪贴板`。
> - **系统配置卡片 1 补齐**：未勾选归档时归档行整行禁用；启停校验文案 `请先填写监控目录`/`监控目录不存在`/预检失败中止/`监控已启动`/`监控启动失败: …`/`监控已停止`；归档开关实时保存；归档浏览初始目录逻辑；监控目录变化且正在监控时预检失败 stopWatching。
> - **字体**：`print.fonts-dir-path` 默认 `data/fonts`（Rust 覆盖源默认）；缺失回退系统字体；无「内置 CJK 字体」。UI 字体打包 Inter（assets/fonts/Inter，OFL）。
> - **分页表**：当前页删空且非首页自动回退重查（页码减一）。
> - **识别中心**：图片 ScrollPane pannable 可拖拽（无缩放），预高 360、最小 200；侧栏是「搜索菜单」按钮（提示 `按 / 进入弹窗`）。
> - **打印模板**：新建/文件弹窗将所选文件复制到 `data/templates/{原文件名}`（同名覆盖）；名称/引擎/内容为空是 toast，`validateForSave` 失败才弹「模板校验失败」弹窗。
> - **打印机查询**：远程表列名 `IP 地址`；本机列表按名称排序。
> - **倒计时文案**：按剩余天数自适应（<1 天显示到秒）；`试用已过期`/`授权已过期`；授权倒计时仅剩余 ≤30 天显示、≤7 天转红。
> - **关闭行为**：HIDE_TO_TRAY 失败回退危险确认 `confirmThenExit()`。
> - **放弃按钮**：独立弹窗 标题「放弃确认」/`确认放弃当前所有改动?`/按钮「放弃」/横幅 `放弃后未保存的改动将丢失`；离开切换确认标题「操作确认」。
> - **识别日志**：详情对 qrcode_result/matched_data 做显示层转义（`\x{XX}`）；删除确认与成功 toast。
> - **Toolbar 补齐**：OcrLabelSupMtrlView（新增/导入/模板/删除/关键字 `编码/名称`/查询）；OcrLabelFieldView（新增/删除、查看态审计行、可切编辑）。
> - **DevTools 按钮**：替换为「诊断」入口（显示日志路径/版本/API 状态），非 ADMIN 隐藏。
> - **会话域**：登出/授权到期采用单窗口清空全部会话态（页面缓存、编辑态、弹窗栈、Toast、待处理任务、会话代际、Shell 状态、页面全局 `reset_page_globals`、`watch_port.stop_async()`），不销毁重建窗口；导航树按新会话角色重建（见 `06-ui-capabilities.md` §9）。
> - **P1 裁决（配置域，2026-12-21）**：页面切换淡入由原 500 毫秒调整为 150–300ms（实现 200ms）；导航搜索匹配标题、简单类名（如 `OcrMatchView`）、关键词（系统配置 `sys`）与拼音全拼/首字母（Rust 使用 `pinyin`，未包含源 Java 全限定类名）；弹窗按钮顺序为从左到右确认/编辑在前、取消/关闭在后，危险确认危险按钮在左、取消在右且取消为默认/初始焦点，查看可编辑 Enter=编辑，ImagePreview `persistent=true` 仅头部关闭按钮可关闭（Esc/遮罩不关闭）；供应商物料库中或本批内同 `(sup_id, sup_mtrl_code)` 不同 `mtrl_code` 按行级错误阻止整批导入（见 A5）；可空文本仅零长度空串写 NULL，表达式/标识/特征不 trim（见 A5）。
> - **P2 识别中心/识别日志实现细节（2026-12-21；打印部分 2026-12-26 由 P3c 更新）**：打印已改走真实链路 `PrintServices::RealPrintPort → PrintDispatcher`，校验顺序与文案逐字对齐源 `onPrint`（打印机→模板→引擎→内容→文件存在→字段值，P-37 已关闭）；打印模板下拉显示 `名称（ENGINE_TYPE）`，库中引擎值非法时仅显示名称（P-38 已关闭，见 P-154）；识别完成事件对识别中心缓存页统一应用，页面不在前台也刷新并提示失败（P-39）；二维码输入框回车提交后未全选，下一枪覆盖体验不同（P-43）；识别日志表格仅「打印时间」列可排序（P-42）；日志详情只读字段不参与 Tab 焦点循环（P-51）；打印机与打印模板选项同任务加载，任一失败两者一起留空（P-50）。
> - **P3c 打印链（2026-12-26）**：`ol-print::engine` 承载请求/错误/渲染策略/任务/回调/队列/Dispatcher 与五类 Provider，`ol-app::winspool` 提供 RAW/GDI/Doc 后端；识别中心与打印模板页均经真实链路打印。入口上限（模板 10 MiB、内容 50 MiB，含 `filePath`/`tempPath` 元数据；请求体 64 MiB、YAML 别名 50）由 `PrintDispatcher::print` 在路由前统一执行；线协议差异见 `docs/specs/03-print-domain.md` 与 parity P-124～P-167；打印模板设计器画布/工具箱与详情状态机已接入（P4 Task 7/9；设计器布局与画布见 parity P-191～P-195，图层/属性/数据面板与对话框见 P-196～P-201，详情状态机见 P-202～P-204，设计器打印弹窗见 P-205～P-206，P-157 已关闭）。
> - **默认 OCR 引擎与切换校验（2026-12-31，用户决策）**：`ocr.engine.type` 缺省或非法值回退 `RUSTPADDLEOCR`（覆盖下文 `DEFAULT=ONEOCR`；源默认 ONEOCR，差异见 parity P-332）；系统配置卡片 2 切换到 OneOCR 时先在后台探测原生文件（含 Appx 回退），`SnippingTool`/`Photos` 任一可用才应用切换并自动选中可用档位（原档位可用则保留），全部不可用则回退原引擎并提示 `当前环境未找到 OneOCR（档位）所需的 OCR 原生文件`；OneOCR 下切换档位同样即时探测，不可用则回退并提示；保存时仍校验所选引擎与档位可用性。当前「识别引擎」「模型档位」两个下拉临时禁用（页面属性 `ocr-selection-enabled=false`，置灰不可选、保存按钮保留），后续改代码放开（P-334）。
> - **快捷键/UI 缩放/控件契约**：见 `06-ui-capabilities.md`。
> - **从图生成工作台**：见 `07-rulegen-workbench.md`（footer 从左到右为 测试/确认/取消；恢复在主规则行、添加在码区；viewOnly 仅 测试+关闭）。

> 实现参考规格。路径相对 `src/main/java/com/bajins/optilabel/`。

## A. 数据层

### A1 全局约定
- 实体继承 `BaseEntity`：`id BIGINT IDENTITY PK`、`remark VARCHAR(500)`、`created_by VARCHAR(50) NOT NULL`、`created_at TIMESTAMP NOT NULL`、`updated_by VARCHAR(50) NOT NULL`、`updated_at TIMESTAMP NOT NULL`。审计：当前 `UserSession` 用户名，未登录回退 `"system"`。
- 无二级索引，仅唯一约束/外键。无逻辑删除。
- 原 DB：H2 文件 `./data/{dbName}`，`CIPHER=AES;WRITE_DELAY=0`，默认 `dbName=optilabel,user=sa,password="",filePassword="optilabel"`。Rust 版：SQLite(SQLCipher) 文件 `./data/{dbName}.db`。数据库名兼容源项目既有名称（允许中文、点号、空格与任意长度），仅拒绝空名、`.`/`..`、路径分隔符（`/`、`\`）、NUL/控制字符及 Windows 非法文件名字符（`<>:"|?*`）；路径始终限定在数据目录下（2026-12-28 裁决）。
- `.dbpass` 字段 `dbName,dbUser,dbPassword,filePassword,firstInstallDate,lastBootTime`（详见 01 规格）。

### A2 表结构（所有表含 BaseEntity 6 列）
| 表 | 业务列 | 约束/外键 |
|---|---|---|
| `users` | username VARCHAR(50) NOT NULL UNIQUE；password_hash VARCHAR(255) NOT NULL BCrypt；role VARCHAR(20) NOT NULL 默认 OPERATOR；enabled BOOLEAN NOT NULL 默认 true；login_time TIMESTAMP NULL | — |
| `ocr_label_tpl` | code VARCHAR(50) NOT NULL UNIQUE；name VARCHAR(200) NOT NULL；image_path VARCHAR(500)；priority INT NOT NULL 默认 0（小优先）；enabled BOOLEAN NOT NULL 默认 true；ocr_match_rule TEXT（文字轨主正则）；qrcode_match_rule TEXT（码轨主正则）；qrcode_content_sanitize BOOLEAN NULL（null=跟随系统） | 1:N rules/sups（cascade ALL, orphanRemoval, ORDER BY id ASC） |
| `ocr_label_tpl_rule` | template_id BIGINT NOT NULL FK；target_field VARCHAR(100) NOT NULL；ocr_expression TEXT（文字轨提取 `$n`）；escape_expression TEXT（替换规则 `search=>replace` 每行 + `@date:` 指令）；qrcode_expression TEXT（码轨提取 `$n` / `正则=>$n` / `$n=>正则=>$n`）；enabled BOOLEAN NOT NULL 默认 true | `uk_ocr_label_tpl_rule_tpl_target(template_id,target_field)`；FK `fk_ocr_label_tpl_rule_tpl` |
| `ocr_label_tpl_sup` | template_id BIGINT NOT NULL FK；sup_id BIGINT NOT NULL FK；priority INT NULL（小优先，空末位）；identifier VARCHAR(200) NULL（全文包含即命中，忽略大小写）；feature_rule TEXT NULL（正则 find 命中） | `uk_ocr_label_tpl_sup_tpl_sup(template_id,sup_id)`；FK `fk_ocr_label_tpl_sup_tpl`、`fk_ocr_label_tpl_sup_sup` |
| `ocr_label_sup` | code VARCHAR(50) NOT NULL UNIQUE；name VARCHAR(200) NOT NULL；enabled BOOLEAN NOT NULL 默认 true | 反向 templates 只读统计 |
| `ocr_label_sup_mtrl` | sup_id BIGINT NOT NULL FK；sup_mtrl_code VARCHAR(100) NOT NULL；mtrl_code VARCHAR(100) NOT NULL | `uk_ocr_label_sup_mtrl_sup_code(sup_id,sup_mtrl_code)`；FK `fk_ocr_label_sup_mtrl_sup` |
| `ocr_label_field` | field_code VARCHAR(50) NOT NULL UNIQUE；field_name VARCHAR(100) NOT NULL；enabled BOOLEAN NOT NULL 默认 true | 启动种子（已存在跳过）：`lotno/批号, mf_date/生产日期, qty/数量, sup_mtrl_code/供应商物料编码, dc/日期码, sku_code/SKU编码` |
| `ocr_log` | ocr_no VARCHAR(32)（无唯一约束）；image_path VARCHAR(500)；ocr_result TEXT；qrcode_result TEXT（JSON `[{"type","content"}]`）；matched_data TEXT（JSON `{"sup":{code,name},"fields":[{targetField,ocrValue,qrcodeValue}],"mtrlMatches":[{supCode,supMtrlCode,mtrlCode}],"selectedQrcode"}`，兼容旧纯数组）；status VARCHAR(10) NOT NULL 默认 SUCCESS；printed_at TIMESTAMP NULL | — |
| `printer_tpl` | name VARCHAR(100) NOT NULL；engine_type VARCHAR(20) NOT NULL（`PrtToolType` 名）；paper_width INT（mm）；paper_height INT（mm）；template_content TEXT（OPTI_LABEL=PrintPanel JSON，其他=模板文件路径） | — |
| `system_config` | config_key VARCHAR(100) NOT NULL UNIQUE；config_value TEXT | — |
| `license_info` | machine_fingerprint VARCHAR(1024) NOT NULL UNIQUE；license_key TEXT；max_instances INT；expires_at TIMESTAMP；status VARCHAR(10) NOT NULL 默认 ACTIVE | 仅 `LicenseService.saveLicenseInfo` 构造未 save；校验器不读写 |

### A3 枚举
- `Role`: ADMIN, OPERATOR。
- `LicenseStatus`: ACTIVE, EXPIRED, REVOKED。
- `LogStatus`: SUCCESS, FAILED。
- `StatusFilter`: ALL("全部",null), SUCCESS("成功"), FAILED("失败")。
- `OcrNoMatchMode`: ALL("全部",默认), EXACT("等于"), CONTAINS("模糊"), STARTS_WITH("前缀"), MULTIPLE("多选",逗号分割 IN)。
- `CloseAction`: HIDE_TO_TRAY("最小化到托盘"), EXIT("退出程序")；`fromKey` 空白/非法返回 null（三态，首次询问）。
- `OcrEngineType`: RUSTPADDLEOCR("PaddleOCR", tiers [V6_TINY,V6_SMALL,V6_MEDIUM], default V6_SMALL), ONEOCR("OneOCR", tiers [SNIPPINGTOOL,PHOTOS], default SNIPPINGTOOL)；DEFAULT=RUSTPADDLEOCR（2026-12-31 用户决策，见审核修订）；`fromKey` 非法回退 DEFAULT。
- `ModelTier`: V6_TINY("V6_TINY（轻量）"), V6_SMALL("V6_SMALL（平衡）"), V6_MEDIUM("V6_MEDIUM（精准）"), SNIPPINGTOOL, PHOTOS；DEFAULT=V6_SMALL。
- `PrintConstants.PrtToolType`: OPTI_LABEL(1), BARTENDER(2), CODESOFT(3), ZPL(4), TSPL(5), EPL(6), ESCPOS(7)。`ResultCode`: SUCCESS(0), UNKNOWN(5000)。`PrintTaskStatus`: PENDING/RUNNING/SUCCESS/FAIL。

### A4 仓储查询语义
- `UserRepository`: findByUsername, existsByUsername, findByRole。
- `OcrLabelTplRepository`: findByCode；findByEnabledTrueOrderByPriorityAsc；findEnabledWithRulesAndSups（DISTINCT fetch rules+sups+sup.sup, enabled=true, ORDER BY priority ASC）；findByIdWithDetails / findByCodeWithDetails；findAllWithRules（全量含禁用，fetch rules）；countRuleRefs(fieldCodes)=COUNT(r) WHERE r.targetField IN。
- `OcrLabelSupRepository`: findByCode；findByEnabledTrueOrderByCodeAsc；findByCodeIn；分页 keyword 过滤。
- `OcrLabelSupMtrlRepository`: findBySup_CodeAndSupMtrlCode；findBySup_CodeInAndSupMtrlCode(Set, String)；分页。
- `OcrLabelFieldRepository`: findByFieldCode；findByEnabledTrueOrderByFieldCodeAsc；findAllByOrderByFieldCodeAsc。
- `OcrLogRepository`: findByStatus；findFirstByOrderByIdDesc；findByOcrNo；existsByImagePath；markPrintedByOcrNo = `UPDATE ocr_log SET printed_at=:now WHERE ocr_no=:ocrNo AND printed_at IS NULL`（原子幂等）。
- `PrinterTplRepository`: findByEngineType。
- `SystemConfigRepository`: findByConfigKey。
- 通用分页：`PageQuery(pageIndex 0-based, pageSize, Sort, filters)`，默认排序 `updated_at DESC`，默认 pageSize=20，选项 10/20/50/100，单列服务端排序。

### A5 Service 校验规则与缓存
- **AuthService**: authenticate 需存在且 enabled 且 BCrypt 匹配，成功写 loginTime=now；createUser 用户名已存在抛 `用户名已存在`，默认 enabled=true。
- **UserService**: updateUser：不存在→`用户不存在`；改名重复→`用户名已存在`；禁用时：不能禁用自己（`不能禁用当前登录用户`）、不能禁用最后一个启用 ADMIN（`不能禁用最后一个启用的管理员`）；密码 null/空白不改，否则 BCrypt。toggleEnabled 同保护。deleteUsers：含当前用户→`不能删除当前登录用户`；会清空启用 ADMIN→`不能删除最后一个启用的管理员`。
- **OcrLabelTplService.save**：① code 全局唯一 `模板编码 "x" 已存在`；② 规则 targetField 非空且模板内唯一（`规则目标字段不能为空` / `模板下目标字段 "x" 重复,同一模板内目标字段必须唯一`）；③ 关联 sup 非空且模板内 sup.id 不重复（`关联供应商不能为空` / `供应商"x"重复关联,同一模板下同一供应商只能关联一次`）；④ 规则集签名全局唯一：头部 `[ocrMatchRule,qrcodeMatchRule]` + 每条规则四元组 `(targetField,ocrExpression,escapeExpression,qrcodeExpression)` 字典序排序（含禁用规则，null→""，不 trim），空规则且无主规则跳过；与其它模板签名相等→`规则集(主规则+规则提取配置)与已有模板「code」完全重复,...`；⑤ 回填 rule.template/sup.template；⑥ 失效 enabledCache。delete 后失效缓存。findEnabled 读 volatile 缓存，miss 时双检 fetch join。storeTemplateImage(code,file)：根 `label.template.storage.dir`（默认 `./data/label-templates`），目标 `{root}/{code}/{uuid}{ext小写}`，防路径遍历；code 空/文件不存在抛错。
- **OcrLabelSupService**: findAll keyword → `LOWER(code) LIKE %kw% OR LOWER(name) LIKE %kw%`。save code 唯一 `供应商编码 "x" 已存在`。delete 前预检关联：被标签模板关联报 `供应商已被标签模板关联，无法删除`，被供应商物料引用报 `供应商已被供应商物料引用，无法删除`（模板关联优先，任一命中整批不删除）。importAll：Excel 内 code 重复 `第N行: 供应商编码 "x" 与第M行重复`；code/name 空；任一错整体抛 `IllegalArgumentException`（换行拼接）；已存在同 code → name/enabled 覆盖，remark 非空才覆盖；新增 remark 空→null；返回 `(inserted, updated)`。
- **OcrLabelSupMtrlService**: findAll keyword → LEFT JOIN sup，`LOWER(sup.code|sup.name|supMtrlCode|mtrlCode) LIKE %kw%`。save 两编码 strip 全角/NBSP 空白；sup/supCode/supMtrlCode 空→`供应商和供应商物料编码不能为空`；唯一 `该供应商下物料编码 "x" 已存在`。importAll：三元组重复报错；supCode 不存在报错；库中 `(supCode,supMtrlCode)` 存在且 mtrlCode 相同→跳过（remark 非空且不同则补写，不计 inserted）；库中或本批内同 `(sup_id, sup_mtrl_code)` 不同 `mtrl_code` 视为行级错误 `该供应商下物料编码 "x" 已存在` 并阻止整批导入（与实体唯一约束 `(sup_id, sup_mtrl_code)` 一致；源实现该分支实际 flush 会触发数据库唯一约束异常）；原子；返回 `(inserted, skipped)`。findMtrlBySupCodesAndSupMtrlCode：空入参→空；结果预热 sup.code。
- **可空文本落库口径**：仅零长度空串写 NULL（`None`），不 trim 表达式/标识/特征（仅空格保留 `Some(" ")`）；`remark` 先按 `java_trim` 归一为空或 `None`；规则集签名比较 `None≡""` 且不 trim；清除 `image_path` 时空串写 NULL（源 JPA 可能存空串，读取语义等价）。
- **OcrLabelFieldService**: findAll(query) 不应用 filters；findAll() 全量按 fieldCode 升序；save fieldCode 唯一 `字段编码 "x" 已存在`；delete 若 countRuleRefs>0 抛 `所选字段已被 N 条模板规则引用,请先调整规则或改用禁用`。
- **PrinterTplService**: 无唯一校验；print(template, printerName, printDatas, ocrNo)：`prtToolType=engineType.code`、printServiceName、printDatas、ocrNo；OPTI_LABEL→`jsonData=templateContent`，其余→`tempPath=templateContent`。
- **OcrLogService**: filters status/ocrNo/ocrNoMode；MULTIPLE 用 `[,，]` 分割 trim 去空后 `LOWER(ocrNo) IN (...)`；EXACT/CONTAINS/STARTS_WITH 忽略大小写；delete(ids)；markPrinted(ocrNo) 原子更新，异常仅 warn。
- **SystemConfigService**（内存缓存）键：
  - `default_printer_id`(Long)、`default_template_id`(Long)、`default.printer.name`(String)
  - `watch_directory`、`watch.enabled`(bool 默认 false)、`watch.archive.enabled`(bool 默认 false)、`watch.archive.directory`(默认 null→监控目录下 `ocred_images`)
  - `ocr.engine.type`(默认 RUSTPADDLEOCR，非法回退 RUSTPADDLEOCR)、`ocr.model.tier`(按引擎校验回退)、`ocr.fuzzy.threshold`(double 默认 0.6，clamp[0,1])
  - `window.close.action`(CloseAction，null=首次询问)
  - `qrcode.content.sanitize`(bool 默认 false；`resolveQrContentSanitize(override)` 非空覆盖否则系统)
  - `label.template.storage.dir`(默认 `./data/label-templates`)
  - 授权内部键 `first_install_date`、`last_boot_time`
  - `setOcrEngineType`/`setOcrModelTier` 变化时销毁 OCR 引擎池；`isOcrEngineAvailable(type,tier)`：Paddle 看档位支持集；OneOCR 看 `data/oneocr/<变体>/` 原生文件是否存在。
- **Excel 导入器**：首 Sheet，首行表头按列名 trim 全等匹配（列序无关，重复列名取首列），两端 strip `BLANK_CHARS=" \t\r\n\u00A0\u3000"`，数值科学计数法回退 `BigDecimal.toPlainString`。
  - 供应商表头：必需 `供应商编码,供应商名称,是否启用`，可选 `备注`；缺列报 `表头缺少列: xxx` 短路；数据行从第 2 行，全空行跳过；启用列宽松：空/无法识别→true，`否/false/0/禁用`(忽略大小写)→false；模板 Sheet 名 `供应商`。
  - 供应商物料表头：必需 `供应商编码,供应商物料编码,物料编码`，可选 `备注`；三字段任一空报行错；模板 Sheet 名 `供应商物料`。

## B. UI 信息架构（view/）

### B1 框架、导航与全局行为
- 窗口：EXTENDED 无边框，初始 75%×80% 主屏可视区居中，最小 1024×680；F11 全屏（隐藏 HeaderBar）/ESC 退全屏；`/` 搜索弹窗；Ctrl+T 主题弹窗；Ctrl+W 当前页面截图存 PNG；登录页 Ctrl+F1 或 3 秒内鼠标 `右右左右` 打开开发者页。
- HeaderBar：center=应用名；left 登录后=用户图标+`用户名 [ROLE]`（Popover：用户名、创建时间、修改时间、登录时间、红色「退出登录」→清会话回登录页）+ 倒计时标签（试用中 `trial-countdown` 黄色每秒刷新 `试用剩余 D天 H时 M分 S秒`；授权临近过期 `license-countdown` `授权剩余 D天 H时`，≤7 天转红；到期触发 `enforceLicenseExpiry`：显示窗口、失效授权缓存、清会话、停监控、跳许可证页）；right=置顶、最小化、最大化/还原、关闭（自绘 46×38）。
- Sidebar（宽 270）：Logo(32px)+应用名（DEV 显示 info 标）+主题按钮+DevTools 按钮（仅 ADMIN）；「搜索菜单」按钮（提示 `按 / 进入弹窗`）；NavTree（分组可折叠，页面节点无图标）；底部 `v{version}` 打开 `app.homepage`。
- 导航树（默认页 OcrMatchView；仅 ADMIN 见用户管理与数据库查询；按标题、简单类名（如 `OcrMatchView`）、关键词（系统配置 `sys`）与拼音全拼/首字母搜索）：
  - **智标OCR**：识别中心、标签模板、供应商管理、供应商物料、目标字段、识别日志
  - **打印管理**：打印模板、打印机查询
  - **系统管理**：[ADMIN] 用户管理、[ADMIN] 数据库查询、系统配置（关键词 `sys`）
- 页面切换：淡入 150–300ms（实现 200ms）；cacheable=true 页面常驻（OcrMatchView、OcrLabelTplView、PrinterTplView），`activate()` 首次加载后幂等，其余切换时重建。页面骨架：top=sticky toolbar（滚动后加分割线）、center=滚动内容、bottom=sticky footer；业务页均 full-size。
- 列表页统一 `PaginatedTableView`：首列勾选（表头三态全选，40px）+ 业务列 + 4 审计列（创建人/创建时间/更新人/更新时间，`yyyy-MM-dd HH:mm:ss`）+ 底栏（左「未选中/已选中 N 项」，右「共 N 条 每页[10/20/50/100] 首页/上页 第 X/Y 页 下页/尾页 页码输入+跳转」）；翻页/改页大小/排序清空选中；双击=查看，右键「编辑」「复制」；启用列显示 `已启用/已禁用`；列宽按 minWidth 比例自适应；截断文本悬停 0.5 秒显示全量 Tooltip。
- 托盘：启动即安装，左键单击显示并聚焦主窗口；右键菜单「显示主界面」/「退出」；不支持时静默跳过。
- 关闭行为：启动期页面点 ✕ 直接退出；主界面：`window.close.action` 未配置→弹 `CloseActionDialog`（说明文字+「最小化到托盘」强调/「退出程序」红/「取消」；取消不关窗），选择后持久化并立即执行；HIDE_TO_TRAY→hideToTray（失败回退退出）；EXIT→危险确认 `退出程序`/`确定要退出 图码通 吗？`/按钮「退出」/`退出将停止文件夹监控等后台任务`，取消为默认按钮。登录成功后若自动启动监控无警告且配置 HIDE_TO_TRAY，自动隐藏入托盘。
- 主题：默认 `Primer Light`；原版内置 32 主题 + 外部 CSS 导入；持久化；默认字体 Inter 14px；缩放 50–200；切换 750ms 淡出；ThemeDialog 3 列缩略图，点击即切换。**Rust 版判定**：实现浅色/深色 + 强调色 + 若干内置主题（如 Primer Light/Dark、Nord Light/Dark、Dracula、Cupertino Light/Dark），保留主题弹窗与持久化，不复刻全部 32 主题与外部 CSS 导入。
- 弹窗体系：ModalDialog 层栈；FormDialog（查看↔编辑切换，确认/取消，宽 480 可设；按钮顺序从左到右确认/编辑在前、取消/关闭在后；查看可编辑时 Enter=编辑）；MessageDialog（ERROR/WARNING 单「关闭」、CONFIRM 按钮「确认」「取消」、DANGER_CONFIRM 危险按钮在左、取消在右且取消为默认且初始焦点，带警示横幅+红色按钮非默认）；SearchDialog（600×600，父分组 › 页面名，输入即过滤，Enter/双击/「打开」）；ImagePreviewDialog（标题=文件名，contain 适配 85%×78%，滚轮中心缩放 1.0–5.0 步进 1.15，拖拽平移 clamp，双击复位；persistent=true 仅头部关闭按钮可关闭，Esc/遮罩不关闭）；AboutDialog（宽 420：应用名称、版本、操作系统、Java→Rust 版本、授权状态、到期时间、首次启动；侧边栏品牌区双击入口）；AppNotification（右上角，info/success 3s、warning 6s、error 8s，长文案按 8 字/秒+1s 估算延长上限 15s，悬停暂停，手动关闭）。

### B2 启动流（5 页）
1. LoadingView：居中 logo(96px)+进度环(40px)，先显示再异步判定。
2. 判定：许可无效→许可证激活；有效且 DB 已初始化且 `.dbpass` 解密成功→（后台预执行 syncFirstInstallToDb/recordBootTime）→登录；否则→数据库配置；异常→错误弹窗并回许可证激活。
3. LicenseActivationView（卡片宽 560）：标题「许可证激活」；「机器指纹：」+只读 TextArea(6 行)+「复制」（1.5s 变「已复制」）；状态文案三分支（见 01 规格）；「导入授权文件」（`*.lic`，初始目录 user.dir；失败红字 `授权文件无效或已过期` / `读取授权文件失败: <msg>`）；「进入试用」（`isTrialActive()` 才可用）。
4. DatabaseSetupView（卡片宽 560，标题固定，表单可滚动）：数据库名称(默认 `optilabel`)、数据库账户、数据库密码、确认数据库密码、文件加密密码、确认文件加密密码、管理员用户名、管理员密码、确认管理员密码（密码框带眼睛切换）；必填+三对一致；「初始化数据库」→ 初始化 + createUser(admin, ADMIN) → 成功 toast → 1 秒后进登录；失败 toast `初始化失败: <msg>`。
5. LoginView（卡片宽 380）：应用名标题、副标题「产品标签OCR识别与打印系统」、用户名、密码（眼睛）、错误红字（`用户名或密码错误` 并清空密码）、「登录」；trialMode 右上返回许可证箭头；隐藏入口开发者页（卡片 380）：「开发人员验证」/「请输入开发人员密码」/密码框/「验证」，密码=`SecurityKey.deriveKey().substring(0,8)`，错误 `密码错误`；通过后显示「数据库连接信息（已解密）」：数据库名称/账户/密码/文件密码/JDBC URL（Rust 版显示 SQLite 路径与配置）。

### B3 OCR 业务页
- **OcrMatchView（识别中心，cacheable）**：顶部工具栏：[打印机下拉(180, 提示「选择打印机」)] [打印模板下拉(180, 提示「选择打印模板」，项显示 `名称（ENGINE_TYPE）`)] [打印(ACCENT)] Spacer [选择图片(ACCENT)] [重新识别(OUTLINED，无 currentImagePath 禁用)]。主体 SplitPane 0.6/0.4：
  - 左栏：「图片预览」标题；ImageView fitWidth=面板宽-40 保持比例，透明 ScrollPane（无缩放/拖拽）；「二维码」标题+多行可编辑 TextArea(3 行, 提示「扫描或输入二维码内容后按回车」，点击全选，Enter 拦截换行；P2 未实现点击/回车全选，P-43)；折叠「识别内容」（默认收起）：metaLabel（`等待识别` / `命中模板: 名称 (code)\n匹配分数: %.2f` / `未识别到任何模板` / `识别失败: 原因` + `\nOCR 字符数: N`）+ 只读 OCR 原文 TextArea（提示「OCR 识别原文将显示在此，可与右侧提取字段对照」）。
  - 右栏：「匹配数据」标题；识别号行 `识别号:` + 可点击复制 Label + 复制按钮（toast `已复制: xxx`）；`供应商编码:` + ComboBox(220，候选≥2 才启用)；`供应商名称:` + 只读 TextField(220)；字段滚动区。
  - 事件：订阅 OcrDoneEvent 与 OcrLabelFieldChangedEvent；挂载时重取字段字典、后台重载打印机/模板选项（保留原选）、后台 getLatestResult 恢复最近记录。识别失败：错误 toast + 显示图/OCR 原文/清空二维码/清空供应商/字段空状态。历史恢复：元信息 `最近识别记录(历史)\nOCR 字符数: N`，供应商下拉禁用。P2 事件对识别中心缓存页统一应用（页面不在前台也刷新并提示失败，P-39）。
  - 字段回填：以全部启用目标字段按 fieldCode 升序渲染 `编码（名称）` 标签+可编辑 TextField；按 targetField 回填（显示值：qrcodeValue 非空优先否则 ocrValue，控制字符转义显示为 `\x{XX}`）；字典外/禁用但有提取值字段追加末尾；无字段显示「无目标字段」。
  - 二维码展示：优先 selectedQrcode，否则 qrcode_result 全部 content 以 `"; "` 拼接；显示层转义。回车提交：反转义后，有 OCR 原文→`recognizeQrcode(content, ocrText, currentImagePath)`；无原文→`registerPendingScannedQrcode(content)`；异常弹 `二维码匹配失败: ...`。
  - 选择图片：过滤 `*.png;*.jpg;*.jpeg;*.bmp;*.tiff;*.tif`；先 invalidateCache，后台 archiveIfEnabled → recognize。重新识别：对 currentImagePath 同流程。
  - 打印流程：启用=已选打印机且已选模板且非打印中；校验：无打印机/无模板/模板无引擎/内容空/非 OPTI_LABEL 且 templateContent 非存在文件/无任何字段输入非空 → 各自错误 toast；打印数据：`ocr_no`、`sup_code`、`sup_name`、`qrcode`(反转义)、全部字段输入(键=fieldCode)；别名：`lpn_qty`←`qty`、`rebo_old_mtrl_code`←`sup_mtrl_code`（仅目标为空时）；缺省补 `lpn=""`, `mtrl_name=""`, `mtrl_code=""`；后台用 `sup_mtrl_code` 在供应商范围（选中供应商否则全部候选）反查 `mtrl_code`（已有非空不覆盖）；调 `PrinterTplService.print(template, printer, [printData], ocrNo)`；成功后 `markPrinted(ocrNo)`；成功 toast=返回消息，失败 `打印失败: ...`。P3c 已接入真实打印：经 `PrintServices::RealPrintPort → PrintDispatcher` 调用对应引擎 Provider（OPTI_LABEL 走队列与批次 PDF，指令类走占位符/生成帧），校验顺序为打印机→模板→引擎→内容→非 OPTI_LABEL 模板文件存在→字段值（P-37 已关闭）；同步成功 toast 为 Provider 返回的 `打印成功`，失败 `打印失败: {message}`（P-156），`mark_printed` 回写失败仅告警（P-41）。
- **OcrLabelTplView（cacheable）**：StackPane 列表+详情，sticky toolbar 按状态切换。
  - ListView：toolbar [新增][删除(DANGER)] Spacer；列：勾选、编码、名称、参考图（文件名 Hyperlink→ImagePreviewDialog）、规则数、供应商数、启用、备注、审计；双击查看/右键编辑/复制；删除确认 `确定要删除选中的 N 个标签模板吗?`/`此操作不可恢复`。
  - DetailView：基本信息卡+模板参考图卡+TabPane[规则|关联供应商]，状态机 VIEW/ADD/COPY/EDIT。toolbar：[新增][复制][编辑][保存][放弃][删除] Spacer [返回]；VIEW：新增/复制/编辑/删除可用；非 VIEW：保存/放弃可用，返回恒可用。
    - 基本信息卡：编码/名称；优先级/启用(已启用/已禁用)；识别匹配规则(只读)；二维码匹配规则(只读)；净化码内容(半宽下拉，初值=模板覆盖否则系统配置)；备注(2 行, `选填，最多 500 字符`)；创建人/创建时间、更新人/更新时间(ADD/COPY 显示 `--`)。编码/名称/优先级必填、优先级整数。
    - 参考图卡：`未选择图片`/路径 Hyperlink/刚选 Label；「选择图片」(png/jpg/jpeg/bmp/gif，仅暂存，保存时 storeTemplateImage)+清除按钮；缩略图 200 宽。
    - Tab 规则：按钮 [从图生成(ACCENT，非 VIEW 且已有图片才启用；VIEW 可只读打开)]；展示表格：目标字段、识别提取规则、替换规则、二维码提取规则、启用、备注、审计；双击行→只读弹窗。占位 `暂无规则，选择图片后点击「从图生成」一键配置`。
    - Tab 关联供应商：[关联(ACCENT，VIEW 禁用)] [取消关联(DANGER)]；列：勾选、编码、名称、标识字段、特征规则、优先级、备注、审计；双击行→弹窗（标题 查看关联/关联供应商/编辑关联，宽 600）：供应商（可搜索下拉 `名称 (编码)`，候选=启用且未关联；编辑已有关系时供应商只读禁用，仅新增可选）、标识字段(提示 `OCR 全文包含该标识即命中，可空`)、特征规则(TextArea 2 行, 提示 `正则，OCR 全文 find 命中即特征匹配，可空`)、优先级(整数, 提示 `数值越小越优先，可空`)；取消关联确认 `确认解除选中的 N 个供应商的关联?保存后才会持久化。`。
    - 脏标记与放弃确认：有改动 `当前有未保存的改动,确认放弃并X?`，否则 `确认放弃当前内容并X?`，按钮「继续」/`当前未保存的内容将丢失`。保存：写基本字段（净化策略固化布尔）；回填规则/关联；pendingImageFile 落盘；`svc.save` → 重载 → toast `标签模板保存成功` → VIEW。复制：编码清空并提示 `请输入新编码`。删除确认 `确认删除标签模板「名称」?关联的规则也会一并删除。`/`此操作不可恢复`。
    - 「从图生成」工作台（RuleGenWorkbenchDialog，全幅 90%，标题「从图生成 · 规则配置」）：传入模板编码、图片路径、存量基准、净化策略（即时写回）、viewOnly=(VIEW)。打开即后台 OCR（`OcrPipeline::recognize_for_workbench`，按净化策略映射码内容，不写识别日志/事件/模板）；左侧图片/行与二维码标记，右侧文本轨/码轨 Tab（段级：目标字段搜索下拉、值档位、提取引用、替换规则、忽略通配）；footer 从左到右：测试、确认、取消（恢复在主规则行、添加在码区；viewOnly 仅 测试+关闭）；确认结果弹窗（最大 1040px、随父宽自适应；源固定 960px，见 P-252）为双主规则 + 四列规则行 + 异常警示，不显示新增/覆盖/冲突统计条数。确认收集 ConfirmPlan → applyPlan 按 targetField 字段级覆盖（ocrExpression/qrcodeExpression/escape 非空覆盖、新字段新增、未生成字段保留、备注保留；确认弹窗空白单元格保留存量），回填双主规则（清空输入生成清除意图），重算引用校验，dirty=true，toast `已生成/覆盖 N 条规则并回填主规则,尚未保存,请点击「保存」生效`；滚动并闪烁首个变更行；不落库。P5 实现见 `ol-app::pages::rulegen`（打开入参/静态识别缓存键=路径+大小+mtime+策略 LRU 8/回显 `reproduce_existing`/`resync_*`/回填 `apply_plan_to_draft`）与 `ol-ocr::rulegen`（模型/合成/确认计划）；验收与 Golden 见 `crates/ol-ocr/tests/rulegen_acceptance.rs`、`crates/ol-ocr/tests/rulegen_golden.rs`（121 例）。
- **OcrLabelSupView**：toolbar [新增][导入(ACCENT)][模板(OUTLINED)][删除(DANGER)] Spacer [关键字输入(`编码/名称`，Enter 查询)][查询]；列：勾选、编码、名称、启用、关联模板数、备注、审计；弹窗 新增/编辑/复制/查看：编码(复制留空 `请输入新编码`)、名称、启用、备注；toast `供应商保存成功`。导入确认 `确定导入 文件名 吗?已存在的供应商将按 Excel 更新,错误将阻止导入。`；成功 `导入完成: 新增 N 条, 更新 M 条`；失败弹窗「导入失败」+明细（超 20 行截断 `...共 X 条错误`）。模板：默认名 `供应商导入模板.xlsx`→`模板已保存`。
- **OcrLabelSupMtrlView**：列：勾选、供应商编码、供应商名称、供应商物料编码、物料编码、备注、审计（排序键 `sup.code`/`sup.name`）；弹窗：供应商（可搜索下拉，editor 显示 code，下拉 `名称 (编码)`，候选=全部供应商；失焦与提交时按 code 精确 fromString 匹配并自动选中，无匹配保留手改文本且提交提示 `请从下拉选择供应商`；仅 VIEW 禁用供应商下拉，ADD/COPY/EDIT 可选并校验手改 editor）、供应商物料编码、物料编码、备注；复制时供应商与供应商物料编码留空，物料编码回填；校验 editor 文本==选中 code 否则 warning `请从下拉选择供应商`；toast `供应商物料保存成功`；导入确认 `确定导入 文件名 吗?重复数据将跳过,错误将阻止导入。`；成功 `导入完成: 新增 N 条, 跳过已存在 M 条`；模板默认名 `供应商物料导入模板.xlsx`。
- **OcrLabelFieldView**：列：勾选、字段编码、字段名称、启用、备注、审计；弹窗：字段编码(trim 必填)、字段名称(trim 必填)、启用、备注；保存 toast `目标字段保存成功` 并发布事件刷新识别中心；删除被引用时错误 toast。
- **OcrLogView**：toolbar [删除][刷新] Spacer `识别号` [匹配方式下拉][输入框(ALL 时清空并禁用)] `状态:` [全部/成功/失败] [查询]；列：勾选、识别号、图像路径、状态(成功绿/失败红)、OCR结果、二维码结果、匹配数据、打印时间(可排序；P2 仅此列可排序，P-42)、审计；固定行高 32；双击→只读详情弹窗（识别号、图像路径、状态、OCR 结果(6 行)、二维码结果(3 行)、匹配数据(4 行)、打印时间、审计）。P2 详情弹窗只读字段不参与 Tab 焦点循环，Tab 始终回到「关闭」，Esc/Enter 关闭（P-51）。

### B4 打印业务页
- **PrinterTplView（cacheable）**：StackPane 列表+详情。
  - ListView：toolbar [新增][删除][测试打印(选 1 行才启用)] Spacer；列：勾选、模板名称、引擎类型、纸张宽度(mm)、纸张高度(mm)、备注、审计。OPTI_LABEL 双击/右键→设计器详情（VIEW/EDIT/COPY）；P4 Task 9 已补齐详情四态状态机、工具栏、保存/放弃/删除与列表接线（P-157 已关闭，打印弹窗见 parity P-205～P-206）；其他引擎→文件弹窗。
  - 新建弹窗「新建模板」(宽 520)：引擎类型下拉(7 枚举)、模板名称、纸张宽度/高度(整数)、模板文件(仅非 OPTI_LABEL：复制到 `./data/templates/{name}` 返回路径)、备注；非 OPTI_LABEL 必选文件且直接保存；OPTI_LABEL 带预填对象进详情 ADD。
  - 文件弹窗（VIEW/EDIT/COPY，宽 520）：引擎类型只读、模板名称、纸张宽高、模板文件、备注；COPY 名称加 `（副本）`；toast `模板保存成功`。
  - 测试打印弹窗 `测试打印 - 名称`：打印机下拉、打印数据 JSON TextArea（提示 `打印数据 JSON 数组(可选)，如 [{"name":"test"}]`）；toast `打印结果: ...`/`打印失败: ...`。P3c：确认后立即关闭弹窗并在后台任务调度（P-161）；打印数据 JSON 的空值/顶层 null 边界见 P-159。
  - DetailView：toolbar [新增][复制][编辑][保存][放弃][删除] Spacer [打印] | [返回]；VIEW 只读提示条 `只读模式：点击工具栏「编辑」后可修改模板`；放弃确认 `确认放弃当前内容并X?`；保存校验（名称空/引擎空/内容空/`validateForSave`：纸张宽高、动态表格唯一、inTable 与 `$T{}` 表变量包含关系）失败弹窗「模板校验失败」；成功 toast `模板保存成功，可继续编辑`；删除确认 `确认删除打印模板「名称」?`。P4 Task 9 已按上表接线，Task 10 已接入「打印」弹窗（parity P-202～P-204、P-205～P-206）。
  - 设计器布局：Top=工具栏（撤销/重做/编辑/对齐/文本/层级分组）；Left=TabPane[控件|图层] 固定 218px；Center=画布+底部状态栏（缩放%/坐标/选中信息+缩放控件）；Right=TabPane[属性|数据] 固定 240px。加载时迁移 `rect→box`、`roundedRect→circleRectangle`；无 paper 自动补 paper(默认 60×50mm)；单纸张、表格全局唯一；text 内容存储为 `<div>净文本</div>`；保存：纸张宽高取 paper 模型、modelList=[paper]+models 并回写 zIndex 1..n、序列化 PrintPanel JSON 到 templateContent。数据源支持 DATABASE（SQLite 用 rusqlite，MySQL/PostgreSQL 用 sqlx，H2 不支持）、EXCEL（calamine 缓存值）与 JSON_URL（仅 http/https，10s 超时）；SQL 仅单条 SELECT/WITH、`:name` 绑定、最多 1000 行（P-5、P-185～P-187）。
  - 打印按钮→设计器打印弹窗：Slint 内容区模态卡片（正常 940px，左参数栏 300px 可滚动、右预览 `image-fit: contain`；源为 JavaFX 窗口模态 + 固定 544×420 预览视口，见 P-205）；DPI 96、contentToPdf=true 预览并注入固定系统参数 `currentPage=1`、`totalPage=1`、`Date`/`Time`/`Datetime`（P-206）；确认后构造 `PrintRequest`（`tempDataByte`=面板 JSON、不设 `prtToolType`、`jsonData=null`）直调 OPTI_LABEL 队列（TEMPLATE/VECTOR/contentToPdf=true/"json"/默认上下文/taskId/无回调，不经 `PrintDispatcher`）；VIEW 只读会话打印不落模板/不回写，EDIT 以一次数据编辑事务写回 `printAttribute`（P-204/P-205）。
- **PrinterQueryView**：toolbar [刷新(ACCENT)]；上表「本机打印机」单列 `本机打印机名称`（占位 `未发现本机打印机`）；下表「远程打印机」列 `客户端名称/IP 地址/端口/打印机列表`（占位 `发现模块未启用或无远程打印机`）；刷新成功 `已刷新:本机 N 台,远程 M 台` / 无发现 `已刷新:本机 N 台(远程发现未启用)`。P3c：首次加载与刷新在后台执行，加载期间「刷新」禁用、空表显示「加载中...」，离开页面或重建实例后迟到结果丢弃（P-163）。P5 Task 5：远程列表来自 `SwappableDiscoveryPeers`（绑定 `DiscoveryServiceImpl`，按 `PeerInfo{clientName,ip,port,printers}` 映射行；`printers` 按 Java `List.toString()` 展示 `[A, B]`/`[]`；未启用/配置非法/启动未运行返回 `None`，页面保持未启用提示），P-164 已关闭。P-162 仍待 P6 签收：本机打印机名称与打印模板页测试打印下拉使用 Rust 字符串序（Unicode 标量），源为 Java UTF-16 码元序；仅名称同时含非 BMP 字符与 U+E000～U+FFFF 字符时顺序可能不同，纯 BMP 名称一致。

### B5 系统管理页
- **UserManageView（ADMIN）**：列：勾选、用户名、角色、启用、备注、审计；弹窗宽 560：新增=用户名(必填)、密码(必填, 眼睛)、角色(默认 OPERATOR)、备注；编辑=用户名、密码(`留空表示不修改`)、启用、备注；查看=只读，密码 `********`，可切编辑；toast `用户 X 创建成功`/`用户 X 更新成功`。
- **DatabaseQueryView（ADMIN）**：toolbar [刷新(OUTLINED)]；SplitPane 0.3：左「数据表」ListView(280px) `表名 - 注释`，右键「复制表名」/Ctrl+C；右「字段详情」表 6 列：字段名、数据类型、可空(`NULL`/`NOT NULL`)、主键(`PK`/空)、默认值、备注；复制 toast `已复制到剪贴板`。Rust 版用 SQLite PRAGMA/`sqlite_master` 获取表与列信息。
- **SystemConfigView（5 卡片）**：
  1. 文件夹监控：监控目录输入+「浏览」(选后即保存)；CheckBox `识别后归档到子目录(归档后源文件移走,避免重复扫描)`；归档目录输入+「浏览」（默认跟随监控目录 `ocred_images`，手动改后不跟随；失焦/选择即保存）；状态行：状态灯+`监控运行中`/`监控已停止`+按钮 `停止监控`(红)/`启动监控`(ACCENT)。目录失焦无效 warning `监控目录无效，未保存`；重启成功 `监控目录已更新并重启`；`监听目录已保存`。
  2. OCR 引擎：`识别引擎` 下拉（显示中文名）| `模型档位` 下拉（项随引擎支持集联动）；切换到 OneOCR 引擎或 OneOCR 档位时先探测原生文件（`SnippingTool`/`Photos` 任一可用即可切引擎并自动选中可用档位），不可用回退原选择并提示；「保存」：`isOcrEngineAvailable` 否则 `当前环境未找到 X（档位）所需的 OCR 原生文件`；toast `OCR 引擎与模型档位已保存`。2026-12-31 起两个下拉临时禁用（`ocr-selection-enabled=false`），保存按钮保留，后续改代码放开。
  3. 二维码识别：`净化码内容` 下拉（已启用/已禁用，? 帮助 `启用后剥离码内容中的控制字符与零宽字符（如 GS1 分隔符，界面显示为方框）；禁用则保留原始内容`）；toast `二维码识别配置已保存`。
  4. 默认打印配置：`默认打印机` 下拉 | `默认打印模板` 下拉；toast `默认打印配置已保存`。
  5. 窗口关闭行为：`关闭行为` 下拉（未配置 prompt `未设置（每次点 ✕ 询问）`，? 帮助 `点击标题栏 ✕ 时应用的默认行为，改变后下次点 ✕ 即按新默认执行。`）；toast `窗口关闭行为已保存`。

## C. 对外契约

### C1 统一响应与异常
- `ApiResult<T>`：`{success, code, message, data}`；`ok(data)`→(true,0,"成功",data)；`ok()`；`ok(message,data)`；`fail(ResponseCode,message[,data])`；`fail(int,message)`。
- `ResponseCode`（code, HTTP, 默认消息）：`SUCCESS(0,200,"成功")`、`BAD_REQUEST(40000,400,"请求参数错误")`、`BUSINESS_ERROR(40001,400,"业务处理失败")`、`INVALID_BODY(40002,400,"请求体无效")`、`NOT_FOUND(40400,404,"资源不存在")`、`UNAUTHORIZED(40100,401,"认证失败")`、`CONFLICT(40900,409,"数据冲突")`、`INTERNAL_ERROR(50000,500,"服务器内部错误")`、`OCR_ENGINE_ERROR(50001,500,"OCR 引擎故障")`、`OCR_FAILED(50003,500,"识别失败")`。
- 异常映射：BusinessException→其 code/http/message；IllegalArgumentException→400/40001；PrintException→400/40001；LinkageError→500/50001；校验异常→400/40000（`field: msg`）；HttpMessageNotReadable→400/40002；DataIntegrityViolation→409/40900；其它→500/50000。

### C2 OCR 消息与图片契约
- `OcrMessage`（NON_NULL，null 字段省略）：`logId, ocrNo, imagePath, status("SUCCESS"/"FAILED"), matched:boolean, score:Double, templateCode, templateName, selectedSupCode, selectedSupName, candidateSups:[{code,name}], fieldExtractions:[{targetField,ocrValue,qrcodeValue}], ocrText, qrcodeResult(JSON `[{"type","content"}]`), mtrlMatches:[{supCode,supMtrlCode,mtrlCode}], errorMessage`。
- `from(OcrLog)` 历史回溯：`matched=(status==SUCCESS)`，score/templateCode/templateName/errorMessage=null，candidateSups=[]，供应商取 matchedData.sup，字段/物料/二维码取 matchedData/ocr_result/qrcode_result。
- `ImageFormat`：BASE64("base64",false) 默认；BLOB("blob",true)；ARRAY_BUFFER("arraybuffer",true) 别名 `array-buffer`；ARRAY_BUFFER_VIEW("arraybufferview",true) 别名 `array-buffer-view`,`uint8array`；入参 trim+lowercase，空→BASE64，非法→`不支持的图片类型: x`。
- `ImagePayload`（NON_NULL）：`{ocrNo, format("base64"), mediaType, imageBase64}`。

### C3 REST 端点
| 方法/路径 | 参数 | 返回 data / 行为 |
|---|---|---|
| POST `/api/ocr/recognize` | JSON `{imagePath}` | `OcrMessage`；先 archiveIfEnabled 再 recognize；失败也返回 ok(OcrMessage 含 errorMessage) |
| GET `/api/ocr/latest` | — | 最新 `OcrMessage.from(log)`；无记录 data=null |
| GET `/api/ocr/images/{ocrNo}?type=` | type 缺省 base64 | base64→`ApiResult<ImagePayload>`；二进制→原始字节 `Content-Type: <mediaType>`、`Content-Disposition: inline; filename="{ocrNo}{.ext}"`（jpeg→.jpg，octet-stream→.bin）；ocrNo 空→400/40000，不存在→404/40400 |
| GET `/api/print/connect-test` | — | `{msg:"connect succeed", state:"y", currentTime:Date}` |
| POST `/api/print/execute` | JSON `PrintRequest` | `ApiResult<String>`；PrintException→`ApiResult(false, e.errorCode, msg, null)`；同步模式成功后 markPrinted(ocrNo)；空 body/非 JSON/JSON `null`→400/40002 |
| GET `/api/print/printers` | — | `List<String>` |
| GET `/api/print/tasks/{taskId}/status` | — | `PrintTaskResult{taskId,status,resultMsg,createTime,finishTime}`；不存在→`status=FAIL,resultMsg="任务不存在"` |
| `/api/discovery/peers` `/self` `/heartbeat` `/status`（任意方法，仅 discovery.enabled=true 且运行中挂载） | — | `ApiResult`：`peers`→`List<PeerInfo>`（按 clientId 排序）；`self`→`PeerInfo`（未启动/无自身信息 data=null）；`heartbeat`→`"heartbeat triggered"`（顺序触发全部活跃 Provider 心跳）；`status`→`{enabled,peerCount,activeProviders:[udp-multicast,mdns,gossip]}`；未启用等价源 Bean 缺失→HTTP 404。P5 实测：REST 使用 axum `any` 接受任意方法；`enabled` 取配置（源控制器仅在启用时存在恒 true）；心跳为尽力发送，Provider 内部错误只记日志。 |

- `PrintRequest` JSON（驼峰）：`prtToolType(int 1-7), printServiceName, labelTempData(byte[]/base64), tempPath, printDatas(List<Map>), printMode("sync"默认/"async"), callbackUrl, printRenderMode, contentToPdf(Boolean), templateFormat, textToOutlines, embedSubset, htmlData, jsonData, xmlData, pdfData(byte[]), textData, imageData, svgData, filePath, ocrNo`。
- `PeerInfo`：`clientId, clientName, ip, port, printers[], lastSeen(epoch ms), metadata{}`。

### C4 WebSocket（`setAllowedOrigins("*")`）
- **`/ws/ocr`**：连接即单发最新识别 `ApiResult.ok(OcrMessage|null)`。客户端文本 JSON `{action}`：`latest`→同连接即推；`image` + `{ocrNo,type}`→base64 回文本帧 `ApiResult.ok(ImagePayload)`，二进制回二进制帧原始字节，错误回文本帧 `ApiResult.fail`。帧契约：文本帧恒 JSON，二进制帧恒图片字节。广播：订阅 OcrDoneEvent，有界队列 128（满丢最旧）：失败→`ApiResult.fail_with_data(OCR_FAILED, errorMessage, OcrMessage)`；否则 `ApiResult.ok(OcrMessage)`；序列化失败硬编码 `{"success":false,"code":50000,"message":"识别结果序列化失败","data":null}`。非 JSON/无 action/未知 action 静默忽略。
- **`/ws/print`**：无连接即推。action：`connect-test`→`ApiResult.ok(ConnectTestResult)`；`execute`+`{data:PrintRequest}`→解析失败/缺失→`INVALID_BODY`(40002,"打印参数解析失败"/"打印参数不能为空")；成功 `ApiResult.ok(result)`，PrintException→`ApiResult.fail(errorCode,msg)`，其他→`ApiResult.fail(5000,"打印服务异常")`；`printers`→`ApiResult.ok(List<String>)`；`task-status`+`{taskId}`→`ApiResult.ok(PrintTaskResult)`（不存在 FAIL/`任务不存在`）。广播：订阅 PrintTaskStatusEvent→`ApiResult.ok(PrintTaskResult)`。兜底 `INTERNAL_ERROR`；序列化失败硬编码 code 5000 `"打印响应序列化失败"`。
- **`/ws/discovery`**（仅 discovery.enabled=true 且运行中挂载；未启用与 REST 同 404）：请求-响应单发，无连接即推、无事件广播：`peers`→`ApiResult.ok(List<PeerInfo>)`、`self`→`ApiResult.ok(PeerInfo|null)`、`heartbeat`→`ApiResult.ok("heartbeat triggered")`、`status`→`ApiResult.ok({enabled,peerCount,activeProviders})`；非 JSON/非对象/无 action/未知 action/二进制帧静默忽略并保持连接；序列化失败硬编码 code 50000 `"发现状态序列化失败"`。`{"action":null}` 源 `asText(null)` 后 switch NPE 关闭连接，Rust 视为无 action 静默忽略（P-244）；连接集合不承担广播语义（P-240）。

### C5 配置键
- `server.port: 8080`；日志级别（root INFO, com.bajins.optilabel INFO, spring/hibernate/hikari WARN, fontbox ERROR）。
- `print.*`：`print-dpi: 300`、`fonts-use-ttf: true`、`fonts-dir-path: fonts`、`fonts-default: SimSun`、`fonts-optional:`(空)、`datas-path: datas`、`datas-file-name:`(空)、`multicolumn-print: false`、`default-render-mode: vector`、`default-content-to-pdf: true`、`default-template-format: json`、`default-text-to-outlines: false`、`default-embed-subset: false`。
- `discovery.*`：`enabled: false`、`client-id:`、`client-name:`、`port:`、`peer-timeout: 15000`、`evict-interval: 5000`；`udp`: `enabled:false, multicast-group:239.255.255.250, multicast-port:54321, heartbeat-interval:5, ttl:1, network-interface:`；`mdns`: `enabled:false, service-type:"_print-discovery._tcp.local.", renew-interval-seconds:10`；`gossip`: `enabled:false, tcp-port:54322, udp-port:54323, seed-nodes:, protocol-period:1, indirect-probes:3, suspect-timeout:5`。
- `app`: `name: 图码通`、`version: 1.0.0`、`homepage:`(空)；`app.license.trial-days:30`、`app.license.expiry-warning-days:30`、`app.license.expiry-danger-days:7`。
- `./data/optilabel.yml` 模板：中文注释 + `server.port`、`print.*`、`discovery.*` 全量键 + `app.license.trial-days/expiry-warning-days/expiry-danger-days`（值与内置默认一致；首次缺失生成，已存在不覆盖；应用名称/版本不写入模板）。

### C6 日志
- `./logs/optilabel.log`，滚动 `./logs/optilabel.%d{yyyy-MM-dd}.%i.log.gz`，maxFileSize=10MB，maxHistory=30，totalSizeCap=500MB；pattern `%d{yyyy-MM-dd HH:mm:ss.SSS} [%thread] %-5level %logger{36}:%line - %msg%n`，UTF-8。
