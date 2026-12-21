# P0 地基与冒烟 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 交付可启动、可激活、可配置 SQLCipher 数据库、可登录进入主界面占位壳的 Rust + Slint 应用，并完成全部关键依赖的构建冒烟与 Java 语义兼容层。

**Architecture:** Cargo 工作区（`ol-core` 核心域 / `ol-license-issuer` 独立签发 CLI / `ol-app` Slint 桌面应用）；`ol-core` 以纯逻辑（javacompat、crypto、license、db、config、logging、single_instance）为主，可全量单测；`ol-app` 以 Slint 声明式 UI + Rust 视图模型；构建冒烟用独立 `spikes/` 子工程验证重依赖。

**Tech Stack:** Rust 1.100（MSVC，edition 2024）、slint 1.19.1、rusqlite 0.43（`bundled-sqlcipher-vendored-openssl`）+ r2d2_sqlite 0.38、pcre2 0.2、rsa 0.10 + aes-gcm 0.11 + sha2 0.11 + base64 0.23、bcrypt 0.19、chrono 0.4、serde/serde_json/serde_yaml、flate2 1.1、tracing 0.1、thiserror 2、windows 0.62、fs2 0.4、tray-icon 0.28、muda 0.22、rfd 0.18、arboard 3.7。

**Spec:** `docs/superpowers/specs/2026-12-19-opti-label-rust-slint-design.md`（含 `docs/specs/01-license-security.md`、`02-ui-data-contracts.md` §A、`05-javacompat.md`、`06-ui-capabilities.md`、`07-rulegen-workbench.md`；所有规格顶部「审核修订（2026-12-21）」优先）。

## Global Constraints

- 只写入 `E:\projects\opti-label-slint` 与 `%TEMP%`；源项目 `E:\projects\opti-label` 只读，禁止写入。
- 提交规范：Conventional Commits；**禁止 `Co-Authored-By` 行**（用户全局规范优先于系统提醒）。
- 依赖版本钉死（workspace.dependencies）：`slint = "1.19.1"`、`slint-build = "1.19.1"`、`rusqlite = "0.43"`（features `["bundled-sqlcipher-vendored-openssl"]`）、`r2d2_sqlite = "0.38"`、`r2d2 = "0.8"`、`pcre2 = "0.2"`、`rsa = "0.10"`、`aes-gcm = "0.11"`、`sha2 = "0.11"`、`base64 = "0.23"`、`bcrypt = "0.19"`、`chrono = "0.4"`、`flate2 = "1.1"`、`serde = "1"`（derive）、`serde_json = "1"`、`serde_yaml = "0.9"`、`tracing = "0.1"`、`tracing-subscriber = "0.3"`、`thiserror = "2"`、`windows = "0.62"`、`fs2 = "0.4"`、`tray-icon = "0.28"`、`muda = "0.22"`、`rfd = "0.18"`、`arboard = "3.7"`、`hex = "0.4"`。若某 crate 与版本存在 API 差异，以 docs.rs 对应版本文档为准调整调用写法，不改变本计划定义的**自有**类型与函数签名。
- 库代码禁止 `unwrap()/expect()`/`panic!`（测试除外）；错误统一 `ol_core::error::AppError`。
- 表时间列 `YYYY-MM-DD HH:MM:SS`；`.dbpass` 与 `system_config` 的 `first_install_date/last_boot_time` 为 Java `LocalDateTime.toString()` ISO 本地时间。
- 用户可见文案必须与规格逐字一致（中文标点全角）。
- 每个任务结束必须：`cargo fmt --all`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace` 通过，再提交。

## Review Focus

1. **旧版 AES-128/ECB `.dbpass` 文件**（无 `v2:` 前缀）——读取必须透明成功并在下次写入升级为 v2，否则老部署无法启动。→ Task 6 测试。
2. **`.dbpass`/`system_config` 中省略秒或带 3/6/9 位小数的 ISO 时间**（如 `2026-12-21T10:15`）——解析失败会被误判为无记录从而绕过试用/回拨判定。→ Task 4 与 Task 8 测试。
3. **旧数据或手改规则里含 Java 专用正则**（命名组前瞻 `(?=(?<name>...))`、`\d` 对全角/阿拉伯数字、`$1x`/`$12` 贪婪组号、不存在组号）——必须与 Java 行为一致或显式报错，不得静默错误匹配。→ Task 5 测试。
4. **`.lic` 文件为明文 JSON 顶层（未 Base64）或无 `=` 填充末段**——`validate` 需接受；旧版顶层 `data` 字段需拒绝。→ Task 7 测试。
5. **数据库文件存在但密码错误/损坏、或库中没有启用的 ADMIN**——启动必须分流到可恢复路径（重置/修复），不能陷入「登录页但无法登录且回不到配置页」。→ Task 9 与 Task 16 测试。

---

### Task 1: 工作区脚手架与 Git 初始化

**Files:**
- Create: `Cargo.toml`、`rustfmt.toml`、`.gitignore`、`crates/ol-core/Cargo.toml`、`crates/ol-core/src/lib.rs`、`crates/ol-license-issuer/Cargo.toml`、`crates/ol-license-issuer/src/main.rs`、`scripts/bootstrap-tools.sh`、`docs/build-notes.md`

**Interfaces:**
- Consumes: 无
- Produces: workspace `ol-core`/`ol-license-issuer`/`ol-app` 成员；`workspace.dependencies` 版本表（后续任务引用 `dep.workspace = true`）。

- [ ] **Step 1: `git init` 并写忽略规则**

`.gitignore`：`/target`、`/data`、`/logs`、`/license-keypair`、`/spikes/*/target`、`*.pdb`、`.idea/`、`/vendor/oneocr-rs/target`。

- [ ] **Step 2: 写 workspace `Cargo.toml`**

`resolver = "2"`；`[workspace] members = ["crates/ol-core", "crates/ol-license-issuer", "crates/ol-app"]`（`ol-app` 在 Task 14 创建前先占位或临时不列成员——Task 14 时加入）；`[workspace.package] edition = "2024" version = "1.0.0"`；`[workspace.dependencies]` 按 Global Constraints 列全；`[workspace.lints.clippy] all = "deny"`、`[workspace.lints.rust] unsafe_code = "deny"`（FFI 处 `#[allow(unsafe_code)]` 单点豁免）。`rustfmt.toml`：`max_width = 100`、`edition = "2024"`。

- [ ] **Step 3: `ol-core` 与 `ol-license-issuer` 骨架**

`ol-core/src/lib.rs` 先含 `pub mod error;` 占位最小模块（随任务扩展）；`ol-license-issuer/src/main.rs` 为空 `fn main() {}`。

- [ ] **Step 4: 工具脚本**

`scripts/bootstrap-tools.sh`：若 `%TEMP%/optilabel-tools/cmake` 或 `nasm` 不存在，从 GitHub Releases 下载便携版并解压到该目录；输出 `export PATH="$TEMP/optilabel-tools/cmake/bin:$TEMP/optilabel-tools/nasm:$PATH"` 用法说明（脚本仅准备目录，不修改系统 PATH）。

- [ ] **Step 5: 验证并提交**

Run: `cargo check -p ol-core && cargo check -p ol-license-issuer && git status --short`
Expected: 编译通过；`data/`、`logs/`、`license-keypair/` 不被跟踪。
提交：`chore: scaffold cargo workspace`

---

### Task 2: 错误模型与 ApiResult

**Files:**
- Create: `crates/ol-core/src/error.rs`
- Modify: `crates/ol-core/src/lib.rs`
- Test: `crates/ol-core/src/error.rs` 内 `#[cfg(test)]`

**Interfaces:**
- Produces:
  - `pub enum BusinessCode`：`Success=0, BadRequest=40000, BusinessError=40001, InvalidBody=40002, NotFound=40400, Unauthorized=40100, Conflict=40900, InternalError=50000, OcrEngineError=50001, OcrFailed=50003`；方法 `code(self) -> i32`、`http_status(self) -> u16`、`default_message(self) -> &'static str`。
  - `pub enum AppError { Business(BusinessCode, String), Internal(String) }`（`Display`/`Error` via thiserror）；构造器 `AppError::business(code, msg)`、`AppError::internal(msg)`。
  - `pub struct ApiResult<T> { pub success: bool, pub code: i32, pub message: String, pub data: Option<T> }`；`ApiResult::ok(data)`、`ApiResult::ok_unit()`、`ApiResult::fail(code: BusinessCode, msg)`；`impl<T: Serialize> Serialize`（含 `data: null`）。

- [ ] **Step 1: 写失败测试**

`mod tests`：
- `should_map_all_response_codes`：逐一断言 `(code, http_status, default_message)` 与 02 规格 C1 完全一致（如 `BadRequest → (40000, 400, "请求参数错误")`、`OcrFailed → (50003, 500, "识别失败")`）。
- `should_serialize_api_result_with_all_keys`：`serde_json::to_value(ApiResult::<()>::fail(BusinessCode::NotFound, "x"))` 等于 `{"success":false,"code":40400,"message":"x","data":null}`。
- `should_serialize_ok_with_data`：`ApiResult::ok(7)` 的 `success=true, code=0, message="成功", data=7`。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-core error::` → FAIL（模块不存在）。

- [ ] **Step 3: 实现**

按 Interfaces 实现；`derive(Debug, Clone, PartialEq)` 便于测试。

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-core error::` → PASS。
提交：`feat(core): add error model and ApiResult`

---

### Task 3: javacompat — 字符串原语与 UTF-16 码元

**Files:**
- Create: `crates/ol-core/src/javacompat/mod.rs`、`crates/ol-core/src/javacompat/str.rs`
- Modify: `crates/ol-core/src/lib.rs`

**Interfaces:**
- Produces（`javacompat::str`）：
  - `pub fn java_trim(s: &str) -> &str`（去首尾 `<= \u{0020}`）
  - `pub fn java_is_whitespace(c: char) -> bool`（Java `Character.isWhitespace` 规则：Unicode Zs/Zl/Zp 排除 U+00A0/U+2007/U+202F；含 `\t \n \x0B \f \r \x1C \x1D \x1E \x1F`）
  - `pub fn java_is_blank(s: &str) -> bool`
  - `pub fn is_pure_digits(s: &str) -> bool`（ASCII 0-9 且非空）
  - `pub fn strip_blank_chars(s: &str) -> &str`（去两端 `" \t\r\n\u{00A0}\u{3000}"`）
  - `pub fn contains_ignore_case(haystack: &str, needle: &str) -> bool`
  - `pub struct Utf16Str`：`from_str(&str)`、`len(&self) -> usize`、`units(&self) -> &[u16]`、`slice(&self, start: usize, end: usize) -> String`、`ngrams(&self, n: usize) -> std::collections::BTreeSet<Vec<u16>>`、`index_of(&self, needle: &str) -> Option<usize>`（按 UTF-16 码元偏移）
  - `pub fn jaccard(a: &BTreeSet<Vec<u16>>, b: &BTreeSet<Vec<u16>>) -> f64`（双空 1.0，一空 0.0）

- [ ] **Step 1: 写失败测试**

- `should_trim_only_ascii_control_and_space`：`java_trim("\u{00A0} a \u{3000}") == "\u{00A0} a \u{3000}"`（NBSP/全角不剥）；`java_trim(" \t a \r\n") == "a"`。
- `should_follow_java_whitespace_rules`：`!java_is_whitespace('\u{00A0}')`、`java_is_whitespace('\u{3000}')`、`java_is_whitespace('\u{001F}')`、`!java_is_whitespace('\u{2007}')`。
- `should_judge_blank_like_java`：`java_is_blank("\u{3000} \t") == true`、`java_is_blank("\u{00A0}") == false`、`java_is_blank("") == true`。
- `should_use_utf16_code_units`：`Utf16Str::from_str("😀a").len() == 3`、`slice(0,2) == "😀"`、`index_of("a") == Some(2)`；`ngrams(2)` 含 `[0xD83D,0xDE00]` 与 `[0xDE00,0x0061]`（与 Java `substring` 行为一致）。
- `should_compute_jaccard_edges`：双空 1.0；一空 0.0；`{a,b}` 与 `{b,c}` → 1/3。
- `should_strip_blank_chars_and_ignore_case`：`strip_blank_chars("\u{3000} abc \u{00A0}") == "abc"`；`contains_ignore_case("AbC", "bc")`。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-core javacompat::str` → FAIL。

- [ ] **Step 3: 实现**（按 Interfaces；`char::is_whitespace` 的 Unicode 表与 Java 的差异用显式匹配修正）。

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-core javacompat::str` → PASS。
提交：`feat(core): add Java string compatibility primitives`

---

### Task 4: javacompat — Java 日期时间

**Files:**
- Create: `crates/ol-core/src/javacompat/datetime.rs`
- Modify: `crates/ol-core/src/javacompat/mod.rs`

**Interfaces:**
- Produces（`javacompat::datetime`，全部使用 `chrono::NaiveDateTime`）：
  - `pub struct JavaTz { pub offset_seconds: i32 }`（生产用 `Local` 偏移；测试用 `+8*3600`）
  - `pub fn parse_and_normalize(pattern: &str, value: &str) -> Option<NaiveDateTime>`（java.time 模式解析 + 04 §6 normalize 规则：有 HOUR_OF_DAY→LocalDateTime；有 DAY_OF_MONTH→起始日；YEAR+MONTH→1 日；WEEK_BASED_YEAR+week→ISO 周一；否则 LocalDate→起始日）
  - `pub fn format_dt(dt: NaiveDateTime, pattern: &str) -> Option<String>`
  - `pub fn auto_detect(value: &str, tz: JavaTz) -> Option<NaiveDateTime>`（位数分流 13/10/14/12/6/8/4；28 条 `AUTO_DETECT_PATTERN_LIST` 顺序；全失败→时间后缀拆分递归）
  - `pub fn parse_explicit(value: &str, source_spec: &str, tz: JavaTz) -> Option<NaiveDateTime>`（`epoch`/`epoch_ms`/模式；模式无时间字母且值含空格→时间后缀拆分）
  - `pub fn parse_time_suffix(value: &str, tz: JavaTz) -> Option<NaiveDateTime>`（`H[:m[:s[(. | :) 1-3 位毫秒]]]`）
  - `pub fn apply_date_directive(value: &str, body: &str, tz: JavaTz) -> Option<String>`（`body` 为 `@date:` 后内容：多个 `source=>target` 按行序先试→首个裸 target 用 `auto_detect` 兜底→全落空返回 None 由调用方保留原值）
- 约束：不支持的字母 → `None`（不 panic）；`'...'` 字面量与 `''`；`yy` 2000–2099；`S` 1–9 位；SMART 日期钳制（2 月 30 日→月末）。

- [ ] **Step 1: 写失败测试**

覆盖（与 04 规格 §6 一致）：
- `should_parse_dash_patterns`：`"2024-1-5 8:3:4"`→`2024-01-05T08:03:04`；`"2024-01-05"`→00:00:00；`"2024-1-5T08:03:04.123"`→毫秒 123。
- `should_parse_compact_digits`：`"20240105123045"`→`2024-01-05T12:30:45`；`"202401051230"`；`"20240105"`；`"240105"`（yyMMdd）；`"202401"`（yyyyMM）；`"2401"`（yyMM）；`"2024-01"`→`2024-01-01T00:00:00`。
- `should_parse_epochs_with_tz`：`auto_detect("1700000000", tz+8)` == `2023-11-15T06:13:20`（按 +8 计算）；13 位毫秒同值。
- `should_parse_iso_week`：`parse_and_normalize("yyyy-w","2024-1")` == `2024-01-01T00:00:00`；周越界（`2024-53`）→ `None`。
- `should_refuse_unsupported_pattern_letters`：`parse_and_normalize("yyyy-MMM","2024-Jan")` → `None`（不 panic）。
- `should_parse_time_suffix`：`parse_explicit("2024-01-05 08:03","yyyy-MM-dd", tz)` == `2024-01-05T08:03:00`；`"2024-01-05 08:03:04.5"` → 500ms。
- `should_apply_date_directive_pairs`：`apply_date_directive("20240105","yyyyMMdd=>yyyy-MM-dd",tz)` == `Some("2024-01-05")`；`"yyyyMMdd=>yyyy-MM-dd\nyyyyMMdd=>MM/dd"` 用第一个成功；裸目标 `"yyyy/MM/dd"` 用自动识别；无效输入返回 `None`。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-core javacompat::datetime` → FAIL。

- [ ] **Step 3: 实现**

手写模式扫描器（宽度/字面量/引号）+ 字段收集器 + normalize；28 条自动模式表采用 04 §6 原文；`[.S]` 扩展为可选 1–3 位小数（分隔符 `.`）；`yyyy`+`w` 走自定义周格式（`yyyy`→周历年的年，`ww/w`→ISO 周）。

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-core javacompat::datetime` → PASS。
提交：`feat(core): add Java datetime pattern compatibility`

---

### Task 5: javacompat — PCRE2 正则与 Java 替换语义

**Files:**
- Create: `crates/ol-core/src/javacompat/regex.rs`
- Modify: `crates/ol-core/src/javacompat/mod.rs`

**Interfaces:**
- Produces：
  - `pub struct JavaRegex`；`JavaRegex::compile(pattern: &str) -> Result<JavaRegex, RegexCompileError>`（pcre2 8-bit UTF，**不启用 UCP**）；`find<'t>(&self, text: &'t str) -> Option<JavaMatch<'t>>`；`is_match(&self, text: &str) -> bool`
  - `pub struct JavaMatch<'t>`；`group_count(&self) -> usize`；`group(&self, idx: usize) -> Option<&'t str>`；`group_named(&self, name: &str) -> Option<&'t str>`；`full(&self) -> &'t str`
  - `pub enum JavaReplaceError { UnknownGroup(String), TrailingEscape, BadDollar }`
  - `pub fn java_replace_all(re: &JavaRegex, text: &str, replacement: &str) -> Result<String, JavaReplaceError>`
  - `pub fn replace_group_refs(expr: &str, m: &JavaMatch<'_>) -> String`（`$$`→`$`；`$n` 越界/解析失败→`""`；`$name` 未知→`""`）
  - `pub fn is_valid_pattern(pattern: &str) -> bool`

- [ ] **Step 1: 写失败测试**

- `should_support_lookahead_named_groups`：`(?=(?<code>\d{4}))` 对 `"AB1234CD"` find 后 `group_named("code") == Some("1234")`、`full() == ""`（零宽）；带后续消费的 `(?=(?<code>\d{4}))\w+` full 为 `"AB1234CD"`。
- `should_keep_ascii_character_classes`：`^\d+$` 不匹配 `"١٢٣"`（阿拉伯-印度数字）与 `"１２３"`（全角）。
- `should_match_dollar_before_trailing_newline`：`JavaRegex::compile("abc$")` 的 `is_match("abc\n") == true`。
- `should_replace_with_java_group_syntax`：`java_replace_all(&compile("(\\d+)-(\\d+)")?, "12-34", "$2/$1") == Ok("34/12")`；`$1x` → 组 1 + `"x"`；groupCount=1 时 `"$12"` → 组 1 + `"2"`；`"\\$1"` → 字面 `"$1"`；`"$$"` → `"$"`。
- `should_error_on_unknown_group_in_replace`：`"$9"`、`"${nope}"` → `Err(UnknownGroup(_))`；末尾 `"\\"` → `Err(TrailingEscape)`。
- `should_replace_group_refs_like_regex_groups`：`"(?<a>X)(Y)"` 对 `"XY"`：`"$a-$2-$$-$9-$zz"` → `"X-Y-$--"`。
- `should_report_invalid_patterns`：`is_valid_pattern("(") == false`；`compile("(")` → `Err`。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-core javacompat::regex` → FAIL。

- [ ] **Step 3: 实现**

用 `pcre2::bytes::Regex`（UTF 模式）封装；`java_replace_all` 自写扫描器解析替换串并按 Java `Matcher.appendReplacement` 规则生成；`replace_group_refs` 一次性 token 扫描（token 正则语义等价手写：`$$` / `$`+数字串 / `$`+`[A-Za-z][A-Za-z0-9]*`），其余原样复制。

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-core javacompat::regex` → PASS。
提交：`feat(core): add pcre2 Java-compatible regex layer`

---

### Task 6: 加密原语与 .dbpass

**Files:**
- Create: `crates/ol-core/src/crypto.rs`、`crates/ol-core/src/dbpass.rs`
- Modify: `crates/ol-core/src/lib.rs`

**Interfaces:**
- Produces（`crypto`）：
  - `pub const KEY_PLAIN: &str = "bR9nL3jZ8cF54k7xQ2mVwT6yH1pA";`
  - `pub fn derive_key_hex() -> String`（SHA-256 小写 hex）
  - `pub fn derive_aes_key(n: usize) -> Vec<u8>`（前 n 字节；`1..=32` 否则 `AppError::internal`）
  - `pub fn aes_gcm_encrypt(key: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, AppError>`（输出 `IV(12)||ct||tag(16)`）
  - `pub fn aes_gcm_decrypt(key: &[u8], payload: &[u8]) -> Result<Vec<u8>, AppError>`
  - `pub fn b64_encode(bytes: &[u8]) -> String`；`pub fn b64_decode_java(s: &str) -> Result<Vec<u8>, AppError>`（接受无 `=` 末段，拒绝内部空白）
  - `pub fn aes_ecb_encrypt_pkcs5(key16: &[u8], plaintext: &[u8]) -> Vec<u8>`（仅测试/兼容用）
- Produces（`dbpass`）：
  - `pub struct DbPassConfig { pub db_name: String, pub db_user: String, pub db_password: String, pub file_password: String, pub first_install_date: Option<String>, pub last_boot_time: Option<String> }`（serde 字段顺序同结构体；`skip_serializing_if = "Option::is_none"`）
  - `pub struct DbPassStore { pub path: PathBuf }`；`DbPassStore::new(path)`；`read(&self) -> Option<DbPassConfig>`（空/缺失/解密失败→None）；`write(&self, cfg: &DbPassConfig) -> Result<(), AppError>`（`v2:` 前缀）；`encode_v2(json: &str) -> Result<String, AppError>`；`decode_stored(stored: &str) -> Option<String>`（`v2:` GCM；否则旧 ECB/AES-128 兼容读取）

- [ ] **Step 1: 写失败测试**

- `should_derive_documented_key`：`derive_key_hex() == "02f248b68e42a9a1f386a386ed66b574e6864b255f3dd3f5640b3de0d4c7c1b7"`；`derive_aes_key(16) == hex::decode("02f248b68e42a9a1f386a386ed66b574")`；`derive_aes_key(0)`/`derive_aes_key(33)` 返回 `Err`。
- `should_roundtrip_gcm_and_detect_tamper`：随机 IV 两次密文不同；解密还原；篡改任一字节→Err。
- `should_decode_unpadded_base64_and_reject_whitespace`：`b64_decode_java("YQ") == Ok(b"a")`；含 `" "`/`"\n"` → Err。
- `should_read_legacy_ecb_dbpass_and_upgrade_on_write`（临时目录）：用 `aes_ecb_encrypt_pkcs5(&derive_aes_key(16), json)` + `b64_encode` 写文件（无 `v2:`）→ `read()` 得到原配置；随后 `write(&cfg)` → 文件以 `v2:` 开头；再次 `read()` 相同（透明升级）。
- `should_roundtrip_v2_dbpass`（临时目录）：`write` → `read` 相等（含 `first_install_date` 省略秒的 ISO 字符串原样保留）。
- `should_return_none_for_garbage_file`：乱码文件 `read() == None`。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-core dbpass:: crypto::` → FAIL。

- [ ] **Step 3: 实现**

`aes-gcm` 用 `Aes256Gcm`（`derive_aes_key(32)`）；旧 ECB 用 `aes` crate 的 `Aes128` 块解密 + PKCS#5 去填充（`aes` 通过 `aes-gcm` 的 `aes` 重导出或单列依赖；若 API 不顺手可在 `[dependencies]` 增加 `aes = "0.9"`——若此版本不存在则用 `aes-gcm` 内部 `aes` 重导出）。
注意：写文件使用原子替换（写临时文件→rename）。

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-core dbpass:: crypto::` → PASS。
提交：`feat(core): add crypto primitives and dbpass store`

---

### Task 7: 许可证格式、硬件指纹与签发 CLI

**Files:**
- Create: `crates/ol-core/src/license.rs`、`crates/ol-core/src/fingerprint.rs`、`crates/ol-core/src/fingerprint_win.rs`、`crates/ol-license-issuer/src/main.rs`
- Modify: `crates/ol-core/src/lib.rs`

**Interfaces:**
- Produces（`license`）：
  - `pub const EMBEDDED_PUBLIC_KEY_B64: &str = "MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEA7WF9...";`（完整 392 字符见 `docs/specs/01-license-security.md` §1.2，逐字复制）
  - `pub struct LicenseData { pub machine_fingerprint: String, pub max_instances: i32, pub expires_at: i64, pub issued_at: i64, pub issuer: Option<String> }`（serde 驼峰：`machineFingerprint/maxInstances/expiresAt/issuedAt/issuer`）
  - `pub struct LicenseCheck { pub valid: bool, pub expiry: Option<chrono::DateTime<chrono::Utc>> }`
  - `pub fn validate_license_content(content: &str, current_fp: &str, now_utc: chrono::DateTime<chrono::Utc>, pubkey_b64: &str) -> LicenseCheck`（顺序：decode→decrypt→verify→parse expiry（含 Jackson `asLong` 强制转换：数字字符串解析、非数字文本→0、缺/null→None）→过期判定（`now > expiry` 为过期）→指纹 `is_match`）
  - `pub fn decode_license_json(content: &str) -> Option<String>`（trim；`{` 开头按明文 JSON；否则 Base64→UTF-8；解码失败返回原 trim 串）
  - `pub fn generate_license(fingerprint: &str, max_instances: i32, expires_at_epoch_secs: i64, issued_at_epoch_secs: i64, issuer: Option<&str>, private_key_der: &[u8]) -> Result<String, AppError>`（data JSON 紧凑、签明文 dataStr 的 UTF-8、AES-256-GCM 加密、顶层 `{"encryptedData","signature"}` 顺序、整体标准 Base64）
- Produces（`fingerprint`）：
  - `pub struct RawHardware { pub cpu: String, pub baseboard: String, pub system: String, pub bios: String, pub mac: String, pub disk: String }`（已归一化原始串）
  - `pub fn canonical_fingerprint(raw: &RawHardware) -> String`（六项按序各 sha256 hex → 紧凑 JSON → 标准 Base64）
  - `pub fn parse_fingerprint(fp: &str) -> std::collections::BTreeMap<String, String>`（Base64→JSON 失败则按 JSON 明文；非法→空 map）
  - `pub fn is_match(fp1: &str, fp2: &str) -> bool`（固定六键顺序计数，`>= 2`）
  - `pub fn normalize_serial(raw: Option<&str>, unknown: &str) -> String`（`isValid` 过滤 `unknown/none/default/n/a/not available/to be filled by o.e.m.`）
  - `pub fn collect_hardware_fingerprint() -> String`（Windows WMI 采集六项，按 01 审核修订管线：system 回退、bios 空→`"unknown"`、disk hexStringToString、mac 顺序与过滤、cpu 全 `0` 视为空；失败回退 `{"cpu": sha256("fallback-"+user)}`）
- Produces（`ol-license-issuer` 可执行）：`ol-license-issuer <fingerprint> <maxInstances> [expiryDays=365]`；读取 `license-keypair/`（PKCS#8 DER 纯 Base64 私钥、X.509 DER 纯 Base64 公钥）；**缺任一文件直接报错退出（不生成新密钥对）**；校验公钥 == 内嵌公钥；生成后自验签；写当前目录 `license.lic` 并打印。

- [ ] **Step 1: 写失败测试**

- `should_parse_embedded_public_key`：Base64 解码 `EMBEDDED_PUBLIC_KEY_B64` 长 392 字符、DER 294 字节，`RsaPublicKey::from_public_key_der` 成功。
- `should_roundtrip_generate_and_validate`：测试内生成 RSA-2048 密钥对（`RsaPrivateKey::new` + `to_pkcs8_der`），`generate_license("FP", 1, 4102444800, 1700000000, Some("图码通"), priv_der)` → `validate_license_content(&lic, "FP", now, test_pub_b64)` 为 `valid`；篡改密文/签名→invalid；更换指纹→invalid；过期（now 晚于 expiry）→invalid。
- `should_accept_plaintext_json_and_reject_legacy_data_field`：把生成的内部 JSON（未整体 Base64）直接传入 → 解析成功路径与 Base64 一致；顶层含旧 `data` 字段的 JSON → invalid。
- `should_parse_expires_as_long_coercion`：`expiresAt` 为 `"4102444800"` 字符串→按数值；`"abc"`→0（视为过期）；缺失→invalid。
- `should_match_fingerprint_threshold`：手工构造两指纹（Base64 JSON）相同 1 项→false、2 项→true（含 `unknown-*` 参与匹配）。
- `should_hash_raw_fields_like_java`：`canonical_fingerprint` 六项全固定输入得到已知 Base64（Golden：`sha256("unknown-cpu") == 15ca803f3706a487d6cdcefb6b8a2dc4f7884c74233e8025759d88b5a9e71262`；`sha256("unknown-bios")` 由实现计算后固化为常量，不用旧的 `sha256("||")`）。
- `should_collect_fingerprint_on_windows`：`#[cfg(windows)] #[ignore]` 集成测试，人工运行；仅断言结果为可解析的 Base64 JSON 且六键齐全。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-core license:: fingerprint::` → FAIL。

- [ ] **Step 3: 实现**

rsa 0.10：`rsa::pkcs1v15::SigningKey::<sha2::Sha256>` + `signature::{Signer, Verifier, SignatureEncoding}`；公钥/私钥 DER 解析用 `rsa::pkcs8::DecodePrivateKey`、`rsa::pkcs8::DecodePublicKey`。指纹采集用 `wmi` crate（如与 windows 0.62 冲突，则用 `windows` COM 直调 WMI；先尝试 `wmi` 最新版，构建冒烟会在 Task 18 复核）。打印 `expiresAt` 生成语义：`LocalDateTime.now()` 墙钟按 UTC 秒（即本地时间当 UTC 用，对齐源 `LicenseGenerator`）——签发 CLI 中 `expires_at = (local_now + expiryDays).and_utc().timestamp()`（即把本地 NaiveDateTime 当 UTC）。

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-core license:: fingerprint::` → PASS；`cargo run -p ol-license-issuer -- --help` 或空参打印用法并退出非 0。
提交：`feat(core): add license format, fingerprint and issuer CLI`

---

### Task 8: LicenseValidator（缓存、试用、回拨、格式化、运行期守卫）

**Files:**
- Create: `crates/ol-core/src/license_service.rs`
- Modify: `crates/ol-core/src/lib.rs`

**Interfaces:**
- Produces：
  - `pub trait Clock: Send + Sync { fn now_local(&self) -> chrono::NaiveDateTime; fn now_utc(&self) -> chrono::DateTime<chrono::Utc>; }`；`pub struct SystemClock;`
  - `pub trait TrialStore: Send + Sync { fn get(&self, key: &str) -> Option<String>; fn set(&self, key: &str, value: &str); }`
  - `pub const TRIAL_DAYS: i64 = 30; pub const EXPIRY_WARNING_DAYS: i64 = 30; pub const EXPIRY_DANGER_DAYS: i64 = 7;`
  - `pub struct LicenseValidator`：`new(license_path: PathBuf, dbpass: DbPassStore, store: Arc<dyn TrialStore>, clock: Arc<dyn Clock>)`；`new_with_pubkey(..., pubkey_b64: String)`（测试）
    方法：`is_valid(&self) -> bool`（false 也缓存；文件缺失不缓存）、`invalidate_cache(&self)`、`get_license_expiry(&self) -> Option<chrono::DateTime<chrono::Utc>>`（只解密不验签）、`get_license_remaining_days(&self) -> i64`、`is_license_expiring_soon(&self) -> bool`、`activate_license(&self, content: &str) -> bool`（校验通过后原样写入文件，建父目录，更新缓存）、`is_trial_active(&self) -> bool`、`get_trial_remaining_days(&self) -> i64`、`get_trial_expiry(&self) -> Option<chrono::NaiveDateTime>`、`is_clock_rollback_detected(&self) -> bool`、`sync_first_install_to_db(&self)`、`record_boot_time(&self)`、`is_runtime_expired(&self) -> bool`（运行期守卫：重验 isValid 或用缓存 expiry 对比 now；到期返回 true）
  - `pub fn format_trial_remaining(now: chrono::NaiveDateTime, expiry: chrono::NaiveDateTime) -> String`
  - `pub fn format_license_remaining(now: chrono::DateTime<chrono::Utc>, expiry: chrono::DateTime<chrono::Utc>) -> String`

- [ ] **Step 1: 写失败测试**（使用内存 `TrialStore`（HashMap）+ 固定 `FakeClock`；`new_with_pubkey` 使用测试密钥对生成许可）

- `should_first_trial_run_record_first_install`：空 store → `is_trial_active() == true`，且 store 中 `first_install_date` 与 `.dbpass.firstInstallDate` 均写入 now 的 ISO（秒省略如 `2026-12-21T10:15:00` 也接受）。
- `should_trial_expire_after_30_days`：firstInstall 30 天前→false；29 天 23 小时→true。
- `should_detect_clock_rollback_and_stick`：`.dbpass.lastBootTime` 设为 now+1 小时→`is_trial_active() == false` 且 `is_clock_rollback_detected()` 粘性为 true（即使后续时钟恢复也保持 true；新实例重新检测）。
- `should_parse_iso_time_without_seconds_and_with_fraction`：`first_install_date = "2026-12-01T10:15"` 与 `"2026-12-01T10:15:00.123"` 均被正确解析（依赖 `.dbpass`/store 中的 ISO 字符串）。
- `should_activate_valid_license_and_cache`：生成有效 .lic → `activate_license` true，文件原样写入；`is_valid()` true；`invalidate_cache` 后仍 true。
- `should_reject_invalid_license_without_writing`：`activate_license("garbage") == false` 且文件不创建；`is_valid()` false。
- `should_get_expiry_without_verify`：篡改签名但密文有效→`is_valid()` false、`get_license_expiry()` Some。
- `should_format_remaining_texts`（Golden）：试用 `30天 5时 4分 3秒` / `5时 4分 3秒` / `4分 3秒` / `试用已过期`；授权 `剩余 30天 5时` / `5时 4分 3秒` / `授权已过期`。
- `should_sync_first_install_and_record_boot`：两边取更早/更晚语义；`record_boot_time` 同时写 store 与 dbpass。
- `should_flag_runtime_expired_after_expiry_point`：时钟推进越过 expiresAt 后 `is_runtime_expired()` true。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-core license_service::` → FAIL。

- [ ] **Step 3: 实现**（时间解析用 `chrono::NaiveDateTime::parse_from_str` 与 `parse_from_str("%Y-%m-%dT%H:%M")`/带小数多格式尝试，或复用 javacompat 的 ISO 解析）。

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-core license_service::` → PASS。
提交：`feat(core): add license validator with trial and rollback guard`

---

### Task 9: SQLCipher 数据层、迁移与打开校验

**Files:**
- Create: `crates/ol-core/src/db/mod.rs`、`crates/ol-core/src/db/migrations.rs`、`crates/ol-core/src/db/schema.rs`（或 migrations 内嵌 SQL 常量）
- Modify: `crates/ol-core/src/lib.rs`

**Interfaces:**
- Produces：
  - `pub struct DbName(String)`：`DbName::parse(s: &str) -> Result<DbName, AppError>`（`1..=64` 长度且仅 `[A-Za-z0-9_-]`）；`db_path(&self, data_dir: &Path) -> PathBuf`（`{data_dir}/{db}.db`）
  - `pub enum DbError { WrongKeyOrCorrupt, Io(String), Sqlite(String), Pool(String) }` + `impl From<DbError> for AppError`
  - `pub struct SqliteCustomizer { pub key: String }` 实现 `r2d2::CustomizeConnection<rusqlite::Connection, r2d2::Error>`（每连接：`PRAGMA key`（SQLCipher 要求字面量，单引号转义）→ `PRAGMA foreign_keys=ON` → `PRAGMA busy_timeout=5000` → `PRAGMA synchronous=NORMAL`；`journal_mode=WAL` 在首次打开时设置）
  - `pub fn open_pool(db_path: &Path, key: &str) -> Result<r2d2::Pool<r2d2_sqlite::SqliteConnectionManager>, DbError>`（先做一次打开校验：临时连接 `PRAGMA key` + `SELECT count(*) FROM sqlite_master`）
  - `pub fn validate_db_open(db_path: &Path, key: &str) -> Result<(), DbError>`
  - `pub fn run_migrations(conn: &mut rusqlite::Connection) -> Result<(), DbError>`（`schema_migrations(version INTEGER PRIMARY KEY, applied_at TEXT)`；版本 1 = 02 规格 §A2 全部 11 张表 + 唯一约束 + 外键级联（`ocr_label_tpl_rule`/`ocr_label_tpl_sup` → `ocr_label_tpl` ON DELETE CASCADE）+ `AUTOINCREMENT` + `ocr_label_field` 六条种子）
  - `pub fn has_enabled_admin(conn: &rusqlite::Connection) -> Result<bool, DbError>`

- [ ] **Step 1: 写失败测试**（临时目录；随机 file key）

- `should_validate_db_name`：`"optilabel"`/`"a-b_1"` Ok；`"../x"`、`""`、65 字符、`"a b"` Err。
- `should_reject_wrong_key_and_corrupt_file`：建库后换 key `validate_db_open` → `Err(WrongKeyOrCorrupt)`；向文件写垃圾字节 → 同错误。
- `should_apply_migrations_idempotently`：内存/临时库 `run_migrations` 两次不报错；`sqlite_master` 含 11 张业务表 + `schema_migrations`；`ocr_label_field` 有 6 行且 `lotno` 名称 `批号`。
- `should_enforce_foreign_keys_and_cascade`：池连接插入模板+规则+关联，删除模板后子表行数为 0；`PRAGMA foreign_keys` 查询为 1。
- `should_autoincrement_ids`：插入规则→删最后一条→再插入，新 id 大于被删 id（不与历史复用）。
- `should_detect_enabled_admin`：空库 false；插入 `enabled=1 role='ADMIN'` 后 true。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-core db::` → FAIL（或先因 OpenSSL 构建失败——按 `scripts/bootstrap-tools.sh` 把便携 nasm/perl 加入 PATH 后重试；失败细节记入 `docs/build-notes.md`）。

- [ ] **Step 3: 实现**

SQLite 迁移 SQL 按 `docs/specs/02-ui-data-contracts.md` §A2 字段清单逐表编写（列名 snake_case；`users.password_hash`、`ocr_label_tpl.qrcode_content_sanitize` 可空布尔用 INTEGER NULL 等）。

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-core db::` → PASS。
提交：`feat(core): add SQLCipher data layer and schema migrations`

---

### Task 10: 模型枚举、仓储与 P0 服务

**Files:**
- Create: `crates/ol-core/src/model.rs`、`crates/ol-core/src/db/repo_users.rs`、`crates/ol-core/src/db/repo_system_config.rs`、`crates/ol-core/src/service/mod.rs`、`crates/ol-core/src/service/auth.rs`、`crates/ol-core/src/service/system_config.rs`
- Modify: `crates/ol-core/src/lib.rs`、`crates/ol-core/src/db/mod.rs`

**Interfaces:**
- Produces（`model`）：`pub enum Role { Admin, Operator }`（`as_str()`/`parse()` 对齐 `ADMIN/OPERATOR`）；`pub enum CloseAction { HideToTray, Exit }`；`pub fn close_action_from_key(s: Option<&str>) -> Option<CloseAction>`（空白/非法→None）；`pub struct User { pub id: i64, pub username: String, pub password_hash: String, pub role: Role, pub enabled: bool, pub login_time: Option<String> }`
- Produces（`db::repo_users`）：`pub struct UserRepo<'a>(&'a rusqlite::Connection)`；`find_by_username`、`find_by_id`、`exists_by_username`、`insert(username, password_hash, role) -> Result<i64>`、`update_login_time(id, now)`、`set_enabled`；`count_enabled_admins() -> Result<i64>`
- Produces（`db::repo_system_config`）：`pub struct SystemConfigRepo<'a>(&'a rusqlite::Connection)`；`get(key) -> Result<Option<String>>`、`set(key, value) -> Result<()>`（upsert）
- Produces（`service::auth`）：`pub struct AuthService`（持 `Pool`）；`authenticate(&self, username: &str, password: &str) -> Result<User, AppError>`（不存在/禁用/密码错 → `AppError::business(BusinessCode::BusinessError, "用户名或密码错误")`；成功写 `login_time`）；`create_user(&self, username: &str, password: &str, role: Role) -> Result<i64, AppError>`（重名 → `AppError::business(BusinessError, "用户名已存在")`；bcrypt 哈希）
- Produces（`service::system_config`）：`pub struct SystemConfigService`（持 `Pool` + 内存缓存；`get(&self, key) -> Option<String>`、`set(&self, key, value) -> Result<(), AppError>`、`get_close_action(&self) -> Option<CloseAction>`、`set_close_action(&self, a: CloseAction) -> Result<(), AppError>`）；并实现 `TrialStore`（`get`/`set` 委托 `get`/`set("first_install_date"|"last_boot_time")`）

- [ ] **Step 1: 写失败测试**（用 Task 9 的临时库 + 迁移）

- `should_authenticate_and_update_login_time`：create_user 后 authenticate 成功、`login_time` 非空；错误密码/不存在/禁用返回 `用户名或密码错误`。
- `should_reject_duplicate_username`：再次 create_user 同名 → Err 消息 `用户名已存在`。
- `should_parse_close_action_tri_state`：`None`/`Some("")`/`Some("BAD")` → None；`Some("HIDE_TO_TRAY")` → HideToTray；`Some("exit")`？源 `fromKey` 仅精确名称（`CloseAction.valueOf` 风格）——对齐 01/02：非法回退 null，合法仅 `HIDE_TO_TRAY`/`EXIT`。
- `should_persist_close_action_and_cache`：`set_close_action(Exit)` 后 `get_close_action() == Some(Exit)`，DB 中 `system_config.config_key == "window.close.action"` 值 `"EXIT"`。
- `should_count_enabled_admins`：insert 两个 admin，禁用其一后 count 仍 1（用 SQL 直接更新模拟）；见 Task 9 `has_enabled_admin` 一致。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-core service::` → FAIL。

- [ ] **Step 3: 实现**（bcrypt cost 沿用默认；`users` 表时间列写 `%Y-%m-%d %H:%M:%S` 本地时间）。

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-core service::` → PASS。
提交：`feat(core): add P0 repositories and services`

---

### Task 11: 单实例守卫与端口解析

**Files:**
- Create: `crates/ol-core/src/single_instance.rs`
- Modify: `crates/ol-core/src/lib.rs`

**Interfaces:**
- Produces：
  - `pub enum InstanceError { AlreadyRunning }`
  - `pub struct InstanceGuard`（Drop 时释放文件锁；端口探测 socket 立即关闭）
  - `pub fn try_acquire(lock_file: &Path, probe_port: u16) -> Result<InstanceGuard, InstanceError>`（文件锁：`fs2::FileExt::try_lock_exclusive`；`WouldBlock`→false；其他 IO 错误→**降级放行**；端口探测：`TcpListener::bind(("0.0.0.0", port))` 成功→ok 并立即 drop；任一失败→释放并返回 `AlreadyRunning`）
  - `pub fn resolve_server_port(cli: Option<u16>, env_value: Option<&str>, yml_port: Option<i64>, default: u16) -> u16`（优先级 cli > env > yml（1..=65535 才采用）> default；非法忽略）

- [ ] **Step 1: 写失败测试**

- `should_acquire_and_release_file_lock`：临时锁文件 `try_acquire` 成功；同一路径第二次 `try_acquire`（用另一个进程不好造——改为先手工 `OpenOptions` 打开同文件并 `try_lock_exclusive`，再调用 `try_acquire` → `AlreadyRunning`；Drop 第一个 guard 后可再次获取）。端口用 `0` 之外的随机空闲端口（先 `TcpListener::bind("0.0.0.0:0")` 取端口再释放）。
- `should_fail_when_port_busy`：持有监听 socket 时 `try_acquire(lock, port)` → `AlreadyRunning`（并确认文件锁已释放：释放 socket 后可获取）。
- `should_resolve_port_precedence`：`(Some(9001), Some("9002"), Some(9003), 8080)`→9001；env 空白/非法→用 yml；yml 0/70000/负数→default；全空→8080。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-core single_instance::` → FAIL。

- [ ] **Step 3: 实现**

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-core single_instance::` → PASS。
提交：`feat(core): add single instance guard and port resolution`

---

### Task 12: 配置加载与外部 yml 模板

**Files:**
- Create: `crates/ol-core/src/config.rs`
- Modify: `crates/ol-core/src/lib.rs`

**Interfaces:**
- Produces：
  - `pub struct Config { pub server: ServerConfig, pub print: PrintConfig, pub discovery: DiscoveryConfig, pub app: AppConfig }`，嵌套结构字段名与默认值严格对齐 02 规格 C5（`print.fonts_dir_path` 默认 `"data/fonts"`；`app.name = "图码通"`、`version = "1.0.0"`；`discovery.*` 全默认值；`print.*` 全默认值）。
  - `pub fn defaults() -> Config`
  - `pub fn load_config(data_dir: &Path, cli_port: Option<u16>, env_port: Option<&str>) -> Config`（若 `{data_dir}/optilabel.yml` 不存在则生成模板文件；存在则解析并覆盖默认值（缺失键保留默认）；最后按 `resolve_server_port` 应用端口）
  - `pub const EXTERNAL_YML_TEMPLATE: &str`（含中文注释 + `server.port`/`print.*`/`discovery.*` 全量键，值与默认一致；`print.fonts-dir-path` 写 `data/fonts`）

- [ ] **Step 1: 写失败测试**

- `should_have_spec_defaults`：逐项断言默认值（`print.print_dpi == 300`、`print.default_render_mode == "vector"`、`print.default_content_to_pdf == true`、`print.default_template_format == "json"`、`print.fonts_dir_path == "data/fonts"`、`print.fonts_default == "SimSun"`、`discovery.peer_timeout == 15000`、`discovery.udp.multicast_group == "239.255.255.250"`、`discovery.udp.multicast_port == 54321`、`discovery.mdns.service_type == "_print-discovery._tcp.local."`、`discovery.gossip.tcp_port == 54322`、`discovery.gossip.udp_port == 54323` 等）。
- `should_generate_template_once_and_not_overwrite`：空目录 `load_config` 后文件存在；改写文件内容为自定义 `server.port: 9999` 后再 `load_config` → 端口 9999 且内容未被覆盖。
- `should_apply_port_precedence`：cli/env/yml 优先级。
- `should_ignore_unknown_keys_in_yml`：yml 含未知键不报错。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-core config::` → FAIL。

- [ ] **Step 3: 实现**

YAML 解析用 `serde_yaml::Value` 手动合并到默认结构（避免改动一个键就要求整棵结构完整；或 `#[serde(default)]` + `serde_yaml::from_str::<PartialConfig>` 后合并——二选一，实现者按简洁度决定，但测试必须通过）。

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-core config::` → PASS。
提交：`feat(core): add config loader and external yml template`

---

### Task 13: 滚动日志写入器

**Files:**
- Create: `crates/ol-core/src/logging.rs`
- Modify: `crates/ol-core/src/lib.rs`

**Interfaces:**
- Produces：
  - `pub struct RollingFileWriter`：`new(dir: PathBuf) -> std::io::Result<RollingFileWriter>`（打开/创建 `optilabel.log`，追加；跨天首次写入切换文件名）；实现 `std::io::Write`；写后检查：当前文件大小 ≥ 10MB 或日期变化 → 滚动为 `optilabel.{yyyy-MM-dd}.{i}.log.gz`（gzip 压缩原文件）并新建；清理：删除超过 30 天的滚动文件；滚动文件总量 > 500MB 时从最旧删除。
  - `pub fn init_logging(log_dir: &Path, console: bool) -> Result<(), AppError>`（`tracing_subscriber::fmt` 使用 `RollingFileWriter`；格式 `%Y-%m-%d %H:%M:%S%.3f [thread] LEVEL target:line - msg`；env 过滤 `RUST_LOG` 缺省 INFO）。
- 测试常量可配置化：`RollingPolicy { max_bytes: u64 (默认 10*1024*1024), keep_days: i64 (30), max_total_bytes: u64 (500*1024*1024) }`，`new_with_policy` 供测试用小阈值。

- [ ] **Step 1: 写失败测试**（临时目录）

- `should_roll_on_size_and_gzip`：policy max_bytes=64 → 写 200 字节 → 目录出现 `optilabel.YYYY-MM-DD.0.log.gz`（可用 flate2 解压校验内容）且 `optilabel.log` 存在且长度 < 64+一行。
- `should_clean_old_files_by_age_and_total_size`：手工放置 `optilabel.2000-01-01.0.log.gz`（旧）与若干假滚动文件；触发一次写入后旧文件被删；总量超阈值时最旧被删。
- `should_keep_append_across_instances`：同一目录新建 writer 追加到原文件。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-core logging::` → FAIL。

- [ ] **Step 3: 实现**（`flate2::write::GzEncoder` 压缩；线程安全：writer 由 fmt subscriber 持锁）。

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-core logging::` → PASS。
提交：`feat(core): add rolling gzip log writer`

---

### Task 14: ol-app 骨架、Slint 主题与基础控件

**Files:**
- Create: `crates/ol-app/Cargo.toml`、`crates/ol-app/build.rs`、`crates/ol-app/ui/theme.slint`、`crates/ol-app/ui/app.slint`、`crates/ol-app/ui/widgets/{button.slint,input.slint,card.slint,spinner.slint}`、`crates/ol-app/ui/pages/loading.slint`、`crates/ol-app/src/main.rs`、`crates/ol-app/src/app.rs`、`crates/ol-app/src/theme.rs`
- Modify: 根 `Cargo.toml`（加入 `crates/ol-app` 成员）

**Interfaces:**
- Produces:
  - `theme.rs`：`pub struct ThemeTokens { pub bg: Rgba, pub surface: Rgba, pub border: Rgba, pub text: Rgba, pub muted: Rgba, pub primary: Rgba, pub primary_hover: Rgba, pub danger: Rgba, pub success: Rgba, pub warning: Rgba, pub radius_md: f32, pub font_size_md: f32 }`；`pub fn compute_theme(dark: bool, accent: AccentColor, scale_percent: u32) -> ThemeTokens`（scale 仅作用于字号/间距；档位 50/75/80/90/100/110/125/150/175/200，非档位钳制到最近）；`pub fn scale_metric(base: f32, percent: u32) -> f32`
  - `app.slint`：`export component AppWindow inherits Window { in-out property <int> page; ... }`，含 Loading 页；Rust 绑定结构体 `pub struct AppWindowUi { window: AppWindow }`（`show()`）。
  - 基础控件：`Button`（`variant: 0 primary / 1 secondary / 2 outline / 3 danger / 4 ghost`，`small: bool`）、`Input`（`text`、`placeholder`、`error`）、`Card`、`Spinner`。

- [ ] **Step 1: 写失败测试（纯逻辑）**

`crates/ol-app/src/theme.rs` `#[cfg(test)]`：
- `should_clamp_scale_to_supported_steps`：`compute_theme(false, Accent::Blue, 60).font_size_md` 等于 50 档结果（钳到最近档或向下取档——实现固定为「取不高于请求的最近档，低于最小值取 50」并测：60→50、99→90、300→200）。
- `should_scale_metrics`：`scale_metric(14.0, 100) == 14.0`、`scale_metric(14.0, 150) == 21.0`。
- `should_produce_distinct_light_and_dark`：`compute_theme(true,..).bg != compute_theme(false,..).bg`。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-app theme::` → FAIL（crate 不存在）。

- [ ] **Step 3: 实现**

`build.rs` 调 `slint_build::compile("ui/app.slint")`；`main.rs` 初始化 slint 后端、创建 `AppWindow`、设置 `page=0`（Loading）并 `run()`。Slint 全局 `global Theme` 的值为初始浅色（后续任务由 Rust 注入 `theme.rs` 结果——先用静态默认令牌，保证编译）。控件样式：Button 各 variant 的圆角/颜色/悬停（使用 `TouchArea.has-hover`）、禁用态、small 高度 26px、常规 32px；Input 高 32、错误红框；Spinner 用 `Timer` 旋转弧线或简单文本占位（可后补动画）。

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-app theme::` → PASS；`cargo build -p ol-app` → 成功；`cargo run -p ol-app` 人工确认出现 Loading 窗口（记录到提交说明）。
提交：`feat(app): scaffold Slint app with theme tokens and base widgets`

---

### Task 15: 无边框窗口、托盘与关闭行为

**Files:**
- Create: `crates/ol-app/src/native_window.rs`、`crates/ol-app/src/tray.rs`、`crates/ol-app/src/close_handler.rs`、`crates/ol-app/ui/widgets/title_bar.slint`
- Modify: `crates/ol-app/ui/app.slint`、`crates/ol-app/src/main.rs`、`crates/ol-app/src/app.rs`

**Interfaces:**
- Produces：
  - `native_window.rs`：`pub fn install_window_behaviors(window: &slint::Window, min_width: u32, min_height: u32) -> Result<(), AppError>`（取 HWND：`slint::Window::window_handle()` 的 `raw_handle()`；`SetWindowSubclass` 处理 `WM_NCHITTEST`（非最大化时 8px 边缘返回 HT*，否则 DefSubclassProc）与 `WM_GETMINMAXINFO`（最小 1024×680））；`pub fn start_drag(hwnd: isize)`（`ReleaseCapture` + `SendMessageW(WM_NCLBUTTONDOWN, HTCAPTION)`）。
  - `close_handler.rs`：纯逻辑 `pub enum CloseInput { StartupPage, MainWindow, HideFailed }`、`pub enum CloseDecision { ExitDirect, AskOnce, HideToTray, ConfirmExit, Cancel }`；`pub fn decide_close(input: CloseInput, action: Option<CloseAction>) -> CloseDecision`（StartupPage→ExitDirect；MainWindow+None→AskOnce；Some(HideToTray)→HideToTray；Some(Exit)→ConfirmExit；HideFailed→ConfirmExit）。
  - `tray.rs`：`pub struct Tray { .. }`；`Tray::install(show_cb: impl Fn() + Send + 'static, exit_cb: impl Fn() + Send + 'static) -> Option<Tray>`（tray-icon + muda 菜单「显示主界面」「退出」；左键单击→show_cb；失败返回 None 静默跳过）。
  - Slint `TitleBar` 组件：左插槽、标题、右侧 4 按钮（置顶/最小化/最大化/关闭，46×38），回调 `on-toggled-pin/on-minimize/on-maximize/on-close/on-drag`。
- Window flags：`no-frame: true`；`max-width`/`max-height` 不设；`min-width: 1024px; min-height: 680px`。

- [ ] **Step 1: 写失败测试**（纯逻辑）

`close_handler` 测试：
- `should_exit_directly_on_startup_pages`：StartupPage + 任意 action → ExitDirect。
- `should_ask_once_when_action_unset`：MainWindow + None → AskOnce。
- `should_follow_configured_action`：MainWindow + Some(HideToTray) → HideToTray；Some(Exit) → ConfirmExit。
- `should_confirm_exit_when_hide_failed`：HideFailed → ConfirmExit。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-app close_handler::` → FAIL。

- [ ] **Step 3: 实现**

`main.rs`：安装原生行为 → 安装托盘（显示回调 `invoke_from_event_loop` 显示/聚焦窗口；退出回调先触发关闭确认逻辑）→ Slint 回调接线（Slint 侧 `window-controls` 回调用 `slint::Window` 的 `set_minimized/set_maximized/set_always_on_top`；拖拽回调调用 `start_drag`）。关闭拦截：`AppWindow` 的 `close_requested`（Slint `export component AppWindow` 的 `close-requested` 回调，或全局 `Window` 的 `on_close_requested`）按 `decide_close` 处理：ExitDirect→`std::process::exit(0)` 前执行清理；AskOnce→显示 CloseActionDialog（简单态，按钮「最小化到托盘」「退出程序」「取消」）；HideToTray→`window.hide()`；ConfirmExit→显示危险确认；取消默认焦点。

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-app close_handler::` → PASS；`cargo run -p ol-app` 人工验证：标题栏拖动、边缘缩放、双击最大化、置顶、托盘图标左键恢复/右键菜单、关闭弹窗三按钮。
提交：`feat(app): add frameless window, tray and close behavior`

---

### Task 16: 启动流与 4 个启动页面（含原子数据库初始化）

**Files:**
- Create: `crates/ol-app/src/startup.rs`、`crates/ol-app/src/session.rs`、`crates/ol-app/src/pages/mod.rs`、`crates/ol-app/src/pages/license.rs`、`crates/ol-app/src/pages/db_setup.rs`、`crates/ol-app/src/pages/login.rs`、`crates/ol-app/src/pages/developer.rs`、`crates/ol-app/ui/pages/{license.slint,db_setup.slint,login.slint,developer.slint}`、`crates/ol-app/src/context.rs`
- Modify: `crates/ol-app/ui/app.slint`、`crates/ol-app/src/main.rs`

**Interfaces:**
- Produces:
  - `startup.rs`：`pub enum StartupDestination { LicenseActivation, DatabaseSetup, Login }`；`pub fn resolve_startup_destination(license_valid: bool, db_ready: bool) -> StartupDestination`（!valid→LicenseActivation；valid && db_ready→Login；否则 DatabaseSetup）
  - `db_setup.rs`：`pub struct DbSetupForm { pub db_name: String, pub db_user: String, pub db_password: String, pub confirm_db_password: String, pub file_password: String, pub confirm_file_password: String, pub admin_username: String, pub admin_password: String, pub confirm_admin_password: String }`；`pub fn validate(form: &DbSetupForm) -> Result<(), Vec<String>>`（必填、三对一致、dbName 白名单）；`pub fn initialize_database(data_dir: &Path, form: &DbSetupForm) -> Result<(), AppError>`（顺序：校验表单→创建 `{data_dir}/{db}.db`→`open_pool`→`run_migrations`→创建管理员（`role=ADMIN`）→`has_enabled_admin` 校验→**最后**写 `.dbpass`（`dbName/dbUser/dbPassword/filePassword/firstInstallDate/lastBootTime=now`）→失败时删除半成品 DB 文件且不写 `.dbpass`）
  - `developer.rs`：`pub fn developer_password() -> String`（`derive_key_hex()[..8]`）；`pub fn verify_developer_password(input: &str) -> bool`
  - `login.rs` 逻辑：`pub struct LoginForm { username, password }`；`pub fn validate_login_form(...)`；鼠标序列检测 `pub fn is_dev_gesture(events: &[(MouseButton, Instant)]) -> bool`（3 秒内 右右左右；单测可注入时间）。
  - `context.rs`：`pub struct AppContext { pub config: Config, pub db_pool: OnceLock<Pool<SqliteConnectionManager>>, pub license: Arc<LicenseValidator>, pub system_config: OnceLock<Arc<SystemConfigService>>, pub auth: OnceLock<Arc<AuthService>> }` 等（按启动进度填充）。
  - Slint 页面组件：License（指纹只读多行 + 复制按钮（arboard，1.5s 变「已复制」）+ 状态文案三分支 + 「导入授权文件」→rfd 过滤 `*.lic`→`activate_license`；「进入试用」禁用条件）+ DB 配置（9 个输入，密码带眼睛切换，必填/一致性校验）+ 登录（应用名、副标题「产品标签OCR识别与打印系统」、用户名、密码、错误「用户名或密码错误」、Enter 提交、右上返回箭头仅在试用模式）+ 开发者页（「开发人员验证」/「请输入开发人员密码」/「验证」/错误「密码错误」→ 成功后显示 数据库名称/账户/密码/文件密码/SQLite 路径）。

- [ ] **Step 1: 写失败测试**

- `startup.rs`：三分支 + `db_ready=false` 且 valid → DatabaseSetup。
- `db_setup`：`should_validate_form`（缺项、密码不一致、非法 dbName 返回对应错误）；`should_initialize_atomically`（临时目录：成功路径生成 `.dbpass`、DB 可打开、存在启用 ADMIN；**故障注入**：模拟「创建管理员失败」——例如传入非法 admin_username 让 DB 层失败或提供可注入的 hook——断言 DB 文件被删除且 `.dbpass` 不存在）。
- `db_setup`：`should_preserve_earlier_first_install_when_reconfiguring`？——按用户决策保持原版行为：重配写 now（测试断言 `.dbpass.firstInstallDate` 被重写为当前）。
- `developer.rs`：`developer_password().len() == 8`；`verify_developer_password(&developer_password()) == true`；错误密码 false。
- `login.rs`：`is_dev_gesture`：3 秒内 `[Right, Right, Left, Right]` → true；超 3 秒 → false；`[Right, Right, Left]` → false；插入左键 → false。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-app startup:: db_setup:: developer:: login::` → FAIL。

- [ ] **Step 3: 实现**

`main.rs` 启动序列：日志 → 单实例（失败显示 Slint 信息窗「应用已在运行」/「Opti-Label 已在运行，请从系统托盘打开或关闭后重试。」后退出）→ 构建配置与 `LicenseValidator`（TrialStore 用轻量 .dbpass 实现或内存+DB 写入器）→ 后台判定（`resolve_startup_destination`）→ 切页。登录成功 → 进入 Task 17 主壳。首次启动窗口 75%×80% 屏幕居中、最小 1024×680。

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-app startup:: db_setup:: developer:: login::` → PASS；`cargo run -p ol-app` 人工走通：空 data 目录 → 许可激活（试用）→ 数据库配置 → 登录 → 占位。
提交：`feat(app): add startup flow and license/db/login pages`

---

### Task 17: 主界面壳、导航权限、倒计时与会话域

**Files:**
- Create: `crates/ol-app/src/shell.rs`、`crates/ol-app/src/nav.rs`、`crates/ol-app/src/countdown.rs`、`crates/ol-app/ui/pages/shell.slint`、`crates/ol-app/ui/layout/{sidebar.slint,header_bar.slint}`
- Modify: `crates/ol-app/ui/app.slint`、`crates/ol-app/src/app.rs`

**Interfaces:**
- Produces：
  - `nav.rs`：`pub enum PageId { OcrMatch, OcrLabelTpl, OcrLabelSup, OcrLabelSupMtrl, OcrLabelField, OcrLog, PrinterTpl, PrinterQuery, UserManage, DatabaseQuery, SystemConfig }`；`pub struct NavItem { pub page: PageId, pub title: &'static str, pub admin_only: bool }`；`pub fn nav_tree(role: Role) -> Vec<(&'static str, Vec<NavItem>)>`：分组 `智标OCR`（识别中心、标签模板、供应商管理、供应商物料、目标字段、识别日志）、`打印管理`（打印模板、打印机查询）、`系统管理`（用户管理 admin_only、数据库查询 admin_only、系统配置）。
  - `countdown.rs`：`pub fn header_countdown(now_local, now_utc, license: &LicenseValidator) -> Option<CountdownText>`（试用有效时 `试用剩余 ...`（黄色）；授权临近到期/危险色规则；过期文案；每秒刷新由 Slint Timer 驱动）。
  - `shell.rs`：`pub struct Session { pub user: User }`；`pub struct ShellState { pub role: Role, ... }`；`pub fn logout(ctx: &AppContext)`（清会话、停后台任务、隐藏主窗、回登录页；页面缓存与编辑态丢弃）。占位页渲染「页面施工中」。
  - Slint `Sidebar`（270px：Logo+应用名、主题按钮、诊断入口、搜索按钮（提示「按 / 进入弹窗」）、导航树、底部 `v1.0.0`）与 `HeaderBar`（左：用户名 `[ADMIN]` + Popover（用户名/创建时间/修改时间/登录时间/红色「退出登录」）；中：应用名；右 4 窗口按钮与倒计时标签）。

- [ ] **Step 1: 写失败测试**

- `nav.rs`：`should_hide_admin_pages_for_operator`：OPERATOR 的「系统管理」只含系统配置；ADMIN 含三项且顺序为 用户管理→数据库查询→系统配置；分组标题与项标题逐字匹配。
- `countdown.rs`：试用第 1 天文本以 `试用剩余 ` 开头；过期后为 `试用已过期`；授权剩余 5 天颜色为危险（`CountdownText { text, level: Danger }`）、剩余 20 天 Warning、剩余 40 天 None（不显示）。
- `shell.rs`：`should_reset_session_on_logout`：登出后当前用户为 None、当前页缓存清空、导航树按新登录角色重建（用纯状态结构测试）。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-app nav:: countdown:: shell::` → FAIL。

- [ ] **Step 3: 实现**

主窗口改为 `Shell` 布局：顶栏 40px + 侧栏 + 内容占位区；`/` 打开 SearchDialog（P0 可为简单弹窗列出页面并跳转；完整 600×600 可延后 P1）；Ctrl+T 主题弹窗（浅/深 + 强调色切换，写入 `data/preferences.json`）；Ctrl+W 截图另存（`Window::take_snapshot` + image 保存 PNG + rfd 另存，初始目录 user_home，默认名 `snapshot.png`）；F11 全屏/Esc 退出。登录成功后若 `watch.enabled` 与关闭行为等后续阶段接入（P0 仅恢复主界面）。

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-app nav:: countdown:: shell::` → PASS；`cargo run -p ol-app` 人工验证：ADMIN/OPERATOR 登录后导航差异、退出登录回登录页、倒计时每秒跳动。
提交：`feat(app): add main shell, navigation permissions and session reset`

---

### Task 18: 重依赖构建冒烟（spikes）与记录

**Files:**
- Create: `spikes/README.md`、`spikes/ocr-rs-smoke/Cargo.toml`、`spikes/ocr-rs-smoke/src/main.rs`、`spikes/office-smoke/Cargo.toml`（pdfium-render、resvg）、`spikes/win-smoke/Cargo.toml`（windows 0.62 + webview2-com 0.39）、`spikes/oneocr/README.md`（vendor 说明与补丁点）
- Modify: `docs/build-notes.md`、`scripts/bootstrap-tools.sh`

**Interfaces:**
- Consumes: 无需前置任务，可并行。
- Produces: 每个 spike 的 `cargo check`/`cargo build` 结果与解决步骤写入 `docs/build-notes.md`（PASS/FAIL + 环境要求 + 备选方案）。

- [ ] **Step 1: 准备工具**

Run: `bash scripts/bootstrap-tools.sh` → `%TEMP%/optilabel-tools/{cmake,nasm}` 就绪；在命令前 `export PATH="$TEMP/optilabel-tools/cmake/bin:$TEMP/optilabel-tools/nasm:$PATH"`。

- [ ] **Step 2: ocr-rs spike**

`spikes/ocr-rs-smoke`：依赖 `ocr-rs = "2.4.1"`（独立 `[workspace]` 空表以脱离主 workspace）；`cargo check`。记录：是否需要 cmake、bindgen/libclang（若缺，记录安装/环境变量方案）、是否下载 MNN prebuilt（记录离线缓存位置）。若失败：记录错误与备选（`mnn-dynamic` / 预编译）。

- [ ] **Step 3: 办公渲染 spike**

`spikes/office-smoke`：依赖 `pdfium-render`（特性按 docs.rs 选择动态加载）、`resvg`；`cargo check`。记录 pdfium 动态库获取方式（下载到 `data/pdfium/` 或程序目录）与体积。

- [ ] **Step 4: Windows/WebView2 spike**

`spikes/win-smoke`：`windows = "0.62"`、`webview2-com = "0.39"`、`tray-icon = "0.28"`、`muda = "0.22"`、`rfd = "0.18"`；`cargo check` 确认依赖树兼容（`cargo tree -d` 检查无 windows 多版本冲突）。

- [ ] **Step 5: OneOCR vendor 准备**

`git clone --depth 1 https://github.com/wangfu91/oneocr-rs vendor/oneocr-rs` 到 `vendor/`（仅源码，删除其中 target/）；记录需补丁点：`OcrEngine::new` 接受 dll/onemodel 绝对路径（或按变体目录）、`ImageInput` RGBA 输入、`max_recognition_line_count = 1000` 配置、双变体可共存。实际补丁与集成在 P2 执行。

- [ ] **Step 6: 记录并提交**

`docs/build-notes.md` 汇总四项 spike 结果 + 需要的 PATH/环境变量 + 发现的替代方案；提交 `chore(build): add dependency spikes and build notes`。

---

## Self-Review（已执行）

- **Spec 覆盖**：P0 覆盖设计 §6.1/§6.2/§6.8/§7.1 与 05 规格全部 + 06 规格的窗口/托盘/关闭/弹窗基础；P1–P6 内容由路线图与后续阶段计划承接。
- **类型一致性**：`AppError/BusinessCode`（T2）、`JavaTz/NaiveDateTime`（T4）、`DbPassConfig/DbPassStore`（T6）、`LicenseValidator`（T8）、`open_pool/run_migrations`（T9）、`Role/CloseAction`（T10）、`decide_close`（T15）、`AppContext`（T16）在各任务 Interfaces 中一致引用。
- **Review Focus 映射**：旧 ECB（T6）、省略秒 ISO（T4/T8）、Java 正则方言（T5）、.lic 明文/无填充（T7）、坏 DB/无管理员（T9/T16）均已有对应测试步骤。
- **未决项**：`wmi` crate 与 windows 0.62 的兼容由 T18 spike/T8 实现时确认（备选 windows COM 直调）；若 OpenSSL 构建失败按设计备选方案处理并在 build-notes 记录。
