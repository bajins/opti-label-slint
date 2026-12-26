# P3c 线协议 Java Golden 夹具

本目录保存 P3c 打印引擎线协议的 **Java 实测夹具**：全部由源 Java 项目
`E:\projects\opti-label` 编译产物与 Spring Boot 自动配置的 Jackson 序列化产生，
不在仓库内手写期望输出。源项目只读：生成脚本不写入源项目任何文件。

## 目录结构

| 路径 | 内容 |
| --- | --- |
| `connect_test.json` | `ConnectTestResult` 序列化（`msg`/`state`/固定 `Date` 的 `currentTime`） |
| `print_task_result.json` | `PrintTaskResult` 成功完成样例（`SUCCESS`） |
| `print_task_result_pending.json` | `PrintTaskResult` 待处理样例（`PENDING`、`resultMsg=null`、`finishTime=0`） |
| `print_task_result_missing.json` | `PrintTaskResult` 任务不存在样例（`taskId=null`、`FAIL`、`任务不存在`） |
| `print_request_full.json` | `PrintRequest` 21 个线协议字段全填充样例（含 Base64 字节字段与保持键序的 `printDatas`） |
| `print_request_minimal.json` | 空 `PrintRequest`（证明 Jackson 默认包含全部 null 字段且不含 `@JsonIgnore` 字段） |
| `print_request_unknown.json` | 含未知字段的 `PrintRequest` 反序列化再序列化（证明未知字段被忽略） |
| `content_codec.json` | 源 `ContentCodec.decodeText` 对各类 JSON 值形态的解码结果 |
| `MANIFEST.sha256` | 上述 `*.json` 的 SHA256（小写十六进制），行格式 `<sha256>  <相对路径>`，按路径排序、LF 换行 |

仓库根 `.gitattributes` 将 `crates/ol-print/tests/fixtures/wire/**` 标记为 `-text`，
防止 Git 换行转换破坏字节基线。所有 JSON 均为紧凑 JSON + 末尾 LF。

## 来源与版本

生成日期：2026-12-26。源项目构建产物为 2026-12-19 的同一次 `mvn` 构建，
脚本只读 `target\classes`（未混淆应用类）与 fat jar 内的依赖，不读取
`BOOT-INF/classes`（部分已混淆，不可用）。

| 产物 | 路径（源项目内） | SHA256 |
| --- | --- | --- |
| fat jar | `target\opti-label-1.0.0-shaded.jar`（220,500,004 B，137 个 `BOOT-INF/lib` jar） | `aef88bef77b9699b1f84b5be62acc3d9621cf02f29420cb738eaa98149225bcf` |
| 应用类 | `target\classes`（与 P3a/P3b 夹具同一构建） | 见 `crates/ol-core/tests/fixtures/print/README.md` |

- JDK：`javac 25.0.5.1` / `java 25.0.5.1`（LTS）。
- 关键依赖版本（从 fat jar `BOOT-INF/lib` 解压）：`spring-boot 4.2.0`、
  `spring-boot-jackson 4.2.0`、`jackson-databind 3.1.8`、`jackson-core 3.1.8`、
  `jackson-annotations 2.21`、`snakeyaml 2.7`。
- 生成器：`tools/java-golden/PrintWireGoldenGen.java`（默认包，UTF-8 无 BOM，中文注释）。

## 复现命令

```powershell
# 生成（覆盖本目录 *.json 与 MANIFEST.sha256，保留 README.md；临时产物只写 %TEMP%）
powershell -NoProfile -File scripts\gen-p3c-goldens.ps1

# 只校验不改写仓库（运行两次比较输出树，再比对仓库夹具与 MANIFEST）
powershell -NoProfile -File scripts\gen-p3c-goldens.ps1 -Verify
```

脚本流程与 P3a/P3b 一致：

1. 用系统 `tar.exe`（回退 .NET `ZipFile`）从 fat jar 解压 `BOOT-INF/lib` 到
   `%TEMP%\ol-p3c-golden-<pid>\deps`；
2. 编译 `PrintWireGoldenGen.java`：`javac -encoding UTF-8 -cp
   "E:\projects\opti-label\target\classes;%TEMP%\ol-p3c-golden-<pid>\deps\*" -d classes
   tools\java-golden\PrintWireGoldenGen.java`；
3. 运行两次：`java -Dfile.encoding=UTF-8 -cp
   "classes;E:\projects\opti-label\target\classes;deps\*" PrintWireGoldenGen <outDir>`；
4. 比较两次输出树 SHA256（确定性），生成模式写入本目录与 `MANIFEST.sha256`，
   `-Verify` 只比对不改写；脚本前后断言源项目 `git status --porcelain` 一致。

## Jackson 自动配置证据

生成器不手写 `JsonMapper` 配置，而是通过只注册
`org.springframework.boot.jackson.autoconfigure.JacksonAutoConfiguration` 的最小
`AnnotationConfigApplicationContext` 取得源应用同款的 `ObjectMapper` 单例
（源 `DatabaseManager` 注入的也是该 bean）。探针运行时打印：

```text
mapper=tools.jackson.databind.json.JsonMapper
jackson=3.1.8
springBoot=4.2.0
```

对 `spring-boot-jackson-4.2.0.jar` 的 `JacksonAutoConfiguration` 字节码核对
（`javap -p -c`）：`AbstractMapperBuilderCustomizer` 关闭
`DateTimeFeature.WRITE_DATES_AS_TIMESTAMPS`、`DeserializationFeature.FAIL_ON_UNKNOWN_PROPERTIES`
与 `MapperFeature.DEFAULT_VIEW_INCLUSION`，且 `JacksonProperties` 默认未设置
`dateFormat`/`timeZone`（Jackson 默认 UTC）。

由上述配置实测得到的线协议默认值（已固化到各夹具）：

| 行为 | 实测结果 |
| --- | --- |
| `java.util.Date` 格式 | ISO-8601 带毫秒、UTC 以 `Z` 结尾：`"2026-01-02T03:04:05.000Z"`（固定 `new Date(1767323045000L)`） |
| 属性顺序 | Jackson 3 默认按属性名字母序输出（如 `connect_test.json` 为 `currentTime`/`msg`/`state`；Rust 结构体按源码声明序序列化，契约测试按 JSON 键值逐键比对） |
| null 字段 | 默认包含（`"resultMsg":null`、空 `PrintRequest` 输出全部 21 个 null 字段） |
| 枚举 | 序列化为枚举名大写（`PENDING`/`RUNNING`/`SUCCESS`/`FAIL`） |
| `byte[]` 字段 | 标准 Base64（带 `=` 填充）字符串，如 `labelTempData`/`pdfData` |
| `@JsonIgnore` | `tempDataByte`、`requestTimeZone`、`isSyncMode` 均不出现在序列化结果 |
| 未知字段 | 反序列化忽略（`print_request_unknown.json`） |
| `ContentCodec.decodeText` | 见 `content_codec.json`：字符串按 `^[A-Za-z0-9+/]+={0,2}$` 且长度 ≥4 且为 4 的倍数的判定顺序解码；数字数组按 `List<Integer>.toString()` 为 `"[72, 105]"`；对象为 `"{b=2, a=x}"`；`"AB=="` 解码为 `"\u0000"`；`"1234"` 解码为非 UTF-8 字节后按 UTF-8 替换字符输出 `"\uFFFDm\uFFFD"`；布尔 `true` 的 `"true"` 恰为 4 位 Base64 字符，解码为 `"\uFFFD\uFFFD\uFFFD"` |
