//! exp4j 0.4.8 兼容的表达式分词与调度场解析。
//!
//! 核心逻辑：按源依赖 exp4j 0.4.8 的规则把表达式切分为记号，再用调度场算法转成逆波兰序列。
//! 与 exp4j 对齐的关键语义：
//! - 默认开启隐式乘法（`2pi`、`2(3)` 视为乘法）；
//! - 单字符运算符 `+ - * / % ^`，一元正负号，`^` 右结合且优先级高于一元负号；
//! - 括号 `()`、`{}`、`[]` 等价，逗号分隔函数参数；
//! - 内置常量 `pi`、`π`、`φ`、`e`；
//! - 函数名按最长前缀匹配（如 `sin2` 中的 `sin2` 先被源变量正则声明为变量时整体成为变量）。
//!
//! 设计意图：只做「可解析性」判定与记号化，任何与 exp4j 相异的输入一律返回错误，由调用方
//! 保留原文；不追求实现 exp4j 的自定义函数/自定义运算符能力。

use std::collections::HashSet;

use ol_core::javacompat::str::java_is_whitespace;
use ol_core::javacompat::str::java_trim;

/// 表达式括号嵌套深度上限：超过时停止解析并保留原文。
pub(crate) const MAX_DEPTH: usize = 64;

/// 解析错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParseError {
    /// 与 exp4j 抛出的解析/校验异常同义，调用方保留原文。
    Invalid,
    /// 括号嵌套超过 [`MAX_DEPTH`]，调用方保留原文并告警。
    TooDeep,
}

/// exp4j 0.4.8 内置函数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Function {
    /// `sin`。
    Sin,
    /// `cos`。
    Cos,
    /// `tan`。
    Tan,
    /// `cot`。
    Cot,
    /// `log`（自然对数）。
    Log,
    /// `log1p`。
    Log1p,
    /// `log10`。
    Log10,
    /// `log2`。
    Log2,
    /// `abs`。
    Abs,
    /// `acos`。
    Acos,
    /// `asin`。
    Asin,
    /// `atan`。
    Atan,
    /// `cbrt`。
    Cbrt,
    /// `ceil`。
    Ceil,
    /// `floor`。
    Floor,
    /// `sinh`。
    Sinh,
    /// `sqrt`。
    Sqrt,
    /// `tanh`。
    Tanh,
    /// `cosh`。
    Cosh,
    /// `pow`（两个参数）。
    Pow,
    /// `exp`。
    Exp,
    /// `expm1`。
    Expm1,
    /// `signum`。
    Signum,
}

impl Function {
    /// 按 exp4j 内置函数名查找函数（大小写敏感）。
    ///
    /// 形参 `name`：标识符前缀。
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        match name {
            "sin" => Some(Self::Sin),
            "cos" => Some(Self::Cos),
            "tan" => Some(Self::Tan),
            "cot" => Some(Self::Cot),
            "log" => Some(Self::Log),
            "log1p" => Some(Self::Log1p),
            "log10" => Some(Self::Log10),
            "log2" => Some(Self::Log2),
            "abs" => Some(Self::Abs),
            "acos" => Some(Self::Acos),
            "asin" => Some(Self::Asin),
            "atan" => Some(Self::Atan),
            "cbrt" => Some(Self::Cbrt),
            "ceil" => Some(Self::Ceil),
            "floor" => Some(Self::Floor),
            "sinh" => Some(Self::Sinh),
            "sqrt" => Some(Self::Sqrt),
            "tanh" => Some(Self::Tanh),
            "cosh" => Some(Self::Cosh),
            "pow" => Some(Self::Pow),
            "exp" => Some(Self::Exp),
            "expm1" => Some(Self::Expm1),
            "signum" => Some(Self::Signum),
            _ => None,
        }
    }

    /// 返回函数参数个数（exp4j 中仅 `pow` 为两个参数，其余均为一元）。
    pub(crate) fn arity(self) -> usize {
        if matches!(self, Self::Pow) { 2 } else { 1 }
    }
}

/// 一元运算符。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnaryOp {
    /// 一元负号 `-x`。
    Negate,
    /// 一元正号 `+x`。
    Identity,
}

/// 二元运算符。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BinaryOp {
    /// 加法。
    Add,
    /// 减法。
    Subtract,
    /// 乘法。
    Multiply,
    /// 除法（除数为零时求值报错）。
    Divide,
    /// 取模（除数为零时求值报错）。
    Modulo,
    /// 幂（右结合）。
    Power,
}

/// 运算符。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Operator {
    /// 一元运算符。
    Unary(UnaryOp),
    /// 二元运算符。
    Binary(BinaryOp),
}

impl Operator {
    /// 返回操作数个数。
    pub(crate) fn num_operands(self) -> usize {
        match self {
            Self::Unary(_) => 1,
            Self::Binary(_) => 2,
        }
    }

    /// 是否左结合（exp4j 中一元运算符与幂为右结合）。
    fn is_left_associative(self) -> bool {
        match self {
            Self::Unary(_) | Self::Binary(BinaryOp::Power) => false,
            Self::Binary(_) => true,
        }
    }

    /// 返回优先级（对齐 exp4j：加减 500、一元 5000、乘除模 1000、幂 10000）。
    fn precedence(self) -> i32 {
        match self {
            Self::Unary(_) => 5000,
            Self::Binary(BinaryOp::Add | BinaryOp::Subtract) => 500,
            Self::Binary(BinaryOp::Multiply | BinaryOp::Divide | BinaryOp::Modulo) => 1000,
            Self::Binary(BinaryOp::Power) => 10000,
        }
    }
}

/// 表达式记号（逆波兰序中只保留数值、变量、函数与运算符）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Token {
    /// 数字字面量。
    Number(f64),
    /// 变量名（调用方只用内置常量，其他变量在求值时报错）。
    Variable(String),
    /// 函数。
    Function(Function),
    /// 运算符。
    Operator(Operator),
    /// 左括号 `(`、`{` 或 `[`。
    OpenParenthesis,
    /// 右括号 `)`、`}` 或 `]`。
    CloseParenthesis,
    /// 函数参数分隔符 `,`。
    ArgumentSeparator,
}

/// 源 `JsExpressionEvaluator.isBuiltinFunction` 的完整名称表。
///
/// 该表只决定哪些名称不按变量声明（其中 `atan2`/`round`/`max`/`min`/`ln` 并非 exp4j 函数，
/// 因此表达式最终仍会解析失败并被保留）。
const JAVA_FILTERED_FUNCTION_NAMES: [&str; 25] = [
    "sin", "cos", "tan", "asin", "acos", "atan", "atan2", "sinh", "cosh", "tanh", "log", "log10",
    "log2", "ln", "sqrt", "cbrt", "abs", "ceil", "floor", "round", "exp", "pow", "signum", "max",
    "min",
];

/// exp4j `ExpressionBuilder.build` 自动声明的常量变量名。
const CONSTANT_NAMES: [&str; 4] = ["pi", "π", "e", "φ"];

/// exp4j `Operator.ALLOWED_OPERATOR_CHARS` 的字符集合。
const ALLOWED_OPERATOR_CHARACTERS: [char; 18] = [
    '+', '-', '*', '/', '%', '^', '!', '#', '§', '$', '&', ';', ':', '~', '<', '>', '|', '=',
];

/// 解析表达式为逆波兰记号序列。
///
/// 形参 `expression`：待求值的表达式原文（可含首尾空白，按 Java `String.trim` 裁剪）。
///
/// 与 exp4j 相同，解析成功不代表可求值（变量未赋值、函数参数不足、除零等在求值阶段报错）。
pub(crate) fn parse(expression: &str) -> Result<Vec<Token>, ParseError> {
    let trimmed = java_trim(expression);
    if trimmed.is_empty() {
        return Err(ParseError::Invalid);
    }
    let declared = declared_variables(trimmed)?;
    let mut variable_names = declared;
    variable_names.extend(CONSTANT_NAMES.iter().map(|name| (*name).to_owned()));
    let tokens = tokenize(trimmed, &variable_names)?;
    to_rpn(tokens)
}

/// 抽取源正则 `[a-zA-Z]\w*` 命中的变量名，并复刻 ExpressionBuilder 的重名检查。
///
/// 形参 `expression`：已裁剪的表达式。
///
/// 变量名与 exp4j 内置函数重名时（源变量过滤表未排除的 `cot`/`log1p`/`expm1`），
/// exp4j 的 `ExpressionBuilder.build` 会抛 IllegalArgumentException，本函数返回错误。
fn declared_variables(expression: &str) -> Result<HashSet<String>, ParseError> {
    let characters: Vec<char> = expression.chars().collect();
    let mut variables = HashSet::new();
    let mut index = 0;
    while index < characters.len() {
        if characters[index].is_ascii_alphabetic() {
            let start = index;
            index += 1;
            while index < characters.len()
                && (characters[index].is_ascii_alphanumeric() || characters[index] == '_')
            {
                index += 1;
            }
            let name: String = characters[start..index].iter().collect();
            if !JAVA_FILTERED_FUNCTION_NAMES.contains(&name.as_str()) {
                variables.insert(name);
            }
        } else {
            index += 1;
        }
    }
    if variables
        .iter()
        .any(|name| Function::from_name(name).is_some())
    {
        return Err(ParseError::Invalid);
    }
    Ok(variables)
}

/// 分词器状态。
struct Tokenizer<'a> {
    /// 表达式字符序列（已裁剪）。
    characters: Vec<char>,
    /// 当前读取位置。
    position: usize,
    /// 上一个有效记号，用于判别运算符目数与隐式乘法。
    last: Option<LastToken>,
    /// 源声明的变量名（含内置常量），用于最长前缀匹配。
    variable_names: &'a HashSet<String>,
}

/// 分词器记录的上一个记号类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LastToken {
    /// 数字。
    Number,
    /// 变量。
    Variable,
    /// 函数。
    Function,
    /// 左括号。
    OpenParenthesis,
    /// 右括号。
    CloseParenthesis,
    /// 参数分隔符。
    ArgumentSeparator,
    /// 运算符。
    Operator(Operator),
}

/// 把表达式切分为记号序列。
///
/// 形参 `expression`：已裁剪的表达式；
/// 形参 `variable_names`：变量名集合（含常量）。
fn tokenize(expression: &str, variable_names: &HashSet<String>) -> Result<Vec<Token>, ParseError> {
    let mut tokenizer = Tokenizer {
        characters: expression.chars().collect(),
        position: 0,
        last: None,
        variable_names,
    };
    let mut tokens = Vec::new();
    while let Some(token) = tokenizer.next_token()? {
        tokens.push(token);
    }
    Ok(tokens)
}

impl Tokenizer<'_> {
    /// 读取下一个记号；到达末尾返回 `None`。
    fn next_token(&mut self) -> Result<Option<Token>, ParseError> {
        if self.position >= self.characters.len() {
            return Ok(None);
        }
        // 源在跳过空白时直接越界读取（末尾为 Unicode 空白时抛越界异常），这里转为解析失败。
        while self.position < self.characters.len()
            && java_is_whitespace(self.characters[self.position])
        {
            self.position += 1;
        }
        if self.position >= self.characters.len() {
            return Err(ParseError::Invalid);
        }
        let character = self.characters[self.position];
        if character.is_ascii_digit() || character == '.' {
            if matches!(self.last, Some(LastToken::Number)) {
                return Err(ParseError::Invalid);
            }
            if let Some(token) = self.try_implicit_multiplication() {
                return Ok(Some(token));
            }
            return self.parse_number().map(Some);
        }
        if character == ',' {
            self.position += 1;
            self.last = Some(LastToken::ArgumentSeparator);
            return Ok(Some(Token::ArgumentSeparator));
        }
        if matches!(character, '(' | '{' | '[') {
            if let Some(token) = self.try_implicit_multiplication() {
                return Ok(Some(token));
            }
            self.position += 1;
            self.last = Some(LastToken::OpenParenthesis);
            return Ok(Some(Token::OpenParenthesis));
        }
        if matches!(character, ')' | '}' | ']') {
            self.position += 1;
            self.last = Some(LastToken::CloseParenthesis);
            return Ok(Some(Token::CloseParenthesis));
        }
        if ALLOWED_OPERATOR_CHARACTERS.contains(&character) {
            return self.parse_operator(character).map(Some);
        }
        if character.is_alphabetic() || character == '_' {
            if let Some(token) = self.try_implicit_multiplication() {
                return Ok(Some(token));
            }
            return self.parse_function_or_variable().map(Some);
        }
        Err(ParseError::Invalid)
    }

    /// 在数字/变量/右括号之后、新操作数之前补插隐式乘号。
    fn try_implicit_multiplication(&mut self) -> Option<Token> {
        let insert = match self.last {
            Some(LastToken::Number | LastToken::Variable | LastToken::CloseParenthesis) => true,
            Some(
                LastToken::OpenParenthesis
                | LastToken::Function
                | LastToken::ArgumentSeparator
                | LastToken::Operator(_),
            )
            | None => false,
        };
        if !insert {
            return None;
        }
        let operator = Operator::Binary(BinaryOp::Multiply);
        self.last = Some(LastToken::Operator(operator));
        Some(Token::Operator(operator))
    }

    /// 解析单字符运算符记号。
    ///
    /// 形参 `character`：已确认属于 exp4j 允许字符集的当前字符。
    fn parse_operator(&mut self, character: char) -> Result<Token, ParseError> {
        let operator = match character {
            '+' => {
                if self.next_operand_count() == 1 {
                    Operator::Unary(UnaryOp::Identity)
                } else {
                    Operator::Binary(BinaryOp::Add)
                }
            }
            '-' => {
                if self.next_operand_count() == 1 {
                    Operator::Unary(UnaryOp::Negate)
                } else {
                    Operator::Binary(BinaryOp::Subtract)
                }
            }
            '*' => Operator::Binary(BinaryOp::Multiply),
            '/' => Operator::Binary(BinaryOp::Divide),
            '%' => Operator::Binary(BinaryOp::Modulo),
            '^' => Operator::Binary(BinaryOp::Power),
            // exp4j 允许这些字符出现在运算符位置但没有内置运算符，最终解析失败。
            _ => return Err(ParseError::Invalid),
        };
        self.position += 1;
        self.last = Some(LastToken::Operator(operator));
        Ok(Token::Operator(operator))
    }

    /// 返回当前位置运算符的操作数个数（`+`/`-` 据此区分一元与二元）。
    fn next_operand_count(&self) -> usize {
        match self.last {
            None
            | Some(
                LastToken::OpenParenthesis | LastToken::ArgumentSeparator | LastToken::Operator(_),
            ) => 1,
            Some(
                LastToken::Number
                | LastToken::Variable
                | LastToken::Function
                | LastToken::CloseParenthesis,
            ) => 2,
        }
    }

    /// 解析数字字面量。
    fn parse_number(&mut self) -> Result<Token, ParseError> {
        let start = self.position;
        self.position += 1;
        while self.position < self.characters.len() {
            let previous = self.characters[self.position - 1];
            let current = self.characters[self.position];
            if is_numeric(current, matches!(previous, 'e' | 'E')) {
                self.position += 1;
            } else {
                break;
            }
        }
        // 末尾的 e/E 不属于数字，回退一个字符交给后续变量/函数分词。
        if matches!(self.characters[self.position - 1], 'e' | 'E') {
            self.position -= 1;
        }
        let text: String = self.characters[start..self.position].iter().collect();
        let value = parse_java_double(&text)?;
        self.last = Some(LastToken::Number);
        Ok(Token::Number(value))
    }

    /// 解析标识符（变量或函数，按最长有效前缀消费）。
    fn parse_function_or_variable(&mut self) -> Result<Token, ParseError> {
        let start = self.position;
        let mut end = start;
        while end < self.characters.len() && is_variable_or_function_character(self.characters[end])
        {
            end += 1;
        }
        let mut last_valid: Option<(usize, Token)> = None;
        for length in 1..=end - start {
            let name: String = self.characters[start..start + length].iter().collect();
            if self.variable_names.contains(&name) {
                last_valid = Some((length, Token::Variable(name)));
            } else if let Some(function) = Function::from_name(&name) {
                last_valid = Some((length, Token::Function(function)));
            }
        }
        let Some((length, token)) = last_valid else {
            return Err(ParseError::Invalid);
        };
        self.position = start + length;
        self.last = Some(match token {
            Token::Variable(_) => LastToken::Variable,
            _ => LastToken::Function,
        });
        Ok(token)
    }
}

/// 判断字符能否出现在数字字面量中。
///
/// 形参 `character`：待判定字符；
/// 形参 `previous_is_exponent`：前一个字符是否为 `e`/`E`（此时允许指数符号）。
fn is_numeric(character: char, previous_is_exponent: bool) -> bool {
    character.is_ascii_digit()
        || character == '.'
        || matches!(character, 'e' | 'E')
        || (previous_is_exponent && matches!(character, '+' | '-'))
}

/// 判断字符是否属于标识符（对齐 exp4j 的字母/数字/下划线/点）。
///
/// 形参 `character`：待判定字符。
fn is_variable_or_function_character(character: char) -> bool {
    character.is_alphabetic() || character.is_ascii_digit() || character == '_' || character == '.'
}

/// 按 `Double.parseDouble` 的十进制口径解析分词器产出的数字文本。
///
/// 形参 `text`：由 `[0-9.eE+-]` 组成的数字文本。
///
/// 数字分词允许出现多个小数点/指数标记，这些形式在 Java 中抛 NumberFormatException，
/// 这里一律返回错误；允许 `1.`、`.5`、`5.e2` 等 `Double.parseDouble` 接受的形式。
fn parse_java_double(text: &str) -> Result<f64, ParseError> {
    let (mantissa, exponent) = match text.find(['e', 'E']) {
        Some(index) => {
            let exponent = &text[index + 1..];
            if exponent.contains(['e', 'E']) {
                return Err(ParseError::Invalid);
            }
            (&text[..index], Some(exponent))
        }
        None => (text, None),
    };
    let mut mantissa_digits = 0;
    let mut decimal_points = 0;
    for character in mantissa.chars() {
        if character.is_ascii_digit() {
            mantissa_digits += 1;
        } else if character == '.' {
            decimal_points += 1;
            if decimal_points > 1 {
                return Err(ParseError::Invalid);
            }
        } else {
            return Err(ParseError::Invalid);
        }
    }
    if mantissa_digits == 0 {
        return Err(ParseError::Invalid);
    }
    let mut normalized = String::with_capacity(text.len() + 2);
    if mantissa.starts_with('.') {
        normalized.push('0');
    }
    normalized.push_str(mantissa);
    if mantissa.ends_with('.') {
        normalized.push('0');
    }
    if let Some(exponent) = exponent {
        let unsigned = exponent
            .strip_prefix('+')
            .or_else(|| exponent.strip_prefix('-'))
            .unwrap_or(exponent);
        if unsigned.is_empty() || !unsigned.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(ParseError::Invalid);
        }
        normalized.push('e');
        normalized.push_str(exponent);
    }
    normalized.parse::<f64>().map_err(|_| ParseError::Invalid)
}

/// 用调度场算法把中缀记号转为逆波兰序列。
///
/// 形参 `tokens`：分词结果。
///
/// 括号不配对、参数分隔符位置非法或嵌套超过 [`MAX_DEPTH`] 时返回错误。
fn to_rpn(tokens: Vec<Token>) -> Result<Vec<Token>, ParseError> {
    let mut stack: Vec<Token> = Vec::new();
    let mut output: Vec<Token> = Vec::new();
    let mut depth = 0usize;
    for token in tokens {
        match token {
            Token::Number(_) | Token::Variable(_) => output.push(token),
            Token::Function(_) => stack.push(token),
            Token::ArgumentSeparator => loop {
                match stack.last() {
                    None => return Err(ParseError::Invalid),
                    Some(Token::OpenParenthesis) => break,
                    Some(_) => output.push(stack.pop().ok_or(ParseError::Invalid)?),
                }
            },
            Token::Operator(operator) => {
                while let Some(Token::Operator(top)) = stack.last() {
                    let top = *top;
                    // 一元运算符遇到二元运算符时不弹出（保证 `2^-3` 的运算顺序）。
                    if operator.num_operands() == 1 && top.num_operands() == 2 {
                        break;
                    }
                    let should_pop = (operator.is_left_associative()
                        && operator.precedence() <= top.precedence())
                        || operator.precedence() < top.precedence();
                    if !should_pop {
                        break;
                    }
                    output.push(stack.pop().ok_or(ParseError::Invalid)?);
                }
                stack.push(Token::Operator(operator));
            }
            Token::OpenParenthesis => {
                depth += 1;
                if depth > MAX_DEPTH {
                    return Err(ParseError::TooDeep);
                }
                stack.push(Token::OpenParenthesis);
            }
            Token::CloseParenthesis => {
                loop {
                    match stack.last() {
                        None => return Err(ParseError::Invalid),
                        Some(Token::OpenParenthesis) => {
                            stack.pop();
                            depth = depth.saturating_sub(1);
                            break;
                        }
                        Some(_) => output.push(stack.pop().ok_or(ParseError::Invalid)?),
                    }
                }
                if matches!(stack.last(), Some(Token::Function(_))) {
                    output.push(stack.pop().ok_or(ParseError::Invalid)?);
                }
            }
        }
    }
    while let Some(token) = stack.pop() {
        if matches!(token, Token::OpenParenthesis | Token::CloseParenthesis) {
            return Err(ParseError::Invalid);
        }
        output.push(token);
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::{BinaryOp, Function, Operator, ParseError, Token, parse};

    /// 断言表达式解析成功并返回逆波兰序列。
    ///
    /// 形参 `expression`：表达式文本。
    fn rpn(expression: &str) -> Vec<Token> {
        parse(expression).expect("表达式应可解析")
    }

    /// 断言表达式解析失败。
    ///
    /// 形参 `expression`：表达式文本；`expected`：期望错误。
    fn assert_invalid(expression: &str, expected: ParseError) {
        assert_eq!(parse(expression), Err(expected), "表达式: {expression}");
    }

    #[test]
    fn should_parse_implicit_multiplication_like_exp4j() {
        assert_eq!(
            rpn("2pi"),
            vec![
                Token::Number(2.0),
                Token::Variable("pi".to_owned()),
                Token::Operator(Operator::Binary(BinaryOp::Multiply)),
            ]
        );
        assert_eq!(
            rpn("2(3)"),
            vec![
                Token::Number(2.0),
                Token::Number(3.0),
                Token::Operator(Operator::Binary(BinaryOp::Multiply)),
            ]
        );
        // 数字后紧跟数字不插乘号，exp4j 直接报错。
        assert_invalid("1 2", ParseError::Invalid);
    }

    #[test]
    fn should_parse_operator_associativity_and_unary() {
        // 幂右结合：2^(3^2)。
        assert_eq!(
            rpn("2^3^2"),
            vec![
                Token::Number(2.0),
                Token::Number(3.0),
                Token::Number(2.0),
                Token::Operator(Operator::Binary(BinaryOp::Power)),
                Token::Operator(Operator::Binary(BinaryOp::Power)),
            ]
        );
        // 一元负号优先级低于幂：-(2^2)。
        assert_eq!(
            rpn("-2^2"),
            vec![
                Token::Number(2.0),
                Token::Number(2.0),
                Token::Operator(Operator::Binary(BinaryOp::Power)),
                Token::Operator(Operator::Unary(super::UnaryOp::Negate)),
            ]
        );
        assert_eq!(
            rpn("2--3"),
            vec![
                Token::Number(2.0),
                Token::Number(3.0),
                Token::Operator(Operator::Unary(super::UnaryOp::Negate)),
                Token::Operator(Operator::Binary(BinaryOp::Subtract)),
            ]
        );
    }

    #[test]
    fn should_reject_unknown_operators_brackets_and_functions() {
        assert_invalid("3!", ParseError::Invalid);
        assert_invalid("1#", ParseError::Invalid);
        assert_invalid("1###2", ParseError::Invalid);
        assert_invalid("(1", ParseError::Invalid);
        assert_invalid("1)", ParseError::Invalid);
        assert_invalid("", ParseError::Invalid);
        assert_invalid("   ", ParseError::Invalid);
        // exp4j 没有 max/round/atan2/ln。
        assert_invalid("max(3,7)", ParseError::Invalid);
        assert_invalid("round(2.5)", ParseError::Invalid);
        assert_invalid("ln(2)", ParseError::Invalid);
        // 源变量过滤表未排除 exp4j 的 cot/log1p/expm1：变量与函数重名。
        assert_invalid("cot(1)", ParseError::Invalid);
        assert_invalid("log1p(1)", ParseError::Invalid);
        assert_invalid("expm1(1)", ParseError::Invalid);
    }

    #[test]
    fn should_parse_java_number_literal_forms() {
        assert_eq!(rpn("5."), vec![Token::Number(5.0)]);
        assert_eq!(rpn(".5e-1"), vec![Token::Number(0.05)]);
        assert_eq!(rpn("5.e2"), vec![Token::Number(500.0)]);
        assert_eq!(rpn("1e400"), vec![Token::Number(f64::INFINITY)]);
        assert_eq!(rpn("1e-400"), vec![Token::Number(0.0)]);
        assert_invalid(".", ParseError::Invalid);
        assert_invalid("1..2", ParseError::Invalid);
        assert_invalid("1e2e3", ParseError::Invalid);
        assert_invalid("1e+", ParseError::Invalid);
        // 末尾 e 回退为标识符（内置常量）。
        assert_eq!(
            rpn("1e"),
            vec![
                Token::Number(1.0),
                Token::Variable("e".to_owned()),
                Token::Operator(Operator::Binary(BinaryOp::Multiply)),
            ]
        );
    }

    #[test]
    fn should_match_function_names_by_longest_valid_prefix() {
        assert_eq!(
            rpn("sin(0)"),
            vec![Token::Number(0.0), Token::Function(Function::Sin),]
        );
        // 源正则把 sin2 声明为变量，最长前缀变量覆盖函数前缀。
        assert_eq!(rpn("sin2"), vec![Token::Variable("sin2".to_owned())]);
        assert_eq!(rpn("sinpi"), vec![Token::Variable("sinpi".to_owned())]);
    }

    #[test]
    fn should_limit_parenthesis_depth() {
        assert!(parse(&format!("{}1{}", "(".repeat(64), ")".repeat(64))).is_ok());
        assert_eq!(
            parse(&format!("{}1{}", "(".repeat(65), ")".repeat(65))),
            Err(ParseError::TooDeep)
        );
    }
}
