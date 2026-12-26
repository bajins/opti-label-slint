//! 打印模板服务：分页、查询、草稿保存与删除。
//!
//! 核心逻辑：读取委托 `PrinterTplRepo`；保存时 `id` 为 `None` 插入、`Some` 更新，
//! 不做唯一校验（对齐源 `saveTemplate`）；备注按 Java trim 归一，其他可空文本仅把
//! 零长度空串转为 `None`（不 trim）；审计列由仓储写入当前线程审计人（未登录为 `system`）。

use r2d2::PooledConnection;
use r2d2_sqlite::SqliteConnectionManager;

use crate::db::repo_printer_tpl::{NewPrinterTpl, PrinterTplRepo};
use crate::db::{DbError, DbPool, classify_sqlite};
use crate::error::{AppError, BusinessCode};
use crate::model::{PrinterTpl, PrtToolType, normalize_empty_text, normalize_trimmed_text};
use crate::paging::{PageQuery, PageResult};

/// 更新打印模板时目标不存在内部的提示前缀。
const TEMPLATE_NOT_FOUND_PREFIX: &str = "打印模板不存在: id=";
/// 保存后回读失败时的内部错误提示。
const RELOAD_FAILED: &str = "保存打印模板后回读失败";

/// 打印模板保存草稿：`id` 为 `None` 表示新增，`Some` 表示更新。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrinterTplDraft {
    /// 主键；`None` 新增，`Some` 更新。
    pub id: Option<i64>,
    /// 模板名称。
    pub name: String,
    /// 打印引擎类型。
    pub engine_type: PrtToolType,
    /// 纸张宽度（mm）。
    pub paper_width: Option<i32>,
    /// 纸张高度（mm）。
    pub paper_height: Option<i32>,
    /// 模板内容；零长度空串归一为 `None`，其余原样保留。
    pub template_content: Option<String>,
    /// 备注；按 Java trim 归一，空白归一为 `None`。
    pub remark: Option<String>,
}

/// 打印模板服务，借连接池按需取得数据库连接。
pub struct PrinterTplService {
    /// SQLCipher 连接池。
    pool: DbPool,
}

impl PrinterTplService {
    /// 创建打印模板服务。
    ///
    /// 形参 `pool`：已迁移的 SQLCipher 连接池。
    pub fn new(pool: DbPool) -> Self {
        Self { pool }
    }

    /// 分页查询打印模板；忽略筛选条件，按白名单排序。
    ///
    /// 形参 `query`：分页、排序与筛选参数。
    pub fn page(&self, query: PageQuery) -> Result<PageResult<PrinterTpl>, AppError> {
        let conn = self.connection()?;
        Ok(PrinterTplRepo(&conn).page(&query)?)
    }

    /// 查询全部打印模板，按主键升序。
    pub fn find_all(&self) -> Result<Vec<PrinterTpl>, AppError> {
        let conn = self.connection()?;
        Ok(PrinterTplRepo(&conn).list_all()?)
    }

    /// 按主键查询打印模板；不存在时返回 `None`。
    ///
    /// 形参 `id`：打印模板主键。
    pub fn find_by_id(&self, id: i64) -> Result<Option<PrinterTpl>, AppError> {
        let conn = self.connection()?;
        Ok(PrinterTplRepo(&conn).find_by_id(id)?)
    }

    /// 保存打印模板（新增或更新），返回含完整审计列的持久化实体。
    ///
    /// `id` 为 `None` 插入、`Some` 更新；不做唯一校验。草稿中的备注按 Java trim
    /// 归一，模板内容仅将零长度空串转为 `None`，名称、纸张尺寸原样保留。更新不存在
    /// 的主键时返回业务错误。
    ///
    /// 形参 `tpl`：待保存的打印模板草稿。
    pub fn save(&self, tpl: PrinterTplDraft) -> Result<PrinterTpl, AppError> {
        let template_content = tpl
            .template_content
            .as_deref()
            .and_then(normalize_empty_text);
        let remark = tpl.remark.as_deref().and_then(normalize_trimmed_text);
        let mut conn = self.connection()?;
        let tx = conn.transaction().map_err(classify_sqlite)?;
        let saved_id = {
            let repo = PrinterTplRepo(&tx);
            match tpl.id {
                None => repo.insert(&NewPrinterTpl {
                    name: tpl.name,
                    engine_type: tpl.engine_type,
                    paper_width: tpl.paper_width,
                    paper_height: tpl.paper_height,
                    template_content,
                    remark,
                })?,
                Some(id) => {
                    if repo.find_by_id(id)?.is_none() {
                        return Err(AppError::business(
                            BusinessCode::BusinessError,
                            format!("{TEMPLATE_NOT_FOUND_PREFIX}{id}"),
                        ));
                    }
                    let updated = PrinterTpl {
                        id,
                        name: tpl.name,
                        engine_type: Some(tpl.engine_type),
                        paper_width: tpl.paper_width,
                        paper_height: tpl.paper_height,
                        template_content,
                        remark,
                        created_by: String::new(),
                        created_at: String::new(),
                        updated_by: String::new(),
                        updated_at: String::new(),
                    };
                    repo.update(&updated)?;
                    id
                }
            }
        };
        tx.commit().map_err(classify_sqlite)?;
        PrinterTplRepo(&conn)
            .find_by_id(saved_id)?
            .ok_or_else(|| AppError::internal(RELOAD_FAILED))
    }

    /// 按主键删除单条打印模板；不存在时静默成功。
    ///
    /// 形参 `id`：打印模板主键。
    pub fn delete(&self, id: i64) -> Result<(), AppError> {
        let conn = self.connection()?;
        PrinterTplRepo(&conn).delete_by_ids(&[id])?;
        Ok(())
    }

    /// 按主键批量删除打印模板，返回实际删除行数；空集合直接返回 0。
    ///
    /// 形参 `ids`：待删除的打印模板主键列表。
    pub fn delete_many(&self, ids: &[i64]) -> Result<usize, AppError> {
        if ids.is_empty() {
            return Ok(0);
        }
        let conn = self.connection()?;
        Ok(PrinterTplRepo(&conn).delete_by_ids(ids)?)
    }

    /// 从连接池取得连接；池等待超时等故障收敛为内部错误。
    fn connection(&self) -> Result<PooledConnection<SqliteConnectionManager>, AppError> {
        self.pool
            .get()
            .map_err(|error| AppError::from(DbError::Pool(error.to_string())))
    }
}

#[cfg(test)]
mod tests {
    use crate::audit;
    use crate::error::{AppError, BusinessCode};
    use crate::model::PrtToolType;
    use crate::paging::PageQuery;
    use crate::service::test_support::{cleanup, setup_database};

    use super::{PrinterTplDraft, PrinterTplService};

    /// 构造打印模板保存草稿。
    ///
    /// 形参 `id`：主键，`None` 表示新增；
    /// 形参 `name`：模板名称；
    /// 形参 `engine_type`：打印引擎类型。
    fn draft(id: Option<i64>, name: &str, engine_type: PrtToolType) -> PrinterTplDraft {
        PrinterTplDraft {
            id,
            name: name.to_owned(),
            engine_type,
            paper_width: Some(60),
            paper_height: Some(40),
            template_content: Some("C:\\templates\\a.btw".to_owned()),
            remark: Some("备注".to_owned()),
        }
    }

    #[test]
    fn should_save_draft_insert_and_update() {
        let (dir, pool) = setup_database();
        let service = PrinterTplService::new(pool.clone());

        let created = audit::with_actor("alice", || {
            service.save(PrinterTplDraft {
                remark: Some("  备注  ".to_owned()),
                ..draft(None, "Zebra", PrtToolType::Zpl)
            })
        })
        .unwrap();
        assert!(created.id > 0);
        assert_eq!(created.name, "Zebra");
        assert_eq!(created.engine_type, Some(PrtToolType::Zpl));
        assert_eq!(created.paper_width, Some(60));
        assert_eq!(created.paper_height, Some(40));
        assert_eq!(
            created.template_content.as_deref(),
            Some("C:\\templates\\a.btw")
        );
        assert_eq!(created.remark.as_deref(), Some("备注"));
        assert_eq!(created.created_by, "alice");
        assert_eq!(created.updated_by, "alice");
        assert_eq!(created.created_at, created.updated_at);
        assert_eq!(
            service.find_by_id(created.id).unwrap(),
            Some(created.clone())
        );

        // 无唯一校验：同名模板可重复插入；可空文本按约定归一。
        let duplicate = audit::with_actor("alice", || {
            service.save(PrinterTplDraft {
                template_content: Some(String::new()),
                remark: Some("   ".to_owned()),
                ..draft(None, "Zebra", PrtToolType::Zpl)
            })
        })
        .unwrap();
        assert_ne!(duplicate.id, created.id);
        assert_eq!(duplicate.template_content, None);
        assert_eq!(duplicate.remark, None);

        // 空白（非空串）模板内容不 trim，原样保留；未设置审计人回落 system。
        let spaced = service
            .save(PrinterTplDraft {
                template_content: Some("  ".to_owned()),
                remark: None,
                ..draft(None, "Spaced", PrtToolType::Epl)
            })
            .unwrap();
        assert_eq!(spaced.template_content.as_deref(), Some("  "));
        assert_eq!(spaced.created_by, "system");
        assert_eq!(spaced.updated_by, "system");

        // 更新：保留创建审计列，刷新更新审计列与业务列。
        let updated = audit::with_actor("bob", || {
            service.save(PrinterTplDraft {
                paper_width: None,
                paper_height: Some(80),
                template_content: Some(String::new()),
                remark: Some(" 新备注 ".to_owned()),
                ..draft(Some(created.id), "Zebra 2", PrtToolType::Tspl)
            })
        })
        .unwrap();
        assert_eq!(updated.id, created.id);
        assert_eq!(updated.name, "Zebra 2");
        assert_eq!(updated.engine_type, Some(PrtToolType::Tspl));
        assert_eq!(updated.paper_width, None);
        assert_eq!(updated.paper_height, Some(80));
        assert_eq!(updated.template_content, None);
        assert_eq!(updated.remark.as_deref(), Some("新备注"));
        assert_eq!(updated.created_by, "alice");
        assert_eq!(updated.created_at, created.created_at);
        assert_eq!(updated.updated_by, "bob");

        // 更新不存在的模板返回业务错误。
        let error = service
            .save(draft(Some(i64::MAX), "Ghost", PrtToolType::Zpl))
            .unwrap_err();
        assert_eq!(
            error,
            AppError::business(
                BusinessCode::BusinessError,
                format!("打印模板不存在: id={}", i64::MAX)
            )
        );

        // find_all 按 id 升序，page 可用。
        let all = service.find_all().unwrap();
        let ids: Vec<i64> = all.iter().map(|tpl| tpl.id).collect();
        assert_eq!(ids, [created.id, duplicate.id, spaced.id]);
        let page = service.page(PageQuery::default()).unwrap();
        assert_eq!(page.total_elements, 3);
        assert_eq!(page.content.len(), 3);
        assert_eq!(service.find_by_id(i64::MAX).unwrap(), None);

        // 删除单条与批量；空集合返回 0。
        service.delete(spaced.id).unwrap();
        assert_eq!(service.find_by_id(spaced.id).unwrap(), None);
        assert_eq!(service.delete_many(&[]).unwrap(), 0);
        assert_eq!(service.delete_many(&[created.id, duplicate.id]).unwrap(), 2);
        assert!(service.find_all().unwrap().is_empty());

        drop(service);
        drop(pool);
        cleanup(&dir);
    }
}
