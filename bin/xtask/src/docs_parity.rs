//! Repository documentation and distribution invariants.
use anyhow::{ensure, Context, Result};
use quick_xml::{events::Event, Reader};
use regex::Regex;
use std::{fs, path::Path};

fn csp(middleware: &str, security: &str) -> Result<()> {
    let pattern = Regex::new(
        r#"pub(?:\s*\([^)]*\))?\s+const\s+CONTENT_SECURITY_POLICY_VALUE\s*:\s*&(?:'static\s+)?str\s*=\s*"([^"]+)"\s*;"#,
    )?;
    let found = pattern
        .captures(middleware)
        .context("Missing CSP constant")?;
    ensure!(
        security.contains(&format!("`Content-Security-Policy: {}`", &found[1]))
            && !security.contains("style-src 'self' 'unsafe-inline'"),
        "SECURITY.md CSP drift"
    );
    ensure!(
        security.contains("subPath") && security.contains("0400"),
        "Document Kubernetes vault key mount"
    );
    Ok(())
}

fn scripts(dir: &Path) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            scripts(&entry.path())?;
        }
        #[cfg(unix)]
        if entry.path().extension().is_some_and(|s| s == "sh") {
            use std::os::unix::fs::PermissionsExt;
            ensure!(
                entry.metadata()?.permissions().mode() & 0o111 != 0,
                "Missing executable bit on {}",
                entry.path().display()
            );
        }
    }
    Ok(())
}

fn unraid(xml: &str) -> Result<()> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().expand_empty_elements = true;
    let (mut depth, mut roots) = (0usize, 0);
    loop {
        match reader.read_event()? {
            Event::Start(e) => {
                if depth == 0 {
                    roots += 1;
                }
                for attr in e.attributes() {
                    attr?;
                }
                depth += 1;
            }
            Event::End(_) => depth = depth.checked_sub(1).context("Unexpected XML close")?,
            Event::Text(e) if depth == 0 => {
                ensure!(e.iter().all(u8::is_ascii_whitespace), "Unexpected XML text")
            }
            Event::Eof => break,
            _ => {}
        }
    }
    ensure!(depth == 0 && roots == 1, "Invalid Unraid document");
    Ok(())
}

fn changelog(text: &str) -> Result<()> {
    for (i, line) in text.lines().enumerate() {
        if ["removed", "extracted", "excised", "dropped"]
            .iter()
            .any(|w| line.to_lowercase().contains(w))
        {
            continue;
        }
        ensure!(
            !line.contains("`bt-native`") && !line.contains("`bt-public-bench`"),
            "Removed feature advertised in CHANGELOG.md at line {}",
            i + 1
        );
    }
    Ok(())
}

pub fn run(root: &Path) -> Result<()> {
    let read =
        |name: &str| fs::read_to_string(root.join(name)).with_context(|| format!("Reading {name}"));
    csp(
        &read("crates/monarr-web/src/middleware.rs")?,
        &read("SECURITY.md")?,
    )?;
    let tc = read("rust-toolchain.toml")?;
    let toolchain = tc.parse::<toml::Value>()?;
    let version = toolchain["toolchain"]["channel"]
        .as_str()
        .context("Missing Rust channel")?;
    ensure!(
        Regex::new(r"^\d+\.\d+\.\d+$")?.is_match(version),
        "Pin exact Rust toolchain"
    );
    let minor = version.rsplit_once('.').unwrap().0;
    for tool in ["rustfmt", "clippy", "wasm32-unknown-unknown"] {
        ensure!(tc.contains(tool), "Missing {tool}");
    }
    for name in [
        "Cargo.toml",
        "crates/monarr-ui/Cargo.toml",
        "tools/tear/Cargo.toml",
    ] {
        let manifest = read(name)?.parse::<toml::Value>()?;
        let pkg = manifest
            .get("workspace")
            .and_then(|w| w.get("package"))
            .or_else(|| manifest.get("package"))
            .context("Missing package")?;
        let rv = pkg
            .get("rust-version")
            .and_then(|v| v.as_str())
            .context("Missing rust-version")?;
        ensure!(
            rv == minor || rv == version,
            "Mismatched Rust version in {name}"
        );
    }
    let docker = read("Dockerfile")?;
    ensure!(
        docker.contains(&format!("ARG RUST_VERSION={version}")),
        "Docker toolchain mismatch"
    );
    ensure!(
        docker.contains(r#""/usr/local/bin/monarr", "container-init""#)
            && !Regex::new(r"\b(gosu|setpriv)\b")?.is_match(&docker),
        "Expected native container entrypoint"
    );
    let notices = read("THIRD_PARTY_NOTICES.md")?;
    for asset in ["world_fiber.bin", "world_land.bin", "world_borders.bin"] {
        ensure!(notices.contains(asset), "Missing provenance for {asset}");
    }
    let xml = read("docker/unraid/my-monarr.xml")?;
    unraid(&xml)?;
    ensure!(
        !xml.contains("zero GPL components")
            && !read("docker-compose.yml")?.contains("zero GPL components in image"),
        "Incorrect license claim"
    );
    let guide = read("CONTRIBUTING.md")?;
    ensure!(
        guide.contains("wasm-opt")
            && guide.contains("wasm-split")
            && !guide.contains("MONARR_ALLOW_UNOPT_WASM"),
        "Check Binaryen documentation"
    );
    changelog(&read("CHANGELOG.md")?)?;
    scripts(&root.join("scripts"))?;
    println!("DOCS_PARITY_OK");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn detects_drift() {
        let source =
            r#"pub(crate) const CONTENT_SECURITY_POLICY_VALUE: &str = "default-src 'self'";"#;
        assert!(csp(
            source,
            "`Content-Security-Policy: default-src 'self'` subPath 0400"
        )
        .is_ok());
        assert!(csp(source, "style-src 'self' 'unsafe-inline' subPath 0400").is_err());
        assert!(changelog("Removed `bt-native`").is_ok());
        assert!(changelog("Build `bt-native`").is_err());
        assert!(unraid("<Container><Name/></Container>").is_ok());
        assert!(unraid("<Container>").is_err());
    }
    #[cfg(unix)]
    #[test]
    fn checks_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("script.sh");
        fs::write(&path, "").unwrap();
        assert!(scripts(dir.path()).is_err());
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        scripts(dir.path()).unwrap();
    }
}
