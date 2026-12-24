//! 打印模板模型：对齐源 `print.common.PrintAttribute` 与 `print.common.printtpl` 下的模板 DTO。
//!
//! 核心逻辑：字段与源 Java 声明一一对应——包装类型（`Integer`/`Float`/`String`/`List`/`Map`）
//! 未初始化时为空，映射 `Option`；基本类型默认 0/false。序列化使用 `camelCase` 且不跳过
//! `null`（Jackson 默认输出 null），列表字段按源 `new ArrayList<>()` 的默认值输出 `[]`。
//! 设计意图：模型层只承载模板数据与最小纯函数（按 top 排序、打印标记判定、缩放兜底），
//! 不引入任何渲染或指令生成逻辑；未知 JSON 字段忽略、缺省键取默认值，保证三解码器复用。

use std::cmp::Ordering;
use std::collections::BTreeMap;

use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;

use crate::javacompat::str::java_is_blank;

/// 反序列化基本类型：JSON/YAML `null` 归一为该类型的默认值。
///
/// 这是模型层的显式容错（`isFix: null` 解为 0）；Jackson 3 默认
/// `FAIL_ON_NULL_FOR_PRIMITIVES=true`，会把 `null`→primitive 视为错误，差异登记于
/// `docs/parity/README.md`（P-58）。缺省键由结构体级 `#[serde(default)]` 处理。
///
/// 形参 `deserializer`：待读取的反序列化器。
fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// 打印属性：打印任务的纸张与布局参数。
///
/// 源实现全部使用包装类型且无初值，因此所有字段均为 `Option`，缺省或 JSON `null` 时为 `None`。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PrintAttribute {
    /// 打印份数。
    pub print_copy_num: Option<i32>,
    /// 纸张宽度。
    pub print_paper_width: Option<f32>,
    /// 纸张高度。
    pub print_paper_height: Option<f32>,
    /// 左边距。
    pub print_left_margin: Option<i32>,
    /// 右边距。
    pub print_right_margin: Option<i32>,
    /// 上边距。
    pub print_top_margin: Option<i32>,
    /// 下边距。
    pub print_bottom_margin: Option<i32>,
    /// 列数。
    pub print_paper_col_num: Option<i32>,
    /// 行数。
    pub print_paper_row_num: Option<i32>,
    /// 列间距。
    pub print_paper_col_margin: Option<i32>,
    /// 行间距。
    pub print_paper_row_margin: Option<i32>,
    /// 打印方向：`"p"` 为纵向，其余值均按横向处理。
    pub print_orientation: Option<String>,
}

impl PrintAttribute {
    /// 返回左边距，缺省（`None`）视为 0。
    pub fn margin_left_or_zero(&self) -> i32 {
        self.print_left_margin.unwrap_or(0)
    }

    /// 返回上边距，缺省（`None`）视为 0。
    pub fn margin_top_or_zero(&self) -> i32 {
        self.print_top_margin.unwrap_or(0)
    }
}

/// 打印模板面板：整个标签模板的页面属性与组件/参数/数据源列表。
///
/// 源实现中四个列表字段未初始化时为 null，故保持 `Option<Vec<_>>`，与数据源内部
/// 默认为空列表的 `Vec` 字段区分。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PrintPanel {
    /// 背景颜色。
    pub bg_color: Option<String>,
    /// 背景图片路径。
    pub bg_image: Option<String>,
    /// 网格显示标识（0/1）。
    pub grid_show: i32,
    /// 网格大小。
    pub grid_size: i32,
    /// 页面宽度（毫米）。
    pub paper_width: f32,
    /// 页面高度（毫米）。
    pub paper_height: f32,
    /// 页面缩放比例；0 表示按 1 处理（见 [`PrintPanel::effective_scale`]）。
    pub paper_scale: i32,
    /// 字符编码。
    pub char_set: Option<String>,
    /// 数据源 ID。
    pub datasource_id: Option<String>,
    /// 数据源名称。
    pub datasource_name: Option<String>,
    /// 表格 ID。
    pub table_id: Option<String>,
    /// 打印属性配置；缺省为 null。
    pub print_attribute: Option<PrintAttribute>,
    /// 模板内组件列表；缺省为 null。
    pub model_list: Option<Vec<PrintModel>>,
    /// 模板参数列表；缺省为 null。
    pub model_parameter_list: Option<Vec<ModelParameter>>,
    /// 数据源列表（模板自包含的 DB/Excel/JSON_URL 及其数据集/字段）；缺省为 null。
    pub datasource_list: Option<Vec<PanelDataSource>>,
    /// 查询参数列表（数据集取数语句中的 `:param` 过滤条件）；缺省为 null。
    pub query_param_list: Option<Vec<PanelQueryParam>>,
    /// 表头固定行数。
    pub table_head_fix: i32,
    /// 首页表头是否隐藏（0/1）。
    pub first_page_table_head_hidden: i32,
    /// 表格不打印高度；缺省为 null。
    pub table_not_print_height: Option<i32>,
}

impl PrintPanel {
    /// 返回有效缩放比例：`paper_scale == 0` 时按 1 处理。
    ///
    /// 调用方（分页与坐标换算）以此作为除法分母，因此结果恒大于等于 1 或为负值，
    /// 不会出现 0 分母。
    pub fn effective_scale(&self) -> i32 {
        if self.paper_scale == 0 {
            1
        } else {
            self.paper_scale
        }
    }
}

/// 打印模型元素：模板中的一个组件（text/barcode/qrcode/image/table 等）。
///
/// 字段逐项对齐源声明：包装类型为 `Option`，基本类型保持 0/false 默认。
/// 注意：本类型 derive `PartialEq` 仅按字段值比较，供测试与比较使用，不作为业务判定；
/// 源实现未重写 `equals/hashCode`，保持对象身份语义（同一实例即同一业务组件），两者不同。
/// 源实现的 `equals` 不参与排序契约，组件坐标可变，严禁以坐标定义身份比较。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PrintModel {
    /// 组件类型分类（image/text/barcode/qrcode/table 等）。
    pub classify: Option<String>,
    /// 组件标题。
    pub title: Option<String>,
    /// 是否位于表格内。
    pub in_table: bool,
    /// 条码/二维码的编码内容文本。
    pub code_text: Option<String>,
    /// Z 轴层级，控制绘制顺序。
    pub z_index: i32,
    /// 条码/二维码格式（如 CODE_128、EAN_13、QR_CODE）。
    pub code_format: Option<String>,
    /// 条码/二维码宽度。
    pub code_width: i32,
    /// 条码/二维码高度。
    pub code_height: i32,
    /// 二维码纠错等级（L/M/Q/H）。
    pub qr_error_level: Option<String>,
    /// 旋转角度（度）。
    pub rotate: i32,
    /// 条码下方文字大小。
    pub code_text_size: i32,
    /// 条码下方文字字体。
    pub qr_code_text_font: Option<String>,
    /// 边框宽度（像素）。
    pub border_width: i32,
    /// 边框是否为实线。
    pub border_line_solid: bool,
    /// 边框颜色。
    pub border_color: Option<String>,
    /// 组件宽度。
    pub width: i32,
    /// 组件高度。
    pub height: i32,
    /// 组件距顶部偏移。
    pub top: i32,
    /// 组件距左侧偏移。
    pub left: i32,
    /// 背景颜色。
    pub background: Option<String>,
    /// 是否显示边框。
    pub border: bool,
    /// 是否可编辑字体。
    pub font_edit: bool,
    /// 字体是否加粗。
    pub font_bold: bool,
    /// 字体是否斜体。
    pub font_italic: bool,
    /// 字体是否下划线。
    pub font_underline: bool,
    /// 字体颜色。
    pub font_color: Option<String>,
    /// 字体族（如宋体、Arial）。
    pub font_family: Option<String>,
    /// 字体大小。
    pub font_size: f32,
    /// 文本水平对齐方式（left/center/right）。
    pub font_align: Option<String>,
    /// 文本垂直对齐方式（top/center/bottom）；null 由消费点视为 top。
    pub font_v_align: Option<String>,
    /// 行高。
    pub line_height: f32,
    /// 字间距。
    pub letter_spacing: f32,
    /// 预值（上一次打印的值）。
    pub pre_value: Option<String>,
    /// 是否需要打印标识：空白或 `"Y"` 打印，其余值跳过（见 [`should_skip_print`]）。
    pub need_print: Option<String>,
    /// 是否固定组件（0=否）。
    #[serde(deserialize_with = "deserialize_null_default")]
    pub is_fix: i32,
    /// 表格文本首次显示列索引。
    pub table_text_first_show: Option<i32>,
    /// 条码文字填充类型。
    pub bar_code_font_padding_type: i32,
    /// 报表类控件专有属性袋；普通组件为 null，模型层不校验键。
    pub ext_props: Option<BTreeMap<String, String>>,
}

impl PrintModel {
    /// 按纵向位置（`top`）比较两个组件的绘制顺序。
    ///
    /// 对齐源 `Integer.compare(top, other.top)` 的三态语义；`top` 相同返回 `Equal`，
    /// 但不代表同一组件（身份语义见类型说明）。
    ///
    /// 形参 `other`：待比较的目标组件。
    pub fn compare_to(&self, other: &Self) -> Ordering {
        self.top.cmp(&other.top)
    }
}

/// 打印模板参数：数据源参数的元信息，用于 `$P{}` / `$T{}` 匹配与格式化。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ModelParameter {
    /// 参数唯一标识，用于匹配 `$P{}` / `$T{}` 中的键名。
    pub id: Option<String>,
    /// 参数显示文本。
    pub text: Option<String>,
    /// 参数图标标识。
    pub icon: Option<String>,
    /// 父级参数 ID，用于参数层级关联。
    pub parent_id: Option<String>,
    /// 参数当前值。
    pub value: Option<String>,
    /// 参数预值（上一次的值）。
    pub pre_value: Option<String>,
    /// 特效列表；缺省为 null。
    pub fx: Option<Vec<String>>,
    /// 图层列表；缺省为 null。
    pub layer: Option<Vec<String>>,
    /// 自动递增类型标识。
    pub auto_add: Option<String>,
    /// 自动递增的步长数值。
    pub add_number: i32,
    /// 自动重置类型标识。
    pub auto_reset: Option<String>,
    /// 自动重置的目标值。
    pub reset_value: i32,
    /// 自动重置的日期周期。
    pub reset_date: i32,
    /// 时间格式化模式串（如 `yyyy-MM-dd HH:mm:ss`）。
    pub time_format: Option<String>,
}

/// 面板数据源：模板自包含的取数配置（DATABASE/EXCEL/JSON_URL）。
///
/// `datasets` 在源实现中初始化为空列表，故使用 `Vec`，缺省或 JSON null 时为空列表。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PanelDataSource {
    /// 内部唯一标识（UUID 前缀形式，不作为 `$P{}` 引用名）。
    pub id: Option<String>,
    /// 显示名称。
    pub name: Option<String>,
    /// 类型：DATABASE/EXCEL/JSON_URL。
    #[serde(rename = "type")]
    pub r#type: Option<String>,
    /// JDBC URL（DATABASE）。
    pub jdbc_url: Option<String>,
    /// 数据库用户名（DATABASE）。
    pub username: Option<String>,
    /// 数据库密码（DATABASE，可逆混淆存储）。
    pub password: Option<String>,
    /// Excel 文件绝对路径（EXCEL）。
    pub excel_path: Option<String>,
    /// JSON URL（JSON_URL，仅 http/https）。
    pub json_url: Option<String>,
    /// 数据源下的数据集列表，默认为空列表。
    #[serde(deserialize_with = "deserialize_null_default")]
    pub datasets: Vec<PanelDataset>,
}

/// 面板数据集：数据源下的一个取数单元。
///
/// `fields`/`calc_fields` 在源实现中初始化为空列表，故使用 `Vec`。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PanelDataset {
    /// 内部唯一标识（不作为 `$P{}` 引用名）。
    pub id: Option<String>,
    /// 显示名称。
    pub name: Option<String>,
    /// 所属数据源 ID。
    pub data_source_id: Option<String>,
    /// 取数表达式：SQL 语句 / Excel sheet 名 / JSON jpath。
    pub query: Option<String>,
    /// 普通字段列表，默认为空列表。
    #[serde(deserialize_with = "deserialize_null_default")]
    pub fields: Vec<PanelField>,
    /// 计算字段列表，默认为空列表。
    #[serde(deserialize_with = "deserialize_null_default")]
    pub calc_fields: Vec<PanelField>,
}

/// 面板数据字段：数据集内的普通字段或计算字段。
///
/// `id` 即模板中 `$P{id}` 的引用名；普通字段 `formula` 为 null，计算字段通过公式取值。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PanelField {
    /// 字段唯一标识（`$P{id}` 引用名）。
    pub id: Option<String>,
    /// 显示名称。
    pub name: Option<String>,
    /// 数据类型：text/number/date/datetime/boolean。
    #[serde(rename = "type")]
    pub r#type: Option<String>,
    /// 显示格式；可为 null（如日期模式串）。
    pub format: Option<String>,
    /// 计算字段公式；普通字段为 null。
    pub formula: Option<String>,
}

/// 面板查询参数：数据集取数语句中 `:param` 占位符的取值定义。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PanelQueryParam {
    /// 唯一标识（对应取数语句中的 `:param` 参数名）。
    pub id: Option<String>,
    /// 显示名称。
    pub name: Option<String>,
    /// 参数类型：text/number/date/datetime/boolean/dropdown。
    #[serde(rename = "type")]
    pub r#type: Option<String>,
    /// 默认值。
    pub default_value: Option<String>,
}

/// 判断组件是否应在输出阶段跳过。
///
/// 语义与源实现一致：`need_print` 为 null 或 Java 空白（含空串、全角空格）时不跳过；
/// 非空白且不恰为 `"Y"` 的任意其他值（`" Y "`、`"y"`、`"N"` 等）跳过，不做裁剪。
///
/// 形参 `model`：待判定的打印组件。
pub fn should_skip_print(model: &PrintModel) -> bool {
    let Some(need_print) = model.need_print.as_deref() else {
        return false;
    };
    if java_is_blank(need_print) {
        return false;
    }
    need_print != "Y"
}

#[cfg(test)]
mod tests {
    use std::cmp::Ordering;

    use super::{
        ModelParameter, PanelDataSource, PanelDataset, PanelField, PanelQueryParam, PrintAttribute,
        PrintModel, PrintPanel, should_skip_print,
    };

    #[test]
    fn should_compare_models_by_top_and_skip_print_need_print() {
        let lower = PrintModel {
            top: 10,
            ..PrintModel::default()
        };
        let higher = PrintModel {
            top: 20,
            ..PrintModel::default()
        };
        assert_eq!(lower.compare_to(&higher), Ordering::Less);
        assert_eq!(higher.compare_to(&lower), Ordering::Greater);
        assert_eq!(lower.compare_to(&lower), Ordering::Equal);

        // 空白或缺失 → 不跳过；仅大写 "Y" 打印；其余（含 "y"、"N"、带空白的 "Y"）跳过。
        let cases = [
            (None, false),
            (Some(""), false),
            (Some(" \t\u{3000}"), false),
            (Some("Y"), false),
            (Some("y"), true),
            (Some("N"), true),
            (Some("YY"), true),
            (Some(" Y "), true),
        ];
        for (need_print, expected_skip) in cases {
            let model = PrintModel {
                need_print: need_print.map(str::to_owned),
                ..PrintModel::default()
            };
            assert_eq!(
                should_skip_print(&model),
                expected_skip,
                "need_print={need_print:?}"
            );
        }

        let panel = PrintPanel::default();
        assert_eq!(panel.effective_scale(), 1);
        let panel = PrintPanel {
            paper_scale: 3,
            ..PrintPanel::default()
        };
        assert_eq!(panel.effective_scale(), 3);
    }

    #[test]
    fn should_expose_optional_margins_and_default_lists() {
        let attribute = PrintAttribute::default();
        assert_eq!(attribute.margin_left_or_zero(), 0);
        assert_eq!(attribute.margin_top_or_zero(), 0);
        let attribute = PrintAttribute {
            print_left_margin: Some(4),
            print_top_margin: Some(5),
            ..PrintAttribute::default()
        };
        assert_eq!(attribute.margin_left_or_zero(), 4);
        assert_eq!(attribute.margin_top_or_zero(), 5);

        // 数据源与数据集内部列表默认空列表，而非 null；面板的四个列表仍为 Option。
        assert!(PanelDataSource::default().datasets.is_empty());
        assert!(PanelDataset::default().fields.is_empty());
        assert!(PanelDataset::default().calc_fields.is_empty());
        assert_eq!(PrintPanel::default().model_list, None);
        assert_eq!(PrintPanel::default().model_parameter_list, None);
        assert_eq!(PrintPanel::default().datasource_list, None);
        assert_eq!(PrintPanel::default().query_param_list, None);
        assert_eq!(ModelParameter::default().fx, None);
        assert_eq!(PanelField::default().r#type, None);
        assert_eq!(PanelQueryParam::default().default_value, None);
        assert_eq!(PrintModel::default().ext_props, None);
    }
}
