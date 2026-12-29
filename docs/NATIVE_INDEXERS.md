# Connect an RSS or Atom release feed

[Documentation](README.md) · [TV source checks](TV_WITH_QBITTORRENT.md#check-the-category-and-provider) · [Diagnose an indexer](MCP_AND_API_AGENT_GUIDE.md#investigate-without-sending-a-provider-request)

Monarr can read an authorized RSS or Atom release feed directly in Rust. A separate Prowlarr instance, browser or FlareSolverr service is optional. Use the provider's published feed URL. A web search page cannot supply a feed.

| What the provider offers | Set `kind` to | Search scope |
| --- | --- | --- |
| Recent torrent releases in RSS or Atom | `torrent_rss` | Monarr filters the entries currently in the feed. |
| Torznab or Newznab API | `torznab` or `newznab` | The provider searches its own catalog. |
| Nyaa RSS search | `nyaa` | The source handles the query. |

Enable `indexers` in `[modules]`. Append a new entry with a unique ID in `monarr.toml`. Replace the example URL before starting Monarr.

```toml
[[indexers]]
id = "public-releases"
name = "Public releases"
kind = "torrent_rss"
url = "https://downloads.example.org/releases/recent.xml"
enabled = true
flaresolverr_enabled = false
```

After restarting, search for a distinctive word in a current release title and check the source name. If there are no results, verify that the entry is still in the published feed and check for a source error. A successful feed read cannot recover an entry the publisher removed. Keep required proxy and credential settings for sources that use them.

## Direct downloads

Monarr prefers a typed BitTorrent enclosure over cover art or a page link. It resolves relative download paths against the feed’s origin and directory without copying the feed query or fragment. A link’s own query is retained. Network-path aliases, URL userinfo and relative page-only links are skipped. Explicit absolute links and magnets continue through their existing routes. A foreign download origin receives no provider credentials.

Existing request limits, download validation and private tracker restrictions still apply. The feed reader does not solve challenges. An explicitly configured FlareSolverr or Byparr endpoint remains subject to each indexer’s opt-in and exclusions.

## Local verification

```sh
cargo test --locked -p monarr-indexers --lib rss::tests::torrent_rss_
```

The loopback fixture publishes a relative torrent and a cover image. It checks the chosen URL, file length and download response, and rejects inherited feed credentials. The Atom case covers typed links, a separate CDN, a magnet and refused aliases. The checks use no live tracker credentials.
