//! Plan verification from explicit repository paths. No git discovery,
//! publication, deployment or remote verifier is part of this command.
use anyhow::{bail, ensure, Context, Result};
use std::collections::BTreeSet;
use std::env;
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const WASM: &str = "wasm32-unknown-unknown";
const BUILD_UI: &str = "scripts/build_ui_wasm.sh";
const UI_MANIFEST: &str = "crates/monarr-ui/Cargo.toml";
const GLOBE: &str = "crates/monarr-web/src/ui/globe.js";
const VERIFIER: &str = "scripts/monarr_pr_verifier.py";
const VERIFIER_TEST: &str = "scripts/test_monarr_pr_verifier.py";
const UNRAID: &str = "docker/unraid/my-monarr.xml";

fn cargo<'a>(verb: &'static str, args: &[&'a str]) -> Vec<&'a str> {
    let mut command = vec!["cargo", verb, "--locked", "--offline"];
    command.extend_from_slice(args);
    command
}

fn plan(files: &[String]) -> Result<Vec<Vec<&str>>> {
    let manifest = toml::from_str::<toml::Value>(include_str!("../../../Cargo.toml"))?;
    let members = manifest["workspace"]["members"]
        .as_array()
        .context("workspace members missing")?;
    let mut paths = BTreeSet::new();
    let mut libs = BTreeSet::new();
    for raw in files {
        let path = raw.strip_prefix("./").unwrap_or(raw);
        ensure!(
            !path.is_empty()
                && path.trim() == path
                && !path.contains(['\\', ':'])
                && !path.chars().any(char::is_control)
                && path.split('/').all(|p| !matches!(p, "" | "." | "..")),
            "expected a repository-relative file path"
        );
        paths.insert(path);
        if let Some(rest) = path.strip_prefix("crates/") {
            let (pkg, _) = rest.split_once('/').context("expected a crate file path")?;
            if pkg == "monarr-ui" {
                continue;
            }
            // Only exact workspace packages can become arguments. Never
            // forward a path, package pattern or arbitrary option to Cargo.
            let member = format!("crates/{pkg}");
            ensure!(
                (pkg.starts_with("monarr-") || pkg == "aprender-common")
                    && pkg.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
                    && members.iter().any(|v| v.as_str() == Some(&member)),
                "unknown workspace crate"
            );
            libs.insert(pkg);
        }
    }
    let under = |prefix: &str| paths.iter().any(|p| p.starts_with(prefix));
    let root = paths.contains("Cargo.toml") || paths.contains("Cargo.lock");
    let daemon = under("bin/monarr/");
    let nas = root || daemon || !libs.is_empty();
    let shared = ["monarr-core", "monarr-kernel", "monarr-db"]
        .iter()
        .any(|p| libs.contains(p));
    let clients = root
        || [
            "monarr-clients",
            "monarr-metainfo",
            "monarr-storage",
            "monarr-core",
        ]
        .iter()
        .any(|p| libs.contains(p));
    let transition_web = paths.contains("bin/monarr/src/transition.rs");
    let transition =
        libs.remove("monarr-transition") || transition_web || libs.contains("monarr-db");
    let build = under("crates/monarr-ui/")
        || [
            BUILD_UI,
            "scripts/monarr_css.rs",
            "scripts/monarr_js.rs",
            "scripts/monarr_wasm.rs",
            GLOBE,
        ]
        .iter()
        .any(|p| paths.contains(p));
    let dist = build
        || under("crates/monarr-web/src/ui/")
        || paths.contains("crates/monarr-web/ui_bundle.rs")
        || paths.contains("crates/monarr-web/build.rs");
    let globe_tests = under("crates/monarr-ui/src/bin/monarr-globe/")
        || under("crates/monarr-web/src/ui/world_")
        || paths.contains(UI_MANIFEST)
        || paths.contains("crates/monarr-ui/Cargo.lock");
    let mut checks = Vec::new();

    if under("docker/assistant/") {
        checks.push(vec![
            "python3",
            "-m",
            "unittest",
            "discover",
            "-s",
            "docker/assistant",
            "-p",
            "test_*.py",
            "-v",
        ]);
    }
    if paths.contains(VERIFIER) || paths.contains(VERIFIER_TEST) {
        checks.push(vec!["python3", "-m", "py_compile", VERIFIER]);
        checks.push(vec!["python3", "-m", "unittest", VERIFIER_TEST, "-v"]);
    }
    if paths.contains(UNRAID) {
        checks.push(vec![
            "python3",
            "-c",
            "import xml.etree.ElementTree as ET; ET.parse('docker/unraid/my-monarr.xml')",
        ]);
    }
    if paths.contains(GLOBE) {
        checks.push(vec!["node", "--check", GLOBE]);
    }
    if globe_tests {
        // The geometry tests use the real map files. WASM Clippy checks
        // their types but cannot exercise the parser or route assertions.
        checks.push(cargo(
            "test",
            &["--manifest-path", UI_MANIFEST, "--bin", "monarr-globe"],
        ));
    }
    if dist {
        checks.push(cargo(
            "clippy",
            &[
                "--manifest-path",
                UI_MANIFEST,
                "--target",
                WASM,
                "--all-targets",
                "--",
                "-D",
                "warnings",
            ],
        ));
        if build {
            checks.push(vec!["bash", BUILD_UI]);
        }
    }
    if dist || paths.contains("bin/xtask/src/bundle.rs") {
        checks.push(cargo("run", &["-p", "xtask", "--", "bundle"]));
    }
    if dist && !shared && !libs.contains("monarr-web") {
        // Web and shared-library changes already run the full web tests.
        checks.push(cargo(
            "test",
            &[
                "-p",
                "monarr-web",
                "--lib",
                "--",
                "wasm_ui_bundle_and_csp_invariants_hold",
                "wasm_spa_routes_and_assets_serve_with_gzip_etag_and_csp",
                "precompressed_assets_and_security_headers_work",
                "w2b_globe_hash_validation_and_immutable_asset_cache",
            ],
        ));
    }
    for (enabled, package) in [
        (transition, "monarr-transition"),
        (clients, "monarr-clients"),
    ] {
        if enabled {
            checks.push(cargo(
                "clippy",
                &["-p", package, "--all-targets", "--", "-D", "warnings"],
            ));
            checks.push(cargo("test", &["-p", package]));
            if package == "monarr-transition" && transition_web {
                checks.push(cargo("test", &["-p", "monarr-web", "--lib", "transition"]));
            }
        }
    }
    if root || daemon {
        checks.push(cargo("check", &["--workspace", "--tests"]));
    }
    if shared {
        libs.insert("monarr-web");
    }
    let queue = under("crates/monarr-clients/src/usenet_queue")
        || under("crates/monarr-usenet/")
        || paths.contains("crates/monarr-clients/Cargo.toml");
    if queue {
        libs.insert("monarr-clients");
    }
    if !libs.is_empty() {
        let mut args = Vec::new();
        for package in libs {
            args.extend(["-p", package]);
        }
        args.push("--lib");
        if queue {
            args.extend(["--features", "monarr-clients/protocol-fixture"]);
        }
        checks.push(cargo("test", &args));
    }
    if shared || daemon {
        checks.push(cargo("test", &["--bin", "monarr"]));
    }
    if nas {
        checks.push(cargo(
            "clippy",
            &[
                "-p",
                "monarr",
                "--no-default-features",
                "--features",
                "nas-mediacenter",
                "--bins",
                "--",
                "-D",
                "warnings",
            ],
        ));
    }
    if under("docs/arr-rebuild/") || paths.contains("bin/xtask/src/coverage.rs") {
        checks.push(cargo("run", &["-p", "xtask", "--", "coverage"]));
    }
    if under("bin/xtask/") {
        checks.push(cargo("test", &["-p", "xtask"]));
    }
    if checks.is_empty() {
        checks.push(cargo("check", &["--workspace"]));
    }
    Ok(checks)
}

fn target_dir(root: &Path, wasm: bool) -> PathBuf {
    let shared = env::var_os("CARGO_TARGET_DIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    if !wasm {
        return shared.unwrap_or_else(|| root.join("target"));
    }
    if let Some(dir) = env::var_os("CARGO_WASM_TARGET_DIR").filter(|s| !s.is_empty()) {
        return dir.into();
    }
    if let Some(dir) = shared {
        let sibling = dir.with_file_name("target-wasm");
        return if sibling.is_dir() { sibling } else { dir };
    }
    root.join("target-wasm")
}

fn execute_check(root: &Path, argv: &[&str], stdout: Stdio) -> Result<()> {
    let mut command = Command::new(argv[0]);
    command
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(stdout)
        .current_dir(root)
        .env("CARGO_NET_OFFLINE", "true")
        .env(
            "CARGO_TARGET_DIR",
            target_dir(
                root,
                argv.contains(&UI_MANIFEST) || argv.contains(&BUILD_UI),
            ),
        );
    if argv.starts_with(&["cargo", "test"]) {
        for name in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ] {
            command.env_remove(name);
        }
    }
    let mut bypass = env::var("NO_PROXY")
        .or_else(|_| env::var("no_proxy"))
        .unwrap_or_default();
    for host in ["127.0.0.1", "localhost"] {
        if !bypass.split(',').any(|s| s.trim() == host) {
            if !bypass.is_empty() {
                bypass.push(',');
            }
            bypass.push_str(host);
        }
    }
    command.env("NO_PROXY", &bypass).env("no_proxy", bypass);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    eprintln!("Running {}", serde_json::to_string(argv)?);
    let mut child = command
        .spawn()
        .with_context(|| format!("starting {}", argv[0]))?;
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            ensure!(status.success(), "local check exited with {status}");
            return Ok(());
        }
        if start.elapsed() >= Duration::from_secs(600) {
            // The child is still unreaped, so its private process group
            // cannot have been reused by an unrelated command.
            #[cfg(unix)]
            if let Some(group) = i32::try_from(child.id())
                .ok()
                .filter(|id| *id > 1)
                .and_then(rustix::process::Pid::from_raw)
            {
                let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
            }
            let _ = child.kill();
            child.wait()?;
            bail!("local check exceeded 600 seconds");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn run(files: &[String], execute: bool) -> Result<()> {
    let checks = plan(files)?;
    if !execute {
        println!("{}", serde_json::to_string_pretty(&checks)?);
        return Ok(());
    }
    ensure!(!files.is_empty(), "pass changed file paths to --run");
    let root = env::current_dir()?;
    ensure!(
        root.join("bin/xtask/Cargo.toml").is_file() && root.join("Cargo.toml").is_file(),
        "run from the Monarr workspace root"
    );
    for argv in checks {
        execute_check(&root, &argv, Stdio::inherit())?;
    }
    Ok(())
}

// Never include a fixture here that can skip on missing binaries or credentials.
const SCENARIOS: &[(&str, &str)] = &[
    (
        "monarr-archive",
        "repairs_truncated_tail_and_refuses_unverified_replacement",
    ),
    (
        "monarr-archive",
        "verifies_shorter_copy_and_reconstructs_damaged_prefix_before_replacement",
    ),
    (
        "monarr-archive",
        "swapped_sources_support_reuse_but_must_be_unique_and_unchanged",
    ),
    (
        "monarr-clients",
        "lost_reply_never_resubmits_and_recovers_by_marker",
    ),
    (
        "monarr-clients",
        "verified_handoff_never_falls_back_to_a_directory_on_mode_change",
    ),
    (
        "monarr-clients",
        "replay_holds_disk_pressure_and_rolls_back_changed_demand_without_learning",
    ),
    (
        "monarr-db",
        "torrent_receipt_survives_restart_and_rolls_back_both_projections",
    ),
    (
        "monarr-kernel",
        "mixed_saturation_preserves_active_work_and_drains_by_age_and_priority",
    ),
    (
        "monarr-usenet",
        "live_file_order_changes_dispatch_without_replaying_admitted_articles",
    ),
    (
        "monarr-usenet",
        "parity_holds_preserve_payload_and_leave_one_index_or_smallest_volume",
    ),
    (
        "monarr-web",
        "usenet_compat_disconnected_caller_does_not_cancel_or_unbound_write",
    ),
];

fn passed_once(log: &str, scenario: &str) -> bool {
    // An ignored test and a passing namesake are still ambiguous.
    let mut results = log.lines().filter_map(|line| {
        let (path, result) = line.strip_prefix("test ")?.split_once(" ... ")?;
        (path.rsplit("::").next() == Some(scenario)).then_some(result)
    });
    results.next() == Some("ok") && results.next().is_none()
}

pub fn chaos(execute: bool) -> Result<()> {
    let mut argv = cargo(
        "test",
        &["--lib", "--features", "monarr-clients/protocol-fixture"],
    );
    for package in SCENARIOS.iter().map(|s| s.0).collect::<BTreeSet<_>>() {
        argv.extend(["-p", package]);
    }
    argv.extend(["--", "--format=pretty", "--color=never"]);
    argv.extend(SCENARIOS.iter().map(|s| s.1));
    if !execute {
        println!("{}", serde_json::to_string_pretty(&[argv])?);
        return Ok(());
    }
    let root = env::current_dir()?;
    ensure!(
        root.join("bin/xtask/Cargo.toml").is_file(),
        "run from the Monarr workspace root"
    );
    let mut output = tempfile::tempfile()?;
    let result = execute_check(&root, &argv, output.try_clone()?.into());
    output.rewind()?;
    let mut log = String::new();
    output.take(1 << 20).read_to_string(&mut log)?;
    if let Err(err) = result {
        eprintln!("{log}");
        return Err(err);
    }
    // Cargo succeeds with zero matching tests after a rename. Never treat a
    // missing, ambiguous or ignored fixture as recovery evidence.
    for &(_, name) in SCENARIOS {
        ensure!(
            passed_once(&log, name),
            "missing or ambiguous result for {name}"
        );
    }
    println!("{}", serde_json::json!({"passed": SCENARIOS}));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_changes_include_the_optional_adapter_tests() -> Result<()> {
        for path in [
            "crates/monarr-usenet/src/compat.rs",
            "crates/monarr-clients/src/usenet_queue/tests.rs",
        ] {
            let files = [path.into()];
            let checks = plan(&files)?;
            assert!(checks.iter().any(|args| args.contains(&"--lib")
                && args.contains(&"monarr-clients")
                && args.contains(&"monarr-clients/protocol-fixture")));
        }
        Ok(())
    }

    #[test]
    fn ordinary_builds_do_not_enable_protocol_fixture_feature() -> Result<()> {
        let bin_manifest =
            toml::from_str::<toml::Value>(include_str!("../../../bin/monarr/Cargo.toml"))?;
        let usenet_features = bin_manifest["features"]["usenet"]
            .as_array()
            .context("bin/monarr usenet feature missing")?;
        assert!(usenet_features
            .iter()
            .any(|v| v.as_str() == Some("dep:monarr-clients")));
        assert!(!usenet_features.iter().any(|v| matches!(
            v.as_str(),
            Some("monarr-clients/usenet" | "monarr-clients/protocol-fixture")
        )));

        let dev_features = bin_manifest["dev-dependencies"]["monarr-clients"]["features"]
            .as_array()
            .context("bin/monarr dev-dependencies monarr-clients features missing")?;
        assert!(dev_features
            .iter()
            .any(|v| v.as_str() == Some("protocol-fixture")));

        let clients_manifest = toml::from_str::<toml::Value>(include_str!(
            "../../../crates/monarr-clients/Cargo.toml"
        ))?;
        let clients_features = clients_manifest["features"]
            .as_table()
            .context("monarr-clients features missing")?;
        assert!(!clients_features.contains_key("usenet"));
        assert_eq!(
            clients_features
                .get("protocol-fixture")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>()),
            Some(vec!["dep:monarr-usenet"])
        );

        let daemon_files = ["bin/monarr/src/main.rs".into()];
        let daemon_checks = plan(&daemon_files)?;
        assert!(!daemon_checks.iter().flatten().any(|arg| {
            arg.contains("protocol-fixture") || arg.contains("monarr-clients/usenet")
        }));
        Ok(())
    }

    #[test]
    fn skipped_or_ambiguous_chaos_scenarios_do_not_pass() {
        let ok = "test tests::repair ... ok\n";
        assert!(passed_once(ok, "repair"));
        assert!(!passed_once(&ok.repeat(2), "repair"));
        assert!(!passed_once(
            &format!("{ok}test other::repair ... ignored, requires a tool\n"),
            "repair"
        ));
        assert!(!passed_once(
            "test tests::repair ... ignored\ntest tests::other_repair ... ok",
            "repair"
        ));
    }

    #[test]
    fn shared_changes_keep_client_transition_and_nas_gates_once() -> Result<()> {
        let files = [
            "crates/monarr-db/src/lib.rs",
            "crates/monarr-core/src/lib.rs",
            "crates/monarr-web/src/lib.rs",
            "Cargo.lock",
            "Cargo.lock",
        ]
        .map(String::from);
        let checks = plan(&files)?;
        for pkg in ["monarr-transition", "monarr-clients"] {
            assert!(checks.contains(&cargo(
                "clippy",
                &["-p", pkg, "--all-targets", "--", "-D", "warnings"]
            )));
            assert!(checks.contains(&cargo("test", &["-p", pkg])));
        }
        assert!(checks.contains(&cargo(
            "test",
            &[
                "-p",
                "monarr-core",
                "-p",
                "monarr-db",
                "-p",
                "monarr-web",
                "--lib"
            ]
        )));
        assert!(checks.contains(&cargo("test", &["--bin", "monarr"])));
        assert!(checks.contains(&cargo("check", &["--workspace", "--tests"])));
        assert!(checks.last().unwrap().contains(&"nas-mediacenter"));
        assert_eq!(checks.iter().collect::<BTreeSet<_>>().len(), checks.len());
        Ok(())
    }

    #[test]
    fn ui_build_precedes_cap_and_does_not_trigger_client_gates() -> Result<()> {
        let files = ["crates/monarr-ui/styles/test.css".to_owned()];
        let checks = plan(&files)?;
        assert!(checks[0].contains(&WASM));
        assert_eq!(checks[1], ["bash", BUILD_UI]);
        assert_eq!(checks[2], cargo("run", &["-p", "xtask", "--", "bundle"]));
        assert!(checks[3].contains(&"precompressed_assets_and_security_headers_work"));
        assert!(checks[3].contains(&"w2b_globe_hash_validation_and_immutable_asset_cache"));
        assert_eq!(checks.len(), 4);
        let globe = [GLOBE.to_owned()];
        assert_eq!(plan(&globe)?[0], ["node", "--check", GLOBE]);
        for path in [
            "crates/monarr-web/ui_bundle.rs",
            "crates/monarr-web/build.rs",
        ] {
            let paths = [path.to_owned()];
            let dist = plan(&paths)?;
            assert!(dist.contains(&checks[2]));
            assert!(dist.contains(&cargo("test", &["-p", "monarr-web", "--lib"])));
            assert!(!dist.contains(&checks[3]));
            assert!(!dist.contains(&checks[1]));
        }
        Ok(())
    }

    #[test]
    fn globe_fixtures_run_on_the_host_and_both_budgets_run_once() -> Result<()> {
        let bundle = cargo("run", &["-p", "xtask", "--", "bundle"]);
        let host = cargo(
            "test",
            &["--manifest-path", UI_MANIFEST, "--bin", "monarr-globe"],
        );
        for (file, rebuild, test) in [
            (
                "crates/monarr-ui/src/bin/monarr-globe/network.rs",
                true,
                true,
            ),
            ("crates/monarr-ui/Cargo.lock", true, true),
            ("crates/monarr-web/src/ui/world_fiber.bin", false, true),
            (
                "crates/monarr-web/src/ui/dist/monarr_globe_bg.wasm",
                false,
                false,
            ),
            ("bin/xtask/src/bundle.rs", false, false),
        ] {
            let files = [file.to_owned(), "bin/xtask/src/bundle.rs".to_owned()];
            let checks = plan(&files)?;
            assert_eq!(checks.contains(&host), test, "{file}");
            assert_eq!(
                checks.iter().any(|c| c.contains(&BUILD_UI)),
                rebuild,
                "{file}"
            );
            assert_eq!(checks.iter().filter(|c| **c == bundle).count(), 1, "{file}");
        }
        Ok(())
    }

    #[test]
    fn patched_speech_dependency_uses_workspace_checks() -> Result<()> {
        let changes = ["crates/aprender-common/src/lib.rs".into()];
        let checks = plan(&changes)?;
        assert!(checks.contains(&cargo("test", &["-p", "aprender-common", "--lib"])));
        assert!(checks.last().unwrap().contains(&"nas-mediacenter"));
        Ok(())
    }

    #[test]
    fn unknown_packages_and_ambiguous_paths_cannot_supply_arguments() -> Result<()> {
        for bad in [
            "../Cargo.toml",
            "/tmp/file",
            "crates/--workspace/file",
            "crates/monarr-*/file",
            "crates/monarr-unknown/x",
            "crates/aprender-unknown/x",
            "crates//src",
            "bin/../Cargo.toml",
        ] {
            assert!(plan(&[bad.into()]).is_err());
        }
        let files = ["docs/a;rm -rf.txt".into()];
        assert_eq!(plan(&files)?, [cargo("check", &["--workspace"])]);
        assert!(run(&[], true).is_err());
        Ok(())
    }
}
