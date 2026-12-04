use crate::mse::SplitIo;
use crate::net_guard;
use bytes::{Buf, Bytes};
use monarr_core::{MonarrError, Result};
use rand::Rng;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio_util::sync::{CancellationToken, PollSender};

pub const UTP_VERSION: u8 = 1;
pub const ST_DATA: u8 = 0;
pub const ST_FIN: u8 = 1;
pub const ST_STATE: u8 = 2;
pub const ST_RESET: u8 = 3;
pub const ST_SYN: u8 = 4;

const EXT_NONE: u8 = 0;
const EXT_SACK: u8 = 1;

const UTP_MSS: usize = 1380;
const HEADER_LEN: usize = 20;
const TARGET_DELAY_US: i64 = 100_000;
const MIN_CWND: usize = 2 * UTP_MSS;
const INIT_CWND: usize = 4 * UTP_MSS;
const MAX_CWND: usize = 512 * 1024;
const RECV_WINDOW_BYTES: u32 = 512 * 1024;
const BASE_DELAY_WINDOW_SECS: u64 = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UtpHeader {
    pub pkt_type: u8,
    pub version: u8,
    pub extension: u8,
    pub connection_id: u16,
    pub timestamp_us: u32,
    pub timestamp_diff_us: u32,
    pub wnd_size: u32,
    pub seq_nr: u16,
    pub ack_nr: u16,
}

pub type DecodedUtpPacket<'a> = (UtpHeader, Option<Vec<u8>>, &'a [u8]);

impl UtpHeader {
    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut out = [0u8; HEADER_LEN];
        out[0] = ((self.pkt_type & 0x0F) << 4) | (self.version & 0x0F);
        out[1] = self.extension;
        out[2..4].copy_from_slice(&self.connection_id.to_be_bytes());
        out[4..8].copy_from_slice(&self.timestamp_us.to_be_bytes());
        out[8..12].copy_from_slice(&self.timestamp_diff_us.to_be_bytes());
        out[12..16].copy_from_slice(&self.wnd_size.to_be_bytes());
        out[16..18].copy_from_slice(&self.seq_nr.to_be_bytes());
        out[18..20].copy_from_slice(&self.ack_nr.to_be_bytes());
        out
    }

    pub fn decode(raw: &[u8]) -> Result<DecodedUtpPacket<'_>> {
        if raw.len() < HEADER_LEN {
            return Err(MonarrError::Parse("truncated BEP-29 uTP header".into()));
        }
        let pkt_type = (raw[0] >> 4) & 0x0F;
        let version = raw[0] & 0x0F;
        if version != UTP_VERSION {
            return Err(MonarrError::Parse(format!(
                "unsupported uTP version {version}"
            )));
        }
        let extension = raw[1];
        let connection_id = u16::from_be_bytes([raw[2], raw[3]]);
        let timestamp_us = u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]);
        let timestamp_diff_us = u32::from_be_bytes([raw[8], raw[9], raw[10], raw[11]]);
        let wnd_size = u32::from_be_bytes([raw[12], raw[13], raw[14], raw[15]]);
        let seq_nr = u16::from_be_bytes([raw[16], raw[17]]);
        let ack_nr = u16::from_be_bytes([raw[18], raw[19]]);

        let mut pos = HEADER_LEN;
        let mut cur_ext = extension;
        let mut sack = None;
        while cur_ext != EXT_NONE {
            if pos + 2 > raw.len() {
                return Err(MonarrError::Parse("truncated uTP extension header".into()));
            }
            let next_ext = raw[pos];
            let ext_len = raw[pos + 1] as usize;
            pos += 2;
            if pos + ext_len > raw.len() {
                return Err(MonarrError::Parse("truncated uTP extension body".into()));
            }
            if cur_ext == EXT_SACK {
                sack = Some(raw[pos..pos + ext_len].to_vec());
            }
            pos += ext_len;
            cur_ext = next_ext;
        }

        Ok((
            Self {
                pkt_type,
                version,
                extension,
                connection_id,
                timestamp_us,
                timestamp_diff_us,
                wnd_size,
                seq_nr,
                ack_nr,
            },
            sack,
            &raw[pos..],
        ))
    }
}

pub fn seq_lt(a: u16, b: u16) -> bool {
    (a.wrapping_sub(b) as i16) < 0
}

pub fn seq_le(a: u16, b: u16) -> bool {
    (a.wrapping_sub(b) as i16) <= 0
}

fn now_us(origin: Instant) -> u32 {
    origin.elapsed().as_micros() as u32
}

enum MuxCommand {
    Connect {
        addr: SocketAddr,
        reply: oneshot::Sender<Result<UtpStream>>,
    },
    SendData {
        key: (SocketAddr, u16),
        data: Bytes,
    },
    CloseWrite {
        key: (SocketAddr, u16),
    },
    DropConn {
        key: (SocketAddr, u16),
    },
}

struct InFlightPkt {
    pkt_type: u8,
    seq_nr: u16,
    payload: Bytes,
    first_sent: Instant,
    last_sent: Instant,
    retransmits: u32,
}

#[derive(PartialEq, Eq)]
enum ConnPhase {
    SynSent,
    Connected,
    Closed,
}

struct UtpConn {
    addr: SocketAddr,
    conn_id_recv: u16,
    conn_id_send: u16,
    phase: ConnPhase,
    seq_nr: u16,
    ack_nr: u16,
    last_ts_diff_us: u32,
    remote_wnd: usize,
    cwnd: usize,
    flight_bytes: usize,
    base_delays: VecDeque<(Instant, u32)>,
    srtt_ms: f64,
    rttvar_ms: f64,
    in_flight: BTreeMap<u16, InFlightPkt>,
    dup_ack_nr: u16,
    dup_ack_count: u8,
    send_queue: VecDeque<u8>,
    close_after_drain: bool,
    fin_sent: bool,
    fin_received: bool,
    fin_seq: Option<u16>,
    recv_ooo: BTreeMap<u16, Bytes>,
    read_tx: mpsc::Sender<Bytes>,
    connect_reply: Option<oneshot::Sender<Result<UtpStream>>>,
    pending_stream: Option<UtpStream>,
    last_activity: Instant,
}

impl UtpConn {
    fn rto(&self) -> Duration {
        let ms = (self.srtt_ms + 4.0 * self.rttvar_ms).clamp(350.0, 4000.0);
        Duration::from_millis(ms as u64)
    }

    fn update_delay(&mut self, ts_diff_us: u32, now: Instant) {
        if ts_diff_us == 0 {
            return;
        }
        self.base_delays.push_back((now, ts_diff_us));
        while let Some(&(t, _)) = self.base_delays.front() {
            if now.saturating_duration_since(t) > Duration::from_secs(BASE_DELAY_WINDOW_SECS) {
                self.base_delays.pop_front();
            } else {
                break;
            }
        }
    }

    fn base_delay_us(&self) -> Option<u32> {
        self.base_delays.iter().map(|&(_, d)| d).min()
    }

    fn ledbat_on_ack(&mut self, acked_bytes: usize, ts_diff_us: u32, now: Instant) {
        if acked_bytes == 0 {
            return;
        }
        self.update_delay(ts_diff_us, now);
        let queueing_delay = self
            .base_delay_us()
            .map(|base| ts_diff_us.wrapping_sub(base) as i32 as i64)
            .unwrap_or(0)
            .clamp(-TARGET_DELAY_US, 1_000_000);
        let off_target = (TARGET_DELAY_US - queueing_delay) as f64 / (TARGET_DELAY_US as f64);
        let scaled = (acked_bytes as f64 / self.cwnd.max(MIN_CWND) as f64) * off_target * 3000.0;
        let next = (self.cwnd as f64 + scaled).clamp(MIN_CWND as f64, MAX_CWND as f64);
        self.cwnd = next as usize;
    }

    fn effective_window(&self) -> usize {
        self.cwnd.min(self.remote_wnd.max(MIN_CWND))
    }

    fn build_sack_extension(&self) -> Option<Vec<u8>> {
        if self.recv_ooo.is_empty() {
            return None;
        }
        let mut mask = [0u8; 4];
        let mut any = false;
        // Bit 0 represents ack_nr + 2 (since ack_nr + 1 is the missing packet).
        let base = self.ack_nr.wrapping_add(2);
        for bit in 0..32u16 {
            if self.recv_ooo.contains_key(&base.wrapping_add(bit)) {
                mask[(bit / 8) as usize] |= 1 << (bit % 8);
                any = true;
            }
        }
        if any {
            Some(mask.to_vec())
        } else {
            None
        }
    }

    fn make_packet(&self, pkt_type: u8, seq_nr: u16, payload: &[u8], origin: Instant, include_sack: bool) -> Vec<u8> {
        let sack = if include_sack {
            self.build_sack_extension()
        } else {
            None
        };
        let hdr = UtpHeader {
            pkt_type,
            version: UTP_VERSION,
            extension: if sack.is_some() { EXT_SACK } else { EXT_NONE },
            connection_id: self.conn_id_send,
            timestamp_us: now_us(origin),
            timestamp_diff_us: self.last_ts_diff_us,
            wnd_size: RECV_WINDOW_BYTES,
            seq_nr,
            ack_nr: self.ack_nr,
        };
        let ext_bytes = sack.as_ref().map(|s| 2 + s.len()).unwrap_or(0);
        let mut pkt = Vec::with_capacity(HEADER_LEN + ext_bytes + payload.len());
        pkt.extend_from_slice(&hdr.encode());
        if let Some(s) = sack {
            pkt.push(EXT_NONE);
            pkt.push(s.len() as u8);
            pkt.extend_from_slice(&s);
        }
        pkt.extend_from_slice(payload);
        pkt
    }
}

pub struct UtpReadHalf {
    rx: mpsc::Receiver<Bytes>,
    pending: Bytes,
}

pub struct UtpWriteHalf {
    key: (SocketAddr, u16),
    poll_tx: PollSender<MuxCommand>,
    cmd_tx: mpsc::Sender<MuxCommand>,
    shutdown_sent: bool,
}

pub struct UtpStream {
    read: UtpReadHalf,
    write: UtpWriteHalf,
}

impl SplitIo for UtpStream {
    type ReadHalf = UtpReadHalf;
    type WriteHalf = UtpWriteHalf;

    fn into_halves(self) -> (Self::ReadHalf, Self::WriteHalf) {
        (self.read, self.write)
    }
}

impl AsyncRead for UtpReadHalf {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            if !self.pending.is_empty() {
                let take = self.pending.len().min(buf.remaining());
                buf.put_slice(&self.pending[..take]);
                self.pending.advance(take);
                return Poll::Ready(Ok(()));
            }
            match self.rx.poll_recv(cx) {
                Poll::Ready(Some(chunk)) => {
                    if chunk.is_empty() {
                        return Poll::Ready(Ok(())); // EOF sentinel
                    }
                    self.pending = chunk;
                }
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

impl AsyncWrite for UtpWriteHalf {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        match self.poll_tx.poll_reserve(cx) {
            Poll::Ready(Ok(())) => {
                let take = buf.len().min(32 * 1024);
                let data = Bytes::copy_from_slice(&buf[..take]);
                let cmd = MuxCommand::SendData {
                    key: self.key,
                    data,
                };
                match self.poll_tx.send_item(cmd) {
                    Ok(()) => Poll::Ready(Ok(take)),
                    Err(_) => Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "uTP socket closed",
                    ))),
                }
            }
            Poll::Ready(Err(_)) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "uTP socket closed",
            ))),
            Poll::Pending => Poll::Pending,
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if !self.shutdown_sent {
            self.shutdown_sent = true;
            let _ = self.cmd_tx.try_send(MuxCommand::CloseWrite { key: self.key });
        }
        Poll::Ready(Ok(()))
    }
}

impl Drop for UtpWriteHalf {
    fn drop(&mut self) {
        if !self.shutdown_sent {
            let _ = self.cmd_tx.try_send(MuxCommand::DropConn { key: self.key });
        }
    }
}

impl AsyncRead for UtpStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.read).poll_read(cx, buf)
    }
}

impl AsyncWrite for UtpStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.write).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.write).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.write).poll_shutdown(cx)
    }
}

pub struct UtpSocket {
    local_addr: SocketAddr,
    cmd_tx: mpsc::Sender<MuxCommand>,
    accept_rx: Mutex<mpsc::Receiver<(UtpStream, SocketAddr)>>,
}

impl UtpSocket {
    pub fn bind(
        bind_addr: SocketAddr,
        bind_interface: Option<&str>,
        cancel: CancellationToken,
    ) -> Result<Arc<Self>> {
        let sock = net_guard::bind_udp_socket(bind_addr, bind_interface)?;
        let local_addr = sock.local_addr()?;
        let (cmd_tx, cmd_rx) = mpsc::channel::<MuxCommand>(2048);
        let (accept_tx, accept_rx) = mpsc::channel::<(UtpStream, SocketAddr)>(64);

        let mux_cmd_tx = cmd_tx.clone();
        tokio::spawn(async move {
            run_utp_mux(sock, cmd_rx, mux_cmd_tx, accept_tx, cancel).await;
        });

        Ok(Arc::new(Self {
            local_addr,
            cmd_tx,
            accept_rx: Mutex::new(accept_rx),
        }))
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub async fn accept(&self) -> Option<(UtpStream, SocketAddr)> {
        let mut rx = self.accept_rx.lock().await;
        rx.recv().await
    }

    pub async fn connect(&self, addr: SocketAddr, timeout: Duration) -> Result<UtpStream> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(MuxCommand::Connect {
                addr,
                reply: reply_tx,
            })
            .await
            .map_err(|_| MonarrError::Network("uTP multiplexer closed".into()))?;
        tokio::time::timeout(timeout, reply_rx)
            .await
            .map_err(|_| MonarrError::Network(format!("uTP connect timeout ({addr})")))?
            .map_err(|_| MonarrError::Network("uTP connect cancelled".into()))?
    }
}

async fn flush_send_queue(
    sock: &UdpSocket,
    conn: &mut UtpConn,
    origin: Instant,
    now: Instant,
) {
    let win = conn.effective_window();
    while !conn.send_queue.is_empty() && conn.flight_bytes < win {
        let chunk_len = (win - conn.flight_bytes).min(UTP_MSS).min(conn.send_queue.len());
        if chunk_len == 0 {
            break;
        }
        let mut data = Vec::with_capacity(chunk_len);
        for _ in 0..chunk_len {
            if let Some(b) = conn.send_queue.pop_front() {
                data.push(b);
            }
        }
        let seq = conn.seq_nr;
        conn.seq_nr = conn.seq_nr.wrapping_add(1);
        let pkt = conn.make_packet(ST_DATA, seq, &data, origin, false);
        let _ = sock.send_to(&pkt, conn.addr).await;
        let payload = Bytes::from(data);
        conn.flight_bytes = conn.flight_bytes.saturating_add(payload.len());
        conn.in_flight.insert(
            seq,
            InFlightPkt {
                pkt_type: ST_DATA,
                seq_nr: seq,
                payload,
                first_sent: now,
                last_sent: now,
                retransmits: 0,
            },
        );
    }
    if conn.close_after_drain && conn.send_queue.is_empty() && !conn.fin_sent {
        conn.fin_sent = true;
        let seq = conn.seq_nr;
        conn.seq_nr = conn.seq_nr.wrapping_add(1);
        let pkt = conn.make_packet(ST_FIN, seq, &[], origin, false);
        let _ = sock.send_to(&pkt, conn.addr).await;
        conn.in_flight.insert(
            seq,
            InFlightPkt {
                pkt_type: ST_FIN,
                seq_nr: seq,
                payload: Bytes::new(),
                first_sent: now,
                last_sent: now,
                retransmits: 0,
            },
        );
    }
}

async fn run_utp_mux(
    sock: UdpSocket,
    mut cmd_rx: mpsc::Receiver<MuxCommand>,
    cmd_tx: mpsc::Sender<MuxCommand>,
    accept_tx: mpsc::Sender<(UtpStream, SocketAddr)>,
    cancel: CancellationToken,
) {
    let origin = Instant::now();
    let mut conns: HashMap<(SocketAddr, u16), UtpConn> = HashMap::new();
    let mut buf = vec![0u8; 4096];
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            cmd_opt = cmd_rx.recv() => {
                let Some(cmd) = cmd_opt else { break; };
                let now = Instant::now();
                match cmd {
                    MuxCommand::Connect { addr, reply } => {
                        let recv_id: u16 = rand::thread_rng().gen();
                        let key = (addr, recv_id);
                        if conns.contains_key(&key) {
                            let _ = reply.send(Err(MonarrError::Network("uTP connection ID collision".into())));
                            continue;
                        }
                        let (read_tx, read_rx) = mpsc::channel(256);
                        let stream = UtpStream {
                            read: UtpReadHalf { rx: read_rx, pending: Bytes::new() },
                            write: UtpWriteHalf {
                                key,
                                poll_tx: PollSender::new(cmd_tx.clone()),
                                cmd_tx: cmd_tx.clone(),
                                shutdown_sent: false,
                            },
                        };
                        let mut conn = UtpConn {
                            addr,
                            conn_id_recv: recv_id,
                            conn_id_send: recv_id.wrapping_add(1),
                            phase: ConnPhase::SynSent,
                            seq_nr: 2, // ST_SYN uses seq_nr = 1
                            ack_nr: 0,
                            last_ts_diff_us: 0,
                            remote_wnd: RECV_WINDOW_BYTES as usize,
                            cwnd: INIT_CWND,
                            flight_bytes: 0,
                            base_delays: VecDeque::new(),
                            srtt_ms: 150.0,
                            rttvar_ms: 75.0,
                            in_flight: BTreeMap::new(),
                            dup_ack_nr: 0,
                            dup_ack_count: 0,
                            send_queue: VecDeque::new(),
                            close_after_drain: false,
                            fin_sent: false,
                            fin_received: false,
                            fin_seq: None,
                            recv_ooo: BTreeMap::new(),
                            read_tx,
                            connect_reply: Some(reply),
                            pending_stream: Some(stream),
                            last_activity: now,
                        };
                        // BEP-29 SYN sends conn_id_recv (C) as connection_id.
                        let hdr = UtpHeader {
                            pkt_type: ST_SYN,
                            version: UTP_VERSION,
                            extension: EXT_NONE,
                            connection_id: recv_id,
                            timestamp_us: now_us(origin),
                            timestamp_diff_us: 0,
                            wnd_size: RECV_WINDOW_BYTES,
                            seq_nr: 1,
                            ack_nr: 0,
                        };
                        let _ = sock.send_to(&hdr.encode(), addr).await;
                        conn.in_flight.insert(1, InFlightPkt {
                            pkt_type: ST_SYN,
                            seq_nr: 1,
                            payload: Bytes::new(),
                            first_sent: now,
                            last_sent: now,
                            retransmits: 0,
                        });
                        conns.insert(key, conn);
                    }
                    MuxCommand::SendData { key, data } => {
                        if let Some(conn) = conns.get_mut(&key) {
                            if conn.phase == ConnPhase::Connected && !conn.close_after_drain {
                                conn.send_queue.extend(data.iter().copied());
                                conn.last_activity = now;
                                flush_send_queue(&sock, conn, origin, now).await;
                            }
                        }
                    }
                    MuxCommand::CloseWrite { key } => {
                        if let Some(conn) = conns.get_mut(&key) {
                            conn.close_after_drain = true;
                            flush_send_queue(&sock, conn, origin, now).await;
                        }
                    }
                    MuxCommand::DropConn { key } => {
                        if let Some(conn) = conns.remove(&key) {
                            let rst = conn.make_packet(ST_RESET, conn.seq_nr, &[], origin, false);
                            let _ = sock.send_to(&rst, conn.addr).await;
                        }
                    }
                }
            }
            recv_res = sock.recv_from(&mut buf) => {
                let Ok((n, peer_addr)) = recv_res else { continue; };
                let Ok((hdr, sack, payload)) = UtpHeader::decode(&buf[..n]) else { continue; };
                let now = Instant::now();
                let ts_diff = now_us(origin).wrapping_sub(hdr.timestamp_us);

                if hdr.pkt_type == ST_SYN {
                    let recv_id = hdr.connection_id.wrapping_add(1);
                    let send_id = hdr.connection_id;
                    let key = (peer_addr, recv_id);
                    match conns.entry(key) {
                        std::collections::hash_map::Entry::Vacant(slot) => {
                            let (read_tx, read_rx) = mpsc::channel(256);
                            let stream = UtpStream {
                                read: UtpReadHalf { rx: read_rx, pending: Bytes::new() },
                                write: UtpWriteHalf {
                                    key,
                                    poll_tx: PollSender::new(cmd_tx.clone()),
                                    cmd_tx: cmd_tx.clone(),
                                    shutdown_sent: false,
                                },
                            };
                            let init_seq: u16 = rand::thread_rng().gen_range(1000..=30000);
                            let conn = UtpConn {
                                addr: peer_addr,
                                conn_id_recv: recv_id,
                                conn_id_send: send_id,
                                phase: ConnPhase::Connected,
                                seq_nr: init_seq.wrapping_add(1),
                                ack_nr: hdr.seq_nr,
                                last_ts_diff_us: ts_diff,
                                remote_wnd: hdr.wnd_size as usize,
                                cwnd: INIT_CWND,
                                flight_bytes: 0,
                                base_delays: VecDeque::new(),
                                srtt_ms: 100.0,
                                rttvar_ms: 50.0,
                                in_flight: BTreeMap::new(),
                                dup_ack_nr: 0,
                                dup_ack_count: 0,
                                send_queue: VecDeque::new(),
                                close_after_drain: false,
                                fin_sent: false,
                                fin_received: false,
                                fin_seq: None,
                                recv_ooo: BTreeMap::new(),
                                read_tx,
                                connect_reply: None,
                                pending_stream: None,
                                last_activity: now,
                            };
                            let reply_pkt = conn.make_packet(ST_STATE, init_seq, &[], origin, false);
                            let _ = sock.send_to(&reply_pkt, peer_addr).await;
                            if accept_tx.try_send((stream, peer_addr)).is_ok() {
                                slot.insert(conn);
                            }
                        }
                        std::collections::hash_map::Entry::Occupied(mut slot) => {
                            let conn = slot.get_mut();
                            conn.last_ts_diff_us = ts_diff;
                            let reply_pkt = conn.make_packet(ST_STATE, conn.seq_nr.wrapping_sub(1), &[], origin, false);
                            let _ = sock.send_to(&reply_pkt, peer_addr).await;
                        }
                    }
                    continue;
                }

                let key = (peer_addr, hdr.connection_id);
                let Some(conn) = conns.get_mut(&key) else { continue; };
                conn.last_activity = now;
                conn.last_ts_diff_us = ts_diff;
                conn.remote_wnd = hdr.wnd_size as usize;

                if hdr.pkt_type == ST_RESET {
                    if let Some(reply) = conn.connect_reply.take() {
                        let _ = reply.send(Err(MonarrError::Network("uTP connection reset by peer".into())));
                    }
                    conn.phase = ConnPhase::Closed;
                    conns.remove(&key);
                    continue;
                }

                // Handle ACKs (`ack_nr` + optional SACK).
                let acked_keys: Vec<u16> = conn
                    .in_flight
                    .keys()
                    .copied()
                    .filter(|&s| seq_le(s, hdr.ack_nr))
                    .collect();
                let mut newly_acked_bytes = 0usize;
                for k in acked_keys {
                    if let Some(pkt) = conn.in_flight.remove(&k) {
                        conn.flight_bytes = conn.flight_bytes.saturating_sub(pkt.payload.len());
                        newly_acked_bytes = newly_acked_bytes.saturating_add(pkt.payload.len());
                        if pkt.retransmits == 0 {
                            let sample_ms = pkt.first_sent.elapsed().as_secs_f64() * 1000.0;
                            let diff = (conn.srtt_ms - sample_ms).abs();
                            conn.rttvar_ms = 0.75 * conn.rttvar_ms + 0.25 * diff;
                            conn.srtt_ms = 0.875 * conn.srtt_ms + 0.125 * sample_ms;
                        }
                    }
                }
                if let Some(sack_mask) = sack {
                    let base = hdr.ack_nr.wrapping_add(2);
                    for (byte_i, &b) in sack_mask.iter().enumerate() {
                        for bit in 0..8usize {
                            if (b & (1 << bit)) != 0 {
                                let seq = base.wrapping_add((byte_i * 8 + bit) as u16);
                                if let Some(pkt) = conn.in_flight.remove(&seq) {
                                    conn.flight_bytes = conn.flight_bytes.saturating_sub(pkt.payload.len());
                                    newly_acked_bytes = newly_acked_bytes.saturating_add(pkt.payload.len());
                                }
                            }
                        }
                    }
                }
                if newly_acked_bytes > 0 {
                    conn.dup_ack_count = 0;
                    conn.ledbat_on_ack(newly_acked_bytes, hdr.timestamp_diff_us, now);
                } else if !conn.in_flight.is_empty() && hdr.pkt_type == ST_STATE {
                    if conn.dup_ack_nr == hdr.ack_nr {
                        conn.dup_ack_count = conn.dup_ack_count.saturating_add(1);
                        if conn.dup_ack_count == 3 {
                            conn.cwnd = (conn.cwnd / 2).max(MIN_CWND);
                            let next_seq = hdr.ack_nr.wrapping_add(1);
                            let resend = conn.in_flight.get(&next_seq).map(|p| {
                                (p.pkt_type, p.seq_nr, p.payload.clone())
                            });
                            if let Some((pt, sn, pl)) = resend {
                                let raw_pkt = conn.make_packet(pt, sn, &pl, origin, false);
                                let _ = sock.send_to(&raw_pkt, conn.addr).await;
                                if let Some(p) = conn.in_flight.get_mut(&next_seq) {
                                    p.last_sent = now;
                                    p.retransmits += 1;
                                }
                            }
                        }
                    } else {
                        conn.dup_ack_nr = hdr.ack_nr;
                        conn.dup_ack_count = 1;
                    }
                }

                if conn.phase == ConnPhase::SynSent && hdr.pkt_type == ST_STATE {
                    conn.phase = ConnPhase::Connected;
                    conn.ack_nr = hdr.seq_nr;
                    if let (Some(reply), Some(stream)) = (conn.connect_reply.take(), conn.pending_stream.take()) {
                        let _ = reply.send(Ok(stream));
                    }
                }

                if matches!(hdr.pkt_type, ST_DATA | ST_FIN) {
                    if hdr.pkt_type == ST_FIN {
                        conn.fin_seq = Some(hdr.seq_nr);
                    }
                    let expected = conn.ack_nr.wrapping_add(1);
                    if !seq_lt(hdr.seq_nr, expected) {
                        if !payload.is_empty() && conn.recv_ooo.len() < 512 {
                            conn.recv_ooo
                                .entry(hdr.seq_nr)
                                .or_insert_with(|| Bytes::copy_from_slice(payload));
                        }
                        if hdr.seq_nr == expected {
                            // Deliver contiguous in-order segments.
                            loop {
                                let next = conn.ack_nr.wrapping_add(1);
                                if let Some(seg) = conn.recv_ooo.remove(&next) {
                                    conn.ack_nr = next;
                                    let _ = conn.read_tx.try_send(seg);
                                } else if conn.fin_seq == Some(next) && !conn.fin_received {
                                    conn.ack_nr = next;
                                    conn.fin_received = true;
                                    let _ = conn.read_tx.try_send(Bytes::new());
                                    break;
                                } else {
                                    break;
                                }
                            }
                        } else if hdr.pkt_type == ST_FIN && conn.recv_ooo.is_empty() && !conn.fin_received {
                            conn.ack_nr = hdr.seq_nr;
                            conn.fin_received = true;
                            let _ = conn.read_tx.try_send(Bytes::new());
                        }
                    }
                    let state_pkt = conn.make_packet(ST_STATE, conn.seq_nr, &[], origin, true);
                    let _ = sock.send_to(&state_pkt, peer_addr).await;
                }

                flush_send_queue(&sock, conn, origin, now).await;
                if conn.fin_received && conn.fin_sent && conn.in_flight.is_empty() {
                    conns.remove(&key);
                }
            }
            _ = tick.tick() => {
                let now = Instant::now();
                let mut stale = Vec::new();
                for (&key, conn) in conns.iter_mut() {
                    let rto = conn.rto();
                    if now.saturating_duration_since(conn.last_activity) > Duration::from_secs(90)
                        || conn.in_flight.values().any(|p| p.retransmits >= 5)
                    {
                        stale.push(key);
                        continue;
                    }
                    let resend_seqs: Vec<u16> = conn
                        .in_flight
                        .iter()
                        .filter(|(_, p)| now.saturating_duration_since(p.last_sent) >= rto)
                        .take(4)
                        .map(|(&s, _)| s)
                        .collect();
                    if !resend_seqs.is_empty() {
                        conn.cwnd = MIN_CWND;
                        for seq in resend_seqs {
                            let info = conn.in_flight.get(&seq).map(|p| {
                                (p.pkt_type, p.seq_nr, p.payload.clone())
                            });
                            if let Some((pt, sn, pl)) = info {
                                let raw = if pt == ST_SYN {
                                    UtpHeader {
                                        pkt_type: ST_SYN,
                                        version: UTP_VERSION,
                                        extension: EXT_NONE,
                                        connection_id: conn.conn_id_recv,
                                        timestamp_us: now_us(origin),
                                        timestamp_diff_us: 0,
                                        wnd_size: RECV_WINDOW_BYTES,
                                        seq_nr: 1,
                                        ack_nr: 0,
                                    }.encode().to_vec()
                                } else {
                                    conn.make_packet(pt, sn, &pl, origin, false)
                                };
                                let _ = sock.send_to(&raw, conn.addr).await;
                                if let Some(p) = conn.in_flight.get_mut(&seq) {
                                    p.last_sent = now;
                                    p.retransmits += 1;
                                }
                            }
                        }
                    }
                    flush_send_queue(&sock, conn, origin, now).await;
                }
                for key in stale {
                    if let Some(mut conn) = conns.remove(&key) {
                        if let Some(reply) = conn.connect_reply.take() {
                            let _ = reply.send(Err(MonarrError::Network("uTP handshake timed out".into())));
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn utp_header_and_sack_roundtrip() {
        let hdr = UtpHeader {
            pkt_type: ST_DATA,
            version: UTP_VERSION,
            extension: EXT_SACK,
            connection_id: 0x1234,
            timestamp_us: 99_001,
            timestamp_diff_us: 42_000,
            wnd_size: 256 * 1024,
            seq_nr: 77,
            ack_nr: 75,
        };
        let mut raw = hdr.encode().to_vec();
        raw.extend_from_slice(&[EXT_NONE, 4, 0b0000_0101, 0, 0, 0]);
        raw.extend_from_slice(b"payload");
        let (dec, sack, body) = UtpHeader::decode(&raw).unwrap();
        assert_eq!(dec, hdr);
        assert_eq!(sack, Some(vec![0b0000_0101, 0, 0, 0]));
        assert_eq!(body, b"payload");
        assert!(seq_lt(65535, 1));
        assert!(seq_le(10, 10));
    }

    #[tokio::test]
    async fn utp_loopback_handshake_stream_and_fin() {
        let cancel = CancellationToken::new();
        let srv = UtpSocket::bind("127.0.0.1:0".parse().unwrap(), None, cancel.clone()).unwrap();
        let srv_addr = srv.local_addr();
        let cli = UtpSocket::bind("127.0.0.1:0".parse().unwrap(), None, cancel.clone()).unwrap();

        let payload = vec![0xA5u8; 64 * 1024];
        let payload_c = payload.clone();

        let srv_task = tokio::spawn(async move {
            let (mut s, _) = srv.accept().await.unwrap();
            let mut got = vec![0u8; payload_c.len()];
            s.read_exact(&mut got).await.unwrap();
            assert_eq!(got, payload_c);
            s.write_all(b"utp-ack-ok").await.unwrap();
            s.shutdown().await.unwrap();
        });

        let mut c = cli
            .connect(srv_addr, Duration::from_secs(3))
            .await
            .unwrap();
        c.write_all(&payload).await.unwrap();
        c.shutdown().await.unwrap();

        let mut ack = Vec::new();
        c.read_to_end(&mut ack).await.unwrap();
        assert_eq!(&ack, b"utp-ack-ok");

        srv_task.await.unwrap();
        cancel.cancel();
    }
}
