use super::{ApiClient, ApiError, CreateMessage, Reply, Service, UserId, now_seconds};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};
use tracing::warn;

type Times = BTreeMap<String, u64>;

pub(super) async fn read(api: &ApiClient) -> Result<Times, ApiError> {
    api.get_url(format!("{}/live/status", api.root())).await
}

pub(super) fn stale(key: &str, at: u64, now: u64) -> bool {
    let minutes = if key.starts_with("collector-") { 5 } else { 15 };
    now.saturating_sub(at) >= minutes * 60
}

pub(super) fn indicator(key: &str, at: u64, now: u64) -> &'static str {
    if stale(key, at, now) { "🔴" } else { "🟢" }
}

pub(super) async fn subscribe(
    service: &Service,
    user: u64,
    enable: bool,
) -> Result<Reply, ApiError> {
    let mut state = service.state.lock().await;
    let previous = state.file.health_subscribers.get(&user).cloned();
    if enable {
        state.file.health_subscribers.entry(user).or_default();
    } else {
        state.file.health_subscribers.remove(&user);
    }
    if state.save().await.is_err() {
        state.file.health_subscribers.remove(&user);
        if let Some(old) = previous {
            state.file.health_subscribers.insert(user, old);
        }
        return Err(ApiError("Could not save your alert preference.".into()));
    }
    Ok(Reply::Text(
        if enable {
            "Private alerts enabled. Allow DMs from this server to receive them."
        } else {
            "Private alerts disabled."
        }
        .into(),
    ))
}

fn changes(previous: &BTreeSet<String>, current: &BTreeSet<String>) -> String {
    let mut lines = vec![];
    for (label, left, right) in [
        ("🔴 Missing updates", current, previous),
        ("🟢 Recovered", previous, current),
    ] {
        let keys: Vec<_> = left.difference(right).cloned().collect();
        if !keys.is_empty() {
            lines.push(format!("{label}: {}", keys.join(", ")));
        }
    }
    lines.join("\n")
}

fn issues(times: &Times, now: u64, started: u64) -> BTreeSet<String> {
    let mut current: BTreeSet<_> = times
        .iter()
        .filter(|(key, at)| stale(key, **at, now))
        .map(|(key, _)| key.clone())
        .collect();
    for worker in ["metadata", "parser", "replay"] {
        if !times.contains_key(worker) && stale(worker, started, now) {
            current.insert(worker.into());
        }
    }
    current
}

pub(super) async fn monitor(service: Arc<Service>) {
    let started = now_seconds();
    let mut times = Times::new();
    let mut failures = 0;
    let mut ticker = tokio::time::interval(Duration::from_secs(60));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticker.tick().await;
        let Some(http) = service.http.lock().await.clone() else {
            continue;
        };
        let subscribers = service.state.lock().await.file.health_subscribers.clone();
        if subscribers.is_empty() {
            failures = 0;
            times.clear();
            continue;
        }
        let now = now_seconds();
        let available = match read(&service.api).await {
            Ok(snapshot) => {
                failures = 0;
                times.extend(snapshot);
                true
            }
            Err(_) => {
                failures += 1;
                if failures < 3 {
                    continue;
                }
                false
            }
        };
        times.retain(|key, at| !key.starts_with("collector-") || now.saturating_sub(*at) < 86400);
        for (user, mut previous) in subscribers {
            let current = if available {
                issues(&times, now, started)
            } else {
                let mut issues = previous.clone();
                issues.insert("tracking API".into());
                issues
            };
            // Expiry or a platform restart isn't evidence of recovery.
            if available {
                previous.retain(|key| {
                    key == "tracking API" || times.contains_key(key) || current.contains(key)
                });
            }
            let message = changes(&previous, &current);
            if !message.is_empty()
                && let Err(error) = UserId::new(user)
                    .dm(&http, CreateMessage::new().content(message))
                    .await
            {
                warn!(%error, "Could not deliver private health alert");
                continue;
            }
            let mut state = service.state.lock().await;
            if let Some(saved) = state.file.health_subscribers.get_mut(&user)
                && *saved != current
            {
                *saved = current;
                if let Err(error) = state.save().await {
                    warn!(%error, "Could not persist health alert state");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alerts_once_per_outage_and_recovers_independently() {
        let mut times = Times::from([("collector-1".into(), 100), ("parser".into(), 100)]);
        assert!(issues(&times, 399, 100).is_empty());
        let first = issues(&times, 400, 100);
        assert_eq!(
            changes(&BTreeSet::new(), &first),
            "🔴 Missing updates: collector-1"
        );
        assert!(changes(&first, &issues(&times, 999, 100)).is_empty());
        times.insert("collector-1".into(), 1000);
        let next = issues(&times, 1000, 100);
        assert_eq!(
            changes(&first, &next),
            "🔴 Missing updates: metadata, parser, replay\n🟢 Recovered: collector-1"
        );
    }
}
