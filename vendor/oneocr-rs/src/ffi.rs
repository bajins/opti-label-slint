use std::ffi::{c_char, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::core::{PCSTR, PCWSTR};

use crate::errors::OneOcrError;

/// 生成 OneOCR 导出函数表及解析逻辑。
///
/// 每项为「字段名、导出名、函数签名」三元组；解析失败时返回缺少的导出名，
/// 让上层错误信息能直接定位是 DLL 版本不匹配还是文件损坏。
macro_rules! one_ocr_fns {
    ($(($field:ident, $name:literal, $ty:ty)),+ $(,)?) => {
        /// 已解析的 oneocr.dll 导出函数。
        pub(crate) struct OneOcrFns {
            $(pub(crate) $field: $ty,)+
        }

        impl OneOcrFns {
            /// 从已加载模块解析全部导出函数。
            ///
            /// 形参 `module`：已通过 `LoadLibraryExW` 载入的 oneocr.dll 模块句柄。
            unsafe fn resolve(module: HMODULE) -> Result<Self, OneOcrError> {
                Ok(Self {
                    $($field: {
                        let symbol = unsafe {
                            GetProcAddress(module, PCSTR(concat!($name, "\0").as_ptr()))
                        };
                        let Some(symbol) = symbol else {
                            return Err(OneOcrError::MissingExportError($name.to_string()));
                        };
                        // FARPROC 与具体签名同宽；导出签名由 DLL 固定约定，调用点按声明使用。
                        unsafe {
                            std::mem::transmute::<
                                unsafe extern "system" fn() -> isize,
                                $ty,
                            >(symbol)
                        }
                    },)+
                })
            }
        }
    };
}

one_ocr_fns! {
    (
        create_ocr_init_options,
        "CreateOcrInitOptions",
        unsafe extern "system" fn(init_option: *mut *mut c_void) -> i32
    ),
    (
        set_use_model_delay_load,
        "OcrInitOptionsSetUseModelDelayLoad",
        unsafe extern "system" fn(init_option: *mut c_void, delay_load: u8) -> i32
    ),
    (
        create_ocr_pipeline,
        "CreateOcrPipeline",
        unsafe extern "system" fn(
            model_path: *const c_char,
            key: *const c_char,
            ctx: *mut c_void,
            pipeline: *mut *mut c_void
        ) -> i32
    ),
    (
        create_ocr_process_options,
        "CreateOcrProcessOptions",
        unsafe extern "system" fn(option: *mut *mut c_void) -> i32
    ),
    (
        get_max_recognition_line_count,
        "OcrProcessOptionsGetMaxRecognitionLineCount",
        unsafe extern "system" fn(option: *mut c_void, count: *mut i32) -> i32
    ),
    (
        set_max_recognition_line_count,
        "OcrProcessOptionsSetMaxRecognitionLineCount",
        unsafe extern "system" fn(option: *mut c_void, count: i32) -> i32
    ),
    (
        get_resize_resolution,
        "OcrProcessOptionsGetResizeResolution",
        unsafe extern "system" fn(option: *mut c_void, width: *mut i64, height: *mut i64) -> i32
    ),
    (
        set_resize_resolution,
        "OcrProcessOptionsSetResizeResolution",
        unsafe extern "system" fn(option: *mut c_void, width: i32, height: i32) -> i32
    ),
    (
        run_ocr_pipeline,
        "RunOcrPipeline",
        unsafe extern "system" fn(
            pipeline: *mut c_void,
            image: *const RawImage,
            process_options: *mut c_void,
            result: *mut *mut c_void
        ) -> i32
    ),
    (
        get_image_angle,
        "GetImageAngle",
        unsafe extern "system" fn(pipeline: *mut c_void, angle: *mut f32) -> i32
    ),
    (
        get_ocr_line_count,
        "GetOcrLineCount",
        unsafe extern "system" fn(result: *mut c_void, count: *mut i64) -> i32
    ),
    (
        get_ocr_line,
        "GetOcrLine",
        unsafe extern "system" fn(result: *mut c_void, index: i64, line: *mut *mut c_void) -> i32
    ),
    (
        get_ocr_line_content,
        "GetOcrLineContent",
        unsafe extern "system" fn(line: *mut c_void, content: *mut *const c_char) -> i32
    ),
    (
        get_ocr_line_bounding_box,
        "GetOcrLineBoundingBox",
        unsafe extern "system" fn(line: *mut c_void, bbox: *mut *const RawBBox) -> i32
    ),
    (
        get_ocr_line_style,
        "GetOcrLineStyle",
        unsafe extern "system" fn(line: *mut c_void, style: *mut i32, confidence: *mut f32) -> i32
    ),
    (
        get_ocr_line_word_count,
        "GetOcrLineWordCount",
        unsafe extern "system" fn(line: *mut c_void, count: *mut i64) -> i32
    ),
    (
        get_ocr_word,
        "GetOcrWord",
        unsafe extern "system" fn(line: *mut c_void, index: i64, word: *mut *mut c_void) -> i32
    ),
    (
        get_ocr_word_content,
        "GetOcrWordContent",
        unsafe extern "system" fn(word: *mut c_void, content: *mut *const c_char) -> i32
    ),
    (
        get_ocr_word_bounding_box,
        "GetOcrWordBoundingBox",
        unsafe extern "system" fn(word: *mut c_void, bbox: *mut *const RawBBox) -> i32
    ),
    (
        get_ocr_word_confidence,
        "GetOcrWordConfidence",
        unsafe extern "system" fn(word: *mut c_void, confidence: *mut f32) -> i32
    ),
    (
        release_ocr_result,
        "ReleaseOcrResult",
        unsafe extern "system" fn(result: *mut c_void)
    ),
    (
        release_ocr_init_options,
        "ReleaseOcrInitOptions",
        unsafe extern "system" fn(init_options: *mut c_void)
    ),
    (
        release_ocr_pipeline,
        "ReleaseOcrPipeline",
        unsafe extern "system" fn(pipeline: *mut c_void)
    ),
    (
        release_ocr_process_options,
        "ReleaseOcrProcessOptions",
        unsafe extern "system" fn(process_options: *mut c_void)
    ),
}

/// 按完整路径动态载入的 oneocr.dll：模块句柄与导出函数表。
///
/// 动态加载使 SnippingTool 与 Photos 两个变体目录下的同名 DLL 能在同一进程共存：
/// 函数调用总是经由本模块解析出的地址，不会命中另一个变体的静态导入。
pub(crate) struct OneOcrLibrary {
    module: HMODULE,
    pub(crate) fns: OneOcrFns,
    path: PathBuf,
}

impl OneOcrLibrary {
    /// 动态加载 oneocr.dll 并解析全部导出函数。
    ///
    /// 形参 `dll_path`：oneocr.dll 的完整路径；其依赖（onnxruntime.dll）优先从同目录解析，
    /// 其次从 System32 解析，避免受当前工作目录与 PATH 影响。
    pub(crate) fn load(dll_path: &Path) -> Result<Self, OneOcrError> {
        let wide_path: Vec<u16> = dll_path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let module = unsafe {
            LoadLibraryExW(
                PCWSTR(wide_path.as_ptr()),
                None,
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        }
        .map_err(|error| {
            OneOcrError::LibraryLoadError(format!("{} ({error})", dll_path.display()))
        })?;

        let fns = match unsafe { OneOcrFns::resolve(module) } {
            Ok(fns) => fns,
            Err(error) => {
                // 解析失败立即卸载，避免半初始化模块与引用计数泄漏。
                unsafe {
                    let _ = FreeLibrary(module);
                }
                return Err(error);
            }
        };

        Ok(Self {
            module,
            fns,
            path: dll_path.to_path_buf(),
        })
    }
}

impl Drop for OneOcrLibrary {
    fn drop(&mut self) {
        // 调用方必须先释放 pipeline/init/process options，最后才由本模块卸载 DLL。
        unsafe {
            let _ = FreeLibrary(self.module);
        }
    }
}

impl std::fmt::Debug for OneOcrLibrary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OneOcrLibrary")
            .field("path", &self.path)
            .finish()
    }
}

// 安全依据：函数指针只读共享且可跨线程调用；模块句柄只在引用计数归零时释放，
// 引擎实例由借用池保证同一时刻仅一个线程使用其 pipeline/process options。
unsafe impl Send for OneOcrLibrary {}
unsafe impl Sync for OneOcrLibrary {}

/// This `RawImage` struct represents an image in a format suitable for OCR processing. Used for FFI.
///  - t: Type of the image (e.g., RGB, RGBA).
///  - col: Number of columns (width) in the image.
///  - row: Number of rows (height) in the image.
///  - _unk: Unknown field, possibly reserved for future use.
///  - step: Step size in bytes for each row of the image data.
///  - data_ptr: Pointer to the image data in memory.
#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct RawImage {
    pub t: i32,
    pub col: i32,
    pub row: i32,
    pub _unk: i32,
    pub step: i64,
    pub data_ptr: i64,
}

/// This `RawBBox` struct represents a bounding box in 2D space, used for FFI.
#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct RawBBox {
    pub x1: f32,
    pub y1: f32,
    pub x2: f32,
    pub y2: f32,
    pub x3: f32,
    pub y3: f32,
    pub x4: f32,
    pub y4: f32,
}
