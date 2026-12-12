use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
};
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::auth::authenticate;
use crate::{
    AppState, ErrorBody, allow_request, internal_error, now_seconds, read_api,
    salt_spool::MAX_MATCH_ID,
};

use super::{DEFAULT_LIST_SECONDS, LiveEvent, LiveMatch, LogLine};

#[derive(Debug, Deserialize)]
pub(crate) struct ReportBody {
    match_id: u64,
    event: LiveEvent,
    #[serde(default)]
    account_id: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ListQuery {
    since: Option<u64>,
}

#[derive(Debug, Serialize)]
pub(crate) struct AcceptedBody {
    accepted: bool,
}

async fn collector(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<String, (StatusCode, Json<ErrorBody>)> {
    let Some(collector_id) = authenticate(headers, state).await else {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(ErrorBody {
                error: "unauthorized",
            }),
        ));
    };
    if !allow_request(state, &collector_id).await {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            Json(ErrorBody {
                error: "collector request rate limit exceeded",
            }),
        ));
    }
    Ok(collector_id)
}

#[derive(Deserialize)]
pub(crate) struct Heartbeat {
    instance: u32,
}

pub(crate) async fn heartbeat(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Heartbeat>,
) -> Result<StatusCode, (StatusCode, Json<ErrorBody>)> {
    let id = collector(&state, &headers).await?;
    // A shared ingest token can cover several installations. Expose only
    // short opaque labels, never credential names or machine names.
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hash = DefaultHasher::new();
    (id, body.instance).hash(&mut hash);
    let key = hash.finish() as u32;
    let now = now_seconds();
    let mut store = state.live.lock().await;
    store
        .heartbeats
        .retain(|_, at| now.saturating_sub(*at) < 86400);
    if store.heartbeats.len() >= 64 && !store.heartbeats.contains_key(&key) {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            Json(ErrorBody {
                error: "collector limit reached",
            }),
        ));
    }
    store.heartbeats.insert(key, now);
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /ingest/live` from a collector.
pub(crate) async fn report(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ReportBody>,
) -> Result<Json<AcceptedBody>, (StatusCode, Json<ErrorBody>)> {
    let collector_id = collector(&state, &headers).await?;
    if body.match_id == 0
        || body.match_id > MAX_MATCH_ID
        || !matches!(body.event, LiveEvent::Started | LiveEvent::Ended)
    {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                error: "invalid live match report",
            }),
        ));
    }
    info!(
        match_id = body.match_id,
        event = ?body.event,
        collector = %collector_id,
        "live match report"
    );
    state
        .live
        .lock()
        .await
        .record(LogLine {
            match_id: body.match_id,
            event: body.event,
            account_id: body.account_id,
            at: now_seconds(),
        })
        .await
        .map_err(|_| internal_error())?;
    Ok(Json(AcceptedBody { accepted: true }))
}

/// `GET /live?since=<unix seconds>` for the Discord bot.
pub(crate) async fn list(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ListQuery>,
) -> Result<Json<Vec<LiveMatch>>, (StatusCode, Json<ErrorBody>)> {
    read_api::authorize(&headers, &state.read_api)?;
    let since = query
        .since
        .unwrap_or_else(|| now_seconds().saturating_sub(DEFAULT_LIST_SECONDS));
    Ok(Json(state.live.lock().await.recent(since)))
}

pub(crate) async fn refresh(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<u64>,
) -> Result<Json<&'static str>, (StatusCode, Json<ErrorBody>)> {
    if !state.read_api.requires_token() {
        return Err((
            StatusCode::FORBIDDEN,
            Json(ErrorBody {
                error: "refresh requires authentication",
            }),
        ));
    }
    read_api::authorize(&headers, &state.read_api)?;
    if !super::worker::enabled() {
        return Ok(Json("disabled"));
    }
    let mut store = state.live.lock().await;
    Ok(Json(store.matches.get_mut(&id).map_or("unknown", |game| {
        game.request_refresh(now_seconds())
    })))
}

pub(crate) async fn status(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<std::collections::BTreeMap<String, u64>>, (StatusCode, Json<ErrorBody>)> {
    read_api::authorize(&headers, &state.read_api)?;
    let mut times = crate::worker_status::last_passes().await;
    let now = now_seconds();
    for (key, at) in &state.live.lock().await.heartbeats {
        if now.saturating_sub(*at) < 86400 {
            times.insert(format!("collector-{key:08x}"), *at);
        }
    }
    Ok(Json(times))
}
