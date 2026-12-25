# 条码位图 Rust 自建基线

本目录保存 `barcode::render_barcode` 的 PNG 像素基线，全部由 Rust 测试二进制生成
（`OL_PRINT_UPDATE_BARCODE_GOLDEN=1 cargo test -p ol-print --test barcode_image_golden`），
**不是 Java/AWT 像素对齐 Golden**。Java Golden 只固化纯逻辑（校验位/文字分段、JS 表达式、
字体 hmtx、ZXing 编码矩阵，见 `../render/`）；像素基线按设计口径「版式等价 + 自建 Golden」
由 Rust 固化，同机同依赖版本 0 容差。

## 目录结构

| 路径 | 内容 |
| --- | --- |
| `*.png` | 15 个渲染用例的 RGBA PNG 基线（白底、黑条、文字带为白色） |
| `MANIFEST.sha256` | 每个 PNG 文件字节的 SHA256（小写十六进制），行格式 `<sha256>  <name>.png`，按整行字符串（SHA256 在前）排序、LF 换行 |

仓库根 `.gitattributes` 将本目录标记为 `-text`，防止 Git 换行转换破坏字节基线。

## 生成环境

生成日期：2026-12-25。基线绑定以下版本；升级依赖或改变渲染逻辑后必须重新生成并复核差异：

| 组件 | 版本 |
| --- | --- |
| rustc / cargo | 1.101.0 |
| `rxing`（矩阵/一维编码与回读解码） | 0.9.4 |
| `barcoders`（BOOKLAND 的 EAN-13 位串） | 2.0.0 |
| `image`（RGBA 位图与 PNG 编码） | 0.25.10 |

字体：基线用例**不使用字体**——`render_barcode` 不把字形写入位图（文字带仅留白，
字形由光栅/PDF 后端按 `text_segments` 矢量绘制），PNG 内容与字体文件无关；
`code128_text_band` 用例只验证文字带高度/位置，码文字宽在空字体注册表下为 0。
字体相关度量由 Task 2/3 的 Java Golden 和单元测试覆盖。

## 用例

| 文件 | 码制 | 内容 | 目标宽×高 | 文字带 | 旋转 |
| --- | --- | --- | --- | --- | --- |
| `qr_code_hello.png` | QR_CODE | `HELLO` | 120×120 | 0 | 0 |
| `data_matrix_abc123.png` | DATA_MATRIX | `ABC123` | 120×120 | 0 | 0 |
| `aztec_hello.png` | AZTEC | `HELLO` | 120×120 | 0 | 0 |
| `pdf417_hello.png` | PDF_417 | `HELLO` | 240×120 | 0 | 0 |
| `code128_abc123.png` | CODE_128 | `ABC-123` | 200×60 | 0 | 0 |
| `ean13_6901234567892.png` | EAN_13 | `6901234567892` | 200×60 | 0 | 0 |
| `code39_hello39.png` | CODE_39 | `HELLO-39` | 200×60 | 0 | 0 |
| `postnet_12345.png` | POSTNET | `12345` | 160×40 | 0 | 0 |
| `msi_1234.png` | MSI/Plessey | `1234` | 160×40 | 0 | 0 |
| `royal_mail_hello.png` | Royal Mail Customer Barcode | `HELLO` | 160×40 | 0 | 0 |
| `code128_text_band.png` | CODE_128 | `123456` | 200×80 | 12 px | 0 |
| `code128_rot90.png` | CODE_128 | `ABC-123` | 200×60 | 0 | 90 |
| `code39_extended_code39.png` | CODE_39 Extended | `CODE39` | 206×40 | 0 | 0 |
| `standard_2of5_123.png` | Standard 2 of 5 | `123` | 126×40 | 0 | 0 |
| `postnet_12340_check10.png` | POSTNET | `12340`（校验和 10） | 160×40 | 0 | 0 |

`barcode_image_golden` 同时断言矩阵码（QR/DataMatrix/Aztec/PDF417）与一维码
（CODE_128/39/93、CODE_39 Extended、ITF、Codabar、EAN-8/13、UPC-A/E、CODE_128A/B/C、
BOOKLAND）经 rxing 解码回原文，保证位图可被真实扫码器读取。Standard 2 of 5 无 rxing
解码器，改以模块级渲染 Golden（目标宽=模块数时逐像素比对 Java 实测位串）锁定。

## 相关差异登记

位图几何与库替代差异见 `docs/parity/README.md` 的 P-108（编码库/校验位降级）、
P-109（位图几何与四态条比例，自建基线）与 P-110（码文字由后端矢量绘制）。
