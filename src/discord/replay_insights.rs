use super::{
    ApiClient, ApiDetailPlayer, ApiMatchDetail, Friends, TEAM_NAMES, format_duration, friend_name,
    panels, safe_embed_text, scorecard::soul_leads,
};
use serde::Deserialize;
use serenity::all::{CreateActionRow, CreateEmbed, EditInteractionResponse};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(super) struct Replay {
    deaths: Vec<Death>,
    resources: Vec<Resource>,
    paths: Paths,
    map: Map,
    objectives: Vec<Objective>,
}

#[derive(Debug, Clone, Deserialize)]
struct Death {
    victim: u32,
    victim_pos: [f32; 2],
}
#[derive(Debug, Clone, Deserialize)]
struct Resource {
    entity_index: i32,
    position: [f32; 2],
    kind: String,
    active: bool,
    t: f32,
}
#[derive(Debug, Clone, Default, Deserialize)]
struct Map {
    radius: f32,
}
#[derive(Debug, Clone, Default, Deserialize)]
struct Paths {
    interval_s: f32,
    players: HashMap<String, Track>,
}
#[derive(Debug, Clone, Deserialize)]
struct Track {
    x: Vec<f32>,
    y: Vec<f32>,
    health: Vec<u32>,
}
#[derive(Debug, Clone, Deserialize)]
struct Objective {
    t: u32,
    kind: String,
    position: Option<[f32; 2]>,
}

fn heatmap(replay: &Replay, slot: u32) -> Option<String> {
    let radius = replay.map.radius;
    if radius <= 0.0 {
        return None;
    }
    let mut grid = [[0u32; 5]; 5];
    let cell = |v: f32| (((v / radius + 1.0) * 2.5) as usize).min(4);
    for death in replay.deaths.iter().filter(|d| d.victim == slot) {
        let [x, y] = death.victim_pos;
        if x.abs() <= radius && y.abs() <= radius {
            grid[cell(-y)][cell(x)] += 1;
        }
    }
    if grid.iter().flatten().all(|n| *n == 0) {
        return None;
    }
    Some(
        grid.into_iter()
            .map(|row| {
                row.into_iter()
                    .map(|n| match n {
                        0 => "⬛",
                        1 => "🟨",
                        2 => "🟧",
                        _ => "🟥",
                    })
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

fn positioning(detail: &ApiMatchDetail, slot: u32) -> Option<String> {
    let replay = &detail.replay;
    let track = replay.paths.players.get(&slot.to_string())?;
    let dt = replay.paths.interval_s;
    if dt <= 0.0 || track.health.is_empty() {
        return None;
    }
    let count = (detail.duration_s as f32 / dt).ceil() as usize;
    let dead = track.health.iter().take(count).filter(|v| **v == 0).count();
    let mut line = format!(
        "Zero health · ~{}",
        format_duration((dead as f32 * dt).round() as u32)
    );
    let mut near = 0;
    let mut seen = 0;
    let mut bosses = vec![];
    for objective in &replay.objectives {
        let Some([x, y]) = objective.position else {
            continue;
        };
        let end = (objective.t as f32 / dt).round() as usize;
        if end >= track.health.len() {
            continue;
        }
        seen += 1;
        let start = end.saturating_sub((10.0 / dt) as usize);
        if (start..=end).any(|i| {
            track.health[i] > 0
                && track
                    .x
                    .get(i)
                    .zip(track.y.get(i))
                    .is_some_and(|(px, py)| (px - x).hypot(py - y) <= 1500.0)
        }) {
            near += 1;
            if objective.kind == "mid_boss" {
                bosses.push(format_duration(objective.t));
            }
        }
    }
    if seen > 0 {
        line.push_str(&format!(
            "\nNear {near}/{seen} objectives · within 1,500 units in the last 10s"
        ));
    }
    if !bosses.is_empty() {
        line.push_str(&format!("\nNear Mid Boss · {}", bosses.join(", ")));
    }
    Some(line)
}

fn turning_point(detail: &ApiMatchDetail) -> Option<String> {
    let winner = usize::try_from(detail.winning_team).ok()?;
    let name = TEAM_NAMES.get(winner)?;
    let (t, deficit) = soul_leads(detail)
        .into_iter()
        .map(|(t, lead)| (t, if winner == 0 { -lead } else { lead }))
        .max_by_key(|p| p.1)?;
    Some(if deficit > 0 {
        format!(
            "{name} won after trailing by {deficit} souls at {}.",
            format_duration(t)
        )
    } else {
        format!("{name} never trailed at a recorded snapshot.")
    })
}

fn build_delta(player: &ApiDetailPlayer, medians: &HashMap<u32, u32>) -> Option<String> {
    let mut seen = HashSet::new();
    let mut changes = player
        .build
        .iter()
        .filter(|item| item.kind == "item" && seen.insert(item.id))
        .filter_map(|i| Some((i, *medians.get(&i.id)?)))
        .collect::<Vec<_>>();
    changes.sort_by_key(|(i, t)| std::cmp::Reverse(i.t.abs_diff(*t)));
    let lines = changes
        .into_iter()
        .take(3)
        .map(|(i, t)| {
            let delta = match i.t.cmp(&t) {
                std::cmp::Ordering::Less => format!("{} earlier", format_duration(t - i.t)),
                std::cmp::Ordering::Greater => format!("{} later", format_duration(i.t - t)),
                std::cmp::Ordering::Equal => "on time".into(),
            };
            format!(
                "{} · {} · {delta}",
                safe_embed_text(&i.name, 48),
                format_duration(i.t)
            )
        })
        .collect::<Vec<_>>();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

fn camps(resources: &[Resource], duration: u32) -> String {
    // Use the same 450-unit grouping as the map. A camp empties when the
    // last observed neutral goes inactive; entity indices can be reused.
    let mut groups: Vec<([f32; 2], usize, f32)> = Vec::new();
    let mut active = HashMap::new();
    let mut clears = Vec::new();
    for event in resources
        .iter()
        .filter(|r| r.kind == "neutral" && r.t >= 0.0 && r.t <= duration as f32)
    {
        if event.active && !active.contains_key(&event.entity_index) {
            let [x, y] = event.position;
            let i = groups
                .iter()
                .position(|([cx, cy], _, _)| (cx - x).hypot(cy - y) <= 450.0)
                .unwrap_or_else(|| {
                    groups.push((event.position, 0, event.t));
                    groups.len() - 1
                });
            if groups[i].1 == 0 {
                groups[i].2 = event.t;
            }
            groups[i].1 += 1;
            active.insert(event.entity_index, i);
        } else if !event.active
            && let Some(i) = active.remove(&event.entity_index)
        {
            groups[i].1 -= 1;
            if groups[i].1 == 0 {
                clears.push((event.t as u32, (event.t - groups[i].2).max(0.0) as u32));
            }
        }
    }
    if clears.is_empty() {
        return "No complete camp transitions recorded.".into();
    }
    let first = clears
        .iter()
        .take(3)
        .map(|(t, _)| format_duration(*t))
        .collect::<Vec<_>>()
        .join(", ");
    clears.sort_unstable_by_key(|(_, duration)| *duration);
    let count = clears.len();
    let median = (clears[(count - 1) / 2].1 + clears[count / 2].1) / 2;
    let noun = if count == 1 { "clear" } else { "clears" };
    format!(
        "{count} observed camp {noun} · first: {first}\nMedian spawn to empty · {}",
        format_duration(median)
    )
}

pub(super) async fn render(
    api: &ApiClient,
    detail: &ApiMatchDetail,
    friends: &Friends,
    slot: Option<u32>,
) -> EditInteractionResponse {
    let player = detail
        .players
        .iter()
        .find(|p| Some(p.slot) == slot)
        .or_else(|| {
            detail
                .players
                .iter()
                .find(|p| friend_name(p, friends).is_some())
        })
        .unwrap_or(&detail.players[0]);
    let mut embed = CreateEmbed::new()
        .title(format!(
            "{} · Replay · {}",
            panels::name(player),
            detail.match_id
        ))
        .colour(0x5865F2);
    if let Some(line) = turning_point(detail) {
        embed = embed.description(line);
    }
    let stats = &player.timeline;
    if let Some(souls) = stats.jungle {
        let mut text = format!(
            "{} souls · {:.0}/min",
            souls,
            60.0 * f64::from(souls) / f64::from(detail.duration_s.max(1))
        );
        if let Some(n) = stats.neutrals {
            text.push_str(&format!(" · {n} neutral kills"));
        }
        embed = embed.field("Jungle", text, false);
    }
    if let Some(loss) = stats.death_loss {
        embed = embed.field("Souls lost on death", loss.to_string(), true);
    }
    if let Some(text) = heatmap(&detail.replay, player.slot) {
        embed = embed.field("Deaths · 🟨 1 · 🟧 2 · 🟥 3+", text, true);
    }
    if let Some(text) = positioning(detail, player.slot) {
        embed = embed.field("Position samples", text, false);
    }
    let activity = camps(&detail.replay.resources, detail.duration_s);
    embed = embed.field("Replay · whole map", activity, false);
    let request = api
        .http
        .get(format!(
            "{}/live/{}/timings/{}",
            api.root(),
            detail.match_id,
            player.slot
        ))
        .timeout(std::time::Duration::from_secs(2));
    if let Ok(medians) = api.request(request).await
        && let Some(lines) = build_delta(player, &medians)
    {
        embed = embed.field("First buy vs hero median · 3+ previous games", lines, false);
    }
    EditInteractionResponse::new()
        .embed(embed)
        .components(vec![CreateActionRow::SelectMenu(panels::player_menu(
            detail,
            player,
            "replay-player",
        ))])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn camps_require_the_last_observed_unit_to_disappear() {
        let event = |entity_index, active, t| Resource {
            entity_index,
            active,
            t,
            position: [0., 0.],
            kind: "neutral".into(),
        };
        let events = [
            event(1, true, 120.),
            event(2, true, 120.),
            event(1, false, 140.),
            event(2, false, 160.),
            event(2, false, 165.),
        ];
        assert!(camps(&events, 150).contains("No complete"));
        assert!(camps(&events, 170).contains("1 observed camp clear · first: 2:40"));
    }

    #[test]
    fn proximity_requires_a_living_sample_in_the_last_ten_seconds() {
        let mut detail = super::super::tests::sample_match();
        detail.replay.paths.interval_s = 1.0;
        let mut track = Track {
            x: vec![1600.; 31],
            y: vec![0.; 31],
            health: vec![100; 31],
        };
        track.x[19] = 0.;
        track.x[25] = 0.;
        track.health[25] = 0;
        detail.replay.paths.players.insert("1".into(), track);
        detail.replay.objectives.push(Objective {
            t: 30,
            kind: "mid_boss".into(),
            position: Some([0., 0.]),
        });
        assert!(positioning(&detail, 1).unwrap().contains("Near 0/1"));
        detail.replay.paths.players.get_mut("1").unwrap().x[20] = 1500.;
        assert!(
            positioning(&detail, 1)
                .unwrap()
                .contains("Near Mid Boss · 0:30")
        );
    }

    #[test]
    fn timing_comparison_ignores_resales_and_missing_baselines() {
        let mut detail = super::super::tests::sample_match();
        let player = &mut detail.players[0];
        player.build = serde_json::from_value(serde_json::json!([
            {"kind":"item","id":1,"name":"A","t":90,"sold_t":110},
            {"kind":"item","id":1,"name":"A","t":1600},
            {"kind":"item","id":2,"name":"B","t":165},
            {"kind":"item","id":3,"name":"C","t":200}
        ]))
        .unwrap();
        let text = build_delta(player, &HashMap::from([(1, 120), (2, 100)])).unwrap();
        assert_eq!(text, "B · 2:45 · 1:05 later\nA · 1:30 · 0:30 earlier");
    }
    #[test]
    fn flattened_replay_accepts_json_slot_keys() {
        let data = serde_json::json!({"paths":{"interval_s":1,"players":{"2":{"x":[1],"y":[1],"health":[100]}}}});
        #[derive(Deserialize)]
        struct Wrapper {
            #[serde(flatten)]
            replay: Replay,
        }
        let result: Wrapper = serde_json::from_value(data).unwrap();
        assert_eq!(result.replay.paths.players["2"].health, [100]);
    }
    #[test]
    fn incomplete_snapshots_do_not_create_a_comeback() {
        let mut detail = super::super::tests::sample_match();
        for (p, souls) in detail.players.iter_mut().zip([100, 65, 55]) {
            p.timeline.t = vec![180];
            p.timeline.souls = vec![souls];
        }
        assert!(turning_point(&detail).unwrap().contains("20 souls"));
        detail.players[0].timeline.t.clear();
        assert!(turning_point(&detail).is_none());
    }
    #[test]
    fn deaths_are_slot_specific_and_north_is_up() {
        let replay = Replay {
            map: Map { radius: 100.0 },
            deaths: vec![Death {
                victim: 1,
                victim_pos: [-99.0, 99.0],
            }],
            ..Replay::default()
        };
        assert!(heatmap(&replay, 1).unwrap().starts_with('🟨'));
        assert!(heatmap(&replay, 2).is_none());
    }
}
