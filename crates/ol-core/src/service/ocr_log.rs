//! 识别日志服务：分页查询、最新/按号查询、批量删除、新增与打印时间回写。
//!
//! 核心逻辑：读取委托 `OcrLogRepo`，连接池故障收敛为内部错误；打印成功时间回写
//! 对齐源行为——识别号为空静默返回，仓储异常仅记 `warn!` 不阻断打印主流程。

use r2d2::PooledConnection;
use r2d2_sqlite::SqliteConnectionManager;
use tracing::warn;

use crate::db::repo_ocr_log::OcrLogRepo;
use crate::db::{DbError, DbPool, now_timestamp};
use crate::error::AppError;
use crate::javacompat::str::java_is_blank;
use crate::model::ocr::OcrLog;
use crate::paging::{PageQuery, PageResult};

/// 识别日志服务，借连接池按需取得数据库连接。
pub struct OcrLogService {
    /// SQLCipher 连接池。
    pool: DbPool,
}

impl OcrLogService {
    /// 创建识别日志服务。
    ///
    /// 形参 `pool`：已迁移的 SQLCipher 连接池。
    pub fn new(pool: DbPool) -> Self {
        Self { pool }
    }

    /// 分页查询识别日志，支持状态与识别号匹配方式组合筛选。
    ///
    /// 形参 `query`：分页、排序与筛选参数。
    pub fn page(&self, query: PageQuery) -> Result<PageResult<OcrLog>, AppError> {
        let conn = self.connection()?;
        Ok(OcrLogRepo(&conn).page(&query)?)
    }

    /// 查询最新一条识别日志；无记录时返回 `None`。
    pub fn find_latest(&self) -> Result<Option<OcrLog>, AppError> {
        let conn = self.connection()?;
        Ok(OcrLogRepo(&conn).find_first_by_order_by_id_desc()?)
    }

    /// 按识别号查询识别日志；不存在时返回 `None`。
    ///
    /// 形参 `ocr_no`：识别号（精确匹配）。
    pub fn find_by_ocr_no(&self, ocr_no: &str) -> Result<Option<OcrLog>, AppError> {
        let conn = self.connection()?;
        Ok(OcrLogRepo(&conn).find_by_ocr_no(ocr_no)?)
    }

    /// 判断指定图像路径是否已有识别记录。
    ///
    /// 形参 `image_path`：图像完整路径（精确匹配）。
    pub fn exists_by_image_path(&self, image_path: &str) -> Result<bool, AppError> {
        let conn = self.connection()?;
        Ok(OcrLogRepo(&conn).exists_by_image_path(image_path)?)
    }

    /// 批量删除识别日志；空切片直接返回。
    ///
    /// 形参 `ids`：待删除的识别日志主键列表。
    pub fn delete(&self, ids: &[i64]) -> Result<(), AppError> {
        if ids.is_empty() {
            return Ok(());
        }
        let conn = self.connection()?;
        OcrLogRepo(&conn).delete_by_ids(ids)?;
        Ok(())
    }

    /// 新增识别日志并返回自增主键。
    ///
    /// 形参 `log`：待保存的识别日志实体；
    /// 形参 `actor`：当前操作人，写入创建/更新审计列。
    pub fn insert(&self, log: &OcrLog, actor: &str) -> Result<i64, AppError> {
        let conn = self.connection()?;
        Ok(OcrLogRepo(&conn).insert(log, actor)?)
    }

    /// 标记指定识别号的日志为已打印（当前时间）。
    ///
    /// 识别号为空时静默返回；回写异常仅记警告，不阻断打印主流程。
    ///
    /// 形参 `ocr_no`：识别号。
    pub fn mark_printed(&self, ocr_no: &str) -> Result<(), AppError> {
        if java_is_blank(ocr_no) {
            return Ok(());
        }
        if let Err(error) = self.mark_printed_at(ocr_no, &now_timestamp()) {
            // 打印已成功，日志时间缺失不影响业务追溯主链路，仅记录警告。
            warn!("回写打印成功时间失败,ocrNo={ocr_no}: {error}");
        }
        Ok(())
    }

    /// 按指定时间回写打印成功时间，供测试注入可控时间。
    ///
    /// 形参 `ocr_no`：识别号；
    /// 形参 `printed_at`：打印成功时间文本。
    pub fn mark_printed_at(&self, ocr_no: &str, printed_at: &str) -> Result<(), AppError> {
        let conn = self.connection()?;
        OcrLogRepo(&conn).mark_printed_by_ocr_no(ocr_no, printed_at)?;
        Ok(())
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
    use std::collections::BTreeMap;

    use super::OcrLogService;
    use crate::model::ocr::{LogStatus, OcrLog};
    use crate::paging::PageQuery;
    use crate::service::test_support::{cleanup, setup_database};

    /// 构造未持久化的识别日志；审计列由仓储写入。
    ///
    /// 形参 `ocr_no`：识别号；
    /// 形参 `image_path`：图像路径；
    /// 形参 `status`：日志状态。
    fn new_log(ocr_no: Option<&str>, image_path: Option<&str>, status: LogStatus) -> OcrLog {
        OcrLog {
            id: 0,
            ocr_no: ocr_no.map(str::to_owned),
            image_path: image_path.map(str::to_owned),
            ocr_result: Some("OCR TEXT".to_owned()),
            qrcode_result: None,
            matched_data: None,
            status,
            printed_at: None,
            remark: None,
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        }
    }

    #[test]
    fn should_page_and_find_ocr_logs_through_service() {
        let (dir, pool) = setup_database();
        let service = OcrLogService::new(pool.clone());

        let first = service
            .insert(
                &new_log(Some("OCR-1"), Some("/img/a.png"), LogStatus::Success),
                "alice",
            )
            .unwrap();
        let second = service
            .insert(
                &new_log(Some("OCR-2"), Some("/img/b.png"), LogStatus::Failed),
                "bob",
            )
            .unwrap();

        let latest = service.find_latest().unwrap().unwrap();
        assert_eq!(latest.id, second);
        assert_eq!(latest.created_by, "bob");

        assert_eq!(service.find_by_ocr_no("OCR-1").unwrap().unwrap().id, first);
        assert!(service.find_by_ocr_no("missing").unwrap().is_none());
        assert!(service.exists_by_image_path("/img/a.png").unwrap());
        assert!(!service.exists_by_image_path("/img/c.png").unwrap());

        let page = service
            .page(
                PageQuery::default()
                    .with_filters(BTreeMap::from([("status".to_owned(), "FAILED".to_owned())])),
            )
            .unwrap();
        assert_eq!(page.total_elements, 1);
        assert_eq!(page.content[0].id, second);

        let contains = service
            .page(PageQuery::default().with_filters(BTreeMap::from([
                ("ocrNo".to_owned(), "ocr-".to_owned()),
                ("ocrNoMode".to_owned(), "CONTAINS".to_owned()),
            ])))
            .unwrap();
        assert_eq!(contains.total_elements, 2);

        // 空切片删除无操作。
        service.delete(&[]).unwrap();
        assert!(service.find_by_ocr_no("OCR-1").unwrap().is_some());
        service.delete(&[first, second]).unwrap();
        assert!(service.find_by_ocr_no("OCR-1").unwrap().is_none());
        assert!(service.find_latest().unwrap().is_none());

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_mark_printed_only_once_and_ignore_blank_ocr_no() {
        let (dir, pool) = setup_database();
        let service = OcrLogService::new(pool.clone());
        service
            .insert(
                &new_log(Some("OCR-1"), Some("/img/a.png"), LogStatus::Success),
                "alice",
            )
            .unwrap();

        // 空白识别号静默返回。
        service.mark_printed("").unwrap();
        service.mark_printed("   ").unwrap();
        service.mark_printed("\u{3000}").unwrap();
        assert!(
            service
                .find_by_ocr_no("OCR-1")
                .unwrap()
                .unwrap()
                .printed_at
                .is_none()
        );

        // 首次回写注入时间；再次回写不覆盖。
        service
            .mark_printed_at("OCR-1", "2026-02-02 00:00:00")
            .unwrap();
        assert_eq!(
            service
                .find_by_ocr_no("OCR-1")
                .unwrap()
                .unwrap()
                .printed_at
                .as_deref(),
            Some("2026-02-02 00:00:00")
        );
        service
            .mark_printed_at("OCR-1", "2026-02-03 00:00:00")
            .unwrap();
        assert_eq!(
            service
                .find_by_ocr_no("OCR-1")
                .unwrap()
                .unwrap()
                .printed_at
                .as_deref(),
            Some("2026-02-02 00:00:00")
        );

        // 不存在识别号与空时间文本均不报错。
        service
            .mark_printed_at("OCR-X", "2026-02-02 00:00:00")
            .unwrap();
        assert_eq!(service.find_by_ocr_no("OCR-X").unwrap(), None);

        // mark_printed 使用当前时间。
        let second = service
            .insert(
                &new_log(Some("OCR-2"), Some("/img/b.png"), LogStatus::Failed),
                "bob",
            )
            .unwrap();
        service.mark_printed("OCR-2").unwrap();
        let stored = service.find_by_ocr_no("OCR-2").unwrap().unwrap();
        assert_eq!(stored.id, second);
        assert!(stored.printed_at.is_some_and(|value| !value.is_empty()));

        // 仓储异常仅记警告吞掉：删除表模拟故障，mark_printed 仍返回 Ok，
        // 严格版本 mark_printed_at 则把故障暴露给调用方。
        {
            let conn = pool.get().unwrap();
            conn.execute_batch("DROP TABLE ocr_log").unwrap();
        }
        service.mark_printed("OCR-1").unwrap();
        assert!(
            service
                .mark_printed_at("OCR-1", "2026-02-02 00:00:00")
                .is_err()
        );

        drop(service);
        drop(pool);
        cleanup(&dir);
    }
}
