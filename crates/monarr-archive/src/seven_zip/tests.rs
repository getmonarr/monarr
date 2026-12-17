use super::*;
use crate::process;
use std::fs;

fn archive(data: &[u8], header: &[u8]) -> Vec<u8> {
    let mut start = Vec::new();
    start.extend((data.len() as u64).to_le_bytes());
    start.extend((header.len() as u64).to_le_bytes());
    start.extend(crc32fast::hash(header).to_le_bytes());
    let mut archive = b"7z\xbc\xaf\x27\x1c\0\x04".to_vec();
    archive.extend(crc32fast::hash(&start).to_le_bytes());
    archive.extend(start);
    archive.extend(data);
    archive.extend(header);
    archive
}

// Independent solid folder containing two files with substream, folder and
// packed checksums.
const DATA: &[u8] = b"movie!text";
fn solid(names: [&str; 2], coder: &[u8]) -> Vec<u8> {
    solid_header(names, coder, None, DATA, DATA)
}

fn solid_header(
    names: [&str; 2],
    coder: &[u8],
    filter: Option<&[u8]>,
    packed: &[u8],
    plain: &[u8],
) -> Vec<u8> {
    let mut h = vec![1, 4, 6, 0, 1, 9, packed.len() as u8, 10, 1];
    h.extend(crc32fast::hash(packed).to_le_bytes());
    h.extend([0, 7, 11, 1, 0, 1 + u8::from(filter.is_some())]);
    h.extend(coder);
    if let Some(filter) = filter {
        h.extend(filter);
        h.extend([1, 0]); // Bind input 1 to output 0.
    }
    h.push(12);
    for _ in 0..=usize::from(filter.is_some()) {
        if plain.len() < 128 {
            h.push(plain.len() as u8);
        } else {
            h.push(0xff);
            h.extend((plain.len() as u64).to_le_bytes());
        }
    }
    h.extend([10, 1]);
    h.extend(crc32fast::hash(plain).to_le_bytes());
    h.extend([0, 8, 13, 2, 9, 6, 10, 1]);
    for bytes in [&plain[..6], &plain[6..]] {
        h.extend(crc32fast::hash(bytes).to_le_bytes());
    }
    h.extend([0, 0, 5, 2]);
    let mut field = vec![0];
    for name in names {
        field.extend(name.encode_utf16().chain([0]).flat_map(u16::to_le_bytes));
    }
    h.extend([17, field.len() as u8]);
    h.extend(field);
    h.extend([0, 0]);
    h
}

#[test]
fn archive_seven_filters_span_solid_members_and_split_input() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let names = ["a.mkv", "b.srt"];
    // The x86 call starts at byte 4, crossing the file boundary at 6.
    // Both raw streams were generated with xz --format=raw, a filter
    // (--x86 or --delta=dist=4), and --lzma2=dict=1MiB.
    let plain = b"abcd\xe8\x01\0\0\0Z";
    let header = solid_header(names, &[1, 0], None, plain, plain);
    fs::write(root.join("stored.7z"), archive(plain, &header))?;
    let expected = run(root, &[stream::OP, "stored.7z"])?;
    let first = stream::seven_volume_name(42, 1);
    for (filter, packed) in [
        (&[4, 3, 3, 1, 3][..], b"\x01\0\x09abcd\xe8\x0a\0\0\0Z\0"),
        (
            &[0x21, 3, 1, 3][..],
            b"\x01\0\x09abcd\x87\x9f\x9d\x9c\x18Y\0",
        ),
    ] {
        let make = |data: &[u8]| {
            let header = solid_header(names, &[0x21, 0x21, 1, 16], Some(filter), data, plain);
            archive(data, &header)
        };
        let encoded = make(packed);
        fs::write(root.join(&first), &encoded[..40])?;
        fs::write(root.join(stream::seven_volume_name(42, 2)), &encoded[40..])?;
        assert_eq!(run(root, &[stream::SEVEN_OP, &first, "2"])?, expected);
        fs::write(root.join("test.7z"), &encoded)?;
        assert_eq!(run(root, &["-xOf", "test.7z", "--", "b.srt"])?, &plain[6..]);
        let mut excess = packed.to_vec();
        excess[2] += 1;
        excess.push(0);
        let mut corrupt = packed.to_vec();
        corrupt[5] ^= 1;
        for data in [&packed[..packed.len() - 1], &excess, &corrupt] {
            // Keep the packed CRC valid to test termination and output CRCs.
            fs::write(root.join("test.7z"), make(data))?;
            assert!(run(root, &[stream::OP, "test.7z"]).is_err());
        }
    }
    Ok(())
}

#[test]
fn archive_seven_architecture_filters_match_xz_in_solid_blocks() -> Result<()> {
    // Independent raw BCJ vectors from xz --format=raw --<arch> --lzma2,
    // decoded with just LZMA2. The first member ends inside a 4-byte vector.
    let tmp = tempfile::tempdir()?;
    let names = ["a.mkv", "b.srt"];
    for (filter, from, to) in [
        (&[4, 3, 3, 5, 1][..], [3, 0, 0, 235], [0, 0, 0, 235]),
        (&[4, 3, 3, 7, 1], [0, 240, 4, 248], [0, 240, 0, 248]),
        (&[1, 10], [1, 0, 0, 148], [0, 0, 0, 148]),
        (&[4, 3, 3, 2, 5], [72, 0, 0, 5], [72, 0, 0, 1]),
        (&[4, 3, 3, 8, 5], [64, 0, 0, 1], [64, 0, 0, 0]),
        (&[1, 11], [239, 0, 0, 2], [239, 0, 0, 0]),
        (&[4, 3, 3, 4, 1], [22, 0, 4, 0], [22, 0, 0, 0]),
    ] {
        let wide = filter == [4, 3, 3, 4, 1];
        let start = if wide { 16 } else { 4 };
        let mut plain = vec![0; if wide { 41 } else { 17 }];
        if wide {
            plain[21] = 20;
        }
        plain[start..start + 4].copy_from_slice(&to);
        let mut packed = plain.clone();
        packed[start..start + 4].copy_from_slice(&from);
        let hdr = solid_header(names, &[1, 0], Some(filter), &packed, &plain);
        let path = tmp.path().join("sample.7z");
        fs::write(&path, archive(&packed, &hdr))?;
        assert_eq!(
            run(tmp.path(), &["-xOf", "sample.7z", "--", "b.srt"])?,
            &plain[6..]
        );
        let wrong = solid_header(names, &[1, 0], Some(filter), &plain, &plain);
        fs::write(&path, archive(&plain, &wrong))?;
        assert!(run(tmp.path(), &[stream::OP, "sample.7z"]).is_err());
    }
    Ok(())
}

#[test]
fn archive_seven_refuses_ambiguous_filter_graphs_before_decoding() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let names = ["a.mkv", "b.srt"];
    let header = |filter: &[u8]| solid_header(names, &[1, 0], Some(filter), DATA, DATA);
    let valid = header(&[4, 3, 3, 1, 3]);
    let reject = |h: &[u8]| -> Result<()> {
        fs::write(tmp.path().join("bad.7z"), archive(DATA, h))?;
        assert!(run(tmp.path(), &["-tf", "bad.7z"]).is_err());
        Ok(())
    };
    for (index, value) in [
        (18, 3), // More than two coders
        (26, 0),
        (27, 1), // Cyclic or missing binding
        (29, 11),
        (30, 11), // Inconsistent unpack sizes
    ] {
        let mut bad = valid.clone();
        bad[index] = value;
        reject(&bad)?;
    }
    for filter in [
        &[4, 3, 3, 1, 0x1b][..],   // BCJ2 needs four inputs.
        &[0x24, 3, 3, 1, 3, 1, 0], // Extraneous x86 properties.
        &[0x21, 3, 2, 0, 0],       // Delta requires one distance byte.
        &[4, 6, 0xf1, 7, 1],       // AES
    ] {
        reject(&header(filter))?;
    }
    Ok(())
}

fn run(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    process(
        dir,
        &args.iter().map(|a| a.to_string()).collect::<Vec<_>>(),
        &mut out,
    )?;
    Ok(out)
}

#[test]
fn archive_seven_solid_crosses_volume_boundaries_without_a_joined_file() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let header = solid(["show/é.mkv", "show/é.srt"], &[1, 0]);
    let data = archive(DATA, &header);
    fs::write(root.join("show.7z"), &data)?;
    assert_eq!(
        run(root, &["-xOf", "show.7z", "--", "show/é.srt"])?,
        b"text"
    );
    let expected = run(root, &[stream::OP, "show.7z"])?;
    let first = stream::seven_volume_name(17, 1);
    let args = [stream::SEVEN_OP, &first, "4"];
    for (i, part) in [&data[..9], &data[9..35], &data[35..46], &data[46..]]
        .into_iter()
        .enumerate()
    {
        fs::write(root.join(stream::seven_volume_name(17, i + 1)), part)?;
    }
    assert_eq!(run(root, &args)?, expected);
    assert_eq!(fs::read_dir(root)?.count(), 5);
    assert!(run(root, &[stream::SEVEN_OP, &first, "3"]).is_err());
    assert!(run(root, &[stream::RAR_OP, &first, "4"]).is_err());
    fs::remove_file(root.join(stream::seven_volume_name(17, 2)))?;
    assert!(run(root, &args).is_err());
    Ok(())
}

#[test]
fn archive_seven_requires_all_crcs_and_exact_boundaries() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let h = solid(["a.mkv", "b.srt"], &[1, 0]);
    let data = archive(DATA, &h);
    let reject = |bad: &[u8]| -> Result<()> {
        fs::write(root.join("bad.7z"), bad)?;
        ensure!(
            run(root, &[stream::OP, "bad.7z"]).is_err(),
            "accepted corrupt 7z"
        );
        Ok(())
    };
    for i in [0, 8, 28, 32, data.len() - 1] {
        let mut bad = data.clone();
        bad[i] ^= 1;
        reject(&bad)?;
    }
    for i in [9, 25, 37, 41] {
        // packed, folder and both substream CRCs
        let mut bad = h.clone();
        bad[i] ^= 1;
        reject(&archive(DATA, &bad))?;
    }
    reject(&data[..data.len() - 1])?;
    reject(&[data.as_slice(), &[0]].concat())?;
    Ok(())
}

#[test]
fn archive_seven_holds_links_encryption_unsafe_names_and_unbounded_metadata() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let names = ["a.mkv", "b.srt"];
    let plain = solid(names, &[1, 0]);
    let mut linked = plain.clone();
    linked.truncate(linked.len() - 2);
    linked.extend([
        0x15, 10, 1, 0, 0x20, 0x80, 0xff, 0xa1, 0x20, 0x80, 0xa4, 0x81, 0, 0,
    ]);
    let mut huge = vec![1, 4, 6, 0, 0xff];
    huge.extend([0xff; 8]);
    for h in [
        linked,
        huge,
        solid(["a.mkv", "A.MKV"], &[1, 0]),
        solid(["../a.mkv", "b.srt"], &[1, 0]),
        solid(names, &[4, 6, 0xf1, 7, 1]),
        solid(names, &[3, 4, 1, 9]), // Deflate64 is a different codec.
        solid(names, &[0x23, 4, 2, 2, 1, 0]), // BZip2 takes no properties.
        solid(names, &[0x21, 0x21, 1, 40]),
        solid(names, &[0x23, 3, 1, 1, 5, 0x5d, 0xff, 0xff, 0xff, 0xff]),
    ] {
        fs::write(root.join("bad.7z"), archive(DATA, &h))?;
        assert!(run(root, &["-tf", "bad.7z"]).is_err());
    }
    Ok(())
}

#[test]
fn archive_seven_bzip2_solid_spans_blocks_and_volumes() -> Result<()> {
    // bsdtar --format 7zip --options compression=bzip2,compression-level=1
    // emits method 04 02 02 and these two BZip2 blocks in a single stream.
    // The first block contains all of a.mkv and the start of b.srt.
    let packed: &[u8] = &[
        0x42, 0x5a, 0x68, 0x31, 0x31, 0x41, 0x59, 0x26, 0x53, 0x59, 0xa6, 0x58, 0x7f, 0x09, 0x00,
        0xc3, 0x45, 0x11, 0x80, 0x20, 0x00, 0x3e, 0x22, 0x81, 0x00, 0x20, 0x00, 0x50, 0x80, 0x18,
        0x05, 0x2a, 0x8d, 0x3d, 0x46, 0x4c, 0xeb, 0x20, 0x94, 0x16, 0x90, 0x94, 0x17, 0x88, 0x4a,
        0x0b, 0x20, 0x94, 0x17, 0xbc, 0xef, 0x7c, 0xfc, 0xc5, 0x05, 0x64, 0x99, 0x4d, 0x67, 0xfc,
        0xdb, 0x12, 0x74, 0x00, 0x3a, 0xbc, 0x04, 0x00, 0xf0, 0x00, 0x80, 0x00, 0xc3, 0x34, 0xd0,
        0x29, 0x41, 0xc9, 0x15, 0x18, 0x91, 0x51, 0xa9, 0x15, 0x1b, 0xc9, 0x15, 0x1e, 0x2e, 0xe4,
        0x8a, 0x70, 0xa1, 0x21, 0x67, 0x0c, 0x75, 0x1c,
    ];
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let path = root.join("test.7z");
    let plain = [&b"movie!"[..], &b"abcd".repeat(27_500)].concat();
    let make = |data: &[u8], output: &[u8]| {
        let h = solid_header(["a.mkv", "b.srt"], &[3, 4, 2, 2], None, data, output);
        archive(data, &h)
    };
    let encoded = make(packed, &plain);
    fs::write(&path, &encoded)?;
    assert_eq!(run(root, &["-xOf", "test.7z", "--", "b.srt"])?, &plain[6..]);
    let first = stream::seven_volume_name(33, 1);
    fs::write(root.join(&first), &encoded[..87])?;
    fs::write(root.join(stream::seven_volume_name(33, 2)), &encoded[87..])?;
    let args = [stream::OP, "test.7z"];
    assert_eq!(
        run(root, &[stream::SEVEN_OP, &first, "2"])?,
        run(root, &args)?
    );

    // Recompute the 7z CRCs even for bad input. An empty second BZip2
    // stream changes neither output bytes nor any unpacked checksum.
    for bad in [
        make(&packed[..packed.len() - 1], &plain),
        make(&[packed, b"BZh1\x17rE8P\x90\0\0\0\0"].concat(), &plain),
        make(packed, &plain[..plain.len() - 1]),
    ] {
        fs::write(&path, bad)?;
        assert!(run(root, &args).is_err());
    }
    Ok(())
}

#[test]
fn archive_seven_checks_lzma_lzma2_and_deflate_termination() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    // Raw xz --lzma1 and --lzma2 output for DATA with 8 MiB windows.
    let lzma: &[u8] = &[
        0, 0x36, 0x9b, 0xcb, 0x33, 0x33, 0x0e, 0xb5, 0x58, 0xe1, 0x27, 0xac, 0xf6, 0xbe, 0x4b,
        0xff, 0xff, 0xa1, 0xfe, 0, 0,
    ];
    for (coder, packed) in [
        // Raw Deflate from bsdtar --format 7zip --options compression=deflate.
        (
            &[3, 4, 1, 8][..],
            &b"\xcb\xcd\x2f\xcb\x4c\x55\x2c\x49\xad\x28\x01\0"[..],
        ),
        (&[0x23, 3, 1, 1, 5, 0x5d, 0, 0, 0x80, 0][..], lzma),
        (&[0x21, 0x21, 1, 22][..], &b"\x01\0\x09movie!text\0"[..]),
    ] {
        let check = |bytes: &[u8]| -> Result<Vec<u8>> {
            let h = solid_header(["a.mkv", "b.srt"], coder, None, bytes, DATA);
            fs::write(root.join("test.7z"), archive(bytes, &h))?;
            run(root, &["-xOf", "test.7z", "--", "b.srt"])
        };
        assert_eq!(check(packed)?, b"text");
        assert!(check(&packed[..packed.len() - 1]).is_err());
        assert!(check(&[packed, &[0]].concat()).is_err());
    }
    Ok(())
}

#[test]
#[ignore = "requires bsdtar with 7z Deflate support"]
fn archive_seven_deflate_matches_bsdtar_across_volumes() -> Result<()> {
    use std::process::Command;
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let mut seed = 739u32;
    let data: Vec<_> = (0..300_123)
        .map(|_| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 24) as u8
        })
        .collect();
    fs::write(root.join("clip.mkv"), &data)?;
    ensure!(
        Command::new("bsdtar")
            .args([
                "--format",
                "7zip",
                "--options",
                "compression=deflate",
                "-cf",
                "clip.7z",
                "clip.mkv"
            ])
            .current_dir(root)
            .status()?
            .success(),
        "reference creation failed"
    );
    let cmd = ["-xOf", "clip.7z", "--", "clip.mkv"];
    let reference = Command::new("bsdtar")
        .args(cmd)
        .current_dir(root)
        .output()?;
    ensure!(reference.status.success(), "reference read failed");
    assert_eq!(reference.stdout, data);
    assert_eq!(run(root, &cmd)?, data);
    let packed = fs::read(root.join("clip.7z"))?;
    let first = stream::seven_volume_name(18, 1);
    fs::write(root.join(&first), &packed[..12_345])?;
    fs::write(
        root.join(stream::seven_volume_name(18, 2)),
        &packed[12_345..],
    )?;
    let split = run(root, &[stream::SEVEN_OP, &first, "2"])?;
    assert_eq!(split, run(root, &[stream::OP, "clip.7z"])?);
    Ok(())
}
