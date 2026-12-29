#!/usr/bin/env python3
"""Compatibility command for existing verifier installations."""
import os
from pathlib import Path
import sys

manifest = Path(__file__).resolve().parents[2] / "Cargo.toml"
if sys.argv[1:] == ["--self-test"]:
    args = ["test", "--locked", "--manifest-path", manifest, "-p", "xtask", "docs_parity::"]
else:
    args = ["run", "--locked", "--manifest-path", manifest, "-p", "xtask", "--", "docs-parity", *sys.argv[1:]]
os.execvp("cargo", ["cargo", *args])
