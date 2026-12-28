//! 供应商服务：查询、保存唯一性校验、删除关联预检与 Excel 导入原子写入。
//!
//! 核心逻辑：读取委托 `OcrLabelSupRepo`；保存以编码全局唯一为约束，备注按
//! `java_trim` 归一后落库；删除前先检查标签模板与供应商物料关联并分别返回
//! 阻止文案；导入先按「先重复后空白」收集行级错误，存在错误时不写库，否则在
//! 单事务内按编码批量预查并快照覆盖或新增，更新时备注空串保留原值，新增时
//! 备注空串归一为 `None`。

use std::collections::{BTreeSet, HashMap};

use r2d2::PooledConnection;
use r2d2_sqlite::SqliteConnectionManager;

use crate::db::repo_ocr_label_sup::OcrLabelSupRepo;
use crate::db::{DbError, DbPool, classify_sqlite};
use crate::error::{AppError, BusinessCode};
use crate::excel::SupImportRow;
use crate::javacompat::str::java_is_blank;
use crate::model::{OcrLabelSup, OcrLabelSupListItem, normalize_trimmed_text};
use crate::paging::{PageQuery, PageResult};

/// 删除被标签模板关联的供应商时的阻止文案。
const DELETE_TEMPLATE_LINKED: &str = "供应商已被标签模板关联，无法删除";
/// 删除被供应商物料引用的供应商时的阻止文案。
const DELETE_MATERIAL_LINKED: &str = "供应商已被供应商物料引用，无法删除";
/// 更新供应商时目标主键不存在内部的提示。
const SUP_NOT_FOUND_PREFIX: &str = "供应商不存在: id=";
/// 写入后回读失败时的内部错误提示。
const RELOAD_FAILED: &str = "保存供应商后回读失败";

/// 供应商 Excel 导入结果摘要。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SupImportSummary {
    /// 实际新插入的供应商数。
    pub inserted: usize,
    /// 库中已存在同编码而被覆盖更新的供应商数。
    pub updated: usize,
}

/// 供应商服务，借连接池按需取得数据库连接。
pub struct OcrLabelSupService {
    /// SQLCipher 连接池。
    pool: DbPool,
}

impl OcrLabelSupService {
    /// 创建供应商服务。
    ///
    /// 形参 `pool`：已迁移的 SQLCipher 连接池。
    pub fn new(pool: DbPool) -> Self {
        Self { pool }
    }

    /// 分页查询供应商；关键字忽略大小写匹配编码/名称并统计关联模板数。
    ///
    /// 形参 `query`：分页、排序与筛选参数。
    pub fn page(&self, query: PageQuery) -> Result<PageResult<OcrLabelSupListItem>, AppError> {
        let conn = self.connection()?;
        Ok(OcrLabelSupRepo(&conn).page(&query)?)
    }

    /// 查询全部供应商（含禁用），按编码升序。
    pub fn find_all(&self) -> Result<Vec<OcrLabelSup>, AppError> {
        let conn = self.connection()?;
        Ok(OcrLabelSupRepo(&conn).find_all()?)
    }

    /// 查询启用的供应商，按编码升序。
    pub fn find_enabled(&self) -> Result<Vec<OcrLabelSup>, AppError> {
        let conn = self.connection()?;
        Ok(OcrLabelSupRepo(&conn).find_enabled_ordered_by_code()?)
    }

    /// 按主键查询供应商；不存在时返回 `None`。
    ///
    /// 形参 `id`：供应商主键。
    pub fn find_by_id(&self, id: i64) -> Result<Option<OcrLabelSup>, AppError> {
        let conn = self.connection()?;
        Ok(OcrLabelSupRepo(&conn).find_by_id(id)?)
    }

    /// 保存供应商（新增或更新），返回含完整审计列的持久化实体。
    ///
    /// 备注先经 `java_trim` 归一，空串落库为 `None`；编码与他人的记录冲突时
    /// 返回业务错误，编辑自身同编码允许。
    ///
    /// 形参 `sup`：待保存的供应商实体，`id == 0` 表示新增；
    /// 形参 `actor`：当前操作人，写入创建/更新审计列。
    pub fn save(&self, sup: &OcrLabelSup, actor: &str) -> Result<OcrLabelSup, AppError> {
        let mut conn = self.connection()?;
        let tx = conn.transaction().map_err(classify_sqlite)?;
        let saved = {
            let repo = OcrLabelSupRepo(&tx);
            if let Some(existing) = repo.find_by_code(&sup.code)?
                && existing.id != sup.id
            {
                return Err(duplicate_code_error(&sup.code));
            }
            let mut entity = sup.clone();
            entity.remark = sup.remark.as_deref().and_then(normalize_trimmed_text);
            let id = if sup.id == 0 {
                repo.insert(&entity, actor)?
            } else {
                if repo.find_by_id(sup.id)?.is_none() {
                    return Err(AppError::business(
                        BusinessCode::BusinessError,
                        format!("{SUP_NOT_FOUND_PREFIX}{}", sup.id),
                    ));
                }
                repo.update(&entity, actor)?;
                sup.id
            };
            repo.find_by_id(id)?
                .ok_or_else(|| AppError::internal(RELOAD_FAILED))?
        };
        tx.commit().map_err(classify_sqlite)?;
        Ok(saved)
    }

    /// 批量删除供应商；删除前检查标签模板关联与供应商物料引用。
    ///
    /// 空集合直接返回；存在模板关联时优先报模板关联文案，其次报物料引用文案，
    /// 任一检查命中时整批不删除。
    ///
    /// 形参 `ids`：待删除的供应商主键列表。
    pub fn delete(&self, ids: &[i64]) -> Result<(), AppError> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut conn = self.connection()?;
        let tx = conn.transaction().map_err(classify_sqlite)?;
        {
            let repo = OcrLabelSupRepo(&tx);
            if repo.count_template_links(ids)? > 0 {
                return Err(AppError::business(
                    BusinessCode::BusinessError,
                    DELETE_TEMPLATE_LINKED,
                ));
            }
            if repo.count_material_links(ids)? > 0 {
                return Err(AppError::business(
                    BusinessCode::BusinessError,
                    DELETE_MATERIAL_LINKED,
                ));
            }
            repo.delete_by_ids(ids)?;
        }
        tx.commit().map_err(classify_sqlite)?;
        Ok(())
    }

    /// 批量导入供应商：全量校验后原子写入，返回新增与更新计数。
    ///
    /// 校验错误先收集 Excel 内重复行，再收集空白编码/名称（均按行号标注），
    /// 存在任一错误时不写库；已存在同编码时覆盖名称与启用状态并保留主键与
    /// 创建审计列，备注非空才覆盖；新增时备注空串归一为 `None`。
    ///
    /// 形参 `rows`：解析器产出的导入数据行；
    /// 形参 `actor`：当前操作人，写入创建/更新审计列。
    pub fn import_all(
        &self,
        rows: &[SupImportRow],
        actor: &str,
    ) -> Result<SupImportSummary, AppError> {
        if rows.is_empty() {
            return Ok(SupImportSummary {
                inserted: 0,
                updated: 0,
            });
        }
        let mut errors = Vec::new();
        // 校验 1：Excel 内编码重复，首次出现的行号作为基准，后续行报错。
        let mut seen_row_nums: HashMap<&str, usize> = HashMap::new();
        for row in rows {
            if let Some(&first_row_num) = seen_row_nums.get(row.code.as_str()) {
                errors.push(format!(
                    "第{}行: 供应商编码 \"{}\" 与第{}行重复",
                    row.row_num, row.code, first_row_num
                ));
            } else {
                seen_row_nums.insert(row.code.as_str(), row.row_num);
            }
        }
        // 校验 2：编码/名称空白兜底（解析层已拦截，此处覆盖直调路径）。
        for row in rows {
            if java_is_blank(&row.code) {
                errors.push(format!("第{}行: 供应商编码不能为空", row.row_num));
            }
            if java_is_blank(&row.name) {
                errors.push(format!("第{}行: 供应商名称不能为空", row.row_num));
            }
        }
        if !errors.is_empty() {
            return Err(AppError::business(
                BusinessCode::BusinessError,
                errors.join("\n"),
            ));
        }

        let mut conn = self.connection()?;
        let tx = conn.transaction().map_err(classify_sqlite)?;
        let (inserted, updated) = {
            let repo = OcrLabelSupRepo(&tx);
            let codes: BTreeSet<String> = rows.iter().map(|row| row.code.clone()).collect();
            let existing: HashMap<String, OcrLabelSup> = repo
                .find_by_code_in(&codes)?
                .into_iter()
                .map(|sup| (sup.code.clone(), sup))
                .collect();
            let mut inserted = 0;
            let mut updated = 0;
            for row in rows {
                if let Some(original) = existing.get(&row.code) {
                    let mut changed = original.clone();
                    changed.name = row.name.clone();
                    changed.enabled = row.enabled;
                    // 备注为可选列：非空才覆盖，空串保留库中原值。
                    if let Some(remark) = normalize_trimmed_text(&row.remark) {
                        changed.remark = Some(remark);
                    }
                    // 对齐 JPA 脏检查：同编码且字段未变化时不写库，保留原更新审计列；
                    // 计数仍按源口径把已存在行计为 updated。
                    if changed.name != original.name
                        || changed.enabled != original.enabled
                        || changed.remark != original.remark
                    {
                        repo.update(&changed, actor)?;
                    }
                    updated += 1;
                } else {
                    let created = OcrLabelSup {
                        id: 0,
                        code: row.code.clone(),
                        name: row.name.clone(),
                        enabled: row.enabled,
                        remark: normalize_trimmed_text(&row.remark),
                        created_by: String::new(),
                        created_at: String::new(),
                        updated_by: String::new(),
                        updated_at: String::new(),
                    };
                    repo.insert(&created, actor)?;
                    inserted += 1;
                }
            }
            (inserted, updated)
        };
        tx.commit().map_err(classify_sqlite)?;
        Ok(SupImportSummary { inserted, updated })
    }

    /// 从连接池取得连接；池等待超时等故障收敛为内部错误。
    fn connection(&self) -> Result<PooledConnection<SqliteConnectionManager>, AppError> {
        self.pool
            .get()
            .map_err(|error| AppError::from(DbError::Pool(error.to_string())))
    }
}

/// 构造供应商编码重复的业务错误。
///
/// 形参 `code`：与既有记录冲突的供应商编码。
fn duplicate_code_error(code: &str) -> AppError {
    AppError::business(
        BusinessCode::BusinessError,
        format!("供应商编码 \"{code}\" 已存在"),
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fmt::Debug;

    use rusqlite::params;

    use crate::db::DbPool;
    use crate::error::{AppError, BusinessCode};
    use crate::excel::SupImportRow;
    use crate::model::OcrLabelSup;
    use crate::paging::PageQuery;
    use crate::service::test_support::{cleanup, setup_database};

    use super::{OcrLabelSupService, SupImportSummary};

    /// 测试固定审计时间。
    const NOW: &str = "2026-01-01 00:00:00";

    /// 构造未持久化的供应商实体。
    ///
    /// 形参 `code`：供应商编码；
    /// 形参 `name`：供应商名称；
    /// 形参 `enabled`：是否启用；
    /// 形参 `remark`：备注。
    fn new_sup(code: &str, name: &str, enabled: bool, remark: Option<&str>) -> OcrLabelSup {
        OcrLabelSup {
            id: 0,
            code: code.to_owned(),
            name: name.to_owned(),
            enabled,
            remark: remark.map(str::to_owned),
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        }
    }

    /// 构造供应商导入数据行。
    ///
    /// 形参 `row_num`：Excel 行号；
    /// 形参 `code`：供应商编码；
    /// 形参 `name`：供应商名称；
    /// 形参 `enabled`：是否启用；
    /// 形参 `remark`：备注。
    fn import_row(
        row_num: usize,
        code: &str,
        name: &str,
        enabled: bool,
        remark: &str,
    ) -> SupImportRow {
        SupImportRow {
            row_num,
            code: code.to_owned(),
            name: name.to_owned(),
            enabled,
            remark: remark.to_owned(),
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

    /// 统计供应商表记录数。
    ///
    /// 形参 `pool`：测试连接池。
    fn count_suppliers(pool: &DbPool) -> i64 {
        let conn = pool.get().unwrap();
        conn.query_row("SELECT COUNT(*) FROM ocr_label_sup", [], |row| row.get(0))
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

    /// 直接写入一条模板-供应商关联。
    ///
    /// 形参 `pool`：测试连接池；
    /// 形参 `template_id`：模板主键；
    /// 形参 `sup_id`：供应商主键。
    fn link_template(pool: &DbPool, template_id: i64, sup_id: i64) {
        let conn = pool.get().unwrap();
        conn.execute(
            "INSERT INTO ocr_label_tpl_sup \
             (template_id, sup_id, created_by, created_at, updated_by, updated_at) \
             VALUES (?1, ?2, 'alice', ?3, 'alice', ?3)",
            params![template_id, sup_id, NOW],
        )
        .unwrap();
    }

    /// 直接写入一条供应商物料关联。
    ///
    /// 形参 `pool`：测试连接池；
    /// 形参 `sup_id`：供应商主键；
    /// 形参 `sup_mtrl_code`：供应商物料编码。
    fn insert_material(pool: &DbPool, sup_id: i64, sup_mtrl_code: &str) {
        let conn = pool.get().unwrap();
        conn.execute(
            "INSERT INTO ocr_label_sup_mtrl \
             (sup_id, sup_mtrl_code, mtrl_code, created_by, created_at, updated_by, updated_at) \
             VALUES (?1, ?2, 'M-1', 'alice', ?3, 'alice', ?3)",
            params![sup_id, sup_mtrl_code, NOW],
        )
        .unwrap();
    }

    #[test]
    fn should_reject_duplicate_supplier_code() {
        let (dir, pool) = setup_database();
        let service = OcrLabelSupService::new(pool.clone());

        let first = service
            .save(&new_sup("SUP-1", "供应商一", true, None), "alice")
            .unwrap();
        assert!(first.id > 0);
        assert_eq!(first.code, "SUP-1");

        let duplicate = service.save(&new_sup("SUP-1", "重复", true, None), "alice");
        assert_eq!(business_message(duplicate), "供应商编码 \"SUP-1\" 已存在");
        assert_eq!(count_suppliers(&pool), 1);

        // 编辑自身同编码允许。
        let mut edited = first.clone();
        edited.name = "供应商一改".to_owned();
        let saved = service.save(&edited, "bob").unwrap();
        assert_eq!(saved.id, first.id);
        assert_eq!(saved.name, "供应商一改");
        assert_eq!(saved.created_by, "alice");
        assert_eq!(saved.updated_by, "bob");

        // 编辑改成他人编码报错且不落库。
        let second = service
            .save(&new_sup("SUP-2", "供应商二", true, None), "alice")
            .unwrap();
        let mut conflict = saved.clone();
        conflict.code = "SUP-2".to_owned();
        assert_eq!(
            business_message(service.save(&conflict, "bob")),
            "供应商编码 \"SUP-2\" 已存在"
        );
        assert_eq!(service.find_by_id(first.id).unwrap().unwrap().code, "SUP-1");
        assert_eq!(
            service.find_by_id(second.id).unwrap().unwrap().code,
            "SUP-2"
        );

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_delete_suppliers_and_precheck_template_and_material_links() {
        let (dir, pool) = setup_database();
        let service = OcrLabelSupService::new(pool.clone());

        let plain = service
            .save(&new_sup("SUP-P", "无关联一", true, None), "alice")
            .unwrap();
        let plain2 = service
            .save(&new_sup("SUP-Q", "无关联二", true, None), "alice")
            .unwrap();
        let tpl_linked = service
            .save(&new_sup("SUP-T", "模板关联", true, None), "alice")
            .unwrap();
        let mtrl_linked = service
            .save(&new_sup("SUP-M", "物料关联", true, None), "alice")
            .unwrap();
        let both_linked = service
            .save(&new_sup("SUP-B", "两类关联", true, None), "alice")
            .unwrap();

        let template_id = insert_template(&pool, "TPL-1");
        link_template(&pool, template_id, tpl_linked.id);
        link_template(&pool, template_id, both_linked.id);
        insert_material(&pool, mtrl_linked.id, "M-1");
        insert_material(&pool, both_linked.id, "B-1");

        // 空 ids 无操作。
        service.delete(&[]).unwrap();
        assert!(service.find_by_id(plain.id).unwrap().is_some());

        // 存在模板关联时优先报告模板文案且数据保留。
        assert_eq!(
            business_message(service.delete(&[tpl_linked.id])),
            "供应商已被标签模板关联，无法删除"
        );
        assert!(service.find_by_id(tpl_linked.id).unwrap().is_some());

        // 仅存在物料关联时报告物料文案且数据保留。
        assert_eq!(
            business_message(service.delete(&[mtrl_linked.id])),
            "供应商已被供应商物料引用，无法删除"
        );
        assert!(service.find_by_id(mtrl_linked.id).unwrap().is_some());

        // 两类关联并存优先报模板文案。
        assert_eq!(
            business_message(service.delete(&[both_linked.id])),
            "供应商已被标签模板关联，无法删除"
        );
        assert!(service.find_by_id(both_linked.id).unwrap().is_some());

        // 批量中混入被引用供应商时整体不删除。
        assert_eq!(
            business_message(service.delete(&[plain.id, mtrl_linked.id])),
            "供应商已被供应商物料引用，无法删除"
        );
        assert!(service.find_by_id(plain.id).unwrap().is_some());

        // 无关联批量删除成功。
        service.delete(&[plain.id, plain2.id]).unwrap();
        assert!(service.find_by_id(plain.id).unwrap().is_none());
        assert!(service.find_by_id(plain2.id).unwrap().is_none());
        assert_eq!(count_suppliers(&pool), 3);

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_page_suppliers_with_keyword_and_enabled_list() {
        let (dir, pool) = setup_database();
        let service = OcrLabelSupService::new(pool.clone());

        let sup_a = service
            .save(&new_sup("SUP-A", "Alpha", true, None), "alice")
            .unwrap();
        let sup_b = service
            .save(&new_sup("SUP-B", "Beta", true, None), "alice")
            .unwrap();
        let sup_c = service
            .save(&new_sup("sup-c", "Gamma", false, None), "alice")
            .unwrap();
        let sup_x = service
            .save(&new_sup("X-9", "Delta", true, None), "alice")
            .unwrap();

        let page = service
            .page(
                PageQuery::default()
                    .with_filters(BTreeMap::from([("keyword".to_owned(), "alpha".to_owned())])),
            )
            .unwrap();
        assert_eq!(page.total_elements, 1);
        assert_eq!(page.content.len(), 1);
        assert_eq!(page.content[0].sup.id, sup_a.id);
        assert_eq!(page.content[0].sup.code, "SUP-A");
        assert_eq!(page.content[0].template_count, 0);

        let trimmed_keyword = service
            .page(PageQuery::default().with_filters(BTreeMap::from([(
                "keyword".to_owned(),
                " sup-b ".to_owned(),
            )])))
            .unwrap();
        assert_eq!(trimmed_keyword.total_elements, 1);
        assert_eq!(trimmed_keyword.content[0].sup.id, sup_b.id);

        let no_match = service
            .page(
                PageQuery::default()
                    .with_filters(BTreeMap::from([("keyword".to_owned(), "zzz".to_owned())])),
            )
            .unwrap();
        assert!(no_match.content.is_empty());
        assert_eq!(no_match.total_elements, 0);

        let default_page = service.page(PageQuery::default()).unwrap();
        assert_eq!(default_page.total_elements, 4);
        assert_eq!(default_page.content.len(), 4);

        let enabled_codes: Vec<String> = service
            .find_enabled()
            .unwrap()
            .into_iter()
            .map(|sup| sup.code)
            .collect();
        assert_eq!(enabled_codes, ["SUP-A", "SUP-B", "X-9"]);

        let all_codes: Vec<String> = service
            .find_all()
            .unwrap()
            .into_iter()
            .map(|sup| sup.code)
            .collect();
        assert_eq!(all_codes, ["SUP-A", "SUP-B", "X-9", "sup-c"]);

        assert_eq!(service.find_by_id(sup_x.id).unwrap(), Some(sup_x));
        assert_eq!(service.find_by_id(sup_c.id).unwrap(), Some(sup_c));
        assert!(service.find_by_id(i64::MAX).unwrap().is_none());

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_find_supplier_by_id_for_edit_view() {
        let (dir, pool) = setup_database();
        let service = OcrLabelSupService::new(pool.clone());

        let plain = service
            .save(&new_sup("SUP-1", "无备注", false, None), "alice")
            .unwrap();
        let loaded_plain = service.find_by_id(plain.id).unwrap().unwrap();
        assert_eq!(loaded_plain, plain);
        assert_eq!(loaded_plain.code, "SUP-1");
        assert_eq!(loaded_plain.name, "无备注");
        assert!(!loaded_plain.enabled);
        assert!(loaded_plain.remark.is_none());
        assert_eq!(loaded_plain.created_by, "alice");
        assert_eq!(loaded_plain.updated_by, "alice");
        assert!(!loaded_plain.created_at.is_empty());
        assert_eq!(loaded_plain.created_at, loaded_plain.updated_at);

        let with_remark = service
            .save(&new_sup("SUP-2", "有备注", true, Some(" 备注 ")), "bob")
            .unwrap();
        let loaded = service.find_by_id(with_remark.id).unwrap().unwrap();
        assert_eq!(loaded, with_remark);
        assert_eq!(loaded.remark.as_deref(), Some("备注"));
        assert_eq!(loaded.created_by, "bob");
        assert_eq!(loaded.updated_by, "bob");

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_import_suppliers_atomically_with_duplicate_and_blank_errors() {
        let (dir, pool) = setup_database();
        let service = OcrLabelSupService::new(pool.clone());

        // 空行列表返回 (0,0)。
        let empty = service.import_all(&[], "alice").unwrap();
        assert_eq!(
            empty,
            SupImportSummary {
                inserted: 0,
                updated: 0
            }
        );
        assert_eq!(count_suppliers(&pool), 0);

        // Excel 内重复：首次出现保留，后续行报错。
        let duplicate_rows = vec![
            import_row(2, "A", "供应商A", true, ""),
            import_row(3, "A", "供应商A重复", true, ""),
        ];
        assert_eq!(
            business_message(service.import_all(&duplicate_rows, "alice")),
            "第3行: 供应商编码 \"A\" 与第2行重复"
        );
        assert_eq!(count_suppliers(&pool), 0);

        // 多条错误按先重复后空白的顺序换行拼接；失败时零写入。
        let mixed_rows = vec![
            import_row(2, "A", "供应商A", true, ""),
            import_row(3, "A", "供应商A重复", true, ""),
            import_row(4, " \u{3000}", "空编码", true, ""),
            import_row(5, "B", "\u{3000}", true, ""),
        ];
        assert_eq!(
            business_message(service.import_all(&mixed_rows, "alice")),
            "第3行: 供应商编码 \"A\" 与第2行重复\n\
             第4行: 供应商编码不能为空\n\
             第5行: 供应商名称不能为空"
        );
        assert_eq!(count_suppliers(&pool), 0);

        // 仅有空白错误时同样阻止整批导入。
        let blank_rows = vec![
            import_row(2, "", "名称A", true, ""),
            import_row(3, "C", "   ", true, ""),
        ];
        assert_eq!(
            business_message(service.import_all(&blank_rows, "alice")),
            "第2行: 供应商编码不能为空\n第3行: 供应商名称不能为空"
        );
        assert_eq!(count_suppliers(&pool), 0);

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_keep_supplier_audit_when_import_values_unchanged() {
        let (dir, pool) = setup_database();
        let service = OcrLabelSupService::new(pool.clone());
        let existing = service
            .save(&new_sup("SUP-1", "名称", true, Some("备注")), "alice")
            .unwrap();
        {
            let conn = pool.get().unwrap();
            conn.execute(
                "UPDATE ocr_label_sup SET updated_at = '2020-01-01 00:00:00' WHERE id = ?1",
                [existing.id],
            )
            .unwrap();
        }

        let rows = vec![import_row(2, "SUP-1", "名称", true, "")];
        let summary = service.import_all(&rows, "bob").unwrap();
        assert_eq!(
            summary,
            SupImportSummary {
                inserted: 0,
                updated: 1
            }
        );

        let reloaded = service.find_by_id(existing.id).unwrap().unwrap();
        assert_eq!(reloaded.name, "名称");
        assert_eq!(reloaded.remark.as_deref(), Some("备注"));
        assert_eq!(reloaded.updated_by, "alice");
        assert_eq!(reloaded.updated_at, "2020-01-01 00:00:00");

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_import_suppliers_updates_existing_and_preserves_remark_rules() {
        let (dir, pool) = setup_database();
        let service = OcrLabelSupService::new(pool.clone());

        let existing = service
            .save(&new_sup("SUP-1", "旧名称", true, Some("原备注")), "alice")
            .unwrap();
        {
            let conn = pool.get().unwrap();
            conn.execute(
                "UPDATE ocr_label_sup SET created_at = '2020-01-01 00:00:00', \
                 updated_at = '2020-01-01 00:00:00' WHERE id = ?1",
                [existing.id],
            )
            .unwrap();
        }

        let rows = vec![
            import_row(2, "SUP-1", "新名称", false, ""),
            import_row(3, "SUP-2", "新增一", true, ""),
            import_row(4, "SUP-3", "新增二", false, "新增备注"),
        ];
        let summary = service.import_all(&rows, "bob").unwrap();
        assert_eq!(
            summary,
            SupImportSummary {
                inserted: 2,
                updated: 1
            }
        );

        let reloaded = service.find_by_id(existing.id).unwrap().unwrap();
        assert_eq!(reloaded.id, existing.id);
        assert_eq!(reloaded.code, "SUP-1");
        assert_eq!(reloaded.name, "新名称");
        assert!(!reloaded.enabled);
        // 备注空串保留原值。
        assert_eq!(reloaded.remark.as_deref(), Some("原备注"));
        assert_eq!(reloaded.created_by, "alice");
        assert_eq!(reloaded.created_at, "2020-01-01 00:00:00");
        assert_eq!(reloaded.updated_by, "bob");
        assert_ne!(reloaded.updated_at, "2020-01-01 00:00:00");

        let all = service.find_all().unwrap();
        let added1 = all.iter().find(|sup| sup.code == "SUP-2").unwrap();
        assert_eq!(added1.name, "新增一");
        assert!(added1.enabled);
        assert!(added1.remark.is_none());
        assert_eq!(added1.created_by, "bob");
        assert_eq!(added1.updated_by, "bob");
        let added2 = all.iter().find(|sup| sup.code == "SUP-3").unwrap();
        assert_eq!(added2.name, "新增二");
        assert!(!added2.enabled);
        assert_eq!(added2.remark.as_deref(), Some("新增备注"));

        // 非空备注覆盖原值，同时仍保留 id/创建审计列。
        let update_remark = vec![import_row(5, "SUP-1", "新名称二", true, "覆盖备注")];
        let second = service.import_all(&update_remark, "carol").unwrap();
        assert_eq!(
            second,
            SupImportSummary {
                inserted: 0,
                updated: 1
            }
        );
        let reloaded_again = service.find_by_id(existing.id).unwrap().unwrap();
        assert_eq!(reloaded_again.id, existing.id);
        assert!(reloaded_again.enabled);
        assert_eq!(reloaded_again.remark.as_deref(), Some("覆盖备注"));
        assert_eq!(reloaded_again.created_by, "alice");
        assert_eq!(reloaded_again.created_at, "2020-01-01 00:00:00");
        assert_eq!(reloaded_again.updated_by, "carol");

        drop(service);
        drop(pool);
        cleanup(&dir);
    }
}
