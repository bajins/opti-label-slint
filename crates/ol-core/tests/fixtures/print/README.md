# P3a 打印指令域 Golden 夹具

本目录保存 P3a（打印指令域）的**字节级 Golden**：全部由源 Java 项目
`E:\projects\opti-label` 编译产物实测生成，不在仓库内手写期望输出。
源项目只读：本目录的生成脚本不写入源项目任何文件。

## 目录结构

| 路径 | 内容 |
| --- | --- |
| `cases/` | 生成器输入用例（JSON/XML/YAML 文本），由人工编写或从源项目派生 |
| `golden/` | 源实现输出的结果（`*.json` 为紧凑 JSON + 末尾 `\n`；`instruction/**/*.txt` 为 UTF-8 原样字节） |
| `MANIFEST.sha256` | `golden/` 下每个文件的 SHA256（小写十六进制），行格式 `<sha256>  golden/<相对路径>`，按路径排序、LF 换行；仅覆盖 `golden/**`，不含 `cases/**` |

仓库根 `.gitattributes` 将 `crates/ol-core/tests/fixtures/print/**` 标记为 `-text`，
防止 Git 换行转换破坏字节 Golden。

## 来源与版本

生成日期：2026-12-24。源项目构建产物为同一次 `mvn` 构建（2026-12-19），
脚本只读 `target\classes`（未混淆应用类）与 fat jar 内的依赖，不读取
`BOOT-INF/classes`（部分已混淆，如 `print/a/a.class`，不可用）。

| 产物 | 路径（源项目内） | SHA256 |
| --- | --- | --- |
| fat jar | `target\opti-label-1.0.0-shaded.jar`（220,500,004 B） | `aef88bef77b9699b1f84b5be62acc3d9621cf02f29420cb738eaa98149225bcf` |
| 应用类 | `target\classes`（695 个文件；按“相对路径 + NUL + 各文件 SHA256 + LF”顺序汇总） | `5a13567c52e60415c64baa9985749987a1335def7928f873aa81edf9ae666e9f` |
| 源模板 | `src\test\resources\fixtures\carr_label_temp_cl_01.xml` | `bf236cf8fdc4d3561b1fd372599b76f5bc3d7d3cfb4c982d78dd7baed10d7d60` |
| 源模板 | `src\test\resources\fixtures\seq_lpn_label_temp_cl_01.xml` | `f33acba25a49fefa6ed7e1b55ffd00e0c62c3ea4a3b726ae5f2cefb5970df666` |

- JDK：`javac 25.0.5.1` / `java 25.0.5.1`（LTS）。
- 依赖：从 fat jar 的 `BOOT-INF/lib` 解压的 137 个 jar，平铺到 `%TEMP%` 的临时目录后作为 classpath
  （不使用 fat jar 的应用类）。137 个 jar 的集合由上表 fat jar 的 SHA256 唯一确定（fat jar 内容不变则
  依赖集合不变），不单独固化逐项清单；核对 SHA256 后可用下列命令复现枚举（`<source>` 为源项目根目录）：

  ```powershell
  # 系统 tar 可直接读取 zip 格式的 fat jar
  & C:\Windows\System32\tar.exe -tf '<source>\target\opti-label-1.0.0-shaded.jar' |
      Select-String '^BOOT-INF/lib/[^/]+\.jar$'

  # tar 不可用时改用 .NET ZipFile
  Add-Type -AssemblyName System.IO.Compression.FileSystem
  [System.IO.Compression.ZipFile]::OpenRead('<source>\target\opti-label-1.0.0-shaded.jar').Entries |
      Where-Object { $_.FullName -match '^BOOT-INF/lib/[^/]+\.jar$' } |
      ForEach-Object { $_.FullName } | Sort-Object
  ```

  关键依赖版本：jackson-databind 3.1.8、jackson-core 3.1.8、jackson-annotations 2.21、dom4j 2.2.0、
  snakeyaml 2.7、commons-lang3 3.22.0、slf4j-api 2.0.20、pdfbox 3.0.8、spring-web / spring-core 7.1.0。
- 生成器：`tools/java-golden/PrintGoldenGen.java`（默认包，UTF-8 无 BOM，中文注释）。

## 复现命令

```powershell
# 生成（覆盖仓库 golden/ 与 MANIFEST.sha256；临时产物只写 %TEMP%）
powershell -NoProfile -File scripts\gen-p3a-goldens.ps1

# 只校验不改写仓库（在 %TEMP% 复制 cases 后运行，再比对两次输出、派生 cases、golden 与 MANIFEST）
powershell -NoProfile -File scripts\gen-p3a-goldens.ps1 -Verify

# 仓库内清单校验（不联网、不调用 Java）
cargo test -p ol-core --test print_golden_manifest
```

脚本流程（Windows PowerShell 5.1 兼容；脚本文件本身带 UTF-8 BOM，避免 5.1 按 ANSI 解码中文）：

1. `%TEMP%\ol-p3a-golden-<pid>` 下建 `deps`、`classes`、`out1`、`out2`；退出时清理（`-KeepTemp` 保留用于排查）。
2. `tar -xf <shaded.jar> -C <temp> BOOT-INF/lib` 解压依赖并平铺到 `deps`；`tar` 不可用时回退
   `System.IO.Compression.ZipFile`。
3. `javac -encoding UTF-8 -cp "<source>\target\classes;<temp>\deps\*" -d <temp>\classes tools\java-golden\PrintGoldenGen.java`。
4. 运行两次：
   `java -Dfile.encoding=UTF-8 -Djava.io.tmpdir=<temp> -cp "<temp>\classes;<source>\target\classes;<temp>\deps\*" PrintGoldenGen <sourceRoot> <casesDir> <out1|out2>`，
   比较两棵输出树 SHA256 完全一致（确定性）。
5. 非 `-Verify` 时清空仓库 `golden/` 后拷贝 `out1`，重写 `MANIFEST.sha256`；`-Verify` 时改为逐文件比对。
6. 脚本前后各执行一次 `git -C <source> status --porcelain` 并断言完全一致（源项目只读证据；
   源项目已有既有改动 `M pom.xml`，以“前后一致”为准）。

## 用例组

生成器按组执行，计数以 stdout 摘要（`PrintGoldenGen 完成: math=54 model=10 ... binding=20 ...`）为准：

| 组 | 用例数 | 输入 | Golden | 说明 |
| --- | --- | --- | --- | --- |
| `math` | 54 | `cases/math/*.json`（`op` + 字符串 `args`） | `golden/math/<name>.json`（`{"result": ...}` 或除零 `{"error": "除数不能为0"}`） | `BigDecimalUtil.add/sub/mul/div/round`、`Float/Double.toString`、`Math.round(float)` |
| `model` | 10 | `cases/model/*.json`（`sample`） | `golden/model/<sample>.json` | 默认对象与全字段对象的 Jackson 序列化（null 保留、基本类型 0/false、列表 `[]`） |
| `decode/xml` | 8 | `cases/decode/xml/*.xml` | `golden/decode/xml/<name>.json`（失败为字面量 `null`） | `DecodeXMLDoc.decodeXMLDoc(byte[])` |
| `decode/json` | 12 | `cases/decode/json/*.json` | `golden/decode/json/<name>.json` | 派生 6 例（每个可解码 XML 一例）+ 手写 6 例（`invalid_json`、`empty` 等） |
| `decode/yaml` | 11 | `cases/decode/yaml/*.yaml` | `golden/decode/yaml/<name>.json` | 派生 6 例（每个可解码 XML 一例）+ 手写 5 例（`invalid_yaml`、`scalar` 等） |
| `binding` | 20 | `cases/binding/*.json`（`mode` + `text` + 数据/参数） | `golden/binding/<name>.json`（`{"text": "<替换结果>"}`） | `AutoPrintUtil.replaceDatasourceParameterByData`（`$P{}`）与 `replaceTableParameterByData`（`$P{}` 后 `$T{}`）：内置变量/`sysParams` 覆盖、null、标量与嵌套值 `toString`、`Date`/`BigDecimal`/`Long`、`timeFormat`、交叉占位符、表格替换与未匹配清理 |
| `instruction` | 68 | `cases/instruction/{zpl,tspl,epl,escpos}/*.json`（每组 17 例） | `golden/instruction/<lang>/<name>.txt` | 四种生成器 `generate(...)` 输出的 UTF-8 字节原样写入 |
| `dispatch` | 7 | `cases/dispatch/*.json` | `golden/dispatch/<name>.json`（`{"frames": ["<base64>", ...]}`） | `InstructionPrintUtil.doPrint` 逐帧发送的字节（伪 `PrintService`，不打真实打印机）；`generator_zpl_raw` 走显式 `json` 格式生成路径 |
| `validate` | 11 | `cases/validate/*.json` | `golden/validate/<name>.json`（`{"errors": [{"model": <下标|"paper"|null>, "message": ...}]}`） | `DesignerSaveValidator.validate(panel, paper, models, paperW, paperH)`，`model` 用 `models` 下标表示 |

合计 201 个 Golden（`math` 54 + `model` 10 + `decode` 31 + `binding` 20 + `instruction` 68 + `dispatch` 7 + `validate` 11），
`cases/` 与 `golden/` 一一对应，逐文件 SHA256 固化于 `MANIFEST.sha256`。

`binding` 组由 P3a 数据绑定实现阶段（Task 5）扩展 Java harness 新增：仅调用源
`AutoPrintUtil.replaceDatasourceParameterByData`（`$P{}`）与 `replaceTableParameterByData`
（`$P{}` 后 `$T{}`）两个 public 方法，不属于 Task 1 的初始语料。`dispatch` 的
`generator_zpl_raw` 对应的显式格式生成路径已由 P3a 四语言生成器完整接入：四语言均已接入，
`generate_by_kind` 的 `None` 分支仅为未来扩展接缝，当前不可达。

## 派生 JSON/YAML 用例

源项目自带的 `min_pack_label_temp_ar_01.rdlx-json`、`seq_lpn_label_temp_ar_01.rdlx-json`
是 ActiveReports 报表定义（顶层 `isDirty/displayName/definition`，没有 `modelList/paperScale/printAttribute`），
**不是**打印模板 JSON，源 print 测试也只使用两个 XML，因此不作为用例。

`cases/decode/json/<同名>.json` 与 `cases/decode/yaml/<同名>.yaml` 由生成器每次运行时重写：
`DecodeXMLDoc.decodeXMLDoc` 读取 `cases/decode/xml/<同名>.xml` 得到 `PrintPanel`，用 Jackson
`writeValueAsString` 写成紧凑 JSON（末尾 `\n`），再用 SnakeYAML `Yaml.dump` 写出 YAML。
因此这两个目录只能由脚本重新生成，不得手工修改；`-Verify` 在 `%TEMP%` 的 cases 副本上运行，
并断言副本中重写的派生文件与仓库完全一致（证明派生可复现）。

## 时间确定性

源 `AutoPrintUtil.replaceDatasourceParameterByData` 在没有 `sysParams` 覆盖时用墙钟生成
`Date/Time/Datetime/Year/Month/Day`。生成器对**每一个** `binding`、`instruction`、`dispatch` 用例强制补齐
这六个键（`Date=2026-01-02`、`Time=03:04:05`、`Datetime=2026-01-02 03:04:05`、`Year=2026`、
`Month=01`、`Day=02`），用例显式提供的值优先；三个分组均在生成前经
`PrintModelUtil.pushSysParams` 落地，并在 `finally` 中 `clearSysParams` 清除；
`dates_and_sysparams` 用例同时固定显式覆盖值（`Date=1999-12-31`）与 `requestTimeZone`
（`typedDatas` 中以 `java.util.TimeZone` 对象承载，取 `Asia/Shanghai`）。
`var_text_bind` 用例的 `Date` 类型数据值由生成器以**系统默认时区**的本地时间构造，
故要求生成与验收处于同一时区；跨时区重生成需要连同该用例一并复核。

生成脚本每次运行两次并比较输出树 SHA256，用于发现随时间的漂移；验收时建议跨时间段
（至少间隔 2 小时）再执行一次 `-Verify`。

## typedDatas 与 sysParams

JSON 无法表达 Java 运行时类型，`instruction`/`dispatch` 用例可用 `typedDatas` 在首行数据中合并：

| `type` | 取值 | 构造结果 |
| --- | --- | --- |
| `Date` | `yyyy-MM-dd HH:mm:ss`（系统默认时区） | `java.util.Date` |
| `BigDecimal` | 十进制字符串 | `java.math.BigDecimal` |
| `Long` / `Integer` / `Double` / `Boolean` | 字面量 | 对应包装类型 |
| `TimeZone` | 时区 ID（如 `Asia/Shanghai`） | `java.util.TimeZone` |
| `String` | 任意文本 | `String` |
| `Null` | 忽略 | `null` |

`sysParams` 为 `Map<String,String>`，经 `pushSysParams` 在数据行与内置变量之后落地，优先于二者。

## binding 组

`cases/binding/<name>.json` 的 schema：

| 字段 | 说明 |
| --- | --- |
| `mode` | `datasource`（调用 `replaceDatasourceParameterByData`）或 `table`（构造 `codeText=text` 的 `PrintModel` 后调用 `replaceTableParameterByData`） |
| `text` | 待替换文本 |
| `datas` | 数据行数组；首行合并 `typedDatas` 后作为 `$P{}` 数据源 |
| `typedDatas` | 同 `instruction` 组，用于承载 JSON 无法表达的 `Date`/`BigDecimal`/`Long` 等运行时类型 |
| `params` | 参数配置数组（`{"id": ..., "timeFormat": ...}`），用于值格式化的 `timeFormat` 分支 |
| `currentPage` / `totalPage` / `tableSort` | 内置变量入参（缺省 1） |
| `sysParams` | 线程级系统参数覆盖（缺省时仍强制补齐六个日期变量） |
| `tableData` | `table` 模式下的 `$T{}` 表格行数据；缺失时传 `null`（不替换也不清理 `$T{}`） |

Golden 为 `{"text": "<源实现输出>"}`。`$P{}` 的交叉占位符（值中含另一占位符）在源实现中依赖
`HashMap` 遍历顺序：`cross_reverse` 用例 Java 得 `X`、Rust 按插入序得空串，`cross_forward`
两侧恰好一致；Java 值保留在 Golden 中，Rust 测试按插入序断言并登记 parity（见
`docs/parity/README.md` P-61）。`cross_symmetric` 的结果与遍历顺序无关，参与逐字节比对。

## 已知源行为备注

- `div(x, 0)` 抛 `IllegalArgumentException("除数不能为0")`，Golden 记录为 `{"error": "除数不能为0"}`。
- 带 `<!DOCTYPE>`（含外部实体声明）的 XML 被安全解析配置拒绝，Golden 为 `null`。
- `instruction` 用例中出现 `<image>` 组件时，图片按 base64 解码，解码失败仅静默跳过（对齐源 `warn` 行为）；
  生成器不校验图片内容，`image_png` 用例只是提供一段 8×8 PNG 的 base64 输入。
