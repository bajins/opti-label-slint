//! 下拉选项纯逻辑：忽略大小写过滤、按编码精确查找与供应商显示文案。
//!
//! 过滤与查找与界面无关，供可搜索下拉与供应商选择控件复用；匹配语义复用
//! `javacompat` 中的忽略大小写包含判断。

#![allow(dead_code)] // 生产路径由任务 13/14/17/19 接入，接入后必须移除本临时 allow。

use ol_core::javacompat::str::contains_ignore_case;
use ol_core::model::OcrLabelSup;

/// 下拉选项：`value` 为业务值，`label` 为界面展示文案。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComboItem {
    /// 业务值。
    pub value: String,
    /// 展示文案。
    pub label: String,
}

/// 按关键字过滤下拉选项，返回匹配项在原数组中的下标。
///
/// 形参 `items`：全部下拉选项；
/// 形参 `query`：搜索关键字；为空时返回全部下标。
pub fn filter_combo_items(items: &[ComboItem], query: &str) -> Vec<usize> {
    if query.is_empty() {
        return (0..items.len()).collect();
    }
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            contains_ignore_case(&item.label, query) || contains_ignore_case(&item.value, query)
        })
        .map(|(index, _)| index)
        .collect()
}

/// 按业务值精确查找下拉选项。
///
/// 形参 `items`：全部下拉选项；
/// 形参 `value`：待匹配的业务值。
pub fn find_item_by_value<'a>(items: &'a [ComboItem], value: &str) -> Option<&'a ComboItem> {
    items.iter().find(|item| item.value == value)
}

/// 生成供应商下拉显示文案，格式为「名称 (编码)」。
///
/// 形参 `sup`：供应商实体。
pub fn sup_display(sup: &OcrLabelSup) -> String {
    format!("{} ({})", sup.name, sup.code)
}

/// 把供应商实体转换为下拉选项：值为编码，标签为显示文案。
///
/// 形参 `sup`：供应商实体。
pub fn sup_combo_item(sup: &OcrLabelSup) -> ComboItem {
    ComboItem {
        value: sup.code.clone(),
        label: sup_display(sup),
    }
}

#[cfg(test)]
mod tests {
    use super::{ComboItem, filter_combo_items, find_item_by_value, sup_combo_item, sup_display};
    use ol_core::model::OcrLabelSup;

    fn item(value: &str, label: &str) -> ComboItem {
        ComboItem {
            value: value.to_owned(),
            label: label.to_owned(),
        }
    }

    fn sup() -> OcrLabelSup {
        OcrLabelSup {
            id: 7,
            code: "SUP-1".to_owned(),
            name: "示例供应商".to_owned(),
            enabled: true,
            remark: None,
            created_by: "admin".to_owned(),
            created_at: "2026-01-01 00:00:00".to_owned(),
            updated_by: "admin".to_owned(),
            updated_at: "2026-01-01 00:00:00".to_owned(),
        }
    }

    #[test]
    fn should_filter_combo_items_by_label_or_value_ignore_case() {
        let items = vec![
            item("SUP-1", "华东供应商"),
            item("SUP-2", "华北供应商"),
            item("ABC-9", "Alpha Labels"),
        ];

        assert_eq!(filter_combo_items(&items, ""), vec![0, 1, 2]);
        assert_eq!(filter_combo_items(&items, "sup"), vec![0, 1]);
        assert_eq!(filter_combo_items(&items, "华北"), vec![1]);
        assert_eq!(filter_combo_items(&items, "alpha"), vec![2]);
        assert_eq!(filter_combo_items(&items, "abc-9"), vec![2]);
        assert!(filter_combo_items(&items, "missing").is_empty());
    }

    #[test]
    fn should_resolve_selected_code_exactly() {
        let items = vec![item("SUP-1", "华东供应商"), item("SUP-2", "华北供应商")];

        assert_eq!(find_item_by_value(&items, "SUP-1"), Some(&items[0]));
        assert_eq!(find_item_by_value(&items, "sup-1"), None);
        assert_eq!(find_item_by_value(&items, ""), None);
    }

    #[test]
    fn should_format_supplier_display_and_combo_item() {
        let supplier = sup();
        assert_eq!(sup_display(&supplier), "示例供应商 (SUP-1)");

        let combo = sup_combo_item(&supplier);
        assert_eq!(combo.value, "SUP-1");
        assert_eq!(combo.label, sup_display(&supplier));
    }
}
