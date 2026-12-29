# Native speech benchmark

[Documentation](README.md) · [Configure speech](NATIVE_SPEECH.md) · [Reproduce the comparison](#reproduce-the-comparison) · [Check the caption workflow](#check-the-caption-workflow)

This compares [Monarr's speech worker](NATIVE_SPEECH.md) with whisper.cpp on the same local model and mono 16 kHz PCM. Only the developer benchmark invokes `whisper-cli`. The shipped server never needs a second speech executable.

| Question | Evidence |
| --- | --- |
| How long does one short clip take? | [Base F16 on Apple Silicon](#same-audio-model-and-two-thread-budget) includes process startup and model loading. |
| How do other models compare? | [Longer recordings and checkpoints](#longer-recordings-and-other-checkpoints) include a Turbo Q5_0 case where the reference was faster on Metal. |
| What was checked on Linux? | [Linux ARM64](#linux-arm64-worker-check) covers the recognition worker in a virtual machine. |
| Did the app publish the subtitle correctly? | [Release app checks](#verified-with-the-release-app) exercise the queue, extraction and writing the file. |

Compare results within a run set. Use [the measurement notes](#how-to-read-the-measurements) to interpret word errors, elapsed time and memory. The fastest worker result alone cannot predict how long an entire queue will take.

## Mac release comparison

On a 30-second English reading with multilingual Base F16, Monarr needed **0.729 s on CPU** and **0.264 s on Metal**. The matching `whisper-cli` builds took **0.825 s** and **0.404 s**. These are medians from eight trials per engine, including process startup and loading the model.

### Same audio, model and two-thread budget

The [four-way comparison](benchmarks/speech-final-base.json) runs the new release and the two corresponding CLI backends. Each engine ran once to warm up and eight times for the measurements. The table shows the fastest and slowest of the timed trials alongside the median. CPU time and peak resident memory are also medians.

| Program | Elapsed | Range | CPU seconds | Peak RSS | Errors / 68 words |
| --- | ---: | ---: | ---: | ---: | ---: |
| Monarr CPU | 0.729 s | 0.721–0.738 s | 0.82 | 374.0 MiB | 10 |
| CLI CPU with Accelerate | 0.825 s | 0.823–0.829 s | 1.51 | 246.7 MiB | 10 |
| Monarr Metal | 0.264 s | 0.258–0.289 s | 0.11 | 334.5 MiB | 10 |
| CLI Metal | 0.404 s | 0.391–0.413 s | 0.26 | 336.3 MiB | 10 |

Monarr took 11.6% less elapsed time on CPU and 34.8% less elapsed time on Metal. It finished sooner in all eight rounds on each processor. All four configurations returned the same 66 normalized words, six cues and a last cue ending at 28.960 s. All had ten errors in 68 reference words, a word error rate of 14.71%.

### Default release with all modules

We also built the current workspace with the default Cargo features. This [full release run](benchmarks/speech-default-base.json) used the same 30-second clip, two threads, one warmup, eight timed rounds and both reference programs. All four configurations produced the same normalized text and cue count as the four-way comparison above.

| Backend | Monarr median | CLI median | Monarr range | CLI range | Rounds Monarr finished sooner |
| --- | ---: | ---: | ---: | ---: | ---: |
| CPU | 1.384 s | 2.041 s | 1.144–1.435 s | 1.957–2.136 s | 8 / 8 |
| Metal | 0.555 s | 0.743 s | 0.521–0.864 s | 0.653–0.967 s | 8 / 8 |

The one-minute host load went from 11.16 to 8.22. The checks used different host conditions. Compare engines within the same run set.

### Previous Monarr and CPU reference builds

The [six-way comparison](benchmarks/speech-final-full.json) adds the previous Monarr worker and a CLI build with Accelerate disabled. This run used one warmup and six timed trials per engine. The previous worker took **20.260 s** versus **0.733 s** for the new CPU worker in the same comparison. The new worker was **27.6× as fast**. It used 98% fewer CPU seconds and 74% less peak resident memory.

| Program | Elapsed | Range | CPU seconds | Peak RSS | Errors / 68 words |
| --- | ---: | ---: | ---: | ---: | ---: |
| Previous Monarr | 20.260 s | 19.914–20.688 s | 34.64 | 1,418.2 MiB | 12 |
| Monarr CPU | 0.733 s | 0.724–0.734 s | 0.82 | 374.1 MiB | 10 |
| CLI CPU with Accelerate | 0.825 s | 0.823–0.832 s | 1.50 | 246.7 MiB | 10 |
| CLI CPU without Accelerate | 1.904 s | 1.900–1.906 s | 3.67 | 233.3 MiB | 10 |
| Monarr Metal | 0.270 s | 0.254–0.286 s | 0.11 | 334.7 MiB | 10 |
| CLI Metal | 0.405 s | 0.399–0.422 s | 0.26 | 335.7 MiB | 10 |

### Longer recordings and other checkpoints

The links in the first column open the individual run records. Each engine ran once to warm up before the timed rounds. The CLI CPU column uses Accelerate. The error counts follow the order of the four timing columns. The 30-second Base F16 row repeats the four-way comparison above.

| Checkpoint and audio length | Rounds | Monarr CPU | CLI CPU | Monarr Metal | CLI Metal | Errors / reference words |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| [Base F16, 5.855 s](benchmarks/speech-final-short.json) | 4 | 0.401 s | 0.718 s | 0.210 s | 0.304 s | 1 / 1 / 1 / 1 of 17 |
| [Base F16, 30.000 s](benchmarks/speech-final-base.json) | 8 | 0.729 s | 0.825 s | 0.264 s | 0.404 s | 10 / 10 / 10 / 10 of 68 |
| [Base F16, 68.015 s](benchmarks/speech-final-multi.json) | 8 | 1.605 s | 2.656 s | 0.835 s | 0.922 s | 18 / 19 / 18 / 19 of 152 |
| [Base F16, 200.950 s](benchmarks/speech-final-chapter.json) | 4 | 4.744 s | 7.186 s | 2.266 s | 2.770 s | 33 / 33 / 33 / 33 of 472 |
| [Tiny F16, 30.000 s](benchmarks/speech-final-tiny.json) | 4 | 0.528 s | 1.101 s | 0.272 s | 0.365 s | 14 / 15 / 14 / 15 of 68 |
| [Base Q5_1, 30.000 s](benchmarks/speech-final-q5.json) | 8 | 0.884 s | 1.111 s | 0.277 s | 0.383 s | 12 / 12 / 12 / 12 of 68 |
| [Large v3 Turbo Q5_0, 30.000 s](benchmarks/speech-final-turbo.json) | 4 | 4.981 s | 6.262 s | 2.165 s | 1.209 s | 7 / 7 / 7 / 7 of 68 |

Monarr had the lower median in all seven CPU comparisons and six of the seven Metal comparisons. On the 200.950-second chapter it processed 42.4 seconds of audio per second on CPU and 88.7 on Metal. Individual Metal runs ranged from 1.772–2.560 s for Monarr and 1.801–2.926 s for the CLI.

Monarr’s CPU and Metal backends agreed on the normalized words in every case. The error counts against the supplied text were equal to or lower than the CLI’s for these recordings. Equal error counts can hide different transcripts. On the chapter Monarr returned 469 words in 44 cues, ending at 200.950 s. The CLI returned 470 words in 48 cues, ending at 200.760 s.

The 68-second recording had overlapping Metal timings. Monarr finished sooner in five of eight rounds. Monarr ranged from 0.489 to 1.203 s and the CLI from 0.687 to 1.451 s.

**Turbo Q5_0 remains slower on Metal.** The CLI finished sooner in every round. Monarr took 79.1% longer at the median. Monarr’s CPU worker peaked at 3,267.8 MiB versus 796.3 MiB for the CPU CLI. The corresponding Metal figures were 1,213.6 MiB and 775.7 MiB. The Rust CPU path expands quantized weights to 32-bit numbers. The Metal worker keeps packed matrices and converts values during the calculation.

### Repeat with balanced run order

To check the effect of keeping the weights compressed, we ran four cases on the optimized worker before and after the packing change. The two sets used the same recordings, models, reference binaries, number of rounds and balanced order. This earlier optimized worker is separate from the original, slower Monarr baseline. The links open the earlier measurements. The preceding table links to the current release.

| Recording | Earlier Monarr CPU | Earlier CLI CPU | Earlier Monarr Metal | Earlier CLI Metal | Earlier / current Monarr Metal peak RSS |
| --- | ---: | ---: | ---: | ---: | ---: |
| [Base F16, 30 s](benchmarks/speech-balanced-full.json) | 0.735 s | 0.826 s | 0.271 s | 0.406 s | 334.6 MiB / 334.5 MiB |
| [Base F16, 68 s](benchmarks/speech-balanced-multi.json) | 2.377 s | 4.135 s | 0.765 s | 0.944 s | 339.6 MiB / 337.3 MiB |
| [Base Q5_1, 30 s](benchmarks/speech-balanced-q5.json) | 1.340 s | 2.274 s | 0.488 s | 0.581 s | 218.9 MiB / 168.0 MiB |
| [Turbo Q5_0, 30 s](benchmarks/speech-balanced-turbo.json) | 6.723 s | 9.399 s | 4.097 s | 2.006 s | 1,793.2 MiB / 1,213.6 MiB |

The packed format reduced peak Metal memory by 32% on Turbo Q5_0 and 23% on Base Q5_1. It preserved each checkpoint’s transcript, cue count and final timestamp. System load varied, so a change in elapsed time between run sets cannot be attributed entirely to packing. Compare programs within the same run set.

### Language detection only

In the [30-second Base F16 language check](benchmarks/speech-final-detect.json), each program started a fresh process for each of 12 timed trials after a warmup. All detected English with greater than 99% confidence. This path stops after a single language vote. The five-millisecond gap between the Metal medians is small compared with the spread of both sets of runs.

| Program | Elapsed | Range | CPU seconds | Peak RSS |
| --- | ---: | ---: | ---: | ---: |
| Monarr CPU | 0.253 s | 0.227–0.323 s | 0.36 | 270.4 MiB |
| CLI CPU with Accelerate | 0.614 s | 0.470–0.659 s | 1.11 | 245.8 MiB |
| Monarr Metal | 0.222 s | 0.152–0.285 s | 0.14 | 406.7 MiB |
| CLI Metal | 0.227 s | 0.204–0.321 s | 0.18 | 335.2 MiB |

### Build and host conditions

The previous and current workers in the six-way comparison used Rust 1.99.1 and the same release profile, features and application source snapshot apart from the speech changes. Both identify as Monarr 0.1.3. We also built the current workspace separately with all default features. “Previous” means the pre-change working tree captured for this comparison. Its `speech.rs` SHA-256 was `c987d8f392731adebc2b54052b7299ea3110748926fb877f2ba51da5b739643f`. That worker converted GGML to APR and then ran whisper-apr inference. The new worker loads weights directly, processes audio in blocks and reuses the attention results as it decodes words. All rows use multilingual Base F16 unless the row names a different file.

The host was a 16-core Apple M3 Max with 48 GiB RAM running macOS 26.6.2. The CLI builds used Apple Clang 21.0.0, CMake 3.31.6, native CPU instructions and the Release profile. The Apple CPU reference enables Accelerate, as does Monarr. The ggml CPU reference disables BLAS and Accelerate. The Metal reference uses the GPU. The macOS `pmset -g` reading for `powermode` was `1` at the beginning and end of each run set.

Other work on the host varied during these runs. The one-minute load average moved from 5.12 to 4.84 during the four-way Base comparison and from 6.95 to 5.12 in the six-way comparison. Balanced order reduces bias from the preceding workload. It cannot remove changes in CPU or GPU availability. Check ranges and per-run counters before drawing conclusions about small differences.

## Linux ARM64 worker check

The separate Linux run used the same Rust worker sources with a small command-line entry point. The guest had two virtual CPUs, 2 GiB RAM and loopback networking only. Both executables were static. Rust 1.99.1 targeted ARM64 musl with release optimization level 3, two code generation units and no cross-crate LTO. The CLI used clang with `-O3 -march=armv8.2-a+fp16+dotprod`, without BLAS, Metal or OpenMP. The guest ran Linux 6.12.117 on the M3 Max host. This check covers the portable recognition code. The full server and subtitle publication were exercised separately on macOS.

The [Linux replay](benchmarks/speech-linux-arm64.json) used one warmup and three timed rounds per engine and recording. All 16 outputs matched the saved outputs for their engine byte for byte. The two engines produced the same words and cue intervals. The CLI put extra spaces at the start of captions.

| Recording | Rust elapsed | CPU CLI elapsed | Rust / CLI peak RSS | Word errors for both | Last cue ends |
| --- | ---: | ---: | ---: | ---: | ---: |
| 5.855 s | 0.951 s | 1.559 s | 324.9 / 232.4 MiB | 1 / 17 | 5.440 s |
| 30.000 s | 1.825 s | 2.527 s | 326.4 / 234.7 MiB | 10 / 68 | 28.960 s |

On the 30-second clip the Rust median was 27.8% lower than the CLI median. Rust finished sooner in all three rounds. Rust took 1.648–1.957 seconds and the CLI took 2.221–2.674 seconds. The one-minute load average on the host was 4.49 at the start and 4.43 at the end. The virtualization service used about 2.92 versus 4.92 CPU seconds at the median, including the guest operating system. Guest CPU counters can include time when the virtual CPUs could not run. Measure on the target NAS before planning capacity.

## How to read the measurements

The [Rust harness](../crates/monarr-probe/examples/speech_benchmark.rs) starts a new process for every measurement. For captions, the clock includes startup, reading the model and WAV, recognition, writing SRT and exit. It excludes building the programs, downloading weights, preparing audio, scoring and the subtitle job queue. A Metal run includes any shader compilation that occurs after launch. Each child has an empty search path and a private working directory. Repeated runs can use the OS file and shader caches. One warmup per program is recorded separately in `warmup_runs` and excluded from the medians. A warmup is the first observation in that comparison. It is not necessarily a cold-cache launch. The release comparisons run each engine in every timing position equally often. The program records the position and round of each trial.

The current Mac comparisons use `--order balanced`, the default. With an even number of engines, run a multiple of the engine count in timed rounds. With an odd number, double that block size. Within a complete block each engine follows each other engine equally often, counting consecutive runs in the same round. The first run of each round has no predecessor in that round. The optional `--order rotate` cycles the first engine and usually keeps the same neighbors.

The Mac reports include extra host information collected outside the timed child processes. Record `date -u`, `uptime` and `pmset -g` before and after each invocation on macOS to get UTC times, one-minute load and power mode. The report also includes the machine, CPU core count, physical memory and OS version. The harness writes the executable digest in `harness_sha256` and labels the order used in `order`.

* **Elapsed seconds** measure how long the user waits for the worker. **Real-time factor** is elapsed time divided by recording length. A value of 0.1 means ten seconds of sound took one second to transcribe.
* **CPU seconds** add the child process's user and system time from macOS or GNU `/usr/bin/time`. Multiple threads can accumulate more CPU time than elapsed time. The GPU's work is absent from this number. Peak resident memory is reported in bytes. Where macOS reports them, the per-run records include involuntary context switches, instructions retired and cycles elapsed. The first helps identify scheduling pressure. The other two describe CPU work within the measured process and omit work done elsewhere, including GPU execution.
* **Word errors** count insertions, deletions and substitutions against the supplied text. The scorer lowercases words, removes straight and curly apostrophes, and splits at other punctuation and whitespace. It divides the edit count by the reference word count to report WER. It counts `Mr.` in place of `MISTER` as one substitution. It also checks for empty cue lists, nonpositive durations, overlaps and cues beyond the recording. Valid times alone cannot prove that the words align.
* **Decoder settings** request two CPU workers, one recording, an explicit language and greedy transcription. The reference uses `-t 2 -p 1 -l en -bs 1 -bo 1 -tp 0 -nf -osrt`. CPU runs add `-ng`. The harness requires explicit confirmation from each program for GPU results. It sets `MONARR_SPEECH_BACKEND=cpu` for CPU rows and `MONARR_SPEECH_BACKEND=metal` for GPU rows. A failed GPU launch invalidates that comparison. Monarr starts a fresh text decoder for each window and carries unfinished audio forward. The CLI can retain text from earlier windows. These choices, segmentation and silence handling can affect both speed and word errors.

## Reproduce the comparison

### Build the programs

Run from the repository root with Rust installed. The app uses the normal release profile with optimization level 3 and ThinLTO. This feature set includes the server used by the end-to-end check. The benchmark example is separately gated by `reference-tools`.

```sh
cargo build --locked --release -p monarr --bin monarr --no-default-features \
    --features native-speech,web,media-tv,media-movies,media-feeds,indexers,bt-external
cargo build --locked --release -p monarr-probe --example speech_benchmark --features reference-tools
MONARR="$PWD/target/release/monarr"
BENCH="$PWD/target/release/examples/speech_benchmark"
WORK="$(mktemp -d)"
```

For a before-and-after run, first save a copy of the previous release executable built with the same flags in a separate directory. Pass its path as `--baseline /absolute/path/to/previous/monarr`. A debug build cannot give a meaningful speedup figure.

The reference is [whisper.cpp v1.9.6](https://github.com/ggml-org/whisper.cpp/commit/96ec4d9823e9d0211944172da35f9f29134af990). The following builds an optimized CPU reference using CMake and a C++ compiler. Run in the same shell.

```sh
curl -fsSL https://codeload.github.com/ggml-org/whisper.cpp/tar.gz/refs/tags/v1.9.6 -o "$WORK/source.tar.gz"
(
    set -e
    cd "$WORK"
    echo '7ab15dc88022d2425ad94dcffd8abbf1b6d7018089b4e48d6b40780738e0b445  source.tar.gz' | shasum -a 256 -c -
    tar -xzf source.tar.gz
)
build_reference() {
    folder="$1"
    apple="$2"
    metal="$3"
    shift 3
    cmake -S "$WORK/whisper.cpp-1.9.6" -B "$WORK/$folder" \
        -DCMAKE_BUILD_TYPE=Release -DBUILD_SHARED_LIBS=OFF -DWHISPER_BUILD_IS_DEV=OFF \
        -DGGML_NATIVE=ON -DGGML_CPU=ON -DGGML_OPENMP=OFF -DGGML_CCACHE=OFF \
        -DGGML_BLAS="$apple" -DGGML_ACCELERATE="$apple" -DGGML_METAL="$metal" "$@" \
        -DWHISPER_COREML=OFF -DWHISPER_COMMON_FFMPEG=OFF -DWHISPER_BUILD_TESTS=OFF -DWHISPER_BUILD_SERVER=OFF \
        -DWHISPER_BUILD_EXAMPLES=ON \
        && cmake --build "$WORK/$folder" --config Release --target whisper-cli -j 2
}
build_reference cpu OFF OFF
```

On macOS, run `build_reference apple ON OFF -DGGML_BLAS_VENDOR=Apple` for the CPU build with Apple Accelerate and `build_reference metal ON ON -DGGML_BLAS_VENDOR=Apple -DGGML_METAL_EMBED_LIBRARY=ON` for Metal. Core ML was disabled. The CPU-only build with Accelerate disabled still uses optimized native ggml instructions.

### Prepare identical inputs

Set `MODELS` to an absolute directory containing trusted multilingual GGML files. Use the same file for every engine in a comparison. The following SHA-256 digests identify the files used here.

| Checkpoint | SHA-256 |
| --- | --- |
| [ggml-base.bin](https://huggingface.co/ggerganov/whisper.cpp/blob/main/ggml-base.bin) | `60ed5bc3dd14eea856493d334349b405782ddcaf0028d4b5df4088345fba2efe` |
| [ggml-base-q5_1.bin](https://huggingface.co/ggerganov/whisper.cpp/blob/main/ggml-base-q5_1.bin) | `422f1ae452ade6f30a004d7e5c6a43195e4433bc370bf23fac9cc591f01a8898` |
| [ggml-tiny.bin](https://huggingface.co/ggerganov/whisper.cpp/blob/main/ggml-tiny.bin) | `be07e048e1e599ad46341c8d2a135645097a538221678b7acdd1b1919c6e1b21` |
| [ggml-large-v3-turbo-q5_0.bin](https://huggingface.co/ggerganov/whisper.cpp/blob/main/ggml-large-v3-turbo-q5_0.bin) | `394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2` |

The human recordings come from [LibriSpeech ASR](https://www.openslr.org/12/) by Vassil Panayotov, Guoguo Chen, Daniel Povey and Sanjeev Khudanpur, licensed under [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/). The [preparation script](../scripts/prepare_speech_benchmark.py) reads a [pinned subset](https://huggingface.co/datasets/hf-internal-testing/librispeech_asr_dummy/tree/5be91486e11a2d616f4ec5db8d3fd248585ac07a), verifies its checksum and uses `monarr media-export` to decode each FLAC. It checks the resulting WAV files before printing their SHA-256 digests. DuckDB for Python is only needed to read the fixture archive.

```sh
python3 -m venv "$WORK/fixtures"
"$WORK/fixtures/bin/python" -m pip install duckdb==1.3.2
curl -fsSL https://huggingface.co/datasets/hf-internal-testing/librispeech_asr_dummy/resolve/5be91486e11a2d616f4ec5db8d3fd248585ac07a/clean/validation-00000-of-00001.parquet \
    -o "$WORK/english.parquet"
"$WORK/fixtures/bin/python" scripts/prepare_speech_benchmark.py \
    --binary "$MONARR" --parquet "$WORK/english.parquet" --output "$WORK/audio"
```

| Input | LibriSpeech utterances | Seconds | Purpose |
| --- | --- | ---: | --- |
| `short-human` | 1272-128104-0000 | 5.855 | Measure startup and a short utterance |
| `english30` | 1272-128104-0004 and 0.6 seconds of trailing silence | 30.000 | Include one complete reading in a single window |
| `multi` | 1272-128104-0005 through 0011 | 68.015 | Check continuity across two cuts |
| `chapter` | 1272-141231-0000 through 0032 | 200.950 | Check sustained recognition on a separate chapter |

The longer samples join their original audio in order, without inserted gaps. These are regression samples from one reader. Use more speakers, languages and background conditions before drawing conclusions about accuracy on a library.

### Run the benchmark

For a portable CPU-only comparison, use the CPU build of the CLI. Keep models, recordings and results in a private directory.

```sh
set -e
for clip in short-human english30 multi chapter
do
    "$BENCH" --monarr "$MONARR" --reference "$WORK/cpu/bin/whisper-cli" \
        --model "$MODELS/ggml-base.bin" --language en \
        --audio "$WORK/audio/$clip.wav" --text "$WORK/audio/$clip.txt" \
        --threads 2 --warmups 1 --runs 4 > "$WORK/$clip.tmp"
    mv "$WORK/$clip.tmp" "$WORK/$clip.json"
done
```

On Apple Silicon, build all three CLI variants first. The four-way comparisons need the current release and the two corresponding Apple backends. Run the six-way comparison first if you have the pre-change release. It adds that executable and the CPU CLI without Accelerate. The commands below use the same timed rounds and input combinations as the tables.

```sh
compare_speech() {
    "$BENCH" --monarr "$MONARR" --monarr-metal --order balanced \
        --reference "$WORK/apple/bin/whisper-cli" \
        --metal-reference "$WORK/metal/bin/whisper-cli" \
        --language en --threads 2 --warmups 1 "$@"
}
if [ -n "${PREVIOUS:-}" ]
then
    compare_speech --runs 6 --baseline "$PREVIOUS" --reference "$WORK/cpu/bin/whisper-cli" \
        --model "$MODELS/ggml-base.bin" --audio "$WORK/audio/english30.wav" \
        --text "$WORK/audio/english30.txt" > "$WORK/release-full.json"
fi
transcribe_speech() {
    compare_speech --runs "$1" --model "$MODELS/ggml-$2.bin" \
        --audio "$WORK/audio/$3.wav" --text "$WORK/audio/$3.txt" > "$WORK/release-$4.json"
}
transcribe_speech 8 base english30 base
transcribe_speech 8 base multi multi
transcribe_speech 8 base-q5_1 english30 q5
transcribe_speech 4 large-v3-turbo-q5_0 english30 turbo
compare_speech --runs 12 --model "$MODELS/ggml-base.bin" --detect-language \
    --audio "$WORK/audio/english30.wav" > "$WORK/release-detect.json"
transcribe_speech 4 base short-human short
transcribe_speech 4 base chapter chapter
transcribe_speech 4 tiny english30 tiny
```

The JSON keys `monarr` and `monarr_metal` identify CPU and Metal runs of the same Monarr executable. The CLI results appear as `reference` for the first CPU build, `reference_2` for the second and `reference_metal` for the GPU. Each report includes program, model, WAV and PCM digests, arguments, per-run scores and medians. Caption comparisons also record digests of the expected and recognized words, excluding the words themselves.

For CPU tests Monarr splits large matrices between two Rayon workers and requests one Accelerate thread per call. The reference submits each large BLAS multiplication in one call. By default the harness asks Accelerate to use up to the number of threads passed in `--threads` for the CPU reference. Apple controls the actual scheduling. Use `--reference-veclib-threads 1` to limit each CPU reference call to one thread.

To measure language identification only, replace `--text FILE` with `--detect-language`. Supply a 30-second Base recording and set `--language` to the expected code. Monarr receives raw PCM on standard input and the CLI receives the same samples with their WAV header. The harness requires one correct detection from each process and records the model confidence separately. A [whisper.cpp detection run](https://github.com/ggml-org/whisper.cpp/blob/96ec4d9823e9d0211944172da35f9f29134af990/src/whisper.cpp#L7014-L7025) ends after the language vote. These numbers include loading the model for one vote. Monarr can keep a single worker open for additional windows in a real language check.

## Check the caption workflow

Use a short video with known dialogue in a [natively supported format](NATIVE_MEDIA.md) and a private local model directory. In the example, replace the path and expected phrase with your own.

```sh
python3 scripts/verify_native_speech.py --binary "$MONARR" --models "$MODELS" \
    --media /absolute/path/to/clip.mp4 --model base --audio-track 1 \
    --language en --expect "known words"
```

Add `--backend cpu` or `--backend metal` to require a specific processor. Add `--json` for a receipt containing timing and file digests without paths or dialogue. The default is `auto`. Supply `--expect-srt /absolute/path/to/reference.srt` to check every byte of the installed sidecar against known output.

The [workflow check](../scripts/verify_native_speech.py) confirms the requested backend with `helper-check` and verifies that helper operations are disabled. It copies the clip to a temporary library and catalogs it in a disposable database. It starts a private Monarr server, requests transcription through the authenticated subtitle API and waits for the queued job. It checks the installed SRT, expected text, database track, file digests and unchanged source video. The private library is removed on exit. This test is separate from the timed worker runs.

### Verified with the release app

The [verification script](../scripts/verify_native_speech.py) sent four authenticated transcription requests to private instances of the release server. Each completed through the real queue, published a sidecar, matched the library track’s SHA-256 and left the source video unchanged. Each model directory contained a single GGML file. `helper-check` confirmed native speech support, the requested backend policy and disabled external helper operations. The daemon had an empty executable search directory and a disabled FFmpeg fallback.

The main comparison used the feature selection in the build commands to match the previous release. A separate [check of the full release](benchmarks/speech-full-workflow.json) repeated the four API jobs with the default Cargo features. All four source and sidecar digests matched their counterparts from the main comparison build. To reproduce the default release timing, save the first executable, run `cargo build --locked --release -p monarr --bin monarr` and repeat `transcribe_speech 8 base english30 default-base` in the same shell.

The [job receipts](benchmarks/speech-workflow.json) come from `--json`. Each time is a single observation from request submission through the poll reporting success. It includes the queue, audio extraction, recognition and subtitle publication. Use the repeated worker comparisons above to compare processors.

| Video | Checkpoint | Requested backend | Published result | Job elapsed |
| --- | --- | --- | --- | ---: |
| Short English MP4 | Base F16 | CPU | One cue through 5.432 s | 0.435 s |
| Public 68.015 s MKV | Base F16 | Metal | 14 cues through 67.600 s | 0.655 s |
| Same MKV | Base F16 | Automatic | 14 cues through 67.600 s | 0.656 s |
| Same MKV | Base Q5_1 | Automatic | 13 cues through 67.760 s | 0.668 s |

On the MKV, four phrases checked the opening, both window boundaries and the ending. The **entire published SRT** for each request matched the corresponding checkpoint’s direct CPU output byte for byte. The two models chose different words near the first cut.

A separate [recovery check](benchmarks/speech-recovery.json) injected failures into the Metal backend at two points on Base F16 and Base Q5_1. The first fault occurred after uploading the model. The second occurred after processing the opening token of window two, before publishing any of that window. In automatic mode the worker released the device, rebuilt the CPU weights from its validated backup and retried the same audio. It stayed on the CPU for the remainder of the job. Forced Metal returned an error for both faults and made no CPU requests.

The check used a private instrumented copy of the optimized worker on the same 68.015-second recording. For each model, both recovered SRTs matched the CPU-only file byte for byte. Base F16 produced 14 cues and Base Q5_1 produced 13. The second-window recovery check also ran on Tiny Q4_0, Q4_1, Q5_0, Q5_1 and Q8_0. All seven models retried the same input on the CPU, used the CPU for the third window and produced the exact CPU-only SRT for their checkpoint. The timed release binaries contain no fault injection.

The release worker read the same Base weights in GGML and legacy APR v2. Both produced a byte-identical SRT for a 3.1-second, 11-word synthetic sentence. The single cue ran from 0 to 3.000 seconds. Two consecutive 30-second windows on one private input stream returned English and Russian for both Base F16 and Base Q5_1. Each vote exceeded 99% confidence.

The separate Large v3 Turbo Q5_0 review returned Russian with 99.96% confidence and 54 distinct words for synthetic dialogue. A second Russian fixture mentioned subtitles. The existing dialogue checks excluded that fixture even though the language confidence was high. This checks the worker’s review protocol and the dialogue criteria. The authenticated API tests above cover caption publication.

### Check compressed model formats

The [quantized Tiny check](benchmarks/speech-quantized.json) converted the same multilingual Tiny F16 model to Q4_0, Q4_1, Q5_0, Q5_1 and Q8_0. For every checkpoint the release worker produced byte-identical SRT on the CPU and Metal for the English 30-second clip. Different quantizations can produce different words. This check compares processors using each individual file.

The following commands require the Apple build of the reference tools. Only the developer fixture step uses `whisper-quantize`.

```sh
cmake --build "$WORK/apple" --config Release --target whisper-quantize -j 2
QDIR="$(mktemp -d "$WORK/quant.XXXXXX")"
for format in q4_0 q4_1 q5_0 q5_1 q8_0
do
    checkpoint="$QDIR/ggml-tiny-$format.bin"
    "$WORK/apple/bin/whisper-quantize" "$MODELS/ggml-tiny.bin" "$checkpoint" "$format"
    for backend in cpu metal
    do
        job="$QDIR/$format-$backend"
        mkdir "$job"
        cp "$WORK/audio/english30.wav" "$job/speech.wav"
        (
            cd "$job"
            env -i PATH= LC_ALL=C RAYON_NUM_THREADS=2 VECLIB_MAXIMUM_THREADS=1 \
                MONARR_SPEECH_BACKEND="$backend" "$MONARR" speech-worker "$checkpoint" en
        )
    done
    cmp "$QDIR/$format-cpu/captions.srt" "$QDIR/$format-metal/captions.srt"
done
```

### Exercise both 30-second cuts

To reproduce the longer video check, wrap the public sample from the preparation step in a Matroska file. This optional fixture command uses FFmpeg with libx264 to create a blank picture track and copies the original PCM unchanged. The daemon runs with the FFmpeg fallback disabled. The two middle phrases cross the boundaries where audio would otherwise have been cut.

```sh
ffmpeg -nostdin -v error -f lavfi \
    -i 'color=color=0x203146:size=320x180:rate=340000/13603:duration=68.015' \
    -i "$WORK/audio/multi.wav" -map 0:v:0 -map 1:a:0 -map_metadata -1 \
    -c:v libx264 -preset ultrafast -threads 1 -bf 0 -pix_fmt yuv420p \
    -c:a copy -metadata:s:a:0 language=eng "$WORK/multi.mkv"
DIRECT="$(mktemp -d "$WORK/direct.XXXXXX")"
cp "$WORK/audio/multi.wav" "$DIRECT/speech.wav"
(
    cd "$DIRECT"
    RAYON_NUM_THREADS=2 VECLIB_MAXIMUM_THREADS=1 MONARR_SPEECH_BACKEND=cpu \
        "$MONARR" speech-worker "$MODELS/ggml-base.bin" en
)
python3 scripts/verify_native_speech.py --binary "$MONARR" --models "$MODELS" \
    --media "$WORK/multi.mkv" --model base --audio-track 1 --language en \
    --backend metal --expect-srt "$DIRECT/captions.srt" \
    --expect "it is obviously" --expect "foreign he laments" \
    --expect "denote the frailty" --expect "of feeling"
```

Use `--backend auto` to repeat this check with normal automatic selection or `--backend cpu` for a CPU-only host. Use a model directory containing only `ggml-base.bin` for this check, because a local `base.apr` would take priority. For the Q5_1 check, start again at `DIRECT=` to get a new output directory. Use `--model base-q5_1`, pass `ggml-base-q5_1.bin` to the direct worker, and replace the second expected phrase with `british and foreign`.
