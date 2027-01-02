use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{Html, IntoResponse},
    routing::{delete, get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::oneshot;
use vol_core::{preview_estimate, PreviewRequest, VenueId, VolTaskConfig};
use vol_engine::{EngineCmd, EngineHandle};

const INDEX_HTML: &str = include_str!("ui.html");

pub fn router(handle: EngineHandle) -> Router {
    Router::new()
        .route("/", get(index_page))
        .route("/health", get(health))
        .route("/api/status", get(get_status))
        .route("/api/preview", post(post_preview))
        .route("/api/tasks", get(list_tasks).post(create_task))
        .route("/api/tasks/:id/start", post(start_task))
        .route("/api/tasks/:id/pause", post(pause_task))
        .route("/api/tasks/:id/stop", post(stop_task))
        .route("/api/tasks/:id/resolve-pending-order", post(resolve_pending_order))
        .route("/api/tasks/:id/update", post(update_task))
        .route("/api/tasks/:id", delete(delete_task))
        .route("/api/reconcile", post(force_reconcile))
        .route("/api/cycles", get(list_cycles))
        .route("/api/fills", get(list_fills))
        .route("/api/wear-series", get(list_wear_series))
        .route("/api/events", get(list_events))
        .route("/api/venue-ledger", get(get_venue_ledger))
        .with_state(handle)
}

async fn index_page() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn health(State(h): State<EngineHandle>) -> Json<Value> {
    let snap = h.snapshot.read();
    Json(json!({
        "ok": true,
        "service": "perp-vol-rs",
        "dry_run": snap.dry_run,
        "sim_mode": snap.sim_mode,
        "updated_ts_ms": snap.updated_ts_ms,
    }))
}

async fn get_status(State(h): State<EngineHandle>) -> Json<Value> {
    let snap = h.snapshot.read().clone();
    Json(serde_json::to_value(snap).unwrap_or_else(|_| json!({})))
}

async fn get_venue_ledger(State(h): State<EngineHandle>) -> Json<Value> {
    let ledger = h
        .store
        .compute_and_write_venue_ledger()
        .unwrap_or_default();
    Json(serde_json::to_value(ledger).unwrap_or_else(|_| json!({})))
}

async fn post_preview(Json(req): Json<PreviewRequest>) -> Json<Value> {
    let res = preview_estimate(&req);
    Json(serde_json::to_value(res).unwrap_or_else(|_| json!({})))
}

async fn list_tasks(State(h): State<EngineHandle>) -> Json<Value> {
    let snap = h.snapshot.read();
    Json(json!({ "tasks": snap.tasks }))
}

#[derive(Deserialize)]
struct CreateTaskBody {
    config: VolTaskConfig,
    #[serde(default)]
    auto_start: bool,
}

async fn create_task(
    State(h): State<EngineHandle>,
    Json(body): Json<CreateTaskBody>,
) -> impl IntoResponse {
    let (tx, rx) = oneshot::channel();
    if h.cmd_tx
        .send(EngineCmd::CreateTask {
            config: body.config,
            auto_start: body.auto_start,
            reply: tx,
        })
        .await
        .is_err()
    {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error": "engine_down"})));
    }
    match rx.await {
        Ok(Ok(view)) => (StatusCode::OK, Json(json!({"ok": true, "task": view}))),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, Json(json!({"error": e.to_string()}))),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "reply_dropped"}))),
    }
}

async fn start_task(State(h): State<EngineHandle>, Path(id): Path<String>) -> impl IntoResponse {
    let (tx, rx) = oneshot::channel();
    if h.cmd_tx.send(EngineCmd::StartTask { id, reply: tx }).await.is_err() {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error": "engine_down"})));
    }
    match rx.await {
        Ok(Ok(view)) => (StatusCode::OK, Json(json!({"ok": true, "task": view}))),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, Json(json!({"error": e.to_string()}))),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "reply_dropped"}))),
    }
}

async fn pause_task(State(h): State<EngineHandle>, Path(id): Path<String>) -> impl IntoResponse {
    let (tx, rx) = oneshot::channel();
    if h.cmd_tx.send(EngineCmd::PauseTask { id, reply: tx }).await.is_err() {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error": "engine_down"})));
    }
    match rx.await {
        Ok(Ok(view)) => (StatusCode::OK, Json(json!({"ok": true, "task": view}))),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, Json(json!({"error": e.to_string()}))),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "reply_dropped"}))),
    }
}

#[derive(Deserialize, Default)]
struct StopBody {
    #[serde(default)]
    flatten: bool,
    #[serde(default)]
    reason: String,
}

async fn stop_task(
    State(h): State<EngineHandle>,
    Path(id): Path<String>,
    body: Option<Json<StopBody>>,
) -> impl IntoResponse {
    let b = body.map(|j| j.0).unwrap_or_default();
    let reason = if b.reason.trim().is_empty() {
        "stopped_by_user".to_string()
    } else {
        b.reason
    };
    let (tx, rx) = oneshot::channel();
    if h.cmd_tx
        .send(EngineCmd::StopTask {
            id,
            flatten: b.flatten,
            reason,
            reply: tx,
        })
        .await
        .is_err()
    {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error": "engine_down"})));
    }
    match rx.await {
        Ok(Ok(view)) => (StatusCode::OK, Json(json!({"ok": true, "task": view}))),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, Json(json!({"error": e.to_string()}))),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "reply_dropped"}))),
    }
}

#[derive(Deserialize)]
struct ResolvePendingOrderBody {
    venue: VenueId,
    order_id: String,
    filled_qty: f64,
    #[serde(default)]
    avg_px: f64,
}

async fn resolve_pending_order(
    State(h): State<EngineHandle>,
    Path(id): Path<String>,
    Json(body): Json<ResolvePendingOrderBody>,
) -> impl IntoResponse {
    let (tx, rx) = oneshot::channel();
    if h.cmd_tx
        .send(EngineCmd::ResolvePendingOrder {
            task_id: id,
            venue: body.venue,
            order_id: body.order_id,
            filled_qty: body.filled_qty,
            avg_px: body.avg_px,
            reply: tx,
        })
        .await
        .is_err()
    {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "engine_down"})),
        );
    }
    match rx.await {
        Ok(Ok(view)) => (StatusCode::OK, Json(json!({"ok": true, "task": view}))),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, Json(json!({"error": e.to_string()}))),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "reply_dropped"})),
        ),
    }
}

async fn update_task(
    State(h): State<EngineHandle>,
    Path(id): Path<String>,
    Json(config): Json<VolTaskConfig>,
) -> impl IntoResponse {
    let (tx, rx) = oneshot::channel();
    if h.cmd_tx
        .send(EngineCmd::UpdateTask {
            id,
            config,
            reply: tx,
        })
        .await
        .is_err()
    {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error": "engine_down"})));
    }
    match rx.await {
        Ok(Ok(view)) => (StatusCode::OK, Json(json!({"ok": true, "task": view}))),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, Json(json!({"error": e.to_string()}))),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "reply_dropped"}))),
    }
}

async fn delete_task(State(h): State<EngineHandle>, Path(id): Path<String>) -> impl IntoResponse {
    let (tx, rx) = oneshot::channel();
    if h.cmd_tx
        .send(EngineCmd::DeleteTask { id, reply: tx })
        .await
        .is_err()
    {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error": "engine_down"})));
    }
    match rx.await {
        Ok(Ok(())) => (StatusCode::OK, Json(json!({"ok": true}))),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, Json(json!({"error": e.to_string()}))),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "reply_dropped"}))),
    }
}

async fn force_reconcile(State(h): State<EngineHandle>) -> impl IntoResponse {
    let (tx, rx) = oneshot::channel();
    if h.cmd_tx.send(EngineCmd::ForceReconcile { reply: tx }).await.is_err() {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error": "engine_down"})));
    }
    match rx.await {
        Ok(Ok(())) => (StatusCode::OK, Json(json!({"ok": true}))),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, Json(json!({"error": e.to_string()}))),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "reply_dropped"}))),
    }
}

#[derive(Deserialize)]
struct ListQuery {
    task_id: Option<String>,
    limit: Option<usize>,
}

async fn list_cycles(State(h): State<EngineHandle>, Query(q): Query<ListQuery>) -> Json<Value> {
    let cycles = h
        .store
        .load_recent_filled_cycles(q.task_id.as_deref(), None, q.limit.unwrap_or(100))
        .unwrap_or_default();
    Json(json!({ "cycles": cycles }))
}

async fn list_fills(State(h): State<EngineHandle>, Query(q): Query<ListQuery>) -> Json<Value> {
    let fills = h
        .store
        .list_recent_fills(q.limit.unwrap_or(100))
        .unwrap_or_default();
    Json(json!({ "fills": fills }))
}

async fn list_wear_series(State(h): State<EngineHandle>, Query(q): Query<ListQuery>) -> Json<Value> {
    let snaps = h
        .store
        .list_wear_snapshots(q.limit.unwrap_or(240))
        .unwrap_or_default();
    Json(json!({ "series": snaps }))
}

async fn list_events(State(h): State<EngineHandle>, Query(q): Query<ListQuery>) -> Json<Value> {
    let events = h
        .store
        .list_events(q.limit.unwrap_or(80))
        .unwrap_or_default();
    Json(json!({ "events": events }))
}
