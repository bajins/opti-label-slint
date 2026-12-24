# P3a 打印指令域 Implementation Plan (R2)

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development（推荐）或 superpowers:executing-plans 逐任务执行。步骤使用 checkbox（`- [ ]`）跟踪：每任务 = 独立测试周期 + 独立审查门；先写失败测试/Golden → 实现 → 通过 → 独立审查 → 全量回归 → 提交。
>
> **修订记录（2026-12-24，R1）：** 按代码审查员意见逐条修订：Golden 生成改用 `target\classes` + 解压 `BOOT-INF/lib`；JSON 夹具改由 Java 解码 XML 产出；补 `is_fix` 与列表默认 `[]`、消除 `PartialEq` 自相矛盾；`cargo test` 单过滤、PowerShell 5.1 兼容；补空模板不发送、UTF-8 lossy、HashMap 遍历顺序、`staticBarcode/staticQrcode`、表头 `$T` 口径；错误文案改为源 `打印服务异常:`；对象键序改用 `serde_json/preserve_order`；Golden 强制注入六个日期变量；并处理全部建议项。修订回执见 `.superpowers/sdd/p3a-print-instructions/review-r1-response.md`。

**Goal:** 在 P0–P2 地基之上交付打印指令域：`ol-core` 的 `PrintPanel`/`PrintModel` 等模板模型、XML/JSON/YAML 三解码器与格式分派、`$P{}`/`$T{}` 数据绑定与表格分页计划、ZPL/TSPL/EPL/ESC-POS 四指令生成器、设计器保存前模板校验；`ol-app` 的 winspool RAW 发送与系统打印机枚举（替换 `EmptyPrinterLister`）。验收为四类指令输出与源 Java fixtures/Golden 逐字节对齐。

**Architecture:** `ol-core` 保持纯逻辑与数据层：新增 `print` 模块（`model`、`context`、`decode`、`data`、`plan`、`instruction`、`dispatch`、`validate`），不依赖 Slint/Windows；Java 数值语义集中到 `javacompat::floatdec`（`BigDecimalUtil` 与 `Float/Double.toString`）。`ol-app` 只新增 `winspool.rs`（Windows FFI，模块级 `#[allow(unsafe_code)]`），实现 `PrinterLister` 与 `RawPrinterBackend`；指令 Provider/队列/打印任务属于 P3c，不进入本阶段。Golden 由 `tools/java-golden/PrintGoldenGen.java` 读取源项目**只读**的 `target\classes`（未混淆应用类）编译运行，依赖 jar 从 fat jar 的 `BOOT-INF/lib` 解压到 `%TEMP%`（不写源项目），生成 fixtures 后入库。

**Tech Stack:** Rust 1.100（MSVC，edition 2024）、`serde`/`serde_json`（开启 `preserve_order`，见 Task 5）/`serde_yaml`（已有）、`roxmltree`（新增，纯 Rust DOM，禁 DTD/外部实体）、`bigdecimal`（新增，纯 Rust 十进制运算，实现 `BigDecimalUtil` 精确语义）、`image`（`ol-core` 新增 workspace 依赖，仅指令图片转单色位图需要 png/jpeg/bmp）、`windows 0.62`（`Win32_Graphics_Printing`、`Win32_Foundation`）；JDK 25 + 源项目 `target\classes` 与 fat jar 内 `BOOT-INF/lib` 依赖仅用于生成 Golden。

**Spec:** `docs/specs/03-print-domain.md`（顶部「审核修订」优先，重点 §3、§4）、`docs/specs/05-javacompat.md`、`docs/specs/06-ui-capabilities.md`、`docs/superpowers/specs/2026-12-19-opti-label-rust-slint-design.md`、`docs/superpowers/plans/2026-12-21-opti-label-master-roadmap.md`、`docs/reviews/2026-12-21-design-review-print.md`（M1/M2/m1/m2/m8 已并入本计划）。源 Java 项目 `E:\projects\opti-label` 只读，是语义唯一事实来源；规格与 Java 冲突时按 Java 实测并同步修订规格。

## Global Constraints

- 只写入 `E:\projects\opti-label-slint` 与 `%TEMP%`（`C:\Users\bajins\AppData\Local\Temp`）；源项目 `E:\projects\opti-label` 只读，禁止编译（`mvn`/`javac` 输出到源目录）。
- 提交规范：Conventional Commits（`<type>(<scope>): <subject>`）；**禁止 `Co-Authored-By` 行**。
- 库代码禁止 `unwrap()/expect()/panic!`（测试除外）；错误统一 `ol_core::error::AppError`；解码器对齐源语义返回 `Option<PrintPanel>`（失败 `warn!`），分派/发送边界转 `AppError`（`模板解析失败`、`不支持的模板格式: {format}`；发送异常包装用源文案 `打印服务异常:`——源 `ZplPrintProviderImpl.java:80`，TSPL/EPL/ESC-POS/OPTI_LABEL 同，内层 `InstructionPrintUtil` 为 `Print fail: {getErrMsgByException}`；P3a 由 `send_instruction_frames` 固化唯一一层 `打印服务异常:` 前缀，P3c 的 Provider 原样透传（`模板解析失败` 同样透传），不得重复包装）。
- 所有字符串空白/裁剪判定复用 `ol_core::javacompat::str::{java_trim, java_is_blank, java_is_whitespace}`；不得用 Rust `trim()`/`is_blank()` 替代；Java `Float.toString`/`BigDecimalUtil` 语义只经 `javacompat::floatdec`，不得在生成器中用裸 `f32` 四则运算替代。
- 指令输出为 UTF-8 字节；**逐字节**与 Java Golden 一致（换行统一 `\n`；生成器不得追加或省略末尾换行）。ESC/POS 是“可读标记文本”（`ESC @`、`GS k ...` 字符串），不是原始控制字节（评审 m1）。
- 每个任务结束必须：`cargo fmt --all`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace` 通过，再提交。
- 构建命令前设置环境（Windows PowerShell 5.1 与 PowerShell 7 通用；本机只有 5.1，脚本与命令一律 5.1 兼容写法，脚本用 `powershell -NoProfile -File` 按默认执行策略调用，**不用 `pwsh`**）：
  ```powershell
  $env:PATH = "$env:TEMP\optilabel-tools\cmake\bin;$env:TEMP\optilabel-tools\nasm;$env:PATH"
  $env:PERL = "$env:TEMP\optilabel-tools\strawberry\perl\bin\perl.exe"
  $env:LIBCLANG_PATH = "$env:TEMP\optilabel-tools\libclang\clang\native"
  ```
  Git Bash 下等价于 `PATH="$TEMP/optilabel-tools/cmake/bin:$TEMP/optilabel-tools/nasm:$PATH"`、`PERL="$TEMP/optilabel-tools/strawberry/perl/bin/perl.exe"`、`LIBCLANG_PATH="$TEMP/optilabel-tools/libclang/clang/native"`（见 `CLAUDE.md` §4、`docs/build-notes.md` §2/§4）。
- 测试使用 `%TEMP%/ol-*-<pid>-<seq>` 独占目录并在结束清理；测试禁止共享状态；不依赖固定源项目路径的测试应跳过并记录原因，显式配置的源路径只读。
- 注释中文；文件头说明设计意图；方法注释说明每个形参；注释禁止引用文档章节编号；导入使用短类名，禁止行内全限定路径。
- Golden 夹具以源 Java 实测为准：不得手写“期望输出”冒充 Java 结果；若发现源行为与规格/评审冲突，先记录 `docs/parity/README.md` 并同步修订规格，再实现。

## Review Focus（全阶段审查要点）

1. **字节级一致**：生成器头尾、空格、逗号、引号、字段顺序、大小写、`\n`、转义（ZPL `\&`、TSPL `\\`/`\"`、EPL `""`、ESC/POS 字符框）必须与 Golden 完全相同；任何“看起来等价”的简化都判不通过。
2. **Java 数值语义**：`BigDecimalUtil.add/sub/mul/div/round`（`Float.toString` → `BigDecimal` → `floatValue`，HALF_UP，除法 10 位，除零报 `除数不能为0`）与 `Math.round`（floor(x+0.5)，NaN→0、±Inf/溢出→MAX/MIN）不得被 `f32`/Rust `round()` 替代；`Float.toString` 的整数值 `.0` 与科学计数阈值必须对齐（Task 2/5–10）。
3. **模型/解码可空与默认值**：`PrintModel` 基本类型默认 0/false（含 `is_fix`）、包装类型 `Option`；`PanelDataSource.datasets`、`PanelDataset.fields/calcFields` 默认 `[]`；XML 空值跳过、`isFix` 缺省 1、`tableTextFirstShow` 缺省 0、px→mm `round(px*2540/7200/scale)`；JSON 未知字段忽略、失败/空→None（Task 2–4）。
4. **分派不嗅探**：指令路径只认显式 `templateFormat` 且已注册（xml/json/yaml）；未传/未注册走 `#key#` 占位符逐行发送；空模板与空数据都不发送；`sniff` 仅供明确调用方；`rect→box`/`roundedRect→circleRectangle` 迁移不进入打印解码器（Task 4/6）。
5. **表格编排/分页**：组件分组（首个 table、`inTable`、表头区域、其它）、行溢出边界（首行强制入段、`nextRowBottom<=availableBottom`）、表头绘制/隐藏、四种边框策略、表内组件 y 偏移与 `$T` 取值（表头用 `rows.get(table_row_start)`）、`tableTextFirstShow`、`needPrint` 整表/整组件跳过、非表格组件仅首页段绘制（Task 5/6）。
6. **绑定与清理**：`$P{}`/`$T{}` 替换顺序（数据副本→内置变量→`sys_params` 覆盖）、交叉占位符的确定性算法与 parity、未匹配占位符清理统一走 `java_replace_all`、`text` 截去前 5 字符与实体清理、`timeFormat` 分支、值 `toString`（含对象键序方案）（Task 5）。
7. **安全与库边界**：XML 禁 DOCTYPE/外部实体；YAML 仅顶层映射；图片 base64 解码失败静默跳过（对齐源 `warn`）；库代码无 `unwrap/expect/panic`；FFI 仅在 `winspool.rs` 且资源在所有错误路径释放，不泄漏打印机句柄/内存（Task 3/4/7–12）。
8. **校验文案与定位**：`DesignerSaveValidator` 错误顺序、`titleOf`（title 非空非 blank 否则 classify，再否则 `未命名组件`）、`$T{` 判定、`inTable` 与 `$T` 同时出现只报一条并优先 `使用了表变量 $T{}`、矩形含边界（Task 11）。

---

### Task 1: Java Golden 生成工具与夹具基线

**依赖：** 无（P0–P2 已完成）。**后续所有任务消费其产物。**

**Files:**
- Create: `tools/java-golden/PrintGoldenGen.java`（默认包，`//` 中文注释说明各组用例与固定参数；不依赖 JUnit/Spring/JavaFX；源文件写成 **UTF-8 无 BOM**——本机 `Set-Content -Encoding UTF8` 会写 BOM 导致 `javac` 报 `非法字符: '\ufeff'`）
- Create: `scripts/gen-p3a-goldens.ps1`（Windows PowerShell 5.1 兼容语法，不用 `??`/三元；参数 `-Verify` 只校验不覆盖；默认把生成结果写入仓库 fixtures 目录）
- Create: `crates/ol-core/tests/fixtures/print/README.md`（来源、JDK 版本、`target\classes` 与 fat jar 的路径及 SHA256、依赖 jar 清单与版本、复现命令、源项目只读声明、派生 JSON/YAML 用例说明）
- Create: `crates/ol-core/tests/fixtures/print/cases/**`、`golden/**`、`MANIFEST.sha256`
- Create: `crates/ol-core/tests/print_golden_manifest.rs`
- Create: `.gitattributes`（仓库根**尚无此文件**；内容：`crates/ol-core/tests/fixtures/print/** -text`，防止换行转换破坏字节 Golden）

**Golden 生成方式（权威、只读、临时产物只写 `%TEMP%`）：**
- 源构建产物结构（本机已实测核实）：
  - `target\opti-label-1.0.0-shaded.jar` 是 Spring Boot fat jar（62,564 项）：应用类在 `BOOT-INF/classes/` 且部分已被混淆（如 `print/a/a.class`），依赖是嵌套的 `BOOT-INF/lib/*.jar`（137 个，含 jackson-* 3.1.8、dom4j 2.2.0、snakeyaml 2.7、commons-lang3 3.22.0、slf4j-api 2.0.20）。`java -cp "<shaded.jar>"` 找不到应用类、也加载不到依赖，**不可直接用**。
  - **可用**：`<source>\target\classes`（未混淆应用类，含 `print\common\printtpl\PrintPanel.class`、`ZplInstructionGenerator.class`、`DesignerSaveValidator.class`），依赖取 fat jar 的 `BOOT-INF/lib`。已实测：`tar -xf <shaded.jar> -C <tmp> BOOT-INF/lib` 可解出 137 个 jar，`javac/java -cp "<tmp>classes;<source>\target\classes"` 编译并运行调用 `BigDecimalUtil.div(1,3)`、`new PrintModel().getIsFix()` 的探针成功。
- 脚本流程（全部写 `%TEMP%`）：
  1. `$temp = Join-Path $env:TEMP ("ol-p3a-golden-{0}" -f $PID)`（已存在则先删），建 `classes`、`deps`、`out1`、`out2`。
  2. 解压依赖：`tar -xf "<source>\target\opti-label-1.0.0-shaded.jar" -C "$temp" BOOT-INF/lib`，然后把 `$temp\BOOT-INF\lib\*.jar` 平铺复制到 `$temp\deps`；`tar` 不存在时回退 `Add-Type -AssemblyName System.IO.Compression.FileSystem` + `ZipFile` 遍历 `BOOT-INF/lib/*` 解到 `$temp\deps`。
  3. 编译：`javac -encoding UTF-8 -cp "<source>\target\classes;$temp\deps\*" -d "$temp\classes" tools\java-golden\PrintGoldenGen.java`。
  4. 运行（两次）：`java -Dfile.encoding=UTF-8 -Djava.io.tmpdir="$temp" -cp "$temp\classes;<source>\target\classes;$temp\deps\*" PrintGoldenGen <sourceRoot> <casesDir> "$temp\out1"`，第二次输出 `out2`，比较两棵输出树的 SHA256 完全一致。
  5. 结果复制到 `crates/ol-core/tests/fixtures/print/golden/`（`-Verify` 时改为逐文件比对，不覆盖），并写 `MANIFEST.sha256`（相对路径 + 小写十六进制）。
- 源项目路径通过参数传入（默认 `E:\projects\opti-label`），不存在则失败并提示；脚本不写源项目任何文件，`target\classes` 只读。
- 脚本前后各执行 `git -C <source> status --porcelain` 并断言输出完全相同（源项目只读证据；当前源项目已有 `M pom.xml` 既有改动，以“前后一致”为准）；源项目不是 git 时跳过该断言并记录。
- **最小冒烟先行**：Step 1 只做 `math` 一组（编译 + 运行 + 核对 `BigDecimalUtil` 结果），跑通后再在 Step 2 铺开其余组；classpath/依赖问题在此阶段暴露。
- Java 用例组（输入来自 `cases/**`，输出写入 `golden/**`）：
  1. `math`：`BigDecimalUtil.add/sub/mul/div/round` 与 `Float.toString`/`Double.toString` 语料（整数值、负数、0.1/0.2、3 位以上小数、203/300 DPI 换算、科学计数阈值 `1e-4`/`1e-3`/`1e6`/`1e7`、NAN/Infinity；`div(x,0)` 的异常文案 `除数不能为0` 单独记录）。
  2. `model`：`new PrintPanel()`/`new PrintModel()`/`new ModelParameter()`/`new PanelDataSource()` 的 Jackson 序列化（默认可空字段为 null、基本类型 0/false、列表字段为 `[]`）与全字段填充样例。
  3. `decode`：
     - `xml`：`DecodeXMLDoc.decodeXMLDoc` 对 `cases/decode/xml/*.xml`（含源测试资源 `src/test/resources/fixtures/{carr_label_temp_cl_01,seq_lpn_label_temp_cl_01}.xml` 的复制件，README 记原路径/SHA256）的解码结果（Jackson 序列化面板）。
     - `json`：**不使用** `min_pack_label_temp_ar_01.rdlx-json`/`seq_lpn_label_temp_ar_01.rdlx-json`——已核实二者是 ActiveReports 报表定义（顶层 `isDirty/displayName/definition`，无 `modelList/paperScale/printAttribute`），源 print 测试也只用 2 个 XML。JSON 用例由 harness 从 `cases/decode/xml/*.xml` 解码得到 `PrintPanel` 后 `ObjectMapper.writeValueAsString` 产出 `cases/decode/json/<同名>.json`（README 写明派生关系与生成命令），另加手写最小合法 JSON（显式 null/缺键/未知字段）；`JsonTemplateDecoder.decode` 的结果写入 `golden/decode/json/`。
     - `yaml`：由上面派生 JSON 用 SnakeYAML `dump` 产出 YAML 用例 + 手写用例，`YamlTemplateDecoder.decode` 的结果写入 `golden/decode/yaml/`。
  4. `instruction`：按目录语言读取 `cases/instruction/{zpl,tspl,epl,escpos}/*.json`；JSON 结构 `{ "panel": <PrintPanel>, "datas": [<Map>...], "typedDatas": [{"key":"d","type":"Date","value":"2026-01-02 03:04:05"},{"key":"m","type":"BigDecimal","value":"1234.500"},{"key":"l","type":"Long","value":"12345678901"}], "ctx": {"dpi":0,"copies":1}, "sysParams": {...} }`；`Jackson.convertValue(panel)` → `PrintPanel`，`datas` → `List<Map<String,Object>>`，`typedDatas` 按类型构造真实 `Date`/`BigDecimal`/`Long`/`Double`/`Boolean` 合并入首行（表达 JSON 无法表达的运行时类型），`PdfPrintContext` 按 ctx 构造（缺省 `createDefault()`），`PrintModelUtil.pushSysParams(sysParams)` 后调用对应生成器，`finally clearSysParams()`，`String.getBytes(UTF_8)` 写入 `golden/instruction/<lang>/<name>.txt`。
  5. `placeholder`：`cases/dispatch/*.json`；用 `InstructionPrintUtil` 子类覆盖 `getPrinterNameMap` 返回 `{"测试打印机":"测试打印机"}`、`lookupPrintServices` 返回实现 `PrintService` 的伪对象（`getName`/`getAttribute(PrinterName)`）、`sendToPrinter` 捕获字节；调用 `doPrint`（`PrintRequest` 设 `printServiceName`、`printDatas`、`tempDataByte`，`dataConverter=null`），输出 `{"frames":["<base64>",...]}` 到 `golden/dispatch/<name>.json`。生成路径用例另用生成器输出对照。
  6. `validate`：`cases/validate/*.json`；`DesignerSaveValidator.validate(panel, paper, models, paperW, paperH)` → 错误列表（`model` 用用例内 `models` 下标表示，paper 用 `"paper"`）。

**时间确定性（所有用例强制）：**
- 源 `AutoPrintUtil.replaceDatasourceParameterByData` 在无 `sysParams` 覆盖时用 `new Date()`/`DateUtils.getCurrentDate(...)` 取墙钟生成 `Date/Time/Datetime/Year/Month/Day`；模板/数据只要出现这六个占位符（含 `$T{}`），Golden 就会随时间漂移，“跑两次比 SHA”也未必能发现。
- harness 对**每一个** instruction/dispatch 用例，在读入 `sysParams` 后强制补满六个键（`Date=2026-01-02`、`Time=03:04:05`、`Datetime=2026-01-02 03:04:05`、`Year=2026`、`Month=01`、`Day=02`，用例显式提供的值优先），经 `pushSysParams`（最后落地、覆盖内置变量）生效；含 `requestTimeZone` 的用例在 datas 中固定该键，不读取系统时区。
- 验收时跨时间段重跑（至少间隔 2 小时）：两次运行 `out1`/`out2` 一致，且与入库 `golden/` 一致。

**Interfaces:**
- `PrintGoldenGen`：`public static void main(String[] args)`（参数：`<sourceRoot> <casesDir> <outDir>`）；内部 `runGroup(name, handler)`；文件读写显式 UTF-8 / 原始字节；输出目录覆盖前清空（仅 `%TEMP%` 或显式 fixtures 目标）；不直接读取系统时间（日期变量经 `pushSysParams` 固定）。
- 脚本：`scripts/gen-p3a-goldens.ps1 -SourceRoot E:\projects\opti-label -CasesDir <repo>\crates\ol-core\tests\fixtures\print\cases -OutDir <repo>\crates\ol-core\tests\fixtures\print\golden [-Verify]`，调用：`powershell -NoProfile -File scripts\gen-p3a-goldens.ps1 -Verify`。

**Tests:**
- `print_golden_manifest.rs`：逐条校验 `MANIFEST.sha256` 与文件一致；统计各组用例数并断言最低覆盖（math≥30、model≥4、decode/xml≥6、decode/json≥6、decode/yaml≥4、instruction 每语言≥13、dispatch≥4、validate≥6）；断言各 cases 均有对应 golden；不联网、不调用 Java。
- 脚本运行两次输出树 SHA256 相同；`-Verify` 不改写 fixtures；源项目 `git status --porcelain` 前后一致。
- 测试命令（构建环境见 Global Constraints）：
  ```powershell
  powershell -NoProfile -File scripts\gen-p3a-goldens.ps1 -Verify
  cargo test -p ol-core --test print_golden_manifest
  ```
- [ ] Step 1: 最小冒烟——写 `PrintGoldenGen` 的 `math` 组与脚本的“解压依赖/编译/运行/比对”骨架，跑通并核对 `BigDecimalUtil` 结果；README 记录 `target\classes` 与 fat jar 的 SHA256。
- [ ] Step 2: 铺开 `model/decode/instruction/dispatch/validate` 组（含派生 JSON/YAML 用例与 provenance、typedDatas、日期变量强制注入），生成 golden（只写 `%TEMP%` 后拷入 fixtures）；写 manifest 测试（先失败，Golden 落地后转绿）；验证脚本幂等、源项目未被改写、两次输出一致。
- [ ] Step 3: 提交 `test(print): add java golden harness and p3a fixtures`。

**审查门：** 独立审查（代码审查员）：Golden 确由源 Java 生成而非手写；classpath 仅用 `target\classes` + `%TEMP%` 解压依赖，未依赖混淆的 fat jar 应用类；派生 JSON/YAML 用例 provenance 可复现；每个用例六个日期变量均被固定（含 `requestTimeZone` 用例）；无绝对路径/机器名写入 Golden；`.gitattributes` 防换行转换；脚本无源项目写入；MANIFEST 完整。

**风险：** `target\classes` 与 fat jar 未必同次构建（README 记录两者 SHA256 与 mtime；以编译产物为准，必要时由用户在其环境重新 `mvn` 后重生成，本阶段不写源项目）；`tar` 缺失时走 ZipFile 回退；源码 BOM 导致 `javac` 失败（用无 BOM UTF-8 写入）；Java 源日志污染输出（只写文件，不解析 stdout）；LF 被 Git 转换（`-text`）；`BOOT-INF/lib` 多版本同名库时 `javac` 取首个（记录依赖清单）；大 fixture 体积（源模板面板约 20–25KB 可接受）。

---

### Task 2: `ol-core` 打印模型、上下文与 Java 数值兼容层

**依赖：** Task 1（数学/模型 Golden）。

**Files:**
- Create: `crates/ol-core/src/print/mod.rs`、`crates/ol-core/src/print/model.rs`、`crates/ol-core/src/print/context.rs`
- Create: `crates/ol-core/src/javacompat/floatdec.rs`
- Modify: `crates/ol-core/src/lib.rs`（`pub mod print;`）、`crates/ol-core/src/javacompat/mod.rs`、`crates/ol-core/Cargo.toml`（`bigdecimal`）、根 `Cargo.toml`（workspace 依赖 `bigdecimal`）
- Test: `floatdec.rs`/`model.rs`/`context.rs` 内 `#[cfg(test)]`；`crates/ol-core/tests/print_model_golden.rs`

**Interfaces:**
- `ol_core::javacompat::floatdec`：
  - `pub fn java_float_to_string(value: f32) -> String`（整数值补 `.0`；NaN/Infinity/-Infinity 对齐 Java 拼写；科学计数阈值按 Java 规则由最短往返数字重排）。
  - `pub fn java_double_to_string(value: f64) -> String`。
  - `pub fn add(a: f32, b: f32) -> f32`、`pub fn sub(a: f32, b: f32) -> f32`、`pub fn mul(a: f32, b: f32) -> f32`（先 `java_float_to_string` → `BigDecimal` 十进制运算 → `f32`）。
  - `pub fn div(dividend: f32, divisor: f32, scale: i32) -> Result<f32, FloatDecError>`：分母为 0 返回 `Err(FloatDecError::DivideByZero)`（源 `BigDecimalUtil.div` 抛 `IllegalArgumentException("除数不能为0")`）；调用方（分页/坐标换算）分母恒为 `effective_scale() >= 1`，出现 `Err` 视为内部缺陷，转 `AppError::internal("除数不能为0")`，不静默返回 NaN；HALF_UP 保留 `scale` 位，默认 `scale = 10`。
  - `pub fn round_half_up(v: f32, scale: i32) -> f32`；`pub fn java_round(v: f32) -> i32`：对齐 Java `Math.round(float)`——有限值 `floor(v + 0.5)`；`NaN → 0`；`+Infinity` 或 `v + 0.5 >= 2^31 → i32::MAX`；`-Infinity` 或 `v + 0.5 <= i32::MIN as f32 → i32::MIN`。
- `ol_core::print::context`：
  - `pub enum PageOrientation { Portrait, Landscape }`（`Default` = Portrait）。
  - `pub struct PdfPrintContext { pub dpi: f32, pub orientation: PageOrientation, pub copies: i32, pub text_to_outlines: bool, pub embed_subset: bool }`；`pub fn create_default() -> Self`（dpi 0、Portrait、copies 1、false/false）；`pub fn new(...) -> Result<Self, AppError>`（负 dpi/copies 报 `AppError::internal`，文案对齐 Java `DPI 不能为负: {v}`/`打印份数 copies 不能为负: {v}`）；`pub fn effective_dpi(&self) -> f32`（`dpi > 0 ? dpi : 203`）。
  - `pub struct InstructionEnv { pub now: NaiveDateTime, pub tz_offset_seconds: i32, pub sys_params: BTreeMap<String, String> }`（默认 `now = Local::now().naive_local()`、时区取本地偏移、`sys_params` 空；测试注入固定时间/偏移）。
- `ol_core::print::model`（**统一 `#[derive(Debug, Clone, PartialEq)]`**；`#[serde(rename_all = "camelCase", default)]`；`Default` 实现；可空字段 `Option`，基本类型按 Java 默认 0/false；序列化不跳过 null。`PrintModel` 也 derive `PartialEq`（字段值相等，仅用于测试/比较，不用于业务判定；与源 `equals` 的“同一实例”语义不同，须在字段文档注明），derive 与正文表述必须一致）：
  - `PrintAttribute { print_copy_num: Option<i32>, print_paper_width: Option<f32>, print_paper_height: Option<f32>, print_left_margin: Option<i32>, print_right_margin: Option<i32>, print_top_margin: Option<i32>, print_bottom_margin: Option<i32>, print_paper_col_num: Option<i32>, print_paper_row_num: Option<i32>, print_paper_col_margin: Option<i32>, print_paper_row_margin: Option<i32>, print_orientation: Option<String> }`；`margin_left_or_zero()`/`margin_top_or_zero()`（字段 null→0）。
  - `PrintPanel { bg_color, bg_image: Option<String>, grid_show: i32, grid_size: i32, paper_width: f32, paper_height: f32, paper_scale: i32, char_set, datasource_id, datasource_name, table_id: Option<String>, print_attribute: Option<PrintAttribute>, model_list: Option<Vec<PrintModel>>, model_parameter_list: Option<Vec<ModelParameter>>, datasource_list: Option<Vec<PanelDataSource>>, query_param_list: Option<Vec<PanelQueryParam>>, table_head_fix: i32, first_page_table_head_hidden: i32, table_not_print_height: Option<i32> }`；`effective_scale() -> i32`（`paper_scale == 0 ? 1 : paper_scale`）。
  - `PrintModel`：字段与 Java 一一对应——`classify, title, code_text, code_format, code_width: i32, code_height: i32, qr_error_level, rotate: i32, code_text_size: i32, qr_code_text_font, border_width: i32, border_line_solid: bool, border_color, width: i32, height: i32, top: i32, left: i32, background, border: bool, font_edit: bool, font_bold: bool, font_italic: bool, font_underline: bool, font_color, font_family, font_size: f32, font_align, font_v_align: Option<String>, line_height: f32, letter_spacing: f32, pre_value, need_print, in_table: bool, is_fix: i32, table_text_first_show: Option<i32>, z_index: i32, bar_code_font_padding_type: i32, ext_props: Option<BTreeMap<String, String>>`（**`is_fix` 对应源 `PrintModel.java:154` `private int isFix`**；`font_v_align` null 由渲染层视为 top）；`compare_to(&self, other: &Self) -> Ordering`（比较 `top`）。
  - `ModelParameter`（`id/text/icon/value/pre_value/parent_id/time_format` 可空；`fx`/`layer` 为 `Option<Vec<String>>`；`auto_add`/`auto_reset` 可空；`add_number/reset_value/reset_date` 默认 0）。
  - **列表字段默认空列表而非 null**（源 `PanelDataSource.java:60` `datasets = new ArrayList<>()`、`PanelDataset.java:31/35` `fields`/`calcFields` 同样，Jackson 输出 `[]`）：`PanelDataSource { id/name/type/jdbc_url/username/password/excel_path/json_url: Option<String>, datasets: Vec<PanelDataset> }`、`PanelDataset { id/name/data_source_id/query: Option<String>, fields: Vec<PanelField>, calc_fields: Vec<PanelField> }`，`Default` 为 `Vec::new()`；`PanelField { id/name/type/format/formula: Option<String> }`、`PanelQueryParam { id/name/type/default_value: Option<String> }`；`type` 用 `r#type` + `#[serde(rename = "type")]`。`PrintPanel` 的四个列表仍为 `Option<Vec<_>>`（源为 null 默认），与上面不可混淆。
  - `pub fn should_skip_print(model: &PrintModel) -> bool`（`need_print` blank→不跳过；仅 `"Y"` 打印；其余跳过）。

**Tests:**
- `should_format_float_and_double_like_java`：Golden `math` 全语料逐条比对；`0.1+0.2` 的 `add`、`1/3` 除法 10 位 HALF_UP、`-0.5` 的 `Math.round` 为 0、`1e-3`/`1e7` 科学计数；`div(x, 0, 10)` 返回 `DivideByZero`。
- `should_round_float_like_java_math_round`：`java_round(NaN)=0`、`INFINITY→i32::MAX`、`-INFINITY→i32::MIN`、`2.5→3`、`-2.5→-2`、`2147483647.4→i32::MAX`、`-2147483648.4→i32::MIN`。
- `should_preserve_model_defaults_and_null_fields_like_jackson`：`PrintPanel/PrintModel/PanelDataSource/PanelDataset::default()` 序列化 JSON 与 Golden 结构相等（`extProps:null`、`fontVAlign:null`、`printAttribute:null`、`isFix:0`、整数 0、false、`datasets/fields/calcFields: []`）。
- `should_roundtrip_full_panel_json`：全字段面板 Golden JSON → `PrintPanel` → JSON 字段全等（`extProps`/`fontVAlign`/`tableNotPrintHeight`/`isFix` 显式 null 与缺键均可解码；`isFix` 缺键为 0；列表缺键为 `[]`）。
- `should_compare_models_by_top_and_skip_print_need_print`：`compare_to` 三态；`need_print` 空白/`"Y"`/`"y"`/`"N"`；`effective_scale`。
- `should_build_context_and_reject_negative_values`：默认值、有效 DPI、负数错误文案。
- 测试命令（`cargo test` 只接受一个位置过滤参数，多模块拆条）：
  ```powershell
  cargo test -p ol-core print::model
  cargo test -p ol-core print::context
  cargo test -p ol-core javacompat::floatdec
  cargo test -p ol-core --test print_model_golden
  ```
- [ ] Step 1: 写失败测试（含 Golden 读取 helper：`crates/ol-core/tests/common/mod.rs` 或测试文件内 `include_str!`）。
- [ ] Step 2: 实现 `floatdec`、模型、上下文与 `should_skip_print`（必要时同步 `docs/specs/05-javacompat.md` 的 `floatdec` 约定）。
- [ ] Step 3: 提交 `feat(core): add print template models, context and java numeric semantics`。

**审查门：** 字段与 Java 声明逐一对应（可空性/基本类型/默认值/字段名，特别是 `is_fix`、三个 `Vec` 默认空列表、`Option<Vec>` 不混淆）；`PartialEq` derive 与说明一致；`floatdec` 覆盖 `div` 除零与 `java_round` 边界；禁止在模型层引入渲染逻辑；序列化 null/未知字段行为与 Golden 一致。

**风险：** 浮点十进制助手边界（`-0.0`、极大/极小指数）；`bigdecimal` API/舍入模式（`RoundingMode::HalfUp`）；`PrintModel` 字段多，按 Java 声明顺序建表核对；`serde` 对 `f32` 的 `NaN/Infinity` 反序列化限制（Golden 只在 `math` 组出现，不进入面板 JSON）。

---

### Task 3: XML 解码器（`DecodeXMLDoc` 语义）

**依赖：** Task 2。

**Files:**
- Create: `crates/ol-core/src/print/decode/mod.rs`、`crates/ol-core/src/print/decode/xml.rs`
- Modify: `crates/ol-core/src/print/mod.rs`、`crates/ol-core/Cargo.toml`（`roxmltree`）、根 `Cargo.toml`
- Test: `decode/xml.rs` 内 `#[cfg(test)]`；`crates/ol-core/tests/print_decode_golden.rs`（与 Task 4 共用）

**Interfaces:**
- `pub fn decode_xml(text: &str) -> Option<PrintPanel>`（空/解析失败/非根元素→None 并 `warn!`）。
- `pub fn decode_xml_bytes(bytes: &[u8]) -> Option<PrintPanel>`（**对齐 Java `new String(bytes, UTF_8)`：非法 UTF-8 按 U+FFFD 替换后继续解析（`String::from_utf8_lossy`），不因编码错误直接返回 None**；XML 声明中的非 UTF-8 编码不支持，记 parity）。
- `pub fn px_to_mm(px: i32, paper_scale: i32) -> i32`（`round(px * 2540.0 / 7200.0 / scale)`，`scale = paper_scale == 0 ? 1 : paper_scale`；`Math.round` 语义）。
- 内部函数：根属性处理表；`<pager>` → `PrintAttribute`；`<parameter>` → `ModelParameter`（`parentId=vn_` 且 `autoAdd=Y` 时读 `addNumber/resetDate/resetVaue`（源拼写）/`autoReset`；`id` 为 `db_/fx_/vn_/sys_/tb_` 前缀只设 `icon`）；组件节点 → `PrintModel`（`classify=节点名`；`isFix` 缺省 1；`tableTextFirstShow` 缺省 0；`zindex`；几何 px→mm：`left/top/width/height/codeWidth/codeHeight`；`background` 非空串；`title`；`border` 子元素缺省 `border=true`、`false` 关闭；`borderColor/borderWidth/borderLineSolid="true"`；非 `panel` 节点 `inTable="true"`；`codeText` 子元素文本及属性 `preValue/fontFamily/fontSize/fontAlign/fontVAlign/fontColor/fontUnderline/fontBold/fontItalic/codeFormat/codeHeight/codeWidth/rotate/qrErrorLevel/codeTextSize/needPrint/qrCodeTextFont`，以源 `DecodeXMLDoc.setValueInModel` 为准，空串或 `"null"` 忽略；不读 `datasourceList/queryParamList`）。
- 安全：禁用 DTD/DOCTYPE、外部实体与实体扩展（`roxmltree` 默认拒绝；若实测允许 DOCTYPE，解析前检查并拒绝，返回 None）；无网络/文件访问。
- 容错：空属性跳过；数值解析失败取源默认值（`getIntegerNum/getFloatNum/safeParse*` 以 Java 为准）；未知属性/节点静默忽略。

**Tests:**
- Golden：`cases/decode/xml/*.xml` 全部解码 → 面板 JSON 与 `golden/decode/xml/*.json` 结构相等（递归 `Value` 相等，数组顺序敏感）。
- `should_decode_source_xml_fixtures`：`carr`（paper 120×80、modelList 3、varText `$P{carr_code}`、qrcode 68×68/`H`、71 个 parameter）、`seq_lpn`（38 个组件、text 以 `<div>` 开头、12 line、10 varText）；移植 `ClXmlFixtureDecodeTest` 断言。
- `should_normalize_px_to_mm_across_scales`：`DecodeXMLDocNormalizeTest` 的参数化边界。
- `should_apply_root_pager_component_defaults`：根属性空值跳过、`tablenotprintH`→`table_not_print_height`、`printOrientation` 空→`"p"`、`isFix` 缺省 1、`tableTextFirstShow` 缺省 0、非 panel `in_table=true`、`<null>` 忽略、边框默认/关闭。
- `should_decode_invalid_utf8_lossily_like_java`：含非法 UTF-8 字节的模板按 lossy 处理后解析（与 Java Golden 一致）。
- `should_reject_doctype_external_entity_and_broken_xml`：带 `<!DOCTYPE ... [<!ENTITY xxe SYSTEM "file:///...">]>` 的输入返回 None 且不读文件；空/非 XML 返回 None。
- [ ] Step 1: 写失败测试（先放源 fixture 副本与 Golden 断言）。
- [ ] Step 2: 实现 `xml.rs` 与 `px_to_mm`；补齐 `decode/mod.rs` 导出。
- [ ] Step 3: 提交 `feat(core): decode print templates from xml with java parity`。

**审查门：** 根属性/`<pager>`/`<parameter>`/组件节点逐项对照 `DecodeXMLDoc.java`；安全解析（XXE/DOCTYPE）证据；px→mm 与默认值；不引入 `rect/roundedRect` 迁移；未知节点不报错。

**风险：** dom4j 与 roxmltree 在 CDATA、空白、实体（`&nbsp;` 等）、命名空间、属性顺序上的差异（用例覆盖常见形态；差异登记 parity）；XML 非 UTF-8 编码差异。

---

### Task 4: JSON/YAML 解码器与格式注册/嗅探

**依赖：** Task 2、Task 3（共用 decode 模块与测试入口）。

**Files:**
- Create: `crates/ol-core/src/print/decode/json.rs`、`yaml.rs`、`registry.rs`
- Modify: `crates/ol-core/src/print/decode/mod.rs`、`print/mod.rs`
- Test: 各文件内 `#[cfg(test)]`；`print_decode_golden.rs` 增加 JSON/YAML 组

**Interfaces:**
- `pub fn decode_json(text: &str) -> Option<PrintPanel>`（空→None；`serde_json` 解析失败/字段类型不符→None 并 `warn!`；未知字段忽略；`null` 值保持 `Option::None`；空串与缺键都按 Java 默认值）。
- `pub fn decode_yaml(text: &str) -> Option<PrintPanel>`（空→None；顶层必须是映射（`serde_yaml::Value::Mapping`），否则 None；经 `serde_json::Value` 转 `PrintPanel`；未知字段忽略；失败→None）。
- `pub enum TemplateFormat { Xml, Json, Yaml }`：`as_str()`、`from_name(&str) -> Option<Self>`（区分大小写，对齐 `Map.get(format)`）、`decode(&self, bytes: &[u8]) -> Option<PrintPanel>`（三种格式统一先 `String::from_utf8_lossy` 再解码，对齐 Java `new String(bytes, UTF_8)`）。
- `pub fn sniff(bytes: &[u8]) -> TemplateFormat`：空/`java_trim` 后为空→`Yaml`；首字符 `<`→`Xml`；`{`/`[`→`Json`；其余→`Yaml`（`java_trim` 去掉首尾 `<= U+0020`，对齐 Java `String.trim()`）。
- `pub fn decode_by_name(format: &str, bytes: &[u8]) -> Option<PrintPanel>`；`pub fn is_registered_format(format: &str) -> bool`（仅内置三种；运行时扩展格式不是 P3a 需求，记 parity）。
- 分派不嗅探：`sniff` 仅作公开工具函数供明确需要嗅探的调用方（P3c/P4）使用，指令分派代码不得调用。

**Tests:**
- Golden：`cases/decode/json/*.json`（由 Java 从 `cases/decode/xml/*.xml` 解码后 Jackson 序列化派生（`carr`/`seq_lpn` 及其变体）+ 手写最小合法 JSON（显式 null/缺键/未知字段））与 `cases/decode/yaml/*.yaml`（派生 JSON 的 SnakeYAML dump + 手写全字段/最小/未知字段），结果与 `golden/decode/{json,yaml}/*.json` 结构相等；**不引用 `*.rdlx-json`**（ActiveReports 定义，非 PrintPanel）；派生用例验证组件数、纸张、`extProps:null`、`fontVAlign:null`、`isFix`、数据源列表。
- `should_ignore_unknown_fields_and_return_none_on_broken_or_empty`：JSON 未知字段、空串、`[]`/标量、类型错误→None；YAML 顶层列表/标量→None，未知字段忽略，`null` 值等价缺键。
- `should_sniff_formats_with_java_trim_semantics`：`<`、`{`、`[`、纯文本、前导空白、空；补充 `\u{0001}` 前导（Java trim 去掉）与全角空格（不去掉）。
- `should_register_lookup_and_decode_by_name`：三种格式可查/解码；未注册/空串/大小写不匹配→None；`sniff` 不被分派使用（代码审查 + 分派测试）。
- `should_match_json_decoder_nulls_and_type_coercions`：Jackson 类型宽容（数字→字符串等）以 Golden 为准；serde 不接受者登记 parity，不静默“修正”。
- [ ] Step 1: 写失败测试。
- [ ] Step 2: 实现 JSON/YAML/registry。
- [ ] Step 3: 提交 `feat(core): add json and yaml template decoders and format registry`。

**审查门：** YAML 顶层映射约束；`sniff` 的 trim 语义；JSON 空/失败→None；未知字段容忍；不把 `sniff` 接入指令分派；不迁移旧词 `rect/roundedRect`。

**风险：** `serde_yaml` 与 SnakeYAML 的差异（标量、重复键、锚点、非字符串键）；Jackson 宽容转换与 `serde_json` 严格类型差异；两者登记 parity 并以 Golden 固化可接受边界。

---

### Task 5: `$P{}`/`$T{}` 数据绑定、文本清理与打印数值 `toString`

**依赖：** Task 2（`floatdec`、`InstructionEnv`）。

**Files:**
- Create: `crates/ol-core/src/print/data.rs`
- Modify: `crates/ol-core/src/print/mod.rs`、根 `Cargo.toml`（`serde_json` 增加 `preserve_order` 特性）、`crates/ol-core/Cargo.toml`（如按 crate 覆盖特性）
- Test: `data.rs` 内 `#[cfg(test)]`；`crates/ol-core/tests/print_binding_golden.rs`

**Interfaces:**
- `pub type PrintData = serde_json::Map<String, serde_json::Value>;`（键=参数名；行内 `printTableDatas` 为数组）。
- **对象键序（必须修复项）**：Cargo.lock 中 `serde_json` 当前未开 `preserve_order`（依赖只有 itoa/memchr/serde/serde_core/zmij），`Map` 为 `BTreeMap` 字典序；Java `LinkedHashMap.toString()` 为插入序。**采用开启 `preserve_order`**（root workspace `serde_json = { version = "1", features = ["preserve_order"] }`；影响面评估：仓库内 `serde_json::Map` 的使用为按键取值/键集合比较，不依赖字典序，`cargo test --workspace` 全量回归把关，`model.rs` 既有 JSON 断言同步核对）。若评估出不可控影响，回退为“字典序 + parity + Golden 用非字典序键”，两种方案都必须在 Task 5 落地测试（`{"b":1,"a":2}` 输出与 Golden 一致）。
- `pub fn java_value_to_string(value: &Value) -> String`：`Null`→`""`；`String`→原串；`Number`（整数→十进制；浮点→`java_double_to_string`）；`Bool`→`true/false`；`Array`→`[a, b]`；`Object`→`{k=v, ...}`（键序按上面方案，对齐 `ArrayList`/`LinkedHashMap.toString`）。
- `pub fn replace_datasource_parameters(text, data: Option<&PrintData>, params: Option<&[ModelParameter]>, current_page: i32, total_page: i32, table_sort: i32, env: &InstructionEnv) -> String`：
  - 合并顺序：数据行副本 → 内置变量覆盖（`Entry="--\n--"`、`currentPage`、`totalPage`、`Page X of Y="Page {n} of {m}"`、`tableSort`、`Date/Time/Datetime/Year/Month/Day` 由 `env.now`/`env.tz_offset_seconds` 格式化）→ `sys_params`（`env.sys_params`）最后覆盖。
  - **替换算法（必须修复项）**：源 `replacePlaceholder` 遍历 `data.entrySet()` 逐个 `text.replace("$P{"+key+"}", value)`，而 `map` 是 `HashMap`：交叉占位符（值里含另一占位符）的结果依赖遍历顺序。Rust **钉死为“合并后的 Map 按数据行原顺序、随后追加内置/覆盖条目的顺序”依次字面量替换**（确定性、可复现），并新增交叉占位符用例（`{"a":"$P{b}","b":"X"}` 与反向）；若 Java Golden 因 HashMap 顺序给出不同结果，登记 parity“交叉占位符依赖 JVM HashMap 顺序”，Golden 只保留与顺序无关的断言，不在 Rust 侧复刻 JVM 顺序。
  - 未匹配占位符清理：**钉死用 `ol_core::javacompat::regex::java_replace_all`** 执行 `$P\{[^}]+\}`，不得用 Rust `regex` 或另写扫描。
- `pub fn replace_table_parameters(text, table_row: Option<&PrintData>, data: Option<&PrintData>, params, current_page, total_page, table_sort, env) -> String`：先 `$P{}`，`table_row` 存在时再 `$T{}` 并清理未匹配 `$T\{[^}]+\}`。
- `pub fn clean_text_entity(text: &str) -> String`：按源顺序 `.replace("&nbsp; ", " ").replace("&nbsp;", " ").replace("  ", " ").replace("<div>", "--\n--").replace("</div>", "").replace("&lt;", "<").replace("<br/>", "")`（单次 `  ` 替换，不循环压缩）。
- `pub fn resolve_text(panel, model, row: Option<&PrintData>, is_table: bool, table_row: Option<&PrintData>, table_sort: i32, current_page: i32, total_page: i32, env) -> String`：
  - 非表格动态类型（`barcode/qrcode/varText/dynImage`）做 `$P{}`，**`tableSort` 固定为 1**；`staticBarcode/staticQrcode` 不是动态类型，原样使用 `code_text`。
  - `text` 截去前 5 字符（UTF-16 码元长度 ≥5 才截，短文本 `warn!` 不截）再 `clean_text_entity`。
  - 表格内动态类型（`emitTableComponent`）：**表头单元格与数据行都调用 `replaceTableParameterByData`（先 `$P` 后 `$T`）**；表头单元格 `printTableData = rows.get(seg.table_row_start)`（`table_row_start >= rows.len()` 时为空 Map）；数据行取 `rows[r]`；`tableSort = table_sort_base + local_idx`（表头单元格同此 `tableSort`）。
- `pub fn format_date_for_param(value: NaiveDateTime, time_format: Option<&str>, tz_offset_seconds: i32) -> String`（缺省 `yyyy-MM-dd HH:mm:ss`；Java 模式用 chrono 兼容子集；不支持的模式字符登记 parity）。
- 值格式化（含 `timeFormat` 分支，必须修复项；对齐源 `AutoPrintUtil.formatPlaceholderValue`）：
  - `Date` 值：按参数 `timeFormat`（非 blank）格式化，否则 `yyyy-MM-dd HH:mm:ss`。
  - `Double`：`java_double_to_string`；`BigDecimal`：`stripTrailingZeros().toPlainString()`；`Long/Integer/Boolean`：十进制/`true|false`。
  - **其他类型（String、Integer、Long 等非 Date 值）且 `param.timeFormat` 非 blank 时**：先 `DateUtils.parse(rawValue.toString())`（单参：`/`→`-`，按空格/冒号/毫秒推断 `yyyy-MM-dd`/`yyyy-MM-dd HH`/`yyyy-MM-dd HH:mm`/`yyyy-MM-dd HH:mm:ss`/`yyyy-MM-dd HH:mm:ss.SSS`），成功再按 `timeFormat` 格式化；失败回退 `toString`。以 Golden 固化（字符串日期 + `timeFormat`、解析失败回退两类）。
  - Rust `PrintData` 承载：`Date` 以“规范为 `yyyy-MM-dd HH:mm:ss` 的字符串 + `DateKind` 标记”表示（P3c `PrintDispatcher` 规范化）；`BigDecimal` 用 JSON 数字或原文字符串（超出 f64 精度时用字符串并登记 parity）。

**Tests:**
- Golden：生成器用例中的 `$P{}`/`$T{}`/`text` 前缀/实体用例逐字节对齐（Task 7–10 消费）；独立 `binding` 用例由 Java harness 通过生成器输出固化（`datas` 含 int/double/bool/string/null/嵌套 list/map，`typedDatas` 含真实 `Date`/`BigDecimal`/`Long`）。
- `should_replace_datasource_parameters_with_builtins_and_overlay`：内置变量覆盖行同名键；`sys_params` 覆盖内置；`Page X of Y`/`Entry`；未匹配 `$P{x}` 被清理；`$T{}` 只在表格内替换；null→空串。
- `should_replace_cross_placeholders_deterministically`：`{"a":"$P{b}","b":"X"}` 与反向两种输入，断言确定结果并与 Golden 对齐或记录 parity。
- `should_format_values_like_java_tostring`：`1.0`→`"1.0"`、`1e7`、`true`、`[1, a]`、对象（键序与 Golden 一致）、`Date`/`BigDecimal`/`Long`。
- `should_apply_time_format_to_non_date_values`：`2026-01-02` + `yyyy/MM/dd` → `2026/01/02`；`2026-01-02 03:04:05` + `HH:mm`；`abc` 解析失败回退原串；`timeFormat` blank/缺参不格式化。
- `should_clean_text_entity_in_source_order`：`&nbsp; `、`&nbsp;`、双空格（只替换一次）、`<div>`→`--\n--`、`</div>`、`&lt;`、`<br/>`；长度<5 不截断；恰好 5 字符截后为空。
- `should_handle_empty_table_rows_and_page_numbers`：`table_row=None` 不替换 `$T`；表头 `rows.get(start)` 为空 Map；page/total/tableSort 注入。
- [ ] Step 1: 写失败测试（含 Java Golden 对拍）。
- [ ] Step 2: 实现 `data.rs` 与 `preserve_order` 特性（或回退方案）；同步 `InstructionEnv` 时间格式化。
- [ ] Step 3: 提交 `feat(core): bind print datasource and table placeholders with java semantics`。

**审查门：** 替换算法钉死且交叉占位符有证据；`sys_params` 优先级；null 与嵌套值 toString；对象键序方案已落地并测试；`text` 前缀截断按 UTF-16；`clean_text_entity` 顺序；清理统一走 `java_replace_all`；`timeFormat` 分支；表头 `$T` 与 `tableSort` 口径；`staticBarcode/staticQrcode` 不做 `$P/$T`；时间注入可测试且生产默认真实时间。

**风险：** Java `Double.toString`/`LinkedHashMap.toString` 细节；Java 日期模式与 chrono 差异；`DateUtils.parse` 单参自动推断规则；交叉占位符的 JVM HashMap 顺序（parity）；`preserve_order` 对既有 `serde_json::Map` 使用点的影响（全量回归）；`requestTimeZone` 行级时区在 P3a 由 env 承载（P3c 每行构造 env，Task 13 复核）。

---

### Task 6: 指令公共编排、表格分页计划与分派/占位符路径

**依赖：** Task 3、4、5。

**Files:**
- Create: `crates/ol-core/src/print/plan.rs`、`crates/ol-core/src/print/instruction/mod.rs`、`crates/ol-core/src/print/dispatch.rs`
- Modify: `crates/ol-core/src/print/mod.rs`
- Test: `plan.rs`/`instruction/mod.rs`/`dispatch.rs` 内 `#[cfg(test)]`；`crates/ol-core/tests/print_dispatch_golden.rs`

**Interfaces:**
- `ol_core::print::plan`：
  - `pub enum BorderType { FourLine, ThreeLine, NoBottom, OnlyLeftRight }`。
  - `#[derive(Debug, Clone)] pub struct LabelSegment { pub label_index: usize, pub table_row_start: usize, pub table_row_end: usize, pub seg_page: i32, pub draw_table_header: bool, pub table_sort_base: i32, pub draw_non_table_components: bool }`（指令路径 `printLeftMm/printTopMm` 恒为左边距/上边距，行列不共页）。
  - **边距来源（源 NPE 边界）**：源 `leftMargin/topMargin` 直接 `panel.getPrintAttribute().getPrintLeftMargin()`，`PrintAttribute` 为 null 时源 NPE。P3a：`printAttribute` 为 Some 且字段 null → 0（同源）；`printAttribute` 为 None → 0 并 `warn!`（不 panic、不抛错），**作为新增容错登记 parity**。
  - `#[derive(Debug, Clone)] pub struct ComponentGroups { pub table: Option<usize>, pub header: Vec<usize>, pub detail: Vec<usize>, pub other: Vec<usize> }`（索引指向 `panel.model_list`；`inTable` 优先于表头区域；表头条件 `top>=table.top && top<table.top+preValue && left>=table.left && left<=table.left+table.width`）。
  - `pub fn group_components(panel: &PrintPanel) -> ComponentGroups`。
  - `pub fn build_segments(panel: &PrintPanel, datas: &[PrintData]) -> Vec<LabelSegment>`（无 table 每数据单段；有 table 按源 `buildLabelSegments` 行溢出；datas 空按 1 个占位数据 `label_index=0`；segments 为空兜底一段；`tableNotPrintHeight` null→0，`availableBottom = printTop + paperHeight - notPrint/s`；首行强制入段；无行时占一段并 `draw_table_header = decide_draw_header(1,..)`）。
  - `pub fn decide_draw_header(seg_page: i32, table_head_fix: i32, first_page_hidden: i32) -> bool`（首页 `firstPageHidden != 1`；后续 `tableHeadFix==1 || firstPageHidden==1`）。
  - `pub fn choose_border_type(panel: &PrintPanel, seg: &LabelSegment, local_idx: usize, seg_len: usize) -> BorderType`（按规格 §4；`tableSort` 1 基 = `table_sort_base + local_idx`）。
  - `pub fn parse_float_safely(value: Option<&str>) -> f32`（blank/非法→0.0，Java `Float.parseFloat` 语义；不 panic）。
  - 分页几何统一用 `floatdec`（`add/sub/div`）与 `effective_scale()`；不做总页数预计算。
- `ol_core::print::instruction`：
  - `pub struct GenerateMeta<'a> { pub panel: &'a PrintPanel, pub scale: i32, pub dpi: f32, pub copies: i32 }`。
  - `pub trait InstructionEmitter`：`emit_header(&self, meta: &GenerateMeta) -> String`；`emit_footer(...) -> String`；`to_dots(&self, mm: f32, dpi: f32) -> i32`；`emit_text/emit_barcode/emit_qrcode/emit_line/emit_box/emit_ellipse/emit_image/emit_table_border`（签名同源抽象钩子，x/y/w/h 已换算；`emit_round_rect` 默认转 `emit_box`）。
  - `pub fn generate_with_emitter<E: InstructionEmitter>(emitter, panel, datas: &[PrintData], ctx: &PdfPrintContext, env: &InstructionEnv) -> String`：移植 `AbstractInstructionGenerator.generate`（scale/dpi 兜底、组件分组、`LabelSegment` 构建、逐段 `emit_header + emitLabelSegment + emit_footer`、`currentPage=i+1`、`totalPage=segments.len()`、非表格组件仅首页段、`table` 跳过在输出阶段、表头/详情坐标与 y 偏移用 `floatdec`、`tableTextFirstShow==1` 的 `text` 仅 `r==0`、空 datas 占位段、空模板兜底段）。
  - **`emit_component` 分发清单（同源 `emitComponent`）**：`text|varText`→text；`line`→line；`box`→box；`circleRectangle`→`emit_round_rect`（默认 box）；`circle|ellipse`→ellipse；`breakeLine|arrow`→line；`image`→image（`preValue`）；`dynImage`→image（解析后的 codeText）；`qrcode|staticQrcode`→qrcode；`barcode|staticBarcode`→barcode；其余仅 `debug!` 跳过。**`staticBarcode/staticQrcode` 不在动态类型集合内、不做 `$P/$T`**，四语言 Golden 各含 static 用例。
  - `pub trait InstructionGenerator { fn generate(&self, panel, datas, ctx, env) -> String; }`；`#[derive(Clone, Copy)] pub enum InstructionKind { Zpl, Tspl, Epl, EscPos }`。
  - 图片辅助：`pub fn decode_base64_image(data: &str) -> Option<image::DynamicImage>`（Base64 标准解码；空/失败→None）；`pub fn scale_to_mono_hex(img, target_w: i32, target_h: i32) -> (Vec<u8>, usize)`（最近邻缩放到 `max(1,w)×max(1,h)`；RGB 均值 `<128` 黑=1；MSB 优先；返回字节与 bytesPerRow；透明通道按 `getRGB` 的 RGB 取值，测试用不透明 PNG）；十六进制大小写/行布局按源由 Golden 固化。
  - `pub fn to_dots_round(mm: f32, dpi: f32) -> i32`（`java_round(mm*dpi/25.4)`；`DEFAULT_DPI = 203.0`）；`pub fn line_thickness(dpi: f32, border_width: i32) -> i32`（`bw>0 ? max(1, java_round(bw*dpi/72.0)) : 1`）。
- `ol_core::print::dispatch`：
  - `pub fn render_instruction_frames(kind, template_format: Option<&str>, template_bytes: &[u8], datas: &[PrintData], ctx, env) -> Result<Vec<Vec<u8>>, AppError>`：
    - 显式 format 且已注册 → 解码（None→`AppError::internal(PLACEHOLDER_TEMPLATE_ERROR)`）→ `generate`（UTF-8 一次一帧）。
    - 否则占位符路径：模板按 Java `new String(bytes, UTF_8)` **lossy** 解码（非法字节→U+FFFD，不报错）；
    - **发送条件对齐源 `InstructionPrintUtil.doPrint`（`isNotEmpty(content) && !printDatas.isEmpty()`）**：模板为空串 → 空 frames；datas 空 → 空 frames；否则逐行字面量替换 `#key#`（按数据行条目，值 `java_value_to_string`，null→空串，不替换未出现的占位符，不遍历模板其他变量）→ 每行一帧 UTF-8。
    - 文件回退（`tempPath` + `readLine` 丢换行，评审 m7）不在 P3a：`dispatch` 只收内存字节，文件读取留给 P3c Provider 按源实现/登记 parity。
  - `pub trait RawPrinterBackend: Send + Sync { fn send_raw(&self, printer_name: &str, data: &[u8]) -> Result<(), AppError>; }`。
  - `pub fn send_instruction_frames(backend: &dyn RawPrinterBackend, printer_name: &str, frames: &[Vec<u8>]) -> Result<(), AppError>`：按序发送；异常包装 **`AppError::internal(format!("{SEND_ERROR_PREFIX}{cause}"))`，`SEND_ERROR_PREFIX = "打印服务异常:"`**（源 `ZplPrintProviderImpl.java:80`，TSPL/EPL/ESC-POS/OPTI_LABEL 同）；frames 空不调用后端。
  - 文案常量：`pub const PLACEHOLDER_TEMPLATE_ERROR: &str = "模板解析失败"; pub const SEND_ERROR_PREFIX: &str = "打印服务异常:";`（同步修订 `docs/specs/03-print-domain.md` 错误文案）。

**Tests:**
- Golden：`cases/dispatch/*.json` → `golden/dispatch/*.json` 的 `frames` 与 `render_instruction_frames` 输出逐字节相等（placeholder 多行/空数据/`#key#` 在起始位置/null 值/数字值/未匹配占位符保留；**空模板→0 帧**；**非法 UTF-8 模板→lossy 后发送**；显式 xml/json 走生成路径单帧；显式未注册 format 走 placeholder；坏模板错误文案）。
- `should_dispatch_static_components_in_all_languages`：四语言各一条含 `staticBarcode`/`staticQrcode` 的 Golden（不替换 `$P/$T`）。
- `should_report_print_attribute_none_margin_as_zero_with_warning`：`printAttribute=None` 时坐标按 0 计算且不 panic。
- `should_group_components_and_table_header_regions`：首个 table、`inTable` 优先、表头边界（`top==table.top`、`left==table.right` 闭区间；`top==table.top+headerH` 不算表头）、其它组件保序。
- `should_paginate_table_rows_with_source_rules`：首行强制入段；`availableBottom` 含 `tableNotPrintHeight`；`decideDrawHeader` 两种模式；无行占段；多数据独立分页；`tableSortBase` 连续 1 基。
- `should_choose_border_types_for_all_modes`：默认/`tableHeadFix`/`firstPageHidden` 的首页、段首、段中、段末、唯一行。
- `should_skip_table_and_components_by_need_print`：needPrint 空白=打印、`N` 跳过、table 跳过不影响段计划。
- `should_wrap_send_errors_and_count_frames`：fake backend 记录调用次数/字节；1 帧生成、N 帧占位、0 帧不发送；错误包装文案为 `打印服务异常:`。
- 测试命令（单过滤参数）：
  ```powershell
  cargo test -p ol-core print::plan
  cargo test -p ol-core print::dispatch
  cargo test -p ol-core print::instruction
  cargo test -p ol-core --test print_dispatch_golden
  ```
- [ ] Step 1: 写失败测试（含 dispatch Golden）。
- [ ] Step 2: 实现 `plan.rs`、公共编排/分发、`dispatch.rs`；建立 `RawPrinterBackend` trait；同步规格错误文案。
- [ ] Step 3: 提交 `feat(core): add instruction orchestration, table plan and dispatch paths`。

**审查门：** 与 `AbstractInstructionGenerator.java` 逐行差异说明；分发清单含 `staticBarcode/staticQrcode` 且不做 `$P/$T`；分页边界（`>` 与 `>=`、首行强制、`tableNotPrintHeight` 除法）；`tableSort` 连续；`needPrint` 短路位置；占位符路径（不嗅探/未注册走占位符/空模板与空数据都不发送/lossy 解码/一次性发送）；错误文案 `打印服务异常:`；`printAttribute=None` 容错与 parity；无 `unwrap`。

**风险：** 编排语义复杂，首版不符时以 Golden 为准改实现、不改 Golden；`tableTextFirstShow` 仅对 `text` 且 `r>0` 跳过（非段内局部）；TSPL/EPL 的 SIZE/份数不放生成器实例状态（`GenerateMeta` 传参）；`printAttribute=None` 容错是新增行为（parity）。

---

### Task 7: ZPL 指令生成器

**依赖：** Task 6。

**Files:**
- Create: `crates/ol-core/src/print/instruction/zpl.rs`
- Modify: `crates/ol-core/src/print/instruction/mod.rs`（`pub mod zpl;` 与 `InstructionKind` 构造）
- Test: `zpl.rs` 内 `#[cfg(test)]`；`crates/ol-core/tests/print_instruction_golden.rs`（按语言分模块）

**Interfaces:**
- `pub struct ZplGenerator;` 实现 `InstructionGenerator`，内部 `ZplEmitter` 实现 `InstructionEmitter`；`pub fn generate_zpl(panel, datas, ctx, env) -> String`。
- 对齐 `ZplInstructionGenerator.java`：头 `^XA\n`、尾 `^XZ\n`；text（`^FOx,y` + `w>0` 时 `^FB{w},{h},{fontH},{align},0` + `^A0N,{fontH},{fontH}` + `^FD{escaped}^FS\n`，fontH=`max(1, java_round(div(fontSize>0?fontSize:10, s, 10) * dpi / 72))`，align `mapAlign`：`"center"`->C、`"right"`->R、其余（`"left"`/null）->L（源实测），`escapeFd` 仅 `\n`→`\&`）；barcode（codeText 为空直接返回；`barH = codeHeight>0 ? max(1, toDots(div(codeHeight,s))) : max(1,h)`；`^BY2,2,barH` + `^FOx,y` + `cmd,barH` + `^FD{escaped}^FS\n`；`cmd`：EAN_13→`^BEN`、CODE_93→`^BKN`、EAN_8→`^B8N`、CODE_39→`^B3N`、ITF→`^B2N`、UPC_A→`^BUN`、PDF_417→`^B7N`、默认 `^BCN`）；qrcode（codeText 为空返回；`mag=clamp(w/10,1,10)`；`^FOx,y^BQN,2,{mag}^FDQA,{ec},{escaped}^FS\n`，ec 映射 H/L/M→同值、默认 Q）；line（`p`→垂直 `^GB1,h,{t},{color}`，`up`/`down`→`^GD{w},{h},{t},{color},L|R`，其余→水平 `^GB{w},1,{t},{color}`，端点以源为准）；box→`^GB{w},{h},{t},{color}`；circleRectangle→box；circle/ellipse→`^GC{diameter},{t},{color}`，`diameter=max(1,min(w,h))`；image（空/base64 失败/解码失败静默返回；needPrint 非 Y 跳过；`scaleToMono` 最近邻 + RGB 均值 `<128`→1 MSB；`^FOx,y^GFA,{total},{total},{bpr},{hex}^FS\n`，hex 大写 `%02X`）；table 边框（FOUR→`^GB max(1,w),max(1,h)`；THREE→左右 `^GB1,h` + 底 `^GBw,1`；NO_BOTTOM→顶+左右；ONLY_LEFT_RIGHT→左右；线端 `x+w`/`y+h`）；线宽/颜色（`borderWidth>0 ? max(1, java_round(bw*dpi/72.0)) : 1`；`zplColor`：`getPlainColor` 解析色值后按均值 <128 记为 B，否则记为 W，`#RGB`/`#RRGGBB`/空/null/normal→黑）。

**Tests:**
- Golden：`cases/instruction/zpl/*.json`（≥13）逐字节比对 `golden/instruction/zpl/*.txt`；覆盖 text 对齐/换行/字号/`w=0` 无 `^FB`、barcode 各格式/`codeHeight=0`、qrcode 各 ECC、line 四方向、box/circleRectangle、circle/ellipse、image 8×8 PNG、table 四种边框、多数据、空数据、$P/$T、203/300 DPI、needPrint N、staticBarcode/staticQrcode、多联行列不参与（只取 left/top margin）、`tableTextFirstShow`/表头隐藏分页。
- 移植 `ZplInstructionGeneratorTest` 关键断言作为诊断性单测；确定性两次生成相等。
- 测试命令：
  ```powershell
  cargo test -p ol-core print::instruction::zpl
  cargo test -p ol-core --test print_instruction_golden
  ```
- [ ] Step 1: 写失败测试（Golden 已存在）。
- [ ] Step 2: 实现 `zpl.rs`。
- [ ] Step 3: 提交 `feat(core): add zpl instruction generator`。

**审查门：** 逐字节差异定位；`^FB` 输出条件；线宽/颜色/端点；image 十六进制与行宽；空文本/空 Base64 静默返回；分页策略；无 `unwrap`。

**风险：** `^FB` 与 `mapAlign` 细节以源为准；图片缩放/阈值与 Java 解码差异（PNG 合成图对齐，JPEG 差异登记 parity）；`^FD` 中 `^`/`~` 源不转义，保持原样。

---

### Task 8: TSPL 指令生成器

**依赖：** 仅 Task 6（图片 helper 在 Task 6 的 `instruction/mod.rs`）；与 Task 7/9/10 可并行，共享 `instruction/mod.rs` 与 `print_instruction_golden.rs` 按“先到先合、各自只追加自己的 `mod` 行与测试模块”减少冲突。

**Files:**
- Create: `crates/ol-core/src/print/instruction/tspl.rs`
- Modify: `crates/ol-core/src/print/instruction/mod.rs`
- Test: `tspl.rs` 内单测；`print_instruction_golden.rs` 增加 tspl 模块

**Interfaces:**
- `pub struct TsplGenerator;` 实现 `InstructionGenerator`；`pub fn generate_tspl(...) -> String`。
- 对齐 `TsplInstructionGenerator.java`：`headerSize` = `SIZE {formatMm(panel.paper_width)},{formatMm(panel.paper_height)}\n`（`formatMm` 整数值去 `.0`，规则以源为准）；**`copies` 写死源 `resolveCopies`（源 `TsplInstructionGenerator.java:420-426`）：`ctx == null || ctx.copies <= 0 ? 1 : ctx.copies`**，Rust 侧 `ctx` 恒为 `PdfPrintContext`，即 `copies <= 0 → 1`；头 `SIZE...\nDIRECTION 1\nCLS\n`、尾 `PRINT {copies}\n`；`toDots = java_round(mm*dpi/25.4)`；text 多行拆分 `TEXT x,{y+i*fontH},"SIMPLIFIED CHINESE",{fontH},{rotate},"{escaped}"\n`；barcode `BARCODE x,y,"{type}",{barH},0,{rotate},2,2,"{data}"\n`（EAN13/39/EAN8/UPCA/ITF/默认 128）；qrcode `QRCODE x,y,{ecc},{cell},2,{rotate},0,"{data}"\n`（cell=clamp(w/10,1,10)，ecc 映射）；line `BAR`（p 竖线，其余水平）；box `BOX`；ellipse `ELLIPSE`；circle `CIRCLE`；image `BITMAP x,y,w,h,0,{hex}`；table 边框 FOUR `BOX` 其余 `BAR` 组合；转义 `\`→`\\`、`"`→`\"`。

**Tests:**
- Golden：`cases/instruction/tspl/*.json`（≥13，含 SIZE/PRINT copies=1/3、**copies=0 与 -1 → `PRINT 1`**、mm 小数、图像、表格四边框、分页、$P/$T、text 多行/转义、staticBarcode）。逐字节比对。
- 移植 `TsplInstructionGeneratorTest` 断言；确定性两次生成相等；空数据占位标签。
- 测试命令：
  ```powershell
  cargo test -p ol-core print::instruction::tspl
  cargo test -p ol-core --test print_instruction_golden
  ```
- [ ] Step 1: 写失败测试。
- [ ] Step 2: 实现 `tspl.rs`（无实例可变状态；SIZE/copies 经 `GenerateMeta`）。
- [ ] Step 3: 提交 `feat(core): add tspl instruction generator`。

**审查门：** SIZE 取 panel 纸宽/高（非 PrintAttribute）、PRINT 取 `resolveCopies`（≤0→1）、EPL 恒 1 的差异；mm 格式化；转义；图片位图；表边框；分页与公共编排一致。

**风险：** 源 TSPL 在 `generate` 内暂存 `headerSize/copies` 并在 finally 清理，移植为不可变传参确保每段头尾一致；`formatMm` 的整数判定与四舍五入。

---

### Task 9: EPL 指令生成器

**依赖：** 仅 Task 6；与 Task 7/8/10 可并行（共享文件按先到先合约定）。

**Files:**
- Create: `crates/ol-core/src/print/instruction/epl.rs`
- Modify: `crates/ol-core/src/print/instruction/mod.rs`
- Test: `epl.rs` 内单测；`print_instruction_golden.rs` 增加 epl 模块

**Interfaces:**
- `pub struct EplGenerator;` 实现 `InstructionGenerator`；`pub fn generate_epl(...) -> String`。
- 对齐 `EplInstructionGenerator.java`：头 `SIZE {mmInt(w)} mm,{mmInt(h)} mm\nCLS\n`、尾 `PRINT 1\n`（恒为 1）；`toDots`；text 每行 `T x,{y+i*fontH},{font(1-5)},{fontH},{rot},"{escaped}"\n`（`fontHeight = max(1, java_round(div(fontSize>0?fontSize:10, s) * dpi / 72))`；`chooseFont`：≤12→1、≤16→2、≤20→3、≤28→4、否则 5；`eplRotation` 量化到 90 倍数）；barcode `B x,y,{TYPE},{barH},0,{rot},2,4,"{data}"\n`（EAN13/CODE39/EAN8/UPCA/默认 CODE128）；qrcode `Q x,y,{module},M,2,{rot},"{data}"\n`（module=clamp(w/10,1,10)）；line `LO`（p 竖线，up/down 用 w,h，其余水平）；box `X x,y,{t},w,h`；ellipse/circle 转 `X` 方框 min(w,h)；image `GW x,y,{bpr},{h}\n` + 每行十六进制 + `\n`；table 边框 FOUR `X` 其余 `LO` 组合；转义 `"`→`""`。

**Tests:**
- Golden：`cases/instruction/epl/*.json`（≥13，含 header/footer、字体量化边界 12/16/20/28、旋转 0/90/180/270 与任意值、条码格式、二维码、图像多行、表格四边框、分页、$P/$T、空数据、staticQrcode）。逐字节比对。
- 移植 `EplInstructionGeneratorTest` 断言（含 Golden Master）。
- 测试命令：
  ```powershell
  cargo test -p ol-core print::instruction::epl
  cargo test -p ol-core --test print_instruction_golden
  ```
- [ ] Step 1: 写失败测试。
- [ ] Step 2: 实现 `epl.rs`。
- [ ] Step 3: 提交 `feat(core): add epl instruction generator`。

**审查门：** 字号→字体量化边界、旋转量化、`PRINT 1` 恒为 1、`mmInt` 取整、图片 `GW` 行宽、表格边框、与公共编排坐标一致。

**风险：** EPL 字体选择阈值与默认字号；旋转归一化（Java `%` 负数）；图像行十六进制小写与逐行 `\n`。

---

### Task 10: ESC/POS 指令生成器

**依赖：** 仅 Task 6；与 Task 7/8/9 可并行（共享文件按先到先合约定）。

**Files:**
- Create: `crates/ol-core/src/print/instruction/escpos.rs`
- Modify: `crates/ol-core/src/print/instruction/mod.rs`
- Test: `escpos.rs` 内单测；`print_instruction_golden.rs` 增加 escpos 模块

**Interfaces:**
- `pub struct EscPosGenerator;` 实现 `InstructionGenerator`；`pub fn generate_escpos(...) -> String`。
- 对齐 `EscPosInstructionGenerator.java`：头 `ESC @\n`、尾 `ESC d 1\n`；text（`ESC a {0/1/2}\n` + `GS ! {n}\n` + 每行文本 `\n`；`n = k<=1 ? 0 : (k | (k<<3))`，`k = clamp(java_round(fontSize>0?fontSize:8)/8, 1, 8)`）；barcode `GS k {m} {n} {data}\n`（m：EAN_13→2、EAN_8→3、CODE_39→4、UPC_A→0、ITF→5、默认 73；n = `code_text` 的 UTF-16 长度）；qrcode 五行可读标记（`GS ( k 49 49 2`/`49 50 {size}`/`49 51 {ec}`（L0/M1/Q2/H3，默认 2）/`49 80 0 {len} {data}`/`49 81 0`；`size = clamp(java_round(w/40),1,16)`）；line（`p`→`|`、`up`→`/`、`down`→`\`、水平 `-`×max(1,w/8)）；box 字符框（`+--+`/`|  |`，cols=max(2,w/8)、rows=min(5,max(2,h/16))）；ellipse `*` 框 min(w,h)；image `GS v 0 0 {xL} {xH} {yL} {yH} {hex}\n`（w/h 低/高字节）；table 字符边框 `+ - |`（cols=max(2,w/8)；FOUR/THREE/NO_BOTTOM/ONLY_LEFT_RIGHT 对应顶/中/底组合）。
- 输出为可读标记字符串经 UTF-8 编码，不产生 0x1B/0x1D 控制字节（评审 m1）。

**Tests:**
- Golden：`cases/instruction/escpos/*.json`（≥13，含 text 对齐/多行/字号、barcode m 映射、qrcode 五行与 ECC、line 四方向、box/ellipse、image、表格四边框、多数据、$P/$T、空数据、needPrint、staticBarcode）。逐字节比对。
- 移植 `EscPosInstructionGeneratorTest` 断言（含确定性/Golden Master）。
- 测试命令：
  ```powershell
  cargo test -p ol-core print::instruction::escpos
  cargo test -p ol-core --test print_instruction_golden
  ```
- [ ] Step 1: 写失败测试。
- [ ] Step 2: 实现 `escpos.rs`。
- [ ] Step 3: 提交 `feat(core): add esc-pos instruction generator`。

**审查门：** 字符框/线宽字符数、`GS k` 的 `n` 按 UTF-16、二维码 size/ec、图片小端字节、`ESC a` 对齐码、绝不输出原始 ESC 字节、表格字符边框组合。

**风险：** `GS k` data 含非 ASCII 时的长度；cols/rows 下限；部分组件投影为字符近似（不追求视觉等价，由 Golden 固化）。

---

### Task 11: 设计器保存前模板校验（`DesignerSaveValidator` 移植）

**依赖：** Task 2。

**Files:**
- Create: `crates/ol-core/src/print/validate.rs`
- Modify: `crates/ol-core/src/print/mod.rs`
- Test: `validate.rs` 内 `#[cfg(test)]`

**Interfaces:**
- `pub enum ValidationTarget { Paper, Model(usize) }`（`Model` 为传入 `models` 下标）。
- `pub struct ValidationError { pub target: ValidationTarget, pub message: String }`。
- `pub fn validate_save(panel: Option<&PrintPanel>, paper: Option<&PrintModel>, models: &[PrintModel], paper_w: f32, paper_h: f32) -> Vec<ValidationError>`：顺序同源——① `paper_w<=0 || paper_h<=0` → `Paper` 错误 `纸张宽高必须大于 0（当前 {w}×{h}mm）`（数值用 `java_float_to_string`，如 `0.0`）；② 多个 table 从第 2 个起逐个 `模板只允许一个动态表格`；③ 非 table 组件：`in_table` 或 `code_text` 含 `$T{`，无 table → `组件「{title}」{reason}，但模板没有表格`；有 table 但不在矩形内（含边界 `left>=table.left && top>=table.top && left+width<=table.left+table.width && top+height<=table.top+table.height`）→ `组件「{title}」{reason}，必须完全位于表格内`；`reason = uses_table_token ? "使用了表变量 $T{}" : "标记为表格内组件"`（同时满足取 `$T{}`）；④ `title_of = title 非空非 blank ? title : (classify 非空非 blank ? classify : "未命名组件")`（`java_is_blank`）；⑤ `panel` 参数保留（当前不读取）；`paper` 仅用于定位错误目标。
- 纯函数、只读、不做 UI 弹窗；P4 保存流程直接调用。

**Tests:**
- Golden：`cases/validate/*.json` → `golden/validate/*.json` 结构相等（target 下标/paper + message 逐字）。
- `should_validate_paper_size_with_java_float_text`：`0×0`、`60×-1`、`60×50`。
- `should_report_each_extra_table_from_second`：3 个 table → 2 条（第 2/3 个）。
- `should_require_in_table_components_inside_table`：无 table、完全在内（含边界）、越左/右/上/下、`inTable=false` 但 `$T{}`、两者同时出现 reason 为 `$T{}`、title 空白回退 classify、classify 空白回退 `未命名组件`。
- 测试命令：
  ```powershell
  cargo test -p ol-core print::validate
  ```
- [ ] Step 1: 写失败测试（含 Golden）。
- [ ] Step 2: 实现 `validate.rs`。
- [ ] Step 3: 提交 `feat(core): port designer save template validation`。

**审查门：** 错误顺序/数量；文案逐字（全角括号/逗号）；浮点文案；边界闭区间；`isBlank` 语义；不改动模型。

**风险：** `String.isBlank()` 与 `java_is_blank` 的空白定义需复核；文案中的 float 用 Java `Float.toString`。

---

### Task 12: winspool RAW 发送与系统打印机枚举

**依赖：** Task 6（`RawPrinterBackend` trait）。

**Files:**
- Create: `crates/ol-app/src/winspool.rs`（文件首 `#![allow(unsafe_code)]`）
- Modify: `crates/ol-app/src/main.rs`/`lib.rs`（模块声明，按现有 crate 入口）、`crates/ol-app/Cargo.toml`（windows features 加 `Win32_Graphics_Printing`）、`crates/ol-app/src/ports.rs`/`crates/ol-app/src/context.rs`（默认使用真实 `WinPrinterLister`，保留 `build_context_with_ports` 注入）
- Modify: `docs/parity/README.md`（P-15 打印机枚举接入；新增 Winspool/枚举 parity）、`CLAUDE.md`（FFI 白名单，待用户批准）
- Test: `winspool.rs` 内 `#[cfg(test)]`

**Interfaces:**
- `pub fn try_list_printer_names() -> Result<Vec<String>, AppError>`：`EnumPrintersW(PRINTER_ENUM_LOCAL | PRINTER_ENUM_CONNECTIONS, None, 2, ...)` 两次调用取 `PRINTER_INFO_2W`；按系统返回顺序提取 `pPrinterName`（按名称首次去重、空名过滤）；失败按 `GetLastError` 转 `AppError::internal`（文案 `枚举打印机失败: {code}`，记 parity）。
- `pub fn list_printer_names() -> Vec<String>`：失败 `warn!` 返回空列表（端口用）。
- `pub struct WinPrinterLister;` 实现 `crate::ports::PrinterLister`。
- `pub fn send_raw(printer_name: &str, data: &[u8]) -> Result<(), AppError>`：UTF-16 宽字符串；`OpenPrinterW` → `StartDocPrinterW(1, &DOC_INFO_1W { p_doc_name: null, p_output_file: null, p_datatype: "RAW" })` → `StartPagePrinter` → `WritePrinter`（按 `written` 累积循环直到写完或错误）→ `EndPagePrinter` → `EndDocPrinter` → `ClosePrinter`；任何步骤失败先清理已获取句柄/文档再返回错误（RAII guard 或显式收尾，保证 `ClosePrinter` 总被调用）；错误含 `GetLastError` 码与打印机名；空打印机名返回 `AppError::internal("打印机名称不能为空")`（不调用 FFI）；空数据按源允许（测试记录）。
- `pub struct WinRawPrinterBackend;` 实现 `ol_core::print::dispatch::RawPrinterBackend`。
- `AppContext` 默认 `printer_lister = Arc::new(WinPrinterLister)`；测试构造器仍可注入 `EmptyPrinterLister`/fake；保留 `EmptyPrinterLister`。

**Tests:**
- `should_list_printers_without_empty_names_or_duplicates`：`try_list_printer_names()` 返回 `Ok`；所有名非空、无重复；`OL_WINSPOOL_EXPECT_PRINTER` 设置时断言包含；本机默认允许空列表（不硬编码本机打印机名）。
- `should_reject_empty_printer_name_without_ffi`：`send_raw("", b"x")` 返回确定错误。
- `should_wrap_raw_printer_backend`：对不存在的打印机名返回 `Err`（含打印机名/错误码），不 panic；重复 50 次无句柄持续增长（可选人工观察）。
- `#[ignore] should_send_raw_to_real_printer`：仅当 `OL_TEST_PRINTER` 设置时运行，发送 `^XA^XZ` 并断言 `Ok`；本机无实体打印机，默认跳过并记录原因。
- 测试命令：
  ```powershell
  cargo test -p ol-app winspool
  $env:OL_TEST_PRINTER = '实际打印机名'; cargo test -p ol-app winspool -- --ignored --nocapture
  ```
- [ ] Step 1: 写失败测试（先验证 windows feature 名称与 API 绑定可编译）。
- [ ] Step 2: 实现 `winspool.rs`、替换默认 `PrinterLister`、更新 `context.rs` 与 parity。
- [ ] Step 3: 运行 `cargo test -p ol-app` 通过并提交 `feat(app): add winspool raw printing and printer enumeration`。

**审查门：** FFI 仅限本模块且有模块级 allow（`CLAUDE.md` 白名单同步，待批准）；所有错误路径释放句柄；`WritePrinter` 部分写循环；`DOC_INFO_1W` 的 `RAW` 宽字符串生命周期与空终止；枚举缓冲区对齐（`Vec<u64>`）与 `cbNeeded` 变化重试；`unsafe` 最小范围与安全注释。

**风险：** windows 0.62 函数所在 feature/命名（以 `cargo check` 报错与 crate 源码为准）；与 Java `PrintServiceLookup` 的列表/顺序/重复差异（parity）；`WritePrinter` 大缓冲区/部分写；中文/UNC 打印机名（UTF-16）；无实体打印机无法真机端到端（`#[ignore]` 门控）。

---

### Task 13: 集成验收、parity 与文档

**依赖：** Task 1–12。

**Files:**
- Create: `crates/ol-core/tests/print_acceptance.rs`（Golden 汇总/源 fixture 全链路断言）
- Modify: `docs/parity/README.md`、`docs/build-notes.md`、`docs/specs/03-print-domain.md`（错误文案与裁决）、`CLAUDE.md`（FFI 白名单，若批准）、`crates/ol-core/tests/fixtures/print/README.md`
- Modify: `.superpowers/sdd/p3a-print-instructions/progress.md`（不提交）

**验收内容：**
- 全量 Golden 对拍：`math/model/decode/instruction/dispatch/validate` 全通过；四语言指令逐字节一致；源夹具解码结果一致。
- 源项目只读复核：`git -C E:\projects\opti-label status --porcelain` 在全部任务前后一致；`%TEMP%` 临时目录清理。
- 真实/门控项：`OL_TEST_PRINTER` 的 winspool 发送、`OL_WINSPOOL_EXPECT_PRINTER` 的枚举命中；无实体打印机时记录跳过原因与替代证据。
- 行为边界：指令生成不依赖列/行布局；TSPL `PRINT` 取 `resolveCopies`（≤0→1）、EPL 恒 1；ESC/POS 文本化；`templateFormat` 显式注册才走生成；空模板与空数据都不发送。
- parity 登记（从 P-54 之后续写，状态 `待 P6 签收`）：XML 仅 UTF-8/解析器差异（P-57）、YAML 引擎差异（P-59）、Jackson 类型宽容差异（P-58，JSON/YAML 共用转换路径）、交叉占位符依赖 JVM HashMap 顺序（P-61）、JPEG/透明图像解码像素差异（P-73）、Win32 枚举列表/顺序/去重差异（P-77）、Winspool RAW 错误文案/作业名/数据类型差异（P-78）、空数据空作业行为（P-79）、格式注册表仅内置三格式（P-60）、`PrintData` 中 Date/BigDecimal 承载策略（P-62）、`text` 前缀代理对截断（P-63）、日期模式子集回退（P-64）、非表格与表格动态组件 `codeText=null` 容错（P-65）、`printAttribute=None` 边距容错（P-66）、指令分派文件回退不在 P3a（P-67）、`parse_float_safely` 表头高度解析差异（P-68）、表格行非对象元素容错（P-69）、指令坐标原生 float/floatdec 1 ulp 差异（P-70）、lossy UTF-8 替换粒度差异（P-71）、ZPL 边框/线条颜色解析容错（P-72）、TSPL 图像解码像素差异（P-74，同 P-73 口径）、EPL 图像解码像素差异（P-75，同 P-73 口径）、ESC/POS 图像解码像素差异（P-76，同 P-73 口径）、YAML/JSON 解码资源上限与解析深度差异（P-80）、图片格式覆盖差异（P-81）、极端坐标加法饱和与 Java int 回绕差异（P-82）、`floatdec` 非有限输入 IEEE 回退与 JSON 显式 null 列表归一（P-55/P-56 已登记）。P-15 更新为已接入真实 Winspool 枚举（枚举差异见 P-77）；P-37 仍由 P3c 关闭（P3a 已交付枚举与指令/RAW 域，识别中心打印链仍走占位端口）。
- 文档：`docs/build-notes.md` 追加 P3a Golden 生成方法/环境（JDK 25、`target\classes` 与 fat jar SHA256、PowerShell 5.1 脚本）、覆盖与验收结果；`docs/specs/03-print-domain.md` 记录错误文案 `打印服务异常:`（`send_instruction_frames` 持有唯一外层前缀，P3c 原样透传 `打印服务异常:`/`模板解析失败`、不再包装）与差异引用；`CLAUDE.md` FFI 白名单（若批准）。

**验收命令：**
```powershell
$env:PATH = "$env:TEMP\optilabel-tools\cmake\bin;$env:TEMP\optilabel-tools\nasm;$env:PATH"
$env:PERL = "$env:TEMP\optilabel-tools\strawberry\perl\bin\perl.exe"
$env:LIBCLANG_PATH = "$env:TEMP\optilabel-tools\libclang\clang\native"

powershell -NoProfile -File scripts\gen-p3a-goldens.ps1 -Verify
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test -p ol-core print
cargo test -p ol-core --test print_golden_manifest
cargo test -p ol-core --test print_model_golden
cargo test -p ol-core --test print_decode_golden
cargo test -p ol-core --test print_binding_golden
cargo test -p ol-core --test print_instruction_golden
cargo test -p ol-core --test print_dispatch_golden
cargo test -p ol-core --test print_acceptance
cargo test -p ol-app winspool
cargo test --workspace
cargo build -p ol-app
git diff --exit-code -- crates/ol-core/tests/fixtures/print
```
（测试命令必须在仓库根执行；`cargo test -p ol-core print` 是单一过滤参数。）

- [ ] Step 1: 汇总测试与 parity/文档更新。
- [ ] Step 2: 全量验证命令执行并记录输出与耗时；真实打印机门控项执行或记录跳过原因。
- [ ] Step 3: 提交 `docs(print): record p3a parity, golden provenance and verification`（可拆 `test(p3a)`/`docs(p3a)`）。

**审查门：** 全阶段终审：逐任务审查结论已关闭；无 Must-Fix 遗留；Golden 对拍证据可复现；parity 无漏记；源项目只读；无 `unwrap/expect/panic`；无 Co-Authored-By。

**风险：** 无打印机环境无法覆盖真实 Winspool 发送；Golden 与环境 JDK/源编译产物绑定需 README 固化；`serde_yaml` 差异可能导致要调整 cases（只调整用例输入，不改 Golden 期望）。

---

## 任务依赖与执行顺序

```
Task 1 (Java Golden harness/fixtures：target\classes + %TEMP%\BOOT-INF\lib)
  └─ Task 2 (models/context/floatdec)
       ├─ Task 3 (XML decode)
       │    └─ Task 4 (JSON/YAML/registry)
       │         └─ Task 5 (binding/data)
       │              └─ Task 6 (common plan/orchestration/dispatch)
       │                   ├─ Task 7  (ZPL)      ┐
       │                   ├─ Task 8  (TSPL)     ├ 仅依赖 6，四者可并行
       │                   ├─ Task 9  (EPL)      │
       │                   ├─ Task 10 (ESC/POS)  ┘
       │                   └─ Task 12 (winspool/enum)
       └─ Task 11 (validate)
Task 13 (acceptance) ← Task 1–12
```
- 串行关键路径：1 → 2 → 3 → 4 → 5 → 6 →（7/8/9/10 全部可并行）→ 13；11 与 12 可与关键路径并行。
- Task 3/4 可同人连续执行但各自保留测试周期与审查门；Task 7–10 由不同实现者并行时，共享的 `instruction/mod.rs` 与 `print_instruction_golden.rs` 按“先到先合、各自只追加自己的 `mod` 行与测试模块”约定减少冲突。
- 每个任务结束跑全量 `fmt/clippy/test workspace`；任务内先跑目标测试快速迭代。任务失败即停止后续批次并修复（符合用户流程要求）。

## SDD 工作区约定（`.superpowers/sdd/`）

- 本次计划工作区：`.superpowers/sdd/p3a-print-instructions/`（`.superpowers/sdd/.gitignore` 为 `*`，全部不入库）。
- 文件：`progress.md`（任务/实现者/状态/提交号/测试摘要/审查结论/阻塞项）、`task-XX-report.md`（实现要点、改动文件、命令与结果、偏差/parity）、`task-XX-review.md`（独立审查：必须修复/建议改进/仅供参考，修复回执）、`golden-provenance.md`（`target\classes` 与 fat jar SHA256、JDK 版本、依赖清单、生成命令与输出树 SHA256）、`review-r1-response.md`（本次修订回执）。
- 流程：实现者完成任务 → `progress.md` 标记待审 → 独立审查者写 `review` → 必须修复项修复并回归 → 审查通过后回写 `progress.md` 并提交代码（提交只含仓库代码/文档/fixtures，不含 `.superpowers/sdd`）。
- 与 P2 相同：每任务独立测试周期 + 独立审查门；审查者不审自己的实现；子 Agent 必须提供实际运行证据。

## Self-Review（计划自查）

- **路线图范围覆盖**：PrintPanel/PrintModel（Task 2）、XML/JSON/YAML 三解码器（Task 3/4）、格式分派/不嗅探/占位符路径（Task 4/6）、ZPL/TSPL/EPL/ESC-POS 四生成器（Task 7–10）、模板校验（Task 11）、winspool RAW（Task 6 trait + Task 12）、打印机枚举（Task 12）；Golden/验收（Task 1/13）。未越界到渲染、字体、条码、PDF、队列、Provider、UI（P3b/P3c/P4）。
- **规格/评审映射**：§3 模型与解码 → Task 2–4；§4 生成器 → Task 6–10；评审 M1 → Task 8/9；M2 → Task 4/6；m1 → Task 10；m8（模型 serde null）→ Task 2；M9（Java fixtures 为主 oracle）→ Task 1；错误文案以源 `ZplPrintProviderImpl.java:80` 为准 → Task 6 + 规格修订。
- **类型一致性**：`PrintPanel/PrintModel/ModelParameter/PanelDataSource/PanelDataset/PanelField/PanelQueryParam`（含 `is_fix`、列表默认 `[]`）由 Task 2 定义并被 Task 3/4/5/6/11 复用；`PdfPrintContext/InstructionEnv/PrintData` 由 Task 2/5 定义并被 Task 6–10 复用；`BorderType/LabelSegment/ComponentGroups` 由 Task 6 定义供生成器使用；`RawPrinterBackend` 由 Task 6 定义、Task 12 实现；`floatdec` 由 Task 2 定义、Task 3/5/6–11 复用（禁止旁路裸 f32）。
- **命令可执行性**：`cargo test` 全部单过滤参数；脚本与命令全部 5.1 兼容（`powershell -NoProfile -File`，无 `pwsh`）；避免 `Set-Content -Encoding UTF8` 写 BOM 的注意事项已写入 Task 1。
- **关键事实已核实**：fat jar 应用类在 `BOOT-INF/classes` 且混淆（不可反射）；`target\classes` 含未混淆类且可编译运行探针；`tar` 可解出 137 个依赖 jar；`*.rdlx-json` 为 ActiveReports 定义；`PrintModel.java:154 isFix`；`PanelDataSource.java:60`/`PanelDataset.java:31,35` 列表默认 `[]`；`ZplPrintProviderImpl.java:80` 为 `打印服务异常:`；`TsplInstructionGenerator.java:420-426` 的 `resolveCopies` 为 `copies <= 0 ? 1 : copies`；本机只有 Windows PowerShell 5.1。
- **已知风险/待确认**：见下节；若用户不批准新依赖/FFI 白名单/`preserve_order` 口径，需要先调整对应任务范围再开工。

## 待确认问题（需 Chief/用户决定）

1. **FFI 白名单**：需新增 `crates/ol-app/src/winspool.rs` 模块级 `#[allow(unsafe_code)]` 并同步 `CLAUDE.md`。建议批准；否则只能塞进 `native_window.rs`（职责混杂，不推荐）。
2. **新增依赖**：`ol-core` 需新增 `roxmltree`、`bigdecimal`，并开启 `serde_json/preserve_order`，引入 workspace 已有的 `image`。建议批准并钉版本（`preserve_order` 需全量回归确认无影响）。
3. **JSON/YAML 边界差异**：以 Golden 固化并登记 parity，不承诺重复键/锚点等怪异输入零差异。是否接受？
4. **XML 编码**：仅 UTF-8，非法字节按 lossy 处理；非 UTF-8 声明（GBK 等）记 parity——**需要用户确认存量模板没有 GBK 等非 UTF-8 编码**。
5. **模板校验归属**：`DesignerSaveValidator` 做成 `ol-core::print::validate` 纯函数供 P4 复用（P3a 只做纯函数与测试）。是否同意？
6. **真机验证**：本机无实体打印机，winspool RAW 真机发送以 `OL_TEST_PRINTER` 门控，验收用 fake backend + 真实枚举 + `#[ignore]` 用例。是否接受？
7. **枚举口径**：按 `EnumPrintersW(PRINTER_ENUM_LOCAL|PRINTER_ENUM_CONNECTIONS, level 2)` 返回顺序、按名称首次去重、不过滤虚拟打印机，与源差异记 parity。是否接受？
