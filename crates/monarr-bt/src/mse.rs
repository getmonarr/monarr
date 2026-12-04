use bytes::{Buf, BytesMut};
use monarr_core::config::MseMode;
use monarr_core::{MonarrError, Result};
use rand::Rng;
use sha1::{Digest, Sha1};
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

/// Oakley Group 1 / MSE-PE 768-bit MODP prime (RFC 2409 Section 6.1), big-endian.
const DH_PRIME_BE: [u8; 96] = [
    0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xC9, 0x0F, 0xDA, 0xA2, 0x21, 0x68, 0xC2, 0x34,
    0xC4, 0xC6, 0x62, 0x8B, 0x80, 0xDC, 0x1C, 0xD1, 0x29, 0x02, 0x4E, 0x08, 0x8A, 0x67, 0xCC, 0x74,
    0x02, 0x0B, 0xBE, 0xA6, 0x3B, 0x13, 0x9B, 0x22, 0x51, 0x4A, 0x08, 0x79, 0x8E, 0x34, 0x04, 0xDD,
    0xEF, 0x95, 0x19, 0xB3, 0xCD, 0x3A, 0x43, 0x1B, 0x30, 0x2B, 0x0A, 0x6D, 0xF2, 0x5F, 0x14, 0x37,
    0x4F, 0xE1, 0x35, 0x6D, 0x6D, 0x51, 0xC2, 0x45, 0xE4, 0x85, 0xB5, 0x76, 0x62, 0x5E, 0x7E, 0xC6,
    0xF4, 0x4C, 0x42, 0xE9, 0xA6, 0x3A, 0x36, 0x21, 0x00, 0x00, 0x00, 0x00, 0x00, 0x09, 0x05, 0x63,
];

const VC: [u8; 8] = [0u8; 8];
pub const CRYPTO_PLAIN: u32 = 0x0000_0001;
pub const CRYPTO_RC4: u32 = 0x0000_0002;
const MAX_PAD_SCAN: usize = 512;

/// 768-bit unsigned integer stored as 12 little-endian 64-bit limbs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct U768([u64; 12]);

impl U768 {
    fn from_be_bytes(bytes: &[u8; 96]) -> Self {
        let mut limbs = [0u64; 12];
        for (i, limb) in limbs.iter_mut().enumerate() {
            let start = (11 - i) * 8;
            let mut arr = [0u8; 8];
            arr.copy_from_slice(&bytes[start..start + 8]);
            *limb = u64::from_be_bytes(arr);
        }
        Self(limbs)
    }

    fn to_be_bytes(self) -> [u8; 96] {
        let mut out = [0u8; 96];
        for i in 0..12 {
            let start = (11 - i) * 8;
            out[start..start + 8].copy_from_slice(&self.0[i].to_be_bytes());
        }
        out
    }

    fn one() -> Self {
        let mut l = [0u64; 12];
        l[0] = 1;
        Self(l)
    }

    fn two() -> Self {
        let mut l = [0u64; 12];
        l[0] = 2;
        Self(l)
    }
}

fn mod_reduce_1536_by_p(prod: &[u64; 24], prime: &U768) -> U768 {
    let mut rem = [0u64; 13];
    for limb_idx in (0..24).rev() {
        let word = prod[limb_idx];
        for bit in (0..64).rev() {
            let mut carry = (word >> bit) & 1;
            for r in &mut rem {
                let next_carry = *r >> 63;
                *r = (*r << 1) | carry;
                carry = next_carry;
            }
            // Compare rem[0..13] >= prime[0..12]
            let mut ge = rem[12] > 0;
            if !ge {
                ge = true;
                for i in (0..12).rev() {
                    if rem[i] > prime.0[i] {
                        ge = true;
                        break;
                    } else if rem[i] < prime.0[i] {
                        ge = false;
                        break;
                    }
                }
            }
            if ge {
                let mut borrow = 0u64;
                for (r, &p_limb) in rem.iter_mut().take(12).zip(prime.0.iter()) {
                    let rhs = (p_limb as u128) + (borrow as u128);
                    let lhs = *r as u128;
                    if lhs >= rhs {
                        *r = (lhs - rhs) as u64;
                        borrow = 0;
                    } else {
                        *r = ((1u128 << 64) + lhs - rhs) as u64;
                        borrow = 1;
                    }
                }
                rem[12] = rem[12].wrapping_sub(borrow);
            }
        }
    }
    let mut out = [0u64; 12];
    out.copy_from_slice(&rem[..12]);
    U768(out)
}

fn mul_mod_p(a: &U768, b: &U768, prime: &U768) -> U768 {
    let mut prod = [0u64; 24];
    for i in 0..12 {
        let mut carry = 0u128;
        for j in 0..12 {
            let acc = (prod[i + j] as u128) + (a.0[i] as u128) * (b.0[j] as u128) + carry;
            prod[i + j] = acc as u64;
            carry = acc >> 64;
        }
        prod[i + 12] = (prod[i + 12] as u128 + carry) as u64;
    }
    mod_reduce_1536_by_p(&prod, prime)
}

/// Compute `base^exp mod P` where `P` is the 768-bit MSE Oakley Group 1 prime.
pub fn modpow_p(base_be: &[u8; 96], exp_be: &[u8]) -> [u8; 96] {
    let prime = U768::from_be_bytes(&DH_PRIME_BE);
    let base = U768::from_be_bytes(base_be);
    let mut res = U768::one();
    for &byte in exp_be {
        for bit in (0..8).rev() {
            res = mul_mod_p(&res, &res, &prime);
            if ((byte >> bit) & 1) != 0 {
                res = mul_mod_p(&res, &base, &prime);
            }
        }
    }
    res.to_be_bytes()
}

fn dh_generator_be() -> [u8; 96] {
    U768::two().to_be_bytes()
}

fn generate_dh_keypair() -> ([u8; 20], [u8; 96]) {
    let mut priv_key = [0u8; 20];
    rand::thread_rng().fill(&mut priv_key);
    priv_key[0] |= 0x01; // Ensure non-trivial exponent
    let pub_key = modpow_p(&dh_generator_be(), &priv_key);
    (priv_key, pub_key)
}

fn sha1_tagged(tag: &[u8], s: &[u8; 96], skey: &[u8; 20]) -> [u8; 20] {
    let mut h = Sha1::new();
    h.update(tag);
    h.update(s);
    h.update(skey);
    h.finalize().into()
}

fn sha1_two(tag: &[u8], tail: &[u8]) -> [u8; 20] {
    let mut h = Sha1::new();
    h.update(tag);
    h.update(tail);
    h.finalize().into()
}

#[derive(Clone, Debug)]
pub struct Rc4 {
    s: [u8; 256],
    i: u8,
    j: u8,
}

impl Rc4 {
    /// Initialize RC4 from `key` and discard the first 1024 keystream bytes (per MSE spec).
    pub fn new_mse(key: &[u8]) -> Self {
        let mut s = [0u8; 256];
        for (idx, slot) in s.iter_mut().enumerate() {
            *slot = idx as u8;
        }
        let mut j: u8 = 0;
        for i in 0..256 {
            j = j.wrapping_add(s[i]).wrapping_add(key[i % key.len()]);
            s.swap(i, j as usize);
        }
        let mut rc4 = Self { s, i: 0, j: 0 };
        let mut discard = [0u8; 1024];
        rc4.apply_keystream(&mut discard);
        rc4
    }

    pub fn apply_keystream(&mut self, buf: &mut [u8]) {
        for b in buf.iter_mut() {
            self.i = self.i.wrapping_add(1);
            self.j = self.j.wrapping_add(self.s[self.i as usize]);
            self.s.swap(self.i as usize, self.j as usize);
            let k = self.s[self.s[self.i as usize].wrapping_add(self.s[self.j as usize]) as usize];
            *b ^= k;
        }
    }
}

/// Trait enabling lock-free full-duplex read/write splitting for underlying transports.
pub trait SplitIo: AsyncRead + AsyncWrite + Unpin + Send + 'static {
    type ReadHalf: AsyncRead + Unpin + Send + 'static;
    type WriteHalf: AsyncWrite + Unpin + Send + 'static;
    fn into_halves(self) -> (Self::ReadHalf, Self::WriteHalf);
}

impl SplitIo for tokio::net::TcpStream {
    type ReadHalf = tokio::net::tcp::OwnedReadHalf;
    type WriteHalf = tokio::net::tcp::OwnedWriteHalf;

    fn into_halves(self) -> (Self::ReadHalf, Self::WriteHalf) {
        self.into_split()
    }
}

/// Transport stream supporting plaintext passthrough, prefixed plaintext (MSE `0x01`),
/// and full RC4 stream encryption (MSE `0x02`).
pub enum PeerStream<S> {
    Plain(S),
    Prefixed {
        inner: S,
        read_buf: BytesMut,
    },
    Rc4 {
        inner: S,
        read_buf: BytesMut,
        rx_rc4: Box<Rc4>,
        tx_rc4: Box<Rc4>,
        tx_scratch: Vec<u8>,
        tx_sent: usize,
        tx_plain_len: usize,
    },
}

pub enum PeerReadHalf<R> {
    Plain(R),
    Prefixed { inner: R, read_buf: BytesMut },
    Rc4 {
        inner: R,
        read_buf: BytesMut,
        rx_rc4: Box<Rc4>,
    },
}

pub enum PeerWriteHalf<W> {
    Plain(W),
    Rc4 {
        inner: W,
        tx_rc4: Box<Rc4>,
        tx_scratch: Vec<u8>,
        tx_sent: usize,
        tx_plain_len: usize,
    },
}

impl<S: SplitIo> PeerStream<S> {
    pub fn is_rc4(&self) -> bool {
        matches!(self, Self::Rc4 { .. })
    }

    pub fn into_halves(self) -> (PeerReadHalf<S::ReadHalf>, PeerWriteHalf<S::WriteHalf>) {
        match self {
            Self::Plain(s) => {
                let (r, w) = s.into_halves();
                (PeerReadHalf::Plain(r), PeerWriteHalf::Plain(w))
            }
            Self::Prefixed { inner, read_buf } => {
                let (r, w) = inner.into_halves();
                (
                    PeerReadHalf::Prefixed { inner: r, read_buf },
                    PeerWriteHalf::Plain(w),
                )
            }
            Self::Rc4 {
                inner,
                read_buf,
                rx_rc4,
                tx_rc4,
                tx_scratch,
                tx_sent,
                tx_plain_len,
            } => {
                let (r, w) = inner.into_halves();
                (
                    PeerReadHalf::Rc4 {
                        inner: r,
                        read_buf,
                        rx_rc4,
                    },
                    PeerWriteHalf::Rc4 {
                        inner: w,
                        tx_rc4,
                        tx_scratch,
                        tx_sent,
                        tx_plain_len,
                    },
                )
            }
        }
    }
}

fn poll_read_prefixed<R: AsyncRead + Unpin>(
    inner: &mut R,
    read_buf: &mut BytesMut,
    cx: &mut Context<'_>,
    buf: &mut ReadBuf<'_>,
) -> Poll<io::Result<()>> {
    if !read_buf.is_empty() {
        let take = read_buf.len().min(buf.remaining());
        buf.put_slice(&read_buf[..take]);
        read_buf.advance(take);
        return Poll::Ready(Ok(()));
    }
    Pin::new(inner).poll_read(cx, buf)
}

fn poll_read_rc4<R: AsyncRead + Unpin>(
    inner: &mut R,
    read_buf: &mut BytesMut,
    rx_rc4: &mut Rc4,
    cx: &mut Context<'_>,
    buf: &mut ReadBuf<'_>,
) -> Poll<io::Result<()>> {
    if !read_buf.is_empty() {
        let take = read_buf.len().min(buf.remaining());
        buf.put_slice(&read_buf[..take]);
        read_buf.advance(take);
        return Poll::Ready(Ok(()));
    }
    let before = buf.filled().len();
    match Pin::new(inner).poll_read(cx, buf) {
        Poll::Ready(Ok(())) => {
            let after = buf.filled().len();
            if after > before {
                rx_rc4.apply_keystream(&mut buf.filled_mut()[before..after]);
            }
            Poll::Ready(Ok(()))
        }
        other => other,
    }
}

/// Encrypt at most 32 KiB into `tx_scratch` once per pending slice so `Poll::Pending`
/// retries never advance RC4 twice.
fn poll_write_rc4<W: AsyncWrite + Unpin>(
    inner: &mut W,
    tx_rc4: &mut Rc4,
    tx_scratch: &mut Vec<u8>,
    tx_sent: &mut usize,
    tx_plain_len: &mut usize,
    cx: &mut Context<'_>,
    buf: &[u8],
) -> Poll<io::Result<usize>> {
    if buf.is_empty() {
        return Poll::Ready(Ok(0));
    }
    if *tx_plain_len == 0 {
        let take = buf.len().min(32 * 1024);
        tx_scratch.clear();
        tx_scratch.extend_from_slice(&buf[..take]);
        tx_rc4.apply_keystream(tx_scratch);
        *tx_sent = 0;
        *tx_plain_len = take;
    }
    while *tx_sent < *tx_plain_len {
        match Pin::new(&mut *inner).poll_write(cx, &tx_scratch[*tx_sent..*tx_plain_len]) {
            Poll::Ready(Ok(0)) => {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "failed to write encrypted bytes",
                )));
            }
            Poll::Ready(Ok(n)) => {
                *tx_sent += n;
            }
            Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
            Poll::Pending => return Poll::Pending,
        }
    }
    let committed = *tx_plain_len;
    *tx_plain_len = 0;
    *tx_sent = 0;
    Poll::Ready(Ok(committed))
}

impl<S: AsyncRead + Unpin> AsyncRead for PeerStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(inner) => Pin::new(inner).poll_read(cx, buf),
            Self::Prefixed { inner, read_buf } => poll_read_prefixed(inner, read_buf, cx, buf),
            Self::Rc4 {
                inner,
                read_buf,
                rx_rc4,
                ..
            } => poll_read_rc4(inner, read_buf, rx_rc4, cx, buf),
        }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PeerStream<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(inner) | Self::Prefixed { inner, .. } => {
                Pin::new(inner).poll_write(cx, buf)
            }
            Self::Rc4 {
                inner,
                tx_rc4,
                tx_scratch,
                tx_sent,
                tx_plain_len,
                ..
            } => poll_write_rc4(inner, tx_rc4, tx_scratch, tx_sent, tx_plain_len, cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(inner) | Self::Prefixed { inner, .. } | Self::Rc4 { inner, .. } => {
                Pin::new(inner).poll_flush(cx)
            }
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(inner) | Self::Prefixed { inner, .. } | Self::Rc4 { inner, .. } => {
                Pin::new(inner).poll_shutdown(cx)
            }
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for PeerReadHalf<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(inner) => Pin::new(inner).poll_read(cx, buf),
            Self::Prefixed { inner, read_buf } => poll_read_prefixed(inner, read_buf, cx, buf),
            Self::Rc4 {
                inner,
                read_buf,
                rx_rc4,
            } => poll_read_rc4(inner, read_buf, rx_rc4, cx, buf),
        }
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for PeerWriteHalf<W> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(inner) => Pin::new(inner).poll_write(cx, buf),
            Self::Rc4 {
                inner,
                tx_rc4,
                tx_scratch,
                tx_sent,
                tx_plain_len,
            } => poll_write_rc4(inner, tx_rc4, tx_scratch, tx_sent, tx_plain_len, cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(inner) | Self::Rc4 { inner, .. } => Pin::new(inner).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(inner) | Self::Rc4 { inner, .. } => Pin::new(inner).poll_shutdown(cx),
        }
    }
}

async fn read_into_buf_until<S: AsyncRead + Unpin>(
    stream: &mut S,
    buf: &mut BytesMut,
    target_len: usize,
) -> Result<()> {
    let mut tmp = [0u8; 256];
    while buf.len() < target_len {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Err(MonarrError::Network("unexpected EOF during MSE handshake".into()));
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    Ok(())
}

/// Initiate an outbound MSE/PE handshake, optionally piggybacking `initial_payload` (e.g. BitTorrent Handshake).
pub async fn mse_initiate<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    info_hash: [u8; 20],
    mode: MseMode,
    initial_payload: &[u8],
) -> Result<PeerStream<S>> {
    if mode == MseMode::Disabled {
        if !initial_payload.is_empty() {
            stream.write_all(initial_payload).await?;
            stream.flush().await?;
        }
        return Ok(PeerStream::Plain(stream));
    }

    let (xa, pub_a) = generate_dh_keypair();
    let pad_a_len = rand::thread_rng().gen_range(0usize..=32);
    let mut msg1 = Vec::with_capacity(96 + pad_a_len);
    msg1.extend_from_slice(&pub_a);
    if pad_a_len > 0 {
        let mut pad = vec![0u8; pad_a_len];
        rand::thread_rng().fill(&mut pad[..]);
        msg1.extend_from_slice(&pad);
    }
    stream.write_all(&msg1).await?;
    stream.flush().await?;

    let mut read_buf = BytesMut::with_capacity(512);
    read_into_buf_until(&mut stream, &mut read_buf, 96).await?;
    let mut pub_b = [0u8; 96];
    pub_b.copy_from_slice(&read_buf[..96]);
    read_buf.advance(96);

    let shared_s = modpow_p(&pub_b, &xa);
    let key_a = sha1_tagged(b"keyA", &shared_s, &info_hash);
    let key_b = sha1_tagged(b"keyB", &shared_s, &info_hash);
    let mut tx_rc4 = Rc4::new_mse(&key_a);
    let mut rx_rc4 = Rc4::new_mse(&key_b);

    let req1 = sha1_two(b"req1", &shared_s);
    let req2 = sha1_two(b"req2", &info_hash);
    let req3 = sha1_two(b"req3", &shared_s);
    let mut req2_xor_req3 = [0u8; 20];
    for i in 0..20 {
        req2_xor_req3[i] = req2[i] ^ req3[i];
    }

    let crypto_provide = match mode {
        MseMode::RequireEncrypted => CRYPTO_RC4,
        MseMode::PreferHeaderOnly | MseMode::PreferEncrypted => CRYPTO_PLAIN | CRYPTO_RC4,
        MseMode::Disabled => unreachable!(),
    };
    let ia_len = u16::try_from(initial_payload.len())
        .map_err(|_| MonarrError::Parse("MSE initial payload too large".into()))?;

    let mut enc_tail = Vec::with_capacity(16 + initial_payload.len());
    enc_tail.extend_from_slice(&VC);
    enc_tail.extend_from_slice(&crypto_provide.to_be_bytes());
    enc_tail.extend_from_slice(&0u16.to_be_bytes()); // len(PadC) = 0
    enc_tail.extend_from_slice(&ia_len.to_be_bytes());
    enc_tail.extend_from_slice(initial_payload);
    tx_rc4.apply_keystream(&mut enc_tail);

    let mut msg3 = Vec::with_capacity(40 + enc_tail.len());
    msg3.extend_from_slice(&req1);
    msg3.extend_from_slice(&req2_xor_req3);
    msg3.extend_from_slice(&enc_tail);
    stream.write_all(&msg3).await?;
    stream.flush().await?;

    // Compute target ENCRYPT_B(VC) (8 bytes) and scan past optional PadB (up to 512 bytes).
    let mut vc_probe = rx_rc4.clone();
    let mut expected_vc = VC;
    vc_probe.apply_keystream(&mut expected_vc);

    loop {
        if let Some(pos) = read_buf.windows(8).position(|w| w == expected_vc) {
            read_buf.advance(pos + 8);
            rx_rc4 = vc_probe;
            break;
        }
        if read_buf.len() > MAX_PAD_SCAN + 8 {
            return Err(MonarrError::Network("MSE sync ENCRYPT(VC) not found within PadB limit".into()));
        }
        let target = read_buf.len() + 1;
        read_into_buf_until(&mut stream, &mut read_buf, target).await?;
    }

    read_into_buf_until(&mut stream, &mut read_buf, 6).await?;
    let mut sel_hdr = [0u8; 6];
    sel_hdr.copy_from_slice(&read_buf[..6]);
    read_buf.advance(6);
    rx_rc4.apply_keystream(&mut sel_hdr);

    let crypto_select = u32::from_be_bytes([sel_hdr[0], sel_hdr[1], sel_hdr[2], sel_hdr[3]]);
    let pad_d_len = u16::from_be_bytes([sel_hdr[4], sel_hdr[5]]) as usize;
    if pad_d_len > MAX_PAD_SCAN {
        return Err(MonarrError::Network("MSE PadD exceeds 512 bytes".into()));
    }
    if pad_d_len > 0 {
        read_into_buf_until(&mut stream, &mut read_buf, pad_d_len).await?;
        let mut pad_d = vec![0u8; pad_d_len];
        pad_d.copy_from_slice(&read_buf[..pad_d_len]);
        read_buf.advance(pad_d_len);
        rx_rc4.apply_keystream(&mut pad_d);
    }

    if (crypto_select & crypto_provide) == 0 {
        return Err(MonarrError::Policy(format!(
            "MSE peer selected unsupported cipher {crypto_select:#x}"
        )));
    }
    if (crypto_select & CRYPTO_PLAIN) != 0 && mode != MseMode::RequireEncrypted {
        Ok(PeerStream::Prefixed {
            inner: stream,
            read_buf,
        })
    } else if (crypto_select & CRYPTO_RC4) != 0 {
        // Any bytes already buffered beyond PadD belong to the encrypted RC4 payload.
        if !read_buf.is_empty() {
            rx_rc4.apply_keystream(&mut read_buf);
        }
        Ok(PeerStream::Rc4 {
            inner: stream,
            read_buf,
            rx_rc4: Box::new(rx_rc4),
            tx_rc4: Box::new(tx_rc4),
            tx_scratch: Vec::new(),
            tx_sent: 0,
            tx_plain_len: 0,
        })
    } else {
        Err(MonarrError::Policy("MSE negotiation produced invalid cipher".into()))
    }
}

/// Accept an inbound connection, auto-detecting plaintext (`0x13`) vs MSE/PE DH handshake.
pub async fn mse_accept_or_plain<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    known_hashes: &[[u8; 20]],
    mode: MseMode,
) -> Result<(PeerStream<S>, Option<[u8; 20]>)> {
    let mut first = [0u8; 1];
    stream.read_exact(&mut first).await?;

    if first[0] == 0x13 {
        if mode == MseMode::RequireEncrypted {
            return Err(MonarrError::Policy(
                "MSE RequireEncrypted rejected plaintext BitTorrent handshake".into(),
            ));
        }
        let mut read_buf = BytesMut::with_capacity(68);
        read_buf.extend_from_slice(&first);
        return Ok((PeerStream::Prefixed { inner: stream, read_buf }, None));
    }

    if mode == MseMode::Disabled {
        return Err(MonarrError::Policy(
            "MSE disabled: rejected non-plaintext inbound handshake".into(),
        ));
    }

    let mut pub_a = [0u8; 96];
    pub_a[0] = first[0];
    stream.read_exact(&mut pub_a[1..]).await?;

    let (xb, pub_b) = generate_dh_keypair();
    let pad_b_len = rand::thread_rng().gen_range(0usize..=16);
    let mut msg2 = Vec::with_capacity(96 + pad_b_len);
    msg2.extend_from_slice(&pub_b);
    if pad_b_len > 0 {
        let mut pad = vec![0u8; pad_b_len];
        rand::thread_rng().fill(&mut pad[..]);
        msg2.extend_from_slice(&pad);
    }
    stream.write_all(&msg2).await?;
    stream.flush().await?;

    let shared_s = modpow_p(&pub_a, &xb);
    let expected_req1 = sha1_two(b"req1", &shared_s);
    let req3 = sha1_two(b"req3", &shared_s);

    let mut read_buf = BytesMut::with_capacity(512);
    loop {
        if let Some(pos) = read_buf.windows(20).position(|w| w == expected_req1) {
            read_buf.advance(pos + 20);
            break;
        }
        if read_buf.len() > MAX_PAD_SCAN + 20 {
            return Err(MonarrError::Network(
                "MSE inbound REQ1 not found within PadA limit".into(),
            ));
        }
        let target = read_buf.len() + 1;
        read_into_buf_until(&mut stream, &mut read_buf, target).await?;
    }

    read_into_buf_until(&mut stream, &mut read_buf, 20).await?;
    let mut req2_xor_req3 = [0u8; 20];
    req2_xor_req3.copy_from_slice(&read_buf[..20]);
    read_buf.advance(20);

    let mut req2_target = [0u8; 20];
    for i in 0..20 {
        req2_target[i] = req2_xor_req3[i] ^ req3[i];
    }
    let matched_hash = known_hashes
        .iter()
        .copied()
        .find(|ih| sha1_two(b"req2", ih) == req2_target)
        .ok_or_else(|| {
            MonarrError::Policy("MSE inbound SKEY did not match any active info_hash".into())
        })?;

    let key_a = sha1_tagged(b"keyA", &shared_s, &matched_hash);
    let key_b = sha1_tagged(b"keyB", &shared_s, &matched_hash);
    let mut rx_rc4 = Rc4::new_mse(&key_a);
    let mut tx_rc4 = Rc4::new_mse(&key_b);

    read_into_buf_until(&mut stream, &mut read_buf, 14).await?;
    let mut hdr = [0u8; 14];
    hdr.copy_from_slice(&read_buf[..14]);
    read_buf.advance(14);
    rx_rc4.apply_keystream(&mut hdr);

    if hdr[..8] != VC {
        return Err(MonarrError::Network("MSE inbound VC verification failed".into()));
    }
    let crypto_provide = u32::from_be_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
    let pad_c_len = u16::from_be_bytes([hdr[12], hdr[13]]) as usize;
    if pad_c_len > MAX_PAD_SCAN {
        return Err(MonarrError::Network("MSE inbound PadC exceeds 512 bytes".into()));
    }
    if pad_c_len > 0 {
        read_into_buf_until(&mut stream, &mut read_buf, pad_c_len).await?;
        let mut pad_c = vec![0u8; pad_c_len];
        pad_c.copy_from_slice(&read_buf[..pad_c_len]);
        read_buf.advance(pad_c_len);
        rx_rc4.apply_keystream(&mut pad_c);
    }

    read_into_buf_until(&mut stream, &mut read_buf, 2).await?;
    let mut ia_len_buf = [0u8; 2];
    ia_len_buf.copy_from_slice(&read_buf[..2]);
    read_buf.advance(2);
    rx_rc4.apply_keystream(&mut ia_len_buf);
    let ia_len = u16::from_be_bytes(ia_len_buf) as usize;
    if ia_len > 4096 {
        return Err(MonarrError::Network("MSE inbound IA exceeds 4096 bytes".into()));
    }
    let mut ia_plain = BytesMut::new();
    if ia_len > 0 {
        read_into_buf_until(&mut stream, &mut read_buf, ia_len).await?;
        let mut tmp = read_buf.split_to(ia_len);
        rx_rc4.apply_keystream(&mut tmp);
        ia_plain = tmp;
    }

    let crypto_select = match mode {
        MseMode::PreferHeaderOnly => {
            if (crypto_provide & CRYPTO_PLAIN) != 0 {
                CRYPTO_PLAIN
            } else if (crypto_provide & CRYPTO_RC4) != 0 {
                CRYPTO_RC4
            } else {
                return Err(MonarrError::Policy("MSE inbound offered no supported cipher".into()));
            }
        }
        MseMode::PreferEncrypted => {
            if (crypto_provide & CRYPTO_RC4) != 0 {
                CRYPTO_RC4
            } else if (crypto_provide & CRYPTO_PLAIN) != 0 {
                CRYPTO_PLAIN
            } else {
                return Err(MonarrError::Policy("MSE inbound offered no supported cipher".into()));
            }
        }
        MseMode::RequireEncrypted => {
            if (crypto_provide & CRYPTO_RC4) != 0 {
                CRYPTO_RC4
            } else {
                return Err(MonarrError::Policy("MSE RequireEncrypted: remote refused RC4".into()));
            }
        }
        MseMode::Disabled => unreachable!(),
    };

    let mut reply = [0u8; 14];
    reply[..8].copy_from_slice(&VC);
    reply[8..12].copy_from_slice(&crypto_select.to_be_bytes());
    reply[12..14].copy_from_slice(&0u16.to_be_bytes()); // len(PadD) = 0
    tx_rc4.apply_keystream(&mut reply);
    stream.write_all(&reply).await?;
    stream.flush().await?;

    if crypto_select == CRYPTO_PLAIN {
        let mut combined = ia_plain;
        if !read_buf.is_empty() {
            combined.extend_from_slice(&read_buf);
        }
        Ok((
            PeerStream::Prefixed {
                inner: stream,
                read_buf: combined,
            },
            Some(matched_hash),
        ))
    } else {
        if !read_buf.is_empty() {
            rx_rc4.apply_keystream(&mut read_buf);
        }
        ia_plain.extend_from_slice(&read_buf);
        Ok((
            PeerStream::Rc4 {
                inner: stream,
                read_buf: ia_plain,
                rx_rc4: Box::new(rx_rc4),
                tx_rc4: Box::new(tx_rc4),
                tx_scratch: Vec::new(),
                tx_sent: 0,
                tx_plain_len: 0,
            },
            Some(matched_hash),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::{TcpListener, TcpStream};

    #[test]
    fn dh_768_shared_secret_matches_for_both_sides() {
        let g = dh_generator_be();
        let (xa, pub_a) = generate_dh_keypair();
        let (xb, pub_b) = generate_dh_keypair();
        assert_eq!(modpow_p(&g, &xa), pub_a);
        assert_eq!(modpow_p(&g, &xb), pub_b);
        let s_ab = modpow_p(&pub_b, &xa);
        let s_ba = modpow_p(&pub_a, &xb);
        assert_eq!(s_ab, s_ba);
    }

    #[test]
    fn rc4_roundtrip_with_partial_chunking() {
        let key = b"monarr_rc4_test_key";
        let mut enc = Rc4::new_mse(key);
        let mut dec = Rc4::new_mse(key);
        let msg = b"BitTorrent protocol MSE RC4 payload 0123456789abcdef";
        let mut cipher = msg.to_vec();
        enc.apply_keystream(&mut cipher[..7]);
        enc.apply_keystream(&mut cipher[7..19]);
        enc.apply_keystream(&mut cipher[19..]);
        dec.apply_keystream(&mut cipher);
        assert_eq!(&cipher[..], msg);
    }

    #[tokio::test]
    async fn mse_loopback_prefer_header_only_and_rc4_and_plaintext() {
        let info_hash = [0x42u8; 20];

        // 1) PreferHeaderOnly negotiates Prefixed plaintext after DH
        let l1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a1 = l1.local_addr().unwrap();
        let srv1 = tokio::spawn(async move {
            let (s, _) = l1.accept().await.unwrap();
            let (mut ps, ih) = mse_accept_or_plain(s, &[info_hash], MseMode::PreferHeaderOnly)
                .await
                .unwrap();
            assert_eq!(ih, Some(info_hash));
            assert!(!ps.is_rc4());
            let mut got = [0u8; 11];
            ps.read_exact(&mut got).await.unwrap();
            assert_eq!(&got, b"hello-plain");
            ps.write_all(b"ack").await.unwrap();
        });
        let c1 = TcpStream::connect(a1).await.unwrap();
        let mut cs1 = mse_initiate(c1, info_hash, MseMode::PreferHeaderOnly, b"hello-plain")
            .await
            .unwrap();
        assert!(!cs1.is_rc4());
        let mut ack = [0u8; 3];
        cs1.read_exact(&mut ack).await.unwrap();
        assert_eq!(&ack, b"ack");
        srv1.await.unwrap();

        // 2) RequireEncrypted forces full RC4
        let l2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a2 = l2.local_addr().unwrap();
        let srv2 = tokio::spawn(async move {
            let (s, _) = l2.accept().await.unwrap();
            let (mut ps, ih) = mse_accept_or_plain(s, &[info_hash], MseMode::RequireEncrypted)
                .await
                .unwrap();
            assert_eq!(ih, Some(info_hash));
            assert!(ps.is_rc4());
            let mut got = [0u8; 9];
            ps.read_exact(&mut got).await.unwrap();
            assert_eq!(&got, b"secret-v1");
            ps.write_all(b"encrypted-ok").await.unwrap();
        });
        let c2 = TcpStream::connect(a2).await.unwrap();
        let mut cs2 = mse_initiate(c2, info_hash, MseMode::RequireEncrypted, b"secret-v1")
            .await
            .unwrap();
        assert!(cs2.is_rc4());
        let mut resp = [0u8; 12];
        cs2.read_exact(&mut resp).await.unwrap();
        assert_eq!(&resp, b"encrypted-ok");
        srv2.await.unwrap();

        // 3) Inbound plaintext 0x13 rejected by RequireEncrypted, accepted by PreferHeaderOnly
        let l3 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a3 = l3.local_addr().unwrap();
        let srv3 = tokio::spawn(async move {
            let (s, _) = l3.accept().await.unwrap();
            assert!(mse_accept_or_plain(s, &[info_hash], MseMode::RequireEncrypted)
                .await
                .is_err());
        });
        let mut c3 = TcpStream::connect(a3).await.unwrap();
        c3.write_all(b"\x13BitTorrent protocol").await.unwrap();
        srv3.await.unwrap();
    }
}
