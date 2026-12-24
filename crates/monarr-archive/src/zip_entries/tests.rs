use super::*;
use ring::{hmac, pbkdf2};
use std::{io::Write, num::NonZeroU32, path::Path};

// Test-only ciphertext and 80-bit tags computed with OpenSSL AES-ECB on
// little-endian counters and Python hashlib/hmac. AES-256 wraps a raw
// Deflate stored block. AES-128 and AES-192 wrap uncompressed bytes.
const TEXT: &[u8] = b"authenticated ZIP data";
const DATA: [&[u8]; 4] = [
    TEXT,
    &[
        25, 41, 201, 242, 75, 245, 143, 106, 30, 56, 151, 95, 145, 236, 208, 55, 21, 73, 38, 201,
        138, 243, 45, 114, 155, 151, 53, 57, 188, 6, 187, 54,
    ],
    &[
        115, 71, 169, 3, 167, 131, 78, 11, 115, 180, 89, 159, 242, 92, 207, 213, 36, 133, 147, 150,
        110, 110, 97, 134, 197, 221, 167, 4, 174, 220, 8, 67,
    ],
    &[
        237, 246, 192, 160, 193, 2, 249, 175, 109, 155, 19, 208, 229, 186, 155, 171, 39, 152, 2,
        39, 192, 184, 120, 181, 254, 254, 239, 130, 4, 147, 190, 154, 140, 144, 63, 129, 40,
    ],
];

struct Fixture {
    archive: Vec<u8>,
    keys: Vec<u8>,
    plan: Vec<u8>,
    frames: Vec<u8>,
    central: usize,
}

fn fixture(strengths: &[u8]) -> Fixture {
    fixture_with_payload(strengths, 3, 8, DATA[3])
}

fn fixture_with_payload(strengths: &[u8], target: u8, codec: u8, packed: &[u8]) -> Fixture {
    let mut archive = Vec::new();
    let mut keys = Vec::new();
    let mut plan = stream::AES_MAGIC.to_vec();
    plan.extend((strengths.iter().filter(|&&s| s != 0).count() as u16).to_be_bytes());
    let mut frames = Vec::new();
    let mut index = Vec::new();
    for (i, &strength) in strengths.iter().enumerate() {
        let name = format!("{i:03}");
        let mut data = Vec::new();
        let mut fields = Vec::new();
        let mut header = [0u8; 26];
        header[0] = 51;
        let (method, payload) = if strength == target {
            (codec, packed)
        } else {
            (if strength == 3 { 8 } else { 0 }, DATA[strength as usize])
        };
        if strength == 0 {
            header[4] = method;
        } else {
            let version = if strength == 1 { 1 } else { 2 };
            fields.extend([1, 0x99, 7, 0, version, 0, b'A', b'E', strength, method, 0]);
            header[2] = if method == 14 { 3 } else { 1 };
            header[4] = 99;
            let salt: Vec<_> = (0..4 * (strength + 1)).collect();
            let mut derived = vec![0; 4 * salt.len() + 2];
            pbkdf2::derive(
                pbkdf2::PBKDF2_HMAC_SHA1,
                NonZeroU32::new(1000).unwrap(),
                &salt,
                b"fixture",
                &mut derived,
            );
            let (pair, verifier) = derived.split_at(derived.len() - 2);
            keys.extend(pair);
            data.extend(salt);
            data.extend(verifier);
            plan.push(strength);
            plan.extend(&data);
        }
        data.extend(payload);
        if strength <= 1 {
            header[10..14].copy_from_slice(&crc32fast::hash(TEXT).to_le_bytes());
        }
        header[14..18].copy_from_slice(&(data.len() as u32).to_le_bytes());
        header[18] = TEXT.len() as u8;
        header[22] = name.len() as u8;
        header[24] = fields.len() as u8;

        index.extend(b"PK\x01\x02\x33\x03");
        index.extend(header);
        index.extend([0; 10]);
        index.extend((archive.len() as u32).to_le_bytes());
        index.extend(name.as_bytes());
        index.extend(&fields);
        archive.extend(b"PK\x03\x04");
        archive.extend(header);
        archive.extend(name.as_bytes());
        archive.extend(fields);
        archive.extend(data);

        frames.extend([stream::FILE, 0, name.len() as u8]);
        frames.extend((TEXT.len() as u64).to_be_bytes());
        frames.extend(name.as_bytes());
        frames.extend(TEXT);
    }
    let central = archive.len();
    let size = index.len() as u32;
    let count = strengths.len() as u16;
    archive.extend(index);
    archive.extend(b"PK\x05\x06\0\0\0\0");
    archive.extend(count.to_le_bytes());
    archive.extend(count.to_le_bytes());
    archive.extend(size.to_le_bytes());
    archive.extend((central as u32).to_le_bytes());
    archive.extend([0; 2]);
    Fixture {
        archive,
        keys,
        plan,
        frames,
        central,
    }
}

fn call(data: &[u8], mode: Mode<'_>, out: &mut Vec<u8>) -> Result<()> {
    let mut input = tempfile::tempfile()?;
    input.write_all(data)?;
    input.rewind()?;
    let parts = Parts::open(
        Path::new("."),
        input,
        data.len() as u64,
        None,
        stream::zip_volume_name,
    )?;
    let mut list = Listing {
        op: Operation::Stream,
        found: false,
        names: Default::default(),
        remaining: stream::MAX_BYTES,
        name_budget: crate::MAX_NAMES,
        out,
    };
    match mode {
        Mode::Plain => process(parts, false, &mut list),
        Mode::Plan => protected(parts, false, &mut list, None),
        Mode::Keyed(keys) => protected(parts, false, &mut list, Some(keys)),
    }
}

#[test]
fn archive_zip_aes_plan_keys_and_authentication_cover_the_set() -> Result<()> {
    let mut f = fixture(&[0, 1, 3, 2]);
    let mut out = Vec::new();
    assert!(call(&f.archive, Mode::Plain, &mut out).is_err());
    call(&f.archive, Mode::Plan, &mut out)?;
    assert_eq!(out, f.plan);
    out.clear();
    call(&f.archive, Mode::Keyed(&f.keys), &mut out)?;
    assert_eq!(out, f.frames);
    out.clear();
    for keys in [
        &f.keys[1..],
        &[f.keys.as_slice(), &[0]].concat(),
        &vec![0; f.keys.len()],
    ] {
        assert!(call(&f.archive, Mode::Keyed(keys), &mut out).is_err());
        assert!(out.is_empty());
    }
    // A bad tag on the last entry also suppresses earlier plain entries.
    f.archive[f.central - 1] ^= 1;
    assert!(call(&f.archive, Mode::Keyed(&f.keys), &mut out).is_err());
    assert!(out.is_empty());

    let plain = fixture(&[0]);
    call(&plain.archive, Mode::Plan, &mut out)?;
    assert_eq!(out, plain.plan);
    assert!(call(&plain.archive, Mode::Keyed(&[]), &mut out).is_err());
    Ok(())
}

#[test]
fn archive_zip_aes_rejects_conflicting_metadata_before_discovery() {
    let f = fixture(&[3]);
    let cd = f.central;
    for byte in [
        6,
        8,
        33,
        37,
        41,
        42,
        cd + 8,
        cd + 10,
        cd + 16,
        cd + 49,
        cd + 55,
        cd + 57,
    ] {
        let mut bad = f.archive.clone();
        bad[byte] ^= 1;
        let mut out = Vec::new();
        assert!(call(&bad, Mode::Plan, &mut out).is_err(), "byte {byte}");
        assert!(out.is_empty());
    }
    let mut bad = f.archive;
    bad[6] = 0;
    bad[8] = 8;
    bad[cd + 8] = 0;
    bad[cd + 10] = 8;
    for mode in [Mode::Plan, Mode::Plain] {
        assert!(call(&bad, mode, &mut Vec::new()).is_err());
    }
    let many = fixture(&[1; stream::AES_MAX_ENTRIES + 1]);
    assert!(call(&many.archive, Mode::Plan, &mut Vec::new()).is_err());
}

#[test]
fn archive_zip_aes_still_checks_ae1_crc_and_deflate_end_marker() {
    let mut f = fixture(&[1]);
    f.archive[14] ^= 1;
    f.archive[f.central + 16] ^= 1;
    assert!(call(&f.archive, Mode::Keyed(&f.keys), &mut Vec::new()).is_err());

    let mut f = fixture(&[3]);
    // Clear BFINAL and substitute the valid HMAC for the altered ciphertext.
    f.archive[f.central - DATA[3].len()] ^= 1;
    f.archive[f.central - 10..f.central]
        .copy_from_slice(&[169, 92, 243, 225, 126, 150, 151, 88, 0, 36]);
    let mut out = Vec::new();
    assert!(call(&f.archive, Mode::Keyed(&f.keys), &mut out).is_err());
    assert_eq!(out, f.frames);
}

#[test]
fn archive_zip_bzip2_requires_exact_stream_flags_and_crc() -> Result<()> {
    // Python zipfile.ZIP_BZIP2, one member containing TEXT.
    let packed = [
        66, 90, 104, 57, 49, 65, 89, 38, 83, 89, 195, 123, 248, 160, 0, 0, 4, 23, 128, 64, 0, 0,
        32, 64, 16, 46, 97, 6, 0, 32, 0, 34, 19, 52, 210, 61, 76, 32, 26, 0, 50, 0, 253, 93, 175,
        18, 184, 211, 77, 153, 26, 46, 228, 138, 112, 161, 33, 134, 247, 241, 64,
    ];
    let plain = |data: &[u8]| fixture_with_payload(&[0], 0, 12, data);
    let f = plain(&packed);
    let mut out = Vec::new();
    call(&f.archive, Mode::Plain, &mut out)?;
    assert_eq!(out, f.frames);

    for bad in [
        packed[..packed.len() - 1].to_vec(),
        [packed.as_slice(), &[0]].concat(),
        packed.repeat(2),
    ] {
        let f = plain(&bad);
        assert!(call(&f.archive, Mode::Plain, &mut Vec::new()).is_err());
    }
    // Match both headers so only the method flags or outer CRC can fail.
    for (local, central, mask) in [(6, 8, 2), (6, 8, 4), (14, 16, 1)] {
        let mut bad = f.archive.clone();
        bad[local] ^= mask;
        bad[f.central + central] ^= mask;
        assert!(call(&bad, Mode::Plain, &mut Vec::new()).is_err());
    }
    Ok(())
}

#[test]
fn archive_zip_aes_keeps_inner_stream_bounds_and_checksums() -> Result<()> {
    // pyzipper 0.4.0, ZIP_BZIP2 with AE-2 and the fixture's AES-256 salt.
    let bzip = [
        174, 186, 168, 112, 15, 34, 213, 253, 86, 167, 190, 223, 116, 121, 250, 223, 70, 235, 162,
        61, 137, 232, 120, 145, 143, 164, 239, 160, 39, 125, 166, 42, 96, 204, 67, 122, 211, 108,
        128, 6, 105, 174, 30, 116, 251, 49, 154, 220, 227, 90, 126, 136, 242, 24, 191, 66, 222, 34,
        239, 98, 52, 191, 237, 244, 85, 187, 43, 91, 92, 61, 127,
    ];
    // Even an empty BZip2 member needs 14 encrypted bytes before the tag.
    let short = fixture_with_payload(&[3], 3, 12, &bzip[..13 + 10]);
    assert!(call(&short.archive, Mode::Plan, &mut Vec::new()).is_err());

    // Python zipfile.LZMACompressor and lzma.FORMAT_XZ with CRC64, encrypted
    // with OpenSSL using the same AES-256 setup as the Deflate fixture.
    let lzma = [
        229, 228, 197, 73, 99, 99, 140, 91, 5, 254, 77, 57, 198, 12, 105, 152, 112, 79, 151, 111,
        172, 14, 27, 225, 63, 238, 82, 33, 22, 102, 250, 215, 40, 80, 197, 81, 96, 179, 48, 96, 91,
        174, 195, 51, 67, 60, 213, 45, 127, 210, 35, 106,
    ];
    let xz = [
        17, 215, 186, 17, 100, 99, 140, 223, 227, 40, 201, 226, 142, 217, 219, 222, 84, 252, 34,
        125, 253, 199, 189, 114, 158, 138, 155, 199, 82, 41, 206, 109, 29, 140, 248, 36, 254, 56,
        255, 98, 123, 244, 170, 121, 116, 71, 67, 123, 207, 195, 100, 166, 48, 18, 158, 202, 145,
        130, 65, 160, 116, 49, 34, 253, 156, 165, 126, 14, 210, 69, 164, 140, 55, 71, 85, 8, 151,
        72, 196, 229, 13, 113, 105, 235, 44, 77, 103, 22, 53, 27,
    ];
    for (method, data, corruptions) in [
        (12, bzip.as_slice(), [10, 59]), // block and combined stream CRC
        (14, lzma.as_slice(), [8, 41]),  // dictionary limit, final range code
        (95, xz.as_slice(), [54, 66]),   // block checksum, index checksum
    ] {
        let mut f = fixture_with_payload(&[3], 3, method, data);
        let mut out = Vec::new();
        call(&f.archive, Mode::Keyed(&f.keys), &mut out)?;
        assert_eq!(out, f.frames);

        // Change both flags together so only the inner method rejects them.
        f.archive[6] ^= 2;
        f.archive[f.central + 8] ^= 2;
        assert!(call(&f.archive, Mode::Plan, &mut Vec::new()).is_err());

        // Authenticate the malformed data to exercise the inner decoder.
        let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, &f.keys[32..]);
        for offset in corruptions {
            let mut bad = data.to_vec();
            bad[offset] ^= 0x80;
            let (ciphertext, tag) = bad.split_at_mut(data.len() - 10);
            tag.copy_from_slice(&hmac::sign(&key, ciphertext).as_ref()[..10]);
            let bad = fixture_with_payload(&[3], 3, method, &bad);
            out.clear();
            assert!(call(&bad.archive, Mode::Keyed(&bad.keys), &mut out).is_err());
            assert!(!out.is_empty(), "failed before authentication");
        }
    }
    Ok(())
}

#[test]
fn archive_zip_refuses_a_damaged_or_different_unicode_copy() -> Result<()> {
    let mut zip = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
    zip.start_file("a.mkv", zip::write::SimpleFileOptions::default())?;
    zip.write_all(b"sample")?;
    let plain = zip.finish()?.into_inner();
    let end = plain.len() - 22;
    let central = u32::from_le_bytes(plain[end + 16..end + 20].try_into()?) as usize;
    let with = |tag: u8, original: &[u8], text: &[u8]| -> Result<Vec<u8>> {
        let mut extra = vec![0x75, tag, 5 + u8::try_from(text.len())?, 0, 1];
        extra.extend(crc32fast::hash(original).to_le_bytes());
        extra.extend(text);
        let mut bytes = plain.clone();
        bytes[central + 30] = u8::try_from(extra.len())?;
        let size = u32::try_from(end - central + extra.len())?;
        bytes[end + 12..end + 16].copy_from_slice(&size.to_le_bytes());
        bytes.splice(central + 46 + 5..central + 46 + 5, extra);
        Ok(bytes)
    };
    let mut expected = Vec::new();
    call(&plain, Mode::Plain, &mut expected)?;
    for (tag, original, text) in [
        (0x70, b"a.mkv".as_slice(), b"a.mkv".as_slice()),
        (0x63, b"", "caf\u{e9}".as_bytes()),
    ] {
        let mut out = Vec::new();
        call(&with(tag, original, text)?, Mode::Plain, &mut out)?;
        assert_eq!(out, expected);
        for bad in [
            with(tag, b"other", text)?,
            with(tag, original, b"\xff\xfe")?,
        ] {
            assert!(call(&bad, Mode::Plain, &mut Vec::new()).is_err());
        }
    }
    let renamed = with(0x70, b"a.mkv", b"b.mkv")?;
    assert!(call(&renamed, Mode::Plain, &mut Vec::new()).is_err());
    Ok(())
}
