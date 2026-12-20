use bytes::{Bytes, BytesMut};
use std::collections::VecDeque;

pub const TS_PACKET_SIZE: usize = 188;
pub const TS_SYNC_BYTE: u8 = 0x47;
/// Target broadcast chunk size: `174 * 188 = 32,712` bytes (`~32 KiB`, exact 188-byte aligned).
pub const TS_CHUNK_TARGET_BYTES: usize = 174 * TS_PACKET_SIZE;
/// Maximum prebuffer chunks kept per channel (`16 * 32 KiB = 512 KiB`).
pub const TS_PREBUFFER_MAX_CHUNKS: usize = 16;

/// MPEG-TS 188-byte packet framer locking onto `0x47` sync bytes and extracting
/// PAT (`PID 0x0000`) & PMT packets so late-joining clients and failover switches
/// always receive decoder-safe aligned packets.
#[derive(Debug, Default)]
pub struct TsSyncFramer {
    buf: BytesMut,
    synced: bool,
    pmt_pid: Option<u16>,
    latest_pat: Option<Bytes>,
    latest_pmt: Option<Bytes>,
    out_accum: BytesMut,
}

impl TsSyncFramer {
    pub fn new() -> Self {
        Self {
            buf: BytesMut::with_capacity(TS_CHUNK_TARGET_BYTES + TS_PACKET_SIZE * 4),
            synced: false,
            pmt_pid: None,
            latest_pat: None,
            latest_pmt: None,
            out_accum: BytesMut::with_capacity(TS_CHUNK_TARGET_BYTES),
        }
    }

    pub fn latest_pat(&self) -> Option<&Bytes> {
        self.latest_pat.as_ref()
    }

    pub fn latest_pmt(&self) -> Option<&Bytes> {
        self.latest_pmt.as_ref()
    }

    /// Reset framing lock and clear stale PAT/PMT (e.g., on upstream failover).
    pub fn reset_sync(&mut self) {
        self.buf.clear();
        self.out_accum.clear();
        self.synced = false;
        self.pmt_pid = None;
        self.latest_pat = None;
        self.latest_pmt = None;
    }

    /// Push arbitrary upstream bytes and emit zero or more strictly `188`-byte-aligned TS chunks
    /// (every emitted chunk begins with `0x47` and has `len % 188 == 0`).
    pub fn push(&mut self, data: &[u8]) -> Vec<Bytes> {
        if data.is_empty() {
            return Vec::new();
        }
        self.buf.extend_from_slice(data);
        let mut emitted = Vec::new();

        loop {
            if !self.synced && !self.lock_sync() {
                break;
            }

            if self.buf.len() < TS_PACKET_SIZE {
                break;
            }

            if self.buf[0] != TS_SYNC_BYTE {
                self.synced = false;
                let _ = self.buf.split_to(1);
                continue;
            }

            let pkt = self.buf.split_to(TS_PACKET_SIZE);
            self.inspect_packet(&pkt);
            self.out_accum.extend_from_slice(&pkt);

            if self.out_accum.len() >= TS_CHUNK_TARGET_BYTES {
                emitted.push(self.out_accum.split().freeze());
            }
        }

        // Flush smaller aligned bursts promptly when we already have aligned packets and input drained.
        if emitted.is_empty()
            && !self.out_accum.is_empty()
            && self.out_accum.len() >= TS_PACKET_SIZE * 4
        {
            emitted.push(self.out_accum.split().freeze());
        }

        emitted
    }

    /// Flush any remaining aligned packets currently buffered in `out_accum`.
    pub fn flush(&mut self) -> Option<Bytes> {
        if self.out_accum.is_empty() {
            None
        } else {
            Some(self.out_accum.split().freeze())
        }
    }

    fn lock_sync(&mut self) -> bool {
        let len = self.buf.len();
        if len < TS_PACKET_SIZE {
            return false;
        }
        for pos in 0..len {
            if self.buf[pos] != TS_SYNC_BYTE {
                continue;
            }
            // Verify 3-byte sync (0x47 at pos, pos+188, and pos+376 when available) to avoid false locks.
            if pos + 2 * TS_PACKET_SIZE < len {
                if self.buf[pos + TS_PACKET_SIZE] == TS_SYNC_BYTE
                    && self.buf[pos + 2 * TS_PACKET_SIZE] == TS_SYNC_BYTE
                {
                    if pos > 0 {
                        let _ = self.buf.split_to(pos);
                    }
                    self.synced = true;
                    return true;
                }
            } else if pos + TS_PACKET_SIZE < len {
                if self.buf[pos + TS_PACKET_SIZE] == TS_SYNC_BYTE {
                    if pos > 0 {
                        let _ = self.buf.split_to(pos);
                    }
                    self.synced = true;
                    return true;
                }
            } else if len - pos == TS_PACKET_SIZE {
                // Exactly one packet left; wait for next byte unless we already saw 0x47 at pos 0
                // and buffer has no garbage before it.
                if pos > 0 {
                    let _ = self.buf.split_to(pos);
                }
                return false;
            }
        }
        // Discard leading bytes with no 0x47 sync candidate (keep last 187 bytes at most).
        if self.buf.len() > TS_PACKET_SIZE {
            let drop_n = self.buf.len() - TS_PACKET_SIZE;
            let _ = self.buf.split_to(drop_n);
        }
        false
    }

    fn inspect_packet(&mut self, pkt: &[u8]) {
        if pkt.len() != TS_PACKET_SIZE || pkt[0] != TS_SYNC_BYTE {
            return;
        }
        let pid = (((pkt[1] & 0x1F) as u16) << 8) | (pkt[2] as u16);
        let pusi = (pkt[1] & 0x40) != 0;
        if pid == 0x0000 && pusi {
            if let Some(found_pmt) = parse_pat_pmt_pid(pkt) {
                self.latest_pat = Some(Bytes::copy_from_slice(pkt));
                if self.pmt_pid != Some(found_pmt) {
                    self.latest_pmt = None;
                }
                self.pmt_pid = Some(found_pmt);
            }
        } else if Some(pid) == self.pmt_pid && pusi {
            self.latest_pmt = Some(Bytes::copy_from_slice(pkt));
        }
    }
}

/// Extract the first non-NIT program PMT PID from a 188-byte MPEG-TS PAT packet (`PID 0x0000`).
pub fn parse_pat_pmt_pid(pkt: &[u8]) -> Option<u16> {
    if pkt.len() != TS_PACKET_SIZE || pkt[0] != TS_SYNC_BYTE {
        return None;
    }
    let pusi = (pkt[1] & 0x40) != 0;
    if !pusi {
        return None;
    }
    let afc = (pkt[3] >> 4) & 0x03;
    let mut off = 4usize;
    if afc == 2 || afc == 0 {
        return None;
    }
    if afc == 3 {
        let af_len = *pkt.get(off)? as usize;
        off = off.checked_add(1 + af_len)?;
    }
    let pointer = *pkt.get(off)? as usize;
    off = off.checked_add(1 + pointer)?;
    // PAT table_id must be 0x00
    if *pkt.get(off)? != 0x00 {
        return None;
    }
    let sec_len = (((*pkt.get(off + 1)? & 0x0F) as usize) << 8) | (*pkt.get(off + 2)? as usize);
    let sec_end = (off + 3 + sec_len).min(TS_PACKET_SIZE);
    let entries_start = off + 8;
    let entries_end = sec_end.saturating_sub(4); // exclude 4-byte CRC32
    let mut cur = entries_start;
    while cur + 4 <= entries_end {
        let prog_num = ((pkt[cur] as u16) << 8) | (pkt[cur + 1] as u16);
        let pid = (((pkt[cur + 2] & 0x1F) as u16) << 8) | (pkt[cur + 3] as u16);
        if prog_num != 0 && pid != 0 {
            return Some(pid);
        }
        cur += 4;
    }
    None
}

/// Bounded prebuffer (`<=16` chunks + cached PAT/PMT) attached to each active `ChannelSession`
/// for instant channel zap without waiting for the next keyframe/PAT cycle.
#[derive(Debug, Default)]
pub struct TsPrebuffer {
    chunks: VecDeque<Bytes>,
    max_chunks: usize,
    pat: Option<Bytes>,
    pmt: Option<Bytes>,
}

impl TsPrebuffer {
    pub fn new(max_chunks: usize) -> Self {
        let cap = max_chunks.clamp(1, TS_PREBUFFER_MAX_CHUNKS);
        Self {
            chunks: VecDeque::with_capacity(cap),
            max_chunks: cap,
            pat: None,
            pmt: None,
        }
    }

    pub fn push(&mut self, chunk: Bytes, pat: Option<Bytes>, pmt: Option<Bytes>) {
        if pat.is_some() {
            self.pat = pat;
        }
        if pmt.is_some() {
            self.pmt = pmt;
        }
        while self.chunks.len() >= self.max_chunks {
            self.chunks.pop_front();
        }
        self.chunks.push_back(chunk);
    }

    /// Return a decoder-friendly startup burst (latest PAT + PMT followed by recent TS chunks).
    pub fn snapshot_for_join(&self) -> Vec<Bytes> {
        let mut out = Vec::with_capacity(self.chunks.len() + 2);
        if let Some(pat) = &self.pat {
            out.push(pat.clone());
        }
        if let Some(pmt) = &self.pmt {
            out.push(pmt.clone());
        }
        for c in &self.chunks {
            out.push(c.clone());
        }
        out
    }

    pub fn clear(&mut self) {
        self.chunks.clear();
        self.pat = None;
        self.pmt = None;
    }

    pub fn len(&self) -> usize {
        self.chunks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    pub fn fill_pct(&self) -> u8 {
        if self.max_chunks == 0 {
            0
        } else {
            ((self.chunks.len().saturating_mul(100)) / self.max_chunks).min(100) as u8
        }
    }
}
