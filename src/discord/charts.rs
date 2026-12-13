use super::{
    CommandInteraction, Reply, Service, now_seconds,
    performance::summary,
    scorecard::{chart, escape},
};
use crate::read_api::players::{Game, History};
use serenity::all::{
    ComponentInteraction, CreateActionRow, CreateButton, CreateEmbed, EditInteractionResponse, Http,
};
use std::{collections::BTreeMap, fmt::Write};

const WINDOWS: [usize; 4] = [5, 10, 20, 0];
const GOLD: &str = "#ffb46b";
const BLUE: &str = "#77c6ff";

pub(super) fn form_card(
    title: &str,
    subtitle: &str,
    record: &str,
    games: impl Iterator<Item = bool>,
) -> String {
    let mut svg = canvas(230);
    write!(svg,r##"<text x="34" y="56" font-size="30" font-weight="bold">{}</text><text x="34" y="102" fill="#c9adff">{}</text><text x="900" y="59" text-anchor="end" font-size="27">{}</text><text x="34" y="177">Latest first</text>"##,escape(title,24),escape(subtitle,60),escape(record,28)).unwrap();
    for (i, won) in games.take(10).enumerate() {
        let (colour, result) = if won {
            ("#56cf9c", "W")
        } else {
            ("#f38083", "L")
        };
        write!(svg,r#"<g transform="translate({} 140)"><rect width="58" height="55" rx="8" fill="{colour}"/><text x="29" y="36" text-anchor="middle" fill="black">{result}</text></g>"#,190+i*72).unwrap();
    }
    svg.push_str("</svg>");
    svg
}

pub(super) fn canvas(height: usize) -> String {
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="940" height="{height}" font-family="DejaVu Sans,Arial,sans-serif" fill="#edf3ff" font-size="21"><rect width="940" height="{height}" fill="#101622"/>"##
    )
}

#[derive(Clone)]
pub(super) struct Report {
    pub embed: CreateEmbed,
    pub svg: String,
}

impl Report {
    pub async fn response(self) -> EditInteractionResponse {
        let response = EditInteractionResponse::new()
            .clear_attachments()
            .embed(self.embed);
        match chart(self.svg).await {
            Some(image) => response.new_attachment(image),
            None => response,
        }
    }
}

// Retain only the summaries and drawings, never Steam IDs or a game archive.
pub(super) struct Comparison {
    owner: u64,
    created: u64,
    reports: BTreeMap<usize, Report>,
}

fn metrics(games: &[Game]) -> [Option<f64>; 5] {
    let total = |f: fn(&Game) -> u32| games.iter().map(|g| f64::from(f(g))).sum::<f64>();
    let ratio = |x: f64, y: f64| (y > 0.).then(|| x / y);
    let hits = total(|g| g.hits);
    [
        ratio(
            100. * total(|g| u32::from(g.team == g.winner)),
            games.len() as f64,
        ),
        (!games.is_empty())
            .then(|| (total(|g| g.kills) + total(|g| g.assists)) / total(|g| g.deaths).max(1.)),
        ratio(
            60. * total(|g| g.damage.unwrap_or_default()),
            total(|g| if g.damage.is_some() { g.seconds } else { 0 }),
        ),
        ratio(60. * total(|g| g.souls), total(|g| g.seconds)),
        ratio(100. * hits, hits + total(|g| g.misses)),
    ]
}

fn comparison(title: &str, a: &History, b: &History, window: usize) -> Report {
    let limit = if window == 0 { usize::MAX } else { window };
    let left = &a.games[..a.games.len().min(limit)];
    let right = &b.games[..b.games.len().min(limit)];
    let period = if window == 0 {
        "All games".into()
    } else {
        format!("Last {window}")
    };
    let embed = CreateEmbed::new()
        .title(format!("{title} · {period}"))
        .colour(0x5865F2)
        .field(&a.name, summary(left), true)
        .field(&b.name, summary(right), true);
    let svg = versus(&a.name, &b.name, &period, left, right);
    Report { embed, svg }
}

pub(super) fn versus(a: &str, b: &str, period: &str, left: &[Game], right: &[Game]) -> String {
    let mut svg = canvas(414);
    write!(svg,r#"<g font-weight="bold" font-size="25"><text x="30" y="49" fill="{GOLD}">{}</text><text x="910" y="49" text-anchor="end" fill="{BLUE}">{}</text></g><text x="470" y="48" text-anchor="middle">{}</text>"#,escape(a,18),escape(b,18),escape(period,18)).unwrap();
    let (x, y) = (metrics(left), metrics(right));
    for (i, label) in [
        "Win rate %",
        "KDA",
        "Damage / min",
        "Souls / min",
        "Accuracy %",
    ]
    .iter()
    .enumerate()
    {
        let top = 88 + i * 64;
        let max = x[i]
            .unwrap_or_default()
            .max(y[i].unwrap_or_default())
            .max(0.01);
        write!(
            svg,
            r#"<text x="470" y="{}" text-anchor="middle">{label}</text>"#,
            top + 18
        )
        .unwrap();
        for (value, colour, is_left) in [(x[i], GOLD, true), (y[i], BLUE, false)] {
            let text = value.map_or_else(
                || "—".into(),
                |v| {
                    if i == 1 {
                        format!("{v:.2}")
                    } else {
                        format!("{v:.0}")
                    }
                },
            );
            let width = (value.unwrap_or_default() / max * 258.).round() as usize;
            let (bar, track, number) = if is_left {
                (360 - width, 102, 54)
            } else {
                (580, 580, 886)
            };
            write!(svg,r##"<rect x="{track}" y="{top}" width="258" height="20" rx="5" fill="#263347"/><rect x="{bar}" y="{top}" width="{width}" height="20" rx="5" fill="{colour}"/><text x="{number}" y="{}" text-anchor="middle">{text}</text>"##,top+18).unwrap();
        }
    }
    svg.push_str("</svg>");
    svg
}

async fn panel(report: Report, id: u64, window: usize) -> EditInteractionResponse {
    let buttons = WINDOWS
        .into_iter()
        .map(|n| {
            CreateButton::new(format!("compare:{id}:{n}"))
                .label(if n == 0 {
                    "All games".into()
                } else {
                    format!("Last {n}")
                })
                .disabled(n == window)
        })
        .collect();
    report
        .response()
        .await
        .components(vec![CreateActionRow::Buttons(buttons)])
}

pub(super) async fn compare(
    service: &Service,
    command: &CommandInteraction,
    title: &str,
    a: &History,
    b: &History,
    window: usize,
) -> Reply {
    let id = command.id.get();
    let reports: BTreeMap<_, _> = WINDOWS
        .into_iter()
        .map(|n| (n, comparison(title, a, b, n)))
        .collect();
    let initial = reports
        .get(&window)
        .cloned()
        .unwrap_or_else(|| comparison(title, a, b, window));
    {
        let mut cache = service.comparisons.lock().await;
        let created = now_seconds();
        cache.retain(|_, r| created.saturating_sub(r.created) < 900);
        while cache.len() >= 64 {
            cache.pop_first();
        }
        cache.insert(
            id,
            Comparison {
                owner: command.user.id.get(),
                created,
                reports,
            },
        );
    }
    Reply::Panel(Box::new(panel(initial, id, window).await))
}

pub(super) async fn select(
    service: &Service,
    http: &Http,
    click: &ComponentInteraction,
) -> Result<(), Box<serenity::Error>> {
    let mut parts = click.data.custom_id.split(':').skip(1);
    let (Some(id), Some(window)) = (
        parts.next().and_then(|s| s.parse::<u64>().ok()),
        parts.next().and_then(|s| s.parse::<usize>().ok()),
    ) else {
        return Ok(());
    };
    let report = service
        .comparisons
        .lock()
        .await
        .get(&id)
        .filter(|r| r.owner == click.user.id.get() && now_seconds().saturating_sub(r.created) < 900)
        .and_then(|r| r.reports.get(&window))
        .cloned();
    let Some(report) = report else {
        click.defer_ephemeral(http).await?;
        click
            .edit_response(
                http,
                EditInteractionResponse::new().content("Run `/compare` again for a fresh chart."),
            )
            .await?;
        return Ok(());
    };
    click.defer(http).await?;
    click
        .edit_response(http, panel(report, id, window).await)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires two player histories and a weekly recap snapshot"]
    async fn preview_discord_reports() {
        #[derive(serde::Deserialize)]
        struct Preview {
            players: [History; 2],
            recaps: super::super::recaps::Recaps,
            now: u64,
        }
        let path = std::env::var("SINGULARITY_PREVIEW_REPORTS").unwrap();
        let data: Preview = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let [a, b] = data.players;
        for window in WINDOWS {
            let report = comparison("Player comparison", &a, &b, window);
            let image = chart(report.svg.clone()).await.unwrap();
            std::fs::write(format!("{path}.{window}.png"), image.data).unwrap();
            let json = serde_json::to_value(panel(report, 123, window).await).unwrap();
            let buttons = json["components"][0]["components"].as_array().unwrap();
            assert_eq!(buttons.iter().filter(|b| b["disabled"] == true).count(), 1);
            assert_eq!(buttons.len(), WINDOWS.len());
        }
        let report = data.recaps.weekly(data.now, false).unwrap();
        let image = chart(report.svg).await.unwrap();
        std::fs::write(format!("{path}.weekly.png"), image.data).unwrap();
    }

    #[tokio::test]
    async fn chart_handles_missing_history_and_short_windows() {
        let player = History {
            account: 1,
            name: "A & B".into(),
            games: (0..8)
                .map(|i| Game {
                    seconds: 60,
                    team: 0,
                    winner: u32::from(i >= 5),
                    ..Default::default()
                })
                .collect(),
        };
        let other = History {
            account: 2,
            name: "<guest>".into(),
            games: vec![],
        };
        let report = comparison("Players", &player, &other, 5);
        assert!(report.svg.contains("A &amp; B"));
        assert!(report.svg.contains("&lt;guest&gt;"));
        assert!(!report.svg.contains("NaN"));
        let data = serde_json::to_value(&report.embed).unwrap();
        assert!(data["fields"][0]["value"].as_str().unwrap().contains("100"));
        let image = chart(report.svg).await.unwrap();
        assert!(image.data.starts_with(b"\x89PNG"));
    }
}
