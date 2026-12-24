//! Java 浮点数值语义：`Float.toString` / `Double.toString`、`BigDecimalUtil` 的四则与舍入、
//! 以及 `Math.round(float)`。
//!
//! 核心逻辑：
//! - 文本表示先取 Rust 的最短往返数字；当最短数字只有一位时，按 Java 规范把候选集扩大到
//!   「长度 1 或 2 且能往返」的十进制并选最接近者（例如单精度最小次正规数输出 `1.4E-45`，
//!   而不是 `1.0E-45`）。随后按 Java 阈值排版：科学指数在 `[-3, 7)` 内用普通小数，
//!   否则用 `d.dddE±n` 科学计数（小数部分至少一位）。
//! - 四则运算先把操作数经 `Float.toString` 转成十进制文本，再交给 `BigDecimal` 精确计算，
//!   最后按 Java `BigDecimal.floatValue()` 的正确舍入语义回落到 `f32`；不使用裸 `f32`
//!   四则，避免二进制误差偏离源实现。
//!
//! 设计意图：打印指令中的坐标、缩放与数值展示必须与源 Java 逐字对齐，因此所有 Java
//! 数值语义都收敛在本模块，生成器与服务层不得自行用 Rust `round()` 或裸浮点运算替代。

use bigdecimal::BigDecimal;
use bigdecimal::RoundingMode;
use thiserror::Error;

/// 默认除法保留小数位数，对齐源 `BigDecimalUtil.DEF_DIV_SCALE`。
pub const DEFAULT_DIV_SCALE: i32 = 10;

/// 精确十进制运算错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum FloatDecError {
    /// 除数为 0（含 `-0.0`），对齐源 `BigDecimalUtil.div` 抛出的
    /// `IllegalArgumentException("除数不能为0")`。
    #[error("除数不能为0")]
    DivideByZero,
}

/// 按 Java `Float.toString(float)` 规则格式化单精度浮点数。
///
/// 形参 `value`：待格式化的单精度值。
pub fn java_float_to_string(value: f32) -> String {
    java_to_string(value)
}

/// 按 Java `Double.toString(double)` 规则格式化双精度浮点数。
///
/// 形参 `value`：待格式化的双精度值。
pub fn java_double_to_string(value: f64) -> String {
    java_to_string(value)
}

/// 按 Java `BigDecimalUtil.add` 语义精确相加。
///
/// 与源一致：两侧先经 `Float.toString` 转十进制再相加，避免隐含的 float→double 精度噪声。
/// 非有限值无法构造 `BigDecimal`（源实现会抛 `NumberFormatException`），此处回退为
/// IEEE 原生加法结果，不 panic。
///
/// 形参 `value1`：被加数；
/// 形参 `value2`：加数。
pub fn add(value1: f32, value2: f32) -> f32 {
    match (to_decimal(value1), to_decimal(value2)) {
        (Some(left), Some(right)) => decimal_to_f32(&(left + right)),
        _ => value1 + value2,
    }
}

/// 按 Java `BigDecimalUtil.sub` 语义精确相减。
///
/// 非有限值的处理同 [`add`]：源实现抛 `NumberFormatException`，此处回退为 IEEE 原生减法。
///
/// 形参 `value1`：被减数；
/// 形参 `value2`：减数。
pub fn sub(value1: f32, value2: f32) -> f32 {
    match (to_decimal(value1), to_decimal(value2)) {
        (Some(left), Some(right)) => decimal_to_f32(&(left - right)),
        _ => value1 - value2,
    }
}

/// 按 Java `BigDecimalUtil.mul` 语义精确相乘。
///
/// 非有限值的处理同 [`add`]：源实现抛 `NumberFormatException`，此处回退为 IEEE 原生乘法。
///
/// 形参 `value1`：被乘数；
/// 形参 `value2`：乘数。
pub fn mul(value1: f32, value2: f32) -> f32 {
    match (to_decimal(value1), to_decimal(value2)) {
        (Some(left), Some(right)) => decimal_to_f32(&(left * right)),
        _ => value1 * value2,
    }
}

/// 按 Java `BigDecimalUtil.div(value1, value2, scale)` 语义精确相除（HALF_UP）。
///
/// 调用方（分页与坐标换算）的分母恒为 `effective_scale() >= 1`；出现除零错误视为内部缺陷，
/// 应转为 `AppError::internal("除数不能为0")`，不得静默返回 NaN。
///
/// 形参 `dividend`：被除数；
/// 形参 `divisor`：除数，为 0（含 `-0.0`）时返回 [`FloatDecError::DivideByZero`]；
/// 形参 `scale`：保留的小数位数，源默认值为 [`DEFAULT_DIV_SCALE`]。
pub fn div(dividend: f32, divisor: f32, scale: i32) -> Result<f32, FloatDecError> {
    if divisor == 0.0 {
        return Err(FloatDecError::DivideByZero);
    }
    match (to_decimal(dividend), to_decimal(divisor)) {
        (Some(left), Some(right)) => {
            // 源 divide(b2, scale, RoundingMode.HALF_UP)：商按半进位保留 scale 位小数。
            let quotient = (left / right).with_scale_round(i64::from(scale), RoundingMode::HalfUp);
            Ok(decimal_to_f32(&quotient))
        }
        // 非有限输入无法构造 BigDecimal（源抛 NumberFormatException），按 IEEE 语义返回。
        _ => Ok(dividend / divisor),
    }
}

/// 按 Java `BigDecimalUtil.round(value, scale)` 语义四舍五入（HALF_UP）。
///
/// 源实现为 `new BigDecimal(Float.toString(value)).setScale(scale, HALF_UP).floatValue()`，
/// 因此先取十进制文本再舍入，负数按「远离零」进位（如 `-1.25` 保留一位为 `-1.3`）。
///
/// 形参 `value`：待舍入的单精度值；
/// 形参 `scale`：保留的小数位数，可为负（按十的幂舍入）。
pub fn round_half_up(value: f32, scale: i32) -> f32 {
    match to_decimal(value) {
        Some(decimal) => {
            decimal_to_f32(&decimal.with_scale_round(i64::from(scale), RoundingMode::HalfUp))
        }
        // 非有限值在源实现中抛 NumberFormatException，这里原样返回。
        None => value,
    }
}

/// 对齐 Java `Math.round(float)`：取最接近的 `int`，`.5` 向正无穷进位，越界饱和到 `int` 边界。
///
/// 语义与 JDK 实现一致（按 JDK `Math.round` 的位运算路径）：`NaN → 0`；`+Infinity` 或
/// 超出 `i32::MAX` → `i32::MAX`；`-Infinity` 或低于 `i32::MIN` → `i32::MIN`。
/// 采用 JDK 的位运算而非朴素 `floor(value + 0.5f)`：当 `|value| >= 2^23` 时 f32 已是整数，
/// 朴素写法会因 `value + 0.5f` 的「就近取偶」把奇整数抬高（如 `16777215.0` 得 16777216），
/// 而 Java 返回 `16777215`。
///
/// 形参 `value`：待取整的单精度值。
pub fn java_round(value: f32) -> i32 {
    let bits = value.to_bits();
    let biased_exponent = ((bits & 0x7F80_0000) >> 23) as i32;
    // JDK 以 149 = 有效位数 - 2 + 指数偏移 作为移位基数；shift ∈ [0, 32) 时 ulp ∈ [2^-32, 1)。
    let shift = 149 - biased_exponent;
    if (0..32).contains(&shift) {
        // r 等于 value / ulp（含隐含位），负数取反；移位后完成「floor(value + 0.5)」。
        let mut significand = ((bits & 0x007F_FFFF) | 0x0080_0000) as i32;
        if bits & 0x8000_0000 != 0 {
            significand = -significand;
        }
        ((significand >> shift) + 1) >> 1
    } else {
        // 其余情形对齐 Java `(int)` 强制转换：NaN→0、越界饱和、向零截断
        // （shift < 0 表示 |value| >= 2^23 且 f32 为整数，截断即取值本身）。
        value as i32
    }
}

/// 单精度/双精度共享的 Java 十进制短表示能力。
trait JavaFloat: Copy {
    /// 是否为 NaN。
    fn is_nan(self) -> bool;
    /// 是否为无穷（正负均可）。
    fn is_infinite(self) -> bool;
    /// 符号位是否为负（含 `-0.0`）。
    fn is_sign_negative(self) -> bool;
    /// 是否等于零（含 `-0.0`）。
    fn is_zero(self) -> bool;
    /// 取绝对值。
    fn abs(self) -> Self;
    /// 判断 IEEE 位模式是否一致，用于候选十进制的往返校验。
    fn same_bits(self, other: Self) -> bool;
    /// 按正确舍入解析十进制文本（对齐 Java `Float.parseFloat` / `Double.parseDouble`）。
    fn parse_decimal(text: &str) -> Option<Self>;
    /// 精确转为十进制；NaN/无穷无法表示时返回 `None`。
    fn to_exact_decimal(self) -> Option<BigDecimal>;
    /// 生成 Rust 最短往返科学计数文本（形如 `1.2345e-7`）。
    fn shortest_scientific(self) -> String;
    /// 把十进制值按 Java `BigDecimal.floatValue()` / `doubleValue()` 正确舍入。
    fn from_exact_decimal(value: &BigDecimal) -> Self;
}

impl JavaFloat for f32 {
    fn is_nan(self) -> bool {
        f32::is_nan(self)
    }

    fn is_infinite(self) -> bool {
        f32::is_infinite(self)
    }

    fn is_sign_negative(self) -> bool {
        f32::is_sign_negative(self)
    }

    fn is_zero(self) -> bool {
        self == 0.0
    }

    fn abs(self) -> Self {
        f32::abs(self)
    }

    fn same_bits(self, other: Self) -> bool {
        self.to_bits() == other.to_bits()
    }

    fn parse_decimal(text: &str) -> Option<Self> {
        text.parse::<f32>().ok()
    }

    fn to_exact_decimal(self) -> Option<BigDecimal> {
        BigDecimal::try_from(self).ok()
    }

    fn shortest_scientific(self) -> String {
        format!("{self:e}")
    }

    fn from_exact_decimal(value: &BigDecimal) -> Self {
        decimal_to_f32(value)
    }
}

impl JavaFloat for f64 {
    fn is_nan(self) -> bool {
        f64::is_nan(self)
    }

    fn is_infinite(self) -> bool {
        f64::is_infinite(self)
    }

    fn is_sign_negative(self) -> bool {
        f64::is_sign_negative(self)
    }

    fn is_zero(self) -> bool {
        self == 0.0
    }

    fn abs(self) -> Self {
        f64::abs(self)
    }

    fn same_bits(self, other: Self) -> bool {
        self.to_bits() == other.to_bits()
    }

    fn parse_decimal(text: &str) -> Option<Self> {
        text.parse::<f64>().ok()
    }

    fn to_exact_decimal(self) -> Option<BigDecimal> {
        BigDecimal::try_from(self).ok()
    }

    fn shortest_scientific(self) -> String {
        format!("{self:e}")
    }

    fn from_exact_decimal(value: &BigDecimal) -> Self {
        decimal_to_f64(value)
    }
}

/// Java `Float/Double.toString` 的共享实现。
///
/// 形参 `value`：待格式化的浮点值（`f32` 或 `f64`）。
fn java_to_string<T: JavaFloat>(value: T) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-Infinity"
        } else {
            "Infinity"
        }
        .to_owned();
    }
    if value.is_zero() {
        return if value.is_sign_negative() {
            "-0.0"
        } else {
            "0.0"
        }
        .to_owned();
    }
    let (digits, exponent) = shortest_java_decimal(value);
    format_java_decimal(value.is_sign_negative(), &digits, exponent)
}

/// 生成 Java 规范的十进制有效数字与科学指数。
///
/// 形参 `value`：非零有限浮点值。
fn shortest_java_decimal<T: JavaFloat>(value: T) -> (String, i32) {
    let absolute = value.abs();
    let (digits, exponent) = split_scientific(&absolute.shortest_scientific());
    if digits.len() == 1 {
        select_java_decimal(absolute, &digits, exponent)
    } else {
        resolve_java_tie(absolute, digits, exponent)
    }
}

/// 把 Rust 科学计数文本拆为有效数字串与科学指数。
///
/// 形参 `scientific`：`format!("{:e}")` 产出的文本，如 `1.2345e-7`。
fn split_scientific(scientific: &str) -> (String, i32) {
    // Rust 的 `{:e}` 恒给出 `<尾数>e<指数>`；内部不变量失效时按指数 0 兜底，不 panic。
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((scientific, "0"));
    let digits: String = mantissa.chars().filter(|ch| *ch != '.').collect();
    (digits, exponent.parse::<i32>().unwrap_or(0))
}

/// Java 十进制候选及其与浮点精确值的距离。
struct DecimalCandidate {
    /// 候选十进制值与浮点精确值的绝对差。
    distance: BigDecimal,
    /// 有效数字串（首位非零、末位非零）。
    digits: String,
    /// 科学指数（`digits[0] × 10^exponent`）。
    exponent: i32,
    /// 有效数字的整数形式，用于等距时「取偶数有效数字」的判定。
    significand: u32,
}

/// 在「长度 1 或 2 且能往返」的十进制中选取最接近 `value` 的表示。
///
/// Java 规范：最短十进制长度为 1 时，候选集扩大到长度不超过 2 的十进制，取与精确值最接近者；
/// 若两个候选等距，取有效数字为偶数者。例如单精度最小次正规数取 `1.4E-45`（而非 `1.0E-45`），
/// 双精度最小次正规数取 `4.9E-324`（而非 `5.0E-324`）。
///
/// 形参 `value`：正的单/双精度浮点值；
/// 形参 `digits`：最短表示的有效数字（此处恒为一位）；
/// 形参 `exponent`：最短表示的科学指数（`digits[0] × 10^exponent`）。
fn select_java_decimal<T: JavaFloat>(value: T, digits: &str, exponent: i32) -> (String, i32) {
    let fallback = (digits.to_owned(), exponent);
    let Some(exact_value) = value.to_exact_decimal() else {
        return fallback;
    };
    let mut best: Option<DecimalCandidate> = None;
    let mut consider = |significand: u32, candidate_exponent: i32| {
        let text = format!("{significand}e{candidate_exponent}");
        let Some(candidate) = T::parse_decimal(&text) else {
            return;
        };
        // 只有能往返回同一浮点位模式的十进制才属于 Java 规范的候选集 R。
        if !value.same_bits(candidate) {
            return;
        }
        let Ok(candidate_decimal) = text.parse::<BigDecimal>() else {
            return;
        };
        let distance = (&exact_value - &candidate_decimal).abs();
        let candidate_digits = significand.to_string();
        let scientific_exponent = candidate_exponent + candidate_digits.len() as i32 - 1;
        let replace = match &best {
            None => true,
            Some(current) => {
                distance < current.distance
                    || (distance == current.distance
                        && significand.is_multiple_of(2)
                        && !current.significand.is_multiple_of(2))
            }
        };
        if replace {
            best = Some(DecimalCandidate {
                distance,
                digits: candidate_digits,
                exponent: scientific_exponent,
                significand,
            });
        }
    };
    // 一位候选：覆盖最短表示及其相邻指数，保证跨十的幂边界时仍能选到更近的十进制。
    for candidate_exponent in [exponent - 1, exponent, exponent + 1] {
        for significand in 1..=9 {
            consider(significand, candidate_exponent);
        }
    }
    // 两位候选：指数低一到两位，覆盖 1.4E-45、4.9E-324、9.8E-45 等最接近的两位小数。
    for candidate_exponent in [exponent - 2, exponent - 1, exponent] {
        for significand in 10u32..=99 {
            if significand.is_multiple_of(10) {
                continue;
            }
            consider(significand, candidate_exponent);
        }
    }
    best.map_or(fallback, |candidate| (candidate.digits, candidate.exponent))
}

/// 修正最短表示长度不小于 2 时的等距情形：Java 规定取有效数字为偶数的候选。
///
/// Rust 的最短往返算法同样给出最接近的十进制，但等距时选取的候选不保证为偶数有效数字
/// （例如 `f32` 精确值 `45497.3125` 的两个 8 位候选 `45497.312` 与 `45497.313` 等距，
/// Rust 取后者而 Java 取偶数有效数字的前者）。这里只在等距时按 Java 规则切换候选，
/// 非等距时保持 Rust 的最短表示。
///
/// 形参 `value`：正的浮点值；
/// 形参 `digits`：Rust 最短表示的有效数字（长度不小于 2）；
/// 形参 `exponent`：Rust 最短表示的科学指数（`digits[0] × 10^exponent`）。
fn resolve_java_tie<T: JavaFloat>(value: T, digits: String, exponent: i32) -> (String, i32) {
    let Some(exact_value) = value.to_exact_decimal() else {
        return (digits, exponent);
    };
    // 同长度十进制在末位的网格步长：p 位有效数字时为 10^(exponent - p + 1)。
    let grid_exponent = exponent - (digits.len() as i32 - 1);
    let Ok(grid) = format!("1e{grid_exponent}").parse::<BigDecimal>() else {
        return (digits, exponent);
    };
    let Ok(candidate) = format!("{digits}e{grid_exponent}").parse::<BigDecimal>() else {
        return (digits, exponent);
    };
    let magnitude = digits.len();
    let mut best_digits = digits;
    let mut best_distance = (&exact_value - &candidate).abs();
    let mut best_significand_even = is_even_significand(&best_digits);
    for step in [-1i32, 1i32] {
        let neighbor = &candidate + &grid * BigDecimal::from(step);
        // 绝对值路径上不会出现非正值；防御性跳过，避免候选集外推。
        if neighbor <= 0 {
            continue;
        }
        // 只有往返到同一浮点位模式的十进制才属于 Java 规范的候选集 R。
        if !value.same_bits(T::from_exact_decimal(&neighbor)) {
            continue;
        }
        let normalized = neighbor.normalized();
        let (significand, _) = normalized.as_bigint_and_exponent();
        let neighbor_digits = significand.to_string();
        // Java 的候选集 T 只收长度恰好为 p 的十进制；尾随零被规范化后长度会变短。
        if neighbor_digits.len() != magnitude {
            continue;
        }
        let distance = (&exact_value - &neighbor).abs();
        let neighbor_even = is_even_significand(&neighbor_digits);
        let replace = distance < best_distance
            || (distance == best_distance && neighbor_even && !best_significand_even);
        if replace {
            best_distance = distance;
            best_digits = neighbor_digits;
            best_significand_even = neighbor_even;
        }
    }
    (best_digits, exponent)
}

/// 判断十进制有效数字串是否为偶数（末位为 0/2/4/6/8）。
///
/// 形参 `digits`：规范化后的有效数字串（无前导零、无尾随零，恒非空）。
fn is_even_significand(digits: &str) -> bool {
    digits
        .as_bytes()
        .last()
        .is_some_and(|last| (last - b'0').is_multiple_of(2))
}

/// 按 Java 规范排版十进制：科学指数在 `[-3, 7)` 内用普通小数，否则用科学计数。
///
/// 普通小数保留至少一位小数（整数值补 `.0`）；科学计数写作 `d.dddE±n`，有效数字不足两位时
/// 补 `.0`，指数不补零、正指数不带 `+`。
///
/// 形参 `negative`：是否为负值（`-0.0` 已在入口单独处理）；
/// 形参 `digits`：有效数字串（首位非零、末位非零）；
/// 形参 `exponent`：科学指数（`digits[0] × 10^exponent`）。
fn format_java_decimal(negative: bool, digits: &str, exponent: i32) -> String {
    let mut out = String::with_capacity(digits.len() + 8);
    if negative {
        out.push('-');
    }
    if (-3..7).contains(&exponent) {
        if exponent >= 0 {
            let integer_len = exponent as usize + 1;
            if digits.len() <= integer_len {
                out.push_str(digits);
                out.extend(std::iter::repeat_n('0', integer_len - digits.len()));
                out.push_str(".0");
            } else {
                // 已确认整数部分短于有效数字串，切片边界必然合法。
                let (integer_part, fraction_part) = digits.split_at(integer_len);
                out.push_str(integer_part);
                out.push('.');
                out.push_str(fraction_part);
            }
        } else {
            out.push_str("0.");
            out.extend(std::iter::repeat_n('0', (-exponent - 1) as usize));
            out.push_str(digits);
        }
    } else {
        let mut characters = digits.chars();
        if let Some(first) = characters.next() {
            out.push(first);
        }
        out.push('.');
        let rest = characters.as_str();
        if rest.is_empty() {
            out.push('0');
        } else {
            out.push_str(rest);
        }
        out.push('E');
        out.push_str(&exponent.to_string());
    }
    out
}

/// 构造与 `new BigDecimal(Float.toString(value))` 等价的十进制值。
///
/// 形参 `value`：单精度浮点值；非有限值（`NaN`/无穷）返回 `None`，因为 `BigDecimal`
/// 无法表示它们，源实现会抛 `NumberFormatException`。
fn to_decimal(value: f32) -> Option<BigDecimal> {
    java_float_to_string(value).parse::<BigDecimal>().ok()
}

/// 把十进制值渲染为不含指数的普通小数文本（如 `0.3333333333`、`-100`）。
///
/// 形参 `value`：待渲染的十进制值。
fn plain_decimal_text(value: &BigDecimal) -> String {
    let (unscaled, scale) = value.as_bigint_and_exponent();
    let text = unscaled.to_string();
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.as_str()),
    };
    let mut rendered = String::with_capacity(digits.len() + 8);
    if negative {
        rendered.push('-');
    }
    if scale <= 0 {
        rendered.push_str(digits);
        // 负 scale 表示整数尾随零（如 int=1、scale=-2 即 100）。
        rendered.extend(std::iter::repeat_n(
            '0',
            usize::try_from(-scale).unwrap_or(0),
        ));
    } else {
        let scale = usize::try_from(scale).unwrap_or(usize::MAX);
        if digits.len() > scale {
            let (integer_part, fraction_part) = digits.split_at(digits.len() - scale);
            rendered.push_str(integer_part);
            rendered.push('.');
            rendered.push_str(fraction_part);
        } else {
            rendered.push_str("0.");
            rendered.extend(std::iter::repeat_n('0', scale - digits.len()));
            rendered.push_str(digits);
        }
    }
    rendered
}

/// 把十进制值按 Java `BigDecimal.floatValue()` 语义正确舍入为 `f32`。
///
/// Java 的 `floatValue()` 等价于把十进制精确值正确舍入到单精度（小数值走单次 IEEE
/// 除法/乘法的快路径，其余走 `Float.parseFloat(toString())`）。这里先把十进制展开成
/// 普通小数文本，再交给 Rust 的正确舍入解析器，避免先转 `f64` 再截断引入双重舍入。
///
/// 形参 `value`：待转换的十进制值。
fn decimal_to_f32(value: &BigDecimal) -> f32 {
    plain_decimal_text(value).parse::<f32>().unwrap_or(f32::NAN)
}

/// 把十进制值按 Java `BigDecimal.doubleValue()` 语义正确舍入为 `f64`。
///
/// 形参 `value`：待转换的十进制值。
fn decimal_to_f64(value: &BigDecimal) -> f64 {
    plain_decimal_text(value).parse::<f64>().unwrap_or(f64::NAN)
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_DIV_SCALE, FloatDecError, add, div, java_double_to_string, java_float_to_string,
        java_round, mul, round_half_up, sub,
    };

    #[test]
    fn should_round_float_like_java_math_round() {
        assert_eq!(java_round(f32::NAN), 0);
        assert_eq!(java_round(f32::INFINITY), i32::MAX);
        assert_eq!(java_round(f32::NEG_INFINITY), i32::MIN);
        assert_eq!(java_round(2.5), 3);
        assert_eq!(java_round(-2.5), -2);
        assert_eq!(java_round(-0.5), 0);
        assert_eq!(java_round(0.5), 1);
        assert_eq!(java_round(2147483647.4), i32::MAX);
        assert_eq!(java_round(-2147483648.4), i32::MIN);
        // 2^31 以下最大的 f32 仍可精确落入 i32，不应饱和。
        assert_eq!(java_round(2147483520.0), 2147483520);
        assert_eq!(java_round(-2147483520.0), -2147483520);
        assert_eq!(java_round(1.4999999), 1);
        // |value| >= 2^23 时 f32 已是整数：JDK 返回整数本身，不受 +0.5f 就近取偶影响。
        assert_eq!(java_round(16777215.0), 16777215);
        assert_eq!(java_round(-16777215.0), -16777215);
        assert_eq!(java_round(11154453.0), 11154453);
        assert_eq!(java_round(-10923893.0), -10923893);
        // 2^23 以下仍按 .5 向正无穷进位（含负数的算术右移语义）。
        assert_eq!(java_round(8388607.5), 8388608);
        assert_eq!(java_round(-8388607.5), -8388607);
    }

    #[test]
    fn should_follow_java_special_float_spellings() {
        assert_eq!(java_float_to_string(f32::NAN), "NaN");
        assert_eq!(java_float_to_string(f32::INFINITY), "Infinity");
        assert_eq!(java_float_to_string(f32::NEG_INFINITY), "-Infinity");
        assert_eq!(java_float_to_string(0.0), "0.0");
        assert_eq!(java_float_to_string(-0.0), "-0.0");
        assert_eq!(java_double_to_string(f64::NAN), "NaN");
        assert_eq!(java_double_to_string(f64::INFINITY), "Infinity");
        assert_eq!(java_double_to_string(f64::NEG_INFINITY), "-Infinity");
        assert_eq!(java_double_to_string(-0.0), "-0.0");
    }

    #[test]
    fn should_apply_java_minimal_digit_selection() {
        // Java 规范：最短长度为 1 时在长度 1–2 的候选中取最接近者。
        assert_eq!(java_float_to_string(1.4e-45), "1.4E-45");
        assert_eq!(java_float_to_string(2.8e-45), "2.8E-45");
        assert_eq!(java_float_to_string(9.8e-45), "9.8E-45");
        assert_eq!(java_float_to_string(-1.4e-45), "-1.4E-45");
        assert_eq!(java_double_to_string(4.9e-324), "4.9E-324");
        assert_eq!(java_double_to_string(f64::MAX), "1.7976931348623157E308");
        assert_eq!(java_float_to_string(f32::MAX), "3.4028235E38");
        assert_eq!(java_float_to_string(f32::MIN_POSITIVE), "1.1754944E-38");
    }

    #[test]
    fn should_pick_even_significand_on_equidistant_shortest_decimals() {
        // p >= 2 的等距分支：位模式 1_194_441_040 的 f32 精确值为 45497.3125，位于
        // 45497.312 与 45497.313 的中点；Rust 最短表示取后者（奇数有效数字），
        // Java 规范要求取偶数有效数字的前者。用位模式构造以免字面量触发精度告警。
        let tied = f32::from_bits(1_194_441_040);
        assert_eq!(f64::from(tied), 45497.3125);
        assert_eq!(java_float_to_string(tied), "45497.312");
        assert_eq!(java_float_to_string(-tied), "-45497.312");
    }

    #[test]
    fn should_use_java_scientific_thresholds() {
        assert_eq!(java_float_to_string(0.001), "0.001");
        assert_eq!(java_float_to_string(0.0001), "1.0E-4");
        assert_eq!(java_float_to_string(9999999.0), "9999999.0");
        assert_eq!(java_float_to_string(1000000.0), "1000000.0");
        assert_eq!(java_float_to_string(1.0e7), "1.0E7");
        assert_eq!(java_double_to_string(0.001), "0.001");
        assert_eq!(java_double_to_string(1.0e-4), "1.0E-4");
        assert_eq!(java_double_to_string(1.0e7), "1.0E7");
        assert_eq!(java_double_to_string(-2.5), "-2.5");
        assert_eq!(java_float_to_string(-10.0), "-10.0");
    }

    #[test]
    fn should_compute_with_java_big_decimal_semantics() {
        assert_eq!(java_float_to_string(add(0.1, 0.2)), "0.3");
        assert_eq!(java_float_to_string(sub(1.0, 0.9)), "0.1");
        assert_eq!(java_float_to_string(mul(0.1, 0.2)), "0.02");
        assert_eq!(
            java_float_to_string(div(1.0, 3.0, DEFAULT_DIV_SCALE).unwrap()),
            "0.33333334"
        );
        assert_eq!(java_float_to_string(div(1.0, 3.0, 2).unwrap()), "0.33");
        assert_eq!(
            java_float_to_string(div(-1.0, 3.0, DEFAULT_DIV_SCALE).unwrap()),
            "-0.33333334"
        );
        assert_eq!(java_float_to_string(div(5.0, 2.0, 0).unwrap()), "3.0");
        assert_eq!(
            java_float_to_string(div(10.0, 4.0, DEFAULT_DIV_SCALE).unwrap()),
            "2.5"
        );
        assert_eq!(java_float_to_string(round_half_up(1.005, 2)), "1.01");
        assert_eq!(java_float_to_string(round_half_up(2.5, 0)), "3.0");
        assert_eq!(java_float_to_string(round_half_up(-1.25, 1)), "-1.3");
        assert_eq!(
            java_float_to_string(round_half_up(std::f32::consts::PI, 3)),
            "3.142"
        );
    }

    #[test]
    fn should_reject_zero_divisors_like_java() {
        assert_eq!(
            div(1.0, 0.0, DEFAULT_DIV_SCALE),
            Err(FloatDecError::DivideByZero)
        );
        assert_eq!(
            div(1.0, -0.0, DEFAULT_DIV_SCALE),
            Err(FloatDecError::DivideByZero)
        );
        assert_eq!(FloatDecError::DivideByZero.to_string(), "除数不能为0");
    }

    #[test]
    fn should_keep_non_finite_inputs_non_panicking() {
        assert!(add(f32::NAN, 1.0).is_nan());
        assert_eq!(add(f32::INFINITY, 1.0), f32::INFINITY);
        assert_eq!(mul(f32::INFINITY, -2.0), f32::NEG_INFINITY);
        assert!(div(1.0, f32::INFINITY, DEFAULT_DIV_SCALE).unwrap() == 0.0);
        assert!(sub(f32::NAN, f32::NAN).is_nan());
        assert!(round_half_up(f32::NAN, 2).is_nan());
    }
}
