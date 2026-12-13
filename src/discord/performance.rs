use super::{
    ApiError, CommandInteraction, CommandOptionType, CreateCommand, CreateCommandOption,
    CreateEmbed, Reply, Service, integer_option, parse_account_id, safe_embed_text, string_option,
};
use crate::read_api::players::{Game, History};
use serenity::all::CreateAutocompleteResponse;
use serenity::all::{
    ComponentInteraction, ComponentInteractionDataKind, CreateActionRow, CreateSelectMenu,
    CreateSelectMenuKind, CreateSelectMenuOption, EditInteractionResponse, Http,
};
use std::collections::{BTreeMap, HashMap};

#[derive(serde::Deserialize)]
struct Choices {
    players: Vec<String>,
    heroes: Vec<String>,
}

pub(super) async fn autocomplete(
    service: &Service,
    command: &CommandInteraction,
) -> CreateAutocompleteResponse {
    let mut response = CreateAutocompleteResponse::new();
    let Some(input) = command.data.autocomplete() else {
        return response;
    };
    if command.channel_id != service.config.channel_id {
        return response;
    }
    let api = &service.api;
    let req = api
        .http
        .get(format!("{}/live/choices", api.root()))
        .timeout(std::time::Duration::from_millis(1500));
    let Ok(data) = api.request::<Choices>(req).await else {
        return response;
    };
    let mut names = if input.name == "hero" {
        data.heroes
    } else {
        data.players
    };
    if is_command(&command.data.name) && input.name != "hero" {
        names.extend(
            service
                .state
                .lock()
                .await
                .file
                .links
                .values()
                .map(|l| l.discord_name.clone()),
        );
    }
    let query = input.value.trim().to_lowercase();
    names.retain(|s| {
        !s.is_empty()
            && s.encode_utf16().count() <= if input.name == "hero" { 60 } else { 100 }
            && s.to_lowercase().contains(&query)
    });
    names.sort_by_key(|s| (!s.to_lowercase().starts_with(&query), s.to_lowercase()));
    names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    for name in names.into_iter().take(25) {
        response = response.add_string_choice(&name, &name);
    }
    response
}

pub(super) fn is_command(name: &str) -> bool {
    matches!(name, "compare" | "duo" | "hero" | "form")
}

pub(super) fn commands() -> Vec<CreateCommand> {
    let pair = |name, description| {
        let mut command = CreateCommand::new(name).description(description);
        for key in ["first", "second"] {
            command = command.add_option(
                CreateCommandOption::new(
                    CommandOptionType::String,
                    key,
                    "Member name, linked Discord name or Steam ID",
                )
                .required(true)
                .set_autocomplete(true)
                .max_length(100),
            );
        }
        command
    };
    let individual = |name, description| {
        CreateCommand::new(name)
            .description(description)
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::String,
                    "player",
                    "Member or Steam ID; defaults to your linked account",
                )
                .set_autocomplete(true)
                .max_length(100),
            )
            .add_option(
                CreateCommandOption::new(CommandOptionType::String, "hero", "Filter by hero name")
                    .set_autocomplete(true)
                    .max_length(60),
            )
    };
    vec![
        individual(
            "hero",
            "Show your most played and strongest heroes, or inspect one hero",
        ),
        individual("form", "Compare recent results with the preceding games").add_option(
            CreateCommandOption::new(
                CommandOptionType::Integer,
                "last",
                "Games per period (default 10)",
            )
            .add_int_choice("5 games", 5)
            .add_int_choice("10 games", 10)
            .add_int_choice("20 games", 20),
        ),
        pair("compare", "Compare two players side by side")
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::String,
                    "hero",
                    "Only games on this hero",
                )
                .set_autocomplete(true),
            )
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::Integer,
                    "last",
                    "Latest matching games per player",
                )
                .min_int_value(1)
                .max_int_value(100),
            ),
        pair(
            "duo",
            "Compare playing together and apart, lanes and hero pairs",
        ),
    ]
}

pub(super) async fn history(service: &Service, input: &str) -> Result<History, ApiError> {
    let input = input.trim();
    let linked = {
        let state = service.state.lock().await;
        state
            .file
            .links
            .values()
            .find(|link| link.discord_name.eq_ignore_ascii_case(input))
            .cloned()
    };
    let key = parse_account_id(input)
        .or_else(|| linked.as_ref().map(|l| l.account_id))
        .map_or_else(|| input.to_owned(), |id| id.to_string());
    let api = &service.api;
    let mut data: History = api
        .request(
            api.http
                .post(format!("{}/live/history", api.root()))
                .header("content-type", "application/json")
                .body(serde_json::to_vec(&key).expect("string serializes")),
        )
        .await?;
    if let Some(link) = linked {
        data.name = link.discord_name;
    }
    data.name = safe_embed_text(&data.name, 40);
    Ok(data)
}

pub(super) struct Profile {
    created: u64,
    owner: u64,
    pages: [CreateEmbed; 3],
}

fn profile_page(id: u64, page: usize, embed: CreateEmbed) -> EditInteractionResponse {
    let options = ["Hero mastery", "Recent form", "Personal records"]
        .into_iter()
        .enumerate()
        .map(|(i, label)| {
            CreateSelectMenuOption::new(label, i.to_string()).default_selection(i == page)
        })
        .collect();
    EditInteractionResponse::new()
        .embed(embed.colour(0x5865F2))
        .components(vec![CreateActionRow::SelectMenu(CreateSelectMenu::new(
            format!("profile:{id}"),
            CreateSelectMenuKind::String { options },
        ))])
}

pub(super) async fn select_profile(
    service: &Service,
    http: &Http,
    click: &ComponentInteraction,
) -> Result<(), Box<serenity::Error>> {
    let Some(id) = click
        .data
        .custom_id
        .strip_prefix("profile:")
        .and_then(|s| s.parse::<u64>().ok())
    else {
        return Ok(());
    };
    let ComponentInteractionDataKind::StringSelect { values } = &click.data.kind else {
        return Ok(());
    };
    let Some(page) = values.first().and_then(|s| s.parse::<usize>().ok()) else {
        return Ok(());
    };
    let embed = service
        .profiles
        .lock()
        .await
        .get(&id)
        .filter(|p| {
            p.owner == click.user.id.get() && super::now_seconds().saturating_sub(p.created) < 900
        })
        .and_then(|p| p.pages.get(page))
        .cloned();
    if let Some(embed) = embed {
        click.defer(http).await?;
        click
            .edit_response(http, profile_page(id, page, embed))
            .await?;
    } else {
        click.defer_ephemeral(http).await?;
        click
            .edit_response(
                http,
                EditInteractionResponse::new().content("Profile unavailable. Run `/hero` again."),
            )
            .await?;
    }
    Ok(())
}

fn records(title: &str, games: &[Game]) -> CreateEmbed {
    let mut embed = CreateEmbed::new().title(format!("{title} · Personal records"));
    for (label, score) in [
        (
            "Kills",
            (|g: &Game| Some(g.kills)) as fn(&Game) -> Option<u32>,
        ),
        ("Assists", |g| Some(g.assists)),
        ("Hero damage", |g| g.damage),
        ("Souls", |g| Some(g.souls)),
    ] {
        if let Some((value, g)) = games
            .iter()
            .filter_map(|g| Some((score(g)?, g)))
            .max_by_key(|(v, _)| *v)
        {
            embed = embed.field(
                label,
                format!(
                    "**{value}** · {} · `{}`",
                    safe_embed_text(&g.hero, 32),
                    g.id
                ),
                false,
            );
        }
    }
    embed
}

pub(super) async fn handle(
    service: &Service,
    command: &CommandInteraction,
) -> Result<Reply, ApiError> {
    if command.channel_id != service.config.channel_id {
        return Err(ApiError(format!(
            "Use this command in <#{}>.",
            service.config.channel_id
        )));
    }
    let opts = command.data.options();
    if matches!(command.data.name.as_str(), "hero" | "form") {
        let input = match string_option(&opts, "player") {
            Some(name) => name,
            None => service.linked_account(command.user.id).await?.to_string(),
        };
        let mut data = history(service, &input).await?;
        let hero = string_option(&opts, "hero");
        if let Some(name) = &hero {
            data.games
                .retain(|g| g.hero.eq_ignore_ascii_case(name.trim()));
            if data.games.is_empty() {
                return Err(ApiError(
                    "No games on that hero. Use /hero to see recorded picks.".into(),
                ));
            }
        }
        let title = if let Some(game) = data.games.first()
            && data.games.iter().all(|g| g.hero == game.hero)
        {
            format!("{} · {}", data.name, safe_embed_text(&game.hero, 40))
        } else {
            data.name
        };
        if data.games.is_empty() {
            return Ok(Reply::Text("No games recorded yet.".into()));
        }
        let page = usize::from(command.data.name == "form");
        let pages = [
            mastery(&data.games).title(format!("{title} · Hero mastery")),
            form(
                &data.games,
                integer_option(&opts, "last").unwrap_or(10) as usize,
            )
            .title(format!("{title} · Recent form")),
            records(&title, &data.games),
        ];
        let id = command.id.get();
        let response = profile_page(id, page, pages[page].clone());
        let mut profiles = service.profiles.lock().await;
        let created = super::now_seconds();
        profiles.retain(|_, p| created.saturating_sub(p.created) < 900);
        if profiles.len() >= 64 {
            profiles.pop_first();
        }
        profiles.insert(
            id,
            Profile {
                created,
                owner: command.user.id.get(),
                pages,
            },
        );
        return Ok(Reply::Panel(Box::new(response)));
    }
    let first = string_option(&opts, "first").unwrap_or_default();
    let second = string_option(&opts, "second").unwrap_or_default();
    let (mut a, mut b) = tokio::try_join!(history(service, &first), history(service, &second))?;
    if a.account == b.account {
        return Err(ApiError("Choose two different players.".into()));
    }
    if command.data.name == "duo" {
        let (embed, svg) = duo(&a, &b);
        let embed = embed.colour(0x5865F2);
        let Some(svg) = svg else {
            return Ok(Reply::Embed(Box::new(embed)));
        };
        let report = super::charts::Report { embed, svg };
        return Ok(Reply::Panel(Box::new(report.response().await)));
    }
    let hero = string_option(&opts, "hero");
    for player in [&mut a, &mut b] {
        if let Some(hero) = &hero {
            player
                .games
                .retain(|g| g.hero.eq_ignore_ascii_case(hero.trim()));
        }
    }
    let title = hero.map_or_else(
        || "Player comparison".into(),
        |h| format!("Comparison · {}", safe_embed_text(&h, 40)),
    );
    let window = integer_option(&opts, "last").unwrap_or(0) as usize;
    Ok(super::charts::compare(service, command, &title, &a, &b, window).await)
}

fn form(games: &[Game], window: usize) -> CreateEmbed {
    let (recent, older) = games.split_at(window.min(games.len()));
    let results = recent
        .iter()
        .map(|g| if g.team == g.winner { "🟩" } else { "🟥" })
        .collect::<String>();
    let mut embed = CreateEmbed::new()
        .description(format!("Latest first · 🟩 Win · 🟥 Loss\n{results}"))
        .field(format!("Last {}", recent.len()), summary(recent), true);
    if older.len() >= window {
        let previous = &older[..window];
        let rate = |slice: &[Game]| {
            100.0 * slice.iter().filter(|g| g.team == g.winner).count() as f64 / window as f64
        };
        embed = embed
            .field(format!("Previous {window}"), summary(previous), true)
            .field(
                "Win rate change",
                format!("{:+.0} percentage points", rate(recent) - rate(previous)),
                false,
            );
    } else {
        embed = embed.field(
            "Comparison",
            format!(
                "Need {} more games for two full periods.",
                2 * window - games.len()
            ),
            false,
        );
    }
    embed
}

fn mastery(games: &[Game]) -> CreateEmbed {
    let mut groups = BTreeMap::new();
    for game in games {
        groups
            .entry(&game.hero)
            .or_insert_with(Vec::new)
            .push(game.team == game.winner);
    }
    let mut heroes: Vec<_> = groups.into_iter().collect();
    heroes.sort_by_key(|(_, games)| std::cmp::Reverse(games.len()));
    let mut embed =
        CreateEmbed::new().description(format!("{} games · {} heroes", games.len(), heroes.len()));
    let trends = heroes
        .iter()
        .filter(|(_, results)| results.len() >= 10)
        .filter_map(|(hero, results)| {
            let wins = |games: &[bool]| games.iter().filter(|won| **won).count() as i32;
            let change = (wins(&results[..5]) - wins(&results[5..10])) * 20;
            (change != 0).then_some((change, hero))
        });
    let mut changes = Vec::new();
    for (label, entry) in [
        (
            "Rising",
            trends.clone().filter(|(d, _)| *d > 0).max_by_key(|v| v.0),
        ),
        (
            "Falling",
            trends.filter(|(d, _)| *d < 0).min_by_key(|v| v.0),
        ),
    ] {
        if let Some((delta, hero)) = entry {
            changes.push(format!(
                "{label} · {} · {delta:+} pp",
                safe_embed_text(hero, 40)
            ));
        }
    }
    if !changes.is_empty() {
        embed = embed.field(
            "Win rate · last 5 vs previous 5 per hero",
            changes.join("\n"),
            false,
        );
    }
    if heroes.len() == 1 {
        return embed
            .field("All games", summary(games), true)
            .field("Last five", summary(&games[..5.min(games.len())]), true)
            .field("Last played", format!("<t:{}:R>", games[0].start), false);
    }
    let line = |(hero, results): &(&String, Vec<bool>)| {
        format!(
            "**{}** · {}",
            safe_embed_text(hero, 40),
            record(results.iter().copied())
        )
    };
    let picks = heroes.iter().take(6).map(line).collect::<Vec<_>>();
    embed = embed.field("Most played", picks.join("\n"), false);
    heroes.retain(|(_, games)| games.len() >= 5);
    let rate = |games: &[bool]| games.iter().filter(|w| **w).count() as f64 / games.len() as f64;
    heroes.sort_by(|a, b| rate(&b.1).total_cmp(&rate(&a.1)));
    if !heroes.is_empty() {
        embed = embed.field(
            "Highest win rate · 5+ games",
            heroes
                .iter()
                .take(3)
                .map(line)
                .collect::<Vec<_>>()
                .join("\n"),
            false,
        );
    }
    embed
}

fn record(games: impl Iterator<Item = bool>) -> String {
    let (n, w) = games.fold((0, 0), |(n, w), won| (n + 1, w + u32::from(won)));
    if n == 0 {
        return "No games".into();
    }
    format!(
        "{w}W–{}L · {:.0}%",
        n - w,
        100.0 * f64::from(w) / f64::from(n)
    )
}

pub(super) fn summary(games: &[Game]) -> String {
    if games.is_empty() {
        return "No matching games.".into();
    }
    let total = |stat: fn(&Game) -> u32| games.iter().map(|g| f64::from(stat(g))).sum::<f64>();
    let kda = (total(|g| g.kills) + total(|g| g.assists)) / total(|g| g.deaths).max(1.0);
    let ratio = |n: f64, d: f64| {
        if d > 0.0 {
            format!("{:.0}", n / d)
        } else {
            "—".into()
        }
    };
    let dpm = ratio(
        60.0 * total(|g| g.damage.unwrap_or(0)),
        total(|g| if g.damage.is_some() { g.seconds } else { 0 }),
    );
    let spm = ratio(60.0 * total(|g| g.souls), total(|g| g.seconds));
    let hits = total(|g| g.hits);
    let accuracy = if hits + total(|g| g.misses) > 0.0 {
        format!("{}%", ratio(100.0 * hits, hits + total(|g| g.misses)))
    } else {
        "—".into()
    };
    let impacts = games.iter().filter_map(|g| g.impact);
    let impact = match impacts.clone().count() {
        0 => "—".into(),
        n => format!("{:.2}", impacts.sum::<f64>() / n as f64),
    };
    format!(
        "**{}**\nKDA · {kda:.2}\nDamage/min · {dpm}\nSouls/min · {spm}\nAccuracy · {accuracy}\nImpact · {impact}",
        record(games.iter().map(|g| g.team == g.winner))
    )
}

fn duo(a: &History, b: &History) -> (CreateEmbed, Option<String>) {
    let index = |h: &History| {
        h.games
            .iter()
            .map(|g| (g.id, g.team))
            .collect::<HashMap<_, _>>()
    };
    let (left, right) = (index(a), index(b));
    let apart = |h: &History, other: &HashMap<u64, u32>| {
        record(
            h.games
                .iter()
                .filter(|g| !other.contains_key(&g.id))
                .map(|g| g.team == g.winner),
        )
    };
    let by_id: HashMap<_, _> = b.games.iter().map(|g| (g.id, g)).collect();
    let shared: Vec<_> = a
        .games
        .iter()
        .filter_map(|g| {
            let other = by_id.get(&g.id)?;
            (other.team == g.team).then_some((g, *other))
        })
        .collect();
    let mut embed = CreateEmbed::new()
        .title(format!("{} + {}", a.name, b.name))
        .field(
            "Together",
            record(shared.iter().map(|(g, _)| g.team == g.winner)),
            false,
        )
        .field(
            format!("{} without {}", a.name, b.name),
            apart(a, &right),
            true,
        )
        .field(
            format!("{} without {}", b.name, a.name),
            apart(b, &left),
            true,
        );
    if shared.is_empty() {
        return (embed, None);
    }
    let mut combos = BTreeMap::new();
    let (mut streak, mut longest) = (0, 0);
    for (g, h) in &shared {
        let won = g.team == g.winner;
        streak = if won { streak + 1 } else { 0 };
        longest = longest.max(streak);
        combos
            .entry((&g.hero, &h.hero))
            .or_insert_with(Vec::new)
            .push(won);
    }
    let lanes = record(
        shared
            .iter()
            .filter(|(g, h)| g.lane.is_some_and(|l| l > 0) && g.lane == h.lane)
            .map(|(g, _)| g.team == g.winner),
    );
    embed = embed
        .field("Shared lane · match results", lanes, false)
        .field("Longest win streak", longest.to_string(), true);
    let mut pairs: Vec<_> = combos
        .into_iter()
        .filter(|(_, results)| results.len() >= 2)
        .collect();
    let rate = |v: &Vec<bool>| v.iter().filter(|w| **w).count() as f64 / v.len() as f64;
    pairs.sort_by(|a, b| {
        rate(&b.1)
            .total_cmp(&rate(&a.1))
            .then(b.1.len().cmp(&a.1.len()))
    });
    for (label, entry) in [
        ("Best pair · 2+ games", pairs.first()),
        (
            "Lowest pair · 2+ games",
            pairs.last().filter(|p| rate(&p.1) < rate(&pairs[0].1)),
        ),
    ] {
        if let Some(((x, y), results)) = entry {
            embed = embed.field(
                label,
                format!(
                    "{} + {} · {}",
                    safe_embed_text(x, 36),
                    safe_embed_text(y, 36),
                    record(results.iter().copied())
                ),
                false,
            );
        }
    }
    let recent = shared
        .iter()
        .take(5)
        .map(|(g, h)| {
            format!(
                "{} `{}` · {} + {}",
                if g.team == g.winner { "W" } else { "L" },
                g.id,
                safe_embed_text(&g.hero, 32),
                safe_embed_text(&h.hero, 32)
            )
        })
        .collect::<Vec<_>>();
    let favourite = pairs.iter().max_by_key(|(_, v)| v.len()).map_or_else(
        || "No repeat pair yet".into(),
        |((x, y), v)| format!("Most played · {x} + {y} · {} games", v.len()),
    );
    let results = shared.iter().map(|(g, _)| g.team == g.winner);
    let svg = super::charts::form_card(
        &format!("{} + {}", a.name, b.name),
        &favourite,
        &record(results.clone()),
        results,
    );
    (
        embed.field("Recent games", recent.join("\n"), false),
        Some(svg),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mastery_compares_each_hero_independently_after_ten_games() {
        let mut games = Vec::new();
        for i in 0..10 {
            for (hero, won) in [("Haze", i < 5), ("Vyper", i >= 5), ("Mina", i < 5)] {
                if hero == "Mina" && i == 9 {
                    continue;
                }
                games.push(Game {
                    hero: hero.into(),
                    winner: u32::from(!won),
                    ..Game::default()
                });
            }
        }
        let data = serde_json::to_value(mastery(&games)).unwrap();
        assert_eq!(
            data["fields"][0]["value"],
            "Rising · Haze · +100 pp\nFalling · Vyper · -100 pp"
        );
    }

    #[test]
    fn form_uses_two_full_non_overlapping_windows() {
        let games: Vec<_> = (0..11)
            .map(|i| Game {
                team: u32::from(i >= 5),
                ..Game::default()
            })
            .collect();
        let data = serde_json::to_value(form(&games, 5)).unwrap();
        assert_eq!(data["fields"][2]["value"], "+100 percentage points");
        let partial = serde_json::to_value(form(&games[..9], 5)).unwrap();
        assert_eq!(partial["fields"][1]["name"], "Comparison");
    }

    #[test]
    fn opponents_are_neither_teammates_nor_solo_games() {
        let history = |account, team| History {
            account,
            name: account.to_string(),
            games: vec![
                Game {
                    id: 2,
                    team,
                    ..Game::default()
                },
                Game {
                    id: 1,
                    lane: Some(2),
                    ..Game::default()
                },
            ],
        };
        let data = serde_json::to_value(duo(&history(1, 0), &history(2, 1)).0).unwrap();
        assert_eq!(data["fields"][0]["value"], "1W–0L · 100%");
        assert_eq!(data["fields"][1]["value"], "No games");
        assert_eq!(data["fields"][3]["value"], "1W–0L · 100%");
    }
}
