//! 设计器控件工具箱：19 种控件的分类词汇、中文类型名与新建默认值。
//!
//! 核心逻辑：对齐源控件库条目顺序与 `TplDesignerPane.applyTypeDefaults`——通用几何为
//! 纸张左上 5mm、30×10mm，再按类型覆盖尺寸、描边、码制、文本内容与扩展属性袋。
//! text 控件内容遵循引擎契约 `"<div>" + 净文本 + "</div>"`（5 字符前缀），
//! 仅 text 需要封装；varText/条码/二维码/图片等内容直接存净值。

use std::collections::BTreeMap;

use ol_core::print::model::PrintModel;

/// 控件库 19 种控件的 classify，顺序即界面展示顺序（源 `DesignerToolboxPane.ENTRIES`）。
pub const TOOLBOX_CLASSIFIES: [&str; 19] = [
    "text",
    "richtext",
    "line",
    "breakeLine",
    "arrow",
    "box",
    "checkbox",
    "barcode",
    "qrcode",
    "image",
    "table",
    "tablix",
    "list",
    "bandedlist",
    "container",
    "chart",
    "bullet",
    "sparkline",
    "tableofcontents",
];

/// text 控件 codeText 的 5 字符前缀：打印引擎按 `substring(5)` 剥离。
pub const TEXT_CONTENT_PREFIX: &str = "<div>";
/// text 控件 codeText 的闭合标签：引擎把 `</div>` 替换为换行，存储须成对闭合。
pub const TEXT_CONTENT_SUFFIX: &str = "</div>";
/// text 控件新建时的默认净文本。
const TEXT_DEFAULT_CONTENT: &str = "文本";
/// 新建 text 控件的默认字号。
const TEXT_DEFAULT_FONT_SIZE: f32 = 12.0;
/// 新建 text 控件的默认字体族。
const TEXT_DEFAULT_FONT_FAMILY: &str = "SimSun";
/// 线条/图形族默认描边色。
const DEFAULT_BORDER_COLOR: &str = "#000000";
/// 新建表格的表头高度（毫米），以字符串写入 `preValue` 供引擎分页。
const TABLE_DEFAULT_HEADER_HEIGHT: &str = "8";
/// 条码/二维码新建时的默认编码内容。
const CODE_DEFAULT_CONTENT: &str = "123456";

/// 工具箱新建控件的通用几何默认值（毫米）。
///
/// 默认值与源设计器一致：纸张左上 5mm 处、宽 30mm、高 10mm。后续任务可在保持
/// 默认值不变的前提下注入不同的落点/基准尺寸（如新建向导要求），类型专属覆盖
/// 仍在 [`create_default_model`] 内完成。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolboxDefaults {
    /// 组件左边距（毫米）。
    pub left: i32,
    /// 组件上边距（毫米）。
    pub top: i32,
    /// 组件基准宽度（毫米）。
    pub width: i32,
    /// 组件基准高度（毫米）。
    pub height: i32,
}

impl Default for ToolboxDefaults {
    fn default() -> Self {
        Self {
            left: 5,
            top: 5,
            width: 30,
            height: 10,
        }
    }
}

/// 创建工具箱控件的默认模型。
///
/// 先用 `defaults` 填充通用几何与控件名（中文类型名），再按 classify 覆盖类型默认值；
/// `isFix`/`needPrint` 等源实现未设置的字段保持模型默认值。
///
/// 形参 `classify`：控件分类（见 [`TOOLBOX_CLASSIFIES`]）；
/// 形参 `defaults`：通用几何默认值。
pub fn create_default_model(classify: &str, defaults: ToolboxDefaults) -> PrintModel {
    let mut model = PrintModel {
        classify: Some(classify.to_owned()),
        title: Some(type_name(classify).to_owned()),
        left: defaults.left,
        top: defaults.top,
        width: defaults.width,
        height: defaults.height,
        ..PrintModel::default()
    };
    match classify {
        "text" => {
            // title 仅是控件名，实际文本写入 codeText（引擎按 codeText 渲染）。
            model.font_size = TEXT_DEFAULT_FONT_SIZE;
            model.font_family = Some(TEXT_DEFAULT_FONT_FAMILY.to_owned());
            model.code_text = Some(wrap_text_content(TEXT_DEFAULT_CONTENT));
        }
        "line" => apply_stroke(&mut model, 1, Some("l")),
        "breakeLine" => apply_stroke(&mut model, 2, None),
        "arrow" => apply_stroke(&mut model, 1, Some("l-right")),
        "box" | "circleRectangle" | "circle" | "ellipse" | "triangle" | "diamond" => {
            model.width = 20;
            apply_stroke(&mut model, 20, None);
        }
        "barcode" => {
            model.code_text = Some(CODE_DEFAULT_CONTENT.to_owned());
            model.code_format = Some("CODE_128".to_owned());
        }
        "qrcode" => {
            model.code_text = Some(CODE_DEFAULT_CONTENT.to_owned());
            model.code_format = Some("QR_CODE".to_owned());
        }
        "table" => {
            model.width = 50;
            model.height = 30;
            model.border = true;
            // 表头高度默认 8mm，引擎分页按 preValue 切分表头/详情。
            model.pre_value = Some(TABLE_DEFAULT_HEADER_HEIGHT.to_owned());
            model.ext_props = empty_ext_props();
        }
        "checkbox" | "richtext" => {
            model.width = 20;
            model.height = 10;
            model.ext_props = empty_ext_props();
        }
        "tablix" | "list" | "bandedlist" | "container" | "chart" | "bullet" | "sparkline"
        | "tableofcontents" => {
            model.width = 40;
            model.height = 20;
            model.ext_props = empty_ext_props();
        }
        _ => {
            // 其余类型沿用通用几何与控件名默认值。
        }
    }
    model
}

/// classify → 中文类型名。
///
/// 未知分类原样返回，空分类返回空串（对齐源 `ComponentNodeFactory.typeName`）。
///
/// 形参 `classify`：组件分类。
pub fn type_name(classify: &str) -> &str {
    match classify {
        "text" => "文本",
        "varText" => "动态文本",
        "richtext" => "富文本",
        "checkbox" => "复选框",
        "line" => "线条",
        "breakeLine" => "波浪线",
        "arrow" => "箭头",
        "box" => "矩形",
        "circleRectangle" => "圆角矩形",
        "circle" => "圆形",
        "ellipse" => "椭圆",
        "triangle" => "三角",
        "diamond" => "菱形",
        "barcode" => "条形码",
        "qrcode" => "二维码",
        "image" => "图片",
        "table" => "表格",
        "tablix" => "矩表",
        "list" => "列表",
        "bandedlist" => "带状列表",
        "container" => "容器",
        "chart" => "图表",
        "bullet" => "数据条",
        "sparkline" => "迷你图",
        "tableofcontents" => "目录",
        "paper" => "纸张",
        other => other,
    }
}

/// 按引擎契约封装 text 控件内容：补 `<div>` 前缀与 `</div>` 闭合标签。
///
/// 已含前缀或闭合标签时保持幂等；null 由调用方归一为空串，空内容得到
/// `"<div></div>"`（与源 `TplDesignerPane.wrapTextContent` 逐字一致）。
///
/// 形参 `content`：净文本内容。
pub fn wrap_text_content(content: &str) -> String {
    let mut safe = content.to_owned();
    if !safe.starts_with(TEXT_CONTENT_PREFIX) {
        safe.insert_str(0, TEXT_CONTENT_PREFIX);
    }
    if !safe.ends_with(TEXT_CONTENT_SUFFIX) {
        safe.push_str(TEXT_CONTENT_SUFFIX);
    }
    safe
}

/// 启用组件描边并设置线宽与可选码制。
///
/// 形参 `model`：待写入的组件模型；
/// 形参 `height`：组件高度（毫米）；
/// 形参 `code_format`：可选码制/方向词汇。
fn apply_stroke(model: &mut PrintModel, height: i32, code_format: Option<&str>) {
    model.height = height;
    if let Some(format) = code_format {
        model.code_format = Some(format.to_owned());
    }
    model.border = true;
    model.border_color = Some(DEFAULT_BORDER_COLOR.to_owned());
    model.border_width = 1;
}

/// 初始化空的报表类扩展属性袋（克隆安全：不复用既有映射引用）。
fn empty_ext_props() -> Option<BTreeMap<String, String>> {
    Some(BTreeMap::new())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{
        TOOLBOX_CLASSIFIES, ToolboxDefaults, create_default_model, type_name, wrap_text_content,
    };

    /// 单个控件类型的期望默认值。
    struct ExpectedDefaults {
        /// 期望宽高（毫米）。
        size: (i32, i32),
        /// 是否默认启用边框。
        border: bool,
        /// 期望码制/方向。
        code_format: Option<&'static str>,
        /// 期望编码内容。
        code_text: Option<&'static str>,
        /// 期望 `preValue`。
        pre_value: Option<&'static str>,
        /// 是否初始化扩展属性袋。
        ext_props: bool,
    }

    /// 返回 19 种控件在源实现中的类型默认值。
    ///
    /// 形参 `classify`：控件分类。
    fn expected_defaults(classify: &str) -> ExpectedDefaults {
        match classify {
            "text" => ExpectedDefaults {
                size: (30, 10),
                border: false,
                code_format: None,
                code_text: Some("<div>文本</div>"),
                pre_value: None,
                ext_props: false,
            },
            "richtext" | "checkbox" => ExpectedDefaults {
                size: (20, 10),
                border: false,
                code_format: None,
                code_text: None,
                pre_value: None,
                ext_props: true,
            },
            "line" => ExpectedDefaults {
                size: (30, 1),
                border: true,
                code_format: Some("l"),
                code_text: None,
                pre_value: None,
                ext_props: false,
            },
            "breakeLine" => ExpectedDefaults {
                size: (30, 2),
                border: true,
                code_format: None,
                code_text: None,
                pre_value: None,
                ext_props: false,
            },
            "arrow" => ExpectedDefaults {
                size: (30, 1),
                border: true,
                code_format: Some("l-right"),
                code_text: None,
                pre_value: None,
                ext_props: false,
            },
            "box" => ExpectedDefaults {
                size: (20, 20),
                border: true,
                code_format: None,
                code_text: None,
                pre_value: None,
                ext_props: false,
            },
            "barcode" => ExpectedDefaults {
                size: (30, 10),
                border: false,
                code_format: Some("CODE_128"),
                code_text: Some("123456"),
                pre_value: None,
                ext_props: false,
            },
            "qrcode" => ExpectedDefaults {
                size: (30, 10),
                border: false,
                code_format: Some("QR_CODE"),
                code_text: Some("123456"),
                pre_value: None,
                ext_props: false,
            },
            "image" => ExpectedDefaults {
                size: (30, 10),
                border: false,
                code_format: None,
                code_text: None,
                pre_value: None,
                ext_props: false,
            },
            "table" => ExpectedDefaults {
                size: (50, 30),
                border: true,
                code_format: None,
                code_text: None,
                pre_value: Some("8"),
                ext_props: true,
            },
            "tablix" | "list" | "bandedlist" | "container" | "chart" | "bullet" | "sparkline"
            | "tableofcontents" => ExpectedDefaults {
                size: (40, 20),
                border: false,
                code_format: None,
                code_text: None,
                pre_value: None,
                ext_props: true,
            },
            other => panic!("未定义期望默认值的控件：{other}"),
        }
    }

    #[test]
    fn should_apply_source_defaults_for_all_19_toolbox_controls() {
        let defaults = ToolboxDefaults::default();
        assert_eq!(TOOLBOX_CLASSIFIES.len(), 19);
        for classify in TOOLBOX_CLASSIFIES {
            let model = create_default_model(classify, defaults);
            let expected = expected_defaults(classify);
            assert_eq!(model.classify.as_deref(), Some(classify));
            assert_eq!(
                model.title.as_deref(),
                Some(type_name(classify)),
                "{classify}"
            );
            assert_eq!((model.left, model.top), (5, 5), "{classify}");
            assert_eq!((model.width, model.height), expected.size, "{classify}");
            assert_eq!(model.border, expected.border, "{classify}");
            assert_eq!(
                model.code_format.as_deref(),
                expected.code_format,
                "{classify}"
            );
            assert_eq!(model.code_text.as_deref(), expected.code_text, "{classify}");
            assert_eq!(model.pre_value.as_deref(), expected.pre_value, "{classify}");
            assert_eq!(model.ext_props.is_some(), expected.ext_props, "{classify}");
            if expected.ext_props {
                assert!(
                    model
                        .ext_props
                        .as_ref()
                        .is_some_and(|props| props == &BTreeMap::new()),
                    "{classify} 的扩展属性袋应为空"
                );
            }
            // 源实现未设置可打印/固定标记与层级：保持模型默认值。
            assert_eq!(model.is_fix, 0, "{classify}");
            assert_eq!(model.need_print, None, "{classify}");
            assert_eq!((model.rotate, model.z_index), (0, 0), "{classify}");
        }
    }

    #[test]
    fn should_apply_text_content_and_font_defaults() {
        let model = create_default_model("text", ToolboxDefaults::default());
        assert_eq!(model.font_size, 12.0);
        assert_eq!(model.font_family.as_deref(), Some("SimSun"));
        assert_eq!(model.code_text.as_deref(), Some("<div>文本</div>"));
        assert_eq!(model.title.as_deref(), Some("文本"));
    }

    #[test]
    fn should_apply_stroke_defaults_for_line_wave_and_arrow() {
        for (classify, height, code_format) in [
            ("line", 1, Some("l")),
            ("breakeLine", 2, None),
            ("arrow", 1, Some("l-right")),
        ] {
            let model = create_default_model(classify, ToolboxDefaults::default());
            assert_eq!(model.height, height, "{classify}");
            assert_eq!(model.code_format.as_deref(), code_format, "{classify}");
            assert!(model.border, "{classify}");
            assert_eq!(model.border_color.as_deref(), Some("#000000"), "{classify}");
            assert_eq!(model.border_width, 1, "{classify}");
        }
        // 表格启用边框但不改描边色/线宽（源实现只设置 border=true）。
        let table = create_default_model("table", ToolboxDefaults::default());
        assert!(table.border);
        assert_eq!(table.border_color, None);
        assert_eq!(table.border_width, 0);
    }

    #[test]
    fn should_apply_shape_defaults_for_all_six_shape_classifies() {
        for classify in [
            "box",
            "circleRectangle",
            "circle",
            "ellipse",
            "triangle",
            "diamond",
        ] {
            let model = create_default_model(classify, ToolboxDefaults::default());
            assert_eq!((model.width, model.height), (20, 20), "{classify}");
            assert!(model.border, "{classify}");
            assert_eq!(model.border_color.as_deref(), Some("#000000"), "{classify}");
            assert_eq!(model.border_width, 1, "{classify}");
            assert_eq!(
                model.title.as_deref(),
                Some(type_name(classify)),
                "{classify}"
            );
        }
    }

    #[test]
    fn should_apply_table_header_height_and_empty_extension_props() {
        let model = create_default_model("table", ToolboxDefaults::default());
        assert_eq!((model.width, model.height), (50, 30));
        assert_eq!(model.pre_value.as_deref(), Some("8"));
        assert_eq!(model.ext_props, Some(BTreeMap::new()));
    }

    #[test]
    fn should_apply_custom_toolbox_geometry_before_type_overrides() {
        let defaults = ToolboxDefaults {
            left: 12,
            top: 7,
            width: 40,
            height: 25,
        };
        let image = create_default_model("image", defaults);
        assert_eq!(
            (image.left, image.top, image.width, image.height),
            (12, 7, 40, 25)
        );
        let line = create_default_model("line", defaults);
        assert_eq!((line.left, line.top), (12, 7));
        assert_eq!((line.width, line.height), (40, 1));
        let table = create_default_model("table", defaults);
        assert_eq!((table.width, table.height), (50, 30));
    }

    #[test]
    fn should_map_type_names_like_source() {
        let cases = [
            ("text", "文本"),
            ("varText", "动态文本"),
            ("richtext", "富文本"),
            ("line", "线条"),
            ("breakeLine", "波浪线"),
            ("arrow", "箭头"),
            ("box", "矩形"),
            ("circleRectangle", "圆角矩形"),
            ("qrcode", "二维码"),
            ("table", "表格"),
            ("tableofcontents", "目录"),
            ("paper", "纸张"),
            ("custom", "custom"),
            ("", ""),
        ];
        for (classify, expected) in cases {
            assert_eq!(type_name(classify), expected, "{classify}");
        }
    }

    #[test]
    fn should_wrap_text_content_with_5_char_div_prefix_idempotently() {
        let cases = [
            ("文本", "<div>文本</div>"),
            ("", "<div></div>"),
            ("abcde", "<div>abcde</div>"),
            ("<div>标题</div>", "<div>标题</div>"),
            ("<div></div>", "<div></div>"),
            ("<div>标题", "<div>标题</div>"),
            ("标题</div>", "<div>标题</div>"),
            ("<div>", "<div></div>"),
        ];
        for (content, expected) in cases {
            assert_eq!(wrap_text_content(content), expected, "{content:?}");
        }
    }
}
