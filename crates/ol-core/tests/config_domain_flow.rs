//! 配置域跨服务集成测试：覆盖数据层、服务层与 Excel 导入导出的端到端流程。
//!
//! 核心逻辑：使用 `%TEMP%/ol-core-flow-<pid>-<seq>` 独占目录与独立 SQLCipher 库，
//! 构造系统配置、标签模板、供应商、供应商物料、目标字段、用户与数据库查询服务，
//! 验证启用模板池缓存、子表同步保留创建审计列、可空文本归一、用户保护规则、
//! 供应商导入原子性与同 pair 冲突拦截、供应商删除预检及模板读写回环。
//! 测试结束先释放全部连接与服务再删除临时目录，避免 Windows 句柄占用。

use std::collections::BTreeSet;
use std::fmt::Debug;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ol_core::db::{DbPool, open_pool, run_migrations, validate_db_open};
use ol_core::error::{AppError, BusinessCode};
use ol_core::excel::{SupImportRow, SupMtrlImportRow, parse_sup_workbook, write_sup_template};
use ol_core::model::{
    OcrLabelField, OcrLabelSup, OcrLabelSupMtrl, OcrLabelTpl, OcrLabelTplRule, OcrLabelTplSup, Role,
};
use ol_core::paging::PageQuery;
use ol_core::service::database_query::DatabaseQueryService;
use ol_core::service::ocr_label_field::OcrLabelFieldService;
use ol_core::service::ocr_label_sup::OcrLabelSupService;
use ol_core::service::ocr_label_sup_mtrl::OcrLabelSupMtrlService;
use ol_core::service::ocr_label_tpl::OcrLabelTplService;
use ol_core::service::system_config::SystemConfigService;
use ol_core::service::user::UserService;
use rusqlite::params;

/// 临时目录序号：保证同进程并行测试使用互不冲突的独占目录。
static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

/// 用于证明创建审计列在子表同步时不被改写的回溯时间。
const BACKDATED: &str = "2020-01-01 00:00:00";

/// 创建本测试独占的临时目录与已迁移的 SQLCipher 连接池。
fn setup_flow_database() -> (PathBuf, DbPool) {
    let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("ol-core-flow-{}-{sequence}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("flow.db");
    validate_db_open(&path, "flow-key").unwrap();
    let pool = open_pool(&path, "flow-key").unwrap();
    {
        let mut conn = pool.get().unwrap();
        run_migrations(&mut conn).unwrap();
    }
    (dir, pool)
}

/// 删除测试临时目录；Windows 上连接池后台线程可能短暂持有文件句柄，
/// 因此以短间隔重试，最迟约两秒后仍失败则让测试失败。
///
/// 形参 `dir`：待删除的临时目录。
fn cleanup(dir: &Path) {
    for _ in 0..100 {
        if fs::remove_dir_all(dir).is_ok() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    fs::remove_dir_all(dir).unwrap();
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

/// 构造未持久化的供应商实体。
///
/// 形参 `code`：供应商编码；
/// 形参 `name`：供应商名称；
/// 形参 `enabled`：是否启用；
/// 形参 `remark`：备注（`None` 表示无备注）。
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

/// 构造未持久化的供应商物料实体。
///
/// 形参 `sup_id`：所属供应商主键；
/// 形参 `sup_mtrl_code`：供应商物料编码；
/// 形参 `mtrl_code`：标准物料编码；
/// 形参 `remark`：备注（`None` 表示无备注）。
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

/// 构造未持久化的目标字段实体。
///
/// 形参 `code`：字段编码；
/// 形参 `name`：字段名称；
/// 形参 `enabled`：是否启用；
/// 形参 `remark`：备注（`None` 表示无备注）。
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

/// 构造未持久化的标签模板规则实体。
///
/// 形参 `target_field`：目标字段编码；
/// 形参 `ocr_expression`：文字轨提取表达式；
/// 形参 `escape_expression`：替换规则表达式；
/// 形参 `qrcode_expression`：二维码轨提取表达式；
/// 形参 `enabled`：是否启用；
/// 形参 `remark`：备注（`None` 表示无备注）。
fn new_rule(
    target_field: &str,
    ocr_expression: Option<&str>,
    escape_expression: Option<&str>,
    qrcode_expression: Option<&str>,
    enabled: bool,
    remark: Option<&str>,
) -> OcrLabelTplRule {
    OcrLabelTplRule {
        id: 0,
        template_id: 0,
        target_field: target_field.to_owned(),
        ocr_expression: ocr_expression.map(str::to_owned),
        escape_expression: escape_expression.map(str::to_owned),
        qrcode_expression: qrcode_expression.map(str::to_owned),
        enabled,
        remark: remark.map(str::to_owned),
        created_by: String::new(),
        created_at: String::new(),
        updated_by: String::new(),
        updated_at: String::new(),
    }
}

/// 构造未持久化的模板-供应商关联实体。
///
/// 形参 `sup`：待关联的已持久化供应商实体，其主键写入 `sup_id` 并填充 `sup`。
fn new_link(sup: &OcrLabelSup) -> OcrLabelTplSup {
    OcrLabelTplSup {
        id: 0,
        template_id: 0,
        sup_id: sup.id,
        priority: None,
        identifier: None,
        feature_rule: None,
        sup: Some(sup.clone()),
        remark: None,
        created_by: String::new(),
        created_at: String::new(),
        updated_by: String::new(),
        updated_at: String::new(),
    }
}

/// 构造供应商导入数据行。
///
/// 形参 `row_num`：Excel 实际行号；
/// 形参 `code`：供应商编码；
/// 形参 `name`：供应商名称；
/// 形参 `enabled`：是否启用；
/// 形参 `remark`：备注文本。
fn sup_import_row(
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

/// 构造供应商物料导入数据行。
///
/// 形参 `row_num`：Excel 实际行号；
/// 形参 `sup_code`：供应商编码；
/// 形参 `sup_mtrl_code`：供应商物料编码；
/// 形参 `mtrl_code`：标准物料编码；
/// 形参 `remark`：备注文本。
fn mtrl_import_row(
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

/// 统计供应商表记录数。
///
/// 形参 `pool`：测试连接池。
fn count_suppliers(pool: &DbPool) -> i64 {
    let conn = pool.get().unwrap();
    conn.query_row("SELECT COUNT(*) FROM ocr_label_sup", [], |row| row.get(0))
        .unwrap()
}

/// 统计供应商物料表记录数。
///
/// 形参 `pool`：测试连接池。
fn count_sup_mtrl(pool: &DbPool) -> i64 {
    let conn = pool.get().unwrap();
    conn.query_row("SELECT COUNT(*) FROM ocr_label_sup_mtrl", [], |row| {
        row.get(0)
    })
    .unwrap()
}

#[test]
fn should_run_config_domain_end_to_end_flow() {
    let (dir, pool) = setup_flow_database();
    run_config_domain_flow(pool.clone());
    drop(pool);
    cleanup(&dir);
}

/// 执行配置域端到端流程主体；服务与连接在函数返回时释放。
///
/// 形参 `pool`：已迁移的测试连接池。
fn run_config_domain_flow(pool: DbPool) {
    let system_config = Arc::new(SystemConfigService::new(pool.clone()));
    let tpl_service = OcrLabelTplService::new(pool.clone(), Arc::clone(&system_config));
    let sup_service = OcrLabelSupService::new(pool.clone());
    let sup_mtrl_service = OcrLabelSupMtrlService::new(pool.clone());
    let field_service = OcrLabelFieldService::new(pool.clone());
    let user_service = UserService::new(pool.clone());
    let db_query_service = DatabaseQueryService::new(pool.clone());

    // 供应商：备注按 java_trim 归一，空串落库为 None。
    let sup_one = sup_service
        .save(&new_sup("SUP-1", "供应商一", true, Some(" 常用 ")), "alice")
        .unwrap();
    assert_eq!(sup_one.remark.as_deref(), Some("常用"));
    let sup_two = sup_service
        .save(&new_sup("SUP-2", "供应商二", true, Some("")), "alice")
        .unwrap();
    assert!(sup_two.remark.is_none());
    assert_eq!(sup_service.find_enabled().unwrap().len(), 2);

    // 供应商物料：JOIN 回填供应商编码与名称，并可按供应商编码集合反查。
    let mtrl = sup_mtrl_service
        .save(
            &new_mtrl(sup_one.id, "SMT-1", "M-1", Some(" 物料备注 ")),
            "alice",
        )
        .unwrap();
    assert_eq!(mtrl.sup_code, "SUP-1");
    assert_eq!(mtrl.sup_name, "供应商一");
    assert_eq!(mtrl.remark.as_deref(), Some("物料备注"));
    let matched = sup_mtrl_service
        .find_mtrl_by_sup_codes_and_sup_mtrl_code(&BTreeSet::from(["SUP-1".to_owned()]), "SMT-1")
        .unwrap();
    assert_eq!(matched.len(), 1);
    assert_eq!(matched[0].id, mtrl.id);

    // 目标字段：纯空格备注归一为 None，种子字段与新增字段同时可见。
    let field = field_service
        .save(&new_field("batch_no", "批次号", true, Some("   ")), "alice")
        .unwrap();
    assert!(field.remark.is_none());
    let enabled_fields = field_service.find_enabled().unwrap();
    assert!(enabled_fields.iter().any(|f| f.field_code == "batch_no"));
    assert!(enabled_fields.iter().any(|f| f.field_code == "lotno"));

    // 标签模板：主规则空串转 None、纯空格表达式保留；关联供应商带完整实体。
    let template = OcrLabelTpl {
        id: 0,
        code: "TPL-1".to_owned(),
        name: "模板一".to_owned(),
        image_path: Some(String::new()),
        priority: 10,
        enabled: true,
        ocr_match_rule: Some(String::new()),
        qrcode_match_rule: Some(" ".to_owned()),
        qrcode_content_sanitize: None,
        remark: Some(" 模板备注 ".to_owned()),
        created_by: String::new(),
        created_at: String::new(),
        updated_by: String::new(),
        updated_at: String::new(),
        rules: vec![new_rule(
            "lotno",
            Some(" "),
            Some(""),
            Some(""),
            true,
            Some("   "),
        )],
        sups: vec![OcrLabelTplSup {
            id: 0,
            template_id: 0,
            sup_id: sup_one.id,
            priority: Some(1),
            identifier: Some(String::new()),
            feature_rule: Some(" ".to_owned()),
            sup: Some(sup_one.clone()),
            remark: Some("  ".to_owned()),
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        }],
    };
    let saved = tpl_service.save(&template, "alice").unwrap();
    assert!(saved.id > 0);
    assert_eq!(saved.name, "模板一");
    assert_eq!(saved.image_path, None);
    assert_eq!(saved.ocr_match_rule, None);
    assert_eq!(saved.qrcode_match_rule.as_deref(), Some(" "));
    assert_eq!(saved.remark.as_deref(), Some("模板备注"));
    assert_eq!(saved.rules.len(), 1);
    let saved_rule = saved.rules[0].clone();
    assert_eq!(saved_rule.ocr_expression.as_deref(), Some(" "));
    assert_eq!(saved_rule.escape_expression, None);
    assert_eq!(saved_rule.qrcode_expression, None);
    assert_eq!(saved_rule.remark, None);
    assert_eq!(saved_rule.created_by, "alice");
    assert_eq!(saved.sups.len(), 1);
    let saved_link = saved.sups[0].clone();
    assert_eq!(saved_link.identifier, None);
    assert_eq!(saved_link.feature_rule.as_deref(), Some(" "));
    assert_eq!(saved_link.remark, None);
    assert_eq!(saved_link.sup.as_ref().map(|sup| sup.id), Some(sup_one.id));

    // 重载后空串→None 与纯空格保留的口径保持不变。
    let reloaded = tpl_service.find_detail_by_id(saved.id).unwrap();
    assert_eq!(reloaded.rules[0].ocr_expression.as_deref(), Some(" "));
    assert_eq!(reloaded.rules[0].escape_expression, None);
    assert_eq!(reloaded.sups[0].identifier, None);
    assert_eq!(reloaded.sups[0].feature_rule.as_deref(), Some(" "));

    // 启用模板池：连续读取命中同一缓存实例。
    let first_pool = tpl_service.find_enabled().unwrap();
    let second_pool = tpl_service.find_enabled().unwrap();
    assert!(Arc::ptr_eq(&first_pool, &second_pool));
    assert_eq!(first_pool.len(), 1);
    assert_eq!(first_pool[0].name, "模板一");
    assert_eq!(first_pool[0].rules.len(), 1);
    assert_eq!(first_pool[0].sups.len(), 1);

    // 回溯既有子表创建时间，便于验证同步时保留 id/created_at/created_by。
    {
        let conn = pool.get().unwrap();
        conn.execute(
            "UPDATE ocr_label_tpl_rule SET created_at = ?1 WHERE id = ?2",
            params![BACKDATED, saved_rule.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE ocr_label_tpl_sup SET created_at = ?1 WHERE id = ?2",
            params![BACKDATED, saved_link.id],
        )
        .unwrap();
    }

    // 模拟表单提交：子表主键清零，按业务唯一键同步并保留既有创建审计列。
    let mut update = reloaded.clone();
    update.name = "模板一改".to_owned();
    update.remark = Some(" 更新备注 ".to_owned());
    update.rules[0].id = 0;
    update.rules[0].ocr_expression = Some("([A-Z0-9]+)".to_owned());
    update.rules[0].escape_expression = Some("A=>B".to_owned());
    update.rules[0].qrcode_expression = Some(String::new());
    update.rules[0].enabled = false;
    update.rules[0].remark = Some(" 规则备注 ".to_owned());
    update
        .rules
        .push(new_rule("qty", Some("\\d+"), None, None, true, None));
    update.sups[0].id = 0;
    update.sups[0].priority = Some(2);
    update.sups[0].identifier = Some("LOT".to_owned());
    update.sups[0].feature_rule = Some(" 特征 ".to_owned());
    update.sups[0].remark = Some(" 关联备注 ".to_owned());

    let updated = tpl_service.save(&update, "bob").unwrap();
    assert_eq!(updated.id, saved.id);
    assert_eq!(updated.name, "模板一改");
    assert_eq!(updated.remark.as_deref(), Some("更新备注"));
    assert_eq!(updated.rules.len(), 2);

    let kept_rule = updated
        .rules
        .iter()
        .find(|rule| rule.target_field == "lotno")
        .expect("既有规则应保留");
    assert_eq!(kept_rule.id, saved_rule.id);
    assert_eq!(kept_rule.created_by, "alice");
    assert_eq!(kept_rule.created_at, BACKDATED);
    assert_eq!(kept_rule.updated_by, "bob");
    assert_ne!(kept_rule.updated_at, BACKDATED);
    assert_eq!(kept_rule.ocr_expression.as_deref(), Some("([A-Z0-9]+)"));
    assert_eq!(kept_rule.escape_expression.as_deref(), Some("A=>B"));
    assert_eq!(kept_rule.qrcode_expression, None);
    assert!(!kept_rule.enabled);
    assert_eq!(kept_rule.remark.as_deref(), Some("规则备注"));

    let added_rule = updated
        .rules
        .iter()
        .find(|rule| rule.target_field == "qty")
        .expect("新增规则应插入");
    assert_ne!(added_rule.id, saved_rule.id);
    assert_eq!(added_rule.created_by, "bob");
    assert_eq!(added_rule.created_at, added_rule.updated_at);
    let rule_ids: Vec<i64> = updated.rules.iter().map(|rule| rule.id).collect();
    let mut sorted_ids = rule_ids.clone();
    sorted_ids.sort_unstable();
    assert_eq!(rule_ids, sorted_ids);

    assert_eq!(updated.sups.len(), 1);
    let kept_link = &updated.sups[0];
    assert_eq!(kept_link.id, saved_link.id);
    assert_eq!(kept_link.created_by, "alice");
    assert_eq!(kept_link.created_at, BACKDATED);
    assert_eq!(kept_link.updated_by, "bob");
    assert_eq!(kept_link.priority, Some(2));
    assert_eq!(kept_link.identifier.as_deref(), Some("LOT"));
    assert_eq!(kept_link.feature_rule.as_deref(), Some(" 特征 "));
    assert_eq!(kept_link.remark.as_deref(), Some("关联备注"));

    // 保存后缓存失效：重新加载得到新实例并反映更新内容。
    let refreshed_pool = tpl_service.find_enabled().unwrap();
    assert!(!Arc::ptr_eq(&first_pool, &refreshed_pool));
    assert_eq!(refreshed_pool.len(), 1);
    assert_eq!(refreshed_pool[0].name, "模板一改");
    assert_eq!(refreshed_pool[0].rules.len(), 2);

    // 数据库查询：表清单排除 schema_migrations 与 sqlite_ 内部表。
    let tables = db_query_service.list_tables().unwrap();
    let table_names: Vec<&str> = tables.iter().map(|table| table.name.as_str()).collect();
    assert!(!table_names.contains(&"schema_migrations"));
    assert!(table_names.iter().all(|name| !name.starts_with("sqlite_")));
    for expected in [
        "ocr_label_tpl",
        "ocr_label_sup",
        "ocr_label_sup_mtrl",
        "ocr_label_field",
        "users",
        "system_config",
    ] {
        assert!(table_names.contains(&expected), "缺少业务表 {expected}");
    }
    assert!(tables.iter().all(|table| table.remark.is_empty()));
    let columns = db_query_service.list_columns("ocr_label_sup_mtrl").unwrap();
    assert!(columns.iter().any(|column| column.name == "sup_mtrl_code"));
    assert!(
        db_query_service
            .list_columns("schema_migrations")
            .unwrap()
            .is_empty()
    );

    // 用户管理：创建管理员与操作员，验证禁用/删除保护规则。
    let admin = user_service
        .create_user(
            "admin",
            "admin-pass",
            Role::Admin,
            Some(" 管理员 "),
            "system",
        )
        .unwrap();
    assert_eq!(admin.role, Role::Admin);
    assert_eq!(admin.remark.as_deref(), Some("管理员"));
    assert!(admin.enabled);
    let operator = user_service
        .create_user(
            "operator",
            "operator-pass",
            Role::Operator,
            Some(""),
            "admin",
        )
        .unwrap();
    assert_eq!(operator.role, Role::Operator);
    assert!(operator.remark.is_none());

    assert_eq!(
        business_message(
            user_service.update_user(admin.id, "admin", None, false, None, admin.id, "admin",)
        ),
        "不能禁用当前登录用户"
    );
    assert_eq!(
        business_message(user_service.update_user(
            admin.id,
            "admin",
            None,
            false,
            None,
            operator.id,
            "admin",
        )),
        "不能禁用最后一个启用的管理员"
    );
    assert_eq!(
        business_message(user_service.delete_users(&[admin.id], operator.id)),
        "不能删除最后一个启用的管理员"
    );
    assert_eq!(
        business_message(user_service.delete_users(&[operator.id], operator.id)),
        "不能删除当前登录用户"
    );
    // 保护规则拦截后数据保持未变。
    assert!(user_service.find_by_id(admin.id).unwrap().unwrap().enabled);
    assert!(user_service.find_by_id(operator.id).unwrap().is_some());

    let updated_operator = user_service
        .update_user(
            operator.id,
            "operator",
            None,
            true,
            Some(" 操作员备注 "),
            admin.id,
            "admin",
        )
        .unwrap();
    assert_eq!(updated_operator.remark.as_deref(), Some("操作员备注"));
    user_service.delete_users(&[operator.id], admin.id).unwrap();
    assert!(user_service.find_by_id(operator.id).unwrap().is_none());

    // 模板导出并读回：生成仅含表头的供应商模板，解析无错误且无数据行。
    let workbook = write_sup_template().unwrap();
    let parsed = parse_sup_workbook(&workbook).unwrap();
    assert!(parsed.errors.is_empty());
    assert!(parsed.rows.is_empty());
}

#[test]
fn should_keep_import_atomic_and_reject_sup_mtrl_pair_conflicts() {
    let (dir, pool) = setup_flow_database();
    run_import_atomic_scenarios(pool.clone());
    drop(pool);
    cleanup(&dir);
}

/// 执行导入原子性与供应商删除预检场景主体。
///
/// 形参 `pool`：已迁移的测试连接池。
fn run_import_atomic_scenarios(pool: DbPool) {
    let sup_service = OcrLabelSupService::new(pool.clone());
    let mtrl_service = OcrLabelSupMtrlService::new(pool.clone());
    let system_config = Arc::new(SystemConfigService::new(pool.clone()));
    let tpl_service = OcrLabelTplService::new(pool.clone(), system_config);

    // 1. 供应商导入含批内重复编码：报错后整批零写入。
    let duplicate_rows = vec![
        sup_import_row(2, "SUP-D1", "重复供应商", true, ""),
        sup_import_row(3, "SUP-D1", "重复供应商二", true, ""),
    ];
    assert_eq!(
        business_message(sup_service.import_all(&duplicate_rows, "alice")),
        "第3行: 供应商编码 \"SUP-D1\" 与第2行重复"
    );
    assert_eq!(count_suppliers(&pool), 0);

    // 2. 库中已有 (SUP-1, SMT-1, M-1) 时导入同 pair 不同物料编码：
    //    冲突行报行级错误，同批其他行也不得写入。
    let sup_one = sup_service
        .save(&new_sup("SUP-1", "供应商一", true, None), "alice")
        .unwrap();
    let existing_mtrl = mtrl_service
        .save(&new_mtrl(sup_one.id, "SMT-1", "M-1", None), "alice")
        .unwrap();
    let db_conflict_rows = vec![
        mtrl_import_row(2, "SUP-1", "SMT-2", "M-2", ""),
        mtrl_import_row(3, "SUP-1", "SMT-1", "M-2", ""),
    ];
    assert_eq!(
        business_message(mtrl_service.import_all(&db_conflict_rows, "alice")),
        "第3行: 该供应商下物料编码 \"SMT-1\" 已存在"
    );
    assert_eq!(count_sup_mtrl(&pool), 1);
    let existing_after_db_conflict = mtrl_service.find_by_id(existing_mtrl.id).unwrap().unwrap();
    assert_eq!(existing_after_db_conflict.mtrl_code, "M-1");
    assert!(
        mtrl_service
            .page(PageQuery::default())
            .unwrap()
            .content
            .iter()
            .all(|row| row.sup_mtrl_code != "SMT-2")
    );

    // 3. 批内两行同 (sup_code, sup_mtrl_code) 但 mtrl_code 不同：
    //    后续行报同一错误文案，整批零写入（使用无库内冲突的 SUP-2 供应商）。
    let sup_two = sup_service
        .save(&new_sup("SUP-2", "供应商二", true, None), "alice")
        .unwrap();
    let batch_conflict_rows = vec![
        mtrl_import_row(2, "SUP-2", "SMT-1", "M-1", ""),
        mtrl_import_row(3, "SUP-2", "SMT-1", "M-2", ""),
    ];
    assert_eq!(
        business_message(mtrl_service.import_all(&batch_conflict_rows, "alice")),
        "第3行: 该供应商下物料编码 \"SMT-1\" 已存在"
    );
    assert_eq!(count_sup_mtrl(&pool), 1);
    assert!(
        mtrl_service
            .page(PageQuery::default())
            .unwrap()
            .content
            .iter()
            .all(|row| row.sup_id != sup_two.id)
    );

    // 4. 供应商删除预检：物料关联与模板关联分别返回对应阻止文案且数据保留。
    let sup_with_template = sup_service
        .save(&new_sup("SUP-T", "模板关联供应商", true, None), "alice")
        .unwrap();
    let guard_template = OcrLabelTpl {
        id: 0,
        code: "TPL-GUARD".to_owned(),
        name: "关联保护模板".to_owned(),
        image_path: None,
        priority: 0,
        enabled: true,
        ocr_match_rule: None,
        qrcode_match_rule: None,
        qrcode_content_sanitize: None,
        remark: None,
        created_by: String::new(),
        created_at: String::new(),
        updated_by: String::new(),
        updated_at: String::new(),
        rules: Vec::new(),
        sups: vec![new_link(&sup_with_template)],
    };
    tpl_service.save(&guard_template, "alice").unwrap();

    assert_eq!(
        business_message(sup_service.delete(&[sup_one.id])),
        "供应商已被供应商物料引用，无法删除"
    );
    assert!(sup_service.find_by_id(sup_one.id).unwrap().is_some());
    assert_eq!(
        business_message(sup_service.delete(&[sup_with_template.id])),
        "供应商已被标签模板关联，无法删除"
    );
    assert!(
        sup_service
            .find_by_id(sup_with_template.id)
            .unwrap()
            .is_some()
    );
}
