#!/usr/bin/env python3
"""Opt-in standalone local diagnostic for macOS FFmpeg H.264 VideoToolbox decode.

Verifies explicit `-hwaccel videotoolbox -hwaccel_output_format videotoolbox_vld`
selection (without `hwdownload`, relying on FFmpeg auto-transfer for `showinfo`)
and compares decoded frame counts and timestamps across a targeted seek against
software H.264 decoding.

Does not make claims about `-hwaccel auto` or the underlying physical decoder.
"""

from __future__ import annotations

import argparse
from dataclasses import asdict, dataclass
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest


EXPECTED_FRAMES = 72
DEFAULT_SEEK_SECONDS = 1.25
DEFAULT_TIMEOUT_SECONDS = 30.0

GET_FORMAT_VLD_RE = re.compile(r"Format videotoolbox_vld chosen by get_format\(\)")
REINIT_VLD_RE = re.compile(
    r"Reinit context to (\d+x\d+),\s*pix_fmt:\s*videotoolbox_vld\b"
)
FRAME_PROGRESS_RE = re.compile(r"\bframe=\s*(\d+)\b")
PROBE_START_RE = re.compile(r"\bBefore avformat_find_stream_info\(\)")
PROBE_END_RE = re.compile(r"\bAfter avformat_find_stream_info\(\)")
SHOWINFO_RE = re.compile(
    r"\[Parsed_showinfo_[^\]]+\]\s+"
    r"n:\s*(\d+)\s+"
    r"pts:\s*(-?\d+)\s+"
    r"pts_time:\s*([+-]?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?)"
    r"(?:.*?\bfmt:(\S+))?"
)
VT_FALLBACK_RE = re.compile(
    r"(?:"
    r"hwaccel initialisation returned error"
    r"|Format (?!videotoolbox_vld\b)\S+ chosen by get_format\(\)"
    r")",
    re.IGNORECASE,
)
ERROR_LINE_RE = re.compile(
    r"(?:"
    r"Error while decoding"
    r"|Conversion failed!"
    r"|Failed to configure"
    r"|Cannot load"
    r")",
    re.IGNORECASE,
)


class DiagnosticError(RuntimeError):
    """Raised when FFmpeg/FFprobe execution or VideoToolbox verification fails."""


@dataclass(frozen=True)
class ShowInfoFrame:
    """Single decoded frame entry parsed from FFmpeg's `showinfo` filter."""

    index: int
    pts: int
    pts_time: float
    pix_fmt: str | None


@dataclass(frozen=True)
class DecodeLogSummary:
    """Parsed VideoToolbox decode log markers and frame count."""

    get_format_selected: bool
    reinit_dimensions: str | None
    decoded_frames: int | None
    error_lines: tuple[str, ...]


@dataclass(frozen=True)
class DiagnosticReport:
    """Structured result of the local VideoToolbox decode diagnostic."""

    ffmpeg: str
    ffprobe: str
    sample_codec: str
    sample_pix_fmt: str
    sample_resolution: str
    sample_frames: int
    seek_seconds: float
    vt_reinit_dimensions: str
    vt_full_decoded_frames: int
    vt_seek_frames: int
    sw_seek_frames: int
    vt_seek_pix_fmt: str | None
    sw_seek_pix_fmt: str | None
    first_seek_pts: int
    first_seek_pts_time: float


def resolve_executable(name_or_path: str) -> str:
    """Resolve an explicit executable path or binary name on PATH."""
    if os.path.sep in name_or_path or (os.altsep and os.altsep in name_or_path):
        expanded = os.path.abspath(os.path.expanduser(name_or_path))
        if os.path.isfile(expanded) and os.access(expanded, os.X_OK):
            return expanded
        raise DiagnosticError(f"Executable not found or not executable: {name_or_path}")

    resolved = shutil.which(name_or_path)
    if not resolved:
        raise DiagnosticError(f"Executable not found on PATH: {name_or_path}")
    return resolved


def run_bounded(cmd: list[str], timeout_s: float) -> subprocess.CompletedProcess[str]:
    """Run a subprocess with explicit args, no stdin, and a bounded timeout."""
    try:
        return subprocess.run(
            cmd,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=timeout_s,
            check=False,
        )
    except subprocess.TimeoutExpired as exc:
        raise DiagnosticError(
            f"Command timed out after {timeout_s:.1f}s: {' '.join(cmd)}"
        ) from exc
    except OSError as exc:
        raise DiagnosticError(f"Failed to execute {cmd[0]}: {exc}") from exc


def build_generate_cmd(ffmpeg: str, output_path: str) -> list[str]:
    """Build command to generate a 3s 640x360@24fps libx264 yuv420p sample."""
    return [
        ffmpeg,
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=640x360:rate=24:duration=3",
        "-c:v",
        "libx264",
        "-pix_fmt",
        "yuv420p",
        "-an",
        output_path,
    ]


def build_ffprobe_cmd(ffprobe: str, input_path: str) -> list[str]:
    """Build command to inspect the generated H.264 stream metadata."""
    return [
        ffprobe,
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-show_entries",
        "stream=codec_name,pix_fmt,width,height,nb_frames",
        "-of",
        "json",
        input_path,
    ]


def build_vt_decode_cmd(
    ffmpeg: str,
    input_path: str,
    *,
    seek_seconds: float | None = None,
    with_showinfo: bool = False,
) -> list[str]:
    """Build explicit VideoToolbox VLD decode command without `hwdownload`."""
    cmd = [ffmpeg, "-nostdin", "-hide_banner", "-loglevel", "debug"]
    if seek_seconds is not None:
        cmd.extend(["-ss", f"{seek_seconds:.3f}"])
    cmd.extend(
        [
            "-hwaccel",
            "videotoolbox",
            "-hwaccel_output_format",
            "videotoolbox_vld",
            "-i",
            input_path,
        ]
    )
    if with_showinfo:
        cmd.extend(["-vf", "showinfo"])
    cmd.extend(["-an", "-f", "null", "-"])
    return cmd


def build_sw_seek_cmd(
    ffmpeg: str,
    input_path: str,
    *,
    seek_seconds: float,
) -> list[str]:
    """Build software H.264 seek decode command with `showinfo`."""
    return [
        ffmpeg,
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "debug",
        "-ss",
        f"{seek_seconds:.3f}",
        "-i",
        input_path,
        "-vf",
        "showinfo",
        "-an",
        "-f",
        "null",
        "-",
    ]


def _classify_log_lines(stderr: str) -> list[tuple[bool, str]]:
    """Return `(is_probe, line)` pairs for clearly bracketed probe sections."""
    lines = stderr.splitlines()
    classified: list[tuple[bool, str]] = []
    idx = 0
    while idx < len(lines):
        line = lines[idx]
        if PROBE_START_RE.search(line):
            end_idx = next(
                (
                    j
                    for j in range(idx + 1, len(lines))
                    if PROBE_END_RE.search(lines[j])
                ),
                None,
            )
            if end_idx is not None:
                classified.extend((True, item) for item in lines[idx : end_idx + 1])
                idx = end_idx + 1
                continue
        classified.append((False, line))
        idx += 1
    return classified


def parse_vt_decode_log(stderr: str) -> DecodeLogSummary:
    """Extract VideoToolbox VLD selection, reinit context, frame count, and errors."""
    classified = _classify_log_lines(stderr)
    decode_text = "\n".join(line for is_probe, line in classified if not is_probe)

    get_format_selected = bool(GET_FORMAT_VLD_RE.search(decode_text))
    reinit_match = REINIT_VLD_RE.search(decode_text)
    reinit_dimensions = reinit_match.group(1) if reinit_match else None

    frame_matches = FRAME_PROGRESS_RE.findall(decode_text)
    decoded_frames = int(frame_matches[-1]) if frame_matches else None

    error_lines = tuple(
        line.strip()
        for is_probe, line in classified
        if ERROR_LINE_RE.search(line)
        or (not is_probe and VT_FALLBACK_RE.search(line))
    )
    return DecodeLogSummary(
        get_format_selected=get_format_selected,
        reinit_dimensions=reinit_dimensions,
        decoded_frames=decoded_frames,
        error_lines=error_lines,
    )


def validate_vt_log(
    summary: DecodeLogSummary,
    *,
    expected_frames: int | None,
    label: str,
) -> None:
    """Validate that VideoToolbox VLD was selected and decoded without fallback."""
    if summary.error_lines:
        raise DiagnosticError(
            f"{label}: detected decode/fallback error(s): {summary.error_lines[0]}"
        )
    if not summary.get_format_selected:
        raise DiagnosticError(
            f"{label}: missing 'Format videotoolbox_vld chosen by get_format()'"
        )
    if not summary.reinit_dimensions:
        raise DiagnosticError(
            f"{label}: missing 'Reinit context to ..., pix_fmt: videotoolbox_vld'"
        )
    if expected_frames is not None and summary.decoded_frames != expected_frames:
        raise DiagnosticError(
            f"{label}: expected {expected_frames} decoded frames, "
            f"got {summary.decoded_frames}"
        )


def parse_showinfo_frames(stderr: str) -> list[ShowInfoFrame]:
    """Parse `showinfo` frame lines from FFmpeg stderr."""
    frames: list[ShowInfoFrame] = []
    for line in stderr.splitlines():
        match = SHOWINFO_RE.search(line)
        if match:
            frames.append(
                ShowInfoFrame(
                    index=int(match.group(1)),
                    pts=int(match.group(2)),
                    pts_time=float(match.group(3)),
                    pix_fmt=match.group(4),
                )
            )
    return frames


def validate_monotonic_frames(frames: list[ShowInfoFrame], label: str) -> None:
    """Ensure `showinfo` frames are present, sequential, and strictly increasing."""
    if not frames:
        raise DiagnosticError(f"{label}: no showinfo frames observed")

    prev_pts: int | None = None
    prev_pts_time: float | None = None
    for expected_idx, frame in enumerate(frames):
        if frame.index != expected_idx:
            raise DiagnosticError(
                f"{label}: unexpected showinfo index {frame.index} "
                f"(expected {expected_idx})"
            )
        if prev_pts is not None and frame.pts <= prev_pts:
            raise DiagnosticError(
                f"{label}: non-monotonic or reordered PTS at n={frame.index}: "
                f"{frame.pts} <= {prev_pts}"
            )
        if prev_pts_time is not None and frame.pts_time <= prev_pts_time:
            raise DiagnosticError(
                f"{label}: non-monotonic or reordered pts_time at n={frame.index}: "
                f"{frame.pts_time} <= {prev_pts_time}"
            )
        prev_pts = frame.pts
        prev_pts_time = frame.pts_time


def compare_seek_frames(
    vt_frames: list[ShowInfoFrame],
    sw_frames: list[ShowInfoFrame],
) -> None:
    """Verify VideoToolbox seek frames match software decode frames and timing."""
    validate_monotonic_frames(vt_frames, "videotoolbox seek")
    validate_monotonic_frames(sw_frames, "software seek")

    if len(vt_frames) != len(sw_frames):
        raise DiagnosticError(
            f"Seek frame count mismatch: videotoolbox={len(vt_frames)} "
            f"vs software={len(sw_frames)}"
        )

    for vt_frame, sw_frame in zip(vt_frames, sw_frames):
        if vt_frame.pts != sw_frame.pts:
            raise DiagnosticError(
                f"PTS mismatch at n={vt_frame.index}: "
                f"videotoolbox={vt_frame.pts} vs software={sw_frame.pts}"
            )
        if abs(vt_frame.pts_time - sw_frame.pts_time) > 1e-6:
            raise DiagnosticError(
                f"pts_time mismatch at n={vt_frame.index}: "
                f"videotoolbox={vt_frame.pts_time} vs software={sw_frame.pts_time}"
            )


def probe_sample(ffprobe: str, sample_path: str, timeout_s: float) -> dict[str, object]:
    """Probe generated sample stream metadata using ffprobe."""
    res = run_bounded(build_ffprobe_cmd(ffprobe, sample_path), timeout_s)
    if res.returncode != 0:
        raise DiagnosticError(
            f"ffprobe failed (exit {res.returncode}): {res.stderr.strip()}"
        )
    try:
        payload = json.loads(res.stdout)
    except json.JSONDecodeError as exc:
        raise DiagnosticError(f"Invalid ffprobe JSON output: {exc}") from exc

    streams = payload.get("streams") or []
    if not streams:
        raise DiagnosticError("ffprobe returned no video streams for generated sample")
    return streams[0]


def run_diagnostic(
    ffmpeg_arg: str,
    ffprobe_arg: str,
    *,
    seek_seconds: float,
    timeout_s: float,
) -> DiagnosticReport:
    """Execute the full local VideoToolbox decode and seek-timing diagnostic."""
    if seek_seconds < 0:
        raise DiagnosticError("--seek must be non-negative")
    if timeout_s <= 0:
        raise DiagnosticError("--timeout must be positive")

    ffmpeg = resolve_executable(ffmpeg_arg)
    ffprobe = resolve_executable(ffprobe_arg)

    with tempfile.TemporaryDirectory(prefix="monarr-vt-diag-") as tmpdir:
        sample_path = os.path.join(tmpdir, "sample_h264.mp4")

        gen = run_bounded(build_generate_cmd(ffmpeg, sample_path), timeout_s)
        if gen.returncode != 0:
            raise DiagnosticError(
                f"Sample generation failed (exit {gen.returncode}): {gen.stderr.strip()}"
            )

        stream = probe_sample(ffprobe, sample_path, timeout_s)
        codec_name = str(stream.get("codec_name", ""))
        pix_fmt = str(stream.get("pix_fmt", ""))
        width = int(stream.get("width", 0))
        height = int(stream.get("height", 0))
        nb_frames = int(stream.get("nb_frames", 0))
        if codec_name != "h264" or pix_fmt != "yuv420p" or nb_frames != EXPECTED_FRAMES:
            raise DiagnosticError(
                f"Unexpected generated sample: codec={codec_name}, pix_fmt={pix_fmt}, "
                f"size={width}x{height}, nb_frames={nb_frames}"
            )

        vt_full = run_bounded(build_vt_decode_cmd(ffmpeg, sample_path), timeout_s)
        if vt_full.returncode != 0:
            raise DiagnosticError(
                f"VideoToolbox full decode failed (exit {vt_full.returncode}): "
                f"{vt_full.stderr.strip()}"
            )
        vt_full_summary = parse_vt_decode_log(vt_full.stderr)
        validate_vt_log(
            vt_full_summary,
            expected_frames=EXPECTED_FRAMES,
            label="videotoolbox full decode",
        )

        vt_seek = run_bounded(
            build_vt_decode_cmd(
                ffmpeg,
                sample_path,
                seek_seconds=seek_seconds,
                with_showinfo=True,
            ),
            timeout_s,
        )
        if vt_seek.returncode != 0:
            raise DiagnosticError(
                f"VideoToolbox seek decode failed (exit {vt_seek.returncode}): "
                f"{vt_seek.stderr.strip()}"
            )
        vt_seek_summary = parse_vt_decode_log(vt_seek.stderr)
        validate_vt_log(
            vt_seek_summary,
            expected_frames=None,
            label="videotoolbox seek decode",
        )
        vt_frames = parse_showinfo_frames(vt_seek.stderr)

        sw_seek = run_bounded(
            build_sw_seek_cmd(ffmpeg, sample_path, seek_seconds=seek_seconds),
            timeout_s,
        )
        if sw_seek.returncode != 0:
            raise DiagnosticError(
                f"Software seek decode failed (exit {sw_seek.returncode}): "
                f"{sw_seek.stderr.strip()}"
            )
        if ERROR_LINE_RE.search(sw_seek.stderr):
            raise DiagnosticError("Software seek decode reported errors")
        if GET_FORMAT_VLD_RE.search(sw_seek.stderr):
            raise DiagnosticError("Software seek unexpectedly used videotoolbox_vld")
        sw_frames = parse_showinfo_frames(sw_seek.stderr)

        compare_seek_frames(vt_frames, sw_frames)

        return DiagnosticReport(
            ffmpeg=ffmpeg,
            ffprobe=ffprobe,
            sample_codec=codec_name,
            sample_pix_fmt=pix_fmt,
            sample_resolution=f"{width}x{height}",
            sample_frames=nb_frames,
            seek_seconds=seek_seconds,
            vt_reinit_dimensions=vt_full_summary.reinit_dimensions or "",
            vt_full_decoded_frames=vt_full_summary.decoded_frames or 0,
            vt_seek_frames=len(vt_frames),
            sw_seek_frames=len(sw_frames),
            vt_seek_pix_fmt=vt_frames[0].pix_fmt,
            sw_seek_pix_fmt=sw_frames[0].pix_fmt,
            first_seek_pts=vt_frames[0].pts,
            first_seek_pts_time=vt_frames[0].pts_time,
        )


class TestVerifyVideoToolboxDecode(unittest.TestCase):
    """Focused regressions for command construction, log parsing, and seek checks."""

    def test_vt_command_omits_hwdownload(self) -> None:
        cmd = build_vt_decode_cmd(
            "/usr/local/bin/ffmpeg",
            "/tmp/sample.mp4",
            seek_seconds=1.25,
            with_showinfo=True,
        )
        self.assertNotIn("hwdownload", " ".join(cmd))
        self.assertIn("-hwaccel", cmd)
        self.assertIn("videotoolbox", cmd)
        self.assertIn("-hwaccel_output_format", cmd)
        self.assertIn("videotoolbox_vld", cmd)
        self.assertIn("showinfo", cmd)

    def test_parse_and_validate_ffmpeg44_vt_debug_log(self) -> None:
        sample_log = "\n".join(
            [
                "[h264 @ 0x7f8] Format videotoolbox_vld chosen by get_format().",
                "[h264 @ 0x7f8] Reinit context to 640x368, pix_fmt: videotoolbox_vld",
                "frame=   72 fps=0.0 q=-0.0 Lsize=N/A time=00:00:03.00 bitrate=N/A speed=12.3x",
            ]
        )
        summary = parse_vt_decode_log(sample_log)
        validate_vt_log(summary, expected_frames=72, label="vt-test")
        self.assertEqual(summary.reinit_dimensions, "640x368")
        self.assertEqual(summary.decoded_frames, 72)

    def test_rejects_software_fallback_get_format(self) -> None:
        fallback_log = "\n".join(
            [
                "[h264 @ 0x7f8] Format yuv420p chosen by get_format().",
                "frame=   72 fps=0.0 q=-0.0 Lsize=N/A time=00:00:03.00 bitrate=N/A",
            ]
        )
        summary = parse_vt_decode_log(fallback_log)
        with self.assertRaises(DiagnosticError):
            validate_vt_log(summary, expected_frames=72, label="vt-fallback")

    def test_allows_bracketed_probe_software_decoder_before_vt_decode(self) -> None:
        log = "\n".join(
            [
                "[mov,mp4,m4a,3gp,3g2,mj2 @ 0x7f8] Before avformat_find_stream_info() pos: 48 bytes read:1024 seeks:0 nb_streams:1",
                "[h264 @ 0x7f8] Format yuv420p chosen by get_format().",
                "[mov,mp4,m4a,3gp,3g2,mj2 @ 0x7f8] After avformat_find_stream_info() pos: 2048 bytes read:4096 seeks:0 frames:1",
                "Stream mapping:",
                "  Stream #0:0 -> #0:0 (h264 (native) -> wrapped_avframe (null))",
                "[h264 @ 0x7f9] Format videotoolbox_vld chosen by get_format().",
                "[h264 @ 0x7f9] Reinit context to 640x368, pix_fmt: videotoolbox_vld",
                "frame=   72 fps=0.0 q=-0.0 Lsize=N/A time=00:00:03.00 bitrate=N/A speed=12.3x",
                "72 frames successfully decoded, 0 decoding errors",
            ]
        )
        summary = parse_vt_decode_log(log)
        validate_vt_log(summary, expected_frames=72, label="vt-probe")
        self.assertEqual(summary.reinit_dimensions, "640x368")
        self.assertEqual(summary.decoded_frames, 72)
        self.assertEqual(summary.error_lines, ())

    def test_probe_markers_not_used_as_decoder_proof(self) -> None:
        log = "\n".join(
            [
                "[mov,mp4,m4a,3gp,3g2,mj2 @ 0x7f8] Before avformat_find_stream_info() pos: 48",
                "[h264 @ 0x7f8] Format videotoolbox_vld chosen by get_format().",
                "[h264 @ 0x7f8] Reinit context to 640x368, pix_fmt: videotoolbox_vld",
                "frame=   72 fps=0.0 q=-0.0 Lsize=N/A time=00:00:03.00 bitrate=N/A",
                "[mov,mp4,m4a,3gp,3g2,mj2 @ 0x7f8] After avformat_find_stream_info() pos: 2048",
                "Stream mapping:",
            ]
        )
        summary = parse_vt_decode_log(log)
        self.assertFalse(summary.get_format_selected)
        self.assertIsNone(summary.reinit_dimensions)
        self.assertIsNone(summary.decoded_frames)
        with self.assertRaises(DiagnosticError):
            validate_vt_log(summary, expected_frames=72, label="vt-probe-only")

    def test_rejects_actual_decode_fallback_after_bracketed_probe(self) -> None:
        log = "\n".join(
            [
                "[mov,mp4,m4a,3gp,3g2,mj2 @ 0x7f8] Before avformat_find_stream_info() pos: 48",
                "[h264 @ 0x7f8] Format yuv420p chosen by get_format().",
                "[mov,mp4,m4a,3gp,3g2,mj2 @ 0x7f8] After avformat_find_stream_info() pos: 2048",
                "Stream mapping:",
                "[h264 @ 0x7f9] Format yuv420p chosen by get_format().",
                "frame=   72 fps=0.0 q=-0.0 Lsize=N/A time=00:00:03.00 bitrate=N/A",
            ]
        )
        summary = parse_vt_decode_log(log)
        self.assertEqual(
            summary.error_lines,
            ("[h264 @ 0x7f9] Format yuv420p chosen by get_format().",),
        )
        with self.assertRaises(DiagnosticError):
            validate_vt_log(summary, expected_frames=72, label="vt-later-fallback")

    def test_rejects_unbracketed_probe_fallback(self) -> None:
        log = "\n".join(
            [
                "[mov,mp4,m4a,3gp,3g2,mj2 @ 0x7f8] Before avformat_find_stream_info() pos: 48",
                "[h264 @ 0x7f8] Format yuv420p chosen by get_format().",
                "[h264 @ 0x7f9] Format videotoolbox_vld chosen by get_format().",
                "[h264 @ 0x7f9] Reinit context to 640x368, pix_fmt: videotoolbox_vld",
                "frame=   72 fps=0.0 q=-0.0 Lsize=N/A time=00:00:03.00 bitrate=N/A",
            ]
        )
        summary = parse_vt_decode_log(log)
        with self.assertRaises(DiagnosticError):
            validate_vt_log(summary, expected_frames=72, label="vt-unbracketed")

    def test_compare_seek_frames_accepts_matching_nv12_vs_yuv420p(self) -> None:
        vt_log = "\n".join(
            [
                "[Parsed_showinfo_0 @ 0x1] n:   0 pts:  19200 pts_time:1.25   pos:123 fmt:nv12",
                "[Parsed_showinfo_0 @ 0x1] n:   1 pts:  19840 pts_time:1.29167 pos:456 fmt:nv12",
            ]
        )
        sw_log = "\n".join(
            [
                "[Parsed_showinfo_0 @ 0x2] n:   0 pts:  19200 pts_time:1.25   pos:123 fmt:yuv420p",
                "[Parsed_showinfo_0 @ 0x2] n:   1 pts:  19840 pts_time:1.29167 pos:456 fmt:yuv420p",
            ]
        )
        vt_frames = parse_showinfo_frames(vt_log)
        sw_frames = parse_showinfo_frames(sw_log)
        compare_seek_frames(vt_frames, sw_frames)
        self.assertEqual(vt_frames[0].pix_fmt, "nv12")

    def test_rejects_absent_or_reordered_or_mismatched_seek_frames(self) -> None:
        with self.assertRaises(DiagnosticError):
            compare_seek_frames([], [])

        reordered = [
            ShowInfoFrame(index=0, pts=20000, pts_time=1.30, pix_fmt="nv12"),
            ShowInfoFrame(index=1, pts=19200, pts_time=1.25, pix_fmt="nv12"),
        ]
        ordered = [
            ShowInfoFrame(index=0, pts=19200, pts_time=1.25, pix_fmt="yuv420p"),
            ShowInfoFrame(index=1, pts=20000, pts_time=1.30, pix_fmt="yuv420p"),
        ]
        with self.assertRaises(DiagnosticError):
            compare_seek_frames(reordered, ordered)

        mismatched = [
            ShowInfoFrame(index=0, pts=19200, pts_time=1.25, pix_fmt="nv12"),
            ShowInfoFrame(index=1, pts=20480, pts_time=1.33333, pix_fmt="nv12"),
        ]
        with self.assertRaises(DiagnosticError):
            compare_seek_frames(mismatched, ordered)


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    """Parse CLI arguments."""
    parser = argparse.ArgumentParser(
        description=(
            "Standalone local diagnostic for macOS FFmpeg H.264 VideoToolbox "
            "decode (videotoolbox_vld) and seek timing parity vs software decode."
        )
    )
    parser.add_argument(
        "--ffmpeg",
        default="ffmpeg",
        help="Explicit path or binary name for ffmpeg (default: ffmpeg).",
    )
    parser.add_argument(
        "--ffprobe",
        default="ffprobe",
        help="Explicit path or binary name for ffprobe (default: ffprobe).",
    )
    parser.add_argument(
        "--seek",
        type=float,
        default=DEFAULT_SEEK_SECONDS,
        help=f"Targeted seek timestamp in seconds (default: {DEFAULT_SEEK_SECONDS}).",
    )
    parser.add_argument(
        "--timeout",
        type=float,
        default=DEFAULT_TIMEOUT_SECONDS,
        help=f"Per-process timeout in seconds (default: {DEFAULT_TIMEOUT_SECONDS}).",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Emit diagnostic report as JSON.",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run built-in unit tests without invoking ffmpeg/ffprobe.",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    """CLI entrypoint."""
    args = parse_args(argv)
    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(
            TestVerifyVideoToolboxDecode
        )
        result = unittest.TextTestRunner(verbosity=2).run(suite)
        return 0 if result.wasSuccessful() else 1

    try:
        report = run_diagnostic(
            args.ffmpeg,
            args.ffprobe,
            seek_seconds=args.seek,
            timeout_s=args.timeout,
        )
    except DiagnosticError as exc:
        print(f"FAIL: {exc}", file=sys.stderr)
        return 1

    if args.json:
        print(json.dumps(asdict(report), indent=2))
    else:
        print(
            "OK: videotoolbox_vld selected by get_format(), "
            f"reinit={report.vt_reinit_dimensions}, "
            f"full_frames={report.vt_full_decoded_frames}, "
            f"seek={report.seek_seconds:.3f}s "
            f"frames={report.vt_seek_frames} (vt_fmt={report.vt_seek_pix_fmt}, "
            f"sw_fmt={report.sw_seek_pix_fmt}, "
            f"first_pts={report.first_seek_pts}@{report.first_seek_pts_time:.6f}s)"
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
