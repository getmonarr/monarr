# Try one TV series with qBittorrent

[Documentation](README.md) · [Client setup](QBITTORRENT_INTEGRATION.md) · [Independent movie trial](#check-an-independent-movie-profile)

Monarr can find releases, rank them, track missing episodes and import completed files. qBittorrent downloads and seeds the chosen release. This trial uses an existing qBittorrent Web UI, an authorized Torznab provider and an isolated filesystem layout. Sonarr can stay offline. Use a dedicated category with no other manager watching it.

| Stage | What it does | Stop here if… |
| --- | --- | --- |
| [Connection check](#check-the-connection) | Signs in to the client and reads version information. | You only need to check credentials and paths. |
| [Source check](#check-the-category-and-provider) | Reads the category, save path, client preferences and provider capabilities. | You want read-only validation. Neither check submits a torrent. |
| [Manual trial](#try-one-series-manually) | Saves one series and submits the release you choose. | The import, episode mapping or seeding source cannot be verified. |
| [Scheduler preview](#preview-scheduled-downloads) | Compares candidate releases and quality decisions. | You want to keep automatic submissions disabled. |

Start with `read_only = true`, `allowed_write_categories = []` and TV automation disabled. The [isolated trial](arr-rebuild/evidence/execution-2026-12-12.md#standalone-tv-with-qbittorrent) used synthetic episodes and two disposable qBittorrent 5.0.4 profiles. Repeat the checks in your own environment before any handoff.

## Review an existing library offline

Skip this step for a new library. If you already have detached JSON, check it against an isolated copy of your files. Use absolute paths inside that copy. These commands run in memory and leave the configured Monarr database untouched.

```sh
monarr review-video --kind sonarr --root /pilot/tv --snapshot /pilot/tv.json
monarr review-video --kind radarr --root /pilot/movies --snapshot /pilot/movies.json
```

Use one JSON object per library. Its `series` or `movie` array supplies unique positive IDs, titles and paths. Include `episode` and `episodefile` arrays for TV. A film marked `hasFile` needs its `movieFile` object. The [fixture examples](../scripts/verify_catalog_snapshot.py) show how profiles, file IDs and local paths fit together. Keep credentials out of the snapshot. Check the reported file and title counts against your copy. Resolve mismatches before continuing.

The separate `monarr import-arr --kind sonarr --snapshot /pilot/series.json` command previews a flat JSON **array** of catalog rows. Only `import-arr --apply` writes those rows into the configured database. The rows start inactive. Neither command transfers live downloads or enables automatic searches.

## Prepare an isolated profile

Use a build with `bt-external`, `media-tv` and, for source checks, `indexers`. The movie variant needs `media-movies`. The [checks](../bin/monarr/src/tv_check.rs) require a client in `external` mode and an exact instance ID.

Use an absolute, private directory with four existing subdirectories named `data`, `downloads`, `staging` and `tv`. Keep the pilot separate from any managed library, existing download roots and watch folders. Put `downloads` and `tv` on the same filesystem to allow hardlinks.

Save this template as `monarr.toml` with mode `0600`. Replace the example paths, user, private token, provider URL and key locally. The loopback addresses assume the services share a host. For remote services, use their verified HTTPS endpoints and map the download prefix to the same files Monarr sees.

```toml
[general]
data_dir = "/path/to/monarr-pilot/data"
db_path = "/path/to/monarr-pilot/data/app.db"
log_level = "info"

[modules]
indexers = true
bt_external = true
usenet = false
media_tv = true
media_movies = false
media_subtitles = false
media_feeds = false
crossseed = false
guardian = false
racer = false
transcode = false
integrity = false
collections = false
policy_sync = false
requests = false
retention = false
notifications = false
live_tv = false
horizon = false
mediaserver = false
plex = false
web = true
mcp = false

[globe]
auto_detect_wan_home = false

[web]
bind_addr = "127.0.0.1:8787"
auth_token = "<set-a-private-random-token>"
auth_bypass_local_lan = false
enable_sonarr_compat = false
enable_radarr_compat = false
enable_torznab_proxy = false
enable_seerr_compat = false
enable_requests_portal = false
enable_mcp_http = false

[web.usenet_compat]
enabled = false

[storage]
download_roots = ["/path/to/monarr-pilot/downloads"]
media_roots = ["/path/to/monarr-pilot/tv"]
staging_dir = "/path/to/monarr-pilot/staging"
import_mode = "hardlink_or_copy"
delete_policy = "safe_hardlink"

[media]
tv_root = "/path/to/monarr-pilot/tv"
tv_download_category = "tv-pilot"
auto_import_on_complete = true
tv_automation_enabled = false
tv_automation_dry_run = true
movie_automation_enabled = false

[clients]
default_backend = "qbittorrent"
sync_interval_secs = 5
auto_reannounce_unregistered = false

[clients.qbittorrent]
id = "pilot-qbit"
mode = "external"
url = "http://127.0.0.1:8080"
username = "<qbit-username>"
# `tv-check --password-stdin` only applies to preflight. For real serving,
# set a securely populated `password` in this private 0600 profile or use
# configured vault resolution (`monarr secrets`).
read_only = true
# Keep empty for read-only inspection; grant ["tv-pilot"] explicitly when ready for a manual grab.
allowed_write_categories = []
tuner_enabled = false

# Add path_mappings only if qBittorrent and Monarr see different prefixes:
# [[clients.qbittorrent.path_mappings]]
# remote_prefix = "/qbit/downloads"
# local_prefix = "/path/to/monarr-pilot/downloads"

[[indexers]]
id = "pilot-torznab"
name = "Pilot Torznab"
kind = "torznab"
url = "https://indexer.example.invalid/api"
api_key = "<set-indexer-api-key>"
```

## Check the connection

```sh
monarr -c /path/to/monarr-pilot/monarr.toml tv-check --instance pilot-qbit --password-stdin
```

Enter the qBittorrent password at the hidden terminal prompt. This invocation reads a single line. It leaves the profile unchanged, never opens SQLite and does not list or change torrents. The daemon will need its own credential in the private profile or through configured secret resolution.

| Result | Meaning |
|---|---|
| `ready_for_inspection_only` | The configured instance, paths and authenticated version checks passed. |
| `read_only` and `tv_category_write_allowed` | Both can be true. The category is an explicit exception. For an inspection-only profile, set `allowed_write_categories = []`. |
| `hardlink_possible` | The configured import mode and filesystems permit a hardlink in principle. Actual permissions still matter. |

## Check the category and provider

For a second read-only check, add `--check-sources` to the same command. Use a real Torznab endpoint in the private profile. This step reads the category and qBittorrent preferences, resolves the expected final download directory through your mappings and checks the advertised capabilities of every enabled Torznab provider. Monarr sends no search or grab and creates no categories. The default connection check skips these extra requests.

Look for `source_checks.category_path_verified` and a positive `source_checks.torznab_tv_capable` count. [qBittorrent's save-path rules](https://github.com/qbittorrent/qBittorrent/blob/release-5.1.4/src/base/bittorrent/sessionimpl.cpp) matter here. With automatic management off and category paths disabled for manual torrents, qBittorrent uses the default folder even when the category has a different folder. A path outside your configured download roots fails the check.

This covers a new download with no explicit save-path or management override. Check incomplete download folders, available space, queue limits and write permissions separately. A provider can advertise search support and still reject an actual query. `write_permitted` describes only the client's category policy. Runtime permissions, safety checks and automation settings still apply.

## Check an independent movie profile

Use a separate private copy of the template with its own data, database, staging, download and movie directories. Keep the TV and movie download categories separate.

| Setting | Movie-only profile |
| --- | --- |
| `modules.media_tv` and `modules.media_movies` | Set TV to false and movies to true. |
| `storage.media_roots` | Provide the new movie directory as the only entry. |
| `media.movie_root` | Replace `tv_root` with this field and the same movie directory. |
| `media.movie_download_category` | Replace `tv_download_category` with this field and use an existing category such as `movies-pilot`. |
| `clients.qbittorrent.allowed_write_categories` | Keep the list empty during inspection. |
| `media.movie_automation_enabled` | Keep this false. |

Run `monarr -c /path/to/monarr-movie-pilot/monarr.toml movie-check --instance pilot-qbit --password-stdin --check-sources`. Look for `source_checks.torznab_movie_capable`. A TV-only provider fails this check. The movie check also works without `--check-sources`. Neither check starts an importer or changes a torrent.

## Try one series manually

**This stage writes to the pilot database and can submit a real download.** Return to the TV profile. Confirm that the dedicated `tv-pilot` category saves into the pilot download directory and no other manager watches it. Store the client password privately for the daemon. The preflight prompt does not persist credentials.

To permit submissions only to this category, change `allowed_write_categories` to `["tv-pilot"]` under `[clients.qbittorrent]` and keep `read_only = true`. Leave `tv_automation_enabled = false`. Repeat the connection and source checks. Expect `tv_category_write_allowed: true`. Return the list to `[]` and restart the pilot when you want to withdraw this permission.

Run `monarr -c /path/to/monarr-pilot/monarr.toml check`, then `monarr -c /path/to/monarr-pilot/monarr.toml serve`. Keep the bind address on loopback. Use a local API client with `Authorization: Bearer <private web token>` and JSON bodies under `http://127.0.0.1:8787/api/v1`.

| Request | Fields or check |
|---|---|
| `POST /library` | Set `kind` to `tv`, supply `title`, `year`, `monitored` set to true, the pilot `root_path` and a `quality_profile` such as `hd-bluray-web`. Save the returned `id`. |
| `POST /library/{id}/nodes` | For each episode supply a unique `id`, `title`, `node_kind` set to `episode`, `index_number` for the season, `secondary_index` for the episode, `monitored` set to true and an RFC 3339 `air_or_release_at`. |
| `POST /library/{id}/interactive-search` | Set `user_invoked` to true, `include_youtube` to false and select a `season` or `node_id`. Review the approved results, episode targets and rejections. |
| `POST /library/{id}/grab` | This submits the torrent. Copy the selected result’s `candidate` and `policy_revision`, copy `target_node_ids` into `node_ids` and set `instance_id` to `pilot-qbit`. If the policy changed, repeat the search. |
| `GET /transfers` | Match both the selected instance and torrent hash. If the reply to a grab was lost, check ownership before considering another submission. |
| `GET /library/{id}/provenance` | Check each expected node is `available`. Match its `file_bindings` entry by `catalog_node_id` and `info_hash` to the active `media_file_id` in `files`. Verify the library file plays and the seeding source still exists. |

## Preview scheduled downloads

For a series with a missing episode, send `POST /tv/rss-sync?dry_run=true` with an empty JSON object. Compare `would_grab` against interactive search. Check the episode targets, quality, score and policy revision. Resolve any differences before allowing automatic submissions.

For a separate backlog preview, use `POST /api/v1/wanted/missing/search` or `POST /api/v1/wanted/cutoff/search` with `{"kind":"tv","limit":1,"preview_only":true}`. Omit `expected_selection_revision` during preview. The [API handler](../crates/monarr-web/src/handlers_media.rs) requires that field only for live requests, using the exact `selection_revision` returned by the preview. A changed selection returns HTTP 409. Review again before considering a live request. The earlier isolated trial did not cover this workflow.

To limit the scheduler to one series, stop the pilot and edit the existing `[media]` section. Set `tv_torrent_instance = "pilot-qbit"` and `tv_canary_item_ids = ["<returned series id>"]`. Substitute the exact ID from the pilot catalog. An empty list lets the scheduler consider every monitored series. Set `tv_automation_enabled = true`, keep `tv_automation_dry_run = true`, then check the configuration and restart. While testing schedules, you can withdraw the manual submission exception by returning `allowed_write_categories` to `[]`. Automatic grabs need both a writable category and `tv_automation_dry_run = false`. Review each change separately.

The [scheduled rehearsal](arr-rebuild/evidence/execution-2026-12-12.md#scheduled-tv-and-recovery) covered a lost reply, an occupied destination and duplicate hashes on two downloaders. Without a clear owner Monarr can hold the job across restarts. Check both clients before resubmitting. A [second run with sealed credentials](arr-rebuild/evidence/execution-2026-12-12.md#scheduled-tv-with-credentials-in-the-vault) recovered both episodes on two isolated qBittorrent 5.0.4 profiles. It used no external TV manager.

To end the trial, stop the pilot daemon. Preserve its database, downloads and library together until you have checked ownership. Existing torrents can keep seeding. The [TV rehearsal](../scripts/first_library_tv.py) and [shared harness](../scripts/verify_first_library.py) show the exact requests and restart checks used in the disposable environment.
