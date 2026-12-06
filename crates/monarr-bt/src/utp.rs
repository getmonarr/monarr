use monarr_core::{MonarrError, Result};
use rand::Rng;
use std::collections::{BTreeMap, HashMap, VecDeque};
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
pub const CCONTROL_TARGET_US: f64 = 100_000.0;
pub const MIN_WINDOW_SIZE: usize = 150;
pub const BASE_DELAY_SLOTS: usize = 120;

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
}

impl Default for UtpBufferBudget {
    fn default() -> Self {
        Self::new(MAX_UTP_BUFFER_BYTES)
    }
}

#[derive(Debug)]
struct InFlightPacket {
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
    fin_sent: bool,
    fin_received: bool,
    closed: bool,
    seq_nr: u16,
    ack_nr: u16,
    last_remote_ts_us: u32,
    remote_wnd: usize,
    ledbat: LedbatController,
    send_pending: VecDeque<u8>,
    unacked: BTreeMap<u16, InFlightPacket>,
    unacked_bytes: usize,
    dup_acks: u32,
    last_ack_nr: u16,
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

    fn advertised_wnd_size(&self, budget: &UtpBufferBudget) -> u32 {
        let conn_recv_cap = budget.current_conn_window();
        let buffered = self.recv_buf.len().saturating_add(self.reorder_bytes);
        let conn_avail = conn_recv_cap.saturating_sub(buffered);
        let global_rem = budget.remaining_bytes();
        conn_avail.min(global_rem).min(u32::MAX as usize) as u32
    }
}

pub struct UtpStream {
    inner: Arc<Mutex<UtpInner>>,
    budget: Arc<UtpBufferBudget>,
    tx_wake: Arc<Notify>,
    peer_addr: SocketAddr,
}

impl UtpStream {
    pub fn peer_addr(&self) -> SocketAddr {
        self.peer_addr
    }
}

impl Drop for UtpStream {
    fn drop(&mut self) {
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
        let Ok(mut g) = self.inner.lock() else {
            return Poll::Ready(Err(std::io::Error::other("uTP lock poisoned")));
        };
        if !g.recv_buf.is_empty() {
            let take = g.recv_buf.len().min(buf.remaining());
            let mut tmp = Vec::with_capacity(take);
            for _ in 0..take {
                if let Some(b) = g.recv_buf.pop_front() {
                    tmp.push(b);
                }
            }
            buf.put_slice(&tmp);
            g.release_budget(&self.budget, take);
            return Poll::Ready(Ok(()));
        }
        if g.fin_received || g.closed {
            return Poll::Ready(Ok(()));
        }
        g.read_waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

impl AsyncWrite for UtpStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let Ok(mut g) = self.inner.lock() else {
            return Poll::Ready(Err(std::io::Error::other("uTP lock poisoned")));
        };
        if g.closed || g.fin_sent {
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "uTP stream closed",
            )));
        }
        let max_win = self.budget.current_conn_window();
        let queued = g.send_pending.len().saturating_add(g.unacked_bytes);
        if queued >= max_win {
            g.write_waker = Some(cx.waker().clone());
            return Poll::Pending;
        }
        let room = max_win - queued;
        let take = buf.len().min(room);
        if !self.budget.try_reserve(take) {
            g.write_waker = Some(cx.waker().clone());
            return Poll::Pending;
        }
        g.reserved_budget_bytes = g.reserved_budget_bytes.saturating_add(take);
        g.send_pending.extend(&buf[..take]);
        drop(g);
        self.tx_wake.notify_one();
        Poll::Ready(Ok(take))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        if let Ok(mut g) = self.inner.lock() {
            if !g.send_pending.is_empty() && !g.closed {
                g.write_waker = Some(cx.waker().clone());
                drop(g);
                self.tx_wake.notify_one();
                return Poll::Pending;
            }
        }
        self.tx_wake.notify_one();
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        if let Ok(mut g) = self.inner.lock() {
            g.fin_sent = true;
        }
        self.tx_wake.notify_one();
        Poll::Ready(Ok(()))
    }
}

#[derive(Clone)]
pub struct UtpMux {
    sock: Arc<UdpSocket>,
    budget: Arc<UtpBufferBudget>,
    conns: Arc<Mutex<HashMap<UtpConnKey, UtpConnHandle>>>,
    epoch: Instant,
    tx_wake: Arc<Notify>,
    max_conns: usize,
    dht_crosstalk_blocked: Arc<AtomicU64>,
    running: Arc<AtomicBool>,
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
        let sock = Arc::new(crate::net_guard::bind_udp_socket(addr, bind_interface)?);
        let local = sock.local_addr()?;
        let (accept_tx, accept_rx) = mpsc::channel(64);
        let mux = Self {
            sock,
            budget: Arc::new(UtpBufferBudget::default()),
            conns: Arc::new(Mutex::new(HashMap::new())),
            epoch: Instant::now(),
            tx_wake: Arc::new(Notify::new()),
            max_conns: max_conns.max(8),
            dht_crosstalk_blocked: Arc::new(AtomicU64::new(0)),
            running: Arc::new(AtomicBool::new(true)),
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

    pub async fn connect(&self, peer_addr: SocketAddr, timeout: Duration) -> Result<UtpStream> {
        let recv_id: u16 = rand::thread_rng().gen_range(1..=u16::MAX - 1);
        let send_id = recv_id.wrapping_add(1);
        let seq_nr: u16 = 1;
        let connect_notify = Arc::new(Notify::new());

        let inner = Arc::new(Mutex::new(UtpInner {
            peer_addr,
            send_id,
            recv_id,
            connected: false,
            fin_sent: false,
            fin_received: false,
            closed: false,
            seq_nr: seq_nr.wrapping_add(1),
            ack_nr: 0,
            last_remote_ts_us: 0,
            remote_wnd: 64 * 1024,
            ledbat: LedbatController::new(),
            send_pending: VecDeque::new(),
            unacked: BTreeMap::new(),
            unacked_bytes: 0,
            dup_acks: 0,
            last_ack_nr: 0,
            recv_reorder: BTreeMap::new(),
            reorder_bytes: 0,
            recv_buf: VecDeque::new(),
            reserved_budget_bytes: 0,
            read_waker: None,
            write_waker: None,
            connect_notify: Some(Arc::clone(&connect_notify)),
            last_rx_at: Instant::now(),
        }));

        {
            let mut guard = self
                .conns
                .lock()
                .map_err(|_| MonarrError::Internal("uTP conns poisoned".into()))?;
            if guard.len() >= self.max_conns {
                return Err(MonarrError::Network("uTP connection cap reached".into()));
            }
            guard.insert((peer_addr, recv_id), Arc::clone(&inner));
        }

        let mut pkt = Vec::with_capacity(UTP_HEADER_LEN);
        UtpHeader {
            pkt_type: UtpPacketType::Syn,
            extension: 0,
            connection_id: recv_id,
            timestamp_us: self.now_us(),
            timestamp_diff_us: 0,
            wnd_size: self.budget.current_conn_window() as u32,
            seq_nr,
            ack_nr: 0,
        }
        .encode(&mut pkt);

        if let Err(e) = self.sock.send_to(&pkt, peer_addr).await {
            if let Ok(mut g) = self.conns.lock() {
                g.remove(&(peer_addr, recv_id));
            }
            return Err(e.into());
        }

        if tokio::time::timeout(timeout, connect_notify.notified())
            .await
            .is_err()
        {
            if let Ok(mut g) = self.conns.lock() {
                g.remove(&(peer_addr, recv_id));
            }
            return Err(MonarrError::Network("uTP connect timeout".into()));
        }

        let connected = inner
            .lock()
            .map(|g| g.connected && !g.closed)
            .unwrap_or(false);
        if !connected {
            if let Ok(mut g) = self.conns.lock() {
                g.remove(&(peer_addr, recv_id));
            }
            return Err(MonarrError::Network("uTP connection reset".into()));
        }

        Ok(UtpStream {
            inner,
            budget: Arc::clone(&self.budget),
            tx_wake: Arc::clone(&self.tx_wake),
            peer_addr,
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
                if existing.is_none() {
                    let can_accept = self
                        .conns
                        .lock()
                        .map(|g| g.len() < self.max_conns)
                        .unwrap_or(false);
                    if !can_accept {
                        continue;
                    }
                    let seq_nr: u16 = rand::thread_rng().gen_range(1000..=30000);
                    let now_us = self.now_us();
                    let diff_us = compute_timestamp_diff_us(now_us, hdr.timestamp_us);
                    let inner = Arc::new(Mutex::new(UtpInner {
                        peer_addr,
                        send_id,
                        recv_id,
                        connected: true,
                        fin_sent: false,
                        fin_received: false,
                        closed: false,
                        seq_nr,
                        ack_nr: hdr.seq_nr,
                        last_remote_ts_us: hdr.timestamp_us,
                        remote_wnd: hdr.wnd_size as usize,
                        ledbat: LedbatController::new(),
                        send_pending: VecDeque::new(),
                        unacked: BTreeMap::new(),
                        unacked_bytes: 0,
                        dup_acks: 0,
                        last_ack_nr: 0,
                        recv_reorder: BTreeMap::new(),
                        reorder_bytes: 0,
                        recv_buf: VecDeque::new(),
                        reserved_budget_bytes: 0,
                        read_waker: None,
                        write_waker: None,
                        connect_notify: None,
                        last_rx_at: Instant::now(),
                    }));
                    if let Ok(mut g) = self.conns.lock() {
                        g.insert((peer_addr, recv_id), Arc::clone(&inner));
                    }
                    let mut ack = Vec::with_capacity(UTP_HEADER_LEN);
                    UtpHeader {
                        pkt_type: UtpPacketType::State,
                        extension: 0,
                        connection_id: send_id,
                        timestamp_us: now_us,
                        timestamp_diff_us: diff_us,
                        wnd_size: self.budget.current_conn_window() as u32,
                        seq_nr,
                        ack_nr: hdr.seq_nr,
                    }
                    .encode(&mut ack);
                    let _ = self.sock.send_to(&ack, peer_addr).await;

                    let stream = UtpStream {
                        inner,
                        budget: Arc::clone(&self.budget),
                        tx_wake: Arc::clone(&self.tx_wake),
                        peer_addr,
                    };
                    let _ = accept_tx.try_send(stream);
                }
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
        let mut send_ack = false;
        let mut ack_hdr = None;
        let mut fast_retransmit: Option<Vec<u8>> = None;

        {
            let Ok(mut g) = inner.lock() else {
                return;
            };
            g.last_rx_at = now;
            g.last_remote_ts_us = hdr.timestamp_us;
            g.remote_wnd = hdr.wnd_size as usize;

            if hdr.pkt_type == UtpPacketType::Reset {
                g.closed = true;
                if let Some(n) = g.connect_notify.take() {
                    n.notify_one();
                }
                if let Some(w) = g.read_waker.take() {
                    w.wake();
                }
                if let Some(w) = g.write_waker.take() {
                    w.wake();
                }
                return;
            }

            if !g.connected && hdr.pkt_type == UtpPacketType::State {
                g.connected = true;
                g.ack_nr = hdr.seq_nr.wrapping_sub(1);
                if let Some(n) = g.connect_notify.take() {
                    n.notify_one();
                }
            }

            // Process ACK + SACK
            let mut acked_bytes = 0usize;
            let acked_seqs: Vec<u16> = g
                .unacked
                .keys()
                .copied()
                .filter(|&s| seq_le(s, hdr.ack_nr))
                .collect();
            for s in acked_seqs {
                if let Some(pkt) = g.unacked.remove(&s) {
                    acked_bytes = acked_bytes.saturating_add(pkt.data.len());
                    g.unacked_bytes = g.unacked_bytes.saturating_sub(pkt.data.len());
                    g.release_budget(&self.budget, pkt.data.len());
                }
            }
            if let Some(sack_bytes) = sack {
                for (byte_i, &b) in sack_bytes.iter().enumerate() {
                    for bit_i in 0..8 {
                        if (b & (1 << bit_i)) != 0 {
                            let s = hdr.ack_nr.wrapping_add(2 + (byte_i * 8 + bit_i) as u16);
                            if let Some(pkt) = g.unacked.remove(&s) {
                                acked_bytes = acked_bytes.saturating_add(pkt.data.len());
                                g.unacked_bytes = g.unacked_bytes.saturating_sub(pkt.data.len());
                                g.release_budget(&self.budget, pkt.data.len());
                            }
                        }
                    }
                }
            }
            if acked_bytes > 0 {
                let max_w = self.budget.current_conn_window();
                g.ledbat
                    .on_ack(now_secs, acked_bytes, hdr.timestamp_diff_us, max_w);
                g.dup_acks = 0;
                g.last_ack_nr = hdr.ack_nr;
                if let Some(w) = g.write_waker.take() {
                    w.wake();
                }
            } else if hdr.pkt_type == UtpPacketType::State && !g.unacked.is_empty() {
                if hdr.ack_nr == g.last_ack_nr {
                    g.dup_acks = g.dup_acks.saturating_add(1);
                    if g.dup_acks == 3 {
                        g.ledbat.on_loss(now);
                        let next_seq = hdr.ack_nr.wrapping_add(1);
                        if let Some(pkt) = g.unacked.get(&next_seq) {
                            let mut raw_pkt = Vec::with_capacity(UTP_HEADER_LEN + pkt.data.len());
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
                                wnd_size: g.advertised_wnd_size(&self.budget),
                                seq_nr: next_seq,
                                ack_nr: g.ack_nr,
                            }
                            .encode(&mut raw_pkt);
                            raw_pkt.extend_from_slice(&pkt.data);
                            fast_retransmit = Some(raw_pkt);
                        }
                    }
                } else {
                    g.dup_acks = 0;
                    g.last_ack_nr = hdr.ack_nr;
                }
            }

            // Process incoming DATA / FIN
            let mut budget_exhausted = false;
            if matches!(hdr.pkt_type, UtpPacketType::Data | UtpPacketType::Fin) {
                let expected = g.ack_nr.wrapping_add(1);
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
                        if hdr.pkt_type == UtpPacketType::Fin {
                            g.fin_received = true;
                        }
                        if let Some(w) = g.read_waker.take() {
                            w.wake();
                        }
                    }
                } else if seq_gt(hdr.seq_nr, expected)
                    && !g.recv_reorder.contains_key(&hdr.seq_nr)
                    && !payload.is_empty()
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
                    g.advertised_wnd_size(&self.budget)
                };
                ack_hdr = Some((
                    g.peer_addr,
                    UtpHeader {
                        pkt_type: UtpPacketType::State,
                        extension: 0,
                        connection_id: g.send_id,
                        timestamp_us: now_us,
                        timestamp_diff_us: compute_timestamp_diff_us(now_us, hdr.timestamp_us),
                        wnd_size: advertised_wnd,
                        seq_nr: g.seq_nr,
                        ack_nr: g.ack_nr,
                    },
                ));
            }
        }

        if let Some(raw_pkt) = fast_retransmit {
            let _ = self.sock.send_to(&raw_pkt, hdr_peer_addr(inner)).await;
        }
        if let Some((addr, h)) = ack_hdr {
            let mut out = Vec::with_capacity(UTP_HEADER_LEN);
            h.encode(&mut out);
            let _ = self.sock.send_to(&out, addr).await;
        }
        self.tx_wake.notify_one();
    }

    async fn tick_loop(&self, cancel: CancellationToken) {
        let mut timer = tokio::time::interval(Duration::from_millis(25));
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = self.tx_wake.notified() => {}
                _ = timer.tick() => {}
            }
            self.pump_outbound().await;
        }
    }

    async fn pump_outbound(&self) {
        let now = Instant::now();
        let now_us = self.now_us();
        let conns: Vec<(UtpConnKey, UtpConnHandle)> = self
            .conns
            .lock()
            .map(|g| g.iter().map(|(k, v)| (*k, Arc::clone(v))).collect())
            .unwrap_or_default();

        let mut expired = Vec::new();
        let mut to_send: Vec<(SocketAddr, Vec<u8>)> = Vec::new();

        for (key, inner) in conns {
            let Ok(mut g) = inner.lock() else {
                continue;
            };
            if now.saturating_duration_since(g.last_rx_at) > Duration::from_secs(120) && g.closed {
                expired.push(key);
                continue;
            }
            // Retransmit timed-out packets (RTO = 500ms * 2^retransmits)
            let mut timed_out_seqs = Vec::new();
            for (&seq, pkt) in &g.unacked {
                let rto =
                    Duration::from_millis(500u64.saturating_mul(1u64 << pkt.retransmits.min(4)));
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
                let advertised_wnd = g.advertised_wnd_size(&self.budget);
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
                        pkt_type: UtpPacketType::Data,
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
            let effective_win = g
                .ledbat
                .cwnd
                .min(g.remote_wnd.max(UTP_MTU))
                .min(self.budget.current_conn_window());
            while !g.send_pending.is_empty() && g.unacked_bytes < effective_win {
                let chunk_len = g.send_pending.len().min(UTP_MTU);
                let mut payload = Vec::with_capacity(chunk_len);
                for _ in 0..chunk_len {
                    if let Some(b) = g.send_pending.pop_front() {
                        payload.push(b);
                    }
                }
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
                    wnd_size: g.advertised_wnd_size(&self.budget),
                    seq_nr: seq,
                    ack_nr: g.ack_nr,
                }
                .encode(&mut raw);
                raw.extend_from_slice(&payload);
                g.unacked_bytes = g.unacked_bytes.saturating_add(payload.len());
                g.unacked.insert(
                    seq,
                    InFlightPacket {
                        data: payload,
                        sent_at: now,
                        retransmits: 0,
                    },
                );
                to_send.push((g.peer_addr, raw));
            }
            if g.fin_sent && g.send_pending.is_empty() && !g.closed {
                let seq = g.seq_nr;
                g.seq_nr = g.seq_nr.wrapping_add(1);
                g.closed = true;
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
                    wnd_size: g.advertised_wnd_size(&self.budget),
                    seq_nr: seq,
                    ack_nr: g.ack_nr,
                }
                .encode(&mut raw);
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
                            let rel = cg.reserved_budget_bytes;
                            cg.reserved_budget_bytes = 0;
                            if rel > 0 {
                                self.budget.release(rel);
                            }
                        }
                    }
                }
            }
        }
        for (addr, raw) in to_send {
            let _ = self.sock.send_to(&raw, addr).await;
        }
    }
}

fn hdr_peer_addr(inner: &Arc<Mutex<UtpInner>>) -> SocketAddr {
    inner
        .lock()
        .map(|g| g.peer_addr)
        .unwrap_or_else(|_| "127.0.0.1:0".parse().unwrap())
}

fn seq_le(a: u16, b: u16) -> bool {
    a == b || b.wrapping_sub(a) < 0x8000
}

fn seq_gt(a: u16, b: u16) -> bool {
    a != b && a.wrapping_sub(b) < 0x8000
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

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
    fn utp_budget_clamps_window_under_pressure() {
        let budget = UtpBufferBudget::new(100 * 1024);
        assert_eq!(budget.current_conn_window(), 64 * 1024);
        assert!(budget.try_reserve(65 * 1024));
        assert_eq!(budget.current_conn_window(), 32 * 1024);
        assert!(budget.try_reserve(25 * 1024));
        assert_eq!(budget.current_conn_window(), 16 * 1024);
        assert!(!budget.try_reserve(20 * 1024));
        budget.release(90 * 1024);
        assert_eq!(budget.current_conn_window(), 64 * 1024);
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

        let inner = Arc::new(Mutex::new(UtpInner {
            peer_addr,
            send_id: 42,
            recv_id: 43,
            connected: true,
            fin_sent: false,
            fin_received: false,
            closed: false,
            seq_nr: 10,
            ack_nr: 100,
            last_remote_ts_us: 0,
            remote_wnd: 64 * 1024,
            ledbat: LedbatController::new(),
            send_pending: VecDeque::new(),
            unacked: BTreeMap::new(),
            unacked_bytes: 0,
            dup_acks: 0,
            last_ack_nr: 0,
            recv_reorder: BTreeMap::new(),
            reorder_bytes: 0,
            recv_buf: VecDeque::new(),
            reserved_budget_bytes: 0,
            read_waker: None,
            write_waker: None,
            connect_notify: None,
            last_rx_at: Instant::now(),
        }));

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
        {
            let g = inner.lock().unwrap();
            assert_eq!(g.ack_nr, 101);
            let received: Vec<u8> = g.recv_buf.iter().copied().collect();
            assert_eq!(received, payload);
            assert_eq!(
                g.advertised_wnd_size(&mux.budget) as usize,
                mux.budget.current_conn_window() - payload.len()
            );
        }
        let (n2, _) =
            tokio::time::timeout(Duration::from_secs(1), peer_sock.recv_from(&mut ack_buf))
                .await
                .unwrap()
                .unwrap();
        let (ack_hdr2, _, _) = UtpHeader::decode(&ack_buf[..n2]).unwrap();
        assert_eq!(ack_hdr2.ack_nr, 101);
        assert_eq!(
            ack_hdr2.wnd_size as usize,
            mux.budget.current_conn_window() - payload.len()
        );

        cancel.cancel();
    }
}
