//! exp4j 兼容表达式求值。
//!
//! 核心逻辑：在 [`crate::expression::parser`] 产出的逆波兰序列上做栈式求值，复刻 exp4j
//! `Expression.evaluate` 的语义：变量必须有值（本实现只提供内置常量）、函数按声明参数个数
//! 弹栈、除零与模零抛错、`%` 使用 Java 浮点取余、`signum` 对 NaN 返回 0。
//!
//! 设计意图：任何求值异常都返回错误并由调用方保留原文，不使用 panic；函数实现采用 Rust
//! `f64` 标准库方法（与 Java `Math` 的末位差异见 parity P-106）。

use super::parser::BinaryOp;
use super::parser::Function;
use super::parser::Operator;
use super::parser::Token;
use super::parser::UnaryOp;

/// exp4j `Expression.createDefaultVariables` 中 `φ` 的近似字面量。
///
/// 该值与精确黄金比例 `(1+√5)/2` 不同（末尾截断），为与源依赖逐位一致不能换成 `GOLDEN_RATIO`。
#[allow(clippy::approx_constant)]
const PHI: f64 = 1.61803398874;

/// 求值错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EvalError {
    /// 变量没有赋值（源表达式只允许内置常量）。
    UnsetVariable,
    /// 除数为零（含 `-0.0`），对应 exp4j 抛出的 `ArithmeticException`。
    DivisionByZero,
    /// 操作数或函数参数不足。
    NotEnoughOperands,
    /// 逆波兰序列结束后仍有多个结果（如函数参数过多）。
    TrailingOperands,
    /// 逆波兰序列中出现了括号或分隔符（解析层缺陷）。
    UnexpectedToken,
}

/// 求值逆波兰记号序列。
///
/// 形参 `tokens`：由解析层产出的逆波兰序列。
pub(crate) fn evaluate(tokens: &[Token]) -> Result<f64, EvalError> {
    let mut stack: Vec<f64> = Vec::new();
    for token in tokens {
        match token {
            Token::Number(value) => stack.push(*value),
            Token::Variable(name) => {
                stack.push(constant_value(name).ok_or(EvalError::UnsetVariable)?);
            }
            Token::Operator(operator) => apply_operator(&mut stack, *operator)?,
            Token::Function(function) => apply_function(&mut stack, *function)?,
            Token::OpenParenthesis | Token::CloseParenthesis | Token::ArgumentSeparator => {
                return Err(EvalError::UnexpectedToken);
            }
        }
    }
    if stack.len() > 1 {
        return Err(EvalError::TrailingOperands);
    }
    stack.pop().ok_or(EvalError::NotEnoughOperands)
}

/// 内置常量取值（对齐 exp4j `Expression.createDefaultVariables`）。
///
/// 形参 `name`：变量名；非内置常量返回 `None`。
fn constant_value(name: &str) -> Option<f64> {
    match name {
        "pi" | "π" => Some(std::f64::consts::PI),
        "e" => Some(std::f64::consts::E),
        "φ" => Some(PHI),
        _ => None,
    }
}

/// 应用一次运算符。
///
/// 形参 `stack`：求值栈；
/// 形参 `operator`：待应用的运算符。
fn apply_operator(stack: &mut Vec<f64>, operator: Operator) -> Result<(), EvalError> {
    match operator {
        Operator::Unary(unary) => {
            let operand = stack.pop().ok_or(EvalError::NotEnoughOperands)?;
            let value = match unary {
                UnaryOp::Negate => -operand,
                UnaryOp::Identity => operand,
            };
            stack.push(value);
        }
        Operator::Binary(binary) => {
            let right = stack.pop().ok_or(EvalError::NotEnoughOperands)?;
            let left = stack.pop().ok_or(EvalError::NotEnoughOperands)?;
            let value = match binary {
                BinaryOp::Add => left + right,
                BinaryOp::Subtract => left - right,
                BinaryOp::Multiply => left * right,
                BinaryOp::Divide => {
                    if right == 0.0 {
                        return Err(EvalError::DivisionByZero);
                    }
                    left / right
                }
                BinaryOp::Modulo => {
                    if right == 0.0 {
                        return Err(EvalError::DivisionByZero);
                    }
                    left % right
                }
                BinaryOp::Power => left.powf(right),
            };
            stack.push(value);
        }
    }
    Ok(())
}

/// 应用一次函数。
///
/// 形参 `stack`：求值栈；
/// 形参 `function`：待应用的函数。
fn apply_function(stack: &mut Vec<f64>, function: Function) -> Result<(), EvalError> {
    let arity = function.arity();
    if stack.len() < arity {
        return Err(EvalError::NotEnoughOperands);
    }
    let mut arguments = [0.0_f64; 2];
    let mut index = arity;
    // exp4j 从栈顶依次弹出最后一个到第一个参数。
    while index > 0 {
        index -= 1;
        arguments[index] = stack.pop().ok_or(EvalError::NotEnoughOperands)?;
    }
    let value = match function {
        Function::Sin => arguments[0].sin(),
        Function::Cos => arguments[0].cos(),
        Function::Tan => arguments[0].tan(),
        Function::Cot => {
            let tangent = arguments[0].tan();
            if tangent == 0.0 {
                return Err(EvalError::DivisionByZero);
            }
            1.0 / tangent
        }
        Function::Log => arguments[0].ln(),
        Function::Log1p => arguments[0].ln_1p(),
        Function::Log10 => arguments[0].log10(),
        // exp4j 的 log2 是 ln(x)/ln(2) 而非库函数 log2。
        Function::Log2 => arguments[0].ln() / 2.0_f64.ln(),
        Function::Abs => arguments[0].abs(),
        Function::Acos => arguments[0].acos(),
        Function::Asin => arguments[0].asin(),
        Function::Atan => arguments[0].atan(),
        Function::Cbrt => arguments[0].cbrt(),
        Function::Ceil => arguments[0].ceil(),
        Function::Floor => arguments[0].floor(),
        Function::Sinh => arguments[0].sinh(),
        Function::Sqrt => arguments[0].sqrt(),
        Function::Tanh => arguments[0].tanh(),
        Function::Cosh => arguments[0].cosh(),
        Function::Pow => arguments[0].powf(arguments[1]),
        Function::Exp => arguments[0].exp(),
        Function::Expm1 => arguments[0].exp_m1(),
        // exp4j 的 signum 是三分支实现：NaN 落入 else 返回 0。
        Function::Signum => {
            let operand = arguments[0];
            if operand > 0.0 {
                1.0
            } else if operand < 0.0 {
                -1.0
            } else {
                0.0
            }
        }
    };
    stack.push(value);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::EvalError;
    use super::PHI;
    use super::evaluate;
    use crate::expression::parser::Function;
    use crate::expression::parser::parse;

    /// 解析并求值表达式，解析失败视为测试缺陷。
    ///
    /// 形参 `expression`：表达式文本。
    fn eval(expression: &str) -> Result<f64, EvalError> {
        let tokens = parse(expression).expect("测试表达式应可解析");
        evaluate(&tokens)
    }

    #[test]
    fn should_evaluate_constants_and_arithmetic() {
        assert_eq!(eval("1+2*3"), Ok(7.0));
        assert_eq!(eval("(1+2)*3"), Ok(9.0));
        assert_eq!(eval("2^3^2"), Ok(512.0));
        assert_eq!(eval("-2^2"), Ok(-4.0));
        assert_eq!(eval("2--3"), Ok(5.0));
        assert_eq!(eval("7%3"), Ok(1.0));
        assert_eq!(eval("7%-3"), Ok(1.0));
        assert_eq!(eval("2pi"), Ok(2.0 * std::f64::consts::PI));
        assert_eq!(eval("e"), Ok(std::f64::consts::E));
        assert_eq!(eval("φ"), Ok(PHI));
        assert_eq!(eval("π"), Ok(std::f64::consts::PI));
    }

    #[test]
    fn should_evaluate_builtin_functions() {
        assert_eq!(eval("sin(0)"), Ok(0.0));
        assert_eq!(eval("sqrt(16)"), Ok(4.0));
        assert_eq!(eval("pow(2,3)"), Ok(8.0));
        assert_eq!(eval("log10(1000)"), Ok(3.0));
        assert_eq!(eval("abs(-5)"), Ok(5.0));
        assert_eq!(eval("ceil(2.1)"), Ok(3.0));
        assert_eq!(eval("floor(-0.5)"), Ok(-1.0));
        assert_eq!(eval("signum(-3)"), Ok(-1.0));
        assert_eq!(eval("sin(1)"), Ok(1.0_f64.sin()));
        assert_eq!(eval("cos(1)"), Ok(1.0_f64.cos()));
        assert_eq!(eval("tan(1)"), Ok(1.0_f64.tan()));
        assert_eq!(eval("log(2)"), Ok(2.0_f64.ln()));
        assert_eq!(eval("log2(3)"), Ok(3.0_f64.ln() / 2.0_f64.ln()));
        assert_eq!(eval("exp(1)"), Ok(1.0_f64.exp()));
    }

    #[test]
    fn should_propagate_non_finite_results_like_java() {
        assert!(eval("sqrt(-1)").is_ok_and(f64::is_nan));
        assert_eq!(eval("log(0)"), Ok(f64::NEG_INFINITY));
        assert_eq!(eval("1e400"), Ok(f64::INFINITY));
        assert_eq!(eval("2^1024"), Ok(f64::INFINITY));
        // exp4j 的 signum(NaN) 返回 0。
        assert_eq!(eval("signum(sqrt(-1))"), Ok(0.0));
    }

    #[test]
    fn should_reject_division_and_modulo_by_zero() {
        assert_eq!(eval("1/0"), Err(EvalError::DivisionByZero));
        assert_eq!(eval("1%0"), Err(EvalError::DivisionByZero));
        let tokens = [
            super::super::parser::Token::Number(0.0),
            super::super::parser::Token::Function(Function::Cot),
        ];
        assert_eq!(evaluate(&tokens), Err(EvalError::DivisionByZero));
    }

    #[test]
    fn should_reject_unset_variables_and_bad_arity() {
        assert_eq!(eval("a+1"), Err(EvalError::UnsetVariable));
        assert_eq!(eval("sin()"), Err(EvalError::NotEnoughOperands));
        assert_eq!(eval("pow(2)"), Err(EvalError::NotEnoughOperands));
        assert_eq!(eval("pow(2,3,4)"), Err(EvalError::TrailingOperands));
        assert_eq!(eval("sin(1,2)"), Err(EvalError::TrailingOperands));
    }
}
