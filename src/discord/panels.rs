use super::{
    ApiClient, ApiDetailPlayer, ApiError, ApiMatchDetail, TEAM_NAMES, accuracy, format_duration,
    safe_embed_text,
};
use serde::Deserialize;
use serenity::all::{
    ComponentInteraction, ComponentInteractionDataKind, CreateActionRow, CreateButton, CreateEmbed,
    CreateSelectMenu, CreateSelectMenuKind, CreateSelectMenuOption, EditInteractionResponse, Http,
};
use std::{collections::BTreeMap, fmt::Write};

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

const MORE: [(&str, &str); 9] = [
    ("scoreboard", "Scoreboard"),
    ("builds", "Item builds"),
    ("lanes", "Lane snapshots"),
    ("teams", "Team stats"),
    ("aim", "Accuracy"),
    ("awards", "Match awards"),
    ("rematches", "Rematch history"),
    ("previous", "Previous match"),
    ("next", "Next match"),
];

pub(super) fn buttons(uuid: &str, web: &str) -> Vec<CreateActionRow> {
    let button =
        |id: &str, label: &str| CreateButton::new(format!("match:{id}:{uuid}")).label(label);
    let options = MORE
        .into_iter()
        .map(|(id, label)| CreateSelectMenuOption::new(label, id))
        .collect();
    let url = format!("{}/m/{uuid}", web.trim_end_matches('/'));
    vec![
        CreateActionRow::Buttons(vec![
            button("card", "Scorecard").style(serenity::all::ButtonStyle::Primary),
            button("personal", "My stats"),
            button("replay", "Replay"),
            CreateButton::new_link(url).label("Website"),
        ]),
        CreateActionRow::SelectMenu(
            CreateSelectMenu::new(
                format!("match:more:{uuid}"),
                CreateSelectMenuKind::String { options },
            )
            .placeholder("Scoreboard, builds & more…"),
        ),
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
    // Only player pickers update an existing private message. The shared menu
    // and buttons (including those on earlier posts) always open a new one.
    let (panel, slot) = match (&click.data.kind, panel) {
        (ComponentInteractionDataKind::StringSelect { values }, "more") => {
            click.defer_ephemeral(http).await?;
            let choice = values.first().map(String::as_str).unwrap_or_default();
            let Some((id, _)) = MORE.iter().find(|(id, _)| *id == choice) else {
                click
                    .edit_response(
                        http,
                        EditInteractionResponse::new()
                            .content("Choose a match detail from the menu."),
                    )
                    .await?;
                return Ok(());
            };
            (*id, None)
        }
        (ComponentInteractionDataKind::StringSelect { values }, "player" | "replay-player") => {
            click.defer(http).await?;
            (
                panel,
                values.first().and_then(|value| value.parse::<u32>().ok()),
            )
        }
        (ComponentInteractionDataKind::Button, _) => {
            click.defer_ephemeral(http).await?;
            (panel, None)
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
    if recent.is_empty() {
        return Ok(response.embed(embed));
    }
    let svg = super::charts::versus(
        "This match",
        &format!("Previous {}", recent.len()),
        &game.hero,
        std::slice::from_ref(game),
        recent,
    );
    Ok(super::charts::Report { embed, svg }.response().await)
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
            "builds" | "player" => return Ok(builds(&detail, slot).await),
            "teams" => ("Team stats", teams(players)),
            "awards" => ("Match awards", awards(players)),
            "aim" => return Ok(player_report(&detail, None).await),
            "lanes" => {
                let stats: Lanes = api
                    .get(&format!(
                        "matches/{}/lane-stats",
                        super::identifier_segment(&detail.uuid)
                    ))
                    .await?;
                return Ok(player_report(&detail, Some(&stats)).await);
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

async fn builds(detail: &ApiMatchDetail, slot: Option<u32>) -> EditInteractionResponse {
    let selected = detail
        .players
        .iter()
        .find(|p| Some(p.slot) == slot)
        .unwrap_or(&detail.players[0]);
    let menu = player_menu(detail, selected, "player");
    let mut rows = vec![];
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
        if rows.len() < 24 {
            rows.push((
                item.icon.clone(),
                item.name.clone(),
                format!("{}{sale}", format_duration(item.t)),
            ));
        }
        body.push_str(&line);
    }
    if body.is_empty() {
        body.push_str("No item purchases recorded.");
    }
    let embed = CreateEmbed::new()
        .title(format!("{} · Builds · {}", name(selected), detail.match_id))
        .description(body);
    let response = EditInteractionResponse::new()
        .clear_attachments()
        .content("")
        .embed(embed)
        .components(vec![CreateActionRow::SelectMenu(menu)]);
    match super::scorecard::strip(&format!("{} · Purchase order", selected.hero.name), rows).await
    {
        Some(image) => response.new_attachment(image),
        None => response,
    }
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
                .map(name)
                .collect::<Vec<_>>();
            rows.push(format!("{label} · **{best}** · {}", winners.join(", ")));
        }
    };
    award("Most kills", |p| p.kills);
    award("Most assists", |p| p.assists);
    award("Top hero damage", |p| p.hero_damage);
    award("Most healing", |p| p.healing);
    award("Most souls", |p| p.souls);
    rows.join("\n")
}

async fn player_report(detail: &ApiMatchDetail, stats: Option<&Lanes>) -> EditInteractionResponse {
    let (title, body) = match stats {
        Some(lanes_data) => ("Lane snapshots", lanes(&detail.players, lanes_data)),
        None => ("Accuracy", aim(&detail.players)),
    };
    let heading = format!("{title} · {}", detail.match_id);
    let response = EditInteractionResponse::new();
    // Preserve the numbers for screen readers and fall back to the text panel
    // if the description won't fit or both chart renderers are occupied.
    if body.encode_utf16().count() <= 1024
        && let Some(image) = super::scorecard::chart(player_chart(detail, stats)).await
    {
        return response
            .content(format!("**{heading}**"))
            .new_attachment(image.description(body));
    }
    response.embed(CreateEmbed::new().title(heading).description(body))
}

fn player_chart(detail: &ApiMatchDetail, stats: Option<&Lanes>) -> String {
    use super::scorecard::escape;

    let mut players: Vec<_> = detail.players.iter().collect();
    if stats.is_some() {
        players.sort_by_key(|p| (p.assigned_lane, p.team));
    } else {
        players.sort_by_key(|p| p.team);
    }
    let peak = stats
        .into_iter()
        .flat_map(|s| &s.players)
        .filter(|s| s.snapshot_time_s.is_some())
        .filter_map(|s| s.souls.net_worth)
        .max()
        .unwrap_or(1)
        .max(1);
    let mut svg = super::charts::canvas(92 + 63 * players.len());
    let headings = if stats.is_some() {
        ["Lane", "Player", "Net worth", "Time", "Damage", "Denies"]
    } else {
        [
            "Team",
            "Player",
            "Accuracy",
            "Hits / shots",
            "Hero hits",
            "Crits",
        ]
    };
    for (x, label) in [54, 181, 434, 639, 783, 886].into_iter().zip(headings) {
        write!(svg, r##"<text x="{x}" y="43" text-anchor="middle" font-size="19" fill="#b5c3dd">{label}</text>"##).unwrap();
    }
    for (index, p) in players.iter().enumerate() {
        let y = 68 + 63 * index;
        let colour = if p.team == 0 { "#ffb46b" } else { "#77c6ff" };
        let (group, value, fraction, columns) = if let Some(lanes) = stats {
            let snapshot = lanes
                .players
                .iter()
                .find(|s| s.slot == p.slot && s.snapshot_time_s.is_some());
            let worth = snapshot.and_then(|s| s.souls.net_worth);
            (
                number(p.assigned_lane),
                number(worth),
                f64::from(worth.unwrap_or_default()) / f64::from(peak),
                [
                    snapshot
                        .and_then(|s| s.snapshot_time_s)
                        .map(format_duration)
                        .unwrap_or_else(|| "—".into()),
                    number(snapshot.and_then(|s| s.hero_damage)),
                    number(snapshot.and_then(|s| s.denies)),
                ],
            )
        } else {
            let a = &p.aim;
            let shots = a.shots_hit + a.shots_missed;
            let rate = accuracy(p);
            (
                if p.team == 0 { "HK" } else { "AM" }.to_owned(),
                if shots == 0 {
                    "—".into()
                } else {
                    format!("{:.1}%", rate * 100.)
                },
                rate,
                [
                    format!("{} / {shots}", a.shots_hit),
                    a.hero_hits.to_string(),
                    a.hero_crits.to_string(),
                ],
            )
        };
        let width = (fraction * 156.).round() as usize;
        let hero = escape(&p.hero.name, 15);
        let background = if index % 2 == 0 { "#182131" } else { "#101622" };
        write!(svg, r##"<g transform="translate(0 {y})">
            <rect width="940" height="63" fill="{background}"/>
            <rect x="12" y="12" width="5" height="39" rx="2" fill="{colour}"/>
            <text x="54" y="39" text-anchor="middle" fill="{colour}">{group}</text>
            <rect x="295" y="23" width="156" height="16" rx="5" fill="#2a384e"/>
            <rect x="295" y="23" width="{width}" height="16" rx="5" fill="{colour}"/>
            <text x="540" y="39" text-anchor="end" fill="{colour}" font-weight="bold">{value}</text>"##).unwrap();
        if let Some(member) = &p.member {
            let member = escape(&member.name, 13);
            write!(svg, r##"<text x="102" y="27" font-weight="bold">{member}</text><text x="102" y="51" font-size="18" fill="#b5c3dd">{hero}</text>"##).unwrap();
        } else {
            write!(svg, r#"<text x="102" y="39">{hero}</text>"#).unwrap();
        }
        for (x, text) in [639, 783, 886].into_iter().zip(columns) {
            write!(
                svg,
                r#"<text x="{x}" y="39" text-anchor="middle">{text}</text>"#
            )
            .unwrap();
        }
        svg.push_str("</g>");
    }
    svg.push_str("</svg>");
    svg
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

fn number(v: Option<u32>) -> String {
    v.map(|n| n.to_string()).unwrap_or_else(|| "—".into())
}

fn lanes(players: &[ApiDetailPlayer], stats: &Lanes) -> String {
    let mut groups = BTreeMap::<_, Vec<String>>::new();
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
            if matches!(panel, "aim" | "lanes") {
                let alt = json["attachments"][0]["description"].as_str().unwrap();
                assert!(alt.contains(if panel == "lanes" {
                    "denies"
                } else {
                    "hero crits"
                }));
                if let Ok(dir) = std::env::var("SINGULARITY_PREVIEW_DIR") {
                    let detail = api.get_match(&uuid).await.unwrap();
                    let stats = if panel == "lanes" {
                        Some(
                            api.get(&format!("matches/{uuid}/lane-stats"))
                                .await
                                .unwrap(),
                        )
                    } else {
                        None
                    };
                    let image =
                        super::super::scorecard::chart(player_chart(&detail, stats.as_ref()))
                            .await
                            .unwrap();
                    std::fs::write(
                        std::path::Path::new(&dir).join(format!("{panel}.png")),
                        image.data,
                    )
                    .unwrap();
                }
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
            }
            println!("{}: {} chars", embed["title"], body.len());
        }
    }
}
