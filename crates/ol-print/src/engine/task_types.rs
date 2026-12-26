//! 打印任务与连接测试的线协议类型。
//!
//! 核心逻辑：对齐源 `PrintTaskStatus`、`PrintTaskResult` 与 `ConnectTestResult` 的
//! Jackson 序列化形态——字段名驼峰、枚举输出大写枚举名、null 字段保留输出、
//! 缺失任务的 `taskId`/`resultMsg` 为 `null`（Rust 用 `Option<String>` 表示）。

use serde::Deserialize;
use serde::Serialize;

/// 打印任务状态枚举（对齐源 `PrintTaskStatus`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PrintTaskStatus {
    /// 待处理：已提交至任务管理器，尚未被消费者取出执行。
    #[serde(rename = "PENDING")]
    Pending,
    /// 打印中：消费者已取出任务并开始执行打印。
    #[serde(rename = "RUNNING")]
    Running,
    /// 成功：打印完成且无异常。
    #[serde(rename = "SUCCESS")]
    Success,
    /// 失败：打印过程出现异常或部分数据失败。
    #[serde(rename = "FAIL")]
    Fail,
}

impl PrintTaskStatus {
    /// 返回状态的中文描述（逐字对齐源枚举 `getDescription()`）。
    pub fn description(self) -> &'static str {
        match self {
            Self::Pending => "待处理",
            Self::Running => "打印中",
            Self::Success => "成功",
            Self::Fail => "失败",
        }
    }
}

/// 打印任务结果 DTO（对齐源 `PrintTaskResult`）。
///
/// `createTime`/`finishTime` 为 epoch 毫秒；`finishTime` 未完成时为 0；
/// `taskId` 与 `resultMsg` 缺失时序列化为 `null`（对齐 Jackson 默认包含 null 字段）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrintTaskResult {
    /// 任务 ID（32 位十六进制，全局唯一）；任务不存在时为 `None`（序列化为 `null`）。
    #[serde(rename = "taskId")]
    pub task_id: Option<String>,
    /// 任务状态。
    pub status: PrintTaskStatus,
    /// 结果消息：成功时为成功提示，失败时为错误描述，可为 `None`（序列化为 `null`）。
    #[serde(rename = "resultMsg")]
    pub result_msg: Option<String>,
    /// 任务创建时间（epoch 毫秒）。
    #[serde(rename = "createTime")]
    pub create_time: i64,
    /// 任务完成时间（epoch 毫秒），未完成时为 0。
    #[serde(rename = "finishTime")]
    pub finish_time: i64,
}

impl PrintTaskResult {
    /// 构造「任务不存在」结果：`taskId=null`、`FAIL`、`任务不存在`、时间戳均为 0。
    ///
    /// 对齐源 `PrintController.queryTaskStatus` 在 `PrintTaskManager.query` 返回 null 时
    /// `new PrintTaskResult()` + `setStatus(FAIL)` + `setResultMsg("任务不存在")` 的响应。
    pub fn missing() -> Self {
        Self {
            task_id: None,
            status: PrintTaskStatus::Fail,
            result_msg: Some("任务不存在".to_owned()),
            create_time: 0,
            finish_time: 0,
        }
    }
}

/// 连接测试响应 DTO（对齐源 `ConnectTestResult`）。
///
/// `current_time` 为服务器当前时间，格式按源 Spring Boot Jackson 实测的
/// `java.util.Date` ISO-8601 输出（UTC、毫秒、`Z` 结尾，如 `2026-01-02T03:04:05.000Z`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectTestResult {
    /// 提示消息（源端点固定为 `connect succeed`）。
    pub msg: String,
    /// 连接状态标志（`y` 表示成功）。
    pub state: String,
    /// 服务器当前时间（Java `Date` 序列化文本）。
    #[serde(rename = "currentTime")]
    pub current_time: String,
}

#[cfg(test)]
mod tests {
    use super::{ConnectTestResult, PrintTaskResult, PrintTaskStatus};
    use serde_json::json;

    #[test]
    fn should_serialize_task_status_as_uppercase_enum_names() {
        let cases = [
            (PrintTaskStatus::Pending, "PENDING", "待处理"),
            (PrintTaskStatus::Running, "RUNNING", "打印中"),
            (PrintTaskStatus::Success, "SUCCESS", "成功"),
            (PrintTaskStatus::Fail, "FAIL", "失败"),
        ];
        for (status, wire_name, description) in cases {
            assert_eq!(serde_json::to_value(status).unwrap(), json!(wire_name));
            let parsed: PrintTaskStatus =
                serde_json::from_value(json!(wire_name)).expect("大写枚举名应可反序列化");
            assert_eq!(parsed, status);
            assert_eq!(status.description(), description);
        }
        assert!(serde_json::from_value::<PrintTaskStatus>(json!("pending")).is_err());
    }

    #[test]
    fn should_serialize_task_result_with_camel_case_and_null_fields() {
        let result = PrintTaskResult {
            task_id: Some("abc".to_owned()),
            status: PrintTaskStatus::Running,
            result_msg: None,
            create_time: 1000,
            finish_time: 0,
        };
        let value = serde_json::to_value(&result).unwrap();
        assert_eq!(
            value,
            json!({
                "taskId": "abc",
                "status": "RUNNING",
                "resultMsg": null,
                "createTime": 1000,
                "finishTime": 0
            })
        );
        let parsed: PrintTaskResult = serde_json::from_value(value).expect("任务结果应可反序列化");
        assert_eq!(parsed, result);
    }

    #[test]
    fn should_build_missing_task_result_like_source_controller() {
        let missing = PrintTaskResult::missing();
        assert_eq!(missing.task_id, None);
        assert_eq!(missing.status, PrintTaskStatus::Fail);
        assert_eq!(missing.result_msg.as_deref(), Some("任务不存在"));
        assert_eq!(missing.create_time, 0);
        assert_eq!(missing.finish_time, 0);
        assert_eq!(
            serde_json::to_value(&missing).unwrap(),
            json!({
                "taskId": null,
                "status": "FAIL",
                "resultMsg": "任务不存在",
                "createTime": 0,
                "finishTime": 0
            })
        );
    }

    #[test]
    fn should_serialize_connect_test_result_with_measured_date_format() {
        let result = ConnectTestResult {
            msg: "connect succeed".to_owned(),
            state: "y".to_owned(),
            current_time: "2026-01-02T03:04:05.000Z".to_owned(),
        };
        let value = serde_json::to_value(&result).unwrap();
        assert_eq!(
            value,
            json!({
                "msg": "connect succeed",
                "state": "y",
                "currentTime": "2026-01-02T03:04:05.000Z"
            })
        );
        let parsed: ConnectTestResult =
            serde_json::from_value(value).expect("连接测试结果应可反序列化");
        assert_eq!(parsed, result);
    }
}
