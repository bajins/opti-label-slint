//! 打印图片的定位与解码。
//!
//! 核心逻辑：对齐源 `CreatePdfUtil` 的 image 分支——文件名取 `codeText`，在
//! `user.dir/pdfimg/yyyy-MM-dd/` 查找；不存在时回退 `preValue` 的 Base64（可带
//! `data:image/...;base64,` 前缀）。`dynImage` 的 Base64 直接取解析后的 `codeText`
//! （源不剥离数据 URI 前缀）。解码统一按 `image` crate 进行并转 RGBA；任何失败只告警、
//! 跳过该图片，不中断整份模板渲染。
//! 设计意图：解码只在内存进行（源把 Base64 落盘后再读回），不写磁盘；图片来源目录与字体
//! 目录无关，按源使用进程工作目录下的 `pdfimg` 日期目录。源字符串拼接允许 `..` 穿越，
//! 这里拒绝绝对路径与父目录组件，避免模板内容读取图片目录外的文件。

use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use chrono::Local;
use image::RgbaImage;
use ol_core::crypto::b64_decode_java;
use tracing::warn;

/// 图片目录名（源 `FileUploadUtils.PRE_IMAGE_PATH` 的 `pdfimg` 末级）。
const IMAGE_DIR_NAME: &str = "pdfimg";

/// 返回默认图片目录：`<工作目录>/pdfimg/<yyyy-MM-dd>`。
///
/// 工作目录不可用时返回 `None`（调用方跳过文件加载，仅尝试 Base64）。
pub(crate) fn default_image_dir() -> Option<PathBuf> {
    let current = std::env::current_dir().ok()?;
    let date = Local::now().format("%Y-%m-%d").to_string();
    Some(current.join(IMAGE_DIR_NAME).join(date))
}

/// 解码 Base64 图片。
///
/// 形参 `value`：Base64 文本，可为空；
/// 形参 `strip_data_uri`：是否按源 `extractBase64Data` 在首个逗号处剥离数据 URI 前缀。
///
/// 返回 RGBA 位图；文本为空、Base64 非法或图片格式不支持时告警并返回 `None`。
pub(crate) fn decode_base64_image(value: &str, strip_data_uri: bool) -> Option<RgbaImage> {
    if value.is_empty() {
        return None;
    }
    let payload = if strip_data_uri {
        value.split_once(',').map_or(value, |(_, data)| data)
    } else {
        value
    };
    let bytes = match b64_decode_java(payload) {
        Ok(bytes) => bytes,
        Err(error) => {
            warn!("图片 Base64 解码失败：{error}");
            return None;
        }
    };
    decode_image_bytes(&bytes)
}

/// 解码图片字节。
///
/// 形参 `bytes`：图片文件或 Base64 解码后的字节。
///
/// 返回 RGBA 位图；格式不支持或数据损坏时告警并返回 `None`。
fn decode_image_bytes(bytes: &[u8]) -> Option<RgbaImage> {
    match image::load_from_memory(bytes) {
        Ok(image) => Some(image.to_rgba8()),
        Err(error) => {
            warn!("图片解码失败：{error}");
            None
        }
    }
}

/// 按文件名从默认图片目录加载图片。
///
/// 形参 `name`：模板 `codeText` 中的文件名（可含子目录）。
///
/// 返回 RGBA 位图；文件不存在、名称越界或解码失败时返回 `None`。
fn load_image_file(name: &str) -> Option<RgbaImage> {
    load_image_file_in(&default_image_dir()?, name)
}

/// 从指定目录按文件名加载并解码图片。
///
/// 形参 `directory`：图片目录；
/// 形参 `name`：模板 `codeText` 中的文件名（可含子目录）。
///
/// 返回 RGBA 位图；文件不存在、名称越界或解码失败时返回 `None`。
fn load_image_file_in(directory: &Path, name: &str) -> Option<RgbaImage> {
    if name.is_empty() {
        return None;
    }
    // 安全边界：拒绝绝对路径与父目录组件（源直接拼接字符串，可能读取图片目录外文件）。
    if Path::new(name).components().any(|component| {
        matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        warn!("图片文件名包含越界路径，跳过加载：{name}");
        return None;
    }
    let path = directory.join(name);
    if !path.is_file() {
        return None;
    }
    match std::fs::read(&path) {
        Ok(bytes) => decode_image_bytes(&bytes),
        Err(error) => {
            warn!("图片文件读取失败：{}（{error}）", path.display());
            None
        }
    }
}

/// 解析 `image` 组件的图片：先按 `codeText` 文件名查图片目录，再回退 `preValue` Base64。
///
/// 形参 `code_text`：组件文件名（源 `curCodeText`，静态类型不做参数替换）；
/// 形参 `pre_value`：组件预值（源 `preValue`，Base64 或数据 URI）。
///
/// 返回 RGBA 位图；两条路径都失败时返回 `None`。
pub(crate) fn load_static_image(code_text: &str, pre_value: Option<&str>) -> Option<RgbaImage> {
    if let Some(image) = load_image_file(code_text) {
        return Some(image);
    }
    pre_value.and_then(|value| decode_base64_image(value, true))
}

#[cfg(test)]
mod tests {
    use super::{decode_base64_image, default_image_dir, load_image_file_in, load_static_image};
    use crate::fonts::test_support::TempDir;
    use image::Rgba;
    use image::RgbaImage;

    /// 编码 2×2 PNG 并返回字节与 Base64。
    ///
    /// 返回：`(png 字节, Base64 文本)`。
    fn sample_png() -> (Vec<u8>, String) {
        let mut image = RgbaImage::from_pixel(2, 2, Rgba([1, 2, 3, 255]));
        image.put_pixel(0, 0, Rgba([255, 0, 0, 255]));
        let mut cursor = std::io::Cursor::new(Vec::new());
        image
            .write_to(&mut cursor, image::ImageFormat::Png)
            .expect("测试 PNG 应编码成功");
        let bytes = cursor.into_inner();
        let base64 = ol_core::crypto::b64_encode(&bytes);
        (bytes, base64)
    }

    #[test]
    fn should_decode_base64_with_and_without_data_uri() {
        let (_bytes, base64) = sample_png();
        let image = decode_base64_image(&base64, false).expect("原始 Base64 应解码成功");
        assert_eq!(image.dimensions(), (2, 2));
        assert_eq!(*image.get_pixel(0, 0), Rgba([255, 0, 0, 255]));
        // data URI 前缀仅在 strip 模式剥离（image 组件），dynImage 源不剥离。
        let data_uri = format!("data:image/png;base64,{base64}");
        assert!(decode_base64_image(&data_uri, false).is_none());
        assert!(decode_base64_image(&data_uri, true).is_some());
        // 空文本、非法 Base64、非图片字节均静默返回 None。
        assert!(decode_base64_image("", true).is_none());
        assert!(decode_base64_image("不是Base64!", true).is_none());
        assert!(decode_base64_image(&ol_core::crypto::b64_encode(b"not image"), true).is_none());
    }

    #[test]
    fn should_load_image_file_from_given_directory() {
        let dir = TempDir::new("render-ops-image");
        let (bytes, base64) = sample_png();
        std::fs::write(dir.path().join("logo.png"), &bytes).expect("图片文件应可写入");
        let image = load_image_file_in(dir.path(), "logo.png").expect("文件名应可加载");
        assert_eq!(image.dimensions(), (2, 2));
        assert_eq!(*image.get_pixel(0, 0), Rgba([255, 0, 0, 255]));
        // 默认目录按进程工作目录推导，路径形态为 <cwd>/pdfimg/<date>。
        let default_dir = default_image_dir().expect("工作目录应可用");
        assert_eq!(
            default_dir
                .parent()
                .and_then(|parent| parent.file_name())
                .and_then(|name| name.to_str()),
            Some("pdfimg")
        );
        // 空名、越界路径与不存在的文件均返回 None。
        assert!(load_image_file_in(dir.path(), "").is_none());
        assert!(load_image_file_in(dir.path(), "../logo.png").is_none());
        assert!(load_image_file_in(dir.path(), "C:/Windows/win.ini").is_none());
        assert!(load_image_file_in(dir.path(), "missing.png").is_none());
        // 文件不存在时回退 preValue Base64。
        assert!(load_static_image("missing.png", None).is_none());
        let image = load_static_image("missing.png", Some(&base64)).expect("Base64 回退应成功");
        assert_eq!(image.dimensions(), (2, 2));
    }
}
