use super::{
    ApiClient, ApiDetailPlayer, ApiError, ApiMatchDetail, TEAM_NAMES, accuracy, format_duration,
    safe_embed_text,
};
use serde::Deserialize;
use serenity::all::{
    ComponentInteraction, ComponentInteractionDataKind, CreateActionRow, CreateButton, CreateEmbed,
    CreateSelectMenu, CreateSelectMenuKind, CreateSelectMenuOption, EditInteractionResponse, Http,
};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Deserialize)]
pub(super) struct Purchase {
    #[serde(default)]
    pub(super) id: u32,
    pub(super) kind: String,
    pub(super) name: String,
    pub(super) icon: Option<String>,
    pub(super) t: u32,
    pub(super) sold_t: Option<u32>,
}

#[derive(Deserialize)]
struct Lanes {
    players: Vec<Snapshot>,
}

#[derive(Deserialize)]
struct Snapshot {
    slot: u32,
    snapshot_time_s: Option<u32>,
    hero_damage: Option<u32>,
    denies: Option<u32>,
    souls: LaneSouls,
}

#[derive(Deserialize)]
struct LaneSouls {
    net_worth: Option<u32>,
}

pub(super) fn buttons(uuid: &str, web: &str) -> Vec<CreateActionRow> {
    let button =
        |id: &str, label: &str| CreateButton::new(format!("match:{id}:{uuid}")).label(label);
    let panels = [
        ("scoreboard", "Scoreboard"),
        ("builds", "Builds"),
        ("lanes", "Lanes"),
        ("awards", "Awards"),
        ("card", "Scorecard"),
    ];
    let url = format!("{}/m/{uuid}", web.trim_end_matches('/'));
    vec![
        CreateActionRow::Buttons(
            panels
                .into_iter()
                .map(|(id, label)| button(id, label))
                .collect(),
        ),
        CreateActionRow::Buttons(vec![
            button("teams", "Team stats"),
            button("aim", "Accuracy"),
            CreateButton::new_link(url).label("Website"),
            button("replay", "Replay"),
        ]),
        CreateActionRow::Buttons(vec![
            button("previous", "← Previous"),
            button("next", "Next →"),
            button("personal", "My performance"),
            button("rematches", "Rematch history"),
        ]),
    ]
}

pub(super) async fn handle(
    service: &super::Service,
    http: &Http,
    click: &ComponentInteraction,
) -> Result<(), Box<serenity::Error>> {
    let Some((panel, uuid)) = click
        .data
        .custom_id
        .strip_prefix("match:")
        .and_then(|id| id.split_once(':'))
    else {
        return Ok(());
    };
    // Only the selector lives on a private message. Never edit the shared scoreboard.
    let slot = match (&click.data.kind, panel) {
        (ComponentInteractionDataKind::StringSelect { values }, "player" | "replay-player") => {
            click.defer(http).await?;
            values.first().and_then(|value| value.parse::<u32>().ok())
        }
        (ComponentInteractionDataKind::Button, _) => {
            click.defer_ephemeral(http).await?;
            None
        }
        _ => return Ok(()),
    };
    let result = match panel {
        "previous" | "next" => adjacent(service, uuid, panel == "next").await,
        "personal" => personal(service, uuid, click.user.id).await,
        "rematches" => rematches(service, uuid).await,
        _ => render(&service.api, panel, uuid, slot, &service.state).await,
    };
    let response = match result {
        Ok(response) => response,
        Err(error) => {
            tracing::warn!(%error, panel, "Match panel unavailable");
            EditInteractionResponse::new().content(
                "Match details are unavailable. Try again later; older matches may have expired.",
            )
        }
    };
    click.edit_response(http, response).await?;
    Ok(())
}

async fn adjacent(
    service: &super::Service,
    uuid: &str,
    newer: bool,
) -> Result<EditInteractionResponse, ApiError> {
    let api = &service.api;
    let ids: [Option<u64>; 2] = api
        .get_url(format!(
            "{}/live/{}/adjacent",
            api.root(),
            super::identifier_segment(uuid)
        ))
        .await?;
    let response = EditInteractionResponse::new();
    let Some(id) = ids[usize::from(newer)] else {
        return Ok(response.content(if newer {
            "This is the newest tracked match."
        } else {
            "This is the oldest tracked match."
        }));
    };
    let detail = api.get_match(&id.to_string()).await?;
    let post = service.lookup_post(&detail).await;
    Ok(response
        .content(format!(
            "**Match {id}** · <t:{}:R>\n{}",
            detail.start_time, post.content
        ))
        .embeds(post.embeds)
        .components(post.components))
}

async fn personal(
    service: &super::Service,
    uuid: &str,
    user: serenity::all::UserId,
) -> Result<EditInteractionResponse, ApiError> {
    let response = EditInteractionResponse::new();
    let Ok(id) = service.linked_account(user).await else {
        return Ok(
            response.content("Use `/link` first to compare a match with your earlier games.")
        );
    };
    let account = id.to_string();
    let (detail, history) = tokio::try_join!(
        service.api.get_match(uuid),
        super::performance::history(service, &account)
    )?;
    let Some(index) = history.games.iter().position(|g| g.id == detail.match_id) else {
        return Ok(response.content("Your linked account didn’t play this match."));
    };
    let game = &history.games[index];
    let earlier = &history.games[index + 1..];
    let recent = &earlier[..earlier.len().min(20)];
    let mut embed = CreateEmbed::new()
        .title(format!(
            "Your {} · {}",
            safe_embed_text(&game.hero, 40),
            detail.match_id
        ))
        .description(format!(
            "**{} / {} / {}** K/D/A · {} souls",
            game.kills, game.deaths, game.assists, game.souls
        ))
        .field(
            "This match",
            super::performance::summary(std::slice::from_ref(game)),
            true,
        )
        .field(
            format!("Previous {} games", recent.len()),
            super::performance::summary(recent),
            true,
        )
        .colour(0x5865F2);
    let same: Vec<_> = earlier
        .iter()
        .filter(|g| g.hero == game.hero)
        .filter_map(|g| g.impact)
        .collect();
    if let Some(score) = game.impact
        && !same.is_empty()
    {
        let avg = same.iter().sum::<f64>() / same.len() as f64;
        embed = embed.field(
            "Against your hero average",
            format!(
                "{:+.2} impact vs {avg:.2} across {} earlier games",
                score - avg,
                same.len()
            ),
            false,
        );
    }
    Ok(response.embed(embed))
}

async fn rematches(
    service: &super::Service,
    uuid: &str,
) -> Result<EditInteractionResponse, ApiError> {
    let api = &service.api;
    let detail = api.get_match(uuid).await?;
    let friends: Vec<_> = super::Service::linked_accounts(&*service.state.lock().await)
        .into_keys()
        .collect();
    let req = api
        .http
        .post(format!("{}/live/{}/rematches", api.root(), detail.match_id))
        .header("Content-Type", "application/json")
        .body(serde_json::to_vec(&friends).expect("account list serializes"));
    let records: crate::read_api::encounters::Records = api.request(req).await?;
    let mut lines = vec![];
    for player in &detail.players {
        if let Some(r) = records.get(&player.slot) {
            lines.push(format!(
                "**{}** · <t:{}:R> as {}\nAgainst · {}W {}L  /  Together · {}W {}L",
                name(player),
                r.last_seen,
                safe_embed_text(&r.hero, 40),
                r.wins_against,
                r.against - r.wins_against,
                r.wins_together,
                r.together - r.wins_together
            ));
        }
    }
    if lines.is_empty() {
        lines.push("No earlier encounters found for a single group team.".into());
    }
    Ok(EditInteractionResponse::new().embed(
        CreateEmbed::new()
            .title(format!("Rematch history · {}", detail.match_id))
            .description(lines.join("\n\n"))
            .colour(0x5865F2),
    ))
}

async fn render(
    api: &ApiClient,
    panel: &str,
    uuid: &str,
    slot: Option<u32>,
    state: &tokio::sync::Mutex<super::State>,
) -> Result<EditInteractionResponse, ApiError> {
    let detail = api.get_match(uuid).await?;
    let players = &detail.players;
    let response = EditInteractionResponse::new().content("");
    if players.is_empty() {
        return Ok(response.content("No player data for this match."));
    }
    let (title, body) =
        match panel {
            "replay" | "replay-player" => {
                let friends = state
                    .lock()
                    .await
                    .file
                    .live_friends
                    .get(&detail.match_id)
                    .cloned()
                    .unwrap_or_default();
                return Ok(super::replay_insights::render(api, &detail, &friends, slot).await);
            }
            "card" => {
                let friends = state
                    .lock()
                    .await
                    .file
                    .live_friends
                    .get(&detail.match_id)
                    .cloned()
                    .unwrap_or_default();
                let id = detail.match_id;
                return match super::scorecard::generate(detail.clone(), friends).await {
                    Ok(bytes) => Ok(response.new_attachment(
                        serenity::all::CreateAttachment::bytes(bytes, format!("match-{id}.png")),
                    )),
                    Err(error) => {
                        tracing::warn!(%error,"Scorecard unavailable");
                        Ok(response
                            .content("Scorecard unavailable.")
                            .embeds(super::scoreboard(&detail, &[])))
                    }
                };
            }
            "scoreboard" => {
                let state = state.lock().await;
                let friends = state
                    .file
                    .live_friends
                    .get(&detail.match_id)
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                return Ok(response
                    .content(format!("**Scoreboard · {}**", detail.match_id))
                    .embeds(super::scoreboard(&detail, friends)));
            }
            "builds" | "player" => return Ok(builds(&detail, slot)),
            "teams" => ("Team stats", teams(players)),
            "awards" => ("Match awards", awards(players)),
            "aim" => ("Accuracy", aim(players)),
            "lanes" => {
                let stats: Lanes = api
                    .get(&format!(
                        "matches/{}/lane-stats",
                        super::identifier_segment(&detail.uuid)
                    ))
                    .await?;
                ("Lane snapshots", lanes(players, &stats))
            }
            _ => return Ok(response.content("This button is no longer supported.")),
        };
    let embed = CreateEmbed::new()
        .title(format!("{title} · {}", detail.match_id))
        .description(if body.is_empty() {
            "No data recorded.".into()
        } else {
            body
        });
    Ok(response.embed(embed))
}

pub(super) fn name(player: &ApiDetailPlayer) -> String {
    let hero = safe_embed_text(&player.hero.name, 36);
    match &player.member {
        Some(member) => format!("{hero} · {}", safe_embed_text(&member.name, 28)),
        None => hero,
    }
}

pub(super) fn player_menu(
    detail: &ApiMatchDetail,
    selected: &ApiDetailPlayer,
    panel: &str,
) -> CreateSelectMenu {
    let options = detail
        .players
        .iter()
        .take(25)
        .map(|p| {
            CreateSelectMenuOption::new(
                format!("{} · {}", p.slot, name(p))
                    .chars()
                    .take(50)
                    .collect::<String>(),
                p.slot.to_string(),
            )
            .default_selection(p.slot == selected.slot)
        })
        .collect();
    CreateSelectMenu::new(
        format!("match:{panel}:{}", detail.uuid),
        CreateSelectMenuKind::String { options },
    )
}

fn builds(detail: &ApiMatchDetail, slot: Option<u32>) -> EditInteractionResponse {
    let selected = detail
        .players
        .iter()
        .find(|p| Some(p.slot) == slot)
        .unwrap_or(&detail.players[0]);
    let menu = player_menu(detail, selected, "player");
    let mut body = String::new();
    for item in selected.build.iter().filter(|item| item.kind == "item") {
        let sale = item
            .sold_t
            .map(|t| format!(" · sold {}", format_duration(t)))
            .unwrap_or_default();
        let line = format!(
            "`{}` {}{sale}\n",
            format_duration(item.t),
            safe_embed_text(&item.name, 80)
        );
        if body.len() + line.len() > 4050 {
            body.push_str("… More purchases omitted.");
            break;
        }
        body.push_str(&line);
    }
    if body.is_empty() {
        body.push_str("No item purchases recorded.");
    }
    let embed = CreateEmbed::new()
        .title(format!("{} · Builds · {}", name(selected), detail.match_id))
        .description(body);
    EditInteractionResponse::new()
        .content("")
        .embed(embed)
        .components(vec![CreateActionRow::SelectMenu(menu)])
}

fn teams(players: &[ApiDetailPlayer]) -> String {
    let mut rows = vec![];
    for (index, team) in TEAM_NAMES.iter().enumerate() {
        let sum = |stat: fn(&ApiDetailPlayer) -> u32| {
            players
                .iter()
                .filter(|p| p.team == index as i32)
                .map(stat)
                .sum::<u32>()
        };
        rows.push(format!(
            "**{team}**\n{} / {} / {} KDA\n{} souls · {} hero damage · {} healing",
            sum(|p| p.kills),
            sum(|p| p.deaths),
            sum(|p| p.assists),
            sum(|p| p.souls),
            sum(|p| p.hero_damage),
            sum(|p| p.healing)
        ));
    }
    rows.join("\n\n")
}

fn awards(players: &[ApiDetailPlayer]) -> String {
    let mut rows = vec![];
    let mut award = |label: &str, stat: fn(&ApiDetailPlayer) -> u32| {
        if let Some(best) = players.iter().map(stat).max().filter(|v| *v > 0) {
            let winners = players
                .iter()
                .filter(|p| stat(p) == best)
                .map(|p| safe_embed_text(&p.hero.name, 24))
                .collect::<Vec<_>>();
            rows.push(format!("**{label} · {best}**\n{}", winners.join(", ")));
        }
    };
    award("Most kills", |p| p.kills);
    award("Most assists", |p| p.assists);
    award("Top hero damage", |p| p.hero_damage);
    award("Most healing", |p| p.healing);
    award("Most souls", |p| p.souls);
    rows.join("\n\n")
}

fn aim(players: &[ApiDetailPlayer]) -> String {
    players
        .iter()
        .map(|p| {
            let a = &p.aim;
            let shots = a.shots_hit + a.shots_missed;
            let label = name(p);
            if shots == 0 {
                return format!("**{label}** · No shots recorded");
            }
            format!(
                "**{label}** · {:.1}% ({}/{shots})\n{} hero hits · {} hero crits",
                accuracy(p) * 100.0,
                a.shots_hit,
                a.hero_hits,
                a.hero_crits
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn lanes(players: &[ApiDetailPlayer], stats: &Lanes) -> String {
    let mut groups = BTreeMap::<_, Vec<String>>::new();
    let number = |v: Option<u32>| v.map(|n| n.to_string()).unwrap_or_else(|| "—".into());
    for p in players {
        let label = format!("{} {}", if p.team == 0 { "🟠" } else { "🔵" }, name(p));
        let row = match stats
            .players
            .iter()
            .find(|s| s.slot == p.slot)
            .and_then(|s| Some((s, s.snapshot_time_s?)))
        {
            Some((s, time)) => format!(
                "{label} · {}\n{} souls · {} damage · {} denies",
                format_duration(time),
                number(s.souls.net_worth),
                number(s.hero_damage),
                number(s.denies)
            ),
            _ => format!("{label} · No snapshot"),
        };
        groups.entry(p.assigned_lane).or_default().push(row);
    }
    groups
        .into_iter()
        .map(|(lane, rows)| format!("**Lane {}**\n{}", number(lane), rows.join("\n")))
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires a live read API and a match with purchases and lane snapshots"]
    async fn preview_match_panels() {
        let api = ApiClient {
            http: reqwest::Client::new(),
            base_url: std::env::var("SINGULARITY_DISCORD_API_URL").unwrap(),
            token: std::env::var("SINGULARITY_DISCORD_READ_TOKEN").ok(),
        };
        let uuid = std::env::var("SINGULARITY_PREVIEW_UUID").unwrap();
        let mut selected = None;
        let state = tokio::sync::Mutex::new(crate::discord::State {
            path: Default::default(),
            file: crate::discord::empty_state(),
        });
        for panel in [
            "scoreboard",
            "builds",
            "player",
            "lanes",
            "teams",
            "awards",
            "aim",
            "replay",
            "replay-player",
        ] {
            let response = render(&api, panel, &uuid, selected, &state).await.unwrap();
            let json = serde_json::to_value(response).unwrap();
            if panel == "scoreboard" {
                assert_eq!(json["embeds"].as_array().unwrap().len(), 2);
                continue;
            }
            let embed = &json["embeds"][0];
            if panel.starts_with("replay") {
                let menu = &json["components"][0]["components"][0];
                assert_eq!(menu["custom_id"], format!("match:replay-player:{uuid}"));
                if panel == "replay-player" {
                    assert_eq!(menu["options"][1]["default"], true);
                }
                let fields = embed["fields"].as_array().unwrap();
                assert!(fields.iter().any(|field| field["name"] == "Jungle"));
                assert!(fields.iter().all(|field| {
                    field["value"]
                        .as_str()
                        .is_some_and(|text| (1..=1024).contains(&text.encode_utf16().count()))
                }));
                println!("{panel}: {} fields", fields.len());
                continue;
            }
            let body = embed["description"].as_str().unwrap();
            assert!((1..=4096).contains(&body.encode_utf16().count()));
            if panel == "builds" {
                let options = json["components"][0]["components"][0]["options"]
                    .as_array()
                    .unwrap();
                selected = Some(options[1]["value"].as_str().unwrap().parse().unwrap());
            } else if panel == "player" {
                assert_eq!(
                    json["components"][0]["components"][0]["options"][1]["default"],
                    true
                );
                assert!(body.contains('`'));
            } else if panel == "lanes" {
                assert!(body.contains("denies"));
            }
            println!("{}: {} chars", embed["title"], body.len());
        }
    }
}
