//! 设计器模板文档：加载、保存与 JSON round-trip。
//!
//! 核心逻辑：`DesignerDoc` 把面板、纸张与组件分层持有——纸张是 `classify="paper"`
//! 的模型，不进 `models`（与源设计器状态一致）；`panel` 保留背景、网格、字符集、
//! 数据绑定与打印设置等面板级属性。加载时把旧设计器词汇 `rect`/`roundedRect`
//! 迁移为打印引擎词汇 `box`/`circleRectangle`（仅设计器加载，打印解码器保持原词）；
//! 保存时深拷贝面板，按 `[paper] + models` 重建 `modelList` 并重排 `zIndex`。
//!
//! 设计意图：设计器文档是模型的纯数据视图，所有函数不依赖 Slint、不修改入参，
//! 保证画布、属性面板与保存链路共享同一份可单测的契约。

use ol_core::error::{AppError, BusinessCode};
use ol_core::model::PrtToolType;
use ol_core::print::decode::try_decode_json;
use ol_core::print::model::{PrintAttribute, PrintModel, PrintPanel};
use ol_core::service::printer_tpl::PrinterTplDraft;

/// 缺省纸张宽度（毫米）：新建空白设计与面板未给正数宽高时使用。
pub const DEFAULT_PAPER_WIDTH: i32 = 60;
/// 缺省纸张高度（毫米）：新建空白设计与面板未给正数宽高时使用。
pub const DEFAULT_PAPER_HEIGHT: i32 = 50;
/// 设计器加载模板失败的用户可见提示前缀。
pub const LOAD_ERROR_PREFIX: &str = "模板内容解析失败：";
/// 设计器保存序列化失败的内部提示前缀。
pub const SAVE_ERROR_PREFIX: &str = "模板序列化失败：";
/// 纸张模型的固定分类词汇。
const PAPER_CLASSIFY: &str = "paper";

/// 设计器文档：面板、纸张与纸张之外的组件。
///
/// 组件顺序即绘制层级（末位最顶层）；纸张单独持有，保存时拼回模型列表首位。
#[derive(Debug, Clone, PartialEq)]
pub struct DesignerDoc {
    /// 面板级属性；`model_list` 仅镜像非纸张组件，保存时以 [`DesignerDoc::models`] 重建。
    pub panel: PrintPanel,
    /// 纸张模型（`classify="paper"`），宽高单位为毫米。
    pub paper: PrintModel,
    /// 纸张之外的组件，顺序即绘制层级。
    pub models: Vec<PrintModel>,
}

impl DesignerDoc {
    /// 创建与源设计器构造器一致的空白文档。
    ///
    /// 默认网格显示且间距 5mm、字符集 UTF-8、缩放 1，纸张为 60×50mm 且位于原点；
    /// 四个列表字段初始化为空数组，避免数据页与图层树读到 null。
    pub fn new_blank() -> Self {
        let panel = PrintPanel {
            grid_show: 1,
            grid_size: 5,
            paper_width: DEFAULT_PAPER_WIDTH as f32,
            paper_height: DEFAULT_PAPER_HEIGHT as f32,
            paper_scale: 1,
            char_set: Some("UTF-8".to_owned()),
            model_list: Some(Vec::new()),
            model_parameter_list: Some(Vec::new()),
            datasource_list: Some(Vec::new()),
            query_param_list: Some(Vec::new()),
            ..PrintPanel::default()
        };
        let paper = paper_model(DEFAULT_PAPER_WIDTH, DEFAULT_PAPER_HEIGHT);
        Self {
            panel,
            paper,
            models: Vec::new(),
        }
    }
}

/// 加载模板内容为设计器文档。
///
/// 首个 `classify="paper"` 的组件作为纸张，其余组件进入 `models`，后续重复的
/// paper 副本按源设计器的单纸张语义丢弃；加载时把旧词汇 `rect`/`roundedRect`
/// 迁移为 `box`/`circleRectangle`。没有纸张时按面板纸张宽高创建默认纸张，
/// 非正宽高回退 60×50mm，并把最终纸张尺寸同步回面板。
///
/// 形参 `content`：模板 JSON 文本（`PrinterTpl.template_content`）。
pub fn load_template(content: &str) -> Result<DesignerDoc, AppError> {
    let mut panel = try_decode_json(content).map_err(|reason| {
        AppError::business(
            BusinessCode::BusinessError,
            format!("{LOAD_ERROR_PREFIX}{reason}"),
        )
    })?;
    let decoded_models = panel.model_list.take().unwrap_or_default();
    let mut paper = None;
    let mut models = Vec::with_capacity(decoded_models.len());
    for mut model in decoded_models {
        // 旧词汇只在此处迁移：打印解码器保持模板原词，避免改变已存模板的字节语义。
        model.classify = model
            .classify
            .as_deref()
            .map(|classify| migrate_classify(classify).to_owned());
        if model.classify.as_deref() == Some(PAPER_CLASSIFY) {
            // 单纸张：首个 paper 作为纸张，后续重复 paper 副本按源加载语义丢弃。
            if paper.is_none() {
                paper = Some(model);
            }
            continue;
        }
        models.push(model);
    }
    let paper = paper.unwrap_or_else(|| {
        paper_model(
            positive_panel_mm(panel.paper_width, DEFAULT_PAPER_WIDTH),
            positive_panel_mm(panel.paper_height, DEFAULT_PAPER_HEIGHT),
        )
    });
    // 纸张宽高以纸模型为唯一事实源，面板同步后画布与保存读取一致。
    panel.paper_width = paper.width as f32;
    panel.paper_height = paper.height as f32;
    panel.model_list = Some(models.clone());
    // 源设计器构造器把四个列表初始化为空数组，缺省键随加载归一为空数组。
    panel.model_parameter_list = Some(panel.model_parameter_list.take().unwrap_or_default());
    panel.datasource_list = Some(panel.datasource_list.take().unwrap_or_default());
    panel.query_param_list = Some(panel.query_param_list.take().unwrap_or_default());
    Ok(DesignerDoc {
        panel,
        paper,
        models,
    })
}

/// 保存设计器文档为打印模板草稿。
///
/// 深拷贝面板并覆盖纸张宽高（纸模型非正时回退 60×50mm），模型列表重建为
/// `[paper] + models`（丢弃额外的 paper 副本）并按位置重排 `zIndex = i + 1`；
/// 草稿不携带 `id` 与备注，由调用方按保存/更新场景补齐。
///
/// 形参 `doc`：待保存的设计器文档；
/// 形参 `name`：模板名称；
/// 形参 `engine_type`：打印引擎类型。
pub fn save_template(
    doc: &DesignerDoc,
    name: &str,
    engine_type: PrtToolType,
) -> Result<PrinterTplDraft, AppError> {
    let normalized = normalize_panel(doc);
    let template_content = serde_json::to_string(&normalized.panel)
        .map_err(|error| AppError::internal(format!("{SAVE_ERROR_PREFIX}{error}")))?;
    Ok(PrinterTplDraft {
        id: None,
        name: name.to_owned(),
        engine_type,
        paper_width: Some(normalized.paper_width),
        paper_height: Some(normalized.paper_height),
        template_content: Some(template_content),
        remark: None,
    })
}

/// 把设计器文档序列化为面板 JSON（`templateContent` 内容）。
///
/// 序列化规则与 [`save_template`] 一致：纸张置首、`zIndex` 重排、面板四列表
/// 归一为数组；返回值按结构体字段声明序输出，不锁定与源 Jackson 的键序一致。
///
/// 形参 `doc`：待序列化的设计器文档。
pub fn serialize_panel(doc: &DesignerDoc) -> Result<String, AppError> {
    let normalized = normalize_panel(doc);
    serde_json::to_string(&normalized.panel)
        .map_err(|error| AppError::internal(format!("{SAVE_ERROR_PREFIX}{error}")))
}

/// 由设计器文档构建打印会话面板：纸张置首、`zIndex` 重排、列表归一为数组，
/// 并写入会话打印属性。
///
/// 与 [`serialize_panel`] 使用同一归一化规则，供设计器打印弹窗的预览渲染与模板序列化；
/// 不修改传入文档（源 `PrintDialog.copyPanel` 的渲染副本语义）。
///
/// 形参 `doc`：设计器文档（只读来源）；
/// 形参 `attribute`：会话打印属性（弹窗表单当前值）。
pub fn print_panel(doc: &DesignerDoc, attribute: PrintAttribute) -> PrintPanel {
    let mut normalized = normalize_panel(doc);
    normalized.panel.print_attribute = Some(attribute);
    normalized.panel
}

/// 把旧设计器 classify 迁移为打印引擎词汇。
///
/// 仅 `rect → box`、`roundedRect → circleRectangle` 两组历史误拼需要迁移；
/// 其他词汇原样返回（含空串）。
///
/// 形参 `classify`：原始组件分类。
pub fn migrate_classify(classify: &str) -> &str {
    match classify {
        "rect" => "box",
        "roundedRect" => "circleRectangle",
        other => other,
    }
}

/// 归一化后的待序列化面板：与草稿纸张宽高一起返回，避免重复计算。
struct NormalizedPanel {
    /// 已重建 `modelList`、重排 `zIndex` 并同步纸张宽高的面板副本。
    panel: PrintPanel,
    /// 写入模板实体的纸张宽度（毫米）。
    paper_width: i32,
    /// 写入模板实体的纸张高度（毫米）。
    paper_height: i32,
}

/// 深拷贝面板并重建保存结构：纸张置首、非纸张组件按序跟随、`zIndex` 从 1 递增。
///
/// 文档本身不被修改；纸模型中额外的 paper 副本在保存时丢弃，保证单纸张语义。
///
/// 形参 `doc`：待保存的设计器文档。
fn normalize_panel(doc: &DesignerDoc) -> NormalizedPanel {
    let paper_width = positive_or_default(doc.paper.width, DEFAULT_PAPER_WIDTH);
    let paper_height = positive_or_default(doc.paper.height, DEFAULT_PAPER_HEIGHT);
    let mut panel = doc.panel.clone();
    panel.paper_width = paper_width as f32;
    panel.paper_height = paper_height as f32;
    // 三个可选列表在源设计器状态中恒为数组，保存时缺省归一为空数组。
    panel.model_parameter_list = Some(panel.model_parameter_list.take().unwrap_or_default());
    panel.datasource_list = Some(panel.datasource_list.take().unwrap_or_default());
    panel.query_param_list = Some(panel.query_param_list.take().unwrap_or_default());

    let mut paper = doc.paper.clone();
    paper.classify = Some(PAPER_CLASSIFY.to_owned());
    paper.width = paper_width;
    paper.height = paper_height;
    let mut model_list = Vec::with_capacity(doc.models.len() + 1);
    model_list.push(paper);
    model_list.extend(
        doc.models
            .iter()
            .filter(|model| model.classify.as_deref() != Some(PAPER_CLASSIFY))
            .cloned(),
    );
    // 层级按保存后的列表位置回写（1 起，末位最顶层），与源保存语义一致。
    for (index, model) in model_list.iter_mut().enumerate() {
        model.z_index = index as i32 + 1;
    }
    panel.model_list = Some(model_list);
    NormalizedPanel {
        panel,
        paper_width,
        paper_height,
    }
}

/// 返回正数值，否则回退缺省值。
///
/// 形参 `value`：待检查的整数尺寸；
/// 形参 `fallback`：非正时的回退值。
fn positive_or_default(value: i32, fallback: i32) -> i32 {
    if value > 0 { value } else { fallback }
}

/// 把面板纸张毫米值四舍五入为正整数；非有限值或结果非正时回退缺省值。
///
/// 形参 `value`：面板记录的纸张毫米值；
/// 形参 `fallback`：不可用时的回退值。
fn positive_panel_mm(value: f32, fallback: i32) -> i32 {
    let rounded = value.round();
    if rounded.is_finite() && rounded > 0.0 {
        rounded as i32
    } else {
        fallback
    }
}

/// 按毫米宽高创建位于原点的纸张模型。
///
/// 形参 `width`：纸张宽度（毫米）；
/// 形参 `height`：纸张高度（毫米）。
fn paper_model(width: i32, height: i32) -> PrintModel {
    PrintModel {
        classify: Some(PAPER_CLASSIFY.to_owned()),
        left: 0,
        top: 0,
        width,
        height,
        ..PrintModel::default()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ol_core::error::AppError;
    use ol_core::model::PrtToolType;
    use ol_core::print::decode::decode_json;
    use ol_core::print::model::{
        ModelParameter, PanelDataSource, PanelDataset, PanelField, PanelQueryParam, PrintAttribute,
        PrintModel, PrintPanel,
    };
    use serde_json::Value;

    use super::{
        DEFAULT_PAPER_HEIGHT, DEFAULT_PAPER_WIDTH, DesignerDoc, LOAD_ERROR_PREFIX, load_template,
        migrate_classify, save_template, serialize_panel,
    };

    /// 确定性线性同余随机源：复刻源属性测试的多轮随机字段填充，不引入外部随机依赖。
    struct Lcg(u64);

    impl Lcg {
        /// 推进随机序列并返回高 31 位。
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            self.0 >> 33
        }

        /// 返回 `[0, bound)` 内的整数。
        fn i32(&mut self, bound: i32) -> i32 {
            (self.next() % u64::from(bound as u32)) as i32
        }

        /// 返回非负的有限浮点值。
        fn f32(&mut self) -> f32 {
            self.next() as f32 / 7.0
        }

        /// 返回布尔值。
        fn bool(&mut self) -> bool {
            self.next() & 1 == 1
        }

        /// 返回带前缀的随机文本。
        fn text(&mut self, prefix: &str) -> String {
            format!("{prefix}{}", self.next() % 1000)
        }
    }

    /// 构造指定分类与层级的组件。
    ///
    /// 形参 `classify`：组件分类；
    /// 形参 `z_index`：层级。
    fn model(classify: &str, z_index: i32) -> PrintModel {
        PrintModel {
            classify: Some(classify.to_owned()),
            z_index,
            ..PrintModel::default()
        }
    }

    /// 构造指定宽高的纸张模型。
    ///
    /// 形参 `width`：纸张宽度（毫米）；
    /// 形参 `height`：纸张高度（毫米）。
    fn paper(width: i32, height: i32) -> PrintModel {
        PrintModel {
            classify: Some("paper".to_owned()),
            width,
            height,
            ..PrintModel::default()
        }
    }

    /// 随机填充单个组件的全部字段。
    ///
    /// 形参 `rng`：随机源；
    /// 形参 `classify`：组件分类。
    fn random_model(rng: &mut Lcg, classify: &str) -> PrintModel {
        let mut ext_props = BTreeMap::new();
        for key in ["headerH", "frozenRows", "chartType"] {
            if rng.bool() {
                ext_props.insert(key.to_owned(), rng.text("v"));
            }
        }
        PrintModel {
            classify: Some(classify.to_owned()),
            title: Some(rng.text("组件_")),
            in_table: rng.bool(),
            code_text: Some(rng.text("CT")),
            z_index: rng.i32(200),
            code_format: Some(if rng.bool() { "CODE_128" } else { "QR_CODE" }.to_owned()),
            code_width: rng.i32(50),
            code_height: rng.i32(50),
            qr_error_level: Some("L".to_owned()),
            rotate: rng.i32(4) * 90,
            code_text_size: rng.i32(20),
            qr_code_text_font: Some("SimSun".to_owned()),
            border_width: rng.i32(5),
            border_line_solid: rng.bool(),
            border_color: Some("#000000".to_owned()),
            width: rng.i32(60) + 1,
            height: rng.i32(40) + 1,
            top: rng.i32(40),
            left: rng.i32(60),
            background: Some("#FFFFFF".to_owned()),
            border: rng.bool(),
            font_edit: rng.bool(),
            font_bold: rng.bool(),
            font_italic: rng.bool(),
            font_underline: rng.bool(),
            font_color: Some("#000000".to_owned()),
            font_family: Some("SimSun".to_owned()),
            font_size: rng.f32() + 6.0,
            font_align: Some("center".to_owned()),
            font_v_align: Some("top".to_owned()),
            line_height: rng.f32() + 1.0,
            letter_spacing: rng.f32(),
            pre_value: Some(rng.text("pv")),
            need_print: Some("Y".to_owned()),
            is_fix: rng.i32(2),
            table_text_first_show: Some(rng.i32(2)),
            bar_code_font_padding_type: rng.i32(3) + 1,
            ext_props: if rng.bool() { Some(ext_props) } else { None },
        }
    }

    /// 随机填充单个模板参数的全部字段。
    ///
    /// 形参 `rng`：随机源；
    /// 形参 `index`：参数序号，用于生成唯一标识。
    fn random_parameter(rng: &mut Lcg, index: i32) -> ModelParameter {
        ModelParameter {
            id: Some(format!("var_{index}")),
            text: Some(format!("变量{index}")),
            icon: Some("icon".to_owned()),
            parent_id: Some("vn_".to_owned()),
            value: Some(rng.text("val_")),
            pre_value: Some(rng.text("p")),
            fx: Some(vec![rng.text("fx_")]),
            layer: Some(vec![rng.text("layer_")]),
            auto_add: Some(if rng.bool() { "Y" } else { "N" }.to_owned()),
            add_number: rng.i32(8) + 1,
            auto_reset: Some(if rng.bool() { "day" } else { "month" }.to_owned()),
            reset_value: rng.i32(50),
            reset_date: rng.i32(31),
            time_format: Some("yyyy-MM-dd HH:mm:ss".to_owned()),
        }
    }

    /// 随机填充数据源、数据集与字段。
    ///
    /// 形参 `rng`：随机源。
    fn random_datasource(rng: &mut Lcg) -> PanelDataSource {
        let field = PanelField {
            id: Some(rng.text("mtrl_")),
            name: Some(rng.text("物料")),
            r#type: Some("text".to_owned()),
            format: Some("yyyyMMdd".to_owned()),
            formula: None,
        };
        let calc = PanelField {
            id: Some(rng.text("full_")),
            name: Some(rng.text("完整名称")),
            r#type: Some("text".to_owned()),
            format: None,
            formula: Some("$P{a} + '-' + $P{b}".to_owned()),
        };
        let dataset = PanelDataset {
            id: Some(rng.text("ds_")),
            name: Some(rng.text("物料")),
            data_source_id: Some(rng.text("src_")),
            query: Some("SELECT code, name FROM mtrl WHERE code = :code".to_owned()),
            fields: vec![field],
            calc_fields: vec![calc],
        };
        PanelDataSource {
            id: Some(rng.text("src_")),
            name: Some(rng.text("生产库")),
            r#type: Some("DATABASE".to_owned()),
            jdbc_url: Some("jdbc:sqlite::memory:".to_owned()),
            username: Some("sa".to_owned()),
            password: Some("obfuscated-value".to_owned()),
            excel_path: None,
            json_url: None,
            datasets: vec![dataset],
        }
    }

    /// 随机填充面板、打印属性、组件、模板参数与数据绑定字段。
    ///
    /// 形参 `rng`：随机源。
    fn random_panel(rng: &mut Lcg) -> PrintPanel {
        let classifies = [
            "text",
            "varText",
            "barcode",
            "qrcode",
            "box",
            "circleRectangle",
            "circle",
            "ellipse",
            "line",
            "image",
        ];
        let model_count = rng.i32(4) + 1;
        let mut models = Vec::new();
        for _ in 0..model_count {
            let index = rng.i32(classifies.len() as i32) as usize;
            models.push(random_model(rng, classifies[index]));
        }
        let parameter_count = rng.i32(3) + 1;
        let parameters = (0..parameter_count)
            .map(|index| random_parameter(rng, index))
            .collect();
        PrintPanel {
            bg_color: Some("#112233".to_owned()),
            bg_image: Some("bg.png".to_owned()),
            grid_show: rng.i32(2),
            grid_size: rng.i32(10),
            paper_width: rng.f32() + 20.0,
            paper_height: rng.f32() + 20.0,
            paper_scale: rng.i32(7) + 1,
            char_set: Some("UTF-8".to_owned()),
            datasource_id: Some(rng.text("ds_")),
            datasource_name: Some(rng.text("数据源")),
            table_id: Some(rng.text("t_")),
            print_attribute: Some(PrintAttribute {
                print_copy_num: Some(rng.i32(5) + 1),
                print_paper_width: Some(rng.f32() + 20.0),
                print_paper_height: Some(rng.f32() + 20.0),
                print_left_margin: Some(rng.i32(20)),
                print_right_margin: Some(rng.i32(20)),
                print_top_margin: Some(rng.i32(20)),
                print_bottom_margin: Some(rng.i32(20)),
                print_paper_col_num: Some(rng.i32(8) + 1),
                print_paper_row_num: Some(rng.i32(8) + 1),
                print_paper_col_margin: Some(rng.i32(10)),
                print_paper_row_margin: Some(rng.i32(10)),
                print_orientation: Some(
                    if rng.bool() { "landscape" } else { "portrait" }.to_owned(),
                ),
            }),
            model_list: Some(models),
            model_parameter_list: Some(parameters),
            datasource_list: Some(vec![random_datasource(rng)]),
            query_param_list: Some(vec![PanelQueryParam {
                id: Some(rng.text("q_")),
                name: Some(rng.text("查询")),
                r#type: Some("text".to_owned()),
                default_value: Some(rng.text("MTRL-")),
            }]),
            table_head_fix: rng.i32(2),
            first_page_table_head_hidden: rng.i32(2),
            table_not_print_height: Some(rng.i32(10)),
        }
    }

    #[test]
    fn should_keep_all_panel_fields_when_json_roundtrips() {
        // 对齐源属性测试：种子化随机面板序列化后再反序列化，字段级完全等价。
        for seed in [1_u64, 42, 20_261_015] {
            let mut rng = Lcg(seed);
            let panel = random_panel(&mut rng);
            let json = serde_json::to_string(&panel).expect("面板应可序列化");
            let decoded: PrintPanel = serde_json::from_str(&json).expect("面板应可反序列化");
            assert_eq!(decoded, panel, "seed={seed}");
        }
    }

    #[test]
    fn should_keep_null_ext_props_and_optional_fields_when_roundtripping() {
        // 旧模板没有 extProps/fontVAlign 键：往返后保持 None，不被默认值填充。
        let legacy = r#"{
            "paperWidth": 60.0,
            "paperHeight": 40.0,
            "modelList": [
                {"classify": "paper", "title": "纸张", "width": 60, "height": 40},
                {"classify": "text", "title": "文本", "codeText": "CT1"}
            ],
            "modelParameterList": []
        }"#;
        let panel: PrintPanel = serde_json::from_str(legacy).expect("旧模板应可解码");
        assert!(
            panel
                .model_list
                .as_ref()
                .is_some_and(|models| models.iter().all(|model| model.ext_props.is_none()))
        );
        let json = serde_json::to_string(&panel).expect("面板应可序列化");
        let decoded: PrintPanel = serde_json::from_str(&json).expect("面板应可反序列化");
        assert_eq!(decoded, panel);
    }

    #[test]
    fn should_roundtrip_designer_document_through_save_and_load() {
        let panel = PrintPanel {
            bg_color: Some("#AABBCC".to_owned()),
            grid_show: 1,
            grid_size: 5,
            paper_width: 66.0,
            paper_height: 44.0,
            paper_scale: 2,
            char_set: Some("UTF-8".to_owned()),
            datasource_id: Some("ds".to_owned()),
            datasource_name: Some("数据源".to_owned()),
            table_id: Some("t".to_owned()),
            print_attribute: Some(PrintAttribute {
                print_copy_num: Some(2),
                print_orientation: Some("p".to_owned()),
                ..PrintAttribute::default()
            }),
            model_parameter_list: Some(vec![ModelParameter {
                id: Some("v".to_owned()),
                text: Some("变量".to_owned()),
                ..ModelParameter::default()
            }]),
            datasource_list: Some(vec![PanelDataSource {
                id: Some("s".to_owned()),
                name: Some("源".to_owned()),
                ..PanelDataSource::default()
            }]),
            query_param_list: Some(vec![PanelQueryParam {
                id: Some("q".to_owned()),
                default_value: Some("1".to_owned()),
                ..PanelQueryParam::default()
            }]),
            table_head_fix: 1,
            ..PrintPanel::default()
        };
        let mut text = model("text", 9);
        text.title = Some("文本".to_owned());
        text.code_text = Some("<div>文本</div>".to_owned());
        text.left = 5;
        text.top = 5;
        text.width = 30;
        text.height = 10;
        let mut barcode = model("barcode", 3);
        barcode.title = Some("条形码".to_owned());
        barcode.code_text = Some("123456".to_owned());
        barcode.code_format = Some("CODE_128".to_owned());
        let doc = DesignerDoc {
            panel,
            paper: paper(66, 44),
            models: vec![text.clone(), barcode.clone()],
        };

        let first = save_template(&doc, "模板", PrtToolType::OptiLabel).expect("保存应成功");
        let first_json = first.template_content.expect("模板内容应存在");
        let loaded = load_template(&first_json).expect("加载应成功");
        assert_eq!(loaded.paper.width, 66);
        assert_eq!(loaded.paper.height, 44);
        assert_eq!(loaded.models.len(), 2);
        assert_eq!(loaded.models[0].classify, text.classify);
        assert_eq!(loaded.models[0].code_text, text.code_text);
        assert_eq!(loaded.models[1].classify, barcode.classify);
        assert_eq!(loaded.models[1].code_format, barcode.code_format);
        // 保存层按位置重排 zIndex：paper=1、text=2、barcode=3。
        assert_eq!(loaded.models[0].z_index, 2);
        assert_eq!(loaded.models[1].z_index, 3);
        assert_eq!(loaded.panel.model_list, Some(loaded.models.clone()));
        assert_eq!(loaded.panel.bg_color.as_deref(), Some("#AABBCC"));
        assert_eq!(loaded.panel.paper_width, 66.0);
        assert_eq!(loaded.panel.paper_height, 44.0);
        assert_eq!(loaded.panel.paper_scale, 2);
        assert_eq!(loaded.panel.char_set.as_deref(), Some("UTF-8"));
        assert_eq!(loaded.panel.table_head_fix, 1);
        assert_eq!(
            loaded
                .panel
                .print_attribute
                .as_ref()
                .and_then(|attr| attr.print_copy_num),
            Some(2)
        );

        let second =
            save_template(&loaded, "模板", PrtToolType::OptiLabel).expect("再次保存应成功");
        assert_eq!(
            second.template_content.as_deref(),
            Some(first_json.as_str()),
            "保存-加载-保存应稳定"
        );
    }

    #[test]
    fn should_ignore_unknown_fields_and_null_lists_when_loading() {
        let json = r#"{
            "paperWidth": 60.0,
            "paperHeight": 40.0,
            "unknownTop": {"a": 1},
            "modelList": [
                {"classify": "paper", "width": 60, "height": 40},
                {"classify": "text", "title": "文本", "unknownModel": true}
            ],
            "modelParameterList": null,
            "datasourceList": null,
            "queryParamList": null
        }"#;
        let doc = load_template(json).expect("未知字段与显式 null 应可加载");
        assert_eq!(doc.models.len(), 1);
        assert_eq!(doc.models[0].classify.as_deref(), Some("text"));
        assert!(doc.models[0].ext_props.is_none());
        assert!(doc.models[0].font_v_align.is_none());
        assert_eq!(doc.panel.model_parameter_list, Some(Vec::new()));
        assert_eq!(doc.panel.datasource_list, Some(Vec::new()));
        assert_eq!(doc.panel.query_param_list, Some(Vec::new()));
    }

    #[test]
    fn should_migrate_legacy_classify_only_in_designer_load() {
        let json = r#"{
            "paperWidth": 60.0,
            "paperHeight": 40.0,
            "modelList": [
                {"classify": "paper", "title": "纸张", "left": 0, "top": 0, "width": 60, "height": 40},
                {"classify": "rect", "title": "旧矩形", "left": 5, "top": 5, "width": 20, "height": 10},
                {"classify": "roundedRect", "title": "旧圆角", "left": 8, "top": 8, "width": 20, "height": 10}
            ],
            "modelParameterList": []
        }"#;
        let doc = load_template(json).expect("旧模板应可加载");
        let classifies: Vec<&str> = doc
            .models
            .iter()
            .map(|model| model.classify.as_deref().unwrap_or_default())
            .collect();
        assert_eq!(classifies, ["box", "circleRectangle"]);

        // 打印解码器保持原词：旧词迁移只在设计器加载发生。
        let decoded = decode_json(json).expect("打印解码器应可解码");
        let print_classifies: Vec<&str> = decoded
            .model_list
            .as_ref()
            .expect("模型列表应存在")
            .iter()
            .map(|model| model.classify.as_deref().unwrap_or_default())
            .collect();
        assert_eq!(print_classifies, ["paper", "rect", "roundedRect"]);

        assert_eq!(migrate_classify("rect"), "box");
        assert_eq!(migrate_classify("roundedRect"), "circleRectangle");
        assert_eq!(migrate_classify("box"), "box");
        assert_eq!(migrate_classify(""), "");
    }

    #[test]
    fn should_extract_first_paper_and_drop_later_paper_copies() {
        let json = r#"{
            "modelList": [
                {"classify": "box", "title": "矩形"},
                {"classify": "paper", "title": "纸张", "width": 60, "height": 40},
                {"classify": "paper", "title": "重复纸", "width": 80, "height": 60},
                {"classify": "text", "title": "文本"}
            ]
        }"#;
        let doc = load_template(json).expect("模板应可加载");
        assert_eq!((doc.paper.width, doc.paper.height), (60, 40));
        let classifies: Vec<&str> = doc
            .models
            .iter()
            .map(|model| model.classify.as_deref().unwrap_or_default())
            .collect();
        assert_eq!(classifies, ["box", "text"]);
        assert_eq!(
            (doc.panel.paper_width, doc.panel.paper_height),
            (60.0, 40.0)
        );

        let draft = save_template(&doc, "模板", PrtToolType::OptiLabel).expect("保存应成功");
        let saved: PrintPanel =
            serde_json::from_str(draft.template_content.as_deref().unwrap_or_default())
                .expect("模板内容应可解析");
        let saved_models = saved.model_list.expect("模型列表应存在");
        assert_eq!(saved_models.len(), 3);
        assert_eq!(saved_models[0].classify.as_deref(), Some("paper"));
        assert_eq!(saved_models[0].width, 60);
        assert_eq!(saved_models[0].height, 40);
        assert_eq!(
            saved_models
                .iter()
                .map(|model| model.z_index)
                .collect::<Vec<_>>(),
            [1, 2, 3]
        );
    }

    #[test]
    fn should_create_default_paper_from_panel_dimensions_or_60_50() {
        let doc = load_template(
            r#"{"paperWidth": 80.0, "paperHeight": 42.0, "modelList": [{"classify": "text"}]}"#,
        )
        .expect("模板应可加载");
        assert_eq!((doc.paper.width, doc.paper.height), (80, 42));
        assert_eq!((doc.paper.left, doc.paper.top), (0, 0));
        assert_eq!(
            (doc.panel.paper_width, doc.panel.paper_height),
            (80.0, 42.0)
        );

        for json in [
            r#"{"paperWidth": 0, "paperHeight": -5, "modelList": []}"#,
            "{}",
            r#"{"modelList": null}"#,
        ] {
            let doc = load_template(json).expect("模板应可加载");
            assert_eq!(
                (doc.paper.width, doc.paper.height),
                (DEFAULT_PAPER_WIDTH, DEFAULT_PAPER_HEIGHT),
                "json={json}"
            );
            assert_eq!(
                (doc.panel.paper_width, doc.panel.paper_height),
                (DEFAULT_PAPER_WIDTH as f32, DEFAULT_PAPER_HEIGHT as f32),
                "json={json}"
            );
        }
    }

    #[test]
    fn should_reject_invalid_template_content_with_business_error() {
        for content in [
            "",
            "  \n\t ",
            "[]",
            "\"hello\"",
            "123",
            "{\"paperWidth\": ",
            "{\"gridSize\": \"5\"}",
        ] {
            let error = load_template(content).expect_err("非法模板应失败");
            assert!(
                error.to_string().starts_with(LOAD_ERROR_PREFIX),
                "content={content:?}, error={error}"
            );
            assert!(
                matches!(error, AppError::Business(..)),
                "解析失败应为业务错误: {error}"
            );
        }
    }

    #[test]
    fn should_save_paper_first_with_sequential_z_index() {
        let mut box_model = model("box", 99);
        box_model.title = Some("矩形".to_owned());
        let mut paper_copy = paper(10, 10);
        paper_copy.z_index = 42;
        let mut text = model("text", -5);
        text.title = Some("文本".to_owned());
        let doc = DesignerDoc {
            panel: PrintPanel {
                paper_width: 1.0,
                paper_height: 2.0,
                bg_color: Some("#FF0000".to_owned()),
                ..PrintPanel::default()
            },
            paper: {
                let mut value = paper(66, 44);
                value.title = Some("纸张".to_owned());
                value
            },
            models: vec![box_model, paper_copy, text],
        };
        let before = doc.clone();
        let draft = save_template(&doc, "标签模板", PrtToolType::OptiLabel).expect("保存应成功");
        assert_eq!(doc, before, "保存不得修改设计器文档");
        assert_eq!(draft.id, None);
        assert_eq!(draft.name, "标签模板");
        assert_eq!(draft.engine_type, PrtToolType::OptiLabel);
        assert_eq!(
            (draft.paper_width, draft.paper_height),
            (Some(66), Some(44))
        );
        assert_eq!(draft.remark, None);

        let panel: PrintPanel =
            serde_json::from_str(draft.template_content.as_deref().unwrap_or_default())
                .expect("模板内容应可解析");
        assert_eq!((panel.paper_width, panel.paper_height), (66.0, 44.0));
        assert_eq!(panel.bg_color.as_deref(), Some("#FF0000"));
        let list = panel.model_list.expect("模型列表应存在");
        let classifies: Vec<&str> = list
            .iter()
            .map(|model| model.classify.as_deref().unwrap_or_default())
            .collect();
        assert_eq!(classifies, ["paper", "box", "text"]);
        assert_eq!(
            list.iter().map(|model| model.z_index).collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert_eq!((list[0].width, list[0].height), (66, 44));
        assert_eq!(list[0].title.as_deref(), Some("纸张"));
    }

    #[test]
    fn should_fallback_non_positive_paper_sizes_to_60_50_on_save() {
        let doc = DesignerDoc {
            panel: PrintPanel::default(),
            paper: paper(0, -3),
            models: Vec::new(),
        };
        let draft = save_template(&doc, "模板", PrtToolType::Zpl).expect("保存应成功");
        assert_eq!(
            (draft.paper_width, draft.paper_height),
            (Some(DEFAULT_PAPER_WIDTH), Some(DEFAULT_PAPER_HEIGHT))
        );
        let panel: PrintPanel =
            serde_json::from_str(draft.template_content.as_deref().unwrap_or_default())
                .expect("模板内容应可解析");
        assert_eq!(
            (panel.paper_width, panel.paper_height),
            (DEFAULT_PAPER_WIDTH as f32, DEFAULT_PAPER_HEIGHT as f32)
        );
        let list = panel.model_list.expect("模型列表应存在");
        assert_eq!((list[0].width, list[0].height), (60, 50));
    }

    #[test]
    fn should_normalize_lists_and_emit_camel_case_null_fields_when_saving() {
        let doc = DesignerDoc {
            panel: PrintPanel::default(),
            paper: paper(60, 50),
            models: Vec::new(),
        };
        let json = serialize_panel(&doc).expect("序列化应成功");
        let value: Value = serde_json::from_str(&json).expect("输出应为合法 JSON");
        let object = value.as_object().expect("面板应为对象");
        assert!(object.contains_key("paperWidth"));
        assert!(!object.contains_key("paper_width"));
        assert!(object.contains_key("firstPageTableHeadHidden"));
        assert_eq!(value["paperWidth"].as_f64(), Some(60.0));
        assert_eq!(
            value["modelList"].as_array().map(Vec::len),
            Some(1),
            "纸张应置首"
        );
        assert_eq!(
            value["modelParameterList"].as_array().map(Vec::len),
            Some(0)
        );
        assert_eq!(value["datasourceList"].as_array().map(Vec::len), Some(0));
        assert_eq!(value["queryParamList"].as_array().map(Vec::len), Some(0));
        // Jackson 默认输出 null，Rust serde 同样保留 null 字段。
        assert!(value["printAttribute"].is_null());
        assert!(value["bgColor"].is_null());
        // 模型字段同样使用 camelCase。
        let model = &value["modelList"][0];
        let model_object = model.as_object().expect("模型应为对象");
        assert!(model_object.contains_key("isFix"));
        assert!(!model_object.contains_key("is_fix"));
        assert_eq!(model["classify"].as_str(), Some("paper"));
        assert_eq!(model["zIndex"].as_i64(), Some(1));
    }

    #[test]
    fn should_create_blank_document_like_source_constructor() {
        let doc = DesignerDoc::new_blank();
        assert_eq!(doc.panel.paper_scale, 1);
        assert_eq!(doc.panel.char_set.as_deref(), Some("UTF-8"));
        assert_eq!(doc.panel.grid_show, 1);
        assert_eq!(doc.panel.grid_size, 5);
        assert_eq!(doc.panel.paper_width, DEFAULT_PAPER_WIDTH as f32);
        assert_eq!(doc.panel.paper_height, DEFAULT_PAPER_HEIGHT as f32);
        assert_eq!(doc.panel.model_list, Some(Vec::new()));
        assert_eq!(doc.panel.model_parameter_list, Some(Vec::new()));
        assert_eq!(doc.panel.datasource_list, Some(Vec::new()));
        assert_eq!(doc.panel.query_param_list, Some(Vec::new()));
        assert_eq!(doc.paper.classify.as_deref(), Some("paper"));
        assert_eq!(
            (
                doc.paper.left,
                doc.paper.top,
                doc.paper.width,
                doc.paper.height
            ),
            (0, 0, DEFAULT_PAPER_WIDTH, DEFAULT_PAPER_HEIGHT)
        );
        assert_eq!(doc.paper.title, None);
        assert!(doc.models.is_empty());
    }
}
