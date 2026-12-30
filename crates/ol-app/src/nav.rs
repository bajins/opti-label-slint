//! 主界面导航树：页面标识、分组结构与角色权限过滤。
//!
//! 导航树是纯数据：分组与页面按固定顺序声明，管理员专属页面在操作员登录时
//! 直接从树中移除；搜索复用同一棵树，保证权限过滤后不会出现不可访问的页面。

use ol_core::javacompat::str::java_trim;
use ol_core::model::Role;
use pinyin::ToPinyin;

/// 主界面页面标识；编号同时用于 Slint 侧页面属性传递。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PageId {
    /// 识别中心（默认页）。
    OcrMatch,
    /// 标签模板。
    OcrLabelTpl,
    /// 供应商管理。
    OcrLabelSup,
    /// 供应商物料。
    OcrLabelSupMtrl,
    /// 目标字段。
    OcrLabelField,
    /// 识别日志。
    OcrLog,
    /// 打印模板。
    PrinterTpl,
    /// 打印机查询。
    PrinterQuery,
    /// 用户管理（仅管理员）。
    UserManage,
    /// 数据库查询（仅管理员）。
    DatabaseQuery,
    /// 系统配置（所有角色）。
    SystemConfig,
}

impl PageId {
    /// 全部页面，顺序与导航树一致。
    const ALL: [PageId; 11] = [
        PageId::OcrMatch,
        PageId::OcrLabelTpl,
        PageId::OcrLabelSup,
        PageId::OcrLabelSupMtrl,
        PageId::OcrLabelField,
        PageId::OcrLog,
        PageId::PrinterTpl,
        PageId::PrinterQuery,
        PageId::UserManage,
        PageId::DatabaseQuery,
        PageId::SystemConfig,
    ];

    /// 返回页面在 Slint 属性中使用的编号。
    pub fn index(self) -> i32 {
        match self {
            PageId::OcrMatch => 0,
            PageId::OcrLabelTpl => 1,
            PageId::OcrLabelSup => 2,
            PageId::OcrLabelSupMtrl => 3,
            PageId::OcrLabelField => 4,
            PageId::OcrLog => 5,
            PageId::PrinterTpl => 6,
            PageId::PrinterQuery => 7,
            PageId::UserManage => 8,
            PageId::DatabaseQuery => 9,
            PageId::SystemConfig => 10,
        }
    }

    /// 按 Slint 编号还原页面；越界编号返回 `None`。
    ///
    /// 形参 `index`：界面传入的页面编号。
    pub fn from_index(index: i32) -> Option<Self> {
        PageId::ALL.get(usize::try_from(index).ok()?).copied()
    }

    /// 返回页面标题（与导航树显示文本一致）。
    pub fn title(self) -> &'static str {
        match self {
            PageId::OcrMatch => "识别中心",
            PageId::OcrLabelTpl => "标签模板",
            PageId::OcrLabelSup => "供应商管理",
            PageId::OcrLabelSupMtrl => "供应商物料",
            PageId::OcrLabelField => "目标字段",
            PageId::OcrLog => "识别日志",
            PageId::PrinterTpl => "打印模板",
            PageId::PrinterQuery => "打印机查询",
            PageId::UserManage => "用户管理",
            PageId::DatabaseQuery => "数据库查询",
            PageId::SystemConfig => "系统配置",
        }
    }

    /// 判断页面是否仅管理员可访问。
    pub fn is_admin_only(self) -> bool {
        matches!(self, Self::UserManage | Self::DatabaseQuery)
    }

    /// 返回与源项目导航搜索对齐的简单类名。
    pub fn class_name(self) -> &'static str {
        match self {
            PageId::OcrMatch => "OcrMatchView",
            PageId::OcrLabelTpl => "OcrLabelTplView",
            PageId::OcrLabelSup => "OcrLabelSupView",
            PageId::OcrLabelSupMtrl => "OcrLabelSupMtrlView",
            PageId::OcrLabelField => "OcrLabelFieldView",
            PageId::OcrLog => "OcrLogView",
            PageId::PrinterTpl => "PrinterTplView",
            PageId::PrinterQuery => "PrinterQueryView",
            PageId::UserManage => "UserManageView",
            PageId::DatabaseQuery => "DatabaseQueryView",
            PageId::SystemConfig => "SystemConfigView",
        }
    }

    /// 返回页面额外的搜索关键词。
    pub fn search_keywords(self) -> &'static [&'static str] {
        match self {
            PageId::SystemConfig => &["sys"],
            _ => &[],
        }
    }
}

/// 判断指定角色能否访问目标页面。
///
/// 形参 `role`：当前登录角色；
/// 形参 `page`：待访问的页面。
///
/// 管理员可访问全部页面，操作员只能访问非管理员专属页面。
pub fn can_access(role: Role, page: PageId) -> bool {
    role == Role::Admin || !page.is_admin_only()
}

/// 权限过滤入口：角色可访问时返回页面本身，否则返回 `None`。
///
/// 形参 `role`：当前登录角色；
/// 形参 `page`：待访问的页面。
pub fn accessible_page(role: Role, page: PageId) -> Option<PageId> {
    if can_access(role, page) {
        Some(page)
    } else {
        None
    }
}

/// 导航树中的一个页面节点。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NavItem {
    /// 页面标识。
    pub page: PageId,
    /// 页面标题。
    pub title: &'static str,
}

/// 构建按角色过滤后的导航树。
///
/// 形参 `role`：当前登录用户角色；操作员看不到管理员专属页面。
///
/// 返回分组标题与页面节点的列表，分组与页面顺序固定。
pub fn nav_tree(role: Role) -> Vec<(&'static str, Vec<NavItem>)> {
    // 管理员专属页面先声明完整顺序，再按角色过滤，保证两种角色下顺序一致。
    let system_items = [
        NavItem {
            page: PageId::UserManage,
            title: "用户管理",
        },
        NavItem {
            page: PageId::DatabaseQuery,
            title: "数据库查询",
        },
        NavItem {
            page: PageId::SystemConfig,
            title: "系统配置",
        },
    ];

    vec![
        (
            "智标OCR",
            vec![
                NavItem {
                    page: PageId::OcrMatch,
                    title: "识别中心",
                },
                NavItem {
                    page: PageId::OcrLabelTpl,
                    title: "标签模板",
                },
                NavItem {
                    page: PageId::OcrLabelSup,
                    title: "供应商管理",
                },
                NavItem {
                    page: PageId::OcrLabelSupMtrl,
                    title: "供应商物料",
                },
                NavItem {
                    page: PageId::OcrLabelField,
                    title: "目标字段",
                },
                NavItem {
                    page: PageId::OcrLog,
                    title: "识别日志",
                },
            ],
        ),
        (
            "打印管理",
            vec![
                NavItem {
                    page: PageId::PrinterTpl,
                    title: "打印模板",
                },
                NavItem {
                    page: PageId::PrinterQuery,
                    title: "打印机查询",
                },
            ],
        ),
        (
            "系统管理",
            system_items
                .into_iter()
                .filter(|item| can_access(role, item.page))
                .collect(),
        ),
    ]
}

/// 返回导航分组行使用的 Material 图标稳定标识（由 Slint 侧映射为码点）。
///
/// 形参 `title`：`nav_tree` 返回的分组标题。
///
/// 返回稳定 id（`visibility`/`print`/`settings`）；未知分组返回空串，界面据此不渲染图标。
/// Rust 不写字体名与码点，避免界面与图标字体耦合。
pub fn group_icon_id(title: &str) -> &'static str {
    match title {
        "智标OCR" => "visibility",
        "打印管理" => "print",
        "系统管理" => "settings",
        _ => "",
    }
}

/// 把文本转为拼音全拼（小写）；中文字符取无声调拼音，其余字符原样保留后整体小写。
///
/// 形参 `text`：待转换的标题、类名或关键词。
fn pinyin_full(text: &str) -> String {
    let mut result = String::new();
    for ch in text.chars() {
        if let Some(pinyin) = ch.to_pinyin() {
            result.push_str(pinyin.plain());
        } else {
            result.push(ch);
        }
    }
    result.to_lowercase()
}

/// 把文本中的中文字符转为拼音首字母（小写）；非中文字符不参与首字母拼接。
///
/// 形参 `text`：待转换的标题、类名或关键词。
fn pinyin_initials(text: &str) -> String {
    let mut result = String::new();
    for ch in text.chars() {
        if let Some(pinyin) = ch.to_pinyin()
            && let Some(first) = pinyin.plain().chars().next()
        {
            result.push(first.to_ascii_lowercase());
        }
    }
    result
}

/// 判断单段文本是否命中关键字：忽略大小写，覆盖原文、拼音全拼与首字母。
///
/// 形参 `needle`：已转小写的非空关键字；
/// 形参 `text`：标题、类名或关键词候选文本。
fn text_matches(needle: &str, text: &str) -> bool {
    text.to_lowercase().contains(needle)
        || pinyin_full(text).contains(needle)
        || pinyin_initials(text).contains(needle)
}

/// 判断页面是否命中关键字：标题、类名与搜索关键词任一命中即匹配。
///
/// 形参 `needle`：已转小写的非空关键字；
/// 形参 `item`：导航树中的页面节点。
fn page_matches(needle: &str, item: &NavItem) -> bool {
    text_matches(needle, item.title)
        || text_matches(needle, item.page.class_name())
        || item
            .page
            .search_keywords()
            .iter()
            .any(|keyword| text_matches(needle, keyword))
}

/// 按标题、类名、关键词与拼音（全拼/首字母）过滤当前角色可见的页面。
///
/// 形参 `role`：当前登录用户角色；
/// 形参 `query`：搜索关键字，空字符串返回全部页面；匹配忽略大小写。
///
/// 返回 `(分组标题, 页面标识, 页面标题)` 列表；权限过滤复用导航树结果。
pub fn search_items(role: Role, query: &str) -> Vec<(&'static str, PageId, &'static str)> {
    let needle = java_trim(query).to_lowercase();
    nav_tree(role)
        .into_iter()
        .flat_map(|(group, items)| {
            let needle = needle.clone();
            items
                .into_iter()
                .filter(move |item| needle.is_empty() || page_matches(&needle, item))
                .map(move |item| (group, item.page, item.title))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use ol_core::model::Role;

    use super::{
        NavItem, PageId, accessible_page, can_access, group_icon_id, nav_tree, search_items,
    };

    #[test]
    fn should_map_group_icons() {
        assert_eq!(group_icon_id("智标OCR"), "visibility");
        assert_eq!(group_icon_id("打印管理"), "print");
        assert_eq!(group_icon_id("系统管理"), "settings");
        assert_eq!(group_icon_id("未知"), "");
    }

    /// Slint 侧必须把分组图标稳定 id 映射到 Material 常量，且不再由 Rust 下发码点。
    #[test]
    fn should_map_group_icon_ids_in_slint() {
        let sidebar = include_str!("../ui/layout/sidebar.slint");
        assert!(sidebar.contains("global NavGroupIcons"));
        assert!(sidebar.contains("if icon == \"visibility\""));
        assert!(sidebar.contains("return MaterialIcons.visibility;"));
        assert!(sidebar.contains("if icon == \"print\""));
        assert!(sidebar.contains("return MaterialIcons.print;"));
        assert!(sidebar.contains("if icon == \"settings\""));
        assert!(sidebar.contains("return MaterialIcons.settings;"));
        assert!(!sidebar.contains("icon-family"));
    }

    /// 从导航树中取出指定分组。
    fn group<'a>(tree: &'a [(&'static str, Vec<NavItem>)], title: &str) -> &'a [NavItem] {
        tree.iter()
            .find(|(group_title, _)| *group_title == title)
            .map(|(_, items)| items.as_slice())
            .unwrap_or_else(|| panic!("缺少分组：{title}"))
    }

    #[test]
    fn should_hide_admin_pages_for_operator() {
        let tree = nav_tree(Role::Operator);
        let titles: Vec<_> = tree.iter().map(|(title, _)| *title).collect();
        assert_eq!(titles, vec!["智标OCR", "打印管理", "系统管理"]);

        let system = group(&tree, "系统管理");
        assert_eq!(system.len(), 1);
        assert_eq!(system[0].page, PageId::SystemConfig);
        assert_eq!(system[0].title, "系统配置");
        assert!(!PageId::SystemConfig.is_admin_only());
        let operator_pages: Vec<_> = tree
            .iter()
            .flat_map(|(_, items)| items.iter().map(|item| item.page))
            .collect();
        assert!(!operator_pages.contains(&PageId::UserManage));
        assert!(!operator_pages.contains(&PageId::DatabaseQuery));
    }

    #[test]
    fn should_keep_admin_pages_in_order() {
        let tree = nav_tree(Role::Admin);

        let ocr: Vec<_> = group(&tree, "智标OCR")
            .iter()
            .map(|item| item.title)
            .collect();
        assert_eq!(
            ocr,
            vec![
                "识别中心",
                "标签模板",
                "供应商管理",
                "供应商物料",
                "目标字段",
                "识别日志"
            ]
        );

        let printer: Vec<_> = group(&tree, "打印管理")
            .iter()
            .map(|item| item.title)
            .collect();
        assert_eq!(printer, vec!["打印模板", "打印机查询"]);

        let system = group(&tree, "系统管理");
        let system_titles: Vec<_> = system.iter().map(|item| item.title).collect();
        assert_eq!(system_titles, vec!["用户管理", "数据库查询", "系统配置"]);
        assert_eq!(system[0].page, PageId::UserManage);
        assert_eq!(system[1].page, PageId::DatabaseQuery);
        assert_eq!(system[2].page, PageId::SystemConfig);
        assert!(PageId::UserManage.is_admin_only());
        assert!(PageId::DatabaseQuery.is_admin_only());
        assert!(!PageId::SystemConfig.is_admin_only());
    }

    #[test]
    fn should_roundtrip_page_index_and_title() {
        for page in PageId::ALL {
            assert_eq!(PageId::from_index(page.index()), Some(page));
            assert_eq!(
                PageId::from_index(page.index()).map(PageId::title),
                Some(page.title())
            );
        }
        assert_eq!(PageId::from_index(-1), None);
        assert_eq!(PageId::from_index(PageId::ALL.len() as i32), None);
    }

    #[test]
    fn should_search_visible_pages_by_title() {
        let results = search_items(Role::Operator, "查询");
        assert_eq!(
            results,
            vec![("打印管理", PageId::PrinterQuery, "打印机查询")]
        );

        // 空关键字返回全部页面：操作员 6 + 2 + 1 = 9 个。
        assert_eq!(search_items(Role::Operator, "").len(), 9);
        assert!(
            search_items(Role::Admin, "用户")
                .iter()
                .any(|(_, page, _)| *page == PageId::UserManage)
        );
    }

    #[test]
    fn should_check_page_access_by_role() {
        for page in PageId::ALL {
            assert!(can_access(Role::Admin, page));
        }
        assert!(can_access(Role::Operator, PageId::OcrMatch));
        assert!(can_access(Role::Operator, PageId::SystemConfig));
        assert!(!can_access(Role::Operator, PageId::UserManage));
        assert!(!can_access(Role::Operator, PageId::DatabaseQuery));

        let admin_only: Vec<_> = PageId::ALL
            .into_iter()
            .filter(|page| page.is_admin_only())
            .collect();
        assert_eq!(admin_only, vec![PageId::UserManage, PageId::DatabaseQuery]);
    }

    #[test]
    fn should_filter_navigation_and_search_by_same_access_rule() {
        for role in [Role::Admin, Role::Operator] {
            for (_, items) in nav_tree(role) {
                assert!(items.iter().all(|item| can_access(role, item.page)));
            }
            assert!(
                search_items(role, "")
                    .iter()
                    .all(|(_, page, _)| can_access(role, *page))
            );
        }

        // 操作员不可见管理员专属页，但保留系统配置入口。
        let operator_pages: Vec<_> = search_items(Role::Operator, "")
            .into_iter()
            .map(|(_, page, _)| page)
            .collect();
        assert!(!operator_pages.contains(&PageId::UserManage));
        assert!(!operator_pages.contains(&PageId::DatabaseQuery));
        assert!(operator_pages.contains(&PageId::SystemConfig));
    }

    #[test]
    fn should_allow_system_config_for_operator_and_deny_admin_pages() {
        assert_eq!(
            accessible_page(Role::Operator, PageId::SystemConfig),
            Some(PageId::SystemConfig)
        );
        assert_eq!(accessible_page(Role::Operator, PageId::UserManage), None);
        assert_eq!(accessible_page(Role::Operator, PageId::DatabaseQuery), None);
        assert_eq!(
            accessible_page(Role::Admin, PageId::UserManage),
            Some(PageId::UserManage)
        );
        assert_eq!(
            accessible_page(Role::Operator, PageId::OcrLabelSup),
            Some(PageId::OcrLabelSup)
        );
    }

    #[test]
    fn should_search_by_title_class_keyword_and_pinyin() {
        let group_pages = |role: Role, query: &str| -> Vec<(&'static str, PageId)> {
            search_items(role, query)
                .into_iter()
                .map(|(group, page, _)| (group, page))
                .collect()
        };

        // 标题“打印模板/打印机查询”的拼音全拼与首字母均可命中。
        for query in ["dayin", "dy"] {
            let results = group_pages(Role::Admin, query);
            assert!(
                results.contains(&("打印管理", PageId::PrinterTpl)),
                "query={query} results={results:?}"
            );
            assert!(
                results.contains(&("打印管理", PageId::PrinterQuery)),
                "query={query} results={results:?}"
            );
        }

        // 关键词 sys 仅命中系统配置。
        assert_eq!(
            group_pages(Role::Admin, "sys"),
            vec![("系统管理", PageId::SystemConfig)]
        );

        // 类名匹配忽略大小写。
        for query in ["OcrMatchView", "ocrmatchview"] {
            let results = group_pages(Role::Admin, query);
            assert!(
                results.contains(&("智标OCR", PageId::OcrMatch)),
                "query={query} results={results:?}"
            );
        }
        let upper = group_pages(Role::Admin, "DAYIN");
        assert!(upper.contains(&("打印管理", PageId::PrinterTpl)));
        assert!(upper.contains(&("打印管理", PageId::PrinterQuery)));

        // 权限过滤：操作员搜不到管理员页，空查询返回全部 9 个可见页。
        assert!(search_items(Role::Operator, "UserManageView").is_empty());
        let operator_all = group_pages(Role::Operator, "");
        assert_eq!(operator_all.len(), 9);
        assert!(
            operator_all
                .iter()
                .all(|(_, page)| !matches!(page, PageId::UserManage | PageId::DatabaseQuery))
        );
        assert!(
            group_pages(Role::Operator, "sys")
                .iter()
                .all(|(_, page)| !matches!(page, PageId::UserManage | PageId::DatabaseQuery))
        );
    }

    #[test]
    fn should_trim_search_query_with_java_trim_semantics() {
        // Java trim 去除 <= U+0020 的空白：半角空白查询等价空查询返回全部可见页。
        assert_eq!(search_items(Role::Operator, " \t\n ").len(), 9);
        // 全角空格不属于 Java trim 范围，保留为有效关键字且不命中任何页面。
        assert!(search_items(Role::Operator, "\u{3000}").is_empty());
        assert!(search_items(Role::Operator, "\u{3000}sys").is_empty());
    }

    #[test]
    fn should_expose_page_class_names_and_keywords() {
        let expected = [
            (PageId::OcrMatch, "OcrMatchView"),
            (PageId::OcrLabelTpl, "OcrLabelTplView"),
            (PageId::OcrLabelSup, "OcrLabelSupView"),
            (PageId::OcrLabelSupMtrl, "OcrLabelSupMtrlView"),
            (PageId::OcrLabelField, "OcrLabelFieldView"),
            (PageId::OcrLog, "OcrLogView"),
            (PageId::PrinterTpl, "PrinterTplView"),
            (PageId::PrinterQuery, "PrinterQueryView"),
            (PageId::UserManage, "UserManageView"),
            (PageId::DatabaseQuery, "DatabaseQueryView"),
            (PageId::SystemConfig, "SystemConfigView"),
        ];
        assert_eq!(expected.len(), PageId::ALL.len());
        for (page, class_name) in expected {
            assert_eq!(page.class_name(), class_name);
            let keywords = page.search_keywords();
            if page == PageId::SystemConfig {
                assert_eq!(keywords, &["sys"]);
            } else {
                assert!(keywords.is_empty(), "{page:?} 不应有关键词");
            }
        }
    }
}
