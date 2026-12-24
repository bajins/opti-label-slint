//! 打印指令分派与发送：对齐源 `AbstractPrintProvider.dispatchInstructionPrint`、
//! `InstructionPrintUtil.doPrint` 与各指令 Provider 的错误包装。
//!
//! 核心逻辑：
//! - 显式 `templateFormat` 且已注册（`xml`/`json`/`yaml`）时解码模板为 [`PrintPanel`]，
//!   交给对应语言的指令生成器生成完整指令，作为单个 UTF-8 帧返回；解码失败统一报
//!   [`PLACEHOLDER_TEMPLATE_ERROR`]；
//! - 其余情况走占位符路径：模板按 Java `new String(bytes, UTF_8)` 损失性解码，模板为空串
//!   或数据为空时不产生帧，否则按每条数据逐键做 `#key#` 字面量替换（`null` → 空串，
//!   未出现的占位符原样保留），每条数据一帧 UTF-8；
//! - [`send_instruction_frames`] 按顺序发送帧，空帧列表不调用后端；后端异常统一包装为
//!   `AppError::internal(format!("{SEND_ERROR_PREFIX}{cause}"))`。
//!
//! 设计意图：分派只认调用方显式给出的格式名，绝不嗅探模板内容；文件回退（`tempPath` +
//! `readLine`）不在本模块范围，由 P3c Provider 按源实现（差异登记于 `docs/parity/README.md`）。

use crate::error::AppError;
use crate::print::context::InstructionEnv;
use crate::print::context::PdfPrintContext;
use crate::print::data::PrintData;
use crate::print::data::java_value_to_string;
use crate::print::decode::decode_by_name;
use crate::print::decode::is_registered_format;
use crate::print::instruction::InstructionKind;
use crate::print::instruction::generate_by_kind;

/// 已注册格式模板解码失败时的错误文案（对齐源 `AbstractPrintProvider`）。
pub const PLACEHOLDER_TEMPLATE_ERROR: &str = "模板解析失败";

/// 指令发送异常的外层文案前缀（对齐源各指令 Provider 的 `PrintSystemException` 文案）。
pub const SEND_ERROR_PREFIX: &str = "打印服务异常:";

/// 显式格式已注册但对应语言生成器尚未接入时的内部错误文案。
///
/// 仅作为 Task 6 显式接缝的临时错误；Task 7–10 接入四语言生成器后不会触发。
const GENERATOR_UNAVAILABLE_ERROR: &str = "指令生成器尚未接入";

/// 原始指令发送后端：由平台层（Winspool）实现，测试可注入伪后端捕获字节。
pub trait RawPrinterBackend: Send + Sync {
    /// 发送一帧原始指令字节到指定打印机。
    ///
    /// 形参 `printer_name`：目标打印机名；
    /// 形参 `data`：待发送的原始指令字节。
    fn send_raw(&self, printer_name: &str, data: &[u8]) -> Result<(), AppError>;
}

/// 按模板格式与指令语言渲染待发送的指令帧。
///
/// 分派规则（对齐源 `dispatchInstructionPrint`）：
/// - `template_format` 显式给出且为已注册格式（`xml`/`json`/`yaml`，区分大小写）：
///   解码失败返回 [`AppError::internal`]（[`PLACEHOLDER_TEMPLATE_ERROR`]），成功则经
///   [`generate_by_kind`] 生成完整指令并作为单个 UTF-8 帧返回；
/// - 未传入、空白或未注册格式：不嗅探内容，走占位符路径。模板按 UTF-8 损失性解码；
///   模板为空串或 `datas` 为空时返回空帧列表；否则每条数据按条目顺序做 `#key#` 字面量
///   替换（`null` → 空串），每条数据生成一帧 UTF-8。
///
/// 形参 `kind`：指令语言；
/// 形参 `template_format`：调用方显式给出的模板格式名，可为 `None`；
/// 形参 `template_bytes`：模板原始字节；
/// 形参 `datas`：打印数据行列表；
/// 形参 `ctx`：打印渲染上下文；
/// 形参 `env`：指令生成环境。
pub fn render_instruction_frames(
    kind: InstructionKind,
    template_format: Option<&str>,
    template_bytes: &[u8],
    datas: &[PrintData],
    ctx: &PdfPrintContext,
    env: &InstructionEnv,
) -> Result<Vec<Vec<u8>>, AppError> {
    if let Some(format) = template_format.filter(|format| is_registered_format(format)) {
        let Some(panel) = decode_by_name(format, template_bytes) else {
            return Err(AppError::internal(PLACEHOLDER_TEMPLATE_ERROR));
        };
        let Some(instruction) = generate_by_kind(kind, &panel, datas, ctx, env) else {
            return Err(AppError::internal(GENERATOR_UNAVAILABLE_ERROR));
        };
        return Ok(vec![instruction.into_bytes()]);
    }
    Ok(render_placeholder_frames(template_bytes, datas))
}

/// 占位符路径：逐条数据做 `#key#` 字面量替换并生成 UTF-8 帧。
///
/// 对齐源 `InstructionPrintUtil.doPrint` 的发送条件 `isNotEmpty(content) &&
/// !printDatas.isEmpty()`：模板为空串或数据为空时返回空列表；否则每条数据独立替换，
/// 只替换数据行中出现的键，值按 Java `toString` 语义渲染（顶层 `null` → 空串）。
///
/// 形参 `template_bytes`：模板原始字节；
/// 形参 `datas`：打印数据行列表。
fn render_placeholder_frames(template_bytes: &[u8], datas: &[PrintData]) -> Vec<Vec<u8>> {
    let content = String::from_utf8_lossy(template_bytes);
    if content.is_empty() || datas.is_empty() {
        return Vec::new();
    }
    let mut frames = Vec::with_capacity(datas.len());
    for data in datas {
        let mut current = content.as_ref().to_owned();
        for (key, value) in data {
            let placeholder = format!("#{key}#");
            // 仅当当前文本包含占位符时替换；字面量替换，避免 `$`/`\` 被当作正则或转义。
            if current.contains(&placeholder) {
                current = current.replace(&placeholder, &java_value_to_string(value));
            }
        }
        frames.push(current.into_bytes());
    }
    frames
}

/// 按顺序发送指令帧。
///
/// 对齐源 `InstructionPrintUtil.sendRaw` 与各指令 Provider：帧列表为空时不调用后端；
/// 任一步骤失败立即停止并把异常包装为 `AppError::internal(format!("{SEND_ERROR_PREFIX}{cause}"))`。
///
/// 形参 `backend`：原始指令发送后端；
/// 形参 `printer_name`：目标打印机名；
/// 形参 `frames`：待发送的指令帧列表。
pub fn send_instruction_frames(
    backend: &dyn RawPrinterBackend,
    printer_name: &str,
    frames: &[Vec<u8>],
) -> Result<(), AppError> {
    for frame in frames {
        if let Err(error) = backend.send_raw(printer_name, frame) {
            return Err(AppError::internal(format!("{SEND_ERROR_PREFIX}{error}")));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::slice::from_ref;
    use std::sync::Mutex;

    use chrono::NaiveDate;
    use serde_json::Value;
    use serde_json::json;

    use super::{
        PLACEHOLDER_TEMPLATE_ERROR, RawPrinterBackend, SEND_ERROR_PREFIX,
        render_instruction_frames, send_instruction_frames,
    };
    use crate::error::{AppError, BusinessCode};
    use crate::print::context::{InstructionEnv, PdfPrintContext};
    use crate::print::data::PrintData;
    use crate::print::instruction::InstructionKind;

    /// 固定指令环境：2026-01-02 03:04:05（东八区）与空系统参数。
    fn fixed_env() -> InstructionEnv {
        InstructionEnv {
            now: NaiveDate::from_ymd_opt(2026, 1, 2)
                .and_then(|date| date.and_hms_opt(3, 4, 5))
                .expect("测试时间字面量应合法"),
            tz_offset_seconds: 8 * 3600,
            sys_params: BTreeMap::new(),
        }
    }

    /// 构造保持键序的数据行。
    ///
    /// 形参 `entries`：按键序给出的键值对。
    fn data(entries: Vec<(&str, Value)>) -> PrintData {
        let mut map = PrintData::new();
        for (key, value) in entries {
            map.insert(key.to_owned(), value);
        }
        map
    }

    /// 记录发送调用并按需注入失败的测试后端。
    struct RecordingBackend {
        /// 已收到的（打印机名，字节）序列。
        sent: Mutex<Vec<(String, Vec<u8>)>>,
        /// 第几次调用（0 基）返回错误；`None` 表示恒成功。
        fail_at: Option<usize>,
        /// 注入的错误。
        error: AppError,
    }

    impl RecordingBackend {
        /// 创建恒成功的记录后端。
        fn ok() -> Self {
            Self {
                sent: Mutex::new(Vec::new()),
                fail_at: None,
                error: AppError::internal("unused"),
            }
        }

        /// 创建在第 `fail_at` 次调用返回 `error` 的后端。
        ///
        /// 形参 `fail_at`：失败调用序号（0 基）；
        /// 形参 `error`：返回的错误。
        fn failing(fail_at: usize, error: AppError) -> Self {
            Self {
                sent: Mutex::new(Vec::new()),
                fail_at: Some(fail_at),
                error,
            }
        }

        /// 取出已记录的发送序列。
        fn sent(&self) -> Vec<(String, Vec<u8>)> {
            self.sent.lock().expect("测试互斥锁不应毒化").clone()
        }
    }

    impl RawPrinterBackend for RecordingBackend {
        fn send_raw(&self, printer_name: &str, data: &[u8]) -> Result<(), AppError> {
            let mut sent = self.sent.lock().expect("测试互斥锁不应毒化");
            let index = sent.len();
            sent.push((printer_name.to_owned(), data.to_vec()));
            if self.fail_at == Some(index) {
                return Err(self.error.clone());
            }
            Ok(())
        }
    }

    #[test]
    fn should_render_placeholder_frames_like_source_do_print() {
        let ctx = PdfPrintContext::create_default();
        let env = fixed_env();
        let kind = InstructionKind::Zpl;

        // 多键、null→空串、数字/浮点/布尔/嵌套值、未匹配占位符保留。
        let row = data(vec![
            ("id", json!("A")),
            ("none", Value::Null),
            ("num", json!(18)),
            ("float", json!(1.0)),
            ("flag", json!(true)),
            ("nested", json!([1, "a"])),
        ]);
        let frames = render_instruction_frames(
            kind,
            None,
            b"#id#|#none#|#num#|#float#|#flag#|#nested#|#missing#",
            &[row],
            &ctx,
            &env,
        )
        .expect("占位符路径不应失败");
        assert_eq!(frames, vec![b"A||18|1.0|true|[1, a]|#missing#".to_vec()]);

        // 起始位置与重复占位符均替换；特殊字符按字面量替换（不解释 `$`/`\`）。
        let row = data(vec![
            ("id", json!("007")),
            ("re", json!("a\\b$1^c")),
            ("money", json!("$100")),
        ]);
        let frames =
            render_instruction_frames(kind, None, b"#id#-#id#|#re#|#money#", &[row], &ctx, &env)
                .expect("占位符路径不应失败");
        assert_eq!(frames, vec![b"007-007|a\\b$1^c|$100".to_vec()]);

        // 每条数据一帧；模板内换行保留在同一帧中。
        let rows = [
            data(vec![("id", json!("A"))]),
            data(vec![("id", json!("B"))]),
        ];
        let frames = render_instruction_frames(kind, None, b"#id#\nline", &rows, &ctx, &env)
            .expect("占位符路径不应失败");
        assert_eq!(frames, vec![b"A\nline".to_vec(), b"B\nline".to_vec()]);

        // UTF-8 中文。
        let row = data(vec![("greeting", json!("你好世界"))]);
        let frames = render_instruction_frames(kind, None, b"#greeting#", &[row], &ctx, &env)
            .expect("占位符路径不应失败");
        assert_eq!(frames, vec!["你好世界".as_bytes().to_vec()]);

        // 空模板与空数据都不产生帧。
        let frames = render_instruction_frames(
            kind,
            None,
            b"",
            &[data(vec![("id", json!("A"))])],
            &ctx,
            &env,
        )
        .expect("空模板不应失败");
        assert!(frames.is_empty());
        let frames = render_instruction_frames(kind, None, b"#id#", &[], &ctx, &env)
            .expect("空数据不应失败");
        assert!(frames.is_empty());

        // 空白模板非空串，仍发送一帧。
        let frames = render_instruction_frames(kind, None, b" ", &[PrintData::new()], &ctx, &env)
            .expect("空白模板应发送");
        assert_eq!(frames, vec![b" ".to_vec()]);

        // 非法 UTF-8 按 Java new String(bytes, UTF_8) 损失性解码为 U+FFFD。
        let frames =
            render_instruction_frames(kind, None, b"x\xFFy", &[PrintData::new()], &ctx, &env)
                .expect("非法 UTF-8 应按 lossy 解码发送");
        assert_eq!(frames, vec!["x\u{FFFD}y".as_bytes().to_vec()]);

        // 代理区序列 ED A0 80：Rust 逐非法字节替换为 3 个 U+FFFD；Java 将整个畸形序列
        // 替换为 1 个 U+FFFD（替换粒度差异登记于 docs/parity/README.md P-71）。
        let frames =
            render_instruction_frames(kind, None, b"\xED\xA0\x80", &[PrintData::new()], &ctx, &env)
                .expect("代理区字节应按 lossy 解码发送");
        assert_eq!(frames, vec!["\u{FFFD}\u{FFFD}\u{FFFD}".as_bytes().to_vec()]);

        // 按数据行条目顺序依次字面量替换：前键值中的占位符可被后键展开，反之不回扫。
        let forward = data(vec![("a", json!("#b#")), ("b", json!("X"))]);
        let frames = render_instruction_frames(kind, None, b"#a#", &[forward], &ctx, &env)
            .expect("占位符路径不应失败");
        assert_eq!(frames, vec![b"X".to_vec()]);
        let reverse = data(vec![("b", json!("X")), ("a", json!("#b#"))]);
        let frames = render_instruction_frames(kind, None, b"#a#", &[reverse], &ctx, &env)
            .expect("占位符路径不应失败");
        assert_eq!(frames, vec![b"#b#".to_vec()]);
    }

    #[test]
    fn should_route_unregistered_format_to_placeholder_and_fail_bad_template() {
        let ctx = PdfPrintContext::create_default();
        let env = fixed_env();
        let row = data(vec![("id", json!("A"))]);

        // 未传、未注册、大小写不匹配与空串格式均走占位符路径，且不嗅探内容。
        for format in [None, Some("rdlx"), Some("XML"), Some("")] {
            let frames = render_instruction_frames(
                InstructionKind::Zpl,
                format,
                b"#id#",
                from_ref(&row),
                &ctx,
                &env,
            )
            .expect("未注册格式应走占位符路径");
            assert_eq!(frames, vec![b"A".to_vec()], "format={format:?}");
        }
        let frames = render_instruction_frames(
            InstructionKind::Zpl,
            Some("rdlx"),
            br##"{"a":"#id#"}"##,
            from_ref(&row),
            &ctx,
            &env,
        )
        .expect("JSON 形状的未注册格式应按占位符处理");
        assert_eq!(frames, vec![br#"{"a":"A"}"#.to_vec()]);

        // 显式已注册格式解码失败 → 模板解析失败，不落入占位符路径。
        for (format, bytes) in [
            ("xml", b"not xml".as_slice()),
            ("json", b"not json".as_slice()),
            ("yaml", b"[]".as_slice()),
            ("json", b"#id#".as_slice()),
        ] {
            let error = render_instruction_frames(
                InstructionKind::Zpl,
                Some(format),
                bytes,
                from_ref(&row),
                &ctx,
                &env,
            )
            .expect_err("坏模板应返回错误");
            assert_eq!(error, AppError::internal(PLACEHOLDER_TEMPLATE_ERROR));
            assert_eq!(error.to_string(), "模板解析失败");
        }
        assert_eq!(PLACEHOLDER_TEMPLATE_ERROR, "模板解析失败");
    }

    #[test]
    fn should_wrap_send_errors_and_count_frames() {
        assert_eq!(SEND_ERROR_PREFIX, "打印服务异常:");

        // 顺序发送全部帧。
        let backend = RecordingBackend::ok();
        let frames = vec![b"one".to_vec(), b"two".to_vec()];
        assert_eq!(
            send_instruction_frames(&backend, "printer-1", &frames),
            Ok(())
        );
        assert_eq!(
            backend.sent(),
            vec![
                ("printer-1".to_owned(), b"one".to_vec()),
                ("printer-1".to_owned(), b"two".to_vec()),
            ]
        );

        // 空帧列表不调用后端。
        let backend = RecordingBackend::ok();
        assert_eq!(send_instruction_frames(&backend, "printer-1", &[]), Ok(()));
        assert!(backend.sent().is_empty());

        // 中途失败：停止后续帧并包装文案为 `打印服务异常:{cause}`。
        let backend = RecordingBackend::failing(1, AppError::internal("端口被占用"));
        let frames = vec![b"one".to_vec(), b"two".to_vec(), b"three".to_vec()];
        let error =
            send_instruction_frames(&backend, "printer-1", &frames).expect_err("第二帧应失败");
        assert_eq!(error, AppError::internal("打印服务异常:端口被占用"));
        assert_eq!(error.to_string(), "打印服务异常:端口被占用");
        assert_eq!(backend.sent().len(), 2);

        // 业务异常同样被包装。
        let backend = RecordingBackend::failing(
            0,
            AppError::business(BusinessCode::BusinessError, "打印机离线"),
        );
        let error = send_instruction_frames(&backend, "printer-1", &[b"one".to_vec()])
            .expect_err("应包装业务异常");
        assert_eq!(error, AppError::internal("打印服务异常:打印机离线"));

        // 占位符路径帧数与发送次数一致；0 帧不发送。
        let ctx = PdfPrintContext::create_default();
        let env = fixed_env();
        let rows = [
            data(vec![("id", json!("A"))]),
            data(vec![("id", json!("B"))]),
        ];
        let frames =
            render_instruction_frames(InstructionKind::Epl, None, b"#id#", &rows, &ctx, &env)
                .expect("占位符路径不应失败");
        assert_eq!(frames.len(), 2);
        let backend = RecordingBackend::ok();
        send_instruction_frames(&backend, "p", &frames).expect("发送应成功");
        assert_eq!(backend.sent().len(), 2);

        let frames = render_instruction_frames(InstructionKind::Epl, None, b"", &rows, &ctx, &env)
            .expect("空模板应返回空帧");
        let backend = RecordingBackend::ok();
        send_instruction_frames(&backend, "p", &frames).expect("空帧发送应成功");
        assert!(backend.sent().is_empty());
    }
}
