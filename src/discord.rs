use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    env,
    fmt::{self, Display},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use reqwest::Client as HttpClient;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serenity::{
    all::{
        Command, CommandInteraction, CommandOptionType, CreateAllowedMentions, CreateCommand,
        CreateCommandOption, CreateEmbed, CreateMessage, EditInteractionResponse, EditMessage,
        EventHandler, GatewayIntents, GuildId, Http, Interaction, MessageId, Ready, ResolvedOption,
        ResolvedValue, UserId,
    },
    async_trait,
    client::{Client as DiscordClient, Context},
};
use tokio::{
    fs::{self, OpenOptions},
    io::AsyncWriteExt,
    sync::{Mutex, Notify, oneshot},
    time::interval,
};
use tracing::{info, warn};

use crate::discord_format::{TEAM_COLOURS, safe_embed_text};
use crate::discord_live::{
    ActiveMatch, BROADCAST_LOOKUP_INTERVAL, LiveScout, TEAM_NAMES, live_heading,
};
use crate::live::CANCELLED_WITHIN_SECONDS;
use crate::read_api::records::BySlot;

mod charts;
mod health;
mod panels;
mod performance;
mod recaps;
mod replay_insights;
mod scorecard;
mod tracking;

const DEFAULT_API_URL: &str = "http://127.0.0.1:8080/api";
const DEFAULT_WEB_URL: &str = "http://127.0.0.1";
const DEFAULT_POLL_SECONDS: u64 = 60;
const DEFAULT_STATE_PATH: &str = "data/discord-state.json";
const DEFAULT_TIMEOUT_SECONDS: u64 = 15;
const MAX_STATS_MATCHES: u32 = 100;
const EVENT_PAGE_LIMIT: usize = 100;
const STEAM64_BASE: u64 = 76561197960265728;
// Live match IDs remembered so each live match is posted once.
const LIVE_POSTED_LIMIT: usize = 200;
// How often the bot checks for matches that collectors reported starting.
const REPORTED_POLL_INTERVAL: Duration = Duration::from_secs(5);
// Keep failed lobby lookups pending, but stay within the broadcast API's
// six-lookups-per-hour limit even when it does not return Retry-After.
const BROADCAST_RETRY_DELAY: Duration = BROADCAST_LOOKUP_INTERVAL;
// A reported match older than this is not posted as live any more.
const REPORTED_MAX_AGE_SECONDS: u64 = 40 * 60;
// Matches reported this recently get an after-match post.
const TRACKED_WINDOW_SECONDS: u64 = 24 * 60 * 60;

#[derive(Debug)]
struct Config {
    token: String,
    channel_id: serenity::all::ChannelId,
    guild_id: Option<GuildId>,
    api_url: String,
    api_token: Option<String>,
    web_url: String,
    poll_interval: Duration,
    state_path: PathBuf,
}

#[derive(Clone)]
struct ApiClient {
    http: HttpClient,
    base_url: String,
    token: Option<String>,
}

#[derive(Debug)]
struct ApiError(String);

#[derive(Debug, Clone, Deserialize)]
struct ApiMatchEvent {
    uuid: String,
    match_id: u64,
    start_time: u32,
}

/// A match that a collector reported starting or ending.
#[derive(Debug, Clone, Deserialize)]
struct ApiLiveMatch {
    #[serde(default)]
    salts_stored: bool,
    match_id: u64,
    #[serde(default)]
    started_at: Option<u64>,
    #[serde(default)]
    ended_at: Option<u64>,
    #[serde(default)]
    account_ids: Vec<u32>,
}

#[derive(Debug, Clone, Deserialize)]
struct ApiMatchDetail {
    #[serde(flatten)]
    replay: replay_insights::Replay,
    uuid: String,
    start_time: u32,
    match_id: u64,
    duration_s: u32,
    mode: String,
    winning_team: i32,
    players: Vec<ApiDetailPlayer>,
}

#[derive(Debug, Clone, Deserialize)]
struct ApiDetailPlayer {
    #[serde(default)]
    timeline: scorecard::Timeline,
    impact: Impact,
    slot: u32,
    assigned_lane: Option<u32>,
    souls: u32,
    healing: u32,
    build: Vec<panels::Purchase>,
    team: i32,
    member: Option<ApiMember>,
    hero: ApiHero,
    kills: u32,
    deaths: u32,
    assists: u32,
    hero_damage: u32,
    aim: ApiAim,
}

#[derive(Debug, Clone, Deserialize)]
struct Impact {
    score: f64,
}

#[derive(Debug, Clone, Deserialize)]
struct ApiAim {
    hero_hits: u32,
    hero_crits: u32,
    shots_hit: u32,
    shots_missed: u32,
}

#[derive(Debug, Clone, Deserialize)]
struct ApiMember {
    name: String,
}

#[derive(Debug, Clone, Deserialize)]
struct ApiHero {
    icon: Option<String>,
    name: String,
}

#[derive(Debug, Clone, Deserialize)]
struct ApiPlayerAverage {
    name: String,
    kdr: f64,
    kda: f64,
    accuracy: f64,
    crit_rate: f64,
    win_rate: f64,
    damage_per_minute: f64,
    heroes: Vec<ApiHeroAverage>,
    recent: Vec<ApiRecentMatch>,
}

#[derive(Debug, Clone, Deserialize)]
struct ApiHeroAverage {
    name: String,
    matches: u64,
}

#[derive(Debug, Clone, Deserialize)]
struct ApiRecentMatch {
    uuid: String,
    team: i32,
    winning_team: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LinkedAccount {
    account_id: u32,
    discord_name: String,
    linked_at: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct StateFile {
    #[serde(default)]
    health_subscribers: BTreeMap<u64, BTreeSet<String>>,
    /// None on upgrade: seed the lookback from the old cursor without reposting.
    #[serde(default)]
    processed_matches: Option<BTreeMap<u64, u32>>,
    #[serde(default)]
    session: Session,
    #[serde(default)]
    recaps: recaps::Recaps,
    version: u32,
    initialized: bool,
    last_start_time: u32,
    last_match_id: u64,
    #[serde(default)]
    links: BTreeMap<String, LinkedAccount>,
    #[serde(default)]
    live_posted: Vec<u64>,
    /// (hero, name) of the friends in each live-posted match, for the summary.
    #[serde(default)]
    live_friends: BTreeMap<u64, Vec<(String, String)>>,
    /// The live post for each reported match, deleted if the match is cancelled.
    #[serde(default)]
    live_messages: BTreeMap<u64, u64>,
    #[serde(default)]
    live_phases: BTreeMap<u64, MatchPhase>,
    /// Live posts still saying "match found", finished after a restart.
    #[serde(default)]
    live_unfilled: BTreeSet<u64>,
    /// Next attempt for each unfinished live post, as a Unix timestamp.
    #[serde(default)]
    live_retry_after: BTreeMap<u64, u64>,
}

struct State {
    path: PathBuf,
    file: StateFile,
}

struct Service {
    config: Arc<Config>,
    api: ApiClient,
    live: Option<LiveScout>,
    state: Arc<Mutex<State>>,
    http: Arc<Mutex<Option<Arc<Http>>>>,
    // Live matches being looked up, so the two live sources don't both post one.
    live_in_flight: Mutex<HashSet<u64>>,
    feed_waiters: Mutex<HashMap<u64, FeedWaiter>>,
    refresh_feed: Notify,
    message_update: Mutex<()>,
    comparisons: Mutex<BTreeMap<u64, charts::Comparison>>,
    profiles: Mutex<BTreeMap<u64, performance::Profile>>,
}

struct Handler {
    service: Arc<Service>,
}

enum Reply {
    Panel(Box<EditInteractionResponse>),
    Text(String),
    Embed(Box<CreateEmbed>),
    Post(Post),
}

struct FeedWaiter {
    accounts: Vec<u32>,
    sender: oneshot::Sender<ActiveMatch>,
}

// A placeholder already counts as posted, so route its lobby before the
// ordinary feed deduplication check. Never match by account alone.
fn deliver_lobby(waiters: &mut HashMap<u64, FeedWaiter>, active: &ActiveMatch) -> bool {
    if !active.has_teams() {
        return false;
    }
    if let Some(waiter) = waiters.remove(&active.match_id) {
        let _ = waiter.sender.send(active.clone());
        return true;
    }
    false
}

/// Message text plus embeds.
#[derive(Debug, Clone)]
struct Post {
    components: Vec<serenity::all::CreateActionRow>,
    content: String,
    embeds: Vec<CreateEmbed>,
}

#[derive(Debug)]
struct LeaderboardEntry {
    name: String,
    value: f64,
}

pub async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let config = Arc::new(Config::from_env()?);
    let state = Arc::new(Mutex::new(State::load(&config.state_path).await?));
    let api = ApiClient::from_config(&config)?;
    let live = LiveScout::from_env(api.http.clone())?;
    let service = Arc::new(Service {
        config: Arc::clone(&config),
        api,
        live,
        state,
        http: Arc::new(Mutex::new(None)),
        live_in_flight: Mutex::new(HashSet::new()),
        feed_waiters: Mutex::new(HashMap::new()),
        refresh_feed: Notify::new(),
        message_update: Mutex::new(()),
        comparisons: Mutex::default(),
        profiles: Mutex::default(),
    });

    let mut client = DiscordClient::builder(&config.token, GatewayIntents::empty())
        .event_handler(Handler {
            service: Arc::clone(&service),
        })
        .await?;
    let poll_service = Arc::clone(&service);
    let poll_task = tokio::spawn(async move { poll_notifications(poll_service).await });
    let live_service = Arc::clone(&service);
    let live_task = tokio::spawn(async move { poll_live_matches(live_service).await });
    let reported_service = Arc::clone(&service);
    let reported_task = tokio::spawn(async move { poll_reported_matches(reported_service).await });
    let weekly_service = Arc::clone(&service);
    let weekly_task = tokio::spawn(async move {
        loop {
            match weekly_service.seed_weekly().await {
                Ok(()) => break,
                Err(error) => {
                    warn!(%error, "Could not load weekly history; retrying in five minutes")
                }
            }
            tokio::time::sleep(Duration::from_secs(300)).await;
        }
    });
    let health_task = tokio::spawn(health::monitor(service));
    let result = client.start().await;
    poll_task.abort();
    live_task.abort();
    reported_task.abort();
    weekly_task.abort();
    health_task.abort();
    result?;
    Ok(())
}

impl Config {
    fn from_env() -> Result<Self, std::io::Error> {
        let token = required_env("SINGULARITY_DISCORD_TOKEN")?;
        let channel_id = parse_id(
            "SINGULARITY_DISCORD_CHANNEL_ID",
            &required_env("SINGULARITY_DISCORD_CHANNEL_ID")?,
        )?;
        let guild_id = env::var("SINGULARITY_DISCORD_GUILD_ID")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .map(|value| parse_guild_id("SINGULARITY_DISCORD_GUILD_ID", &value))
            .transpose()?;
        let poll_seconds = env::var("SINGULARITY_DISCORD_POLL_SECONDS")
            .unwrap_or_else(|_| DEFAULT_POLL_SECONDS.to_string())
            .parse::<u64>()
            .map_err(|_| invalid_setting("invalid Discord poll interval"))?;
        if poll_seconds == 0 {
            return Err(invalid_setting(
                "Discord poll interval must be greater than zero",
            ));
        }
        let timeout = env::var("SINGULARITY_DISCORD_TIMEOUT_SECONDS")
            .unwrap_or_else(|_| DEFAULT_TIMEOUT_SECONDS.to_string())
            .parse::<u64>()
            .map_err(|_| invalid_setting("invalid Discord HTTP timeout"))?;
        if timeout == 0 {
            return Err(invalid_setting(
                "Discord HTTP timeout must be greater than zero",
            ));
        }
        Ok(Self {
            token,
            channel_id,
            guild_id,
            api_url: env::var("SINGULARITY_DISCORD_API_URL")
                .unwrap_or_else(|_| DEFAULT_API_URL.to_string()),
            api_token: env::var("SINGULARITY_DISCORD_READ_TOKEN")
                .or_else(|_| env::var("SINGULARITY_READ_TOKEN"))
                .ok(),
            web_url: env::var("SINGULARITY_DISCORD_WEB_URL")
                .unwrap_or_else(|_| DEFAULT_WEB_URL.to_string()),
            poll_interval: Duration::from_secs(poll_seconds),
            state_path: PathBuf::from(
                env::var("SINGULARITY_DISCORD_STATE_PATH")
                    .unwrap_or_else(|_| DEFAULT_STATE_PATH.to_string()),
            ),
        })
    }
}

impl ApiClient {
    fn from_config(config: &Config) -> Result<Self, std::io::Error> {
        let timeout = env::var("SINGULARITY_DISCORD_TIMEOUT_SECONDS")
            .unwrap_or_else(|_| DEFAULT_TIMEOUT_SECONDS.to_string())
            .parse::<u64>()
            .map_err(|_| invalid_setting("invalid Discord HTTP timeout"))?;
        let http = HttpClient::builder()
            .timeout(Duration::from_secs(timeout))
            .user_agent("singularity-platform-discord-bot/0.1")
            .build()
            .map_err(std::io::Error::other)?;
        Ok(Self {
            http,
            base_url: config.api_url.trim_end_matches('/').to_string(),
            token: config.api_token.clone(),
        })
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, ApiError> {
        self.get_url(format!(
            "{}/{}",
            self.base_url,
            path.trim_start_matches('/')
        ))
        .await
    }

    async fn get_url<T: DeserializeOwned>(&self, url: String) -> Result<T, ApiError> {
        self.request(self.http.get(url)).await
    }

    async fn request<T: DeserializeOwned>(
        &self,
        mut request: reqwest::RequestBuilder,
    ) -> Result<T, ApiError> {
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        let response = request.send().await.map_err(|_| ApiError::unavailable())?;
        if !response.status().is_success() {
            return Err(ApiError::status(response.status().as_u16()));
        }
        let body = response
            .bytes()
            .await
            .map_err(|_| ApiError::invalid_response())?;
        serde_json::from_slice(&body).map_err(|_| ApiError::invalid_response())
    }

    async fn list_events(
        &self,
        after_start_time: u32,
        after_match_id: u64,
    ) -> Result<Vec<ApiMatchEvent>, ApiError> {
        self.get(&format!(
            "events/matches?limit=100&after_start_time={after_start_time}&after_match_id={after_match_id}"
        ))
        .await
    }

    async fn events_after(&self, mut after: (u32, u64)) -> Result<Vec<ApiMatchEvent>, ApiError> {
        let mut events = Vec::new();
        loop {
            let page = self.list_events(after.0, after.1).await?;
            let full = page.len() == EVENT_PAGE_LIMIT;
            events.extend(page);
            if !full {
                return Ok(events);
            }
            let last = events.last().expect("full event page");
            after = (last.start_time, last.match_id);
        }
    }

    /// The live report list sits at the platform root, outside `/api`, so the
    /// web app's proxy never serves its account IDs to browsers.
    async fn list_live(&self, since: u64) -> Result<Vec<ApiLiveMatch>, ApiError> {
        self.get_url(format!("{}/live?since={since}", self.root()))
            .await
    }

    fn root(&self) -> &str {
        self.base_url.strip_suffix("/api").unwrap_or(&self.base_url)
    }

    fn publish_scout(&self, id: u64, cards: Vec<crate::live::Scout>) {
        if self.token.is_none() {
            return;
        }
        let api = self.clone();
        tokio::spawn(async move {
            let req = api
                .http
                .post(format!("{}/live/{id}/scout", api.root()))
                .timeout(Duration::from_secs(3))
                .header("Content-Type", "application/json")
                .body(serde_json::to_vec(&cards).expect("scout cards serialize"));
            if let Err(error) = api.request::<bool>(req).await {
                warn!(%error,"Could not cache scouting for the dashboard");
            }
        });
    }

    async fn encounters(
        &self,
        active: &ActiveMatch,
        linked: &HashMap<u32, u64>,
        reporters: &[u32],
    ) -> crate::read_api::encounters::Records {
        let players: Vec<_> = active.players.iter().filter_map(|p| p.account_id).collect();
        let friends = players
            .iter()
            .copied()
            .filter(|id| linked.contains_key(id) || reporters.contains(id))
            .collect();
        let lobby = crate::read_api::encounters::Lobby {
            match_id: active.match_id,
            friends,
            players,
        };
        let request = self
            .http
            .post(format!("{}/live/encounters", self.root()))
            .timeout(Duration::from_secs(2))
            .header("Content-Type", "application/json")
            .body(serde_json::to_vec(&lobby).expect("numeric lobby fields serialize"));
        self.request(request).await.unwrap_or_else(|error| {
            warn!(%error, "Skipping local encounter history");
            Default::default()
        })
    }

    async fn get_match(&self, identifier: &str) -> Result<ApiMatchDetail, ApiError> {
        self.get(&format!("matches/{}", identifier_segment(identifier)))
            .await
    }

    async fn records(&self, id: u64) -> BySlot {
        let request = self
            .http
            .get(format!("{}/live/{id}/records", self.root()))
            .timeout(Duration::from_secs(2));
        self.request(request).await.unwrap_or_else(|error| {
            warn!(%error, match_id = id, "Skipping personal records");
            BySlot::new()
        })
    }

    async fn get_player(
        &self,
        account_id: u32,
        last_matches: Option<u32>,
    ) -> Result<ApiPlayerAverage, ApiError> {
        let path = player_path(&format!("players/{account_id}"), last_matches);
        self.get(&path).await
    }

    async fn get_player_by_name(
        &self,
        name: &str,
        last_matches: Option<u32>,
    ) -> Result<ApiPlayerAverage, ApiError> {
        let path = player_path(
            &format!("players/by-name/{}", identifier_segment(name)),
            last_matches,
        );
        self.get(&path).await
    }
}

impl ApiError {
    fn unavailable() -> Self {
        Self("The match API is unavailable right now.".to_string())
    }

    fn invalid_response() -> Self {
        Self("The match API returned an invalid response.".to_string())
    }

    fn status(status: u16) -> Self {
        if status == 404 {
            Self("No matching player or match was found.".to_string())
        } else {
            Self("The match API could not complete that request.".to_string())
        }
    }
}

impl Display for ApiError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for ApiError {}

impl State {
    async fn load(path: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let bytes = match fs::read(path).await {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error.into()),
        };
        if bytes.is_empty() {
            return Ok(Self {
                path: path.to_path_buf(),
                file: empty_state(),
            });
        }
        #[cfg(unix)]
        fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).await?;
        let file: StateFile = serde_json::from_slice(&bytes)?;
        if file.version != 1 {
            return Err(invalid_setting("unsupported Discord state version").into());
        }
        Ok(Self {
            path: path.to_path_buf(),
            file,
        })
    }

    async fn save(&self) -> Result<(), Box<dyn std::error::Error>> {
        if let Some(parent) = self
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).await?;
        }
        let bytes = serde_json::to_vec_pretty(&self.file)?;
        let temp = self.path.with_file_name(format!(
            ".{}.tmp-{}-{}",
            self.path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("discord-state.json"),
            std::process::id(),
            now_seconds()
        ));
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temp)
            .await?;
        file.write_all(&bytes).await?;
        file.flush().await?;
        file.sync_data().await?;
        drop(file);
        #[cfg(unix)]
        fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600)).await?;
        fs::rename(temp, &self.path).await?;
        Ok(())
    }
}

impl Service {
    async fn set_http(&self, http: Arc<Http>) {
        *self.http.lock().await = Some(http);
    }

    async fn handle_command(&self, command: &CommandInteraction) -> Result<Reply, ApiError> {
        let options = command.data.options();
        match command.data.name.as_str() {
            "link" => self.handle_link(command, &options).await,
            "last" => self.handle_last(command, &options).await,
            "session" => {
                let session = self.state.lock().await.file.session;
                Ok(Reply::Text(if session.active_at(now_seconds()) {
                    format!("**Session** · {}", session.record())
                } else {
                    "No active session. A new one starts with the next group result.".into()
                }))
            }
            "match" => self.handle_match(&options).await,
            "stats" => self.handle_stats(command, &options).await,
            "leaderboard" => self.handle_leaderboard(&options).await,
            _ => Ok(Reply::Text("Unknown command.".to_string())),
        }
    }

    async fn handle_link(
        &self,
        command: &CommandInteraction,
        options: &[ResolvedOption<'_>],
    ) -> Result<Reply, ApiError> {
        let Some(input) = string_option(options, "account") else {
            return Ok(Reply::Text(
                "Provide a Steam profile URL or account ID.".to_string(),
            ));
        };
        let account_id = parse_account_id(&input).ok_or_else(|| {
            ApiError("That is not a supported Steam profile or account ID.".into())
        })?;
        // Linking doesn't need a tracked match: a new player has none until a
        // collector sends their first one. Only the reply depends on it.
        let tracked = self.api.get_player(account_id, Some(1)).await.is_ok();
        let user_id = command.user.id.get().to_string();
        let linked = LinkedAccount {
            account_id,
            discord_name: command.user.name.clone(),
            linked_at: now_seconds(),
        };
        let mut state = self.state.lock().await;
        state.file.links.insert(user_id, linked);
        state
            .save()
            .await
            .map_err(|_| ApiError("The bot could not save your account link.".into()))?;
        let note = if tracked {
            ""
        } else {
            " Singularity has no matches for you yet; they appear after your next match with the collector running."
        };
        Ok(Reply::Text(format!(
            "Your Steam account is linked. Account IDs are kept private by the bot.{note}"
        )))
    }

    async fn handle_last(
        &self,
        command: &CommandInteraction,
        options: &[ResolvedOption<'_>],
    ) -> Result<Reply, ApiError> {
        let player = if let Some(player) = string_option(options, "player") {
            self.player_lookup(&player, Some(1)).await?
        } else {
            let account_id = self.linked_account(command.user.id).await?;
            self.api.get_player(account_id, Some(1)).await?
        };
        let recent = player
            .recent
            .first()
            .ok_or_else(|| ApiError("That player has no processed matches yet.".into()))?;
        let detail = self.api.get_match(&recent.uuid).await?;
        Ok(Reply::Post(self.lookup_post(&detail).await))
    }

    async fn handle_match(&self, options: &[ResolvedOption<'_>]) -> Result<Reply, ApiError> {
        let Some(identifier) = string_option(options, "identifier") else {
            return Ok(Reply::Text(
                "Provide a public match UUID or match ID.".to_string(),
            ));
        };
        let detail = self.api.get_match(&identifier).await?;
        Ok(Reply::Post(self.lookup_post(&detail).await))
    }

    async fn handle_stats(
        &self,
        command: &CommandInteraction,
        options: &[ResolvedOption<'_>],
    ) -> Result<Reply, ApiError> {
        let last = integer_option(options, "last")
            .map(|value| value.clamp(1, i64::from(MAX_STATS_MATCHES)) as u32);
        let player = if let Some(player) = string_option(options, "player") {
            self.player_lookup(&player, last).await?
        } else {
            let account_id = self.linked_account(command.user.id).await?;
            self.api.get_player(account_id, last).await?
        };
        let hero = player.heroes.first().map_or("—", |h| h.name.as_str());
        let svg = charts::form_card(
            &player.name,
            &format!("Signature · {hero}"),
            &format!(
                "{:.0}% wins · {:.2} KDA",
                player.win_rate * 100.,
                player.kda
            ),
            player.recent.iter().map(|g| g.team == g.winning_team),
        );
        let report = charts::Report {
            embed: self.stats_embed(&player, last),
            svg,
        };
        Ok(Reply::Panel(Box::new(report.response().await)))
    }

    async fn handle_leaderboard(&self, options: &[ResolvedOption<'_>]) -> Result<Reply, ApiError> {
        let stat = string_option(options, "stat").unwrap_or_else(|| "kdr".to_string());
        let period = string_option(options, "period").unwrap_or_else(|| "all".to_string());
        let last = match period.as_str() {
            "all" => None,
            "last_10" => Some(10),
            "last_20" => Some(20),
            "last_50" => Some(50),
            _ => {
                return Ok(Reply::Text(
                    "Choose a supported leaderboard period.".to_string(),
                ));
            }
        };
        let links = {
            let state = self.state.lock().await;
            state.file.links.values().cloned().collect::<Vec<_>>()
        };
        if links.is_empty() {
            return Ok(Reply::Text(
                "Nobody has linked a Steam account yet.".to_string(),
            ));
        }
        let mut entries = Vec::new();
        for link in links {
            let Ok(player) = self.api.get_player(link.account_id, last).await else {
                continue;
            };
            entries.push(LeaderboardEntry {
                name: link.discord_name,
                value: stat_value(&stat, &player),
            });
        }
        entries.sort_by(|left, right| right.value.total_cmp(&left.value));
        if entries.is_empty() {
            return Err(ApiError(
                "No linked player has processed matches yet.".into(),
            ));
        }
        let lines = entries
            .iter()
            .take(10)
            .enumerate()
            .map(|(index, entry)| {
                format!(
                    "**{}. {}** — {}",
                    index + 1,
                    entry.name,
                    format_stat(&stat, entry.value)
                )
            })
            .collect::<Vec<_>>();
        Ok(Reply::Text(format!(
            "**Leaderboard: {} ({})**\n{}",
            stat_label(&stat),
            period_label(&period),
            lines.join("\n")
        )))
    }

    async fn linked_account(&self, user_id: UserId) -> Result<u32, ApiError> {
        self.state
            .lock()
            .await
            .file
            .links
            .get(&user_id.get().to_string())
            .map(|link| link.account_id)
            .ok_or_else(|| ApiError("Link your Steam account first with /link.".into()))
    }

    async fn player_lookup(
        &self,
        input: &str,
        last_matches: Option<u32>,
    ) -> Result<ApiPlayerAverage, ApiError> {
        if let Some(account_id) = parse_account_id(input) {
            self.api.get_player(account_id, last_matches).await
        } else {
            self.api.get_player_by_name(input, last_matches).await
        }
    }

    async fn lookup_post(&self, detail: &ApiMatchDetail) -> Post {
        let records = self.api.records(detail.match_id).await;
        let state = self.state.lock().await;
        let friends = state
            .file
            .live_friends
            .get(&detail.match_id)
            .map(Vec::as_slice)
            .unwrap_or_default();
        match_post(
            detail,
            &[],
            friends,
            &self.config.web_url,
            state.file.session,
            &records,
        )
    }

    fn stats_embed(&self, player: &ApiPlayerAverage, last: Option<u32>) -> CreateEmbed {
        let scope = last
            .map(|matches| format!("last {matches} matches"))
            .unwrap_or_else(|| "all processed matches".to_string());
        let heroes = player
            .heroes
            .iter()
            .take(5)
            .map(|hero| format!("{} ({})", hero.name, hero.matches))
            .collect::<Vec<_>>();
        CreateEmbed::new()
            .title(format!("{} — {}", display_name(&player.name), scope))
            .field("KDR", format!("{:.2}", player.kdr), true)
            .field("KDA", format!("{:.2}", player.kda), true)
            .field("Win rate", format!("{:.1}%", player.win_rate * 100.0), true)
            .field("Accuracy", format!("{:.1}%", player.accuracy * 100.0), true)
            .field(
                "Crit rate",
                format!("{:.1}%", player.crit_rate * 100.0),
                true,
            )
            .field(
                "Damage/min",
                format!("{:.0}", player.damage_per_minute),
                true,
            )
            .field(
                "Most played heroes",
                if heroes.is_empty() {
                    "No hero data".to_string()
                } else {
                    heroes.join(", ")
                },
                false,
            )
    }
}

#[async_trait]
impl EventHandler for Handler {
    async fn ready(&self, context: Context, ready: Ready) {
        self.service.set_http(Arc::clone(&context.http)).await;
        let commands = command_definitions();
        let result = if let Some(guild_id) = self.service.config.guild_id {
            guild_id.set_commands(&context.http, commands).await
        } else {
            Command::set_global_commands(&context.http, commands).await
        };
        match result {
            Ok(commands) => {
                info!(count = commands.len(), user = %ready.user.name, "Discord bot ready")
            }
            Err(error) => warn!(%error, "Discord slash commands could not be registered"),
        }
    }

    async fn interaction_create(&self, context: Context, interaction: Interaction) {
        if let Interaction::Autocomplete(command) = interaction {
            let choices = performance::autocomplete(&self.service, &command).await;
            if let Err(error) = command
                .create_response(
                    &context.http,
                    serenity::all::CreateInteractionResponse::Autocomplete(choices),
                )
                .await
            {
                warn!(%error,"Discord suggestions unavailable");
            }
            return;
        }
        if let Interaction::Component(component) = interaction {
            if component.data.custom_id.starts_with("profile:") {
                if let Err(error) =
                    performance::select_profile(&self.service, &context.http, &component).await
                {
                    warn!(%error,"Discord profile failed");
                }
                return;
            }
            if component.data.custom_id.starts_with("compare:") {
                if let Err(error) = charts::select(&self.service, &context.http, &component).await {
                    warn!(%error,"Comparison chart unavailable");
                }
                return;
            }
            if let Err(error) = panels::handle(&self.service, &context.http, &component).await {
                warn!(%error, "Discord match panel failed");
            }
            return;
        }
        let Interaction::Command(command) = interaction else {
            return;
        };
        let tracking = tracking::is_command(&command.data.name);
        let performance = performance::is_command(&command.data.name);
        let deferred = if tracking || performance {
            command.defer_ephemeral(&context.http).await
        } else {
            command.defer(&context.http).await
        };
        if let Err(error) = deferred {
            warn!(%error, "Discord interaction could not be deferred");
            return;
        }
        let result = if performance {
            performance::handle(&self.service, &command).await
        } else if tracking {
            tracking::handle(&self.service, &command).await
        } else {
            self.service.handle_command(&command).await
        };
        let reply = match result {
            Ok(reply) => reply,
            Err(error) => Reply::Text(error.to_string()),
        };
        let response = match reply {
            Reply::Panel(panel) => *panel,
            Reply::Text(content) => EditInteractionResponse::new().content(content),
            Reply::Embed(embed) => EditInteractionResponse::new().embed(*embed),
            Reply::Post(post) => EditInteractionResponse::new()
                .content(post.content)
                .embeds(post.embeds)
                .components(post.components),
        };
        if let Err(error) = command.edit_response(&context.http, response).await {
            warn!(%error, "Discord interaction response failed");
        }
    }
}

async fn poll_notifications(service: Arc<Service>) {
    let mut ticker = interval(service.config.poll_interval);
    loop {
        ticker.tick().await;
        if let Err(error) = service.poll_once().await {
            warn!(%error, "Discord match notification poll failed");
        }
    }
}

async fn poll_reported_matches(service: Arc<Service>) {
    if service.live.is_none() {
        return;
    }
    let mut ticker = interval(REPORTED_POLL_INTERVAL);
    loop {
        ticker.tick().await;
        if let Err(error) = service.poll_reported_once().await {
            warn!(%error, "Reported live match poll failed");
        }
    }
}

async fn poll_live_matches(service: Arc<Service>) {
    let Some(live) = service.live.as_ref() else {
        return;
    };
    info!(
        interval_seconds = live.poll_interval.as_secs(),
        "Discord live match posts enabled"
    );
    let mut ticker = interval(live.poll_interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = ticker.tick() => {},
            _ = service.refresh_feed.notified() => ticker.reset(),
        }
        if let Err(error) = service.poll_live_once(live).await {
            warn!(%error, "Discord live match poll failed");
        }
    }
}

impl Service {
    async fn poll_live_once(&self, live: &LiveScout) -> Result<(), Box<dyn std::error::Error>> {
        let Some(http) = self.http.lock().await.clone() else {
            return Ok(());
        };
        let linked = Self::linked_accounts(&*self.state.lock().await);
        let mut account_ids = linked.keys().copied().collect::<Vec<_>>();
        for waiter in self.feed_waiters.lock().await.values() {
            account_ids.extend_from_slice(&waiter.accounts);
        }
        if account_ids.is_empty() {
            return Ok(());
        }
        account_ids.sort_unstable();
        account_ids.dedup();
        let mut matches = live
            .active_matches(&account_ids)
            .await
            .map_err(|error| error.to_string())?;
        // Release all pending lookups before doing slower per-player scouting.
        {
            let mut waiters = self.feed_waiters.lock().await;
            matches.retain(|active| !deliver_lobby(&mut waiters, active));
        }
        for active in matches {
            let has_linked = active
                .players
                .iter()
                .any(|player| player.account_id.is_some_and(|id| linked.contains_key(&id)));
            let posted = self
                .state
                .lock()
                .await
                .file
                .live_posted
                .contains(&active.match_id);
            if !has_linked || posted || !self.live_in_flight.lock().await.insert(active.match_id) {
                continue;
            }
            let names = Self::linked_names(&*self.state.lock().await);
            let post = live
                .scout(
                    &active,
                    &linked,
                    &names,
                    &[],
                    self.api.encounters(&active, &linked, &[]),
                )
                .await;
            let roster = scorecard::roster(&post).await;
            self.api.publish_scout(active.match_id, post.scout);
            let message = CreateMessage::new()
                .content(live_heading(&active, ""))
                .embeds(post.embeds)
                .allowed_mentions(CreateAllowedMentions::new());
            let message = if let Some(image) = roster {
                message.add_file(image)
            } else {
                message
            };
            let result = async {
                let _update = self.message_update.lock().await;
                if self.state.lock().await.file.processed(active.match_id) {
                    return Ok::<_, Box<dyn std::error::Error>>(());
                }
                let sent = self.config.channel_id.send_message(&http, message).await?;
                self.remember_live_post(active.match_id, sent.id, false)
                    .await?;
                self.remember_live_friends(active.match_id, post.friends)
                    .await
            }
            .await
            .map_err(|error| error.to_string());
            self.live_in_flight.lock().await.remove(&active.match_id);
            result?;
        }
        Ok(())
    }

    fn linked_accounts(state: &State) -> HashMap<u32, u64> {
        state
            .file
            .links
            .iter()
            .filter_map(|(user_id, link)| Some((link.account_id, user_id.parse::<u64>().ok()?)))
            .collect()
    }

    fn linked_names(state: &State) -> HashMap<u32, String> {
        state
            .file
            .links
            .values()
            .map(|link| (link.account_id, link.discord_name.clone()))
            .collect()
    }

    /// Keeps the friends' heroes for the after-match summary.
    async fn remember_live_friends(
        &self,
        match_id: u64,
        friends: Vec<(String, String)>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut state = self.state.lock().await;
        state.file.live_friends.insert(match_id, friends);
        while state.file.live_friends.len() > LIVE_POSTED_LIMIT {
            state.file.live_friends.pop_first();
        }
        state.save().await
    }

    async fn remember_live_post(
        &self,
        match_id: u64,
        message: MessageId,
        unfilled: bool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut state = self.state.lock().await;
        state.file.live_messages.insert(match_id, message.get());
        if unfilled {
            state.file.live_unfilled.insert(match_id);
        }
        state.file.live_retry_after.remove(&match_id);
        state.file.live_posted.push(match_id);
        let excess = state
            .file
            .live_posted
            .len()
            .saturating_sub(LIVE_POSTED_LIMIT);
        for old in state.file.live_posted.drain(..excess).collect::<Vec<_>>() {
            state.file.forget_message(old);
        }
        state.save().await
    }

    /// Deletes the live post of a lobby that was destroyed within minutes of
    /// forming: the match was cancelled because someone failed to load in.
    async fn delete_cancelled_posts(&self, reported: &[ApiLiveMatch]) {
        let Some(http) = self.http.lock().await.clone() else {
            return;
        };
        for report in reported.iter().filter(|report| cancelled(report)) {
            let Some(message_id) = self
                .state
                .lock()
                .await
                .file
                .live_messages
                .get(&report.match_id)
                .copied()
            else {
                continue;
            };
            let deleted = self
                .config
                .channel_id
                .delete_message(&http, MessageId::new(message_id))
                .await;
            match deleted {
                Ok(()) => info!(
                    match_id = report.match_id,
                    "Deleted the post for a cancelled match"
                ),
                Err(error) => {
                    warn!(match_id = report.match_id, %error, "Could not delete the post for a cancelled match")
                }
            }
            let mut state = self.state.lock().await;
            state.file.forget_message(report.match_id);
            if let Err(error) = state.save().await {
                warn!(%error, "Could not save the bot state");
            }
        }
    }

    /// Starts a lookup for each match a collector reported starting.
    async fn poll_reported_once(self: &Arc<Self>) -> Result<(), Box<dyn std::error::Error>> {
        if self.live.is_none() || self.http.lock().await.is_none() {
            return Ok(());
        }
        let now = now_seconds();
        let reported = self
            .api
            .list_live(now.saturating_sub(TRACKED_WINDOW_SECONDS))
            .await?;
        self.delete_cancelled_posts(&reported).await;
        for report in reported {
            if let Some(phase) = MatchPhase::after_play(&report, now) {
                self.feed_waiters.lock().await.remove(&report.match_id);
                if let Err(error) = self.update_phase(&report, phase).await {
                    warn!(match_id = report.match_id, %error, "Could not update match status");
                }
                continue;
            }
            let Some(started_at) = report.started_at else {
                continue;
            };
            let fresh = report.ended_at.is_none()
                && now.saturating_sub(started_at) < REPORTED_MAX_AGE_SECONDS;
            let (posted, unfilled, retry_after) = {
                let state = self.state.lock().await;
                let unfilled = state
                    .file
                    .live_unfilled
                    .contains(&report.match_id)
                    .then(|| state.file.live_messages.get(&report.match_id).copied())
                    .flatten();
                (
                    state.file.live_posted.contains(&report.match_id),
                    unfilled,
                    state.file.live_retry_after.get(&report.match_id).copied(),
                )
            };
            if !fresh {
                // Dropping the sender cancels any queued or running lookup.
                self.feed_waiters.lock().await.remove(&report.match_id);
                continue;
            }
            if unfilled.is_none() && (posted || retry_after.is_some_and(|at| at > now)) {
                continue;
            }
            if !self.live_in_flight.lock().await.insert(report.match_id) {
                continue;
            }
            let service = Arc::clone(self);
            tokio::spawn(async move {
                let match_id = report.match_id;
                let result = service
                    .post_reported(report, unfilled, retry_after)
                    .await
                    .map_err(|error| error.to_string());
                service.feed_waiters.lock().await.remove(&match_id);
                if let Err(message) = result {
                    warn!(match_id, error = %message, "Reported live match could not be posted");
                    service
                        .schedule_live_retry(match_id, BROADCAST_RETRY_DELAY)
                        .await;
                }
                service.live_in_flight.lock().await.remove(&match_id);
            });
        }
        Ok(())
    }

    /// Race the shared watch-tab poll against the broadcast for one placeholder.
    async fn post_reported(
        &self,
        report: ApiLiveMatch,
        existing: Option<u64>,
        retry_after: Option<u64>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(live) = self.live.as_ref() else {
            return Ok(());
        };
        let Some(http) = self.http.lock().await.clone() else {
            return Ok(());
        };
        let linked = Self::linked_accounts(&*self.state.lock().await);
        let message_id = if let Some(message_id) = existing {
            info!(
                match_id = report.match_id,
                "Resuming an unfinished live post"
            );
            MessageId::new(message_id)
        } else {
            let _update = self.message_update.lock().await;
            if self.state.lock().await.file.processed(report.match_id) {
                return Ok(());
            }
            let message = self
                .config
                .channel_id
                .send_message(
                    &http,
                    CreateMessage::new()
                        .content(match_found_text(&report, &linked))
                        .allowed_mentions(CreateAllowedMentions::new()),
                )
                .await?;
            self.remember_live_post(report.match_id, message.id, true)
                .await?;
            info!(match_id = report.match_id, "Posted match found");
            message.id
        };

        let (sender, receiver) = oneshot::channel();
        self.feed_waiters.lock().await.insert(
            report.match_id,
            FeedWaiter {
                accounts: report.account_ids.clone(),
                sender,
            },
        );
        self.refresh_feed.notify_one();
        let Some(active) = self
            .lookup_lobby(live, &report, retry_after, receiver)
            .await
        else {
            return Ok(());
        };
        self.feed_waiters.lock().await.remove(&report.match_id);
        let names = Self::linked_names(&*self.state.lock().await);
        let post = live
            .scout(
                &active,
                &linked,
                &names,
                &report.account_ids,
                self.api.encounters(&active, &linked, &report.account_ids),
            )
            .await;
        let roster = scorecard::roster(&post).await;
        self.api.publish_scout(report.match_id, post.scout);
        let _update = self.message_update.lock().await;
        if !self
            .state
            .lock()
            .await
            .file
            .live_unfilled
            .contains(&report.match_id)
        {
            return Ok(());
        }
        self.remember_live_friends(report.match_id, post.friends)
            .await?;
        let edit = EditMessage::new()
            .content(live_heading(&active, &players_text(&report, &linked)))
            .embeds(post.embeds)
            .allowed_mentions(CreateAllowedMentions::new());
        let edit = if let Some(image) = roster {
            edit.new_attachment(image)
        } else {
            edit
        };
        self.config
            .channel_id
            .edit_message(&http, message_id, edit)
            .await?;
        let mut state = self.state.lock().await;
        state.file.live_unfilled.remove(&report.match_id);
        state.file.live_retry_after.remove(&report.match_id);
        state.save().await?;
        info!(match_id = report.match_id, "Posted reported live match");
        Ok(())
    }

    async fn lookup_lobby(
        &self,
        live: &LiveScout,
        report: &ApiLiveMatch,
        retry_after: Option<u64>,
        mut feed: oneshot::Receiver<ActiveMatch>,
    ) -> Option<ActiveMatch> {
        let mut delay = Duration::from_secs(
            retry_after
                .unwrap_or_default()
                .saturating_sub(now_seconds()),
        );
        let expires = report.started_at? + REPORTED_MAX_AGE_SECONDS;
        let deadline =
            tokio::time::sleep(Duration::from_secs(expires.saturating_sub(now_seconds())));
        tokio::pin!(deadline);
        let mut broadcast_enabled = true;
        loop {
            let lookup = async {
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                live.broadcast_players(report.match_id, report.started_at)
                    .await
            };
            let error = tokio::select! {
                biased;
                _ = &mut deadline => return None,
                result = &mut feed => {
                    let active = result.ok()?;
                    info!(match_id = report.match_id, "Watch-tab feed supplied the lobby");
                    return Some(active);
                },
                result = lookup, if broadcast_enabled => match result {
                    Ok(active) => return Some(active),
                    Err(error) => error,
                },
            };
            warn!(match_id = report.match_id, %error, "Broadcast unavailable; watch-tab polling continues");
            broadcast_enabled = error.retryable_error();
            if broadcast_enabled {
                delay = broadcast_retry_delay(error.retry_after());
                self.schedule_live_retry(report.match_id, delay).await;
            }
        }
    }

    async fn schedule_live_retry(&self, match_id: u64, delay: Duration) {
        let retry_at = now_seconds().saturating_add(delay.as_secs());
        let mut state = self.state.lock().await;
        state.file.live_retry_after.insert(match_id, retry_at);
        if let Err(error) = state.save().await {
            warn!(match_id, %error, "Could not save the live scout retry time");
        }
        info!(
            match_id,
            retry_in_seconds = delay.as_secs(),
            "Live lobby lookup will be retried"
        );
    }

    async fn update_phase(
        &self,
        report: &ApiLiveMatch,
        phase: MatchPhase,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(http) = self.http.lock().await.clone() else {
            return Ok(());
        };
        let _update = self.message_update.lock().await;
        let state = self.state.lock().await;
        let id = report.match_id;
        let Some(&message_id) = state.file.live_messages.get(&id) else {
            return Ok(());
        };
        if state.file.processed(id)
            || state.file.live_phases.get(&id) == Some(&phase)
            || (phase == MatchPhase::Unscouted && !state.file.live_unfilled.contains(&id))
        {
            return Ok(());
        }
        let who = players_text(report, &Self::linked_accounts(&state));
        drop(state);
        let mut content = format!("{} · Match `{id}`", phase.label());
        if !who.is_empty() {
            content.push_str(&format!("\n👥 {who}"));
        }
        let result = self
            .config
            .channel_id
            .edit_message(
                &http,
                MessageId::new(message_id),
                EditMessage::new()
                    .content(content)
                    .allowed_mentions(CreateAllowedMentions::new()),
            )
            .await;
        let mut state = self.state.lock().await;
        match result {
            Err(error) if missing_message(&error) => state.file.forget_message(id),
            Err(error) => return Err(error.into()),
            Ok(_) => {
                state.file.live_phases.insert(id, phase);
            }
        }
        state.file.live_unfilled.remove(&report.match_id);
        state.file.live_retry_after.remove(&report.match_id);
        state.save().await?;
        Ok(())
    }

    async fn poll_once(&self) -> Result<(), Box<dyn std::error::Error>> {
        let Some(http) = self.http.lock().await.clone() else {
            return Ok(());
        };
        let cutoff = now_seconds().saturating_sub(TRACKED_WINDOW_SECONDS) as u32;
        let cursor = {
            let state = self.state.lock().await;
            if state.file.initialized {
                (state.file.last_start_time, state.file.last_match_id)
            } else {
                (cutoff, 0)
            }
        };
        // The events API orders by game start, not ingestion time. A recovered
        // result can land behind the cursor after a newer game has posted.
        let mut events = self.api.events_after(cursor.min((cutoff, 0))).await?;
        {
            let mut state = self.state.lock().await;
            if state.file.processed_matches.is_none() {
                state.file.seed_processed(&events, cutoff);
                state.save().await?;
            }
            if let Some(seen) = &state.file.processed_matches {
                events.retain(|event| !seen.contains_key(&event.match_id));
            }
        }
        // Matches our collectors reported live get a post even without
        // configured members, naming the linked players who were in them.
        if events.is_empty() {
            return self.post_finished_session(&http).await;
        }
        let reported = self
            .api
            .list_live(u64::from(cutoff))
            .await?
            .into_iter()
            .map(|live| (live.match_id, live.account_ids))
            .collect::<HashMap<_, _>>();
        for event in events {
            let late = (event.start_time, event.match_id) <= cursor;
            let (detail, records) = tokio::join!(
                self.api.get_match(&event.uuid),
                self.api.records(event.match_id)
            );
            let detail = match detail {
                Err(error) if late => {
                    warn!(%error, match_id = event.match_id, "Recovered match unavailable; retrying next poll");
                    continue;
                }
                result => result?,
            };
            let _update = self.message_update.lock().await;
            let mut state = self.state.lock().await;
            let reporters = reported.get(&event.match_id);
            let existing = state.file.live_messages.get(&event.match_id).copied();
            if existing.is_some()
                || reporters.is_some()
                || detail.players.iter().any(|player| player.member.is_some())
            {
                let linked = Self::linked_accounts(&state);
                let mut played_by = reporters
                    .into_iter()
                    .flatten()
                    .filter_map(|account_id| linked.get(account_id).copied())
                    .collect::<Vec<_>>();
                played_by.sort_unstable();
                played_by.dedup();
                let friends = state
                    .file
                    .live_friends
                    .get(&event.match_id)
                    .cloned()
                    .unwrap_or_default();
                // An older result must not replace the latest session or streak.
                let session = if late {
                    state.file.session
                } else {
                    state.file.session.with_match(&detail, &friends)
                };
                let mut post = match_post(
                    &detail,
                    &played_by,
                    &friends,
                    &self.config.web_url,
                    session,
                    &records,
                );
                if late {
                    post.content.push_str("\n↩️ Recovered result");
                }
                drop(state);
                let rows = detail
                    .players
                    .iter()
                    .filter_map(|p| {
                        let name = friend_name(p, &friends)?;
                        let mut title = format!("{name} · {}", p.hero.name);
                        if let Some(award) = records.get(&p.slot) {
                            if !award.personal.is_empty() {
                                title = format!("★ PB · {name}")
                            } else if award.streak >= 3 {
                                title = format!("{} wins · {name}", award.streak)
                            }
                        }
                        Some((
                            p.hero.icon.clone(),
                            title,
                            format!(
                                "{} / {} / {} · {:+.1} impact",
                                p.kills, p.deaths, p.assists, p.impact.score
                            ),
                        ))
                    })
                    .collect();
                let image = scorecard::strip(
                    &format!(
                        "Match {} · {}",
                        detail.match_id,
                        format_duration(detail.duration_s)
                    ),
                    rows,
                )
                .await;
                self.publish_result(&http, existing, post, image).await?;
                state = self.state.lock().await;
                state.file.forget_message(event.match_id);
                state.file.recaps.record(&detail, &friends, late, &records);
                state.file.session = session;
            }
            state.file.remember_processed(&event, cutoff);
            state.save().await?;
        }
        self.post_finished_session(&http).await
    }

    async fn publish_result(
        &self,
        http: &Http,
        existing: Option<u64>,
        post: Post,
        image: Option<serenity::all::CreateAttachment>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if let Some(id) = existing {
            let edit = EditMessage::new()
                .content(post.content.clone())
                .attachments(serenity::all::EditAttachments::new())
                .components(post.components.clone())
                .embeds(post.embeds.clone())
                .allowed_mentions(CreateAllowedMentions::new());
            let edit = if let Some(file) = image.clone() {
                edit.new_attachment(file)
            } else {
                edit
            };
            match self
                .config
                .channel_id
                .edit_message(http, MessageId::new(id), edit)
                .await
            {
                Ok(_) => return Ok(()),
                Err(error) if missing_message(&error) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let message = CreateMessage::new()
            .content(post.content)
            .components(post.components)
            .embeds(post.embeds)
            .allowed_mentions(CreateAllowedMentions::new());
        let message = if let Some(file) = image {
            message.add_file(file)
        } else {
            message
        };
        self.config.channel_id.send_message(http, message).await?;
        Ok(())
    }
}

impl StateFile {
    fn processed(&self, id: u64) -> bool {
        self.processed_matches
            .as_ref()
            .is_some_and(|seen| seen.contains_key(&id))
    }

    fn forget_message(&mut self, id: u64) {
        self.live_messages.remove(&id);
        self.live_unfilled.remove(&id);
        self.live_retry_after.remove(&id);
        self.live_phases.remove(&id);
    }
    fn seed_processed(&mut self, events: &[ApiMatchEvent], cutoff: u32) {
        if !self.initialized {
            (self.last_start_time, self.last_match_id) = events
                .last()
                .map(|last| (last.start_time, last.match_id))
                .unwrap_or((cutoff, 0));
            self.initialized = true;
        }
        let cursor = (self.last_start_time, self.last_match_id);
        self.processed_matches = Some(
            events
                .iter()
                .filter(|event| (event.start_time, event.match_id) <= cursor)
                .map(|event| (event.match_id, event.start_time))
                .collect(),
        );
    }

    fn remember_processed(&mut self, event: &ApiMatchEvent, cutoff: u32) {
        let seen = self.processed_matches.get_or_insert_default();
        seen.retain(|_, start| *start >= cutoff);
        seen.insert(event.match_id, event.start_time);
        (self.last_start_time, self.last_match_id) =
            (self.last_start_time, self.last_match_id).max((event.start_time, event.match_id));
    }
}

fn missing_message(error: &serenity::Error) -> bool {
    matches!(error, serenity::Error::Http(serenity::http::HttpError::UnsuccessfulRequest(response)) if response.error.code == 10008)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum MatchPhase {
    Unscouted,
    Waiting,
    Delayed,
}

impl MatchPhase {
    fn after_play(report: &ApiLiveMatch, now: u64) -> Option<Self> {
        if cancelled(report) {
            return None;
        }
        match report.ended_at {
            Some(end) if now.saturating_sub(end) >= 5 * 60 => Some(Self::Delayed),
            Some(_) => Some(Self::Waiting),
            None if now.saturating_sub(report.started_at?) >= REPORTED_MAX_AGE_SECONDS => {
                Some(Self::Unscouted)
            }
            None => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Unscouted => "🔵 **Match tracked** · Lobby unavailable",
            Self::Waiting => "🟡 **Match finished** · Waiting for results",
            Self::Delayed => "🟠 **Results delayed** · Waiting for match data",
        }
    }
}

/// A lobby destroyed within five minutes of forming never became a match.
fn cancelled(report: &ApiLiveMatch) -> bool {
    match (report.started_at, report.ended_at) {
        (Some(started), Some(ended)) => ended.saturating_sub(started) < CANCELLED_WITHIN_SECONDS,
        _ => false,
    }
}

/// Honor the API cooldown while keeping the process below six lookups per hour.
fn broadcast_retry_delay(retry_after: Option<Duration>) -> Duration {
    retry_after.unwrap_or_default().max(BROADCAST_RETRY_DELAY)
}

/// Linked players who reported the match, without adding presentation text.
fn players_text(report: &ApiLiveMatch, linked: &HashMap<u32, u64>) -> String {
    let mut players = report
        .account_ids
        .iter()
        .filter_map(|account_id| linked.get(account_id))
        .map(|user| format!("<@{user}>"))
        .collect::<Vec<_>>();
    players.sort();
    players.dedup();
    players.join(", ")
}

/// The first message for a reported match, before the teams are known.
fn match_found_text(report: &ApiLiveMatch, linked: &HashMap<u32, u64>) -> String {
    let reporters = players_text(report, linked);
    let reporters = if reporters.is_empty() {
        "Scouting the lobby".to_string()
    } else {
        format!("Reported by {reporters} · scouting the lobby")
    };
    format!(
        "🔎 **Match found**\nMatch `{}` · {reporters}",
        report.match_id
    )
}

/// The after-match post: result line, then one player card per team member.
type Friends = [(String, String)];

fn friend_name<'a>(player: &'a ApiDetailPlayer, friends: &'a Friends) -> Option<&'a str> {
    friends
        .iter()
        .find(|(hero, name)| *hero == player.hero.name && !name.trim().is_empty())
        .map(|(_, name)| name.as_str())
        .or_else(|| player.member.as_ref().map(|member| member.name.as_str()))
        .filter(|s| !s.trim().is_empty())
}

// Opposing friends and unscouted lobbies have no single group result.
fn group_win(detail: &ApiMatchDetail, friends: &Friends) -> Option<bool> {
    let mut teams = detail
        .players
        .iter()
        .filter(|p| friend_name(p, friends).is_some())
        .map(|p| p.team);
    let team = teams.next()?;
    (matches!(detail.winning_team, 0 | 1) && teams.all(|other| other == team))
        .then_some(team == detail.winning_team)
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
struct Session {
    last_id: u64,
    end: u64,
    wins: u32,
    losses: u32,
    streak: i32,
}

impl Session {
    fn active_at(self, time: u64) -> bool {
        self.end != 0 && time < self.end + u64::from(crate::SESSION_GAP_SECONDS)
    }

    fn with_match(self, detail: &ApiMatchDetail, friends: &Friends) -> Self {
        let Some(won) = group_win(detail, friends) else {
            return self;
        };
        if detail.match_id == self.last_id {
            return self;
        }
        let start = u64::from(detail.start_time);
        let mut next = if self.active_at(start) {
            self
        } else {
            Self::default()
        };
        next.end = next.end.max(start + u64::from(detail.duration_s));
        next.last_id = detail.match_id;
        if won {
            next.wins += 1;
            next.streak = next.streak.max(0) + 1;
        } else {
            next.losses += 1;
            next.streak = next.streak.min(0) - 1;
        }
        next
    }

    fn record(self) -> String {
        let mut text = format!("{}W – {}L", self.wins, self.losses);
        if self.streak >= 2 {
            text.push_str(&format!(" · 🔥 {}-win streak", self.streak));
        } else if self.streak <= -2 {
            text.push_str(&format!(" · {} losses in a row", -self.streak));
        }
        text
    }
}

fn match_mvp(detail: &ApiMatchDetail, friends: &Friends) -> Option<String> {
    let best = detail
        .players
        .iter()
        .map(|p| p.impact.score)
        .max_by(f64::total_cmp)?;
    let names = detail
        .players
        .iter()
        .filter(|p| p.impact.score == best)
        .map(|p| safe_embed_text(friend_name(p, friends).unwrap_or(&p.hero.name), 36))
        .collect::<Vec<_>>();
    if names.len() > 2 || names.len() == detail.players.len() {
        return None;
    }
    Some(format!(
        "👑 MVP · **{}** · {best:.2} impact",
        names.join(" & ")
    ))
}

fn match_post(
    detail: &ApiMatchDetail,
    played_by: &[u64],
    friends: &Friends,
    web_url: &str,
    session: Session,
    records: &BySlot,
) -> Post {
    let outcome = group_win(detail, friends);
    let (result, colour) = match outcome {
        Some(true) => ("🏆 **Victory**", 0x32996A_u32),
        Some(false) => ("❌ **Defeat**", 0xC44C50),
        None => ("🏁 **Match complete**", 0x5865F2),
    };
    let mut content = format!(
        "{result} · {} · **{}**",
        format_duration(detail.duration_s),
        detail.mode
    );
    if !played_by.is_empty() {
        let users = played_by
            .iter()
            .map(|user| format!("<@{user}>"))
            .collect::<Vec<_>>();
        content.push_str(&format!("\n👥 {}", users.join(", ")));
    }

    let mut recap = CreateEmbed::new().colour(colour);
    let mut summary = vec![];
    if outcome.is_none()
        && let Some(team) = TEAM_NAMES.get(detail.winning_team as usize)
    {
        summary.push(format!("🏆 **{team}** won"));
    }
    if let Some(mvp) = match_mvp(detail, friends) {
        summary.push(mvp);
    }
    if !summary.is_empty() {
        recap = recap.description(summary.join("\n"));
    }
    for p in &detail.players {
        if let Some(name) = friend_name(p, friends) {
            let mut stats = format!(
                "**{} / {} / {}** · {} damage",
                p.kills,
                p.deaths,
                p.assists,
                format_thousands(p.hero_damage)
            );
            if let Some(awards) = records.get(&p.slot) {
                if !awards.personal.is_empty() {
                    stats.push_str(&format!(
                        "\n🏅 Personal best · {}",
                        awards.personal.join(" · ")
                    ));
                }
                if !awards.hero.is_empty() {
                    stats.push_str(&format!("\n⭐ Hero best · {}", awards.hero.join(" · ")));
                }
                if awards.streak > 0 {
                    stats.push_str(&format!("\n🔥 {} wins in a row", awards.streak));
                }
            }
            recap = recap.field(
                format!(
                    "{} — {}",
                    safe_embed_text(name, 48),
                    safe_embed_text(&p.hero.name, 40)
                ),
                stats,
                false,
            );
        }
    }
    let mut footer = format!("Match {}", detail.match_id);
    if session.last_id == detail.match_id && session.end != 0 {
        footer.push_str(&format!(" · Session {}", session.record()));
    }
    let recap = recap.footer(serenity::all::CreateEmbedFooter::new(footer));
    Post {
        content,
        embeds: vec![recap],
        components: panels::buttons(&detail.uuid, web_url),
    }
}

fn scoreboard(detail: &ApiMatchDetail, friends: &Friends) -> Vec<CreateEmbed> {
    let top_damage = detail
        .players
        .iter()
        .map(|player| player.hero_damage)
        .max()
        .unwrap_or_default();
    let our_team = detail
        .players
        .iter()
        .find(|p| friend_name(p, friends).is_some())
        .map(|p| p.team);
    let mut teams = vec![0, 1];
    if our_team == Some(1) {
        teams.reverse();
    }
    teams
        .into_iter()
        .filter_map(|team| {
            let players = detail
                .players
                .iter()
                .filter(|player| player.team == team)
                .collect::<Vec<_>>();
            if players.is_empty() {
                return None;
            }
            let index = usize::try_from(team).unwrap_or_default().min(1);
            let mut title = TEAM_NAMES[index].to_string();
            let badge = if index == 0 { "🟠" } else { "🔵" };
            if team == detail.winning_team {
                title = format!("{badge} {title} · Victory 🏆");
            } else {
                title = format!("{badge} {title}");
            }
            let mut embed = CreateEmbed::new().title(title).colour(TEAM_COLOURS[index]);
            for player in players {
                let hero = safe_embed_text(&player.hero.name, 80);
                let player_name =
                    friend_name(player, friends).map(|name| safe_embed_text(name, 48));
                let field_name = player_name
                    .map(|name| format!("{hero} · {name}"))
                    .unwrap_or(hero);
                let shots = player.aim.shots_hit + player.aim.shots_missed;
                let aim = if shots > 0 {
                    format!("{:.0}%", accuracy(player) * 100.0)
                } else {
                    "—".to_string()
                };
                let damage = format_thousands(player.hero_damage);
                let damage = if player.hero_damage == top_damage && top_damage > 0 {
                    format!("💥 Top damage · **{damage}**")
                } else {
                    format!("Damage · **{damage}**")
                };
                let value = format!(
                    "K/D/A · **{} / {} / {}**\n{damage} · Accuracy · **{aim}**",
                    player.kills, player.deaths, player.assists
                );
                embed = embed.field(field_name, value, true);
            }
            Some(embed)
        })
        .collect()
}

/// 47104 -> "47.1k".
fn format_thousands(value: u32) -> String {
    if value >= 1000 {
        format!("{:.1}k", f64::from(value) / 1000.0)
    } else {
        value.to_string()
    }
}

fn command_definitions() -> Vec<CreateCommand> {
    let mut commands = vec![
        CreateCommand::new("session").description("Show the group's current record and streak"),
        CreateCommand::new("link")
            .description("Link your Steam profile or account ID")
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::String,
                    "account",
                    "Steam profile URL or account ID",
                )
                .required(true),
            ),
        CreateCommand::new("last")
            .description("Show a player's latest match")
            .add_option(
                CreateCommandOption::new(CommandOptionType::String, "player", "Name or account ID")
                    .set_autocomplete(true)
                    .required(false),
            ),
        CreateCommand::new("match")
            .description("Show a match summary")
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::String,
                    "identifier",
                    "Public UUID or match ID",
                )
                .required(true),
            ),
        CreateCommand::new("stats")
            .description("Show player statistics")
            .add_option(
                CreateCommandOption::new(CommandOptionType::String, "player", "Name or account ID")
                    .set_autocomplete(true)
                    .required(false),
            )
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::Integer,
                    "last",
                    "Only the last N processed matches",
                )
                .min_int_value(1)
                .max_int_value(u64::from(MAX_STATS_MATCHES))
                .required(false),
            ),
        CreateCommand::new("leaderboard")
            .description("Rank linked players")
            .add_option(
                CreateCommandOption::new(CommandOptionType::String, "stat", "Statistic to rank")
                    .add_string_choice("KDR", "kdr")
                    .add_string_choice("Accuracy", "accuracy")
                    .add_string_choice("Damage per minute", "damage_per_minute")
                    .required(true),
            )
            .add_option(
                CreateCommandOption::new(CommandOptionType::String, "period", "Match window")
                    .add_string_choice("All matches", "all")
                    .add_string_choice("Last 10", "last_10")
                    .add_string_choice("Last 20", "last_20")
                    .add_string_choice("Last 50", "last_50")
                    .required(false),
            ),
    ];
    commands.extend(tracking::commands());
    commands.extend(performance::commands());
    commands
}

fn string_option(options: &[ResolvedOption<'_>], name: &str) -> Option<String> {
    options.iter().find_map(|option| {
        if option.name != name {
            return None;
        }
        match option.value {
            ResolvedValue::String(value) => Some(value.to_string()),
            _ => None,
        }
    })
}

fn integer_option(options: &[ResolvedOption<'_>], name: &str) -> Option<i64> {
    options.iter().find_map(|option| {
        if option.name != name {
            return None;
        }
        match option.value {
            ResolvedValue::Integer(value) => Some(value),
            _ => None,
        }
    })
}

fn stat_value(stat: &str, player: &ApiPlayerAverage) -> f64 {
    match stat {
        "accuracy" => player.accuracy,
        "damage_per_minute" => player.damage_per_minute,
        _ => player.kdr,
    }
}

fn stat_label(stat: &str) -> &str {
    match stat {
        "accuracy" => "Accuracy",
        "damage_per_minute" => "Damage per minute",
        _ => "KDR",
    }
}

fn period_label(period: &str) -> &str {
    match period {
        "last_10" => "last 10",
        "last_20" => "last 20",
        "last_50" => "last 50",
        _ => "all",
    }
}

fn format_stat(stat: &str, value: f64) -> String {
    match stat {
        "accuracy" => format!("{:.1}%", value * 100.0),
        "damage_per_minute" => format!("{value:.0}"),
        _ => format!("{value:.2}"),
    }
}

fn accuracy(player: &ApiDetailPlayer) -> f64 {
    let shots = player.aim.shots_hit + player.aim.shots_missed;
    if shots == 0 {
        0.0
    } else {
        f64::from(player.aim.shots_hit) / f64::from(shots)
    }
}

fn display_name(name: &str) -> &str {
    if name.is_empty() { "Player" } else { name }
}

fn format_duration(seconds: u32) -> String {
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

fn parse_account_id(input: &str) -> Option<u32> {
    let input = input.trim();
    if let Ok(account_id) = input.parse::<u32>() {
        return (account_id > 0).then_some(account_id);
    }
    let profile_id = input
        .split('/')
        .rfind(|part| !part.is_empty())?
        .split(['?', '#'])
        .next()?;
    let steam64 = profile_id.parse::<u64>().ok()?;
    if steam64 > STEAM64_BASE {
        let account_id = steam64 - STEAM64_BASE;
        return u32::try_from(account_id).ok().filter(|id| *id > 0);
    }
    None
}

fn identifier_segment(value: &str) -> String {
    value
        .bytes()
        .flat_map(|byte| {
            if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                vec![byte as char]
            } else {
                format!("%{byte:02X}").chars().collect()
            }
        })
        .collect()
}

fn player_path(path: &str, last_matches: Option<u32>) -> String {
    match last_matches {
        Some(last_matches) => format!("{path}?last={last_matches}"),
        None => path.to_string(),
    }
}

fn empty_state() -> StateFile {
    StateFile {
        processed_matches: None,
        session: Session::default(),
        recaps: recaps::Recaps::default(),
        version: 1,
        initialized: false,
        last_start_time: 0,
        last_match_id: 0,
        links: BTreeMap::new(),
        live_posted: Vec::new(),
        live_friends: BTreeMap::new(),
        live_messages: BTreeMap::new(),
        live_phases: BTreeMap::new(),
        live_unfilled: BTreeSet::new(),
        health_subscribers: BTreeMap::new(),
        live_retry_after: BTreeMap::new(),
    }
}

fn required_env(name: &str) -> Result<String, std::io::Error> {
    env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| invalid_setting(&format!("{name} is required")))
}

fn parse_id(name: &str, value: &str) -> Result<serenity::all::ChannelId, std::io::Error> {
    value
        .parse::<u64>()
        .map(serenity::all::ChannelId::new)
        .map_err(|_| invalid_setting(&format!("{name} must be an unsigned Discord ID")))
}

fn parse_guild_id(name: &str, value: &str) -> Result<GuildId, std::io::Error> {
    value
        .parse::<u64>()
        .map(GuildId::new)
        .map_err(|_| invalid_setting(&format!("{name} must be an unsigned Discord ID")))
}

fn invalid_setting(message: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, message)
}

fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detail_player(team: i32, hero: &str, damage: u32) -> ApiDetailPlayer {
        ApiDetailPlayer {
            timeline: scorecard::Timeline::default(),
            impact: Impact { score: 0.0 },
            slot: 1,
            assigned_lane: None,
            souls: 10000,
            healing: 0,
            build: vec![],
            team,
            member: None,
            hero: ApiHero {
                name: hero.into(),
                icon: None,
            },
            kills: 8,
            deaths: 2,
            assists: 9,
            hero_damage: damage,
            aim: ApiAim {
                hero_hits: 20,
                hero_crits: 2,
                shots_hit: 30,
                shots_missed: 70,
            },
        }
    }

    pub(super) fn sample_match() -> ApiMatchDetail {
        ApiMatchDetail {
            replay: replay_insights::Replay::default(),
            start_time: 1000,
            uuid: "abc".into(),
            match_id: 7,
            duration_s: 1910,
            mode: "6v6".into(),
            winning_team: 0,
            players: vec![
                detail_player(0, "Haze", 30_000),
                detail_player(1, "Vyper", 47_104),
                detail_player(1, "Bebop", 12_000),
            ],
        }
    }

    #[test]
    fn late_results_survive_restart_without_replaying_old_posts_or_rewinding_cursor() {
        let event = |id| ApiMatchEvent {
            uuid: format!("match-{id}"),
            match_id: id,
            start_time: id as u32 * 100,
        };
        let mut state = empty_state();
        state.initialized = true;
        state.last_start_time = 300;
        state.last_match_id = 3;
        state.seed_processed(&[event(1), event(3), event(4)], 0);
        let seen = state.processed_matches.as_ref().unwrap();
        assert!(seen.contains_key(&3));
        assert!(!seen.contains_key(&4));
        assert!(!seen.contains_key(&2));
        state.remember_processed(&event(4), 150);
        state.remember_processed(&event(2), 150);
        let restored: StateFile =
            serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
        assert_eq!((restored.last_start_time, restored.last_match_id), (400, 4));
        assert_eq!(
            restored.processed_matches.unwrap(),
            BTreeMap::from([(2, 200), (3, 300), (4, 400)])
        );
    }

    #[test]
    fn session_tracks_streaks_and_skips_ambiguous_results() {
        let mut detail = sample_match();
        let friends = [("Haze".into(), "friend".into())];
        let first = Session::default().with_match(&detail, &friends);
        assert_eq!(first.with_match(&detail, &friends).wins, 1);
        detail.match_id += 1;
        detail.start_time = first.end as u32 + 300;
        let second = first.with_match(&detail, &friends);
        assert!(second.record().contains("2-win streak"));
        detail.match_id += 1;
        detail.winning_team = 1;
        let third = second.with_match(&detail, &friends);
        assert_eq!((third.wins, third.losses, third.streak), (2, 1, -1));
        detail.match_id += 1;
        detail.start_time = third.end as u32 + 7200;
        let reset = third.with_match(&detail, &friends);
        assert_eq!((reset.wins, reset.losses), (0, 1));
        assert_eq!(third.with_match(&detail, &[]).last_id, third.last_id);
        detail.players[1].member = Some(ApiMember {
            name: "opponent".into(),
        });
        assert_eq!(group_win(&detail, &friends), None);
    }

    #[test]
    fn public_recap_focuses_on_friends_and_private_scoreboard_shows_both_teams() {
        let mut detail = sample_match();
        detail.players[0].impact.score = 1.8;
        let friends = [("Vyper".to_string(), "hobnobs".to_string())];

        let records = BySlot::from([(
            detail.players[0].slot,
            crate::read_api::records::Awards {
                personal: vec!["47100 damage".into()],
                hero: vec!["8 kills".into()],
                streak: 5,
            },
        )]);
        let post = match_post(
            &detail,
            &[5],
            &friends,
            "http://rake/",
            Session::default(),
            &records,
        );

        assert_eq!(post.content, "❌ **Defeat** · 31:50 · **6v6**\n👥 <@5>");
        let rows = serde_json::to_value(&post.components).unwrap();
        assert_eq!(rows[0]["components"][3]["url"], "http://rake/m/abc");
        assert_eq!(rows[0]["components"][0]["custom_id"], "match:card:abc");
        let more = &rows[1]["components"][0];
        assert_eq!(more["custom_id"], "match:more:abc");
        let options = more["options"].as_array().unwrap();
        for key in [
            "scoreboard",
            "builds",
            "lanes",
            "teams",
            "aim",
            "awards",
            "rematches",
            "previous",
            "next",
        ] {
            assert!(options.iter().any(|o| o["value"] == key));
        }
        let recap = serde_json::to_value(&post.embeds).unwrap();
        assert_eq!(recap[0]["fields"][0]["name"], "hobnobs — Vyper");
        let stats = recap[0]["fields"][0]["value"].as_str().unwrap();
        assert!(stats.contains("Personal best · 47100 damage"));
        assert!(stats.contains("Hero best · 8 kills"));
        assert!(stats.contains("5 wins in a row"));
        assert!(
            recap[0]["description"]
                .as_str()
                .unwrap()
                .contains("MVP · **Haze**")
        );
        assert!(!recap.to_string().contains("Bebop"));
        assert_eq!(recap[0]["footer"]["text"], "Match 7");
        let embeds = serde_json::to_value(scoreboard(&detail, &friends)).unwrap();
        assert_eq!(embeds[0]["title"], "🔵 Archmother");
        assert_eq!(embeds[1]["title"], "🟠 Hidden King · Victory 🏆");
        let ours = &embeds[0]["fields"][0];
        assert_eq!(ours["name"], "Vyper · hobnobs");
        assert!(
            ours["value"]
                .as_str()
                .unwrap()
                .contains("Top damage · **47.1k**")
        );
        assert!(ours["value"].as_str().unwrap().contains("8 / 2 / 9"));
        assert!(
            embeds[1]["fields"][0]["value"]
                .as_str()
                .unwrap()
                .contains("Accuracy · **30%**")
        );
    }

    /// Prints the summary post for a saved `/api/matches/{id}` response.
    #[test]
    #[ignore = "needs SINGULARITY_PREVIEW_MATCH pointing at a match JSON file"]
    fn summary_preview() {
        let path = env::var("SINGULARITY_PREVIEW_MATCH").unwrap();
        let detail: ApiMatchDetail = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let hero = detail.players[0].hero.name.clone();
        let post = match_post(
            &detail,
            &[1],
            &[(hero, "friend".into())],
            "http://192.168.1.110",
            Session::default(),
            &BySlot::new(),
        );
        let message = serde_json::json!({"content": post.content, "embeds": post.embeds});
        println!("{message}");
    }

    #[test]
    fn lifecycle_separates_long_games_from_delayed_results() {
        let mut report = ApiLiveMatch {
            salts_stored: false,
            match_id: 7,
            started_at: Some(100),
            ended_at: None,
            account_ids: vec![],
        };
        assert_eq!(MatchPhase::after_play(&report, 200), None);
        assert_eq!(
            MatchPhase::after_play(&report, 3000),
            Some(MatchPhase::Unscouted)
        );
        report.ended_at = Some(3100);
        assert_eq!(
            MatchPhase::after_play(&report, 3399),
            Some(MatchPhase::Waiting)
        );
        assert_eq!(
            MatchPhase::after_play(&report, 3400),
            Some(MatchPhase::Delayed)
        );
        report.ended_at = Some(150);
        assert_eq!(MatchPhase::after_play(&report, 3400), None);
    }

    #[test]
    fn short_lobbies_count_as_cancelled() {
        let report = |ended_at| ApiLiveMatch {
            salts_stored: false,
            match_id: 1,
            started_at: Some(1_000),
            ended_at,
            account_ids: Vec::new(),
        };
        assert!(cancelled(&report(Some(1_078))));
        assert!(!cancelled(&report(Some(1_000 + CANCELLED_WITHIN_SECONDS))));
        assert!(!cancelled(&report(None)));
    }

    #[test]
    fn watch_feed_routes_only_the_requested_lobby_once_both_teams_are_visible() {
        let (sender, mut receiver) = oneshot::channel();
        let mut waiters = HashMap::from([(
            7,
            FeedWaiter {
                accounts: vec![123],
                sender,
            },
        )]);
        let mut active: ActiveMatch = serde_json::from_str(
            r#"{"match_id":8,"players":[{"account_id":123,"team":0},{"account_id":456,"team":1}]}"#,
        )
        .unwrap();
        assert!(!deliver_lobby(&mut waiters, &active));
        active.match_id = 7;
        let opponent = active.players.pop().unwrap();
        assert!(!deliver_lobby(&mut waiters, &active));
        active.players.push(opponent);
        assert!(deliver_lobby(&mut waiters, &active));
        assert_eq!(receiver.try_recv().unwrap().match_id, 7);
        assert!(!deliver_lobby(&mut waiters, &active));
    }

    #[test]
    fn broadcast_retry_delay_honours_retry_after_and_rate_limit() {
        assert_eq!(
            broadcast_retry_delay(Some(Duration::from_secs(120))),
            BROADCAST_RETRY_DELAY
        );
        assert_eq!(
            broadcast_retry_delay(Some(Duration::from_secs(900))),
            Duration::from_secs(900)
        );
    }

    #[test]
    fn old_bot_state_defaults_live_retry_times() {
        let state: StateFile = serde_json::from_value(serde_json::json!({
            "version": 1,
            "initialized": true,
            "last_start_time": 0,
            "last_match_id": 0
        }))
        .expect("older bot state remains readable");

        assert!(state.live_retry_after.is_empty());
    }

    #[test]
    fn match_found_names_each_linked_player_once() {
        let report = ApiLiveMatch {
            salts_stored: false,
            match_id: 42,
            started_at: Some(1),
            ended_at: None,
            account_ids: vec![1, 2, 3],
        };
        let linked = HashMap::from([(1, 10), (3, 30)]);
        assert_eq!(
            match_found_text(&report, &linked),
            "🔎 **Match found**\nMatch `42` · Reported by <@10>, <@30> · scouting the lobby"
        );
    }

    #[test]
    fn parses_numeric_and_steam64_profile_ids() {
        assert_eq!(parse_account_id("12345"), Some(12345));
        assert_eq!(
            parse_account_id("https://steamcommunity.com/profiles/76561197960265728"),
            None
        );
        assert_eq!(
            parse_account_id("https://steamcommunity.com/profiles/76561197960265729"),
            Some(1)
        );
    }

    #[test]
    fn percent_encodes_api_path_segments() {
        assert_eq!(identifier_segment("The Friend/One"), "The%20Friend%2FOne");
    }

    #[test]
    fn computes_leaderboard_values() {
        let player = ApiPlayerAverage {
            name: String::new(),
            kdr: 2.0,
            kda: 3.0,
            accuracy: 0.5,
            crit_rate: 0.1,
            win_rate: 1.0,
            damage_per_minute: 1234.0,
            heroes: Vec::new(),
            recent: Vec::new(),
        };
        assert_eq!(stat_value("kdr", &player), 2.0);
        assert_eq!(stat_value("accuracy", &player), 0.5);
        assert_eq!(stat_value("damage_per_minute", &player), 1234.0);
    }
}
