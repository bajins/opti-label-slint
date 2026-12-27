//! P4 设计器端到端验收：工具箱新建、画布手势、命令栈、属性、数据与保存回读。
//!
//! 本模块以公开纯逻辑接口串起用户路径，避免只验证单个函数：
//! 1. 空白文档 → 工具箱添加 text/barcode/table → 拖拽吸附提交 → 对齐/层级/复制粘贴/
//!    原位复制/撤销重做 → 属性写回 → 自定义变量与查询参数 → 保存/回读逐字段一致；
//! 2. 旧设计器词汇 `rect`/`roundedRect` 仅加载迁移，打印解码器保持原词；
//! 3. `PrinterTplService` 临时库新增/更新、单行与审计列保留；
//! 4. 打印弹窗取数合并、请求构造、96dpi 预览与直调 OPTI_LABEL 队列（假后端）；
//! 5. Excel 本地夹具经默认取数器读取；SQLite 命名参数/行截断与 Excel/HTTP 的格式和
//!    错误矩阵引用 Task 6 既有单测，避免重复造夹具。
//!
//! 测试使用 `%TEMP%/ol-p4-acceptance-<pid>-<seq>` 独占目录并在结束清理；队列使用
//! 假 RAW/Doc/Bitmap 后端，不触达真实打印机。

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;
use std::slice;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use chrono::{Local, NaiveDate};
use ol_core::db::{open_pool, run_migrations};
use ol_core::error::AppError;
use ol_core::model::PrtToolType;
use ol_core::print::context::PdfPrintContext;
use ol_core::print::decode::try_decode_json;
use ol_core::print::dispatch::RawPrinterBackend;
use ol_core::print::model::{
    ModelParameter, PanelDataSource, PanelDataset, PanelField, PanelQueryParam, PrintModel,
    PrintPanel,
};
use ol_core::service::printer_tpl::PrinterTplService;
use ol_print::engine::{
    BitmapPrinterBackend, DocPrinterBackend, PrintCallbackExecutor, PrintError, PrintPage,
    PrintQueueService, PrintSettings, PrintTaskManager, PrintTaskStatus, PrinterCatalog,
    RenderBackends, UnavailableHtmlRenderer,
};
use ol_print::fonts::{FontConfig, FontRegistry};
use ol_print::preview::render_preview_with_env;
use rusqlite::Connection;
use rust_xlsxwriter::Workbook;
use serde_json::{Value, from_slice, from_str, json};

use super::canvas::{CanvasEvent, CanvasInteraction, CanvasTarget, CanvasView, Modifiers};
use super::commands::{AlignAction, ZOrderAction};
use super::context::DesignerContext;
use super::data;
use super::dataset_fetch::DefaultDatasetFetcher;
use super::geometry::mm_to_px;
use super::model;
use super::print_dialog::{PREVIEW_DPI, PrintDialogModel, preview_env, submit_direct};
use super::property::PropertyValue;
use super::snap::Axis;
use super::toolbox::{self, ToolboxDefaults};

/// 测试临时目录序号，保证并行用例互不干扰。
static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

/// 创建本测试独占的临时目录 `%TEMP%/ol-p4-acceptance-<pid>-<seq>`。
fn temp_dir() -> PathBuf {
    let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = env::temp_dir().join(format!("ol-p4-acceptance-{}-{sequence}", process::id()));
    fs::create_dir_all(&dir).expect("应可创建临时目录");
    dir
}

/// 删除临时目录；Windows 句柄可能延迟释放，短间隔重试。
///
/// 形参 `dir`：待删除的临时目录。
fn remove_temp_dir(dir: &Path) {
    for _ in 0..100 {
        if fs::remove_dir_all(dir).is_ok() {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    fs::remove_dir_all(dir).expect("应可删除临时目录");
}

/// 毫米 → zoom=1 的工作区逻辑像素。
///
/// 形参 `mm`：毫米值。
fn px(mm: f32) -> f32 {
    mm_to_px(mm, 1.0)
}

/// 构造画布按下事件。
///
/// 形参 `x`：逻辑像素 x；
/// 形参 `y`：逻辑像素 y；
/// 形参 `target`：命中目标。
fn press(x: f32, y: f32, target: CanvasTarget) -> CanvasEvent {
    CanvasEvent::Press {
        x,
        y,
        target,
        modifiers: Modifiers::default(),
    }
}

/// 构造画布拖拽事件。
///
/// 形参 `x`：逻辑像素 x；
/// 形参 `y`：逻辑像素 y。
fn drag(x: f32, y: f32) -> CanvasEvent {
    CanvasEvent::Drag { x, y, ctrl: false }
}

/// 构造画布释放事件。
///
/// 形参 `x`：逻辑像素 x；
/// 形参 `y`：逻辑像素 y；
/// 形参 `now_ms`：当前毫秒时钟。
fn release(x: f32, y: f32, now_ms: u64) -> CanvasEvent {
    CanvasEvent::Release { x, y, now_ms }
}

/// 以一次编辑事务追加工具箱组件并返回其下标。
///
/// 形参 `ctx`：设计器上下文；
/// 形参 `component`：工具箱默认模型。
fn push_model(ctx: &mut DesignerContext, component: PrintModel) -> usize {
    let index = ctx.doc().models.len();
    ctx.run_edit(move |doc, _| {
        doc.models.push(component);
        Ok(())
    })
    .expect("追加工具箱组件应成功");
    index
}

/// 构造带默认几何的三件套：文本、条码与表格（互不重叠）。
fn default_components() -> (PrintModel, PrintModel, PrintModel) {
    let mut text = toolbox::create_default_model("text", ToolboxDefaults::default());
    text.left = 10;
    text.top = 10;
    text.width = 10;
    text.height = 10;
    let mut barcode = toolbox::create_default_model("barcode", ToolboxDefaults::default());
    barcode.left = 30;
    barcode.top = 5;
    barcode.width = 20;
    barcode.height = 10;
    let mut table = toolbox::create_default_model("table", ToolboxDefaults::default());
    table.left = 5;
    table.top = 20;
    (text, barcode, table)
}

/// 验收 1：工具箱 → 画布手势 → 命令栈 → 属性 → 数据 → 保存/回读逐字段一致。
#[test]
fn should_complete_designer_flow_and_roundtrip_document() {
    let mut ctx = DesignerContext::blank();
    let (text, barcode, table) = default_components();
    push_model(&mut ctx, text);
    push_model(&mut ctx, barcode);
    push_model(&mut ctx, table);
    assert_eq!(ctx.doc().models.len(), 3);

    // 拖拽文本框向左 8mm：预览 left=2 命中纸张左缘吸附，释放时一次提交并落在 0。
    let mut canvas = CanvasInteraction::new();
    let view = CanvasView::new((800.0, 600.0));
    canvas
        .handle(
            &mut ctx,
            view,
            press(px(15.0), px(15.0), CanvasTarget::Model(0)),
        )
        .expect("按下应成功");
    canvas
        .handle(&mut ctx, view, drag(px(7.0), px(15.0)))
        .expect("拖拽应成功");
    let members = canvas.drag_members().expect("应有拖拽预览");
    assert_eq!(members[0].left, 2, "预览几何不写文档");
    assert_eq!(
        (ctx.doc().models[0].left, ctx.doc().models[0].top),
        (10, 10),
        "拖拽中文档保持按下时几何"
    );
    assert_eq!(canvas.guides()[0].axis, Axis::Vertical);
    assert_eq!(canvas.guides()[0].position_mm, 0.0);
    let undo_before = ctx.state().history.undo_len();
    canvas
        .handle(&mut ctx, view, release(px(7.0), px(15.0), 1_000))
        .expect("释放应成功");
    assert_eq!((ctx.doc().models[0].left, ctx.doc().models[0].top), (0, 10));
    assert_eq!(
        ctx.state().history.undo_len(),
        undo_before + 1,
        "一次拖拽一个撤销项"
    );

    // 对齐以末位选中（条码）为焦点：文本左移到 30。
    assert!(ctx.set_model_selection([0, 1]));
    ctx.align(AlignAction::Left).expect("左对齐应成功");
    assert_eq!(ctx.doc().models[0].left, 30);
    assert_eq!(ctx.doc().models[1].left, 30);

    // 条码置顶后复制、粘贴（+2mm）、撤销/重做与原位复制。
    ctx.z_order(ZOrderAction::Top).expect("置顶应成功");
    assert_eq!(
        ctx.doc()
            .models
            .last()
            .and_then(|model| model.classify.as_deref()),
        Some("barcode")
    );
    assert!(ctx.copy().expect("复制应成功"));
    ctx.paste().expect("粘贴应成功");
    assert_eq!(ctx.doc().models.len(), 5);
    assert_eq!(
        (ctx.doc().models[3].left, ctx.doc().models[3].top),
        (32, 12),
        "文本副本 +2mm"
    );
    assert_eq!(
        (ctx.doc().models[4].left, ctx.doc().models[4].top),
        (32, 7),
        "条码副本 +2mm"
    );
    let undo_paste = ctx.state().history.undo_len();
    assert!(ctx.undo().expect("撤销应成功"));
    assert_eq!(ctx.doc().models.len(), 3);
    assert!(ctx.redo().expect("重做应成功"));
    assert_eq!(ctx.doc().models.len(), 5);
    assert_eq!(
        ctx.state().history.undo_len(),
        undo_paste,
        "撤销再重做回到原栈深"
    );
    ctx.duplicate().expect("原位复制应成功");
    assert_eq!(ctx.doc().models.len(), 7);
    assert!(ctx.undo().expect("撤销原位复制应成功"));
    assert_eq!(ctx.doc().models.len(), 5);
    assert!(ctx.redo().expect("重做原位复制应成功"));
    assert_eq!(ctx.doc().models.len(), 7);

    // 属性写回：字体/边框、条码码制、表格属性。
    assert!(ctx.set_model_selection([0]));
    for (key, value) in [
        (
            "fontFamily",
            PropertyValue::Text("Microsoft YaHei".to_owned()),
        ),
        ("fontSize", PropertyValue::Text("16".to_owned())),
        ("fontBold", PropertyValue::Bool(true)),
        ("fontAlign", PropertyValue::Text("center".to_owned())),
        ("fontVAlign", PropertyValue::Text("center".to_owned())),
        ("border", PropertyValue::Bool(true)),
        ("borderWidth", PropertyValue::Integer(2)),
        (
            "borderColor",
            PropertyValue::Color(Some("#112233".to_owned())),
        ),
    ] {
        ctx.apply_property(key, value)
            .unwrap_or_else(|error| panic!("属性 {key} 应写回：{error}"));
    }
    assert!(ctx.set_model_selection([2]));
    for (key, value) in [
        ("codeFormat", PropertyValue::Text("EAN_13".to_owned())),
        ("codeText", PropertyValue::Text("6901234567892".to_owned())),
        ("codeWidth", PropertyValue::Integer(40)),
        ("codeHeight", PropertyValue::Integer(25)),
    ] {
        ctx.apply_property(key, value)
            .unwrap_or_else(|error| panic!("条码属性 {key} 应写回：{error}"));
    }
    assert!(ctx.set_model_selection([1]));
    for (key, value) in [
        ("headerHeight", PropertyValue::Text("12".to_owned())),
        ("tableHeadFix", PropertyValue::Bool(true)),
        ("firstPageTableHeadHidden", PropertyValue::Bool(true)),
        ("tableNotPrintHeight", PropertyValue::Integer(5)),
    ] {
        ctx.apply_property(key, value)
            .unwrap_or_else(|error| panic!("表格属性 {key} 应写回：{error}"));
    }

    // 数据页：自定义变量与查询参数，经数据编辑事务写回。
    let variable = ModelParameter {
        id: Some("seq".to_owned()),
        text: Some("流水号".to_owned()),
        value: Some("0001".to_owned()),
        auto_add: Some("Y".to_owned()),
        add_number: 2,
        ..ModelParameter::default()
    };
    let query_param = PanelQueryParam {
        id: Some("grp".to_owned()),
        name: Some("分组".to_owned()),
        r#type: Some("text".to_owned()),
        default_value: Some("A".to_owned()),
    };
    let variable_snapshot = variable.clone();
    let param_snapshot = query_param.clone();
    ctx.run_data_edit(move |doc, _| {
        data::add_variable(&mut doc.panel, variable);
        data::add_query_param(&mut doc.panel, query_param);
        Ok(())
    })
    .expect("数据编辑事务应成功");

    // 保存草稿：纸张置首、zIndex 1..n、数据列表保留。
    let draft = model::save_template(ctx.doc(), "验收模板", PrtToolType::OptiLabel)
        .expect("保存草稿应成功");
    assert_eq!(
        (draft.paper_width, draft.paper_height),
        (Some(60), Some(50))
    );
    let content = draft.template_content.clone().expect("应生成模板内容");
    let raw: Value = from_str(&content).expect("模板应为 JSON");
    let raw_models = raw["modelList"].as_array().expect("modelList 应为数组");
    assert_eq!(raw_models.len(), 8, "纸张 + 7 个组件");
    assert_eq!(raw_models[0]["classify"], json!("paper"));
    assert_eq!(raw_models[0]["zIndex"], json!(1));
    for (index, model) in raw_models.iter().enumerate().skip(1) {
        assert_eq!(model["zIndex"], json!(index as i64 + 1));
    }
    assert_eq!(raw["tableHeadFix"], json!(1));
    assert_eq!(raw["firstPageTableHeadHidden"], json!(1));
    assert_eq!(raw["tableNotPrintHeight"], json!(5));

    // 回读：纸张、组件逐字段一致（保存把 zIndex 重排为 2..n），列表属性保留。
    let loaded = model::load_template(&content).expect("回读应成功");
    assert_eq!((loaded.paper.width, loaded.paper.height), (60, 50));
    assert_eq!(loaded.paper.classify.as_deref(), Some("paper"));
    assert_eq!(loaded.models.len(), 7);
    let mut expected = ctx.doc().models.clone();
    for (index, model) in expected.iter_mut().enumerate() {
        model.z_index = index as i32 + 2;
    }
    assert_eq!(loaded.models, expected, "组件逐字段 round-trip 一致");
    assert_eq!(
        loaded.models[0].font_family.as_deref(),
        Some("Microsoft YaHei")
    );
    assert_eq!(loaded.models[0].font_size, 16.0);
    assert!(loaded.models[0].border);
    assert_eq!(loaded.models[0].border_width, 2);
    assert_eq!(loaded.models[0].border_color.as_deref(), Some("#112233"));
    assert_eq!(loaded.models[2].code_format.as_deref(), Some("EAN_13"));
    assert_eq!(loaded.models[2].code_width, 40);
    assert_eq!(loaded.models[2].code_height, 25);
    assert_eq!(loaded.models[1].pre_value.as_deref(), Some("12"));
    assert_eq!(
        loaded.panel.model_parameter_list.as_deref(),
        Some(slice::from_ref(&variable_snapshot))
    );
    assert_eq!(
        loaded.panel.query_param_list.as_deref(),
        Some(slice::from_ref(&param_snapshot))
    );
    assert_eq!(loaded.panel.table_head_fix, 1);
    assert_eq!(loaded.panel.first_page_table_head_hidden, 1);
    assert_eq!(loaded.panel.table_not_print_height, Some(5));
    assert_eq!(
        loaded.panel.model_list.as_deref(),
        Some(loaded.models.as_slice()),
        "加载后面板镜像与组件列表一致"
    );
    // 再次保存与首次内容逐字一致（zIndex/纸张/列表已稳定幂等）。
    assert_eq!(
        model::serialize_panel(&loaded).expect("再次序列化应成功"),
        content
    );
}

/// 验收 2：旧设计器词汇只在加载迁移，保存后保持新词且打印解码器不改写原词。
#[test]
fn should_migrate_legacy_classify_on_load_without_touching_decoder() {
    let legacy = json!({
        "paperWidth": 80.0,
        "paperHeight": 60.0,
        "modelList": [
            {"classify": "paper", "left": 0, "top": 0, "width": 80, "height": 60, "zIndex": 1},
            {"classify": "rect", "title": "旧矩形", "left": 10, "top": 10,
             "width": 20, "height": 20, "zIndex": 2},
            {"classify": "roundedRect", "title": "旧圆角", "left": 40, "top": 10,
             "width": 20, "height": 20, "zIndex": 3}
        ]
    });
    let text = legacy.to_string();
    let loaded = model::load_template(&text).expect("旧模板应可加载");
    assert_eq!((loaded.paper.width, loaded.paper.height), (80, 60));
    assert_eq!(
        (loaded.panel.paper_width, loaded.panel.paper_height),
        (80.0, 60.0)
    );
    assert_eq!(
        loaded
            .models
            .iter()
            .map(|model| model.classify.as_deref())
            .collect::<Vec<_>>(),
        [Some("box"), Some("circleRectangle")]
    );

    // 打印解码器不做设计器词汇迁移：同一文本仍读到 rect/roundedRect。
    let decoded = try_decode_json(&text).expect("打印解码应成功");
    let decoded_models = decoded.model_list.expect("应有组件列表");
    assert_eq!(decoded_models[1].classify.as_deref(), Some("rect"));
    assert_eq!(decoded_models[2].classify.as_deref(), Some("roundedRect"));

    // 保存并回读：迁移后的词汇与几何保持稳定。
    let draft =
        model::save_template(&loaded, "旧词迁移", PrtToolType::OptiLabel).expect("保存应成功");
    let saved = draft.template_content.expect("应有内容");
    assert!(!saved.contains("\"rect\""), "保存不应写回旧词 rect");
    assert!(!saved.contains("\"roundedRect\""));
    let reloaded = model::load_template(&saved).expect("回读应成功");
    assert_eq!(reloaded.models, loaded.models);
    assert_eq!(reloaded.paper, loaded.paper);
}

/// 验收 3：临时 SQLCipher 库新增 → 回读 → 编辑更新（单行、created_* 保留）。
#[test]
fn should_persist_and_update_designer_template_through_service() {
    let dir = temp_dir();
    let db_path = dir.join("designer.db");
    let pool = open_pool(&db_path, "p4-acceptance-key").expect("应可打开临时库");
    {
        let mut conn = pool.get().expect("应可取得连接");
        run_migrations(&mut conn).expect("迁移应成功");
    }
    let service = PrinterTplService::new(pool);

    let mut ctx = DesignerContext::blank();
    let (text, _, table) = default_components();
    push_model(&mut ctx, text);
    push_model(&mut ctx, table);
    ctx.set_paper_geometry(0, 0, 80, 60);
    let mut draft = model::save_template(ctx.doc(), "验收持久化", PrtToolType::OptiLabel)
        .expect("保存草稿应成功");
    draft.remark = Some("验收备注".to_owned());
    let saved = service.save(draft).expect("新增应成功");
    assert!(saved.id > 0);
    assert_eq!(saved.name, "验收持久化");
    assert_eq!(saved.engine_type, Some(PrtToolType::OptiLabel));
    assert_eq!(
        (saved.paper_width, saved.paper_height),
        (Some(80), Some(60))
    );
    assert_eq!(saved.remark.as_deref(), Some("验收备注"));
    assert!(!saved.created_by.is_empty(), "审计人应写入");
    let found = service
        .find_by_id(saved.id)
        .expect("查询应成功")
        .expect("应可回读");
    assert_eq!(found, saved);
    let loaded = model::load_template(saved.template_content.as_deref().unwrap_or_default())
        .expect("持久化内容应可回读");
    assert_eq!((loaded.paper.width, loaded.paper.height), (80, 60));
    assert_eq!(loaded.models.len(), 2);

    // 二次编辑：改名、改纸张并更新同一主键；created_* 与备注保留，列表仍只有一行。
    assert!(ctx.set_model_selection([0]));
    ctx.apply_property("title", PropertyValue::Text("改名文本".to_owned()))
        .expect("改名应成功");
    ctx.set_paper_geometry(0, 0, 70, 50);
    let mut edit = model::save_template(ctx.doc(), "验收持久化B", PrtToolType::OptiLabel)
        .expect("更新草稿应成功");
    edit.id = Some(saved.id);
    edit.remark = saved.remark.clone();
    let updated = service.save(edit).expect("更新应成功");
    assert_eq!(updated.id, saved.id);
    assert_eq!(updated.name, "验收持久化B");
    assert_eq!(
        (updated.paper_width, updated.paper_height),
        (Some(70), Some(50))
    );
    assert_eq!(updated.created_by, saved.created_by);
    assert_eq!(updated.created_at, saved.created_at);
    assert_eq!(updated.remark, saved.remark);
    assert_eq!(service.find_all().expect("列表应可查询").len(), 1);
    let reloaded = model::load_template(updated.template_content.as_deref().unwrap_or_default())
        .expect("更新内容应可回读");
    assert_eq!(reloaded.models[0].title.as_deref(), Some("改名文本"));
    assert_eq!((reloaded.paper.width, reloaded.paper.height), (70, 50));

    drop(service);
    remove_temp_dir(&dir);
}

/// 无操作 RAW 后端：直调队列测试不发送真实字节。
struct FakeRaw;

impl RawPrinterBackend for FakeRaw {
    /// 不发送任何字节。
    ///
    /// 形参 `_printer_name`：目标打印机；
    /// 形参 `_data`：RAW 字节。
    fn send_raw(&self, _printer_name: &str, _data: &[u8]) -> Result<(), AppError> {
        Ok(())
    }
}

/// 无操作文档投递后端。
struct FakeDoc;

impl DocPrinterBackend for FakeDoc {
    /// 不投递任何文档。
    ///
    /// 形参 `_printer`：目标打印机；
    /// 形参 `_datatype`：文档数据类型；
    /// 形参 `_bytes`：文档字节。
    fn send_document(
        &self,
        _printer: &str,
        _datatype: &str,
        _bytes: &[u8],
    ) -> Result<(), PrintError> {
        Ok(())
    }
}

/// 位图打印记录：打印机、份数与页面尺寸。
type BitmapRecord = (String, u32, Vec<(u32, u32)>);

/// 记录位图打印页的假后端。
#[derive(Default)]
struct FakeBitmap {
    /// 每次打印的（打印机、份数、页面尺寸）记录。
    records: Mutex<Vec<BitmapRecord>>,
}

impl BitmapPrinterBackend for FakeBitmap {
    /// 记录本次打印并返回成功。
    ///
    /// 形参 `printer`：目标打印机；
    /// 形参 `pages`：待打印页面；
    /// 形参 `copies`：份数。
    fn print_pages(
        &self,
        printer: &str,
        pages: &[PrintPage],
        copies: u32,
    ) -> Result<(), PrintError> {
        self.records.lock().expect("位图记录锁").push((
            printer.to_owned(),
            copies,
            pages
                .iter()
                .map(|page| (page.width_px, page.height_px))
                .collect(),
        ));
        Ok(())
    }

    /// 固定返回 72 DPI，使页面像素可预测。
    fn printer_dpi(&self, _printer: &str) -> Option<u32> {
        Some(72)
    }
}

/// 固定返回一台打印机的目录。
struct FakeCatalog {
    /// 打印机名称。
    name: String,
}

impl PrinterCatalog for FakeCatalog {
    /// 返回固定名称。
    fn list_printer_names(&self) -> Vec<String> {
        vec![self.name.clone()]
    }
}

/// 构造直调队列服务与假后端记录句柄。
///
/// 形参 `dir`：测试临时目录（输出 PDF 根目录与空字体目录）。
fn build_fake_queue(
    dir: &Path,
) -> (
    PrintQueueService,
    Arc<PrintTaskManager>,
    Arc<FakeBitmap>,
    Arc<PrintSettings>,
) {
    let bitmap = Arc::new(FakeBitmap::default());
    let fonts = Arc::new(FontRegistry::discover(&FontConfig {
        fonts_dir: dir.join("fonts"),
        fonts_default: String::new(),
        fonts_optional: String::new(),
        use_ttf: true,
        system_font_dirs: Vec::new(),
    }));
    let backends = RenderBackends::new(
        Arc::new(FakeRaw),
        Arc::new(FakeDoc),
        Arc::clone(&bitmap) as Arc<dyn BitmapPrinterBackend>,
        Arc::new(UnavailableHtmlRenderer),
        Arc::clone(&fonts),
        None,
    );
    let tasks = Arc::new(PrintTaskManager::new());
    let callback = Arc::new(PrintCallbackExecutor::new());
    let settings = Arc::new(PrintSettings {
        user_dir: dir.to_path_buf(),
        ..PrintSettings::default()
    });
    let queue = PrintQueueService::new(
        backends,
        Arc::clone(&tasks),
        callback,
        Arc::clone(&settings),
        fonts,
        None,
        Arc::new(FakeCatalog {
            name: "Printer-Label".to_owned(),
        }),
    );
    (queue, tasks, bitmap, settings)
}

/// 验收 4：打印弹窗合并取数、请求构造、96dpi 预览与直调 OPTI_LABEL 队列。
#[test]
fn should_build_print_dialog_and_submit_directly_to_queue() {
    let dir = temp_dir();
    let source_path = dir.join("designer-source.db");
    {
        let connection = Connection::open(&source_path).expect("应可创建源库");
        connection
            .execute_batch(
                "CREATE TABLE items(grp TEXT, code TEXT, qty INTEGER);\
                 INSERT INTO items VALUES ('A','A1',1),('A','A2',2),('B','B1',9);",
            )
            .expect("应可写入取数夹具");
    }

    let mut ctx = DesignerContext::blank();
    let mut text = toolbox::create_default_model("text", ToolboxDefaults::default());
    text.code_text = Some(toolbox::wrap_text_content("$P{code}"));
    push_model(&mut ctx, text);
    let code_field = PanelField {
        id: Some("code".to_owned()),
        ..PanelField::default()
    };
    let qty_field = PanelField {
        id: Some("qty".to_owned()),
        ..PanelField::default()
    };
    let dataset = PanelDataset {
        id: Some("ds_items".to_owned()),
        name: Some("物料".to_owned()),
        query: Some("SELECT code, qty FROM items WHERE grp = :grp ORDER BY code".to_owned()),
        fields: vec![code_field, qty_field],
        ..PanelDataset::default()
    };
    let source = PanelDataSource {
        id: Some("src_sqlite".to_owned()),
        name: Some("本地 SQLite".to_owned()),
        r#type: Some("DATABASE".to_owned()),
        jdbc_url: Some(format!("jdbc:sqlite:{}", source_path.display())),
        datasets: vec![dataset],
        ..PanelDataSource::default()
    };
    let variable = ModelParameter {
        id: Some("seq".to_owned()),
        value: Some("0001".to_owned()),
        ..ModelParameter::default()
    };
    let query_param = PanelQueryParam {
        id: Some("grp".to_owned()),
        name: Some("分组".to_owned()),
        r#type: Some("text".to_owned()),
        default_value: Some("A".to_owned()),
    };
    ctx.run_data_edit(move |doc, _| {
        data::add_source(&mut doc.panel, source);
        data::add_variable(&mut doc.panel, variable);
        data::add_query_param(&mut doc.panel, query_param);
        Ok(())
    })
    .expect("数据源编辑事务应成功");

    let mut dialog = PrintDialogModel::new(
        ctx.doc(),
        true,
        vec!["Printer-Label".to_owned()],
        Some("Printer-Label"),
    );
    assert_eq!(dialog.selected_printer(), Some("Printer-Label"));
    let ids: Vec<&str> = dialog
        .inputs
        .iter()
        .map(|input| input.id.as_str())
        .collect();
    assert_eq!(ids, ["code", "qty", "seq", "grp"], "字段→变量→查询参数");
    dialog.set_input_value(0, "MANUAL");
    let datas = dialog
        .build_datas(&DefaultDatasetFetcher::new())
        .expect("本地 SQLite 取数应成功");
    assert_eq!(datas.len(), 1);
    assert_eq!(datas[0].get("code"), Some(&json!("MANUAL")), "手动值优先");
    assert_eq!(datas[0].get("qty"), Some(&json!(1)), "首行空缺由取数补齐");
    assert_eq!(datas[0].get("seq"), Some(&json!("0001")));
    assert_eq!(datas[0].get("grp"), Some(&json!("A")));
    // 契约断言使用源常量字面量（而非被测模块常量），避免常量改名时测试随之漂移。
    let table_rows = datas[0]
        .get("printTableDatas")
        .and_then(Value::as_array)
        .expect("应写入 printTableDatas");
    assert_eq!(table_rows.len(), 2, "grp=A 的两行");
    assert_eq!(table_rows[0].get("code"), Some(&json!("A1")));
    assert_eq!(table_rows[1].get("code"), Some(&json!("A2")));

    // 预览：60×50mm @96dpi = 227×189，系统参数固定首页页码与同一墙钟。
    let fonts = FontRegistry::discover(&FontConfig {
        fonts_dir: dir.join("fonts"),
        fonts_default: String::new(),
        fonts_optional: String::new(),
        use_ttf: true,
        system_font_dirs: Vec::new(),
    });
    let now = NaiveDate::from_ymd_opt(2026, 12, 27)
        .expect("日期合法")
        .and_hms_opt(8, 9, 10)
        .expect("时间合法");
    let image = render_preview_with_env(
        &dialog.panel,
        &datas,
        &PdfPrintContext::create_default(),
        &fonts,
        true,
        PREVIEW_DPI,
        &preview_env(now, 0),
    )
    .expect("预览应成功");
    assert_eq!(image.dimensions(), (227, 189));

    // 请求：模板字节走 tempDataByte，不设置 prtToolType / jsonData。
    let attribute = dialog.attribute();
    let request = dialog
        .print_request("Printer-Label", attribute, datas.clone())
        .expect("模板序列化应成功");
    assert_eq!(request.print_service_name.as_deref(), Some("Printer-Label"));
    assert_eq!(request.prt_tool_type, None);
    assert_eq!(request.json_data, None);
    assert_eq!(request.print_datas.as_ref(), Some(&datas));
    let template_bytes = request.temp_data_byte.clone().expect("应有模板字节");
    let template_panel: PrintPanel = from_slice(&template_bytes).expect("模板字节应为面板 JSON");
    assert!(template_panel.print_attribute.is_some());
    let template_models = template_panel.model_list.expect("应含组件列表");
    assert_eq!(template_models[0].classify.as_deref(), Some("paper"));
    assert_eq!(template_models[1].classify.as_deref(), Some("text"));

    // 直调队列：不经 Dispatcher，任务已 submit 并成功，假位图后端收到 1 页 1 份。
    let (queue, tasks, bitmap, settings) = build_fake_queue(&dir);
    let handle = submit_direct(&queue, &tasks, &request).expect("入队应成功");
    let result = handle
        .wait_result(Duration::from_secs(30))
        .expect("任务应完成");
    assert_eq!(result.status, PrintTaskStatus::Success);
    assert_eq!(result.result_msg.as_deref(), Some("打印成功"));
    assert_eq!(
        tasks.query(handle.task_id()).map(|item| item.status),
        Some(PrintTaskStatus::Success),
        "taskId 应在任务表提交并更新"
    );
    let records = bitmap.records.lock().expect("位图记录锁");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].0, "Printer-Label");
    assert_eq!(records[0].1, 1);
    assert_eq!(records[0].2.len(), 1);
    drop(records);
    let date_dir = settings
        .user_dir
        .join("pdf")
        .join(Local::now().date_naive().format("%Y-%m-%d").to_string());
    let pdf_files = fs::read_dir(&date_dir)
        .expect("应生成 PDF 目录")
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "pdf"))
        .count();
    assert_eq!(pdf_files, 1, "直调队列应生成模板批次 PDF");

    queue.shutdown(Duration::from_secs(1));
    drop(queue);
    remove_temp_dir(&dir);
}

/// 验收 5：Excel 取数经默认取数器读取本地夹具（其余格式/错误矩阵引用 Task 6 既有覆盖）。
///
/// 本验收只断言默认取数器的 EXCEL 方言分派可用；Excel/HTTP/SQLite 的格式与错误矩阵
/// 由 `designer::dataset_fetch` 单元测试覆盖，避免重复造夹具。
#[test]
fn should_fetch_excel_rows_through_default_fetcher() {
    let dir = temp_dir();
    let path = dir.join("acceptance.xlsx");
    let mut workbook = Workbook::new();
    let sheet = workbook.add_worksheet();
    sheet.write_string(0, 0, "code").expect("写表头");
    sheet.write_string(1, 0, "A1").expect("写数据");
    workbook.save(&path).expect("保存 Excel");
    let source = PanelDataSource {
        r#type: Some("EXCEL".to_owned()),
        excel_path: Some(path.display().to_string()),
        ..PanelDataSource::default()
    };
    let dataset = PanelDataset {
        query: Some(String::new()),
        ..PanelDataset::default()
    };
    let rows = DefaultDatasetFetcher::new()
        .fetch_dataset(&source, &dataset, &HashMap::new())
        .expect("Excel 取数应成功");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get("code"), Some(&Value::String("A1".to_owned())));

    // 既有覆盖引用：Task 6 `should_read_excel_first_row_as_fields_and_skip_empty_rows`、
    // `should_fetch_json_rows_with_jpath_and_scalar_values`、
    // `should_report_json_http_and_parse_errors` 与
    // `should_bind_named_param_limit_rows_and_apply_calc_fields_on_sqlite`。
    drop(rows);
    remove_temp_dir(&dir);
}
