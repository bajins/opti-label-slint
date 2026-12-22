# P1 配置域 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 在 P0 地基之上交付完整可用的配置域：`ol-core` 配置数据层与服务层（标签模板/规则/供应商/供应商物料/目标字段、用户管理、数据库元数据查询、系统配置扩展、Excel 导入与模板导出），`ol-app` UI 基础设施（主题令牌补齐、自建控件、弹窗栈、Toast、可搜索下拉、分页表格、异步后台任务执行器），以及 7 个业务页（供应商管理、供应商物料、目标字段、标签模板列表+详情状态机、用户管理、数据库查询、系统配置 5 卡片）、会话域权限/页面缓存、导航拼音搜索与从图生成入口占位边界。

**Architecture:** `ol-core` 保持纯逻辑与数据层，不依赖 Slint；新增 `paging`（分页 DTO）、`excel`（calamine 读 + rust_xlsxwriter 写）、`model::label`（配置域实体）与 `db::repo_*` / `service::*`。`ol-app` 以 Slint 声明式 UI + Rust 视图模型为主：页面状态放 Rust（纯逻辑可单测），Slint 通过 `export global` 页面状态单例读写属性与回调；`Shell` 作为页面宿主与弹窗/Toast 最上层 overlay；数据库/文件/BCrypt 操作经 `TaskRunner` 投递到 tokio 阻塞线程池，结果队列由根 `AppWindow` 的 30ms Timer 驱动 `poll_tasks()` 批量取出；会话以 `SessionEpoch` 代际号隔离跨会话残留任务；`AppContext` 注入 `FolderWatchPort`/`PrinterLister` 端口（P1 默认空/不可用实现，P2/P3a 替换）。P0 已交付的启动流、管理员修复、日志、单实例、关闭行为与权限守卫保持不动，P1 仅在其上扩展（`AppContext`、`StartupController`、`ShellState`、`nav`、`SystemConfigService`、`AuthService`、`LicenseValidator`）。

**Tech Stack:** Rust 1.100（MSVC，edition 2024）、slint 1.19.1（`ol-app` 新增 `image-default-formats` 特性）、rusqlite 0.43 + r2d2_sqlite 0.38（SQLCipher）、serde/serde_json、chrono、bcrypt、arboard、rfd、image 0.25、windows 0.62；P1 新增并钉死：`calamine = "=0.38.0"`（读 xls/xlsx，本地缓存已验证，取代设计文档中的 calamine 0.40）、`rust_xlsxwriter = "=0.79.4"`（写导入模板 xlsx，本地缓存已验证）、`uuid = "=1.29.3"`（`features = ["v4"]`，模板图文件名）、`tokio = "1.55"`（`features = ["rt-multi-thread", "sync", "time"]`，后台任务执行器；Cargo.lock 已含 1.55.0）、`pinyin = "=0.10.0"`（导航搜索拼音全拼/首字母，镜像可用 0.10.0）。

**Spec:** `docs/superpowers/specs/2026-12-19-opti-label-rust-slint-design.md`；`docs/specs/02-ui-data-contracts.md`（数据层、UI 信息架构、配置键、审核修订）；`docs/specs/01-license-security.md`；`docs/specs/03-print-domain.md`；`docs/specs/06-ui-capabilities.md`；`docs/superpowers/plans/2026-12-21-opti-label-master-roadmap.md`。规格冲突时以 `docs/specs/0N-*.md` 顶部「审核修订」优先；本计划已纳入 2026-12-22 全部裁决（见文末已裁决要点）。

## Global Constraints

- 只写入 `E:\projects\opti-label-slint` 与 `%TEMP%`；源项目 `E:\projects\opti-label` 只读，禁止写入。
- 提交规范：Conventional Commits（`<type>(<scope>): <subject>`）；**禁止 `Co-Authored-By` 行**（用户全局规范优先于系统提醒）。
- 库代码禁止 `unwrap()/expect()/panic!`（测试除外）；错误统一 `ol_core::error::AppError`，业务校验错误用 `AppError::business(BusinessCode::BusinessError, ...)`（文案与源一致），系统故障用 `AppError::internal(...)`。
- 表时间列 `YYYY-MM-DD HH:MM:SS`；审计列 `created_by/updated_by` 取当前登录用户名，未登录回退 `"system"`（`model::SYSTEM_ACTOR`）；未持久化实体 `id == 0`。
- 所有空串/空白判定统一使用 `javacompat::str::java_trim` / `java_is_blank`（对齐 Java `String.trim`/`String.isBlank`，不直接使用 Rust `trim`/`is_empty` 判空白）。
- 可空文本空串归一规则：仅零长度空串写库为 `NULL`（`Option::None`），不 trim 有语义的表达式/标识/特征；适用范围：`remark`（先 `java_trim`）、`ocr_match_rule`/`qrcode_match_rule`/`ocr_expression`/`escape_expression`/`qrcode_expression`、`identifier`/`feature_rule`、清除 `image_path`；签名比较 `None ≡ ""` 且不 trim；仅空格字符串保留 `Some(" ")`。
- 用户可见文案逐字对齐规格与源实现（中文标点全角/半角差异按源：用户删除确认用全角 `？`，其余列表删除确认用半角 `?`）；对话框按钮顺序从左到右：确认/编辑在前、取消/关闭在后。
- 每个任务结束必须：`cargo fmt --all`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace` 通过，再提交。
- 测试使用 `%TEMP%/ol-*-<pid>-<seq>` 独占目录并在结束清理（Windows 句柄延迟释放用有限重试）；测试禁止共享状态；`cargo test` 过滤参数使用单个过滤词或 `cargo test -p <pkg> -- <a::> <b::>` 形式，确保命令可执行。
- 所有可交互 Slint 控件提供键盘焦点、可见焦点环、`accessible-role`/`accessible-label`，自定义可点击 Rectangle 加 `accessible-action-default`；颜色/字号/圆角只用 `Theme` 令牌。
- 不重复规划 P0 已完成的启动/管理员修复/日志/单实例/关闭行为/权限守卫；P1 需要扩展的现有接口在任务中标注现有函数名。
- 构建 SQLCipher 相关命令前加 `PATH="$TEMP/optilabel-tools/cmake/bin:$TEMP/optilabel-tools/nasm:$PATH" PERL="$TEMP/optilabel-tools/strawberry/perl/bin/perl.exe"`（见 `docs/build-notes.md`）。

## Review Focus

1. **规则集签名全局唯一**：头部双主规则 + 规则四元组字典序排序，含禁用规则、`None` 归一为空串但不 trim、空规则且双主规则为空跳过、编辑排除自身。→ Task 5 测试。
2. **Excel 导入原子性与错误明细**：首 Sheet 表头按列名 strip 后全等匹配（列序无关、重复列名取首列、缺列短路 `表头缺少列: xxx`）、启用列宽松解析、两端 `BLANK_CHARS` 清洗（值中间空白保留）、长数字不出现科学计数法、全部行错误按行号聚合、任一错误整体不写入；供应商物料同 pair 不同 mtrlCode（库内/批内）行级错误阻止整批。→ Task 3/4 测试。
3. **服务层校验与保护文案**：模板编码/规则目标字段/关联供应商/供应商/物料/字段唯一性；用户不能禁用/删除自己、不能禁用/删除最后一个启用 ADMIN；字段被规则引用禁止删除；供应商删除预检模板/物料引用。→ Task 4/5/6 测试。
4. **异步不阻塞 UI 线程**：BCrypt（登录、用户创建/更新）、SQLite 查询/写入、Excel 文件读写与模板导出、系统配置读写/预检均在 tokio 阻塞线程池执行；根 `AppWindow` 30ms Timer 恒驱动轮询；会话切换后旧任务结果丢弃。→ Task 9 测试与 Task 13–20 接线。
5. **分页表格状态机**：服务端分页/排序/页大小切换清空选中、表头三态全选、每次重载清空选中、当前页删空且非首页自动回退重查（页码减一）、页码输入 1-based 解析。→ Task 11 测试。
6. **弹窗/焦点/无障碍契约**：模态遮罩、按钮顺序、Esc/Enter 默认语义、危险确认取消为默认且初始焦点、查看↔编辑按钮文案与 Enter 行为、弹窗栈 LIFO、ImagePreview 仅头部关闭按钮。→ Task 10 测试与各页对话框。
7. **缓存与存储安全**：模板启用池缓存读写、save/delete 主动失效；模板图 `{root}/{code}/{uuid}{ext小写}` 显式词法路径归一化防遍历；`.dbpass` 等 P0 逻辑不回归；会话结束全部状态清理。→ Task 5/12 测试。
8. **占位边界清晰**：从图生成工作台（P5）、文件夹监控（P2）、打印机枚举（P3a）通过端口/占位显式隔离并登记 parity，不伪装成已完成能力。→ Task 10/12/20/21。

---

### Task 1: 分页模型、配置域实体与仓储

**Files:**
- Create: `crates/ol-core/src/paging.rs`、`crates/ol-core/src/model/label.rs`、`crates/ol-core/src/db/repo_ocr_label_sup.rs`、`crates/ol-core/src/db/repo_ocr_label_sup_mtrl.rs`、`crates/ol-core/src/db/repo_ocr_label_field.rs`、`crates/ol-core/src/db/repo_ocr_label_tpl.rs`、`crates/ol-core/src/db/repo_printer_tpl.rs`
- Modify: `crates/ol-core/src/lib.rs`、`crates/ol-core/src/model.rs`、`crates/ol-core/src/db/mod.rs`、`crates/ol-core/src/db/repo_users.rs`、`crates/ol-app/src/shell.rs`（仅更新既有测试的 `User` 字面量补齐 `remark/created_by/updated_by`，避免工作区编译失败）
- Test: 上述各文件内 `#[cfg(test)]`；`crates/ol-core/src/model.rs` 与 `crates/ol-app/src/shell.rs` 既有测试更新

**Interfaces:**
- Consumes: P0 `db::{DbError, classify_sqlite, now_timestamp, DbPool}`、`model::{Role, User}`、`javacompat::str::{java_trim, java_is_blank}`。
- Produces（`ol_core::paging`）：
  - `pub const DEFAULT_PAGE_SIZE: u32 = 20; pub const PAGE_SIZE_OPTIONS: [u32; 4] = [10, 20, 50, 100];`
  - `pub struct SortSpec { pub key: String, pub ascending: bool }`
  - `pub struct PageQuery { pub page_index: u32, pub page_size: u32, pub sort: Option<SortSpec>, pub filters: BTreeMap<String, String> }`；`impl Default`（0/20/None/空）；`pub fn new(page_index: u32, page_size: u32, sort: Option<SortSpec>, filters: BTreeMap<String, String>) -> Self`；`pub fn with_filters(self, filters: BTreeMap<String, String>) -> Self`；`pub fn filter_string(&self, key: &str) -> Option<&str>`（`java_trim` 后非 `java_is_blank` 才返回）。
  - `pub struct PageResult<T> { pub content: Vec<T>, pub total_elements: i64, pub total_pages: u32, pub page_index: u32, pub page_size: u32 }`；`pub fn empty(page_index: u32, page_size: u32) -> Self`；`pub fn from_content(content: Vec<T>, total_elements: i64, page_index: u32, page_size: u32) -> Self`（`total_pages = max(ceil(total/size), 1)`；`page_size == 0` 按 20）。
- Produces（`ol_core::model`）：
  - `pub const SYSTEM_ACTOR: &str = "system";`
  - `pub fn normalize_empty_text(value: &str) -> Option<String>`（零长度 → `None`，其余原样不 trim）；`pub fn normalize_trimmed_text(value: &str) -> Option<String>`（`java_trim` 后零长度 → `None`）。
  - `pub enum OcrEngineType { RustPaddleOcr, OneOcr }`：`ALL`、`as_key()`（`"RUSTPADDLEOCR"`/`"ONEOCR"`，存枚举名）、`from_key(Option<&str>) -> Self`（trim + ASCII 大写，空/非法回退 `OneOcr`）、`display_name()`（`"PaddleOCR"`/`"OneOCR"`）、`supported_tiers()`、`default_tier()`；`Default = OneOcr`。
  - `pub enum ModelTier { V6Tiny, V6Small, V6Medium, SnippingTool, Photos }`：`ALL: [ModelTier; 5]`、`as_key()` 返回枚举名 `"V6_TINY"`/`"V6_SMALL"`/`"V6_MEDIUM"`/`"SNIPPINGTOOL"`/`"PHOTOS"`（不是显示名）、`from_key(Option<&str>) -> Self`（空/非法回退 `V6Small`）、`display_name()`（`"V6_TINY（轻量）"`、`"V6_SMALL（平衡）"`、`"V6_MEDIUM（精准）"`、`"SnippingTool"`、`"Photos"`）、`oneocr_dir_name() -> Option<&'static str>`（`Some("SnippingTool")`/`Some("Photos")`/`None`）；`Default = V6Small`。
  - `User` 新增字段：`pub remark: Option<String>`、`pub created_by: String`、`pub updated_by: String`；`User` 既有手写 `Debug` 实现同步输出新字段并继续以 `<redacted>` 脱敏 `password_hash`。
  - `pub struct PrinterTplOption { pub id: i64, pub name: String }`
  - `pub mod label; pub use label::*;`，实体字段（`id == 0` 表示未持久化；布尔列 `bool`；可空列 `Option`）：
    - `OcrLabelField { id, field_code, field_name, enabled, remark, created_by, created_at, updated_by, updated_at }`
    - `OcrLabelSup { id, code, name, enabled, remark, created_by, created_at, updated_by, updated_at }`
    - `OcrLabelSupListItem { sup: OcrLabelSup, template_count: i64 }`
    - `OcrLabelSupMtrl { id, sup_id, sup_code, sup_name, sup_mtrl_code, mtrl_code, remark, created_by, created_at, updated_by, updated_at }`
    - `OcrLabelTplRule { id, template_id, target_field, ocr_expression: Option<String>, escape_expression: Option<String>, qrcode_expression: Option<String>, enabled, remark, created_by, created_at, updated_by, updated_at }`
    - `OcrLabelTplSup { id, template_id, sup_id, priority: Option<i32>, identifier: Option<String>, feature_rule: Option<String>, sup: Option<OcrLabelSup>, remark, created_by, created_at, updated_by, updated_at }`
    - `OcrLabelTpl { id, code, name, image_path: Option<String>, priority: i32, enabled, ocr_match_rule: Option<String>, qrcode_match_rule: Option<String>, qrcode_content_sanitize: Option<bool>, remark, created_by, created_at, updated_by, updated_at, rules: Vec<OcrLabelTplRule>, sups: Vec<OcrLabelTplSup> }`
    - `OcrLabelTplListItem { tpl: OcrLabelTpl, rule_count: i64, sup_count: i64 }`
- Produces（仓储，均 `pub struct XxxRepo<'a>(pub &'a Connection);`，所有方法返回 `Result<_, DbError>`；SQL 排序白名单：非法 key 回退默认 `updated_at DESC`，同值追加 `id DESC` 稳定次序；默认 `page_size = 20`；空切片/空 IN 返回默认值 `Ok(Vec::new())`/`Ok(0)`/`Ok(())`；JOIN 排序列仅允许限定别名如 `sup.code`/`sup.name`；排序白名单均包含 `remark`、`created_by`、`updated_by`（除特别注明））：
  - `OcrLabelSupRepo`：`find_by_id(&self, id: i64) -> Result<Option<OcrLabelSup>, DbError>`；`find_by_code(&self, code: &str) -> Result<Option<OcrLabelSup>, DbError>`；`find_by_code_in(&self, codes: &BTreeSet<String>) -> Result<Vec<OcrLabelSup>, DbError>`；`find_all(&self) -> Result<Vec<OcrLabelSup>, DbError>`；`find_enabled_ordered_by_code(&self) -> Result<Vec<OcrLabelSup>, DbError>`；`page(&self, query: &PageQuery) -> Result<PageResult<OcrLabelSupListItem>, DbError>`（`keyword` 过滤 `LOWER(code) LIKE %kw% OR LOWER(name) LIKE %kw%`，绑定前 keyword 小写；`template_count` 子查询；可排序 `code/name/enabled/remark/created_by/created_at/updated_by/updated_at`）；`insert(&self, sup: &OcrLabelSup, actor: &str) -> Result<i64, DbError>`；`update(&self, sup: &OcrLabelSup, actor: &str) -> Result<(), DbError>`；`delete_by_ids(&self, ids: &[i64]) -> Result<usize, DbError>`；`count_template_links(&self, sup_ids: &[i64]) -> Result<i64, DbError>`；`count_material_links(&self, sup_ids: &[i64]) -> Result<i64, DbError>`。
  - `OcrLabelSupMtrlRepo`（所有查询统一 `FROM ocr_label_sup_mtrl m LEFT JOIN ocr_label_sup s ON s.id = m.sup_id`，选择/筛选/排序列全部限定别名：默认排序 `m.updated_at DESC, m.id DESC`，`m.remark`/`m.created_by`/`m.created_at`/`m.updated_by`/`m.updated_at`/`m.sup_mtrl_code`/`m.mtrl_code`；关联排序 `s.code`/`s.name`；`keyword` 过滤 `s.code/s.name/m.sup_mtrl_code/m.mtrl_code`）：`find_by_id(&self, id: i64) -> Result<Option<OcrLabelSupMtrl>, DbError>`（必须 JOIN 填充 `sup_code/sup_name`）；`find_by_sup_and_code(&self, sup_id: i64, sup_mtrl_code: &str) -> Result<Option<OcrLabelSupMtrl>, DbError>`（JOIN 填充）；`find_by_sup_codes_and_sup_mtrl_code(&self, sup_codes: &BTreeSet<String>, sup_mtrl_code: &str) -> Result<Vec<OcrLabelSupMtrl>, DbError>`（JOIN 填充 `sup_code/sup_name`）；`page(&self, query: &PageQuery) -> Result<PageResult<OcrLabelSupMtrl>, DbError>`（可排序 `s.code`/`s.name`/`m.sup_mtrl_code`/`m.mtrl_code`/`m.remark`/`m.created_by`/`m.created_at`/`m.updated_by`/`m.updated_at`）；`insert(&self, mtrl: &OcrLabelSupMtrl, actor: &str) -> Result<i64, DbError>`；`update(&self, mtrl: &OcrLabelSupMtrl, actor: &str) -> Result<(), DbError>`；`delete_by_ids(&self, ids: &[i64]) -> Result<usize, DbError>`。
  - `OcrLabelFieldRepo`：`find_by_id(&self, id: i64) -> Result<Option<OcrLabelField>, DbError>`；`find_by_field_code(&self, field_code: &str) -> Result<Option<OcrLabelField>, DbError>`；`find_all_ordered_by_field_code(&self) -> Result<Vec<OcrLabelField>, DbError>`；`find_enabled_ordered_by_field_code(&self) -> Result<Vec<OcrLabelField>, DbError>`；`find_by_ids(&self, ids: &[i64]) -> Result<Vec<OcrLabelField>, DbError>`；`page(&self, query: &PageQuery) -> Result<PageResult<OcrLabelField>, DbError>`（忽略 filters；可排序 `field_code/field_name/enabled/remark/created_by/created_at/updated_by/updated_at`）；`insert(&self, field: &OcrLabelField, actor: &str) -> Result<i64, DbError>`；`update(&self, field: &OcrLabelField, actor: &str) -> Result<(), DbError>`；`delete_by_ids(&self, ids: &[i64]) -> Result<usize, DbError>`。
  - `OcrLabelTplRepo`：`find_by_id(&self, id: i64) -> Result<Option<OcrLabelTpl>, DbError>`；`find_by_code(&self, code: &str) -> Result<Option<OcrLabelTpl>, DbError>`；`find_detail_by_id(&self, id: i64) -> Result<Option<OcrLabelTpl>, DbError>`；`find_detail_by_code(&self, code: &str) -> Result<Option<OcrLabelTpl>, DbError>`（rules 按 id ASC、sups 按 id ASC 并填充 `sup`）；`find_all_with_rules(&self) -> Result<Vec<OcrLabelTpl>, DbError>`（含禁用，rules 按 id ASC）；`find_enabled_with_rules_and_sups(&self) -> Result<Vec<OcrLabelTpl>, DbError>`（`enabled=1 ORDER BY priority ASC, id ASC`；rules/sups 按 id ASC，不按 enabled 过滤）；`page(&self, query: &PageQuery) -> Result<PageResult<OcrLabelTplListItem>, DbError>`（`rule_count/sup_count` 子查询；可排序 `code/name/priority/enabled/remark/created_by/created_at/updated_by/updated_at`）；`insert(&self, tpl: &OcrLabelTpl, actor: &str) -> Result<i64, DbError>`；`update(&self, tpl: &OcrLabelTpl, actor: &str) -> Result<(), DbError>`（不改子表）；`sync_rules(&self, template_id: i64, rules: &[OcrLabelTplRule], actor: &str) -> Result<(), DbError>`；`sync_sups(&self, template_id: i64, sups: &[OcrLabelTplSup], actor: &str) -> Result<(), DbError>`；`delete_by_ids(&self, ids: &[i64]) -> Result<usize, DbError>`；`count_rule_refs(&self, field_codes: &[String]) -> Result<i64, DbError>`（所有模板全部规则计数）。
    - `sync_rules` 语义：按 `(template_id, target_field)` 同步——已存在保留原 `id/created_at/created_by`，更新其他业务列与 `updated_by/updated_at`；新增 INSERT；输入中缺失的旧行 DELETE。
    - `sync_sups` 语义：按 `(template_id, sup_id)` 同步——已存在保留原 `id/created_at/created_by`；新增 INSERT；缺失 DELETE。
  - `PrinterTplRepo`：`list_options(&self) -> Result<Vec<PrinterTplOption>, DbError>`（`ORDER BY id ASC`）。
  - `UserRepo` 扩展：`page(&self, query: &PageQuery) -> Result<PageResult<User>, DbError>`（可排序 `username/role/enabled/remark/created_by/created_at/updated_by/updated_at`）；`insert_with_remark(&self, username: &str, password_hash: &str, role: Role, remark: Option<&str>, actor: &str) -> Result<i64, DbError>`；`update_profile(&self, id: i64, username: &str, password_hash: Option<&str>, enabled: bool, remark: Option<&str>, actor: &str) -> Result<(), DbError>`；`delete_by_ids(&self, ids: &[i64]) -> Result<usize, DbError>`；`find_by_role(&self, role: Role) -> Result<Vec<User>, DbError>`；既有方法签名与返回类型不变，查询继续读取新审计列。

- [ ] **Step 1: 写失败测试**

- `paging.rs`：`should_default_page_query_and_filter_string`（默认 0/20/None/空；`" kw "` → `Some("kw")`；空白/缺失 → `None`；`with_filters` 保留其余字段）；`should_compute_page_result_totals`（`total=0` → `total_pages=1`；`total=41,size=20` → 3；`empty` 内容为空且 `page_index/page_size` 保留）。
  - `model.rs`：`should_normalize_empty_and_trimmed_text`（`""→None`、`" "→Some(" ")`、`normalize_trimmed_text("  ")→None`、`normalize_trimmed_text(" a ")→Some("a")`、全角空格 trim 不被 `java_trim` 去除→保留）；`should_parse_ocr_engine_and_model_tier_keys_with_defaults`（`from_key(None/Some("")/Some("bad"))` → `OneOcr`/`V6Small`；`"oneocr"`/`" v6_small "` 可识别；`ModelTier::ALL` 五个值 `as_key`/`from_key` 往返一致且 `as_key` 为 `V6_TINY/V6_SMALL/V6_MEDIUM/SNIPPINGTOOL/PHOTOS`；`OcrEngineType` 两个值 `as_key`/`from_key` 往返一致；显示名逐字；`OneOcr.supported_tiers() == [SnippingTool, Photos]`、`RustPaddleOcr.default_tier() == V6Small`、`SnippingTool.oneocr_dir_name() == Some("SnippingTool")`）；更新 `should_redact_password_hash_in_user_debug_output` 补齐 `remark/created_by/updated_by` 字段且仍不含密码哈希。
- `repo_ocr_label_sup.rs`：`should_page_suppliers_with_keyword_default_order_and_template_count`（关键字大小写忽略匹配 code/name；默认 `updated_at DESC` 且同时间 `id DESC`；排序 `remark`/`code ASC`；第二页；`template_count` 正确）；`should_save_update_and_delete_supplier_with_actor_audit`（insert 后 `created_by/updated_by == actor`；update 改 `updated_by`；重复 code 返回唯一约束错误；空 ids 删除返回 0）；`should_count_template_and_material_links`（空 ids 返回 0；关联后计数正确）。
- `repo_ocr_label_sup_mtrl.rs`：`should_page_sup_materials_with_sup_join_keyword_and_sort`（关键字命中供应商编码/名称/两级物料编码；返回行 `sup_code/sup_name` 非空；默认 `m.updated_at DESC, m.id DESC`；排序 `s.name`、`m.remark`、`m.created_by`、`m.updated_at` 均生效；同 `updated_at` 按 `m.id DESC`）；`should_find_by_id_find_by_sup_and_code_and_by_sup_codes`（三个查询均 JOIN 填充 `sup_code/sup_name`；空 `sup_codes` 返回空）。
- `repo_ocr_label_field.rs`：`should_page_fields_ignoring_filters_and_order_by_field_code`（带 `filters` 不生效；`find_all_ordered_by_field_code` 含禁用；`find_enabled_ordered_by_field_code` 仅启用；`find_by_id`/`find_by_ids` 空 ids 返回空）。
- `repo_ocr_label_tpl.rs`：`should_load_template_detail_with_ordered_children_and_sup`（rules/sups 按 id ASC、`sup` 已填充；不存在返回 `None`）；`should_list_enabled_templates_by_priority_with_children`（禁用模板不出现；禁用规则仍随模板返回；子表均按 id ASC，含 priority 同值按 id ASC；每个关联记录 `sups[i].sup.is_some()` 且内容正确）；`should_page_templates_with_rule_and_sup_counts`；`should_sync_children_preserving_ids_and_delete_cascade`（先保存含 2 规则/2 关联的模板；再次 sync 修改 1 条、删除 1 条、新增 1 条 → 保留行 `id/created_at/created_by` 不变且 `updated_by/updated_at` 更新，删除行消失，新增行新 id；输入顺序不同不影响匹配；删除模板后子表为 0）；`should_count_rule_references_across_templates`（空 codes 返回 0）。
- `repo_printer_tpl.rs`：`should_list_printer_template_options`。
- `repo_users.rs`：`should_page_users_with_new_audit_fields`（返回 `remark/created_by/updated_by`；默认 `updated_at DESC`；排序 `remark`；`update_profile` 的 `password_hash=None` 保留原哈希并保留 `created_at/created_by`；`delete_by_ids` 空返回 0；`find_by_role`）。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-core paging:: && cargo test -p ol-core model:: && cargo test -p ol-core db::repo_ocr_label_ && cargo test -p ol-core db::repo_printer_tpl && cargo test -p ol-core db::repo_users` → FAIL（模块/方法不存在或 `User` 字段缺失）。

- [ ] **Step 3: 实现**

按 Interfaces 实现；仓储 SQL 使用参数绑定与白名单排序（`ORDER BY <列表达式> <ASC|DESC>, <主表别名>.id DESC`，单表用 `id`，`OcrLabelSupMtrlRepo` 全查询统一别名 `m`/`s` 且不写未限定列）；分页 `LIMIT ? OFFSET ?` + 独立 `COUNT(*)`；`page_size == 0` 归一为 20；`keyword` 绑定前 `to_ascii_lowercase()`（SQLite `LOWER()` 仅 ASCII 折叠，见 parity）。`sync_rules`/`sync_sups` 在同一连接上读取现有行按唯一键建立索引，逐条 UPDATE/INSERT，再 DELETE 不在输入集合中的旧行（`created_at/created_by` 不写覆盖；UPDATE 只更新业务列、`remark`、`updated_by`、`updated_at`）。既有 `UserRepo::insert` 保持 `'system'` 审计与 `enabled=1`，`update_login_time/set_enabled` 继续使用 `'system'`。`find_enabled_with_rules_and_sups` 与全部 `OcrLabelSupMtrlRepo` 查询必须 JOIN 填充关联对象/字段。

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-core paging:: && cargo test -p ol-core model:: && cargo test -p ol-core db::repo_ocr_label_ && cargo test -p ol-core db::repo_printer_tpl && cargo test -p ol-core db::repo_users && cargo test --workspace` → PASS。
提交：`feat(core): add paging model and config domain repositories`

---

### Task 2: 系统配置服务扩展与 OCR 引擎枚举

**Files:**
- Modify: `crates/ol-core/src/service/system_config.rs`、`crates/ol-core/src/db/repo_system_config.rs`
- Test: `crates/ol-core/src/service/system_config.rs` 内 `#[cfg(test)]`

**Interfaces:**
- Consumes: Task 1 `model::{OcrEngineType, ModelTier}`、`javacompat::str::{java_trim, java_is_blank}`、P0 `SystemConfigService::{new, get, set, get_close_action, set_close_action}`、`SystemConfigRepo`。
- Produces（`SystemConfigRepo`）：`set_optional(&self, key: &str, value: Option<&str>) -> Result<(), DbError>`（`None` 时 upsert 为 `NULL`）。
- Produces（`SystemConfigService` 常量键）：`DEFAULT_PRINTER_ID_KEY="default_printer_id"`、`DEFAULT_TEMPLATE_ID_KEY="default_template_id"`、`DEFAULT_PRINTER_NAME_KEY="default.printer.name"`、`WATCH_DIRECTORY_KEY="watch_directory"`、`WATCH_ENABLED_KEY="watch.enabled"`、`WATCH_ARCHIVE_ENABLED_KEY="watch.archive.enabled"`、`WATCH_ARCHIVE_DIRECTORY_KEY="watch.archive.directory"`、`OCR_ENGINE_TYPE_KEY="ocr.engine.type"`、`OCR_MODEL_TIER_KEY="ocr.model.tier"`、`OCR_FUZZY_THRESHOLD_KEY="ocr.fuzzy.threshold"`、`QR_CONTENT_SANITIZE_KEY="qrcode.content.sanitize"`、`LABEL_TEMPLATE_STORAGE_DIR_KEY="label.template.storage.dir"`。
- Produces（`SystemConfigService` 方法，getter 均读缓存/DB 并做类型转换）：
  - `new_with_invalidator(pool: DbPool, invalidator: Option<Arc<dyn Fn() + Send + Sync>>) -> Self`（`new(pool)` 委托为 `None`）
  - `set_optional(&self, key: &str, value: Option<&str>) -> Result<(), AppError>`（`Some` 走 `set`；`None` 写 NULL 并移除缓存）
  - `get_default_printer_id(&self) -> Option<i64>` / `set_default_printer_id(&self, id: Option<i64>) -> Result<(), AppError>`（解析前 `java_trim`；值非整数/为空 → `None`）；`get_default_template_id(&self) -> Option<i64>` / `set_default_template_id(&self, id: Option<i64>) -> Result<(), AppError>`（同样 `java_trim`）；`get_default_printer_name(&self) -> Option<String>` / `set_default_printer_name(&self, name: Option<&str>) -> Result<(), AppError>`
  - `get_watch_directory(&self) -> Option<String>` / `set_watch_directory(&self, path: &str) -> Result<(), AppError>`；`is_watch_enabled(&self) -> bool` / `set_watch_enabled(&self, enabled: bool) -> Result<(), AppError>`；`is_archive_enabled(&self) -> bool` / `set_archive_enabled(&self, enabled: bool) -> Result<(), AppError>`；`get_archive_directory(&self) -> Option<String>` / `set_archive_directory(&self, path: Option<&str>) -> Result<(), AppError>`
  - `get_ocr_engine_type(&self) -> OcrEngineType`；`set_ocr_engine_type(&self, engine: OcrEngineType) -> Result<(), AppError>`；`get_ocr_model_tier(&self) -> ModelTier`（**当前引擎的生效档位**：读取 `ocr.model.tier` 经 `ModelTier::from_key`，不被当前引擎支持则回退当前引擎默认档位；空库默认引擎 `OneOcr` → `SnippingTool`）；`get_ocr_model_tier_for(&self, engine: OcrEngineType) -> ModelTier`（按指定引擎支持集校验回退）；`set_ocr_model_tier(&self, tier: ModelTier) -> Result<(), AppError>`
  - `is_ocr_engine_available(&self, engine: OcrEngineType, tier: ModelTier, data_dir: &Path) -> bool`：Paddle 仅校验档位属于支持集；OneOCR 仅当档位为 `SnippingTool`/`Photos` 且 `{data_dir}/oneocr/{SnippingTool|Photos}/{oneocr.dll,oneocr.onemodel,onnxruntime.dll}` 三件套均为文件时 true（不探测 Appx 安装目录，P2 补齐）
  - `get_qr_content_sanitize(&self) -> bool`、`set_qr_content_sanitize(&self, sanitize: bool) -> Result<(), AppError>`、`resolve_qr_content_sanitize(&self, template_override: Option<bool>) -> bool`
  - `get_fuzzy_threshold(&self) -> f64`：先 `java_trim`；`java_is_blank`/非法 → 0.6；解析后 clamp `[0.0, 1.0]`
  - `get_label_template_storage_dir(&self) -> String`（缺失/`java_is_blank` → `"./data/label-templates"`）
  - 失效钩子语义：`set_ocr_engine_type` 在 `previous_engine != engine` 时调用 invalidator；`set_ocr_model_tier` 在写入前后 `get_ocr_model_tier()` 生效值变化时调用 invalidator。

- [ ] **Step 1: 写失败测试**

- `should_expose_typed_config_defaults`：空库下 `watch.enabled=false`、归档 false、引擎 `OneOcr`、`get_ocr_model_tier()==SnippingTool`、`get_ocr_model_tier_for(RustPaddleOcr)==V6Small`、净化 false、模糊阈值 0.6、存储目录 `./data/label-templates`、默认打印机/模板 `None`、默认打印机名 `None`、关闭行为 `None`。
- `should_parse_and_clamp_config_values`：`ocr.fuzzy.threshold` 写入 `" 0.8 "` → 0.8、`"1.5"` → 1.0、`"-0.2"` → 0.0、`"bad"` → 0.6、`" "` → 0.6；`ocr.engine.type="bad"` → `OneOcr`；`watch.enabled="TRUE"` → true、`"yes"` → false；`default_printer_id="abc"` → `None`；`default_template_id=" 12 "` → `Some(12)`；`label.template.storage.dir="  "` → 默认目录（`java_is_blank`）。
- `should_set_and_clear_optional_values_with_cache`：`set_optional(Some("v"))` 后 `get` 为 Some；`set_optional(None)` 后当前服务 `get == None`，重建服务仍 `None`（DB 值为 NULL）；`set_default_printer_name(None)` 清除。
- `should_check_ocr_engine_availability_by_tier_and_native_files`：Paddle 的 `V6Tiny/V6Small/V6Medium` true、`SnippingTool` false；OneOCR 在空临时目录 false；创建 `data/oneocr/SnippingTool/{oneocr.dll,oneocr.onemodel,onnxruntime.dll}` 后 `(OneOcr, SnippingTool)` true、`Photos` false、`V6Small` false。
- `should_invalidate_ocr_pool_only_on_effective_change`：`new_with_invalidator` 注入计数器；初始引擎 `OneOcr`：`set_ocr_engine_type(OneOcr)` 不触发；切 `RustPaddleOcr` 触发 1 次（当前生效档位由 SnippingTool 变为 V6Small）；此时 `set_ocr_model_tier(Photos)`（Paddle 不支持，生效仍 V6Small）不触发；`set_ocr_model_tier(V6Tiny)` 触发 1 次；再 `set_ocr_model_tier(V6Tiny)` 不触发；切回 `OneOcr` 触发（生效 V6Tiny → SnippingTool）。
- `should_resolve_tier_for_engine_with_fallback`：存档 `PHOTOS` 时 Paddle 生效 `V6Small`、OneOCR 生效 `Photos`；存档 `V6_TINY` 时 OneOCR 生效 `SnippingTool`；存档非法值 `"bad"` 时 Paddle 生效 `V6Small`、OneOCR 生效 `SnippingTool`。
- `should_resolve_qr_sanitize_override`：系统 false 时 `resolve(None)=false`、`resolve(Some(true))=true`；系统 true 时 `resolve(Some(false))=false`。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-core service::system_config::` → FAIL。

- [ ] **Step 3: 实现**

`set_ocr_engine_type` 先取旧引擎，`set` 成功后若 `previous != engine` 调用 invalidator；`set_ocr_model_tier` 先取旧生效档位 `get_ocr_model_tier()`，`set` 成功后若与新的 `get_ocr_model_tier()` 不同调用 invalidator。布尔解析按 Java `Boolean.parseBoolean`（仅忽略大小写 `"true"` 为 true）。`load_cache` 继续只载入非 NULL 值。空串/空白判定统一 `java_is_blank`/`java_trim`。

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-core service::system_config::` → PASS；`cargo test --workspace` → PASS。
提交：`feat(core): extend system config service with typed keys and OCR engine availability`

---

### Task 3: Excel 解析与导入模板导出（供应商 / 供应商物料）

**Files:**
- Create: `crates/ol-core/src/excel/mod.rs`、`crates/ol-core/src/excel/cell.rs`、`crates/ol-core/src/excel/sup.rs`、`crates/ol-core/src/excel/sup_mtrl.rs`、`crates/ol-core/tests/fixtures/sup_import_hssf.xls`、`crates/ol-core/tests/fixtures/sup_mtrl_import_hssf.xls`
- Modify: `Cargo.toml`（workspace 增加 `calamine = "=0.38.0"`、`rust_xlsxwriter = "=0.79.4"`）、`crates/ol-core/Cargo.toml`、`crates/ol-core/src/lib.rs`（`pub mod excel;`）
- Test: `crates/ol-core/src/excel/{cell.rs,sup.rs,sup_mtrl.rs}` 内 `#[cfg(test)]`

**Interfaces:**
- Consumes: `javacompat::str::{strip_blank_chars, java_is_blank}`（`BLANK_CHARS = " \t\r\n\u{00A0}\u{3000}"`）、`error::AppError`。
- Produces（`ol_core::excel`）：
  - `pub struct SupImportRow { pub row_num: usize, pub code: String, pub name: String, pub enabled: bool, pub remark: String }`
  - `pub struct SupParseResult { pub rows: Vec<SupImportRow>, pub errors: Vec<String> }`
  - `pub fn parse_sup_workbook(bytes: &[u8]) -> Result<SupParseResult, AppError>`
  - `pub fn write_sup_template() -> Result<Vec<u8>, AppError>`（Sheet `供应商`，表头 `供应商编码/供应商名称/是否启用/备注`）
  - `pub struct SupMtrlImportRow { pub row_num: usize, pub sup_code: String, pub sup_mtrl_code: String, pub mtrl_code: String, pub remark: String }`
  - `pub struct SupMtrlParseResult { pub rows: Vec<SupMtrlImportRow>, pub errors: Vec<String> }`
  - `pub fn parse_sup_mtrl_workbook(bytes: &[u8]) -> Result<SupMtrlParseResult, AppError>`
  - `pub fn write_sup_mtrl_template() -> Result<Vec<u8>, AppError>`（Sheet `供应商物料`，表头 `供应商编码/供应商物料编码/物料编码/备注`）
  - 常量：`SUP_SHEET_NAME="供应商"`、`SUP_MTRL_SHEET_NAME="供应商物料"`、表头常量；`pub fn template_column_width(header: &str) -> f64`（`code_points` 中 `> 0x7F` 计 2 否则计 1，求和 + 4）。
  - 文件级解析失败（非法 xlsx/xls、无 Sheet、IO 之外的解析异常）返回 `Err(AppError::business(BusinessCode::BadRequest, "读取或解析导入文件失败,请检查文件是否可读及格式是否正确"))`；表头/行级问题进 `errors` 不返回 `Err`。
  - 单元格文本口径（确定性，供 parity P-20）：`Data::String` 原样；`Data::Int` 十进制；`Data::Float` 若整数值且在 `i64` 范围转整数字符串否则 `format!("{}", v)`（Rust `f64` Display 不使用科学计数法）；`Data::DateTime(v)` 取 `v.as_f64()` 后同 `Float` 规则输出十进制 Excel 序列号；`Data::DateTimeIso(s)` 原样；`Data::DurationIso(s)` 原样；`Data::Bool` → `"TRUE"`/`"FALSE"`；`Data::Error`/`Data::Empty` → `""`；统一再经 `strip_blank_chars`。

- [ ] **Step 1: 生成 HSSF 夹具（一次性，在 `%TEMP%` 完成）**

在 `%TEMP%/ol-xls-fixture/` 编译运行一次性 Java 程序（本机 JDK 25 + `~/.m2` 中 POI 5.5.1 及其依赖 jar，只读引用 `~/.m2`，不写源项目），仅将生成的两个 `.xls` 复制入仓，不提交 Java 源：
- `sup_import_hssf.xls`：Sheet `供应商`；第 1 行表头依次 `供应商编码`、`供应商名称`、`是否启用`、`备注`；第 2 行依次 `SUP-001`（文本）、`供应商A`（文本）、`否`（文本）、`备注A`（文本）。
- `sup_mtrl_import_hssf.xls`：Sheet `供应商物料`；第 1 行表头依次 `供应商编码`、`供应商物料编码`、`物料编码`、`备注`；第 2 行依次 `1234567890123.0`（数值单元格）、`1001.0`（数值单元格）、`MTRL-001`（文本）、`备注M`（文本）。

- [ ] **Step 2: 写失败测试**

- `cell.rs`：
  - `should_format_cells_deterministically`：`Data::Float(1234567890123.0)` → `"1234567890123"`；`1001.0` → `"1001"`；`Data::Int(42)` → `"42"`；`Bool(true)` → `"TRUE"`；`Data::String(" s ")` → `"s"`（strip）；`Data::DateTime` 构造固定序列号 45000.0 → `"45000"`；`Data::DateTimeIso("2024-01-02T03:04:05".into())` 与 `Data::DurationIso("PT1H".into())` 原样返回。
  - `should_strip_outer_blank_chars_only`（`"\u{3000} S01 \u{00A0}"` → `"S01"`；`" M\u{3000}01 "` → `"M\u{3000}01"`）。
- `sup.rs`：
  - `should_match_sup_headers_by_name_when_reordered`（列序 `是否启用/供应商编码/供应商名称`，`否` → enabled=false，row_num=2）。
  - `should_report_missing_sup_headers_and_short_circuit`（缺 `供应商名称` 与 `是否启用` → errors 依次 `表头缺少列: 供应商名称`、`表头缺少列: 是否启用`，rows 为空）。
  - `should_keep_first_duplicate_header_column`（两列同名 `供应商编码`，取首列）。
  - `should_skip_blank_sup_rows_and_keep_remark_only_row`（全空行跳过；仅备注行不跳过，报 `第4行: 供应商编码不能为空` 与 `第4行: 供应商名称不能为空`；数据行 row_num 为 Excel 1-based 行号）。
  - `should_report_sup_row_errors_with_row_numbers`（缺名称/缺编码各报对应行号；错误行不进入 rows）。
  - `should_parse_enabled_column_leniently`（`是/true/TRUE/1/启用/空/无法识别` → true；`否/false/FALSE/0/禁用` → false）。
  - `should_parse_remark_optional_column_and_blank_cell`（无备注列成功且 remark 空串；备注两端空白被清洗）。
  - `should_write_sup_template_with_sheet_name_and_headers`（用 calamine 读回：`sheet_names() == ["供应商"]`，首行四表头，`template_column_width("供应商编码") == 14.0`，空白模板可被 `parse_sup_workbook` 解析为零行零错误）。
  - `should_parse_sup_hssf_fixture`（`include_bytes!("../../tests/fixtures/sup_import_hssf.xls")` → 1 行 `row_num=2/SUP-001/供应商A/enabled=false/remark="备注A"`）。
- `sup_mtrl.rs`：
  - `should_match_sup_mtrl_headers_by_name_when_reordered`。
  - `should_report_missing_sup_mtrl_headers_and_short_circuit`（单缺 `供应商物料编码` → `表头缺少列: 供应商物料编码`）。
  - `should_report_sup_mtrl_row_errors_with_row_numbers`（三字段任一空报 `第N行: 供应商物料编码不能为空` 等；仅备注行报三条必填）。
  - `should_parse_sup_mtrl_numeric_cells_without_scientific_notation`（xlsx 写入数字 1234567890123.0/1001.0 → `"1234567890123"`/`"1001"`）。
  - `should_parse_sup_mtrl_hssf_fixture`（xls 夹具 → `row_num=2`、`sup_code="1234567890123"`、`sup_mtrl_code="1001"`、`mtrl_code="MTRL-001"`、`remark="备注M"`）。
  - `should_strip_blank_chars_in_sup_mtrl_cells`（全角/NBSP 两端剥离，值中间全角空格保留）。
  - `should_write_sup_mtrl_template_with_sheet_name_and_headers`（Sheet `供应商物料`，四表头，回读可解析）。
- `excel/mod.rs`：`should_report_parse_failure_for_invalid_bytes`（随机字节 → `Err` 且消息为 `读取或解析导入文件失败,请检查文件是否可读及格式是否正确`）。

- [ ] **Step 3: 运行确认失败**

Run: `cargo test -p ol-core excel::` → FAIL（依赖/模块不存在）。

- [ ] **Step 4: 实现**

`cell.rs`：用 `calamine::{open_workbook_auto_from_rs, Reader, Data}` 打开 `Cursor::new(bytes)`，取 `sheet_names()[0]` 的 `worksheet_range_at(0)`；`Data` 按 Interfaces 口径转文本。表头映射 `HashMap<String, usize>` 用 `strip_blank_chars` + `entry().or_insert` 保留首列；数据从第 1 行（0-based）起，`row_num = index + 1`（1-based 含表头）；全空判断包含备注；缺列短路；行错误全部收集后跳过该行；仅当 `java_is_blank` 时视为空（Excel 文本两端已 strip，含 U+3000 的空白串会被 strip 成空串）。模板写出用 `rust_xlsxwriter::Workbook`：`add_worksheet().set_name(sheet)?`、`write_string(0, col, header)?`、`set_column_width(col, template_column_width(header))?`、`save_to_buffer()`。

- [ ] **Step 5: 通过并提交**

Run: `cargo test -p ol-core excel::` → PASS；`cargo test --workspace` → PASS。
提交：`feat(core): add Excel importers and template writers for suppliers and materials`

---

### Task 4: 供应商、供应商物料、目标字段服务

**Files:**
- Create: `crates/ol-core/src/service/ocr_label_sup.rs`、`crates/ol-core/src/service/ocr_label_sup_mtrl.rs`、`crates/ol-core/src/service/ocr_label_field.rs`
- Modify: `crates/ol-core/src/service/mod.rs`
- Test: 上述服务文件内 `#[cfg(test)]`（复用 `service::test_support::{setup_database, cleanup}`）

**Interfaces:**
- Consumes: Task 1 仓储与实体/`normalize_*` 帮助函数、Task 3 `excel::{SupImportRow, SupMtrlImportRow}`、P0 `service::test_support`、`javacompat::str::{strip_blank_chars, java_is_blank, java_trim}`。
- Produces（`service::ocr_label_sup`）：
  - `pub struct SupImportSummary { pub inserted: usize, pub updated: usize }`
  - `pub struct OcrLabelSupService`；`new(pool: DbPool) -> Self`；`page(&self, query: PageQuery) -> Result<PageResult<OcrLabelSupListItem>, AppError>`；`find_all(&self) -> Result<Vec<OcrLabelSup>, AppError>`；`find_enabled(&self) -> Result<Vec<OcrLabelSup>, AppError>`；`find_by_id(&self, id: i64) -> Result<Option<OcrLabelSup>, AppError>`；`save(&self, sup: &OcrLabelSup, actor: &str) -> Result<OcrLabelSup, AppError>`；`delete(&self, ids: &[i64]) -> Result<(), AppError>`；`import_all(&self, rows: &[SupImportRow], actor: &str) -> Result<SupImportSummary, AppError>`。
- Produces（`service::ocr_label_sup_mtrl`）：
  - `pub struct SupMtrlImportSummary { pub inserted: usize, pub skipped: usize }`
  - `pub struct OcrLabelSupMtrlService`；`new(pool: DbPool) -> Self`；`page(&self, query: PageQuery) -> Result<PageResult<OcrLabelSupMtrl>, AppError>`；`find_by_id(&self, id: i64) -> Result<Option<OcrLabelSupMtrl>, AppError>`；`save(&self, mtrl: &OcrLabelSupMtrl, actor: &str) -> Result<OcrLabelSupMtrl, AppError>`；`delete(&self, ids: &[i64]) -> Result<(), AppError>`；`find_mtrl_by_sup_codes_and_sup_mtrl_code(&self, sup_codes: &BTreeSet<String>, sup_mtrl_code: &str) -> Result<Vec<OcrLabelSupMtrl>, AppError>`；`import_all(&self, rows: &[SupMtrlImportRow], actor: &str) -> Result<SupMtrlImportSummary, AppError>`。
- Produces（`service::ocr_label_field`）：
  - `pub struct OcrLabelFieldService`；`new(pool: DbPool) -> Self`；`page(&self, query: PageQuery) -> Result<PageResult<OcrLabelField>, AppError>`；`find_all(&self) -> Result<Vec<OcrLabelField>, AppError>`；`find_enabled(&self) -> Result<Vec<OcrLabelField>, AppError>`；`find_by_id(&self, id: i64) -> Result<Option<OcrLabelField>, AppError>`；`save(&self, field: &OcrLabelField, actor: &str) -> Result<OcrLabelField, AppError>`；`delete(&self, ids: &[i64]) -> Result<(), AppError>`。

- [ ] **Step 1: 写失败测试**

- `ocr_label_sup.rs`：
  - `should_reject_duplicate_supplier_code`：新增重复 → `AppError::business(BusinessError, "供应商编码 \"SUP-1\" 已存在")`；编辑自身同编码允许；编辑改成他人编码同样报错。
  - `should_delete_suppliers_and_precheck_template_and_material_links`：无关联批量删除成功；存在 `ocr_label_tpl_sup` 关联 → `供应商已被标签模板关联，无法删除` 且数据保留；仅存在 `ocr_label_sup_mtrl` 关联 → `供应商已被供应商物料引用，无法删除` 且数据保留；同时存在两类关联优先报模板关联文案；空 ids 无操作。
  - `should_page_suppliers_with_keyword_and_enabled_list`：`page` 关键字过滤；`find_enabled` 按 code 升序仅启用；`find_all` 含禁用；`find_by_id` 存在返回 Some、不存在 None。
  - `should_find_supplier_by_id_for_edit_view`：保存后 `find_by_id(id)` 返回完整实体（remark 为 `None` 或值）。
  - `should_import_suppliers_atomically_with_duplicate_and_blank_errors`：空行列表返回 `(0,0)`；Excel 内重复（第 2 行 `A`，第 3 行 `A`）→ `第3行: 供应商编码 "A" 与第2行重复`；空白 code/name（`java_is_blank`）追加 `第N行: 供应商编码不能为空`/`第N行: 供应商名称不能为空`；多条错误按先重复后空白的顺序换行拼接；失败时库中零写入。
  - `should_import_suppliers_updates_existing_and_preserves_remark_rules`：已存在同 code 覆盖 name/enabled 并保留 id/created_at/created_by；remark 空串保留原值、非空覆盖；新增 remark 空串入库 `None`、非空入库值；返回 `inserted/updated` 计数；`updated_by` 为 actor。
- `ocr_label_sup_mtrl.rs`：
  - `should_save_sup_mtrl_stripping_outer_blank_chars`：`sup_mtrl_code`/`mtrl_code` 两端全角/NBSP/半角空白剥离后入库，中间空白保留；空字符串两编码（清洗后 `java_is_blank`）报 `供应商和供应商物料编码不能为空`；`remark` 经 `java_trim`，空串入库 `None`、`"  "` 入库 `None`；返回对象带 `sup_code/sup_name`。
  - `should_reject_missing_supplier_or_codes`：`sup_id == 0` 或 `find_by_id` 找不到供应商 → `供应商和供应商物料编码不能为空`。
  - `should_reject_duplicate_pair_and_allow_self_update`：同 `(sup_id, sup_mtrl_code)` 不同 id → `该供应商下物料编码 "X" 已存在`；同 id 更新允许（含改 mtrl_code）。
  - `should_find_mtrl_by_sup_codes_and_code`：空 `sup_codes` 或空白 `sup_mtrl_code` 返回空；命中结果 `sup_code` 已填充；跨供应商范围过滤。
  - `should_import_sup_mtrl_atomically_with_errors_skip_and_pair_conflicts`：
    - 三元组重复 `第N行: 与第M行重复`；不存在的供应商 `第N行: 供应商编码 X 不存在`；任一错误零写入；
    - 库中已有相同三元组 → 跳过且 `skipped` 计数；备注非空且不同才补写备注（不计入 inserted），备注空串保留原值；
    - 库中同 `(sup_code, sup_mtrl_code)` 但 `mtrl_code` 不同（同 pair 不同 mtrlCode）→ 行级错误 `第N行: 该供应商下物料编码 "X" 已存在`，整批阻止；
    - **批内**两行同 `(sup_code, sup_mtrl_code)` 但 `mtrl_code` 不同（且非完全相同三元组）→ 后续行报 `第N行: 该供应商下物料编码 "X" 已存在`，整批阻止；
    - 返回 `inserted/skipped`；空行列表返回 `(0,0)`。
  - `should_find_sup_mtrl_by_id_for_edit_view`：保存后 `find_by_id(id)` 返回带 `sup_code/sup_name` 的实体。
  - `should_page_sup_mtrl_with_keyword_and_sort`：关键字命中供应商编码/名称/物料编码；`sup.name` 排序；分页。
- `ocr_label_field.rs`：
  - `should_reject_duplicate_field_code`：`字段编码 "lotno" 已存在`；编辑自身允许。
  - `should_delete_field_guard_rule_references`：规则（含禁用规则）引用 2 条 → `所选字段已被 2 条模板规则引用,请先调整规则或改用禁用` 且不删除；无引用可删除；空 ids 无操作；空白编码不计入引用查询（`java_is_blank`）。
  - `should_find_all_and_enabled_and_by_id`：`find_all` 含禁用按 `field_code` 升序；`find_enabled` 仅启用；`find_by_id` 存在/不存在；`page` 忽略 filters。
  - `should_normalize_field_remark`：`save` 将 `remark` 经 `java_trim`，空串/纯 ASCII 空白 → `None`，`" 备注 "` → `Some("备注")`。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-core service::ocr_label_` → FAIL。

- [ ] **Step 3: 实现**

- 供应商 `save`：`remark` 用 `normalize_trimmed_text`；`id == 0` 走 insert，否则先查存在；`find_by_code` 命中且 id 不同抛业务错误。
- 供应商 `delete`：先 `count_template_links > 0` → `供应商已被标签模板关联，无法删除`；再 `count_material_links > 0` → `供应商已被供应商物料引用，无法删除`；再删除；空 ids 直接返回。
- 供应商 `import_all`：先收集重复/空白错误（顺序：重复循环后空白循环，`java_is_blank` 判空，与源一致），存在错误直接返回且不写库；在单事务内批量查已有 code、覆盖/新增；`remark` 空串保留原值（更新）或 `None`（新增）。
- 供应商物料 `save`：先 `strip_blank_chars` 两编码；`sup_id > 0` 且 `find_by_id` 查得供应商、清洗后编码非 `java_is_blank`，否则 `供应商和供应商物料编码不能为空`；查 `find_by_sup_and_code` 同 id 排除；`remark` 用 `normalize_trimmed_text`；insert/update；返回填充 `sup_code/sup_name` 的对象。
- 供应商物料 `import_all`：事务内按 Interfaces 规则校验：① 三元组重复（key 用 `\u{0000}` 拼接）；② 供应商存在性（一次 `find_by_code_in`）；③ 对未跳过的合法行按 `find_by_sup_and_code` 查库，同三元组记 skip/补备注，同 pair 不同 mtrl 记行级错误 `第N行: 该供应商下物料编码 "X" 已存在`；④ 批内按 `(sup_code, sup_mtrl_code)` 记录首个合法行的 `mtrl_code`，不同则后续行记同一行级错误；任一错误在写入前整体抛出（错误按行序聚合）。备注补写仅当非空且与库中不同（`java_trim` 后非空）。
- 目标字段 `save`：唯一校验；`remark` 用 `normalize_trimmed_text`；`delete` 先收集 codes（过滤 `java_is_blank`），`count_rule_refs > 0` 抛业务错误，再删除。
- 所有写操作在事务内完成；`created_by/updated_by` 使用传入 `actor`；空 ids 无操作。

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-core service::ocr_label_sup:: && cargo test -p ol-core service::ocr_label_sup_mtrl:: && cargo test -p ol-core service::ocr_label_field:: && cargo test --workspace` → PASS。
提交：`feat(core): add supplier, supplier material and target field services`

---

### Task 5: 标签模板服务（校验、规则集签名、启用缓存、模板图存储）

**Files:**
- Create: `crates/ol-core/src/service/ocr_label_tpl.rs`
- Modify: `Cargo.toml`（workspace 增加 `uuid = { version = "=1.29.3", features = ["v4"] }`）、`crates/ol-core/Cargo.toml`、`crates/ol-core/src/service/mod.rs`
- Test: `crates/ol-core/src/service/ocr_label_tpl.rs` 内 `#[cfg(test)]`

**Interfaces:**
- Consumes: Task 1 `OcrLabelTplRepo`/实体/`normalize_empty_text`、Task 2 `SystemConfigService::get_label_template_storage_dir`、`service::test_support`、`uuid::Uuid::new_v4`、`javacompat::str::java_is_blank`。
- Produces（`service::ocr_label_tpl`）：
  - `pub struct OcrLabelTplService`；`new(pool: DbPool, system_config: Arc<SystemConfigService>) -> Self`
  - `page(&self, query: PageQuery) -> Result<PageResult<OcrLabelTplListItem>, AppError>`
  - `find_detail_by_id(&self, id: i64) -> Result<OcrLabelTpl, AppError>`（不存在 → `AppError::business(BusinessError, "标签模板不存在: id={id}")`）
  - `find_detail_by_code(&self, code: &str) -> Result<Option<OcrLabelTpl>, AppError>`
  - `save(&self, template: &OcrLabelTpl, actor: &str) -> Result<OcrLabelTpl, AppError>`
  - `delete(&self, ids: &[i64]) -> Result<(), AppError>`
  - `find_enabled(&self) -> Result<Arc<Vec<OcrLabelTpl>>, AppError>`（双检缓存）
  - `invalidate_cache(&self)`
  - `store_template_image(&self, template_code: &str, source_file: &Path) -> Result<String, AppError>`
  - 空串归一：`save` 前对 `ocr_match_rule`/`qrcode_match_rule`、每条规则 `ocr_expression`/`escape_expression`/`qrcode_expression`、关联 `identifier`/`feature_rule`、`image_path` 执行 `normalize_empty_text`（仅零长度 → `None`，不 trim）；`remark` 先 `java_trim` 再空串 → `None`。签名计算在归一后按 `None ≡ ""` 且不 trim。
  - 路径处理：提供模块内显式词法归一化 `fn lexical_absolute(path: &Path) -> Result<PathBuf, AppError>`（相对路径先 `std::env::current_dir()?.join(path)`；逐 `Component` 处理 `Prefix`/`RootDir`/`CurDir`/`ParentDir`/`Normal`，`ParentDir` 回退但不越过根；不使用 `canonicalize`，不返回 `\\?\` 前缀）；`root_abs = lexical_absolute(Path::new(&storage_dir))?`；`dir_abs = lexical_absolute(&root_abs.join(template_code))?`；要求 `dir_abs.starts_with(&root_abs) && dir_abs != root_abs`，否则 `模板编码包含非法路径字符: {template_code}`；`java_is_blank(template_code)` → `模板编码不能为空,无法定位存储目录`；源文件非文件/不存在 → `源文件不存在: {path}`；扩展名取最后 `.` 且 `dot > 0 && dot < len-1` 小写；目标 `dir_abs.join(format!("{}{}", Uuid::new_v4(), ext))`，`fs::create_dir_all(dir_abs)` + `fs::copy`，返回普通绝对路径字符串。

- [ ] **Step 1: 写失败测试**

- `should_create_template_with_rules_and_sups_and_invalidate_cache`：新增带 2 条规则（顺序打乱）与 1 条关联供应商；返回详情含子表（rules/sups 按 id ASC）、审计 actor、`template_id` 回填；`find_enabled` 先缓存再 `save` 后重新加载新内容。
- `should_reject_duplicate_template_code_and_allow_edit_self`：新增重复 → `模板编码 "TPL-1" 已存在`；编辑自身同 code 成功；编辑改成他人 code 报错。
- `should_validate_rule_target_fields`：空白/仅全角空格（`java_is_blank`）targetField → `规则目标字段不能为空`；模板内重复 → `模板下目标字段 "lotno" 重复,同一模板内目标字段必须唯一`。
- `should_validate_sup_links`：`sup: None` 或 `sup_id == 0` → `关联供应商不能为空`；模板内同 `sup_id` 两次 → `供应商"供应商A"重复关联,同一模板下同一供应商只能关联一次`。
- `should_enforce_global_ruleset_signature_uniqueness`：
  - 两个模板主规则与规则集相同 → `规则集(主规则+规则提取配置)与已有模板「TPL-A」完全重复,同一套主规则+识别提取规则在全局范围内必须唯一,请修改至少一条规则`。
  - 规则顺序不同仍判重；`None` 与 `Some("")` 等价；`Some(" a")` 与 `Some("a")` 不等价（不 trim）；仅空格表达式 `Some(" ")` 与 `None` 不等价；禁用规则参与签名；仅二维码主规则不同不判重。
  - 无规则且双主规则均为 `None`/空串时跳过签名检查，可重复保存。
  - 编辑自身不与自己判重；改一条规则后可保存。
- `should_sync_children_on_update_and_delete_cascades`：更新模板时修改 1 条规则、删除 1 条、新增 1 条，并对关联供应商做同样变更 → 保留的规则/关联 `id/created_at/created_by` 不变，删除行消失，新增行出现；返回详情顺序按 id ASC；删除模板后子表清空、供应商本体保留。
- `should_normalize_empty_text_and_preserve_whitespace`：保存含 `ocr_match_rule=Some("")`、`qrcode_match_rule=Some(" ")`、规则 `ocr_expression=Some("")`、`escape_expression=Some(" ")`、`qrcode_expression=None`、`identifier=Some("")`、`feature_rule=Some(" ")`、`remark=Some("  备注  ")`、`image_path=Some("")` 的模板；重新加载断言空串字段为 `None`，`Some(" ")`/`Some("  备注  ")` 原样保留（remark 经 `java_trim` → `Some("备注")`）。
- `should_cache_enabled_templates_with_double_check_and_invalidate`：`find_enabled` 仅返回启用模板且按 priority ASC、id ASC，子表按 id ASC 含禁用规则与关联 sup；直接改库后第二次调用仍返回缓存；`invalidate_cache` 后返回新数据；`save`/`delete` 自动失效；`delete` 空 ids 无操作。
- `should_find_detail_by_id_and_code`：不存在 id 错误文案含 id；不存在 code 返回 `None`。
- `should_store_template_image_under_code_dir_with_lowercase_ext`：临时存储根（`SystemConfigService::set("label.template.storage.dir", ...)`）；源文件 `A.PNG` → 返回普通绝对路径（不含 `\\?\`），文件存在，父目录为 `{root}/TPL-001`，扩展名 `.png`，文件名为 UUID；替换图保留旧文件。
- `should_store_template_image_without_ext_and_trailing_dot`：`noext` 与 `name.` 均无扩展名落盘；相对存储根（如 `./data/label-templates`）在临时 cwd 以外的绝对根场景由测试用绝对路径验证，返回绝对路径。
- `should_reject_invalid_template_image_inputs`：空串/仅空白 code（`java_is_blank`）→ `模板编码不能为空,无法定位存储目录`；不存在源文件 → `源文件不存在: ...`；`../evil`、`..\\evil`、绝对路径 code（如 `C:\\evil` 或临时根外绝对路径）→ `模板编码包含非法路径字符: ...`；`"."` 使归一化目录等于根同样拒绝；根目录外不产生文件。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-core service::ocr_label_tpl::` → FAIL。

- [ ] **Step 3: 实现**

- `save` 在单事务内执行：① 归一化可空文本（`normalize_empty_text`/`normalize_trimmed_text`）得到待存模板；② 查 code 唯一（排除自身）；③ 规则校验与 `template_id` 回填；④ 关联供应商校验（通过 `OcrLabelSupRepo::find_by_id` 取名称用于错误文案）；⑤ 计算签名：`rules_signature` 返回 `Vec<Vec<String>>`：若 rules 为空且 `ocr_match_rule.unwrap_or("").is_empty()` 且 `qrcode_match_rule.unwrap_or("").is_empty()` 返回空；否则首元素 `[ocr_match_rule, qrcode_match_rule]`（`None`→`""`），其余每条规则 `[target_field, ocr_expression, escape_expression, qrcode_expression]` 按四元组字典序排序；⑥ 与 `find_all_with_rules()` 中其他模板比较（相等则错误）；⑦ insert 或 update 主表（`updated_by = actor`、`updated_at = now`；insert 同时写 `created_by/created_at`）；⑧ `sync_rules`/`sync_sups`；⑨ 提交后 `invalidate_cache`；⑩ 返回 `find_detail_by_id` 结果。
- `delete` 空 ids 直接返回；否则事务删除（子表由外键级联）并 `invalidate_cache`；不删除模板图文件。
- `find_enabled`：先读缓存（`RwLock<Option<Arc<Vec<_>>>>`），miss 时加写锁二次检查后加载并写缓存；锁中毒时返回 `AppError::internal`（不使用 `unwrap`）。
- `store_template_image`：按 Interfaces 实现 `lexical_absolute` 与路径校验；`template_code` 先 `java_is_blank` 校验；源文件 `is_file()` 校验；扩展名小写；创建目录、复制、返回普通绝对路径字符串。

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-core service::ocr_label_tpl::` → PASS；`cargo test --workspace` → PASS。
提交：`feat(core): add label template service with signature validation and image storage`

---

### Task 6: 用户管理服务与认证服务扩展

**Files:**
- Create: `crates/ol-core/src/service/user.rs`
- Modify: `crates/ol-core/src/service/auth.rs`、`crates/ol-core/src/service/mod.rs`
- Test: `crates/ol-core/src/service/user.rs` 内 `#[cfg(test)]`；`service/auth.rs` 既有测试保持通过

**Interfaces:**
- Consumes: Task 1 `UserRepo` 扩展、`User` 新字段、`model::{normalize_trimmed_text, SYSTEM_ACTOR}`、P0 `AuthService::create_user`、`bcrypt::{hash, DEFAULT_COST}`、`javacompat::str::java_is_blank`。
- Produces（`service::auth`）：
  - 保留 `pub fn create_user(&self, username: &str, password: &str, role: Role) -> Result<i64, AppError>`（内部委托新方法，`remark=None`、`actor="system"`，P0 调用方不变）。
  - 新增 `pub fn create_user_with_remark(&self, username: &str, password: &str, role: Role, remark: Option<&str>, actor: &str) -> Result<i64, AppError>`。
- Produces（`service::user`）：
  - `pub struct UserService`；`new(pool: DbPool) -> Self`
  - `page(&self, query: PageQuery) -> Result<PageResult<User>, AppError>`
  - `find_by_id(&self, id: i64) -> Result<Option<User>, AppError>`
  - `create_user(&self, username: &str, password: &str, role: Role, remark: Option<&str>, actor: &str) -> Result<User, AppError>`
  - `update_user(&self, id: i64, new_username: &str, new_password: Option<&str>, enabled: bool, remark: Option<&str>, current_user_id: i64, actor: &str) -> Result<User, AppError>`
  - `toggle_enabled(&self, id: i64, current_user_id: i64, actor: &str) -> Result<(), AppError>`
  - `delete_users(&self, ids: &[i64], current_user_id: i64) -> Result<(), AppError>`
  - 备注归一：`create_user`/`update_user` 对 `remark` 使用 `normalize_trimmed_text`（`java_trim` 后空串 → `None`）；用户名不在此层 trim（由 Task 18 表单 normalized 负责）。

- [ ] **Step 1: 写失败测试**

- `should_create_user_with_remark_and_actor`：新用户 `enabled=true`、`role` 正确、`remark` 保存（`None` 或 trim 后值）、`created_by/updated_by == actor`、BCrypt 可校验；重名 → `用户名已存在`；`remark=Some("   ")` → `None`；`Some(" 备注 ")` → `Some("备注")`。
- `should_update_user_validation_and_password_rules`：不存在 id → `用户不存在`；改名与他人重复 → `用户名已存在`；改回自己原名允许；`new_password=None`/`Some("")`/`Some("   ")` 保留原哈希；`Some("new-pass")` 更新哈希且新密码可认证；`remark`/`enabled` 覆盖（remark 空串 → `None`）；`updated_by == actor`。
- `should_prevent_disabling_self_or_last_enabled_admin`：禁用当前登录用户 → `不能禁用当前登录用户`；唯一启用 ADMIN 被他人禁用 → `不能禁用最后一个启用的管理员`；存在另一启用 ADMIN 时允许；禁用方向为 false→true 不校验；系统无任何 ADMIN 时放行（源行为）。
- `should_toggle_enabled_with_guards`：不存在 id 静默成功；启用→禁用走相同保护；禁用→启用直接成功。
- `should_delete_users_with_self_and_last_admin_guards`：空 ids 无操作；含当前用户 → `不能删除当前登录用户`；删除后无启用 ADMIN → `不能删除最后一个启用的管理员`（含同时删除 1 个启用 ADMIN + 1 个禁用 ADMIN 场景，仅统计启用）；删除普通操作员或非最后 ADMIN 成功。
- `should_page_users_delegates_and_orders`：默认 `updated_at DESC`、可排序 `username`。
- `should_auth_create_user_defaults_remark_none_and_system_actor`：调用旧 `AuthService::create_user` 后数据库 `remark IS NULL`、`created_by == "system"`。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-core service::user::` → FAIL。

- [ ] **Step 3: 实现**

- `AuthService::create_user_with_remark`：重名校验（`用户名已存在`）→ `remark` 经 `normalize_trimmed_text` → BCrypt hash → `UserRepo::insert_with_remark`；`create_user` 委托。
- `UserService`：`create_user` 内部复用 `AuthService::create_user_with_remark` 后 `find_by_id` 返回完整用户；`update_user` 按测试顺序校验（存在→改名查重→仅 `enabled` 从 true 变 false 时 `assert_not_self` + `assert_not_last_enabled_admin`）→ 计算 `password_hash: Option<String>`（`None` 或 `java_is_blank` → None，否则 BCrypt）→ `remark` 归一 → `UserRepo::update_profile`；`toggle_enabled` 缺失静默；`delete_users` 空返回 → 含当前用户错误 → `assert_not_last_enabled_admin`（删除集合命中即视为失效）→ `delete_by_ids`。`assert_not_last_enabled_admin` 通过 `find_by_role(Role::Admin)` 判断：无 ADMIN 放行；否则必须存在 `enabled && !ineffective` 的 ADMIN。
- 错误统一 `AppError::business(BusinessCode::BusinessError, 文案)`。

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-core service::user:: && cargo test -p ol-core service::auth:: && cargo test --workspace` → PASS。
提交：`feat(core): add user management service and extend auth user creation`

---

### Task 7: 数据库查询服务（SQLite 元数据）

**Files:**
- Create: `crates/ol-core/src/service/database_query.rs`
- Modify: `crates/ol-core/src/service/mod.rs`
- Test: `crates/ol-core/src/service/database_query.rs` 内 `#[cfg(test)]`

**Interfaces:**
- Consumes: P0 `db::{DbPool, run_migrations, open_pool}`、`service::test_support`。
- Produces（`service::database_query`）：
  - `pub struct TableInfo { pub name: String, pub remark: String }`
  - `pub struct ColumnInfo { pub name: String, pub data_type: String, pub nullable: String, pub primary_key: String, pub default_value: String, pub remark: String }`
  - `pub struct DatabaseQueryService`；`new(pool: DbPool) -> Self`；`list_tables(&self) -> Result<Vec<TableInfo>, AppError>`；`list_columns(&self, table: &str) -> Result<Vec<ColumnInfo>, AppError>`。

- [ ] **Step 1: 写失败测试**

- `should_list_user_tables_filtering_sqlite_and_migrations`：迁移后的临时库 + 自建表 `custom_probe`；结果含 11 张业务表与 `custom_probe`，不含 `sqlite_*` 与 `schema_migrations`，按名称升序；`remark` 均为空串。
- `should_map_columns_with_pragma_rules`：`users` 表中 `id` → `data_type="INTEGER"`、`nullable="NOT NULL"`、`primary_key="PK"`、`default_value=""`；`role` → `data_type="TEXT"`、`nullable="NOT NULL"`、`default_value="'OPERATOR'"`（PRAGMA 原样）；`remark` → `nullable="NULL"`、`primary_key=""`；`login_time` → `nullable="NULL"`；`remark` 列恒为空串；`PRAGMA table_info.type` 不拼长度（用自建 `VARCHAR(50)` 场景验证原样保留）。
- `should_return_empty_columns_for_unknown_or_unsafe_table_name`：`list_columns("no_such_table")` 返回空；`list_columns("users\"; DROP TABLE users; --")` 返回空且 `users` 仍存在。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-core service::database_query::` → FAIL。

- [ ] **Step 3: 实现**

`list_tables`：`SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' AND name <> 'schema_migrations' ORDER BY name`，`remark` 置空串。`list_columns`：先从 `list_tables` 确认表名存在（精确相等；不存在返回空），再用 `format!("PRAGMA table_info(\"{}\")", table.replace('"', "\"\""))` 查询 `(cid, name, type, notnull, dflt_value, pk)`；映射：`nullable = if notnull != 0 || pk > 0 { "NOT NULL" } else { "NULL" }`、`primary_key = if pk > 0 { "PK" } else { "" }`、`default_value = dflt_value.unwrap_or_default()`、`remark = ""`、`data_type = type`（PRAGMA 返回空串时保留空串）。

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-core service::database_query::` → PASS；`cargo test --workspace` → PASS。
提交：`feat(core): add SQLite metadata query service`

---

### Task 8: 主题令牌补齐、基础控件与浮层组件

**Files:**
- Create: `crates/ol-app/src/toast.rs`、`crates/ol-app/src/combo.rs`、`crates/ol-app/src/context_menu.rs`、`crates/ol-app/src/slint_ids.rs`、`crates/ol-app/ui/widgets/types.slint`、`crates/ol-app/ui/widgets/checkbox.slint`、`crates/ol-app/ui/widgets/text_area.slint`、`crates/ol-app/ui/widgets/combo_box.slint`、`crates/ol-app/ui/widgets/searchable_combo.slint`、`crates/ol-app/ui/widgets/tabs.slint`、`crates/ol-app/ui/widgets/context_menu.slint`、`crates/ol-app/ui/widgets/toast_host.slint`、`crates/ol-app/ui/widgets/splitter.slint`、`crates/ol-app/ui/widgets/ellipsis_text.slint`
- Modify: `crates/ol-app/ui/theme.slint`、`crates/ol-app/src/theme.rs`、`crates/ol-app/ui/widgets/button.slint`、`crates/ol-app/ui/widgets/input.slint`（新增 `edited` 回调、`read-only` 属性）、`crates/ol-app/ui/app.slint`（编译探针实例化新控件与 `Input` 新属性）、`crates/ol-app/src/main.rs`（`mod toast; mod combo; mod context_menu; mod slint_ids;`）
- Test: `crates/ol-app/src/{toast.rs,combo.rs,context_menu.rs,slint_ids.rs,theme.rs}` 内 `#[cfg(test)]`

**Interfaces:**
- Consumes: P0 `Theme` 全局与 `theme::compute_theme`、Slint 1.19 内置 `Tooltip`、`ol_core::model::OcrLabelSup`、`javacompat::str::contains_ignore_case`。
- Produces（`theme`）：`ThemeTokens` 新增 `pub on_primary: Rgba`（主色/危险色按钮前景，固定 `#ffffff`）、`pub font_size_sm: f32`（`scale_metric(12.0, percent)`）、`pub row_height: f32`（固定 `32.0`）；`apply_preferences` 同步注入 `Theme.on-primary`、`Theme.font-size-sm`、`Theme.row-height`；`button.slint` 用 `Theme.on-primary` 替换硬编码 `#ffffff`。
- Produces（`toast`）：
  - `pub enum ToastKind { Info, Success, Warning, Error }`；`baseline_ms(self) -> u64`（3000/3000/6000/8000）；`index(self) -> i32`（0..3）。
  - `pub fn toast_duration_ms(kind: ToastKind, message: &str) -> u64`：`chars = message.encode_utf16().count()`（对齐 Java `String.length()`）；`reading = ((chars + 7) / 8) as u64 * 1000 + 1000`；`reading.clamp(baseline, 15000)`。
  - `pub struct ToastItem { pub id: u64, pub kind: ToastKind, pub message: String }`
  - `pub struct ToastQueue`；`new()`（id 从 1 自增）；`push(&mut self, now: Instant, kind: ToastKind, message: impl Into<String>) -> u64`；`dismiss(id: u64)`；`pause(id: u64, now: Instant)`；`resume(id: u64, now: Instant)`；`expire(now: Instant) -> bool`；`items(&self) -> Vec<ToastItem>`（按插入序）。
- Produces（`combo`）：
  - `pub struct ComboItem { pub value: String, pub label: String }`
  - `pub fn filter_combo_items(items: &[ComboItem], query: &str) -> Vec<usize>`（`contains_ignore_case` 匹配 label 或 value；空查询返回全部下标）
  - `pub fn find_item_by_value<'a>(items: &'a [ComboItem], value: &str) -> Option<&'a ComboItem>`
  - `pub fn sup_display(sup: &OcrLabelSup) -> String`（`format!("{} ({})", sup.name, sup.code)`）
  - `pub fn sup_combo_item(sup: &OcrLabelSup) -> ComboItem`（`value=sup.code`，`label=sup_display(sup)`）
- Produces（`context_menu`）：
  - `pub struct MenuItem { pub label: String, pub enabled: bool }`
  - `pub struct ContextMenuState { pub open: bool, pub items: Vec<MenuItem>, pub selected: Option<usize>, pub x: f32, pub y: f32 }`；`closed()`；`open(items, x, y)`（默认选中首个可用项）；`move_selection(delta: i32)`（跳过禁用项、首尾循环）；`activate(&mut self) -> Option<usize>`（仅可用项返回下标并关闭）；`close(&mut self)`。
- Produces（`slint_ids`）：`pub fn to_slint_id(id: i64) -> i32`（饱和到 `i32::MIN..=i32::MAX`）；`pub fn from_slint_id(id: i32) -> Option<i64>`（负数 → `None`）；`pub fn toast_id_to_slint(id: u64) -> i32`（饱和到 `i32::MAX`）。约定：所有传给 Slint `int` 的实体/Toast id 必须经这些函数转换，回传 id 再经 `from_slint_id` 还原。
- Produces（Slint 类型 `ui/widgets/types.slint`，全部 `export struct`，完整字段）：
  - `ComboItem { value: string, label: string }`
  - `MenuItem { label: string, enabled: bool }`
  - `ToastItem { id: int, kind: int, message: string }`
  - `MessageData { variant: int, title: string, message: string, detail: string, detail-visible: bool, detail-toggle-visible: bool, confirm-text: string, cancel-text: string, cancel-visible: bool, banner: string, banner-visible: bool, danger: bool }`（variant：0 ERROR、1 WARNING、2 CONFIRM、3 DANGER_CONFIRM）
  - `AboutData { app-name: string, version: string, os: string, rust-version: string, license-status: string, expiry: string, first-install: string }`
- Produces（Slint 控件契约）：
  - `Input`（修改 P0 控件）：新增 `in property <bool> read-only: false; callback edited(string);`；`input.edited => { root.edited(root.text); }` 仅由用户编辑触发（程序化 `text` 变更不触发 `edited`）；`input.read-only <=> root.read-only`（只读时隐藏/禁用密码“显示/隐藏”切换按钮，TextInput 仍可聚焦选择；保留 `accepted` 回调）；纳入编译探针。
  - `CheckBox`：`in-out property <bool> checked; in property <string> text; in property <bool> enabled: true; in property <string> label; callback toggled(bool);` FocusScope + Space 切换 + 焦点环 + `accessible-role: checkbox`；提供 `public function take-focus()`。
  - `TextArea`：`in-out property <string> text; in property <string> placeholder; in property <string> label; in property <bool> error: false; in property <bool> enabled: true; in property <bool> read-only: false; in property <int> rows: 2;` FocusScope 内多行 TextInput + 焦点环 + 错误红框 + `accessible-label`；提供 `public function take-focus()`（Enter 在 TextArea 内换行，不触发默认动作）。
  - `ComboBox`：`in property <[ComboItem]> items; in-out property <int> selected-index: -1; in property <string> placeholder; in property <string> label; in property <bool> enabled: true; callback selected(int);` 下拉用 PopupWindow（无定位 x/y 依赖）；Up/Down/Enter/Esc；`accessible-role: combobox`、`accessible-value` 为当前标签；提供 `public function take-focus()`。
  - `SearchableComboBox`：`in property <[ComboItem]> items; in-out property <string> text; in property <string> placeholder; in property <string> label; in property <bool> enabled: true; in property <bool> open: false; in property <bool> editor-read-only: false;` callbacks `query-changed(string) / selected(int) / open-changed(bool)`；PopupWindow 列表；Down/Enter/Esc；`accessible-role: combobox`；提供 `public function take-focus()`。
  - `Tabs`：`in property <[string]> tabs; in-out property <int> current: 0; callback changed(int);` Left/Right 切换、焦点环、`accessible-role: tab-list`/`tab`；提供 `public function take-focus()`。
  - **`PopupMenu`**（组件名避免与内置冲突，文件 `context_menu.slint`）：`in property <[MenuItem]> items; in property <length> x; in property <length> y; in property <int> selected; callbacks select(int) / close();` 作为所在页面/表格根 `Rectangle` 的最后一个子元素，自身 `width: 100%; height: 100%` 为绝对定位透明 overlay（`TouchArea` 点击关闭），内部菜单卡片按 `x/y` 定位并钳制在根矩形内；不使用 PopupWindow 定位；Up/Down/Enter/Esc；菜单项 `accessible-role: button`；提供 `public function take-focus()` 与 `public function focus-item(int)`。该组件的菜单项、selected、位置由 Task 11 表格与 Task 19 数据库查询页通过 `context_menu::ContextMenuState` 驱动（生产路径真实消费，避免死代码）。
  - `ToastHost`：`export global ToastState { in-out property <[ToastItem]> items; callback dismiss(int); callback hover-pause(int, bool); }` 与组件 `ToastHost`（右上角堆叠、kind 配色、关闭按钮、悬停暂停回调）；根使用 `accessible-role: region; accessible-live-region: polite;`。
  - `Splitter`：`in-out property <float> ratio: 0.3; in property <int> direction: 0; callback ratio-changed(float);` 可拖拽 + 键盘左右微调 + 焦点环；提供 `public function take-focus()`。
  - `EllipsisText`：`in property <string> text; in property <color> color: Theme.text; in property <length> font-size: Theme.font-size-md; in property <int> align: 0;` `overflow: elide` + Slint 内置 `Tooltip`（默认 500ms）显示全文，`accessible-role: text`。
- 页面状态全局模式：每个页面/对话框在自己的 `.slint` 中声明 `export global XxxState`，`ui/app.slint` 显式 `import` 并 `export { ... }` 重新导出（Rust 可通过 `window.global::<XxxState>()` 访问的每个全局都必须出现在 `app.slint` 的导出列表中）；Rust 通过 `window.global::<XxxState>()` 设置属性与绑定回调；可变属性使用 `in-out property`。

- [ ] **Step 1: 写失败测试**

- `theme.rs`：`should_expose_on_primary_and_small_font_tokens`：`compute_theme(false, Blue, 100)` 的 `on_primary == Color::from_rgb_u8(255,255,255)`、`font_size_sm == 12.0`、`row_height == 32.0`；150% 时 `font_size_sm == 18.0`。
- `toast.rs`：
  - `should_compute_toast_duration_by_kind_and_message_length`：`Info` 短文案 3000；`Warning` 短文案 6000；`Error` 短文案 8000；`Info` + 40 字符 → 6000；`Info` + 8 字符 → 3000；`Error` + 200 字符 → 15000；中文 40 字同 6000。
  - `should_pause_and_resume_toast_countdown`：t0 推入 Info 短文案（基线 3s）；t0+1s pause；t0+5s `expire` 仍不删除；t0+5s resume；t0+6s 仍存在；t0+7s+1ms `expire` 返回 true 并移除；已过期后 resume 不复活。
  - `should_dismiss_toast_by_id`：手动关闭立即移除，其余保留；首个 id 为 1。
- `combo.rs`：`should_filter_combo_items_by_label_or_value_ignore_case`；`should_resolve_selected_code_exactly`（`find_item_by_value` `"SUP-1"` 命中、`"sup-1"`/空不命中）；`should_format_supplier_display_and_combo_item`（`sup_display` 为 `名称 (编码)`，`sup_combo_item.value == code`、`label == sup_display`）。
- `context_menu.rs`：`should_navigate_context_menu_with_keyboard_and_activate`（禁用项跳过、首尾循环、activate 返回下标并关闭）；`should_close_context_menu`。
- `slint_ids.rs`：`should_saturate_ids_between_rust_and_slint`（`to_slint_id(i64::MAX)==i32::MAX`、`to_slint_id(-1)==-1`、`from_slint_id(-1)==None`、`from_slint_id(5)==Some(5)`、`toast_id_to_slint(u64::MAX)==i32::MAX`）。
- 编译校验：`cargo build -p ol-app`（`app.slint` 探针实例化全部新控件、`Input` 新属性/回调与 `types.slint` 结构，Slint 编译失败即任务失败）。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-app toast:: && cargo test -p ol-app combo:: && cargo test -p ol-app context_menu:: && cargo test -p ol-app slint_ids:: && cargo test -p ol-app theme::` → FAIL。

- [ ] **Step 3: 实现**

按 Interfaces 实现；`toast.rs` 内部为每个条目保存 `expires_at: Instant` 与暂停状态（暂停时记录剩余时长，恢复时 `now + remaining`），`expire` 移除到期项；id 从 1 自增。Slint 控件统一：`FocusScope` 键盘可达、`focus-scope.has-focus` 绘制 2px 焦点环、`TouchArea` 鼠标手型；所有可聚焦新控件暴露 `take-focus()`（`PopupMenu` 另暴露 `focus-item(int)`）供弹窗 `focus_item(i)` 焦点循环调用；`Input.edited` 只接 `TextInput.edited`，不监听 `root.text` 的 `changed`（避免程序化回填触发编辑回调）；`PopupMenu` 用根内绝对定位 overlay（不用 PopupWindow）；`ComboBox`/`SearchableComboBox` 的下拉用 PopupWindow 内容锚定在控件下方；`EllipsisText` 用 Slint `Tooltip`（默认延迟 500ms，自绘背景用 `Theme` 令牌）。`toast`/`combo`/`context_menu`/`slint_ids` 在 Task 8 仅被测试引用，为避免阶段任务 `clippy --all-targets -- -D warnings` 报 dead_code，可对这些模块临时加 `#![allow(dead_code)]` 并注明接入任务；Task 11/12/14/17/19 接入生产路径后必须移除临时 allow（Task 21 检查无残留）。

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-app toast:: && cargo test -p ol-app combo:: && cargo test -p ol-app context_menu:: && cargo test -p ol-app slint_ids:: && cargo test -p ol-app theme:: && cargo build -p ol-app` → PASS；`cargo test --workspace` → PASS。
提交：`feat(app): add theme tokens, base widgets and toast/context-menu infrastructure`

---

### Task 9: 异步后台任务执行器与会话代际（含根轮询 Timer）

**Files:**
- Create: `crates/ol-app/src/tasks.rs`
- Modify: `Cargo.toml`（workspace 增加 `tokio = { version = "1.55", features = ["rt-multi-thread", "sync", "time"] }`）、`crates/ol-app/Cargo.toml`（引入 `tokio`）、`crates/ol-app/src/main.rs`、`crates/ol-app/src/context.rs`、`crates/ol-app/src/pages/mod.rs`、`crates/ol-app/src/pages/login.rs`、`crates/ol-app/src/pages/db_setup.rs`、`crates/ol-app/src/shell.rs`（登出/到期推进代际并清理待处理任务）、`crates/ol-app/ui/app.slint`（根 `AppWindow` 新增 `callback app-poll-tasks();` 与 30ms `Timer` 恒调 `root.app-poll-tasks()`，覆盖所有页面包括登录页/数据库配置页）、`crates/ol-app/ui/pages/shell.slint`（Shell 内 Toast 仅展示由根 `poll_tasks()` 驱动的 `ToastState`，不新增独立轮询 Timer）
- Test: `crates/ol-app/src/tasks.rs` 内 `#[cfg(test)]`；`crates/ol-app/src/pages/mod.rs` 内 `#[cfg(test)]`

**Interfaces:**
- Consumes: P0 `AppContext`（`build_context`、`ensure_services`、`license`）、`StartupController`、`pages::login::{validate_login_form, LoginForm}`、`pages::db_setup::{validate, initialize_database, DbSetupForm}`、`AuthService::authenticate`、`AppState::refresh_close_action`。
- Produces（`tasks`）：
  - `pub struct TaskResult { pub request_id: u64, pub session_generation: u64, pub outcome: Box<dyn Any + Send + 'static> }`
  - `pub type TaskHandler = Box<dyn FnOnce(Box<dyn Any + Send>)>;`
  - `pub struct TaskRunner { .. }`；`new() -> Result<Self, AppError>`；`new_with_threads(worker_threads: usize) -> Result<Self, AppError>`；`allocate_request_id(&self) -> u64`；`spawn_blocking<T, F>(&self, request_id: u64, session_generation: u64, job: F) where T: Send + 'static, F: FnOnce() -> Result<T, AppError> + Send + 'static`；`drain_completed(&self) -> Vec<TaskResult>`。包装任务在运行时 await `JoinHandle` 后按泛型 `T` 产出 `Result<T, AppError>` 并装箱：`Ok(res) => res`，panic/取消（`Err(JoinError)`）→ `Err::<T, AppError>(AppError::internal("后台任务执行失败"))`；`outcome = Box::new(result)`。
  - `pub fn decode_task_outcome<T: 'static>(outcome: Box<dyn Any + Send>) -> Result<T, AppError>`（`downcast::<Result<T, AppError>>()` 成功返回其值；downcast 失败返回 `Err(AppError::internal("后台任务执行失败"))`）。
  - `pub fn deliver_task_outcome<T: 'static>(outcome: Box<dyn Any + Send>, on_done: impl FnOnce(Result<T, AppError>))`（调用 `decode_task_outcome::<T>(outcome)` 并**始终**调用 `on_done`；downcast 失败时以 `Err(AppError::internal("后台任务执行失败"))` 回落；`spawn_task` 的处理器复用该函数）。
  - `pub struct PendingTasks { .. }`；`new(session_generation: u64) -> Self`；`register(&mut self, request_id: u64, session_generation: u64, handler: TaskHandler)`（注册代际与当前不一致时忽略）；`take_handler(&mut self, result: &TaskResult) -> Option<TaskHandler>`（`result.session_generation != self.session_generation` 或未知 `request_id` 返回 `None` 并移除/丢弃对应 handler，不返回 outcome）；`reset(&mut self, new_generation: u64)`（清空全部处理器并更新代际）。
  - `#[derive(Clone)] pub struct SessionEpoch(Arc<AtomicU64>)`；`new() -> Self`（初始 0）；`current(&self) -> u64`；`bump(&self) -> u64`。
  - `pub fn is_current_login_request(page: i32, request_token: u64, current_token: u64) -> bool`（`page == PAGE_LOGIN && request_token == current_token`）。
- Produces（`AppContext` 扩展）：
  - `pub tasks: Arc<TaskRunner>`、`pub session_epoch: SessionEpoch`；`pub fn build_context(config: Config, data_dir: PathBuf, fingerprint: String) -> Result<Arc<AppContext>, AppError>`（`main.rs` 失败时打印错误并返回 `ExitCode::FAILURE`）。
- Produces（`StartupController` 扩展）：
  - 字段 `pub pending_tasks: RefCell<PendingTasks>`、`pub login_busy: Cell<bool>`、`pub login_request: Cell<u64>`、`pub toast_queue: RefCell<ToastQueue>`（Task 12 使用）。
  - `pub fn spawn_task<T, F>(self: &Rc<Self>, job: F, on_done: impl FnOnce(&Rc<StartupController>, Result<T, AppError>) + 'static)`：在 UI 线程分配 `request_id` 与当前代际；注册处理器捕获 `Weak<StartupController>` 与 `on_done`（不形成 `Rc` 环）；收到结果后 `upgrade()` 成功再调用 `deliver_task_outcome::<T>(outcome, |result| on_done(&controller, result))`（downcast 失败也调用 handler 并收到 `Err(后台任务执行失败)`）。
  - `pub fn poll_tasks(self: &Rc<Self>)`：`drain_completed` 后先收集 `Vec<(TaskHandler, Box<dyn Any + Send>)>`：对每条 result 在 `pending_tasks` 借用内调用 `take_handler(&result)`，取出则连同 `result.outcome` 收集；**释放 `RefCell` 借用后**逐个调用 `handler(outcome)`（允许回调内再次 `spawn_task`）；代际不一致或未知 id 静默丢弃；同时驱动 Toast 过期刷新（Task 12 扩展）。
  - `pub fn reset_session_epoch(&self) -> u64`：`epoch.bump()` 后 `pending_tasks.reset(new_gen)`。
  - `pub fn prepare_services(context: &AppContext) -> Result<(), AppError>`（自由函数，无 `Rc<AppState>`）：`context::ensure_services(context)?`; `context.license.sync_first_install_to_db()`; `context.license.record_boot_time()`; 返回 Ok。`StartupController::activate_services_after_database(&self)` 改为调用 `prepare_services(&self.context)?` 后 `self.app_state.refresh_close_action()`（供启动路径登录前使用，签名不变）。
- 轮询接线：`app.slint` 根 `AppWindow` 添加 `callback app-poll-tasks();` 与 `Timer { interval: 30ms; running: true; triggered => { root.app-poll-tasks(); } }`；`StartupController::wire` 绑定 `window.on_app_poll_tasks(move || controller.poll_tasks())`。轮询与 Shell 页面是否显示无关，登录页/数据库配置页期间持续工作。

- [ ] **Step 1: 写失败测试**

- `should_run_job_off_ui_thread_and_collect_result`：`new_with_threads(1)`；记录调用线程 id 与任务内线程 id，断言不同；任务返回 `Ok(42)`；轮询 `drain_completed`（循环等待至多 2s）得到 `request_id/session_generation` 一致且 `decode_task_outcome::<i32>` 为 `Ok(42)`。
- `should_map_job_panic_to_internal_error_for_non_unit_t`：任务返回类型为 `Result<i32, AppError>` 且内部 `panic!("boom")`；结果经 `deliver_task_outcome::<i32>(outcome, |result| ...)` 断言 handler 被调用一次且收到 `Err(AppError::Internal(msg))`（msg 含 `后台任务执行失败`）。
- `should_fallback_decode_bad_outcome_to_internal_error`：`deliver_task_outcome::<i32>(Box::new("wrong".to_owned()), |result| ...)` 断言 handler 仍被调用并收到 `Err(AppError::Internal(...后台任务执行失败...))`；同时 `decode_task_outcome::<i32>` 直接返回该 Err（覆盖 `spawn_task` downcast 失败回落分支）。
- `should_drop_stale_session_results_in_pending_tasks`：`PendingTasks::new(1)`；注册 gen=1 的 handler；`reset(2)`；`take_handler(&TaskResult{session_generation:1,..})` 返回 `None`；新注册 gen=2 handler 后 `take_handler(&TaskResult{request_id, session_generation:2,..})` 返回 `Some(handler)` 且调用 handler 收到 outcome；代际不匹配但 handler 仍在表内时返回 `None` 并移除该 handler。
- `should_ignore_result_without_handler`：未知 `request_id` 的 `take_handler` 返回 `None`。
- `should_discard_stale_login_request`：`is_current_login_request(PAGE_LOGIN, 2, 2)==true`；`(PAGE_LOGIN, 1, 2)==false`（旧 token）；`(PAGE_LICENSE, 2, 2)==false`（离开登录页）；`login::show` 递增 token 等价语义由该纯函数测试覆盖。
- `should_bump_session_epoch`：`SessionEpoch::new().current()==0`；`bump()==1`；克隆共享同一值，再 `bump()==2`。
- `should_prepare_services_after_database_initialization`（在 `pages/mod.rs` 测试或用 `AppContext` 临时目录）：用 `build_context(ol_core::config::defaults(), temp_dir, "test-fp")`、`DbSetupForm` + `initialize_database` 后调用 `prepare_services(&ctx)` → `ctx.auth.get().is_some()`、`ctx.db_pool.get().is_some()`、`ctx.system_config.get().is_some()`、`ctx.config_services.get().is_some()`；再次调用幂等。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-app tasks::` → FAIL。

- [ ] **Step 3: 实现**

- `TaskRunner` 使用 `tokio::runtime::Builder::new_multi_thread().worker_threads(n).enable_time().build()`（`n = 0` 用默认）；`spawn_blocking` 在 runtime 上 `tokio::task::spawn_blocking(job)`，另起轻量 async 任务等待 `JoinHandle`：`let result: Result<T, AppError> = match handle.await { Ok(result) => result, Err(_) => Err(AppError::internal("后台任务执行失败")) };` 再 `TaskResult { request_id, session_generation, outcome: Box::new(result) }` push 到 `Mutex<VecDeque<_>>`；锁中毒时返回空。
- `main.rs`：`run()` 返回类型改为 `Result<(), String>`；对 `AppWindowUi::new()`、`ui.show()`、`slint::run_event_loop_until_quit()` 等 `PlatformError` 使用 `.map_err(|error| error.to_string())?`，对 `build_context(...)` 使用 `.map_err(|error| error.to_string())?`；`main` 保持 `eprintln!("启动失败：{error}")` 与 `ExitCode::FAILURE`。
- `app.slint` 根增 `app-poll-tasks` 回调与 30ms Timer；`StartupController::wire` 绑定调用 `poll_tasks`；`shell.slint` 不单独实现任务轮询。
- `login.rs`：`submit` 在 UI 线程校验表单后，若 `controller.login_busy.get()` 为 true 则忽略；置 `login_busy=true` 并记录 `token = controller.login_request.get()`，`controller.spawn_task` 执行 `auth.authenticate(username, password)`；结果回调先校验 `is_current_login_request(window.get_page(), token, controller.login_request.get())`：为 false（旧 token/已离开登录页/重新 show）直接丢弃且不触碰 busy/错误文案；为 true 才置 `login_busy=false` 并处理：`Ok(user)` → `controller.login_succeeded(user)`；`Err(_)` → 设置 `用户名或密码错误` 并清空密码。`login::show` 执行 `controller.login_request.set(controller.login_request.get().wrapping_add(1))` 并置 `login_busy=false`；`back_to_license` 离开登录页后旧结果因 page 校验不通过被丢弃。
- `db_setup.rs`：`submit` 校验后置 `db_setup_busy=true`，`spawn_task` 执行：`initialize_database(&context.data_dir, &form)` → `prepare_services(&context)`（同一后台任务内完成，失败即返回）；UI 回调：失败 → 立即 `set_db_setup_busy(false)` + `db_setup_error_text = format!("初始化失败: {error}")`；成功 → 调用 `controller.app_state.refresh_close_action()` 并 `set_db_setup_success(true)`，**保持 `db_setup_busy=true`**，1 秒 Timer 回调中同时 `set_db_setup_success(false)`、`set_db_setup_busy(false)` 并 `login::show`（与 P0 现有实现一致；Timer 在 UI 回调中创建）；`show`/`show_repair` 进入页面时复位 busy=false。
- `shell.rs`：`logout_to_login` 与 `enforce_expiry` 调用 `controller.reset_session_epoch()`；`login_succeeded` 后 `pending_tasks.reset(epoch.current())`。
- 说明：P0 登录页/数据库配置页的同步调用改为异步属于行为保持重构；现有纯逻辑测试（`validate_login_form`、`is_dev_gesture`、`validate`、`initialize_database`）保持不变。

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-app tasks:: && cargo test -p ol-app pages::login:: && cargo test -p ol-app pages::db_setup:: && cargo build -p ol-app && cargo test --workspace` → PASS。
提交：`feat(app): add background task runner and async login/db setup`

---

### Task 10: 弹窗基础设施与通用弹窗

**Files:**
- Create: `crates/ol-app/src/dialog.rs`、`crates/ol-app/src/image_preview.rs`、`crates/ol-app/src/about.rs`、`crates/ol-app/ui/widgets/dialog_host.slint`、`crates/ol-app/ui/dialogs/message_dialog.slint`、`crates/ol-app/ui/dialogs/form_dialog_frame.slint`、`crates/ol-app/ui/dialogs/image_preview_dialog.slint`、`crates/ol-app/ui/dialogs/about_dialog.slint`、`crates/ol-app/ui/dialogs/rulegen_placeholder_dialog.slint`
- Modify: `crates/ol-app/Cargo.toml`（`slint` features 增加 `image-default-formats`）、`crates/ol-app/build.rs`（注入 `OL_RUSTC_VERSION`：执行 `rustc --version`，取首行 trim，失败回退 `"unknown"`）、`crates/ol-core/src/license_service.rs`（新增 `pub fn get_first_install_time(&self) -> Option<chrono::NaiveDateTime>`）、`crates/ol-app/src/main.rs`、`crates/ol-app/src/pages/mod.rs`（`StartupController` 新增 `dialogs: RefCell<DialogUiState>` 与 `preview_state: RefCell<PreviewState>`；`wire` 调用 `shell::bind_dialogs(self)`）、`crates/ol-app/src/shell.rs`（`bind_dialogs` 与弹窗栈辅助函数、绑定根 `on_brand_double_clicked` 打开关于）、`crates/ol-app/ui/layout/sidebar.slint`（品牌区双击回调 `brand-double-clicked`）、`crates/ol-app/ui/pages/shell.slint`（`Shell` 新增 `callback brand-double-clicked();` 并向 `Sidebar` 绑定/转发；`DialogHost` overlay 与条件渲染通用弹窗）、`crates/ol-app/ui/app.slint`（`AppWindow` 新增 `callback brand-double-clicked();` 透传 `Shell.brand-double-clicked`；**显式 import + export `DialogState`** 与 `types.slint` 的 `MessageData`/`AboutData`；探针实例化新弹窗）
- Test: `crates/ol-app/src/{dialog.rs,image_preview.rs,about.rs}` 内 `#[cfg(test)]`；`crates/ol-core/src/license_service.rs` 测试补充

**Interfaces:**
- Consumes: P0 `LicenseValidator`（`is_clock_rollback_detected/is_valid/is_trial_active/get_license_expiry/get_trial_expiry`）、`ol_core::config::defaults()`、Slint `Image::load_from_path`、`arboard`。
- Produces（`dialog`）：
  - `pub enum MessageVariant { Error, Warning, Confirm, DangerConfirm }`
  - `pub struct MessageSpec { pub variant: MessageVariant, pub title: String, pub message: String, pub detail: Option<String>, pub confirm_text: Option<String>, pub banner: Option<String> }`
    - 构造入口：`MessageSpec::error(title, message)`、`warning(title, message)`、`confirm(title, message)`、`danger_confirm(title, message, confirm_text, banner)`、`pub fn with_detail(mut self, detail: impl Into<String>) -> Self`（`Error`/`Warning` 的 detail 构造入口；detail 为 `Some("")` 时视为无 detail 或显示可折叠空详情——按非空才显示折叠按钮）。
    - `confirm_button_text(&self) -> String`：Error/Warning → `"关闭"`；Confirm → `"确认"`；Danger → 非空 `confirm_text`（`java_trim` 后非空）否则 `"确认"`。
    - `cancel_button_text(&self) -> Option<&'static str>`：Error/Warning → `None`；其余 `Some("取消")`。
    - `cancel_visible(&self) -> bool`；`banner_text(&self) -> Option<String>`：Danger → 非空 banner（`java_trim` 后非空）否则 `"此操作不可恢复"`；其余 `None`；`is_danger(&self) -> bool`；`detail_toggle_visible(&self) -> bool`（detail 非空）。
    - 按钮顺序（左→右）：普通确认「确认」「取消」；危险确认「{confirm}」「取消」；错误/警告仅「关闭」。
  - `pub fn limit_error_lines(message: &str, max_lines: usize) -> String`：按 `split('\n')` 分行并丢弃尾部空串；有效行数 `<= max_lines` 返回原 `message`；超过时返回前 `max_lines` 行以 `\n` 拼接 + `\n...共 {有效行数} 条错误`。
  - `pub enum DialogLayer { Message, SupForm, SupMtrlForm, FieldForm, UserForm, TplSupRel, TplRuleView, ImagePreview, About, RuleGenPlaceholder }`；`pub fn kind(self) -> i32`（Message=1、SupForm=2、SupMtrlForm=3、FieldForm=4、UserForm=5、TplSupRel=6、TplRuleView=7、ImagePreview=8、About=9、RuleGenPlaceholder=10；0 表示无弹窗）。
  - `pub struct DialogStack`；`new()`；`push(layer)`；`pop() -> Option<DialogLayer>`；`top() -> Option<DialogLayer>`；`contains(layer) -> bool`；`is_empty() -> bool`；`clear()`。
  - `pub struct DialogUiState { pub stack: DialogStack, pub pending_confirm: Option<Box<dyn FnOnce(&Rc<StartupController>)>> }`；`new()`。
- Produces（`image_preview`）：`MIN_ZOOM=1.0`、`MAX_ZOOM=5.0`、`ZOOM_STEP=1.15`；`pub struct PreviewState { pub zoom: f32, pub offset_x: f32, pub offset_y: f32 }`；`new()`；`pub fn fit_scale(view: (f32, f32), image: (f32, f32)) -> f32`（`min(view_w * 0.85 / img_w, view_h * 0.78 / img_h, 1.0)`，小图不放大）；`zoom_by(&mut self, factor: f32, cursor: (f32, f32), view: (f32, f32), image: (f32, f32))`（步进 1.15，clamp 1.0–5.0，光标为缩放中心）；`pan_by(&mut self, dx, dy, view, image)`；`reset(&mut self)`（zoom=1.0、偏移 0）；`clamp_offset(&mut self, view, image)`。
- Produces（`about`）：`pub struct AboutInfo { pub app_name: String, pub version: String, pub os: String, pub rust_version: String, pub license_status: String, pub expiry: String, pub first_install: String }`（`version` 为 `format!("v{}", config.app.version)`）；`pub fn license_status_text(rollback: bool, valid: bool, trial_active: bool) -> &'static str`；`pub fn os_display_name() -> String`（`std::env::consts::OS`：`"windows"→"Windows"`、`"macos"→"macOS"`、`"linux"→"Linux"`、其余原样，加 `（{ARCH}）`，如 `Windows（x86_64）`，不调用 FFI）；`pub fn local_text_of_utc(dt: DateTime<Utc>, offset_seconds: i32) -> String`；`pub fn format_timestamp(dt: NaiveDateTime) -> String`（`%Y-%m-%d %H:%M:%S`）；`pub fn first_install_text(v: Option<NaiveDateTime>) -> String`（`None` → `"—"`）；`pub fn build_about_info(config: &Config, validator: &LicenseValidator, rust_version: &str) -> AboutInfo`（`rust_version` 取 `env!("OL_RUSTC_VERSION")`；标签：`关于`、`应用名称：`、`版本：{version}`、`操作系统：`、`Rust 版本：`、`授权状态：`、`到期时间：`、`首次启动：`）。
- Produces（Slint）：
  - `export global DialogState`（定义于 `dialog_host.slint`，`ui/app.slint` 显式 import 并 `export { DialogState }`）：`in-out property <int> kind: 0; in-out property <MessageData> message; in-out property <image> preview-image; in-out property <string> image-path; in-out property <string> image-title; in-out property <float> preview-zoom: 1.0; in-out property <float> preview-offset-x: 0; in-out property <float> preview-offset-y: 0; in-out property <float> preview-image-width: 0; in-out property <float> preview-image-height: 0; in-out property <AboutData> about; in-out property <string> rulegen-body;` callbacks `message-confirm() / message-cancel() / message-detail-toggle() / image-close() / image-zoom-requested(float factor, float cursor-x, float cursor-y, float view-w, float view-h, float image-w, float image-h) / image-pan-requested(float dx, float dy, float view-w, float view-h, float image-w, float image-h) / image-reset-requested() / about-close() / rulegen-close()`。
  - `DialogHost`（`ui/widgets/dialog_host.slint`）：全尺寸 overlay，带 `@children` 插槽；内部模态遮罩 `TouchArea`（吞点击，不关闭持久弹窗）、`FocusScope`；具体弹窗作为 `@children` 条件渲染在 Host 内；`visible: DialogState.kind != 0`。置于 Shell 内容区最上层（HeaderBar 下方，HeaderBar ✕ 仍可点击；全屏时覆盖全窗口）；`DialogState.kind != 0` 时 Shell 快捷键让位；`kind` 归 0 后焦点归还 Shell 快捷层。
  - `MessageDialog`：props 读取 `DialogState.message`；ERROR/WARNING 单「关闭」按钮（默认 Enter=Escape=关闭），`detail-toggle-visible` 时提供可折叠 detail 按钮；CONFIRM 按钮从左到右「确认」「取消」（Enter=确认、Esc=取消、初始焦点确认）；DANGER_CONFIRM 红色非默认按钮在左、「取消」在右，`取消` 为默认按钮且初始焦点，Enter/Esc 均触发取消，带警示横幅；持久遮罩，点击遮罩/Esc（Esc 映射取消/关闭）不绕过按钮语义。
  - `FormDialogFrame`：props `title / width / view-mode / edit-allowed / error-text`，callbacks `confirm() / cancel() / edit-requested()`；按钮从左到右：编辑态「确认」「取消」；查看可编辑「编辑」「关闭」；纯查看仅「关闭」；Enter：编辑态=确认、查看可编辑=编辑、纯查看=关闭；Esc=取消/关闭；`@children` 承载表单体；初始焦点由具体弹窗 `init` 调用 `take-focus()`；Tab/Backtab 焦点循环由各具体弹窗根 FocusScope 实现（`focus-index` + `focus_item(i)` 按声明顺序循环调用各控件 `take-focus()`；不使用 Rust 侧 `next_focus_index` 死代码）。**单行 `Input.accepted` 必须由各业务表单弹窗接到同一默认动作**（编辑态=确认、查看可编辑=编辑、纯查看=关闭），不能只依赖根 FocusScope 的 Enter（单行 `TextInput` 会消费 Return）；多行 `TextArea` 内 Enter 不触发默认动作。
  - `ImagePreviewDialog`：**persistent=true**，标题=文件名，仅头部关闭按钮（Esc/遮罩不关闭）；无 footer；contain 适配 `min(85%, 78%, 1.0)`；`TouchArea.scroll-event` 收集 view/image 尺寸与光标后调用 `image-zoom-requested(1.15, cursor_x, cursor_y, view_w, view_h, image_w, image_h)`（滚轮反向缩放时 factor 为 `1.0/1.15`）；拖拽时按位移调用 `image-pan-requested(dx, dy, view_w, view_h, image_w, image_h)`；双击调用 `image-reset-requested()`；Slint 按 `DialogState.preview-image` 与 `preview-image-width/height`、`preview-zoom`、`preview-offset-x/y` 计算显示位置与尺寸（fit_scale*zoom，偏移钳制后的图像坐标）；图片加载失败 toast/错误 `图片预览加载失败: {msg}`。
  - `AboutDialog`：宽 420，展示 `AboutInfo` 各行（`应用名称：`/`版本：`/`操作系统：`/`Rust 版本：`/`授权状态：`/`到期时间：`/`首次启动：`），底部「关闭」按钮；`RuleGenPlaceholderDialog`：宽 480，标题 `从图生成 · 规则配置`，正文 `DialogState.rulegen-body`，单「关闭」按钮。
  - Sidebar 品牌双击回调链：`Sidebar` 品牌区双击触发 `callback brand-double-clicked()` → `Shell` 声明并转发 `callback brand-double-clicked()` → `AppWindow` 声明并转发 `callback brand-double-clicked()`；`shell.rs` 在 `bind_dialogs` 中绑定 `window.on_brand_double_clicked(move || open_about(&controller))`。
- Produces（`shell` 辅助函数）：
  - `pub fn bind_dialogs(controller: &Rc<StartupController>)`（绑定 `DialogState` 全部回调含预览缩放/平移/复位、根 `AppWindow.brand-double-clicked` → `open_about`）；`pub fn open_layer(controller: &Rc<StartupController>, layer: DialogLayer)`（push 栈并同步 `DialogState.kind`）；`pub fn close_top_dialog(controller: &Rc<StartupController>)`（pop 栈并同步 `kind`/清 pending_confirm）；`pub fn open_message(controller: &Rc<StartupController>, spec: MessageSpec, on_confirm: Option<Box<dyn FnOnce(&Rc<StartupController>)>>)`；`pub fn open_image_preview(controller: &Rc<StartupController>, path: &Path)`（`slint::Image::load_from_path` 成功后取 `image.size()` 的宽高，初始化 `PreviewState::new()`，写入 `preview-image`/`preview-image-width`/`preview-image-height`/`preview-zoom=1.0`/偏移 0/image-title=文件名/image-path，再 `open_layer(ImagePreview)`；加载失败 toast `图片预览加载失败: {msg}` 并返回）；`pub fn open_about(controller: &Rc<StartupController>)`；`pub fn open_rulegen_placeholder(controller: &Rc<StartupController>, body: &str)`。业务弹窗（SupForm/SupMtrlForm/FieldForm/UserForm/TplSupRel/TplRuleView）全部经 `open_layer`/`close_top_dialog` 走同一栈；消息确认先关闭弹窗再执行回调。PreviewState 接线：`StartupController` 新增 `preview_state: RefCell<PreviewState>` 持有当前缩放/平移状态（也可随 `DialogUiState` 保存）；`image-zoom-requested` 回调调用 `preview_state.borrow_mut().zoom_by(factor, (cursor_x,cursor_y), (view_w,view_h), (image_w,image_h))` 后回写 `preview-zoom/preview-offset-x/preview-offset-y`；`image-pan-requested` 调用 `pan_by` 后回写偏移；`image-reset-requested` 调用 `reset()` 后回写；确保 `PreviewState` 在生产路径真实使用、无 dead_code。

- [ ] **Step 1: 写失败测试**

- `dialog.rs`：
  - `should_build_message_specs_with_exact_buttons_and_banner`：Error → 确认按钮 `"关闭"`、`cancel_button_text()==None`、无横幅；Warning 同；Confirm → `"确认"`/`Some("取消")`；DangerConfirm 自定义 `删除`/`此操作不可恢复` → `"删除"`、`Some("取消")`、`Some("此操作不可恢复")`、`is_danger`；Danger 传空/空白 confirm/banner → 回落 `"确认"`/`"此操作不可恢复"`。
  - `should_attach_detail_and_toggle_visibility`：`error("操作失败","摘要").with_detail("堆栈")` → `detail_toggle_visible()==true`、`detail==Some("堆栈")`；无 detail 或 `Some("")` → `false`。
  - `should_limit_error_lines_with_summary_and_drop_trailing_empty`：20 行以内原样；25 行 → 前 20 行 + `\n...共 25 条错误`；`"a\nb\n\n"`（2 有效行）不截断；25 有效行 + 尾部多个空行 → 计数 25。
  - `should_push_and_pop_dialog_layers_in_order`：push Message → SupForm → 顶部 SupForm、`kind()==2`；pop → Message；pop → 空；`contains` 正确；`clear` 清空；所有 `DialogLayer::kind()` 映射断言 1..10。
- `image_preview.rs`：
  - `should_fit_image_contain_within_85_percent_by_78_percent_and_cap_small`：view 1000×800、image 1000×1000 → `fit_scale == 0.624`；小图 view 1000×800、image 200×100 → `min(4.25, 6.24, 1.0) == 1.0`；竖图断言。
  - `should_clamp_zoom_between_one_and_five`：`zoom_by(10.0)` 后 `zoom == 5.0`；`zoom_by(0.01)` 后 `zoom == 1.0`。
  - `should_zoom_around_cursor_and_reset_on_double_click`：以非中心光标放大后光标下的图像点保持不动（误差 < 0.01）；`reset()` 后 `zoom==1.0`、偏移 0。
  - `should_clamp_pan_within_bounds`：放大后大位移拖拽，偏移被钳制在图像边界内；zoom==1.0 时偏移恒为 0。
- `about.rs`：
  - `should_format_license_status_texts`：回拨优先 → `检测到系统时间异常，试用不可用`；有效 → `正式授权`；试用 → `试用`；否则 → `未激活 / 已过期`。
  - `should_format_os_display_name`：`os_display_name()` 以 `Windows（`/`Linux（`/`macOS（` 之一开头并含当前 `ARCH`（Windows 环境断言 `Windows（` 前缀与 `）` 结尾）。
  - `should_format_expiry_and_first_install`：`local_text_of_utc(2026-12-31T16:00:00Z, +8*3600) == "2027-01-01 00:00:00"`；`format_timestamp` 输出 `yyyy-MM-dd HH:mm:ss`；`first_install_text(None) == "—"`。
  - `should_build_about_info_with_rust_version`：用测试 `LicenseValidator`（`new_with_pubkey` + 固定时钟/内存 store，参考既有测试夹具）与 `ol_core::config::defaults()` 构建，断言 `app_name=="图码通"`、`version=="v1.0.0"`、`rust_version` 非空且不含换行、授权状态/到期/首次启动与状态一致。
- `license_service.rs`：`should_expose_first_install_time`：首装写入后 `get_first_install_time()` 返回 Some；无记录返回 None。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-app dialog:: && cargo test -p ol-app image_preview:: && cargo test -p ol-app about:: && cargo test -p ol-core license_service::` → FAIL。

- [ ] **Step 3: 实现**

- `license_service.rs` 增加 `pub fn get_first_install_time(&self) -> Option<NaiveDateTime> { self.earliest_first_install() }`（保持既有私有方法不变）。
- `build.rs`：在 `main` 开头用 `std::process::Command::new("rustc").arg("--version")` 获取输出，取首个非空行 `trim()`，`println!("cargo:rustc-env=OL_RUSTC_VERSION={}", line)`，失败写 `"unknown"`；`about.rs` 用 `env!("OL_RUSTC_VERSION")`；`os_display_name` 不调用 FFI。
- `dialog.rs` / `image_preview.rs` / `about.rs` 按 Interfaces 纯逻辑实现。
- Slint：`DialogHost` 提供全尺寸 overlay + `@children`；`ui/app.slint` 显式 `import { DialogState } ...; export { DialogState }`；Shell 在 `DialogHost` 内条件渲染 `DialogState.kind == 1`（MessageDialog）、`== 8`（ImagePreviewDialog）、`== 9`（AboutDialog）、`== 10`（RuleGenPlaceholder）；Task 13–18 在 Shell 的同一 `DialogHost` 内追加各自业务弹窗分支。样式统一用 `Theme`；弹窗根 `FocusScope` 处理 Esc/Enter/Tab 并设置 `accessible-role: region` + `accessible-label: title`；具体弹窗在 `init` 中设置初始焦点；各弹窗根 FocusScope 以 `focus-index` + `focus_item(i)` 实现 Tab/Shift+Tab 首尾循环（调用控件 `take-focus()`）；各业务弹窗把单行 `Input.accepted` 接到默认动作（确认/编辑）。
- Sidebar 品牌双击链：`sidebar.slint` 品牌区双击触发 `Sidebar.brand-double-clicked` → `shell.slint` 的 `Shell.brand-double-clicked` → `app.slint` 的 `AppWindow.brand-double-clicked`；`shell.rs` 在 `bind_dialogs` 中绑定根回调打开 `AboutDialog`。
- `shell.rs` 维护 `DialogUiState` 与 PreviewState 接线；`StartupController::wire` 增加 `shell::bind_dialogs(self)`；所有弹窗打开关闭统一走 `open_layer`/`close_top_dialog` 并同步 `DialogState.kind`；`MessageDialog` 确认先关闭弹窗再执行回调（与源一致）；`open_image_preview` 加载图片后写入 `DialogState.preview-image` 等字段，`image-zoom-requested`/`image-pan-requested`/`image-reset-requested` 调用 `PreviewState::{zoom_by, pan_by, reset}` 并回写 `preview-zoom`/`preview-offset-x`/`preview-offset-y`；加载失败 toast `图片预览加载失败: {msg}` 并丢弃；`close_top_dialog`/`image-close` 关闭后清理预览图属性可选。

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-app dialog:: && cargo test -p ol-app image_preview:: && cargo test -p ol-app about:: && cargo test -p ol-core license_service:: && cargo build -p ol-app && cargo test --workspace` → PASS。
提交：`feat(app): add dialog host, message/form/image-preview/about dialogs`

---

### Task 11: PaginatedTableView 视图模型与 Slint 组件

**Files:**
- Create: `crates/ol-app/src/table.rs`、`crates/ol-app/ui/widgets/paginated_table.slint`
- Modify: `crates/ol-app/src/main.rs`（`mod table;`）、`crates/ol-app/ui/app.slint`（探针实例化）
- Test: `crates/ol-app/src/table.rs` 内 `#[cfg(test)]`

**Interfaces:**
- Consumes: Task 1 `ol_core::paging::{PageQuery, SortSpec, PageResult, PAGE_SIZE_OPTIONS, DEFAULT_PAGE_SIZE}`、Task 8 `PopupMenu`/`EllipsisText`/`ComboBox`/`types.slint`、`context_menu::ContextMenuState`、`slint_ids::{to_slint_id, from_slint_id}`、Slint 内置 `Tooltip`。
- Produces（`table`）：
  - `pub enum CellAlign { Left, Center, Right }`；`pub enum CellKind { Text, Enabled, DateTime, Number, Status, Link }`
  - `pub struct TableColumnSpec { pub key: String, pub title: String, pub min_width: u32, pub align: CellAlign, pub kind: CellKind, pub sortable: bool }`
  - `pub enum SelectionState { None, Partial(usize), All }`（`Partial(n)` 表示当前页已选中 `n` 行）
  - `pub struct PagedTableState`；`new() -> Self`（page 0/size 20/无排序/无筛选/空选中）；`set_filter(&mut self, key: &str, value: Option<&str>)`（`java_is_blank` 等价清除；重置 page 0 并清空选中）；`query(&self) -> PageQuery`；`request_page(&mut self, page_index: u32) -> bool`（`page_index >= total_pages` 或与当前相同忽略返回 false，与源 `goToPage` 一致；有效变化则切换并清空选中返回 true）；`request_page_size(&mut self, page_size: u32) -> bool`（仅接受 10/20/50/100；变化才 true，重置 page 0 并清空选中）；`cycle_sort(&mut self, key: &str) -> bool`（无排序/其他列 → 该列升序；同列升序 → 降序；同列降序 → 无排序；重置 page 0 并清空选中）；`apply_result(&mut self, page_ids: Vec<i64>, total_elements: i64) -> Option<u32>`（更新 `page_ids/total_elements/total_pages = max(ceil,1)`；**每次调用均清空选中（对齐源 `loadCurrentPage`）**；若 `page_ids` 为空且 `page_index > 0`，则 `page_index = min(total_pages-1, page_index-1)` 并返回 `Some(new_page)` 供调用方回退重查；否则 None）；`jump_to_page(&mut self, input: &str) -> bool`（trim 解析 1-based 整数；非法/非正/越界忽略返回 false；有效且页码变化则跳转、清空选中、返回 true）；`toggle_row(&mut self, id: i64)`；`toggle_all(&mut self)`（All → 移除当前页全部；否则选中当前页全部）；`selection_state(&self) -> SelectionState`；`selection_text(&self) -> String`（`"未选中"` 或 `"已选中 N 项"`）；`selected_ids(&self) -> Vec<i64>`；`clear_selection(&mut self)`；只读访问器 `page_index()/page_size()/total_pages()/total_elements()/sort()/page_ids()`。
  - `pub fn format_enabled(enabled: bool) -> &'static str`（`"已启用"`/`"已禁用"`）。
- Produces（Slint `PaginatedTableView`）：
  - 结构：`export struct TableColumn { key: string, title: string, min-width: int, align: int, kind: int, sortable: bool }`；`export struct TableCell { text: string, kind: int }`；`export struct TableRow { id: int, selected: bool, cells: [TableCell] }`。
  - props：`columns / rows / total-elements / page-index / page-size / total-pages / selection-text / select-all-state(0/1/2) / sort-key / sort-asc / loading / empty-text / allow-edit / allow-copy / edit-label="编辑" / copy-label="复制" / row-height=32px`。
  - callbacks：`select-row(int) / select-all() / sort-requested(string) / page-requested(int) / page-size-changed(int) / jump-requested(string) / row-view(int) / row-edit(int) / row-copy(int) / cell-link-clicked(int, int)`。
  - 行为：首列勾选 40px（表头三态框：未选/部分/全选）；业务列按 `min-width` 权重平铺（`horizontal-stretch: col.min-width`），支持横向滚动；行高 32px；启用列按 `已启用/已禁用` 配色显示；双击行触发 `row-view(id)`；右键行打开根内绝对定位 `PopupMenu`（有 `allow-edit` 显示「编辑」、`allow-copy` 显示「复制」；无可用项不弹）：右键处理用 `context_menu::ContextMenuState::open(items, x, y)` 初始化菜单，键盘上/下调用 `move_selection`、Enter 调用 `activate`、Esc 调用 `close`，Slint `PopupMenu` 的 `selected`/可见性由该状态驱动（`ContextMenuState` 在生产路径被真实消费）；`Link` 单元格文字主色可点击（`cell-link-clicked`）；截断文本用 `EllipsisText` 500ms Tooltip；底栏左 `selection-text`，右 `共 N 条`、每页下拉 10/20/50/100、首页/上页、`第 X / Y 页`、下页/尾页、页码输入（Enter 触发 `jump-requested`）+「跳转」按钮；加载中显示骨架行；空态显示 `empty-text`；键盘可达、焦点环、`accessible-role: table` 及行/勾选/按钮标签。
  - 约定：页面回调收到事件后更新 `PagedTableState`，仅当返回 true 或 `apply_result` 返回 `Some` 时触发重查；选中变化同步刷新行 `selected` 与底栏文案；行 id 经 `to_slint_id` 转换。

- [ ] **Step 1: 写失败测试**

- `table.rs`：
  - `should_default_to_first_page_and_twenty_items`：`new()` 后 `query()` 为 page 0/size 20/sort None/空 filters；`selection_text()=="未选中"`。
  - `should_cycle_sort_asc_desc_none_and_reset_page_and_selection`：先翻到第 2 页并选中 1 行；`cycle_sort("code")` → 升序、page 0、选中清空；再次 → 降序；第三次 → None（回到默认排序）；每次返回 true；切换到另一列立即升序。
  - `should_clear_selection_on_page_and_page_size_change`：`request_page_size(50)` 重置 page 0、清空选中并返回 true；同值返回 false；非法页大小（30）忽略返回 false；`request_page(1)` 需 `total_pages >= 2`（先 `apply_result` 造 41 条）；越界页码（如 total_pages=3 时请求 3）忽略返回 false 且页码不变。
  - `should_clear_selection_on_every_reload_and_fallback_when_page_emptied`：`apply_result((1..=20).collect(), 41)` → total_pages 3（page 0）；`request_page(2)`（第 3 页，仅剩 1 条）；选中一行；正常重载第 3 页 `apply_result(vec![41], 41)` → 返回 None、`page_index()==2`、选中清空；再选中 1 行后 `apply_result(vec![], 40)`（第 3 页唯一行被删空，剩 40 条 → 2 页）→ 返回 `Some(1)`、`page_index()==1`、选中清空；再 `apply_result((1..=20).collect(), 40)` 正常重载返回 None 且选中仍空；另一状态 `apply_result(vec![1], 41)` 后 `request_page(2)`，`apply_result(vec![], 0)` → 返回 `Some(0)`（total=0 回退到第 0 页）；新状态 page 0 `apply_result(vec![], 0)` → 返回 None；page 0 正常重载也清空选中。
  - `should_jump_to_page_with_one_based_input`：先 `apply_result((1..=20).collect(), 41)` 建立 `total_pages == 3`；`jump_to_page("2")` 跳到 page 1 返回 true；`jump_to_page(" 3 ")` 到 page 2 返回 true；`"0"`、`"-1"`、`"abc"`、`""`、`"4"` 返回 false 且页码不变；跳当前页返回 false。
  - `should_track_tri_state_selection_and_text`：初始 `SelectionState::None`；选中 1 行 → `Partial(1)`/`已选中 1 项`；`toggle_all` → `All`/`已选中 3 项`；再次 `toggle_all` → `None`/`未选中`；`selected_ids()` 排序稳定；`set_filter` 清空选中并重置 page 0。
  - `should_format_enabled_cell`：`format_enabled(true)=="已启用"`、`false=="已禁用"`。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-app table::` → FAIL。

- [ ] **Step 3: 实现**

按 Interfaces 实现 `table.rs`；`PaginatedTableView` 使用 `Flickable + VerticalLayout` 渲染固定行高行；表头三态框为自定义 Rectangle（`accessible-role: checkbox`、`accessible-label: "全选当前页"`）；页码输入使用 `TextInput` + Enter；排序点击表头仅在 `sortable` 时发出 `sort-requested(col.key)`；列头显示 `▲/▼` 指示当前排序列；`PopupMenu` 作为组件根 Rectangle 的最后一个子元素，右键事件记录相对根坐标并通过 `ContextMenuState::open` 打开菜单，键盘上下/Enter/Esc 通过 `move_selection`/`activate`/`close` 驱动 `PopupMenu` 的 `selected` 与选择回调（`ContextMenuState` 被生产代码真实消费）。

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-app table::` → PASS；`cargo build -p ol-app` → 成功；`cargo test --workspace` → PASS。
提交：`feat(app): add paginated table state model and Slint table widget`

---

### Task 12: 会话域、页面宿主、权限守卫、页面缓存与导航拼音搜索

**Files:**
- Create: `crates/ol-app/src/page_host.rs`、`crates/ol-app/src/ports.rs`、`crates/ol-app/src/pages/factory.rs`、`crates/ol-app/ui/pages/{sup.slint,sup_mtrl.slint,field.slint,label_tpl.slint,user.slint,database_query.slint,system_config.slint}`（本任务先建占位组件，后续页面任务填充）
- Modify: `Cargo.toml`（workspace 增加 `pinyin = "=0.10.0"`）、`crates/ol-app/Cargo.toml`（引入 `pinyin`）、`crates/ol-app/src/nav.rs`（新增 `class_name`/`search_keywords`/`accessible_page` 与拼音搜索，复用已有 `can_access`/`is_admin_only`，不改签名）、`crates/ol-app/src/shell.rs`（含 `reset_page_globals`）、`crates/ol-app/src/context.rs`（`ConfigServices`、`watch_port`、`printer_lister` 字段与 `ensure_services` 填充；保留 auth 早退并同调用填全部）、`crates/ol-app/src/pages/mod.rs`、`crates/ol-app/src/main.rs`（`mod page_host; mod ports;`）、`crates/ol-app/ui/pages/shell.slint`（内容区按 `current-page` 渲染页面组件与 200ms 淡入；接入 `DialogHost` 与 `ToastHost`）、`crates/ol-app/ui/app.slint`（显式 import + export `ToastState`、`types.slint` 的 `ToastItem`，导入/重导出页面全局与占位）
- Test: `crates/ol-app/src/page_host.rs`、`crates/ol-app/src/nav.rs`、`crates/ol-app/src/shell.rs` 内 `#[cfg(test)]`

**Interfaces:**
- Consumes: Task 2–7 服务（构造 `ConfigServices`）、Task 8 `toast::{ToastQueue, ToastKind}`、Task 9 `SessionEpoch`/`PendingTasks`/`TaskRunner`、Task 10 `DialogHost`/`DialogUiState`/`DialogStack`、Task 11 `PaginatedTableView`、P0 `AppContext::{ensure_services, db_pool, system_config, auth}`、`StartupController`、`ShellState`、`PageId::{index,title,is_admin_only}`、`nav::can_access`。
- Produces（`ol-app::ports`）：
  - `pub trait FolderWatchPort: Send + Sync { fn is_watching(&self) -> bool; fn start(&self, dir: &Path) -> Result<(), AppError>; fn stop(&self); }`
  - `pub struct UnavailableFolderWatch;`（`is_watching=false`、`start` 返回 `Err(AppError::internal("文件夹监控模块尚未接入"))`、`stop` 无操作；P2 替换为真实监控端口）
  - `pub trait PrinterLister: Send + Sync { fn list_printer_names(&self) -> Vec<String>; }`；`pub struct EmptyPrinterLister;`（返回空；P3a 替换）
- Produces（`ol-app::context`）：
  - `pub struct ConfigServices { pub tpl: Arc<OcrLabelTplService>, pub sup: Arc<OcrLabelSupService>, pub sup_mtrl: Arc<OcrLabelSupMtrlService>, pub field: Arc<OcrLabelFieldService>, pub user: Arc<UserService>, pub database_query: Arc<DatabaseQueryService> }`
  - `AppContext` 新增：`pub config_services: OnceLock<Arc<ConfigServices>>`、`pub watch_port: Arc<dyn FolderWatchPort>`、`pub printer_lister: Arc<dyn PrinterLister>`；`pub fn build_context_with_ports(config: Config, data_dir: PathBuf, fingerprint: String, watch_port: Arc<dyn FolderWatchPort>, printer_lister: Arc<dyn PrinterLister>) -> Result<Arc<AppContext>, AppError>`（`build_context` 委托默认 `UnavailableFolderWatch`/`EmptyPrinterLister`）。`ensure_services` 早退条件改为 `if context.auth.get().is_some() && context.config_services.get().is_some() { return Ok(()); }`，并在同一次调用中填充 `db_pool`/`system_config`/`auth`/`config_services`（Tpl 服务接收 `Arc<SystemConfigService>`；`auth` 最后写入），确保不会出现 auth 已设置而 config_services 为空。
- Produces（`ol-app::nav`）：
  - 保留既有 `can_access(role, page)`、`PageId::is_admin_only`、`NavItem`（无 `admin_only` 字段）。
  - `PageId::class_name(self) -> &'static str`：`OcrMatchView`、`OcrLabelTplView`、`OcrLabelSupView`、`OcrLabelSupMtrlView`、`OcrLabelFieldView`、`OcrLogView`、`PrinterTplView`、`PrinterQueryView`、`UserManageView`、`DatabaseQueryView`、`SystemConfigView`。
  - `PageId::search_keywords(self) -> &'static [&'static str]`：`SystemConfig` → `&["sys"]`，其余 `&[]`。
  - `pub fn accessible_page(role: Role, page: PageId) -> Option<PageId>`（`if can_access(role, page) { Some(page) } else { None }`）。
  - `search_items(role, query)` 保持签名；对 `nav_tree(role)` 中每个页面匹配：`lower(query)` 非空时，任一命中即包含（忽略大小写包含）：标题、类名、搜索关键词、标题/类名/关键词的拼音全拼与首字母；空查询返回全部可见页面。拼音只导入 `use pinyin::ToPinyin;`（`plain()` 是 `Pinyin` 结构体固有方法，不额外 `use pinyin::Pinyin` 以免触发 unused_imports；`pinyin = "=0.10.0"`，默认 `plain` 特性）：全拼 = 逐字符 `if let Some(py) = ch.to_pinyin() { push_str(py.plain()) } else { push(ch) }` 后整体小写；首字母 = 仅中文（`ch.to_pinyin().is_some()`）取 `py.plain()` 首字符小写拼接。权限过滤沿用 `nav_tree(role)` 结果。
- Produces（`ol-app::page_host`）：
  - `pub fn is_cacheable(page: PageId) -> bool`（`OcrMatch`、`OcrLabelTpl`、`PrinterTpl` 为 true，其余 false）。
  - `pub trait PageController: Any { fn activate(&self); fn as_any(&self) -> &dyn Any; }`
  - `pub struct PageCache<T> { .. }`；生产方法 `new()`；`get_or_insert_with(&mut self, page: PageId, create: impl FnOnce() -> T) -> &T`；`remove(&mut self, page: PageId) -> Option<T>`；`get(&self, page: PageId) -> Option<&T>`；`clear(&mut self)`；仅测试使用的方法标注 `#[cfg(test)]`：`insert(&mut self, page: PageId, value: T) -> Option<T>`、`len(&self) -> usize`、`is_empty(&self) -> bool`（避免 `clippy --all-targets -- -D warnings` 报 dead_code；shell 测试在 `#[cfg(test)]` 下可用）。
- Produces（`ol-app::pages::factory`）：
  - `pub fn create(controller: &Rc<StartupController>, page: PageId) -> Option<Rc<dyn PageController>>`（本任务对 7 个 P1 页面返回 `None` 占位；后续页面任务各自填充分支；`OcrMatch/OcrLog/PrinterTpl/PrinterQuery` 返回 `None` 显示「页面施工中」）。
- Produces（`ol-app::shell` 变更）：
  - `ShellState { pub role: Role, pub current_page: Option<PageId>, pub cache: PageCache<Rc<dyn PageController>> }`（去掉 `Clone/Debug` 派生或手写）；`set_current_page(&mut self, page: PageId) -> bool` 与 `select_page(&mut self, page: PageId) -> bool` 均为**纯权限校验 + 设置当前页，不触碰缓存**（`select_page` 委托 `set_current_page`）。
  - `pub fn with_page<T: PageController + 'static, R>(state: &ShellState, f: impl FnOnce(&T) -> R) -> Option<R>`（纯函数，不依赖 `StartupController`）：取 `state.current_page` 与 `state.cache.get(page)`，`as_any().downcast_ref::<T>()` 成功则调用 `f`。
  - `pub fn with_current_page<T: PageController + 'static, R>(controller: &StartupController, f: impl FnOnce(&T) -> R) -> Option<R>`：借用 `controller.shell` 调用 `with_page`；Task 13–20 的 `bind` 回调统一使用该入口（以闭包形式访问 `&T`，不返回 `Rc<T>`）。
  - 带 controller 的自由函数 `pub fn activate_page(controller: &Rc<StartupController>, page: PageId) -> bool`：先 `state.select_page(page)`（失败返回 false），离开非缓存页时 `cache.remove(previous)`，调用 `factory::create(controller, page)`：`Some(instance)` 则 `cache.get_or_insert_with(page, || instance).activate()`，`None` 不缓存；更新 `shell-current-page`/`shell-page-title`；页面切换以 200ms 透明度淡入。
  - 缓存页 `activate()` 首次加载后幂等：页面控制器以 `loaded: Cell<bool>` 标记，`activate` 仅在未加载时发起加载；重复激活不重置状态（非缓存页每次重建重新加载）。
  - Toast 接入：`StartupController` 持有 `toast_queue: RefCell<ToastQueue>`，`pub fn toast(&self, kind: ToastKind, message: impl Into<String>)` 推入队列并刷新 `ToastState.items`（id 经 `toast_id_to_slint`）；根 `poll_tasks()` 同时驱动 `toast_queue.expire(Instant::now())` 并刷新 `ToastState.items`；`pub fn bind_toast(controller)` 绑定 `ToastState.dismiss/hover-pause`。
  - `pub fn bind_pages(controller: &Rc<StartupController>)`：各页面 `bind` 的汇总入口（本任务为空函数；Task 13–20 在 `shell::bind_pages` 内注册各自 `xxx::bind(controller)`）；`shell::bind` 统一调用 `bind_toast`、`bind_pages`（`bind_dialogs` 已在 Task 10 由 `StartupController::wire` 接入）。
  - 会话清理：`enter`/`logout_to_login`/`enforce_expiry` 清空 `ShellState`（缓存、编辑态）、弹窗栈（`close` 全部/`DialogState.kind=0`）、Toast（清空队列与 `ToastState.items`）、待处理任务（`reset_session_epoch()`），调用 `context.watch_port.stop()`，并调用统一 `pub fn reset_page_globals(window: &AppWindow)` 重置所有已知页面全局状态（各页面列表/详情/编辑草稿/表单/错误/loading/选中/弹窗 flag 等回到默认值，防止重登短暂显示旧会话数据）；保留 P0 `reset_shell_properties` 与全屏复位；单窗口清状态，不销毁重建窗口。`reset_page_globals` 在 Task 12 先重置通用/占位状态，各页面任务新增全局时同步追加本页重置逻辑。
  - Slint：`shell.slint` 内容区按 `current-page` 渲染 `SupPage`/`SupMtrlPage`/`FieldPage`/`LabelTplPage`/`UserPage`/`DatabaseQueryPage`/`SystemConfigPage`，其余显示「页面施工中」；`DialogHost` 置于内容区最上层（HeaderBar 下方），`ToastHost` 位于 `DialogHost` 之上；Shell 快捷键在 `DialogState.kind != 0` 时让位。
  - P0 `shell.rs` 测试需按新语义改写并补充：
    - `should_reset_session_on_logout`（插入 dummy 页面后 reset：session None、current_page None、cache empty、role Operator）
    - `should_reject_admin_page_when_operator_selects`（`select_page(UserManage)` false、当前页不变、cache 不包含）
    - `should_allow_admin_pages_when_admin_selects`（Admin `select_page(UserManage)`/`select_page(DatabaseQuery)` 均 true，`current_page==Some(DatabaseQuery)`，`cache.is_empty()`（select_page 不碰缓存））
    - `should_allow_operator_to_select_system_config`
    - `should_not_leave_unauthorized_page_on_current_page_set`
    - 新增 `should_clear_page_cache_on_reset`、`should_downcast_current_page_controller`（使用 `with_page` 与 ShellState/PageCache + Dummy 页面）。`reset_page_globals` 的界面行为由 Task 21 冒烟与各页面全局默认值保证（不构造真实 `AppWindow` 做单测）。

- [ ] **Step 1: 写失败测试**

- `nav.rs`：
  - `should_allow_system_config_for_operator_and_deny_admin_pages`：`accessible_page(Operator, SystemConfig)==Some(SystemConfig)`；`accessible_page(Operator, UserManage)==None`、`accessible_page(Operator, DatabaseQuery)==None`；`accessible_page(Admin, UserManage)==Some(UserManage)`；`accessible_page(Operator, Sup)==Some(Sup)`；既有 `can_access`/`is_admin_only` 测试保持通过。
  - `should_search_by_title_class_keyword_and_pinyin`：
    - `search_items(Role::Admin, "dayin")` 与 `"dy"` 均含 `(打印管理, PrinterTpl)` 与 `(打印管理, PrinterQuery)`（标题“打印模板/打印机查询”拼音全拼/首字母）；
    - `search_items(Role::Admin, "sys")` 仅含 `(系统管理, SystemConfig)`；
    - `search_items(Role::Admin, "OcrMatchView")` 与 `"ocrmatchview"` 均含 `(智标OCR, OcrMatch)`；
    - `"DAYIN"` 大小写忽略；`search_items(Operator, "UserManageView")` 为空且 Operator 结果不含 UserManage/DatabaseQuery；空查询返回全部可见页（Operator 9 个）。
  - `should_expose_page_class_names_and_keywords`：逐页断言 `class_name` 与 `search_keywords`（SystemConfig `["sys"]`，其余空）。
- `page_host.rs`：
  - `should_cache_cacheable_pages_and_rebuild_others`：用 `PageCache<u32>` 与计数器闭包；`OcrLabelTpl` 第二次 `get_or_insert_with` 不调用闭包；`Sup` 经 `remove` 后再次创建调用闭包；`insert`/`clear` 后为空；`is_cacheable` 集合断言（`OcrMatch/OcrLabelTpl/PrinterTpl` 为 true，其余 8 页 false）。
  - `should_downcast_current_page_controller`：不构造 `StartupController`；构造 `ShellState` 并 `PageCache<Rc<dyn PageController>>` 插入 DummyA/DummyB（`#[cfg(test)]` `insert`），设置 `current_page` 后调用 `with_page(&state, |p: &DummyA| ...)`：A 为当前页返回 `Some`、切到 B 返回 `None`、`with_page(&state, |p: &DummyB| ...)` 返回 `Some`；`activate` 计数正确。
- `shell.rs`：按 Interfaces 列出的 6 个测试改写/新增；`should_reset_session_on_logout` 通过 `state.cache.insert(PageId::OcrMatch, dummy)` 准备缓存后断言清空。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-app page_host:: && cargo test -p ol-app nav:: && cargo test -p ol-app shell::` → FAIL。

- [ ] **Step 3: 实现**

- `ports.rs` 与 `context.rs` 字段/`build_context_with_ports`；`ensure_services` 早退条件同时检查 `auth` 与 `config_services`（`auth` 最后写入，避免半填充状态）并一次填全部。
- `nav.rs`：新增 `class_name`/`search_keywords`/`accessible_page`，改造 `search_items` 仅 `use pinyin::ToPinyin;`（`char.to_pinyin()` + `plain()`）；既有 `nav_tree`/`can_access`/`NavItem` 不动。
- `page_host.rs` 纯逻辑；`shell.rs`：`with_page`/`with_current_page`、`activate_page`、`bind_toast`、`bind_pages`、`reset_page_globals`、会话清理；`select_page` 回调改调 `activate_page`；缓存页 `activate()` 首次加载后幂等（未加载才发起加载，重复激活不重置）。
- `shell.rs` 的 `ShellState::select_page` 退化为纯权限+当前页；测试按上文改写。
- `shell.slint` 内容区按 `current-page` 条件渲染页面占位组件并加 200ms 淡入；`DialogHost`/`ToastHost` 布局；本任务创建的 7 个页面 Slint 文件仅含最小占位组件（显示页面标题与「页面施工中」），保证 `shell.slint` 可编译；后续任务替换其内容并新增对应全局状态。

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-app page_host:: && cargo test -p ol-app nav:: && cargo test -p ol-app shell:: && cargo build -p ol-app && cargo test --workspace` → PASS。
提交：`feat(app): add page host, session cache, access guards and pinyin navigation search`

---

### Task 13: 供应商管理页（含 Excel 导入与模板导出）

**Files:**
- Create: `crates/ol-app/src/pages/sup.rs`、`crates/ol-app/src/pages/import_flow.rs`、`crates/ol-app/ui/dialogs/sup_form_dialog.slint`
- Modify: `crates/ol-app/ui/pages/sup.slint`（替换占位）、`crates/ol-app/src/pages/factory.rs`、`crates/ol-app/src/pages/mod.rs`（`pub mod sup; pub mod import_flow;`）、`crates/ol-app/src/shell.rs`（`bind_pages` 注册 `sup::bind(controller)`；`DialogHost` 分支 `kind == 2` 渲染 `SupFormDialog`）、`crates/ol-app/ui/pages/shell.slint`（`DialogHost` 渲染 `SupFormDialog`）、`crates/ol-app/ui/app.slint`（导入/重导出 `SupPageState`/`SupFormState`）
- Test: `crates/ol-app/src/pages/sup.rs` 与 `crates/ol-app/src/pages/import_flow.rs` 内 `#[cfg(test)]`

**Interfaces:**
- Consumes: `ol_core::excel::{parse_sup_workbook, write_sup_template, SupImportRow}`、`OcrLabelSupService::{page, save, delete, import_all, find_by_id}`、`model::{normalize_trimmed_text, OcrLabelSup}`、`javacompat::str::java_is_blank`、Task 9 `StartupController::spawn_task`、Task 10 `shell::{open_layer, close_top_dialog, open_message}`、Task 11 `PagedTableState`、Task 12 `shell::with_current_page`、Task 8 `toast`/`PopupMenu`/`slint_ids`、`rfd::FileDialog`。
- Produces（`pages::import_flow`，Task 14 复用，契约一致）：
  - `pub enum ImportTaskResult<S> { Summary(S), ParseErrors(String), FileError(String) }`
  - `pub fn run_import_task<T, S>(path: &Path, parse: impl FnOnce(&[u8]) -> Result<(Vec<T>, Vec<String>), AppError>, import: impl FnOnce(&[T]) -> Result<S, AppError>) -> ImportTaskResult<S>`：读文件失败 → `FileError(msg)`；`parse` 返回 `Err(AppError::Business(_, msg))`/`Err(AppError::Internal(msg))` → `FileError(msg)`；`parse` 返回 `errors` 非空 → `ParseErrors(errors.join("\n"))`（不调用 `import`）；`import` 返回 `Err(AppError::Business(_, msg))` → `ParseErrors(msg)`；`Err(AppError::Internal(msg))` → `FileError(msg)`；成功 → `Summary(s)`。
  - 页面按结果路由：`Summary` → 成功 toast + 重载；`ParseErrors(detail)` → `import_failed_dialog(&detail)`（`MessageSpec::error("导入失败", limit_error_lines(detail, 20))`）；`FileError(_)` → `import_io_error_dialog()`（`导入失败` / `读取或解析导入文件失败,请检查文件是否可读及格式是否正确`）。
- Produces（`pages::sup` 纯逻辑）：
  - `pub enum FormMode { Add, Edit, Copy, View }`；`pub fn dialog_title(mode: FormMode) -> &'static str`（`新增`/`编辑`/`复制`/`查看`）。
  - `pub struct SupForm { pub id: i64, pub code: String, pub name: String, pub enabled: bool, pub remark: String }`；`form_for(mode: FormMode, source: Option<&OcrLabelSup>) -> SupForm`（**Add 与 Copy 的 `id` 必须为 0**，Edit/View 保留源 `id`；Add 空+enabled=true；Copy 清空 code 并提示 `请输入新编码`；Edit/View 预填 code/name/enabled/remark 取 `unwrap_or_default`）。
  - `pub fn validate(form: &SupForm) -> Result<(), Vec<String>>`：`java_is_blank(code)` → `编码不能为空`；`java_is_blank(name)` → `名称不能为空`。
  - `pub fn to_entity(form: &SupForm) -> OcrLabelSup`：保留 id/code/name 原样（不 trim，与源提交一致）；`enabled`；`remark = normalize_trimmed_text(&form.remark)`（`java_trim` 后空串 → `None`）。
  - `pub fn delete_confirm(count: usize) -> MessageSpec`（DANGER `删除确认` / `确定要删除选中的 N 个供应商吗?` / `删除` / `此操作不可恢复`）。
  - `pub fn import_confirm(file_name: &str) -> MessageSpec`（CONFIRM `导入确认` / `确定导入 {file_name} 吗?已存在的供应商将按 Excel 更新,错误将阻止导入。`）。
  - `pub fn import_success_text(inserted: usize, updated: usize) -> String`（`导入完成: 新增 {inserted} 条, 更新 {updated} 条`）。
  - `pub fn import_failed_dialog(detail: &str) -> MessageSpec`（ERROR `导入失败` / `limit_error_lines(detail, 20)`）；`pub fn import_io_error_dialog() -> MessageSpec`（ERROR `导入失败` / `读取或解析导入文件失败,请检查文件是否可读及格式是否正确`）；`pub fn template_failed_dialog() -> MessageSpec`（ERROR `模板下载失败` / `模板文件保存失败,请检查磁盘空间与保存路径是否可写`）。
  - 常量：`SUP_TEMPLATE_FILE_NAME = "供应商导入模板.xlsx"`、`SUP_SAVED_TOAST = "供应商保存成功"`、`SUP_TEMPLATE_SAVED_TOAST = "模板已保存"`、`SUP_DELETED_TOAST(count)`（`已删除 N 个供应商`）。
- Produces（`pages::sup` 控制器与 Slint 状态）：
  - `pub struct SupPage` 实现 `PageController`（`activate` 首次加载幂等；编辑/查看/复制入口后台调用 `service.find_by_id` 取源实体后再 `form_for`）；`pub fn create(controller: &Rc<StartupController>) -> Rc<SupPage>`；`pub fn bind(controller: &Rc<StartupController>)`（绑定 `SupPageState` 与 `SupFormState` 回调；回调通过 `shell::with_current_page(controller, |page: &SupPage| ...)` 取当前页实例）；`factory::create` 对 `PageId::OcrLabelSup` 返回 `Some(create(controller))`。
  - `export global SupPageState`（`in-out` 属性为主）：`columns: [TableColumn]`、`rows: [TableRow]`、`total-elements/page-index/page-size/total-pages/selection-text/select-all-state/sort-key/sort-asc/loading/keyword`、`can-delete: bool`；callbacks：`add-clicked / import-clicked / template-clicked / delete-clicked / query-clicked(string) / keyword-changed(string) / select-row(int) / select-all() / sort-requested(string) / page-requested(int) / page-size-changed(int) / jump-requested(string) / row-view(int) / row-edit(int) / row-copy(int)`。
  - `export global SupFormState`：`visible: bool`、`mode: int`、`title: string`、`code/name/remark: string`、`enabled: bool`、`view-mode: bool`、`edit-allowed: bool`、`errors: [string]`、`audit-created-by/audit-created-at/audit-updated-by/audit-updated-at: string`；callbacks：`confirm() / cancel() / edit-requested() / code-changed(string) / name-changed(string) / remark-changed(string) / enabled-changed(bool)`。
- 交互要求：工具栏 `新增/导入/模板/删除`（导入 accent、模板 outline、删除 danger）、关键字输入 placeholder `编码/名称` + Enter 触发查询、`查询` 按钮；列 `勾选/编码/名称/启用/关联模板数/备注/创建人/创建时间/更新人/更新时间`（关联模板数居中不可排序；编码/名称/启用/备注/审计 4 列可排序，对应排序键 `code/name/enabled/remark/created_by/created_at/updated_by/updated_at`）；双击查看、右键编辑/复制；新增/编辑/复制/查看弹窗**宽 480**（源 FormDialog 默认宽），查看态字段只读并追加审计行、点击「编辑」切到编辑态（FormDialogFrame 按钮顺序与文案由 Task 10 统一）；保存成功 toast `供应商保存成功` 并重载表格；删除确认后调用服务，成功 toast `已删除 N 个供应商` 并重载（当前页删空自动回退由 `PagedTableState::apply_result` 驱动）；导入：rfd 打开文件（标题 `选择供应商导入文件`，过滤器 `Excel 文件` `*.xlsx;*.xls`）→ 确认弹窗 → 后台 `run_import_task`（`fs::read` + `parse_sup_workbook` + `import_all`）→ 按 `ImportTaskResult` 路由；模板：rfd 保存（标题 `保存供应商导入模板`，默认名 `供应商导入模板.xlsx`，过滤器 `Excel 文件` `*.xlsx`）→ 后台 `write_sup_template` + `fs::write` → 成功 toast `模板已保存`，失败 `template_failed_dialog`。所有列表查询/`find_by_id`/保存/删除/导入/模板 IO 经 `spawn_task`，UI 回调只更新状态/toast/弹窗。

- [ ] **Step 1: 写失败测试**

- `import_flow.rs`：`should_route_import_result_variants`：解析错误（errors 非空）→ `ParseErrors(join)` 且不调用 import；业务 Err（多行）→ `ParseErrors(msg)`；内部 Err → `FileError`；读文件失败 → `FileError`；成功 → `Summary(s)`；临时文件读取实际用例。
- `sup.rs`：
  - `should_prefill_supplier_form_for_each_mode`：Add（code/name 空、enabled=true、`id == 0`）；Edit/View 预填源对象全部字段且 `id == 源 id`；Copy 清空 code、`id == 0`、保留 name/enabled/remark；`dialog_title` 四态文案；`to_entity` 保持 id（Copy id=0 保存走 insert、Edit 保留 id 走 update）。
  - `should_validate_supplier_form`：空 code/name 返回 `["编码不能为空","名称不能为空"]`；仅半角/全角空格视为空（`java_is_blank`）；`" A "` 保留原值非空；完整表单 Ok。
  - `should_normalize_supplier_entity_remark`：`to_entity` 对 remark `" 备注 "` → `Some("备注")`、`""`/`"   "` → `None`；code/name 不 trim（`" A "` 保持）。
  - `should_build_supplier_dialog_specs`：删除确认标题/正文/按钮/横幅逐字；导入确认文件名插值；导入成功文案；25 行截断为 20 行 + `...共 25 条错误`；导入 IO 失败与模板失败文案逐字；`ImportTaskResult::ParseErrors` 映射 `import_failed_dialog`、`FileError` 映射 `import_io_error_dialog`（通过纯函数 `import_result_dialog` 测试）。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-app pages::import_flow:: && cargo test -p ol-app pages::sup::` → FAIL。

- [ ] **Step 3: 实现**

- `import_flow.rs` 按 Interfaces 实现并被 Task 14 复用。
- `SupPage` 持有 `PagedTableState`、`loaded: Cell<bool>`、表单草稿与当前源 id；`activate` 首次进入触发加载（后台任务调用 `svc.page(query)`，结果回填表格模型；`apply_result` 返回 `Some(page)` 时自动发起该页重查）；编辑/查看/复制先后台 `find_by_id(id)` 取最新实体，再 `form_for` 打开弹窗（`shell::open_layer(controller, DialogLayer::SupForm)`）。
- 行模型转换：单元格按列顺序 `[code, name, 已启用/已禁用, template_count.to_string(), remark.unwrap_or_default(), created_by, created_at, updated_by, updated_at]`，行 id 经 `to_slint_id`；`TableColumnSpec` 与源最小宽比例一致（编码 3/名称 5/启用 2/关联模板数 3/备注 2/审计各 3），除关联模板数外均可排序。
- 表单弹窗：`SupFormDialog` 使用 `FormDialogFrame`（宽 480）；输入控件用 `Input`/`TextArea`/`ComboBox`；单行 `Input.accepted` 接到默认动作（编辑态=确认、查看可编辑=编辑），不能仅依赖根 FocusScope Enter；查看态只读并追加审计 4 行；点击「编辑」切到编辑态（去掉审计行、标题切为 `编辑`）；提交校验失败展示错误列表；服务错误 toast 展示 `AppError` 消息。
- 删除/导入/模板操作反馈按 Interfaces；`import_all` 业务错误经 `ImportTaskResult::ParseErrors` 走 `import_failed_dialog`，IO/解析失败走 `import_io_error_dialog`；在 `shell::reset_page_globals` 追加 `SupPageState`/`SupFormState` 重置（清空列表/关闭表单与错误/清 loading 等）。

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-app pages::import_flow:: && cargo test -p ol-app pages::sup:: && cargo build -p ol-app && cargo test --workspace` → PASS。
提交：`feat(app): add supplier management page with Excel import and template export`

---

### Task 14: 供应商物料页

**Files:**
- Create: `crates/ol-app/src/pages/sup_mtrl.rs`、`crates/ol-app/ui/dialogs/sup_mtrl_form_dialog.slint`
- Modify: `crates/ol-app/ui/pages/sup_mtrl.slint`、`crates/ol-app/src/pages/factory.rs`、`crates/ol-app/src/pages/mod.rs`（`pub mod sup_mtrl;`）、`crates/ol-app/src/shell.rs`（`bind_pages` 注册 `sup_mtrl::bind`；`DialogHost` 分支 `kind == 3`）、`crates/ol-app/ui/pages/shell.slint`（`DialogHost` 渲染 `SupMtrlFormDialog`）、`crates/ol-app/ui/app.slint`（导出 `SupMtrlPageState`/`SupMtrlFormState`）
- Test: `crates/ol-app/src/pages/sup_mtrl.rs` 内 `#[cfg(test)]`

**Interfaces:**
- Consumes: `ol_core::excel::{parse_sup_mtrl_workbook, write_sup_mtrl_template, SupMtrlImportRow}`、`OcrLabelSupMtrlService::{page, save, delete, import_all, find_by_id}`、`OcrLabelSupService::find_all`、`model::{normalize_trimmed_text, OcrLabelSupMtrl}`、`javacompat::str::java_is_blank`、`pages::import_flow::{ImportTaskResult, run_import_task}`、Task 8 `combo::{sup_combo_item, filter_combo_items, find_item_by_value}`/`toast`/`PopupMenu`/`slint_ids`、Task 12 `shell::with_current_page`。
- Produces（`pages::sup_mtrl` 纯逻辑）：
  - `pub struct SupMtrlForm { pub id: i64, pub sup_id: i64, pub sup_code: String, pub sup_mtrl_code: String, pub mtrl_code: String, pub remark: String }`；`form_for(mode, source: Option<&OcrLabelSupMtrl>) -> SupMtrlForm`（**Add 与 Copy 的 `id` 必须为 0**，Edit/View 保留源 `id`；Copy 清空 `sup_id/sup_code/sup_mtrl_code`、保留 `mtrl_code`/`remark`；Edit/View 预填；Add 空白）。
  - `pub fn validate(&SupMtrlForm) -> Result<(), Vec<String>>`：`sup_id <= 0` 或 `sup_code` `java_is_blank` → `请选择供应商`；`java_is_blank(sup_mtrl_code)` → `供应商物料编码不能为空`；`java_is_blank(mtrl_code)` → `物料编码不能为空`。
  - `pub fn validate_selected_supplier(selected: Option<&ComboItem>, editor_text: &str) -> Result<(), &'static str>`：选中为空或 `selected.value != editor_text` → `请从下拉选择供应商`（SupMtrl 页 editor 显示 code，选中项 `value == code`；**ADD/COPY/EDIT 提交均调用**）。
  - `pub fn to_entity(form: &SupMtrlForm) -> OcrLabelSupMtrl`：`id = form.id`（Add/Copy 为 0 走 insert、Edit 保留原 id）；`remark = normalize_trimmed_text(&form.remark)`；编码原样交给服务清洗（不在此 trim code；源提交 remark 才 trim）。
  - `pub fn delete_confirm(count: usize) -> MessageSpec`（`删除确认` / `确定要删除选中的 N 条供应商物料吗?` / `删除` / `此操作不可恢复`）。
  - `pub fn import_confirm(file_name: &str) -> MessageSpec`（`导入确认` / `确定导入 {file_name} 吗?重复数据将跳过,错误将阻止导入。`）。
  - `pub fn import_success_text(inserted: usize, skipped: usize) -> String`（`导入完成: 新增 {inserted} 条, 跳过已存在 {skipped} 条`）。
  - 常量：`SUP_MTRL_TEMPLATE_FILE_NAME = "供应商物料导入模板.xlsx"`、`SUP_MTRL_SAVED_TOAST = "供应商物料保存成功"`、`SUP_MTRL_TEMPLATE_SAVED_TOAST = "模板已保存"`、`SUP_MTRL_DELETED_TOAST(count)`（`已删除 N 条供应商物料`）；复用 `pages::sup::{import_failed_dialog, import_io_error_dialog, template_failed_dialog}`。
- Produces（Slint 全局）：`SupMtrlPageState`（同供应商页结构，列 `勾选/供应商编码/供应商名称/供应商物料编码/物料编码/备注/审计`；排序键 `sup.code/sup.name/sup_mtrl_code/mtrl_code/remark/created_by/created_at/updated_by/updated_at`，审计 4 列与备注可排序）；`SupMtrlFormState`（`visible/mode/title/sup-items:[ComboItem]/sup-query/sup-editor-text/sup-selected-value/sup-mtrl-code/mtrl-code/remark/view-mode/edit-allowed/errors/audit...`；回调含 `sup-query-changed(string)/sup-selected(int)/...`）。
- 交互要求：工具栏 `新增/导入/模板/删除` + 关键字输入（placeholder `编码/名称`）+ `查询`；弹窗**宽 480**：供应商 `SearchableComboBox`（editor 显示 code，下拉项 `名称 (编码)`，placeholder `输入名称或编码搜索`，候选=全部供应商；**仅 VIEW 禁用供应商下拉**，ADD/COPY/EDIT 可选并提交，提交前均执行 `validate_selected_supplier`；编辑时允许更换供应商）、供应商物料编码（复制时 placeholder `请输入新编码`）、物料编码、备注（`选填，最多 500 字符`）；导入文件对话框标题 `选择供应商物料导入文件`，模板保存对话框标题 `保存供应商物料导入模板`（默认名 `供应商物料导入模板.xlsx`）；编辑/查看/复制入口后台 `find_by_id` 取源实体；列表加载、保存、删除、导入、模板导出均经 `spawn_task`；导入结果按 `ImportTaskResult` 路由（`Summary` → `导入完成: 新增 N 条, 跳过已存在 M 条` + 重载；`ParseErrors` → `import_failed_dialog`；`FileError` → `import_io_error_dialog`）。

- [ ] **Step 1: 写失败测试**

- `should_prefill_sup_mtrl_form_for_each_mode`：Add 空白且 `id == 0`；Edit/View 预填供应商与两编码/备注且 `id == 源 id`；Copy 清空供应商与 `sup_mtrl_code`、`id == 0`、保留 `mtrl_code` 与备注；标题四态；`to_entity` 保持 id（Copy id=0 保存走 insert、Edit 保留 id）。
- `should_validate_sup_mtrl_form_and_selection`：三字段缺失错误列表（`java_is_blank`，含全角空格）；`selected` 为 None 或 editor 文本与选中 code 不一致（含大小写差异/手改文本）→ `请从下拉选择供应商`；一致通过；**编辑模式更换供应商**：`form.sup_id/sup_code` 改为新供应商后 `validate_selected_supplier(Some(new_item), new_code)` 通过且 `to_entity` 携带新 `sup_id`；编辑模式手改 editor 与选中不一致仍报 `请从下拉选择供应商`。
- `should_build_sup_mtrl_dialog_specs`：删除确认（`条供应商物料`、半角 `?`）、导入确认（`重复数据将跳过,错误将阻止导入。`）、导入成功（`跳过已存在`）、删除 toast 文案逐字；`ImportTaskResult` 路由映射到对应弹窗。
- `should_filter_sup_combo_candidates_and_normalize_remark`：`sup_combo_item` 生成 `名称 (编码)` 标签与 code 值；按名称/编码过滤忽略大小写；空查询全部；`to_entity` remark `" 备注 "` → `Some("备注")`、空白 → `None`。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-app pages::sup_mtrl::` → FAIL。

- [ ] **Step 3: 实现**

- `SupMtrlPage` 实现 `PageController`（幂等 `activate`）；`activate` 首次同时后台拉取 `sup_mtrl.page(query)` 与 `sup.findAll()`（弹窗候选=全部供应商）；行模型含 `sup_code/sup_name`；`TableColumnSpec` 审计/备注可排序、其余按列；编辑/查看/复制入口后台 `find_by_id` 后 `form_for`；`factory::create` 返回 `Some`；`bind` 使用 `with_current_page`。
- 弹窗宽 480：供应商可搜索下拉在非 VIEW 态可编辑、VIEW 态禁用；提交时取选中供应商的 `id/code` 写入表单并执行 `validate_selected_supplier`（editor 显示 code）；单行 `Input.accepted` 接到默认动作（确认/查看编辑）；服务错误 toast 展示消息；导入/模板流程与供应商页同构（文件对话框标题与默认名按 Interfaces）；`shell::reset_page_globals` 追加 `SupMtrlPageState`/`SupMtrlFormState` 重置。

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-app pages::sup_mtrl::` → PASS；`cargo build -p ol-app` → 成功；`cargo test --workspace` → PASS。
提交：`feat(app): add supplier material management page`

---

### Task 15: 目标字段页

**Files:**
- Create: `crates/ol-app/src/pages/field.rs`、`crates/ol-app/ui/dialogs/field_form_dialog.slint`
- Modify: `crates/ol-app/ui/pages/field.slint`、`crates/ol-app/src/pages/factory.rs`、`crates/ol-app/src/pages/mod.rs`（`pub mod field;`）、`crates/ol-app/src/shell.rs`（`bind_pages` 注册 `field::bind`；`DialogHost` 分支 `kind == 4`）、`crates/ol-app/ui/pages/shell.slint`（`DialogHost` 渲染 `FieldFormDialog`）、`crates/ol-app/ui/app.slint`（导出 `FieldPageState`/`FieldFormState`）
- Test: `crates/ol-app/src/pages/field.rs` 内 `#[cfg(test)]`

**Interfaces:**
- Consumes: `OcrLabelFieldService::{page, save, delete, find_by_id}`、`model::{normalize_trimmed_text, OcrLabelField}`、`javacompat::str::{java_is_blank, java_trim}`、Task 9/10/11/12 基础设施。
- Produces（`pages::field` 纯逻辑）：
  - `pub struct FieldForm { pub id: i64, pub field_code: String, pub field_name: String, pub enabled: bool, pub remark: String }`；`form_for(mode, source: Option<&OcrLabelField>) -> FieldForm`（**Add 与 Copy 的 `id` 必须为 0**，Edit/View 保留源 `id`；Copy 清空 `field_code`；Add 默认 enabled=true；Edit/View 预填）。
  - `pub fn validate(&FieldForm) -> Result<(), Vec<String>>`：`java_is_blank(field_code)` → `字段编码不能为空`；`java_is_blank(field_name)` → `字段名称不能为空`。
  - `pub fn to_entity(form: &FieldForm) -> OcrLabelField`：`id = form.id`（Add/Copy 为 0 走 insert、Edit 保留原 id）；`field_code = java_trim(&form.field_code).to_owned()`、`field_name = java_trim(...)`、`remark = normalize_trimmed_text(&form.remark)`、`enabled`（源提交 trim code/name/remark）。
  - `pub fn delete_confirm(count: usize) -> MessageSpec`（`删除确认` / `确定要删除选中的 N 个目标字段吗?` / `删除` / `此操作不可恢复`）。
  - 常量：`FIELD_SAVED_TOAST = "目标字段保存成功"`、`FIELD_DELETED_TOAST(count)`（`已删除 N 个目标字段`）。
- Produces（Slint 全局）：`FieldPageState`（列 `勾选/字段编码/字段名称/启用/备注/审计`，工具栏仅 `新增/删除`；排序键 `field_code/field_name/enabled/remark/created_by/created_at/updated_by/updated_at`）；`FieldFormState`（`visible/mode/title/field-code/field-name/enabled/remark/view-mode/edit-allowed/errors/audit...`）。

- [ ] **Step 1: 写失败测试**

- `should_prefill_field_form_for_each_mode`：Add（`id == 0`、enabled=true）/Edit/View（保留源 id）/Copy（`id == 0`、清空 code）预填规则；标题四态；`to_entity` 保持 id（Copy id=0 保存走 insert）。
- `should_validate_and_normalize_field_form`：空白/全角空格 code/name 报错（`java_is_blank`）；`to_entity` 对 code/name/remark 做 `java_trim`，`remark` 空/空白 → `None`，`" 备注 "` → `Some("备注")`；`"  lotno  "` → `"lotno"`；完整表单 Ok。
- `should_build_field_delete_spec_and_toasts`：删除确认逐字（半角 `?`）；保存/删除 toast 文案。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-app pages::field::` → FAIL。

- [ ] **Step 3: 实现**

- `FieldPage` 实现 `PageController`（幂等 `activate`）；编辑/查看/复制后台 `find_by_id` 取源；工具栏仅 `新增/删除`（无导入/模板/关键字）；表格列与源一致、排序键按 Interfaces（备注与审计 4 列可排序）；双击查看、右键编辑/复制；弹窗宽 480，字段 `字段编码`、`字段名称`、`启用`、`备注`；单行 `Input.accepted` 接到默认动作（确认/查看编辑）；查看态追加审计行并可切编辑；保存成功 toast `目标字段保存成功` 并重载；删除被引用时服务返回业务错误，toast 展示错误消息（`所选字段已被 N 条模板规则引用,请先调整规则或改用禁用`），不删除；成功 toast `已删除 N 个目标字段` 并重载；`factory::create` 返回 `Some`；`bind` 使用 `with_current_page`；在 `shell::reset_page_globals` 追加 `FieldPageState`/`FieldFormState` 重置。

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-app pages::field::` → PASS；`cargo build -p ol-app` → 成功；`cargo test --workspace` → PASS。
提交：`feat(app): add target field management page`

---

### Task 16: 标签模板列表与详情状态机（基本信息、参考图、保存/删除/放弃）

**Files:**
- Create: `crates/ol-app/src/pages/label_tpl.rs`、`crates/ol-app/ui/dialogs/tpl_rule_view_dialog.slint`（本任务先建只读规则弹窗占位组件，Task 17 完善）、`crates/ol-app/ui/dialogs/tpl_sup_rel_dialog.slint`（占位）
- Modify: `crates/ol-app/ui/pages/label_tpl.slint`（替换占位）、`crates/ol-app/src/pages/factory.rs`、`crates/ol-app/src/pages/mod.rs`（`pub mod label_tpl;`）、`crates/ol-app/src/shell.rs`（`bind_pages` 注册 `label_tpl::bind`；`DialogHost` 分支 `kind == 6/7`）、`crates/ol-app/ui/pages/shell.slint`（`DialogHost` 渲染模板相关弹窗）、`crates/ol-app/ui/app.slint`（导出 `LabelTplPageState`）
- Test: `crates/ol-app/src/pages/label_tpl.rs` 内 `#[cfg(test)]`

**Interfaces:**
- Consumes: `OcrLabelTplService::{page, find_detail_by_id, find_detail_by_code, save, delete, store_template_image, invalidate_cache}`、`OcrLabelSupService::find_enabled`、`SystemConfigService::{get_qr_content_sanitize, resolve_qr_content_sanitize}`、`model::{normalize_empty_text, normalize_trimmed_text, OcrLabelTpl, OcrLabelTplRule, OcrLabelTplSup}`、`javacompat::str::java_is_blank`、Task 8 `slint_ids`、Task 10 `shell::{open_message, open_image_preview, open_rulegen_placeholder, open_layer, close_top_dialog}`、Task 11 `PagedTableState`、Task 12 `shell::with_current_page`、`rfd`、`slint::Image::load_from_path`。
- Produces（`pages::label_tpl` 纯逻辑）：
  - `pub enum DetailMode { View, Add, Copy, Edit }`
  - `pub struct ToolbarState { pub add: bool, pub copy: bool, pub edit: bool, pub save: bool, pub revert: bool, pub delete: bool, pub back: bool, pub rulegen: bool }`
  - `pub fn toolbar_state(mode: DetailMode, has_persisted_source: bool, has_image: bool) -> ToolbarState`：`add = mode == View`；`copy = edit = delete = mode == View && has_persisted_source`；`save = revert = mode != View`；`back = true`；`rulegen = has_image`（VIEW 也可只读打开）。
  - `pub fn apply_mode(mode: DetailMode, source: Option<&OcrLabelTpl>) -> OcrLabelTpl`：View/Edit 克隆源（None 视为默认）；Add 默认实体（enabled=true, priority=0, code/name 空）；Copy 深拷贝（`id=0`、`code=""`、规则 `id=0/template_id=0`、关联 `id=0/template_id=0`、保留 `image_path`/主规则/净化策略/备注/优先级/启用）。
  - `pub fn validate_basic(code: &str, name: &str, priority: &str) -> Result<i32, Vec<String>>`：`java_is_blank(code)` → `编码不能为空`；`java_is_blank(name)` → `名称不能为空`；`java_is_blank(priority)` → `优先级不能为空`；否则 `java_trim(priority).parse::<i32>()` 失败 → `优先级必须为整数`（按顺序收集，空值不重复报整数错误）。
  - `pub fn revert_confirm() -> MessageSpec`（DANGER `放弃确认` / `确认放弃当前所有改动?` / `放弃` / `放弃后未保存的改动将丢失`）。
  - `pub fn leave_confirm(dirty: bool, action: &str) -> MessageSpec`（DANGER `操作确认` / dirty ? `当前有未保存的改动,确认放弃并{action}?` : `确认放弃当前内容并{action}?` / `继续` / `当前未保存的内容将丢失`）。
  - `pub fn detail_delete_confirm(name: &str) -> MessageSpec`（DANGER `删除确认` / `确认删除标签模板「{name}」?关联的规则也会一并删除。` / `删除` / `此操作不可恢复`）。
  - `pub fn list_delete_confirm(count: usize) -> MessageSpec`（DANGER `删除确认` / `确定要删除选中的 N 个标签模板吗?` / `删除` / `此操作不可恢复`）。
  - `pub enum RuleGenAction { WarnNoImage, OpenPlaceholder }`；`pub fn rulegen_action(has_image: bool, _mode: DetailMode) -> RuleGenAction`（无图 → `WarnNoImage`，有图 → `OpenPlaceholder`）；常量 `RULEGEN_NO_IMAGE_WARNING = "请先选择一张标签图片，再从图生成"`、`RULEGEN_DIALOG_TITLE = "从图生成 · 规则配置"`、`RULEGEN_PLACEHOLDER_TEXT = "从图生成工作台将在后续版本提供"`（VIEW 也可只读打开占位弹窗）。
  - `pub struct DetailDraft { pub id: i64, pub code: String, pub name: String, pub priority: String, pub enabled: bool, pub ocr_match_rule: String, pub qrcode_match_rule: String, pub qr_sanitize: bool, pub remark: String, pub image_path: Option<String>, pub pending_image: Option<PathBuf>, pub rules: Vec<OcrLabelTplRule>, pub sups: Vec<OcrLabelTplSup>, pub dirty: bool }`
    - `DetailDraft::new(mode: DetailMode, source: Option<&OcrLabelTpl>, system_sanitize: bool) -> Self`（净化初值 = `source.qrcode_content_sanitize.unwrap_or(system_sanitize)`；`priority` 为源 `priority.to_string()`；image_path 取源；pending_image None；`dirty=false`）。
    - `to_template(&self) -> Result<OcrLabelTpl, Vec<String>>`：先 `validate_basic`，写回基本字段；`ocr_match_rule`/`qrcode_match_rule` 经 `normalize_empty_text`（空串→None，不 trim）；每条规则 `ocr_expression`/`escape_expression`/`qrcode_expression` 经 `normalize_empty_text`；每条关联 `identifier`/`feature_rule` 经 `normalize_empty_text`；`remark = normalize_trimmed_text(&self.remark)`；`image_path` 取 `self.image_path` 经 `normalize_empty_text`（空串→None）；`qrcode_content_sanitize = Some(self.qr_sanitize)`；rules/sups 回填。
    - `audit_rows(&self, source: Option<&OcrLabelTpl>, mode: DetailMode) -> [(String, String); 4]`（VIEW/EDIT 返回源 `created_by/created_at/updated_by/updated_at`，ADD/COPY 四项均为 `"--"`）。
  - 图片纯逻辑：
    - `pub fn has_image(pending: Option<&Path>, image_path: Option<&str>) -> bool`：`pending.is_some()` 或 `image_path` 非 `java_is_blank` 且 `Path::is_file()`。
    - `pub enum ImageSource { None, PendingFile(String), PersistedLink(String) }`（待保存显示文件名 Label、已持久化显示完整路径 Hyperlink）；`pub fn image_source(pending: Option<&Path>, image_path: Option<&str>) -> ImageSource`。
    - `pub fn missing_image_warning(pending: Option<&Path>, image_path: Option<&str>) -> Option<String>`：无 pending、image_path 非 `java_is_blank` 且文件不存在时返回 `Some(format!("模板参考图文件加载失败: {path}"))`，否则 `None`。
    - `pub fn select_image(draft: &mut DetailDraft, path: PathBuf)` / `pub fn clear_image(draft: &mut DetailDraft)`：更新字段并 `dirty = true`。
  - 常量：`TPL_SAVED_TOAST = "标签模板保存成功"`、`TPL_DELETED_TOAST = "已删除标签模板"`、`TPL_IMAGE_MISSING_WARNING_PREFIX = "模板参考图文件加载失败: "`、`TPL_LIST_IMAGE_MISSING_PREFIX = "参考图文件不存在: "`、`TPL_IMAGE_SAVE_ERROR_PREFIX = "模板图保存失败: "`、`TPL_IMAGE_PREVIEW_ERROR_PREFIX = "图片预览加载失败: "`。
- Produces（Slint 全局）：`LabelTplPageState`（`list-visible/detail-visible`、列表 `columns/rows/total...`、工具栏按钮可用态、详情字段与只读态、参考图 Hyperlink/待选文件名 Label/缩略图、`tab-index`、规则行/关联供应商行模型、`has-image`、`dirty`、审计文本；回调 `add/copy/edit/save/revert/delete/back`、列表操作、参考图选择/清除/点击链接、`rulegen-clicked`、`tpl-tab-changed(int)`）；详情状态全部并入 `LabelTplPageState`。

- [ ] **Step 1: 写失败测试**

- `should_compute_toolbar_state_for_each_mode`：VIEW + 有持久化源 + 有图 → add/copy/edit/delete/back/rulegen true、save/revert false；VIEW 无持久化源 → copy/edit/delete false；ADD/COPY/EDIT → save/revert/back true、add/copy/edit/delete false、rulegen 随 has_image；无图 rulegen false（VIEW 有图 rulegen true）。
- `should_apply_detail_mode_with_deep_copy`：ADD 默认值；EDIT 克隆源；COPY 清空 code/id、规则/关联 id 与 template_id 归零、保留 image_path/主规则/净化/备注/优先级/启用，源对象不被修改。
- `should_validate_template_basic_fields`：空/全角空格 code/name/priority 报对应必填错误（`java_is_blank`）；`"abc"`/`"1.5"` 报 `优先级必须为整数`；`" 10 "` → 10；`"-2"` → -2；空 priority 只报必填不重复报整数。
- `should_build_template_confirm_specs`：放弃确认、离开确认 dirty true/false 两分支（action `返回列表`/`新增`/`复制`）、详情删除确认、列表删除确认逐字；按钮（危险确认 `放弃`/`继续`/`删除` 在左、`取消` 在右）与横幅正确。
- `should_rulegen_entry_boundary`：无图 → `WarnNoImage` 且常量 `请先选择一张标签图片，再从图生成`；有图（含 VIEW）→ `OpenPlaceholder`；标题 `从图生成 · 规则配置`、正文常量 `从图生成工作台将在后续版本提供`。
- `should_resolve_qr_sanitize_initial_and_persist_bool`：模板 `Some(true)` 覆盖系统 false → 初值 true；模板 `None` 跟随系统 true/false；`to_template()` 总是写入 `Some(draft.qr_sanitize)`。
- `should_normalize_empty_text_on_save_and_keep_whitespace`：`to_template()` 将空串主规则/规则表达式/关联 identifier/feature/image_path 归一 `None`，`" "` 表达式保留 `Some(" ")`，remark `"  备注  "` → `Some("备注")`、`"   "` → `None`；重新构造 draft 后空串字段重载为 `None`。
- `should_show_double_dash_audit_for_add_and_copy`：ADD/COPY `audit_rows()` 四项均为 `--`；VIEW/EDIT 返回源审计字段。
- `should_determine_has_image_and_describe_image_source`：pending Some → `has_image true` 且 `ImageSource::PendingFile(文件名)`；无 pending 且持久化路径存在文件 → `has_image true` 且 `ImageSource::PersistedLink(完整路径)`；持久化路径不存在/空白 → `has_image false` 且 `ImageSource::None`（空白用 `java_is_blank` 判定），`missing_image_warning` 对不存在文件返回 `模板参考图文件加载失败: {path}`、存在文件/空白返回 None；`select_image`/`clear_image` 均置 `dirty=true`；选择未保存图片显示文件名字符串、保存后显示完整路径 Hyperlink。
- `should_use_exact_image_error_prefixes`：`模板参考图文件加载失败: `、`参考图文件不存在: `、`模板图保存失败: `、`图片预览加载失败: ` 常量逐字。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-app pages::label_tpl::` → FAIL。

- [ ] **Step 3: 实现**

- 列表页：工具栏 `新增`/`删除`（Spacer）；列 `勾选/编码/名称/参考图/规则数/供应商数/启用/备注/审计`（参考图为文件名 Link，点击时若 `Path::is_file()` 失败则警告 toast `参考图文件不存在: {path}`，否则 `open_image_preview`；规则数/供应商数居中不可排序；编码/名称/启用/备注/审计 4 列可排序）；双击查看、右键编辑/复制；删除确认 `list_delete_confirm`，成功 toast `已删除 N 个标签模板` 并重载。
- 详情页（在 `LabelTplPage` 内切换 list/detail）：工具栏 `新增/复制/编辑/保存/放弃/删除` + Spacer + `返回`，按 `ToolbarState` 禁用；模式切换/返回前确认：VIEW 直接执行；非 VIEW 弹 `leave_confirm(dirty, action)`（`action` 为 `返回列表`/`新增`/`复制`）确认后执行；`放弃` 弹 `revert_confirm()`：ADD → 返回列表；COPY/EDIT → 回到 VIEW 源实体。
- 基本信息卡：编码/名称（仅非 VIEW 可编辑）、优先级/启用（`已启用/已禁用` 下拉，仅非 VIEW）、识别匹配规则/二维码匹配规则（恒只读多行文本，placeholder 分别为 `正则，对识别全文 find 命中即模板命中，可空(由「从图生成」合成)`、`正则，按序 find 首个命中的二维码为选定二维码，可空`）、净化码内容半宽下拉（初值按 `resolve_qr_content_sanitize`；仅非 VIEW 可改）、备注 2 行（placeholder `选填，最多 500 字符`）、审计两行（创建人/创建时间、更新人/更新时间；ADD/COPY 显示 `--`）。字段变更置 `dirty=true`（预填期间不置脏）。
- 参考图卡：标题 `模板参考图`；无图显示 `未选择图片`；`ImageSource::PersistedLink(path)` 显示完整路径 Hyperlink（点击预览）+ 200px 宽缩略图；`ImageSource::PendingFile(file)` 显示文件名字符串 Label + 缩略图；选择图片（rfd 过滤器名 `图片`，过滤 `*.png;*.jpg;*.jpeg;*.bmp;*.gif`）仅暂存 `pending_image` 并置 `dirty=true`，加载预览失败 toast `图片预览加载失败: {msg}`；清除按钮清空路径与 pending 并置 `dirty=true`；VIEW 时选择/清除禁用；持久化路径加载失败 toast `模板参考图文件加载失败: {path}` 并回显 `未选择图片`；已有持久化路径存在文件时加载缩略图，失败按同一文案提示。
- 保存流程（后台任务）：先 `validate_basic`（失败展示错误不提交）；若有 `pending_image` 先 `store_template_image(code, path)`（失败 toast `模板图保存失败: {msg}` 并终止）并在成功后将返回路径写回 `image_path`；再 `svc.save(&template, actor)` → 成功 `find_detail_by_id` 重载 → toast `标签模板保存成功` → `apply_mode(View)`；服务错误 toast 显示消息。
- 详情删除：`detail_delete_confirm(name)` → 后台 `delete(&[id])` → 成功 toast `已删除标签模板` 并回列表重载。
- 从图生成入口：规则 Tab 顶部按钮 `从图生成`（accent，启用条件 `has_image`）；点击按 `rulegen_action`：无图警告 toast `请先选择一张标签图片，再从图生成`；有图（含 VIEW 只读）打开 `RuleGenPlaceholderDialog`（标题 `从图生成 · 规则配置`，正文 `从图生成工作台将在后续版本提供`），不修改数据。
- 本任务先渲染规则/关联供应商 Tab 的表格骨架（列与空态文案），子表交互在 Task 17 完成；`TplRuleViewDialog`/`TplSupRelDialog` 占位文件保证编译；`LabelTplPage` 实现 `PageController`、`factory::create` 返回 `Some`、`bind` 使用 `with_current_page`；在 `shell::reset_page_globals` 追加 `LabelTplPageState` 重置（回到列表态、清草稿/错误/loading/选中/待选图片等）。

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-app pages::label_tpl::` → PASS；`cargo build -p ol-app` → 成功；`cargo test --workspace` → PASS。
提交：`feat(app): add label template list and detail state machine`

---

### Task 17: 标签模板详情子表：规则只读、关联供应商维护

**Files:**
- Modify: `crates/ol-app/src/pages/label_tpl.rs`、`crates/ol-app/ui/pages/label_tpl.slint`、`crates/ol-app/ui/dialogs/tpl_rule_view_dialog.slint`、`crates/ol-app/ui/dialogs/tpl_sup_rel_dialog.slint`、`crates/ol-app/ui/pages/shell.slint`（`DialogHost` 分支渲染两弹窗）、`crates/ol-app/ui/app.slint`（显式 import + export `TplRuleViewState`、`TplSupRelState` 与 `types.slint` 的 `ComboItem`）
- Test: `crates/ol-app/src/pages/label_tpl.rs` 内 `#[cfg(test)]`

**Interfaces:**
- Consumes: Task 16 详情状态、`OcrLabelSupService::find_enabled`、Task 8 `combo::{sup_combo_item, sup_display, filter_combo_items}`、`javacompat::str::java_is_blank`、Task 10 `FormDialogFrame`、`MessageSpec`、`shell::{open_layer, close_top_dialog}`、`model::{normalize_empty_text, OcrLabelTplSup, OcrLabelSup}`。
- Produces（`pages::label_tpl` 纯逻辑补充）：
  - `pub fn rule_view_dialog_title() -> &'static str`（`查看规则`）。
  - `pub fn sup_link_dialog_title(mode: DetailMode, is_new: bool) -> &'static str`：`View` → `查看关联`；`is_new` → `关联供应商`；其余（非 VIEW 编辑已有关系）→ `编辑关联`。
  - `pub fn sup_link_candidates(all: &[OcrLabelSup], linked: &[OcrLabelTplSup], editing_sup_id: Option<i64>) -> Vec<OcrLabelSup>`：仅 `enabled == true` 且不在已关联 `sup_id` 集合中；`editing_sup_id` 从排除集合移除（编辑自身保留）。
  - `pub fn sup_rel_validate(is_new: bool, selected: Option<&OcrLabelSup>, editor_text: &str, priority_text: &str) -> Result<(), Vec<String>>`：新增时 `selected` 为空或 `sup_display(selected) != editor_text` → `请从下拉选择供应商`（编辑器文本为 `名称 (编码)` 即 `supDisplay`，不再比较 code）；`priority_text` 非 `java_is_blank` 且 `java_trim().parse::<i32>()` 失败 → `优先级必须为整数`；其余 Ok。编辑已有关系时不校验供应商选择（下拉只读预选）。
  - `pub fn sup_unlink_confirm(count: usize) -> MessageSpec`（CONFIRM `取消关联确认` / `确认解除选中的 N 个供应商的关联?保存后才会持久化。`，按钮「确认」「取消」）。
  - `pub fn apply_sup_rel(working: &mut OcrLabelTpl, editing_index: Option<usize>, sup: OcrLabelSup, identifier: String, feature_rule: String, priority: Option<i32>)`：新增（`None`）追加关联记录，否则替换该索引记录；`template_id` 保留、`sup: Some(sup)`；`identifier/feature_rule` 经 `normalize_empty_text`（空串→`None`，不 trim，仅空格保留 `Some(" ")`）。
  - `pub fn remove_linked_sups(working: &mut OcrLabelTpl, selected_indices: &[usize])`：按选中索引批量移除内存关联记录（状态层用索引标识行，兼容未持久化行 `id == 0`）。
  - `pub fn sup_rel_form_state(mode: DetailMode, rel: Option<&OcrLabelTplSup>) -> SupRelDialogState`：返回 `SupRelDialogState { title: &'static str, mode: SupRelDialogMode, edit_allowed: bool, supplier_selectable: bool }`（`SupRelDialogMode { ViewOnly, Edit, New }`）：VIEW 双击 → `ViewOnly`（`edit_allowed=false`、无查看→切编辑、供应商只读）；非 VIEW 双击已有 → `Edit`（`edit_allowed=true`、供应商下拉只读禁用、标识/特征/优先级可编辑）；点击「关联」新增 → `New`（`edit_allowed=true`、供应商可选）。
- Produces（Slint 全局）：`TplRuleViewState`（`visible/title/rule-fields/audit...`，纯查看无编辑入口，仅「关闭」，宽 600）；`TplSupRelState`（`visible/title/width=600/view-mode/edit-allowed/sup-items/sup-editor-text/sup-selected-value/identifier/feature-rule/priority/audit/errors`，callbacks `confirm/cancel/edit-requested/sup-query-changed(string)/sup-selected(int)`；不含 remark 编辑字段）。说明：规则/关联供应商子表为内存展示表，不接服务端分页（非 `PaginatedTableView`），不提供列排序；列顺序与源一致（含 4 审计列与备注列展示）。

- [ ] **Step 1: 写失败测试**

- `should_filter_sup_link_candidates`：仅启用且未关联；编辑自身保留；禁用供应商排除。
- `should_validate_sup_relation_form_with_display_text`：新增未选 → `请从下拉选择供应商`；编辑器文本 `名称 (编码)` 与选中 `sup_display` 一致 → Ok；手改为 `名称 (错)` 或只填 `编码` → `请从下拉选择供应商`；优先级 `"abc"` → `优先级必须为整数`；空白优先级合法（`java_is_blank`）；编辑模式不校验供应商选择。
- `should_build_sup_rel_titles_modes_and_unlink_confirm`：标题三态（VIEW 双击 `查看关联`、新增 `关联供应商`、非 VIEW 双击 `编辑关联`）；`sup_rel_form_state`：VIEW 双击 → `ViewOnly/edit_allowed=false/supplier_selectable=false`；非 VIEW 双击已有 → `Edit/edit_allowed=true/supplier_selectable=false`；新增 → `New/edit_allowed=true/supplier_selectable=true`；取消关联确认逐字（半角 `?`、CONFIRM 按钮「确认」「取消」）。
- `should_apply_and_remove_sup_relations_in_working_template`：新增关联追加；编辑替换保留位置；`identifier/feature_rule` 空串归一 `None`、`" "` 保留 `Some(" ")`；按选中索引批量移除。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-app pages::label_tpl::` → FAIL（新测试）。

- [ ] **Step 3: 实现**

- 规则 Tab：按钮 `从图生成`（沿用 Task 16 边界）；纯展示表格列 `目标字段/识别提取规则/替换规则/二维码提取规则/启用/备注/审计`，空态 `暂无规则，选择图片后点击「从图生成」一键配置`；双击行打开 `TplRuleViewDialog`（标题 `查看规则`，宽 600，只读展示目标字段、识别提取规则、替换规则、二维码提取规则、启用（`启用`/`停用`）、备注、审计；无编辑/切编辑按钮，FormDialog 纯查看仅「关闭」；文本为 `None` 显示空串；可折叠帮助提示与源一致）。
- 关联供应商 Tab：按钮 `关联`（accent，VIEW 禁用）、`取消关联`（danger，VIEW 禁用或无选中）；表格列 `勾选/编码/名称/标识字段/特征规则/优先级/备注/审计`，空态 `未关联供应商，点击「关联」添加`；双击行：VIEW → `查看关联` 纯只读（`edit_allowed=false`，仅「关闭」）；ADD/COPY/EDIT → 直接打开可编辑 `编辑关联`（供应商下拉只读禁用预选，可改标识/特征/优先级，无查看→切编辑中间态）；`关联` → `关联供应商`（供应商可选）。
- 关联弹窗（宽 600）：供应商可搜索下拉（候选按 `sup_link_candidates`，编辑器文本与下拉项均为 `名称 (编码)`，placeholder `输入名称或编码搜索`，`sup_rel_validate` 比较 display 文本；新增可选，编辑/查看只读预选）；标识字段 placeholder `OCR 全文包含该标识即命中，可空`；特征规则 TextArea 2 行 placeholder `正则，OCR 全文 find 命中即特征匹配，可空`；优先级 placeholder `数值越小越优先，可空`；查看态追加审计行；编辑态按钮按 FormDialogFrame 顺序「确认」「取消」；单行 `Input.accepted`（标识字段/优先级）接到默认动作（可编辑时确认、纯查看关闭），不能只依赖根 FocusScope Enter。
- 确认关联/编辑后写回内存 `working.sups` 并 `dirty=true`（不落库，保存时随模板保存）；取消关联确认后从内存移除并 `dirty=true`；弹窗经 `open_layer(DialogLayer::TplSupRel/TplRuleView)`/`close_top_dialog` 开关，关闭后焦点归还 Shell 快捷层。

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-app pages::label_tpl::` → PASS；`cargo build -p ol-app` → 成功；`cargo test --workspace` → PASS。
提交：`feat(app): add label template rules view and supplier relation editing`

---

### Task 18: 用户管理页

**Files:**
- Create: `crates/ol-app/src/pages/user.rs`、`crates/ol-app/ui/dialogs/user_form_dialog.slint`
- Modify: `crates/ol-app/ui/pages/user.slint`、`crates/ol-app/src/pages/factory.rs`、`crates/ol-app/src/pages/mod.rs`（`pub mod user;`）、`crates/ol-app/src/shell.rs`（`bind_pages` 注册 `user::bind`；`DialogHost` 分支 `kind == 5`）、`crates/ol-app/ui/pages/shell.slint`（`DialogHost` 渲染 `UserFormDialog`）、`crates/ol-app/ui/app.slint`（导出 `UserPageState`/`UserFormState`）
- Test: `crates/ol-app/src/pages/user.rs` 内 `#[cfg(test)]`

**Interfaces:**
- Consumes: `UserService::{page, create_user, update_user, delete_users}`、`model::{Role, User, SYSTEM_ACTOR, normalize_trimmed_text}`、`javacompat::str::{java_is_blank, java_trim}`、`StartupController.context.session`（当前用户 id/username）、Task 9/10/11/12 基础设施。
- Produces（`pages::user` 纯逻辑）：
  - `pub enum FormMode { Add, Edit, View }`；`pub struct UserForm { pub id: i64, pub username: String, pub password: String, pub role: Role, pub enabled: bool, pub remark: String }`
  - `pub fn form_for(mode: FormMode, source: Option<&User>) -> UserForm`：Add → `id=0`、role `Operator`、enabled true、密码空；Edit → 保留源 `id` 并预填 username/enabled/remark，密码空（placeholder `留空表示不修改`）；View → 保留源 `id` 并预填且密码显示 `********`（界面只读）。
  - `pub fn validate(form: &UserForm, mode: FormMode) -> Result<(), Vec<String>>`：`java_is_blank(username)` → `用户名不能为空`；Add 时 `java_is_blank(password)` → `密码不能为空`；Add 角色下拉始终有值（若实现以 `Option<Role>` 表示未选则报 `请选择角色`）；Edit 密码可空（服务层 `java_is_blank` 视为不修改）。
  - `pub fn to_entity(form: &UserForm, mode: FormMode) -> UserSubmission`：`UserSubmission { username: String, password: Option<String>, role: Role, enabled: bool, remark: Option<String> }`；`username = java_trim(&form.username)`；`password`：Add 原样，Edit 若 `java_is_blank` 则 `None` 否则原样；`remark = normalize_trimmed_text(&form.remark)`（trim 后空串→`None`）。
  - `pub fn dialog_title(mode: FormMode) -> &'static str`（`新增`/`编辑`/`查看`）。
  - `pub fn delete_confirm(count: usize) -> MessageSpec`（DANGER `删除确认` / `确定要删除选中的 N 个用户吗？`（全角问号）/ `删除` / `此操作不可恢复`）。
  - `pub fn created_text(username: &str) -> String`（`用户 {username} 创建成功`）；`pub fn updated_text(username: &str) -> String`（`用户 {username} 更新成功`）；`pub fn deleted_text(count: usize) -> String`（`已删除 {count} 个用户`）。
  - `pub fn role_label(role: Role) -> &'static str`（`ADMIN`/`OPERATOR`，列表角色列显示枚举名）。
- Produces（Slint 全局）：`UserPageState`（列 `勾选/用户名/角色/启用/备注/审计`，工具栏仅 `新增/删除`，无复制右键；排序键 `username/role/enabled/remark/created_by/created_at/updated_by/updated_at`，备注与审计 4 列可排序）；`UserFormState`（`visible/mode/title/username/password/role-index/enabled/remark/view-mode/edit-allowed/errors/audit...`）。

- [ ] **Step 1: 写失败测试**

- `should_prefill_user_form_for_each_mode`：Add（`id == 0`、role Operator、enabled true、password 空）；Edit 保留源 id 并预填且密码空；View 保留源 id 且密码为 `********`；标题文案。
- `should_validate_and_normalize_user_form_by_mode`：Add 缺用户名/密码（含仅空白/全角空格）报 `用户名不能为空`/`密码不能为空`；Edit 缺用户名报错、空/空白密码合法；`to_entity` 对 username/remark 做 `java_trim`，remark 空白→`None`、`" 备注 "`→`Some("备注")`；Edit 空白/空密码 → `password=None`；Add 空白密码不进入提交（校验拦截）；非空密码保留原样不 trim。
- `should_build_user_dialog_texts`：删除确认全角 `？` 与按钮/横幅（按钮「删除」「取消」）；创建/更新/删除 toast 文案逐字；角色标签。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-app pages::user::` → FAIL。

- [ ] **Step 3: 实现**

- `UserPage` 实现 `PageController`（幂等 `activate`）；列表页工具栏 `新增/删除`；双击查看、右键仅「编辑」（不提供复制）；弹窗**宽 560**：新增显示 用户名/密码（眼睛切换）/角色（默认 OPERATOR，选项 ADMIN/OPERATOR）/备注；编辑显示 用户名/密码（placeholder `留空表示不修改`）/启用/备注；单行 `Input.accepted`（用户名/密码）接到默认动作（编辑态=确认、查看可编辑=编辑）；查看只读、密码 `********`、追加审计行、可切编辑（FormDialogFrame 按钮「编辑」「关闭」→「确认」「取消」）；用户名 placeholder `请输入用户名`，密码 placeholder `请输入密码`/`留空表示不修改`，备注 `选填，最多 500 字符`。
- 保存（后台任务）：新增调用 `UserService::create_user(&sub.username, password, role, remark.as_deref(), actor)`；编辑调用 `update_user(id, &sub.username, sub.password.as_deref(), enabled, remark.as_deref(), current_user_id, actor)`；成功 toast `用户 X 创建成功`/`用户 X 更新成功`（X 为 trim 后用户名）并重载；业务错误 toast 展示（`用户名已存在`/`不能禁用当前登录用户`/`不能禁用最后一个启用的管理员` 等）。
- 删除：确认后后台 `delete_users(ids, current_user_id)`；成功 toast `已删除 N 个用户` 并重载；错误 toast 展示（`不能删除当前登录用户`/`不能删除最后一个启用的管理员`）。
- 当前用户从 `controller.context.session.read()` 取 `user.id`/`user.username`（缺失时回退 `SYSTEM_ACTOR`/0 并在测试中固定）；`factory::create` 返回 `Some`；`bind` 使用 `with_current_page`；在 `shell::reset_page_globals` 追加 `UserPageState`/`UserFormState` 重置。

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-app pages::user::` → PASS；`cargo build -p ol-app` → 成功；`cargo test --workspace` → PASS。
提交：`feat(app): add user management page`

---

### Task 19: 数据库查询页

**Files:**
- Create: `crates/ol-app/src/pages/database_query.rs`
- Modify: `crates/ol-app/ui/pages/database_query.slint`、`crates/ol-app/src/pages/factory.rs`、`crates/ol-app/src/pages/mod.rs`（`pub mod database_query;`）、`crates/ol-app/src/shell.rs`（`bind_pages` 注册 `database_query::bind`；`reset_page_globals` 追加 `DatabaseQueryState` 重置）、`crates/ol-app/ui/app.slint`（显式 import + export `DatabaseQueryState`）
- Test: `crates/ol-app/src/pages/database_query.rs` 内 `#[cfg(test)]`

**Interfaces:**
- Consumes: `DatabaseQueryService::{list_tables, list_columns}`、`ol_core::service::database_query::{TableInfo, ColumnInfo}`、`javacompat::str::java_is_blank`、Task 8 `Splitter`/`PopupMenu`/`toast`/`context_menu::ContextMenuState`、`arboard::Clipboard`、Task 9 `spawn_task`、Task 12 `shell::with_current_page`。
- Produces（`pages::database_query` 纯逻辑）：
  - `pub fn table_label(table: &TableInfo) -> String`：`java_is_blank(&table.remark)` → `name`；否则 `"{name} - {remark}"`。
  - `pub fn columns_header() -> [&'static str; 6]`（`字段名/数据类型/可空/主键/默认值/备注`）。
  - `pub fn copy_text_for_table(table: &TableInfo) -> String`（表名）；`pub fn copy_text_for_cell(columns: &[ColumnInfo], row: usize, col: usize) -> Option<String>`（越界返回 `None`；列映射 `0=name,1=data_type,2=nullable,3=primary_key,4=default_value,5=remark`）。
  - 常量：`COPIED_TOAST = "已复制到剪贴板"`、`COPY_TABLE_MENU = "复制表名"`、`COPY_CELL_MENU = "复制"`。
- Produces（Slint 全局）：`DatabaseQueryState`：`tables: [TableItem { name, label }]`、`selected-table: string`、`columns: [ColumnRow]`（6 字段）、`loading: bool`、`popup-open: bool`、`popup-kind`（0 无/1 表/2 单元格）、`popup-x/popup-y`、`popup-selected` 等；callbacks：`refresh-clicked() / table-selected(string) / copy-table-requested() / copy-cell-requested(int row, int col) / popup-select(int) / popup-close() / key-copy()`。

- [ ] **Step 1: 写失败测试**

- `should_format_table_label_with_or_without_remark`：空/空白备注（`java_is_blank`，含全角空格）→ 表名；非空 → `表名 - 注释`。
- `should_expose_column_headers_in_order`：六列表头逐字。
- `should_pick_copy_text_for_table_and_cell`：`copy_text_for_table(&TableInfo)` 返回表名；`copy_text_for_cell(&[ColumnInfo], row, col)` 越界返回 None、有效返回对应字段文本（含空串）。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-app pages::database_query::` → FAIL。

- [ ] **Step 3: 实现**

- 页面工具栏仅 `刷新`（outline）；主体水平 `Splitter`（初始比例 0.3，左侧最小 280px）：左栏标题 `数据表` + 列表（项显示 `table_label`，占位 `暂无数据表`，选中高亮，右键根内 `PopupMenu` 单项 `复制表名`，Ctrl+C 复制选中表名）；右栏标题 `字段详情` + 6 列表格（表头逐字，单元格可点击选中；右键 `PopupMenu` 单项 `复制`；Ctrl+C 复制当前选中单元格；空态 `请选择数据表`）。
- `activate`（幂等）/`刷新` 后台加载 `list_tables`（失败 toast）；选中表后后台加载 `list_columns(table)`（失败 toast，清空右表）；复制到剪贴板用 `arboard::Clipboard::new().and_then(|mut c| c.set_text(text))`，成功 toast `已复制到剪贴板`（空字符串也复制并 toast，源行为）；剪贴板失败 toast 错误消息。
- `PopupMenu` 作为页面根 Rectangle 最后一个子元素（全尺寸 overlay，按记录坐标定位并钳制）；右键处理真实消费 `context_menu::ContextMenuState`（`open`/`move_selection`/`activate`/`close` 驱动 `PopupMenu` 的 items/selected/可见性，无右键菜单状态死代码）；键盘：列表与表格 FocusScope 处理 Ctrl+C（`event.modifiers.control && event.text == "c"`）与 Esc 关闭菜单；所有交互控件焦点环与 `accessible-role/label`；`factory::create` 返回 `Some`；`bind` 使用 `with_current_page`；`shell::reset_page_globals` 重置 `DatabaseQueryState`（清空表/列/选中/loading/菜单）。

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-app pages::database_query::` → PASS；`cargo build -p ol-app` → 成功；`cargo test --workspace` → PASS。
提交：`feat(app): add database query page`

---

### Task 20: 系统配置 5 卡片页

**Files:**
- Create: `crates/ol-app/src/pages/system_config.rs`
- Modify: `crates/ol-app/ui/pages/system_config.slint`、`crates/ol-app/src/pages/factory.rs`、`crates/ol-app/src/pages/mod.rs`（`pub mod system_config;`）、`crates/ol-app/src/shell.rs`（`bind_pages` 注册 `system_config::bind`；`reset_page_globals` 追加 `SystemConfigState` 重置）、`crates/ol-app/ui/app.slint`（显式 import + export `SystemConfigState` 与 `types.slint` 的 `ComboItem`）
- Test: `crates/ol-app/src/pages/system_config.rs` 内 `#[cfg(test)]`

**Interfaces:**
- Consumes: `SystemConfigService` 全部类型化访问器（Task 2）、`OcrEngineType`/`ModelTier`、`OcrLabelTplService::find_enabled`、`OcrLabelSupService::find_enabled`、`PrinterTplRepo::list_options`（经 `context.db_pool` 取得连接）、`javacompat::str::{java_is_blank, java_trim}`、`AppContext::{watch_port, printer_lister}`（Task 12 定义并注入的端口）、`rfd::FileDialog`、Task 8 `ComboBox`/`Tooltip`/`CheckBox`/`Input`/`Button`、Task 9 `spawn_task`、`shell::{open_message, with_current_page}`。
- Produces（`pages::system_config` 纯逻辑；端口类型在 Task 12 `ol_app::ports` 定义）：
  - `pub const ARCHIVE_SUBDIR: &str = "ocred_images";`
  - `pub fn archive_default(watch_dir: &str) -> Option<String>`（`java_is_blank` → None；否则 `Path::new(watch_dir).join(ARCHIVE_SUBDIR).display().to_string()`）
  - `pub fn sync_archive_default(new_watch_dir: &str, old_watch_dir: &str, current_archive: &str) -> String`：新监控目录空白 → 保持 `current_archive` 不变；否则当前归档 `java_is_blank` 或等于 `archive_default(old_watch_dir)` 时跟随新默认，否则保持用户手改值。
  - `pub fn is_valid_watch_dir(dir: &str) -> bool`（非 `java_is_blank` 且 `Path::is_dir()`）。
  - `pub fn watch_start_error(dir: &str) -> Option<&'static str>`（`java_is_blank` → `请先填写监控目录`；目录不存在 → `监控目录不存在`；合法 → None）。
  - `pub enum WatchStartOutcome { Invalid(&'static str), PrecheckFailed, Started, Failed(String) }`；`pub fn start_watch(port: &dyn FolderWatchPort, dir: &str, precheck_ok: bool) -> WatchStartOutcome`（先 `watch_start_error`；`precheck_ok == false` → `PrecheckFailed` 不调用端口；`port.start(dir)` 成功 → `Started`，失败 → `Failed(msg)`）。
  - `pub enum WatchDirOutcome { Unchanged, Invalid, Saved, Restarted, RestartPrecheckFailed, RestartFailed(String) }`；`pub fn apply_watch_directory_change(saved_watch_dir: Option<&str>, new_dir: &str, watching: bool, precheck_ok: bool) -> WatchDirOutcome`（纯决策：比较 `new_dir` 与 `saved_watch_dir`；未变 → `Unchanged`；无效/空白 → `Invalid`；未监控有效 → `Saved`；监控中预检失败 → `RestartPrecheckFailed`；监控中成功 → `Restarted`）。
  - `pub fn ocr_precheck_warning(has_templates: bool, has_sup: bool) -> Option<String>`：两者齐 → None；否则 `"识别所需的基础数据未维护完整,启动后所有图片均会识别失败。请先补全以下数据:\n\n"` + 缺失项：`· 启用的标签模板为空,请先在「智标OCR > 标签模板」维护模板与规则\n`（无模板时）与 `· 启用的供应商为空,请先在「智标OCR > 供应商」维护供应商`（无供应商时，连接无尾随换行）。
  - `pub fn engine_unavailable_text(engine: OcrEngineType, tier: ModelTier) -> String`（`当前环境未找到 {engine.display_name()}（{tier.display_name()}）所需的 OCR 原生文件`）。
  - `pub fn tiers_for_engine(engine: OcrEngineType, saved: ModelTier) -> (Vec<ModelTier>, ModelTier)`（返回引擎支持档位与生效档位：saved 被支持则保留否则引擎默认档位）。
  - `pub fn watch_dialog_initial_dir(current: &str) -> Option<PathBuf>`（非空白且存在目录时返回）；`pub fn archive_dialog_initial_dir(current_archive: &str, watch_dir: &str) -> Option<PathBuf>`（当前归档目录存在→它；否则其父目录存在→父目录；否则监控目录存在→监控目录；否则 None）。
  - 常量 toast/文案：`WATCH_STOPPED_TOAST="监控已停止"`、`WATCH_STARTED_TOAST="监控已启动"`、`WATCH_START_FAILED_PREFIX="监控启动失败: "`、`WATCH_DIR_SAVED_TOAST="监听目录已保存"`、`WATCH_RESTARTED_TOAST="监控目录已更新并重启"`、`WATCH_RESTART_FAILED_PREFIX="监控重启失败: "`、`WATCH_DIR_INVALID_WARNING="监控目录无效，未保存"`、`ENGINE_SAVED_TOAST="OCR 引擎与模型档位已保存"`、`QR_SAVED_TOAST="二维码识别配置已保存"`、`DEFAULT_PRINT_SAVED_TOAST="默认打印配置已保存"`、`CLOSE_ACTION_SAVED_TOAST="窗口关闭行为已保存"`、`PRE_WATCH_DIALOG_TITLE="无法启动监控"`。
  - `pub struct OperationGate { busy: bool }`；`new()`；`try_begin(&mut self) -> bool`（空闲则置忙返回 true，已忙返回 false）；`finish(&mut self)`（置空闲）；`is_busy(&self) -> bool`。页面控制器持有 `watch_gate: RefCell<OperationGate>`（卡片 1 的保存/切换/启停串行化：`try_begin()` 失败则忽略本次操作；后台任务回调无论成功失败都 `finish()` 并刷新状态灯/按钮，避免快速连续操作乱序写配置或启停端口）。
- Produces（Slint 全局）：`SystemConfigState`：`watch-dir`、`archive-enabled`、`archive-dir`、`watching`、`engine-items`（`[ComboItem]`）、`engine-index`、`tier-items`、`tier-index`、`qr-sanitize-index`、`printer-items`、`printer-index`、`template-items`、`template-index`、`close-action-index`（0=未配置 prompt，1=最小化到托盘，2=退出程序）、`close-action-prompt` 等；callbacks：`watch-dir-changed(string)/watch-dir-blur()/watch-browse()/archive-toggled(bool)/archive-dir-blur()/archive-browse()/watch-toggle()/engine-changed(int)/tier-changed(int)/engine-save()/qr-save()/default-print-save()/close-action-save()`。
- 交互要求（按源）：
  - 页面进入 `activate`（幂等）回填：`watch_directory`、`is_watch_enabled`、`is_archive_enabled`、归档目录为 `None`/`java_is_blank` 时用 `archive_default(watch)` 回填、`watching = context.watch_port.is_watching()`、引擎/档位、净化、默认打印机名、默认模板 id、关闭行为；打印机名（`printer_lister`）与打印模板选项（`PrinterTplRepo::list_options`）经后台任务加载；所有 `set_*`、`find_enabled`、模板/打印机读取、预检查询均经 `spawn_task`，UI 回调只更新控件状态/toast/弹窗。
  - 卡片 1 `文件夹监控`（严格按源 `applyWatchConfig`）：监控目录输入（placeholder `输入或浏览选择监控的文件夹路径（含所有子文件夹）`）+ `浏览`（rfd 标题 `选择监控文件夹`，初始目录 `watch_dialog_initial_dir`，选后写输入框并走同一保存逻辑）；CheckBox `识别后归档到子目录(归档后源文件移走,避免重复扫描)`；归档目录输入（placeholder `归档目录，默认为监控目录下的 ocred_images`）+ `浏览`（标题 `选择归档目录`，初始目录 `archive_dialog_initial_dir`）；未勾选归档时归档行整行禁用（`enabled: archive-enabled`）；状态行状态灯 + `监控运行中`/`监控已停止` + 按钮 `停止监控`（danger）/`启动监控`（accent）。保存逻辑：
    1. 归档开关实时保存（走同一保存逻辑）；
    2. 监控目录未变（与 `last_watch_dir`/已存值相同）→ 仅保存归档目录 + 更新 `last_watch_dir`/状态，不弹 toast；
    3. 新目录空白或非目录 → 警告 toast `监控目录无效，未保存`，仍保存归档目录 + 更新 `last_watch_dir`/状态，不保存监控目录；
    4. 新目录有效且变化 → 先同步归档默认（`sync_archive_default`：新目录空白保持不变；当前归档空白或等于旧默认才跟随），保存归档目录与监控目录；若正在监控：预检失败 → 已保存目录/归档，`watch_port.stop()`，更新状态，无额外 toast；预检通过 → `stop()` 后 `start(dir)`，成功 toast `监控目录已更新并重启`，失败 toast `监控重启失败: {msg}`；未监控 → toast `监听目录已保存`；最后更新 `last_watch_dir`/状态。
    5. 归档目录失焦/浏览选择即保存。
    6. 启停按钮：运行中 → `watch_port.stop()` + `set_watch_enabled(false)` + toast `监控已停止`；未运行 → `watch_start_error` 校验失败 toast 错误 → 预检（缺失则弹 `无法启动监控` 警告弹窗并中止）→ `start_watch` 成功 `set_watch_enabled(true)` + toast `监控已启动`，失败 toast `监控启动失败: {msg}`；最后刷新状态灯与按钮。
  - 卡片 2 `OCR 引擎`：识别引擎下拉（显示 `PaddleOCR`/`OneOCR`）与模型档位下拉（项随引擎联动）；切换引擎时 `saved = get_ocr_model_tier()`（当时生效档位）再按 `tiers_for_engine(new_engine, saved)` 更新项与选中；`保存`：后台 `is_ocr_engine_available(engine, tier, data_dir)` 为 false → 错误 toast `engine_unavailable_text`；否则 `set_ocr_engine_type` + `set_ocr_model_tier` + toast `OCR 引擎与模型档位已保存`。
  - 卡片 3 `二维码识别`：`净化码内容` 下拉（已启用/已禁用）+ `?` 帮助（Tooltip 文案 `启用后剥离码内容中的控制字符与零宽字符（如 GS1 分隔符，界面显示为方框）；禁用则保留原始内容`）+ `保存` → `set_qr_content_sanitize` + toast `二维码识别配置已保存`。
  - 卡片 4 `默认打印配置`：`默认打印机` 下拉（`printer_lister` 列表）+ `默认打印模板` 下拉（模板选项显示名称）+ `保存`：写 `default.printer.name`（未选 → `set_optional(None)`）与按名称找到的模板 id（`set_default_template_id`；未选模板时保持原配置，源仅命中时写 id）+ toast `默认打印配置已保存`。
  - 卡片 5 `窗口关闭行为`：`关闭行为` 下拉：**`未设置（每次点 ✕ 询问）` 仅是未配置时的 prompt（index 0），不是可选项**；选项仅「最小化到托盘」（index 1）「退出程序」（index 2）；`?` 帮助（`点击标题栏 ✕ 时应用的默认行为，改变后下次点 ✕ 即按新默认执行。`）；`保存` 仅在选中 1/2 时调用 `set_close_action` 并随后调用 `controller.app_state.refresh_close_action()` + toast `窗口关闭行为已保存`；未配置/未选中时不提供清除路径、不写入（无 toast）；不修改 `app.rs::refresh_close_action` 的既有实现。
  - 卡片标题逐字：`文件夹监控`、`OCR 引擎`、`二维码识别`、`默认打印配置`、`窗口关闭行为`；所有输入/下拉/按钮提供焦点环与无障碍标签；预检弹窗统一调用 `shell::open_message(controller, MessageSpec::warning(PRE_WATCH_DIALOG_TITLE, warning_text.as_str()), None)`（页面方法接收 `controller: &Rc<StartupController>`；`warning_text` 为 `String`，调用处取 `.as_str()` 匹配 `&str`）；`factory::create` 返回 `Some`；`bind` 使用 `with_current_page`。

- [ ] **Step 1: 写失败测试**

- `should_compute_archive_default_and_follow_rule`：空/空白监控目录（`java_is_blank`）→ None；`C:\watch` → `C:\watch\ocred_images`；归档为空/空白或等于旧默认 → 跟随新监控目录；手改值保留；新监控目录空白时保持当前归档不变。
- `should_validate_watch_directory_and_decide_start_errors`：空白 → `请先填写监控目录`；不存在 → `监控目录不存在`；临时目录 → None；`apply_watch_directory_change`：未变化 → Unchanged；无效新目录 → Invalid；未监控有效目录 → Saved；监控中预检失败 → RestartPrecheckFailed；监控中成功 → Restarted。
- `should_build_ocr_precheck_warning_text_and_start_watch`：两项齐全 → None；缺模板/缺供应商/两者缺文本逐字（含项目符号与换行）；用 Fake `FolderWatchPort` 验证 `start_watch` 四分支（`Invalid(&'static str)/PrecheckFailed/Started/Failed(String)`，预检失败不调用 `start`；`Failed` 携带端口错误消息）。
- `should_sync_tiers_and_build_engine_unavailable_text`：`tiers_for_engine(RustPaddleOcr, Photos)` → `([V6Tiny,V6Small,V6Medium], V6Small)`；`tiers_for_engine(OneOcr, V6Tiny)` → `([SnippingTool,Photos], SnippingTool)`；`tiers_for_engine(OneOcr, Photos)` → 保持 Photos；`engine_unavailable_text(OneOcr, SnippingTool) == "当前环境未找到 OneOCR（SnippingTool）所需的 OCR 原生文件"`；Paddle V6Small 文案 `当前环境未找到 PaddleOCR（V6_SMALL（平衡））所需的 OCR 原生文件`。
- `should_compute_dialog_initial_dirs`：临时目录构造当前归档/父目录/监控目录场景验证优先顺序与 None（空白输入视为无）。
- `should_expose_system_config_toast_texts`：各常量逐字（含 `监控启动失败: ` 前缀拼接、`监控目录无效，未保存`、`无法启动监控`）；关闭行为选项映射：未配置选 0 不调用保存/无 toast，选 1/2 对应 `CloseAction` 名称。
- `should_describe_close_action_mapping`：`CloseAction::HideToTray` → index 1、`Exit` → 2、`None` → 0（prompt，不可保存）。
- `should_reject_watch_operations_while_busy`：`OperationGate::new()` 空闲；首次 `try_begin()` 返回 true 且 `is_busy()`；再次 `try_begin()` 返回 false；`finish()` 后可再次 `try_begin()`；模拟卡片 1 保存/启停任务进行中忽略新操作、回调 finish 后恢复。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p ol-app pages::system_config::` → FAIL。

- [ ] **Step 3: 实现**

- `SystemConfigPage` 实现 `PageController`（幂等 `activate`）：进入页面后台读取配置/打印机/模板选项并回填；保存类与预检类操作全部 `spawn_task` 在后台执行 `SystemConfigService` 写入、`OcrLabelTplService::find_enabled`/`OcrLabelSupService::find_enabled` 预检、`watch_port.start/stop`、`is_ocr_engine_available`，UI 回调只做状态更新、toast、弹窗与刷新状态灯/按钮；错误统一 toast/弹窗。关闭行为保存成功后调用 `controller.app_state.refresh_close_action()` 同步内存（不修改 `app.rs`）。
- 卡片 1 的 `last_watch_dir`、`watching` 与 `watch_gate: RefCell<OperationGate>` 保存在页面控制器内；卡片 1 的保存/归档开关/目录失焦/浏览/启停操作统一 `try_begin()` 串行化，忙时忽略新操作，后台任务回调（成功或失败）`finish()` 后刷新状态灯/按钮；所有目录比较与 `java_is_blank` 判定按 Interfaces；`rfd` 目录选择为原生阻塞对话框（与源一致）；浏览选择后立即走同一保存逻辑。
- 卡片 2 引擎切换时刷新档位下拉项（`tiers_for_engine`），保存前检查可用性；卡片 4 模板下拉选项由后台任务加载；卡片 5 不提供清除项，未配置时显示 prompt 且无选中值。
- 预检弹窗用 `shell::open_message(controller, MessageSpec::warning(PRE_WATCH_DIALOG_TITLE, warning_text.as_str()), None)` 打开（controller 为首参，`warning_text` 为 `String`）；`factory::create` 返回 `Some`；`bind` 使用 `with_current_page`；`shell::reset_page_globals` 重置 `SystemConfigState`。

- [ ] **Step 4: 通过并提交**

Run: `cargo test -p ol-app pages::system_config::` → PASS；`cargo build -p ol-app` → 成功；`cargo test --workspace` → PASS。
提交：`feat(app): add system config page with five cards`

---

### Task 21: 集成收尾、规格修订、差异登记与阶段验收

**Files:**
- Create: `crates/ol-core/tests/config_domain_flow.rs`
- Modify: `docs/parity/README.md`、`docs/specs/02-ui-data-contracts.md`、`docs/specs/06-ui-capabilities.md`、`crates/ol-app/src/pages/mod.rs`（确认所有页面模块声明）、`crates/ol-app/src/shell.rs`（确认 `bind_pages` 注册全部页面 `bind`）、`crates/ol-app/ui/pages/shell.slint`（最终布局、DialogHost 全部分支与焦点归还）、`crates/ol-app/ui/app.slint`（清理探针与导出）
- Test: `crates/ol-core/tests/config_domain_flow.rs`

**Interfaces:**
- Consumes: 全部 Task 1–20 的公开接口。
- Produces: 跨服务集成测试；规格修订（`02` A5 供应商物料导入说明与 `06` 弹窗/搜索契约同步裁决）；`docs/parity/README.md` 追加 P-13..P-25。

- [ ] **Step 1: 写跨服务集成测试**

`crates/ol-core/tests/config_domain_flow.rs`（使用 `%TEMP%/ol-core-flow-<pid>-<seq>` 独占目录、结束后清理）：
- `should_run_config_domain_end_to_end_flow`：`open_pool` + `run_migrations` → 构造 `SystemConfigService`、`OcrLabelTplService`、`OcrLabelSupService`、`OcrLabelSupMtrlService`、`OcrLabelFieldService`、`UserService`、`DatabaseQueryService`；建 2 个供应商、1 个供应商物料、1 个目标字段、1 个带规则/关联供应商的模板；验证 `find_enabled` 缓存命中与保存后失效；验证模板更新保留既有规则/关联的 `id/created_at/created_by`；验证空串表达式落库后重载为 `None`、`Some(" ")` 保留；验证 `DatabaseQueryService::list_tables` 不含 `schema_migrations`；创建管理员并用 `UserService` 保护规则验证；最后用 `write_sup_template` 生成模板并由 `parse_sup_workbook` 读回。
- `should_keep_import_atomic_and_reject_sup_mtrl_pair_conflicts`：
  - 构造含重复行的供应商导入，`import_all` 失败后库中无任何供应商；
  - 库中已有 `(SUP-1, SMT-1, M-1)` 时导入 `(SUP-1, SMT-1, M-2)` → `该供应商下物料编码 "SMT-1" 已存在` 且零写入；
  - 批内两行同 `(SUP-1, SMT-1)` 不同 `mtrl_code` → 后续行报同一错误且零写入；
  - 供应商存在模板关联/物料关联时 `delete` 分别返回对应文案。

- [ ] **Step 2: 修订规格与登记 parity**

- 修订 `docs/specs/02-ui-data-contracts.md`（顶部审核修订 + 对应正文，确保无与计划冲突的权威文本）：
  - 顶部「审核修订」追加本轮 P1 裁决条目：页面切换淡入由 500ms 改为 150–300ms（实现 200ms）；导航搜索支持拼音全拼/首字母、简单类名与关键词（SystemConfig 关键词 `sys`）；弹窗按钮顺序与 ImagePreview persistent/Esc 语义；供应商物料同 pair 不同 mtrlCode 规则；单窗口会话清理；简单类名/拼音实现差异（未见 Java 全限定类名）。
  - B1 页面切换：`淡入 500ms` 改为 `淡入 150–300ms（实现 200ms）`；导航树搜索描述补充 `类名（OcrMatchView 等）、关键词（sys）、拼音全拼/首字母`。
  - B1 弹窗体系：补充按钮顺序（从左到右确认/编辑在前、取消/关闭在后；危险确认危险按钮在左、取消在右且取消为默认/初始焦点）、查看可编辑 Enter=编辑、ImagePreview persistent=true 仅头部关闭按钮（Esc/遮罩不关闭）。
  - A5「OcrLabelSupMtrlService.importAll」：删除「两字段同而 mtrlCode 不同=合法新记录」，改为「库中或本批内同 `(sup_id, sup_mtrl_code)` 不同 `mtrl_code` 视为行级错误 `该供应商下物料编码 \"x\" 已存在` 并阻止整批导入（与实体唯一约束 `(sup_id, sup_mtrl_code)` 一致；源实现该分支实际 flush 会触发数据库唯一约束异常）」；同步供应商删除预检两文案、可空文本空串归一（仅零长度空串→NULL，表达式/标识/特征不 trim，remark 先 trim）说明。
  - 会话域/页面缓存相关条目同步为单窗口清空全部会话态（缓存、编辑态、弹窗栈、Toast、待处理任务、代际、Shell 状态、页面全局 reset、`watch_port.stop()`），不销毁重建窗口。
- 修订 `docs/specs/06-ui-capabilities.md`（对应章节正文同步，消除冲突表述）：
  - 弹窗 persistent 语义：默认持久弹窗点击遮罩不关闭；Esc 触发取消/关闭按钮动作；仅 ImagePreviewDialog 不响应 Esc/遮罩、仅头部关闭按钮可关闭；SearchDialog/ThemeDialog 保留点击遮罩/Esc 关闭规则。
  - 弹窗按钮顺序与查看态 Enter=编辑；危险确认 Enter/Esc=取消且初始焦点取消；单行 Input.accepted 与 Enter 一致。
  - 会话域：将「登出/授权到期销毁重建主窗口（`AppWindow::new(session)`）」改写为单窗口清空全部会话态（页面缓存、编辑态、弹窗栈、Toast、待处理任务、代际、Shell 状态、页面全局 `reset_page_globals`、`watch_port.stop()`），与 P-24 一致；缓存页 `activate()` 首次加载后幂等。
  - 弹窗宽度与实现（Sup/SupMtrl 480、User 560、关联供应商/规则查看 600）、SearchDialog 拼音/类名/关键词匹配、页面切换 150–300ms 淡入（实现 200ms）、`PopupMenu` 根内绝对定位 overlay（不用 PopupWindow 定位）。
- 在 `docs/parity/README.md` 追加（编号连续 P-13..P-25，状态均 `待 P6 签收`，除非已有用户决策）：
  - `P-13` 分页/模板启用池稳定次序：分页排序同值追加 `id DESC`；`findEnabled` 在 `priority ASC` 后追加 `id ASC`；子表一律 `id ASC`（源同值次序未定义）。
  - `P-14` 关键词模糊搜索使用 SQLite `LOWER()`（仅 ASCII 大小写折叠；绑定前 keyword 转小写）；中文无大小写、非 ASCII 拉丁字母与源 `Locale.ROOT` 有差异。
  - `P-15` 系统配置卡片 4「默认打印机」下拉在 P1 使用 `EmptyPrinterLister` 空列表，打印机枚举在 P3a 接入。
  - `P-16` 系统配置卡片 1 文件夹监控在 P1 使用 `UnavailableFolderWatch` 占位（启动失败 `监控启动失败: 文件夹监控模块尚未接入`）；P1 不实现登录自动恢复监控与登录后自动隐藏入托盘，P2/P3c 接入。
  - `P-17` 标签模板「从图生成」在 P1 仅保留入口（含 VIEW 只读打开）与占位弹窗（正文 `从图生成工作台将在后续版本提供`），工作台在 P5 接入。
  - `P-18` 关于弹窗「Rust 版本」显示 `rustc --version` 首行 trim（构建脚本注入，失败 `unknown`）；操作系统显示简化为 `Windows（x86_64）` 风格（无 FFI），源为 `os.name os.version（os.arch）` 与 `java.version（java.vendor）`。
  - `P-19` 供应商删除由服务层前置预检：模板关联报 `供应商已被标签模板关联，无法删除`，物料关联报 `供应商已被供应商物料引用，无法删除`（源为数据库外键异常消息透传）。
  - `P-20` Excel HSSF 由 calamine 读取；`DateTime` 单元格以十进制 Excel 序列号文本输出、`DateTimeIso`/`DurationIso` 原样输出、数字无科学计数法；复杂显示格式/公式缓存与 POI `DataFormatter` 存在差异。
  - `P-21` 供应商物料同 `(sup_id, sup_mtrl_code)` 不同 `mtrl_code`：源 `importAll` 注释/规格曾称合法新记录，但实体唯一约束使实际 flush 抛 DB 异常；Rust 统一按行级错误聚合阻止整批（规格 A5 已同步修订）。
  - `P-22` 可空文本落库口径：仅零长度空串写 NULL（`None`），不 trim 表达式/标识/特征（仅空格保留 `Some(" ")`）；`remark` 先 `java_trim`；签名 `None≡""` 不 trim；清除 `image_path` 空串写 NULL（源 JPA 可能存空串，读取语义等价）。
  - `P-23` OneOCR 可用性检查 P1 仅检查 `{data_dir}/oneocr/<变体>/` 三件套，不探测 Windows Appx 安装目录；Appx 回退随 P2 引擎接入补齐。
  - `P-24` 会话登出/到期采用 P0 单窗口清空全部会话态（页面缓存、编辑态、弹窗栈、Toast、待处理任务、代际、Shell 状态、调用 `watch_port.stop()`），不销毁重建窗口；源为销毁主窗口后重建。
  - `P-25` 导航搜索使用 Rust `pinyin = "=0.10.0"` 生成拼音全拼/首字母，匹配标题、简单类名（如 `OcrMatchView`）与关键词（`sys`），未包含 Java 全限定类名（`com.bajins...`）；拼音库对多音字/非中文字符处理与源 tinypinyin 可能存在细微差异。

- [ ] **Step 3: 全量验证**

Run:
```
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build -p ol-app
grep -n "500ms\|销毁.*主窗口\|AppWindow::new(session)" docs/specs/02-ui-data-contracts.md docs/specs/06-ui-capabilities.md
grep -rn "allow(dead_code)" crates/ol-app/src crates/ol-core/src
```
Expected: 前四条全部通过、零警告；规格 grep 无匹配（旧冲突表述已消除）；临时 `allow(dead_code)` 无残留（已由 Task 11/12/14/17/19 的生产接线消除）。

- [ ] **Step 4: GUI 冒烟清单（人工，数秒内可完成）**

`cargo run -p ol-app`（使用已有可登录数据目录或临时目录走启动流）：
1. 启动页与登录页：登录提交与数据库初始化期间界面可轮询不卡死；成功/失败后 busy 状态正确复位；初始化失败显示 `初始化失败: ...`。
2. ADMIN 登录 → 导航 11 页均可进入；OPERATOR 登录看不到用户管理/数据库查询，系统配置可见；搜索 `dayin`/`dy` 命中打印模板与打印机查询、`sys` 命中系统配置、`OcrMatchView` 命中识别中心。
3. 供应商管理：新增/编辑/复制/查看（弹窗宽 480，查看可切编辑，按钮顺序「编辑」「关闭」→「确认」「取消」）、删除确认、导入（xlsx/xls，错误弹窗区分明细与 IO 失败）、导出模板（另存后文件存在）。
4. 供应商物料：可搜索下拉（输入名称/编码过滤、选择后 editor 显示 code；仅查看态禁用；编辑可更换供应商；手改 editor 不一致提示 `请从下拉选择供应商`）、复制清空供应商与供应商物料编码、导入/模板（对话框标题 `选择供应商物料导入文件`/`保存供应商物料导入模板`）、同 pair 不同 mtrlCode 导入报行级错误。
5. 目标字段：新增/编辑/复制/查看；删除被规则引用字段提示错误 toast。
6. 标签模板：列表删除/双击查看/右键编辑复制、参考图缺失提示文案；详情 ADD→保存→VIEW、EDIT→放弃确认、COPY 编码清空、参考图选择（待选显示文件名 Label、置脏）/预览/清除（保存后显示完整路径 Hyperlink）、关联供应商新增/编辑/取消关联（新增下拉显示 `名称 (编码)`，编辑已有关系供应商只读，VIEW 仅查看关联）、规则只读弹窗、从图生成占位弹窗（VIEW 可只读打开）；保存保留既有规则/关联 id 与 created_at；保存后列表规则数/供应商数刷新；删除后返回列表。
7. 用户管理：新增（默认 OPERATOR，宽 560）、编辑（密码留空不改）、查看（`********`）、禁用自己/最后一个管理员报错、删除保护。
8. 数据库查询：左表右键复制表名、右表单元格右键复制/Ctrl+C，toast `已复制到剪贴板`；右键菜单为根内定位浮层。
9. 系统配置：卡片 1 归档行禁用联动；目录未变/无效/有效三种保存路径与 toast（含监控中重启/预检失败停止）；卡片 2 档位联动/不可用提示；卡片 3/4/5 保存 toast；关闭行为下拉仅「最小化到托盘」「退出程序」两项，未配置显示 prompt 且无清除项，保存后点 ✕ 生效。
10. 会话域：登出后重登，页面缓存清空（标签模板回到列表态）、页面全局状态（列表/详情/表单/错误/loading/选中/弹窗 flag）由 `reset_page_globals` 重置无旧会话残留、弹窗/Toast/后台任务无残留更新。
11. 弹窗/Toast：右上角 Toast 自动消失与悬停暂停；Esc/Enter/Tab 焦点循环；单行输入 Enter 触发默认动作；ImagePreview 仅头部关闭按钮（Esc/遮罩不关闭）、缩放/平移/双击复位生效；关闭窗口确认后无残留进程（`tasklist | findstr ol-app` 为空）。

- [ ] **Step 5: 提交**

提交：`feat(p1): complete config domain pages, excel import and session integration`

---

## Self-Review

- **Spec 覆盖**：P1 路线图条目逐项映射——数据层/服务层（Task 1–7）、Excel（Task 3/4/13/14）、UI 基础设施（Task 8–12）、业务页（Task 13–20）、会话域/权限/缓存/拼音导航（Task 12/21）、差异与占位边界（Task 10/12/20/21）。
- **类型一致性**：`PageQuery/PageResult`（Task 1）贯穿仓储与服务及 `PagedTableState`（Task 11）；`MessageSpec`（Task 10）被 Task 13–20 复用；`ImportTaskResult`（Task 13）被 Task 14 复用；`TaskRunner/PendingTasks/SessionEpoch`（Task 9）被 Task 12–20 复用；`ConfigServices`/`FolderWatchPort`/`PrinterLister`（Task 12）由页面控制器消费；`OcrEngineType/ModelTier`（Task 1）由 Task 2/20 消费；`PageController: Any` + `with_current_page`（Task 12）由 Task 13–20 统一使用。
- **P0 依赖标注**：`nav::can_access`、`PageId::is_admin_only`、`NavItem`（无 `admin_only`）保持现状，Task 12 只新增 `accessible_page`/`class_name`/`search_keywords` 与拼音搜索；`AuthService::create_user` 保留并扩展 `create_user_with_remark`；`SystemConfigService::new` 保留并增加 `new_with_invalidator`；`AppContext::build_context` 签名扩展为 `Result` 并增加 `build_context_with_ports`；`StartupController`/`ShellState` 缓存类型与代际字段扩展；`LicenseValidator` 新增 `get_first_install_time`；`app::AppState::refresh_close_action` 被系统配置页复用但 `app.rs` 实现不改；`User` 手写 `Debug` 脱敏保留并补充新字段。
- **已裁决要点（全部生效）**：
  1. 供应商物料保留 `(sup_id, sup_mtrl_code)` 唯一键、不建 v2；库内与批内同 pair 不同 `mtrlCode` 均为行级错误并阻止整批；Task 21 修正 02 规格 A5 并登记 parity P-21。供应商删除同时预检模板与物料关联，文案分别为 `供应商已被标签模板关联，无法删除`、`供应商已被供应商物料引用，无法删除`（parity P-19）。
  2. `PrinterLister`（P1 空列表）与 `FolderWatchPort`（`UnavailableFolderWatch`，`start` 返回 `文件夹监控模块尚未接入`）作为 `AppContext` 注入端口（Send+Sync，默认实现），P2/P3a 替换；P1 不实现登录自动恢复监控/自动入托盘（parity P-15/P-16）；会话清理预留 `watch_port.stop()` 钩子。
  3. RuleGen 占位标题 `从图生成 · 规则配置`、正文 `从图生成工作台将在后续版本提供`，VIEW 可只读打开（parity P-17）。
  4. 导航拼音搜索纳入 P1（Task 12），`pinyin = "=0.10.0"`；`PageId` 增加简单类名与关键词（SystemConfig `sys`），搜索匹配标题/类名/关键词 + 拼音全拼/首字母并保持权限过滤（parity P-25）；页面切换 200ms 淡入。
  5. 关于弹窗 `OL_RUSTC_VERSION` 取 `rustc --version` 首行 trim（失败 `unknown`），OS 简化显示 `Windows（x86_64）` 风格且不加 FFI（parity P-18）。
  6. 关键词大小写保留 SQLite `LOWER()` + parity P-14（绑定前 keyword 小写），不启用 `rusqlite` functions。
  7. 依赖版本：`calamine = "=0.38.0"`、`rust_xlsxwriter = "=0.79.4"`、`uuid = "=1.29.3"`、`tokio = "1.55"`（`rt-multi-thread,sync,time`）、`pinyin = "=0.10.0"`；设计文档 calamine 0.40 已被本地验证 0.38.0 取代；Task 3 补 `DurationIso` 与确定性 `DateTime`/`DateTimeIso` 口径（parity P-20）。
  8. 提交两个 HSSF `.xls` 夹具（精确表头/数据行/生成方式见 Task 3），不提交 Java 源。
  9. 会话域单窗口清空全部会话态（缓存、编辑态、弹窗栈、Toast、待处理任务、代际、Shell 状态、`watch_port.stop()`），不销毁重建窗口（parity P-24）；缓存页 `activate()` 首次加载后幂等。
  10. 可空文本仅零长度空串写 NULL（不 trim 表达式/标识/特征；remark 先 `java_trim`；签名 `None≡""` 不 trim）（parity P-22）。
  11. 关闭行为下拉对齐源 UI：`未设置（每次点 ✕ 询问）` 仅为未配置 prompt，不是可选项；选项仅「最小化到托盘」「退出程序」，不新增清除路径，不改 `app.rs::refresh_close_action`。
  12. ImagePreview persistent=true 仅头部关闭按钮（Esc/遮罩不关闭）；`fit_scale = min(view_w*0.85/img_w, view_h*0.78/img_h, 1.0)`，小图 200×100 → 1.0。
  13. 弹窗按钮顺序从左到右确认/编辑在前、取消/关闭在后；查看可编辑 Enter=编辑；危险确认 Enter/Esc=取消且初始焦点取消；`limit_error_lines` 用 `split('\n')` 丢弃尾部空串；`MessageSpec` 提供 `with_detail` 构造入口。
  14. 子表保存按 `(template_id,target_field)`/`(template_id,sup_id)` 同步（`sync_rules`/`sync_sups`），保留既有 `id/created_at/created_by`，新增插入、缺失删除。
  15. SupMtrl 仅 VIEW 禁用供应商下拉；ADD/COPY/EDIT 可选并提交且均执行 `validate_selected_supplier`；文件对话框标题 `选择供应商物料导入文件`/`保存供应商物料导入模板`。
  16. 关联供应商弹窗编辑器文本为 `名称 (编码)`（`supDisplay`），`sup_rel_validate` 比较 display 文本；VIEW 只读 `查看关联`（`edit_allowed=false`）；非 VIEW 双击已有直接打开可编辑 `编辑关联`（供应商只读，可改标识/特征/优先级）；新增关联供应商可选。
  17. 图片规则：`has_image = pending_image.is_some() || image_path 非空白且 Path::is_file()`；选择/清除置 dirty；持久化路径 Hyperlink 显示完整路径，待保存显示文件名 Label；文案 `参考图文件不存在: {path}`（列表点击缺文件）、`模板参考图文件加载失败: {path}`（详情加载失败）、`图片预览加载失败: {msg}`（新选图预览失败）；rfd 过滤器名 `图片`。
  18. 系统配置卡片 1 严格按源 `applyWatchConfig` 步骤；所有 `set_*`/`find_enabled`/模板/打印机/预检经 `spawn_task`；卡片 2 切换引擎取当时 `get_ocr_model_tier()` 再按新引擎支持集回退。
  19. OneOCR 可用性 P1 仅查 `{data_dir}/oneocr/<变体>/` 三件套，Appx 回退随 P2（parity P-23）。
  20. 页面表单提供 normalized/`to_entity` 纯函数承载 trim：Task 15 字段编码/名称/备注、Task 18 用户名/备注、Task 13/14 备注按源 `java_trim`；表达式/标识/特征不 trim；测试断言。
  21. 所有空串/空白判定统一 `java_trim`/`java_is_blank`；Task 2 `get_fuzzy_threshold` 使用 `java_trim` 后解析（测试 `" 0.8 "`）；非法 `default_printer_id`/`template_id` 返回 `None`。
  22. 弹窗宽度：Sup/SupMtrl 480（源 FormDialog 默认）、User 560、关联供应商/规则查看 600；Task 21 同步更新 `docs/specs/02-ui-data-contracts.md` 与 `docs/specs/06-ui-capabilities.md` 并登记全部 parity。
  23. 复审修订：TaskRunner panic/取消按泛型 `T` 生成 `Err::<T, AppError>`、`deliver_task_outcome` 兜底；`PendingTasks::take_handler` 先取 handler 释放借用再执行；登录请求 token（`login_request` + `is_current_login_request`）丢弃旧认证结果；db_setup 成功保持 busy 到 1s Timer；SupMtrl 仓储别名 `m`/`s` 与 JOIN 填充；Copy 表单 `id=0`；`ui/app.slint` 显式 import+export 所有 Rust 访问全局；Sidebar 品牌双击三层转发链；ImagePreview 通过 `DialogState.preview-image/preview-zoom/offset` 与回调真实接入 `PreviewState`；`Input.edited` 仅接 `TextInput.edited`、`read-only` 映射与各控件 `take-focus()`、单行 `Input.accepted` 接默认动作；`open_message(controller, ...)` 签名修正；`06` persistent/Esc 语义与 `02` 淡入/拼音/按钮/A5/单窗口会话修订；分页测试数学修正；`ensure_services` 同时检查 auth+config_services；`with_page` 纯函数 downcast 测试；`reset_page_globals` 会话清理；`OperationGate` 卡片 1 串行化；`ModelTier::as_key` 枚举名往返；Task 8 临时 dead_code allow 在生产接线后清除。
