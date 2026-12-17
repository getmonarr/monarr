#!/usr/bin/env python3
"""Standalone P11-B verification fixture for M4B and multipart MP3 chapters.

Synthesizes deterministic 3-chapter audio fixtures with distinct PCM tone
frequencies, encodes real M4B (AAC) and multipart MP3 files via FFmpeg, probes
chapter/stream metadata via FFprobe, decodes samples on both sides of each
chapter transition, and verifies rejection of truncated, corrupt, and
out-of-bounds inputs.
"""

from __future__ import annotations

import argparse
import json
import math
import os
import shutil
import struct
import subprocess
import sys
import tempfile
import wave
from pathlib import Path
from typing import Any, Callable

SAMPLE_RATE = 44100
CHANNELS = 1
SAMPLE_WIDTH = 2
AMPLITUDE = 16000
CHAPTER_DURATION_SEC = 2.0
CHAPTER_FREQS_HZ: tuple[float, float, float] = (370.0, 620.0, 970.0)
CODEC_TOLERANCE_SEC = 0.15
BOUNDARY_WINDOW_SEC = 0.25
BOUNDARY_MARGIN_SEC = 0.10


class VerificationError(RuntimeError):
    """Raised when a fixture check or negative regression fails."""


def resolve_binary(name_or_path: str, label: str) -> str:
    """Resolve an executable binary or fail with a concise message."""
    resolved = shutil.which(name_or_path)
    if not resolved or not os.access(resolved, os.X_OK):
        raise VerificationError(f"missing required binary: {label}")
    return resolved


def generate_pcm_samples(
    freq_hz: float,
    duration_sec: float,
    sample_rate: int = SAMPLE_RATE,
    amplitude: int = AMPLITUDE,
) -> list[int]:
    """Generate deterministic mono 16-bit PCM sine samples with short fades."""
    total_samples = int(round(duration_sec * sample_rate))
    fade_samples = min(int(0.005 * sample_rate), total_samples // 4)
    two_pi_f = 2.0 * math.pi * freq_hz
    samples: list[int] = []
    for idx in range(total_samples):
        env = 1.0
        if fade_samples > 0:
            if idx < fade_samples:
                env = idx / fade_samples
            elif idx >= total_samples - fade_samples:
                env = (total_samples - 1 - idx) / fade_samples
        val = int(round(amplitude * env * math.sin(two_pi_f * (idx / sample_rate))))
        samples.append(max(-32767, min(32767, val)))
    return samples


def write_wav(path: Path, samples: list[int], sample_rate: int = SAMPLE_RATE) -> None:
    """Write mono 16-bit little-endian PCM samples to a WAV file."""
    pcm_bytes = struct.pack(f"<{len(samples)}h", *samples)
    with wave.open(str(path), "wb") as wav_file:
        wav_file.setnchannels(CHANNELS)
        wav_file.setsampwidth(SAMPLE_WIDTH)
        wav_file.setframerate(sample_rate)
        wav_file.writeframes(pcm_bytes)


def dominant_frequency(
    samples: list[int],
    candidates_hz: tuple[float, ...],
    sample_rate: int = SAMPLE_RATE,
) -> tuple[float, dict[float, float]]:
    """Compute DFT power at candidate frequencies and return the dominant one."""
    min_samples = int(0.1 * sample_rate)
    if len(samples) < min_samples:
        raise VerificationError(
            f"decoded segment too short: {len(samples)} samples (expected >= {min_samples})"
        )
    rms = math.sqrt(sum(s * s for s in samples) / len(samples))
    if rms < 500.0:
        raise VerificationError(f"decoded segment is near-silent (rms={rms:.1f})")

    powers: dict[float, float] = {}
    for freq in candidates_hz:
        step = 2.0 * math.pi * freq / sample_rate
        cos_sum = 0.0
        sin_sum = 0.0
        for idx, sample in enumerate(samples):
            angle = step * idx
            cos_sum += sample * math.cos(angle)
            sin_sum += sample * math.sin(angle)
        powers[freq] = cos_sum * cos_sum + sin_sum * sin_sum

    ranked = sorted(powers.items(), key=lambda item: item[1], reverse=True)
    best_freq, best_power = ranked[0]
    second_power = ranked[1][1] if len(ranked) > 1 else 0.0
    if second_power > 0.0 and best_power < 10.0 * second_power:
        raise VerificationError(
            f"ambiguous tone power: best={best_freq}Hz ({best_power:.1f}) "
            f"vs next ({second_power:.1f})"
        )
    return best_freq, powers


def run_tool(cmd: list[str], label: str) -> bytes:
    """Run a subprocess without exposing paths or passing binary data to stdout."""
    proc = subprocess.run(
        cmd,
        stdin=subprocess.DEVNULL,
        capture_output=True,
        check=False,
    )
    if proc.returncode != 0:
        raise VerificationError(f"{label} failed with exit code {proc.returncode}")
    return proc.stdout


def run_ffprobe(ffprobe_bin: str, media_path: Path, label: str) -> dict[str, Any]:
    """Probe format, streams, and chapters as JSON."""
    raw = run_tool(
        [
            ffprobe_bin,
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-of",
            "json",
            "-show_format",
            "-show_streams",
            "-show_chapters",
            os.path.abspath(media_path),
        ],
        f"ffprobe({label})",
    )
    try:
        data = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise VerificationError(f"ffprobe({label}) returned invalid JSON") from exc
    if not isinstance(data, dict):
        raise VerificationError(f"ffprobe({label}) returned non-object JSON")
    return data


def verify_stream_integrity(ffmpeg_bin: str, media_path: Path, label: str) -> None:
    """Decode the entire stream to null with -xerror to reject corrupt frames."""
    run_tool(
        [
            ffmpeg_bin,
            "-v",
            "error",
            "-xerror",
            "-nostdin",
            "-i",
            os.path.abspath(media_path),
            "-f",
            "null",
            "-",
        ],
        f"ffmpeg-integrity({label})",
    )


def decode_pcm_bytes(
    ffmpeg_bin: str,
    media_path: Path,
    label: str,
    start_sec: float | None = None,
    duration_sec: float | None = None,
    max_bytes: int | None = None,
) -> bytes:
    """Decode mono s16le PCM at SAMPLE_RATE into a privately captured buffer."""
    cmd = [
        ffmpeg_bin,
        "-v",
        "error",
        "-xerror",
        "-nostdin",
    ]
    if start_sec is not None:
        cmd.extend(["-ss", f"{start_sec:.3f}"])
    if duration_sec is not None:
        cmd.extend(["-t", f"{duration_sec:.3f}"])
    cmd.extend(
        [
            "-i",
            os.path.abspath(media_path),
            "-f",
            "s16le",
            "-acodec",
            "pcm_s16le",
            "-ar",
            str(SAMPLE_RATE),
            "-ac",
            str(CHANNELS),
            "pipe:1",
        ]
    )
    raw = run_tool(cmd, f"ffmpeg-decode({label})")
    if max_bytes is not None and len(raw) > max_bytes:
        raise VerificationError(
            f"ffmpeg-decode({label}) exceeded stdout bound ({len(raw)} > {max_bytes} bytes)"
        )
    frame_bytes = SAMPLE_WIDTH * CHANNELS
    usable = len(raw) - (len(raw) % frame_bytes)
    if usable < frame_bytes:
        raise VerificationError(f"ffmpeg-decode({label}) produced no PCM samples")
    return raw[:usable]


def decode_pcm_segment(
    ffmpeg_bin: str,
    media_path: Path,
    start_sec: float,
    duration_sec: float,
    label: str,
) -> list[int]:
    """Seek to start_sec and decode duration_sec of mono s16le PCM."""
    max_bytes = int(
        math.ceil((duration_sec + 0.5) * SAMPLE_RATE * SAMPLE_WIDTH * CHANNELS)
    )
    raw = decode_pcm_bytes(
        ffmpeg_bin,
        media_path,
        label,
        start_sec=start_sec,
        duration_sec=duration_sec,
        max_bytes=max_bytes,
    )
    count = len(raw) // SAMPLE_WIDTH
    return list(struct.unpack(f"<{count}h", raw))


def decode_pcm_duration(
    ffmpeg_bin: str,
    media_path: Path,
    max_duration_sec: float,
    label: str,
) -> float:
    """Fully decode audio to mono s16le PCM and return duration from sample count."""
    max_bytes = int(
        math.ceil((max_duration_sec + 0.5) * SAMPLE_RATE * SAMPLE_WIDTH * CHANNELS)
    )
    raw = decode_pcm_bytes(
        ffmpeg_bin,
        media_path,
        label,
        duration_sec=max_duration_sec,
        max_bytes=max_bytes,
    )
    sample_count = len(raw) // (SAMPLE_WIDTH * CHANNELS)
    return sample_count / SAMPLE_RATE


def parse_float(value: Any, field: str) -> float:
    """Parse a positive/non-negative finite float field from FFprobe JSON."""
    try:
        parsed = float(value)
    except (TypeError, ValueError) as exc:
        raise VerificationError(f"invalid numeric field {field}") from exc
    if not math.isfinite(parsed):
        raise VerificationError(f"non-finite field {field}")
    return parsed


def validate_audio_stream(probe_data: dict[str, Any], expected_codec: str, label: str) -> float:
    """Verify an audio stream of expected_codec exists and return stream duration."""
    streams = probe_data.get("streams")
    if not isinstance(streams, list):
        raise VerificationError(f"{label}: missing streams list")
    audio_streams = [
        s for s in streams if isinstance(s, dict) and s.get("codec_type") == "audio"
    ]
    if not audio_streams:
        raise VerificationError(f"{label}: no audio stream found")
    selected_stream = audio_streams[0]
    codec_name = selected_stream.get("codec_name")
    if codec_name != expected_codec:
        raise VerificationError(
            f"{label}: expected codec {expected_codec}, got {codec_name!r}"
        )
    fmt = probe_data.get("format")
    if not isinstance(fmt, dict):
        raise VerificationError(f"{label}: missing format object")
    # Prefer the selected audio stream duration so container/chapter tracks
    # (e.g., MOV/M4B format.duration) cannot mask the actual audio end.
    stream_raw_duration = selected_stream.get("duration")
    if stream_raw_duration not in (None, "N/A"):
        duration = parse_float(stream_raw_duration, f"{label}.stream.duration")
    else:
        duration = parse_float(fmt.get("duration"), f"{label}.format.duration")
    if duration <= 0.0:
        raise VerificationError(f"{label}: non-positive duration {duration}")
    return duration


def validate_m4b_chapters(
    probe_data: dict[str, Any],
    expected_chapters: list[tuple[float, float]],
    tolerance_sec: float,
    label: str,
    decoded_duration: float | None = None,
) -> list[tuple[float, float]]:
    """Validate M4B audio stream, chapter ordering, bounds, and tolerances."""
    stream_duration = validate_audio_stream(probe_data, "aac", label)
    playable_duration = stream_duration
    if decoded_duration is not None:
        if decoded_duration <= 0.0:
            raise VerificationError(
                f"{label}: non-positive decoded duration {decoded_duration}"
            )
        playable_duration = min(stream_duration, decoded_duration)

    chapters = probe_data.get("chapters")
    if not isinstance(chapters, list) or len(chapters) != len(expected_chapters):
        count = len(chapters) if isinstance(chapters, list) else -1
        raise VerificationError(
            f"{label}: expected {len(expected_chapters)} chapters, got {count}"
        )

    parsed_bounds: list[tuple[float, float]] = []
    prev_end = 0.0
    for idx, chap in enumerate(chapters):
        if not isinstance(chap, dict):
            raise VerificationError(f"{label}: chapter {idx + 1} is not an object")
        start = parse_float(chap.get("start_time"), f"{label}.chapter[{idx}].start_time")
        end = parse_float(chap.get("end_time"), f"{label}.chapter[{idx}].end_time")
        if start < 0.0 or end <= start:
            raise VerificationError(
                f"{label}: chapter {idx + 1} invalid range [{start:.3f}, {end:.3f}]"
            )
        if idx > 0 and start < prev_end - 0.005:
            raise VerificationError(
                f"{label}: chapter {idx + 1} overlaps/out-of-order "
                f"(start={start:.3f} < prev_end={prev_end:.3f})"
            )
        if end > playable_duration + tolerance_sec:
            raise VerificationError(
                f"{label}: chapter {idx + 1} ends after stream "
                f"(end={end:.3f} > duration={playable_duration:.3f})"
            )
        parsed_bounds.append((start, end))
        prev_end = end

    expected_total = expected_chapters[-1][1]
    if abs(playable_duration - expected_total) > tolerance_sec:
        raise VerificationError(
            f"{label}: total duration {playable_duration:.3f}s outside "
            f"{expected_total:.3f}s +/- {tolerance_sec:.3f}s"
        )

    for idx, ((start, end), (exp_start, exp_end)) in enumerate(
        zip(parsed_bounds, expected_chapters)
    ):
        if abs(start - exp_start) > tolerance_sec or abs(end - exp_end) > tolerance_sec:
            raise VerificationError(
                f"{label}: chapter {idx + 1} [{start:.3f}, {end:.3f}] outside "
                f"expected [{exp_start:.3f}, {exp_end:.3f}] +/- {tolerance_sec:.3f}s"
            )
    return parsed_bounds


def validate_mp3_parts(
    ffprobe_bin: str,
    ffmpeg_bin: str,
    part_paths: list[Path],
    expected_part_duration: float,
    tolerance_sec: float,
    label: str,
) -> list[tuple[float, float]]:
    """Validate ordered multipart MP3 files and return cumulative chapter bounds."""
    offsets: list[tuple[float, float]] = []
    cursor = 0.0
    max_decode_sec = expected_part_duration + tolerance_sec + 1.0
    for idx, part_path in enumerate(part_paths):
        part_label = f"{label}-part-{idx + 1}"
        probe_data = run_ffprobe(ffprobe_bin, part_path, part_label)
        probe_duration = validate_audio_stream(probe_data, "mp3", part_label)
        verify_stream_integrity(ffmpeg_bin, part_path, part_label)
        if abs(probe_duration - expected_part_duration) > tolerance_sec:
            raise VerificationError(
                f"{part_label}: probe duration {probe_duration:.3f}s outside "
                f"{expected_part_duration:.3f}s +/- {tolerance_sec:.3f}s"
            )
        decoded_duration = decode_pcm_duration(
            ffmpeg_bin, part_path, max_decode_sec, part_label
        )
        if abs(decoded_duration - expected_part_duration) > tolerance_sec:
            raise VerificationError(
                f"{part_label}: decoded duration {decoded_duration:.3f}s outside "
                f"{expected_part_duration:.3f}s +/- {tolerance_sec:.3f}s"
            )
        offsets.append((cursor, cursor + decoded_duration))
        cursor += decoded_duration

    expected_total = len(part_paths) * expected_part_duration
    total_tol = tolerance_sec * len(part_paths)
    if abs(cursor - expected_total) > total_tol:
        raise VerificationError(
            f"{label}: total decoded duration {cursor:.3f}s outside "
            f"{expected_total:.3f}s +/- {total_tol:.3f}s"
        )
    return offsets


def assert_tone(
    ffmpeg_bin: str,
    media_path: Path,
    start_sec: float,
    expected_freq_hz: float,
    label: str,
) -> None:
    """Decode a segment and assert its dominant frequency matches expected_freq_hz."""
    samples = decode_pcm_segment(
        ffmpeg_bin, media_path, start_sec, BOUNDARY_WINDOW_SEC, label
    )
    freq, _ = dominant_frequency(samples, CHAPTER_FREQS_HZ)
    if freq != expected_freq_hz:
        raise VerificationError(
            f"{label}: expected {expected_freq_hz:.1f}Hz, decoded {freq:.1f}Hz"
        )


def write_ffmetadata(path: Path, chapters_ms: list[tuple[int, int, str]]) -> None:
    """Write deterministic FFmpeg chapter metadata."""
    lines = [
        ";FFMETADATA1",
        "title=Synthetic P11-B Audiobook",
        "artist=Monarr Fixture",
        "",
    ]
    for start_ms, end_ms, title in chapters_ms:
        lines.extend(
            [
                "[CHAPTER]",
                "TIMEBASE=1/1000",
                f"START={start_ms}",
                f"END={end_ms}",
                f"title={title}",
                "",
            ]
        )
    path.write_text("\n".join(lines), encoding="utf-8")


def encode_m4b(ffmpeg_bin: str, wav_path: Path, meta_path: Path, out_path: Path, label: str) -> None:
    """Encode a synthetic WAV + ffmetadata into an M4B with AAC audio."""
    run_tool(
        [
            ffmpeg_bin,
            "-y",
            "-v",
            "error",
            "-nostdin",
            "-i",
            os.path.abspath(wav_path),
            "-i",
            os.path.abspath(meta_path),
            "-map",
            "0:a:0",
            "-map_metadata",
            "1",
            "-map_chapters",
            "1",
            "-c:a",
            "aac",
            "-b:a",
            "128k",
            "-ar",
            str(SAMPLE_RATE),
            "-ac",
            str(CHANNELS),
            "-movflags",
            "+faststart",
            "-f",
            "mp4",
            os.path.abspath(out_path),
        ],
        f"encode-m4b({label})",
    )


def encode_mp3(ffmpeg_bin: str, wav_path: Path, out_path: Path, part_num: int, total_parts: int) -> None:
    """Encode a synthetic WAV into an MP3 part."""
    run_tool(
        [
            ffmpeg_bin,
            "-y",
            "-v",
            "error",
            "-nostdin",
            "-i",
            os.path.abspath(wav_path),
            "-c:a",
            "libmp3lame",
            "-b:a",
            "128k",
            "-ar",
            str(SAMPLE_RATE),
            "-ac",
            str(CHANNELS),
            "-metadata",
            f"title=Part {part_num}",
            "-metadata",
            f"track={part_num}/{total_parts}",
            os.path.abspath(out_path),
        ],
        f"encode-mp3-part-{part_num}",
    )


def expect_failure(
    label: str,
    fn: Callable[[], Any],
    expected_substring: str | None = None,
) -> None:
    """Assert that a negative regression case raises VerificationError."""
    try:
        fn()
    except VerificationError as exc:
        if expected_substring is not None and expected_substring not in str(exc):
            raise VerificationError(
                f"negative check {label} failed for unexpected reason: {exc}"
            ) from exc
        return
    raise VerificationError(f"negative check {label} unexpectedly succeeded")


def run_regression_checks(
    ffmpeg_bin: str,
    ffprobe_bin: str,
    work_dir: Path,
    valid_wav: Path,
    valid_mp3_parts: list[Path],
) -> None:
    """Verify rejection of truncated/corrupt final parts and out-of-bounds chapters."""
    # 1. Truncated final MP3 part (35% of bytes).
    part3_bytes = valid_mp3_parts[2].read_bytes()
    truncated_part3 = work_dir / "part3_truncated.mp3"
    truncated_part3.write_bytes(part3_bytes[: max(128, len(part3_bytes) // 3)])
    expect_failure(
        "truncated-final-mp3",
        lambda: validate_mp3_parts(
            ffprobe_bin,
            ffmpeg_bin,
            [valid_mp3_parts[0], valid_mp3_parts[1], truncated_part3],
            CHAPTER_DURATION_SEC,
            CODEC_TOLERANCE_SEC,
            "mp3-truncated",
        ),
        expected_substring="decoded duration",
    )

    # 1b. Truncated first MP3 part (35% of bytes) must fail per-part decode check.
    part1_bytes = valid_mp3_parts[0].read_bytes()
    truncated_part1 = work_dir / "part1_truncated.mp3"
    truncated_part1.write_bytes(part1_bytes[: max(128, len(part1_bytes) // 3)])
    expect_failure(
        "truncated-first-mp3",
        lambda: validate_mp3_parts(
            ffprobe_bin,
            ffmpeg_bin,
            [truncated_part1, valid_mp3_parts[1], valid_mp3_parts[2]],
            CHAPTER_DURATION_SEC,
            CODEC_TOLERANCE_SEC,
            "mp3-truncated-first",
        ),
        expected_substring="decoded duration",
    )

    # 2. Corrupt final MP3 part (garbage payload).
    corrupt_part3 = work_dir / "part3_corrupt.mp3"
    corrupt_part3.write_bytes(b"\x00\xff\x13\x37" * 512)
    expect_failure(
        "corrupt-final-mp3",
        lambda: validate_mp3_parts(
            ffprobe_bin,
            ffmpeg_bin,
            [valid_mp3_parts[0], valid_mp3_parts[1], corrupt_part3],
            CHAPTER_DURATION_SEC,
            CODEC_TOLERANCE_SEC,
            "mp3-corrupt",
        ),
    )

    # 3. M4B with chapter ending well after the stream duration.
    bad_meta = work_dir / "chapters_beyond.ffmeta"
    write_ffmetadata(
        bad_meta,
        [
            (0, 2000, "Chapter 1"),
            (2000, 4000, "Chapter 2"),
            (4000, 9500, "Chapter 3 Beyond"),
        ],
    )
    bad_m4b = work_dir / "beyond.m4b"
    encode_m4b(ffmpeg_bin, valid_wav, bad_meta, bad_m4b, "m4b-beyond")
    bad_probe = run_ffprobe(ffprobe_bin, bad_m4b, "m4b-beyond")
    bad_decoded_duration = decode_pcm_duration(
        ffmpeg_bin,
        bad_m4b,
        10.0 + CODEC_TOLERANCE_SEC,
        "m4b-beyond",
    )
    expect_failure(
        "m4b-chapter-ending-after-stream",
        lambda: validate_m4b_chapters(
            bad_probe,
            [(0.0, 2.0), (2.0, 4.0), (4.0, 6.0)],
            CODEC_TOLERANCE_SEC,
            "m4b-beyond",
            decoded_duration=bad_decoded_duration,
        ),
        expected_substring="ends after stream",
    )

    # 4. Pure-metadata regression: misordered/overlapping chapters must fail.
    misordered_probe: dict[str, Any] = {
        "streams": [{"codec_type": "audio", "codec_name": "aac"}],
        "format": {"duration": "6.000"},
        "chapters": [
            {"start_time": "0.000", "end_time": "2.500"},
            {"start_time": "2.000", "end_time": "4.000"},
            {"start_time": "4.000", "end_time": "6.000"},
        ],
    }
    expect_failure(
        "m4b-overlapping-chapters",
        lambda: validate_m4b_chapters(
            misordered_probe,
            [(0.0, 2.0), (2.0, 4.0), (4.0, 6.0)],
            CODEC_TOLERANCE_SEC,
            "m4b-misordered",
        ),
        expected_substring="overlaps/out-of-order",
    )

    # 5. Pure-metadata regression: inflated MOV format duration must not mask
    # a chapter ending after the AAC audio stream.
    inflated_format_probe: dict[str, Any] = {
        "streams": [{"codec_type": "audio", "codec_name": "aac", "duration": "6.000"}],
        "format": {"duration": "9.500"},
        "chapters": [
            {"start_time": "0.000", "end_time": "2.000"},
            {"start_time": "2.000", "end_time": "4.000"},
            {"start_time": "4.000", "end_time": "9.500"},
        ],
    }
    expect_failure(
        "m4b-inflated-format-duration-beyond-stream",
        lambda: validate_m4b_chapters(
            inflated_format_probe,
            [(0.0, 2.0), (2.0, 4.0), (4.0, 6.0)],
            CODEC_TOLERANCE_SEC,
            "m4b-inflated-format",
        ),
        expected_substring="ends after stream",
    )


def verify_all(ffmpeg_bin: str, ffprobe_bin: str) -> None:
    """Build deterministic fixtures in a private temp dir and run all checks."""
    expected_chapters = [
        (0.0, 2.0),
        (2.0, 4.0),
        (4.0, 6.0),
    ]
    with tempfile.TemporaryDirectory(prefix="monarr-p11b-") as tmp_root:
        work_dir = Path(tmp_root)

        part_samples = [
            generate_pcm_samples(freq, CHAPTER_DURATION_SEC)
            for freq in CHAPTER_FREQS_HZ
        ]
        full_samples = [sample for chunk in part_samples for sample in chunk]
        full_wav = work_dir / "full.wav"
        write_wav(full_wav, full_samples)

        # Synthetic 3-chapter M4B.
        m4b_meta = work_dir / "chapters.ffmeta"
        write_ffmetadata(
            m4b_meta,
            [
                (0, 2000, "Chapter 1"),
                (2000, 4000, "Chapter 2"),
                (4000, 6000, "Chapter 3"),
            ],
        )
        m4b_path = work_dir / "book.m4b"
        encode_m4b(ffmpeg_bin, full_wav, m4b_meta, m4b_path, "m4b-valid")
        verify_stream_integrity(ffmpeg_bin, m4b_path, "m4b-valid")
        m4b_probe = run_ffprobe(ffprobe_bin, m4b_path, "m4b-valid")
        m4b_decoded_duration = decode_pcm_duration(
            ffmpeg_bin,
            m4b_path,
            expected_chapters[-1][1] + CODEC_TOLERANCE_SEC + 1.0,
            "m4b-valid",
        )
        m4b_bounds = validate_m4b_chapters(
            m4b_probe,
            expected_chapters,
            CODEC_TOLERANCE_SEC,
            "m4b-valid",
            decoded_duration=m4b_decoded_duration,
        )

        # Verify decoded samples on both sides of each M4B chapter transition.
        for idx in range(len(m4b_bounds) - 1):
            boundary = m4b_bounds[idx][1]
            before_start = boundary - BOUNDARY_MARGIN_SEC - BOUNDARY_WINDOW_SEC
            after_start = boundary + BOUNDARY_MARGIN_SEC
            assert_tone(
                ffmpeg_bin,
                m4b_path,
                before_start,
                CHAPTER_FREQS_HZ[idx],
                f"m4b-transition-{idx + 1}-before",
            )
            assert_tone(
                ffmpeg_bin,
                m4b_path,
                after_start,
                CHAPTER_FREQS_HZ[idx + 1],
                f"m4b-transition-{idx + 1}-after",
            )

        # Synthetic 3-part MP3.
        mp3_parts: list[Path] = []
        for idx, samples in enumerate(part_samples):
            part_wav = work_dir / f"part{idx + 1}.wav"
            part_mp3 = work_dir / f"part{idx + 1}.mp3"
            write_wav(part_wav, samples)
            encode_mp3(ffmpeg_bin, part_wav, part_mp3, idx + 1, len(part_samples))
            mp3_parts.append(part_mp3)

        mp3_bounds = validate_mp3_parts(
            ffprobe_bin,
            ffmpeg_bin,
            mp3_parts,
            CHAPTER_DURATION_SEC,
            CODEC_TOLERANCE_SEC,
            "mp3-valid",
        )

        # Verify decoded samples on both sides of each multipart MP3 transition.
        for idx in range(len(mp3_parts) - 1):
            part_dur = mp3_bounds[idx][1] - mp3_bounds[idx][0]
            tail_start = part_dur - BOUNDARY_MARGIN_SEC - BOUNDARY_WINDOW_SEC
            head_start = BOUNDARY_MARGIN_SEC
            assert_tone(
                ffmpeg_bin,
                mp3_parts[idx],
                tail_start,
                CHAPTER_FREQS_HZ[idx],
                f"mp3-transition-{idx + 1}-before",
            )
            assert_tone(
                ffmpeg_bin,
                mp3_parts[idx + 1],
                head_start,
                CHAPTER_FREQS_HZ[idx + 1],
                f"mp3-transition-{idx + 1}-after",
            )

        # Negative / regression checks.
        run_regression_checks(ffmpeg_bin, ffprobe_bin, work_dir, full_wav, mp3_parts)


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    """Parse CLI arguments."""
    parser = argparse.ArgumentParser(
        description="Verify M4B and multipart MP3 chapter boundaries with FFmpeg/FFprobe."
    )
    parser.add_argument(
        "--ffmpeg",
        default="ffmpeg",
        help="Path or command name for ffmpeg (default: ffmpeg).",
    )
    parser.add_argument(
        "--ffprobe",
        default="ffprobe",
        help="Path or command name for ffprobe (default: ffprobe).",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    """Entry point."""
    args = parse_args(argv)
    try:
        ffmpeg_bin = resolve_binary(args.ffmpeg, "ffmpeg")
        ffprobe_bin = resolve_binary(args.ffprobe, "ffprobe")
        verify_all(ffmpeg_bin, ffprobe_bin)
    except VerificationError as exc:
        print(f"FAIL: {exc}", file=sys.stderr)
        return 1
    print("PASS: P11-B M4B and multipart MP3 chapter boundary checks succeeded.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
