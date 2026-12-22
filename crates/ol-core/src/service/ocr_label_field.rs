//! 目标字段服务：查询、编码唯一校验保存与删除前模板规则引用保护。
//!
//! 核心逻辑：读取委托 `OcrLabelFieldRepo`；保存以字段编码全局唯一为约束，
//! 备注按 `java_trim` 归一后落库；目标字段以编码字符串被模板规则弱引用，
//! 删除前收集待删字段的非空白编码并统计规则引用数（含禁用规则），存在引用
//! 时返回阻止文案且不删除。

use r2d2::PooledConnection;
use r2d2_sqlite::SqliteConnectionManager;

use crate::db::repo_ocr_label_field::OcrLabelFieldRepo;
use crate::db::repo_ocr_label_tpl::OcrLabelTplRepo;
use crate::db::{DbError, DbPool, classify_sqlite};
use crate::error::{AppError, BusinessCode};
use crate::javacompat::str::java_is_blank;
use crate::model::{OcrLabelField, normalize_trimmed_text};
use crate::paging::{PageQuery, PageResult};

/// 更新目标字段时目标主键不存在内部的提示。
const FIELD_NOT_FOUND_PREFIX: &str = "目标字段不存在: id=";
/// 写入后回读失败时的内部错误提示。
const RELOAD_FAILED: &str = "保存目标字段后回读失败";

/// 目标字段服务，借连接池按需取得数据库连接。
pub struct OcrLabelFieldService {
    /// SQLCipher 连接池。
    pool: DbPool,
}

impl OcrLabelFieldService {
    /// 创建目标字段服务。
    ///
    /// 形参 `pool`：已迁移的 SQLCipher 连接池。
    pub fn new(pool: DbPool) -> Self {
        Self { pool }
    }

    /// 分页查询目标字段；忽略筛选条件，按白名单排序。
    ///
    /// 形参 `query`：分页、排序与筛选参数。
    pub fn page(&self, query: PageQuery) -> Result<PageResult<OcrLabelField>, AppError> {
        let conn = self.connection()?;
        Ok(OcrLabelFieldRepo(&conn).page(&query)?)
    }

    /// 查询全部目标字段（含禁用），按字段编码升序。
    pub fn find_all(&self) -> Result<Vec<OcrLabelField>, AppError> {
        let conn = self.connection()?;
        Ok(OcrLabelFieldRepo(&conn).find_all_ordered_by_field_code()?)
    }

    /// 查询启用的目标字段，按字段编码升序。
    pub fn find_enabled(&self) -> Result<Vec<OcrLabelField>, AppError> {
        let conn = self.connection()?;
        Ok(OcrLabelFieldRepo(&conn).find_enabled_ordered_by_field_code()?)
    }

    /// 按主键查询目标字段；不存在时返回 `None`。
    ///
    /// 形参 `id`：目标字段主键。
    pub fn find_by_id(&self, id: i64) -> Result<Option<OcrLabelField>, AppError> {
        let conn = self.connection()?;
        Ok(OcrLabelFieldRepo(&conn).find_by_id(id)?)
    }

    /// 保存目标字段（新增或更新），返回含完整审计列的持久化实体。
    ///
    /// 备注先经 `java_trim` 归一，空串落库为 `None`；字段编码与他人的记录冲突
    /// 时返回业务错误，编辑自身同编码允许。
    ///
    /// 形参 `field`：待保存的目标字段实体，`id == 0` 表示新增；
    /// 形参 `actor`：当前操作人，写入创建/更新审计列。
    pub fn save(&self, field: &OcrLabelField, actor: &str) -> Result<OcrLabelField, AppError> {
        let mut conn = self.connection()?;
        let tx = conn.transaction().map_err(classify_sqlite)?;
        let saved = {
            let repo = OcrLabelFieldRepo(&tx);
            if let Some(existing) = repo.find_by_field_code(&field.field_code)?
                && existing.id != field.id
            {
                return Err(duplicate_code_error(&field.field_code));
            }
            let mut entity = field.clone();
            entity.remark = field.remark.as_deref().and_then(normalize_trimmed_text);
            let id = if field.id == 0 {
                repo.insert(&entity, actor)?
            } else {
                if repo.find_by_id(field.id)?.is_none() {
                    return Err(AppError::business(
                        BusinessCode::BusinessError,
                        format!("{FIELD_NOT_FOUND_PREFIX}{}", field.id),
                    ));
                }
                repo.update(&entity, actor)?;
                field.id
            };
            repo.find_by_id(id)?
                .ok_or_else(|| AppError::internal(RELOAD_FAILED))?
        };
        tx.commit().map_err(classify_sqlite)?;
        Ok(saved)
    }

    /// 批量删除目标字段；删除前检查模板规则引用（含禁用规则）。
    ///
    /// 空集合直接返回；仅非空白编码参与引用统计，存在引用时返回阻止文案且
    /// 整批不删除。
    ///
    /// 形参 `ids`：待删除的目标字段主键列表。
    pub fn delete(&self, ids: &[i64]) -> Result<(), AppError> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut conn = self.connection()?;
        let tx = conn.transaction().map_err(classify_sqlite)?;
        {
            let repo = OcrLabelFieldRepo(&tx);
            let codes: Vec<String> = repo
                .find_by_ids(ids)?
                .into_iter()
                .map(|field| field.field_code)
                .filter(|code| !java_is_blank(code))
                .collect();
            if !codes.is_empty() {
                let ref_count = OcrLabelTplRepo(&tx).count_rule_refs(&codes)?;
                if ref_count > 0 {
                    return Err(AppError::business(
                        BusinessCode::BusinessError,
                        format!("所选字段已被 {ref_count} 条模板规则引用,请先调整规则或改用禁用"),
                    ));
                }
            }
            repo.delete_by_ids(ids)?;
        }
        tx.commit().map_err(classify_sqlite)?;
        Ok(())
    }

    /// 从连接池取得连接；池等待超时等故障收敛为内部错误。
    fn connection(&self) -> Result<PooledConnection<SqliteConnectionManager>, AppError> {
        self.pool
            .get()
            .map_err(|error| AppError::from(DbError::Pool(error.to_string())))
    }
}

/// 构造字段编码重复的业务错误。
///
/// 形参 `field_code`：与既有记录冲突的字段编码。
fn duplicate_code_error(field_code: &str) -> AppError {
    AppError::business(
        BusinessCode::BusinessError,
        format!("字段编码 \"{field_code}\" 已存在"),
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fmt::Debug;

    use rusqlite::params;

    use crate::db::DbPool;
    use crate::error::{AppError, BusinessCode};
    use crate::model::OcrLabelField;
    use crate::paging::{PageQuery, SortSpec};
    use crate::service::test_support::{cleanup, setup_database};

    use super::OcrLabelFieldService;

    /// 测试固定审计时间。
    const NOW: &str = "2026-01-01 00:00:00";

    /// 构造未持久化的目标字段实体。
    ///
    /// 形参 `code`：字段编码；
    /// 形参 `name`：字段名称；
    /// 形参 `enabled`：是否启用；
    /// 形参 `remark`：备注。
    fn new_field(code: &str, name: &str, enabled: bool, remark: Option<&str>) -> OcrLabelField {
        OcrLabelField {
            id: 0,
            field_code: code.to_owned(),
            field_name: name.to_owned(),
            enabled,
            remark: remark.map(str::to_owned),
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        }
    }

    /// 提取业务错误消息并断言错误类别为 `BusinessError`。
    ///
    /// 形参 `result`：被测操作返回结果。
    fn business_message<T: Debug>(result: Result<T, AppError>) -> String {
        match result {
            Err(AppError::Business(BusinessCode::BusinessError, message)) => message,
            other => panic!("期望业务错误，实际：{other:?}"),
        }
    }

    /// 按字段编码直接查询主键。
    ///
    /// 形参 `pool`：测试连接池；
    /// 形参 `code`：字段编码。
    fn field_id_by_code(pool: &DbPool, code: &str) -> i64 {
        let conn = pool.get().unwrap();
        conn.query_row(
            "SELECT id FROM ocr_label_field WHERE field_code = ?1",
            [code],
            |row| row.get(0),
        )
        .unwrap()
    }

    /// 直接插入一条标签模板并返回主键。
    ///
    /// 形参 `pool`：测试连接池；
    /// 形参 `code`：模板编码。
    fn insert_template(pool: &DbPool, code: &str) -> i64 {
        let conn = pool.get().unwrap();
        conn.execute(
            "INSERT INTO ocr_label_tpl \
             (code, name, priority, enabled, created_by, created_at, updated_by, updated_at) \
             VALUES (?1, ?1, 0, 1, 'alice', ?2, 'alice', ?2)",
            params![code, NOW],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    /// 直接写入一条模板规则。
    ///
    /// 形参 `pool`：测试连接池；
    /// 形参 `template_id`：所属模板主键；
    /// 形参 `target_field`：目标字段编码；
    /// 形参 `enabled`：规则是否启用。
    fn insert_rule(pool: &DbPool, template_id: i64, target_field: &str, enabled: bool) {
        let conn = pool.get().unwrap();
        conn.execute(
            "INSERT INTO ocr_label_tpl_rule \
             (template_id, target_field, enabled, created_by, created_at, updated_by, updated_at) \
             VALUES (?1, ?2, ?3, 'alice', ?4, 'alice', ?4)",
            params![template_id, target_field, enabled, NOW],
        )
        .unwrap();
    }

    #[test]
    fn should_reject_duplicate_field_code() {
        let (dir, pool) = setup_database();
        let service = OcrLabelFieldService::new(pool.clone());

        // 迁移种子含 lotno/qty，新增重复应被拒绝。
        let duplicate = service.save(&new_field("lotno", "批号2", true, None), "alice");
        assert_eq!(business_message(duplicate), "字段编码 \"lotno\" 已存在");

        let created = service
            .save(
                &new_field("custom", "自定义", true, Some(" 备注 ")),
                "alice",
            )
            .unwrap();
        assert!(created.id > 0);
        assert_eq!(created.field_code, "custom");
        assert_eq!(created.remark.as_deref(), Some("备注"));
        assert_eq!(created.created_by, "alice");

        // 编辑自身同编码允许。
        let mut edited = created.clone();
        edited.field_name = "自定义二".to_owned();
        let saved = service.save(&edited, "bob").unwrap();
        assert_eq!(saved.id, created.id);
        assert_eq!(saved.field_name, "自定义二");
        assert_eq!(saved.created_by, "alice");
        assert_eq!(saved.updated_by, "bob");

        // 编辑改成他人编码报错且不落库。
        let mut conflict = saved.clone();
        conflict.field_code = "qty".to_owned();
        assert_eq!(
            business_message(service.save(&conflict, "bob")),
            "字段编码 \"qty\" 已存在"
        );
        assert_eq!(
            service.find_by_id(created.id).unwrap().unwrap().field_code,
            "custom"
        );

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_delete_field_guard_rule_references() {
        let (dir, pool) = setup_database();
        let service = OcrLabelFieldService::new(pool.clone());

        let lotno_id = field_id_by_code(&pool, "lotno");
        let qty_id = field_id_by_code(&pool, "qty");

        // 两条规则引用 lotno（含一条禁用规则），引用计数应为 2。
        let tpl1 = insert_template(&pool, "TPL-1");
        let tpl2 = insert_template(&pool, "TPL-2");
        insert_rule(&pool, tpl1, "lotno", true);
        insert_rule(&pool, tpl2, "lotno", false);

        assert_eq!(
            business_message(service.delete(&[lotno_id])),
            "所选字段已被 2 条模板规则引用,请先调整规则或改用禁用"
        );
        assert!(service.find_by_id(lotno_id).unwrap().is_some());

        // 空 ids 无操作。
        service.delete(&[]).unwrap();
        assert!(service.find_by_id(lotno_id).unwrap().is_some());

        // 无引用字段可删除。
        service.delete(&[qty_id]).unwrap();
        assert!(service.find_by_id(qty_id).unwrap().is_none());

        // 空白编码（java_is_blank）不计入引用查询，即使存在同值规则也可删除。
        {
            let conn = pool.get().unwrap();
            conn.execute(
                "INSERT INTO ocr_label_field \
                 (field_code, field_name, enabled, remark, created_by, created_at, \
                  updated_by, updated_at) \
                 VALUES (?1, '空白编码', 1, NULL, 'alice', ?2, 'alice', ?2)",
                params!["\u{3000}", NOW],
            )
            .unwrap();
            let blank_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO ocr_label_tpl_rule \
                 (template_id, target_field, enabled, created_by, created_at, \
                  updated_by, updated_at) \
                 VALUES (?1, ?2, 1, 'alice', ?3, 'alice', ?3)",
                params![tpl1, "\u{3000}", NOW],
            )
            .unwrap();
            drop(conn);
            service.delete(&[blank_id]).unwrap();
            assert!(service.find_by_id(blank_id).unwrap().is_none());
        }

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_find_all_and_enabled_and_by_id() {
        let (dir, pool) = setup_database();
        let service = OcrLabelFieldService::new(pool.clone());

        let disabled = service
            .save(&new_field("aaa_disabled", "停用字段", false, None), "alice")
            .unwrap();

        let all = service.find_all().unwrap();
        let all_codes: Vec<&str> = all.iter().map(|field| field.field_code.as_str()).collect();
        assert_eq!(
            all_codes,
            [
                "aaa_disabled",
                "dc",
                "lotno",
                "mf_date",
                "qty",
                "sku_code",
                "sup_mtrl_code"
            ]
        );
        assert!(!all[0].enabled);

        let enabled = service.find_enabled().unwrap();
        let enabled_codes: Vec<&str> = enabled
            .iter()
            .map(|field| field.field_code.as_str())
            .collect();
        assert_eq!(
            enabled_codes,
            ["dc", "lotno", "mf_date", "qty", "sku_code", "sup_mtrl_code"]
        );

        assert_eq!(service.find_by_id(disabled.id).unwrap(), Some(disabled));
        assert!(service.find_by_id(i64::MAX).unwrap().is_none());

        // page 忽略 filters。
        let page = service
            .page(PageQuery::new(
                0,
                20,
                Some(SortSpec {
                    key: "field_code".to_owned(),
                    ascending: true,
                }),
                BTreeMap::from([("keyword".to_owned(), "not-exist".to_owned())]),
            ))
            .unwrap();
        let page_codes: Vec<&str> = page
            .content
            .iter()
            .map(|field| field.field_code.as_str())
            .collect();
        assert_eq!(page_codes, all_codes);
        assert_eq!(page.total_elements, 7);
        assert_eq!(page.page_size, 20);
        assert_eq!(page.total_pages, 1);

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_normalize_field_remark() {
        let (dir, pool) = setup_database();
        let service = OcrLabelFieldService::new(pool.clone());

        let whitespace = service
            .save(
                &new_field("f_blank", "空白备注", true, Some(" \t ")),
                "alice",
            )
            .unwrap();
        assert!(whitespace.remark.is_none());
        assert!(
            service
                .find_by_id(whitespace.id)
                .unwrap()
                .unwrap()
                .remark
                .is_none()
        );

        let empty = service
            .save(&new_field("f_empty", "空串备注", true, Some("")), "alice")
            .unwrap();
        assert!(empty.remark.is_none());

        let none = service
            .save(&new_field("f_none", "无备注", true, None), "alice")
            .unwrap();
        assert!(none.remark.is_none());

        let trimmed = service
            .save(
                &new_field("f_trim", "裁剪备注", true, Some(" 备注 ")),
                "alice",
            )
            .unwrap();
        assert_eq!(trimmed.remark.as_deref(), Some("备注"));
        assert_eq!(
            service
                .find_by_id(trimmed.id)
                .unwrap()
                .unwrap()
                .remark
                .as_deref(),
            Some("备注")
        );

        let mut cleared = trimmed.clone();
        cleared.remark = Some("   ".to_owned());
        let saved = service.save(&cleared, "bob").unwrap();
        assert!(saved.remark.is_none());
        assert!(
            service
                .find_by_id(trimmed.id)
                .unwrap()
                .unwrap()
                .remark
                .is_none()
        );

        drop(service);
        drop(pool);
        cleanup(&dir);
    }
}
