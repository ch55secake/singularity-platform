use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};
use serenity::all::{CreateAllowedMentions, CreateEmbed, CreateMessage, Http, Nonce};

use super::{
    ApiLiveMatch, ApiMatchDetail, Friends, Service, TRACKED_WINDOW_SECONDS, cancelled, friend_name,
    group_win, now_seconds, safe_embed_text,
};

const GAP: u64 = crate::SESSION_GAP_SECONDS as u64;

#[derive(Debug, Default, Serialize, Deserialize)]
pub(super) struct Recaps {
    pending: VecDeque<Summary>,
    previous_rate: Option<i32>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Summary {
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
    kills: u64,
    souls: u64,
    seconds: u64,
    impact: f64,
}

impl Recaps {
    // Called in the same state update that marks a result processed.
    pub(super) fn record(&mut self, detail: &ApiMatchDetail, friends: &Friends, late: bool) {
        let Some(won) = group_win(detail, friends) else {
            return;
        };
        let start = u64::from(detail.start_time);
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
        let seconds = u64::from(detail.duration_s);
        summary.end = summary.end.max(start + seconds);
        summary.seconds += seconds;
        summary.wins += u32::from(won);
        summary.losses += u32::from(!won);
        for player in &detail.players {
            if let Some(name) = friend_name(player, friends) {
                let stats = summary.players.entry(name.to_owned()).or_default();
                stats.kills += u64::from(player.kills);
                stats.souls += u64::from(player.souls);
                stats.seconds += seconds;
                stats.impact += player.impact.score;
            }
        }
    }

    fn delivered(&mut self) {
        if let Some(summary) = self.pending.pop_front() {
            self.previous_rate = Some(summary.rate());
        }
    }
}

impl Summary {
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
    pub(super) async fn post_finished_session(
        &self,
        http: &Http,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let now = now_seconds();
        let state = self.state.lock().await;
        let recaps = &state.file.recaps;
        let Some(summary) = recaps.pending.front().filter(|s| now >= s.end + GAP) else {
            return Ok(());
        };
        let expired = now.saturating_sub(summary.end) >= TRACKED_WINDOW_SECONDS;
        let message = summary.message(recaps.previous_rate);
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
        recaps.record(&game, &friends, false);
        game.start_time += game.duration_s + 7199;
        game.match_id += 1;
        game.winning_team = 1;
        recaps.record(&game, &friends, false);
        game.start_time += game.duration_s + 7200;
        game.match_id += 1;
        recaps.record(&game, &friends, false);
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
