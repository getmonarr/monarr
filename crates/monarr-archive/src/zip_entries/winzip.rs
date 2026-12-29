//! WinZip AE-1/AE-2 envelopes. The parent derives one pair of keys per
//! encrypted member. No password enters this decoder.
use super::{stream, Member, Parts};
use aes::cipher::{KeyIvInit, StreamCipher, StreamCipherSeek};
use anyhow::{ensure, Context, Result};
use ring::{digest, hmac};
use std::io::{self, Read, Seek, SeekFrom, Write};
use subtle::ConstantTimeEq;

const TAG: usize = 10;
const CHUNK: usize = 1 << 20;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Aes {
    pub version: u8,
    strength: u8,
    pub method: u16,
}

impl Aes {
    pub fn parse(data: &[u8]) -> Result<Self> {
        let [version @ (1 | 2), 0, b'A', b'E', strength @ 1..=3, method, 0] = *data else {
            anyhow::bail!("unsupported ZIP AES field")
        };
        Ok(Self {
            version,
            strength,
            method: method.into(),
        })
    }

    fn key_len(self) -> usize {
        8 * (usize::from(self.strength) + 1)
    }

    fn header_len(self) -> usize {
        self.key_len() / 2 + 2 // salt and password verification value
    }

    fn packed(self, compressed: u64) -> Result<u64> {
        compressed
            .checked_sub((self.header_len() + TAG) as u64)
            .context("truncated ZIP AES envelope")
    }

    pub fn validate(self, compressed: u64, size: u64, crc: u32) -> Result<()> {
        let packed = self.packed(compressed)?;
        ensure!(
            (self.version == 1 || crc == 0)
                && match self.method {
                    0 => packed == size,
                    8 => packed >= 2,
                    12 => packed >= 14, // BZh header and end marker with combined CRC
                    14 => packed >= 10,
                    20 | 93 => packed >= 9,
                    95 => packed >= 32 && packed % 4 == 0,
                    _ => false,
                },
            "invalid ZIP AES length or CRC"
        );
        Ok(())
    }
}

pub(super) fn plan(
    file: &mut Parts,
    entries: &[Member],
    count: usize,
    out: &mut dyn Write,
) -> Result<()> {
    let mut plan = stream::AES_MAGIC.to_vec();
    plan.extend(u16::try_from(count)?.to_be_bytes());
    for entry in entries {
        if let Some(aes) = entry.aes {
            file.seek(SeekFrom::Start(entry.data))?;
            plan.push(aes.strength);
            let start = plan.len();
            plan.resize(start + aes.header_len(), 0);
            file.read_exact(&mut plan[start..])?;
        }
    }
    out.write_all(&plan)?;
    Ok(())
}

pub(super) struct Authenticated {
    start: u64,
    pub packed: u64,
    cipher: Box<dyn DecryptAt>,
    chunks: Vec<digest::Digest>,
}

trait DecryptAt {
    fn decrypt_at(&mut self, offset: u64, data: &mut [u8]) -> io::Result<()>;
}

impl<C: StreamCipher + StreamCipherSeek> DecryptAt for C {
    fn decrypt_at(&mut self, offset: u64, data: &mut [u8]) -> io::Result<()> {
        self.try_seek(offset)
            .map_err(|_| io::ErrorKind::InvalidData)?;
        self.try_apply_keystream(data)
            .map_err(|_| io::ErrorKind::InvalidData.into())
    }
}

fn cipher<C: KeyIvInit + DecryptAt + 'static>(key: &[u8]) -> Result<Box<dyn DecryptAt>> {
    // WinZip starts its little-endian counter at one, independently per file.
    let cipher = C::new_from_slices(key, &1u128.to_le_bytes())
        .map_err(|_| anyhow::anyhow!("invalid ZIP AES key length"))?;
    Ok(Box::new(cipher))
}

// Authenticate the entire set before emitting even its first frame. Keep
// SHA-256 digests of ciphertext chunks so a changed input cannot substitute
// unauthenticated bytes between the verification and decoding passes.
pub(super) fn authenticate(
    file: &mut Parts,
    entries: &[Member],
    mut keys: &[u8],
) -> Result<Vec<Authenticated>> {
    let expected: usize = entries
        .iter()
        .filter_map(|entry| entry.aes)
        .map(|aes| 2 * aes.key_len())
        .sum();
    ensure!(keys.len() == expected, "incorrect ZIP AES key material");
    let mut authenticated = Vec::new();
    let mut buffer = vec![0u8; CHUNK];
    for entry in entries {
        let Some(aes) = entry.aes else { continue };
        let (pair, rest) = keys.split_at(2 * aes.key_len());
        keys = rest;
        let (key, auth) = pair.split_at(aes.key_len());
        let packed = aes.packed(entry.compressed)?;
        let start = entry.data + aes.header_len() as u64;
        file.seek(SeekFrom::Start(start))?;
        let mac = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, auth);
        let mut mac = hmac::Context::with_key(&mac);
        let mut chunks = Vec::new();
        let mut left = packed;
        while left > 0 {
            let data = &mut buffer[..left.min(CHUNK as u64) as usize];
            file.read_exact(data)?;
            mac.update(data);
            chunks.push(digest::digest(&digest::SHA256, data));
            left -= data.len() as u64;
        }
        let mut tag = [0; TAG];
        file.read_exact(&mut tag)?;
        ensure!(
            bool::from(tag.ct_eq(&mac.sign().as_ref()[..TAG])),
            "ZIP authentication failed"
        );
        let cipher = match aes.strength {
            1 => cipher::<ctr::Ctr128LE<aes::Aes128>>(key)?,
            2 => cipher::<ctr::Ctr128LE<aes::Aes192>>(key)?,
            3 => cipher::<ctr::Ctr128LE<aes::Aes256>>(key)?,
            _ => anyhow::bail!("unsupported ZIP AES strength"),
        };
        authenticated.push(Authenticated {
            start,
            packed,
            cipher,
            chunks,
        });
    }
    Ok(authenticated)
}

impl Authenticated {
    pub fn reader(self, file: &mut Parts) -> impl Read + Seek + '_ {
        Decrypt {
            file,
            verified: self,
            pos: 0,
            loaded: None,
            buffer: Vec::new(),
        }
    }
}

struct Decrypt<'a> {
    file: &'a mut Parts,
    verified: Authenticated,
    pos: u64,
    loaded: Option<usize>,
    buffer: Vec<u8>,
}

// XZ reads its footer and index before returning to the first block. All
// offsets are relative to the ciphertext, excluding the AES header and tag.
impl Seek for Decrypt<'_> {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        self.pos = match from {
            SeekFrom::Start(pos) => Some(pos),
            SeekFrom::Current(delta) => self.pos.checked_add_signed(delta),
            SeekFrom::End(delta) => self.verified.packed.checked_add_signed(delta),
        }
        .filter(|&pos| pos <= self.verified.packed)
        .ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.pos)
    }
}

impl Read for Decrypt<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.pos == self.verified.packed {
            return Ok(0);
        }
        let index = (self.pos / CHUNK as u64) as usize;
        let offset = index as u64 * CHUNK as u64;
        if self.loaded != Some(index) {
            self.loaded = None;
            let len = (self.verified.packed - offset).min(CHUNK as u64) as usize;
            self.buffer.resize(len, 0);
            self.file
                .seek(SeekFrom::Start(self.verified.start + offset))?;
            self.file.read_exact(&mut self.buffer)?;
            let expected = self
                .verified
                .chunks
                .get(index)
                .ok_or(io::ErrorKind::InvalidData)?;
            if expected.as_ref() != digest::digest(&digest::SHA256, &self.buffer).as_ref() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            self.verified.cipher.decrypt_at(offset, &mut self.buffer)?;
            self.loaded = Some(index);
        }
        let n = (&self.buffer[(self.pos - offset) as usize..]).read(buf)?;
        self.pos += n as u64;
        Ok(n)
    }
}

#[cfg(test)]
#[test]
fn archive_zip_aes_seeks_recheck_chunks_and_use_absolute_ctr_offsets() -> Result<()> {
    // Zero ciphertext and AES-128 key. Expected slices generated with
    // OpenSSL for counters 1, 65536 and 65537.
    let data = vec![0; CHUNK + 8];
    let mut file = tempfile::tempfile()?;
    file.write_all(&data)?;
    file.rewind()?;
    let mut parts = Parts::open(
        std::path::Path::new("."),
        file.try_clone()?,
        data.len() as u64,
        None,
        stream::zip_volume_name,
    )?;
    let verified = Authenticated {
        start: 0,
        packed: data.len() as u64,
        chunks: data
            .chunks(CHUNK)
            .map(|b| digest::digest(&digest::SHA256, b))
            .collect(),
        cipher: cipher::<ctr::Ctr128LE<aes::Aes128>>(&[0; 16])?,
    };
    let mut reader = verified.reader(&mut parts);
    assert!(reader.seek(SeekFrom::Current(-1)).is_err());
    assert!(reader.seek(SeekFrom::End(1)).is_err());
    let mut buf = [0; 16];
    reader.seek(SeekFrom::End(-16))?;
    reader.read_exact(&mut buf)?;
    assert_eq!(
        buf,
        [62, 159, 182, 103, 237, 57, 130, 158, 21, 233, 236, 10, 200, 28, 160, 149]
    );
    assert_eq!(reader.read(&mut buf)?, 0);
    reader.rewind()?;
    reader.read_exact(&mut buf[..8])?;
    assert_eq!(buf[..8], [71, 113, 24, 22, 233, 29, 111, 240]);

    file.seek(SeekFrom::End(-1))?;
    file.write_all(&[1])?;
    reader.seek(SeekFrom::End(-8))?;
    assert!(reader.read_exact(&mut buf[..8]).is_err());
    Ok(())
}
