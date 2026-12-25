//! 组件绘制项与数据绑定的 Golden/语义测试。
//!
//! 覆盖每种组件在两种坐标模式下的 `DrawItem`（坐标、颜色、线宽、虚线、条码文字段），
//! 并移植源 `PrintPanelGraphicsRendererTest` 的 needPrint 整组跳过、varText 替换、
//! fontVAlign 与表格边框断言；同时锁定 Task 9 的强制装配：含组件模板下两种模式的
//! `PagePlan.items` 非空、多页逐页归属正确、LegacyPdf `fixed_overlays` 落在第 1 页。
//!
//! Golden 为 Rust 自建基线：数值按源公式推导并以 2 位小数（坐标/宽度）与精确颜色串比较，
//! 避免单精度末位噪声；像素/字形内容由 Task 10/11 的光栅/PDF Golden 承接。

use ol_core::print::context::PdfPrintContext;
use ol_core::print::data::PrintData;
use ol_core::print::model::{PrintAttribute, PrintModel, PrintPanel};
use ol_print::fonts::{FontConfig, FontRegistry};
use ol_print::render::{
    DrawItem, LabelEmitMode, RenderInput, build_legacy_layout, build_plan_graphics,
    build_plan_legacy, color_from_str, group_graphics, paginate_graphics, to_points,
};
use serde_json::{Value, json};

/// 构造固定 100×100mm、单行单列、零边距、缩放 1 的打印属性。
fn attribute() -> PrintAttribute {
    PrintAttribute {
        print_paper_width: Some(100.0),
        print_paper_height: Some(100.0),
        print_left_margin: Some(0),
        print_top_margin: Some(0),
        print_paper_row_num: Some(1),
        print_paper_col_num: Some(1),
        print_paper_row_margin: Some(0),
        print_paper_col_margin: Some(0),
        print_orientation: Some("0".to_owned()),
        ..PrintAttribute::default()
    }
}

/// 构造 100×100mm 面板。
///
/// 形参 `models`：组件列表。
fn panel(models: Vec<PrintModel>) -> PrintPanel {
    PrintPanel {
        paper_width: 100.0,
        paper_height: 100.0,
        paper_scale: 1,
        model_list: Some(models),
        model_parameter_list: Some(Vec::new()),
        print_attribute: Some(attribute()),
        ..PrintPanel::default()
    }
}

/// 构造组件模型（坐标/尺寸单位 mm）。
///
/// 形参 `classify`：组件类型；`left`/`top`/`width`/`height`：模板几何。
fn model(classify: &str, left: i32, top: i32, width: i32, height: i32) -> PrintModel {
    PrintModel {
        classify: Some(classify.to_owned()),
        left,
        top,
        width,
        height,
        ..PrintModel::default()
    }
}

/// 把边框打开并设置线宽/颜色/实线。
///
/// 形参 `model`：组件模型；`width`：边框宽度（模板像素）。
fn bordered(mut model: PrintModel, width: i32) -> PrintModel {
    model.border = true;
    model.border_width = width;
    model.border_color = Some("#000000".to_owned());
    model.border_line_solid = true;
    model
}

/// 构造保持键序的数据行。
///
/// 形参 `entries`：按键顺序给出的键值对。
fn data(entries: Vec<(&str, Value)>) -> PrintData {
    let mut map = PrintData::new();
    for (key, value) in entries {
        map.insert(key.to_owned(), value);
    }
    map
}

/// 构造含表格行的数据行。
///
/// 形参 `rows`：表格行数。
fn table_data(rows: usize) -> PrintData {
    let rows: Vec<Value> = (0..rows)
        .map(|index| json!({ "col1": format!("v{index}") }))
        .collect();
    data(vec![
        ("name", json!("标签")),
        ("printTableDatas", Value::Array(rows)),
    ])
}

/// 空字体注册表：Golden 不依赖本机字体文件。
fn empty_fonts() -> FontRegistry {
    FontRegistry::discover(&FontConfig {
        fonts_dir: std::env::temp_dir().join("ol-print-render-ops-no-fonts"),
        fonts_default: String::new(),
        fonts_optional: String::new(),
        use_ttf: true,
        system_font_dirs: Vec::new(),
    })
}

/// 默认渲染上下文。
fn context() -> PdfPrintContext {
    PdfPrintContext::create_default()
}

/// 构造渲染输入。
///
/// 形参 `panel`：模板；`datas`：数据行；`ctx`：打印上下文。
fn render_input<'a>(
    panel: &'a PrintPanel,
    datas: &'a [PrintData],
    ctx: &'a PdfPrintContext,
) -> RenderInput<'a> {
    RenderInput {
        panel,
        datas,
        ctx,
        page_width_mm: 100.0,
        page_height_mm: 100.0,
    }
}

/// 两位小数坐标口径（吸收单精度末位噪声）。
///
/// 形参 `value`：原始单精度值。
fn round2(value: f32) -> f64 {
    (f64::from(value) * 100.0).round() / 100.0
}

/// 颜色序列化为 `rrggbbaa` 小写十六进制。
///
/// 形参 `color`：RGBA 颜色。
fn color_hex(color: &[u8; 4]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}",
        color[0], color[1], color[2], color[3]
    )
}

/// 矩形 JSON。
///
/// 形参 `rect`：绘制矩形。
fn rect_json(rect: &ol_print::render::RectPt) -> Value {
    json!({
        "x": round2(rect.x),
        "y": round2(rect.y),
        "w": round2(rect.w),
        "h": round2(rect.h),
    })
}

/// 描边 JSON（线宽、颜色、虚线）。
///
/// 形参 `stroke`：描边样式。
fn stroke_json(stroke: &ol_print::render::StrokeStyle) -> Value {
    json!({
        "width": round2(stroke.width),
        "color": color_hex(&stroke.color),
        "dash": stroke
            .dash
            .as_ref()
            .map(|dash| dash.iter().map(|value| round2(*value)).collect::<Vec<_>>()),
    })
}

/// 文本排版 JSON（行文本、行位置、glyph 数）。
///
/// 形参 `layout`：排版结果。
fn layout_json(layout: &ol_print::text::TextLayout) -> Value {
    json!({
        "font_size": round2(layout.font_size),
        "lines": layout
            .lines
            .iter()
            .map(|line| json!({
                "text": line.text,
                "x": round2(line.x),
                "y": round2(line.y),
                "width": round2(line.width),
                "glyphs": line.glyphs.len(),
            }))
            .collect::<Vec<_>>(),
    })
}

/// 绘制项 JSON（测试口径，不进入库 API）。
///
/// 形参 `item`：绘制项。
fn item_json(item: &DrawItem) -> Value {
    match item {
        DrawItem::Rect {
            rect,
            fill,
            stroke,
            radius,
        } => json!({
            "kind": "rect",
            "rect": rect_json(rect),
            "fill": fill.as_ref().map(color_hex),
            "stroke": stroke.as_ref().map(stroke_json),
            "radius": round2(*radius),
        }),
        DrawItem::Line { from, to, stroke } => json!({
            "kind": "line",
            "from": [round2(from.0), round2(from.1)],
            "to": [round2(to.0), round2(to.1)],
            "stroke": stroke_json(stroke),
        }),
        DrawItem::Path {
            commands,
            fill,
            stroke,
        } => json!({
            "kind": "path",
            "commands": commands
                .iter()
                .map(|command| match command {
                    ol_print::render::PathCommand::MoveTo(x, y) => {
                        format!("M {} {}", round2(*x), round2(*y))
                    }
                    ol_print::render::PathCommand::LineTo(x, y) => {
                        format!("L {} {}", round2(*x), round2(*y))
                    }
                    ol_print::render::PathCommand::CubicTo(x1, y1, x2, y2, x, y) => format!(
                        "C {} {} {} {} {} {}",
                        round2(*x1),
                        round2(*y1),
                        round2(*x2),
                        round2(*y2),
                        round2(*x),
                        round2(*y)
                    ),
                })
                .collect::<Vec<_>>(),
            "fill": fill.as_ref().map(color_hex),
            "stroke": stroke.as_ref().map(stroke_json),
        }),
        DrawItem::Text { layout, color } => json!({
            "kind": "text",
            "layout": layout_json(layout),
            "color": color_hex(color),
        }),
        DrawItem::Image { rect, image } => json!({
            "kind": "image",
            "rect": rect_json(rect),
            "image": { "width": image.width(), "height": image.height() },
        }),
        DrawItem::Barcode { rect, image, text } => json!({
            "kind": "barcode",
            "rect": rect_json(rect),
            "image": { "width": image.width(), "height": image.height() },
            "text": text.iter().map(layout_json).collect::<Vec<_>>(),
        }),
        DrawItem::TableBorder {
            rect,
            border_type,
            stroke,
        } => json!({
            "kind": "table_border",
            "rect": rect_json(rect),
            "border_type": format!("{border_type:?}"),
            "stroke": stroke_json(stroke),
        }),
    }
}

/// 页绘制项 JSON 列表。
///
/// 形参 `items`：该页绘制项。
fn items_json(items: &[DrawItem]) -> Vec<Value> {
    items.iter().map(item_json).collect()
}

/// 收集指定类型的文本行文本。
///
/// 形参 `items`：绘制项；返回所有 Text 布局的行文本。
fn text_lines(items: &[DrawItem]) -> Vec<String> {
    items
        .iter()
        .filter_map(|item| match item {
            DrawItem::Text { layout, .. } => Some(
                layout
                    .lines
                    .iter()
                    .map(|line| line.text.clone())
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        })
        .flatten()
        .collect()
}

/// 1×1 透明像素 PNG 的 Base64（8×8 尺寸，含红/绿/蓝像素便于断言解码成功）。
fn sample_png_base64() -> String {
    let mut image = image::RgbaImage::from_pixel(8, 8, image::Rgba([255, 255, 255, 255]));
    image.put_pixel(0, 0, image::Rgba([255, 0, 0, 255]));
    image.put_pixel(1, 0, image::Rgba([0, 255, 0, 255]));
    image.put_pixel(2, 0, image::Rgba([0, 0, 255, 255]));
    let mut bytes = std::io::Cursor::new(Vec::new());
    image
        .write_to(&mut bytes, image::ImageFormat::Png)
        .expect("测试 PNG 应编码成功");
    ol_core::crypto::b64_encode(bytes.get_ref())
}

#[test]
fn should_parse_colors_like_source() {
    // 空/null/normal 与长度非 4/7 的值均为黑；4 位按 #RGB 展开；7 位按 #RRGGBB。
    assert_eq!(color_from_str(""), Some([0, 0, 0, 255]));
    assert_eq!(color_from_str("null"), Some([0, 0, 0, 255]));
    assert_eq!(color_from_str("normal"), Some([0, 0, 0, 255]));
    assert_eq!(color_from_str("#FFF"), Some([255, 255, 255, 255]));
    assert_eq!(color_from_str("#aBc"), Some([0xAA, 0xBB, 0xCC, 255]));
    assert_eq!(color_from_str("#123456"), Some([0x12, 0x34, 0x56, 255]));
    // 源只按长度分支且从第 2 个字符起解析，不校验前缀。
    assert_eq!(color_from_str("1234567"), Some([0x23, 0x45, 0x67, 255]));
    // 9 位 #AARRGGBB 源不支持，按长度兜底黑（源 Color 无 alpha 通道）。
    assert_eq!(color_from_str("#FF112233"), Some([0, 0, 0, 255]));
    // 非法十六进制在源抛 NumberFormatException，Rust 告警并按黑降级。
    assert_eq!(color_from_str("#GGGGGG"), Some([0, 0, 0, 255]));
    assert_eq!(color_from_str("#12G"), Some([0, 0, 0, 255]));
}

#[test]
fn should_emit_graphics_text_and_var_text_items() {
    let mut var_text = model("varText", 10, 10, 80, 20);
    var_text.code_text = Some("$P{name}".to_owned());
    var_text.font_size = 10.0;
    var_text.font_align = Some("center".to_owned());
    var_text.font_v_align = Some("center".to_owned());
    let mut text = model("text", 10, 40, 80, 20);
    text.code_text = Some("PAD12Hello&nbsp;x".to_owned());
    text.font_size = 10.0;
    let panel = panel(vec![var_text, text]);
    let datas = vec![data(vec![("name", json!("张三"))])];
    let ctx = context();
    let fonts = empty_fonts();
    let input = render_input(&panel, &datas, &ctx);
    let plan = build_plan_graphics(&input, &fonts).expect("Graphics plan 应成功");
    assert_eq!(plan.pages.len(), 1);
    let items = &plan.pages[0].items;
    assert_eq!(items.len(), 2);
    assert_eq!(
        item_json(&items[0]),
        json!({
            "kind": "text",
            "layout": {
                "font_size": 10.0,
                "lines": [{
                    "text": "张三",
                    "x": round2(to_points(10.0) + to_points(80.0) / 2.0),
                    "y": round2(to_points(10.0) + (to_points(20.0) - 10.0) / 2.0),
                    "width": 0.0,
                    "glyphs": 0,
                }],
            },
            "color": "000000ff",
        })
    );
    // text 截去 5 字符前缀并清理实体。
    assert_eq!(
        text_lines(items),
        vec!["张三".to_owned(), "Hello x".to_owned()]
    );
}

#[test]
fn should_emit_graphics_shapes_with_border_and_dash() {
    let mut line = bordered(model("line", 10, 10, 20, 10), 2);
    line.code_format = Some("l".to_owned());
    line.border_color = Some("#FF0000".to_owned());
    let box_model = bordered(model("box", 10, 20, 20, 10), 1);
    let mut round = bordered(model("circleRectangle", 40, 10, 10, 20), 1);
    round.background = Some("#00FF00".to_owned());
    let mut dashed = bordered(model("box", 40, 40, 20, 10), 2);
    dashed.border_line_solid = false;
    let panel = panel(vec![line, box_model, round, dashed]);
    let datas = vec![PrintData::new()];
    let ctx = context();
    let fonts = empty_fonts();
    let input = render_input(&panel, &datas, &ctx);
    let plan = build_plan_graphics(&input, &fonts).expect("Graphics plan 应成功");
    let items = &plan.pages[0].items;
    assert_eq!(items.len(), 4);
    assert_eq!(
        item_json(&items[0]),
        json!({
            "kind": "line",
            "from": [round2(to_points(10.0)), round2(to_points(15.0))],
            "to": [round2(to_points(30.0)), round2(to_points(15.0))],
            "stroke": {"width": 2.0, "color": "ff0000ff", "dash": null},
        })
    );
    assert_eq!(
        item_json(&items[1]),
        json!({
            "kind": "rect",
            "rect": {
                "x": round2(to_points(10.0)),
                "y": round2(to_points(20.0)),
                "w": round2(to_points(20.0)),
                "h": round2(to_points(10.0)),
            },
            "fill": null,
            "stroke": {"width": 1.0, "color": "000000ff", "dash": null},
            "radius": 0.0,
        })
    );
    // 圆角矩形：图形类组件的背景只作为填充色（不单独填充矩形）；半径 = 短边/10。
    assert_eq!(
        item_json(&items[2]),
        json!({
            "kind": "rect",
            "rect": {
                "x": round2(to_points(40.0)),
                "y": round2(to_points(10.0)),
                "w": round2(to_points(10.0)),
                "h": round2(to_points(20.0)),
            },
            "fill": "00ff00ff",
            "stroke": {"width": 1.0, "color": "000000ff", "dash": null},
            "radius": round2(to_points(10.0) / 10.0),
        })
    );

    // 虚线：border=2 时 dash=[4,4]（后端实现 phase 2）。
    let dashed_json = items_json(&plan.pages[0].items);
    let dashed_item = dashed_json
        .iter()
        .find(|item| {
            item["kind"] == "rect"
                && item["rect"]["x"] == round2(to_points(40.0))
                && item["rect"]["y"] == round2(to_points(40.0))
        })
        .expect("应存在虚线矩形");
    assert_eq!(
        dashed_item["stroke"],
        json!({"width": 2.0, "color": "000000ff", "dash": [4.0, 4.0]})
    );
}

#[test]
fn should_emit_circle_ellipse_wave_and_arrow_geometry() {
    let circle = bordered(model("circle", 70, 10, 20, 10), 1);
    let ellipse = bordered(model("ellipse", 10, 40, 20, 10), 1);
    let wave = bordered(model("breakeLine", 10, 60, 20, 10), 1);
    let mut arrow = bordered(model("arrow", 10, 80, 20, 10), 1);
    // 源 `split("-")` 取前两段，多余段忽略。
    arrow.code_format = Some("l-right-extra".to_owned());
    let panel = panel(vec![circle, ellipse, wave, arrow]);
    let datas = vec![PrintData::new()];
    let ctx = context();
    let fonts = empty_fonts();
    let input = render_input(&panel, &datas, &ctx);
    let plan = build_plan_graphics(&input, &fonts).expect("Graphics plan 应成功");
    let items = &plan.pages[0].items;
    // 圆形/椭圆各一条闭合贝塞尔路径；波浪线 N 段；箭头为“箭身线 + 箭头三角路径”。
    let paths: Vec<Value> = items
        .iter()
        .filter_map(|item| match item {
            DrawItem::Path { commands, .. } => {
                Some(json!({"len": commands.len(), "kind": item_json(item)["kind"]}))
            }
            _ => None,
        })
        .collect();
    assert_eq!(paths.len(), 4, "圆/椭圆/波浪线/箭头三角各一条路径");
    assert_eq!(paths[0]["len"], 5);
    assert_eq!(paths[1]["len"], 5);
    // 20mm×K≈56.69pt / 5pt = 11.34 → 12 个半波，每个半波 move + curve 两条命令。
    assert_eq!(paths[2]["len"], 24);
    assert_eq!(paths[3]["len"], 4);
    // 箭头：无左箭头时“起点→箭身”线 + 箭身线，共 2 条线（源 arrow 的固定两段）。
    let line_count = items
        .iter()
        .filter(|item| matches!(item, DrawItem::Line { .. }))
        .count();
    assert_eq!(line_count, 2);
    let arrow_path = items
        .iter()
        .filter_map(|item| match item {
            DrawItem::Path { commands, .. } => Some(commands),
            _ => None,
        })
        .next_back()
        .expect("箭头三角应为路径");
    assert_eq!(arrow_path.len(), 4);
    assert!(matches!(
        arrow_path.first(),
        Some(ol_print::render::PathCommand::MoveTo(_, _))
    ));
}

#[test]
fn should_emit_graphics_images_barcodes_and_qrcodes() {
    let png = sample_png_base64();
    let mut image = model("image", 10, 10, 20, 20);
    image.pre_value = Some(png.clone());
    let mut dyn_image = model("dynImage", 40, 10, 20, 20);
    dyn_image.code_text = Some("$P{img}".to_owned());
    let mut barcode = model("barcode", 10, 40, 20, 20);
    barcode.code_text = Some("ABC123".to_owned());
    barcode.code_format = Some("CODE_128".to_owned());
    barcode.code_width = 200;
    barcode.code_height = 100;
    barcode.code_text_size = 10;
    let mut qrcode = model("qrcode", 40, 40, 20, 20);
    qrcode.code_text = Some("HELLO".to_owned());
    qrcode.code_format = Some("QR_CODE".to_owned());
    qrcode.code_width = 100;
    qrcode.code_height = 100;
    qrcode.qr_error_level = Some("H".to_owned());
    let panel = panel(vec![image, dyn_image, barcode, qrcode]);
    let datas = vec![data(vec![("img", json!(png))])];
    let ctx = context();
    let fonts = empty_fonts();
    let input = render_input(&panel, &datas, &ctx);
    let plan = build_plan_graphics(&input, &fonts).expect("Graphics plan 应成功");
    let items = &plan.pages[0].items;
    assert_eq!(items.len(), 4);
    assert!(matches!(
        &items[0],
        DrawItem::Image { image, .. } if image.width() == 8 && image.height() == 8
    ));
    assert!(matches!(
        &items[1],
        DrawItem::Image { image, .. } if image.width() == 8 && image.height() == 8
    ));
    // 条码：目标宽 = 200mm×K 舍入像素、高 100mm×K 舍入像素，文字带 10pt 使高度增加 10。
    let barcode_json = item_json(&items[2]);
    assert_eq!(barcode_json["kind"], "barcode");
    assert_eq!(barcode_json["rect"]["w"], 567.0);
    assert_eq!(barcode_json["image"]["height"], 293);
    assert_eq!(barcode_json["text"][0]["lines"][0]["text"], "ABC123");
    // 二维码走矩阵码：无码文字，尺寸按 codeWidth/codeHeight 放大。
    let qr_json = item_json(&items[3]);
    assert_eq!(qr_json["kind"], "barcode");
    assert!(
        qr_json["text"]
            .as_array()
            .is_some_and(|text| text.is_empty())
    );
    assert!(qr_json["image"]["width"].as_u64().unwrap_or(0) > 0);
}

#[test]
fn should_emit_legacy_items_with_source_coordinates() {
    let mut box_model = bordered(model("box", 10, 10, 20, 10), 1);
    box_model.background = Some("#0000FF".to_owned());
    let mut text = model("varText", 10, 30, 80, 20);
    text.code_text = Some("$P{name}".to_owned());
    text.font_size = 10.0;
    let mut barcode = model("barcode", 10, 60, 20, 20);
    barcode.code_text = Some("ABC123".to_owned());
    barcode.code_format = Some("CODE_128".to_owned());
    barcode.code_width = 100;
    barcode.code_height = 50;
    barcode.code_text_size = 10;
    let panel = panel(vec![box_model, text, barcode]);
    let datas = vec![data(vec![("name", json!("李四"))])];
    let ctx = context();
    let fonts = empty_fonts();
    let input = render_input(&panel, &datas, &ctx);
    let layout = build_legacy_layout(&input);
    assert_eq!(layout.pages.len(), 1);
    let items = ol_print::render::emit_legacy_page(&input, &layout.pages[0], &fonts)
        .expect("Legacy 绘制项应成功");
    assert_eq!(items.len(), 4);
    // 背景填充矩形 + box 描边（Legacy 组件坐标只除缩放，不乘毫米系数）。
    assert_eq!(
        item_json(&items[0]),
        json!({
            "kind": "rect",
            "rect": {"x": 10.0, "y": 10.0, "w": 20.0, "h": 10.0},
            "fill": "0000ffff",
            "stroke": null,
            "radius": 0.0,
        })
    );
    assert_eq!(
        item_json(&items[1]),
        json!({
            "kind": "rect",
            "rect": {"x": 10.0, "y": 10.0, "w": 20.0, "h": 10.0},
            "fill": null,
            "stroke": {"width": 1.0, "color": "000000ff", "dash": null},
            "radius": 0.0,
        })
    );
    assert_eq!(
        item_json(&items[2]),
        json!({
            "kind": "text",
            "layout": {
                "font_size": 10.0,
                "lines": [{
                    "text": "李四",
                    "x": 10.0,
                    "y": 30.0,
                    "width": 0.0,
                    "glyphs": 0,
                }],
            },
            "color": "000000ff",
        })
    );
    let barcode_json = item_json(&items[3]);
    assert_eq!(barcode_json["kind"], "barcode");
    assert_eq!(barcode_json["rect"]["x"], 10.0);
    assert_eq!(barcode_json["rect"]["y"], 60.0);
    assert_eq!(barcode_json["rect"]["w"], 100.0);
}

#[test]
fn should_bind_legacy_table_cells_with_p_and_t_parameters() {
    // LegacyPdf 组件高度按 pt 参与分页：表高 200pt、表头 30pt、详情 170pt，
    // 页面高 100mm×K≈283.46pt，每页一行触发溢出与续页表头重绘。
    let mut table = bordered(model("table", 10, 10, 180, 200), 1);
    table.pre_value = Some("30".to_owned());
    let mut header_cell = model("varText", 12, 12, 30, 8);
    header_cell.code_text = Some("$T{col1}|$P{tableSort}".to_owned());
    let mut detail_cell = model("varText", 12, 25, 30, 8);
    detail_cell.in_table = true;
    detail_cell.code_text = Some("$T{col1}|$P{tableSort}|$P{currentPage}/$P{totalPage}".to_owned());
    let mut panel = panel(vec![table, header_cell, detail_cell]);
    panel.table_head_fix = 1;
    // 模板参数请求总页数：LegacyPdf 预计算每个标签的 totalPage（5 页）。
    panel.model_parameter_list = Some(vec![ol_core::print::model::ModelParameter {
        id: Some("totalPage".to_owned()),
        layer: Some(vec!["layer".to_owned()]),
        ..ol_core::print::model::ModelParameter::default()
    }]);
    let datas = vec![table_data(5)];
    let ctx = context();
    let fonts = empty_fonts();
    let input = render_input(&panel, &datas, &ctx);
    let layout = build_legacy_layout(&input);
    assert_eq!(layout.pages.len(), 5);
    let texts: Vec<Vec<String>> = layout
        .pages
        .iter()
        .map(|page| {
            let items = ol_print::render::emit_legacy_page(&input, page, &fonts)
                .expect("Legacy 表格绘制项应成功");
            text_lines(&items)
        })
        .collect();
    // 首页表头区域组件按普通组件绘制（源 prepareComponent 非表格上下文，$T 保留原文）；
    // 详情单元格按行取 $T，tableSort 从 1 递增，totalPage 由参数请求预计算为 5。
    assert_eq!(texts[0], vec!["$T{col1}|1", "v0|1|1/5"]);
    // 表头固定：续页重绘表头组件，取溢出触发行的数据；tableSort 与该行一致。
    assert_eq!(texts[1], vec!["v1|2", "v1|2|2/5"]);
    assert_eq!(texts[2], vec!["v2|3", "v2|3|3/5"]);
    assert_eq!(texts[3], vec!["v3|4", "v3|4|4/5"]);
    assert_eq!(texts[4], vec!["v4|5", "v4|5|5/5"]);
}

#[test]
fn should_bind_graphics_table_cells_with_page_numbers() {
    // Graphics 坐标按毫米×K：表高 50mm、表头 10mm、详情 40mm，页面 100mm。
    let mut table = bordered(model("table", 10, 10, 80, 50), 1);
    table.pre_value = Some("10".to_owned());
    let mut header_cell = model("varText", 12, 12, 30, 8);
    header_cell.code_text = Some("$T{col1}|$P{tableSort}".to_owned());
    let mut detail_cell = model("varText", 12, 25, 30, 8);
    detail_cell.in_table = true;
    detail_cell.code_text = Some("$T{col1}|$P{tableSort}|$P{currentPage}/$P{totalPage}".to_owned());
    let panel = panel(vec![table, header_cell, detail_cell]);
    let datas = vec![table_data(5)];
    let ctx = context();
    let fonts = empty_fonts();
    let input = render_input(&panel, &datas, &ctx);
    let plan = build_plan_graphics(&input, &fonts).expect("Graphics plan 应成功");
    assert_eq!(plan.pages.len(), 3);
    let texts: Vec<Vec<String>> = plan
        .pages
        .iter()
        .map(|page| text_lines(&page.items))
        .collect();
    // 表头仅在首页（未固定、未隐藏），表头组件绑定本段首行；详情按段内行，
    // $P{currentPage} 为物理页序号 + 1、$P{totalPage} 为计划总页数。
    assert_eq!(texts[0], vec!["v0|1", "v0|1|1/3", "v1|2|1/3"]);
    assert_eq!(texts[1], vec!["v2|3|2/3", "v3|4|2/3"]);
    assert_eq!(texts[2], vec!["v4|5|3/3"]);
}

#[test]
fn should_choose_graphics_table_borders_like_source() {
    let mut table = bordered(model("table", 10, 10, 80, 50), 1);
    table.pre_value = Some("10".to_owned());
    let mut detail_cell = model("varText", 12, 25, 30, 8);
    detail_cell.in_table = true;
    detail_cell.code_text = Some("$T{col1}".to_owned());
    let panel = panel(vec![table, detail_cell]);
    let datas = vec![table_data(5)];
    let ctx = context();
    let fonts = empty_fonts();
    let input = render_input(&panel, &datas, &ctx);
    let plan = build_plan_graphics(&input, &fonts).expect("Graphics plan 应成功");
    assert_eq!(plan.pages.len(), 3);
    let border_types: Vec<String> = plan
        .pages
        .iter()
        .flat_map(|page| {
            page.items.iter().filter_map(|item| match item {
                DrawItem::TableBorder { border_type, .. } => Some(format!("{border_type:?}")),
                _ => None,
            })
        })
        .collect();
    // 每段首行 FOUR_LINE、其余 THREE_LINE（源 chosenBorderType 的段内判定）。
    assert_eq!(
        border_types,
        vec!["FourLine", "ThreeLine", "FourLine", "ThreeLine", "FourLine"]
    );
    // 首页应绘制表头矩形（Rect + 描边）与表头单元格（若有）。
    assert!(plan.pages[0].items.iter().any(|item| matches!(
        item,
        DrawItem::Rect { stroke: Some(_), .. } if item_json(item)["rect"]["y"] == round2(to_points(10.0))
    )));
}

#[test]
fn should_skip_need_print_components_and_tables() {
    let mut skip_text = model("varText", 10, 10, 20, 10);
    skip_text.code_text = Some("$P{name}".to_owned());
    skip_text.background = Some("#FF0000".to_owned());
    skip_text.need_print = Some("N".to_owned());
    let mut skip_table = bordered(model("table", 10, 40, 80, 50), 1);
    skip_table.pre_value = Some("10".to_owned());
    skip_table.need_print = Some("N".to_owned());
    let mut detail_cell = model("varText", 12, 55, 30, 8);
    detail_cell.in_table = true;
    detail_cell.code_text = Some("$T{col1}".to_owned());
    detail_cell.need_print = Some("N".to_owned());
    let panel = panel(vec![skip_text, skip_table, detail_cell]);
    let datas = vec![table_data(5)];
    let ctx = context();
    let fonts = empty_fonts();
    let input = render_input(&panel, &datas, &ctx);
    let graphics = build_plan_graphics(&input, &fonts).expect("Graphics plan 应成功");
    assert!(
        graphics.pages.iter().all(|page| page.items.is_empty()),
        "needPrint=N 的组件/表格/单元格（含背景）应全部跳过"
    );
    let legacy = build_plan_legacy(&input, &fonts).expect("Legacy plan 应成功");
    assert!(
        legacy.pages.iter().all(|page| page.items.is_empty()),
        "LegacyPdf 同样整组跳过"
    );
}

#[test]
fn should_apply_js_binding_only_in_legacy_mode() {
    let mut var_text = model("varText", 10, 10, 80, 20);
    var_text.code_text = Some("$P{name}".to_owned());
    var_text.font_size = 10.0;
    let panel = panel(vec![var_text]);
    let datas = vec![data(vec![("name", json!("[1+1]"))])];
    let ctx = context();
    let fonts = empty_fonts();
    let input = render_input(&panel, &datas, &ctx);
    let graphics = build_plan_graphics(&input, &fonts).expect("Graphics plan 应成功");
    assert_eq!(text_lines(&graphics.pages[0].items), vec!["[1+1]"]);
    let legacy = build_plan_legacy(&input, &fonts).expect("Legacy plan 应成功");
    // exp4j 等价求值：`[1+1]` → `2`（LegacyPdf 才调用 JS 表达式转换）。
    assert_eq!(text_lines(&legacy.pages[0].items), vec!["2"]);
}

#[test]
fn should_apply_font_vertical_alignment_in_graphics_layout() {
    let mut var_text = model("varText", 10, 10, 80, 100);
    var_text.code_text = Some("a\\u000Ab".to_owned());
    var_text.font_size = 10.0;
    var_text.font_v_align = Some("center".to_owned());
    let panel = panel(vec![var_text]);
    let datas = vec![PrintData::new()];
    let ctx = context();
    let fonts = empty_fonts();
    let input = render_input(&panel, &datas, &ctx);
    let plan = build_plan_graphics(&input, &fonts).expect("Graphics plan 应成功");
    let Some(DrawItem::Text { layout, .. }) = plan.pages[0].items.first() else {
        panic!("应产生文本绘制项");
    };
    assert_eq!(layout.total_height, 25.0);
    // 垂直居中：剩余空间 (box_h-25)/2；第二行再 +15（字号 + 行距）。
    let expected_first = to_points(10.0) + (to_points(100.0) - 25.0) / 2.0;
    assert!((layout.lines[0].y - expected_first).abs() < 1e-3);
    assert!((layout.lines[1].y - (expected_first + 15.0)).abs() < 1e-3);
}

#[test]
fn should_skip_bad_images_and_barcodes() {
    let mut bad_image = model("image", 10, 10, 20, 20);
    bad_image.pre_value = Some("这不是-base64".to_owned());
    let mut bad_barcode = model("barcode", 40, 10, 20, 20);
    bad_barcode.code_text = Some(String::new());
    bad_barcode.code_format = Some("CODE_128".to_owned());
    let panel = panel(vec![bad_image, bad_barcode]);
    let datas = vec![PrintData::new()];
    let ctx = context();
    let fonts = empty_fonts();
    let input = render_input(&panel, &datas, &ctx);
    let graphics = build_plan_graphics(&input, &fonts).expect("Graphics plan 应成功");
    assert!(
        graphics.pages[0]
            .items
            .iter()
            .all(|item| !matches!(item, DrawItem::Image { .. } | DrawItem::Barcode { .. })),
        "坏图片/空条码应静默跳过"
    );
    let legacy = build_plan_legacy(&input, &fonts).expect("Legacy plan 应成功");
    assert!(
        legacy.pages[0]
            .items
            .iter()
            .all(|item| !matches!(item, DrawItem::Image { .. } | DrawItem::Barcode { .. })),
        "LegacyPdf 同样跳过坏图片/空条码"
    );
}

#[test]
fn should_fill_page_items_for_component_templates_in_both_modes() {
    let mut text = model("varText", 10, 10, 80, 20);
    text.code_text = Some("$P{name}|$P{currentPage}/$P{totalPage}".to_owned());
    let filled_panel = panel(vec![text]);
    let datas = vec![
        data(vec![("name", json!("A"))]),
        data(vec![("name", json!("B"))]),
    ];
    let ctx = context();
    let fonts = empty_fonts();
    let input = render_input(&filled_panel, &datas, &ctx);
    let graphics = build_plan_graphics(&input, &fonts).expect("Graphics plan 应成功");
    assert_eq!(graphics.pages.len(), 2);
    // 非表格组件的 $P{currentPage} 为物理页序号 + 1，$P{totalPage} 为计划总页数。
    assert_eq!(text_lines(&graphics.pages[0].items), vec!["A|1/2"]);
    assert_eq!(text_lines(&graphics.pages[1].items), vec!["B|2/2"]);
    let legacy = build_plan_legacy(&input, &fonts).expect("Legacy plan 应成功");
    assert_eq!(legacy.pages.len(), 2);
    // LegacyPdf 的 totalPage 是标签内总页数（未配置 totalPage 参数时为 1），与 Graphics 不同。
    assert_eq!(text_lines(&legacy.pages[0].items), vec!["A|1/1"]);
    assert_eq!(text_lines(&legacy.pages[1].items), vec!["B|1/1"]);

    // 无组件模板允许空 items。
    let empty_panel = panel(Vec::new());
    let empty_input = render_input(&empty_panel, &[], &ctx);
    let graphics = build_plan_graphics(&empty_input, &fonts).expect("空模板 plan 应成功");
    assert!(graphics.pages.iter().all(|page| page.items.is_empty()));
    let legacy = build_plan_legacy(&empty_input, &fonts).expect("空模板 legacy 应成功");
    assert!(legacy.pages.iter().all(|page| page.items.is_empty()));
}

#[test]
fn should_place_legacy_fixed_overlay_on_first_page() {
    let mut table = bordered(model("table", 10, 10, 180, 200), 1);
    table.pre_value = Some("30".to_owned());
    let mut detail_cell = model("varText", 12, 25, 30, 8);
    detail_cell.in_table = true;
    detail_cell.code_text = Some("$T{col1}".to_owned());
    // 表格 X 范围外的固定 footer：源 dispatchComponent 将其 APPEND 到第 1 页。
    let mut fixed = model("varText", 0, 90, 10, 5);
    fixed.is_fix = 1;
    fixed.code_text = Some("FIXED".to_owned());
    let panel = panel(vec![table, detail_cell, fixed]);
    let datas = vec![table_data(5)];
    let ctx = context();
    let fonts = empty_fonts();
    let input = render_input(&panel, &datas, &ctx);
    let legacy = build_plan_legacy(&input, &fonts).expect("Legacy plan 应成功");
    assert!(legacy.pages.len() > 1);
    let first_page_text = text_lines(&legacy.pages[0].items);
    assert_eq!(first_page_text.last(), Some(&"FIXED".to_owned()));
    for page in legacy.pages.iter().skip(1) {
        assert!(!text_lines(&page.items).contains(&"FIXED".to_owned()));
    }
}

#[test]
fn should_emit_legacy_dashed_box_and_table_borders() {
    let mut table = bordered(model("table", 10, 10, 80, 200), 2);
    table.pre_value = Some("30".to_owned());
    table.border_line_solid = false;
    let panel = panel(vec![table]);
    let datas = vec![table_data(1)];
    let ctx = context();
    let fonts = empty_fonts();
    let input = render_input(&panel, &datas, &ctx);
    let legacy = build_plan_legacy(&input, &fonts).expect("Legacy plan 应成功");
    let border = legacy.pages[0]
        .items
        .iter()
        .find_map(|item| match item {
            DrawItem::TableBorder { .. } => Some(item_json(item)),
            _ => None,
        })
        .expect("应存在表格行边框");
    assert_eq!(
        border["stroke"],
        json!({"width": 2.0, "color": "000000ff", "dash": [4.0, 4.0]})
    );
}

#[test]
fn should_choose_first_page_hidden_border_types_in_graphics() {
    let mut table = bordered(model("table", 10, 10, 80, 30), 1);
    table.pre_value = Some("10".to_owned());
    let mut detail_cell = model("varText", 12, 25, 30, 8);
    detail_cell.in_table = true;
    detail_cell.code_text = Some("$T{col1}".to_owned());
    let mut panel = panel(vec![table, detail_cell]);
    panel.first_page_table_head_hidden = 1;
    let datas = vec![table_data(5)];
    let ctx = context();
    let fonts = empty_fonts();
    let input = render_input(&panel, &datas, &ctx);
    let plan = build_plan_graphics(&input, &fonts).expect("Graphics plan 应成功");
    // 首页不绘表头（decideDrawHeader 首页隐藏）：4 行一段，段首无底线、中间仅左右线、末行三线。
    let page1: Vec<String> = plan.pages[0]
        .items
        .iter()
        .filter_map(|item| match item {
            DrawItem::TableBorder { border_type, .. } => Some(format!("{border_type:?}")),
            _ => None,
        })
        .collect();
    assert_eq!(
        page1,
        vec!["NoBottom", "OnlyLeftRight", "OnlyLeftRight", "ThreeLine"]
    );
    // 续页会绘表头；剩余 1 行作为段首仍为无底线。
    let page2: Vec<String> = plan.pages[1]
        .items
        .iter()
        .filter_map(|item| match item {
            DrawItem::TableBorder { border_type, .. } => Some(format!("{border_type:?}")),
            _ => None,
        })
        .collect();
    assert_eq!(page2, vec!["NoBottom"]);
}

#[test]
fn should_keep_table_borders_when_inner_component_skipped() {
    let mut table = bordered(model("table", 10, 10, 80, 50), 1);
    table.pre_value = Some("10".to_owned());
    let mut detail_cell = model("varText", 12, 25, 30, 8);
    detail_cell.in_table = true;
    detail_cell.code_text = Some("$T{col1}".to_owned());
    detail_cell.need_print = Some("N".to_owned());
    let panel = panel(vec![table, detail_cell]);
    let datas = vec![table_data(5)];
    let ctx = context();
    let fonts = empty_fonts();
    let input = render_input(&panel, &datas, &ctx);
    let plan = build_plan_graphics(&input, &fonts).expect("Graphics plan 应成功");
    assert!(plan.pages.iter().all(|page| {
        page.items
            .iter()
            .all(|item| !matches!(item, DrawItem::Text { .. }))
            && page
                .items
                .iter()
                .any(|item| matches!(item, DrawItem::TableBorder { .. }))
    }));
}

#[test]
fn should_emit_legacy_table_background_before_first_rect() {
    let mut table = bordered(model("table", 10, 10, 180, 200), 1);
    table.pre_value = Some("30".to_owned());
    table.background = Some("#EEEEEE".to_owned());
    let panel = panel(vec![table]);
    let datas = vec![table_data(1)];
    let ctx = context();
    let fonts = empty_fonts();
    let input = render_input(&panel, &datas, &ctx);
    let legacy = build_plan_legacy(&input, &fonts).expect("Legacy plan 应成功");
    let items = &legacy.pages[0].items;
    assert!(matches!(
        items.first(),
        Some(DrawItem::Rect {
            fill: Some(_),
            stroke: None,
            ..
        })
    ));
    assert!(matches!(
        items.get(1),
        Some(DrawItem::Rect {
            stroke: Some(_),
            ..
        })
    ));
}

#[test]
fn should_keep_static_barcode_text_unresolved() {
    let mut barcode = model("staticBarcode", 10, 10, 20, 20);
    barcode.code_text = Some("$P{name}".to_owned());
    barcode.code_format = Some("CODE_128".to_owned());
    barcode.code_width = 200;
    barcode.code_height = 100;
    barcode.code_text_size = 10;
    let panel = panel(vec![barcode]);
    let datas = vec![data(vec![("name", json!("ABC"))])];
    let ctx = context();
    let fonts = empty_fonts();
    let input = render_input(&panel, &datas, &ctx);
    let plan = build_plan_graphics(&input, &fonts).expect("Graphics plan 应成功");
    let Some(DrawItem::Barcode { text, .. }) = plan.pages[0].items.first() else {
        panic!("应产生条码绘制项");
    };
    assert_eq!(text[0].lines[0].text, "$P{name}");
}

#[test]
fn should_emit_legacy_shapes_images_and_barcodes() {
    let png = sample_png_base64();
    let mut line = bordered(model("line", 10, 10, 20, 10), 2);
    line.code_format = Some("l".to_owned());
    line.border_color = Some("#FF0000".to_owned());
    let mut round = bordered(model("circleRectangle", 40, 10, 10, 20), 1);
    round.background = Some("#00FF00".to_owned());
    let circle = bordered(model("circle", 70, 10, 20, 10), 1);
    let ellipse = bordered(model("ellipse", 10, 40, 20, 10), 1);
    let wave = bordered(model("breakeLine", 40, 40, 20, 10), 1);
    let image = {
        let mut image = model("image", 10, 60, 20, 20);
        image.pre_value = Some(png.clone());
        image
    };
    let barcode = {
        let mut barcode = model("barcode", 40, 60, 20, 20);
        barcode.code_text = Some("ABC123".to_owned());
        barcode.code_format = Some("CODE_128".to_owned());
        barcode.code_width = 100;
        barcode.code_height = 50;
        barcode.code_text_size = 10;
        barcode
    };
    let qrcode = {
        let mut qrcode = model("qrcode", 70, 60, 20, 20);
        qrcode.code_text = Some("HELLO".to_owned());
        qrcode.code_format = Some("QR_CODE".to_owned());
        qrcode.code_width = 100;
        qrcode.code_height = 100;
        qrcode
    };
    let panel = panel(vec![
        line, round, circle, ellipse, wave, image, barcode, qrcode,
    ]);
    let datas = vec![PrintData::new()];
    let ctx = context();
    let fonts = empty_fonts();
    let input = render_input(&panel, &datas, &ctx);
    let legacy = build_plan_legacy(&input, &fonts).expect("Legacy plan 应成功");
    let items = &legacy.pages[0].items;
    assert_eq!(
        item_json(&items[0]),
        json!({
            "kind": "line",
            "from": [10.0, 15.0],
            "to": [30.0, 15.0],
            "stroke": {"width": 2.0, "color": "ff0000ff", "dash": null},
        })
    );
    // 圆角矩形：背景作为图形填充，LegacyPdf 坐标不乘毫米系数。
    assert_eq!(
        item_json(&items[1]),
        json!({
            "kind": "rect",
            "rect": {"x": 40.0, "y": 10.0, "w": 10.0, "h": 20.0},
            "fill": "00ff00ff",
            "stroke": {"width": 1.0, "color": "000000ff", "dash": null},
            "radius": 1.0,
        })
    );
    assert!(matches!(items[2], DrawItem::Path { .. }));
    assert!(matches!(items[3], DrawItem::Path { .. }));
    assert!(matches!(items[4], DrawItem::Path { .. }));
    let image_json = item_json(&items[5]);
    assert_eq!(image_json["kind"], "image");
    assert_eq!(
        image_json["rect"],
        json!({"x": 10.0, "y": 60.0, "w": 20.0, "h": 20.0})
    );
    assert_eq!(image_json["image"], json!({"width": 8, "height": 8}));
    let barcode_json = item_json(&items[6]);
    assert_eq!(barcode_json["kind"], "barcode");
    assert_eq!(barcode_json["rect"]["x"], 40.0);
    assert_eq!(barcode_json["rect"]["y"], 60.0);
    assert_eq!(barcode_json["rect"]["w"], 100.0);
    let qr_json = item_json(&items[7]);
    assert_eq!(qr_json["kind"], "barcode");
    assert_eq!(qr_json["rect"]["x"], 70.0);
    assert_eq!(qr_json["rect"]["y"], 60.0);
    assert!(
        qr_json["text"]
            .as_array()
            .is_some_and(|text| text.is_empty())
    );
}

#[test]
fn should_truncate_legacy_table_text_but_keep_graphics_raw() {
    let mut table = bordered(model("table", 10, 10, 180, 200), 1);
    table.pre_value = Some("30".to_owned());
    // 表头区域 text：首页按普通组件绘制，续页按 TableHeader 组件重绘。
    let mut header_text = model("text", 12, 12, 60, 8);
    header_text.code_text = Some("PAD12Hello&nbsp;x".to_owned());
    // 表格详情 text：每行按 TableCell 组件绘制。
    let mut detail_text = model("text", 12, 25, 60, 8);
    detail_text.in_table = true;
    detail_text.code_text = Some("PAD12Hello&nbsp;x".to_owned());
    let mut panel = panel(vec![table, header_text, detail_text]);
    panel.table_head_fix = 1;
    let datas = vec![table_data(2)];
    let ctx = context();
    let fonts = empty_fonts();
    let input = render_input(&panel, &datas, &ctx);

    // LegacyPdf：drawModelToPdf 的 text 分支对表格内外 text 一律截断 5 码元并清理实体，
    // 首页普通组件与续页 TableHeader 单元格结果一致。
    let legacy = build_plan_legacy(&input, &fonts).expect("Legacy plan 应成功");
    assert_eq!(legacy.pages.len(), 2);
    assert_eq!(
        text_lines(&legacy.pages[0].items),
        vec!["Hello x", "Hello x"],
        "首页：表头区域普通组件与详情表格单元格"
    );
    assert_eq!(
        text_lines(&legacy.pages[1].items),
        vec!["Hello x", "Hello x"],
        "续页：固定表头 TableHeader 与详情表格单元格"
    );

    // Graphics：表格内 text 保持原样（源 drawTableComponent 不做截断/清理），行为不变；
    // 表头固定时续页同样重绘表头组件（原文）。
    let graphics = build_plan_graphics(&input, &fonts).expect("Graphics plan 应成功");
    assert_eq!(
        text_lines(&graphics.pages[0].items),
        vec!["PAD12Hello&nbsp;x", "PAD12Hello&nbsp;x"]
    );
    assert_eq!(
        text_lines(&graphics.pages[1].items),
        vec!["PAD12Hello&nbsp;x", "PAD12Hello&nbsp;x"]
    );
}

#[test]
fn should_group_graphics_components_consistently() {
    let mut table = bordered(model("table", 10, 10, 80, 50), 1);
    table.pre_value = Some("10".to_owned());
    let mut header = model("varText", 12, 12, 30, 8);
    header.code_text = Some("$T{col1}".to_owned());
    let mut detail = model("varText", 12, 25, 30, 8);
    detail.in_table = true;
    detail.code_text = Some("$T{col1}".to_owned());
    let other = model("box", 0, 0, 5, 5);
    let panel = panel(vec![table, header, detail, other]);
    let groups = group_graphics(&panel);
    assert_eq!(groups.table, Some(0));
    assert_eq!(groups.header, vec![1]);
    assert_eq!(groups.detail, vec![2]);
    assert_eq!(groups.other, vec![3]);
    // emit_label 的公开入口与分页结果保持一致。
    let datas = vec![table_data(5)];
    let ctx = context();
    let fonts = empty_fonts();
    let input = render_input(&panel, &datas, &ctx);
    let pages = paginate_graphics(&input);
    assert_eq!(pages.len(), 3);
    let items = ol_print::render::emit_label(
        &input,
        &pages[0][0],
        LabelEmitMode {
            page_index: 0,
            total_pages: pages.len(),
        },
        &fonts,
    )
    .expect("emit_label 应成功");
    assert!(!items.is_empty());
}
