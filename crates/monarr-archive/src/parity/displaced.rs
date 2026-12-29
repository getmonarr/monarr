//! Locate verified bytes after a deletion or shift. Offsets are hints only.
//! Repair reopens and checks the chosen bytes before feeding the matrix.
use super::{Condition, Rewrite, Set, SliceKey, Source, MAX_STAGED_FILES};
use anyhow::{ensure, Result};
use crc32fast::Hasher;
use rust_par2::SliceHasher;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufReader, ErrorKind, Read, Seek, SeekFrom};
use std::path::Path;

// Separate limits for byte-wise scanning and rehashing CRC candidates.
// Repetitive data or malicious collisions cannot trigger quadratic hashing.
const MAX_SCAN: u64 = 64 << 20;
const MAX_REHASH: u64 = 64 << 20;

pub(super) struct Swaps {
    pub rewrites: BTreeMap<usize, Rewrite>,
    pub unresolved_sizes: HashSet<u64>,
}

/// A length mismatch can be an intact file at another member's path.
/// Consider at most one reciprocal partner per path, and never search
/// outside this set. A failed guess leaves ordinary recovery unchanged.
pub(super) fn swaps(set: &Set, dir: &Path, block: &mut [u8], allowance: &mut u64) -> Result<Swaps> {
    let mut pairs = BTreeMap::new();
    let mut changed = 0;
    let mut excess = 0;
    for (index, member) in set.files.iter().enumerate() {
        let len = match super::checked_metadata(&dir.join(&member.name)) {
            Ok(meta) if meta.is_file() => meta.len(),
            Ok(_) => anyhow::bail!("non-regular PAR2 input"),
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        if len == member.size || len == 0 {
            continue;
        }
        changed += 1;
        ensure!(changed <= MAX_STAGED_FILES, "too many PAR2 repair outputs");
        excess = u64::saturating_add(excess, len.saturating_sub(member.size));
        ensure!(excess <= *allowance, "excessive PAR2 trailing data");
        // Duplicate directed length pairs are ambiguous, even if there is
        // only one candidate in the opposite direction.
        pairs
            .entry((member.size, len))
            .and_modify(|v| *v = None)
            .or_insert(Some(index));
    }
    let mut rewrites = BTreeMap::new();
    for (&(small, large), &shorter) in &pairs {
        if small >= large {
            continue;
        }
        let (Some(a), Some(&Some(b))) = (shorter, pairs.get(&(large, small))) else {
            continue;
        };
        let mut matches = |source: usize, dest: usize| -> Result<bool> {
            let expected = &set.files[dest];
            let input = set.files[source].reopen(dir, Some(expected.size))?;
            Ok(matches!(
                expected.inspect(input, block, |_, _, _| {})?,
                Condition::Intact
            ))
        };
        if matches(a, b)? && matches(b, a)? {
            *allowance -= large - small;
            rewrites.insert(
                a,
                Rewrite {
                    source: b,
                    original_len: large,
                },
            );
            rewrites.insert(
                b,
                Rewrite {
                    source: a,
                    original_len: small,
                },
            );
        }
    }
    // An unpaired member may still be occupying another file's path.
    // Don't mistake it for a damaged prefix followed by disposable data.
    let unresolved_sizes = pairs
        .into_iter()
        .filter_map(|((expected, _), index)| {
            (!index.is_some_and(|i| rewrites.contains_key(&i))).then_some(expected)
        })
        .collect();
    Ok(Swaps {
        rewrites,
        unresolved_sizes,
    })
}

pub(super) struct Region {
    pub member: usize,
    pub start: u64,
    pub end: u64,
}

pub(super) fn find(
    set: &Set,
    dir: &Path,
    block: &mut [u8],
    regions: &[Region],
    damaged: &[(usize, SliceKey)],
    sources: &mut HashMap<SliceKey, Source>,
) -> Result<()> {
    let mut wanted: HashSet<_> = damaged
        .iter()
        .filter_map(|&(_, key)| (!sources.contains_key(&key)).then_some(key))
        .collect();
    let width = set.slice as u64;
    // A single deletion keeps the remaining suffix aligned to EOF, even
    // when the last slice is short. One additional sequential pass at most.
    for region in regions {
        if wanted.is_empty() {
            return Ok(());
        }
        let member = &set.files[region.member];
        let Some(mut file) = member.open(dir)? else {
            continue;
        };
        let len = file.metadata()?.len();
        ensure!(len <= member.size, "oversized PAR2 input");
        let shift = (width - (member.size - len) % width) % width;
        if shift == 0 {
            continue;
        }
        let mut offset = region.start + shift;
        let end = len.min(region.end);
        if offset >= end {
            continue;
        }
        file.seek(SeekFrom::Start(offset))?;
        let mut input = BufReader::new(file);
        while offset < end && !wanted.is_empty() {
            // Only the actual end of a member can supply a short tail.
            let n = (len - offset).min(width) as usize;
            input.read_exact(&mut block[..n])?;
            let sum = SliceHasher::checksum(&block[..n], width);
            let key = (sum.md5, sum.crc32, n);
            if wanted.remove(&key) {
                sources.insert(
                    key,
                    Source {
                        member: region.member,
                        offset,
                    },
                );
            }
            offset += width;
        }
    }

    // Interior changes can have a different displacement from the end.
    // Try each nonaligned full window between adjacent aligned blocks.
    wanted.retain(|&(_, _, n)| n == set.slice);
    if wanted.is_empty() || !regions.iter().any(|r| r.end - r.start > width) {
        return Ok(());
    }
    let mut roll = Rolling::new(block, &wanted);
    let mut other = vec![0; set.slice];
    let (mut prev, mut next) = (&mut *block, other.as_mut_slice());
    let mut remaining = MAX_SCAN;
    for region in regions {
        if remaining <= width || wanted.is_empty() {
            break;
        }
        let Some(mut file) = set.files[region.member].open(dir)? else {
            continue;
        };
        let end = region.end.min(file.metadata()?.len());
        let mut left = end.saturating_sub(region.start).min(remaining);
        if left <= width {
            continue;
        }
        remaining -= left;
        file.seek(SeekFrom::Start(region.start))?;
        let mut input = BufReader::new(file.take(left));
        input.read_exact(prev)?;
        left -= width;
        let mut offset = region.start;
        while left > 0 && !wanted.is_empty() {
            let n = left.min(width) as usize;
            input.read_exact(&mut next[..n])?;
            let mut state = crc32fast::hash(prev) ^ roll.bias;
            for i in 0..n.min(set.slice - 1) {
                let crc = roll.advance(&mut state, prev[i], next[i]);
                if !roll.possible[crc as u16 as usize] {
                    continue;
                }
                let Some(count) = roll.crcs.get_mut(&crc) else {
                    continue;
                };
                if roll.budget < width {
                    return Ok(());
                }
                roll.budget -= width;
                let mut check = SliceHasher::new(width);
                check.update(&prev[i + 1..]);
                check.update(&next[..=i]);
                let sum = check.finish();
                let key = (sum.md5, sum.crc32, set.slice);
                if sum.crc32 == crc && wanted.remove(&key) {
                    sources.insert(
                        key,
                        Source {
                            member: region.member,
                            offset: offset + i as u64 + 1,
                        },
                    );
                    *count -= 1;
                    if *count == 0 {
                        roll.crcs.remove(&crc);
                    }
                    if wanted.is_empty() {
                        return Ok(());
                    }
                }
            }
            left -= n as u64;
            offset += width;
            std::mem::swap(&mut prev, &mut next);
        }
    }
    Ok(())
}

struct Rolling {
    bias: u32,
    outgoing: [u32; 256],
    incoming: [u32; 256],
    possible: Vec<bool>,
    crcs: HashMap<u32, usize>,
    budget: u64,
}

impl Rolling {
    fn new(block: &mut [u8], keys: &HashSet<SliceKey>) -> Self {
        // XOR the CRC of an all-zero block to work with a linear register.
        // Removing a leading byte then takes one XOR with its precomputed
        // contribution. The ordinary reflected CRC update appends a byte.
        block.fill(0);
        let bias = crc32fast::hash(block);
        let mut suffix = Hasher::new();
        suffix.update(&block[1..]);
        let outgoing = std::array::from_fn(|i| {
            let mut h = Hasher::new();
            h.update(&[i as u8]);
            h.combine(&suffix);
            h.finalize() ^ bias
        });
        let incoming = std::array::from_fn(|i| {
            let mut h = Hasher::new_with_initial(!0);
            h.update(&[i as u8]);
            !h.finalize()
        });
        // Avoid a hash table lookup for every byte of a large region.
        let mut possible = vec![false; 1 << 16];
        let mut crcs = HashMap::new();
        for &(_, crc, _) in keys {
            possible[crc as u16 as usize] = true;
            *crcs.entry(crc).or_default() += 1;
        }
        Self {
            bias,
            outgoing,
            incoming,
            possible,
            crcs,
            budget: MAX_REHASH,
        }
    }

    fn advance(&self, state: &mut u32, old: u8, new: u8) -> u32 {
        let tail = *state ^ self.outgoing[old as usize];
        *state = (tail >> 8) ^ self.incoming[(tail as u8 ^ new) as usize];
        *state ^ self.bias
    }
}
