use std::collections::HashMap;

use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use serde::{Deserialize, Serialize};

use super::{authorize, query_rows};
use crate::{AppState, ErrorBody};

#[derive(Debug, Deserialize, Serialize, Default)]
pub(crate) struct Awards {
    pub personal: Vec<String>,
    pub hero: Vec<String>,
    pub streak: usize,
}

pub(crate) type BySlot = HashMap<u32, Awards>;

#[derive(Deserialize)]
struct Game {
    slot: u32,
    match_id: u64,
    hero: u32,
    won: u8,
    values: [Option<u32>; 5],
}

fn awards(current: &Game, previous: &[Game]) -> Awards {
    let mut result = Awards::default();
    for (index, label) in ["kills", "assists", "damage", "healing", "souls"]
        .iter()
        .enumerate()
    {
        let Some(value) = current.values[index].filter(|v| *v > 0) else {
            continue;
        };
        let best = |hero_only: bool, minimum| {
            let mut history = previous
                .iter()
                .filter(|g| !hero_only || (current.hero != 0 && g.hero == current.hero))
                .filter_map(|g| g.values[index]);
            history.clone().count() >= minimum && history.all(|old| value > old)
        };
        let text = format!("{value} {label}");
        if best(false, 10) {
            result.personal.push(text);
        } else if best(true, 5) {
            result.hero.push(text);
        }
    }
    if current.won == 1 {
        let wins = 1 + previous.iter().take_while(|g| g.won == 1).count();
        if wins == 3 || wins.is_multiple_of(5) {
            result.streak = wins;
        }
    }
    result
}

pub(crate) async fn lookup(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<u64>,
) -> Result<Json<BySlot>, (StatusCode, Json<ErrorBody>)> {
    let api = &state.read_api;
    authorize(&headers, api)?;
    let rows = query_rows(api, &history_sql(&api.database, id)).await?;
    let mut histories = HashMap::<u32, Vec<Game>>::new();
    for row in rows {
        let game: Game = serde_json::from_value(row)
            .map_err(|_| super::api_error(StatusCode::BAD_GATEWAY, "invalid record history"))?;
        histories.entry(game.slot).or_default().push(game);
    }
    let mut results = BySlot::new();
    for (slot, games) in histories {
        if let Some((current, previous)) = games.split_first()
            && current.match_id == id
        {
            results.insert(slot, awards(current, previous));
        }
    }
    Ok(Json(results))
}

// Anchor on the game's timestamp, not ingestion order. Each stat needs its
// own sample count: a missing snapshot is not a zero-damage performance.
fn history_sql(db: &str, id: u64) -> String {
    format!(
        "WITH roster AS (
        SELECT p.account_id AS account, p.player_slot AS slot, m.start_time AS started,
            m.game_mode AS mode, m.match_mode AS queue
        FROM {db}.match_players AS p INNER JOIN {db}.matches AS m ON p.match_id = m.match_id
        WHERE p.match_id = {id} AND p.account_id != 0
    ), stats AS (
        SELECT match_id, account_id, argMax(player_damage, snapshot_time_s) AS damage,
            argMax(player_healing, snapshot_time_s) AS healing
        FROM {db}.match_player_stats WHERE account_id IN (SELECT account FROM roster)
        GROUP BY match_id, account_id
    )
    SELECT r.slot AS slot, p.match_id AS match_id, ifNull(p.hero_id, 0) AS hero,
        toUInt8(p.team = m.winning_team) AS won,
        [p.kills, p.assists, if(s.account_id = 0, NULL, s.damage),
         if(s.account_id = 0, NULL, s.healing), p.net_worth] AS values
    FROM {db}.match_players AS p INNER JOIN roster AS r ON r.account = p.account_id
    INNER JOIN {db}.matches AS m ON m.match_id = p.match_id
    LEFT JOIN stats AS s ON s.match_id = p.match_id AND s.account_id = p.account_id
    WHERE m.game_mode = r.mode AND m.match_mode = r.queue
        AND p.team IN (0,1) AND m.winning_team IN (0,1) AND m.start_time > 0
        AND (m.start_time, p.match_id) <= (r.started, {id})
    ORDER BY r.slot, m.start_time DESC, p.match_id DESC
    LIMIT 1 BY r.slot, p.match_id"
    )
}

/// Median first purchase in earlier games on the same hero, mode and queue.
pub(crate) async fn timings(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, slot)): Path<(u64, u32)>,
) -> Result<Json<HashMap<u32, u32>>, (StatusCode, Json<ErrorBody>)> {
    let api = &state.read_api;
    authorize(&headers, api)?;
    let sql=format!("WITH target AS (
        SELECT p.account_id AS account, p.hero_id AS hero, m.game_mode AS mode, m.match_mode AS queue, m.start_time AS started
        FROM {db}.match_players AS p INNER JOIN {db}.matches AS m ON p.match_id=m.match_id
        WHERE p.match_id={id} AND p.player_slot={slot} AND p.account_id != 0
    )
    SELECT item, quantileExact(0.5)(first_buy) AS median_s FROM (
        SELECT i.item_id AS item, i.match_id AS game, min(i.game_time_s) AS first_buy
        FROM {db}.match_player_items AS i INNER JOIN {db}.match_players AS p
            ON p.match_id=i.match_id AND p.player_slot=i.player_slot
        INNER JOIN target AS t ON t.account=p.account_id AND t.hero=p.hero_id
        INNER JOIN {db}.matches AS m ON m.match_id=p.match_id
        WHERE i.item_id != 0 AND m.game_mode=t.mode AND m.match_mode=t.queue
            AND (m.start_time, m.match_id) < (t.started, {id})
        GROUP BY item,game
    ) GROUP BY item HAVING count() >= 3 SETTINGS max_threads = 1",db=api.database);
    Ok(Json(
        query_rows(api, &sql)
            .await?
            .iter()
            .filter_map(|row| {
                Some((
                    super::number_u32(row, "item")?,
                    super::number_u32(row, "median_s")?,
                ))
            })
            .collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn game(hero: u32, kills: u32) -> Game {
        Game {
            slot: 1,
            match_id: 1,
            hero,
            won: 1,
            values: [Some(kills), None, None, None, None],
        }
    }

    #[test]
    fn records_require_enough_samples_and_never_repeat_ties() {
        let mut history: Vec<_> = (0..10).map(|i| game(i % 2, 4)).collect();
        let current = game(1, 5);
        assert!(awards(&current, &history[..9]).hero.is_empty());
        assert_eq!(awards(&current, &history).personal, ["5 kills"]);
        assert!(awards(&current, &history).hero.is_empty());
        history[0] = game(0, 5);
        assert_eq!(awards(&current, &history).hero, ["5 kills"]);
        history[1] = game(1, 5);
        assert!(awards(&current, &history).hero.is_empty());
    }

    #[test]
    fn streak_stops_at_the_first_loss() {
        let mut history: Vec<_> = (0..5).map(|_| game(1, 4)).collect();
        history[2].won = 0;
        assert_eq!(awards(&game(2, 3), &history).streak, 3);
        history[0].won = 0;
        assert_eq!(awards(&game(2, 3), &history).streak, 0);
    }
}
