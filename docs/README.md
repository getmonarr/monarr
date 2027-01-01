# Monarr documentation

[Set up Monarr](../README.md#start-here) · [Configuration](../monarr.example.toml) · [Release notes](../CHANGELOG.md) · [Security](../SECURITY.md)

**First visit?** Start with [Monarr in plain English](MONARR_IN_PLAIN_ENGLISH.md). For screen names, permissions and the effects of confirmation buttons, use the [screen walkthrough](MONARR_FIRST_USE_REVIEW.md#walk-through-the-screens).

## Find help by symptom

| What you see | What to check first |
| --- | --- |
| The sign-in page opens but you have no token | [Find the correct configuration and token](OPERATIONS.md#1-day-0-bootstrap--credential-custody). Check whether the installation already has an administrator. |
| A scan finds no titles | Compare the [folder layout](../README.md#1-run-monarr-locally) with the paths visible to the service. Review the [import preview](MONARR_IN_PLAIN_ENGLISH.md) before confirming. |
| A search has no usable releases | Check the [provider and category](TV_WITH_QBITTORRENT.md#check-the-category-and-provider). A [direct feed](NATIVE_INDEXERS.md) has a limited history. |
| A transfer finishes but the file is missing | Check the client's download path against [qBittorrent mappings](QBITTORRENT_INTEGRATION.md) or [Transmission routing](TRANSMISSION_INTEGRATION.md). |
| Playback fails or has no sound | Compare the [player's capabilities](NATIVE_PLAYBACK.md) with the file's audio and video tracks. Then [check installed dependencies](OPERATIONS.md#check-your-dependencies). |
| Removing a copy freed less space than expected | Review [hard links and replacement space](REPLACEMENT_SPACE.md). Files in [recovery](DUPLICATE_REVIEW.md) still occupy storage. |

## Manage your library

| Task | Guide |
| --- | --- |
| Test automation on a small sample | [One series and an independent movie profile](TV_WITH_QBITTORRENT.md) |
| Connect clients and sources | [qBittorrent](QBITTORRENT_INTEGRATION.md) · [Transmission](TRANSMISSION_INTEGRATION.md) · [RSS and Atom](NATIVE_INDEXERS.md) · [Experimental Usenet](USENET_AND_RUNTIME_PLAN.md) |
| Inspect, export or convert media | [Native media tools and FFmpeg coverage](NATIVE_MEDIA.md) · [Media benchmark](MEDIA_BENCHMARK.md) |
| Stream or record | [Playback and seeking](NATIVE_PLAYBACK.md) · [Live TV and DVR](NATIVE_DVR.md) |
| Work with captions | [Sync existing subtitles](NATIVE_SUBTITLE_SYNC.md) · [Transcribe speech](NATIVE_SPEECH.md) · [Compare models](SPEECH_BENCHMARK.md) |
| Work with books | [Calibre access and delivery](NATIVE_CALIBRE.md) |
| Review changes to files | [Before you confirm](MONARR_FIRST_USE_REVIEW.md#before-you-confirm) · [Duplicates and recovery](DUPLICATE_REVIEW.md) · [Space for replacements](REPLACEMENT_SPACE.md) |

## Operate and automate a server

- [Operations](OPERATIONS.md) covers credentials, health checks, backups, upgrades and rollback. Read [runtime migration notes](OPERATIONS.md#upgrading-the-runtime) before changing an older installation.
- [Build profiles](BUILD_PROFILES.md) explains which modules each build contains, how to check their status and where to find the code.
- [MCP and API guide](MCP_AND_API_AGENT_GUIDE.md) covers local tools, remote access, permissions and confirmation. [Assistant diagnostics](NATIVE_ASSISTANT.md) describes local diagnosis and optional providers.
- Deployment files include [Compose](../docker-compose.yml), the [native image override](../docker-compose.native.yml), the [isolated Usenet worker](../docker-compose.usenet.yml), [Unraid](../docker/unraid/my-monarr.xml) and systemd units for the [daemon](../deploy/monarr.service), [qBittorrent](../deploy/monarr-qbit@.service) and [edge proxy](../deploy/monarr-edge.service).

## Understand the project

Use the guides above for day-to-day work. Plans describe intended behavior and open questions. A dated check records what happened with the specific build and inputs in that report.

| Topic | References |
| --- | --- |
| Current direction | [Roadmap](ROADMAP.md) · [Implementation plan](IMPLEMENTATION_PLAN.md) · [Phase results and evidence](arr-rebuild/README.md) |
| Architecture | [System design](arr-ecosystem-architecture.md) · [Architecture gaps](ARCHITECTURE_GAP_PLAN.md) · [Rust consolidation](RUST_CONSOLIDATION.md) · [Media engine](MEDIA_ENGINE_PLAN.md) |
| Resilience | [Reliability review](MONARR_RELIABILITY_PLAN.md) · [Maintenance plan](AUTONOMOUS_MAINTENANCE_PLAN.md) |
| Mycelium | [Plain-English status](operations/mycelium-status.md) · [Standalone services](MYCELIUM_LOCAL_SERVICES.md) · [Two-machine qualification](operations/mycelium-qualification.md) · [Automatic membership renewal](operations/mycelium-renewal.md) · [Seed continuity](operations/seed-reader-pins.md) · [Issuer review](operations/mycelium-review.md) · [Reward settlement](operations/mycelium-rewards.md) · [Rescue witnesses](operations/mycelium-witness.md) · [Release handoff](design/monarr-swarm-handoff.md) · [Design plan](design/monarr-swarm-master-plan.md) |
| Shipping changes | [Contributing](../CONTRIBUTING.md) · [Verification scripts](../scripts/README.md) · [Release checks](../scripts/release/README.md) · [Brand assets](../brand/README.md) |
