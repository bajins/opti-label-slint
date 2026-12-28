//! 标签模板仓储：模板及其规则/关联供应商的查询、分页、保存、同步与删除。
//!
//! 核心逻辑：模板主表单表读写；详情与启用池按 `id ASC` 加载子表（`sups` 经
//! JOIN 填充供应商实体）；分页通过子查询统计规则/关联数；`sync_rules` 与
//! `sync_sups` 按业务唯一键做增量同步，保留既有行主键与创建审计列。

use std::collections::{BTreeMap, BTreeSet, HashMap};

use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};

use super::{DbError, classify_sqlite, in_placeholders, now_timestamp, order_by_clause};
use crate::model::label::{
    OcrLabelSup, OcrLabelTpl, OcrLabelTplListItem, OcrLabelTplRule, OcrLabelTplSup,
};
use crate::paging::{PageQuery, PageResult, effective_page_size};

/// 标签模板表查询列清单。
const TPL_COLUMNS: &str = "id, code, name, image_path, priority, enabled, ocr_match_rule, \
                           qrcode_match_rule, qrcode_content_sanitize, remark, created_by, \
                           created_at, updated_by, updated_at";

/// 标签模板规则查询列清单。
const RULE_COLUMNS: &str = "id, template_id, target_field, ocr_expression, escape_expression, \
                            qrcode_expression, enabled, remark, created_by, created_at, \
                            updated_by, updated_at";

/// 模板-供应商关联及供应商实体的联合查询前缀。
const TPL_SUP_SELECT: &str = "SELECT ts.id, ts.template_id, ts.sup_id, ts.priority, \
    ts.identifier, ts.feature_rule, ts.remark, ts.created_by, ts.created_at, ts.updated_by, \
    ts.updated_at, s.id, s.code, s.name, s.enabled, s.remark, s.created_by, s.created_at, \
    s.updated_by, s.updated_at \
    FROM ocr_label_tpl_sup ts LEFT JOIN ocr_label_sup s ON s.id = ts.sup_id";

/// 标签模板分页排序白名单：排序键到列表达式。
const TPL_SORT_COLUMNS: &[(&str, &str)] = &[
    ("code", "code"),
    ("name", "name"),
    ("priority", "priority"),
    ("enabled", "enabled"),
    ("remark", "remark"),
    ("created_by", "created_by"),
    ("created_at", "created_at"),
    ("updated_by", "updated_by"),
    ("updated_at", "updated_at"),
];

/// 标签模板表仓储，借用已解锁的数据库连接。
pub struct OcrLabelTplRepo<'a>(pub &'a Connection);

impl OcrLabelTplRepo<'_> {
    /// 按主键查询模板基础字段（不含子表）；不存在时返回 `None`。
    ///
    /// 形参 `id`：模板主键。
    pub fn find_by_id(&self, id: i64) -> Result<Option<OcrLabelTpl>, DbError> {
        let sql = format!("SELECT {TPL_COLUMNS} FROM ocr_label_tpl WHERE id = ?1");
        self.0
            .query_row(&sql, [id], read_tpl)
            .optional()
            .map_err(classify_sqlite)
    }

    /// 按模板编码查询基础字段（不含子表）；不存在时返回 `None`。
    ///
    /// 形参 `code`：模板编码（精确匹配）。
    pub fn find_by_code(&self, code: &str) -> Result<Option<OcrLabelTpl>, DbError> {
        let sql = format!("SELECT {TPL_COLUMNS} FROM ocr_label_tpl WHERE code = ?1");
        self.0
            .query_row(&sql, [code], read_tpl)
            .optional()
            .map_err(classify_sqlite)
    }

    /// 按主键加载模板详情；规则与关联供应商均按 id 升序并填充关联供应商实体。
    ///
    /// 形参 `id`：模板主键。
    pub fn find_detail_by_id(&self, id: i64) -> Result<Option<OcrLabelTpl>, DbError> {
        let Some(mut tpl) = self.find_by_id(id)? else {
            return Ok(None);
        };
        tpl.rules = self.load_rules(tpl.id)?;
        tpl.sups = self.load_sups(tpl.id)?;
        Ok(Some(tpl))
    }

    /// 按模板编码加载模板详情；子表排序与填充规则同 [`Self::find_detail_by_id`]。
    ///
    /// 形参 `code`：模板编码（精确匹配）。
    pub fn find_detail_by_code(&self, code: &str) -> Result<Option<OcrLabelTpl>, DbError> {
        let Some(mut tpl) = self.find_by_code(code)? else {
            return Ok(None);
        };
        tpl.rules = self.load_rules(tpl.id)?;
        tpl.sups = self.load_sups(tpl.id)?;
        Ok(Some(tpl))
    }

    /// 加载全部模板（含禁用）及其规则，按模板 id 升序、规则 id 升序；不加载关联供应商。
    pub fn find_all_with_rules(&self) -> Result<Vec<OcrLabelTpl>, DbError> {
        let sql = format!("SELECT {TPL_COLUMNS} FROM ocr_label_tpl ORDER BY id ASC");
        let mut stmt = self.0.prepare(&sql).map_err(classify_sqlite)?;
        let rows = stmt.query_map([], read_tpl).map_err(classify_sqlite)?;
        let mut templates = rows
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(classify_sqlite)?;
        drop(stmt);

        let index_by_id = template_index(&templates);
        let rules_sql = format!("SELECT {RULE_COLUMNS} FROM ocr_label_tpl_rule ORDER BY id ASC");
        let mut rule_stmt = self.0.prepare(&rules_sql).map_err(classify_sqlite)?;
        let rule_rows = rule_stmt
            .query_map([], read_rule)
            .map_err(classify_sqlite)?;
        for row in rule_rows {
            let rule = row.map_err(classify_sqlite)?;
            if let Some(&index) = index_by_id.get(&rule.template_id) {
                templates[index].rules.push(rule);
            }
        }
        Ok(templates)
    }

    /// 加载启用模板及其规则与关联供应商池。
    ///
    /// 模板按 `priority ASC, id ASC` 排序；规则与关联供应商按 id 升序，
    /// 规则不做启用过滤，关联供应商经 JOIN 填充。
    pub fn find_enabled_with_rules_and_sups(&self) -> Result<Vec<OcrLabelTpl>, DbError> {
        let sql = format!(
            "SELECT {TPL_COLUMNS} FROM ocr_label_tpl WHERE enabled = 1 \
             ORDER BY priority ASC, id ASC"
        );
        let mut stmt = self.0.prepare(&sql).map_err(classify_sqlite)?;
        let rows = stmt.query_map([], read_tpl).map_err(classify_sqlite)?;
        let mut templates = rows
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(classify_sqlite)?;
        drop(stmt);
        if templates.is_empty() {
            return Ok(templates);
        }

        let index_by_id = template_index(&templates);
        let rules_sql = format!(
            "SELECT {RULE_COLUMNS} FROM ocr_label_tpl_rule \
             WHERE template_id IN (SELECT id FROM ocr_label_tpl WHERE enabled = 1) \
             ORDER BY id ASC"
        );
        let mut rule_stmt = self.0.prepare(&rules_sql).map_err(classify_sqlite)?;
        let rule_rows = rule_stmt
            .query_map([], read_rule)
            .map_err(classify_sqlite)?;
        for row in rule_rows {
            let rule = row.map_err(classify_sqlite)?;
            if let Some(&index) = index_by_id.get(&rule.template_id) {
                templates[index].rules.push(rule);
            }
        }
        drop(rule_stmt);

        let sups_sql = format!(
            "{TPL_SUP_SELECT} \
             WHERE ts.template_id IN (SELECT id FROM ocr_label_tpl WHERE enabled = 1) \
             ORDER BY ts.id ASC"
        );
        let mut sup_stmt = self.0.prepare(&sups_sql).map_err(classify_sqlite)?;
        let sup_rows = sup_stmt
            .query_map([], read_tpl_sup)
            .map_err(classify_sqlite)?;
        for row in sup_rows {
            let link = row.map_err(classify_sqlite)?;
            if let Some(&index) = index_by_id.get(&link.template_id) {
                templates[index].sups.push(link);
            }
        }
        Ok(templates)
    }

    /// 分页查询模板并统计规则数与关联供应商数；忽略 `filters`。
    ///
    /// 形参 `query`：分页、排序与筛选参数。
    pub fn page(&self, query: &PageQuery) -> Result<PageResult<OcrLabelTplListItem>, DbError> {
        let page_size = effective_page_size(query.page_size);
        let offset = i64::from(query.page_index) * i64::from(page_size);
        let total: i64 = self
            .0
            .query_row("SELECT COUNT(*) FROM ocr_label_tpl", [], |row| row.get(0))
            .map_err(classify_sqlite)?;
        let order = order_by_clause(query.sort.as_ref(), TPL_SORT_COLUMNS, "updated_at", "id");
        let sql = format!(
            "SELECT id, code, name, image_path, priority, enabled, ocr_match_rule, \
             qrcode_match_rule, qrcode_content_sanitize, remark, created_by, created_at, \
             updated_by, updated_at, \
             (SELECT COUNT(*) FROM ocr_label_tpl_rule rule \
              WHERE rule.template_id = ocr_label_tpl.id), \
             (SELECT COUNT(*) FROM ocr_label_tpl_sup link \
              WHERE link.template_id = ocr_label_tpl.id) \
             FROM ocr_label_tpl ORDER BY {order} LIMIT ?1 OFFSET ?2"
        );
        let mut stmt = self.0.prepare(&sql).map_err(classify_sqlite)?;
        let rows = stmt
            .query_map(params![i64::from(page_size), offset], read_tpl_list_item)
            .map_err(classify_sqlite)?;
        let content = rows
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(classify_sqlite)?;
        Ok(PageResult::from_content(
            content,
            total,
            query.page_index,
            page_size,
        ))
    }

    /// 新增模板基础记录并返回自增主键；子表需另行同步；审计人使用 `actor`。
    ///
    /// 形参 `tpl`：待保存的模板实体；
    /// 形参 `actor`：当前操作人。
    pub fn insert(&self, tpl: &OcrLabelTpl, actor: &str) -> Result<i64, DbError> {
        let now = now_timestamp();
        self.0
            .execute(
                "INSERT INTO ocr_label_tpl \
                 (code, name, image_path, priority, enabled, ocr_match_rule, \
                  qrcode_match_rule, qrcode_content_sanitize, remark, created_by, \
                  created_at, updated_by, updated_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?10, ?11)",
                params![
                    tpl.code,
                    tpl.name,
                    tpl.image_path,
                    tpl.priority,
                    tpl.enabled,
                    tpl.ocr_match_rule,
                    tpl.qrcode_match_rule,
                    tpl.qrcode_content_sanitize,
                    tpl.remark,
                    actor,
                    now
                ],
            )
            .map_err(classify_sqlite)?;
        Ok(self.0.last_insert_rowid())
    }

    /// 更新模板基础记录（不修改子表）；创建审计列保持不变。
    ///
    /// 形参 `tpl`：含主键的待更新模板实体；
    /// 形参 `actor`：当前操作人。
    pub fn update(&self, tpl: &OcrLabelTpl, actor: &str) -> Result<(), DbError> {
        let now = now_timestamp();
        self.0
            .execute(
                "UPDATE ocr_label_tpl SET code = ?1, name = ?2, image_path = ?3, \
                 priority = ?4, enabled = ?5, ocr_match_rule = ?6, qrcode_match_rule = ?7, \
                 qrcode_content_sanitize = ?8, remark = ?9, updated_by = ?10, \
                 updated_at = ?11 WHERE id = ?12",
                params![
                    tpl.code,
                    tpl.name,
                    tpl.image_path,
                    tpl.priority,
                    tpl.enabled,
                    tpl.ocr_match_rule,
                    tpl.qrcode_match_rule,
                    tpl.qrcode_content_sanitize,
                    tpl.remark,
                    actor,
                    now,
                    tpl.id
                ],
            )
            .map_err(classify_sqlite)?;
        Ok(())
    }

    /// 按 `(template_id, target_field)` 同步模板规则。
    ///
    /// 既有行保留原主键与创建审计列，更新业务列、备注与更新审计列；
    /// 输入中不存在的旧行被删除；新目标字段执行插入。
    ///
    /// 形参 `template_id`：所属模板主键；
    /// 形参 `rules`：目标规则集合（输入顺序不影响匹配）；
    /// 形参 `actor`：当前操作人。
    pub fn sync_rules(
        &self,
        template_id: i64,
        rules: &[OcrLabelTplRule],
        actor: &str,
    ) -> Result<(), DbError> {
        let existing = self.load_rules(template_id)?;
        let existing_by_field: BTreeMap<&str, &OcrLabelTplRule> = existing
            .iter()
            .map(|rule| (rule.target_field.as_str(), rule))
            .collect();
        let input_fields: BTreeSet<&str> = rules
            .iter()
            .map(|rule| rule.target_field.as_str())
            .collect();
        let now = now_timestamp();

        for rule in rules {
            if let Some(old) = existing_by_field.get(rule.target_field.as_str()) {
                // 对齐 JPA 脏检查：业务列与备注都未变化时不写库，保留原更新审计列。
                if old.ocr_expression == rule.ocr_expression
                    && old.escape_expression == rule.escape_expression
                    && old.qrcode_expression == rule.qrcode_expression
                    && old.enabled == rule.enabled
                    && old.remark == rule.remark
                {
                    continue;
                }
                self.0
                    .execute(
                        "UPDATE ocr_label_tpl_rule SET target_field = ?1, \
                         ocr_expression = ?2, escape_expression = ?3, qrcode_expression = ?4, \
                         enabled = ?5, remark = ?6, updated_by = ?7, updated_at = ?8 \
                         WHERE id = ?9",
                        params![
                            rule.target_field,
                            rule.ocr_expression,
                            rule.escape_expression,
                            rule.qrcode_expression,
                            rule.enabled,
                            rule.remark,
                            actor,
                            now,
                            old.id
                        ],
                    )
                    .map_err(classify_sqlite)?;
            } else {
                self.0
                    .execute(
                        "INSERT INTO ocr_label_tpl_rule \
                         (template_id, target_field, ocr_expression, escape_expression, \
                          qrcode_expression, enabled, remark, created_by, created_at, \
                          updated_by, updated_at) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?8, ?9)",
                        params![
                            template_id,
                            rule.target_field,
                            rule.ocr_expression,
                            rule.escape_expression,
                            rule.qrcode_expression,
                            rule.enabled,
                            rule.remark,
                            actor,
                            now
                        ],
                    )
                    .map_err(classify_sqlite)?;
            }
        }

        for old in &existing {
            if !input_fields.contains(old.target_field.as_str()) {
                self.0
                    .execute("DELETE FROM ocr_label_tpl_rule WHERE id = ?1", [old.id])
                    .map_err(classify_sqlite)?;
            }
        }
        Ok(())
    }

    /// 按 `(template_id, sup_id)` 同步模板-供应商关联。
    ///
    /// 既有行保留原主键与创建审计列，更新优先级、标识/特征规则、备注与更新审计列；
    /// 输入中不存在的旧关联被删除；新关联执行插入。
    ///
    /// 形参 `template_id`：所属模板主键；
    /// 形参 `sups`：目标关联集合（输入顺序不影响匹配）；
    /// 形参 `actor`：当前操作人。
    pub fn sync_sups(
        &self,
        template_id: i64,
        sups: &[OcrLabelTplSup],
        actor: &str,
    ) -> Result<(), DbError> {
        let existing = self.load_sups(template_id)?;
        let existing_by_sup: BTreeMap<i64, &OcrLabelTplSup> =
            existing.iter().map(|link| (link.sup_id, link)).collect();
        let input_sup_ids: BTreeSet<i64> = sups.iter().map(|link| link.sup_id).collect();
        let now = now_timestamp();

        for link in sups {
            if let Some(old) = existing_by_sup.get(&link.sup_id) {
                // 对齐 JPA 脏检查：业务列与备注都未变化时不写库，保留原更新审计列。
                if old.priority == link.priority
                    && old.identifier == link.identifier
                    && old.feature_rule == link.feature_rule
                    && old.remark == link.remark
                {
                    continue;
                }
                self.0
                    .execute(
                        "UPDATE ocr_label_tpl_sup SET priority = ?1, identifier = ?2, \
                         feature_rule = ?3, remark = ?4, updated_by = ?5, updated_at = ?6 \
                         WHERE id = ?7",
                        params![
                            link.priority,
                            link.identifier,
                            link.feature_rule,
                            link.remark,
                            actor,
                            now,
                            old.id
                        ],
                    )
                    .map_err(classify_sqlite)?;
            } else {
                self.0
                    .execute(
                        "INSERT INTO ocr_label_tpl_sup \
                         (template_id, sup_id, priority, identifier, feature_rule, remark, \
                          created_by, created_at, updated_by, updated_at) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?7, ?8)",
                        params![
                            template_id,
                            link.sup_id,
                            link.priority,
                            link.identifier,
                            link.feature_rule,
                            link.remark,
                            actor,
                            now
                        ],
                    )
                    .map_err(classify_sqlite)?;
            }
        }

        for old in &existing {
            if !input_sup_ids.contains(&old.sup_id) {
                self.0
                    .execute("DELETE FROM ocr_label_tpl_sup WHERE id = ?1", [old.id])
                    .map_err(classify_sqlite)?;
            }
        }
        Ok(())
    }

    /// 按主键批量删除模板（外键级联删除规则与关联供应商）；空集合返回 0。
    ///
    /// 形参 `ids`：待删除的模板主键列表。
    pub fn delete_by_ids(&self, ids: &[i64]) -> Result<usize, DbError> {
        if ids.is_empty() {
            return Ok(0);
        }
        let placeholders = in_placeholders(ids.len());
        let sql = format!("DELETE FROM ocr_label_tpl WHERE id IN ({placeholders})");
        self.0
            .execute(&sql, params_from_iter(ids.iter()))
            .map_err(classify_sqlite)
    }

    /// 统计所有模板的规则中引用给定目标字段编码的条数；空集合返回 0。
    ///
    /// 形参 `field_codes`：目标字段编码列表。
    pub fn count_rule_refs(&self, field_codes: &[String]) -> Result<i64, DbError> {
        if field_codes.is_empty() {
            return Ok(0);
        }
        let placeholders = in_placeholders(field_codes.len());
        let sql = format!(
            "SELECT COUNT(*) FROM ocr_label_tpl_rule \
             WHERE target_field IN ({placeholders})"
        );
        self.0
            .query_row(&sql, params_from_iter(field_codes.iter()), |row| row.get(0))
            .map_err(classify_sqlite)
    }

    /// 加载指定模板的规则（按 id 升序）。
    ///
    /// 形参 `template_id`：模板主键。
    fn load_rules(&self, template_id: i64) -> Result<Vec<OcrLabelTplRule>, DbError> {
        let sql = format!(
            "SELECT {RULE_COLUMNS} FROM ocr_label_tpl_rule WHERE template_id = ?1 \
             ORDER BY id ASC"
        );
        let mut stmt = self.0.prepare(&sql).map_err(classify_sqlite)?;
        let rows = stmt
            .query_map([template_id], read_rule)
            .map_err(classify_sqlite)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(classify_sqlite)
    }

    /// 加载指定模板的供应商关联（按 id 升序，JOIN 填充供应商实体）。
    ///
    /// 形参 `template_id`：模板主键。
    fn load_sups(&self, template_id: i64) -> Result<Vec<OcrLabelTplSup>, DbError> {
        let sql = format!("{TPL_SUP_SELECT} WHERE ts.template_id = ?1 ORDER BY ts.id ASC");
        let mut stmt = self.0.prepare(&sql).map_err(classify_sqlite)?;
        let rows = stmt
            .query_map([template_id], read_tpl_sup)
            .map_err(classify_sqlite)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(classify_sqlite)
    }
}

/// 建立模板主键到列表下标的索引，供批量挂载子表使用。
///
/// 形参 `templates`：已加载的模板列表。
fn template_index(templates: &[OcrLabelTpl]) -> HashMap<i64, usize> {
    templates
        .iter()
        .enumerate()
        .map(|(index, tpl)| (tpl.id, index))
        .collect()
}

/// 将查询行映射为标签模板实体（子表为空）。
///
/// 形参 `row`：rusqlite 查询结果行。
fn read_tpl(row: &Row<'_>) -> rusqlite::Result<OcrLabelTpl> {
    Ok(OcrLabelTpl {
        id: row.get(0)?,
        code: row.get(1)?,
        name: row.get(2)?,
        image_path: row.get(3)?,
        priority: row.get(4)?,
        enabled: row.get::<_, i64>(5)? != 0,
        ocr_match_rule: row.get(6)?,
        qrcode_match_rule: row.get(7)?,
        qrcode_content_sanitize: row.get::<_, Option<i64>>(8)?.map(|value| value != 0),
        remark: row.get(9)?,
        created_by: row.get(10)?,
        created_at: row.get(11)?,
        updated_by: row.get(12)?,
        updated_at: row.get(13)?,
        rules: Vec::new(),
        sups: Vec::new(),
    })
}

/// 将查询行映射为模板分页列表项。
///
/// 形参 `row`：rusqlite 查询结果行；前 14 列为模板字段，随后为规则数与关联数。
fn read_tpl_list_item(row: &Row<'_>) -> rusqlite::Result<OcrLabelTplListItem> {
    Ok(OcrLabelTplListItem {
        tpl: read_tpl(row)?,
        rule_count: row.get(14)?,
        sup_count: row.get(15)?,
    })
}

/// 将查询行映射为模板规则实体。
///
/// 形参 `row`：rusqlite 查询结果行。
fn read_rule(row: &Row<'_>) -> rusqlite::Result<OcrLabelTplRule> {
    Ok(OcrLabelTplRule {
        id: row.get(0)?,
        template_id: row.get(1)?,
        target_field: row.get(2)?,
        ocr_expression: row.get(3)?,
        escape_expression: row.get(4)?,
        qrcode_expression: row.get(5)?,
        enabled: row.get::<_, i64>(6)? != 0,
        remark: row.get(7)?,
        created_by: row.get(8)?,
        created_at: row.get(9)?,
        updated_by: row.get(10)?,
        updated_at: row.get(11)?,
    })
}

/// 将查询行映射为模板-供应商关联实体，并填充 LEFT JOIN 的供应商实体。
///
/// 形参 `row`：rusqlite 查询结果行；前 11 列为关联字段，随后 9 列为供应商字段。
fn read_tpl_sup(row: &Row<'_>) -> rusqlite::Result<OcrLabelTplSup> {
    let joined_sup_id: Option<i64> = row.get(11)?;
    let sup = match joined_sup_id {
        Some(_) => Some(OcrLabelSup {
            id: row.get(11)?,
            code: row.get(12)?,
            name: row.get(13)?,
            enabled: row.get::<_, i64>(14)? != 0,
            remark: row.get(15)?,
            created_by: row.get(16)?,
            created_at: row.get(17)?,
            updated_by: row.get(18)?,
            updated_at: row.get(19)?,
        }),
        None => None,
    };
    Ok(OcrLabelTplSup {
        id: row.get(0)?,
        template_id: row.get(1)?,
        sup_id: row.get(2)?,
        priority: row.get(3)?,
        identifier: row.get(4)?,
        feature_rule: row.get(5)?,
        sup,
        remark: row.get(6)?,
        created_by: row.get(7)?,
        created_at: row.get(8)?,
        updated_by: row.get(9)?,
        updated_at: row.get(10)?,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use rusqlite::{Connection, params};

    use crate::db::test_support::{cleanup, setup_connection};
    use crate::model::label::{OcrLabelTpl, OcrLabelTplRule, OcrLabelTplSup};
    use crate::paging::{PageQuery, SortSpec};

    use super::OcrLabelTplRepo;

    /// 测试固定审计时间。
    const NOW: &str = "2026-01-01 00:00:00";

    /// 直接插入一条供应商测试数据。
    ///
    /// 形参 `conn`：测试连接；
    /// 形参 `code`：供应商编码；
    /// 形参 `name`：供应商名称；
    /// 形参 `enabled`：是否启用；
    /// 形参 `remark`：备注。
    fn insert_sup(
        conn: &Connection,
        code: &str,
        name: &str,
        enabled: bool,
        remark: Option<&str>,
    ) -> i64 {
        conn.execute(
            "INSERT INTO ocr_label_sup \
             (code, name, enabled, remark, created_by, created_at, updated_by, updated_at) \
             VALUES (?1, ?2, ?3, ?4, 'alice', ?5, 'alice', ?5)",
            params![code, name, enabled, remark, NOW],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    /// 构造待保存的标签模板基础字段。
    ///
    /// 形参 `code`：模板编码；
    /// 形参 `name`：模板名称；
    /// 形参 `priority`：优先级；
    /// 形参 `enabled`：是否启用。
    fn template(code: &str, name: &str, priority: i32, enabled: bool) -> OcrLabelTpl {
        OcrLabelTpl {
            id: 0,
            code: code.to_owned(),
            name: name.to_owned(),
            image_path: None,
            priority,
            enabled,
            ocr_match_rule: None,
            qrcode_match_rule: None,
            qrcode_content_sanitize: None,
            remark: None,
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
            rules: Vec::new(),
            sups: Vec::new(),
        }
    }

    /// 构造待同步的规则。
    ///
    /// 形参 `target_field`：目标字段编码；
    /// 形参 `ocr_expression`：文字轨提取表达式；
    /// 形参 `enabled`：是否启用；
    /// 形参 `remark`：备注。
    fn rule(
        target_field: &str,
        ocr_expression: Option<&str>,
        enabled: bool,
        remark: Option<&str>,
    ) -> OcrLabelTplRule {
        OcrLabelTplRule {
            id: 0,
            template_id: 0,
            target_field: target_field.to_owned(),
            ocr_expression: ocr_expression.map(str::to_owned),
            escape_expression: None,
            qrcode_expression: None,
            enabled,
            remark: remark.map(str::to_owned),
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        }
    }

    /// 构造待同步的模板-供应商关联。
    ///
    /// 形参 `sup_id`：供应商主键；
    /// 形参 `priority`：匹配优先级；
    /// 形参 `identifier`：标识字段；
    /// 形参 `feature_rule`：特征规则；
    /// 形参 `remark`：备注。
    fn sup_link(
        sup_id: i64,
        priority: Option<i32>,
        identifier: Option<&str>,
        feature_rule: Option<&str>,
        remark: Option<&str>,
    ) -> OcrLabelTplSup {
        OcrLabelTplSup {
            id: 0,
            template_id: 0,
            sup_id,
            priority,
            identifier: identifier.map(str::to_owned),
            feature_rule: feature_rule.map(str::to_owned),
            sup: None,
            remark: remark.map(str::to_owned),
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        }
    }

    /// 统计直连中某模板的规则数量。
    ///
    /// 形参 `conn`：测试连接；
    /// 形参 `template_id`：模板主键。
    fn rule_count(conn: &Connection, template_id: i64) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM ocr_label_tpl_rule WHERE template_id = ?1",
            [template_id],
            |row| row.get(0),
        )
        .unwrap()
    }

    /// 统计直连中某模板的供应商关联数量。
    ///
    /// 形参 `conn`：测试连接；
    /// 形参 `template_id`：模板主键。
    fn sup_link_count(conn: &Connection, template_id: i64) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM ocr_label_tpl_sup WHERE template_id = ?1",
            [template_id],
            |row| row.get(0),
        )
        .unwrap()
    }

    #[test]
    fn should_load_template_detail_with_ordered_children_and_sup() {
        let (dir, conn) = setup_connection();
        let repo = OcrLabelTplRepo(&conn);
        let sup1 = insert_sup(&conn, "SUP-1", "供应商一", true, Some("供1"));
        let sup2 = insert_sup(&conn, "SUP-2", "供应商二", false, None);

        let mut tpl = template("TPL-1", "模板一", 5, true);
        tpl.image_path = Some("a.png".to_owned());
        tpl.ocr_match_rule = Some("main".to_owned());
        tpl.qrcode_match_rule = Some("qr".to_owned());
        tpl.qrcode_content_sanitize = Some(false);
        tpl.remark = Some("模板备注".to_owned());
        let tpl_id = repo.insert(&tpl, "alice").unwrap();
        assert!(tpl_id > 0);

        repo.sync_rules(
            tpl_id,
            &[
                rule("qty", Some("e-qty"), true, Some("rq")),
                rule("lotno", Some("e-lot"), false, None),
            ],
            "alice",
        )
        .unwrap();
        repo.sync_sups(
            tpl_id,
            &[
                sup_link(sup2, Some(2), Some("ID2"), Some("feat2"), Some("link2")),
                sup_link(sup1, None, Some("ID1"), None, Some("link1")),
            ],
            "bob",
        )
        .unwrap();

        let base = repo.find_by_id(tpl_id).unwrap().unwrap();
        assert_eq!(base.code, "TPL-1");
        assert_eq!(base.name, "模板一");
        assert_eq!(base.priority, 5);
        assert!(base.enabled);
        assert_eq!(base.image_path.as_deref(), Some("a.png"));
        assert_eq!(base.ocr_match_rule.as_deref(), Some("main"));
        assert_eq!(base.qrcode_match_rule.as_deref(), Some("qr"));
        assert_eq!(base.qrcode_content_sanitize, Some(false));
        assert_eq!(base.remark.as_deref(), Some("模板备注"));
        assert_eq!(base.created_by, "alice");
        assert_eq!(base.updated_by, "alice");
        assert!(base.rules.is_empty());
        assert!(base.sups.is_empty());

        let by_code = repo.find_by_code("TPL-1").unwrap().unwrap();
        assert_eq!(by_code, base);
        assert!(repo.find_by_code("missing").unwrap().is_none());
        assert!(repo.find_by_id(i64::MAX).unwrap().is_none());

        let detail = repo.find_detail_by_id(tpl_id).unwrap().unwrap();
        assert_eq!(detail.id, tpl_id);
        assert_eq!(detail.code, "TPL-1");
        assert_eq!(detail.rules.len(), 2);
        assert_eq!(detail.rules[0].target_field, "qty");
        assert_eq!(detail.rules[0].template_id, tpl_id);
        assert_eq!(detail.rules[0].ocr_expression.as_deref(), Some("e-qty"));
        assert!(detail.rules[0].enabled);
        assert_eq!(detail.rules[0].remark.as_deref(), Some("rq"));
        assert_eq!(detail.rules[0].created_by, "alice");
        assert_eq!(detail.rules[1].target_field, "lotno");
        assert_eq!(detail.rules[1].ocr_expression.as_deref(), Some("e-lot"));
        assert!(!detail.rules[1].enabled);
        assert!(detail.rules[1].id > detail.rules[0].id);

        assert_eq!(detail.sups.len(), 2);
        assert_eq!(detail.sups[0].template_id, tpl_id);
        assert_eq!(detail.sups[0].sup_id, sup2);
        assert_eq!(detail.sups[0].priority, Some(2));
        assert_eq!(detail.sups[0].identifier.as_deref(), Some("ID2"));
        assert_eq!(detail.sups[0].feature_rule.as_deref(), Some("feat2"));
        assert_eq!(detail.sups[0].remark.as_deref(), Some("link2"));
        assert_eq!(detail.sups[0].created_by, "bob");
        let sup2_obj = detail.sups[0].sup.as_ref().unwrap();
        assert_eq!(sup2_obj.id, sup2);
        assert_eq!(sup2_obj.code, "SUP-2");
        assert_eq!(sup2_obj.name, "供应商二");
        assert!(!sup2_obj.enabled);
        assert!(sup2_obj.remark.is_none());
        assert_eq!(detail.sups[1].sup_id, sup1);
        assert_eq!(detail.sups[1].priority, None);
        assert_eq!(detail.sups[1].identifier.as_deref(), Some("ID1"));
        assert!(detail.sups[1].feature_rule.is_none());
        assert!(detail.sups[1].id > detail.sups[0].id);
        let sup1_obj = detail.sups[1].sup.as_ref().unwrap();
        assert_eq!(sup1_obj.code, "SUP-1");
        assert_eq!(sup1_obj.name, "供应商一");
        assert!(sup1_obj.enabled);
        assert_eq!(sup1_obj.remark.as_deref(), Some("供1"));
        assert_eq!(sup1_obj.created_by, "alice");

        let by_code_detail = repo.find_detail_by_code("TPL-1").unwrap().unwrap();
        assert_eq!(by_code_detail, detail);
        assert!(repo.find_detail_by_id(i64::MAX).unwrap().is_none());
        assert!(repo.find_detail_by_code("missing").unwrap().is_none());

        drop(conn);
        cleanup(&dir);
    }

    #[test]
    fn should_list_enabled_templates_by_priority_with_children() {
        let (dir, conn) = setup_connection();
        let repo = OcrLabelTplRepo(&conn);
        let sup1 = insert_sup(&conn, "SUP-1", "供应商一", true, None);
        let sup2 = insert_sup(&conn, "SUP-2", "供应商二", true, None);

        let tpl_a = repo
            .insert(&template("T-A", "模板A", 5, true), "alice")
            .unwrap();
        let tpl_d = repo
            .insert(&template("T-D", "模板D", 0, false), "alice")
            .unwrap();
        let tpl_b = repo
            .insert(&template("T-B", "模板B", 1, true), "alice")
            .unwrap();
        let tpl_c = repo
            .insert(&template("T-C", "模板C", 1, true), "alice")
            .unwrap();

        repo.sync_rules(
            tpl_a,
            &[
                rule("qty", Some("e-qty"), true, None),
                rule("lotno", Some("e-lot"), false, None),
            ],
            "alice",
        )
        .unwrap();
        repo.sync_sups(
            tpl_a,
            &[
                sup_link(sup1, Some(1), None, None, None),
                sup_link(sup2, None, None, None, None),
            ],
            "alice",
        )
        .unwrap();
        repo.sync_rules(tpl_d, &[rule("dc", None, true, None)], "alice")
            .unwrap();
        repo.sync_sups(tpl_d, &[sup_link(sup1, None, None, None, None)], "alice")
            .unwrap();
        repo.sync_rules(
            tpl_b,
            &[rule("sku_code", Some("e-sku"), true, None)],
            "alice",
        )
        .unwrap();

        let enabled = repo.find_enabled_with_rules_and_sups().unwrap();
        let codes: Vec<&str> = enabled.iter().map(|tpl| tpl.code.as_str()).collect();
        // priority ASC；priority 同值按 id ASC；禁用模板不出现。
        assert_eq!(codes, ["T-B", "T-C", "T-A"]);

        let t_a = &enabled[2];
        assert_eq!(t_a.id, tpl_a);
        let a_rules: Vec<&str> = t_a
            .rules
            .iter()
            .map(|rule| rule.target_field.as_str())
            .collect();
        assert_eq!(a_rules, ["qty", "lotno"]);
        assert!(t_a.rules[0].enabled);
        // 禁用规则仍随模板返回。
        assert!(!t_a.rules[1].enabled);
        assert!(t_a.rules[0].id < t_a.rules[1].id);
        let a_sups: Vec<i64> = t_a.sups.iter().map(|link| link.sup_id).collect();
        assert_eq!(a_sups, [sup1, sup2]);
        assert!(t_a.sups[0].id < t_a.sups[1].id);
        for link in &t_a.sups {
            let sup = link.sup.as_ref().expect("关联供应商必须填充");
            assert_eq!(sup.id, link.sup_id);
            assert_eq!(
                sup.code,
                if link.sup_id == sup1 {
                    "SUP-1"
                } else {
                    "SUP-2"
                }
            );
            assert_eq!(
                sup.name,
                if link.sup_id == sup1 {
                    "供应商一"
                } else {
                    "供应商二"
                }
            );
            assert!(sup.enabled);
        }

        let t_b = &enabled[0];
        assert_eq!(t_b.id, tpl_b);
        assert_eq!(t_b.rules.len(), 1);
        assert_eq!(t_b.rules[0].target_field, "sku_code");
        assert!(t_b.sups.is_empty());
        let t_c = &enabled[1];
        assert_eq!(t_c.id, tpl_c);
        assert!(t_c.rules.is_empty());
        assert!(t_c.sups.is_empty());

        let all = repo.find_all_with_rules().unwrap();
        let all_codes: Vec<&str> = all.iter().map(|tpl| tpl.code.as_str()).collect();
        assert_eq!(all_codes, ["T-A", "T-D", "T-B", "T-C"]);
        assert_eq!(all[0].rules.len(), 2);
        assert!(all.iter().all(|tpl| tpl.sups.is_empty()));
        let disabled = all.iter().find(|tpl| tpl.id == tpl_d).unwrap();
        assert!(!disabled.enabled);
        assert_eq!(disabled.rules.len(), 1);
        assert_eq!(disabled.rules[0].target_field, "dc");

        drop(conn);
        cleanup(&dir);
    }

    #[test]
    fn should_keep_child_audit_when_sync_input_unchanged() {
        let (dir, conn) = setup_connection();
        let repo = OcrLabelTplRepo(&conn);
        let sup = insert_sup(&conn, "SUP-1", "供应商一", true, None);
        let tpl_id = repo
            .insert(&template("TPL-AUDIT", "审计模板", 1, true), "alice")
            .unwrap();
        repo.sync_rules(
            tpl_id,
            &[rule("lotno", Some("e-lot"), true, Some("r1"))],
            "alice",
        )
        .unwrap();
        repo.sync_sups(
            tpl_id,
            &[sup_link(sup, Some(1), Some("ID1"), Some("F1"), Some("L1"))],
            "alice",
        )
        .unwrap();
        conn.execute(
            "UPDATE ocr_label_tpl_rule SET updated_at = '2020-01-02 00:00:00', \
             updated_by = 'old' WHERE template_id = ?1",
            [tpl_id],
        )
        .unwrap();
        conn.execute(
            "UPDATE ocr_label_tpl_sup SET updated_at = '2020-01-02 00:00:00', \
             updated_by = 'old' WHERE template_id = ?1",
            [tpl_id],
        )
        .unwrap();

        // 业务列、备注与匹配键均未变化：源 JPA 脏检查不会产生 UPDATE。
        repo.sync_rules(
            tpl_id,
            &[rule("lotno", Some("e-lot"), true, Some("r1"))],
            "bob",
        )
        .unwrap();
        repo.sync_sups(
            tpl_id,
            &[sup_link(sup, Some(1), Some("ID1"), Some("F1"), Some("L1"))],
            "bob",
        )
        .unwrap();

        let detail = repo.find_detail_by_id(tpl_id).unwrap().unwrap();
        assert_eq!(detail.rules[0].updated_by, "old");
        assert_eq!(detail.rules[0].updated_at, "2020-01-02 00:00:00");
        assert_eq!(detail.sups[0].updated_by, "old");
        assert_eq!(detail.sups[0].updated_at, "2020-01-02 00:00:00");

        drop(conn);
        cleanup(&dir);
    }

    #[test]
    fn should_page_templates_with_rule_and_sup_counts() {
        let (dir, conn) = setup_connection();
        let repo = OcrLabelTplRepo(&conn);
        let sup1 = insert_sup(&conn, "SUP-1", "供应商一", true, None);
        let sup2 = insert_sup(&conn, "SUP-2", "供应商二", true, None);

        let t1 = repo
            .insert(&template("TPL-B", "模板B", 2, true), "alice")
            .unwrap();
        let t2 = repo
            .insert(&template("TPL-A", "模板A", 1, true), "alice")
            .unwrap();
        let t3 = repo
            .insert(&template("TPL-C", "模板C", 3, true), "alice")
            .unwrap();

        repo.sync_rules(
            t1,
            &[
                rule("lotno", None, true, None),
                rule("qty", None, true, None),
            ],
            "alice",
        )
        .unwrap();
        repo.sync_sups(t1, &[sup_link(sup1, None, None, None, None)], "alice")
            .unwrap();
        repo.sync_rules(t2, &[rule("lotno", None, true, None)], "alice")
            .unwrap();
        repo.sync_sups(
            t2,
            &[
                sup_link(sup1, None, None, None, None),
                sup_link(sup2, None, None, None, None),
            ],
            "alice",
        )
        .unwrap();

        conn.execute(
            "UPDATE ocr_label_tpl SET updated_at = '2026-01-03 00:00:00' WHERE id = ?1",
            [t1],
        )
        .unwrap();
        conn.execute(
            "UPDATE ocr_label_tpl SET updated_at = '2026-01-01 00:00:00' WHERE id = ?1",
            [t2],
        )
        .unwrap();
        conn.execute(
            "UPDATE ocr_label_tpl SET updated_at = '2026-01-02 00:00:00' WHERE id = ?1",
            [t3],
        )
        .unwrap();

        let page = repo.page(&PageQuery::default()).unwrap();
        let codes: Vec<&str> = page
            .content
            .iter()
            .map(|item| item.tpl.code.as_str())
            .collect();
        assert_eq!(codes, ["TPL-B", "TPL-C", "TPL-A"]);
        assert_eq!(page.total_elements, 3);
        assert_eq!(page.total_pages, 1);
        assert_eq!(page.page_size, 20);
        let item_b = &page.content[0];
        assert_eq!(item_b.tpl.id, t1);
        assert_eq!(item_b.rule_count, 2);
        assert_eq!(item_b.sup_count, 1);
        assert!(item_b.tpl.rules.is_empty());
        assert!(item_b.tpl.sups.is_empty());
        let item_c = &page.content[1];
        assert_eq!(item_c.tpl.id, t3);
        assert_eq!(item_c.rule_count, 0);
        assert_eq!(item_c.sup_count, 0);
        let item_a = &page.content[2];
        assert_eq!(item_a.tpl.id, t2);
        assert_eq!(item_a.rule_count, 1);
        assert_eq!(item_a.sup_count, 2);

        let by_code = repo
            .page(&PageQuery::new(
                0,
                20,
                Some(SortSpec {
                    key: "code".to_owned(),
                    ascending: true,
                }),
                BTreeMap::from([("keyword".to_owned(), "ignored".to_owned())]),
            ))
            .unwrap();
        let codes: Vec<&str> = by_code
            .content
            .iter()
            .map(|item| item.tpl.code.as_str())
            .collect();
        assert_eq!(codes, ["TPL-A", "TPL-B", "TPL-C"]);
        assert_eq!(by_code.total_elements, 3);

        let fallback = repo
            .page(&PageQuery::new(
                0,
                20,
                Some(SortSpec {
                    key: "bogus".to_owned(),
                    ascending: true,
                }),
                BTreeMap::new(),
            ))
            .unwrap();
        let codes: Vec<&str> = fallback
            .content
            .iter()
            .map(|item| item.tpl.code.as_str())
            .collect();
        assert_eq!(codes, ["TPL-B", "TPL-C", "TPL-A"]);

        let second = repo
            .page(&PageQuery::new(1, 2, None, BTreeMap::new()))
            .unwrap();
        assert_eq!(second.content.len(), 1);
        assert_eq!(second.content[0].tpl.code, "TPL-A");
        assert_eq!(second.page_index, 1);
        assert_eq!(second.page_size, 2);
        assert_eq!(second.total_pages, 2);

        drop(conn);
        cleanup(&dir);
    }

    #[test]
    fn should_sync_children_preserving_ids_and_delete_cascade() {
        let (dir, conn) = setup_connection();
        let repo = OcrLabelTplRepo(&conn);
        let sup1 = insert_sup(&conn, "SUP-1", "供应商一", true, None);
        let sup2 = insert_sup(&conn, "SUP-2", "供应商二", true, None);
        let sup3 = insert_sup(&conn, "SUP-3", "供应商三", true, None);

        let tpl_id = repo
            .insert(&template("TPL-SYNC", "同步模板", 1, true), "alice")
            .unwrap();
        repo.sync_rules(
            tpl_id,
            &[
                rule("lotno", Some("e-lot"), true, Some("r1")),
                rule("qty", Some("e-qty"), true, None),
            ],
            "alice",
        )
        .unwrap();
        repo.sync_sups(
            tpl_id,
            &[
                sup_link(sup1, Some(1), Some("ID1"), Some("F1"), Some("L1")),
                sup_link(sup2, Some(2), Some("ID2"), Some("F2"), Some("L2")),
            ],
            "alice",
        )
        .unwrap();

        let first = repo.find_detail_by_id(tpl_id).unwrap().unwrap();
        let r1 = first.rules[0].clone();
        let r2 = first.rules[1].clone();
        let l1 = first.sups[0].clone();
        let l2 = first.sups[1].clone();
        assert_eq!(r1.target_field, "lotno");
        assert_eq!(r2.target_field, "qty");
        assert_eq!(l1.sup_id, sup1);
        assert_eq!(l2.sup_id, sup2);

        // 主表更新不修改子表。
        let mut base = repo.find_by_id(tpl_id).unwrap().unwrap();
        base.name = "改名模板".to_owned();
        base.priority = 9;
        base.enabled = false;
        base.ocr_match_rule = Some("main".to_owned());
        repo.update(&base, "carol").unwrap();
        let after_update = repo.find_detail_by_id(tpl_id).unwrap().unwrap();
        assert_eq!(after_update.name, "改名模板");
        assert_eq!(after_update.priority, 9);
        assert!(!after_update.enabled);
        assert_eq!(after_update.ocr_match_rule.as_deref(), Some("main"));
        assert_eq!(after_update.created_by, "alice");
        assert_eq!(after_update.updated_by, "carol");
        let r_ids: Vec<(i64, &str)> = after_update
            .rules
            .iter()
            .map(|rule| (rule.id, rule.target_field.as_str()))
            .collect();
        assert_eq!(r_ids, [(r1.id, "lotno"), (r2.id, "qty")]);
        let l_ids: Vec<(i64, i64)> = after_update
            .sups
            .iter()
            .map(|link| (link.id, link.sup_id))
            .collect();
        assert_eq!(l_ids, [(l1.id, sup1), (l2.id, sup2)]);

        // 写入旧审计值以便验证同步后保留创建列、刷新更新列。
        conn.execute(
            "UPDATE ocr_label_tpl_rule SET created_at = '2020-01-01 00:00:00', \
             created_by = 'founder', updated_at = '2020-01-02 00:00:00', updated_by = 'old' \
             WHERE id IN (?1, ?2)",
            [r1.id, r2.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE ocr_label_tpl_sup SET created_at = '2020-01-01 00:00:00', \
             created_by = 'founder', updated_at = '2020-01-02 00:00:00', updated_by = 'old' \
             WHERE id IN (?1, ?2)",
            [l1.id, l2.id],
        )
        .unwrap();

        // 再次同步：输入顺序与旧行不同；修改 1 条、删除 1 条、新增 1 条。
        let mut new_rule = rule("dc", Some("e-dc"), false, Some("r3"));
        new_rule.escape_expression = Some("esc-dc".to_owned());
        let mut modified_r1 = rule("lotno", Some("e-lot-changed"), false, None);
        modified_r1.escape_expression = Some("esc".to_owned());
        modified_r1.qrcode_expression = Some("qr".to_owned());
        repo.sync_rules(tpl_id, &[new_rule, modified_r1], "bob")
            .unwrap();

        let synced_rules = repo.find_detail_by_id(tpl_id).unwrap().unwrap();
        assert_eq!(synced_rules.rules.len(), 2);
        let kept = &synced_rules.rules[0];
        assert_eq!(kept.id, r1.id);
        assert_eq!(kept.created_at, "2020-01-01 00:00:00");
        assert_eq!(kept.created_by, "founder");
        assert_eq!(kept.updated_by, "bob");
        assert_ne!(kept.updated_at, "2020-01-02 00:00:00");
        assert_eq!(kept.target_field, "lotno");
        assert_eq!(kept.ocr_expression.as_deref(), Some("e-lot-changed"));
        assert_eq!(kept.escape_expression.as_deref(), Some("esc"));
        assert_eq!(kept.qrcode_expression.as_deref(), Some("qr"));
        assert!(!kept.enabled);
        assert!(kept.remark.is_none());
        assert_eq!(kept.template_id, tpl_id);
        let added = &synced_rules.rules[1];
        assert!(added.id > r2.id);
        assert_eq!(added.target_field, "dc");
        assert_eq!(added.template_id, tpl_id);
        assert_eq!(added.ocr_expression.as_deref(), Some("e-dc"));
        assert_eq!(added.escape_expression.as_deref(), Some("esc-dc"));
        assert!(!added.enabled);
        assert_eq!(added.remark.as_deref(), Some("r3"));
        assert_eq!(added.created_by, "bob");
        assert_eq!(added.updated_by, "bob");
        assert!(!synced_rules.rules.iter().any(|rule| rule.id == r2.id));

        let mut new_link = sup_link(sup3, Some(7), Some("ID3"), Some("F3"), Some("L3"));
        new_link.template_id = 999;
        let modified_l2 = sup_link(sup2, Some(9), Some("ID2-new"), None, Some("L2-new"));
        repo.sync_sups(tpl_id, &[new_link, modified_l2], "bob")
            .unwrap();

        let synced_sups = repo.find_detail_by_id(tpl_id).unwrap().unwrap();
        assert_eq!(synced_sups.sups.len(), 2);
        let kept_link = &synced_sups.sups[0];
        assert_eq!(kept_link.id, l2.id);
        assert_eq!(kept_link.sup_id, sup2);
        assert_eq!(kept_link.template_id, tpl_id);
        assert_eq!(kept_link.created_at, "2020-01-01 00:00:00");
        assert_eq!(kept_link.created_by, "founder");
        assert_eq!(kept_link.updated_by, "bob");
        assert_ne!(kept_link.updated_at, "2020-01-02 00:00:00");
        assert_eq!(kept_link.priority, Some(9));
        assert_eq!(kept_link.identifier.as_deref(), Some("ID2-new"));
        assert!(kept_link.feature_rule.is_none());
        assert_eq!(kept_link.remark.as_deref(), Some("L2-new"));
        assert_eq!(kept_link.sup.as_ref().unwrap().code, "SUP-2");
        let added_link = &synced_sups.sups[1];
        assert!(added_link.id > l2.id);
        assert_eq!(added_link.sup_id, sup3);
        assert_eq!(added_link.template_id, tpl_id);
        assert_eq!(added_link.priority, Some(7));
        assert_eq!(added_link.identifier.as_deref(), Some("ID3"));
        assert_eq!(added_link.feature_rule.as_deref(), Some("F3"));
        assert_eq!(added_link.remark.as_deref(), Some("L3"));
        assert_eq!(added_link.created_by, "bob");
        assert_eq!(added_link.updated_by, "bob");
        assert_eq!(added_link.sup.as_ref().unwrap().code, "SUP-3");
        assert!(!synced_sups.sups.iter().any(|link| link.sup_id == sup1));

        assert_eq!(repo.delete_by_ids(&[]).unwrap(), 0);
        assert_eq!(repo.delete_by_ids(&[tpl_id]).unwrap(), 1);
        assert_eq!(rule_count(&conn, tpl_id), 0);
        assert_eq!(sup_link_count(&conn, tpl_id), 0);
        let remaining_sups: i64 = conn
            .query_row("SELECT COUNT(*) FROM ocr_label_sup", [], |row| row.get(0))
            .unwrap();
        assert_eq!(remaining_sups, 3);
        assert!(repo.find_detail_by_id(tpl_id).unwrap().is_none());

        drop(conn);
        cleanup(&dir);
    }

    #[test]
    fn should_count_rule_references_across_templates() {
        let (dir, conn) = setup_connection();
        let repo = OcrLabelTplRepo(&conn);

        assert_eq!(repo.count_rule_refs(&[]).unwrap(), 0);
        assert_eq!(repo.count_rule_refs(&["none".to_owned()]).unwrap(), 0);

        let tpl_a = repo
            .insert(&template("TPL-R1", "模板一", 0, true), "alice")
            .unwrap();
        let tpl_b = repo
            .insert(&template("TPL-R2", "模板二", 1, false), "alice")
            .unwrap();
        repo.sync_rules(
            tpl_a,
            &[
                rule("lotno", Some("e-lot"), true, None),
                rule("qty", None, false, None),
            ],
            "alice",
        )
        .unwrap();
        repo.sync_rules(tpl_b, &[rule("lotno", Some("e-lot2"), true, None)], "alice")
            .unwrap();

        assert_eq!(repo.count_rule_refs(&["lotno".to_owned()]).unwrap(), 2);
        assert_eq!(repo.count_rule_refs(&["qty".to_owned()]).unwrap(), 1);
        assert_eq!(
            repo.count_rule_refs(&["lotno".to_owned(), "qty".to_owned()])
                .unwrap(),
            3
        );
        assert_eq!(repo.count_rule_refs(&["missing".to_owned()]).unwrap(), 0);

        drop(conn);
        cleanup(&dir);
    }
}
