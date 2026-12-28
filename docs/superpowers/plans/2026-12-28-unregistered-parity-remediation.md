# 未登记 parity 差异修复计划（2026-12-28）

> 状态（2026-12-28）：已实施高/中优先级可落地项并补登 parity P-255～P-294；2026-12-28 后续六轮已补导航/主题/焦点/截图/表格/设计器与二级弹窗 Esc、启动页焦点陷阱、Inter 字体、UI 缩放、搜索键盘路径、规则工作台换行拆行与可变行高命中、Win32 窗口级隐藏手势捕获、`Theme.spacing-*` 间距令牌；未修复/保留项（P-258/268/271 等）及原因见 `docs/parity/README.md` 与 `docs/reviews/2026-12-28-unregistered-parity-findings.md`。全量测试结果见最终汇报。

> 来源：`docs/reviews/2026-12-28-unregistered-parity-findings.md` 对应审计发现（UI 25 项、后端 13 项）。
> 决策：全部可落地项修复；数据库名改为兼容源并保留防穿越；逐任务本地提交（Conventional Commits，无 Co-Authored-By）；不可消除或架构更优项登记 parity 待 P6 签收（编号从 P-255 起）。

**Goal:** 修复审计发现的未登记功能/交互差异，并把全部发现补登到 `docs/parity/README.md`。

**Architecture:** 按域拆分：ol-print 条码编码 → ol-core 数据/配置/服务 → ol-app 页面与 Slint 交互 → parity 台账与规格同步。每任务先补失败测试再实现，跑定向测试后提交，末尾全量 fmt/clippy/test。

**Tech Stack:** Rust 2024、Slint 1.19、rusqlite/SQLCipher、rxing 0.9.4、tokio/axum、tracing。

**Spec:** `docs/specs/01-license-security.md`、`02-ui-data-contracts.md`、`03-print-domain.md`、`04-ocr-pipeline.md`、`06-ui-capabilities.md`、`07-rulegen-workbench.md`、`docs/parity/README.md`。

## Global Constraints

- 只写本仓库与 `%TEMP%`；源项目只读。
- 库代码禁止 `unwrap()/expect()`（测试除外）；保留 `unsafe_code = "deny"` 与 FFI 白名单。
- 提交前 `cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`。
- 提交信息 Conventional Commits，禁止 `Co-Authored-By`。
- parity 编号从 P-255 起续写；用户签收状态不由实现者代填（修复项写“已修复（待 P6 签收）”，差异项写“待 P6 签收”）。

## Review Focus

- 模板字符集：`charSet` 为 null/空/大小写混合/非 UTF-8 时 QR/DataMatrix/Aztec/PDF417 的输出与源一致，且不 panic。
- 数据库名：含中文、点号、空格、长名称可打开既有库；含 `/`、`\`、`. / ..`、NUL 被拒绝，路径不逃逸数据目录。
- 审计列：仅名称/备注变化时，既有规则/关联/导入未变行 `updated_at/updated_by` 不变。
- 规则工作台：编辑替换规则后不切换焦点直接确认/测试，使用最新文本。
- 交互细节：默认按钮 Enter、焦点陷阱、关闭行为回退、属性面板展开态不因选中变化重置。

---

### Task 1: 矩阵码 `charSet` 对齐

**Files:**
- Modify: `crates/ol-print/src/barcode/encode.rs`（`encode_matrix` 增加 charset 参数与 hints）
- Modify: `crates/ol-print/src/render/ops.rs`（`emit_barcode` 传 `panel.char_set`，null→`UTF-8`，小写）
- Test: `encode.rs` 模块测试 + `render/ops.rs` 测试

- [ ] 先写失败测试：GBK 与 UTF-8 中文 QR 位矩阵不同；默认等价 `utf-8`；`charSet=None` 走 UTF-8。
- [ ] 实现：`encode_matrix(format, text, ecc, char_set: Option<&str>)`；`CharacterSet` 取 `char_set.unwrap_or("UTF-8").to_lowercase()`。
- [ ] 跑 `cargo test -p ol-print` 并提交 `fix(print): honor template charset for matrix barcodes`。

### Task 2: 数据库名兼容源并保留防穿越

**Files:**
- Modify: `crates/ol-core/src/db/mod.rs`（`DbName::parse` 规则与测试）
- Modify: `crates/ol-app/src/pages/db_setup.rs`（移除额外格式错误文案/校验或同步规则；Enter 提交归 Task 10）
- Test: `db/mod.rs`、`db_setup.rs`、`context.rs` 相关测试

- [ ] 新规则：去除首尾？保持源精确语义：非空、无路径分隔符 `/` `\`、非 `.`/`..`、不含 NUL、不含 Windows 非法字符 `<>:"|?*`？决策：仅拒绝空、路径分隔符、`.`/`..`、NUL；允许中文、空格、点号、长度 ≤ 255 字节（Windows 文件名上限）；错误文案更新为“数据库名称格式不正确”。
- [ ] 更新测试：允许 `中文 库.v1`、超 64 字符名称；拒绝 `../x`、`a/b`、`a\b`、`.`、`..`、空、NUL。
- [ ] 跑 `cargo test -p ol-core --lib db` 与 `-p ol-app db_setup`，提交 `fix(db): allow existing database names while blocking path traversal`。

### Task 3: 模板子项与供应商导入仅更新脏行审计列

**Files:**
- Modify: `crates/ol-core/src/db/repo_ocr_label_tpl.rs`（`sync_rules`/`sync_sups` 比对业务字段，未变化跳过 UPDATE）
- Modify: `crates/ol-core/src/service/ocr_label_sup.rs`（导入已存在供应商未变则跳过 UPDATE）
- Test: 两模块现有测试 + 新增“未变化行审计列保持不变”

- [ ] 失败测试：改模板名称/备注后 sync，旧规则/关联 `updated_at` 保持；导入同名同值供应商不刷新 `updated_at`。
- [ ] 实现字段比较（`OcrLabelTplRule`/`OcrLabelTplSup` 业务列 + remark；sup: name/enabled/remark）。
- [ ] `cargo test -p ol-core`，提交 `fix(core): keep audit columns for unchanged child rows`。

### Task 4: 配置解析失败与 `app.license.*` 可配置

**Files:**
- Modify: `crates/ol-core/src/config.rs`（读取 `app.license.trial-days/expiry-warning-days/expiry-danger-days`；YAML 解析失败处理）
- Modify: `crates/ol-core/src/license_service.rs`、`crates/ol-app/src/context.rs`、`countdown.rs` 等使用点
- Test: config/license/countdown 单测

- [ ] 调研源行为并决定：配置加载失败返回明确错误（启动期展示/记录并退出）还是保留默认（若 CLI 兼容风险过大则登记差异）。优先按源：解析失败记录错误并失败启动，不静默回退；缺失文件仍生成模板。
- [ ] 增加 `LicensePolicy`（trial_days/expiry_warning_days/expiry_danger_days）从 Config 传入 `LicenseService`/倒计时/守卫，默认 30/30/7；校验非法值按默认回退。
- [ ] 测试覆盖外部 yml 覆盖值与非法/损坏 yml 行为；提交 `fix(config): honor license policy keys and fail on invalid config`。

### Task 5: OCR 识别中心字段行刷新与打印数据

**Files:**
- Modify: `crates/ol-app/src/pages/ocr_match.rs`（`set_fields` 已渲染时仅更新已有行标签，不增删/重排；`field_values` 只含当前行）
- Test: `ocr_match.rs` 相关单测

- [ ] 失败测试：渲染后字段字典删除/禁用/新增不改变既有 `field_rows` 行集合与顺序，仅标签名称更新；打印数据不含已删除字段。
- [ ] 实现后跑测试并提交 `fix(ocr): preserve rendered field rows when field dictionary changes`。

### Task 6: JSON URL 严格校验

**Files:**
- Modify: `crates/ol-app/src/designer/dataset_fetch.rs`（校验 `http(s)://host` 形态，拒绝 `http:/x`、`http:x`、`http:\x` 等）
- Test: `dataset_fetch.rs` 单测

- [ ] 失败测试覆盖源拒绝的畸形 URL 与合法 URL。
- [ ] 实现并提交 `fix(designer): reject malformed JSON URLs like source`。

### Task 7: 规则工作台替换规则草稿、不可见字符与确认弹窗

**Files:**
- Modify: `crates/ol-app/ui/dialogs/rulegen_workbench_dialog.slint`、`rulegen_confirm_dialog.slint`
- Modify: `crates/ol-app/src/pages/rulegen.rs`（提交草稿入口/显示转义）
- Test: `rulegen.rs` 单测 + 必要 Slint 编译验证

- [ ] 先验证失焦/确认时序：确认/测试/模板等按钮触发前提交当前草稿（可新增 `RuleGenState.commit-drafts` 或按钮先调用 `escape-committed`）。
- [ ] 文本/码内容条按源显示控制字符 `\x{XX}` 并按 `\n` 拆行（若改动过大，至少转义不可见字符并登记换行差异）；
- [ ] 确认弹窗警示区支持滚动；二级弹窗初始焦点/Esc 归属按源核对后修正或登记。
- [ ] 提交 `fix(rulegen): flush pending edits and align rule workbench display`。

### Task 8: CodeSoft COM 调用 flags 对齐

**Files:**
- Modify: `crates/ol-print/src/engine/provider/codesoft.rs`（变量赋值走 `backend.call("value", [..])`，或新增与 SWT invoke 等价的 METHOD|PROPERTYGET 调用）
- Test: `codesoft` 假后端测试

- [ ] 对照源 `CodeSoftUtils` 调用序列补失败测试（假后端断言 value 用调用语义）。
- [ ] 实现后跑 `cargo test -p ol-print`，提交 `fix(print): align codesoft variable assignment dispatch flags`。

### Task 9: 后端低风险项与发现回滚

**Files:**
- Modify: `crates/ol-core/src/service/ocr_label_sup_mtrl.rs`（校验差异按源决策或登记）
- Modify: `crates/ol-app/src/pages/developer.rs`（空密码提示）、`login.rs`（系统错误区分）
- Modify: `crates/ol-app` 中 `app.name` 透传（启动页/托盘/退出确认/Slint 全局属性）
- Modify: `crates/ol-print/src/discovery/service.rs`、`ol-app/src/discovery_services.rs`（回滚清理 registry/运行态）
- Test: 对应单测

- [ ] 逐项验证源码后修复可落地项；不可取/架构更优项登记 parity。
- [ ] 跑受影响 crate 测试，提交 `fix(app): align startup error copy and discovery rollback`。

### Task 10: Shell / 启动页交互对齐

**Files:**
- Modify: `crates/ol-app/ui/pages/shell.slint`（搜索弹窗空关键字/关闭文案/焦点陷阱、主题/诊断弹窗 Tab 圈闭、标题栏用户 Popover Esc 与键盘遍历）、`ui/widgets/title_bar.slint`（窗口按钮键盘可达）
- Modify: `crates/ol-app/ui/layout/sidebar.slint`（导航键盘焦点/方向键）
- Modify: `crates/ol-app/ui/pages/db_setup.slint`/`developer.slint`、`ui/pages/login.slint`、`ui/app.slint`
- Modify: `crates/ol-app/src/nav.rs`、`pages/login.rs`、`pages/developer.rs`、`pages/db_setup.rs`、`close_handler.rs`、`shell.rs`、`countdown.rs`、`pages/license.rs`
- Test: 对应 Rust 纯逻辑单测 + Slint 编译

- [ ] 搜索弹窗：空关键字不返回结果；按钮“关闭”；仅结果选择后 Enter 打开；焦点陷阱。
- [ ] 导航树方向键/Enter；登录后聚焦导航。
- [ ] DB 配置页 Enter 提交（默认按钮语义统一评估）；开发者页密码聚焦/保留输入/相邻点击手势；许可证倒计时仅试用活跃显示；关闭行为弹窗始终三项、托盘不可用回退危险确认；Ctrl+W 截当前页（按内容区裁剪）或登记；header Popover Esc/键盘。
- [ ] 主题弹窗点击即切换与 Esc 丢弃、补齐焦点陷阱（P-86 可关闭部分）；Inter/缩放/硬编码颜色若无法本轮处理维持登记。
- [ ] 提交 `fix(ui): align shell and startup interactions`。

### Task 11: 配置页与通用控件交互

**Files:**
- Modify: `ui/dialogs/tpl_sup_rel_dialog.slint`、`src/pages/label_tpl.rs`（失焦回填）
- Modify: `src/image_preview.rs`（中心缩放锚点）
- Modify: `ui/widgets/searchable_combo.slint`（空查询收起）、`ui/pages/sup.slint`/`sup_mtrl.slint`（导入禁用）
- Modify: 表单查看→编辑校验（`user.rs`/`sup.rs`/`field.rs` 与对应 slint，按源核实）、`label_tpl.rs`/`ui/pages/label_tpl.slint`（参考图入口与点击 Error）、`ui/pages/ocr_match.slint`（识别号点击复制）、`system_config.rs`（未设置关闭行为保存清键+toast）、`pages/database_query`（加载态保持改进并登记或对齐）
- Test: 对应 Rust 单测

- [ ] 逐项失败测试→实现→测试→提交 `fix(ui): align config page interactions`。

### Task 12: 设计器与打印机查询交互

**Files:**
- Modify: `crates/ol-app/src/pages/printer_designer.rs`、`ui/widgets/designer_property_pane.slint`（选中变化保持展开组/滚动位置）
- Modify: `ui/pages/printer_query.slint`、`pages/printer_query.rs`（表头排序、行选中、滚动）
- Modify: `ui/dialogs/printer_tpl_file_dialog.slint`（只读引擎字段可聚焦）、`ui/widgets/designer_canvas.slint`（resize 光标）
- Test: 对应 Rust 单测

- [ ] 逐项实现并提交 `fix(ui): align designer pane and printer query interactions`。

### Task 13: Parity 台账与规格补登

**Files:**
- Modify: `docs/parity/README.md`（新增 P-255 起条目、修订 P-197 等失真描述）
- Modify: specs（`docs/specs/01`、`02`、`03`、`06`、`07` 对应交互/配置/数据库名裁决）
- Create: `docs/reviews/2026-12-28-unregistered-parity-findings.md`（审计发现清单，便于追溯）

- [ ] 逐条登记所有修复项（“已修复（待 P6 签收）”）与未修复/登记录（“待 P6 签收”，含原因）。
- [ ] 提交 `docs(parity): record unregistered findings and fixes`。

### Task 14: 全量验证

- [ ] `cargo fmt --all --check`
- [ ] `cargo clippy --workspace --all-targets -- -D warnings`
- [ ] `cargo test --workspace`（预期 ≥2130 passed / 0 failed / 11 ignored）
- [ ] 如可行跑 `cargo build -p ol-app` 与短启动冒烟，无残留进程。
- [ ] 汇报结果与未验证项。
