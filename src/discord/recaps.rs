use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fmt::Write,
};

use serde::{Deserialize, Serialize};
use serenity::all::{CreateAllowedMentions, CreateEmbed, CreateMessage, Http, Nonce};

use super::{
    ApiLiveMatch, ApiMatchDetail, Friends, Service, TRACKED_WINDOW_SECONDS, cancelled, friend_name,
    group_win, now_seconds, safe_embed_text,
};

const GAP: u64 = crate::SESSION_GAP_SECONDS as u64;
const WEEK: u64 = 7 * 86400;

fn week_end(time: u64) -> u64 {
    // The Unix epoch began on Thursday. First Sunday at 20:00 UTC.
    const FIRST: u64 = 3 * 86400 + 20 * 3600;
    time + WEEK - (time + WEEK - FIRST) % WEEK
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub(super) struct Recaps {
    pending: VecDeque<Summary>,
    previous_rate: Option<i32>,
    #[serde(default)]
    weeks: BTreeMap<u64, Summary>,
    #[serde(default)]
    posted_week: u64,
    #[serde(default)]
    seeded: bool,
    #[serde(default)]
    grouped_by_member: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Summary {
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    weekly_ids: BTreeSet<u64>,
    first_id: u64,
    start: u64,
    end: u64,
    seconds: u64,
    wins: u32,
    losses: u32,
    players: BTreeMap<String, Player>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Player {
    #[serde(default)]
    games: u32,
    #[serde(default)]
    records: usize,
    kills: u64,
    souls: u64,
    seconds: u64,
    impact: f64,
}

impl Recaps {
    // Called in the same state update that marks a result processed.
    pub(super) fn record(
        &mut self,
        detail: &ApiMatchDetail,
        friends: &Friends,
        late: bool,
        records: &super::BySlot,
    ) {
        let Some(won) = group_win(detail, friends) else {
            return;
        };
        let start = u64::from(detail.start_time);
        self.record_week(detail, friends, won, records);
        if !late && self.pending.back().is_none_or(|s| start >= s.end + GAP) {
            self.pending.push_back(Summary {
                first_id: detail.match_id,
                start,
                ..Summary::default()
            });
        }
        // Recovered games can fill gaps but never reopen a posted session.
        let Some(summary) = self
            .pending
            .iter_mut()
            .rev()
            .find(|s| start >= s.start && start < s.end.max(s.start) + GAP)
        else {
            return;
        };
        summary.add(detail, friends, won, records);
    }

    fn record_week(
        &mut self,
        detail: &ApiMatchDetail,
        friends: &Friends,
        won: bool,
        records: &super::BySlot,
    ) {
        let end = week_end(u64::from(detail.start_time) + u64::from(detail.duration_s));
        let summary = self.weeks.entry(end).or_default();
        if summary.weekly_ids.insert(detail.match_id) {
            summary.add(detail, friends, won, records);
        }
        while self.weeks.len() > 3 {
            self.weeks.pop_first();
        }
    }

    pub(super) fn weekly(&self, now: u64, previous: bool) -> Option<super::charts::Report> {
        let end = week_end(now) - if previous { WEEK } else { 0 };
        let summary = self.weeks.get(&end)?;
        let mut players: Vec<_> = summary.players.iter().collect();
        players.sort_by(|a, b| b.1.impact.total_cmp(&a.1.impact));
        let mut description = format!(
            "<t:{}:d> – <t:{end}:d>\n**{}W – {}L · {}% WR** · {}h {:02}m played",
            end - WEEK,
            summary.wins,
            summary.losses,
            summary.rate(),
            summary.seconds / 3600,
            summary.seconds / 60 % 60
        );
        if let Some(last) = self.weeks.get(&(end - WEEK)) {
            description.push_str(&format!(
                "\nWin rate vs last week · {:+} pp",
                summary.rate() - last.rate()
            ));
        }
        let mut embed = CreateEmbed::new()
            .title(if previous {
                "🏆 Weekly recap"
            } else {
                "This week so far"
            })
            .description(description)
            .colour(0x5865F2);
        let bottom = 210 + players.len().min(10) * 54;
        let mut svg = super::charts::canvas(bottom + 110);
        for (i, (title, score)) in [
            (
                "Total impact",
                (|p: &Player| p.impact) as fn(&Player) -> f64,
            ),
            ("Kills", |p| p.kills as f64),
            ("New records", |p| p.records as f64),
        ]
        .into_iter()
        .enumerate()
        {
            let Some(best) = players.iter().map(|(_, p)| score(p)).max_by(f64::total_cmp) else {
                continue;
            };
            if i != 0 && best == 0. {
                continue;
            }
            let winners = players
                .iter()
                .filter(|(_, p)| score(p) == best)
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>()
                .join(" + ");
            let colour = ["#ffc66d", "#9ddcff", "#c9adff"][i];
            write!(svg,r##"<g transform="translate({} {bottom})"><rect width="286" height="84" rx="12" fill="#202c41"/><path fill="{colour}" d="M14 18l12 10 12-10-4 24H18Z"/><text x="50" y="34" fill="{colour}">{title}</text><text x="16" y="67">{}</text></g>"##,24+i*304,super::scorecard::escape(&winners,20)).unwrap();
            embed = embed.field(title, safe_embed_text(&winners, 100), true);
        }
        let won = summary.rate() * 8;
        let scale = players
            .iter()
            .map(|(_, p)| p.impact.abs())
            .fold(1.0f64, f64::max);
        write!(svg,r##"<text x="40" y="44" fill="#9daecc">SINGULARITY  /  {}</text>
            <text x="40" y="103" font-size="42" font-weight="bold">{}W  /  {}L</text>
            <text x="900" y="100" text-anchor="end" font-size="29">{}% wins  ·  {}h {:02}m</text>
            <rect x="40" y="126" width="800" height="12" rx="4" fill="#f38083"/>
            <rect x="40" y="126" width="{won}" height="12" rx="4" fill="#56cf9c"/>
            <g fill="#9daecc" font-size="16"><text x="40" y="179">PLAYER</text><text x="315" y="179">GAMES</text><text x="480" y="179">SOULS/MIN</text><text x="760" y="179">TOTAL IMPACT</text></g>"##,
            if previous {"WEEKLY RECAP"} else {"THIS WEEK"},summary.wins,summary.losses,summary.rate(),summary.seconds/3600,summary.seconds/60%60).unwrap();
        for (rank, (who, p)) in players.into_iter().take(10).enumerate() {
            let y = 219 + rank * 54;
            let width = (p.impact.abs() / scale * 101.).round() as usize;
            let (start, colour) = if p.impact < 0.0 {
                (749 - width, "#f38083")
            } else {
                (749, "#56cf9c")
            };
            write!(svg,r##"<text x="40" y="{y}">{}. {}</text><text x="340" y="{y}" text-anchor="middle">{}</text><text x="530" y="{y}" text-anchor="middle">{}</text>
                <rect x="{start}" y="{}" width="{width}" height="17" rx="3" fill="{colour}"/>
                <text x="918" y="{y}" text-anchor="end" fill="{colour}">{:+.1}</text>"##,
                rank+1,super::scorecard::escape(who,17),p.games,p.souls*60/p.seconds.max(1),y-16,p.impact).unwrap();
            embed = embed.field(
                format!(
                    "{}. {} · {:.1} total impact",
                    rank + 1,
                    safe_embed_text(who, 48),
                    p.impact
                ),
                format!(
                    "{} games · {} kills · {} souls/min · {} new records",
                    p.games,
                    p.kills,
                    p.souls * 60 / p.seconds.max(1),
                    p.records
                ),
                false,
            );
        }
        svg.push_str("</svg>");
        Some(super::charts::Report { embed, svg })
    }

    fn weekly_post(&self, now: u64) -> Option<(u64, super::charts::Report)> {
        let end = week_end(now) - WEEK;
        if !self.seeded
            || !self.grouped_by_member
            || end <= self.posted_week
            || now - end >= TRACKED_WINDOW_SECONDS
        {
            return None;
        }
        Some((end, self.weekly(now, true)?))
    }

    fn delivered(&mut self) {
        if let Some(summary) = self.pending.pop_front() {
            self.previous_rate = Some(summary.rate());
        }
    }
}

impl Summary {
    fn add(
        &mut self,
        detail: &ApiMatchDetail,
        friends: &Friends,
        won: bool,
        records: &super::BySlot,
    ) {
        let seconds = u64::from(detail.duration_s);
        self.end = self.end.max(u64::from(detail.start_time) + seconds);
        self.seconds += seconds;
        self.wins += u32::from(won);
        self.losses += u32::from(!won);
        for player in &detail.players {
            // The live roster may have a different display name for the same
            // member. A missed scout must not create a second leaderboard row.
            if let Some(name) = player
                .member
                .as_ref()
                .map(|m| m.name.as_str())
                .filter(|name| !name.trim().is_empty())
                .or_else(|| friend_name(player, friends))
            {
                let stats = self.players.entry(name.to_owned()).or_default();
                stats.games += 1;
                if let Some(awards) = records.get(&player.slot) {
                    stats.records += awards.personal.len() + awards.hero.len();
                }
                stats.kills += u64::from(player.kills);
                stats.souls += u64::from(player.souls);
                stats.seconds += seconds;
                stats.impact += player.impact.score;
            }
        }
    }
    fn rate(&self) -> i32 {
        (100.0 * f64::from(self.wins) / f64::from(self.wins + self.losses)).round() as i32
    }

    fn waiting(&self, report: &ApiLiveMatch, now: u64) -> bool {
        !cancelled(report)
            && report.started_at.is_some_and(|start| {
                start >= self.start
                    && start < self.end + GAP
                    && match report.ended_at {
                        Some(end) => now < end + GAP,
                        None => now < start + 4 * 3600,
                    }
            })
    }

    fn session_card(&self) -> String {
        let mut players = self.players.iter().collect::<Vec<_>>();
        players.sort_by(|a, b| b.1.impact.total_cmp(&a.1.impact).then(b.0.cmp(a.0)));
        let mut svg = super::charts::canvas(120 + players.len().min(10) * 55);
        write!(svg,r##"<text x="32" y="49" font-size="33">Session · {}W / {}L</text><text x="908" y="49" text-anchor="end" fill="#56cf9c">{}% wins</text><rect x="32" y="70" width="876" height="10" fill="#f38083"/><rect x="32" y="70" width="{}" height="10" fill="#56cf9c"/>"##,self.wins,self.losses,self.rate(),self.rate()*876/100).unwrap();
        for (i, (name, p)) in players.into_iter().take(10).enumerate() {
            let colour = if i == 0 { "#ffc66d" } else { "#edf3ff" };
            write!(svg,r#"<g transform="translate(32 {})" fill="{colour}"><text>{}{}</text><text x="330">{} kills</text><text x="500">{} records</text><text x="875" text-anchor="end">{:+.1} impact</text></g>"#,126+i*55,if i==0 {"MVP · "}else{""},super::scorecard::escape(name,15),p.kills,p.records,p.impact).unwrap();
        }
        svg.push_str("</svg>");
        svg
    }

    fn message(&self, previous: Option<i32>) -> CreateMessage {
        let games = self.wins + self.losses;
        let rate = self.rate();
        let mut lines = vec![format!(
            "**{}W – {}L · {rate}% WR** · {games} {} · {}h {:02}m played",
            self.wins,
            self.losses,
            if games == 1 { "game" } else { "games" },
            self.seconds / 3600,
            self.seconds / 60 % 60
        )];
        let name = |s: &String| safe_embed_text(s, 48);
        if let Some((who, _)) = self
            .players
            .iter()
            .max_by(|a, b| a.1.impact.total_cmp(&b.1.impact))
        {
            lines.push(format!("⭐ Session MVP · **{}**", name(who)));
        }
        if let Some((who, p)) = self.players.iter().max_by_key(|(_, p)| p.kills) {
            lines.push(format!("💀 Most kills · {} ({})", name(who), p.kills));
        }
        let economy = |p: &Player| p.souls * 60 / p.seconds.max(1);
        if let Some((who, p)) = self
            .players
            .iter()
            .filter(|(_, p)| p.seconds > 0)
            .max_by_key(|(_, p)| economy(p))
        {
            lines.push(format!(
                "💰 Best economy · {} ({} souls/min)",
                name(who),
                economy(p)
            ));
        }
        if let Some(last) = previous {
            lines.push(format!(
                "Win rate vs previous session · {:+} pp",
                rate - last
            ));
        }
        CreateMessage::new()
            .embed(
                CreateEmbed::new()
                    .title("🌙 Session complete")
                    .description(lines.join("\n"))
                    .colour(0x5865F2),
            )
            .allowed_mentions(CreateAllowedMentions::new())
            .nonce(Nonce::String(format!("sess:{}", self.first_id)))
            .enforce_nonce(true)
    }
}

impl Service {
    // On upgrade, include games already played this week and the preceding week.
    // No cursor updates, session changes or historical match announcements.
    pub(super) async fn seed_weekly(&self) -> Result<(), Box<dyn std::error::Error>> {
        {
            let state = self.state.lock().await;
            if state.file.recaps.seeded && state.file.recaps.grouped_by_member {
                return Ok(());
            }
        }
        let mut refreshed = Recaps::default();
        let since = week_end(now_seconds()) - 2 * WEEK;
        let events = self
            .api
            .events_after(((since - 4 * 3600) as u32, 0))
            .await?;
        for event in events {
            if refreshed
                .weeks
                .values()
                .any(|week| week.weekly_ids.contains(&event.match_id))
            {
                continue;
            }
            let detail = self.api.get_match(&event.uuid).await?;
            if u64::from(detail.start_time) + u64::from(detail.duration_s) < since {
                continue;
            }
            let friends = self
                .state
                .lock()
                .await
                .file
                .live_friends
                .get(&detail.match_id)
                .cloned()
                .unwrap_or_default();
            if let Some(won) = group_win(&detail, &friends) {
                let records = self.api.records(detail.match_id).await;
                refreshed.record_week(&detail, &friends, won, &records);
            }
        }
        let mut state = self.state.lock().await;
        // Keep the saved summaries until the entire refresh succeeds. If the
        // notification worker added another game in the meantime, retry with it.
        let recaps = &mut state.file.recaps;
        for (end, old) in recaps.weeks.range(since + 1..) {
            if !old.weekly_ids.is_empty()
                && !refreshed
                    .weeks
                    .get(end)
                    .is_some_and(|new| old.weekly_ids.is_subset(&new.weekly_ids))
            {
                return Err("weekly history snapshot is incomplete".into());
            }
        }
        recaps.weeks.extend(refreshed.weeks);
        recaps.seeded = true;
        recaps.grouped_by_member = true;
        state.save().await
    }

    pub(super) async fn post_finished_session(
        &self,
        http: &Http,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let now = now_seconds();
        let weekly = self.state.lock().await.file.recaps.weekly_post(now);
        if let Some((end, report)) = weekly {
            let mut message = CreateMessage::new()
                .embed(report.embed)
                .allowed_mentions(CreateAllowedMentions::new())
                .nonce(Nonce::String(format!("week:{end}")))
                .enforce_nonce(true);
            if let Some(image) = super::scorecard::chart(report.svg).await {
                message = message.add_file(image);
            }
            match self.config.channel_id.send_message(http, message).await {
                Ok(_) => {
                    let mut state = self.state.lock().await;
                    state.file.recaps.posted_week = end;
                    state.save().await?;
                }
                Err(error) => tracing::warn!(%error,"Weekly recap delivery failed"),
            }
        }
        let state = self.state.lock().await;
        let recaps = &state.file.recaps;
        let Some(summary) = recaps.pending.front().filter(|s| now >= s.end + GAP) else {
            return Ok(());
        };
        let expired = now.saturating_sub(summary.end) >= TRACKED_WINDOW_SECONDS;
        let message = summary.message(recaps.previous_rate);
        let svg = summary.session_card();
        let since = summary.start;
        drop(state);
        // Only the notification poller writes recaps. Don't hold the bot
        // state lock across either the tracking API or Discord request.
        let reports = self.api.list_live(since).await?;
        let state = self.state.lock().await;
        if let Some(summary) = state.file.recaps.pending.front()
            && reports
                .iter()
                .any(|r| !state.file.processed(r.match_id) && summary.waiting(r, now))
        {
            return Ok(());
        }
        drop(state);
        if !expired {
            let message = if let Some(image) = super::scorecard::chart(svg).await {
                message.add_file(image)
            } else {
                message
            };
            self.config.channel_id.send_message(http, message).await?;
        }
        let mut state = self.state.lock().await;
        state.file.recaps.delivered();
        state.save().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discord::tests::sample_match;

    #[test]
    fn recap_survives_restart_and_separates_play_time_from_breaks() {
        let mut recaps = Recaps::default();
        let mut game = sample_match();
        let friends = [("Haze".into(), "Max".into())];
        recaps.record(&game, &friends, false, &Default::default());
        game.start_time += game.duration_s + 7199;
        game.match_id += 1;
        game.winning_team = 1;
        recaps.record(&game, &friends, false, &Default::default());
        game.start_time += game.duration_s + 7200;
        game.match_id += 1;
        recaps.record(&game, &friends, false, &Default::default());
        let mut restored: Recaps =
            serde_json::from_slice(&serde_json::to_vec(&recaps).unwrap()).unwrap();
        assert_eq!(restored.pending.len(), 2);
        let first = &restored.pending[0];
        assert_eq!((first.wins, first.losses, first.seconds), (1, 1, 3820));
        let post = serde_json::to_value(first.message(None)).unwrap();
        let text = post["embeds"][0]["description"].as_str().unwrap();
        assert!(text.contains("1h 03m played"));
        assert!(text.contains("Max (16)"));
        assert!(!text.contains("Bebop"));
        restored.delivered();
        assert_eq!(restored.previous_rate, Some(50));
        assert_eq!(restored.pending[0].first_id, game.match_id);
    }

    #[test]
    fn weekly_history_and_live_results_do_not_double_count_or_reopen_sessions() {
        let mut recaps = Recaps::default();
        let mut game = sample_match();
        game.start_time = (100 * WEEK) as u32;
        let friends = [("Haze".into(), "Max".into())];
        recaps.record_week(&game, &friends, true, &Default::default());
        assert!(recaps.pending.is_empty());
        recaps.record(&game, &friends, false, &Default::default());
        let summary = recaps.weeks.values().next().unwrap();
        assert_eq!((summary.wins, summary.players["Max"].games), (1, 1));
        assert_eq!(recaps.pending.len(), 1);
    }

    #[test]
    fn weekly_rankings_group_scouted_alias_and_unscouted_member() {
        let mut recaps = Recaps::default();
        let mut game = sample_match();
        let player = game
            .players
            .iter_mut()
            .find(|p| p.hero.name == "Haze")
            .unwrap();
        player.member = Some(crate::discord::ApiMember { name: "max".into() });
        recaps.record_week(
            &game,
            &[("Haze".into(), "Alias".into())],
            true,
            &Default::default(),
        );
        game.match_id += 1;
        recaps.record_week(&game, &[], false, &Default::default());
        let summary = recaps.weeks.values().next().unwrap();
        assert_eq!(summary.players["max"].games, 2);
        assert!(!summary.players.contains_key("Alias"));
    }

    #[test]
    fn weekly_post_follows_the_sunday_boundary_and_survives_restart() {
        let mut recaps = Recaps::default();
        let mut game = sample_match();
        let sunday = 3 * 86400 + 20 * 3600 + 100 * WEEK;
        game.start_time = (sunday - u64::from(game.duration_s) - 1) as u32;
        let friends = [("Haze".into(), "Max".into())];
        recaps.record(&game, &friends, false, &Default::default());
        assert!(recaps.weekly_post(sunday - 1).is_none());
        assert!(recaps.weekly_post(sunday).is_none());
        recaps.seeded = true;
        recaps.grouped_by_member = true;
        assert_eq!(recaps.weekly_post(sunday).unwrap().0, sunday);
        recaps.posted_week = sunday;
        let restored: Recaps =
            serde_json::from_slice(&serde_json::to_vec(&recaps).unwrap()).unwrap();
        assert!(restored.weekly_post(sunday + 600).is_none());
        assert!(restored.weekly(sunday, true).is_some());
        assert!(restored.weekly(sunday, false).is_none());
    }

    #[test]
    fn pending_game_only_holds_its_own_session_until_timeout() {
        let summary = Summary {
            start: 100,
            end: 1000,
            ..Summary::default()
        };
        let mut report = ApiLiveMatch {
            match_id: 8,
            started_at: Some(8199),
            ended_at: None,
            salts_stored: false,
            account_ids: vec![],
        };
        assert!(summary.waiting(&report, 8200));
        assert!(!summary.waiting(&report, 8199 + 14400));
        report.ended_at = Some(8300);
        assert!(!summary.waiting(&report, 8400));
        report.ended_at = Some(9500);
        assert!(summary.waiting(&report, 9800));
        assert!(!summary.waiting(&report, 16700));
        report.started_at = Some(8200);
        assert!(!summary.waiting(&report, 9800));
    }
}
