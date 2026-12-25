//! 标签模板服务：查询、保存校验、规则集签名唯一、启用缓存与模板图落盘。
//!
//! 核心逻辑：读取委托 `OcrLabelTplRepo`；保存前对可空文本归一（零长度空串转 `None`，
//! 仅空格表达式原样保留，备注按 Java `trim` 归一），随后在单事务内依次完成编码唯一、
//! 规则目标字段非空且模板内唯一、关联供应商非空且模板内唯一、规则集签名全局唯一等
//! 校验，再写入主表并同步规则与关联供应商子表，提交后失效启用模板缓存。规则集签名
//! 由双主规则与按四元组字典序排序的规则集合构成，含禁用规则，`None` 与空串等价但
//! 不 trim，空规则且双主规则均为空时跳过校验。启用模板池以读写锁双重检查缓存。
//! 模板图按 `{root}/{code}/{uuid}{ext小写}` 落盘，路径仅做显式词法归一与根目录包含校验。

use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, RwLock};

use r2d2::PooledConnection;
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::Connection;

use crate::db::repo_ocr_label_sup::OcrLabelSupRepo;
use crate::db::repo_ocr_label_tpl::OcrLabelTplRepo;
use crate::db::{DbError, DbPool, classify_sqlite};
use crate::error::{AppError, BusinessCode};
use crate::hex::encode_lower;
use crate::javacompat::str::java_is_blank;
use crate::model::{
    OcrLabelTpl, OcrLabelTplListItem, OcrLabelTplRule, OcrLabelTplSup, normalize_empty_text,
    normalize_trimmed_text,
};
use crate::paging::{PageQuery, PageResult};
use crate::service::system_config::SystemConfigService;

/// 标签模板不存在（详情查询或更新目标缺失）的业务错误前缀。
const TEMPLATE_NOT_FOUND_PREFIX: &str = "标签模板不存在: id=";
/// 规则目标字段为空时的业务错误文案。
const RULE_TARGET_REQUIRED: &str = "规则目标字段不能为空";
/// 关联供应商为空时的业务错误文案。
const SUP_LINK_REQUIRED: &str = "关联供应商不能为空";
/// 模板编码为空时的业务错误文案。
const TEMPLATE_CODE_REQUIRED: &str = "模板编码不能为空,无法定位存储目录";
/// 模板图源文件不存在时的业务错误前缀。
const SOURCE_FILE_MISSING_PREFIX: &str = "源文件不存在: ";
/// 模板编码导致落盘目录逃逸存储根时的业务错误前缀。
const TEMPLATE_CODE_PATH_INVALID_PREFIX: &str = "模板编码包含非法路径字符: ";
/// 启用模板缓存读写锁中毒时的内部错误提示。
const CACHE_LOCK_POISONED: &str = "标签模板缓存锁已中毒";
/// 词法归一化路径时获取当前工作目录失败的内部错误前缀。
const CURRENT_DIR_FAILED: &str = "获取当前工作目录失败: ";

/// 标签模板服务，借连接池按需取得数据库连接并持有启用模板池缓存。
pub struct OcrLabelTplService {
    /// SQLCipher 连接池。
    pool: DbPool,
    /// 系统配置服务，提供模板图存储根目录。
    system_config: Arc<SystemConfigService>,
    /// 启用模板池缓存；`None` 表示尚未加载或已失效。
    enabled_cache: RwLock<Option<Arc<Vec<OcrLabelTpl>>>>,
}

impl OcrLabelTplService {
    /// 创建标签模板服务。
    ///
    /// 形参 `pool`：已迁移的 SQLCipher 连接池；
    /// 形参 `system_config`：提供 `label.template.storage.dir` 的系统配置服务。
    pub fn new(pool: DbPool, system_config: Arc<SystemConfigService>) -> Self {
        Self {
            pool,
            system_config,
            enabled_cache: RwLock::new(None),
        }
    }

    /// 分页查询标签模板并统计规则数与关联供应商数。
    ///
    /// 形参 `query`：分页、排序与筛选参数。
    pub fn page(&self, query: PageQuery) -> Result<PageResult<OcrLabelTplListItem>, AppError> {
        let conn = self.connection()?;
        Ok(OcrLabelTplRepo(&conn).page(&query)?)
    }

    /// 按主键加载模板详情（含规则与关联供应商）；不存在时报业务错误。
    ///
    /// 形参 `id`：模板主键。
    pub fn find_detail_by_id(&self, id: i64) -> Result<OcrLabelTpl, AppError> {
        let conn = self.connection()?;
        OcrLabelTplRepo(&conn)
            .find_detail_by_id(id)?
            .ok_or_else(|| {
                AppError::business(
                    BusinessCode::BusinessError,
                    format!("{TEMPLATE_NOT_FOUND_PREFIX}{id}"),
                )
            })
    }

    /// 按模板编码加载详情（含规则与关联供应商）；不存在时返回 `None`。
    ///
    /// 形参 `code`：模板编码（精确匹配）。
    pub fn find_detail_by_code(&self, code: &str) -> Result<Option<OcrLabelTpl>, AppError> {
        let conn = self.connection()?;
        Ok(OcrLabelTplRepo(&conn).find_detail_by_code(code)?)
    }

    /// 保存标签模板（新增或更新），返回含完整审计列与子表的持久化详情。
    ///
    /// 可空文本先归一；在单事务内完成编码唯一、规则与关联供应商校验、规则集签名
    /// 全局唯一校验，随后写入主表并同步子表，提交后失效启用模板缓存。编辑自身
    /// 同编码与同签名均放行；`id == 0` 表示新增。
    ///
    /// 形参 `template`：待保存的模板实体（含规则与关联供应商集合）；
    /// 形参 `actor`：当前操作人，写入创建/更新审计列。
    pub fn save(&self, template: &OcrLabelTpl, actor: &str) -> Result<OcrLabelTpl, AppError> {
        let mut entity = normalize_template(template);
        let mut conn = self.connection()?;
        let tx = conn.transaction().map_err(classify_sqlite)?;
        let saved_id = {
            let repo = OcrLabelTplRepo(&tx);
            if let Some(existing) = repo.find_by_code(&entity.code)?
                && existing.id != entity.id
            {
                return Err(duplicate_code_error(&entity.code));
            }
            validate_rules(&entity.rules)?;
            validate_sups(&tx, &entity.sups)?;
            // 签名基于归一后的模板，确保 None 与空串等价且规则顺序无关。
            let signature = rules_signature(&entity);
            if !signature.is_empty() {
                for other in repo.find_all_with_rules()? {
                    // 排除自身（编辑场景）；新增模板 id 为 0，不会命中既有正数主键。
                    if other.id == entity.id {
                        continue;
                    }
                    if signature == rules_signature(&other) {
                        return Err(duplicate_signature_error(&other.code));
                    }
                }
            }
            let saved_id = if entity.id == 0 {
                repo.insert(&entity, actor)?
            } else {
                if repo.find_by_id(entity.id)?.is_none() {
                    return Err(AppError::business(
                        BusinessCode::BusinessError,
                        format!("{TEMPLATE_NOT_FOUND_PREFIX}{}", entity.id),
                    ));
                }
                repo.update(&entity, actor)?;
                entity.id
            };
            // 回填反向引用后同步子表；校验已保证唯一键无重复。
            for rule in &mut entity.rules {
                rule.template_id = saved_id;
            }
            for link in &mut entity.sups {
                link.template_id = saved_id;
            }
            repo.sync_rules(saved_id, &entity.rules, actor)?;
            repo.sync_sups(saved_id, &entity.sups, actor)?;
            saved_id
        };
        tx.commit().map_err(classify_sqlite)?;
        self.invalidate_cache();
        self.find_detail_by_id(saved_id)
    }

    /// 批量删除模板；子表由外键级联删除，模板图文件保留不清除。
    ///
    /// 形参 `ids`：待删除的模板主键列表；空列表直接返回且不触碰缓存。
    pub fn delete(&self, ids: &[i64]) -> Result<(), AppError> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut conn = self.connection()?;
        let tx = conn.transaction().map_err(classify_sqlite)?;
        OcrLabelTplRepo(&tx).delete_by_ids(ids)?;
        tx.commit().map_err(classify_sqlite)?;
        self.invalidate_cache();
        Ok(())
    }

    /// 读取启用的模板池（含规则与关联供应商），命中缓存时零数据库 IO。
    ///
    /// 缓存缺失时加写锁二次检查后从数据库加载并按 `priority ASC, id ASC` 填充；
    /// 读写锁中毒时返回内部错误。
    pub fn find_enabled(&self) -> Result<Arc<Vec<OcrLabelTpl>>, AppError> {
        {
            let cache = self
                .enabled_cache
                .read()
                .map_err(|_| AppError::internal(CACHE_LOCK_POISONED))?;
            if let Some(cached) = cache.as_ref() {
                return Ok(Arc::clone(cached));
            }
        }
        let mut cache = self
            .enabled_cache
            .write()
            .map_err(|_| AppError::internal(CACHE_LOCK_POISONED))?;
        // 双重检查：等待写锁期间可能有其他线程已完成加载。
        if let Some(cached) = cache.as_ref() {
            return Ok(Arc::clone(cached));
        }
        let conn = self.connection()?;
        let loaded = Arc::new(OcrLabelTplRepo(&conn).find_enabled_with_rules_and_sups()?);
        *cache = Some(Arc::clone(&loaded));
        Ok(loaded)
    }

    /// 主动失效启用模板池缓存，下次 [`Self::find_enabled`] 重新从数据库加载。
    pub fn invalidate_cache(&self) {
        if let Ok(mut cache) = self.enabled_cache.write() {
            *cache = None;
        }
    }

    /// 将模板图复制到 `{root}/{template_code}/{uuid}{ext小写}` 并返回普通绝对路径。
    ///
    /// 编码经 `java_is_blank` 校验，源文件要求 `is_file()`；存储根与目标目录仅做
    /// 词法归一化，目标目录必须位于存储根内且不等于存储根，防止路径遍历；替换图
    /// 生成新文件名并保留旧文件。
    ///
    /// 形参 `template_code`：模板编码，用于构造存储子目录；
    /// 形参 `source_file`：用户在文件选择器中选定的源图路径。
    pub fn store_template_image(
        &self,
        template_code: &str,
        source_file: &Path,
    ) -> Result<String, AppError> {
        if java_is_blank(template_code) {
            return Err(AppError::business(
                BusinessCode::BusinessError,
                TEMPLATE_CODE_REQUIRED,
            ));
        }
        if !source_file.is_file() {
            return Err(AppError::business(
                BusinessCode::BusinessError,
                format!("{SOURCE_FILE_MISSING_PREFIX}{}", source_file.display()),
            ));
        }
        let storage_dir = self.system_config.get_label_template_storage_dir();
        let root_abs = lexical_absolute(Path::new(&storage_dir))?;
        let dir_abs = lexical_absolute(&root_abs.join(template_code))?;
        if !dir_abs.starts_with(&root_abs) || dir_abs == root_abs {
            return Err(AppError::business(
                BusinessCode::BusinessError,
                format!("{TEMPLATE_CODE_PATH_INVALID_PREFIX}{template_code}"),
            ));
        }
        let file_name = source_file
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        // 扩展名取最后一个点且要求点前后均非空，否则按无扩展名处理。
        let ext = match file_name.rfind('.') {
            Some(dot) if dot > 0 && dot < file_name.len() - 1 => file_name[dot..].to_lowercase(),
            _ => String::new(),
        };
        let target = dir_abs.join(format!("{}{ext}", new_uuid_v4()));
        fs::create_dir_all(&dir_abs).map_err(|error| {
            AppError::internal(format!(
                "创建模板图目录失败: {}: {error}",
                dir_abs.display()
            ))
        })?;
        fs::copy(source_file, &target).map_err(|error| {
            AppError::internal(format!(
                "保存模板图失败: {}: {error}",
                source_file.display()
            ))
        })?;
        Ok(target.to_string_lossy().into_owned())
    }

    /// 从连接池取得连接；池等待超时等故障收敛为内部错误。
    fn connection(&self) -> Result<PooledConnection<SqliteConnectionManager>, AppError> {
        self.pool
            .get()
            .map_err(|error| AppError::from(DbError::Pool(error.to_string())))
    }
}

/// 生成 RFC 4122 v4 随机 UUID 文本（8-4-4-4-12 小写十六进制）。
///
/// 输出形状与 Java `UUID.randomUUID().toString()` 一致：第 7 字节高 4 位固定为
/// 版本号 4，第 9 字节高 2 位固定为 RFC 4122 变体 `10`；其余位全部随机。
fn new_uuid_v4() -> String {
    let mut bytes = rand::random::<[u8; 16]>();
    // 版本位：第 7 字节高 4 位置为 0100（版本 4）。
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    // 变体位：第 9 字节高 2 位置为 10（RFC 4122 变体）。
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = encode_lower(&bytes);
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// 归一化模板及子表的可空文本字段。
///
/// 表达式、标识、特征与图片路径仅将零长度空串转为 `None`（不 trim）；各类备注
/// 先按 Java `trim` 语义裁剪再将空串转为 `None`。
///
/// 形参 `template`：待保存的原始模板。
fn normalize_template(template: &OcrLabelTpl) -> OcrLabelTpl {
    let mut normalized = template.clone();
    normalized.image_path = template
        .image_path
        .as_deref()
        .and_then(normalize_empty_text);
    normalized.ocr_match_rule = template
        .ocr_match_rule
        .as_deref()
        .and_then(normalize_empty_text);
    normalized.qrcode_match_rule = template
        .qrcode_match_rule
        .as_deref()
        .and_then(normalize_empty_text);
    normalized.remark = template.remark.as_deref().and_then(normalize_trimmed_text);
    for (rule, source) in normalized.rules.iter_mut().zip(template.rules.iter()) {
        rule.ocr_expression = source
            .ocr_expression
            .as_deref()
            .and_then(normalize_empty_text);
        rule.escape_expression = source
            .escape_expression
            .as_deref()
            .and_then(normalize_empty_text);
        rule.qrcode_expression = source
            .qrcode_expression
            .as_deref()
            .and_then(normalize_empty_text);
        rule.remark = source.remark.as_deref().and_then(normalize_trimmed_text);
    }
    for (link, source) in normalized.sups.iter_mut().zip(template.sups.iter()) {
        link.identifier = source.identifier.as_deref().and_then(normalize_empty_text);
        link.feature_rule = source
            .feature_rule
            .as_deref()
            .and_then(normalize_empty_text);
        link.remark = source.remark.as_deref().and_then(normalize_trimmed_text);
    }
    normalized
}

/// 校验规则目标字段非空（Java 空白语义）且模板内唯一。
///
/// 形参 `rules`：待保存的规则集合。
fn validate_rules(rules: &[OcrLabelTplRule]) -> Result<(), AppError> {
    let mut seen = HashSet::new();
    for rule in rules {
        if java_is_blank(&rule.target_field) {
            return Err(AppError::business(
                BusinessCode::BusinessError,
                RULE_TARGET_REQUIRED,
            ));
        }
        if !seen.insert(rule.target_field.as_str()) {
            return Err(AppError::business(
                BusinessCode::BusinessError,
                format!(
                    "模板下目标字段 \"{}\" 重复,同一模板内目标字段必须唯一",
                    rule.target_field
                ),
            ));
        }
    }
    Ok(())
}

/// 校验关联供应商非空且模板内不重复；重复时读取库中供应商名称用于错误文案。
///
/// 形参 `conn`：当前事务连接，用于读取供应商名称；
/// 形参 `links`：待保存的模板-供应商关联集合。
fn validate_sups(conn: &Connection, links: &[OcrLabelTplSup]) -> Result<(), AppError> {
    let mut seen = HashSet::new();
    for link in links {
        if link.sup.is_none() || link.sup_id == 0 {
            return Err(AppError::business(
                BusinessCode::BusinessError,
                SUP_LINK_REQUIRED,
            ));
        }
        if !seen.insert(link.sup_id) {
            let name = match OcrLabelSupRepo(conn).find_by_id(link.sup_id)? {
                Some(sup) => sup.name,
                None => link
                    .sup
                    .as_ref()
                    .map(|sup| sup.name.clone())
                    .unwrap_or_default(),
            };
            return Err(AppError::business(
                BusinessCode::BusinessError,
                format!("供应商\"{name}\"重复关联,同一模板下同一供应商只能关联一次"),
            ));
        }
    }
    Ok(())
}

/// 计算模板规则集签名：首元素为双主规则对，其后为按字典序排序的规则四元组。
///
/// `None` 归一为空串且不 trim；规则为空且双主规则均为空时返回空向量，
/// 调用方据此跳过全局唯一校验。
///
/// 形参 `template`：已完成可空文本归一的模板（含规则集合）。
fn rules_signature(template: &OcrLabelTpl) -> Vec<Vec<String>> {
    let ocr_master = template.ocr_match_rule.as_deref().unwrap_or_default();
    let qrcode_master = template.qrcode_match_rule.as_deref().unwrap_or_default();
    if template.rules.is_empty() && ocr_master.is_empty() && qrcode_master.is_empty() {
        return Vec::new();
    }
    let mut tuples: Vec<Vec<String>> = template
        .rules
        .iter()
        .map(|rule| {
            vec![
                rule.target_field.clone(),
                rule.ocr_expression.clone().unwrap_or_default(),
                rule.escape_expression.clone().unwrap_or_default(),
                rule.qrcode_expression.clone().unwrap_or_default(),
            ]
        })
        .collect();
    tuples.sort();
    let mut signature = Vec::with_capacity(tuples.len() + 1);
    signature.push(vec![ocr_master.to_owned(), qrcode_master.to_owned()]);
    signature.extend(tuples);
    signature
}

/// 构造模板编码重复的业务错误。
///
/// 形参 `code`：与既有模板冲突的模板编码。
fn duplicate_code_error(code: &str) -> AppError {
    AppError::business(
        BusinessCode::BusinessError,
        format!("模板编码 \"{code}\" 已存在"),
    )
}

/// 构造规则集签名重复的业务错误。
///
/// 形参 `existing_code`：签名相同的已有模板编码。
fn duplicate_signature_error(existing_code: &str) -> AppError {
    AppError::business(
        BusinessCode::BusinessError,
        format!(
            "规则集(主规则+规则提取配置)与已有模板「{existing_code}」完全重复,同一套主规则+识别提取规则在全局范围内必须唯一,请修改至少一条规则"
        ),
    )
}

/// 将路径按词法归一为绝对路径，不访问文件系统、不产生 `\\?\` 扩展前缀。
///
/// 相对路径先与当前工作目录拼接；逐组件处理盘符前缀、根、当前目录、上级目录与
/// 普通段，上级目录只回退到上一普通段而不越过根；不使用 `canonicalize`，避免
/// 解析符号链接及生成 Windows 扩展长度路径前缀。
///
/// 形参 `path`：待归一的相对或绝对路径。
fn lexical_absolute(path: &Path) -> Result<PathBuf, AppError> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        let cwd = std::env::current_dir()
            .map_err(|error| AppError::internal(format!("{CURRENT_DIR_FAILED}{error}")))?;
        cwd.join(path)
    };
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::Normal(part) => normalized.push(part),
            Component::ParentDir => {
                // 仅在末尾为普通目录段时回退，根与盘符前缀之上不再上溯。
                if matches!(
                    normalized.components().next_back(),
                    Some(Component::Normal(_))
                ) {
                    normalized.pop();
                }
            }
        }
    }
    Ok(normalized)
}

#[cfg(test)]
mod tests {
    use std::fmt::Debug;
    use std::fs;
    use std::path::Path;
    use std::sync::Arc;

    use crate::db::DbPool;
    use crate::error::{AppError, BusinessCode};
    use crate::model::{OcrLabelSup, OcrLabelTpl, OcrLabelTplRule, OcrLabelTplSup};
    use crate::paging::PageQuery;
    use crate::service::ocr_label_sup::OcrLabelSupService;
    use crate::service::system_config::SystemConfigService;
    use crate::service::test_support::{cleanup, setup_database};

    use super::{OcrLabelTplService, lexical_absolute, new_uuid_v4};

    /// 构造未持久化的标签模板，默认无主规则与子表。
    ///
    /// 形参 `code`：模板编码。
    fn template(code: &str) -> OcrLabelTpl {
        OcrLabelTpl {
            id: 0,
            code: code.to_owned(),
            name: format!("{code}-名称"),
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
            sups: Vec::new(),
        }
    }

    /// 构造未持久化的模板规则，默认表达式全空且启用。
    ///
    /// 形参 `target_field`：目标字段编码。
    fn rule(target_field: &str) -> OcrLabelTplRule {
        OcrLabelTplRule {
            id: 0,
            template_id: 0,
            target_field: target_field.to_owned(),
            ocr_expression: None,
            escape_expression: None,
            qrcode_expression: None,
            enabled: true,
            remark: None,
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        }
    }

    /// 构造未持久化的供应商实体。
    ///
    /// 形参 `code`：供应商编码；
    /// 形参 `name`：供应商名称。
    fn new_sup(code: &str, name: &str) -> OcrLabelSup {
        OcrLabelSup {
            id: 0,
            code: code.to_owned(),
            name: name.to_owned(),
            enabled: true,
            remark: None,
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        }
    }

    /// 构造关联到指定供应商的模板-供应商关联。
    ///
    /// 形参 `sup`：已持久化的供应商实体。
    fn sup_link(sup: &OcrLabelSup) -> OcrLabelTplSup {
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

    /// 创建带独立系统配置服务的模板服务。
    ///
    /// 形参 `pool`：测试连接池。
    fn setup_service(pool: &DbPool) -> OcrLabelTplService {
        let config = Arc::new(SystemConfigService::new(pool.clone()));
        OcrLabelTplService::new(pool.clone(), config)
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

    /// 判断文本是否为 RFC 4122 v4 小写 UUID 的 8-4-4-4-12 形式。
    ///
    /// 形参 `text`：待校验的 UUID 文本。
    fn is_uuid_v4(text: &str) -> bool {
        let parts: Vec<&str> = text.split('-').collect();
        let lengths: Vec<usize> = parts.iter().map(|part| part.len()).collect();
        lengths == [8, 4, 4, 4, 12]
            && parts[2].starts_with('4')
            && matches!(parts[3].as_bytes().first(), Some(b'8' | b'9' | b'a' | b'b'))
            // Java UUID 文本只含小写十六进制字符。
            && text
                .chars()
                .all(|ch| ch == '-' || ch.is_ascii_digit() || ('a'..='f').contains(&ch))
    }

    /// 统计指定表记录数。
    ///
    /// 形参 `pool`：测试连接池；
    /// 形参 `table`：测试内固定表名。
    fn table_count(pool: &DbPool, table: &str) -> i64 {
        let conn = pool.get().unwrap();
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap()
    }

    /// 统计指定模板的规则数。
    ///
    /// 形参 `pool`：测试连接池；
    /// 形参 `template_id`：模板主键。
    fn template_rule_count(pool: &DbPool, template_id: i64) -> i64 {
        let conn = pool.get().unwrap();
        conn.query_row(
            "SELECT COUNT(*) FROM ocr_label_tpl_rule WHERE template_id = ?1",
            [template_id],
            |row| row.get(0),
        )
        .unwrap()
    }

    /// 统计指定模板的关联供应商数。
    ///
    /// 形参 `pool`：测试连接池；
    /// 形参 `template_id`：模板主键。
    fn template_sup_count(pool: &DbPool, template_id: i64) -> i64 {
        let conn = pool.get().unwrap();
        conn.query_row(
            "SELECT COUNT(*) FROM ocr_label_tpl_sup WHERE template_id = ?1",
            [template_id],
            |row| row.get(0),
        )
        .unwrap()
    }

    #[test]
    fn should_create_template_with_rules_and_sups_and_invalidate_cache() {
        let (dir, pool) = setup_database();
        let service = setup_service(&pool);
        let sup = OcrLabelSupService::new(pool.clone())
            .save(&new_sup("SUP-1", "供应商一"), "alice")
            .unwrap();

        // 先调用一次让空缓存命中，验证保存后自动失效并加载新内容。
        assert!(service.find_enabled().unwrap().is_empty());

        let mut tpl = template("TPL-1");
        tpl.priority = 3;
        tpl.ocr_match_rule = Some("MAIN".to_owned());
        let mut qty_rule = rule("qty");
        qty_rule.ocr_expression = Some("qty-$1".to_owned());
        let mut lot_rule = rule("lotno");
        lot_rule.ocr_expression = Some("lot-$1".to_owned());
        tpl.rules = vec![qty_rule, lot_rule];
        let mut link = sup_link(&sup);
        link.identifier = Some("ID-1".to_owned());
        tpl.sups = vec![link];

        let saved = service.save(&tpl, "alice").unwrap();
        assert!(saved.id > 0);
        assert_eq!(saved.code, "TPL-1");
        assert_eq!(saved.name, "TPL-1-名称");
        assert_eq!(saved.priority, 3);
        assert!(saved.enabled);
        assert_eq!(saved.created_by, "alice");
        assert_eq!(saved.updated_by, "alice");
        assert!(!saved.created_at.is_empty());
        assert_eq!(saved.created_at, saved.updated_at);
        assert_eq!(saved.rules.len(), 2);
        assert_eq!(saved.rules[0].target_field, "qty");
        assert_eq!(saved.rules[1].target_field, "lotno");
        assert!(saved.rules[0].id < saved.rules[1].id);
        assert_eq!(saved.rules[0].template_id, saved.id);
        assert_eq!(saved.rules[1].template_id, saved.id);
        assert_eq!(saved.rules[0].created_by, "alice");
        assert_eq!(saved.rules[0].updated_by, "alice");
        assert_eq!(saved.sups.len(), 1);
        assert_eq!(saved.sups[0].template_id, saved.id);
        assert_eq!(saved.sups[0].sup_id, sup.id);
        assert_eq!(saved.sups[0].identifier.as_deref(), Some("ID-1"));
        assert_eq!(saved.sups[0].created_by, "alice");
        let attached = saved.sups[0].sup.as_ref().unwrap();
        assert_eq!(attached.id, sup.id);
        assert_eq!(attached.code, "SUP-1");
        assert_eq!(attached.name, "供应商一");

        let reloaded = service.find_detail_by_id(saved.id).unwrap();
        assert_eq!(reloaded, saved);
        assert_eq!(
            service.find_detail_by_code("TPL-1").unwrap(),
            Some(saved.clone())
        );

        let page = service.page(PageQuery::default()).unwrap();
        assert_eq!(page.total_elements, 1);
        assert_eq!(page.content.len(), 1);
        assert_eq!(page.content[0].tpl.id, saved.id);
        assert_eq!(page.content[0].rule_count, 2);
        assert_eq!(page.content[0].sup_count, 1);

        let enabled = service.find_enabled().unwrap();
        assert_eq!(enabled.len(), 1);
        assert_eq!(enabled[0].id, saved.id);
        assert_eq!(enabled[0].rules.len(), 2);
        assert_eq!(enabled[0].sups.len(), 1);
        assert_eq!(enabled[0].sups[0].sup.as_ref().unwrap().code, "SUP-1");

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_reject_duplicate_template_code_and_allow_edit_self() {
        let (dir, pool) = setup_database();
        let service = setup_service(&pool);

        let first = service.save(&template("TPL-1"), "alice").unwrap();
        let duplicate = service.save(&template("TPL-1"), "alice");
        assert_eq!(business_message(duplicate), "模板编码 \"TPL-1\" 已存在");
        assert_eq!(table_count(&pool, "ocr_label_tpl"), 1);

        let mut edited = first.clone();
        edited.name = "改名".to_owned();
        let saved = service.save(&edited, "bob").unwrap();
        assert_eq!(saved.id, first.id);
        assert_eq!(saved.name, "改名");
        assert_eq!(saved.created_by, "alice");
        assert_eq!(saved.updated_by, "bob");
        assert_eq!(saved.created_at, first.created_at);

        let second = service.save(&template("TPL-2"), "alice").unwrap();
        let mut conflict = second.clone();
        conflict.code = "TPL-1".to_owned();
        assert_eq!(
            business_message(service.save(&conflict, "bob")),
            "模板编码 \"TPL-1\" 已存在"
        );
        assert_eq!(service.find_detail_by_id(second.id).unwrap().code, "TPL-2");
        assert_eq!(table_count(&pool, "ocr_label_tpl"), 2);

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_validate_rule_target_fields() {
        let (dir, pool) = setup_database();
        let service = setup_service(&pool);

        let mut blank = template("TPL-1");
        blank.rules = vec![rule("")];
        assert_eq!(
            business_message(service.save(&blank, "alice")),
            "规则目标字段不能为空"
        );

        let mut full_width_blank = template("TPL-1");
        full_width_blank.rules = vec![rule(" \t\u{3000}")];
        assert_eq!(
            business_message(service.save(&full_width_blank, "alice")),
            "规则目标字段不能为空"
        );

        let mut duplicated = template("TPL-1");
        let mut first = rule("lotno");
        first.ocr_expression = Some("a".to_owned());
        let mut second = rule("lotno");
        second.ocr_expression = Some("b".to_owned());
        duplicated.rules = vec![first, second];
        assert_eq!(
            business_message(service.save(&duplicated, "alice")),
            "模板下目标字段 \"lotno\" 重复,同一模板内目标字段必须唯一"
        );
        assert_eq!(table_count(&pool, "ocr_label_tpl"), 0);

        // NBSP 不属 Java 空白，允许作为目标字段保存。
        let mut nbsp = template("TPL-2");
        nbsp.rules = vec![rule("\u{00A0}")];
        let saved = service.save(&nbsp, "alice").unwrap();
        assert_eq!(saved.rules[0].target_field, "\u{00A0}");

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_validate_sup_links() {
        let (dir, pool) = setup_database();
        let service = setup_service(&pool);
        let sup_service = OcrLabelSupService::new(pool.clone());
        let sup_a = sup_service
            .save(&new_sup("SUP-A", "供应商A"), "alice")
            .unwrap();
        let sup_b = sup_service
            .save(&new_sup("SUP-B", "供应商B"), "alice")
            .unwrap();

        let mut missing_sup = template("TPL-1");
        let mut link = sup_link(&sup_a);
        link.sup = None;
        missing_sup.sups = vec![link];
        assert_eq!(
            business_message(service.save(&missing_sup, "alice")),
            "关联供应商不能为空"
        );

        let mut zero_id = template("TPL-1");
        let mut link = sup_link(&sup_a);
        link.sup_id = 0;
        zero_id.sups = vec![link];
        assert_eq!(
            business_message(service.save(&zero_id, "alice")),
            "关联供应商不能为空"
        );

        let mut duplicated = template("TPL-1");
        let mut first = sup_link(&sup_a);
        first.identifier = Some("ID-1".to_owned());
        let mut second = sup_link(&sup_a);
        second.identifier = Some("ID-2".to_owned());
        duplicated.sups = vec![first, second];
        assert_eq!(
            business_message(service.save(&duplicated, "alice")),
            "供应商\"供应商A\"重复关联,同一模板下同一供应商只能关联一次"
        );
        assert_eq!(table_count(&pool, "ocr_label_tpl"), 0);

        // 重复文案中的名称以库中供应商名称为准。
        let mut stale_name = sup_link(&sup_b);
        stale_name.sup.as_mut().unwrap().name = "旧名称".to_owned();
        let mut duplicated_b = template("TPL-1");
        duplicated_b.sups = vec![stale_name.clone(), stale_name];
        assert_eq!(
            business_message(service.save(&duplicated_b, "alice")),
            "供应商\"供应商B\"重复关联,同一模板下同一供应商只能关联一次"
        );

        drop(sup_service);
        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_enforce_global_ruleset_signature_uniqueness() {
        let (dir, pool) = setup_database();
        let service = setup_service(&pool);

        let mut tpl_a = template("TPL-A");
        tpl_a.ocr_match_rule = Some("M".to_owned());
        tpl_a.qrcode_match_rule = Some("Q".to_owned());
        let mut rule_lot = rule("lotno");
        rule_lot.ocr_expression = Some("a".to_owned());
        let mut rule_qty = rule("qty");
        rule_qty.ocr_expression = Some("b".to_owned());
        tpl_a.rules = vec![rule_lot.clone(), rule_qty.clone()];
        let saved_a = service.save(&tpl_a, "alice").unwrap();

        let duplicate_message = "规则集(主规则+规则提取配置)与已有模板「TPL-A」完全重复,同一套主规则+识别提取规则在全局范围内必须唯一,请修改至少一条规则";

        // 规则顺序不同仍判重。
        let mut reversed = template("TPL-B");
        reversed.ocr_match_rule = Some("M".to_owned());
        reversed.qrcode_match_rule = Some("Q".to_owned());
        reversed.rules = vec![rule_qty.clone(), rule_lot.clone()];
        assert_eq!(
            business_message(service.save(&reversed, "alice")),
            duplicate_message
        );
        assert!(service.find_detail_by_code("TPL-B").unwrap().is_none());

        // None 与 Some("") 等价：空串表达式归一后与 None 签名一致。
        let mut empty_expr = template("TPL-B2");
        empty_expr.ocr_match_rule = Some("M".to_owned());
        empty_expr.qrcode_match_rule = Some("Q".to_owned());
        let mut lot_empty = rule("lotno");
        lot_empty.ocr_expression = Some("a".to_owned());
        lot_empty.escape_expression = Some(String::new());
        let mut qty_empty = rule("qty");
        qty_empty.ocr_expression = Some("b".to_owned());
        qty_empty.qrcode_expression = Some(String::new());
        empty_expr.rules = vec![lot_empty, qty_empty];
        assert_eq!(
            business_message(service.save(&empty_expr, "alice")),
            duplicate_message
        );

        // 禁用规则参与签名。
        let mut disabled = template("TPL-B3");
        disabled.ocr_match_rule = Some("M".to_owned());
        disabled.qrcode_match_rule = Some("Q".to_owned());
        let mut lot_enabled = rule("lotno");
        lot_enabled.ocr_expression = Some("a".to_owned());
        let mut qty_disabled = rule("qty");
        qty_disabled.ocr_expression = Some("b".to_owned());
        qty_disabled.enabled = false;
        disabled.rules = vec![lot_enabled, qty_disabled];
        assert_eq!(
            business_message(service.save(&disabled, "alice")),
            duplicate_message
        );
        assert_eq!(table_count(&pool, "ocr_label_tpl"), 1);

        // 主规则 None 与 Some("") 等价。
        let mut none_master = template("TPL-S1");
        let mut s1_rule = rule("sku_code");
        s1_rule.ocr_expression = Some("s".to_owned());
        none_master.rules = vec![s1_rule];
        service.save(&none_master, "alice").unwrap();
        let mut empty_master = template("TPL-S2");
        empty_master.ocr_match_rule = Some(String::new());
        empty_master.qrcode_match_rule = Some(String::new());
        let mut s2_rule = rule("sku_code");
        s2_rule.ocr_expression = Some("s".to_owned());
        empty_master.rules = vec![s2_rule];
        assert_eq!(
            business_message(service.save(&empty_master, "alice")),
            "规则集(主规则+规则提取配置)与已有模板「TPL-S1」完全重复,同一套主规则+识别提取规则在全局范围内必须唯一,请修改至少一条规则"
        );

        // 不 trim：Some(" a") 与 Some("a") 不等价。
        let mut leading_space = template("TPL-C");
        leading_space.ocr_match_rule = Some("M".to_owned());
        leading_space.qrcode_match_rule = Some("Q".to_owned());
        let mut lot_space = rule("lotno");
        lot_space.ocr_expression = Some(" a".to_owned());
        let mut qty_b = rule("qty");
        qty_b.ocr_expression = Some("b".to_owned());
        leading_space.rules = vec![lot_space, qty_b];
        let saved_c = service.save(&leading_space, "alice").unwrap();
        assert_eq!(saved_c.rules[0].ocr_expression.as_deref(), Some(" a"));

        // 仅空格表达式 Some(" ") 与 None 不等价。
        let mut space_expr = template("TPL-D");
        space_expr.ocr_match_rule = Some("M".to_owned());
        space_expr.qrcode_match_rule = Some("Q".to_owned());
        let mut lot_escape = rule("lotno");
        lot_escape.ocr_expression = Some("a".to_owned());
        lot_escape.escape_expression = Some(" ".to_owned());
        let mut qty_b2 = rule("qty");
        qty_b2.ocr_expression = Some("b".to_owned());
        space_expr.rules = vec![lot_escape, qty_b2];
        let saved_d = service.save(&space_expr, "alice").unwrap();
        assert_eq!(saved_d.rules[0].escape_expression.as_deref(), Some(" "));

        // 仅二维码主规则不同不判重。
        let mut different_qr = template("TPL-F");
        different_qr.ocr_match_rule = Some("M".to_owned());
        different_qr.qrcode_match_rule = Some("Q2".to_owned());
        let mut lot_a2 = rule("lotno");
        lot_a2.ocr_expression = Some("a".to_owned());
        let mut qty_b3 = rule("qty");
        qty_b3.ocr_expression = Some("b".to_owned());
        different_qr.rules = vec![lot_a2, qty_b3];
        assert!(service.save(&different_qr, "alice").is_ok());

        // 无规则且双主规则均为 None/空串时跳过签名检查，可重复保存。
        let none_one = service.save(&template("TPL-N1"), "alice").unwrap();
        let none_two = service.save(&template("TPL-N2"), "alice").unwrap();
        assert_ne!(none_one.id, none_two.id);
        let mut empty_masters = template("TPL-N3");
        empty_masters.ocr_match_rule = Some(String::new());
        empty_masters.qrcode_match_rule = Some(String::new());
        assert!(service.save(&empty_masters, "alice").is_ok());

        // 编辑自身不与自己判重。
        let mut renamed = saved_a.clone();
        renamed.name = "模板A改名".to_owned();
        let renamed_saved = service.save(&renamed, "bob").unwrap();
        assert_eq!(renamed_saved.name, "模板A改名");
        assert_eq!(renamed_saved.rules.len(), 2);

        // 改一条规则后可保存，且原签名空出可被新模板使用。
        let mut changed = renamed_saved.clone();
        changed.rules[1].ocr_expression = Some("c".to_owned());
        let changed_saved = service.save(&changed, "bob").unwrap();
        assert_eq!(
            changed_saved
                .rules
                .iter()
                .find(|item| item.target_field == "qty")
                .and_then(|item| item.ocr_expression.as_deref()),
            Some("c")
        );
        let mut reuse_original = tpl_a.clone();
        reuse_original.code = "TPL-A-NEW".to_owned();
        let reused = service.save(&reuse_original, "alice").unwrap();
        assert_ne!(reused.id, saved_a.id);

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_sync_children_on_update_and_delete_cascades() {
        let (dir, pool) = setup_database();
        let service = setup_service(&pool);
        let sup_service = OcrLabelSupService::new(pool.clone());
        let sup1 = sup_service
            .save(&new_sup("SUP-1", "供应商一"), "alice")
            .unwrap();
        let sup2 = sup_service
            .save(&new_sup("SUP-2", "供应商二"), "alice")
            .unwrap();
        let sup3 = sup_service
            .save(&new_sup("SUP-3", "供应商三"), "alice")
            .unwrap();

        let mut tpl = template("TPL-SYNC");
        let mut r_lot = rule("lotno");
        r_lot.ocr_expression = Some("e-lot".to_owned());
        r_lot.remark = Some("规则一".to_owned());
        let mut r_qty = rule("qty");
        r_qty.ocr_expression = Some("e-qty".to_owned());
        tpl.rules = vec![r_lot, r_qty];
        let mut l_sup1 = sup_link(&sup1);
        l_sup1.priority = Some(1);
        l_sup1.identifier = Some("ID1".to_owned());
        let mut l_sup2 = sup_link(&sup2);
        l_sup2.priority = Some(2);
        l_sup2.identifier = Some("ID2".to_owned());
        tpl.sups = vec![l_sup1, l_sup2];
        let created = service.save(&tpl, "alice").unwrap();
        assert_eq!(created.rules.len(), 2);
        assert_eq!(created.sups.len(), 2);
        let lot_rule = created.rules[0].clone();
        let qty_rule = created.rules[1].clone();
        let link_sup1 = created.sups[0].clone();
        let link_sup2 = created.sups[1].clone();
        assert_eq!(lot_rule.target_field, "lotno");
        assert_eq!(qty_rule.target_field, "qty");
        assert_eq!(link_sup1.sup_id, sup1.id);
        assert_eq!(link_sup2.sup_id, sup2.id);

        // 回填旧创建审计列，验证同步保留既有行主键与创建信息。
        {
            let conn = pool.get().unwrap();
            conn.execute(
                "UPDATE ocr_label_tpl_rule SET created_by = 'founder', \
                 created_at = '2020-01-01 00:00:00' WHERE id IN (?1, ?2)",
                [lot_rule.id, qty_rule.id],
            )
            .unwrap();
            conn.execute(
                "UPDATE ocr_label_tpl_sup SET created_by = 'founder', \
                 created_at = '2020-01-01 00:00:00' WHERE id IN (?1, ?2)",
                [link_sup1.id, link_sup2.id],
            )
            .unwrap();
        }

        // 修改 1 条规则、删除 1 条、新增 1 条（输入顺序打乱）。
        let mut updated = created.clone();
        let mut new_dc = rule("dc");
        new_dc.ocr_expression = Some("e-dc".to_owned());
        new_dc.enabled = false;
        let mut changed_lot = lot_rule.clone();
        changed_lot.ocr_expression = Some("e-lot-2".to_owned());
        changed_lot.escape_expression = Some("old=>new".to_owned());
        changed_lot.qrcode_expression = Some("qr-$1".to_owned());
        changed_lot.enabled = false;
        changed_lot.remark = Some("规则一改".to_owned());
        updated.rules = vec![new_dc, changed_lot];

        // 关联供应商：保留 sup2 并修改属性、删除 sup1、新增 sup3。
        let mut new_sup3 = sup_link(&sup3);
        new_sup3.priority = Some(9);
        new_sup3.identifier = Some("ID3".to_owned());
        new_sup3.feature_rule = Some("F3".to_owned());
        let mut changed_sup2 = link_sup2.clone();
        changed_sup2.priority = Some(7);
        changed_sup2.identifier = Some("ID2-new".to_owned());
        changed_sup2.feature_rule = Some("F2".to_owned());
        changed_sup2.remark = Some("关联二".to_owned());
        updated.sups = vec![new_sup3, changed_sup2];
        updated.name = "同步后模板".to_owned();

        let saved = service.save(&updated, "bob").unwrap();
        assert_eq!(saved.id, created.id);
        assert_eq!(saved.name, "同步后模板");
        assert_eq!(saved.created_by, "alice");
        assert_eq!(saved.updated_by, "bob");
        assert_eq!(saved.rules.len(), 2);
        // 保留的规则按原 id 排在前，新增规则 id 更大排在后。
        let kept_rule = &saved.rules[0];
        assert_eq!(kept_rule.id, lot_rule.id);
        assert_eq!(kept_rule.target_field, "lotno");
        assert_eq!(kept_rule.ocr_expression.as_deref(), Some("e-lot-2"));
        assert_eq!(kept_rule.escape_expression.as_deref(), Some("old=>new"));
        assert_eq!(kept_rule.qrcode_expression.as_deref(), Some("qr-$1"));
        assert!(!kept_rule.enabled);
        assert_eq!(kept_rule.remark.as_deref(), Some("规则一改"));
        assert_eq!(kept_rule.created_by, "founder");
        assert_eq!(kept_rule.created_at, "2020-01-01 00:00:00");
        assert_eq!(kept_rule.updated_by, "bob");
        assert_ne!(kept_rule.updated_at, "2020-01-01 00:00:00");
        assert_eq!(kept_rule.template_id, created.id);
        let added_rule = &saved.rules[1];
        assert!(added_rule.id > qty_rule.id);
        assert_eq!(added_rule.target_field, "dc");
        assert_eq!(added_rule.ocr_expression.as_deref(), Some("e-dc"));
        assert!(!added_rule.enabled);
        assert_eq!(added_rule.created_by, "bob");
        assert_eq!(added_rule.updated_by, "bob");
        assert_eq!(added_rule.template_id, created.id);
        assert!(!saved.rules.iter().any(|item| item.id == qty_rule.id));

        assert_eq!(saved.sups.len(), 2);
        let kept_link = &saved.sups[0];
        assert_eq!(kept_link.id, link_sup2.id);
        assert_eq!(kept_link.sup_id, sup2.id);
        assert_eq!(kept_link.priority, Some(7));
        assert_eq!(kept_link.identifier.as_deref(), Some("ID2-new"));
        assert_eq!(kept_link.feature_rule.as_deref(), Some("F2"));
        assert_eq!(kept_link.remark.as_deref(), Some("关联二"));
        assert_eq!(kept_link.created_by, "founder");
        assert_eq!(kept_link.created_at, "2020-01-01 00:00:00");
        assert_eq!(kept_link.updated_by, "bob");
        assert_ne!(kept_link.updated_at, "2020-01-01 00:00:00");
        assert_eq!(kept_link.template_id, created.id);
        assert_eq!(kept_link.sup.as_ref().unwrap().code, "SUP-2");
        let added_link = &saved.sups[1];
        assert!(added_link.id > link_sup2.id);
        assert_eq!(added_link.sup_id, sup3.id);
        assert_eq!(added_link.priority, Some(9));
        assert_eq!(added_link.identifier.as_deref(), Some("ID3"));
        assert_eq!(added_link.feature_rule.as_deref(), Some("F3"));
        assert_eq!(added_link.created_by, "bob");
        assert_eq!(added_link.template_id, created.id);
        assert_eq!(added_link.sup.as_ref().unwrap().code, "SUP-3");
        assert!(!saved.sups.iter().any(|item| item.id == link_sup1.id));
        assert!(!saved.sups.iter().any(|item| item.sup_id == sup1.id));

        // 删除模板后子表级联清空，供应商本体保留。
        service.delete(&[created.id]).unwrap();
        assert_eq!(
            business_message(service.find_detail_by_id(created.id)),
            format!("标签模板不存在: id={}", created.id)
        );
        assert_eq!(template_rule_count(&pool, created.id), 0);
        assert_eq!(template_sup_count(&pool, created.id), 0);
        assert_eq!(table_count(&pool, "ocr_label_sup"), 3);

        drop(sup_service);
        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_normalize_empty_text_and_preserve_whitespace() {
        let (dir, pool) = setup_database();
        let service = setup_service(&pool);
        let sup = OcrLabelSupService::new(pool.clone())
            .save(&new_sup("SUP-1", "供应商一"), "alice")
            .unwrap();

        let mut tpl = template("TPL-NORM");
        tpl.ocr_match_rule = Some(String::new());
        tpl.qrcode_match_rule = Some(" ".to_owned());
        tpl.remark = Some("  备注  ".to_owned());
        tpl.image_path = Some(String::new());
        let mut norm_rule = rule("lotno");
        norm_rule.ocr_expression = Some(String::new());
        norm_rule.escape_expression = Some(" ".to_owned());
        norm_rule.qrcode_expression = None;
        tpl.rules = vec![norm_rule];
        let mut link = sup_link(&sup);
        link.identifier = Some(String::new());
        link.feature_rule = Some(" ".to_owned());
        tpl.sups = vec![link];

        let saved = service.save(&tpl, "alice").unwrap();
        let reloaded = service.find_detail_by_id(saved.id).unwrap();
        for loaded in [&saved, &reloaded] {
            assert_eq!(loaded.ocr_match_rule, None);
            assert_eq!(loaded.qrcode_match_rule.as_deref(), Some(" "));
            assert_eq!(loaded.remark.as_deref(), Some("备注"));
            assert_eq!(loaded.image_path, None);
            assert_eq!(loaded.rules.len(), 1);
            assert_eq!(loaded.rules[0].ocr_expression, None);
            assert_eq!(loaded.rules[0].escape_expression.as_deref(), Some(" "));
            assert_eq!(loaded.rules[0].qrcode_expression, None);
            assert_eq!(loaded.sups.len(), 1);
            assert_eq!(loaded.sups[0].identifier, None);
            assert_eq!(loaded.sups[0].feature_rule.as_deref(), Some(" "));
        }
        // 复核落库原始值：空串已存为 SQL NULL，仅空格表达式原样保留。
        let conn = pool.get().unwrap();
        let stored: (
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT ocr_match_rule, qrcode_match_rule, remark, image_path \
                 FROM ocr_label_tpl WHERE id = ?1",
                [saved.id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            stored,
            (None, Some(" ".to_owned()), Some("备注".to_owned()), None)
        );
        drop(conn);

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_cache_enabled_templates_with_double_check_and_invalidate() {
        let (dir, pool) = setup_database();
        let service = setup_service(&pool);
        let sup_service = OcrLabelSupService::new(pool.clone());
        let sup1 = sup_service
            .save(&new_sup("SUP-1", "供应商一"), "alice")
            .unwrap();
        let sup2 = sup_service
            .save(&new_sup("SUP-2", "供应商二"), "alice")
            .unwrap();

        let mut tpl_a = template("TPL-A");
        tpl_a.priority = 2;
        let mut a_rule = rule("qty");
        a_rule.ocr_expression = Some("a".to_owned());
        a_rule.enabled = false;
        let mut a_rule2 = rule("lotno");
        a_rule2.ocr_expression = Some("a".to_owned());
        tpl_a.rules = vec![a_rule, a_rule2];
        tpl_a.sups = vec![sup_link(&sup1), sup_link(&sup2)];
        let saved_a = service.save(&tpl_a, "alice").unwrap();

        let mut tpl_b = template("TPL-B");
        tpl_b.priority = 1;
        let saved_b = service.save(&tpl_b, "alice").unwrap();

        let mut tpl_c = template("TPL-C");
        tpl_c.priority = 1;
        let saved_c = service.save(&tpl_c, "alice").unwrap();

        let mut tpl_d = template("TPL-D");
        tpl_d.priority = 0;
        tpl_d.enabled = false;
        let saved_d = service.save(&tpl_d, "alice").unwrap();

        let first = service.find_enabled().unwrap();
        let codes: Vec<&str> = first.iter().map(|tpl| tpl.code.as_str()).collect();
        // 仅启用模板；priority ASC，同优先级按 id ASC。
        assert_eq!(codes, ["TPL-B", "TPL-C", "TPL-A"]);
        let enabled_a = &first[2];
        assert_eq!(enabled_a.id, saved_a.id);
        assert_eq!(enabled_a.rules.len(), 2);
        assert!(!enabled_a.rules[0].enabled);
        assert!(enabled_a.rules[0].id < enabled_a.rules[1].id);
        assert_eq!(enabled_a.sups.len(), 2);
        assert!(enabled_a.sups[0].id < enabled_a.sups[1].id);
        assert_eq!(enabled_a.sups[0].sup.as_ref().unwrap().code, "SUP-1");
        assert_eq!(enabled_a.sups[1].sup.as_ref().unwrap().code, "SUP-2");

        // 直接改库不经过服务，第二次调用仍命中缓存。
        {
            let conn = pool.get().unwrap();
            conn.execute(
                "UPDATE ocr_label_tpl SET name = '直接改库', enabled = 0 WHERE id = ?1",
                [saved_a.id],
            )
            .unwrap();
        }
        let second = service.find_enabled().unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(second.len(), 3);
        assert_eq!(
            second.iter().find(|tpl| tpl.id == saved_a.id).unwrap().name,
            "TPL-A-名称"
        );

        // 主动失效后重新加载新数据（A 被禁用）。
        service.invalidate_cache();
        let third = service.find_enabled().unwrap();
        let codes: Vec<&str> = third.iter().map(|tpl| tpl.code.as_str()).collect();
        assert_eq!(codes, ["TPL-B", "TPL-C"]);
        assert!(!third.iter().any(|tpl| tpl.id == saved_a.id));
        assert!(Arc::ptr_eq(&third, &service.find_enabled().unwrap()));

        // save 自动失效：新增启用模板后立即可见。
        let mut tpl_e = template("TPL-E");
        tpl_e.priority = 0;
        let saved_e = service.save(&tpl_e, "alice").unwrap();
        let after_save = service.find_enabled().unwrap();
        let codes: Vec<&str> = after_save.iter().map(|tpl| tpl.code.as_str()).collect();
        assert_eq!(codes, ["TPL-E", "TPL-B", "TPL-C"]);
        assert_eq!(after_save[0].id, saved_e.id);

        // delete 空 ids 无操作且不改变缓存。
        service.delete(&[]).unwrap();
        assert!(Arc::ptr_eq(&after_save, &service.find_enabled().unwrap()));
        assert_eq!(table_count(&pool, "ocr_label_tpl"), 5);

        // delete 自动失效：删除后模板从启用池消失。
        service.delete(&[saved_e.id, saved_a.id]).unwrap();
        let after_delete = service.find_enabled().unwrap();
        let codes: Vec<&str> = after_delete.iter().map(|tpl| tpl.code.as_str()).collect();
        assert_eq!(codes, ["TPL-B", "TPL-C"]);
        assert_eq!(table_count(&pool, "ocr_label_tpl"), 3);
        assert_eq!(
            service.find_detail_by_code("TPL-C").unwrap().unwrap().id,
            saved_c.id
        );
        assert!(!service.find_detail_by_id(saved_d.id).unwrap().enabled);
        assert_eq!(
            service.find_detail_by_id(saved_b.id).unwrap().id,
            saved_b.id
        );

        drop(sup_service);
        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_find_detail_by_id_and_code() {
        let (dir, pool) = setup_database();
        let service = setup_service(&pool);

        assert_eq!(
            business_message(service.find_detail_by_id(99)),
            "标签模板不存在: id=99"
        );
        assert!(service.find_detail_by_code("missing").unwrap().is_none());

        let mut tpl = template("TPL-1");
        tpl.ocr_match_rule = Some("MAIN".to_owned());
        tpl.rules = vec![rule("lotno")];
        let saved = service.save(&tpl, "alice").unwrap();
        let by_id = service.find_detail_by_id(saved.id).unwrap();
        let by_code = service.find_detail_by_code("TPL-1").unwrap().unwrap();
        assert_eq!(by_id, saved);
        assert_eq!(by_code, saved);
        assert_eq!(by_code.rules.len(), 1);
        assert_eq!(by_code.rules[0].template_id, saved.id);

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_generate_uuid_v4_text() {
        let text = new_uuid_v4();
        let parts: Vec<&str> = text.split('-').collect();
        assert_eq!(
            parts.iter().map(|p| p.len()).collect::<Vec<_>>(),
            vec![8, 4, 4, 4, 12]
        );
        assert_eq!(&parts[2][0..1], "4");
        assert!(matches!(&parts[3][0..1], "8" | "9" | "a" | "b"));
        assert!(text.chars().all(|c| c == '-' || c.is_ascii_hexdigit()));
    }

    #[test]
    fn should_generate_distinct_uuid_v4_text() {
        assert_ne!(new_uuid_v4(), new_uuid_v4());
    }

    #[test]
    fn should_store_template_image_under_code_dir_with_lowercase_ext() {
        let (dir, pool) = setup_database();
        let config = Arc::new(SystemConfigService::new(pool.clone()));
        let root = dir.join("storage-root");
        config
            .set("label.template.storage.dir", &root.to_string_lossy())
            .unwrap();
        let service = OcrLabelTplService::new(pool.clone(), config);

        let source_dir = dir.join("sources");
        fs::create_dir_all(&source_dir).unwrap();
        let source = source_dir.join("A.PNG");
        fs::write(&source, b"png-bytes").unwrap();

        let stored = service.store_template_image("TPL-001", &source).unwrap();
        let stored_path = Path::new(&stored);
        assert!(stored_path.is_absolute());
        assert!(!stored.starts_with(r"\\?\"));
        assert!(stored_path.is_file());
        assert_eq!(fs::read(stored_path).unwrap(), b"png-bytes");
        assert_eq!(stored_path.parent().unwrap(), root.join("TPL-001"));
        assert_eq!(
            stored_path.extension().and_then(|ext| ext.to_str()),
            Some("png")
        );
        let stem = stored_path.file_stem().unwrap().to_str().unwrap();
        assert!(is_uuid_v4(stem));
        assert_eq!(
            stored_path.file_name().unwrap().to_str().unwrap(),
            format!("{stem}.png")
        );

        // 替换图生成新文件名并保留旧文件。
        let second_source = source_dir.join("B.JPG");
        fs::write(&second_source, b"jpg-bytes").unwrap();
        let replaced = service
            .store_template_image("TPL-001", &second_source)
            .unwrap();
        let replaced_path = Path::new(&replaced);
        assert_ne!(replaced, stored);
        assert!(replaced_path.is_absolute());
        assert!(!replaced.starts_with(r"\\?\"));
        assert_eq!(replaced_path.parent().unwrap(), root.join("TPL-001"));
        assert_eq!(
            replaced_path.extension().and_then(|ext| ext.to_str()),
            Some("jpg")
        );
        assert!(replaced_path.is_file());
        assert!(stored_path.is_file());
        assert_eq!(fs::read(stored_path).unwrap(), b"png-bytes");
        assert_eq!(fs::read(replaced_path).unwrap(), b"jpg-bytes");
        let replaced_stem = replaced_path.file_stem().unwrap().to_str().unwrap();
        assert!(is_uuid_v4(replaced_stem));
        assert_ne!(replaced_stem, stem);

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_store_template_image_without_ext_and_trailing_dot() {
        let (dir, pool) = setup_database();
        let config = Arc::new(SystemConfigService::new(pool.clone()));
        let root = dir.join("storage-root");
        config
            .set("label.template.storage.dir", &root.to_string_lossy())
            .unwrap();
        let service = OcrLabelTplService::new(pool.clone(), config);
        let source_dir = dir.join("sources");
        fs::create_dir_all(&source_dir).unwrap();

        let noext = source_dir.join("noext");
        fs::write(&noext, b"noext").unwrap();
        let trailing_dot = source_dir.join("name.");
        fs::write(&trailing_dot, b"dot").unwrap();

        for (code, source) in [("TPL-002", &noext), ("TPL-003", &trailing_dot)] {
            let stored = service.store_template_image(code, source).unwrap();
            let stored_path = Path::new(&stored);
            assert!(stored_path.is_absolute());
            assert!(!stored.starts_with(r"\\?\"));
            assert!(stored_path.is_file());
            assert_eq!(stored_path.parent().unwrap(), root.join(code));
            assert!(stored_path.extension().is_none());
            let name = stored_path.file_name().unwrap().to_str().unwrap();
            assert!(!name.contains('.'));
            assert!(is_uuid_v4(name));
        }

        // 相对路径经词法归一为绝对路径且不产生扩展长度前缀。
        let relative = lexical_absolute(Path::new("./data/label-templates")).unwrap();
        assert!(relative.is_absolute());
        assert!(!relative.to_string_lossy().starts_with(r"\\?\"));
        assert!(relative.ends_with(Path::new("data").join("label-templates")));
        assert_eq!(
            lexical_absolute(&root.join("..").join("storage-root")).unwrap(),
            root
        );

        drop(service);
        drop(pool);
        cleanup(&dir);
    }

    #[test]
    fn should_reject_invalid_template_image_inputs() {
        let (dir, pool) = setup_database();
        let config = Arc::new(SystemConfigService::new(pool.clone()));
        let root = dir.join("storage-root");
        config
            .set("label.template.storage.dir", &root.to_string_lossy())
            .unwrap();
        let service = OcrLabelTplService::new(pool.clone(), config);
        let sources = dir.join("sources");
        fs::create_dir_all(&sources).unwrap();
        let source = sources.join("A.PNG");
        fs::write(&source, b"data").unwrap();

        for code in ["", " ", "\t\u{3000}"] {
            assert_eq!(
                business_message(service.store_template_image(code, &source)),
                "模板编码不能为空,无法定位存储目录"
            );
        }

        let missing_source = sources.join("missing.png");
        assert_eq!(
            business_message(service.store_template_image("TPL-001", &missing_source)),
            format!("源文件不存在: {}", missing_source.display())
        );
        // 目录不是文件，同样按源文件不存在拒绝。
        assert_eq!(
            business_message(service.store_template_image("TPL-001", &sources)),
            format!("源文件不存在: {}", sources.display())
        );

        for code in ["../evil", ".", ".."] {
            assert_eq!(
                business_message(service.store_template_image(code, &source)),
                format!("模板编码包含非法路径字符: {code}")
            );
        }
        #[cfg(windows)]
        for code in ["..\\evil", r"C:\evil"] {
            assert_eq!(
                business_message(service.store_template_image(code, &source)),
                format!("模板编码包含非法路径字符: {code}")
            );
        }

        let outside =
            std::env::temp_dir().join(format!("ol-tpl-evil-{}-outside", std::process::id()));
        let outside_code = outside.to_string_lossy().into_owned();
        assert_eq!(
            business_message(service.store_template_image(&outside_code, &source)),
            format!("模板编码包含非法路径字符: {outside_code}")
        );

        // 任何被拒绝的请求都不应创建存储根或根外目录。
        assert!(!root.exists());
        assert!(!dir.join("evil").exists());
        assert!(!outside.exists());

        drop(service);
        drop(pool);
        cleanup(&dir);
    }
}
