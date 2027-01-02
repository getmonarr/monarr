# Monarr scripts and checks

[Contributor guide](../CONTRIBUTING.md) · [Documentation](../docs/README.md) · [MediaCenter release guide](release/README.md)

Run these commands from the **repository root**. Start with the local checks. The PR verifier, release tools and mail routing script can contact external systems or change a deployment.

## Choose a check

| Goal | Command | Result |
| --- | --- | --- |
| Verify the [Mycelium M0 baseline](../docs/operations/mycelium-m0.md) | `python3 -B scripts/verify_mycelium_m0.py` | Runs the synthetic smoke suite and emits a redacted JSON summary. Use `--suite extended` for the slower recovery and service checks. |
| Preview checks for changed files | `cargo run --locked -p xtask -- verify crates/monarr-clients/src/lib.rs` | Prints a JSON command list for the paths you supply. Replace the example with your own paths. |
| Run those checks | `cargo run --locked -p xtask -- verify --run crates/monarr-clients/src/lib.rs` | Runs the selected checks with Cargo offline. Fetch dependencies first. |
| Check docs and packaging | `cargo run --locked -p xtask -- docs-parity` | Prints `DOCS_PARITY_OK` on success. Review example commands and links separately. |
| Check the public website | `cargo run --locked -p xtask -- website` | Validates headers, module choices and brand assets, then stages `deploy/website/dist/` locally. |
| Measure the embedded UI | `cargo run --locked -p xtask -- bundle` | Reports gzip sizes and checks lazy loading, CSP, site and brand consistency. |
| Exercise recovery paths | `cargo run --locked -p xtask -- chaos --run` | Requires each selected failure and recovery scenario to pass. |
| Verify migration coverage | `cargo run --locked -p xtask -- coverage` | Checks the [workflow and API inventory](../docs/arr-rebuild/README.md). |

[CI](../.github/workflows/ci.yml), [xtask](../bin/xtask/src/verify.rs), the [Dockerfile](../Dockerfile) and the [PR verifier](monarr_pr_verifier.py) call scripts by path. Update their references together if you move a script.

## Build the UI and map assets

- [build_ui_wasm.sh](build_ui_wasm.sh) builds Monarr, Globe and Swarm with `wasm-bindgen` and Binaryen. It caches its compiled `monarr_js` and `monarr_css` helper binaries under `$WASM_TARGET_DIR/helper-bin/` keyed by `rustc --version` and source SHA-256, splits Operations and Settings into on-demand modules, checks JavaScript and WebAssembly when Node is available, then validates the staged bundle. Docker’s UI stage uses `--skip-xtask-bundle` because the builder checks the result separately.
- [monarr_css.rs](monarr_css.rs), [monarr_js.rs](monarr_js.rs) and [monarr_wasm.rs](monarr_wasm.rs) handle minification, split dependencies and packaging. See [UI setup and gzip limits](../CONTRIBUTING.md#ui-and-site-checks) and the [Chromium smoke test](../tests/browser/csp-smoke.mjs).
- [build_fiber_atlas.py](build_fiber_atlas.py) reads the committed `world_land.bin` mask, writes `world_fiber.bin` and verifies the resulting routes offline. Compare the [three map file digests](../THIRD_PARTY_NOTICES.md#verify-the-committed-files) after an intentional update.

## Run focused tests

```bash
cargo test --locked -p xtask docs_parity::
python3 -B -m unittest discover -s scripts -p 'test_*.py'
python3 -B -m unittest scripts/release/test_*.py
```

The [Rust parity check](../bin/xtask/src/docs_parity.rs) compares the CSP, toolchain and Docker entrypoint with the repository. It also checks notices, Unraid XML, changelog wording, Binaryen references and script permissions. The older [Python entry point](ci/check_docs_parity.py) forwards to Rust for existing installations.

### Media and archives

For video conversion and playback, see the [media benchmark](../docs/MEDIA_BENCHMARK.md) and [native media checks](../docs/NATIVE_MEDIA.md). [verify_native_archive_pair.sh](verify_native_archive_pair.sh) exercises daemon and worker containers with an exact image digest and a private synthetic fixture archive. It requires a local Docker daemon.

### Find a fixture by workflow

Check each script’s header and arguments before running it. Use temporary profiles and synthetic inputs for integration tests. Some harnesses require a host binary, a reference service or browser dependencies.

| Workflow | Starting points |
| --- | --- |
| Setup and automation | [First use](verify_first_use_ui.cjs), [automation](verify_automation_ui.cjs), [workflows](verify_workflows_ui.mjs), [activity](verify_activity_ui.cjs) |
| Catalog and discovery | [Catalog snapshot](verify_catalog_snapshot.py), [catalog races](verify_catalog_races.cjs), [library pages](verify_library_pages_ui.cjs), [suggestions](verify_suggestions_ui.py), [requests](verify_request_session.py) |
| Indexers and transfers | [Indexer scope](verify_indexer_scope.py), [native provider](verify_native_provider.py), [queue consumers](verify_queue_consumers.py), [torrent handoff](verify_torrent_handoff.py), [interrupted transfers](verify_transfer_interruption.py) |
| Playback and clients | [Feed playback](verify_feed_playback.py), [live TV](verify_tv_ui.py), [on demand](verify_vod_ui.cjs), [Jellyfin](verify_jellyfin_server.py), [Emby](verify_emby_server.py), [Plex tests](test_verified_plex.py) |
| Books, music and captions | [Audiobooks](verify_audiobook_delivery.py), [readers](verify_reader_delivery.py), [music import](verify_music_import.py), [subtitle sync](verify_subtitle_sync.py), [recovery report tests](test_report_subtitle_recovery.py) |
| Policy and recovery | [MCP agent](verify_mcp_agent.py), [restricted clients](verify_restricted_clients.py), [visibility](verify_restricted_visibility.py), [Swarm](verify_swarm_ui.cjs), [globe](verify_globe.py), [replacement snapshots](test_verify_replacement_snapshots.py) |
| Operational helpers | [qBittorrent tests](test_verified_qbit.py), [backfill tests](test_verified_backfill.py), [legacy episode tests](test_verify_legacy_episodes.py), [legacy group tests](test_verify_legacy_groups.py) |

### Migration and first-library rehearsals

The [migration records](../docs/arr-rebuild/README.md) explain which fixtures support each claim. Use the [coverage audit](arr_coverage.py), [backup replay](verify_arr_backup.py) and `verify_legacy_*.py` scripts to investigate an earlier migration. The [first-library driver](verify_first_library.py) uses the `first_library_*.py` modules. [Installation rehearsals](verify_installation_rehearsal.py), [observed installations](verify_observed_installation.py) and [candidate comparisons](verify_cutover_candidate.py) have separate inputs.

## Automation and releases

**Production activation of the merged Swarm build remains on hold.** Follow the [MediaCenter release guide](release/README.md) for reviewed versions, checks and recovery. The [operations guide](../docs/OPERATIONS.md) covers other installations.

| Tool | Scope and effect |
| --- | --- |
| [build.sh](release/build.sh) | Builds a static musl binary from a clean tree and writes a manifest, asset digests and checksums. |
| [stage-image.sh](release/stage-image.sh) | Prepares a single-layer base or stages a two-layer candidate locally or over SSH. |
| [verify-idle.sh](release/verify-idle.sh) | Checks the selected module profile, Plex file handles and active Monarr work without changing the deployment. |
| [activate.sh](release/activate.sh) | Replaces a running container after verifying configuration, mounts, idle state, exclusive database access and backups. Can restore the previous version and matching key. |
| [monarr_pr_verifier.py](monarr_pr_verifier.py) | Pull-based macOS PR verifier. Automatic deployment defaults off and expects the 26-service profile. See its [unit tests](test_monarr_pr_verifier.py) and [launchd example](com.monarr.pr-verifier.plist.example). |
| [monarr_nightly_chaos.sh](monarr_nightly_chaos.sh) | Runs workspace and qBittorrent checks in a disposable worktree and writes private JSONL logs. `--local` tests committed HEAD without fetching. See the [launchd example](com.monarr.nightly-chaos.plist.example). |
| [provision_mail_route.sh](provision_mail_route.sh) | Changes Cloudflare Email Routing for project addresses. This is an administrative tool. |
