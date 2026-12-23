//! OCR 图片服务：识别号 → 日志 → 磁盘图片字节的加载链路、读盘回退与可选归档。
//!
//! 核心逻辑：按 `imagePath` 原路径读取图片，失败时回退当前归档目录下的同名副本；
//! 归档开启时先移动源文件再返回归档后路径，失败回退原路径不中断识别；
//! 归档目录解析与读盘回退共用同一实现，保证「归档落盘目录 = 回退查找目录」。
//! 设计意图：REST/WebSocket/文件夹监控等全部识别入口复用同一份查库、读盘、
//! 容错与归档逻辑，避免各入口行为漂移。

use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind};
use std::path::{Component, Path, PathBuf, absolute};
use std::sync::Arc;

use r2d2::PooledConnection;
use r2d2_sqlite::SqliteConnectionManager;
use tracing::{error, warn};

use crate::db::repo_ocr_log::OcrLogRepo;
use crate::db::{DbError, DbPool};
use crate::error::{AppError, BusinessCode};
use crate::javacompat::str::java_is_blank;
use crate::service::system_config::SystemConfigService;

/// 默认归档子目录名：归档开启且未配置目录时，源文件移动到监控目录下的此子目录。
pub const ARCHIVE_SUBDIR: &str = "ocred_images";

/// 二进制响应默认媒体类型：扩展名无法识别时兜底。
const DEFAULT_MEDIA_TYPE: &str = "application/octet-stream";

/// 已加载图片：识别号 + 媒体类型 + 原始字节。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedImage {
    /// 识别号（与请求一致，供响应回填核对）。
    pub ocr_no: String,
    /// 按图像路径扩展名推断的媒体类型。
    pub media_type: String,
    /// 图片原始字节。
    pub bytes: Vec<u8>,
}

/// OCR 图片服务，持有连接池与系统配置服务。
pub struct OcrImageService {
    /// SQLCipher 连接池，用于按识别号查询识别日志。
    pool: DbPool,
    /// 系统配置服务，用于读取归档开关、归档目录与监控目录。
    system_config: Arc<SystemConfigService>,
}

impl OcrImageService {
    /// 创建 OCR 图片服务。
    ///
    /// 形参 `pool`：已迁移的 SQLCipher 连接池；
    /// 形参 `system_config`：系统配置服务。
    pub fn new(pool: DbPool, system_config: Arc<SystemConfigService>) -> Self {
        Self {
            pool,
            system_config,
        }
    }

    /// 按归档开关归档源文件，返回归档后的识别路径。
    ///
    /// 归档是可选辅助操作：关闭、目录不可解析或 IO 失败时原路径返回，不中断识别；
    /// 文件名冲突追加 `_1`/`_2` 序号不覆盖既有文件；源文件已在归档目录内时跳过移动。
    ///
    /// 形参 `image_path`：待归档的图片路径；`None` 或空白原样返回。
    pub fn archive_if_enabled(&self, image_path: Option<&str>) -> Option<String> {
        let image_path = image_path?;
        // 入参防御：空白原样返回，由识别管线决定后续。
        if java_is_blank(image_path) {
            return Some(image_path.to_owned());
        }
        let source = Path::new(image_path);
        // 文件不存在/非普通文件：原路径返回，与归档关闭时行为一致。
        if !source.is_file() {
            return Some(image_path.to_owned());
        }
        if !self.system_config.is_archive_enabled() {
            return Some(image_path.to_owned());
        }
        let Some(archive_dir) = self.resolve_archive_dir() else {
            warn!(
                "归档目录不可解析(相对目录且监控目录未配置),跳过归档: {}",
                source.display()
            );
            return Some(image_path.to_owned());
        };
        // 已在归档目录内：不再重复归档（重新识别已归档文件时不嵌套移动）。
        if source.parent() == Some(archive_dir.as_path()) {
            return Some(absolute_text(source).unwrap_or_else(|| image_path.to_owned()));
        }
        let Some(file_name) = source.file_name() else {
            return Some(image_path.to_owned());
        };
        let target = Self::resolve_unique(&archive_dir.join(file_name));
        if let Err(error) = fs::create_dir_all(&archive_dir) {
            // 归档为可选辅助操作，失败时回退按原路径识别，不中断核心识别流程。
            error!("归档失败,按原路径识别: {}: {error}", source.display());
            return Some(absolute_text(source).unwrap_or_else(|| image_path.to_owned()));
        }
        match move_file(source, &target) {
            Ok(()) => Some(absolute_text(&target).unwrap_or_else(|| image_path.to_owned())),
            // 目标已存在（序号耗尽或并发创建）：不覆盖既有文件，按原路径继续识别。
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                warn!("归档目标已存在,跳过归档: {}", target.display());
                Some(absolute_text(source).unwrap_or_else(|| image_path.to_owned()))
            }
            Err(error) => {
                // `move_file` 内部已处理跨卷复制+删除，此处仅剩其他 IO 故障。
                error!("归档失败,按原路径识别: {}: {error}", source.display());
                Some(absolute_text(source).unwrap_or_else(|| image_path.to_owned()))
            }
        }
    }

    /// 解析当前配置的归档目录，归档落盘与读盘回退共用。
    ///
    /// 配置值优先：绝对路径原样使用，相对路径基于配置的监控目录解析；
    /// 未配置时回退监控目录下默认子目录 [`ARCHIVE_SUBDIR`]；监控目录缺失/空白时返回 `None`。
    pub fn resolve_archive_dir(&self) -> Option<PathBuf> {
        let watch_dir = self
            .system_config
            .get_watch_directory()
            .filter(|value| !java_is_blank(value))
            .map(PathBuf::from);
        if let Some(configured) = self
            .system_config
            .get_archive_directory()
            .filter(|value| !java_is_blank(value))
        {
            let archive_dir = PathBuf::from(configured);
            if archive_dir.is_absolute() {
                return Some(archive_dir);
            }
            // 相对路径必须基于监控目录解析；监控目录未配置时无法定位稳定目录。
            return watch_dir.map(|base| base.join(archive_dir));
        }
        watch_dir.map(|base| base.join(ARCHIVE_SUBDIR))
    }

    /// 解析不冲突的归档目标路径：已存在时追加 `_1`/`_2` 序号，耗尽返回原目标。
    ///
    /// 仅当最后一个点不在首位才拆出扩展名（`.hidden` 视为无扩展名）。
    ///
    /// 形参 `target`：期望目标路径。
    pub fn resolve_unique(target: &Path) -> PathBuf {
        if !target.exists() {
            return target.to_path_buf();
        }
        let Some(name) = target.file_name().and_then(|value| value.to_str()) else {
            return target.to_path_buf();
        };
        let (base, extension) = match name.rfind('.') {
            Some(index) if index > 0 => (&name[..index], &name[index..]),
            _ => (name, ""),
        };
        let dir = target.parent().unwrap_or_else(|| Path::new(""));
        for sequence in 1..1000 {
            let candidate = dir.join(format!("{base}_{sequence}{extension}"));
            if !candidate.exists() {
                return candidate;
            }
        }
        // 序号耗尽兜底：返回原路径，由后续移动操作暴露冲突。
        target.to_path_buf()
    }

    /// 判断路径是否位于当前归档目录（含子目录）内。
    ///
    /// 归档目录覆盖监控根（相等或为其祖先）时返回 `false`，避免把整棵监控树都当作归档
    /// 而过滤掉全部文件。
    ///
    /// 形参 `path`：待判断的路径，可为 `None`。
    pub fn is_archived_path(&self, path: Option<&Path>) -> bool {
        let Some(path) = path else {
            return false;
        };
        let Some(archive_dir) = self.resolve_archive_dir() else {
            return false;
        };
        let Some(archive) = absolute_normalized(&archive_dir) else {
            return false;
        };
        // 归档目录是监控根祖先时无法排除，否则监控完全静默失效。
        if let Some(watch_dir) = self
            .system_config
            .get_watch_directory()
            .filter(|value| !java_is_blank(value))
            && let Some(watch) = absolute_normalized(Path::new(&watch_dir))
            && watch.starts_with(&archive)
        {
            return false;
        }
        absolute_normalized(path).is_some_and(|absolute| absolute.starts_with(&archive))
    }

    /// 按识别号加载图片原始字节与媒体类型。
    ///
    /// 识别号为空返回 `BadRequest`；识别号不存在或图片已被清理返回 `NotFound`。
    ///
    /// 形参 `ocr_no`：识别号，可为 `None`。
    pub fn load_by_ocr_no(&self, ocr_no: Option<&str>) -> Result<LoadedImage, AppError> {
        let Some(ocr_no) = ocr_no.filter(|value| !java_is_blank(value)) else {
            return Err(AppError::business(
                BusinessCode::BadRequest,
                "识别号不能为空",
            ));
        };
        let log = {
            let conn = self.connection()?;
            OcrLogRepo(&conn).find_by_ocr_no(ocr_no)?
        };
        let Some(log) = log else {
            return Err(AppError::business(
                BusinessCode::NotFound,
                format!("识别号不存在: {ocr_no}"),
            ));
        };
        let Some(bytes) = self.resolve_bytes(log.image_path.as_deref()) else {
            // 原路径与归档目录均读不到：图片被清理/移动且无归档副本。
            return Err(AppError::business(
                BusinessCode::NotFound,
                format!("识别号 {ocr_no} 对应图片不存在或已被清理"),
            ));
        };
        Ok(LoadedImage {
            ocr_no: ocr_no.to_owned(),
            media_type: Self::media_type_of(log.image_path.as_deref()).to_owned(),
            bytes,
        })
    }

    /// 解析图片为原始字节：原路径优先，失败回退归档目录同名文件。
    ///
    /// 形参 `image_path`：图片路径，可为 `None`。
    pub fn resolve_bytes(&self, image_path: Option<&str>) -> Option<Vec<u8>> {
        let image_path = image_path.filter(|value| !java_is_blank(value))?;
        // 1. 原路径优先：imagePath 正常即归档后真实路径，直接命中。
        if let Some(bytes) = read_bytes_from_file(Path::new(image_path)) {
            return Some(bytes);
        }
        // 2. 回退归档目录同名文件：原路径被删除/移动后归档目录可能仍保留副本。
        let archive_dir = self.resolve_archive_dir()?;
        let file_name = Path::new(image_path).file_name()?;
        read_bytes_from_file(&archive_dir.join(file_name))
    }

    /// 按图像路径扩展名推断媒体类型。
    ///
    /// 无扩展名、以点结尾或未识别扩展名回退 `application/octet-stream`。
    ///
    /// 形参 `image_path`：图片路径，可为 `None`。
    pub fn media_type_of(image_path: Option<&str>) -> &'static str {
        let Some(image_path) = image_path.filter(|value| !java_is_blank(value)) else {
            return DEFAULT_MEDIA_TYPE;
        };
        let Some(name) = Path::new(image_path)
            .file_name()
            .and_then(|value| value.to_str())
        else {
            return DEFAULT_MEDIA_TYPE;
        };
        let Some(index) = name.rfind('.') else {
            return DEFAULT_MEDIA_TYPE;
        };
        // 以点结尾无法推断扩展名。
        if index == name.len() - 1 {
            return DEFAULT_MEDIA_TYPE;
        }
        match name[index + 1..].to_ascii_lowercase().as_str() {
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            "gif" => "image/gif",
            "bmp" => "image/bmp",
            "webp" => "image/webp",
            "tif" | "tiff" => "image/tiff",
            _ => DEFAULT_MEDIA_TYPE,
        }
    }

    /// 按媒体类型推断下载文件扩展名（含点）。
    ///
    /// `image/jpeg` 统一用更通用的 `.jpg`，`application/octet-stream` 兜底 `.bin`；
    /// 其余取子类型，缺失斜杠时同样兜底 `.bin`。
    ///
    /// 形参 `media_type`：媒体类型文本。
    pub fn extension_for(media_type: &str) -> String {
        if media_type == "image/jpeg" {
            return ".jpg".to_owned();
        }
        let subtype = media_type
            .split_once('/')
            .map_or("bin", |(_, subtype)| subtype);
        if subtype == "octet-stream" {
            ".bin".to_owned()
        } else {
            format!(".{subtype}")
        }
    }

    /// 从连接池取得连接；池等待超时等故障收敛为内部错误。
    fn connection(&self) -> Result<PooledConnection<SqliteConnectionManager>, AppError> {
        self.pool
            .get()
            .map_err(|error| AppError::from(DbError::Pool(error.to_string())))
    }
}

/// 将源文件移动到目标路径，跨卷时回退复制+删除。
///
/// 形参 `source`：源文件路径；
/// 形参 `target`：目标文件路径。
fn move_file(source: &Path, target: &Path) -> io::Result<()> {
    move_file_with(source, target, |source, target| fs::rename(source, target))
}

/// 以可注入的重命名实现移动文件；目标已存在时拒绝覆盖。
///
/// 对齐 Java `Files.move` 不带 `REPLACE_EXISTING` 的语义：目标先以 `create_new`
/// 原子占位，并发场景下只有一个调用能取得目标名；随后优先重命名，跨卷失败
/// （`CrossesDevices`）时把源内容复制到已占位目标再删除源文件。
///
/// 形参 `source`：源文件路径；
/// 形参 `target`：目标文件路径；
/// 形参 `rename`：重命名实现，生产使用 `fs::rename`，测试注入模拟跨卷错误。
fn move_file_with<F>(source: &Path, target: &Path, rename: F) -> io::Result<()>
where
    F: FnOnce(&Path, &Path) -> io::Result<()>,
{
    // 原子占位：目标已存在（含序号耗尽或并发创建）时直接失败，绝不覆盖。
    let mut placeholder = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)?;
    match rename(source, target) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::CrossesDevices => {
            // 跨卷：目标卷上无法重命名，改为复制到占位文件后删除源文件。
            let copied = File::open(source).and_then(|mut reader| {
                io::copy(&mut reader, &mut placeholder)?;
                placeholder.sync_all()
            });
            drop(placeholder);
            match copied {
                Ok(()) => fs::remove_file(source),
                Err(error) => {
                    // 复制中途失败时清理占位文件，避免残留半截归档。
                    let _ = fs::remove_file(target);
                    Err(error)
                }
            }
        }
        Err(error) => {
            drop(placeholder);
            let _ = fs::remove_file(target);
            Err(error)
        }
    }
}

/// 读取普通文件全部字节；不存在、非普通文件或读取失败返回 `None`（失败记 `warn!`）。
///
/// 形参 `path`：图片文件路径。
fn read_bytes_from_file(path: &Path) -> Option<Vec<u8>> {
    if !path.is_file() {
        return None;
    }
    match fs::read(path) {
        Ok(bytes) => Some(bytes),
        Err(error) => {
            warn!("图片读取失败,已跳过: {}: {error}", path.display());
            None
        }
    }
}

/// 将路径转为绝对路径文本；无法绝对化时返回 `None`。
///
/// 形参 `path`：待转换的路径。
fn absolute_text(path: &Path) -> Option<String> {
    absolute(path)
        .ok()
        .map(|absolute_path| absolute_path.to_string_lossy().into_owned())
}

/// 将路径绝对化并按 `.`/`..` 做纯词法归一；不解析符号链接。
///
/// 形参 `path`：待归一的路径。
fn absolute_normalized(path: &Path) -> Option<PathBuf> {
    let absolute_path = absolute(path).ok()?;
    Some(normalize_lexically(&absolute_path))
}

/// 纯词法归一：去除 `.`，把 `..` 回退到上一级；绝对路径在根目录之上的 `..` 忽略。
///
/// 形参 `path`：已绝对化的路径。
fn normalize_lexically(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if normalized.file_name().is_some() {
                    normalized.pop();
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

#[cfg(test)]
mod tests {
    use std::fmt::Debug;
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::{LoadedImage, OcrImageService, move_file, move_file_with};
    use crate::error::{AppError, BusinessCode};
    use crate::model::ocr::{LogStatus, OcrLog};
    use crate::service::ocr_log::OcrLogService;
    use crate::service::system_config::SystemConfigService;
    use crate::service::test_support::{cleanup as cleanup_database, setup_database};

    /// 创建本测试独占的临时目录（`%TEMP%/ol-core-ocr-<pid>-<seq>`）。
    ///
    /// 形参 `label`：用途标识，拼入目录名便于识别残留。
    fn temp_dir(label: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ol-core-ocr-{label}-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 删除临时目录；Windows 句柄延迟释放时短间隔重试。
    ///
    /// 形参 `dir`：待删除的临时目录。
    fn cleanup(dir: &Path) {
        for _ in 0..100 {
            if fs::remove_dir_all(dir).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        fs::remove_dir_all(dir).unwrap();
    }

    /// 将路径绝对化，用作返回值断言基准。
    ///
    /// 形参 `path`：待绝对化的路径。
    fn absolute(path: &Path) -> PathBuf {
        std::path::absolute(path).unwrap()
    }

    /// 构造未持久化的识别日志；审计列由仓储写入。
    ///
    /// 形参 `ocr_no`：识别号；
    /// 形参 `image_path`：图像路径。
    fn new_log(ocr_no: Option<&str>, image_path: Option<&str>) -> OcrLog {
        OcrLog {
            id: 0,
            ocr_no: ocr_no.map(str::to_owned),
            image_path: image_path.map(str::to_owned),
            ocr_result: Some("OCR TEXT".to_owned()),
            qrcode_result: None,
            matched_data: None,
            status: LogStatus::Success,
            printed_at: None,
            remark: None,
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        }
    }

    /// 提取业务错误码与消息。
    ///
    /// 形参 `result`：被测操作返回结果。
    fn business_error<T: Debug>(result: Result<T, AppError>) -> (BusinessCode, String) {
        match result {
            Err(AppError::Business(code, message)) => (code, message),
            other => panic!("期望业务错误，实际：{other:?}"),
        }
    }

    #[test]
    fn should_archive_to_default_absolute_and_relative_dirs() {
        let (db_dir, pool) = setup_database();
        let config = Arc::new(SystemConfigService::new(pool.clone()));
        let service = OcrImageService::new(pool.clone(), Arc::clone(&config));
        let dir = temp_dir("archive");

        // 归档关闭：原路径返回且文件不移动。
        let disabled = dir.join("disabled.png");
        fs::write(&disabled, [1]).unwrap();
        let result = service
            .archive_if_enabled(Some(disabled.to_str().unwrap()))
            .unwrap();
        assert_eq!(PathBuf::from(result), absolute(&disabled));
        assert!(disabled.is_file());

        // 归档开启且未配置目录：移动到监控目录下默认子目录。
        config.set_archive_enabled(true).unwrap();
        config.set_watch_directory(dir.to_str().unwrap()).unwrap();
        let default_source = dir.join("default.png");
        fs::write(&default_source, [2]).unwrap();
        let result = service
            .archive_if_enabled(Some(default_source.to_str().unwrap()))
            .unwrap();
        let expected = dir.join("ocred_images").join("default.png");
        assert_eq!(PathBuf::from(result), absolute(&expected));
        assert!(!default_source.exists());
        assert!(expected.is_file());

        // 配置绝对归档目录。
        let custom = dir.join("custom-archive");
        config
            .set_archive_directory(Some(custom.to_str().unwrap()))
            .unwrap();
        let absolute_source = dir.join("absolute.png");
        fs::write(&absolute_source, [3]).unwrap();
        let result = service
            .archive_if_enabled(Some(absolute_source.to_str().unwrap()))
            .unwrap();
        let expected = custom.join("absolute.png");
        assert_eq!(PathBuf::from(result), absolute(&expected));
        assert!(expected.is_file());

        // 相对归档目录基于监控目录解析，而非源文件父目录。
        config.set_archive_directory(Some("my-archive")).unwrap();
        let relative_source = dir.join("relative.png");
        fs::write(&relative_source, [4]).unwrap();
        let result = service
            .archive_if_enabled(Some(relative_source.to_str().unwrap()))
            .unwrap();
        let expected = dir.join("my-archive").join("relative.png");
        assert_eq!(PathBuf::from(result), absolute(&expected));
        assert!(expected.is_file());

        // 相对归档目录且监控目录未配置：跳过归档，原路径返回。
        config.set_watch_directory("").unwrap();
        let unresolved = dir.join("unresolved.png");
        fs::write(&unresolved, [5]).unwrap();
        let result = service
            .archive_if_enabled(Some(unresolved.to_str().unwrap()))
            .unwrap();
        assert_eq!(result, unresolved.to_str().unwrap());
        assert!(unresolved.is_file());

        // 未配置归档目录且监控目录为 Java 空白：同样不可解析。
        config.set_archive_directory(None).unwrap();
        config.set_watch_directory("\u{3000}").unwrap();
        let blank_watch = dir.join("blank-watch.png");
        fs::write(&blank_watch, [6]).unwrap();
        let result = service
            .archive_if_enabled(Some(blank_watch.to_str().unwrap()))
            .unwrap();
        assert_eq!(result, blank_watch.to_str().unwrap());
        assert!(blank_watch.is_file());

        // 文件不存在/非普通文件：原路径返回。
        config.set_watch_directory(dir.to_str().unwrap()).unwrap();
        let missing = dir.join("missing.png");
        let missing_text = missing.to_str().unwrap().to_owned();
        assert_eq!(
            service.archive_if_enabled(Some(&missing_text)).unwrap(),
            missing_text
        );

        // 归档目录无法创建（目标路径被同名文件占用）：IO 失败回退原路径。
        let blocker = dir.join("blocked");
        fs::write(&blocker, [7]).unwrap();
        config
            .set_archive_directory(Some(blocker.to_str().unwrap()))
            .unwrap();
        let io_source = dir.join("io-error.png");
        fs::write(&io_source, [8]).unwrap();
        let result = service
            .archive_if_enabled(Some(io_source.to_str().unwrap()))
            .unwrap();
        assert_eq!(result, io_source.to_str().unwrap());
        assert!(io_source.is_file());

        // 入参为空：原样返回。
        assert_eq!(service.archive_if_enabled(None), None);
        assert_eq!(service.archive_if_enabled(Some("")), Some(String::new()));
        assert_eq!(
            service.archive_if_enabled(Some("   ")),
            Some("   ".to_owned())
        );
        assert_eq!(
            service.archive_if_enabled(Some("\u{3000}")),
            Some("\u{3000}".to_owned())
        );

        drop(service);
        drop(config);
        drop(pool);
        cleanup_database(&db_dir);
        cleanup(&dir);
    }

    #[test]
    fn should_skip_archive_when_source_already_in_archive_dir() {
        let (db_dir, pool) = setup_database();
        let config = Arc::new(SystemConfigService::new(pool.clone()));
        let service = OcrImageService::new(pool.clone(), Arc::clone(&config));
        let dir = temp_dir("archived");

        let archive_dir = dir.join("ocred_images");
        fs::create_dir_all(&archive_dir).unwrap();
        let archived = archive_dir.join("foo.png");
        fs::write(&archived, [1]).unwrap();
        config.set_archive_enabled(true).unwrap();
        config.set_watch_directory(dir.to_str().unwrap()).unwrap();

        let result = service
            .archive_if_enabled(Some(archived.to_str().unwrap()))
            .unwrap();
        assert_eq!(PathBuf::from(result), absolute(&archived));
        assert!(archived.is_file());
        assert!(!archive_dir.join("ocred_images").exists());

        drop(service);
        drop(config);
        drop(pool);
        cleanup_database(&db_dir);
        cleanup(&dir);
    }

    #[test]
    fn should_resolve_unique_names_when_conflicts_exist() {
        let dir = temp_dir("unique");

        // 目标不存在：原样返回。
        let free = dir.join("free.png");
        assert_eq!(OcrImageService::resolve_unique(&free), free);

        // 冲突逐级追加序号。
        let target = dir.join("foo.png");
        fs::write(&target, [1]).unwrap();
        assert_eq!(
            OcrImageService::resolve_unique(&target),
            dir.join("foo_1.png")
        );
        fs::write(dir.join("foo_1.png"), [2]).unwrap();
        assert_eq!(
            OcrImageService::resolve_unique(&target),
            dir.join("foo_2.png")
        );

        // 无扩展名按整体追加序号。
        let no_ext = dir.join("noext");
        fs::write(&no_ext, [1]).unwrap();
        assert_eq!(
            OcrImageService::resolve_unique(&no_ext),
            dir.join("noext_1")
        );

        // 以点开头视为无扩展名（点位于首位不拆分）。
        let hidden = dir.join(".hidden");
        fs::write(&hidden, [1]).unwrap();
        assert_eq!(
            OcrImageService::resolve_unique(&hidden),
            dir.join(".hidden_1")
        );

        cleanup(&dir);
    }

    #[test]
    fn should_archive_with_sequence_when_target_conflicts() {
        let (db_dir, pool) = setup_database();
        let config = Arc::new(SystemConfigService::new(pool.clone()));
        let service = OcrImageService::new(pool.clone(), Arc::clone(&config));
        let dir = temp_dir("conflict");

        let archive_dir = dir.join("ocred_images");
        fs::create_dir_all(&archive_dir).unwrap();
        fs::write(archive_dir.join("foo.png"), [9]).unwrap();
        fs::write(archive_dir.join("foo_1.png"), [8]).unwrap();
        let source = dir.join("foo.png");
        fs::write(&source, [1]).unwrap();
        config.set_archive_enabled(true).unwrap();
        config.set_watch_directory(dir.to_str().unwrap()).unwrap();

        let result = service
            .archive_if_enabled(Some(source.to_str().unwrap()))
            .unwrap();
        let expected = archive_dir.join("foo_2.png");
        assert_eq!(PathBuf::from(result), absolute(&expected));
        assert!(expected.is_file());
        assert!(!source.exists());
        // 既有冲突文件不被覆盖。
        assert_eq!(fs::read(archive_dir.join("foo.png")).unwrap(), [9]);
        assert_eq!(fs::read(archive_dir.join("foo_1.png")).unwrap(), [8]);

        drop(service);
        drop(config);
        drop(pool);
        cleanup_database(&db_dir);
        cleanup(&dir);
    }

    #[test]
    fn should_detect_archived_paths() {
        let (db_dir, pool) = setup_database();
        let config = Arc::new(SystemConfigService::new(pool.clone()));
        let service = OcrImageService::new(pool.clone(), Arc::clone(&config));
        let dir = temp_dir("is-archived");

        // 归档目录不可解析：false。
        assert!(!service.is_archived_path(Some(&dir.join("a.png"))));

        // 绝对归档目录：目录内（含子目录与目录本身）为 true，外部为 false。
        let archive_dir = dir.join("done");
        config
            .set_archive_directory(Some(archive_dir.to_str().unwrap()))
            .unwrap();
        config.set_watch_directory(dir.to_str().unwrap()).unwrap();
        assert!(service.is_archived_path(Some(&archive_dir.join("a.png"))));
        assert!(service.is_archived_path(Some(&archive_dir)));
        assert!(service.is_archived_path(Some(&archive_dir.join("deep").join("a.png"))));
        assert!(!service.is_archived_path(Some(&dir.join("a.png"))));

        // null 路径：false。
        assert!(!service.is_archived_path(None));

        // 相对归档目录基于监控目录解析：深层子路径为 true。
        config.set_archive_directory(Some("my-archive")).unwrap();
        assert!(service.is_archived_path(Some(&dir.join("my-archive").join("deep").join("a.png"))));

        // `..` 路径按纯词法归一后判断。
        config
            .set_archive_directory(Some(archive_dir.to_str().unwrap()))
            .unwrap();
        assert!(service.is_archived_path(Some(
            &dir.join("watch").join("..").join("done").join("a.png")
        )));
        assert!(
            !service.is_archived_path(Some(&archive_dir.join("..").join("outside").join("a.png")))
        );

        // 归档目录等于监控根：不能排除整棵树。
        config
            .set_archive_directory(Some(dir.to_str().unwrap()))
            .unwrap();
        config.set_watch_directory(dir.to_str().unwrap()).unwrap();
        assert!(!service.is_archived_path(Some(&dir.join("a.png"))));

        // 归档目录是监控根祖先：同样不能排除整棵树。
        config
            .set_archive_directory(Some(dir.to_str().unwrap()))
            .unwrap();
        config
            .set_watch_directory(dir.join("watch").to_str().unwrap())
            .unwrap();
        assert!(!service.is_archived_path(Some(&dir.join("watch").join("a.png"))));

        drop(service);
        drop(config);
        drop(pool);
        cleanup_database(&db_dir);
        cleanup(&dir);
    }

    #[test]
    fn should_load_image_bytes_with_archive_fallback_and_media_types() {
        let (db_dir, pool) = setup_database();
        let config = Arc::new(SystemConfigService::new(pool.clone()));
        let service = OcrImageService::new(pool.clone(), Arc::clone(&config));
        let logs = OcrLogService::new(pool.clone());
        let dir = temp_dir("load");

        // 识别号为空：BadRequest。
        assert_eq!(
            business_error(service.load_by_ocr_no(None)),
            (BusinessCode::BadRequest, "识别号不能为空".to_owned())
        );
        assert_eq!(
            business_error(service.load_by_ocr_no(Some(" \u{3000}"))),
            (BusinessCode::BadRequest, "识别号不能为空".to_owned())
        );

        // 识别号不存在：NotFound。
        assert_eq!(
            business_error(service.load_by_ocr_no(Some("OCR-X"))),
            (BusinessCode::NotFound, "识别号不存在: OCR-X".to_owned())
        );

        // 原路径命中：返回字节与按扩展名推断的媒体类型。
        let image = dir.join("photo.JPG");
        fs::write(&image, [1, 2, 3]).unwrap();
        logs.insert(
            &new_log(Some("OCR-1"), Some(image.to_str().unwrap())),
            "alice",
        )
        .unwrap();
        let loaded = service.load_by_ocr_no(Some("OCR-1")).unwrap();
        assert_eq!(
            loaded,
            LoadedImage {
                ocr_no: "OCR-1".to_owned(),
                media_type: "image/jpeg".to_owned(),
                bytes: vec![1, 2, 3],
            }
        );

        // 原路径被清理：回退归档目录同名副本。
        fs::remove_file(&image).unwrap();
        let archive_dir = dir.join("ocred_images");
        fs::create_dir_all(&archive_dir).unwrap();
        fs::write(archive_dir.join("photo.JPG"), [4, 5]).unwrap();
        config.set_watch_directory(dir.to_str().unwrap()).unwrap();
        assert_eq!(
            service.load_by_ocr_no(Some("OCR-1")).unwrap().bytes,
            vec![4, 5]
        );

        // 原路径与归档目录均无文件：NotFound。
        fs::remove_file(archive_dir.join("photo.JPG")).unwrap();
        assert_eq!(
            business_error(service.load_by_ocr_no(Some("OCR-1"))),
            (
                BusinessCode::NotFound,
                "识别号 OCR-1 对应图片不存在或已被清理".to_owned()
            )
        );

        // 日志无图像路径：同样按图片缺失处理。
        logs.insert(&new_log(Some("OCR-2"), None), "alice").unwrap();
        assert_eq!(
            business_error(service.load_by_ocr_no(Some("OCR-2"))),
            (
                BusinessCode::NotFound,
                "识别号 OCR-2 对应图片不存在或已被清理".to_owned()
            )
        );

        // 媒体类型映射。
        assert_eq!(
            OcrImageService::media_type_of(None),
            "application/octet-stream"
        );
        assert_eq!(
            OcrImageService::media_type_of(Some("  ")),
            "application/octet-stream"
        );
        assert_eq!(
            OcrImageService::media_type_of(Some("C:/img/a.png")),
            "image/png"
        );
        assert_eq!(
            OcrImageService::media_type_of(Some("C:/img/a.PNG")),
            "image/png"
        );
        assert_eq!(
            OcrImageService::media_type_of(Some("C:/img/a.jpg")),
            "image/jpeg"
        );
        assert_eq!(
            OcrImageService::media_type_of(Some("C:/img/a.jpeg")),
            "image/jpeg"
        );
        assert_eq!(
            OcrImageService::media_type_of(Some("C:/img/a.gif")),
            "image/gif"
        );
        assert_eq!(
            OcrImageService::media_type_of(Some("C:/img/a.bmp")),
            "image/bmp"
        );
        assert_eq!(
            OcrImageService::media_type_of(Some("C:/img/a.webp")),
            "image/webp"
        );
        assert_eq!(
            OcrImageService::media_type_of(Some("C:/img/a.tif")),
            "image/tiff"
        );
        assert_eq!(
            OcrImageService::media_type_of(Some("C:/img/a.tiff")),
            "image/tiff"
        );
        assert_eq!(
            OcrImageService::media_type_of(Some("C:/img/a.")),
            "application/octet-stream"
        );
        assert_eq!(
            OcrImageService::media_type_of(Some("C:/img/noext")),
            "application/octet-stream"
        );
        assert_eq!(
            OcrImageService::media_type_of(Some("C:/img/a.txt")),
            "application/octet-stream"
        );

        // 下载扩展名映射。
        assert_eq!(OcrImageService::extension_for("image/jpeg"), ".jpg");
        assert_eq!(OcrImageService::extension_for("image/png"), ".png");
        assert_eq!(OcrImageService::extension_for("image/gif"), ".gif");
        assert_eq!(
            OcrImageService::extension_for("application/octet-stream"),
            ".bin"
        );
        assert_eq!(OcrImageService::extension_for("text"), ".bin");

        drop(logs);
        drop(service);
        drop(config);
        drop(pool);
        cleanup_database(&db_dir);
        cleanup(&dir);
    }

    #[test]
    fn should_fall_back_to_copy_delete_when_move_crosses_devices() {
        let dir = temp_dir("cross-device");
        let source = dir.join("src.png");
        fs::write(&source, [1, 2, 3]).unwrap();
        let target = dir.join("dst.png");

        // 注入跨卷错误，验证复制+删除回退（无需真实第二卷）。
        move_file_with(&source, &target, |_, _| {
            Err(io::Error::new(
                io::ErrorKind::CrossesDevices,
                "模拟跨卷移动",
            ))
        })
        .unwrap();

        assert!(!source.exists());
        assert_eq!(fs::read(&target).unwrap(), [1, 2, 3]);

        cleanup(&dir);
    }

    #[test]
    fn should_refuse_to_overwrite_existing_target_when_moving() {
        let dir = temp_dir("no-overwrite");
        let source = dir.join("src.png");
        fs::write(&source, [1]).unwrap();
        let target = dir.join("dst.png");
        fs::write(&target, [9]).unwrap();

        // 目标已存在时不得调用重命名，原目标内容与源文件均保留。
        let error = move_file_with(&source, &target, |_, _| {
            panic!("目标已存在时不得尝试移动");
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&target).unwrap(), [9]);
        assert_eq!(fs::read(&source).unwrap(), [1]);

        cleanup(&dir);
    }

    #[test]
    fn should_move_with_rename_when_target_absent() {
        let dir = temp_dir("move");
        let source = dir.join("src.png");
        fs::write(&source, [5]).unwrap();
        let target = dir.join("dst.png");

        move_file(&source, &target).unwrap();

        assert!(!source.exists());
        assert_eq!(fs::read(&target).unwrap(), [5]);

        cleanup(&dir);
    }

    #[test]
    fn should_clean_up_temp_dirs() {
        let dir = temp_dir("cleanup");
        assert!(dir.is_dir());
        fs::write(dir.join("probe.txt"), [1]).unwrap();
        cleanup(&dir);
        assert!(!dir.exists());
    }
}
