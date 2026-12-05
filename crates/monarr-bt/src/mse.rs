use monarr_core::config::EncryptionMode;
use monarr_core::{MonarrError, Result};
use rand::RngCore;
use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::atomic::{compiler_fence, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

/// MSE/PE 768-bit Diffie-Hellman prime `P` (96 bytes big-endian).
const DH_PRIME_BYTES: [u8; 96] = [
    0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xC9, 0x0F, 0xDA, 0xA2, 0x21, 0x68, 0xC2, 0x34,
    0xC4, 0xC6, 0x62, 0x8B, 0x80, 0xDC, 0x1C, 0xD1, 0x29, 0x02, 0x4E, 0x08, 0x8A, 0x67, 0xCC, 0x74,
    0x02, 0x0B, 0xBE, 0xA6, 0x3B, 0x13, 0x9B, 0x22, 0x51, 0x4A, 0x08, 0x79, 0x8E, 0x34, 0x04, 0xDD,
    0xEF, 0x95, 0x19, 0xB3, 0xCD, 0x3A, 0x43, 0x1B, 0x30, 0x2B, 0x0A, 0x6D, 0xF2, 0x5F, 0x14, 0x37,
    0x4F, 0xE1, 0x35, 0x6D, 0x6D, 0x51, 0xC2, 0x45, 0xE4, 0x85, 0xB5, 0x76, 0x62, 0x5E, 0x7E, 0xC6,
    0xF4, 0x4C, 0x42, 0xE9, 0xA6, 0x3A, 0x36, 0x21, 0x00, 0x00, 0x00, 0x00, 0x00, 0x09, 0x05, 0x63,
];

const CRYPTO_PLAIN: u32 = 0x01;
const CRYPTO_RC4: u32 = 0x02;
const MAX_PAD_LEN: usize = 512;
const SYNC_SCAN_LIMIT: usize = 620;

/// Fixed-size stack 768-bit unsigned integer (`[u64; 12]`, little-endian limbs) for `#![forbid(unsafe_code)]` DH.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct U768([u64; 12]);

impl U768 {
    pub const ZERO: Self = Self([0u64; 12]);
    pub const ONE: Self = Self([1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    pub const TWO: Self = Self([2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);

    pub fn from_be_bytes(bytes: &[u8; 96]) -> Self {
        let mut limbs = [0u64; 12];
        for (i, limb) in limbs.iter_mut().enumerate() {
            let start = (11 - i) * 8;
            *limb = u64::from_be_bytes([
                bytes[start],
                bytes[start + 1],
                bytes[start + 2],
                bytes[start + 3],
                bytes[start + 4],
                bytes[start + 5],
                bytes[start + 6],
                bytes[start + 7],
            ]);
        }
        Self(limbs)
    }

    pub fn to_be_bytes(self) -> [u8; 96] {
        let mut out = [0u8; 96];
        for i in 0..12 {
            let start = (11 - i) * 8;
            out[start..start + 8].copy_from_slice(&self.0[i].to_be_bytes());
        }
        out
    }

    fn cmp_val(&self, other: &Self) -> std::cmp::Ordering {
        for i in (0..12).rev() {
            match self.0[i].cmp(&other.0[i]) {
                std::cmp::Ordering::Equal => continue,
                ord => return ord,
            }
        }
        std::cmp::Ordering::Equal
    }

    fn bit(&self, idx: usize) -> bool {
        let limb = idx / 64;
        let shift = idx % 64;
        limb < 12 && ((self.0[limb] >> shift) & 1) == 1
    }

    fn add_raw(&self, rhs: &Self) -> (Self, bool) {
        let mut out = [0u64; 12];
        let mut carry = 0u128;
        for (i, limb) in out.iter_mut().enumerate() {
            let sum = u128::from(self.0[i]) + u128::from(rhs.0[i]) + carry;
            *limb = sum as u64;
            carry = sum >> 64;
        }
        (Self(out), carry != 0)
    }

    fn sub_raw(&self, rhs: &Self) -> Self {
        let mut out = [0u64; 12];
        let mut borrow = 0i128;
        for (i, limb) in out.iter_mut().enumerate() {
            let diff = i128::from(self.0[i]) - i128::from(rhs.0[i]) - borrow;
            if diff < 0 {
                *limb = (diff + (1i128 << 64)) as u64;
                borrow = 1;
            } else {
                *limb = diff as u64;
                borrow = 0;
            }
        }
        Self(out)
    }

    fn add_mod(&self, rhs: &Self, m: &Self) -> Self {
        let (sum, carry) = self.add_raw(rhs);
        if carry || sum.cmp_val(m) != std::cmp::Ordering::Less {
            sum.sub_raw(m)
        } else {
            sum
        }
    }

    pub fn mul_mod(&self, rhs: &Self, m: &Self) -> Self {
        let mut acc = Self::ZERO;
        let a = if self.cmp_val(m) != std::cmp::Ordering::Less {
            self.sub_raw(m)
        } else {
            *self
        };
        for bit in (0..768).rev() {
            acc = acc.add_mod(&acc, m);
            if rhs.bit(bit) {
                acc = acc.add_mod(&a, m);
            }
        }
        acc
    }

    pub fn mod_pow(&self, exp_be: &[u8], m: &Self) -> Self {
        let mut base = *self;
        while base.cmp_val(m) != std::cmp::Ordering::Less {
            base = base.sub_raw(m);
        }
        let mut result = Self::ONE;
        for &byte in exp_be {
            for bit in (0..8).rev() {
                result = result.mul_mod(&result, m);
                if ((byte >> bit) & 1) == 1 {
                    result = result.mul_mod(&base, m);
                }
            }
        }
        result
    }
}

pub fn dh_prime() -> U768 {
    U768::from_be_bytes(&DH_PRIME_BYTES)
}

pub fn dh_public_from_secret(secret: &[u8; 20]) -> [u8; 96] {
    let p = dh_prime();
    U768::TWO.mod_pow(secret, &p).to_be_bytes()
}

pub fn dh_shared_secret(peer_pub: &[u8; 96], secret: &[u8; 20]) -> [u8; 96] {
    let p = dh_prime();
    let y = U768::from_be_bytes(peer_pub);
    y.mod_pow(secret, &p).to_be_bytes()
}

pub fn compute_req2(info_hash: &[u8; 20]) -> [u8; 20] {
    let mut h = Sha1::new();
    h.update(b"req2");
    h.update(info_hash);
    h.finalize().into()
}

fn sha1_cat(parts: &[&[u8]]) -> [u8; 20] {
    let mut h = Sha1::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

/// Pure-Rust RC4 stream cipher discarding the initial 1024 keystream bytes (`RC4-drop1024`).
#[derive(Clone)]
pub struct Rc4Cipher {
    s: [u8; 256],
    i: u8,
    j: u8,
}

impl Rc4Cipher {
    pub fn new_drop1024(key: &[u8]) -> Self {
        let mut s = [0u8; 256];
        for (idx, slot) in s.iter_mut().enumerate() {
            *slot = idx as u8;
        }
        let mut j = 0u8;
        for i in 0..256 {
            j = j.wrapping_add(s[i]).wrapping_add(key[i % key.len()]);
            s.swap(i, j as usize);
        }
        let mut cipher = Self { s, i: 0, j: 0 };
        let mut discard = [0u8; 1024];
        cipher.apply(&mut discard);
        cipher
    }

    pub fn apply(&mut self, data: &mut [u8]) {
        for b in data.iter_mut() {
            self.i = self.i.wrapping_add(1);
            self.j = self.j.wrapping_add(self.s[self.i as usize]);
            self.s.swap(self.i as usize, self.j as usize);
            let k =
                self.s[(self.s[self.i as usize].wrapping_add(self.s[self.j as usize])) as usize];
            *b ^= k;
        }
    }
}

impl Drop for Rc4Cipher {
    fn drop(&mut self) {
        for b in &mut self.s {
            *b = 0;
        }
        self.i = 0;
        self.j = 0;
        compiler_fence(Ordering::SeqCst);
    }
}

/// Encrypted (or negotiated-plaintext) MSE/PE peer stream wrapper.
pub struct MseStream<S> {
    inner: S,
    rx_rc4: Option<Rc4Cipher>,
    tx_rc4: Option<Rc4Cipher>,
    initial_rx: Vec<u8>,
    initial_rx_pos: usize,
    tx_buf: Vec<u8>,
    tx_pos: usize,
}

impl<S> MseStream<S> {
    pub fn new(
        inner: S,
        rx_rc4: Option<Rc4Cipher>,
        tx_rc4: Option<Rc4Cipher>,
        initial_rx: Vec<u8>,
    ) -> Self {
        Self {
            inner,
            rx_rc4,
            tx_rc4,
            initial_rx,
            initial_rx_pos: 0,
            tx_buf: Vec::new(),
            tx_pos: 0,
        }
    }

    pub fn is_encrypted(&self) -> bool {
        self.rx_rc4.is_some() || self.tx_rc4.is_some()
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for MseStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.initial_rx_pos < self.initial_rx.len() {
            let rem = &self.initial_rx[self.initial_rx_pos..];
            let take = rem.len().min(buf.remaining());
            buf.put_slice(&rem[..take]);
            self.initial_rx_pos += take;
            if self.initial_rx_pos >= self.initial_rx.len() {
                self.initial_rx.clear();
                self.initial_rx.shrink_to_fit();
                self.initial_rx_pos = 0;
            }
            return Poll::Ready(Ok(()));
        }

        let before = buf.filled().len();
        let res = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &res {
            let after = buf.filled().len();
            if after > before {
                if let Some(ref mut rc4) = self.rx_rc4 {
                    rc4.apply(&mut buf.filled_mut()[before..after]);
                }
            }
        }
        res
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for MseStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if self.tx_rc4.is_none() && self.tx_pos >= self.tx_buf.len() {
            return Pin::new(&mut self.inner).poll_write(cx, buf);
        }

        while self.tx_pos < self.tx_buf.len() {
            let this = &mut *self;
            match Pin::new(&mut this.inner).poll_write(cx, &this.tx_buf[this.tx_pos..]) {
                Poll::Ready(Ok(0)) => {
                    return Poll::Ready(Err(std::io::Error::new(
                        std::io::ErrorKind::WriteZero,
                        "MSE inner write returned 0",
                    )));
                }
                Poll::Ready(Ok(n)) => {
                    this.tx_pos += n;
                    if this.tx_pos >= this.tx_buf.len() {
                        this.tx_buf.clear();
                        this.tx_pos = 0;
                    }
                }
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => return Poll::Pending,
            }
        }

        let take = buf.len().min(16 * 1024);
        if take == 0 {
            return Poll::Ready(Ok(0));
        }
        let this = &mut *self;
        this.tx_buf.clear();
        this.tx_pos = 0;
        this.tx_buf.extend_from_slice(&buf[..take]);
        if let Some(ref mut rc4) = this.tx_rc4 {
            rc4.apply(&mut this.tx_buf);
        }

        while self.tx_pos < self.tx_buf.len() {
            let this = &mut *self;
            match Pin::new(&mut this.inner).poll_write(cx, &this.tx_buf[this.tx_pos..]) {
                Poll::Ready(Ok(0)) => break,
                Poll::Ready(Ok(n)) => {
                    this.tx_pos += n;
                    if this.tx_pos >= this.tx_buf.len() {
                        this.tx_buf.clear();
                        this.tx_pos = 0;
                        break;
                    }
                }
                Poll::Ready(Err(e)) => {
                    this.tx_buf.clear();
                    this.tx_pos = 0;
                    return Poll::Ready(Err(e));
                }
                Poll::Pending => break,
            }
        }
        Poll::Ready(Ok(take))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        while self.tx_pos < self.tx_buf.len() {
            let this = &mut *self;
            match Pin::new(&mut this.inner).poll_write(cx, &this.tx_buf[this.tx_pos..]) {
                Poll::Ready(Ok(0)) => {
                    return Poll::Ready(Err(std::io::Error::new(
                        std::io::ErrorKind::WriteZero,
                        "MSE inner flush returned 0",
                    )));
                }
                Poll::Ready(Ok(n)) => {
                    this.tx_pos += n;
                    if this.tx_pos >= this.tx_buf.len() {
                        this.tx_buf.clear();
                        this.tx_pos = 0;
                    }
                }
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => return Poll::Pending,
            }
        }
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.as_mut().poll_flush(cx) {
            Poll::Ready(Ok(())) => Pin::new(&mut self.inner).poll_shutdown(cx),
            other => other,
        }
    }
}

fn random_secret_20() -> [u8; 20] {
    let mut xa = [0u8; 20];
    rand::thread_rng().fill_bytes(&mut xa);
    xa
}

fn random_padding(max_len: usize) -> Vec<u8> {
    let len = (rand::thread_rng().next_u32() as usize) % (max_len.min(MAX_PAD_LEN) + 1);
    let mut pad = vec![0u8; len];
    rand::thread_rng().fill_bytes(&mut pad);
    pad
}

fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        *b = 0;
    }
    compiler_fence(Ordering::SeqCst);
}

/// Perform outbound MSE/PE initiator handshake (steps 1-4), returning wrapped `MseStream`.
pub async fn connect_outbound<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    info_hash: [u8; 20],
    mode: EncryptionMode,
) -> Result<MseStream<S>> {
    let mut xa = random_secret_20();
    let ya = dh_public_from_secret(&xa);
    let pad_a = random_padding(64);
    let mut step1 = Vec::with_capacity(96 + pad_a.len());
    step1.extend_from_slice(&ya);
    step1.extend_from_slice(&pad_a);
    tokio::time::timeout(Duration::from_secs(5), stream.write_all(&step1))
        .await
        .map_err(|_| MonarrError::Network("MSE outbound step1 write timeout".into()))??;
    stream.flush().await?;

    let mut yb = [0u8; 96];
    tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut yb))
        .await
        .map_err(|_| MonarrError::Network("MSE outbound step2 read timeout".into()))??;

    let mut s_secret = dh_shared_secret(&yb, &xa);
    zeroize_bytes(&mut xa);

    let req1 = sha1_cat(&[b"req1", &s_secret]);
    let req2 = sha1_cat(&[b"req2", &info_hash]);
    let req3 = sha1_cat(&[b"req3", &s_secret]);
    let mut req2_xor_req3 = [0u8; 20];
    for i in 0..20 {
        req2_xor_req3[i] = req2[i] ^ req3[i];
    }

    let key_a = sha1_cat(&[b"keyA", &s_secret, &info_hash]);
    let key_b = sha1_cat(&[b"keyB", &s_secret, &info_hash]);
    zeroize_bytes(&mut s_secret);

    let mut tx_rc4 = Rc4Cipher::new_drop1024(&key_a);
    let mut rx_rc4 = Rc4Cipher::new_drop1024(&key_b);

    let crypto_provide = match mode {
        EncryptionMode::Require => CRYPTO_RC4,
        _ => CRYPTO_PLAIN | CRYPTO_RC4,
    };
    let pad_c = vec![0u8; (rand::thread_rng().next_u32() as usize) % 32];
    let mut enc_block = Vec::with_capacity(8 + 4 + 2 + pad_c.len() + 2);
    enc_block.extend_from_slice(&[0u8; 8]); // VC
    enc_block.extend_from_slice(&crypto_provide.to_be_bytes());
    enc_block.extend_from_slice(&(pad_c.len() as u16).to_be_bytes());
    enc_block.extend_from_slice(&pad_c);
    enc_block.extend_from_slice(&0u16.to_be_bytes()); // len(IA) = 0
    tx_rc4.apply(&mut enc_block);

    let mut step3 = Vec::with_capacity(40 + enc_block.len());
    step3.extend_from_slice(&req1);
    step3.extend_from_slice(&req2_xor_req3);
    step3.extend_from_slice(&enc_block);
    tokio::time::timeout(Duration::from_secs(5), stream.write_all(&step3))
        .await
        .map_err(|_| MonarrError::Network("MSE outbound step3 write timeout".into()))??;
    stream.flush().await?;

    // Step 4: scan for encrypted VC = E(keyB, 8 zero bytes).
    let mut expected_vc = [0u8; 8];
    let mut probe_rx = rx_rc4.clone();
    probe_rx.apply(&mut expected_vc);

    let mut sync_buf = Vec::with_capacity(SYNC_SCAN_LIMIT);
    let vc_pos = loop {
        if let Some(pos) = sync_buf.windows(8).position(|w| w == expected_vc) {
            break pos;
        }
        if sync_buf.len() >= SYNC_SCAN_LIMIT {
            return Err(MonarrError::Parse("MSE responder VC sync not found".into()));
        }
        let mut one = [0u8; 1];
        tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut one))
            .await
            .map_err(|_| MonarrError::Network("MSE outbound step4 read timeout".into()))??;
        sync_buf.push(one[0]);
    };
    // Discard PadB before VC; advance rx_rc4 past VC (8 bytes).
    let mut leftover = sync_buf.split_off(vc_pos + 8);
    let mut vc_dec = [0u8; 8];
    rx_rc4.apply(&mut vc_dec);

    let mut hdr = [0u8; 6];
    if leftover.len() >= 6 {
        hdr.copy_from_slice(&leftover[..6]);
        leftover.drain(..6);
    } else {
        let have = leftover.len();
        hdr[..have].copy_from_slice(&leftover);
        leftover.clear();
        tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut hdr[have..]))
            .await
            .map_err(|_| MonarrError::Network("MSE outbound header read timeout".into()))??;
    }
    rx_rc4.apply(&mut hdr);
    let crypto_select = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    let pad_d_len = u16::from_be_bytes([hdr[4], hdr[5]]) as usize;
    if pad_d_len > MAX_PAD_LEN {
        return Err(MonarrError::Parse("MSE PadD exceeds 512 bytes".into()));
    }
    let mut pad_d = vec![0u8; pad_d_len];
    if leftover.len() >= pad_d_len {
        pad_d.copy_from_slice(&leftover[..pad_d_len]);
        leftover.drain(..pad_d_len);
    } else {
        let have = leftover.len();
        pad_d[..have].copy_from_slice(&leftover);
        leftover.clear();
        tokio::time::timeout(
            Duration::from_secs(5),
            stream.read_exact(&mut pad_d[have..]),
        )
        .await
        .map_err(|_| MonarrError::Network("MSE outbound PadD read timeout".into()))??;
    }
    rx_rc4.apply(&mut pad_d);

    match crypto_select {
        CRYPTO_RC4 => Ok(MseStream::new(stream, Some(rx_rc4), Some(tx_rc4), leftover)),
        CRYPTO_PLAIN if mode != EncryptionMode::Require => {
            Ok(MseStream::new(stream, None, None, leftover))
        }
        _ => Err(MonarrError::Policy(format!(
            "MSE peer selected unsupported crypto mode 0x{crypto_select:02x}"
        ))),
    }
}

/// Accept an inbound MSE/PE handshake where `prefix` bytes (`< 96`) of `Ya` have already been read.
/// Returns `(MseStream, matched_info_hash)`.
pub async fn accept_inbound<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    prefix: &[u8],
    req2_to_hash: &HashMap<[u8; 20], [u8; 20]>,
    mode: EncryptionMode,
) -> Result<(MseStream<S>, [u8; 20])> {
    if mode == EncryptionMode::Disabled {
        return Err(MonarrError::Policy(
            "MSE inbound rejected under EncryptionMode::Disabled".into(),
        ));
    }
    if prefix.len() > 96 {
        return Err(MonarrError::Parse("MSE inbound prefix > 96".into()));
    }
    let mut ya = [0u8; 96];
    ya[..prefix.len()].copy_from_slice(prefix);
    if prefix.len() < 96 {
        tokio::time::timeout(
            Duration::from_secs(5),
            stream.read_exact(&mut ya[prefix.len()..]),
        )
        .await
        .map_err(|_| MonarrError::Network("MSE inbound Ya read timeout".into()))??;
    }

    let mut xb = random_secret_20();
    let yb = dh_public_from_secret(&xb);
    let pad_b = random_padding(64);
    let mut step2 = Vec::with_capacity(96 + pad_b.len());
    step2.extend_from_slice(&yb);
    step2.extend_from_slice(&pad_b);
    tokio::time::timeout(Duration::from_secs(5), stream.write_all(&step2))
        .await
        .map_err(|_| MonarrError::Network("MSE inbound step2 write timeout".into()))??;
    stream.flush().await?;

    let mut s_secret = dh_shared_secret(&ya, &xb);
    zeroize_bytes(&mut xb);

    let req1 = sha1_cat(&[b"req1", &s_secret]);
    let req3 = sha1_cat(&[b"req3", &s_secret]);

    // Step 3: scan for req1 in stream (skipping PadA up to 512 bytes).
    let mut sync_buf = Vec::with_capacity(SYNC_SCAN_LIMIT);
    let req1_pos = loop {
        if let Some(pos) = sync_buf.windows(20).position(|w| w == req1) {
            break pos;
        }
        if sync_buf.len() >= SYNC_SCAN_LIMIT {
            zeroize_bytes(&mut s_secret);
            return Err(MonarrError::Parse("MSE initiator req1 not found".into()));
        }
        let mut one = [0u8; 1];
        tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut one))
            .await
            .map_err(|_| MonarrError::Network("MSE inbound req1 read timeout".into()))??;
        sync_buf.push(one[0]);
    };

    let mut rest = sync_buf.split_off(req1_pos + 20);
    let mut xor_buf = [0u8; 20];
    if rest.len() >= 20 {
        xor_buf.copy_from_slice(&rest[..20]);
        rest.drain(..20);
    } else {
        let have = rest.len();
        xor_buf[..have].copy_from_slice(&rest);
        rest.clear();
        tokio::time::timeout(
            Duration::from_secs(5),
            stream.read_exact(&mut xor_buf[have..]),
        )
        .await
        .map_err(|_| MonarrError::Network("MSE inbound req2 read timeout".into()))??;
    }

    let mut req2 = [0u8; 20];
    for i in 0..20 {
        req2[i] = xor_buf[i] ^ req3[i];
    }
    let Some(&info_hash) = req2_to_hash.get(&req2) else {
        zeroize_bytes(&mut s_secret);
        return Err(MonarrError::NotFound(
            "MSE inbound unknown info_hash".into(),
        ));
    };

    let key_a = sha1_cat(&[b"keyA", &s_secret, &info_hash]);
    let key_b = sha1_cat(&[b"keyB", &s_secret, &info_hash]);
    zeroize_bytes(&mut s_secret);

    let mut rx_rc4 = Rc4Cipher::new_drop1024(&key_a);
    let mut tx_rc4 = Rc4Cipher::new_drop1024(&key_b);

    let mut vc_prov_pad = [0u8; 14];
    if rest.len() >= 14 {
        vc_prov_pad.copy_from_slice(&rest[..14]);
        rest.drain(..14);
    } else {
        let have = rest.len();
        vc_prov_pad[..have].copy_from_slice(&rest);
        rest.clear();
        tokio::time::timeout(
            Duration::from_secs(5),
            stream.read_exact(&mut vc_prov_pad[have..]),
        )
        .await
        .map_err(|_| MonarrError::Network("MSE inbound VC read timeout".into()))??;
    }
    rx_rc4.apply(&mut vc_prov_pad);
    if vc_prov_pad[..8] != [0u8; 8] {
        return Err(MonarrError::Parse(
            "MSE inbound VC verification failed".into(),
        ));
    }
    let crypto_provide = u32::from_be_bytes([
        vc_prov_pad[8],
        vc_prov_pad[9],
        vc_prov_pad[10],
        vc_prov_pad[11],
    ]);
    let pad_c_len = u16::from_be_bytes([vc_prov_pad[12], vc_prov_pad[13]]) as usize;
    if pad_c_len > MAX_PAD_LEN {
        return Err(MonarrError::Parse("MSE PadC exceeds 512 bytes".into()));
    }

    let mut pad_c_and_ia_len = vec![0u8; pad_c_len + 2];
    if rest.len() >= pad_c_len + 2 {
        pad_c_and_ia_len.copy_from_slice(&rest[..pad_c_len + 2]);
        rest.drain(..pad_c_len + 2);
    } else {
        let have = rest.len();
        pad_c_and_ia_len[..have].copy_from_slice(&rest);
        rest.clear();
        tokio::time::timeout(
            Duration::from_secs(5),
            stream.read_exact(&mut pad_c_and_ia_len[have..]),
        )
        .await
        .map_err(|_| MonarrError::Network("MSE inbound PadC read timeout".into()))??;
    }
    rx_rc4.apply(&mut pad_c_and_ia_len);
    let ia_len =
        u16::from_be_bytes([pad_c_and_ia_len[pad_c_len], pad_c_and_ia_len[pad_c_len + 1]]) as usize;
    if ia_len > 16 * 1024 {
        return Err(MonarrError::Parse("MSE IA exceeds 16 KiB".into()));
    }
    let mut ia_buf = vec![0u8; ia_len];
    if ia_len > 0 {
        if rest.len() >= ia_len {
            ia_buf.copy_from_slice(&rest[..ia_len]);
            rest.drain(..ia_len);
        } else {
            let have = rest.len();
            ia_buf[..have].copy_from_slice(&rest);
            rest.clear();
            tokio::time::timeout(
                Duration::from_secs(5),
                stream.read_exact(&mut ia_buf[have..]),
            )
            .await
            .map_err(|_| MonarrError::Network("MSE inbound IA read timeout".into()))??;
        }
        rx_rc4.apply(&mut ia_buf);
    }

    let selected = if (crypto_provide & CRYPTO_RC4) != 0 {
        CRYPTO_RC4
    } else if (crypto_provide & CRYPTO_PLAIN) != 0 && mode != EncryptionMode::Require {
        CRYPTO_PLAIN
    } else {
        return Err(MonarrError::Policy(
            "MSE peer offered no acceptable crypto mode".into(),
        ));
    };

    let pad_d = vec![0u8; (rand::thread_rng().next_u32() as usize) % 32];
    let mut step4 = Vec::with_capacity(14 + pad_d.len());
    step4.extend_from_slice(&[0u8; 8]); // VC
    step4.extend_from_slice(&selected.to_be_bytes());
    step4.extend_from_slice(&(pad_d.len() as u16).to_be_bytes());
    step4.extend_from_slice(&pad_d);
    tx_rc4.apply(&mut step4);
    tokio::time::timeout(Duration::from_secs(5), stream.write_all(&step4))
        .await
        .map_err(|_| MonarrError::Network("MSE inbound step4 write timeout".into()))??;
    stream.flush().await?;

    if selected == CRYPTO_RC4 {
        let mut initial_rx = ia_buf;
        initial_rx.extend_from_slice(&rest);
        Ok((
            MseStream::new(stream, Some(rx_rc4), Some(tx_rc4), initial_rx),
            info_hash,
        ))
    } else {
        let mut initial_rx = ia_buf;
        initial_rx.extend_from_slice(&rest);
        Ok((MseStream::new(stream, None, None, initial_rx), info_hash))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt};

    #[test]
    fn u768_dh_shared_secret_matches_both_sides() {
        let mut xa = [0u8; 20];
        let mut xb = [0u8; 20];
        xa[0] = 0x12;
        xa[19] = 0x34;
        xb[0] = 0xAB;
        xb[19] = 0xCD;

        let ya = dh_public_from_secret(&xa);
        let yb = dh_public_from_secret(&xb);
        assert_eq!(dh_shared_secret(&yb, &xa), dh_shared_secret(&ya, &xb));
    }

    #[test]
    fn rc4_drop1024_roundtrips_symmetric() {
        let key = b"test-mse-key-0123456";
        let mut enc = Rc4Cipher::new_drop1024(key);
        let mut dec = Rc4Cipher::new_drop1024(key);
        let plain = b"\x13BitTorrent protocol\x00\x00\x00\x00\x00\x00\x00\x04";
        let mut buf = plain.to_vec();
        enc.apply(&mut buf);
        assert_ne!(&buf[..], &plain[..]);
        dec.apply(&mut buf);
        assert_eq!(&buf[..], &plain[..]);
    }

    #[tokio::test]
    async fn mse_handshake_and_encrypted_stream_exchange() {
        let (a, mut b) = duplex(16 * 1024);
        let info_hash = [0x42u8; 20];
        let mut map = HashMap::new();
        map.insert(compute_req2(&info_hash), info_hash);

        let srv = tokio::spawn(async move {
            let mut prefix = [0u8; 20];
            b.read_exact(&mut prefix).await.unwrap();
            let (mut s, matched) = accept_inbound(b, &prefix, &map, EncryptionMode::Require)
                .await
                .unwrap();
            assert_eq!(matched, info_hash);
            let mut msg = [0u8; 11];
            s.read_exact(&mut msg).await.unwrap();
            assert_eq!(&msg, b"hello-mse!!");
            s.write_all(b"ack-mse").await.unwrap();
            s.flush().await.unwrap();
        });

        let mut cli = connect_outbound(a, info_hash, EncryptionMode::Require)
            .await
            .unwrap();
        assert!(cli.is_encrypted());
        cli.write_all(b"hello-mse!!").await.unwrap();
        cli.flush().await.unwrap();
        let mut ack = [0u8; 7];
        cli.read_exact(&mut ack).await.unwrap();
        assert_eq!(&ack, b"ack-mse");
        srv.await.unwrap();
    }
}
