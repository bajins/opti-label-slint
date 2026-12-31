//! 字体目录扫描、名称映射与系统字体回退。
//!
//! 对齐源 `ReadFontsUtils` 的初始化流程：只扫描 `fonts_dir` 下后缀为 `.ttf` 的文件
//! （大小写不敏感），文件名去后缀后映射到名称表显示名；`fonts_default` 以文件名注册
//! `default` 键；`fonts_optional` 按配置顺序映射显示名并保留缺失项空位。系统字体回退
//! （SimSun/微软雅黑/等线）是规格新增行为，按显示名（含中英文别名）匹配。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::Arc;

use ol_core::javacompat::str::java_is_blank;
use tracing::{debug, warn};

use super::metrics::{FontFace, is_ttf_file_name, ttf_stem};
use super::{FontConfig, FontId};

/// 系统回退候选字体文件名，按固定顺序查找。
const SYSTEM_FONT_FILES: [&str; 3] = ["simsun.ttc", "msyh.ttc", "Deng.ttf"];

/// 字体发现结果，作为 [`super::FontRegistry`] 的构造输入。
pub(crate) struct Discovery {
    /// 已加载字体面（本地字体在前，系统回退字体在后）。
    pub(crate) faces: Vec<FontFace>,
    /// 本地字体显示名 → 字体标识。
    pub(crate) names: HashMap<String, FontId>,
    /// 系统回退字体显示名/别名 → 字体标识。
    pub(crate) system_names: HashMap<String, FontId>,
    /// 可选字体标识（配置顺序，缺失项跳过）。
    pub(crate) optional_ids: Vec<FontId>,
    /// 可选字体显示名（与配置项一一对应，缺失项为空串）。
    pub(crate) optional_names: Vec<String>,
    /// `default` 键对应字体标识。
    pub(crate) default_id: Option<FontId>,
    /// 任意回退字体标识（本地字体文件名字典序首个）。
    pub(crate) any_id: Option<FontId>,
}

/// 执行字体发现。
///
/// 形参 `config`：字体配置（目录、默认/可选文件名与系统字体目录）。
pub(crate) fn discover(config: &FontConfig) -> Discovery {
    let mut faces = Vec::new();
    let mut names = HashMap::new();
    let mut stems = HashMap::new();
    {
        let _perf = ol_core::perf::scope("font.discover.local");
        scan_local_fonts(config, &mut faces, &mut names, &mut stems);
    }

    let local_count = faces.len();
    let any_id = faces.first().map(|face| face.id);
    let default_id = resolve_default(config, &faces[..local_count]);
    let (optional_names, optional_ids) = resolve_optional(config, &stems, &faces[..local_count]);

    let mut system_names = HashMap::new();
    // 任意本地字体都先于系统回退命中，只有本地字体为空时系统回退才可能生效；
    // 按需加载可避免常驻数十 MB 的系统字体字节。
    if local_count == 0 {
        let _perf = ol_core::perf::scope("font.discover.system");
        scan_system_fonts(config, &mut faces, &mut system_names);
    }

    Discovery {
        faces,
        names,
        system_names,
        optional_ids,
        optional_names,
        default_id,
        any_id,
    }
}

/// 扫描本地字体目录，注册显示名、文件名去后缀映射与字体面。
///
/// 形参 `config`：字体配置；`faces`：字体面输出（按文件名字典序追加）；
/// `names`：显示名 → 字体标识输出；`stems`：文件名去后缀 → 字体标识输出。
fn scan_local_fonts(
    config: &FontConfig,
    faces: &mut Vec<FontFace>,
    names: &mut HashMap<String, FontId>,
    stems: &mut HashMap<String, FontId>,
) {
    debug!(fonts_dir = %config.fonts_dir.display(), "扫描本地字体目录");
    let entries = match fs::read_dir(&config.fonts_dir) {
        Ok(entries) => entries,
        Err(error) => {
            if error.kind() == ErrorKind::NotFound {
                // 字体目录尚未创建是合法配置（无本地字体），不算异常。
                debug!(fonts_dir = %config.fonts_dir.display(), "字体目录不存在");
            } else {
                warn!(
                    fonts_dir = %config.fonts_dir.display(),
                    %error,
                    "读取字体目录失败"
                );
            }
            return;
        }
    };

    let mut files: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_file() {
                return None;
            }
            let file_name = path.file_name()?.to_string_lossy().into_owned();
            Some((file_name, path))
        })
        .collect();
    // 源遍历 HashMap 顺序不定；这里按文件名字典序固定「任意回退」与重名取舍。
    files.sort_by(|left, right| left.0.cmp(&right.0));

    for (file_name, path) in files {
        if !is_ttf_file_name(&file_name) {
            continue;
        }
        let data = match fs::read(&path) {
            Ok(data) => data,
            Err(error) => {
                warn!(font = %path.display(), %error, "读取字体文件失败");
                continue;
            }
        };
        let id = FontId(faces.len() as u32);
        match FontFace::from_shared(id, &path, 0, Arc::new(data)) {
            Ok(face) => {
                // 同一文件名去后缀（Windows 文件系统不允许仅大小写不同的重名）取首个。
                stems.entry(ttf_stem(&file_name).to_owned()).or_insert(id);
                // 显示名重复时取文件名字典序首个，保证注册结果确定。
                names.entry(face.display_name.clone()).or_insert(id);
                faces.push(face);
            }
            Err(error) => {
                warn!(font = %path.display(), %error, "跳过无法解析的字体文件");
            }
        }
    }
}

/// 解析 `fonts_default`：仅当配置值以 `.ttf` 结尾且命中已加载文件时注册 default。
///
/// 形参 `config`：字体配置；`local`：已加载的本地字体面（不含系统回退字体）。
fn resolve_default(config: &FontConfig, local: &[FontFace]) -> Option<FontId> {
    if !is_ttf_file_name(&config.fonts_default) {
        return None;
    }
    local
        .iter()
        .find(|face| {
            face.path
                .file_name()
                .map(|name| {
                    name.to_string_lossy()
                        .eq_ignore_ascii_case(&config.fonts_default)
                })
                .unwrap_or(false)
        })
        .map(|face| face.id)
}

/// 解析 `fonts_optional`：逗号（含全角逗号）分隔的文件名 → 显示名列表与可加载标识。
///
/// 与配置项一一对应保留空位：非 TTF、缺失或解析失败的字体显示名为空串且不产生字体标识；
/// 源在文件名映射中按精确大小写查找，这里保持一致。
///
/// 形参 `config`：字体配置；`stems`：文件名去后缀 → 字体标识；
/// `local`：已加载的本地字体面（`FontId` 即其下标）。
fn resolve_optional(
    config: &FontConfig,
    stems: &HashMap<String, FontId>,
    local: &[FontFace],
) -> (Vec<String>, Vec<FontId>) {
    if java_is_blank(&config.fonts_optional) {
        return (Vec::new(), Vec::new());
    }
    let normalized = config.fonts_optional.replace('，', ",");
    let mut segments: Vec<&str> = normalized.split(',').collect();
    // Java String.split 默认丢弃末尾空串；首部与中间的缺失项仍保留空位。
    while segments.last().is_some_and(|segment| segment.is_empty()) {
        segments.pop();
    }
    let mut names = Vec::new();
    let mut ids = Vec::new();
    for segment in segments {
        if !is_ttf_file_name(segment) {
            names.push(String::new());
            continue;
        }
        match stems.get(ttf_stem(segment)) {
            Some(id) => {
                names.push(
                    local
                        .get(id.0 as usize)
                        .map(|face| face.display_name.clone())
                        .unwrap_or_default(),
                );
                ids.push(*id);
            }
            None => names.push(String::new()),
        }
    }
    (names, ids)
}

/// 扫描系统字体目录，加载内置中文字体并以全部名称别名注册。
///
/// 形参 `config`：字体配置；`faces`：字体面输出（系统回退字体追加在本地字体之后）；
/// `system_names`：显示名/别名 → 字体标识输出。
fn scan_system_fonts(
    config: &FontConfig,
    faces: &mut Vec<FontFace>,
    system_names: &mut HashMap<String, FontId>,
) {
    let mut loaded = HashSet::new();
    for dir in &config.system_font_dirs {
        for file_name in SYSTEM_FONT_FILES {
            let key = file_name.to_ascii_lowercase();
            if loaded.contains(&key) {
                continue;
            }
            let path = dir.join(file_name);
            if !path.is_file() {
                continue;
            }
            let data = match fs::read(&path) {
                Ok(data) => data,
                Err(error) => {
                    warn!(font = %path.display(), %error, "读取系统字体失败");
                    continue;
                }
            };
            let id = FontId(faces.len() as u32);
            match FontFace::from_shared(id, &path, 0, Arc::new(data)) {
                Ok(face) => {
                    debug!(font = %path.display(), "加载系统回退字体");
                    for alias in face.name_aliases() {
                        system_names.entry(alias.clone()).or_insert(id);
                    }
                    system_names.entry(face.display_name.clone()).or_insert(id);
                    loaded.insert(key);
                    faces.push(face);
                }
                Err(error) => {
                    warn!(font = %path.display(), %error, "跳过无法解析的系统字体");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crate::fonts::test_support::{TempDir, copy_font, windows_font};
    use crate::fonts::{FontRegistry, test_support};

    #[test]
    fn should_scan_ttf_and_map_display_names() {
        let (Some(arial), Some(consola)) = (windows_font("arial.ttf"), windows_font("consola.ttf"))
        else {
            eprintln!(
                "SKIP should_scan_ttf_and_map_display_names: 缺少 C:\\Windows\\Fonts\\arial.ttf 或 consola.ttf"
            );
            return;
        };
        let dir = TempDir::new("scan");
        copy_font(&arial, &dir.path().join("local-a.ttf"));
        copy_font(&consola, &dir.path().join("local-b.ttf"));
        fs::write(dir.path().join("notes.txt"), "not a font").expect("写入非 TTF");
        fs::write(dir.path().join("broken.ttf"), "not a font").expect("写入坏字体");

        let mut config = test_support::config(dir.path());
        config.fonts_default = String::from("LOCAL-B.TTF");
        config.fonts_optional =
            String::from("local-a.ttf，missing.ttf,local-b.ttf,broken.ttf,notes.txt,");
        let registry = FontRegistry::discover(&config);

        let a = registry.resolve("Arial").expect("Arial 名称映射");
        let b = registry.resolve("Consolas").expect("Consolas 名称映射");
        assert_ne!(a, b);
        assert_eq!(registry.face(a).display_name, "Arial");
        assert_eq!(registry.face(b).display_name, "Consolas");
        assert_eq!(
            registry.face(a).path.file_name().and_then(|n| n.to_str()),
            Some("local-a.ttf")
        );
        // default 是文件名，大小写不敏感；解析 default 键命中配置的默认字体。
        assert_eq!(registry.resolve("default"), Some(b));
        assert_eq!(registry.optional_ids(), &[a, b]);
        let names: Vec<&str> = registry
            .optional_names()
            .iter()
            .map(String::as_str)
            .collect();
        assert_eq!(names, ["Arial", "", "Consolas", "", ""]);
    }

    #[test]
    fn should_fallback_name_default_any_in_order() {
        let (Some(arial), Some(consola)) = (windows_font("arial.ttf"), windows_font("consola.ttf"))
        else {
            eprintln!(
                "SKIP should_fallback_name_default_any_in_order: 缺少 C:\\Windows\\Fonts\\arial.ttf 或 consola.ttf"
            );
            return;
        };
        let dir = TempDir::new("fallback");
        // 文件名与字体显示名故意错位，验证「任意回退」按文件名字典序而非显示名。
        copy_font(&arial, &dir.path().join("b-font.ttf"));
        copy_font(&consola, &dir.path().join("a-font.ttf"));

        let mut config = test_support::config(dir.path());
        config.fonts_default = String::from("b-font.ttf");
        let registry = FontRegistry::discover(&config);
        let consolas = registry.resolve("Consolas").expect("原名命中 Consolas");
        let arial_id = registry.resolve("Arial").expect("原名命中 Arial");
        assert_eq!(
            registry
                .face(consolas)
                .path
                .file_name()
                .and_then(|n| n.to_str()),
            Some("a-font.ttf")
        );
        assert_eq!(
            registry
                .face(arial_id)
                .path
                .file_name()
                .and_then(|n| n.to_str()),
            Some("b-font.ttf")
        );
        assert_eq!(registry.resolve("未知字体"), Some(arial_id));

        let mut no_default = test_support::config(dir.path());
        no_default.fonts_default = String::from("missing.ttf");
        let registry = FontRegistry::discover(&no_default);
        let any = registry.resolve("未知字体").expect("任意本地字体回退");
        assert_eq!(registry.face(any).display_name, "Consolas");

        let empty = TempDir::new("empty");
        let registry = FontRegistry::discover(&test_support::config(empty.path()));
        assert_eq!(registry.resolve("未知字体"), None);
        assert_eq!(registry.resolve("Arial"), None);
    }

    #[test]
    fn should_use_system_fallback_only_when_local_empty() {
        let Some(simsun) = windows_font("simsun.ttc") else {
            eprintln!(
                "SKIP should_use_system_fallback_only_when_local_empty: 缺少 C:\\Windows\\Fonts\\simsun.ttc"
            );
            return;
        };
        let system_dir = simsun.parent().expect("系统字体目录").to_path_buf();
        let empty = TempDir::new("system-empty");
        let mut config = test_support::config(empty.path());
        config.system_font_dirs = vec![system_dir.clone()];
        let registry = FontRegistry::discover(&config);

        let id = registry.resolve("宋体").expect("系统宋体回退");
        assert_eq!(registry.face(id).path, simsun);
        assert_eq!(registry.face(id).face_index, 0);
        assert_eq!(registry.resolve("SimSun"), Some(id));
        assert!(registry.measure(id, "中文", 10.0) > 0.0);
        assert_eq!(registry.resolve("不存在的字体"), None);

        // 本地存在任意字体时先命中「任意回退」，系统字体不再参与解析。
        let Some(arial) = windows_font("arial.ttf") else {
            return;
        };
        let local = TempDir::new("system-local");
        copy_font(&arial, &local.path().join("local.ttf"));
        let mut config = test_support::config(local.path());
        config.system_font_dirs = vec![system_dir];
        let registry = FontRegistry::discover(&config);
        let id = registry.resolve("宋体").expect("本地任意字体");
        assert_eq!(registry.face(id).display_name, "Arial");
    }

    #[test]
    fn should_not_panic_on_truncated_font() {
        let Some(arial) = windows_font("arial.ttf") else {
            eprintln!(
                "SKIP should_not_panic_on_truncated_font: 缺少 C:\\Windows\\Fonts\\arial.ttf"
            );
            return;
        };
        let bytes = fs::read(&arial).expect("读取 Arial");
        let dir = TempDir::new("truncated-registry");
        copy_font(&arial, &dir.path().join("good.ttf"));
        fs::write(dir.path().join("truncated.ttf"), &bytes[..bytes.len() / 2])
            .expect("写入截断字体");

        let mut config = test_support::config(dir.path());
        config.fonts_default = String::from("truncated.ttf");
        config.fonts_optional = String::from("truncated.ttf");
        let registry = FontRegistry::discover(&config);

        assert!(registry.resolve("Arial").is_some());
        assert!(registry.optional_ids().is_empty());
        assert_eq!(registry.optional_names().len(), 1);
        assert!(registry.optional_names()[0].is_empty());
        let any = registry.resolve("未知字体").expect("任意回退仍可用");
        assert_eq!(
            registry.face(any).path.file_name().and_then(|n| n.to_str()),
            Some("good.ttf")
        );
        assert!(registry.measure(any, "Hello", 10.0) > 0.0);
    }
}
