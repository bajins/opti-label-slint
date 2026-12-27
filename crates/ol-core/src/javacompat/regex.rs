//! Java 兼容正则层：基于 PCRE2（8-bit UTF 模式、不启用 UCP）封装查找与替换。
//!
//! 核心逻辑：`JavaRegex` 编译并执行 PCRE2 正则，匹配结果以 `JavaMatch` 暴露
//! Java `Matcher` 风格的访问接口（组 0 为整段匹配）；`MatchSnapshot` 把一次匹配的
//! 分组文本整体拷贝出来，供需要跨表达式复用捕获组的纯函数使用；`java_replace_all`
//! 按 Java `Matcher.appendReplacement` 规则解析替换串并做全局替换；`replace_group_refs`
//! 实现一次性分组引用扫描，等价于 token 正则 `\$\$|\$(?:(\d+)|([A-Za-z][A-Za-z0-9]*))`。
//! 设计意图：不启用 UCP 以保持 `\d \w \s \b` 为 ASCII 语义，且不加
//! `PCRE2_DOLLAR_ENDONLY` 以使 `$` 可匹配末尾换行之前，与 Java 默认行为对齐。
//!
//! 行终止符：编译前统一在模式最前拼上 `(*ANY)` newline 约定，使 `.`、`$` 与
//! MULTILINE 锚点按 Java 的终止符集合（`\n`、`\r\n`、`\r`、U+0085、U+2028、U+2029）
//! 识别行边界。PCRE2 ANY 与 Java 的唯一残差是 VT/FF：PCRE2 也把它们视为终止符，
//! 因此 `.` 不匹配 VT/FF 而 `$` 可匹配末尾 VT/FF 之前；该残差按已知差异登记。

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use pcre2::bytes::{CaptureLocations, Regex as PcreRegex, RegexBuilder};

/// 进程级正则编译缓存容量上限：规则模板与表达式反复编译时避免重复付出编译成本。
pub const PATTERN_CACHE_MAX_SIZE: usize = 16384;

/// 正则编译失败错误，携带 PCRE2 给出的错误描述。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegexCompileError(pub String);

impl fmt::Display for RegexCompileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "正则表达式无效：{}", self.0)
    }
}

impl std::error::Error for RegexCompileError {}

/// Java `replaceAll` 替换串解析错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JavaReplaceError {
    /// 引用了不存在的分组名称或编号（编号分支携带读取到的数字串）。
    UnknownGroup(String),
    /// 替换串以孤立的反斜杠结尾。
    TrailingEscape,
    /// `$` 后没有合法的分组引用形式（含 `${name` 未闭合、末尾孤立 `$`、`$$`、
    /// `$` 后接字母等非法分组引用）。
    BadDollar,
}

impl fmt::Display for JavaReplaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownGroup(name) => write!(f, "替换串引用了不存在的分组：{name}"),
            Self::TrailingEscape => write!(f, "替换串以孤立的反斜杠结尾"),
            Self::BadDollar => write!(f, "替换串包含非法的分组引用"),
        }
    }
}

impl std::error::Error for JavaReplaceError {}

/// 进程级正则编译缓存：以模式字符串为键保存已编译正则，按最近使用顺序淘汰。
///
/// 缓存只作用于 [`JavaRegex::compile`] 的默认编译参数（UTF 模式、不启用 UCP）；
/// 值中的 `PcreRegex` 以内部 `Arc` 共享，克隆代价低，命中时直接返回克隆。
struct PatternCache {
    /// 缓存容量上限；达到上限后淘汰最久未使用的模式。
    capacity: usize,
    /// 模式到已编译正则的映射。
    entries: HashMap<String, JavaRegex>,
    /// LRU 顺序：队首为最久未使用，队尾为最近使用；与 `entries` 的键集合保持一致。
    lru: VecDeque<String>,
}

impl PatternCache {
    /// 创建指定容量的空缓存。
    ///
    /// 形参 `capacity`：最多保留的模式数量。
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: HashMap::new(),
            lru: VecDeque::new(),
        }
    }

    /// 按模式取出已编译正则；命中时把该模式移到队尾标记为最近使用。
    ///
    /// 形参 `pattern`：正则模式字符串。
    fn get(&mut self, pattern: &str) -> Option<JavaRegex> {
        let regex = self.entries.get(pattern).cloned()?;
        self.lru.retain(|key| key != pattern);
        self.lru.push_back(pattern.to_owned());
        Some(regex)
    }

    /// 写入一条编译结果；已存在同模式时先移除旧 LRU 记录，满容量时淘汰队首。
    ///
    /// 形参 `pattern`：正则模式字符串；
    /// 形参 `regex`：该模式对应的已编译正则。
    fn insert(&mut self, pattern: &str, regex: &JavaRegex) {
        if self.capacity == 0 {
            return;
        }
        self.lru.retain(|key| key != pattern);
        while self.entries.len() >= self.capacity {
            let Some(oldest) = self.lru.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
        self.entries.insert(pattern.to_owned(), regex.clone());
        self.lru.push_back(pattern.to_owned());
    }
}

/// 进程级正则编译缓存单例，容量为 [`PATTERN_CACHE_MAX_SIZE`]。
static PATTERN_CACHE: LazyLock<Mutex<PatternCache>> =
    LazyLock::new(|| Mutex::new(PatternCache::new(PATTERN_CACHE_MAX_SIZE)));

/// 加锁并吞掉中毒错误：缓存不维护跨线程不变式，毒化后仍可继续服务。
fn lock_pattern_cache() -> MutexGuard<'static, PatternCache> {
    PATTERN_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 不经缓存地编译正则（缓存未命中与测试专用）。
///
/// 编译前把 `(*ANY)` 行终止符约定拼到模式最前：Java 的 `.`、`$` 与 MULTILINE 锚点
/// 以 `\n`、`\r\n`、`\r`、U+0085、U+2028、U+2029 为终止符，PCRE2 ANY 覆盖同一集合，
/// 但额外把 VT/FF 当作终止符，与 Java 的残差仅限这两个字符。
///
/// 形参 `pattern`：PCRE2 语法的正则表达式字符串（原始模式，不含终止符前缀）。
fn compile_uncached(pattern: &str) -> Result<JavaRegex, RegexCompileError> {
    // `(*ANY)` 必须位于模式最前，且与后续的 `(?i)` 等内联选项互不影响。
    let prefixed = format!("(*ANY){pattern}");
    let inner = RegexBuilder::new()
        .utf(true)
        .build(&prefixed)
        .map_err(|err| RegexCompileError(err.to_string()))?;
    let mut named_groups = HashMap::new();
    for (idx, name) in inner.capture_names().iter().enumerate() {
        if let Some(name) = name {
            named_groups.insert(name.clone(), idx);
        }
    }
    Ok(JavaRegex {
        inner,
        named_groups: Arc::new(named_groups),
    })
}

/// 测试专用：判断指定模式当前是否已写入进程级缓存。
///
/// 形参 `pattern`：正则模式字符串。
#[cfg(test)]
fn cached_pattern_count(pattern: &str) -> bool {
    lock_pattern_cache().entries.contains_key(pattern)
}

/// 一次匹配的捕获组文本快照，供跨表达式复用分组引用。
///
/// `full` 为组 0（整段匹配），`groups[i]` 对应编号 `i + 1` 的捕获组；
/// `named_groups` 只收录正则中出现的命名组，未参与匹配时值为 `None`。
#[derive(Debug, Clone, PartialEq)]
pub struct MatchSnapshot {
    /// 整段匹配文本（组 0）。
    pub full: String,
    /// 编号 1..=group_count 的捕获组文本，未参与匹配为 `None`。
    pub groups: Vec<Option<String>>,
    /// 命名捕获组文本，未参与匹配为 `None`。
    pub named_groups: BTreeMap<String, Option<String>>,
}

impl MatchSnapshot {
    /// 按编号取捕获组文本：编号 0 为整段匹配；越界或未参与匹配时返回 `None`。
    ///
    /// 形参 `idx`：捕获组编号。
    pub fn group(&self, idx: usize) -> Option<&str> {
        if idx == 0 {
            return Some(self.full.as_str());
        }
        self.groups.get(idx - 1).and_then(Option::as_deref)
    }

    /// 按名称取捕获组文本：未知名称或未参与匹配时返回 `None`。
    ///
    /// 形参 `name`：分组名称。
    pub fn group_named(&self, name: &str) -> Option<&str> {
        self.named_groups.get(name).and_then(Option::as_deref)
    }

    /// 返回整段匹配文本（等价于组 0）。
    pub fn full(&self) -> &str {
        &self.full
    }
}

/// 已编译的 Java 兼容正则。
#[derive(Debug, Clone)]
pub struct JavaRegex {
    inner: PcreRegex,
    /// 命名分组名称到捕获组编号的映射（编号 0 为整段匹配）。
    named_groups: Arc<HashMap<String, usize>>,
}

impl JavaRegex {
    /// 编译正则表达式：先查进程级缓存，未命中才真正编译并写回缓存。
    ///
    /// 开启 UTF 模式但不启用 UCP，使字符类保持 ASCII 语义；编译前统一加 `(*ANY)`
    /// 行终止符约定，使 `.`、`$` 与 MULTILINE 锚点按 Java 终止符集合工作，并保持
    /// `$` 可匹配末尾终止符之前。缓存键始终是原始模式（不含前缀），避免同一模式
    /// 因前缀重复缓存；非法正则不写入缓存；缓存锁中毒时按内部状态恢复，不 panic。
    ///
    /// 形参 `pattern`：PCRE2 语法的正则表达式字符串（原始模式）。
    pub fn compile(pattern: &str) -> Result<Self, RegexCompileError> {
        if let Some(regex) = lock_pattern_cache().get(pattern) {
            return Ok(regex);
        }
        // 编译可能耗时，不持有缓存锁，避免阻塞其他模式的查询与编译。
        let regex = compile_uncached(pattern)?;
        lock_pattern_cache().insert(pattern, &regex);
        Ok(regex)
    }

    /// 判断正则是否在文本任意位置命中（匹配过程中的引擎错误按未命中处理）。
    ///
    /// 形参 `text`：待搜索的文本。
    pub fn is_match(&self, text: &str) -> bool {
        self.inner.is_match(text.as_bytes()).unwrap_or(false)
    }

    /// 返回文本中最靠左的首个匹配（匹配或引擎错误时返回 `None`）。
    ///
    /// 形参 `text`：待搜索的文本，其生命周期决定返回的 [`JavaMatch`] 的生命周期。
    pub fn find<'t>(&self, text: &'t str) -> Option<JavaMatch<'t>> {
        let mut locs = self.inner.capture_locations();
        match self.inner.captures_read(&mut locs, text.as_bytes()) {
            Ok(Some(_)) => Some(JavaMatch::from_locations(text, locs, &self.named_groups)),
            // 未命中或引擎报错（如超出匹配限制）均按未命中处理。
            _ => None,
        }
    }

    /// 返回文本中最靠左的首个匹配快照（与 [`Self::find`] 同语义，匹配或引擎错误时返回 `None`）。
    ///
    /// 形参 `text`：待搜索的文本。
    pub fn find_snapshot(&self, text: &str) -> Option<MatchSnapshot> {
        let mut locs = self.inner.capture_locations();
        match self.inner.captures_read(&mut locs, text.as_bytes()) {
            Ok(Some(_)) => {
                let group_text = |idx: usize| {
                    locs.get(idx)
                        .and_then(|(start, end)| text.get(start..end))
                        .map(str::to_owned)
                };
                let group_count = locs.len().saturating_sub(1);
                let groups = (1..=group_count).map(group_text).collect();
                // 命名组按名称排序输出，保证快照比较与序列化稳定。
                let named_groups = self
                    .named_groups
                    .iter()
                    .map(|(name, &idx)| (name.clone(), group_text(idx)))
                    .collect();
                Some(MatchSnapshot {
                    full: group_text(0).unwrap_or_default(),
                    groups,
                    named_groups,
                })
            }
            // 未命中或引擎报错（如超出匹配限制）均按未命中处理。
            _ => None,
        }
    }

    /// 返回捕获组数量（不含组 0），对齐 Java `Matcher.groupCount()`。
    pub fn capture_count(&self) -> usize {
        self.inner.capture_names().len().saturating_sub(1)
    }

    /// 返回全部命名捕获组名称，按字典序升序排列以保证输出稳定。
    pub fn named_group_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.named_groups.keys().cloned().collect();
        names.sort();
        names
    }

    /// 返回按下标排列的捕获组名称列表（下标 0 为整段匹配恒为 `None`）。
    ///
    /// 未命名捕获组对应位置为 `None`；命名组按组号原位返回，供工作台把数字引用
    /// token（`$n`）映射回命名组身份，对齐 Java `RegexGroups.enumerate` 的组号语义。
    pub fn capture_names(&self) -> Vec<Option<String>> {
        let mut names = vec![None; self.inner.capture_names().len()];
        for (name, &index) in self.named_groups.iter() {
            if let Some(slot) = names.get_mut(index) {
                *slot = Some(name.clone());
            }
        }
        names
    }

    /// 返回正则编译错误描述：合法返回 `None`，非法返回 PCRE2 错误描述。
    ///
    /// 形参 `pattern`：待检测的正则表达式字符串。
    pub fn compile_error_description(pattern: &str) -> Option<String> {
        Self::compile(pattern).err().map(|err| err.0)
    }
}

/// 单次匹配的只读视图，持有文本引用与各捕获组的位置信息。
pub struct JavaMatch<'t> {
    text: &'t str,
    locs: CaptureLocations,
    named_groups: Arc<HashMap<String, usize>>,
}

impl<'t> JavaMatch<'t> {
    /// 由捕获位置表构造匹配视图。
    ///
    /// 形参 `text`：被匹配的完整文本；
    /// 形参 `locs`：本次匹配填充的捕获位置表；
    /// 形参 `named_groups`：正则的命名分组映射。
    fn from_locations(
        text: &'t str,
        locs: CaptureLocations,
        named_groups: &Arc<HashMap<String, usize>>,
    ) -> Self {
        Self {
            text,
            locs,
            named_groups: Arc::clone(named_groups),
        }
    }

    /// 返回捕获组数量（不含组 0），对齐 Java `Matcher.groupCount()`。
    pub fn group_count(&self) -> usize {
        self.locs.len().saturating_sub(1)
    }

    /// 按编号取捕获组文本：编号 0 为整段匹配；越界或未参与匹配时返回 `None`。
    ///
    /// 形参 `idx`：捕获组编号。
    pub fn group(&self, idx: usize) -> Option<&'t str> {
        let (start, end) = self.locs.get(idx)?;
        self.text.get(start..end)
    }

    /// 按名称取捕获组文本：未知名称或未参与匹配时返回 `None`。
    ///
    /// 形参 `name`：分组名称。
    pub fn group_named(&self, name: &str) -> Option<&'t str> {
        let idx = *self.named_groups.get(name)?;
        self.group(idx)
    }

    /// 按编号取捕获组的 UTF-16 码元区间（对齐 Java `Matcher.start/end`）：编号 0 为整段
    /// 匹配；越界或未参与匹配时返回 `None`。PCRE2 返回 UTF-8 字节偏移，此处换算为
    /// UTF-16 码元下标，含非 BMP 字符时与 Java 口径一致。
    ///
    /// 形参 `idx`：捕获组编号（0 为整段匹配）。
    pub fn group_span(&self, idx: usize) -> Option<(usize, usize)> {
        let (start, end) = self.locs.get(idx)?;
        Some((utf16_offset(self.text, start), utf16_offset(self.text, end)))
    }

    /// 按名称取捕获组的 UTF-16 码元区间：未知名称或未参与匹配时返回 `None`。
    ///
    /// 形参 `name`：分组名称。
    pub fn group_named_span(&self, name: &str) -> Option<(usize, usize)> {
        let idx = *self.named_groups.get(name)?;
        self.group_span(idx)
    }

    /// 返回整段匹配文本（等价于组 0）。
    pub fn full(&self) -> &'t str {
        self.group(0).unwrap_or("")
    }

    /// 将分组名称解析为捕获组编号，未知名称返回 `None`。
    ///
    /// 形参 `name`：分组名称。
    fn named_group_index(&self, name: &str) -> Option<usize> {
        self.named_groups.get(name).copied()
    }
}

impl fmt::Debug for JavaMatch<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JavaMatch")
            .field("full", &self.full())
            .field("group_count", &self.group_count())
            .finish()
    }
}

/// 把 UTF-8 字节偏移换算为 UTF-16 码元下标（Java `Matcher.start/end` 口径）。
///
/// 形参 `text`：被匹配的完整文本；
/// 形参 `byte_index`：PCRE2 返回的字节偏移（必落在字符边界）。
fn utf16_offset(text: &str, byte_index: usize) -> usize {
    text.get(..byte_index)
        .map_or(0, |prefix| prefix.encode_utf16().count())
}

/// 按 Java `String.replaceAll` 语义做全局替换。
///
/// 对每个非重叠匹配调用 Java `appendReplacement` 规则解析替换串；零宽匹配后
/// 前进一个码点以避免死循环，同时保留被跳过的输入字符。若正则从未命中，
/// 即使替换串非法也返回原文。
///
/// 替换串规则与 Java `Matcher.appendReplacement` 一致：`\` 转义下一字符
/// （`\$` 是输出字面 `$` 的唯一方式）；`$` 后接数字为编号分组引用（按最长合法
/// 前缀取组号，组 0 为整段匹配）；`${name}` 是唯一合法的命名分组语法；
/// `$$`、`$name` 等其他 `$` 形式均视为非法分组引用并返回 [`JavaReplaceError::BadDollar`]。
///
/// 形参 `re`：已编译的正则；
/// 形参 `text`：待替换的原始文本；
/// 形参 `replacement`：Java 风格的替换串（`$n`、`${name}`、`\` 转义）。
pub fn java_replace_all(
    re: &JavaRegex,
    text: &str,
    replacement: &str,
) -> Result<String, JavaReplaceError> {
    let bytes = text.as_bytes();
    let mut locs = re.inner.capture_locations();
    let mut out = String::new();
    // `last_end` 为上一次匹配结束位置（原文输出截止点），`search_start` 为下次搜索起点。
    let mut last_end = 0usize;
    let mut search_start = 0usize;

    loop {
        if search_start > bytes.len() {
            break;
        }
        let Ok(Some(matched)) = re.inner.captures_read_at(&mut locs, bytes, search_start) else {
            break;
        };
        let m_start = matched.start();
        let m_end = matched.end();

        // 补齐两次匹配之间的原文。
        out.push_str(text.get(last_end..m_start).unwrap_or(""));
        // pcre2 的 `CaptureLocations::clone` 只分配空表而不复制偏移，因此这里
        // 直接移交所有权，用完再取回以复用同一份匹配数据。
        let m = JavaMatch::from_locations(text, locs, &re.named_groups);
        append_replacement(&mut out, &m, replacement)?;
        locs = m.locs;
        last_end = m_end;

        if m_start == m_end {
            // 零宽匹配：按 Java 规则前进一个码点再继续搜索，末尾无码点则结束。
            match text.get(m_end..).and_then(|rest| rest.chars().next()) {
                Some(ch) => search_start = m_end + ch.len_utf8(),
                None => break,
            }
        } else {
            search_start = m_end;
        }
    }

    out.push_str(text.get(last_end..).unwrap_or(""));
    Ok(out)
}

/// 解析一个匹配对应的替换串并追加到输出缓冲。
///
/// 形参 `out`：结果输出缓冲；
/// 形参 `m`：当前匹配，用于取出分组文本并判断分组编号是否合法；
/// 形参 `replacement`：Java 风格替换串。
fn append_replacement(
    out: &mut String,
    m: &JavaMatch<'_>,
    replacement: &str,
) -> Result<(), JavaReplaceError> {
    let group_count = m.group_count();
    let mut pos = 0usize;
    while pos < replacement.len() {
        let rest = &replacement[pos..];
        let Some(ch) = rest.chars().next() else {
            break;
        };
        match ch {
            // 反斜杠转义：下一字符按字面输出，末尾孤立反斜杠报错。
            '\\' => {
                let after = &rest[1..];
                let Some(escaped) = after.chars().next() else {
                    return Err(JavaReplaceError::TrailingEscape);
                };
                out.push(escaped);
                pos += 1 + escaped.len_utf8();
            }
            '$' => {
                let after = &rest[1..];
                let Some(next) = after.chars().next() else {
                    return Err(JavaReplaceError::BadDollar);
                };
                match next {
                    // `${name}` 是唯一合法的命名分组语法。
                    '{' => {
                        let inner = &after[1..];
                        let Some(close) = inner.find('}') else {
                            return Err(JavaReplaceError::BadDollar);
                        };
                        let name = &inner[..close];
                        let Some(idx) = m.named_group_index(name) else {
                            return Err(JavaReplaceError::UnknownGroup(name.to_string()));
                        };
                        out.push_str(m.group(idx).unwrap_or(""));
                        pos += close + 3;
                    }
                    // `$` 后接数字：贪心读取数字串，取数值不超过分组总数的
                    // 最长前缀作为组号，剩余数字按字面输出。
                    c if c.is_ascii_digit() => {
                        let run_len = after.bytes().take_while(u8::is_ascii_digit).count();
                        let digits = &after[..run_len];
                        let mut best: Option<(usize, usize)> = None;
                        let mut value = 0usize;
                        for (i, b) in digits.bytes().enumerate() {
                            let Some(next) = value
                                .checked_mul(10)
                                .and_then(|v| v.checked_add(usize::from(b - b'0')))
                            else {
                                break;
                            };
                            if next > group_count {
                                break;
                            }
                            value = next;
                            best = Some((i + 1, value));
                        }
                        let Some((prefix_len, idx)) = best else {
                            return Err(JavaReplaceError::UnknownGroup(digits.to_string()));
                        };
                        out.push_str(m.group(idx).unwrap_or(""));
                        pos += 1 + prefix_len;
                    }
                    // `$$`、`$name` 等其余 `$` 形式均为非法分组引用。
                    _ => return Err(JavaReplaceError::BadDollar),
                }
            }
            // 普通字符直接复制。
            _ => {
                out.push(ch);
                pos += ch.len_utf8();
            }
        }
    }
    Ok(())
}

/// 按分组引用语法一次性展开表达式（不二次扫描）。
///
/// 等价于 token 正则 `\$\$|\$(?:(\d+)|([A-Za-z][A-Za-z0-9]*))`：
/// `$$` 输出字面 `$`；`$n` 解析失败、超出分组数量或未参与匹配时输出空串；
/// `$name` 未知或未参与匹配时输出空串；其余字符原样复制（含未被 token 匹配的孤立 `$`）。
///
/// 形参 `expr`：含分组引用的表达式；
/// 形参 `m`：当前匹配，用于按编号或名称读取分组文本。
pub fn replace_group_refs(expr: &str, m: &JavaMatch<'_>) -> String {
    let bytes = expr.as_bytes();
    let mut out = String::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let rest = &expr[i..];
        let Some(ch) = rest.chars().next() else {
            break;
        };
        if ch != '$' {
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        let after = &rest[1..];
        match after.as_bytes().first() {
            // `$$` → 字面 `$`。
            Some(b'$') => {
                out.push('$');
                i += 2;
            }
            // `$n`：解析失败、越界或分组未参与 → 空串。
            Some(byte) if byte.is_ascii_digit() => {
                let len = after.bytes().take_while(u8::is_ascii_digit).count();
                let digits = &after[..len];
                if let Some(g) = digits
                    .parse::<usize>()
                    .ok()
                    .filter(|&n| n <= m.group_count())
                    .and_then(|n| m.group(n))
                {
                    out.push_str(g);
                }
                i += 1 + len;
            }
            // `$name`：名称未知或分组未参与 → 空串。
            Some(byte) if byte.is_ascii_alphabetic() => {
                let len = after.bytes().take_while(u8::is_ascii_alphanumeric).count();
                let name = &after[..len];
                if let Some(g) = m.group_named(name) {
                    out.push_str(g);
                }
                i += 1 + len;
            }
            // 未构成 token 的 `$` 原样复制。
            _ => {
                out.push('$');
                i += 1;
            }
        }
    }
    out
}

/// 按分组引用语法一次性展开表达式（作用于匹配快照，不二次扫描）。
///
/// token 语义与 [`replace_group_refs`] 完全一致：`$$` 输出字面 `$`；`$n` 解析失败、
/// 超出分组数量或未参与匹配时输出空串；`$name` 未知或未参与匹配时输出空串；
/// 其余字符原样复制（含未被 token 匹配的孤立 `$`）。
///
/// 形参 `expr`：含分组引用的表达式；
/// 形参 `snapshot`：匹配快照，用于按编号或名称读取分组文本。
pub fn replace_group_refs_snapshot(expr: &str, snapshot: &MatchSnapshot) -> String {
    let bytes = expr.as_bytes();
    let mut out = String::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let rest = &expr[i..];
        let Some(ch) = rest.chars().next() else {
            break;
        };
        if ch != '$' {
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        let after = &rest[1..];
        match after.as_bytes().first() {
            // `$$` → 字面 `$`。
            Some(b'$') => {
                out.push('$');
                i += 2;
            }
            // `$n`：解析失败、越界或分组未参与 → 空串。
            Some(byte) if byte.is_ascii_digit() => {
                let len = after.bytes().take_while(u8::is_ascii_digit).count();
                let digits = &after[..len];
                let group_count = snapshot.groups.len();
                if let Some(g) = digits
                    .parse::<usize>()
                    .ok()
                    .filter(|&n| n <= group_count)
                    .and_then(|n| snapshot.group(n))
                {
                    out.push_str(g);
                }
                i += 1 + len;
            }
            // `$name`：名称未知或分组未参与 → 空串。
            Some(byte) if byte.is_ascii_alphabetic() => {
                let len = after.bytes().take_while(u8::is_ascii_alphanumeric).count();
                let name = &after[..len];
                if let Some(g) = snapshot.group_named(name) {
                    out.push_str(g);
                }
                i += 1 + len;
            }
            // 未构成 token 的 `$` 原样复制。
            _ => {
                out.push('$');
                i += 1;
            }
        }
    }
    out
}

/// 判断正则表达式是否可编译通过。
///
/// 形参 `pattern`：待校验的正则表达式字符串。
pub fn is_valid_pattern(pattern: &str) -> bool {
    JavaRegex::compile(pattern).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_evict_least_recently_used_pattern_from_cache() {
        let mut cache = PatternCache::new(2);
        // 模式用独立字面量，避免与进程级缓存中的业务正则在语义上相互影响。
        cache.insert("lru-a", &compile_uncached("lru-a").expect("模式 a 可编译"));
        cache.insert("lru-b", &compile_uncached("lru-b").expect("模式 b 可编译"));
        assert!(cache.get("lru-a").is_some(), "a 应命中并刷新为最近使用");
        cache.insert("lru-c", &compile_uncached("lru-c").expect("模式 c 可编译"));

        assert!(cache.get("lru-a").is_some(), "最近使用的 a 应保留");
        assert!(cache.get("lru-b").is_none(), "最久未使用的 b 应被淘汰");
        assert!(cache.get("lru-c").is_some(), "新写入的 c 应命中");
        assert_eq!(cache.entries.len(), 2, "缓存条目数不应超过容量");
    }

    #[test]
    fn should_reuse_cached_compiled_java_regex() {
        // 唯一模式名避免与并行测试的缓存条目互相干扰。
        let pattern = "CACHE-UNIQUE-PATTERN-ALPHA";
        let first = JavaRegex::compile(pattern).expect("首次编译成功");
        let second = JavaRegex::compile(pattern).expect("第二次编译成功");
        assert!(first.is_match("CACHE-UNIQUE-PATTERN-ALPHA"));
        assert!(second.is_match("CACHE-UNIQUE-PATTERN-ALPHA"));
        assert!(cached_pattern_count(pattern), "成功编译的正则应写入缓存");

        let invalid = "CACHE-UNIQUE-INVALID-(";
        assert!(JavaRegex::compile(invalid).is_err());
        assert!(JavaRegex::compile(invalid).is_err());
        assert!(!cached_pattern_count(invalid), "非法正则不得写入缓存");
        assert_eq!(PATTERN_CACHE_MAX_SIZE, 16384);
    }

    #[test]
    fn should_support_lookahead_named_groups() {
        let zero_width = JavaRegex::compile(r"(?=(?<code>\d{4}))").expect("pattern compiles");
        let m = zero_width.find("AB1234CD").expect("match exists");
        assert_eq!(m.full(), "");
        assert_eq!(m.group_named("code"), Some("1234"));

        let consuming = JavaRegex::compile(r"(?=(?<code>\d{4}))\w+").expect("pattern compiles");
        let m = consuming.find("AB1234CD").expect("match exists");
        assert_eq!(m.full(), "1234CD");
        assert_eq!(m.group_named("code"), Some("1234"));
    }

    #[test]
    fn should_expose_group_spans_in_utf16_offsets() {
        // Java Matcher.start/end 返回 UTF-16 码元下标；含非 BMP 字符时不得用字节偏移。
        let re = JavaRegex::compile(r"(?<dyn0>.*?)X(?<dyn1>.+)").expect("pattern compiles");
        let m = re.find("😀aXb😀").expect("match exists");
        assert_eq!(m.group_span(0), Some((0, 7)), "整段匹配按 UTF-16 码元");
        assert_eq!(m.group_named_span("dyn0"), Some((0, 3)));
        assert_eq!(m.group_named_span("dyn1"), Some((4, 7)));
        assert_eq!(m.group_span(9), None, "越界编号无区间");
        assert_eq!(m.group_named_span("missing"), None, "未知组名无区间");

        // 未参与匹配的可选组与未参与匹配的命名组均返回 None。
        let optional = JavaRegex::compile(r"(?<a>x)?(?<b>y)").expect("pattern compiles");
        let m = optional.find("y").expect("match exists");
        assert_eq!(m.group_named_span("a"), None);
        assert_eq!(m.group_named_span("b"), Some((0, 1)));
    }

    #[test]
    fn should_keep_ascii_character_classes() {
        let re = JavaRegex::compile(r"^\d+$").expect("pattern compiles");
        assert!(!re.is_match("١٢٣"));
        assert!(!re.is_match("１２３"));
        assert!(re.is_match("123"));
    }

    #[test]
    fn should_match_dollar_before_trailing_newline() {
        let re = JavaRegex::compile("abc$").expect("pattern compiles");
        assert!(re.is_match("abc\n"));
    }

    #[test]
    fn should_match_java_line_terminators_for_dot_and_dollar() {
        let dot = JavaRegex::compile("a.b").unwrap();
        for text in [
            "a\rb",
            "a\r\nb",
            "a\u{85}b",
            "a\u{2028}b",
            "a\u{2029}b",
            "a\nb",
        ] {
            assert!(!dot.is_match(text), "Java 点号不应匹配行终止符: {text:?}");
        }

        let dollar = JavaRegex::compile("a$").unwrap();
        for text in ["a\r", "a\r\n", "a\u{85}", "a\u{2028}", "a\u{2029}", "a\n"] {
            assert!(dollar.is_match(text), "Java $ 应匹配末尾终止符前: {text:?}");
        }
    }

    #[test]
    fn should_replace_with_java_group_syntax() {
        let re = JavaRegex::compile(r"(\d+)-(\d+)").expect("pattern compiles");
        assert_eq!(
            java_replace_all(&re, "12-34", "$2/$1"),
            Ok("34/12".to_string())
        );

        let one = JavaRegex::compile(r"(\d+)").expect("pattern compiles");
        assert_eq!(java_replace_all(&one, "12", "$1x"), Ok("12x".to_string()));
        assert_eq!(java_replace_all(&one, "12", "$12"), Ok("122".to_string()));
        assert_eq!(java_replace_all(&one, "12", r"\$1"), Ok("$1".to_string()));

        let named = JavaRegex::compile(r"(?<a>X)(Y)").expect("pattern compiles");
        assert_eq!(java_replace_all(&named, "XY", "${a}"), Ok("X".to_string()));
        assert_eq!(
            java_replace_all(&named, "XY", "$a"),
            Err(JavaReplaceError::BadDollar)
        );
    }

    #[test]
    fn should_error_on_unknown_group_in_replace() {
        let one = JavaRegex::compile(r"(\d+)").expect("pattern compiles");
        assert!(matches!(
            java_replace_all(&one, "12", "$9"),
            Err(JavaReplaceError::UnknownGroup(_))
        ));
        assert!(matches!(
            java_replace_all(&one, "12", "${nope}"),
            Err(JavaReplaceError::UnknownGroup(_))
        ));
        assert_eq!(
            java_replace_all(&one, "12", "\\"),
            Err(JavaReplaceError::TrailingEscape)
        );
    }

    #[test]
    fn should_replace_group_refs_like_regex_groups() {
        let re = JavaRegex::compile(r"(?<a>X)(Y)").expect("pattern compiles");
        let m = re.find("XY").expect("match exists");
        assert_eq!(replace_group_refs("$a-$2-$$-$9-$zz", &m), "X-Y-$--");
    }

    #[test]
    fn should_report_invalid_patterns() {
        assert!(!is_valid_pattern("("));
        assert!(JavaRegex::compile("(").is_err());
    }

    #[test]
    fn should_expose_group_metadata_like_java_matcher() {
        let re = JavaRegex::compile(r"(\d+)-(\d+)").expect("pattern compiles");
        let m = re.find("12-34").expect("match exists");
        assert_eq!(m.group_count(), 2);
        assert_eq!(m.group(0), Some("12-34"));
        assert_eq!(m.group(1), Some("12"));
        assert_eq!(m.group(2), Some("34"));
        assert_eq!(m.group(3), None);

        let none = JavaRegex::compile(r"\d+").expect("pattern compiles");
        let m = none.find("12").expect("match exists");
        assert_eq!(m.group_count(), 0);
        assert_eq!(m.group_named("missing"), None);

        // 未参与匹配的分组返回 None；替换时按空串处理。
        let alt = JavaRegex::compile(r"(a)|(b)").expect("pattern compiles");
        let m = alt.find("b").expect("match exists");
        assert_eq!(m.group(1), None);
        assert_eq!(m.group(2), Some("b"));
        assert_eq!(java_replace_all(&alt, "b", "$1$2$0"), Ok("bb".to_string()));
    }

    #[test]
    fn should_replace_zero_width_matches_without_looping() {
        let empty = JavaRegex::compile("").expect("pattern compiles");
        assert_eq!(java_replace_all(&empty, "ab", "-"), Ok("-a-b-".to_string()));

        // 末尾零宽匹配同样只替换一次并保留原文本。
        let end = JavaRegex::compile(r"a*").expect("pattern compiles");
        assert_eq!(java_replace_all(&end, "b", "X"), Ok("XbX".to_string()));
    }

    #[test]
    fn should_only_anchor_at_true_string_start_during_global_replace() {
        let re = JavaRegex::compile("^a").expect("pattern compiles");
        assert_eq!(java_replace_all(&re, "aa", "X"), Ok("Xa".to_string()));

        let re = JavaRegex::compile("a$").expect("pattern compiles");
        assert_eq!(java_replace_all(&re, "aa", "X"), Ok("aX".to_string()));
    }

    #[test]
    fn should_handle_dollar_zero_and_multi_byte_text() {
        let re = JavaRegex::compile(r"\d+").expect("pattern compiles");
        assert_eq!(
            java_replace_all(&re, "a12b③4", "[$0]"),
            Ok("a[12]b③[4]".to_string())
        );
    }

    #[test]
    fn should_report_malformed_replacement() {
        let re = JavaRegex::compile(r"\d+").expect("pattern compiles");
        assert_eq!(
            java_replace_all(&re, "12", "$$"),
            Err(JavaReplaceError::BadDollar)
        );
        assert_eq!(
            java_replace_all(&re, "12", "$"),
            Err(JavaReplaceError::BadDollar)
        );
        assert_eq!(
            java_replace_all(&re, "12", "${abc"),
            Err(JavaReplaceError::BadDollar)
        );
        assert_eq!(
            java_replace_all(&re, "12", "$ "),
            Err(JavaReplaceError::BadDollar)
        );
    }

    #[test]
    fn should_leave_text_untouched_when_pattern_never_matches() {
        let re = JavaRegex::compile(r"\d+").expect("pattern compiles");
        assert_eq!(java_replace_all(&re, "abc", "$9"), Ok("abc".to_string()));
        let lit = JavaRegex::compile("a").expect("pattern compiles");
        let m = lit.find("abc").expect("match exists");
        assert_eq!(replace_group_refs("copied $ x", &m), "copied $ x");
    }

    #[test]
    fn should_snapshot_groups_named_groups_and_replace_refs() {
        let re = JavaRegex::compile(r"(?<a>X)(Y)?(\d+)").expect("pattern compiles");
        let snapshot = re.find_snapshot("X12").expect("match exists");
        assert_eq!(snapshot.full, "X12");
        assert_eq!(snapshot.full(), "X12");
        assert_eq!(
            snapshot.groups,
            vec![Some("X".to_string()), None, Some("12".to_string())]
        );
        assert_eq!(
            snapshot.named_groups,
            BTreeMap::from([("a".to_string(), Some("X".to_string()))])
        );
        assert_eq!(snapshot.group(0), Some("X12"));
        assert_eq!(snapshot.group(1), Some("X"));
        assert_eq!(snapshot.group(2), None);
        assert_eq!(snapshot.group(4), None);
        assert_eq!(snapshot.group_named("a"), Some("X"));
        assert_eq!(snapshot.group_named("missing"), None);

        // 命名组只收录正则中出现的名称；未参与匹配为 None。
        let alt = JavaRegex::compile(r"(?<a>X)|(?<b>Y)").expect("pattern compiles");
        let snapshot = alt.find_snapshot("Y").expect("match exists");
        assert_eq!(snapshot.full, "Y");
        assert_eq!(snapshot.group_named("a"), None);
        assert_eq!(snapshot.group_named("b"), Some("Y"));
        assert_eq!(
            snapshot.named_groups,
            BTreeMap::from([
                ("a".to_string(), None),
                ("b".to_string(), Some("Y".to_string())),
            ])
        );

        // 与 find 一致：未命中不产快照；零宽匹配的 full 为空串。
        assert_eq!(re.find_snapshot("abc"), None);
        let zero = JavaRegex::compile(r"(?=(?<code>\d{4}))").expect("pattern compiles");
        let snapshot = zero.find_snapshot("AB1234").expect("match exists");
        assert_eq!(snapshot.full, "");
        assert_eq!(snapshot.groups, vec![Some("1234".to_string())]);
        assert_eq!(snapshot.group_named("code"), Some("1234"));

        // 与 replace_group_refs 同一 token 语义：越界/未参与/未知名称均输出空串。
        assert_eq!(
            replace_group_refs_snapshot("$a-$3-$2-$$-$9-$zz", &snapshot_named_x()),
            "X-12--$--"
        );
        let snapshot = snapshot_named_x();
        assert_eq!(replace_group_refs_snapshot("$0", &snapshot), "X12");
        assert_eq!(replace_group_refs_snapshot("$01", &snapshot), "X");
        assert_eq!(
            replace_group_refs_snapshot("copied $ x", &snapshot),
            "copied $ x"
        );
    }

    /// 构造 `(?<a>X)(Y)?(\d+)` 在 "X12" 上的快照，供分组引用断言复用。
    fn snapshot_named_x() -> MatchSnapshot {
        JavaRegex::compile(r"(?<a>X)(Y)?(\d+)")
            .expect("pattern compiles")
            .find_snapshot("X12")
            .expect("match exists")
    }

    #[test]
    fn should_expose_capture_metadata_for_validation() {
        let re = JavaRegex::compile(r"PN:(?<code>\S+)-(?<num>\d+)").expect("pattern compiles");
        assert_eq!(re.capture_count(), 2);
        assert_eq!(
            re.named_group_names(),
            vec!["code".to_string(), "num".to_string()]
        );

        let plain = JavaRegex::compile(r"\d+").expect("pattern compiles");
        assert_eq!(plain.capture_count(), 0);
        assert!(plain.named_group_names().is_empty());

        // 命名组名排序稳定,且重名只记录一次。
        let ordered = JavaRegex::compile(r"(?<z>a)(?<a>b)(?<m>c)").expect("pattern compiles");
        assert_eq!(
            ordered.named_group_names(),
            vec!["a".to_string(), "m".to_string(), "z".to_string()]
        );
        assert_eq!(ordered.capture_count(), 3);
        assert_eq!(
            ordered.capture_names(),
            vec![
                None,
                Some("z".to_string()),
                Some("a".to_string()),
                Some("m".to_string())
            ]
        );

        assert_eq!(JavaRegex::compile_error_description(r"\d+"), None);
        assert!(JavaRegex::compile_error_description("(").is_some());
    }
}
