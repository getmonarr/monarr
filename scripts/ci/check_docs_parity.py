#!/usr/bin/env python3
"""CI gate checking documentation, CSP, toolchain, license, and script permission parity.

Invariants enforced:
  1. `SECURITY.md` documents the exact `CONTENT_SECURITY_POLICY_VALUE` constant from
     `crates/monarr-web/src/middleware.rs` (zero `'unsafe-inline'` drift) and documents
     Kubernetes `Secret` `subPath` + `defaultMode: 0400` mounting for `MONARR_VAULT_KEY_FILE`.
  2. `rust-toolchain.toml` (`channel = "1.99.1"`), root `Cargo.toml`, `crates/monarr-ui/Cargo.toml`,
     `tools/tear/Cargo.toml` (`rust-version = "1.99"`), and `Dockerfile` (`ARG RUST_VERSION=1.99.1`)
     remain aligned on the 1.99 toolchain series.
  3. `Dockerfile` contains zero `gosu` references (privilege drop uses `util-linux` `setpriv`),
     `THIRD_PARTY_NOTICES.md` exists and covers embedded globe binaries (`world_fiber.bin`,
     `world_land.bin`, `world_borders.bin`), and `docker/unraid/my-monarr.xml` is valid XML
     with zero false "zero GPL components" container claims.
  4. `CONTRIBUTING.md` documents `wasm-opt` + `wasm-split` without non-existent
     `MONARR_ALLOW_UNOPT_WASM`, and `CHANGELOG.md` does not advertise excised `bt-native`
     or `bt-public-bench` workspace feature flags.
  5. Every `scripts/**/*.sh` file has executable permissions (`+x`).
"""

import argparse
import os
import re
import stat
import sys
import tempfile
import unittest
import xml.etree.ElementTree as ET


REPO_ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))

CSP_CONST_RE = re.compile(
    r'pub(?:\s*\([^)]*\))?\s+const\s+CONTENT_SECURITY_POLICY_VALUE\s*:\s*&(?:\'static\s+)?str\s*=\s*"([^"]+)"\s*;',
    re.MULTILINE,
)


def extract_csp_constant(middleware_text: str) -> str:
    match = CSP_CONST_RE.search(middleware_text)
    if not match:
        raise ValueError(
            "Could not extract `pub[(crate)] const CONTENT_SECURITY_POLICY_VALUE: &str = \"...\";` "
            "from crates/monarr-web/src/middleware.rs"
        )
    return match.group(1)


def check_csp_parity(middleware_text: str, security_md_text: str) -> list[str]:
    errors = []
    try:
        csp = extract_csp_constant(middleware_text)
    except ValueError as exc:
        return [str(exc)]

    expected_token = f"`Content-Security-Policy: {csp}`"
    if expected_token not in security_md_text:
        errors.append(
            f"SECURITY.md does not match middleware.rs CONTENT_SECURITY_POLICY_VALUE.\n"
            f"  expected backtick-delimited token: {expected_token}"
        )
    if "style-src 'self' 'unsafe-inline'" in security_md_text:
        errors.append("SECURITY.md still advertises `style-src 'self' 'unsafe-inline'`")
    if "subPath" not in security_md_text or "0400" not in security_md_text:
        errors.append(
            "SECURITY.md must document Kubernetes Secret `subPath` + `defaultMode: 0400` for MONARR_VAULT_KEY_FILE"
        )
    return errors


def check_toolchain_parity(repo_root: str) -> list[str]:
    errors = []
    tc_path = os.path.join(repo_root, "rust-toolchain.toml")
    if not os.path.isfile(tc_path):
        return ["Missing rust-toolchain.toml at repository root"]

    tc_text = open(tc_path, "r", encoding="utf-8").read()
    m_tc = re.search(r'channel\s*=\s*"(\d+\.\d+)\.(\d+)"', tc_text)
    if not m_tc:
        return ["rust-toolchain.toml must pin an exact `channel = \"X.Y.Z\"`"]
    major_minor = m_tc.group(1)
    full_ver = f"{major_minor}.{m_tc.group(2)}"

    for required_tok in ("rustfmt", "clippy", "wasm32-unknown-unknown"):
        if required_tok not in tc_text:
            errors.append(f"rust-toolchain.toml is missing `{required_tok}`")

    for rel_manifest in ("Cargo.toml", "crates/monarr-ui/Cargo.toml", "tools/tear/Cargo.toml"):
        m_path = os.path.join(repo_root, rel_manifest)
        if not os.path.isfile(m_path):
            errors.append(f"Missing Cargo manifest: {rel_manifest}")
            continue
        m_text = open(m_path, "r", encoding="utf-8").read()
        m_rv = re.search(r'rust-version\s*=\s*"([^"]+)"', m_text)
        if not m_rv:
            errors.append(f"{rel_manifest} is missing `rust-version`")
        elif not (m_rv.group(1) == major_minor or m_rv.group(1) == full_ver):
            errors.append(
                f"{rel_manifest} rust-version={m_rv.group(1)!r} does not match rust-toolchain.toml ({major_minor})"
            )

    dockerfile_path = os.path.join(repo_root, "Dockerfile")
    if os.path.isfile(dockerfile_path):
        df_text = open(dockerfile_path, "r", encoding="utf-8").read()
        if f"ARG RUST_VERSION={full_ver}" not in df_text:
            errors.append(f"Dockerfile must declare `ARG RUST_VERSION={full_ver}` matching rust-toolchain.toml")
    else:
        errors.append("Missing Dockerfile")

    return errors


def check_container_and_license_parity(repo_root: str) -> list[str]:
    errors = []
    dockerfile_path = os.path.join(repo_root, "Dockerfile")
    if os.path.isfile(dockerfile_path):
        df_text = open(dockerfile_path, "r", encoding="utf-8").read()
        if re.search(r"\bgosu\b", df_text):
            errors.append("Dockerfile still references GPL-3.0 `gosu`; use `util-linux` `setpriv` instead")
        if "setpriv" not in df_text:
            errors.append("Dockerfile entrypoint must drop privileges via `setpriv`")

    notices_path = os.path.join(repo_root, "THIRD_PARTY_NOTICES.md")
    if not os.path.isfile(notices_path):
        errors.append("Missing THIRD_PARTY_NOTICES.md")
    else:
        notices_text = open(notices_path, "r", encoding="utf-8").read()
        for asset in ("world_fiber.bin", "world_land.bin", "world_borders.bin"):
            if asset not in notices_text:
                errors.append(f"THIRD_PARTY_NOTICES.md is missing provenance entry for `{asset}`")

    unraid_path = os.path.join(repo_root, "docker", "unraid", "my-monarr.xml")
    if not os.path.isfile(unraid_path):
        errors.append("Missing docker/unraid/my-monarr.xml")
    else:
        try:
            ET.parse(unraid_path)
        except ET.ParseError as exc:
            errors.append(f"docker/unraid/my-monarr.xml failed XML parse: {exc}")
        unraid_text = open(unraid_path, "r", encoding="utf-8").read()
        if "zero GPL components" in unraid_text:
            errors.append("docker/unraid/my-monarr.xml still contains inaccurate `zero GPL components` container claim")

    compose_path = os.path.join(repo_root, "docker-compose.yml")
    if os.path.isfile(compose_path):
        compose_text = open(compose_path, "r", encoding="utf-8").read()
        if "zero GPL components in image" in compose_text:
            errors.append("docker-compose.yml still contains inaccurate `zero GPL components in image` claim")

    return errors


def check_contributor_and_changelog_hygiene(repo_root: str) -> list[str]:
    errors = []
    contrib_path = os.path.join(repo_root, "CONTRIBUTING.md")
    if os.path.isfile(contrib_path):
        contrib_text = open(contrib_path, "r", encoding="utf-8").read()
        for tool in ("wasm-opt", "wasm-split"):
            if tool not in contrib_text:
                errors.append(f"CONTRIBUTING.md must document required Binaryen tool `{tool}`")
        if "MONARR_ALLOW_UNOPT_WASM" in contrib_text:
            errors.append("CONTRIBUTING.md must not advertise non-existent `MONARR_ALLOW_UNOPT_WASM`")
    else:
        errors.append("Missing CONTRIBUTING.md")

    changelog_path = os.path.join(repo_root, "CHANGELOG.md")
    if os.path.isfile(changelog_path):
        changelog_text = open(changelog_path, "r", encoding="utf-8").read()
        removal_markers = ("removed", "extracted", "excised", "dropped")
        for lineno, line in enumerate(changelog_text.splitlines(), 1):
            lowered = line.lower()
            if any(marker in lowered for marker in removal_markers):
                continue
            for excised in ("`bt-native`", "`bt-public-bench`"):
                if excised in line:
                    errors.append(
                        f"CHANGELOG.md:{lineno} advertises excised feature flag {excised} outside a removal note"
                    )
    else:
        errors.append("Missing CHANGELOG.md")

    return errors


def check_shell_scripts_executable(repo_root: str) -> list[str]:
    errors = []
    scripts_dir = os.path.join(repo_root, "scripts")
    if not os.path.isdir(scripts_dir):
        return ["Missing scripts/ directory"]
    for root, _, files in os.walk(scripts_dir):
        for fname in sorted(files):
            if not fname.endswith(".sh"):
                continue
            full_path = os.path.join(root, fname)
            rel_path = os.path.relpath(full_path, repo_root)
            mode = os.stat(full_path).st_mode
            if not (mode & (stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)):
                errors.append(f"{rel_path} is not executable (missing +x permission)")
    return errors


def run_all_checks(repo_root: str) -> list[str]:
    errors = []
    mw_path = os.path.join(repo_root, "crates", "monarr-web", "src", "middleware.rs")
    sec_path = os.path.join(repo_root, "SECURITY.md")
    if not os.path.isfile(mw_path):
        errors.append("Missing crates/monarr-web/src/middleware.rs")
    elif not os.path.isfile(sec_path):
        errors.append("Missing SECURITY.md")
    else:
        errors.extend(
            check_csp_parity(
                open(mw_path, "r", encoding="utf-8").read(),
                open(sec_path, "r", encoding="utf-8").read(),
            )
        )
    errors.extend(check_toolchain_parity(repo_root))
    errors.extend(check_container_and_license_parity(repo_root))
    errors.extend(check_contributor_and_changelog_hygiene(repo_root))
    errors.extend(check_shell_scripts_executable(repo_root))
    return errors


class _SelfTestSuite(unittest.TestCase):
    def test_csp_parity_detects_drift_and_passes_exact_match(self):
        mw = 'pub const CONTENT_SECURITY_POLICY_VALUE: &str = "default-src \'self\'; style-src \'self\'";'
        good_sec = (
            "Enforces `Content-Security-Policy: default-src 'self'; style-src 'self'` "
            "and Kubernetes Secret `subPath` with `defaultMode: 0400`."
        )
        self.assertEqual(check_csp_parity(mw, good_sec), [])

        drifted_sec = (
            "Enforces `Content-Security-Policy: default-src 'self'; style-src 'self' 'unsafe-inline'` "
            "and subPath 0400."
        )
        errs = check_csp_parity(mw, drifted_sec)
        self.assertTrue(any("CONTENT_SECURITY_POLICY_VALUE" in e for e in errs))
        self.assertTrue(any("unsafe-inline" in e for e in errs))

    def test_csp_extraction_accepts_pub_crate_visibility(self):
        mw = 'pub(crate) const CONTENT_SECURITY_POLICY_VALUE: &str = "default-src \'self\'";'
        self.assertEqual(extract_csp_constant(mw), "default-src 'self'")

    def test_changelog_flags_advertised_but_allows_removal_note(self):
        with tempfile.TemporaryDirectory() as tmp:
            with open(os.path.join(tmp, "CONTRIBUTING.md"), "w", encoding="utf-8") as fh:
                fh.write("wasm-opt wasm-split\n")
            cl = os.path.join(tmp, "CHANGELOG.md")
            with open(cl, "w", encoding="utf-8") as fh:
                fh.write("- Removed `bt-native` feature.\n")
            self.assertEqual(check_contributor_and_changelog_hygiene(tmp), [])
            with open(cl, "w", encoding="utf-8") as fh:
                fh.write("- Feature flags: `bt-native`, `bt-public-bench`.\n")
            self.assertEqual(len(check_contributor_and_changelog_hygiene(tmp)), 2)

    def test_shell_executable_bit_check_catches_non_executable_script(self):
        with tempfile.TemporaryDirectory() as tmp:
            sdir = os.path.join(tmp, "scripts")
            os.makedirs(sdir)
            bad_sh = os.path.join(sdir, "non_exec.sh")
            with open(bad_sh, "w", encoding="utf-8") as fh:
                fh.write("#!/bin/sh\n")
            os.chmod(bad_sh, 0o644)
            errs = check_shell_scripts_executable(tmp)
            self.assertEqual(len(errs), 1)
            self.assertIn("scripts/non_exec.sh", errs[0])
            os.chmod(bad_sh, 0o755)
            self.assertEqual(check_shell_scripts_executable(tmp), [])


def main() -> int:
    parser = argparse.ArgumentParser(description="Verify Monarr documentation, CSP, toolchain, and packaging parity")
    parser.add_argument("--repo-root", default=REPO_ROOT)
    parser.add_argument("--self-test", action="store_true", help="Run built-in unit self-tests")
    args = parser.parse_args()

    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(_SelfTestSuite)
        res = unittest.TextTestRunner(verbosity=2).run(suite)
        return 0 if res.wasSuccessful() else 1

    errors = run_all_checks(os.path.abspath(args.repo_root))
    if errors:
        for err in errors:
            print(f"DOCS_PARITY_ERROR: {err}", file=sys.stderr)
        return 1

    print("DOCS_PARITY_OK: CSP, toolchain, container license metadata, docs, and script permissions verified.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
