# P3b 渲染域 Java Golden 夹具

本目录保存 P3b（渲染与 PDF）的**纯逻辑 Java Golden**：全部由源 Java 项目
`E:\projects\opti-label` 编译产物实测生成，不在仓库内手写期望输出。
像素与 PDF 结构 Golden 属 Rust 自建基线，不在本目录；这里只固化可以与 Java 逐值对齐的
条码文字分段、JS 表达式、字体 hmtx 度量、ZXing 编码矩阵与 Graphics 分页计划。
Task 9 的 `DrawItem` JSON 快照同为 Rust 自建基线，内联在 `tests/render_ops_golden.rs`，
不进入本目录、也不进入 `MANIFEST.sha256`。
源项目只读：生成脚本不写入源项目任何文件。

## 目录结构

| 路径 | 内容 |
| --- | --- |
| `cases/` | 生成器输入用例（2 空格缩进 JSON，LF 换行） |
| `golden/` | 源实现输出（紧凑 JSON + 末尾 `\n`，字段顺序固定） |
| `MANIFEST.sha256` | `golden/` 下每个文件的 SHA256（小写十六进制），行格式 `<sha256>  golden/<相对路径>`，按路径排序、LF 换行；仅覆盖 `golden/**`，不含 `cases/**` |

仓库根 `.gitattributes` 将 `crates/ol-print/tests/fixtures/render/**` 标记为 `-text`，
防止 Git 换行转换破坏字节 Golden。

## 来源与版本

生成日期：2026-12-25。源项目构建产物为 2026-12-19 的同一次 `mvn` 构建，
脚本只读 `target\classes`（未混淆应用类）与 fat jar 内的依赖，不读取
`BOOT-INF/classes`（部分已混淆，不可用）。

| 产物 | 路径（源项目内） | SHA256 |
| --- | --- | --- |
| fat jar | `target\opti-label-1.0.0-shaded.jar`（220,500,004 B，137 个 `BOOT-INF/lib` jar） | `aef88bef77b9699b1f84b5be62acc3d9621cf02f29420cb738eaa98149225bcf` |
| 应用类 | `target\classes`（695 个文件；按「相对路径 + NUL + 各文件 SHA256 + LF」顺序汇总） | `5a13567c52e60415c64baa9985749987a1335def7928f873aa81edf9ae666e9f` |

- JDK：`javac 25.0.5.1` / `java 25.0.5.1`（LTS）。
- 依赖（从 fat jar 的 `BOOT-INF/lib` 解压后作为 classpath，共 137 个 jar；集合由 fat jar
  SHA256 唯一确定）：PDFBox `pdfbox-3.0.8` / `fontbox-3.0.8` / `pdfbox-io-3.0.8`、
  ZXing `core-3.5.4`、`exp4j-0.4.8`、`jbarcode-0.2.8`。
- 生成器：`tools/java-golden/RenderGoldenGen.java`（默认包，UTF-8 无 BOM，中文注释）。

## 字体（`font_metrics` 组）

字体不打包进仓库；Golden 记录本机 Windows 字体路径、字节数与 SHA256。
Rust 侧消费前必须比对本地字体 SHA256，不一致时跳过并记录原因（不得伪造通过）。

| 键 | 路径 | 字节数 | SHA256 | PDFBox 字体名 |
| --- | --- | --- | --- | --- |
| `arial` | `C:\Windows\Fonts\arial.ttf` | 1,045,956 | `edfbd22a3d088fc2f5d7c79b8c9c732df6dc878a60f0a80be0f92a3c7a634404` | `ArialMT` |
| `simsun` | `C:\Windows\Fonts\simsun.ttc`（face 0） | 18,316,748 | `1526ac24375f51f6eb73bc2d3f8072dbe4a80a3a65217677c9d9a84f67dab2ab` | `SimSun` |

- Arial 用 `PDType0Font.load(PDDocument, File)` 加载。
- 宋体是 TTC：用 `org.apache.fontbox.ttf.TrueTypeCollection` 取第一个字体面（face 0），
  再以 `PDType0Font.load(doc, TrueTypeFont, true)` 子集模式加载；PDFBox 不支持 TTC
  整字体嵌入（`Full embedding of TrueType font collections not supported`），本组只做度量、
  不保存文档。
- 字体缺失或加载失败时，该字体的每个用例仍输出 Golden，但 `status` 为 `unavailable`
  并带 `reason`；不中断整次生成。

## 复现命令

```powershell
# 生成（覆盖仓库 golden/ 与 MANIFEST.sha256；临时产物只写 %TEMP%）
powershell -NoProfile -File scripts\gen-p3b-goldens.ps1

# 只校验不改写仓库（在 %TEMP% 复制 cases 后运行，再比对两次输出、cases、golden 与 MANIFEST）
powershell -NoProfile -File scripts\gen-p3b-goldens.ps1 -Verify

# 仓库内清单校验（不联网、不调用 Java）
cargo test -p ol-print --test render_golden_manifest
```

脚本流程（Windows PowerShell 5.1 兼容；脚本文件本身带 UTF-8 BOM，避免 5.1 按 ANSI 解码中文）：

1. `%TEMP%\ol-p3b-golden-<pid>` 下建 `deps`、`classes`、`out1`、`out2`；退出时清理（`-KeepTemp` 保留用于排查）。
2. 优先用 `%SystemRoot%\System32\tar.exe` 解压 `BOOT-INF/lib` 并平铺到 `deps`（避免从
   Git Bash 继承 PATH 时命中 GNU tar）；系统 tar 不可用或解压失败时回退
   `System.IO.Compression.ZipFile`。
3. `javac -encoding UTF-8 -cp "<source>\target\classes;<temp>\deps\*" -d <temp>\classes tools\java-golden\RenderGoldenGen.java`。
4. 运行两次：
   `java -Dfile.encoding=UTF-8 -Djava.io.tmpdir=<temp> -Djava.awt.headless=true -cp "<temp>\classes;<source>\target\classes;<temp>\deps\*" RenderGoldenGen <sourceRoot> <casesDir> <out1|out2>`，
   比较两棵输出树 SHA256 完全一致（确定性）。
5. 非 `-Verify` 时先校验 `OutDir` 与其父目录（MANIFEST 所在）位于本仓库渲染 fixtures 或 `%TEMP%`
   （校验在运行生成器与清理目录之前），再清空仓库 `golden/` 后拷贝 `out1`、重写 `MANIFEST.sha256`；
   `-Verify` 时改为逐文件比对。
6. 脚本前后各执行一次 `git -C <source> status --porcelain`（命令非零退出即失败）并断言输出完全一致
   （源项目只读证据；源项目已有既有改动 `M pom.xml` 与未跟踪 `.agents/`，以「前后一致」为准）。

生成器运行时会向 stderr 输出带时间戳的告警（PDFBox/exp4j 日志），不属于输出树，
不参与确定性比较；Golden 只来自写入 `outDir` 的文件。

## 用例组

生成器按组执行，计数以 stdout 摘要
（`RenderGoldenGen 完成: barcode_text=35 js_expr=49 font_metrics=32 barcode_matrix=12 graphics_plan=9`）为准：

| 组 | 用例数 | 输入 | Golden 字段 | 说明 |
| --- | --- | --- | --- | --- |
| `barcode_text` | 35 | `{"format","codeText","paddingType"}` | `format/codeText/paddingType/text/segments[{text,areaStartRatio,areaWidthRatio,align}]` | `BarcodeTextLayout.completeCodeText`（EAN/UPC 校验位补全/重算）+ `layout`（EAN/UPC 模块分段；长度不足回退整段时按 padding 对齐） |
| `js_expr` | 49 | `{"input"}` | `input/output` | `JsExpressionEvaluator.transformStr`：`[substr]` 1 基右含/负数/越界/left>right、四则/括号/幂/函数、变量保留、非法保留 |
| `font_metrics` | 32 | `{"font","text"}` | `fontKey/fontPath/fontSha256/sizeBytes/text/status` + 成功时 `fontName/stringWidth/charWidths[{text,code,width}]` | PDFBox `getStringWidth`（1/1000 em）与逐字符 `getWidth`（先 `encode` 得 2 字节字符码） |
| `barcode_matrix` | 12 | `{"format","content","ecc","width","height"}` | `format/content/ecc/width/height/hints/bits[行]` | ZXing `MultiFormatWriter.encode`；QR 固定 `charset=UTF-8`、`margin=1`（与 Rust 侧 Task 6 hints 一致）并记录在 `hints`；`bits` 为每行一个 `0/1` 字符串（`1` 为黑），仅作 rxing 编码对照诊断，不一致登记 parity、不阻塞 |
| `graphics_plan` | 9 | `{"pageWidth","pageHeight","panel","datas"}` | `totalPages/pages[[{dataIndex,printLeftMm,printTopMm,tableRowStart,tableRowEnd,segPage,drawHeader,tableSortBase,drawNonTable}]]` | `PrintPanelGraphicsRenderer` 构造期分页计划（反射读取私有 `pages`/`LabelDraw`）；`panel`/`datas` 与 Rust 侧 `PrintPanel`/`PrintData` 同构，覆盖多联边距、表格溢出独占页、表头固定/首页隐藏、首段共页、空数据占位与缩放除法 |

合计 137 个 Golden，`cases/` 与 `golden/` 一一对应（同名 `.json`），逐文件 SHA256 固化于
`MANIFEST.sha256`。矩阵用例边长限制在 1..200 像素，控制 Golden 体积。

## 源行为备注（由 Golden 固化）

- EAN/UPC 文本长度为 N-1 时追加校验位，为 N 时截取前 N-1 位重算并替换末位，
  其他长度原样返回；长度不足 N 时文字分段回退为整段。
- `paddingType`：`2` 左对齐、`3` 右对齐、其余（含 `1`）居中。EAN/UPC 仅在文本长度达到规范长度
  （EAN_8=8、EAN_13=13、UPC_A=12、UPC_E=8）时忽略该参数；长度不足时回退整段，仍按 `paddingType` 对齐。
- `js_expr` 组的若干结果与直觉不同，均为源实现实测：`[1/0]` 因 exp4j 抛除零异常而被保留；
  `max/round/atan2` 不在 exp4j 内置函数表，表达式被保留；`pow` 可求值；
  `[1e400]`/`[2^1024]` 输出 `Infinity`，`[sqrt(-1)]` 输出 `NaN`，`[log(0)]` 输出 `-Infinity`；
  超大整数字面量经 `(long)` 转换饱和为 `9223372036854775807`。
- 同一 Golden 只绑定上述字体文件版本；跨机器字体不同则相关断言必须跳过并记录原因。

## 预览验收（Task 13）

- `tests/render_acceptance.rs` 用图形组件端到端验证 `preview::render_preview`：LegacyPdf
  页面取打印属性纸尺寸、Graphics 页面固定 A4 595×842pt、只返回首页、`dpi<=0` 回退 96、
  同一输入两次逐像素一致；文本用例在本机缺少 Arial 时打印 `SKIP` 并跳过。
- 预览不单独保存像素 Golden：`render_acceptance` 只断言页面尺寸、白底/非白像素、与 plan
  首页逐像素一致及两次一致；像素取自与光栅后端相同的 plan+tiny-skia 管线（页面像素
  四舍五入），与源 PDFBox 预览的取整（floor）及「不生成 PDF」链路差异登记
  `docs/parity/README.md` 的 P-121/P-122/P-123。
- 其余像素/结构基线不在本目录：光栅见 `../raster/golden.json`，PDF 结构见
  `../pdf/golden.json`，pdfium/resvg 光源见 `../source/golden.json`，条码 PNG 见
  `../barcode_image/`；生成方法记录在 `docs/build-notes.md`。
