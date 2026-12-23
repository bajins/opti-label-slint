use crate::errors::OneOcrError;
use crate::ffi::{OneOcrLibrary, RawImage};
use crate::ocr_result::OcrResult;
use crate::{
    ImageInput, ONE_OCR_DLL_FILE_NAME, ONE_OCR_MODEL_FILE_NAME, ONE_OCR_MODEL_KEY, OcrOptions,
};
use image::{DynamicImage, ImageBuffer, Rgba};
use std::ffi::{CString, c_void};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Arc;

// Macros
use crate::check_ocr_call;

/// The `OcrEngine` struct represents the OneOcr processing engine.
///
/// 原生目录可以由调用方指定（`new_at`），使同一进程内可按完整路径加载不同变体目录下的
/// 同名 oneocr.dll；库句柄由 `Arc<OneOcrLibrary>` 共享，最后一个引擎释放后才卸载 DLL。
#[derive(Debug)]
pub struct OcrEngine {
    library: Arc<OneOcrLibrary>,
    init_options: *mut c_void,
    pipeline: *mut c_void,
    process_options: *mut c_void,
    ocr_options: OcrOptions,
}

impl OcrEngine {
    /// Creates a new instance of the OCR engine from the specified native directory.
    ///
    /// 形参 `native_dir`：包含 oneocr.dll、oneocr.onemodel 与 onnxruntime.dll 的目录，
    /// 相对路径会先转为绝对路径，满足 `LoadLibraryExW` 对 DLL 加载目录标志的要求；
    /// 形参 `ocr_options`：识别选项（最大行数、内部缩放分辨率、是否包含词级明细）。
    pub fn new_at(native_dir: &Path, ocr_options: OcrOptions) -> Result<Self, OneOcrError> {
        let native_dir =
            std::path::absolute(native_dir).unwrap_or_else(|_| native_dir.to_path_buf());
        let library = Arc::new(OneOcrLibrary::load(
            &native_dir.join(ONE_OCR_DLL_FILE_NAME),
        )?);
        Self::with_library(
            library,
            &native_dir.join(ONE_OCR_MODEL_FILE_NAME),
            ocr_options,
        )
    }

    /// Creates a new instance of the OCR engine with specified options.
    ///
    /// 默认从当前可执行文件所在目录加载 oneocr.dll 与 oneocr.onemodel，
    /// 与上游版本的目录约定保持一致；需要多目录共存时应使用 [`OcrEngine::new_at`]。
    ///
    /// 形参 `ocr_options`：识别选项。
    pub fn new_with_options(ocr_options: OcrOptions) -> Result<Self, OneOcrError> {
        let native_dir = Self::default_native_dir()?;
        Self::new_at(&native_dir, ocr_options)
    }

    /// Creates a new instance of the OCR engine with default options.
    pub fn new() -> Result<Self, OneOcrError> {
        Self::new_with_options(OcrOptions::default())
    }

    /// 返回当前可执行文件所在目录（上游默认原生目录）。
    fn default_native_dir() -> Result<PathBuf, OneOcrError> {
        let exe_path = std::env::current_exe().map_err(|e| {
            OneOcrError::ModelFileLoadError(format!("Failed to get current executable path: {e}"))
        })?;
        exe_path.parent().map(Path::to_path_buf).ok_or_else(|| {
            OneOcrError::ModelFileLoadError(
                "Failed to get parent directory of current executable".to_string(),
            )
        })
    }

    /// 用已加载的库与模型路径初始化 pipeline/process options。
    ///
    /// 形参 `library`：已加载的 oneocr.dll；
    /// 形参 `model_path`：oneocr.onemodel 的绝对路径；
    /// 形参 `ocr_options`：识别选项。
    ///
    /// 任一原生调用失败时按「process options → pipeline → init options」逆序释放已建句柄，
    /// 不把半初始化资源留给下一次重试；库句柄随 `library` 的 `Arc` 释放。
    fn with_library(
        library: Arc<OneOcrLibrary>,
        model_path: &Path,
        ocr_options: OcrOptions,
    ) -> Result<Self, OneOcrError> {
        let fns = &library.fns;
        let mut init_options: *mut c_void = ptr::null_mut();
        check_ocr_call!(
            unsafe { (fns.create_ocr_init_options)(&mut init_options) },
            "Failed to create init options"
        );

        let mut pipeline: *mut c_void = ptr::null_mut();
        let mut process_options: *mut c_void = ptr::null_mut();
        let initialized = (|| -> Result<(), OneOcrError> {
            // 禁用模型延迟加载：模型必须在 CreateOcrPipeline 时已可读。
            check_ocr_call!(
                unsafe { (fns.set_use_model_delay_load)(init_options, 0) },
                "Failed to set model delay load"
            );

            let model_path =
                CString::new(model_path.to_string_lossy().as_bytes()).map_err(|e| {
                    OneOcrError::ModelFileLoadError(format!(
                        "Failed to convert model path to CString: {e}"
                    ))
                })?;
            let key = CString::new(ONE_OCR_MODEL_KEY).map_err(|e| {
                OneOcrError::InvalidModelKey(format!("Failed to convert model key to CString: {e}"))
            })?;

            check_ocr_call!(
                unsafe {
                    (fns.create_ocr_pipeline)(
                        model_path.as_ptr(),
                        key.as_ptr(),
                        init_options,
                        &mut pipeline,
                    )
                },
                "Failed to create OCR pipeline"
            );

            check_ocr_call!(
                unsafe { (fns.create_ocr_process_options)(&mut process_options) },
                "Failed to create OCR process options"
            );

            check_ocr_call!(
                unsafe {
                    (fns.set_max_recognition_line_count)(
                        process_options,
                        ocr_options.max_recognition_line_count,
                    )
                },
                "Failed to set max recognition line count"
            );

            check_ocr_call!(
                unsafe {
                    (fns.set_resize_resolution)(
                        process_options,
                        ocr_options.resize_resolution.width,
                        ocr_options.resize_resolution.height,
                    )
                },
                "Failed to set resize resolution"
            );

            Ok(())
        })();

        if let Err(error) = initialized {
            unsafe {
                if !process_options.is_null() {
                    (fns.release_ocr_process_options)(process_options);
                }
                if !pipeline.is_null() {
                    (fns.release_ocr_pipeline)(pipeline);
                }
                (fns.release_ocr_init_options)(init_options);
            }
            return Err(error);
        }

        Ok(Self {
            library,
            init_options,
            pipeline,
            process_options,
            ocr_options,
        })
    }

    /// Retrieves the maximum number of lines that can be recognized.
    /// Default is 100.
    pub fn get_max_recognition_line_count(&self) -> Result<i32, OneOcrError> {
        let mut count: i32 = 0;
        check_ocr_call!(
            unsafe {
                (self.library.fns.get_max_recognition_line_count)(self.process_options, &mut count)
            },
            "Failed to get max recognition line count"
        );
        Ok(count)
    }

    /// Sets the maximum number of lines that can be recognized.
    /// Default is 100, range is 0-1000.
    pub fn set_max_recognition_line_count(&self, count: i32) -> Result<(), OneOcrError> {
        check_ocr_call!(
            unsafe {
                (self.library.fns.set_max_recognition_line_count)(self.process_options, count)
            },
            "Failed to set max recognition line count"
        );
        Ok(())
    }

    /// Retrieves the maximum internal resize resolution.
    ///
    /// The `resize resolution` defines the maximum dimensions to which an image will be automatically scaled internally before OCR processing.
    /// It’s a performance and accuracy trade-off rather than a restriction on the original image’s resolution.
    ///
    /// Default is 1152*768.
    pub fn get_resize_resolution(&self) -> Result<(i64, i64), OneOcrError> {
        let mut width: i64 = 0;
        let mut height: i64 = 0;
        check_ocr_call!(
            unsafe {
                (self.library.fns.get_resize_resolution)(
                    self.process_options,
                    &mut width,
                    &mut height,
                )
            },
            "Failed to get resize resolution"
        );
        Ok((width, height))
    }

    /// Sets the maximum internal resize resolution.
    ///
    /// The `resize resolution` defines the maximum dimensions to which an image will be automatically scaled internally before OCR processing.
    /// It’s a performance and accuracy trade-off rather than a restriction on the original image’s resolution.
    ///
    /// The maximum resolution is 1152*768.
    pub fn set_resize_resolution(&self, width: i32, height: i32) -> Result<(), OneOcrError> {
        check_ocr_call!(
            unsafe {
                (self.library.fns.set_resize_resolution)(self.process_options, width, height)
            },
            "Failed to set resize resolution"
        );
        Ok(())
    }

    /// Run OCR processing on an image.
    ///
    /// This method accepts various input types through the `ImageInput` enum
    /// and allows configuration through `OcrOptions`.
    ///
    /// # Arguments
    ///
    /// * `input` - The image input source (file path, image buffer, or dynamic image)
    ///
    /// # Returns
    ///
    /// Returns an `OcrResult` containing the recognized text and associated metadata,
    /// or an error if the OCR processing fails.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use oneocr_rs::{OcrEngine, OcrOptions, ImageInput};
    /// use std::path::Path;
    /// let engine = OcrEngine::new().unwrap();
    ///
    /// // Process from file path
    /// let result = engine.run(Path::new("image.jpg").into()).unwrap();
    /// ```
    ///
    /// ```ignore
    /// // Process from in-memory image buffer
    /// let img_buffer: ImageBuffer<Rgba<u8>, Vec<u8>> = capture_screenshot(); // Your screenshot function
    /// let result = engine.run(img_buffer.into()).unwrap();
    /// ```
    pub fn run(&self, input: ImageInput) -> Result<OcrResult, OneOcrError> {
        let img_rgba = self.load_image(input)?;
        self.run_ocr_on_rgba_image(&img_rgba, self.ocr_options.include_word_level_details)
    }

    /// Loads an image from various input sources and converts it to RGBA format.
    fn load_image(&self, input: ImageInput) -> Result<ImageBuffer<Rgba<u8>, Vec<u8>>, OneOcrError> {
        match input {
            ImageInput::FilePath(path) => {
                let img = image::open(path)?;
                Ok(self.convert_to_rgba(img))
            }
            ImageInput::Buffer(buffer) => Ok(buffer),
            ImageInput::Dynamic(img) => Ok(self.convert_to_rgba(img)),
        }
    }

    /// Converts a DynamicImage to RGBA format.
    fn convert_to_rgba(&self, img: DynamicImage) -> ImageBuffer<Rgba<u8>, Vec<u8>> {
        match img {
            DynamicImage::ImageRgba8(i) => i,
            _ => img.to_rgba8(),
        }
    }

    /// Performs OCR on an RGBA image buffer.
    fn run_ocr_on_rgba_image(
        &self,
        img_rgba: &ImageBuffer<Rgba<u8>, Vec<u8>>,
        word_level_detail: bool,
    ) -> Result<OcrResult, OneOcrError> {
        let (rows, cols) = (img_rgba.height() as i32, img_rgba.width() as i32);
        let step = (img_rgba.sample_layout().height_stride) as i64;
        let data_ptr = img_rgba.as_ptr() as i64;
        let image = RawImage {
            t: 3, // RGBA format identifier expected by the C API
            col: cols,
            row: rows,
            _unk: 0,
            step,
            data_ptr,
        };

        let mut ocr_result: *mut c_void = ptr::null_mut();
        check_ocr_call!(
            unsafe {
                (self.library.fns.run_ocr_pipeline)(
                    self.pipeline,
                    &image,
                    self.process_options,
                    &mut ocr_result,
                )
            },
            "Failed to run OCR pipeline"
        );

        OcrResult::new(ocr_result, word_level_detail, Arc::clone(&self.library))
    }
}

impl Drop for OcrEngine {
    fn drop(&mut self) {
        // 先释放原生句柄；库句柄在字段析构时随 Arc 归零才卸载 DLL。
        unsafe {
            let fns = &self.library.fns;
            if !self.pipeline.is_null() {
                (fns.release_ocr_pipeline)(self.pipeline);
            }
            if !self.process_options.is_null() {
                (fns.release_ocr_process_options)(self.process_options);
            }
            if !self.init_options.is_null() {
                (fns.release_ocr_init_options)(self.init_options);
            }
        }
    }
}

// 安全依据：引擎只允许转移所有权、不允许安全代码并发共享；原生函数表可跨线程调用，
// pipeline/process options 的使用由调用方（ol-ocr 的池租约与每实例互斥量）串行化。
// `Sync` 不在此断言：`run(&self)` 与选项设置会改写原生 pipeline 状态，任何安全调用方
// 的并发共享都必须自带互斥保护。
unsafe impl Send for OcrEngine {}
