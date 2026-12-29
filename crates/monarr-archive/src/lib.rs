//! Restricted helpers for the isolated Usenet worker. No codec receives an
//! output path. Only the parent creates and publishes files in the library.
use anyhow::{bail, ensure, Result};
use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

mod bzip;
pub mod confinement;
mod deflate;
#[cfg(all(
    target_os = "linux",
    target_endian = "little",
    any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "riscv64"
    )
))]
mod linux_sandbox;
#[cfg(all(
    target_os = "linux",
    not(all(
        target_endian = "little",
        any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "riscv64"
        )
    ))
))]
mod linux_sandbox {
    use super::*;
    pub(super) fn sidecar_supported() -> Result<bool> {
        Ok(false)
    }
    pub(super) fn restrict(_: &Path, _: bool) -> Result<()> {
        bail!("native Linux archive sandbox unavailable on this architecture")
    }
    pub(super) fn probe(dir: &Path, repair: bool) -> Result<()> {
        restrict(dir, repair)
    }
}
mod parity;
pub use parity::{Par2Description, Par2Fingerprint, Par2Hasher};
mod parts;
mod rar_entries;
mod seven_zip;
pub mod stream;
mod tar_entries;
mod xz;
mod zip_entries;
mod zstandard;

use stream::{MAX_BYTES, MAX_ENTRIES};
const MAX_NAMES: usize = stream::MAX_METADATA as usize;

fn safe_leaf(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 255
        && s.trim() == s
        && !s.starts_with(['.', '-', '@'])
        && !s.contains(['/', '\\', ':', '*', '?', '[', ']'])
        && !s.chars().any(char::is_control)
}

#[cfg(unix)]
fn scratch() -> Result<std::path::PathBuf> {
    use rustix::process::{geteuid, getrlimit, setrlimit, Resource, Rlimit};
    use std::os::unix::fs::MetadataExt;
    let dir = std::env::current_dir()?;
    let meta = dir.symlink_metadata()?;
    let private = dir
        .file_name()
        .and_then(|v| v.to_str())
        .and_then(|s| s.strip_prefix(".processing-"))
        .is_some_and(|s| {
            (4..=64).contains(&s.len())
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        });
    ensure!(
        (private || dir == Path::new("/job"))
            && meta.is_dir()
            && meta.uid() == geteuid().as_raw()
            && meta.mode() & 0o077 == 0,
        "expected private Usenet scratch"
    );
    // Decoders can encounter corrupt size fields before we see an entry.
    // Enforce the process limit as well as the per-entry and pipe budgets.
    for (resource, ceiling) in [
        (Resource::Core, 0),
        (Resource::Fsize, MAX_BYTES),
        #[cfg(target_os = "linux")]
        (Resource::As, 512 << 20),
    ] {
        let old = getrlimit(resource);
        let cap = Some(
            ceiling
                .min(old.current.unwrap_or(ceiling))
                .min(old.maximum.unwrap_or(ceiling)),
        );
        setrlimit(
            resource,
            Rlimit {
                current: cap,
                maximum: cap,
            },
        )?;
    }
    Ok(dir)
}

// Only the self-launching Linux path uses this marker. An older child
// rejects it as an unknown operation. Bubblewrap, Seatbelt and a private
// worker container already provide their own outer isolation.
#[cfg(unix)]
fn worker_inputs(args: &[String], parity: bool) -> Result<(std::path::PathBuf, &[String])> {
    let dir = scratch()?;
    #[cfg(target_os = "linux")]
    if let Some((marker, tail)) = args.split_first() {
        if marker == confinement::LINUX_SANDBOX_MARKER {
            let repair = parity && tail.first().is_some_and(|op| op == "repair");
            linux_sandbox::restrict(&dir, repair)?;
            return Ok((dir, tail));
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = parity;
    Ok((dir, args))
}

#[cfg(unix)]
pub fn parity_worker(args: &[String]) -> Result<u8> {
    let (dir, args) = worker_inputs(args, true)?;
    parity::run(&dir, args)
}

#[cfg(unix)]
pub fn archive_worker(args: &[String]) -> Result<()> {
    let mut out = io::BufWriter::new(io::stdout().lock());
    archive_worker_with_io(args, io::stdin().lock(), &mut out)
}

#[cfg(unix)]
pub fn archive_worker_with_io(
    args: &[String],
    input: impl Read,
    out: &mut impl Write,
) -> Result<()> {
    let (root, args) = worker_inputs(args, false)?;
    if matches!(
        args.first().map(String::as_str),
        Some(stream::AES_PLAN | stream::AES_OPEN)
    ) {
        protected_zip(&root, args, input, out)?;
    } else {
        process(&root, args, out)?;
    }
    out.flush()?;
    Ok(())
}

/// Stream `archive` from the validated private scratch directory into `out`.
///
/// Subprocess-only interface: only suitable in the disposable isolated reader
/// child helper, because [`scratch`] enforces process-wide resource limits
/// (including Linux `RLIMIT_AS = 512 MiB`). Callers MUST launch the child with
/// `MIMALLOC_DISALLOW_ARENA_ALLOC=1` (via [`confinement::helper_environment`])
/// and OS sandbox confinement (via [`confinement::confined_std_command`]); on
/// `musl` + `mimalloc`, omitting `MIMALLOC_DISALLOW_ARENA_ALLOC=1` lets the
/// default 1 GiB virtual arena exhaust `RLIMIT_AS` with `ENOMEM`.
#[cfg(unix)]
pub fn archive_stream_to(archive: &str, out: &mut impl std::io::Write) -> anyhow::Result<()> {
    let root = scratch()?;
    process(&root, &[stream::OP.to_string(), archive.to_owned()], out)?;
    out.flush()?;
    Ok(())
}

#[cfg(unix)]
fn protected_zip(
    dir: &Path,
    args: &[String],
    mut input: impl Read,
    out: &mut dyn Write,
) -> Result<()> {
    use zeroize::Zeroizing;
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let index = stream::aes_input(&args)
        .ok_or_else(|| anyhow::anyhow!("invalid protected ZIP operation"))?;
    let archive = args[index];
    let split = args[1] == stream::ZIP_OP;
    let name = if split {
        stream::zip_volume_name
    } else {
        stream::flat_zip_volume_name
    };
    let volumes = args
        .get(index + 1)
        .and_then(|count| stream::multipart_request(args[1], archive, count));
    let (file, bytes) = open_input(dir, archive)?;
    let parts = parts::Parts::open(dir, file, bytes, volumes, name)?;
    let mut list = Listing {
        op: Operation::Stream,
        found: false,
        names: HashSet::new(),
        remaining: MAX_BYTES.min(parts.len() * 1000),
        name_budget: MAX_NAMES,
        out,
    };
    if args[0] == stream::AES_PLAN {
        return zip_entries::protected(parts, split, &mut list, None);
    }
    // Do not grow or reallocate a buffer containing key material. Require EOF
    // and let the parser check each exact per-member key length.
    let mut keys = Zeroizing::new([0u8; stream::AES_MAX_KEY_BYTES + 1]);
    let mut used = 0;
    loop {
        let n = input.read(&mut keys[used..])?;
        if n == 0 {
            break;
        }
        used += n;
        ensure!(used <= stream::AES_MAX_KEY_BYTES, "invalid ZIP key length");
    }
    ensure!(used > 0, "missing ZIP keys");
    list.out.write_all(stream::MAGIC)?;
    zip_entries::protected(parts, split, &mut list, Some(&keys[..used]))?;
    ensure!(!list.names.is_empty(), "missing ZIP entries");
    list.out.write_all(&[stream::END])?;
    Ok(())
}

enum Operation<'a> {
    List { verbose: bool },
    Extract(&'a str),
    Stream,
}

struct Listing<'a> {
    op: Operation<'a>,
    found: bool,
    names: HashSet<String>,
    remaining: u64,
    name_budget: usize,
    out: &'a mut dyn Write,
}

impl Listing<'_> {
    // Indexed formats check all members before writing a single frame.
    // Return whether this member needs a payload pass (including empty dirs).
    fn entry(&mut self, raw: &str, directory: bool, size: u64) -> Result<bool> {
        let name = if directory {
            raw.strip_suffix('/').unwrap_or(raw)
        } else {
            raw
        };
        ensure!(
            name.len() <= 2048 && name.split('/').count() <= 16 && name.split('/').all(safe_leaf),
            "unsafe archive name"
        );
        ensure!(
            self.names.len() < MAX_ENTRIES && self.names.insert(name.to_lowercase()),
            "duplicate or excessive entries"
        );
        ensure!(
            size <= self.remaining && (!directory || size == 0),
            "expansion limit"
        );
        self.remaining -= size;
        ensure!(self.name_budget >= raw.len() + 40, "listing limit");
        self.name_budget -= raw.len() + 40;
        match self.op {
            Operation::Stream => Ok(true),
            Operation::Extract(member) => {
                let hit = !directory && member == name;
                self.found |= hit;
                Ok(hit)
            }
            Operation::List { verbose } => {
                if verbose {
                    let kind = if directory { 'd' } else { '-' };
                    write!(self.out, "{kind}--------- 1 0 0 {size} ")?;
                }
                writeln!(self.out, "{raw}")?;
                Ok(false)
            }
        }
    }

    fn frame(&mut self, raw: &str, directory: bool, size: u64) -> Result<()> {
        if matches!(self.op, Operation::Stream) {
            let kind = if directory { stream::DIR } else { stream::FILE };
            let name = raw.strip_suffix('/').unwrap_or(raw);
            self.out.write_all(&[kind])?;
            self.out
                .write_all(&u16::try_from(name.len())?.to_be_bytes())?;
            self.out.write_all(&size.to_be_bytes())?;
            self.out.write_all(name.as_bytes())?;
        }
        Ok(())
    }
}

fn open_input(dir: &Path, archive: &str) -> Result<(File, u64)> {
    ensure!(safe_leaf(archive), "invalid archive");
    let mut opts = File::options();
    opts.read(true);
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
    }
    let file = opts.open(dir.join(archive))?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.len() > 0 && meta.len() <= MAX_BYTES,
        "invalid input"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(meta.nlink() == 1, "linked input");
    }
    Ok((file, meta.len()))
}

fn process(dir: &Path, args: &[String], out: &mut dyn Write) -> Result<()> {
    let (archive, op, volumes) = match args {
        [op, file, count] => {
            let request = stream::multipart_request(op, file, count)
                .ok_or_else(|| anyhow::anyhow!("invalid archive volume request"))?;
            (file, Operation::Stream, Some(request))
        }
        [op, file] if op == stream::OP => (file, Operation::Stream, None),
        [op, file] if cfg!(test) && (op == "-tf" || op == "-tvf") => (
            file,
            Operation::List {
                verbose: op == "-tvf",
            },
            None,
        ),
        [op, file, sep, name] if cfg!(test) && op == "-xOf" && sep == "--" => {
            (file, Operation::Extract(name), None)
        }
        _ => bail!("invalid archive operation"),
    };
    let (mut file, bytes) = open_input(dir, archive)?;
    if matches!(op, Operation::Stream) {
        out.write_all(stream::MAGIC)?;
    }
    let mut list = Listing {
        op,
        found: false,
        names: HashSet::new(),
        remaining: MAX_BYTES.min(bytes * 1000),
        name_budget: MAX_NAMES,
        out,
    };
    let low = archive.to_ascii_lowercase();
    if low.ends_with(".zip") {
        let split = args[0] == stream::ZIP_OP;
        let name = if split {
            stream::zip_volume_name
        } else {
            stream::flat_zip_volume_name
        };
        let parts = parts::Parts::open(dir, file, bytes, volumes, name)?;
        list.remaining = MAX_BYTES.min(parts.len() * 1000);
        zip_entries::process(parts, split, &mut list)?;
    } else if low.ends_with(".tar") {
        tar_entries::process(file, &mut list)?;
    } else if low.ends_with(".tgz") || low.ends_with(".tar.gz") {
        tar_entries::process(flate2::read::MultiGzDecoder::new(file), &mut list)?;
    } else if stream::is_bzip_tar(&low) {
        tar_entries::process(bzip::tar_reader(file, bytes), &mut list)?;
    } else if low.ends_with(".tar.xz") {
        let limit = tar_entries::stream_limit(&list);
        tar_entries::process(xz::reader(&mut file, bytes, limit)?, &mut list)?;
    } else if stream::is_zstd_tar(&low) {
        let limit = tar_entries::stream_limit(&list);
        zstandard::decode(file, bytes, limit, zstandard::Container::Tar, |r| {
            tar_entries::process(r, &mut list)
        })?;
    } else if low.ends_with(".rar") {
        rar_entries::process(dir, file, bytes, volumes, &mut list)?;
    } else if low.ends_with(".7z") {
        seven_zip::process(dir, file, bytes, volumes, &mut list)?;
    } else {
        bail!("unsupported archive format");
    }
    ensure!(
        !list.names.is_empty() && (!matches!(list.op, Operation::Extract(_)) || list.found),
        "missing entry"
    );
    if matches!(list.op, Operation::Stream) {
        list.out.write_all(&[stream::END])?;
    }
    Ok(())
}

fn checked_copy(reader: &mut dyn Read, writer: &mut dyn Write, size: u64) -> io::Result<()> {
    // Read through EOF to complete validation. Never forward an excess byte
    // that could be mistaken for an end marker by a streaming consumer.
    if io::copy(&mut reader.take(size), writer)? != size || reader.read(&mut [0; 1])? != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "wrong entry length",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Cursor;

    fn call(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        process(
            dir,
            &args.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            &mut bytes,
        )?;
        Ok(bytes)
    }

    fn zip_fixture() -> Result<Vec<u8>> {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for name in ["dir/a.mkv", "dir/b.mkv"] {
            zip.start_file(name, zip::write::SimpleFileOptions::default())?;
            zip.write_all(name.as_bytes())?;
        }
        Ok(zip.finish()?.into_inner())
    }

    #[test]
    fn archive_zip_disk_offsets_and_subtotals_are_bound_to_physical_parts() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let bytes = zip_fixture()?;
        fs::write(dir.join("full.zip"), &bytes)?;
        let expected = call(dir, &[stream::OP, "full.zip"])?;

        // Byte-split files can cut through both a signature and the footer.
        let flat = |n| dir.join(stream::flat_zip_volume_name(4, n));
        fs::write(flat(1), &bytes[..2])?;
        fs::write(flat(2), &bytes[2..bytes.len() - 1])?;
        fs::write(flat(3), &bytes[bytes.len() - 1..])?;
        let first = stream::flat_zip_volume_name(4, 1);
        assert_eq!(call(dir, &[stream::FLAT_ZIP_OP, &first, "3"])?, expected);

        // On disk 0 put the spanning marker and the first file. Disk 1
        // contains the second file and the first central record. Disk 2
        // contains the second central record and the end record.
        let mut set = [b"PK\x07\x08".as_slice(), &bytes].concat();
        let end = set.len() - 22;
        let cd = 4 + u32::from_le_bytes(set[end + 16..end + 20].try_into()?) as usize;
        let disk2 = cd + 46 + "dir/a.mkv".len();
        let disk1 = 4 + u32::from_le_bytes(set[disk2 + 42..disk2 + 46].try_into()?) as usize;
        set[cd + 42..cd + 46].copy_from_slice(&4u32.to_le_bytes());
        set[disk2 + 34] = 1;
        set[disk2 + 42..disk2 + 46].fill(0);
        set[end + 4..end + 10].copy_from_slice(&[2, 0, 1, 0, 1, 0]);
        set[end + 16..end + 20].copy_from_slice(&u32::try_from(cd - disk1)?.to_le_bytes());
        let write = |data: &[u8], cut: usize| -> Result<()> {
            let disk = |n| dir.join(stream::zip_volume_name(4, n));
            fs::write(disk(1), &data[..disk1])?;
            fs::write(disk(2), &data[disk1..cut])?;
            fs::write(disk(3), &data[cut..])?;
            Ok(())
        };
        let args = [
            stream::ZIP_OP.into(),
            stream::zip_volume_name(4, 1),
            "3".into(),
        ];
        let mut out = Vec::new();
        write(&set, disk2)?;
        process(dir, &args, &mut out)?;
        assert_eq!(out, expected);
        for byte in [
            cd + 42,    // incorrect local offset
            disk2 + 34, // wrong disk number
            end + 8,    // invalid subtotal
            end + 16,   // misplaced central directory
            0,          // unrecognized prefix
        ] {
            let mut damaged = set.clone();
            damaged[byte] ^= 1;
            write(&damaged, disk2)?;
            out.clear();
            assert!(process(dir, &args, &mut out).is_err(), "byte {byte}");
            assert_eq!(out, stream::MAGIC);
        }
        write(&set, disk2 + 1)?;
        assert!(process(dir, &args, &mut Vec::new()).is_err());

        // The Unicode comment checksum covers the original comment. Both
        // must survive normalization of the last entry's disk and offset.
        let mut extra = vec![0x75, 0x63, 6, 0, 1];
        extra.extend(crc32fast::hash(b"A").to_le_bytes());
        extra.extend(b"AA");
        set[disk2 + 30..disk2 + 34].copy_from_slice(&[10, 0, 1, 0]);
        let size = u32::try_from(end - cd + extra.len())?;
        set[end + 12..end + 16].copy_from_slice(&size.to_le_bytes());
        set.splice(end..end, extra);
        write(&set, disk2)?;
        out.clear();
        process(dir, &args, &mut out)?;
        assert_eq!(out, expected);
        set[end + 5] ^= 1;
        write(&set, disk2)?;
        assert!(process(dir, &args, &mut Vec::new()).is_err());
        Ok(())
    }

    #[test]
    fn archive_stream_frames_directories_binary_files_and_empty_members() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let mut tar = tar::Builder::new(Vec::new());
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        zip.add_directory("dir/", opts)?;
        tar_item(&mut tar, b'5', "dir/", b"")?;
        for (name, bytes) in [
            ("dir/a", b"\0MNAR0001\n".as_slice()),
            ("b", b""),
            ("c", b"end"),
        ] {
            zip.start_file(name, opts)?;
            zip.write_all(bytes)?;
            tar_item(&mut tar, b'0', name, bytes)?;
        }
        let mut zip = zip.finish()?.into_inner();
        fs::write(dir.join("a.zip"), &zip)?;
        fs::write(dir.join("a.tar"), tar.into_inner()?)?;
        let expected = b"MNAR0001\x02\0\x03\0\0\0\0\0\0\0\0dir\
            \x01\0\x05\0\0\0\0\0\0\0\x0adir/a\0MNAR0001\n\
            \x01\0\x01\0\0\0\0\0\0\0\0b\
            \x01\0\x01\0\0\0\0\0\0\0\x03cend\0";
        for name in ["a.zip", "a.tar"] {
            assert_eq!(call(dir, &[stream::OP, name])?, expected);
            assert!(call(dir, &[stream::OP, name, "--", "c"]).is_err());
        }
        // CRC failure occurs only after the last member reaches the pipe.
        // The terminal byte must never follow the invalid payload.
        let last = zip.windows(3).position(|s| s == b"end").unwrap();
        zip[last] ^= 1;
        fs::write(dir.join("a.zip"), zip)?;
        let mut out = Vec::new();
        assert!(process(dir, &[stream::OP.into(), "a.zip".into()], &mut out).is_err());
        assert_eq!(out.len(), expected.len() - 1);
        assert!(out.ends_with(b"dnd"));
        Ok(())
    }

    // Substitute an externally encoded stream while preserving the ZIP
    // directory, original size and CRC for the supplied plaintext.
    fn zip_with_payload(method: u8, plain: &[u8], packed: &[u8]) -> Result<Vec<u8>> {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file(
            "a.mkv",
            zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored),
        )?;
        zip.write_all(plain)?;
        let mut data = zip.finish()?.into_inner();
        let end = data.len() - 22;
        let cd = u32::from_le_bytes(data[end + 16..end + 20].try_into()?) as usize;
        let start = cd - plain.len();
        let size = packed.len() as u32;
        data[4] = 63;
        data[cd + 6] = 63;
        data[8] = method;
        data[cd + 10] = method;
        data[18..22].copy_from_slice(&size.to_le_bytes());
        data[cd + 20..cd + 24].copy_from_slice(&size.to_le_bytes());
        data[end + 16..end + 20].copy_from_slice(&(start as u32 + size).to_le_bytes());
        data.splice(start..cd, packed.iter().copied());
        Ok(data)
    }

    #[test]
    fn archive_zip_deflate_requires_exact_termination_and_crc() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("test.zip");
        let write = |packed: &[u8]| -> Result<()> {
            fs::write(&path, zip_with_payload(8, b"sample", packed)?)?;
            Ok(())
        };
        write(b"\x01\x06\0\xf9\xffsample")?;
        let extract = ["-xOf", "test.zip", "--", "a.mkv"];
        assert_eq!(call(dir.path(), &extract)?, b"sample");
        for packed in [
            b"\x00\x06\0\xf9\xffsample".as_slice(), // Missing final block
            b"\x01\x06\0\xf9\xffsample\0",          // Trailing byte
            b"\x01\x06\0\xf9\xffsamplE",            // Bad CRC
        ] {
            write(packed)?;
            assert!(call(dir.path(), &["-tf", "test.zip"]).is_ok());
            assert!(call(dir.path(), &extract).is_err(), "accepted {packed:?}");
            assert!(call(dir.path(), &[stream::OP, "test.zip"]).is_err());
        }
        Ok(())
    }

    #[test]
    fn archive_zstandard_streams_tar_and_zip_and_checks_boundaries() -> Result<()> {
        use ruzstd::encoding::{compress_to_vec, CompressionLevel};
        let encode = |plain: &[u8]| compress_to_vec(plain, CompressionLevel::Fastest);
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let data = b"sample video payload".repeat(275);
        let mut tar = tar::Builder::new(Vec::new());
        tar_item(&mut tar, b'0', "a.mkv", &data)?;
        let plain = tar.into_inner()?;
        fs::write(root.join("a.tar"), &plain)?;
        let expected = call(root, &[stream::OP, "a.tar"])?;
        let packed = encode(&plain);
        let archive = root.join("a.tar.zst");
        fs::write(&archive, &packed)?;
        assert_eq!(call(root, &[stream::OP, "a.tar.zst"])?, expected);
        let mut corrupt = packed.clone();
        *corrupt.last_mut().unwrap() ^= 1;
        let mut unchecked = packed[..packed.len() - 4].to_vec();
        unchecked[4] &= !4;
        let mut huge = packed.clone();
        huge[4] = 4;
        huge[5] = 0x88; // 128 MiB window
        for bad in [
            corrupt,
            unchecked,
            huge,
            packed[..packed.len() - 1].to_vec(),
            packed.repeat(2),
        ] {
            fs::write(&archive, bad)?;
            assert!(call(root, &[stream::OP, "a.tar.zst"]).is_err());
        }

        let zipped = root.join("a.zip");
        let member = encode(&data);
        // ZIP can rely on its own CRC when the frame omits a checksum.
        let mut unchecked = member[..member.len() - 4].to_vec();
        unchecked[4] &= !4;
        for (id, compressed) in [(20, &member), (93, &unchecked)] {
            fs::write(&zipped, zip_with_payload(id, &data, compressed)?)?;
            assert_eq!(call(root, &[stream::OP, "a.zip"])?, expected);
        }
        let mut other = data.clone();
        other[0] ^= 1;
        fs::write(&zipped, zip_with_payload(93, &other, &encode(&data))?)?;
        assert!(call(root, &[stream::OP, "a.zip"]).is_err());
        fs::write(&zipped, zip_with_payload(93, &data[..10], &encode(&data))?)?;
        assert!(call(root, &[stream::OP, "a.zip"]).is_err());
        Ok(())
    }

    #[test]
    fn archive_zip_xz_rejects_wrong_bounds_and_inner_checksums() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let archive = dir.path().join("clip.zip");
        let plain = b"Low tide. ".repeat(5);
        // xz 5.8.4 -T2 --block-size=64KiB --check=crc64
        let packed = [
            253, 55, 122, 88, 90, 0, 0, 4, 230, 214, 180, 70, 3, 192, 25, 50, 33, 1, 22, 0, 0, 0,
            0, 0, 99, 242, 186, 48, 224, 0, 49, 0, 17, 93, 0, 38, 27, 202, 226, 3, 61, 230, 51,
            218, 45, 17, 10, 181, 163, 176, 128, 0, 0, 0, 0, 0, 0, 85, 228, 92, 27, 57, 237, 190,
            0, 1, 49, 50, 25, 227, 12, 46, 31, 182, 243, 125, 1, 0, 0, 0, 0, 4, 89, 90,
        ];
        let write = |raw: &[u8]| -> Result<()> {
            fs::write(&archive, zip_with_payload(95, &plain, raw)?)?;
            Ok(())
        };
        write(&packed)?;
        assert_eq!(
            call(dir.path(), &["-xOf", "clip.zip", "--", "a.mkv"])?,
            plain
        );

        // Recompute header/index metadata CRCs where appropriate. The outer
        // ZIP CRC still matches the expected uncompressed bytes.
        for (offset, value) in [
            (13, 0xc1), // unsupported filter chain
            (14, 24),   // inconsistent compressed size
            (15, 49),   // inconsistent uncompressed size
            (18, 29),   // dictionary over 64 MiB
            (19, 1),    // header padding
            (52, 1),    // LZMA2 end marker
            (53, 1),    // block padding
            (57, 0),    // block CRC64
            (66, 48),   // mismatched index length
            (67, 51),   // more output than the ZIP allows
            (76, 2),    // invalid footer
        ] {
            let mut bad = packed;
            bad[offset] = value;
            for (start, end) in [(12, 24), (64, 68)] {
                let crc = crc32fast::hash(&bad[start..end]);
                bad[end..end + 4].copy_from_slice(&crc.to_le_bytes());
            }
            write(&bad)?;
            assert!(
                call(dir.path(), &[stream::OP, "clip.zip"]).is_err(),
                "offset {offset}"
            );
        }
        write(&[packed, packed].concat())?;
        assert!(call(dir.path(), &[stream::OP, "clip.zip"]).is_err());
        Ok(())
    }

    #[test]
    fn archive_tar_xz_checks_final_block_before_success() -> Result<()> {
        // xz 5.8.4 -T1 --block-size=1024 --check=sha256. The second
        // block contains only the TAR end markers.
        let mut packed = [
            253, 55, 122, 88, 90, 0, 0, 10, 225, 251, 12, 161, 2, 0, 33, 1, 22, 0, 0, 0, 116, 47,
            229, 163, 224, 3, 255, 0, 61, 93, 0, 49, 155, 9, 97, 240, 147, 220, 120, 80, 226, 189,
            243, 149, 192, 195, 28, 45, 166, 174, 7, 19, 234, 150, 244, 161, 16, 73, 61, 122, 12,
            234, 193, 102, 203, 152, 196, 153, 162, 251, 217, 116, 119, 178, 209, 126, 222, 225,
            236, 59, 48, 225, 22, 72, 165, 240, 119, 64, 126, 62, 132, 126, 0, 0, 0, 0, 95, 123,
            203, 90, 156, 254, 14, 55, 160, 98, 131, 122, 117, 114, 101, 73, 246, 47, 73, 248, 111,
            59, 27, 23, 173, 162, 170, 162, 97, 29, 175, 151, 2, 0, 33, 1, 22, 0, 0, 0, 116, 47,
            229, 163, 224, 3, 255, 0, 11, 93, 0, 0, 111, 253, 255, 255, 163, 183, 127, 70, 50, 0,
            0, 0, 95, 112, 191, 24, 160, 134, 0, 112, 22, 233, 72, 176, 74, 237, 59, 130, 16, 58,
            54, 190, 164, 23, 85, 182, 205, 223, 175, 16, 172, 227, 198, 239, 0, 2, 113, 128, 8,
            63, 128, 8, 141, 58, 254, 92, 182, 233, 223, 28, 2, 0, 0, 0, 0, 10, 89, 90,
        ];
        let dir = tempfile::tempdir()?;
        let archive = dir.path().join("clip.tar.xz");
        fs::write(&archive, packed)?;
        let extract = ["-xOf", "clip.tar.xz", "--", "clip.mkv"];
        assert_eq!(call(dir.path(), &extract)?, b"scene");
        let trailer = packed.len() - 25;
        packed[trailer] ^= 1;
        fs::write(&archive, packed)?;
        assert!(call(dir.path(), &extract).is_err());
        let mut out = Vec::new();
        assert!(process(
            dir.path(),
            &[stream::OP.into(), "clip.tar.xz".into()],
            &mut out
        )
        .is_err());
        assert!(out.ends_with(b"scene"));
        Ok(())
    }

    #[test]
    fn archive_zip_lzma_requires_eos_exact_size_and_crc() -> Result<()> {
        let dir = tempfile::tempdir()?;
        // Python zipfile.ZIP_LZMA, one member with an explicit EOS marker.
        let archive: &[u8] = &[
            80, 75, 3, 4, 63, 0, 2, 0, 14, 0, 0, 0, 33, 0, 184, 222, 197, 157, 48, 0, 0, 0, 192, 2,
            0, 0, 5, 0, 0, 0, 97, 46, 109, 107, 118, 9, 4, 5, 0, 93, 0, 0, 128, 0, 0, 34, 158, 8,
            38, 255, 150, 52, 145, 231, 159, 181, 15, 20, 20, 209, 155, 125, 38, 48, 2, 105, 18,
            24, 156, 60, 98, 44, 134, 50, 210, 185, 55, 255, 255, 183, 42, 0, 0, 80, 75, 1, 2, 63,
            3, 63, 0, 2, 0, 14, 0, 0, 0, 33, 0, 184, 222, 197, 157, 48, 0, 0, 0, 192, 2, 0, 0, 5,
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 128, 1, 0, 0, 0, 0, 97, 46, 109, 107, 118, 80, 75, 5,
            6, 0, 0, 0, 0, 1, 0, 1, 0, 51, 0, 0, 0, 83, 0, 0, 0, 0, 0,
        ];
        let input = dir.path().join("test.zip");
        fs::write(&input, archive)?;
        assert_eq!(
            call(dir.path(), &["-xOf", "test.zip", "--", "a.mkv"])?,
            b"Example media payload.".repeat(32)
        );
        let cd = archive.windows(4).position(|b| b == b"PK\x01\x02").unwrap();
        let reject = |bytes: &[u8]| -> Result<()> {
            fs::write(&input, bytes)?;
            assert!(
                call(dir.path(), &[stream::OP, "test.zip"]).is_err(),
                "unexpected acceptance, first change at {:?}",
                bytes.iter().zip(archive).position(|(a, b)| a != b)
            );
            Ok(())
        };
        // Change matching local and central flags, CRC or unpacked size.
        for pos in [6, 14, 22] {
            let mut bad = archive.to_vec();
            bad[pos] ^= 2;
            bad[cd + pos + 2] ^= 2;
            reject(&bad)?;
        }
        for pos in [37, 39, 43, cd - 1] {
            let mut bad = archive.to_vec();
            bad[pos] ^= 0x80;
            reject(&bad)?;
        }
        // Preserve a valid directory and header pair while removing or
        // appending just one compressed byte.
        for delta in [-1i32, 1] {
            let mut bad = archive.to_vec();
            let end = bad.len() - 22;
            for pos in [18, cd + 20, end + 16] {
                let size = i32::from_le_bytes(bad[pos..pos + 4].try_into()?);
                bad[pos..pos + 4].copy_from_slice(&(size + delta).to_le_bytes());
            }
            if delta < 0 {
                bad.remove(cd - 1);
            } else {
                bad.insert(cd, 0);
            }
            reject(&bad)?;
        }
        Ok(())
    }

    #[test]
    fn archive_zip64_validates_both_end_records_and_member_sizes() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let path = dir.join("a.zip");
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file(
            "video.mp4",
            zip::write::SimpleFileOptions::default().large_file(true),
        )?;
        zip.write_all(b"sample")?;
        // An empty extra sector still makes the writer add the ZIP64 end records.
        zip.set_raw_zip64_extensible_data_sector(Box::default());
        let mut bytes = zip.finish()?.into_inner();
        let footer = bytes.len() - 98;
        let central = u64::from_le_bytes(bytes[footer + 48..footer + 56].try_into()?) as usize;
        let end = bytes.len() - 22;
        // A writer may keep exact classic values or replace them with
        // sentinels even when the payload fits in the classic size fields.
        for sentinel in [false, true] {
            if sentinel {
                bytes[end + 8..end + 20].fill(0xff);
            }
            fs::write(&path, &bytes)?;
            assert_eq!(
                call(dir, &["-tvf", "a.zip"])?,
                b"---------- 1 0 0 6 video.mp4\n"
            );
            assert_eq!(call(dir, &["-xOf", "a.zip", "--", "video.mp4"])?, b"sample");
            assert_eq!(
                call(dir, &[stream::OP, "a.zip"])?,
                b"MNAR0001\x01\0\t\0\0\0\0\0\0\0\x06video.mp4sample\0"
            );
        }
        for offset in [
            43,           // local ZIP64 uncompressed size
            central + 34, // disk number
            central + 59, // central ZIP64 uncompressed size
            footer + 16,  // multi-disk
            footer + 32,  // count
            footer + 40,  // directory length
            footer + 64,  // locator
            footer + 72,  // disk count
            end + 16,     // classic offset no longer a sentinel
        ] {
            let mut damaged = bytes.clone();
            damaged[offset] ^= 1;
            fs::write(&path, damaged)?;
            assert!(
                call(dir, &["-tf", "a.zip"]).is_err(),
                "accepted corruption at {offset}"
            );
        }
        // A hostile 64-bit directory cannot wrap back inside the input.
        bytes[footer + 48..footer + 56].fill(0xff);
        fs::write(&path, bytes)?;
        assert!(call(dir, &["-tf", "a.zip"]).is_err());
        Ok(())
    }

    #[test]
    fn archive_zip64_checks_streaming_sizes_and_payload_crc() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let path = dir.join("a.zip");
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file(
            "video.mp4",
            zip::write::SimpleFileOptions::default()
                .large_file(true)
                .compression_method(zip::CompressionMethod::Stored),
        )?;
        zip.write_all(b"sample")?;
        let mut bytes = zip.finish()?.into_inner();
        fs::write(&path, &bytes)?;
        assert_eq!(call(dir, &["-xOf", "a.zip", "--", "video.mp4"])?, b"sample");

        // Simulate a non-seekable writer. Local lengths are placeholders,
        // followed by the exact 64-bit lengths in a signed data descriptor.
        let end = bytes.len() - 22;
        let central = u32::from_le_bytes(bytes[end + 16..end + 20].try_into()?) as usize;
        let mut descriptor = b"PK\x07\x08".to_vec();
        descriptor.extend_from_slice(&bytes[14..18]);
        descriptor.extend_from_slice(&6u64.to_le_bytes());
        descriptor.extend_from_slice(&6u64.to_le_bytes());
        bytes[6] |= 8;
        bytes[central + 8] |= 8;
        bytes[14..18].fill(0);
        bytes[43..59].fill(0);
        bytes[end + 16..end + 20]
            .copy_from_slice(&((central + descriptor.len()) as u32).to_le_bytes());
        bytes.splice(central..central, descriptor);
        fs::write(&path, &bytes)?;
        assert_eq!(call(dir, &["-xOf", "a.zip", "--", "video.mp4"])?, b"sample");
        for position in [central - 1, central + 4, central + 8, central + 16] {
            let mut damaged = bytes.clone();
            damaged[position] ^= 1;
            fs::write(&path, damaged)?;
            assert!(call(dir, &["-xOf", "a.zip", "--", "video.mp4"]).is_err());
        }
        Ok(())
    }

    #[test]
    fn archive_zip_rejects_divergent_headers_duplicates_and_traversal() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let clean = zip_fixture()?;
        let path = dir.join("a.zip");
        fs::write(&path, &clean)?;
        assert_eq!(call(dir, &["-tf", "a.zip"])?, b"dir/a.mkv\ndir/b.mkv\n");
        assert_eq!(
            call(dir, &["-xOf", "a.zip", "--", "dir/a.mkv"])?,
            b"dir/a.mkv"
        );
        assert!(call(dir, &["-xOf", "a.zip", "--", "dir/*"]).is_err());
        let mut altered = clean.clone();
        altered[30] = b'x';
        fs::write(&path, altered)?;
        assert!(call(dir, &["-tf", "a.zip"]).is_err());
        for replacement in [b"dir/a.mkv", b"../xx.mkv"] {
            let mut altered = clean.clone();
            for (i, _) in clean
                .windows(9)
                .enumerate()
                .filter(|(_, s)| *s == b"dir/b.mkv")
            {
                altered[i..i + 9].copy_from_slice(replacement);
            }
            fs::write(&path, altered)?;
            assert!(call(dir, &["-tf", "a.zip"]).is_err());
            let mut out = Vec::new();
            assert!(process(dir, &[stream::OP.into(), "a.zip".into()], &mut out).is_err());
            assert_eq!(out, stream::MAGIC);
        }
        Ok(())
    }

    #[test]
    fn archive_tar_bzip2_checks_every_stream_before_success() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        // Python tarfile USTAR with clip.mkv containing "hello". Compress each
        // part with bz2.compress(..., 1), splitting inside the data at byte 514.
        // The short tail omits the second 512-byte TAR end marker.
        let first = [
            66, 90, 104, 49, 49, 65, 89, 38, 83, 89, 51, 23, 250, 112, 0, 0, 31, 91, 128, 201, 128,
            64, 1, 71, 128, 0, 64, 106, 110, 95, 0, 8, 0, 32, 0, 84, 80, 0, 0, 6, 141, 6, 41, 168,
            122, 141, 168, 208, 6, 129, 235, 137, 3, 58, 206, 225, 24, 59, 148, 2, 172, 48, 44,
            129, 20, 145, 23, 178, 164, 101, 101, 169, 15, 55, 227, 238, 251, 205, 0, 8, 248, 103,
            241, 119, 36, 83, 133, 9, 3, 49, 127, 167, 0,
        ];
        let last = [
            66, 90, 104, 49, 49, 65, 89, 38, 83, 89, 135, 214, 141, 107, 0, 0, 12, 193, 0, 192, 0,
            0, 4, 128, 8, 32, 0, 48, 205, 52, 17, 5, 201, 65, 145, 113, 7, 139, 185, 34, 156, 40,
            72, 67, 235, 70, 181, 128,
        ];
        let short = [
            66, 90, 104, 49, 49, 65, 89, 38, 83, 89, 175, 78, 99, 154, 0, 0, 8, 65, 0, 192, 0, 0,
            4, 128, 24, 32, 0, 33, 36, 211, 208, 102, 129, 159, 66, 41, 67, 11, 185, 34, 156, 40,
            72, 87, 167, 49, 205, 0,
        ];
        let joined = [first.as_slice(), &last].concat();
        for name in ["clip.tar.bz2", "CLIP.TBZ2", "a.tb2", "a.TbZ"] {
            fs::write(dir.join(name), &joined)?;
            assert_eq!(call(dir, &["-xOf", name, "--", "clip.mkv"])?, b"hello");
            assert_eq!(call(dir, &[stream::OP, name])?.last(), Some(&stream::END));
        }
        let mut bad = joined.clone();
        bad[joined.len() - 3] ^= 1;
        for broken in [
            bad,
            joined[..joined.len() - 1].to_vec(),
            [joined.as_slice(), b"junk"].concat(),
            joined.repeat(2),
            [first.as_slice(), &short].concat(),
        ] {
            fs::write(dir.join("a.tbz"), broken)?;
            assert!(call(dir, &[stream::OP, "a.tbz"]).is_err());
            assert!(call(dir, &["-tf", "a.tbz"]).is_err());
        }
        Ok(())
    }

    #[test]
    fn archive_tar_checks_gzip_trailer_and_never_follows_links() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let mut tar = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_ustar();
        header.set_size(5);
        header.set_mode(0o644);
        tar.append_data(&mut header, "clip.mkv", &b"hello"[..])?;
        let bytes = tar.into_inner()?;
        fs::write(dir.join("short.tar"), &bytes[..bytes.len() - 512])?;
        assert!(call(dir, &["-tf", "short.tar"]).is_err());
        fs::write(dir.join("a.tar"), &bytes)?;
        assert_eq!(
            call(dir, &["-tvf", "a.tar"])?,
            b"---------- 1 0 0 5 clip.mkv\n"
        );
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gzip.write_all(&bytes)?;
        let mut gz = gzip.finish()?;
        let path = dir.join("a.tar.gz");
        fs::write(&path, &gz)?;
        assert_eq!(
            call(dir, &["-xOf", "a.tar.gz", "--", "clip.mkv"])?,
            b"hello"
        );
        *gz.last_mut().unwrap() ^= 1;
        fs::write(&path, gz)?;
        assert!(call(dir, &["-tf", "a.tar.gz"]).is_err());
        let mut out = Vec::new();
        assert!(process(dir, &[stream::OP.into(), "a.tar.gz".into()], &mut out).is_err());
        assert!(out.ends_with(b"hello"));
        let mut tar = tar::Builder::new(Vec::new());
        header.set_size(0);
        header.set_entry_type(tar::EntryType::Symlink);
        tar.append_link(&mut header, "clip.mkv", "secret")?;
        fs::write(dir.join("link.tar"), tar.into_inner()?)?;
        assert!(call(dir, &["-tf", "link.tar"]).is_err());
        assert!(call(dir, &[stream::OP, "link.tar"]).is_err());
        Ok(())
    }

    fn tar_item(
        builder: &mut tar::Builder<Vec<u8>>,
        kind: u8,
        name: &str,
        body: &[u8],
    ) -> Result<()> {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::new(kind));
        header.set_size(body.len() as u64);
        builder.append_data(&mut header, name, body)?;
        Ok(())
    }

    #[test]
    fn archive_tar_resolves_pax_and_gnu_names_once_per_member() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let pax = format!("shows/{}.mp4", "é".repeat(80));
        let gnu = format!("movies/{}.mkv", "g".repeat(150));
        let mut builder = tar::Builder::new(Vec::new());
        tar_item(&mut builder, b'g', "global", b"10 uid=42\n")?;
        builder.append_pax_extensions([
            ("mtime", b"1024.39".as_slice()),
            ("SCHILY.xattr.user.attr", b"foo\n\0\xff"),
            ("path", pax.as_bytes()),
            ("size", b"3"),
        ])?;
        tar_item(&mut builder, b'0', "fallback.mp4", b"one")?;
        tar_item(&mut builder, b'0', &gnu, b"two")?;
        tar_item(&mut builder, b'0', "short.mkv", b"three")?;
        let bytes = builder.into_inner()?;
        fs::write(dir.join("a.tar"), &bytes)?;
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gzip.write_all(&bytes)?;
        fs::write(dir.join("a.tgz"), gzip.finish()?)?;
        for file in ["a.tar", "a.tgz"] {
            assert_eq!(
                call(dir, &["-tf", file])?,
                format!("{pax}\n{gnu}\nshort.mkv\n").as_bytes()
            );
            assert_eq!(call(dir, &["-xOf", file, "--", &pax])?, b"one");
            assert_eq!(call(dir, &["-xOf", file, "--", &gnu])?, b"two");
            assert!(call(dir, &["-xOf", file, "--", "fallback.mp4"]).is_err());
            let frames = call(dir, &[stream::OP, file])?;
            assert!(frames.windows(pax.len()).any(|s| s == pax.as_bytes()));
            assert!(frames.windows(gnu.len()).any(|s| s == gnu.as_bytes()));
            assert!(frames.ends_with(b"short.mkvthree\0"));
        }
        Ok(())
    }

    #[test]
    fn archive_tar_rejects_unsafe_or_ambiguous_metadata() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        for (kind, data) in [
            (b'x', b"16 path=../clip\n".as_slice()),
            (b'x', b"10 size=5\n"),
            (b'x', b"10 path=a\n10 path=b\n"),
            (b'x', b"11 path=a\n"),
            (b'x', b"14 linkpath=a\n"),
            (b'x', b"21 GNU.sparse.size=4\n"),
            (b'g', b"10 path=a\n"),
            (b'L', b"/clip\0"),
            (b'L', b"clip\0suffix\0"),
            (b'L', b"clip"),
            (b'K', b"clip\0"),
        ] {
            let mut builder = tar::Builder::new(Vec::new());
            tar_item(&mut builder, kind, "meta", data)?;
            tar_item(&mut builder, b'0', "file", b"data")?;
            fs::write(dir.join("bad.tar"), builder.into_inner()?)?;
            assert!(call(dir, &["-tf", "bad.tar"]).is_err(), "{kind} {data:?}");
        }
        let mut builder = tar::Builder::new(Vec::new());
        builder.append_pax_extensions([("path", b"clip.mkv".as_slice())])?;
        tar_item(&mut builder, b'L', "meta", b"alias.mkv\0")?;
        tar_item(&mut builder, b'0', "file", b"data")?;
        fs::write(dir.join("bad.tar"), builder.into_inner()?)?;
        assert!(call(dir, &["-tf", "bad.tar"]).is_err());

        let mut builder = tar::Builder::new(Vec::new());
        tar_item(&mut builder, b'0', "file", b"data")?;
        tar_item(&mut builder, b'L', "meta", b"orphan\0")?;
        fs::write(dir.join("bad.tar"), builder.into_inner()?)?;
        assert!(call(dir, &["-xOf", "bad.tar", "--", "file"]).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn archive_stream_to_requires_private_scratch() {
        let mut out = Vec::new();
        assert!(archive_stream_to("clip.zip", &mut out).is_err());
        assert!(out.is_empty());
    }
}
