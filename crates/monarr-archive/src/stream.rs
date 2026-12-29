//! Private wire format between the isolated decoder and its parent. After
//! MAGIC, each member has a kind byte, big-endian u16 UTF-8 name length,
//! big-endian u64 payload length, name and exactly that many payload bytes.
//! Only END followed by EOF and a successful worker exit completes the set.

pub const OP: &str = "--stream-v1";
pub const RAR_OP: &str = "--rar-stream-v1";
pub const SEVEN_OP: &str = "--7z-stream-v1";
pub const ZIP_OP: &str = "--zip-stream-v1";
pub const FLAT_ZIP_OP: &str = "--flat-zip-stream-v1";
// ZIP discovery returns the magic, a big-endian u16 count, then one
// (strength byte, salt, two verifier bytes) tuple per encrypted member.
// The second call receives derived keys on stdin in that same order.
pub const AES_PLAN: &str = "--zip-aes-plan-v1";
pub const AES_OPEN: &str = "--zip-aes-open-v1";
pub const AES_MAGIC: &[u8; 8] = b"MNAE0001";
pub const AES_MAX_ENTRIES: usize = 128;
pub const AES_MAX_PLAN_BYTES: usize = AES_MAGIC.len() + 2 + AES_MAX_ENTRIES * (1 + 16 + 2);
pub const AES_MAX_KEY_BYTES: usize = AES_MAX_ENTRIES * 2 * 32;
pub const MAGIC: &[u8; 8] = b"MNAR0001";
pub const FILE: u8 = 1;
pub const DIR: u8 = 2;
pub const END: u8 = 0;
pub const MAX_METADATA: u64 = 4 << 20;
pub const MAX_BYTES: u64 = 64 << 30;
pub const MAX_ENTRIES: usize = 10_000;
pub const MAX_VOLUMES: usize = 128;

/// Shared by the native queue and isolated decoder. A bare .bz2 stream
/// has no archive inventory and is not necessarily a TAR.
pub fn is_bzip_tar(name: &str) -> bool {
    [".tar.bz2", ".tbz2", ".tbz", ".tb2"].iter().any(|suffix| {
        name.get(name.len().saturating_sub(suffix.len())..)
            .is_some_and(|tail| tail.eq_ignore_ascii_case(suffix))
    })
}

/// Zstandard is also used for individual files. Only an explicit TAR
/// suffix selects the TAR inventory and extraction policies.
pub fn is_zstd_tar(name: &str) -> bool {
    [".tar.zst", ".tar.zstd", ".tzst"].iter().any(|suffix| {
        name.get(name.len().saturating_sub(suffix.len())..)
            .is_some_and(|tail| tail.eq_ignore_ascii_case(suffix))
    })
}

/// Refuse to deliver keys to unrelated operations, including extraction by name.
pub fn aes_input(args: &[&str]) -> Option<usize> {
    let [action, op, file, rest @ ..] = args else {
        return None;
    };
    if !matches!(*action, AES_PLAN | AES_OPEN) || !crate::safe_leaf(file) {
        return None;
    }
    match (*op, rest) {
        (OP, []) if file.to_ascii_lowercase().ends_with(".zip") => Some(2),
        (ZIP_OP | FLAT_ZIP_OP, [count]) => multipart_request(op, file, count).map(|_| 2),
        _ => None,
    }
}

/// Only the parent chooses the private, one-based names. Never use a file
/// path from the archive to discover another volume.
pub fn volume_name(seed: u64, index: usize) -> String {
    format!("mv-{seed:016x}.part{index:04}.rar")
}

pub fn seven_volume_name(seed: u64, index: usize) -> String {
    format!("mv-{seed:016x}.part{index:04}.7z")
}

// A spanning ZIP uses offsets relative to individual disks. A ZIP split
// as raw bytes retains absolute offsets. Never guess between the two.
pub fn zip_volume_name(seed: u64, index: usize) -> String {
    format!("mv-{seed:016x}.part{index:04}.zip")
}

pub fn flat_zip_volume_name(seed: u64, index: usize) -> String {
    format!("mv-{seed:016x}.flat{index:04}.zip")
}

pub fn multipart_request(op: &str, first: &str, count: &str) -> Option<(u64, usize)> {
    let hex = first.strip_prefix("mv-")?.split_once('.')?.0;
    if hex.len() != 16 {
        return None;
    }
    let seed = u64::from_str_radix(hex, 16).ok()?;
    let expected = match op {
        RAR_OP => volume_name(seed, 1),
        SEVEN_OP => seven_volume_name(seed, 1),
        ZIP_OP => zip_volume_name(seed, 1),
        FLAT_ZIP_OP => flat_zip_volume_name(seed, 1),
        _ => return None,
    };
    let n: usize = count.parse().ok()?;
    (first == expected && (2..=MAX_VOLUMES).contains(&n) && count == n.to_string())
        .then_some((seed, n))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zip_requests_bind_layout_to_the_private_first_volume() {
        let disk = zip_volume_name(4, 1);
        let flat = flat_zip_volume_name(4, 1);
        assert_eq!(multipart_request(ZIP_OP, &disk, "2"), Some((4, 2)));
        assert_eq!(multipart_request(FLAT_ZIP_OP, &flat, "2"), Some((4, 2)));
        for (op, name) in [
            (ZIP_OP, flat),
            (FLAT_ZIP_OP, disk),
            (ZIP_OP, zip_volume_name(4, 2)),
            (FLAT_ZIP_OP, "../release.zip.001".into()),
        ] {
            assert!(multipart_request(op, &name, "2").is_none());
        }
        for n in ["0", "1", "02", "129"] {
            assert!(multipart_request(ZIP_OP, &zip_volume_name(4, 1), n).is_none());
        }
    }
}
