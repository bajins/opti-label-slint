//! 提取值字符类型档位：不限/仅数字/数字或字母。
//!
//! 核心逻辑与源工作台一致：档位决定段合成时命名捕获组的组体字符集与行轨量词；
//! 推断按样例字符构成选择档位（ASCII 数字判定，全角数字不误判为数字档），默认
//! 松捕获（不限）以配合替换规则软修复 OCR 形近字。
//! 设计意图：档位只描述字符构成，不承载合成器差异（行轨 `+`、码轨 `*` 由各合成器
//! 决定），展示文案直接供工作台下拉与提示使用。

/// 段提取值的字符类型档位。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ValueTier {
    /// 不限（默认）：长短不同的内容也能匹配。
    #[default]
    Unrestricted,
    /// 仅数字：只匹配数字。
    Numeric,
    /// 数字或字母：只匹配字母和数字。
    Alphanumeric,
}

impl ValueTier {
    /// 档位展示名（下拉显示）。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Unrestricted => "不限",
            Self::Numeric => "仅数字",
            Self::Alphanumeric => "数字或字母",
        }
    }

    /// 档位后果副标（下拉提示）。
    pub const fn hint(self) -> &'static str {
        match self {
            Self::Unrestricted => "长短不同的内容也能匹配",
            Self::Numeric => "只匹配数字,识错一个字符就匹配不到",
            Self::Alphanumeric => "只匹配字母和数字",
        }
    }

    /// 该档位的正则捕获组片段（含小括号）。
    pub const fn pattern(self) -> &'static str {
        match self {
            Self::Unrestricted => "(\\S+)",
            Self::Numeric => "(\\d+)",
            Self::Alphanumeric => "([A-Za-z0-9]+)",
        }
    }

    /// 该档位的捕获组内容（不含小括号，供命名捕获组内嵌）。
    pub const fn content(self) -> &'static str {
        match self {
            Self::Unrestricted => "\\S+",
            Self::Numeric => "\\d+",
            Self::Alphanumeric => "[A-Za-z0-9]+",
        }
    }

    /// 该档位的命名捕获组片段（形如 `(?<组名>\\S+)`）。
    ///
    /// 形参 `group_name`：命名捕获组名。
    pub fn named_pattern(self, group_name: &str) -> String {
        format!("(?<{group_name}>{})", self.content())
    }

    /// 按样例值字符构成推断档位：全 ASCII 数字为数字档，全 ASCII 字母/数字为
    /// 数字或字母档，其余（含全角数字/中文/符号/空串）为不限档。
    ///
    /// 形参 `sample`：提取值样例。
    pub fn infer(sample: &str) -> Self {
        if sample.is_empty() {
            return Self::Unrestricted;
        }
        if sample.bytes().all(|byte| byte.is_ascii_digit()) {
            return Self::Numeric;
        }
        if sample.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
            return Self::Alphanumeric;
        }
        Self::Unrestricted
    }

    /// 按可空样例推断档位（空/缺失回落不限档）。
    ///
    /// 形参 `sample`：提取值样例，可为空。
    pub fn infer_optional(sample: Option<&str>) -> Self {
        sample.map_or(Self::Unrestricted, Self::infer)
    }

    /// 按样例内容推断档位（`infer` 的语义别名，便于按段内容选择档位）。
    ///
    /// 形参 `sample`：段文本样例。
    pub fn from_content(sample: &str) -> Self {
        Self::infer(sample)
    }
}

#[cfg(test)]
mod tests {
    use super::ValueTier;

    #[test]
    fn should_default_to_unrestricted() {
        assert_eq!(ValueTier::default(), ValueTier::Unrestricted);
    }

    #[test]
    fn should_infer_numeric_for_pure_ascii_digits() {
        assert_eq!(ValueTier::infer("20260826"), ValueTier::Numeric);
        assert_eq!(ValueTier::infer("0"), ValueTier::Numeric);
        assert_eq!(ValueTier::from_content("20260826"), ValueTier::Numeric);
    }

    #[test]
    fn should_infer_alphanumeric_for_letters_and_digits() {
        assert_eq!(ValueTier::infer("ZXMP6A17GQTA"), ValueTier::Alphanumeric);
        assert_eq!(ValueTier::infer("abc123"), ValueTier::Alphanumeric);
        assert_eq!(ValueTier::infer("Ab12"), ValueTier::Alphanumeric);
        assert_eq!(ValueTier::infer("ABC-123"), ValueTier::Unrestricted);
    }

    #[test]
    fn should_infer_unrestricted_for_mixed_chinese_or_empty_samples() {
        assert_eq!(ValueTier::infer("批号ABC"), ValueTier::Unrestricted);
        assert_eq!(ValueTier::infer("abc-123"), ValueTier::Unrestricted);
        assert_eq!(ValueTier::infer(""), ValueTier::Unrestricted);
        assert_eq!(ValueTier::infer_optional(None), ValueTier::Unrestricted);
    }

    #[test]
    fn should_treat_fullwidth_digits_as_unrestricted_for_matchability() {
        assert_eq!(ValueTier::infer("２０２６"), ValueTier::Unrestricted);
        assert_eq!(ValueTier::infer("２026"), ValueTier::Unrestricted);
    }

    #[test]
    fn should_expose_label_hint_pattern_and_named_pattern() {
        assert_eq!(ValueTier::Unrestricted.label(), "不限");
        assert_eq!(ValueTier::Unrestricted.hint(), "长短不同的内容也能匹配");
        assert_eq!(ValueTier::Numeric.pattern(), "(\\d+)");
        assert_eq!(ValueTier::Alphanumeric.pattern(), "([A-Za-z0-9]+)");
        assert_eq!(ValueTier::Unrestricted.content(), "\\S+");
        assert_eq!(
            ValueTier::Alphanumeric.named_pattern("seg1"),
            "(?<seg1>[A-Za-z0-9]+)"
        );
    }
}
