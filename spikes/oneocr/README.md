# OneOCR vendor 说明

本目录只保存 OneOCR 源码 vendor 的获取方式与 P2 阶段需要修改的补丁点，不含可执行代码。

## Vendor 位置与来源

- 位置：`vendor/oneocr-rs`（相对仓库根目录）。
- 来源：`https://github.com/wangfu91/oneocr-rs`，默认分支 `master` 的快照，以上游提交 `d1b3579efbf22f4c2f10f9a94f22487bd9e7d2f3` 为锚点（master HEAD），crate 版本 `0.3.2`，MIT 许可。
- 获取方式（实测成功，2026-12-21）：

  ```bash
  git clone --depth 1 https://github.com/wangfu91/oneocr-rs vendor/oneocr-rs
  rm -rf vendor/oneocr-rs/.git vendor/oneocr-rs/target
  ```

  若 `git clone` 不可用，可回退为：

  ```bash
  curl -fL -o oneocr-rs.zip https://codeload.github.com/wangfu91/oneocr-rs/zip/refs/heads/master
  ```

  解压后把 `oneocr-rs-master/` 内容放入 `vendor/oneocr-rs`，同样删除 `.git`/`target`。若需精确复现，可改用该提交的归档 URL（`https://codeload.github.com/wangfu91/oneocr-rs/zip/d1b3579efbf22f4c2f10f9a94f22487bd9e7d2f3`）。
- `vendor/oneocr-rs` 作为普通源码目录纳入版本控制，不是 git submodule；`/vendor/oneocr-rs/target` 已被根 `.gitignore` 忽略。

## 运行前提（来自上游 README）

- Windows 11；Snipping Tool（`Microsoft.ScreenSketch`）或 Photos 应用中包含 OCR 组件。
- 三个文件必须可被加载：`oneocr.dll`、`oneocr.onemodel`、`onnxruntime.dll`。
- 查找 Snipping Tool 安装目录：

  ```powershell
  Get-AppxPackage Microsoft.ScreenSketch | Select-Object -ExpandProperty InstallLocation
  ```

## P2 需补丁点（本任务不实施）

1. **DLL / 模型绝对路径**
   - 现状：`src/ffi.rs` 通过 `link!("oneocr.dll" "system")` 导入符号；`src/ocr_engine.rs` 的 `OcrEngine::new_with_options` 无路径参数，`get_model_path()` 固定取 `current_exe().parent()/oneocr.onemodel`（常量 `ONE_OCR_MODEL_FILE_NAME`）。
   - 需求：`OcrEngine::new` 应接受 `oneocr.dll` 所在目录与 `oneocr.onemodel` 的绝对路径（或按变体目录组织），模型路径直接传给 `CreateOcrPipeline`。
   - 实现建议：import 库方式无法在运行期换目录，改为 `LoadLibraryExW` + `GetProcAddress` 的动态加载封装，或按变体重命名 DLL 并配套改名 import 库；把 DLL 所在目录作为加载基准，`onnxruntime.dll` 与模型文件放在同目录。
2. **`ImageInput` 的 RGBA 输入**
   - 现状：`ImageInput::Buffer(ImageBuffer<Rgba<u8>, Vec<u8>>)` 已支持内存 RGBA；`FilePath`/`Dynamic` 会在内部转 RGBA。
   - 需求：P2 从剪贴板/截图拿到的通常是 BGRA，调用前需显式转换为 RGBA，避免颜色通道错位影响识别。
3. **`max_recognition_line_count = 1000`**
   - 现状：`OcrOptions::default()` 为 100，合法范围 0–1000；`new_with_options` 会写入 `OcrProcessOptionsSetMaxRecognitionLineCount`。
   - 需求：P2 构造 `OcrOptions { max_recognition_line_count: 1000, ..Default::default() }`，或在引擎创建后调用 `set_max_recognition_line_count(1000)`。
4. **SNIPPINGTOOL / PHOTOS 双变体共存**
   - 现状：`src/ffi.rs` 以裸 DLL 名 `link!("oneocr.dll" "system")` 导入，加载器按搜索顺序解析到单一模块，无法按变体选择不同目录下的同名 DLL。
   - 需求：为每个变体复制 DLL，并通过 `LoadLibraryExW` 以完整路径加载——Windows 加载器按完整路径区分模块，不同路径的同名 DLL 可以共存；每个变体各自持有模型、初始化选项与 pipeline，变体选择由 P2 的 OCR 策略层决定。
5. **错误与释放**
   - `OcrEngine` 的 `Drop` 已释放 pipeline/init/process 选项；补丁后若改为自持 DLL 模块句柄，需在最后一个引擎销毁后再 `FreeLibrary`，避免卸载仍被 pipeline 使用的模块。

实际补丁、双变体加载与集成测试在 P2 阶段执行。
