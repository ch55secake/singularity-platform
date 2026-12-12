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

// A short-lived copy of the bot's existing lookup. No names, Steam accounts,
// reporter IDs or installation IDs are part of the browser response.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Scout {
    pub team: u8,
    pub hero: String,
    pub rank: String,
    pub friend: bool,
    pub hero_games: Option<(u32, u32)>,
    pub recent: Option<(usize, usize)>,
    pub stack: Option<char>,
}

const LOBBY_TTL: u64 = 2 * 60 * 60;

pub(crate) async fn publish_scout(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<u64>,
    Json(cards): Json<Vec<Scout>>,
) -> Result<Json<bool>, (StatusCode, Json<ErrorBody>)> {
    if !state.read_api.requires_token() {
        return Err((
            StatusCode::FORBIDDEN,
            Json(ErrorBody {
                error: "scouting requires authentication",
            }),
        ));
    }
    read_api::authorize(&headers, &state.read_api)?;
    if cards.len() > 24
        || cards
            .iter()
            .any(|c| c.team > 1 || c.hero.len() > 128 || c.rank.len() > 128)
    {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                error: "invalid scouting roster",
            }),
        ));
    }
    let now = now_seconds();
    let mut store = state.live.lock().await;
    store
        .scouts
        .retain(|_, (t, _)| now.saturating_sub(*t) < LOBBY_TTL);
    store.scouts.insert(id, (now, cards));
    Ok(Json(true))
}

pub(crate) async fn dashboard(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<ErrorBody>)> {
    read_api::authorize(&headers, &state.read_api)?;
    let now = now_seconds();
    let workers = crate::worker_status::last_passes().await;
    let store = state.live.lock().await;
    let ages: Vec<_> = store
        .heartbeats
        .values()
        .map(|at| now.saturating_sub(*at))
        .filter(|age| *age < 86400)
        .collect();
    let mut games = Vec::new();
    for report in store.recent(now.saturating_sub(super::RETENTION_SECONDS)) {
        if report.cancelled() {
            continue;
        }
        let phase = if report.salts_stored {
            "processing"
        } else if report.ended_at.is_some() {
            "waiting"
        } else if now.saturating_sub(report.first_seen) < LOBBY_TTL {
            "live"
        } else {
            "unconfirmed"
        };
        let scout = store
            .scouts
            .get(&report.match_id)
            .filter(|_| phase == "live")
            .map(|(_, cards)| cards);
        games.push(serde_json::json!({"id":report.match_id,"start":report.first_seen,"end":report.ended_at,"phase":phase,"scout":scout}));
    }
    for (&id, (at, cards)) in &store.scouts {
        if !store.matches.contains_key(&id) && now.saturating_sub(*at) < LOBBY_TTL {
            games.push(
                serde_json::json!({"id":id,"start":at,"end":null,"phase":"live","scout":cards}),
            );
        }
    }
    Ok(Json(
        serde_json::json!({"now":now,"workers":workers,"collectors":ages.len(),
        "online":ages.iter().filter(|age|**age<300).count(),"games":games}),
    ))
}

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
