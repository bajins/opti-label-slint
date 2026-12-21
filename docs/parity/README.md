# 差异与已知弱点清单（parity）

> 每项记录：编号、描述、来源、原因、用户签收状态。实现中发现不可消除项追加于此，并在 P6 由用户签收。

| # | 描述 | 原因/性质 | 状态 |
|---|---|---|---|
| P-01 | 删库重配可重置试用首装时间（`saveDbConfig` 写 now） | 保持源项目行为（用户决策 2026-12-21） | 已签收（用户决策） |
| P-02 | PDF/SVG/HTML 源的自绘打印改为打印 DPI 光栅（pdfium / resvg / WebView2 → GDI 位图），非源 PDFBox 矢量直送 | 平台渲染栈差异；视觉等价，DPI 可按需提高 | 待 P6 签收 |
| P-03 | HTML→PDF 由 WebView2 渲染（原 Flying Saucer/OpenHTMLtoPDF）：非良构 HTML 容忍度与分页可能不同 | 渲染引擎差异 | 待 P6 签收 |
| P-04 | 主题精简为浅/深 + 强调色 + 少量内置主题，无外部 CSS 导入 | 用户已确认的设计判定 | 已签收（设计） |
| P-05 | 不兼容 H2 JDBC URL 数据源 | DATABASE 只支持 SQLite/MySQL/PostgreSQL（用户决策） | 已签收（用户决策） |
| P-06 | 数据库查询页表/列备注为空或来自硬编码注释字典（SQLite 无 REMARKS） | 引擎差异 | 待 P6 签收 |
| P-07 | JavaFX DevTools 按钮替换为「诊断」信息入口 | 平台差异 | 待 P6 签收 |
| P-08 | ZBar 二维兜底（QR/SQCode）若 zbar crate 不可行则缺失 | 依赖评估后定 | 待评估 |
| P-09 | Excel 公式求值若 calamine 缓存值不足则部分公式不重算 | 库能力差异 | 待评估 |
| P-10 | 源 `LicenseActivationView` 首屏文案顺序等已知小怪癖按源保留 | 对齐原版 | 已签收（设计） |
| P-11 | 正则行终止符语义：Java 默认 `$` 匹配 CR/CRLF/NEL/U+2028 前且 `.` 不匹配这些字符；pcre2 0.2 默认 newline=LF（crate 仅暴露 ANYCRLF），`$`/`.` 对 CR、U+2028 等行为不同 | 正则引擎默认差异；P2 规则匹配前用 Java Golden 夹具核对，必要时经 pcre2-sys 设置 `PCRE2_NEWLINE_ANY` | 待 P2 评估（2026-12-21 Java 25 实测确认差异） |
| P-12 | 零宽正则全局替换的推进单位：Java 按 UTF-16 码元推进可拆开代理对；Rust `String` 无法表示孤立代理，按 Unicode 码点推进 | 语言字符串表示差异；仅影响非 BMP 文本上的零宽匹配替换 | 待 P6 签收 |
