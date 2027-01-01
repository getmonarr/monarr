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
