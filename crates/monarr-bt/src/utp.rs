use crate::mse::SplitStream;
use monarr_core::{MonarrError, Result};
use rand::RngExt;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, Notify};
use tokio_util::sync::CancellationToken;

/// uTP connections are keyed by remote address and receive connection id.
type UtpConnKey = (SocketAddr, u16);
type UtpConnHandle = Arc<Mutex<UtpInner>>;
/// Decoded uTP packet: header, optional selective-ack bitmask, payload.
type DecodedUtpPacket<'a> = (UtpHeader, Option<Vec<u8>>, &'a [u8]);

pub const UTP_MTU: usize = 1200;
pub const UTP_HEADER_LEN: usize = 20;
pub const MAX_UTP_BUFFER_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_CONN_REORDER_BYTES: usize = 256 * 1024;
pub const MAX_UNESTABLISHED_PER_IP: usize = 8;
pub const UNESTABLISHED_OR_CLOSED_EXPIRY: Duration = Duration::from_secs(10);
pub const CCONTROL_TARGET_US: f64 = 100_000.0;
pub const MIN_WINDOW_SIZE: usize = 150;
pub const BASE_DELAY_SLOTS: usize = 120;
const MIN_RTO_MS: u64 = 100;
const INITIAL_RTO_MS: u64 = 500;
const MAX_RTO_MS: u64 = 10_000;
const MAX_BACKOFF_RTO_MS: u64 = 15_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum UtpPacketType {
    Data = 0,
    Fin = 1,
    State = 2,
    Reset = 3,
    Syn = 4,
}

impl UtpPacketType {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Data),
            1 => Some(Self::Fin),
            2 => Some(Self::State),
            3 => Some(Self::Reset),
            4 => Some(Self::Syn),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UtpHeader {
    pub pkt_type: UtpPacketType,
    pub extension: u8,
    pub connection_id: u16,
    pub timestamp_us: u32,
    pub timestamp_diff_us: u32,
    pub wnd_size: u32,
    pub seq_nr: u16,
    pub ack_nr: u16,
}

impl UtpHeader {
    pub fn encode(&self, out: &mut Vec<u8>) {
        let type_ver = ((self.pkt_type as u8) << 4) | 1;
        out.push(type_ver);
        out.push(self.extension);
        out.extend_from_slice(&self.connection_id.to_be_bytes());
        out.extend_from_slice(&self.timestamp_us.to_be_bytes());
        out.extend_from_slice(&self.timestamp_diff_us.to_be_bytes());
        out.extend_from_slice(&self.wnd_size.to_be_bytes());
        out.extend_from_slice(&self.seq_nr.to_be_bytes());
        out.extend_from_slice(&self.ack_nr.to_be_bytes());
    }

    /// Encode header plus optional BEP-29 extension=1 SACK bitmask (4-byte aligned, up to 32 bytes).
    pub fn encode_with_sack(&self, sack: Option<&[u8]>, out: &mut Vec<u8>) {
        if let Some(mask) = sack.filter(|m| !m.is_empty() && m.len() <= 32) {
            let mut hdr = self.clone();
            hdr.extension = 1;
            hdr.encode(out);
            out.push(0); // next_ext = 0
            out.push(mask.len() as u8);
            out.extend_from_slice(mask);
        } else {
            let mut hdr = self.clone();
            hdr.extension = 0;
            hdr.encode(out);
        }
    }

    pub fn decode(raw: &[u8]) -> Result<DecodedUtpPacket<'_>> {
        if raw.len() < UTP_HEADER_LEN {
            return Err(MonarrError::Parse(
                "uTP packet shorter than 20 bytes".into(),
            ));
        }
        let ver = raw[0] & 0x0F;
        if ver != 1 {
            return Err(MonarrError::Parse(format!("unsupported uTP version {ver}")));
        }
        let pkt_type = UtpPacketType::from_u8(raw[0] >> 4)
            .ok_or_else(|| MonarrError::Parse("invalid uTP packet type".into()))?;
        let mut ext = raw[1];
        let connection_id = u16::from_be_bytes([raw[2], raw[3]]);
        let timestamp_us = u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]);
        let timestamp_diff_us = u32::from_be_bytes([raw[8], raw[9], raw[10], raw[11]]);
        let wnd_size = u32::from_be_bytes([raw[12], raw[13], raw[14], raw[15]]);
        let seq_nr = u16::from_be_bytes([raw[16], raw[17]]);
        let ack_nr = u16::from_be_bytes([raw[18], raw[19]]);

        let mut offset = UTP_HEADER_LEN;
        let mut sack = None;
        let mut ext_steps = 0usize;
        while ext != 0 {
            ext_steps += 1;
            if ext_steps > 8 || offset + 2 > raw.len() {
                return Err(MonarrError::Parse("malformed uTP extension header".into()));
            }
            let next_ext = raw[offset];
            let ext_len = raw[offset + 1] as usize;
            offset += 2;
            if offset + ext_len > raw.len() {
                return Err(MonarrError::Parse("truncated uTP extension payload".into()));
            }
            if ext == 1 {
                sack = Some(raw[offset..offset + ext_len].to_vec());
            }
            offset += ext_len;
            ext = next_ext;
        }

        Ok((
            Self {
                pkt_type,
                extension: raw[1],
                connection_id,
                timestamp_us,
                timestamp_diff_us,
                wnd_size,
                seq_nr,
                ack_nr,
            },
            sack,
            &raw[offset..],
        ))
    }
}

/// Build a BEP-29 4-byte-aligned SACK bitmask (up to 32 bytes / 256 packets) for out-of-order packets.
fn build_sack_bitmask(
    ack_nr: u16,
    recv_reorder: &BTreeMap<u16, Vec<u8>>,
    fin_seq: Option<u16>,
) -> Option<Vec<u8>> {
    let base = ack_nr.wrapping_add(2);
    let mut offsets = Vec::new();
    for &seq in recv_reorder.keys() {
        let diff = seq.wrapping_sub(base);
        if diff < 256 {
            offsets.push(diff as usize);
        }
    }
    if let Some(fs) = fin_seq {
        let diff = fs.wrapping_sub(base);
        if diff < 256 {
            offsets.push(diff as usize);
        }
    }
    let max_offset = offsets.iter().copied().max()?;
    let raw_bytes = (max_offset / 8) + 1;
    let aligned = raw_bytes.div_ceil(4).saturating_mul(4).clamp(4, 32);
    let mut mask = vec![0u8; aligned];
    for off in offsets {
        mask[off / 8] |= 1u8 << (off % 8);
    }
    Some(mask)
}

/// RFC 6817 signed 32-bit wrapping less-than comparison for modular microsecond timestamps.
#[inline]
fn delay_lt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

/// Compute BEP-29 `timestamp_difference_microseconds`, avoiding the `0` ("unset") sentinel
/// when a valid remote timestamp was observed.
#[inline]
fn compute_timestamp_diff_us(now_us: u32, remote_ts_us: u32) -> u32 {
    let diff = now_us.wrapping_sub(remote_ts_us);
    if diff == 0 {
        1
    } else {
        diff
    }
}

/// Jacobson/Karels (RFC 6298) SRTT / RTTVAR estimator with 100 ms minimum RTO.
#[derive(Debug, Clone)]
pub struct RttEstimator {
    srtt_us: Option<f64>,
    rttvar_us: f64,
    rto_ms: u64,
}

impl RttEstimator {
    pub fn new() -> Self {
        Self {
            srtt_us: None,
            rttvar_us: 0.0,
            rto_ms: INITIAL_RTO_MS,
        }
    }

    pub fn record_sample(&mut self, rtt: Duration) {
        let sample = (rtt.as_micros() as f64).clamp(1_000.0, 30_000_000.0);
        match self.srtt_us {
            None => {
                self.srtt_us = Some(sample);
                self.rttvar_us = sample / 2.0;
            }
            Some(srtt) => {
                let err = (srtt - sample).abs();
                self.rttvar_us = 0.75 * self.rttvar_us + 0.25 * err;
                self.srtt_us = Some(0.875 * srtt + 0.125 * sample);
            }
        }
        let srtt = self.srtt_us.unwrap_or(sample);
        let rto_us = srtt + (4.0 * self.rttvar_us).max(10_000.0);
        self.rto_ms = ((rto_us / 1_000.0).ceil() as u64).clamp(MIN_RTO_MS, MAX_RTO_MS);
    }

    pub fn srtt_us(&self) -> Option<f64> {
        self.srtt_us
    }

    pub fn rto_ms(&self) -> u64 {
        self.rto_ms
    }

    pub fn rto_for_retransmit(&self, retransmits: u32) -> Duration {
        let backed_off = self
            .rto_ms
            .saturating_mul(1u64 << retransmits.min(4))
            .min(MAX_BACKOFF_RTO_MS);
        Duration::from_millis(backed_off)
    }
}

impl Default for RttEstimator {
    fn default() -> Self {
        Self::new()
    }
}

/// 120-slot 1-second ring buffer tracking 2-minute sliding minimum base delay
/// using RFC 6817 signed 32-bit wrapping arithmetic relative to a per-connection anchor.
#[derive(Debug, Clone)]
pub struct BaseDelayHistory {
    slots: [Option<i32>; BASE_DELAY_SLOTS],
    idx: usize,
    last_shift_sec: u64,
    delay_base_ref: Option<u32>,
}

impl BaseDelayHistory {
    pub fn new() -> Self {
        Self {
            slots: [None; BASE_DELAY_SLOTS],
            idx: 0,
            last_shift_sec: 0,
            delay_base_ref: None,
        }
    }

    pub fn record(&mut self, now_secs: u64, delay_us: u32) {
        if delay_us == 0 {
            return;
        }
        if now_secs > self.last_shift_sec {
            let advance = (now_secs - self.last_shift_sec).min(BASE_DELAY_SLOTS as u64) as usize;
            for _ in 0..advance {
                self.idx = (self.idx + 1) % BASE_DELAY_SLOTS;
                self.slots[self.idx] = None;
            }
            self.last_shift_sec = now_secs;
            if let Some(min_rel) = self.slots.iter().flatten().copied().min() {
                if min_rel.abs() > 100_000_000 {
                    if let Some(anchor) = self.delay_base_ref {
                        self.delay_base_ref = Some(anchor.wrapping_add(min_rel as u32));
                        for slot in self.slots.iter_mut().flatten() {
                            *slot = slot.wrapping_sub(min_rel);
                        }
                    }
                }
            } else {
                self.delay_base_ref = None;
            }
        }
        let anchor = *self.delay_base_ref.get_or_insert(delay_us);
        let rel = delay_us.wrapping_sub(anchor) as i32;
        match self.slots[self.idx] {
            None => self.slots[self.idx] = Some(rel),
            Some(cur_rel) => {
                let cur_abs = anchor.wrapping_add(cur_rel as u32);
                if delay_lt(delay_us, cur_abs) {
                    self.slots[self.idx] = Some(rel);
                }
            }
        }
    }

    pub fn base_delay_opt(&self) -> Option<u32> {
        let anchor = self.delay_base_ref?;
        let min_rel = self.slots.iter().flatten().copied().min()?;
        Some(anchor.wrapping_add(min_rel as u32))
    }

    pub fn base_delay(&self) -> u32 {
        self.base_delay_opt().unwrap_or(0)
    }

    pub fn queuing_delay_us(&self, delay_us: u32) -> u32 {
        if delay_us == 0 {
            return 0;
        }
        let Some(base) = self.base_delay_opt() else {
            return 0;
        };
        (delay_us.wrapping_sub(base) as i32).max(0) as u32
    }
}

impl Default for BaseDelayHistory {
    fn default() -> Self {
        Self::new()
    }
}

/// LEDBAT (RFC 6817 / BEP-29) queuing-delay congestion controller.
#[derive(Debug, Clone)]
pub struct LedbatController {
    pub cwnd: usize,
    pub base_delays: BaseDelayHistory,
    pub last_loss_at: Option<Instant>,
}

impl LedbatController {
    pub fn new() -> Self {
        Self {
            cwnd: UTP_MTU * 4,
            base_delays: BaseDelayHistory::new(),
            last_loss_at: None,
        }
    }

    pub fn on_ack(
        &mut self,
        now_secs: u64,
        bytes_acked: usize,
        timestamp_diff_us: u32,
        max_conn_window: usize,
    ) {
        if bytes_acked == 0 {
            return;
        }
        self.base_delays.record(now_secs, timestamp_diff_us);
        let our_delay = self.base_delays.queuing_delay_us(timestamp_diff_us) as f64;
        let off_target = ((CCONTROL_TARGET_US - our_delay) / CCONTROL_TARGET_US).clamp(-1.0, 1.0);
        let max_cwnd = max_conn_window.max(UTP_MTU * 2) as f64;
        let cur_cwnd = (self.cwnd.max(MIN_WINDOW_SIZE)) as f64;
        let gain = (UTP_MTU as f64) * (bytes_acked as f64) / cur_cwnd;
        let next = (cur_cwnd + off_target * gain).clamp(MIN_WINDOW_SIZE as f64, max_cwnd);
        self.cwnd = next as usize;
    }

    pub fn on_loss(&mut self, now: Instant) {
        if self
            .last_loss_at
            .is_some_and(|t| now.saturating_duration_since(t) < Duration::from_millis(200))
        {
            return;
        }
        self.last_loss_at = Some(now);
        self.cwnd = (self.cwnd / 2).max(MIN_WINDOW_SIZE);
    }
}

impl Default for LedbatController {
    fn default() -> Self {
        Self::new()
    }
}

/// Global 8 MiB atomic buffer budget shared across all uTP sockets.
#[derive(Debug)]
pub struct UtpBufferBudget {
    used: AtomicUsize,
    cap: usize,
}

impl UtpBufferBudget {
    pub fn new(cap: usize) -> Self {
        Self {
            used: AtomicUsize::new(0),
            cap: cap.max(64 * 1024),
        }
    }

    pub fn used_bytes(&self) -> usize {
        self.used.load(Ordering::Relaxed)
    }

    pub fn cap_bytes(&self) -> usize {
        self.cap
    }

    pub fn remaining_bytes(&self) -> usize {
        self.cap.saturating_sub(self.used.load(Ordering::Relaxed))
    }

    pub fn try_reserve(&self, bytes: usize) -> bool {
        let mut cur = self.used.load(Ordering::Acquire);
        loop {
            let next = cur.saturating_add(bytes);
            if next > self.cap {
                return false;
            }
            match self
                .used
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }

    pub fn release(&self, bytes: usize) {
        let mut cur = self.used.load(Ordering::Acquire);
        loop {
            let next = cur.saturating_sub(bytes);
            match self
                .used
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
    }

    pub fn current_conn_window(&self) -> usize {
        let pct = self.used.load(Ordering::Relaxed).saturating_mul(100) / self.cap.max(1);
        if pct >= 85 {
            16 * 1024
        } else if pct >= 60 {
            32 * 1024
        } else {
            64 * 1024
        }
    }

    /// Dynamic per-connection window ceiling up to 512 KiB–2 MiB scaled by `(budget_free / active_conns)`.
    pub fn dynamic_conn_window(&self, active_conns: usize) -> usize {
        let pct = self.used.load(Ordering::Relaxed).saturating_mul(100) / self.cap.max(1);
        let free = self.remaining_bytes();
        let fair_share = free / active_conns.max(1);
        let (floor, ceil) = if pct >= 85 {
            (16 * 1024, 64 * 1024)
        } else if pct >= 60 {
            (32 * 1024, 512 * 1024)
        } else {
            (64 * 1024, 2 * 1024 * 1024)
        };
        fair_share.clamp(floor, ceil).min(self.cap)
    }
}

impl Default for UtpBufferBudget {
    fn default() -> Self {
        Self::new(MAX_UTP_BUFFER_BYTES)
    }
}

#[derive(Debug)]
struct InFlightPacket {
    pkt_type: UtpPacketType,
    data: Vec<u8>,
    sent_at: Instant,
    retransmits: u32,
}

#[derive(Debug)]
struct UtpInner {
    peer_addr: SocketAddr,
    send_id: u16,
    #[allow(dead_code)]
    recv_id: u16,
    connected: bool,
    handshake_confirmed: bool,
    fin_sent: bool,
    fin_enqueued: bool,
    fin_tx_seq: Option<u16>,
    fin_tx_acked: bool,
    fin_seq: Option<u16>,
    fin_received: bool,
    closed: bool,
    seq_nr: u16,
    ack_nr: u16,
    last_remote_ts_us: u32,
    remote_wnd: usize,
    ledbat: LedbatController,
    rtt: RttEstimator,
    next_tx_at: Instant,
    send_pending: VecDeque<u8>,
    unacked: BTreeMap<u16, InFlightPacket>,
    unacked_bytes: usize,
    dup_acks: u32,
    last_ack_nr: u16,
    highest_sacked_seq: Option<u16>,
    sacked_seqs: BTreeSet<u16>,
    fast_retransmitted_seq: Option<u16>,
    recv_reorder: BTreeMap<u16, Vec<u8>>,
    reorder_bytes: usize,
    recv_buf: VecDeque<u8>,
    reserved_budget_bytes: usize,
    read_waker: Option<Waker>,
    write_waker: Option<Waker>,
    connect_notify: Option<Arc<Notify>>,
    last_rx_at: Instant,
}

impl UtpInner {
    fn release_budget(&mut self, budget: &UtpBufferBudget, amount: usize) {
        let rel = amount.min(self.reserved_budget_bytes);
        if rel > 0 {
            self.reserved_budget_bytes -= rel;
            budget.release(rel);
        }
    }

    fn release_all_budget(&mut self, budget: &UtpBufferBudget) {
        let rel = self.reserved_budget_bytes;
        self.reserved_budget_bytes = 0;
        self.send_pending.clear();
        self.unacked.clear();
        self.unacked_bytes = 0;
        self.recv_buf.clear();
        self.recv_reorder.clear();
        self.reorder_bytes = 0;
        if rel > 0 {
            budget.release(rel);
        }
    }

    fn advertised_wnd_size(&self, budget: &UtpBufferBudget, active_conns: usize) -> u32 {
        let conn_recv_cap = budget.dynamic_conn_window(active_conns);
        let buffered = self.recv_buf.len().saturating_add(self.reorder_bytes);
        let conn_avail = conn_recv_cap.saturating_sub(buffered);
        let global_rem = budget.remaining_bytes();
        conn_avail.min(global_rem).min(u32::MAX as usize) as u32
    }
}

fn poll_utp_read(
    inner: &Arc<Mutex<UtpInner>>,
    budget: &UtpBufferBudget,
    cx: &mut Context<'_>,
    buf: &mut ReadBuf<'_>,
) -> Poll<std::io::Result<()>> {
    let Ok(mut g) = inner.lock() else {
        return Poll::Ready(Err(std::io::Error::other("uTP lock poisoned")));
    };
    if !g.recv_buf.is_empty() {
        let take = g.recv_buf.len().min(buf.remaining());
        if take > 0 {
            // Zero-allocation copy directly from VecDeque slices into ReadBuf.
            let (s1, s2) = g.recv_buf.as_slices();
            let first = take.min(s1.len());
            buf.put_slice(&s1[..first]);
            if first < take {
                buf.put_slice(&s2[..(take - first)]);
            }
            g.recv_buf.drain(..take);
            g.release_budget(budget, take);
        }
        return Poll::Ready(Ok(()));
    }
    if g.fin_received || g.closed {
        return Poll::Ready(Ok(()));
    }
    g.read_waker = Some(cx.waker().clone());
    Poll::Pending
}

fn poll_utp_write(
    inner: &Arc<Mutex<UtpInner>>,
    budget: &UtpBufferBudget,
    tx_wake: &Notify,
    active_conns: &AtomicUsize,
    cx: &mut Context<'_>,
    buf: &[u8],
) -> Poll<std::io::Result<usize>> {
    if buf.is_empty() {
        return Poll::Ready(Ok(0));
    }
    let Ok(mut g) = inner.lock() else {
        return Poll::Ready(Err(std::io::Error::other("uTP lock poisoned")));
    };
    if g.closed || g.fin_sent {
        return Poll::Ready(Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "uTP stream closed",
        )));
    }
    let max_win = budget.dynamic_conn_window(active_conns.load(Ordering::Relaxed).max(1));
    let queued = g.send_pending.len().saturating_add(g.unacked_bytes);
    if queued >= max_win {
        g.write_waker = Some(cx.waker().clone());
        return Poll::Pending;
    }
    let room = max_win - queued;
    let take = buf.len().min(room);
    if !budget.try_reserve(take) {
        g.write_waker = Some(cx.waker().clone());
        return Poll::Pending;
    }
    g.reserved_budget_bytes = g.reserved_budget_bytes.saturating_add(take);
    g.send_pending.extend(&buf[..take]);
    drop(g);
    tx_wake.notify_one();
    Poll::Ready(Ok(take))
}

fn poll_utp_flush(
    inner: &Arc<Mutex<UtpInner>>,
    tx_wake: &Notify,
    cx: &mut Context<'_>,
) -> Poll<std::io::Result<()>> {
    if let Ok(mut g) = inner.lock() {
        if !g.send_pending.is_empty() && !g.closed {
            g.write_waker = Some(cx.waker().clone());
            drop(g);
            tx_wake.notify_one();
            return Poll::Pending;
        }
    }
    tx_wake.notify_one();
    Poll::Ready(Ok(()))
}

fn poll_utp_shutdown(inner: &Arc<Mutex<UtpInner>>, tx_wake: &Notify) -> Poll<std::io::Result<()>> {
    if let Ok(mut g) = inner.lock() {
        g.fin_sent = true;
    }
    tx_wake.notify_one();
    Poll::Ready(Ok(()))
}

/// Owned read half of a `UtpStream` (zero `BiLock`).
pub struct UtpReadHalf {
    inner: Arc<Mutex<UtpInner>>,
    budget: Arc<UtpBufferBudget>,
    peer_addr: SocketAddr,
}

impl UtpReadHalf {
    pub fn peer_addr(&self) -> SocketAddr {
        self.peer_addr
    }
}

impl Drop for UtpReadHalf {
    fn drop(&mut self) {
        if let Ok(mut g) = self.inner.lock() {
            let rx_bytes = g.recv_buf.len().saturating_add(g.reorder_bytes);
            let rel = rx_bytes.min(g.reserved_budget_bytes);
            g.reserved_budget_bytes = g.reserved_budget_bytes.saturating_sub(rel);
            g.recv_buf.clear();
            g.recv_reorder.clear();
            g.reorder_bytes = 0;
            if rel > 0 {
                self.budget.release(rel);
            }
        }
    }
}

impl AsyncRead for UtpReadHalf {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        poll_utp_read(&self.inner, &self.budget, cx, buf)
    }
}

/// Owned write half of a `UtpStream` (zero `BiLock`).
pub struct UtpWriteHalf {
    inner: Arc<Mutex<UtpInner>>,
    budget: Arc<UtpBufferBudget>,
    tx_wake: Arc<Notify>,
    active_conns: Arc<AtomicUsize>,
    peer_addr: SocketAddr,
}

impl UtpWriteHalf {
    pub fn peer_addr(&self) -> SocketAddr {
        self.peer_addr
    }
}

impl Drop for UtpWriteHalf {
    fn drop(&mut self) {
        if let Ok(mut g) = self.inner.lock() {
            if !g.fin_sent && !g.closed {
                g.fin_sent = true;
            }
        }
        self.tx_wake.notify_one();
    }
}

impl AsyncWrite for UtpWriteHalf {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        poll_utp_write(
            &self.inner,
            &self.budget,
            &self.tx_wake,
            &self.active_conns,
            cx,
            buf,
        )
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        poll_utp_flush(&self.inner, &self.tx_wake, cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        poll_utp_shutdown(&self.inner, &self.tx_wake)
    }
}

pub struct UtpStream {
    inner: Arc<Mutex<UtpInner>>,
    budget: Arc<UtpBufferBudget>,
    tx_wake: Arc<Notify>,
    active_conns: Arc<AtomicUsize>,
    peer_addr: SocketAddr,
    was_split: bool,
}

impl UtpStream {
    pub fn peer_addr(&self) -> SocketAddr {
        self.peer_addr
    }

    /// Split into owned `UtpReadHalf` and `UtpWriteHalf` without `BiLock`.
    pub fn into_split(mut self) -> (UtpReadHalf, UtpWriteHalf) {
        self.was_split = true;
        let r = UtpReadHalf {
            inner: Arc::clone(&self.inner),
            budget: Arc::clone(&self.budget),
            peer_addr: self.peer_addr,
        };
        let w = UtpWriteHalf {
            inner: Arc::clone(&self.inner),
            budget: Arc::clone(&self.budget),
            tx_wake: Arc::clone(&self.tx_wake),
            active_conns: Arc::clone(&self.active_conns),
            peer_addr: self.peer_addr,
        };
        (r, w)
    }
}

impl SplitStream for UtpStream {
    type ReadHalf = UtpReadHalf;
    type WriteHalf = UtpWriteHalf;

    fn split_stream(self) -> (Self::ReadHalf, Self::WriteHalf) {
        self.into_split()
    }
}

impl Drop for UtpStream {
    fn drop(&mut self) {
        if self.was_split {
            return;
        }
        if let Ok(mut g) = self.inner.lock() {
            if !g.fin_sent && !g.closed {
                g.fin_sent = true;
            }
            let rx_bytes = g.recv_buf.len().saturating_add(g.reorder_bytes);
            let rel = rx_bytes.min(g.reserved_budget_bytes);
            g.reserved_budget_bytes = g.reserved_budget_bytes.saturating_sub(rel);
            g.recv_buf.clear();
            g.recv_reorder.clear();
            g.reorder_bytes = 0;
            if rel > 0 {
                self.budget.release(rel);
            }
        }
        self.tx_wake.notify_one();
    }
}

impl AsyncRead for UtpStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        poll_utp_read(&self.inner, &self.budget, cx, buf)
    }
}

impl AsyncWrite for UtpStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        poll_utp_write(
            &self.inner,
            &self.budget,
            &self.tx_wake,
            &self.active_conns,
            cx,
            buf,
        )
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        poll_utp_flush(&self.inner, &self.tx_wake, cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        poll_utp_shutdown(&self.inner, &self.tx_wake)
    }
}

#[derive(Clone)]
pub struct UtpMux {
    sock: Arc<UdpSocket>,
    budget: Arc<UtpBufferBudget>,
    conns: Arc<Mutex<HashMap<UtpConnKey, UtpConnHandle>>>,
    active_conns: Arc<AtomicUsize>,
    epoch: Instant,
    tx_wake: Arc<Notify>,
    max_conns: usize,
    dht_crosstalk_blocked: Arc<AtomicU64>,
    running: Arc<AtomicBool>,
    tick_iterations: Arc<AtomicU64>,
}

impl UtpMux {
    pub async fn bind(
        addr: SocketAddr,
        max_conns: usize,
        cancel: CancellationToken,
    ) -> Result<(Self, mpsc::Receiver<UtpStream>, SocketAddr)> {
        Self::bind_with_interface(addr, max_conns, None, cancel).await
    }

    pub async fn bind_with_interface(
        addr: SocketAddr,
        max_conns: usize,
        bind_interface: Option<&str>,
        cancel: CancellationToken,
    ) -> Result<(Self, mpsc::Receiver<UtpStream>, SocketAddr)> {
        let sock = Arc::new(crate::net_guard::bind_udp_socket_async(addr, bind_interface).await?);
        let local = sock.local_addr()?;
        let (accept_tx, accept_rx) = mpsc::channel(64);
        let mux = Self {
            sock,
            budget: Arc::new(UtpBufferBudget::default()),
            conns: Arc::new(Mutex::new(HashMap::new())),
            active_conns: Arc::new(AtomicUsize::new(0)),
            epoch: Instant::now(),
            tx_wake: Arc::new(Notify::new()),
            max_conns: max_conns.max(8),
            dht_crosstalk_blocked: Arc::new(AtomicU64::new(0)),
            running: Arc::new(AtomicBool::new(true)),
            tick_iterations: Arc::new(AtomicU64::new(0)),
        };

        let rx_mux = mux.clone();
        let rx_cancel = cancel.clone();
        tokio::spawn(async move {
            rx_mux.recv_loop(accept_tx, rx_cancel).await;
        });

        let tx_mux = mux.clone();
        tokio::spawn(async move {
            tx_mux.tick_loop(cancel).await;
        });

        Ok((mux, accept_rx, local))
    }

    pub fn dht_crosstalk_blocked_count(&self) -> u64 {
        self.dht_crosstalk_blocked.load(Ordering::Relaxed)
    }

    pub fn buffer_used_bytes(&self) -> usize {
        self.budget.used_bytes()
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    fn now_us(&self) -> u32 {
        (self.epoch.elapsed().as_micros() & 0xFFFF_FFFF) as u32
    }

    fn active_conn_count(&self) -> usize {
        self.active_conns.load(Ordering::Relaxed).max(1)
    }

    fn remove_conn_and_release(&self, key: &UtpConnKey) {
        if let Ok(mut g) = self.conns.lock() {
            if let Some(removed) = g.remove(key) {
                self.active_conns.store(g.len(), Ordering::Release);
                if let Ok(mut cg) = removed.lock() {
                    cg.release_all_budget(&self.budget);
                }
            }
        }
    }

    pub async fn connect(&self, peer_addr: SocketAddr, timeout: Duration) -> Result<UtpStream> {
        let seq_nr: u16 = 1;
        let connect_notify = Arc::new(Notify::new());
        let now = Instant::now();

        let (recv_id, inner) = {
            let mut guard = self
                .conns
                .lock()
                .map_err(|_| MonarrError::Internal("uTP conns poisoned".into()))?;
            if guard.len() >= self.max_conns {
                return Err(MonarrError::Network("uTP connection cap reached".into()));
            }
            // Collision check on (peer_addr, recv_id) so existing connections are never overwritten.
            let mut chosen_recv_id = None;
            for _ in 0..32 {
                let candidate: u16 = rand::rng().random_range(1..=u16::MAX - 1);
                if !guard.contains_key(&(peer_addr, candidate)) {
                    chosen_recv_id = Some(candidate);
                    break;
                }
            }
            let Some(recv_id) = chosen_recv_id else {
                return Err(MonarrError::Network(
                    "uTP failed to allocate unique recv_id".into(),
                ));
            };
            let send_id = recv_id.wrapping_add(1);
            let inner = Arc::new(Mutex::new(UtpInner {
                peer_addr,
                send_id,
                recv_id,
                connected: false,
                handshake_confirmed: false,
                fin_sent: false,
                fin_enqueued: false,
                fin_tx_seq: None,
                fin_tx_acked: false,
                fin_seq: None,
                fin_received: false,
                closed: false,
                seq_nr: seq_nr.wrapping_add(1),
                ack_nr: 0,
                last_remote_ts_us: 0,
                remote_wnd: 64 * 1024,
                ledbat: LedbatController::new(),
                rtt: RttEstimator::new(),
                next_tx_at: now,
                send_pending: VecDeque::new(),
                unacked: BTreeMap::new(),
                unacked_bytes: 0,
                dup_acks: 0,
                last_ack_nr: seq_nr,
                highest_sacked_seq: None,
                sacked_seqs: BTreeSet::new(),
                fast_retransmitted_seq: None,
                recv_reorder: BTreeMap::new(),
                reorder_bytes: 0,
                recv_buf: VecDeque::new(),
                reserved_budget_bytes: 0,
                read_waker: None,
                write_waker: None,
                connect_notify: Some(Arc::clone(&connect_notify)),
                last_rx_at: now,
            }));
            guard.insert((peer_addr, recv_id), Arc::clone(&inner));
            self.active_conns.store(guard.len(), Ordering::Release);
            (recv_id, inner)
        };
        self.tx_wake.notify_one();

        let send_syn = || {
            let mut pkt = Vec::with_capacity(UTP_HEADER_LEN);
            UtpHeader {
                pkt_type: UtpPacketType::Syn,
                extension: 0,
                connection_id: recv_id,
                timestamp_us: self.now_us(),
                timestamp_diff_us: 0,
                wnd_size: self.budget.dynamic_conn_window(self.active_conn_count()) as u32,
                seq_nr,
                ack_nr: 0,
            }
            .encode(&mut pkt);
            pkt
        };

        // Send initial SYN and retry at 500ms and +1000ms (1.5s) within total `timeout`.
        let retry_waits = [
            Duration::from_millis(500),
            Duration::from_millis(1_000),
            timeout,
        ];
        let deadline = tokio::time::Instant::now() + timeout;
        let mut connected_signal = false;

        for (attempt, &step_wait) in retry_waits.iter().enumerate() {
            let pkt = send_syn();
            if let Err(e) = self.sock.send_to(&pkt, peer_addr).await {
                self.remove_conn_and_release(&(peer_addr, recv_id));
                return Err(e.into());
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let wait = if attempt + 1 == retry_waits.len() {
                remaining
            } else {
                step_wait.min(remaining)
            };
            if tokio::time::timeout(wait, connect_notify.notified())
                .await
                .is_ok()
            {
                connected_signal = true;
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }
        }

        if !connected_signal {
            self.remove_conn_and_release(&(peer_addr, recv_id));
            return Err(MonarrError::Network("uTP connect timeout".into()));
        }

        let connected = inner
            .lock()
            .map(|g| g.connected && !g.closed)
            .unwrap_or(false);
        if !connected {
            self.remove_conn_and_release(&(peer_addr, recv_id));
            return Err(MonarrError::Network("uTP connection reset".into()));
        }

        Ok(UtpStream {
            inner,
            budget: Arc::clone(&self.budget),
            tx_wake: Arc::clone(&self.tx_wake),
            active_conns: Arc::clone(&self.active_conns),
            peer_addr,
            was_split: false,
        })
    }

    async fn recv_loop(&self, accept_tx: mpsc::Sender<UtpStream>, cancel: CancellationToken) {
        let mut buf = vec![0u8; 4096];
        loop {
            let res = tokio::select! {
                _ = cancel.cancelled() => break,
                r = self.sock.recv_from(&mut buf) => r,
            };
            let Ok((len, peer_addr)) = res else {
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            };
            let raw = &buf[..len];
            // Enforce strict isolation: KRPC DHT bencode dictionaries start with `d` (0x64, ver=4 != 1)
            // and are dropped immediately without touching DHT state.
            if raw.first() == Some(&b'd') {
                self.dht_crosstalk_blocked.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            let Ok((hdr, sack, payload)) = UtpHeader::decode(raw) else {
                continue;
            };

            if hdr.pkt_type == UtpPacketType::Syn {
                let recv_id = hdr.connection_id.wrapping_add(1);
                let send_id = hdr.connection_id;
                let existing = self
                    .conns
                    .lock()
                    .ok()
                    .and_then(|g| g.get(&(peer_addr, recv_id)).cloned());

                if let Some(existing_inner) = existing {
                    // Duplicate inbound SYN: re-send State SYN-ACK so lost SYN-ACK recovers cleanly.
                    let now_us = self.now_us();
                    let active = self.active_conn_count();
                    let resend_hdr = existing_inner.lock().ok().and_then(|mut g| {
                        if g.closed {
                            return None;
                        }
                        g.last_rx_at = Instant::now();
                        g.last_remote_ts_us = hdr.timestamp_us;
                        Some(UtpHeader {
                            pkt_type: UtpPacketType::State,
                            extension: 0,
                            connection_id: g.send_id,
                            timestamp_us: now_us,
                            timestamp_diff_us: compute_timestamp_diff_us(now_us, hdr.timestamp_us),
                            wnd_size: g.advertised_wnd_size(&self.budget, active),
                            seq_nr: g.seq_nr.wrapping_sub(1),
                            ack_nr: g.ack_nr,
                        })
                    });
                    if let Some(ack_h) = resend_hdr {
                        let mut ack = Vec::with_capacity(UTP_HEADER_LEN);
                        ack_h.encode(&mut ack);
                        let _ = self.sock.send_to(&ack, peer_addr).await;
                    }
                    continue;
                }

                // Enforce global cap AND per-IP unestablished SYN cap against SYN floods.
                let can_accept = self
                    .conns
                    .lock()
                    .map(|g| {
                        if g.len() >= self.max_conns {
                            return false;
                        }
                        let per_ip_unest = g
                            .iter()
                            .filter(|((addr, _), h)| {
                                addr.ip() == peer_addr.ip()
                                    && h.lock().is_ok_and(|c| !c.handshake_confirmed)
                            })
                            .count();
                        per_ip_unest < MAX_UNESTABLISHED_PER_IP
                    })
                    .unwrap_or(false);
                if !can_accept {
                    continue;
                }

                let seq_nr: u16 = rand::rng().random_range(1000..=30000);
                let now = Instant::now();
                let now_us = self.now_us();
                let diff_us = compute_timestamp_diff_us(now_us, hdr.timestamp_us);
                let inner = Arc::new(Mutex::new(UtpInner {
                    peer_addr,
                    send_id,
                    recv_id,
                    connected: true,
                    handshake_confirmed: false,
                    fin_sent: false,
                    fin_enqueued: false,
                    fin_tx_seq: None,
                    fin_tx_acked: false,
                    fin_seq: None,
                    fin_received: false,
                    closed: false,
                    seq_nr: seq_nr.wrapping_add(1),
                    ack_nr: hdr.seq_nr,
                    last_remote_ts_us: hdr.timestamp_us,
                    remote_wnd: hdr.wnd_size as usize,
                    ledbat: LedbatController::new(),
                    rtt: RttEstimator::new(),
                    next_tx_at: now,
                    send_pending: VecDeque::new(),
                    unacked: BTreeMap::new(),
                    unacked_bytes: 0,
                    dup_acks: 0,
                    last_ack_nr: seq_nr,
                    highest_sacked_seq: None,
                    sacked_seqs: BTreeSet::new(),
                    fast_retransmitted_seq: None,
                    recv_reorder: BTreeMap::new(),
                    reorder_bytes: 0,
                    recv_buf: VecDeque::new(),
                    reserved_budget_bytes: 0,
                    read_waker: None,
                    write_waker: None,
                    connect_notify: None,
                    last_rx_at: now,
                }));
                let active_after = if let Ok(mut g) = self.conns.lock() {
                    g.insert((peer_addr, recv_id), Arc::clone(&inner));
                    let len = g.len();
                    self.active_conns.store(len, Ordering::Release);
                    len
                } else {
                    1
                };
                self.tx_wake.notify_one();

                let mut ack = Vec::with_capacity(UTP_HEADER_LEN);
                UtpHeader {
                    pkt_type: UtpPacketType::State,
                    extension: 0,
                    connection_id: send_id,
                    timestamp_us: now_us,
                    timestamp_diff_us: diff_us,
                    wnd_size: self.budget.dynamic_conn_window(active_after.max(1)) as u32,
                    seq_nr,
                    ack_nr: hdr.seq_nr,
                }
                .encode(&mut ack);
                let _ = self.sock.send_to(&ack, peer_addr).await;

                let stream = UtpStream {
                    inner,
                    budget: Arc::clone(&self.budget),
                    tx_wake: Arc::clone(&self.tx_wake),
                    active_conns: Arc::clone(&self.active_conns),
                    peer_addr,
                    was_split: false,
                };
                let _ = accept_tx.try_send(stream);
                continue;
            }

            let conn_opt = self
                .conns
                .lock()
                .ok()
                .and_then(|g| g.get(&(peer_addr, hdr.connection_id)).cloned());
            let Some(inner) = conn_opt else {
                continue;
            };
            self.process_packet(&inner, &hdr, sack.as_deref(), payload)
                .await;
        }
        self.running.store(false, Ordering::Relaxed);
    }

    async fn process_packet(
        &self,
        inner: &Arc<Mutex<UtpInner>>,
        hdr: &UtpHeader,
        sack: Option<&[u8]>,
        payload: &[u8],
    ) {
        let now = Instant::now();
        let now_us = self.now_us();
        let now_secs = self.epoch.elapsed().as_secs();
        let active_conns = self.active_conn_count();
        let mut send_ack = false;
        let mut ack_out: Option<(SocketAddr, UtpHeader, Option<Vec<u8>>)> = None;
        let mut fast_retransmit: Option<(SocketAddr, Vec<u8>)> = None;
        let mut reset_remove_key: Option<UtpConnKey> = None;

        {
            let Ok(mut g) = inner.lock() else {
                return;
            };
            g.last_rx_at = now;
            g.last_remote_ts_us = hdr.timestamp_us;
            g.remote_wnd = hdr.wnd_size as usize;

            if hdr.pkt_type == UtpPacketType::Reset {
                g.closed = true;
                g.release_all_budget(&self.budget);
                reset_remove_key = Some((g.peer_addr, g.recv_id));
                if let Some(n) = g.connect_notify.take() {
                    n.notify_one();
                }
                if let Some(w) = g.read_waker.take() {
                    w.wake();
                }
                if let Some(w) = g.write_waker.take() {
                    w.wake();
                }
                // Drop lock before removing from `self.conns`.
            } else {
                if !g.connected && hdr.pkt_type == UtpPacketType::State {
                    g.connected = true;
                    g.handshake_confirmed = true;
                    g.ack_nr = hdr.seq_nr;
                    g.last_ack_nr = hdr.ack_nr;
                    if let Some(n) = g.connect_notify.take() {
                        n.notify_one();
                    }
                } else if g.connected && !g.handshake_confirmed {
                    g.handshake_confirmed = true;
                }

                // Process cumulative ACK
                let mut acked_bytes = 0usize;
                let mut cumulative_acked_pkts = 0usize;
                let acked_seqs: Vec<u16> = g
                    .unacked
                    .keys()
                    .copied()
                    .filter(|&s| seq_le(s, hdr.ack_nr))
                    .collect();
                for s in acked_seqs {
                    if let Some(pkt) = g.unacked.remove(&s) {
                        cumulative_acked_pkts += 1;
                        if pkt.retransmits == 0 {
                            g.rtt
                                .record_sample(now.saturating_duration_since(pkt.sent_at));
                        }
                        acked_bytes = acked_bytes.saturating_add(pkt.data.len());
                        g.unacked_bytes = g.unacked_bytes.saturating_sub(pkt.data.len());
                        g.release_budget(&self.budget, pkt.data.len());
                    }
                }
                if g.fin_tx_seq.is_some_and(|fs| seq_le(fs, hdr.ack_nr)) {
                    g.fin_tx_acked = true;
                    if g.fin_received {
                        g.closed = true;
                    }
                    if let Some(w) = g.write_waker.take() {
                        w.wake();
                    }
                }

                let cumulative_advanced =
                    cumulative_acked_pkts > 0 || seq_gt(hdr.ack_nr, g.last_ack_nr);
                if cumulative_advanced {
                    g.last_ack_nr = hdr.ack_nr;
                    g.dup_acks = 0;
                    g.fast_retransmitted_seq = None;
                    g.sacked_seqs.retain(|&s| seq_gt(s, hdr.ack_nr));
                    if g.highest_sacked_seq
                        .is_some_and(|hs| seq_le(hs, hdr.ack_nr))
                    {
                        g.highest_sacked_seq = None;
                    }
                }

                // Process BEP-29 SACK bitmask
                if let Some(sack_bytes) = sack {
                    for (byte_i, &b) in sack_bytes.iter().take(32).enumerate() {
                        if b == 0 {
                            continue;
                        }
                        for bit_i in 0..8 {
                            if (b & (1 << bit_i)) != 0 {
                                let s = hdr.ack_nr.wrapping_add(2 + (byte_i * 8 + bit_i) as u16);
                                if g.sacked_seqs.len() < 256 {
                                    g.sacked_seqs.insert(s);
                                }
                                if g.highest_sacked_seq.is_none_or(|hs| seq_gt(s, hs)) {
                                    g.highest_sacked_seq = Some(s);
                                }
                                if let Some(pkt) = g.unacked.remove(&s) {
                                    if pkt.retransmits == 0 {
                                        g.rtt.record_sample(
                                            now.saturating_duration_since(pkt.sent_at),
                                        );
                                    }
                                    acked_bytes = acked_bytes.saturating_add(pkt.data.len());
                                    g.unacked_bytes =
                                        g.unacked_bytes.saturating_sub(pkt.data.len());
                                    g.release_budget(&self.budget, pkt.data.len());
                                }
                            }
                        }
                    }
                }

                if acked_bytes > 0 {
                    let max_w = self.budget.dynamic_conn_window(active_conns);
                    g.ledbat
                        .on_ack(now_secs, acked_bytes, hdr.timestamp_diff_us, max_w);
                    if let Some(w) = g.write_waker.take() {
                        w.wake();
                    }
                }

                // SACK-aware fast retransmit (RFC 6675 / BEP-29):
                // Trigger fast retransmit of `ack_nr + 1` whenever >= 3 packets are SACKed past it
                // OR 3 dup-ACKs arrive with unchanged `ack_nr`, EVEN IF `acked_bytes > 0` from SACK.
                if !g.unacked.is_empty() && !cumulative_advanced {
                    if hdr.pkt_type == UtpPacketType::State && hdr.ack_nr == g.last_ack_nr {
                        g.dup_acks = g.dup_acks.saturating_add(1);
                    }
                    let missing_seq = hdr.ack_nr.wrapping_add(1);
                    let sacked_past_hole = g
                        .sacked_seqs
                        .iter()
                        .filter(|&&s| seq_gt(s, missing_seq))
                        .count();
                    if (sacked_past_hole >= 3 || g.dup_acks >= 3)
                        && g.fast_retransmitted_seq != Some(missing_seq)
                        && g.unacked.contains_key(&missing_seq)
                    {
                        g.ledbat.on_loss(now);
                        g.fast_retransmitted_seq = Some(missing_seq);
                        let peer_addr = g.peer_addr;
                        let send_id = g.send_id;
                        let ack_nr = g.ack_nr;
                        let last_remote_ts = g.last_remote_ts_us;
                        let wnd = g.advertised_wnd_size(&self.budget, active_conns);
                        if let Some(pkt) = g.unacked.get_mut(&missing_seq) {
                            pkt.sent_at = now;
                            pkt.retransmits = pkt.retransmits.saturating_add(1);
                            let mut raw_pkt = Vec::with_capacity(UTP_HEADER_LEN + pkt.data.len());
                            UtpHeader {
                                pkt_type: pkt.pkt_type,
                                extension: 0,
                                connection_id: send_id,
                                timestamp_us: now_us,
                                timestamp_diff_us: if last_remote_ts == 0 {
                                    0
                                } else {
                                    compute_timestamp_diff_us(now_us, last_remote_ts)
                                },
                                wnd_size: wnd,
                                seq_nr: missing_seq,
                                ack_nr,
                            }
                            .encode(&mut raw_pkt);
                            raw_pkt.extend_from_slice(&pkt.data);
                            fast_retransmit = Some((peer_addr, raw_pkt));
                        }
                    }
                }

                // Process incoming DATA / FIN
                let mut budget_exhausted = false;
                if matches!(hdr.pkt_type, UtpPacketType::Data | UtpPacketType::Fin) {
                    let expected = g.ack_nr.wrapping_add(1);
                    if hdr.pkt_type == UtpPacketType::Fin && seq_ge(hdr.seq_nr, expected) {
                        g.fin_seq = Some(hdr.seq_nr);
                    }
                    if hdr.seq_nr == expected {
                        if !payload.is_empty() {
                            if self.budget.try_reserve(payload.len()) {
                                g.reserved_budget_bytes =
                                    g.reserved_budget_bytes.saturating_add(payload.len());
                                g.recv_buf.extend(payload);
                                g.ack_nr = hdr.seq_nr;
                            } else {
                                // Never advance ack_nr when budget reservation fails: drop silently
                                // and advertise wnd_size = 0 so the peer retransmits once freed.
                                budget_exhausted = true;
                            }
                        } else {
                            g.ack_nr = hdr.seq_nr;
                        }
                        if !budget_exhausted {
                            loop {
                                let next_s = g.ack_nr.wrapping_add(1);
                                if let Some(chunk) = g.recv_reorder.remove(&next_s) {
                                    g.reorder_bytes = g.reorder_bytes.saturating_sub(chunk.len());
                                    g.recv_buf.extend(chunk);
                                    g.ack_nr = next_s;
                                } else {
                                    break;
                                }
                            }
                            if let Some(fs) = g.fin_seq {
                                if seq_le(fs, g.ack_nr) {
                                    g.fin_received = true;
                                } else if fs == g.ack_nr.wrapping_add(1)
                                    && !g.recv_reorder.contains_key(&fs)
                                {
                                    // Out-of-order empty FIN is now contiguous after all prior data.
                                    g.ack_nr = fs;
                                    g.fin_received = true;
                                }
                                if g.fin_received && g.fin_tx_acked {
                                    g.closed = true;
                                    if let Some(w) = g.write_waker.take() {
                                        w.wake();
                                    }
                                }
                            }
                            if let Some(w) = g.read_waker.take() {
                                w.wake();
                            }
                        }
                    } else if seq_gt(hdr.seq_nr, expected)
                        && !g.recv_reorder.contains_key(&hdr.seq_nr)
                        && !payload.is_empty()
                        && g.reorder_bytes.saturating_add(payload.len()) <= MAX_CONN_REORDER_BYTES
                        && g.recv_reorder.len() < 256
                    {
                        if self.budget.try_reserve(payload.len()) {
                            g.reserved_budget_bytes =
                                g.reserved_budget_bytes.saturating_add(payload.len());
                            g.reorder_bytes = g.reorder_bytes.saturating_add(payload.len());
                            g.recv_reorder.insert(hdr.seq_nr, payload.to_vec());
                        } else {
                            budget_exhausted = true;
                        }
                    }
                    send_ack = true;
                }

                if send_ack {
                    let advertised_wnd = if budget_exhausted {
                        0
                    } else {
                        g.advertised_wnd_size(&self.budget, active_conns)
                    };
                    let sack_mask = if !g.recv_reorder.is_empty() || g.fin_seq.is_some() {
                        build_sack_bitmask(g.ack_nr, &g.recv_reorder, g.fin_seq)
                    } else {
                        None
                    };
                    ack_out = Some((
                        g.peer_addr,
                        UtpHeader {
                            pkt_type: UtpPacketType::State,
                            extension: if sack_mask.is_some() { 1 } else { 0 },
                            connection_id: g.send_id,
                            timestamp_us: now_us,
                            timestamp_diff_us: compute_timestamp_diff_us(now_us, hdr.timestamp_us),
                            wnd_size: advertised_wnd,
                            seq_nr: g.seq_nr,
                            ack_nr: g.ack_nr,
                        },
                        sack_mask,
                    ));
                }
            }
        }

        if let Some(key) = reset_remove_key {
            self.remove_conn_and_release(&key);
            return;
        }
        if let Some((addr, raw_pkt)) = fast_retransmit {
            let _ = self.sock.send_to(&raw_pkt, addr).await;
        }
        if let Some((addr, h, sack_mask)) = ack_out {
            let extra = sack_mask.as_ref().map_or(0, |m| 2 + m.len());
            let mut out = Vec::with_capacity(UTP_HEADER_LEN + extra);
            h.encode_with_sack(sack_mask.as_deref(), &mut out);
            let _ = self.sock.send_to(&out, addr).await;
        }
        self.tx_wake.notify_one();
    }

    async fn tick_loop(&self, cancel: CancellationToken) {
        loop {
            // Park cleanly when 0 active connections exist (zero 40 Hz idle wakeups).
            if self.active_conns.load(Ordering::Acquire) == 0 {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = self.tx_wake.notified() => {}
                }
                if cancel.is_cancelled() {
                    break;
                }
            }

            self.tick_iterations.fetch_add(1, Ordering::Relaxed);
            let next_sleep = self.pump_outbound().await;
            if self.active_conns.load(Ordering::Acquire) == 0 {
                continue;
            }
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = self.tx_wake.notified() => {}
                _ = tokio::time::sleep(next_sleep) => {}
            }
        }
    }

    async fn pump_outbound(&self) -> Duration {
        let now = Instant::now();
        let now_us = self.now_us();
        let conns: Vec<(UtpConnKey, UtpConnHandle)> = self
            .conns
            .lock()
            .map(|g| g.iter().map(|(k, v)| (*k, Arc::clone(v))).collect())
            .unwrap_or_default();
        let active_conns = conns.len().max(1);

        let mut expired = Vec::new();
        let mut to_send: Vec<(SocketAddr, Vec<u8>)> = Vec::new();
        let mut next_wake = Duration::from_millis(25);

        for (key, inner) in conns {
            let Ok(mut g) = inner.lock() else {
                continue;
            };
            let idle = now.saturating_duration_since(g.last_rx_at);
            if ((!g.connected || !g.handshake_confirmed || g.closed)
                && idle > UNESTABLISHED_OR_CLOSED_EXPIRY)
                || (idle > Duration::from_secs(120) && g.closed)
            {
                expired.push(key);
                continue;
            }

            // Retransmit timed-out packets using Jacobson/Karels SRTT/RTTVAR RTO (min 100ms).
            let mut timed_out_seqs = Vec::new();
            for (&seq, pkt) in &g.unacked {
                let rto = g.rtt.rto_for_retransmit(pkt.retransmits);
                if now.saturating_duration_since(pkt.sent_at) >= rto {
                    timed_out_seqs.push(seq);
                }
            }
            if !timed_out_seqs.is_empty() {
                g.ledbat.on_loss(now);
            }
            for seq in timed_out_seqs {
                let peer_addr = g.peer_addr;
                let send_id = g.send_id;
                let ack_nr = g.ack_nr;
                let last_remote_ts = g.last_remote_ts_us;
                let advertised_wnd = g.advertised_wnd_size(&self.budget, active_conns);
                if let Some(pkt) = g.unacked.get_mut(&seq) {
                    if pkt.retransmits >= 6 {
                        g.closed = true;
                        expired.push(key);
                        break;
                    }
                    pkt.retransmits += 1;
                    pkt.sent_at = now;
                    let mut raw = Vec::with_capacity(UTP_HEADER_LEN + pkt.data.len());
                    UtpHeader {
                        pkt_type: pkt.pkt_type,
                        extension: 0,
                        connection_id: send_id,
                        timestamp_us: now_us,
                        timestamp_diff_us: if last_remote_ts == 0 {
                            0
                        } else {
                            compute_timestamp_diff_us(now_us, last_remote_ts)
                        },
                        wnd_size: advertised_wnd,
                        seq_nr: seq,
                        ack_nr,
                    }
                    .encode(&mut raw);
                    raw.extend_from_slice(&pkt.data);
                    to_send.push((peer_addr, raw));
                }
            }

            if !g.connected || g.closed {
                continue;
            }
            let max_conn_win = self.budget.dynamic_conn_window(active_conns);
            let effective_win = g
                .ledbat
                .cwnd
                .min(g.remote_wnd.max(UTP_MTU))
                .min(max_conn_win);

            // TX pacing across `RTT / (cwnd / MTU)` with small burst tolerance.
            let packets_per_rtt = (effective_win / UTP_MTU).max(1) as f64;
            let rtt_us = g.rtt.srtt_us().unwrap_or(20_000.0).max(1_000.0);
            let spacing_us = (rtt_us / packets_per_rtt) as u64;
            let burst_horizon = now + Duration::from_micros(spacing_us.saturating_mul(4));

            while !g.send_pending.is_empty() && g.unacked_bytes < effective_win {
                if spacing_us >= 250 && g.next_tx_at > burst_horizon {
                    let wait = g.next_tx_at.saturating_duration_since(now);
                    if wait < next_wake {
                        next_wake = wait.max(Duration::from_millis(1));
                    }
                    break;
                }
                let chunk_len = g.send_pending.len().min(UTP_MTU);
                let mut payload = Vec::with_capacity(chunk_len);
                let (s1, s2) = g.send_pending.as_slices();
                let first = chunk_len.min(s1.len());
                payload.extend_from_slice(&s1[..first]);
                if first < chunk_len {
                    payload.extend_from_slice(&s2[..(chunk_len - first)]);
                }
                g.send_pending.drain(..chunk_len);

                let seq = g.seq_nr;
                g.seq_nr = g.seq_nr.wrapping_add(1);
                let mut raw = Vec::with_capacity(UTP_HEADER_LEN + payload.len());
                UtpHeader {
                    pkt_type: UtpPacketType::Data,
                    extension: 0,
                    connection_id: g.send_id,
                    timestamp_us: now_us,
                    timestamp_diff_us: if g.last_remote_ts_us == 0 {
                        0
                    } else {
                        compute_timestamp_diff_us(now_us, g.last_remote_ts_us)
                    },
                    wnd_size: g.advertised_wnd_size(&self.budget, active_conns),
                    seq_nr: seq,
                    ack_nr: g.ack_nr,
                }
                .encode(&mut raw);
                raw.extend_from_slice(&payload);
                g.unacked_bytes = g.unacked_bytes.saturating_add(payload.len());
                g.unacked.insert(
                    seq,
                    InFlightPacket {
                        pkt_type: UtpPacketType::Data,
                        data: payload,
                        sent_at: now,
                        retransmits: 0,
                    },
                );
                g.next_tx_at = g.next_tx_at.max(now) + Duration::from_micros(spacing_us);
                to_send.push((g.peer_addr, raw));
            }

            // Reliable FIN: enqueue TX Fin in `unacked` ONLY after `send_pending` and `unacked` are empty.
            if g.fin_sent
                && !g.fin_enqueued
                && g.send_pending.is_empty()
                && g.unacked.is_empty()
                && !g.closed
            {
                let seq = g.seq_nr;
                g.seq_nr = g.seq_nr.wrapping_add(1);
                g.fin_enqueued = true;
                g.fin_tx_seq = Some(seq);
                let mut raw = Vec::with_capacity(UTP_HEADER_LEN);
                UtpHeader {
                    pkt_type: UtpPacketType::Fin,
                    extension: 0,
                    connection_id: g.send_id,
                    timestamp_us: now_us,
                    timestamp_diff_us: if g.last_remote_ts_us == 0 {
                        0
                    } else {
                        compute_timestamp_diff_us(now_us, g.last_remote_ts_us)
                    },
                    wnd_size: g.advertised_wnd_size(&self.budget, active_conns),
                    seq_nr: seq,
                    ack_nr: g.ack_nr,
                }
                .encode(&mut raw);
                g.unacked.insert(
                    seq,
                    InFlightPacket {
                        pkt_type: UtpPacketType::Fin,
                        data: Vec::new(),
                        sent_at: now,
                        retransmits: 0,
                    },
                );
                to_send.push((g.peer_addr, raw));
            }

            if g.send_pending.len() + g.unacked_bytes < effective_win {
                if let Some(w) = g.write_waker.take() {
                    w.wake();
                }
            }
        }

        if !expired.is_empty() {
            if let Ok(mut g) = self.conns.lock() {
                for key in expired {
                    if let Some(removed) = g.remove(&key) {
                        if let Ok(mut cg) = removed.lock() {
                            cg.release_all_budget(&self.budget);
                        }
                    }
                }
                self.active_conns.store(g.len(), Ordering::Release);
            }
        }
        for (addr, raw) in to_send {
            let _ = self.sock.send_to(&raw, addr).await;
        }
        next_wake
    }
}

fn seq_le(a: u16, b: u16) -> bool {
    a == b || b.wrapping_sub(a) < 0x8000
}

fn seq_ge(a: u16, b: u16) -> bool {
    a == b || a.wrapping_sub(b) < 0x8000
}

fn seq_gt(a: u16, b: u16) -> bool {
    a != b && a.wrapping_sub(b) < 0x8000
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn make_test_inner(peer_addr: SocketAddr, seq_nr: u16, ack_nr: u16) -> UtpInner {
        let now = Instant::now();
        UtpInner {
            peer_addr,
            send_id: 42,
            recv_id: 43,
            connected: true,
            handshake_confirmed: true,
            fin_sent: false,
            fin_enqueued: false,
            fin_tx_seq: None,
            fin_tx_acked: false,
            fin_seq: None,
            fin_received: false,
            closed: false,
            seq_nr,
            ack_nr,
            last_remote_ts_us: 0,
            remote_wnd: 512 * 1024,
            ledbat: LedbatController::new(),
            rtt: RttEstimator::new(),
            next_tx_at: now,
            send_pending: VecDeque::new(),
            unacked: BTreeMap::new(),
            unacked_bytes: 0,
            dup_acks: 0,
            last_ack_nr: seq_nr.wrapping_sub(1),
            highest_sacked_seq: None,
            sacked_seqs: BTreeSet::new(),
            fast_retransmitted_seq: None,
            recv_reorder: BTreeMap::new(),
            reorder_bytes: 0,
            recv_buf: VecDeque::new(),
            reserved_budget_bytes: 0,
            read_waker: None,
            write_waker: None,
            connect_notify: None,
            last_rx_at: now,
        }
    }

    #[test]
    fn ledbat_scales_window_up_below_target_and_backs_off_on_loss() {
        let mut lb = LedbatController::new();
        let initial = lb.cwnd;
        lb.on_ack(1, 2400, 10_000, 64 * 1024);
        assert!(lb.cwnd > initial);

        let peak = lb.cwnd;
        lb.on_loss(Instant::now());
        assert_eq!(lb.cwnd, (peak / 2).max(MIN_WINDOW_SIZE));
    }

    #[test]
    fn utp_budget_clamps_window_under_pressure_and_scales_dynamically() {
        let budget = UtpBufferBudget::new(100 * 1024);
        assert_eq!(budget.current_conn_window(), 64 * 1024);
        assert!(budget.try_reserve(65 * 1024));
        assert_eq!(budget.current_conn_window(), 32 * 1024);
        assert!(budget.try_reserve(25 * 1024));
        assert_eq!(budget.current_conn_window(), 16 * 1024);
        assert!(!budget.try_reserve(20 * 1024));
        budget.release(90 * 1024);
        assert_eq!(budget.current_conn_window(), 64 * 1024);

        let big = UtpBufferBudget::default(); // 8 MiB
        assert_eq!(big.dynamic_conn_window(1), 2 * 1024 * 1024);
        assert_eq!(big.dynamic_conn_window(16), 512 * 1024);
        assert_eq!(big.dynamic_conn_window(256), 64 * 1024);
    }

    #[test]
    fn rtt_estimator_jacobson_karels_bounds_min_100ms() {
        let mut rtt = RttEstimator::new();
        assert_eq!(rtt.rto_ms(), 500);
        // Very low 5ms RTT -> RTO must clamp to >= 100ms.
        rtt.record_sample(Duration::from_millis(5));
        assert_eq!(rtt.rto_ms(), 100);
        // 80ms RTT with jitter -> RTO adapts above 100ms.
        rtt.record_sample(Duration::from_millis(120));
        assert!(rtt.rto_ms() > 100 && rtt.rto_ms() < 500);
    }

    #[tokio::test]
    async fn utp_loopback_stream_transfers_data_and_blocks_dht_krpc() {
        let cancel = CancellationToken::new();
        let (srv_mux, mut accept_rx, srv_addr) =
            UtpMux::bind("127.0.0.1:0".parse().unwrap(), 64, cancel.clone())
                .await
                .unwrap();
        let (cli_mux, _, _) = UtpMux::bind("127.0.0.1:0".parse().unwrap(), 64, cancel.clone())
            .await
            .unwrap();

        // Inject a fake DHT KRPC packet onto the uTP socket; must be dropped cleanly.
        let probe_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        probe_sock
            .send_to(
                b"d1:ad2:id20:01234567890123456789e1:q4:ping1:t2:aa1:y1:qe",
                srv_addr,
            )
            .await
            .unwrap();

        let payload: Vec<u8> = (0..18_500).map(|i| (i % 251) as u8).collect();
        let payload_srv = payload.clone();

        let srv_task = tokio::spawn(async move {
            let mut stream = accept_rx.recv().await.unwrap();
            let mut rx = vec![0u8; payload_srv.len()];
            stream.read_exact(&mut rx).await.unwrap();
            assert_eq!(rx, payload_srv);
            stream.write_all(b"utp-ok").await.unwrap();
            stream.flush().await.unwrap();
        });

        let mut cli = cli_mux
            .connect(srv_addr, Duration::from_secs(2))
            .await
            .unwrap();
        cli.write_all(&payload).await.unwrap();
        cli.flush().await.unwrap();
        let mut ack = [0u8; 6];
        cli.read_exact(&mut ack).await.unwrap();
        assert_eq!(&ack, b"utp-ok");
        srv_task.await.unwrap();

        assert!(srv_mux.dht_crosstalk_blocked_count() >= 1);
        cancel.cancel();
    }

    #[test]
    fn ledbat_handles_32bit_timestamp_diff_wraparound_without_cwnd_collapse() {
        let mut lb = LedbatController::new();
        let initial = lb.cwnd;

        // Clock offset straddling u32::MAX -> 0 boundary.
        lb.on_ack(1, 1200, 0xFFFF_FF00, 64 * 1024);
        assert_eq!(lb.base_delays.queuing_delay_us(0xFFFF_FF00), 0);
        let cwnd1 = lb.cwnd;
        assert!(cwnd1 > initial);

        // +512 us queuing delay wraps across 0.
        lb.on_ack(1, 1200, 0x0000_0100, 64 * 1024);
        let q2 = lb.base_delays.queuing_delay_us(0x0000_0100);
        assert_eq!(q2, 512, "wrapped queuing delay must be 512us, got {q2}");
        let cwnd2 = lb.cwnd;
        assert!(
            cwnd2 > cwnd1,
            "cwnd must grow under 512us queuing delay across u32 wrap, not collapse"
        );

        // -128 us lower delay than initial anchor lowers base_delay properly.
        lb.on_ack(1, 1200, 0xFFFF_FE80, 64 * 1024);
        assert_eq!(lb.base_delays.base_delay(), 0xFFFF_FE80);
        assert_eq!(lb.base_delays.queuing_delay_us(0xFFFF_FE80), 0);
        assert_eq!(lb.base_delays.queuing_delay_us(0x0000_0100), 640);
        assert!(
            lb.cwnd > cwnd2,
            "cwnd must continue growing on lower delay sample"
        );
    }

    #[tokio::test]
    async fn utp_budget_exhaustion_does_not_advance_ack_and_advertises_zero_window() {
        let cancel = CancellationToken::new();
        let (mux, _accept_rx, _mux_addr) =
            UtpMux::bind("127.0.0.1:0".parse().unwrap(), 16, cancel.clone())
                .await
                .unwrap();

        let peer_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = peer_sock.local_addr().unwrap();
        let inner = Arc::new(Mutex::new(make_test_inner(peer_addr, 10, 100)));

        // Exhaust 100% of the global UtpBufferBudget.
        let full_cap = mux.budget.cap_bytes();
        assert!(mux.budget.try_reserve(full_cap));
        assert_eq!(mux.budget.remaining_bytes(), 0);

        let pkt_hdr = UtpHeader {
            pkt_type: UtpPacketType::Data,
            extension: 0,
            connection_id: 43,
            timestamp_us: 123_456,
            timestamp_diff_us: 0,
            wnd_size: 64 * 1024,
            seq_nr: 101,
            ack_nr: 9,
        };
        let payload = b"critical-stream-bytes";
        mux.process_packet(&inner, &pkt_hdr, None, payload).await;

        {
            let g = inner.lock().unwrap();
            assert_eq!(
                g.ack_nr, 100,
                "ack_nr MUST NOT advance when UtpBufferBudget::try_reserve fails"
            );
            assert!(g.recv_buf.is_empty());
        }

        // Verify emitted ST_STATE ACK carries unchanged ack_nr=100 and wnd_size=0.
        let mut ack_buf = [0u8; 64];
        let (n, _) =
            tokio::time::timeout(Duration::from_secs(1), peer_sock.recv_from(&mut ack_buf))
                .await
                .unwrap()
                .unwrap();
        let (ack_hdr, _, _) = UtpHeader::decode(&ack_buf[..n]).unwrap();
        assert_eq!(ack_hdr.pkt_type, UtpPacketType::State);
        assert_eq!(ack_hdr.ack_nr, 100);
        assert_eq!(ack_hdr.wnd_size, 0);

        // Once global budget frees, retransmitting seq_nr=101 delivers byte-exact and opens window.
        mux.budget.release(full_cap);
        mux.process_packet(&inner, &pkt_hdr, None, payload).await;
        let expected_wnd = mux.budget.dynamic_conn_window(1) - payload.len();
        {
            let g = inner.lock().unwrap();
            assert_eq!(g.ack_nr, 101);
            let received: Vec<u8> = g.recv_buf.iter().copied().collect();
            assert_eq!(received, payload);
            assert_eq!(g.advertised_wnd_size(&mux.budget, 1) as usize, expected_wnd);
        }
        let (n2, _) =
            tokio::time::timeout(Duration::from_secs(1), peer_sock.recv_from(&mut ack_buf))
                .await
                .unwrap()
                .unwrap();
        let (ack_hdr2, _, _) = UtpHeader::decode(&ack_buf[..n2]).unwrap();
        assert_eq!(ack_hdr2.ack_nr, 101);
        assert_eq!(ack_hdr2.wnd_size as usize, expected_wnd);

        cancel.cancel();
    }

    #[tokio::test]
    async fn utp_sack_triggers_fast_retransmit_under_one_rtt_even_when_acked_bytes_gt_zero() {
        let cancel = CancellationToken::new();
        let (mux, _accept_rx, _mux_addr) =
            UtpMux::bind("127.0.0.1:0".parse().unwrap(), 16, cancel.clone())
                .await
                .unwrap();

        let peer_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = peer_sock.local_addr().unwrap();
        let inner = Arc::new(Mutex::new(make_test_inner(peer_addr, 7, 1)));

        // Populate unacked packets #2..=#6 (seq #2 will be "lost", #3..=#5 SACKed).
        {
            let mut g = inner.lock().unwrap();
            g.last_ack_nr = 1;
            let now = Instant::now();
            for seq in 2u16..=6 {
                let data = vec![seq as u8; 100];
                assert!(mux.budget.try_reserve(data.len()));
                g.reserved_budget_bytes += data.len();
                g.unacked_bytes += data.len();
                g.unacked.insert(
                    seq,
                    InFlightPacket {
                        pkt_type: UtpPacketType::Data,
                        data,
                        sent_at: now,
                        retransmits: 0,
                    },
                );
            }
        }

        let start = Instant::now();
        // Peer delivers SACK for #3, then #3+#4, then #3+#4+#5 (each has acked_bytes > 0!).
        for bitmask in [0b0000_0001u8, 0b0000_0011u8, 0b0000_0111u8] {
            let sack = [bitmask, 0, 0, 0];
            let hdr = UtpHeader {
                pkt_type: UtpPacketType::State,
                extension: 1,
                connection_id: 43,
                timestamp_us: 50_000,
                timestamp_diff_us: 10_000,
                wnd_size: 256 * 1024,
                seq_nr: 2,
                ack_nr: 1,
            };
            mux.process_packet(&inner, &hdr, Some(&sack), &[]).await;
        }

        // Fast retransmit of seq #2 must arrive immediately (< 50ms, well below 500ms RTO).
        let mut rx_buf = [0u8; 256];
        let (n, _) =
            tokio::time::timeout(Duration::from_millis(100), peer_sock.recv_from(&mut rx_buf))
                .await
                .expect("SACK fast retransmit must fire immediately")
                .unwrap();
        let elapsed = start.elapsed();
        let (re_hdr, _, re_payload) = UtpHeader::decode(&rx_buf[..n]).unwrap();
        assert_eq!(re_hdr.pkt_type, UtpPacketType::Data);
        assert_eq!(re_hdr.seq_nr, 2);
        assert_eq!(re_payload, &[2u8; 100]);
        assert!(
            elapsed < Duration::from_millis(100),
            "fast retransmit must beat RTO, took {elapsed:?}"
        );

        cancel.cancel();
    }

    #[tokio::test]
    async fn utp_emits_4byte_aligned_sack_and_handles_out_of_order_fin() {
        let cancel = CancellationToken::new();
        let (mux, _accept_rx, _mux_addr) =
            UtpMux::bind("127.0.0.1:0".parse().unwrap(), 16, cancel.clone())
                .await
                .unwrap();

        let peer_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = peer_sock.local_addr().unwrap();
        let inner = Arc::new(Mutex::new(make_test_inner(peer_addr, 10, 1)));

        // Deliver seq 3 (out of order; seq 2 missing) and empty FIN at seq 4 (out of order).
        let hdr3 = UtpHeader {
            pkt_type: UtpPacketType::Data,
            extension: 0,
            connection_id: 43,
            timestamp_us: 10_000,
            timestamp_diff_us: 0,
            wnd_size: 64 * 1024,
            seq_nr: 3,
            ack_nr: 9,
        };
        mux.process_packet(&inner, &hdr3, None, b"world").await;

        let mut buf = [0u8; 128];
        let (n, _) = tokio::time::timeout(Duration::from_secs(1), peer_sock.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let (ack1, sack1, _) = UtpHeader::decode(&buf[..n]).unwrap();
        assert_eq!(ack1.ack_nr, 1);
        let mask1 = sack1.expect("receiver must emit BEP-29 ext=1 SACK");
        assert_eq!(mask1.len() % 4, 0, "SACK bitmask must be 4-byte aligned");
        assert_eq!(mask1[0] & 0x01, 0x01, "bit 0 represents ack_nr+2 == seq 3");

        // Now deliver out-of-order empty FIN at seq 4.
        let hdr4_fin = UtpHeader {
            pkt_type: UtpPacketType::Fin,
            extension: 0,
            connection_id: 43,
            timestamp_us: 11_000,
            timestamp_diff_us: 0,
            wnd_size: 64 * 1024,
            seq_nr: 4,
            ack_nr: 9,
        };
        mux.process_packet(&inner, &hdr4_fin, None, &[]).await;
        let _ = tokio::time::timeout(Duration::from_secs(1), peer_sock.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(
            !inner.lock().unwrap().fin_received,
            "EOF must not fire before missing seq 2 arrives"
        );

        // Now deliver missing seq 2 -> delivers "hello" + "world" and sets fin_received.
        let hdr2 = UtpHeader {
            pkt_type: UtpPacketType::Data,
            extension: 0,
            connection_id: 43,
            timestamp_us: 12_000,
            timestamp_diff_us: 0,
            wnd_size: 64 * 1024,
            seq_nr: 2,
            ack_nr: 9,
        };
        mux.process_packet(&inner, &hdr2, None, b"hello").await;

        let mut stream = UtpStream {
            inner: Arc::clone(&inner),
            budget: Arc::clone(&mux.budget),
            tx_wake: Arc::clone(&mux.tx_wake),
            active_conns: Arc::clone(&mux.active_conns),
            peer_addr,
            was_split: false,
        };
        let mut all = Vec::new();
        stream.read_to_end(&mut all).await.unwrap();
        assert_eq!(&all, b"helloworld");
        assert_eq!(inner.lock().unwrap().ack_nr, 4);

        cancel.cancel();
    }

    #[tokio::test]
    async fn utp_zero_alloc_poll_read_handles_wrapped_vecdeque_and_idle_mux_parks() {
        let cancel = CancellationToken::new();
        let (mux, _accept_rx, _addr) =
            UtpMux::bind("127.0.0.1:0".parse().unwrap(), 16, cancel.clone())
                .await
                .unwrap();

        // Idle mux with 0 active conns must park without 40 Hz polling.
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(
            mux.tick_iterations.load(Ordering::Relaxed),
            0,
            "idle UtpMux must park tick_loop when 0 connections are active"
        );

        // Create a wrapped VecDeque (two non-empty slices) and verify poll_read reads both slices cleanly.
        let peer_addr: SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let inner = Arc::new(Mutex::new(make_test_inner(peer_addr, 10, 10)));
        {
            let mut g = inner.lock().unwrap();
            let mut dq = VecDeque::with_capacity(8);
            dq.extend([1u8, 2, 3, 4, 5, 6]);
            dq.drain(..4); // advance head so next extend wraps around ring buffer
            dq.extend([7u8, 8, 9, 10, 11, 12]);
            let (s1, s2) = dq.as_slices();
            assert!(
                !s1.is_empty() && !s2.is_empty(),
                "expected wrapped VecDeque"
            );
            assert!(mux.budget.try_reserve(dq.len()));
            g.reserved_budget_bytes = dq.len();
            g.recv_buf = dq;
        }
        let mut stream = UtpStream {
            inner: Arc::clone(&inner),
            budget: Arc::clone(&mux.budget),
            tx_wake: Arc::clone(&mux.tx_wake),
            active_conns: Arc::clone(&mux.active_conns),
            peer_addr,
            was_split: false,
        };
        let mut out = [0u8; 8];
        stream.read_exact(&mut out).await.unwrap();
        assert_eq!(out, [5, 6, 7, 8, 9, 10, 11, 12]);
        assert_eq!(mux.budget.used_bytes(), 0);

        cancel.cancel();
    }

    #[tokio::test]
    async fn utp_reset_releases_budget_immediately() {
        let cancel = CancellationToken::new();
        let (mux, _accept_rx, _addr) =
            UtpMux::bind("127.0.0.1:0".parse().unwrap(), 16, cancel.clone())
                .await
                .unwrap();

        let peer_addr: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        let inner = Arc::new(Mutex::new(make_test_inner(peer_addr, 10, 10)));
        {
            let mut g = inner.lock().unwrap();
            assert!(mux.budget.try_reserve(4096));
            g.reserved_budget_bytes = 4096;
            g.recv_buf.extend(vec![0xAB; 4096]);
        }
        {
            let mut map = mux.conns.lock().unwrap();
            map.insert((peer_addr, 43), Arc::clone(&inner));
            mux.active_conns.store(map.len(), Ordering::Release);
        }
        assert_eq!(mux.budget.used_bytes(), 4096);

        let rst = UtpHeader {
            pkt_type: UtpPacketType::Reset,
            extension: 0,
            connection_id: 43,
            timestamp_us: 1,
            timestamp_diff_us: 0,
            wnd_size: 0,
            seq_nr: 11,
            ack_nr: 10,
        };
        mux.process_packet(&inner, &rst, None, &[]).await;
        assert_eq!(mux.budget.used_bytes(), 0);
        assert_eq!(mux.active_conns.load(Ordering::Relaxed), 0);

        cancel.cancel();
    }

    #[tokio::test]
    async fn utp_reliable_tx_fin_waits_for_unacked_and_tracks_in_unacked() {
        let cancel = CancellationToken::new();
        let (mux, _accept_rx, _addr) =
            UtpMux::bind("127.0.0.1:0".parse().unwrap(), 16, cancel.clone())
                .await
                .unwrap();

        let peer_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = peer_sock.local_addr().unwrap();
        let inner = Arc::new(Mutex::new(make_test_inner(peer_addr, 20, 5)));
        {
            let mut g = inner.lock().unwrap();
            assert!(mux.budget.try_reserve(10));
            g.reserved_budget_bytes = 10;
            g.unacked_bytes = 10;
            g.unacked.insert(
                19,
                InFlightPacket {
                    pkt_type: UtpPacketType::Data,
                    data: vec![7u8; 10],
                    sent_at: Instant::now(),
                    retransmits: 0,
                },
            );
            g.fin_sent = true;
        }
        {
            let mut map = mux.conns.lock().unwrap();
            map.insert((peer_addr, 43), Arc::clone(&inner));
            mux.active_conns.store(map.len(), Ordering::Release);
        }

        // While seq 19 is still unacked, TX Fin MUST NOT be enqueued or close the conn.
        let _ = mux.pump_outbound().await;
        {
            let g = inner.lock().unwrap();
            assert!(!g.fin_enqueued);
            assert!(!g.closed);
        }

        // ACK seq 19 -> next pump_outbound enqueues Fin at seq 20 in unacked (still not closed!).
        let ack19 = UtpHeader {
            pkt_type: UtpPacketType::State,
            extension: 0,
            connection_id: 43,
            timestamp_us: 1000,
            timestamp_diff_us: 0,
            wnd_size: 64 * 1024,
            seq_nr: 6,
            ack_nr: 19,
        };
        mux.process_packet(&inner, &ack19, None, &[]).await;
        let _ = mux.pump_outbound().await;
        {
            let g = inner.lock().unwrap();
            assert!(g.fin_enqueued);
            assert_eq!(g.fin_tx_seq, Some(20));
            assert!(g.unacked.contains_key(&20));
            assert!(!g.closed, "conn must stay open until FIN is ACKed");
        }

        let mut buf = [0u8; 64];
        let (n, _) = tokio::time::timeout(Duration::from_secs(1), peer_sock.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let (fin_hdr, _, _) = UtpHeader::decode(&buf[..n]).unwrap();
        assert_eq!(fin_hdr.pkt_type, UtpPacketType::Fin);
        assert_eq!(fin_hdr.seq_nr, 20);

        // Peer ACKs seq 20 -> outbound half is ACKed, conn stays open until peer FIN arrives.
        let ack20 = UtpHeader {
            pkt_type: UtpPacketType::State,
            extension: 0,
            connection_id: 43,
            timestamp_us: 2000,
            timestamp_diff_us: 0,
            wnd_size: 64 * 1024,
            seq_nr: 6,
            ack_nr: 20,
        };
        mux.process_packet(&inner, &ack20, None, &[]).await;
        {
            let g = inner.lock().unwrap();
            assert!(g.fin_tx_acked);
            assert!(
                !g.closed,
                "conn must stay half-open until peer FIN is also received"
            );
        }

        // Peer sends FIN (seq 6, ack 20) -> both halves complete, conn closes.
        let peer_fin = UtpHeader {
            pkt_type: UtpPacketType::Fin,
            extension: 0,
            connection_id: 43,
            timestamp_us: 3000,
            timestamp_diff_us: 0,
            wnd_size: 64 * 1024,
            seq_nr: 6,
            ack_nr: 20,
        };
        mux.process_packet(&inner, &peer_fin, None, &[]).await;
        {
            let g = inner.lock().unwrap();
            assert!(g.fin_received);
            assert!(g.closed);
        }

        cancel.cancel();
    }

    #[tokio::test]
    async fn utp_half_close_write_drop_preserves_inbound_reads() {
        let cancel = CancellationToken::new();
        let (_srv_mux, mut accept_rx, srv_addr) =
            UtpMux::bind("127.0.0.1:0".parse().unwrap(), 32, cancel.clone())
                .await
                .unwrap();
        let (cli_mux, _, _) = UtpMux::bind("127.0.0.1:0".parse().unwrap(), 32, cancel.clone())
            .await
            .unwrap();

        let cli = cli_mux
            .connect(srv_addr, Duration::from_secs(2))
            .await
            .unwrap();
        let srv = accept_rx.recv().await.unwrap();
        let (mut ar, mut aw) = cli.into_split();
        let (_br, mut bw) = srv.into_split();

        // Explicitly close outbound write half and let peer ACK our FIN before peer writes 16 KiB.
        aw.shutdown().await.unwrap();
        drop(aw);
        tokio::time::sleep(Duration::from_millis(50)).await;

        let payload: Vec<u8> = (0..16_384).map(|i| ((i * 13) % 251) as u8).collect();
        let expected = payload.clone();
        let writer = tokio::spawn(async move {
            bw.write_all(&payload).await.unwrap();
            bw.flush().await.unwrap();
            bw.shutdown().await.unwrap();
        });

        let mut got = vec![0u8; expected.len()];
        ar.read_exact(&mut got).await.unwrap();
        assert_eq!(got, expected);
        let mut eof_buf = [0u8; 1];
        assert_eq!(ar.read(&mut eof_buf).await.unwrap(), 0);
        writer.await.unwrap();
        cancel.cancel();
    }
}
