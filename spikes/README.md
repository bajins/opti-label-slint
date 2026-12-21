# 依赖构建冒烟（Spikes）

本目录放置 P2/P3/P5 阶段重依赖的独立构建冒烟工程，用于提前验证工具链、动态库与依赖树兼容性。
每个子目录都有独立的空 `[workspace]` 表，不并入主工作区，`cargo check` 只影响自身 `target/`。
`spikes/*/target` 与 `vendor/oneocr-rs/target` 已在根 `.gitignore` 中忽略。

| 目录 | 验证内容 | 依赖 |
| --- | --- | --- |
| `ocr-rs-smoke/` | MNN 预编译下载、cmake、bindgen/libclang 需求 | `ocr-rs = "2.4.1"` |
| `office-smoke/` | PDF 渲染与 SVG 渲染编译链路 | `pdfium-render = "0.9.8"`、`resvg = "0.51.0"` |
| `win-smoke/` | Windows/WebView2/托盘/对话框依赖树兼容 | `windows = "0.62"`、`webview2-com = "0.39"`、`tray-icon = "0.28"`、`muda = "0.22"`、`rfd = "0.18"` |
| `oneocr/` | OneOCR 源码 vendor 方式与补丁点（不含代码） | 见 `oneocr/README.md` |

## 运行方式

所有命令在仓库根目录执行；便携工具未安装系统 PATH，需临时前置：

```bash
export PATH="$TEMP/optilabel-tools/cmake/bin:$TEMP/optilabel-tools/nasm:$PATH"
export PERL="$TEMP/optilabel-tools/strawberry/perl/bin/perl.exe"
```

```bash
cargo check --manifest-path spikes/ocr-rs-smoke/Cargo.toml
cargo check --manifest-path spikes/office-smoke/Cargo.toml
cargo check --manifest-path spikes/win-smoke/Cargo.toml
cargo tree -d --manifest-path spikes/win-smoke/Cargo.toml
```

实测结论、所需环境变量与备选方案统一记录在 `docs/build-notes.md`。

## 注意

- 这些工程仅用于冒烟，不是产品代码，不参与主工作区的 `fmt`/`clippy`/`test`。
- `spikes/office-smoke` 若需要 pdfium 动态库，运行期应把 `pdfium.dll` 放在程序目录或通过 `Pdfium::bind_to_library` 显式指定路径，详见构建笔记。
- `vendor/oneocr-rs` 为上游源码快照，实际补丁在 P2 阶段执行。
