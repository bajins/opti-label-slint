//! 字体发现与 hmtx 度量。
//!
//! 负责扫描 `fonts_dir` 下的 TTF、建立「显示名 → 字体」注册表、解析 `fonts_default` /
//! `fonts_optional`、加载 TTC face，并按 `Σ advance / units_per_em * font_size` 计算文本宽度
//! （对应源项目 `Graphics.getFontMetrics().stringWidth` 的线性度量，不含 kerning）。
//! 实现见后续任务。
