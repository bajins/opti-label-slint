# Opti-Label Rust + Slint 重构 — 实施总路线图

> **致执行者**：本路线图是设计文档 `docs/superpowers/specs/2026-12-19-opti-label-rust-slint-design.md` 的阶段拆分。每个阶段有独立详细计划（`docs/superpowers/plans/2026-12-21-pN-*.md`），在该阶段开工前编写并评审。执行时使用 `superpowers:subagent-driven-development`（每个任务由独立子 Agent 实现 + 独立子 Agent 审查），设计/规格/审核文档是所有阶段的权威依据。

**Goal:** 在 `E:\projects\opti-label-slint` 用 Rust + Slint 完整重写 opti-label（识别/配置/设计器/打印/授权/对外接口/设备发现），逐阶段交付可运行、可测试的软件。

**Tech Stack:** Rust 1.100（MSVC）、Slint 1.19.1、tokio + axum、rusqlite 0.43 + r2d2_sqlite 0.38（SQLCipher）、pcre2、ocr-rs 2.4、vendored oneocr-rs、rxing 0.9、printpdf 0.13.4、pdfium-render、resvg、windows 0.62、webview2-com 0.39、tiny-skia、cosmic-text、notify、calamine、rsa + aes-gcm。

## 全局约束（所有阶段生效）

- 只写入 `E:\projects\opti-label-slint` 与 `%TEMP%`（`C:\Users\bajins\AppData\Local\Temp`）；源项目 `E:\projects\opti-label` 只读。
- 中文沟通；提交信息遵循 Conventional Commits（`<type>(<scope>): <subject>`），**禁止 `Co-Authored-By`**（用户全局规范优先）。
- 规格优先级：`docs/specs/0N-*.md` 顶部「审核修订（2026-12-21）」→ 规格正文 → 设计文档。冲突时以此顺序为准。
- 禁止在库代码中使用 `unwrap()/expect()`（测试除外）；错误统一 `AppError`。
- 表时间列 `YYYY-MM-DD HH:MM:SS`；授权/试用键保留 Java ISO 本地时间格式。
- 与源项目行为差异逐项登记 `docs/parity/README.md`，不可消除项须用户签收（目标零差异）。
- 每次提交前：`cargo fmt --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`。

## 阶段总览

| 阶段 | 计划文件 | 范围 | 验收 |
|---|---|---|---|
| P0 | `2026-12-21-p0-foundation-plan.md`（已编写） | 工作区、javacompat、crypto/许可/指纹、SQLCipher 数据层、配置/日志、单实例、Slint 窗口壳+托盘+启动流（激活→DB 配置→登录→主界面占位） | 可启动、可激活、可登录进主界面；构建冒烟通过 |
| P1 | 开工前编写 `2026-12-21-p1-config-plan.md` | 模板/规则/供应商/物料/字段 CRUD 页、标签模板详情状态机、Excel 导入与模板导出、系统配置 5 卡片、用户管理、数据库浏览、各弹窗、会话域与权限 | 全部配置页可用；导入/校验 Golden 对齐 |
| P2 | 开工前编写 `2026-12-21-p2-ocr-plan.md` | 规则引擎接入 javacompat、qrtext 运行时、OCR 引擎（ocr-rs / vendor oneocr / rxing / zbar 评估）、识别管线、目录监控补偿、归档、日志服务、历史恢复、预热、REST/WS OCR、识别中心页、识别日志页 | 真实图片端到端识别 + 推送 + 落库 |
| P3a | 开工前编写 | PrintPanel/PrintModel、三解码器、格式分派、四指令生成器、模板校验、winspool RAW、打印机枚举 | 指令输出与源 Java fixtures 逐字节对齐 |
| P3b | 开工前编写 | 布局 plan（LegacyPdf/Graphics）、字体解析与度量、条码生成（rxing/barcoders + 缺失码制自实现）、光栅后端、PDF（printpdf）、pdfium/resvg 光源、预览 | 渲染像素/PDF 结构 Golden |
| P3c | 开工前编写 | PrintDispatcher、PrintTaskManager/回调、OPTI_LABEL 队列、DocDelivery、GDI 位图打印、REST/WS 打印、打印机查询页、打印模板列表页、测试打印/预览弹窗 | 虚拟打印机打印 + 契约测试 |
| P4 | 开工前编写 | 设计器画布交互、属性面板（含 fx 浮层）、图层面板、数据面板、工具栏、状态栏、快捷键、打印弹窗直调、保存校验 | 可视化设计模板并保存/回读一致 |
| P5 | 开工前编写 | BarTender/CodeSoft COM（含 BIFF8 写入）、HTML→PDF（WebView2）、设备发现三协议、从图生成工作台（07 规格） | 单元/集成测试通过；人工验证清单 |
| P6 | 开工前编写 | 全量回归、parity 清零与签收、打包脚本、性能/内存检查、文档 | 发布包 + 验收报告 |

## 执行流程（每阶段）

1. 用 writing-plans 编写该阶段详细计划（任务粒度：一个任务 = 独立测试周期 + 独立审查门）。
2. 子 Agent 逐任务实现（TDD：失败测试 → 实现 → 通过 → 提交）。
3. 每任务由独立审查子 Agent 对照 设计/规格/审查发现 检查（只报实质问题）。
4. 修复 → 回归（`cargo test --workspace` + clippy + fmt）→ 下一任务。
5. 阶段收尾：全量回归 + 阶段评审 + 更新 `docs/parity/README.md`。

## 依赖与关键路径

- P0 的构建冒烟结果决定后续依赖：SQLCipher（rusqlite 0.43 + r2d2_sqlite 0.38）、ocr-rs（便携 cmake + libclang + MNN 下载）、vendor oneocr-rs、pdfium/resvg、windows 0.62 + webview2-com 0.39。
- P1 先于 P2/P3（识别中心依赖配置数据与打印按钮边界）；P2 的 qrtext 运行时先于 P5 工作台。
- P3a/3b/3c 可部分并行，但 3c 依赖 3a/3b 的接口；P4 依赖 P3 的模型/渲染器。
- 工具链准备脚本：`scripts/bootstrap-tools.sh`（下载便携 cmake/nasm 到 `%TEMP%\optilabel-tools`，构建时前置 PATH）。
