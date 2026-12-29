# Generate subtitles from local audio

[Documentation](README.md) · [Adjust existing subtitles](NATIVE_SUBTITLE_SYNC.md) · [Speech benchmark](SPEECH_BENCHMARK.md)

Monarr can extract speech, generate subtitles and check the language of a selected YouTube episode on the server. Decoded speech stays local. These jobs do not send recordings to a transcription service.

## Try one short video

1. Run [`helper-check`](OPERATIONS.md#check-your-dependencies) with the same configuration and environment as the server. Confirm that the build includes native speech and remove any [legacy executable override](#migrate-from-whisper-cli).
2. Choose a [multilingual model](#choose-a-speech-model) that fits the worker’s available memory. Mount the model directory, enable subtitles and restart the server. The inventory only checks whether the directory variable is set. Confirm the model appears in the subtitle dialog.
3. [Generate captions](#generate-captions) for one video. Select the spoken language and the correct audio track. Review the SRT at the beginning, across a 30-second boundary and near the end before queuing a season.
4. If you already have the words and only the timing is wrong, [align the existing file](#align-existing-subtitles) without running recognition.

## Choose a speech model

For caption generation, set `media_subtitles = true` under `[modules]` in `monarr.toml`. Set `MONARR_WHISPER_MODELS` in the server environment to the absolute path of a private, read-only model directory. In a container, mount it inside the container and use the internal path. Use trusted multilingual model files. Monarr does not download weights.

The `full` and `nas-mediacenter` builds include `native-speech`. Enable that feature explicitly in smaller builds that need local transcription or YouTube speech verification. The worker runs inside a private instance of the Monarr executable. The native speech build uses a private, version-pinned Rust implementation of the three `aprender-common` helpers used by the speech engine, so it avoids pulling in the C Zstandard library for unused compression support.

| Family | Example multilingual checkpoint | Linux memory estimate |
| --- | --- | --- |
| Tiny | `ggml-tiny.bin` | 1 GiB |
| Base | `base.apr`, `ggml-base.bin` or `ggml-base-q5_1.bin` | 1.5 GiB |
| Small | `small.apr`, `ggml-small.bin` or `ggml-small-q8_0.bin` | 5 GiB |
| Medium | `ggml-medium.bin` | 14 GiB |
| Large v1 or v2 | `ggml-large-v1.bin` or `ggml-large-v2-q5_0.bin` | 24 GiB |
| Large v3 | `ggml-large-v3.bin` or `ggml-large-v3-q5_0.bin` | 24 GiB |
| Large v3 Turbo | `ggml-large-v3-turbo.bin` or `ggml-large-v3-turbo-q5_0.bin` | 14 GiB |

For an unqualified Base or Small selection, a matching APR v2 file takes priority. A damaged preferred file must be repaired or removed. Other models use GGML. Monarr accepts standard `ggml-<family>.bin` names and explicit `-q4_0`, `-q4_1`, `-q5_0`, `-q5_1` or `-q8_0` suffixes before `.bin`. The available model list displays installed variants. The reader checks the named precision against the [GGML file and tensor types](https://github.com/ggml-org/whisper.cpp/blob/master/ggml/include/ggml.h) and expands [quantized blocks](https://github.com/ggml-org/whisper.cpp/blob/master/ggml/src/ggml-quants.c) in memory. Regular F16 and F32 layouts are accepted within per-family size limits. Use F16 or quantized weights for Medium and larger models.

The worker checks model dimensions, vocabulary and tensor names and shapes before inference. Caption generation needs a complete text vocabulary. A Base APR file without text vocabulary can still identify languages. It leaves the original files unchanged. On Linux, Monarr checks available host and container memory against the listed estimate plus 512 MiB of headroom when those limits are reported. Apple Silicon workers check available memory against the expanded model dimensions and working buffers before loading weights, with an additional 512 MiB margin. CPU inference and automatic fallback reserve room for full-size weights, including for compressed checkpoints. Forced Metal can use a smaller allowance for compact GGML checkpoints.

## Choose the processor

Set `MONARR_SPEECH_BACKEND` in the server environment and restart Monarr to change how local caption generation and spoken-language checks run. The default works without configuration.

| Value | Behavior |
| --- | --- |
| `auto` or unset | Use Metal on a compatible Apple Silicon Mac. Use the CPU on other systems. If GPU setup fails or the GPU stops responding, repeat the current unpublished window on the CPU and stay on the CPU for this worker. |
| `cpu` | Keep recognition on the CPU and leave the GPU available for other applications. |
| `metal` | Require an Apple Silicon Mac with a compatible Metal device and enough free memory. Fail if Metal is unavailable. Use this to verify that GPU acceleration actually ran. |

The CPU path uses Rust matrix multiplication on Linux and the system Accelerate framework on macOS. The daemon sets `RAYON_NUM_THREADS=2` and `VECLIB_MAXIMUM_THREADS=1` on its private workers to limit nested parallelism. The static Linux images include no GPU dependency for speech.

On Apple Silicon, the [Metal backend](../bin/monarr/src/speech/gpu.rs) uses wgpu and built-in compute shaders. The processor prepares the sound, and the GPU evaluates the model. The same Rust code chooses words and cue times for both backends. Small arithmetic differences can change the selected text. The first launch can take longer while the driver compiles the shaders.

Metal reuses its buffers across windows. During transcription and independent review, it stores GGML F16 matrices at their original precision. For quantized GGML files it retains the original scale, offset and packed integer values. A block of 32 weights uses 20 bytes for Q4, 24 for Q5 and 36 for Q8, including alignment. The GPU expands each block for calculation in 32-bit floating point. The [format checks](SPEECH_BENCHMARK.md#check-compressed-model-formats) compare the resulting subtitles with CPU output.

The default `auto` mode keeps a local copy for recovery. For those compact formats the worker expands the backup to full CPU weights only if the GPU fails. It releases the GPU first and checks the available memory again. Forced `metal` mode can release the backup after upload. Automatic mode checks for space for CPU inference at launch. Forced Metal checks the storage required by the selected format. The worker allows a 512 MiB reserve when checking available memory. If memory runs low during recovery, the job can fail without publishing a partial subtitle.

## Release performance

Use a release build for speech jobs. A debug build can be much slower. The [comparison with whisper-cli](SPEECH_BENCHMARK.md) uses the same audio, multilingual model and CPU thread budget. It reports elapsed time including startup, CPU time, peak memory, word errors and cue timing. The [end-to-end check](SPEECH_BENCHMARK.md#check-the-caption-workflow) also exercises extraction, queuing and publishing.

On an M3 Max with a two-thread budget, the [30-second Base F16 comparison](benchmarks/speech-final-base.json) gave these median times across eight trials.

| Processor | Monarr | whisper-cli | Monarr / CLI peak memory |
| --- | ---: | ---: | ---: |
| CPU with Accelerate | 0.729 s | 0.825 s | 374.0 / 246.7 MiB |
| Metal | 0.264 s | 0.404 s | 334.5 / 336.3 MiB |

Both processors produced the same normalized words as the CLI, with ten errors in 68 reference words. These numbers include loading the model and writing the subtitle file. In a separate [before-and-after comparison](SPEECH_BENCHMARK.md#previous-monarr-and-cpu-reference-builds) the CPU worker was 27.6× as fast as the previous version. The [full results](SPEECH_BENCHMARK.md) cover other recordings, checkpoints and the [Linux ARM64 worker](SPEECH_BENCHMARK.md#linux-arm64-worker-check). Speed depends on hardware and server load. In the [Turbo Q5_0 comparison](benchmarks/speech-final-turbo.json), Monarr took 2.165 s on Metal versus 1.209 s for the CLI.

The [default release with all modules](SPEECH_BENCHMARK.md#default-release-with-all-modules) also finished sooner in every round on the 30-second Base F16 recording. The same [four API jobs](SPEECH_BENCHMARK.md#verified-with-the-release-app) produced identical subtitle files in both release builds.

The [Rust worker](../bin/monarr/src/speech.rs) loads each GGML tensor directly into its inference buffer. APR reads use the same validated layer layout. The CPU model uses 32-bit floating-point weights even for quantized checkpoints. The worker processes attention in blocks, computes the audio projections once per window and keeps earlier text states while predicting each new token. For a language-only check, the worker validates the whole Base model but keeps just the start token and the 99 language rows from its word table. Independent review can reuse its own audio encoding to check the spoken words.

During transcription the GPU can evaluate up to four text tokens in one batch. A token can be a word, part of a word or a time marker. The CPU applies the same checks to each result as in CPU-only mode. If it chooses a different token, the worker discards the remaining guesses and resumes from that choice. This reduces the time the processors spend waiting for each other.

## Migrate from whisper-cli

Remove `MONARR_WHISPER_CLI` from the daemon or container environment and restart Monarr with the model directory mounted. A configured executable holds new transcription and speech verification requests with a migration message. Monarr never launches it. Keep compatible weights in place. Replace English-only models, GGUF, unsupported quantizations, malformed files or symlinks with the corresponding regular multilingual files. A build lacking `native-speech` reports that requirement in the subtitle dialog. Public YouTube caption downloads still work independently.

Monarr loads one speech model at a time across caption jobs and YouTube checks. Its private speech workers use at most two Rayon threads. Linux workers also disable core dumps and limit virtual address space to the admission estimate plus 1 GiB for the executable, allocator and thread stacks. A stricter inherited limit still applies. These limits leave the server and standalone conversions unchanged.

## Generate captions

Open **Library → Subtitles** on a short video. Under **Generate from audio**, choose the spoken language and track, then select **Generate subtitles**. The first audio track is 1. Monarr transcribes the selected language without translating it. Review the SRT for missed or repeated words and cue timing. Different model precisions can produce different text and timestamps. For a series, use **Generate for entire show → Preview videos** before queuing episodes.

Before queuing a video or a series, Monarr checks that the model supports the requested language. Javanese (`jv`) and Norwegian Bokmål (`nb`) use Whisper’s `jw` and `no` tokens internally. The sidecars retain `jv` and `nb`. Legacy spellings such as `jw` and `jv` identify the same subtitle when checking for a file or a queued job. YouTube subtitle downloads have a separate set of languages.

For a single-video `transcribe_audio` API request, `model` must be a model name and `audio_track` must be an integer from 1 through 64. Omitted values default to `base` and track 1 respectively. Invalid values stop the request before it enters the queue.

The worker streams the chosen audio into mono 16 kHz PCM, transcribes up to 30 seconds at a time and combines the cue times into one SRT. Caption jobs reject WAV files of 511 MiB or more. An invalid audio track, stale file revision, cancellation or unsuccessful transcription prevents publication. The server needs writable job storage and room for a new sidecar. The native decoder handles supported local tracks first, including AAC, AC-3, E-AC-3, DTS and Opus in supported containers. Unsupported inputs can use FFmpeg, configured through `MONARR_CAPTION_FFMPEG`.

A 30-second window can end in the middle of a sentence. Monarr carries the audio after the last complete cue into the next window. If the last prediction ends early and the remaining audio has enough energy, Monarr gives that tail one more pass. Background sound can still lead to errors. Cue boundaries use absolute sample positions and are rounded to milliseconds only when writing SRT. Review the result before relying on names, numbers or exact wording.

To inspect the exact native audio input without running a model, use a new output filename.

```sh
monarr media-export episode.mp4 sample.wav --audio-track 1
```

## Align existing subtitles

Use `[arr.subtitles]` in the configuration. The default `sync_mode = "auto"` looks for a text reference in Rust. Set `allow_audio_sync = true` to allow audio matching when a suitable reference is unavailable. Use `rust_ref`, `rust_audio` or `disabled` to choose one method or leave timestamps unchanged. See [native subtitle synchronization](NATIVE_SUBTITLE_SYNC.md) for limits and how older settings migrate.

## Verify a pinned Russian episode

YouTube verification also requires the `media-feeds` build feature and `media_feeds = true` under `[modules]`.

For YouTube requests that already require spoken Russian, install a multilingual Base model. Selection checks `base.apr`, `ggml-base.bin`, then Base Q5_1, Q8_0 and Q5_0 files in that order. A malformed preferred file blocks verification. Monarr verifies the actual audio track. An uploader, title or language tag cannot prove what is spoken. The native worker receives complete 30-second windows through a private pipe and returns a language and probability for each window. Monarr decodes at most the first 390 seconds for these votes and reuses the same model for the episode. At least two nonoverlapping Russian votes at 90% confidence or better are required. Confident conflicting votes block approval unless the existing independent review procedure resolves the dispute.

The first vote includes model loading. Later votes reuse the same checkpoint. Monarr allows four minutes per native vote and up to 20 minutes for the whole native verification, including queue time. A timeout leaves the episode unapproved.

Only one disputed cut can go to an independent verifier, and only after three independent primary confirmations. Monarr releases the Base model and passes the same complete window to an independent Large v3 Turbo model. It checks Q5_0 first, then the unsuffixed, Q8_0 and Q5_1 files. The native worker detects the language independently, then transcribes only a Russian result at 98% confidence or higher. The existing dialogue checks still apply. The private pipe carries the response and Monarr does not store a transcript. A disputed cut never counts as a positive vote. An unavailable required review or failed check holds the item.

Human review binds a SHA-256 digest of every channel of the entire track at its original sample rate. Monarr streams signed 32-bit PCM into the digest and checks both duration and byte count. The limit is 2 GiB of decoded audio. A longer track stays on hold because a preview cannot verify the full track.

Ordinary mono and stereo Opus in Matroska, WebM and MP4 use the 48 kHz decoder clock, even when the microphone used a different rate. Monarr trims encoder delay and final padding. For [MP4 Opus](https://opus-codec.org/docs/opus_in_isobmff.html), the declared startup delay must agree with the single playback edit. The worker applies that edit once.

The native receipt reader also handles mono, stereo and 5.1 AC-3 and E-AC-3 in Matroska and MP4, plus equivalent DTS core layouts in Matroska. It preserves all six channels of a 5.1 mix, including the low-frequency channel. Unsupported timing, channel mappings, output gain or full-channel decoders can use FFmpeg.

Each listening request has its own challenge ID and audio digest. Even small differences between decoders can change a digest. Monarr verifies that the full track still matches the approved audio after retagging. It holds a mismatch for fresh review.

After verification, Monarr creates a separate staged copy. For an ordinary single-audio MP4 it changes only two bytes. For Matroska and WebM it updates existing [track language tags](https://www.matroska.org/technical/elements.html#Language) in place within the copy and verifies and refreshes the affected [EBML checksums](https://www.rfc-editor.org/rfc/rfc8794.html#section-11.3.1). Encoded packets and file offsets stay unchanged. Monarr probes the copy and checks any listening receipt before replacing the staged download. Extended MP4 language tags, fragmented MP4, missing or undersized Matroska tags, signed segments and segment-wide checksums still require a compatible FFmpeg remux.

See [native media coverage](NATIVE_MEDIA.md) for supported containers and remaining external programs.
