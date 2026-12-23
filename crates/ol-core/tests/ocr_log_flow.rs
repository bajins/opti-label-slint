//! 识别日志仓储/服务与图片归档的跨模块流程测试。
//!
//! 覆盖完整链路：归档移动 → 日志落库 → 按识别号/最新查询 → 分页筛选 →
//! 图片加载 → 打印时间回写 → 批量删除。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use ol_core::db::{open_pool, run_migrations, validate_db_open};
use ol_core::model::{LogStatus, OcrLog};
use ol_core::paging::PageQuery;
use ol_core::service::ocr_image::OcrImageService;
use ol_core::service::ocr_log::OcrLogService;
use ol_core::service::system_config::SystemConfigService;

/// 创建本测试独占的临时目录（`%TEMP%/ol-core-ocr-log-<pid>-<seq>`）。
///
/// 形参 `label`：用途标识，拼入目录名便于识别残留。
fn temp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "ol-core-ocr-log-{label}-{}-{sequence}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// 删除临时目录；Windows 上连接池后台线程可能短暂持有数据库文件句柄，因此短间隔重试。
///
/// 形参 `dir`：待删除的临时目录。
fn cleanup(dir: &Path) {
    for _ in 0..100 {
        if fs::remove_dir_all(dir).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    fs::remove_dir_all(dir).unwrap();
}

/// 构造未持久化的识别日志；审计列由仓储写入。
///
/// 形参 `ocr_no`：识别号；
/// 形参 `image_path`：图像路径。
fn new_log(ocr_no: &str, image_path: &str) -> OcrLog {
    OcrLog {
        id: 0,
        ocr_no: Some(ocr_no.to_owned()),
        image_path: Some(image_path.to_owned()),
        ocr_result: Some("OCR TEXT".to_owned()),
        qrcode_result: None,
        matched_data: None,
        status: LogStatus::Success,
        printed_at: None,
        remark: Some("流程测试".to_owned()),
        created_by: String::new(),
        created_at: String::new(),
        updated_by: String::new(),
        updated_at: String::new(),
    }
}

#[test]
fn should_archive_insert_query_load_and_mark_printed() {
    let dir = temp_dir("flow");
    let db_path = dir.join("flow.db");
    validate_db_open(&db_path, "flow-key").unwrap();
    let pool = open_pool(&db_path, "flow-key").unwrap();
    {
        let mut conn = pool.get().unwrap();
        run_migrations(&mut conn).unwrap();
    }
    let config = Arc::new(SystemConfigService::new(pool.clone()));
    let logs = OcrLogService::new(pool.clone());
    let images = OcrImageService::new(pool.clone(), Arc::clone(&config));

    // 归档开启：文件移动到监控目录下默认子目录，返回绝对路径。
    let image = dir.join("label.png");
    fs::write(&image, [9, 8, 7]).unwrap();
    config.set_archive_enabled(true).unwrap();
    config.set_watch_directory(dir.to_str().unwrap()).unwrap();
    let archived = images
        .archive_if_enabled(Some(image.to_str().unwrap()))
        .unwrap();
    let archived_path = PathBuf::from(&archived);
    assert!(archived_path.is_file());
    assert!(!image.exists());
    assert!(images.is_archived_path(Some(&archived_path)));
    assert!(archived_path.starts_with(&dir));

    // 日志落库与查询。
    let id = logs
        .insert(&new_log("OCR-FLOW-001", &archived), "alice")
        .unwrap();
    let stored = logs.find_by_ocr_no("OCR-FLOW-001").unwrap().unwrap();
    assert_eq!(stored.id, id);
    assert_eq!(stored.created_by, "alice");
    assert_eq!(stored.updated_by, "alice");
    assert_eq!(stored.remark.as_deref(), Some("流程测试"));
    assert_eq!(logs.find_latest().unwrap().unwrap().id, id);
    assert!(logs.exists_by_image_path(&archived).unwrap());

    let filtered = logs
        .page(PageQuery::default().with_filters(BTreeMap::from([
            ("ocrNo".to_owned(), "flow-001".to_owned()),
            ("ocrNoMode".to_owned(), "CONTAINS".to_owned()),
            ("status".to_owned(), "SUCCESS".to_owned()),
        ])))
        .unwrap();
    assert_eq!(filtered.total_elements, 1);
    assert_eq!(filtered.content[0].id, id);

    // 图片加载：归档后路径直接命中，媒体类型按扩展名推断。
    let loaded = images.load_by_ocr_no(Some("OCR-FLOW-001")).unwrap();
    assert_eq!(loaded.ocr_no, "OCR-FLOW-001");
    assert_eq!(loaded.media_type, "image/png");
    assert_eq!(loaded.bytes, vec![9, 8, 7]);

    // 打印回写幂等：仅首次写入生效。
    logs.mark_printed_at("OCR-FLOW-001", "2026-12-21 10:00:00")
        .unwrap();
    logs.mark_printed_at("OCR-FLOW-001", "2026-12-21 11:00:00")
        .unwrap();
    assert_eq!(
        logs.find_by_ocr_no("OCR-FLOW-001")
            .unwrap()
            .unwrap()
            .printed_at
            .as_deref(),
        Some("2026-12-21 10:00:00")
    );

    // 删除：空切片无操作，非空批量删除。
    logs.delete(&[]).unwrap();
    assert!(logs.find_by_ocr_no("OCR-FLOW-001").unwrap().is_some());
    logs.delete(&[id]).unwrap();
    assert!(logs.find_latest().unwrap().is_none());
    assert!(logs.find_by_ocr_no("OCR-FLOW-001").unwrap().is_none());

    drop(images);
    drop(logs);
    drop(config);
    drop(pool);
    cleanup(&dir);
}
