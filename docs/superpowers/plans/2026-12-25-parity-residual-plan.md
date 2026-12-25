# Parity 残留收尾 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development（推荐）或 superpowers:executing-plans 逐任务执行。每任务：失败测试 → 实现 → 通过 → 独立审查 → 提交。

**Goal:** 关闭最终审查遗留的 P-99（OCR 日志审计人恒为 `system`）、P-87（`@date` 使用启动时固定时区）与 P-54 用户签收，为 P3b–P5 清掉已知语义债务。

**Architecture:** 只改 OCR 运行时依赖注入与文档：`AppContext` 持有可更新的会话审计人 `Arc<RwLock<String>>`，`OcrDependencies` 改为读取动态 actor 与时区 provider；不重构识别算法。P-54 按用户 2026-12-25 决策保持 `0.0.0.0` 无鉴权并在 parity 标记签收。

**Tech Stack:** Rust 2024（`rustc 1.101`）、`ol-ocr`/`ol-app`/`ol-core`、`chrono`、`tracing`。

**Spec:** `docs/parity/README.md`、`docs/specs/02-ui-data-contracts.md`、`docs/specs/04-ocr-pipeline.md`、`docs/reviews/2026-12-25-parity-audit.md`；Java 源 `E:\projects\opti-label` 只读。

## Global Constraints

- 只写仓库与 `%TEMP%`；Java 源只读。
- 库代码禁止 `unwrap()/expect()/panic!`（测试除外）；错误统一 `AppError`。
- 中文注释；每个形参有说明；注释不引用外部文档章节号。
- TDD；每任务后 `cargo fmt --all`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`；Conventional Commits；禁止 `Co-Authored-By`。
- 构建环境：`PATH="$TEMP/optilabel-tools/cmake/bin:$TEMP/optilabel-tools/nasm:$PATH"`、`PERL="$TEMP/optilabel-tools/strawberry/perl/bin/perl.exe"`、`LIBCLANG_PATH="$TEMP/optilabel-tools/libclang/clang/native"`。
- 不新增 `unsafe`；不修改 P3b/P3c/P4/P5 功能范围。

## Review Focus

1. 登录/登出/到期后 OCR 日志 `created_by`/`updated_by` 随当前用户变化，未登录回退 `system`（Task 2）。
2. 跨 DST/系统时区变化的 `@date` epoch 换算使用识别时系统偏移，而非进程启动偏移（Task 3）。
3. P-54 签收不改变运行行为，仅台账状态（Task 1）。

---

### Task 1: P-54 用户签收登记

**Files:**
- Modify: `docs/parity/README.md`（P-54 行）
- Modify: `docs/reviews/2026-12-25-parity-audit.md`（处置节）
- Test: 文档检索

**Interfaces:** 无代码接口。

- [ ] **Step 1: 更新 P-54 状态**

将 P-54 状态改为「已签收（用户决策 2026-12-25：保持与源项目同构的 `0.0.0.0` 无鉴权；回环/token 作为后续可选加固）」，描述保留安全暴露事实，不声称已修复。审计处置节同步该签收。

- [ ] **Step 2: 文档检查**

Run: `rg -n "P-54|0\\.0\\.0\\.0" docs/parity/README.md docs/reviews/2026-12-25-parity-audit.md`
Expected: P-54 状态为已签收，未出现“待 P6 签收”旧状态。

- [ ] **Step 3: Commit**

```bash
git add docs/parity/README.md docs/reviews/2026-12-25-parity-audit.md
git commit -m "docs: record user sign-off for ocr http exposure"
```

---

### Task 2: P-99 OCR 日志动态审计人

**Files:**
- Modify: `crates/ol-app/src/context.rs`（`AppContext` 定义）
- Modify: `crates/ol-app/src/ocr_services.rs`
- Modify: `crates/ol-app/src/pages/mod.rs`、`shell.rs`
- Modify: `crates/ol-ocr/src/pipeline.rs`（含测试）
- Modify: `docs/parity/README.md`（P-99 状态）、`docs/build-notes.md`
- Test: `crates/ol-ocr/src/pipeline.rs` 内联测试、`crates/ol-app` 现有测试

**Interfaces:**
- `AppContext` 新增 `pub ocr_actor: Arc<RwLock<String>>`，构造为 `"system"`；`login_succeeded` 写入用户名，`clear_session_state` 恢复 `"system"`。
- `OcrDependencies.actor: Arc<dyn Fn() -> String + Send + Sync>`；`persist_record` 在落库时调用 `(self.deps.actor)()`，传给 `OcrLogStore::insert`。
- `build_ocr_services` 用 `Arc::clone(&context.ocr_actor)` 构造闭包；未设置/锁中毒回退 `SYSTEM_ACTOR`。
- 登录、登出、授权到期、退出均反映到后续 OCR 日志；不改变识别结果/事件/WS。

- [ ] **Step 1: 写失败测试**

在 `pipeline.rs` 测试模块增加（复用现有 harness，只替换 actor）：
```rust
#[test]
fn should_use_dynamic_actor_for_ocr_log() {
    let actor = Arc::new(RwLock::new("alice".to_owned()));
    let state = Arc::clone(&actor);
    let mut deps = harness_dependencies_for_actor(Arc::new(move || {
        state.read().map(|v| v.clone()).unwrap_or_else(|_| "system".to_owned())
    }));
    deps.actor = Arc::new(move || actor.read().map(|v| v.clone()).unwrap_or_else(|_| "system".to_owned()));
    let pipeline = OcrPipeline::new(deps);
    let result = pipeline.recognize_blocking(Some("C:/img.png".to_owned()));
    // 断言 logs 收到的 actor 为 alice；随后将共享状态改为 bob，再识别并断言 bob。
    // 具体 fake 断言按现有 harness 的 FakeLogs 记录实现。
}
```
若现有 harness 无 `harness_dependencies_for_actor`，用现有 `harness_with` 构造并替换 `actor` 字段；测试必须断言两次识别分别使用 `alice` 与 `bob`，而不是只看结果。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-ocr should_use_dynamic_actor_for_ocr_log`
Expected: 编译失败/日志 actor 仍为固定值。

- [ ] **Step 3: 实现**

- `AppContext` 增加 `ocr_actor` 字段并在 `build_context_inner` 初始化 `Arc::new(RwLock::new(SYSTEM_ACTOR.to_owned()))`；导入 `ol_core::model::SYSTEM_ACTOR`。
- `pages::login_succeeded` 在设置会话后写入 `ocr_actor = user.username`；`shell::clear_session_state` 写回 `SYSTEM_ACTOR`；`shutdown` 可保持清理但不要引入锁顺序问题。
- `OcrDependencies.actor` 类型改为 `Arc<dyn Fn() -> String + Send + Sync>`；`persist_record` 取一次 actor 并用于 insert；所有测试构造改为闭包。
- `build_ocr_services` 用 `Arc::clone(&context.ocr_actor)` 构造 actor 闭包（`RwLock` 读失败回退 `SYSTEM_ACTOR`）。
- 更新 P-99 状态为「已修复（2026-12-25）：OCR 管线读取当前会话审计人；未登录回退 system」，在 build-notes 记录验证。

- [ ] **Step 4: 运行测试**

Run: `cargo test -p ol-ocr should_use_dynamic_actor_for_ocr_log`
Run: `cargo test --workspace`
Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/ol-app/src/context.rs crates/ol-app/src/ocr_services.rs crates/ol-app/src/pages/mod.rs crates/ol-app/src/shell.rs crates/ol-ocr/src/pipeline.rs docs/parity/README.md docs/build-notes.md
git commit -m "fix(ocr): use current session actor for ocr log audit"
```

---

### Task 3: P-87 `@date` 使用识别时系统时区

**Files:**
- Modify: `crates/ol-ocr/src/pipeline.rs`（`OcrDependencies.tz` 改为 provider；`match_templates` 取当前时区）
- Modify: `crates/ol-app/src/ocr_services.rs`（构造 provider）
- Modify: `docs/parity/README.md`（P-87 状态）、`docs/build-notes.md`
- Test: `crates/ol-ocr/src/pipeline.rs` 内联测试（至少验证 provider 在每次识别时调用）

**Interfaces:**
- `OcrDependencies.tz: Arc<dyn Fn() -> JavaTz + Send + Sync>`；`match_templates` 在调用 `pick_best_template` 前执行 `let tz = (self.deps.tz)();`，后续 `escape`/日期换算使用该值。
- `build_ocr_services` 注入 `Arc::new(|| JavaTz { offset_seconds: chrono::Local::now().offset().local_minus_utc() })`（需要 `chrono::Offset` 语义与现有构造一致）。
- 测试：构造带可变时区 provider 的 harness，识别/匹配两次并断言每次读取的是当前 provider 值（例如 `+8h` 后 `-5h`）；不依赖真实系统时区。

- [ ] **Step 1: 写失败测试**

在 `pipeline.rs` 测试中构造 `tz` provider 返回 `+8h`，运行一次匹配；将共享状态改为 `-5h`，再运行一次；断言两次传给日期规则/结果的 epoch 格式化分别按 `+8h`、`-5h` 换算。若现有测试 harness 可直接构造 `OcrDependencies`，使用 `harness_with` 替换 `tz`。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-ocr should_use_current_timezone_provider`
Expected: 编译失败（`tz` 仍为值类型）或第二次仍使用旧偏移。

- [ ] **Step 3: 实现**

- `OcrDependencies.tz` 改为 `Arc<dyn Fn() -> JavaTz + Send + Sync>`；`match_templates` 取当前 `tz` 并传给 `pick_best_template`。
- `build_ocr_services` 的 `tz` 改为闭包，每次调用读取 `chrono::Local::now().offset().local_minus_utc()`。
- 更新所有测试构造（`pipeline.rs` 两处等）为 `Arc::new(|| JavaTz { ... })`；不改变 `JavaTz` 结构。
- P-87 状态改为「已修复（2026-12-25）：每次识别读取系统当前偏移；跨 DST 生效」，build-notes 记录。

- [ ] **Step 4: 运行测试**

Run: `cargo test -p ol-ocr should_use_current_timezone_provider`
Run: `cargo test --workspace`
Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/ol-ocr/src/pipeline.rs crates/ol-app/src/ocr_services.rs docs/parity/README.md docs/build-notes.md
git commit -m "fix(ocr): read current timezone for date directives"
```

---

## 执行顺序

Task 1 可独立先做；Task 2 与 Task 3 都修改 `OcrDependencies`，按顺序执行（Task 2 后 Task 3），每任务独立审查。
