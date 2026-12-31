# OCR 识别管线与规则引擎行为规格（源自源项目源码分析）

> **审核修订（2026-12-21，2026-12-25 补充，优先于下文）**
> - **Java 语义兼容**：正则统一经 `ol-core::javacompat`（PCRE2 + Java `replaceAll`/分组引用语义、ASCII 字符类）；字符串 `trim/isBlank/isWhitespace`、n-gram 的 UTF-16 码元、java.time 模式解析全部见 `05-javacompat.md`。本规格中所有「trim / isBlank / Pattern / replaceAll / java.time」均指该兼容层语义。
> - **并发模型**：识别信号量 3（`RECOGNIZE_CONCURRENCY=3`）+ 独立 blocking 线程池（`spawn_blocking` 或专用线程，绝不阻塞 tokio worker）+ 块精识别 3 线程；引擎池 3 实例严格借用/归还；取消/超时语义按 30s join。
> - **引擎**：Paddle 每实例需传方向分类模型 `PP-LCNet_x1_0_doc_ori.mnn` 及对应阈值配置（`RustPaddleOcr.java:68/335/805/817`）；档位池为「单 volatile pool + tier 字段，切档重建」不是多档常驻。OneOCR 使用 workspace 内 vendored patched oneocr-rs：绝对路径加载三件套、SNIPPINGTOOL/PHOTOS 双变体、RGBA 内存图输入、`max_recognition_line_count=1000`。
> - **QrTemplateComposer 运行时函数**（`sanitizeQrContent`、`escapeControlForDisplay`/`unescapeControlFromDisplay`）归属 `ol-core::qrtext`，P2（识别管线）即实现；工作台合成部分 P5。
> - **历史恢复 `getLatestResult`**（`OcrService.java:2114-2138`）：从最新 OcrLog 重建 OcrResult：template=null、score=0、candidates=[]、selectedSup 用 matchedData.sup 快照、fields/mtrlMatches/selectedQrcode 从 matchedData 反序列化、ocr/qrcode 原文取日志列；纳入 P2 与识别中心页。
> - **目录监控补偿**（notify 事件映射）：递归注册目录树（跳过归档子树）；新建目录 → 注册 + 补扫；overflow/错误 → 全量重扫；重命名按目标路径处理；200ms 防抖 + size/mtime 二次快照；存量扫描按 image_path 查库去重。
> - **ZBar 兜底（已裁决）**：不引入 zbar/BarLeader 原生依赖；二维兜底由 rxing 的 QR/DataMatrix 瓦片网格扫描覆盖，不补扫 SQ-Code 等专有格式；主扫/网格去重与结果点舍入差异见 P-35/P-47。
> - **小修正**：`getLatestResult` 的 selectedQrcode 在 OcrResult 携带（OcrMessage 无此字段，OcrMessage 16 字段）；物料反查返回「首个非空结果列表」的 `MtrlMatch` 列表；`pickBestTemplate` 入参 barcodes 已是 matrix-only；pending 扫码内容在 detected 已有 matrix 码时一律丢弃（以代码为准，源码注释陈旧）；`/ws/ocr` 连接即推最新，其余 WS 不推；预热（64×64 白图 + WARMUP QR）纳入 P2；打印别名与物料回填流程见 02 规格（交叉引用）。
> - **REST/WS 失败推送**：WS 订阅失败事件使用 `ApiResult.fail_with_data(OcrFailed=50003, errorMessage, OcrMessage)`，`data` 仍携带识别号/错误信息；HTTP `/api/ocr/recognize` 的普通识别失败仍返回 200 + `ApiResult.ok(OcrMessage)`（`errorMessage` 承载原因）。
> - **内部异常契约（2026-12-25）**：模板匹配入口的模板池读取（`find_enabled`）异常经 REST 返回 HTTP 500 + `code 50000` + 通用文案「服务器内部错误」，响应不泄露内部详情；异常仍先按原逻辑发布失败事件并尽力落 FAILED 日志（失败事件/FAILED 日志可携带内部错误文案）。物料反查（`resolve_mtrl_matches`）异常在管线内告警并按空结果继续，不上浮为内部异常。引擎识别失败、条码等待、落库失败、信号量中断等普通识别失败仍返回 HTTP 200；手工扫码入口（`recognizeQrcode` 对应的 UI 内部路径）仍把模板池读取异常折算为失败结果，未改返回类型。见 P-48。
> - **OneOCR Appx 负缓存（2026-12-25）**：`findNativeDir` 的 Appx 查询结果（含空结果）缓存到进程结束（对齐源 `computeIfAbsent`）；未安装时不会每次识别重跑 PowerShell（首次最长 10s），运行期安装 OneOCR 后需重启应用才能探测到；WindowsApps 枚举兜底不缓存。见 P-46。
> - **默认引擎（2026-12-31，用户决策）**：`ocr.engine.type` 缺省或非法值回退 `RUSTPADDLEOCR`（源默认 ONEOCR；差异登记 parity P-332）；`ocr.model.tier` 缺省仍为 `V6_SMALL`。系统配置页切换到 OneOCR 引擎或 OneOCR 档位时先探测原生文件，可用才允许选择。
> - **配置端口 Appx 感知**：P2 管线 `SystemConfigPort::one_ocr_available` 与系统配置页卡片 2 使用 `ol_ocr::engine::oneocr::is_available`（自带 Appx 查询与逐变体目录复制）；`SystemConfigService::is_ocr_engine_available` 保持 P1 只读语义（见 P-23/P-46）。
> - **归档移动语义**：同卷 `fs::rename`；跨卷复制后删除；目标已存在拒绝覆盖；Windows 路径比较大小写敏感（见 P-45）。
> - **识别日志排序**：P2 分页表仅 `printed_at` 可排序，源状态与审计列可排序（见 P-42，02 规格 B3）。
> - **测试门控**：纯算法用录制 blocks/barcodes fixture；真实 Paddle/OneOCR 测试 `#[ignore]` + env（`OL_PADDLE_MODEL_DIR`/`OL_ONEOCR_DIR`/`OL_OCR_TEST_IMAGE`），默认 CI 跳过，显式配置但资源缺失直接失败（见 P-52）。
> - **性能优化（2026-12-31）**：为降低用户感知耗时，引擎池改为容量 1 惰性创建并移除条码预热（白图识别保留一次）；条码扫描对齐源 Java 语义实现 5 个矩阵格式并行、共享预计算黑矩阵与零拷贝瓦片/灰度视图；启动期 SQLCipher 校验、WAL 与连接池复用单连接；两种引擎均复用管线解码的共享原图（工作台同样单次解码）。差异见 P-327～P-332。
> - **路径边界**：归档/子路径判断统一 `absolute` + 词法 `normalize` 后比较；已覆盖相对/绝对/`..`、归档目录等于或为监控根祖先等场景；Windows 大小写与符号链接差异登记 P-44/P-45。
> - **引擎测试**：纯算法用录制的 blocks/barcodes fixtures；真实模型/OneOCR 测试 env-gate 或 `#[ignore]`，本机无模型/无 Appx 时 skip。

> 根目录：`E:\projects\opti-label\src\main\java\com\bajins\optilabel\`。
> 重要更正：当前代码中**不存在** `tryMatch` / `fuzzyFallback`。规则匹配已收敛为「模板级正则主规则 + 精确捕获组替换 + escape 后处理」，`FuzzyTextMatcher` 仅用于粗筛/精识别锚点判定。`ocr.fuzzy.threshold` 配置仍存在但主管线未消费。

## 1. 识别管线精确步骤（OcrService）

**入口与并发**
- `recognize(String imagePath)` `@Transactional`：① `ocrNo=OcrNoGenerator.generate()`；② `recognizeGate.acquire()`（可中断 Semaphore，许可数 `RECOGNIZE_CONCURRENCY = max(1, max(Paddle.poolSize, OneOCR.poolSize)) = 3`）；中断则 `publishFailure(path,"","识别等待被中断",ocrNo)`；③ `doRecognize`；④ finally release。
- 线程池：`barcodeExecutor` 单线程守护 `ocr-barcode-worker`；`blockExecutor` 固定 3 线程守护 `ocr-block-worker`；`@PreDestroy shutdown()`。
- `warmUpAsync()`：CAS 仅一次，守护线程 `ocr-warmup` MIN_PRIORITY；`OcrWarmup.warmUp(engine,tier)`：池预热 + 64×64 白图识别 + 1400×800 画布贴 300×300 `"WARMUP"` QR 调 `QrCodeScanner.scanMatrix(canvas,null)`。

**doRecognize**
1. `effective = effectiveEngine()`：配置 null 或 RUSTPADDLEOCR → `(RUSTPADDLEOCR, getOcrModelTier())`；否则 `tier=getOcrModelTier(configured)`，`isOcrEngineAvailable` 为真则用配置引擎，否则抛 `OCR 引擎 {display}（{tier}）不可用，请在系统配置中切换引擎` 阻断识别（不回退 PaddleOCR）；`doRecognize` 捕获后直接 `publishFailure`（落 FAILED 日志并发布失败事件），不进入条码/OCR/匹配/成功落库流程。
2. `sharedImage`：源仅 `effective.engine==ONEOCR` 时 `ImageIO.read` 静默解码（失败 null），供条码与 OneOCR 复用；Paddle 不预解码。Rust 两种引擎均复用管线预解码的共享原图（解码失败回退文件入口），见性能优化说明。
3. **条码异步前置**：提交 `barcodeExecutor`：`sourceImage = sharedImage!=null?sharedImage:readImageQuietly(path)`；`detectBarcodes(path, sourceImage)` → `QrCodeScanner.scanMatrix(image,file)`，异常全吞返回空列表。
4. **OCR 主线程**：`recognizeImageBlocks(path,effective,sharedImage)`：Paddle → `RustPaddleOcr.recognizeFile(path,tier)`，过滤 null/blank text → `OcrTextBlock(text,x,y,width,height,confidence)`；OneOCR → `OneOcrEngine.recognizeImage(shared, variant)` 或 `recognizeFile`，过滤空行，`axisAlignedBounds()` 四舍五入，confidence=词置信度均值，无词为 0。`ocrText = blocks.text join "\n"`。
5. **OCR 失败路径**：catch(Exception) → log.error → `joinBarcodeQuietly(future)`（先 join）→ `publishFailure(path,"",e.getMessage(),ocrNo)`；条码结果丢弃。
6. **join 条码**：`future.get(barcodeJoinTimeoutSeconds=30, SECONDS)`；Interrupted→恢复标志返回 EMPTY；ExecutionException→EMPTY；Timeout→cancel(true) 返回 EMPTY。
7. **消费待用扫码**：`pendingScannedQrcode.getAndSet(null)`；pending 非空白且 detected 中无 matrix 码 → 返回单条 `Barcode("QR_CODE", pending, true, null)`；detected 已有 matrix 码 → 用 detected 并丢弃 pending；均消费即清空。`registerPendingScannedQrcode`：null/blank 忽略，否则 set。
8. `matchTemplates(ocrNo,path,ocrText,blocks,barcodes,barcodeScan.image())`。
9. **落库**：`OcrLog{ocrNo, imagePath, ocrResult=ocrText, qrcodeResult, status=isMatched()?SUCCESS:FAILED, matchedData=OcrResult.serialize(SupSnapshot(code,name)|null, fields, mtrlMatches, selectedQrcode)}`；成功后 `publishAfterCommit(OcrDoneEvent(log,result))`；落库异常 → `publishFailure(path, ocrText, "识别记录保存失败", ocrNo)`。

**结果三态**
- 成功：`errorMessage==null && template!=null`（`isMatched()`）。
- 未识别：`errorMessage==null && template==null`。
- 失败：`errorMessage!=null`（`isFailed()`）。
- `hasMatchedFieldValues()`：isMatched 且任一 FieldExtraction 的 ocrValue 或 qrcodeValue 非空白。
- 失败结果：`OcrResult(ocrNo, path, ocrText, null, null, 0.0, [],[],[],[],[],null,errorMessage)`；尝试 persist FAILED 记录并 `publishFailureAfterCommit`；persist 也失败 → `OcrDoneEvent(null,result)` 仅发事件。

**事件发布**：有事务：注册 TransactionSynchronization，afterCommit 发布；失败事件 afterCompletion 非 COMMITTED 时补发。无事务：立即同步发布。

**扫码入口 `recognizeQrcode(content, ocrText, imagePath)`** `@Transactional`：ocrNo 生成；`barcodes=[Barcode("QR_CODE", content, true, null)]`；`matchTemplates(ocrNo, path, ocrText, List.of(), barcodes)`；`!hasMatchedFieldValues()` → 直接返回（不落库不推事件）；否则 persist+publish；落库失败 → `publishFailure(path, ocrText, "识别记录保存失败", ocrNo)`。

**matchTemplates**
- `qrcodeBarcodes = matrixOnly(barcodes)`；`qrcodeItems` 仅 (type,content)；`qrcodeResult = serializeQrcodes(items)`（空→null，`[{"type","content"}]`）。
- `best = pickBestTemplate(path, ocrText, blocks, qrcodeBarcodes, sourceImage)`。
- best 非空：template/score/hits/fields/selectedQrcode；`candidates=rankSups(template.sups, ocrText)`；`selected=candidates.first()`。
- `mtrlMatches = template!=null ? resolveMtrlMatches(template, fields) : []`。
- 构造 OcrResult（13 组件：ocrNo,imagePath,ocrText,qrcodeResult,template,score,candidateSups,selectedSup,fieldExtractions,hitRules,mtrlMatches,selectedQrcode,errorMessage）。

**模板池加载**：`OcrLabelTplService.findEnabled()` 内存缓存 volatile，首次 FETCH JOIN 加载 enabled=true 模板+rules+sups+sup，ORDER BY priority ASC。

## 2. 两级漏斗模板打分

**常量**：`MIN_ANCHOR_LEN=2`；`PATTERN_CACHE` max 16384 无过期（非法正则不缓存）；`PREFILTER_THRESHOLD=0.5`；`PARALLEL_THRESHOLD=8`；`FULL_CONTENT_PATTERN="(?s:.*)"`。

**pickBestTemplate**
1. templates 空 → null。
2. **粗筛**：ocrText null/空 → candidates=空；否则 `prefilterCandidates`：`textGrams = FuzzyTextMatcher.nGrams(ocrText, 2)`（区分大小写）；逐模板 `templateMatchesAnyAnchor`：`ocrMatchRule` null/blank → **保留**（纯码轨模板）；`anchor = extractLiteralAnchor(matchRule)`；`anchor.length()<2` → 保留；`anchorGrams = nGrams(anchor,2)`；`nGramContainment(textGrams, anchorGrams) >= 0.5` 保留。
3. **空候选回退全量**：candidates.isEmpty()（含 ocrText 空）→ candidates = templates。
4. `labelBlocks = LabelBlockClusterer.cluster(blocks)`；`texts = labelTexts(path, labelBlocks, templates, sourceImage)`；`qrcodeItems = qrItemsOf(barcodes)`；`blockQrItems = qrItemsByBlock(labelBlocks, barcodes)`。
5. 并行：candidates.size()>8 用 parallelStream，否则 stream。
6. 资格过滤 `masterHitCount > 0`；归约 `beats`：masterHitCount 大者优先 → score 大者优先 → priorityOf(template)（null→0）小者优先。

**chooseTemplateCandidate**
- 先算全文 `full = scoreTemplate(template, ocrText, allQrItems)`。
- 遍历每个 labelBlock：`ts = scoreTemplate(template, texts[block], blockQrItems[block])`；仅 `ts.ocrMasterHit` 的块参与；取 score 最大，并列取 `block.area()`（width×height）大者。
- 有块候选 → `TemplateChoice(bestBlockScore, bestBlock)`；否则全文回退 `TemplateChoice(full, null)`。

**scoreTemplate**
- 净化策略：`sanitize = resolveQrContentSanitize(template.qrcodeContentSanitize)`；true 时 `effectiveQrItems = items.map(sanitizeQrItem)`，否则原列表。
- 文字轨：`ocrSel = selectOcr(template, ocrText)`；hit → masterHitCount++ 且 ocrMasterHit=true。
- 码轨：`qrSel = selectQrcode(template, effectiveQrItems)`；hit → masterHitCount++；`ts.selectedQrcode = qrSel.content()`。
- 规则遍历（rules 按 id ASC，即表格行序）：enabled==FALSE 跳过；对每条启用规则：
  - `qrcodeValue`：`qrcodeExpression` 非 blank → `extractQrcodeValue(qrExpr, qrSel, ruleEscape, field)`，null→`""`。
  - `ocrValue`：`extractOcrValue(rule, ocrSel, ruleEscape, field)`（无表达式或主规则未命中→`""`）。
  - 计分：ocrValue 非 blank → score++；qrcodeValue 非 blank → score++（每字段最多 2 分，double）。
  - 任一非 blank → hits.add(rule)；无论命中与否都 extractions.add(FieldExtraction(field, ocrValue, qrcodeValue))。
- 注意：`masterHitCount` = 文字主规则命中(0/1) + 码轨模式 A 命中(0/1)；模式 B 共识选定 hit=false 不计入 masterHitCount。

**标签块聚类（LabelBlockClusterer）**
- 行级并查集 O(n²)：相交(overlapX>0 && overlapY>0) 或 `verticalGap <= 1.2*h` 且 (`overlapX>0 || horizontalGap <= 1.5*h`)，h=min(heightA,heightB)。
- 块级迭代归并：行带：`minHeight>0 && minMedian>0 && maxMedian <= 4.0*minMedian && overlapY >= 0.6*minHeight && horizontalGap <= min(1.2*max(height), 5.5*maxMedian)`；列带：`minWidth>0 && minMedian>0 && maxMedian <= 2.0*minMedian && overlapX >= 0.6*minWidth && verticalGap <= 2.0*maxMedian`。medianHeight 为中位行高。块包围盒取并集，块文本=非空白行 `\n` 拼接，输出按首次出现顺序。

**块精识别（LabelRegionRecognizer）**
- 仅 imagePath!=null、块 width/height>0、`hasUsableAnchor(block, templates)` 的块精识别（matchRule 空白跳过；anchor<2 跳过；块文本 n-gram 对 anchor 包含系数 >=0.5 即真）。
- LabelRegionRecognizer：懒加载原图；守卫：宽/高<=0、原图 null、`block.width*height >= 0.5*imageArea` → null；裁剪四边外扩 `max(8, round(0.02*max(w,h)))` clamp；OneOCR → recognizeImage(crop, variant)；Paddle → getRGB 转 RGBA DirectByteBuffer recognizeRgba(buffer,w,h,tier)，非空行 `\n` 拼接；异常/空白 → null → 回退首遍块文本。
- 并行条件：`poolSize>1 && blocks.size()>1` 用 blockExecutor.invokeAll 保序装配；否则串行；中断/ExecutionException → 返回空映射（全部回退首遍）。
- 条码归块 `qrItemsByBlock`：有 bbox 的码：外接矩形中心点落在块包围盒按宽高 `max(1, 5%)` 扩边范围内 → 归该块；多块命中取面积最小者（并列先出现）；块外码不进入块通道；无 bbox 码（含手工扫码）对所有块可见，追加在各块位置码之后。

## 3. 规则匹配（精确正则）

**selectOcr**：`ocrMatchRule` blank → miss；ocrText null/空 → miss；`PATTERN_CACHE.get(rule, Pattern::compile)`（PatternSyntaxException → miss）；`m.find()` 首个命中 → `OcrSelection(m, true)`，否则 `(null,false)`。

**extractOcrValue**
- `ocrExpression` null/blank → `""`（无文字轨提取，纯码轨）。
- `ocrSel.matcher()==null` → `""`。
- `composed = RegexGroups.replaceGroupRefs(ocrExpression, matcher)`；返回 `EscapeExpressionProcessor.apply(composed.trim(), ruleEscape, targetField)`。
- 空表达式语义：表达式空白→空串；组合结果 trim 后可为空串；评分只统计非 blank。

**RegexGroups.replaceGroupRefs**
- Token 正则 `\$\$|\$(?:(\d+)|([A-Za-z][A-Za-z0-9]*))`：`$$`→字面 `$`；`$n`：parseInt 失败或 `n<0 || n>groupCount()` → `""`，否则 `m.group(n)`（null 组→`""`）；`$name`：`m.group(name)`，不存在→`""`。输出经 Matcher.quoteReplacement 转义。
- 另有 `replaceGroupRefs(expr, IntFunction<String>)` 版本（主管线未用）。

**RuleExpressionValidator**
- validatePattern：必填且可编译。
- validateOcrExpression：可空；非空时校验 `$n` 不超主规则组数、`$name` 存在、`$$` 豁免。
- validateEscape：可空；行 trim 以 `@date:` 开头计数 >1 → 错误「替换规则的 @date: 日期指令最多只能有一条」。
- validateQrcode：可空；多行→错误；三形态校验（无=>/双=> 左段引用主表 qrcodeMatchRule 分组并校验主表存在+可编译；单=> 左段正则可编译且右段引用不超左段组数；双=> 中间段可编译且右段不超中间段组数）。

## 4. 二维码选择与净化

- **轨道过滤**：`matrixOnly` 仅 `Barcode.matrix()==true` 进入二维码轨道与 qrcode_result。
- **净化策略**：`resolveQrContentSanitize(templateOverride)`：模板值非 null 覆盖，null 回退系统 `qrcode.content.sanitize`（默认 false）。sanitize=true 时对该模板的 qrItems 整体 map `sanitizeQrItem`（type 不变，content=`sanitizeQrContent`）；RAW 原样透传。选定与提取共用同一净化后内容。
- **sanitizeQrContent**：剥离 `isInvisibleFormatChar(cp)` 的码点：Tab(U+0009) 例外保留；ISO 控制 U+0000-001F、007F-009F；零宽 U+200B/200C/200D/2060/FEFF；方向 U+061C/200E/200F/202A-202E/2066-2069；U+2028/2029；U+2061-2064；U+FFF9-FFFB；变体选择符 U+FE00-FE0F、U+E0100-E01EF；软连字符 U+00AD。保留 NBSP、U+3000、Tab、U+2000-200A/202F/205F、全角、U+FFFD、组合附加符。null→`""`。
- **selectQrcode**
  - 模式 A（qrcodeMatchRule 非 blank）：编译缓存（非法→未选定）；按 items 顺序对 `item.content()` `m.find()`，首个命中 → `QrSelection(item.content(), m, true)`；全未命中 → `(null,null,false)`。
  - 模式 B（规则为空）：收集 `enabled!=FALSE && qrcodeExpression 非 blank` 的规则；无 → 未选定；逐码按顺序检查全部规则 `consensusRuleHits(expr, content)`（仅单 `=>` 单行形态：左段正则缓存编译 find；非法→false）；首个全命中 → `QrSelection(content, null, false)`（不计分）；否则未选定。
  - `isNotSingleArrowForm`：null→true；trim 含 `\n`/`\r`→true；单 `=>` 仅当 `first>=0 && first==lastIndexOf("=>")`。

## 5. qrcodeExpression 三形态解析

**运行时 `extractQrcodeValue(qrExpr, qrSel, ruleEscape, field)`**
- `qrSel.content()==null` → null；expr=qrExpr.trim()；含 `\n`/`\r` → null。
- `first=indexOf("=>")`；`singleArrow = first>=0 && first==lastIndexOf("=>")`；`!singleArrow && qrSel.matcher()==null` → null。
- `master = singleArrow ? fullContentMatcherOf(content) : qrSel.matcher()`（`FULL_CONTENT_PATTERN.matcher(content).find()`，group() 恒等于整段 content，含换行）。
- `extracted = extractQrValue(qrExpr, master)`；PatternSyntaxException → null；extracted==null → null；返回 `EscapeExpressionProcessor.apply(extracted.trim(), ruleEscape, field)`。

**纯函数 `extractQrValue(qrcodeExpression, masterMatcher)`**
- null→null；trim 后空/含换行→null。
- 无 `=>`（形态一）：masterMatcher==null→null；`replaceGroupRefs(expr, master)`。
- 单 `=>`（形态二）：masterMatcher==null→null；left=expr[0,first)，right=expr[last+2..)；左正则缓存编译，`p.matcher(masterMatcher.group())`；`!find()`→null；`replaceGroupRefs(right, m)`。
- 双及以上 `=>`（形态三）：masterMatcher==null→null；leftRef=expr[0,first)，middleRegex=expr[first+2,last)，right=expr[last+2..)；middleValue=replaceGroupRefs(leftRef, masterMatcher)；中间正则缓存编译对 middleValue find()，未命中→null；`replaceGroupRefs(right, m)`。

## 6. EscapeExpressionProcessor

- **入口 `apply(value, expression, targetField)`**：value==null → null；否则 `applyDateFormat(applyEscape(value, expression, field), expression, field)`（普通替换全部先执行，`@date:` 最后执行，与书写位置无关）。
- **applyEscape**：expression null/blank → value；`split("\\R")` 逐行 trim；空行跳过；`startsWith("@date:")` 跳过；找首个 `=>`，无则 warn 跳过；search=左段，replace=右段；`result = result.replaceAll(search, replace)`（Java 正则全局替换，replace 支持 `$n`，每行输入为上一行输出）；捕获 IllegalArgumentException|IndexOutOfBoundsException → warn 跳过该行。
- **applyDateFormat**：expression null/blank 或 value null/blank → value。收集指令体：行 trim 以 `@date:` 开头 → 去前缀后 trim，按行序。无指令 → value。
  1. 显式对按行序先试：body 空 → warn 跳过；不含 `=>` → 记录首条裸目标（firstBareTarget 仅第一条），continue；source=left.trim()，target=right.trim()；parsed=parseExplicitSource(value, source, field)；null → 下一对；formatDateTime(parsed, target, field) 非 null → 立即返回。
  2. 裸目标兜底：firstBareTarget!=null → autoDetectDateTime(value) 成功 → 用首条裸目标 formatDateTime，成功即返回。
  3. 全部落空：warn 并返回原值。
- **parseExplicitSource**：
  - sourceSpec 为 `epoch` 或 `epoch_ms`：isPureDigits(value) 不满足 → null；Long.parseLong；epochToDateTime(v, millis)=Instant→LocalDateTime.ofInstant(instant, ZoneId.systemDefault())；异常→null。
  - 其他按 java.time 格式串：formatterOf(sourceSpec, field)（缓存 256 条、access 后 1h 过期；含未加引号小写 `w` → buildWeekFormatter，否则 DateTimeFormatter.ofPattern；异常→warn 返回 null）。parseAndNormalize(fmt, value)；非 null 或 `!isTimeSuffixSplitApplicable(sourceSpec, value)` 返回 parsed；否则 parseDateWithTimeSuffix(value, part -> parseAndNormalize(fmt, part))。
- **时间后缀拆分**：isTimeSuffixSplitApplicable = value 含 `' '` 且 `!hasTimeLetters(pattern)`（未加引号字符属于 `HKhkmsSAaNn` 即含时间字母；引号段跳过）。parseDateWithTimeSuffix：首个空格 index>0；datePart/timePart trim 均非空；date=dateParser(datePart)；time=parseTimeSuffix 用 TIME_SUFFIX_FORMATTER（`H[:m[:s[(. | :) 1-3位毫秒]]]`，`.` 与 `:` 两种毫秒分隔均接受）；返回 date.toLocalDate().atTime(time)。
- **autoDetectDateTime**：
  - isPureDigits 位数分流：13→epoch ms；10→epoch s；14→yyyyMMddHHmmss；12→yyyyMMddHHmm；6→依次 yyMMdd → yyyyMM → yyyyww（ISO 周）；8→yyyyMMdd；4→依次 yyMM → yyww；其他位数→null。
  - 非纯数字：按 AUTO_DETECT_FORMATTERS 顺序遍历 parseAndNormalize，首个成功返回。
  - 全 miss：parseDateWithTimeSuffix(value, autoDetectDateTime)。
- **AUTO_DETECT_PATTERN_LIST（28 条，逐条顺序）**：
  `yyyy-M-d H:m:s[.S]`, `yyyy/M/d H:m:s[.S]`, `yyyy-M-d'T'H:m:s[.S]`, `yyyy-M-d H:m`, `yyyy/M/d H:m`, `yyyy-M-d`, `yyyy/M/d`, `yy-M-d`, `yy/M/d`, `d/M/yyyy`, `d-M-yyyy`, `M/d/yyyy`, `d.M.yyyy`, `yyyy.M.d`, `yy.M.d`, `y年M月d日`, `yyyy-M`, `yy-M`, `yyyy/M`, `yy/M`, `yyyy.M`, `yy.M`, `yyyy-w`, `yy-w`, `yyyy/w`, `yy/w`, `yyyy.w`, `yy.w`。
  `[.S]` 经 withOptionalMillis：appendPattern(去尾标) + 可选 appendFraction(MILLI_OF_SECOND,1,3,true)。含未加引号 `w` 的模式经 buildWeekFormatter：`yyyy`→WEEK_BASED_YEAR 宽 4；`yy`→WEEK_BASED_YEAR reduced 2..2 base 2000；`ww`→ISO weekOfWeekBasedYear 宽 2；`w`→变宽 1..2 NOT_NEGATIVE；其他 ASCII 字母抛异常；引号字面量支持 `''` 转义、未闭合抛错；其他字符按字面量。
- **normalizeDateTime**：支持 HOUR_OF_DAY → LocalDateTime.from；支持 DAY_OF_MONTH → LocalDate.from.atStartOfDay()；支持 YEAR+MONTH_OF_YEAR → YearMonth.from.atDay(1).atStartOfDay()；支持 WEEK_BASED_YEAR + ISO weekOfWeekBasedYear → normalizeWeekDate.atStartOfDay()；否则 LocalDate.from.atStartOfDay()。
- **normalizeWeekDate**：`monday = LocalDate.of(weekYear,1,4).with(ISO dayOfWeek,1).plusWeeks(week-1)`；若 monday.WEEK_BASED_YEAR != weekYear 抛异常。
- **formatDateTime**：formatterOf(target)（null→null）；dateTime.format(fmt)；DateTimeException → null。
- **校验**：RuleExpressionValidator.validateEscape 限 `@date:` 最多 1 条；运行时宽松兼容多条。

## 7. FuzzyTextMatcher 全部公开算法

- `DEFAULT_NGRAM_N = 2`。全部方法 null 安全。
- `levenshteinDistance(s1,s2,ignoreCase=false)`：null→""；ignoreCase 用 Locale.ROOT lower；相等→0；滚动数组 O(min(n,m))；插入/删除/替换代价 1。
- `levenshteinSimilarity`：maxLen==0 → 1.0；否则 1 - dist/maxLen。
- `nGrams(text,n,ignoreCase=false)`：返回 LinkedHashSet；null 或 n<=0 → 空集；len<n → 整体作为单 gram（非空）；否则滑窗子串。
- `nGramSimilarity(a,b,n=2,ignoreCase=false)`：Jaccard |∩|/|∪|；双空 1.0；一空 0.0。
- `findAnchors(text, anchors, threshold)` / `findFirstAnchor(text, anchor, threshold)`。
- `bestSpot`：threshold>=1.0 → indexOf 精确，命中 AnchorSpot(idx,idx+alen,1.0)，否则 null；anchorGrams 空→null；alen>tlen → jaccard >= threshold 则 AnchorSpot(0,tlen,sim)；否则滑窗 delta=max(1,alen/4)，minWin=max(1,alen-delta)，maxWin=min(tlen,alen+delta)，win∈[minWin,maxWin]、start∈[0,tlen-win]，sim=jaccard(anchorGrams, nGrams(text.substring(start,start+win)))；sim>=threshold && (best==null||sim>best.sim) 更新；sim>=1.0 立即返回。
- `extractAfterAnchor(text, anchor, maxLen, threshold)`：定位后 extractValue(text, spot.end, maxLen)：跳过前缀分隔符（空白、`:`、`：`）；取连续非空白 token；maxLen>0 截断；trim；空→null。
- `extractNearAnchor(text, anchor, windowBefore, windowAfter, threshold)`：`[max(0,start-max(0,before)), min(len,end+max(0,after)))` substring trim。
- `heuristicScore(text, terms)`；`containsAll`；`containsAny`；`containsAllFuzzy`；`nGramContainment(text, anchor, n=2, ignoreCase=false)` / `(Set textGrams, Set anchorGrams)`：**非对称包含系数** `|anchorGrams∩textGrams| / |anchorGrams|`；任一空集→0.0。
- 值对象：`AnchorSpot(start,end,similarity)` 构造钳制；`HeuristicTerm(keyword,weight,threshold)`。

## 8. 供应商排序、物料反查、识别号

- **rankSups(supRels, ocrText)**：空→[]；textLower=lower(ROOT)；idHit = identifier 非 blank 且 textLower.contains(identifier.toLowerCase)；featHit = featureRule 非 blank 且正则编译 find(ocrText)；稳定排序：idHit?0:1 → featHit?0:1 → rel.priority（null→MAX）升序；过滤 sup.enabled==TRUE，返回全部候选；首项自动选定。排序用**整图 OCR 全文**。
- **resolveMtrlMatches(template, fields)**：收集 targetField=="sup_mtrl_code" 候选值（LinkedHashSet：先 qrcodeValue 非 blank，再 ocrValue 非 blank）；空→[]；supCodes=template.sups 中 sup.enabled==TRUE 且 code 非 blank（LinkedHashSet）；空→[]；按候选顺序调用 findMtrlBySupCodesAndSupMtrlCode(supCodes, code)，首个非空结果 → MtrlMatch(supCode, supMtrlCode, mtrlCode)；异常→warn 返回 []。
- **OcrNoGenerator**：`"OCR-" + yyyyMMddHHmmss + "-" + "%04x"`（4 位小写十六进制左补零，ThreadLocalRandom 0..65535）。

## 9. 目录监控

- 常量：DEBOUNCE_DELAY_MS=200；IMAGE_EXTS={png,jpg,jpeg,bmp,webp,tiff,tif}。
- **startWatching**：path null/blank 或非目录→warn return；先 stopWatching；新建 WatchService + registerTree（IOException→RuntimeException）；新建单线程 ScheduledExecutor `ocr-recognize-worker`（daemon）；watching=true；线程 `folder-watch` 跑 eventLoop(dir)；scanExecutor（单线程 `folder-watch-scan`）提交 scanTree(dir)。
- **registerTree**：根目录 register(ENTRY_CREATE, ENTRY_MODIFY)；walkFileTree 子目录跳过 isArchivedPath 子树；子目录注册失败 warn 继续。
- **eventLoop**：take()；OVERFLOW → warn + scanTree(root)；dir==null 丢弃；fullPath=dir.resolve(context)；ENTRY_CREATE && isDirectory → 若 archived 跳过，否则 registerTree + scanTree，continue；其余 scheduleProcess(fullPath)；!key.reset() → 移除 key，若 root.equals(key.watchable()) 退出。ClosedWatchServiceException 正常退出；InterruptedException 恢复标志 warn；RuntimeException 仅 watching 时 error。
- **scanTree**：walk 跳过 archived 子树；普通图片文件 → existsByImagePath(绝对路径)（DB 异常保守按未识别）；未识别 → scheduleProcess(file)。增量事件不去重。
- **scheduleProcess**：!watching/非图片/isArchivedPath → return；key=path.toAbsolutePath().toString()；scheduleAt(key,path,stampOf(path))。
- **scheduleAt**：pendingTasks.compute(key, ...) 取消旧 future（cancel(false)）并 exec.schedule(onDebounceDue, 200ms)；RejectedExecutionException 静默。
- **onDebounceDue**：!watching return；current=stampOf(path)（size + lastModifiedTime millis）；current!=null && !current.equals(stamp) → scheduleAt 再等 200ms；否则 pendingTasks.remove(key) → processNewImage(key)。
- **processNewImage**：!Files.isRegularFile return；finalPath=imageService.archiveIfEnabled(imagePath)；ocrService.recognize(finalPath)；失败/未匹配仅日志；catch Exception → publishFailure(imagePath,"",e.getMessage())。
- **stopWatching**：watching=false；cancel 所有 pending 并 clear；close watchService；keyDirs.clear；join watchThread 2000ms；executor.shutdown + awaitTermination 5s 否则 shutdownNow；executor=null。
- **归档规则（OcrImageService）**：
  - archiveIfEnabled(imagePath)：null/blank 原样返回；非普通文件返回原入参；!isArchiveEnabled() 返回原入参；archiveDir=resolveArchiveDir() null → warn 原入参；source.getParent().equals(archiveDir) → 返回 source.toAbsolutePath()；否则 createDirectories + resolveUnique(archiveDir.resolve(fileName)) + Files.move → 返回 target 绝对路径；IOException → error 返回 source.toAbsolutePath()。
  - resolveArchiveDir()：配置 `watch.archive.directory` 非 blank：Path.of（InvalidPathException→warn null）；相对路径基于配置的 watch_directory 解析（watchDir 空→null）；绝对路径原样；未配置 → watchDir/ocred_images；watchDir 空→null。
  - 冲突命名：`base_i.ext`，i=1..999，首个不存在；无扩展名 base=全名 ext=""。
  - isArchivedPath(path)：archiveDir null→false；archive 绝对 normalize；若 watchDir 绝对 normalize 以 archive 为前缀（归档目录等于或为监控根祖先）→false；否则 path.toAbsolutePath().normalize().startsWith(archive)。
- **FolderWatchStarter**：autoStartIfNeeded：watch.enabled false / 目录空 / 非目录 → true 不启动；checkOcrDataReady 失败（启用模板空或启用供应商空，弹警告）→ false；已 watching → true；启动异常弹「监控启动失败」返回 false。

## 10. 图片服务与 REST/WS 返回形态

- **loadByOcrNo**：ocrNo null/blank → BusinessException(BAD_REQUEST,"识别号不能为空")；findByOcrNo 无 → NOT_FOUND("识别号不存在: "+ocrNo)；resolveBytes null → NOT_FOUND("识别号 "+ocrNo+" 对应图片不存在或已被清理")；返回 LoadedImage(ocrNo, mediaTypeOf(imagePath), bytes)。
- **resolveBytes**：先原路径 Files.readAllBytes（非 regular/异常→null）；再 resolveArchiveDir().resolve(fileName) 同名回退；否则 null。
- **mediaTypeOf**：png→image/png, jpg/jpeg→image/jpeg, gif→image/gif, bmp→image/bmp, webp→image/webp, tif/tiff→image/tiff；否则 application/octet-stream。
- **REST**：
  - `POST /api/ocr/recognize`：body `{"imagePath":...}` → archiveIfEnabled → recognize → findByOcrNo(result.ocrNo) → ApiResult.ok(OcrMessage.from(log,result))。普通识别失败（引擎/条码/落库等）仍 200；模板池读取（`find_enabled`）异常 → HTTP 500 + `code 50000` + 「服务器内部错误」，详情仅写日志，失败事件/FAILED 日志仍按原逻辑发布（P-48）；物料反查异常在管线内告警并按空结果继续。
  - `GET /api/ocr/latest`：findFirstByOrderByIdDesc → OcrMessage.from(log)；无记录 ApiResult.ok(null)。
  - `GET /api/ocr/images/{ocrNo}?type=`：ImageFormat.from(type)（null/blank→base64；别名 base64/blob/arraybuffer/array-buffer/arraybufferview/array-buffer-view/uint8array，非法→BAD_REQUEST 400）；二进制 → 200 原始字节，Content-Type: mediaType，Content-Disposition: inline; filename="<ocrNo><ext>"（jpeg→.jpg，octet-stream→.bin，其余取子类型）；base64 → ApiResult.ok(ImagePayload{ocrNo, format:"base64", mediaType, imageBase64})。
- **WS `/ws/ocr`**：订阅 OcrDoneEvent 广播：`OcrMessage.toApiResult`：result.isFailed() → `ApiResult.fail_with_data(OCR_FAILED, errorMessage, message)`；否则 `ApiResult.ok(message)`。推送经单虚拟线程执行器，队列 128，DiscardOldestPolicy。连接即发最新：sendLatestToSession；客户端文本帧 `{"action":"latest"}` → 单发最新；`{"action":"image","ocrNo":"...","type":"..."}` → loadByOcrNo，二进制发原始字节二进制帧，base64 发文本帧 ApiResult.ok(ImagePayload)；错误一律文本帧 ApiResult.fail；其他异常 INTERNAL_ERROR。非 JSON/无 action/未知 action 静默忽略。
- **OcrMessage 字段**（NON_NULL）：logId, ocrNo, imagePath, status, matched, score, templateCode, templateName, selectedSupCode, selectedSupName, candidateSups[{code,name}], fieldExtractions[{targetField,ocrValue,qrcodeValue}], ocrText, qrcodeResult, mtrlMatches[{supCode,supMtrlCode,mtrlCode}], errorMessage。历史恢复：matched = status==SUCCESS，score/template/errorMessage=null，candidateSups=[]，selectedSup 由 matchedData.sup 快照恢复，fields/mtrlMatches/selectedQrcode 反序列化。matchedData JSON：`{"sup":{"code","name"}|null,"fields":[...],"mtrlMatches":[...],"selectedQrcode":"..."}`；兼容旧格式顶层数组。

## 11. OCR 引擎

- **OcrEngineType**：`RUSTPADDLEOCR("PaddleOCR", [V6_TINY,V6_SMALL,V6_MEDIUM], default V6_SMALL)`；`ONEOCR("OneOCR", [SNIPPINGTOOL,PHOTOS], default SNIPPINGTOOL)`；DEFAULT = RUSTPADDLEOCR（2026-12-31 用户决策，见审核修订）。fromKey：null/blank/非法 → DEFAULT；trim+upper。ModelTier.fromKey：null/blank/非法 → DEFAULT=V6_SMALL。
- **可用性**：Paddle → supportedTiers.contains(tier)；OneOCR → OneOcrEngine.findNativeDir(variant).isPresent()；V6_* 对 OneOCR 恒 false。
- **档位解析**：读 `ocr.model.tier` → fromKey → 不在目标引擎支持集则回退引擎 defaultTier。
- **配置切换**：setOcrEngineType/setOcrModelTier 生效值变化时销毁两个引擎池。
- **RustPaddleOcr**：
  - 路径：`data\paddleocr\models`；`PP-LCNet_x1_0_doc_ori.mnn`；DEFAULT_TIER=V6_SMALL。
  - 档位三件套：V6_TINY=PP-OCRv6_tiny_det.mnn/PP-OCRv6_tiny_rec.mnn/ppocr_keys_v6_tiny.txt；V6_SMALL=*_small_*；V6_MEDIUM=*_medium_*。另有 V5_MOBILE、V4 未暴露到配置层。
  - 池：POOL_SIZE=3；每档位一个 volatile 池；poolFor 同档位无锁快路径，切档加锁创建新池 3 实例→发布→旧池 retire（空闲立即销毁，借出归还时销毁）；withEngine 遇 PoolRetiredException 重取当前池重试一次；destroyPool；warmUpPool；shutdown hook。Engine 方法 synchronized。
  - Config.defaultConf()：backend CPU, precision NORMAL, detMaxSideLen 960, threadCount 4, detBoxThreshold 0.5, detScoreThreshold 0.3, recMinScore 0.3, minResultConfidence 0.5, enableParallel true。fast() LOW/640；gpu()。
  - 原生库：paddleocr-windows-x64.dll，优先 data/paddleocr/，缺失从 classpath 提取临时文件 deleteOnExit；仅 Windows。
  - Result(text, confidence, x, y, width, height)。
- **OneOcrEngine**：
  - 常量：MODEL_KEY=`kj)TGtrK>f]b[Piow.gU+nC@s""""""4`；MAX_RECOGNITION_LINE_COUNT=1000；REQUIRED_FILES=[oneocr.dll, oneocr.onemodel, onnxruntime.dll]；POOL_SIZE=3。
  - Variant：SNIPPING_TOOL("SnippingTool","*ScreenSketch*")，installCandidates=[install/SnippingTool, install]；PHOTOS("Photos","*Microsoft.Windows.Photos*")，installCandidates=[install, install/Photos]。
  - findNativeDir(variant)：非 Windows→empty；顺序 data/oneocr/<variantDir> → Appx 安装目录（PowerShell `(Get-AppxPackage <pattern>).InstallLocation`，10s 超时）→ C:\Program Files\WindowsApps 枚举（名称倒序）；三件套齐全才算命中；WindowsApps 来源复制到 data/oneocr/<runtimeName>（大小一致跳过）后加载。Appx 查询结果（含空结果）缓存到进程结束，运行期安装组件后需重启应用；WindowsApps 枚举兜底不缓存（P-46）。
  - 池：POOLS Map<Variant, EnginePool>，每变体 3 实例；poolFor/borrow 重试一次；destroyPools；warmUpPool；poolSize=3；recognizeFile(Path,variant)、recognizeImage(BufferedImage,variant)。结果 OcrResult(text, textAngle, lines)；Line(text, boundingBox, words)；Word(text, confidence, boundingBox)；BoundingBox 四边形（axisAlignedBounds() 压平轴对齐矩形）；Rectangle(x,y,width,height)。

## 12. 条码扫描

- **门面**：`ENGINE = Engine.ZXING`（**代码实际值为 ZXING**；注释称默认 BarLeader 与代码不一致）。scan(File) 全格式 / scanMatrix(File) / scanMatrix(BufferedImage, File)。
- **主扫**：ZXING → ZXingMultiQrReader.detectMatrix/detect；BARLEADER → BarleaderMultiQrReader。
- **兜底**：finishScan：主扫结果含任一 matrix==true → 立即返回主扫（不调 ZBar）；否则 ZBar `Options.of(SymbolType.QRCODE, SymbolType.SQCODE)` 扫描，仅并入 isMatrix() 条目（主扫结果在前，ZBar 在后）；RuntimeException|LinkageError → warn 返回主扫结果。
- **结果结构 Barcode(type, content, matrix, bbox)**：主扫 type=format.name()（null→"UNKNOWN"），content=text（null→""），bbox 由 resultPoints 计算轴对齐外接矩形（left=round(minX), top=round(minY), width=round(maxX)-left, height=round(maxY)-top；无点→null）；ZBar type=typeName，bbox 由 locationPolygon 计算。
- **ZXingMultiQrReader**：
  - MATRIX_FORMATS 顺序 [QR_CODE, DATA_MATRIX, PDF_417, AZTEC, MAXICODE]；DEFAULT_FORMATS = QR_CODE, PDF_417, DATA_MATRIX, CODE_128, CODE_39, CODE_93, EAN_13, EAN_8, ITF, CODABAR, UPC_A, UPC_E；DEFAULT_OPTIONS=(formats, tryHarder=true, scale=1)；matrixOnly() 5 个二维格式。
  - SCAN_EXECUTOR ForkJoinPool 并行度 max(2, min(8, cores/2))，asyncMode=true。
  - detectMatrix：toGray → BinaryBitmap(HybridBinarizer) 预热 getBlackMatrix；按 MATRIX_FORMATS 各提交任务；按格式顺序 futures.get(i).get() 汇总（单格式异常 warn 跳过；中断取消剩余）。
  - scanFormat：decodeMultipleForFormat（GenericMultipleBarcodeReader(new MultiFormatReader())，hints POSSIBLE_FORMATS={format} + TRY_HARDER=true）→ 空且 format∈{QR_CODE, DATA_MATRIX} → gridScanMatrix。
  - 瓦片策略 gridScanMatrix：① gridScanAt(gray, 700, 350, div=1)；② 若空：pixels<=4,000,000（小图）→ upscale∈{2,3}，pixels*up^2 > 16,000,000 跳过，gridScanAt(scaleImage(gray,up), tile=400, step=100, div=up)，命中即返回；pixels>4MP（大图）→ gridScanAt(gray, 400, 100, 1)。gridScanAt：div==1 && width<=tile && height<=tile → 空；y+=step, x+=step；w=min(tile,width-x), h=min(tile,height-y)；w<100||h<100 跳过；子图并行解码；translateResult 坐标 (p+offset)/div；按提交顺序合并，HashSet<String> seenTexts 按文本去重。放大 scaleImage 双三次插值。
  - scan（全格式）：scaleImage → toGray → 逐 format 独立 multi 扫描合并（跨格式不额外去重）。
- **ZBarMultiQrReader**：DEFAULT_TYPES={EAN13,EAN8,UPCA,UPCE,CODE128,CODE39,QRCODE}；转 Y800 单通道灰度；逐 type enable；scanImage 得 Symbol 拷贝 record（typeName/category/data/quality/locationPolygon）。categorizeBarcodeType："QR-Code","SQ-Code","PDF417" → matrix；其余一维。isMatrix() = category=="二维码"。
- **BarleaderMultiQrReader**：READER=BarcodeReader.parallel()；默认 12 格式；MATRIX_FORMATS 5 个；DEFAULT_TIME_BUDGET_MILLIS=4000；detect：scaleImage → READER.read → toZxingFormat（Micro QR/rMQR→QR_CODE，MicroPDF417→PDF_417，DATABAR→RSS_14；TELEPEN/DX_FILM_EDGE/ROYAL_MAIL/JAPAN_POST→null 丢弃）→ seenTexts 按文本去重 → corners 除以 scale 回映。
- **去重总则**：Barleader 按文本去重；ZXing 网格按文本去重；ZBar 仅在主扫无二维码时并入且只并二维；主扫跨格式不重复。

**Rust 版（rxing）实现判定**：用 rxing 承担 ZXing 角色（逐格式独立扫描 + 瓦片/放大策略复刻）；ZBar 二维兜底语义可用 rxing 的 QR 多码检测/网格扫描覆盖，不再引入 ZBar 原生库；BarLeader 主扫不再引入（原代码 ENGINE 实际为 ZXING）。差异记录到 `docs/parity/`。

## 13. 识别日志

- OcrLog 字段：ocr_no(32)、image_path(500)、ocr_result TEXT、qrcode_result TEXT、matched_data TEXT、status enum STRING(10)（SUCCESS/FAILED）、printed_at（null=未打印）+ 审计字段。
- **findAll(PageQuery)**：filters：status（LogStatus，缺省不过滤）、ocrNoMode（OcrNoMatchMode，缺省 ALL）、ocrNo（String，非 blank 才生效，trim）。rawOcrNo==null && status==null → 无 Specification。否则：rawOcrNo!=null && mode!=ALL → 识别号谓词；status!=null → status=；AND。
- **识别号谓词**：ocrNo=lower；MULTIPLE：split("[,，]") → trim → 过滤空 → lower → IN；空列表→无匹配。CONTAINS：LIKE '%kw%'；STARTS_WITH：LIKE 'kw%'；EXACT/default：= kw；ALL：无谓词。
- delete(ids)；markPrinted(ocrNo)：null/blank→return；`UPDATE ocr_log SET printed_at=:now WHERE ocr_no=:ocrNo AND printed_at IS NULL`；异常 catch warn 吞掉。幂等。

## 14. 配置键清单及默认值

| 键 | 默认/解析 |
|---|---|
| `ocr.engine.type` | null/非法→ONEOCR；值 RUSTPADDLEOCR/ONEOCR |
| `ocr.model.tier` | null/非法→V6_SMALL；再按引擎支持集校验否则引擎 defaultTier（Paddle V6_SMALL / OneOCR SNIPPINGTOOL） |
| `watch.enabled` | 默认 false |
| `watch_directory` | 未配置 null |
| `watch.archive.enabled` | 默认 false |
| `watch.archive.directory` | 未配置 null → `<watch_directory>/ocred_images`；相对路径相对 watch_directory |
| `qrcode.content.sanitize` | 默认 false（RAW） |
| `ocr.fuzzy.threshold` | 空/非法→0.6；clamp[0,1]；主管线未使用 |
| `label.template.storage.dir` | 空→`./data/label-templates` |
| `default_printer_id` / `default_template_id` | 未配置 null |
| `window.close.action` | 未配置 null（首次询问） |
| 模板级 `qrcode_content_sanitize` | null=跟随系统；true/false 覆盖 |

**其他关键常量**：barcodeJoinTimeoutSeconds=30；DEBOUNCE_DELAY_MS=200；PREFILTER_THRESHOLD=0.5；PARALLEL_THRESHOLD=8；MIN_ANCHOR_LEN=2；PATTERN_CACHE_MAX_SIZE=16384；RECOGNIZE_CONCURRENCY=3；POOL_SIZE=3；LabelRegionRecognizer.MAX_AREA_RATIO=0.5, MARGIN_RATIO=0.02, MIN_MARGIN_PX=8；EscapeExpressionProcessor.FORMATTER_CACHE_MAX_SIZE=256, expireAfterAccess=1h；Barleader DEFAULT_TIME_BUDGET_MILLIS=4000；QrCodeScanner.ENGINE=ZXING；SCANNED_QRCODE_TYPE="QR_CODE"。
