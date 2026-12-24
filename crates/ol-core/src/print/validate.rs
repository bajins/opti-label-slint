//! 设计器保存前模板结构校验：纸张尺寸、动态表格唯一性与表格内组件边界。
//!
//! 校验顺序与源 Java 一致，先纸张、再额外表格、最后按组件顺序检查表格归属；
//! 本模块只读模型并返回可直接展示的中文错误，不做 UI 交互或状态修改。

use crate::javacompat::floatdec::java_float_to_string;
use crate::javacompat::str::java_is_blank;
use crate::print::model::{PrintModel, PrintPanel};

/// 校验错误定位：纸张或 `models` 中指定下标的组件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValidationTarget {
    /// 纸张级错误。
    Paper,
    /// 组件级错误，数值为传入组件切片下标。
    Model(usize),
}

/// 一条保存前校验错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationError {
    /// 错误关联目标。
    pub target: ValidationTarget,
    /// 面向用户的中文错误提示。
    pub message: String,
}

/// 执行模板保存前结构校验，返回按源顺序排列的全部错误。
///
/// 形参 `panel`：面板，预留给后续面板级规则，当前不读取；
/// 形参 `paper`：纸张模型，仅表示纸张错误定位参数已提供；
/// 形参 `models`：不含纸张的全部组件，顺序用于错误定位；
/// 形参 `paper_w`：纸张宽度（毫米）；
/// 形参 `paper_h`：纸张高度（毫米）。
pub fn validate_save(
    _panel: Option<&PrintPanel>,
    _paper: Option<&PrintModel>,
    models: &[PrintModel],
    paper_w: f32,
    paper_h: f32,
) -> Vec<ValidationError> {
    let mut errors = Vec::new();
    if paper_w <= 0.0 || paper_h <= 0.0 {
        errors.push(ValidationError {
            target: ValidationTarget::Paper,
            message: format!(
                "纸张宽高必须大于 0（当前 {}×{}mm）",
                java_float_to_string(paper_w),
                java_float_to_string(paper_h)
            ),
        });
    }

    let tables: Vec<(usize, &PrintModel)> = models
        .iter()
        .enumerate()
        .filter(|(_, model)| model.classify.as_deref() == Some("table"))
        .collect();
    // 首个表格作为数据绑定目标，从第二个起逐个报告，目标使用原组件下标。
    for &(index, _) in tables.iter().skip(1) {
        errors.push(ValidationError {
            target: ValidationTarget::Model(index),
            message: "模板只允许一个动态表格".to_owned(),
        });
    }
    let table = tables.first().map(|(_, model)| *model);
    for (index, model) in models.iter().enumerate() {
        if model.classify.as_deref() == Some("table") {
            continue;
        }
        let uses_token = model
            .code_text
            .as_deref()
            .is_some_and(|text| text.contains("$T{"));
        if !model.in_table && !uses_token {
            continue;
        }
        // 同时标记和使用表变量时，提示优先指向更具体的表变量。
        let reason = if uses_token {
            "使用了表变量 $T{}"
        } else {
            "标记为表格内组件"
        };
        let title = title_of(model);
        let message = match table {
            None => Some(format!("组件「{title}」{reason}，但模板没有表格")),
            Some(table) if !is_fully_inside(model, table) => {
                Some(format!("组件「{title}」{reason}，必须完全位于表格内"))
            }
            Some(_) => None,
        };
        if let Some(message) = message {
            errors.push(ValidationError {
                target: ValidationTarget::Model(index),
                message,
            });
        }
    }
    errors
}

/// 判断组件矩形是否完全位于表格矩形内，四边均允许重合。
///
/// 形参 `model`：待检查组件；
/// 形参 `table`：目标动态表格。
fn is_fully_inside(model: &PrintModel, table: &PrintModel) -> bool {
    model.left >= table.left
        && model.top >= table.top
        && model.left + model.width <= table.left + table.width
        && model.top + model.height <= table.top + table.height
}

/// 返回组件展示名：优先非空白标题，再回退非空白分类，最后使用未命名组件。
///
/// 形参 `model`：待取名的组件。
fn title_of(model: &PrintModel) -> &str {
    if let Some(title) = model.title.as_deref()
        && !java_is_blank(title)
    {
        return title;
    }
    model
        .classify
        .as_deref()
        .filter(|classify| !java_is_blank(classify))
        .unwrap_or("未命名组件")
}

#[cfg(test)]
mod tests {
    use super::{ValidationError, ValidationTarget, validate_save};
    use crate::print::model::PrintModel;

    /// 构造带标题的表格内文本组件。
    ///
    /// 形参 `title`：组件标题；
    /// 形参 `left`：组件左坐标；
    /// 形参 `top`：组件上坐标；
    /// 形参 `width`：组件宽度；
    /// 形参 `height`：组件高度。
    fn in_table_model(title: &str, left: i32, top: i32, width: i32, height: i32) -> PrintModel {
        PrintModel {
            classify: Some("text".to_owned()),
            title: Some(title.to_owned()),
            in_table: true,
            left,
            top,
            width,
            height,
            ..PrintModel::default()
        }
    }

    /// 构造 100×100、原点为 (10,20) 的表格。
    fn table() -> PrintModel {
        PrintModel {
            classify: Some("table".to_owned()),
            left: 10,
            top: 20,
            width: 100,
            height: 100,
            ..PrintModel::default()
        }
    }

    #[test]
    fn should_validate_paper_size_with_java_float_text() {
        for (width, height, expected) in [
            (0.0, 0.0, "纸张宽高必须大于 0（当前 0.0×0.0mm）"),
            (60.0, -1.0, "纸张宽高必须大于 0（当前 60.0×-1.0mm）"),
        ] {
            let errors = validate_save(None, None, &[], width, height);
            assert_eq!(
                errors,
                vec![ValidationError {
                    target: ValidationTarget::Paper,
                    message: expected.to_owned(),
                }]
            );
        }
        assert!(validate_save(None, None, &[], 60.0, 50.0).is_empty());
    }

    #[test]
    fn should_report_each_extra_table_from_second() {
        let models = vec![table(), table(), table()];
        let errors = validate_save(None, None, &models, 60.0, 50.0);
        assert_eq!(
            errors,
            vec![
                ValidationError {
                    target: ValidationTarget::Model(1),
                    message: "模板只允许一个动态表格".to_owned(),
                },
                ValidationError {
                    target: ValidationTarget::Model(2),
                    message: "模板只允许一个动态表格".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn should_accept_components_inside_table_including_edges() {
        let models = vec![
            table(),
            in_table_model("左上", 10, 20, 10, 10),
            in_table_model("右下", 100, 110, 10, 10),
        ];
        assert!(validate_save(None, None, &models, 60.0, 50.0).is_empty());
    }

    #[test]
    fn should_reject_components_crossing_each_table_edge() {
        for model in [
            in_table_model("越左", 9, 20, 10, 10),
            in_table_model("越右", 101, 20, 10, 10),
            in_table_model("越上", 10, 19, 10, 10),
            in_table_model("越下", 10, 111, 10, 10),
        ] {
            let title = model.title.clone().unwrap_or_default();
            let models = vec![table(), model];
            assert_eq!(
                validate_save(None, None, &models, 60.0, 50.0),
                vec![ValidationError {
                    target: ValidationTarget::Model(1),
                    message: format!("组件「{title}」标记为表格内组件，必须完全位于表格内"),
                }]
            );
        }
    }

    #[test]
    fn should_require_table_for_marked_component() {
        let model = in_table_model("文本", 0, 0, 10, 10);
        assert_eq!(
            validate_save(None, None, &[model], 60.0, 50.0),
            vec![ValidationError {
                target: ValidationTarget::Model(0),
                message: "组件「文本」标记为表格内组件，但模板没有表格".to_owned(),
            }]
        );
    }

    #[test]
    fn should_detect_token_without_in_table_flag_and_prefer_token_reason() {
        for in_table in [false, true] {
            let model = PrintModel {
                classify: Some("text".to_owned()),
                title: Some("变量".to_owned()),
                in_table,
                code_text: Some("$T{name}".to_owned()),
                left: 0,
                top: 0,
                width: 10,
                height: 10,
                ..PrintModel::default()
            };
            assert_eq!(
                validate_save(None, None, &[table(), model], 60.0, 50.0),
                vec![ValidationError {
                    target: ValidationTarget::Model(1),
                    message: "组件「变量」使用了表变量 $T{}，必须完全位于表格内".to_owned(),
                }]
            );
        }
    }

    #[test]
    fn should_fall_back_to_classify_then_unnamed_for_blank_titles() {
        let classified = PrintModel {
            title: Some(" \t\u{3000}".to_owned()),
            classify: Some("qrcode".to_owned()),
            code_text: Some("$T{x}".to_owned()),
            ..PrintModel::default()
        };
        let unnamed = PrintModel {
            title: Some(" ".to_owned()),
            classify: Some("\u{3000}".to_owned()),
            code_text: Some("$T{x}".to_owned()),
            ..PrintModel::default()
        };
        assert_eq!(
            validate_save(None, None, &[classified, unnamed], 60.0, 50.0),
            vec![
                ValidationError {
                    target: ValidationTarget::Model(0),
                    message: "组件「qrcode」使用了表变量 $T{}，但模板没有表格".to_owned(),
                },
                ValidationError {
                    target: ValidationTarget::Model(1),
                    message: "组件「未命名组件」使用了表变量 $T{}，但模板没有表格".to_owned(),
                },
            ]
        );
    }
}
