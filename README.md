# Singularity Platform

Private ingestion and processing services for the Singularity Deadlock match
tracker.

## Baseline

The platform provides an authenticated salt-ingestion endpoint, a durable JSONL
spool, metadata processing, and an opt-in replay worker. It never uses Steam
Game Coordinator access or server-side Steam credentials.

Run locally:

```bash
SINGULARITY_INGEST_TOKEN=local-dev-token cargo run
```

For multiple collectors, provision independent credentials instead of sharing
one token:

```bash
SINGULARITY_CREDENTIALS_PATH=data/collectors.json \
  cargo run -- credentials create oscar-desktop
SINGULARITY_CREDENTIALS_PATH=data/collectors.json \
  cargo run -- credentials list
```

The create and rotate commands print a token once. Store it in the collector's
private configuration. Use `credentials rotate <id>` to invalidate the old
token or `credentials revoke <id>` for emergency revocation. Restart the
platform after changing the credential file; the file stores SHA-256 hashes,
never plaintext tokens.

Health check:

```bash
curl http://127.0.0.1:8080/health
```

Submit salts:

```bash
curl -X POST http://127.0.0.1:8080/ingest/salts \
  -H 'Authorization: Bearer local-dev-token' \
  -H 'Content-Type: application/json' \
  -d '[{"match_id":42,"cluster_id":1,"metadata_salt":2}]'
```

Accepted records include the authenticated collector identity in the JSONL
spool. The legacy `SINGULARITY_INGEST_TOKEN` remains accepted during migration
and is recorded as `legacy-global-token`.

Run one metadata download pass with:

```bash
singularity-platform metadata-worker
```

It writes decompressed metadata handoff files and restart-safe job state under
`data/` by default. No Steam login or Steam credentials are used.

After applying `schema/002_matches.sql`, `schema/005_match_events.sql`, and
`schema/006_objectives.sql`, load those files into ClickHouse with:

```bash
SINGULARITY_CLICKHOUSE_URL=http://127.0.0.1:8123 \
  singularity-platform metadata-parser
```

After applying `schema/004_replays.sql`, `schema/007_replay_resources.sql`, and
`schema/008_replay_reparse_requests.sql`, run one replay download and parse pass
with:

```bash
SINGULARITY_CLICKHOUSE_URL=http://127.0.0.1:8123 \
  singularity-platform replay-worker
```

The worker handles replay-salt records, parses Deadlock player-pawn positions
and neutral-camp/Sinner’s Sacrifice presence transitions with the pinned Haste
revision, retries delayed or malformed downloads, and deletes raw demos after a
successful parse unless a bounded debug retention window is configured. Parser-
rejected demos are retried three times, then deleted while the job remains
marked failed. The read API can queue a rate-limited replay reparse for a match
when resource data is missing; the worker resolves the original replay salt
from its spool.

`schema/009_replay_detail_retention.sql` applies 30-day TTLs to dense player
paths, damage samples, and replay positions. Match/player summaries, stat
snapshots, builds, deaths, objectives, and sparse resource events remain as
long-term history.

Refresh public name and image lookups with:

```bash
SINGULARITY_CLICKHOUSE_URL=http://127.0.0.1:8123 \
  singularity-platform assets-sync
```

The read API is available after applying the match and asset schemas:

```bash
curl http://127.0.0.1:8080/api/matches
curl http://127.0.0.1:8080/api/matches/<uuid>
curl http://127.0.0.1:8080/api/matches/<uuid>/lane-stats
curl http://127.0.0.1:8080/api/lane-pairings
curl http://127.0.0.1:8080/api/players/by-name/<member-name>
```

The lane-stats endpoint summarizes each player's latest recorded cumulative
stats at or before 10:00, reports the actual snapshot time, and includes hero
deaths recorded during that window. `souls.net_worth` is held net worth;
`souls.lane_creeps` and the other source fields are the corresponding
match-stat soul-source totals, not a calculation of unspent souls. Missing
snapshot values remain `null`.

The lane-pairings endpoint compares tracked-member duos assigned to the same
lane. It reports whole-match win rate and, when both teams have a complete pair
and 10-minute net-worth snapshots for that assigned lane, the duo's lane lead,
tie, or trail rate and average held-net-worth difference. It also reports
10-minute K/D/A, creep kills, denies, hero damage, hero-combination aggregates,
and up to 100 recent match details per duo. It returns display names only;
account IDs are never exposed. Missing lane comparisons do not count as losses
or zero-soul leads.

Set `SINGULARITY_READ_TOKEN` to protect reads with a separate bearer token.
Use `SINGULARITY_MEMBER_NAMES_JSON` to resolve consenting friends' account IDs
to display names; account IDs are never returned by the browser API.

Run the optional Discord bot separately from the platform HTTP service:

```bash
SINGULARITY_DISCORD_TOKEN=replace-me \
SINGULARITY_DISCORD_CHANNEL_ID=123456789012345678 \
SINGULARITY_DISCORD_GUILD_ID=123456789012345678 \
  singularity-platform discord-bot
```

Configure `SINGULARITY_DISCORD_READ_TOKEN` when the read API is protected. The
bot uses only the read API, posts newly processed group matches once, and
provides `/link`, `/last`, `/match`, `/stats`, and `/leaderboard`. Apply
`schema/005_match_events.sql` so the parser can publish the notification
cursor.

Post-match notifications, `/last`, and `/match` highlight friends and match
leaders, with MVP based on the highest impact score. `/session` shows the
group record and streak, saved across restarts. Only posted results with
friends identified on one side count. Two hours between the end of one game
and the next start resets the session. Looking up matches never counts them.

Private Discord views cover the full scoreboard, builds, lane snapshots,
team stats, awards, and accuracy. Select a player
in Builds to switch purchase histories. Only the Website button requires
access to the configured web address. Buttons on existing interactive posts
continue to work after restarts while match details are retained.

**Scorecard** generates a private PNG with both teams, MVP, friend names,
stats, recent unsold items and the soul lead at complete snapshots. The
text scoreboard remains available. For local bot runs install DejaVu Sans
or Arial; the production image includes the font.

In the configured Discord channel, `/live`, `/scout`, `/tracking`, `/status`,
`/recent [page]` and `/refresh match_id` reply privately. `/scout` reuses
existing cards or links to the lobby. `/refresh` requests a retry for an
ended, tracked game with missing data and respects shared API cooldowns.

See [`SPEC.md`](SPEC.md) for the service contract.
