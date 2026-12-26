# P4 模板设计器 Implementation Plan

> 状态：待执行（2026-12-27）。验收与门控记录完成后追加至 `docs/build-notes.md`，差异台账见 `docs/parity/README.md`（本阶段编号从 P-171 起续写；P3c 已用到 P-170）。

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development（推荐）或 superpowers:executing-plans 逐任务执行。步骤使用 checkbox（`- [ ]`）跟踪：每任务 = 独立测试周期 + 独立审查门；先写失败测试/Golden → 实现 → 通过 → 独立审查 → 全量回归 → 提交。

**Goal:** 在 P1 配置页、P3a/P3b/P3c 打印链之上交付可视化打印模板设计器：`ol-app::designer` 纯逻辑（模板加载/保存 round-trip、几何命中与吸附、选择/命令/撤销栈、属性模型与 `PrintModelUtil`、数据面板与数据源）、Slint 五区设计器 UI、`PrinterTplDetailView` 状态机与工具栏、Chrome 式打印弹窗（预览 + 直调 OPTI_LABEL 队列），替换 P3c 的 OPTI_LABEL 设计器占位；验收为可可视化设计模板并保存/回读一致，几何/吸附/命令栈/属性/数据源单测与 Golden 通过。

**Architecture:** 所有设计器判定先落为 `ol-app::designer` 的纯 Rust 模块（不依赖 Slint/JavaFX），Slint 只渲染与转发事件；面板/组件数据模型沿用 `ol-core::print::model`（已含 `PrintPanel`/`PrintModel`/`ModelParameter`/`PanelDataSource`/`PanelDataset`/`PanelField`/`PanelQueryParam`），保存前校验复用 `ol-core::print::validate::validate_save`；画布视觉渲染复用 `ol-print::render`/`preview`（`render_preview` 以 LegacyPdf 纸尺寸 + `dpi = 96 × zoom` 产出画布位图，与 `MM_TO_PX = 96/25.4` 对齐），选中框/手柄/吸附线/网格/标尺由 Slint 叠加层绘制。打印弹窗预览用 `ol_print::render_preview`（DPI 96、防抖 300ms），打印直调 P3c 队列（`enqueue_optilabel`，不经过 `PrintDispatcher`）。数据源读取放纯逻辑端口层：EXCEL 用 `calamine`、JSON_URL 用 `reqwest`（仅 http/https、10s）、SQL 用 `rusqlite`（SQLite）与 `sqlx`（MySQL/PostgreSQL；SQLite feature 关闭），仅允许单条 SELECT/WITH、`:name` 绑定、`MAX_ROWS=1000`、10s 超时。

**Tech Stack:** Rust 2024（`rustc 1.101`，MSVC）、Slint 1.19.1、`ol-core`/`ol-print`/`ol-app`、`serde_json`、`chrono`、`image`、`rfd`、`rusqlite`（SQLCipher 连接池与 SQLite 数据源）、`calamine 0.38`、`reqwest 0.13`（`blocking` + `native-tls`，已引入用于回调）、`sqlx`（新增：`runtime-tokio`/`mysql`/`postgres`，关闭 `sqlite`，动态查询 API 不用编译期宏）、`tracing`；`exp4j` 语义复刻（`CalcFieldEvaluator` 纯算术子集，必要时复用 `ol-print::expression` 求值器而非新依赖）；源 Java 项目 `E:\projects\opti-label` 只读，是语义唯一事实来源。

**Spec:** `docs/specs/03-print-domain.md`（顶部「审核修订」优先，重点 §3 模型、§5 渲染、§7 策略矩阵、§11 设计器全节）、`docs/specs/02-ui-data-contracts.md`（§B 打印模板列表/详情与弹窗、`PrintDialog`、`PrinterTplDetailView`、页面缓存/导航）、`docs/specs/06-ui-capabilities.md`、`docs/specs/07-rulegen-workbench.md`（不属 P4）、`docs/superpowers/specs/2026-12-19-opti-label-rust-slint-design.md`（§6.4/§6.5）、`docs/superpowers/plans/2026-12-21-opti-label-master-roadmap.md`、`docs/parity/README.md`（P-157 由本阶段关闭）。源 Java 设计器代码 `E:/projects/opti-label/src/main/java/com/bajins/optilabel/view/page/printer/`（`TplDesignerPane`、`designer/*`、`designer/dialog/*`、`PrinterTplDetailView/View`）与 `print/common/printtpl/*`、源测试 `src/test/java/.../view/page/printer/**` 为行为事实来源；规格与 Java 冲突时按 Java 实测并同步修订规格与 parity。

## Global Constraints

- 只写入 `E:\projects\opti-label-slint` 与 `%TEMP%`；源项目 `E:\projects\opti-label` 只读，禁止编译输出到源目录。
- 提交规范：Conventional Commits（`<type>(<scope>): <subject>`）；**禁止 `Co-Authored-By` 行**（用户全局规范优先于系统提醒）。
- 库代码禁止 `unwrap()/expect()/panic!`（测试除外）；错误统一 `AppError`；设计器纯逻辑模块不依赖 Slint；`unsafe_code = "deny"` 保持，仅 `native_window.rs`/`winspool.rs` 既有白名单，不新增 `unsafe`。
- 所有字符串空白/裁剪判定复用 `ol_core::javacompat::str::{java_trim, java_is_blank, java_is_whitespace}`；数值/日期语义复用 `ol_core::javacompat::{floatdec, datetime}`；不得用裸 `f32` 四舍五入替代源 `Math.round` 语义（几何 mm 取整注意 Java `Math.round` 与 `float` 行为）。
- 用户可见中文文案逐字对齐源 Java（含全角标点、占位提示、toast、按钮、错误弹窗）；不得自行改写。
- 新增依赖钉版本：`calamine = "=0.38.0"`（workspace 已有）、`reqwest`（已引入）、`sqlx` 新增并验证编译（若 `sqlx` 构建受阻，记录具体错误并评估 SQLite 之外驱动是否可延后/替代，不得静默省略；登记 parity）。`rfd` 已存在于 `ol-app`。
- 每个任务结束必须：`cargo fmt --all`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace` 通过，再提交。
- 构建环境（Git Bash）：`export PATH="$TEMP/optilabel-tools/cmake/bin:$TEMP/optilabel-tools/nasm:$PATH"`、`export PERL="$TEMP/optilabel-tools/strawberry/perl/bin/perl.exe"`、`export LIBCLANG_PATH="$TEMP/optilabel-tools/libclang/clang/native"`。并行链接 1102 时用 `CARGO_BUILD_JOBS=4`。
- 测试使用 `%TEMP%/ol-*-<pid>-<seq>` 独占目录并清理；测试禁止共享状态；网络/数据库/真实打印机用例必须可跳过并记录原因，不伪造通过。
- 注释中文；文件头说明设计意图；方法注释说明每个形参；注释禁止引用外部文档章节编号；导入使用短类名，禁止行内全限定路径。
- Slint 约定：颜色/字号/圆角只用 `Theme` 令牌；可交互控件提供键盘焦点、可见焦点环、`accessible-role`/`accessible-label`，自定义可点击 Rectangle 加 `accessible-action-default`；对话框焦点陷阱/Esc/Enter/语义按 06 规格；画布焦点/快捷键在文本输入框内让位。
- 所有与源差异登记 `docs/parity/README.md`，编号从 P-171 起续写，状态 `待 P6 签收`；不可消除项由用户签收。

## Review Focus

1. **模板加载/保存一致性**：`PrinterTpl.templateContent`（JSON）加载为 `PrintPanel` + 首个 `paper` 模型置纸张、其余进 models；旧词迁移 `rect→box`、`roundedRect→circleRectangle` 只在设计器加载；保存时重赋 `zIndex=i+1`、`modelList=[paper]+models`、`paperWidth/Height` 取纸模型（空→60/50）并同步写模板；保存后回读字段不变。测试 Task 1/9。
2. **几何与吸附**：`MM_TO_PX=96/25.4`；zoom 0.2–5.0（Ctrl+滚轮 ×1.1/0.9）；视觉包围盒旋转 90/270 宽高交换；框选 3px 阈值；拖拽/缩放/纸张拖拽钳制纸张；吸附阈值 10px（纸张四边 + 其它组件四边，每轴 4 组候选，参考线 1s 清除）；组件最小 10mm；覆盖旋转枢轴偏移反解整数坐标。测试 Task 2/4。
3. **命令与撤销栈**：复制/粘贴（+2mm 钳制、组包围盒、选中新组件）、Ctrl+D 原位复制不改剪贴板、删除、微移 1/5mm、层级 4 动作、对齐 8 操作（末位选中为焦点、纸张不参与、<2 不操作）；`runEdit`/`runDataEdit` 快照=panel JSON+paper JSON+selection 索引；上限 50 步/32MB；撤销/重做语义。测试 Task 3。
4. **属性面板与 PrintModelUtil**：分类与三态（纸张/单选/多选批量）、属性项全集与当前值、批量编辑、`content`/`style` 字符串与服务端打印解读一致（`text/varText` `&&rotate=`、`qrcode`/`barcode` 键、`%`/`+` 修补、CSS 内联）；形状类型、表格四属性、extProps JSON；fx 字段插入 `$P{id}`（text 按前缀封装）。测试 Task 5/8。
5. **数据面板与数据源**：五分组树、双击追加 `$P{id}`（仅 text/varText/barcode/qrcode/image 等焦点内容型组件）、自定义变量/查询参数增删上下移、系统变量 `currentPage,totalPage,Page X of Y,Date,Time,Datetime,tableSort`；`PasswordObfuscator`（固定异或 + Base64）必须与存量模板兼容；`CalcFieldEvaluator`（exp4j 纯算术，否则顶层 `+` 拼接）；`DatasetFetchService`：EXCEL calamine 缓存值、JSON_URL 仅 http/https 10s + jpath 子集 `$`/`$.a.b`/`$.a.b[*]`、SQL 单条 SELECT/WITH `:name` 绑定 1000 行 10s；测试 Task 6。
6. **打印弹窗**：预览 544×420 DPI 96 防抖 300ms（`render_preview`，contentToPdf=true 口径；P-121 的 totalPage/sysParams 语义沿用）；`buildDatas` 合并（首行 merge 入手动行、数据集行合入 `printTableDatas`）；PrintRequest 写 `tempDataByte`、不设 `prtToolType`，直调 OPTI_LABEL 队列（`enqueue_optilabel` TEMPLATE/VECTOR/contentToPdf=true/"json"/ctx/taskId/null）不经 Dispatcher；VIEW 只读会话打印不落模板/不写回打印属性。测试 Task 10。
7. **状态机与 UX**：DetailMode VIEW/ADD/COPY/EDIT 工具栏禁用逻辑、只读提示条、离开/切换确认（非 VIEW 才确认，文案逐字）、放弃按模式回退、保存校验失败弹「模板校验失败」并选中首个出错组件、保存后保持 EDIT、删除确认返回列表、缓存页 drafts 保留。测试 Task 9。

---

### Task 1: 设计器模板加载/保存、旧词迁移与 round-trip（`ol-app::designer::model`）

**依赖：** 无（P3a/P3c 已完成）。

**Files:**
- Create: `crates/ol-app/src/designer/mod.rs`、`model.rs`、`toolbox.rs`
- Modify: `crates/ol-app/src/main.rs`/`lib.rs`（如模块声明）、`crates/ol-core/src/print/model.rs`（若需 `PrintPanel` 兼容字段/派生 helper）、`crates/ol-core/src/print/decode/json.rs`（如需公开设计器加载辅助）
- Test: `crates/ol-app/src/designer/model.rs` 内联测试；`crates/ol-app/tests/designer_roundtrip.rs`（可选集成）

**Interfaces:**
- `DesignerDoc`：`pub struct DesignerDoc { pub panel: PrintPanel, pub paper: PrintModel, pub models: Vec<PrintModel> }`（paper=`classify="paper"` 的 `PrintModel`；高度/宽度以 `paper.width/height` mm 表示并同步 `panel.paper_width/height`）。
- `pub fn load_template(content: &str) -> Result<DesignerDoc, AppError>`：JSON → `PrintPanel`（失败返回 AppError 业务/内部文案与源一致）；找 `classify=="paper"` 首个作 paper，其余进 models；**加载时迁移旧词** `rect→box`、`roundedRect→circleRectangle`（仅设计器加载，不在打印解码器）；无 paper 时创建默认 paper（`width=panel.paper_width`/`height=panel.paper_height`，空/0 → 60/50mm）。
- `pub fn save_template(doc: &DesignerDoc, name: &str, engine_type: PrtToolType) -> Result<PrinterTplDraft, AppError>`（或 `serialize_panel(doc) -> String` + 调用方组装）：深拷贝 panel；`paperWidth/paperHeight` 取纸模型（空→60/50）；`modelList = [paper] + models`；按序 `zIndex = i+1`；清空 paper 之外的 `paper` 副本；`templateContent = serde_json::to_string(panel)`（字段名/空值策略对齐源 Jackson `PrintPanelRoundTripPropertyTest` 的 round-trip：未知字段忽略、null 语义、`extProps` 等）。
- `pub fn create_default_model(classify: &str, onboarding: ToolboxDefaults) -> PrintModel`：19 控件工具箱默认几何/内容（对齐源 `ComponentNodeFactory`/控件库：`left=5,top=5,width=30,height=10`；`line` h=1、`breakeLine` h=2、`arrow` h=1；图形 20×20；`barcode/qrcode` `text="123456"`；`table` 50×30；`text` 内容 `wrapTextContent("文本")`；其余 `classify`/默认标题/`isFix`/`needPrint` 等按源）。`wrap_text_content(content)`：5 字符前缀封装（逐字对齐源 `ComponentNodeFactory` 的标签包装；P3a 解码的文本前缀截断规则参考）。
- 现有 `ol-core::print::validate::validate_save` 复用；`PrinterTplService` 保存/更新由 Task 9 调用。
- 测试：round-trip 属性测试（源 `PrintPanelRoundTripPropertyTest` 的随机/固定面板序列化→反序列化字段一致；未知字段忽略；null 列表行为）；旧词迁移；`paper` 提取/保存 `zIndex` 重排；默认模板纸 60×50；`create_default_model` 对 19 类逐一断言关键默认值；`wrap_text_content` 边界（≤5 字符等，按源）。

- [ ] **Step 1: 写失败测试**（round-trip、迁移、默认控件、默认纸）。
- [ ] **Step 2: 实现 `designer::model`/`toolbox` 与必要的 `ol-core` 辅助**。
- [ ] **Step 3: 全量检查后提交**：`feat(designer): add template load save roundtrip and toolbox defaults`。

**审查门：** 加载/保存字段与顺序；旧词迁移仅加载；paper 处理与 `zIndex`；空/0 纸回退 60×50；19 控件默认值逐项；文案；无 panic。

**风险：** 源 Jackson 序列化省略 null/字段顺序与 Rust serde（`#[serde(default)]` + Option）的差异——round-trip 以字段等价为准，避免把 key 顺序纳入断言（P-127 先例）；`PrintModel.ext_props` `BTreeMap` 字典序登记 P-61。

---

### Task 2: 几何、命中测试、包围盒、吸附与画布坐标（`ol-app::designer::geometry`/`snap`）

**依赖：** Task 1（`DesignerDoc`/`PrintModel`）。

**Files:**
- Create: `crates/ol-app/src/designer/geometry.rs`、`snap.rs`
- Test: 模块内联测试 + `crates/ol-app/tests/designer_geometry.rs`（或内联足够）

**Interfaces:**
- 常量：`MM_TO_PX: f32 = 96.0 / 25.4`、`MIN_SIZE_MM: i32 = 10`、`SNAP_THRESHOLD_PX: f32 = 10.0`、`MARQUEE_THRESHOLD_PX: f32 = 3.0`、`ZOOM_MIN=0.2`、`ZOOM_MAX=5.0`、`ZOOM_STEP=1.1`。
- `pub fn mm_to_px(mm: f32, zoom: f32) -> f32` / `px_to_mm`；`pub fn visual_bounds(model: &PrintModel) -> (left, top, width, height)`（rotate 90/270 交换宽高，按枢轴/中心计算左上，对齐源 `DesignerCanvasPane` 的视觉盒定义）；`pub fn hit_test(models: &[PrintModel], x_mm: f32, y_mm: f32) -> Option<usize>`（z 顺序顶层优先；含旋转后视觉盒内判定；对齐源坐标变换）。
- `pub fn marquee_indices(models: &[PrintModel], rect: (f32,f32,f32,f32), bitmap_starts: (f32,f32), zoom: f32) -> Vec<usize>`（阈值 3px：源相交即选或包含按源实现核对；返回被选下标顺序）。
- `pub fn clamp_to_paper(model: &mut PrintModel, paper_w: f32, paper_h: f32)`（视觉盒钳制；组移动用组包围盒）；`pub fn move_models(models: &mut [PrintModel], indices: &[usize], dx: i32, dy: i32, paper_w: f32, paper_h: f32)`（按组包围盒整体钳制，对齐源拖拽/微移）。
- `pub fn resize_model(model: &mut PrintModel, handle: Handle, dx_mm: f32, dy_mm: f32, paper_w: f32, paper_h: f32)`（8 向缩放、min 10mm、旋转下按源轴映射；`Handle::{N,S,E,W,NE,NW,SE,SW}` 或源方向枚举）。
- `pub fn rotate_model(model: &mut PrintModel, new_rotate: i32, pivot: (f32,f32))`（旋转 0/90/180/270 时反解整数 left/top 保持枢轴视觉位置，对齐源 `ComponentNodeFactory`/canvas 旋转处理）。
- `snap.rs`：`pub struct SnapResult { pub dx: f32, pub dy: f32, pub guides: Vec<Guide> }`；`pub struct Guide { pub axis: Axis, pub position_mm: f32 }`；`pub fn compute_snap(moving: Bounds, targets: &[Bounds], paper: (f32,f32), zoom: f32, threshold_px: f32) -> SnapResult`：每轴候选组（移动盒左/中/右 vs 目标左/中/右 + 纸 0/中/边，按 10px 阈值取最近；源 `SnapGuide` 算法核对：4 组候选及优先级）；`pub fn snap_paper_resize(...)`（如源支持）。
- 网格/标尺：`pub fn grid_step_mm(grid_size: i32) -> i32`（0→5mm）；`pub fn ruler_tick_mm(...)` 1/5/10mm 级。
- 测试：移植 `SnapGuideTest`、`CanvasMarqueeRealPipelineTest`、`CanvasMultiSelectTest`、`CanvasRotatedPickRealPipelineTest`、`TplDesignerInteractionTest` 的核心断言；覆盖 rotate 90/270 视觉盒、边界钳制、8 向缩放 min 10mm、吸附四组候选/阈值边界/纸四边、框选 3px 阈值、坐标 mm↔px zoom 0.2/1.0/5.0。

- [ ] **Step 1: 写失败测试**（几何/命中/吸附 Golden）。
- [ ] **Step 2: 实现 geometry/snap**。
- [ ] **Step 3: 全量检查后提交**：`feat(designer): add designer geometry hit testing and snapping`。

**审查门：** 源算法逐项（视觉盒/枢轴/阈值/候选集/取整语义）；zoom 映射与 `MM_TO_PX`；组移动/缩放钳制；无浮点 NaN/除零；无 panic。

**风险：** Java `Math.round`/`int` 截断与 Rust float 取整差异（统一用 `javacompat::floatdec::java_round` 或源公式）；旋转组件 pick 的坐标反变换；吸附候选组数/优先级需对照 `SnapGuide.java` 实测。

---

### Task 3: 选择、命令、对齐、层级与撤销栈（`ol-app::designer::commands`/`history`）

**依赖：** Task 2。

**Files:**
- Create: `crates/ol-app/src/designer/commands.rs`、`history.rs`
- Test: 模块内联测试 + 集成（可选）

**Interfaces:**
- `Selection`：`Vec<usize>`（models 下标，保持选择顺序；末位选中为焦点；toggle/单选/全不选；纸张不入选）。
- `Clipboard`：深拷贝的 `Vec<PrintModel>`（不含 paper；复制 JSON 深拷贝；标题保持；粘贴 `+2mm` 钳制、组包围盒、选中新组件、`zIndex` 追加/对齐源）。
- 命令函数（均操作 `DesignerDoc` + `Selection`，返回是否变更/触雷）：`copy_selection`、`paste_clipboard`（传入剪贴板；不改剪贴板）、`duplicate_in_place`（原位复制；不改剪贴板）、`delete_selection`、`nudge_selection(dx,dy)`（1mm；Shift 5mm 由调用方换算）、`move_selection`（拖拽终值一步撤销）、`z_order(action)`（`Top/Up/Down/Bottom`；源对单选/多选顺序处理核对）、`align(action)`（`Left/HCenter/Right/Top/VMiddle/Bottom/EqualWidth/EqualHeight`，以末位选中为焦点，纸张不参与，`<2` 不操作；等宽/等高按源取基准与最小 10mm 约束）；`resize_selection`/`rotate_selection` 作为编辑命令。
- `UndoStack`：`pub struct UndoStack { undo: VecDeque<Snapshot>, redo: Vec<Snapshot>, bytes: usize }`；`Snapshot { panel_json: String, paper_json: String, selection: Vec<usize> }`（或等价完整 panel+paper 快照）；`push(before_snapshot)` 在 `run_edit` 前捕获，执行后清空 redo；`undo()/redo()` 返回恢复后的 `DesignerDoc`+selection；上限 `MAX_STEPS=50`、`MAX_BYTES=32*1024*1024`（超限淘汰最旧）；`run_edit(doc, selection, stack, f)`/`run_data_edit` 包装（失败不压栈）；可注入无操作/原型。
- `DesignerMode`/`DetailMode`?（状态机在 Task 9；此处仅编辑上下文。）
- 测试：移植 `AlignOpsTest`、`DesignerCommandsTest`（若有）、`DesignerShortcutsTest` 命令部分；覆盖复制/粘贴 +2mm 与钳制、组包围盒、Ctrl+D 不改剪贴板、层级 4 操作、对齐 8 操作焦点与 <2/纸张排除、撤销/重做/上限 50/字节上限/redo 清空、runEdit 失败不压栈。

- [ ] **Step 1: 写失败测试**。
- [ ] **Step 2: 实现 commands/history**。
- [ ] **Step 3: 全量检查后提交**：`feat(designer): add designer commands alignment and undo stack`。

**审查门：** 源命令/对齐细节（焦点、末位、等宽等高、层级顺序、粘贴偏移与夹取）；撤销快照完整性与上限；失败不污染栈；无 panic。

**风险：** 源 `DesignerCommands` 使用 JSON 深拷贝与 `DesignerContext` 回调；多选层级/对齐边界需逐行核对 Java；快照字节统计口径。

---

### Task 4: DesignerContext、画布交互状态机与快捷键（`ol-app::designer::context`/`canvas`/`shortcuts`）

**依赖：** Task 2/3。

**Files:**
- Create: `crates/ol-app/src/designer/context.rs`、`canvas.rs`、`shortcuts.rs`、`status.rs`
- Test: 模块内联测试；`crates/ol-app/tests/designer_interaction.rs`

**Interfaces:**
- `DesignerState`（单一事实源）：`doc: DesignerDoc`、`selection: Selection`、`clipboard: Option<Clipboard>`、`zoom: f32`、`history: UndoStack`、`mode: DesignerMode`（来自 Task 9）、`focused_property/…`、`dirty`/last saved；`DesignerContext` 包装操作方法与变更通知回调（供 UI 刷新：画布渲染、属性/图层/数据/状态栏），所有编辑走 `run_edit`。
- `canvas.rs`：`CanvasInteraction` 状态机：Idle / Dragging { start_mm, originals, snap_active } / Marquee { start_px, current_px } / Resizing { handle, start, original } / Rotating / PaperDragging { handle/edge }；输入事件（鼠标按下/移动/抬起、双击、Ctrl+滚轮缩放、右键）→ 返回 `CanvasEffect::{Redraw, Guides(Vec<Guide>), SelectionChanged, EditCommitted}`；鼠标像素→mm 使用当前 zoom 与画布偏移；坐标变换（mm→画布 px、zoom）；参考线 1s 自动清除（可注入时钟/`Instant`；UI 轮询或用时间戳判断）；拖动中的实时吸附/钳制；Esc 取消当前拖拽（恢复原点）；旋转手柄/查询（如源有）。
- `shortcuts.rs`：`pub enum ShortcutAction { Undo, Redo, Copy, Paste, Duplicate, Delete, Escape, Nudge(dx,dy), Align(..), ZOrder(..), ... }`；`pub fn map_shortcut(event: KeyEvent, focused_is_text_input: bool) -> Option<ShortcutAction>`（对齐源 `DesignerShortcuts`：Ctrl+Z/Y、Ctrl+C/V、Ctrl+D、Delete、Esc、方向键/Shift、快捷键仅在画布/非文本输入焦点生效；Ctrl+滚轮缩放由 canvas 处理）。键值用纯枚举，不依赖 Slint 类型。
- `status.rs`：状态栏文本（缩放百分比、光标坐标 mm、选中信息）纯函数；缩放控件按源范围/步进。
- 测试：移植 `TplDesignerInteractionTest`、`DesignerShortcutsTest`、`CanvasMarqueeRealPipelineTest`、`CanvasRotatedPickRealPipelineTest`、`TplDesignerPaneDataTest` 中交互/快捷键部分；状态机序列（拖拽吸附、参考线 1s、Esc 取消、marquee 阈值、resize/rotate、Ctrl+滚轮 zoom clamp、文本焦点让位、undo/redo 后选择恢复）。

- [ ] **Step 1: 写失败测试**（交互状态机/快捷键/状态栏）。
- [ ] **Step 2: 实现 context/canvas/shortcuts/status**。
- [ ] **Step 3: 全量检查后提交**：`feat(designer): add designer context canvas interaction and shortcuts`。

**审查门：** 单一事实源与变更通知；拖拽/吸附/取消/参考线生命周期；快捷键焦点让位与映射（含 Ctrl+Z/Y 平台语义）；坐标/缩放；无递归/死锁/panic。

**风险：** Slint 事件与纯状态机边界（保证可在无 UI 下单测）；参考线 1s 定时与 UI 刷新；源快捷键表细节（`DesignerShortcuts.java`）。

---

### Task 5: 属性模型、`PrintModelUtil` 与批量编辑（`ol-app::designer::property`）

**依赖：** Task 1/3。

**Files:**
- Create: `crates/ol-app/src/designer/property.rs`、`print_model_util.rs`
- Test: 模块内联测试；`crates/ol-app/tests/designer_property.rs`

**Interfaces:**
- `print_model_util.rs`（对齐源 `PrintModelUtil`）：`pub fn content(model: &PrintModel) -> String` 与 `pub fn style(model: &PrintModel) -> String`：
  - classify 映射（`text`/`varText`/`qrcode`/`barcode`/`image`/`box`/`line`/`arrow`/`breakeLine`/`circle`/`ellipse`/`circleRectangle`/`table` 等；`paper` 等无规则返回空串/按源）；
  - `content`：`key=value&&...`：`text`/`varText` 取 `codeText` 并附加 `&&rotate=`；`qrcode` 取 text/format/width/qrErrorLevel；`barcode` 取 text/format/width/height/textSize/qrCodeTextFont/rotate/barCodeFontPaddingType；`text` 的 `%`/`+` 修补（源 `URLEncoder`/`URLDecoder` 对应：+ → %2B / % → %25 顺序；Rust 用等价编码；写测试向量）；`image`/`dynImage` 等对应值；`box`/形状等对应规则。
  - `style`：CSS 内联字符串（z-index/width/height/top/left/color/font-weight/font-style/text-decoration/font-family/font-size/text-align/background/border；值的像素/引号/颜色格式逐字对齐源）。
- `PropertyCategory`（基础/外观/文本/条码/图片/线条/高级/面板/打印/批量）、`PropertyItem`/`ModelPropertyItem`（id/key、分类、显示名、值类型 Text/Number/Combo/Bool/Color/TextArea/Extension、选项列表、只读）；`pub fn items_for(doc: &DesignerDoc, selection: &Selection) -> Vec<PropertyGroup>`：
  - 纸张选中（paper）：面板类别属性（宽/高/背景色/网格显示/网格大小/字符集/纸张缩放）+ 打印（PrintAttribute 全部：份数/纸张宽高/四边距/列行数/列行间距/方向）；三态与多选批量规则（纸张 vs 单选 vs 多选批量：批量仅可打印/固定控件+对齐动作入口，其他按源只读/合并值）。
  - 各 classify：通用（控件名/可打印/X/Y/宽/高/旋转/固定）、形状类型、外观（背景色/边框/边框宽/边框色/实线）、文本（字体/字号/加粗/斜体/下划线/颜色/水平/垂直/字间距）、条码（内容/码制 27 项/码宽/码高/文字字号/文字字体/文字对齐）、二维码（内容/码制 4 项/容错 L/M/Q/H/宽高）、图片（内容/图片数据）、线条（方向/颜色/宽度/实线）、箭头（12 方向/颜色/宽度/实线）、表格（表头高度 preValue/表头重复 tableHeadFix/首页隐藏 firstPageTableHeadHidden/底部不打印 tableNotPrintHeight）、复选框（选中/对齐 9 宫格）、富文本（内容/标记类型 None/HTML）、报表扩展（extProps JSON）。
- `pub fn apply_property(doc: &mut DesignerDoc, selection: &Selection, key: &str, value: PropertyValue)`：单值/批量；打印属性写入 `panel.print_attribute`（归一化规则）；`preValue` 回写等；类型转换（int/float/bool/string/颜色）失败保持原值并返回错误（供 UI toast）。
- `pub fn available_barcode_formats() -> &'static [&'static str]`（27 种，按源 `BarcodeFormatMappingTest`）；`qr_formats`/`shape_types`/`arrow_directions`/align9 常量。
- `FxFieldInsert` helper：属性面板 fx 浮层的搜索/分组由 Task 8 的 `property`/`data` 逻辑提供：`pub fn fx_field_groups(doc: &DesignerDoc) -> Vec<FxGroup>`（分组字段/计算字段/自定义变量/系统变量）与插入文本 `$P{id}`（text/varText 按前缀封装）由 Task 5 或 Task 6 提供，保持单一实现。
- 测试：移植/对齐 `PrintModelUtilTest`（content/style 全 classify 向量）、`PrintModelUtilSysParamTest` 不相关、`PropertyItemsTest`（如存在）、`DesignerPropertyPane` 逻辑测试（若有）；自建每 classify 属性项/读写/批量测试；`content`/`style` 精确字符串向量（含 %/+ 与颜色/引号）；形状/条码/表格/扩展属性；错误值不破坏模型。

- [ ] **Step 1: 写失败测试**（PrintModelUtil 向量、属性列表/读写/批量）。
- [ ] **Step 2: 实现 print_model_util/property**。
- [ ] **Step 3: 全量检查后提交**：`feat(designer): add property model and print model serialization helpers`。

**审查门：** `content`/`style` 与源逐字；属性项全集/标签/选项/顺序；三态/批量规则；类型转换错误提示；打印属性写回与归一；无 panic。

**风险：** `PropertyItems.java` 1637 行细节多——按 classify 分测试覆盖，缺一不可；URLEncoder/Decoder 语义需用 Java 向量（`+`/`%`）；`PrintModelUtil` 中 `varText`/`staticBarcode` 等规则需核对源。

---

### Task 6: 数据面板、数据源模型、密码混淆、计算字段与取数（`ol-app::designer::data`/`datasource`）

**依赖：** Task 1；复用 `ol-core::print::model::{PanelDataSource,PanelDataset,PanelField,PanelQueryParam,ModelParameter}`。

**Files:**
- Create: `crates/ol-app/src/designer/data.rs`、`datasource.rs`、`password.rs`、`calc_field.rs`、`dataset_fetch.rs`
- Modify: `Cargo.toml`（workspace 增加 `sqlx`（`runtime-tokio`, `mysql`, `postgres`，`default-features=false`））、`crates/ol-app/Cargo.toml`（`calamine`、`reqwest`、`sqlx`）
- Test: 各模块内联测试；网络/数据库用例 gated 或本地 SQLite/本地 HTTP 假服务

**Interfaces:**
- `password.rs`：`pub fn obfuscate(plain: &str) -> String` / `pub fn deobfuscate(encoded: &str) -> Option<String>` 复刻源 `PasswordObfuscator`（固定 XOR 密钥 + Base64，逐字节；向量与源 `PasswordObfuscatorTest` 一致）。
- `calc_field.rs`：`pub fn evaluate_field(field: &PanelField, row: &serde_json::Map<String, Value>) -> String`：`formula` 为空→取行内同名字段值字符串；含变量/函数的 exp4j 纯算术（复用 `ol-print::expression` 或实现同运算符/函数子集；非纯算术→顶层 `+` 拼接（源 `CalcFieldEvaluator` 规则；数字格式按 Java）；错误/空按源返回空串/原值）。
- `data.rs`：五分组树纯模型（数据源/数据集/查询参数/自定义变量/系统变量）：`pub enum DataTreeItem`、`pub fn build_data_tree(doc, panel_parameters) -> Vec<DataNode>`；`CustomVariable` 增删/重命名/默认值（对应 `ModelParameter` 列表 `parentId`/`id` 规则，核对源）；查询参数增删/上下移（`PanelQueryParam`）；系统变量固定 7 项（`currentPage,totalPage,Page X of Y,Date,Time,Datetime,tableSort`）；`pub fn insert_field_reference(doc, selection, target_field_id) -> Result<(), AppError>`：仅焦点内容型组件（text/varText/barcode/qrcode/image；text 按前缀封装、条码/二维码/图片整树重建，源 `DesignerDataPane` 规则）；数据源/数据集/字段/计算字段 CRUD 逻辑与校验（id/name 必填、数据源类型 DATABASE/EXCEL/JSON_URL、连接测试调用、JSON_URL 仅 http/https 等，对齐 `DataSourceDialog`/`DatasetDialog`/`FieldEditDialog`/`VariableEditDialog`/`QueryParamDialog` 的校验文案）。
- `dataset_fetch.rs`：
  - `pub trait DatasetFetcher: Send + Sync { fn fetch(&self, source: &PanelDataSource, dataset: &PanelDataset, params: &HashMap<String,String>, fields: &[PanelField], calc_fields: &[PanelField]) -> Result<Vec<serde_json::Map<String,Value>>, String> }`
  - `pub fn resolve_jpath(value: &Value, jpath: &str) -> Option<Value>`（仅 `$`/`$.a.b`/`$.a.b[*]` 子集，对齐源 `DatasetFetchService`）；JSON_URL：reqwest blocking，仅 http/https，超时 10s，2xx/解析失败文案对齐源；EXCEL：calamine 读取缓存值，`query` 为 sheet 名（空→首个？按源），列类型/格式化（日期/数字/布尔）；SQL：SQLite（rusqlite 连接 `jdbcUrl` 映射；`:name` 绑定；仅单条 SELECT/WITH 校验；`MAX_ROWS=1000`；10s 超时通过中断句柄/progress handler 或 tokio timeout；错误文案），MySQL/PostgreSQL 经 `sqlx` 动态 SQL（runtime-tokio + 线程 runtime/blocking 桥接；若本机不可测，gated 跳过并记录，连接测试逻辑仍单测）；H2 JDBC URL 不支持（parity 既有，按源/规格）。
  - 合并计算字段：按行对 `calc_fields` 求值并写入字段 id。
- 测试：移植 `PasswordObfuscatorTest`、`CalcFieldEvaluatorTest`、`PanelDataSupportTest` 相关、`DatasetFetchServiceTest`（用本地 HTTP 假服务 + 临时 Excel 用 `rust_xlsxwriter` 生成 + 临时 SQLite 库，避免外网；MySQL/Postgres 用例 `#[ignore]`/gated 并记录）；`data.rs` 树/插入/CRUD 校验；`resolve_jpath` 全部子集；MAX_ROWS/超时/单语句校验；`sqlx` 编译验证。

- [ ] **Step 1: 写失败测试**（Password/Calc/jpath/Excel/SQLite/HTTP 假服务/树与插入）。
- [ ] **Step 2: 实现数据模型/密码/计算字段/取数与依赖**。
- [ ] **Step 3: 全量检查后提交**：`feat(designer): add designer data sources calc fields and fetchers`。

**审查门：** PasswordObfuscator 兼容向量；CalcField 规则；jpath 子集；SQL 注入/单语句/超时/行数上限/参数绑定；JSON_URL 协议限制与超时；EXCEL 缓存值；错误文案与校验；`sqlx` 仅 mysql/postgres；线程/阻塞边界；无 panic。

**风险：** `sqlx` 编译体量大/特性冲突（确认不启用 sqlite、不与 rusqlite 冲突；若编译受阻记录并评估）；reqwest 超时语义与源 `HttpClient`；Excel 日期整数/格式；`:name` 解析器与字符串字面量区分；10s 超时实现（SQLite `progress_handler`/中断）。

---

### Task 7: 设计器 Slint 布局、工具箱、画布渲染与叠层（`ol-app` + Slint）

**依赖：** Task 2/3/4；`ol-print::render_preview`（P3b）。

**Files:**
- Create: `crates/ol-app/src/pages/printer_designer.rs`（或 `designer/view.rs`）与 `ui/pages/printer_designer.slint`（五区+画布+叠层；可拆组件 `ui/widgets/designer_*.slint`）
- Modify: `crates/ol-app/ui/pages/printer_tpl.slint`、`ui/pages/shell.slint`、`app.rs`、`pages/printer_tpl.rs`（宿主详情占位替换接线，Task 9 完成状态机）、`theme.slint`（如需设计器专用令牌，只用 Theme）
- Test: Rust 视图模型映射/渲染尺寸/缩放/叠层几何纯函数单测；Slint 编译；短 GUI 冒烟（若环境可运行）

**Interfaces:**
- 五区布局（对齐源 `TplDesignerPane`）：顶部工具栏（Task 9 宿主工具栏，不在画布区）；左侧 TabPane「控件」/「图层」固定 218px；中央画布区（ScrollPane/可视区域）+ 底部状态栏；右侧 TabPane「属性」/「数据」固定 240px；默认 1100×640；默认纸 60×50。
- 工具箱 19 项（文本框/富文本/线条/波浪线/箭头/图形/复选框/条形码/二维码/图片/表格/矩表/列表/带状列表/容器/图表/数据条/迷你图/目录），点击/拖拽新增（按源行为：点击添加默认位置/拖拽落点？核对 `DesignerToolboxPane`）；图标可用内嵌 SVG。
- 画布渲染：Rust 用 `render_preview(&doc.panel, &[], &ctx, fonts, /*content_to_pdf*/ true, dpi = 96.0 * zoom)` 生成 RGBA 位图（页面 = 纸张 mm；注意 ctx=dpi 0? 核对 `render_preview` 的 ctx 使用），转 Slint `Image`；绘制区域按缩放显示，背景棋盘/白底；缩放/滚动同步。
- 叠层：选中框/8 手柄/旋转手柄（如源有）、多选框、marquee、网格（`gridShow`/`gridSize`）、标尺（1/5/10mm 刻度，随缩放滚动）、吸附参考线（1s 后清除由 UI 定时器/Task 4 时间戳判断）、光标十字/状态更新；Slint 只画几何，命中/变换在 Rust。
- 鼠标事件转发（按下/移动/抬起/双击/滚轮 Ctrl 缩放/右键菜单）：映射到 `StartupController`/页面控制器 → `DesignerContext`/`CanvasInteraction`；坐标换算（含滚动偏移）；文本输入框焦点时跳过快捷键。
- 状态栏：缩放百分比标签+缩放按钮（放大/缩小/重置/适应? 按源）、光标坐标、选中信息；更新不触发全量重绘。
- 主题/无障碍：Theme 令牌、控件焦点环/label；画布可聚焦 `accessible-role` 与说明。
- 测试：视图模型纯函数单测（缩放/滚动→画布像素；页面图像尺寸=round(mm×96×zoom/25.4)；叠层几何（选中框/手柄/参考线/网格/标尺刻度））；Toolbox 默认项与源一致；Slint 全量编译；GUI 冒烟可设计一次拖拽/缩放（若可用，短时无残留）。

- [ ] **Step 1: 写失败测试**（画布渲染尺寸/叠层几何/工具箱映射）。
- [ ] **Step 2: 实现 Slint 布局/画布叠层与事件桥**。
- [ ] **Step 3: 全量检查后提交**：`feat(designer): add designer slint canvas toolbox and overlays`。

**审查门：** 五区宽度/默认尺寸；19 控件齐全且新增默认正确；渲染与 mm↔px 缩放一致；叠层与画布对齐（滚动/缩放/旋转）；鼠标事件与快捷键边界；主题令牌/无障碍；UI 线程不做重渲染阻塞（图像在后台生成或缓存，按需刷新）；无残留进程。

**风险：** Slint 图像更新性能（每次编辑重新 `render_preview` 成本；可用缓存/脏标记/低分辨率预览与后台生成，设计需保证交互不卡顿）；大画布/高缩放位图尺寸；Slint 滚动/坐标偏移与 Rust 计算一致性；Slint 事件在嵌套 TouchArea/ScrollView 中的竞争。

---

### Task 8: 图层面板、属性面板、fx 浮层、数据面板与数据源对话框（Slint + 视图模型）

**依赖：** Task 5/6/7。

**Files:**
- Create: `crates/ol-app/src/designer/panes.rs`（视图模型：图层行/属性行/数据树/fx 浮层模型与事件映射）
- Create: `crates/ol-app/ui/widgets/designer_layer_pane.slint`、`designer_property_pane.slint`、`designer_data_pane.slint`、`designer_fx_popover.slint`、`ui/dialogs/designer_*_dialog.slint`（数据源/数据集/字段/查询参数/变量）
- Modify: `ui/pages/printer_designer.slint`
- Test: 视图模型纯逻辑测试；Slint 编译；GUI 冒烟（可选）

**Interfaces:**
- 图层（对齐 `DesignerLayerPane`）：头行纸张 + 组件倒序行（顶层在上）；行=[图标][标题(类型名)][眼睛切换 needPrint 空=Y][编辑重命名]；选择同步；拖拽重排（2px 插入线，倒序位次↔正序索引换算，一次撤销）；重命名提交/取消；眼睛切换走 runEdit；空列表。
- 属性面板（对齐 `DesignerPropertyPane`）：按 `items_for` 渲染分类折叠/分组、字段类型控件（文本/数字/组合/布尔/颜色/多行/扩展 JSON）；三态（纸张/单选/多选批量）切换与批量应用；颜色选择（输入/校验）；fx 按钮打开 FxFieldPopover（搜索 + 分组字段/计算字段/自定义变量/系统变量；点击插入 `$P{id}` 到焦点内容属性/模型；插入走 runEdit）；属性提交失败 toast/恢复；显示只读查看态（VIEW 模式整体禁用）。
- 数据面板（对齐 `DesignerDataPane`）：五分组树、展开/折叠、双击追加到焦点内容型组件（text/varText/barcode/qrcode/image）、右键菜单（新增/编辑/删除/上移/下移/设为默认? 按源）、数据源/数据集/字段/计算字段/查询参数/自定义变量对话框（校验、连接测试、保存/取消、编辑回显、默认值/时间格式）；对话框焦点陷阱/Esc/Enter 按 06 规格。
- 视图模型 `panes.rs`：把 `DataTreeItem`/`PropertyGroup`/图层行/对话框表单状态映射为 Slint 模型，接收动作回调调用对应纯逻辑并刷新；不把业务判定放 Slint。
- 测试：树/行/属性行构建与动作（双击插入/眼睛/重命名/拖拽重排/批量属性写回/对话框表单校验）；Slint 编译；短 GUI 冒烟（若环境可用）。

- [ ] **Step 1: 写失败测试**（panes 视图模型动作）。
- [ ] **Step 2: 实现 Slint 面板/浮层/对话框与桥接**。
- [ ] **Step 3: 全量检查后提交**：`feat(designer): add layer property data panes and data source dialogs`。

**审查门：** 行为/文案逐字对齐源；图层顺序与拖拽重排换算；属性三态/批量/fx 插入；数据面板插入规则与对话框校验/连接测试；无障碍/焦点/Esc/Enter；主题令牌；UI 线程不阻塞 I/O（连接测试/取数后台）。

**风险：** 面板交互复杂、Slint 列表拖拽实现；`DesignerDataPane` 1183 行/`DesignerPropertyPane` 1407 行细节多——逐对话框与动作核对测试；数据源对话框连接测试异步与取消。

---

### Task 9: `PrinterTplDetailView` 状态机、工具栏与列表页接线（`ol-app`）

**依赖：** Task 1/3/4/5/7/8、P3c Task 10 列表页。

**Files:**
- Modify/Create: `crates/ol-app/src/pages/printer_tpl.rs`（列表+详情容器，替换 OPTI_LABEL 占位）、`ui/pages/printer_tpl.slint`（详情工具栏/只读提示/滚动容器）、`ui/pages/printer_designer.slint`、`pages/mod.rs`/`factory.rs` 如需
- Test: `crates/ol-app/src/pages/printer_tpl.rs` 单测 + 集成（状态机/序列化/保存回读）

**Interfaces:**
- `PrinterTplView` 容器（对齐源）：`StackPane` 列表+详情切换；导航高亮不变；列表/详情实例不销毁，切换后列表分页/排序/选中保留；`showList`/`showDetail(mode, src)`；页面可缓存（已存在）。
- `DetailMode { View, Add, Copy, Edit }`：
  - VIEW：设计器只读禁用，显示只读提示条 `只读模式：点击工具栏「编辑」后可修改模板`；工具栏 新增/复制/编辑/删除/返回 可用（有持久化 id/包装后规则：无 id 禁用复制/编辑/删除），保存/放弃禁用；
  - ADD：以新建弹窗预填（名称/引擎/纸张/备注）进入，空白/预填；保存/放弃/返回可用；返回确认 `操作确认`/`确认放弃当前内容并返回列表?`（源 `confirmBeforeLeaveOrSwitch("返回列表")`；非 VIEW 才确认）；
  - COPY：名称 `（副本）`、id 清空；EDIT：源实体；
  - 切换类操作（新增/复制/返回/放弃）在非 VIEW 弹 `操作确认`/`确认放弃当前内容并X?`/按钮 `继续`/横幅 `当前未保存的内容将丢失`；放弃确认 `放弃确认`/`确认放弃当前所有改动?`/`放弃`/`放弃后未保存的改动将丢失`；放弃按模式回退（ADD→列表，COPY/EDIT→VIEW 源实体）；删除确认 `删除确认`/`确认删除打印模板「名称」?`/`删除`/`此操作不可恢复`，成功后 toast `已删除打印模板` 返回列表。
- 工具栏顺序 [新增][复制][编辑][保存][放弃][删除] Spacer [打印] | [返回]；保存：`name` 空 toast `模板名称不能为空`、`engine_type` 空 `请选择引擎类型`、内容空 `模板内容不能为空`、`validate_save` 失败弹「模板校验失败」/`模板结构校验未通过：\n{detail}`（定位首个出错组件选中）；成功 toast `模板保存成功，可继续编辑`，以保存实体重进 EDIT（id 与审计列保留，后续走更新）。
- 序列化 `get_printer_tpl()`：调用 Task 1 `save_template`；失败 toast `模板序列化失败：...`；`PrinterTplService::save`（审计人当前用户，Task 1）。
- 列表 OPTI_LABEL 行（新增/查看/编辑/复制）切换详情页（替换 P-157 占位；关闭 P-157 parity）；列表→详情隐藏列表/显示详情；详情返回/删除→showList 刷新（P3c Task 10 页面 `loaded` 守卫与源刷新语义在切换详情返回时显式 refresh）。
- 测试：移植 `PrinterTplDetailViewToolbarTest`、`PrinterTplDetailViewMetaPrefillTest`、`PrinterTplDetailViewSaveStateTest`、`TplDesignerPaneValidateTest` 的核心状态转换；保存/回读一致（save→load→字段相等）；各确认/放弃/删除路径；工具栏禁用矩阵；从列表进入/返回；toast 文案。

- [ ] **Step 1: 写失败测试**（状态机/工具栏/保存回读）。
- [ ] **Step 2: 实现详情容器/状态机/接线**。
- [ ] **Step 3: 全量检查后提交**：`feat(app): add printer template detail view and designer state machine`。

**审查门：** 状态机/按钮禁用/确认文案逐字；保存校验与选中出错组件；保存后保持 EDIT；列表↔详情缓存与刷新；VIEW 只读/打印不落模板；关闭 P-157；无 UI 阻塞（保存/删除后台）。

**风险：** P3c 列表页结构需重构为列表+详情容器（保持列表测试与 `loaded` 语义）；`validate_save` 错误目标 `Model(usize)` 与全量 models 下标映射（排除 paper 后的下标需转换，与源一致）。

---

### Task 10: 打印弹窗（预览、取数合并与直调 OPTI_LABEL 队列）（`ol-app`）

**依赖：** Task 1/6/7/9、P3b `render_preview`、P3c 队列/任务、`ol-app::print_services`。

**Files:**
- Create: `crates/ol-app/src/designer/print_dialog.rs`（纯逻辑：`build_datas`、请求构造、预览调度状态）
- Create: `crates/ol-app/ui/dialogs/printer_print_dialog.slint`（或 `ui/pages/printer_print_dialog.slint`）
- Modify: `crates/ol-app/src/designer/mod.rs`、`pages/printer_tpl.rs`（详情「打印」按钮）、`ui/pages/printer_designer.slint`/`printer_tpl.slint`
- Test: `print_dialog.rs` 内联测试；预览尺寸/防抖/取数合并/请求构造测试；GUI 冒烟（可选）

**Interfaces:**
- Chrome 式弹窗（对齐源 `PrintDialog`）：左参数区 300px：打印机下拉（排序规则同源/见 P-162 扩展）、打印设置（份数/方向/纸张/行列/边距或按源控件集）、取值/数据区；右预览 544×420，DPI 96，防抖 300ms；数据变化后重建预览（`ol_print::render_preview(&panel, &preview_datas, &ctx, fonts, true, 96.0)`，contentToPdf=true；P-121 `totalPage` 预览差异沿用既有 parity，在设计器预览是否设置 sysParams 按源 `PrintDialog.buildSysParams`：固定 `currentPage=1,totalPage=1,Date,Time,Datetime`——Rust `render_preview` 无 sysParams 入口，若实现固定系统参数需在 ol-print 增补接口或登记 parity；实现前核对源并选择，优先补齐 `InstructionEnv`/sysParams 能力以保持所见即所得）。
- `pub fn build_datas(dataset_rows: &[PrintData], manual_row: &PrintData) -> Vec<PrintData>`：按源 `PrintDialog.buildDatas`——首行 merge 入手动行、数据集行合入 `printTableDatas`（字段映射/命名规则逐行核对源；返回渲染用行列表）。
- 打印：校验/取数（数据源 fetch 在后台）→ 回调写回 `PrintAttribute`（仅 EDIT/非 VIEW；VIEW 只读不写回）→ 构造 `PrintRequest { print_service_name: Some(printer), print_datas: Some(datas), temp_data_byte: Some(template JSON UTF-8), ... }`（不设 `prt_tool_type`）→ 直调队列：`tasks.submit()` 得 taskId → `enqueue_optilabel(queue, &request, ContentSource::Template, RenderMode::Vector, true, Some("json"), PdfPrintContext::create_default(), &task_id, None)`（不经 `PrintDispatcher`）；等待/结果 toast 按源文案；失败错误映射；按钮防重复；预览/打印期间 UI 不阻塞；调用队列需要的 `PrintQueueService`/`PrintSettings` 从 `PrintServices`/`AppContext` 获取（`PrintServices` 的 queue 字段可能需公开；若 Task 9 的 dead_code 豁免中的字段本任务读取后清理）。
- VIEW 只读会话打印：不改模板/不落库；关闭弹窗恢复。
- 测试：`build_datas` 合并向量（手动/数据集/冲突覆盖）；请求构造字段（tempDataByte、无 prtToolType、printDatas）；预览渲染尺寸（60×50mm@96dpi 与 `render_preview` 一致）与防抖调度（假时钟/定时器状态）；队列直调（假队列/假后端捕获 job：source=TEMPLATE、mode=VECTOR、contentToPdf=true、format=json、callback None、taskId 已提交；不经过 dispatcher）；VIEW/EDIT PrintAttribute 写回差异；失败文案；`enqueue_optilabel` 打印机不存在错误。

- [ ] **Step 1: 写失败测试**。
- [ ] **Step 2: 实现打印弹窗逻辑/Slint 与接线**。
- [ ] **Step 3: 全量检查后提交**：`feat(designer): add print dialog preview and direct optilabel queue`。

**审查门：** `buildDatas` 合并逐行；预览 DPI/防抖/尺寸/参数；请求构造不设 `prt_tool_type`、写 `tempDataByte`（不是 `jsonData`）；直调队列参数（TEMPLATE/VECTOR/true/"json"/createDefault/taskId/null）；VIEW 不写回；错误/进度/去重；系统参数（`currentPage/totalPage/Date/Time/Datetime`）处理与 parity；无 UI 阻塞。

**风险：** 源 `PrintDialog` 1313 行（参数控件/取数逻辑/预览系统参数/回调写回）细节多；`render_preview` 无 sysParams 入参——可能需扩展 `ol-print` 或按源固定值调整；跨 crate 访问队列（`PrintServices.queue` 可见性与 `enqueue_optilabel` 签名）；打印后任务追踪/关闭行为。

---

### Task 11: P4 验收、设计器测试移植、GUI 冒烟与 parity/docs 收尾

**依赖：** Task 1–10。

**Files:**
- Create: `crates/ol-app/tests/designer_acceptance.rs`（纯逻辑端到端：新建模板→添加多组件→拖拽/吸附/对齐/层级→改属性→保存→重新加载回读一致→预览位图尺寸/像素→打印弹窗取数/请求/队列假后端捕获）
- Modify: `docs/parity/README.md`（P-157 关闭；新增 P-171 起设计器差异；编号连续/头部范围）
- Modify: `docs/specs/03-print-domain.md` §11、`docs/specs/02-ui-data-contracts.md` §B（实测订正）、`docs/build-notes.md`（P4 验证/命令/计数/跳过）、本计划勾选与状态
- Test: `cargo test --workspace`、`cargo build --workspace`、短 GUI 冒烟（若可运行：设计器打开→控件拖入→拖拽吸附→撤销→保存→重开一致→预览打印弹窗；记录结果与残留检查）

**Interfaces:**
- 验收：round-trip 保存/回读一致（含旧词迁移/纸张/zIndex）；几何/吸附/命令栈/快捷键/属性/数据源（Excel/SQLite/HTTP 假服务）测试；打印弹窗预览/队列捕获；GUI 短冒烟或明确说明环境限制。
- 文档：P4 新增/已关闭 parity（如 Slint 画布与 JavaFX 渲染/事件差异、HTML/字体、sqlx 与 JDBC、H2 不支持、DB 驱动 gated、Canvas 渲染方式、源 PrintDialog sysParams 等）；规格 03 §11/02 §B 实测修订；build-notes 追加 P4 节。
- 命令：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`、`cargo build --workspace`；源项目 `git status --porcelain` 前后一致；`%TEMP%` 清理。

- [ ] **Step 1: 编写验收测试并跑通**。
- [ ] **Step 2: 全量验证并记录输出/耗时/跳过原因**。
- [ ] **Step 3: 更新 parity/build-notes/规格并提交**：`test(designer): add p4 acceptance coverage` / `docs(designer): record p4 parity and verification`。

**审查门：** 全阶段终审；无 Must-Fix；验收证据真实；parity 无漏记且编号连续；规格/文档与实现一致；源只读；无 `unwrap/expect/panic`；无 `Co-Authored-By`。

**风险：** 长时间 GUI 冒烟需控制秒级退出无残留；`sqlx` 构建时间/网络；Excel/SQL 测试隔离；设计器 UI 组件多、Slint 编译/运行性能。

---

## 任务依赖与执行顺序

```
Task 1 (model/toolbox)
  ├─ Task 2 (geometry/snap) → Task 3 (commands/history) → Task 4 (context/canvas/shortcuts)
  ├─ Task 5 (property/PrintModelUtil) ────────────────┐
  └─ Task 6 (data/datasource/password/calc/fetch) ────┤
Task 7 (Slint layout/canvas/overlays) ← Task 2/3/4    │
Task 8 (panes/dialogs) ← Task 5/6/7 ─────────────────┤
Task 9 (detail view state machine + list wiring) ← 1/3/4/5/7/8
Task 10 (print dialog) ← 1/6/7/9 + P3b/P3c
Task 11 (acceptance/parity/docs) ← 1–10
```

- 串行关键路径：1 → 2 → 3 → 4 → 7 → 8 → 9 → 10 → 11；5/6 可与 2–4 并行但按 SDD 顺序分派（不并行实现者）。
- 每任务结束跑全量 `fmt/clippy/test workspace`；任务内先跑目标测试快速迭代。遇到阻塞立即停止后续并修复/上报。

## SDD 工作区约定（`.superpowers/sdd/`）

- 本次计划工作区：`.superpowers/sdd/2026-12-27-p4-designer-plan/`（`.superpowers/sdd/.gitignore` 为 `*`，不入库）。
- 文件：`progress.md`（任务/实现者/状态/提交号/测试摘要/审查结论/阻塞/裁决）、`task-XX-brief.md`、`task-XX-report.md`、`review-*.diff`。
- 流程：实现者完成任务 → 写报告 → 控制者生成审查包并分派独立审查者 → 必修项修复并回归 → 复审通过后回写 `progress.md` 并继续（提交只含仓库代码/文档，不含 `.superpowers/sdd`）。

## 预检裁决（控制者）

1. **设计器逻辑归属**：纯逻辑模块放 `ol-app::designer`（不新建 crate，保持 roadmap/设计 crate 集），不依赖 Slint；`ol-core::print` 模型/校验沿用，仅在必要处加公共 helper。
2. **画布渲染方式**：用 `ol_print::render_preview`（LegacyPdf 页面、dpi=96×zoom）生成画布位图 + Slint 叠层；与源 JavaFX 节点式画布不同（源用 JavaFX 控件节点）——逐像素视觉差异登记 parity，几何/交互对齐以纯逻辑 Golden 固化。
3. **数据源驱动**：新增 `sqlx` 仅 MySQL/PostgreSQL（关闭 sqlite），SQLite 用既有 `rusqlite`；H2 JDBC 不支持（沿既有 parity）；无真实 MySQL/Postgres 服务的用例 gated 跳过并记录。
4. **打印弹窗预览**：优先保持与源 `PrintDialog` 相同参数/防抖/取数/直调队列；`render_preview` 若无法注入源固定系统参数（`currentPage/totalPage/Date/Time/Datetime`），在 `ol-print` 增补最小 sysParams 入口或在 parity 登记差异（实现前核对源 `PrintDialog.buildSysParams` 与 P-121）。
5. **OPTI_LABEL 设计器占位关闭**：Task 9 完成列表详情接线并更新 P-157 为已关闭；P3c 的列表页保留/重构行为以其测试为准。
6. **P4 parity 从 P-171 起续写**；每任务可即时登记，Task 11 统一核对连续性与状态。

## Self-Review（计划自查）

- **规格覆盖**：03 §11 设计器（五区/19 控件/画布交互/属性/数据/图层/工具栏/快捷键/保存校验/序列化/打印弹窗）→ Task 1–10；02 §B 打印模板列表/详情/弹窗/打印流程 → Task 9/10；设计 §6.5 → Task 2–10；P-157 关闭 → Task 9/11。
- **类型一致性**：`DesignerDoc`/`DesignerState`/`DesignerContext`（T1/T4）→ T2–T10；`PropertyGroup`/`PropertyItem`/`PrintModelUtil`（T5）→ T8；`PanelDataSource`/`DatasetFetcher`（T6）→ T8/T10；`DesignerState` 画布视图模型（T4/T7）→ T8/T9；`build_datas`/`PrintRequest` 队列调用（T10）→ T11。
- **命令可执行性**：全部单测可离线（网络/DB gated + 本地 SQLite/假 HTTP/临时 Excel）；GUI 冒烟可选短时；`sqlx` 首建验证。
- **关键事实已核实**：`ol-core::print::model` 已含 `PanelDataSource/PanelDataset/PanelField/PanelQueryParam`、`ModelParameter`、`PrintModel.ext_props`；`validate_save` 已存在；`render_preview` 支持 LegacyPdf/Graphics 与 dpi；`enqueue_optilabel`/`PrintTaskManager`/`PrintQueueService` P3c 可用；`rfd`/`calamine`/`reqwest` workspace 已有。设计器 Java 源文件清单与行数已核对（`TplDesignerPane`/`designer/*`/dialog 共约 1.7 万行）。
- **风险/待确认**：`sqlx` 编译可行性（Task 6 首建验证；如失败记录并评估）；`PrintDialog` sysParams 与 `render_preview` 接口缺口（Task 10 核对后处理/登记）；Slint 画布性能（Task 7 设计缓存/异步渲染）；PropertyItems/DataPane 细节大——按 Task 5/6/8 报告与 parity 核对。
