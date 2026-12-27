//! 发现 REST 契约：对端列表、自身信息、手动心跳与模块状态。
//!
//! 核心逻辑逐字对齐源 `DiscoveryController`：类级 `@RequestMapping("/api/discovery")`
//! 未限定方法，四个端点接受任意 HTTP 方法；统一 `ApiResult` 包装；`self` 无自身信息时
//! `data=null`；`heartbeat` 触发所有活跃 Provider 后返回固定文案 `heartbeat triggered`；
//! `status` 返回 `enabled`/`peerCount`/`activeProviders`。
//!
//! 启用条件：源以 `@ConditionalOnProperty(discovery.enabled=true)` 创建控制器 Bean，未启用
//! 时 Spring 默认 404；Rust 由装配层仅在启用时合并本模块路由（等价语义），因此集成测试
//! 以「未装配发现状态 → 404」固化该行为。

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::routing::any;

use ol_core::error::ApiResult;
use ol_print::discovery::model::{DiscoveryStatusResult, PeerInfo};

use crate::state::DiscoveryApiState;

/// 组装发现 REST 路由（四个端点均接受任意 HTTP 方法）。
pub fn routes() -> Router<Arc<DiscoveryApiState>> {
    Router::new()
        .route("/api/discovery/peers", any(peers))
        .route("/api/discovery/self", any(self_info))
        .route("/api/discovery/heartbeat", any(heartbeat))
        .route("/api/discovery/status", any(status))
}

/// 返回当前所有在线对端客户端列表。
///
/// 形参 `state`：发现服务共享状态。
async fn peers(State(state): State<Arc<DiscoveryApiState>>) -> Json<ApiResult<Vec<PeerInfo>>> {
    Json(ApiResult::ok(state.service.get_peers()))
}

/// 返回自身客户端信息；未启动时为 `data=null`。
///
/// 形参 `state`：发现服务共享状态。
async fn self_info(
    State(state): State<Arc<DiscoveryApiState>>,
) -> Json<ApiResult<Option<PeerInfo>>> {
    Json(ApiResult::ok(state.service.get_self_info()))
}

/// 手动触发所有活跃 Provider 的一次心跳广播并返回固定文案。
///
/// 形参 `state`：发现服务共享状态。
async fn heartbeat(State(state): State<Arc<DiscoveryApiState>>) -> Json<ApiResult<&'static str>> {
    state.service.trigger_heartbeat().await;
    Json(ApiResult::ok("heartbeat triggered"))
}

/// 返回发现模块运行状态。
///
/// 形参 `state`：发现服务共享状态。
async fn status(
    State(state): State<Arc<DiscoveryApiState>>,
) -> Json<ApiResult<DiscoveryStatusResult>> {
    Json(ApiResult::ok(state.service.status()))
}
