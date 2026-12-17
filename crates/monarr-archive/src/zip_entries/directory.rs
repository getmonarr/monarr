//! PKWARE APPNOTE 4.3.12–16 and 8.5. Only split ZIPs use disk-relative
//! offsets. A byte-split .zip.001 has one logical disk, even across headers.
use super::{Parts, MAX_ENTRIES, MAX_METADATA};
use anyhow::{ensure, Context, Result};
use std::io::{Read, Seek, SeekFrom};

pub(super) struct Disks {
    ends: Vec<u64>,
}

impl Disks {
    pub fn new(input: &Parts, split: bool) -> Self {
        Self {
            ends: if split {
                input.ends().to_vec()
            } else {
                vec![input.len()]
            },
        }
    }

    fn last(&self) -> usize {
        self.ends.len() - 1
    }

    pub fn split(&self) -> bool {
        self.last() != 0
    }

    pub fn on_last_disk(&self, at: u64, len: u64) -> Result<bool> {
        Ok(self.record(at, len)? == self.last())
    }

    pub fn absolute(&self, disk: u32, rel: u64) -> Result<u64> {
        let i = disk as usize;
        let end = *self.ends.get(i).context("invalid ZIP disk")?;
        let start = if i == 0 { 0 } else { self.ends[i - 1] };
        ensure!(rel < end - start, "ZIP offset outside disk");
        Ok(start + rel)
    }

    // Compressed data may cross any number of disk boundaries. A local
    // header or central record must be wholly on one disk.
    pub fn record(&self, at: u64, len: u64) -> Result<usize> {
        let disk = self.ends.partition_point(|&end| end <= at);
        let end = self.ends.get(disk).context("ZIP record outside archive")?;
        ensure!(len <= end - at, "ZIP header crosses disks");
        Ok(disk)
    }
}

pub(super) struct Directory {
    pub count: usize,
    pub size: u64,
    pub start: u64,
    here: usize,
}

fn end_record(file: &mut Parts) -> Result<([u8; 22], u64)> {
    // Reject competing end records, even when one has no comment.
    let end = file.len().checked_sub(22).context("missing ZIP footer")?;
    let base = end.saturating_sub(u16::MAX.into());
    file.seek(SeekFrom::Start(base))?;
    let mut tail = vec![0; (end + 22 - base) as usize];
    file.read_exact(&mut tail)?;
    let mut candidates = tail.windows(22).enumerate().filter(|(i, h)| {
        h.starts_with(b"PK\x05\x06")
            && *i + 22 + usize::from(u16::from_le_bytes([h[20], h[21]])) == tail.len()
    });
    let (index, record) = candidates.next().context("missing ZIP footer")?;
    ensure!(candidates.next().is_none(), "ambiguous ZIP comment");
    Ok((record.try_into()?, base + index as u64))
}

impl Directory {
    pub fn read(file: &mut Parts, disks: &Disks) -> Result<Self> {
        let (classic, end) = end_record(file)?;
        ensure!(
            disks.record(end, file.len() - end)? == disks.last(),
            "misplaced ZIP footer"
        );
        let disk = u16::from_le_bytes(classic[4..6].try_into()?);
        let cd = u16::from_le_bytes(classic[6..8].try_into()?);
        let here = u16::from_le_bytes(classic[8..10].try_into()?);
        let count = u16::from_le_bytes(classic[10..12].try_into()?);
        let size = u32::from_le_bytes(classic[12..16].try_into()?);
        let rel = u32::from_le_bytes(classic[16..20].try_into()?);
        let last = disks.last() as u32;
        let (here, count, size, start) = if u32::from(disk) == last
            && cd != u16::MAX
            && here != u16::MAX
            && count != u16::MAX
            && rel != u32::MAX
            && size != u32::MAX
            && disks.absolute(cd.into(), rel.into())? + u64::from(size) == end
        {
            (
                u64::from(here),
                u64::from(count),
                u64::from(size),
                disks.absolute(cd.into(), rel.into())?,
            )
        } else {
            // Require the fixed ZIP64 end and locator on the last disk.
            // Check the location without seeking to a claimed offset.
            let offset = end.checked_sub(76).context("missing ZIP64 footer")?;
            ensure!(
                disks.record(offset, 76)? == disks.last(),
                "misplaced ZIP64 footer"
            );
            file.seek(SeekFrom::Start(offset))?;
            let mut footer = [0; 76];
            file.read_exact(&mut footer)?;
            let cd64 = u32::from_le_bytes(footer[20..24].try_into()?);
            let here64 = u64::from_le_bytes(footer[24..32].try_into()?);
            let count64 = u64::from_le_bytes(footer[32..40].try_into()?);
            let size64 = u64::from_le_bytes(footer[40..48].try_into()?);
            let rel64 = u64::from_le_bytes(footer[48..56].try_into()?);
            let record = u64::from_le_bytes(footer[64..72].try_into()?);
            let start = disks.absolute(cd64, rel64)?;
            ensure!(
                footer[..4] == *b"PK\x06\x06"
                    && u64::from_le_bytes(footer[4..12].try_into()?) == 44
                    && footer[16..20] == last.to_le_bytes()
                    && footer[56..60] == *b"PK\x06\x07"
                    && footer[60..64] == last.to_le_bytes()
                    && disks.absolute(last, record)? == offset
                    && footer[72..76] == (last + 1).to_le_bytes(),
                "invalid ZIP64 footer"
            );
            ensure!(
                (disk == u16::MAX || u32::from(disk) == last)
                    && (cd == u16::MAX || u32::from(cd) == cd64)
                    && (count == u16::MAX || u64::from(count) == count64)
                    && (here == u16::MAX || u64::from(here) == here64)
                    && (size == u32::MAX || u64::from(size) == size64)
                    && (rel == u32::MAX || u64::from(rel) == rel64)
                    && start.checked_add(size64) == Some(offset),
                "conflicting ZIP64 directory"
            );
            (here64, count64, size64, start)
        };
        ensure!(
            count > 0
                && count <= MAX_ENTRIES as u64
                && here <= count
                && size <= MAX_METADATA
                && size >= count * 46,
            "invalid ZIP directory bounds"
        );
        Ok(Self {
            count: count as usize,
            size,
            start,
            here: here as usize,
        })
    }

    pub fn check_count(&self, actual: usize, info_zip: bool) -> Result<()> {
        // Info-ZIP 3.0 omits the first entry moved to a new directory disk
        // from that disk's subtotal. Never relax the total, byte extent,
        // record boundaries, local header checks or member checksums.
        ensure!(
            actual == self.here || (info_zip && actual < self.count && actual == self.here + 1),
            "conflicting ZIP per-disk entry count"
        );
        Ok(())
    }

    // zip 2.x accepts only a single disk. Present a read-only absolute
    // directory over the same payload handles for its independent metadata
    // checks. No bytes on disk change. Local records keep their positions.
    pub fn finish_index(&self, index: &mut Vec<u8>) {
        let bytes = index.len() as u32;
        let count = self.count as u16;
        let start = u32::try_from(self.start).unwrap_or(u32::MAX);
        if start == u32::MAX {
            index.extend(b"PK\x06\x06");
            index.extend(44u64.to_le_bytes());
            index.extend([45, 0, 45, 0]);
            index.extend([0; 8]);
            index.extend(u64::from(count).to_le_bytes());
            index.extend(u64::from(count).to_le_bytes());
            index.extend(u64::from(bytes).to_le_bytes());
            index.extend(self.start.to_le_bytes());
            index.extend(b"PK\x06\x07");
            index.extend([0; 4]);
            index.extend((self.start + u64::from(bytes)).to_le_bytes());
            index.extend(1u32.to_le_bytes());
        }
        index.extend(b"PK\x05\x06");
        index.extend([0; 4]);
        index.extend(count.to_le_bytes());
        index.extend(count.to_le_bytes());
        index.extend(bytes.to_le_bytes());
        index.extend(start.to_le_bytes());
        index.extend([0; 2]);
    }
}
