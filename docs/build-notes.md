# 构建笔记（Build Notes）

本文件记录 Opti-Label（Rust + Slint）构建环境的现状、依赖构建冒烟的实测结果与备选方案。
Task 18（重依赖构建冒烟）已于 2026-12-21 完成，各 spike 的 PASS/FAIL、所需 PATH/环境变量与替代方案见下文各节。

## 1. 本机工具链现状

| 项目 | 现状 | 说明 |
| --- | --- | --- |
| Rust / Cargo | 1.101.0（MSVC 工具链，edition 2024） | `rustc 1.101.0`、`cargo 1.101.0`（2026-12-25 复核） |
| MSVC | VS 18 Enterprise 工具链可用 | 链接器与 Windows SDK 就绪；`cl.exe` 可供 cc/cmake 使用 |
| Perl | **系统 Perl 不适用** | 需便携版 Strawberry Perl 5.42.3.2（`%TEMP%/optilabel-tools/strawberry`），通过 `PERL` 环境变量指定；Git for Windows Perl 缺模块、MSYS2 Perl 不产出 Windows 路径 |
| CMake | **系统未安装** | 使用便携版 `%TEMP%/optilabel-tools/cmake`（3.31.6） |
| NASM | **系统未安装** | 使用便携版 `%TEMP%/optilabel-tools/nasm`（2.16.03） |
| libclang / LLVM | **已通过 pip 独立安装** | `%TEMP%/optilabel-tools/libclang`（PyPI `libclang==18.1.1`），`LIBCLANG_PATH=%TEMP%/optilabel-tools/libclang/clang/native`；`scripts/bootstrap-tools.sh` 幂等准备 |
| WebView2 Runtime | 159 已安装 | HTML→PDF 打印依赖系统运行时 |
| BarTender / CodeSoft | **本机未安装** | COM 自动化相关测试需 env-gate 或在目标机验证 |
| 实体标签打印机 | **本机无** | 仅有 Microsoft Print to PDF / OneNote / WPS PDF 虚拟打印机 |
| Cargo 镜像 | rsproxy-sparse（`~/.cargo/config.toml`） | registry 走 `sparse+https://rsproxy.cn/index/` |

## 2. 便携工具目录（cmake / nasm / Strawberry Perl / libclang）

`scripts/bootstrap-tools.sh` 负责在缺少时从官方/GitHub Releases 下载便携 Windows x64 版本并解压到 `%TEMP%/optilabel-tools`：

- `%TEMP%/optilabel-tools/cmake/bin/cmake.exe`（CMake 3.31.6，来自 Kitware/CMake GitHub Releases）
- `%TEMP%/optilabel-tools/nasm/nasm.exe`（NASM 2.16.03，来自 nasm.us releasebuilds）
- `%TEMP%/optilabel-tools/strawberry/perl/bin/perl.exe`（Strawberry Perl 5.42.3.2 portable，来自 StrawberryPerl/Perl-Dist-Strawberry Releases，压缩包约 291 MB）
- `%TEMP%/optilabel-tools/libclang/clang/native/libclang.dll`（PyPI `libclang==18.1.1`，供 ocr-rs 的 bindgen 使用）

三个压缩包下载后先按脚本内置的固定 SHA256 校验再解压；校验不匹配或计算失败时，脚本清理对应暂存目录（不触碰已安装工具）并以非零退出：

| 压缩包 | 版本 | SHA256 |
| --- | --- | --- |
| `cmake-3.31.6-windows-x86_64.zip` | 3.31.6 | `d163cd3ab4959b0a53fa8988f2ddbd2e6c501658201e6a154386bad9dbe4f836` |
| `nasm-2.16.03-win64.zip` | 2.16.03 | `3ee4782247bcb874378d02f7eab4e294a84d3d15f3f6ee2de2f47a46aa7226e6` |
| `strawberry-perl-5.42.3.2-64bit-portable.zip` | 5.42.3.2 | `102f1c85d0b12e3e03931e07bf755a12d556726fac2f1a5f18f64f09f74f1cca` |

升级任一工具版本时，必须同步更新 `scripts/bootstrap-tools.sh` 的下载 URL、`CMAKE_SHA256` / `NASM_SHA256` / `STRAWBERRY_SHA256` 常量以及上表哈希；新哈希应优先取自官方发布校验文件或 GitHub Release 资产摘要，若官方未提供校验文件，则对官方 URL 下载的压缩包实测 `sha256sum` 固化，并校验压缩包可解压及版本正确。当前 CMake 哈希与官方 `cmake-3.31.6-SHA-256.txt` 一致，Strawberry Perl 哈希与 GitHub Release 资产 sha256 摘要一致；NASM 官方发布目录未提供校验文件，当前哈希由官方 URL 下载包实测得到（已解压确认 `nasm.exe -v` 为 2.16.03）。

三个工具均幂等准备，已存在可执行文件时跳过下载。libclang 同样幂等：已存在 `libclang/clang/native/libclang.dll` 时跳过，否则按固定版本安装到独立目录（不污染系统 Python 环境）：

```bash
python -m pip install --disable-pip-version-check --no-warn-script-location \
  --target "$TEMP/optilabel-tools/libclang" libclang==18.1.1
export LIBCLANG_PATH="$TEMP/optilabel-tools/libclang/clang/native"
```

脚本仅准备目录并打印用法，**不修改系统 PATH**；在构建命令前临时导出：

```bash
export PATH="$TEMP/optilabel-tools/cmake/bin:$TEMP/optilabel-tools/nasm:$PATH"
export PERL="$TEMP/optilabel-tools/strawberry/perl/bin/perl.exe"
export LIBCLANG_PATH="$TEMP/optilabel-tools/libclang/clang/native"
```

Git Bash 下 `$TEMP` 为 Windows 反斜杠路径，需改用 POSIX 形式（脚本输出中会给出对应路径）。解压优先使用 `unzip`，本机 Git Bash 无 `unzip` 时自动回退到 PowerShell `Expand-Archive`；Strawberry Perl 压缩包若含单层顶级目录会自动展平。

## 3. 依赖构建冒烟结果（Task 18，2026-12-21）

### 3.1 ocr-rs

> 状态：**Task 18 FAIL（bindgen 缺 libclang）→ Task 7 已修复并验证**；工程 `spikes/ocr-rs-smoke` 与 `crates/ol-ocr`，依赖 `ocr-rs = "2.4.1"`。

- 修复方式：按 `scripts/bootstrap-tools.sh` 安装 PyPI `libclang==18.1.1`，设置 `LIBCLANG_PATH=%TEMP%/optilabel-tools/libclang/clang/native`。Task 7 实测 `cargo test -p ol-ocr`（含 MNN 预编译包下载与 bindgen 绑定生成）通过；rxing 扫描器与 Paddle 引擎池均可编译运行。
- 原始失败结果：`cargo check` 在编译阶段失败，MNN 预编译包下载与 C++ wrapper 编译均已完成，最后卡在 bindgen 生成 Rust 绑定。
- 确切错误：

  ```text
  thread 'main' panicked at ...\bindgen-0.69.5\lib.rs:622:31:
  Unable to find libclang: "couldn't find any valid shared libraries matching: ['clang.dll', 'libclang.dll'], set the `LIBCLANG_PATH` environment variable to a path where one of these files can be found (invalid: [])"
  ```

- MNN prebuilt：自动从 `https://github.com/zibo-chen/MNN-Prebuilds/releases/download/dev/mnn-dev-windows-x86_64.zip` 下载；压缩包约 12 MB，解压后约 114 MB。缓存优先级：先查 crate 源目录下的 `3rd_party/prebuilt/mnn-dev-windows-x86_64`（需含 `lib/` 与 `include/`，**首选的离线/vendored 路径**，上游不会自动创建），再查 `target/debug/build/ocr-rs/<hash>/out/prebuilt/mnn-dev-windows-x86_64`（按构建哈希隔离，仅复用同一构建目录）。默认 prebuilt 模式**不需要 cmake**，C++ wrapper 由 `cc` 调用 MSVC `cl.exe` 编译；`build-mnn-from-source` 特性才使用 cmake。上游把 `dev` 标签写死在 `build.rs`，不适合直接作为可复现构建依据。
- libclang：Task 18 时系统级未安装。bindgen 被上游 `build.rs` 无条件调用，`mnn-dynamic` 特性**不能避开** libclang（它只改变 MNN 链接方式，且还需 `MNN_LIB_DIR`）。Task 7 改用 pip 独立安装（见第 2 节），无需系统级 LLVM。
- 备选方案：
  1. 便携 LLVM 解压到 `%TEMP%/optilabel-tools/llvm`，设置 `LIBCLANG_PATH=%TEMP%/optilabel-tools/llvm/bin`（bindgen 错误信息明确指向该变量，**预期可修复**，无需系统级安装）；
  2. 给 vendor 版 `build.rs` 打补丁跳过 bindgen、提交生成的 `bindings.rs`（升级 MNN 头文件时需重新生成）；
  3. 使用预编译 OCR 产物（`mnn-dynamic` 仍需 libclang，不作为替代）。

### 3.2 office-smoke（pdfium-render / resvg）

> 状态：**PASS**；工程 `spikes/office-smoke`。

- 依赖：`pdfium-render = "0.9.8"`（默认特性 `pdfium_latest` / `image_latest` / `thread_safe`，即绑定 pdfium 8179、image 0.25）、`resvg = "0.51.0"`。
- 结果：`cargo check` 通过（约 18 秒），**编译期不需要 pdfium 动态库**；默认特性不启用静态链接，`bindings` 特性才会引入 bindgen/libclang。resvg 为纯 Rust 实现（tiny-skia/harfrust 等），无本地库依赖。
- pdfium 动态库获取方式（运行时）：从 `bblanchon/pdfium-binaries` 下载匹配版本 `chromium/8179` 的 `pdfium-win-x64.tgz`（4,046,589 B），解压得到 `bin/pdfium.dll`（7,849,984 B，整包解压约 13 MB）。建议放到 `data/pdfium/`（已被 `.gitignore` 忽略）或程序目录；通过 `Pdfium::bind_to_library(Pdfium::pdfium_platform_library_name_at_path("data/pdfium/"))` 绑定，再 `Pdfium::new(bindings)`。最新 `chromium/8218` 也可用（压缩包 4,178,921 B，dll 7,904,768 B），但首选与 `pdfium_latest` 对应的 8179。

### 3.3 win-smoke（windows 0.62 + webview2-com 0.39 + 托盘/对话框）

> 状态：**PASS**；工程 `spikes/win-smoke`。

- 依赖：`windows = "0.62"`、`webview2-com = "0.39"`、`tray-icon = "0.28"`、`muda = "0.22"`、`rfd = "0.18"`。
- `cargo check` 通过（约 11 秒）；解析版本：windows 0.62.2、webview2-com 0.39.1、webview2-com-sys 0.39.1、tray-icon 0.28.0、muda 0.22.3、rfd 0.18.0。
- 注：本 spike 记录为 2026-12-21 时点；2026-12-25 起 workspace 已删除 `muda` 直接依赖，`muda` 仅作为 slint/tray-icon 的传递依赖保留（见 3.8）。
- `cargo tree -d --target all`（跨全部目标平台解析）：共 5 组重复——`libloading 0.8.9/0.9.1`、`miniz_oxide 0.8.9/0.9.1`、`syn 2.0.119/3.0.10`、`windows-link 0.2.1/0.101.0`、`windows-sys 0.61.2/0.101.0`。这些重复只在跨全部目标解析时出现：`libloading` 与 `miniz_oxide` 的两个版本均来自非 Windows 平台依赖（rfd/tray-icon 的 Wayland/GTK 链路），Windows 下不编译；`windows-link`/`windows-sys` 在 Windows 下分别只用 0.2.1/0.61.2，另一版本（0.101.0）仅由非 Windows 依赖引入。`syn` 两组来自 proc-macro 生态（webview2-com-macros 与 thiserror-impl），各自编译、无 ABI 冲突。
- 默认 `cargo tree -d`（仅当前 Windows 目标）只显示 `syn` 两组，因为其余重复项在 Windows 目标下不可达；这不改变 PASS 结论。
- `windows`、`webview2-com`、`windows-core` 在 Cargo.lock 中各只有 1 个版本（windows 0.62.2、webview2-com 0.39.1），**无多版本冲突**。
- 备注：主应用并未依赖 `webview2-com`；本 spike 是 `windows 0.62` + `webview2-com 0.39` 组合的唯一验证。

### 3.4 oneocr vendor

> 状态：**PASS（vendor 完成）**；源码位于 `vendor/oneocr-rs`，说明见 `spikes/oneocr/README.md`。

- 来源与方式：`git clone --depth 1 https://github.com/wangfu91/oneocr-rs vendor/oneocr-rs` 实测成功；上游默认分支为 `master`，以提交 `d1b3579efbf22f4c2f10f9a94f22487bd9e7d2f3`（master HEAD）为锚点，crate 版本 0.3.2，MIT。已删除 `.git` 与 `target/`，作为普通源码纳入版本控制（非 submodule）。
- 需补丁点（P2 实施）：
  - `OcrEngine::new` 接受 dll / onemodel 绝对路径（或按变体目录）：现状 `src/ffi.rs` 以 `link!("oneocr.dll" "system")` 导入，`src/ocr_engine.rs` 的 `get_model_path()` 固定取 `current_exe().parent()/oneocr.onemodel`；需改为动态加载或按变体改名 DLL。
  - `ImageInput` 支持 RGBA 输入：`ImageInput::Buffer(ImageBuffer<Rgba<u8>, Vec<u8>>)` 已具备，剪贴板 BGRA 数据需在调用前转换。
  - `max_recognition_line_count = 1000` 配置：`OcrOptions` 默认 100、上限 1000，创建引擎时显式传入。
  - SNIPPINGTOOL / PHOTOS 双变体可共存：Windows 加载器按完整路径区分模块，不同路径的同名 `oneocr.dll` 可以共存；真正的障碍是现状以裸 DLL 名 `link!("oneocr.dll" "system")` 导入，只会解析到搜索顺序中的单一模块。需改为 `LoadLibraryExW` 按完整路径加载，并为每个变体维护独立模型与 pipeline。

### 3.5 SQLCipher（rusqlite + vendored OpenSSL）

> 状态：Task 9 实测通过（2026-12-21）。

- 构建所需 PATH（便携 cmake/nasm + perl）与环境变量：
  - `PATH` 前置 `%TEMP%/optilabel-tools/cmake/bin` 与 `%TEMP%/optilabel-tools/nasm`（Git Bash 下等价于 `/tmp/optilabel-tools/cmake/bin`、`/tmp/optilabel-tools/nasm`）；nasm 供 OpenSSL 汇编例程使用。
  - **Perl 必须是原生 Windows 实现**：Git for Windows 自带 Perl 缺少 `Locale::Maketext::Simple`、`ExtUtils::MakeMaker`；MSYS2/Cygwin Perl 因不产出 Windows 风格路径被 OpenSSL `Configure` 拒绝。实测使用便携版 Strawberry Perl 5.42.3.2（解压至 `%TEMP%/optilabel-tools/strawberry`），通过 `PERL` 环境变量指定可执行文件（如 `.../strawberry/perl/bin/perl.exe`）；openssl-src 也接受 `OPENSSL_SRC_PERL`。
  - 实测版本：rusqlite 0.43.0、libsqlite3-sys 0.40.0、sqlcipher-src 420.0.0（SQLCipher 4.20.0 / SQLite 3.54.1）、openssl-src 400.1.0（OpenSSL 4.1.0）、r2d2 0.8.10、r2d2_sqlite 0.38.0。
- 结果（PASS/FAIL）与备选方案（应用层加密 + 普通 SQLite，需重新评审）：**PASS**。首次完整编译约 8–10 分钟；`cargo test -p ol-core db:: --lib` 6 项通过；`cargo clippy --workspace --all-targets -- -D warnings` 通过。
- 依赖差异提示：r2d2_sqlite 0.38 已移除 `with_customizer`，可用 `SqliteConnectionManager::with_init` 或 `r2d2::Builder::connection_customizer`；r2d2 0.8.10 的 `Error` 是不可构造的不透明结构体，连接初始化应实现 `CustomizeConnection<_, rusqlite::Error>`。

### 3.6 P2 OCR 最终构建与真实引擎验证（2026-12-21）

> 状态：**PASS**。以下命令均在仓库根执行，统一前置：

```bash
export PATH="$TEMP/optilabel-tools/cmake/bin:$TEMP/optilabel-tools/nasm:$PATH"
export PERL="$TEMP/optilabel-tools/strawberry/perl/bin/perl.exe"
export LIBCLANG_PATH="$TEMP/optilabel-tools/libclang/clang/native"
```

- `cargo fmt --all -- --check`：通过。
- `cargo clippy --workspace --all-targets -- -D warnings`：通过（exit 0）。
- `cargo test --workspace`：全部通过（0 failed）。P2 结果：ol-core 323 + 集成 3、ol-ocr 52 + 条码 2 + 管线 3 + 端到端 5（`ocr_e2e_flow`）、ol-server 1 + REST 契约 15 + REST/WS 全链路 1（`ocr_ws_flow`）、ol-app 191；真实引擎 4 项默认 ignored。
- `cargo check -p ol-ocr`：通过（含 ocr-rs bindgen/MNN 与 OneOCR vendor 编译链，约 3.7s 增量）。
- `cargo build -p ol-app`：通过（首次约 2m17s）；`cargo check --manifest-path vendor/oneocr-rs/Cargo.toml`：通过。
- 启动冒烟：在 `%TEMP%/ol-app-smoke-*` 独立工作目录启动 `target/debug/ol-app.exe`，5 秒后进程存活、窗口标题 `图码通`、`Responding=True`；强制结束并确认无残留 `ol-app` 进程；临时目录与生成物已清理，不触碰仓库 `data/`。

**真实 PaddleOCR / OneOCR 冒烟（`#[ignore]`，2026-12-21 本机实跑）**

```bash
OL_PADDLE_MODEL_DIR="E:/projects/opti-label/data/paddleocr/models" \
OL_ONEOCR_DIR="E:/projects/opti-label/data" \
OL_OCR_TEST_IMAGE="E:/projects/opti-label/src/test/resources/images/1.jpg" \
cargo test -p ol-ocr --test real_engine_flow -- --ignored --nocapture
```

结果：4 passed / 0 failed（32.67s）——PaddlePool 识别源图 9 行；OneOCR（SnippingTool）识别 30 行；真实 Paddle 与真实 OneOCR 各跑通「真实引擎 + 临时 SQLCipher 库 + 真实模板/供应商/物料服务 + `OcrPipeline`」端到端匹配并落 SUCCESS 日志/事件。源项目模型、图片与 OneOCR 三件套仅读取；默认与源项目内 OneOCR 路径在只读校验三件套齐全后直接加载（分发包命中时 `find_native_dir` 不会触发 Appx 复制），仅显式指向其他可写目录才允许 Appx 回退复制。真实引擎冒烟覆盖管线 → SQLCipher 落库 → 事件与图片服务回读；REST `/api/ocr/latest` 与 WS 推送由 `crates/ol-server/tests/ocr_ws_flow.rs` 以真实 TCP/WS + 真实服务覆盖（引擎为 fixture）。无资源且未显式配置时打印跳过原因；显式配置但资源无法解析直接失败（P-52）。

**OneOCR 双变体共存证据（2026-12-21）**

2026-12-21 以 `OL_ONEOCR_DATA_DIR="E:/projects/opti-label/data"` 运行 `cargo test -p ol-ocr --lib engine::oneocr::tests::should_load_oneocr_dll_and_model_from_absolute_variant_dir -- --ignored --nocapture`，1 passed（5.36s）：SnippingTool 引擎存活时加载 `data/oneocr/Photos` 变体并识别白图/真实图 30 行；打包目录快路径不复制文件、不写源项目。

**rxing / ocr-rs / OneOCR vendor 依赖要点**

- `rxing = "=0.9.4"` 关闭默认特性：不启用其默认 `image`（避免 `image 0.25.8` 与工作区 `0.25.10` 冲突），按需启用 `decoders/encoders/multi_barcode_readers/qrcode/datamatrix/aztec/pdf417/maxicode/oned` 与 `encoding_rs`（rxing 要求字符集转换特性之一）；通过自定义 `Luma8LuminanceSource` 输入灰度图，QR/DataMatrix 整图未命中时走重叠瓦片网格兜底。
- `ocr-rs = "=2.4.1"` 默认 MNN prebuilt + bindgen：`LIBCLANG_PATH` 指向 `%TEMP%/optilabel-tools/libclang/clang/native`（PyPI `libclang==18.1.1`，由 `scripts/bootstrap-tools.sh` 幂等准备）；模型固定 `{data_dir}/paddleocr/models`（det/rec/keys + `PP-LCNet_x1_0_doc_ori.mnn`），档位池 3 实例、切档整池重建。
- `vendor/oneocr-rs` 补丁摘要：`ffi.rs` 改为 `LoadLibraryExW` 按完整路径加载（`LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32`），`OcrEngine::new_at(native_dir, options)` 支持 SnippingTool/Photos 双变体目录共存；`ImageInput::Buffer` 接受 RGBA（调用前 alpha 置不透明）；`max_recognition_line_count=1000`、`include_word_level_details=true` 由 `ol-ocr` 引擎池显式传入。

**最终修复波次验证（F1–F9，2026-12-23）**

- `cargo fmt --all -- --check`：通过。
- `cargo clippy --workspace --all-targets -- -D warnings`：通过。
- `cargo test --workspace`：603 passed / 0 failed；ol-app 194、ol-core 325 + 集成 3、ol-ocr 54 + 条码 2 + 管线 3 + 端到端 5、ol-server 1 + REST 契约 15 + REST/WS 全链路 1；ignored 8（含真实引擎 4）。
- `cargo build -p ol-app`：通过。
- 本波次唯一提交：`fix(p2): address final whole-branch review findings`（提交号以仓库历史为准，完整修复报告见 SDD 工作区）。

### 3.7 P3a 打印指令域 Golden 与验收（2026-12-24）

> 状态：**PASS**。Golden 全部由源 Java 项目（JDK 25.0.5.1）编译产物实测生成，
> 夹具来源与 SHA256 固化见 `crates/ol-core/tests/fixtures/print/README.md`。

**生成环境与可复现性**

| 项目 | 取值 |
| --- | --- |
| JDK | `javac 25.0.5.1` / `java 25.0.5.1`（LTS） |
| 源应用类 | 源项目 `target\classes`（695 个文件）；树哈希 `5a13567c52e60415c64baa9985749987a1335def7928f873aa81edf9ae666e9f` |
| 源 fat jar | `opti-label-1.0.0-shaded.jar`（220,500,004 B）；SHA256 `aef88bef77b9699b1f84b5be62acc3d9621cf02f29420cb738eaa98149225bcf` |
| 依赖 | fat jar `BOOT-INF/lib` 的 137 个 jar 平铺到 `%TEMP%`；集合由 fat jar SHA256 唯一确定 |
| 脚本 | `scripts/gen-p3a-goldens.ps1`（Windows PowerShell 5.1 兼容，UTF-8 BOM） |
| 生成器 | `tools/java-golden/PrintGoldenGen.java`（默认包，UTF-8 无 BOM） |

`-Verify` 模式在 `%TEMP%\ol-p3a-golden-<pid>` 复制 cases 后运行两次 Java 生成器，
比较两棵输出树 SHA256（确定性）、与仓库 `golden/` 和 `MANIFEST.sha256` 逐文件比对，
并断言派生 JSON/YAML 用例可复现；脚本前后各执行一次源项目
`git status --porcelain` 并断言一致（源项目只读）。本机执行命令（不使用
`-ExecutionPolicy Bypass`）：

```powershell
powershell -NoProfile -Command "$env:PATH='C:\Windows\System32;C:\Windows;C:\Program Files\Git\cmd;C:\Program Files\Common Files\Oracle\Java\javapath;' + $env:PATH; & 'E:\projects\opti-label-slint\scripts\gen-p3a-goldens.ps1' -Verify"
```

结果：`PrintGoldenGen 完成: math=54 model=10 decode-xml=8 decode-json=12 decode-yaml=11 binding=20 instruction=68 dispatch=7 validate=11`，
`生成 golden 文件数: 201`，`VERIFY PASS`，`源项目 git status 前后一致`（7.1s）。
源项目工作区在验收前后均为既有 ` M pom.xml`，内容未变化。

**测试覆盖与验收结果**

以下命令均在仓库根执行，统一前置：

```bash
export PATH="$TEMP/optilabel-tools/cmake/bin:$TEMP/optilabel-tools/nasm:$PATH"
export PERL="$TEMP/optilabel-tools/strawberry/perl/bin/perl.exe"
export LIBCLANG_PATH="$TEMP/optilabel-tools/libclang/clang/native"
```

| 命令 | 结果 | 耗时（热缓存） |
| --- | --- | --- |
| `cargo fmt --all -- --check` | 通过 | 0.8s |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过 | 0.9s |
| `cargo test -p ol-core print`（库内过滤） | 104 passed / 0 failed / 1 ignored | 1.8s |
| `cargo test -p ol-core --test print_golden_manifest` | 4 passed | 0.4s |
| `cargo test -p ol-core --test print_model_golden` | 4 passed | 0.4s |
| `cargo test -p ol-core --test print_decode_golden` | 13 passed | 0.4s |
| `cargo test -p ol-core --test print_binding_golden` | 1 passed（20 用例） | 0.3s |
| `cargo test -p ol-core --test print_instruction_golden` | 8 passed（68 用例 × 4 语言） | 0.4s |
| `cargo test -p ol-core --test print_dispatch_golden` | 1 passed（7 用例） | 0.3s |
| `cargo test -p ol-core --test print_validate_golden` | 1 passed（11 用例） | 0.3s |
| `cargo test -p ol-core --test print_acceptance` | 5 passed（端到端汇总） | 0.4s |
| `cargo test -p ol-app winspool` | 3 passed / 1 ignored | 0.6s |
| `cargo test --workspace` | 748 passed / 0 failed / 9 ignored | 33.5s |
| `cargo build -p ol-app` | 通过 | 0.5s |

`print_acceptance.rs` 的 5 项端到端测试：代表性指令用例（`var_text_bind`、
`table_paging`、`multi_datas_pages`、`dates_and_sysparams`、`image_png`、
`ctx_landscape_variants`、`text_basic`）从用例 `panel` 经 `decode_json` 解码后由
`generate_by_kind` 四语言生成并逐字节比对 Golden；占位符分派帧与发送条件（空模板/空数据
不产生帧）及 `generator_zpl_raw` 显式 `json` 路径；代表性 `$P{}`/`$T{}` 绑定；
全部 11 个保存校验用例；源 `carr`/`seq_lpn` 夹具解码与 XML→JSON 往返一致性。

**真实打印机门控**

本机无实体打印机（系统仅有 `Microsoft Print to PDF`、`OneNote (Desktop)`、
`导出为WPS PDF` 三个虚拟打印机），真机 RAW 发送未执行：

- 替代证据 1：`cargo test -p ol-app winspool` 的 `should_list_printers_without_empty_names_or_duplicates`
  通过——真实调用 `EnumPrintersW` 枚举本机打印机并校验无空名/无重复。
- 替代证据 2：`should_wrap_raw_printer_backend` 以不存在的打印机验证错误路径与句柄释放
  （50 次调用无 panic、错误含打印机名与 Win32 错误码）；`should_reject_empty_printer_name_without_ffi`
  验证空名不进入 FFI。
- 门控项：`cargo test -p ol-app winspool -- --ignored --nocapture` 输出
  `跳过真实打印机发送：未设置 OL_TEST_PRINTER（本机无实体打印机）`，测试按跳过逻辑返回
  （1 passed / 0 ignored）；设置 `OL_TEST_PRINTER` 后即可执行 `^XA^XZ` 真机发送。
- 枚举命中门控：设置 `OL_WINSPOOL_EXPECT_PRINTER` 时断言枚举结果包含指定名称；本机未设置。

### 3.8 功能对齐修复（parity remediation，2026-12-25）

> 状态：**PASS**。对应 `docs/superpowers/plans/2026-12-25-parity-remediation-plan.md` Task 1–16；修复项与残差见 `docs/parity/README.md`。

**命令与结果（Task 16 复核）**

构建环境同 §2（`PATH`/`PERL`/`LIBCLANG_PATH`）；Rust 1.101.0 / cargo 1.101.0。

| 命令 | 结果 | 备注 |
| --- | --- | --- |
| `cargo fmt --all -- --check` | 通过（exit 0） | |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过（exit 0） | |
| `cargo test --workspace --no-fail-fast` | **781 passed / 0 failed / 9 ignored** | 24 个测试目标全部 ok；ignored 为真实 OCR/指纹/打印机/文档测试 |
| `cargo test -p ol-ocr --test real_engine_flow -- --ignored --nocapture` | **4 passed / 0 failed**（34.09s） | Paddle 识别 9 行、OneOCR 30 行；真实管线 + SQLCipher 落库 |

真实引擎命令与环境变量：

```bash
OL_PADDLE_MODEL_DIR="E:/projects/opti-label/data/paddleocr/models" \
OL_ONEOCR_DIR="E:/projects/opti-label/data" \
OL_OCR_TEST_IMAGE="E:/projects/opti-label/src/test/resources/images/1.jpg" \
cargo test -p ol-ocr --test real_engine_flow -- --ignored --nocapture
```

源项目资源仅只读（模型/图片/OneOCR 三件套）；真实打印机无硬件，仍按 §3.7 门控跳过。OCR 尚无独立 Java 差分夹具（P-90）；真实引擎测试覆盖命中模板、非空 OCR 文本、选定供应商、落库/事件/图片回读，但没有 Java 逐字段差分，不能据此宣称逐字段对齐。

**GUI 冒烟（本轮各任务实测，截图在 `%TEMP%`）**

- 启动异步与失败弹窗：加载页先显示、窗口响应；无 `.dbpass` 进入数据库配置页；构造迁移失败夹具后「启动失败」弹窗覆盖许可证页，关闭后回许可证页（Task 4）。
- 统一退出：启动页 `WM_CLOSE` 退出后无残留 `ol-app`，同目录再次启动正常（Task 5）。托盘「退出」与关闭确认「退出」共用同一 `exit_process` 入口，但受登录态/托盘点击限制未做自动化，建议人工验收时各执行一次。
- 登录/启动页：数据库名称与用户名输入框打开即聚焦；带前后空格用户名可登录；登出后用户名清空（Task 9）。
- 关闭/许可证弹窗：关闭行为三段说明；退出确认「退出」在左、「取消」在右，焦点在「取消」，焦点在「退出」时 Enter 仍取消；许可证错误提示在按钮之后（Task 10）。
- 启动页倒计时：许可证/登录页标题栏显示倒计时并每秒刷新，主界面 HeaderBar 不受影响；回拨场景先显示「试用期已过期」再判定回拨；数据库配置页无倒计时（Task 11）。

**依赖收敛与文档**

- 直接依赖删除 `muda`、`fs2`、`hex`、`uuid`；`fs2` 由标准库 `File::try_lock` 替代，`uuid`/`hex` 由本地小工具替代；`arboard` 关闭 `image-data`，`windows` 裁剪未使用特性。
- 传递依赖残留：`muda` 仍经 slint/tray-icon 引入；`uuid` 经 accesskit（slint 无障碍）与 r2d2_sqlite 无条件引入，非仅 Windows；`hex` 仍存在于非 Windows 的 zbus 路径。规格 06 的托盘表述已同步为「tray-icon + menu（`muda` 传递依赖）」。
- parity 台账新增 P-83～P-99（P-99 登记 OCR 识别日志审计人仍固定 `system`），修订 P-04/P-08/P-09/P-10/P-11/P-24/P-38/P-46/P-48/P-54/P-55/P-56/P-61/P-68/P-69/P-72；审计报告追加处置状态（见 `docs/reviews/2026-12-25-parity-audit.md`）。

### 3.9 Parity 残留收尾（2026-12-25）

> 状态：**P-99 PASS**。对应 `docs/superpowers/plans/2026-12-25-parity-residual-plan.md` Task 2。

- 变更：`AppContext` 新增 `ocr_actor`（`Arc<RwLock<String>>`，初始 `system`）；登录写入用户名，登出、授权到期与进程退出恢复 `system`。`OcrDependencies.actor` 改为提供者闭包，识别日志落库时读取当前审计人；未登录或锁中毒回退 `SYSTEM_ACTOR`。
- 红绿：新增 `should_use_dynamic_actor_for_ocr_log` 先以 E0425（测试装配辅助缺失）失败；实现后同一管线先后以 `alice`、`bob` 落库并通过。
- 验证命令与结果（构建环境同 §2）：`cargo test -p ol-ocr --lib should_use_dynamic_actor_for_ocr_log` 1 passed；`cargo fmt --all -- --check` 通过；`cargo clippy --workspace --all-targets -- -D warnings` 通过；`cargo test --workspace` **782 passed / 0 failed / 9 ignored**。

### 3.10 P-87 `@date` 使用识别时区（2026-12-25）

> 状态：**P-87 PASS**。对应 `docs/superpowers/plans/2026-12-25-parity-residual-plan.md` Task 3。

- 变更：`OcrDependencies.tz` 由固定 `JavaTz` 改为提供者闭包（`Arc<dyn Fn() -> JavaTz + Send + Sync>`）；`match_templates` 在调用模板打分前读取一次当前偏移，`escape`/epoch 换算使用该值；`build_ocr_services` 注入 `chrono::Local::now().offset().local_minus_utc()`，每次模板匹配读取系统当前偏移，跨夏令时或运行期修改系统时区后下一次识别即采用当前偏移。`JavaTz` 结构与日期换算实现不变，识别日志审计人逻辑不变；epoch 换算未按目标时间戳的系统时区规则（含目标日期 DST）应用，残差登记 P-100。
- 红绿：新增 `should_use_current_timezone_provider` 先以 E0425（`harness_with_providers` 装配辅助缺失）失败；实现后同一管线先后以 `+8h`、`-5h` 提供者值换算 epoch 秒 `1700000000`，分别得到 `2023-11-15 06:13`、`2023-11-14 17:13` 并通过。
- 验证命令与结果（构建环境同 §2）：`cargo test -p ol-ocr should_use_current_timezone_provider` 1 passed；`cargo fmt --all` 通过；`cargo clippy --workspace --all-targets -- -D warnings` 通过（exit 0）；`cargo test --workspace` **783 passed / 0 failed / 9 ignored**。

### 3.11 P3b 渲染/PDF/预览 Golden 与验收（2026-12-25）

> 状态：**PASS**。对应 `docs/superpowers/plans/2026-12-25-p3b-render-pdf-plan.md` Task 1–13；
> 差异台账见 `docs/parity/README.md` P-101～P-123，夹具说明见
> `crates/ol-print/tests/fixtures/render/README.md`。

**预览接口（Task 13）**

- `ol_print::preview::render_preview(panel, datas, ctx, fonts, content_to_pdf, dpi)`：
  `content_to_pdf=true` 走 LegacyPdf 分页（页面取归一化打印属性纸尺寸），false 走
  Graphics 分页（页面固定 A4 595×842pt）；只光栅化首页，空计划返回白底单页；
  Rust 对 `dpi<=0` 或非有限值回退 96（默认值同源 `PdfPreviewRenderer.DEFAULT_DPI`；
  源仅判断 `dpi>0`，+Infinity 会透传给 PDFBox，差异见 P-121③）。
- 预览不生成 PDF、不经过 PDFBox，直接复用与打印/PDF 后端相同的 `RenderPlan` 与
  tiny-skia 光栅后端；页面像素按 `round(pt×dpi/72)`，源 PDFBox 按 `floor`
  （60×40mm@96dpi：源 226×151，Rust 227×151），差异登记 P-121/P-122。
- `crates/ol-print/tests/render_acceptance.rs`（5 项）：Legacy 页面取打印属性尺寸、
  Graphics A4、首页选择与 plan 首页逐像素一致、确定性、`dpi<=0` 兜底、空数据占位、
  文本用例（缺 Arial 时打印 `SKIP` 跳过）；`preview.rs` 单测 3 项覆盖空计划白页、
  首屏截断（第二页大图不参与光栅化）与 NaN DPI 回退。

**Java Golden（137 个，源项目只读）**

| 项目 | 取值 |
| --- | --- |
| JDK | `javac 25.0.5.1` / `java 25.0.5.1`（LTS） |
| 源应用类 | 源项目 `target\classes`（695 个文件）；树哈希 `5a13567c52e60415c64baa9985749987a1335def7928f873aa81edf9ae666e9f` |
| 源 fat jar | `opti-label-1.0.0-shaded.jar`（220,500,004 B）；SHA256 `aef88bef77b9699b1f84b5be62acc3d9621cf02f29420cb738eaa98149225bcf` |
| 脚本 | `scripts/gen-p3b-goldens.ps1`（Windows PowerShell 5.1 兼容，UTF-8 BOM） |
| 生成器 | `tools/java-golden/RenderGoldenGen.java`（默认包，UTF-8 无 BOM） |
| 组计数 | `barcode_text=35 js_expr=49 font_metrics=32 barcode_matrix=12 graphics_plan=9` |

`-Verify` 在 `%TEMP%\ol-p3b-golden-<pid>` 复制 cases 后运行两次 Java 生成器并比较输出树
SHA256（确定性），再与仓库 `golden/`、`cases/`、`MANIFEST.sha256` 逐文件比对；脚本前后
各执行一次源项目 `git status --porcelain` 并断言一致。本机命令与结果（3.7s）：

```powershell
powershell -NoProfile -File scripts\gen-p3b-goldens.ps1 -Verify
# 生成 golden 文件数: 137
# VERIFY PASS: golden、cases、MANIFEST 全部一致（未改写仓库文件）
# 源项目 git status 前后一致（只读校验通过）
```

源项目工作区前后均为既有 ` M pom.xml` 与未跟踪 `.agents/`；`.agents/` 为源项目自身
未跟踪目录，本次未读取或修改，只按「前后一致」作为只读证据。

**Rust 自建基线（像素/结构）**

| 基线 | 夹具 | 重新生成 |
| --- | --- | --- |
| 光栅像素 | `crates/ol-print/tests/fixtures/raster/golden.json` | `UPDATE_RASTER_GOLDEN=1 cargo test -p ol-print --test raster_golden` |
| PDF 结构摘要 | `crates/ol-print/tests/fixtures/pdf/golden.json` | `UPDATE_PDF_GOLDEN=1 cargo test -p ol-print --test pdf_golden` |
| pdfium/resvg 光源 | `crates/ol-print/tests/fixtures/source/golden.json` | `UPDATE_SOURCE_GOLDEN=1 cargo test -p ol-print --test source_golden` |
| 条码 PNG | `crates/ol-print/tests/fixtures/barcode_image/*.png` | `OL_PRINT_UPDATE_BARCODE_GOLDEN=1 cargo test -p ol-print --test barcode_image_golden` |
| 文本排版 | `crates/ol-print/tests/fixtures/text/layout_golden.json` | 由 `text_layout_golden` 维护 |

基线绑定依赖版本与字体 SHA256：光栅 tiny-skia 0.12.0 / cosmic-text 0.19.0 / fontdb 0.23.0 /
swash 0.2.11；PDF printpdf 0.13.4 / lopdf 0.47.0；光源 resvg 0.51.0 / usvg 0.51.0 /
tiny-skia 0.12.0；条码 rxing 0.9.4 / barcoders 2.0.0 / image 0.25.10。依赖版本不符直接失败；
字体 SHA 不符时文本/像素用例打印原因并跳过（更新模式可绕过字体闸门重建）。

| 字体 | 路径 | 字节数 | SHA256 |
| --- | --- | --- | --- |
| Arial | `C:\Windows\Fonts\arial.ttf` | 1,045,956 | `edfbd22a3d088fc2f5d7c79b8c9c732df6dc878a60f0a80be0f92a3c7a634404` |
| 宋体（TTC face 0） | `C:\Windows\Fonts\simsun.ttc` | 18,316,748 | `1526ac24375f51f6eb73bc2d3f8072dbe4a80a3a65217677c9d9a84f67dab2ab` |

**pdfium 动态库**

- 计划分发：`scripts/fetch-pdfium.ps1` 从 `bblanchon/pdfium-binaries` 下载
  `chromium/8179` 的 `pdfium-win-x64.tgz` 到 `data/pdfium/`（gitignore，不提交）；
  URL 未在仓库自动化验证，首次使用需确认网络与版本。
- 本机验收：使用 pypdfium2 5.11.0 附带动态库（7,216,128 B，按前序任务口径为 7920），
  只读通过 `OL_PDFIUM_DIR=%LOCALAPPDATA%\Python\pythoncore-3.14-64\Lib\site-packages\pypdfium2_raw`
  注入；`source_golden` 的 PDF 用例（首页光栅、页数上限）实际执行，无跳过。计划分发的
  8179 未在本机下载验证；缺库时 PDF 用例打印 `SKIP` 原因并跳过，不伪造通过。

**验收命令与结果**

构建环境同 §2；本轮 `OL_PDFIUM_DIR` 如上注入。仓库 `target` 因磁盘满曾清理
`target/debug/build/ol-print` 与 `target/debug/incremental`（均为构建缓存，非源码）。

| 命令 | 结果 | 耗时（实测） |
| --- | --- | --- |
| `powershell -NoProfile -File scripts\gen-p3b-goldens.ps1 -Verify` | PASS（137 Golden） | 3.7s |
| `cargo fmt --all -- --check` | 通过 | 0.8s |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过 | 0.6s（增量） |
| `cargo test -p ol-print` | **283 passed / 0 failed / 0 ignored** | 2.1s |
| `cargo test --workspace` | **1067 passed / 0 failed / 9 ignored** | 38.6s |
| `cargo build --workspace` | 通过 | 首次 53.3s；热缓存 2.7s |
| `git status --porcelain`（源项目，前后） | 一致（` M pom.xml`、`?? .agents/`） | — |

诊断日志保留在 `%TEMP%\ol-p3b-task13-*.log`（不进入仓库或发布包）；goldens 脚本与
测试临时目录在退出时自动清理。

`ol-print` 分组：库单测 197；barcode PNG 10；`barcode_text` 1（35 用例）；`font` 1（32）；
`js_expr` 1（49）；PDF 11；光栅 13；`render_acceptance` 5；manifest 3；ops 23；
graphics plan 1（9）；legacy plan 7；source 8；pdfium 绑定失败 1；text layout 1。
工作区 9 ignored 为此前既有的真实 OCR/引擎/打印机/文档用例，与 P3b 无关。

### 3.12 P3c 打印引擎与接口验收（2026-12-27）

> 状态：**PASS**。对应 `docs/superpowers/plans/2026-12-26-p3c-print-engine-plan.md` Task 1–12；
> 差异台账见 `docs/parity/README.md` P-124～P-170，线协议夹具说明见
> `crates/ol-print/tests/fixtures/wire/README.md`。

**端到端验收（Task 12）**

- `crates/ol-print/tests/p3c_acceptance.rs`（4 项，全内存假后端，不触达真实打印机）：
  1. OPTI_LABEL：含文本/CODE_128 条码/表格的 PrintPanel JSON 经打印模板页请求形状
     （`prtToolType=1`、`jsonData`、同步模式）→ `PrintDispatcher` → per-printer 队列 →
     `printByTemplate`：假位图后端收到 1 页×2 份（60×40mm@72dpi = 170×113 像素）；
     `user_dir/pdf/yyyy-MM-dd/{timestamp}-{hex}_0.pdf` 写出，printpdf/lopdf 回读 1 页、
     媒体框约 170.08×113.39pt、含条码图片 XObject。
  2. OPTI_LABEL 模板解析失败（contentToPdf=false）：业务错误 5000
     `打印失败: 模板解析失败, format=json, taskId=...`，不打印、不写批次 PDF。
  3. OPTI_LABEL 位图打印失败：PDF 先写盘再打印，业务错误 5000 `2条数据打印失败`，
     批次 PDF 仍可回读。
  4. ZPL：打印模板页 `tempPath` 文件占位符帧 `ZPL_Tom`；显式 `templateFormat=json`
     生成帧含 `^XA` 与绑定数据 `ABC-123`；发送失败为 `打印服务异常:端口被占用` 单层前缀。
- 一并修正 `execute_with_retry` 最后一次失败仍记录「退避后重试」的日志文案（改为
  「重试耗尽」；Task 5 审查结转，不影响返回值）。
- 审查修复（Task 12 复审）：`PrintDispatcher::print` 在路由前调用
  `PrintRequest::validate_ingress`，模板 10 MiB/内容 50 MiB/`filePath`/`tempPath` 元数据
  上限与 YAML 别名 50 对 REST/WS/桌面统一生效；`engine::dispatcher` 新增「超限拒绝且
  未触达 Provider」测试，`engine::request` 新增 `filePath`/`tempPath` 元数据分类测试。

**Java 线协议夹具（8 个，源项目只读）**

| 项目 | 取值 |
| --- | --- |
| JDK | `javac 25.0.5.1` / `java 25.0.5.1`（LTS） |
| 源 fat jar | `target\opti-label-1.0.0-shaded.jar`（220,500,004 B）；SHA256 `aef88bef77b9699b1f84b5be62acc3d9621cf02f29420cb738eaa98149225bcf` |
| 依赖 | fat jar `BOOT-INF/lib` 137 个 jar；Jackson 3.1.8 / Spring Boot 4.2.0 |
| 脚本 | `scripts/gen-p3c-goldens.ps1`（Windows PowerShell 5.1 兼容） |
| 生成器 | `tools/java-golden/PrintWireGoldenGen.java`（默认包，UTF-8 无 BOM） |
| 夹具 | `connect_test.json`、`content_codec.json`、`print_request_{full,minimal,unknown}.json`、`print_task_result{,_missing,_pending}.json` + `MANIFEST.sha256` |

复现（本机 4s；两次 Java 输出树 SHA256 一致后与仓库夹具/MANIFEST 逐文件比对）：

```powershell
powershell -NoProfile -File scripts\gen-p3c-goldens.ps1 -Verify
# 依赖 jar 数量: 137；jackson=3.1.8；springBoot=4.2.0
# 生成 wire 夹具文件数: 8
# VERIFY PASS: wire 夹具与 MANIFEST 全部一致（未改写仓库文件）
# 源项目 git status 前后一致（只读校验通过）
```

`MANIFEST.sha256` 固化值：

| 夹具 | SHA256 |
| --- | --- |
| `connect_test.json` | `fe7e36677d9bb4622aaf1d8e4bb806b3f03a5a1f1fe862cdb1766c795db11860` |
| `content_codec.json` | `16c5c0b4b3156f5ffcf9e36a940fd5424cd4da1fc11539765bf2377c3fe1034d` |
| `print_request_full.json` | `9e816c5988e861851bdb8dbe236fbb2d542b8868705464fd3c43655579b5f23c` |
| `print_request_minimal.json` | `cb18e8a83ca2b921908e1fc47bbae5cd884d30ea58b946bc527018801338d86b` |
| `print_request_unknown.json` | `18325ee8e1b0602465ce207c2fe31911b89e51ca2e5ba994261b625a6665f155` |
| `print_task_result.json` | `e5fb269d446f62eb1d2a35cfa321d9857fd3f1d9b8bf8b1bf4d9ae5247ad899b` |
| `print_task_result_missing.json` | `d977ab9f806b64e869f670cb3c4aa6bb14ed53286dad15086e4ca3ac4feda378` |
| `print_task_result_pending.json` | `d0ef52ce6545a6f2cf84527f181f31a88dad7f1c47d36db84a5aa7e6283e3f1a` |

**真实 GDI 冒烟（Task 3，本机）**

- `OL_PRINT_GDI_SMOKE=1 cargo test -p ol-app should_print_bitmap_pages_smoke_to_pdf_when_enabled -- --nocapture`
  （3.79s，1 passed）：GDI 位图打印到 `Microsoft Print to PDF`，`DOCINFOW.lpszOutput`
  指向 `%TEMP%` 输出文件，校验文件存在、非空且以 `%PDF` 开头。
- 未设置环境变量或系统无可用打印机时打印 SKIP 原因并跳过；默认 CI 只验证跳过路径。
- 该冒烟只证明 GDI 位图出纸路径（CreateDC/StartDoc/StretchDIBits/EndDoc）在 Winspool
  虚拟打印机上可用，不覆盖指令类 RAW 到物理热敏打印机的实机输出。

**全量命令与结果**

| 命令 | 结果 | 耗时（实测） |
| --- | --- | --- |
| `cargo fmt --all -- --check` | 通过 | 1s |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过 | 10s |
| `cargo test --workspace` | **1313 passed / 0 failed / 9 ignored** | 82s |
| `cargo test -p ol-print` | **460 passed / 0 failed / 0 ignored** | — |
| `cargo build --workspace` | 通过 | 18s（增量；首轮 60s） |
| `powershell -NoProfile -File scripts\gen-p3c-goldens.ps1 -Verify` | PASS（8 夹具） | 4s |
| `git diff --exit-code -- crates/ol-print/tests/fixtures/wire` | 无差异 | — |
| `git status --porcelain`（源项目，前后） | 一致（` M pom.xml`、`?? .agents/`） | — |

工作区 9 ignored：真实 OneOCR/Paddle 引擎与整管线 6 项、真实打印机 RAW 1 项、Windows
指纹 1 项、`ol-server::state` 文档测试 1 项；均为既有 `#[ignore]` 门控，与 P3c 无关。
本机 `data/pdfium/pdfium.dll` 仍缺失，pdfium 成功路径的 PDF 用例按 SKIP 跳过（P-120，
见 §3.11）；HTML 打印为端口占位（P-130），REST/WS 与应用装配使用假端口，不触达真实
打印机/网络。诊断日志保留在 `%TEMP%\ol-p3c-task12-*.log`（不进入仓库）。

**全分支终审修复波（2026-12-27）**

- PDF 打印改为流式逐页：`BitmapPrinterBackend` 新增 `BitmapPrintJob` 流式作业端口（GDI
  单作业内逐页 `StartPage/StretchDIBits/EndPage`），`PdfRenderStrategy` 在后端支持时逐页
  光栅化打印、多份按份重复光栅化；`rasterize_pdf_visit` 提供逐页回调，聚合入口复用同一
  循环；无流式能力的后端回退聚合路径（P-168）。
- `PrintRequest` 标量字段按源 Jackson 3.1.8 实测实现宽容转换（`"4"`/`4.9`→int、数字/
  布尔→String、`"true"/"True"/"TRUE"/1`→boolean 等，数组/对象结构字段保持严格；残余
  数值文本差异见 P-169）；入口 `filePath`/`tempPath` 元数据检查按工具类型收窄，YAML
  别名嗅探仅对显式 `templateFormat=yaml` 或 OPTI_LABEL 的未显式模板生效（P-125/P-147）。
- 打印模板页：cacheable `activate` 首次加载后幂等（P-170）；测试打印在途禁用入口、
  打印机异步枚举期间禁用确认；文件复制失败仅在会话令牌仍匹配时提示；工厂映射增加
  函数指针相等性测试；`/ws/print` execute 直接从已解析 `data` 引用反序列化（不再整树
  克隆）；REST 413、`{}`→4001、WS 业务失败不回写、测试打印未选打印机路径均补测。
- Java wire 生成器 `PrintWireGoldenGen` 增加输出目录保护：只允许 `%TEMP%` 子目录，
  拒绝仓库 fixtures（或含 `README.md`/`MANIFEST.sha256` 的目录），避免误删仓库文件；
  脚本仍以 `%TEMP%` 作为生成器输出并只读比对。
- 终审修复波验证：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets
  -- -D warnings`、`cargo test --workspace` **1324 passed / 0 failed / 9 ignored**（本机
  实测；Java 生成器在 `%TEMP%` 子目录复跑成功，指向仓库 fixtures 被保护拒绝且夹具未
  被改写）。

### 3.13 P4 设计器验收（2026-12-27）

> 状态：**PASS**。对应 `docs/superpowers/plans/2026-12-27-p4-designer-plan.md` Task 1–11；
> 差异台账见 `docs/parity/README.md` P-171～P-211（Task 11 未新增编号；最终修复波新增 P-207～P-211），规格同步见
> `docs/specs/03-print-domain.md` §11 与 `docs/specs/02-ui-data-contracts.md` §B4。

**端到端验收（Task 11，`crates/ol-app/src/designer/acceptance.rs`，5 项）**

> `ol-app` 是二进制 crate（仅 `src/main.rs` 入口，不提供 lib target）：验收与模块测试全部内联为
> `#[cfg(test)] mod tests`，不建 `crates/ol-app/tests` 集成测试目录。


1. 工具箱新建 text/barcode/table → 画布拖拽吸附（预览 left=2、纸张左缘 0，释放一次提交）→
   左对齐/置顶/复制粘贴（+2mm）/撤销重做/原位复制 → 字体、边框、条码码制、表格属性写回 →
   自定义变量与查询参数 → `save_template`/`serialize_panel` → `load_template`：纸张 60×50、
   组件逐字段（含 zIndex 重排 2..n）、面板表格属性与两个数据列表一致；再次序列化与首次
   模板内容逐字相同。
2. 旧设计器词汇 `rect`/`roundedRect` 仅在 `load_template` 迁移为 `box`/`circleRectangle`，
   打印解码器 `try_decode_json` 保持原词；迁移后保存/回读稳定。
3. 临时 SQLCipher 库 `open_pool` + `run_migrations`：`PrinterTplService::save` 新增 →
   `find_by_id` 全字段回读 → 改标题/纸张后带 id 更新；`created_by`/`created_at` 保留，备注由保存草稿携带并在测试中重新赋值（服务层不额外回填），
   `find_all` 仍为 1 行。
4. 本地 SQLite 数据源（`jdbc:sqlite:`、`:grp` 命名参数）经 `DefaultDatasetFetcher` 取数：
   手动值优先、首行空缺补齐、`printTableDatas` 写入完整两行；60×50mm@96dpi 预览 227×189；
   请求 `tempDataByte` 为面板 JSON、`prtToolType=None`、`jsonData=None`；`submit_direct`
   直调队列后任务 SUCCESS、假位图后端收到 1 页 1 份、批次 PDF 生成。
5. Excel 本地夹具（rust_xlsxwriter）经同一取数器读取首行字段；SQLite 命名参数/行截断以及
   Excel/HTTP 的格式与错误矩阵引用 Task 6 既有单测
   （`should_read_excel_first_row_as_fields_and_skip_empty_rows`、
   `should_fetch_json_rows_with_jpath_and_scalar_values`、
   `should_report_json_http_and_parse_errors`、
   `should_bind_named_param_limit_rows_and_apply_calc_fields_on_sqlite`）。

**GUI 冒烟（本机）**

- `target/debug/ol-app.exe` 于 `%TEMP%/ol-app-p4-smoke-<guid>` 独立工作目录启动 8s：
  窗口标题「图码通」，`Responding=True`；强制结束后同名进程残留 0，临时目录已删除。
- 未执行登录后的设计器交互（拖入控件/保存/预览打印弹窗）：需要预置许可证/数据库/管理员与
  真实桌面操作，本轮以纯逻辑端到端、Slint 编译与启动冒烟替代；焦点循环、Flickable 滚动与
  预览比例仍建议在可用桌面手验一次（P-203/P-205）。

**全量命令与结果**

| 命令 | 结果 | 耗时（实测） |
| --- | --- | --- |
| `cargo fmt --all -- --check` | 通过 | 2s |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过 | 29s |
| `cargo test --workspace` | **1715 passed / 0 failed / 11 ignored**（`ol-app` 632 passed / 3 ignored） | 39s（增量） |
| `cargo build --workspace` | 通过 | 98s（增量首轮；最终复跑命中缓存 0.5s） |
| GUI 启动冒烟 | 通过（标题/响应/无残留） | 8s + 2s 残留检查 |
| 源项目 `git status --porcelain`（前后） | 一致（` M pom.xml`、`?? .agents/`） | — |

11 ignored：P4 新增 MySQL/PostgreSQL 本地实例用例 2 项
（`OL_TEST_MYSQL_*`/`OL_TEST_POSTGRES_*` gated），其余 9 项沿用既有真实 OneOCR/Paddle
引擎与整管线 6 项、真实打印机 RAW 1 项、Windows 指纹 1 项、`ol-server::state` 文档测试 1 项。
本机 `data/pdfium/pdfium.dll` 仍缺失（P-120），pdfium 成功路径的 PDF 用例按 SKIP；
`OL_PRINT_GDI_SMOKE` 未设置，GDI→PDF 真机冒烟按既有门控跳过（见 §3.12）；设计器打印弹窗
验收使用假 RAW/Doc/Bitmap 后端，不触达真实打印机。

### 3.14 P4 最终修复波（2026-12-27）

- 修复：缩放手柄纯点击不写几何/不入撤销栈；画布强制显示 `needPrint != Y` 与表格内组件并为报表类/未知类型绘制占位框、变量原文叠层；Excel 工作表名大小写不敏感；打印弹窗校验失败停止预览进度；新增设计器内部工具栏（撤销/重做、复制/粘贴/删除、对齐 8、文本组、层级 4）；fx 浮层 Tab 圈闭/外点关闭/焦点归还并纳入 Shell 门控；Shell 消息弹窗关闭后焦点交还设计器；登出/到期复位全部设计器全局；连接测试期间保存可用；数据页未知枚举未改选时原样回写。
- 验证：`cargo fmt --all -- --check` 通过、`cargo clippy --workspace --all-targets -- -D warnings` 通过、`cargo test --workspace` **1726 passed / 0 failed / 11 ignored**（`ol-app` 643 passed / 3 ignored；新增 11 项修复测试）、`cargo build -p ol-app` 通过；`%TEMP%` 独立工作目录启动 6s 冒烟：标题「图码通」、Responding=True、强杀后残留 0。观测证明与逐条修复记录见 SDD 工作区 `final-fix-report.md`（不入库）。

### 3.15 P5 扩展能力验收（2026-12-27）

> 状态：**PASS**。对应 `docs/superpowers/plans/2026-12-27-p5-extensions-plan.md` Task 1–9；
> 差异台账见 `docs/parity/README.md` P-212～P-254（Task 9 复核连续无缺号，P-17/P-130/
> P-153/P-164/P-236 已关闭，未新增编号），规格同步见 `docs/specs/03-print-domain.md`
> §8/§9/§12、`docs/specs/02-ui-data-contracts.md` §B3/B4/C3/C4、`docs/specs/07-rulegen-workbench.md`
> §7；真实 BarTender/CodeSoft/实体打印机/局域网双机步骤见
> `docs/p5-manual-verification-checklist.md`。

**新增验收测试（Task 9，9 项）**

- `crates/ol-print/tests/p5_acceptance.rs`（6 项，全内存假 COM/打印机/网络）：
  1. BarTender 多列打印经 `PrintDispatcher` → 假 COM → `.xlsx`/`.xls` 数据源：两条数据
     （中文/整数/浮点/布尔/规范日期字符串/null）写出，calamine 读回 `Sheet1` 表头
     `name,qty,price,active,createTime,note,requestTimeZone`，数据行为 Java `toString`
     文本、null 空白、日期保持 `yyyy-MM-dd HH:mm:ss`；COM 序列为
     `create → Formats → Open → PrintSetup → Printer → PrintOut → Close`，多列不逐键赋值。
  2. 多列 `datasPath`/`datasFileName` 缺失经调度器返回 5000 源文案，未触发 `PrintOut`，
     finally 关闭格式各一次。
  3. CodeSoft 经调度器完整序列（`Documents/Open/ActiveDocument/Printer/SwitchTo/
     FreeVariables/FormVariables/Item/value/PrintLabel/FormFeed/CloseAll`），调度器写入的
     `requestTimeZone` 作为两组变量赋值；断言释放 Open/Variables/FreeVariables/FormVariables；
     错误路径 `Open` 连续 `VT_NULL` → retryOnNull 3 次 + `Open file fail: {绝对路径}`；
     `PrintLabel` 超时 → `CodeSoft 打印超时` 且不重试、不 FormFeed、finally CloseAll。
  4. 同一运行期的 `PrintQueueService` + `PrintTaskManager` 文档任务完成：`wait_result`
     与 `tasks.query` 均为 `SUCCESS/打印成功`，假文档后端收到 `TEXT` 字节。
  5. 发现编排：假 Provider 按 UDP→mDNS→Gossip 顺序装配，自身信息（clientId/名称/IP/
     端口/打印机/lastSeen）正确；回调顺序 ONLINE→UPDATE；心跳扇出 3 次；假时钟推进后
     过期清理发布 OFFLINE 并清空注册表；停机逐 Provider 关闭一次且重复停机幂等。
  6. 发现总开关关闭：装配器零调用、无自身信息/对端/事件/心跳/关闭副作用。
- `crates/ol-ocr/tests/rulegen_acceptance.rs`（3 项，纯逻辑）：
  1. OCR 块 → `WorkbenchModel` 段/忽略区间/档位/字段/替换规则 + 码轨标记 → 合成文字轨/
     码轨主规则 → 由命名组区间与 `revert_ignored_ranges` 回显重建全新模型：双主规则逐字
     一致、段配置/忽略区间/字段来源一致（往返固定点）。
  2. 二维码 `compose_template_ranges` + `count_qr_hits` + `extract_groups` 在嵌套/部分
     重叠（前瞻）/末尾折叠区间上的往返；`revert_ignored_ranges` 恢复原折叠区间，重建
     标记再合成逐字一致；歧义命中 2、非法 -1、未命中 0。
  3. `ConfirmCollector` → `ConfirmPlan`：pn/lot/sn 三字段（文字/码双轨）新增 1、覆盖 1、
     未变化 1、冲突 2；`apply_to` 字段覆盖/新字段追加/未生成字段与备注保留；确认弹窗
     空白单元格折叠保留存量；`master_rule_plan_from_edit` 清空生成 `(旧值,None)` 清除
     意图、同值不回填；`ocr_ref_mismatch`/`qr_ref_mismatch`/行引用失配与非法主规则/码
     歧义警示。
- 既有覆盖保持：`rulegen_golden.rs` 121 例 Java Golden、`discovery_golden.rs` 11 项
  编解码/状态机、`com_providers.rs` 19 项 Provider 序列/多列/泄漏、`com_fake.rs` 6 项、
  `p3c_acceptance.rs` 4 项、`ol-app` rulegen 38 项控制器测试、发现服务/REST/WS 单测。
- RED/GREEN（如实）：`ol-print` 验收首次运行即通过（无实现改动）；`ol-ocr` 验收首次
  运行 `1 passed; 2 failed`，两项均为测试期望与源语义核对后修正测试（非产品缺陷）：
  ① `initialMasterRule` 在清除计划新值为 null 时按源回落存量值；② 码轨前导折叠通配使
  源相同首匹配把组捕获为空，改用末尾折叠数据使组区间可从合成规则稳定回显。修正后
  9 项全绿。

**全量命令与结果（本机实测，Git Bash + 便携工具链）**

| 命令 | 结果 | 耗时（实测） |
| --- | --- | --- |
| `cargo fmt --all -- --check` | 通过（EXIT 0） | 2s |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过（EXIT 0） | 1s（增量缓存；含新测试的定向检查已先行通过） |
| `cargo test --workspace` | **2130 passed / 0 failed / 11 ignored**（57 个测试套件全部 ok，EXIT 0） | 48s |
| `cargo build --workspace` | 通过（EXIT 0） | 2s（增量） |
| `powershell -NoProfile -ExecutionPolicy Bypass -File scripts/gen-p5-goldens.ps1 -Verify` | `VERIFY PASS`（121 例、2 个夹具、MANIFEST 一致；源项目只读校验通过） | 3s |
| `cargo test -p ol-print --test p5_acceptance` | 6 passed / 0 failed | 0.09s |
| `cargo test -p ol-ocr --test rulegen_acceptance` | 3 passed / 0 failed | <0.01s |

**Gated 真实环境冒烟（全部通过，无 SKIP）**

| 命令（环境变量） | 结果 | 耗时/环境事实 |
| --- | --- | --- |
| `OL_COM_SMOKE=1 cargo test -p ol-app --bin ol-app com::platform::tests::should_drive_real_com_when_smoke_enabled -- --nocapture` | 1 passed | 0.01s；本机注册 `Scripting.Dictionary` 与 `WScript.Shell` 探针，覆盖 create/get/put/call/未知方法/释放后访问/BSTR 返回值 |
| `OL_WEBVIEW2_SMOKE=1 cargo test -p ol-app webview2::tests::should_render_html_and_png_with_real_webview2_when_smoke_enabled -- --nocapture` | 1 passed | 4.21s；WebView2 Runtime `159.0.4402.78`；HTML→PDF 可解析且 A4 MediaBox 595.44×841.68pt（±2pt），200×150 截图非全白 |
| `OL_DISCOVERY_NET_SMOKE=1 cargo test -p ol-print --lib discovery::udp::tests::should_discover_remote_and_send_heartbeat_when_network_smoke_enabled -- --nocapture` | 1 passed | 0.35s；选择 WLAN `192.168.29.26/24`，外部心跳被发现、自身心跳被过滤、手动心跳可达 |
| `OL_DISCOVERY_MDNS_SMOKE=1 cargo test -p ol-print --lib discovery::mdns::tests::should_discover_renew_and_remove_peer_when_mdns_smoke_enabled -- --nocapture` | 1 passed | 4.24s；双实例互发现、续约刷新 lastSeen、停止后 goodbye → 对端下线 |

**环境事实**

- COM 探针 ProgID：`Scripting.Dictionary`（get/put/call/未知方法/释放后访问）与
  `WScript.Shell`（`ExpandEnvironmentStrings` BSTR 返回值）。本机**未安装 BarTender/
  CodeSoft**，真实打印不执行，调用序列/错误/重试由假后端验收并列入人工清单。
- WebView2 Runtime：`159.0.4402.78`（运行期预检读取，缺失时 gated 用例打印 SKIP）。
- IPv4 接口：`WLAN 192.168.29.26/24` 为自动选择命中；`WLAN 4 169.254.110.198/16`、
  `以太网 2 169.254.115.70/16`、`蓝牙网络连接 169.254.158.119/16`、
  `WLAN 2 169.254.215.88/16` 为链路本地/媒体断开地址，按选择规则跳过；回环
  `127.0.0.1` 不参与。Gossip 真实网络未跨机验证（本机同端口语义限制），由本地回环
  两节点 JOIN/互见与不可达成员 SUSPECT→DEAD 用例覆盖；跨机步骤见人工清单。
- pdfium：仓库 `data/pdfium/pdfium.dll` 仍缺失，PDF 光栅成功路径用例按既有 SKIP 逻辑
  跳过（P-120）；本任务新增验收不依赖 pdfium。
- 未设置 `OL_TEST_PRINTER`（无实体打印机）、MySQL/PostgreSQL 实例与真实 OneOCR/
  Paddle 模型，对应既有 ignored/gated 用例不执行，不伪造通过。

**启动冒烟与只读复核**

- `target/debug/ol-app.exe` 在 `%TEMP%/ol-app-p5t9-smoke-<pid>` 独立工作目录启动 7s：
  `ALIVE=True`、`TITLE=图码通`、`RESPONDING=True`；强杀后 `RESIDUAL=0`，临时目录
  `CLEANED=yes`。登录后的工作台/真实打印 GUI 交互需人工按清单执行。
- 测试临时目录：新增验收均使用 `%TEMP%/ol-p5-acceptance-<pid>-<seq>-*` 独占目录并在
  `TempDir` 析构重试删除；冒烟脚本结束后删除工作目录；本任务未留下测试产生的
  `%TEMP%` 目录（BarTender `.btw`/CodeSoft `.lbl` 仅真实提供者路径会创建，人工清单复核）。
- 源项目 `git -C E:/projects/opti-label status --porcelain` 前后一致：
  ` M pom.xml`、`?? .agents/`（`SOURCE_READONLY=PASS`）；本任务只写本仓库与 `%TEMP%`。
- 11 ignored 组成（沿用既有 `#[ignore]`）：MySQL/PostgreSQL 本地实例 2 项、实体打印机
  RAW 1 项、Windows 指纹 1 项、真实 OneOCR/Paddle 引擎与整管线 6 项、`ol-server::state`
  文档测试 1 项；与 P5 新增测试无关。

## 4. 环境变量与 PATH 汇总

| 变量 | 用途 | 取值 |
| --- | --- | --- |
| `PATH`（前置） | 便携 cmake / nasm | `$TEMP/optilabel-tools/cmake/bin:$TEMP/optilabel-tools/nasm:$PATH` |
| `PERL` | openssl-src（SQLCipher）调用的 Perl | `$TEMP/optilabel-tools/strawberry/perl/bin/perl.exe` |
| `LIBCLANG_PATH` | bindgen（ocr-rs） | `$TEMP/optilabel-tools/libclang/clang/native`（PyPI `libclang==18.1.1`，已实测） |
| `MNN_LIB_DIR` / `MNN_INCLUDE_DIR` | ocr-rs 的 `mnn-dynamic` / `mnn-static` 模式 | 仅在不用默认 prebuilt 时需要 |
| `OUT_DIR`（内部） | MNN prebuilt 缓存 | `target/debug/build/ocr-rs/<hash>/out/prebuilt/`，默认不跨工程复用 |

## 5. 备选方案汇总

- ocr-rs 缺 libclang：已通过 pip 安装 `libclang==18.1.1` 并设置 `LIBCLANG_PATH` 解决（首选）；备选仍是 vendor `build.rs` 跳过 bindgen 并提交生成绑定。`mnn-dynamic` 不能替代 libclang。
- ocr-rs MNN prebuilt 使用上游 `dev` 标签：如需可复现/离线构建，优先预置 crate 源目录的 `3rd_party/prebuilt/mnn-dev-windows-x86_64`（含 `lib/`、`include/`），其次复用 `OUT_DIR/prebuilt`；长期方案是在 P2 固定压缩包版本或 patch 下载逻辑。
- SQLCipher vendored OpenSSL 构建失败：应用层加密 + 普通 SQLite（需重新评审；不使用 libsql，其 encryption 非 SQLCipher 兼容）。
- PDF 渲染：pdfium 动态库放在 `data/pdfium/` 或程序目录；若不便分发，可评估纯 Rust PDF 渲染（功能受限，需另行评审）。
- OneOCR 上游 API 不足：workspace vendor patched oneocr-rs；若仍不满足，自写 FFI 封装（按完整路径加载 DLL，避免同名 DLL 冲突）。

## 6. UI/UX 对齐收口验证（Task 15，2026-12-30）

**质量门（环境同 §4）**

```bash
PATH="$TEMP/optilabel-tools/cmake/bin:$TEMP/optilabel-tools/nasm:$PATH" \
PERL="$TEMP/optilabel-tools/strawberry/perl/bin/perl.exe" \
LIBCLANG_PATH="$TEMP/optilabel-tools/libclang/clang/native" \
cargo fmt --all -- --check      # exit 0
... cargo clippy --workspace --all-targets -- -D warnings   # exit 0
... cargo test --workspace      # exit 0
```

- 测试汇总：**2225 passed / 0 failed / 11 ignored**（工作区全部单元、集成与文档测试；11 ignored = 10 项 `#[ignore]` 属性 + 1 项 `ignore` 文档测试：MySQL/PostgreSQL 本地实例 2 项、实体打印机 RAW 1 项、Windows 指纹 1 项、真实 OneOCR/Paddle 引擎与整管线 6 项，以及 `ol-server::state` 文档测试 1 项）。
- 日志：`%TEMP%/ol-task15-fmt.log`、`ol-task15-clippy.log`、`ol-task15-test.log`、`ol-task15-gate-summary.txt`。

**截图证据清点（未在 Task 15 重新采集全量页面；以各任务最终目录为准）**

| 目录 | PNG 数 | 覆盖 |
| --- | --- | --- |
| `%TEMP%/optilabel-ui-baseline/` | 19 | 源项目实机基线（INDEX.md；缺 developer/暗色/150%，且 `ocr_log.png` 实为目标字段页、`field.png` 与 `sup_mtrl.png` 重复、`login_check.png` 与 `ocr_match.png` 重复，见 parity P-310） |
| `%TEMP%/ol-task5-shots`、`ol-task5-shots3` | 10 + 4 | 侧栏/导航 100% 与 200% 缩放、焦点滚动 |
| `%TEMP%/ol-task6-shots` | 12 | 顶栏、窗口按钮焦点/hover、用户弹层、页面淡入 |
| `%TEMP%/ol-task7-shots` | 22 | 搜索空态/结果、主题弹窗浅/深、关闭/退出焦点、诊断、Popover |
| `%TEMP%/ol-task8-shots` | 15 | 加载/许可证/数据库/登录/开发者/启动错误、到期守卫、重启 |
| `%TEMP%/ol-task9-final` | 32 | 识别中心/识别日志/目标字段、排序、详情 Tab 字段、暗色 |
| `%TEMP%/ol-task10-evidence` | 13 | 供应商/物料列表与表单、标签模板列表/详情/帮助/折叠 |
| `%TEMP%/ol-task11-final` | 13 | 工作台识别遮罩、窄窗段配置滚动、测试/确认弹窗与焦点 |
| `%TEMP%/ol-task12-final` | 35 | 打印模板/设计器/属性模式/打印机查询、暗色、200% 查询页 |
| `%TEMP%/ol-task13-final` | 55 | 用户管理与数据库查询、表单/错误/菜单/键盘/暗色 |
| `%TEMP%/ol-task14-final` | 67 | 系统配置错误/加载态、帮助 Popover、消息/关于/图片预览浅暗色、200% |

**抽查结论（并排核对）**

- 识别中心（`ocr_match.png` vs `ol-task9-final/01-match-light-full.png`）：工具栏/左右分栏/二维码区/匹配数据行结构与密度一致；下拉箭头为文本回退字形（P-302）。
- 系统配置（`system_config.png` vs `ol-task14-final/21-sysconfig-loaded-light.png`）：50px+800px 居中、五卡标题/阴影/帮助图标、错误条与重试一致；表单标签无源 InputGroup 边框（P-301）。
- 用户管理（`user.png` vs `ol-task13-final/20-user-list-light.png`）：表头 40/行 42、勾选/分页/滚动条/焦点一致；无源纵向网格线（P-300）。
- 打印机查询（`printer_query.png` vs `ol-task12-final/24-light-query-final.png`，200%）：双表/刷新/占位文案一致；网格线与 Toast 时点差异。
- 主题弹窗（`theme_light.png` vs `ol-task7-shots/fix-theme-focus-light.png`）：标题「选择主题」、无 footer、3 列网格、点击即应用；内容按 P-04 简化。
- 识别日志：源基线 `ocr_log.png` 实为目标字段页，改以规格/源 CSS 与 `ol-task9-final/02-log-light-full.png` 核对 32px 紧凑行、全列排序与筛选栏。

**键盘/暗色/缩放**

- 键盘焦点证据：`ol-task5-shots*`（导航）、`ol-task7-shots/close-dialog-tab*`/`fix-popover-*`、`ol-task8-shots/login-trial-tab*`、`ol-task9-final/07..11-detail-tab-*`、`ol-task11-final/02/09/11`、`ol-task12-final/17/18-23`、`ol-task13-final/13`、`ol-task14-final/22..24/31..36/41..49`；焦点环均可见。
- 暗色：`ol-task9-final/14..16-*-dark`、`ol-task12-final/12..14-dark-*`、`ol-task13-final/30..58-*-dark`、`ol-task14-final/50..54-*-dark`。
- 缩放：200% 有 `ol-task5-shots3`、Task 7（2400×1600@200%）、`ol-task12-final/24-light-query-final.png`、Task 14 全部（1200×800 逻辑）；50%/150% 仅有 `theme.rs` 令牌单测（`scale_metric`/spacing/字号），**无截图**（P-310）。

**已知限制与残余**

- 未生成 `%TEMP%/optilabel-ui-after/` 全量新截图：各任务截图钩子已在提交前移除，本机为锁屏/无交互桌面，无法在不改产品代码的前提下补采；本轮以清点既有证据 + 代表性并排核对代替，计划中 Task 15 Step 2 保持未勾选，缺口如实登记（P-310）。
- 源基线缺 developer/暗色/150% 与多数对话框；基线文件存在错标/重复（`ocr_log.png` 实为目标字段、`field.png`/`sup_mtrl.png` 重复、`login_check.png`/`ocr_match.png` 重复，P-310）。
- 非蓝色强调色、50% 缩放、剪贴板成功路径、开发者隐藏手势无运行期截图（令牌/逻辑单测覆盖）。
- 收口走查发现的产品视觉残余已登记 P-296～P-320（Material Filled→Outlined、标题栏背景、窗口按钮焦点、表格网格线、FormRow 标签框、下拉/设计器 Unicode 字形、ImagePreview 宿主、长表单焦点滚动、SubTable 行高、主题 520px@200%、×/✕ 字形、系统配置无滚动条、规则工作台 Tooltip、OCR/字段表等宽 stretch、数据库查询残留、200% 侧栏裁切、证据与测试缺口等），本轮按范围未改产品代码。
- 质量门未覆盖 GUI 运行期布局/焦点回归（P-311/P-312）；上线前建议按人工清单复跑键盘/缩放冒烟。

## 7. 用户感知性能优化（2026-12-31）

> 目标：按用户实际等待时间（启动到登录页、登录、选图到结果、预览首屏）优化；所有改动登记 `docs/parity/README.md` P-327～P-330。

**采样方法**：设置 `OL_PERF_OUT=<jsonl>` 启动 release 版 `ol-app`，`ol-core::perf` 会按线程调用栈写出各阶段墙钟耗时与时间线标记（未设置时无业务影响）；采样脚本以 `%TEMP%/ol-perf-scripts/flow_sample.ps1` 驱动真实窗口流程（冷启动→登录→选图→识别→预览），折叠栈由 `wperf flamegraph` 渲染为 HTML。测试数据为 `target/debug/data` 的临时副本（含 20MP 历史图与 OneOCR/Paddle 模型），测试图 20MP `5440×3648`。

**优化前后实测（同一台机器，release 构建）**

| 用户感知阶段 / 指标 | 优化前 | 优化后 | 主要变化 |
|---|---:|---:|---|
| 启动 → 窗口显示 | 181ms | 115–132ms | 指纹 WMI 采集与窗口创建并行 |
| 启动 → 登录页显示 | 1177ms | 283–296ms | 启动校验与连接池共用单连接（7 次 → 1 次 SQLCipher 密钥派生）；后台启动判定与首帧渲染并行 |
| 登录提交 → 主界面 | 217ms | 213–215ms | 保持 BCrypt 校验（安全成本不降） |
| 登录后预热（后台） | 1608ms | 444–475ms | 惰性单引擎池；移除条码预热与重复白图识别 |
| 选图 → 识别结果回填 | 556ms | 371–401ms | 条码 532→338ms（5 格式并行 + 共享预计算黑矩阵 + 零拷贝瓦片/灰度；DataMatrix 仍为关键路径 277ms）；OCR 240→265ms（与并行条码争用 CPU） |
| 选图 → 预览图可见 | 640ms | 156ms | 选图即后台缩略（最长边 2048）；结果同路径不再重复解码/上传 |
| 登录后工作集 | 1072MB | 597–599MB（识别后 676–683MB，原 1264MB） | 单引擎池（约 -180MB）+ 预览缩略（约 -300MB） |

**实现要点**

- `ol-core::db`：`SqlCipherManager` 将启动校验连接直接注入 r2d2 作为首个池连接；`open_pool_if_valid` 区分「未就绪」与后续失败；`ol-app` 启动期同一连接池完成迁移、管理员检查与服务装配。
- `ol-app`：后台启动任务提前到 `controller.start()`（显示前），指纹采集移到工作线程与窗口初始化并行；首次 UI 轮询即回到登录页。
- `ol-ocr::barcode`：对齐源 Java 实现，全图黑矩阵仅预热一次并由 5 个矩阵格式并行共享；`Luma8Source::new_with_slice` + `crop` 零拷贝；瓦片解码复用 hints/reader。
- `ol-ocr::engine`：OneOCR/Paddle 引擎池改为容量 1 的惰性池；`pipeline::warm_up` 只做单引擎创建 + 一次 64×64 白图识别，不再执行条码预热。
- `ol-app::pages::ocr_match`：预览解码缩略到最长边 2048，选图时立即加载，同路径跳过重复解码；归档开启且尚未归档时延迟到结果路径回填，避免与归档移动竞争。
- `ol-app::shell` / `rulegen`：图片预览弹窗与工作台参考图解码移出 UI 线程，按令牌丢弃过期结果。
- `Cargo.toml`：`[profile.dev.package."*"] opt-level = 2`，改善本地 debug 运行的依赖热点耗时（图像解码、rxing 等）；release 不受影响。

**验证命令（构建环境同 §2）**

- `cargo fmt --all -- --check`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo test --workspace --no-fail-fast`

**验证结果（2026-12-31）**：`cargo fmt --all -- --check` 通过；`cargo clippy --workspace --all-targets -- -D warnings` 通过（0 warning）；`cargo test --workspace --no-fail-fast` **2248 passed / 0 failed / 11 ignored**（57 个测试目标，含 `ol-app` 819 passed / 3 ignored、`ol-core` 467 passed / 1 ignored、`ol-ocr` 216 passed / 6 ignored 等；惰性池并发回归、Paddle 共享解码、模板缩略图/工作台缩图单测已补入）。其后补入配置引擎不可用阻断单测：`cargo test -p ol-ocr` **217 passed / 0 failed / 6 ignored**，`cargo fmt --all -- --check` 通过（全量工作区复跑期间 `target` 被并发 `cargo clean` 清除，未完成）。移除已无引用的 `r2d2_sqlite` 依赖后 Cargo.lock 同步收缩。

## 8. 依赖版本升级复核（2026-12-31）

> 目标：把工作区直接依赖升级到 crates.io 最新稳定版；受上游类型/API 约束的依赖保持钉版。历史章节中的实测版本保留为当时记录，本节为升级后的现行口径。

**升级结果**

| 依赖 | 升级前 | 升级后 | 说明 |
|---|---:|---:|---|
| rusqlite | 0.43.0 | **0.44.0** | libsqlite3-sys 0.41.0、SQLCipher 4.21.0（SQLite 3.54.1）、openssl-src 400.1.1（OpenSSL 4.1.1）；无自定义 `ToSql`；sqlx 仅启用 mysql/postgres，无 libsqlite3-sys 链接冲突 |
| printpdf / lopdf | 0.13.4 / 0.47.0 | **0.14.0 / 0.48.0** | 必须成对升级（printpdf 0.14 依赖 lopdf ^0.48）；PDF 结构 Golden 仅 environment 字段变化，用例摘要值不变 |
| rust_xlsxwriter | 0.79.4 | **0.107.0** | 仅用 `Workbook`/`add_worksheet`/`save`/`Format`/`ExcelDateTime`，所用 API 未变 |
| calamine | 0.38.0 | **0.41.0** | 错误枚举改为 non_exhaustive（现有通配分支已覆盖）；未使用 0.41 移除的 merge-cells API |
| pinyin | 0.10.0 | **0.11.0** | `ToPinyin::to_pinyin` 与 `plain()` 不变 |
| notify | 9.0.0 | **9.0.1** | 补丁级；其 windows-sys 0.101 与工作区 `windows` crate 互不影响 |
| tray-icon | 0.28.0 | **0.29.0** | 菜单/事件 API 不变，muda 仍为 0.22 |
| tokio-tungstenite（dev） | 0.29.0 | **0.30.0** | 仅测试依赖；axum 0.8 的 ws 仍用 0.29，两者在锁文件共存 |
| mdns-sd | 0.23.0 | **0.23.1** | 锁文件内兼容升级 |

**保持钉版**

- `imageproc`（ol-ocr dev-dependency）保持 0.25：`ocr-rs 2.4.1` 直接依赖 imageproc 0.25，`TextBox::new` 接收其 `Rect`，跨小版本类型不互通。
- `windows` 保持 0.62：webview2-com 0.39.1（最新）与 `vendor/oneocr-rs` 0.3.2 均依赖 `windows ^0.62`。
- `fontdb` 保持 0.23：cosmic-text 0.19 要求 `^0.23`，`CacheKey` 的 `fontdb::ID` 不可跨版本。
- `pdfium-render` 保持 0.9.8：刻意钉 API level 7881；`ocr-rs =2.4.1`、`rxing =0.9.4`、`sqlx 0.9.1`、`cfb =0.17.0`、`slint 1.19.1` 已是当前最新。
- `serde_yaml 0.9.34+deprecated` 无更新版本（上游弃用），保持现状；替换为社区 fork 属行为变更，本次不做。

**代码适配**

- `crates/ol-app/src/webview2.rs`：lopdf 0.48 将 `Object::Real` 从 f32 改为 f64，MediaBox 解析显式转回 f32 以维持原有页面尺寸口径。
- `crates/ol-server/tests/ocr_ws_flow.rs`：测试桩 `OcrEngineRouter::effective` 补齐 `Result` 返回，与工作区 `effective_engine` 迁移后的 trait 对齐。
- `crates/ol-print/tests/fixtures/pdf/golden.json`：按版本闸门用 `UPDATE_PDF_GOLDEN=1` 重生成，diff 仅 `environment.printpdf`/`environment.lopdf` 两行。

**验证命令（构建环境同 §2）**

- `cargo fmt --all -- --check`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo test --workspace --no-fail-fast`
- `UPDATE_PDF_GOLDEN=1 cargo test -p ol-print --test pdf_golden`（重生成后再不带该变量复跑校验）

**验证结果（2026-12-31）**：fmt 与 clippy（0 warning）通过；`cargo test --workspace --no-fail-fast` **2249 passed / 0 failed / 11 ignored**（57 个测试目标）；`pdf_golden` 11 passed，结构摘要与旧基线逐值一致，仅 environment 版本字段更新。
