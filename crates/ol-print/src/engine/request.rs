//! 打印请求线协议、渲染模式/内容来源枚举与入口资源校验。
//!
//! 核心逻辑：对齐源 `PrintRequest`（21 个线协议字段 + 2 个 `@JsonIgnore` 派生字段）、
//! `RenderMode`、`ContentSource`、`ContentCodec` 与 `OptiLabelPrintUtils.resolveImageBytes`。
//! 设计意图：所有字段为 `Option`（缺失与 `null` 等价），未知字段忽略（对齐 Spring Boot
//! Jackson 默认）；`byte[]` 字段以标准 Base64 字符串承载（反序列化同时兼容数字数组）；
//! 内容字段统一经 [`ContentValue`] 复刻 `ContentCodec.decodeText` 的判定顺序。
//! 入口校验 [`PrintRequest::validate_ingress`] 为 Rust 新增的 DoS 缓解：限制模板 10 MiB、
//! 内容 50 MiB，并对 YAML 模板复用 `ol-core` 的别名预检（超过 50 拒绝）。该检查由
//! [`crate::engine::dispatcher::PrintDispatcher::print`] 在路由前统一调用（REST/WS/桌面
//! 一致生效）；`filePath`/`tempPath` 按目标文件元数据与扩展名套用相应上限，不读取文件。

use std::fmt;
use std::fs;

use ol_core::crypto::b64_decode_java;
use ol_core::crypto::b64_encode;
use ol_core::javacompat::str::java_is_blank;
use ol_core::javacompat::str::java_trim;
use ol_core::print::data::PrintData;
use ol_core::print::data::java_value_to_string;
use ol_core::print::decode::MAX_ALIASES;
use ol_core::print::decode::TemplateFormat;
use ol_core::print::decode::count_alias_tokens;
use ol_core::print::decode::is_registered_format;
use ol_core::print::decode::sniff;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;
use serde_json::Value;

use crate::engine::error::PrintError;

/// 模板字节上限（10 MiB）：`labelTempData`/`tempDataByte`/`jsonData`/`xmlData` 解码后。
pub const MAX_TEMPLATE_BYTES: usize = 10 * 1024 * 1024;

/// 内容字节上限（50 MiB）：`pdfData`/`imageData`/`svgData`/`htmlData`/`textData` 解码后。
pub const MAX_CONTENT_BYTES: usize = 50 * 1024 * 1024;

/// HTTP 请求体上限（64 MiB），供 `ol-server` 配置请求体大小限制。
pub const MAX_REQUEST_BODY_BYTES: usize = 64 * 1024 * 1024;

/// 渲染模式枚举（对齐源 `RenderMode`）。
///
/// 自绘式：`Vector`、`Bitmap`、`VectorDraw`；文档投递式：其余七种。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RenderMode {
    /// 自绘式矢量渲染。
    Vector,
    /// 自绘式位图渲染。
    Bitmap,
    /// 自绘式矢量绘制（含图形化绘制语义）。
    VectorDraw,
    /// 文档投递式 RAW：原始数据流直接发送打印机。
    Raw,
    /// 文档投递式 PDF：成品 PDF 字节直接发送。
    Pdf,
    /// 文档投递式 PostScript。
    Postscript,
    /// 文档投递式 PCL。
    Pcl,
    /// 文档投递式纯文本。
    TextPlain,
    /// 文档投递式 HTML。
    TextHtml,
    /// 文档投递式图片。
    Image,
}

impl RenderMode {
    /// 按名称解析渲染模式（忽略首尾 Java 空白与 ASCII 大小写），支持别名。
    ///
    /// 别名：`raster`/`bitmap`→`Bitmap`、`vector`→`Vector`、`vector_draw`→`VectorDraw`、
    /// `raw`→`Raw`、`pdf`→`Pdf`、`ps`/`postscript`→`Postscript`、`pcl`→`Pcl`、
    /// `text`/`text_plain`→`TextPlain`、`html`/`text_html`→`TextHtml`、`image`→`Image`；
    /// 空串或未知名称回退 `Vector`（对齐源 `fromName`）。
    ///
    /// 形参 `name`：模式名称或别名。
    pub fn from_name(name: &str) -> Self {
        let key = java_trim(name).to_ascii_lowercase();
        match key.as_str() {
            "vector" => Self::Vector,
            "raster" | "bitmap" => Self::Bitmap,
            "vector_draw" => Self::VectorDraw,
            "raw" => Self::Raw,
            "pdf" => Self::Pdf,
            "ps" | "postscript" => Self::Postscript,
            "pcl" => Self::Pcl,
            "text" | "text_plain" => Self::TextPlain,
            "html" | "text_html" => Self::TextHtml,
            "image" => Self::Image,
            _ => Self::Vector,
        }
    }

    /// 返回枚举名（大写，与源 `RenderMode.name()` 一致，用于不支持组合的错误文案）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Vector => "VECTOR",
            Self::Bitmap => "BITMAP",
            Self::VectorDraw => "VECTOR_DRAW",
            Self::Raw => "RAW",
            Self::Pdf => "PDF",
            Self::Postscript => "POSTSCRIPT",
            Self::Pcl => "PCL",
            Self::TextPlain => "TEXT_PLAIN",
            Self::TextHtml => "TEXT_HTML",
            Self::Image => "IMAGE",
        }
    }

    /// 判断是否为自绘式渲染模式（`Vector`/`Bitmap`/`VectorDraw`）。
    pub fn is_self_drawn(self) -> bool {
        matches!(self, Self::Vector | Self::Bitmap | Self::VectorDraw)
    }

    /// 判断是否为文档投递式渲染模式（自绘式的补集）。
    pub fn is_doc_delivery(self) -> bool {
        !self.is_self_drawn()
    }
}

impl fmt::Display for RenderMode {
    /// 输出大写枚举名（对齐源枚举 `toString()`）。
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// 打印内容来源枚举（对齐源 `ContentSource`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContentSource {
    /// 模板来源：XML/JSON/YAML 模板字节。
    Template,
    /// 成品 PDF 字节。
    Pdf,
    /// HTML 文本。
    Html,
    /// 纯文本内容。
    Text,
    /// 图片内容（PNG/JPG 等）。
    Image,
    /// SVG 矢量图形文本。
    Svg,
}

impl ContentSource {
    /// 返回大写枚举名（与源 `ContentSource.name()` 一致，用于错误文案）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Template => "TEMPLATE",
            Self::Pdf => "PDF",
            Self::Html => "HTML",
            Self::Text => "TEXT",
            Self::Image => "IMAGE",
            Self::Svg => "SVG",
        }
    }
}

impl fmt::Display for ContentSource {
    /// 输出大写枚举名（对齐源枚举 `toString()`）。
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// 多态内容字段值（`htmlData`/`jsonData`/`xmlData`/`textData`/`imageData`/`svgData`）。
///
/// 对齐源 `PrintRequest` 中以 `Object` 承载的内容字段：JSON 字符串保存原样；JSON 数字数组
/// 与对象等按 Jackson 反序列化后的 Java `toString()` 文本形态保存（如 `[72, 105]`、
/// `{b=2, a=x}`）；程序内也可直接构造 [`ContentValue::Bytes`] 对应 Java `byte[]`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentValue {
    /// 字节形态（对应 Java `byte[]`；线协议序列化为标准 Base64 字符串）。
    Bytes(Vec<u8>),
    /// 文本形态（JSON 字符串原样，其它 JSON 值保存 Java `toString` 文本）。
    Text(String),
}

impl ContentValue {
    /// 按源 `ContentCodec.decodeText` 解码为文本。
    ///
    /// 判定顺序：`byte[]` 形态按 UTF-8 损失性解码；字符串若长度 ≥4、为 4 的倍数且完全
    /// 匹配 `^[A-Za-z0-9+/]+={0,2}$`，按 Java Base64 解码器解码为字节后按 UTF-8 损失性
    /// 解码（失败回退原文）；其它值返回其 `toString` 文本。`None` 仅用于对齐源方法在
    /// null 输入时返回 null 的签名，非空内容恒返回 `Some`。
    pub fn decode_text(&self) -> Option<String> {
        match self {
            Self::Bytes(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
            Self::Text(text) => Some(decode_codec_text(text)),
        }
    }

    /// 按源 `OptiLabelPrintUtils.resolveImageBytes` 解析图片字节。
    ///
    /// 字节形态非空时优先返回其副本（空字节数组回退为 `None`，对齐源先判 `instanceof
    /// byte[]` 再判长度 > 0 后继续检查 `String` 分支的行为）；文本形态按 Java Base64
    /// 解码器解码（允许末段省略填充），解码失败返回 `None`。
    pub fn as_bytes(&self) -> Option<Vec<u8>> {
        match self {
            Self::Bytes(bytes) if !bytes.is_empty() => Some(bytes.clone()),
            Self::Bytes(_) => None,
            Self::Text(text) => b64_decode_java(text).ok(),
        }
    }

    /// 把 JSON 值转为内容值：字符串原样保存，其余值保存其 Java `toString` 文本。
    ///
    /// 形参 `value`：反序列化得到的 JSON 值。
    fn from_json_value(value: Value) -> Self {
        match value {
            Value::String(text) => Self::Text(text),
            other => Self::Text(java_value_to_string(&other)),
        }
    }
}

impl Serialize for ContentValue {
    /// 文本形态序列化为 JSON 字符串，字节形态序列化为标准 Base64 字符串（对齐 Jackson `byte[]`）。
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Bytes(bytes) => serializer.serialize_str(&b64_encode(bytes)),
            Self::Text(text) => serializer.serialize_str(text),
        }
    }
}

impl<'de> Deserialize<'de> for ContentValue {
    /// 按 JSON 形态反序列化为文本内容值（数组/对象/数字/布尔转为 Java `toString` 文本）。
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        Ok(Self::from_json_value(value))
    }
}

/// 复刻 `ContentCodec.decodeText` 的字符串分支：疑似 Base64 时解码，失败回退原文。
///
/// 形参 `text`：待解码文本。
fn decode_codec_text(text: &str) -> String {
    if is_likely_base64(text)
        && let Ok(bytes) = b64_decode_java(text)
    {
        return String::from_utf8_lossy(&bytes).into_owned();
    }
    text.to_owned()
}

/// 判断字符串是否符合源 `ContentCodec.isLikelyBase64` 的 Base64 特征。
///
/// 条件：长度不小于 4、为 4 的倍数、由 Base64 字符集组成且末尾最多两个 `=` 补位。
/// Base64 字符均为 ASCII，因此按字节检查与 Java 正则 `matches()` 等价。
///
/// 形参 `text`：待判定字符串。
fn is_likely_base64(text: &str) -> bool {
    let len = text.len();
    if len < 4 || !len.is_multiple_of(4) {
        return false;
    }
    let bytes = text.as_bytes();
    let padding = bytes.iter().rev().take_while(|&&byte| byte == b'=').count();
    if padding > 2 || padding == len {
        return false;
    }
    bytes[..len - padding]
        .iter()
        .all(|&byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/'))
}

/// 打印请求 DTO（对齐源 `PrintRequest`）。
///
/// 21 个线协议字段均为 `Option`，缺失与 `null` 等价；`tempDataByte` 与 `requestTimeZone`
/// 为 `@JsonIgnore` 派生字段（`#[serde(skip)]`），不参与序列化与反序列化。未知字段忽略。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrintRequest {
    /// 打印工具类型（1=OptiLabel，2=Bartender，3=CodeSoft，4=ZPL，5=TSPL，6=EPL，7=ESCPOS）。
    pub prt_tool_type: Option<i32>,
    /// 打印机逻辑名，解析后回写物理名。
    pub print_service_name: Option<String>,
    /// 模板字节数据直传（线协议为 Base64 字符串，反序列化兼容数字数组）。
    #[serde(with = "base64_bytes", default)]
    pub label_temp_data: Option<Vec<u8>>,
    /// 解析后的模板字节（派生字段，不参与序列化）。
    #[serde(skip)]
    pub temp_data_byte: Option<Vec<u8>>,
    /// Bartender/CodeSoft 模板文件路径。
    pub temp_path: Option<String>,
    /// 打印数据行列表（行内字段动态，保留键序）。
    pub print_datas: Option<Vec<PrintData>>,
    /// 调用模式 sync/async，默认 sync。
    pub print_mode: Option<String>,
    /// 回调地址，非空时回调模式优先。
    pub callback_url: Option<String>,
    /// 渲染模式名称（vector/bitmap/raw/pdf 等），未传用全局默认。
    pub print_render_mode: Option<String>,
    /// 是否先将内容转为 PDF，未传按来源默认。
    pub content_to_pdf: Option<bool>,
    /// 模板格式（xml/json/yaml），未传按输入推断。
    pub template_format: Option<String>,
    /// 是否将文字转为轮廓，未传用全局默认。
    pub text_to_outlines: Option<bool>,
    /// 是否嵌入字体子集，未传用全局默认。
    pub embed_subset: Option<bool>,
    /// HTML 内容（Base64/明文 String 或字节形态）。
    pub html_data: Option<ContentValue>,
    /// JSON 模板内容（Base64/明文 String 或字节形态）。
    pub json_data: Option<ContentValue>,
    /// XML 模板内容（Base64/明文 String 或字节形态）。
    pub xml_data: Option<ContentValue>,
    /// 成品 PDF 字节（线协议为 Base64 字符串，反序列化兼容数字数组）。
    #[serde(with = "base64_bytes", default)]
    pub pdf_data: Option<Vec<u8>>,
    /// 纯文本内容（Base64/明文 String 或字节形态）。
    pub text_data: Option<ContentValue>,
    /// 图片内容（Base64 String 或字节形态）。
    pub image_data: Option<ContentValue>,
    /// SVG 内容（Base64/明文 String 或字节形态）。
    pub svg_data: Option<ContentValue>,
    /// 服务端本地文件路径（内容来源最高优先级）。
    pub file_path: Option<String>,
    /// 识别号（业务追溯用，打印成功后回写识别日志打印时间）。
    pub ocr_no: Option<String>,
    /// 请求时区（Dispatcher 写入 `printDatas` 的 `requestTimeZone`，不参与序列化）。
    #[serde(skip)]
    pub request_time_zone: Option<String>,
}

impl PrintRequest {
    /// 判断本次打印是否为同步完成模式（非回调且非异步）。
    ///
    /// 对齐源 `isSyncMode`：`callbackUrl` 非空即回调模式（优先于 `printMode`）；
    /// `printMode` 忽略大小写等于 `async` 为异步模式；其余为同步模式。
    pub fn is_sync_mode(&self) -> bool {
        let has_callback = self
            .callback_url
            .as_deref()
            .is_some_and(|url| !url.is_empty());
        if has_callback {
            return false;
        }
        !self
            .print_mode
            .as_deref()
            .is_some_and(|mode| mode.eq_ignore_ascii_case("async"))
    }

    /// 入口资源校验：模板 ≤ 10 MiB、内容 ≤ 50 MiB、YAML 模板别名数 ≤ 50。
    ///
    /// 模板候选字段：`labelTempData`、`tempDataByte`、`jsonData`、`xmlData`（内容字段按
    /// `ContentCodec` 解码后的文本字节计）；内容字段：`pdfData`、`imageData`、`svgData`、
    /// `htmlData`、`textData`。`filePath` 按扩展名（与 Provider 的扩展名嗅探一致）对目标
    /// 文件元数据套用模板/内容上限；`tempPath` 按模板上限检查文件元数据，均不读取文件。
    /// YAML 模板：显式 `templateFormat` 非空白且等于 `yaml` 时对全部模板候选检查别名；
    /// 未显式指定（缺失或 Java 空白）时按 `sniff` 推断为 YAML 的候选检查别名；超过
    /// [`MAX_ALIASES`] 拒绝。超限返回 [`PrintError::System`] 并带明确中文文案（新行为，
    /// 差异登记 parity）。本方法由 `PrintDispatcher::print` 在路由前统一调用。
    pub fn validate_ingress(&self) -> Result<(), PrintError> {
        if let Some(bytes) = &self.label_temp_data {
            check_template_size("labelTempData", bytes.len())?;
        }
        if let Some(bytes) = &self.temp_data_byte {
            check_template_size("tempDataByte", bytes.len())?;
        }
        if let Some(value) = &self.json_data {
            check_template_size("jsonData", decoded_text_len(value))?;
        }
        if let Some(value) = &self.xml_data {
            check_template_size("xmlData", decoded_text_len(value))?;
        }
        if let Some(bytes) = &self.pdf_data {
            check_content_size("pdfData", bytes.len())?;
        }
        if let Some(value) = &self.image_data {
            check_content_size("imageData", content_byte_len(value))?;
        }
        if let Some(value) = &self.svg_data {
            check_content_size("svgData", decoded_text_len(value))?;
        }
        if let Some(value) = &self.html_data {
            check_content_size("htmlData", decoded_text_len(value))?;
        }
        if let Some(value) = &self.text_data {
            check_content_size("textData", decoded_text_len(value))?;
        }
        self.validate_file_sizes()?;
        self.validate_yaml_aliases()
    }

    /// 对 `filePath`/`tempPath` 指向的普通文件按元数据检查大小上限。
    ///
    /// `tempPath` 是指令类模板文件，在 `tempDataByte` 为空（Provider 实际读取文件）时按
    /// 模板上限检查；`filePath` 按扩展名区分：模板类（json/xml/yaml 等已注册格式）按
    /// 模板上限，内容类（pdf/html/txt/图片/svg）按内容上限，未知扩展名不检查（由 Provider
    /// 返回「不支持的文件类型」）。文件不存在、非普通文件或元数据读取失败时不拦截，
    /// 保持 Provider 的源错误路径。
    fn validate_file_sizes(&self) -> Result<(), PrintError> {
        // `tempDataByte` 非空时指令 Provider 优先使用内存模板，不读取 `tempPath` 文件。
        let temp_file_used = self
            .temp_data_byte
            .as_ref()
            .is_none_or(|bytes| bytes.is_empty());
        if temp_file_used
            && let Some(path) = self
                .temp_path
                .as_deref()
                .filter(|path| !java_is_blank(path))
            && let Some(size) = regular_file_size(path)
        {
            check_template_size("tempPath", size)?;
        }
        let Some(path) = self.file_path.as_deref().filter(|path| !path.is_empty()) else {
            return Ok(());
        };
        let Some(size) = regular_file_size(path) else {
            return Ok(());
        };
        // 扩展名口径与 Provider 的 `load_from_file` 一致：最后一个 `.` 之后转小写，
        // 无点号为显式空串。
        let extension = match path.rfind('.') {
            Some(index) => path[index + 1..].to_lowercase(),
            None => String::new(),
        };
        match extension.as_str() {
            "pdf" | "html" | "htm" | "txt" | "png" | "jpg" | "jpeg" | "gif" | "bmp" | "tif"
            | "tiff" | "svg" => check_content_size("filePath", size),
            _ if is_registered_format(&extension) => check_template_size("filePath", size),
            _ => Ok(()),
        }
    }

    /// 对可能作为 YAML 解析的模板候选执行别名数量预检。
    fn validate_yaml_aliases(&self) -> Result<(), PrintError> {
        let explicit_format = self
            .template_format
            .as_deref()
            .filter(|format| !java_is_blank(format));
        // 收集承载模板文本的候选：原始字节按 UTF-8 损失性解码（对齐 Java new String(bytes, UTF_8)）。
        let mut candidates: Vec<(&'static str, String)> = Vec::new();
        if let Some(bytes) = &self.temp_data_byte {
            candidates.push(("tempDataByte", String::from_utf8_lossy(bytes).into_owned()));
        }
        if let Some(bytes) = &self.label_temp_data {
            candidates.push(("labelTempData", String::from_utf8_lossy(bytes).into_owned()));
        }
        if let Some(value) = &self.json_data
            && let Some(text) = value.decode_text()
        {
            candidates.push(("jsonData", text));
        }
        if let Some(value) = &self.xml_data
            && let Some(text) = value.decode_text()
        {
            candidates.push(("xmlData", text));
        }
        for (field, text) in candidates {
            let is_yaml = match explicit_format {
                Some(format) => format == "yaml",
                None => sniff(text.as_bytes()) == TemplateFormat::Yaml,
            };
            if is_yaml && count_alias_tokens(&text, MAX_ALIASES) > MAX_ALIASES {
                return Err(PrintError::system(format!(
                    "YAML 模板别名数量超过上限：{field} 超过 {MAX_ALIASES} 个别名"
                )));
            }
        }
        Ok(())
    }
}

/// 返回普通文件的字节数；文件不存在、非普通文件或元数据读取失败返回 `None`。
///
/// 形参 `path`：目标路径。
fn regular_file_size(path: &str) -> Option<usize> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    // 32 位平台超出 usize 表达范围时按最大值处理，必然触发上限拒绝。
    Some(usize::try_from(metadata.len()).unwrap_or(usize::MAX))
}

/// 校验模板字节上限。
///
/// 形参 `field`：字段名（用于错误文案）；
/// 形参 `size`：解码后的字节数。
fn check_template_size(field: &str, size: usize) -> Result<(), PrintError> {
    if size > MAX_TEMPLATE_BYTES {
        return Err(PrintError::system(format!(
            "模板数据超过大小上限：{field} 为 {size} 字节，上限 {MAX_TEMPLATE_BYTES} 字节"
        )));
    }
    Ok(())
}

/// 校验内容字节上限。
///
/// 形参 `field`：字段名（用于错误文案）；
/// 形参 `size`：解码后的字节数。
fn check_content_size(field: &str, size: usize) -> Result<(), PrintError> {
    if size > MAX_CONTENT_BYTES {
        return Err(PrintError::system(format!(
            "内容数据超过大小上限：{field} 为 {size} 字节，上限 {MAX_CONTENT_BYTES} 字节"
        )));
    }
    Ok(())
}

/// 计算内容值按 `ContentCodec.decodeText` 解码后的文本字节数。
///
/// 形参 `value`：内容值。
fn decoded_text_len(value: &ContentValue) -> usize {
    value.decode_text().map_or(0, |text| text.len())
}

/// 计算内容值的有效字节数：优先取解码后的字节（图片字段），否则回退解码文本字节数。
///
/// 形参 `value`：内容值。
fn content_byte_len(value: &ContentValue) -> usize {
    value
        .as_bytes()
        .map_or_else(|| decoded_text_len(value), |bytes| bytes.len())
}

/// `byte[]` 线协议字段的 Base64 字符串序列化与兼容反序列化。
///
/// 序列化恒为标准 Base64 字符串（对齐 Jackson `byte[]`）；反序列化接受 Base64 字符串
/// 或字节数字数组（Jackson 对 `byte[]` 接受整数数组）。
mod base64_bytes {
    use serde::Deserialize;
    use serde::Deserializer;
    use serde::Serializer;
    use serde::de::Error as DeError;
    use serde_json::Value;

    use super::b64_decode_java;
    use super::b64_encode;

    /// 序列化 `Option<Vec<u8>>` 为 Base64 字符串或 `null`。
    ///
    /// 形参 `value`：待序列化字节；
    /// 形参 `serializer`：serde 序列化器。
    pub fn serialize<S: Serializer>(
        value: &Option<Vec<u8>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(bytes) => serializer.serialize_some(&b64_encode(bytes)),
            None => serializer.serialize_none(),
        }
    }

    /// 反序列化 `Option<Vec<u8>>`：兼容 Base64 字符串、字节数字数组与 `null`。
    ///
    /// 形参 `deserializer`：serde 反序列化器。
    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Vec<u8>>, D::Error> {
        let value = Option::<Value>::deserialize(deserializer)?;
        match value {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => b64_decode_java(&text)
                .map(Some)
                .map_err(|error| DeError::custom(error.to_string())),
            Some(Value::Array(items)) => {
                parse_byte_array(&items).map(Some).map_err(DeError::custom)
            }
            Some(other) => Err(DeError::custom(format!(
                "字节字段应为 Base64 字符串或字节数字数组: {other}"
            ))),
        }
    }

    /// 把 JSON 数字数组解析为字节（接受 -128..=255 并按低 8 位截断，对齐 Jackson `byte[]`）。
    ///
    /// 形参 `items`：JSON 数组元素。
    fn parse_byte_array(items: &[Value]) -> Result<Vec<u8>, String> {
        let mut bytes = Vec::with_capacity(items.len());
        for item in items {
            let number = item
                .as_i64()
                .ok_or_else(|| format!("字节数组元素应为整数: {item}"))?;
            if !(-128..=255).contains(&number) {
                return Err(format!("字节数组元素超出字节范围: {number}"));
            }
            bytes.push(number as u8);
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ContentSource, ContentValue, MAX_ALIASES, MAX_CONTENT_BYTES, MAX_REQUEST_BODY_BYTES,
        MAX_TEMPLATE_BYTES, PrintRequest, RenderMode,
    };
    use crate::engine::error::PrintError;
    use crate::fonts::test_support::TempDir;
    use serde_json::json;

    #[test]
    fn should_expose_ingress_limit_constants() {
        assert_eq!(MAX_TEMPLATE_BYTES, 10 * 1024 * 1024);
        assert_eq!(MAX_CONTENT_BYTES, 50 * 1024 * 1024);
        assert_eq!(MAX_REQUEST_BODY_BYTES, 64 * 1024 * 1024);
        assert_eq!(MAX_ALIASES, 50);
    }

    #[test]
    fn should_parse_render_modes_and_content_sources() {
        let cases = [
            ("vector", RenderMode::Vector),
            ("VECTOR", RenderMode::Vector),
            ("raster", RenderMode::Bitmap),
            ("bitmap", RenderMode::Bitmap),
            ("vector_draw", RenderMode::VectorDraw),
            ("  VECTOR_DRAW\t", RenderMode::VectorDraw),
            ("\u{0001}pdf", RenderMode::Pdf),
            ("raw", RenderMode::Raw),
            ("pdf", RenderMode::Pdf),
            ("ps", RenderMode::Postscript),
            ("postscript", RenderMode::Postscript),
            ("pcl", RenderMode::Pcl),
            ("text", RenderMode::TextPlain),
            ("text_plain", RenderMode::TextPlain),
            ("html", RenderMode::TextHtml),
            ("text_html", RenderMode::TextHtml),
            ("image", RenderMode::Image),
            ("", RenderMode::Vector),
            ("   ", RenderMode::Vector),
            ("unknown", RenderMode::Vector),
            ("text/html", RenderMode::Vector),
        ];
        for (name, expected) in cases {
            assert_eq!(RenderMode::from_name(name), expected, "模式名 {name:?}");
        }
        assert!(RenderMode::Vector.is_self_drawn());
        assert!(RenderMode::Bitmap.is_self_drawn());
        assert!(RenderMode::VectorDraw.is_self_drawn());
        assert!(!RenderMode::Raw.is_self_drawn());
        assert!(RenderMode::Raw.is_doc_delivery());
        assert!(!RenderMode::Vector.is_doc_delivery());
        assert_eq!(RenderMode::VectorDraw.as_str(), "VECTOR_DRAW");
        assert_eq!(RenderMode::VectorDraw.to_string(), "VECTOR_DRAW");
        assert_eq!(RenderMode::TextPlain.to_string(), "TEXT_PLAIN");
        assert_eq!(ContentSource::Template.as_str(), "TEMPLATE");
        assert_eq!(ContentSource::Pdf.as_str(), "PDF");
        assert_eq!(ContentSource::Html.as_str(), "HTML");
        assert_eq!(ContentSource::Text.as_str(), "TEXT");
        assert_eq!(ContentSource::Image.as_str(), "IMAGE");
        assert_eq!(ContentSource::Svg.as_str(), "SVG");
        assert_eq!(ContentSource::Svg.to_string(), "SVG");
    }

    #[test]
    fn should_decode_content_values_like_content_codec() {
        // 文本字符串：明文、Base64、短串、非 4 倍数、非法填充与空白均按源判定顺序处理。
        let cases = [
            ("hello 世界", "hello 世界"),
            ("aGVsbG8g5LiW55WM", "hello 世界"),
            ("aGk=", "hi"),
            ("YWJj", "abc"),
            ("ab", "ab"),
            ("abcde", "abcde"),
            ("A===", "A==="),
            ("YW Jj", "YW Jj"),
            // Java Base64 解码器忽略末尾未用位：AB== → 0x00。
            ("AB==", "\u{0000}"),
            // 解码结果非 UTF-8：按 Java new String(bytes, UTF_8) 替换为 U+FFFD。
            ("1234", "\u{FFFD}m\u{FFFD}"),
            // "true" 恰为 4 位 Base64 字符，被解码为非法 UTF-8 三字节 → 三个替换字符。
            ("true", "\u{FFFD}\u{FFFD}\u{FFFD}"),
        ];
        for (input, expected) in cases {
            let value = ContentValue::Text(input.to_owned());
            assert_eq!(
                value.decode_text().as_deref(),
                Some(expected),
                "输入 {input:?}"
            );
        }

        // 字节形态按 UTF-8 损失性解码；空字节 as_bytes 回退 None，非空优先返回副本。
        assert_eq!(
            ContentValue::Bytes("模板".as_bytes().to_vec())
                .decode_text()
                .as_deref(),
            Some("模板")
        );
        assert_eq!(
            ContentValue::Bytes(vec![0xFF]).decode_text().as_deref(),
            Some("\u{FFFD}")
        );
        assert_eq!(ContentValue::Bytes(Vec::new()).as_bytes(), None);
        assert_eq!(
            ContentValue::Bytes(vec![1, 2, 3]).as_bytes(),
            Some(vec![1, 2, 3])
        );
        // 文本形态 as_bytes：Java Base64 解码器接受省略填充，拒绝非法字符。
        assert_eq!(
            ContentValue::Text("aGk=".to_owned()).as_bytes(),
            Some(b"hi".to_vec())
        );
        assert_eq!(
            ContentValue::Text("YQ".to_owned()).as_bytes(),
            Some(b"a".to_vec())
        );
        assert_eq!(
            ContentValue::Text("iVBORw0KGgo=".to_owned()).as_bytes(),
            Some(vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A])
        );
        assert_eq!(
            ContentValue::Text("not base64!".to_owned()).as_bytes(),
            None
        );
    }

    #[test]
    fn should_deserialize_content_value_json_shapes_to_java_tostring_text() {
        // JSON 数字数组 → List<Integer>.toString() 文本；序列化保持字符串形态。
        let array: ContentValue = serde_json::from_value(json!([72, 105])).expect("数组应可解析");
        assert_eq!(array, ContentValue::Text("[72, 105]".to_owned()));
        assert_eq!(array.decode_text().as_deref(), Some("[72, 105]"));
        assert_eq!(
            serde_json::to_value(&array).expect("应可序列化"),
            json!("[72, 105]")
        );

        // 混合数组、对象、数字、布尔按 Java toString 文本保存（保留键序）。
        let mixed: ContentValue =
            serde_json::from_value(json!([72, "a", null, true])).expect("混合数组应可解析");
        assert_eq!(mixed, ContentValue::Text("[72, a, null, true]".to_owned()));
        let object: ContentValue =
            serde_json::from_value(json!({"b": 2, "a": "x"})).expect("对象应可解析");
        assert_eq!(object, ContentValue::Text("{b=2, a=x}".to_owned()));
        let number: ContentValue = serde_json::from_value(json!(72)).expect("数字应可解析");
        assert_eq!(number, ContentValue::Text("72".to_owned()));
        let double: ContentValue = serde_json::from_value(json!(1.5)).expect("小数应可解析");
        assert_eq!(double, ContentValue::Text("1.5".to_owned()));

        // JSON 字符串保持原样，解码延迟到 decode_text。
        let text: ContentValue = serde_json::from_value(json!("aGk=")).expect("字符串应可解析");
        assert_eq!(text, ContentValue::Text("aGk=".to_owned()));
        assert_eq!(text.decode_text().as_deref(), Some("hi"));

        // 字节形态序列化为标准 Base64 字符串。
        assert_eq!(
            serde_json::to_value(ContentValue::Bytes(b"hi".to_vec())).expect("应可序列化"),
            json!("aGk=")
        );
    }

    #[test]
    fn should_deserialize_print_request_byte_fields_from_base64_and_arrays() {
        let request: PrintRequest = serde_json::from_value(json!({
            "labelTempData": "aGVsbG8=",
            "pdfData": [37, 80, 68, 70]
        }))
        .expect("Base64 字符串与数字数组均应可反序列化");
        assert_eq!(
            request.label_temp_data.as_deref(),
            Some(b"hello".as_slice())
        );
        assert_eq!(request.pdf_data.as_deref(), Some(b"%PDF".as_slice()));

        // 序列化统一输出标准 Base64 字符串。
        let value = serde_json::to_value(&request).expect("应可序列化");
        assert_eq!(value["labelTempData"], json!("aGVsbG8="));
        assert_eq!(value["pdfData"], json!("JVBERg=="));

        // 非法 Base64 与越界数字返回反序列化错误。
        assert!(
            serde_json::from_value::<PrintRequest>(json!({"labelTempData": "not base64!"}))
                .is_err()
        );
        assert!(serde_json::from_value::<PrintRequest>(json!({"pdfData": [256]})).is_err());
        assert!(serde_json::from_value::<PrintRequest>(json!({"pdfData": ["x"]})).is_err());
        // null 与缺失等价。
        let empty: PrintRequest =
            serde_json::from_value(json!({"labelTempData": null})).expect("null 应可解析");
        assert_eq!(empty.label_temp_data, None);
    }

    #[test]
    fn should_ignore_unknown_and_skipped_fields_in_print_request() {
        let request: PrintRequest = serde_json::from_value(json!({
            "prtToolType": 4,
            "unknownField": {"a": 1},
            "tempDataByte": "c2tpcHBlZA==",
            "requestTimeZone": "UTC+08:00",
            "syncMode": false
        }))
        .expect("未知与派生字段应被忽略");
        assert_eq!(request.prt_tool_type, Some(4));
        assert_eq!(request.temp_data_byte, None);
        assert_eq!(request.request_time_zone, None);

        let derived = PrintRequest {
            temp_data_byte: Some(b"derived".to_vec()),
            request_time_zone: Some("UTC+08:00".to_owned()),
            ..PrintRequest::default()
        };
        let value = serde_json::to_value(&derived).expect("应可序列化");
        assert!(value.get("tempDataByte").is_none());
        assert!(value.get("requestTimeZone").is_none());
        assert!(value.get("syncMode").is_none());
    }

    #[test]
    fn should_determine_sync_mode_with_callback_priority() {
        let request = |callback: Option<&str>, mode: Option<&str>| PrintRequest {
            callback_url: callback.map(str::to_owned),
            print_mode: mode.map(str::to_owned),
            ..PrintRequest::default()
        };
        assert!(request(None, None).is_sync_mode());
        assert!(request(None, Some("sync")).is_sync_mode());
        assert!(request(None, Some(" async ")).is_sync_mode());
        // 空 callbackUrl 不算回调模式，printMode=async 仍为异步。
        assert!(request(Some(""), None).is_sync_mode());
        assert!(!request(Some(""), Some("async")).is_sync_mode());
        assert!(!request(None, Some("async")).is_sync_mode());
        assert!(!request(None, Some("ASYNC")).is_sync_mode());
        // 回调非空优先于 printMode（即使 printMode=sync）。
        assert!(!request(Some("http://127.0.0.1/cb"), Some("sync")).is_sync_mode());
        assert!(!request(Some("x"), None).is_sync_mode());
    }

    #[test]
    fn should_reject_template_over_ten_mib() {
        // 恰好 10 MiB 通过；超过 1 字节拒绝并返回系统错误与明确中文文案。
        {
            let request = PrintRequest {
                label_temp_data: Some(vec![b'x'; MAX_TEMPLATE_BYTES]),
                ..PrintRequest::default()
            };
            assert!(request.validate_ingress().is_ok());
        }
        let request = PrintRequest {
            label_temp_data: Some(vec![b'x'; MAX_TEMPLATE_BYTES + 1]),
            ..PrintRequest::default()
        };
        let error = request.validate_ingress().expect_err("超过 10 MiB 应拒绝");
        assert!(matches!(error, PrintError::System(_)));
        assert_eq!(error.code(), 5000);
        assert!(error.message().contains("模板数据超过大小上限"));
        assert!(error.message().contains("labelTempData"));

        // tempDataByte、jsonData、xmlData 均按解码后字节数检查。
        let temp = PrintRequest {
            temp_data_byte: Some(vec![b'x'; MAX_TEMPLATE_BYTES + 1]),
            ..PrintRequest::default()
        };
        assert!(
            temp.validate_ingress()
                .expect_err("tempDataByte 超限应拒绝")
                .message()
                .contains("tempDataByte")
        );
        let json_request = PrintRequest {
            json_data: Some(ContentValue::Text("a".repeat(MAX_TEMPLATE_BYTES + 1))),
            ..PrintRequest::default()
        };
        assert!(
            json_request
                .validate_ingress()
                .expect_err("jsonData 超限应拒绝")
                .message()
                .contains("jsonData")
        );
        let xml_request = PrintRequest {
            xml_data: Some(ContentValue::Text("a".repeat(MAX_TEMPLATE_BYTES + 1))),
            ..PrintRequest::default()
        };
        assert!(
            xml_request
                .validate_ingress()
                .expect_err("xmlData 超限应拒绝")
                .message()
                .contains("xmlData")
        );
    }

    /// 构造指定字节数的普通文本（含空格，避免被误判为 Base64 而改变解码后长度）。
    ///
    /// 形参 `bytes`：目标字节数（至少 1）。
    fn plain_text(bytes: usize) -> String {
        let mut text = "a".repeat(bytes - 1);
        text.push(' ');
        text
    }

    #[test]
    fn should_reject_content_over_fifty_mib() {
        // 恰好 50 MiB 通过；超过 1 字节拒绝并返回系统错误与明确中文文案。
        {
            let request = PrintRequest {
                text_data: Some(ContentValue::Text(plain_text(MAX_CONTENT_BYTES))),
                ..PrintRequest::default()
            };
            assert!(request.validate_ingress().is_ok());
        }
        {
            let request = PrintRequest {
                text_data: Some(ContentValue::Text(plain_text(MAX_CONTENT_BYTES + 1))),
                ..PrintRequest::default()
            };
            let error = request.validate_ingress().expect_err("超过 50 MiB 应拒绝");
            assert!(matches!(error, PrintError::System(_)));
            assert_eq!(error.code(), 5000);
            assert!(error.message().contains("内容数据超过大小上限"));
            assert!(error.message().contains("textData"));
        }

        // pdfData 按原始字节计；imageData 按解码字节计（字节形态直接取长度）。
        {
            let pdf = PrintRequest {
                pdf_data: Some(vec![0; MAX_CONTENT_BYTES + 1]),
                ..PrintRequest::default()
            };
            assert!(
                pdf.validate_ingress()
                    .expect_err("pdfData 超限应拒绝")
                    .message()
                    .contains("pdfData")
            );
        }
        {
            let image = PrintRequest {
                image_data: Some(ContentValue::Bytes(vec![0; MAX_CONTENT_BYTES + 1])),
                ..PrintRequest::default()
            };
            assert!(
                image
                    .validate_ingress()
                    .expect_err("imageData 超限应拒绝")
                    .message()
                    .contains("imageData")
            );
        }
        {
            let html = PrintRequest {
                html_data: Some(ContentValue::Text(plain_text(MAX_CONTENT_BYTES + 1))),
                ..PrintRequest::default()
            };
            assert!(
                html.validate_ingress()
                    .expect_err("htmlData 超限应拒绝")
                    .message()
                    .contains("htmlData")
            );
        }
        {
            let svg = PrintRequest {
                svg_data: Some(ContentValue::Text(plain_text(MAX_CONTENT_BYTES + 1))),
                ..PrintRequest::default()
            };
            assert!(
                svg.validate_ingress()
                    .expect_err("svgData 超限应拒绝")
                    .message()
                    .contains("svgData")
            );
        }
    }

    #[test]
    fn should_reject_oversized_file_inputs_by_metadata() {
        let dir = TempDir::new("ingress-files");
        let oversized = |name: &str| {
            let path = dir.path().join(name);
            let file = std::fs::File::create(&path).expect("创建文件应成功");
            file.set_len((MAX_TEMPLATE_BYTES + 1) as u64)
                .expect("设置文件大小应成功");
            path
        };

        // filePath 的模板类扩展名按模板上限拒绝。
        let template = oversized("big.json");
        let request = PrintRequest {
            file_path: Some(template.display().to_string()),
            ..PrintRequest::default()
        };
        let error = request.validate_ingress().expect_err("模板文件超限应拒绝");
        assert!(matches!(error, PrintError::System(_)));
        assert!(error.message().contains("模板数据超过大小上限"));
        assert!(error.message().contains("filePath"));

        // 内容类扩展名同尺寸不触发模板上限（50 MiB 内通过）。
        let content = oversized("big.pdf");
        let request = PrintRequest {
            file_path: Some(content.display().to_string()),
            ..PrintRequest::default()
        };
        assert!(request.validate_ingress().is_ok());

        // tempPath 是指令类模板文件，按模板上限拒绝。
        let temp = oversized("big.zpl");
        let request = PrintRequest {
            temp_path: Some(temp.display().to_string()),
            ..PrintRequest::default()
        };
        let error = request
            .validate_ingress()
            .expect_err("指令模板文件超限应拒绝");
        assert!(error.message().contains("模板数据超过大小上限"));
        assert!(error.message().contains("tempPath"));

        // 未知扩展名不做检查（由 Provider 报「不支持的文件类型」）；缺失文件保持源错误路径。
        let unknown = oversized("big.bin");
        let request = PrintRequest {
            file_path: Some(unknown.display().to_string()),
            ..PrintRequest::default()
        };
        assert!(request.validate_ingress().is_ok());
        let missing = PrintRequest {
            file_path: Some(dir.path().join("missing.json").display().to_string()),
            ..PrintRequest::default()
        };
        assert!(missing.validate_ingress().is_ok());
    }

    /// 构造含指定别名数量的 YAML 模板文本。
    ///
    /// 形参 `aliases`：别名记号总数。
    fn yaml_with_aliases(aliases: usize) -> String {
        format!(
            "base: &a item\naliasList: [{}]\n",
            std::iter::repeat_n("*a", aliases)
                .collect::<Vec<_>>()
                .join(", ")
        )
    }

    #[test]
    fn should_reject_yaml_templates_with_more_than_fifty_aliases() {
        // 恰好 50 个别名通过；51 个拒绝。
        let allowed = PrintRequest {
            template_format: Some("yaml".to_owned()),
            label_temp_data: Some(yaml_with_aliases(MAX_ALIASES).into_bytes()),
            ..PrintRequest::default()
        };
        assert!(allowed.validate_ingress().is_ok());

        let rejected = PrintRequest {
            template_format: Some("yaml".to_owned()),
            label_temp_data: Some(yaml_with_aliases(MAX_ALIASES + 1).into_bytes()),
            ..PrintRequest::default()
        };
        let error = rejected.validate_ingress().expect_err("51 个别名应拒绝");
        assert!(matches!(error, PrintError::System(_)));
        assert_eq!(error.code(), 5000);
        assert!(error.message().contains("YAML 模板别名数量超过上限"));
        assert!(error.message().contains("labelTempData"));

        // 未显式指定格式（或显式空白）时按 sniff 推断为 YAML 并拒绝。
        for template_format in [None, Some("   ".to_owned())] {
            let inferred = PrintRequest {
                template_format,
                label_temp_data: Some(yaml_with_aliases(MAX_ALIASES + 1).into_bytes()),
                ..PrintRequest::default()
            };
            assert!(
                inferred.validate_ingress().is_err(),
                "推断为 YAML 应检查别名"
            );
        }
        // 显式 json 不按 YAML 检查；JSON 模板中的 * 字符不会触发别名拒绝。
        let explicit_json = PrintRequest {
            template_format: Some("json".to_owned()),
            label_temp_data: Some(yaml_with_aliases(MAX_ALIASES + 1).into_bytes()),
            ..PrintRequest::default()
        };
        assert!(explicit_json.validate_ingress().is_ok());

        // jsonData/xmlData 候选同样参与检查（解码后文本以 YAML 形态开头时推断为 YAML）。
        let json_candidate = PrintRequest {
            json_data: Some(ContentValue::Text(yaml_with_aliases(MAX_ALIASES + 1))),
            ..PrintRequest::default()
        };
        let error = json_candidate
            .validate_ingress()
            .expect_err("jsonData 应检查别名");
        assert!(error.message().contains("jsonData"));
        let xml_candidate = PrintRequest {
            xml_data: Some(ContentValue::Text(yaml_with_aliases(MAX_ALIASES + 1))),
            ..PrintRequest::default()
        };
        assert!(xml_candidate.validate_ingress().is_err());

        // XML 模板（首字符 <）不按 YAML 检查，即使文本中含大量 * 记号。
        let xml_content = format!("<label>{}</label>", "*a ".repeat(MAX_ALIASES + 10));
        let xml_request = PrintRequest {
            label_temp_data: Some(xml_content.into_bytes()),
            ..PrintRequest::default()
        };
        assert!(xml_request.validate_ingress().is_ok());
    }
}
