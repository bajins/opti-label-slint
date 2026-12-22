//! Rust 与 Slint 之间的实体/Toast 编号转换。
//!
//! Slint 的 `int` 为 32 位有符号整数，而数据库主键与通知编号分别为 `i64`/`u64`；
//! 所有传给 Slint 的编号都必须经本模块饱和转换，回传编号再还原为有符号主键。

#![allow(dead_code)] // 生产路径由任务 11/12/14/17/19 接入，接入后必须移除本临时 allow。

/// 把数据库实体主键转换为 Slint `int`，超出范围时饱和到边界。
///
/// 形参 `id`：数据库实体主键。
pub fn to_slint_id(id: i64) -> i32 {
    i32::try_from(id).unwrap_or(if id < 0 { i32::MIN } else { i32::MAX })
}

/// 把 Slint 回传的编号还原为数据库实体主键；负数视为无效编号返回 `None`。
///
/// 形参 `id`：Slint 回传的编号。
pub fn from_slint_id(id: i32) -> Option<i64> {
    if id < 0 { None } else { Some(i64::from(id)) }
}

/// 把通知编号转换为 Slint `int`，超出范围时饱和到 `i32::MAX`。
///
/// 形参 `id`：通知编号。
pub fn toast_id_to_slint(id: u64) -> i32 {
    i32::try_from(id).unwrap_or(i32::MAX)
}

#[cfg(test)]
mod tests {
    use super::{from_slint_id, to_slint_id, toast_id_to_slint};

    #[test]
    fn should_saturate_ids_between_rust_and_slint() {
        assert_eq!(to_slint_id(i64::MAX), i32::MAX);
        assert_eq!(to_slint_id(i64::MIN), i32::MIN);
        assert_eq!(to_slint_id(-1), -1);
        assert_eq!(to_slint_id(5), 5);
        assert_eq!(from_slint_id(-1), None);
        assert_eq!(from_slint_id(5), Some(5));
        assert_eq!(from_slint_id(i32::MAX), Some(i64::from(i32::MAX)));
        assert_eq!(toast_id_to_slint(u64::MAX), i32::MAX);
        assert_eq!(toast_id_to_slint(1), 1);
    }
}
