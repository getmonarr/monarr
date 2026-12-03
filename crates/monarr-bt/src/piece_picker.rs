use crate::storage_io::{Bitfield, PieceMap};
use crate::wire::BLOCK_SIZE;
use rand::Rng;
use std::collections::{BTreeMap, HashSet};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockRequest {
    pub index: u32,
    pub begin: u32,
    pub length: u32,
}

#[derive(Debug)]
pub enum BlockOutcome {
    Pending {
        cancel_peers: Vec<u64>,
    },
    Duplicate {
        cancel_peers: Vec<u64>,
    },
    PieceReady {
        index: u32,
        data: Vec<u8>,
        contributors: Vec<u64>,
        cancel_peers: Vec<(u64, u32, u32)>,
    },
}

#[derive(Debug)]
struct BlockSlot {
    begin: u32,
    length: u32,
    received: bool,
    requested_by: Vec<(u64, Instant)>,
    received_from: Option<u64>,
}

#[derive(Debug)]
struct InFlightPiece {
    data: Vec<u8>,
    blocks: Vec<BlockSlot>,
    owner_peer: Option<u64>,
}

impl InFlightPiece {
    fn new(piece_size: usize, owner_peer: Option<u64>) -> Self {
        let step = BLOCK_SIZE as usize;
        let mut blocks = Vec::with_capacity(piece_size.div_ceil(step));
        let mut offset = 0usize;
        while offset < piece_size {
            let len = step.min(piece_size - offset);
            blocks.push(BlockSlot {
                begin: offset as u32,
                length: len as u32,
                received: false,
                requested_by: Vec::new(),
                received_from: None,
            });
            offset += len;
        }
        Self {
            data: vec![0u8; piece_size],
            blocks,
            owner_peer,
        }
    }

    fn all_received(&self) -> bool {
        self.blocks.iter().all(|b| b.received)
    }

    fn release_peer(&mut self, peer_key: u64) {
        if self.owner_peer == Some(peer_key) {
            self.owner_peer = None;
        }
        for b in &mut self.blocks {
            b.requested_by.retain(|(p, _)| *p != peer_key);
        }
    }
}

pub struct PiecePicker {
    have: Bitfield,
    piece_sizes: Vec<usize>,
    availability: Vec<u32>,
    in_flight: BTreeMap<u32, InFlightPiece>,
    max_in_flight_pieces: usize,
    cursor: usize,
    request_timeout: Duration,
    last_timeout_sweep: Instant,
    pub duplicate_blocks: u64,
    pub duplicate_block_bytes: u64,
    pub request_timeouts: u64,
    pub endgame_cancels: u64,
}

impl PiecePicker {
    pub fn new(have: Bitfield, map: &PieceMap) -> Self {
        let count = map.piece_count;
        let piece_sizes = (0..count)
            .map(|i| map.piece_size(i as u32).unwrap_or(0))
            .collect();
        let max_in_flight_pieces =
            ((96 * 1024 * 1024) / map.piece_length.max(16_384) as usize).clamp(32, 256);
        let cursor = if count > 1 {
            rand::thread_rng().gen_range(0..count)
        } else {
            0
        };
        Self {
            have,
            piece_sizes,
            availability: vec![0; count],
            in_flight: BTreeMap::new(),
            max_in_flight_pieces,
            cursor,
            request_timeout: Duration::from_secs(30),
            last_timeout_sweep: Instant::now(),
            duplicate_blocks: 0,
            duplicate_block_bytes: 0,
            request_timeouts: 0,
            endgame_cancels: 0,
        }
    }

    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }

    pub fn have(&self) -> &Bitfield {
        &self.have
    }

    pub fn is_complete(&self) -> bool {
        self.have.is_complete()
    }

    pub fn verified_bytes(&self) -> u64 {
        let mut total = 0u64;
        for (idx, sz) in self.piece_sizes.iter().enumerate() {
            if self.have.has(idx as u32) {
                total = total.saturating_add(*sz as u64);
            }
        }
        total
    }

    pub fn on_peer_bitfield(&mut self, bf: &Bitfield) {
        for idx in 0..self.availability.len().min(bf.piece_count()) {
            if bf.has(idx as u32) {
                self.availability[idx] = self.availability[idx].saturating_add(1);
            }
        }
    }

    pub fn on_peer_have(&mut self, index: u32) {
        if let Some(slot) = self.availability.get_mut(index as usize) {
            *slot = slot.saturating_add(1);
        }
    }

    pub fn on_peer_disconnected(&mut self, peer_key: u64, peer_bf: &Bitfield) {
        for idx in 0..self.availability.len().min(peer_bf.piece_count()) {
            if peer_bf.has(idx as u32) {
                self.availability[idx] = self.availability[idx].saturating_sub(1);
            }
        }
        for piece in self.in_flight.values_mut() {
            piece.release_peer(peer_key);
        }
    }

    pub fn on_peer_choked(&mut self, peer_key: u64) {
        for piece in self.in_flight.values_mut() {
            piece.release_peer(peer_key);
        }
    }

    pub fn on_request_rejected(&mut self, peer_key: u64, index: u32, begin: u32) {
        if let Some(piece) = self.in_flight.get_mut(&index) {
            if let Some(slot) = piece.blocks.iter_mut().find(|b| b.begin == begin) {
                slot.requested_by.retain(|(p, _)| *p != peer_key);
            }
        }
    }

    pub fn next_requests(
        &mut self,
        peer_key: u64,
        peer_bf: &Bitfield,
        max_count: usize,
        now: Instant,
    ) -> Vec<BlockRequest> {
        self.next_requests_with_rate(peer_key, peer_bf, max_count, now, 0)
    }

    pub fn next_requests_with_rate(
        &mut self,
        peer_key: u64,
        peer_bf: &Bitfield,
        max_count: usize,
        now: Instant,
        peer_rate_bps: u64,
    ) -> Vec<BlockRequest> {
        if max_count == 0 || self.is_complete() {
            return Vec::new();
        }

        // Reclaim stale timed-out block requests at most once per second to avoid O(in_flight) scans per block.
        if now.saturating_duration_since(self.last_timeout_sweep) >= Duration::from_secs(1) {
            self.last_timeout_sweep = now;
            let timeout = self.request_timeout;
            for piece in self.in_flight.values_mut() {
                for b in &mut piece.blocks {
                    if !b.received {
                        let before = b.requested_by.len();
                        b.requested_by
                            .retain(|(_, ts)| now.saturating_duration_since(*ts) <= timeout);
                        self.request_timeouts = self
                            .request_timeouts
                            .saturating_add(before.saturating_sub(b.requested_by.len()) as u64);
                    }
                }
            }
        }

        let mut out = Vec::with_capacity(max_count);

        // 1a. Prefer unrequested blocks from pieces owned by this peer or unowned,
        // keeping fast peers on whole pieces without slow-peer tail stragglers.
        for (&piece_idx, piece) in &mut self.in_flight {
            if out.len() >= max_count {
                return out;
            }
            if !peer_bf.has(piece_idx) {
                continue;
            }
            if let Some(owner) = piece.owner_peer {
                if owner != peer_key {
                    continue;
                }
            }
            for b in &mut piece.blocks {
                if out.len() >= max_count {
                    return out;
                }
                if !b.received && b.requested_by.is_empty() {
                    b.requested_by.push((peer_key, now));
                    out.push(BlockRequest {
                        index: piece_idx,
                        begin: b.begin,
                        length: b.length,
                    });
                }
            }
        }

        // 2. Evict orphaned in-flight pieces with zero availability when slots are full,
        // then open missing pieces in strict rarest-first order with cyclic sequential tie-breaking.
        if self.in_flight.len() >= self.max_in_flight_pieces {
            let avail = &self.availability;
            self.in_flight
                .retain(|&idx, _| avail.get(idx as usize).copied().unwrap_or(0) > 0);
        }
        let n_pieces = self.availability.len();
        while n_pieces > 0
            && out.len() < max_count
            && self.in_flight.len() < self.max_in_flight_pieces
        {
            let start = self.cursor % n_pieces;
            let mut best: Option<(u32, u32)> = None;
            for offset in 0..n_pieces {
                let idx = (start + offset) % n_pieces;
                let avail = self.availability[idx];
                let piece_idx = idx as u32;
                if avail == 0
                    || self.have.has(piece_idx)
                    || self.in_flight.contains_key(&piece_idx)
                    || !peer_bf.has(piece_idx)
                {
                    continue;
                }
                if best.is_none_or(|(_, best_avail)| avail < best_avail) {
                    best = Some((piece_idx, avail));
                }
            }
            let Some((next_idx, _)) = best else {
                break;
            };
            self.cursor = (next_idx as usize + 1) % n_pieces;
            let piece_sz = self
                .piece_sizes
                .get(next_idx as usize)
                .copied()
                .unwrap_or(0);
            if piece_sz == 0 {
                self.have.set(next_idx);
                continue;
            }
            let owner = if peer_rate_bps.saturating_mul(20) >= piece_sz as u64 {
                Some(peer_key)
            } else {
                None
            };
            let mut piece = InFlightPiece::new(piece_sz, owner);
            for b in &mut piece.blocks {
                if out.len() >= max_count {
                    break;
                }
                b.requested_by.push((peer_key, now));
                out.push(BlockRequest {
                    index: next_idx,
                    begin: b.begin,
                    length: b.length,
                });
            }
            self.in_flight.insert(next_idx, piece);
        }

        // 1b. If peer still has pipeline room, assist with unrequested blocks of any peer's in-flight piece.
        if out.len() < max_count {
            for (&piece_idx, piece) in &mut self.in_flight {
                if out.len() >= max_count {
                    break;
                }
                if !peer_bf.has(piece_idx) {
                    continue;
                }
                for b in &mut piece.blocks {
                    if out.len() >= max_count {
                        break;
                    }
                    if !b.received && b.requested_by.is_empty() {
                        b.requested_by.push((peer_key, now));
                        out.push(BlockRequest {
                            index: piece_idx,
                            begin: b.begin,
                            length: b.length,
                        });
                    }
                }
            }
        }

        // 3. Endgame mode: when all missing pieces are already in-flight and the remaining
        // tail is bounded (<= 20 pieces), duplicate the oldest straggler blocks onto fast idle
        // peers only after an age gate so fast peers are not needlessly duplicated.
        if out.len() < max_count && self.in_flight.len() <= 20 {
            let any_unopened = (0..self.piece_sizes.len()).any(|i| {
                let idx = i as u32;
                !self.have.has(idx) && !self.in_flight.contains_key(&idx)
            });
            if !any_unopened {
                if self.in_flight.len() > 4 && peer_rate_bps > 0 && peer_rate_bps < 256 * 1024 {
                    return out;
                }
                let min_age = if self.piece_sizes.len() <= 2 {
                    Duration::ZERO
                } else if self.in_flight.len() <= 4 {
                    Duration::from_millis(300)
                } else if self.in_flight.len() <= 10 {
                    Duration::from_millis(500)
                } else {
                    Duration::from_millis(800)
                };
                let endgame_budget = max_count.saturating_sub(out.len()).min(2);
                let mut candidates: Vec<(Instant, u32, usize)> = Vec::new();
                for (&piece_idx, piece) in &self.in_flight {
                    if !peer_bf.has(piece_idx) {
                        continue;
                    }
                    for (b_idx, b) in piece.blocks.iter().enumerate() {
                        if !b.received
                            && b.requested_by.len() < 2
                            && !b.requested_by.iter().any(|(p, _)| *p == peer_key)
                        {
                            let oldest_ts = b
                                .requested_by
                                .iter()
                                .map(|(_, ts)| *ts)
                                .min()
                                .unwrap_or(now);
                            if now.saturating_duration_since(oldest_ts) >= min_age {
                                candidates.push((oldest_ts, piece_idx, b_idx));
                            }
                        }
                    }
                }
                candidates.sort_by_key(|(ts, idx, b_idx)| (*ts, *idx, *b_idx));
                for (_, piece_idx, b_idx) in candidates.into_iter().take(endgame_budget) {
                    if let Some(piece) = self.in_flight.get_mut(&piece_idx) {
                        let b = &mut piece.blocks[b_idx];
                        b.requested_by.push((peer_key, now));
                        out.push(BlockRequest {
                            index: piece_idx,
                            begin: b.begin,
                            length: b.length,
                        });
                    }
                }
            }
        }

        out
    }

    pub fn on_block(
        &mut self,
        peer_key: u64,
        index: u32,
        begin: u32,
        block: &[u8],
    ) -> BlockOutcome {
        let Some(piece) = self.in_flight.get_mut(&index) else {
            if self.have.has(index) {
                self.duplicate_blocks = self.duplicate_blocks.saturating_add(1);
                self.duplicate_block_bytes = self
                    .duplicate_block_bytes
                    .saturating_add(block.len() as u64);
                return BlockOutcome::Duplicate {
                    cancel_peers: Vec::new(),
                };
            }
            return BlockOutcome::Pending {
                cancel_peers: Vec::new(),
            };
        };
        let Some(slot) = piece.blocks.iter_mut().find(|b| b.begin == begin) else {
            return BlockOutcome::Pending {
                cancel_peers: Vec::new(),
            };
        };
        if slot.length as usize != block.len() {
            return BlockOutcome::Pending {
                cancel_peers: Vec::new(),
            };
        }
        if slot.received {
            self.duplicate_blocks = self.duplicate_blocks.saturating_add(1);
            self.duplicate_block_bytes = self
                .duplicate_block_bytes
                .saturating_add(block.len() as u64);
            let cancel_peers: Vec<u64> = slot
                .requested_by
                .iter()
                .map(|(p, _)| *p)
                .filter(|p| *p != peer_key)
                .collect();
            self.endgame_cancels = self
                .endgame_cancels
                .saturating_add(cancel_peers.len() as u64);
            return BlockOutcome::Duplicate { cancel_peers };
        }

        let start = begin as usize;
        piece.data[start..start + block.len()].copy_from_slice(block);
        slot.received = true;
        slot.received_from = Some(peer_key);

        let cancel_peers: Vec<(u64, u32, u32)> = slot
            .requested_by
            .iter()
            .filter(|(p, _)| *p != peer_key)
            .map(|(p, _)| (*p, slot.begin, slot.length))
            .collect();
        self.endgame_cancels = self
            .endgame_cancels
            .saturating_add(cancel_peers.len() as u64);
        slot.requested_by.clear();

        if !piece.all_received() {
            return BlockOutcome::Pending {
                cancel_peers: cancel_peers.into_iter().map(|(p, _, _)| p).collect(),
            };
        }

        let mut contributors = HashSet::new();
        for b in &piece.blocks {
            if let Some(p) = b.received_from {
                contributors.insert(p);
            }
        }
        let data = std::mem::take(&mut piece.data);
        BlockOutcome::PieceReady {
            index,
            data,
            contributors: contributors.into_iter().collect(),
            cancel_peers,
        }
    }

    pub fn commit_verified_piece(&mut self, index: u32) {
        self.in_flight.remove(&index);
        self.have.set(index);
    }

    pub fn fail_piece(&mut self, index: u32) {
        self.in_flight.remove(&index);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metainfo::MetainfoFile;
    use std::path::{Path, PathBuf};

    fn dummy_map(piece_count: usize, piece_length: u64, total_size: u64) -> PieceMap {
        let meta = crate::metainfo::TorrentMetainfo {
            info_hash_v1: [1u8; 20],
            info_hash_v1_hex: "01".repeat(20),
            info_hash_v2_hex: None,
            name: "dummy.bin".into(),
            piece_length,
            pieces_v1: vec![[0u8; 20]; piece_count],
            files: vec![MetainfoFile {
                relative_path: PathBuf::from("dummy.bin"),
                length: total_size,
            }],
            total_size,
            is_single_file: true,
            is_private: true,
            announce: None,
            announce_list: vec![],
            source: None,
            comment: None,
            created_by: None,
        };
        PieceMap::from_metainfo(&meta, Path::new("/tmp"))
    }

    #[test]
    fn rarest_first_selects_scarcest_piece_and_completes() {
        let map = dummy_map(3, 32_768, 98_304);
        let mut picker = PiecePicker::new(Bitfield::new(3), &map);

        let mut p1_bf = Bitfield::new(3);
        p1_bf.set(0);
        p1_bf.set(1);
        p1_bf.set(2);
        let mut p2_bf = Bitfield::new(3);
        p2_bf.set(0);
        p2_bf.set(1);

        // Piece 2 has availability=1 (rarest), pieces 0 & 1 have availability=2.
        picker.on_peer_bitfield(&p1_bf);
        picker.on_peer_bitfield(&p2_bf);

        let now = Instant::now();
        let reqs = picker.next_requests(1, &p1_bf, 2, now);
        assert_eq!(reqs.len(), 2);
        assert!(reqs.iter().all(|r| r.index == 2));

        assert!(matches!(
            picker.on_block(1, reqs[0].index, reqs[0].begin, &vec![0u8; 16_384]),
            BlockOutcome::Pending { .. }
        ));
        match picker.on_block(1, reqs[1].index, reqs[1].begin, &vec![0u8; 16_384]) {
            BlockOutcome::PieceReady { index, data, .. } => {
                assert_eq!(index, 2);
                assert_eq!(data.len(), 32_768);
                picker.commit_verified_piece(index);
            }
            other => panic!("expected PieceReady, got {other:?}"),
        }
        assert!(picker.have().has(2));
        assert_eq!(picker.verified_bytes(), 32_768);
    }

    #[test]
    fn evicts_orphaned_in_flight_piece_on_peer_churn_and_choke_releases_blocks() {
        let map = dummy_map(10, 16_384, 163_840);
        let mut picker = PiecePicker::new(Bitfield::new(10), &map);

        // Peer 1 only has pieces 0..8 and opens all 8 max_in_flight slots.
        let mut p1_bf = Bitfield::new(10);
        for i in 0..8 {
            p1_bf.set(i);
        }
        picker.on_peer_bitfield(&p1_bf);
        let now = Instant::now();
        let reqs1 = picker.next_requests(1, &p1_bf, 8, now);
        assert_eq!(reqs1.len(), 8);
        assert_eq!(picker.in_flight_count(), 8);

        // Choke releases blocks for peer 1 immediately.
        picker.on_peer_choked(1);
        // Disconnect drops availability of pieces 0..8 to 0.
        picker.on_peer_disconnected(1, &p1_bf);

        // Peer 2 connects with only pieces 8..10; orphaned in-flight pieces 0..8 must be evicted.
        let mut p2_bf = Bitfield::new(10);
        p2_bf.set(8);
        p2_bf.set(9);
        picker.on_peer_bitfield(&p2_bf);
        let reqs2 = picker.next_requests(2, &p2_bf, 2, now);
        assert_eq!(reqs2.len(), 2);
        assert!(reqs2.iter().all(|r| r.index == 8 || r.index == 9));
    }

    #[test]
    fn endgame_first_arrival_returns_pending_with_cancels_not_duplicate() {
        let map = dummy_map(1, 32_768, 32_768);
        let mut picker = PiecePicker::new(Bitfield::new(1), &map);
        let mut bf = Bitfield::new(1);
        bf.set(0);
        picker.on_peer_bitfield(&bf);
        picker.on_peer_bitfield(&bf);

        let now = Instant::now();
        let r1 = picker.next_requests(1, &bf, 2, now);
        assert_eq!(r1.len(), 2);
        // Endgame assigns the same pending blocks to peer 2.
        let r2 = picker.next_requests(2, &bf, 2, now);
        assert_eq!(r2.len(), 2);

        match picker.on_block(1, 0, 0, &vec![0u8; 16_384]) {
            BlockOutcome::Pending { cancel_peers } => assert_eq!(cancel_peers, vec![2]),
            other => panic!("expected Pending with cancel_peers=[2], got {other:?}"),
        }
        assert_eq!(picker.duplicate_blocks, 0);
        assert_eq!(picker.duplicate_block_bytes, 0);
        assert_eq!(picker.endgame_cancels, 1);
    }

    #[test]
    fn scaled_in_flight_budget_and_whole_piece_affinity() {
        let map_small = dummy_map(100, 262_144, 100 * 262_144);
        let picker_small = PiecePicker::new(Bitfield::new(100), &map_small);
        assert_eq!(picker_small.max_in_flight_pieces, 256);

        let map_large = dummy_map(16, 4 * 1024 * 1024, 16 * 4 * 1024 * 1024);
        let mut picker = PiecePicker::new(Bitfield::new(16), &map_large);
        assert_eq!(picker.max_in_flight_pieces, 32);

        let mut bf = Bitfield::full(16);
        bf.set(0);
        picker.on_peer_bitfield(&bf);
        picker.on_peer_bitfield(&bf);
        let now = Instant::now();

        // Peer 1 gets first block(s) of piece 0 (taking ownership), peer 2 skips piece 0 in normal mode.
        let r1 = picker.next_requests_with_rate(1, &bf, 2, now, 10_000_000);
        assert_eq!(r1.len(), 2);
        let p1_piece = r1[0].index;
        let r2 = picker.next_requests_with_rate(2, &bf, 2, now, 10_000_000);
        assert_eq!(r2.len(), 2);
        assert!(
            r2.iter().all(|r| r.index != p1_piece),
            "peer 2 must pick a distinct unowned piece instead of splitting peer 1's piece"
        );
    }

    #[test]
    fn endgame_caps_fanout_to_two_peers_and_counts_late_committed_duplicates() {
        let map = dummy_map(1, 32_768, 32_768);
        let mut picker = PiecePicker::new(Bitfield::new(1), &map);
        let mut bf = Bitfield::new(1);
        bf.set(0);
        for _ in 0..3 {
            picker.on_peer_bitfield(&bf);
        }
        let now = Instant::now();
        assert_eq!(picker.next_requests(1, &bf, 2, now).len(), 2);
        assert_eq!(picker.next_requests(2, &bf, 2, now).len(), 2);
        // Third peer must NOT get duplicate endgame requests while 2 peers already hold each block.
        assert_eq!(picker.next_requests(3, &bf, 2, now).len(), 0);

        let blk = vec![0u8; 16_384];
        assert!(matches!(
            picker.on_block(1, 0, 0, &blk),
            BlockOutcome::Pending { .. }
        ));
        assert!(matches!(
            picker.on_block(1, 0, 16_384, &blk),
            BlockOutcome::PieceReady { .. }
        ));
        picker.commit_verified_piece(0);
        // Late block for an already committed piece is accounted as Duplicate.
        assert!(matches!(
            picker.on_block(2, 0, 0, &blk),
            BlockOutcome::Duplicate { .. }
        ));
        assert_eq!(picker.duplicate_blocks, 1);
        assert_eq!(picker.duplicate_block_bytes, 16_384);
    }

    #[test]
    fn endgame_waits_for_bounded_tail_and_caps_duplicates_per_pump() {
        let now = Instant::now();
        let later_600 = now + Duration::from_millis(600);
        let later_900 = now + Duration::from_millis(900);

        // > 20 in-flight pieces (all opened): endgame must not fire even after 900ms.
        let large_map = dummy_map(25, 16_384, 25 * 16_384);
        let mut large_picker = PiecePicker::new(Bitfield::new(25), &large_map);
        let mut large_bf = Bitfield::new(25);
        for i in 0..25 {
            large_bf.set(i);
        }
        large_picker.on_peer_bitfield(&large_bf);
        large_picker.on_peer_bitfield(&large_bf);
        assert_eq!(large_picker.next_requests(1, &large_bf, 25, now).len(), 25);
        assert_eq!(
            large_picker
                .next_requests_with_rate(2, &large_bf, 16, later_900, 2 * 1024 * 1024)
                .len(),
            0
        );

        // <= 20 (and > 4) in-flight pieces: age gate blocks now, skips slow peer at +600ms,
        // and emits at most 2 duplicates onto fast peer at +600ms.
        let tail_map = dummy_map(10, 16_384, 10 * 16_384);
        let mut tail_picker = PiecePicker::new(Bitfield::new(10), &tail_map);
        let mut tail_bf = Bitfield::new(10);
        for i in 0..10 {
            tail_bf.set(i);
        }
        tail_picker.on_peer_bitfield(&tail_bf);
        tail_picker.on_peer_bitfield(&tail_bf);
        assert_eq!(tail_picker.next_requests(1, &tail_bf, 10, now).len(), 10);
        assert_eq!(
            tail_picker
                .next_requests_with_rate(2, &tail_bf, 16, now, 2 * 1024 * 1024)
                .len(),
            0
        );
        assert_eq!(
            tail_picker
                .next_requests_with_rate(2, &tail_bf, 16, later_600, 64 * 1024)
                .len(),
            0
        );
        assert_eq!(
            tail_picker
                .next_requests_with_rate(2, &tail_bf, 16, later_600, 2 * 1024 * 1024)
                .len(),
            2
        );
    }

    #[test]
    fn equal_availability_ties_open_sequential_extents_cyclically() {
        let n = 16usize;
        let map = dummy_map(n, 16_384, n as u64 * 16_384);
        let mut picker = PiecePicker::new(Bitfield::new(n), &map);
        let bf = Bitfield::full(n);
        picker.on_peer_bitfield(&bf);
        let now = Instant::now();
        let reqs = picker.next_requests_with_rate(1, &bf, 4, now, 10_000_000);
        assert_eq!(reqs.len(), 4);
        for w in reqs.windows(2) {
            assert_eq!(
                w[1].index,
                (w[0].index + 1) % n as u32,
                "equal-availability pieces should open sequentially from cyclic cursor"
            );
        }
    }
}
