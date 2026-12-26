//! 打印 REST 契约：连接测试、执行打印、打印机列表与任务状态。
//!
//! 核心逻辑逐字对齐源 `PrintController`：
//! - `GET /api/print/connect-test` 返回 `connect succeed` / `y` 与服务器当前时间；
//! - `POST /api/print/execute` 把请求交给执行端口，同步模式成功后按非空 `ocrNo` 回写
//!   识别日志打印时间（回写失败仅警告，不影响响应）；业务错误保持 HTTP 200 并透传
//!   打印包错误码（4001/2461/2462/5000），系统异常记录日志后固定 HTTP 500 +
//!   `50000/服务器内部错误`，不向外泄露诊断细节；
//! - 请求体不可读（空 body/非 JSON/非对象/字段类型不匹配/JSON `null`）对齐源 Spring
//!   `HttpMessageNotReadableException` → HTTP 400 + `40002/请求体无效`（JSON `null` 在
//!   required `@RequestBody` 阶段即被判定为缺失请求体，控制器 `Objects.requireNonNull`
//!   仅在直接调用方法时可达）；
//! - `GET /api/print/printers` 返回打印机名称列表；
//! - `GET /api/print/tasks/{taskId}/status` 查询任务快照，不存在时返回
//!   `taskId=null`、`FAIL`、`任务不存在`、时间戳 0 的固定结构。
//!
//! 设计意图：所有同步端口经阻塞线程池执行，避免数据库/打印机枚举阻塞 tokio 工作线程；
//! 打印路由单独设置 64 MiB 请求体上限，覆盖模板直传等大载荷场景。

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use ol_core::error::{ApiResult, BusinessCode};
use ol_print::engine::{
    ConnectTestResult, MAX_REQUEST_BODY_BYTES, PrintError, PrintRequest, PrintTaskResult,
};
use serde_json::Value;
use tracing::{debug, error, warn};

use crate::state::{PrintApiState, run_blocking};

/// 组装打印 REST 路由，并设置 64 MiB 请求体上限。
pub fn routes() -> Router<Arc<PrintApiState>> {
    Router::new()
        .route("/api/print/connect-test", get(connect_test))
        .route("/api/print/execute", post(execute))
        .route("/api/print/printers", get(printers))
        .route("/api/print/tasks/{taskId}/status", get(task_status))
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BODY_BYTES))
}

/// 构造连接测试结果，REST 与 WebSocket 共用固定文案与注入的当前时间。
///
/// 形参 `state`：打印服务共享状态（读取其当前时间提供器）。
pub(crate) fn connect_test_result(state: &PrintApiState) -> ConnectTestResult {
    ConnectTestResult {
        msg: "connect succeed".to_owned(),
        state: "y".to_owned(),
        current_time: (state.now)(),
    }
}

/// 执行打印并返回结果消息；同步模式成功后回写识别日志打印时间。
///
/// 形参 `state`：打印服务共享状态；
/// 形参 `request`：已解析的打印请求（由执行端口消费）。
pub(crate) async fn execute_and_mark(
    state: &PrintApiState,
    request: PrintRequest,
) -> Result<String, PrintError> {
    // 执行端口消费请求，先把模式与识别号取出，供成功后的回写判定使用。
    let sync_mode = request.is_sync_mode();
    let ocr_no = request.ocr_no.clone().filter(|no| !no.is_empty());
    let executor = Arc::clone(&state.executor);
    let outcome = run_blocking(move || Ok(executor.execute(request)))
        .await
        .map_err(|error| PrintError::system(error.to_string()))?;
    let result = outcome?;
    if sync_mode && let Some(ocr_no) = ocr_no {
        let marker = Arc::clone(&state.marker);
        let marked = run_blocking(move || {
            marker.mark_printed(&ocr_no);
            Ok(())
        })
        .await;
        if let Err(error) = marked {
            warn!("回写打印时间失败: {error}");
        }
    }
    Ok(result)
}

/// 连接测试端点。
///
/// 形参 `state`：打印服务共享状态。
async fn connect_test(
    State(state): State<Arc<PrintApiState>>,
) -> Json<ApiResult<ConnectTestResult>> {
    Json(ApiResult::ok(connect_test_result(&state)))
}

/// 执行打印端点：不可读请求体（含 JSON `null`）400，其余交给执行端口。
///
/// 形参 `state`：打印服务共享状态；
/// 形参 `body`：原始 JSON 请求体。
async fn execute(
    State(state): State<Arc<PrintApiState>>,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let request = match body {
        Err(rejection) => return rejection_response(rejection),
        Ok(Json(value)) => match serde_json::from_value::<PrintRequest>(value) {
            Ok(request) => request,
            Err(error) => {
                debug!("打印执行请求体解析失败: {error}");
                return invalid_body_response();
            }
        },
    };
    match execute_and_mark(&state, request).await {
        Ok(result) => Json(ApiResult::ok(result)).into_response(),
        // 业务异常保持 HTTP 200，透传打印包错误码与文案。
        Err(PrintError::Business { code, message }) => {
            Json(ApiResult::<()>::fail_code(code, message)).into_response()
        }
        Err(PrintError::System(detail)) => {
            error!("打印执行系统异常: {detail}");
            internal_error_response()
        }
    }
}

/// 查询系统打印机名称列表。
///
/// 形参 `state`：打印服务共享状态。
async fn printers(State(state): State<Arc<PrintApiState>>) -> Response {
    let executor = Arc::clone(&state.executor);
    match run_blocking(move || Ok(executor.printer_names())).await {
        Ok(names) => Json(ApiResult::ok(names)).into_response(),
        Err(error) => {
            error!("打印机列表查询失败: {error}");
            internal_error_response()
        }
    }
}

/// 查询打印任务状态；任务不存在时返回固定失败结构。
///
/// 形参 `state`：打印服务共享状态；
/// 形参 `task_id`：路径中的任务 ID。
async fn task_status(
    State(state): State<Arc<PrintApiState>>,
    Path(task_id): Path<String>,
) -> Response {
    let tasks = Arc::clone(&state.tasks);
    match run_blocking(move || Ok(tasks.query(&task_id))).await {
        Ok(result) => {
            let result = result.unwrap_or_else(PrintTaskResult::missing);
            Json(ApiResult::ok(result)).into_response()
        }
        Err(error) => {
            error!("打印任务状态查询失败: {error}");
            internal_error_response()
        }
    }
}

/// 把 JSON 提取拒绝映射为统一响应：超限回 413，其余回 400/40002。
///
/// 形参 `rejection`：Axum JSON 提取拒绝。
fn rejection_response(rejection: JsonRejection) -> Response {
    debug!("打印执行请求体不可读: {rejection}");
    let status = if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
        StatusCode::PAYLOAD_TOO_LARGE
    } else {
        StatusCode::BAD_REQUEST
    };
    (
        status,
        Json(ApiResult::<String>::fail(
            BusinessCode::InvalidBody,
            BusinessCode::InvalidBody.default_message(),
        )),
    )
        .into_response()
}

/// 构造请求体无效响应（HTTP 400 + 40002/请求体无效）。
fn invalid_body_response() -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(ApiResult::<()>::fail(
            BusinessCode::InvalidBody,
            BusinessCode::InvalidBody.default_message(),
        )),
    )
        .into_response()
}

/// 构造内部错误响应（HTTP 500 + 50000/服务器内部错误），不暴露诊断细节。
fn internal_error_response() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ApiResult::<()>::fail(
            BusinessCode::InternalError,
            BusinessCode::InternalError.default_message(),
        )),
    )
        .into_response()
}
