use std::collections::HashMap;

use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use serde::{Deserialize, Serialize};

use super::{api_error, authorize, number_u32, query_rows, string_value};
use crate::{AppState, ErrorBody};

#[derive(Serialize, Deserialize)]
pub(crate) struct Lobby {
    pub match_id: u64,
    pub friends: Vec<u32>,
    pub players: Vec<u32>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Record {
    pub against: u32,
    pub wins_against: u32,
    pub together: u32,
    pub wins_together: u32,
    pub last_seen: u32,
    pub hero: String,
}

pub(crate) type Records = HashMap<u32, Record>;

pub(crate) async fn lookup(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(lobby): Json<Lobby>,
) -> Result<Json<Records>, (StatusCode, Json<ErrorBody>)> {
    let api = &state.read_api;
    authorize(&headers, api)?;
    if lobby.players.len() > 24 || lobby.friends.len() > 24 {
        return Err(api_error(StatusCode::BAD_REQUEST, "invalid lobby size"));
    }
    encounters(api, lobby, None).await.map(Json)
}

/// Historical panels must not count games from after the selected match.
pub(crate) async fn rematches(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<u64>,
    Json(friends): Json<Vec<u32>>,
) -> Result<Json<Records>, (StatusCode, Json<ErrorBody>)> {
    let api = &state.read_api;
    authorize(&headers, api)?;
    let core = super::load_core(api, &format!("m.match_id = {id}"))
        .await?
        .ok_or_else(|| api_error(StatusCode::NOT_FOUND, "unknown game"))?;
    let sides = core
        .players
        .iter()
        .filter(|p| api.members.contains_key(&p.account_id) || friends.contains(&p.account_id))
        .map(|p| p.team)
        .collect::<std::collections::BTreeSet<_>>();
    if sides.len() != 1 {
        return Ok(Json(Records::new()));
    }
    let lobby = Lobby {
        match_id: id,
        friends,
        players: core.players.iter().map(|p| p.account_id).collect(),
    };
    let mut records = encounters(api, lobby, Some(core.start_time)).await?;
    Ok(Json(
        core.players
            .iter()
            .filter(|p| !sides.contains(&p.team))
            .filter_map(|p| Some((p.slot, records.remove(&p.account_id)?)))
            .collect(),
    ))
}

async fn encounters(
    api: &super::ReadApiState,
    lobby: Lobby,
    before: Option<u32>,
) -> Result<Records, (StatusCode, Json<ErrorBody>)> {
    let (friends, others): (Vec<_>, Vec<_>) = lobby
        .players
        .into_iter()
        .filter(|id| *id != 0)
        .partition(|id| lobby.friends.contains(id) || api.members.contains_key(id));
    if friends.is_empty() || others.is_empty() {
        return Ok(Records::new());
    }
    let ids = |values: &[u32]| {
        values
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",")
    };
    let sql = encounter_sql(
        &api.database,
        &ids(&friends),
        &ids(&others),
        lobby.match_id,
        before,
    );
    let rows = query_rows(api, &sql).await?;
    Ok(rows
        .iter()
        .filter_map(|row| {
            Some((
                number_u32(row, "account_id")?,
                Record {
                    against: number_u32(row, "against")?,
                    wins_against: number_u32(row, "wins_against")?,
                    together: number_u32(row, "together")?,
                    wins_together: number_u32(row, "wins_together")?,
                    last_seen: number_u32(row, "last_seen")?,
                    hero: string_value(row, "hero").unwrap_or_default(),
                },
            ))
        })
        .collect())
}

// Count each shared game once even when several friends played. Games with
// friends on both teams have no unambiguous group result.
fn encounter_sql(
    db: &str,
    friends: &str,
    others: &str,
    current: u64,
    before: Option<u32>,
) -> String {
    let cutoff = before
        .map(|time| format!("AND (m.start_time,p.match_id)<({time},{current})"))
        .unwrap_or_default();
    format!(
        "WITH ours AS (
        SELECT match_id, min(team) AS side FROM {db}.match_players
        WHERE account_id IN ({friends}) AND team IN (0, 1) AND match_id != {current}
        GROUP BY match_id HAVING uniqExact(team) = 1
    )
    SELECT p.account_id AS account_id,
        uniqExactIf(p.match_id, p.team != o.side) AS against,
        uniqExactIf(p.match_id, p.team != o.side AND m.winning_team = o.side) AS wins_against,
        uniqExactIf(p.match_id, p.team = o.side) AS together,
        uniqExactIf(p.match_id, p.team = o.side AND m.winning_team = o.side) AS wins_together,
        max(m.start_time) AS last_seen,
        argMax(ifNull(h.name, ''), tuple(m.start_time, p.match_id)) AS hero
    FROM {db}.match_players AS p
    INNER JOIN ours AS o ON o.match_id = p.match_id
    INNER JOIN {db}.matches AS m ON m.match_id = p.match_id
    LEFT JOIN {db}.heroes AS h ON h.id = p.hero_id
    WHERE p.account_id IN ({others}) AND p.team IN (0, 1)
        AND m.winning_team IN (0, 1) AND m.start_time > 0 {cutoff}
    GROUP BY p.account_id"
    )
}
