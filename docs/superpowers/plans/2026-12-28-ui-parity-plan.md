# UI/UX 对齐重构实施计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 把 Rust + Slint 重构版的主界面、11 个业务页、5 个启动页与主要弹窗恢复到与 JavaFX 源项目视觉/交互等价，并关闭审计确认的 P1 功能与可访问性缺陷。

**Architecture:** 先建立设计令牌、图标资产、通用控件与表格基线（WP0），再按“外壳 → 启动流 → OCR/打印/系统页面组”分批替换页面。共享组件在 WP0 冻结，页面批次只改自己页面的 `.slint`/`.rs` 与专属弹窗；每批用源项目实机截图并排验收。

**Tech Stack:** Rust 2024、Slint 1.19.1、SQLCipher/SQLite、Ikonli Feather/Material 字体、Windows DWM/Winspool FFI（仅既有模块）。

**Spec:** `docs/superpowers/specs/2026-12-28-ui-parity-design.md`

> **收口状态（2026-12-31，Task 15）：** Tasks 1–14 完成；Task 0 除 Step 4（基线采图缺口，见 P-310）外完成；Task 15 除 Step 2（全量新截图/50%/150% 未执行，保持未勾选）外完成。质量门全绿：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`（2225 passed / 0 failed / 11 ignored）。截图证据、代表性并排核对、键盘/暗色/缩放走查与已知限制见 `docs/build-notes.md` §6；有意/未解差异登记 `docs/parity/README.md` P-296～P-320（含订正：源与 Rust 表格排序同为服务端）。

**参考审计（本会话可用）：** `%TEMP%/optilabel-ui-audit/{designer,pm,experience,ux,architect}.md`。页面任务先读对应页面的审计条目，再读源页面与 Rust 页面；审计与源码冲突时以源项目实测为准。

## Global Constraints

- 源项目 `E:\projects\opti-label` 只读；所有构建、截图、临时数据写入 `%TEMP%`。
- 工作区 `edition = "2024"`；UI 使用 Slint `1.19.1`；不新增 UI 框架或第二套主题系统。
- `unsafe` 仅允许出现在 `crates/ol-app/src/{native_window,winspool,com,webview2}.rs`，每个块必须有 `// SAFETY:` 依据。
- 所有颜色/字号/间距/圆角/阴影/控件高度必须走 `Theme` 令牌；不得新增字面量（设计器内部字符网格除外）。
- 每批必须通过：
  `PATH="$TEMP/optilabel-tools/cmake/bin:$TEMP/optilabel-tools/nasm:$PATH" PERL="$TEMP/optilabel-tools/strawberry/perl/bin/perl.exe" cargo fmt --all`
  然后 `... cargo clippy --workspace --all-targets -- -D warnings`
  然后 `... cargo test --workspace`。
- 纯逻辑修复先写失败测试；视觉批次必须提供受影响页面的 Rust 前后截图，并与 `%TEMP%/optilabel-ui-baseline/` 的源项目截图并排核对。
- 中文注释；文件头描述核心逻辑，方法注释解释每个形参；注释不引用外部文档章节号。
- 提交遵循 Conventional Commits；**禁止** `Co-Authored-By`。
- 不实现设计文档 §3 的排除项；新增保留差异登记 `docs/parity/README.md`（P-296 起）。

## Review Focus

- **图标字体**：Feather/Material 字族名、码点、基线在 14/16/24px 与 50–200% 缩放下是否对齐；任一图标显示方框/错字即整批退回。
- **表格窄窗**：1024×680、7 列以上、长文本列时，表头固定、列最小宽、横向滚动与分页是否仍可用。
- **键盘焦点**：Tab 不得停在 0×0/不可见控件；弹窗/用户弹层关闭后焦点必须归还；侧栏入口必须可达。
- **授权边界**：试用/授权到期发生在启动页、登录页、主界面三个位置时都必须锁定并回许可证页，不得只在主界面生效。
- **视觉证据**：每页必须与源项目截图并排核对；未提供截图的“已对齐”不成立。

## 页面视觉对照清单（Tasks 9–14 共用）

每个页面任务逐项执行，完成后在提交说明中记录“已对照/差异登记”：

- 容器：`PageContainer` 全尺寸 5px；系统配置 `full-size=false`（50px + 800px 居中）。
- 工具栏：40px 高、底部 8px、间距 8px、控件 26px、图标 14px、小字号 11.2px；按钮图标+文字或 icon-only 带 `accessible-label`。
- 卡片/面板：`bg-subtle`、6px 圆角、阴影、标题 17.5px normal；可折叠处保留展开状态。
- 表格：表头 40px 加粗、行高 42（识别日志 32）、像素最小宽 + 伸展权重、斑马纹、行 hover/选中、可见滚动条、排序指示。
- Tab：下划线样式（2px accent + `bg-subtle` 选中底），不做胶囊。
- 表单：130px 左标签、11.2px muted、输入 33px、错误红框（`danger` 边框）+ 就地错误文字（`danger-fg`）、密码眼睛图标。
- 弹窗：6px 圆角 + 阴影、标题 17.5px、右上 X、footer 26px 按钮、Tab 圈闭、Esc/Enter 语义。
- 文案：与规格/源逐字一致，中文全角标点。
- 图标：按设计 §5.2 映射替换，无 Unicode 符号/文字占位。
- 状态：hover/pressed/disabled/focus、空态、加载态、深色主题、50/200% 缩放不裁切。

---

## Task 0: 源项目截图基线（WP-SC）

**Files:**
- 仅 `%TEMP%/optilabel-source-capture/` 与 `%TEMP%/optilabel-ui-baseline/`；不修改源仓库与产品仓库。

**Interfaces:**
- Produces：`%TEMP%/optilabel-ui-baseline/<page>.png`，命名：`loading`、`license`、`db_setup`、`login`、`developer`、`ocr_match`、`label_tpl`、`sup`、`sup_mtrl`、`field`、`ocr_log`、`printer_tpl`、`printer_query`、`user`、`database_query`、`system_config`，以及 `theme_light`、`theme_dark`、`scale_150`。

- [x] **Step 1: 准备临时工作区**

```bash
WORK="$TEMP/optilabel-source-capture"
rm -rf "$WORK"; mkdir -p "$WORK/data"
cp E:/projects/opti-label/target/opti-label-1.0.0.jar "$WORK/"
cp E:/projects/opti-label/data/license.lic "$WORK/data/"
cp E:/projects/opti-label/data/optilabel.yml "$WORK/data/"
```

- [x] **Step 2: 初始化已知管理员数据库**

在 `$WORK` 启动一次源应用让 H2 建库；停止后连接 `data/optilabel.mv.db`（URL `jdbc:h2:file:<work>/data/optilabel;CIPHER=AES`，用户 `sa`，密码 `optilabel `），执行：

```sql
MERGE INTO USERS (ID, USERNAME, PASSWORD_HASH, ROLE, ENABLED, CREATED_AT, UPDATED_AT, CREATED_BY, UPDATED_BY)
KEY(ID) VALUES (1, 'admin', '$2a$10$2kHvNqxF1aGf5adVCBroEuc2XP1C8VOwraMgzsn0Wd8d7DvhkD36C', 'ADMIN', TRUE, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP, 'system', 'system');
```

用同目录 `v2:` 格式 `.dbpass` 写入 `{"dbName":"optilabel","dbUser":"sa","dbPassword":"","filePassword":"optilabel","firstInstallDate":"...","lastBootTime":"..."}`（AES-256-GCM，密钥派生与源 `SecurityKey` 一致）。

- [x] **Step 3: 启动并登录**

`cd "$WORK" && java -jar opti-label-1.0.0.jar`，DPI-aware `PrintWindow` 捕获；用户名 `admin`、密码 `Admin123!` 登录。

- [ ] **Step 4: 采集页面截图**

按侧栏坐标/键盘依次进入 16 个页面，每个页面用 DPI-aware `PrintWindow` 保存到 `%TEMP%/optilabel-ui-baseline/<name>.png`（窗口 2400×1600）。另采集主题弹窗、搜索弹窗、关闭行为弹窗、用户弹层，以及 150% 缩放一张代表页。

> 部分完成：搜索弹窗/用户弹层未捕获、无 developer 页与 150% 缩放，且 `ocr_log.png`/`field.png`/`login_check.png` 存在错标或重复（见 parity P-310 与基线 INDEX.md）。

- [x] **Step 5: 停止源应用并记录索引**

停止所有命令行含 `opti-label-1.0.0.jar` 的 Java 进程；写 `%TEMP%/optilabel-ui-baseline/INDEX.md`，列出页面、截图路径、分辨率、主题/缩放。

- [x] **Step 6: 提交**

无仓库文件变更，不提交。

---

## Task 1: 图标字体、品牌资产与 Icon 控件（WP0）

**Files:**
- Create: `crates/ol-app/ui/fonts/icons/feather.ttf`
- Create: `crates/ol-app/ui/fonts/icons/MaterialIcons-Outlined.ttf`
- Create: `crates/ol-app/ui/fonts/icons/LICENSE-Feather.txt`
- Create: `crates/ol-app/ui/fonts/icons/LICENSE-MaterialIcons.txt`
- Create: `crates/ol-app/ui/icons/feather.slint`
- Create: `crates/ol-app/ui/icons/material.slint`
- Create: `crates/ol-app/ui/widgets/icon.slint`
- Create: `crates/ol-app/ui/assets/logo/app-icon.png`
- Create: `crates/ol-app/ui/assets/logo/app-icon.ico`
- Create: `crates/ol-app/ui/assets/logo/icon-rounded-16.png`
- Create: `crates/ol-app/ui/assets/logo/icon-rounded-32.png`
- Create: `crates/ol-app/ui/assets/logo/icon-rounded-64.png`
- Create: `crates/ol-app/ui/assets/logo/icon-rounded-256.png`
- Create: `crates/ol-app/ui/assets/icons/window-minimize.svg`
- Create: `crates/ol-app/ui/assets/icons/window-maximize.svg`
- Create: `crates/ol-app/ui/assets/icons/window-restore.svg`
- Create: `crates/ol-app/ui/assets/icons/window-close.svg`
- Create: `crates/ol-app/ui/assets/icons/window-pin.svg`
- Create: `scripts/extract-ikonli-icons.py`
- Modify: `crates/ol-app/ui/app.slint`（导入两套字体、`Window.icon`）
- Modify: `crates/ol-app/src/tray.rs`（使用 64px PNG 托盘图标）

**Interfaces:**
- Produces Slint 全局：
  - `FeatherIcons` / `MaterialIcons`：`out property <string> <name>`，值为 `"\u{XXXX}"`。
  - `FeatherIcon` / `MaterialIcon`：`in property <string> glyph; in property <length> icon-size: 16px; in property <color> icon-color: Theme.text;`
  - `IconButton`：`in property <string> glyph; in property <int> family: 0; in property <string> label; in property <int> size: 0; in property <bool> enabled: true; callback clicked();`
- Produces Rust：`crate::icons` 无；图标码点只在 `ui/icons/*.slint`。

- [x] **Step 1: 写失败测试（映射完整性）**

在 `crates/ol-app/src/theme.rs` 测试模块增加：

```rust
#[test]
fn should_embed_all_source_icons() {
    let feather = include_str!("../ui/icons/feather.slint");
    let material = include_str!("../ui/icons/material.slint");
    assert_eq!(feather.matches("out property <string>").count(), 56);
    assert_eq!(material.matches("out property <string>").count(), 16);
    assert!(feather.contains(r#"trash: "\u{e0f5}""#));
    assert!(material.contains(r#"account_circle: "\u{e015}""#));
}
```

- [x] **Step 2: 运行测试确认失败**

Run: `... cargo test -p ol-app should_embed_all_source_icons`
Expected: FAIL（文件不存在）。

- [x] **Step 3: 生成字体与映射**

用 `scripts/extract-ikonli-icons.py` 读取 `~/.m2/repository/org/kordamp/ikonli/ikonli-{feather,material2}-pack/12.4.0/*.jar` 与对应 sources jar，输出两套字体、许可证和 `ui/icons/*.slint`（56/16 个源图标；名称用 snake_case）。

- [x] **Step 4: 复制品牌资产并建 Icon 控件**

从源 `src/main/resources/assets/images/logo/` 复制 PNG/ICO；窗口控制 SVG 用源 `HeaderBarConfigurator` 的 `MINIMIZE_PATH`/`MAXIMIZE_PATH`/`RESTORE_PATH`/`CLOSE_PATH`/`PIN_PATH` 生成 10×10（图钉 18×18）viewBox 文件。实现 `FeatherIcon`/`MaterialIcon`/`IconButton`，`Text` 设 `font-family`、`font-size`、`vertical-alignment: center`、`accessible-role: none`；`IconButton` 提供 `accessible-role: button`、`accessible-label`、`Enter/Space`。

- [x] **Step 5: 接入字体与窗口图标**

`app.slint` 顶部 `import "fonts/icons/feather.ttf";` 与 Material；`AppWindow` 增加 `icon: @image-url("assets/logo/icon-rounded-256.png");`。`tray.rs` 用 `image::load_from_memory(include_bytes!(...))` 转 RGBA 调 `tray_icon::Icon::from_rgba`，tooltip 用 `config.app.name`。

- [x] **Step 6: 运行测试与构建**

Run: `... cargo test -p ol-app should_embed_all_source_icons` → PASS；`... cargo build -p ol-app` → 成功。启动应用确认任务栏/托盘图标不再是蓝点（可用 `cargo run -p ol-app` 与截图）。

- [x] **Step 7: 提交**

```bash
git add crates/ol-app/ui/fonts/icons crates/ol-app/ui/icons crates/ol-app/ui/assets crates/ol-app/ui/widgets/icon.slint crates/ol-app/ui/app.slint crates/ol-app/src/tray.rs crates/ol-app/src/theme.rs scripts/extract-ikonli-icons.py
git commit -m "feat(ui): add ikonli icon fonts and brand assets"
```

---

## Task 2: Primer 主题令牌与缩放（WP0）

**Files:**
- Modify: `crates/ol-app/ui/theme.slint`
- Modify: `crates/ol-app/src/theme.rs`
- Modify: `crates/ol-app/ui/widgets/icon.slint`（尺寸/圆角/字面量迁移到令牌）
- Test: `crates/ol-app/src/theme.rs`（内联测试）

**Interfaces:**
- Produces `ThemeTokens` 新字段：`bg_subtle`、`bg_inset`、`fg`、`fg_muted`、`fg_subtle`、`border_muted`、`accent_fg`、`accent_emphasis`、`accent_subtle`、`neutral_muted`、`danger_emphasis`、`success_fg`、`success_emphasis`、`warning_fg`、`warning_emphasis`、`shadow`、`table_row_selected`、`radius_control`、`radius_card`、`radius_login`、`font_title_1`、`font_title_2`、`font_title_3`、`font_title_4`、`font_small`、`control_height`、`control_height_sm`、`toolbar_height`、`table_header_height`、`table_row_height`、`table_row_height_compact`、`shadow_blur_1`、`shadow_blur_2`、`shadow_blur_3`、`shadow_offset_y`。
- 保留现有字段名；`primary = accent_emphasis`、`surface = bg_subtle`、`text = fg`、`muted = fg_muted`。
- `apply_preferences` 设置全部新令牌。

- [x] **Step 1: 写失败测试（精确色值与缩放）**

在 `theme.rs` 增加：

```rust
#[test]
fn should_use_primer_light_and_dark_tokens() {
    let light = compute_theme(false, AccentColor::Blue, 100);
    assert_eq!(light.bg, Color::from_rgb_u8(0xff, 0xff, 0xff));
    assert_eq!(light.fg, Color::from_rgb_u8(0x24, 0x29, 0x2f));
    assert_eq!(light.fg_muted, Color::from_rgb_u8(0x57, 0x60, 0x6a));
    assert_eq!(light.accent_fg, Color::from_rgb_u8(0x09, 0x69, 0xda));
    assert_eq!(light.table_row_selected, Color::from_rgb_u8(0xea, 0xee, 0xf2));
    let dark = compute_theme(true, AccentColor::Blue, 100);
    assert_eq!(dark.bg_inset, Color::from_rgb_u8(0x01, 0x04, 0x09));
    assert_eq!(dark.accent_fg, Color::from_rgb_u8(0x58, 0xa6, 0xff));
    assert_eq!(dark.accent_emphasis, Color::from_rgb_u8(0x1f, 0x6f, 0xeb));
}

#[test]
fn should_scale_all_component_metrics() {
    let at_100 = compute_theme(false, AccentColor::Blue, 100);
    let at_200 = compute_theme(false, AccentColor::Blue, 200);
    assert_eq!(at_100.control_height, 33.0);
    assert_eq!(at_200.control_height, 66.0);
    assert_eq!(at_100.toolbar_height, 40.0);
    assert_eq!(at_200.toolbar_height, 80.0);
    assert_eq!(at_100.table_row_height, 42.0);
    assert_eq!(at_200.table_row_height, 84.0);
}
```

- [x] **Step 2: 运行测试确认失败**

Run: `... cargo test -p ol-app should_use_primer_light_and_dark_tokens should_scale_all_component_metrics`
Expected: FAIL（字段/方法不存在）。

- [x] **Step 3: 实现令牌**

按设计文档 §5.1 的 Light/Dark 表扩展 `Palette` 与 `ThemeTokens`；所有长度用 `scale_metric`（圆角/阴影/字号/控件高度/行高/工具栏）。`theme.slint` 增加同名 `in-out property`，默认值按 100% 浅色。

- [x] **Step 4: 注入全部令牌**

`apply_preferences` 逐个 `theme.set_*`；新增令牌不得遗漏。`theme.slint` 保持旧令牌别名，避免一次性改完全部组件。

- [x] **Step 5: 迁移主色文字用法并运行测试**

在 `ui/**` 中把“文字/图标颜色”使用 `Theme.primary` 的位置改为 `Theme.accent-fg`（填充按钮背景仍用 `primary`/`accent-emphasis`）；至少覆盖侧栏选中、链接、Tab 选中、表头排序、状态文字。同步把 `icon.slint` 的 26/32px、14/16px、2px 字面量改为主题令牌，并把按下反馈层移到字形之下（与 `button.slint` 一致）。运行 `... cargo test -p ol-app theme::tests`、`... cargo clippy -p ol-app --all-targets -- -D warnings`。

- [x] **Step 6: 提交**

```bash
git add crates/ol-app/ui crates/ol-app/src/theme.rs
git commit -m "feat(theme): align primer tokens and scale metrics"
```

---

## Task 3: 通用布局与表单控件（WP0）

**Files:**
- Create: `crates/ol-app/ui/widgets/page_container.slint`
- Create: `crates/ol-app/ui/widgets/list_toolbar.slint`
- Create: `crates/ol-app/ui/widgets/form_row.slint`
- Modify: `crates/ol-app/ui/widgets/button.slint`
- Modify: `crates/ol-app/ui/widgets/input.slint`
- Modify: `crates/ol-app/ui/widgets/text_area.slint`
- Modify: `crates/ol-app/ui/widgets/tabs.slint`
- Modify: `crates/ol-app/ui/widgets/card.slint`
- Modify: `crates/ol-app/ui/widgets/toast_host.slint`
- Modify: `crates/ol-app/ui/widgets/context_menu.slint`
- Modify: `crates/ol-app/ui/dialogs/form_dialog_frame.slint`
- Modify: `crates/ol-app/ui/widgets/types.slint`
- Modify: `crates/ol-app/ui/theme.slint`、`crates/ol-app/src/theme.rs`（补 `shadow-offset-y-lg` = 4px，登录/配置卡使用；随缩放）

**Interfaces:**
- `PageContainer`：`in property <bool> full-size: true;` 子内容；全尺寸 `padding 5px`，受限 `padding 50px` + 内容 `max-width 800px` 居中。
- `ListToolbar`：`in property <[ToolbarAction]> actions; in property <string> search-placeholder; in-out property <string> search-text;` 回调和 `ToolbarAction { id, label, glyph, family, enabled }`。
- `FormRow`：`in property <string> label; in property <bool> error: false; in property <string> error-text;` 子控件；标签 130px、11.2px muted、左对齐。
- `Input` 增加 `in property <string> error-text;`，错误时红框 + 下方红字；高度 33px。
- `TextArea` 增加 `public function select-all() { input.select-all(); }`（I7 的前置能力）。
- `Card` 增加 `in property <bool> elevated: true; in property <bool> collapsible: false; in-out property <bool> expanded: true;`，阴影用 `Theme.shadow-*`。
- `Button` 高度 33/26，`font-size` 用 `Theme.font-small`（small）或 `font-size-md`；新增 `IconButton` 已在 Task 1。
- `Tabs` 改为下划线：选中 2px accent 下划线 + `accent-subtle` 选中底，高度 40px。
- `ToastHost`：类型图标 24px、正文 `accessible-role: text` + live region、关闭按钮在悬停暂停区内。
- `FormDialogFrame`：footer 26px 按钮、标题 17.5px、右上关闭图标、阴影。
- `ContextMenu`：菜单项支持 `icon` 字段（Feather），键盘上下/Enter/Esc 不变。
- `Input` 密码模式：显示/隐藏改用 `FeatherIcon eye/eye_off`，不再用“显示/隐藏”文字。

- [x] **Step 1: 写失败测试（令牌使用审计）**

在 `crates/ol-app/src/theme.rs` 增加一个静态检查测试：

```rust
#[test]
fn should_not_use_legacy_literal_heights_in_base_widgets() {
    for file in ["button.slint", "input.slint", "tabs.slint", "form_row.slint"] {
        let source = std::fs::read_to_string(format!("ui/widgets/{file}")).unwrap();
        assert!(!source.contains("height: 32px;"), "{file} still uses 32px");
    }
}
```

（若测试读取路径不便，改为在 `scripts/check-ui-tokens.sh` 中 grep，步骤相同。）

- [x] **Step 2: 运行确认失败**

Run: `... cargo test -p ol-app should_not_use_legacy_literal_heights_in_base_widgets`
Expected: FAIL。

- [x] **Step 3: 实现控件**

按 Interfaces 实现；所有交互控件保留 `accessible-role`/`accessible-label`/焦点环；按钮/输入/标签页新增 `take-focus()`。`FormRow` 的错误文本在控件下方占位，不改变行高。新增 `shadow-offset-y-lg`（4px，按缩放）令牌；登录/数据库配置卡使用 lg，普通卡片使用 2px。

- [x] **Step 4: 更新 Toast/Dialog/菜单基线**

Toast 引入 `FeatherIcon`（info/check-circle/alert-triangle/x-circle），正文可读；DialogFrame 右上 `FeatherIcon` X 按钮，footer 使用 `Theme.control_height_sm`；`ContextMenu` 菜单项渲染图标；`Input` 密码切换改眼睛图标。

- [x] **Step 5: 编译与视觉冒烟**

Run: `... cargo build -p ol-app`；启动登录页/系统配置页，确认输入框高度、按钮高度、Tab 下划线、Toast（可临时触发）无裁切。

- [x] **Step 6: 提交**

```bash
git add crates/ol-app/ui/widgets crates/ol-app/ui/theme.slint crates/ol-app/ui/dialogs/form_dialog_frame.slint crates/ol-app/src/theme.rs
git commit -m "feat(ui): align base layout and form controls"
```

---

## Task 4: 分页表格重构（WP0）

**Files:**
- Modify: `crates/ol-app/ui/widgets/paginated_table.slint`
- Modify: `crates/ol-app/ui/widgets/types.slint`
- Modify: `crates/ol-app/src/table.rs`
- Modify: 所有 `crates/ol-app/src/pages/*.rs` 中的 `TableColumn { ... }` 构造器（补 `stretch`，保持现有 `min_width` 值；页面任务再按源调整像素宽）
- Test: `crates/ol-app/src/table.rs`、各页 `table_columns()` 的既有测试按需更新

**Interfaces:**
- `TableColumn` 改为：`key, title, min-width: int`（像素下限）、`stretch: int`（0 固定，>0 伸展权重）、`align, kind, sortable`。
- `TableColumnSpec`（`src/table.rs`）同步增加 `stretch: u32`，`min_width` 文档改为像素下限；所有构造处补 `stretch`。
- `MenuItem.icon` 语义为稳定图标 id（如 `edit`/`copy`/`copy-table`），Rust 只传 id；`PopupMenu` 在 Slint 侧映射到 Feather 字形（R11）。
- `PaginatedTableView` 新增 `in property <int> row-height: Theme.table-row-height;`、`in property <bool> striped: true;`、`in-out property <int> current-row: -1;`、`callback row-activated(int);`。
- 表头在纵向 Flickable 之外；表体 `content-x` 同步表头 `x`；纵向/横向滚动条可见。
- 分页四键使用 `FeatherIcon` chevrons，26px；每键 `accessible-label`。

- [x] **Step 1: 写失败测试（列模型/排序契约）**

在 `crates/ol-app/src/table.rs` 测试模块增加：

```rust
#[test]
fn should_keep_min_width_and_stretch_separate() {
    let column = TableColumn { key: "name".into(), title: "名称".into(), min_width: 120, stretch: 1, align: 0, kind: 0, sortable: true };
    assert_eq!(column.min_width, 120);
    assert_eq!(column.stretch, 1);
}
```

再在 `ocr_log.rs` 的列测试中保持现有排序断言不变（I9 的排序扩展在 Task 9 完成；本任务只固定列模型接口）。

- [x] **Step 2: 运行确认失败**

Run: `... cargo test -p ol-app should_keep_min_width_and_stretch_separate`
Expected: FAIL（字段不存在）。

- [x] **Step 3: 实现表头固定与横向同步**

把表头移出纵向 `Flickable`：外层 `VerticalLayout` 上放 `Rectangle` 表头（高 `Theme.table_header_height`，clip），下放表体 `Flickable`；表头内容 `x: body.content-x`。表体 `content-width: max(body.width, header-row.preferred-width)`，列宽 `min-width: column.min-width * 1px; horizontal-stretch: column.stretch;`。同步给所有 `TableColumn` 构造器补 `stretch`（普通文本列 1，固定宽度列 0），保持现有 `min_width` 数值以确保工作区编译通过。

- [x] **Step 4: 行状态/斑马纹/滚动条/分页图标**

行背景：`current-row == index` → `Theme.table-row-selected`；`striped && index % 2 == 1` → `Theme.bg-subtle`；hover → `Theme.bg-subtle`。`TouchArea.clicked` 设置 `current-row` 并触发 `row-activated`。用自绘 `ScrollBar`（纵向/横向）绑定 Flickable 的 `content-y`/`content-x` 与视口比例。分页四键改 `IconButton`，标签“首页/上一页/下一页/末页”。`PopupMenu` 增加 `menu-icon(id)` 映射（`edit`/`copy`/`copy-table` → Feather），Rust `ContextMenuState` 只传 id。

- [x] **Step 5: 用一个页面做视觉验证**

在 `ui/pages/user.slint` 临时接入新表格属性（`row-height: Theme.table_row_height`、`striped: true`），运行应用截图确认表头滚动不丢失、窄窗 1024×680 下列不消失；该页其余视觉由 WP5 完成。

- [x] **Step 6: 运行测试/构建**

Run: `... cargo test -p ol-app`；`... cargo clippy --workspace --all-targets -- -D warnings`。

- [x] **Step 7: 提交**

```bash
git add crates/ol-app/ui/widgets/paginated_table.slint crates/ol-app/ui/widgets/types.slint crates/ol-app/src/table.rs crates/ol-app/src/pages crates/ol-app/ui/pages/user.slint
git commit -m "feat(table): fix header scrolling and column sizing"
```

---

## Task 5: 侧栏与导航（WP1）

**Files:**
- Modify: `crates/ol-app/ui/layout/sidebar.slint`
- Modify: `crates/ol-app/src/nav.rs`
- Modify: `crates/ol-app/src/shell.rs`（`refresh_nav`）
- Modify: `crates/ol-app/ui/pages/shell.slint`（nav-rows 绑定）
- Test: `crates/ol-app/src/nav.rs`

**Interfaces:**
- `NavRow` 增加 `icon: string`、`icon-family: int`、`tagged: bool`。
- `nav_tree` 返回类型不变；新增 `pub fn group_icon(title: &str) -> (&'static str, i32)`，返回 Material 码点与 family=1。
- `refresh_nav` 为每个分组行写 icon，页面行 icon 为空。

**已确认缺陷（Task 4 发现，必须本任务修复）：**
- `shell.slint` 的 `page-fade-timer` 以 `running: false` 常量绑定；`changed current-page` 只调用 `restart()`，首次翻页后 `page-opacity` 停在 0，所有页面白屏。修复：新增 `page-fade-pending` 布尔属性，`changed current-page` 置 true，`Timer.running` 绑定该属性，`triggered` 里置 false 并恢复 opacity=1/fade-enabled=true；截图验证切页后页面可见。

- [x] **Step 1: 写失败测试（分组图标）**

```rust
#[test]
fn should_map_group_icons() {
    assert_eq!(nav::group_icon("智标OCR"), ("\u{e702}", 1));
    assert_eq!(nav::group_icon("打印管理"), ("\u{e50c}", 1));
    assert_eq!(nav::group_icon("系统管理"), ("\u{e593}", 1));
    assert_eq!(nav::group_icon("未知"), ("", 0));
}
```

- [x] **Step 2: 运行确认失败**

Run: `... cargo test -p ol-app should_map_group_icons` → FAIL。

- [x] **Step 3: 实现侧栏视觉**

品牌区：`Image` 32px `app-icon.png` + 应用名 21px bolder；主题/诊断改圆形 `IconButton`（`wb_sunny`/`developer_mode`），进入 Tab 环；搜索入口加 `search` 图标与快捷键提示；导航分组行加图标、右侧 `expand_more/chevron_right`、页面行左侧竖线、选中 `accent-subtle` + `accent-fg` 600、hover `accent-subtle`、new 标签；页脚 11.2px bold subtle + Tooltip。侧栏 header padding 20/10、间距 20；页面行 29.4px、分组行 35px（按 100% 基准，随缩放折算）。

- [x] **Step 4: 导航键盘与滚动**

方向键移动时调用 `nav-list.viewport-y`/Flickable `content-y` 使焦点行进入视口；焦点环仅在 `nav-scope.has-focus` 时显示；鼠标点击同时更新 `nav-focus` 与 Rust 焦点行（避免单向绑定被赋值破坏）。同时修复 `page-fade-timer`：新增 `page-fade-pending` 布尔属性，`changed current-page` 置 true，`Timer.running` 绑定该属性，`triggered` 里置 false 并恢复 `page-opacity=1`/`page-fade-enabled=true`；切页截图确认不白屏。

- [x] **Step 5: 截图对照**

运行应用，与 `%TEMP%/optilabel-ui-baseline/ocr_match.png` 并排：Logo、分组图标、行高、选中态、搜索入口、页脚一致。

- [x] **Step 6: 运行测试/静态检查并提交**

```bash
... cargo test -p ol-app nav::tests
... cargo clippy --workspace --all-targets -- -D warnings
git add crates/ol-app/ui/layout/sidebar.slint crates/ol-app/src/nav.rs crates/ol-app/src/shell.rs crates/ol-app/ui/pages/shell.slint
git commit -m "feat(ui): align sidebar and navigation"
```

---

## Task 6: 顶栏、窗口壳与托盘（WP1）

**Files:**
- Modify: `crates/ol-app/ui/layout/header_bar.slint`
- Modify: `crates/ol-app/ui/widgets/title_bar.slint`
- Modify: `crates/ol-app/ui/app.slint`
- Modify: `crates/ol-app/ui/pages/shell.slint`（页面淡入时长 200ms → 500ms，Task 5 已修复白屏）
- Modify: `crates/ol-app/src/app.rs`
- Modify: `crates/ol-app/src/main.rs`
- Modify: `crates/ol-app/Cargo.toml`（windows crate 增加 `Win32_Graphics_Dwm`）
- Modify: `crates/ol-app/src/native_window.rs`
- Modify: `crates/ol-app/src/tray.rs`
- Test: `crates/ol-app/src/app.rs`

**Interfaces:**
- 新增 `pub fn initial_window_size(screen_width: u32, screen_height: u32) -> (u32, u32)`，返回 `(screen_width*75/100, screen_height*80/100)`，最小 1024×680。
- `AppWindow` 增加 `in property <string> app-name`；`main.rs` 在首帧前 `set_app_name(config.app.name)`，标题栏/登录/加载/关闭确认/托盘均读它。
- DWM：`native_window.rs` 新增 `set_rounded_corners(hwnd)`，调用 `DwmSetWindowAttribute(DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND)`，失败只记录不 panic。

- [x] **Step 1: 写失败测试（窗口尺寸）**

```rust
#[test]
fn should_size_window_to_source_ratio() {
    assert_eq!(initial_window_size(3200, 2000), (2400, 1600));
    assert_eq!(initial_window_size(1280, 720), (1024, 680));
}
```

- [x] **Step 2: 运行确认失败** → `... cargo test -p ol-app should_size_window_to_source_ratio` FAIL。

- [x] **Step 3: 实现窗口尺寸/图标/应用名**

`main.rs` 在 `ui.show()` 前取 `ui.window().current_monitor()`（不可用则回退 1200×800），计算并 `set_size`/居中；`app.slint` 的 `title`/`TitleBar.title` 绑定 `app-name`；`AppWindow.icon` 已由 Task 1 设置。

- [x] **Step 4: 顶栏视觉与交互**

用户区：`account_circle` 16px + 用户名 `accent-fg`，hover `neutral-muted`；倒计时 11.2px；标题 13px muted。右侧窗口按钮：46×38，`window-pin/minimize/maximize/restore/close.svg` + `Image.colorize`，500ms Tooltip，pressed/hover；关闭 hover `danger-emphasis` + 白图标。保留窗口按钮 Tab 可达（有意差异）。

- [x] **Step 5: 用户弹层、DWM 与页面转场**

`logout-focus` 移入 `if user-popover-visible`；打开时聚焦退出、Tab 圈闭、Esc 关闭、关闭归还用户按钮。`native_window.rs` 在 `install` 后调用 DWM 圆角；`tray.rs` tooltip 用 `app.name`。页面切换恢复 500ms 淡入（`app.slint` 页面容器 opacity/动画），主题切换保持即时。

- [x] **Step 6: 截图对照并提交**

与 `ocr_match.png` 顶栏并排核对；运行 `cargo test -p ol-app`、clippy。

```bash
git add crates/ol-app/ui/layout/header_bar.slint crates/ol-app/ui/widgets/title_bar.slint crates/ol-app/ui/app.slint crates/ol-app/ui/pages/shell.slint crates/ol-app/src/app.rs crates/ol-app/src/main.rs crates/ol-app/src/native_window.rs crates/ol-app/src/tray.rs crates/ol-app/Cargo.toml
git commit -m "feat(ui): align header window shell and tray"
```

---

## Task 7: 搜索、主题、诊断与关闭弹窗（WP1）

**Files:**
- Modify: `crates/ol-app/ui/pages/shell.slint`
- Modify: `crates/ol-app/ui/layout/header_bar.slint`（仅用户弹层：吞点击/失焦关闭/退出登录危险样式）
- Modify: `crates/ol-app/src/shell.rs`
- Modify: `crates/ol-app/ui/dialogs/message_dialog.slint`（仅关闭/按钮基线，正文滚动在 Task 14）
- Modify: `crates/ol-app/ui/app.slint`（关闭行为/退出确认焦点圈闭）
- Test: `crates/ol-app/src/shell.rs`

**Interfaces:**
- 搜索：空关键字 `results=[]` 时显示「您的搜索结果将显示在此处」；非空无结果显示「没有匹配的页面」；结果行显示 `↵`；单击只改 `selected`，双击/Enter/「打开」导航；结果列表 `content-y` 跟随高亮。
- 主题：标题「选择主题」、无 footer、3 列视觉网格（浅/深 2 卡 + 5 色块 + 缩放）；浅/深与色块 `FocusScope`，方向键/Enter/Space 应用。
- 诊断：管理员可见，显示版本/日志目录/API 端口/数据库路径，提供「复制信息」；登记 P-07。
- 关闭行为/退出确认：Tab/Backtab 捕获；初始焦点取消；危险按钮在左；登出/到期 `reset_dialogs` 清空所有应用级弹窗可见性。
- 用户弹层（Task 6 遗留）：弹层根吞掉非交互区点击，避免落到 Shell 关闭层；点击顶栏窗口按钮/拖动区导致焦点移出时关闭弹层；「退出登录」按源使用整宽 danger 填充按钮 + 白字（danger-emphasis），或登记 parity。

- [x] **Step 1: 写失败测试（搜索空态/会话复位）**

在 `shell.rs` 测试模块增加：

```rust
#[test]
fn should_clear_dialogs_on_session_reset() {
    let mut dialogs = DialogUiState::default();
    dialogs.kind = 3;
    let mut preview = PreviewState::default();
    reset_dialog_state(&mut dialogs, &mut preview);
    assert_eq!(dialogs.kind, 0);
}
```

（若已有等价测试，改为断言新弹窗可见性字段全部复位。）

- [x] **Step 2: 运行确认失败** → FAIL（字段不存在/断言不成立）。

- [x] **Step 3: 实现搜索与主题**

按 Interfaces 修改 `SearchDialog`/`ThemeDialog`；主题选项用 `FocusScope` + `focus-on-tab-navigation`，`take-focus()` 供打开时聚焦；色块 `accessible-label` 用「强调色 N」而非同名。

- [x] **Step 4: 实现诊断、关闭弹窗与用户弹层**

诊断 `IconButton`/按钮打开信息页；关闭行为/退出确认根 `FocusScope` 捕获 `Key.Tab`/`Key.Backtab` 在按钮间循环；`I4` 在 `clear_session_state`/`reset_dialogs` 中清空 `DialogState.kind` 与 `about/ocr-log/rulegen/close` 可见性。`I13`：关闭行为选择后先写配置再执行；托盘不可用回退退出确认时同样持久化选择。用户弹层：根加吞点击层；焦点移出（顶栏按钮/拖动）时关闭；退出登录改整宽 danger 填充按钮。

- [x] **Step 5: 键盘走查与截图**

Tab 遍历侧栏主题/诊断/搜索 → 弹窗 → Esc 归还；截图搜索空态/主题弹窗/关闭弹窗，与源基线并排。

- [x] **Step 6: 提交**

```bash
git add crates/ol-app/ui/pages/shell.slint crates/ol-app/src/shell.rs crates/ol-app/ui/app.slint crates/ol-app/ui/dialogs/message_dialog.slint
git commit -m "feat(ui): align search theme diagnostics and close dialogs"
```

---

## Task 8: 启动流页面与授权守卫（WP2）

**Files:**
- Modify: `crates/ol-app/ui/pages/loading.slint`
- Modify: `crates/ol-app/ui/pages/license.slint`
- Modify: `crates/ol-app/ui/pages/db_setup.slint`
- Modify: `crates/ol-app/ui/pages/login.slint`
- Modify: `crates/ol-app/ui/pages/developer.slint`
- Create: `crates/ol-app/ui/pages/startup_error.slint`
- Modify: `crates/ol-app/ui/app.slint`
- Modify: `crates/ol-app/src/pages/mod.rs`
- Modify: `crates/ol-app/src/pages/license.rs`
- Modify: `crates/ol-app/src/pages/login.rs`
- Modify: `crates/ol-app/src/pages/db_setup.rs`
- Modify: `crates/ol-app/src/main.rs`
- Modify: `crates/ol-app/src/app.rs`（启动错误动作接线）
- Modify: `crates/ol-app/src/context.rs`（持有 InstanceGuard/restart handle）
- Test: `crates/ol-app/src/pages/mod.rs`、`license.rs`、`db_setup.rs`

**Interfaces:**
- 新增 `pub(crate) fn enforce_startup_expiry(controller: &Rc<StartupController>)`：`license.invalidate_cache()`，停止监控（若启动），`license::show`；只在该页仍处于启动流时执行。
- `refresh_startup_countdown` 在 `countdown::is_expired(...)` 时调用它；许可证页每秒刷新状态/按钮（`license::refresh_state`）。
- `login.slint` 的「返回许可证」改为 `Button`/`IconButton`，进入 Tab 环。
- `startup_error` 页接收标题/正文/日志路径，提供「重试」「打开日志目录」「退出」；重试回调由 `app.rs` 执行进程重启。
- 应用名：`login.slint:96`、`loading.slint:54` 的硬编码「图码通」改为 AppWindow 的 `app-name`（Task 6 已注入），与窗口/标题栏/退出确认/托盘同源（P-290）。
- 重试与单实例：`InstanceGuard` 需从 `main.rs` 移入可访问的持有者（如 `AppContext` 的 `Mutex<Option<InstanceGuard>>` 或专用 restart handle）；重试前显式 `take()`/drop 释放文件锁，再 `Command::new(current_exe()).spawn()` 并退出当前进程；spawn 失败保留错误页并提示日志路径。不得在仍持锁时启动新进程。

- [x] **Step 1: 写失败测试（启动到期）**

在 `pages/mod.rs` 测试模块增加（使用 FakeClock/测试 LicenseValidator 现有夹具）：

```rust
#[test]
fn should_enforce_expiry_from_startup_countdown() {
    let controller = test_controller_with_expired_trial();
    refresh_startup_countdown(&controller);
    assert_eq!(controller.window.upgrade().unwrap().get_page(), PAGE_LICENSE);
    assert!(!controller.context.license.is_trial_active());
}
```

- [x] **Step 2: 运行确认失败** → FAIL。

- [x] **Step 3: 实现启动守卫与许可证刷新**

实现 `enforce_startup_expiry`；`refresh_startup_countdown` 到期调用；`license::show` 拆出 `refresh_state` 并每秒调用；试用按钮在到期时 `enabled=false`。

- [x] **Step 4: 启动页视觉**

加载页 96px Logo + spinner；许可证/登录/数据库页 card 12px 圆角/阴影、标题 24.5px、按钮 33px、输入 33px；数据库修复页独立标题/原因/预填/重试；登录页返回按钮可聚焦；开发者页焦点/密码眼睛图标。

- [x] **Step 5: 启动错误页**

新建 `startup_error.slint`；`app.rs` 接线「重试」→ 释放单实例锁、`std::process::Command::new(current_exe()).spawn()`、退出当前进程；失败保留页面并 toast/文案提示日志路径；「打开日志目录」用 `open` crate；「退出」走统一退出。

- [x] **Step 6: 截图/测试/提交**

与 `loading/license/db_setup/login/developer.png` 并排；`cargo test -p ol-app pages::`；clippy。

```bash
git add crates/ol-app/ui/pages crates/ol-app/ui/app.slint crates/ol-app/src/pages crates/ol-app/src/main.rs crates/ol-app/src/app.rs crates/ol-app/src/context.rs
git commit -m "feat(ui): align startup flow and license guards"
```

---

## Task 9: OCR 核心页（WP3）

**Files:**
- Modify: `crates/ol-app/ui/pages/ocr_match.slint`
- Modify: `crates/ol-app/ui/pages/ocr_log.slint`
- Modify: `crates/ol-app/ui/pages/field.slint`
- Modify: `crates/ol-app/ui/dialogs/ocr_log_detail_dialog.slint`
- Modify: `crates/ol-app/src/pages/ocr_match.rs`
- Modify: `crates/ol-app/src/pages/ocr_log.rs`
- Modify: `crates/ol-app/src/pages/field.rs`
- Modify: `crates/ol-app/src/pages/ocr_log.rs` 的 `table_columns`
- Test: `crates/ol-app/src/pages/ocr_log.rs`

**Interfaces:**
- `ocr_log::table_columns()` 所有源可排序列 `sortable: true`：`status`、`created_at`、`updated_at`、`created_by`、`updated_by`、`ocr_no`、`image_path`、`ocr_result`、`qrcode_result`、`matched_data`、`printed_at`（按源实际列顺序）。
- `TextArea.select-all()` 已在 Task 3 提供；`ocr_match.rs` 在入框/提交/回填后调用（需在 `take-focus()` 之后）。

**已确认缺口（来自审计）：**
- 识别中心：工具栏 40px 图标（图片/重识别/打印/复制）、面板/TitledPane 阴影、二维码输入全选、字段标签与帮助。
- 识别日志：仅“打印时间”可排序（P-42）、详情弹窗正文 360px 且 Tab 恒回关闭（P-51）、行高 32。
- 目标字段：工具栏图标、表格 42px、表单 130px 标签。

- [x] **Step 1: 写失败测试（排序白名单）**

把 `ocr_log.rs` 的列测试改为断言全部源可排序列：

```rust
#[test]
fn should_mark_all_source_columns_sortable() {
    let columns = table_columns();
    let sortable: Vec<&str> = columns.iter().filter(|c| c.sortable).map(|c| c.key.as_str()).collect();
    assert!(sortable.contains(&"status"));
    assert!(sortable.contains(&"created_at"));
    assert!(sortable.contains(&"ocr_no"));
    assert!(sortable.contains(&"printed_at"));
}
```

- [x] **Step 2: 运行确认失败** → FAIL。

- [x] **Step 3: 实现 OCR 页视觉**

识别中心：40px 工具栏 + 图标（图片/重识别/打印/复制）、TitledPane/卡片阴影、左右分栏、二维码输入 select-all、字段标签/帮助图标；识别日志：表头/行高 32px、排序指示、斑马纹、详情弹窗正文可滚动且字段可 Tab；目标字段：工具栏图标、表格 42px、表单 FormRow。

- [x] **Step 4: 截图对照**

与 `ocr_match.png`、`ocr_log.png`、`field.png` 并排；检查 1024×680 与深色。

- [x] **Step 5: 提交**

```bash
git add crates/ol-app/ui/pages/ocr_match.slint crates/ol-app/ui/pages/ocr_log.slint crates/ol-app/ui/pages/field.slint crates/ol-app/ui/dialogs/ocr_log_detail_dialog.slint crates/ol-app/src/pages/ocr_match.rs crates/ol-app/src/pages/ocr_log.rs crates/ol-app/src/pages/field.rs
git commit -m "feat(ui): align ocr core pages"
```

---

## Task 10: 标签模板、供应商与物料（WP3）

**Files:**
- Modify: `crates/ol-app/ui/pages/label_tpl.slint`
- Modify: `crates/ol-app/ui/pages/sup.slint`
- Modify: `crates/ol-app/ui/pages/sup_mtrl.slint`
- Modify: `crates/ol-app/ui/dialogs/{sup_form_dialog,sup_mtrl_form_dialog,field_form_dialog,tpl_sup_rel_dialog,tpl_rule_view_dialog}.slint`
- Modify: `crates/ol-app/src/pages/{label_tpl,sup,sup_mtrl}.rs`
- 条件修改：`crates/ol-app/ui/widgets/form_row.slint`（R13：仅当真实表单验证发现横向拉伸失效时，作为共享控件小补丁修复）
- Test: 相关内联测试

**Interfaces:**
- 标签模板详情：基本信息/参考图卡可折叠（使用 Task 3 的 `Card.collapsible/expanded`），三处帮助入口用 `FeatherIcon help-circle`；关联供应商子表表头三态全选；规则/供应商子表列头排序（或按 P-2 明确登记不支持）；待选参考图显示完整路径。
- 供应商/物料：工具栏图标、导入按钮导入中禁用、导入错误 `MessageDialog` 可滚动；表单 FormRow 130px + 字段错误态。
- 分页表格使用 Task 4 的新列模型（min-width 像素 + stretch），按源列宽设置；`label_tpl` 的 `SubTable` 必须消费 `TableColumn.stretch`，不再把 `min-width` 当权重。
- R13：先在一个真实表单中实例化 FormRow 并截图；若 Input 未横向拉伸，修 `FormRow`（水平伸展/首选宽契约）并补布局测试，再继续其他表单。

**已确认缺口（来自审计）：**
- 标签模板：帮助入口 3 处、卡片折叠 2 处、子表三态全选、子表排序、待选图完整路径（P-32/P-269 已登记部分）；SubTable 仍按旧 min-width 权重布局。
- 供应商/物料：导入中按钮禁用、导入长错误无滚动、表单标签在上而非 130px 左标签。

- [x] **Step 0: 验证 FormRow（R13）**

在供应商表单中放入一个 FormRow + Input，运行/截图检查 Input 是否横向撑满右侧剩余宽度。若否，修 `form_row.slint`（水平伸展/首选宽）并增加布局契约测试；若是，记录证据并继续。

- [x] **Step 1: 写失败测试（折叠/帮助状态）**

在 `label_tpl.rs` 增加纯状态测试：

```rust
#[test]
fn should_toggle_detail_cards_independently() {
    let mut state = LabelTplDetailState::default();
    state.toggle_card(0);
    assert!(state.card_expanded(0));
    assert!(!state.card_expanded(1));
}
```

（若状态在 Slint 侧，改为在 `label_tpl.rs` 增加 `card_expanded` 字段与测试。）

- [x] **Step 2: 运行确认失败** → FAIL。

- [x] **Step 3: 实现页面视觉与交互**

按测试点 + 设计 §5.5 清单；帮助图标可点击/键盘聚焦并打开 Popover；子表全选三态；排序失败时保持原序并 toast（若源排序能力无法等价实现，登记 P-296+）。

- [x] **Step 4: 截图对照**

与 `label_tpl.png`、`sup.png`、`sup_mtrl.png` 并排；检查表格列宽、表单标签、导入错误滚动。

- [x] **Step 5: 提交**

```bash
git add crates/ol-app/ui/pages/label_tpl.slint crates/ol-app/ui/pages/sup.slint crates/ol-app/ui/pages/sup_mtrl.slint crates/ol-app/ui/dialogs/sup_form_dialog.slint crates/ol-app/ui/dialogs/sup_mtrl_form_dialog.slint crates/ol-app/ui/dialogs/field_form_dialog.slint crates/ol-app/ui/dialogs/tpl_sup_rel_dialog.slint crates/ol-app/ui/dialogs/tpl_rule_view_dialog.slint crates/ol-app/src/pages/label_tpl.rs crates/ol-app/src/pages/sup.rs crates/ol-app/src/pages/sup_mtrl.rs
git commit -m "feat(ui): align label template and supplier pages"
```

---

## Task 11: 规则工作台（WP3）

**Files:**
- Modify: `crates/ol-app/ui/dialogs/rulegen_workbench_dialog.slint`
- Modify: `crates/ol-app/ui/dialogs/{rulegen_test_dialog,rulegen_confirm_dialog,rulegen_escape_template_dialog,rulegen_qr_content_dialog}.slint`
- Modify: `crates/ol-app/src/pages/rulegen.rs`

**Interfaces:**
- 识别中遮罩 + `Spinner`/ProgressIndicator；工具栏图标；确认弹窗警示区可滚动；二级弹窗焦点/Esc 归属按 P-279。

**已确认缺口（来自审计）：**
- 识别中仅“识别中…”文本（P-252），需遮罩+spinner；工具栏/按钮无图标；确认弹窗警示区固定 120px 可滚动；二级弹窗初始焦点/Esc 归属（P-279）。

- [x] **Step 1: 截图前先做视觉清单**

对照源 `RuleGenWorkbenchDialog` 与 `%TEMP%/optilabel-ui-baseline/` 中工作台截图，列出 10 项差异（工具栏/遮罩/字符网格/弹窗 footer/按钮尺寸）。

- [x] **Step 2: 实现**

替换图标、统一 40px 工具栏/26px 按钮/表单行；识别遮罩覆盖工作台内容并显示 spinner；确认弹窗正文 Flickable；保留现有拖选/键盘逻辑。

- [x] **Step 3: 截图/键盘走查**

打开工作台 → 测试 → 确认 → 格式模板；Esc 链/焦点归还；与源截图并排。

- [x] **Step 4: 提交**

```bash
git add crates/ol-app/ui/dialogs/rulegen_workbench_dialog.slint crates/ol-app/ui/dialogs/rulegen_test_dialog.slint crates/ol-app/ui/dialogs/rulegen_confirm_dialog.slint crates/ol-app/ui/dialogs/rulegen_escape_template_dialog.slint crates/ol-app/ui/dialogs/rulegen_qr_content_dialog.slint crates/ol-app/src/pages/rulegen.rs
git commit -m "feat(ui): align rulegen workbench"
```

---

## Task 12: 打印模板、设计器与打印机查询（WP4）

**Files:**
- Modify: `crates/ol-app/ui/pages/printer_tpl.slint`
- Modify: `crates/ol-app/ui/pages/printer_query.slint`
- Modify: `crates/ol-app/ui/widgets/designer_*.slint`
- Modify: `crates/ol-app/ui/dialogs/{designer_*,printer_*}.slint`
- Modify: `crates/ol-app/src/pages/{printer_tpl,printer_designer,printer_query}.rs`
- Test: `crates/ol-app/src/pages/printer_designer.rs`（属性面板模式）

**Interfaces:**
- 属性面板（F10/P-197）：`DesignerPropertyState` 增加 `mode: int`（0 分类、1 字母）；新增 `pub fn arrange_items(groups: Vec<PropertyGroup>, mode: PropertyMode) -> ...`：分类模式保持分组；字母模式按源 ControlsFX `PropertySheet.Mode.NAME` 语义输出**扁平列表、保持 items 插入顺序、不分组不排序**；搜索 400ms 防抖在 Rust 现有搜索回调上实现。
- 打印模板工具栏 8 个图标按钮 + 只读提示；设计器工具栏/工具箱 19 个 Feather 图标；打印机查询表头/行/滚动条/选中；设计器/打印/模板弹窗表单按 I8 使用 FormRow 130px 标签 + 字段错误态（源 `UiUtils.formRow`）。
- 打印机查询行只保留一个读屏 list-item 节点（行容器或 TouchArea 二选一），不得重复播报。

**已确认缺口（来自审计）：**
- 打印模板：工具栏 8 个动作无图标、只读提示文字化；设计器工具箱 19 个符号字形；属性面板缺标题/分类-字母模式/搜索防抖（P-197）；设计器/打印/模板弹窗表单仍为纵向标签。
- 打印机查询：表头/行高 32、无斑马纹/选中主色底、滚动条自绘已有但样式未对齐；行容器与 TouchArea 双重无障碍节点。

- [x] **Step 1: 写失败测试（属性模式语义）**

在 `printer_designer.rs` 增加（`sample_item` 可复用现有 `items_for` 夹具或构造最小 `PropertyItem`；按源 NAME 模式验证扁平且保持输入顺序）：

```rust
#[test]
fn should_flatten_property_items_in_input_order_in_name_mode() {
    let groups = vec![
        PropertyGroup { category: PropertyCategory::Basic, items: vec![
            PropertyItem { key: "z".into(), label: "边框".into(), ..sample_property_item() },
            PropertyItem { key: "a".into(), label: "布局".into(), ..sample_property_item() },
        ]},
        PropertyGroup { category: PropertyCategory::Text, items: vec![
            PropertyItem { key: "m".into(), label: "字体".into(), ..sample_property_item() },
        ]},
    ];
    let items = arrange_items(groups, PropertyMode::Name);
    let labels: Vec<_> = items.iter().map(|item| item.label.as_str()).collect();
    assert_eq!(labels, vec!["边框", "布局", "字体"]); // 保持输入顺序，非字母排序
}
```

- [x] **Step 2: 运行确认失败** → FAIL。

- [x] **Step 3: 实现页面/设计器视觉与表单**

按源截图替换工具栏/工具箱/属性面板图标与尺寸；恢复「属性」标题与分类/字母按钮；字母模式扁平渲染（不显示分类标题、不排序）；属性搜索防抖 400ms；设计器画布/标尺/状态栏保留现有逻辑，仅换令牌/图标。设计器/打印/模板弹窗表单改用 FormRow 130px 标签与字段错误态；打印机查询合并重复无障碍节点。

- [x] **Step 4: 截图对照**

与 `printer_tpl.png`、`printer_query.png` 及设计器截图并排；检查工具箱 19 图标、属性面板模式、打印弹窗。

- [x] **Step 5: 提交**

```bash
git add crates/ol-app/ui/pages/printer_tpl.slint crates/ol-app/ui/pages/printer_query.slint crates/ol-app/ui/widgets/designer_*.slint crates/ol-app/ui/dialogs/designer_*.slint crates/ol-app/ui/dialogs/printer_*.slint crates/ol-app/src/pages/printer_tpl.rs crates/ol-app/src/pages/printer_designer.rs crates/ol-app/src/pages/printer_query.rs
git commit -m "feat(ui): align printer pages and designer"
```

---

## Task 13: 用户管理与数据库查询（WP5）

**Files:**
- Modify: `crates/ol-app/ui/pages/user.slint`
- Modify: `crates/ol-app/ui/pages/database_query.slint`
- Modify: `crates/ol-app/ui/dialogs/user_form_dialog.slint`
- Modify: `crates/ol-app/src/pages/{user,database_query}.rs`

**Interfaces:**
- 用户页：工具栏图标、表格 42px/斑马纹/行选中、表单 FormRow 130px、密码眼睛图标。
- 数据库查询：表清单/字段表使用新表格或独立简单表；字段表列头排序、长文本换行（P-93 源折行）、列宽；复制表名/单元格右键图标。

**已确认缺口（来自审计）：**
- 用户管理：表单标签在上（源 130px 左标签）、表格 32/32（源 40/42）、工具栏无图标。
- 数据库查询：字段表列头不可排序、长文本省略号而非折行、类型列无长度、右键菜单无图标。

- [x] **Step 1: 视觉清单**

对照 `user.png`、`database_query.png` 列出差异（工具栏/表格/表单/右键菜单）。

- [x] **Step 2: 实现**

替换图标/令牌；字段表用 `TableColumn` 新模型并支持排序回调；长文本单元格 `wrap: word-wrap` + 行高自适应（该表独立实现，不改 `PaginatedTableView`）。

- [x] **Step 3: 截图/键盘走查**

表格 Tab/方向键、右键菜单外点关闭、复制动作；与源截图并排。

- [x] **Step 4: 提交**

```bash
git add crates/ol-app/ui/pages/user.slint crates/ol-app/ui/pages/database_query.slint crates/ol-app/ui/dialogs/user_form_dialog.slint crates/ol-app/src/pages/user.rs crates/ol-app/src/pages/database_query.rs
git commit -m "feat(ui): align user and database query pages"
```

---

## Task 14: 系统配置与通用弹窗（WP5）

**Files:**
- Modify: `crates/ol-app/ui/pages/system_config.slint`
- Modify: `crates/ol-app/ui/dialogs/{about_dialog,message_dialog,image_preview_dialog}.slint`
- Modify: `crates/ol-app/ui/dialogs/form_dialog_frame.slint`（如 Task 3 未完成）
- Modify: `crates/ol-app/src/pages/system_config.rs`
- Modify: `crates/ol-app/src/shell.rs`（MessageDialog 滚动接线）
- Test: `crates/ol-app/src/pages/system_config.rs`

**Interfaces:**
- 系统配置：`PageContainer full-size=false`（50px + 800px 居中）；五卡阴影/标题 17.5px；帮助 `?` 可点击 Popover；加载失败错误态 + 「重试」；关闭行为保存语义（P-272）。
- MessageDialog 正文 Flickable，footer 固定；About/ImagePreview 图标/按钮/关闭 X。

**已确认缺口（来自审计）：**
- 系统配置：全宽 16px（源 800px 居中 + 50px）、卡片无阴影/标题 14px、帮助仅 hover Tooltip、加载失败整页禁用。
- 通用弹窗：MessageDialog 正文无滚动（Task 10 已补限高滚动，本任务统一）；footer 按钮因 `alignment: start` 贴左而非右对齐（R13 同类 stretch 失效）；About/ImagePreview 无右上 X/图标/阴影；表单 footer 32px（源 26px）。

- [x] **Step 1: 写失败测试（重试状态）**

在 `system_config.rs` 增加纯状态辅助：

```rust
#[test]
fn should_expose_load_error_and_clear_on_retry() {
    let mut state = SystemConfigLoadState::Loaded;
    state.mark_failed("boom");
    assert_eq!(state.error_text(), Some("boom"));
    state.begin_retry();
    assert_eq!(state.error_text(), None);
}
```

- [x] **Step 2: 运行确认失败** → FAIL。

- [x] **Step 3: 实现系统配置与弹窗**

`PageContainer` 受限模式；卡片标题/阴影/帮助；加载失败页内错误条 + 重试按钮（调用现有 reload）；MessageDialog 正文 `Flickable` + 固定 footer；所有弹窗右上 X、footer 26px。

- [x] **Step 4: 截图对照**

与 `system_config.png` 并排；检查 800px 居中、卡片阴影、帮助 Popover、错误态。

- [x] **Step 5: 提交**

```bash
git add crates/ol-app/ui/pages/system_config.slint crates/ol-app/ui/dialogs/about_dialog.slint crates/ol-app/ui/dialogs/message_dialog.slint crates/ol-app/ui/dialogs/image_preview_dialog.slint crates/ol-app/ui/dialogs/form_dialog_frame.slint crates/ol-app/src/pages/system_config.rs crates/ol-app/src/shell.rs
git commit -m "feat(ui): align system config and shared dialogs"
```

---

## Task 15: 收口验证、规格与 parity（WP6）

**Files:**
- Modify: `docs/specs/06-ui-capabilities.md`
- Modify: `docs/parity/README.md`
- Modify: `docs/build-notes.md`（验证记录）
- Modify: 本计划（勾选完成项）

**Interfaces:**
- 无新接口；只更新文档与补漏。

- [x] **Step 1: 全量质量门**

```bash
PATH="$TEMP/optilabel-tools/cmake/bin:$TEMP/optilabel-tools/nasm:$PATH" PERL="$TEMP/optilabel-tools/strawberry/perl/bin/perl.exe" cargo fmt --all
... cargo clippy --workspace --all-targets -- -D warnings
... cargo test --workspace
```

Expected: 全绿；记录测试数量。

- [ ] **Step 2: 全量截图与键盘/缩放/暗色走查**

按 `%TEMP%/optilabel-ui-baseline/` 逐页并排；50/100/150/200% 代表页；浅/深主题；Tab 全链路；无缺图/溢出/不可见焦点。截图存 `%TEMP%/optilabel-ui-after/`。

> 未完成：未生成 `%TEMP%/optilabel-ui-after/` 全量新截图，50%/150% 无截图证据；以各任务最终截图目录清点 + 代表性抽检代替，developer/暗色/150% 基线缺口与基线错标/重复见 parity P-310 与 `docs/build-notes.md` §6。

- [x] **Step 3: 更新规格**

`docs/specs/06-ui-capabilities.md`：表格行高默认 42（OcrLog 32）、图标体系为 Ikonli 字体、页面容器 5/50+800、主题保持简化、窗口按钮键盘可达等有意差异；删除“assets/icons SVG”旧描述。

- [x] **Step 4: 更新 parity**

`docs/parity/README.md` 从 P-296 起登记：源/渲染差异、窗口按钮焦点、主题简化、Snap/Splash 排除、图标字体来源与许可、表格排序实现差异；订正 P-42/P-257/P-260/P-261/P-262/P-294。

> 已登记 P-296～P-320，订正 P-42/P-43/P-51/P-91/P-93/P-197/P-252/P-256/P-261/P-262/P-276/P-290/P-294；源与 Rust 表格排序均为服务端（P-299 已按源码订正），补登系统配置滚动条/工作台 Tooltip/OCR 列宽/数据库查询残留/200% 侧栏裁切（P-316～P-320）。

- [x] **Step 5: 提交**

```bash
git add docs/specs/06-ui-capabilities.md docs/parity/README.md docs/build-notes.md docs/superpowers/plans/2026-12-28-ui-parity-plan.md
git commit -m "docs(parity): record ui parity closeout"
```

---

## 执行顺序与并行

1. Task 0 与 Task 1 可并行；Task 1 完成后做 Task 2 → 3 → 4（共享文件串行）。
2. Task 4 完成后：Task 5 → 6 → 7（WP1 串行）；Task 8 在 Task 7 后；Task 9/10/11、12、13/14 可并行，但不得改共享组件。
3. Task 15 在全部页面批次合并后执行。

## 验收口径

- 每页与源项目截图并排无肉眼可见结构/图标/密度/文案差异；保留差异有 parity 编号。
- 24 项 P1 均有测试或截图证据；授权到期三处生效；表格窄窗可用；键盘无隐藏焦点。
- `cargo fmt`/`clippy -D warnings`/`cargo test --workspace` 全绿；无 `todo!()`/`unimplemented!()`。
