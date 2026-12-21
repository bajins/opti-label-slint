# 设计审核汇总与处置（2026-12-21）

> 5 个独立审核子 Agent，全部结论「修改后批准」。原始报告：
> - `2026-12-21-design-review-architecture.md`
> - `2026-12-21-design-review-license-data.md`
> - `2026-12-21-design-review-ocr.md`
> - `2026-12-21-design-review-print.md`
> - `2026-12-21-design-review-ui-contracts.md`

## 用户拍板

| 议题 | 决策 |
|---|---|
| 签发私钥（源 Git 已跟踪） | **沿用现有密钥 + 严格隔离**：存量 .lic 继续有效；私钥不进新仓库/构建目录/发布包，签发工具独立且不随主程序发布，仅离线签发机使用；issuer 签发前校验公钥等于主程序内嵌公钥 |
| 试用重置弱点（删库重配重置首装时间） | **保持原版行为**，记入 `docs/parity/` 已知弱点清单 |

## Blocker 处置（全部采纳修订）

| # | 问题 | 处置 |
|---|---|---|
| B1 | Java 正则方言兼容 | 新增 `docs/specs/05-javacompat.md`：`pcre2` 引擎 + Java `replaceAll`/分组引用替换层 + ASCII 字符类语义 + Java Golden 差分 |
| B2 | Java 字符串原语 | 同上：`java_trim`/`java_is_blank`/`Character.isWhitespace`/UTF-16 码元 n-gram |
| B3 | oneocr-rs 0.1.0 API 不匹配 | workspace 内 vendor patched oneocr-rs（绝对路径三件套、双变体、RGBA 输入、行数 1000）；P0 双变体冒烟 |
| B4 | rusqlite/sqlx SQLite 链接冲突 | 统一 `rusqlite 0.43` + `r2d2_sqlite 0.38`（bundled-sqlcipher-vendored-openssl）；sqlx 仅 mysql/postgres（无 sqlite feature）；DATABASE SQLite 走 rusqlite 池 |
| B5 | 打印缺 PDF/SVG/HTML 光栅化 | `pdfium-render`（PDF 页光栅）+ `resvg`（SVG）+ WebView2（HTML）；IMAGE 投递走 GDI 位图；重画渲染矩阵 |
| B6 | 打印双后端坐标/分页不自洽 | 共享布局 plan 参数化 `CoordinateMode::{LegacyPdf, Graphics}`，按 `contentToPdf` 分派；各自 Golden |
| B7 | 多联边距配对写反 | 修正 03 规格：`printLeft=(leftMargin+row*(paperW+rowMargin))*K`，`printTop=(topMargin+col*(paperH+colMargin))*K` |
| B8 | windows/webview2 版本 | 统一 `windows 0.62` + `webview2-com 0.39` |
| B9 | 导航权限顺序 / PrintException 双轨 / 从图生成欠定义 | 修正 02 规格；新增 `docs/specs/07-rulegen-workbench.md`；UI 能力矩阵见 `docs/specs/06-ui-capabilities.md` |
| B10 | 私钥入 Git | 用户决策：沿用 + 严格隔离（见上） |

## Major 处置（要点）

- 授权/数据：DB 懒加载（DbProvider）；运行期到期守卫；OSHI 指纹精确管线写入 01；SQLCipher 打开校验/PRAGMA/参数；初始化原子化；dbName 白名单映射；ISO 时间格式双轨；开发者入口写入 01；issuer 缺钥即失败；DDL 级联与 AUTOINCREMENT；签发私钥隔离。
- 架构：规模基线更正（338 主文件/约 10.4 万行）；阶段重排（P1 配置域前移，P3 拆 3a/3b/3c）；OCR 并发 3 permits + blocking 池；日志自写滚动 writer；shutdown coordinator；Paddle ori 模型；存量 .lic 验收；构建前置（bindgen/libclang、MNN 下载）写入 P0 冒烟。
- OCR：java.time 模式解析器（05）；notify 补偿逻辑；QrTemplateComposer 运行时函数下沉 P2；getLatestResult 历史恢复；ZBar 召回差异处理；引擎测试 gating；vendor oneocr。
- 打印：指令多列/纸宽/份数规则；模板格式分派表（sniff 实际未用）；设计器数据源细节（密码混淆/Excel 公式/jpath/SQL 白名单/计算字段）；打印弹窗直调队列；COM STA 细节；WebView2 生命周期；字体度量共享；实体打印三模式；Java fixtures 移植为主 oracle。
- UI：WS markPrinted；时间序列化契约；SQLite 元数据映射；系统配置交互补齐；字体策略统一 `data/fonts`+系统回退；会话缓存生命周期；Slint 能力矩阵（06）；快捷键/可访问性；UI 缩放离散档。

## 差异/已知弱点清单（docs/parity/）

- 试用重置（删库重配可重置首装时间）— 保持原版行为。
- PDF/SVG/HTML 源自绘打印为高 DPI 光栅（pdfium/WebView2/resvg → GDI 位图），非源 PDFBox 矢量直送。
- HTML→PDF 由 WebView2 渲染，与原 Flying Saucer 的 XHTML 严格性/分页有差异。
- 主题精简（浅/深 + 少量内置主题，无外部 CSS 导入）。
- H2 JDBC URL 不支持；SQLite 数据库页无表/列注释。
- JavaFX DevTools 替换为诊断信息入口。
- 其余在实现中发现不可消除项逐项登记，经用户签收。
