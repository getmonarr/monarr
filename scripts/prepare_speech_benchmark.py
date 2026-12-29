#!/usr/bin/env python3
"""Reproduce the public speech benchmark inputs from a pinned LibriSpeech subset.

Developer use only. Supply a local Parquet file, DuckDB for Python and a
Monarr binary. See docs/SPEECH_BENCHMARK.md for provenance and checksums.
"""

import argparse
import hashlib
from pathlib import Path
import subprocess
import tempfile
import wave


SUBSET = "4e69a06fa5edc90921e5e7e39a7084881f8b3ed9c805c574f4f39c6fde27c603"
CLIPS = {
    "short-human": ("128104", [0], 0, "799f78ed4beb4de7ceae3a809262d4ce242394342ccd1d58cef7d49dbc2def46"),
    "english30": ("128104", [4], 9600, "3145a462149def4d91ead603b2a52c264d2039db8c63452f8bd09a55531bc1c6"),
    "multi": ("128104", range(5, 12), 0, "0621a646b0b84488faec45893293f1dd48d0dd7571474d0a007bc5932c760e65"),
    "chapter": ("141231", range(33), 0, "6c955fb3ba6ae4ba689432a26e03e0cb38acc388cc2fd11f54c18dd205eff9f0"),
}


def decode(binary, folder, name, data):
    source = folder / (name + ".flac")
    dest = folder / (name + ".wav")
    source.write_bytes(data)
    subprocess.run(
        [binary, "media-export", source, dest, "--audio-track", "1"],
        cwd=folder, env={"PATH": "", "HOME": str(folder)},
        stdin=subprocess.DEVNULL, check=True, timeout=120,
    )
    with wave.open(str(dest), "rb") as f:
        if (f.getframerate(), f.getnchannels(), f.getsampwidth()) != (16000, 1, 2):
            raise SystemExit("Expected mono 16 kHz PCM16")
        return f.readframes(f.getnframes())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--parquet", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path, help="New directory for WAV/text pairs")
    args = parser.parse_args()
    try:
        import duckdb
    except ImportError:
        parser.error("Fixture preparation needs Python DuckDB. See docs/SPEECH_BENCHMARK.md")
    binary = args.binary.resolve(strict=True)
    if hashlib.sha256(args.parquet.read_bytes()).hexdigest() != SUBSET:
        parser.error("Expected the pinned LibriSpeech Parquet file")
    args.output.mkdir(mode=0o700)
    with tempfile.TemporaryDirectory() as temp, duckdb.connect(
        config={"threads": 1, "allow_unsigned_extensions": "false"}
    ) as db:
        for clip, (chapter, ids, silence, sha) in CLIPS.items():
            path = args.output / (clip + ".wav")
            words = []
            with wave.open(str(path), "wb") as out:
                out.setparams((1, 2, 16000, 0, "NONE", "not compressed"))
                for number in ids:
                    name = f"1272-{chapter}-{number:04d}"
                    text, data = db.execute(
                        "SELECT text, audio.bytes FROM read_parquet(?) WHERE id=?",
                        [str(args.parquet), name],
                    ).fetchone()
                    words.append(text)
                    out.writeframes(decode(binary, Path(temp), name, data))
                if silence:
                    out.writeframes(bytes(2 * silence))
                samples = out.getnframes()
            if hashlib.sha256(path.read_bytes()).hexdigest() != sha:
                raise SystemExit(f"Unexpected audio digest for {clip}")
            path.with_suffix(".txt").write_text(" ".join(words) + "\n", encoding="utf-8")
            print(f"{clip}  {samples / 16000:.3f} s  {sha}")


if __name__ == "__main__":
    main()
