//! Read-only 7z decoder. The container parser owns the budgets and checksums,
//! codecs see bounded byte streams, and only the parent can create files.
mod header;
#[cfg(test)]
mod tests;

use super::{bzip, deflate, parts::Parts, stream, Listing, Operation, MAX_BYTES};
use anyhow::{ensure, Context, Result};
use crc32fast::Hasher;
use header::Header;
use lzma_rust2::{
    filter::{bcj::BcjReader, delta::DeltaReader},
    Lzma2Reader, LzmaReader,
};
use std::fs::File;
use std::io::{self, BufReader, Read};
use std::path::Path;

const MAX_HEADER: u64 = stream::MAX_METADATA;
const SIGNATURE_BYTES: u64 = 32;

enum Codec {
    Copy,
    Deflate,
    Bzip2,
    Lzma(u8, u32),
    Lzma2(u32),
}

#[derive(Clone, Copy)]
enum Filter {
    X86,
    Arm,
    Arm64,
    ArmThumb,
    PowerPc,
    Sparc,
    Ia64,
    RiscV,
    Delta(usize),
}

#[derive(Clone, Copy, Default)]
struct Stream {
    size: u64,
    crc: Option<u32>,
}

struct Block {
    packed: Stream,
    codec: Codec,
    filter: Option<Filter>,
    output: Stream,
    members: Vec<Stream>,
}

// The legacy LZMA range reader can suppress an underlying read error. Track
// short reads independently at the codec boundary, including split volumes.
struct Packed<'a> {
    input: BufReader<io::Take<&'a mut Parts>>,
    left: u64,
    crc: Option<Hasher>,
    failed: bool,
}

impl<'a> Packed<'a> {
    fn new(parts: &'a mut Parts, stream: Stream) -> Self {
        Self {
            input: BufReader::with_capacity(64 << 10, parts.take(stream.size)),
            left: stream.size,
            crc: stream.crc.map(|_| Hasher::new()),
            failed: false,
        }
    }
}

impl Read for Packed<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let result = self.input.read(buf);
        match result {
            Ok(0) if !buf.is_empty() => self.failed = true,
            Ok(n) => {
                self.left -= n as u64;
                if let Some(crc) = &mut self.crc {
                    crc.update(&buf[..n]);
                }
            }
            Err(_) => self.failed = true,
        }
        result
    }
}

enum Chunk<'a> {
    Begin,
    Data(&'a [u8]),
}

impl Block {
    fn decode(
        &self,
        parts: &mut Parts,
        buffer: &mut [u8],
        mut target: impl FnMut(Chunk<'_>) -> Result<()>,
    ) -> Result<()> {
        let start = parts.position();
        let mut source = Packed::new(parts, self.packed);
        let mut folder_crc = self.output.crc.map(|_| Hasher::new());
        let mut members = |decoder: &mut dyn Read| -> Result<()> {
            for member in &self.members {
                target(Chunk::Begin)?;
                let mut crc = Hasher::new();
                let mut left = member.size;
                while left > 0 {
                    let n = left.min(buffer.len() as u64) as usize;
                    let bytes = &mut buffer[..n];
                    decoder.read_exact(bytes)?;
                    if member.crc.is_some() {
                        crc.update(bytes);
                    }
                    if let Some(all) = &mut folder_crc {
                        all.update(bytes);
                    }
                    target(Chunk::Data(bytes))?;
                    left -= n as u64;
                }
                if let Some(expected) = member.crc {
                    ensure!(crc.finalize() == expected, "7z member checksum mismatch");
                }
            }
            Ok(())
        };
        let mut unpack = |decoder: &mut dyn Read| -> Result<()> {
            // One filter spans the whole solid folder. BCJ may buffer a
            // partial instruction across members. Limit its lookahead so it
            // cannot consume excess bytes before the codec's EOF checks.
            let mut input = decoder.take(self.output.size);
            match self.filter {
                None => members(&mut input)?,
                Some(Filter::X86) => members(&mut BcjReader::new_x86(&mut input, 0))?,
                Some(Filter::Arm) => members(&mut BcjReader::new_arm(&mut input, 0))?,
                Some(Filter::Arm64) => members(&mut BcjReader::new_arm64(&mut input, 0))?,
                Some(Filter::ArmThumb) => members(&mut BcjReader::new_arm_thumb(&mut input, 0))?,
                Some(Filter::PowerPc) => members(&mut BcjReader::new_ppc(&mut input, 0))?,
                Some(Filter::Sparc) => members(&mut BcjReader::new_sparc(&mut input, 0))?,
                Some(Filter::Ia64) => members(&mut BcjReader::new_ia64(&mut input, 0))?,
                Some(Filter::RiscV) => members(&mut BcjReader::new_riscv(&mut input, 0))?,
                Some(Filter::Delta(distance)) => {
                    members(&mut DeltaReader::new(&mut input, distance))?
                }
            }
            ensure!(input.limit() == 0, "short 7z filter input");
            Ok(())
        };
        // No preset dictionary is allowed, so a tiny folder can never
        // reference more history than its own output, regardless of its
        // declared window. Keep the codec's minimum allocation.
        let window = self.output.size.clamp(4096, 64 << 20) as u32;
        match self.codec {
            Codec::Copy => {
                ensure!(
                    self.output.size == self.packed.size,
                    "7z copy size mismatch"
                );
                unpack(&mut source)?;
            }
            Codec::Deflate => deflate::decode(&mut source, self.packed.size, unpack)?,
            Codec::Bzip2 => bzip::decode(&mut source, self.packed.size, unpack)?,
            Codec::Lzma(p, dict) => {
                // Known length mode catches a pending match past the last
                // byte, even when the range reader consumed the whole input.
                let dict = dict.min(window);
                let mut decoder =
                    LzmaReader::new_with_props(&mut source, self.output.size, p, dict, None)?;
                unpack(&mut decoder)?;
                drop(decoder);
                if source.left > 0 {
                    // A liblzma end marker can still need seven bytes here
                    // (observed with a Delta-filtered folder). Require the
                    // replay to consume all of them and emit exactly the
                    // declared size. Never publish bytes from this pass.
                    ensure!(!source.failed && source.left <= 7, "7z LZMA trailing input");
                    drop(source);
                    parts.jump(start)?;
                    source = Packed::new(parts, self.packed);
                    let decoder = LzmaReader::new_with_props(&mut source, u64::MAX, p, dict, None)?;
                    let size = io::copy(&mut decoder.take(self.output.size + 1), &mut io::sink())?;
                    ensure!(size == self.output.size, "incorrect 7z LZMA end marker");
                }
            }
            Codec::Lzma2(dict) => {
                let mut decoder = Lzma2Reader::new(&mut source, dict.min(window), None);
                unpack(&mut decoder)?;
                ensure!(decoder.read(&mut [0])? == 0, "excess 7z LZMA2 output");
            }
        }
        ensure!(!source.failed && source.left == 0, "wrong 7z packed length");
        if let Some(crc) = source.crc {
            ensure!(
                Some(crc.finalize()) == self.packed.crc,
                "7z packed checksum mismatch"
            );
        }
        if let Some(crc) = folder_crc {
            ensure!(
                Some(crc.finalize()) == self.output.crc,
                "7z folder checksum mismatch"
            );
        }
        Ok(())
    }
}

fn read_header(parts: &mut Parts, bytes: u64, buffer: &mut [u8]) -> Result<(Vec<u8>, u64)> {
    let mut sig = [0u8; SIGNATURE_BYTES as usize];
    parts.read_exact(&mut sig)?;
    ensure!(
        &sig[..7] == b"7z\xbc\xaf\x27\x1c\0" && sig[7] <= 4,
        "invalid 7z signature"
    );
    ensure!(
        crc32fast::hash(&sig[12..]) == u32::from_le_bytes(sig[8..12].try_into()?),
        "7z start checksum"
    );
    let end = u64::from_le_bytes(sig[12..20].try_into()?);
    let len = u64::from_le_bytes(sig[20..28].try_into()?);
    ensure!(
        (1..=MAX_HEADER).contains(&len) && bytes.checked_sub(SIGNATURE_BYTES + len) == Some(end),
        "7z next header boundary"
    );
    parts.jump(SIGNATURE_BYTES + end)?;
    let mut data = vec![0; len as usize];
    parts.read_exact(&mut data)?;
    ensure!(
        crc32fast::hash(&data) == u32::from_le_bytes(sig[28..].try_into()?),
        "7z next header checksum"
    );
    let mut header = Header(&data);
    if !header.accept(0x17) {
        return Ok((data, end));
    }
    let (start, blocks) = header.streams(end, MAX_HEADER)?;
    header.finish()?;
    ensure!(
        blocks.len() == 1 && blocks[0].members.len() == 1 && blocks[0].packed.size <= MAX_HEADER,
        "complex 7z encoded header"
    );
    parts.jump(SIGNATURE_BYTES + start)?;
    let mut plain = Vec::with_capacity(blocks[0].output.size as usize);
    blocks[0].decode(parts, buffer, |chunk| {
        if let Chunk::Data(bytes) = chunk {
            plain.extend_from_slice(bytes);
        }
        Ok(())
    })?;
    Ok((plain, start))
}

pub(super) fn process(
    dir: &Path,
    file: File,
    bytes: u64,
    request: Option<(u64, usize)>,
    list: &mut Listing<'_>,
) -> Result<()> {
    let mut parts = Parts::open(dir, file, bytes, request, stream::seven_volume_name)?;
    let bytes = parts.len();
    list.remaining = MAX_BYTES.min(bytes * 1000);
    let mut buffer = vec![0; 128 << 10];
    let (data, end) = read_header(&mut parts, bytes, &mut buffer)?;
    let mut header = Header(&data);
    header.expect(1)?;
    let blocks = if header.accept(4) {
        let (start, blocks) = header.streams(end, list.remaining)?;
        ensure!(start == 0, "7z prefix data");
        blocks
    } else {
        ensure!(end == 0, "unclaimed 7z data");
        Vec::new()
    };
    let entries = header.files()?;
    header.expect(0)?;
    header.finish()?;
    let mut streams = blocks.iter().flat_map(|block| &block.members);
    let mut plan = Vec::with_capacity(entries.len());
    for entry in entries {
        let size = if entry.has_data {
            streams.next().context("missing 7z stream")?.size
        } else {
            0
        };
        let selected = list.entry(&entry.name, entry.directory, size)?;
        plan.push((entry, size, selected));
    }
    ensure!(streams.next().is_none(), "unclaimed 7z stream");
    if matches!(list.op, Operation::List { .. }) {
        return Ok(());
    }
    if !blocks.is_empty() {
        parts.jump(SIGNATURE_BYTES)?;
    }
    let mut plan = plan.into_iter();
    for block in blocks {
        let mut selected = false;
        block.decode(&mut parts, &mut buffer, |chunk| match chunk {
            Chunk::Data(bytes) => {
                if selected {
                    list.out.write_all(bytes)?;
                }
                Ok(())
            }
            Chunk::Begin => {
                for (entry, size, emit) in plan.by_ref() {
                    if emit {
                        list.frame(&entry.name, entry.directory, size)?;
                    }
                    if entry.has_data {
                        selected = emit;
                        return Ok(());
                    }
                }
                anyhow::bail!("missing 7z member")
            }
        })?;
    }
    for (entry, size, emit) in plan {
        ensure!(!entry.has_data, "incomplete 7z stream");
        if emit {
            list.frame(&entry.name, entry.directory, size)?;
        }
    }
    Ok(())
}
