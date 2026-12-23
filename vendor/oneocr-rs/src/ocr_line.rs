use crate::bounding_box::BoundingBox;
use crate::errors::OneOcrError;
use crate::ffi::{OneOcrLibrary, RawBBox};
use crate::ocr_word::OcrWord;
use serde::Serialize;
use std::ffi::{CStr, c_char, c_void};
use std::ptr;
use std::sync::Arc;

// Macros
use crate::check_ocr_call;

/// The `OcrLine` struct represents a line of text recognized by the OCR engine.
/// It contains the recognized text, its bounding box, and optionally the words within the line.
#[derive(Debug, Serialize)]
pub struct OcrLine {
    /// 行级后置查询（行样式）所依赖的库句柄。
    #[serde(skip)]
    library: Arc<OneOcrLibrary>,
    #[serde(skip_serializing)]
    line_handle: *mut c_void,
    pub text: String,
    pub bounding_box: BoundingBox,
    pub words: Option<Vec<OcrWord>>,
}

impl OcrLine {
    /// 解析原生行句柄。
    ///
    /// 形参 `line_handle`：结果中的行句柄；
    /// 形参 `word_level_detail`：是否解析词级明细；
    /// 形参 `library`：解析函数所在的库句柄。
    pub(crate) fn new(
        line_handle: *mut c_void,
        word_level_detail: bool,
        library: Arc<OneOcrLibrary>,
    ) -> Result<Self, OneOcrError> {
        let fns = &library.fns;
        let mut line_content: *const c_char = ptr::null();
        check_ocr_call!(
            unsafe { (fns.get_ocr_line_content)(line_handle, &mut line_content) },
            "Failed to get line content"
        );
        let line_content_cstr = unsafe { CStr::from_ptr(line_content) };
        let line_content_str = line_content_cstr.to_string_lossy().to_string();

        let mut bounding_box_ptr: *const RawBBox = ptr::null();
        check_ocr_call!(
            unsafe { (fns.get_ocr_line_bounding_box)(line_handle, &mut bounding_box_ptr) },
            "Failed to get line bounding box"
        );

        if bounding_box_ptr.is_null() {
            return Err(OneOcrError::OcrApiError {
                result: -1,
                message: "GetOcrLineBoundingBox returned a null pointer.".to_string(),
            });
        }

        let raw_bbox = unsafe { ptr::read(bounding_box_ptr) };
        let bounding_box = BoundingBox::new(raw_bbox);

        if !word_level_detail {
            return Ok(Self {
                library,
                line_handle,
                text: line_content_str,
                bounding_box,
                words: None,
            });
        }

        let mut word_count: i64 = 0;
        check_ocr_call!(
            unsafe { (fns.get_ocr_line_word_count)(line_handle, &mut word_count) },
            "Failed to get word count"
        );
        let mut words = Vec::with_capacity(word_count as usize);
        for i in 0..word_count {
            let mut word: *mut c_void = ptr::null_mut();
            check_ocr_call!(
                unsafe { (fns.get_ocr_word)(line_handle, i, &mut word) },
                "Failed to get word"
            );

            let ocr_word = OcrWord::new(word, &library)?;

            words.push(ocr_word);
        }

        Ok(Self {
            library,
            line_handle,
            text: line_content_str,
            bounding_box,
            words: Some(words),
        })
    }

    /// Get the line style and confidence score.
    ///  - Returns a tuple containing:
    ///    - A boolean indicating if the line is handwritten (true) or printed (false).
    ///    - A confidence score (0.0-1.0) indicating the certainty of the classification.
    ///      - 0.0: Handwritten
    ///      - 1.0: Printed
    ///  - Returns an error if the OCR API call fails.
    pub fn get_line_style(&self) -> Result<(bool, f32), OneOcrError> {
        // style: 0 = Handwritten, 1 = Printed
        let mut style: i32 = 0;
        // handwritten_confidence: 0.0 = Handwritten, 1.0 = Printed
        let mut handwritten_confidence: f32 = 0.0;

        check_ocr_call!(
            unsafe {
                (self.library.fns.get_ocr_line_style)(
                    self.line_handle,
                    &mut style,
                    &mut handwritten_confidence,
                )
            },
            "Failed to get OCR line style"
        );

        Ok((style == 0, handwritten_confidence))
    }
}

impl PartialEq for OcrLine {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text
            && self.bounding_box == other.bounding_box
            && self.words == other.words
    }
}
