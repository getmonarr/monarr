#!/usr/bin/env python3
"""Assemble or verify an unsigned, host-native Monarr release set offline.

Use an empty, private output directory and trusted Cargo binaries, never a
service profile. Save manifest_sha256 separately if verifying without Cargo.
No executable from the output directory is ever run.
"""
import argparse
import fcntl
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import stat
import subprocess
import tempfile


PACKAGES = {
    "monarr": ("monarr",),
    "mycelium": ("myceliumd", "mycelium-renewald"),
    "monarrbt": ("monarrbt",),
    "monarr-storaged": ("monarr-storaged",),
}
PROGRAMS = {name: f"{package}/bin/{name}" for package, names in PACKAGES.items() for name in names}
# Review the journal and protocol ranges together with each new version.
VERSION = "0.1.4"
COMPATIBILITY = {
    "storage_protocol": 1,
    "storage_owners_per_pool": 1,
    "pool_journal": {"read": [1, 2, 3, 4], "write": [2, 4], "new": 2,
                     "protected_files": 4, "rollback_floor_after_protection": 4,
                     "requires_audited_upgrade": [3]},
    "mycelium_control": 1,
    "mycelium_transfer_journal": 1,
    "monarrbt_registry": 3,
}


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def directory(path, *, private):
    require(path.is_absolute() and ".." not in path.parts, "Use absolute physical paths without traversal")
    for part in (*reversed(path.parents), path):
        st = part.lstat()
        sticky = st.st_uid == 0 and st.st_mode & stat.S_ISVTX and part != path
        require(stat.S_ISDIR(st.st_mode) and st.st_uid in (0, os.getuid())
                and (not st.st_mode & 0o022 or sticky), "Unsafe directory or symlink in path")
        for marker in (".monarr-storage-pool", "payload.db"):
            try:
                (part / marker).lstat()
            except FileNotFoundError:
                continue
            raise ValueError("Keep packaging outside managed payloads and storage state")
    if private:
        require(st.st_uid == os.getuid() and stat.S_IMODE(st.st_mode) == 0o700,
                "Expected a dedicated private directory with mode 0700")
    return st.st_dev, st.st_ino


def native(header):
    # A renamed test script, foreign architecture or arbitrary data file
    # must not reach the version probe. The operator still has to trust it.
    machine = platform.machine()
    if platform.system() == "Darwin":
        cpu = {"x86_64": 0x1000007, "arm64": 0x100000C}.get(machine)
        return (header[:4] == b"\xcf\xfa\xed\xfe" and int.from_bytes(header[4:8], "little") == cpu
                and int.from_bytes(header[12:16], "little") == 2)
    if platform.system() == "Linux":
        cpu = {"x86_64": 62, "aarch64": 183}.get(machine)
        return (header[:7] == b"\x7fELF\x02\x01\x01" and int.from_bytes(header[18:20], "little") == cpu
                and int.from_bytes(header[16:18], "little") in (2, 3))
    return False


def stamp(st):
    return st.st_dev, st.st_ino, st.st_mode, st.st_size, st.st_mtime_ns, st.st_ctime_ns


def fingerprint(path, *, packaged=False, executable=True):
    before = path.lstat()
    require(stat.S_ISREG(before.st_mode) and before.st_size and before.st_uid in (0, os.getuid())
            and not before.st_mode & 0o7022, f"Unsafe file {path.name}")
    if packaged:
        require(before.st_nlink == 1 and before.st_uid == os.getuid()
                and stat.S_IMODE(before.st_mode) == (0o700 if executable else 0o600),
                f"Unexpected permissions or links on {path.name}")
    digest = hashlib.sha256()
    with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb") as stream:
        require(stamp(before) == stamp(os.fstat(stream.fileno())), "File replaced before reading")
        if executable:
            require(os.access(path, os.X_OK) and native(stream.peek(64)), f"Invalid native program {path.name}")
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(block)
        require(stamp(before) == stamp(os.fstat(stream.fileno())) == stamp(path.lstat()),
                "File changed during verification")
    return digest.hexdigest(), stamp(before)


def sources(folder):
    directory(folder, private=False)
    files = {name: fingerprint(folder / name) for name in PROGRAMS}
    # Cargo can hard-link one program to its deps entry. Never share a
    # program or even its bytes between two different product roles.
    require(len({checksum for checksum, _ in files.values()}) == len(files), "Duplicate program")
    return files


def probe(folder, inputs):
    with tempfile.TemporaryDirectory(prefix="monarr-version-", dir="/tmp") as work:
        def inspect(name, option):
            require(stamp((folder / name).lstat()) == inputs[name][1], "Program changed before version check")
            return subprocess.run([folder / name, option], cwd=work, timeout=90,
                                  env={"HOME": work, "TMPDIR": work, "PATH": "/usr/bin:/bin"},
                                  stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)

        for name in PROGRAMS:
            result = inspect(name, "--version")
            require(result.returncode == 0 and result.stdout == f"{name} {VERSION}\n".encode(),
                    f"Unexpected program or incompatible version for {name}")
        # Earlier builds also identify themselves as 0.1.4. Reject the
        # legacy broker before constructing a manifest claiming v4 support.
        help_text = inspect("monarr-storaged", "--help")
        require(help_text.returncode == 0 and any(
            line.split()[:1] == [b"seal-v3"] for line in help_text.stdout.splitlines()
        ), "Storage program lacks the v3 upgrade command")



def canonical(data):
    return (json.dumps(data, sort_keys=True, indent=2) + "\n").encode()


def sha(data):
    return hashlib.sha256(data).hexdigest()


def sums(entries):
    return "".join(f"{digest}  {name}\n" for name, digest in sorted(entries.items())).encode()


def metadata(hashes):
    host = f"{platform.system().lower()}-{platform.machine()}"
    release = dict(schema=1, version=VERSION, host=host, signed=False, compatibility=COMPATIBILITY)
    # A matching version number alone must never authorize a mixed set.
    release["set_sha256"] = sha(canonical(dict(release, executable_sha256=hashes)))
    content = {}
    manifests = {}
    for package, names in PACKAGES.items():
        programs = {name: hashes[name] for name in names}
        storage = {} if package == "monarr-storaged" else {"monarr-storaged": hashes["monarr-storaged"]}
        document = canonical(dict(release, package=package, executable_sha256=programs,
                                  shared_storage_sha256=storage))
        content[f"{package}/manifest.json"] = document
        content[f"{package}/SHA256SUMS"] = sums({"manifest.json": sha(document),
                                               **{f"bin/{k}": v for k, v in programs.items()}})
        manifests[package] = sha(document)
    content["manifest.json"] = canonical(dict(release, executable_sha256=hashes, package_sha256=manifests))
    content["SHA256SUMS"] = sums({**{PROGRAMS[k]: v for k, v in hashes.items()},
                                  **{k: sha(v) for k, v in content.items()}})
    return content


def check_tree(root, expected):
    # Regenerate all metadata. Never trust a path, version or compatibility
    # claim read from the bundle, even when its local checksum agrees.
    directories = {"": {*PACKAGES, "manifest.json", "SHA256SUMS"}}
    for package, names in PACKAGES.items():
        directories[package] = {"bin", "manifest.json", "SHA256SUMS"}
        directories[f"{package}/bin"] = set(names)
    observed = {}
    for folder, entries in directories.items():
        directory(root / folder, private=True)
        observed[folder] = stamp((root / folder).lstat())
        require(set(os.listdir(root / folder)) == entries, "Missing or unexpected bundle entry")
    hashes = {}
    for name, path in PROGRAMS.items():
        hashes[name], observed[path] = fingerprint(root / path, packaged=True)
    content = metadata(hashes)
    require(sha(content["manifest.json"]) == expected, "Bundle differs from trusted executable set")
    for path, data in content.items():
        digest, observed[path] = fingerprint(root / path, packaged=True, executable=False)
        require(digest == sha(data), "Bundle metadata or compatibility claim changed")
    require(all(stamp((root / path).lstat()) == prior for path, prior in observed.items()),
            "Release contents changed during verification")
    return hashes


def stage(folder, root, content, inputs):
    root.mkdir(mode=0o700)
    for package in PACKAGES:
        (root / package).mkdir(mode=0o700)
        (root / package / "bin").mkdir(mode=0o700)
    for name, path in PROGRAMS.items():
        with os.fdopen(os.open(folder / name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb") as src, \
                (root / path).open("xb") as dst:
            require(stamp(os.fstat(src.fileno())) == inputs[name][1], "Program changed before assembly")
            shutil.copyfileobj(src, dst, length=1024 * 1024)
            require(stamp(os.fstat(src.fileno())) == inputs[name][1], "Program changed while copying")
            os.fchmod(dst.fileno(), 0o700)
    for path, data in content.items():
        with (root / path).open("xb") as dst:
            dst.write(data)
            os.fchmod(dst.fileno(), 0o600)


def bundle(action, version, out_dir, *, bin_dir=None, trust_local_binaries=False, manifest_sha256=None):
    require(action in ("assemble", "verify") and version == VERSION, "Unsupported release or action")
    require((bin_dir is not None) == trust_local_binaries, "Pair --bin-dir with --trust-local-binaries")
    require(bin_dir is not None or (action == "verify" and manifest_sha256), "Missing trusted inputs")
    output_id = directory(out_dir, private=True)
    root = out_dir / f"monarr-v{VERSION}-{platform.system().lower()}-{platform.machine()}"
    lock = os.open(out_dir, os.O_DIRECTORY | os.O_NOFOLLOW | os.O_RDONLY)
    try:
        mode = fcntl.LOCK_SH if action == "verify" else fcntl.LOCK_EX
        fcntl.flock(lock, mode | fcntl.LOCK_NB)
        require(directory(out_dir, private=True) == output_id, "Output directory changed")
        entries = set(os.listdir(lock))
        create = action == "assemble" and not entries
        require(create or entries == {root.name}, "Expected an empty assembly directory or exactly one release")
        if bin_dir is not None:
            require(not (out_dir.is_relative_to(bin_dir) or bin_dir.is_relative_to(out_dir)),
                    "Keep inputs separate from output")
            inputs = sources(bin_dir)
            content = metadata({name: row[0] for name, row in inputs.items()})
            digest = sha(content["manifest.json"])
            require(manifest_sha256 in (None, digest), "Input programs differ from trusted release")
            manifest_sha256 = digest
            probe(bin_dir, inputs)

        def verify(path):
            if bin_dir is not None:
                require(sources(bin_dir) == inputs, "Input programs changed during packaging")
            hashes = check_tree(path, manifest_sha256)
            if bin_dir is not None:
                require(all(stamp((bin_dir / name).lstat()) == prior for name, (_, prior) in inputs.items()),
                        "Input programs changed during verification")
            require(directory(out_dir, private=True) == output_id, "Output directory changed")
            return hashes

        if create:
            with tempfile.TemporaryDirectory(dir=out_dir, prefix=".assemble-") as work:
                staged = Path(work) / root.name
                stage(bin_dir, staged, content, inputs)
                hashes = verify(staged)
                require(os.listdir(lock) == [Path(work).name], "Unexpected output during assembly")
                staged.rename(root)
        else:
            hashes = verify(root)
        require(os.listdir(lock) == [root.name], "Unexpected release directory contents")
        return dict(version=VERSION, release=root.name, created=create, signed=False,
                    executable_sha256=hashes, manifest_sha256=manifest_sha256)
    finally:
        os.close(lock)


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("action", choices=("assemble", "verify"))
    parser.add_argument("--version", required=True)
    parser.add_argument("--out-dir", type=Path, required=True)
    parser.add_argument("--bin-dir", type=Path)
    parser.add_argument("--trust-local-binaries", action="store_true",
                        help="Allow running the five trusted programs with --version and the broker with --help")
    parser.add_argument("--manifest-sha256", help="Previously recorded release manifest SHA-256")
    try:
        result = bundle(**vars(parser.parse_args()))
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        parser.error(str(error))
    print(json.dumps(result, sort_keys=True))


if __name__ == "__main__":
    main()
