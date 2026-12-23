use crate::errors::OneOcrError;
use crate::ffi::OneOcrLibrary;
use crate::ocr_line::OcrLine;
use serde::Serialize;
use std::ffi::c_void;
use std::ptr;
use std::sync::Arc;

// Macros
use crate::check_ocr_call;

/// The `OcrResult` struct represents the result of an OCR operation.
/// It contains the recognized text lines, their bounding boxes, and the image angle.
#[derive(Debug, Serialize)]
pub struct OcrResult {
    /// 结果解析与释放所依赖的库句柄：确保行/词数据在 DLL 卸载前可用。
    #[serde(skip)]
    library: Arc<OneOcrLibrary>,
    #[serde(skip_serializing)]
    result_handle: *mut c_void,
    /// 全文：非空行文本按引擎返回顺序以换行拼接。
    pub text: String,
    pub lines: Vec<OcrLine>,
    pub image_angle: f32,
}

impl OcrResult {
    /// 解析原生结果句柄。
    ///
    /// 形参 `result_handle`：`RunOcrPipeline` 输出句柄；
    /// 形参 `word_level_detail`：是否解析词级明细；
    /// 形参 `library`：解析与释放函数所在的库句柄。
    pub(crate) fn new(
        result_handle: *mut c_void,
        word_level_detail: bool,
        library: Arc<OneOcrLibrary>,
    ) -> Result<Self, OneOcrError> {
        match Self::parse(result_handle, word_level_detail, &library) {
            Ok(result) => Ok(result),
            Err(error) => {
                // 解析中途失败时释放原生结果句柄，避免每次失败泄漏一份原生内存。
                unsafe { (library.fns.release_ocr_result)(result_handle) };
                Err(error)
            }
        }
    }

    /// 逐行解析原生结果句柄；失败时由调用方负责释放结果句柄。
    ///
    /// 形参 `result_handle`：`RunOcrPipeline` 输出句柄；
    /// 形参 `word_level_detail`：是否解析词级明细；
    /// 形参 `library`：解析与释放函数所在的库句柄。
    fn parse(
        result_handle: *mut c_void,
        word_level_detail: bool,
        library: &Arc<OneOcrLibrary>,
    ) -> Result<Self, OneOcrError> {
        let fns = &library.fns;
        let mut line_count: i64 = 0;
        check_ocr_call!(
            unsafe { (fns.get_ocr_line_count)(result_handle, &mut line_count) },
            "Failed to get line count"
        );
        let mut lines = Vec::with_capacity(line_count as usize);
        for i in 0..line_count {
            let mut line: *mut c_void = ptr::null_mut();
            check_ocr_call!(
                unsafe { (fns.get_ocr_line)(result_handle, i, &mut line) },
                "Failed to get line"
            );
            let ocr_line = OcrLine::new(line, word_level_detail, Arc::clone(library))?;
            lines.push(ocr_line);
        }
        let mut angle: f32 = 0.0;
        check_ocr_call!(
            unsafe { (fns.get_image_angle)(result_handle, &mut angle) },
            "Failed to get image angle"
        );

        // 与参考实现一致：全文只拼接非空行文本（空白行仍保留在 lines 中）。
        let text = lines
            .iter()
            .map(|line| line.text.as_str())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n");

        Ok(Self {
            library: Arc::clone(library),
            result_handle,
            text,
            lines,
            image_angle: angle,
        })
    }

    /// 图片整体文本角度（度），对应参考实现的 `textAngle`。
    pub fn text_angle(&self) -> f32 {
        self.image_angle
    }
}

impl Drop for OcrResult {
    fn drop(&mut self) {
        unsafe { (self.library.fns.release_ocr_result)(self.result_handle) };
    }
}
