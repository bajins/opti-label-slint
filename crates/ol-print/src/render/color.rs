//! 模板颜色字符串到 RGBA 的解析。
//!
//! 核心逻辑：逐行对齐源 `AutoPrintUtil.getPlainColor`——空串、`null`、`normal` 以及长度
//! 非 4/7 的值一律视为黑色；7 位按 `#RRGGBB` 取第 2–7 位、4 位按 `#RGB` 每位重复展开为
//! 两位；源不校验 `#` 前缀、也不支持带 alpha 的 `#AARRGGBB`（9 位按长度兜底黑）。
//! 设计意图：颜色解析是纯函数，绘制项生成与两种坐标模式共用；源在非法十六进制/负值时抛
//! `NumberFormatException`/`IllegalArgumentException` 中止整份模板渲染，Rust 按库层不 panic
//! 约定告警一次并降级为黑色，差异登记于 parity。

use std::sync::Once;

use tracing::warn;

use crate::render::plan::Rgba;

/// 不透明黑色（源 `Color.black`，alpha 固定 255）。
pub(crate) const BLACK: Rgba = [0, 0, 0, 255];

/// 非法颜色告警去重：同一进程只提示一次，避免逐组件刷屏。
static WARN_INVALID_COLOR: Once = Once::new();

/// 把模板颜色字符串解析为 RGBA。
///
/// 形参 `value`：模板中的颜色文本（源包装类型已按空串展开）。
///
/// 返回颜色；当前实现恒为 `Some`（源 `getPlainColor` 对任意输入都给出颜色），`Option`
/// 保留调用方可按「未配置」语义自行兜底。非法十六进制值告警一次并返回黑色。
pub fn color_from_str(value: &str) -> Option<Rgba> {
    if value.is_empty() || value == "null" || value == "normal" {
        return Some(BLACK);
    }
    // 源用 Java `String.length()`/`charAt` 的 UTF-16 码元语义，这里保持同口径。
    let units: Vec<u16> = value.encode_utf16().collect();
    let parsed = match units.len() {
        7 => parse_hex_pair(&units[1..3])
            .zip(parse_hex_pair(&units[3..5]))
            .zip(parse_hex_pair(&units[5..7]))
            .map(|((r, g), b)| [r, g, b, 255]),
        4 => parse_hex_digit(units[1])
            .zip(parse_hex_digit(units[2]))
            .zip(parse_hex_digit(units[3]))
            .map(|((r, g), b)| [r * 17, g * 17, b * 17, 255]),
        // 长度非 4/7：源保留初始 r=g=b=0，即黑色（无告警）。
        _ => Some(BLACK),
    };
    match parsed {
        Some(color) => Some(color),
        None => {
            WARN_INVALID_COLOR.call_once(|| {
                warn!("颜色值非法，按黑色降级：{value}");
            });
            Some(BLACK)
        }
    }
}

/// 解析 UTF-16 码元切片为两位十六进制字节。
///
/// 形参 `units`：恰好两个 UTF-16 码元（含可能的符号位，与 Java `Integer.parseInt` 的
/// `+` 前缀容忍一致）；孤立代理按替换字符处理并解析失败。
fn parse_hex_pair(units: &[u16]) -> Option<u8> {
    let text = String::from_utf16_lossy(units);
    u8::from_str_radix(&text, 16).ok()
}

/// 解析单个十六进制数字（4 位 `#RGB` 形式）。
///
/// 形参 `unit`：一个 UTF-16 码元。
fn parse_hex_digit(unit: u16) -> Option<u8> {
    char::from_u32(u32::from(unit))
        .and_then(|ch| ch.to_digit(16))
        .and_then(|value| u8::try_from(value).ok())
}

#[cfg(test)]
mod tests {
    use super::{color_from_str, parse_hex_digit, parse_hex_pair};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tracing::span::{Attributes, Id, Record};
    use tracing::subscriber::with_default;
    use tracing::{Event, Level, Metadata, Subscriber};

    #[test]
    fn should_parse_colors_like_source() {
        assert_eq!(color_from_str(""), Some([0, 0, 0, 255]));
        assert_eq!(color_from_str("null"), Some([0, 0, 0, 255]));
        assert_eq!(color_from_str("normal"), Some([0, 0, 0, 255]));
        assert_eq!(color_from_str("#FFF"), Some([255, 255, 255, 255]));
        assert_eq!(color_from_str("#aBc"), Some([0xAA, 0xBB, 0xCC, 255]));
        assert_eq!(color_from_str("#123456"), Some([0x12, 0x34, 0x56, 255]));
        // 源不校验前缀，7 位值从第 2 个字符开始解析。
        assert_eq!(color_from_str("1234567"), Some([0x23, 0x45, 0x67, 255]));
        // 9 位 alpha 形式源不支持 → 黑；非法十六进制 → 黑。
        assert_eq!(color_from_str("#FF112233"), Some([0, 0, 0, 255]));
        assert_eq!(color_from_str("#GGGGGG"), Some([0, 0, 0, 255]));
        assert_eq!(color_from_str("#12G"), Some([0, 0, 0, 255]));
        // Java `Integer.parseInt` 容忍正号：`#+1FF00` 的红色分量为 1。
        assert_eq!(color_from_str("#+1FF00"), Some([1, 255, 0, 255]));
    }

    #[test]
    fn should_parse_hex_helpers() {
        assert_eq!(parse_hex_pair(&[b'f' as u16, b'F' as u16]), Some(0xFF));
        assert_eq!(parse_hex_pair(&[b'+' as u16, b'1' as u16]), Some(1));
        assert_eq!(parse_hex_pair(&[b'-' as u16, b'1' as u16]), None);
        assert_eq!(parse_hex_pair(&[b'g' as u16, b'0' as u16]), None);
        assert_eq!(parse_hex_digit(b'9' as u16), Some(9));
        assert_eq!(parse_hex_digit(b'A' as u16), Some(10));
        assert_eq!(parse_hex_digit(b'z' as u16), None);
        // 孤立代理无法转为字符，解析失败。
        assert_eq!(parse_hex_digit(0xD800), None);
        // 非 BMP 字符在 4 位形式中占两个码元，长度判定走兜底分支。
        assert_eq!(color_from_str("#😀"), Some([0, 0, 0, 255]));
    }

    /// 只统计 WARN 事件的极简 subscriber。
    struct WarnCounter(Arc<AtomicUsize>);

    impl Subscriber for WarnCounter {
        fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _span: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }

        fn record(&self, _span: &Id, _values: &Record<'_>) {}

        fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

        fn event(&self, event: &Event<'_>) {
            if *event.metadata().level() == Level::WARN {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        fn enter(&self, _span: &Id) {}

        fn exit(&self, _span: &Id) {}
    }

    #[test]
    fn should_warn_once_for_invalid_color() {
        let counter = Arc::new(AtomicUsize::new(0));
        let subscriber = WarnCounter(Arc::clone(&counter));
        with_default(subscriber, || {
            // 进程级 Once：同一测试进程内其他用例可能已触发过告警，首次调用后断言基数不变。
            let before = counter.load(Ordering::SeqCst);
            let _ = color_from_str("#ZZZZZZ");
            let after_first = counter.load(Ordering::SeqCst);
            let _ = color_from_str("#YYYYYY");
            let after_second = counter.load(Ordering::SeqCst);
            assert!(after_first - before <= 1, "首次非法颜色至多告警一次");
            assert_eq!(after_second, after_first, "后续非法颜色不再告警");
        });
    }
}
