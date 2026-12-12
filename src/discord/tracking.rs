use super::health;
use super::{
    ApiError, ApiLiveMatch, CommandInteraction, CommandOptionType, CreateCommand,
    CreateCommandOption, MatchPhase, Reply, Service, StateFile, TRACKED_WINDOW_SECONDS, cancelled,
    format_duration, integer_option, now_seconds, players_text, string_option,
};
use serde::Deserialize;

const COMMANDS: [(&str, &str); 7] = [
    (
        "weekly",
        "Show this week's group results or the previous week",
    ),
    ("live", "Show games currently reported by collectors"),
    ("scout", "Show the current lobby scouting report"),
    (
        "tracking",
        "Show match processing progress over the last day",
    ),
    (
        "status",
        "Check the API, collector activity and worker passes",
    ),
    ("recent", "Browse recent match results"),
    (
        "refresh",
        "Request recovery for a tracked match that has ended",
    ),
];

pub(super) fn is_command(name: &str) -> bool {
    COMMANDS.iter().any(|(id, _)| *id == name)
}

pub(super) fn commands() -> impl Iterator<Item = CreateCommand> {
    COMMANDS.into_iter().map(|(name, description)| {
        let command = CreateCommand::new(name).description(description);
        match name {
            "weekly" => command.add_option(
                CreateCommandOption::new(CommandOptionType::String, "period", "Week to show")
                    .add_string_choice("Current", "current")
                    .add_string_choice("Previous", "previous"),
            ),
            "status" => command.add_option(
                CreateCommandOption::new(
                    CommandOptionType::String,
                    "alerts",
                    "Private collector and worker alerts",
                )
                .add_string_choice("Enable DMs", "on")
                .add_string_choice("Disable DMs", "off"),
            ),
            "recent" => command.add_option(
                CreateCommandOption::new(CommandOptionType::Integer, "page", "Page of ten games")
                    .min_int_value(1)
                    .max_int_value(1001),
            ),
            "refresh" => command.add_option(
                CreateCommandOption::new(
                    CommandOptionType::String,
                    "match_id",
                    "Match ID from /tracking",
                )
                .required(true),
            ),
            _ => command,
        }
    })
}

#[derive(Deserialize)]
struct Recent {
    match_id: u64,
    start_time: u32,
    duration_s: u32,
    winning_team: i32,
}

pub(super) async fn handle(
    service: &Service,
    command: &CommandInteraction,
) -> Result<Reply, ApiError> {
    let options = command.data.options();
    let name = command.data.name.as_str();
    if command.channel_id != service.config.channel_id {
        return Ok(Reply::Text(format!(
            "Use this command in <#{}>.",
            service.config.channel_id
        )));
    }
    let api = &service.api;
    if name == "weekly" {
        let previous = string_option(&options, "period").as_deref() == Some("previous");
        let report = service
            .state
            .lock()
            .await
            .file
            .recaps
            .weekly(now_seconds(), previous);
        return Ok(match report {
            Some(report) => Reply::Panel(Box::new(report.response().await)),
            None => Reply::Text("No group results recorded for that week.".into()),
        });
    }
    if name == "recent" {
        let page = integer_option(&options, "page").unwrap_or(1).clamp(1, 1001);
        let matches: Vec<Recent> = api
            .get(&format!("matches?limit=10&offset={}", (page - 1) * 10))
            .await?;
        if matches.is_empty() {
            return Ok(Reply::Text("No games on this page.".into()));
        }
        let mut lines = vec![format!("**Recent matches · Page {page}**")];
        for game in matches {
            let winner = super::TEAM_NAMES
                .get(game.winning_team as usize)
                .copied()
                .unwrap_or("No winner");
            lines.push(format!(
                "`{}` · <t:{}:R> · {} · {winner}",
                game.match_id,
                game.start_time,
                format_duration(game.duration_s)
            ));
        }
        lines.push("Use `/match` with an ID for the recap and builds.".into());
        return Ok(Reply::Text(lines.join("\n")));
    }
    if name == "refresh" {
        let Some(id) = string_option(&options, "match_id")
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|id| *id > 0)
        else {
            return Ok(Reply::Text(
                "Enter the numeric match ID from `/tracking`.".into(),
            ));
        };
        if service.state.lock().await.file.processed(id) {
            return Ok(Reply::Text(format!(
                "Already processed. Use `/match identifier:{id}`."
            )));
        }
        let result: String = api
            .request(api.http.post(format!("{}/live/{id}/refresh", api.root())))
            .await?;
        let message = match result.as_str() {
            "queued" => "Queued for the next available lookup. Steam cooldowns still apply.",
            "stored" => "Match data has already been located. Waiting for processing.",
            "unconfirmed" => "No match end has been reported yet.",
            "disabled" => "Community recovery is disabled on this server.",
            _ => "No eligible match found. Check `/tracking` for recent games.",
        };
        return Ok(Reply::Text(format!("`{id}` · {message}")));
    }
    if name == "status"
        && let Some(choice) = string_option(&options, "alerts")
    {
        return health::subscribe(service, command.user.id.get(), choice == "on").await;
    }
    let now = now_seconds();
    let reports = api
        .list_live(now.saturating_sub(TRACKED_WINDOW_SECONDS))
        .await;
    if name == "status" {
        let Ok(reports) = reports else {
            return Ok(Reply::Text(
                "The bot is online but cannot read the tracking API.".into(),
            ));
        };
        let latest = reports
            .iter()
            .filter_map(|r| r.ended_at.or(r.started_at))
            .max();
        let mut lines = vec![
            "**Tracking API · Online**".into(),
            format!("Last collector report · {}", timestamp(latest)),
        ];
        let passes = health::read(api).await?;
        let collectors: Vec<_> = passes
            .iter()
            .filter(|(key, _)| key.starts_with("collector-"))
            .collect();
        let online = collectors
            .iter()
            .filter(|(key, at)| !health::stale(key, **at, now))
            .count();
        lines.push(if collectors.is_empty() {
            "No collector heartbeats received yet.".into()
        } else {
            format!("**Collectors · {online}/{} online**", collectors.len())
        });
        for (key, at) in collectors.into_iter().take(10) {
            lines.push(format!(
                "{} {key} · {}",
                health::indicator(key, *at, now),
                timestamp(Some(*at))
            ));
        }
        lines.push("**Last successful worker passes**".into());
        for worker in ["metadata", "parser", "replay"] {
            lines.push(format!(
                "{} {worker} · {}",
                passes
                    .get(worker)
                    .map_or("⚪", |at| health::indicator(worker, *at, now)),
                timestamp(passes.get(worker).copied())
            ));
        }
        lines.push("Use `/status alerts:on` or `/status alerts:off` for private alerts.".into());
        return Ok(Reply::Text(lines.join("\n")));
    }
    let mut reports = reports?;
    reports.sort_by_key(|r| std::cmp::Reverse(r.ended_at.or(r.started_at)));
    let state = service.state.lock().await;
    let linked = Service::linked_accounts(&state);
    let mut lines = vec![];
    let mut scout_message = None;
    for report in reports.into_iter().filter(|r| !cancelled(r)) {
        let id = report.match_id;
        let live = report.ended_at.is_none()
            && !state.file.processed(id)
            && report
                .started_at
                .is_some_and(|t| now.saturating_sub(t) < 4 * 3600);
        if name != "tracking" && !live {
            continue;
        }
        let mut line = format!("`{id}` · {}", progress(&report, &state.file, now));
        if live {
            let who = players_text(&report, &linked);
            if !who.is_empty() {
                line.push_str(&format!(" · {who}"));
            }
            if let (Some(guild), Some(message)) =
                (command.guild_id, state.file.live_messages.get(&id))
            {
                if !state.file.live_unfilled.contains(&id)
                    && !state.file.live_phases.contains_key(&id)
                {
                    scout_message.get_or_insert(*message);
                }
                line.push_str(&format!(
                    " · [Open lobby](https://discord.com/channels/{guild}/{}/{message})",
                    command.channel_id
                ));
            }
        }
        if lines.len() == 10 || lines.iter().map(String::len).sum::<usize>() + line.len() > 1850 {
            break;
        }
        lines.push(line);
    }
    drop(state);
    if lines.is_empty() {
        return Ok(Reply::Text(
            if name == "tracking" {
                "No matches reported in the last day."
            } else {
                "No live matches reported."
            }
            .into(),
        ));
    }
    let heading = match name {
        "tracking" => "Match tracking · Last 24h",
        "scout" => "Scouting · Open a lobby for the team cards",
        _ => "Live matches",
    };
    let content = format!("**{heading}**\n{}", lines.join("\n"));
    // Reuse the existing cards without consuming another broadcast slot.
    // Keep the jump links if the bot lacks Read Message History.
    if name == "scout"
        && let Some(id) = scout_message
    {
        let http = service.http.lock().await.clone();
        if let Some(http) = http
            && let Ok(message) = command
                .channel_id
                .message(&http, serenity::all::MessageId::new(id))
                .await
            && !message.embeds.is_empty()
        {
            return Ok(Reply::Post(super::Post {
                content,
                embeds: message.embeds.into_iter().map(Into::into).collect(),
                components: vec![],
            }));
        }
    }
    Ok(Reply::Text(content))
}

fn timestamp(time: Option<u64>) -> String {
    time.map(|t| format!("<t:{t}:R>"))
        .unwrap_or_else(|| "No recent report".into())
}

fn progress(report: &ApiLiveMatch, state: &StateFile, now: u64) -> &'static str {
    let id = report.match_id;
    if state.processed(id) {
        return "✅ Processed";
    }
    if report.salts_stored {
        return "📥 Awaiting processing";
    }
    match MatchPhase::after_play(report, now) {
        Some(MatchPhase::Waiting) => "🟡 Awaiting data",
        Some(MatchPhase::Delayed) => "🟠 Delayed",
        _ if state.live_unfilled.contains(&id) => "🔎 Scouting",
        _ if state.live_messages.contains_key(&id) && !state.live_phases.contains_key(&id) => {
            "🟢 Lobby ready"
        }
        _ => "🔵 No end reported",
    }
}
