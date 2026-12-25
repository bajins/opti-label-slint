# Java 语义兼容规格（正则 / 字符串 / 日期时间）

> 来源：设计审核 B1/B2/M4 修订。实现位置：`ol-core::javacompat`。所有兼容函数必须有 NBSP、全角空格、非 BMP、土耳其 İ、非法正则等边界用例。

## 1. 正则引擎（pcre2）

- 选用 `pcre2` crate（8-bit，UTF 模式），**不启用 UCP**（保持 `\d \w \s \b` 为 ASCII 语义，与 Java 默认一致）。
- 支持 Java 语法：lookaround（含命名组前瞻 `(?=(?<name>...))`，规则生成器产物）、命名组 `(?<name>...)`、反向引用 `\1`、原子组、占有量词、`\Q...\E`、内联 flags `(?i)` 等（PCRE2 超集覆盖）。
- 不支持的语法（PCRE2 也不支持或语义不同）：`\R` 与 Java 一致——PCRE2 默认 `BSR_UNICODE` 匹配 CRLF 或 `\n`/`\v`/`\f`/`\r`/NEL/U+2028/U+2029，与 Java `\R` 相同，不依赖 `(*ANY)`（`(*ANY)` 只设置 newline convention，控制 `.` 与 `^`/`$`）；任何编译失败视为「未命中」（与 Java `PatternSyntaxException` → miss 一致），**保存时**（RuleExpressionValidator）显式报错不允许静默降级。
- **行终止符（2026-12-25）**：编译前统一加 `(*ANY)` 起始项，缓存键仍为原始 pattern。PCRE2 `ANY` 把 LF、CR、CRLF、VT（U+000B）、FF（U+000C）、NEL（U+0085）、U+2028、U+2029 视为换行；Java `Pattern` 默认把 `\n`、`\r\n`、`\r`、NEL、U+2028、U+2029 视为行终止符，`.` 不匹配它们，`$`/`\Z` 可在末尾终止符前匹配，多行模式下 `^` 在终止符之后匹配。CR/CRLF/LF/NEL/U+2028/U+2029 已对齐（按 JDK 25 语义编写的内联用例）；VT/FF 残差登记 P-83（PCRE2 视为终止符而 Java 不视为，仅影响 `.`、`$`、`\Z` 与多行 `^` 对这两个字符的行为）。
- 编译错误描述中的 `at offset N` 因 6 字节 `(*ANY)` 前缀整体后移 6（PCRE2 按字节计）；仅影响诊断数值，不影响合法/非法判定，不做补偿。
- `find()` = PCRE2 `pcre2_match` 从 start_offset 搜索（可循环）；`matches()` = 锚定整串（PCRE2_ANCHORED + PCRE2_ENDANCHORED，或 `\A(?:...)\z` 包裹）。
- `$`/`\Z`/多行 `^` 锚点：PCRE2 在 `(*ANY)` 下允许 `$`/`\Z` 匹配末尾任一终止符前、多行 `^` 匹配终止符之后（与 Java 默认一致，不加 `PCRE2_DOLLAR_ENDONLY`）；VT/FF 差异见 P-83。
- 命名组：PCRE2 名称表；`group(name)` 未知名称 → 调用方按 Java 语义处理（`replaceGroupRefs` 中未知名称返回空串，而不是抛错）。
- 数字组 `group(n)`：越界或未参与 → 空串（`replaceGroupRefs` 语义）或错误（`replaceAll` 语义）按各自函数定义。
- 缓存：编译结果按 (pattern, flags) 缓存；非法正则不缓存（与源 `PATTERN_CACHE` 一致），上限 16384（LRU 即可）。
- **差分测试**：用 Java 生成一组 Golden（pattern, input → find/captures/replaceAll 结果），覆盖：lookahead 命名组、`\d/\w` ASCII 行为、`$` 末尾换行、多行、非法正则、`$1x` 与 `$12` 贪婪组号、`\$` 转义、空匹配、Unicode 文本。

### 1.1 Java `replaceAll` 兼容替换器

`java_replace_all(value, search_regex, replacement) -> Result<String, JavaReplaceError>`：

- 用 PCRE2 global match（find 或 matches 语义按调用点；`EscapeExpressionProcessor.applyEscape` 用 Java `String.replaceAll` = `Pattern.compile(search).matcher(value).replaceAll(replace)`）。
- 替换串解析（Java `Matcher.appendReplacement` 规则）：
  - `\` 后跟任意字符 → 字面该字符（`\\` → `\`，`\$` → `$`）。
  - `$` 后 `{name}` → 命名组（不存在 → 错误）；`$` 后数字：贪婪读取后续数字，使组号 `<= groupCount` 的最长前缀成立，其余数字作字面（如 groupCount=1 时 `$12` = group1 + `"2"`）；组号 0 = 整段匹配；组号 > groupCount → 错误。
  - Java 实测：只有 `${name}` 是合法的命名组引用；`$name`（无花括号）与 `$$` 都不是合法组引用，Java 抛出 `IllegalArgumentException: Illegal group reference`（内部报错 `BadDollar`），实现映射为 `JavaReplaceError`。`replaceGroupRefs` 的 `$name`/`$$` 语义见 §1.2，本函数不复用。
  - 末尾孤立 `\` 或 `$`（无合法内容）→ 错误。
- 匹配到但引用不存在的组 → 返回 `JavaReplaceError`；调用方（EscapeExpressionProcessor）按源码语义 warn 跳过该行、保留原值。
- 未匹配任何位置时结果 = 原值。
- 空匹配替换推进规则与 Java 一致（避免死循环）。

### 1.2 分组引用替换（`RegexGroups.replaceGroupRefs`）

- Token 正则（原样）：`\$\$|\$(?:(\d+)|([A-Za-z][A-Za-z0-9]*))`。
- 语义：`$$` → 字面 `$`；`$n` 解析 int 失败或 `n > groupCount` 或 `n < 0` → `""`，否则 `group(n)`，null 组 → `""`；`$name` 未知 → `""`；其余字符原样输出。输出结果不再做二次替换（一次性扫描）。
- 数字溢出（超长数字串）按 parse 失败 → `""`（源用 long 校验防溢出）。

## 2. Java 字符串原语

| 函数 | 定义（对齐 java.lang） |
|---|---|
| `java_trim(s)` | 去除首尾 `char <= '\u0020'` 的字符（**不去** NBSP U+00A0、U+3000、U+2000 等） |
| `java_is_whitespace(ch)` | Java `Character.isWhitespace(int)` 规则：Unicode SPACE_SEPARATOR/LINE_SEPARATOR/PARAGRAPH_SEPARATOR 但不含非断行空格 U+00A0/U+2007/U+202F；另含 `\t \n \x0B \f \r \x1C \x1D \x1E \x1F` |
| `java_is_blank(s)` | 所有码点满足 `java_is_whitespace`（空串 true）。注意：NBSP 不是 blank；U+3000 是 blank |
| `is_pure_digits(s)` | 仅 ASCII `0-9` 且非空 |
| `strip_blank_chars(s)` | 去除两端 `" \t\r\n\u00A0\u3000"`（Excel 导入用） |
| `to_lower_root(s)` | Unicode 简单/完整小写（Rust `to_lowercase`），不依赖 locale |
| `contains_ignore_case(haystack, needle)` | needle 先 `to_lower_root`，haystack 先 `to_lower_root` 再 contains |

- **UTF-16 码元语义**：`FuzzyTextMatcher` 的 n-gram、`findAnchors` 的偏移与切片按 UTF-16 码元（Java `charAt/substring`）实现。提供 `Utf16Str` 封装（`Vec<u16>` + 从 `&str` 转换），n-gram 为 `Vec<u16>` 集合，`extractAfterAnchor` 返回 `String::from_utf16_lossy`。
- `Character.isWhitespace(cp)` 用于 `extractAfterAnchor` 的前缀分隔符判断（空白、`:`、`：`）。
- 大小写：所有比较使用 `to_lower_root`，与 `Locale.ROOT` 对齐。

## 3. Java 日期时间（java.time 模式子集）

源 `EscapeExpressionProcessor` 使用 `DateTimeFormatter.ofPattern` 解析/格式化，另有自定义周格式与时间后缀。实现 `JavaDateTime`：

### 3.1 模式解析器

- 支持字母（大小写敏感）：
  - `y`（year-of-era，宽度 1/2/4：2 位按 2000–2099 窗口）、`u`（year）、`Y`（week-based-year，同 y 宽度语义）
  - `M`（month 1–12，宽度 1/2）、`d`（day-of-month）
  - `H`（0–23）、`m`（0–59）、`s`（0–59）、`S`（fraction-of-second，宽度 1–9 即精确位数，宽度 ≥10 视为不支持）
  - `w`（week-of-week-based-year，**遵循源自定义周格式语义**：在 `buildWeekFormatter` 路径中 `yyyy/yy` 映射为 WEEK_BASED_YEAR，`ww/w` 映射为 ISO week，见 04 §6；通用路径下 java.time 中 `Y` 才是 week-based-year，`w` 是 week-of-week-based-year）
  - 字面量 `'...'`（`''` 表示单引号）；未加引号字母若不在支持集 → 解析失败（返回 None），与 java.time 抛 IllegalArgumentException → 落空一致。
- 解析严格度对齐 `ResolverStyle.SMART`：日超出当月天数时钳制到当月最后一天（如 2024-02-30 → 2024-02-29）；月份/小时越界 → 失败。
- `S` 宽度解析与格式化实测（JDK 25，`ofPattern` 默认 `ResolverStyle.SMART`）：解析时必须恰好消费模式宽度位数，不足（含小数点后 0 位）或超过均失败（文本解析严格度独立于 resolver style，STRICT/SMART/LENIENT 表现一致）；数值按宽度右补零为 9 位纳秒（`S` + `.5` → 500000000，`SSS` + `.123` → 123000000）。
- 输出格式化：宽度补齐（2 位补零；`M/d/H` 不补零），fraction 按宽度截断/补齐（向下取整不四舍五入，尾零按宽度保留；纳秒 123456789 配 `SSS` → `123`，纳秒 0 配 `SSS` → `000`）。
- 缓存：256 条，access 后 1h 过期。

### 3.2 语义函数（与 04 §6 一致）

- `parse_explicit_source(value, source_spec)`：`epoch`（10 位秒）与 `epoch_ms`（13 位毫秒）→ 系统本地时区 `LocalDateTime`；其他为模式解析（`parseAndNormalize`）；解析失败且模式不含时间字母且值含空格时做时间后缀拆分（`H[:m[:s[(. | :) 1-3 位毫秒]]]`）。
- `auto_detect`：位数分流 13/10/14/12/6/8/4；非纯数字按 28 条 `AUTO_DETECT_PATTERN_LIST` 顺序尝试；全失败做时间后缀拆分递归。
- `normalize`：有 HOUR_OF_DAY → LocalDateTime；有 DAY_OF_MONTH → LocalDate.atStartOfDay；有 YEAR+MONTH → 当月 1 日；WEEK_BASED_YEAR+week → ISO 周周一（`LocalDate::of(weekYear,1,4).with(ISO dayOfWeek,1).plusWeeks(week-1)` 且回验 weekYear 一致）；否则 LocalDate.atStartOfDay。
- 测试固定时区（如 `Asia/Shanghai`，进程级设置）；24 格式 + 周 + epoch + 时间后缀的 Golden 由 Java 生成并提交为 fixtures。

## 4. 浮点数值（`floatdec`）

实现位置：`ol-core::javacompat::floatdec`。打印指令中的坐标、缩放与数值文本必须与源 Java 逐字一致，禁止旁路裸 `f32` 四则或 Rust `round()`。

- `java_float_to_string(f32)` / `java_double_to_string(f64)`：对齐 JDK `Float.toString` / `Double.toString`。
  - 特殊值：`NaN`、`Infinity`、`-Infinity`、`-0.0`；整数值补 `.0`（如 `1.0`、`1000000.0`）。
  - 十进制选取：最短有效数字；当最短长度为 1 时按 Java 规范把候选扩大到「长度 1–2 且可往返」的最接近十进制（如 f32 最小次正规数 `1.4E-45`、f64 最小次正规数 `4.9E-324`），等距时取有效数字为偶数者。
  - 排版：科学指数 `e ∈ [-3, 7)` 用普通小数（`0.001`、`9999999.0`），否则 `d.dddE±n`（小数部分至少一位，如 `1.0E7`、`1.0E-4`、`3.4028235E38`）。
- `add/sub/mul`：两侧先 `Float.toString` → `BigDecimal` 精确十进制运算 → 按 `BigDecimal.floatValue()` 的正确舍入回 `f32`（禁止裸 f32 运算）。非有限值没有十进制表示（源抛 `NumberFormatException`），回退为 IEEE 运算结果，不 panic。非有限值可由模板 `preValue` 等文本解析产生（`NaN`/`Infinity`/`1e39`，解析口径见 P-68）；源在 `BigDecimalUtil` 处抛异常中止指令生成，Rust 继续输出异常坐标（P-55/P-68）。
- `div(dividend, divisor, scale)`：除数 `0`（含 `-0.0`）返回 `FloatDecError::DivideByZero`（Display 为 `除数不能为0`，对应源 `IllegalArgumentException`）；`BigDecimal` 商按 HALF_UP 保留 `scale` 位小数，默认 `DEFAULT_DIV_SCALE = 10`。调用方分母恒为 `effective_scale() >= 1`，出现该错误视为内部缺陷并转 `AppError::internal`。
- `round_half_up(v, scale)`：等价 `new BigDecimal(Float.toString(v)).setScale(scale, HALF_UP).floatValue()`；负数按远离零进位（`-1.25` 保留一位为 `-1.3`）。
- `java_round(v)`：`Math.round(float)`——取最接近的 `int`，`.5` 向正无穷进位；`NaN → 0`；`+∞` 或超出 `i32::MAX → i32::MAX`；`-∞` 或低于 `i32::MIN → i32::MIN`。实现按 JDK 位运算路径（`ulp < 1` 时整数移位，其余按 `(int)` 截断/饱和），而非朴素 `floor(v + 0.5f)`：`|v| ≥ 2^23` 时 f32 已是整数，朴素写法会因就近取偶把奇整数抬高（如 `16777215.0` 得 16777216，Java 返回 16777215）。因此 `-0.5 → 0`、`-2.5 → -2`。
- Golden：`crates/ol-core/tests/fixtures/print/{cases,golden}/math`（54 例，由源 Java 生成），由 `crates/ol-core/tests/print_model_golden.rs` 逐条校验。

## 5. 测试与验收

- `javacompat` 模块 100% 单测覆盖上述对照表；Java Golden 语料放在 `crates/ol-core/tests/fixtures/javacompat/`。
- 任何不支持的 Java 模式/正则：保存校验报错；运行时按源码语义「落空/未命中」，不 panic。
