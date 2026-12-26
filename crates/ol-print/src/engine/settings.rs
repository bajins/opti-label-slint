//! 打印引擎设置：由配置层构造的运行期打印参数。
//!
//! 核心逻辑：集中承载打印 Provider 与队列服务读取的运行期设置——打印 DPI、默认渲染
//! 模式/转 PDF/模板格式、文字转轮廓与子集嵌入默认值、PDF 输出根目录、字体目录与
//! pdfium 目录。字段与源 `PrintConfig` 的打印分组一一对应，`Default` 与内置配置默认值
//! 保持一致（300 DPI、vector、TEMPLATE/HTML 默认转 PDF、json 模板格式），便于测试与
//! 尚未注入配置的装配路径使用。
//!
//! 设计意图：本类型只是不可变数据载体，不读取外部配置、不做路径解析；相对路径语义
//! 由装配层（`ol-app::print_services`）决定。

use std::env;
use std::path::PathBuf;

/// 打印运行期设置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrintSettings {
    /// 打印 DPI（构建 `PdfPrintContext` 的默认分辨率）。
    pub print_dpi: u32,
    /// 默认渲染模式名称（`vector`/`bitmap` 等，由引擎按名称解析）。
    pub default_render_mode: String,
    /// TEMPLATE/HTML 的默认 `contentToPdf` 开关。
    pub default_content_to_pdf: bool,
    /// 非 TEMPLATE 来源的默认模板格式占位。
    pub default_template_format: String,
    /// 默认是否将文字转为轮廓。
    pub default_text_to_outlines: bool,
    /// 默认是否嵌入字体子集。
    pub default_embed_subset: bool,
    /// PDF 输出根目录（`user_dir/pdf/yyyy-MM-dd/...`）。
    pub user_dir: PathBuf,
    /// 字体目录路径（原样保存配置值，解析由字体装配层完成）。
    pub fonts_dir_path: String,
    /// pdfium 动态库目录；`None` 按平台默认库名从系统搜索路径加载。
    pub pdfium_dir: Option<PathBuf>,
}

impl Default for PrintSettings {
    /// 使用与内置配置一致的默认值；`user_dir` 取当前工作目录，无法读取时回退 `.`。
    fn default() -> Self {
        Self {
            print_dpi: 300,
            default_render_mode: "vector".to_owned(),
            default_content_to_pdf: true,
            default_template_format: "json".to_owned(),
            default_text_to_outlines: false,
            default_embed_subset: false,
            user_dir: env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            fonts_dir_path: "data/fonts".to_owned(),
            pdfium_dir: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::env;

    use super::PrintSettings;

    #[test]
    fn should_default_print_settings() {
        let settings = PrintSettings::default();
        assert_eq!(settings.print_dpi, 300);
        assert_eq!(settings.default_render_mode, "vector");
        assert!(settings.default_content_to_pdf);
        assert_eq!(settings.default_template_format, "json");
        assert!(!settings.default_text_to_outlines);
        assert!(!settings.default_embed_subset);
        assert_eq!(
            settings.user_dir,
            env::current_dir().expect("应能读取当前工作目录")
        );
        assert_eq!(settings.fonts_dir_path, "data/fonts");
        assert_eq!(settings.pdfium_dir, None);
    }
}
