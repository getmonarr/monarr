//! Vorbis I, sections 3–5. Walk the setup packet and its codebooks to reach
//! the mode table. Each packet's mode gives the block size needed to check
//! page timestamps. Integrity checks still require a decoder for the audio.
use std::collections::BTreeSet;

pub(super) struct Stream {
    pub channels: u8,
    pub rate: u64,
    pub nominal: Option<u32>,
    blocks: [u32; 2],
    modes: Vec<bool>,
    previous: Option<bool>,
    next: Option<bool>,
}

struct Residue {
    end: u32,
    interleaved: bool,
}

impl Stream {
    pub fn identification(data: &[u8]) -> Option<Self> {
        if data.len() != 30 || !data.starts_with(b"\x01vorbis\0\0\0\0") || data[29] != 1 {
            return None;
        }
        let channels = data[11];
        let rate = u32::from_le_bytes(data[12..16].try_into().ok()?);
        let max_rate = i32::from_le_bytes(data[16..20].try_into().ok()?);
        let nominal = i32::from_le_bytes(data[20..24].try_into().ok()?);
        let min_rate = i32::from_le_bytes(data[24..28].try_into().ok()?);
        let small = data[28] & 15;
        let large = data[28] >> 4;
        if !(1..=8).contains(&channels)
            || !(8000..=192000).contains(&rate)
            // Some encoders write negative sentinel bitrates and some
            // demuxers expose these as multi-gigabit unsigned values.
            || nominal < 0
            || (max_rate > 0 && (min_rate > max_rate || nominal > max_rate))
            || (nominal > 0 && min_rate > nominal)
            || !(6..=13).contains(&small)
            || !(small..=13).contains(&large)
        {
            return None;
        }
        Some(Self {
            channels,
            rate: rate.into(),
            nominal: (nominal > 0).then_some(nominal as u32),
            blocks: [1 << small, 1 << large],
            modes: Vec::new(),
            previous: None,
            next: None,
        })
    }

    pub fn ready(&self) -> bool {
        !self.modes.is_empty()
    }

    pub fn setup(&mut self, packet: &[u8]) -> Option<()> {
        let mut input = Bits::new(packet.strip_prefix(b"\x05vorbis")?);
        let books = input.codebooks()?;
        for _ in 0..=input.read(6)? {
            input.expect(16, 0)?; // Time domain transforms
        }
        let floors = input.read(6)? + 1;
        for _ in 0..floors {
            input.floor(books, self.blocks[1])?;
        }
        let mut residues = Vec::new();
        let channels = u32::from(self.channels);
        for _ in 0..=input.read(6)? {
            residues.push(input.residue(books, channels, self.blocks[1])?);
        }
        let mut mappings = Vec::new();
        for _ in 0..=input.read(6)? {
            mappings.push(input.mapping(channels, floors, &residues)?);
        }
        let count = input.read(6)? + 1;
        let mut modes = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let long = input.read(1)? == 1;
            input.expect(16, 0)?; // Window type
            input.expect(16, 0)?; // Transform type
            let span = *mappings.get(input.read(8)? as usize)?;
            if span > self.blocks[long as usize] / 2 {
                return None;
            }
            modes.push(long);
        }
        input.expect(1, 1)?;
        let padding = input.data.len() * 8 - input.pos;
        if padding > 7 {
            return None;
        }
        input.expect(padding as u32, 0)?;
        self.modes = modes;
        Some(())
    }

    pub fn samples(&mut self, packet: &[u8]) -> Option<u64> {
        let mut input = Bits::new(packet);
        input.expect(1, 0)?;
        let mode = input.read(width(self.modes.len().checked_sub(1)? as u32))?;
        let long = *self.modes.get(mode as usize)?;
        if self.next.is_some_and(|v| v != long) {
            return None;
        }
        self.next = if long {
            let previous = input.read(1)? != 0;
            if self.previous.is_some_and(|v| v != previous) {
                return None;
            }
            Some(input.read(1)? != 0)
        } else {
            None
        };
        // Even a silent packet needs one floor-present bit per channel.
        input.skip(u32::from(self.channels))?;
        // The first window only primes the overlap. Each later advance is
        // one quarter of each adjacent window (including transitions).
        let previous = self.previous.replace(long);
        Some(previous.map_or(0, |p| {
            u64::from((self.blocks[p as usize] + self.blocks[long as usize]) / 4)
        }))
    }
}

fn width(value: u32) -> u32 {
    u32::BITS - value.leading_zeros()
}

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn skip(&mut self, n: u32) -> Option<()> {
        let end = self.pos.checked_add(n as usize)?;
        if end > self.data.len() * 8 {
            return None;
        }
        self.pos = end;
        Some(())
    }

    fn read(&mut self, n: u32) -> Option<u32> {
        // Fields in this projection use at most 24 bits, LSB first.
        if n > 24 {
            return None;
        }
        let start = self.pos;
        self.skip(n)?;
        let mut word = 0u32;
        for (i, &byte) in self.data[start / 8..self.pos.div_ceil(8)]
            .iter()
            .enumerate()
        {
            word |= u32::from(byte) << (8 * i);
        }
        Some((word >> (start % 8)) & ((1 << n) - 1))
    }

    fn expect(&mut self, n: u32, value: u32) -> Option<()> {
        (self.read(n)? == value).then_some(())
    }

    fn index(&mut self, n: u32, count: u32) -> Option<()> {
        (self.read(n)? < count).then_some(())
    }

    fn codebooks(&mut self) -> Option<u32> {
        let count = self.read(8)? + 1;
        // A few bytes of ordered lengths can describe millions of entries.
        // Keep counts only, with a further bound on work for sparse books.
        let mut remaining = 262_144u32;
        for _ in 0..count {
            self.expect(24, 0x564342)?;
            let dimensions = self.read(16)?;
            let entries = self.read(24)?;
            if !(1..=16).contains(&dimensions) || !(1..=65_536).contains(&entries) {
                return None;
            }
            remaining = remaining.checked_sub(entries)?;
            let mut lengths = [0u32; 32];
            if self.read(1)? != 0 {
                let start = self.read(5)? as usize;
                let mut left = entries;
                for length in &mut lengths[start..] {
                    if left == 0 {
                        break;
                    }
                    *length = self.read(width(left))?;
                    left = left.checked_sub(*length)?;
                }
                if left != 0 {
                    return None;
                }
            } else {
                let sparse = self.read(1)? != 0;
                for _ in 0..entries {
                    if !sparse || self.read(1)? != 0 {
                        lengths[self.read(5)? as usize] += 1;
                    }
                }
            }
            // Check the prefix tree for collisions or holes. A one-symbol
            // codebook using the single bit 0 is the permitted exception.
            let mut slots = 1u64;
            for n in lengths {
                slots = (slots * 2).checked_sub(u64::from(n))?;
            }
            if slots != 0 && !(lengths[0] == 1 && slots == 1 << 31) {
                return None;
            }
            let values = match self.read(4)? {
                0 => continue,
                1 => lookup_values(entries, dimensions),
                2 => entries * dimensions,
                _ => return None,
            };
            self.skip(64)?; // Minimum and delta
            let bits = self.read(4)? + 1;
            self.skip(1)?; // Sequence flag
            self.skip(values * bits)?;
        }
        Some(count)
    }

    fn floor(&mut self, books: u32, block: u32) -> Option<()> {
        self.expect(16, 1)?; // Only floor type 1
        let count = self.read(5)? as usize;
        let mut classes = [0; 31];
        let mut used = 0;
        for class in &mut classes[..count] {
            *class = self.read(4)? as usize;
            used = used.max(*class + 1);
        }
        let mut sizes = [0; 16];
        for size in &mut sizes[..used] {
            *size = self.read(3)? + 1;
            let bits = self.read(2)?;
            if bits != 0 {
                self.index(8, books)?;
            }
            for _ in 0..(1 << bits) {
                self.index(8, books + 1)?; // Zero denotes no subclass book
            }
        }
        self.skip(2)?;
        let range = self.read(4)?;
        if (1 << range) > block / 2 {
            return None;
        }
        let mut coordinates = BTreeSet::from([0, 1 << range]);
        for class in &classes[..count] {
            for _ in 0..sizes[*class] {
                if !coordinates.insert(self.read(range)?) || coordinates.len() > 65 {
                    return None;
                }
            }
        }
        Some(())
    }

    fn residue(&mut self, books: u32, channels: u32, block: u32) -> Option<Residue> {
        let kind = self.read(16)?;
        let start = self.read(24)?;
        let end = self.read(24)?;
        let limit = (block / 2) * if kind == 2 { channels } else { 1 };
        if kind > 2 || start > end || end > limit {
            return None;
        }
        let partition = self.read(24)? + 1;
        if partition > limit {
            return None;
        }
        let classes = self.read(6)? + 1;
        self.index(8, books)?;
        let mut used = 0;
        for _ in 0..classes {
            used += self.read(3)?.count_ones();
            if self.read(1)? != 0 {
                used += self.read(5)?.count_ones();
            }
        }
        for _ in 0..used {
            self.index(8, books)?;
        }
        Some(Residue {
            end,
            interleaved: kind == 2,
        })
    }

    // A mode must have room for every referenced residue. Only type 2
    // shares its end offset across the channels assigned to a submap.
    fn mapping(&mut self, channels: u32, floors: u32, residues: &[Residue]) -> Option<u32> {
        self.expect(16, 0)?;
        let submaps = if self.read(1)? == 1 {
            self.read(4)? + 1
        } else {
            1
        };
        if self.read(1)? == 1 {
            let bits = width(channels - 1);
            for _ in 0..=self.read(8)? {
                let a = self.read(bits)?;
                let b = self.read(bits)?;
                if a == b || a >= channels || b >= channels {
                    return None;
                }
            }
        }
        self.expect(2, 0)?;
        let mut counts = [0u32; 16];
        let counts = &mut counts[..submaps as usize];
        for _ in 0..channels {
            let index = if submaps > 1 { self.read(4)? } else { 0 };
            *counts.get_mut(index as usize)? += 1;
        }
        let mut span = 0;
        for &count in counts.iter() {
            self.expect(8, 0)?;
            self.index(8, floors)?;
            let residue = residues.get(self.read(8)? as usize)?;
            if count == 0 {
                return None;
            }
            let n = if residue.interleaved { count } else { 1 };
            span = span.max(residue.end.div_ceil(n));
        }
        Some(span)
    }
}

// Largest integer b satisfying b^dimensions <= entries. No floating
// rounding or loop proportional to the number of possible vectors.
fn lookup_values(entries: u32, dimensions: u32) -> u32 {
    let (mut low, mut high) = (1, entries + 1);
    while high - low > 1 {
        let mid = (low + high) / 2;
        if mid.checked_pow(dimensions).is_some_and(|v| v <= entries) {
            low = mid;
        } else {
            high = mid;
        }
    }
    low
}

#[cfg(test)]
mod tests {
    use super::*;

    // A minimal silent mono stream. One two-symbol codebook, one floor 1,
    // residue and mapping, then two modes with 64- and 256-sample windows.
    // The four packets advance 0, 80, 128 and 80 samples before end trim.
    const ID: &[u8] = b"\x01vorbis\0\0\0\0\x01\x40\x1f\0\0\0\0\0\0\x20\x4e\0\0\0\0\0\0\x86\x01";
    const TAGS: &[u8] = b"\x03vorbis\0\0\0\0\0\0\0\0\x01";
    const SETUP: &[u8] = b"\x05vorbis\0BCV\x01\0\x02\0\0\0\0\0\0\0\x10\0\0\x30\x20\0\
        \0\0\0\0\x04\0\0\0\0\0\0\0\0\0\0\0\0\0\x02\0\0\0\0\0\x01\0\0\0\0\x02";

    fn page(flags: u8, sequence: u32, granule: u64, packets: &[&[u8]]) -> Vec<u8> {
        let mut data = b"OggS\0".to_vec();
        data.push(flags);
        data.extend(granule.to_le_bytes());
        data.extend(42u32.to_le_bytes());
        data.extend(sequence.to_le_bytes());
        data.extend([0; 4]);
        data.push(packets.len() as u8);
        data.extend(packets.iter().map(|p| p.len() as u8));
        data.extend(packets.concat());
        let sum = crate::ogg::crc(&data);
        data[22..26].copy_from_slice(&sum.to_le_bytes());
        data
    }

    #[test]
    fn vorbis_granules_must_match_overlap_and_end_trim() {
        let path = tempfile::NamedTempFile::new().unwrap();
        let probe = |a: u64, b: u64, packets: &[u8]| {
            let mut bytes = page(2, 0, 0, &[ID]);
            bytes.extend(page(0, 1, 0, &[TAGS, SETUP]));
            bytes.extend(page(0, 2, a, &[&[0], &[10]]));
            bytes.extend(page(4, 3, b, &[&packets[..1], &packets[1..]]));
            std::fs::write(path.path(), bytes).unwrap();
            crate::probe(path.path()).unwrap()
        };
        let valid = probe(80, 280, &[6, 0]).unwrap();
        assert_eq!(valid["streams"][0]["codec_name"], "vorbis");
        assert_eq!(valid["streams"][0]["duration_ts"], 280);
        assert_eq!(valid["format"]["duration"], "0.035000");
        for (a, b, packets) in [
            (79, 280, &[6, 0][..]), // Interior granule drift
            (80, 289, &[6, 0]),     // Clock advances past the last packet
            (80, 208, &[6, 0]),     // End trim removes the entire last packet
            (80, 280, &[2, 0]),     // Incorrect previous-window flag
            (80, 280, &[14, 0]),    // Incorrect next-window flag
            (80, 280, &[6, 1]),     // Non-audio packet
            (80, 280, &[6]),        // Empty final packet
        ] {
            assert!(probe(a, b, packets).is_none());
        }
    }

    #[test]
    fn vorbis_requires_a_complete_consistent_setup_before_trusting_modes() {
        for (pos, value) in [(7, 1), (11, 0), (11, 9), (23, 255), (28, 0x68), (29, 0)] {
            let mut bad = ID.to_vec();
            bad[pos] = value;
            assert!(Stream::identification(&bad).is_none());
        }
        let mut stream = Stream::identification(ID).unwrap();
        for end in 0..SETUP.len() {
            assert!(stream.setup(&SETUP[..end]).is_none());
            assert!(!stream.ready());
        }
        // Invalid magic, codebooks, transform, floor, residue span,
        // mapping and framing. A residue of 33 fits only the long mode.
        for (pos, mask) in [
            (0, 1),
            (8, 1),
            (11, 1),
            (11, 16),
            (15, 128),
            (16, 4),
            (18, 128),
            (24, 64),
            (30, 64),
            (55, 128),
            (56, 2),
        ] {
            let mut bad = SETUP.to_vec();
            bad[pos] ^= mask;
            assert!(stream.setup(&bad).is_none(), "accepted byte {pos}");
            assert!(!stream.ready());
        }
        assert!(stream.setup(&[SETUP, &[0]].concat()).is_none());
        stream.setup(SETUP).unwrap();
        assert!(stream.ready());
    }
}
