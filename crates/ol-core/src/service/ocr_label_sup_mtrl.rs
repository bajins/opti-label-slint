//! 供应商物料服务：查询、编码清洗保存、删除、反查与 Excel 导入原子写入。
//!
//! 核心逻辑：读取与分页委托 `OcrLabelSupMtrlRepo`（JOIN 填充供应商编码/名称）；
//! 保存前剥离两编码两端空白字符并校验供应商存在与两编码非空白，按
//! `(sup_id, sup_mtrl_code)` 排除自身查重；导入在单事务内先收集三元组重复、
//! 供应商不存在、与库或批内同 pair 不同 mtrl 冲突的行级错误，存在错误时整体
//! 不写入，否则幂等跳过相同三元组（备注非空且不同才补写）并插入新记录。

use std::collections::{BTreeSet, HashMap};

use r2d2::PooledConnection;
use r2d2_sqlite::SqliteConnectionManager;

use crate::db::repo_ocr_label_sup::OcrLabelSupRepo;
use crate::db::repo_ocr_label_sup_mtrl::OcrLabelSupMtrlRepo;
use crate::db::{DbError, DbPool, classify_sqlite};
use crate::error::{AppError, BusinessCode};
use crate::excel::SupMtrlImportRow;
use crate::javacompat::str::{java_is_blank, strip_blank_chars};
use crate::model::{OcrLabelSupMtrl, normalize_trimmed_text};
use crate::paging::{PageQuery, PageResult};

/// 供应商或编码缺失时的统一提示文案。
const INVALID_SUP_MTRL_MESSAGE: &str = "供应商和供应商物料编码不能为空";
/// 更新供应商物料时目标主键不存在内部的提示。
const MTRL_NOT_FOUND_PREFIX: &str = "供应商物料不存在: id=";
/// 写入后回读失败时的内部错误提示。
const RELOAD_FAILED: &str = "保存供应商物料后回读失败";
/// 三元组批内去重键的分隔符（与源实现一致，采用 NUL 避免字段值碰撞）。
const TRIPLE_KEY_SEPARATOR: &str = "\u{0000}";

/// 供应商物料 Excel 导入结果摘要。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SupMtrlImportSummary {
    /// 实际新插入的记录数。
    pub inserted: usize,
    /// 库中已存在相同三元组而被跳过的记录数。
    pub skipped: usize,
}

/// 供应商物料服务，借连接池按需取得数据库连接。
pub struct OcrLabelSupMtrlService {
    /// SQLCipher 连接池。
    pool: DbPool,
}

impl OcrLabelSupMtrlService {
    /// 创建供应商物料服务。
    ///
    /// 形参 `pool`：已迁移的 SQLCipher 连接池。
    pub fn new(pool: DbPool) -> Self {
        Self { pool }
    }

    /// 分页查询供应商物料；关键字忽略大小写匹配供应商编码/名称及两级物料编码。
    ///
    /// 形参 `query`：分页、排序与筛选参数。
    pub fn page(&self, query: PageQuery) -> Result<PageResult<OcrLabelSupMtrl>, AppError> {
        let conn = self.connection()?;
        Ok(OcrLabelSupMtrlRepo(&conn).page(&query)?)
    }

    /// 按主键查询供应商物料（含 JOIN 填充的供应商编码/名称）；不存在时返回 `None`。
    ///
    /// 形参 `id`：供应商物料主键。
    pub fn find_by_id(&self, id: i64) -> Result<Option<OcrLabelSupMtrl>, AppError> {
        let conn = self.connection()?;
        Ok(OcrLabelSupMtrlRepo(&conn).find_by_id(id)?)
    }

    /// 保存供应商物料（新增或更新），返回填充供应商编码/名称的持久化实体。
    ///
    /// 两编码先剥离两端空白字符（含全角空格与 NBSP）再校验非空白；要求
    /// `sup_id` 对应供应商存在；同一供应商下物料编码重复且非自身时报错；
    /// 备注按 `java_trim` 归一，空串落库为 `None`。
    ///
    /// 形参 `mtrl`：待保存的供应商物料实体，`id == 0` 表示新增；
    /// 形参 `actor`：当前操作人，写入创建/更新审计列。
    pub fn save(&self, mtrl: &OcrLabelSupMtrl, actor: &str) -> Result<OcrLabelSupMtrl, AppError> {
        let sup_mtrl_code = strip_blank_chars(&mtrl.sup_mtrl_code).to_owned();
        let mtrl_code = strip_blank_chars(&mtrl.mtrl_code).to_owned();
        let mut conn = self.connection()?;
        let tx = conn.transaction().map_err(classify_sqlite)?;
        let saved = {
            let repo = OcrLabelSupMtrlRepo(&tx);
            // 供应商缺失或编码清洗后空白统一返回同一提示。
            if mtrl.sup_id <= 0 || OcrLabelSupRepo(&tx).find_by_id(mtrl.sup_id)?.is_none() {
                return Err(invalid_sup_mtrl_error());
            }
            if java_is_blank(&sup_mtrl_code) || java_is_blank(&mtrl_code) {
                return Err(invalid_sup_mtrl_error());
            }
            if let Some(existing) = repo.find_by_sup_and_code(mtrl.sup_id, &sup_mtrl_code)?
                && existing.id != mtrl.id
            {
                return Err(duplicate_pair_error(&sup_mtrl_code));
            }
            let mut entity = mtrl.clone();
            entity.sup_mtrl_code = sup_mtrl_code;
            entity.mtrl_code = mtrl_code;
            entity.remark = mtrl.remark.as_deref().and_then(normalize_trimmed_text);
            let id = if mtrl.id == 0 {
                repo.insert(&entity, actor)?
            } else {
                if repo.find_by_id(mtrl.id)?.is_none() {
                    return Err(AppError::business(
                        BusinessCode::BusinessError,
                        format!("{MTRL_NOT_FOUND_PREFIX}{}", mtrl.id),
                    ));
                }
                repo.update(&entity, actor)?;
                mtrl.id
            };
            repo.find_by_id(id)?
                .ok_or_else(|| AppError::internal(RELOAD_FAILED))?
        };
        tx.commit().map_err(classify_sqlite)?;
        Ok(saved)
    }

    /// 批量删除供应商物料；空集合直接返回。
    ///
    /// 形参 `ids`：待删除的供应商物料主键列表。
    pub fn delete(&self, ids: &[i64]) -> Result<(), AppError> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut conn = self.connection()?;
        let tx = conn.transaction().map_err(classify_sqlite)?;
        OcrLabelSupMtrlRepo(&tx).delete_by_ids(ids)?;
        tx.commit().map_err(classify_sqlite)?;
        Ok(())
    }

    /// 按供应商编码集合与供应商物料编码反查物料映射。
    ///
    /// 入参集合为空或编码为 Java 空白时短路返回空列表；结果经 JOIN 填充
    /// 供应商编码/名称。
    ///
    /// 形参 `sup_codes`：供应商编码集合；
    /// 形参 `sup_mtrl_code`：供应商物料编码。
    pub fn find_mtrl_by_sup_codes_and_sup_mtrl_code(
        &self,
        sup_codes: &BTreeSet<String>,
        sup_mtrl_code: &str,
    ) -> Result<Vec<OcrLabelSupMtrl>, AppError> {
        if sup_codes.is_empty() || java_is_blank(sup_mtrl_code) {
            return Ok(Vec::new());
        }
        let conn = self.connection()?;
        Ok(OcrLabelSupMtrlRepo(&conn)
            .find_by_sup_codes_and_sup_mtrl_code(sup_codes, sup_mtrl_code)?)
    }

    /// 批量导入供应商物料：全量校验后原子写入，返回新增与跳过计数。
    ///
    /// 行级错误包括：Excel 内三元组重复、供应商编码不存在、库中或批内同
    /// `(sup_code, sup_mtrl_code)` 不同 `mtrl_code` 冲突；全部错误按行号聚合，
    /// 任一错误时不写库。库中已存在相同三元组时幂等跳过，备注非空且与库中
    /// 不同才补写（不计入新增）；新增时备注经 `java_trim` 归一，空串为 `None`。
    ///
    /// 形参 `rows`：解析器产出的导入数据行；
    /// 形参 `actor`：当前操作人，写入创建/更新审计列。
    pub fn import_all(
        &self,
        rows: &[SupMtrlImportRow],
        actor: &str,
    ) -> Result<SupMtrlImportSummary, AppError> {
        if rows.is_empty() {
            return Ok(SupMtrlImportSummary {
                inserted: 0,
                skipped: 0,
            });
        }
        let mut conn = self.connection()?;
        let tx = conn.transaction().map_err(classify_sqlite)?;
        let (inserted, skipped) = {
            let repo = OcrLabelSupMtrlRepo(&tx);
            let sup_repo = OcrLabelSupRepo(&tx);
            let mut errors: Vec<(usize, String)> = Vec::new();
            let mut row_failed = vec![false; rows.len()];

            // 校验 1：Excel 内 (sup_code, sup_mtrl_code, mtrl_code) 三元组重复。
            let mut seen_row_nums: HashMap<String, usize> = HashMap::new();
            for (index, row) in rows.iter().enumerate() {
                let key = [
                    row.sup_code.as_str(),
                    row.sup_mtrl_code.as_str(),
                    row.mtrl_code.as_str(),
                ]
                .join(TRIPLE_KEY_SEPARATOR);
                if let Some(&first_row_num) = seen_row_nums.get(&key) {
                    row_failed[index] = true;
                    errors.push((
                        row.row_num,
                        format!("第{}行: 与第{}行重复", row.row_num, first_row_num),
                    ));
                } else {
                    seen_row_nums.insert(key, row.row_num);
                }
            }

            // 校验 2：供应商编码存在性，一次批量查询后按行标注错误。
            let sup_codes: BTreeSet<String> = rows.iter().map(|row| row.sup_code.clone()).collect();
            let sup_ids: HashMap<String, i64> = sup_repo
                .find_by_code_in(&sup_codes)?
                .into_iter()
                .map(|sup| (sup.code, sup.id))
                .collect();
            for (index, row) in rows.iter().enumerate() {
                if !sup_ids.contains_key(&row.sup_code) {
                    row_failed[index] = true;
                    errors.push((
                        row.row_num,
                        format!("第{}行: 供应商编码 {} 不存在", row.row_num, row.sup_code),
                    ));
                }
            }

            // 校验 3/4：库内查重、批内 pair 冲突与跳过/补写/待插入收集。
            let mut first_by_pair: HashMap<(String, String), String> = HashMap::new();
            let mut inserts: Vec<OcrLabelSupMtrl> = Vec::new();
            let mut remark_updates: Vec<OcrLabelSupMtrl> = Vec::new();
            let mut skipped = 0usize;
            for (index, row) in rows.iter().enumerate() {
                if row_failed[index] {
                    continue;
                }
                let Some(&sup_id) = sup_ids.get(&row.sup_code) else {
                    continue;
                };
                let pair = (row.sup_code.clone(), row.sup_mtrl_code.clone());
                if let Some(existing) = repo.find_by_sup_and_code(sup_id, &row.sup_mtrl_code)? {
                    if existing.mtrl_code == row.mtrl_code {
                        // 三元组完全相同：幂等跳过，备注非空且不同才补写。
                        if let Some(remark) = normalize_trimmed_text(&row.remark)
                            && existing.remark.as_deref() != Some(remark.as_str())
                        {
                            let mut changed = existing;
                            changed.remark = Some(remark);
                            remark_updates.push(changed);
                        }
                        skipped += 1;
                        first_by_pair
                            .entry(pair)
                            .or_insert_with(|| row.mtrl_code.clone());
                        continue;
                    }
                    errors.push((
                        row.row_num,
                        pair_conflict_message(row.row_num, &row.sup_mtrl_code),
                    ));
                    continue;
                }
                if let Some(first_mtrl) = first_by_pair.get(&pair) {
                    if first_mtrl != &row.mtrl_code {
                        errors.push((
                            row.row_num,
                            pair_conflict_message(row.row_num, &row.sup_mtrl_code),
                        ));
                        continue;
                    }
                } else {
                    first_by_pair.insert(pair, row.mtrl_code.clone());
                }
                inserts.push(OcrLabelSupMtrl {
                    id: 0,
                    sup_id,
                    sup_code: String::new(),
                    sup_name: String::new(),
                    sup_mtrl_code: row.sup_mtrl_code.clone(),
                    mtrl_code: row.mtrl_code.clone(),
                    remark: normalize_trimmed_text(&row.remark),
                    created_by: String::new(),
                    created_at: String::new(),
                    updated_by: String::new(),
                    updated_at: String::new(),
                });
            }

            // 错误按行号稳定聚合，任一错误在写入前整体抛出（事务回滚）。
            if !errors.is_empty() {
                errors.sort_by_key(|(row_num, _)| *row_num);
                let message = errors
                    .into_iter()
                    .map(|(_, text)| text)
                    .collect::<Vec<_>>()
                    .join("\n");
                return Err(AppError::business(BusinessCode::BusinessError, message));
            }
            for mtrl in &inserts {
                repo.insert(mtrl, actor)?;
            }
            for mtrl in &remark_updates {
                repo.update(mtrl, actor)?;
            }
            (inserts.len(), skipped)
        };
        tx.commit().map_err(classify_sqlite)?;
        Ok(SupMtrlImportSummary { inserted, skipped })
    }

    /// 从连接池取得连接；池等待超时等故障收敛为内部错误。
    fn connection(&self) -> Result<PooledConnection<SqliteConnectionManager>, AppError> {
        self.pool
            .get()
            .map_err(|error| AppError::from(DbError::Pool(error.to_string())))
    }
}

/// 构造供应商或编码缺失的业务错误。
fn invalid_sup_mtrl_error() -> AppError {
    AppError::business(BusinessCode::BusinessError, INVALID_SUP_MTRL_MESSAGE)
}

/// 构造同供应商下物料编码重复的业务错误。
///
/// 形参 `sup_mtrl_code`：清洗后的供应商物料编码。
fn duplicate_pair_error(sup_mtrl_code: &str) -> AppError {
    AppError::business(
        BusinessCode::BusinessError,
        format!("该供应商下物料编码 \"{sup_mtrl_code}\" 已存在"),
    )
}

/// 构造导入行级同 pair 冲突错误文案。
///
/// 形参 `row_num`：Excel 行号；
/// 形参 `sup_mtrl_code`：供应商物料编码。
fn pair_conflict_message(row_num: usize, sup_mtrl_code: &str) -> String {
    format!("第{row_num}行: 该供应商下物料编码 \"{sup_mtrl_code}\" 已存在")
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fmt::Debug;

    use rusqlite::{OptionalExtension, params};

    use crate::db::DbPool;
    use crate::error::{AppError, BusinessCode};
    use crate::excel::SupMtrlImportRow;
    use crate::model::OcrLabelSupMtrl;
    use crate::paging::{PageQuery, PageResult, SortSpec};
    use crate::service::test_support::{cleanup, setup_database};

    use super::{OcrLabelSupMtrlService, SupMtrlImportSummary};

    /// 测试固定审计时间。
    const NOW: &str = "2026-01-01 00:00:00";

    /// 直接插入一条供应商并返回主键。
    ///
    /// 形参 `pool`：测试连接池；
    /// 形参 `code`：供应商编码；
    /// 形参 `name`：供应商名称。
    fn insert_sup(pool: &DbPool, code: &str, name: &str) -> i64 {
        let conn = pool.get().unwrap();
        conn.execute(
            "INSERT INTO ocr_label_sup \
             (code, name, enabled, remark, created_by, created_at, updated_by, updated_at) \
             VALUES (?1, ?2, 1, NULL, 'alice', ?3, 'alice', ?3)",
            params![code, name, NOW],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    /// 构造未持久化的供应商物料实体。
    ///
    /// 形参 `sup_id`：供应商主键；
    /// 形参 `sup_mtrl_code`：供应商物料编码；
    /// 形参 `mtrl_code`：标准物料编码；
    /// 形参 `remark`：备注。
    fn new_mtrl(
        sup_id: i64,
        sup_mtrl_code: &str,
        mtrl_code: &str,
        remark: Option<&str>,
    ) -> OcrLabelSupMtrl {
        OcrLabelSupMtrl {
            id: 0,
            sup_id,
            sup_code: String::new(),
            sup_name: String::new(),
            sup_mtrl_code: sup_mtrl_code.to_owned(),
            mtrl_code: mtrl_code.to_owned(),
            remark: remark.map(str::to_owned),
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        }
    }

    /// 构造供应商物料导入数据行。
    ///
    /// 形参 `row_num`：Excel 行号；
    /// 形参 `sup_code`：供应商编码；
    /// 形参 `sup_mtrl_code`：供应商物料编码；
    /// 形参 `mtrl_code`：标准物料编码；
    /// 形参 `remark`：备注。
    fn import_row(
        row_num: usize,
        sup_code: &str,
        sup_mtrl_code: &str,
        mtrl_code: &str,
        remark: &str,
    ) -> SupMtrlImportRow {
        SupMtrlImportRow {
            row_num,
            sup_code: sup_code.to_owned(),
            sup_mtrl_code: sup_mtrl_code.to_owned(),
            mtrl_code: mtrl_code.to_owned(),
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

    /// 统计供应商物料表记录数。
    ///
    /// 形参 `pool`：测试连接池。
    fn count_mtrl(pool: &DbPool) -> i64 {
        let conn = pool.get().unwrap();
        conn.query_row("SELECT COUNT(*) FROM ocr_label_sup_mtrl", [], |row| {
            row.get(0)
        })
        .unwrap()
    }

    /// 按供应商主键与供应商物料编码直接查询一行记录。
    ///
    /// 形参 `pool`：测试连接池；
    /// 形参 `sup_id`：供应商主键；
    /// 形参 `sup_mtrl_code`：供应商物料编码。
    fn load_mtrl(pool: &DbPool, sup_id: i64, sup_mtrl_code: &str) -> Option<OcrLabelSupMtrl> {
        let conn = pool.get().unwrap();
        conn.query_row(
            "SELECT id, sup_id, sup_mtrl_code, mtrl_code, remark, created_by, created_at, \
             updated_by, updated_at FROM ocr_label_sup_mtrl \
             WHERE sup_id = ?1 AND sup_mtrl_code = ?2",
            params![sup_id, sup_mtrl_code],
            |row| {
                Ok(OcrLabelSupMtrl {
                    id: row.get(0)?,
                    sup_id: row.get(1)?,
                    sup_code: String::new(),
                    sup_name: String::new(),
                    sup_mtrl_code: row.get(2)?,
                    mtrl_code: row.get(3)?,
                    remark: row.get(4)?,
                    created_by: row.get(5)?,
                    created_at: row.get(6)?,
                    updated_by: row.get(7)?,
                    updated_at: row.get(8)?,
                })
            },
        )
        .optional()
        .unwrap()
    }

    /// 提取分页结果中的主键列表。
    ///
    /// 形参 `page`：供应商物料分页结果。
    fn page_ids(page: &PageResult<OcrLabelSupMtrl>) -> Vec<i64> {
        page.content.iter().map(|item| item.id).collect()
    }

    #[test]
    fn should_save_sup_mtrl_stripping_outer_blank_chars() {
        let (dir, pool) = setup_database();
        let sup_id = insert_sup(&pool, "SUP-A", "供应商A");
        let service = OcrLabelSupMtrlService::new(pool.clone());

        let saved = service
            .save(
                &new_mtrl(
                    sup_id,
                    "\u{3000} S M-1 \u{00A0} ",
                    " \tM\u{3000}01\u{00A0} ",
                    Some(" 备注 "),
                ),
                "alice",
            )
            .unwrap();
        assert!(saved.id > 0);
        assert_eq!(saved.sup_mtrl_code, "S M-1");
        assert_eq!(saved.mtrl_code, "M\u{3000}01");
        assert_eq!(saved.remark.as_deref(), Some("备注"));
        assert_eq!(saved.sup_code, "SUP-A");
        assert_eq!(saved.sup_name, "供应商A");
        assert_eq!(saved.created_by, "alice");
        assert_eq!(saved.updated_by, "alice");
        assert!(!saved.created_at.is_empty());
        assert_eq!(service.find_by_id(saved.id).unwrap().unwrap(), saved);

        // remark 为空串与纯 ASCII 空白时入库 None。
        let blank_remark = service
            .save(&new_mtrl(sup_id, "S-2", "M-2", Some("   ")), "alice")
            .unwrap();
        assert!(blank_remark.remark.is_none());
        assert!(
            service
                .find_by_id(blank_remark.id)
                .unwrap()
                .unwrap()
                .remark
                .is_none()
        );

        // 两编码清洗后空白时报统一错误。
        assert_eq!(
            business_message(service.save(&new_mtrl(sup_id, "", "M-4", None), "alice")),
            "供应商和供应商物料编码不能为空"
        );
        assert_eq!(
            business_message(service.save(&new_mtrl(sup_id, "S-4", " \u{3000}", None), "alice")),
            "供应商和供应商物料编码不能为空"
        );
        assert_eq!(
            business_message(service.save(&new_mtrl(sup_id, "\u{00A0}", "M-5", None), "alice")),
            "供应商和供应商物料编码不能为空"
        );
        assert_eq!(count_mtrl(&pool), 2);

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_reject_missing_supplier_or_codes() {
        let (dir, pool) = setup_database();
        let service = OcrLabelSupMtrlService::new(pool.clone());

        assert_eq!(
            business_message(service.save(&new_mtrl(0, "S-1", "M-1", None), "alice")),
            "供应商和供应商物料编码不能为空"
        );
        assert_eq!(
            business_message(service.save(&new_mtrl(999_999, "S-1", "M-1", None), "alice")),
            "供应商和供应商物料编码不能为空"
        );
        assert_eq!(count_mtrl(&pool), 0);

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_reject_duplicate_pair_and_allow_self_update() {
        let (dir, pool) = setup_database();
        let sup_a = insert_sup(&pool, "SUP-A", "供应商A");
        let sup_b = insert_sup(&pool, "SUP-B", "供应商B");
        let service = OcrLabelSupMtrlService::new(pool.clone());

        let first = service
            .save(&new_mtrl(sup_a, "X", "M-1", Some("r1")), "alice")
            .unwrap();

        // 同 (sup_id, sup_mtrl_code) 不同 id 报错。
        assert_eq!(
            business_message(service.save(&new_mtrl(sup_a, "X", "M-2", None), "bob")),
            "该供应商下物料编码 \"X\" 已存在"
        );
        // 输入两端空白经清洗后同样命中重复。
        assert_eq!(
            business_message(service.save(&new_mtrl(sup_a, " X ", "M-2", None), "bob")),
            "该供应商下物料编码 \"X\" 已存在"
        );
        // 不同供应商可使用相同供应商物料编码。
        let other = service
            .save(&new_mtrl(sup_b, "X", "M-2", None), "bob")
            .unwrap();
        assert!(other.id > 0);
        assert_eq!(other.sup_code, "SUP-B");
        assert_eq!(other.sup_name, "供应商B");

        // 同 id 更新允许并保留创建审计列。
        let mut changed = first.clone();
        changed.mtrl_code = "M-9".to_owned();
        changed.remark = Some(" 更新 ".to_owned());
        let updated = service.save(&changed, "carol").unwrap();
        assert_eq!(updated.id, first.id);
        assert_eq!(updated.mtrl_code, "M-9");
        assert_eq!(updated.remark.as_deref(), Some("更新"));
        assert_eq!(updated.created_by, "alice");
        assert_eq!(updated.created_at, first.created_at);
        assert_eq!(updated.updated_by, "carol");
        assert_eq!(updated.sup_code, "SUP-A");
        assert_eq!(updated.sup_name, "供应商A");

        // 同 id 改供应商物料编码也允许，且旧编码可被新记录复用。
        let mut renamed = updated.clone();
        renamed.sup_mtrl_code = " Y ".to_owned();
        let renamed_saved = service.save(&renamed, "carol").unwrap();
        assert_eq!(renamed_saved.id, first.id);
        assert_eq!(renamed_saved.sup_mtrl_code, "Y");
        let reused = service
            .save(&new_mtrl(sup_a, "X", "M-3", None), "carol")
            .unwrap();
        assert!(reused.id > 0);
        assert_ne!(reused.id, first.id);

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_find_mtrl_by_sup_codes_and_code() {
        let (dir, pool) = setup_database();
        let sup_a = insert_sup(&pool, "SUP-A", "Alpha Co");
        let sup_b = insert_sup(&pool, "SUP-B", "Beta Co");
        let sup_c = insert_sup(&pool, "SUP-C", "Gamma Co");
        let service = OcrLabelSupMtrlService::new(pool.clone());

        let a1 = service
            .save(&new_mtrl(sup_a, "S-1", "M-1", None), "alice")
            .unwrap();
        let b1 = service
            .save(&new_mtrl(sup_b, "S-1", "M-2", None), "alice")
            .unwrap();
        let c1 = service
            .save(&new_mtrl(sup_c, "S-2", "M-3", None), "alice")
            .unwrap();

        assert!(
            service
                .find_mtrl_by_sup_codes_and_sup_mtrl_code(&BTreeSet::new(), "S-1")
                .unwrap()
                .is_empty()
        );
        for blank in ["", "   ", "\u{3000}"] {
            assert!(
                service
                    .find_mtrl_by_sup_codes_and_sup_mtrl_code(
                        &BTreeSet::from(["SUP-A".to_owned()]),
                        blank,
                    )
                    .unwrap()
                    .is_empty(),
                "空白编码 {blank:?}"
            );
        }

        let both = service
            .find_mtrl_by_sup_codes_and_sup_mtrl_code(
                &BTreeSet::from(["SUP-A".to_owned(), "SUP-B".to_owned()]),
                "S-1",
            )
            .unwrap();
        let both_ids: Vec<i64> = both.iter().map(|item| item.id).collect();
        assert_eq!(both_ids, [a1.id, b1.id]);
        assert_eq!(both[0].sup_code, "SUP-A");
        assert_eq!(both[0].sup_name, "Alpha Co");
        assert_eq!(both[1].sup_code, "SUP-B");
        assert_eq!(both[1].sup_name, "Beta Co");

        let only_a = service
            .find_mtrl_by_sup_codes_and_sup_mtrl_code(&BTreeSet::from(["SUP-A".to_owned()]), "S-1")
            .unwrap();
        assert_eq!(only_a.len(), 1);
        assert_eq!(only_a[0].id, a1.id);
        assert_eq!(only_a[0].sup_code, "SUP-A");

        // 跨供应商范围过滤：SUP-C 使用不同物料编码，不进入结果。
        let across = service
            .find_mtrl_by_sup_codes_and_sup_mtrl_code(
                &BTreeSet::from(["SUP-A".to_owned(), "SUP-C".to_owned()]),
                "S-1",
            )
            .unwrap();
        assert_eq!(across.len(), 1);
        assert_eq!(across[0].id, a1.id);
        assert!(c1.id > 0);

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_import_sup_mtrl_atomically_with_errors_skip_and_pair_conflicts() {
        let (dir, pool) = setup_database();
        let sup_a = insert_sup(&pool, "SUP-1", "供应商一");
        let sup_b = insert_sup(&pool, "SUP-2", "供应商二");
        let service = OcrLabelSupMtrlService::new(pool.clone());

        // 空行列表返回 (0,0)。
        assert_eq!(
            service.import_all(&[], "alice").unwrap(),
            SupMtrlImportSummary {
                inserted: 0,
                skipped: 0
            }
        );

        // 不存在的供应商与重复行按行号聚合，整批零写入。
        let invalid_rows = vec![
            import_row(2, "SUP-X", "S-9", "M-9", ""),
            import_row(3, "SUP-1", "S-1", "M-1", ""),
            import_row(4, "SUP-1", "S-1", "M-1", ""),
        ];
        assert_eq!(
            business_message(service.import_all(&invalid_rows, "alice")),
            "第2行: 供应商编码 SUP-X 不存在\n第4行: 与第3行重复"
        );
        assert_eq!(count_mtrl(&pool), 0);

        // 全部合法：插入两行，空备注入库 None，非空备注入库值。
        let first_batch = vec![
            import_row(2, "SUP-1", "S-1", "M-1", ""),
            import_row(3, "SUP-2", "S-2", "M-2", "带备注"),
        ];
        assert_eq!(
            service.import_all(&first_batch, "alice").unwrap(),
            SupMtrlImportSummary {
                inserted: 2,
                skipped: 0
            }
        );
        assert_eq!(count_mtrl(&pool), 2);
        let m1 = load_mtrl(&pool, sup_a, "S-1").unwrap();
        assert_eq!(m1.mtrl_code, "M-1");
        assert!(m1.remark.is_none());
        assert_eq!(m1.created_by, "alice");
        assert_eq!(m1.updated_by, "alice");
        let m2 = load_mtrl(&pool, sup_b, "S-2").unwrap();
        assert_eq!(m2.mtrl_code, "M-2");
        assert_eq!(m2.remark.as_deref(), Some("带备注"));

        // 相同三元组跳过；备注非空且不同才补写且不计入 inserted；空备注保留原值。
        let skip_batch = vec![
            import_row(4, "SUP-1", "S-1", "M-1", ""),
            import_row(5, "SUP-2", "S-2", "M-2", " 新备注 "),
            import_row(6, "SUP-1", "S-3", "M-3", "   "),
        ];
        assert_eq!(
            service.import_all(&skip_batch, "bob").unwrap(),
            SupMtrlImportSummary {
                inserted: 1,
                skipped: 2
            }
        );
        assert_eq!(count_mtrl(&pool), 3);
        let m1_after = load_mtrl(&pool, sup_a, "S-1").unwrap();
        assert!(m1_after.remark.is_none());
        assert_eq!(m1_after.updated_by, "alice");
        let m2_after = load_mtrl(&pool, sup_b, "S-2").unwrap();
        assert_eq!(m2_after.remark.as_deref(), Some("新备注"));
        assert_eq!(m2_after.created_by, "alice");
        assert_eq!(m2_after.updated_by, "bob");
        let m3_after = load_mtrl(&pool, sup_a, "S-3").unwrap();
        assert_eq!(m3_after.mtrl_code, "M-3");
        assert!(m3_after.remark.is_none());
        assert_eq!(m3_after.created_by, "bob");

        // 备注相同或导入备注为空时不触碰原行（updated_by 保持原值）。
        {
            let conn = pool.get().unwrap();
            conn.execute(
                "UPDATE ocr_label_sup_mtrl SET remark = '原备注', updated_by = 'seed' WHERE id = ?1",
                [m3_after.id],
            )
            .unwrap();
        }
        assert_eq!(
            service
                .import_all(&[import_row(7, "SUP-1", "S-3", "M-3", "")], "carol")
                .unwrap(),
            SupMtrlImportSummary {
                inserted: 0,
                skipped: 1
            }
        );
        let m3_keep = load_mtrl(&pool, sup_a, "S-3").unwrap();
        assert_eq!(m3_keep.remark.as_deref(), Some("原备注"));
        assert_eq!(m3_keep.updated_by, "seed");
        assert_eq!(
            service
                .import_all(&[import_row(8, "SUP-1", "S-3", "M-3", "原备注")], "carol")
                .unwrap(),
            SupMtrlImportSummary {
                inserted: 0,
                skipped: 1
            }
        );
        assert_eq!(load_mtrl(&pool, sup_a, "S-3").unwrap().updated_by, "seed");

        // 库中同 (sup_code, sup_mtrl_code) 但 mtrl_code 不同：行级错误并阻止整批写入。
        let count_before_conflict = count_mtrl(&pool);
        let db_pair_conflict = vec![
            import_row(9, "SUP-2", "S-9", "M-9", ""),
            import_row(10, "SUP-1", "S-1", "M-OTHER", ""),
        ];
        assert_eq!(
            business_message(service.import_all(&db_pair_conflict, "alice")),
            "第10行: 该供应商下物料编码 \"S-1\" 已存在"
        );
        assert_eq!(count_mtrl(&pool), count_before_conflict);
        assert!(load_mtrl(&pool, sup_b, "S-9").is_none());

        // 批内两行同 (sup_code, sup_mtrl_code) 不同 mtrl_code：后续行报同一错误并阻止整批。
        let batch_pair_conflict = vec![
            import_row(11, "SUP-1", "S-7", "M-1", ""),
            import_row(12, "SUP-1", "S-7", "M-2", ""),
            import_row(13, "SUP-2", "S-8", "M-8", ""),
        ];
        assert_eq!(
            business_message(service.import_all(&batch_pair_conflict, "alice")),
            "第12行: 该供应商下物料编码 \"S-7\" 已存在"
        );
        assert_eq!(count_mtrl(&pool), count_before_conflict);
        assert!(load_mtrl(&pool, sup_a, "S-7").is_none());
        assert!(load_mtrl(&pool, sup_b, "S-8").is_none());

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_find_sup_mtrl_by_id_for_edit_view() {
        let (dir, pool) = setup_database();
        let sup_id = insert_sup(&pool, "SUP-A", "供应商A");
        let service = OcrLabelSupMtrlService::new(pool.clone());

        let saved = service
            .save(&new_mtrl(sup_id, "S-1", "M-1", Some("备注")), "alice")
            .unwrap();
        let loaded = service.find_by_id(saved.id).unwrap().unwrap();
        assert_eq!(loaded, saved);
        assert_eq!(loaded.sup_code, "SUP-A");
        assert_eq!(loaded.sup_name, "供应商A");
        assert_eq!(loaded.sup_mtrl_code, "S-1");
        assert_eq!(loaded.mtrl_code, "M-1");
        assert_eq!(loaded.remark.as_deref(), Some("备注"));
        assert_eq!(loaded.created_by, "alice");
        assert_eq!(loaded.updated_by, "alice");
        assert!(service.find_by_id(i64::MAX).unwrap().is_none());

        let mut changed = loaded.clone();
        changed.mtrl_code = "M-2".to_owned();
        let updated = service.save(&changed, "bob").unwrap();
        assert_eq!(updated.id, saved.id);
        assert_eq!(updated.mtrl_code, "M-2");
        assert_eq!(updated.created_by, "alice");
        assert_eq!(updated.created_at, saved.created_at);
        assert_eq!(updated.updated_by, "bob");
        assert_eq!(updated.sup_code, "SUP-A");
        assert_eq!(updated.sup_name, "供应商A");
        assert_eq!(service.find_by_id(saved.id).unwrap().unwrap(), updated);

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_page_sup_mtrl_with_keyword_and_sort() {
        let (dir, pool) = setup_database();
        let sup_a = insert_sup(&pool, "SUP-A", "Alpha Co");
        let sup_b = insert_sup(&pool, "SUP-B", "Beta Co");
        let service = OcrLabelSupMtrlService::new(pool.clone());

        let m1 = service
            .save(&new_mtrl(sup_a, "A-100", "M-1", None), "alice")
            .unwrap();
        let m2 = service
            .save(&new_mtrl(sup_b, "B-200", "M-2", None), "alice")
            .unwrap();
        let m3 = service
            .save(&new_mtrl(sup_a, "A-300", "M-3", None), "alice")
            .unwrap();

        let default_page = service.page(PageQuery::default()).unwrap();
        assert_eq!(default_page.total_elements, 3);
        assert_eq!(default_page.content.len(), 3);
        for item in &default_page.content {
            let (expected_code, expected_name) = if item.sup_id == sup_a {
                ("SUP-A", "Alpha Co")
            } else {
                ("SUP-B", "Beta Co")
            };
            assert_eq!(item.sup_code, expected_code);
            assert_eq!(item.sup_name, expected_name);
        }

        for (keyword, expected) in [
            ("sup-b", vec![m2.id]),
            ("alpha", vec![m3.id, m1.id]),
            ("A-300", vec![m3.id]),
            ("M-1", vec![m1.id]),
        ] {
            let page = service
                .page(
                    PageQuery::default()
                        .with_filters(BTreeMap::from([("keyword".to_owned(), keyword.to_owned())])),
                )
                .unwrap();
            assert_eq!(page_ids(&page), expected, "关键字 {keyword}");
        }

        // 按关联供应商名称排序（同名称按主键降序稳定）。
        let sorted_by_sup_name = service
            .page(PageQuery::new(
                0,
                20,
                Some(SortSpec {
                    key: "sup.name".to_owned(),
                    ascending: true,
                }),
                BTreeMap::new(),
            ))
            .unwrap();
        assert_eq!(page_ids(&sorted_by_sup_name), [m3.id, m1.id, m2.id]);

        // 分页。
        let second_page = service
            .page(PageQuery::new(
                1,
                2,
                Some(SortSpec {
                    key: "m.sup_mtrl_code".to_owned(),
                    ascending: true,
                }),
                BTreeMap::new(),
            ))
            .unwrap();
        assert_eq!(page_ids(&second_page), [m2.id]);
        assert_eq!(second_page.page_index, 1);
        assert_eq!(second_page.page_size, 2);
        assert_eq!(second_page.total_elements, 3);
        assert_eq!(second_page.total_pages, 2);

        drop(service);
        drop(pool);
        cleanup(&dir);
    }
}
