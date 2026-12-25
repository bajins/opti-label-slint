# 功能对齐修复 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development（推荐）或 superpowers:executing-plans 逐任务执行。步骤使用 checkbox（`- [ ]`）跟踪：每任务 = 失败测试 → 实现 → 通过 → 独立审查 → 提交；任务之间没有共享可变状态。

**Goal:** 按 `docs/reviews/2026-12-25-parity-audit.md` 的优先级修复已实现 P0–P3a 范围内的对齐缺口，先清掉 P3b 开工前置，再收敛启动/退出、数据层与 OCR 契约，最后完成依赖收敛和 parity 台账治理。

**Architecture:** 分四批交付：A. 打印前置（`PrintAttributeDefaults`、P3a Golden 夹具修正、Java 正则行终止符）；B. 启动与数据层（异步启动、统一停机、字段重播种、审计人、长度约束、启动 UI）；C. OCR 契约与 OneOCR 探测缓存；D. 依赖收敛与 parity/docs。每批任务独立可测；P3b 渲染本身、P3c 打印队列/GDI、P4 设计器、P5 COM/设备发现不在本计划内。

**Tech Stack:** Rust 2024（`rustc 1.101`）、Slint 1.19.1、SQLCipher（`rusqlite 0.43` + `r2d2_sqlite 0.38`）、`pcre2 0.2`、`ocr-rs`/vendor `oneocr-rs`、`tracing`、`tokio`；Java 源项目（JDK 25）只读，仅用于 Golden 与行为核对。

**Spec:** `docs/reviews/2026-12-25-parity-audit.md`（修复依据）；`docs/specs/01-license-security.md`、`02-ui-data-contracts.md`、`03-print-domain.md`、`04-ocr-pipeline.md`、`05-javacompat.md`、`06-ui-capabilities.md`；`docs/parity/README.md`。Java 源 `E:\projects\opti-label` 是行为事实来源，规格与 Java 冲突时按 Java 实测并同步修订规格/parity。

## Global Constraints

- 只写入 `E:\projects\opti-label-slint` 与 `%TEMP%`；源项目 `E:\projects\opti-label` 只读，禁止编译、禁止写入。
- 每个任务结束必须通过：`cargo fmt --all`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`；再提交。
- 构建环境（Git Bash）：
  ```bash
  export PATH="$TEMP/optilabel-tools/cmake/bin:$TEMP/optilabel-tools/nasm:$PATH"
  export PERL="$TEMP/optilabel-tools/strawberry/perl/bin/perl.exe"
  export LIBCLANG_PATH="$TEMP/optilabel-tools/libclang/clang/native"
  ```
- 库代码禁止 `unwrap()/expect()/panic!`（测试除外）；错误统一 `AppError`；测试使用 `%TEMP%/ol-*-<pid>-<seq>` 独占目录并清理。
- `unsafe` 只允许 `crates/ol-app/src/native_window.rs` 与 `winspool.rs` 模块级白名单；本计划不新增 FFI。
- 全部中文文案使用全角标点并逐字对齐规格/源；不得自行改写。
- 提交遵循 Conventional Commits；**禁止 `Co-Authored-By`**。
- 任何新的行为差异必须登记 `docs/parity/README.md`；不可消除项由用户签收。
- 依赖原则：仅用少量功能的依赖优先自研；SQLCipher、加密原语、OCR 模型运行时、Excel/PDF 等高风险基础设施保留第三方。
- **非目标**：P3b 布局/PDF/预览、P3c PrintDispatcher/队列/GDI、P4 设计器、P5 COM/HTML→PDF/设备发现/规则工作台。它们需要独立计划。

## Review Focus

1. **慢数据库/锁库启动**：启动判定、SQLCipher 打开、迁移与 HTTP 启动必须离开 UI 线程；加载页先绘制，失败回许可证激活并弹错误，而不是停在错误页（Task 4）。
2. **退出时仍在识别/监控**：退出必须先停目录监控与 OCR HTTP，尽量 checkpoint WAL，再结束进程；在途 Tokio 任务由进程退出终止（P3c 队列接入时再补 Runtime 关闭），不能只 `process::exit`（Task 5/16）。
3. **内置字段被删除**：用户删除无规则引用的内置字段后，下次启动必须补齐；用户改过的名称/启用状态不得被覆盖（Task 6）。
4. **超长文本与审计人**：username/code/name/remark 等必须按源 `VARCHAR(n)` 拒绝超长写入；`system_config` 的创建/更新人必须是当前登录用户，后台保存也不得退化为 `system`（Task 7/8）。
5. **旧模板与 Java 正则**：旧模板缺 `printAttribute` 时必须按「画布 → 面板 → 60×50」回退；OCR/规则正则对 CR/CRLF/NEL/U+2028/U+2029 的 `.`/`$` 语义必须接近 Java；VT/FF 的 PCRE2 残差必须登记（Task 1/3）。

---

## File Structure

**新增**
- `crates/ol-core/src/print/defaults.rs`：`PrintAttribute` 默认值归一化（Task 1）。
- `crates/ol-core/src/audit.rs`：线程局部审计人（Task 7）。
- `crates/ol-app/src/shutdown.rs`：统一停机与进程退出（Task 5）。

**修改（按职责）**
- 打印：`crates/ol-core/src/print/mod.rs`、`model.rs`（如需暴露 defaults）、`docs/superpowers/plans/2026-12-25-p3b-render-pdf-plan.md`。
- P3a 夹具：`crates/ol-core/tests/fixtures/print/cases/instruction/{zpl,tspl,epl,escpos}/{table_head_fix_hidden,table_paging}.json` 及生成的 `golden/**`、`MANIFEST.sha256`、`crates/ol-core/tests/print_decode_golden.rs`。
- 正则：`crates/ol-core/src/javacompat/regex.rs`。
- 启动：`crates/ol-app/src/startup.rs`、`pages/mod.rs`、`main.rs`、`app.rs`、`ocr_services.rs`。
- 数据层：`crates/ol-core/src/db/migrations.rs`、`db/mod.rs`（测试）、`db/repo_system_config.rs`、`service/system_config.rs`（仅测试接缝）、`lib.rs`。
- 登录/启动 UI：`crates/ol-app/src/pages/login.rs`、`ui/pages/login.slint`、`ui/pages/db_setup.slint`、`ui/app.slint`、`ui/pages/license.slint`、`pages/mod.rs`。
- OCR：`crates/ol-ocr/src/pipeline.rs`、`crates/ol-ocr/src/engine/oneocr.rs`、`crates/ol-server/src/state.rs`、`crates/ol-server/src/ocr.rs`、`crates/ol-server/tests/ocr_api.rs`、`crates/ol-server/tests/ocr_ws_flow.rs`、`crates/ol-app/src/ocr_services.rs`。
- 依赖：根 `Cargo.toml`、`crates/ol-core/Cargo.toml`、`crates/ol-app/Cargo.toml`、`single_instance.rs`、`crypto.rs`、`fingerprint.rs`、`service/ocr_label_tpl.rs` 及对应测试。
- 文档：`docs/parity/README.md`、`docs/specs/04-ocr-pipeline.md`、`docs/specs/05-javacompat.md`、`docs/build-notes.md`、本计划。

---

## Phase A：P3b 前置与打印证据

### Task 1: PrintAttributeDefaults 归一化

**Files:**
- Create: `crates/ol-core/src/print/defaults.rs`
- Modify: `crates/ol-core/src/print/mod.rs`
- Modify: `docs/superpowers/plans/2026-12-25-p3b-render-pdf-plan.md`（Task 8 页尺寸步骤）
- Test: `crates/ol-core/src/print/defaults.rs` 内联测试

**Interfaces:**
- Consumes: `PrintAttribute`、`PrintPanel`（`crates/ol-core/src/print/model.rs`）。
- Produces:
  ```rust
  pub const DEFAULT_COPY_NUM: i32 = 1;
  pub const DEFAULT_PAPER_WIDTH: f32 = 60.0;
  pub const DEFAULT_PAPER_HEIGHT: f32 = 50.0;
  pub const DEFAULT_SPACING: i32 = 0;
  pub const DEFAULT_COUNT: i32 = 1;
  pub const DEFAULT_ORIENTATION: &str = "p";

  pub fn normalize(
      attr: Option<PrintAttribute>,
      panel: Option<&PrintPanel>,
      canvas_paper_width: Option<f32>,
      canvas_paper_height: Option<f32>,
  ) -> PrintAttribute;
  ```
  只补 `None` 字段；显式 `0`/旧方向 `"portrait"` 保留。纸张宽高按「画布正数 → 面板正数 → 60×50」回退，其他字段补 1/0/`"p"`。

- [ ] **Step 1: 写失败测试**

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::print::model::{PrintAttribute, PrintPanel};

    fn panel(width: f32, height: f32) -> PrintPanel {
        PrintPanel { paper_width: width, paper_height: height, ..PrintPanel::default() }
    }

    #[test]
    fn should_fill_defaults_without_any_source() {
        let attr = normalize(None, None, None, None);
        assert_eq!(attr.print_copy_num, Some(1));
        assert_eq!(attr.print_paper_width, Some(60.0));
        assert_eq!(attr.print_paper_height, Some(50.0));
        assert_eq!(attr.print_left_margin, Some(0));
        assert_eq!(attr.print_right_margin, Some(0));
        assert_eq!(attr.print_top_margin, Some(0));
        assert_eq!(attr.print_bottom_margin, Some(0));
        assert_eq!(attr.print_paper_col_num, Some(1));
        assert_eq!(attr.print_paper_row_num, Some(1));
        assert_eq!(attr.print_paper_col_margin, Some(0));
        assert_eq!(attr.print_paper_row_margin, Some(0));
        assert_eq!(attr.print_orientation.as_deref(), Some("p"));
    }

    #[test]
    fn should_prefer_canvas_then_panel_then_fallback() {
        let panel = panel(100.0, 150.0);
        let from_panel = normalize(None, Some(&panel), None, None);
        assert_eq!(from_panel.print_paper_width, Some(100.0));
        assert_eq!(from_panel.print_paper_height, Some(150.0));

        let from_canvas = normalize(None, Some(&panel), Some(200.0), Some(300.0));
        assert_eq!(from_canvas.print_paper_width, Some(200.0));
        assert_eq!(from_canvas.print_paper_height, Some(300.0));

        let fallback = normalize(None, Some(&panel(0.0, -1.0)), Some(0.0), Some(-2.0));
        assert_eq!(fallback.print_paper_width, Some(60.0));
        assert_eq!(fallback.print_paper_height, Some(50.0));
    }

    #[test]
    fn should_preserve_explicit_values() {
        let attr = PrintAttribute {
            print_paper_width: Some(0.0),
            print_paper_height: Some(20.0),
            print_left_margin: Some(5),
            print_orientation: Some("portrait".to_owned()),
            ..PrintAttribute::default()
        };
        let normalized = normalize(Some(attr), Some(&panel(100.0, 150.0)), Some(200.0), Some(300.0));
        assert_eq!(normalized.print_paper_width, Some(0.0));
        assert_eq!(normalized.print_paper_height, Some(20.0));
        assert_eq!(normalized.print_left_margin, Some(5));
        assert_eq!(normalized.print_right_margin, Some(0));
        assert_eq!(normalized.print_orientation.as_deref(), Some("portrait"));
    }
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test -p ol-core print::defaults`
Expected: FAIL，模块/函数不存在。

- [ ] **Step 3: 实现并导出**

创建 `print/defaults.rs`，在 `print/mod.rs` 增加 `pub mod defaults;`。实现 `first_positive` 等私有辅助；不要用 `unwrap/expect`。同步修改 P3b 计划 Task 8 的页尺寸说明：在构造 `RenderInput` 前调用 `normalize(panel.print_attribute.clone(), Some(panel), None, None)`，用返回值取 `print_paper_width/height`，不得直接对 `Option` 做乘法。

- [ ] **Step 4: 通过测试与静态检查**

Run: `cargo test -p ol-core print::defaults`
Expected: PASS。

Run: `cargo fmt --all && cargo clippy -p ol-core --all-targets -- -D warnings`
Expected: exit 0。

- [ ] **Step 5: Commit**

```bash
git add crates/ol-core/src/print/defaults.rs crates/ol-core/src/print/mod.rs docs/superpowers/plans/2026-12-25-p3b-render-pdf-plan.md
git commit -m "feat(print): add print attribute defaults normalization"
```

---

### Task 2: 修正 P3a 表头夹具并重生成 Java Golden

**Files:**
- Modify: `crates/ol-core/tests/fixtures/print/cases/instruction/{zpl,tspl,epl,escpos}/table_head_fix_hidden.json`
- Modify: `crates/ol-core/tests/fixtures/print/cases/instruction/{zpl,tspl,epl,escpos}/table_paging.json`
- Generate: `crates/ol-core/tests/fixtures/print/golden/instruction/**`, `MANIFEST.sha256`
- Modify: `crates/ol-core/tests/print_decode_golden.rs`

**Interfaces:**
- Consumes: `decode_json(&str) -> Option<PrintPanel>`；`PrintPanel.table_head_fix` / `first_page_table_head_hidden` / `table_not_print_height`。
- Produces: 8 个 instruction 夹具的上例字段真正生效；Java Golden 覆盖表头固定/隐藏/不打印高度分支。

- [ ] **Step 1: 写失败测试**

```rust
#[test]
fn should_decode_table_layout_flags_from_instruction_fixtures() {
    for language in ["zpl", "tspl", "epl", "escpos"] {
        let dir = fixture_root().join("cases").join("instruction").join(language);

        let head = fs::read_to_string(dir.join("table_head_fix_hidden.json")).unwrap();
        let head_panel = decode_json(&head).expect("表头夹具应可解码");
        assert_eq!(head_panel.table_head_fix, 1, "{language} tableHeadFix");
        assert_eq!(head_panel.first_page_table_head_hidden, 1, "{language} firstPageTableHeadHidden");

        let paging = fs::read_to_string(dir.join("table_paging.json")).unwrap();
        let paging_panel = decode_json(&paging).expect("分页夹具应可解码");
        assert_eq!(paging_panel.table_not_print_height, Some(4), "{language} tableNotPrintHeight");
    }
}
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-core --test print_decode_golden should_decode_table_layout_flags_from_instruction_fixtures`
Expected: FAIL，值为 0/`None`（蛇形键被忽略）。

- [ ] **Step 3: 改为 camelCase 并重生成 Golden**

将 8 个文件中的：
- `table_head_fix` → `tableHeadFix`
- `first_page_table_head_hidden` → `firstPageTableHeadHidden`
- `table_not_print_height` → `tableNotPrintHeight`

保持值不变（前两组为 1；`tableNotPrintHeight` 为 4）。按 `crates/ol-core/tests/fixtures/print/README.md` 的复现命令生成（默认写入仓库，不使用 `-Verify`）：

```powershell
powershell -NoProfile -File scripts\gen-p3a-goldens.ps1
```

随后运行 `-Verify`：

```powershell
powershell -NoProfile -File scripts\gen-p3a-goldens.ps1 -Verify
```

Expected: `VERIFY PASS`；`git diff --stat` 只包含 8 个 case、对应 golden 与 `MANIFEST.sha256`，源项目 `git status` 前后一致。

- [ ] **Step 4: 运行打印 Golden 与解码测试**

Run: `cargo test -p ol-core --test print_decode_golden --test print_instruction_golden --test print_golden_manifest`
Expected: PASS；表头固定/隐藏和不打印高度现在反映在 Golden 中。

- [ ] **Step 5: Commit**

```bash
git add crates/ol-core/tests/fixtures/print crates/ol-core/tests/print_decode_golden.rs
git commit -m "fix(print): cover table head flags in java goldens"
```

---

### Task 3: Java 正则行终止符语义（P-11）

**Files:**
- Modify: `crates/ol-core/src/javacompat/regex.rs`
- Test: 同文件内联测试

**Interfaces:**
- Consumes: `JavaRegex::compile`、`is_match`、`java_replace_all`。
- Produces: 编译前统一加 `(*ANY)` 起始项；Java 的 CR/CRLF/NEL/U+2028/U+2029 对 `.` 和 `$` 的行为与 PCRE2 ANY 对齐；VT/FF 残差登记为 P-83（Task 16）。

- [ ] **Step 1: 写失败测试**

```rust
#[test]
fn should_match_java_line_terminators_for_dot_and_dollar() {
    let dot = JavaRegex::compile("a.b").unwrap();
    for text in ["a\rb", "a\r\nb", "a\u{85}b", "a\u{2028}b", "a\u{2029}b", "a\nb"] {
        assert!(!dot.is_match(text), "Java 点号不应匹配行终止符: {text:?}");
    }

    let dollar = JavaRegex::compile("a$").unwrap();
    for text in ["a\r", "a\r\n", "a\u{85}", "a\u{2028}", "a\u{2029}", "a\n"] {
        assert!(dollar.is_match(text), "Java $ 应匹配末尾终止符前: {text:?}");
    }
}
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-core javacompat::regex::tests::should_match_java_line_terminators_for_dot_and_dollar`
Expected: FAIL（默认 PCRE2 newline=LF，CR/NEL/U+2028 等行为不一致）。

- [ ] **Step 3: 实现 `(*ANY)` 前缀**

在 `compile_uncached` 中把模式改为 `format!("(*ANY){pattern}")` 后再 `RegexBuilder::new()`；更新文件头/编译注释，说明 Java 终止符集合与 PCRE2 ANY 的 VT/FF 差异。缓存键仍使用原始 pattern，避免不同前缀重复缓存。

- [ ] **Step 4: 运行正则与全量测试**

Run: `cargo test -p ol-core javacompat::regex`
Expected: PASS。

Run: `cargo test -p ol-core rule`
Expected: PASS（规则引擎无回归）。

- [ ] **Step 5: Commit**

```bash
git add crates/ol-core/src/javacompat/regex.rs
git commit -m "fix(javacompat): align java regex line terminators"
```

---

## Phase B：启动、退出与数据层

### Task 4: 启动判定异步化与错误回退

**Files:**
- Modify: `crates/ol-app/src/startup.rs`
- Modify: `crates/ol-app/src/pages/mod.rs`
- Modify: `crates/ol-app/src/main.rs`（仅保留加载页先显示；定时器已有）
- Test: `crates/ol-app/src/startup.rs` 内联测试；`pages/mod.rs` 现有测试

**Interfaces:**
- Consumes: `AppContext`、`resolve_startup_destination`、`database_ready`、`db_pass_config`、`has_enabled_admin_in_configured_db`、`prepare_services`、`StartupController::spawn_task`。
- Produces:
  ```rust
  #[derive(Debug, Clone, PartialEq, Eq)]
  pub enum StartupState {
      LicenseActivation,
      DatabaseSetup,
      AdminRepair { db_name: String },
      Login,
  }

  pub fn decide_startup_state(
      license_valid: bool,
      db_ready: bool,
      has_admin: bool,
      db_name: &str,
  ) -> StartupState;
  ```
  `prepare_startup(&AppContext) -> Result<StartupState, AppError>` 在后台完成授权/DB/管理员/服务装配；`start()` 与 `continue_after_license()` 只投递任务，UI 回调调用 `apply_startup_state`。

- [ ] **Step 1: 写失败测试**

```rust
#[test]
fn should_decide_startup_state_with_priority() {
    assert_eq!(
        decide_startup_state(false, true, false, "optilabel"),
        StartupState::LicenseActivation
    );
    assert_eq!(
        decide_startup_state(true, false, false, "optilabel"),
        StartupState::DatabaseSetup
    );
    assert_eq!(
        decide_startup_state(true, true, false, "optilabel"),
        StartupState::AdminRepair { db_name: "optilabel".to_owned() }
    );
    assert_eq!(
        decide_startup_state(true, true, true, "optilabel"),
        StartupState::Login
    );
}
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-app startup::tests::should_decide_startup_state_with_priority`
Expected: FAIL，类型/函数不存在。

- [ ] **Step 3: 实现判定与后台任务**

在 `startup.rs` 增加 `StartupState` 与 `decide_startup_state`；在 `pages/mod.rs`：
- `prepare_startup(context)`：依次 `license.is_valid()`、`database_ready`、读取 `.dbpass`、`has_enabled_admin_in_configured_db`；仅 `Login` 分支调用 `prepare_services`。缺失 `.dbpass` 返回 `AppError::internal("数据库配置缺失或无法解密，无法初始化服务")`。
- `start()`：`let context = Arc::clone(&self.context); self.spawn_task(move || prepare_startup(&context), |controller, result| controller.apply_startup_state(result));`
- `continue_after_license(trial)`：设置 `trial_mode` 后同上投递。
- `apply_startup_state`：LicenseActivation→`license::show`；DatabaseSetup→`db_setup::show`；AdminRepair→`db_setup::show_repair`；Login→`app_state.refresh_close_action()` 后 `login::show`。
- 错误分支：`shell::open_message(self, MessageSpec::error("启动失败", format!("启动过程中发生异常，请重试或联系技术支持。\n{error}")), None);` 然后 `license::show(self)`，不再进入 `PAGE_STARTUP_ERROR`。
- 删除 `enter_authenticated_startup` 的同步调用路径；`activate_services_after_database` 保留给数据库初始化页/测试。

- [ ] **Step 4: 运行测试与手动冒烟**

Run: `cargo test -p ol-app startup`
Expected: PASS。

Run: `cargo build -p ol-app`，在 `%TEMP%/ol-app-async-<pid>` 独立目录启动 `target\debug\ol-app.exe`：
- 加载页先显示，窗口可拖动/响应；
- 无 `.dbpass` 时进入数据库配置页；
- 关闭进程后确认无残留 `ol-app`。

- [ ] **Step 5: Commit**

```bash
git add crates/ol-app/src/startup.rs crates/ol-app/src/pages/mod.rs crates/ol-app/src/main.rs
git commit -m "perf(app): resolve startup off the ui thread"
```

---

### Task 5: 统一停机与 WAL checkpoint

**Files:**
- Create: `crates/ol-app/src/shutdown.rs`
- Modify: `crates/ol-app/src/main.rs`、`app.rs`、`ocr_services.rs`
- Test: `crates/ol-app/src/shutdown.rs` 内联测试

**Interfaces:**
- Consumes: `AppContext`、`SwappableFolderWatch`、`OcrServices`、`DbPool`、`OcrServerHandle::shutdown`。
- Produces:
  ```rust
  pub fn install(context: Arc<AppContext>);
  pub fn shutdown(context: &AppContext);
  pub fn exit_process() -> !;
  // OcrServices
  pub fn shutdown_server(&self);
  ```
  `shutdown` 依次停止目录监控、停止 OCR HTTP（最多 5s）、尝试 `PRAGMA wal_checkpoint(TRUNCATE)`；重复调用无 panic。`exit_process` 先执行 `shutdown` 再 `process::exit(0)`；Tokio 在途任务由进程退出终止，Runtime 关闭留待 P3c 队列接入。

- [ ] **Step 1: 写失败测试**

```rust
#[test]
fn should_stop_watch_and_http_server() {
    let dir = temp_dir();
    let mut config = config::defaults();
    config.server.port = 0;
    let context = build_context(config, dir.clone(), "test-fp".to_owned()).unwrap();
    let form = DbSetupForm {
        db_name: "optilabel".to_owned(),
        db_user: "sa".to_owned(),
        db_password: "db-pass".to_owned(),
        confirm_db_password: "db-pass".to_owned(),
        file_password: "file-pass".to_owned(),
        confirm_file_password: "file-pass".to_owned(),
        admin_username: "admin".to_owned(),
        admin_password: "admin-pass".to_owned(),
        confirm_admin_password: "admin-pass".to_owned(),
    };
    initialize_database(&context.data_dir, &form).unwrap();
    prepare_services(&context).unwrap();
    context.watch.start(&dir).unwrap();
    assert!(context.watch.is_watching());

    shutdown(&context);
    assert!(!context.watch.is_watching());
    assert!(!context.ocr_services.get().unwrap().is_server_running());

    // 幂等：第二次不得 panic。
    shutdown(&context);
    drop(context);
    remove_temp_dir(&dir);
}
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-app shutdown::tests::should_stop_watch_and_http_server`
Expected: FAIL，模块/函数不存在。

- [ ] **Step 3: 实现**

- `shutdown.rs`：`OnceLock<Arc<AppContext>>` 保存安装上下文；`install`/`shutdown`/`exit_process`；`shutdown` 中 `watch_port.stop()`、`ocr_services.get().map(OcrServices::shutdown_server)`、`db_pool.get()` 取得连接后执行 checkpoint，失败仅 `warn`。
- `OcrServices::shutdown_server`：`server.lock()` 取出 `Option<OcrServerHandle>`，用 `tasks.runtime_handle().block_on(handle.shutdown())`；注释说明只在 UI 线程调用。
- `app.rs` 的 `exit_now` 改为调用 `crate::shutdown::exit_process()`；删除 `std::process` 导入。
- `main.rs` 在 `build_context` 成功后立即 `shutdown::install(Arc::clone(&context))`；单实例失败分支无上下文时 `exit_process` 为空停机后退出。
- 在 `main.rs` 增加 `mod shutdown;`。

- [ ] **Step 4: 运行测试与冒烟**

Run: `cargo test -p ol-app shutdown`
Expected: PASS。

启动应用，执行托盘「退出」与关闭确认「退出」各一次；检查进程退出、无残留 `ol-app`、数据库文件仍可下次打开。

- [ ] **Step 5: Commit**

```bash
git add crates/ol-app/src/shutdown.rs crates/ol-app/src/main.rs crates/ol-app/src/app.rs crates/ol-app/src/ocr_services.rs
git commit -m "fix(app): shut down watch and http server before exit"
```

---

### Task 6: 每次启动补齐内置目标字段

**Files:**
- Modify: `crates/ol-core/src/db/migrations.rs`
- Test: `crates/ol-core/src/db/mod.rs` 测试模块

**Interfaces:**
- Consumes: `FIELD_SEEDS`、`run_migrations`。
- Produces: `run_migrations` 在迁移已是最新时仍执行幂等 `seed_fields`；已有字段按 `field_code` 跳过，不覆盖名称/启用状态。

- [ ] **Step 1: 写失败测试**

```rust
#[test]
fn should_restore_deleted_builtin_field_without_overwriting_custom_edits() {
    let dir = temp_dir();
    let path = dir.join("optilabel.db");
    let mut conn = direct_connection(&path, "file-pass");
    run_migrations(&mut conn).unwrap();

    conn.execute("UPDATE ocr_label_field SET field_name = '自定义批号' WHERE field_code = 'qty'", [])
        .unwrap();
    conn.execute("DELETE FROM ocr_label_field WHERE field_code = 'lotno'", [])
        .unwrap();

    // 第二次启动：删除的内置字段恢复，用户改过的字段不被覆盖。
    run_migrations(&mut conn).unwrap();
    let lotno: String = conn
        .query_row("SELECT field_name FROM ocr_label_field WHERE field_code = 'lotno'", [], |row| row.get(0))
        .unwrap();
    let qty: String = conn
        .query_row("SELECT field_name FROM ocr_label_field WHERE field_code = 'qty'", [], |row| row.get(0))
        .unwrap();
    assert_eq!(lotno, "批号");
    assert_eq!(qty, "自定义批号");

    drop(conn);
    remove_temp_dir(&dir);
}
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-core db::tests::should_restore_deleted_builtin_field_without_overwriting_custom_edits`
Expected: FAIL，`lotno` 查询无行。

- [ ] **Step 3: 实现**

将 `run_migrations` 的 `applied >= LATEST_VERSION` 早退分支改为：开启事务、调用 `seed_fields`、提交后返回；正常迁移路径同样在事务内播种。保持 `seed_fields` 的 `WHERE NOT EXISTS` 与审计人 `system`。更新 `db/mod.rs` 模块注释「版本 1 建表并播种」为「每次启动按编码补齐种子」。

- [ ] **Step 4: 运行数据库测试**

Run: `cargo test -p ol-core db::`
Expected: PASS（现有种子/迁移测试同步通过）。

- [ ] **Step 5: Commit**

```bash
git add crates/ol-core/src/db/migrations.rs crates/ol-core/src/db/mod.rs
git commit -m "fix(core): restore builtin fields on every startup"
```

---

### Task 7: system_config 审计人使用当前登录用户

**Files:**
- Create: `crates/ol-core/src/audit.rs`
- Modify: `crates/ol-core/src/lib.rs`、`db/repo_system_config.rs`
- Modify: `crates/ol-app/src/pages/mod.rs`、`shell.rs`、`pages/system_config.rs`、`shutdown.rs`
- Test: `crates/ol-core/src/audit.rs`、`db/repo_system_config.rs` 内联测试

**Interfaces:**
- Consumes: `SystemConfigRepo::set_optional`、`StartupController` 的会话。
- Produces:
  ```rust
  pub fn current_actor() -> String;        // 未设置返回 "system"
  pub fn set_current_actor(actor: &str);
  pub fn clear_current_actor();
  pub fn with_actor<R>(actor: &str, f: impl FnOnce() -> R) -> R;
  ```
  线程局部实现；登录成功设置，登出/到期/退出清理；后台保存捕获发起时 actor 并 `with_actor` 执行。

- [ ] **Step 1: 写失败测试**

```rust
#[test]
fn should_write_system_config_with_current_actor() {
    let dir = temp_dir();
    let pool = open_pool(&dir.join("optilabel.db"), "file-pass").unwrap();
    {
        let mut conn = pool.get().unwrap();
        run_migrations(&mut conn).unwrap();
    }
    let service = SystemConfigService::new(pool.clone());
    audit::with_actor("alice", || service.set("k", "v")).unwrap();

    let conn = pool.get().unwrap();
    let (created, updated): (String, String) = conn
        .query_row("SELECT created_by, updated_by FROM system_config WHERE config_key = 'k'", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!(created, "alice");
    assert_eq!(updated, "alice");
    drop(conn);
    drop(pool);
    remove_temp_dir(&dir);
}
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-core db::repo_system_config::tests::should_write_system_config_with_current_actor`
Expected: FAIL，实际为 `system`。

- [ ] **Step 3: 实现**

- `audit.rs` 用 `thread_local! { static ACTOR: RefCell<Option<String>> }`；`with_actor` 保存旧值、设置新值、执行闭包、恢复（panic 时也恢复）；默认 `"system"`。
- `SystemConfigRepo::set_optional` 读取 `audit::current_actor()`，SQL 参数化替换两处 `'system'`。
- `login_succeeded` 调 `audit::set_current_actor(&user.username)`；`clear_session_state` 调 `audit::clear_current_actor()`；`shutdown` 也清理。
- 给 `StartupController` 增加 `pub(crate) fn audit_actor(&self) -> String`：会话存在取用户名，否则 `"system"`。`start_archive_save` 在 UI 线程捕获 actor，后台闭包用 `audit::with_actor(&actor, || service.set_archive_directory(...))`。

- [ ] **Step 4: 运行测试**

Run: `cargo test -p ol-core audit && cargo test -p ol-core db::repo_system_config`
Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/ol-core/src/audit.rs crates/ol-core/src/lib.rs crates/ol-core/src/db/repo_system_config.rs crates/ol-app/src/pages/mod.rs crates/ol-app/src/shell.rs crates/ol-app/src/pages/system_config.rs
git commit -m "fix(core): record current user for system config audit"
```

---

### Task 8: SQLite 文本长度约束（迁移 v2）

**Files:**
- Modify: `crates/ol-core/src/db/migrations.rs`
- Modify: `crates/ol-core/src/db/mod.rs`（版本断言与测试）
- Test: `crates/ol-core/src/db/mod.rs` 测试模块

**Interfaces:**
- Consumes: `run_migrations`、`LATEST_VERSION`。
- Produces: 迁移 v2 创建每列 INSERT/UPDATE 触发器；超长写入 `length(NEW.col) > max` 时 `RAISE(ABORT, 'TEXT_TOO_LONG:<table>.<column>')`；既有行不回填校验。

**长度表（与 `docs/specs/02-ui-data-contracts.md` 的表定义一致）：**

| 表 | 列与上限 |
|---|---|
| `users` | `username` 50、`remark` 500、`created_by`/`updated_by` 50 |
| `ocr_label_tpl` | `code` 50、`name` 200、`image_path` 500、`remark` 500、审计人 50 |
| `ocr_label_sup` | `code` 50、`name` 200、`remark` 500、审计人 50 |
| `ocr_label_tpl_rule` | `target_field` 100、`remark` 500、审计人 50 |
| `ocr_label_tpl_sup` | `identifier` 200、`remark` 500、审计人 50 |
| `ocr_label_sup_mtrl` | `sup_mtrl_code` 100、`mtrl_code` 100、`remark` 500、审计人 50 |
| `ocr_label_field` | `field_code` 50、`field_name` 100、`remark` 500、审计人 50 |
| `ocr_log` | `ocr_no` 32、`image_path` 500、`status` 10、`remark` 500、审计人 50 |
| `printer_tpl` | `name` 100、`engine_type` 20、`remark` 500、审计人 50 |
| `system_config` | `config_key` 100、`remark` 500、审计人 50 |
| `license_info` | `machine_fingerprint` 1024、`status` 10、`remark` 500、审计人 50 |

- [ ] **Step 1: 写失败测试**

```rust
#[test]
fn should_reject_text_over_spec_length() {
    let dir = temp_dir();
    let path = dir.join("optilabel.db");
    let mut conn = direct_connection(&path, "file-pass");
    run_migrations(&mut conn).unwrap();

    let too_long = "x".repeat(51);
    let insert = conn.execute(
        "INSERT INTO users (username, password_hash, role, enabled, created_by, created_at, updated_by, updated_at) \
         VALUES (?1, 'hash', 'OPERATOR', 1, 'system', '2026-01-01 00:00:00', 'system', '2026-01-01 00:00:00')",
        [&too_long],
    );
    assert!(insert.is_err());
    assert!(insert.unwrap_err().to_string().contains("TEXT_TOO_LONG:users.username"));

    // 恰好 50 字符允许。
    conn.execute(
        "INSERT INTO users (username, password_hash, role, enabled, created_by, created_at, updated_by, updated_at) \
         VALUES (?1, 'hash', 'OPERATOR', 1, 'system', '2026-01-01 00:00:00', 'system', '2026-01-01 00:00:00')",
        [&"y".repeat(50)],
    )
    .unwrap();

    drop(conn);
    remove_temp_dir(&dir);
}

#[test]
fn should_register_all_text_limit_triggers() {
    let dir = temp_dir();
    let mut conn = direct_connection(&dir.join("optilabel.db"), "file-pass");
    run_migrations(&mut conn).unwrap();
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger' AND name LIKE 'trg_text_len_%'", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, (TEXT_LIMITS.len() * 2) as i64);
    drop(conn);
    remove_temp_dir(&dir);
}
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-core db::tests::should_reject_text_over_spec_length db::tests::should_register_all_text_limit_triggers`
Expected: FAIL，超长写入成功/触发器数为 0。

- [ ] **Step 3: 实现迁移 v2**

- `LATEST_VERSION` 改为 2；`MIGRATION_V1` 保持只建表；新增 `TEXT_LIMITS: &[(&str, &str, usize)]`（上表全部列）。
- `enforce_text_limits(tx)` 逐项执行两条：
  ```sql
  CREATE TRIGGER IF NOT EXISTS trg_text_len_<table>_<column>_insert
  BEFORE INSERT ON <table>
  WHEN length(NEW.<column>) > <max>
  BEGIN SELECT RAISE(ABORT, 'TEXT_TOO_LONG:<table>.<column>'); END;
  ```
  UPDATE 触发器同名 `_update`、事件 `BEFORE UPDATE`。表/列名来自常量，禁止拼接用户输入。
- `run_migrations` 支持分段：`applied < 1` 执行 v1 + 写版本 1；`applied < 2` 执行触发器 + 写版本 2；最后（或提前返回前）执行 `seed_fields`。保持单事务。
- 更新 `db/mod.rs` 中 `schema_migrations` 计数断言 1 → 2，模块注释写明 v2。
- 如 `TEXT_LIMITS` 需为测试可见，使用 `pub(crate) const`。

- [ ] **Step 4: 运行数据库测试**

Run: `cargo test -p ol-core db::`
Expected: PASS；所有现有测试插入的数据均未超过上限。

- [ ] **Step 5: Commit**

```bash
git add crates/ol-core/src/db/migrations.rs crates/ol-core/src/db/mod.rs
git commit -m "fix(core): enforce java text length limits in sqlite"
```

---

### Task 9: 登录用户名归一化、登出清空与启动页初始焦点

**Files:**
- Modify: `crates/ol-app/src/pages/login.rs`
- Modify: `crates/ol-app/ui/pages/login.slint`
- Modify: `crates/ol-app/ui/pages/db_setup.slint`
- Test: `crates/ol-app/src/pages/login.rs` 内联测试

**Interfaces:**
- Consumes: `java_trim`（`ol_core::javacompat::str`）、`LoginForm`、`Input::take-focus`。
- Produces:
  ```rust
  pub(crate) fn normalize_username(raw: &str) -> String; // java_trim 语义
  ```
  `show()` 清空 `login-username`；登录页用户名输入框与数据库配置页数据库名输入框打开即获得焦点。

- [ ] **Step 1: 写失败测试**

```rust
#[test]
fn should_trim_username_with_java_trim() {
    assert_eq!(normalize_username(" alice \t"), "alice");
    // Java trim 只去 <= U+0020，NBSP 保留。
    assert_eq!(normalize_username("\u{00A0}alice"), "\u{00A0}alice");
}
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-app pages::login::tests::should_trim_username_with_java_trim`
Expected: FAIL，函数不存在。

- [ ] **Step 3: 实现**

- `login.rs` 增加 `normalize_username`；`submit` 先归一化用户名、再做表单校验并构造 `LoginForm`（密码保持原样）；`show` 增加 `window.set_login_username("".into())`。
- `login.slint` 给用户名/密码 Input 命名（如 `username-input := Input`），在页面组件末尾 `init { username-input.take-focus(); }`。
- `db_setup.slint` 给第一个数据库名 Input 命名，在组件末尾 `init { db-name-input.take-focus(); }`；`busy` 时禁用不改变初始焦点逻辑。

- [ ] **Step 4: 运行测试与 GUI 冒烟**

Run: `cargo test -p ol-app pages::login`
Expected: PASS。

启动应用：登录页打开时光标在用户名；输入带前后空格的正确用户名可登录；登出后用户名输入框为空。

- [ ] **Step 5: Commit**

```bash
git add crates/ol-app/src/pages/login.rs crates/ol-app/ui/pages/login.slint crates/ol-app/ui/pages/db_setup.slint
git commit -m "fix(app): trim login username and focus startup forms"
```

---

### Task 10: 关闭/许可证弹窗按钮与文案对齐

**Files:**
- Modify: `crates/ol-app/ui/app.slint`
- Modify: `crates/ol-app/ui/pages/license.slint`
- Test: `cargo test -p ol-app close_handler`（纯逻辑回归）+ GUI 冒烟

**Interfaces:**
- Consumes: `ConfirmExitDialog`、`CloseActionDialog`、`LicensePage`。
- Produces: 退出确认危险按钮在左、取消在右、取消初始焦点且任意焦点下 Enter 都取消；关闭行为说明恢复源三段文字；许可证错误文案位于按钮之后。

- [ ] **Step 1: 写/运行现有逻辑测试**

Run: `cargo test -p ol-app close_handler`
Expected: PASS（关闭决策不变；本任务只改 UI）。

- [ ] **Step 2: 修改 Slint**

- `ConfirmExitDialog`：`HorizontalLayout` 先放 `variant: 3` 的「退出」`Button`，后放 `variant: 2` 的「取消」`cancel-button`；保留 `init { cancel-button.take-focus(); }`。在弹窗 `FocusScope` 增加 `capture-key-pressed`：`Key.Return` 调用 `root.cancelled()` 并 `accept`，`Key.Escape` 仍由 `key-pressed` 处理（或一并 capture）。
- `CloseActionDialog` 顶部说明恢复源三段：
  ```
  点击标题栏 ✕ 时，希望窗口如何关闭？

  · 最小化到托盘：窗口隐藏、程序驻留后台，可从系统托盘恢复；
  · 退出程序：结束并退出整个应用。

  选择后将作为默认行为，可在「系统配置」中修改。
  ```
- `license.slint`：把 `status-text`/`error-text` 的 Text 移到「导入授权文件」与「进入试用」按钮之后，顺序与源一致。

- [ ] **Step 3: 构建与 GUI 冒烟**

Run: `cargo build -p ol-app`
Expected: 成功。

启动应用验证：
- 关闭行为弹窗显示三段说明，无托盘时隐藏「最小化到托盘」；
- 退出确认弹窗危险按钮在左、取消在右；Tab 到「退出」后按 Enter 仍执行取消；Esc 取消；
- 许可证页错误提示在按钮之后。

- [ ] **Step 4: Commit**

```bash
git add crates/ol-app/ui/app.slint crates/ol-app/ui/pages/license.slint
git commit -m "fix(app): align close and license dialogs with source"
```

---

### Task 11: 启动页试用/授权倒计时

**Files:**
- Modify: `crates/ol-app/ui/app.slint`
- Modify: `crates/ol-app/src/pages/mod.rs`
- Test: `cargo test -p ol-app countdown`（现有纯函数测试）+ GUI 冒烟

**Interfaces:**
- Consumes: `countdown::header_countdown`、`SystemClock`、`LicenseValidator`、`TitleBar` 的 `@children` 左侧插槽。
- Produces: `AppWindow` 新增 `startup-countdown-text/visible/level` 属性与 `startup-countdown-tick` 回调；启动期 TitleBar 左侧显示倒计时；主界面仍由 Shell HeaderBar 显示。

- [ ] **Step 1: 运行现有倒计时测试**

Run: `cargo test -p ol-app countdown`
Expected: PASS（基线）。

- [ ] **Step 2: 修改 Slint**

- `AppWindow` 增加三个 `in property` 与 `callback startup-countdown-tick()`。
- 在启动期 `TitleBar { ... }` 内加入：
  ```slint
  if root.startup-countdown-visible : Text {
      text: root.startup-countdown-text;
      color: root.startup-countdown-level == 2 ? Theme.danger : (root.startup-countdown-level == 1 ? Theme.warning : Theme.muted);
      font-size: Theme.font-size-md;
      vertical-alignment: center;
      accessible-role: none;
  }
  ```
- 根级增加 `Timer { interval: 1000ms; running: root.page != 10; triggered => { root.startup-countdown-tick(); } }`（主界面由 Shell 计时器负责）。

- [ ] **Step 3: 绑定 Rust**

在 `StartupController::wire` 注册 `on_startup_countdown_tick`，回调调用 `refresh_startup_countdown(self)`；实现：
```rust
fn refresh_startup_countdown(controller: &Rc<StartupController>) {
    let countdown = countdown::header_countdown(
        SystemClock.now_local(),
        SystemClock.now_utc(),
        &controller.context.license,
    );
    // 设置 text/visible/level；None 时 visible=false。
}
```
`wire` 末尾调用一次，避免首秒空白。

- [ ] **Step 4: 构建与 GUI 冒烟**

Run: `cargo build -p ol-app`
Expected: 成功。

以试用进入启动页：许可证/登录页标题栏显示「试用剩余 …」；主界面仍显示原 HeaderBar 倒计时；授权临近到期时颜色分级一致。

- [ ] **Step 5: Commit**

```bash
git add crates/ol-app/ui/app.slint crates/ol-app/src/pages/mod.rs
git commit -m "fix(app): show startup countdown in title bar"
```

---

## Phase C：OCR 契约与探测缓存

### Task 12: OCR 内部异常返回 HTTP 500 而非 200

**Files:**
- Modify: `crates/ol-ocr/src/pipeline.rs`
- Modify: `crates/ol-server/src/state.rs`、`crates/ol-server/src/ocr.rs`
- Modify: `crates/ol-server/tests/ocr_api.rs`、`ocr_ws_flow.rs`、`crates/ol-app/src/ocr_services.rs`
- Test: `crates/ol-ocr/src/pipeline.rs`、`crates/ol-server/tests/ocr_api.rs`

**Interfaces:**
- Consumes: `OcrPipeline::recognize`、`OcrRecognizer` 端口、`ServerError`（已把 `AppError::Internal` 映射 500/50000）。
- Produces:
  ```rust
  pub enum RecognizeRun {
      Completed(OcrResult),
      Internal { result: OcrResult, error: AppError },
  }

  impl OcrPipeline {
      pub async fn recognize_run(self: &Arc<Self>, image_path: Option<String>) -> RecognizeRun;
      pub async fn recognize(self: &Arc<Self>, image_path: Option<String>) -> OcrResult;
  }

  pub trait OcrRecognizer: Send + Sync {
      fn recognize<'a>(&'a self, image_path: Option<String>)
          -> Pin<Box<dyn Future<Output = Result<OcrResult, AppError>> + Send + 'a>>;
  }
  ```
  `match_templates` 的模板/DB 异常先按原逻辑发布失败事件，再返回 `Internal { result, error }`；引擎/落库失败仍是 `Completed(failure_result)`（HTTP 200）。`PipelineRecognizer` 把 `Internal` 映射为 `Err(error)`；服务端错误响应使用默认「服务器内部错误」，不回传原始 detail。

- [ ] **Step 1: 写失败测试**

在 `ocr_api.rs` 增加：
```rust
struct FailingRecognizer;

impl OcrRecognizer for FailingRecognizer {
    fn recognize<'a>(&'a self, _image_path: Option<String>)
        -> Pin<Box<dyn Future<Output = Result<OcrResult, AppError>> + Send + 'a>> {
        Box::pin(async { Err(AppError::internal("secret detail")) })
    }
}

#[tokio::test]
async fn should_map_internal_recognition_error_to_http_500() {
    let state = build_state(
        Arc::new(FailingRecognizer),
        Arc::new(FakeLogs::default()),
        Arc::new(FakeImages::default()),
    )
    .0;
    let (status, _headers, bytes) =
        send(&router(state), post_recognize(r#"{"imagePath":"C:/a.png"}"#)).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let body = parse_json(&bytes);
    assert_eq!(body["code"], 50000);
    assert!(!String::from_utf8_lossy(&bytes).contains("secret detail"));
}
```
（`FailingRecognizer` 的 `recognize` 返回 `Pin<Box<dyn Future<Output = Result<OcrResult, AppError>> + Send + 'a>>`；日志/图片假实现复用 `ocr_api.rs` 现有的 `FakeLogs`/`FakeImages`。）

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-server --test ocr_api should_map_internal_recognition_error_to_http_500`
Expected: 编译失败/端口返回类型不符。

- [ ] **Step 3: 实现**

- `pipeline.rs` 增加 `RecognizeRun`；`recognize_blocking_with_ocr_no` 返回 `RecognizeRun`；`match_templates` 的 `Err` 分支先 `publish_failure` 再返回 `Internal`；其他失败返回 `Completed`。
- `recognize` 映射 `Internal { result, .. } => result`，保持现有 UI/文件夹监控调用不变；新增 `recognize_run`。
- `OcrRecognizer::recognize` 返回 `Result`；`PipelineRecognizer` 调 `recognize_run`，`Internal` 返回 `Err`；服务端 `?` 走 `ServerError`。
- 更新所有假实现（`rg "impl OcrRecognizer"`），让成功返回 `Ok(result)`，失败返回 `Err`。
- `ocr_ws_flow` 只做类型适配；WS 行为不变。

- [ ] **Step 4: 运行 OCR 与服务端测试**

Run: `cargo test -p ol-ocr pipeline && cargo test -p ol-server`
Expected: PASS；内部错误 500，普通识别失败仍 200。

- [ ] **Step 5: Commit**

```bash
git add crates/ol-ocr/src/pipeline.rs crates/ol-server/src/state.rs crates/ol-server/src/ocr.rs crates/ol-server/tests crates/ol-app/src/ocr_services.rs
git commit -m "fix(ocr): return 500 for internal recognition failures"
```

---

### Task 13: OneOCR 缺失组件的负结果缓存

**Files:**
- Modify: `crates/ol-ocr/src/engine/oneocr.rs`
- Test: 同文件内联测试

**Interfaces:**
- Consumes: `appx_install_locations`、`query_appx_install_locations`。
- Produces: 新增可测试的
  ```rust
  fn cached_appx_locations(
      cache: &Mutex<HashMap<String, Vec<PathBuf>>>,
      package_pattern: &str,
      query: impl FnOnce(&str) -> Vec<PathBuf>,
  ) -> Vec<PathBuf>;
  ```
  空结果也缓存；同一 pattern 的第二次调用不再执行 PowerShell，源 `computeIfAbsent` 语义。

- [ ] **Step 1: 写失败测试**

```rust
#[test]
fn should_cache_empty_appx_locations() {
    let cache = Mutex::new(HashMap::new());
    let mut calls = 0;
    let first = cached_appx_locations(&cache, "Pkg", |_| { calls += 1; Vec::new() });
    let second = cached_appx_locations(&cache, "Pkg", |_| { calls += 1; vec![PathBuf::from("ignored")] });
    assert!(first.is_empty());
    assert!(second.is_empty());
    assert_eq!(calls, 1, "空结果也必须缓存");
}
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-ocr engine::oneocr::tests::should_cache_empty_appx_locations`
Expected: FAIL，函数不存在/第二次重新查询。

- [ ] **Step 3: 实现**

把 `appx_install_locations` 的缓存逻辑抽为 `cached_appx_locations`，无条件 `insert`（包括空 Vec）；生产函数以 `|pattern| query_appx_install_locations(pattern)` 调用。更新注释：空结果缓存到进程结束，组件安装后需重启才能探测到（与源 `computeIfAbsent` 一致）。

- [ ] **Step 4: 运行测试**

Run: `cargo test -p ol-ocr engine::oneocr`
Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/ol-ocr/src/engine/oneocr.rs
git commit -m "fix(ocr): cache missing oneocr appx probes"
```

---

## Phase D：依赖收敛与台账

### Task 14: 移除 `muda`，用标准库替代 `fs2`

**Files:**
- Modify: `Cargo.toml`、`crates/ol-app/Cargo.toml`、`crates/ol-core/Cargo.toml`
- Modify: `crates/ol-core/src/single_instance.rs`（及测试）
- Test: `cargo test -p ol-core single_instance`

**Interfaces:**
- Consumes: `std::fs::{File, TryLockError}`。
- Produces: `try_acquire` 行为不变；`LockOutcome` 按 `Ok`/`TryLockError::WouldBlock`/`TryLockError::Error(_)` 分类；移除 `fs2`/`muda` 依赖。

- [ ] **Step 1: 写/运行失败测试**

现有 `should_acquire_and_release_file_lock` 覆盖抢占/释放；先运行确认基线：
Run: `cargo test -p ol-core single_instance`
Expected: PASS（改动前）。

- [ ] **Step 2: 替换 fs2**

- `try_lock_exclusive()` → `file.try_lock()`；删除 `use fs2::FileExt` 与 `ERROR_LOCK_VIOLATION`/`is_lock_conflict`，改为匹配 `TryLockError::WouldBlock`（保留其余 IO 错误降级放行）。
- 测试中的手工锁同样改 `manual.try_lock()`。
- 从 workspace/core 依赖移除 `fs2`。

- [ ] **Step 3: 移除 muda**

从根 `Cargo.toml` 与 `ol-app` 的 Windows 目标依赖移除 `muda`；`tray-icon::menu` 已满足菜单需求。

- [ ] **Step 4: 构建与测试**

Run: `cargo test -p ol-core single_instance && cargo check -p ol-app`
Expected: PASS / exit 0。

- [ ] **Step 5: Commit**

```bash
git add Cargo.toml Cargo.lock crates/ol-core/Cargo.toml crates/ol-app/Cargo.toml crates/ol-core/src/single_instance.rs
git commit -m "build: drop muda and fs2 dependencies"
```

---

### Task 15: 移除 `hex`/`uuid`，裁剪 Windows/arboard 特性

**Files:**
- Modify: `Cargo.toml`、`crates/ol-core/Cargo.toml`、`crates/ol-app/Cargo.toml`
- Create: `crates/ol-core/src/hex.rs`（如采用独立模块）
- Modify: `crates/ol-core/src/{lib.rs,crypto.rs,fingerprint.rs,service/ocr_label_tpl.rs}` 及测试
- Test: `cargo test -p ol-core crypto fingerprint service::ocr_label_tpl`、`cargo check -p ol-app`

**Interfaces:**
- Consumes: `rand`（已有）、`std::fmt::Write`。
- Produces:
  ```rust
  pub(crate) fn encode_lower(bytes: &[u8]) -> String; // 十六进制小写
  fn new_uuid_v4() -> String; // 8-4-4-4-12，RFC 4122 v4 位
  ```
  `hex`/`uuid` 从依赖移除；`uuid` 文本格式与源 `UUID.randomUUID().toString()` 一致。

- [ ] **Step 1: 写失败测试**

```rust
#[test]
fn should_generate_uuid_v4_text() {
    let text = new_uuid_v4();
    let parts: Vec<&str> = text.split('-').collect();
    assert_eq!(parts.iter().map(|p| p.len()).collect::<Vec<_>>(), vec![8, 4, 4, 4, 12]);
    assert_eq!(&parts[2][0..1], "4");
    assert!(matches!(&parts[3][0..1], "8" | "9" | "a" | "b"));
    assert!(text.chars().all(|c| c == '-' || c.is_ascii_hexdigit()));
}
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-core service::ocr_label_tpl::tests::should_generate_uuid_v4_text`
Expected: FAIL，函数不存在。

- [ ] **Step 3: 实现并删除依赖**

- 用 `rand::random::<[u8; 16]>()` 生成字节，设置 version/variant 位，`format!` 输出；替换 `Uuid::new_v4()` 与测试中的 `Uuid::parse_str`（改用上述格式断言/本地 `is_uuid_v4`）。
- 新增 `hex::encode_lower`（或用 `write!("{byte:02x}")`）；替换 `crypto.rs`/`fingerprint.rs` 的 `hex::encode`；测试中的 `hex::decode` 改为本地测试辅助或比较编码字符串。
- 从 workspace/core 移除 `hex`、`uuid`。
- `arboard` 在 workspace 设 `default-features = false`；`windows` 删除未使用的 `Win32_Graphics_Gdi`、`Win32_Security`、`Win32_UI_HiDpi` 特性（若构建报缺失则回退对应特性并记录原因）。

- [ ] **Step 4: 构建与测试**

Run: `cargo test -p ol-core crypto fingerprint service::ocr_label_tpl && cargo check -p ol-app`
Expected: PASS / exit 0。

- [ ] **Step 5: Commit**

```bash
git add Cargo.toml Cargo.lock crates/ol-core/Cargo.toml crates/ol-app/Cargo.toml crates/ol-core/src
git commit -m "build: replace hex and uuid with small local helpers"
```

---

### Task 16: parity 台账、规格与构建记录收尾

**Files:**
- Modify: `docs/parity/README.md`
- Modify: `docs/specs/04-ocr-pipeline.md`、`docs/specs/05-javacompat.md`
- Modify: `docs/build-notes.md`
- Modify: `docs/reviews/2026-12-25-parity-audit.md`（追加“处置状态”链接/表）
- Test: 文档检索 + 全量回归

**Interfaces:**
- Consumes: 本计划前述任务的实现与测试结果。
- Produces: parity 台账不再过期/失实；已修复项标记关闭，未修复的 UI/低风险项有新编号并待 P6 签收。

- [ ] **Step 1: 更新 parity**

至少完成：
- P-11：改为「CR/CRLF/NEL/U+2028/U+2029 已对齐；VT/FF 见 P-83」。
- 新增 P-83：PCRE2 `(*ANY)` 把 VT/FF 也视为行终止符，Java 不视为终止符；仅影响 `.`/`$` 的这两个字符，待 P6 签收。
- 新增 P-84：SQLite 触发器长度错误文案与 H2 不同（`TEXT_TOO_LONG:`），行为一致。
- P-08 改为待签收（rxing 网格不是 ZBar 召回等价）；P-09 以公式单元格显示值实测结论替换「待评估」；P-10 更新为实际许可证文案顺序；P-24 的 `stop()` 更正为 `stop_async()` 并补登出停监控差异；P-46 更新负缓存后「安装后需重启」语义；P-55/P-68/P-69/P-72 按报告勘误修订；P-04 补「点应用才切换/无淡出/字体未打包」差异。
- 新增待 P6 项：无启用管理员修复页（设计新增）、主题应用交互/Inter 字体/缩放入口/无障碍焦点陷阱（如本轮未修）、`@date` 固定时区、登出停监控连续性、OCR HTTP `0.0.0.0` 无鉴权（P-54，需用户决定回环绑定/token 或继续签收）、在途 Tokio 任务仍由退出进程终止（P3c 队列接入时再补 Runtime 关闭）。
- 新增待办 P-90（测试证据缺口）：OCR 尚无独立 Java 差分夹具；真实引擎测试只断言非空行/落库。该缺口不在本计划内伪造 Golden，须在独立 OCR 测试计划中补规则提取、模板选择、消息序列化三类夹具；完成前不得对外宣称 OCR 逐字段对齐。
- 核对 `P-37/P-38/P-17` 等阶段边界仍准确；不得把未实现功能写成已对齐。

- [ ] **Step 2: 更新规格**

- `05-javacompat.md`：记录 `(*ANY)`、Java 六类终止符与 VT/FF 残差 P-83。
- `04-ocr-pipeline.md`：记录内部模板/DB 异常返回 HTTP 500/50000，普通识别失败仍 200；OneOCR 空 Appx 结果缓存到进程结束。
- `docs/build-notes.md`：追加本轮命令、测试数、真实引擎门控结果、GUI 冒烟结果。

- [ ] **Step 3: 文档检查**

Run: `rg -n "待 P2 评估|P-11|P-83|P-84|P-46" docs/parity docs/specs docs/build-notes.md`
Expected: 无 P-11 旧状态；新条目存在且状态明确。

- [ ] **Step 4: Commit**

```bash
git add docs/parity/README.md docs/specs/04-ocr-pipeline.md docs/specs/05-javacompat.md docs/build-notes.md docs/reviews/2026-12-25-parity-audit.md
git commit -m "docs: record parity remediation and remaining risks"
```

---

### Task 17: 全量回归与验收

**Files:**
- Modify: 仅在本任务发现问题时修改对应实现/测试
- Test: 全部

**Interfaces:**
- Consumes: 前述全部任务。
- Produces: 一份可交付的验证记录；无残留进程、无源项目写入、无未登记新差异。

- [ ] **Step 1: 格式与静态检查**

Run: `cargo fmt --all --check`
Expected: exit 0。

Run: `cargo clippy --workspace --all-targets -- -D warnings`
Expected: exit 0。

- [ ] **Step 2: 全量测试**

Run: `cargo test --workspace --no-fail-fast`
Expected: 0 failed；记录 passed/ignored 数量。

- [ ] **Step 3: 真实门控测试（本机可用时）**

Run:
```bash
OL_PADDLE_MODEL_DIR="E:/projects/opti-label/data/paddleocr/models" \
OL_ONEOCR_DIR="E:/projects/opti-label/data" \
OL_OCR_TEST_IMAGE="E:/projects/opti-label/src/test/resources/images/1.jpg" \
cargo test -p ol-ocr --test real_engine_flow -- --ignored --nocapture
```
Expected: 4 passed（无资源时记录跳过原因；真实打印机无硬件仍不执行）。

- [ ] **Step 4: GUI 冒烟**

在 `%TEMP%/ol-app-smoke-<pid>` 独立目录启动 `target/debug/ol-app.exe`：
- 加载页先显示，启动期间窗口可响应；
- 许可证/登录页标题栏倒计时（试用/临期）可见；
- 登录页初始焦点、登出清空用户名；
- 关闭行为弹窗/退出确认文案与按钮顺序正确；
- 退出后无残留 `ol-app`，数据库下次可正常打开。

- [ ] **Step 5: 校验工作区**

Run: `git -C E:\projects\opti-label status --porcelain`
Expected: 与审计前一致（仅既有 ` M pom.xml`）。

Run: `git status --short`
Expected: 仅本计划/本任务预期文件；无 `.superpowers` 临时工作区入库。

- [ ] **Step 6: Commit**

```bash
git add -A
git commit -m "test: verify parity remediation"
```

---

## 执行顺序与依赖

1. Task 1–3 可与 Phase B 并行；Task 2 的 Golden 生成会写仓库，执行时独占 fixture 目录。
2. Task 4、5、7、9–13 相互独立；Task 6 必须先于 Task 8（两者都改 `run_migrations`）。
3. Task 14/15 依赖所有代码修改完成；Task 16 依赖 Task 1–15；Task 17 最后。
4. 每个任务完成后由独立审查者对照本任务 Files/Interfaces/Review Focus 检查；发现新差异先登记 parity 再继续。
