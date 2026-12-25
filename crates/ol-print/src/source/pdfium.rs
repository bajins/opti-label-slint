//! pdfium 动态库绑定与进程级实例缓存。
//!
//! `pdfium-render` 把动态库绑定提升为进程级 `OnceCell`，首次初始化后不能再换库/重绑；
//! 因此本模块用一个互斥锁串行化首次绑定，并把成功构造的 [`Pdfium`] 存入进程级缓存，
//! 后续调用直接复用。实例缓存随进程存活、永不析构：避免在渲染过程中执行
//! `FPDF_DestroyLibrary` 或卸载 DLL。
//!
//! 绑定失败（目录不存在、架构不匹配、缺少导出符号等）统一返回
//! `pdfium 动态库未找到: {path}` 内部错误，底层原因写入日志；若 pdfium-render 的进程级
//! 绑定已被本进程其它代码初始化（无法取得其绑定所有权），返回
//! `PDF 渲染失败: pdfium 动态库已由其他代码初始化`，避免误报缺库；不 panic。

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};

use ol_core::error::AppError;
use pdfium_render::prelude::{Pdfium, PdfiumError};
use tracing::{debug, warn};

/// 进程级 pdfium 实例（首次成功绑定后复用）。
static INSTANCE: OnceLock<Pdfium> = OnceLock::new();

/// 首次绑定互斥锁：保证 `Pdfium::bind_to_library` 与全局绑定初始化只执行一次。
static BIND_LOCK: Mutex<()> = Mutex::new(());

/// 计算目标动态库完整路径。
///
/// 形参 `dir`：动态库所在目录；`None` 时只返回平台库名（交由系统搜索路径查找）。
pub(crate) fn library_path(dir: Option<&Path>) -> PathBuf {
    match dir {
        Some(dir) => Pdfium::pdfium_platform_library_name_at_path(dir),
        None => PathBuf::from(Pdfium::pdfium_platform_library_name()),
    }
}

/// 取得进程级 [`Pdfium`] 实例；首次调用按目录绑定动态库。
///
/// 绑定成功后实例缓存到进程结束；绑定失败不缓存，后续调用可重试（例如用户补齐 DLL 后）。
/// 形参 `dir`：动态库所在目录；`None` 时按平台库名从系统搜索路径加载。
pub(crate) fn bind(dir: Option<&Path>) -> Result<&'static Pdfium, AppError> {
    if let Some(instance) = INSTANCE.get() {
        return Ok(instance);
    }
    // 绑定是进程级一次性动作：串行化首次初始化；锁中毒时继续使用内部值。
    let _guard = BIND_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(instance) = INSTANCE.get() {
        return Ok(instance);
    }
    let path = library_path(dir);
    let bindings = match Pdfium::bind_to_library(&path) {
        Ok(bindings) => bindings,
        Err(error) => {
            warn!("pdfium 动态库绑定失败（{}）：{error}", path.display());
            return Err(bind_error(&error, &path));
        }
    };
    let instance = Pdfium::new(bindings);
    if INSTANCE.set(instance).is_err() {
        // 持锁且已双重检查后正常不可达；防御外部并发初始化，保留先到实例。
        debug!("pdfium 实例已由其他路径初始化，保留先到实例");
    }
    INSTANCE.get().ok_or_else(|| missing_library(&path))
}

/// 构造缺库错误：带完整动态库路径。
///
/// 形参 `path`：尝试加载的动态库路径。
fn missing_library(path: &Path) -> AppError {
    AppError::internal(format!("pdfium 动态库未找到: {}", path.display()))
}

/// 把绑定错误映射为对调用方有意义的错误。
///
/// pdfium-render 的全局绑定若已被本进程其它代码初始化，`bind_to_library` 返回
/// `PdfiumLibraryBindingsAlreadyInitialized` 且无法取回已有绑定，此时不应误报缺库。
///
/// 形参 `error`：`bind_to_library` 返回的错误；
/// 形参 `path`：本次尝试加载的动态库路径。
fn bind_error(error: &PdfiumError, path: &Path) -> AppError {
    if matches!(error, PdfiumError::PdfiumLibraryBindingsAlreadyInitialized) {
        AppError::internal("PDF 渲染失败: pdfium 动态库已由其他代码初始化")
    } else {
        missing_library(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 给定目录时路径为「目录/平台库名」，未给目录时只含平台库名。
    #[test]
    fn should_build_platform_library_path() {
        let name = Pdfium::pdfium_platform_library_name();
        let dir = Path::new("C:/optilabel/pdfium");
        assert_eq!(library_path(Some(dir)), dir.join(&name));
        assert_eq!(library_path(None), PathBuf::from(&name));
    }

    /// 缺库错误文案包含完整路径。
    #[test]
    fn should_report_missing_library_with_path() {
        let path = Path::new("C:/optilabel/pdfium").join("pdfium.dll");
        assert_eq!(
            missing_library(&path).to_string(),
            format!("pdfium 动态库未找到: {}", path.display())
        );
    }

    /// 全局绑定已被其它代码初始化时给出明确冲突错误，而非误报缺库。
    #[test]
    fn should_report_external_binding_conflict() {
        let path = Path::new("C:/optilabel/pdfium").join("pdfium.dll");
        assert_eq!(
            bind_error(&PdfiumError::PdfiumLibraryBindingsAlreadyInitialized, &path),
            AppError::internal("PDF 渲染失败: pdfium 动态库已由其他代码初始化")
        );
    }
}
