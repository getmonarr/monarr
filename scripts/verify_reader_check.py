#!/usr/bin/env python3
"""Offline CLI verification for `monarr reader-check --input <file>`."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import stat
import struct
import subprocess
import sys
import tempfile
import zipfile
import zlib

PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"
COMMAND_TIMEOUT_SECS = 30

SENTINELS = (
    "MONARR_SENTINEL_EPUB_CONTENT_9F3A",
    "MONARR_SENTINEL_XML_BODY_7B2C",
    "MONARR_SENTINEL_PDF_BODY_4E8D",
    "MONARR_SENTINEL_COMICINFO_1A5F",
)


class VerificationError(AssertionError):
    """Raised when a verification assertion fails."""


def make_rgb_png(
    width: int, height: int, pixels: list[tuple[int, int, int]]
) -> tuple[bytes, str]:
    """Build a deterministic 8-bit RGB PNG and return (png_bytes, rgba_sha256)."""
    if len(pixels) != width * height:
        raise ValueError(f"expected {width * height} pixels, got {len(pixels)}")

    raw_scanlines = bytearray()
    rgba_bytes = bytearray()
    for y in range(height):
        raw_scanlines.append(0)  # Filter type 0 (None)
        for x in range(width):
            r, g, b = pixels[y * width + x]
            raw_scanlines.extend((r, g, b))
            rgba_bytes.extend((r, g, b, 255))

    def chunk(tag: bytes, data: bytes) -> bytes:
        body = tag + data
        crc = zlib.crc32(body) & 0xFFFFFFFF
        return struct.pack(">I", len(data)) + body + struct.pack(">I", crc)

    ihdr = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    idat = zlib.compress(bytes(raw_scanlines), level=6)
    png_bytes = (
        PNG_SIGNATURE
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", idat)
        + chunk(b"IEND", b"")
    )
    rgba_sha256 = hashlib.sha256(bytes(rgba_bytes)).hexdigest()
    return png_bytes, rgba_sha256


def make_xhtml(title: str, body_text: str) -> bytes:
    """Build a strict-XML XHTML document without DTD/DOCTYPE."""
    doc = (
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<html xmlns="http://www.w3.org/1999/xhtml">\n'
        f"  <head><title>{title}</title></head>\n"
        f"  <body><p>{body_text}</p></body>\n"
        "</html>\n"
    )
    return doc.encode("utf-8")


def write_zip(path: Path, entries: list[tuple[str, bytes]]) -> None:
    """Write entries in exact caller-supplied central directory order."""
    with zipfile.ZipFile(path, mode="w", compression=zipfile.ZIP_DEFLATED) as zf:
        for name, data in entries:
            zinfo = zipfile.ZipInfo(name)
            zinfo.compress_type = (
                zipfile.ZIP_STORED if name == "mimetype" else zipfile.ZIP_DEFLATED
            )
            zf.writestr(zinfo, data)


def build_valid_epub(path: Path) -> list[dict[str, object]]:
    """Generate a valid EPUB with scrambled archive order and ordered spine."""
    container_xml = (
        b'<?xml version="1.0" encoding="UTF-8"?>\n'
        b'<container version="1.0" '
        b'xmlns="urn:oasis:names:tc:opendocument:xmlns:container">\n'
        b"  <rootfiles>\n"
        b'    <rootfile full-path="OEBPS/content.opf" '
        b'media-type="application/oebps-package+xml"/>\n'
        b"  </rootfiles>\n"
        b"</container>\n"
    )
    content_opf = (
        b'<?xml version="1.0" encoding="UTF-8"?>\n'
        b'<package version="3.0" xmlns="http://www.idpf.org/2007/opf">\n'
        b"  <manifest>\n"
        b'    <item id="ch10" href="chap10.xhtml" media-type="application/xhtml+xml"/>\n'
        b'    <item id="ch2" href="chap2.xhtml" media-type="application/xhtml+xml"/>\n'
        b'    <item id="ch1" href="chap1.xhtml" media-type="application/xhtml+xml"/>\n'
        b"  </manifest>\n"
        b"  <spine>\n"
        b'    <itemref idref="ch1"/>\n'
        b'    <itemref idref="ch2"/>\n'
        b'    <itemref idref="ch10"/>\n'
        b"  </spine>\n"
        b"</package>\n"
    )
    ch1_bytes = make_xhtml("Chapter 1", "Page one content")
    ch2_bytes = make_xhtml("Chapter 2", "Page two content")
    ch10_bytes = make_xhtml("Chapter 10", "Page ten content")
    entries = [
        ("mimetype", b"application/epub+zip"),
        ("OEBPS/chap10.xhtml", ch10_bytes),
        ("OEBPS/chap2.xhtml", ch2_bytes),
        ("OEBPS/chap1.xhtml", ch1_bytes),
        ("OEBPS/content.opf", content_opf),
        ("META-INF/container.xml", container_xml),
    ]
    write_zip(path, entries)
    return [
        {
            "idref": "ch1",
            "path": "OEBPS/chap1.xhtml",
            "media_type": "application/xhtml+xml",
            "bytes": len(ch1_bytes),
            "sha256": hashlib.sha256(ch1_bytes).hexdigest(),
        },
        {
            "idref": "ch2",
            "path": "OEBPS/chap2.xhtml",
            "media_type": "application/xhtml+xml",
            "bytes": len(ch2_bytes),
            "sha256": hashlib.sha256(ch2_bytes).hexdigest(),
        },
        {
            "idref": "ch10",
            "path": "OEBPS/chap10.xhtml",
            "media_type": "application/xhtml+xml",
            "bytes": len(ch10_bytes),
            "sha256": hashlib.sha256(ch10_bytes).hexdigest(),
        },
    ]


def build_valid_cbz(
    path: Path, comic_info: bytes | None = None
) -> list[dict[str, object]]:
    """Generate a valid CBZ with pages 1, 2, 10 in scrambled central dir order."""
    p1_bytes, p1_sha = make_rgb_png(
        2, 2, [(10, 20, 30), (40, 50, 60), (70, 80, 90), (100, 110, 120)]
    )
    p2_bytes, p2_sha = make_rgb_png(
        3,
        2,
        [
            (15, 25, 35),
            (45, 55, 65),
            (75, 85, 95),
            (105, 115, 125),
            (135, 145, 155),
            (165, 175, 185),
        ],
    )
    p10_bytes, p10_sha = make_rgb_png(
        2, 3, [(5, 15, 25), (35, 45, 55), (65, 75, 85), (95, 105, 115), (125, 135, 145), (155, 165, 175)]
    )

    # Scrambled central directory order: 10, 1, 2
    entries: list[tuple[str, bytes]] = [
        ("page10.png", p10_bytes),
        ("page1.png", p1_bytes),
        ("page2.png", p2_bytes),
    ]
    if comic_info is not None:
        entries.insert(0, ("ComicInfo.xml", comic_info))

    write_zip(path, entries)
    return [
        {
            "path": "page1.png",
            "format": "png",
            "width": 2,
            "height": 2,
            "encoded_bytes": len(p1_bytes),
            "decoded_rgba_bytes": 2 * 2 * 4,
            "rgba_sha256": p1_sha,
        },
        {
            "path": "page2.png",
            "format": "png",
            "width": 3,
            "height": 2,
            "encoded_bytes": len(p2_bytes),
            "decoded_rgba_bytes": 3 * 2 * 4,
            "rgba_sha256": p2_sha,
        },
        {
            "path": "page10.png",
            "format": "png",
            "width": 2,
            "height": 3,
            "encoded_bytes": len(p10_bytes),
            "decoded_rgba_bytes": 2 * 3 * 4,
            "rgba_sha256": p10_sha,
        },
    ]


def build_negative_archives(neg_dir: Path, valid_cbz: Path) -> list[tuple[str, Path]]:
    """Create negative test fixtures covering all required failure modes."""
    fixtures: list[tuple[str, Path]] = []

    container_xml = (
        b'<?xml version="1.0" encoding="UTF-8"?>\n'
        b'<container version="1.0" '
        b'xmlns="urn:oasis:names:tc:opendocument:xmlns:container">\n'
        b"  <rootfiles>\n"
        b'    <rootfile full-path="OEBPS/content.opf" '
        b'media-type="application/oebps-package+xml"/>\n'
        b"  </rootfiles>\n"
        b"</container>\n"
    )

    # 1. Missing EPUB spine target
    missing_spine_epub = neg_dir / "missing_spine_target.epub"
    missing_spine_opf = (
        b'<?xml version="1.0" encoding="UTF-8"?>\n'
        b'<package version="3.0" xmlns="http://www.idpf.org/2007/opf">\n'
        b"  <manifest>\n"
        b'    <item id="ch1" href="chap1.xhtml" media-type="application/xhtml+xml"/>\n'
        b"  </manifest>\n"
        b"  <spine>\n"
        b'    <itemref idref="ch1"/>\n'
        b'    <itemref idref="missing_target"/>\n'
        b"  </spine>\n"
        b"</package>\n"
    )
    write_zip(
        missing_spine_epub,
        [
            ("mimetype", b"application/epub+zip"),
            ("META-INF/container.xml", container_xml),
            ("OEBPS/content.opf", missing_spine_opf),
            ("OEBPS/chap1.xhtml", make_xhtml("Ch 1", SENTINELS[0])),
        ],
    )
    fixtures.append(("missing_epub_spine_target", missing_spine_epub))

    # 2. Malformed XML
    malformed_xml_epub = neg_dir / "malformed_xml.epub"
    malformed_opf = (
        b'<?xml version="1.0" encoding="UTF-8"?>\n'
        b'<package version="3.0" xmlns="http://www.idpf.org/2007/opf">\n'
        b"  <manifest>\n"
        b'    <item id="ch1" href="chap1.xhtml" media-type="application/xhtml+xml"/>\n'
        b"  </manifest>\n"
        b"  <spine>\n"
        b'    <itemref idref="ch1"/>\n'
        b"  </spine>\n"
        b"</package>\n"
    )
    malformed_xhtml = (
        b'<?xml version="1.0" encoding="UTF-8"?>\n'
        b'<html xmlns="http://www.w3.org/1999/xhtml">\n'
        b"  <body><p>"
        + SENTINELS[1].encode("utf-8")
        + b"</body>\n</html>\n"
    )
    write_zip(
        malformed_xml_epub,
        [
            ("mimetype", b"application/epub+zip"),
            ("META-INF/container.xml", container_xml),
            ("OEBPS/content.opf", malformed_opf),
            ("OEBPS/chap1.xhtml", malformed_xhtml),
        ],
    )
    fixtures.append(("malformed_xml", malformed_xml_epub))

    # 3. Missing declared CBZ page via existing validator contract
    p1_bytes, _ = make_rgb_png(2, 2, [(1, 2, 3), (4, 5, 6), (7, 8, 9), (10, 11, 12)])
    p2_bytes, _ = make_rgb_png(2, 2, [(2, 3, 4), (5, 6, 7), (8, 9, 10), (11, 12, 13)])
    p3_bytes, _ = make_rgb_png(2, 2, [(3, 4, 5), (6, 7, 8), (9, 10, 11), (12, 13, 14)])

    missing_declared_cbz = neg_dir / "missing_declared_page.cbz"
    comic_info = (
        b'<?xml version="1.0" encoding="UTF-8"?>\n'
        b"<ComicInfo>\n"
        + f"  <Title>{SENTINELS[3]}</Title>\n".encode("utf-8")
        + b"  <PageCount>4</PageCount>\n"
        b"</ComicInfo>\n"
    )
    write_zip(
        missing_declared_cbz,
        [
            ("ComicInfo.xml", comic_info),
            ("page1.png", p1_bytes),
            ("page2.png", p2_bytes),
            ("page3.png", p3_bytes),
        ],
    )
    fixtures.append(("missing_declared_cbz_page", missing_declared_cbz))

    # 4. Truncated PNG
    truncated_png_cbz = neg_dir / "truncated_png.cbz"
    truncated_png = p2_bytes[: max(12, len(p2_bytes) // 2)]
    write_zip(
        truncated_png_cbz,
        [
            ("page1.png", p1_bytes),
            ("page2.png", truncated_png),
        ],
    )
    fixtures.append(("truncated_png", truncated_png_cbz))

    # 5. Duplicate normalized names
    duplicate_names_cbz = neg_dir / "duplicate_normalized_names.cbz"
    write_zip(
        duplicate_names_cbz,
        [
            ("Pages/page1.png", p1_bytes),
            ("pages/page1.png", p2_bytes),
        ],
    )
    fixtures.append(("duplicate_normalized_names", duplicate_names_cbz))

    # 6. Unsafe paths
    unsafe_paths_cbz = neg_dir / "unsafe_paths.cbz"
    write_zip(
        unsafe_paths_cbz,
        [
            ("page1.png", p1_bytes),
            ("../escape.png", p2_bytes),
        ],
    )
    fixtures.append(("unsafe_paths", unsafe_paths_cbz))

    # 7. Unsupported PDF
    unsupported_pdf = neg_dir / "unsupported.pdf"
    unsupported_pdf.write_bytes(
        b"%PDF-1.4\n% " + SENTINELS[2].encode("utf-8") + b"\n%%EOF\n"
    )
    fixtures.append(("unsupported_pdf", unsupported_pdf))

    # 8. Symlink to valid archive
    symlink_cbz = neg_dir / "symlink_target.cbz"
    os.symlink(valid_cbz, symlink_cbz)
    fixtures.append(("symlink", symlink_cbz))

    return fixtures


def make_isolated_env(env_home: Path) -> dict[str, str]:
    """Construct a minimal offline environment with no real config or user DB."""
    return {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "LC_ALL": "C",
        "LANG": "C",
        "HOME": str(env_home),
        "XDG_CONFIG_HOME": str(env_home / "xdg_config"),
        "XDG_DATA_HOME": str(env_home / "xdg_data"),
        "XDG_STATE_HOME": str(env_home / "xdg_state"),
        "XDG_CACHE_HOME": str(env_home / "xdg_cache"),
    }


def run_reader_check(
    binary: Path, input_path: Path, cwd: Path, env: dict[str, str]
) -> subprocess.CompletedProcess[str]:
    """Invoke `monarr reader-check --input <file>` strictly offline."""
    return subprocess.run(
        [str(binary), "reader-check", "--input", str(input_path)],
        cwd=str(cwd),
        env=env,
        capture_output=True,
        text=True,
        timeout=COMMAND_TIMEOUT_SECS,
        check=False,
    )


def assert_no_stray_state(cwd: Path, env_home: Path, context: str) -> None:
    """Verify no config, DB, or daemon state files were written."""
    cwd_entries = list(cwd.iterdir())
    if cwd_entries:
        raise VerificationError(
            f"{context}: stray files written to fresh cwd: {[p.name for p in cwd_entries]}"
        )
    home_entries = list(env_home.rglob("*"))
    if home_entries:
        raise VerificationError(
            f"{context}: stray files written to isolated HOME/XDG: {[str(p) for p in home_entries]}"
        )


def _stat_tuple(st: os.stat_result) -> tuple[int, int, int, int, int]:
    return (st.st_dev, st.st_ino, st.st_mtime_ns, st.st_size, stat.S_IFMT(st.st_mode))


def capture_input_snapshot(path: Path) -> dict[str, object]:
    """Capture pre-command metadata and content hash for regular files and symlinks."""
    lstat_res = os.lstat(path)
    snapshot: dict[str, object] = {
        "lstat": _stat_tuple(lstat_res),
        "is_symlink": stat.S_ISLNK(lstat_res.st_mode),
    }
    if snapshot["is_symlink"]:
        snapshot["readlink"] = os.readlink(path)
        target_stat = os.stat(path)
        snapshot["target_stat"] = _stat_tuple(target_stat)
        snapshot["target_sha256"] = hashlib.sha256(path.read_bytes()).hexdigest()
    else:
        snapshot["sha256"] = hashlib.sha256(path.read_bytes()).hexdigest()
    return snapshot


def assert_input_unchanged(
    path: Path, pre: dict[str, object], label: str
) -> None:
    """Assert pre/post inode, mtime_ns, size, and content hash are identical."""
    post_lstat = _stat_tuple(os.lstat(path))
    if post_lstat != pre["lstat"]:
        raise VerificationError(
            f"{label}: input lstat metadata changed (pre={pre['lstat']}, post={post_lstat})"
        )
    if pre["is_symlink"]:
        post_readlink = os.readlink(path)
        if post_readlink != pre["readlink"]:
            raise VerificationError(
                f"{label}: symlink target changed (pre={pre['readlink']!r}, post={post_readlink!r})"
            )
        post_target_stat = _stat_tuple(os.stat(path))
        if post_target_stat != pre["target_stat"]:
            raise VerificationError(
                f"{label}: symlink target stat changed (pre={pre['target_stat']}, post={post_target_stat})"
            )
        post_target_sha = hashlib.sha256(path.read_bytes()).hexdigest()
        if post_target_sha != pre["target_sha256"]:
            raise VerificationError(
                f"{label}: symlink target content hash changed"
            )
    else:
        post_sha = hashlib.sha256(path.read_bytes()).hexdigest()
        if post_sha != pre["sha256"]:
            raise VerificationError(
                f"{label}: input content hash changed"
            )


def verify_source_identity(payload: dict[str, object], archive_path: Path, label: str) -> None:
    """Assert exact source_sha256 and ensure no inode/mtime or raw paths leak in JSON."""
    expected_sha256 = hashlib.sha256(archive_path.read_bytes()).hexdigest()
    digest = payload.get("source_sha256")
    if not isinstance(digest, str) or digest != expected_sha256:
        raise VerificationError(
            f"{label}: source_sha256 mismatch (expected {expected_sha256}, got {digest!r})"
        )

    forbidden_keys = {
        "source",
        "ino",
        "inode",
        "source_inode",
        "mtime",
        "mtime_ns",
        "mtime_secs",
        "modified_at",
        "raw_path",
        "input_path",
    }
    present_forbidden = forbidden_keys.intersection(payload.keys())
    if present_forbidden:
        raise VerificationError(
            f"{label}: forbidden metadata/path keys in JSON: {sorted(present_forbidden)}"
        )

    serialized = json.dumps(payload)
    for raw_fragment in (str(archive_path), str(archive_path.parent)):
        if raw_fragment in serialized:
            raise VerificationError(
                f"{label}: raw filesystem path leaked in JSON: {raw_fragment!r}"
            )


def verify_positive_epub(
    payload: dict[str, object], expected_resources: list[dict[str, object]]
) -> None:
    """Assert EPUB success JSON fields and exact spine resource paths and sha256."""
    if payload.get("rootfile_path") != "OEBPS/content.opf":
        raise VerificationError(
            f"epub: rootfile_path mismatch (got {payload.get('rootfile_path')!r})"
        )
    if payload.get("spine_count") != len(expected_resources):
        raise VerificationError(
            f"epub: spine_count mismatch (expected {len(expected_resources)}, got {payload.get('spine_count')!r})"
        )
    if payload.get("resource_count") != len(expected_resources):
        raise VerificationError(
            f"epub: resource_count mismatch (expected {len(expected_resources)}, got {payload.get('resource_count')!r})"
        )

    resources = payload.get("resources")
    if not isinstance(resources, list) or len(resources) != len(expected_resources):
        raise VerificationError(
            f"epub: expected {len(expected_resources)} resources, got {resources!r}"
        )

    for idx, (actual, expected) in enumerate(zip(resources, expected_resources)):
        if not isinstance(actual, dict):
            raise VerificationError(f"epub: resource[{idx}] is not an object: {actual!r}")
        for key in ("idref", "path", "media_type", "bytes", "sha256"):
            actual_val = actual.get(key)
            if isinstance(actual_val, bool) and key == "bytes":
                raise VerificationError(f"epub: resource[{idx}].bytes must be int, got bool")
            if actual_val != expected[key]:
                raise VerificationError(
                    f"epub: resource[{idx}].{key} mismatch "
                    f"(expected {expected[key]!r}, got {actual_val!r})"
                )


def verify_positive_cbz(
    payload: dict[str, object], expected_pages: list[dict[str, object]], label: str = "cbz"
) -> None:
    """Assert CBZ success JSON fields, natural reading order, and decoded RGBA digests."""
    if payload.get("page_count") != len(expected_pages):
        raise VerificationError(
            f"{label}: page_count mismatch (expected {len(expected_pages)}, got {payload.get('page_count')!r})"
        )
    expected_total_encoded = sum(int(p["encoded_bytes"]) for p in expected_pages)
    if payload.get("total_encoded_bytes") != expected_total_encoded:
        raise VerificationError(
            f"{label}: total_encoded_bytes mismatch "
            f"(expected {expected_total_encoded}, got {payload.get('total_encoded_bytes')!r})"
        )
    expected_total_rgba = sum(int(p["decoded_rgba_bytes"]) for p in expected_pages)
    if payload.get("total_decoded_rgba_bytes") != expected_total_rgba:
        raise VerificationError(
            f"{label}: total_decoded_rgba_bytes mismatch "
            f"(expected {expected_total_rgba}, got {payload.get('total_decoded_rgba_bytes')!r})"
        )

    pages = payload.get("pages")
    if not isinstance(pages, list) or len(pages) != len(expected_pages):
        raise VerificationError(
            f"{label}: expected {len(expected_pages)} pages, got {pages!r}"
        )

    for idx, (actual, expected) in enumerate(zip(pages, expected_pages)):
        if not isinstance(actual, dict):
            raise VerificationError(f"{label}: page[{idx}] is not an object: {actual!r}")
        for key in (
            "path",
            "format",
            "width",
            "height",
            "encoded_bytes",
            "decoded_rgba_bytes",
            "rgba_sha256",
        ):
            actual_val = actual.get(key)
            if isinstance(actual_val, bool):
                raise VerificationError(f"{label}: page[{idx}].{key} must not be bool")
            if actual_val != expected[key]:
                raise VerificationError(
                    f"{label}: page[{idx}].{key} mismatch "
                    f"(expected {expected[key]!r}, got {actual_val!r})"
                )


def assert_positive_result(
    proc: subprocess.CompletedProcess[str], label: str, expected_kind: str
) -> dict[str, object]:
    """Ensure positive invocation succeeded and emitted strict expected JSON fields."""
    if proc.returncode != 0:
        raise VerificationError(
            f"{label}: expected exit 0, got {proc.returncode}; stderr={proc.stderr!r}; stdout={proc.stdout!r}"
        )
    try:
        payload = json.loads(proc.stdout)
    except json.JSONDecodeError as exc:
        raise VerificationError(
            f"{label}: stdout is not valid JSON: {exc}; stdout={proc.stdout!r}"
        ) from exc
    if not isinstance(payload, dict):
        raise VerificationError(f"{label}: expected JSON object, got {type(payload).__name__}")
    for flag in ("ok", "read_only", "offline"):
        if payload.get(flag) is not True:
            raise VerificationError(f"{label}: expected {flag}=true, got {payload.get(flag)!r}")
    if payload.get("kind") != expected_kind:
        raise VerificationError(
            f"{label}: expected kind={expected_kind!r}, got {payload.get('kind')!r}"
        )
    return payload


def assert_negative_result(
    proc: subprocess.CompletedProcess[str], label: str
) -> None:
    """Ensure negative invocation exited nonzero without success/library output or content leakage."""
    if proc.returncode == 0:
        raise VerificationError(
            f"{label}: expected nonzero exit, got 0; stdout={proc.stdout!r}"
        )

    combined = f"{proc.stdout}\n{proc.stderr}"
    for sentinel in SENTINELS:
        if sentinel in combined:
            raise VerificationError(
                f"{label}: archive content sentinel leaked into output: {sentinel}"
            )

    for forbidden_key in ('"library"', '"catalog_items"', '"media_files"', '"linear_resources"', '"resources"', '"pages"'):
        if forbidden_key in proc.stdout:
            raise VerificationError(
                f"{label}: unexpected success/library output token {forbidden_key} in stdout: {proc.stdout!r}"
            )

    stripped = proc.stdout.strip()
    if stripped.startswith("{"):
        try:
            parsed = json.loads(stripped)
        except json.JSONDecodeError:
            parsed = None
        if isinstance(parsed, dict):
            for flag in ("ok", "valid", "success", "ready"):
                if parsed.get(flag) is True:
                    raise VerificationError(
                        f"{label}: negative case returned {flag}=true: {proc.stdout!r}"
                    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Verify `monarr reader-check --input <file>` strictly offline."
    )
    parser.add_argument(
        "--binary",
        required=True,
        help="Absolute path to the compiled monarr binary.",
    )
    args = parser.parse_args(argv)

    binary = Path(args.binary)
    if not binary.is_absolute():
        raise SystemExit(f"--binary must be an absolute path: {binary}")
    if not binary.is_file() or not os.access(binary, os.X_OK):
        raise SystemExit(f"--binary is not an executable file: {binary}")

    with tempfile.TemporaryDirectory(prefix="monarr-reader-check-") as tmp:
        root = Path(tmp)
        os.chmod(root, 0o700)
        fixtures_dir = root / "fixtures"
        neg_dir = root / "negative"
        env_home = root / "isolated_home"
        fixtures_dir.mkdir(mode=0o700)
        neg_dir.mkdir(mode=0o700)
        env_home.mkdir(mode=0o700)
        env = make_isolated_env(env_home)

        epub_path = fixtures_dir / "valid_sample.epub"
        expected_epub_resources = build_valid_epub(epub_path)

        cbz_path = fixtures_dir / "valid_sample.cbz"
        expected_cbz_pages = build_valid_cbz(cbz_path)

        cbz_comicinfo_path = fixtures_dir / "valid_comicinfo_control.cbz"
        matching_comic_info = (
            b'<?xml version="1.0" encoding="UTF-8"?>\n'
            b"<ComicInfo>\n"
            b"  <Title>Valid ComicInfo Control</Title>\n"
            b"  <PageCount>3</PageCount>\n"
            b"</ComicInfo>\n"
        )
        expected_cbz_comicinfo_pages = build_valid_cbz(
            cbz_comicinfo_path, comic_info=matching_comic_info
        )

        # Positive EPUB check
        epub_cwd = root / "cwd_epub"
        epub_cwd.mkdir(mode=0o700)
        epub_pre = capture_input_snapshot(epub_path)
        epub_proc = run_reader_check(binary, epub_path, epub_cwd, env)
        assert_input_unchanged(epub_path, epub_pre, "positive_epub")
        epub_payload = assert_positive_result(epub_proc, "positive_epub", "epub")
        verify_positive_epub(epub_payload, expected_epub_resources)
        verify_source_identity(epub_payload, epub_path, "positive_epub")
        assert_no_stray_state(epub_cwd, env_home, "positive_epub")
        print("PASS positive_epub")

        # Positive CBZ check (plain)
        cbz_cwd = root / "cwd_cbz"
        cbz_cwd.mkdir(mode=0o700)
        cbz_pre = capture_input_snapshot(cbz_path)
        cbz_proc = run_reader_check(binary, cbz_path, cbz_cwd, env)
        assert_input_unchanged(cbz_path, cbz_pre, "positive_cbz")
        cbz_payload = assert_positive_result(cbz_proc, "positive_cbz", "cbz")
        verify_positive_cbz(cbz_payload, expected_cbz_pages, "positive_cbz")
        verify_source_identity(cbz_payload, cbz_path, "positive_cbz")
        assert_no_stray_state(cbz_cwd, env_home, "positive_cbz")
        print("PASS positive_cbz")

        # Positive CBZ check (matching ComicInfo.xml PageCount control)
        cbz_ci_cwd = root / "cwd_cbz_comicinfo"
        cbz_ci_cwd.mkdir(mode=0o700)
        cbz_ci_pre = capture_input_snapshot(cbz_comicinfo_path)
        cbz_ci_proc = run_reader_check(binary, cbz_comicinfo_path, cbz_ci_cwd, env)
        assert_input_unchanged(cbz_comicinfo_path, cbz_ci_pre, "positive_cbz_comicinfo")
        cbz_ci_payload = assert_positive_result(
            cbz_ci_proc, "positive_cbz_comicinfo", "cbz"
        )
        verify_positive_cbz(
            cbz_ci_payload, expected_cbz_comicinfo_pages, "positive_cbz_comicinfo"
        )
        verify_source_identity(
            cbz_ci_payload, cbz_comicinfo_path, "positive_cbz_comicinfo"
        )
        assert_no_stray_state(cbz_ci_cwd, env_home, "positive_cbz_comicinfo")
        print("PASS positive_cbz_comicinfo")

        # Negative checks
        for name, fixture_path in build_negative_archives(neg_dir, cbz_path):
            case_cwd = root / f"cwd_{name}"
            case_cwd.mkdir(mode=0o700)
            neg_pre = capture_input_snapshot(fixture_path)
            proc = run_reader_check(binary, fixture_path, case_cwd, env)
            assert_input_unchanged(fixture_path, neg_pre, f"negative_{name}")
            assert_negative_result(proc, name)
            assert_no_stray_state(case_cwd, env_home, name)
            print(f"PASS negative_{name}")

    print("ALL reader-check verifications passed.")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except VerificationError as exc:
        print(f"FAIL: {exc}", file=sys.stderr)
        raise SystemExit(1)
