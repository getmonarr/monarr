# Choose a Live TV stream and recording format

[Documentation](README.md) · [Library playback](NATIVE_PLAYBACK.md) · [Media compatibility](NATIVE_MEDIA.md#before-removing-ffmpeg)

Monarr can send one channel to a TV app, a browser or a library recording. For a compatible channel, Rust copies the compressed picture as it changes the packaging. The original sound stays in the recording. A browser that needs stereo AAC gets a separate audio conversion when the channel uses Dolby sound.

## Test one recording

1. Set `live_tv = true` under `[modules]` and review `[arr.live_tv]` in the [example configuration](../monarr.example.toml). Check available space in the recording directory and staging area.
2. Start with `dvr_remux_format = "ts"` for channels with extra soundtracks or changing programs. Choose `"mkv"` or `"mp4"` when a player requires that container and the broadcast fits the [supported formats](#compatibility-and-recovery).
3. Connect an authorized provider in **Live TV → Sources & Clients**. Choose a channel and schedule a short programme in **Guide**. When the recording completes, check the library entry, play the beginning and end, and confirm the expected audio tracks.
4. If publication fails, preserve the staged transport stream. Check free space, destination conflicts and format support before using recovery.

## Choosing a route

| Source and request | What Monarr does |
| --- | --- |
| Direct MPEG-TS or TS-based HLS | The stream hub fetches and aligns packets. The recorder writes the shared stream to staging. |
| Clear HLS with an `EXT-X-MAP` and multiplexed fragmented MP4 segments | Reads the initialization once, then converts each complete segment into TS for the same hub. Accepts separate files or byte ranges in a shared resource. Keeps the original clock and packet counters across segments. |
| DVR output `ts` | Publishes the staged transport without converting containers. This is the most flexible choice for broadcasts with extra tracks or changing programs. |
| DVR output `mp4` or `mkv` | Opens the capture once. The first pass checks the program and clocks. The second writes the requested container directly to private staging, keeping the picture, audio channels, language when available and offset between tracks. |
| Virtual channel from a local MP4 or Matroska file on Unix | Reads the schedule's verified file descriptor, seeks to a nearby sync picture, emits paced TS for HDHomeRun, M3U and Xtream clients, and ends at the slot limit or EOF. Seeking can include up to five seconds of keyframe preroll. |
| Browser playback in `remux` mode | Converts TS from a live hub, virtual channel or on-demand provider into fragmented MP4. A viewer joining a running hub waits for a decodable picture. Browser requests copy AAC or convert AC-3 and E-AC-3 to AAC stereo in Rust. Direct MP4 playback stays on its existing path. |
| Browser playback of a virtual channel in software `transcode` mode on Unix | Decodes a supported indexed local MP4 or Matroska file from the verified descriptor and creates H.264 and stereo AAC fragments. The worker seeks to the schedule offset and prepares roughly 100 milliseconds of pictures per request for more data. |

Session authentication, source restrictions, admission limits and viewer cancellation still apply. HLS initialization and media URLs use the same redirect and network checks as the playlist. Provider headers stay on the original origin. Conversion runs off the asynchronous request executor. Browser and library playback share the fragment and transport writers.

## Timing

Monarr keeps the transport stream's native 90 kHz clock, including 33-bit timestamp rollover. MP4 and browser fragments count audio in exact sample units. Matroska stores microseconds. The recorder rounds each original position once and subtracts neighboring boundaries for durations. Video frames keep their decoding order and use their presentation times for display durations. The final display duration is estimated from the last decode interval because TS has no following timestamp for that picture.

At 44.1 kHz each AAC frame lasts about 23.22 milliseconds. Rounding that length and adding it over and over would move the sound out of sync. Converting the full sample count at each boundary limits the error to half a transport tick or half a microsecond in the respective clocks. This addresses rounding drift. Delays in the original feed, codec priming and the final padded audio frame can still affect the first or last samples.

## Compatibility and recovery

The native reader accepts a clear, single-program 188-byte TS with one H.264 track and one ADTS AAC-LC, AC-3 or independent six-block E-AC-3 track. It expects single-packet program tables, stable configuration, one picture per video PES, complete audio frames, continuous timestamps and intact packet counters. An offline conversion must begin with a usable IDR and parameter sets. Individual PES units are bounded at 8 MiB. Offline conversion has a million-sample budget. MP4 and Matroska playout require compatible tracks with simple timing and sync samples.

The fragmented HLS path needs one fixed initialization section up to 1 MiB and self-contained media segments with a sync picture. Input and generated TS are each bounded at 16 MiB per segment. Encrypted playlists, byte ranges without a fragmented MP4 map, separate renditions and discontinuous fMP4 playlists take the compatibility path. The native path performs no decryption.

For a shared MP4 resource, the [HLS reader](../crates/monarr-livetv/src/proxy/hls_follower.rs) accepts a quoted `BYTERANGE="length@offset"` in `EXT-X-MAP` and an `EXT-X-BYTERANGE` before a media URI. A media range may omit the offset only when the immediately preceding media segment in this playlist was a byte range of the same resolved URI. The next range starts just after that segment. The map and previous playlist polls cannot supply this offset. The reader resolves these positions before selecting the live edge. See [RFC 8216 §4.3.2.2](https://www.rfc-editor.org/rfc/rfc8216.html#section-4.3.2.2).

Each range request asks for uncompressed bytes and follows the usual redirect and origin checks. Monarr requires a single [HTTP 206 response](https://www.rfc-editor.org/rfc/rfc9110.html#section-15.3.7) with matching `Content-Range`, `Content-Length` and body size. An ignored range, missing length, oversized request or incorrect offset stops that source before the affected fragment reaches the hub.

Unsupported conversions, explicit FFmpeg profiles, hardware encoders and video transcoding of network broadcasts still need a configured FFmpeg. Examples include many MPEG-2, HEVC, multi-audio, subtitle-bearing and discontinuous broadcasts. Changing a container cannot make an unsupported codec playable on a device.

A browser startup attempt keeps up to 8 MiB of input plus the last received chunk for at most ten seconds. On incompatibility it feeds the buffered prefix and the existing subscription to the compatibility muxer. After startup, malformed data or a 30-second stall ends the response. Reconnect to tune again.

Interrupted or unsuccessful DVR conversions retain the captured TS for recovery. The recovery action retries publication using the same selection logic. Finished output goes through the library's no-overwrite and database registration checks. Confirm completion before deleting anything from staging.

## Focused verification

On Unix, run the related checks from the workspace root.

```sh
cargo test --locked --offline -p monarr-livetv --lib -- native_transport dvr_interrupted_remux_recovers_once_and_preserves_conflicting_owner
```

The native checks use the repository's tiny gray video and silent audio fixture. Two loopback servers compare separate HLS files with redirected byte ranges in one MP4, verify that provider credentials stay at the original server and reject a server that ignores the requested range. The checks also cover paced TS playout, browser remux and software transcode modes, interrupted recording recovery, both library formats and track and database checks. A synthetic timing check covers every AAC and 24000/1001 fps video boundary over two hours and samples the actual PES writer and parser across rollover. It runs without a two-hour encode. The separate recovery check covers compatibility and conflicting ownership.

Independent checks used short generated H.264 sources with reordered pictures and AAC, AC-3 or E-AC-3. Decoded picture and audio hashes matched the original transport after writing both recording formats. A three-segment fragmented HLS input also produced identical decoded streams after the conversion to TS. Browser Dolby conversions decoded as stereo AAC with unchanged picture hashes. Independent decoding also succeeded for a virtual-channel software transcode starting at zero and another starting two seconds into a video. Live broadcaster and device compatibility can vary.
