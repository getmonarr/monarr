#!/usr/bin/env python3
r"""Verify one local caption request through a disposable Monarr daemon.

Use a short clip with known speech and existing multilingual model weights.
Only a private copy of the input is catalogued. No helper programs or model
downloads are used. The output and database are discarded after verification.

    python3 scripts/verify_native_speech.py --binary /abs/monarr \
        --models /abs/models --media /abs/clip.mp4 --model base \
        --language en --expect "known words"
"""

import argparse
from contextlib import closing
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time

import verify_arr_backup as backup
from verify_feed_ui import compute_media_revision
import verify_subtitle_sync as subtitles
from verify_video_rescan import bearer_json


ITEM = "movie-native-speech"
FILE = "clip-native-speech"
# The server accepts these legacy spellings, and publishes canonical track codes.
ALIASES = {"in": "id", "iw": "he", "ji": "yi", "jw": "jv", "mo": "ro"}


def seed_clip(db_path, video):
    """Bind the same file identity and SHA-256 receipt the live worker checks."""
    size, dev, ino, digest, token = compute_media_revision(video)
    with closing(sqlite3.connect(db_path)) as db:
        # Avoid leaving a macOS SQLite shared-memory file before daemon startup.
        db.execute("PRAGMA locking_mode=EXCLUSIVE")
        db.execute("PRAGMA journal_mode=DELETE")
        db.execute("PRAGMA foreign_keys=ON")
        db.execute(
            """INSERT INTO catalog_items
               (id,kind,title,root_path,status,monitored,created_at,updated_at)
               VALUES (?, 'movie', 'Speech clip', ?, 'available', 0, ?, ?)""",
            (ITEM, str(video.parent), subtitles.TRACK_UPDATED_AT, subtitles.TRACK_UPDATED_AT),
        )
        db.execute(
            """INSERT INTO media_files (id,catalog_item_id,path,size_bytes,dev,ino,imported_at)
               VALUES (?,?,?,?,?,?,?)""",
            (FILE, ITEM, str(video), size, dev, ino, subtitles.TRACK_UPDATED_AT),
        )
        db.execute(
            "INSERT INTO media_file_revisions (media_file_id,sha256,stat_token) VALUES (?,?,?)",
            (FILE, digest, token),
        )
        db.commit()
    return digest


def words(text):
    return " ".join(re.findall(r"\w+", text.casefold()))


def sha256(path):
    digest = hashlib.sha256()
    with Path(path).open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.digest()


def verify(args, root):
    binary = backup.validate_environment(args.binary)
    port, token = backup.free_loopback_port(), secrets.token_hex(32)
    db_path = root / "data" / "monarr.db"
    cfg, movies = subtitles.write_subtitle_sync_config(root, port, token, db_path)
    home, tmp, cwd = root / "home", root / "tmp", root / "cwd"
    for folder in (home, tmp, cwd):
        folder.mkdir(mode=0o700)
    env = subtitles.build_private_env(tmp, home)
    env["MONARR_WHISPER_MODELS"] = str(args.models.resolve(strict=True))
    env["MONARR_SPEECH_BACKEND"] = args.backend
    # The optional FFmpeg fallback can also search fixed system directories.
    env["MONARR_CAPTION_FFMPEG"] = str(tmp / "no-executables" / "ffmpeg")
    secrets_to_hide = [token, str(db_path), str(home), str(tmp)]
    # The disposable configuration disables all helper consumers. Check that
    # the binary understands the processor choice before exercising the API.
    inventory = subprocess.run(
        [binary, "-c", str(cfg), "helper-check"],
        env=env, cwd=cwd, stdin=subprocess.DEVNULL, capture_output=True,
        check=True, timeout=30,
    )
    report = json.loads(inventory.stdout)
    assert not any(helper["enabled"] for helper in report["helpers"])
    runtime = report["runtime"]
    assert runtime["compiled"]["speech"], "binary lacks native speech"
    if args.backend == "metal":
        assert runtime["compiled"]["speech_metal"], "binary lacks Metal speech"
    assert runtime["environment"]["speech_backend"] == args.backend, "unexpected speech backend"
    subprocess.run(
        [binary, "-c", str(cfg), "db", "migrate"],
        env=env, cwd=cwd, stdin=subprocess.DEVNULL, capture_output=True,
        check=True, timeout=90,
    )
    video = movies / ("speech" + args.media.suffix.lower())
    shutil.copyfile(args.media, video)
    digest = seed_clip(db_path, video)
    language = ALIASES.get(args.language, args.language)
    sidecar = video.with_suffix(f".{language}.srt")

    def request(endpoint, payload=None):
        obj, _ = bearer_json(
            port, "GET" if payload is None else "POST", "/api/v1/subtitles/" + endpoint,
            token, secrets_to_hide, payload=payload,
        )
        return obj

    children = []
    proc = backup.start_monarr(binary, cfg, env, cwd, children)
    try:
        subtitles.wait_for_subtitles_module_running(proc, port, token, secrets_to_hide, timeout=60)
        endpoint = f"items/{ITEM}/tracks"
        tools = request(endpoint)["caption_tools"]
        if not tools["whisper"] or args.model not in tools["models"]:
            raise SystemExit("FAIL Missing native speech support or unavailable local model")
        started = time.monotonic()
        job = request("download", {
            "action": "transcribe_audio", "catalog_item_id": ITEM, "media_file_id": FILE,
            "model": args.model, "language": args.language, "audio_track": args.audio_track,
        })
        done = subtitles.poll_postprocess_job(
            port, token, job["id"], secrets_to_hide, timeout=args.timeout
        )
        elapsed = time.monotonic() - started
        if done["status"] != "succeeded":
            raise SystemExit(f"FAIL Speech job ended with status {done['status']}")
        result = done["result_json"]
        assert result["provider"] == "whisper" and result["language"] == language
        assert result["format"] == "srt" and result["path"] == str(sidecar)
        assert not sidecar.is_symlink() and sidecar.is_file()
        data = sidecar.read_bytes()
        if args.expect_srt is not None:
            assert args.expect_srt.read_bytes() == data, "published SRT differs from reference"
        cues = subtitles.parse_srt_cues(data.decode("utf-8"))
        assert cues, "no subtitle cues published"
        previous_end = 0
        for start, end, text in cues:
            assert previous_end <= start < end and text.strip(), "invalid or overlapping cue"
            previous_end = end
        transcript = " " + words(" ".join(text for _, _, text in cues)) + " "
        for expected in args.expect:
            assert f" {words(expected)} " in transcript, "expected speech was absent"

        [entry] = [f for f in request(endpoint)["files"] if f["media_file_id"] == FILE]
        [track] = [t for t in entry["tracks"] if t["id"] == result["track_id"]]
        assert track["provider"] == "whisper" and track["provider_sub_id"] == job["id"]
        assert track["path"] == str(sidecar) and track["size_bytes"] == len(data)
        assert track["sha256"] == hashlib.sha256(data).hexdigest()
        assert sha256(video) == digest
    finally:
        backup.stop_monarr(proc, children)
    if args.json:
        # Deliberately omit paths, job IDs, access tokens and subtitle text.
        print(json.dumps({
            "status": done["status"],
            "program_sha256": sha256(binary).hex(),
            "backend_requested": args.backend,
            "model": args.model,
            "language": language,
            "audio_track": args.audio_track,
            "helper_operations_enabled": any(h["enabled"] for h in report["helpers"]),
            "source_sha256": digest.hex(),
            "source_unchanged": True,
            "track_sha256": track["sha256"],
            "matches_reference_srt": True if args.expect_srt is not None else None,
            "expected_phrases_found": len(args.expect),
            "cues": len(cues),
            "last_ms": previous_end,
            "submission_to_observed_success_seconds": round(elapsed, 6),
        }, sort_keys=True))
        return
    unit = "cue" if len(cues) == 1 else "cues"
    print(
        f"PASS native speech ({args.backend}), {len(cues)} SRT {unit} through {previous_end} ms, "
        "track digest and unchanged source verified"
    )


def main():
    if not __debug__:
        raise SystemExit("Verification requires Python assertions. Remove -O or PYTHONOPTIMIZE.")
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("--binary", required=True, help="Absolute path to the Monarr executable")
    parser.add_argument("--models", required=True, type=Path, help="Local model directory")
    parser.add_argument("--media", required=True, type=Path, help="Short clip containing speech")
    parser.add_argument("--model", default="base")
    parser.add_argument(
        "--backend", choices=("auto", "cpu", "metal"), default="auto",
        help="Select the private worker backend. Metal requires an Apple Silicon Mac.",
    )
    parser.add_argument("--language", default="en")
    parser.add_argument("--audio-track", type=int, default=1)
    parser.add_argument("--expect", action="append", required=True, help="Known phrase, repeatable")
    parser.add_argument(
        "--expect-srt", type=Path,
        help="Also compare every byte of the published captions with an existing SRT",
    )
    parser.add_argument("--timeout", type=int, default=600, help="Job timeout in seconds")
    parser.add_argument(
        "--json", action="store_true",
        help="Print a machine-readable receipt with timing and digests, omitting paths and dialogue",
    )
    args = parser.parse_args()
    if not args.media.is_file() or not args.models.is_dir():
        parser.error("Provide a readable clip and local model directory")
    if args.expect_srt is not None and not args.expect_srt.is_file():
        parser.error("Provide a readable reference SRT")
    if not re.fullmatch("[a-z]{2}", args.language) or not 1 <= args.audio_track <= 64:
        parser.error("Use a two-letter language and a one-based audio track from 1 to 64")
    if args.timeout <= 0 or not all(words(value) for value in args.expect):
        parser.error("Provide a positive timeout and at least one word per expected phrase")
    os.umask(0o077)
    with tempfile.TemporaryDirectory(prefix="monarr-speech-") as tmp:
        verify(args, Path(tmp).resolve())


if __name__ == "__main__":
    sys.excepthook = backup.redacted_excepthook
    main()
