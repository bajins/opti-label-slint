# 设计审核报告 — OCR 识别域（子 Agent 独立审核）

> 只读审核。路径约定：源码根 `E:\projects\opti-label\src\main\java\com\bajins\optilabel\`；规格 `docs/specs/04-ocr-pipeline.md`（简称 04）；设计 `docs/superpowers/specs/2026-12-19-opti-label-rust-slint-design.md`。

## 0. 关键断言核对（通过）

- 不存在 `tryMatch` / `fuzzyFallback`：全 `src/` grep 0 命中；`FuzzyTextMatcher` 仅被 OcrService 用于粗筛与块锚点（`OcrService.java:1324/1338/1467/1499`），与 04:4 一致。
- `QrCodeScanner.ENGINE=ZXING`：`util/barcode/QrCodeScanner.java:48`；同文件 :55 Javadoc 仍称 BarLeader，04 已正确指出。
- 默认引擎 ONEOCR：`model/enums/OcrEngineType.java:33`；`OcrService.java:319-332` 的 null/RUSTPADDLEOCR 分支与 ONEOCR 不可用回退 Paddle V6_SMALL 均一致。
- 30 天试用与本域无关。
- 其余 A 项（两级漏斗、聚类、三形态、escape、Fuzzy、排序/反查、归档、日志筛选）逐条对照基本吻合，差异见下。

## Blocker

- **B1 [A/B] Java 正则方言与 `replaceAll` 语义没有兼容方案。** 04 依赖 Java `Pattern`/`replaceAll`（`OcrService.java:1618/1705/2224`；`EscapeExpressionProcessor.java:284`）。Rust `regex` 不支持 lookaround/backref，Java 的 `\d`/`\w` 默认 ASCII 而 Rust 默认 Unicode，PCRE 扩展（`\Q\E`、`\R` 等）不等价；替换段 `$1x` 在 Java 是"组 1 + x"且组不存在抛异常，Rust 会按命名组 `1x` 静默空串。源测试 `EscapeExpressionProcessorTest.java:113-114` 依赖"非法反向引用跳过该行"。模板规则与 escape 是存量用户数据。**建议**：选 PCRE2（或 fancy-regex + 自研 Java 兼容替换器）作为兼容层，用源测试语料做差分；不支持的语法必须在保存时显式报错，禁止静默降级。
- **B2 [B] Java 字符串原语未定义：trim/isBlank/码元。** `OcrService.java:1579/1582` 用 `isBlank` 决定计分，:1659/:1858 用 `trim`；`FuzzyTextMatcher.java:195/286` 用 UTF-16 `charAt/substring`，:741 用 `Character.isWhitespace`。04 明确净化后保留 NBSP/U+3000，但 Rust `trim()/is_whitespace()` 会把 NBSP、全角空格当空白；Java `trim()` 不剥、`isBlank()` 也不把 NBSP 判为空白。n-gram 若按 Rust char 而非 UTF-16 码元，对补充平面字符也会不同。**建议**：实现显式 `java_trim`/`java_is_blank`/`java_is_whitespace`，n-gram 与偏移按 UTF-16 码元，补 NBSP、全角空格、非 BMP 用例。

## Major

- **M1 [A/C] 并发模型自相矛盾。** 设计写"OCR 识别 worker 单线程串行（Paddle 引擎全局锁语义）"，另处写"识别信号量 3 / 3 实例池"；源码 `OcrService.java:165/178/183/1272` 明确 3 并发识别 + 3 线程块精识别。**建议**统一为"3 permits + 3 引擎 + 3 块任务"，并明确 tokio `spawn_blocking` 或专用 OCR 线程。
- **M2 [B] ocr-rs/oneocr-rs 的 Send/Sync、阻塞与注销未设计。** 源码识别方法 `synchronized`（`RustPaddleOcr.java:827`），`OneOcrEngine.java:124` 每实例独占。Rust FFI 引擎常为 `!Send` 且调用阻塞；需在 P0 验证两个 crate 的线程模型，设计专用线程/线程本地池、借用超时与取消（源码 30s join 语义），配置切换时安全 retire。
- **M3 [B] OneOCR 变体加载与 oneocr-rs 不匹配，需 P0 验证。** 设计要求 `data/oneocr/<SNIPPINGTOOL|PHOTOS>` 与双变体池；源码 `OneOcrEngine.java:102-104` 要求同目录三件套，:1253-1295 两变体来自不同 Appx。oneocr-rs 当前文档版默认从"可执行文件同目录"加载三件套，无变体 API；否则无法在同一进程安全加载两套同名 DLL。另 oneocr-rs 默认 `max_recognition_line_count=100`，源码为 1000，必须显式设置。**建议** P0 spike；失败则改设计。
- **M4 [B] java.time 格式串到 chrono/time 的翻译缺失。** 04 要求 28 条自动模式、任意 `@date:` 源/目标模式、ISO 周、`yy` 2000-2099、可选 `.S`、时间后缀 `.`/`:` 毫秒、epoch 系统时区。chrono/time 的模式字母、宽度/宽松度、`%y` 世纪窗口、周历、DST 不确定性均不同。**建议**自研 Java 模式解析器/显式字段构建，以源测试 24 格式 + 周/epoch Golden 差分，固定测试时区。
- **M5 [C] notify 未覆盖源码的目录监控补偿逻辑。** 设计只写"创建/修改 → 200ms 防抖 → 稳定快照 → 归档 → 串行识别"；源码 `FolderWatchService.java:183` 递归注册、:220 OVERFLOW 全量重扫、:243 新目录注册+补扫、:287 存量按 image_path 去重、:343 归档子树过滤、:393 二次快照。**建议**明确事件映射、目录创建补扫、overflow/错误重扫、归档过滤、重命名处理。
- **M6 [C/E] 从图生成工作台不可实施且类名错误。** 设计一行"移植 WorkbenchModel、QrTemplateComposer、RegexComposer、DynamicRangeReverter、ValueTier"；源码无 `DynamicRangeReverter`（实际 `util/regex/IgnoredRangeReverter.java:34`），且遗漏 `ConfirmCollector`、`FoldedRange`、`SegmentComposeSupport`；`WorkbenchModel.java` 1877 行，测试多为 JavaFX probe。**建议**新增 rulegen 规格，以纯算法 Golden 替代 FX probe。
- **M7 [C/E] QrTemplateComposer 的运行时依赖被错放到 P5。** `OcrService.java:1674` 每次打分都调用 `QrTemplateComposer.sanitizeQrContent`（`QrTemplateComposer.java:449`），识别中心/日志还要 escape/unescape（`OcrMatchView.java:561-568/1043`；`OcrLogView.java:346`）。**建议** sanitize/display escape 下沉到 P1 共享模块，工作台合成部分留 P5。
- **M8 [C/E] 历史恢复 `getLatestResult` 未进入规格。** `OcrService.java:2114-2138` 从最新 OcrLog 重建：template=null、score=0、candidates=[]、selectedSup 用 matchedData.sup、fields/mtrlMatches/selectedQrcode 反序列化；UI 在 `OcrMatchView.java:737-774` 使用。**建议**写入 04 并纳入 P1。
- **M9 [C] 删除 ZBar 兜底的召回差异未闭环。** 源码 `QrCodeScanner.java:177-190` 在主扫完全无二维码时调用独立 ZBar（QRCODE+SQCODE）；rxing 没有第二解码器，SQ Code 支持未验证。**建议**保留 ZBar（zbar crate/原生）或作为明确 parity 项附对比样本经用户签收。
- **M10 [D] 真实 OCR 测试的可执行性未定义。** 源码探针用 `assumeTrue` 跳过缺失资源（`RustPaddleOcrNativeTest.java:274`、`OneOcrEngineProbeTest.java:66-70`、`LabelBlockProbeTest.java:161-162`）；模型约 90MB 位于源项目 `data/paddleocr/models`，OneOCR 依赖 Appx。**建议**：纯算法/规则/序列化直接移植 Java 测试断言为自建 Golden；引擎测试 ignored/env-gated；管线集成用录制的 blocks/barcodes fixture。

## Minor

- **m1** 04 "每档位一个 volatile 池"不精确：源码是单个 volatile `pool` + tier 字段（`RustPaddleOcr.java:92/281-305`），切档重建而非同时保留多档池。
- **m2** 04 "首个非空结果 → MtrlMatch"：源码返回该次查询的全部 matches 列表（`OcrService.java:899-905`）。
- **m3** 04 在 `pickBestTemplate` 内写 `qrItemsOf(barcodes)`，调用方传入的是 `matrixOnly` 后的列表（`OcrService.java:716-726`）。
- **m4** 设计称 OcrMessage 17 字段，源码/规格 02 为 16（`OcrMessage.java:49-66`）；`getLatestResult` 的 selectedQrcode 由 OcrResult 携带，不在 OcrMessage。
- **m5** 源码 `OcrService.java:530` 注释与实际 :615-627 行为不一致（一律丢弃 pending），以代码为准。
- **m6** 设计摘要"连接即订阅"应为"连接即推最新 + 订阅广播"。
- **m7** 设计未提预热（`OcrService.java:213-229`、OcrWarmup 64×64/1400×800）；打印别名只在规格 02，04 未交叉引用。P1 计划显式包含。
- **m8** 归档路径判断依赖未 normalize 的 Path（`OcrImageService.java:155/347-359`）；建议注明路径规范化、相对路径与符号链接边界，Rust 实现加测试。

## 结论：修改后批准

规格 04 与源码整体一致性较高：两级漏斗、标签块聚类、二维码三形态、escape、Fuzzy、引擎/条码常量、日志筛选的关键断言基本属实，`tryMatch/fuzzyFallback` 不存在、`ENGINE=ZXING`、默认 ONEOCR 均已核实。但 B1/B2 是 Java 语义兼容的硬前置；M2/M3（引擎 crate 线程与 OneOCR 变体）、M4（java.time）、M5（notify）、M6/M7（workbench 与运行时依赖）、M8（历史恢复）、M9（ZBar 差异）需在 P0/P1 前补齐或签收。
