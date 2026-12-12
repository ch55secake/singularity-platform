//! Match start and end reports from collectors.
//!
//! A collector sends a match ID when the game logs a new lobby (the match has
//! started) and again when the player leaves it. The Discord bot reads recent
//! reports to post both teams while the match is on. Once a match has ended,
//! the platform asks the community Deadlock API for its salts, so the match is
//! processed even when nobody opens it in the in-game match history.

mod api;
mod community_api;
mod state;
mod worker;

use std::{
    env,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

pub(crate) use api::{Scout, dashboard, publish_scout};
pub(crate) use api::{heartbeat, list, refresh, report, status};
use state::LogLine;
pub(crate) use state::{LiveMatch, LiveStore};
pub(crate) use worker::fetch_salts;

/// Reports older than this are dropped on restart.
const RETENTION_SECONDS: u64 = 24 * 60 * 60;
/// The default window for `GET /live`.
const DEFAULT_LIST_SECONDS: u64 = 6 * 60 * 60;
/// Give the local Steam cache a minute after a reported end before falling back.
const AFTER_END_SECONDS: u64 = 60;
/// A lobby destroyed this soon after it formed was cancelled (someone failed
/// to load in), so there is no match to fetch.
pub(crate) const CANCELLED_WITHIN_SECONDS: u64 = 5 * 60;
/// Without an end report, avoid spending shared lookups on games still in progress.
const UNCONFIRMED_FALLBACK_SECONDS: u64 = 105 * 60;
/// After four hours, give recent games priority and retry older games hourly.
const RECOVERY_AGE: u64 = 4 * 60 * 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LiveEvent {
    Started,
    Ended,
    /// Written by the platform once salts are stored for the match.
    SaltsStored,
    /// Internal retry checkpoint, including any server-requested cooldown.
    SaltLookup {
        not_before: u64,
    },
}

/// The log lives next to the salt spool unless SINGULARITY_LIVE_PATH says otherwise.
pub(crate) fn store_path(spool_path: &Path) -> PathBuf {
    env::var("SINGULARITY_LIVE_PATH")
        .ok()
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            spool_path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join("live.jsonl")
        })
}
