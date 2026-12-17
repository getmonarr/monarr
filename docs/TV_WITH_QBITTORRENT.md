# Try native TV with qBittorrent

In the native replacement order, Monarr owns TV discovery, release ranking, and backlog/wanted tracking, sends selected torrents to qBittorrent, and imports episodes onto the media filesystem. qBittorrent downloads and seeds them. The only external dependencies for this pilot are your existing qBittorrent Web UI, direct Torznab provider(s), and the media filesystem. No running Sonarr instance is required (`enable_sonarr_compat = false`), and there is no fallback for old queue names—use a fresh, dedicated pilot category.

**Start with the connection check.** It signs in to qBittorrent and reads version information. The optional source check also reads the category, save path and provider capabilities. Keep the isolated pilot read-only by default (`read_only = true`, `allowed_write_categories = []`, `tv_automation_enabled = false`, `tv_automation_dry_run = true`); granting writes to a single category or enabling automation requires separate, explicit configuration changes. This guide covers isolated validation only—no deployment or live switch. The [isolated trial](arr-rebuild/evidence/execution-2026-12-12.md#standalone-tv-with-qbittorrent) used synthetic episodes and two disposable qBittorrent 5.0.4 profiles. Your server and library have not been tested.

## Review an existing library offline

Skip this step for a new library. If you already have detached JSON, check it against an isolated copy of your files. Use absolute paths inside that copy. These commands run in memory and leave the configured Monarr database untouched.

```sh
monarr review-video --kind sonarr --root /pilot/tv --snapshot /pilot/tv.json
monarr review-video --kind radarr --root /pilot/movies --snapshot /pilot/movies.json
```

Use one JSON object per library. Its `series` or `movie` array supplies unique positive IDs, titles and paths. Include `episode` and `episodefile` arrays for TV. A film marked `hasFile` needs its `movieFile` object. The [fixture examples](../scripts/verify_catalog_snapshot.py) show how profiles, file IDs and local paths fit together. Keep credentials out of the snapshot. Check the reported file and title counts against your copy. Resolve mismatches before continuing.

The separate `monarr import-arr --kind sonarr --snapshot /pilot/series.json` command previews a flat JSON **array** of catalog rows. Only `import-arr --apply` writes those rows into the configured database. The rows start inactive. Neither command transfers live downloads or enables automatic searches.

## Prepare an isolated profile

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

Before trying a manual TV grab, verify that the dedicated `tv-pilot` category saves into the pilot download directory and that no other manager watches it.

## Try one series manually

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

In the planned browser flow, optional native preview endpoints—`POST /api/v1/wanted/missing/search` and the wanted cutoff search endpoint—use `expected_selection_revision` to preview missing or cutoff candidates and reject stale selections before submitting a grab. Treat this new native wanted control as pending integration verification; it was not part of the isolated trial below.

To limit the scheduler to one series, stop the pilot and edit the existing `[media]` section. Set `tv_torrent_instance = "pilot-qbit"` and `tv_canary_item_ids = ["<returned series id>"]`. Substitute the exact ID from the pilot catalog. An empty list lets the scheduler consider every monitored series. Set `tv_automation_enabled = true`, keep `tv_automation_dry_run = true`, then check the configuration and restart. Only grant `allowed_write_categories = ["tv-pilot"]` and change the dry-run setting to false as separate explicit steps when you want automatic grabs in the dedicated pilot category.

The [scheduled rehearsal](arr-rebuild/evidence/execution-2026-12-12.md#scheduled-tv-and-recovery) covered a lost reply, an occupied destination and duplicate hashes on two downloaders. Without a clear owner Monarr can hold the job across restarts. Check both clients before resubmitting. A [second run with sealed credentials](arr-rebuild/evidence/execution-2026-12-12.md#scheduled-tv-with-credentials-in-the-vault) recovered both episodes on two isolated qBittorrent 5.0.4 profiles. It used no external TV manager.

To end the trial, stop the pilot daemon. Preserve its database, downloads and library together until you have checked ownership. Existing torrents can keep seeding. The [TV rehearsal](../scripts/first_library_tv.py) and [shared harness](../scripts/verify_first_library.py) show the exact requests and restart checks used in the disposable environment.
