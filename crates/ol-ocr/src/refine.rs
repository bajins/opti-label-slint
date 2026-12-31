//! 标签块裁剪重识别：对整图 OCR 聚类出的标签区域裁剪放大后二次识别。
//!
//! 核心逻辑：仅对宽高为正的标签块、且块面积占原图比例低于上限（裁剪才有分辨率收益）的
//! 区域执行裁剪；四边外扩 `max(8px, 2% × 较长边)` 并压回图像边界，裁剪图经注入的引擎
//! 路由器重新识别，非空白行按引擎顺序以 `\n` 拼接。块精识别以内置 3 个工作线程并行，
//! 结果按输入块顺序装配，保证与串行实现同一输出顺序；单块异常或空白结果返回 `None`，
//! 由调用方回退首遍块文本。
//! 设计意图：重识别是整图识别失败时的补偿通道，任何异常都不得中断匹配流程；原图优先复用
//! 条码任务已解码的共享图，缺失时按路径只读一次，避免每块重复读盘解码。

use std::panic::AssertUnwindSafe;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use image::DynamicImage;
use ol_core::javacompat::str::java_is_blank;
use ol_core::rule::block::{LabelBlock, OcrTextBlock};
use tracing::warn;

use crate::engine::EngineSelection;
use crate::pipeline::OcrEngineRouter;

#[cfg(test)]
use ol_core::error::AppError;

/// 区域面积占原图面积上限：达到即视为裁剪无分辨率收益，放弃重识别。
pub const MAX_AREA_RATIO: f64 = 0.5;

/// 外扩边距比例：取标签块较长边的 2% 作为上下文余量。
pub const MARGIN_RATIO: f64 = 0.02;

/// 最小外扩边距（像素），保证小区域也有基本余量。
pub const MIN_MARGIN_PX: i32 = 8;

/// 块精识别工作线程数；与 OCR 引擎池容量一致，避免超出借用队列空等。
pub const BLOCK_WORKERS: usize = 3;

/// 裁剪框（像素坐标与尺寸，已压回原图范围）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CropBounds {
    /// 左上角 x 坐标。
    pub left: u32,
    /// 左上角 y 坐标。
    pub top: u32,
    /// 裁剪宽度；可能为 0（块完全落在图像外）。
    pub width: u32,
    /// 裁剪高度；可能为 0（块完全落在图像外）。
    pub height: u32,
}

/// 计算标签区域的裁剪框：四边外扩后压回图像边界。
///
/// 外扩量取 `max(8px, round(2% × 块较长边))`：小区域保底最小余量，大区域按比例留出上下文；
/// 负坐标与越界尺寸统一压回图像范围，越高/越宽部分截断。
///
/// 形参 `block`：标签块（提供区域包围盒）；
/// 形参 `image_width`：原图宽（裁剪框右边界上限）；
/// 形参 `image_height`：原图高（裁剪框下边界上限）。
#[must_use]
pub fn crop_bounds(block: &LabelBlock, image_width: u32, image_height: u32) -> CropBounds {
    let margin = (MARGIN_RATIO * f64::from(block.width.max(block.height))).round() as i32;
    let margin = margin.max(MIN_MARGIN_PX);
    let image_width = i64::from(image_width);
    let image_height = i64::from(image_height);
    // 以 i64 计算外扩与边界，避免极端坐标在 i32 上溢出。
    let left = (i64::from(block.x) - i64::from(margin)).clamp(0, image_width);
    let top = (i64::from(block.y) - i64::from(margin)).clamp(0, image_height);
    let right =
        (i64::from(block.x) + i64::from(block.width) + i64::from(margin)).clamp(0, image_width);
    let bottom =
        (i64::from(block.y) + i64::from(block.height) + i64::from(margin)).clamp(0, image_height);
    CropBounds {
        left: left as u32,
        top: top as u32,
        width: (right - left).max(0) as u32,
        height: (bottom - top).max(0) as u32,
    }
}

/// 裁剪单个标签区域并重新识别。
///
/// 守卫顺序：退化块（宽/高非正）→ 区域面积占原图比例达上限 → 裁剪框为空，任一命中返回
/// `None`；通过后调用引擎内存图像入口识别，非空白行以 `\n` 拼接；引擎异常或结果空白同样
/// 返回 `None`，由调用方回退首遍块文本。
///
/// 形参 `image`：已解码原图；
/// 形参 `block`：标签块（包围盒位于原图像素坐标系）；
/// 形参 `selection`：本次识别生效的引擎与档位快照；
/// 形参 `engine`：引擎路由器（按生效引擎分派裁剪图识别）；
/// 形参 `image_path`：图片路径，仅用于诊断日志。
pub fn refine_block(
    image: &DynamicImage,
    block: &LabelBlock,
    selection: EngineSelection,
    engine: &dyn OcrEngineRouter,
    image_path: &str,
) -> Option<String> {
    // 退化块无裁剪意义，先于读图与引擎调用直接跳过。
    if block.width <= 0 || block.height <= 0 {
        return None;
    }
    let image_area = f64::from(image.width()) * f64::from(image.height());
    let block_area = f64::from(block.width) * f64::from(block.height);
    // 裁剪几乎等于整图时重识别无分辨率收益，直接放弃。
    if image_area <= 0.0 || block_area >= image_area * MAX_AREA_RATIO {
        return None;
    }
    let bounds = crop_bounds(block, image.width(), image.height());
    if bounds.width == 0 || bounds.height == 0 {
        return None;
    }
    let crop = image.crop_imm(bounds.left, bounds.top, bounds.width, bounds.height);
    match engine.recognize_image(selection, &crop) {
        Ok(blocks) => {
            let text = join_non_blank_lines(&blocks);
            if java_is_blank(&text) {
                None
            } else {
                Some(text)
            }
        }
        Err(error) => {
            warn!(
                "标签区域重识别失败(image={image_path}, block={}x{}): {error}",
                block.width, block.height
            );
            None
        }
    }
}

/// 对多个标签块并行裁剪重识别，结果按输入块顺序装配。
///
/// 原图优先使用调用方已解码的共享图；缺失时按路径只读一次，读取失败则全部返回 `None`。
/// 内置 [`BLOCK_WORKERS`] 个工作线程从共享下标取块，任何单块 panic 均折算为 `None`，
/// 不向调用方传播（与源项目单块异常回退首遍文本语义一致）。
///
/// 形参 `image_path`：原图路径（共享图缺失时用于读盘与诊断）；
/// 形参 `blocks`：待重识别的标签块列表（顺序即装配顺序）；
/// 形参 `selection`：本次识别生效的引擎与档位快照；
/// 形参 `engine`：引擎路由器；
/// 形参 `source_image`：已解码原图共享实例，`None` 表示按路径懒加载。
#[must_use]
pub fn refine_blocks(
    image_path: &str,
    blocks: &[LabelBlock],
    selection: EngineSelection,
    engine: &dyn OcrEngineRouter,
    source_image: Option<&DynamicImage>,
) -> Vec<Option<String>> {
    if blocks.is_empty() {
        return Vec::new();
    }
    let owned_source;
    let image = match source_image {
        Some(image) => image,
        None => match image::open(image_path) {
            Ok(image) => {
                owned_source = image;
                &owned_source
            }
            Err(error) => {
                warn!("标签区域重识别读取原图失败: {image_path} ({error})");
                return vec![None; blocks.len()];
            }
        },
    };
    let results: Mutex<Vec<Option<String>>> = Mutex::new(vec![None; blocks.len()]);
    let next = AtomicUsize::new(0);
    let worker_count = BLOCK_WORKERS.min(blocks.len());
    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            let _handle = scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(block) = blocks.get(index) else {
                        break;
                    };
                    // 单块识别链路上的 panic 折算为回退（None），避免穿透线程作用域中断匹配。
                    let text = std::panic::catch_unwind(AssertUnwindSafe(|| {
                        refine_block(image, block, selection, engine, image_path)
                    }))
                    .ok()
                    .flatten();
                    let mut guard = match results.lock() {
                        Ok(guard) => guard,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    if let Some(slot) = guard.get_mut(index) {
                        *slot = text;
                    }
                }
            });
        }
    });
    results
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 把引擎输出行过滤空白后以 `\n` 拼接。
///
/// 形参 `blocks`：引擎返回的文本行列表。
fn join_non_blank_lines(blocks: &[OcrTextBlock]) -> String {
    let mut lines: Vec<&str> = Vec::with_capacity(blocks.len());
    for block in blocks {
        if !java_is_blank(&block.text) {
            lines.push(&block.text);
        }
    }
    lines.join("\n")
}

/// 测试用引擎路由器：记录裁剪图尺寸与并发度，按宽度决定失败或返回文本。
#[cfg(test)]
struct RecordingRouter {
    /// 已识别的裁剪图尺寸（宽, 高）。
    calls: Mutex<Vec<(u32, u32)>>,
    /// 当前并发识别数。
    active: AtomicUsize,
    /// 观测到的最大并发识别数。
    max_active: AtomicUsize,
    /// 每次识别的模拟耗时。
    delay: std::time::Duration,
    /// 返回错误的裁剪图宽度集合。
    fail_widths: Vec<u32>,
}

#[cfg(test)]
impl RecordingRouter {
    /// 构造路由器。
    ///
    /// 形参 `delay`：每次识别的模拟耗时；
    /// 形参 `fail_widths`：返回错误的裁剪图宽度集合。
    fn new(delay: std::time::Duration, fail_widths: Vec<u32>) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
            delay,
            fail_widths,
        }
    }

    /// 返回已记录调用尺寸的副本。
    fn calls(&self) -> Vec<(u32, u32)> {
        match self.calls.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }
}

#[cfg(test)]
impl OcrEngineRouter for RecordingRouter {
    fn effective(
        &self,
        _config: &dyn crate::pipeline::OcrConfigPort,
    ) -> Result<EngineSelection, AppError> {
        Ok(EngineSelection {
            engine: ol_core::model::OcrEngineType::RustPaddleOcr,
            tier: ol_core::model::ModelTier::V6Small,
        })
    }

    fn recognize_file(
        &self,
        _selection: EngineSelection,
        _path: &std::path::Path,
    ) -> Result<Vec<OcrTextBlock>, AppError> {
        Err(AppError::internal("测试路由器不支持文件识别"))
    }

    fn recognize_image(
        &self,
        _selection: EngineSelection,
        image: &DynamicImage,
    ) -> Result<Vec<OcrTextBlock>, AppError> {
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active.fetch_max(active, Ordering::SeqCst);
        if let Ok(mut guard) = self.calls.lock() {
            guard.push((image.width(), image.height()));
        }
        std::thread::sleep(self.delay);
        self.active.fetch_sub(1, Ordering::SeqCst);
        if self.fail_widths.contains(&image.width()) {
            return Err(AppError::internal("裁剪图识别失败"));
        }
        Ok(vec![OcrTextBlock {
            text: format!("refined-{}x{}", image.width(), image.height()),
            x: 0,
            y: 0,
            width: 0,
            height: 0,
            confidence: 0.9,
        }])
    }

    fn warm_up(&self, _selection: EngineSelection) -> Result<(), AppError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use image::{DynamicImage, Rgba, RgbaImage};
    use ol_core::model::{ModelTier, OcrEngineType};
    use ol_core::rule::block::LabelBlock;

    use super::{RecordingRouter, crop_bounds, refine_blocks};
    use crate::engine::EngineSelection;

    /// 创建本测试独占的临时目录（`%TEMP%/ol-ocr-refine-<pid>-<seq>`）。
    ///
    /// 形参 `label`：用途标识，拼入目录名便于识别残留。
    fn temp_dir(label: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ol-ocr-refine-{label}-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 删除临时目录；Windows 上文件句柄可能延迟释放，因此短间隔重试。
    ///
    /// 形参 `dir`：待删除目录。
    fn cleanup(dir: &Path) {
        for _ in 0..50 {
            if fs::remove_dir_all(dir).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        fs::remove_dir_all(dir).unwrap();
    }

    /// 写入指定尺寸的白色 PNG 并返回路径。
    ///
    /// 形参 `dir`：目标目录；
    /// 形参 `width`：图像宽；
    /// 形参 `height`：图像高。
    fn write_white_png(dir: &Path, width: u32, height: u32) -> PathBuf {
        let image = DynamicImage::ImageRgba8(RgbaImage::from_pixel(
            width,
            height,
            Rgba([255, 255, 255, 255]),
        ));
        let path = dir.join(format!("canvas-{width}x{height}.png"));
        image.save(&path).unwrap();
        path
    }

    /// 构造标签块。
    ///
    /// 形参 `x`：左上角 x；
    /// 形参 `y`：左上角 y；
    /// 形参 `width`：宽；
    /// 形参 `height`：高。
    fn block(x: i32, y: i32, width: i32, height: i32) -> LabelBlock {
        LabelBlock {
            x,
            y,
            width,
            height,
            text: format!("{x},{y}"),
            line_indices: vec![0],
        }
    }

    /// 返回测试选择的生效引擎。
    fn selection() -> EngineSelection {
        EngineSelection {
            engine: OcrEngineType::RustPaddleOcr,
            tier: ModelTier::V6Small,
        }
    }

    #[test]
    fn should_crop_with_margin_and_keep_input_order() {
        let dir = temp_dir("order");
        let path = write_white_png(&dir, 1000, 1000);
        let image = image::open(&path).unwrap();
        let router = RecordingRouter::new(Duration::ZERO, Vec::new());
        let blocks = vec![
            block(100, 100, 100, 50),
            block(0, 0, 900, 900),
            block(500, 300, 200, 100),
        ];
        let refined = refine_blocks(
            path.to_str().unwrap(),
            &blocks,
            selection(),
            &router,
            Some(&image),
        );
        assert_eq!(refined[0].as_deref(), Some("refined-116x66"));
        // 面积达到原图一半：跳过重识别。
        assert_eq!(refined[1], None);
        assert_eq!(refined[2].as_deref(), Some("refined-216x116"));
        let mut calls = router.calls();
        calls.sort_unstable();
        assert_eq!(calls, vec![(116, 66), (216, 116)]);
        cleanup(&dir);
    }

    #[test]
    fn should_fallback_on_engine_error_and_skip_empty_crop() {
        let dir = temp_dir("error");
        let path = write_white_png(&dir, 400, 400);
        let image = image::open(&path).unwrap();
        let router = RecordingRouter::new(Duration::ZERO, vec![116]);
        let blocks = vec![
            block(10, 10, 100, 50),
            // 完全位于图像外：裁剪框为空，直接回退。
            block(5000, 5000, 10, 10),
        ];
        let refined = refine_blocks(
            path.to_str().unwrap(),
            &blocks,
            selection(),
            &router,
            Some(&image),
        );
        assert_eq!(refined, vec![None, None]);
        cleanup(&dir);
    }

    #[test]
    fn should_refine_in_parallel_and_preserve_block_order() {
        let dir = temp_dir("parallel");
        let path = write_white_png(&dir, 800, 800);
        let image = image::open(&path).unwrap();
        let router = RecordingRouter::new(Duration::from_millis(25), Vec::new());
        let mut blocks = Vec::new();
        for index in 0..6 {
            blocks.push(block(10 + index * 90, 10, 10 + index * 10, 20));
        }
        let refined = refine_blocks(
            path.to_str().unwrap(),
            &blocks,
            selection(),
            &router,
            Some(&image),
        );
        // 输出顺序严格对应输入顺序，且每个块使用自身裁剪尺寸。
        for (index, text) in refined.iter().enumerate() {
            let width = u32::try_from(10 + index as i32 * 10 + 16).unwrap();
            assert_eq!(
                text.as_deref(),
                Some(format!("refined-{width}x36").as_str())
            );
        }
        // 6 个块分摊到 3 个工作线程：应观测到并发执行。
        assert!(
            router.max_active.load(Ordering::SeqCst) >= 2,
            "未观测到并行精识别"
        );
        cleanup(&dir);
    }

    #[test]
    fn should_return_none_for_all_blocks_when_source_image_missing() {
        let dir = temp_dir("missing");
        let path = dir.join("missing.png");
        let router = RecordingRouter::new(Duration::ZERO, Vec::new());
        let blocks = vec![block(10, 10, 100, 50)];
        let refined = refine_blocks(path.to_str().unwrap(), &blocks, selection(), &router, None);
        assert_eq!(refined, vec![None]);
        assert!(router.calls().is_empty());
        cleanup(&dir);
    }

    #[test]
    fn should_reuse_shared_source_image_without_disk_read() {
        let image =
            DynamicImage::ImageRgba8(RgbaImage::from_pixel(200, 200, Rgba([255, 255, 255, 255])));
        let router = RecordingRouter::new(Duration::ZERO, Vec::new());
        let blocks = vec![block(10, 10, 20, 20)];
        let refined = refine_blocks(
            "C:/definitely-missing/ol-refine.png",
            &blocks,
            selection(),
            &router,
            Some(&image),
        );
        assert_eq!(refined[0].as_deref(), Some("refined-36x36"));
    }

    #[test]
    fn should_clamp_crop_bounds_to_image_edges() {
        let bounds = crop_bounds(&block(-10, -10, 30, 30), 50, 40);
        assert_eq!(bounds.left, 0);
        assert_eq!(bounds.top, 0);
        // 右/下边界分别压回图像宽高。
        assert_eq!(bounds.width, 28);
        assert_eq!(bounds.height, 28);
        let edge = crop_bounds(&block(40, 30, 20, 20), 50, 40);
        assert_eq!(edge.left, 32);
        assert_eq!(edge.top, 22);
        assert_eq!(edge.width, 18);
        assert_eq!(edge.height, 18);
    }
}
