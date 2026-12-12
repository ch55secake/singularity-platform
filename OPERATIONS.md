# Operations

## Environment

| Variable | Default | Purpose |
|---|---|---|
| `SINGULARITY_BIND` | `0.0.0.0:8080` | Listen address |
| `SINGULARITY_INGEST_TOKEN` | unset | Bearer token |
| `SINGULARITY_CREDENTIALS_PATH` | `data/collectors.json` | Hashed collector credentials |
| `SINGULARITY_SPOOL_PATH` | `data/salts.jsonl` | Durable input spool |
| `SINGULARITY_COLLECTOR_MAX_BATCH_SIZE` | `1000` | Maximum records per collector request |
| `SINGULARITY_COLLECTOR_RATE_LIMIT` | `60` | Requests per collector window |
| `SINGULARITY_COLLECTOR_RATE_WINDOW_SECONDS` | `60` | Rate-limit window |
| `SINGULARITY_METADATA_SPOOL_PATH` | `SINGULARITY_SPOOL_PATH` | Worker spool override |
| `SINGULARITY_METADATA_STATE_PATH` | `data/metadata-state.json` | Metadata job state |
| `SINGULARITY_METADATA_OUTPUT_DIR` | `data/metadata` | Decompressed metadata handoff files |
| `SINGULARITY_METADATA_PARSE_STATE_PATH` | `data/metadata-parse-state.json` | Parser idempotency state |
| `SINGULARITY_METADATA_BASE_URL` | `http://replay{cluster}.valve.net/1422450` | Metadata URL base |
| `SINGULARITY_METADATA_TIMEOUT_SECONDS` | `30` | Per-download timeout |
| `SINGULARITY_METADATA_RETRY_BASE_SECONDS` | `30` | Initial retry delay |
| `SINGULARITY_METADATA_RETRY_MAX_SECONDS` | `3600` | Maximum retry delay |
| `SINGULARITY_REPLAY_SPOOL_PATH` | `SINGULARITY_SPOOL_PATH` | Replay worker spool override |
| `SINGULARITY_REPLAY_STATE_PATH` | `data/replay-state.json` | Replay job state |
| `SINGULARITY_REPLAY_OUTPUT_DIR` | `data/replays` | Temporary decompressed demos |
| `SINGULARITY_REPLAY_BASE_URL` | `http://replay{cluster}.valve.net/1422450` | Replay URL base |
| `SINGULARITY_REPLAY_TIMEOUT_SECONDS` | `60` | Per-download and ClickHouse timeout |
| `SINGULARITY_REPLAY_RETRY_BASE_SECONDS` | `30` | Initial retry delay |
| `SINGULARITY_REPLAY_RETRY_MAX_SECONDS` | `3600` | Maximum retry delay |
| `SINGULARITY_REPLAY_MAX_COMPRESSED_BYTES` | `536870912` | Download size limit |
| `SINGULARITY_REPLAY_MAX_DECOMPRESSED_BYTES` | `2147483648` | Expanded demo size limit |
| `SINGULARITY_REPLAY_MAX_DISK_BYTES` | `34359738368` | Replay spool disk reservation |
| `SINGULARITY_REPLAY_DEBUG_RETENTION_SECONDS` | `0` | Raw demo retention after parse |
| `SINGULARITY_CLICKHOUSE_URL` | unset | ClickHouse HTTP endpoint for parser |
| `SINGULARITY_CLICKHOUSE_DATABASE` | `singularity` | ClickHouse database |
| `SINGULARITY_CLICKHOUSE_USER` | unset | ClickHouse user |
| `SINGULARITY_CLICKHOUSE_PASSWORD` | unset | ClickHouse password |
| `SINGULARITY_READ_TOKEN` | unset | Optional bearer token for read endpoints |
| `SINGULARITY_READ_TIMEOUT_SECONDS` | `10` | Read-side ClickHouse timeout |
| `SINGULARITY_MEMBER_NAMES_JSON` | unset | Optional JSON object mapping account IDs to friend names |
| `SINGULARITY_ASSETS_BASE_URL` | `https://api.deadlock-api.com/v1/assets` | Public asset API base |
| `SINGULARITY_ASSETS_STATE_PATH` | `data/assets-state.json` | Asset snapshot state |
| `SINGULARITY_ASSETS_TIMEOUT_SECONDS` | `30` | Asset request timeout |
| `SINGULARITY_DISCORD_TOKEN` | unset | Discord bot token |
| `SINGULARITY_DISCORD_CHANNEL_ID` | unset | Channel for processed-match posts |
| `SINGULARITY_DISCORD_GUILD_ID` | unset | Optional guild-scoped command registration |
| `SINGULARITY_DISCORD_API_URL` | `http://127.0.0.1:8080/api` | Read API base URL |
| `SINGULARITY_DISCORD_READ_TOKEN` | `SINGULARITY_READ_TOKEN` | Optional read API bearer token |
| `SINGULARITY_DISCORD_WEB_URL` | `http://127.0.0.1` | Public web URL used in match links |
| `SINGULARITY_DISCORD_POLL_SECONDS` | `60` | New-match polling interval |
| `SINGULARITY_DISCORD_STATE_PATH` | `data/discord-state.json` | Cursor and private account links |
| `SINGULARITY_DISCORD_TIMEOUT_SECONDS` | `15` | Read API request timeout |
| `RUST_LOG` | `singularity_platform=info` | Logging filter |

## Collector credentials

Provision credentials offline on the platform host:

```bash
SINGULARITY_CREDENTIALS_PATH=data/collectors.json \
  cargo run -- credentials create collector-name
SINGULARITY_CREDENTIALS_PATH=data/collectors.json \
  cargo run -- credentials rotate collector-name
SINGULARITY_CREDENTIALS_PATH=data/collectors.json \
  cargo run -- credentials revoke collector-name
SINGULARITY_CREDENTIALS_PATH=data/collectors.json \
  cargo run -- credentials list
```

The create and rotate commands print the new bearer token once. Store it in
the collector's private configuration and do not put it in source control.
Credential changes are written atomically, but the running platform reads the
file at startup; restart the service after creating, rotating, or revoking a
credential. The legacy `SINGULARITY_INGEST_TOKEN` remains available during
migration and is attributed as `legacy-global-token`.

## Metadata worker

Run one restart-safe metadata pass after ingestion, from a cron or deployment
worker:

```bash
singularity-platform metadata-worker
```

The worker reads `SINGULARITY_METADATA_SPOOL_PATH` or
`SINGULARITY_SPOOL_PATH`, downloads each eligible metadata file, accepts the
known zstd payload despite its `.bz2` suffix, and falls back to bzip2 when the
magic bytes indicate bzip2. Decompressed handoff files are written atomically
under `SINGULARITY_METADATA_OUTPUT_DIR`. The state file records
`metadata_pending`/`metadata_processed`, attempts, retry time, and a bounded
error code without storing the URL or salt. Failed downloads use exponential
backoff, including 404 and 5xx responses.

After a successful download, apply `schema/002_matches.sql` and
`schema/005_match_events.sql`, then run the parser against the ClickHouse HTTP
endpoint:

```bash
SINGULARITY_CLICKHOUSE_URL=http://127.0.0.1:8123 \
  singularity-platform metadata-parser
```

The parser writes match, player, item-timeline, and player-stat rows as JSONEachRow and
records processed job digests in `SINGULARITY_METADATA_PARSE_STATE_PATH`.
Timeline rows include the aim, kill-type, damage, mitigation, healing, power,
and health counters used by the derived views. `player_stat_averages` selects
the last snapshot for each player in each match before averaging across
matches. ReplacingMergeTree tables and the parser state make repeated parsing
idempotent.

## Replay worker

Apply `schema/004_replays.sql`, `schema/007_replay_resources.sql`, and
`schema/008_replay_reparse_requests.sql`, then run one restart-safe replay pass
after metadata ingestion. Apply `schema/009_replay_detail_retention.sql` to
expire dense player paths, damage samples, and replay positions after 30 days;
sparse resource events remain available for old match overlays:

```bash
SINGULARITY_CLICKHOUSE_URL=http://127.0.0.1:8123 \
  singularity-platform replay-worker
```

The worker selects records with a `replay_salt`, downloads the replay from the
Valve CDN, accepts zstd payloads despite the `.dem.bz2` suffix, and parses
player-pawn positions with the pinned Haste revision. State transitions are
`replay_pending`, `replay_downloaded`, `replay_parsed`, and `replay_failed`;
failures retain a bounded error code and exponential retry time without storing
salts or URLs. Parser-rejected raw demos are deleted after at most three attempts;
the salt spool remains the source for later forced reparses.
`replay_resources` stores replay-timed active/inactive transitions for neutral
troopers and Sinner’s Sacrifice machines; the match detail API exposes these
events so map markers follow the replay clock. Older matches without parsed
replay data return an empty resource list.
An authenticated `POST /api/matches/{uuid}/resources/reparse` queues a targeted
reparse when the UI finds no resource events. The replay worker resolves the
match’s replay salt from the existing spool and records request status in
`replay_reparse_requests`; duplicate requests are rate-limited for one hour.
Rows use deterministic model-version keys and ReplacingMergeTree, so a
download or ClickHouse retry does not create a second logical match. Raw demos
are deleted after successful parsing by default. Set
`SINGULARITY_REPLAY_DEBUG_RETENTION_SECONDS` only when a bounded debug window is
needed; expired retained files are removed on the next worker pass.

Damage matrix samples are written to `match_damage`; query
`match_damage_player_reconciliation` to compare the normalized stat-type-0
totals against each player's final `player_damage` value. The raw matrix value
is retained because the protobuf encodes damage in doubled fixed-point units.

Death events are written to `match_deaths` with nullable position fields for
older or incomplete metadata. Use `match_deaths_with_players` for hero/team
labels and `match_death_count_reconciliation` to verify that recorded deaths
match the scoreboard.

Player paths are written to `match_player_positions` as world coordinates. A
sample match with 32 minutes, 12 players, and one-second samples produces
approximately 23,040 rows; ClickHouse's compact numeric schema keeps this at
well below a megabyte in the local smoke estimate before replication. To check
alignment, compare a death's `game_time_s` with the matching victim path
sample; the sample metadata's nearest point is within a few world units of
`death_pos`.

Destroyed objectives and mid-boss claims are written to `match_objectives` with
their source objective IDs, owning/claiming teams, and game times. Apply
`schema/006_objectives.sql` before starting the metadata parser or read API.
The parser's one-time state upgrade reparses retained `.pb` files to backfill
these events, without changing the stable public match IDs.

Apply `schema/003_assets.sql` after `schema/002_matches.sql` so
`match_player_items_with_assets` can resolve timeline IDs from the hero/item
snapshots. The view uses the asset payload's `type` field to distinguish
ability upgrades from shop upgrades.

## Read API

The platform serves the browser contract at both `/matches` and `/api/matches`
(and the corresponding sessions, player, positions, and deaths paths). The
`/api/` aliases are used by the web application's same-origin reverse proxy:

```text
GET /api/matches
GET /api/sessions
GET /api/events/matches?after_start_time=...&after_match_id=...
GET /api/matches/{uuid}
GET /api/matches/{uuid}/positions
GET /api/matches/{uuid}/deaths
GET /api/players/{account_id}
GET /api/players/by-name/{name}
GET /api/players/{account_id}?last=N
```

Read access is LAN-only by deployment policy and has no authentication by
default. Set `SINGULARITY_READ_TOKEN` to require a separate `Authorization:
Bearer ...` token without affecting collector credentials. The API returns
`503` when ClickHouse is unavailable; `/health` remains independent of it.

Friend names are resolved from the optional startup configuration, for example:

```bash
SINGULARITY_MEMBER_NAMES_JSON='{"12345678":"oscar"}' \
  singularity-platform
```

Steam account IDs are used only for this server-side lookup and are not
included in browser JSON responses. The one exception is `GET /live` (below),
which is deliberately outside `/api` so the web app's proxy never serves it. Hero, item, ability, and map names and
images come from the versioned asset tables.

## Discord bot

Run the Discord bot as a separate long-lived process after the read API is
available:

```bash
SINGULARITY_DISCORD_TOKEN='keep-this-out-of-source-control' \
SINGULARITY_DISCORD_CHANNEL_ID='123456789012345678' \
SINGULARITY_DISCORD_GUILD_ID='123456789012345678' \
SINGULARITY_DISCORD_READ_TOKEN="$SINGULARITY_READ_TOKEN" \
  singularity-platform discord-bot
```

The bot uses the platform read API only; it never connects to ClickHouse. It
polls `/api/events/matches`, emitted by the metadata parser after a complete
ClickHouse write, and stores a private cursor so each group match is posted
once. Apply `schema/005_match_events.sql` before starting it. The first pass
establishes the cursor without replaying old matches. Use guild-scoped
registration during development; omit
`SINGULARITY_DISCORD_GUILD_ID` for global command registration.

Available commands are `/link`, `/last`, `/match`, `/stats`, and
`/leaderboard`. `/link` accepts a numeric account ID or numeric Steam profile
URL and stores the mapping in the mode-600 bot state file. The bot does not
echo account IDs, and `/stats` supports an optional last-match window.

### Live match posts

While a linked player is in a live match, the bot posts both teams to the same
channel, with the linked player's team first: one embed per team in the team's
colour, each holding an aligned table in an `ansi` code block (coloured on
desktop, uncoloured but aligned on mobile). Win rates are green at 55% and up,
red at 45% and below, grey on fewer than 3 games; stack letters have their own
colours. The after-match summary uses the same layout with K/D/A, hero damage
(top damage in yellow) and accuracy. Friends (linked players and the
players whose collectors reported the match) get a short line with their hero.
Everyone else gets their rank, games and win rate on their hero over their whole
history (`/v1/players/hero-stats`), and W-L over their last 20 matches. A
`🔗 stack A` tag marks teammates who were on the same team in at least 2 of
their last 30 games, which in practice means they queue together. For a
collector-reported match the bot posts "Match found" as soon as the report
arrives and fills in the teams from the first available source. Each match is posted once; the last 200 posted
match IDs are kept in the bot state file as `live_posted`.

Live matches come from two places:

- **Collector reports.** The collector follows the game's console log
  (Deadlock launched with `-condebug`) and sends `POST /ingest/live` with the
  match ID when a match starts and ends. The bot polls `GET /live` every 5
  seconds and, for a match that started in the last 40 minutes, reads the
  players from the match's live broadcast with the community API's
  `/v1/matches/demo/live/query`. The broadcast usually appears a few minutes
  into the match. The bot spaces broadcast queries at least 10 minutes apart
  per process, honors the API's `Retry-After` response, and keeps a failed
  "Match found" post pending for another attempt while the match is still live.
- **The watch-tab feed.** The community API's active-match feed mirrors the
  in-game watch tab, which only lists about the top 200 matches being played.
  The bot checks it when a placeholder is posted or resumed, then at the
  configured live polling interval, including during broadcast retries. A
  matching lobby with both teams can fill the existing message independently
  of the broadcast. Ended or expired matches stop waiting for both sources.

The live message changes to **Match finished** on an end report and **Results
delayed** after five minutes without a result. Scouting cards stay visible
until the recap replaces them. The bot saves message IDs and phases across
restarts. If no live message exists or Discord reports it was deleted, the
bot sends a new recap. Editing a message does not send a new notification.

### Replay insights

The Discord **Replay** button opens a private player selector. Jungle income
and death losses use recorded player snapshots. The heatmap groups deaths
into a 5×5 grid. Time at zero health and proximity to objectives use path
samples, not kill or capture credit. Comebacks use complete team snapshots.
Camp clears estimate when the last observed neutral in a 450-unit cluster
disappeared, without assigning the clear to a player. First item purchases
are compared with at least three prior games on that hero in the same mode
and queue. Missing replay data leaves the remaining statistics available.

### Collector match reports

`/compare first:Oscar second:Max` compares recorded games privately. Filter
by `hero` and then `last` (1–100) per player. `/duo` counts shared victories,
shared lane match results, hero pairs with two or more games and win streaks.
Opposing games count neither as playing together nor playing apart. Both
commands accept a configured member name, linked Discord name or Steam ID.

`/hero` ranks favourite picks by games and strongest picks by win rate
with at least five games. Rising and falling picks compare the last five
games to the previous five on each hero. `/hero hero:Vyper` gives overall and last-five
stats. `/form last:10` compares two consecutive windows of 5, 10 or 20
games, optionally on one hero. Both use your linked account unless `player`
is supplied. Results are private.

Discord posts a session recap after two hours without another group game.
The sessions API uses the same gap from the previous game’s end. Recaps
count games with an unambiguous group result, sum time played without breaks,
and compare the win rate with the previous session in percentage points.
Session MVP uses cumulative impact. Kills and souls per minute use each
friend’s own games. Pending recaps persist across restarts. A collector game
started before the cutoff holds the recap for up to four hours from start
without an end, or two hours after a reported end while results are pending.
Recovered games can contribute to an open recap but never reopen a sent one.

Weekly recaps run on Sunday at 20:00 UTC. Games are assigned by finish time
and the first launch includes recorded games from this week and the last.
`/weekly` shows progress privately;
`/weekly period:previous` includes late results without repeating a public
post. Rankings use total impact, with games, kills, economy and record counts.
Empty weeks are skipped. The bot catches up for 24 hours after a restart.

Friend recaps compare kills, assists, hero damage, healing and souls with
earlier processed games in the same game and match mode. A personal best
requires ten prior samples for that stat, a hero best five on that hero.
Ties do not qualify. A personal best replaces a hero best for the same stat.
Win streaks appear at three and every multiple of five. The private
`GET /live/{id}/records` lookup uses match time, including for late results.
If the lookup fails, the normal recap still posts.

Live scouting cards mark returning players with 🔁. Against and With show
the group's record in previously processed games with that player, followed
by the last encounter and their hero then. Only friends in the current lobby
count. Games with multiple friends count once; games with friends on both
teams are excluded. The bot makes one private `POST /live/encounters` per
lobby and skips this extra detail if the lookup fails or exceeds two seconds.

The private Discord tracking commands run only in the configured channel.
`/live` lists recent games with no end report (up to four hours); `/scout`
reuses the latest available cards and links to lobby messages. `/tracking`
shows up to ten non-cancelled reports from the last day. `/recent page:2`
lists the next ten processed results.

`/status` shows the last collector report and successful worker pass times
from `GET /live/status`. The three `.last-*-pass` files live beside the
spool. Times indicate completed passes, not that every job succeeded.

Collectors can send `POST /ingest/heartbeat` with their usual bearer token
and `{"instance":123}` once a minute. Use a random, stable unsigned 32-bit
installation ID, not a Steam ID. Success returns 204. Heartbeats share the
ingest rate limit. The API keeps up to 64 opaque collector labels in memory
for 24 hours. After restart, labels reappear on the next heartbeat. Older
collectors can still report matches but don't provide heartbeat status.

Use `/status alerts:on` to receive private Discord DMs and `/status alerts:off`
to unsubscribe. Allow DMs from the server. Checks run every minute. Alerts
cover five minutes without a previously seen heartbeat (including a closed
collector or sleeping PC), 15 minutes without a worker pass, and three
consecutive failed status requests. Recovery also sends a DM. A bot outage
itself cannot be reported by this monitor.

`/refresh match_id:123` uses `POST /live/123/refresh` outside the web proxy.
This requires a configured read token and an existing, non-cancelled end
report within retention. It shortens per-game backoff in memory without
bypassing the shared cooldown, making a direct Steam request or reprocessing
completed matches.

```text
POST /ingest/live      {"match_id": 117420947, "event": "started", "account_id": 1003816066}
GET  /live?since=<unix seconds>
```

`POST /ingest/live` takes the same collector tokens and rate limit as
`/ingest/salts`; `event` is `started` or `ended`. Reports are appended to
`live.jsonl` next to the salt spool (`SINGULARITY_LIVE_PATH` overrides it) and
kept for a day. `GET /live` needs the read token and returns the reported
matches with their start and end times and reporting account IDs (default: the
last six hours).

When `SINGULARITY_FETCH_SALTS` is enabled, matches become eligible for a
community API lookup (`/v1/matches/{match_id}/salts`) one minute after a
reported end. The worker checks every 30 seconds and skips matches whose
metadata salts the collectors already sent. Without an end report, the worker
waits 105 minutes from the first report to avoid querying games still in progress.
The community API fetches unknown salts from Steam at
10 per 30 minutes per IP, so requests are spaced at least three minutes apart,
back off per match from 3 to 15 minutes and honour `Retry-After`. After four
hours, unresolved matches retry hourly at lower priority until 24 hours after
the first report. The live log preserves lookup cooldowns across restarts.

Discord rechecks the previous 24 hours of processed results. A match that
arrives behind the notification cursor is labelled as recovered and does
not change the current session streak. On upgrade, results already visible
behind the old cursor are treated as seen to avoid duplicate notifications.

| Variable | Default | Purpose |
|---|---|---|
| `SINGULARITY_FETCH_SALTS` | `true` | Set `false` to stop fetching salts for reported matches |
| `SINGULARITY_DEADLOCK_API_URL` | `https://api.deadlock-api.com` | Community API used for salts |
| `SINGULARITY_LIVE_PATH` | `<spool dir>/live.jsonl` | Report log |

| Variable | Default | Purpose |
|---|---|---|
| `SINGULARITY_DISCORD_LIVE_MATCHES` | `true` | Set `false` to turn live posts off |
| `SINGULARITY_DISCORD_LIVE_POLL_SECONDS` | `120` | How often to check for live matches |
| `SINGULARITY_DISCORD_DEADLOCK_API_URL` | `https://api.deadlock-api.com` | Community API used for live data |

`cargo test -- --ignored live_scout_against_community_api --nocapture` builds
a post from a match being played right now.

## Asset lookups

Apply `schema/003_assets.sql`, then refresh the public hero, item, ability, and
map snapshots with:

```bash
SINGULARITY_CLICKHOUSE_URL=http://127.0.0.1:8123 \
  singularity-platform assets-sync
```

The command classifies ability assets from the public items response, stores
the raw public payload for forward compatibility, and skips ClickHouse writes
when the endpoint snapshots have not changed. The map row includes the
minimap URL and `[-radius, radius]` world bounds for position conversion.

## Recovery

The JSONL spool is append-only and synchronized before an ingest request is
acknowledged. On startup, the platform rebuilds its duplicate index from valid
complete records. An incomplete final line is treated as a crash tail and can
be left in place; earlier records remain recoverable.

Stop the platform before copying the spool, preserve the original file, and
replay records through the ingestion endpoint after a restore. Investigate
malformed complete-line warnings before manually repairing a spool.

## Retention

The baseline keeps only salt records. Once replay downloading is added, raw
metadata and demos should be deleted after successful parsing unless explicitly
retained for debugging.

### Website insights

`/api/players/by-name/{name}/games` and `/favourites` accept configured group names only. The first returns game metrics, the second counts distinct matches per item and hero. `/api/matches/{id}/records` returns record labels by slot for a numeric match ID.

`/api/tracking` shows 24 hours of reports, aggregate collector counts and last worker passes. The bot sends the existing scouting result to authenticated `POST /live/{id}/scout` outside the website proxy. Only hero, rank, team, friend flag, stack and game/win counts are cached in memory for live display. The website never starts a broadcast lookup. Restarting the API clears the scouting cache.

### Discord charts and match navigation

Use `/compare` to switch between the last 5, 10, 20 or all matching games. The private chart buttons reference the initiating user's snapshot, valid for 15 minutes or the latest 64 comparisons until restart. `/weekly` and the scheduled Sunday recap include a graphical impact leaderboard. Text results are still available when rendering is busy.

Open `/match` to browse earlier and later results, use **My performance** after `/link`, or check **Rematch history** for past meetings with the opposing team. Historical lookups stop at the selected match's start and use match ID to break ties. All button responses stay private.
