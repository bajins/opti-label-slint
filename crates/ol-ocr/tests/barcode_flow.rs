//! `ol-ocr` 公开接口的条码扫描流程冒烟：生成二维码/一维码图片，经公开 trait 入口识别。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use image::{DynamicImage, GrayImage, Luma, imageops};
use ol_ocr::barcode::RxingScanner;
use ol_ocr::engine::BarcodeScannerBackend;
use rxing::{BarcodeFormat, MultiFormatWriter, Writer, common::BitMatrix};

/// 创建独占临时目录并返回路径。
fn temp_dir(tag: &str) -> PathBuf {
    static SEQUENCE: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "ol-ocr-flow-{tag}-{}-{}",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("创建临时目录");
    dir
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

/// 生成指定格式条码图片，并在白底画布四周留静区。
fn generate(content: &str, format: &BarcodeFormat, width: i32, height: i32) -> GrayImage {
    let matrix = MultiFormatWriter
        .encode(content, format, width, height)
        .expect("编码条码");
    let image = matrix_to_gray(&matrix);
    let padding = 40;
    let mut canvas = GrayImage::from_pixel(
        image.width() + padding * 2,
        image.height() + padding * 2,
        Luma([255]),
    );
    imageops::replace(&mut canvas, &image, i64::from(padding), i64::from(padding));
    canvas
}

/// 写 PNG 到中文目录，验证宽字符路径读取。
fn save_png(image: GrayImage, dir: &Path, name: &str) -> PathBuf {
    let chinese_dir = dir.join("中文目录");
    std::fs::create_dir_all(&chinese_dir).expect("创建中文目录");
    let path = chinese_dir.join(name);
    DynamicImage::ImageLuma8(image)
        .save(&path)
        .expect("保存图片");
    path
}

#[test]
fn should_scan_matrix_qr_from_generated_file() {
    let dir = temp_dir("qr");
    let path = save_png(
        generate("FLOW-QR", &BarcodeFormat::QR_CODE, 300, 300),
        &dir,
        "二维码.png",
    );
    let scanner = RxingScanner::new();
    let barcodes = scanner.scan_matrix(&path).expect("扫描二维码文件");
    assert_eq!(barcodes.len(), 1, "{barcodes:?}");
    assert_eq!(barcodes[0].r#type, "QR_CODE");
    assert_eq!(barcodes[0].content, "FLOW-QR");
    assert!(barcodes[0].matrix);
    assert!(barcodes[0].bbox.is_some());
    std::fs::remove_dir_all(&dir).expect("清理临时目录");
}

#[test]
fn should_scan_all_finds_1d_barcode() {
    let dir = temp_dir("code128");
    let path = save_png(
        generate("FLOW-128", &BarcodeFormat::CODE_128, 400, 120),
        &dir,
        "一维码.png",
    );
    let scanner = RxingScanner::new();
    let barcodes = scanner.scan_all(&path).expect("通用扫描");
    assert!(
        barcodes.iter().any(|barcode| barcode.r#type == "CODE_128"
            && barcode.content == "FLOW-128"
            && !barcode.matrix),
        "{barcodes:?}"
    );
    std::fs::remove_dir_all(&dir).expect("清理临时目录");
}
