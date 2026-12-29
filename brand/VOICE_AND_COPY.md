# Writing about Monarr

[Brand kit](README.md) · [Visual guidelines](BRAND_GUIDELINES.md) · [Documentation](../docs/README.md)

**Your media, on your server.**

Monarr is a self-hosted Rust application for managing a media library. Lead with the task a person can complete. Explain a technical detail when it helps them choose a setting, understand a result or recover from a problem.

## Names and terminology

| Use | Where it belongs |
| --- | --- |
| **Monarr** | Product name in headings, prose and accessible labels |
| `monarr` | Executable name, shell commands and Cargo package |
| **MONARR** | Lettering in the supplied wordmark |
| `getmonarr` | GitHub organization, including [getmonarr/monarr](https://github.com/getmonarr/monarr) |
| [getmonarr.com](https://getmonarr.com) | Public website |
| **Model Context Protocol (MCP)** | Spell it out on first use in a general introduction. Use **MCP** after that. |

Keep product names such as qBittorrent, Transmission and Plex in their original case. Copy screen labels exactly and put them in **bold**. Format commands, paths, feature names and configuration keys as `code`.

## Copy for common placements

### Directory listing

> Monarr is a self-hosted Rust application for managing a media library. Browse the films and shows you own, follow new episodes and choose which downloads to automate.

### Website or release introduction

> Start with a folder of films or TV shows. Monarr lets you preview the titles it finds and browse them without connecting a downloader. When you want to follow a series, choose a client and a quality profile. You can pick each release yourself or let Monarr monitor new episodes.

### Technical overview

> Monarr gives the web app, command line and Model Context Protocol tools access to a shared SQLite catalog. You can connect qBittorrent or Transmission, match completed downloads to library titles and review which files still have sharing obligations. The full build includes a media server for browser playback. A smaller NAS build supports installations that use Plex. Local MCP starts read-only, and HTTP access requires separate configuration.

Link readers to [installation](../README.md#start-here), [build profiles](../docs/BUILD_PROFILES.md) or [MCP access](../docs/MCP_AND_API_AGENT_GUIDE.md) according to the next decision they need to make.

## Write for the task

| Reader | What they need to know | Example |
| --- | --- | --- |
| Someone with existing files | Where to start and which choices turn on downloads | “Choose **Import folders** to review paths and title counts. Leave **Allow automatic downloads for new titles** off to browse only.” |
| A server administrator | Where files live and how to verify the setup | “Keep downloads and media on the same filesystem for hard links. Check that Monarr can read the path reported by the client.” |
| Someone managing shared files | What a change affects and whether it can be undone | “Moving a file to recovery keeps it on disk. Review the remaining copies before deleting it permanently.” |
| A person connecting an agent | Which operations the connection permits | “Start with `monarr mcp` and check `tools/list`. Leave `read_only = true` while you test the connection.” |
| A contributor | What changed and how to reproduce it | “Run `cargo run --locked -p xtask -- website` and check the staged build in `deploy/website/dist/`.” |

## Describe changes and failures

- **Instructions** should give the starting screen or working directory, the action and an observable result. Place any warning about irreversible changes before the action.
- **Confirmation prompts** should identify the files, accounts or queues affected. Name the action on the button. Distinguish moving a file to recovery from deleting it permanently.
- **Errors** should explain what failed, what remains unchanged when known and what to check next. For example, “Monarr couldn’t read the download folder. Check the mount and the service account’s permissions, then try the scan again.”
- **Release notes** should name the affected installation or build, explain any migration step and link to a verification or recovery procedure. Preserve the version and date of historical results.
- **Captions** should say what a graphic teaches. For the [workflow diagram](svg/monarr-architecture-diagram.svg), “Existing folders enter at import. New requests go through search and a download client first.”

## Check a claim before publishing

| Claim | What to verify |
| --- | --- |
| A capability is available | Compare the [build profile](../docs/BUILD_PROFILES.md), [runtime settings](../monarr.example.toml) and the user's permissions. Mark previews and experimental paths explicitly. |
| A service can be replaced | Check the specific workflow, client and remaining limits in the [phase results](../docs/arr-rebuild/README.md). An integration alone establishes no replacement claim. |
| A format plays locally | Check the [playback guide](../docs/NATIVE_PLAYBACK.md) for codec and device requirements. Mention when FFmpeg is still needed. |
| A process is faster or uses less memory | Give the build, machine, input and unit. Link to the [media](../docs/MEDIA_BENCHMARK.md) or [speech](../docs/SPEECH_BENCHMARK.md) measurements. |
| A safeguard prevents a change | Name the condition and the action it blocks. Link to the [operator guide](../docs/OPERATIONS.md) or the [security policy](../SECURITY.md). |

Keep changing counts and version numbers in the relevant reference guide. Use fictional titles and sanitized paths in examples. Review screenshots for tokens, usernames, server names and private tracker details before sharing them.
