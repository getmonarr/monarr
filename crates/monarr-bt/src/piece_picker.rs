use crate::dials::BtTuningDials;
use crate::storage_io::{Bitfield, PieceBufferPool, PieceMap};
use crate::telemetry::BtTelemetryCounters;
use crate::wire::BLOCK_SIZE;
use monarr_core::TransferFilePriority;
use rand::Rng;
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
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
    received_blocks: usize,
    unrequested_blocks: usize,
    owner_peer: Option<u64>,
    last_block_at: Instant,
}

impl InFlightPiece {
    fn new_with_buf(
        piece_size: usize,
        owner_peer: Option<u64>,
        mut data: Vec<u8>,
        now: Instant,
    ) -> Self {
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
        if data.len() != piece_size {
            data.resize(piece_size, 0);
        }
        let unrequested_blocks = blocks.len();
        Self {
            data,
            blocks,
            received_blocks: 0,
            unrequested_blocks,
            owner_peer,
            last_block_at: now,
        }
    }

    fn all_received(&self) -> bool {
        self.received_blocks == self.blocks.len()
    }

    fn assign_unrequested(
        &mut self,
        piece_idx: u32,
        peer_key: u64,
        now: Instant,
        max_count: usize,
        out: &mut Vec<BlockRequest>,
    ) {
        if self.unrequested_blocks == 0 || out.len() >= max_count {
            return;
        }
        for b in &mut self.blocks {
            if out.len() >= max_count || self.unrequested_blocks == 0 {
                break;
            }
            if !b.received && b.requested_by.is_empty() {
                b.requested_by.push((peer_key, now));
                self.unrequested_blocks = self.unrequested_blocks.saturating_sub(1);
                out.push(BlockRequest {
                    index: piece_idx,
                    begin: b.begin,
                    length: b.length,
                });
            }
        }
    }

    fn release_peer(&mut self, peer_key: u64) {
        if self.owner_peer == Some(peer_key) {
            self.owner_peer = None;
        }
        for b in &mut self.blocks {
            if !b.received && !b.requested_by.is_empty() {
                b.requested_by.retain(|(p, _)| *p != peer_key);
                if b.requested_by.is_empty() {
                    self.unrequested_blocks = self.unrequested_blocks.saturating_add(1);
                }
            }
        }
    }
}

pub struct PiecePicker {
    have: Bitfield,
    piece_count: usize,
    piece_length: u64,
    total_size: u64,
    is_pure_v2: bool,
    compacted: bool,
    piece_sizes: Vec<usize>,
    piece_priorities: Vec<u8>,
    sequential_download: bool,
    first_last_piece_prio: bool,
    availability: Vec<u32>,
    in_flight: BTreeMap<u32, InFlightPiece>,
    max_in_flight_pieces: usize,
    piece_length_hint: usize,
    known_min_avail: u32,
    unopened_avail_hist: Vec<u32>,
    unopened_prio_counts: [u32; 9],
    min_unopened_avail: u32,
    wanted_remaining_pieces: usize,
    unopened_wanted_count: usize,
    parole_pieces: HashMap<u32, u64>,
    remaining_bytes: u64,
    cursor: usize,
    request_timeout: Duration,
    last_timeout_sweep: Instant,
    dials: Arc<BtTuningDials>,
    telemetry: Option<Arc<BtTelemetryCounters>>,
    buf_pool: Option<Arc<PieceBufferPool>>,
    active_downloading_swarms: Option<Arc<AtomicUsize>>,
    peer_rates: HashMap<u64, u64>,
    pending_timeout_cancels: Vec<(u64, u32, u32, u32)>,
    pub duplicate_blocks: u64,
    pub duplicate_block_bytes: u64,
    pub request_timeouts: u64,
    pub endgame_cancels: u64,
}

impl PiecePicker {
    pub fn new(have: Bitfield, map: &PieceMap) -> Self {
        let count = map.piece_count;
        let piece_sizes: Vec<usize> = (0..count)
            .map(|i| map.piece_size(i as u32).unwrap_or(0))
            .collect();
        let remaining_bytes: u64 = piece_sizes
            .iter()
            .enumerate()
            .filter(|(i, _)| !have.has(*i as u32))
            .map(|(_, &sz)| sz as u64)
            .sum();
        let piece_length_hint = map.piece_length.max(16_384) as usize;
        let max_in_flight_pieces = ((128 * 1024 * 1024) / piece_length_hint).clamp(32, 320);
        let cursor = if count > 1 {
            rand::thread_rng().gen_range(0..count)
        } else {
            0
        };
        let unopened_count = (0..count).filter(|&i| !have.has(i as u32)).count() as u32;
        Self {
            have,
            piece_count: count,
            piece_length: map.piece_length,
            total_size: map.total_size,
            is_pure_v2: map.is_pure_v2,
            compacted: false,
            piece_sizes,
            piece_priorities: vec![1; count],
            sequential_download: false,
            first_last_piece_prio: false,
            availability: vec![0; count],
            in_flight: BTreeMap::new(),
            max_in_flight_pieces,
            piece_length_hint,
            known_min_avail: 1,
            unopened_avail_hist: vec![unopened_count],
            unopened_prio_counts: [0; 9],
            min_unopened_avail: 0,
            wanted_remaining_pieces: unopened_count as usize,
            unopened_wanted_count: unopened_count as usize,
            parole_pieces: HashMap::new(),
            remaining_bytes,
            cursor,
            request_timeout: Duration::from_secs(30),
            last_timeout_sweep: Instant::now(),
            dials: Arc::new(BtTuningDials::default()),
            telemetry: None,
            buf_pool: None,
            active_downloading_swarms: None,
            peer_rates: HashMap::new(),
            pending_timeout_cancels: Vec::new(),
            duplicate_blocks: 0,
            duplicate_block_bytes: 0,
            request_timeouts: 0,
            endgame_cancels: 0,
        }
    }

    pub fn set_runtime_hooks(
        &mut self,
        dials: Arc<BtTuningDials>,
        telemetry: Arc<BtTelemetryCounters>,
        buf_pool: Arc<PieceBufferPool>,
    ) {
        self.dials = dials;
        self.telemetry = Some(telemetry);
        self.buf_pool = Some(buf_pool);
    }

    pub fn set_active_downloading_swarms(&mut self, counter: Arc<AtomicUsize>) {
        self.active_downloading_swarms = Some(counter);
    }

    pub fn set_sequential(&mut self, enabled: bool) {
        self.sequential_download = enabled;
    }

    pub fn is_sequential(&self) -> bool {
        self.sequential_download
    }

    pub fn set_first_last_piece_prio(&mut self, enabled: bool) {
        self.first_last_piece_prio = enabled;
    }

    pub fn is_first_last_piece_prio(&self) -> bool {
        self.first_last_piece_prio
    }

    pub fn piece_priorities(&self) -> &[u8] {
        &self.piece_priorities
    }

    pub fn is_compacted(&self) -> bool {
        self.compacted
    }

    /// Approximate heap bytes currently held by working vectors (`availability`,
    /// `piece_priorities`, `piece_sizes`, `unopened_avail_hist`).
    pub fn working_vecs_heap_bytes(&self) -> usize {
        self.availability.capacity() * std::mem::size_of::<u32>()
            + self.piece_priorities.capacity() * std::mem::size_of::<u8>()
            + self.piece_sizes.capacity() * std::mem::size_of::<usize>()
            + self.unopened_avail_hist.capacity() * std::mem::size_of::<u32>()
    }

    fn piece_size_at(&self, idx: usize) -> usize {
        if let Some(&sz) = self.piece_sizes.get(idx) {
            return sz;
        }
        if idx >= self.piece_count || self.total_size == 0 {
            return 0;
        }
        let start = (idx as u64).saturating_mul(self.piece_length);
        if start >= self.total_size {
            return 0;
        }
        (self.total_size - start).min(self.piece_length) as usize
    }

    /// Drop working download vectors (`availability`, `piece_priorities`, `unopened_avail_hist`,
    /// and for non-pure-v2 torrents `piece_sizes`) once a torrent reaches 100% completion so
    /// idle cold seeds retain only their compact `Bitfield` (< 2 KiB per seed).
    pub fn compact_for_seeding(&mut self) -> bool {
        if !self.have.is_complete() || !self.in_flight.is_empty() {
            return false;
        }
        self.availability = Vec::new();
        self.piece_priorities = Vec::new();
        self.unopened_avail_hist = Vec::new();
        self.unopened_prio_counts = [0; 9];
        self.parole_pieces = HashMap::new();
        self.peer_rates = HashMap::new();
        self.pending_timeout_cancels = Vec::new();
        if !self.is_pure_v2 {
            self.piece_sizes = Vec::new();
        }
        self.wanted_remaining_pieces = 0;
        self.unopened_wanted_count = 0;
        self.remaining_bytes = 0;
        self.min_unopened_avail = 0;
        self.known_min_avail = 1;
        self.compacted = true;
        true
    }

    /// Re-expand working vectors lazily (e.g. on recheck, priority change, or super-seeding).
    pub fn ensure_expanded(&mut self) {
        if !self.compacted {
            return;
        }
        let count = self.piece_count;
        if !self.is_pure_v2 && self.piece_sizes.len() != count {
            self.piece_sizes = (0..count).map(|i| self.piece_size_at(i)).collect();
        }
        self.availability = vec![0; count];
        self.piece_priorities = vec![1; count];
        self.compacted = false;
        self.recompute_wanted_accounting();
    }

    pub fn set_piece_priorities(&mut self, mut priorities: Vec<u8>) {
        self.ensure_expanded();
        let count = self.piece_count;
        priorities.resize(count, 1);
        self.piece_priorities = priorities;

        // Evict any in-flight pieces whose priority was dropped to 0 (DoNotDownload).
        let drop_idxs: Vec<u32> = self
            .in_flight
            .keys()
            .copied()
            .filter(|&idx| {
                self.piece_priorities
                    .get(idx as usize)
                    .copied()
                    .unwrap_or(1)
                    == 0
            })
            .collect();
        for idx in drop_idxs {
            if let Some(piece) = self.in_flight.remove(&idx) {
                for b in &piece.blocks {
                    if !b.received {
                        for &(pk, _) in &b.requested_by {
                            self.pending_timeout_cancels
                                .push((pk, idx, b.begin, b.length));
                        }
                    }
                }
                self.release_piece_buf(piece.data);
            }
        }

        self.recompute_wanted_accounting();
    }

    fn recompute_wanted_accounting(&mut self) {
        self.remaining_bytes = self
            .piece_sizes
            .iter()
            .enumerate()
            .filter(|&(i, _)| {
                !self.have.has(i as u32) && self.piece_priorities.get(i).copied().unwrap_or(1) > 0
            })
            .map(|(_, &sz)| sz as u64)
            .sum();

        self.unopened_avail_hist.clear();
        self.unopened_avail_hist.push(0);
        self.unopened_prio_counts = [0; 9];
        self.min_unopened_avail = 0;
        self.known_min_avail = 1;
        let mut wanted_rem = 0usize;
        let mut unopened_wanted = 0usize;
        for i in 0..self.piece_sizes.len() {
            let p = i as u32;
            let prio = self.piece_priorities.get(i).copied().unwrap_or(1);
            if prio > 0 && !self.have.has(p) {
                wanted_rem += 1;
                if !self.in_flight.contains_key(&p) {
                    unopened_wanted += 1;
                    if let Some(&avail) = self.availability.get(i) {
                        self.unopened_add(avail, prio);
                    }
                }
            }
        }
        self.wanted_remaining_pieces = wanted_rem;
        self.unopened_wanted_count = unopened_wanted;
        self.sync_min_unopened_avail();
    }

    pub fn is_wanted_complete(&self) -> bool {
        self.wanted_remaining_pieces == 0
    }

    pub fn wanted_remaining_pieces(&self) -> usize {
        self.wanted_remaining_pieces
    }

    pub fn unopened_wanted_count(&self) -> usize {
        self.unopened_wanted_count
    }

    pub fn set_piece_parole(&mut self, index: u32, peer_key: u64) {
        self.parole_pieces.insert(index, peer_key);
    }

    pub fn clear_piece_parole(&mut self, index: u32) {
        self.parole_pieces.remove(&index);
    }

    pub fn piece_parole_peer(&self, index: u32) -> Option<u64> {
        self.parole_pieces.get(&index).copied()
    }

    fn is_parole_blocked(&self, piece_idx: u32, peer_key: u64) -> bool {
        self.parole_pieces
            .get(&piece_idx)
            .is_some_and(|&allowed| allowed != peer_key)
    }

    /// Return the first missing wanted piece index not already in-flight or in `skip`.
    pub fn next_missing_unclaimed_piece(&self, skip: &HashSet<u32>) -> Option<u32> {
        if self.compacted && self.have.is_complete() {
            return None;
        }
        for idx in 0..self.piece_count {
            let p = idx as u32;
            if self.piece_priorities.get(idx).copied().unwrap_or(1) > 0
                && !self.have.has(p)
                && !self.in_flight.contains_key(&p)
                && !skip.contains(&p)
            {
                return Some(p);
            }
        }
        None
    }

    pub fn wanted_remaining_bytes(&self) -> u64 {
        self.remaining_bytes
    }

    pub fn piece_states(&self) -> Vec<u8> {
        (0..self.piece_count)
            .map(|i| {
                let p = i as u32;
                if self.have.has(p) {
                    2
                } else if self.in_flight.contains_key(&p) {
                    1
                } else {
                    0
                }
            })
            .collect()
    }

    pub fn has_unopened_wanted(&self) -> bool {
        self.unopened_wanted_count > 0
    }

    fn hist_inc(&mut self, avail: u32) {
        let idx = avail as usize;
        if idx >= self.unopened_avail_hist.len() {
            self.unopened_avail_hist.resize(idx + 1, 0);
        }
        self.unopened_avail_hist[idx] = self.unopened_avail_hist[idx].saturating_add(1);
        if avail > 0 && (self.min_unopened_avail == 0 || avail < self.min_unopened_avail) {
            self.min_unopened_avail = avail;
            self.known_min_avail = avail;
        }
    }

    fn hist_dec(&mut self, avail: u32) {
        let idx = avail as usize;
        if let Some(slot) = self.unopened_avail_hist.get_mut(idx) {
            *slot = slot.saturating_sub(1);
        }
    }

    fn prio_slot(prio: u8) -> usize {
        (prio as usize).min(8)
    }

    fn unopened_add(&mut self, avail: u32, prio: u8) {
        self.hist_inc(avail);
        if avail > 0 && prio > 0 {
            let slot = Self::prio_slot(prio);
            self.unopened_prio_counts[slot] = self.unopened_prio_counts[slot].saturating_add(1);
        }
    }

    fn unopened_remove(&mut self, avail: u32, prio: u8) {
        self.hist_dec(avail);
        if avail > 0 && prio > 0 {
            let slot = Self::prio_slot(prio);
            self.unopened_prio_counts[slot] = self.unopened_prio_counts[slot].saturating_sub(1);
        }
    }

    fn max_unopened_prio(&self) -> u8 {
        for p in (1..=8).rev() {
            if self.unopened_prio_counts[p] > 0 {
                return p as u8;
            }
        }
        0
    }

    fn sync_min_unopened_avail(&mut self) -> u32 {
        let mut a = (self.min_unopened_avail.max(1)) as usize;
        while a < self.unopened_avail_hist.len() && self.unopened_avail_hist[a] == 0 {
            a += 1;
        }
        self.min_unopened_avail = if a < self.unopened_avail_hist.len() {
            a as u32
        } else {
            0
        };
        self.known_min_avail = self.min_unopened_avail.max(1);
        self.min_unopened_avail
    }

    fn alloc_piece_buf(&self, len: usize) -> Vec<u8> {
        if let Some(ref pool) = self.buf_pool {
            pool.acquire(len)
        } else {
            vec![0u8; len]
        }
    }

    fn release_piece_buf(&self, data: Vec<u8>) {
        if data.is_empty() {
            return;
        }
        if let Some(ref pool) = self.buf_pool {
            pool.release(data);
        }
    }

    fn effective_max_in_flight(&self) -> usize {
        let mem_bytes = (self.dials.in_flight_mem_budget_mib.load(Ordering::Relaxed) as usize)
            .saturating_mul(1024 * 1024);
        let cap = (self.dials.max_in_flight_pieces_cap.load(Ordering::Relaxed) as usize).max(32);
        let active_dl = self
            .active_downloading_swarms
            .as_ref()
            .map(|c| c.load(Ordering::Relaxed))
            .unwrap_or(1)
            .max(1);
        if active_dl <= 1 {
            (mem_bytes / self.piece_length_hint.max(16_384))
                .clamp(32, cap)
                .max(self.max_in_flight_pieces.min(cap))
        } else {
            let per_swarm_mem = (mem_bytes / active_dl).max(4 * 1024 * 1024);
            (per_swarm_mem / self.piece_length_hint.max(16_384)).clamp(4, cap)
        }
    }

    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }

    pub fn have(&self) -> &Bitfield {
        &self.have
    }

    pub fn piece_availability(&self) -> &[u32] {
        &self.availability
    }

    pub fn is_complete(&self) -> bool {
        self.have.is_complete()
    }

    pub fn take_timeout_cancels(&mut self) -> Vec<(u64, u32, u32, u32)> {
        std::mem::take(&mut self.pending_timeout_cancels)
    }

    pub fn is_endgame_tail(&self) -> bool {
        let thresh = self.dials.endgame_piece_threshold.load(Ordering::Relaxed) as usize;
        let expiry_thresh = thresh.max(24);
        !self.in_flight.is_empty()
            && self.in_flight.len() <= expiry_thresh
            && !self.has_unopened_wanted()
    }

    /// Unified in-flight block expiry duration shared by both `PiecePicker` and per-peer sessions.
    pub fn effective_expiry_for_peer(&self) -> Duration {
        if self.is_endgame_tail() {
            let endgame_expiry = Duration::from_millis(
                self.dials
                    .endgame_in_flight_expiry_ms
                    .load(Ordering::Relaxed),
            );
            if self.in_flight.len() <= 4 {
                endgame_expiry.min(Duration::from_millis(2500))
            } else {
                endgame_expiry
            }
        } else {
            self.request_timeout
        }
    }

    pub fn verified_bytes(&self) -> u64 {
        if self.compacted && self.have.is_complete() {
            return self.total_size;
        }
        let mut total = 0u64;
        for idx in 0..self.piece_count {
            if self.have.has(idx as u32) {
                total = total.saturating_add(self.piece_size_at(idx) as u64);
            }
        }
        total
    }

    pub fn on_peer_bitfield(&mut self, bf: &Bitfield) {
        for idx in 0..self.availability.len().min(bf.piece_count()) {
            let p = idx as u32;
            if bf.has(p) {
                let old_avail = self.availability[idx];
                let new_avail = old_avail.saturating_add(1);
                self.availability[idx] = new_avail;
                let prio = self.piece_priorities.get(idx).copied().unwrap_or(1);
                if new_avail != old_avail
                    && prio > 0
                    && !self.have.has(p)
                    && !self.in_flight.contains_key(&p)
                {
                    self.unopened_remove(old_avail, prio);
                    self.unopened_add(new_avail, prio);
                }
            }
        }
    }

    pub fn on_peer_have(&mut self, index: u32) {
        let idx = index as usize;
        if idx < self.availability.len() {
            let old_avail = self.availability[idx];
            let new_avail = old_avail.saturating_add(1);
            self.availability[idx] = new_avail;
            let prio = self.piece_priorities.get(idx).copied().unwrap_or(1);
            if new_avail != old_avail
                && prio > 0
                && !self.have.has(index)
                && !self.in_flight.contains_key(&index)
            {
                self.unopened_remove(old_avail, prio);
                self.unopened_add(new_avail, prio);
            }
        }
    }

    pub fn on_peer_disconnected(&mut self, peer_key: u64, peer_bf: &Bitfield) {
        for idx in 0..self.availability.len().min(peer_bf.piece_count()) {
            let p = idx as u32;
            if peer_bf.has(p) {
                let old_avail = self.availability[idx];
                let new_avail = old_avail.saturating_sub(1);
                self.availability[idx] = new_avail;
                let prio = self.piece_priorities.get(idx).copied().unwrap_or(1);
                if new_avail != old_avail
                    && prio > 0
                    && !self.have.has(p)
                    && !self.in_flight.contains_key(&p)
                {
                    self.unopened_remove(old_avail, prio);
                    self.unopened_add(new_avail, prio);
                }
            }
        }
        self.sync_min_unopened_avail();
        self.peer_rates.remove(&peer_key);
        self.parole_pieces
            .retain(|_, &mut allowed| allowed != peer_key);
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
                let was_nonempty = !slot.requested_by.is_empty();
                slot.requested_by.retain(|(p, _)| *p != peer_key);
                if !slot.received && was_nonempty && slot.requested_by.is_empty() {
                    piece.unrequested_blocks = piece.unrequested_blocks.saturating_add(1);
                }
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
        self.next_requests_with_context(peer_key, peer_bf, max_count, now, peer_rate_bps, None)
    }

    pub fn next_requests_with_context(
        &mut self,
        peer_key: u64,
        peer_bf: &Bitfield,
        max_count: usize,
        now: Instant,
        peer_rate_bps: u64,
        peer_in_flight_hint: Option<usize>,
    ) -> Vec<BlockRequest> {
        self.next_requests_with_swarm_context(
            peer_key,
            peer_bf,
            max_count,
            now,
            peer_rate_bps,
            0,
            peer_in_flight_hint,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn next_requests_with_swarm_context(
        &mut self,
        peer_key: u64,
        peer_bf: &Bitfield,
        max_count: usize,
        now: Instant,
        peer_rate_bps: u64,
        swarm_rate_bps: u64,
        peer_in_flight_hint: Option<usize>,
    ) -> Vec<BlockRequest> {
        if max_count == 0 || self.is_wanted_complete() {
            return Vec::new();
        }

        if peer_rate_bps > 0 {
            self.peer_rates.insert(peer_key, peer_rate_bps);
        }

        let endgame_thresh = self.dials.endgame_piece_threshold.load(Ordering::Relaxed) as usize;
        if now.saturating_duration_since(self.last_timeout_sweep) >= Duration::from_secs(1) {
            self.last_timeout_sweep = now;
            let timeout = self.effective_expiry_for_peer();
            for (&piece_idx, piece) in &mut self.in_flight {
                for b in &mut piece.blocks {
                    if !b.received && !b.requested_by.is_empty() {
                        let before = b.requested_by.len();
                        b.requested_by.retain(|&(p_key, ts)| {
                            if now.saturating_duration_since(ts) <= timeout {
                                true
                            } else {
                                self.pending_timeout_cancels
                                    .push((p_key, piece_idx, b.begin, b.length));
                                false
                            }
                        });
                        let removed = before.saturating_sub(b.requested_by.len());
                        self.request_timeouts =
                            self.request_timeouts.saturating_add(removed as u64);
                        if b.requested_by.is_empty() {
                            piece.unrequested_blocks = piece.unrequested_blocks.saturating_add(1);
                        }
                    }
                }
            }
        }

        // Rolling Makespan / Earliest-Finish-Time (EFT) Convergence horizon
        let eft_margin_ms = self.dials.eft_convergence_margin_ms.load(Ordering::Relaxed);
        let eft_preempt_min_age =
            Duration::from_millis(self.dials.eft_preempt_min_age_ms.load(Ordering::Relaxed));
        let eft_preempt_ratio = self
            .dials
            .eft_preempt_speed_ratio
            .load(Ordering::Relaxed)
            .max(2);
        let eft_min_swarm_bps = self
            .dials
            .eft_min_swarm_rate_kib
            .load(Ordering::Relaxed)
            .saturating_mul(1024);
        let effective_swarm_bps = swarm_rate_bps.max(peer_rate_bps);
        let eft_active = effective_swarm_bps >= eft_min_swarm_bps && self.remaining_bytes > 0;
        let t_finish_ms = if effective_swarm_bps > 0 {
            self.remaining_bytes.saturating_mul(1000) / effective_swarm_bps
        } else {
            u64::MAX
        };
        let allowed_horizon_ms = t_finish_ms.saturating_add(eft_margin_ms);
        let eft_slow_peer = eft_active
            && peer_rate_bps > 0
            && peer_rate_bps.saturating_mul(2) < effective_swarm_bps;
        let peer_queued_blocks = peer_in_flight_hint.unwrap_or_else(|| {
            self.in_flight
                .values()
                .flat_map(|p| p.blocks.iter())
                .filter(|b| !b.received && b.requested_by.iter().any(|(pk, _)| *pk == peer_key))
                .count()
        });
        let effective_max_count = if eft_slow_peer {
            let max_total_blocks = ((peer_rate_bps.saturating_mul(allowed_horizon_ms) / 1000)
                / (BLOCK_SIZE as u64)) as usize;
            let eft_budget = max_total_blocks.saturating_sub(peer_queued_blocks);
            if eft_budget == 0 {
                if let Some(ref tel) = self.telemetry {
                    tel.eft_slow_peer_gated_hits.fetch_add(1, Ordering::Relaxed);
                }
                return Vec::new();
            }
            max_count.min(eft_budget)
        } else {
            max_count
        };

        let mut out = Vec::with_capacity(effective_max_count);

        // 1a. Prefer unrequested blocks from pieces owned by this peer or unowned,
        // skipping saturated pieces in O(1) via `unrequested_blocks == 0`.
        for (&piece_idx, piece) in &mut self.in_flight {
            if out.len() >= effective_max_count {
                return out;
            }
            if piece.unrequested_blocks == 0
                || !peer_bf.has(piece_idx)
                || self
                    .parole_pieces
                    .get(&piece_idx)
                    .is_some_and(|&a| a != peer_key)
            {
                continue;
            }
            if let Some(owner) = piece.owner_peer {
                if owner != peer_key {
                    continue;
                }
            }
            piece.assign_unrequested(piece_idx, peer_key, now, effective_max_count, &mut out);
        }

        let bootstrap_collab = self.piece_sizes.len() >= 64 && self.have.count_ones() < 2;
        if bootstrap_collab && out.len() < effective_max_count && !self.in_flight.is_empty() {
            self.assist_in_flight_blocks(peer_key, peer_bf, effective_max_count, now, &mut out);
        }

        // First-piece TTFB rescue: while have == 0 on multi-piece swarms, allow a fast idle peer
        // to duplicate blocks on the first in-flight piece once past the TTFB rescue age gate.
        let ttfb_age = Duration::from_millis(self.dials.ttfb_rescue_age_ms.load(Ordering::Relaxed));
        let ttfb_max_blocks = self.dials.ttfb_rescue_max_blocks.load(Ordering::Relaxed) as usize;
        if self.piece_sizes.len() >= 64
            && self.have.count_ones() == 0
            && ttfb_max_blocks > 0
            && out.len() < effective_max_count
            && (peer_rate_bps == 0 || peer_rate_bps >= 256 * 1024)
        {
            if let Some((&piece_idx, piece)) = self
                .in_flight
                .iter_mut()
                .find(|(&idx, _)| peer_bf.has(idx) && !self.parole_pieces.contains_key(&idx))
            {
                let mut rescued = 0usize;
                for b in &mut piece.blocks {
                    if out.len() >= effective_max_count || rescued >= ttfb_max_blocks {
                        break;
                    }
                    let oldest_ts = b
                        .requested_by
                        .iter()
                        .map(|(_, ts)| *ts)
                        .min()
                        .unwrap_or(now);
                    if !b.received
                        && b.requested_by.len() == 1
                        && !b.requested_by.iter().any(|(p, _)| *p == peer_key)
                        && now.saturating_duration_since(oldest_ts) >= ttfb_age
                    {
                        b.requested_by.push((peer_key, now));
                        out.push(BlockRequest {
                            index: piece_idx,
                            begin: b.begin,
                            length: b.length,
                        });
                        rescued += 1;
                    }
                }
            }
        }

        let effective_max_in_flight = self.effective_max_in_flight();

        // 2. Evict orphaned in-flight pieces with zero availability when slots are full,
        // recycling pooled buffers, then open missing pieces in strict rarest-first order.
        if self.in_flight.len() >= effective_max_in_flight {
            let dead_idxs: Vec<u32> = self
                .in_flight
                .keys()
                .copied()
                .filter(|&idx| self.availability.get(idx as usize).copied().unwrap_or(0) == 0)
                .collect();
            for idx in dead_idxs {
                if let Some(piece) = self.in_flight.remove(&idx) {
                    self.release_piece_buf(piece.data);
                    let prio = self
                        .piece_priorities
                        .get(idx as usize)
                        .copied()
                        .unwrap_or(1);
                    if prio > 0 && !self.have.has(idx) {
                        self.unopened_add(0, prio);
                        self.unopened_wanted_count = self.unopened_wanted_count.saturating_add(1);
                    }
                }
            }
        }
        let mut owned_by_peer = self
            .in_flight
            .values()
            .filter(|p| p.owner_peer == Some(peer_key))
            .count();
        let mut peer_has_any_req = !out.is_empty() || peer_queued_blocks > 0;
        let remaining_pieces = self
            .piece_sizes
            .len()
            .saturating_sub(self.have.count_ones());
        let late_tail = remaining_pieces <= effective_max_in_flight.saturating_mul(2);
        let slow_in_late_tail = late_tail && peer_rate_bps > 0 && peer_rate_bps < 512 * 1024;
        let max_owned_by_peer = if slow_in_late_tail {
            1
        } else if peer_rate_bps >= 8 * 1024 * 1024 {
            self.dials.owner_quota_fast_8m.load(Ordering::Relaxed) as usize
        } else if peer_rate_bps >= 3 * 1024 * 1024 {
            self.dials.owner_quota_med_3m.load(Ordering::Relaxed) as usize
        } else if peer_rate_bps >= 1024 * 1024 {
            self.dials.owner_quota_std_1m.load(Ordering::Relaxed) as usize
        } else {
            self.dials.owner_quota_slow.load(Ordering::Relaxed) as usize
        };
        let blocks_per_piece_avg = self.piece_length_hint.div_ceil(BLOCK_SIZE as usize).max(1);
        let n_pieces = self.availability.len();
        let mut scan_iters_accum: u64 = 0;

        while n_pieces > 0 && out.len() < effective_max_count && self.has_unopened_wanted() {
            if slow_in_late_tail && self.in_flight.len() >= effective_max_in_flight / 2 {
                break;
            }
            let burst_headroom = (effective_max_in_flight / 4).clamp(4, 32);
            let hard_in_flight_limit = if !peer_has_any_req {
                effective_max_in_flight + burst_headroom
            } else {
                effective_max_in_flight
            };
            if self.in_flight.len() >= hard_in_flight_limit {
                if let Some(ref tel) = self.telemetry {
                    tel.in_flight_cap_hits.fetch_add(1, Ordering::Relaxed);
                }
                break;
            }
            if (self.in_flight.len() >= (effective_max_in_flight * 3) / 4 || slow_in_late_tail)
                && owned_by_peer >= max_owned_by_peer
            {
                if let Some(ref tel) = self.telemetry {
                    tel.owner_quota_cap_hits.fetch_add(1, Ordering::Relaxed);
                }
                break;
            }

            let in_flight_room = hard_in_flight_limit - self.in_flight.len();
            let owner_room = if !bootstrap_collab
                && peer_rate_bps >= 512 * 1024
                && self.in_flight.len() >= (effective_max_in_flight * 3) / 4
            {
                max_owned_by_peer.saturating_sub(owned_by_peer).max(1)
            } else {
                in_flight_room
            };
            let blocks_rem = effective_max_count - out.len();
            let pieces_want = if slow_in_late_tail {
                1
            } else {
                blocks_rem
                    .div_ceil(blocks_per_piece_avg)
                    .clamp(1, in_flight_room.min(owner_room))
            };

            let start = if self.sequential_download {
                0
            } else {
                self.cursor % n_pieces
            };
            let exact_min = self.sync_min_unopened_avail();
            if exact_min == 0 {
                break;
            }
            let max_unopened_prio = self.max_unopened_prio();
            let mut best_prio = 0u8;
            let mut best_avail = u32::MAX;
            let mut picks: Vec<u32> = Vec::with_capacity(pieces_want);

            let mut offset = 0usize;
            while offset < n_pieces {
                let idx = if self.sequential_download {
                    offset
                } else {
                    (start + offset) % n_pieces
                };
                if offset + 8 <= n_pieces
                    && (idx & 7) == 0
                    && idx + 8 <= n_pieces
                    && (peer_bf.byte_at(idx / 8) & !self.have.byte_at(idx / 8)) == 0
                {
                    scan_iters_accum += 1;
                    offset += 8;
                    continue;
                }
                scan_iters_accum += 1;
                let raw_prio = self.piece_priorities.get(idx).copied().unwrap_or(1);
                let avail = self.availability[idx];
                let piece_idx = idx as u32;
                let parole_for_us = self.parole_pieces.get(&piece_idx) == Some(&peer_key);
                if raw_prio == 0
                    || avail == 0
                    || self.have.has(piece_idx)
                    || self.in_flight.contains_key(&piece_idx)
                    || !peer_bf.has(piece_idx)
                    || self.is_parole_blocked(piece_idx, peer_key)
                {
                    offset += 1;
                    continue;
                }
                let prio = if parole_for_us { 8 } else { raw_prio };
                if self.sequential_download {
                    if prio > best_prio {
                        best_prio = prio;
                        picks.clear();
                        picks.push(piece_idx);
                    } else if prio == best_prio && picks.len() < pieces_want {
                        picks.push(piece_idx);
                    }
                    if best_prio >= 8 && picks.len() >= pieces_want {
                        break;
                    }
                } else {
                    if prio > best_prio || (prio == best_prio && avail < best_avail) {
                        best_prio = prio;
                        best_avail = avail;
                        picks.clear();
                        picks.push(piece_idx);
                    } else if prio == best_prio && avail == best_avail && picks.len() < pieces_want
                    {
                        picks.push(piece_idx);
                    }
                    if best_prio >= max_unopened_prio
                        && best_avail <= exact_min
                        && picks.len() >= pieces_want
                        && !self.parole_pieces.values().any(|&a| a == peer_key)
                    {
                        break;
                    }
                }
                offset += 1;
            }

            if picks.is_empty() {
                break;
            }

            let mut opened_any = false;
            let mut eft_gated_new_piece = false;
            for next_idx in picks {
                if out.len() >= effective_max_count {
                    break;
                }
                let burst_headroom = (effective_max_in_flight / 4).clamp(4, 32);
                let cur_limit = if !peer_has_any_req {
                    effective_max_in_flight + burst_headroom
                } else {
                    effective_max_in_flight
                };
                if self.in_flight.len() >= cur_limit {
                    break;
                }
                if self.in_flight.len() >= (effective_max_in_flight * 3) / 4
                    && owned_by_peer >= max_owned_by_peer
                {
                    break;
                }
                let piece_sz = self
                    .piece_sizes
                    .get(next_idx as usize)
                    .copied()
                    .unwrap_or(0);
                if eft_slow_peer && piece_sz > 0 {
                    let projected_bytes = ((peer_queued_blocks + out.len()) as u64)
                        .saturating_mul(BLOCK_SIZE as u64)
                        .saturating_add(piece_sz as u64);
                    let piece_eta_ms = projected_bytes.saturating_mul(1000) / peer_rate_bps.max(1);
                    if piece_eta_ms > allowed_horizon_ms {
                        if let Some(ref tel) = self.telemetry {
                            tel.eft_slow_peer_gated_hits.fetch_add(1, Ordering::Relaxed);
                        }
                        eft_gated_new_piece = true;
                        break;
                    }
                }
                self.cursor = (next_idx as usize + 1) % n_pieces;
                let next_prio = self
                    .piece_priorities
                    .get(next_idx as usize)
                    .copied()
                    .unwrap_or(1);
                if let Some(&av) = self.availability.get(next_idx as usize) {
                    self.unopened_remove(av, next_prio);
                }
                self.unopened_wanted_count = self.unopened_wanted_count.saturating_sub(1);
                if piece_sz == 0 {
                    self.have.set(next_idx);
                    self.wanted_remaining_pieces = self.wanted_remaining_pieces.saturating_sub(1);
                    opened_any = true;
                    continue;
                }
                let is_parole_piece = self.parole_pieces.get(&next_idx) == Some(&peer_key);
                let owner = if is_parole_piece
                    || (!bootstrap_collab
                        && peer_rate_bps >= 512 * 1024
                        && peer_rate_bps.saturating_mul(4) >= piece_sz as u64)
                {
                    Some(peer_key)
                } else {
                    None
                };
                let buf = self.alloc_piece_buf(piece_sz);
                let mut piece = InFlightPiece::new_with_buf(piece_sz, owner, buf, now);
                piece.assign_unrequested(next_idx, peer_key, now, effective_max_count, &mut out);
                if owner == Some(peer_key) {
                    owned_by_peer += 1;
                }
                peer_has_any_req = true;
                self.in_flight.insert(next_idx, piece);
                opened_any = true;
            }
            if !opened_any || eft_gated_new_piece {
                break;
            }
        }
        if scan_iters_accum > 0 {
            if let Some(ref tel) = self.telemetry {
                tel.picker_scan_iters_total
                    .fetch_add(scan_iters_accum, Ordering::Relaxed);
            }
        }

        // 1b. If peer still has pipeline room, assist with unrequested blocks of any peer's in-flight piece
        // in finish-first order (fewest remaining unrequested blocks first).
        if out.len() < effective_max_count {
            self.assist_in_flight_blocks(peer_key, peer_bf, effective_max_count, now, &mut out);
        }

        let any_unopened = self.has_unopened_wanted();
        // 2b. Predictive Straggler Preemption (EFT): when zero unopened pieces remain, a fast
        // peer preempts excess blocks held by a slower peer whose remaining ETA exceeds T_finish + margin,
        // emitting explicit BEP-3 Cancel tuples instead of blind duplicate hedging.
        let mut eft_preempted = 0usize;
        if out.len() < effective_max_count
            && !any_unopened
            && !self.in_flight.is_empty()
            && eft_active
            && peer_rate_bps > 0
        {
            let is_fast_rescuer = peer_rate_bps >= 2 * 1024 * 1024
                || peer_rate_bps.saturating_mul(3) >= effective_swarm_bps;
            if is_fast_rescuer {
                let mut holder_blocks: HashMap<u64, usize> = HashMap::new();
                for piece in self.in_flight.values() {
                    for b in &piece.blocks {
                        if !b.received {
                            for (pk, _) in &b.requested_by {
                                *holder_blocks.entry(*pk).or_insert(0) += 1;
                            }
                        }
                    }
                }
                let mut preempt_candidates: Vec<(u64, Instant, u32, usize, u64)> = Vec::new();
                for (&piece_idx, piece) in &self.in_flight {
                    if !peer_bf.has(piece_idx) || self.parole_pieces.contains_key(&piece_idx) {
                        continue;
                    }
                    for (b_idx, b) in piece.blocks.iter().enumerate() {
                        if b.received || b.requested_by.len() != 1 {
                            continue;
                        }
                        let (holder_pk, req_ts) = b.requested_by[0];
                        if holder_pk == peer_key
                            || now.saturating_duration_since(req_ts) < eft_preempt_min_age
                        {
                            continue;
                        }
                        let Some(&holder_rate) = self.peer_rates.get(&holder_pk) else {
                            continue;
                        };
                        if holder_rate == 0
                            || peer_rate_bps < holder_rate.saturating_mul(eft_preempt_ratio)
                        {
                            continue;
                        }
                        let holder_q = holder_blocks.get(&holder_pk).copied().unwrap_or(0);
                        let holder_eta_ms = ((holder_q as u64)
                            .saturating_mul(BLOCK_SIZE as u64)
                            .saturating_mul(1000))
                            / holder_rate;
                        if holder_eta_ms > allowed_horizon_ms {
                            preempt_candidates.push((
                                holder_eta_ms,
                                req_ts,
                                piece_idx,
                                b_idx,
                                holder_pk,
                            ));
                        }
                    }
                }
                preempt_candidates
                    .sort_by_key(|&(eta, ts, p_idx, b_idx, _)| (Reverse(eta), ts, p_idx, b_idx));
                for (_, _, piece_idx, b_idx, holder_pk) in preempt_candidates {
                    if out.len() >= effective_max_count || eft_preempted >= 32 {
                        break;
                    }
                    let holder_rate = self.peer_rates.get(&holder_pk).copied().unwrap_or(0);
                    if holder_rate == 0 {
                        continue;
                    }
                    let holder_q = holder_blocks.get(&holder_pk).copied().unwrap_or(0);
                    let holder_eta_ms = ((holder_q as u64)
                        .saturating_mul(BLOCK_SIZE as u64)
                        .saturating_mul(1000))
                        / holder_rate;
                    if holder_eta_ms <= allowed_horizon_ms {
                        continue;
                    }
                    if let Some(piece) = self.in_flight.get_mut(&piece_idx) {
                        let b = &mut piece.blocks[b_idx];
                        if !b.received
                            && b.requested_by.len() == 1
                            && b.requested_by[0].0 == holder_pk
                        {
                            b.requested_by.clear();
                            b.requested_by.push((peer_key, now));
                            self.pending_timeout_cancels
                                .push((holder_pk, piece_idx, b.begin, b.length));
                            out.push(BlockRequest {
                                index: piece_idx,
                                begin: b.begin,
                                length: b.length,
                            });
                            if let Some(cnt) = holder_blocks.get_mut(&holder_pk) {
                                *cnt = cnt.saturating_sub(1);
                            }
                            eft_preempted += 1;
                            if let Some(ref tel) = self.telemetry {
                                tel.eft_straggler_preemptions
                                    .fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                }
            }
        }

        // 3. Universal endgame mode: whenever zero unopened pieces remain, rescue stalled blocks
        // across all remaining in-flight pieces with 3-tier age gating so > endgame_thresh partial
        // pieces never block completion. Skip blind hedging if EFT just cleanly preempted blocks.
        if out.len() < effective_max_count
            && eft_preempted == 0
            && !any_unopened
            && !self.in_flight.is_empty()
        {
            let wide_tail = self.in_flight.len() > endgame_thresh;
            if wide_tail && peer_rate_bps > 0 && peer_rate_bps < 2 * 1024 * 1024 {
                return out;
            }
            let very_wide_tail = self.in_flight.len() > 48;
            let medium_tail = !wide_tail && self.in_flight.len() > 4;
            let small_eft_guard =
                self.piece_sizes.len() <= 32 && eft_active && self.in_flight.len() > 2;
            let mut min_age = if self.piece_sizes.len() <= 2 {
                Duration::ZERO
            } else if very_wide_tail {
                Duration::from_millis(
                    self.dials
                        .endgame_wide_age_gate_ms
                        .load(Ordering::Relaxed)
                        .max(4000),
                )
            } else if wide_tail {
                Duration::from_millis(self.dials.endgame_wide_age_gate_ms.load(Ordering::Relaxed))
            } else if self.in_flight.len() <= 4 {
                Duration::from_millis(self.dials.endgame_tail_age_gate_ms.load(Ordering::Relaxed))
            } else {
                Duration::from_millis(self.dials.endgame_age_gate_ms.load(Ordering::Relaxed))
            };
            if small_eft_guard {
                min_age = min_age.max(eft_preempt_min_age);
            }
            let hedge_room = if wide_tail {
                let peer_active_blocks: usize = self
                    .in_flight
                    .values()
                    .flat_map(|p| p.blocks.iter())
                    .filter(|b| !b.received && b.requested_by.iter().any(|(p, _)| *p == peer_key))
                    .count();
                32usize.saturating_sub(peer_active_blocks)
            } else {
                usize::MAX
            };
            if hedge_room == 0 {
                return out;
            }
            let tail_budget = self.dials.endgame_budget_tail.load(Ordering::Relaxed) as usize;
            let max_fanout_dial = self.dials.endgame_max_fanout.load(Ordering::Relaxed) as usize;
            let endgame_budget = effective_max_count
                .saturating_sub(out.len())
                .min(hedge_room)
                .min(if self.in_flight.len() <= 4 {
                    tail_budget
                } else {
                    1
                });
            let mut candidates: Vec<(Instant, u32, usize)> = Vec::new();
            let enforce_piece_idle = self.piece_sizes.len() > 2;
            for (&piece_idx, piece) in &self.in_flight {
                if !peer_bf.has(piece_idx) || self.parole_pieces.contains_key(&piece_idx) {
                    continue;
                }
                if enforce_piece_idle {
                    let piece_idle = now.saturating_duration_since(piece.last_block_at);
                    let required_idle = if self.in_flight.len() <= 2 {
                        Duration::ZERO
                    } else if self.in_flight.len() <= 4 {
                        Duration::from_millis(300)
                    } else if very_wide_tail {
                        Duration::from_millis(4000)
                    } else if wide_tail {
                        Duration::from_millis(1800)
                    } else {
                        Duration::from_millis(800)
                    };
                    if piece_idle < required_idle {
                        continue;
                    }
                }
                for (b_idx, b) in piece.blocks.iter().enumerate() {
                    let oldest_ts = b
                        .requested_by
                        .iter()
                        .map(|(_, ts)| *ts)
                        .min()
                        .unwrap_or(now);
                    let age = now.saturating_duration_since(oldest_ts);
                    if medium_tail
                        && peer_rate_bps > 0
                        && peer_rate_bps < 1024 * 1024
                        && age < Duration::from_millis(2500)
                    {
                        continue;
                    }
                    let mut max_fanout = if very_wide_tail {
                        2
                    } else if wide_tail {
                        if age >= Duration::from_secs(4) {
                            max_fanout_dial.min(3)
                        } else {
                            2
                        }
                    } else if self.in_flight.len() <= 2
                        && age >= Duration::from_millis(1200)
                        && (peer_rate_bps == 0 || peer_rate_bps >= 512 * 1024)
                    {
                        max_fanout_dial.max(5)
                    } else if self.in_flight.len() <= 4 && age >= Duration::from_millis(2200) {
                        max_fanout_dial
                    } else if !wide_tail
                        && self.in_flight.len() > 4
                        && age >= Duration::from_secs(4)
                    {
                        max_fanout_dial.min(3)
                    } else {
                        2
                    };
                    if small_eft_guard && age < Duration::from_secs(4) {
                        max_fanout = max_fanout.min(2);
                    }
                    if !b.received
                        && b.requested_by.len() < max_fanout
                        && !b.requested_by.iter().any(|(p, _)| *p == peer_key)
                        && age >= min_age
                    {
                        candidates.push((oldest_ts, piece_idx, b_idx));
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

        out
    }

    fn assist_in_flight_blocks(
        &mut self,
        peer_key: u64,
        peer_bf: &Bitfield,
        max_count: usize,
        now: Instant,
        out: &mut Vec<BlockRequest>,
    ) {
        let mut order: Vec<(usize, u32)> = self
            .in_flight
            .iter()
            .filter(|(&piece_idx, piece)| {
                piece.unrequested_blocks > 0
                    && peer_bf.has(piece_idx)
                    && !self.is_parole_blocked(piece_idx, peer_key)
            })
            .map(|(&piece_idx, piece)| (piece.unrequested_blocks, piece_idx))
            .collect();
        order.sort_unstable();
        for (_, piece_idx) in order {
            if out.len() >= max_count {
                break;
            }
            if let Some(piece) = self.in_flight.get_mut(&piece_idx) {
                piece.assign_unrequested(piece_idx, peer_key, now, max_count, out);
            }
        }
    }

    pub fn on_block(
        &mut self,
        peer_key: u64,
        index: u32,
        begin: u32,
        block: &[u8],
    ) -> BlockOutcome {
        self.on_block_at(peer_key, index, begin, block, Instant::now())
    }

    pub fn on_block_at(
        &mut self,
        peer_key: u64,
        index: u32,
        begin: u32,
        block: &[u8],
        now: Instant,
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
        let slot_idx = (begin / BLOCK_SIZE) as usize;
        let Some(slot) = piece.blocks.get_mut(slot_idx).filter(|b| b.begin == begin) else {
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
        if slot.requested_by.is_empty() {
            piece.unrequested_blocks = piece.unrequested_blocks.saturating_sub(1);
        }
        slot.received = true;
        slot.received_from = Some(peer_key);
        piece.received_blocks = piece.received_blocks.saturating_add(1);
        piece.last_block_at = now;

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

    pub fn commit_verified_piece(&mut self, index: u32) -> bool {
        if (index as usize) >= self.piece_count {
            return false;
        }
        let was_in_flight = self.in_flight.remove(&index).is_some();
        self.parole_pieces.remove(&index);
        if !self.have.has(index) {
            let prio = self
                .piece_priorities
                .get(index as usize)
                .copied()
                .unwrap_or(1);
            if !was_in_flight && prio > 0 {
                if let Some(&av) = self.availability.get(index as usize) {
                    self.unopened_remove(av, prio);
                }
                self.unopened_wanted_count = self.unopened_wanted_count.saturating_sub(1);
            }
            if prio > 0 {
                self.wanted_remaining_pieces = self.wanted_remaining_pieces.saturating_sub(1);
                if let Some(&sz) = self.piece_sizes.get(index as usize) {
                    self.remaining_bytes = self.remaining_bytes.saturating_sub(sz as u64);
                }
            }
            self.have.set(index);
            return true;
        }
        false
    }

    /// Clear verified state for pieces that are missing or un-materialized on disk
    /// (for example when re-enabling previously skipped files), updating wanted accounting.
    pub fn invalidate_pieces(&mut self, pieces: &[u32]) {
        if pieces.is_empty() {
            return;
        }
        self.ensure_expanded();
        let mut changed = false;
        for &index in pieces {
            if (index as usize) >= self.piece_count {
                continue;
            }
            if self.have.has(index) {
                self.have.clear(index);
                changed = true;
            }
            if let Some(piece) = self.in_flight.remove(&index) {
                self.release_piece_buf(piece.data);
            }
            self.parole_pieces.remove(&index);
        }
        if changed {
            self.recompute_wanted_accounting();
        }
    }

    pub fn fail_piece(&mut self, index: u32) {
        self.ensure_expanded();
        let was_in_flight = if let Some(piece) = self.in_flight.remove(&index) {
            self.release_piece_buf(piece.data);
            true
        } else {
            false
        };
        self.parole_pieces.remove(&index);
        let prio = self
            .piece_priorities
            .get(index as usize)
            .copied()
            .unwrap_or(1);
        if was_in_flight && !self.have.has(index) && prio > 0 {
            if let Some(&av) = self.availability.get(index as usize) {
                self.unopened_add(av, prio);
            }
            self.unopened_wanted_count = self.unopened_wanted_count.saturating_add(1);
        }
    }
}

/// Compute per-piece priority tiers (`0 = Skip`, `1 = Normal`, `6 = High`, `7 = Maximal`, `8 = First/Last`)
/// from per-file priorities and `first_last_piece_prio`.
pub fn compute_piece_priorities(
    map: &PieceMap,
    file_priorities: &[TransferFilePriority],
    first_last_piece_prio: bool,
) -> Vec<u8> {
    let n = map.piece_count;
    let mut out = vec![0u8; n];
    if n == 0 {
        return out;
    }
    if file_priorities.is_empty() {
        out.fill(1);
    } else {
        for (p_idx, slot) in out.iter_mut().enumerate() {
            let mut max_p = 0u8;
            for f_idx in map.files_for_piece(p_idx as u32) {
                if map.files.get(f_idx).is_some_and(|f| f.is_padding) {
                    continue;
                }
                let fp = file_priorities
                    .get(f_idx)
                    .copied()
                    .unwrap_or(TransferFilePriority::Normal);
                max_p = max_p.max(fp.as_u8());
            }
            *slot = max_p;
        }
    }
    if first_last_piece_prio {
        for f_idx in 0..map.files.len() {
            if map.files[f_idx].is_padding || map.files[f_idx].length == 0 {
                continue;
            }
            let fp = file_priorities
                .get(f_idx)
                .copied()
                .unwrap_or(TransferFilePriority::Normal);
            if fp == TransferFilePriority::DoNotDownload {
                continue;
            }
            if let Some((first, last)) = map.piece_range_for_file(f_idx) {
                if let Some(s) = out.get_mut(first as usize) {
                    if *s > 0 {
                        *s = (*s).max(8);
                    }
                }
                if let Some(s) = out.get_mut(last as usize) {
                    if *s > 0 {
                        *s = (*s).max(8);
                    }
                }
            }
        }
    }
    // Probe one padding-bearing piece first. Padding that is not zero-filled can only be
    // discovered by downloading such a piece, and it makes the whole torrent unusable; finding
    // out on the first pieces keeps the loss under the 10% hit-and-run exemption instead of
    // stranding a mostly-downloaded torrent. One piece does not disturb rarest-first.
    if let Some(slot) = (0..n)
        .find(|&p| {
            out[p] > 0
                && map
                    .files_for_piece(p as u32)
                    .into_iter()
                    .any(|f| map.files.get(f).is_some_and(|mf| mf.is_padding))
        })
        .and_then(|p| out.get_mut(p))
    {
        *slot = (*slot).max(8);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metainfo::{MetainfoFile, TorrentVersion};
    use std::path::{Path, PathBuf};

    fn dummy_map(piece_count: usize, piece_length: u64, total_size: u64) -> PieceMap {
        let meta = crate::metainfo::TorrentMetainfo {
            info_hash_v1: [1u8; 20],
            info_hash_v1_hex: "01".repeat(20),
            info_hash_v2_hex: None,
            protocol_version: TorrentVersion::V1,
            info_hash_v2: None,
            piece_layers: BTreeMap::new(),
            name: "dummy.bin".into(),
            piece_length,
            pieces_v1: vec![[0u8; 20]; piece_count],
            files: vec![MetainfoFile {
                relative_path: PathBuf::from("dummy.bin"),
                length: total_size,
                pieces_root: None,
                is_padding: false,
            }],
            total_size,
            is_single_file: true,
            is_private: true,
            announce: None,
            announce_list: vec![],
            url_list: vec![],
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
        assert_eq!(picker_small.max_in_flight_pieces, 320);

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
        let later_2000 = now + Duration::from_millis(2000);

        // > 12 in-flight pieces (all opened): wide-tail age gate (2800ms) blocks duplicates at +2000ms.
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
                .next_requests_with_rate(2, &large_bf, 16, later_2000, 2 * 1024 * 1024)
                .len(),
            0
        );

        // <= 12 (and > 4) in-flight pieces: age gate blocks now, skips < 1 MiB/s peer before 2500ms,
        // and emits 1 duplicate onto >= 1 MiB/s peer at +1600ms (age gate 1500ms).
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
        let later_2100 = now + Duration::from_millis(2100);
        assert_eq!(
            tail_picker
                .next_requests_with_rate(2, &tail_bf, 16, later_2100, 64 * 1024)
                .len(),
            0
        );
        assert_eq!(
            tail_picker
                .next_requests_with_rate(2, &tail_bf, 16, later_2100, 2 * 1024 * 1024)
                .len(),
            1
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

    #[test]
    fn endgame_escalates_fanout_for_stalled_tail_blocks() {
        let map = dummy_map(3, 16_384, 3 * 16_384);
        let mut picker = PiecePicker::new(Bitfield::new(3), &map);
        let bf = Bitfield::full(3);
        for _ in 0..4 {
            picker.on_peer_bitfield(&bf);
        }
        let now = Instant::now();
        assert_eq!(picker.next_requests(1, &bf, 3, now).len(), 3);
        // Past 1500ms tight-tail age gate (piece_sizes.len() == 3 > 2), Peer 2 duplicates all 3 blocks (tail_budget=2 per call).
        let t_med = now + Duration::from_millis(1600);
        assert_eq!(picker.next_requests(2, &bf, 2, t_med).len(), 2);
        assert_eq!(picker.next_requests(2, &bf, 2, t_med).len(), 1);
        // At +1600ms, max_fanout is still 2 -> peer 3 gets 0.
        assert_eq!(picker.next_requests(3, &bf, 2, t_med).len(), 0);
        // At +2300ms (>=2200ms, <2500ms expiry), in_flight.len() == 3 <= 4 allows max_fanout=3 -> peer 3 gets all 3 blocks.
        let t_esc = now + Duration::from_millis(2300);
        assert_eq!(picker.next_requests(3, &bf, 2, t_esc).len(), 2);
        assert_eq!(picker.next_requests(3, &bf, 2, t_esc).len(), 1);
        // Default endgame_max_fanout is 3 (and in_flight.len() == 3 > 2), so peer 4 does not add a 4th copy.
        assert_eq!(picker.next_requests(4, &bf, 2, t_esc).len(), 0);
    }

    #[test]
    fn finish_first_assist_completes_bootstrapping_and_lowest_remaining_first() {
        let map = dummy_map(64, 65_536, 64 * 65_536);
        let mut picker = PiecePicker::new(Bitfield::new(64), &map);
        let bf = Bitfield::full(64);
        picker.on_peer_bitfield(&bf);
        picker.on_peer_bitfield(&bf);
        let now = Instant::now();

        // First fast peer opens a piece (2/4 blocks of 16 KiB each), leaving 2 unrequested blocks.
        let r1 = picker.next_requests_with_rate(1, &bf, 2, now, 10_000_000);
        assert_eq!(r1.len(), 2);
        let p_idx = r1[0].index;

        // Second fast peer during first-2-piece bootstrap collaborates to finish p_idx before opening new pieces.
        let r2 = picker.next_requests_with_rate(2, &bf, 2, now, 10_000_000);
        assert_eq!(r2.len(), 2);
        assert!(
            r2.iter().all(|r| r.index == p_idx),
            "bootstrap peer should help finish first piece before opening another"
        );
    }

    #[test]
    fn in_flight_quota_prevents_single_peer_starving_other_peers() {
        // 300 pieces @ 1 MiB -> max_in_flight_pieces = 128, 64 blocks/piece.
        // Fast peer 1 opens 128 owned pieces (taking 100% of nominal slots), yet newly
        // unchoked idle peer 2 must still receive requests via the +32 fair overflow allowance.
        let n = 300usize;
        let map = dummy_map(n, 1024 * 1024, n as u64 * 1024 * 1024);
        let mut picker = PiecePicker::new(Bitfield::new(n), &map);
        picker.have.set(0);
        picker.have.set(1);
        let bf = Bitfield::full(n);
        picker.on_peer_bitfield(&bf);
        picker.on_peer_bitfield(&bf);
        let now = Instant::now();

        // Fast peer 1 opens owned pieces up to the 75% saturation guard (96 pieces).
        let r1 = picker.next_requests_with_rate(1, &bf, 128 * 64, now, 10_000_000);
        assert_eq!(r1.len(), 96 * 64);
        assert_eq!(picker.in_flight_count(), 96);

        // Second peer fills remaining slots up to max_in_flight_pieces (128).
        let r_fill = picker.next_requests_with_rate(3, &bf, 32 * 64, now, 100_000);
        assert_eq!(r_fill.len(), 32 * 64);
        assert_eq!(picker.in_flight_count(), 128);

        // Idle peer 2 with zero requests must still get blocks via the +32 fair overflow allowance.
        let r2 = picker.next_requests_with_rate(2, &bf, 32, now, 0);
        assert!(
            !r2.is_empty(),
            "idle peer 2 must not be starved when active peers fill max_in_flight_pieces"
        );
    }

    #[test]
    fn endgame_rescues_stalled_blocks_even_after_peer_rate_decays() {
        let now = Instant::now();
        let map = dummy_map(6, 16_384, 6 * 16_384);
        let mut picker = PiecePicker::new(Bitfield::new(6), &map);
        let bf = Bitfield::full(6);
        picker.on_peer_bitfield(&bf);
        picker.on_peer_bitfield(&bf);
        assert_eq!(picker.next_requests(1, &bf, 6, now).len(), 6);

        // Decayed peer (32 KiB/s) at +1600ms is gated out (< 2500ms slow-peer medium-tail gate).
        assert_eq!(
            picker
                .next_requests_with_rate(2, &bf, 8, now + Duration::from_millis(1600), 32 * 1024)
                .len(),
            0
        );
        // Once straggler block reaches >= 2500ms, even a decayed-rate peer rescues 1 block cleanly.
        let rescue =
            picker.next_requests_with_rate(2, &bf, 8, now + Duration::from_millis(2600), 32 * 1024);
        assert_eq!(rescue.len(), 1);
    }

    #[test]
    fn rarest_first_fast_path_preserves_order_and_scales_fast_peer_quota() {
        // 300 pieces @ 1 MiB -> max_in_flight = 128, 75% threshold = 96.
        // Piece 42 has avail=1 while all other pieces have avail=3.
        let n = 300usize;
        let map = dummy_map(n, 1024 * 1024, n as u64 * 1024 * 1024);
        let mut picker = PiecePicker::new(Bitfield::new(n), &map);
        picker.have.set(0);
        picker.have.set(1);

        let full = Bitfield::full(n);
        let mut without_42 = Bitfield::full(n);
        without_42.clear(42);
        picker.on_peer_bitfield(&full);
        picker.on_peer_bitfield(&without_42);
        picker.on_peer_bitfield(&without_42);

        let now = Instant::now();
        // Peer 10 opens 96 pieces (hits 75% saturation threshold). Piece 42 (avail=1) must be picked first.
        let fill = picker.next_requests_with_context(10, &full, 96 * 64, now, 100_000, Some(0));
        assert_eq!(fill.len(), 96 * 64);
        assert_eq!(
            fill[0].index, 42,
            "strict rarest-first must select avail=1 piece first"
        );

        // Slow peer (< 1 MiB/s, >= 512 KiB/s owner floor) already owning 8 pieces is capped once >= 75% full.
        let slow_fill =
            picker.next_requests_with_context(11, &full, 12 * 64, now, 600_000, Some(0));
        assert_eq!(slow_fill.len(), 8 * 64);
        let slow_more =
            picker.next_requests_with_context(11, &full, 64, now, 600_000, Some(8 * 64));
        assert_eq!(slow_more.len(), 0);

        // Fast peer (>= 8 MiB/s) can still open remaining pieces up to 128 (< 36 owned cap).
        let fast_more =
            picker.next_requests_with_context(12, &full, 30 * 64, now, 10_000_000, Some(0));
        assert_eq!(fast_more.len(), 24 * 64);
        assert_eq!(picker.in_flight_count(), 128);

        picker.on_peer_disconnected(10, &without_42);
        picker.fail_piece(fill.last().unwrap().index);
        assert!(picker.known_min_avail >= 1);
    }

    #[test]
    fn endgame_wide_rescue_triggers_when_no_unopened_pieces_remain() {
        let now = Instant::now();
        let map = dummy_map(28, 16_384, 28 * 16_384);
        let mut picker = PiecePicker::new(Bitfield::new(28), &map);
        let bf = Bitfield::full(28);
        picker.on_peer_bitfield(&bf);
        picker.on_peer_bitfield(&bf);

        assert_eq!(picker.next_requests(1, &bf, 28, now).len(), 28);
        assert!(!picker.is_endgame_tail());

        // Before 2800ms wide-tail gate, fast peer gets 0 duplicates when >12 pieces are in flight.
        assert_eq!(
            picker
                .next_requests_with_rate(
                    2,
                    &bf,
                    8,
                    now + Duration::from_millis(2500),
                    2 * 1024 * 1024
                )
                .len(),
            0
        );
        // Past 2800ms wide-tail gate, fast (>= 2 MiB/s) peer rescues 1 straggler block (budget=1 in wide tail); <2 MiB/s peer does not.
        assert_eq!(
            picker
                .next_requests_with_rate(3, &bf, 8, now + Duration::from_millis(2900), 1024 * 1024)
                .len(),
            0
        );
        let rescue = picker.next_requests_with_rate(
            2,
            &bf,
            8,
            now + Duration::from_millis(2900),
            2 * 1024 * 1024,
        );
        assert_eq!(rescue.len(), 1);
    }

    #[test]
    fn endgame_wide_skips_actively_streaming_pieces_and_rescues_stalled_ones() {
        let past = Instant::now() - Duration::from_millis(3200);
        let now = past + Duration::from_millis(3200);
        let map = dummy_map(16, 32_768, 16 * 32_768);
        let mut picker = PiecePicker::new(Bitfield::new(16), &map);
        let bf = Bitfield::full(16);
        picker.on_peer_bitfield(&bf);
        picker.on_peer_bitfield(&bf);

        // Peer 1 requests all 32 blocks across 16 pieces at `past` (-3200ms).
        let initial = picker.next_requests_with_rate(1, &bf, 32, past, 2 * 1024 * 1024);
        assert_eq!(initial.len(), 32);
        assert!(picker.is_endgame_tail());

        // Deliver block 0 of piece 0 now -> piece 0 is actively streaming so it must not be duplicated;
        // also leave pieces 1..15 idle for 3200ms -> rescue must target an idle piece, not piece 0.
        let blk = vec![7u8; 16_384];
        match picker.on_block(1, 0, 0, &blk) {
            BlockOutcome::Pending { .. } => {}
            other => panic!("expected Pending block outcome, got {other:?}"),
        }
        let rescue = picker.next_requests_with_rate(2, &bf, 8, now, 2 * 1024 * 1024);
        assert_eq!(rescue.len(), 1);
        assert_ne!(
            rescue[0].index, 0,
            "actively streaming piece 0 must not be duplicated in wide endgame"
        );
    }

    #[test]
    fn wide_tail_does_not_silently_expire_blocks_at_5s_without_cancel() {
        let now = Instant::now();

        // Wide tail (28 > 24): 8.5s (> 8s endgame expiry, < 30s normal timeout) must NOT expire blocks silently.
        let wide_map = dummy_map(28, 16_384, 28 * 16_384);
        let mut wide_picker = PiecePicker::new(Bitfield::new(28), &wide_map);
        let wide_bf = Bitfield::full(28);
        wide_picker.on_peer_bitfield(&wide_bf);
        assert_eq!(wide_picker.next_requests(1, &wide_bf, 28, now).len(), 28);
        let _ = wide_picker.next_requests_with_rate(
            2,
            &wide_bf,
            4,
            now + Duration::from_millis(8500),
            0,
        );
        assert_eq!(wide_picker.request_timeouts, 0);
        assert!(wide_picker.take_timeout_cancels().is_empty());
        assert!(wide_picker
            .in_flight
            .values()
            .all(|p| p.unrequested_blocks == 0));

        // Tight tail (20 <= 24): 8.5s (> 8s endgame expiry) MUST expire blocks cleanly AND emit BEP-3 Cancel tuples.
        let tight_map = dummy_map(20, 16_384, 20 * 16_384);
        let mut tight_picker = PiecePicker::new(Bitfield::new(20), &tight_map);
        let tight_bf = Bitfield::full(20);
        tight_picker.on_peer_bitfield(&tight_bf);
        assert_eq!(tight_picker.next_requests(1, &tight_bf, 20, now).len(), 20);
        let _ = tight_picker.next_requests_with_rate(
            2,
            &tight_bf,
            4,
            now + Duration::from_millis(8500),
            0,
        );
        assert!(tight_picker.request_timeouts > 0);
        let cancels = tight_picker.take_timeout_cancels();
        assert_eq!(cancels.len(), 20);
        assert!(cancels.iter().all(|(p, _, _, _)| *p == 1));
    }

    #[test]
    fn endgame_wide_tail_caps_per_peer_hedges_and_escalates_fanout_at_4s() {
        let now = Instant::now();
        let map = dummy_map(40, 16_384, 40 * 16_384);
        let mut picker = PiecePicker::new(Bitfield::new(40), &map);
        let bf = Bitfield::full(40);
        picker.on_peer_bitfield(&bf);
        picker.on_peer_bitfield(&bf);

        assert_eq!(picker.next_requests(1, &bf, 40, now).len(), 40);
        // Calling 40 times for Peer 2 at +2900ms yields strictly 32 total hedged blocks (capped by wide_tail 32-block cap).
        let mut total_peer2 = 0usize;
        for _ in 0..40 {
            let r = picker.next_requests_with_rate(
                2,
                &bf,
                8,
                now + Duration::from_millis(2900),
                2 * 1024 * 1024,
            );
            total_peer2 += r.len();
        }
        assert_eq!(total_peer2, 32);
        assert_eq!(
            picker
                .next_requests_with_rate(
                    2,
                    &bf,
                    8,
                    now + Duration::from_millis(2900),
                    2 * 1024 * 1024,
                )
                .len(),
            0
        );

        // On 15 pieces, Peer 1 owns all 15 and Peer 2 hedges all 15 (15 <= 32 cap) to fill fanout=2.
        let dl_map = dummy_map(15, 16_384, 15 * 16_384);
        let mut dl_picker = PiecePicker::new(Bitfield::new(15), &dl_map);
        let dl_bf = Bitfield::full(15);
        for _ in 0..3 {
            dl_picker.on_peer_bitfield(&dl_bf);
        }
        assert_eq!(dl_picker.next_requests(1, &dl_bf, 15, now).len(), 15);
        for _ in 0..15 {
            let _ = dl_picker.next_requests_with_rate(
                2,
                &dl_bf,
                8,
                now + Duration::from_millis(2900),
                2 * 1024 * 1024,
            );
        }
        // At +3500ms (<4000ms), all 15 blocks have fanout=2 so Peer 3 gets 0 rescues.
        assert_eq!(
            dl_picker
                .next_requests_with_rate(
                    3,
                    &dl_bf,
                    8,
                    now + Duration::from_millis(3500),
                    2 * 1024 * 1024,
                )
                .len(),
            0
        );
        // At +4100ms (>=4000ms), wide_tail escalates max_fanout to 3 so Peer 3 rescues 1 block!
        assert_eq!(
            dl_picker
                .next_requests_with_rate(
                    3,
                    &dl_bf,
                    8,
                    now + Duration::from_millis(4100),
                    2 * 1024 * 1024,
                )
                .len(),
            1
        );
    }

    #[test]
    fn endgame_final_two_pieces_escalate_fanout_to_5_and_expire_at_2500ms_with_cancel() {
        let now = Instant::now();
        let map = dummy_map(2, 16_384, 2 * 16_384);
        let mut picker = PiecePicker::new(Bitfield::new(2), &map);
        let bf = Bitfield::full(2);
        for _ in 0..6 {
            picker.on_peer_bitfield(&bf);
        }

        // Peer 1 requests both final pieces at `now`.
        assert_eq!(picker.next_requests(1, &bf, 2, now).len(), 2);
        // At +1300ms (>= 1200ms), fast peers 2..=5 escalate max_fanout to 5 (2 blocks each via tail_budget=2).
        for peer in 2u64..=5 {
            assert_eq!(
                picker
                    .next_requests_with_rate(
                        peer,
                        &bf,
                        8,
                        now + Duration::from_millis(1300),
                        2 * 1024 * 1024,
                    )
                    .len(),
                2
            );
        }
        // Peer 6 sees fanout=5 saturated on both final blocks -> 0 requests.
        assert_eq!(
            picker
                .next_requests_with_rate(
                    6,
                    &bf,
                    8,
                    now + Duration::from_millis(1300),
                    2 * 1024 * 1024,
                )
                .len(),
            0
        );

        // Fresh 2-piece tail: > 2500ms triggers 2500ms <=4-piece expiry + BEP-3 Cancel tuples for Peer 1.
        let mut exp_picker = PiecePicker::new(Bitfield::new(2), &map);
        exp_picker.on_peer_bitfield(&bf);
        exp_picker.on_peer_bitfield(&bf);
        assert_eq!(exp_picker.next_requests(1, &bf, 2, now).len(), 2);
        let _ = exp_picker.next_requests_with_rate(
            2,
            &bf,
            8,
            now + Duration::from_millis(2600),
            2 * 1024 * 1024,
        );
        assert_eq!(exp_picker.request_timeouts, 2);
        let cancels = exp_picker.take_timeout_cancels();
        assert_eq!(cancels.len(), 2);
        assert!(cancels.iter().all(|(p, _, _, _)| *p == 1));
    }

    #[test]
    fn very_wide_tail_above_48_pieces_holds_4000ms_gate_and_fanout_2() {
        let now = Instant::now();
        let n_pieces = 50usize;
        let map = dummy_map(n_pieces, 16_384, n_pieces as u64 * 16_384);
        let mut picker = PiecePicker::new(Bitfield::new(n_pieces), &map);
        let bf = Bitfield::full(n_pieces);
        for _ in 0..4 {
            picker.on_peer_bitfield(&bf);
        }

        // Peer 1 opens all 50 in-flight pieces (> 48 very_wide_tail).
        assert_eq!(picker.next_requests(1, &bf, 50, now).len(), 50);
        assert_eq!(picker.in_flight_count(), 50);

        // At +3500ms (< 4000ms gate), Peer 2 must NOT duplicate any block.
        assert_eq!(
            picker
                .next_requests_with_rate(
                    2,
                    &bf,
                    8,
                    now + Duration::from_millis(3500),
                    2 * 1024 * 1024,
                )
                .len(),
            0
        );

        // At +4100ms (>= 4000ms gate), Peer 2 can hedge 1 block (fanout=2), while Peer 3 is blocked (max_fanout=2).
        assert_eq!(
            picker
                .next_requests_with_rate(
                    2,
                    &bf,
                    8,
                    now + Duration::from_millis(4100),
                    2 * 1024 * 1024,
                )
                .len(),
            1
        );
        // Peer 3 tries to push the same oldest block to fanout=3 at +4100ms -> gets another fanout-1 block instead (not fanout=3).
        let p3_reqs = picker.next_requests_with_rate(
            3,
            &bf,
            8,
            now + Duration::from_millis(4100),
            2 * 1024 * 1024,
        );
        assert_eq!(p3_reqs.len(), 1);
        assert_eq!(p3_reqs[0].index, 1, "must not exceed fanout=2 on piece 0");
    }

    #[test]
    fn eft_makespan_gate_allocates_proportionally_and_gates_slow_peer_new_pieces() {
        let now = Instant::now();
        // 20 pieces x 1 MiB = 20 MiB total; swarm = 20 MiB/s -> T_finish = 1000ms, horizon = 3000ms.
        let piece_sz = 1024 * 1024usize;
        let map = dummy_map(20, piece_sz as u64, 20 * piece_sz as u64);
        let mut picker = PiecePicker::new(Bitfield::new(20), &map);
        let dials = Arc::new(BtTuningDials::default());
        let tel = Arc::new(BtTelemetryCounters::default());
        picker.set_runtime_hooks(
            dials,
            Arc::clone(&tel),
            Arc::new(PieceBufferPool::default()),
        );
        let bf = Bitfield::full(20);
        picker.on_peer_bitfield(&bf);
        picker.on_peer_bitfield(&bf);

        let swarm_bps = 20 * 1024 * 1024;
        // With T_finish=1000ms + 5000ms margin = 6000ms horizon, slow peer @ 120 KiB/s
        // has max_total_blocks = (120 KiB/s * 6.0s) / 16 KiB = 45 blocks, and cannot open
        // a whole 1 MiB piece (64 blocks -> 8533ms > 6000ms horizon).
        let slow_reqs = picker.next_requests_with_swarm_context(
            1,
            &bf,
            64,
            now,
            120 * 1024,
            swarm_bps,
            Some(0),
        );
        assert_eq!(slow_reqs.len(), 0);
        assert!(tel.eft_slow_peer_gated_hits.load(Ordering::Relaxed) >= 1);

        // Fast peer @ 20 MiB/s is NOT gated and opens a piece immediately; then slow peer assists
        // up to its 45-block (16 KiB) horizon slice!
        let fast_reqs =
            picker.next_requests_with_swarm_context(2, &bf, 16, now, swarm_bps, swarm_bps, Some(0));
        assert_eq!(fast_reqs.len(), 16);

        let slow_assist = picker.next_requests_with_swarm_context(
            1,
            &bf,
            64,
            now,
            120 * 1024,
            swarm_bps,
            Some(0),
        );
        assert!(
            !slow_assist.is_empty() && slow_assist.len() <= 45,
            "slow peer must assist only blocks fitting in horizon (got {})",
            slow_assist.len()
        );
    }

    #[test]
    fn eft_predictive_preemption_trims_straggler_with_bep3_cancel_into_window() {
        let now = Instant::now();
        // 4 pieces x 256 KiB = 1 MiB (64 blocks total). T_finish @ 10 MiB/s = 100ms, horizon = 5100ms.
        let piece_sz = 256 * 1024usize;
        let map = dummy_map(4, piece_sz as u64, 4 * piece_sz as u64);
        let mut picker = PiecePicker::new(Bitfield::new(4), &map);
        let dials = Arc::new(BtTuningDials::default());
        let tel = Arc::new(BtTelemetryCounters::default());
        picker.set_runtime_hooks(
            dials,
            Arc::clone(&tel),
            Arc::new(PieceBufferPool::default()),
        );
        let bf = Bitfield::full(4);
        picker.on_peer_bitfield(&bf);
        picker.on_peer_bitfield(&bf);

        // Slow peer @ 100 KiB/s opens all 64 blocks before fast peer ramps (ETA = 10240ms > 5100ms).
        let initial = picker.next_requests_with_swarm_context(
            1,
            &bf,
            64,
            now,
            100 * 1024,
            100 * 1024,
            Some(0),
        );
        assert_eq!(initial.len(), 64);

        // 2.1s later (> 2000ms eft_preempt_min_age_ms), fast peer @ 10 MiB/s enters (T_finish=100ms, horizon=5100ms).
        // Fast peer preempts slow peer's excess blocks cleanly (capped at 32 per pump) with BEP-3 Cancel!
        let fast_reqs = picker.next_requests_with_swarm_context(
            2,
            &bf,
            64,
            now + Duration::from_millis(2100),
            10 * 1024 * 1024,
            10 * 1024 * 1024,
            Some(0),
        );
        assert_eq!(fast_reqs.len(), 32);
        let cancels = picker.take_timeout_cancels();
        assert_eq!(cancels.len(), 32);
        assert!(cancels.iter().all(|(pk, _, _, _)| *pk == 1));
        assert_eq!(tel.eft_straggler_preemptions.load(Ordering::Relaxed), 32);
    }

    #[test]
    fn eft_cold_start_and_sole_slow_peer_are_never_starved() {
        let now = Instant::now();
        let piece_sz = 256 * 1024usize;
        let map = dummy_map(4, piece_sz as u64, 4 * piece_sz as u64);
        let mut picker = PiecePicker::new(Bitfield::new(4), &map);
        let bf = Bitfield::full(4);
        picker.on_peer_bitfield(&bf);

        // Unmeasured cold-start peer (rate == 0) in a 20 MiB/s swarm must NEVER be gated.
        let cold =
            picker.next_requests_with_swarm_context(1, &bf, 16, now, 0, 20 * 1024 * 1024, Some(0));
        assert_eq!(cold.len(), 16);

        // Sole slow peer (200 KiB/s, below 512 KiB/s floor) must NEVER be gated.
        let sole = picker.next_requests_with_swarm_context(
            2,
            &bf,
            16,
            now,
            200 * 1024,
            200 * 1024,
            Some(0),
        );
        assert_eq!(sole.len(), 16);
    }

    #[test]
    fn unopened_availability_histogram_keeps_exact_min_avail_and_cuts_scans() {
        let now = Instant::now();
        let n = 64usize;
        let map = dummy_map(n, 16_384, n as u64 * 16_384);
        let tel = Arc::new(BtTelemetryCounters::default());
        let mut picker = PiecePicker::new(Bitfield::new(n), &map);
        picker.set_runtime_hooks(
            Arc::new(BtTuningDials::default()),
            Arc::clone(&tel),
            Arc::new(PieceBufferPool::default()),
        );
        let active_dl = Arc::new(AtomicUsize::new(25));
        picker.set_active_downloading_swarms(Arc::clone(&active_dl));
        assert!(
            picker.effective_max_in_flight() >= 32,
            "multi-swarm scaling preserves >= 4 MiB floor per swarm"
        );

        let full = Bitfield::full(n);
        picker.on_peer_bitfield(&full);
        picker.on_peer_bitfield(&full);
        // Disconnect peer 2 on piece 0 only -> piece 0 has avail 1, pieces 1..64 have avail 2.
        let mut partial = Bitfield::new(n);
        for i in 1..n {
            partial.set(i as u32);
        }
        picker.on_peer_bitfield(&partial);
        assert_eq!(picker.sync_min_unopened_avail(), 2);

        // Make piece 63 scarce (avail=2) while pieces 0..63 have avail=3 -> exact_min stays 2.
        picker.on_peer_disconnected(99, &full);
        picker.on_peer_bitfield(&full);
        // Now pieces 0..64: idx 0 has avail 2, 1..64 have avail 3.
        assert_eq!(picker.sync_min_unopened_avail(), 2);
        let reqs = picker.next_requests(1, &full, 1, now);
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].index, 0);
        // After opening piece 0, exact_min immediately advances in O(1) histogram to 3!
        assert_eq!(picker.sync_min_unopened_avail(), 3);
        // Failing piece 0 restores exact_min back to 2.
        picker.fail_piece(0);
        assert_eq!(picker.sync_min_unopened_avail(), 2);
        // Opening 0 and committing keeps exact_min at 3.
        let _ = picker.next_requests(1, &full, 1, now);
        picker.commit_verified_piece(0);
        assert_eq!(picker.sync_min_unopened_avail(), 3);

        // Next pick stops at early break rather than scanning all 64 pieces repeatedly.
        let before = tel.picker_scan_iters_total.load(Ordering::Relaxed);
        let reqs2 = picker.next_requests(2, &full, 1, now);
        let delta = tel.picker_scan_iters_total.load(Ordering::Relaxed) - before;
        assert_eq!(reqs2.len(), 1);
        assert!(
            delta < n as u64,
            "expected early break on exact_min=3, scanned {delta}"
        );
    }

    #[test]
    fn rarest_first_never_skips_high_priority_or_bep47_probe_due_to_early_exit() {
        let n = 64usize;
        let map = dummy_map(n, 16_384, n as u64 * 16_384);
        let mut picker = PiecePicker::new(Bitfield::new(n), &map);
        let full = Bitfield::full(n);
        picker.on_peer_bitfield(&full);

        // Set piece 0 to prio 8 (BEP-47 padding probe / first-last) and cursor away from 0.
        let mut prios = vec![1u8; n];
        prios[0] = 8;
        prios[5] = 6;
        picker.set_piece_priorities(prios);
        picker.cursor = 10;

        let now = Instant::now();
        let first = picker.next_requests(1, &full, 1, now);
        assert_eq!(first.len(), 1);
        assert_eq!(
            first[0].index, 0,
            "prio 8 piece must be picked before cursor=10 prio 1 pieces"
        );

        // Next pick must select prio 6 (piece 5) before prio 1 pieces.
        picker.cursor = 20;
        let second = picker.next_requests(2, &full, 1, now);
        assert_eq!(second.len(), 1);
        assert_eq!(
            second[0].index, 5,
            "prio 6 piece must be picked before cursor=20 prio 1 pieces"
        );
    }

    #[test]
    fn o1_wanted_and_unopened_counters_match_full_scan_and_expiry_unifies() {
        let n = 10usize;
        let map = dummy_map(n, 32_768, n as u64 * 32_768);
        let mut picker = PiecePicker::new(Bitfield::new(n), &map);
        let full = Bitfield::full(n);
        picker.on_peer_bitfield(&full);

        let assert_parity = |pk: &PiecePicker| {
            let scan_wanted_rem = (0..pk.piece_sizes.len())
                .filter(|&i| pk.piece_priorities[i] > 0 && !pk.have.has(i as u32))
                .count();
            let scan_unopened = (0..pk.piece_sizes.len())
                .filter(|&i| {
                    pk.piece_priorities[i] > 0
                        && !pk.have.has(i as u32)
                        && !pk.in_flight.contains_key(&(i as u32))
                })
                .count();
            assert_eq!(pk.wanted_remaining_pieces(), scan_wanted_rem);
            assert_eq!(pk.unopened_wanted_count(), scan_unopened);
            assert_eq!(pk.is_wanted_complete(), scan_wanted_rem == 0);
            assert_eq!(pk.has_unopened_wanted(), scan_unopened > 0);
        };

        assert_parity(&picker);
        // Skip pieces 6..10 -> 6 wanted remaining.
        let mut prios = vec![1u8; n];
        for p in &mut prios[6..] {
            *p = 0;
        }
        picker.set_piece_priorities(prios);
        assert_parity(&picker);
        assert_eq!(picker.wanted_remaining_pieces(), 6);
        assert_eq!(picker.effective_expiry_for_peer(), Duration::from_secs(30));

        // Open all 6 wanted pieces (12 blocks total) -> 0 unopened, 6 in_flight -> endgame expiry (8s).
        let t0 = Instant::now();
        let reqs = picker.next_requests(1, &full, 12, t0);
        assert_eq!(reqs.len(), 12);
        assert_parity(&picker);
        assert!(!picker.has_unopened_wanted());
        assert_eq!(picker.in_flight_count(), 6);
        assert_eq!(
            picker.effective_expiry_for_peer(),
            Duration::from_millis(8000)
        );

        // Commit 2 pieces -> 4 in_flight -> tight endgame expiry unifies to 2500ms!
        let p0 = reqs[0].index;
        let p1 = reqs.iter().find(|r| r.index != p0).unwrap().index;
        picker.commit_verified_piece(p0);
        picker.commit_verified_piece(p1);
        assert_parity(&picker);
        assert_eq!(picker.in_flight_count(), 4);
        assert_eq!(
            picker.effective_expiry_for_peer(),
            Duration::from_millis(2500)
        );

        // Deterministic clock injection via on_block_at.
        let p2 = reqs
            .iter()
            .find(|r| r.index != p0 && r.index != p1)
            .unwrap()
            .index;
        let t1 = t0 + Duration::from_secs(5);
        let outcome = picker.on_block_at(1, p2, 0, &[0xAB; 16_384], t1);
        assert!(matches!(outcome, BlockOutcome::Pending { .. }));
        assert_eq!(picker.in_flight.get(&p2).unwrap().last_block_at, t1);

        // Fail p2 -> unopened jumps back to 1 and expiry returns to 30s.
        picker.fail_piece(p2);
        assert_parity(&picker);
        assert_eq!(picker.unopened_wanted_count(), 1);
        assert_eq!(picker.effective_expiry_for_peer(), Duration::from_secs(30));

        // Parole isolates p2 exclusively to peer 7.
        picker.set_piece_parole(p2, 7);
        assert!(picker.next_requests(1, &full, 2, t1).is_empty());
        let parole_reqs = picker.next_requests(7, &full, 2, t1);
        assert_eq!(parole_reqs.len(), 2);
        assert!(parole_reqs.iter().all(|r| r.index == p2));
    }

    #[test]
    fn cold_seed_compact_drops_working_vecs_and_expands_on_recheck_or_priority() {
        let piece_count = 4_000usize;
        let piece_len = 262_144u64;
        let total_size = piece_count as u64 * piece_len;
        let map = dummy_map(piece_count, piece_len, total_size);
        let mut picker = PiecePicker::new(Bitfield::full(piece_count), &map);
        assert!(!picker.is_compacted());
        assert!(picker.working_vecs_heap_bytes() > 32 * 1024);

        // Compacting a 100% complete seed drops availability, piece_priorities, piece_sizes,
        // and unopened_avail_hist down to 0 heap bytes while preserving bitfield + accounting.
        assert!(picker.compact_for_seeding());
        assert!(picker.is_compacted());
        assert_eq!(picker.working_vecs_heap_bytes(), 0);
        assert!(picker.is_complete());
        assert_eq!(picker.verified_bytes(), total_size);
        assert_eq!(picker.piece_states().len(), piece_count);
        assert!(picker.piece_states().iter().all(|&s| s == 2));
        assert!(picker
            .next_missing_unclaimed_piece(&HashSet::new())
            .is_none());

        // Priority change lazily re-expands working vectors cleanly.
        picker.set_piece_priorities(vec![1; piece_count]);
        assert!(!picker.is_compacted());
        assert_eq!(picker.piece_availability().len(), piece_count);
        assert_eq!(picker.piece_priorities().len(), piece_count);
        assert_eq!(picker.verified_bytes(), total_size);

        // Re-compacting and then expanding explicitly works cleanly too.
        assert!(picker.compact_for_seeding());
        assert!(picker.is_compacted());
        picker.ensure_expanded();
        assert!(!picker.is_compacted());
        assert_eq!(picker.piece_availability().len(), piece_count);
    }

    #[test]
    fn commit_verified_piece_is_idempotent_and_invalidate_pieces_clears_have() {
        let map = dummy_map(3, 16_384, 49_152);
        let mut picker = PiecePicker::new(Bitfield::new(3), &map);
        assert!(picker.commit_verified_piece(0));
        assert!(!picker.commit_verified_piece(0));
        assert!(!picker.commit_verified_piece(99));
        assert_eq!(picker.verified_bytes(), 16_384);
        assert_eq!(picker.wanted_remaining_pieces(), 2);

        picker.invalidate_pieces(&[0, 99]);
        assert!(!picker.have().has(0));
        assert_eq!(picker.verified_bytes(), 0);
        assert_eq!(picker.wanted_remaining_pieces(), 3);
        assert!(!picker.is_wanted_complete());
        assert!(picker.commit_verified_piece(0));
    }

    #[test]
    fn sparse_peer_bitfield_skips_empty_bytes_preserving_rarest_first() {
        let n = 256usize;
        let map = dummy_map(n, 16_384, n as u64 * 16_384);
        let tel = Arc::new(crate::telemetry::BtTelemetryCounters::default());
        let mut picker = PiecePicker::new(Bitfield::new(n), &map);
        picker.set_runtime_hooks(
            Arc::new(BtTuningDials::default()),
            Arc::clone(&tel),
            Arc::new(PieceBufferPool::default()),
        );
        let full = Bitfield::full(n);
        picker.on_peer_bitfield(&full);
        let mut sparse = Bitfield::new(n);
        sparse.set(240);
        picker.on_peer_bitfield(&sparse);

        let before = tel.picker_scan_iters_total.load(Ordering::Relaxed);
        let reqs = picker.next_requests(42, &sparse, 1, Instant::now());
        let delta = tel.picker_scan_iters_total.load(Ordering::Relaxed) - before;
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].index, 240);
        assert!(
            delta < 64,
            "expected byte-skip across 31 empty peer bytes, got {delta} scan iters"
        );
    }
}
