# Opti-Label Rust + Slint 重构 — 项目约定

> 本文件仅适用于本仓库；用户全局 `~/.claude/CLAUDE.md` 与工程规范仍优先适用。

## 1. 规格与差异

- 权威顺序：`docs/specs/0N-*.md` 顶部「审核修订」→ 规格正文 → `docs/superpowers/specs/` 设计文档。规格与源项目 Java 行为冲突时，先按 Java 实测（JDK 25）确认，再修正规格并记录。
- 每个与源项目的差异必须登记 `docs/parity/README.md`；不可消除项由用户签收。用户可见文案（中文标点全角）逐字对齐规格。
- Java 兼容逻辑集中在 `ol-core::javacompat`（字符串/UTF-16、java.time 子集、PCRE2+Java replaceAll）；新增行为先用 Java Golden 夹具固化再实现，不在 UI/服务层重复实现 Java 语义。

## 2. 分层与装配

- `ol-core`：纯逻辑与数据层（error、javacompat、crypto、dbpass、license、db、service、config、logging、single_instance），必须可全量单测；不得依赖 Slint。
- `ol-app`：Slint 视图 + 视图模型 + Windows FFI。业务判定先落为纯函数模块（`startup`/`nav`/`countdown`/`shell`/`close_handler`/`db_setup`）并单测；Slint 只渲染/转发回调。
- 运行期上下文 `AppContext` 由 `context.rs` 装配；数据库/配置/认证服务经 `OnceLock` 延迟填充，DB 未就绪时 `LazyTrialStore` 尽力而为、就绪后委托 `SystemConfigService`。
- 启动须区分「DB 可打开」与「有启用 ADMIN」：无启用管理员时进入数据库修复页（复用配置页并预填 `.dbpass` 目标库），不得进入无返回入口的登录页。
- 数据库初始化失败只回滚本次新建的库；既有库（含 WAL/SHM）必须保留。`.dbpass` 永远最后写入。

## 3. SQLCipher / 数据层

- 每个连接先执行 `PRAGMA key`（单引号双写），再 `foreign_keys=ON`、`busy_timeout=5000`、`synchronous=NORMAL`；`journal_mode=WAL` 在打开池时设置一次。
- 迁移幂等：`schema_migrations` 版本表 + 事务 + `IF NOT EXISTS`；种子仅在缺失时写入。
- `.dbpass` 使用临时文件 + `fs::rename` 原子替换（Windows `MoveFileEx` 覆盖既有目标），不得先删除旧文件；旧版 AES-128-ECB 只读兼容，下次写入升级 `v2:`。
- 授权私钥不进仓库/构建/发布包；`ol-license-issuer` 缺 `license-keypair` 即失败，签发前校验公钥等于内嵌公钥并自验签。

## 4. 测试与验证

- TDD：先失败测试→实现→通过→`cargo fmt --all`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`，再提交。
- 文件类测试使用 `%TEMP%/ol-*-<pid>-<seq>` 独占目录并在结束清理；Windows 句柄延迟释放用有限重试。测试禁止共享状态。
- 时间/随机源可注入：`Clock`、`FakeClock`、内存 `TrialStore`；UI 纯逻辑优先单测，GUI 仅保留短冒烟（数秒内结束并确认无残留进程）。
- 构建环境：SQLCipher/OpenSSL 需要便携 cmake/nasm 与 Strawberry Perl，命令前加
  `PATH="$TEMP/optilabel-tools/cmake/bin:$TEMP/optilabel-tools/nasm:$PATH" PERL="$TEMP/optilabel-tools/strawberry/perl/bin/perl.exe"`；工具准备见 `scripts/bootstrap-tools.sh` 与 `docs/build-notes.md`。

## 5. Slint UI 约定

- 颜色/字号/圆角只用 `Theme` 令牌；`on-primary` 等缺失令牌接入前不得扩散更多硬编码颜色。
- 所有可交互控件提供键盘焦点、可见焦点环、`accessible-role`/`accessible-label`，自定义可点击 Rectangle 加 `accessible-action-default`；对话框焦点陷阱、Esc/Enter 语义与默认焦点按 06 规格。
- Shell 负责窗口按钮、倒计时、会话域与全局快捷键；弹窗打开时快捷键让位，`F11`/`Esc` 走原生 `Window::set_fullscreen`。
- 窗口关闭三态：未配置→询问并持久化 `window.close.action`；HIDE_TO_TRAY 仅在托盘可用时隐藏，否则回退退出确认；启动页关闭直接退出。
- FFI 只允许 `native_window.rs`、`winspool.rs`（Winspool 枚举/RAW 打印）、`com.rs`（COM/IDispatch STA 后端）与 `webview2.rs`（WebView2 HTML 渲染）四个模块级 `#[allow(unsafe_code)]`，每个 `unsafe` 块必须写 `// SAFETY:` 依据；其余代码保持 `unsafe_code = "deny"`；`std::fs::rename` 等 Win32 语义改动需在注释写明依据。

## 6. 工作范围

- 只写入本仓库与 `%TEMP%`；源项目 `E:\projects\opti-label` 只读。
- 提交遵循 Conventional Commits，禁止 `Co-Authored-By`；git 历史即记录，临时 SDD 工作区不入库。
