# Comparing Monarr and FFmpeg

[Documentation](README.md) · [Media support](NATIVE_MEDIA.md) · [Reproduce the comparison](#reproduce-the-comparison) · [Metric definitions](#what-the-numbers-mean)

[The Rust example](../crates/monarr-probe/examples/media_benchmark.rs) measures how long the same small media jobs take, how much memory they use and whether the outputs play correctly. It generates test pictures and sound locally. It takes no library paths, credentials or provider URLs. The comparison tool requires the `reference-tools` feature. The daemon does not run this benchmark.

## Measured on 28 December 2026

**FFmpeg encoded H.264 faster and preserved more picture detail.** For 1080p the Rust worker used 5.80 CPU seconds compared with 2.04 for FFmpeg. Rust used less peak memory for encoding and more for decoding. Both remuxers preserved the compressed audio and video byte for byte. Rust finished the short copy and surround audio jobs sooner in these runs.

**For deployment decisions**, test the operation you expect to use. Changing containers preserves the original codecs and usually costs much less than encoding new pictures. A server used for browser conversion needs a representative encode test. A server used mainly for imports may spend more time copying tracks. The [playback guide](NATIVE_PLAYBACK.md#delivery-choices) explains which path a session can take.

These are medians of three runs of two-second clips. Within each cell **Rust is first and FFmpeg is second**. Wall time includes waits for the operating system. Other compiler jobs were active on this machine. For the 1080p encode, elapsed time ranged from 13.13 to 20.59 seconds for Rust and 2.78 to 8.40 for FFmpeg. CPU time varied much less. The timer reports CPU in hundredths of a second, so it cannot resolve the fastest copy operations.

| Job | CPU seconds | Wall seconds | Peak MiB | Output bytes |
| --- | ---: | ---: | ---: | ---: |
| 360p Decode | 0.17 / 0.07 | 0.448 / 0.175 | 19.6 / 26.5 | — |
| 360p Remux | &lt;0.01 / 0.02 | 0.064 / 0.345 | 3.8 / 18.8 | 248,051 / 247,050 |
| AC-3 to AAC | 0.05 / 0.12 | 0.228 / 0.429 | 5.6 / 20.8 | 13,355 / 45,798 |
| E-AC-3 to AAC | 0.06 / 0.12 | 0.168 / 0.498 | 5.7 / 20.9 | 13,400 / 45,658 |
| 360p Encode H.264 | 0.77 / 0.27 | 2.060 / 0.513 | 28.2 / 48.9 | 172,636 / 184,747 |
| 1080p Decode | 1.01 / 0.41 | 2.787 / 1.518 | 116.2 / 50.0 | — |
| 1080p Remux | &lt;0.01 / 0.03 | 0.034 / 0.210 | 4.2 / 25.2 | 1,658,387 / 1,657,314 |
| 1080p Encode H.264 | 5.80 / 2.04 | 20.279 / 5.392 | 174.4 / 230.4 | 857,128 / 1,071,218 |

### Quality and timing

* Both video encoders returned all 48 frames and preserved the compressed audio hash. At 360p, average PSNR was 39.62 / 42.96 dB. At 1080p it was 40.90 / 43.89 dB. Higher means closer to the decoded source. The Rust 1080p file was about 20% smaller. The quality setting of 23 and preset name do not establish equal quality or bitrate across encoders.
* Both audio conversions kept centre-channel level within 0.01 dB of the floating-point stereo reference. The raw AAC signal alignment was −256 / +1,024 samples, or −5,333 / +21,333 microseconds at 48 kHz. Rust applies the 256-sample Matroska codec delay before encoding. FFmpeg’s raw AAC includes encoder priming. These offsets are measured against raw reference PCM. They are separate from accumulated clock drift. The synthetic signal contains long quiet passages and the two encoders used different actual bitrates. The file sizes do not predict music or movie compression.
* The two-hour MP4 used a 1,000,000 Hz movie clock with a duration of exactly 7,200,000,000 ticks. All 482,707 audio and video packets retained their source sizes, presentation times, decode times and durations. This exercises the 64-bit duration fields needed beyond 71 minutes at that precision.
* A two-hour offline MP4-to-MKV copy preserved both stream hashes. Comparing all 482,707 packet timestamps yielded maximum errors of 0.3334 microseconds for video and 0.4989 for audio. The MKV retains the 1,024-sample AAC priming packet with a codec delay of 23,219,955 nanoseconds. Its container duration includes that startup packet. This is a fixed offset. The HLS version trims that packet at the start.
* A separate [two-hour playback check](NATIVE_PLAYBACK.md#timing-over-a-full-movie) compared timestamps in 2,432 fragments. The largest cumulative HLS playlist error was one third of a microsecond. The 90 kHz transport stream stayed within half a tick. The check did not wait for real-time playback.

### Environment and raw measurements

Apple M3 Max, 48 GB RAM, arm64 macOS 26.6.2, Rust 1.99.1, release profile with optimization level 2 and LTO disabled, FFmpeg 7.1 arm64, software encoders, one requested thread. No GPU or network media was involved. The first run used the optimized library and the same example driver compiled directly with rustc. The subsequent runs used Cargo’s release example. Validation fields matched across all three runs. This measures a short workload on a busy development machine. It cannot certify sustained real-time playback or performance on another host.

[Run 1, FFmpeg first](benchmarks/media-1080p-first.json) · [Run 2, Rust first](benchmarks/media-1080p-run2.json) · [Run 3, FFmpeg first](benchmarks/media-1080p-run3.json). The [initial 360p check](benchmarks/media-360p-first.json) used the earlier dedicated MP4-to-MKV copy path and did not record CPU time. It is excluded from all medians above.

## Reproduce the comparison

Use a quiet machine with macOS `/usr/bin/time` or GNU `/usr/bin/time` on Linux. Supply a local FFmpeg binary with the `lavfi` source filters, libx264, AAC, AC-3 and E-AC-3 encoders and decoders, and the PSNR and streamhash filters or muxers. Run from the repository root.

```sh
CARGO_PROFILE_RELEASE_LTO=false CARGO_PROFILE_RELEASE_OPT_LEVEL=2 cargo build --locked --release -p monarr-probe --features reference-tools --example media_benchmark
target/release/examples/media_benchmark --ffmpeg /absolute/path/to/ffmpeg --1080p --reference-first > run-1.json
target/release/examples/media_benchmark --ffmpeg /absolute/path/to/ffmpeg --1080p > run-2.json
target/release/examples/media_benchmark --ffmpeg /absolute/path/to/ffmpeg --1080p --reference-first > run-3.json
```

Omit `--1080p` for a 360p-only run. Use `--reference-first` to run FFmpeg before Rust for each row. This can take considerably longer on a small CPU. Audio-only rows run once since they decode the same number of audio samples at either resolution. Each invocation uses a fresh temporary directory and removes generated files on exit. Progress goes to standard error. Standard output contains a JSON report only if all requested jobs finish and pass their output checks.

## What the numbers mean

For transcription speed and word errors, see the [separate speech benchmark](SPEECH_BENCHMARK.md).

Each input is two seconds of generated movement at 24 frames per second. The regular case uses a 640 × 360 picture. The larger one uses 1920 × 1080. The video fixtures contain H.264 and 48 kHz stereo AAC. The audio fixtures use 5.1 AC-3 or E-AC-3 with a swept signal in the centre channel. A downmix that loses dialogue cannot pass by producing silent stereo.

| Job | Work measured | Check outside the timer |
| --- | --- | --- |
| Decode | Read every video and audio packet through the decoder | Both processes must finish. The Rust worker checks 48 video frames and at least 95,000 audio samples. The FFmpeg progress report must reach frame 48. |
| Copy | Change the container from MP4 to MKV | Compare SHA-256 hashes of each compressed media stream with the original. File hashes differ because the containers differ. |
| AC-3 and E-AC-3 | Convert to 48 kHz stereo AAC-LC with a target of 192 kb/s, written as ADTS | Decode both outputs, check duration and compare the signal to the independently decoded stereo reference. |
| H.264 | Encode H.264 with quality 23 and the veryfast preset, copy audio and write an MP4 with its index at the front | Check 48 output pictures against the decoded source with PSNR. Verify that copied audio has the original stream hash. |

Each measured job runs in a fresh process. Monarr invokes the same example binary in worker mode. FFmpeg uses software codecs and one thread for decoding, filtering and encoding. The benchmark sets `RAYON_NUM_THREADS=1`. Its JSON includes argument lists for both implementations. Fixture preparation, reference decoding for quality checks, comparisons and compilation are outside the timing. A job that cannot finish or fails validation exits with an error.

* `cpu_s` adds the child process’s user and system CPU time. Both are sampled to a hundredth of a second.
* `wall_s` includes process startup, codec work, normal file I/O and process exit. `realtime_x` is two seconds divided by wall time. A value above one means the job processed the clip faster than playback.
* `peak_rss_bytes` is the maximum resident size of the measured child. GNU time reports KiB and macOS reports bytes. The harness converts both to bytes.
* `output_bytes` is the size of the resulting media file. Decode discards its output, so its value is zero.
* `psnr_db` compares the encoded video with the decoded input. The quality setting and preset names express similar goals across encoders. They do not guarantee matched output size or picture quality.
* `delay_samples`, `delay_us` and `delay_ms` describe the shift that best aligns the decoded test signal with the reference. Positive means later. The search covers ±2,048 samples. Raw AAC can include encoder priming because ADTS lacks the timeline edits available in MP4.
* `correlation`, `snr_db` and `level_change_db` compare the aligned mean of the two channels. The correlation is insensitive to gain. Read the level change alongside it. The signal-to-noise figure includes differences in downmix gain.

These are short workload measurements. Startup can dominate quick tasks. The file cache is warm, each case runs once per invocation, and the JSON records the run order. Report the machine, tool versions, build settings and competing load alongside any results. For a sustained capacity decision, repeat on the deployment hardware and use representative authorized files separately.
