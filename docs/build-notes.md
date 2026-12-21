# 构建笔记（Build Notes）

本文件记录 Opti-Label（Rust + Slint）构建环境的现状、依赖构建冒烟的实测结果与备选方案。
Task 18（重依赖构建冒烟）完成后将补全各 spike 的 PASS/FAIL 结论、所需 PATH/环境变量与替代方案。

## 1. 本机工具链现状

| 项目 | 现状 | 说明 |
| --- | --- | --- |
| Rust / Cargo | 1.100.1（MSVC 工具链，edition 2024） | `rustc 1.100.1`、`cargo 1.100.1` |
| MSVC | VS 18 Enterprise 工具链可用 | 链接器与 Windows SDK 就绪 |
| Perl | 可用（`/usr/bin/perl`） | OpenSSL vendored 构建所需 |
| CMake | **系统未安装** | 使用便携版 `%TEMP%/optilabel-tools/cmake` |
| NASM | **系统未安装** | 使用便携版 `%TEMP%/optilabel-tools/nasm` |
| WebView2 Runtime | 159 已安装 | HTML→PDF 打印依赖系统运行时 |
| BarTender / CodeSoft | **本机未安装** | COM 自动化相关测试需 env-gate 或在目标机验证 |
| 实体标签打印机 | **本机无** | 仅有 Microsoft Print to PDF / OneNote / WPS PDF 虚拟打印机 |
| Cargo 镜像 | rsproxy-sparse（`~/.cargo/config.toml`） | registry 走 `sparse+https://rsproxy.cn/index/` |

## 2. 便携工具目录（cmake / nasm）

`scripts/bootstrap-tools.sh` 负责在缺少时从官方/GitHub Releases 下载便携 Windows x64 版本并解压到 `%TEMP%/optilabel-tools`：

- `%TEMP%/optilabel-tools/cmake/bin/cmake.exe`（CMake 3.31.6，来自 Kitware/CMake GitHub Releases）
- `%TEMP%/optilabel-tools/nasm/nasm.exe`（NASM 2.16.03，来自 nasm.us releasebuilds）

脚本仅准备目录并打印用法，**不修改系统 PATH**；在构建命令前临时导出：

```bash
export PATH="$TEMP/optilabel-tools/cmake/bin:$TEMP/optilabel-tools/nasm:$PATH"
```

Git Bash 下 `$TEMP` 为 Windows 反斜杠路径，需改用 POSIX 形式（脚本输出中会给出对应路径）。解压优先使用 `unzip`，本机 Git Bash 无 `unzip` 时自动回退到 PowerShell `Expand-Archive`。

## 3. 依赖构建冒烟结果（Task 18 填充）

### 3.1 ocr-rs

> 状态：待 Task 18 冒烟（`spikes/ocr-rs-smoke`，依赖 `ocr-rs = "2.4.1"`）。

- 是否需要 cmake / bindgen（libclang）：
- MNN prebuilt 下载与离线缓存位置：
- 结果（PASS/FAIL）与备选方案（`mnn-dynamic` / 预编译产物）：

### 3.2 office-smoke（pdfium-render / resvg）

> 状态：待 Task 18 冒烟（`spikes/office-smoke`）。

- pdfium 动态库获取方式（`data/pdfium/` 或程序目录）与体积：
- 结果（PASS/FAIL）与备注：

### 3.3 win-smoke（windows 0.62 + webview2-com 0.39 + 托盘/对话框）

> 状态：待 Task 18 冒烟（`spikes/win-smoke`）。

- `cargo check` 与 `cargo tree -d`（windows 多版本冲突检查）结果：
- 结果（PASS/FAIL）与备注：

### 3.4 oneocr vendor

> 状态：待 Task 18 执行（`git clone --depth 1 https://github.com/wangfu91/oneocr-rs vendor/oneocr-rs`，仅保留源码）。

- 需补丁点：
  - `OcrEngine::new` 接受 dll / onemodel 绝对路径（或按变体目录）
  - `ImageInput` 支持 RGBA 输入
  - `max_recognition_line_count = 1000` 配置
  - SNIPPINGTOOL / PHOTOS 双变体可共存
- 结果（PASS/FAIL）与备注：

### 3.5 SQLCipher（rusqlite + vendored OpenSSL）

> 状态：Task 9 实测通过（2026-12-21）。

- 构建所需 PATH（便携 cmake/nasm + perl）与环境变量：
  - `PATH` 前置 `%TEMP%/optilabel-tools/cmake/bin` 与 `%TEMP%/optilabel-tools/nasm`（Git Bash 下等价于 `/tmp/optilabel-tools/cmake/bin`、`/tmp/optilabel-tools/nasm`）；nasm 供 OpenSSL 汇编例程使用。
  - **Perl 必须是原生 Windows 实现**：Git for Windows 自带 Perl 缺少 `Locale::Maketext::Simple`、`ExtUtils::MakeMaker`；MSYS2/Cygwin Perl 因不产出 Windows 风格路径被 OpenSSL `Configure` 拒绝。实测使用便携版 Strawberry Perl 5.42.3.2（解压至 `%TEMP%/optilabel-tools/strawberry`），通过 `PERL` 环境变量指定可执行文件（如 `.../strawberry/perl/bin/perl.exe`）；openssl-src 也接受 `OPENSSL_SRC_PERL`。
  - 实测版本：rusqlite 0.43.0、libsqlite3-sys 0.40.0、sqlcipher-src 420.0.0（SQLCipher 4.20.0 / SQLite 3.54.1）、openssl-src 400.1.0（OpenSSL 4.1.0）、r2d2 0.8.10、r2d2_sqlite 0.38.0。
- 结果（PASS/FAIL）与备选方案（应用层加密 + 普通 SQLite，需重新评审）：**PASS**。首次完整编译约 8–10 分钟；`cargo test -p ol-core db:: --lib` 6 项通过；`cargo clippy --workspace --all-targets -- -D warnings` 通过。
- 依赖差异提示：r2d2_sqlite 0.38 已移除 `with_customizer`，可用 `SqliteConnectionManager::with_init` 或 `r2d2::Builder::connection_customizer`；r2d2 0.8.10 的 `Error` 是不可构造的不透明结构体，连接初始化应实现 `CustomizeConnection<_, rusqlite::Error>`。

## 4. 环境变量与 PATH 汇总

| 变量 | 用途 | 取值 |
| --- | --- | --- |
| `PATH`（前置） | 便携 cmake / nasm | `$TEMP/optilabel-tools/cmake/bin:$TEMP/optilabel-tools/nasm:$PATH` |
| `PERL` | openssl-src 调用的 Perl | 原生 Windows Strawberry Perl 可执行文件（路径见 SQLCipher 构建小结） |
| `LIBCLANG_PATH` | bindgen（ocr-rs） | 待 Task 18 确认 |
| 其他 | 待 Task 18 补充 | |

## 5. 备选方案汇总

- ocr-rs 构建失败：`mnn-dynamic` 特性或预编译产物。
- SQLCipher vendored OpenSSL 构建失败：应用层加密 + 普通 SQLite（需重新评审；不使用 libsql，其 encryption 非 SQLCipher 兼容）。
- OneOCR 上游 API 不足：workspace vendor patched oneocr-rs；若仍不满足，自写 FFI 封装。
