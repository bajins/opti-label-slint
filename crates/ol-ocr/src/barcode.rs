//! 基于 rxing 的条码扫描器：二维矩阵码专用入口与一维码/二维码通用入口。
//!
//! 核心逻辑：复刻源项目 ZXing 扫描策略——逐格式独立的多码扫描避免先命中的码按边界切分
//! 破坏其他格式；QR/DataMatrix 整图未命中时降级为重叠瓦片网格扫描，小图再按 2/3 倍放大
//! 用小瓦片细扫，大图用细步长把码体中心逼近瓦片中心；瓦片结果按提交顺序合并、按文本去重，
//! 定位点先平移再按放大倍数折算回原图。
//! 设计意图：不引入 ZBar/BarLeader 原生依赖，二维兜底由 rxing 网格扫描覆盖；输入端统一转
//! 灰度后交给 rxing 的混合二值化器，扫描器本身无状态，可被多线程并发复用。全图二值化结果
//! 只计算一次，多个矩阵格式并行扫描共享同一黑矩阵（对齐源 `ZXingMultiQrReader.detectMatrix`）；
//! 灰度源与瓦片裁剪均为零拷贝视图，避免大图扫描时的整图与逐瓦片缓冲复制。

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use image::{DynamicImage, GrayImage, imageops};
use ol_core::error::AppError;
use ol_core::model::ocr::{Barcode, BarcodeBbox};
use ol_core::perf;
use rxing::common::{BitArray, BitMatrix, HybridBinarizer, LineOrientation, Result as RxResult};
use rxing::multi::{GenericMultipleBarcodeReader, MultipleBarcodeReader};
use rxing::{
    BarcodeFormat, Binarizer, BinaryBitmap, DecodeHints, Luma8Source, LuminanceSource,
    MultiFormatReader, RXingResult,
};
use tracing::warn;

use crate::engine::BarcodeScannerBackend;

/// 二维矩阵码格式（与源 `MATRIX_FORMATS` 顺序一致）。
const MATRIX_FORMATS: [BarcodeFormat; 5] = [
    BarcodeFormat::QR_CODE,
    BarcodeFormat::DATA_MATRIX,
    BarcodeFormat::PDF_417,
    BarcodeFormat::AZTEC,
    BarcodeFormat::MAXICODE,
];

/// 通用扫描默认格式（常用一维码 + 二维码，与源 `DEFAULT_FORMATS` 一致）。
const DEFAULT_FORMATS: [BarcodeFormat; 12] = [
    BarcodeFormat::QR_CODE,
    BarcodeFormat::PDF_417,
    BarcodeFormat::DATA_MATRIX,
    BarcodeFormat::CODE_128,
    BarcodeFormat::CODE_39,
    BarcodeFormat::CODE_93,
    BarcodeFormat::EAN_13,
    BarcodeFormat::EAN_8,
    BarcodeFormat::ITF,
    BarcodeFormat::CODABAR,
    BarcodeFormat::UPC_A,
    BarcodeFormat::UPC_E,
];

/// 启用网格兜底的格式：方形矩阵码可整码落入瓦片；一维码与 PDF417 切瓦片会截断码体。
const GRID_FALLBACK_FORMATS: [BarcodeFormat; 2] =
    [BarcodeFormat::QR_CODE, BarcodeFormat::DATA_MATRIX];

/// 网格扫描大瓦片边长：原分辨率下适配大图中码体较大的场景。
const GRID_TILE: u32 = 700;
/// 网格扫描大瓦片步长：半瓦片重叠，保证码至少完整落入一个子图。
const GRID_STEP: u32 = GRID_TILE / 2;
/// 小瓦片边长：放大兜底与细网格共用。
const GRID_SMALL_TILE: u32 = 400;
/// 小瓦片步长：把码体中心与瓦片中心的偏移压到 ±50px 内，满足 Data Matrix 定位器要求。
const GRID_SMALL_STEP: u32 = 100;
/// 小图放大兜底的像素上限（原图）。
const GRID_UPSCALE_MAX_PIXELS: u64 = 4_000_000;
/// 放大扫描允许的最大像素量，控制单通道灰度缓冲与耗时。
const GRID_UPSCALE_MAX_SCAN_PIXELS: u64 = 16_000_000;
/// 小码放大倍数阶梯：2 倍覆盖常规密集码，3 倍救模块仅约 2px 的高版本 QR。
const GRID_UPSCALE_STEPS: [u32; 2] = [2, 3];

/// 灰度图上的惰性二值化位图，多个格式可顺序复用同一次二值化缓存。
type GrayBitmap<'a> = BinaryBitmap<HybridBinarizer<Luma8Source<'a>>>;

/// 共享预计算黑矩阵的二值化器：并行格式任务各自持有一个位图，但复用同一全图矩阵。
struct SharedBinarizer<'a> {
    /// 已预热并缓存黑矩阵的混合二值化器。
    inner: Arc<HybridBinarizer<Luma8Source<'a>>>,
}

impl<'a> Binarizer for SharedBinarizer<'a> {
    type Source = Luma8Source<'a>;

    fn get_luminance_source(&self) -> &Self::Source {
        self.inner.get_luminance_source()
    }

    fn get_black_row(&self, y: usize) -> RxResult<Cow<'_, BitArray>> {
        self.inner.get_black_row(y)
    }

    fn get_black_row_from_matrix(&self, y: usize) -> RxResult<Cow<'_, BitArray>> {
        self.inner.get_black_row_from_matrix(y)
    }

    fn get_black_matrix(&self) -> RxResult<&BitMatrix> {
        self.inner.get_black_matrix()
    }

    fn get_black_line(&self, l: usize, lt: LineOrientation) -> RxResult<Cow<'_, BitArray>> {
        self.inner.get_black_line(l, lt)
    }

    /// 裁剪/旋转后生成新的独立二值化器（与 rxing 默认实现一致，不共享整图矩阵）。
    fn create_binarizer(&self, source: Self::Source) -> Self {
        Self {
            inner: Arc::new(HybridBinarizer::new(source)),
        }
    }

    fn get_width(&self) -> usize {
        self.inner.get_width()
    }

    fn get_height(&self) -> usize {
        self.inner.get_height()
    }
}

/// 无状态 rxing 条码扫描器。
#[derive(Debug, Clone, Copy, Default)]
pub struct RxingScanner;

impl RxingScanner {
    /// 构造扫描器。
    pub fn new() -> Self {
        Self
    }
}

impl BarcodeScannerBackend for RxingScanner {
    /// 只扫描二维矩阵码；文件缺失、解码或扫描失败时记录告警并返回空列表（对齐源吞异常语义）。
    ///
    /// 形参 `path`：待扫描图片路径。
    fn scan_matrix(&self, path: &Path) -> Result<Vec<Barcode>, AppError> {
        let Ok(image) = image::open(path) else {
            warn!("二维条码扫描读取图片失败,返回空结果: {}", path.display());
            return Ok(Vec::new());
        };
        self.scan_matrix_image(&image, Some(path)).or_else(|error| {
            warn!("二维条码扫描失败,返回空结果: {} ({error})", path.display());
            Ok(Vec::new())
        })
    }

    /// 只扫描已解码图像中的二维矩阵码。
    ///
    /// 形参 `image`：已解码图像；
    /// 形参 `path`：图片路径，仅用于诊断日志，可为 `None`。
    fn scan_matrix_image(
        &self,
        image: &DynamicImage,
        path: Option<&Path>,
    ) -> Result<Vec<Barcode>, AppError> {
        let _perf = perf::scope("barcode.scan_matrix");
        let gray = {
            let _perf_gray = perf::scope("barcode.to_gray");
            image.to_luma8()
        };
        let source = {
            let _perf_init = perf::scope("barcode.bitmap_init");
            match Luma8Source::new_with_slice(gray.as_raw(), gray.width(), gray.height()) {
                Ok(source) => source,
                Err(error) => {
                    warn!(
                        "条码扫描灰度源构造失败: {} ({error})",
                        path.map_or_else(
                            || "<内存图像>".to_owned(),
                            |value| value.display().to_string()
                        )
                    );
                    return Ok(Vec::new());
                }
            }
        };
        let binarizer = Arc::new(HybridBinarizer::new(source));
        {
            // 对齐源 detectMatrix：先预热全图黑矩阵，供各格式并行共享。
            let _perf_prewarm = perf::scope("barcode.prewarm");
            if let Err(error) = binarizer.get_black_matrix() {
                warn!(
                    "条码扫描二值化预热失败: {} ({error})",
                    path.map_or_else(
                        || "<内存图像>".to_owned(),
                        |value| value.display().to_string()
                    )
                );
            }
        }
        // 对齐源按格式并行扫描，并按 MATRIX_FORMATS 声明顺序汇总结果。
        let results_by_format: Vec<Vec<RXingResult>> = std::thread::scope(|scope| {
            let handles: Vec<_> = MATRIX_FORMATS
                .iter()
                .copied()
                .map(|format| {
                    let binarizer = Arc::clone(&binarizer);
                    let gray = &gray;
                    scope.spawn(move || {
                        let _perf_format = perf::scope(format_span_name(format));
                        let mut bitmap = BinaryBitmap::new(SharedBinarizer { inner: binarizer });
                        let mut results = decode_format(&mut bitmap, format);
                        if results.is_empty() && GRID_FALLBACK_FORMATS.contains(&format) {
                            results = grid_scan_matrix(gray, format);
                        }
                        results
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| match handle.join() {
                    Ok(results) => results,
                    Err(_) => {
                        warn!("条码格式扫描线程异常，跳过该格式");
                        Vec::new()
                    }
                })
                .collect()
        });
        let mut barcodes = Vec::new();
        for results in results_by_format {
            barcodes.extend(results.iter().map(|result| to_barcode(result, true)));
        }
        Ok(barcodes)
    }

    /// 扫描常用一维码与二维码；图片读取失败返回内部错误，由调用方决定降级策略。
    ///
    /// 形参 `path`：待扫描图片路径。
    fn scan_all(&self, path: &Path) -> Result<Vec<Barcode>, AppError> {
        let image = image::open(path).map_err(|error| {
            AppError::internal(format!("读取图片失败: {} ({error})", path.display()))
        })?;
        // 源默认配置 scale=1，无需放大，直接转灰度。
        let gray = image.to_luma8();
        let Some(mut bitmap) = gray_bitmap(&gray, Some(path)) else {
            return Ok(Vec::new());
        };
        let mut barcodes = Vec::new();
        for format in DEFAULT_FORMATS {
            for result in decode_format(&mut bitmap, format) {
                barcodes.push(to_barcode(&result, is_matrix_format(format)));
            }
        }
        Ok(barcodes)
    }
}

/// 构造惰性二值化位图；零拷贝借用灰度缓冲，尺寸不匹配时记录告警并返回 `None`。
///
/// 形参 `gray`：灰度图；
/// 形参 `path`：图片路径，仅用于诊断日志。
fn gray_bitmap<'a>(gray: &'a GrayImage, path: Option<&Path>) -> Option<GrayBitmap<'a>> {
    match Luma8Source::new_with_slice(gray.as_raw(), gray.width(), gray.height()) {
        Ok(source) => Some(BinaryBitmap::new(HybridBinarizer::new(source))),
        Err(error) => {
            warn!(
                "条码扫描灰度源构造失败: {} ({error})",
                path.map_or_else(
                    || "<内存图像>".to_owned(),
                    |value| value.display().to_string()
                )
            );
            None
        }
    }
}

/// 构造单格式扫描提示：限定 `POSSIBLE_FORMATS` 并开启 `TRY_HARDER`。
///
/// 形参 `format`：本次唯一启用的条码格式。
fn format_hints(format: BarcodeFormat) -> DecodeHints {
    DecodeHints {
        PossibleFormats: Some(HashSet::from([format])),
        TryHarder: Some(true),
        ..DecodeHints::default()
    }
}

/// 创建可复用的单格式多码读取器。
fn new_multiple_reader() -> GenericMultipleBarcodeReader<MultiFormatReader> {
    GenericMultipleBarcodeReader::new(MultiFormatReader::default())
}

/// 对单个格式做整图多码扫描（限定 `POSSIBLE_FORMATS` 并开启 `TRY_HARDER`）。
///
/// 形参 `bitmap`：整图二值化位图，可被多个格式顺序复用；
/// 形参 `format`：本次唯一启用的条码格式。
fn decode_format<B: Binarizer>(
    bitmap: &mut BinaryBitmap<B>,
    format: BarcodeFormat,
) -> Vec<RXingResult> {
    let hints = format_hints(format);
    let mut reader = new_multiple_reader();
    decode_with_reader(bitmap, &hints, &mut reader)
}

/// 用已配置提示与读取器执行一次多码扫描；解码失败按空结果处理（对齐源吞异常语义）。
///
/// 形参 `bitmap`：待扫描二值化位图；
/// 形参 `hints`：格式与难度提示；
/// 形参 `reader`：可跨瓦片复用的多码读取器。
fn decode_with_reader<B: Binarizer>(
    bitmap: &mut BinaryBitmap<B>,
    hints: &DecodeHints,
    reader: &mut GenericMultipleBarcodeReader<MultiFormatReader>,
) -> Vec<RXingResult> {
    reader
        .decode_multiple_with_hints(bitmap, hints)
        .unwrap_or_default()
}

/// 二维矩阵码网格兜底：大瓦片 → 小图放大阶梯 / 大图细网格。
///
/// 形参 `gray`：完整灰度图；
/// 形参 `format`：本次扫描的矩阵码格式。
fn grid_scan_matrix(gray: &GrayImage, format: BarcodeFormat) -> Vec<RXingResult> {
    let _perf = perf::scope("barcode.grid_scan");
    let results = grid_scan_at(gray, format, GRID_TILE, GRID_STEP, 1);
    if !results.is_empty() {
        return results;
    }
    let pixels = u64::from(gray.width()) * u64::from(gray.height());
    if pixels <= GRID_UPSCALE_MAX_PIXELS {
        for upscale in GRID_UPSCALE_STEPS {
            // 放大后超预算时跳过该倍率（更高倍率只会更超）。
            if pixels * u64::from(upscale) * u64::from(upscale) > GRID_UPSCALE_MAX_SCAN_PIXELS {
                continue;
            }
            let Some(scaled) = upscale_gray(gray, upscale) else {
                continue;
            };
            let results = grid_scan_at(&scaled, format, GRID_SMALL_TILE, GRID_SMALL_STEP, upscale);
            if !results.is_empty() {
                return results;
            }
        }
        Vec::new()
    } else {
        grid_scan_at(gray, format, GRID_SMALL_TILE, GRID_SMALL_STEP, 1)
    }
}

/// 放大灰度图；倍率为 1 或尺寸溢出时返回 `None`。
///
/// 形参 `gray`：原始灰度图；
/// 形参 `factor`：放大倍率。
fn upscale_gray(gray: &GrayImage, factor: u32) -> Option<GrayImage> {
    if factor <= 1 {
        return None;
    }
    let width = gray.width().checked_mul(factor)?;
    let height = gray.height().checked_mul(factor)?;
    Some(imageops::resize(
        gray,
        width,
        height,
        imageops::FilterType::CatmullRom,
    ))
}

/// 在指定灰度图上按重叠瓦片做单格式多码扫描，结果按提交顺序合并并按文本去重。
///
/// 形参 `gray`：灰度图（可能已放大）；
/// 形参 `format`：本次扫描的条码格式；
/// 形参 `tile`：瓦片边长（像素）；
/// 形参 `step`：瓦片滑动步长（像素）；
/// 形参 `coordinate_divisor`：坐标回映除数（扫描图坐标除以该值得到原图坐标）。
fn grid_scan_at(
    gray: &GrayImage,
    format: BarcodeFormat,
    tile: u32,
    step: u32,
    coordinate_divisor: u32,
) -> Vec<RXingResult> {
    let width = gray.width();
    let height = gray.height();
    // 原分辨率下图不大于一个瓦片时，网格退化为已失败的整图扫描，直接返回空；
    // 放大图（divisor>1）尚未按放大尺寸整图尝试过，仍须作为单瓦片扫描。
    if coordinate_divisor == 1 && width <= tile && height <= tile {
        return Vec::new();
    }
    let mut tiles = Vec::new();
    let mut offset_y = 0;
    while offset_y < height {
        let mut offset_x = 0;
        while offset_x < width {
            let tile_width = tile.min(width - offset_x);
            let tile_height = tile.min(height - offset_y);
            // 子图过小（图边缘残余）不足以容纳矩阵码，跳过。
            if tile_width >= 100 && tile_height >= 100 {
                tiles.push(Tile {
                    x: offset_x,
                    y: offset_y,
                    width: tile_width,
                    height: tile_height,
                });
            }
            offset_x += step;
        }
        offset_y += step;
    }
    let mut seen_texts = HashSet::new();
    let mut results = Vec::new();
    let decoded = {
        let _perf = perf::scope("barcode.grid_scan.tiles");
        decode_tiles(gray, format, &tiles, coordinate_divisor)
    };
    for result in decoded {
        if seen_texts.insert(result.getText().to_owned()) {
            results.push(result);
        }
    }
    results
}

/// 瓦片子图描述：原图左上角偏移与尺寸。
#[derive(Debug, Clone, Copy)]
struct Tile {
    /// 左上角 x 偏移。
    x: u32,
    /// 左上角 y 偏移。
    y: u32,
    /// 瓦片宽度。
    width: u32,
    /// 瓦片高度。
    height: u32,
}

/// 并行解码全部瓦片，按提交顺序合并结果。
///
/// 形参 `gray`：灰度图（可能已放大）；
/// 形参 `format`：本次扫描的条码格式；
/// 形参 `tiles`：待解码瓦片列表（提交顺序即合并顺序）；
/// 形参 `coordinate_divisor`：坐标回映除数。
fn decode_tiles(
    gray: &GrayImage,
    format: BarcodeFormat,
    tiles: &[Tile],
    coordinate_divisor: u32,
) -> Vec<RXingResult> {
    if tiles.is_empty() {
        return Vec::new();
    }
    let source = match Luma8Source::new_with_slice(gray.as_raw(), gray.width(), gray.height()) {
        Ok(source) => source,
        Err(error) => {
            warn!("条码网格灰度源构造失败: {error}");
            return Vec::new();
        }
    };
    // 桌面端与 OCR 共用 CPU：默认只用一半核数，并限制在 2~8 之间（对齐源扫描池）。
    let thread_count = std::thread::available_parallelism()
        .map_or(2, |count| (count.get() / 2).clamp(2, 8))
        .min(tiles.len());
    let chunk_size = tiles.len().div_ceil(thread_count);
    let hints = format_hints(format);
    std::thread::scope(|scope| {
        let handles: Vec<_> = tiles
            .chunks(chunk_size)
            .map(|chunk| {
                let source = source.clone();
                let hints = &hints;
                scope.spawn(move || {
                    // 提示与读取器按工作线程复用，避免每个瓦片重复分配。
                    let mut reader = new_multiple_reader();
                    let mut decoded = Vec::new();
                    for &tile in chunk {
                        decoded.extend(decode_tile(
                            &source,
                            tile,
                            coordinate_divisor,
                            hints,
                            &mut reader,
                        ));
                    }
                    decoded
                })
            })
            .collect();
        // 按瓦片提交顺序 join，结果顺序与串行扫描一致；单批次 panic 仅告警跳过。
        handles
            .into_iter()
            .flat_map(|handle| match handle.join() {
                Ok(results) => results,
                Err(_) => {
                    warn!("网格瓦片解码线程异常,跳过该批次");
                    Vec::new()
                }
            })
            .collect()
    })
}

/// 解码单个瓦片并把定位点回映到原图坐标。
///
/// 形参 `source`：整图零拷贝灰度源（瓦片裁剪只收窄视图，不复制像素）；
/// 形参 `tile`：瓦片偏移与尺寸；
/// 形参 `coordinate_divisor`：坐标回映除数；
/// 形参 `hints`：格式与难度提示；
/// 形参 `reader`：可跨瓦片复用的多码读取器。
fn decode_tile(
    source: &Luma8Source<'_>,
    tile: Tile,
    coordinate_divisor: u32,
    hints: &DecodeHints,
    reader: &mut GenericMultipleBarcodeReader<MultiFormatReader>,
) -> Vec<RXingResult> {
    let Ok(cropped) = source.crop(
        tile.x as usize,
        tile.y as usize,
        tile.width as usize,
        tile.height as usize,
    ) else {
        return Vec::new();
    };
    let mut bitmap = BinaryBitmap::new(HybridBinarizer::new(cropped));
    decode_with_reader(&mut bitmap, hints, reader)
        .into_iter()
        .map(|result| translate_result(result, tile.x, tile.y, coordinate_divisor))
        .collect()
}

/// 将子图内定位点平移回全图坐标，并按放大倍数折算回原图坐标。
///
/// 形参 `result`：子图内识别结果；
/// 形参 `offset_x`：子图在扫描图中的 x 偏移；
/// 形参 `offset_y`：子图在扫描图中的 y 偏移；
/// 形参 `coordinate_divisor`：扫描图相对原图的放大倍数。
fn translate_result(
    mut result: RXingResult,
    offset_x: u32,
    offset_y: u32,
    coordinate_divisor: u32,
) -> RXingResult {
    let divisor = coordinate_divisor.max(1) as f32;
    for point in result.getPointsMut() {
        // 先平移出子图在扫描图中的位置，再除以放大倍数回到原图坐标。
        point.x = (point.x + offset_x as f32) / divisor;
        point.y = (point.y + offset_y as f32) / divisor;
    }
    result
}

/// 返回矩阵格式的固定采样阶段名，供性能采样火焰图区分各格式扫描耗时。
///
/// 形参 `format`：条码格式。
fn format_span_name(format: BarcodeFormat) -> &'static str {
    match format {
        BarcodeFormat::QR_CODE => "barcode.decode.QR_CODE",
        BarcodeFormat::DATA_MATRIX => "barcode.decode.DATA_MATRIX",
        BarcodeFormat::PDF_417 => "barcode.decode.PDF_417",
        BarcodeFormat::AZTEC => "barcode.decode.AZTEC",
        BarcodeFormat::MAXICODE => "barcode.decode.MAXICODE",
        _ => "barcode.decode.other",
    }
}

/// 把 rxing 结果映射为门面条码：类型名、内容、矩阵标志与定位点外接矩形。
///
/// 形参 `result`：rxing 识别结果；
/// 形参 `matrix`：是否为二维矩阵码。
fn to_barcode(result: &RXingResult, matrix: bool) -> Barcode {
    Barcode {
        // Rust 枚举 `Debug` 名称与 Java `BarcodeFormat.name()` 一致（如 `QR_CODE`）。
        r#type: format!("{:?}", result.getBarcodeFormat()),
        content: result.getText().to_owned(),
        matrix,
        bbox: bounding_box(result.getPoints()),
    }
}

/// 由定位点集计算轴对齐外接矩形：先取整 min/max，再求宽高，对齐源 `boundingBox` 语义。
///
/// 形参 `points`：定位点列表，可为空。
fn bounding_box(points: &[rxing::Point]) -> Option<BarcodeBbox> {
    let first = points.first()?;
    let (mut min_x, mut min_y) = (first.x, first.y);
    let (mut max_x, mut max_y) = (first.x, first.y);
    for point in points.iter().skip(1) {
        min_x = min_x.min(point.x);
        min_y = min_y.min(point.y);
        max_x = max_x.max(point.x);
        max_y = max_y.max(point.y);
    }
    let left = min_x.round() as i32;
    let top = min_y.round() as i32;
    Some(BarcodeBbox {
        left,
        top,
        width: max_x.round() as i32 - left,
        height: max_y.round() as i32 - top,
    })
}

/// 判断格式是否属于二维矩阵码。
///
/// 形参 `format`：rxing 条码格式。
fn is_matrix_format(format: BarcodeFormat) -> bool {
    matches!(
        format,
        BarcodeFormat::QR_CODE
            | BarcodeFormat::DATA_MATRIX
            | BarcodeFormat::PDF_417
            | BarcodeFormat::AZTEC
            | BarcodeFormat::MAXICODE
    )
}

/// 按识别器原始类型名判断是否为二维矩阵码（覆盖 rxing 与 ZBar 两套命名）。
///
/// 形参 `name`：条码类型名，如 `QR_CODE`、`QR-Code`。
#[must_use]
pub fn is_matrix_type(name: &str) -> bool {
    matches!(
        name,
        "QR_CODE"
            | "DATA_MATRIX"
            | "PDF_417"
            | "AZTEC"
            | "MAXICODE"
            | "QR-Code"
            | "SQ-Code"
            | "PDF417"
    )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use image::{DynamicImage, GrayImage, Luma, imageops};
    use ol_core::model::ocr::Barcode;
    use rxing::{BarcodeFormat, MultiFormatWriter, Point, RXingResult, Writer, common::BitMatrix};

    use super::{
        GRID_SMALL_STEP, GRID_SMALL_TILE, RxingScanner, bounding_box, grid_scan_at, is_matrix_type,
        to_barcode, translate_result,
    };
    use crate::engine::BarcodeScannerBackend;

    /// 创建独占临时目录。
    fn temp_dir(tag: &str) -> PathBuf {
        static SEQUENCE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ol-ocr-{tag}-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        dir
    }

    /// 用 rxing 编码器生成条码位图。
    fn encode(content: &str, format: BarcodeFormat, width: i32, height: i32) -> GrayImage {
        let matrix = MultiFormatWriter
            .encode(content, &format, width, height)
            .expect("编码条码");
        matrix_to_gray(&matrix)
    }

    /// 位矩阵转黑白灰度图（黑=0，白=255）。
    fn matrix_to_gray(matrix: &BitMatrix) -> GrayImage {
        let mut image = GrayImage::from_pixel(matrix.width(), matrix.height(), Luma([255]));
        for y in 0..matrix.height() {
            for x in 0..matrix.width() {
                if matrix.get(x, y) {
                    image.put_pixel(x, y, Luma([0]));
                }
            }
        }
        image
    }

    /// 在白底画布四周留白，模拟真实标签的静区。
    fn pad(image: &GrayImage, padding: u32) -> GrayImage {
        let mut canvas = GrayImage::from_pixel(
            image.width() + padding * 2,
            image.height() + padding * 2,
            Luma([255]),
        );
        imageops::replace(&mut canvas, image, i64::from(padding), i64::from(padding));
        canvas
    }

    #[test]
    fn should_decode_qr_from_generated_image() {
        let qr = pad(&encode("QR-123", BarcodeFormat::QR_CODE, 300, 300), 40);
        let scanner = RxingScanner::new();
        let barcodes = scanner
            .scan_matrix_image(&DynamicImage::ImageLuma8(qr), None)
            .expect("扫描二维码");
        assert_eq!(barcodes.len(), 1, "{barcodes:?}");
        let barcode = &barcodes[0];
        assert_eq!(barcode.r#type, "QR_CODE");
        assert_eq!(barcode.content, "QR-123");
        assert!(barcode.matrix);
        let bbox = barcode.bbox.as_ref().expect("二维码应有定位点");
        assert!(bbox.width > 0 && bbox.height > 0, "{bbox:?}");
        assert!(bbox.left >= 40 && bbox.top >= 40, "{bbox:?}");
    }

    #[test]
    fn should_preserve_matrix_format_order_when_formats_scan_in_parallel() {
        let qr = pad(&encode("ORDER-QR", BarcodeFormat::QR_CODE, 240, 240), 40);
        let pdf = pad(&encode("ORDER-PDF", BarcodeFormat::PDF_417, 360, 160), 40);
        let mut canvas = GrayImage::from_pixel(1200, 800, Luma([255]));
        imageops::replace(&mut canvas, &pdf, 20, 20);
        imageops::replace(&mut canvas, &qr, 820, 460);
        let scanner = RxingScanner::new();
        let barcodes = scanner
            .scan_matrix_image(&DynamicImage::ImageLuma8(canvas), None)
            .expect("扫描多格式矩阵码");
        let qr_index = barcodes
            .iter()
            .position(|barcode| barcode.r#type == "QR_CODE" && barcode.content == "ORDER-QR");
        let pdf_index = barcodes
            .iter()
            .position(|barcode| barcode.r#type == "PDF_417" && barcode.content == "ORDER-PDF");
        assert!(qr_index.is_some(), "应识别 QR：{barcodes:?}");
        assert!(pdf_index.is_some(), "应识别 PDF417：{barcodes:?}");
        assert!(
            qr_index < pdf_index,
            "并行扫描后结果顺序仍应与 MATRIX_FORMATS 声明顺序一致：{barcodes:?}"
        );
    }

    #[test]
    fn should_decode_1d_from_generated_file_and_exclude_it_from_matrix_scan() {
        let dir = temp_dir("barcode-1d");
        // 中文路径验证 image::open 的 Windows 宽字符路径读取。
        let chinese_dir = dir.join("中文目录");
        std::fs::create_dir_all(&chinese_dir).expect("创建中文目录");
        let path = chinese_dir.join("条码.png");
        let code128 = pad(&encode("ABC-123", BarcodeFormat::CODE_128, 400, 120), 40);
        DynamicImage::ImageLuma8(code128.clone())
            .save(&path)
            .expect("保存条码图片");

        let scanner = RxingScanner::new();
        let all = scanner.scan_all(&path).expect("通用扫描");
        assert!(
            all.iter().any(|barcode| {
                barcode.r#type == "CODE_128" && barcode.content == "ABC-123" && !barcode.matrix
            }),
            "{all:?}"
        );

        let matrix = scanner.scan_matrix(&path).expect("矩阵码扫描");
        assert!(matrix.is_empty(), "{matrix:?}");

        // 关联断言：二维码入口对同一一维码图片返回空，通用入口返回非矩阵码。
        let matrix_from_image = scanner
            .scan_matrix_image(&DynamicImage::ImageLuma8(code128), None)
            .expect("内存矩阵码扫描");
        assert!(matrix_from_image.is_empty());

        std::fs::remove_dir_all(&dir).expect("清理临时目录");
    }

    #[test]
    fn should_swallow_missing_file_and_scan_errors_in_matrix_entry() {
        let scanner = RxingScanner::new();
        let missing = temp_dir("missing").join("不存在.png");
        assert_eq!(
            scanner.scan_matrix(&missing).expect("吞掉缺失文件"),
            Vec::new()
        );
        assert!(scanner.scan_all(&missing).is_err());
    }

    #[test]
    fn should_scan_grid_tiles_and_translate_points() {
        // 将二维码放在 600x600 画布中，整图扫描之外的网格入口应能局部命中并回映坐标。
        let qr = pad(&encode("GRID-QR", BarcodeFormat::QR_CODE, 240, 240), 20);
        let mut canvas = GrayImage::from_pixel(600, 600, Luma([255]));
        imageops::replace(&mut canvas, &qr, 250, 250);
        let results = grid_scan_at(
            &canvas,
            BarcodeFormat::QR_CODE,
            GRID_SMALL_TILE,
            GRID_SMALL_STEP,
            1,
        );
        assert_eq!(results.len(), 1, "{results:?}");
        assert_eq!(results[0].getText(), "GRID-QR");
        let bbox = bounding_box(results[0].getPoints()).expect("定位点");
        assert!(bbox.left >= 100, "{bbox:?}");
        assert!(bbox.width > 0 && bbox.height > 0, "{bbox:?}");
    }

    #[test]
    fn should_translate_and_scale_result_points() {
        let result = RXingResult::new(
            "X",
            Vec::new(),
            vec![Point { x: 100.0, y: 200.0 }, Point { x: 300.0, y: 400.0 }],
            BarcodeFormat::QR_CODE,
        );
        let translated = translate_result(result, 10, 20, 2);
        let points = translated.getPoints();
        assert_eq!((points[0].x, points[0].y), (55.0, 110.0));
        assert_eq!((points[1].x, points[1].y), (155.0, 210.0));
    }

    #[test]
    fn should_compute_axis_aligned_bbox_from_points() {
        let barcode: Barcode = to_barcode(
            &RXingResult::new(
                "X",
                Vec::new(),
                vec![Point { x: 10.4, y: 20.6 }, Point { x: 50.6, y: 80.2 }],
                BarcodeFormat::QR_CODE,
            ),
            true,
        );
        assert_eq!(barcode.r#type, "QR_CODE");
        let bbox = barcode.bbox.expect("外接矩形");
        assert_eq!((bbox.left, bbox.top), (10, 21));
        assert_eq!((bbox.width, bbox.height), (41, 59));

        // 无定位点（部分一维码）时外接矩形为空。
        let no_points = to_barcode(
            &RXingResult::new("Y", Vec::new(), Vec::new(), BarcodeFormat::CODE_128),
            false,
        );
        assert_eq!(no_points.bbox, None);
    }

    #[test]
    fn should_classify_matrix_type_names() {
        for name in [
            "QR_CODE",
            "DATA_MATRIX",
            "PDF_417",
            "AZTEC",
            "MAXICODE",
            "QR-Code",
            "SQ-Code",
            "PDF417",
        ] {
            assert!(is_matrix_type(name), "{name}");
        }
        for name in ["CODE_128", "EAN_13", "QRCODE", "qr-code", ""] {
            assert!(!is_matrix_type(name), "{name}");
        }
    }
}
