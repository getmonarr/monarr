//! Linux resource ceilings for isolated child processes. Never apply them
//! to the daemon or a standalone, operator-initiated media conversion.
use anyhow::Result;
use rustix::process::{getrlimit, setrlimit, Resource, Rlimit};

pub fn apply(address_space_bytes: u64) -> Result<()> {
    for (resource, cap) in [(Resource::As, address_space_bytes), (Resource::Core, 0)] {
        let old = getrlimit(resource);
        let bound = cap
            .min(old.current.unwrap_or(cap))
            .min(old.maximum.unwrap_or(cap));
        setrlimit(
            resource,
            Rlimit {
                current: Some(bound),
                maximum: Some(bound),
            },
        )?;
    }
    Ok(())
}

#[cfg(feature = "native-speech")]
pub fn speech(model: &std::path::Path) -> Result<()> {
    let stem = model
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let name = stem.strip_prefix("ggml-").unwrap_or(stem);
    let mib = monarr_probe::decode::speech_memory_mib(name)
        .ok_or_else(|| anyhow::anyhow!("unsupported speech model"))?;
    // Virtual address space also covers the executable, allocator arenas,
    // mapped libraries and worker thread stacks.
    apply((mib + 1024) * 1024 * 1024)
}
