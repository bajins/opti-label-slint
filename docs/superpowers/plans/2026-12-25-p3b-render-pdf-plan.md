# P3b 渲染与 PDF Implementation Plan (R1)

> 状态：Task 1–13 全部完成（2026-12-26，提交见 git 历史）；验收与门控记录见 `docs/build-notes.md` §3.11，差异台账见 `docs/parity/README.md` P-101～P-123。

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development（推荐）或 superpowers:executing-plans 逐任务执行。步骤使用 checkbox（`- [x]`）跟踪：每任务 = 独立测试周期 + 独立审查门；先写失败测试/Golden → 实现 → 通过 → 独立审查 → 全量回归 → 提交。

**Goal:** 在 P3a 打印指令域之上交付标签渲染与 PDF 导出：`ol-print` crate 的字体发现与 hmtx 度量、文本排版、JS 表达式、条码生成（含缺失码制）、`CoordinateMode::{LegacyPdf, Graphics}` 布局 plan、tiny-skia 光栅后端、printpdf PDF 后端、pdfium/resvg 光源与预览渲染；验收为渲染像素 Golden、PDF 结构 Golden 与两坐标模式测试通过。

**Architecture:** 新建 `ol-print` crate（依赖 `ol-core`，不依赖 Slint/Windows UI）。布局 plan 统一为「左上原点、pt 单位、`Vec<PagePlan>`」，由 `CoordinateMode` 决定分页/坐标公式；文本排版与条码在 plan 阶段算好 glyph 位置 run 与位图，光栅与 PDF 后端只做绘制。LegacyPdf 复刻 `CreatePdfUtil`（组件坐标 `/s` 后直接与已乘 `K` 的纸偏移相加、表格溢出复用下一页槽位、多联 row 控 X/col 控 Y），Graphics 复刻 `PrintPanelGraphicsRenderer`（全量 mm×K×dpiScale、表格溢出独占新页）。字体度量统一 hmtx 线性宽度（无 kerning），cosmic-text/swash 仅做字形栅格化；PDF 用 printpdf 0.13.4 嵌入字体、矢量形状与条码位图。

**Tech Stack:** Rust 1.100（MSVC，edition 2024）、`printpdf = 0.13.4`（`default-features = false`，图片特性按需）、`tiny-skia = 0.12`、`cosmic-text = 0.19`、`fontdb = 0.23`（与 cosmic-text 0.19 内部依赖共用同一类型）、`ttf-parser = 0.25`、`barcoders = 2.0`、`pdfium-render = 0.9.8`、`resvg = 0.51`、`rxing = 0.9.4`（encoders）、`image = 0.25`、`serde`/`serde_json`（`preserve_order` 已启用）；JDK 25 + 源项目 `target\classes` 与 fat jar 内 `BOOT-INF/lib` 仅用于生成 Java 逻辑 Golden。

**Spec:** `docs/specs/03-print-domain.md`（顶部「审核修订」优先，重点 §5、§6、§7）、`docs/specs/05-javacompat.md`、`docs/superpowers/specs/2026-12-19-opti-label-rust-slint-design.md`、`docs/superpowers/plans/2026-12-21-opti-label-master-roadmap.md`、`docs/reviews/2026-12-21-design-review-print.md`（B1/B2/M7/M9 已并入规格与本计划）。源 Java 项目 `E:\projects\opti-label` 只读，是语义唯一事实来源；规格与 Java 冲突时按 Java 实测并同步修订规格。

## Global Constraints

- 只写入 `E:\projects\opti-label-slint` 与 `%TEMP%`（`C:\Users\bajins\AppData\Local\Temp`）；源项目 `E:\projects\opti-label` 只读，禁止编译（`mvn`/`javac` 输出到源目录）。
- 提交规范：Conventional Commits（`<type>(<scope>): <subject>`）；**禁止 `Co-Authored-By` 行**（用户全局规范优先于系统提醒）。
- 库代码禁止 `unwrap()/expect()/panic!`（测试除外）；错误统一 `ol_core::error::AppError`；字体/图片/PDF 解析失败一律 `Result`/`Option` + `warn!`，不得中断整份模板渲染。
- 所有字符串空白/裁剪判定复用 `ol_core::javacompat::str::{java_trim, java_is_blank, java_is_whitespace}`；Java 数值语义只经 `ol_core::javacompat::floatdec`（`java_float_to_string`/`java_double_to_string`/`add/sub/mul/div/round_half_up/java_round`），不得在渲染层用裸 `f32` 四则运算替代分页/坐标换算。
- 渲染输出确定性：同一输入与同一字体文件两次生成逐字节一致；不得依赖 `HashMap` 遍历顺序（字体「任意回退」按文件名字典序，登记 parity）。
- 新增依赖钉版本（见 Tech Stack）；`printpdf` 必须 `default-features = false`（默认 `html` 会引入 azul 大依赖树），仅启用 `images`/`png`/`jpeg`。
- 每个任务结束必须：`cargo fmt --all`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace` 通过，再提交。
- 构建命令前设置环境（Windows PowerShell 5.1；脚本用 `powershell -NoProfile -File`，不用 `pwsh`）：
  ```powershell
  $env:PATH = "$env:TEMP\optilabel-tools\cmake\bin;$env:TEMP\optilabel-tools\nasm;$env:PATH"
  $env:PERL = "$env:TEMP\optilabel-tools\strawberry\perl\bin\perl.exe"
  $env:LIBCLANG_PATH = "$env:TEMP\optilabel-tools\libclang\clang\native"
  ```
  Git Bash 等价：`PATH="$TEMP/optilabel-tools/cmake/bin:$TEMP/optilabel-tools/nasm:$PATH"`、`PERL="$TEMP/optilabel-tools/strawberry/perl/bin/perl.exe"`、`LIBCLANG_PATH="$TEMP/optilabel-tools/libclang/clang/native"`。
- 测试使用 `%TEMP%/ol-*-<pid>-<seq>` 独占目录并在结束清理；测试禁止共享状态；不依赖固定源项目路径的测试应跳过并记录原因，显式配置的源路径只读。
- 注释中文；文件头说明设计意图；方法注释说明每个形参；注释禁止引用外部文档章节编号；导入使用短类名，禁止行内全限定路径。
- 字体文件不打包进仓库：测试使用本机 Windows 字体（`C:\Windows\Fonts\arial.ttf`、`simsun.ttc`），Golden 记录字体路径、大小与 SHA256；字体缺失时相关像素 Golden 跳过并记录原因（不伪造通过）。
- 像素/PDF Golden 为 **Rust 自建基线**（设计口径「版式等价 + 自建 Golden」）：不要求与 PDFBox/AWT 像素或 PDF 字节一致；Java Golden 仅固化纯逻辑（条码校验位/文字分段、JS 表达式、字体 hmtx 度量、ZXing 编码矩阵）。
- 本阶段不接入 `ol-app`/UI、不实现打印策略/队列/GDI/REST/WS（P3c/P4）；`pdfium`/`resvg` 只提供纯函数光源。
- `unsafe_code = "deny"` 全仓生效；`pdfium-render`/`tiny-skia` 的 unsafe 属依赖内部，不新增允许项。

## Review Focus

1. **多联边距与 LegacyPdf 坐标 bug 兼容**：`row` 控制 X 且用 `printPaperRowMargin`、`col` 控制 Y 且用 `printPaperColMargin`；LegacyPdf 组件 left/top/width/height 仅 `/s` 后直接与已乘 `K` 的纸偏移相加（不乘 K）。错配会让整页标签尺度差 2.83 倍。测试在 Task 8。
2. **两模式表格溢出差异**：LegacyPdf 溢出复用下一页槽位（`lastTablePage`/`currentPage`/`panelMinY`），Graphics 溢出独占新页；首页表头隐藏/表头固定/footer 分页在两种模式下分别正确。测试在 Task 7/8。
3. **字体缺失与逐字符回退**：fontsDir 无字体、字体缺字、`fontsOptional` 分组、系统字体与 TTC face 选择时，断行与绘制不 panic、不丢字、不无限循环；宽度用 hmtx 而非 shaping。测试在 Task 2/3。
4. **条码边界**：EAN/UPC 校验位（长度 N-1 补、N 重算末位）、EAN/UPC 文字分段越界回退、未知格式回退 CODE_128、旋转仅 0/90/180/270、空内容错误透传。测试在 Task 5/6。
5. **极端输入**：空模板/空数据、0 尺寸纸张、NaN/Inf 字号、超大坐标、超长表格、坏字体/坏图片/坏条码内容时，plan/光栅/PDF 不 panic、输出确定（或返回 `AppError`）。测试在 Task 7–11。

---

### Task 1: `ol-print` crate 骨架与 P3b Java Golden harness

**依赖：** 无（P0–P3a 已完成）。后续所有任务消费其产物。

**Files:**
- Create: `crates/ol-print/Cargo.toml`、`crates/ol-print/src/lib.rs`（模块声明与 `#![doc]` 文件头）
- Modify: `Cargo.toml`（workspace members 增加 `crates/ol-print`；workspace 依赖增加 `printpdf = "=0.13.4"`、`tiny-skia = "0.12"`、`cosmic-text = "0.19"`、`fontdb = "0.23"`（cosmic-text 0.19 内部即 0.23，`CacheKey` 的 `fontdb::ID` 不可跨版本）、`ttf-parser = "0.25"`、`barcoders = { version = "2.0", default-features = false, features = ["std"] }`、`pdfium-render = "0.9.8"`、`resvg = "0.51"`，`printpdf` 特性按任务 11 需要补）
- Create: `tools/java-golden/RenderGoldenGen.java`（默认包，UTF-8 无 BOM；复用 PrintGoldenGen 的 classpath/依赖约定）
- Create: `scripts/gen-p3b-goldens.ps1`（PowerShell 5.1 兼容；`-Verify` 只校验不覆盖）
- Create: `crates/ol-print/tests/fixtures/render/README.md`、`cases/**`、`golden/**`、`MANIFEST.sha256`
- Create: `crates/ol-print/tests/render_golden_manifest.rs`
- Modify: `.gitattributes`（`crates/ol-print/tests/fixtures/render/** -text`）

**Interfaces:**
- `ol_print::fonts`、`text`、`expression`、`barcode`、`render`、`raster`、`pdf`、`source`、`preview` 模块在 `lib.rs` 中声明；本任务只创建空模块（`pub mod` + `//!` 说明），不写实现。
- `RenderGoldenGen.main(String[] args)`：参数 `<sourceRoot> <casesDir> <outDir>`；组 `barcode_text`、`js_expr`、`font_metrics`、`barcode_matrix`。
  - `barcode_text`：`BarcodeTextLayout.completeCodeText`/`layout` 输出 JSON（`text`、`segments[{text,areaStartRatio,areaWidthRatio,align}]`）；用例覆盖 EAN_8/EAN_13/UPC_A/UPC_E（长度 N-1、N、N+1、不足、空）、padding 1/2/3、未知格式。
  - `js_expr`：`JsExpressionEvaluator.transformStr` 输出 JSON；覆盖 `[substr]` 1 基右含/负数/越界/left>right、纯常量四则/括号/幂/函数、含变量保留、非法表达式保留。
  - `font_metrics`：用 PDFBox `PDType0Font.load` 加载 `C:\Windows\Fonts\arial.ttf`（存在时）与 `simsun.ttc`（face 0），对固定语料输出 `getStringWidth`（1000 em 单位）、`getWidth`、字体名、字体文件 SHA256；simsun 加载失败则只记录 arial 并标注原因。
  - `barcode_matrix`：ZXing `MultiFormatWriter.encode` 对 QR_CODE（ECC L/M/Q/H）、CODE_128、CODE_39、EAN_13、UPC_A 输出 `{width,height,bits:"0/1 行"}`；仅作 rxing 编码对照诊断（不一致登记 parity，不阻塞）。
- 脚本：`scripts/gen-p3b-goldens.ps1 -SourceRoot E:\projects\opti-label -CasesDir <repo>\crates\ol-print\tests\fixtures\render\cases -OutDir <repo>\crates\ol-print\tests\fixtures\render\golden [-Verify]`；源项目 `git status --porcelain` 前后一致。

**Tests:**
- `render_golden_manifest.rs`：校验 `MANIFEST.sha256`；统计并断言最低覆盖（barcode_text≥20、js_expr≥20、font_metrics≥30、barcode_matrix≥10）；每个 cases 有对应 golden；不联网、不调用 Java。
- 脚本两次运行输出树 SHA256 一致；`-Verify` 不改写 fixtures；源项目前后 `git status` 一致。
- [x] Step 1: 写 `RenderGoldenGen` 的 `barcode_text`/`js_expr` 组与脚本骨架，跑通最小冒烟并核对一个 EAN_13 校验位结果。
- [x] Step 2: 补 `font_metrics`/`barcode_matrix` 组，生成 Golden（只写 `%TEMP%` 后拷入 fixtures），写 manifest 测试（先失败后转绿）。
- [x] Step 3: 提交 `test(render): add p3b java golden harness and fixtures`。

**审查门：** Golden 确由源 Java 生成而非手写；字体路径/SHA256/PDFBox 版本记录完整；源项目只读；`.gitattributes` 防换行；脚本 5.1 兼容；manifest 完整。

**风险：** `PDType0Font` 加载 simsun.ttc 的 TTC 用法（PDFBox `TrueTypeCollection`）；AWT/PDFBox 名称差异；ZXing 版本与 rxing 编码细节差异（诊断组可降级）；大 Golden 体积（矩阵用例控制在 200×200）。

---

### Task 2: 字体注册表与 hmtx 度量（`fonts`）

**依赖：** Task 1。

**Files:**
- Create: `crates/ol-print/src/fonts/mod.rs`、`source.rs`、`metrics.rs`
- Test: 各文件内 `#[cfg(test)]`；`crates/ol-print/tests/font_golden.rs`

**Interfaces:**
- Consumes: `ol_core::error::AppError`、`tracing::{warn,debug}`、`ttf-parser`、`fontdb`。
- Produces:
  - `pub struct FontConfig { pub fonts_dir: PathBuf, pub fonts_default: String, pub fonts_optional: String, pub use_ttf: bool, pub system_font_dirs: Vec<PathBuf> }`（`fonts_dir` 默认 `data/fonts`；`system_font_dirs` 默认 `C:\Windows\Fonts`）。
  - `#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash)] pub struct FontId(pub u32);`
  - `pub struct FontRegistry { /* 名称→FontId、id→FontFace、optional 列表、default */ }`；`pub fn discover(config: &FontConfig) -> Self`（不 panic；坏文件 skip + `warn!`）；`pub fn resolve(&self, name: &str) -> Option<FontId>`；`pub fn face(&self, id: FontId) -> &FontFace`；`pub fn optional_ids(&self) -> &[FontId]`；`pub fn measure(&self, id: FontId, text: &str, font_size: f32) -> f32`；`pub fn glyph(&self, id: FontId, c: char) -> Option<u16>`。
  - `pub struct FontFace { pub id: FontId, pub display_name: String, pub path: PathBuf, pub face_index: u32, pub units_per_em: u16, pub ascender: i16, pub descender: i16, pub line_gap: i16 }`；`pub fn advance(&self, c: char) -> Option<u32>`；`pub fn measure(&self, text: &str, font_size: f32) -> f32`（逐字符 `Math.round(advance*1000/units_per_em)` 取整后求和，再 `*font_size/1000`，对应 Java `getStringWidth*fontSize/1000`，与 PDFBox 口径一致）。
- 名称映射（源 `ReadFontsUtils.initLocalFontData`）：只扫描 `fonts_dir` 下 `*.ttf`（大小写不敏感）；文件名去后缀 → 字体显示名（`name` 表优先简体中文 `0x0804`，其次英文 `0x0409`，再 full name/family）；`fonts_default` 是文件名（存在且 `.ttf` 时注册键 `default`）；`fonts_optional` 逗号（含全角 `，`）分隔的 TTF 文件名 → 显示名列表，缺失项保留空位。
- 解析顺序：原名 → `default` → 任意可用字体（按文件名字典序，确定性；源 HashMap 顺序不定，记 parity）→ 系统字体回退（`simsun.ttc`/`msyh.ttc`/`Deng.ttf` 中文字体，按显示名匹配中文名「宋体」「微软雅黑」「等线」）→ 无（调用方用内置 ASCII 回退：PDF `Courier`；光栅 `arial.ttf`，仍缺则跳过文本 + `warn!`）。
- 字体缓存：`FontRegistry` 内部 `Vec<FontFace>` + `Arc<Vec<u8>>` 字体字节；度量结果不缓存（线性求和，O(n)）。
- 系统字体回退为规格新增行为（源无），登记 parity。

**Tests:**
- Golden：`font_golden.rs` 逐条比对 `font_metrics`（arial.ttf，SHA256 记录）；`measure("Hello", 10.0)` 与 Java `getStringWidth*10/1000` 完全相等（误差 0）。
- `should_scan_ttf_and_map_display_names`：临时目录放两个小 TTF（复制本机字体到 `%TEMP%`）→ 名称映射、default、optional、非 TTF 忽略、坏文件 skip。
- `should_fallback_name_default_any_system_in_order`：原名命中、default、任意（字典序）、系统回退；`resolve("不存在")` 返回 None。
- `should_handle_ttc_face_index`：`simsun.ttc` face 0 可加载并度量；不存在的 face index 返回 Err/None 不 panic。
- `should_not_panic_on_truncated_font`：截断字节 → `discover` 跳过该文件，其他字体仍可用。
- [x] Step 1: 写失败测试（Golden 读取 helper）。
- [x] Step 2: 实现 `FontRegistry`/`FontFace`/名称映射/系统回退。
- [x] Step 3: 提交 `feat(print): add font registry and hmtx metrics`。

**审查门：** 名称映射与源 `ReadFontsUtils` 逐项对照；优先级与确定性；TTC face；无 panic；Java 度量逐条相等；系统回退登记 parity。

**风险：** AWT 字体名与 TTF `name` 表差异（以 Golden 实测修正映射）；TTC 名称/face 选择；大字体文件内存（按需加载，`Arc` 共享）。

---

### Task 3: 文本排版与 glyph run（`text`）

**依赖：** Task 2。

**Files:**
- Create: `crates/ol-print/src/text/mod.rs`、`wrap.rs`、`runs.rs`
- Test: 文件内单测；`crates/ol-print/tests/text_layout_golden.rs`

**Interfaces:**
- Consumes: `FontRegistry`、`FontId`、`floatdec`。
- Produces:
  - `pub enum TextAlign { Left, Center, Right }`、`pub enum TextVAlign { Top, Center, Bottom }`。
  - `pub struct TextStyle { pub font_size: f32, pub box_w: f32, pub box_h: f32, pub page_w: f32, pub page_h: f32, pub align: TextAlign, pub valign: TextVAlign, pub rotate: i32, pub letter_spacing: f32, pub underline: bool, pub bold: bool, pub italic: bool }`。
  - `pub struct GlyphRun { pub face: FontId, pub glyph_id: u16, pub x: f32, pub y: f32, pub font_size: f32 }`（`x/y` 为基线起点，左上原点）。
  - `pub struct TextLine { pub text: String, pub x: f32, pub y: f32, pub width: f32, pub glyphs: Vec<GlyphRun> }`。
  - `pub struct TextFont { pub id: FontId, pub face_index: u32, pub data: Arc<Vec<u8>> }`（绘制后端字体资产，与注册表共享字节）；`pub struct TextRunStyle { pub bold: bool, pub italic: bool, pub underline: bool, pub rotate: i32, pub origin_x: f32, pub origin_y: f32, pub box_w: f32, pub box_h: f32 }`（组件盒原点由绘制项装配平移时更新）。
  - `pub struct TextLayout { pub lines: Vec<TextLine>, pub total_height: f32, pub font_size: f32, pub fonts: Vec<TextFont>, pub style: TextRunStyle }`（`layout_text` 按 glyph 出现顺序去重填充 `fonts`，`style` 记录粗斜体/下划线/旋转与组件盒几何）。
  - `pub fn prepare_text(raw: &str) -> Vec<String>`：复刻 `PdfTextRenderer.writeTextToPdf` 的字面替换（`"\\u00A0"`→空格、`"--\n--"`→`\n`、`"\\u000D"`→空、`"\u{000A}"`→`"--\n--"`）后按 `--\n--` `split`（Java `String.split` 丢弃尾部空串，逐字复刻）。
  - `pub fn layout_text(text: &str, style: &TextStyle, fonts: &FontRegistry, primary: Option<FontId>) -> TextLayout`：
    - 旋转 90/270 时交换 `box_w/box_h`；`textSpace = font_size/2`；每行 `y = i*(font_size+textSpace)+v_offset`；`v_offset` 按 `calculateYOffsetByVAlign`（free≤0→0）；行 `y >= box_h` 截断；空段占行不绘制。
    - 断行：按 UTF-16 码元游标 `i`，`width(text[start..i+2]) > box_w` 时断在 `i+1`；宽度用主字体（或逐字符回退分组后的度量）；断行宽度：主字体整段模式不含 `letter_spacing`，逐字符回退模式按源 `calTextLengthByChar` 含字间距；两种模式均以字间距推进 glyph。
    - 对齐：`calculateXStartByAlign`（center=(w-lineW)/2、right=w-lineW、left=0）；`lineW = measure*font_size`（hmtx）。
    - 字体回退：主字体缺字时按 `fonts_optional` 逐字符找可用 face，连续同 face 分组成 `GlyphRun`；无可用则用主字体 glyph 0 并 `warn!` 一次。
    - 代理对：按 UTF-16 码元切片，孤立代理替换 U+FFFD（parity P-63）。
- [x] Step 1: 写失败测试（prepare/断行/对齐/vAlign/旋转/回退/代理对）。
- [x] Step 2: 实现 `text` 模块（不依赖 tiny-skia/printpdf）。
- [x] Step 3: 提交 `feat(print): add text layout with hmtx glyph runs`。

**Tests:**
- `should_prepare_text_literally_like_java`：`"\\u00A0"` 字面、`--\n--` 分段、尾部空串、CR/LF、空字符串。
- `should_wrap_by_utf16_and_measure_java`：固定 arial 语料，逐行宽度/断点与 Java `collectWrappedLinesByFont` 等价（用 Java Golden 的 hmtx + 自建预期）。
- `should_align_horizontally_and_vertically`：left/center/right、top/center/bottom、超高退化 top、旋转 90/270 宽高交换。
- `should_fallback_glyphs_by_optional_fonts`：主字体缺中文 → optional 宋体；连续分组正确；全缺时 glyph 0 + 一次 warn。
- `should_not_loop_on_zero_width_or_empty`：box_w=0、空文本、只有空段。
- Golden：`text_layout_golden.rs` 对固定用例输出行文本/行宽/行 y 的 JSON 快照（人工审查基线）。
- [x] Step 4: 提交（与 Step 3 同一提交或拆分）。

**审查门：** 预处理字面量与 Java 源码一致；断行 UTF-16 索引；断行宽度：整段模式不含 letterSpacing、逐字符回退含 letterSpacing；vAlign/xAlign 公式；回退分组；无 panic/无死循环。

**风险：** Java `split` 尾部空串语义；代理对；`--\n--` 与 `\n` 替换顺序；fontsOptional 空位。

---

### Task 4: JS 表达式求值（`expression`）

**依赖：** Task 1（js_expr Golden）。

**Files:**
- Create: `crates/ol-print/src/expression/mod.rs`、`parser.rs`、`eval.rs`
- Test: 文件内单测；`crates/ol-print/tests/js_expr_golden.rs`

**Interfaces:**
- `pub fn transform_str(input: &str) -> String`：复刻源 `JsExpressionEvaluator.transformStr`。
  - 收集全部 `[`/`]` 索引并顺序配对；`left+1 > right` 跳过。
  - `[...]` 含 `substr`：去掉 `substr` 与首尾括号，按 `,` split 需 3 段；`left=parseInt(split[1])-1`、`right=parseInt(split[2])`；`left<0→0`、`right>len→len`、`left>right→left=right`；`substring(left,right)`（1 基、右端含）。
  - 否则按 exp4j 常量求值：变量检测 `[a-zA-Z]\w*` 且不在函数表（sin/cos/tan/asin/acos/atan/atan2/sinh/cosh/tanh/log/log10/log2/ln/sqrt/cbrt/abs/ceil/floor/round/exp/pow/signum/max/min）→ 含变量保留 `[expr]`（含方括号）；纯常量：整数结果 `(long)r` 字符串，否则 double；解析失败保留。
  - 替换按出现顺序，从原文替换处理后的表达式。
- 表达式语法：`+ - * / % ^`、一元负号、括号、数字、常量 `pi/e`、函数表中的函数（支持 1/2 参数；`max/min` 可变参按 exp4j 2 参实现）；除零/NaN/Inf 按 Java `Double.toString` 输出（`Infinity`/`NaN`）；整数判定 `r == floor(r) && abs(r) <= i64::MAX`。
- 测试：`js_expr_golden.rs` 全量 Java Golden；`should_keep_expression_when_variable_or_invalid`；`should_substr_one_based_inclusive`；`should_eval_functions_and_precedence`；`should_not_panic_on_deep_nesting`（深度上限 64，超出保留原文 + warn）。

**审查门：** 与源 `JsExpressionEvaluator` 的括号配对/替换顺序逐行对照；substr 边界；变量保留带方括号；数值格式；无 panic。

**风险：** exp4j 隐式乘法/常量格式；`^` 是否幂（exp4j 是幂）；函数参数校验；Java `(long)` 转换对超范围/NaN 的行为。

---

### Task 5: 条码格式、校验位与文字分段（`barcode::text`）

**依赖：** Task 2/3（文字带绘制在 Task 6）。

**Files:**
- Create: `crates/ol-print/src/barcode/mod.rs`、`format.rs`、`text_layout.rs`
- Test: 文件内单测；`crates/ol-print/tests/barcode_text_golden.rs`

**Interfaces:**
- `pub enum BarcodeFormat { QrCode, Code128, Code93, Itf, Pdf417, Code39, Codabar, DataMatrix, Aztec, Postnet, UpcA, UpcE, Ean13, Ean8, Code11, MsiPlessey, Standard2Of5, Code39Extended, Code93Extended, RoyalMailCbc, UspsIntelligentMail, Code128A, Code128B, Code128C, Ucc128, Gs1_128, Bookland }`；`pub fn from_name(name: &str) -> Option<Self>`（未知→None，调用方回退 `Code128`）；`pub fn is_matrix(self) -> bool`（Qr/DataMatrix/Aztec/Pdf417）；`pub fn normalize_rotation(rotate: i32) -> i32`（仅 0/90/180/270，其余 0）。
- `pub fn complete_code_text(code_text: &str, format: &str) -> String`：EAN_8/UPC_E 长度 7、EAN_13/UPC_A 长度 11 时补校验位；长度 == N 时重算并替换末位；其他原样；空文本/空格式原样。
- `pub struct TextSegment { pub text: String, pub area_start_ratio: f32, pub area_width_ratio: f32, pub align: SegmentAlign }`；`pub enum SegmentAlign { Left, Center, Right }`。
- `pub fn layout_text(code_text: &str, format: &str, padding_type: i32) -> Vec<TextSegment>`：常量与源 `BarcodeTextLayout` 一致（EAN8 68/28/13/45/10；EAN13 96/43/8/50/5；UPCA 96/35/20/59/10；UPCE 52/42/13/10；非 EAN/UPC `padding 2=Left/3=Right/其他=Center`；EAN/UPC 长度不足回退整段）。

**Tests:**
- Golden：`barcode_text_golden.rs` 逐条比对 Java `barcode_text` 组（文本 + 分段比例 + 对齐）。
- 移植 `BarcodeTextLayoutTest` 8 个用例；补 EAN_13 长度 12→13 重算末位、UPC_A 11→12、EAN_8 7→8、UPC_E 7→8。
- `should_fallback_unknown_format_to_code128`（`from_name` None → Code128）；`should_normalize_rotation`。
- [x] Step 1: 写失败测试（Golden）。
- [x] Step 2: 实现格式/校验位/分段。
- [x] Step 3: 提交 `feat(print): add barcode formats check digits and text layout`。

**审查门：** 校验位权重/方向；EAN/UPC 分段常量与源逐字一致；padding 映射；长度不足回退；未知格式回退；无 panic。

**风险：** UPC-E 校验位算法（JBarcode 特殊规则）；EAN-13 首位；`area_width_ratio=0` 的点定位语义。

---

### Task 6: 条码编码与矩阵渲染（`barcode::encode`/`render`）

**依赖：** Task 2/3/5。

**Files:**
- Create: `crates/ol-print/src/barcode/encode.rs`、`render.rs`、`missing.rs`（自实现码制）
- Test: 文件内单测；`crates/ol-print/tests/barcode_image_golden.rs`

**Interfaces:**
- `pub fn encode_matrix(format: BarcodeFormat, text: &str, ecc: Option<&str>) -> Result<BitMatrix, AppError>`：矩阵码（QR/DataMatrix/Aztec/PDF417）用 rxing + hints（QR `CHARACTER_SET=UTF-8`、`MARGIN=1`、ECC H/L/M/Q 默认 Q；其他矩阵码按 rxing 默认）。
- `pub fn encode_linear(format: BarcodeFormat, text: &str) -> Result<Vec<bool>, AppError>`：一维码位串；路由：rxing（Code128/93/39/ITF/Codabar/EAN8/EAN13/UPCA/UPCE）→ barcoders（Code11/Standard2Of5/ITF/Code39/Code93/Codabar/EAN13/EAN8）→ 自实现（MSI/Plessey、POSTNET、Royal Mail CBC、USPS Intelligent Mail、UCC/EAN-128/GS1-128 分段、Code39/93 Extended、BOOKLAND 包装）；未知格式回退 Code128。
- `pub struct BarcodeImage { pub image: image::RgbaImage, pub text_segments: Vec<RenderedTextSegment> }`；`pub struct RenderedTextSegment { pub text: String, pub x: f32, pub y: f32, pub area_start_ratio: f32, pub area_width_ratio: f32, pub align: SegmentAlign }`（x/y 为未旋转位图坐标）。
- `pub fn render_barcode(format: &str, code_text: &str, target_w: f32, target_h: f32, text_size: f32, rotate: i32, padding_type: i32, fonts: &FontRegistry, text_font: Option<&str>) -> Result<Option<BarcodeImage>, AppError>`：空内容→Err（源「透传异常」）；渲染规则按源 `BarcodeToImageWriter`：
  - 一维码：先按 X 维度生成，缩放到 target_w，去白边（EAN_13/UPC_E/UPC_A=5，其他=10 模块；Barbecue 20×realXdim×1/2），高度 target_h；PDF 路径保持原宽仅缩高；文字带 `text_size`。
  - 矩阵码：裁剪有效包围盒 → 整数像素放大到 target_w/target_h → RGB；QR hints 同上。
  - 旋转：先按未旋转宽高渲染再旋转 0/90/180/270；90/270 交换宽高并加文字带。
  - 文字带仅当 `text_size>0`；字体的选择与缺字回退同 Task 3。
- 自实现码制：Code11（barcoders 有则用）、MSI/Plessey（mod 10/mod 11/mod 1010 校验）、Standard 2 of 5（barcoders）、POSTNET（5/9/11 位、校验位）、Royal Mail CBC（4 态、校验）、USPS Intelligent Mail（65 位/31 位、CRC）、UCC/EAN-128（Code128 C 模式 + FNC1）、GS1-128（AI 分段）、Code39/93 Extended（ASCII 映射表）、BOOKLAND（EAN-13 前缀 978/979 + 校验）；每项带编码表与测试向量。
- 测试：`barcode_image_golden.rs` 对 QR/Code128/EAN13/Code39/DataMatrix/POSTNET/MSI 的 PNG 快照（记录字体/库版本）；`should_roundtrip_with_rxing_decoder`（生成位图用 rxing 解码回原文，矩阵码与一维码各≥5 格式）；移植 `BarcodeRenderToImageTest`/`BarcodeToImageWriterTest` 断言；`should_reject_empty_text`；`should_normalize_unknown_rotation`。
- [x] Step 1: 写失败测试（编码/解码回读/PNG Golden）。
- [x] Step 2: 实现 rxing/barcoders 路由与自实现码制、矩阵渲染。
- [x] Step 3: 提交 `feat(print): add barcode encoders and matrix rendering`。

**审查门：** 码制覆盖清单逐项有测试；校验位/去白边/缩放/旋转/文字带与源一致；未知格式回退；空内容错误；位图确定性；无 panic。

**风险：** rxing 0.9.4 encoders API 与 writer 选择；barcoders 与源 JBarcode 的尺寸/白边差异（PNG Golden 自建，允许差异但需登记）；自实现码制工作量大（可按格式拆子提交，但同一任务内完成验收）。

---

### Task 7: RenderPlan 与 Graphics 分页（`render::graphics`）

**依赖：** Task 3/5/6。

**Files:**
- Create: `crates/ol-print/src/render/mod.rs`、`plan.rs`、`graphics.rs`、`groups.rs`
- Test: 文件内单测；`crates/ol-print/tests/render_plan_graphics_golden.rs`

**Interfaces:**
- Consumes: `ol_core::print::model::{PrintPanel, PrintModel, PrintAttribute}`、`ol_core::print::context::PdfPrintContext`、`ol_core::print::data::PrintData`。
- Produces:
  - `#[derive(Clone, Copy, Debug, Eq, PartialEq)] pub enum CoordinateMode { LegacyPdf, Graphics }`。
  - `pub struct RenderInput<'a> { pub panel: &'a PrintPanel, pub datas: &'a [PrintData], pub ctx: &'a PdfPrintContext, pub page_width_mm: f32, pub page_height_mm: f32 }`。
  - `pub struct RenderPlan { pub mode: CoordinateMode, pub page_width_pt: f32, pub page_height_pt: f32, pub pages: Vec<PagePlan> }`；`pub struct PagePlan { pub items: Vec<DrawItem>, pub rotation: i32 }`。
  - `pub struct LabelPlan { pub data_index: usize, pub print_left_mm: f32, pub print_top_mm: f32, pub table_row_start: usize, pub table_row_end: usize, pub seg_page: i32, pub draw_header: bool, pub table_sort_base: i32, pub draw_non_table: bool }`（Graphics 内部分页结果；plan 最终转 `DrawItem`）。
  - `pub fn build_plan_graphics(input: &RenderInput, fonts: &FontRegistry) -> Result<RenderPlan, AppError>`：移植 `PrintPanelGraphicsRenderer.buildPlan`（页槽 `i/rowNum/colNum`、每页 `rowNum×colNum` 标签、表格溢出独占新页、首段可共页、表头 `decideDrawHeader`、空数据占位、无页兜底空页）。
  - 组件分组：`pub struct GraphicsGroups { pub table: Option<usize>, pub header: Vec<usize>, pub detail: Vec<usize>, pub other: Vec<usize> }`；`pub fn group_graphics(panel: &PrintPanel) -> GraphicsGroups`（移植 `collectTableHeaderComponents`/`collectTableDetailComponents`/`collectOtherComponents`）。
  - 坐标：Graphics 一律 `to_point(mm) = mm * 2.8346457 * dpi_scale`，`dpi_scale = ctx.dpi>0 ? ctx.dpi/72 : 1`；字号 `font_size * dpi_scale`；plan 输出 pt（`pt = mm*K`），光栅后端再乘 `dpi/72`（见 Task 10）。为保持单一坐标，`build_plan_graphics` 只乘 K，不乘 dpi_scale；dpi_scale 由光栅后端处理。**注意**：源 Graphics 的 `dpiScale` 同时缩放坐标与字号，等价于光栅后端 `dpi/72` 整体缩放；PDF 路径用 `ctx.dpi=0`（dpi_scale=1）。
- 测试：移植 `PrintPanelGraphicsRendererTest` 的分页/多数据/表格溢出/表头固定/首页隐藏断言；`render_plan_graphics_golden.rs` 对多联（row=2,col=2,margin 非0）、表格溢出、首隐、表头固定、空数据输出 plan JSON 快照（坐标 4 位小数）。
- [x] Step 1: 写失败测试（plan JSON + 源断言）。
- [x] Step 2: 实现 `RenderPlan`/Graphics 分页/分组。
- [x] Step 3: 提交 `feat(print): add render plan and graphics pagination`。

**审查门：** 页槽公式与源一致（row→X、col→Y、边距配对）；溢出独占新页；首段共页；表头策略；空数据/兜底页；坐标单位；plan 确定性。

**风险：** `PrintPanelGraphicsRenderer` 的 `i` 重置与页计数边界；`extractTableRows` 的 `printTableDatas` 语义（Task 9 复用）。

---

### Task 8: LegacyPdf 分页（`render::legacy`）

**依赖：** Task 7（共享 `RenderPlan`/`DrawItem`）。

**Files:**
- Create: `crates/ol-print/src/render/legacy.rs`
- Test: 文件内单测；`crates/ol-print/tests/render_plan_legacy_golden.rs`

**Interfaces:**
- `pub fn build_legacy_layout(input: &RenderInput) -> LegacyLayout`：Task 9 的唯一 LegacyPdf 布局输入。逐物理页记录 `slots`（`data_index/current_page/total_page/print_left_pt/print_top_pt` + 有序 `LegacyEvent`）与 `fixed_overlays`；组件事件带 `model_index/x/y/w/h/role/table_row/data_index/total_page/current_page/table_sort`，表格矩形带 `table_model_index/几何/Header|Row{row_index,border_type}`。`build_plan_legacy` 的 `PagePlan.items` 在 Task 9 前为空。
- `pub fn build_plan_legacy(input: &RenderInput, fonts: &FontRegistry) -> Result<RenderPlan, AppError>`：移植 `CreatePdfUtil` 的布局/分页（不绘制）：
  - 页面尺寸：构造 `RenderInput` 前先调用 `ol_core::print::defaults::normalize(panel.print_attribute.clone(), Some(panel), None, None)`，用返回值取 `print_paper_width/print_paper_height` 计算 `page_w = attr.print_paper_width.unwrap_or(DEFAULT_PAPER_WIDTH) * K` 与 `page_h = attr.print_paper_height.unwrap_or(DEFAULT_PAPER_HEIGHT) * K`（`None` 字段已由 normalize 按「画布 → 面板 → 60×50」补全，**不得直接对 `Option` 做乘法**）；`K = 2.8346457`；`panel_height = panel.paper_height * K`；`s = effective_scale()`；`table_not_print_height / s`。
  - 每条数据：`col = i / row_num`；`i==0 || col==col_num` 新建页（`col=0,i=0`）；`row = i % row_num`；`print_left = (left_margin + row*(paper_w+row_margin))*K`；`print_top = (top_margin + col*(paper_h+col_margin))*K`（**row 控 X 用 RowMargin、col 控 Y 用 ColMargin**）；`i++`。
  - 组件坐标：`x = left/s + print_left`、`y = page_h - (top/s + print_top)`、`w=width/s`、`h=height/s`（**不乘 K**）；plan 统一左上原点时 `y_lt = top/s + print_top`。
  - `panel_min_y = (top_margin + ((i-1)/row_num)*(paper_h+col_margin))*K + panel_height`。
  - 分组：sys（`box` 且 `is_fix==1`；varText 内容 `$P{key}` 且 key 在系统参数）、table、tableHeader（矩形条件）、header、footer（按 top 排序）；表格追加进 header。
  - 表格分页：`init_table_y=top/s`、`header_h=pre_value/s`、`detail_h=model_h-header_h`、`y1=page_h-(top/s+print_top)`、`first_page_hidden==1` 首页 `y1+=header_h`；行溢出判定、`tableIndex`、`lastTablePage`、`currentPage++`、必要时 `new_page`、`calculatePagination`、`i++`、重画 sys 组件；行边框策略 FOUR/THREE/NO_BOTTOM/ONLY_LEFT_RIGHT；表头绘制/隐藏。
  - footer 分页：currentPage==1、lastTablePage、其他页的 `modelY` 调整与分页条件（按源 `drawFooter`）。
  - `Page X of Y`/`totalPage` 预计算（`isNeedTotalPageByMpu` 遍历 modelParameterList，null 守卫按源；Rust 用 Option 安全遍历）。
  - `applyPageRotation`：`Integer.parseInt(print_orientation)` 成功即原样透传（不限 0/90/180/270，如 `360`），失败→0；全部页面同一角度。
- 测试：移植 `CreatePdfUtilTest` 14 个用例（空模板、缺 printAttribute、单 box、多数据分页、table、Golden Master 快照、旋转、表头固定/隐藏、totalPage、确定性）的布局断言（页面数/页面尺寸/坐标）；覆盖横向（row=2,col=1）与纵向（row=1,col=2）表格溢出复用槽位；`render_plan_legacy_golden.rs` 对多联（row=2,col=2,margin 非0）、表格溢出复用槽位、footer 分页、首页隐藏、旋转输出 4 位小数 plan JSON。
- [x] Step 1: 写失败测试（plan JSON + 源断言）。
- [x] Step 2: 实现 LegacyPdf 分页。
- [x] Step 3: 提交 `feat(print): add legacy pdf pagination plan`。

**审查门：** 多联公式（row/col 与边距配对）；组件坐标不乘 K；表格溢出复用页槽（横向与纵向）；footer/总页数；orientation parseInt 透传；与源逐行差异说明；plan 确定性。

**风险：** `CreatePdfUtil` 的 `ctx.i`/页槽在表格溢出时重置；`panelMinY` 与 `availableBottom` 比较边界；footer 三页态逻辑复杂（以源测试与 plan Golden 固化）。

---

### Task 9: 组件绘制项与数据绑定（`render::ops`）

**依赖：** Task 7/8、Task 5/6、`ol_core::print::data`。

**Files:**
- Create: `crates/ol-print/src/render/ops.rs`、`color.rs`、`image.rs`
- Test: 文件内单测；`crates/ol-print/tests/render_ops_golden.rs`

**Interfaces:**
- Produces:
  - `pub struct RectPt { pub x: f32, pub y: f32, pub w: f32, pub h: f32 }`（左上原点）。
  - `pub struct StrokeStyle { pub width: f32, pub color: Rgba, pub dash: Option<Vec<f32>> }`；`pub type Rgba = [u8; 4]`。
  - `pub enum DrawItem { Rect { rect: RectPt, fill: Option<Rgba>, stroke: Option<StrokeStyle>, radius: f32 }, Line { from: (f32,f32), to: (f32,f32), stroke: StrokeStyle }, Path { commands: Vec<PathCommand>, fill: Option<Rgba>, stroke: Option<StrokeStyle> }, Text { layout: TextLayout, color: Rgba }, Image { rect: RectPt, image: image::RgbaImage }, Barcode { rect: RectPt, image: image::RgbaImage, text: Vec<TextLayout> }, TableBorder { rect: RectPt, border_type: BorderType, stroke: StrokeStyle } }`；`PathCommand::{MoveTo(f32,f32), LineTo(f32,f32), CubicTo(f32,f32,f32,f32,f32,f32)}`。
  - `pub fn color_from_str(value: &str) -> Option<Rgba>`（`#RGB`/`#RRGGBB`/`#AARRGGBB`?/颜色名/空→黑；对齐 `AutoPrintUtil.getPlainColor`；解析失败→黑 + `warn!` 一次）。
  - `pub fn emit_label(input, label: &LabelPlan, mode: LabelEmitMode, fonts) -> Result<Vec<DrawItem>, AppError>`：Graphics 分页段 → 绘制项，按源 Graphics 渲染器的组件顺序与坐标生成；`needPrint` 空白=打印、仅 `"Y"` 打印（复用 `ol_core::print::model::should_skip_print`）。`LabelEmitMode { page_index, total_pages }` 承载物理页上下文：源 `drawPage` 把 `$P{currentPage}` 绑定为物理页序号 + 1、`$P{totalPage}` 绑定为计划总页数（`LabelPlan` 只有标签分段信息，故由 `build_plan_graphics` 一并传入）。
  - `pub fn emit_legacy_page(input, page: &LegacyPageLayout, fonts) -> Result<Vec<DrawItem>, AppError>`：LegacyPdf 物理页 → 绘制项。按 `slots` 顺序遍历 `LegacyEvent`：`Component` 按 `role`（sys/normal/tableHeader/tableCell）与 `data_index/total_page/current_page/table_sort/table_row` 做 `$P/$T` 与 LegacyPdf JS 绑定；`TableRect`（Header/Row+border_type）映射 `DrawItem::TableBorder`（表头矩形用 `Rect`+描边）；页末按出现顺序追加 `fixed_overlays`（源第 1 页 APPEND 语义）。
  - **绘制项装配（强制）**：Task 9 完成时 `build_plan_graphics` 必须用 `paginate_graphics` + `emit_label` 填充每页 `PagePlan.items`，`build_plan_legacy` 必须用 `build_legacy_layout` + `emit_legacy_page` 填充每页 `items`（含 `fixed_overlays`）；仅无组件模板、或组件全部被 `needPrint` 跳过/图片条码解码失败的模板允许空 items。空 items 不得留到 Task 10/11。
  - 文本：`resolve_text` 复用 `ol_core::print::data`（`$P/$T` 替换、`text` 前缀截断、实体清理）；动态类型（`barcode/qrcode/varText/dynImage`）在 LegacyPdf 追加 `JsExpressionEvaluator.transform_str`（系统变量组件源不调用 JS）；Graphics 不调用 JS（按规格）。LegacyPdf 的 `text` 在绘制阶段统一截断 5 码元前缀并清理实体，表格表头/详情单元格同样应用（源 `drawModelToPdf`）；Graphics 表格内 `text` 按源保持原样。
  - 图片：`image` 用 `codeText` 文件名（`<工作目录>/pdfimg/<yyyy-MM-dd>/`，与 fonts 无关；LegacyPdf 先查文件后回退 `preValue` Base64，Graphics 仅用 `preValue` Base64）或 base64；`dynImage` 用解析后的 `codeText` base64；解码失败静默跳过 + `warn!`；`needPrint` 空白→Y。
  - 条码/二维码：`codeFormat` 映射 BarcodeFormat（默认 CODE_128）；QR ECC `qrErrorLevel`（H/L/M/默认 Q）；目标尺寸按模式换算：Graphics `toPoint(codeWidth/s)`、LegacyPdf `codeWidth/s`（非正时回退组件宽高）；`barCodeFontPaddingType`；`textSize=codeTextSize/s`（LegacyPdf 按源整数除法截断）；`staticBarcode/staticQrcode` 不做 `$P/$T`；`render_barcode`/`encode_matrix`+`render_matrix_image` 产物转 `DrawItem::Barcode`。
  - 背景/边框：背景非空且≠`#FFFFFF` 时对 arrow/breakeLine/circle/circleRectangle/ellipse 只设填充色，其余填充矩形；边框 `border==true` 时 `border=max(borderWidth/s,0.2)`，仅 line/arrow/breakeLine/circle/circleRectangle/ellipse/table/box 设线宽；非实线→虚线 `[border*2]`、phase 2（plan 中 `dash=Some([border*2, border*2])`，后端实现 phase）。
  - 线/框/圆角/圆/椭圆/波浪线/箭头按源 `drawModelToPdf` 的几何（规格 §5 组件绘制）。
- 测试：`render_ops_golden.rs` 覆盖每种组件 + 两种坐标模式的 `DrawItem` JSON（坐标/颜色/线宽/虚线/条码文字段）；移植 `PrintPanelGraphicsRendererTest` 的 needPrint=N 整组跳过、varText 替换、fontVAlign、表格边框断言；`should_parse_colors_like_source`；`should_skip_bad_images_and_barcodes`；断言含可绘制组件的模板下两种模式 `PagePlan.items` 非空、多页时逐页归属正确、`fixed_overlays` 落在第 1 页。
- [x] Step 1: 写失败测试（ops JSON + 源断言）。
- [x] Step 2: 实现 ops/颜色/图片/条码转换。
- [x] Step 3: 提交 `feat(print): emit component draw ops with data binding`。

**审查门：** 组件顺序；needPrint 跳过位置（背景/边框也跳过）；`$P/$T` 复用 P3a 语义；JS 仅 LegacyPdf 且系统变量组件不求值；LegacyPdf 表格内 `text` 前缀截断/实体清理（Graphics 保持原样）；static 组件不绑定；图片/条码失败不中断；颜色解析；无 panic。

**风险：** `text` 前缀截断与实体清理的重复/顺序；表格内组件 y 偏移与 `$T` 表头取值；`textToOutlines` 未接入（规格，不实现）；`DrawItem::Text` 本身无旋转/样式字段，Task 10 已通过 `TextLayout.fonts/style` 扩展承接旋转与样式（P-115/P-118），Task 11 PDF 后端已消费同一元数据（P-119）。

---

### Task 10: 光栅后端（`raster`）

**依赖：** Task 9。

**Files:**
- Create: `crates/ol-print/src/raster/mod.rs`、`canvas.rs`、`text.rs`
- Test: 文件内单测；`crates/ol-print/tests/raster_golden.rs`

**Interfaces:**
- Consumes: `RenderPlan`/`DrawItem`（`TextLayout` 携带字体字节、TTC 面索引与粗斜体/下划线/旋转/组件盒元数据）、`tiny-skia`、`cosmic-text`（`SwashCache`、`fontdb`）、`image`。
- Produces:
  - `pub fn render_plan(plan: &RenderPlan, dpi: f32) -> Result<Vec<image::RgbaImage>, AppError>`：`scale = dpi/72`（`dpi<=0→96`）；页面像素 `round(pt*scale)`；每页独立 `Pixmap`（白底）；按 `DrawItem` 绘制；返回 RGBA 页列表。
  - `canvas`：矩形填充/描边、圆角（半径 clamp 到 min(w,h)/2）、椭圆、线（含 dash phase）、路径（move/line/cubic）、箭头三角、波浪线（Bezier）、表格边框（FOUR/THREE/NO_BOTTOM/ONLY_LEFT_RIGHT）、图片绘制（缩放/拉伸、alpha 混合）、条码位图绘制。
  - `text`：字体资产随 `TextLayout.fonts` 提供（Task 3 扩展，`render_plan` 不接收注册表）；用 `FontSystem::db_mut().load_font_source(Source::Binary(bytes))` 加载并按 `face_index` 取 `fontdb::ID`（按 `FontId` 缓存），`SwashCache::get_image` 按 `CacheKey { font_id, glyph_id, font_size_bits, x_bin, y_bin, font_weight, flags }` 栅格化；按 `GlyphRun` 的 x/y 合成 alpha；粗体=描边+填充（先填充 mask，再按 `font_size/20` 描边轮廓，宽度与 PDF `FILL_STROKE` 一致）；斜体=shear 0.25 变换；下划线=线；旋转=围绕基线/盒子变换（rot 0/90/180/270，按 `TextLayout.style` 的组件盒原点反推）。
  - 字体缺失时使用系统 `arial.ttf`（ASCII）；仍缺则跳过文本并 `warn!` 一次；不 panic。
- 测试：`raster_golden.rs` 对固定小画布（如 200×100）的每种图元/文本/条码输出 PNG 像素哈希（逐像素 0 容差）；移植 `PrintPipelineGoldenImageTest` 的语义断言（needPrint=N 与移除组件一致、`preValue=null` 不抛异常且两次一致、确定性）；`should_render_blank_page`；`should_scale_with_dpi`（96/203 页面像素尺寸）。
- [x] Step 1: 写失败测试（PNG Golden + 语义断言）。
- [x] Step 2: 实现画布/图元/文本栅格化。
- [x] Step 3: 提交 `feat(print): add tiny-skia raster backend`。

**审查门：** 像素确定性；坐标/缩放；dash/虚线；alpha；文本基线/旋转；粗斜体模拟与 plan 一致；缺失字体降级；无 panic；内存（大 DPI 页缓冲）。

**风险：** swash 的 `CacheKey` 构造与 `font_weight`（用 `fontdb::Weight::NORMAL`）；字形 hinting 默认导致跨版本差异（Golden 绑定版本）；cosmic-text 与 fontdb 字体 ID 缓存（已按编译版本核对：cosmic-text 0.19 使用 fontdb 0.23，workspace 同步钉 0.23）；tiny-skia 抗锯齿固定开启并由像素 Golden 固化（设计原文「关闭抗锯齿」不采用，避免矢量图形锯齿；差异见 P-118）。

---

### Task 11: PDF 后端（`pdf`）

**依赖：** Task 9（与 Task 10 可并行，共享 `RenderPlan`）。

**Files:**
- Create: `crates/ol-print/src/pdf/mod.rs`、`font.rs`、`draw.rs`、`summary.rs`
- Test: 文件内单测；`crates/ol-print/tests/pdf_golden.rs`

**Interfaces:**
- Consumes: `printpdf::{PdfDocument, PdfPage, Op, ParsedFont, PdfFontHandle, TextItem, XObjectTransform, RawImage, Line, Rect, Color}`、`FontRegistry`。
- Produces:
  - `pub fn render_pdf(plan: &RenderPlan, fonts: &FontRegistry) -> Result<Vec<u8>, AppError>`：每 `PagePlan` 建 `PdfPage::new(Mm(page_w/ K), Mm(page_h/K), ops)`；plan 左上原点 → PDF 左下 `y = page_h - y`；`PagePlan.rotation` → 页面 `/Rotate`。
  - 字体：`ParsedFont::from_bytes(bytes, face_index, &mut warnings)`；失败/无字节 → `PdfFontHandle::Builtin(BuiltinFont::Courier)` + `warn!`；成功 `doc.add_font` → `PdfFontHandle::External(id)`；字体缓存按 `FontId` 复用（同一文档内）。
  - 文本：`StartTextSection` + `SetFont` + `SetTextMatrix`（旋转/斜体 shear）+ `ShowText { items: vec![TextItem::GlyphIds(Vec<Codepoint>)] }`；`Codepoint::with_cid(gid, offset, text)` 的 `offset` 为千分之一字号（正数向左移动），按 `advance` 与目标宽度差计算；`SetCharacterSpacing`（letterSpacing）；`SetTextRenderingMode(FillStroke)` + `SetOutlineThickness`（粗体）；`SetOutlineColor`；下划线 `DrawLine`；行 y 基线转换。
  - 图片：`image::RgbaImage` → `printpdf::RawImage { pixels: RawImageData::U8(rgba), width, height, data_format: RawImageFormat::RGBA8, tag: vec![] }`（按 printpdf 源码的格式枚举名）→ `add_image` → `UseXobject { transform: XObjectTransform { translate_x, translate_y, dpi: Some(300.0), scale_x, scale_y, .. } }`；条码位图同路径。
  - 形状：`DrawRectangle`（填充/描边/圆角用 `Line` + 贝塞尔或 `DrawPolygon`）、`DrawLine`、`DrawPolygon`、`SetLineDashPattern`、`SetOutlineThickness`、`SetFillColor`/`SetOutlineColor`；椭圆/波浪线用贝塞尔近似（固定分段数 64，Golden 固化）。
  - `pub struct PdfSummary { pub pages: usize, pub page_sizes: Vec<(f32,f32)>, pub rotation: Vec<i32>, pub ops: Vec<usize>, pub images: usize, pub fonts: Vec<String>, pub text_runs: usize }`；`pub fn summarize(bytes: &[u8]) -> Result<PdfSummary, AppError>`：用 printpdf `PdfDocument::parse` 回读（或构建时记录）生成摘要；测试用。
- 测试：`pdf_golden.rs` 对固定用例断言页面数/页面尺寸/旋转/ops 数/图片数/字体名/文本 run 数并比对 JSON Golden；移植 `CreatePdfUtilTest` 的 Golden Master 语义（空模板单页、box/line/circle/ellipse/arrow/breakeLine/circleRectangle、旋转 90/180/270、表格多行分页、表头固定/隐藏、totalPage、确定性）；`should_fallback_to_courier_when_font_missing`；`should_embed_ttf_and_draw_glyph_runs`；`should_render_images_and_barcodes_as_xobjects`；`should_not_panic_on_empty_plan`。
- [x] Step 1: 写失败测试（先验证 printpdf 0.13.4 的字体/TextItem/XObject API 可编译，必要时用 `spikes/office-smoke` 做探针）。
- [x] Step 2: 实现 PDF 后端与摘要。
- [x] Step 3: 提交 `feat(print): add printpdf backend`。

**审查门：** printpdf API 用法（`ParsedFont`/`TextItem::GlyphIds(Codepoint)`/`XObjectTransform`/`RawImageData::U8`）；页面坐标/旋转；字体嵌入与子集（保存自动）；粗斜体矩阵；虚线；图片 DPI/缩放；PDF 结构确定（元数据/时间不进入摘要）；无 panic。

**风险：** printpdf 0.13.4 是较新 API，`TextItem::GlyphIds`/`RawImageData`/`RawImageFormat` 的枚举名可能需按源码调整（以编译为准）；字体子集与 glyph id 重编号；`XObjectTransform` 的 300 DPI 与像素尺寸；PDF 内容流差异（结构摘要而非字节）。

---

### Task 12: pdfium/resvg 光源（`source`）

**依赖：** Task 1（可与其他任务并行）。

**Files:**
- Create: `crates/ol-print/src/source/mod.rs`、`pdf.rs`、`svg.rs`、`pdfium.rs`（动态库绑定）
- Test: 文件内单测；`crates/ol-print/tests/source_golden.rs`

**Interfaces:**
- `pub fn rasterize_svg(svg: &[u8], width_px: u32, height_px: u32) -> Result<image::RgbaImage, AppError>`：`usvg::Tree::from_data`（字体数据库可选：`usvg::Options { fontdb, .. }`）；`resvg::render` 到 `tiny_skia::Pixmap`；错误文案 `SVG 解析失败: {msg}`/`SVG 渲染失败`；尺寸上限 10000×10000。
- `pub fn rasterize_pdf(pdf: &[u8], dpi: f32, pdfium_dir: Option<&Path>) -> Result<Vec<image::RgbaImage>, AppError>`：`pdfium-render` 动态绑定（`Pdfium::bind_to_library(Pdfium::pdfium_platform_library_name_at_path(dir))`）；页数上限 100；按 `dpi` 渲染每页为 RGBA（`PdfRenderConfig::new().set_target_width`/`set_target_height`）；错误文案 `PDF 渲染失败: {msg}`/`pdfium 动态库未找到: {path}`；未绑定/缺库返回 `AppError::internal`，不 panic。
- 测试：`source_golden.rs`：SVG 小样例（矩形+文字）像素 Golden；无效 SVG 错误；超大尺寸错误；PDF 用 Task 11 生成的 PDF 回读（`pdfium.dll` 存在时渲染并断言页面数/尺寸；缺失时 `#[ignore]`/skip 并记录原因，不伪造通过）；绑定错误路径。
- [x] Step 1: 写失败测试（先验证 pdfium-render 动态绑定与 resvg API）。
- [x] Step 2: 实现光源与错误。
- [x] Step 3: 提交 `feat(print): add pdfium and resvg raster sources`。

**审查门：** pdfium 动态库路径/绑定生命周期；资源释放（PdfDocument 生命周期）；错误文案；尺寸/页数上限；SVG 字体处理；无 panic。

**风险：** pdfium.dll 获取（`data/pdfium`，gitignore；`scripts/fetch-pdfium.ps1` 下载 8179 版本）；pdfium-render 0.9.8 的 API（`bind_to_library`/`PdfDocument::load_mem`/`render`）；resvg 0.51 的 `usvg` 字体选项。

---

### Task 13: 预览渲染、端到端验收与 parity

**依赖：** Task 1–12。

**Files:**
- Create: `crates/ol-print/src/preview.rs`、`crates/ol-print/tests/render_acceptance.rs`
- Modify: `docs/parity/README.md`、`docs/build-notes.md`、`docs/specs/03-print-domain.md`（若实测偏差）、`crates/ol-print/tests/fixtures/render/README.md`
- Create: `docs/superpowers/plans/` 本计划勾选进度（不提交 SDD 工作区）

**Interfaces:**
- `pub fn render_preview(panel: &PrintPanel, datas: &[PrintData], ctx: &PdfPrintContext, fonts: &FontRegistry, content_to_pdf: bool, dpi: f32) -> Result<image::RgbaImage, AppError>`：
  - `content_to_pdf=true` → `build_plan_legacy`（页面 = printAttribute 纸尺寸）；`false` → `build_plan_graphics`（页面 = A4 595×842pt，除非调用方提供 panel 尺寸）；`dpi<=0→96`（源 `PdfPreviewRenderer` 默认 96）。
  - 只渲染第一页（`render_plan` 的首页），空计划返回白底单页。
- 验收内容：
  - 全量 Golden：`render_golden_manifest`、`font_golden`、`text_layout_golden`、`js_expr_golden`、`barcode_text_golden`、`barcode_image_golden`、`render_plan_graphics_golden`、`render_plan_legacy_golden`、`render_ops_golden`、`raster_golden`、`pdf_golden`、`source_golden` 全通过。
  - 源项目只读复核：`git -C E:\projects\opti-label status --porcelain` 前后一致；`%TEMP%` 清理。
  - 门控项：pdfium 缺库时记录跳过原因（不伪造）；系统字体缺失时记录。
  - parity 登记（编号以开工时最新编号为准：2026-12-25 整改计划已占用 P-83～P-99，残留收尾追加 P-100，故从 P-101 起续写，状态 `待 P6 签收`；原预留 P-83～P-96 标签不得复用）：字体名/TTC/系统回退与源 AWT 差异；任意字体回退确定性（源 HashMap 顺序）；文本代理对/UTF-16 截断（与 P-63 同口径）；JS 表达式 exp4j 子集与数值格式；条码库编码差异（rxing/barcoders vs ZXing/JBarcode/Barbecue/Barcode4J）；条码位图去白边/缩放差异（PNG 自建基线）；PDF 结构非字节一致（printpdf vs PDFBox）；光栅像素自建基线（tiny-skia vs AWT）；预览不经过 PDFBox（直接 plan + 光栅）；pdfium 版本/动态库分发；Graphics 页面尺寸/策略（A4 默认）；字体缺失时内置 ASCII 回退（PDF Courier/光栅 Arial）；`textToOutlines` 未接入（源无调用）；多线程/缓存不改变输出。
  - 文档：`docs/build-notes.md` 追加 P3b Golden 生成方法/字体 SHA256/pdfium 下载；`docs/specs/03-print-domain.md` 记录实测偏差（若有）；`crates/ol-print/tests/fixtures/render/README.md` 记录字体与工具链。
- 验收命令：
  ```powershell
  powershell -NoProfile -File scripts\gen-p3b-goldens.ps1 -Verify
  cargo fmt --all -- --check
  cargo clippy --workspace --all-targets -- -D warnings
  cargo test -p ol-print
  cargo test --workspace
  cargo build --workspace
  git diff --exit-code -- crates/ol-print/tests/fixtures/render
  ```
- [x] Step 1: 实现预览接口与端到端测试。
- [x] Step 2: 全量验证并记录输出/耗时/跳过原因。
- [x] Step 3: 提交 `docs(print): record p3b parity golden provenance and verification`（可拆 `test(render)`/`docs(render)`）。

**审查门：** 全阶段终审；无 Must-Fix 遗留；Golden 可复现；parity 无漏记；源项目只读；无 `unwrap/expect/panic`；无 `Co-Authored-By`；字体/工具链版本记录完整。

**风险：** 系统字体差异导致跨机器 Golden 失效（记录并跳过）；pdfium 版本；长表格渲染耗时/内存；printpdf 子集化差异。

---

## 任务依赖与执行顺序

```
Task 1 (ol-print 骨架 + Java Golden harness)
  ├─ Task 2 (fonts) → Task 3 (text) → Task 4 (js expr)
  │                                  └─ Task 5 (barcode text) → Task 6 (barcode encode/render)
  │                                                                 └─ Task 7 (RenderPlan/Graphics) → Task 8 (LegacyPdf) → Task 9 (ops)
  │                                                                                                      ├─ Task 10 (raster) ┐
  │                                                                                                      └─ Task 11 (pdf)    ├→ Task 13 (preview/acceptance)
  └─ Task 12 (pdfium/resvg，独立，可并行) ────────────────────────────────────────────────────────────────┘
```

- 串行关键路径：1 → 2 → 3 →（4/5 可并行）→ 6 → 7 → 8 → 9 →（10/11 可并行）→ 13；12 可与关键路径并行。
- 每个任务结束跑全量 `fmt/clippy/test workspace`；任务内先跑目标测试快速迭代。任务失败即停止后续批次并修复。

## SDD 工作区约定（`.superpowers/sdd/`）

- 本次计划工作区：`.superpowers/sdd/p3b-render-pdf/`（`.superpowers/sdd/.gitignore` 为 `*`，全部不入库）。
- 文件：`progress.md`（任务/实现者/状态/提交号/测试摘要/审查结论/阻塞项）、`task-XX-report.md`、`task-XX-review.md`、`golden-provenance.md`（字体路径/SHA256、JDK/printpdf/tiny-skia/cosmic-text 版本、Java Golden 生成命令与输出树 SHA256）。
- 流程：实现者完成任务 → `progress.md` 标记待审 → 独立审查者写 `review` → 必须修复项修复并回归 → 审查通过后回写 `progress.md` 并提交代码（提交只含仓库代码/文档/fixtures，不含 `.superpowers/sdd`）。

## Self-Review（计划自查）

- **规格覆盖**：§5 布局/分页/组件绘制/字体 → Task 7–11；§5 字体策略 → Task 2；§6 条码格式/校验位/文字分组/各库细节 → Task 5/6；§7 渲染策略矩阵/预览 → Task 13（P3c 承接策略矩阵）；§8 JS 表达式 → Task 4；pdfium/resvg → Task 12；两坐标模式 → Task 7/8。设计文档 P3b 验收（像素/PDF 结构 Golden、两模式）→ Task 10/11/13。
- **类型一致性**：`FontId`/`FontRegistry`（Task 2）→ Task 3/6/9/10/11；`TextLayout`/`GlyphRun`（Task 3）→ Task 10/11；`BarcodeImage`/`RenderedTextSegment`（Task 6）→ Task 9/10/11；`RenderPlan`/`DrawItem`（Task 7）→ Task 8/9/10/11/13；`PdfSummary`（Task 11）→ Task 13；`rasterize_pdf/svg`（Task 12）→ Task 13。
- **命令可执行性**：`cargo test` 全部单过滤参数或包级；脚本 5.1 兼容（`powershell -NoProfile -File`，无 `pwsh`）；字体路径与 pdfium 路径可配置。
- **关键事实已核实**：printpdf 0.13.4 API（`PdfDocument::new/add_font/with_pages/save`、`ParsedFont::from_bytes(bytes,index,warnings)`、`PdfPage::new(Mm,Mm,ops)`、`Op`、`XObjectTransform`、`RawImage`）；tiny-skia 0.12 与 resvg 0.51 共用；cosmic-text 0.19 `SwashCache::get_image(font_system, CacheKey)`；barcoders 2.0 码制清单；rxing 0.9.4 encoders；源 `BarcodeTextLayout` 常量与 `ReadFontsUtils` 逻辑。
- **风险/待确认**：见下节；若用户不批准新依赖/新 crate/系统字体策略/pdfium 下载，需要先调整对应任务范围再开工。

## 待确认问题（需 Chief/用户决定）

1. **新 crate `ol-print`**：P3b 新建（依赖 `ol-core`），P3a 的 `ol-core::print` 指令域保持不动；是否同意？
2. **新依赖**：`printpdf 0.13.4`（`default-features=false`）、`tiny-skia 0.12`、`cosmic-text 0.19`、`fontdb 0.23`、`ttf-parser 0.25`、`barcoders 2.0`、`pdfium-render 0.9.8`、`resvg 0.51` 是否批准？
3. **测试字体**：使用本机 `C:\Windows\Fonts\arial.ttf` 与 `simsun.ttc`，Golden 记录 SHA256；字体缺失时像素 Golden 跳过并记录，不打包字体。是否接受？
4. **pdfium DLL**：从 `bblanchon/pdfium-binaries` 下载 8179 版本到 `data/pdfium/`（gitignore），测试缺库时跳过 PDF 光栅用例并记录。是否批准下载/分发方式？
5. **像素 Golden 容差**：同机同版本 0 容差；跨机器/字体版本变化视为环境不匹配并跳过（记录）。是否接受？
6. **PDF 验收**：页面几何/页面数/旋转/字体/图像/操作摘要的 JSON Golden，不要求与 PDFBox 字节一致。是否接受？
7. **条码缺失码制**：Task 6 一次性完成全部自实现码制（Code11/MSI/Standard 2 of 5/POSTNET/Royal Mail CBC/USPS IM/UCC/EAN-128/GS1-128/Code39/93 Extended/BOOKLAND）；若工作量超预期，是否允许在任务内按码制拆分提交但验收仍以全量测试为准？
8. **预览口径**：`render_preview` 走 plan + 光栅（不生成 PDF 再回读），与源 `PdfPreviewRenderer`（PDFBox 渲染 PDF）不同；是否为预览像素基线的偏差记录 parity 即可？
