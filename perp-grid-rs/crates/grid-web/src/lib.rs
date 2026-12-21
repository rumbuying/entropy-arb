use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{Html, IntoResponse, Json},
    routing::{get, post},
    Router,
};
use grid_core::{BacktestRequest, GridConfig, GridDirection, VenueId};
use grid_engine::{AdjustGridRequest, CreateGridRequest, GridEngine};
use serde::Deserialize;
use serde_json::json;
use std::net::SocketAddr;
use std::str::FromStr;
use std::sync::Arc;
use tokio::sync::watch;
use tracing::info;

const INDEX_HTML: &str = include_str!("ui.html");

#[derive(Clone)]
struct AppState {
    engine: Arc<GridEngine>,
}

#[derive(Deserialize)]
struct VenueQuery {
    venue: Option<String>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct LimitQuery {
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct StopReq {
    #[serde(default)]
    flatten: bool,
    reason: Option<String>,
}

#[derive(Deserialize)]
struct RecommendQuery {
    venue: String,
    symbol: String,
    direction: Option<String>,
    days: Option<u32>,
}

#[derive(Deserialize)]
struct CancelAllReq {
    venue: String,
}

pub fn build_router(engine: Arc<GridEngine>) -> Router {
    let state = AppState { engine };
    Router::new()
        .route("/", get(serve_index))
        .route("/health", get(health))
        .route("/api/status", get(api_status))
        .route("/api/markets", get(api_markets))
        .route("/api/scanner", get(api_scanner))
        .route("/api/scanner/refresh", post(api_scanner_refresh))
        .route("/api/recommend", get(api_recommend))
        .route("/api/backtest", post(api_backtest))
        .route("/api/alerts/test", post(api_alerts_test))
        .route("/api/preview", post(api_preview))
        .route("/api/grids", get(api_list_grids).post(api_create_grid))
        .route("/api/grids/:id", get(api_get_grid))
        .route("/api/grids/:id/start", post(api_start_grid))
        .route("/api/grids/:id/resume", post(api_start_grid))
        .route("/api/grids/:id/pause", post(api_pause_grid))
        .route("/api/grids/:id/adjust", post(api_adjust_grid))
        .route("/api/grids/:id/stop", post(api_stop_grid))
        .route("/api/grids/:id/reconcile", post(api_reconcile_grid))
        .route("/api/grids/:id/fills", get(api_grid_fills))
        .route("/api/grids/:id/funding", get(api_grid_funding))
        .route("/api/grids/:id/events", get(api_grid_events))
        .route("/api/events", get(api_all_events))
        .route("/api/equity", get(api_equity))
        .route("/api/emergency/cancel-all", post(api_emergency_cancel_all))
        .with_state(state)
}

pub async fn serve(
    engine: Arc<GridEngine>,
    addr: SocketAddr,
    mut shutdown: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let app = build_router(engine);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    info!("grid-web listening on http://{addr}");
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = shutdown.changed().await;
        })
        .await?;
    Ok(())
}

async fn serve_index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn health() -> Json<serde_json::Value> {
    Json(json!({"ok": true, "service": "perp-grid-rs"}))
}

async fn api_status(State(st): State<AppState>) -> Json<serde_json::Value> {
    Json(st.engine.system_status())
}

async fn api_markets(
    State(st): State<AppState>,
    Query(q): Query<VenueQuery>,
) -> impl IntoResponse {
    let venue = match q.venue.as_deref() {
        Some(v) if !v.is_empty() => match VenueId::from_str(v) {
            Ok(id) => Some(id),
            Err(e) => {
                return (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response();
            }
        },
        _ => None,
    };
    Json(json!({"markets": st.engine.list_markets(venue)})).into_response()
}

async fn api_preview(
    State(st): State<AppState>,
    Json(cfg): Json<GridConfig>,
) -> impl IntoResponse {
    match st.engine.preview(&cfg).await {
        Ok(p) => (StatusCode::OK, Json(json!(p))).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"valid": false, "errors": [e.to_string()]})),
        )
            .into_response(),
    }
}

async fn api_list_grids(State(st): State<AppState>) -> Json<serde_json::Value> {
    Json(json!({"grids": st.engine.list_grid_views()}))
}

async fn api_create_grid(
    State(st): State<AppState>,
    Json(req): Json<CreateGridRequest>,
) -> impl IntoResponse {
    match st.engine.create_grid(req).await {
        Ok(rec) => (StatusCode::CREATED, Json(json!({"grid": rec}))).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

async fn api_get_grid(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match st.engine.get_grid_view(&id) {
        Some(v) => (StatusCode::OK, Json(json!({"grid": v}))).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("grid not found: {id}")})),
        )
            .into_response(),
    }
}

async fn api_start_grid(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match st.engine.start_or_resume_grid(&id).await {
        Ok(rec) => (StatusCode::OK, Json(json!({"grid": rec}))).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

async fn api_pause_grid(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match st.engine.pause_grid(&id).await {
        Ok(rec) => (StatusCode::OK, Json(json!({"grid": rec}))).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

async fn api_adjust_grid(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(patch): Json<AdjustGridRequest>,
) -> impl IntoResponse {
    match st.engine.adjust_grid(&id, patch).await {
        Ok(rec) => (StatusCode::OK, Json(json!({"grid": rec}))).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

async fn api_stop_grid(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<StopReq>,
) -> impl IntoResponse {
    let reason = req.reason.as_deref().unwrap_or("stopped_by_user");
    match st.engine.stop_grid(&id, req.flatten, reason).await {
        Ok(rec) => (StatusCode::OK, Json(json!({"grid": rec}))).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

async fn api_reconcile_grid(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    st.engine.reconcile_grid(&id).await;
    match st.engine.get_grid_view(&id) {
        Some(v) => (StatusCode::OK, Json(json!({"grid": v}))).into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))).into_response(),
    }
}

async fn api_grid_fills(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<LimitQuery>,
) -> impl IntoResponse {
    match st.engine.list_fills(&id, q.limit.unwrap_or(100)) {
        Ok(rows) => (StatusCode::OK, Json(json!({"fills": rows}))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()}))).into_response(),
    }
}

async fn api_grid_funding(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<LimitQuery>,
) -> impl IntoResponse {
    match st.engine.list_funding(&id, q.limit.unwrap_or(100)) {
        Ok(rows) => (StatusCode::OK, Json(json!({"funding": rows}))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()}))).into_response(),
    }
}

async fn api_grid_events(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<LimitQuery>,
) -> impl IntoResponse {
    match st.engine.list_events(Some(&id), q.limit.unwrap_or(100)) {
        Ok(rows) => (StatusCode::OK, Json(json!({"events": rows}))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()}))).into_response(),
    }
}

async fn api_all_events(
    State(st): State<AppState>,
    Query(q): Query<LimitQuery>,
) -> impl IntoResponse {
    match st.engine.list_events(None, q.limit.unwrap_or(100)) {
        Ok(rows) => (StatusCode::OK, Json(json!({"events": rows}))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()}))).into_response(),
    }
}

async fn api_equity(
    State(st): State<AppState>,
    Query(q): Query<VenueQuery>,
) -> impl IntoResponse {
    match st.engine.list_equity(q.venue.as_deref(), q.limit.unwrap_or(300)) {
        Ok(rows) => (StatusCode::OK, Json(json!({"equity": rows}))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()}))).into_response(),
    }
}

async fn api_emergency_cancel_all(
    State(st): State<AppState>,
    Json(req): Json<CancelAllReq>,
) -> impl IntoResponse {
    match VenueId::from_str(&req.venue) {
        Ok(vid) => match st.engine.emergency_cancel_all(vid).await {
            Ok(()) => (StatusCode::OK, Json(json!({"ok": true}))).into_response(),
            Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error": e.to_string()}))).into_response(),
        },
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response(),
    }
}

async fn api_scanner(State(st): State<AppState>) -> Json<serde_json::Value> {
    let (updated_ts, candidates) = st.engine.get_scanner();
    Json(json!({
        "updated_ts": updated_ts,
        "candidates": candidates,
    }))
}

async fn api_scanner_refresh(State(st): State<AppState>) -> Json<serde_json::Value> {
    st.engine.refresh_market_intel().await;
    let (updated_ts, candidates) = st.engine.get_scanner();
    Json(json!({
        "updated_ts": updated_ts,
        "candidates": candidates,
    }))
}

async fn api_recommend(
    State(st): State<AppState>,
    Query(q): Query<RecommendQuery>,
) -> impl IntoResponse {
    let vid = match VenueId::from_str(&q.venue) {
        Ok(v) => v,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response(),
    };
    let dir = match q.direction.as_deref().unwrap_or("long").to_ascii_lowercase().as_str() {
        "short" => GridDirection::Short,
        "neutral" => GridDirection::Neutral,
        _ => GridDirection::Long,
    };
    match st
        .engine
        .recommend_params(vid, &q.symbol, dir, q.days.unwrap_or(14))
        .await
    {
        Ok(rec) => (StatusCode::OK, Json(json!(rec))).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error": e.to_string()}))).into_response(),
    }
}

async fn api_backtest(
    State(st): State<AppState>,
    Json(req): Json<BacktestRequest>,
) -> impl IntoResponse {
    match st.engine.run_backtest(req).await {
        Ok(res) => (StatusCode::OK, Json(json!(res))).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error": e.to_string()}))).into_response(),
    }
}

async fn api_alerts_test(State(st): State<AppState>) -> impl IntoResponse {
    match st.engine.test_alert().await {
        Ok(msg) => (StatusCode::OK, Json(json!({"ok": true, "message": msg}))).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error": e.to_string()}))).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use grid_engine::{AlertConfig, Alerter, EngineLimits};
    use grid_store::GridStore;
    use grid_venues::{sim::SimVenue, GridVenue, SharedBbos, SharedSpecs};
    use parking_lot::RwLock;
    use std::collections::HashMap;

    #[tokio::test]
    async fn test_web_http_api_full_lifecycle() {
        let store = Arc::new(GridStore::open_in_memory().unwrap());
        let specs: SharedSpecs = Arc::new(RwLock::new(HashMap::new()));
        let bbos: SharedBbos = Arc::new(RwLock::new(HashMap::new()));
        let sim = Arc::new(SimVenue::new(specs.clone(), bbos.clone(), 5_000.0));

        let mut venues: HashMap<VenueId, Arc<dyn GridVenue>> = HashMap::new();
        venues.insert(VenueId::Sim, sim);

        let limits = EngineLimits {
            live_trading: true,
            ..EngineLimits::default()
        };
        let alerter = Arc::new(Alerter::new(AlertConfig::default()));
        let engine = GridEngine::new(limits, venues, specs, bbos, store, alerter);
        engine.init().await.unwrap();

        let app = build_router(engine);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (sd_tx, mut sd_rx) = watch::channel(false);
        let srv = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = sd_rx.changed().await;
                })
                .await
                .unwrap();
        });

        let base = format!("http://{addr}");
        let client = reqwest::Client::new();

        // 1. HTML UI & /health
        let html = client.get(format!("{base}/")).send().await.unwrap().text().await.unwrap();
        assert!(html.contains("perp-grid-rs"));
        assert!(html.contains("./api/"));

        let health: serde_json::Value = client
            .get(format!("{base}/health"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(health["ok"], true);

        // 2. /api/status & /api/markets
        let status: serde_json::Value = client
            .get(format!("{base}/api/status"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(status["live_trading"], true);
        assert_eq!(status["venues"].as_array().unwrap().len(), 1);

        let markets: serde_json::Value = client
            .get(format!("{base}/api/markets?venue=sim"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(markets["markets"][0]["symbol"], "HYPE-USD");

        // 3. /api/preview
        let grid_cfg = json!({
            "id": "web-smoke-1",
            "name": "Web Smoke",
            "venue": "sim",
            "symbol": "HYPE-USD",
            "direction": "long",
            "spacing": "arithmetic",
            "lower_price": 70.0,
            "upper_price": 80.0,
            "grid_count": 10,
            "total_margin_usd": 300.0,
            "leverage": 10,
            "policy": "post_only",
            "stop_mode": "none",
            "out_of_range": "hold",
            "adopt_existing_position": false
        });
        let preview: serde_json::Value = client
            .post(format!("{base}/api/preview"))
            .json(&grid_cfg)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(preview["valid"], true);

        // 4. Create grid -> pause -> adjust -> resume -> stop
        let created = client
            .post(format!("{base}/api/grids"))
            .json(&json!({"config": grid_cfg, "auto_start": true}))
            .send()
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::CREATED);
        let created_json: serde_json::Value = created.json().await.unwrap();
        let gid = created_json["grid"]["config"]["id"].as_str().unwrap().to_string();
        assert_eq!(gid, "web-smoke-1");

        let detail: serde_json::Value = client
            .get(format!("{base}/api/grids/{gid}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(detail["grid"]["record"]["status"], "RUNNING");
        assert!(!detail["grid"]["open_orders"].as_array().unwrap().is_empty());

        let paused: serde_json::Value = client
            .post(format!("{base}/api/grids/{gid}/pause"))
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(paused["grid"]["status"], "PAUSED");

        let adjusted: serde_json::Value = client
            .post(format!("{base}/api/grids/{gid}/adjust"))
            .json(&json!({"upper_price": 82.0}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(adjusted["grid"]["config"]["upper_price"], 82.0);

        let resumed: serde_json::Value = client
            .post(format!("{base}/api/grids/{gid}/resume"))
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(resumed["grid"]["status"], "RUNNING");

        let stopped: serde_json::Value = client
            .post(format!("{base}/api/grids/{gid}/stop"))
            .json(&json!({"flatten": false, "reason": "smoke_done"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(stopped["grid"]["status"], "STOPPED");

        // 5. Scanner, ATR Recommend & Historical Backtest endpoints
        let scan: serde_json::Value = client
            .post(format!("{base}/api/scanner/refresh"))
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(!scan["candidates"].as_array().unwrap().is_empty());

        let rec: serde_json::Value = client
            .get(format!("{base}/api/recommend?venue=sim&symbol=HYPE-USD&direction=long&days=7"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(rec["lower_price"].as_f64().unwrap() > 0.0);
        assert!(rec["upper_price"].as_f64().unwrap() > rec["lower_price"].as_f64().unwrap());

        let bt: serde_json::Value = client
            .post(format!("{base}/api/backtest"))
            .json(&json!({"config": grid_cfg, "days": 7, "interval": "1h", "compare_overlay": true}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(bt["valid"], true);
        assert!(!bt["equity_curve"].as_array().unwrap().is_empty());
        assert!(bt["overlay"]["combined_equity_curve"].as_array().unwrap().len() == bt["equity_curve"].as_array().unwrap().len());

        let _ = sd_tx.send(true);
        srv.await.unwrap();
    }
}
