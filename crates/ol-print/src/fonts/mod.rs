//! 字体发现与 hmtx 度量。
//!
//! 负责扫描 `fonts_dir` 下的 TTF、建立「显示名 → 字体」注册表、解析 `fonts_default` /
//! `fonts_optional`、加载 TTC face，并按源项目 Java `getStringWidth` 的口径计算文本宽度：
//! 逐字符取 hmtx 水平步进，按 `Math.round(advance * 1000f / unitsPerEm)` 取整到 1/1000 em
//! 后求和，再乘字号除 1000（无 kerning）。该取整顺序与 PDFBox 生成 Golden 的实现一致；
//! 若先求和再按 unitsPerEm 缩放，会与 Java 结果产生小数误差。
//!
//! 解析优先级：原名 → `default` → 任意本地字体（文件名字典序，确定性）→ 系统字体回退
//! （`simsun.ttc`/`msyh.ttc`/`Deng.ttf`，规格新增行为）→ 无字体（调用方使用内置 ASCII 回退）。
//! 所有字体文件解析失败只跳过并告警，不中断整份模板渲染。

mod metrics;
mod source;

use std::collections::HashMap;
use std::path::PathBuf;

use tracing::debug;

pub use metrics::FontFace;

/// 字体配置。
///
/// 由应用配置层从 `PrintConfig` 转换为本结构后交给 [`FontRegistry::discover`]。
#[derive(Debug, Clone)]
pub struct FontConfig {
    /// 字体目录，默认 `data/fonts`。
    pub fonts_dir: PathBuf,
    /// 默认字体文件名（须以 `.ttf` 结尾且实际存在才注册 `default` 键）。
    pub fonts_default: String,
    /// 可选字体文件名列表，逗号（含全角逗号）分隔，缺失项保留空位。
    pub fonts_optional: String,
    /// 是否启用 TTF 文字；仅记录配置，注册表照常构建，由调用方决定渲染路径。
    pub use_ttf: bool,
    /// 系统字体目录列表，默认 `C:\Windows\Fonts`；按目录顺序查找内置中文字体。
    pub system_font_dirs: Vec<PathBuf>,
}

impl Default for FontConfig {
    /// 与 `PrintConfig` 的默认值保持一致：`data/fonts`、`SimSun`、空可选列表、启用 TTF。
    ///
    /// 系统字体目录固定为 `C:\Windows\Fonts`（应用仅支持 Windows）。
    fn default() -> Self {
        Self {
            fonts_dir: PathBuf::from("data/fonts"),
            fonts_default: String::from("SimSun"),
            fonts_optional: String::new(),
            use_ttf: true,
            system_font_dirs: vec![PathBuf::from(r"C:\Windows\Fonts")],
        }
    }
}

/// 字体标识：注册表内按发现顺序分配的稳定编号。
#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct FontId(pub u32);

/// 字体注册表：名称到字体、字体面与可选字体列表的统一入口。
pub struct FontRegistry {
    /// 已加载字体面，索引即 `FontId`。
    faces: Vec<FontFace>,
    /// 本地字体显示名 → 字体标识（重名取文件名字典序首个）。
    names: HashMap<String, FontId>,
    /// 系统回退字体的显示名/别名 → 字体标识。
    system_names: HashMap<String, FontId>,
    /// 可加载的可选字体标识（配置顺序，缺失项跳过）。
    optional_ids: Vec<FontId>,
    /// 与可选字体配置项一一对应的显示名，缺失项为空串（对齐源的空位语义）。
    optional_names: Vec<String>,
    /// `default` 键对应的字体。
    default_id: Option<FontId>,
    /// 任意回退字体（本地字体文件名字典序首个）。
    any_id: Option<FontId>,
    /// 无效 `FontId` 返回的内置空字体，保证库层不 panic。
    invalid_face: FontFace,
}

impl FontRegistry {
    /// 扫描本地字体目录与系统字体目录并构建注册表。
    ///
    /// 坏文件/截断字体跳过并告警；目录缺失按空目录处理，不 panic。
    ///
    /// 形参 `config`：字体配置（目录、默认/可选文件名与系统字体目录）。
    pub fn discover(config: &FontConfig) -> Self {
        let _perf = ol_core::perf::scope("font.discover");
        let discovery = source::discover(config);
        debug!(
            faces = discovery.faces.len(),
            optional = discovery.optional_ids.len(),
            "字体注册表已构建"
        );
        Self {
            faces: discovery.faces,
            names: discovery.names,
            system_names: discovery.system_names,
            optional_ids: discovery.optional_ids,
            optional_names: discovery.optional_names,
            default_id: discovery.default_id,
            any_id: discovery.any_id,
            invalid_face: FontFace::empty(),
        }
    }

    /// 按名称解析字体。
    ///
    /// 解析顺序：原名 → `default` → 任意本地字体 → 系统字体回退；均无返回 `None`。
    ///
    /// 形参 `name`：字体显示名（如 `Arial`、`宋体`），大小写敏感。
    pub fn resolve(&self, name: &str) -> Option<FontId> {
        self.names
            .get(name)
            .copied()
            .or(self.default_id)
            .or(self.any_id)
            .or_else(|| self.system_names.get(name).copied())
    }

    /// 返回字体面。
    ///
    /// 形参 `id`：字体标识；无效标识（非本注册表签发）返回内置空字体，保证不 panic。
    pub fn face(&self, id: FontId) -> &FontFace {
        self.faces.get(id.0 as usize).unwrap_or(&self.invalid_face)
    }

    /// 返回可加载的可选字体标识，顺序与配置一致，缺失/非 TTF 项跳过。
    pub fn optional_ids(&self) -> &[FontId] {
        &self.optional_ids
    }

    /// 返回与可选字体配置项一一对应的显示名，缺失/非 TTF 项为空串。
    pub fn optional_names(&self) -> &[String] {
        &self.optional_names
    }

    /// 计算文本宽度（单位 pt）。
    ///
    /// 形参 `id`：字体标识；`text`：待测文本；`font_size`：字号（pt）。
    /// 与 Java `getStringWidth(text) * fontSize / 1000` 逐位相等；缺字按 0 宽跳过，
    /// 由排版层用 [`Self::glyph`] 判定并做逐字符字体回退。
    pub fn measure(&self, id: FontId, text: &str, font_size: f32) -> f32 {
        self.face(id).measure(text, font_size)
    }

    /// 返回字符在字体中的 glyph id。
    ///
    /// 形参 `id`：字体标识；`c`：待查字符。
    pub fn glyph(&self, id: FontId, c: char) -> Option<u16> {
        self.face(id).glyph(c)
    }
}

/// 测试辅助：独占临时目录、本机字体定位与最小配置构造。
#[cfg(test)]
pub(crate) mod test_support {
    use std::env;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::FontConfig;

    /// 临时目录自增序号，保证并行测试互不干扰。
    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// 测试独占临时目录，析构时尽力清理。
    pub(crate) struct TempDir {
        /// 目录绝对路径。
        path: PathBuf,
    }

    impl TempDir {
        /// 创建带进程号与自增序号的临时目录。
        ///
        /// 形参 `label`：目录名后缀，便于定位失败用例。
        pub(crate) fn new(label: &str) -> Self {
            let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = env::temp_dir().join(format!(
                "ol-print-fonts-{}-{sequence}-{label}",
                process::id()
            ));
            fs::create_dir_all(&path).expect("创建临时字体目录");
            Self { path }
        }

        /// 返回临时目录路径。
        pub(crate) fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    /// 返回本机 Windows 字体路径；文件不存在返回 `None`。
    ///
    /// 形参 `file_name`：字体文件名（如 `arial.ttf`）。
    pub(crate) fn windows_font(file_name: &str) -> Option<PathBuf> {
        let path = Path::new(r"C:\Windows\Fonts").join(file_name);
        path.is_file().then_some(path)
    }

    /// 复制字体文件到测试目录。
    ///
    /// 形参 `source`：源字体路径；`target`：目标路径。
    pub(crate) fn copy_font(source: &Path, target: &Path) {
        fs::copy(source, target).expect("复制字体文件");
    }

    /// 构造关闭系统回退的最小配置。
    ///
    /// 形参 `dir`：本地字体目录。
    pub(crate) fn config(dir: &Path) -> FontConfig {
        FontConfig {
            fonts_dir: dir.to_path_buf(),
            fonts_default: String::new(),
            fonts_optional: String::new(),
            use_ttf: true,
            system_font_dirs: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::test_support::{TempDir, config, copy_font, windows_font};
    use super::*;

    #[test]
    fn should_resolve_measure_and_glyph_through_registry() {
        let Some(arial) = windows_font("arial.ttf") else {
            eprintln!(
                "SKIP should_resolve_measure_and_glyph_through_registry: 缺少 C:\\Windows\\Fonts\\arial.ttf"
            );
            return;
        };
        let dir = TempDir::new("registry");
        copy_font(&arial, &dir.path().join("local.ttf"));
        let registry = FontRegistry::discover(&config(dir.path()));
        let id = registry.resolve("Arial").expect("Arial 应可解析");

        assert_eq!(
            registry.measure(id, "Hello", 10.0),
            registry.face(id).measure("Hello", 10.0)
        );
        assert_eq!(registry.glyph(id, 'H'), registry.face(id).glyph('H'));
        assert!(registry.glyph(id, 'H').is_some());
        assert_eq!(registry.glyph(id, '\u{10FFFD}'), None);
        assert_eq!(registry.measure(id, "\u{10FFFD}", 10.0), 0.0);
    }

    #[test]
    fn should_not_panic_for_invalid_font_id() {
        let dir = TempDir::new("invalid-id");
        let registry = FontRegistry::discover(&config(dir.path()));
        let invalid = FontId(999);

        assert_eq!(registry.face(invalid).display_name, "");
        assert_eq!(registry.face(invalid).measure("abc", 10.0), 0.0);
        assert_eq!(registry.glyph(invalid, 'a'), None);
        assert_eq!(registry.resolve("Arial"), None);
        assert!(registry.optional_ids().is_empty());
        assert!(registry.optional_names().is_empty());
    }

    #[test]
    fn should_ignore_missing_fonts_dir() {
        let dir = TempDir::new("missing-dir");
        let missing = dir.path().join("not-created");
        let registry = FontRegistry::discover(&config(&missing));

        assert_eq!(registry.resolve("不存在"), None);
        assert!(registry.optional_ids().is_empty());
        assert_eq!(registry.measure(FontId(0), "text", 10.0), 0.0);
    }

    #[test]
    fn should_skip_non_ttf_and_broken_files_during_scan() {
        let Some(arial) = windows_font("arial.ttf") else {
            eprintln!(
                "SKIP should_skip_non_ttf_and_broken_files_during_scan: 缺少 C:\\Windows\\Fonts\\arial.ttf"
            );
            return;
        };
        let dir = TempDir::new("broken-scan");
        copy_font(&arial, &dir.path().join("good.ttf"));
        fs::write(dir.path().join("notes.txt"), "not a font").expect("写入非 TTF");
        fs::write(dir.path().join("broken.ttf"), "not a font").expect("写入坏字体");

        let mut config = config(dir.path());
        config.fonts_optional = "good.ttf,broken.ttf,notes.txt".to_owned();
        let registry = FontRegistry::discover(&config);

        assert!(registry.resolve("Arial").is_some());
        assert_eq!(registry.optional_ids().len(), 1);
        let names: Vec<&str> = registry
            .optional_names()
            .iter()
            .map(String::as_str)
            .collect();
        assert_eq!(names, ["Arial", "", ""]);
    }
}
